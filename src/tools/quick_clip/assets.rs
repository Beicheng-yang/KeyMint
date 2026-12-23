//! 灵键快速剪辑 P4：正式素材注册表与按源 ID 读取视频帧 / PCM 的适配层。
//! 作者：yangyang
//!
//! 口径：
//! - 素材身份只认 `Source::cfr` / `Source::vfr` 分配的 `SourceId`；注册表以真实 `PathBuf`
//!   保存媒体路径、以独立展示名保存 UI 标签，不按文件名或路径索引。同一 ID 重复注册拒绝覆盖，
//!   切分、重排及撤销/重做复制出的片段沿用原 `SourceId`，无需也不应重新绑定。
//! - 注册后的路径表通过 `Arc<AssetTable>` 共享且不可变；预览与导出各自创建独立 `AssetSession`，
//!   每个会话按需打开底层 `MediaReader` 并以 LRU 限制活跃解码器数量，先释放最久未用源再打开新源，
//!   不按时间轴片段常驻线程。
//! - 视频按源绝对时间（秒，有理数）向下换算为原生 100 ns 后调用读取器，返回真实
//!   源 PTS；音频按源绝对 48 kHz 样本帧号读取。音画都不做归零或片段相对偏移。
//! - `PcmSource::read_samples` 每次恰好请求 `out.len()` 帧，绝不截断 10× 变速所需的超万帧
//!   重采样窗口；按读取器实际返回的 `PcmChunk.frames` 解交错，`Silent` / `Eof` 短尾补零，
//!   未知 ID、解码失败返回明确错误并清空输出。迟到音频由底层在真实源绝对时钟上给出前导静音，
//!   本适配层原样保留；复制前核对 `PcmChunk.start_sample` 与请求一致且 `Silent` 有效帧全零，
//!   缺绑定、打开失败、解码异常或契约违约绝不以静音或 EOF 兜底掩盖。
//! - 本层不做预解码、不猜测样本状态，也不修补底层读取器；只执行一次 `pcm_at` / `frame_at` 并
//!   按读取器状态与真实帧数搬运结果。
//! - 接入边界：当前 `reader.rs` 只探测媒体时长、首帧 PTS 与标称帧率（`VideoInfo::frame_rate_*`），
//!   没有逐帧 PTS 枚举接口，因此本模块不从标称 fps 推导或伪造 `SourceTiming::Vfr`。VFR 素材
//!   必须由导入层按真实 PTS 调 `Source::vfr` 生成；读源层只按调用方给定的源时刻请求并保留真实
//!   PTS。若后续读取器补充 PTS 枚举，应在导入边界构造 `Source`，不在读源层猜测。
//!
//! 独立验证 harness 在临时目录引用本目录真实源码编译；宿主测试注入模拟解码器，Win64 GNU 交叉
//! 编译核验生产 `MediaReader` 接入与 `-D warnings`，实机 Media Foundation 解码不在单测范围内。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::audio::{AudioError, PcmSource};
use super::reader::{BgraFrame, MediaError, PcmChunk, PcmStatus, VideoFrameTiming};
use super::timeline::{Rational, SourceId};

/// 单个预览或导出会话默认最多常驻的解码器数（每个解码器对应一个源读取线程）。
pub const DEFAULT_MAX_ACTIVE_DECODERS: usize = 2;

// ── 错误 ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssetError {
    /// 同一个 `SourceId` 已被注册，禁止覆盖原路径绑定。
    DuplicateSource(SourceId),
    /// 请求的 `SourceId` 没有注册路径。
    UnknownSource(SourceId),
    /// 注册的媒体路径为空。
    InvalidPath(SourceId),
    /// 活跃解码器上限为 0。
    InvalidDecoderLimit,
    /// 源时刻换算为原生 100 ns 后超出 `i64` 范围。
    TimeOverflow { source_id: SourceId, time: Rational },
    /// 打开或读取底层媒体失败。
    Media {
        source_id: SourceId,
        error: MediaError,
    },
}

impl fmt::Display for AssetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateSource(source_id) => {
                write!(f, "素材 #{source_id} 已注册，禁止覆盖原绑定")
            }
            Self::UnknownSource(source_id) => write!(f, "素材 #{source_id} 未注册"),
            Self::InvalidPath(source_id) => write!(f, "素材 #{source_id} 的媒体路径为空"),
            Self::InvalidDecoderLimit => write!(f, "活跃解码器上限必须大于 0"),
            Self::TimeOverflow { source_id, time } => {
                write!(
                    f,
                    "素材 #{source_id} 的源时间 {time}s 超出 100 ns 时钟可表示范围"
                )
            }
            Self::Media { source_id, error } => {
                write!(f, "读取素材 #{source_id} 媒体失败：{error}")
            }
        }
    }
}

impl std::error::Error for AssetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Media { error, .. } => Some(error),
            _ => None,
        }
    }
}

// ── 不可变路径表 ────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetEntry {
    pub source_id: SourceId,
    /// 展示给用户的名称，与真实媒体路径分离，不参与身份识别。
    pub display_name: String,
    /// 底层读取器使用的真实文件路径。
    pub path: PathBuf,
}

/// 素材 ID 到真实路径与展示名的绑定表；构建完成后放进 `Arc` 供预览/导出共享且不可变。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AssetTable {
    entries: BTreeMap<SourceId, AssetEntry>,
}

