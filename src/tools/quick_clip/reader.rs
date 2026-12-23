//! 灵键快速剪辑 P1：本地 H.264/AAC MP4（及 Media Foundation 可解析的 MOV）读取器。
//! 作者：yangyang
//!
//! 口径：
//! - 后台线程独占 COM / Media Foundation 生命周期；创建、定位、解码、读取均由该线程执行，
//!   主线程只通过同步命令通道调用 `probe` / `seek` / `frame_at` / `pcm_at`。
//! - 视频按源 PTS 定位：`frame_at_100ns(t)` 返回 PTS 不大于 `t` 的最后一帧；VFR 与长 GOP 均由
//!   Source Reader 定位到关键帧后按真实 PTS 顺解，不按固定帧号推算；支持向前顺序读取与向后重定位。
//!   首帧 PTS 之前的请求返回 `BeforeStart`，绝不用未来帧或提前归零填充。
//!   内部时间比较/定位保留 100ns 精度，公开微秒字段按文档量化规则转换。
//! - 首帧确定可见尺寸、方向和像素比；后续 NV12 步长、填充与色彩参数随帧更新。
//! - 视频输出紧致 top-down BGRA，应用显示裁剪、旋转（按 MF_MT_VIDEO_ROTATION 顺时针纠正）与
//!   像素比（统一为方形像素显示尺寸），单帧尺寸与字节数有硬上限；不整片加载。
//! - 音频输出 48 kHz 交错立体声归一化 f32（`[-1, 1]`），调用方按源绝对 48k 样本帧序号读取；
//!   内部按源 PTS 将解码 PCM 帧映射到绝对源帧坐标，采用确定性线性重采样，因此同一绝对区间
//!   的输出与请求分块方式无关；音画各自保留真实首 PTS，不分别归零，首帧前请求可判别；
//!   稀疏间隙只保存区间不补零分配，预读按目标前缘即丢弃且有界；无音轨、EOF、损坏、缺组件分别可判别。
//!   素材稳定 ID 与展示名由时间轴侧管理，本模块只接受
//!   真实文件路径，不按文件名索引源。
//! - 该实现偏向本机文件与确定性解码：禁用 DXVA，仅动态加载 System32 的 Media Foundation，
//!   不引入 FFmpeg/外置 DLL/静态 MF 导入。
//!
//! 独立验证 harness 在临时目录中同时编译本文件与 `mf.rs`；实机验证入口为
//! `KEYMINT_QUICK_CLIP_VERIFY_MEDIA=<媒体路径> cargo test -- --ignored --nocapture`。

use std::fmt;

pub const SAMPLE_RATE: u32 = 48_000;
/// 单帧宽/高上限（含旋转与像素比换算后的显示尺寸）。
pub const MAX_FRAME_DIMENSION: u32 = 8192;
/// 单帧 BGRA 缓冲上限 256 MiB。
pub const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// 单次 `pcm_at` 最多返回的立体声帧数（10 秒 = 480,000 帧），防止一次调用无界占用内存。
/// 注意：P2 的 1024 帧只限制输出块大小；10× 倍率下连同 sinc 滤波窗口的源读取
/// 可能超过 10,000 帧（约 1.04 万帧），该上限远大于此，调用方按需传 `frames`，本读取器不截断输入窗口。
pub const MAX_PCM_FRAMES_PER_CALL: usize = SAMPLE_RATE as usize * 10;

// 内部有界内存/工作量上限（逐项在报告中说明）。
const MAX_AUDIO_SAMPLE_BYTES: usize = 1024 * 1024;
const MAX_AUDIO_CHUNK_FRAMES: usize = 131_072;
const MAX_AUDIO_SEGMENT_FRAMES: usize = 524_288;
const MAX_AUDIO_SEGMENTS: usize = 256;
const MAX_AUDIO_GAPS: usize = 1024;
const MAX_AUDIO_TICKS: usize = 256;
const MAX_AUDIO_READ_EVENTS_PER_CALL: usize = 65_536;
const MAX_AUDIO_NO_PROGRESS_EVENTS: usize = 512;
const MAX_AUDIO_DECODE_SPAN_SECONDS: i64 = 60;
const MAX_VIDEO_SAMPLE_BYTES: usize = MAX_FRAME_BYTES;
const MAX_VIDEO_EMPTY_EVENTS: usize = 1024;
const MAX_VIDEO_SEEK_FALLBACK_ATTEMPTS: usize = 16;

// ── 错误与结果类型 ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaError {
    /// 系统缺少 Media Foundation / Source Reader / 解码器组件。
    MissingComponent(String),
    /// 容器或编码格式不受当前 Media Foundation 能力支持。
    Unsupported(String),
    /// 请求视频帧但源文件没有视频流。
    NoVideo,
    /// `frame_at` 请求的源时刻已到文件末尾；`pcm_at` 的结尾用 `PcmStatus::Eof` 表示。
    Eof,
    /// `frame_at` 请求的源时刻早于视频首帧 PTS；禁止用首帧（未来画面）提前填充。
    BeforeStart { first_pts_100ns: i64 },
    /// 文件损坏、截断、解码失败或元数据非法。
    Corrupt(String),
    /// 文件不存在、路径无权访问或后台线程创建失败。
    Io(String),
    /// 调用参数非法（负数时间、空区间溢出、超过单次读取上限等）。
    InvalidArgument(String),
    /// 后台读取线程已退出。
    WorkerStopped,
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingComponent(message) => write!(f, "缺少媒体组件：{message}"),
            Self::Unsupported(message) => write!(f, "不支持的媒体：{message}"),
            Self::NoVideo => write!(f, "源文件没有视频流"),
            Self::Eof => write!(f, "已到达媒体末尾"),
            Self::BeforeStart { first_pts_100ns } => {
                write!(f, "请求时刻早于视频首帧 PTS（{first_pts_100ns} × 100 ns）")
            }
            Self::Corrupt(message) => write!(f, "媒体损坏：{message}"),
            Self::Io(message) => write!(f, "媒体读取 I/O 错误：{message}"),
            Self::InvalidArgument(message) => write!(f, "媒体读取参数非法：{message}"),
            Self::WorkerStopped => write!(f, "媒体读取线程已停止"),
        }
    }
}

impl std::error::Error for MediaError {}

/// 按底层 HRESULT 保留已知 I/O、缺组件、不支持与损坏分类（纯函数，供 mf 层与宿主测试共用）。
pub(super) fn classify_mf_hresult(context: &str, hr: i32) -> MediaError {
    let detail = || format!("{context}（HRESULT 0x{:08X}）", hr as u32);
    match hr as u32 {
        0x8007_0002 | 0x8007_0003 | 0x8007_0005 => MediaError::Io(detail()),
        0xC00D_36B0 | 0xC00D_36D5 | 0xC00D_5212 | 0x8007_007E => {
            MediaError::MissingComponent(detail())
        }
        0xC00D_36C3 | 0xC00D_36C4 | 0xC00D_36B4 => MediaError::Unsupported(detail()),
        _ => MediaError::Corrupt(detail()),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoInfo {
    /// 源流编码标识（如 `H264`），由 Media Foundation 原始媒体类型探测得到。
    pub codec: String,
    /// 可见存储尺寸（裁剪孔径之后、旋转之前）。
    pub coded_width: u32,
    pub coded_height: u32,
    /// 顺时针纠正角度：0/90/180/270，直接来自 `MF_MT_VIDEO_ROTATION`。
    pub rotation_degrees: u16,
    /// 已约分的像素宽高比。
    pub pixel_aspect_num: u32,
    pub pixel_aspect_den: u32,
    /// 应用旋转与像素比后的方形像素输出尺寸（即 `frame_at` 的 BGRA 尺寸）。
    pub display_width: u32,
    pub display_height: u32,
    /// 源媒体类型中的帧率精确有理数分子/分母；VFR 源命中帧以每帧真实 PTS 为准。
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioInfo {
    /// 源音频编码标识（如 `AAC`）。
    pub codec: String,
    pub source_sample_rate: u32,
    pub source_channels: u16,
    /// Media Foundation 实际协商出的解码 PCM 格式；最终统一重采样为 48 kHz 立体声。
    pub decoded_sample_rate: u32,
    pub decoded_channels: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaInfo {
    /// 容器探测到的媒体时长（微秒，由 100ns 向上取整到微秒；精确边界以 `total_samples_48k` 为准）。
    pub duration_us: u64,
    /// 由 100ns 时长精确计算的 `ceil(duration * 48000)` 源绝对 48 kHz 样本帧总数。
    pub total_samples_48k: u64,
    /// 视频首帧源 PTS（微秒，100ns 向上取整到微秒，即能命中该帧的最小微秒时刻）；无视频流时为 None。
    pub first_video_pts_us: Option<i64>,
    /// 音频首个解码 PCM 样本的源 PTS（微秒，100ns 向上取整到微秒）；无音频流时为 None。
    pub first_audio_pts_us: Option<i64>,
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
}

impl MediaInfo {
    #[cfg(test)]
    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    #[cfg(test)]
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// 音画首 PTS 相对偏移（音频 - 视频，微秒）；缺任一轨时返回 None。
    #[cfg(test)]
    pub fn av_start_offset_us(&self) -> Option<i64> {
        self.first_audio_pts_us?
            .checked_sub(self.first_video_pts_us?)
    }
}

#[derive(Clone, Debug, Default)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    /// 始终等于 `width * 4`，像素按 top-down B,G,R,A 排列。
    pub stride: u32,
    /// 返回帧的真实源 PTS（微秒，100ns 向上取整到微秒，即命中该帧的最小微秒时刻）。
    pub pts_us: i64,
    /// 样本时长（微秒，100ns 向下取整；Media Foundation 未提供时为 0）。
    pub duration_us: i64,
    pub bgra: Vec<u8>,
}

/// 所选源帧的原生时钟；单位为 100 ns，独立于像素缓冲中的微秒字段。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoFrameTiming {
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmStatus {
    /// 请求的全部立体声帧已写出。
    Data,
    /// 源文件没有音轨（无声）；`out` 已填入对应长度的 0。
    Silent,
    /// 已到达音频末尾或容器时长末尾；`frames` 可能小于请求帧数（含 0）。
    Eof,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmChunk {
    /// 实际写入 `out` 的立体声帧数（每帧 2 个 f32）。
    pub frames: usize,
    pub status: PcmStatus,
    /// 本次请求的源绝对 48 kHz 起始样本帧号。
    pub start_sample: u64,
}

// ── 纯函数：尺寸/旋转/像素比/NV12 → BGRA ────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ColorParams {
    bt601: bool,
    full_range: bool,
}

fn parse_color_params(matrix: u32, nominal_range: u32) -> Result<ColorParams, MediaError> {
    let bt601 = match matrix {
        0 | 1 => false, // 未声明时沿用 BT.709
        2 => true,
        other => {
            return Err(MediaError::Unsupported(format!(
                "不支持的视频 YUV 矩阵标识 {other}（仅支持 BT.709/BT.601；SMPTE240M/BT.2020 等需显式实现后再开启）。"
            )));
        }
    };
    let full_range = match nominal_range {
        0 | 2 => false,
        1 => true,
        other => {
            return Err(MediaError::Unsupported(format!(
                "不支持的视频 nominal range 标识 {other}（仅支持 0..255 与 16..235）。"
            )));
        }
    };
    Ok(ColorParams { bt601, full_range })
}

/// 解析 `MFVideoArea` 的 16 字节 blob。分数像素偏移当前明确拒绝，避免静默截断。
fn parse_video_aperture_bytes(
    buffer: &[u8],
    frame_w: u32,
    frame_h: u32,
) -> Result<(u32, u32, u32, u32), MediaError> {
    if buffer.len() != 16 {
        return Err(MediaError::Corrupt(format!(
            "视频显示孔径属性长度 {} 非法（期望 16）。",
            buffer.len()
        )));
    }
    let offset_x_fract = u16::from_le_bytes([buffer[0], buffer[1]]);
    let offset_y_fract = u16::from_le_bytes([buffer[4], buffer[5]]);
    if offset_x_fract != 0 || offset_y_fract != 0 {
        return Err(MediaError::Unsupported(format!(
            "视频显示孔径包含分数像素偏移（x={offset_x_fract}/65536, y={offset_y_fract}/65536），当前仅支持整数像素偏移。"
        )));
    }
    let offset_x = i16::from_le_bytes([buffer[2], buffer[3]]) as i64;
    let offset_y = i16::from_le_bytes([buffer[6], buffer[7]]) as i64;
    let area_w = i32::from_le_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]) as i64;
    let area_h = i32::from_le_bytes([buffer[12], buffer[13], buffer[14], buffer[15]]) as i64;
    if offset_x < 0
        || offset_y < 0
        || area_w <= 0
        || area_h <= 0
        || offset_x + area_w > i64::from(frame_w)
        || offset_y + area_h > i64::from(frame_h)
    {
        return Err(MediaError::Corrupt(format!(
            "视频显示孔径 {area_w}x{area_h}+{offset_x}+{offset_y} 超出帧 {frame_w}x{frame_h}。"
        )));
    }
    Ok((
        offset_x as u32,
        offset_y as u32,
        area_w as u32,
        area_h as u32,
    ))
}

#[derive(Clone, Copy, Debug)]
struct Nv12Layout {
    frame_w: u32,
    frame_h: u32,
    stride: i32,
    crop_x: u32,
    crop_y: u32,
    visible_w: u32,
    visible_h: u32,
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let rem = a % b;
        a = b;
        b = rem;
    }
    a.max(1)
}

fn compute_output_size(
    visible_w: u32,
    visible_h: u32,
    rotation_deg: u16,
    par_num: u32,
    par_den: u32,
) -> Result<(u32, u32, u32, u32), MediaError> {
    if visible_w == 0
        || visible_h == 0
        || visible_w > MAX_FRAME_DIMENSION
        || visible_h > MAX_FRAME_DIMENSION
    {
        return Err(MediaError::Unsupported(format!(
            "视频可见尺寸 {visible_w}x{visible_h} 非法或超过单帧上限 {MAX_FRAME_DIMENSION}。"
        )));
    }
    let (rot_w, rot_h) = match rotation_deg {
        0 | 180 => (visible_w, visible_h),
        90 | 270 => (visible_h, visible_w),
        other => {
            return Err(MediaError::Unsupported(format!(
                "不支持的视频旋转角度 {other}°。"
            )));
        }
    };
    let (par_num, par_den) = if par_num == 0 || par_den == 0 {
        (1, 1)
    } else {
        let g = gcd_u32(par_num, par_den);
        (par_num / g, par_den / g)
    };
    let storage_display_w =
        (u128::from(visible_w) * u128::from(par_num) + u128::from(par_den) / 2)
        / u128::from(par_den);
    let storage_display_w = u32::try_from(storage_display_w.max(1)).map_err(|_| {
        MediaError::Unsupported(format!(
            "像素比 {par_num}:{par_den} 导致显示宽度溢出或超限。"
        ))
    })?;
    let (display_w, display_h) = match rotation_deg {
        0 | 180 => (storage_display_w, visible_h),
        90 | 270 => (visible_h, storage_display_w),
        _ => unreachable!("rotation_deg 已校验"),
    };
    if display_w > MAX_FRAME_DIMENSION
        || display_h > MAX_FRAME_DIMENSION
    {
        return Err(MediaError::Unsupported(format!(
            "输出显示尺寸 {display_w}x{display_h} 超过单帧上限 {MAX_FRAME_DIMENSION}。"
        )));
    }
    let bytes = (display_w as usize)
        .checked_mul(display_h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| MediaError::Unsupported("输出帧字节数溢出。".to_string()))?;
    if bytes > MAX_FRAME_BYTES {
        return Err(MediaError::Unsupported(format!(
            "输出帧字节数 {bytes} 超过上限 {MAX_FRAME_BYTES}。"
        )));
    }
    Ok((rot_w, rot_h, display_w, display_h))
}

fn map_rotated_to_visible(
    rx: u32,
    ry: u32,
    rotation_deg: u16,
    visible_w: u32,
    visible_h: u32,
) -> (u32, u32) {
    match rotation_deg {
        0 => (rx, ry),
        90 => (ry, visible_h - 1 - rx),
        180 => (visible_w - 1 - rx, visible_h - 1 - ry),
        270 => (visible_w - 1 - ry, rx),
        _ => unreachable!("rotation_deg 已在上游校验"),
    }
}

fn nv12_pixel_to_rgb(y: u8, u: u8, v: u8, color: ColorParams) -> [u8; 3] {
    let yy = if color.full_range {
        i32::from(y)
    } else {
        i32::from(y) - 16
    };
    let uu = i32::from(u) - 128;
    let vv = i32::from(v) - 128;
    let luma_scale = if color.full_range { 256 } else { 298 };
    let (rv, gu, gv, bu) = match (color.bt601, color.full_range) {
        (true, true) => (359, -88, -183, 454),
        (true, false) => (409, -100, -208, 517),
        (false, true) => (403, -48, -120, 475),
        (false, false) => (459, -55, -136, 541),
    };
    let r = ((luma_scale * yy + rv * vv + 128) >> 8).clamp(0, 255) as u8;
    let g = ((luma_scale * yy + gu * uu + gv * vv + 128) >> 8).clamp(0, 255) as u8;
    let b = ((luma_scale * yy + bu * uu + 128) >> 8).clamp(0, 255) as u8;
    [r, g, b]
}

