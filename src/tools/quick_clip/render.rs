//! 灵键快速剪辑 P7：预览、截帧及导出共用的不可变渲染计划。
//! 作者：yangyang
//!
//! 口径：
//! - `RenderPlan::new` 冻结 `Timeline` 当前 `Snapshot`、输出跨度与总时长，并用同一 Snapshot
//!   派生 `AudioRenderer`；只复制当前状态，不复制 80 步撤销/重做历史，共享 VFR PTS 的 `Arc`。
//!   冻结后对时间轴的任何编辑、撤销或重做都不影响已建计划。
//! - 位置统一按全片绝对时钟定位：精确输出时刻或全片帧号 30/60 换算为半开输出区间
//!   `[0, total)`；段间接点归右，`total` 为 EOF。命中后按段倍率换算精确源时刻，以
//!   `Source::id()` 按源 PTS 读取真实帧，绝不按标称帧率伪造 VFR PTS；像素处理交给 `effects`
//!   的马赛克→裁剪→缩放补边管线，输入帧已由读取器完成旋转与像素比校正，本模块不再旋转或拉伸。
//! - 语义边界：全片 EOF 返回 `Ok(None)`（音频块返回 0 帧并清空输出）；源时刻早于首帧 PTS
//!   （VFR 前导空隙或读取器 `BeforeStart`）返回 `BeforeFirstFrame`，不借未来帧或黑帧；无视频流
//!   返回 `NoVideo`，不生成替身画面；源读取、遮挡/效果、音频与画布失败一律向上传播，绝不回退
//!   未遮挡画面，也不把整片视频或整片 PCM 读入内存。
//! - 画布由调用方按场景参数化：预览/截帧接受任意合法画布，导出路径要求宽高均为正偶数
//!   （沿用 `Canvas::export` 与 `effects::render_export`），不强制所有源升到 1080p。
//! - 视频读源采用窄回调 `VideoFrameSource`，生产实现直接委托 `assets::AssetSession::frame_at`，
//!   不重复素材注册、路径查找、LRU 解码器或时间换算逻辑；分块音频沿用 `AudioRenderer` 与
//!   `PcmSource` 现有接口。
//!
//! 独立验证：在临时目录用 `#[path]` 引入 `timeline.rs`、`reader.rs`、`audio.rs`、`assets.rs`、
//! `effects.rs` 与本文件，执行 `rustc --edition=2021 -D warnings --test <harness.rs>`。

use std::fmt;

use super::assets::{AssetError, AssetSession, MediaOpener};
use super::audio::{AudioError, AudioRenderer, PcmSource};
use super::effects::{
    render_export, render_frame as render_effects_frame, Canvas, EffectError, FrameLayout,
};
use super::reader::{BgraFrame, MediaError, VideoFrameTiming};
use super::timeline::{
    FrameRate, Located, Rational, Segment, Snapshot, SourceId, Span, Timeline, TimelineError,
};

// ── 错误 ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RenderError {
    /// 冻结快照参数或时钟换算非法，沿用时间轴错误口径。
    Timeline(TimelineError),
    /// 画面效果处理失败（含马赛克映射/遮挡失败，禁止回退未遮挡画面）。
    Effect(EffectError),
    /// 音频渲染失败（源读取错误等原样向上传播）。
    Audio(AudioError),
    /// 素材读取失败（未知源、打开/解码失败、源内提前 EOF 等）。
    Asset(AssetError),
    /// 请求的源时刻早于源首帧 PTS，不借未来帧或黑帧填充。
    BeforeFirstFrame {
        source_id: SourceId,
        source_time: Rational,
        /// 读取器报告的源首帧 PTS（100 ns）；仅凭冻结的 VFR 时序发现前导空隙时为 None。
        first_pts_100ns: Option<i64>,
    },
    /// 源没有视频流，不生成替身画面。
    NoVideo { source_id: SourceId },
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeline(error) => write!(f, "渲染计划时间轴非法：{error}"),
            Self::Effect(error) => write!(f, "画面处理失败：{error}"),
            Self::Audio(error) => write!(f, "音频渲染失败：{error}"),
            Self::Asset(error) => write!(f, "素材读取失败：{error}"),
            Self::BeforeFirstFrame {
                source_id,
                source_time,
                first_pts_100ns,
            } => match first_pts_100ns {
                Some(first_pts_100ns) => write!(
                    f,
                    "素材 #{source_id} 的源时刻 {source_time}s 早于首帧 PTS（{first_pts_100ns} × 100 ns），禁止借帧填充"
                ),
                None => write!(
                    f,
                    "素材 #{source_id} 的源时刻 {source_time}s 早于首帧 PTS，禁止借帧填充"
                ),
            },
            Self::NoVideo { source_id } => {
                write!(f, "素材 #{source_id} 没有视频流，禁止生成黑帧")
            }
        }
    }
}

impl std::error::Error for RenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Timeline(error) => Some(error),
            Self::Effect(error) => Some(error),
            Self::Audio(error) => Some(error),
            Self::Asset(error) => Some(error),
            Self::BeforeFirstFrame { .. } | Self::NoVideo { .. } => None,
        }
    }
}

impl From<TimelineError> for RenderError {
    fn from(value: TimelineError) -> Self {
        Self::Timeline(value)
    }
}

impl From<EffectError> for RenderError {
    fn from(value: EffectError) -> Self {
        Self::Effect(value)
    }
}

impl From<AudioError> for RenderError {
    fn from(value: AudioError) -> Self {
        Self::Audio(value)
    }
}

impl From<AssetError> for RenderError {
    fn from(value: AssetError) -> Self {
        Self::Asset(value)
    }
}

// ── 窄读源接口 ──────────────────────────────────────────────────────────────

/// 渲染层读取视频帧的最小回调接口：按稳定 `SourceId` 与源绝对时刻取真实帧。
///
/// 生产实现直接委托 `assets::AssetSession::frame_at`，保留路径表、LRU 解码器与源 PTS
/// 语义；宿主测试可注入模拟实现，无需重复素材注册逻辑。
pub trait VideoFrameSource {
    fn frame_at(
        &mut self,
        source_id: SourceId,
        source_time: &Rational,
        out: &mut BgraFrame,
    ) -> Result<VideoFrameTiming, AssetError>;
}

impl<O: MediaOpener> VideoFrameSource for AssetSession<O> {
    fn frame_at(
        &mut self,
        source_id: SourceId,
        source_time: &Rational,
        out: &mut BgraFrame,
    ) -> Result<VideoFrameTiming, AssetError> {
        AssetSession::frame_at(self, source_id, source_time, out)
    }
}

// ── 不可变渲染计划 ──────────────────────────────────────────────────────────

/// 经过统一效果管线的画面，随帧保留读取器的原生源时钟。
#[derive(Debug)]
pub struct RenderedFrame {
    pub frame: BgraFrame,
    pub layout: FrameLayout,
    #[cfg(test)]
    pub source_timing: VideoFrameTiming,
}

/// 冻结后的预览/截帧/导出共用计划；构建后不再变化，渲染方法只读 `&self`。
#[derive(Debug)]
pub struct RenderPlan {
    snapshot: Snapshot,
    spans: Vec<Span>,
    total: Rational,
    audio: AudioRenderer,
}

impl RenderPlan {
    /// 冻结 `Timeline` 当前编辑状态、输出跨度与总时长，并由同一 Snapshot 派生 `AudioRenderer`。
    ///
    /// 只复制当前段与跨度，不会复制撤销/重做历史；源参数或时钟非法时立即失败。
    pub fn new(timeline: &Timeline) -> Result<Self, RenderError> {
        let snapshot = timeline.snapshot();
        let spans = timeline.spans().to_vec();
        let total = timeline.total();
        let audio = match AudioRenderer::new(&snapshot) {
            Ok(audio) => audio,
            Err(AudioError::Timeline(error)) => return Err(RenderError::Timeline(error)),
            Err(error) => return Err(RenderError::Audio(error)),
        };
        Ok(Self {
            snapshot,
            spans,
            total,
            audio,
        })
    }