impl AssetTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册由 `Source::cfr` / `Source::vfr` 产生的 ID；同一 ID 已存在时拒绝覆盖。
    pub fn register(
        &mut self,
        source_id: SourceId,
        display_name: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> Result<(), AssetError> {
        if self.entries.contains_key(&source_id) {
            return Err(AssetError::DuplicateSource(source_id));
        }
        let path = path.into();
        if path.as_os_str().is_empty() {
            return Err(AssetError::InvalidPath(source_id));
        }
        self.entries.insert(
            source_id,
            AssetEntry {
                source_id,
                display_name: display_name.into(),
                path,
            },
        );
        Ok(())
    }

    pub fn get(&self, source_id: SourceId) -> Option<&AssetEntry> {
        self.entries.get(&source_id)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &AssetEntry> {
        self.entries.values()
    }
}

// ── 底层读取器抽象 ──────────────────────────────────────────────────────────

/// `reader::MediaReader` 的最小读源接口，宿主测试可注入模拟实现。
pub trait MediaDecoder {
    fn frame_at_100ns(
        &mut self,
        source_100ns: i64,
        out: &mut BgraFrame,
    ) -> Result<VideoFrameTiming, MediaError>;

    fn pcm_at(
        &mut self,
        start_sample: u64,
        frames: usize,
        out: &mut Vec<f32>,
    ) -> Result<PcmChunk, MediaError>;
}

/// 按真实路径按需创建独立解码器；预览与导出各自持有自己的 `MediaOpener` 实例。
pub trait MediaOpener {
    type Reader: MediaDecoder;

    fn open(&self, path: &Path) -> Result<Self::Reader, MediaError>;
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemMediaOpener {
    pub with_audio: bool,
}

#[cfg(windows)]
impl MediaOpener for SystemMediaOpener {
    type Reader = super::reader::MediaReader;

    fn open(&self, path: &Path) -> Result<Self::Reader, MediaError> {
        super::reader::MediaReader::open_streams(path, self.with_audio)
    }
}

#[cfg(windows)]
impl MediaDecoder for super::reader::MediaReader {
    fn frame_at_100ns(
        &mut self,
        source_100ns: i64,
        out: &mut BgraFrame,
    ) -> Result<VideoFrameTiming, MediaError> {
        super::reader::MediaReader::frame_at_100ns(self, source_100ns, out)
    }

    fn pcm_at(
        &mut self,
        start_sample: u64,
        frames: usize,
        out: &mut Vec<f32>,
    ) -> Result<PcmChunk, MediaError> {
        super::reader::MediaReader::pcm_at(self, start_sample, frames, out)
    }
}

// ── 读源会话 ────────────────────────────────────────────────────────────────

struct ActiveDecoder<R> {
    source_id: SourceId,
    reader: R,
}

/// 单个预览或导出会话：持有共享路径表的只读引用与自己的按需解码器 LRU。
pub struct AssetSession<O: MediaOpener> {
    table: Arc<AssetTable>,
    opener: O,
    active: Vec<ActiveDecoder<O::Reader>>,
    max_active: usize,
}

impl<O: MediaOpener> AssetSession<O> {
    pub fn with_opener(table: Arc<AssetTable>, opener: O) -> Self {
        Self {
            table,
            opener,
            active: Vec::new(),
            max_active: DEFAULT_MAX_ACTIVE_DECODERS,
        }
    }

    pub fn with_opener_and_limit(
        table: Arc<AssetTable>,
        opener: O,
        max_active_decoders: usize,
    ) -> Result<Self, AssetError> {
        if max_active_decoders == 0 {
            return Err(AssetError::InvalidDecoderLimit);
        }
        Ok(Self {
            table,
            opener,
            active: Vec::new(),
            max_active: max_active_decoders,
        })
    }

    /// 当前会话已打开的独立解码器数量。
    #[cfg(test)]
    pub fn active_decoders(&self) -> usize {
        self.active.len()
    }

    /// 按稳定 `SourceId` 读取源时刻所在帧，保留读取器返回的真实源 PTS。
    ///
    /// 失败（含未知 ID、时间溢出、打开失败、首帧前/EOF/解码错误）统一清空 `out` 后返回错误。
    pub fn frame_at(
        &mut self,
        source_id: SourceId,
        source_time: &Rational,
        out: &mut BgraFrame,
    ) -> Result<VideoFrameTiming, AssetError> {
        match self.frame_at_checked(source_id, source_time, out) {
            Ok(timing) => Ok(timing),
            Err(error) => {
                *out = BgraFrame::default();
                Err(error)
            }
        }
    }

    fn frame_at_checked(
        &mut self,
        source_id: SourceId,
        source_time: &Rational,
        out: &mut BgraFrame,
    ) -> Result<VideoFrameTiming, AssetError> {
        if self.table.get(source_id).is_none() {
            return Err(AssetError::UnknownSource(source_id));
        }
        let source_100ns =
            source_time_to_100ns(source_time).ok_or_else(|| AssetError::TimeOverflow {
                source_id,
                time: source_time.clone(),
            })?;
        let decoder = self.decoder_for(source_id)?;
        decoder
            .frame_at_100ns(source_100ns, out)
            .map_err(|error| AssetError::Media { source_id, error })
    }

    fn read_samples_checked(
        &mut self,
        source_id: SourceId,
        start_frame: u64,
        out: &mut [[f32; 2]],
    ) -> Result<(), AudioError> {
        if self.table.get(source_id).is_none() {
            return Err(AudioError::source_read(
                source_id,
                start_frame,
                AssetError::UnknownSource(source_id).to_string(),
            ));
        }
        if out.is_empty() {
            return Ok(());
        }
        let requested_frames = out.len();
        let decoder = self
            .decoder_for(source_id)
            .map_err(|error| AudioError::source_read(source_id, start_frame, error.to_string()))?;
        let mut interleaved = Vec::new();
        let chunk = decoder
            .pcm_at(start_frame, requested_frames, &mut interleaved)
            .map_err(|error| AudioError::source_read(source_id, start_frame, error.to_string()))?;
        apply_pcm_chunk(&chunk, start_frame, &interleaved, out)
            .map_err(|message| AudioError::source_read(source_id, start_frame, message))
    }

    /// 查找或按需打开解码器，命中时移到 MRU 尾部；未命中且已满则先淘汰 LRU 头部。
    fn decoder_for(&mut self, source_id: SourceId) -> Result<&mut O::Reader, AssetError> {
        if let Some(index) = self
            .active
            .iter()
            .position(|slot| slot.source_id == source_id)
        {
            let slot = self.active.remove(index);
            self.active.push(slot);
            return Ok(&mut self.active.last_mut().expect("刚移入尾部的解码器").reader);
        }
        let path = self
            .table
            .get(source_id)
            .ok_or(AssetError::UnknownSource(source_id))?
            .path
            .clone();
        if self.active.len() >= self.max_active {
            self.active.remove(0);
        }
        let reader = self
            .opener
            .open(&path)
            .map_err(|error| AssetError::Media { source_id, error })?;
        self.active.push(ActiveDecoder { source_id, reader });
        Ok(&mut self.active.last_mut().expect("刚推入的解码器").reader)
    }
}

#[cfg(windows)]
impl AssetSession<SystemMediaOpener> {
    /// 生产预览/导出入口：每个会话各自按需打开并 LRU 限制 `MediaReader`。
    pub fn new(table: Arc<AssetTable>) -> Self {
        Self::with_opener(table, SystemMediaOpener::default())
    }

    #[cfg(test)]
    pub fn with_limit(
        table: Arc<AssetTable>,
        max_active_decoders: usize,
    ) -> Result<Self, AssetError> {
        Self::with_opener_and_limit(table, SystemMediaOpener { with_audio: true }, max_active_decoders)
    }
}

impl<O: MediaOpener> PcmSource for AssetSession<O> {
    fn read_samples(
        &mut self,
        source_id: SourceId,
        start_frame: u64,
        out: &mut [[f32; 2]],
    ) -> Result<(), AudioError> {
        match self.read_samples_checked(source_id, start_frame, out) {
            Ok(()) => Ok(()),
            Err(error) => {
                out.fill([0.0, 0.0]);
                Err(error)
            }
        }
    }
}

/// 源绝对秒向下换算为原生 100 ns；首帧或接点前的查询不会借用后面的帧。
pub(super) fn source_time_to_100ns(source_time: &Rational) -> Option<i64> {
    let ticks = source_time
        .checked_mul(&Rational::from_u64(10_000_000))
        .ok()?
        .floor_u64()?;
    i64::try_from(ticks).ok()
}

/// 按实际 `chunk.frames` 解交错；`Silent` / `Eof` 短尾补零，`Data` 短读视为读取器违约。
fn apply_pcm_chunk(
    chunk: &PcmChunk,
    requested_start: u64,
    interleaved: &[f32],
    out: &mut [[f32; 2]],
) -> Result<(), String> {
    if chunk.start_sample != requested_start {
        return Err(format!(
            "解码器返回的起始样本 {} 与请求 {} 不一致",
            chunk.start_sample, requested_start
        ));
    }
    let frames = chunk.frames;
    if frames > out.len() {
        return Err(format!(
            "解码器声明的 PCM 帧数 {frames} 超过请求帧数 {}",
            out.len()
        ));
    }
    let needed = frames
        .checked_mul(2)
        .ok_or_else(|| "解码器返回的 PCM 帧数溢出".to_string())?;
    if interleaved.len() != needed {
        return Err(format!(
            "解码器返回的 PCM 样本数 {} 与声明帧数 {frames} 不符（应为 {needed}）",
            interleaved.len()
        ));
    }
    if chunk.status == PcmStatus::Silent && interleaved.iter().any(|sample| *sample != 0.0) {
        return Err("解码器声明 Silent 状态但返回了非零有效音频".to_string());
    }
    for (index, frame) in out.iter_mut().take(frames).enumerate() {
        *frame = [interleaved[index * 2], interleaved[index * 2 + 1]];
    }
    match chunk.status {
        PcmStatus::Data => {
            if frames != out.len() {
                return Err(format!(
                    "解码器声明 Data 状态但仅返回 {frames}/{} 帧",
                    out.len()
                ));
            }
        }
        PcmStatus::Silent | PcmStatus::Eof => {
            for frame in out.iter_mut().skip(frames) {
                *frame = [0.0, 0.0];
            }
        }
    }
    Ok(())
}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::super::audio::AudioRenderer;
    use super::super::reader::{BgraFrame, MediaError, PcmChunk, PcmStatus};
    use super::super::timeline::{FrameRate, Source, Timeline};
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn r(num: i128, den: i128) -> Rational {
        Rational::new(num, den).unwrap()
    }

    fn cfr_source(name: &str, duration_secs: i128) -> Source {
        Source::cfr(name, r(duration_secs, 1), FrameRate::Fps30).unwrap()
    }

    fn assert_frame_cleared(frame: &BgraFrame) {
        assert_eq!(frame.width, 0);
        assert_eq!(frame.height, 0);
        assert_eq!(frame.stride, 0);
        assert_eq!(frame.pts_us, 0);
        assert_eq!(frame.duration_us, 0);
        assert!(frame.bgra.is_empty());
    }

    fn tone_frame(tag: u8, absolute_sample: u64) -> [f32; 2] {
        let left = (absolute_sample % 512) as f32 / 512.0 + f32::from(tag) * 1e-6;
        [left, -left]
    }

    fn fill_tone(tag: u8, start_sample: u64, frames: usize, out: &mut Vec<f32>) {
        out.clear();
        out.reserve(frames * 2);
        for offset in 0..frames {
            let frame = tone_frame(tag, start_sample + offset as u64);
            out.push(frame[0]);
            out.push(frame[1]);
        }
    }

    fn fill_late_audio(
        tag: u8,
        first_audio_sample: u64,
        start_sample: u64,
        frames: usize,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        out.reserve(frames * 2);
        for offset in 0..frames {
            let absolute = start_sample + offset as u64;
            let frame = if absolute < first_audio_sample {
                [0.0f32, 0.0f32]
            } else {
                tone_frame(tag, absolute)
            };
            out.push(frame[0]);
            out.push(frame[1]);
        }
    }

    #[derive(Clone, Debug)]
    enum FakePcmMode {
        Tone {
            total_samples: u64,
        },
        LateAudio {
            total_samples: u64,
            first_audio_sample: u64,
        },
        Silent {
            total_samples: u64,
            max_report_frames: Option<usize>,
        },
        SilentNonZero {
            total_samples: u64,
        },
        MismatchedStart {
            total_samples: u64,
            returned_start: u64,
        },
        ShortData {
            total_samples: u64,
            report_frames: usize,
        },
        Error(MediaError),
    }

    #[derive(Clone, Debug)]
    struct FakeSpec {
        tag: u8,
        video_pts_us: Vec<i64>,
        duration_us: u64,
        pcm: FakePcmMode,
        frame_error: Option<MediaError>,
    }

    fn tone_spec(tag: u8, video_pts_us: &[i64], duration_us: u64, total_samples: u64) -> FakeSpec {
        FakeSpec {
            tag,
            video_pts_us: video_pts_us.to_vec(),
            duration_us,
            pcm: FakePcmMode::Tone { total_samples },
            frame_error: None,
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FakeFrameRequest {
        instance: usize,
        path: PathBuf,
        source_100ns: i64,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FakePcmRequest {
        instance: usize,
        path: PathBuf,
        start_sample: u64,
        frames: usize,
    }

    #[derive(Default)]
    struct FakeTracker {
        next_instance: AtomicUsize,
        opens: AtomicUsize,
        drops: AtomicUsize,
        live: AtomicUsize,
        max_live: AtomicUsize,
        frame_requests: Mutex<Vec<FakeFrameRequest>>,
        pcm_requests: Mutex<Vec<FakePcmRequest>>,
    }

    impl FakeTracker {
        fn opens(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }

        fn drops(&self) -> usize {
            self.drops.load(Ordering::SeqCst)
        }

        fn live(&self) -> usize {
            self.live.load(Ordering::SeqCst)
        }

        fn max_live(&self) -> usize {
            self.max_live.load(Ordering::SeqCst)
        }

        fn frame_requests(&self) -> Vec<FakeFrameRequest> {
            self.frame_requests.lock().unwrap().clone()
        }

        fn pcm_requests(&self) -> Vec<FakePcmRequest> {
            self.pcm_requests.lock().unwrap().clone()
        }
    }

    #[derive(Clone)]
    struct FakeOpener {
        specs: Arc<HashMap<PathBuf, FakeSpec>>,
        tracker: Arc<FakeTracker>,
    }

    impl FakeOpener {
        fn new(specs: Vec<(PathBuf, FakeSpec)>, tracker: Arc<FakeTracker>) -> Self {
            Self {
                specs: Arc::new(specs.into_iter().collect()),
                tracker,
            }
        }
    }

    struct FakeDecoder {
        path: PathBuf,
        spec: FakeSpec,
        instance: usize,
        tracker: Arc<FakeTracker>,
    }

    impl Drop for FakeDecoder {
        fn drop(&mut self) {
            self.tracker.drops.fetch_add(1, Ordering::SeqCst);
            self.tracker.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl MediaOpener for FakeOpener {
        type Reader = FakeDecoder;

        fn open(&self, path: &Path) -> Result<Self::Reader, MediaError> {
            let spec = self.specs.get(path).cloned().ok_or_else(|| {
                MediaError::Io(format!("模拟读取器未配置路径 {}", path.display()))
            })?;
            let instance = self.tracker.next_instance.fetch_add(1, Ordering::SeqCst);
            self.tracker.opens.fetch_add(1, Ordering::SeqCst);
            let live = self.tracker.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.tracker.max_live.fetch_max(live, Ordering::SeqCst);
            Ok(FakeDecoder {
                path: path.to_path_buf(),
                spec,
                instance,
                tracker: Arc::clone(&self.tracker),
            })
        }
    }

    impl MediaDecoder for FakeDecoder {
        fn frame_at_100ns(
            &mut self,
            source_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, MediaError> {
            self.tracker
                .frame_requests
                .lock()
                .unwrap()
                .push(FakeFrameRequest {
                    instance: self.instance,
                    path: self.path.clone(),
                    source_100ns,
                });
            if let Some(error) = &self.spec.frame_error {
                return Err(error.clone());
            }
            let Some(&first_pts) = self.spec.video_pts_us.first() else {
                return Err(MediaError::NoVideo);
            };
            if source_100ns < 0 {
                return Err(MediaError::InvalidArgument("模拟帧时间为负".to_string()));
            }
            if source_100ns < first_pts * 10 {
                return Err(MediaError::BeforeStart {
                    first_pts_100ns: first_pts * 10,
                });
            }
            if source_100ns as u64 >= self.spec.duration_us * 10 {
                return Err(MediaError::Eof);
            }
            let position = self
                .spec
                .video_pts_us
                .partition_point(|pts| *pts * 10 <= source_100ns);
            let Some(frame_index) = position.checked_sub(1) else {
                return Err(MediaError::BeforeStart {
                    first_pts_100ns: first_pts * 10,
                });
            };
            let pts_us = self.spec.video_pts_us[frame_index];
            out.width = 2;
            out.height = 1;
            out.stride = 8;
            out.pts_us = pts_us;
            out.duration_us = 0;
            out.bgra = vec![self.spec.tag, frame_index as u8, 0, 255];
            Ok(VideoFrameTiming {
                pts_100ns: pts_us * 10,
                duration_100ns: 0,
            })
        }

        fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            self.tracker
                .pcm_requests
                .lock()
                .unwrap()
                .push(FakePcmRequest {
                    instance: self.instance,
                    path: self.path.clone(),
                    start_sample,
                    frames,
                });
            match &self.spec.pcm {
                FakePcmMode::Error(error) => Err(error.clone()),
                FakePcmMode::Tone { total_samples } => {
                    let total = *total_samples;
                    if start_sample >= total {
                        out.clear();
                        return Ok(PcmChunk {
                            frames: 0,
                            status: PcmStatus::Eof,
                            start_sample,
                        });
                    }
                    let remaining = usize::try_from(total - start_sample).unwrap_or(usize::MAX);
                    let available = frames.min(remaining);
                    fill_tone(self.spec.tag, start_sample, available, out);
                    Ok(PcmChunk {
                        frames: available,
                        status: if available == frames {
                            PcmStatus::Data
                        } else {
                            PcmStatus::Eof
                        },
                        start_sample,
                    })
                }
                FakePcmMode::LateAudio {
                    total_samples,
                    first_audio_sample,
                } => {
                    if start_sample >= *total_samples {
                        out.clear();
                        return Ok(PcmChunk {
                            frames: 0,
                            status: PcmStatus::Eof,
                            start_sample,
                        });
                    }
                    let remaining =
                        usize::try_from(*total_samples - start_sample).unwrap_or(usize::MAX);
                    let available = frames.min(remaining);
                    fill_late_audio(
                        self.spec.tag,
                        *first_audio_sample,
                        start_sample,
                        available,
                        out,
                    );
                    Ok(PcmChunk {
                        frames: available,
                        status: if available == frames {
                            PcmStatus::Data
                        } else {
                            PcmStatus::Eof
                        },
                        start_sample,
                    })
                }
                FakePcmMode::Silent {
                    total_samples,
                    max_report_frames,
                } => {
                    if start_sample >= *total_samples {
                        out.clear();
                        return Ok(PcmChunk {
                            frames: 0,
                            status: PcmStatus::Eof,
                            start_sample,
                        });
                    }
                    let remaining =
                        usize::try_from(*total_samples - start_sample).unwrap_or(usize::MAX);
                    let available = frames.min(remaining);
                    let reported = max_report_frames.map_or(available, |cap| available.min(cap));
                    out.clear();
                    out.resize(reported * 2, 0.0);
                    Ok(PcmChunk {
                        frames: reported,
                        status: PcmStatus::Silent,
                        start_sample,
                    })
                }
                FakePcmMode::SilentNonZero { total_samples } => {
                    if start_sample >= *total_samples {
                        out.clear();
                        return Ok(PcmChunk {
                            frames: 0,
                            status: PcmStatus::Eof,
                            start_sample,
                        });
                    }
                    let remaining =
                        usize::try_from(*total_samples - start_sample).unwrap_or(usize::MAX);
                    let reported = frames.min(remaining);
                    out.clear();
                    out.reserve(reported * 2);
                    for _ in 0..reported {
                        out.push(0.25);
                        out.push(-0.25);
                    }
                    Ok(PcmChunk {
                        frames: reported,
                        status: PcmStatus::Silent,
                        start_sample,
                    })
                }
                FakePcmMode::MismatchedStart {
                    total_samples,
                    returned_start,
                } => {
                    if start_sample >= *total_samples {
                        out.clear();
                        return Ok(PcmChunk {
                            frames: 0,
                            status: PcmStatus::Eof,
                            start_sample,
                        });
                    }
                    let remaining =
                        usize::try_from(*total_samples - start_sample).unwrap_or(usize::MAX);
                    let available = frames.min(remaining);
                    fill_tone(self.spec.tag, start_sample, available, out);
                    Ok(PcmChunk {
                        frames: available,
                        status: if available == frames {
                            PcmStatus::Data
                        } else {
                            PcmStatus::Eof
                        },
                        start_sample: *returned_start,
                    })
                }
                FakePcmMode::ShortData {
                    total_samples,
                    report_frames,
                } => {
                    if start_sample >= *total_samples {
                        out.clear();
                        return Ok(PcmChunk {
                            frames: 0,
                            status: PcmStatus::Eof,
                            start_sample,
                        });
                    }
                    let remaining =
                        usize::try_from(*total_samples - start_sample).unwrap_or(usize::MAX);
                    let available = frames.min(remaining);
                    let reported = available.min(*report_frames);
                    fill_tone(self.spec.tag, start_sample, reported, out);
                    Ok(PcmChunk {
                        frames: reported,
                        status: PcmStatus::Data,
                        start_sample,
                    })
                }
            }
        }
    }

    #[test]
    fn same_display_name_sources_bind_independently() {
        let mut table = AssetTable::new();
        assert!(table.is_empty());
        let source_a = Source::cfr("同名.mp4", r(5, 1), FrameRate::Fps30).unwrap();
        let source_b = Source::cfr("同名.mp4", r(5, 1), FrameRate::Fps30).unwrap();
        assert_ne!(source_a.id(), source_b.id());
        assert_eq!(source_a.name, source_b.name);
        let path_a = PathBuf::from("/模拟/素材A.mp4");
        let path_b = PathBuf::from("/模拟/素材B.mp4");
        table
            .register(source_a.id(), source_a.name.clone(), path_a.clone())
            .unwrap();
        table
            .register(source_b.id(), source_b.name.clone(), path_b.clone())
            .unwrap();
        assert_eq!(table.len(), 2);
        assert_eq!(table.iter().count(), 2);
        assert_eq!(table.get(source_a.id()).unwrap().path, path_a);
        assert_eq!(table.get(source_b.id()).unwrap().path, path_b);
        assert_eq!(table.get(source_a.id()).unwrap().display_name, "同名.mp4");
        assert_eq!(table.get(source_b.id()).unwrap().display_name, "同名.mp4");

        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(
            vec![
                (path_a, tone_spec(1, &[0, 100_000], 5_000_000, 10)),
                (path_b, tone_spec(2, &[0, 100_000], 5_000_000, 10)),
            ],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table, opener);
        let mut frame_a = BgraFrame::default();
        session
            .frame_at(source_a.id(), &r(1, 10), &mut frame_a)
            .unwrap();
        assert_eq!(frame_a.bgra[0], 1);
        assert_eq!(frame_a.pts_us, 100_000);
        let mut frame_b = BgraFrame::default();
        session
            .frame_at(source_b.id(), &r(0, 1), &mut frame_b)
            .unwrap();
        assert_eq!(frame_b.bgra[0], 2);
        assert_eq!(frame_b.pts_us, 0);
        assert_eq!(session.active_decoders(), 2);
        assert_eq!(tracker.opens(), 2);
    }

    #[test]
    fn duplicate_registration_is_rejected_without_overwrite() {
        let mut table = AssetTable::new();
        let source = cfr_source("重复.mp4", 5);
        let original_path = PathBuf::from("/模拟/原始.mp4");
        table
            .register(source.id(), source.name.clone(), original_path.clone())
            .unwrap();
        let error = table
            .register(source.id(), "覆盖名", "/模拟/覆盖.mp4")
            .unwrap_err();
        assert_eq!(error, AssetError::DuplicateSource(source.id()));
        assert!(error.to_string().contains(&source.id().to_string()));
        let entry = table.get(source.id()).unwrap();
        assert_eq!(entry.path, original_path);
        assert_eq!(entry.display_name, source.name);
        assert_eq!(table.len(), 1);

        let empty_source = cfr_source("空路径.mp4", 5);
        let error = table
            .register(empty_source.id(), empty_source.name.clone(), "")
            .unwrap_err();
        assert_eq!(error, AssetError::InvalidPath(empty_source.id()));
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn unknown_source_errors_are_explicit_and_clear_outputs() {
        let mut table = AssetTable::new();
        let source = cfr_source("已注册.mp4", 2);
        let unregistered = cfr_source("未注册.mp4", 2);
        let path = PathBuf::from("/模拟/已注册.mp4");
        table
            .register(source.id(), source.name.clone(), path.clone())
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(
            vec![(path, tone_spec(1, &[0, 100_000], 2_000_000, 20))],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table, opener);
        let mut frame = BgraFrame {
            width: 4,
            height: 2,
            stride: 16,
            pts_us: 77,
            duration_us: 33,
            bgra: vec![1, 2, 3, 4],
        };
        let error = session
            .frame_at(unregistered.id(), &r(0, 1), &mut frame)
            .unwrap_err();
        assert_eq!(error, AssetError::UnknownSource(unregistered.id()));
        assert_frame_cleared(&frame);
        assert_eq!(session.active_decoders(), 0);
        assert_eq!(tracker.opens(), 0);

        let mut pcm = vec![[1.0f32, -1.0]; 4];
        let error = session
            .read_samples(unregistered.id(), 11, &mut pcm)
            .unwrap_err();
        match error {
            AudioError::SourceRead {
                source_id,
                start_frame,
                message,
            } => {
                assert_eq!(source_id, unregistered.id());
                assert_eq!(start_frame, 11);
                assert!(message.contains("未注册"));
                assert!(message.contains(&unregistered.id().to_string()));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(pcm.iter().all(|frame| *frame == [0.0, 0.0]));
        assert_eq!(session.active_decoders(), 0);
        assert_eq!(tracker.opens(), 0);

        // 已打开其他素材时，缺绑定仍直接报错且不扰动现有解码器。
        let mut valid_frame = BgraFrame::default();
        session
            .frame_at(source.id(), &r(0, 1), &mut valid_frame)
            .unwrap();
        assert_eq!(valid_frame.bgra[0], 1);
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 1);
        let error = session
            .frame_at(unregistered.id(), &r(0, 1), &mut frame)
            .unwrap_err();
        assert_eq!(error, AssetError::UnknownSource(unregistered.id()));
        assert_frame_cleared(&frame);
        let mut pcm_after = vec![[1.0f32, -1.0]; 2];
        let error = session
            .read_samples(unregistered.id(), 0, &mut pcm_after)
            .unwrap_err();
        assert!(
            matches!(error, AudioError::SourceRead { source_id, .. } if source_id == unregistered.id())
        );
        assert!(pcm_after.iter().all(|frame| *frame == [0.0, 0.0]));
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 1);
        let mut valid_pcm = vec![[0.0f32; 2]; 2];
        session
            .read_samples(source.id(), 0, &mut valid_pcm)
            .unwrap();
        assert_eq!(valid_pcm[0], tone_frame(1, 0));
        assert_eq!(valid_pcm[1], tone_frame(1, 1));
    }

    #[test]
    fn vfr_frame_read_preserves_actual_pts_and_shared_source_clock() {
        let pts = vec![r(1, 1), r(11, 10), r(6, 5), r(3, 2)];
        let source = Source::vfr("变帧率.mp4", r(5, 1), pts).unwrap();
        assert_eq!(source.frame_index(&r(115, 100)), Some(1));
        let path = PathBuf::from("/模拟/变帧率.mp4");
        let mut table = AssetTable::new();
        table
            .register(source.id(), source.name.clone(), path.clone())
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(
            vec![(
                path.clone(),
                tone_spec(
                    7,
                    &[1_000_000, 1_100_000, 1_200_000, 1_500_000],
                    5_000_000,
                    96_000,
                ),
            )],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table, opener);
        let mut frame = BgraFrame::default();
        session
            .frame_at(source.id(), &r(115, 100), &mut frame)
            .unwrap();
        assert_eq!(frame.pts_us, 1_100_000);
        assert_eq!(frame.bgra[0], 7);
        assert_eq!(frame.bgra[1], 1);
        let frame_requests = tracker.frame_requests();
        let last_frame = frame_requests.last().unwrap();
        assert_eq!(last_frame.path, path);
        assert_eq!(last_frame.source_100ns, 11_500_000);

        let mut later = BgraFrame::default();
        session
            .frame_at(source.id(), &r(13, 10), &mut later)
            .unwrap();
        assert_eq!(later.pts_us, 1_200_000);
        assert_eq!(later.bgra[1], 2);

        let mut pcm = vec![[0.0f32; 2]; 2];
        session.read_samples(source.id(), 48_000, &mut pcm).unwrap();
        assert_eq!(pcm[0], tone_frame(7, 48_000));
        assert_eq!(pcm[1], tone_frame(7, 48_001));
        let pcm_requests = tracker.pcm_requests();
        let last_pcm = pcm_requests.last().unwrap();
        assert_eq!(last_pcm.start_sample, 48_000);
        assert_eq!(last_pcm.frames, 2);
        assert_eq!(source_time_to_100ns(&r(1, 3)), Some(3_333_333));
    }

    #[test]
    fn frame_errors_clear_output_and_keep_explicit_causes() {
        let mut table = AssetTable::new();
        let source = cfr_source("正常.mp4", 2);
        let broken = cfr_source("坏帧.mp4", 2);
        let missing = cfr_source("打不开.mp4", 2);
        let good_path = PathBuf::from("/模拟/正常.mp4");
        let broken_path = PathBuf::from("/模拟/坏帧.mp4");
        let missing_path = PathBuf::from("/模拟/打不开.mp4");
        table
            .register(source.id(), source.name.clone(), good_path.clone())
            .unwrap();
        table
            .register(broken.id(), broken.name.clone(), broken_path.clone())
            .unwrap();
        table
            .register(missing.id(), missing.name.clone(), missing_path)
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let mut broken_spec = tone_spec(3, &[0, 100_000], 2_000_000, 10);
        broken_spec.frame_error = Some(MediaError::Corrupt("模拟帧解码失败".to_string()));
        let opener = FakeOpener::new(
            vec![
                (
                    good_path,
                    tone_spec(1, &[1_000_000, 1_100_000], 2_000_000, 10),
                ),
                (broken_path, broken_spec),
            ],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table, opener);
        let mut frame = BgraFrame {
            width: 9,
            height: 9,
            stride: 36,
            pts_us: 123,
            duration_us: 456,
            bgra: vec![9; 8],
        };
        let error = session
            .frame_at(broken.id(), &r(0, 1), &mut frame)
            .unwrap_err();
        match error {
            AssetError::Media { source_id, error } => {
                assert_eq!(source_id, broken.id());
                assert_eq!(error, MediaError::Corrupt("模拟帧解码失败".to_string()));
                assert!(error.to_string().contains("模拟帧解码失败"));
            }
            other => panic!("应返回 Media 错误，实际：{other:?}"),
        }
        assert_frame_cleared(&frame);

        let error = session
            .frame_at(missing.id(), &r(0, 1), &mut frame)
            .unwrap_err();
        assert!(matches!(
            error,
            AssetError::Media {
                source_id,
                error: MediaError::Io(_)
            } if source_id == missing.id()
        ));
        assert_frame_cleared(&frame);

        let error = session
            .frame_at(source.id(), &r(0, 1), &mut frame)
            .unwrap_err();
        assert!(matches!(
            error,
            AssetError::Media {
                source_id,
                error: MediaError::BeforeStart { first_pts_100ns: 10_000_000 }
            } if source_id == source.id()
        ));
        assert_frame_cleared(&frame);

        let error = session
            .frame_at(source.id(), &r(i128::MAX, 1), &mut frame)
            .unwrap_err();
        assert!(matches!(
            error,
            AssetError::TimeOverflow { source_id, .. } if source_id == source.id()
        ));
        assert_frame_cleared(&frame);
    }

    #[test]
    fn pcm_adapter_deinterleaves_and_handles_short_tail_silent_and_errors() {
        let mut table = AssetTable::new();
        let eof_source = cfr_source("短读.mp4", 2);
        let silent_full = cfr_source("无声满帧.mp4", 2);
        let silent_short = cfr_source("无声短读.mp4", 2);
        let pcm_error = cfr_source("坏音轨.mp4", 2);
        let short_data = cfr_source("短Data.mp4", 2);
        let open_error = cfr_source("打不开音频.mp4", 2);
        let eof_path = PathBuf::from("/模拟/短读.mp4");
        let silent_full_path = PathBuf::from("/模拟/无声满帧.mp4");
        let silent_short_path = PathBuf::from("/模拟/无声短读.mp4");
        let pcm_error_path = PathBuf::from("/模拟/坏音轨.mp4");
        let short_data_path = PathBuf::from("/模拟/短Data.mp4");
        let open_error_path = PathBuf::from("/模拟/打不开音频.mp4");
        for (source, path) in [
            (&eof_source, &eof_path),
            (&silent_full, &silent_full_path),
            (&silent_short, &silent_short_path),
            (&pcm_error, &pcm_error_path),
            (&short_data, &short_data_path),
            (&open_error, &open_error_path),
        ] {
            table
                .register(source.id(), source.name.clone(), path.clone())
                .unwrap();
        }
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let mut silent_full_spec = tone_spec(4, &[0], 2_000_000, 100);
        silent_full_spec.pcm = FakePcmMode::Silent {
            total_samples: 100,
            max_report_frames: None,
        };
        let mut silent_short_spec = tone_spec(5, &[0], 2_000_000, 100);
        silent_short_spec.pcm = FakePcmMode::Silent {
            total_samples: 100,
            max_report_frames: Some(2),
        };
        let mut pcm_error_spec = tone_spec(6, &[0], 2_000_000, 100);
        pcm_error_spec.pcm =
            FakePcmMode::Error(MediaError::Corrupt("模拟 PCM 解码失败".to_string()));
        let mut short_data_spec = tone_spec(7, &[0], 2_000_000, 100);
        short_data_spec.pcm = FakePcmMode::ShortData {
            total_samples: 100,
            report_frames: 2,
        };
        let opener = FakeOpener::new(
            vec![
                (eof_path.clone(), tone_spec(3, &[0], 2_000_000, 5)),
                (silent_full_path, silent_full_spec),
                (silent_short_path, silent_short_spec),
                (pcm_error_path.clone(), pcm_error_spec),
                (short_data_path.clone(), short_data_spec),
            ],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener_and_limit(table, opener, 8).unwrap();

        let mut eof_out = vec![[9.0f32, -9.0]; 4];
        session
            .read_samples(eof_source.id(), 2, &mut eof_out)
            .unwrap();
        assert_eq!(eof_out[0], tone_frame(3, 2));
        assert_eq!(eof_out[1], tone_frame(3, 3));
        assert_eq!(eof_out[2], tone_frame(3, 4));
        assert_eq!(eof_out[3], [0.0, 0.0]);
        let last_pcm = tracker.pcm_requests().pop().unwrap();
        assert_eq!(last_pcm.frames, 4);
        assert_eq!(last_pcm.start_sample, 2);
        assert_eq!(last_pcm.path, eof_path);

        let mut eof_zero = vec![[5.0f32, 5.0]; 3];
        session
            .read_samples(eof_source.id(), 5, &mut eof_zero)
            .unwrap();
        assert!(eof_zero.iter().all(|frame| *frame == [0.0, 0.0]));
        assert_eq!(tracker.pcm_requests().pop().unwrap().frames, 3);

        let mut silent_out = vec![[4.0f32, -4.0]; 5];
        session
            .read_samples(silent_full.id(), 0, &mut silent_out)
            .unwrap();
        assert!(silent_out.iter().all(|frame| *frame == [0.0, 0.0]));
        assert_eq!(tracker.pcm_requests().pop().unwrap().frames, 5);

        let mut silent_tail = vec![[4.0f32, -4.0]; 5];
        session
            .read_samples(silent_short.id(), 0, &mut silent_tail)
            .unwrap();
        assert!(silent_tail.iter().all(|frame| *frame == [0.0, 0.0]));
        assert_eq!(tracker.pcm_requests().pop().unwrap().frames, 5);

        let mut error_out = vec![[1.5f32, -1.5]; 3];
        let error = session
            .read_samples(pcm_error.id(), 7, &mut error_out)
            .unwrap_err();
        match error {
            AudioError::SourceRead {
                source_id,
                start_frame,
                message,
            } => {
                assert_eq!(source_id, pcm_error.id());
                assert_eq!(start_frame, 7);
                assert!(message.contains("模拟 PCM 解码失败"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(error_out.iter().all(|frame| *frame == [0.0, 0.0]));
        // 解码错误不可被缓存成静音：再次读取仍返回同一错误并清空输出。
        let mut retry_error_out = vec![[1.5f32, -1.5]; 3];
        let error = session
            .read_samples(pcm_error.id(), 7, &mut retry_error_out)
            .unwrap_err();
        match error {
            AudioError::SourceRead {
                source_id,
                start_frame,
                message,
            } => {
                assert_eq!(source_id, pcm_error.id());
                assert_eq!(start_frame, 7);
                assert!(message.contains("模拟 PCM 解码失败"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(retry_error_out.iter().all(|frame| *frame == [0.0, 0.0]));

        let mut short_data_out = vec![[2.0f32, 2.0]; 4];
        let error = session
            .read_samples(short_data.id(), 0, &mut short_data_out)
            .unwrap_err();
        match error {
            AudioError::SourceRead { message, .. } => {
                assert!(message.contains("Data"));
                assert!(message.contains("2/4"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(short_data_out.iter().all(|frame| *frame == [0.0, 0.0]));

        let mut open_error_out = vec![[3.0f32, 3.0]; 2];
        let error = session
            .read_samples(open_error.id(), 0, &mut open_error_out)
            .unwrap_err();
        match error {
            AudioError::SourceRead { message, .. } => {
                assert!(message.contains("模拟读取器未配置路径"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(open_error_out.iter().all(|frame| *frame == [0.0, 0.0]));
    }

    #[test]
    fn pcm_adapter_rejects_start_mismatch_and_nonzero_silent() {
        let mut table = AssetTable::new();
        let wrong_start = cfr_source("错起点.mp4", 2);
        let nonzero_silent = cfr_source("伪静音.mp4", 2);
        let wrong_path = PathBuf::from("/模拟/错起点.mp4");
        let silent_path = PathBuf::from("/模拟/伪静音.mp4");
        table
            .register(
                wrong_start.id(),
                wrong_start.name.clone(),
                wrong_path.clone(),
            )
            .unwrap();
        table
            .register(
                nonzero_silent.id(),
                nonzero_silent.name.clone(),
                silent_path.clone(),
            )
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let mut wrong_spec = tone_spec(1, &[0], 2_000_000, 200);
        wrong_spec.pcm = FakePcmMode::MismatchedStart {
            total_samples: 200,
            returned_start: 101,
        };
        let mut silent_spec = tone_spec(2, &[0], 2_000_000, 200);
        silent_spec.pcm = FakePcmMode::SilentNonZero { total_samples: 200 };
        let opener = FakeOpener::new(
            vec![(wrong_path, wrong_spec), (silent_path, silent_spec)],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table, opener);

        let mut wrong_out = vec![[7.0f32, -7.0]; 4];
        let error = session
            .read_samples(wrong_start.id(), 100, &mut wrong_out)
            .unwrap_err();
        match error {
            AudioError::SourceRead {
                source_id,
                start_frame,
                message,
            } => {
                assert_eq!(source_id, wrong_start.id());
                assert_eq!(start_frame, 100);
                assert!(message.contains("101"));
                assert!(message.contains("100"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(wrong_out.iter().all(|frame| *frame == [0.0, 0.0]));
        let request = tracker.pcm_requests().pop().unwrap();
        assert_eq!(request.start_sample, 100);
        assert_eq!(request.frames, 4);

        let mut silent_out = vec![[7.0f32, -7.0]; 4];
        let error = session
            .read_samples(nonzero_silent.id(), 0, &mut silent_out)
            .unwrap_err();
        match error {
            AudioError::SourceRead {
                source_id,
                start_frame,
                message,
            } => {
                assert_eq!(source_id, nonzero_silent.id());
                assert_eq!(start_frame, 0);
                assert!(message.contains("Silent"));
                assert!(message.contains("非零"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(silent_out.iter().all(|frame| *frame == [0.0, 0.0]));
    }

    #[test]
    fn pcm_adapter_preserves_late_audio_leading_silence() {
        let mut table = AssetTable::new();
        let source = cfr_source("迟到音频.mp4", 2);
        let path = PathBuf::from("/模拟/迟到音频.mp4");
        table
            .register(source.id(), source.name.clone(), path.clone())
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let mut spec = tone_spec(8, &[0], 2_000_000, 20);
        spec.pcm = FakePcmMode::LateAudio {
            total_samples: 20,
            first_audio_sample: 3,
        };
        let opener = FakeOpener::new(vec![(path, spec)], Arc::clone(&tracker));
        let mut session = AssetSession::with_opener(table, opener);

        let mut out = vec![[9.0f32, -9.0]; 7];
        session.read_samples(source.id(), 0, &mut out).unwrap();
        assert_eq!(out[0], [0.0, 0.0]);
        assert_eq!(out[1], [0.0, 0.0]);
        assert_eq!(out[2], [0.0, 0.0]);
        assert_eq!(out[3], tone_frame(8, 3));
        assert_eq!(out[4], tone_frame(8, 4));
        assert_eq!(out[5], tone_frame(8, 5));
        assert_eq!(out[6], tone_frame(8, 6));
        let requests = tracker.pcm_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].frames, 7);
        assert_eq!(requests[0].start_sample, 0);

        // 仅落在迟到音频首帧之前的窗口是真实前导静音，按 Data 原样保留而非报错或截断。
        let mut leading_only = vec![[5.0f32, 5.0]; 2];
        session
            .read_samples(source.id(), 0, &mut leading_only)
            .unwrap();
        assert_eq!(leading_only, vec![[0.0, 0.0], [0.0, 0.0]]);
        assert_eq!(tracker.pcm_requests().len(), 2);
        assert_eq!(tracker.pcm_requests()[1].frames, 2);
    }

    #[test]
    fn pcm_adapter_never_truncates_10x_source_window() {
        let source = cfr_source("十倍.mp4", 2);
        let path = PathBuf::from("/模拟/十倍.mp4");
        let mut table = AssetTable::new();
        table
            .register(source.id(), source.name.clone(), path.clone())
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(
            vec![(
                path.clone(),
                tone_spec(9, &[0, 100_000], 2_000_000, 200_000),
            )],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table, opener);
        let window = 1024 * 10 + 2 * 8 * 10 + 64;
        assert!(window > 10_000);
        let mut out = vec![[-1.0f32, 1.0]; window];
        session.read_samples(source.id(), 0, &mut out).unwrap();
        assert_eq!(out[0], tone_frame(9, 0));
        assert_eq!(out[5_000], tone_frame(9, 5_000));
        assert_eq!(out[window - 1], tone_frame(9, (window - 1) as u64));
        let request = tracker.pcm_requests().pop().unwrap();
        assert_eq!(request.frames, window);
        assert_eq!(request.path, path);

        let mut timeline = Timeline::new();
        timeline
            .append(source, Rational::zero(), r(2, 1), r(10, 1))
            .unwrap();
        let renderer = AudioRenderer::new(&timeline.snapshot()).unwrap();
        let mut rendered = Vec::new();
        let frames = renderer
            .render_block(&mut session, 0, &mut rendered)
            .unwrap();
        assert_eq!(frames, 1024);
        assert_eq!(rendered.len(), 1024 * 2);
        assert!(rendered.iter().all(|sample| sample.is_finite()));
        let max_requested = tracker
            .pcm_requests()
            .iter()
            .map(|request| request.frames)
            .max()
            .unwrap();
        assert!(
            max_requested > 10_000,
            "10× 源窗口仅请求了 {max_requested} 帧"
        );
    }

    #[test]
    fn split_reorder_undo_redo_reuse_single_binding_and_decoder() {
        let mut table = AssetTable::new();
        let source = cfr_source("切分素材.mp4", 10);
        let path = PathBuf::from("/模拟/切分素材.mp4");
        table
            .register(source.id(), source.name.clone(), path.clone())
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(
            vec![(
                path.clone(),
                tone_spec(
                    5,
                    &[0, 1_000_000, 2_000_000, 3_000_000, 4_000_000, 5_000_000],
                    10_000_000,
                    480_000,
                ),
            )],
            Arc::clone(&tracker),
        );
        let mut session = AssetSession::with_opener(table.clone(), opener);
        assert_eq!(session.active_decoders(), 0);
        assert_eq!(tracker.opens(), 0);

        let mut timeline = Timeline::new();
        let left = timeline
            .append(source.clone(), Rational::zero(), r(10, 1), r(1, 1))
            .unwrap();
        timeline.seek(r(3, 1));
        let right = timeline.split().unwrap();
        timeline.move_segment(right, -1).unwrap();
        timeline.undo().unwrap();
        timeline.undo().unwrap();
        assert_eq!(timeline.segments().len(), 1);
        assert_eq!(timeline.segments()[0].source.id(), source.id());
        timeline.redo().unwrap();
        timeline.redo().unwrap();
        assert!(timeline.segment(left).is_some());
        assert!(timeline.segment(right).is_some());
        assert_eq!(timeline.segments()[0].id, right);
        for segment in timeline.segments() {
            assert_eq!(segment.source.id(), source.id());
            let entry = table.get(segment.source.id()).unwrap();
            assert_eq!(entry.path, path);
            assert_eq!(entry.display_name, source.name);
        }
        assert_eq!(table.len(), 1);

        let mut frame = BgraFrame::default();
        session.frame_at(source.id(), &r(1, 1), &mut frame).unwrap();
        assert_eq!(frame.pts_us, 1_000_000);
        session.frame_at(source.id(), &r(4, 1), &mut frame).unwrap();
        assert_eq!(frame.pts_us, 4_000_000);
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 1);
    }

    #[test]
    fn preview_and_export_sessions_hold_independent_decoders() {
        let mut table = AssetTable::new();
        let source = cfr_source("独立会话.mp4", 5);
        let path = PathBuf::from("/模拟/独立会话.mp4");
        table
            .register(source.id(), source.name.clone(), path.clone())
            .unwrap();
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(
            vec![(
                path.clone(),
                tone_spec(1, &[0, 1_000_000, 2_000_000, 3_000_000], 5_000_000, 1_000),
            )],
            Arc::clone(&tracker),
        );
        let mut preview =
            AssetSession::with_opener_and_limit(table.clone(), opener.clone(), 2).unwrap();
        let mut export = AssetSession::with_opener_and_limit(table, opener, 2).unwrap();
        assert_eq!(tracker.opens(), 0);

        let mut preview_frame = BgraFrame::default();
        preview
            .frame_at(source.id(), &r(1, 1), &mut preview_frame)
            .unwrap();
        assert_eq!(preview_frame.pts_us, 1_000_000);
        assert_eq!(tracker.opens(), 1);
        assert_eq!(tracker.live(), 1);
        assert_eq!(preview.active_decoders(), 1);
        assert_eq!(export.active_decoders(), 0);

        let mut export_frame = BgraFrame::default();
        export
            .frame_at(source.id(), &r(2, 1), &mut export_frame)
            .unwrap();
        assert_eq!(export_frame.pts_us, 2_000_000);
        assert_eq!(tracker.opens(), 2);
        assert_eq!(tracker.live(), 2);
        let requests = tracker.frame_requests();
        assert_eq!(requests.len(), 2);
        assert_ne!(requests[0].instance, requests[1].instance);
        assert_eq!(requests[0].path, path);
        assert_eq!(requests[1].path, path);
        assert_eq!(requests[0].source_100ns, 10_000_000);
        assert_eq!(requests[1].source_100ns, 20_000_000);
        let preview_instance = requests[0].instance;
        let export_instance = requests[1].instance;

        let mut preview_again = BgraFrame::default();
        preview
            .frame_at(source.id(), &r(3, 1), &mut preview_again)
            .unwrap();
        assert_eq!(tracker.opens(), 2);
        assert_eq!(tracker.frame_requests()[2].instance, preview_instance);

        drop(preview);
        assert_eq!(tracker.live(), 1);
        assert_eq!(tracker.drops(), 1);
        let mut export_again = BgraFrame::default();
        export
            .frame_at(source.id(), &r(3, 1), &mut export_again)
            .unwrap();
        assert_eq!(export_again.pts_us, 3_000_000);
        assert_eq!(tracker.opens(), 2);
        assert_eq!(tracker.frame_requests()[3].instance, export_instance);
    }

    #[test]
    fn session_opens_on_demand_and_evicts_lru_decoders() {
        let mut table = AssetTable::new();
        let mut sources = Vec::new();
        let mut specs = Vec::new();
        for (index, name) in ["一.mp4", "二.mp4", "三.mp4"].iter().enumerate() {
            let source = cfr_source(name, 5);
            let path = PathBuf::from(format!("/模拟/{name}"));
            table
                .register(source.id(), source.name.clone(), path.clone())
                .unwrap();
            specs.push((
                path,
                tone_spec((index + 1) as u8, &[0, 100_000], 5_000_000, 10),
            ));
            sources.push(source);
        }
        let table = Arc::new(table);
        let tracker = Arc::new(FakeTracker::default());
        let opener = FakeOpener::new(specs, Arc::clone(&tracker));
        assert_eq!(
            AssetSession::with_opener_and_limit(table.clone(), opener.clone(), 0).err(),
            Some(AssetError::InvalidDecoderLimit)
        );
        let mut session = AssetSession::with_opener_and_limit(table, opener, 1).unwrap();
        assert_eq!(session.active_decoders(), 0);
        assert_eq!(tracker.opens(), 0);

        let mut frame = BgraFrame::default();
        session
            .frame_at(sources[0].id(), &r(0, 1), &mut frame)
            .unwrap();
        assert_eq!(frame.bgra[0], 1);
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 1);
        assert_eq!(tracker.live(), 1);
        assert_eq!(tracker.max_live(), 1);

        session
            .frame_at(sources[0].id(), &r(0, 1), &mut frame)
            .unwrap();
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 1);
        assert_eq!(tracker.max_live(), 1);

        session
            .frame_at(sources[1].id(), &r(0, 1), &mut frame)
            .unwrap();
        assert_eq!(frame.bgra[0], 2);
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 2);
        assert_eq!(tracker.drops(), 1);
        assert_eq!(tracker.live(), 1);
        assert_eq!(tracker.max_live(), 1);

        session
            .frame_at(sources[2].id(), &r(0, 1), &mut frame)
            .unwrap();
        assert_eq!(frame.bgra[0], 3);
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 3);
        assert_eq!(tracker.drops(), 2);
        assert_eq!(tracker.live(), 1);
        assert_eq!(tracker.max_live(), 1);

        session
            .frame_at(sources[0].id(), &r(0, 1), &mut frame)
            .unwrap();
        assert_eq!(frame.bgra[0], 1);
        assert_eq!(session.active_decoders(), 1);
        assert_eq!(tracker.opens(), 4);
        assert_eq!(tracker.drops(), 3);
        assert_eq!(tracker.live(), 1);
        assert_eq!(tracker.max_live(), 1);
    }
}