struct Nv12View<'a> {
    data: &'a [u8],
    frame_h: u32,
    chroma_h: u32,
    stride_abs: usize,
    uv_offset: usize,
    bottom_up: bool,
}

impl<'a> Nv12View<'a> {
    fn new(data: &'a [u8], layout: &Nv12Layout) -> Result<Self, MediaError> {
        if layout.frame_w == 0
            || layout.frame_h == 0
            || layout.frame_w > MAX_FRAME_DIMENSION
            || layout.frame_h > MAX_FRAME_DIMENSION
        {
            return Err(MediaError::Corrupt(format!(
                "NV12 帧尺寸 {}x{} 非法。",
                layout.frame_w, layout.frame_h
            )));
        }
        if layout.stride == 0 {
            return Err(MediaError::Corrupt("NV12 步长为 0。".to_string()));
        }
        let stride_abs = layout.stride.unsigned_abs() as usize;
        let uv_row_bytes = ((layout.frame_w as usize + 1) / 2) * 2;
        if stride_abs < uv_row_bytes {
            return Err(MediaError::Corrupt(format!(
                "NV12 步长 {} 小于色度行最小字节数 {}（帧宽 {} 每行需完整 UV 对）。",
                stride_abs, uv_row_bytes, layout.frame_w
            )));
        }
        if layout.visible_w == 0
            || layout.visible_h == 0
            || layout
                .crop_x
                .checked_add(layout.visible_w)
                .map_or(true, |right| right > layout.frame_w)
            || layout
                .crop_y
                .checked_add(layout.visible_h)
                .map_or(true, |bottom| bottom > layout.frame_h)
        {
            return Err(MediaError::Corrupt(format!(
                "NV12 裁剪区域 {}x{}+{}+{} 超出帧 {}x{}。",
                layout.visible_w,
                layout.visible_h,
                layout.crop_x,
                layout.crop_y,
                layout.frame_w,
                layout.frame_h
            )));
        }
        let chroma_h = (layout.frame_h + 1) / 2;
        let uv_offset = stride_abs
            .checked_mul(layout.frame_h as usize)
            .ok_or_else(|| MediaError::Corrupt("NV12 步长与高度乘积溢出。".to_string()))?;
        let total = stride_abs
            .checked_mul((layout.frame_h + chroma_h) as usize)
            .ok_or_else(|| MediaError::Corrupt("NV12 缓冲需求溢出。".to_string()))?;
        if data.len() < total {
            return Err(MediaError::Corrupt(format!(
                "NV12 样本缓冲长度 {} 小于所需 {}。",
                data.len(),
                total
            )));
        }
        Ok(Self {
            data,
            frame_h: layout.frame_h,
            chroma_h,
            stride_abs,
            uv_offset,
            bottom_up: layout.stride < 0,
        })
    }

    fn pixel_rgb(&self, full_x: u32, full_y: u32, color: ColorParams) -> [u8; 3] {
        let x = full_x as usize;
        let y = full_y as usize;
        let (y_offset, uv_row) = if self.bottom_up {
            (
                (self.frame_h as usize - 1 - y) * self.stride_abs + x,
                self.chroma_h as usize - 1 - y / 2,
            )
        } else {
            (y * self.stride_abs + x, y / 2)
        };
        let uv_offset = self.uv_offset + uv_row * self.stride_abs + (x / 2) * 2;
        let luma = self.data[y_offset];
        let u = self.data[uv_offset];
        let v = self.data[uv_offset + 1];
        nv12_pixel_to_rgb(luma, u, v, color)
    }
}

fn map_scaled_axis(dst: u32, dst_len: u32, src_len: u32) -> (u32, u32, f32) {
    if dst_len == src_len {
        return (dst, dst, 0.0);
    }
    let pos = (dst as f64 + 0.5) * f64::from(src_len) / f64::from(dst_len) - 0.5;
    let pos = pos.clamp(0.0, f64::from(src_len.saturating_sub(1)));
    let base = pos.floor() as u32;
    let next = (base + 1).min(src_len.saturating_sub(1));
    (base, next, (pos - f64::from(base)) as f32)
}

fn fetch_rotated_rgb(
    view: &Nv12View<'_>,
    layout: &Nv12Layout,
    rotation_deg: u16,
    rx: u32,
    ry: u32,
    color: ColorParams,
) -> [u8; 3] {
    let (sx, sy) = map_rotated_to_visible(
        rx,
        ry,
        rotation_deg,
        layout.visible_w,
        layout.visible_h,
    );
    view.pixel_rgb(layout.crop_x + sx, layout.crop_y + sy, color)
}

fn blend_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    if t <= 0.0 {
        return a;
    }
    [
        (f32::from(a[0]) + (f32::from(b[0]) - f32::from(a[0])) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(a[1]) + (f32::from(b[1]) - f32::from(a[1])) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(a[2]) + (f32::from(b[2]) - f32::from(a[2])) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

fn convert_nv12_to_bgra(
    data: &[u8],
    layout: &Nv12Layout,
    rotation_deg: u16,
    par_num: u32,
    par_den: u32,
    color: ColorParams,
    out: &mut Vec<u8>,
) -> Result<(u32, u32), MediaError> {
    let view = Nv12View::new(data, layout)?;
    let (rot_w, rot_h, display_w, display_h) = compute_output_size(
        layout.visible_w,
        layout.visible_h,
        rotation_deg,
        par_num,
        par_den,
    )?;
    let bytes = (display_w as usize)
        .checked_mul(display_h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| MediaError::Unsupported("输出帧字节数溢出。".to_string()))?;
    out.clear();
    out.resize(bytes, 0);
    let scaled_x = display_w != rot_w;
    let scaled_y = display_h != rot_h;

    for dy in 0..display_h {
        let row_base = dy as usize * display_w as usize * 4;
        let (ry0, ry1, fy) = if scaled_y {
            map_scaled_axis(dy, display_h, rot_h)
        } else {
            (dy, dy, 0.0)
        };
        for dx in 0..display_w {
            let pixel = if !scaled_x && !scaled_y {
                fetch_rotated_rgb(&view, layout, rotation_deg, dx, dy, color)
            } else {
                let (rx0, rx1, fx) = if scaled_x {
                    map_scaled_axis(dx, display_w, rot_w)
                } else {
                    (dx, dx, 0.0)
                };
                let c00 = fetch_rotated_rgb(&view, layout, rotation_deg, rx0, ry0, color);
                let top = if fx > 0.0 {
                    let c10 = fetch_rotated_rgb(&view, layout, rotation_deg, rx1, ry0, color);
                    blend_rgb(c00, c10, fx)
                } else {
                    c00
                };
                if fy > 0.0 {
                    let c01 = fetch_rotated_rgb(&view, layout, rotation_deg, rx0, ry1, color);
                    let bottom = if fx > 0.0 {
                        let c11 =
                            fetch_rotated_rgb(&view, layout, rotation_deg, rx1, ry1, color);
                        blend_rgb(c01, c11, fx)
                    } else {
                        c01
                    };
                    blend_rgb(top, bottom, fy)
                } else {
                    top
                }
            };
            let dst = row_base + dx as usize * 4;
            out[dst] = pixel[2];
            out[dst + 1] = pixel[1];
            out[dst + 2] = pixel[0];
            out[dst + 3] = 255;
        }
    }
    Ok((display_w, display_h))
}

// ── 纯函数：PCM 归一化、声道混合、绝对 48k 重采样 ──────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PcmSampleFormat {
    I16,
    I24,
    I32,
    F32,
}

impl PcmSampleFormat {
    fn bytes_per_sample(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::I32 | Self::F32 => 4,
        }
    }
}

fn pcm_format_from(bits: u32, is_float: bool) -> Option<PcmSampleFormat> {
    if is_float {
        (bits == 32).then_some(PcmSampleFormat::F32)
    } else {
        match bits {
            16 => Some(PcmSampleFormat::I16),
            24 => Some(PcmSampleFormat::I24),
            32 => Some(PcmSampleFormat::I32),
            _ => None,
        }
    }
}

fn read_pcm_sample(bytes: &[u8], format: PcmSampleFormat) -> f32 {
    match format {
        PcmSampleFormat::I16 => {
            f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32_768.0
        }
        PcmSampleFormat::I24 => {
            let sign = if bytes[2] & 0x80 != 0 { 0xFF } else { 0x00 };
            let value = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], sign]);
            value as f32 / 8_388_608.0
        }
        PcmSampleFormat::I32 => {
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                / 2_147_483_648.0
        }
        PcmSampleFormat::F32 => {
            let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if value.is_finite() {
                value.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }
    }
}

fn mix_to_stereo(samples: &[f32]) -> [f32; 2] {
    match samples.len() {
        0 => [0.0, 0.0],
        1 => [samples[0], samples[0]],
        2 => [samples[0], samples[1]],
        4 => [
            samples[0] + 0.5 * samples[2],
            samples[1] + 0.5 * samples[3],
        ],
        5 => [
            samples[0] + 0.707_106_77 * samples[2] + 0.5 * samples[3],
            samples[1] + 0.707_106_77 * samples[2] + 0.5 * samples[4],
        ],
        _ => {
            // 标准 5.1/7.1 顺序：FL、FR、FC、LFE、BL、BR（后续声道按左右交替 0.25 混入）。
            let mut left = samples[0] + 0.707_106_77 * samples[2];
            let mut right = samples[1] + 0.707_106_77 * samples[2];
            if samples.len() > 4 {
                left += 0.5 * samples[4];
            }
            if samples.len() > 5 {
                right += 0.5 * samples[5];
            }
            for (index, sample) in samples.iter().enumerate().skip(6) {
                if index % 2 == 0 {
                    left += 0.25 * sample;
                } else {
                    right += 0.25 * sample;
                }
            }
            [left, right]
        }
    }
}

fn decode_pcm_chunk_to_stereo_into(
    data: &[u8],
    channels: usize,
    format: PcmSampleFormat,
    out: &mut Vec<[f32; 2]>,
) -> Result<usize, MediaError> {
    if channels == 0 || channels > 8 {
        return Err(MediaError::Unsupported(format!(
            "不支持的音频声道数 {channels}。"
        )));
    }
    let sample_bytes = format.bytes_per_sample();
    let frame_bytes = channels * sample_bytes;
    if data.len() % frame_bytes != 0 {
        return Err(MediaError::Corrupt(format!(
            "PCM 样本字节数 {} 不是帧对齐（{} 字节/帧）。",
            data.len(),
            frame_bytes
        )));
    }
    let frames = data.len() / frame_bytes;
    out.reserve(frames);
    let mut samples = [0.0f32; 8];
    for frame in 0..frames {
        let base = frame * frame_bytes;
        for (channel, slot) in samples.iter_mut().enumerate().take(channels) {
            let start = base + channel * sample_bytes;
            *slot = read_pcm_sample(&data[start..start + sample_bytes], format);
        }
        let mixed = mix_to_stereo(&samples[..channels]);
        out.push([
            mixed[0].clamp(-1.0, 1.0),
            mixed[1].clamp(-1.0, 1.0),
        ]);
    }
    Ok(frames)
}

fn us_from_100ns(value: i64) -> i64 {
    i128::from(value).div_euclid(10) as i64
}

fn us_ceil_from_100ns(value: i64) -> i64 {
    ((i128::from(value) + 9).div_euclid(10)) as i64
}

fn duration_us_and_samples(duration_100ns: u64) -> Result<(u64, u64), MediaError> {
    let duration_us =
        ((u128::from(duration_100ns) + 9) / 10).min(u128::from(u64::MAX)) as u64;
    let samples = (u128::from(duration_100ns) * u128::from(SAMPLE_RATE) + 9_999_999)
        / 10_000_000;
    let total_samples_48k = u64::try_from(samples)
        .map_err(|_| MediaError::Unsupported("媒体时长换算为 48k 样本数溢出。".to_string()))?;
    Ok((duration_us, total_samples_48k))
}

/// 将源 PTS（100ns）换算为源 PCM 帧坐标（源采样率网格）；按最近整数取整。
fn pts_100ns_to_src_frame(pts_100ns: i64, source_rate: u32) -> Result<i64, MediaError> {
    let numerator = i128::from(pts_100ns) * i128::from(source_rate);
    let rounded = (numerator + 5_000_000).div_euclid(10_000_000);
    i64::try_from(rounded)
        .map_err(|_| MediaError::Corrupt("音频时间戳换算为源帧坐标溢出。".to_string()))
}

/// 源绝对 48k 样本帧号 `n` 对应的源 PCM 位置（绝对源帧整数索引 + 余数/48000）。
fn src_pos_for_output_sample(n_48k: u64, source_rate: u32) -> Result<(i64, u32), MediaError> {
    let numerator = i128::from(n_48k) * i128::from(source_rate);
    let index = i64::try_from(numerator / i128::from(SAMPLE_RATE))
        .map_err(|_| MediaError::InvalidArgument("48k 样本号换算源帧坐标溢出。".to_string()))?;
    let frac = (numerator % i128::from(SAMPLE_RATE)) as u32;
    Ok((index, frac))
}

fn interpolate_stereo(a: [f32; 2], b: [f32; 2], frac: u32) -> [f32; 2] {
    if frac == 0 {
        return a;
    }
    let t = frac as f32 / SAMPLE_RATE as f32;
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
    ]
}

// ── 纯函数：带稀疏间隙的音频源帧窗口（有界、不分配整段零） ───────────────────

#[derive(Clone, Copy, Debug)]
enum FrameLookup {
    Value([f32; 2]),
    Zero,
    Missing,
}

#[derive(Clone, Debug)]
struct AudioSegment {
    start_src: i64,
    samples: Vec<[f32; 2]>,
}

#[derive(Clone, Debug)]
struct AudioSparseFrames {
    track_first_src: i64,
    run_has_packet: bool,
    run_start_src: i64,
    run_last_packet_start_src: i64,
    run_last_end_src: i64,
    segments: Vec<AudioSegment>,
    gaps: Vec<(i64, i64)>,
    ticks: Vec<i64>,
}

impl AudioSparseFrames {
    fn new() -> Self {
        Self {
            track_first_src: 0,
            run_has_packet: false,
            run_start_src: 0,
            run_last_packet_start_src: 0,
            run_last_end_src: 0,
            segments: Vec::new(),
            gaps: Vec::new(),
            ticks: Vec::new(),
        }
    }

    fn reset_run(&mut self) {
        self.run_has_packet = false;
        self.run_start_src = 0;
        self.run_last_packet_start_src = 0;
        self.run_last_end_src = 0;
        self.segments.clear();
        self.gaps.clear();
    }

    fn total_segment_frames(&self) -> usize {
        self.segments
            .iter()
            .fold(0usize, |total, segment| total.saturating_add(segment.samples.len()))
    }