    pub fn total(&self) -> Rational {
        self.total.clone()
    }

    pub fn segments(&self) -> &[Segment] {
        &self.snapshot.segments
    }

    #[cfg(test)]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// 全片输出帧总数 `ceil(total * fps)`，口径与 `Timeline::frame_count` 一致。
    pub fn frame_count(&self, rate: FrameRate) -> Result<u64, RenderError> {
        let scaled = self
            .total
            .checked_mul(&Rational::from_u64(u64::from(rate.fps())))?;
        scaled
            .ceil_u64()
            .ok_or(RenderError::Timeline(TimelineError::ClockOverflow))
    }

    /// 全片 48 kHz 输出样本总数，口径与 `Timeline::sample_count` 一致。
    pub fn sample_count(&self) -> u64 {
        self.audio.total_frames()
    }

    /// 与计划共用同一 Snapshot 派生的音频渲染器。
    #[cfg(test)]
    pub fn audio(&self) -> &AudioRenderer {
        &self.audio
    }

    /// 按精确输出时刻定位冻结段与源时刻：半开 `[0, total)`，接点归右，`total`/空片为 EOF（None）。
    pub fn locate(&self, output_time: &Rational) -> Option<Located<'_>> {
        if self.spans.is_empty() || *output_time >= self.total {
            return None;
        }
        let index = self.spans.partition_point(|span| span.end <= *output_time);
        let span = self.spans.get(index)?;
        let segment = &self.snapshot.segments[index];
        let delta = output_time
            .checked_sub(&span.start)
            .expect("render plan invariant: time within span");
        let scaled = delta
            .checked_mul(&segment.speed)
            .expect("render plan invariant: speed valid");
        let source_time = segment
            .src_in
            .checked_add(&scaled)
            .expect("render plan invariant: source time valid");
        Some(Located {
            index,
            segment,
            source_time,
        })
    }

    /// 按全片绝对帧号 30/60 定位；帧时刻为 `frame / fps`，越界（EOF）返回 None。
    #[cfg(test)]
    pub fn locate_frame(&self, frame: u64, rate: FrameRate) -> Option<Located<'_>> {
        self.locate(&Timeline::frame_time(frame, rate))
    }

    /// 预览/截帧共用入口：按精确输出时刻取真实源帧并走 `effects` 像素管线。
    ///
    /// 全片 EOF 返回 `Ok(None)`；首帧前、无视频、源读取或效果失败返回明确错误，绝不回退。
    /// `canvas` 由调用方参数化；输出帧保留读取器返回的真实源 PTS/时长，不做二次旋转。
    pub fn render_time<S: VideoFrameSource>(
        &self,
        source: &mut S,
        output_time: &Rational,
        canvas: Canvas,
    ) -> Result<Option<RenderedFrame>, RenderError> {
        let canvas = Canvas::new(canvas.width, canvas.height)?;
        self.render_time_checked(source, output_time, canvas, false)
    }

    /// 按全片绝对帧号 30/60 渲染真实源帧；越界（EOF）返回 `Ok(None)`。
    #[cfg(test)]
    pub fn render_frame<S: VideoFrameSource>(
        &self,
        source: &mut S,
        frame: u64,
        rate: FrameRate,
        canvas: Canvas,
    ) -> Result<Option<RenderedFrame>, RenderError> {
        let canvas = Canvas::new(canvas.width, canvas.height)?;
        let output_time = Timeline::frame_time(frame, rate);
        self.render_time_checked(source, &output_time, canvas, false)
    }

    /// 导出路径：与预览/截帧共用同一像素与定位管线，画布宽高必须为正偶数。
    ///
    /// 非法画布在读取源之前即拒绝；全片 EOF 返回 `Ok(None)`；不强制输出 1080p。
    #[cfg(test)]
    pub fn render_export_time<S: VideoFrameSource>(
        &self,
        source: &mut S,
        output_time: &Rational,
        canvas: Canvas,
    ) -> Result<Option<RenderedFrame>, RenderError> {
        let canvas = Canvas::export(canvas.width, canvas.height)?;
        self.render_time_checked(source, output_time, canvas, true)
    }

    /// 导出路径按全片绝对帧号 30/60 渲染；画布宽高必须为正偶数，EOF 返回 `Ok(None)`。
    pub fn render_export_frame<S: VideoFrameSource>(
        &self,
        source: &mut S,
        frame: u64,
        rate: FrameRate,
        canvas: Canvas,
    ) -> Result<Option<RenderedFrame>, RenderError> {
        let canvas = Canvas::export(canvas.width, canvas.height)?;
        let output_time = Timeline::frame_time(frame, rate);
        self.render_time_checked(source, &output_time, canvas, true)
    }

    /// 分块音频流式入口：委托现有 `AudioRenderer::render_block`，单次最多 1024 帧。
    ///
    /// 到达 EOF 返回 `Ok(0)` 并清空 `out`；源读取或越界错误原样传播并清空 `out`。
    pub fn render_audio_block<P: PcmSource>(
        &self,
        source: &mut P,
        start_frame: u64,
        out: &mut Vec<f32>,
    ) -> Result<usize, RenderError> {
        self.audio
            .render_block(source, start_frame, out)
            .map_err(RenderError::Audio)
    }

    fn render_time_checked<S: VideoFrameSource>(
        &self,
        source: &mut S,
        output_time: &Rational,
        canvas: Canvas,
        export: bool,
    ) -> Result<Option<RenderedFrame>, RenderError> {
        let Some(located) = self.locate(output_time) else {
            return Ok(None);
        };
        let source_id = located.segment.source.id();
        if located.source_frame_index().is_none() {
            return Err(RenderError::BeforeFirstFrame {
                source_id,
                source_time: located.source_time,
                first_pts_100ns: None,
            });
        }
        let mut raw = BgraFrame::default();
        let _source_timing = source
            .frame_at(source_id, &located.source_time, &mut raw)
            .map_err(|error| map_source_error(error, &located.source_time))?;
        let rendered = if export {
            render_export(&raw, located.segment, canvas)?
        } else {
            render_effects_frame(&raw, located.segment, canvas)?
        };
        Ok(Some(RenderedFrame {
            frame: rendered.frame,
            layout: rendered.layout,
            #[cfg(test)]
            source_timing: _source_timing,
        }))
    }
}

