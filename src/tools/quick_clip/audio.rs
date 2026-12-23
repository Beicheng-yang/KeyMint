//! 灵键快速剪辑 P2：基于 Snapshot 的固定块 48k 立体声 f32 PCM 渲染与变速重采样。
//! 作者：yangyang
//!
//! 口径：
//! - 全片输出样本号沿用 `k / 48000` 绝对时钟，输出区间半开 `[start, end)`，接点归右，末尾为 EOF。
//! - 每段按 Snapshot 精确有理数预计算输出样本边界与 64.64 定点源帧坐标；样本循环不逐样本走大整数，
//!   整数坐标避免 f64 在超大样本偏移处丢失精度或误判静音。
//! - 0.1–10× 变速采用加窗 sinc 重采样并允许变调：升速时收窄低通截止抗混叠，降速时按源奈奎斯特
//!   做带限插值。
//! - 源按稳定唯一 `SourceId`（非展示标签）与绝对 48k 样本帧块读取；仅读取每块重采样窗口所需区间，
//!   窗口越出片段源区间、静音段、无音源及时间戳间隙一律补零，接点两侧互不串音；源读取错误原样向上传播。
//! - 生产只提供固定块流式输出（单次最多 `STREAM_BLOCK_FRAMES` 帧），不分配整片 PCM；内部临时缓冲
//!   上限与快照长度无关，任意外部输出分块结果逐位一致；失败统一清空输出。
//! - 共享 VFR 源通过同一 Arc PTS 只做一次严格递增扫描校验，避免重复扫描长 PTS。
//!
//! 验证方式：在独立临时目录用宿主模块同时声明 `timeline.rs` 与本文件，`rustc -D warnings` 编译测试；
//! 本模块接口不依赖并行 `reader.rs`。

use std::collections::HashSet;
use std::f64::consts::PI;
use std::fmt;

use super::timeline::{Rational, Snapshot, SourceId, SourceTiming, TimelineError, SAMPLE_RATE};

pub const CHANNELS: usize = 2;
/// 固定流式输出块上限（输出帧）；单次输出缓冲与临时源窗口均受此上限约束。
pub const STREAM_BLOCK_FRAMES: usize = 1024;
/// 加窗 sinc 单侧过零点数；降采样时源域支撑半径按倍率等比放大。
const KERNEL_HALF_TAPS: usize = 8;

/// 源帧坐标定点小数位：高 64 位存整数帧，低 64 位存小数，可覆盖完整 u64 样本序号。
const FRAC_BITS: u32 = 64;
const FRAC_MASK: u128 = (1u128 << FRAC_BITS) - 1;
const ONE_FIXED: u128 = 1u128 << FRAC_BITS;
/// 步长需截断时，单段最多 2^53 帧，步进误差累计小于 1/2048 源样本。
const MAX_QUANTIZED_SEGMENT_FRAMES: u64 = 1 << 53;
/// 重采样窗口端点余量（2 帧），避免浮点端点舍入把非零核系数挡在源窗口外。
const FIXED_MARGIN: u128 = 2u128 << FRAC_BITS;
const FRAC_SCALE_F64: f64 = 18_446_744_073_709_551_616.0;

// ── 错误 ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioError {
    /// 快照中的时间轴/源参数非法，沿用 timeline 的错误口径。
    Timeline(TimelineError),
    /// 请求的绝对输出样本区间超出全片。
    InvalidRange {
        start_frame: u64,
        frames: u64,
        total_frames: u64,
    },
    /// 单次请求超过固定流式块上限，生产路径不会为整片 PCM 做一次性分配。
    ChunkTooLarge { frames: u64, max_frames: u64 },
    /// 该倍率的定点步长有舍入误差，输出段过长，超出支持的精度范围。
    ResamplePrecision { frames: u64, max_frames: u64 },
    /// 源读取失败；由 `PcmSource` 实现构造，渲染时原样向上传播。
    SourceRead {
        source_id: SourceId,
        start_frame: u64,
        message: String,
    },
    /// 数值或整数换算溢出。
    Arithmetic,
}