    fn add_gap(&mut self, start: i64, end: i64) -> Result<(), MediaError> {
        if end <= start {
            return Ok(());
        }
        if let Some(last) = self.gaps.last_mut() {
            if start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                return Ok(());
            }
        }
        if self.gaps.len() >= MAX_AUDIO_GAPS {
            return Err(MediaError::Corrupt(format!(
                "音频时间戳间隙段数超过上限 {MAX_AUDIO_GAPS}。"
            )));
        }
        self.gaps.push((start, end));
        Ok(())
    }

    /// 追加一个按源 PTS 映射后的 PCM 包；只保留 `keep_from` 之后的样本，间隙仅存区间不补零。
    fn append_packet(
        &mut self,
        start_src: i64,
        samples: Vec<[f32; 2]>,
        keep_from: i64,
    ) -> Result<(), MediaError> {
        if samples.is_empty() {
            return Ok(());
        }
        let frame_len = i64::try_from(samples.len())
            .map_err(|_| MediaError::Corrupt("音频包帧数溢出。".to_string()))?;
        let frame_end = start_src
            .checked_add(frame_len)
            .ok_or_else(|| MediaError::Corrupt("音频包结束帧坐标溢出。".to_string()))?;

        if self.run_has_packet {
            if start_src < self.run_last_packet_start_src {
                return Err(MediaError::Corrupt(format!(
                    "音频包时间戳倒退：{} < {}。",
                    start_src, self.run_last_packet_start_src
                )));
            }
            let previous_end = self.run_last_end_src;
            if start_src > previous_end {
                let gap_start = previous_end.max(0);
                if start_src > gap_start {
                    self.add_gap(gap_start, start_src)?;
                }
            }
            if frame_end > self.run_last_end_src {
                self.run_last_end_src = frame_end;
            }
            self.run_last_packet_start_src = start_src;
        } else {
            self.run_has_packet = true;
            self.run_start_src = start_src;
            self.run_last_packet_start_src = start_src;
            self.run_last_end_src = frame_end;
        }

        let mut new_start = start_src.max(0).max(keep_from);
        if new_start >= frame_end {
            self.trim_below(keep_from);
            return Ok(());
        }
        let skip = usize::try_from(new_start - start_src)
            .map_err(|_| MediaError::Corrupt("音频包裁剪偏移溢出。".to_string()))?;
        if skip >= samples.len() {
            self.trim_below(keep_from);
            return Ok(());
        }
        let mut slice = &samples[skip..];
        self.trim_below(keep_from);

        if let Some(last) = self.segments.last() {
            let last_end = last.start_src + last.samples.len() as i64;
            if new_start < last.start_src {
                return Err(MediaError::Corrupt(
                    "音频解码段顺序非法（新包早于已有段）。".to_string(),
                ));
            }
            if new_start < last_end {
                let overlap = (last_end - new_start) as usize;
                if overlap >= slice.len() {
                    return Ok(());
                }
                new_start = last_end;
                slice = &slice[overlap..];
            }
        }
        if slice.is_empty() {
            return Ok(());
        }
        if self.total_segment_frames() + slice.len() > MAX_AUDIO_SEGMENT_FRAMES {
            return Err(MediaError::Corrupt(format!(
                "音频解码缓存帧数超过上限 {MAX_AUDIO_SEGMENT_FRAMES}。"
            )));
        }
        let last_end = self
            .segments
            .last()
            .map(|last| last.start_src + last.samples.len() as i64);
        if last_end == Some(new_start) {
            if let Some(last) = self.segments.last_mut() {
                let needed = last.samples.len() + slice.len();
                if last.samples.capacity() < needed {
                    last.samples.reserve_exact(needed - last.samples.len());
                }
                last.samples.extend_from_slice(slice);
            }
            return Ok(());
        }
        if self.segments.len() >= MAX_AUDIO_SEGMENTS {
            return Err(MediaError::Corrupt(format!(
                "音频解码段数超过上限 {MAX_AUDIO_SEGMENTS}。"
            )));
        }
        self.segments.push(AudioSegment {
            start_src: new_start,
            samples: slice.to_vec(),
        });
        Ok(())
    }

    fn record_tick(&mut self, src: i64, keep_from: i64) -> Result<(), MediaError> {
        if src < keep_from {
            return Ok(());
        }
        match self.ticks.binary_search(&src) {
            Ok(_) => Ok(()),
            Err(index) => {
                if self.ticks.len() >= MAX_AUDIO_TICKS {
                    return Err(MediaError::Corrupt(format!(
                        "音频 STREAMTICK 数超过上限 {MAX_AUDIO_TICKS}。"
                    )));
                }
                self.ticks.insert(index, src);
                Ok(())
            }
        }
    }

    fn lookup_frame(&self, src: i64) -> FrameLookup {
        let seg_index = self
            .segments
            .partition_point(|segment| segment.start_src <= src);
        if seg_index > 0 {
            let segment = &self.segments[seg_index - 1];
            let offset = src - segment.start_src;
            if offset >= 0 {
                if let Some(sample) = segment.samples.get(offset as usize) {
                    return FrameLookup::Value(*sample);
                }
            }
        }
        if src < self.track_first_src {
            return FrameLookup::Zero;
        }
        let gap_index = self.gaps.partition_point(|(_, end)| *end <= src);
        if gap_index < self.gaps.len() {
            let (start, end) = self.gaps[gap_index];
            if start <= src && src < end {
                return FrameLookup::Zero;
            }
        }
        if self.ticks.binary_search(&src).is_ok() {
            return FrameLookup::Zero;
        }
        FrameLookup::Missing
    }

    fn trim_below(&mut self, keep_from: i64) {
        let mut index = 0usize;
        while index < self.segments.len() {
            let segment = &mut self.segments[index];
            let end = segment.start_src + segment.samples.len() as i64;
            if end <= keep_from {
                self.segments.remove(index);
                continue;
            }
            if segment.start_src < keep_from {
                let drop_count = (keep_from - segment.start_src) as usize;
                let remaining = segment.samples.split_off(drop_count);
                segment.samples = remaining;
                segment.start_src = keep_from;
            }
            index += 1;
        }
        let mut gap_index = 0usize;
        while gap_index < self.gaps.len() {
            let (start, end) = self.gaps[gap_index];
            if end <= keep_from {
                self.gaps.remove(gap_index);
                continue;
            }
            if start < keep_from {
                self.gaps[gap_index].0 = keep_from;
            }
            gap_index += 1;
        }
        self.ticks.retain(|tick| *tick >= keep_from);
    }
}

// ── Windows 实现：后台线程 + Source Reader ─────────────────────────────────

#[cfg(windows)]
mod win {
    use super::*;
    use super::super::mf::{
        self, LockedBuffer, MediaFoundation, MediaType, PositionError, SampleRead, SourceReader,
    };
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
    use std::thread::{self, JoinHandle};

    const MAX_STREAMS: u32 = 32;
    /// 顺序读取时向前跳跃超过该阈值才重新调用 SetCurrentPosition，避免重复解码。
    pub(super) const SEEK_FORWARD_THRESHOLD_100NS: i64 = 50_000_000;
    /// 音频定位前预读时长，用于让 AAC 解码器与重采样状态在目标位置前收敛。
    const AUDIO_PREROLL_100NS: i64 = 5_000_000;
    /// 音频顺序读取时允许向前跳过并补齐的最大间隔（1 秒）。
    const AUDIO_FORWARD_SKIP_FRAMES: u64 = SAMPLE_RATE as u64;
    const AUDIO_SEEK_FALLBACK_ATTEMPTS: usize = 12;

    fn error_with_context(error: MediaError, context: &str) -> MediaError {
        match error {
            MediaError::MissingComponent(message) => {
                MediaError::MissingComponent(format!("{context}：{message}"))
            }
            MediaError::Unsupported(message) => {
                MediaError::Unsupported(format!("{context}：{message}"))
            }
            MediaError::Corrupt(message) => {
                MediaError::Corrupt(format!("{context}：{message}"))
            }
            MediaError::Io(message) => MediaError::Io(format!("{context}：{message}")),
            MediaError::InvalidArgument(message) => {
                MediaError::InvalidArgument(format!("{context}：{message}"))
            }
            other => other,
        }
    }