/// 将读源错误映射为明确的渲染错误：首帧前与无视频单独分类，其余原样保留。
fn map_source_error(error: AssetError, source_time: &Rational) -> RenderError {
    match error {
        AssetError::Media {
            source_id,
            error: MediaError::BeforeStart { first_pts_100ns },
        } => RenderError::BeforeFirstFrame {
            source_id,
            source_time: source_time.clone(),
            first_pts_100ns: Some(first_pts_100ns),
        },
        AssetError::Media {
            source_id,
            error: MediaError::NoVideo,
        } => RenderError::NoVideo { source_id },
        other => RenderError::Asset(other),
    }
}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::super::assets::{AssetTable, MediaDecoder};
    use super::super::effects::PixelRect;
    use super::super::reader::{PcmChunk, PcmStatus};
    use super::super::timeline::{NormRect, Source, SourceTiming, HISTORY_LIMIT};
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    fn r(num: i128, den: i128) -> Rational {
        Rational::new(num, den).unwrap()
    }

    fn cfr(name: &str, duration_secs: i128) -> Source {
        Source::cfr(name, r(duration_secs, 1), FrameRate::Fps30).unwrap()
    }

    fn norm(x: f64, y: f64, w: f64, h: f64) -> NormRect {
        NormRect::new(x, y, w, h).unwrap()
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

    #[derive(Clone, Copy)]
    enum FakePattern {
        Tag,
        Checker,
    }

    #[derive(Clone)]
    struct FakeSpec {
        tag: u8,
        width: u32,
        height: u32,
        pattern: FakePattern,
        video_pts_us: Vec<i64>,
        duration_us: u64,
        frame_error: Option<MediaError>,
        pcm_samples: u64,
        pcm_error: Option<MediaError>,
    }

    impl FakeSpec {
        fn video(tag: u8, video_pts_us: &[i64], duration_us: u64) -> Self {
            Self {
                tag,
                width: 4,
                height: 2,
                pattern: FakePattern::Tag,
                video_pts_us: video_pts_us.to_vec(),
                duration_us,
                frame_error: None,
                pcm_samples: 96_000,
                pcm_error: None,
            }
        }

        fn sized(mut self, width: u32, height: u32, pattern: FakePattern) -> Self {
            self.width = width;
            self.height = height;
            self.pattern = pattern;
            self
        }

        fn pcm(mut self, samples: u64) -> Self {
            self.pcm_samples = samples;
            self
        }
    }

    #[derive(Default)]
    struct FakeSource {
        specs: BTreeMap<SourceId, FakeSpec>,
        frame_requests: Vec<(SourceId, Rational)>,
        pcm_requests: Vec<(SourceId, u64, usize)>,
    }

    impl FakeSource {
        fn insert(&mut self, source: &Source, spec: FakeSpec) {
            self.insert_id(source.id(), spec);
        }

        fn insert_id(&mut self, source_id: SourceId, spec: FakeSpec) {
            self.specs.insert(source_id, spec);
        }
    }

    impl VideoFrameSource for FakeSource {
        fn frame_at(
            &mut self,
            source_id: SourceId,
            source_time: &Rational,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, AssetError> {
            self.frame_requests.push((source_id, source_time.clone()));
            let spec = self
                .specs
                .get(&source_id)
                .cloned()
                .ok_or(AssetError::UnknownSource(source_id))?;
            let fail = |out: &mut BgraFrame, error: AssetError| {
                *out = BgraFrame::default();
                Err(error)
            };
            let source_100ns =
                super::super::assets::source_time_to_100ns(source_time).ok_or_else(|| {
                    AssetError::TimeOverflow {
                        source_id,
                        time: source_time.clone(),
                    }
                })?;
            if let Some(error) = &spec.frame_error {
                return fail(
                    out,
                    AssetError::Media {
                        source_id,
                        error: error.clone(),
                    },
                );
            }
            if source_100ns < 0 {
                return fail(
                    out,
                    AssetError::Media {
                        source_id,
                        error: MediaError::InvalidArgument("模拟帧时间为负".to_string()),
                    },
                );
            }
            let Some(&first_pts) = spec.video_pts_us.first() else {
                return fail(
                    out,
                    AssetError::Media {
                        source_id,
                        error: MediaError::NoVideo,
                    },
                );
            };
            if source_100ns < first_pts * 10 {
                return fail(
                    out,
                    AssetError::Media {
                        source_id,
                        error: MediaError::BeforeStart {
                            first_pts_100ns: first_pts * 10,
                        },
                    },
                );
            }
            if source_100ns as u64 >= spec.duration_us * 10 {
                return fail(
                    out,
                    AssetError::Media {
                        source_id,
                        error: MediaError::Eof,
                    },
                );
            }
            let position = spec
                .video_pts_us
                .partition_point(|pts| *pts * 10 <= source_100ns);
            let frame_index = position.saturating_sub(1);
            let pts_us = spec.video_pts_us[frame_index];
            let row_bytes = spec.width.checked_mul(4).unwrap();
            let mut bgra = Vec::with_capacity((row_bytes * spec.height) as usize);
            for y in 0..spec.height {
                for x in 0..spec.width {
                    let data = match spec.pattern {
                        FakePattern::Tag => [spec.tag, x as u8, y as u8, 255],
                        FakePattern::Checker => {
                            let value = if (x + y) % 2 == 0 { 0 } else { 255 };
                            [value, value, value, 255]
                        }
                    };
                    bgra.extend_from_slice(&data);
                }
            }
            *out = BgraFrame {
                width: spec.width,
                height: spec.height,
                stride: row_bytes,
                pts_us,
                duration_us: 33_333,
                bgra,
            };
            Ok(VideoFrameTiming {
                pts_100ns: pts_us * 10,
                duration_100ns: 333_330,
            })
        }
    }

    impl PcmSource for FakeSource {
        fn read_samples(
            &mut self,
            source_id: SourceId,
            start_frame: u64,
            out: &mut [[f32; 2]],
        ) -> Result<(), AudioError> {
            self.pcm_requests.push((source_id, start_frame, out.len()));
            let spec =
                self.specs.get(&source_id).cloned().ok_or_else(|| {
                    AudioError::source_read(source_id, start_frame, "模拟源未注册")
                })?;
            if let Some(error) = &spec.pcm_error {
                out.fill([0.0, 0.0]);
                return Err(AudioError::source_read(
                    source_id,
                    start_frame,
                    error.to_string(),
                ));
            }
            let tone = f32::from(spec.tag) / 100.0;
            for (index, frame) in out.iter_mut().enumerate() {
                let absolute = start_frame.saturating_add(index as u64);
                if absolute < spec.pcm_samples {
                    *frame = [tone, -tone];
                } else {
                    *frame = [0.0, 0.0];
                }
            }
            Ok(())
        }
    }

    #[derive(Clone)]
    struct PathSpec {
        tag: u8,
        video_pts_100ns: Vec<i64>,
        duration_100ns: u64,
        pcm_samples: u64,
    }

    #[derive(Default)]
    struct TrackerInner {
        frame_requests: Vec<(PathBuf, i64)>,
        pcm_requests: Vec<(PathBuf, u64, usize)>,
    }

    struct PathOpener {
        specs: Arc<HashMap<PathBuf, PathSpec>>,
        tracker: Arc<Mutex<TrackerInner>>,
    }

    struct PathDecoder {
        path: PathBuf,
        spec: PathSpec,
        tracker: Arc<Mutex<TrackerInner>>,
    }

    impl MediaOpener for PathOpener {
        type Reader = PathDecoder;

        fn open(&self, path: &Path) -> Result<Self::Reader, MediaError> {
            let spec = self.specs.get(path).cloned().ok_or_else(|| {
                MediaError::Io(format!("模拟读取器未配置路径 {}", path.display()))
            })?;
            Ok(PathDecoder {
                path: path.to_path_buf(),
                spec,
                tracker: Arc::clone(&self.tracker),
            })
        }
    }

    impl MediaDecoder for PathDecoder {
        fn frame_at_100ns(
            &mut self,
            source_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, MediaError> {
            self.tracker
                .lock()
                .unwrap()
                .frame_requests
                .push((self.path.clone(), source_100ns));
            if source_100ns < 0 {
                return Err(MediaError::InvalidArgument("模拟帧时间为负".to_string()));
            }
            let Some(&first_pts) = self.spec.video_pts_100ns.first() else {
                return Err(MediaError::NoVideo);
            };
            if source_100ns < first_pts {
                return Err(MediaError::BeforeStart {
                    first_pts_100ns: first_pts,
                });
            }
            if source_100ns as u64 >= self.spec.duration_100ns {
                return Err(MediaError::Eof);
            }
            let position = self
                .spec
                .video_pts_100ns
                .partition_point(|pts| *pts <= source_100ns);
            let frame_index = position.saturating_sub(1);
            let pts_100ns = self.spec.video_pts_100ns[frame_index];
            out.width = 2;
            out.height = 1;
            out.stride = 8;
            out.pts_us = (pts_100ns + 9) / 10;
            out.duration_us = 33_333;
            out.bgra = vec![
                self.spec.tag,
                frame_index as u8,
                0,
                255,
                self.spec.tag,
                frame_index as u8,
                1,
                255,
            ];
            Ok(VideoFrameTiming {
                pts_100ns,
                duration_100ns: 333_330,
            })
        }

        fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            self.tracker.lock().unwrap().pcm_requests.push((
                self.path.clone(),
                start_sample,
                frames,
            ));
            if start_sample >= self.spec.pcm_samples {
                out.clear();
                return Ok(PcmChunk {
                    frames: 0,
                    status: PcmStatus::Eof,
                    start_sample,
                });
            }
            let remaining =
                usize::try_from(self.spec.pcm_samples - start_sample).unwrap_or(usize::MAX);
            let available = frames.min(remaining);
            let tone = f32::from(self.spec.tag) / 100.0;
            out.clear();
            out.reserve(available * 2);
            for _ in 0..available {
                out.push(tone);
                out.push(-tone);
            }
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
    }

    #[test]
    fn empty_and_eof_semantics_are_explicit() {
        let empty = RenderPlan::new(&Timeline::new()).unwrap();
        assert_eq!(empty.total(), r(0, 1));
        assert_eq!(empty.frame_count(FrameRate::Fps30).unwrap(), 0);
        assert_eq!(empty.frame_count(FrameRate::Fps60).unwrap(), 0);
        assert_eq!(empty.sample_count(), 0);
        assert_eq!(empty.audio().total_frames(), 0);
        assert!(empty.segments().is_empty());
        assert!(empty.spans().is_empty());
        assert!(empty.locate(&r(0, 1)).is_none());
        assert!(empty.locate_frame(0, FrameRate::Fps30).is_none());
        let mut source = FakeSource::default();
        let canvas = Canvas::new(4, 4).unwrap();
        assert!(empty
            .render_time(&mut source, &r(0, 1), canvas)
            .unwrap()
            .is_none());
        assert!(empty
            .render_frame(&mut source, 0, FrameRate::Fps30, canvas)
            .unwrap()
            .is_none());
        assert!(empty
            .render_export_time(&mut source, &r(0, 1), Canvas::export(4, 4).unwrap())
            .unwrap()
            .is_none());
        assert!(empty
            .render_export_frame(
                &mut source,
                0,
                FrameRate::Fps30,
                Canvas::export(4, 4).unwrap()
            )
            .unwrap()
            .is_none());
        assert!(source.frame_requests.is_empty());
        let mut pcm = vec![9.0f32; 8];
        assert_eq!(
            empty.render_audio_block(&mut source, 0, &mut pcm).unwrap(),
            0
        );
        assert!(pcm.is_empty());
        let error = empty
            .render_audio_block(&mut source, 1, &mut pcm)
            .unwrap_err();
        assert_eq!(
            error,
            RenderError::Audio(AudioError::InvalidRange {
                start_frame: 1,
                frames: 0,
                total_frames: 0,
            })
        );
        assert!(pcm.is_empty());

        let source_object = cfr("尾.mp4", 1);
        let mut fake = FakeSource::default();
        fake.insert(&source_object, FakeSpec::video(1, &[0, 500_000], 1_000_000));
        let mut timeline = Timeline::new();
        timeline
            .append(source_object, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();
        assert_eq!(plan.total(), r(1, 1));
        assert_eq!(plan.frame_count(FrameRate::Fps30).unwrap(), 30);
        assert_eq!(plan.frame_count(FrameRate::Fps60).unwrap(), 60);
        assert_eq!(plan.sample_count(), 48_000);
        assert!(plan.locate(&r(1, 1)).is_none());
        assert!(plan.locate(&r(2, 1)).is_none());
        assert!(plan.locate_frame(30, FrameRate::Fps30).is_none());
        assert!(plan
            .render_time(&mut fake, &r(1, 1), canvas)
            .unwrap()
            .is_none());
        assert!(plan
            .render_time(&mut fake, &r(2, 1), canvas)
            .unwrap()
            .is_none());
        assert!(plan
            .render_frame(&mut fake, 30, FrameRate::Fps30, canvas)
            .unwrap()
            .is_none());
        assert!(fake.frame_requests.is_empty());
        let last = plan
            .render_frame(&mut fake, 29, FrameRate::Fps30, canvas)
            .unwrap()
            .unwrap();
        assert_eq!(last.frame.width, 4);
        assert_eq!(last.frame.height, 4);
        let (request_id, request_time) = fake.frame_requests.last().unwrap();
        assert_eq!(*request_id, plan.segments()[0].source.id());
        assert_eq!(request_time, &r(29, 30));

        let mut pcm = vec![9.0f32; 8];
        assert_eq!(
            plan.render_audio_block(&mut fake, 48_000, &mut pcm)
                .unwrap(),
            0
        );
        assert!(pcm.is_empty());
        let error = plan
            .render_audio_block(&mut fake, 48_001, &mut pcm)
            .unwrap_err();
        assert_eq!(
            error,
            RenderError::Audio(AudioError::InvalidRange {
                start_frame: 48_001,
                frames: 0,
                total_frames: 48_000,
            })
        );
        assert!(pcm.is_empty());
    }

    #[test]
    fn before_first_frame_and_source_errors_are_explicit() {
        let vfr = Source::vfr("延迟.mp4", r(2, 1), vec![r(1, 5), r(2, 5), r(3, 5)]).unwrap();
        let mut fake = FakeSource::default();
        fake.insert(
            &vfr,
            FakeSpec::video(7, &[200_000, 400_000, 600_000], 2_000_000),
        );
        let mut timeline = Timeline::new();
        timeline.append(vfr, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();
        let gap = plan.locate(&r(3, 20)).unwrap();
        assert_eq!(gap.source_frame_index(), None);
        let canvas = Canvas::new(4, 2).unwrap();
        let source_id = plan.segments()[0].source.id();
        let error = plan.render_time(&mut fake, &r(3, 20), canvas).unwrap_err();
        assert_eq!(
            error,
            RenderError::BeforeFirstFrame {
                source_id,
                source_time: r(3, 20),
                first_pts_100ns: None,
            }
        );
        assert!(error.to_string().contains("早于首帧"));
        assert!(fake.frame_requests.is_empty());
        let rendered = plan
            .render_time(&mut fake, &r(1, 5), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(rendered.frame.pts_us, 200_000);
        assert_eq!(fake.frame_requests.len(), 1);
        // 非 PTS 对齐的输出时刻仍按精确源时刻请求，返回读取器真实源 PTS，不造 VFR 网格。
        let mid = plan
            .render_time(&mut fake, &r(3, 10), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(mid.frame.pts_us, 200_000);
        assert_eq!(fake.frame_requests.last().unwrap().1, r(3, 10));
        let second = plan
            .render_time(&mut fake, &r(9, 20), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(second.frame.pts_us, 400_000);
        assert_eq!(fake.frame_requests.len(), 3);

        let source = cfr("报错.mp4", 2);
        let mut timeline = Timeline::new();
        timeline
            .append(source.clone(), r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();

        let mut fake = FakeSource::default();
        let mut spec = FakeSpec::video(1, &[500_000, 1_000_000], 2_000_000);
        spec.frame_error = Some(MediaError::BeforeStart {
            first_pts_100ns: 5_000_000,
        });
        fake.insert(&source, spec);
        let error = plan
            .render_frame(&mut fake, 0, FrameRate::Fps30, canvas)
            .unwrap_err();
        assert_eq!(
            error,
            RenderError::BeforeFirstFrame {
                source_id: source.id(),
                source_time: r(0, 1),
                first_pts_100ns: Some(5_000_000),
            }
        );
        assert!(error.to_string().contains("500000"));

        let mut fake = FakeSource::default();
        let mut spec = FakeSpec::video(1, &[0], 2_000_000);
        spec.frame_error = Some(MediaError::NoVideo);
        fake.insert(&source, spec);
        let error = plan.render_time(&mut fake, &r(0, 1), canvas).unwrap_err();
        assert_eq!(
            error,
            RenderError::NoVideo {
                source_id: source.id(),
            }
        );
        assert!(error.to_string().contains("没有视频流"));

        let mut fake = FakeSource::default();
        let mut spec = FakeSpec::video(1, &[0], 2_000_000);
        spec.frame_error = Some(MediaError::Corrupt("模拟坏帧".to_string()));
        fake.insert(&source, spec);
        let error = plan.render_time(&mut fake, &r(0, 1), canvas).unwrap_err();
        assert_eq!(
            error,
            RenderError::Asset(AssetError::Media {
                source_id: source.id(),
                error: MediaError::Corrupt("模拟坏帧".to_string()),
            })
        );
        assert!(error.to_string().contains("模拟坏帧"));

        let mut fake = FakeSource::default();
        let mut spec = FakeSpec::video(1, &[0], 2_000_000);
        spec.frame_error = Some(MediaError::Eof);
        fake.insert(&source, spec);
        let error = plan.render_time(&mut fake, &r(0, 1), canvas).unwrap_err();
        assert_eq!(
            error,
            RenderError::Asset(AssetError::Media {
                source_id: source.id(),
                error: MediaError::Eof,
            })
        );

        let mut fake = FakeSource::default();
        let error = plan.render_time(&mut fake, &r(0, 1), canvas).unwrap_err();
        assert_eq!(
            error,
            RenderError::Asset(AssetError::UnknownSource(source.id()))
        );
        assert!(error.to_string().contains("未注册"));
    }

    #[test]
    fn frozen_plan_ignores_later_edits_and_does_not_copy_history() {
        let pts: Vec<Rational> = (0..18_000).map(|i| r(i as i128, 1800)).collect();
        let source = Source::vfr("长PTS.mp4", r(10, 1), pts).unwrap();
        let source_id = source.id();
        let expected_ptr = match &source.timing {
            SourceTiming::Vfr(pts) => Arc::as_ptr(pts) as *const Rational,
            SourceTiming::Cfr(_) => panic!("expected VFR source"),
        };
        let fake_pts_us: Vec<i64> = (0..18_000).map(|i| i * 1_000_000 / 1800).collect();
        let mut fake = FakeSource::default();
        fake.insert_id(
            source_id,
            FakeSpec::video(5, &fake_pts_us, 10_000_000).pcm(480_000),
        );
        let mut timeline = Timeline::new();
        let id = timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        timeline.select(id).unwrap();
        for i in 0..84 {
            timeline
                .set_speed(if i % 2 == 0 { r(2, 1) } else { r(1, 1) })
                .unwrap();
        }
        assert_eq!(timeline.undo_len(), HISTORY_LIMIT);
        assert_eq!(timeline.segment(id).unwrap().speed, r(1, 1));
        let live = match &timeline.segments()[0].source.timing {
            SourceTiming::Vfr(pts) => Arc::strong_count(pts),
            SourceTiming::Cfr(_) => unreachable!(),
        };
        assert_eq!(live, HISTORY_LIMIT + 1);
        let plan = RenderPlan::new(&timeline).unwrap();
        let plan_count = match &plan.segments()[0].source.timing {
            SourceTiming::Vfr(pts) => {
                assert_eq!(Arc::as_ptr(pts) as *const Rational, expected_ptr);
                Arc::strong_count(pts)
            }
            SourceTiming::Cfr(_) => unreachable!(),
        };
        assert_eq!(plan_count, live + 1);

        let before_total = plan.total();
        let before_frames30 = plan.frame_count(FrameRate::Fps30).unwrap();
        let before_frames60 = plan.frame_count(FrameRate::Fps60).unwrap();
        let before_samples = plan.sample_count();
        let before_locate = {
            let located = plan.locate(&r(5, 1)).unwrap();
            (
                located.index,
                located.segment.id,
                located.source_time.clone(),
            )
        };
        let canvas = Canvas::new(4, 2).unwrap();
        let before_frame = plan
            .render_time(&mut fake, &r(5, 1), canvas)
            .unwrap()
            .unwrap();
        let before_request = fake.frame_requests.last().cloned().unwrap();
        let mut before_audio = Vec::new();
        let before_block_frames = plan
            .render_audio_block(&mut fake, 0, &mut before_audio)
            .unwrap();

        timeline.select(id).unwrap();
        timeline.set_speed(r(2, 1)).unwrap();
        timeline.set_crop(Some(norm(0.1, 0.1, 0.5, 0.5))).unwrap();
        timeline.add_mosaic(norm(0.2, 0.2, 0.1, 0.1)).unwrap();
        timeline.seek(r(2, 1));
        let right = timeline.split().unwrap();
        timeline.move_segment(right, -1).unwrap();
        timeline.undo().unwrap();
        timeline.trim_to(id, r(1, 1), r(9, 1)).unwrap();
        assert_eq!(timeline.segments().len(), 2);
        assert_ne!(timeline.total(), before_total);
        assert!(timeline.segment(id).unwrap().crop.is_some());
        assert_eq!(plan.segments().len(), 1);
        assert!(plan.segments()[0].crop.is_none());
        assert!(plan.segments()[0].mosaic.is_empty());

        assert_eq!(plan.total(), before_total);
        assert_eq!(plan.frame_count(FrameRate::Fps30).unwrap(), before_frames30);
        assert_eq!(plan.frame_count(FrameRate::Fps60).unwrap(), before_frames60);
        assert_eq!(plan.sample_count(), before_samples);
        assert_eq!(plan.audio().total_frames(), before_samples);
        let after_locate = {
            let located = plan.locate(&r(5, 1)).unwrap();
            (
                located.index,
                located.segment.id,
                located.source_time.clone(),
            )
        };
        assert_eq!(after_locate, before_locate);
        let after_frame = plan
            .render_time(&mut fake, &r(5, 1), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(after_frame.frame.bgra, before_frame.frame.bgra);
        assert_eq!(after_frame.layout, before_frame.layout);
        assert_eq!(after_frame.frame.pts_us, before_frame.frame.pts_us);
        let after_request = fake.frame_requests.last().cloned().unwrap();
        assert_eq!(after_request, before_request);
        let mut after_audio = Vec::new();
        let after_block_frames = plan
            .render_audio_block(&mut fake, 0, &mut after_audio)
            .unwrap();
        assert_eq!(after_block_frames, before_block_frames);
        assert_eq!(after_audio, before_audio);
        assert_eq!(fake.frame_requests.last().unwrap().0, source_id);
    }

    #[test]
    fn cross_segment_same_name_routes_by_source_id_and_join_belongs_right() {
        let a = Source::cfr("同名.mp4", r(1, 1), FrameRate::Fps30).unwrap();
        let b = Source::cfr("同名.mp4", r(1, 1), FrameRate::Fps30).unwrap();
        assert_eq!(a.name, b.name);
        assert_ne!(a.id(), b.id());
        let path_a = PathBuf::from("/模拟/同名-A.mp4");
        let path_b = PathBuf::from("/模拟/同名-B.mp4");
        let mut table = AssetTable::new();
        table
            .register(a.id(), a.name.clone(), path_a.clone())
            .unwrap();
        table
            .register(b.id(), b.name.clone(), path_b.clone())
            .unwrap();
        assert_eq!(table.len(), 2);
        assert_eq!(table.get(a.id()).unwrap().path, path_a);
        assert_eq!(table.get(b.id()).unwrap().path, path_b);
        let specs = HashMap::from([
            (
                path_a.clone(),
                PathSpec {
                    tag: 11,
                    video_pts_100ns: vec![0, 5_000_000],
                    duration_100ns: 10_000_000,
                    pcm_samples: 48_000,
                },
            ),
            (
                path_b.clone(),
                PathSpec {
                    tag: 22,
                    video_pts_100ns: vec![0, 2_500_000, 7_500_000],
                    duration_100ns: 10_000_000,
                    pcm_samples: 48_000,
                },
            ),
        ]);
        let tracker = Arc::new(Mutex::new(TrackerInner::default()));
        let opener = PathOpener {
            specs: Arc::new(specs),
            tracker: Arc::clone(&tracker),
        };
        let mut session = AssetSession::with_opener(Arc::new(table), opener);
        let mut timeline = Timeline::new();
        let first = timeline.append(a, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        let second = timeline.append(b, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();
        assert_eq!(plan.segments()[0].id, first);
        assert_eq!(plan.segments()[1].id, second);
        let canvas = Canvas::new(2, 2).unwrap();
        let at_a = plan
            .render_time(&mut session, &r(1, 2), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(at_a.frame.bgra[0], 11);
        assert_eq!(at_a.frame.pts_us, 500_000);
        let at_b = plan
            .render_time(&mut session, &r(3, 2), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(at_b.frame.bgra[0], 22);
        assert_eq!(at_b.frame.pts_us, 250_000);
        assert_ne!(at_a.frame.pts_us, at_b.frame.pts_us);
        let join_locate = plan.locate(&r(1, 1)).unwrap();
        assert_eq!(join_locate.segment.id, second);
        assert_eq!(join_locate.source_time, r(0, 1));
        let at_join = plan
            .render_time(&mut session, &r(1, 1), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(at_join.frame.bgra[0], 22);
        assert_eq!(at_join.frame.pts_us, 0);
        let frame_requests = tracker.lock().unwrap().frame_requests.clone();
        assert_eq!(
            frame_requests,
            vec![
                (path_a.clone(), 5_000_000),
                (path_b.clone(), 5_000_000),
                (path_b.clone(), 0),
            ]
        );

        let mut pcm = Vec::new();
        let frames_a = plan.render_audio_block(&mut session, 0, &mut pcm).unwrap();
        assert_eq!(frames_a, 1024);
        assert!(pcm.iter().all(|sample| sample.is_finite()));
        assert!(pcm.iter().any(|sample| *sample != 0.0));
        let frames_b = plan
            .render_audio_block(&mut session, 48_000, &mut pcm)
            .unwrap();
        assert_eq!(frames_b, 1024);
        assert!(pcm.iter().all(|sample| sample.is_finite()));
        assert!(pcm.iter().any(|sample| *sample != 0.0));
        let pcm_requests = tracker.lock().unwrap().pcm_requests.clone();
        assert_eq!(pcm_requests.first().unwrap().0, path_a);
        assert_eq!(pcm_requests.last().unwrap().0, path_b);
        assert_eq!(pcm_requests.last().unwrap().1, 0);
    }

    #[test]
    fn native_vfr_first_and_adjacent_pts_are_shared_across_render_paths() {
        let source = Source::vfr(
            "原生时间戳.mp4",
            r(1, 1),
            vec![r(333_667, 10_000_000), r(333_668, 10_000_000)],
        )
        .unwrap();
        let id = source.id();
        let path = PathBuf::from("/模拟/原生时间戳.mp4");
        let mut table = AssetTable::new();
        table
            .register(id, source.name.clone(), path.clone())
            .unwrap();
        let tracker = Arc::new(Mutex::new(TrackerInner::default()));
        let opener = PathOpener {
            specs: Arc::new(HashMap::from([(
                path.clone(),
                PathSpec {
                    tag: 7,
                    video_pts_100ns: vec![333_667, 333_668],
                    duration_100ns: 10_000_000,
                    pcm_samples: 48_000,
                },
            )])),
            tracker: Arc::clone(&tracker),
        };
        let mut session = AssetSession::with_opener(Arc::new(table), opener);
        let mut raw = BgraFrame::default();
        assert_eq!(
            session.frame_at(id, &r(667_333, 20_000_000), &mut raw),
            Err(AssetError::Media {
                source_id: id,
                error: MediaError::BeforeStart {
                    first_pts_100ns: 333_667
                },
            })
        );
        let canvas = Canvas::export(2, 2).unwrap();
        for (half_ticks, expected) in [
            (667_333, None),
            (667_334, Some(333_667)),
            (667_335, Some(333_667)),
            (667_336, Some(333_668)),
            (667_337, Some(333_668)),
        ] {
            let mut timeline = Timeline::new();
            timeline
                .append(source.clone(), r(half_ticks, 20_000_000), r(1, 1), r(1, 1))
                .unwrap();
            let plan = RenderPlan::new(&timeline).unwrap();
            for result in [
                plan.render_time(&mut session, &r(0, 1), canvas),
                plan.render_frame(&mut session, 0, FrameRate::Fps30, canvas),
                plan.render_export_frame(&mut session, 0, FrameRate::Fps60, canvas),
            ] {
                match expected {
                    Some(pts_100ns) => {
                        let frame = result.unwrap().unwrap();
                        assert_eq!(frame.source_timing.pts_100ns, pts_100ns);
                        assert_eq!(frame.frame.pts_us, 33_367);
                        assert_eq!(frame.source_timing.duration_100ns, 333_330);
                    }
                    None => assert!(matches!(
                        result,
                        Err(RenderError::BeforeFirstFrame { source_id, .. }) if source_id == id
                    )),
                }
            }
        }
        let requests = &tracker.lock().unwrap().frame_requests;
        let expected = [
            333_666, 333_667, 333_667, 333_667, 333_667, 333_667, 333_667, 333_668, 333_668,
            333_668, 333_668, 333_668, 333_668,
        ];
        assert_eq!(
            requests.iter().map(|(_, ticks)| *ticks).collect::<Vec<_>>(),
            expected
        );
        assert!(requests.iter().all(|(actual, _)| actual == &path));
    }

    #[test]
    fn preview_capture_export_share_masked_pixels_and_export_requires_even_canvas() {
        let source = cfr("遮罩.mp4", 2);
        let mut fake = FakeSource::default();
        fake.insert(
            &source,
            FakeSpec::video(3, &[0, 1_000_000], 2_000_000)
                .sized(28, 14, FakePattern::Checker)
                .pcm(96_000),
        );
        let mut timeline = Timeline::new();
        let control_timeline_source = source.clone();
        let id = timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        timeline.select(id).unwrap();
        timeline.add_mosaic(norm(0.1, 0.1, 0.4, 0.4)).unwrap();
        timeline.add_mosaic(norm(0.2, 0.2, 0.4, 0.4)).unwrap();
        timeline.add_mosaic(norm(0.5, 0.5, 0.4, 0.4)).unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();

        let canvas = Canvas::new(28, 14).unwrap();
        let preview = plan
            .render_time(&mut fake, &r(1, 1), canvas)
            .unwrap()
            .unwrap();
        let capture = plan
            .render_frame(&mut fake, 30, FrameRate::Fps30, canvas)
            .unwrap()
            .unwrap();
        let export = plan
            .render_export_frame(&mut fake, 30, FrameRate::Fps30, canvas)
            .unwrap()
            .unwrap();
        let export_time = plan
            .render_export_time(&mut fake, &r(1, 1), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(preview.frame.bgra, capture.frame.bgra);
        assert_eq!(capture.frame.bgra, export.frame.bgra);
        assert_eq!(export.frame.bgra, export_time.frame.bgra);
        assert_eq!(preview.layout, capture.layout);
        assert_eq!(capture.layout, export.layout);
        assert_eq!(export.layout, export_time.layout);
        assert_eq!(preview.frame.pts_us, 1_000_000);
        assert_eq!(capture.frame.pts_us, preview.frame.pts_us);
        assert_eq!(preview.frame.duration_us, 33_333);
        assert_eq!(preview.frame.width, 28);
        assert_eq!(preview.frame.height, 14);
        assert_eq!(pixel(&preview.frame, 14, 7), [128, 128, 128, 255]);
        assert_eq!(pixel(&preview.frame, 20, 10), [128, 128, 128, 255]);
        assert_eq!(pixel(&preview.frame, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&preview.frame, 1, 0), [255, 255, 255, 255]);

        let mut control_timeline = Timeline::new();
        control_timeline
            .append(control_timeline_source, r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let control_plan = RenderPlan::new(&control_timeline).unwrap();
        let control = control_plan
            .render_time(&mut fake, &r(1, 1), canvas)
            .unwrap()
            .unwrap();
        assert_eq!(pixel(&control.frame, 14, 7), [255, 255, 255, 255]);
        assert_ne!(preview.frame.bgra, control.frame.bgra);

        // 导出画布必须为正偶数，且在读取源之前拒绝；预览/截帧接受任意合法画布。
        let requests_before = fake.frame_requests.len();
        let error = plan
            .render_export_frame(
                &mut fake,
                30,
                FrameRate::Fps30,
                Canvas {
                    width: 29,
                    height: 14,
                },
            )
            .unwrap_err();
        assert!(matches!(
            error,
            RenderError::Effect(EffectError::InvalidCanvas(_))
        ));
        assert_eq!(fake.frame_requests.len(), requests_before);
        let error = plan
            .render_time(
                &mut fake,
                &r(1, 1),
                Canvas {
                    width: 0,
                    height: 14,
                },
            )
            .unwrap_err();
        assert!(matches!(
            error,
            RenderError::Effect(EffectError::InvalidCanvas(_))
        ));
        assert_eq!(fake.frame_requests.len(), requests_before);
        let odd_preview = plan
            .render_time(&mut fake, &r(1, 1), Canvas::new(9, 7).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(odd_preview.frame.width, 9);
        assert_eq!(odd_preview.frame.height, 7);
        let small_export = plan
            .render_export_frame(
                &mut fake,
                30,
                FrameRate::Fps30,
                Canvas::export(8, 4).unwrap(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(small_export.frame.width, 8);
        assert_eq!(small_export.frame.height, 4);
        assert_eq!(small_export.frame.bgra.len(), 8 * 4 * 4);
    }

    #[test]
    fn mosaic_failure_propagates_without_fallback_on_all_paths() {
        let source = cfr("遮罩失败.mp4", 1);
        let mut fake = FakeSource::default();
        fake.insert(
            &source,
            FakeSpec::video(4, &[0], 1_000_000).sized(16, 16, FakePattern::Checker),
        );
        let mut timeline = Timeline::new();
        let id = timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        timeline.select(id).unwrap();
        timeline.add_mosaic(norm(0.25, 0.25, 1e-9, 1e-9)).unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();
        let canvas = Canvas::export(16, 16).unwrap();
        for result in [
            plan.render_time(&mut fake, &r(0, 1), canvas),
            plan.render_frame(&mut fake, 0, FrameRate::Fps30, canvas),
            plan.render_export_time(&mut fake, &r(0, 1), canvas),
            plan.render_export_frame(&mut fake, 0, FrameRate::Fps30, canvas),
        ] {
            let frame = result.unwrap().unwrap().frame;
            for y in 0..16 {
                for x in 0..16 {
                    let gray = if (x, y) == (4, 4) {
                        128
                    } else if (x + y) % 2 == 0 {
                        0
                    } else {
                        255
                    };
                    assert_eq!(pixel(&frame, x, y), [gray, gray, gray, 255]);
                }
            }
        }

        timeline.clear_mosaic().unwrap();
        // 尺寸虽为正，但浮点右/下边界与起点完全重合，实际没有可遮挡的区域。
        timeline.add_mosaic(norm(0.25, 0.25, 1e-20, 1e-20)).unwrap();
        let invalid = RenderPlan::new(&timeline).unwrap();
        for result in [
            invalid.render_time(&mut fake, &r(0, 1), canvas),
            invalid.render_frame(&mut fake, 0, FrameRate::Fps30, canvas),
            invalid.render_export_time(&mut fake, &r(0, 1), canvas),
            invalid.render_export_frame(&mut fake, 0, FrameRate::Fps30, canvas),
        ] {
            let error = result.unwrap_err();
            assert!(
                matches!(error, RenderError::Effect(EffectError::MosaicFailed(_))),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("马赛克遮挡失败"));
        }
    }

    #[test]
    fn reader_rotated_frame_is_not_rotated_again() {
        let source = cfr("旋转后.mp4", 1);
        let mut fake = FakeSource::default();
        fake.insert(
            &source,
            FakeSpec::video(9, &[0], 1_000_000).sized(4, 3, FakePattern::Tag),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();
        let identity = plan
            .render_time(&mut fake, &r(0, 1), Canvas::new(4, 3).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(identity.frame.width, 4);
        assert_eq!(identity.frame.height, 3);
        assert_eq!(pixel(&identity.frame, 0, 0), [9, 0, 0, 255]);
        assert_eq!(pixel(&identity.frame, 3, 0), [9, 3, 0, 255]);
        assert_eq!(pixel(&identity.frame, 0, 2), [9, 0, 2, 255]);
        assert_eq!(pixel(&identity.frame, 3, 2), [9, 3, 2, 255]);
        let square = plan
            .render_time(&mut fake, &r(0, 1), Canvas::new(8, 8).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            square.layout.dest_rect,
            PixelRect {
                x: 0,
                y: 1,
                width: 8,
                height: 6,
            }
        );
        assert_eq!(pixel(&square.frame, 0, 1), [9, 0, 0, 255]);
        assert_eq!(pixel(&square.frame, 7, 1), [9, 3, 0, 255]);
        assert_eq!(pixel(&square.frame, 0, 6), [9, 0, 2, 255]);
        assert_eq!(pixel(&square.frame, 7, 6), [9, 3, 2, 255]);
    }

    #[test]
    fn speeds_point_1_one_and_ten_one_second_each_total_11_1s() {
        let sources: Vec<Source> = (1..=3)
            .map(|tag| Source::cfr(format!("段{tag}.mp4"), r(1, 1), FrameRate::Fps30).unwrap())
            .collect();
        let mut fake = FakeSource::default();
        for (index, source) in sources.iter().enumerate() {
            let pts_us: Vec<i64> = (0..30).map(|frame| frame * 1_000_000 / 30).collect();
            fake.insert(
                source,
                FakeSpec::video((index + 1) as u8, &pts_us, 1_000_000)
                    .sized(2, 1, FakePattern::Tag)
                    .pcm(48_000),
            );
        }
        let speeds = [r(1, 10), r(1, 1), r(10, 1)];
        let mut timeline = Timeline::new();
        let mut ids = Vec::new();
        for (source, speed) in sources.into_iter().zip(speeds.iter()) {
            ids.push(
                timeline
                    .append(source, r(0, 1), r(1, 1), speed.clone())
                    .unwrap(),
            );
        }
        let plan = RenderPlan::new(&timeline).unwrap();
        assert_eq!(plan.total(), r(111, 10));
        assert_eq!(plan.frame_count(FrameRate::Fps30).unwrap(), 333);
        assert_eq!(plan.frame_count(FrameRate::Fps60).unwrap(), 666);
        assert_eq!(plan.sample_count(), 532_800);
        assert_eq!(plan.audio().total_frames(), 532_800);
        assert_eq!(
            plan.segments()
                .iter()
                .map(|segment| segment.id)
                .collect::<Vec<_>>(),
            ids
        );
        for (time, index) in [(r(10, 1), 1usize), (r(11, 1), 2)] {
            let located = plan.locate(&time).unwrap();
            assert_eq!(located.index, index);
            assert_eq!(located.source_time, r(0, 1));
        }
        for (frame, rate, index) in [
            (300u64, FrameRate::Fps30, 1usize),
            (330, FrameRate::Fps30, 2),
            (600, FrameRate::Fps60, 1),
            (660, FrameRate::Fps60, 2),
        ] {
            let located = plan.locate_frame(frame, rate).unwrap();
            assert_eq!(located.index, index);
            assert_eq!(located.source_time, r(0, 1));
        }
        assert!(plan.locate(&r(111, 10)).is_none());
        assert!(plan.locate_frame(333, FrameRate::Fps30).is_none());
        assert!(plan.locate_frame(666, FrameRate::Fps60).is_none());

        let canvas = Canvas::export(2, 2).unwrap();
        for (rate, expected_frames) in [(FrameRate::Fps30, 333u64), (FrameRate::Fps60, 666u64)] {
            for frame in 0..expected_frames {
                let located = plan.locate_frame(frame, rate).unwrap();
                let source_id = located.segment.source.id();
                let source_time = located.source_time.clone();
                let rendered = plan
                    .render_frame(&mut fake, frame, rate, canvas)
                    .unwrap()
                    .unwrap();
                let (request_id, request_time) = fake.frame_requests.last().unwrap();
                assert_eq!(*request_id, source_id);
                assert_eq!(request_time, &source_time);
                assert_eq!(rendered.frame.width, 2);
                assert_eq!(rendered.frame.height, 2);
                assert_eq!(rendered.frame.bgra.len(), 2 * 2 * 4);
            }
            assert!(plan
                .render_frame(&mut fake, expected_frames, rate, canvas)
                .unwrap()
                .is_none());
            assert!(plan
                .render_export_frame(&mut fake, expected_frames, rate, canvas)
                .unwrap()
                .is_none());
        }

        let before = fake.frame_requests.len();
        let right_join = plan
            .render_frame(&mut fake, 300, FrameRate::Fps30, canvas)
            .unwrap()
            .unwrap();
        assert_eq!(fake.frame_requests.len(), before + 1);
        assert_eq!(
            fake.frame_requests.last().unwrap().0,
            plan.segments()[1].source.id()
        );
        assert_eq!(right_join.frame.bgra[0], 2);
        let third_join = plan
            .render_export_frame(&mut fake, 660, FrameRate::Fps60, canvas)
            .unwrap()
            .unwrap();
        assert_eq!(third_join.frame.bgra[0], 3);
        assert_eq!(
            plan.locate_frame(665, FrameRate::Fps60)
                .unwrap()
                .source_time,
            r(5, 6)
        );
        let last = plan
            .render_frame(&mut fake, 665, FrameRate::Fps60, canvas)
            .unwrap()
            .unwrap();
        assert_eq!(last.frame.bgra[0], 3);

        let mut block = Vec::new();
        let mut cursor = 0u64;
        let mut total_pcm = 0u64;
        fake.pcm_requests.clear();
        loop {
            let frames = plan
                .render_audio_block(&mut fake, cursor, &mut block)
                .unwrap();
            if frames == 0 {
                assert!(block.is_empty());
                break;
            }
            assert!(frames <= 1024);
            assert_eq!(block.len(), frames * 2);
            assert!(block.iter().all(|sample| sample.is_finite()));
            assert!(block.iter().any(|sample| *sample != 0.0));
            total_pcm += frames as u64;
            cursor += frames as u64;
        }
        assert_eq!(total_pcm, 532_800);
        assert_eq!(cursor, 532_800);
        let requested_ids: std::collections::BTreeSet<SourceId> =
            fake.pcm_requests.iter().map(|request| request.0).collect();
        assert_eq!(requested_ids.len(), 3);
        for segment in plan.segments() {
            assert!(requested_ids.contains(&segment.source.id()));
        }
        let max_window = fake
            .pcm_requests
            .iter()
            .map(|request| request.2)
            .max()
            .unwrap();
        assert!(max_window > 10_000, "10× 源窗口被截断：{max_window}");
        let second_source_id = plan.segments()[1].source.id();
        assert!(fake
            .pcm_requests
            .iter()
            .any(|request| request.0 == second_source_id && request.1 == 0));
        let third_source_id = plan.segments()[2].source.id();
        assert!(fake
            .pcm_requests
            .iter()
            .any(|request| request.0 == third_source_id && request.1 == 0));
        assert_eq!(532_800 / 1024, 520);
        assert_eq!(532_800 % 1024, 320);
    }

    #[test]
    fn audio_errors_propagate_and_clear_outputs() {
        let source = cfr("坏音轨.mp4", 1);
        let mut fake = FakeSource::default();
        let mut spec = FakeSpec::video(1, &[0], 1_000_000).pcm(48_000);
        spec.pcm_error = Some(MediaError::Corrupt("模拟 PCM 解码失败".to_string()));
        fake.insert(&source, spec);
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        let plan = RenderPlan::new(&timeline).unwrap();
        let mut out = vec![7.0f32; 16];
        let error = plan.render_audio_block(&mut fake, 0, &mut out).unwrap_err();
        match &error {
            RenderError::Audio(AudioError::SourceRead {
                source_id,
                start_frame,
                message,
            }) => {
                assert_eq!(*source_id, plan.segments()[0].source.id());
                assert_eq!(*start_frame, 0);
                assert!(message.contains("模拟 PCM 解码失败"));
            }
            other => panic!("应返回 SourceRead，实际：{other:?}"),
        }
        assert!(out.is_empty());
        let error = plan
            .audio()
            .render_range(&mut fake, 0, 1025, &mut out)
            .unwrap_err();
        assert_eq!(
            error,
            AudioError::ChunkTooLarge {
                frames: 1025,
                max_frames: 1024,
            }
        );
        assert!(out.is_empty());
        let mut ok_fake = FakeSource::default();
        ok_fake.insert(
            &plan.segments()[0].source,
            FakeSpec::video(2, &[0], 1_000_000).pcm(48_000),
        );
        let mut pcm = vec![3.0f32; 4];
        let frames = plan
            .render_audio_block(&mut ok_fake, 47_000, &mut pcm)
            .unwrap();
        assert_eq!(frames, 1000);
        assert_eq!(pcm.len(), 2000);
        let frames = plan
            .render_audio_block(&mut ok_fake, 48_000, &mut pcm)
            .unwrap();
        assert_eq!(frames, 0);
        assert!(pcm.is_empty());
    }

    #[test]
    fn plan_construction_rejects_unrepresentable_clocks() {
        let source = Source::cfr("超长.mp4", r(i128::MAX, 1), FrameRate::Fps30).unwrap();
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(i128::MAX, 1), r(1, 1))
            .unwrap();
        let error = RenderPlan::new(&timeline).unwrap_err();
        assert_eq!(error, RenderError::Timeline(TimelineError::ClockOverflow));
        assert!(error.to_string().contains("渲染计划时间轴非法"));
    }
}