impl AudioError {
    pub fn source_read(source_id: SourceId, start_frame: u64, message: impl Into<String>) -> Self {
        Self::SourceRead {
            source_id,
            start_frame,
            message: message.into(),
        }
    }
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeline(error) => write!(f, "时间轴非法：{error}"),
            Self::InvalidRange {
                start_frame,
                frames,
                total_frames,
            } => write!(
                f,
                "渲染区间 [{start_frame}, {start_frame}+{frames}) 超出全片 {total_frames} 帧"
            ),
            Self::ChunkTooLarge { frames, max_frames } => {
                write!(f, "单次渲染请求 {frames} 帧超过固定块上限 {max_frames} 帧")
            }
            Self::ResamplePrecision { frames, max_frames } => {
                write!(
                    f,
                    "该倍率的输出段为 {frames} 帧，超过重采样精度上限 {max_frames} 帧"
                )
            }
            Self::SourceRead {
                source_id,
                start_frame,
                message,
            } => write!(f, "读取源 #{source_id} 样本 {start_frame} 失败：{message}"),
            Self::Arithmetic => write!(f, "音频渲染数值运算失败"),
        }
    }
}

impl std::error::Error for AudioError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Timeline(error) => Some(error),
            _ => None,
        }
    }
}

impl From<TimelineError> for AudioError {
    fn from(value: TimelineError) -> Self {
        Self::Timeline(value)
    }
}

// ── 源读取抽象 ──────────────────────────────────────────────────────────────

/// 按稳定唯一素材 ID 与绝对 48k 样本帧序号分块读取立体声 f32 PCM 的抽象。
///
/// 由导入层以 `Source::id()` 注册实际解码器，拒绝覆盖已注册的 ID；切片及历史沿用原绑定。
/// 实现可缓存解码结果，须确保同一绝对区间的输出与请求分块方式无关。
pub trait PcmSource {
    /// 读取 `source_id` 从绝对 48k 样本帧 `start_frame` 起的 `out.len()` 帧立体声 PCM 并写入 `out`。
    ///
    /// 调用前 `out` 已全部清零：时间戳间隙、无音轨或超出源长度的位置可保持为 0，也可直接写 0；
    /// 任何真实读取错误必须返回 `Err`，渲染会立即中止并原样传播，绝不按静音吞掉。
    fn read_samples(
        &mut self,
        source_id: SourceId,
        start_frame: u64,
        out: &mut [[f32; 2]],
    ) -> Result<(), AudioError>;
}

// ── 渲染计划 ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct SegmentPlan {
    source_id: SourceId,
    /// 本段拥有的绝对输出样本帧区间 `[first_frame, end_frame)`。
    first_frame: u64,
    end_frame: u64,
    /// 本段源区间 `[src_in, src_out)` 对应的绝对 48k 源样本帧区间 `[src_first_frame, src_end_frame)`。
    src_first_frame: u64,
    src_end_frame: u64,
    /// 本段首输出样本对应的源帧坐标与每输出样本推进量，均为 64.64 定点数。
    pos0_fixed: u128,
    step_fixed: u128,
    /// 重采样核支撑参数：降采样时按倍率收窄截止，升采样 `scale = 1`。
    inv_scale: f64,
    half_width_fixed: u128,
    half_width: f64,
    inv_half_width: f64,
    muted: bool,
}

#[derive(Clone, Debug)]
pub struct AudioRenderer {
    segments: Vec<SegmentPlan>,
    total_frames: u64,
}

