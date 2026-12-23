//! 灵键快速剪辑 P6：预览、截帧、导出共用的纯画面处理。
//! 作者：yangyang
//!
//! 口径：
//! - 输入固定为 `reader.rs` 已校正的 top-down BGRA 显示平面（旋转与像素比已由读取器
//!   应用，紧致或带行填充步长均可），本模块绝不重复旋转或二次拉伸像素比；所有 `NormRect`
//!   都定义在该校正后源平面的归一化坐标上。
//! - 管线顺序：源平面最多 3 处马赛克（交叠区域按源像素块统一取平均，结果与添加顺序无关）→
//!   裁剪 → 按显示像素比等比缩放并居中补黑边到固定画布；导出画布宽高必须为正偶数。
//! - 遮挡边界按 floor/ceil 向外取整；放大按像素中心归属，缩小覆盖与遮挡有正面积交集的足迹。
//!   双线性插值只使用同归属采样点，1×1 退化块及没有遮挡采样点的已遮挡像素填不透明黑色。
//! - 逆映射与显示共用同一套裁剪/补边几何，供预览交互命中与叠加框定位。
//! - 帧尺寸、画布尺寸、步长、缓冲长度、乘法与分配全部显式检查；任何马赛克校验、映射或
//!   遮挡执行失败一律返回错误，绝不退回未遮挡源画面。
//!
//! 独立验证：临时 harness 用 `#[path]` 引入 `reader.rs`、`timeline.rs` 与本文件后
//! `rustc --edition=2021 -D warnings --test <harness.rs>`。

use super::reader::{BgraFrame, MAX_FRAME_BYTES, MAX_FRAME_DIMENSION};
use super::timeline::{NormRect, Segment, MAX_MOSAICS};

/// 马赛克块边长（校正后源平面像素），与原型 `cell = 14` 对齐。
pub const MOSAIC_CELL: u32 = 14;
/// 无法生成有效马赛克采样值时使用的固定不透明色（B,G,R,A）。
const MOSAIC_FALLBACK_BGRA: [u8; 4] = [0, 0, 0, 255];
/// 预览固定画布（与原型 1280×720 对齐）。
#[cfg(test)]
pub const PREVIEW_CANVAS: Canvas = Canvas {
    width: 1280,
    height: 720,
};
/// 导出固定画布（1080p，宽高均为偶数）。
pub const EXPORT_CANVAS: Canvas = Canvas {
    width: 1920,
    height: 1080,
};

// ── 错误与输出类型 ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EffectError {
    /// 源帧尺寸、步长或缓冲长度非法/溢出。
    InvalidFrame(String),
    /// 画布尺寸非法、溢出，或导出宽高不是偶数。
    InvalidCanvas(String),
    /// 裁剪矩形非法或映射后不足 1 像素。
    InvalidCrop,
    /// 马赛克矩形非法。
    InvalidMosaic,
    /// 每段最多 3 处马赛克。
    MosaicLimitReached,
    /// 马赛克映射或遮挡执行失败；禁止退回未遮挡画面。
    MosaicFailed(String),
    /// 逆映射坐标或叠加矩形非法。
    InvalidCoordinate(String),
    /// 有界缓冲分配失败。
    AllocationFailed(usize),
}

impl std::fmt::Display for EffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFrame(message) => write!(f, "源帧非法：{message}"),
            Self::InvalidCanvas(message) => write!(f, "画布非法：{message}"),
            Self::InvalidCrop => write!(f, "裁剪矩形非法或映射后不足 1 像素"),
            Self::InvalidMosaic => write!(f, "马赛克矩形非法"),
            Self::MosaicLimitReached => write!(f, "每段最多 3 处马赛克"),
            Self::MosaicFailed(message) => write!(f, "马赛克遮挡失败：{message}"),
            Self::InvalidCoordinate(message) => write!(f, "坐标非法：{message}"),
            Self::AllocationFailed(bytes) => write!(f, "有界缓冲分配失败（{bytes} 字节）"),
        }
    }
}