    fn select_stream(
        reader: &SourceReader,
        stream_count: u32,
        chosen: u32,
    ) -> Result<(), MediaError> {
        for index in 0..stream_count {
            reader.set_stream_selection(index, index == chosen)?;
        }
        Ok(())
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct AudioConfig {
        rate: u32,
        channels: usize,
        format: PcmSampleFormat,
    }

    fn parse_audio_config(current: &MediaType) -> Result<AudioConfig, MediaError> {
        let subtype = current
            .get_guid(&mf::MF_MT_SUBTYPE)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少编码子类型。".to_string()))?;
        let is_float = mf::guid_eq(&subtype, &mf::MFAUDIO_FORMAT_FLOAT);
        let is_pcm = mf::guid_eq(&subtype, &mf::MFAUDIO_FORMAT_PCM);
        if !is_float && !is_pcm {
            return Err(MediaError::Unsupported(format!(
                "音频流未解码为 PCM（当前子类型 {}）。",
                mf::audio_codec_name(&subtype)
            )));
        }
        let rate = current
            .get_u32(&mf::MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少采样率。".to_string()))?;
        let channels = current
            .get_u32(&mf::MF_MT_AUDIO_NUM_CHANNELS)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少声道数。".to_string()))?;
        let bits = current
            .get_u32(&mf::MF_MT_AUDIO_BITS_PER_SAMPLE)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少位深。".to_string()))?;
        let format = pcm_format_from(bits, is_float).ok_or_else(|| {
            MediaError::Unsupported(format!("不支持的音频 PCM 位深 {bits}。"))
        })?;
        let channels_usize = channels as usize;
        if channels_usize == 0 || channels_usize > 8 {
            return Err(MediaError::Unsupported(format!(
                "不支持的音频声道数 {channels}。"
            )));
        }
        if !(8_000..=192_000).contains(&rate) {
            return Err(MediaError::Unsupported(format!(
                "不支持的音频采样率 {rate} Hz。"
            )));
        }
        let expected_align = channels_usize * format.bytes_per_sample();
        let block_align = current
            .get_u32(&mf::MF_MT_AUDIO_BLOCK_ALIGNMENT)
            .map(|value| value as usize)
            .unwrap_or(expected_align);
        if block_align != expected_align {
            return Err(MediaError::Unsupported(format!(
                "不支持的音频块对齐 {block_align} 字节（期望 {expected_align}）。"
            )));
        }
        Ok(AudioConfig {
            rate,
            channels: channels_usize,
            format,
        })
    }

    fn make_pcm_media_type(
        mf_runtime: &MediaFoundation,
        is_float: bool,
        rate: u32,
        channels: u32,
    ) -> Result<MediaType, MediaError> {
        let subtype = if is_float {
            &mf::MFAUDIO_FORMAT_FLOAT
        } else {
            &mf::MFAUDIO_FORMAT_PCM
        };
        let bits = if is_float { 32u32 } else { 16u32 };
        let block_align = channels
            .checked_mul(bits / 8)
            .ok_or_else(|| MediaError::Unsupported("音频块对齐溢出。".to_string()))?;
        let avg_bytes = rate
            .checked_mul(block_align)
            .ok_or_else(|| MediaError::Unsupported("音频平均码率溢出。".to_string()))?;
        let media_type = MediaType::new(mf_runtime)?;
        media_type.set_guid(&mf::MF_MT_MAJOR_TYPE, &mf::MFMEDIA_TYPE_AUDIO)?;
        media_type.set_guid(&mf::MF_MT_SUBTYPE, subtype)?;
        media_type.set_u32(&mf::MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        media_type.set_u32(&mf::MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        media_type.set_u32(&mf::MF_MT_AUDIO_BITS_PER_SAMPLE, bits)?;
        media_type.set_u32(&mf::MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
        media_type.set_u32(&mf::MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)?;
        Ok(media_type)
    }

    fn configure_audio(
        mf_runtime: &MediaFoundation,
        reader: &SourceReader,
        stream_index: u32,
        native: &MediaType,
    ) -> Result<(AudioConfig, AudioInfo), MediaError> {
        let source_subtype = native
            .get_guid(&mf::MF_MT_SUBTYPE)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少原始编码子类型。".to_string()))?;
        let source_rate = native
            .get_u32(&mf::MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少原始采样率。".to_string()))?;
        let source_channels = native
            .get_u32(&mf::MF_MT_AUDIO_NUM_CHANNELS)
            .ok_or_else(|| MediaError::Corrupt("音频流缺少原始声道数。".to_string()))?;
        let source_codec = mf::audio_codec_name(&source_subtype);

        let mut candidates: Vec<(bool, u32, u32)> = Vec::new();
        let mut push = |item: (bool, u32, u32)| {
            if !candidates.contains(&item) {
                candidates.push(item);
            }
        };
        if source_channels > 0 && source_channels <= 8 {
            push((false, source_rate, source_channels));
            push((true, source_rate, source_channels));
        }
        push((false, 48_000, 2));
        push((true, 48_000, 2));

        let mut last_error = None;
        let mut chosen = None;
        for (is_float, rate, channels) in candidates {
            if channels == 0 || channels > 8 || !(8_000..=192_000).contains(&rate) {
                continue;
            }
            let media_type = make_pcm_media_type(mf_runtime, is_float, rate, channels)?;
            match reader.set_current_media_type(stream_index, &media_type) {
                Ok(()) => {
                    let current = reader.current_media_type(stream_index)?;
                    match parse_audio_config(&current) {
                        Ok(config) => {
                            chosen = Some(config);
                            break;
                        }
                        Err(error) => {
                            last_error = Some(error_with_context(error, "音频解码输出格式不可用"));
                        }
                    }
                }
                Err(error) => {
                    last_error = Some(error_with_context(error, "配置音频解码输出失败"));
                }
            }
        }
        let config = match chosen {
            Some(config) => config,
            None => {
                let current = reader.current_media_type(stream_index)?;
                match parse_audio_config(&current) {
                    Ok(config) => config,
                    Err(error) => {
                        return Err(last_error.unwrap_or_else(|| {
                            error_with_context(error, "无法把音频流解码为 PCM")
                        }));
                    }
                }
            }
        };
        Ok((
            config,
            AudioInfo {
                codec: source_codec,
                source_sample_rate: source_rate,
                source_channels: u16::try_from(source_channels).unwrap_or(0),
                decoded_sample_rate: config.rate,
                decoded_channels: config.channels as u16,
            },
        ))
    }

    fn parse_aperture(
        media_type: &MediaType,
        frame_w: u32,
        frame_h: u32,
    ) -> Result<Option<(u32, u32, u32, u32)>, MediaError> {
        let mut buffer = [0u8; 16];
        for key in [&mf::MF_MT_MINIMUM_DISPLAY_APERTURE, &mf::MF_MT_GEOMETRIC_APERTURE] {
            if let Some(written) = media_type.get_blob(key, &mut buffer) {
                if written != 16 {
                    return Err(MediaError::Corrupt(format!(
                        "视频显示孔径属性长度 {written} 非法。"
                    )));
                }
                return parse_video_aperture_bytes(&buffer, frame_w, frame_h).map(Some);
            }
        }
        Ok(None)
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct VideoConfig {
        frame_w: u32,
        frame_h: u32,
        stride: i32,
        crop_x: u32,
        crop_y: u32,
        visible_w: u32,
        visible_h: u32,
        rotation_degrees: u16,
        par_num: u32,
        par_den: u32,
        color: ColorParams,
    }

    impl VideoConfig {
        fn parse(native: &MediaType, current: &MediaType) -> Result<(Self, VideoInfo), MediaError> {
            let codec_guid = native
                .get_guid(&mf::MF_MT_SUBTYPE)
                .ok_or_else(|| MediaError::Corrupt("视频流缺少原始编码子类型。".to_string()))?;
            let codec = mf::video_codec_name(&codec_guid);
            let current_size = current
                .get_u64(&mf::MF_MT_FRAME_SIZE)
                .ok_or_else(|| MediaError::Corrupt("视频流缺少输出帧尺寸。".to_string()))?;
            let frame_w = (current_size >> 32) as u32;
            let frame_h = (current_size & 0xFFFF_FFFF) as u32;
            if frame_w == 0
                || frame_h == 0
                || frame_w > MAX_FRAME_DIMENSION
                || frame_h > MAX_FRAME_DIMENSION
            {
                return Err(MediaError::Unsupported(format!(
                    "视频帧尺寸 {frame_w}x{frame_h} 非法或超过单帧上限 {MAX_FRAME_DIMENSION}。"
                )));
            }
            let native_size = native.get_u64(&mf::MF_MT_FRAME_SIZE).and_then(|value| {
                let width = (value >> 32) as u32;
                let height = (value & 0xFFFF_FFFF) as u32;
                (width > 0 && height > 0).then_some((width, height))
            });
            let aperture = match parse_aperture(current, frame_w, frame_h)? {
                Some(area) => Some(area),
                None => parse_aperture(native, frame_w, frame_h)?,
            };
            let (crop_x, crop_y, visible_w, visible_h) = match aperture {
                Some(area) => area,
                None => match native_size {
                    Some((width, height))
                        if width <= frame_w && height <= frame_h =>
                    {
                        (0, 0, width, height)
                    }
                    _ => (0, 0, frame_w, frame_h),
                },
            };
            let rotation_raw = current
                .get_u32(&mf::MF_MT_VIDEO_ROTATION)
                .or_else(|| native.get_u32(&mf::MF_MT_VIDEO_ROTATION))
                .unwrap_or(0);
            let rotation_degrees = match rotation_raw {
                0 => 0u16,
                90 => 90,
                180 => 180,
                270 => 270,
                other => {
                    return Err(MediaError::Unsupported(format!(
                        "不支持的视频旋转角度 {other}°。"
                    )));
                }
            };
            let raw_par = current
                .get_u64(&mf::MF_MT_PIXEL_ASPECT_RATIO)
                .or_else(|| native.get_u64(&mf::MF_MT_PIXEL_ASPECT_RATIO));
            let (mut par_num, mut par_den) = match raw_par {
                Some(value) => ((value >> 32) as u32, (value & 0xFFFF_FFFF) as u32),
                None => (1, 1),
            };
            if par_num == 0 || par_den == 0 {
                par_num = 1;
                par_den = 1;
            }
            let gcd = gcd_u32(par_num, par_den);
            par_num /= gcd;
            par_den /= gcd;
            let (_, _, display_w, display_h) =
                compute_output_size(visible_w, visible_h, rotation_degrees, par_num, par_den)?;
            // 连续布局必须与媒体类型默认步长配对，不再按缓冲长度反推步长。
            let stride = current
                .get_u32(&mf::MF_MT_DEFAULT_STRIDE)
                .ok_or_else(|| MediaError::Corrupt("视频输出媒体类型缺少默认步长。".to_string()))?
                as i32;
            if stride == 0 || stride.unsigned_abs() < frame_w {
                return Err(MediaError::Corrupt(format!(
                    "视频输出步长 {stride} 小于帧宽 {frame_w} 或为 0。"
                )));
            }
            let matrix = current
                .get_u32(&mf::MF_MT_YUV_MATRIX)
                .filter(|value| *value != 0)
                .or_else(|| native.get_u32(&mf::MF_MT_YUV_MATRIX))
                .filter(|value| *value != 0)
                .unwrap_or(0);
            let range = current
                .get_u32(&mf::MF_MT_VIDEO_NOMINAL_RANGE)
                .filter(|value| *value != 0)
                .or_else(|| {
                    native
                        .get_u32(&mf::MF_MT_VIDEO_NOMINAL_RANGE)
                        .filter(|value| *value != 0)
                })
                .unwrap_or(2);
            let color = parse_color_params(matrix, range)?;
            let raw_fps = native
                .get_u64(&mf::MF_MT_FRAME_RATE)
                .or_else(|| current.get_u64(&mf::MF_MT_FRAME_RATE));
            let (fps_num, fps_den) = match raw_fps {
                Some(value) => {
                    let num = (value >> 32) as u32;
                    let den = (value & 0xFFFF_FFFF) as u32;
                    if num > 0 && den > 0 {
                        (num, den)
                    } else {
                        (0, 1)
                    }
                }
                None => (0, 1),
            };
            let info = VideoInfo {
                codec,
                coded_width: visible_w,
                coded_height: visible_h,
                rotation_degrees,
                pixel_aspect_num: par_num,
                pixel_aspect_den: par_den,
                display_width: display_w,
                display_height: display_h,
                frame_rate_num: fps_num,
                frame_rate_den: fps_den,
            };
            Ok((
                Self {
                    frame_w,
                    frame_h,
                    stride,
                    crop_x,
                    crop_y,
                    visible_w,
                    visible_h,
                    rotation_degrees,
                    par_num,
                    par_den,
                    color,
                },
                info,
            ))
        }

        fn check_display(&self, next: &Self) -> Result<(), MediaError> {
            if self.visible_w != next.visible_w || self.visible_h != next.visible_h
                || self.rotation_degrees != next.rotation_degrees
                || self.par_num != next.par_num || self.par_den != next.par_den
            {
                return Err(MediaError::Unsupported(format!(
                    "视频中途改变了显示参数（{}×{}、{}°、像素比 {}:{} → {}×{}、{}°、像素比 {}:{}），暂不支持在同一视频内切换显示参数。",
                    self.visible_w, self.visible_h, self.rotation_degrees, self.par_num, self.par_den,
                    next.visible_w, next.visible_h, next.rotation_degrees, next.par_num, next.par_den,
                )));
            }
            Ok(())
        }

        fn layout(&self) -> Nv12Layout {
            Nv12Layout {
                frame_w: self.frame_w,
                frame_h: self.frame_h,
                stride: self.stride,
                crop_x: self.crop_x,
                crop_y: self.crop_y,
                visible_w: self.visible_w,
                visible_h: self.visible_h,
            }
        }
    }

    #[test]
    fn nv12_layout_changes_preserve_visible_geometry() {
        let base = VideoConfig {
            frame_w: 1920, frame_h: 1080, stride: 1920, crop_x: 0, crop_y: 0,
            visible_w: 1920, visible_h: 1080, rotation_degrees: 0,
            par_num: 1, par_den: 1, color: parse_color_params(1, 2).unwrap(),
        };
        let mut next = base.clone();
        next.frame_h = 1088;
        next.stride = 2048;
        next.color = parse_color_params(2, 2).unwrap();
        base.check_display(&next).unwrap();
        next.visible_h = 1088;
        assert!(base.check_display(&next).is_err());
        next.visible_h = 1080;
        next.rotation_degrees = 90;
        assert!(base.check_display(&next).is_err());
        next.rotation_degrees = 0;
        next.par_num = 2;
        assert!(base.check_display(&next).is_err());
    }

    fn configure_video(
        mf_runtime: &MediaFoundation,
        reader: &SourceReader,
        stream_index: u32,
        native: &MediaType,
    ) -> Result<(VideoConfig, VideoInfo), MediaError> {
        let output_type = MediaType::new(mf_runtime)?;
        output_type.set_guid(&mf::MF_MT_MAJOR_TYPE, &mf::MFMEDIA_TYPE_VIDEO)?;
        output_type.set_guid(&mf::MF_MT_SUBTYPE, &mf::MFVIDEO_FORMAT_NV12)?;
        reader
            .set_current_media_type(stream_index, &output_type)
            .map_err(|error| error_with_context(error, "配置视频 NV12 解码输出失败"))?;
        let current = reader.current_media_type(stream_index)?;
        let current_subtype = current
            .get_guid(&mf::MF_MT_SUBTYPE)
            .ok_or_else(|| MediaError::Corrupt("视频输出缺少媒体子类型。".to_string()))?;
        if !mf::guid_eq(&current_subtype, &mf::MFVIDEO_FORMAT_NV12) {
            return Err(MediaError::Unsupported(format!(
                "视频解码器协商出的输出格式不是 NV12，而是 {}。",
                mf::video_codec_name(&current_subtype)
            )));
        }
        VideoConfig::parse(native, &current)
    }

    struct SampleFrame {
        // 确定当前帧的呈现区间要预读下一帧，届时解码器的行距和颜色参数可能已更新。
        config: VideoConfig,
        sample: mf::Sample,
        pts_100ns: i64,
        duration_100ns: i64,
    }

    struct CachedFrame {
        pts_100ns: i64,
        duration_100ns: i64,
        width: u32,
        height: u32,
        stride: u32,
        bgra: Vec<u8>,
    }

    enum DecodeAttempt {
        Frame,
        EmptyOrOvershot { first_pts_100ns: Option<i64> },
    }

    struct VideoStream {
        reader: SourceReader,
        stream_index: u32,
        config: VideoConfig,
        first_pts_100ns: i64,
        anchor_100ns: Option<i64>,
        format_error: Option<MediaError>,
        cached: Option<CachedFrame>,
        lookahead: Option<SampleFrame>,
        eos: bool,
    }

    impl VideoStream {
        fn refresh_format(&mut self, initial_info: Option<&mut VideoInfo>) -> Result<(), MediaError> {
            let current = self.reader.current_media_type(self.stream_index)?;
            let subtype = current
                .get_guid(&mf::MF_MT_SUBTYPE)
                .ok_or_else(|| MediaError::Corrupt("视频输出缺少媒体子类型。".to_string()))?;
            if !mf::guid_eq(&subtype, &mf::MFVIDEO_FORMAT_NV12) {
                return Err(MediaError::Unsupported(format!(
                    "视频解码格式在读取过程中发生变化，当前输出子类型 {} 不是 NV12。",
                    mf::video_codec_name(&subtype)
                )));
            }
            let native = self.reader.native_media_type(self.stream_index)?.ok_or_else(|| {
                MediaError::Corrupt("视频流缺少原始媒体类型。".to_string())
            })?;
            let (refreshed, info) = VideoConfig::parse(&native, &current)?;
            if let Some(initial) = initial_info {
                // H.264 解码器可能直到首个样本才给出最终尺寸与裁剪孔径。
                *initial = info;
            } else {
                self.config.check_display(&refreshed)?;
            }
            self.config = refreshed;
            Ok(())
        }

        fn clear_run(&mut self) {
            self.cached = None;
            self.lookahead = None;
            self.eos = false;
            self.anchor_100ns = None;
        }

        fn seek_position(&mut self, time_100ns: i64) -> Result<(), PositionError> {
            self.clear_run();
            self.reader.set_position(time_100ns)?;
            self.anchor_100ns = Some(time_100ns);
            Ok(())
        }

        fn read_sample_frame(
            &mut self,
            mut initial_info: Option<&mut VideoInfo>,
        ) -> Result<Option<SampleFrame>, MediaError> {
            let mut empty_events = 0usize;
            loop {
                let mut changed = false;
                let read = self.reader.read_sample(self.stream_index, &mut changed);
                if changed {
                    if let Err(error) = self.refresh_format(initial_info.as_deref_mut()) {
                        self.clear_run();
                        self.format_error = Some(error.clone());
                        // Preserve a read failure even when it also signals a format change.
                        return Err(read.err().unwrap_or(error));
                    }
                }
                match read? {
                    SampleRead::EndOfStream => {
                        self.eos = true;
                        return Ok(None);
                    }
                    SampleRead::StreamTick { .. } => {
                        empty_events += 1;
                        if empty_events > MAX_VIDEO_EMPTY_EVENTS {
                            return Err(MediaError::Corrupt(
                                "视频流持续返回空档事件，未能读取样本。".to_string(),
                            ));
                        }
                    }
                    SampleRead::Sample {
                        sample,
                        pts_100ns,
                        duration_100ns,
                    } => {
                        return Ok(Some(SampleFrame {
                            config: self.config.clone(),
                            sample,
                            pts_100ns,
                            duration_100ns,
                        }));
                    }
                }
            }
        }

        fn copy_cached(&self, out: &mut BgraFrame) -> Result<(), MediaError> {
            let Some(cached) = self.cached.as_ref() else {
                return Err(MediaError::Corrupt("视频帧缓存缺失。".to_string()));
            };
            out.width = cached.width;
            out.height = cached.height;
            out.stride = cached.stride;
            out.pts_us = us_ceil_from_100ns(cached.pts_100ns);
            out.duration_us = us_from_100ns(cached.duration_100ns);
            out.bgra.resize(cached.bgra.len(), 0);
            out.bgra.copy_from_slice(&cached.bgra);
            Ok(())
        }

        fn finish_frame(
            &mut self,
            frame: SampleFrame,
            out: &mut BgraFrame,
        ) -> Result<(), MediaError> {
            let locked: LockedBuffer = frame.sample.lock_contiguous(MAX_VIDEO_SAMPLE_BYTES)?;
            let mut bgra = self
                .cached
                .take()
                .map(|cached| cached.bgra)
                .unwrap_or_default();
            let (width, height) = convert_nv12_to_bgra(
                locked.as_slice(),
                &frame.config.layout(),
                frame.config.rotation_degrees,
                frame.config.par_num,
                frame.config.par_den,
                frame.config.color,
                &mut bgra,
            )?;
            drop(locked);
            let stride = width
                .checked_mul(4)
                .ok_or_else(|| MediaError::Unsupported("输出帧步长溢出。".to_string()))?;
            self.cached = Some(CachedFrame {
                pts_100ns: frame.pts_100ns,
                duration_100ns: frame.duration_100ns,
                width,
                height,
                stride,
                bgra,
            });
            self.copy_cached(out)
        }

        fn decode_forward(
            &mut self,
            target_100ns: i64,
            mut candidate: SampleFrame,
            out: &mut BgraFrame,
        ) -> Result<(), MediaError> {
            loop {
                let next = if self.eos {
                    None
                } else {
                    self.read_sample_frame(None)?
                };
                match next {
                    Some(frame) if frame.pts_100ns <= target_100ns => {
                        candidate = frame;
                    }
                    Some(frame) => {
                        self.lookahead = Some(frame);
                        return self.finish_frame(candidate, out);
                    }
                    None => return self.finish_frame(candidate, out),
                }
            }
        }

        fn decode_attempt(
            &mut self,
            target_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<DecodeAttempt, MediaError> {
            let mut candidate: Option<SampleFrame> = None;
            loop {
                let next = if let Some(frame) = self.lookahead.take() {
                    Some(frame)
                } else if self.eos {
                    None
                } else {
                    self.read_sample_frame(None)?
                };
                match next {
                    Some(frame) if frame.pts_100ns <= target_100ns => {
                        candidate = Some(frame);
                    }
                    Some(frame) => {
                        if let Some(cand) = candidate {
                            self.lookahead = Some(frame);
                            self.finish_frame(cand, out)?;
                            return Ok(DecodeAttempt::Frame);
                        }
                        return Ok(DecodeAttempt::EmptyOrOvershot {
                            first_pts_100ns: Some(frame.pts_100ns),
                        });
                    }
                    None => {
                        if let Some(cand) = candidate {
                            self.finish_frame(cand, out)?;
                            return Ok(DecodeAttempt::Frame);
                        }
                        return Ok(DecodeAttempt::EmptyOrOvershot {
                            first_pts_100ns: None,
                        });
                    }
                }
            }
        }

        fn seek_anchors(target_100ns: i64) -> impl Iterator<Item = i64> {
            let earlier = (0..MAX_VIDEO_SEEK_FALLBACK_ATTEMPTS)
                .map(move |attempt| target_100ns - (10_000_000_i64 << attempt))
                .take_while(|&anchor| anchor > 0);
            std::iter::once(target_100ns)
                .chain(earlier)
                .chain((target_100ns > 0).then_some(0))
        }

        #[cfg(test)]
        fn seek(&mut self, target_100ns: i64) -> Result<(), MediaError> {
            if let Some(error) = &self.format_error {
                return Err(error.clone());
            }
            for anchor in Self::seek_anchors(target_100ns) {
                match self.seek_position(anchor) {
                    Err(PositionError::InvalidPosition(_)) if anchor > 0 => continue,
                    result => return result.map_err(MediaError::from),
                }
            }
            unreachable!("视频定位锚点总是包含 0");
        }

        fn decode_fresh_with_fallback(
            &mut self,
            target_100ns: i64,
            reposition: bool,
            out: &mut BgraFrame,
        ) -> Result<(), MediaError> {
            let mut last_first_pts = None;
            let mut last_position_error = None;
            for (attempt, anchor) in Self::seek_anchors(target_100ns).enumerate() {
                if reposition || attempt != 0 {
                    match self.seek_position(anchor) {
                        Ok(()) => {}
                        Err(PositionError::InvalidPosition(error)) => {
                            last_position_error = Some(error);
                            continue;
                        }
                        Err(PositionError::Other(error)) => return Err(error),
                    }
                }
                match self.decode_attempt(target_100ns, out)? {
                    DecodeAttempt::Frame => return Ok(()),
                    DecodeAttempt::EmptyOrOvershot { first_pts_100ns } => {
                        last_first_pts = first_pts_100ns.or(last_first_pts);
                    }
                }
            }
            Err(last_position_error.unwrap_or_else(|| MediaError::Corrupt(format!(
                "视频流在目标时刻 {}us 及更早锚点均未找到 PTS<=目标的帧（首样本 PTS={:?}，可能视频轨尾定位失败或流损坏）。",
                us_ceil_from_100ns(target_100ns),
                last_first_pts
            ))))
        }

        fn frame_at_100ns(
            &mut self,
            target_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<(), MediaError> {
            if let Some(error) = &self.format_error {
                return Err(error.clone());
            }
            let result = self.frame_at_inner(target_100ns, out);
            if result.is_err() && !matches!(result, Err(MediaError::BeforeStart { .. })) {
                self.clear_run();
            }
            result
        }

        fn frame_at_inner(
            &mut self,
            target_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<(), MediaError> {
            if target_100ns < self.first_pts_100ns {
                return Err(MediaError::BeforeStart {
                    first_pts_100ns: self.first_pts_100ns,
                });
            }
            if let Some(cached_pts) = self.cached.as_ref().map(|cached| cached.pts_100ns) {
                if target_100ns < cached_pts {
                    return self.decode_fresh_with_fallback(target_100ns, true, out);
                }
                let next_pts = self.lookahead.as_ref().map(|frame| frame.pts_100ns);
                if let Some(next_pts) = next_pts {
                    if target_100ns < next_pts {
                        return self.copy_cached(out);
                    }
                    if target_100ns - next_pts > SEEK_FORWARD_THRESHOLD_100NS {
                        return self.decode_fresh_with_fallback(target_100ns, true, out);
                    }
                    let candidate = self.lookahead.take().expect("lookahead 已检查存在");
                    return self.decode_forward(target_100ns, candidate, out);
                }
                if self.eos {
                    return self.copy_cached(out);
                }
                let next = self.read_sample_frame(None)?;
                match next {
                    None => return self.copy_cached(out),
                    Some(frame) if frame.pts_100ns > target_100ns => {
                        self.lookahead = Some(frame);
                        return self.copy_cached(out);
                    }
                    Some(frame) => {
                        if target_100ns - frame.pts_100ns > SEEK_FORWARD_THRESHOLD_100NS {
                            return self.decode_fresh_with_fallback(target_100ns, true, out);
                        }
                        return self.decode_forward(target_100ns, frame, out);
                    }
                }
            }
            let reposition = self.anchor_100ns.map_or(true, |anchor| {
                target_100ns < anchor
                    || target_100ns.saturating_sub(anchor) > SEEK_FORWARD_THRESHOLD_100NS
            });
            self.decode_fresh_with_fallback(target_100ns, reposition, out)
        }
    }

    enum AudioEvent {
        Packet {
            pts_100ns: i64,
            start_src: i64,
            samples: Vec<[f32; 2]>,
        },
        Tick {
            src: i64,
        },
        EndOfStream,
    }

    struct AudioStream {
        reader: SourceReader,
        stream_index: u32,
        config: AudioConfig,
        format_error: Option<MediaError>,
        frames: AudioSparseFrames,
        eos: bool,
        next_out: u64,
    }

    impl AudioStream {
        fn new(reader: SourceReader, stream_index: u32, config: AudioConfig) -> Self {
            Self {
                reader,
                stream_index,
                config,
                format_error: None,
                frames: AudioSparseFrames::new(),
                eos: false,
                next_out: 0,
            }
        }

        fn validate_format(&self) -> Result<(), MediaError> {
            let current = self.reader.current_media_type(self.stream_index)?;
            let refreshed = parse_audio_config(&current)?;
            if refreshed != self.config {
                return Err(MediaError::Unsupported(
                    "音频解码格式在读取过程中发生变化；当前读取器不支持动态切换。".to_string(),
                ));
            }
            Ok(())
        }

        fn read_next_event(&mut self) -> Result<AudioEvent, MediaError> {
            let mut changed = false;
            let read = self.reader.read_sample(self.stream_index, &mut changed);
            if changed {
                if let Err(error) = self.validate_format() {
                    self.format_error = Some(error.clone());
                    return Err(read.err().unwrap_or(error));
                }
            }
            match read? {
                SampleRead::EndOfStream => Ok(AudioEvent::EndOfStream),
                SampleRead::StreamTick { pts_100ns } => {
                    let src = pts_100ns_to_src_frame(pts_100ns, self.config.rate)?;
                    Ok(AudioEvent::Tick { src })
                }
                SampleRead::Sample {
                    sample, pts_100ns, ..
                } => {
                    let chunk_start = pts_100ns_to_src_frame(pts_100ns, self.config.rate)?;
                    let locked = sample.lock_contiguous(MAX_AUDIO_SAMPLE_BYTES)?;
                    let data = locked.as_slice();
                    let sample_bytes = self.config.format.bytes_per_sample();
                    let frame_bytes = self
                        .config
                        .channels
                        .checked_mul(sample_bytes)
                        .ok_or_else(|| MediaError::Corrupt("音频帧字节数溢出。".to_string()))?;
                    if data.len() % frame_bytes != 0 {
                        return Err(MediaError::Corrupt(format!(
                            "PCM 样本字节数 {} 不是帧对齐（{} 字节/帧）。",
                            data.len(),
                            frame_bytes
                        )));
                    }
                    let frame_count = data.len() / frame_bytes;
                    if frame_count == 0 {
                        return Err(MediaError::Corrupt(
                            "音频样本不包含完整 PCM 帧。".to_string(),
                        ));
                    }
                    if frame_count > MAX_AUDIO_CHUNK_FRAMES {
                        return Err(MediaError::Corrupt(format!(
                            "音频单包帧数 {frame_count} 超过上限 {MAX_AUDIO_CHUNK_FRAMES}。"
                        )));
                    }
                    let mut samples = Vec::with_capacity(frame_count);
                    let produced = decode_pcm_chunk_to_stereo_into(
                        data,
                        self.config.channels,
                        self.config.format,
                        &mut samples,
                    )?;
                    drop(locked);
                    if produced != frame_count {
                        return Err(MediaError::Corrupt(
                            "音频 PCM 解码帧数与缓冲长度不一致。".to_string(),
                        ));
                    }
                    Ok(AudioEvent::Packet {
                        pts_100ns,
                        start_src: chunk_start,
                        samples,
                    })
                }
            }
        }

        fn prime_first_chunk(&mut self) -> Result<Option<i64>, MediaError> {
            let mut events = 0usize;
            loop {
                events += 1;
                if events > MAX_AUDIO_READ_EVENTS_PER_CALL {
                    return Err(MediaError::Corrupt(
                        "音频探测读取事件数超过上限。".to_string(),
                    ));
                }
                match self.read_next_event()? {
                    AudioEvent::EndOfStream => {
                        self.eos = true;
                        return Ok(None);
                    }
                        AudioEvent::Tick { src } => {
                        self.frames.record_tick(src, 0)?;
                    }
                    AudioEvent::Packet {
                        pts_100ns,
                        start_src,
                        samples,
                    } => {
                        self.frames.track_first_src = start_src.max(0);
                        self.frames.append_packet(start_src, samples, 0)?;
                        return Ok(Some(pts_100ns));
                    }
                }
            }
        }

        fn source_index_floor(&self, sample_48k: u64) -> Result<i64, MediaError> {
            src_pos_for_output_sample(sample_48k, self.config.rate).map(|(index, _)| index)
        }

        fn clear_run(&mut self) {
            self.frames.reset_run();
            self.eos = false;
        }

        fn requested_range_pre_packet_zero(
            &self,
            start_sample: u64,
            desired_end: u64,
            packet_start: i64,
        ) -> Result<bool, MediaError> {
            let mut sample = start_sample;
            while sample < desired_end {
                let (index, frac) = src_pos_for_output_sample(sample, self.config.rate)?;
                if index >= packet_start {
                    break;
                }
                if !matches!(self.frames.lookup_frame(index), FrameLookup::Zero) {
                    return Ok(false);
                }
                if frac > 0 && index + 1 < packet_start {
                    if !matches!(self.frames.lookup_frame(index + 1), FrameLookup::Zero) {
                        return Ok(false);
                    }
                }
                sample += 1;
            }
            Ok(true)
        }

        fn seek_to_sample(
            &mut self,
            start_sample: u64,
            desired_end: u64,
        ) -> Result<(), MediaError> {
            let target_ticks_i128 =
                i128::from(start_sample) * 10_000_000 / i128::from(SAMPLE_RATE);
            let target_ticks = i64::try_from(target_ticks_i128)
                .map_err(|_| MediaError::Corrupt("音频定位时间溢出。".to_string()))?;
            let needed_src = self.source_index_floor(start_sample)?;
            if needed_src < self.frames.track_first_src {
                self.reader.set_position(0)?;
                self.clear_run();
                self.next_out = start_sample;
                return Ok(());
            }
            let mut anchors = Vec::new();
            let mut step: i128 = i128::from(AUDIO_PREROLL_100NS);
            for _ in 0..AUDIO_SEEK_FALLBACK_ATTEMPTS {
                let anchor_i128 = (i128::from(target_ticks) - step).max(0);
                let anchor = i64::try_from(anchor_i128)
                    .map_err(|_| MediaError::Corrupt("音频定位坐标溢出。".to_string()))?;
                if anchors.last().copied() != Some(anchor) {
                    anchors.push(anchor);
                }
                if anchor == 0 {
                    break;
                }
                step = step.saturating_mul(4);
            }
            if anchors.last().copied() != Some(0) {
                anchors.push(0);
            }
            let mut last_failure = String::new();
            for anchor in anchors {
                self.reader.set_position(anchor)?;
                self.clear_run();
                self.next_out = start_sample;
                let keep_from = needed_src;
                let mut validation_events = 0usize;
                loop {
                    validation_events += 1;
                    if validation_events > MAX_AUDIO_READ_EVENTS_PER_CALL {
                        return Err(MediaError::Corrupt(
                            "音频定位校验读取事件数超过上限。".to_string(),
                        ));
                    }
                    match self.read_next_event()? {
                        AudioEvent::EndOfStream => {
                            self.eos = true;
                            last_failure = format!(
                                "锚点 {anchor} 在目标样本 {start_sample} 前到达流尾且未读到音频包"
                            );
                            break;
                        }
                        AudioEvent::Tick { src } => {
                            self.frames.record_tick(src, keep_from)?;
                            self.frames.trim_below(keep_from);
                        }
                        AudioEvent::Packet {
                            pts_100ns: _,
                            start_src,
                            samples,
                        } => {
                            let first_packet = !self.frames.run_has_packet;
                            self.frames.append_packet(start_src, samples, keep_from)?;
                            if first_packet {
                                if start_src <= needed_src
                                    || self.requested_range_pre_packet_zero(
                                        start_sample,
                                        desired_end,
                                        start_src,
                                    )?
                                {
                                    return Ok(());
                                }
                                last_failure = format!(
                                    "锚点 {anchor} 首包起点 {start_src} 晚于目标源帧 {needed_src}（样本 {start_sample}）"
                                );
                                break;
                            }
                        }
                    }
                }
            }
            self.clear_run();
            Err(MediaError::Corrupt(format!(
                "音频定位未能覆盖目标区间且未证明缺失为空档：{last_failure}"
            )))
        }

        fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            total_samples: u64,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            if let Some(error) = &self.format_error {
                return Err(error.clone());
            }
            let result = self.pcm_at_inner(start_sample, frames, total_samples, out);
            if result.is_err() {
                self.clear_run();
                self.next_out = u64::MAX;
            }
            result
        }

        fn pcm_at_inner(
            &mut self,
            start_sample: u64,
            frames: usize,
            total_samples: u64,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            if start_sample >= total_samples {
                out.clear();
                return Ok(PcmChunk {
                    frames: 0,
                    status: PcmStatus::Eof,
                    start_sample,
                });
            }
            let end = start_sample
                .checked_add(frames as u64)
                .ok_or_else(|| MediaError::InvalidArgument("样本区间溢出。".to_string()))?;
            let desired_end = end.min(total_samples);
            let want = (desired_end - start_sample) as usize;
            if frames == 0 || want == 0 {
                out.clear();
                return Ok(PcmChunk {
                    frames: 0,
                    status: PcmStatus::Eof,
                    start_sample,
                });
            }
            out.clear();
            out.reserve_exact(want.saturating_mul(2));
            if start_sample < self.next_out
                || start_sample > self.next_out.saturating_add(AUDIO_FORWARD_SKIP_FRAMES)
            {
                self.seek_to_sample(start_sample, desired_end)?;
            }
            let mut read_events = 0usize;
            let mut no_progress_events = 0usize;
            let mut span_min = i64::MAX;
            let mut span_max = i64::MIN;
            let max_span = i64::from(self.config.rate) * MAX_AUDIO_DECODE_SPAN_SECONDS;
            'generate: while self.next_out < desired_end {
                let sample_index = self.next_out;
                let (src_index, frac) =
                    src_pos_for_output_sample(sample_index, self.config.rate)?;
                let required = if frac == 0 {
                    [Some(src_index), None]
                } else {
                    [Some(src_index), Some(src_index + 1)]
                };
                let mut resolved = [[0.0f32; 2]; 2];
                for (slot, maybe_index) in required.iter().enumerate() {
                    let Some(index) = *maybe_index else {
                        continue;
                    };
                    loop {
                        match self.frames.lookup_frame(index) {
                            FrameLookup::Value(sample) => {
                                resolved[slot] = sample;
                                break;
                            }
                            FrameLookup::Zero => {
                                resolved[slot] = [0.0, 0.0];
                                break;
                            }
                            FrameLookup::Missing => {
                                if self.eos {
                                    break 'generate;
                                }
                                if read_events >= MAX_AUDIO_READ_EVENTS_PER_CALL {
                                    return Err(MediaError::Corrupt(format!(
                                        "音频单次读取事件数超过上限 {MAX_AUDIO_READ_EVENTS_PER_CALL}。"
                                    )));
                                }
                                if no_progress_events >= MAX_AUDIO_NO_PROGRESS_EVENTS {
                                    return Err(MediaError::Corrupt(format!(
                                        "音频解码连续 {MAX_AUDIO_NO_PROGRESS_EVENTS} 个事件没有 PTS 进展。"
                                    )));
                                }
                                read_events += 1;
                                let keep_from = self.source_index_floor(self.next_out)?;
                                let previous_high = self.frames.run_last_end_src;
                                let previous_tick_high =
                                    self.frames.ticks.last().copied().unwrap_or(i64::MIN);
                                match self.read_next_event()? {
                                    AudioEvent::EndOfStream => {
                                        self.eos = true;
                                        no_progress_events += 1;
                                    }
                                    AudioEvent::Tick { src } => {
                                        let progressed =
                                            src > previous_high || src > previous_tick_high;
                                        if progressed {
                                            no_progress_events = 0;
                                        } else {
                                            no_progress_events += 1;
                                        }
                                        self.frames.record_tick(src, keep_from)?;
                                        self.frames.trim_below(keep_from);
                                    }
                                    AudioEvent::Packet {
                                        pts_100ns: _,
                                        start_src,
                                        samples,
                                    } => {
                                        let frame_len = i64::try_from(samples.len())
                                            .map_err(|_| {
                                                MediaError::Corrupt(
                                                    "音频包帧数溢出。".to_string(),
                                                )
                                            })?;
                                        let end_src =
                                            start_src.checked_add(frame_len).ok_or_else(|| {
                                                MediaError::Corrupt(
                                                    "音频包结束坐标溢出。".to_string(),
                                                )
                                            })?;
                                        let progressed =
                                            end_src > previous_high || start_src > previous_tick_high;
                                        if progressed {
                                            no_progress_events = 0;
                                        } else {
                                            no_progress_events += 1;
                                        }
                                        span_min = span_min.min(start_src);
                                        span_max = span_max.max(end_src);
                                        if span_max > span_min && span_max - span_min > max_span {
                                            return Err(MediaError::Corrupt(format!(
                                                "音频单次解码跨度 {} 源帧超过上限 {} 源帧。",
                                                span_max - span_min,
                                                max_span
                                            )));
                                        }
                                        self.frames.append_packet(
                                            start_src, samples, keep_from,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                }
                let value = if frac == 0 {
                    resolved[0]
                } else {
                    interpolate_stereo(resolved[0], resolved[1], frac)
                };
                if sample_index >= start_sample {
                    out.push(value[0].clamp(-1.0, 1.0));
                    out.push(value[1].clamp(-1.0, 1.0));
                }
                self.next_out += 1;
                let keep_from = self.source_index_floor(self.next_out)?;
                self.frames.trim_below(keep_from);
            }
            let available = out.len() / 2;
            let status = if available < frames {
                PcmStatus::Eof
            } else {
                PcmStatus::Data
            };
            Ok(PcmChunk {
                frames: available,
                status,
                start_sample,
            })
        }
    }

    /// 由导入线程独占 COM，沿初始解码位置顺读，不用 seek 或标称帧率枚举 PTS。
    pub(super) fn scan_video(
        path: &Path,
        max_frames: usize,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<VideoScan>, MediaError> {
        if cancelled() {
            return Ok(None);
        }
        validate_media_file(path)?;
        let mf_runtime = MediaFoundation::start()?;
        let mut session = Session::open(&mf_runtime, path, true, false)?;
        let video = session.video.as_mut().ok_or(MediaError::NoVideo)?;
        let mut video_pts_100ns = Vec::new();
        let mut next = video.lookahead.take();
        loop {
            if cancelled() {
                return Ok(None);
            }
            let frame = match next.take() {
                Some(frame) => frame,
                None => match video.read_sample_frame(None)? {
                    Some(frame) => frame,
                    None => break,
                },
            };
            let pts = frame.pts_100ns;
            if pts < 0 || pts as u64 >= session.duration_100ns {
                return Err(MediaError::Unsupported(format!(
                    "视频 PTS {pts} 超出时间轴可表示的源区间 [0, {})。",
                    session.duration_100ns
                )));
            }
            if video_pts_100ns
                .last()
                .is_some_and(|&previous| pts <= previous)
            {
                return Err(MediaError::Corrupt(format!("视频 PTS {pts} 未严格递增。")));
            }
            if video_pts_100ns.len() == max_frames {
                return Err(MediaError::Unsupported(format!(
                    "视频帧数超过导入上限 {max_frames}。"
                )));
            }
            let locked = frame.sample.lock_contiguous(MAX_VIDEO_SAMPLE_BYTES)?;
            Nv12View::new(locked.as_slice(), &frame.config.layout())?;
            video_pts_100ns.push(pts);
        }
        Ok(Some(VideoScan {
            #[cfg(test)]
            info: session.info,
            duration_100ns: session.duration_100ns,
            video_pts_100ns,
        }))
    }

    struct Session {
        info: MediaInfo,
        duration_100ns: u64,
        video: Option<VideoStream>,
        audio: Option<AudioStream>,
    }

    impl Session {
        fn open(
            mf_runtime: &MediaFoundation,
            path: &Path,
            require_source_duration: bool,
            with_audio: bool,
        ) -> Result<Self, MediaError> {
            let source = SourceReader::open(mf_runtime, path)?;
            let mut stream_count = 0u32;
            let mut video_native: Option<(u32, MediaType)> = None;
            let mut audio_native: Option<(u32, MediaType)> = None;
            for stream in 0..MAX_STREAMS {
                let Some(media_type) = source.native_media_type(stream)? else {
                    break;
                };
                stream_count = stream + 1;
                let Some(major) = media_type.get_guid(&mf::MF_MT_MAJOR_TYPE) else {
                    continue;
                };
                if mf::guid_eq(&major, &mf::MFMEDIA_TYPE_VIDEO) {
                    if video_native.is_none() {
                        video_native = Some((stream, media_type));
                    }
                } else if with_audio && mf::guid_eq(&major, &mf::MFMEDIA_TYPE_AUDIO) {
                    if audio_native.is_none() {
                        audio_native = Some((stream, media_type));
                    }
                }
            }
            if !with_audio && video_native.is_none() {
                return Err(MediaError::NoVideo);
            }
            if video_native.is_none() && audio_native.is_none() {
                return Err(MediaError::Unsupported(format!(
                    "媒体文件中没有视频或音频流：{}",
                    path.display()
                )));
            }
            let duration_100ns = source
                .presentation_duration(mf::MF_SOURCE_READER_MEDIASOURCE)
                .or_else(|| {
                    if require_source_duration {
                        return None;
                    }
                    video_native
                        .as_ref()
                        .and_then(|(index, _)| source.presentation_duration(*index))
                        .or_else(|| {
                            audio_native
                                .as_ref()
                                .and_then(|(index, _)| source.presentation_duration(*index))
                        })
                })
                .ok_or_else(|| MediaError::Corrupt("无法从媒体源探测时长。".to_string()))?;
            let (duration_us, total_samples_48k) = duration_us_and_samples(duration_100ns)?;
            if i64::try_from(duration_100ns).is_err() {
                return Err(MediaError::Unsupported(
                    "媒体时长超出可处理范围。".to_string(),
                ));
            }

            let mut source_slot = Some(source);
            let mut video = None;
            let mut video_info = None;
            let mut audio = None;
            let mut audio_info = None;
            let mut first_video_pts_us = None;
            let mut first_audio_pts_100ns = None;

            if let Some((video_index, video_type)) = video_native.take() {
                let video_reader = source_slot.take().expect("主读取器必存在");
                select_stream(&video_reader, stream_count, video_index)?;
                let (config, mut info) =
                    configure_video(mf_runtime, &video_reader, video_index, &video_type)?;
                let mut stream = VideoStream {
                    reader: video_reader,
                    stream_index: video_index,
                    config,
                    first_pts_100ns: 0,
                    anchor_100ns: Some(0),
                    format_error: None,
                    cached: None,
                    lookahead: None,
                    eos: false,
                };
                let first = stream.read_sample_frame(Some(&mut info))?.ok_or_else(|| {
                    MediaError::Corrupt("视频流没有可解码帧。".to_string())
                })?;
                stream.first_pts_100ns = first.pts_100ns;
                stream.anchor_100ns = Some(first.pts_100ns);
                first_video_pts_us = Some(us_ceil_from_100ns(first.pts_100ns));
                stream.lookahead = Some(first);
                video = Some(stream);
                video_info = Some(info);
                if let Some((audio_index, audio_type)) = audio_native.take() {
                    let audio_reader = SourceReader::open(mf_runtime, path)?;
                    select_stream(&audio_reader, stream_count, audio_index)?;
                    let (config, info) =
                        configure_audio(mf_runtime, &audio_reader, audio_index, &audio_type)?;
                    let mut stream = AudioStream::new(audio_reader, audio_index, config);
                    let first_pts_100ns = stream.prime_first_chunk()?.ok_or_else(|| {
                        MediaError::Corrupt("音频流没有可解码样本。".to_string())
                    })?;
                    first_audio_pts_100ns = Some(first_pts_100ns);
                    audio = Some(stream);
                    audio_info = Some(info);
                }
            } else if let Some((audio_index, audio_type)) = audio_native.take() {
                let audio_reader = source_slot.take().expect("主读取器必存在");
                select_stream(&audio_reader, stream_count, audio_index)?;
                let (config, info) =
                    configure_audio(mf_runtime, &audio_reader, audio_index, &audio_type)?;
                let mut stream = AudioStream::new(audio_reader, audio_index, config);
                let first_pts_100ns = stream.prime_first_chunk()?.ok_or_else(|| {
                    MediaError::Corrupt("音频流没有可解码样本。".to_string())
                })?;
                first_audio_pts_100ns = Some(first_pts_100ns);
                audio = Some(stream);
                audio_info = Some(info);
            }

            Ok(Self {
                info: MediaInfo {
                    duration_us,
                    total_samples_48k,
                    first_video_pts_us,
                    first_audio_pts_us: first_audio_pts_100ns.map(us_ceil_from_100ns),
                    video: video_info,
                    audio: audio_info,
                },
                duration_100ns,
                video,
                audio,
            })
        }

        #[cfg(test)]
        fn seek(&mut self, source_us: i64) -> Result<(), MediaError> {
            if source_us < 0 {
                return Err(MediaError::InvalidArgument(
                    "seek 源时间不能为负。".to_string(),
                ));
            }
            let target_100ns = source_us
                .checked_mul(10)
                .ok_or_else(|| MediaError::InvalidArgument("定位时间溢出。".to_string()))?;
            if i128::from(target_100ns) >= i128::from(self.duration_100ns) {
                return Err(MediaError::Eof);
            }
            let Some(video) = self.video.as_mut() else {
                return Err(MediaError::NoVideo);
            };
            video.seek(target_100ns)
        }

        fn frame_at_100ns(
            &mut self,
            target_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, MediaError> {
            if target_100ns < 0 {
                return Err(MediaError::InvalidArgument(
                    "frame_at 源时间不能为负。".to_string(),
                ));
            }
            if i128::from(target_100ns) >= i128::from(self.duration_100ns) {
                return Err(MediaError::Eof);
            }
            let Some(video) = self.video.as_mut() else {
                return Err(MediaError::NoVideo);
            };
            video.frame_at_100ns(target_100ns, out)?;
            let frame = video
                .cached
                .as_ref()
                .ok_or_else(|| MediaError::Corrupt("视频帧缓存缺失。".to_string()))?;
            Ok(VideoFrameTiming {
                pts_100ns: frame.pts_100ns,
                duration_100ns: frame.duration_100ns,
            })
        }

        fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            let total = self.info.total_samples_48k;
            if frames == 0 {
                out.clear();
                let status = if start_sample >= total {
                    PcmStatus::Eof
                } else if self.audio.is_none() {
                    PcmStatus::Silent
                } else {
                    PcmStatus::Data
                };
                return Ok(PcmChunk {
                    frames: 0,
                    status,
                    start_sample,
                });
            }
            if let Some(audio) = self.audio.as_mut() {
                let result = audio.pcm_at(start_sample, frames, total, out);
                if result.is_err() {
                    out.clear();
                }
                return result;
            }
            if start_sample >= total {
                out.clear();
                return Ok(PcmChunk {
                    frames: 0,
                    status: PcmStatus::Eof,
                    start_sample,
                });
            }
            let want = frames.min((total - start_sample) as usize);
            out.clear();
            out.resize(want * 2, 0.0);
            Ok(PcmChunk {
                frames: want,
                status: if want < frames {
                    PcmStatus::Eof
                } else {
                    PcmStatus::Silent
                },
                start_sample,
            })
        }
    }

    /// 字段顺序保证析构时先释放 `Session` 内的 SourceReader/COM 对象，再执行 MFShutdown/CoUninitialize。
    struct WorkerRuntime {
        session: Session,
        _mf: MediaFoundation,
    }

    impl WorkerRuntime {
        fn open(path: &Path, with_audio: bool) -> Result<(Self, MediaInfo), MediaError> {
            let mf_runtime = MediaFoundation::start()?;
            let session = Session::open(&mf_runtime, path, false, with_audio)?;
            let info = session.info.clone();
            Ok((
                Self {
                    session,
                    _mf: mf_runtime,
                },
                info,
            ))
        }
    }

    enum Command {
        #[cfg(test)]
        Seek {
            source_us: i64,
            reply: SyncSender<Result<(), MediaError>>,
        },
        FrameAt {
            target_100ns: i64,
            frame: BgraFrame,
            reply: SyncSender<(Result<VideoFrameTiming, MediaError>, BgraFrame)>,
        },
        PcmAt {
            start_sample: u64,
            frames: usize,
            buffer: Vec<f32>,
            reply: SyncSender<(Result<PcmChunk, MediaError>, Vec<f32>)>,
        },
        Shutdown,
    }

    fn worker_main(
        path: PathBuf,
        with_audio: bool,
        ready: SyncSender<Result<MediaInfo, MediaError>>,
        commands: Receiver<Command>,
    ) {
        let runtime = match WorkerRuntime::open(&path, with_audio) {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let (mut runtime, info) = runtime;
        if ready.send(Ok(info)).is_err() {
            return;
        }
        while let Ok(command) = commands.recv() {
            match command {
                Command::Shutdown => break,
                #[cfg(test)]
                Command::Seek { source_us, reply } => {
                    let result = runtime.session.seek(source_us);
                    let _ = reply.send(result);
                }
                Command::FrameAt {
                    target_100ns,
                    mut frame,
                    reply,
                } => {
                    let result = runtime.session.frame_at_100ns(target_100ns, &mut frame);
                    let _ = reply.send((result, frame));
                }
                Command::PcmAt {
                    start_sample,
                    frames,
                    mut buffer,
                    reply,
                } => {
                    let result = runtime
                        .session
                        .pcm_at(start_sample, frames, &mut buffer);
                    let _ = reply.send((result, buffer));
                }
            }
        }
        drop(runtime);
    }

    fn validate_media_file(path: &Path) -> Result<(), MediaError> {
        let metadata = std::fs::metadata(path).map_err(|error| {
            MediaError::Io(format!("无法访问媒体文件 {}：{error}", path.display()))
        })?;
        if !metadata.is_file() {
            return Err(MediaError::Io(format!(
                "媒体路径不是普通文件：{}",
                path.display()
            )));
        }
        if metadata.len() == 0 {
            return Err(MediaError::Corrupt(format!(
                "媒体文件为空：{}",
                path.display()
            )));
        }
        Ok(())
    }

    pub struct MediaReader {
        #[cfg(test)]
        info: MediaInfo,
        command_tx: Sender<Command>,
        worker: Option<JoinHandle<()>>,
    }

    impl MediaReader {
        #[cfg(test)]
        pub fn open(path: impl AsRef<Path>) -> Result<Self, MediaError> {
            Self::open_streams(path, true)
        }

        pub(crate) fn open_streams(path: impl AsRef<Path>, with_audio: bool) -> Result<Self, MediaError> {
            let path = path.as_ref().to_path_buf();
            validate_media_file(&path)?;
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let (command_tx, command_rx) = mpsc::channel();
            let worker = thread::Builder::new()
                .name("keymint-quick-clip-reader".to_string())
                .spawn(move || worker_main(path, with_audio, ready_tx, command_rx))
                .map_err(|error| {
                    MediaError::Io(format!("无法启动媒体读取后台线程：{error}"))
                })?;
            let _info = match ready_rx.recv() {
                Ok(Ok(info)) => info,
                Ok(Err(error)) => {
                    let _ = worker.join();
                    return Err(error);
                }
                Err(_) => {
                    let _ = worker.join();
                    return Err(MediaError::WorkerStopped);
                }
            };
            Ok(Self {
                #[cfg(test)]
                info: _info,
                command_tx,
                worker: Some(worker),
            })
        }

        #[cfg(test)]
        pub fn probe(&self) -> MediaInfo {
            self.info.clone()
        }

        #[cfg(test)]
        pub fn seek(&mut self, source_us: i64) -> Result<(), MediaError> {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            self.command_tx
                .send(Command::Seek {
                    source_us,
                    reply: reply_tx,
                })
                .map_err(|_| MediaError::WorkerStopped)?;
            reply_rx.recv().map_err(|_| MediaError::WorkerStopped)?
        }

        #[cfg(test)]
        pub fn frame_at(
            &mut self,
            source_us: i64,
            out: &mut BgraFrame,
        ) -> Result<(), MediaError> {
            let target_100ns = source_us
                .checked_mul(10)
                .ok_or_else(|| MediaError::InvalidArgument("源时间换算溢出。".to_string()))?;
            self.frame_at_100ns(target_100ns, out).map(|_| ())
        }

        /// 按原生 100 ns 源时钟读取最后一帧 PTS ≤ 请求时刻的画面，并返回精确源 PTS 与时长。
        pub fn frame_at_100ns(
            &mut self,
            target_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, MediaError> {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            let frame = std::mem::take(out);
            self.command_tx
                .send(Command::FrameAt {
                    target_100ns,
                    frame,
                    reply: reply_tx,
                })
                .map_err(|_| MediaError::WorkerStopped)?;
            let (result, frame) = reply_rx.recv().map_err(|_| MediaError::WorkerStopped)?;
            *out = frame;
            result
        }

        pub fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            if frames > MAX_PCM_FRAMES_PER_CALL {
                return Err(MediaError::InvalidArgument(format!(
                    "单次 PCM 读取帧数 {frames} 超过上限 {MAX_PCM_FRAMES_PER_CALL}。"
                )));
            }
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            let buffer = std::mem::take(out);
            self.command_tx
                .send(Command::PcmAt {
                    start_sample,
                    frames,
                    buffer,
                    reply: reply_tx,
                })
                .map_err(|_| MediaError::WorkerStopped)?;
            let (result, buffer) = reply_rx.recv().map_err(|_| MediaError::WorkerStopped)?;
            *out = buffer;
            result
        }
    }

    impl Drop for MediaReader {
        fn drop(&mut self) {
            let _ = self.command_tx.send(Command::Shutdown);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

#[cfg(windows)]
pub use win::MediaReader;

#[cfg(windows)]
pub(super) struct VideoScan {
    #[cfg(test)]
    pub(super) info: MediaInfo,
    pub(super) duration_100ns: u64,
    pub(super) video_pts_100ns: Vec<i64>,
}

#[cfg(windows)]
pub(super) fn scan_video(
    path: &std::path::Path,
    max_frames: usize,
    cancelled: impl Fn() -> bool,
) -> Result<Option<VideoScan>, MediaError> {
    win::scan_video(path, max_frames, cancelled)
}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_nv12_top_down(
        width: u32,
        height: u32,
        stride: usize,
        y_at: impl Fn(u32, u32) -> u8,
        uv_at: impl Fn(u32, u32) -> (u8, u8),
    ) -> Vec<u8> {
        let chroma_h = (height as usize + 1) / 2;
        let mut data = vec![0xAAu8; stride * (height as usize + chroma_h)];
        for y in 0..height {
            for x in 0..width {
                data[y as usize * stride + x as usize] = y_at(x, y);
            }
        }
        let uv_base = stride * height as usize;
        for cy in 0..chroma_h {
            for cx in 0..(width as usize + 1) / 2 {
                let (u, v) = uv_at(cx as u32, cy as u32);
                data[uv_base + cy * stride + cx * 2] = u;
                data[uv_base + cy * stride + cx * 2 + 1] = v;
            }
        }
        data
    }

    fn layout(width: u32, height: u32, stride: i32) -> Nv12Layout {
        Nv12Layout {
            frame_w: width,
            frame_h: height,
            stride,
            crop_x: 0,
            crop_y: 0,
            visible_w: width,
            visible_h: height,
        }
    }

    #[test]
    fn nv12_conversion_handles_padded_stride_and_limited_range() {
        let data = make_nv12_top_down(
            6,
            2,
            8,
            |x, y| match (x, y) {
                (0, _) => 16,  // 黑
                (1, _) => 235, // 白
                (2 | 3, _) => 81, // 红
                _ => 41,          // 蓝
            },
            |x, _| match x {
                0 => (128, 128),
                1 => (90, 240),
                _ => (240, 110),
            },
        );
        let mut out = Vec::new();
        let result = convert_nv12_to_bgra(
            &data,
            &layout(6, 2, 8),
            0,
            1,
            1,
            ColorParams {
                bt601: false,
                full_range: false,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(result, (6, 2));
        assert_eq!(out.len(), 6 * 2 * 4);
        let px = |index: usize| &out[index * 4..index * 4 + 4];
        assert_eq!(px(0), &[0, 0, 0, 255]);
        assert_eq!(px(1), &[255, 255, 255, 255]);
        let red = px(2);
        assert!(red[2] > 250 && red[1] < 40 && red[0] < 20 && red[3] == 255);
        let blue = px(4);
        assert!(blue[0] > 250 && blue[1] < 40 && blue[2] < 40 && blue[3] == 255);
    }

    #[test]
    fn rotation_maps_storage_pixels_and_swaps_dimensions() {
        assert_eq!(compute_output_size(2, 3, 0, 1, 1).unwrap(), (2, 3, 2, 3));
        assert_eq!(compute_output_size(2, 3, 90, 1, 1).unwrap(), (3, 2, 3, 2));
        assert_eq!(compute_output_size(2, 3, 180, 1, 1).unwrap(), (2, 3, 2, 3));
        assert_eq!(compute_output_size(2, 3, 270, 1, 1).unwrap(), (3, 2, 3, 2));
        assert_eq!(map_rotated_to_visible(0, 0, 0, 2, 3), (0, 0));
        assert_eq!(map_rotated_to_visible(0, 0, 90, 2, 3), (0, 2));
        assert_eq!(map_rotated_to_visible(2, 1, 90, 2, 3), (1, 0));
        assert_eq!(map_rotated_to_visible(0, 0, 180, 2, 3), (1, 2));
        assert_eq!(map_rotated_to_visible(0, 0, 270, 2, 3), (1, 0));
        assert_eq!(map_rotated_to_visible(2, 1, 270, 2, 3), (0, 2));

        let data = make_nv12_top_down(
            2,
            3,
            2,
            |x, y| (16 + (y * 2 + x) * 16) as u8,
            |_, _| (128, 128),
        );
        let mut out = Vec::new();
        let dims = convert_nv12_to_bgra(
            &data,
            &layout(2, 3, 2),
            90,
            1,
            1,
            ColorParams {
                bt601: false,
                full_range: false,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(dims, (3, 2));
        let gray = |index: usize| out[index * 4 + 2];
        // 顺时针 90°：存储左下 (0,2) 转到输出左上 (0,0)，存储左上 (0,0) 转到输出右上。
        let bottom_left = nv12_pixel_to_rgb(
            16 + (2 * 2 + 0) * 16,
            128,
            128,
            ColorParams {
                bt601: false,
                full_range: false,
            },
        )[0];
        let top_left = nv12_pixel_to_rgb(
            16,
            128,
            128,
            ColorParams {
                bt601: false,
                full_range: false,
            },
        )[0];
        assert_eq!(gray(0), bottom_left);
        assert_eq!(gray(2), top_left);
    }

    #[test]
    fn pixel_aspect_ratio_produces_square_pixel_display_size() {
        assert_eq!(compute_output_size(720, 576, 0, 16, 15).unwrap(), (720, 576, 768, 576));
        // 像素比定义在存储坐标系；旋转 90° 后像素比缩放落在输出高度方向。
        assert_eq!(compute_output_size(2, 3, 90, 2, 1).unwrap(), (3, 2, 3, 4));
        assert_eq!(compute_output_size(2, 3, 270, 2, 1).unwrap(), (3, 2, 3, 4));
        let data = make_nv12_top_down(2, 1, 2, |x, _| if x == 0 { 16 } else { 235 }, |_, _| (128, 128));
        let mut out = Vec::new();
        let dims = convert_nv12_to_bgra(
            &data,
            &layout(2, 1, 2),
            0,
            2,
            1,
            ColorParams {
                bt601: false,
                full_range: false,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(dims, (4, 1));
        assert!(out[0] <= 8);
        assert!(out[4] < out[4 * 2]);
        assert!(out[4 * 3] > 240);

        let square = make_nv12_top_down(2, 2, 2, |_x, y| if y == 0 { 16 } else { 235 }, |_, _| (128, 128));
        let mut rotated_out = Vec::new();
        let rotated_dims = convert_nv12_to_bgra(
            &square,
            &layout(2, 2, 2),
            90,
            2,
            1,
            ColorParams {
                bt601: false,
                full_range: false,
            },
            &mut rotated_out,
        )
        .unwrap();
        assert_eq!(rotated_dims, (2, 4));
        assert_eq!(rotated_out.len(), 2 * 4 * 4);
    }

    #[test]
    fn negative_stride_bottom_up_matches_top_down_pixels() {
        let width = 4u32;
        let height = 4u32;
        let stride = 8usize;
        let y_at = |x: u32, y: u32| (16 + (y * width + x) * 10) as u8;
        let uv_at = |x: u32, y: u32| {
            let u = 100 + ((x + y) * 12) as u8;
            let v = 140 + ((x + y) * 8) as u8;
            (u.min(240), v.min(240))
        };
        let top_down = make_nv12_top_down(width, height, stride, y_at, uv_at);
        let mut bottom_up = vec![0xAAu8; stride * (height as usize + 2)];
        for y in 0..height {
            let memory_row = height as usize - 1 - y as usize;
            for x in 0..width {
                bottom_up[memory_row * stride + x as usize] = y_at(x, y);
            }
        }
        let uv_base = stride * height as usize;
        for cy in 0..2u32 {
            let memory_row = 1 - cy as usize;
            for cx in 0..2u32 {
                let (u, v) = uv_at(cx, cy);
                bottom_up[uv_base + memory_row * stride + cx as usize * 2] = u;
                bottom_up[uv_base + memory_row * stride + cx as usize * 2 + 1] = v;
            }
        }
        let color = ColorParams {
            bt601: true,
            full_range: false,
        };
        let mut top_out = Vec::new();
        let mut bottom_out = Vec::new();
        convert_nv12_to_bgra(&top_down, &layout(width, height, stride as i32), 0, 1, 1, color, &mut top_out).unwrap();
        convert_nv12_to_bgra(&bottom_up, &layout(width, height, -(stride as i32)), 0, 1, 1, color, &mut bottom_out).unwrap();
        assert_eq!(top_out, bottom_out);
    }

    #[test]
    fn oversized_or_truncated_video_is_rejected() {
        assert!(matches!(
            compute_output_size(9000, 100, 0, 1, 1),
            Err(MediaError::Unsupported(_))
        ));
        assert!(matches!(
            compute_output_size(100, 100, 0, 100_000, 1),
            Err(MediaError::Unsupported(_))
        ));
        assert!(matches!(
            compute_output_size(100, 100, 45, 1, 1),
            Err(MediaError::Unsupported(_))
        ));
        let mut out = Vec::new();
        assert!(matches!(
            convert_nv12_to_bgra(
                &[0u8; 8],
                &layout(4, 4, 4),
                0,
                1,
                1,
                ColorParams {
                    bt601: false,
                    full_range: false
                },
                &mut out
            ),
            Err(MediaError::Corrupt(_))
        ));
    }

    #[test]
    fn nv12_odd_width_requires_complete_uv_pair_and_bounds_checks() {
        let color = ColorParams {
            bt601: false,
            full_range: false,
        };
        let mut out = Vec::new();
        // 1x2、stride=1：色度行只有 1 字节，无法容纳完整 UV 对，必须拒绝而非越界 panic。
        assert!(matches!(
            convert_nv12_to_bgra(&[128u8; 3], &layout(1, 2, 1), 0, 1, 1, color, &mut out),
            Err(MediaError::Corrupt(_))
        ));
        // 3x2、紧致 stride=3 小于 2*ceil(3/2)=4，同样拒绝。
        assert!(matches!(
            convert_nv12_to_bgra(&[128u8; 9], &layout(3, 2, 3), 0, 1, 1, color, &mut out),
            Err(MediaError::Corrupt(_))
        ));
        // 补齐到 2 字节 UV 对后，奇数宽 1x2 与 3x2 均可安全转换。
        let one_wide = [16u8, 16, 128, 128, 128, 128];
        let dims = convert_nv12_to_bgra(&one_wide, &layout(1, 2, 2), 0, 1, 1, color, &mut out).unwrap();
        assert_eq!(dims, (1, 2));
        assert_eq!(out.len(), 1 * 2 * 4);
        let three_wide = vec![128u8; 4 * (2 + 1)];
        let dims = convert_nv12_to_bgra(&three_wide, &layout(3, 2, 4), 0, 1, 1, color, &mut out).unwrap();
        assert_eq!(dims, (3, 2));
        // 缓冲长度不足时拒绝。
        assert!(matches!(
            convert_nv12_to_bgra(&[0u8; 11], &layout(3, 2, 4), 0, 1, 1, color, &mut out),
            Err(MediaError::Corrupt(_))
        ));
        // 奇数高度 2x3：色度平面 (3+1)/2=2 行，总长 stride*(3+2)=10，恰好边界可用。
        let mut odd_height = vec![128u8; 10];
        odd_height[0] = 16;
        let dims = convert_nv12_to_bgra(&odd_height, &layout(2, 3, 2), 0, 1, 1, color, &mut out).unwrap();
        assert_eq!(dims, (2, 3));
        assert!(matches!(
            convert_nv12_to_bgra(&odd_height[..9], &layout(2, 3, 2), 0, 1, 1, color, &mut out),
            Err(MediaError::Corrupt(_))
        ));
    }

    #[test]
    fn color_matrix_and_range_declared_values_are_explicit() {
        let unknown = parse_color_params(0, 0).unwrap();
        assert_eq!(unknown, ColorParams { bt601: false, full_range: false });
        let bt709_full = parse_color_params(1, 1).unwrap();
        assert_eq!(bt709_full, ColorParams { bt601: false, full_range: true });
        let bt601_limited = parse_color_params(2, 2).unwrap();
        assert_eq!(bt601_limited, ColorParams { bt601: true, full_range: false });
        for matrix in [3, 4, 5, 7] {
            assert!(matches!(
                parse_color_params(matrix, 2),
                Err(MediaError::Unsupported(_))
            ));
        }
        for range in [3, 4, 5] {
            assert!(matches!(
                parse_color_params(1, range),
                Err(MediaError::Unsupported(_))
            ));
        }
    }

    fn aperture_bytes(fx: u16, x: i16, fy: u16, y: i16, w: i32, h: i32) -> [u8; 16] {
        let mut buf = [0u8; 16];
        buf[0..2].copy_from_slice(&fx.to_le_bytes());
        buf[2..4].copy_from_slice(&x.to_le_bytes());
        buf[4..6].copy_from_slice(&fy.to_le_bytes());
        buf[6..8].copy_from_slice(&y.to_le_bytes());
        buf[8..12].copy_from_slice(&w.to_le_bytes());
        buf[12..16].copy_from_slice(&h.to_le_bytes());
        buf
    }

    #[test]
    fn aperture_fractional_offsets_are_rejected_explicitly() {
        let valid = aperture_bytes(0, 2, 0, 4, 8, 6);
        assert_eq!(
            parse_video_aperture_bytes(&valid, 16, 16).unwrap(),
            (2, 4, 8, 6)
        );
        let fractional = aperture_bytes(1, 0, 0, 0, 8, 6);
        assert!(matches!(
            parse_video_aperture_bytes(&fractional, 16, 16),
            Err(MediaError::Unsupported(_))
        ));
        assert!(matches!(
            parse_video_aperture_bytes(&aperture_bytes(0, 10, 0, 0, 8, 6), 16, 16),
            Err(MediaError::Corrupt(_))
        ));
        assert!(matches!(
            parse_video_aperture_bytes(&aperture_bytes(0, -1, 0, 0, 8, 6), 16, 16),
            Err(MediaError::Corrupt(_))
        ));
        assert!(matches!(
            parse_video_aperture_bytes(&valid[..15], 16, 16),
            Err(MediaError::Corrupt(_))
        ));
    }

    #[test]
    fn pcm_normalization_downmix_and_format_checks() {
        let stereo: Vec<u8> = [0i16, 16_384, -32_768, 32_767]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut frames = Vec::new();
        assert_eq!(
            decode_pcm_chunk_to_stereo_into(&stereo, 2, PcmSampleFormat::I16, &mut frames).unwrap(),
            2
        );
        assert_eq!(frames[0], [0.0, 0.5]);
        assert_eq!(frames[1], [-1.0, 32767.0 / 32768.0]);

        let mono: Vec<u8> = [8_192i16, -8_192]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut frames = Vec::new();
        decode_pcm_chunk_to_stereo_into(&mono, 1, PcmSampleFormat::I16, &mut frames).unwrap();
        assert_eq!(frames, vec![[0.25, 0.25], [-0.25, -0.25]]);

        let six = [0.5f32, -0.5, 0.2, 0.8, 0.4, -0.4];
        let bytes: Vec<u8> = six
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut frames = Vec::new();
        decode_pcm_chunk_to_stereo_into(&bytes, 6, PcmSampleFormat::F32, &mut frames).unwrap();
        let expected_left = 0.5 + 0.707_106_77 * 0.2 + 0.5 * 0.4;
        let expected_right = -0.5 + 0.707_106_77 * 0.2 + 0.5 * -0.4;
        assert!((frames[0][0] - expected_left).abs() < 1e-4);
        assert!((frames[0][1] - expected_right).abs() < 1e-4);

        let bad_float: Vec<u8> = [f32::NAN, f32::INFINITY, -2.0, 0.5]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut frames = Vec::new();
        decode_pcm_chunk_to_stereo_into(&bad_float, 2, PcmSampleFormat::F32, &mut frames).unwrap();
        assert_eq!(frames[0], [0.0, 0.0]);
        assert_eq!(frames[1], [-1.0, 0.5]);

        let mut frames = Vec::new();
        assert!(matches!(
            decode_pcm_chunk_to_stereo_into(&[0u8; 3], 2, PcmSampleFormat::I16, &mut frames),
            Err(MediaError::Corrupt(_))
        ));
        assert!(pcm_format_from(24, true).is_none());
        assert_eq!(pcm_format_from(24, false), Some(PcmSampleFormat::I24));
    }

    #[test]
    fn absolute_sample_mapping_and_time_conversion_are_exact() {
        assert_eq!(pts_100ns_to_src_frame(0, 48_000).unwrap(), 0);
        assert_eq!(pts_100ns_to_src_frame(1_000_000, 48_000).unwrap(), 4_800);
        assert_eq!(pts_100ns_to_src_frame(10_000_000, 44_100).unwrap(), 44_100);
        assert_eq!(src_pos_for_output_sample(48_000, 48_000).unwrap(), (48_000, 0));
        assert_eq!(src_pos_for_output_sample(48_000, 44_100).unwrap(), (44_100, 0));
        assert_eq!(src_pos_for_output_sample(160, 44_100).unwrap(), (147, 0));
        let (index, frac) = src_pos_for_output_sample(1, 44_100).unwrap();
        assert_eq!((index, frac), (0, 44_100));
        let blended = interpolate_stereo([0.0, 1.0], [1.0, -1.0], 24_000);
        assert!((blended[0] - 0.5).abs() < 1e-6);
        assert!((blended[1] - 0.0).abs() < 1e-6);
        assert_eq!(us_ceil_from_100ns(0), 0);
        assert_eq!(us_ceil_from_100ns(1), 1);
        assert_eq!(us_ceil_from_100ns(10), 1);
        assert_eq!(us_ceil_from_100ns(11), 2);
        assert_eq!(us_from_100ns(10), 1);
        assert_eq!(us_from_100ns(10_000_000), 1_000_000);
        assert_eq!(duration_us_and_samples(10_000_000).unwrap(), (1_000_000, 48_000));
        // 205 个 100ns 单位 = 20.5us，精确 48k 样本数 ceil(0.984)=1（不得先量化成 21us 得 2）。
        assert_eq!(duration_us_and_samples(205).unwrap(), (21, 1));
        assert_eq!(duration_us_and_samples(204).unwrap(), (21, 1));
        assert_eq!(duration_us_and_samples(10_000_001).unwrap(), (1_000_001, 48_001));
        assert_eq!(duration_us_and_samples(0).unwrap(), (0, 0));
    }

    #[test]
    fn audio_sparse_gap_interpolates_left_neighbor_and_allocates_no_gap_zeros() {
        let rate = 44_100u32;
        let mut frames = AudioSparseFrames::new();
        frames.track_first_src = 0;
        frames
            .append_packet(0, vec![[0.5, 0.5]; 1024], 0)
            .unwrap();
        let second_start = i64::from(rate) * 6;
        frames
            .append_packet(second_start, vec![[0.25, 0.25]; 1024], 0)
            .unwrap();
        assert_eq!(frames.segments.len(), 2);
        assert_eq!(frames.gaps, vec![(1024, second_start)]);
        assert_eq!(frames.total_segment_frames(), 2048);
        // 输出样本 1113/1114/1115 对应的源位置为 1022.56875/1023.4875/1024.40625。
        let value_at = |n: u64| -> [f32; 2] {
            let (index, frac) = src_pos_for_output_sample(n, rate).unwrap();
            let left = match frames.lookup_frame(index) {
                FrameLookup::Value(v) => v,
                FrameLookup::Zero | FrameLookup::Missing => [0.0, 0.0],
            };
            if frac == 0 {
                left
            } else {
                let right = match frames.lookup_frame(index + 1) {
                    FrameLookup::Value(v) => v,
                    FrameLookup::Zero | FrameLookup::Missing => [0.0, 0.0],
                };
                interpolate_stereo(left, right, frac)
            }
        };
        assert!((value_at(1113)[0] - 0.5).abs() < 1e-6);
        let boundary = value_at(1114)[0];
        assert!(boundary > 0.25 && boundary < 0.26, "boundary={boundary}");
        assert_eq!(value_at(1115), [0.0, 0.0]);
    }

    #[test]
    fn audio_sparse_preroll_trimming_is_bounded_and_preserves_boundary() {
        let rate = 48_000i64;
        let target_src = 1_000_000i64;
        let mut frames = AudioSparseFrames::new();
        frames.track_first_src = 0;
        for packet_index in 0..977i64 {
            let start = packet_index * 1024;
            frames
                .append_packet(start, vec![[0.5, 0.5]; 1024], target_src)
                .unwrap();
        }
        assert!(
            frames.total_segment_frames() <= 1024,
            "只应保留目标附近少量帧，实际 {}",
            frames.total_segment_frames()
        );
        assert!(frames.segments.len() <= 1);
        assert!(matches!(frames.lookup_frame(target_src), FrameLookup::Value(_)));

        // 只裁剪到目标前缘时，仍保留 gap 左侧参与插值的最后一帧。
        let mut boundary = AudioSparseFrames::new();
        boundary.track_first_src = 0;
        boundary.append_packet(0, vec![[0.5, 0.5]; 1024], 0).unwrap();
        boundary
            .append_packet(rate * 6, vec![[0.25, 0.25]; 1024], 0)
            .unwrap();
        boundary.trim_below(1023);
        assert!(matches!(boundary.lookup_frame(1023), FrameLookup::Value(_)));
        assert!(matches!(boundary.lookup_frame(1024), FrameLookup::Zero));
        assert!(matches!(boundary.lookup_frame(1025), FrameLookup::Zero));
        let _ = rate;
    }

    #[test]
    fn pcm_call_bound_covers_10x_filter_window() {
        // P2 单块输出 1024 帧，10× 倍率源跨度 10240 帧，加 8 抽头单侧滤波支撑（±80 帧）与余量。
        let worst_case_p2_window = 1024 * 10 + 2 * 8 * 10 + 64;
        assert!(worst_case_p2_window > 10_000);
        assert!(MAX_PCM_FRAMES_PER_CALL >= worst_case_p2_window);
    }

    #[test]
    fn mf_hresult_classification_preserves_known_categories() {
        assert!(matches!(classify_mf_hresult("x", 0x8007_0002u32 as i32), MediaError::Io(_)));
        assert!(matches!(classify_mf_hresult("x", 0x8007_007Eu32 as i32), MediaError::MissingComponent(_)));
        assert!(matches!(classify_mf_hresult("x", 0xC00D_5212u32 as i32), MediaError::MissingComponent(_)));
        assert!(matches!(classify_mf_hresult("x", 0xC00D_36C4u32 as i32), MediaError::Unsupported(_)));
        assert!(matches!(classify_mf_hresult("x", 0xC00D_36BEu32 as i32), MediaError::Corrupt(_)));
        // 容器内定位失败不再伪装成 Eof
        for hr in [0xC00D_36E5u32, 0xC00D_3702u32] {
            let error = classify_mf_hresult("seek", hr as i32);
            assert!(matches!(error, MediaError::Corrupt(_)), "hr={hr:08X} error={error:?}");
            assert_ne!(error, MediaError::Eof);
        }
    }

    #[test]
    fn error_display_distinguishes_silence_eof_corrupt_and_missing_component() {
        let messages = [
            MediaError::MissingComponent("mfplat".into()).to_string(),
            MediaError::Corrupt("bad".into()).to_string(),
            MediaError::Eof.to_string(),
        ];
        assert_eq!(messages[0], "缺少媒体组件：mfplat");
        assert_eq!(messages[1], "媒体损坏：bad");
        assert_eq!(messages[2], "已到达媒体末尾");
        assert!(MediaError::BeforeStart { first_pts_100ns: 123 }
            .to_string()
            .contains("123"));
        assert_ne!(PcmStatus::Silent, PcmStatus::Eof);
        assert_ne!(PcmStatus::Silent, PcmStatus::Data);
        assert_ne!(PcmStatus::Eof, PcmStatus::Data);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    #[derive(Clone, Debug, PartialEq)]
    struct FrameFingerprint {
        pts_us: i64,
        width: u32,
        height: u32,
        stride: u32,
        hash: u64,
    }

    fn fingerprint(frame: &BgraFrame) -> FrameFingerprint {
        FrameFingerprint {
            pts_us: frame.pts_us,
            width: frame.width,
            height: frame.height,
            stride: frame.stride,
            hash: fnv1a(&frame.bgra),
        }
    }

    #[test]
    fn open_nonexistent_file_reports_io_or_missing_component() {
        let path = std::env::temp_dir().join(format!(
            "keymint_qc_missing_{}_{}.mp4",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let result = MediaReader::open(&path);
        match result {
            Err(MediaError::Io(_)) | Err(MediaError::MissingComponent(_)) => {}
            Err(error) => panic!("不存在的文件应分类为 Io 或 MissingComponent，实际：{error}"),
            Ok(_) => panic!("不存在的文件不应打开成功"),
        }
    }

    #[test]
    fn open_garbage_file_reports_corrupt_or_unsupported() {
        let path = std::env::temp_dir().join(format!(
            "keymint_qc_garbage_{}_{}.mp4",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&path, b"not an mp4 file").expect("write temp garbage");
        let result = MediaReader::open(&path);
        let _ = std::fs::remove_file(&path);
        match result {
            Err(MediaError::Corrupt(_))
            | Err(MediaError::Unsupported(_))
            | Err(MediaError::MissingComponent(_)) => {}
            Err(error) => {
                panic!("损坏文件应分类为 Corrupt/Unsupported/MissingComponent，实际：{error}")
            }
            Ok(_) => panic!("损坏文件不应打开成功"),
        }
    }

    /// 实机验证入口：顺解对照随机寻帧。
    /// 设置 `KEYMINT_QUICK_CLIP_VERIFY_MEDIA` 为本地 MP4/MOV 路径（多个用 `;` 分隔），
    /// 可选 `KEYMINT_QUICK_CLIP_VERIFY_SAMPLES` 指定随机目标数（默认 48）。
    #[test]
    #[ignore]
    fn real_file_sequential_vs_random_seek() {
        let media_paths = std::env::var("KEYMINT_QUICK_CLIP_VERIFY_MEDIA").unwrap_or_default();
        if media_paths.trim().is_empty() {
            eprintln!(
                "跳过：请设置 KEYMINT_QUICK_CLIP_VERIFY_MEDIA=<本地 MP4/MOV 路径>[;<路径>...]"
            );
            return;
        }
        let sample_count = std::env::var("KEYMINT_QUICK_CLIP_VERIFY_SAMPLES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(48)
            .max(4);
        for path in media_paths
            .split(';')
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            verify_media_file(Path::new(path), sample_count)
                .unwrap_or_else(|error| panic!("{path} 验证失败：{error}"));
        }
    }

    /// 使用首段可解码、随后改变视频输出布局的素材验证同一实例连续失败。
    #[test]
    #[ignore]
    fn real_file_unsupported_format_stays_rejected() {
        let path = std::env::var_os("KEYMINT_QUICK_CLIP_VERIFY_DYNAMIC_MEDIA")
            .expect("请设置 KEYMINT_QUICK_CLIP_VERIFY_DYNAMIC_MEDIA");
        let mut reader = MediaReader::open(path).unwrap();
        let info = reader.probe();
        let first = info.first_video_pts_us.unwrap().max(0);
        let end = i64::try_from(info.duration_us - 1).unwrap();
        let mut frame = BgraFrame::default();
        reader.frame_at(first, &mut frame).unwrap();
        let (at, error) = (first..=end)
            .step_by(100_000)
            .chain(std::iter::once(end))
            .find_map(|at| reader.frame_at(at, &mut frame).err().map(|error| (at, error)))
            .expect("素材未触发输出格式变化");
        assert!(matches!(error, MediaError::Unsupported(_)), "{error}");
        for at in [at, end, first, at] {
            assert_eq!(reader.frame_at(at, &mut frame), Err(error.clone()));
        }
        assert_eq!(reader.seek(first), Err(error));
    }

    struct Target {
        time_us: i64,
        sequential: FrameFingerprint,
    }

    fn verify_media_file(path: &Path, sample_count: usize) -> Result<(), String> {
        let start = std::time::Instant::now();
        let mut reader = MediaReader::open(path).map_err(|error| error.to_string())?;
        let info = reader.probe();
        println!("文件：{}", path.display());
        println!("探测：{info:?}");
        let duration_us = info.duration_us;
        if duration_us < 2 {
            return Err("媒体时长过短，无法验证".to_string());
        }

        let video_info = info
            .video
            .as_ref()
            .ok_or_else(|| "文件没有视频流，无法执行寻帧验证".to_string())?;
        let first_time = info.first_video_pts_us.unwrap_or(0).max(0);
        let max_time = i64::try_from(duration_us - 1).map_err(|_| "时长溢出")?;
        if first_time > max_time {
            return Err(format!(
                "视频首帧 PTS {first_time}us 晚于媒体时长末尾 {max_time}us"
            ));
        }
        let mut lcg = 0x9e37_79b9_7f4a_7c15u64 ^ sample_count as u64;
        let mut next_rand = || {
            lcg ^= lcg << 13;
            lcg ^= lcg >> 7;
            lcg ^= lcg << 17;
            lcg
        };
        let mut times = Vec::with_capacity(sample_count + 2);
        times.push(first_time);
        times.push(max_time);
        for _ in 0..sample_count.saturating_sub(2) {
            let span = (max_time - first_time) as u64 + 1;
            let value = first_time as u64 + next_rand() % span;
            times.push(value as i64);
        }
        // 容器末尾可能仍有音频，而视频轨已结束。集中取样并与顺解尾帧对照。
        let tail_start = first_time.max(max_time - 5_000_000);
        let tail_span = (max_time - tail_start) as u64 + 1;
        for _ in 0..8 {
            times.push(tail_start + (next_rand() % tail_span) as i64);
        }
        times.sort_unstable();
        times.dedup();

        // 1) 顺解参考：按升序目标时刻推进，并插入小步长中间点避免触发前向重定位。
        let step_us = (super::win::SEEK_FORWARD_THRESHOLD_100NS / 10 / 5).max(1);
        let mut reference_reader = MediaReader::open(path).map_err(|error| error.to_string())?;
        let mut frame = BgraFrame::default();
        let mut targets: Vec<Target> = Vec::with_capacity(times.len());
        let mut previous_time = first_time;
        for &target_time in &times {
            let mut cursor = previous_time;
            while cursor + step_us < target_time {
                cursor += step_us;
                reference_reader
                    .frame_at(cursor, &mut frame)
                    .map_err(|error| format!("顺解推进到 {cursor}us 失败：{error}"))?;
            }
            reference_reader
                .frame_at(target_time, &mut frame)
                .map_err(|error| format!("顺解目标 {target_time}us 失败：{error}"))?;
            targets.push(Target {
                time_us: target_time,
                sequential: fingerprint(&frame),
            });
            previous_time = target_time;
        }
        println!(
            "顺解参考完成：{} 个时刻（{} 帧尺寸 {}x{}，旋转 {}°，像素比 {}/{}，标称 {} fps）",
            targets.len(),
            video_info.codec,
            video_info.display_width,
            video_info.display_height,
            video_info.rotation_degrees,
            video_info.pixel_aspect_num,
            video_info.pixel_aspect_den,
            format_fps(video_info.frame_rate_num, video_info.frame_rate_den),
        );
        println!(
            "首 PTS：视频 {:?}us，音频 {:?}us，音画相对偏移 {:?}us",
            info.first_video_pts_us,
            info.first_audio_pts_us,
            info.av_start_offset_us()
        );
        if first_time > 0 {
            if !matches!(
                reference_reader.frame_at(first_time - 1, &mut frame),
                Err(MediaError::BeforeStart { .. })
            ) {
                return Err(format!(
                    "首帧前请求 {}us 未返回 BeforeStart",
                    first_time - 1
                ));
            }
        }

        // 2) 随机顺序：每个目标先显式 seek 再 frame_at，覆盖前后向长 GOP/VFR 重定位。
        let mut order: Vec<usize> = (0..targets.len()).collect();
        for index in (1..order.len()).rev() {
            let swap = (next_rand() as usize) % (index + 1);
            order.swap(index, swap);
        }
        for index in order {
            let target = &targets[index];
            reader
                .seek(target.time_us)
                .map_err(|error| format!("随机 seek 到 {}us 失败：{error}", target.time_us))?;
            reader
                .frame_at(target.time_us, &mut frame)
                .map_err(|error| format!("随机寻帧 {}us 失败：{error}", target.time_us))?;
            let got = fingerprint(&frame);
            if got != target.sequential {
                return Err(format!(
                    "随机寻帧不一致：时刻 {}us 期望 {:?}，实际 {:?}",
                    target.time_us, target.sequential, got
                ));
            }
        }

        // 3) EOF 边界。
        if !matches!(
            reader.frame_at(duration_us as i64, &mut frame),
            Err(MediaError::Eof)
        ) {
            return Err("请求 duration_us 处帧未返回 Eof".to_string());
        }

        // 4) PCM 基本能力：无声、EOF 与可读样本有限性检查。
        let mut pcm = Vec::new();
        let silent = reader
            .pcm_at(0, 4_800, &mut pcm)
            .map_err(|error| format!("PCM 起点头部读取失败：{error}"))?;
        match silent.status {
            PcmStatus::Silent => {
                if pcm.len() != silent.frames * 2 || pcm.iter().any(|sample| *sample != 0.0) {
                    return Err("无声源 PCM 未按静音 0 填充".to_string());
                }
            }
            PcmStatus::Data | PcmStatus::Eof => {
                if pcm.len() != silent.frames * 2
                    || pcm.iter().any(|sample| !sample.is_finite() || *sample < -1.0 || *sample > 1.0)
                {
                    return Err("PCM 样本非有限或越界".to_string());
                }
            }
        }
        if info.audio.is_some() {
            let mid_sample = info.total_samples_48k / 2;
            let mid = reader
                .pcm_at(mid_sample, 4_800, &mut pcm)
                .map_err(|error| format!("PCM 中段读取失败：{error}"))?;
            if mid.frames > 4_800
                || pcm.len() != mid.frames * 2
                || pcm.iter().any(|sample| !sample.is_finite())
            {
                return Err("PCM 中段读取结果非法".to_string());
            }
            let eof = reader
                .pcm_at(info.total_samples_48k, 1, &mut pcm)
                .map_err(|error| format!("PCM EOF 检查失败：{error}"))?;
            if eof.status != PcmStatus::Eof || eof.frames != 0 {
                return Err(format!("PCM EOF 分类错误：{eof:?}"));
            }
            let tail_start = info.total_samples_48k.saturating_sub(10);
            let tail = reader
                .pcm_at(tail_start, 100, &mut pcm)
                .map_err(|error| format!("PCM 尾部读取失败：{error}"))?;
            if tail.status != PcmStatus::Eof || tail.frames > 10 {
                return Err(format!("PCM 尾部短读分类错误：{tail:?}"));
            }
            let total = info.total_samples_48k;
            let middle = total / 2;
            // 覆盖 0 起始、中段、随机段与 10× 大窗（10,394 帧），乱序读取并比较整窗与分块结果。
            let mut windows: Vec<(u64, usize)> = vec![
                (0, 10_394usize.min(total as usize)),
                (middle, 4_800usize.min(total.saturating_sub(middle) as usize)),
                ((total / 3).max(1), 10_394usize.min(total.saturating_sub(total / 3) as usize)),
                (
                    (total * 2 / 3).max(1),
                    2_400usize.min(total.saturating_sub(total * 2 / 3) as usize),
                ),
                (
                    total.saturating_sub(10_394),
                    10_394usize.min(total as usize),
                ),
            ];
            for index in (1..windows.len()).rev() {
                let swap = (next_rand() as usize) % (index + 1);
                windows.swap(index, swap);
            }
            let mut pcm_reader = MediaReader::open(path).map_err(|error| error.to_string())?;
            for (window_start, window_len) in windows {
                if window_len == 0 {
                    continue;
                }
                let mut whole = Vec::new();
                let one = pcm_reader
                    .pcm_at(window_start, window_len, &mut whole)
                    .map_err(|error| format!("PCM 整窗读取失败（{window_start}+{window_len}）：{error}"))?;
                let first_len = (window_len / 3).max(1);
                let second_len = window_len - first_len;
                let mut part1 = Vec::new();
                let mut part2 = Vec::new();
                let a = pcm_reader
                    .pcm_at(window_start, first_len, &mut part1)
                    .map_err(|error| format!("PCM 分块前半失败：{error}"))?;
                let b = if second_len > 0 {
                    pcm_reader
                        .pcm_at(window_start + first_len as u64, second_len, &mut part2)
                        .map_err(|error| format!("PCM 分块后半失败：{error}"))?
                } else {
                    PcmChunk {
                        frames: 0,
                        status: PcmStatus::Data,
                        start_sample: window_start + first_len as u64,
                    }
                };
                if whole.len() != one.frames * 2
                    || part1.len() != a.frames * 2
                    || part2.len() != b.frames * 2
                {
                    return Err("PCM 输出长度与返回帧数不一致".to_string());
                }
                if one.frames != a.frames + b.frames {
                    return Err(format!(
                        "PCM 同一绝对区间分块读取帧数不一致：整窗 {}，分块 {}",
                        one.frames,
                        a.frames + b.frames
                    ));
                }
                if one.status == PcmStatus::Silent {
                    if whole.iter().any(|sample| *sample != 0.0) {
                        return Err("PCM Silent 区间出现非零样本".to_string());
                    }
                }
                part1.extend_from_slice(&part2);
                if part1 != whole {
                    return Err(format!(
                        "PCM 同一绝对区间输出随分块或乱序请求变化（{window_start}+{window_len}）"
                    ));
                }
            }
        } else if silent.status != PcmStatus::Silent || silent.frames != 4_800 {
            return Err(format!("无音轨静音分类错误：{silent:?}"));
        }

        println!(
            "验证通过：{} 个随机目标与顺解逐像素哈希一致，耗时 {:.2?}",
            targets.len(),
            start.elapsed()
        );
        Ok(())
    }

    fn format_fps(num: u32, den: u32) -> String {
        if num == 0 || den == 0 {
            "未知".to_string()
        } else {
            format!("{:.3}", f64::from(num) / f64::from(den))
        }
    }
}