impl AudioRenderer {
    /// 依据 Snapshot 预计算每段精确输出样本边界与 64.64 定点源坐标映射；快照参数非法时立即返回错误。
    pub fn new(snapshot: &Snapshot) -> Result<Self, AudioError> {
        let sample_rate = Rational::from_u64(u64::from(SAMPLE_RATE));
        let frac_scale = Rational::new(1i128 << FRAC_BITS, 1)?;
        let min_speed = Rational::new(1, 10).expect("constant 0.1x");
        let max_speed = Rational::new(10, 1).expect("constant 10x");
        let mut segments = Vec::with_capacity(snapshot.segments.len());
        let mut validated_vfr: HashSet<usize> = HashSet::new();
        let mut span_start = Rational::zero();

        for segment in &snapshot.segments {
            if segment.speed < min_speed || segment.speed > max_speed {
                return Err(TimelineError::InvalidSpeed.into());
            }
            match &segment.source.timing {
                SourceTiming::Vfr(pts) => {
                    if segment.source.duration.is_zero() || pts.is_empty() {
                        return Err(TimelineError::InvalidSource.into());
                    }
                    let key = pts.as_ptr() as usize;
                    if validated_vfr.insert(key) {
                        segment.source.validate()?;
                    } else {
                        // 单调递增已由同一 Arc 的首次校验保证；这里只补做依赖当前 duration 的上界检查。
                        let last = pts.last().ok_or(TimelineError::InvalidSource)?;
                        if *last >= segment.source.duration {
                            return Err(TimelineError::InvalidSource.into());
                        }
                    }
                }
                SourceTiming::Cfr(_) => segment.source.validate()?,
            }
            if segment.src_in >= segment.src_out || segment.src_out > segment.source.duration {
                return Err(TimelineError::InvalidSegmentRange.into());
            }
            let span_end = span_start.checked_add(&segment.output_duration()?)?;
            let first_frame = scaled_ceil(&span_start, &sample_rate)?;
            let end_frame = scaled_ceil(&span_end, &sample_rate)?;
            if first_frame == end_frame {
                span_start = span_end;
                continue;
            }
            let src_first_frame = scaled_ceil(&segment.src_in, &sample_rate)?;
            let src_end_frame = scaled_ceil(&segment.src_out, &sample_rate)?;

            // 首输出样本的源坐标按时间轴精确有理数换算一次，再转 64.64 定点。
            let first_time = Rational::new(first_frame as i128, i128::from(SAMPLE_RATE))?;
            let delta = first_time.checked_sub(&span_start)?;
            let source_time = segment
                .src_in
                .checked_add(&delta.checked_mul(&segment.speed)?)?;
            let pos0_fixed =
                rational_to_fixed(&source_time.checked_mul(&sample_rate)?, &frac_scale)?;
            let step_fixed = rational_to_fixed(&segment.speed, &frac_scale)?;
            if step_fixed == 0 {
                return Err(TimelineError::InvalidSpeed.into());
            }
            let frames = end_frame - first_frame;
            if !segment.muted
                && frames > MAX_QUANTIZED_SEGMENT_FRAMES
                && Rational::new(step_fixed as i128, ONE_FIXED as i128)? != segment.speed
            {
                return Err(AudioError::ResamplePrecision {
                    frames,
                    max_frames: MAX_QUANTIZED_SEGMENT_FRAMES,
                });
            }
            let scale_fixed = step_fixed.max(ONE_FIXED);
            let half_width_fixed = scale_fixed
                .checked_mul(KERNEL_HALF_TAPS as u128)
                .ok_or(AudioError::Arithmetic)?;
            let scale = (scale_fixed as f64) / FRAC_SCALE_F64;
            let half_width = KERNEL_HALF_TAPS as f64 * scale;
            if !scale.is_finite() || scale <= 0.0 || !half_width.is_finite() {
                return Err(AudioError::Arithmetic);
            }

            segments.push(SegmentPlan {
                source_id: segment.source.id(),
                first_frame,
                end_frame,
                src_first_frame,
                src_end_frame,
                pos0_fixed,
                step_fixed,
                inv_scale: 1.0 / scale,
                half_width_fixed,
                half_width,
                inv_half_width: 1.0 / half_width,
                muted: segment.muted,
            });
            span_start = span_end;
        }

        let total_frames = scaled_ceil(&span_start, &sample_rate)?;
        Ok(Self {
            segments,
            total_frames,
        })
    }