impl std::error::Error for EffectError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Result<Self, EffectError> {
        validate_canvas_size(width, height)?;
        Ok(Self { width, height })
    }

    /// 构造导出画布：在常规校验外要求宽高均为正偶数（H.264 编码尺寸约束）。
    pub fn export(width: u32, height: u32) -> Result<Self, EffectError> {
        validate_even_canvas(width, height)?;
        Self::new(width, height)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 一次渲染的源/画布几何关系；坐标映射与叠加层绘制都以它为准。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameLayout {
    pub source_width: u32,
    pub source_height: u32,
    pub canvas: Canvas,
    /// 生效的源归一化裁剪区域（无裁剪时为整幅 `[0,1]`）。
    pub crop: NormRect,
    /// 裁剪映射到源平面的整数像素矩形。
    pub source_rect: PixelRect,
    /// 缩放后内容在画布上的整数像素矩形（其余区域为不透明黑边）。
    pub dest_rect: PixelRect,
}

impl FrameLayout {
    /// 源归一化坐标 → 画布连续像素坐标；补边区会得到内容矩形之外的坐标。
    pub fn source_to_canvas(&self, nx: f64, ny: f64) -> Result<(f64, f64), EffectError> {
        self.validate_geometry()?;
        if !nx.is_finite() || !ny.is_finite() {
            return Err(EffectError::InvalidCoordinate(
                "源归一化坐标必须为有限数。".to_string(),
            ));
        }
        let x = f64::from(self.dest_rect.x)
            + (nx * f64::from(self.source_width) - f64::from(self.source_rect.x))
                / f64::from(self.source_rect.width)
                * f64::from(self.dest_rect.width);
        let y = f64::from(self.dest_rect.y)
            + (ny * f64::from(self.source_height) - f64::from(self.source_rect.y))
                / f64::from(self.source_rect.height)
                * f64::from(self.dest_rect.height);
        if !x.is_finite() || !y.is_finite() {
            return Err(EffectError::InvalidCoordinate(
                "源坐标映射结果溢出。".to_string(),
            ));
        }
        Ok((x, y))
    }

    /// 画布连续像素坐标 → 源归一化坐标；与显示使用同一裁剪/补边几何，不自动裁剪到 `[0,1]`。
    pub fn canvas_to_source(&self, cx: f64, cy: f64) -> Result<(f64, f64), EffectError> {
        self.validate_geometry()?;
        if !cx.is_finite() || !cy.is_finite() {
            return Err(EffectError::InvalidCoordinate(
                "画布坐标必须为有限数。".to_string(),
            ));
        }
        let nx = (f64::from(self.source_rect.x)
            + (cx - f64::from(self.dest_rect.x)) / f64::from(self.dest_rect.width)
                * f64::from(self.source_rect.width))
            / f64::from(self.source_width);
        let ny = (f64::from(self.source_rect.y)
            + (cy - f64::from(self.dest_rect.y)) / f64::from(self.dest_rect.height)
                * f64::from(self.source_rect.height))
            / f64::from(self.source_height);
        if !nx.is_finite() || !ny.is_finite() {
            return Err(EffectError::InvalidCoordinate(
                "画布坐标映射结果溢出。".to_string(),
            ));
        }
        Ok((nx, ny))
    }

    /// 与原型 `norm()` 一致的交互口径：逆映射后裁剪到 `[0,1]`。
    pub fn canvas_to_source_clamped(&self, cx: f64, cy: f64) -> Result<(f64, f64), EffectError> {
        let (nx, ny) = self.canvas_to_source(cx, cy)?;
        Ok((nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0)))
    }

    /// 源归一化矩形 → 画布连续矩形 `(x, y, w, h)`，用于绘制裁剪/马赛克叠加框。
    #[cfg(test)]
    pub fn source_rect_to_canvas(
        &self,
        rect: &NormRect,
    ) -> Result<(f64, f64, f64, f64), EffectError> {
        rect.validate().map_err(|_| {
            EffectError::InvalidCoordinate("叠加矩形必须为源平面内的有限归一化矩形。".to_string())
        })?;
        let (x0, y0) = self.source_to_canvas(rect.x, rect.y)?;
        let (x1, y1) = self.source_to_canvas(rect.x + rect.w, rect.y + rect.h)?;
        Ok((x0, y0, x1 - x0, y1 - y0))
    }

    fn validate_geometry(&self) -> Result<(), EffectError> {
        self.crop
            .validate()
            .map_err(|_| EffectError::InvalidCoordinate("布局裁剪矩形非法。".to_string()))?;
        if self.dest_rect.width == 0
            || self.dest_rect.height == 0
            || self.source_width == 0
            || self.source_height == 0
            || self.source_rect.width == 0
            || self.source_rect.height == 0
            || self
                .source_rect
                .x
                .checked_add(self.source_rect.width)
                .map_or(true, |right| right > self.source_width)
            || self
                .source_rect
                .y
                .checked_add(self.source_rect.height)
                .map_or(true, |bottom| bottom > self.source_height)
            || self
                .dest_rect
                .x
                .checked_add(self.dest_rect.width)
                .map_or(true, |right| right > self.canvas.width)
            || self
                .dest_rect
                .y
                .checked_add(self.dest_rect.height)
                .map_or(true, |bottom| bottom > self.canvas.height)
        {
            return Err(EffectError::InvalidCoordinate(
                "布局目标矩形非法或超出画布。".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct RenderedFrame {
    /// 固定画布大小的紧致 top-down BGRA 帧，保留输入帧的 PTS/时长。
    pub frame: BgraFrame,
    pub layout: FrameLayout,
}

// ── 公开入口：预览 / 截帧 / 导出 ────────────────────────────────────────────

/// 预览、截帧、导出共用的真实像素管线。
pub fn render_frame(
    frame: &BgraFrame,
    segment: &Segment,
    canvas: Canvas,
) -> Result<RenderedFrame, EffectError> {
    let (row_bytes, src_stride, _) = validate_frame(frame)?;
    let out_bytes = validate_canvas_size(canvas.width, canvas.height)?;

    // 先校验全部几何输入，再分配缓冲；马赛克失败一律向上返回，禁止回退未遮挡画面。
    if segment.mosaic.len() > MAX_MOSAICS {
        return Err(EffectError::MosaicLimitReached);
    }
    let crop = segment.crop.unwrap_or(NormRect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    });
    crop.validate().map_err(|_| EffectError::InvalidCrop)?;
    for rect in &segment.mosaic {
        rect.validate().map_err(|_| EffectError::InvalidMosaic)?;
    }

    let source_rect =
        map_crop_rect(crop, frame.width, frame.height).ok_or(EffectError::InvalidCrop)?;
    let mut mosaic_rects = [PixelRect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    }; MAX_MOSAICS];
    let mut mosaic_count = 0usize;
    for rect in &segment.mosaic {
        let mapped = map_mosaic_rect(*rect, frame.width, frame.height).ok_or_else(|| {
            EffectError::MosaicFailed("马赛克区域映射后不足 1 像素。".to_string())
        })?;
        mosaic_rects[mosaic_count] = mapped;
        mosaic_count += 1;
    }
    let mosaic_rects = &mosaic_rects[..mosaic_count];

    let working = if mosaic_rects.is_empty() {
        None
    } else {
        let tight_bytes = row_bytes
            .checked_mul(frame.height as usize)
            .ok_or_else(|| EffectError::InvalidFrame("源帧紧致缓冲长度溢出。".to_string()))?;
        if tight_bytes > MAX_FRAME_BYTES {
            return Err(EffectError::InvalidFrame(format!(
                "源帧紧致缓冲 {tight_bytes} 字节超过上限 {MAX_FRAME_BYTES}。"
            )));
        }
        let mut buffer = alloc_zeroed_bounded(tight_bytes)?;
        copy_tight(frame, row_bytes, src_stride, &mut buffer);
        apply_mosaic(frame, &mut buffer, mosaic_rects)?;
        Some(buffer)
    };

    let dest_rect = fit_canvas(source_rect.width, source_rect.height, canvas);
    let mut output = alloc_zeroed_bounded(out_bytes)?;
    let (pixels, stride) = match working.as_deref() {
        Some(buffer) => (buffer, row_bytes),
        None => (frame.bgra.as_slice(), src_stride),
    };
    render_scaled(
        pixels,
        stride,
        source_rect,
        dest_rect,
        canvas,
        mosaic_rects,
        &mut output,
    )?;

    let out_stride = canvas
        .width
        .checked_mul(4)
        .ok_or_else(|| EffectError::InvalidCanvas("输出步长溢出。".to_string()))?;
    let layout = FrameLayout {
        source_width: frame.width,
        source_height: frame.height,
        canvas,
        crop,
        source_rect,
        dest_rect,
    };
    Ok(RenderedFrame {
        frame: BgraFrame {
            width: canvas.width,
            height: canvas.height,
            stride: out_stride,
            pts_us: frame.pts_us,
            duration_us: frame.duration_us,
            bgra: output,
        },
        layout,
    })
}

/// 导出路径：与预览/截帧共用同一像素管线，并强制画布宽高为偶数。
pub fn render_export(
    frame: &BgraFrame,
    segment: &Segment,
    canvas: Canvas,
) -> Result<RenderedFrame, EffectError> {
    validate_even_canvas(canvas.width, canvas.height)?;
    render_frame(frame, segment, canvas)
}

// ── 校验与几何 ──────────────────────────────────────────────────────────────

fn validate_even_canvas(width: u32, height: u32) -> Result<(), EffectError> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(EffectError::InvalidCanvas(format!(
            "导出画布宽高必须为正偶数：{width}x{height}。"
        )));
    }
    Ok(())
}

fn validate_canvas_size(width: u32, height: u32) -> Result<usize, EffectError> {
    if width == 0 || height == 0 || width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION {
        return Err(EffectError::InvalidCanvas(format!(
            "画布尺寸 {width}x{height} 非法或超过上限 {MAX_FRAME_DIMENSION}。"
        )));
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| EffectError::InvalidCanvas("画布字节数溢出。".to_string()))?;
    if bytes > MAX_FRAME_BYTES {
        return Err(EffectError::InvalidCanvas(format!(
            "画布字节数 {bytes} 超过上限 {MAX_FRAME_BYTES}。"
        )));
    }
    Ok(bytes)
}

fn validate_frame(frame: &BgraFrame) -> Result<(usize, usize, usize), EffectError> {
    let width = frame.width;
    let height = frame.height;
    if width == 0 || height == 0 || width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION {
        return Err(EffectError::InvalidFrame(format!(
            "源帧尺寸 {width}x{height} 非法或超过上限 {MAX_FRAME_DIMENSION}。"
        )));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| EffectError::InvalidFrame("源帧行字节数溢出。".to_string()))?;
    let stride = frame.stride as usize;
    if stride < row_bytes {
        return Err(EffectError::InvalidFrame(format!(
            "源帧步长 {} 小于最小行字节数 {row_bytes}。",
            frame.stride
        )));
    }
    // 末行只需要 row_bytes，行尾填充字节可以不存在；最短有效长度为 (height-1)*stride+row_bytes。
    let required = u64::from(height - 1)
        .checked_mul(u64::from(frame.stride))
        .and_then(|bytes| bytes.checked_add(row_bytes as u64))
        .ok_or_else(|| EffectError::InvalidFrame("源帧最短有效缓冲长度溢出。".to_string()))?;
    if required > MAX_FRAME_BYTES as u64 {
        return Err(EffectError::InvalidFrame(format!(
            "源帧最短有效缓冲 {required} 字节超过上限 {MAX_FRAME_BYTES}。"
        )));
    }
    if frame.bgra.len() > MAX_FRAME_BYTES {
        return Err(EffectError::InvalidFrame(format!(
            "源帧缓冲长度 {} 超过上限 {MAX_FRAME_BYTES}。",
            frame.bgra.len()
        )));
    }
    let required = required as usize;
    if frame.bgra.len() < required {
        return Err(EffectError::InvalidFrame(format!(
            "源帧缓冲长度 {} 小于最短有效长度 {required}。",
            frame.bgra.len()
        )));
    }
    Ok((row_bytes, stride, required))
}

/// 裁剪归一化矩形 → 源像素矩形；四边按最近整数取整，映射后不足 1 像素返回 None。
fn map_crop_rect(rect: NormRect, width: u32, height: u32) -> Option<PixelRect> {
    let w = f64::from(width);
    let h = f64::from(height);
    let x0 = (rect.x * w).round().clamp(0.0, w) as u32;
    let x1 = ((rect.x + rect.w) * w).round().clamp(0.0, w) as u32;
    let y0 = (rect.y * h).round().clamp(0.0, h) as u32;
    let y1 = ((rect.y + rect.h) * h).round().clamp(0.0, h) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(PixelRect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// 马赛克遮挡边界 → 源像素矩形；左/上 floor、右/下 ceil 向外覆盖，不漏掉被压住的边界像素。
fn map_mosaic_rect(rect: NormRect, width: u32, height: u32) -> Option<PixelRect> {
    let w = f64::from(width);
    let h = f64::from(height);
    let x0 = (rect.x * w).floor().clamp(0.0, w) as u32;
    let x1 = ((rect.x + rect.w) * w).ceil().clamp(0.0, w) as u32;
    let y0 = (rect.y * h).floor().clamp(0.0, h) as u32;
    let y1 = ((rect.y + rect.h) * h).ceil().clamp(0.0, h) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(PixelRect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// 等比缩放并居中补边到固定画布；宽高比由整数乘法比较，避免浮点误差。
fn fit_canvas(src_w: u32, src_h: u32, canvas: Canvas) -> PixelRect {
    let width_limited =
        u64::from(canvas.width) * u64::from(src_h) <= u64::from(canvas.height) * u64::from(src_w);
    let (width, height) = if width_limited {
        let dest_h = ((u64::from(canvas.width) * u64::from(src_h) + u64::from(src_w) / 2)
            / u64::from(src_w))
        .clamp(1, u64::from(canvas.height)) as u32;
        (canvas.width, dest_h)
    } else {
        let dest_w = ((u64::from(canvas.height) * u64::from(src_w) + u64::from(src_h) / 2)
            / u64::from(src_h))
        .clamp(1, u64::from(canvas.width)) as u32;
        (dest_w, canvas.height)
    };
    PixelRect {
        x: (canvas.width - width) / 2,
        y: (canvas.height - height) / 2,
        width,
        height,
    }
}

// ── 马赛克与像素缩放 ────────────────────────────────────────────────────────

fn alloc_zeroed_bounded(bytes: usize) -> Result<Vec<u8>, EffectError> {
    if bytes > MAX_FRAME_BYTES {
        return Err(EffectError::AllocationFailed(bytes));
    }
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(bytes)
        .map_err(|_| EffectError::AllocationFailed(bytes))?;
    buffer.resize(bytes, 0);
    Ok(buffer)
}

fn copy_tight(frame: &BgraFrame, row_bytes: usize, stride: usize, dst: &mut [u8]) {
    for y in 0..frame.height as usize {
        let src_start = y * stride;
        let dst_start = y * row_bytes;
        dst[dst_start..dst_start + row_bytes]
            .copy_from_slice(&frame.bgra[src_start..src_start + row_bytes]);
    }
}

/// 在源校正平面按全局 14px 网格做块平均马赛克；交叠处始终从原始帧取值，保证顺序无关。
fn apply_mosaic(
    frame: &BgraFrame,
    working: &mut [u8],
    rects: &[PixelRect],
) -> Result<(), EffectError> {
    let width = frame.width;
    let height = frame.height;
    let stride = frame.stride as usize;
    let row_bytes = width as usize * 4;
    let cell = MOSAIC_CELL.max(1);
    for rect in rects {
        let right = rect
            .x
            .checked_add(rect.width)
            .filter(|right| *right <= width)
            .ok_or_else(|| EffectError::MosaicFailed("马赛克区域横向越界。".to_string()))?;
        let bottom = rect
            .y
            .checked_add(rect.height)
            .filter(|bottom| *bottom <= height)
            .ok_or_else(|| EffectError::MosaicFailed("马赛克区域纵向越界。".to_string()))?;
        let block_x0 = rect.x / cell;
        let block_x1 = (right - 1) / cell;
        let block_y0 = rect.y / cell;
        let block_y1 = (bottom - 1) / cell;
        for by in block_y0..=block_y1 {
            let y0 = by.saturating_mul(cell);
            let y1 = (by.saturating_add(1)).saturating_mul(cell).min(height);
            for bx in block_x0..=block_x1 {
                let x0 = bx.saturating_mul(cell);
                let x1 = (bx.saturating_add(1)).saturating_mul(cell).min(width);
                // 块平均始终读取未修改的输入帧，交叠马赛克重复计算也得到同一结果。
                let mut sum_b = 0u32;
                let mut sum_g = 0u32;
                let mut sum_r = 0u32;
                let mut count = 0u32;
                for sy in y0..y1 {
                    let base = sy as usize * stride;
                    for sx in x0..x1 {
                        let off = base + sx as usize * 4;
                        sum_b += u32::from(frame.bgra[off]);
                        sum_g += u32::from(frame.bgra[off + 1]);
                        sum_r += u32::from(frame.bgra[off + 2]);
                        count += 1;
                    }
                }
                if count == 0 {
                    return Err(EffectError::MosaicFailed("马赛克块为空。".to_string()));
                }
                let (avg_b, avg_g, avg_r) = if count == 1 {
                    // 1×1 退化块的平均值就是原像素；必须改用固定不透明色，不能输出原值。
                    (
                        MOSAIC_FALLBACK_BGRA[0],
                        MOSAIC_FALLBACK_BGRA[1],
                        MOSAIC_FALLBACK_BGRA[2],
                    )
                } else {
                    let half = count / 2;
                    (
                        ((sum_b + half) / count) as u8,
                        ((sum_g + half) / count) as u8,
                        ((sum_r + half) / count) as u8,
                    )
                };
                let write_x0 = x0.max(rect.x);
                let write_x1 = x1.min(right);
                let write_y0 = y0.max(rect.y);
                let write_y1 = y1.min(bottom);
                for wy in write_y0..write_y1 {
                    let base = wy as usize * row_bytes;
                    for wx in write_x0..write_x1 {
                        let off = base + wx as usize * 4;
                        working[off] = avg_b;
                        working[off + 1] = avg_g;
                        working[off + 2] = avg_r;
                        working[off + 3] = 255;
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct AxisTap {
    i0: u32,
    i1: u32,
    weight: u32,
    nearest: u32,
    footprint_start: u32,
    footprint_end: u32,
}

/// 与 `reader.rs` 相同的中心对齐双线性采样轴，权重定点化到 1/256；分配失败返回错误。
fn build_axis(dst_len: u32, src_len: u32) -> Result<Vec<AxisTap>, EffectError> {
    if dst_len == 0 || src_len == 0 {
        return Err(EffectError::InvalidCanvas(
            "缩放采样轴长度不能为 0。".to_string(),
        ));
    }
    let bytes = (dst_len as usize)
        .checked_mul(std::mem::size_of::<AxisTap>())
        .ok_or_else(|| EffectError::AllocationFailed(usize::MAX))?;
    if dst_len > MAX_FRAME_DIMENSION || bytes > MAX_FRAME_BYTES {
        return Err(EffectError::AllocationFailed(bytes));
    }
    let mut taps = Vec::new();
    taps.try_reserve_exact(dst_len as usize)
        .map_err(|_| EffectError::AllocationFailed(bytes))?;
    let src_last = src_len.saturating_sub(1);
    for dst in 0..dst_len {
        // 分别计算中心归属和足迹，避免定点插值权重的取整移动遮挡边界。
        // 源/目标轴长均受帧尺寸上限限制，以下乘积不会超过 u32。
        let nearest = ((2 * dst + 1) * src_len) / (2 * dst_len);
        let footprint_start = dst * src_len / dst_len;
        let footprint_end = ((dst + 1) * src_len).div_ceil(dst_len);
        if dst_len == src_len {
            taps.push(AxisTap {
                i0: dst,
                i1: dst,
                weight: 0,
                nearest,
                footprint_start,
                footprint_end,
            });
            continue;
        }
        let pos = (f64::from(dst) + 0.5) * f64::from(src_len) / f64::from(dst_len) - 0.5;
        let pos = pos.clamp(0.0, f64::from(src_last));
        let base = pos.floor() as u32;
        let next = (base + 1).min(src_last);
        let weight = ((pos - f64::from(base)) * 256.0).round().clamp(0.0, 256.0) as u32;
        taps.push(AxisTap {
            i0: base,
            i1: next,
            weight,
            nearest,
            footprint_start,
            footprint_end,
        });
    }
    Ok(taps)
}

fn fill_black(span: &mut [u8]) {
    for px in span.chunks_exact_mut(4) {
        px[0] = 0;
        px[1] = 0;
        px[2] = 0;
        px[3] = 255;
    }
}

fn pixel_is_masked(x: u32, y: u32, rects: &[PixelRect]) -> bool {
    rects.iter().any(|rect| {
        x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
    })
}

fn render_scaled(
    pixels: &[u8],
    stride: usize,
    crop: PixelRect,
    dest: PixelRect,
    canvas: Canvas,
    mosaic_rects: &[PixelRect],
    out: &mut [u8],
) -> Result<(), EffectError> {
    let canvas_width = canvas.width as usize;
    let canvas_height = canvas.height as usize;
    let canvas_stride = canvas_width * 4;
    let dest_right = dest
        .x
        .checked_add(dest.width)
        .filter(|right| *right <= canvas.width)
        .ok_or_else(|| EffectError::InvalidCanvas("缩放目标横向越界。".to_string()))?;
    let dest_bottom = dest
        .y
        .checked_add(dest.height)
        .filter(|bottom| *bottom <= canvas.height)
        .ok_or_else(|| EffectError::InvalidCanvas("缩放目标纵向越界。".to_string()))?;

    for y in 0..dest.y as usize {
        fill_black(&mut out[y * canvas_stride..(y + 1) * canvas_stride]);
    }
    for y in dest_bottom as usize..canvas_height {
        fill_black(&mut out[y * canvas_stride..(y + 1) * canvas_stride]);
    }
    for y in dest.y as usize..dest_bottom as usize {
        let row = &mut out[y * canvas_stride..(y + 1) * canvas_stride];
        fill_black(&mut row[..dest.x as usize * 4]);
        fill_black(&mut row[dest_right as usize * 4..]);
    }

    if dest.width == crop.width && dest.height == crop.height {
        let row_len = crop.width as usize * 4;
        for dy in 0..dest.height as usize {
            let src_start = (crop.y as usize + dy) * stride + crop.x as usize * 4;
            let dst_start = (dest.y as usize + dy) * canvas_stride + dest.x as usize * 4;
            out[dst_start..dst_start + row_len]
                .copy_from_slice(&pixels[src_start..src_start + row_len]);
        }
        return Ok(());
    }

    let x_taps = build_axis(dest.width, crop.width)?;
    let y_taps = build_axis(dest.height, crop.height)?;
    let shrinking = dest.width < crop.width || dest.height < crop.height;
    for dy in 0..dest.height as usize {
        let ytap = y_taps[dy];
        let row0 = (crop.y as usize + ytap.i0 as usize) * stride;
        let row1 = (crop.y as usize + ytap.i1 as usize) * stride;
        let dst_row = (dest.y as usize + dy) * canvas_stride + dest.x as usize * 4;
        let wy0 = 256 - ytap.weight;
        let wy1 = ytap.weight;
        for dx in 0..dest.width as usize {
            let xtap = x_taps[dx];
            let gx0 = crop.x + xtap.i0;
            let gx1 = crop.x + xtap.i1;
            let gy0 = crop.y + ytap.i0;
            let gy1 = crop.y + ytap.i1;
            let x0 = gx0 as usize * 4;
            let x1 = gx1 as usize * 4;
            let wx0 = 256 - xtap.weight;
            let wx1 = xtap.weight;
            let dst = dst_row + dx * 4;
            if mosaic_rects.is_empty() {
                let p00 = &pixels[row0 + x0..row0 + x0 + 4];
                let p10 = &pixels[row0 + x1..row0 + x1 + 4];
                let p01 = &pixels[row1 + x0..row1 + x0 + 4];
                let p11 = &pixels[row1 + x1..row1 + x1 + 4];
                let w00 = wx0 * wy0;
                let w10 = wx1 * wy0;
                let w01 = wx0 * wy1;
                let w11 = wx1 * wy1;
                for channel in 0..3 {
                    let value = (u32::from(p00[channel]) * w00
                        + u32::from(p10[channel]) * w10
                        + u32::from(p01[channel]) * w01
                        + u32::from(p11[channel]) * w11
                        + 32_768)
                        >> 16;
                    out[dst + channel] = value as u8;
                }
                out[dst + 3] = 255;
                continue;
            }

            // 缩小时覆盖与遮挡矩形有正面积交集的像素，半开区间仅接触边界时不相交。
            // 放大按未量化的中心归属判断，插值仅使用同归属的采样点。
            let masked = if shrinking {
                let left = crop.x + xtap.footprint_start;
                let right = crop.x + xtap.footprint_end;
                let top = crop.y + ytap.footprint_start;
                let bottom = crop.y + ytap.footprint_end;
                mosaic_rects.iter().any(|rect| {
                    left < rect.x + rect.width
                        && rect.x < right
                        && top < rect.y + rect.height
                        && rect.y < bottom
                })
            } else {
                pixel_is_masked(crop.x + xtap.nearest, crop.y + ytap.nearest, mosaic_rects)
            };
            let taps = [
                (gx0, gy0, row0 + x0, wx0 * wy0),
                (gx1, gy0, row0 + x1, wx1 * wy0),
                (gx0, gy1, row1 + x0, wx0 * wy1),
                (gx1, gy1, row1 + x1, wx1 * wy1),
            ];
            let mut sum_weight = 0u32;
            let mut sum_b = 0u32;
            let mut sum_g = 0u32;
            let mut sum_r = 0u32;
            for (tap_x, tap_y, offset, weight) in taps {
                if weight == 0 || pixel_is_masked(tap_x, tap_y, mosaic_rects) != masked {
                    continue;
                }
                sum_weight += weight;
                sum_b += u32::from(pixels[offset]) * weight;
                sum_g += u32::from(pixels[offset + 1]) * weight;
                sum_r += u32::from(pixels[offset + 2]) * weight;
            }
            if sum_weight == 0 {
                if masked {
                    out[dst..dst + 4].copy_from_slice(&MOSAIC_FALLBACK_BGRA);
                    continue;
                }
                return Err(EffectError::MosaicFailed(
                    "缩放遮挡采样未命中同位像素。".to_string(),
                ));
            }
            let half = sum_weight / 2;
            out[dst] = ((sum_b + half) / sum_weight) as u8;
            out[dst + 1] = ((sum_g + half) / sum_weight) as u8;
            out[dst + 2] = ((sum_r + half) / sum_weight) as u8;
            out[dst + 3] = 255;
        }
    }
    Ok(())
}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::super::reader::BgraFrame;
    use super::super::timeline::{FrameRate, NormRect, Rational, Segment, SegmentId, Source};
    use super::*;

    fn segment(crop: Option<NormRect>, mosaic: Vec<NormRect>) -> Segment {
        let source = Source::cfr(
            "效果源.mp4",
            Rational::new(10, 1).unwrap(),
            FrameRate::Fps30,
        )
        .unwrap();
        Segment {
            id: SegmentId(1),
            source,
            src_in: Rational::zero(),
            src_out: Rational::new(10, 1).unwrap(),
            speed: Rational::from_u64(1),
            muted: false,
            crop,
            mosaic,
        }
    }

    fn make_frame(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> BgraFrame {
        let mut bgra = Vec::with_capacity((width * height) as usize * 4);
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&pixel(x, y));
            }
        }
        BgraFrame {
            width,
            height,
            stride: width * 4,
            pts_us: 123_456,
            duration_us: 33_333,
            bgra,
        }
    }

    fn pixel(frame: &BgraFrame, x: u32, y: u32) -> [u8; 4] {
        let off = y as usize * frame.stride as usize + x as usize * 4;
        [
            frame.bgra[off],
            frame.bgra[off + 1],
            frame.bgra[off + 2],
            frame.bgra[off + 3],
        ]
    }

    fn norm(x: f64, y: f64, w: f64, h: f64) -> NormRect {
        NormRect::new(x, y, w, h).unwrap()
    }

    #[test]
    fn four_rotation_directions_are_already_corrected_and_not_rotated_again() {
        // 对应 reader.rs：4x3 存储帧旋转 0/180 显示 4x3，旋转 90/270 显示 3x4。
        // 这里按读取器输出尺寸直接构造校正后显示平面，effects 只做裁剪/缩放，不得再旋转。
        let cases = [(0u16, 4u32, 3u32), (90, 3, 4), (180, 4, 3), (270, 3, 4)];
        for (rotation, width, height) in cases {
            let frame = make_frame(width, height, |x, y| {
                let marker = match (x == 0, y == 0) {
                    (true, true) => [10, 20, 30, 255],
                    _ if x == width - 1 && y == 0 => [40, 50, 60, 255],
                    _ if x == width - 1 && y == height - 1 => [70, 80, 90, 255],
                    _ if x == 0 && y == height - 1 => [100, 110, 120, 255],
                    _ => [200, 150, 100, 255],
                };
                marker
            });
            let seg = segment(None, Vec::new());
            let identity = render_frame(&frame, &seg, Canvas::new(width, height).unwrap()).unwrap();
            assert_eq!(identity.frame.width, width, "rotation {rotation}");
            assert_eq!(identity.frame.height, height, "rotation {rotation}");
            assert_eq!(identity.frame.bgra, frame.bgra, "rotation {rotation}");
            assert_eq!(
                identity.layout.source_rect,
                PixelRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }
            );

            // 放到 12x12 方画布：若被错误二次旋转，宽高比会从 3:4 变成 4:3。
            let fitted = render_frame(&frame, &seg, Canvas::new(12, 12).unwrap()).unwrap();
            let expected_dest = if width == 4 {
                PixelRect {
                    x: 0,
                    y: 1,
                    width: 12,
                    height: 9,
                }
            } else {
                PixelRect {
                    x: 1,
                    y: 0,
                    width: 9,
                    height: 12,
                }
            };
            assert_eq!(
                fitted.layout.dest_rect, expected_dest,
                "rotation {rotation}"
            );
            // 标记仍位于显示平面的左上/右上/右下/左下，未发生额外旋转或翻转。
            let left = fitted.layout.dest_rect.x;
            let top = fitted.layout.dest_rect.y;
            let right = left + fitted.layout.dest_rect.width - 1;
            let bottom = top + fitted.layout.dest_rect.height - 1;
            assert_eq!(pixel(&fitted.frame, left, top), [10, 20, 30, 255]);
            assert_eq!(pixel(&fitted.frame, right, top), [40, 50, 60, 255]);
            assert_eq!(pixel(&fitted.frame, right, bottom), [70, 80, 90, 255]);
            assert_eq!(pixel(&fitted.frame, left, bottom), [100, 110, 120, 255]);

            // 归一化裁剪定义在校正后显示平面：左上 1/2 只取显示画面左半边。
            let cropped = render_frame(
                &frame,
                &segment(Some(norm(0.0, 0.0, 0.5, 1.0)), Vec::new()),
                Canvas::new(width, height).unwrap(),
            )
            .unwrap();
            assert_eq!(
                cropped.layout.source_rect,
                PixelRect {
                    x: 0,
                    y: 0,
                    width: (f64::from(width) * 0.5).round() as u32,
                    height,
                },
                "rotation {rotation}"
            );
            let (left, top) = (cropped.layout.dest_rect.x, cropped.layout.dest_rect.y);
            assert_eq!(
                pixel(&cropped.frame, left, top),
                [10, 20, 30, 255],
                "rotation {rotation}"
            );
        }
    }

    #[test]
    fn non_square_pixel_display_plane_is_not_scaled_again() {
        // reader.rs：720x576 PAR 16:15 的显示平面为 768x576；旋转 90° 后为 576x768。
        let anamorphic = make_frame(768, 576, |x, y| {
            [((x * 255) / 767) as u8, ((y * 255) / 575) as u8, 77, 255]
        });
        let seg = segment(None, Vec::new());
        let identity = render_frame(&anamorphic, &seg, Canvas::new(768, 576).unwrap()).unwrap();
        assert_eq!(identity.frame.bgra, anamorphic.bgra);
        let fitted = render_frame(&anamorphic, &seg, Canvas::new(1280, 720).unwrap()).unwrap();
        // 4:3 显示平面在 16:9 画布上应为 960x720 居中（160 左右黑边），不得再次拉伸像素比。
        assert_eq!(
            fitted.layout.dest_rect,
            PixelRect {
                x: 160,
                y: 0,
                width: 960,
                height: 720,
            }
        );
        assert_eq!(pixel(&fitted.frame, 0, 360), [0, 0, 0, 255]);
        assert_eq!(pixel(&fitted.frame, 1279, 360), [0, 0, 0, 255]);

        let rotated = make_frame(576, 768, |x, y| {
            [((x * 255) / 575) as u8, ((y * 255) / 767) as u8, 99, 255]
        });
        let rotated_fit = render_frame(&rotated, &seg, Canvas::new(1280, 720).unwrap()).unwrap();
        // 旋转后的 3:4 显示平面按高度适配：540x720 居中（左右各 370 黑边）。
        assert_eq!(
            rotated_fit.layout.dest_rect,
            PixelRect {
                x: 370,
                y: 0,
                width: 540,
                height: 720,
            }
        );
        let shifted = render_frame(
            &rotated,
            &segment(Some(norm(0.25, 0.25, 0.5, 0.5)), Vec::new()),
            Canvas::new(576, 768).unwrap(),
        )
        .unwrap();
        assert_eq!(
            shifted.layout.source_rect,
            PixelRect {
                x: 144,
                y: 192,
                width: 288,
                height: 384,
            }
        );
    }

    #[test]
    fn crop_edges_map_to_exact_pixels_and_do_not_bleed() {
        let frame = make_frame(8, 8, |x, y| {
            [x as u8 * 10, y as u8 * 10, (x + y) as u8, 255]
        });
        let cropped = render_frame(
            &frame,
            &segment(Some(norm(0.25, 0.375, 0.5, 0.25)), Vec::new()),
            Canvas::new(4, 2).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cropped.layout.source_rect,
            PixelRect {
                x: 2,
                y: 3,
                width: 4,
                height: 2,
            }
        );
        assert_eq!(cropped.frame.bgra.len(), 4 * 2 * 4);
        for dy in 0..2u32 {
            for dx in 0..4u32 {
                assert_eq!(pixel(&cropped.frame, dx, dy), pixel(&frame, dx + 2, dy + 3));
            }
        }

        // 贴住右/下边缘的裁剪不越界，包含最后一列/行像素。
        let edge = render_frame(
            &frame,
            &segment(Some(norm(0.5, 0.5, 0.5, 0.5)), Vec::new()),
            Canvas::new(4, 4).unwrap(),
        )
        .unwrap();
        assert_eq!(
            edge.layout.source_rect,
            PixelRect {
                x: 4,
                y: 4,
                width: 4,
                height: 4,
            }
        );
        assert_eq!(pixel(&edge.frame, 3, 3), pixel(&frame, 7, 7));

        // 裁剪区外是纯白，裁剪区内是纯色；放大后边缘不得从裁剪区外采样渗色。
        let bordered = make_frame(9, 9, |x, y| {
            if (1..8).contains(&x) && (1..8).contains(&y) {
                [10, 20, 30, 255]
            } else {
                [255, 255, 255, 255]
            }
        });
        let scaled = render_frame(
            &bordered,
            &segment(
                Some(norm(1.0 / 9.0, 1.0 / 9.0, 7.0 / 9.0, 7.0 / 9.0)),
                Vec::new(),
            ),
            Canvas::new(14, 14).unwrap(),
        )
        .unwrap();
        assert_eq!(
            scaled.layout.source_rect,
            PixelRect {
                x: 1,
                y: 1,
                width: 7,
                height: 7,
            }
        );
        for y in 0..14 {
            for x in 0..14 {
                assert_eq!(
                    pixel(&scaled.frame, x, y),
                    [10, 20, 30, 255],
                    "裁剪边缘渗色 at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn overlapping_mosaics_and_crop_edge_are_fully_occluded() {
        let frame = make_frame(64, 64, |x, y| {
            if (x + y) % 2 == 0 {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 255]
            }
        });
        let m1 = norm(0.125, 0.125, 0.25, 0.25);
        let m2 = norm(0.25, 0.25, 0.25, 0.25);
        let m3 = norm(0.5, 0.5, 0.5, 0.5); // 右下角跨出裁剪区
        let crop = norm(0.25, 0.25, 0.5, 0.5);
        let rendered = render_frame(
            &frame,
            &segment(Some(crop), vec![m1, m2, m3]),
            Canvas::new(32, 32).unwrap(),
        )
        .unwrap();
        assert_eq!(
            rendered.layout.source_rect,
            PixelRect {
                x: 16,
                y: 16,
                width: 32,
                height: 32,
            }
        );
        let in_covered = |src_x: u32, src_y: u32| {
            let in_rect = |r: NormRect| {
                let x0 = (r.x * 64.0).round() as u32;
                let x1 = ((r.x + r.w) * 64.0).round() as u32;
                let y0 = (r.y * 64.0).round() as u32;
                let y1 = ((r.y + r.h) * 64.0).round() as u32;
                src_x >= x0 && src_x < x1 && src_y >= y0 && src_y < y1
            };
            in_rect(m1) || in_rect(m2) || in_rect(m3)
        };
        for y in 0..32u32 {
            for x in 0..32u32 {
                let src_x = x + 16;
                let src_y = y + 16;
                let got = pixel(&rendered.frame, x, y);
                if in_covered(src_x, src_y) {
                    // 14x14 黑白棋盘块平均后为均匀中灰；任何 0/255 都意味着遮挡泄漏。
                    assert_eq!(got, [128, 128, 128, 255], "遮挡泄漏 at ({x},{y})");
                } else {
                    assert_eq!(got, pixel(&frame, src_x, src_y), "遮挡区外被改动");
                }
            }
        }

        // 交叠马赛克与添加顺序无关。
        let reversed = render_frame(
            &frame,
            &segment(Some(crop), vec![m3, m2, m1]),
            Canvas::new(32, 32).unwrap(),
        )
        .unwrap();
        assert_eq!(reversed.frame.bgra, rendered.frame.bgra);

        // 缩放路径同样保持交叠顺序无关。
        let scaled = render_frame(
            &frame,
            &segment(Some(crop), vec![m1, m2, m3]),
            Canvas::new(64, 64).unwrap(),
        )
        .unwrap();
        let scaled_reversed = render_frame(
            &frame,
            &segment(Some(crop), vec![m3, m2, m1]),
            Canvas::new(64, 64).unwrap(),
        )
        .unwrap();
        assert_eq!(scaled.frame.bgra, scaled_reversed.frame.bgra);
    }

    #[test]
    fn mosaic_failure_errors_and_never_returns_unoccluded_frame() {
        let frame = make_frame(16, 16, |x, y| [x as u8, y as u8, 180, 255]);
        let none = segment(None, Vec::new());
        // 超过 3 处
        let too_many = segment(
            None,
            vec![
                norm(0.1, 0.1, 0.2, 0.2),
                norm(0.2, 0.2, 0.2, 0.2),
                norm(0.3, 0.3, 0.2, 0.2),
                norm(0.4, 0.4, 0.2, 0.2),
            ],
        );
        assert_eq!(
            render_frame(&frame, &too_many, Canvas::new(16, 16).unwrap()).unwrap_err(),
            EffectError::MosaicLimitReached
        );
        // 非法归一化矩形（越界/NaN）直接拒绝，不静默跳过
        let mut invalid = none.clone();
        invalid.mosaic = vec![NormRect {
            x: 0.9,
            y: 0.0,
            w: 0.2,
            h: 0.5,
        }];
        assert_eq!(
            render_frame(&frame, &invalid, Canvas::new(16, 16).unwrap()).unwrap_err(),
            EffectError::InvalidMosaic
        );
        invalid.mosaic = vec![NormRect {
            x: f64::NAN,
            y: 0.0,
            w: 0.5,
            h: 0.5,
        }];
        assert_eq!(
            render_frame(&frame, &invalid, Canvas::new(16, 16).unwrap()).unwrap_err(),
            EffectError::InvalidMosaic
        );
        // 归一化宽度在 f64 中坍缩到 0 像素的马赛克映射为空：必须报错，禁止返回未遮挡源画面
        let tiny = segment(None, vec![norm(0.5, 0.5, 1e-20, 1e-20)]);
        let error = render_frame(&frame, &tiny, Canvas::new(16, 16).unwrap()).unwrap_err();
        assert!(matches!(error, EffectError::MosaicFailed(_)));
    }

    #[test]
    fn occlusion_boundary_uses_floor_ceil_outward_coverage() {
        // [5.6, 6.6) 左边界向外 floor 到 x5、右边界 ceil 到 x7，覆盖 x5 与 x6。
        let rect = norm(0.56, 0.0, 0.10, 1.0);
        assert_eq!(
            map_mosaic_rect(rect, 10, 10),
            Some(PixelRect {
                x: 5,
                y: 0,
                width: 2,
                height: 10,
            })
        );
        assert_eq!(
            map_crop_rect(rect, 10, 10),
            Some(PixelRect {
                x: 6,
                y: 0,
                width: 1,
                height: 10,
            })
        );

        // 逐像素回归：只有 x=5 是亮色时，遮挡框 [5.6,6.6) 生效后 x5/x6 都应为块平均色。
        let frame = make_frame(10, 1, |x, _| {
            if x == 5 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        });
        let rendered = render_frame(
            &frame,
            &segment(None, vec![rect]),
            Canvas::new(10, 1).unwrap(),
        )
        .unwrap();
        assert_eq!(pixel(&rendered.frame, 4, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&rendered.frame, 5, 0), [26, 26, 26, 255]);
        assert_eq!(pixel(&rendered.frame, 6, 0), [26, 26, 26, 255]);
        assert_eq!(pixel(&rendered.frame, 7, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn degenerate_single_pixel_mosaic_block_uses_fixed_opaque_color() {
        // 15×15 按 14px 网格切块，右下块 (14,14) 只有 1 个像素，禁止输出原值。
        let frame = make_frame(15, 15, |x, y| {
            if x == 14 && y == 14 {
                [200, 10, 20, 255]
            } else {
                [10, 20, 30, 255]
            }
        });
        let rendered = render_frame(
            &frame,
            &segment(None, vec![norm(0.94, 0.94, 0.06, 0.06)]),
            Canvas::new(15, 15).unwrap(),
        )
        .unwrap();
        let got = pixel(&rendered.frame, 14, 14);
        assert_eq!(got, MOSAIC_FALLBACK_BGRA);
        assert_eq!(got, [0, 0, 0, 255]);
        assert_eq!(got[3], 255);
        assert_ne!(got, pixel(&frame, 14, 14));
        assert_eq!(pixel(&rendered.frame, 13, 13), [10, 20, 30, 255]);
        assert_eq!(pixel(&rendered.frame, 14, 13), [10, 20, 30, 255]);
    }

    #[test]
    fn scaling_is_occlusion_aware_at_mosaic_boundary() {
        // 28x1 放大到 56x2；遮挡框只覆盖 x27。生硬双线性会在目标 x54 混入 25% x26 框外像素。
        let frame = make_frame(28, 1, |x, _| {
            if x == 27 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        });
        let seg = segment(None, vec![norm(0.98, 0.0, 0.02, 1.0)]);
        let rendered = render_frame(&frame, &seg, Canvas::new(56, 2).unwrap()).unwrap();
        assert_eq!(
            rendered.layout.dest_rect,
            PixelRect {
                x: 0,
                y: 0,
                width: 56,
                height: 2,
            }
        );
        // x27 所在 14px 块平均为 (255 + 7) / 14 = 18。
        for y in 0..2u32 {
            assert_eq!(pixel(&rendered.frame, 53, y), [0, 0, 0, 255]);
            assert_eq!(pixel(&rendered.frame, 54, y), [18, 18, 18, 255]);
            assert_eq!(pixel(&rendered.frame, 55, y), [18, 18, 18, 255]);
        }
    }

    #[test]
    fn upscaling_uses_the_unquantized_center_at_mosaic_boundary() {
        let frame = make_frame(2, 1, |x, _| {
            let value = if x == 0 { 0 } else { 254 };
            [value, value, value, 255]
        });
        let seg = segment(None, vec![norm(0.0, 0.0, 0.5, 1.0)]);
        for (canvas, x) in [(PREVIEW_CANVAS, 639), (EXPORT_CANVAS, 959)] {
            let rendered = render_frame(&frame, &seg, canvas).unwrap();
            let y = rendered.layout.dest_rect.y;
            assert_eq!(pixel(&rendered.frame, x, y), [127, 127, 127, 255]);
            assert_eq!(pixel(&rendered.frame, x + 1, y), [254, 254, 254, 255]);
        }
    }

    #[test]
    fn downscaling_covers_the_footprint_of_a_narrow_mosaic_after_crop() {
        let frame = make_frame(8, 6, |x, _| {
            let value = if x == 2 { 0 } else { 252 };
            [value, value, value, 255]
        });
        let seg = segment(
            Some(norm(1.0 / 8.0, 0.0, 6.0 / 8.0, 1.0)),
            vec![norm(2.0 / 8.0, 0.0, 1.0 / 8.0, 1.0)],
        );
        let rendered = render_export(&frame, &seg, Canvas::export(4, 4).unwrap()).unwrap();
        // 裁后 6→4，遮挡列 [1,2) 跨过目标像素的分界 1.5。
        for y in 0..4 {
            for x in 0..4 {
                let value = if x < 2 { 221 } else { 252 };
                assert_eq!(pixel(&rendered.frame, x, y), [value, value, value, 255]);
            }
        }
    }

    #[test]
    fn downscaling_fills_masked_footprints_without_taps_and_excludes_edge_contact() {
        let frame = make_frame(8, 8, |_, _| [252, 180, 96, 255]);
        let seg = segment(None, vec![norm(3.0 / 8.0, 3.0 / 8.0, 1.0 / 8.0, 1.0 / 8.0)]);
        let rendered = render_export(&frame, &seg, Canvas::export(2, 2).unwrap()).unwrap();
        // 左上足迹 [0,4)×[0,4) 覆盖遮挡像素，但四个采样点均在 (1..=2, 1..=2)。
        assert_eq!(pixel(&rendered.frame, 0, 0), MOSAIC_FALLBACK_BGRA);
        for (x, y) in [(1, 0), (0, 1), (1, 1)] {
            assert_eq!(pixel(&rendered.frame, x, y), [252, 180, 96, 255]);
        }
    }

    #[test]
    fn interaction_mapping_uses_rounded_source_rect() {
        // 100px 宽源，裁剪左边界 4.49px 实际取整为 source_rect.x=4、宽 10px；画布输出宽 100px。
        let frame = make_frame(100, 1, |_, _| [30, 60, 90, 255]);
        let rendered = render_frame(
            &frame,
            &segment(Some(norm(0.0449, 0.0, 0.1, 1.0)), Vec::new()),
            Canvas::new(100, 10).unwrap(),
        )
        .unwrap();
        assert_eq!(
            rendered.layout.source_rect,
            PixelRect {
                x: 4,
                y: 0,
                width: 10,
                height: 1,
            }
        );
        assert_eq!(
            rendered.layout.dest_rect,
            PixelRect {
                x: 0,
                y: 0,
                width: 100,
                height: 10,
            }
        );
        let (cx, cy) = rendered.layout.source_to_canvas(0.125, 0.0).unwrap();
        assert!((cx - 85.0).abs() < 1e-9, "实际映射应为 85，而非 80.10");
        assert!((cy - 0.0).abs() < 1e-9);
        let (nx, ny) = rendered.layout.canvas_to_source(85.0, 0.0).unwrap();
        assert!((nx - 0.125).abs() < 1e-9);
        assert!((ny - 0.0).abs() < 1e-9);
        let (rx, ry, rw, rh) = rendered
            .layout
            .source_rect_to_canvas(&norm(0.125, 0.0, 0.01, 1.0))
            .unwrap();
        assert!((rx - 85.0).abs() < 1e-9);
        assert!((ry - 0.0).abs() < 1e-9);
        assert!((rw - 10.0).abs() < 1e-9);
        assert!((rh - 10.0).abs() < 1e-9);
    }

    #[test]
    fn fit_padding_and_inverse_mapping_round_trip() {
        let frame = make_frame(16, 8, |x, y| [x as u8 * 12, y as u8 * 20, 64, 255]);
        let crop = norm(0.25, 0.0, 0.5, 1.0); // 8x8 方形
        let mosaic = norm(0.375, 0.25, 0.25, 0.25);
        let rendered = render_frame(
            &frame,
            &segment(Some(crop), vec![mosaic]),
            Canvas::new(20, 12).unwrap(),
        )
        .unwrap();
        let layout = rendered.layout;
        assert_eq!(
            layout.source_rect,
            PixelRect {
                x: 4,
                y: 0,
                width: 8,
                height: 8,
            }
        );
        assert_eq!(
            layout.dest_rect,
            PixelRect {
                x: 4,
                y: 0,
                width: 12,
                height: 12,
            }
        );
        // 左右各 4 列不透明黑边。
        for y in 0..12u32 {
            for x in [0u32, 1, 2, 3, 16, 17, 18, 19] {
                assert_eq!(pixel(&rendered.frame, x, y), [0, 0, 0, 255]);
            }
        }
        // 横条裁剪：16x4 放 12x12 → 12x3，上下补黑边。
        let wide = make_frame(16, 4, |_, _| [25, 50, 75, 255]);
        let letterboxed = render_frame(
            &wide,
            &segment(None, Vec::new()),
            Canvas::new(12, 12).unwrap(),
        )
        .unwrap();
        assert_eq!(
            letterboxed.layout.dest_rect,
            PixelRect {
                x: 0,
                y: 4,
                width: 12,
                height: 3,
            }
        );
        for y in 0..12u32 {
            for x in 0..12u32 {
                let expected = if (4..7).contains(&y) {
                    [25, 50, 75, 255]
                } else {
                    [0, 0, 0, 255]
                };
                assert_eq!(pixel(&letterboxed.frame, x, y), expected);
            }
        }

        // 逆映射与显示几何一致：裁剪边界、源点、画布点及马赛克命中均可往返。
        let (cx0, cy0) = layout.source_to_canvas(crop.x, crop.y).unwrap();
        assert!((cx0 - 4.0).abs() < 1e-9 && (cy0 - 0.0).abs() < 1e-9);
        let (cx1, cy1) = layout
            .source_to_canvas(crop.x + crop.w, crop.y + crop.h)
            .unwrap();
        assert!((cx1 - 16.0).abs() < 1e-9 && (cy1 - 12.0).abs() < 1e-9);
        for (nx, ny) in [
            (crop.x, crop.y),
            (crop.x + crop.w, crop.y + crop.h),
            (0.5, 0.5),
            (mosaic.x + mosaic.w / 3.0, mosaic.y + mosaic.h / 2.0),
        ] {
            let (cx, cy) = layout.source_to_canvas(nx, ny).unwrap();
            let (rx, ry) = layout.canvas_to_source(cx, cy).unwrap();
            assert!((rx - nx).abs() < 1e-9, "source→canvas→source x");
            assert!((ry - ny).abs() < 1e-9, "source→canvas→source y");
        }
        for (cx, cy) in [(4.0, 0.0), (10.0, 6.0), (15.5, 11.5), (4.5, 0.5)] {
            let (nx, ny) = layout.canvas_to_source(cx, cy).unwrap();
            let (rx, ry) = layout.source_to_canvas(nx, ny).unwrap();
            assert!((rx - cx).abs() < 1e-9, "canvas→source→canvas x");
            assert!((ry - cy).abs() < 1e-9, "canvas→source→canvas y");
        }
        // 命中往返：源马赛克区域映射到画布后，其中心反算仍落在同一马赛克区域内。
        let (mx, my, mw, mh) = layout.source_rect_to_canvas(&mosaic).unwrap();
        assert!((mx - 7.0).abs() < 1e-9 && (my - 3.0).abs() < 1e-9);
        assert!((mw - 6.0).abs() < 1e-9 && (mh - 3.0).abs() < 1e-9);
        let (hit_x, hit_y) = layout
            .canvas_to_source(mx + mw / 2.0, my + mh / 2.0)
            .unwrap();
        assert!(hit_x > mosaic.x && hit_x < mosaic.x + mosaic.w);
        assert!(hit_y > mosaic.y && hit_y < mosaic.y + mosaic.h);
        // 补边区逆映射落在裁剪区外，交互 clamp 后回到有效源范围。
        let (outside_x, _) = layout.canvas_to_source(0.0, 0.0).unwrap();
        assert!(outside_x < crop.x);
        let (clamped_x, clamped_y) = layout.canvas_to_source_clamped(0.0, 0.0).unwrap();
        assert!((clamped_x - outside_x).abs() < 1e-9);
        assert_eq!(clamped_y, 0.0);
        let (_, outside_y) = letterboxed.layout.canvas_to_source(6.0, 0.0).unwrap();
        assert!(outside_y < 0.0);
        let (clamped_x, clamped_y) = letterboxed
            .layout
            .canvas_to_source_clamped(6.0, 0.0)
            .unwrap();
        assert!((clamped_x - 0.5).abs() < 1e-9);
        assert_eq!(clamped_y, 0.0);
        assert!(layout.source_to_canvas(f64::NAN, 0.0).is_err());
        assert!(layout.canvas_to_source(f64::INFINITY, 0.0).is_err());
        assert!(layout
            .source_rect_to_canvas(&NormRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 1.0,
            })
            .is_err());
    }

    #[test]
    fn preview_capture_and_export_paths_share_identical_pixels() {
        let frame = make_frame(40, 24, |x, y| {
            [(x * 6) as u8, (y * 10) as u8, ((x + y) * 3) as u8, 255]
        });
        let seg = segment(
            Some(norm(0.1, 0.1, 0.8, 0.8)),
            vec![norm(0.2, 0.3, 0.25, 0.2), norm(0.3, 0.35, 0.25, 0.2)],
        );
        let canvas = Canvas::new(320, 180).unwrap();
        let preview = render_frame(&frame, &seg, canvas).unwrap();
        let capture = render_frame(&frame, &seg, canvas).unwrap();
        let export = render_export(&frame, &seg, Canvas::export(320, 180).unwrap()).unwrap();
        assert_eq!(preview.frame.bgra, capture.frame.bgra);
        assert_eq!(capture.frame.bgra, export.frame.bgra);
        assert_eq!(preview.layout, capture.layout);
        assert_eq!(capture.layout, export.layout);
        assert_eq!(export.frame.pts_us, frame.pts_us);
        assert_eq!(export.frame.duration_us, frame.duration_us);
        assert_eq!(export.frame.stride, 320 * 4);
        assert_eq!(export.frame.bgra.len(), 320 * 180 * 4);
        assert_eq!(PREVIEW_CANVAS.width % 2, 0);
        assert_eq!(PREVIEW_CANVAS.height % 2, 0);
        assert_eq!(EXPORT_CANVAS.width % 2, 0);
        assert_eq!(EXPORT_CANVAS.height % 2, 0);
    }

    #[test]
    fn invalid_inputs_bounds_stride_and_overflow_are_rejected() {
        let frame = make_frame(8, 8, |_, _| [1, 2, 3, 255]);
        let seg = segment(None, Vec::new());
        let canvas = Canvas::new(16, 16).unwrap();

        let mut bad = frame.clone();
        bad.width = 0;
        assert!(matches!(
            render_frame(&bad, &seg, canvas),
            Err(EffectError::InvalidFrame(_))
        ));
        let mut bad = frame.clone();
        bad.height = 0;
        assert!(matches!(
            render_frame(&bad, &seg, canvas),
            Err(EffectError::InvalidFrame(_))
        ));
        let mut bad = frame.clone();
        bad.width = MAX_FRAME_DIMENSION + 1;
        assert!(matches!(
            render_frame(&bad, &seg, canvas),
            Err(EffectError::InvalidFrame(_))
        ));
        let mut bad = frame.clone();
        bad.stride = 8 * 4 - 1;
        assert!(matches!(
            render_frame(&bad, &seg, canvas),
            Err(EffectError::InvalidFrame(_))
        ));
        let mut bad = frame.clone();
        bad.stride = u32::MAX;
        assert!(matches!(
            render_frame(&bad, &seg, canvas),
            Err(EffectError::InvalidFrame(_))
        ));
        let mut bad = frame.clone();
        bad.bgra.truncate(8 * 8 * 4 - 1);
        assert!(matches!(
            render_frame(&bad, &seg, canvas),
            Err(EffectError::InvalidFrame(_))
        ));

        assert!(matches!(
            Canvas::new(0, 16),
            Err(EffectError::InvalidCanvas(_))
        ));
        assert!(matches!(
            Canvas::new(MAX_FRAME_DIMENSION + 1, 1),
            Err(EffectError::InvalidCanvas(_))
        ));
        assert!(Canvas::new(MAX_FRAME_DIMENSION, MAX_FRAME_DIMENSION).is_ok());
        assert!(matches!(
            render_frame(
                &frame,
                &seg,
                Canvas {
                    width: 0,
                    height: 16
                }
            ),
            Err(EffectError::InvalidCanvas(_))
        ));
        assert!(matches!(
            render_export(
                &frame,
                &seg,
                Canvas {
                    width: 15,
                    height: 16
                }
            ),
            Err(EffectError::InvalidCanvas(_))
        ));
        assert!(matches!(
            Canvas::export(16, 15),
            Err(EffectError::InvalidCanvas(_))
        ));
        assert!(matches!(
            Canvas::export(0, 16),
            Err(EffectError::InvalidCanvas(_))
        ));

        // 非法裁剪：非有限/越界/映射不足 1 像素。
        let mut bad_crop = seg.clone();
        bad_crop.crop = Some(NormRect {
            x: f64::NAN,
            y: 0.0,
            w: 0.5,
            h: 0.5,
        });
        assert_eq!(
            render_frame(&frame, &bad_crop, canvas).unwrap_err(),
            EffectError::InvalidCrop
        );
        bad_crop.crop = Some(NormRect {
            x: 0.9,
            y: 0.0,
            w: 0.2,
            h: 0.5,
        });
        assert_eq!(
            render_frame(&frame, &bad_crop, canvas).unwrap_err(),
            EffectError::InvalidCrop
        );
        bad_crop.crop = Some(norm(0.5, 0.5, 1e-9, 1e-9));
        assert_eq!(
            render_frame(&frame, &bad_crop, canvas).unwrap_err(),
            EffectError::InvalidCrop
        );

        // 带行填充步长（非紧致）时按真实步长读取，结果与紧致帧一致。
        let mut padded = BgraFrame {
            width: 8,
            height: 8,
            stride: 8 * 4 + 12,
            pts_us: frame.pts_us,
            duration_us: frame.duration_us,
            bgra: vec![0xAA; 8 * (8 * 4 + 12)],
        };
        for y in 0..8usize {
            let src = y * 8 * 4;
            let dst = y * (8 * 4 + 12);
            padded.bgra[dst..dst + 8 * 4].copy_from_slice(&frame.bgra[src..src + 8 * 4]);
        }
        let tight_out = render_frame(&frame, &seg, canvas).unwrap();
        let padded_out = render_frame(&padded, &seg, canvas).unwrap();
        assert_eq!(padded_out.frame.bgra, tight_out.frame.bgra);
        assert_eq!(padded_out.layout, tight_out.layout);
        assert!(EffectError::MosaicLimitReached.to_string().contains("3"));
        assert!(!EffectError::InvalidCrop.to_string().is_empty());
    }

    #[test]
    fn buffer_validation_uses_minimum_valid_length() {
        let expected = make_frame(4, 2, |x, y| [x as u8 * 10, y as u8 * 20, 30, 255]);
        let row_bytes = 4usize * 4;
        let stride = 40usize;
        let min_len = (2 - 1) * stride + row_bytes;
        assert_eq!(min_len, 56);
        let mut bgra = vec![0xAAu8; min_len];
        for y in 0..2usize {
            let src = y * row_bytes;
            let dst = y * stride;
            bgra[dst..dst + row_bytes].copy_from_slice(&expected.bgra[src..src + row_bytes]);
        }
        let padded = BgraFrame {
            width: 4,
            height: 2,
            stride: stride as u32,
            pts_us: expected.pts_us,
            duration_us: expected.duration_us,
            bgra,
        };
        let seg = segment(None, Vec::new());
        let rendered = render_frame(&padded, &seg, Canvas::new(4, 2).unwrap()).unwrap();
        assert_eq!(rendered.frame.bgra, expected.bgra);

        let mut short = padded;
        short.bgra.pop();
        assert!(matches!(
            render_frame(&short, &seg, Canvas::new(4, 2).unwrap()),
            Err(EffectError::InvalidFrame(_))
        ));

        // 单行帧没有末行之后的行填充；stride 很大时最短有效长度仍是 row_bytes，不得误报溢出。
        let row = make_frame(4, 1, |x, _| [x as u8, 1, 2, 255]);
        let one_row = BgraFrame {
            width: 4,
            height: 1,
            stride: u32::MAX,
            pts_us: row.pts_us,
            duration_us: row.duration_us,
            bgra: row.bgra.clone(),
        };
        let rendered_one = render_frame(&one_row, &seg, Canvas::new(4, 1).unwrap()).unwrap();
        assert_eq!(rendered_one.frame.bgra, row.bgra);
        let mut short_one = one_row;
        short_one.bgra.pop();
        assert!(matches!(
            render_frame(&short_one, &seg, Canvas::new(4, 1).unwrap()),
            Err(EffectError::InvalidFrame(_))
        ));
    }

    #[test]
    fn input_buffer_length_cannot_exceed_frame_limit() {
        let mut frame = make_frame(1, 1, |_, _| [0, 0, 0, 255]);
        frame.bgra = vec![0; MAX_FRAME_BYTES + 1];
        let seg = segment(None, Vec::new());
        assert!(matches!(
            render_frame(&frame, &seg, Canvas::new(1, 1).unwrap()),
            Err(EffectError::InvalidFrame(_))
        ));
    }

    #[test]
    fn allocation_failures_are_reported_without_aborting() {
        let limit = MAX_FRAME_BYTES + 1;
        assert!(matches!(
            alloc_zeroed_bounded(limit),
            Err(EffectError::AllocationFailed(bytes)) if bytes == limit
        ));
        let huge_axis = MAX_FRAME_DIMENSION + 1;
        let expected_bytes = huge_axis as usize * std::mem::size_of::<AxisTap>();
        assert!(matches!(
            build_axis(huge_axis, 1),
            Err(EffectError::AllocationFailed(bytes)) if bytes == expected_bytes
        ));
        assert!(matches!(
            build_axis(0, 1),
            Err(EffectError::InvalidCanvas(_))
        ));
        assert!(build_axis(4, 4).is_ok());
    }

    #[test]
    fn preview_canvas_used_by_preview_path_is_valid_even() {
        let frame = make_frame(4, 4, |x, y| [x as u8, y as u8, 0, 255]);
        let seg = segment(None, Vec::new());
        let rendered = render_frame(&frame, &seg, PREVIEW_CANVAS).unwrap();
        assert_eq!(rendered.frame.width, PREVIEW_CANVAS.width);
        assert_eq!(rendered.frame.height, PREVIEW_CANVAS.height);
        assert_eq!(
            rendered.frame.bgra.len(),
            PREVIEW_CANVAS.width as usize * PREVIEW_CANVAS.height as usize * 4
        );
    }

    #[test]
    fn render_1080p_has_bounded_buffers_and_reasonable_cost() {
        let width = 1920u32;
        let height = 1080u32;
        let frame = make_frame(width, height, |x, y| {
            let parity = ((x / 7) + (y / 5)) & 1;
            if parity == 0 {
                [20, 40, 60, 255]
            } else {
                [200, 180, 160, 255]
            }
        });
        let seg = segment(
            Some(norm(0.05, 0.05, 0.9, 0.9)),
            vec![
                norm(0.1, 0.1, 0.2, 0.2),
                norm(0.25, 0.2, 0.25, 0.25),
                norm(0.45, 0.35, 0.3, 0.3),
            ],
        );
        let start = std::time::Instant::now();
        let rendered = render_export(&frame, &seg, EXPORT_CANVAS).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(rendered.frame.width, 1920);
        assert_eq!(rendered.frame.height, 1080);
        assert_eq!(rendered.frame.stride, 1920 * 4);
        assert_eq!(rendered.frame.bgra.len(), 1920 * 1080 * 4);
        assert!(rendered.frame.bgra.capacity() <= MAX_FRAME_BYTES);
        assert!(rendered.layout.dest_rect.width <= 1920);
        assert!(rendered.layout.dest_rect.height <= 1080);
        // debug 构建也应有界且不退化到分钟级；实际耗时由 --nocapture 打印供验收记录。
        println!("1080p 渲染（裁剪+3 处交叠马赛克+缩放补边）耗时：{elapsed:?}");
        assert!(elapsed.as_secs() < 30, "1080p 渲染耗时异常：{elapsed:?}");
    }
}