    /// 全片 48k 输出帧总数，口径与 `Timeline::sample_count` 一致（`ceil(total * 48000)`）。
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// 固定块流式输出：从绝对输出样本帧 `start_frame` 起渲染至多 `STREAM_BLOCK_FRAMES` 帧（不越过 EOF）。
    ///
    /// `out` 清空并重填为实际渲染帧数 × 2 的交错立体声 f32；返回实际帧数，到达 EOF 返回 0 且 `out` 为空。
    /// 任何失败（含越界）都会清空 `out` 并返回错误；循环调用即可覆盖任意长片而不做整片分配。
    pub fn render_block<S: PcmSource>(
        &self,
        source: &mut S,
        start_frame: u64,
        out: &mut Vec<f32>,
    ) -> Result<usize, AudioError> {
        if start_frame > self.total_frames {
            out.clear();
            return Err(AudioError::InvalidRange {
                start_frame,
                frames: 0,
                total_frames: self.total_frames,
            });
        }
        if start_frame == self.total_frames {
            out.clear();
            return Ok(0);
        }
        let remaining = self.total_frames - start_frame;
        let frames = remaining.min(STREAM_BLOCK_FRAMES as u64) as usize;
        self.render_range(source, start_frame, frames, out)?;
        Ok(frames)
    }

    /// 按绝对输出样本区间 `[start_frame, start_frame + frame_count)` 渲染到 `out`。
    ///
    /// 单次 `frame_count` 不得超过 `STREAM_BLOCK_FRAMES`，否则返回 `ChunkTooLarge`；成功时 `out` 为
    /// `frame_count * 2` 个交错立体声 f32；失败（含参数校验、溢出、源错误）统一清空 `out` 并返回错误。
    /// 输出只依赖绝对样本号，任意分块大小与调用顺序逐位一致。
    pub fn render_range<S: PcmSource>(
        &self,
        source: &mut S,
        start_frame: u64,
        frame_count: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AudioError> {
        match self.render_range_checked(source, start_frame, frame_count, out) {
            Ok(()) => Ok(()),
            Err(error) => {
                out.clear();
                Err(error)
            }
        }
    }

    fn render_range_checked<S: PcmSource>(
        &self,
        source: &mut S,
        start_frame: u64,
        frame_count: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AudioError> {
        let frames = u64::try_from(frame_count).map_err(|_| AudioError::Arithmetic)?;
        if frame_count > STREAM_BLOCK_FRAMES {
            return Err(AudioError::ChunkTooLarge {
                frames,
                max_frames: STREAM_BLOCK_FRAMES as u64,
            });
        }
        let floats = frame_count
            .checked_mul(CHANNELS)
            .ok_or(AudioError::Arithmetic)?;
        let end_frame = start_frame
            .checked_add(frames)
            .ok_or(AudioError::InvalidRange {
                start_frame,
                frames,
                total_frames: self.total_frames,
            })?;
        if end_frame > self.total_frames {
            return Err(AudioError::InvalidRange {
                start_frame,
                frames,
                total_frames: self.total_frames,
            });
        }
        out.clear();
        out.resize(floats, 0.0);
        if frame_count == 0 {
            return Ok(());
        }
        self.render_into(source, start_frame, end_frame, out)
    }

    fn render_into<S: PcmSource>(
        &self,
        source: &mut S,
        start_frame: u64,
        end_frame: u64,
        out: &mut [f32],
    ) -> Result<(), AudioError> {
        let first_segment = self
            .segments
            .partition_point(|plan| plan.end_frame <= start_frame);
        let mut scratch: Vec<[f32; 2]> = Vec::new();
        for plan in &self.segments[first_segment..] {
            if plan.first_frame >= end_frame {
                break;
            }
            if plan.end_frame <= start_frame {
                continue;
            }
            let segment_start = plan.first_frame.max(start_frame);
            let segment_end = plan.end_frame.min(end_frame);
            let mut block_start = segment_start;
            while block_start < segment_end {
                let block_end = block_start
                    .saturating_add(STREAM_BLOCK_FRAMES as u64)
                    .min(segment_end);
                let frame_offset = usize::try_from(block_start - start_frame)
                    .map_err(|_| AudioError::Arithmetic)?;
                let block_frames =
                    usize::try_from(block_end - block_start).map_err(|_| AudioError::Arithmetic)?;
                let out_start = frame_offset
                    .checked_mul(CHANNELS)
                    .ok_or(AudioError::Arithmetic)?;
                let out_end = out_start
                    .checked_add(block_frames * CHANNELS)
                    .ok_or(AudioError::Arithmetic)?;
                let block_out = out
                    .get_mut(out_start..out_end)
                    .ok_or(AudioError::Arithmetic)?;
                render_segment_block(
                    plan,
                    source,
                    block_start,
                    block_end,
                    block_out,
                    &mut scratch,
                )?;
                block_start = block_end;
            }
        }
        Ok(())
    }
}

fn scaled_ceil(value: &Rational, sample_rate: &Rational) -> Result<u64, AudioError> {
    value
        .checked_mul(sample_rate)?
        .ceil_u64()
        .ok_or_else(|| TimelineError::ClockOverflow.into())
}

/// 将非负有理数转成 64.64 定点：高 64 位为整数帧，低 64 位为小数部分。
fn rational_to_fixed(value: &Rational, frac_scale: &Rational) -> Result<u128, AudioError> {
    let integer = value.floor_u64().ok_or(TimelineError::ClockOverflow)?;
    let fraction = value
        .checked_sub(&Rational::from_u64(integer))?
        .checked_mul(frac_scale)?
        .floor_u64()
        .ok_or(TimelineError::ClockOverflow)?;
    Ok((u128::from(integer) << FRAC_BITS) | u128::from(fraction))
}

fn source_position_fixed(plan: &SegmentPlan, frame_index: u64) -> Result<u128, AudioError> {
    let local = frame_index
        .checked_sub(plan.first_frame)
        .ok_or(AudioError::Arithmetic)?;
    let offset = u128::from(local)
        .checked_mul(plan.step_fixed)
        .ok_or(AudioError::Arithmetic)?;
    plan.pos0_fixed
        .checked_add(offset)
        .ok_or(AudioError::Arithmetic)
}

fn clamp_fixed_floor(value: u128, min: u64, max: u64) -> u64 {
    let integer = (value >> FRAC_BITS) as u64;
    if integer <= min {
        min
    } else if integer >= max {
        max
    } else {
        integer
    }
}

fn clamp_fixed_ceil(value: u128, min: u64, max: u64) -> u64 {
    let integer = value >> FRAC_BITS;
    let fraction = value & FRAC_MASK;
    let ceil = integer + u128::from(fraction != 0);
    let min = u128::from(min);
    let max = u128::from(max);
    if ceil <= min {
        min as u64
    } else if ceil >= max {
        max as u64
    } else {
        ceil as u64
    }
}

/// 单个片段的一个内部块：只读取该块重采样核覆盖的源窗口，窗口外的片段边界与间隙留零。
fn render_segment_block<S: PcmSource>(
    plan: &SegmentPlan,
    source: &mut S,
    block_start: u64,
    block_end: u64,
    out: &mut [f32],
    scratch: &mut Vec<[f32; 2]>,
) -> Result<(), AudioError> {
    if plan.muted {
        out.fill(0.0);
        return Ok(());
    }
    let last_frame = block_end.checked_sub(1).ok_or(AudioError::Arithmetic)?;
    let pos_first = source_position_fixed(plan, block_start)?;
    let pos_last = source_position_fixed(plan, last_frame)?;
    let lower = pos_first.saturating_sub(plan.half_width_fixed.saturating_add(FIXED_MARGIN));
    let upper = pos_last
        .saturating_add(plan.half_width_fixed)
        .saturating_add(FIXED_MARGIN);
    let need_first = clamp_fixed_floor(lower, plan.src_first_frame, plan.src_end_frame);
    let need_last = clamp_fixed_ceil(upper, plan.src_first_frame, plan.src_end_frame);
    if need_first >= need_last {
        out.fill(0.0);
        return Ok(());
    }

    let window_len = usize::try_from(need_last - need_first).map_err(|_| AudioError::Arithmetic)?;
    scratch.clear();
    // 先整窗清零：源只填有效位置，时间戳间隙与缺失部分自然为 0。
    scratch.resize(window_len, [0.0, 0.0]);
    source.read_samples(plan.source_id, need_first, scratch)?;

    for (index, frame) in out.chunks_exact_mut(CHANNELS).enumerate() {
        let frame_index = block_start
            .checked_add(index as u64)
            .ok_or(AudioError::Arithmetic)?;
        let pos_fixed = source_position_fixed(plan, frame_index)?;
        let base_frame = (pos_fixed >> FRAC_BITS) as u64;
        let frac = ((pos_fixed & FRAC_MASK) as f64) / FRAC_SCALE_F64;
        let first_offset = (frac - plan.half_width).ceil() as i64;
        let last_offset = (frac + plan.half_width).floor() as i64;
        let mut left = 0.0f64;
        let mut right = 0.0f64;
        for offset in first_offset..=last_offset {
            let distance = frac - offset as f64;
            let u = distance * plan.inv_half_width;
            if u <= -1.0 || u >= 1.0 {
                continue;
            }
            let source_frame = if offset >= 0 {
                match base_frame.checked_add(offset as u64) {
                    Some(value) => value,
                    None => continue,
                }
            } else {
                match base_frame.checked_sub(offset.unsigned_abs()) {
                    Some(value) => value,
                    None => continue,
                }
            };
            if source_frame < plan.src_first_frame || source_frame >= plan.src_end_frame {
                continue;
            }
            let window_index = source_frame
                .checked_sub(need_first)
                .ok_or(AudioError::Arithmetic)?;
            let scratch_index =
                usize::try_from(window_index).map_err(|_| AudioError::Arithmetic)?;
            let sample = *scratch.get(scratch_index).ok_or(AudioError::Arithmetic)?;
            let x = distance * plan.inv_scale;
            let cos_u = (PI * u).cos();
            let window = 0.42 + 0.5 * cos_u + 0.08 * (2.0 * cos_u * cos_u - 1.0);
            let sinc = if x == 0.0 {
                1.0
            } else {
                let angle = PI * x;
                angle.sin() / angle
            };
            let weight = sinc * window * plan.inv_scale;
            left += f64::from(sample[0]) * weight;
            right += f64::from(sample[1]) * weight;
        }
        frame[0] = left as f32;
        frame[1] = right as f32;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::timeline::{FrameRate, Source, Timeline};
    use super::*;

    #[test]
    fn zero_sample_tail_skips_out_of_range_source_position() {
        let mut timeline = Timeline::new();
        let one = Rational::from_u64(1);
        let prefix = Source::cfr("prefix", one.clone(), FrameRate::Fps30).unwrap();
        timeline
            .append(
                prefix,
                Rational::zero(),
                Rational::new(1, 96_000).unwrap(),
                one,
            )
            .unwrap();

        let max = i128::from(u64::MAX);
        let tail = Source::cfr("tail", Timeline::sample_time(u64::MAX), FrameRate::Fps30).unwrap();
        timeline
            .append(
                tail,
                Timeline::sample_time(u64::MAX - 1),
                Rational::new(10 * max - 9, 480_000).unwrap(),
                Rational::from_u64(10),
            )
            .unwrap();

        let renderer = AudioRenderer::new(&timeline.snapshot()).unwrap();
        assert_eq!(renderer.total_frames(), timeline.sample_count().unwrap());
        assert_eq!(renderer.total_frames(), 1);
        assert_eq!(renderer.segments.len(), 1);
    }

    #[test]
    fn unrepresentable_step_has_a_segment_length_limit() {
        let speed = Rational::new((1_i128 << 65) + 1, 1_i128 << 65).unwrap();
        for frames in [
            MAX_QUANTIZED_SEGMENT_FRAMES,
            MAX_QUANTIZED_SEGMENT_FRAMES + 1,
        ] {
            let duration = Timeline::sample_time(frames).checked_mul(&speed).unwrap();
            let source = Source::cfr("long", duration.clone(), FrameRate::Fps30).unwrap();
            let mut timeline = Timeline::new();
            timeline
                .append(source, Rational::zero(), duration, speed.clone())
                .unwrap();

            let renderer = AudioRenderer::new(&timeline.snapshot());
            if frames == MAX_QUANTIZED_SEGMENT_FRAMES {
                assert_eq!(renderer.unwrap().total_frames(), frames);
            } else {
                assert_eq!(
                    renderer.unwrap_err(),
                    AudioError::ResamplePrecision {
                        frames,
                        max_frames: MAX_QUANTIZED_SEGMENT_FRAMES,
                    }
                );
            }
        }
    }
}
