//! 灵键快速剪辑 P9：正式播放预览（后台解码、事件驱动音频同步、代次隔离与有界资源）。
//! 作者：yangyang
//!
//! 口径：
//! - 预览只读取冻结的 `RenderPlan` 与共享只读 `AssetTable`；编辑后通过 `update_timeline`
//!   一次性重建计划，绝不按帧重建计划。播放使用独立 `AssetSession`（视频与音频预解码各一条
//!   有界 LRU 会话），与导出会话互不共享解码器或运行状态，且不修改 `export` 任何行为。
//! - 画面经 `RenderPlan::render_time` 走与正式导出相同的马赛克→裁剪→缩放补边管线；画布按
//!   窗口预览区宽高比等比适配配置上限（宽/高/总像素有界），窗口缩放只更新有界画布。
//! - 定位、编辑、窗口缩放都会递增代次并清空旧画面；快速拖轴只保留最新目标，后台正在渲染
//!   的旧代次结果、迟到展示帧与旧音频令牌块按代次/令牌丢弃。暂停与继续保存精确播放位置；
//!   逐帧按配置帧率步进。
//! - 有音频输出时播放进度只取 `PlaybackAudio` 报告的设备实际播放位置（绝对 48 kHz 样本，
//!   且代次/令牌必须匹配当前锚点）；无音频输出/无音轨（`audio_enabled = false` 或设备不可用）
//!   时改取单调时钟推进。UI 定时器不参与推进播放位置；后台仅在帧边界条件变量等待。
//! - 预解码队列块数与单块帧数固定有界，设备回调只消费队列不读源；全片 EOF 与源首帧前空档
//!   （`PreviewDisplay::Eof` / `BeforeFirstFrame`）严格区分，真实解码/效果/音频错误清空画面、
//!   停止播放并保留错误上报，直到下一次显式命令重试。
//! - `stop` 只做非阻塞停止信号；`Drop`/`close` 才 join 线程并释放句柄。
//!
//! 独立验证 harness 在临时目录引用本目录真实源码：宿主用模拟解码器/时钟/音频设备测试
//! 暂停续播、快速定位与旧回调隔离、缩放、EOF/首帧前空档、错误清理与资源上界；Win64 GNU
//! 交叉编译核验生产 WASAPI 适配层 `-D warnings` 普通与测试联编。真实 WASAPI 设备事件、
//! 设备时钟与 1809/22H2 实机表现需 Windows 实机复验。

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(windows)]
use super::assets::SystemMediaOpener;
#[cfg(test)]
use super::reader::VideoFrameTiming;
use super::{
    assets::{AssetError, AssetSession, AssetTable, MediaOpener, DEFAULT_MAX_ACTIVE_DECODERS},
    audio::{CHANNELS, STREAM_BLOCK_FRAMES},
    effects::{Canvas, FrameLayout},
    playback_audio::{
        AudioBlock, AudioClockPosition, AudioEnqueue, PlaybackAudio, PlaybackAudioError,
        DEFAULT_QUEUE_BLOCKS, MAX_QUEUE_BLOCKS,
    },
    reader::BgraFrame,
    render::{RenderError, RenderPlan},
    timeline::{FrameRate, Rational, Timeline, TimelineError, SAMPLE_RATE},
};

// ── 公开配置、错误与快照 ────────────────────────────────────────────────────

pub const DEFAULT_MAX_PREVIEW_WIDTH: u32 = 1280;
pub const DEFAULT_MAX_PREVIEW_HEIGHT: u32 = 720;
pub const DEFAULT_MAX_PREVIEW_PIXELS: u64 =
    DEFAULT_MAX_PREVIEW_WIDTH as u64 * DEFAULT_MAX_PREVIEW_HEIGHT as u64;
/// 单个预览画布硬上限（3840 × 2160，BGRA 约 33 MB），配置越界直接拒绝。
pub const MAX_PREVIEW_DIMENSION: u32 = 3840;
pub const MAX_PREVIEW_PIXELS: u64 = 3840 * 2160;
pub const MAX_ACTIVE_DECODER_LIMIT: usize = 8;
const MAX_FRAME_WAIT: Duration = Duration::from_millis(50);
const INITIAL_ASSET_VERSION: u64 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreviewConfig {
    pub fps: FrameRate,
    pub max_width: u32,
    pub max_height: u32,
    pub max_pixels: u64,
    pub max_active_decoders: usize,
    pub audio_queue_blocks: usize,
    pub audio_enabled: bool,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            fps: FrameRate::Fps30,
            max_width: DEFAULT_MAX_PREVIEW_WIDTH,
            max_height: DEFAULT_MAX_PREVIEW_HEIGHT,
            max_pixels: DEFAULT_MAX_PREVIEW_PIXELS,
            max_active_decoders: DEFAULT_MAX_ACTIVE_DECODERS,
            audio_queue_blocks: DEFAULT_QUEUE_BLOCKS,
            audio_enabled: true,
        }
    }
}

impl PreviewConfig {
    fn validate(&self) -> Result<(), PreviewError> {
        if self.max_width == 0 || self.max_height == 0 {
            return Err(PreviewError::InvalidConfig(
                "预览最大宽高必须大于 0".to_string(),
            ));
        }
        if self.max_width > MAX_PREVIEW_DIMENSION || self.max_height > MAX_PREVIEW_DIMENSION {
            return Err(PreviewError::InvalidConfig(format!(
                "预览最大宽高 {}/{} 超过上限 {MAX_PREVIEW_DIMENSION}",
                self.max_width, self.max_height
            )));
        }
        if self.max_pixels == 0 || self.max_pixels > MAX_PREVIEW_PIXELS {
            return Err(PreviewError::InvalidConfig(format!(
                "预览最大像素 {} 必须在 1..={MAX_PREVIEW_PIXELS} 之间",
                self.max_pixels
            )));
        }
        if self.max_active_decoders == 0 || self.max_active_decoders > MAX_ACTIVE_DECODER_LIMIT {
            return Err(PreviewError::InvalidConfig(format!(
                "预览解码器上限 {} 必须在 1..={MAX_ACTIVE_DECODER_LIMIT} 之间",
                self.max_active_decoders
            )));
        }
        if self.audio_queue_blocks == 0 || self.audio_queue_blocks > MAX_QUEUE_BLOCKS {
            return Err(PreviewError::InvalidConfig(format!(
                "预解码队列块数 {} 必须在 1..={MAX_QUEUE_BLOCKS} 之间",
                self.audio_queue_blocks
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreviewError {
    Render(RenderError),
    Asset(AssetError),
    Audio(PlaybackAudioError),
    Timeline(TimelineError),
    InvalidConfig(String),
    InvalidViewport(String),
    Stopped,
    Thread(String),
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render(error) => write!(f, "预览渲染失败：{error}"),
            Self::Asset(error) => write!(f, "预览素材失败：{error}"),
            Self::Audio(error) => write!(f, "预览音频失败：{error}"),
            Self::Timeline(error) => write!(f, "预览时钟非法：{error}"),
            Self::InvalidConfig(message) => write!(f, "预览配置非法：{message}"),
            Self::InvalidViewport(message) => write!(f, "预览窗口尺寸非法：{message}"),
            Self::Stopped => write!(f, "预览已停止"),
            Self::Thread(message) => write!(f, "预览线程失败：{message}"),
        }
    }
}

impl std::error::Error for PreviewError {}

impl From<RenderError> for PreviewError {
    fn from(value: RenderError) -> Self {
        Self::Render(value)
    }
}

impl From<AssetError> for PreviewError {
    fn from(value: AssetError) -> Self {
        Self::Asset(value)
    }
}

impl From<PlaybackAudioError> for PreviewError {
    fn from(value: PlaybackAudioError) -> Self {
        Self::Audio(value)
    }
}

impl From<TimelineError> for PreviewError {
    fn from(value: TimelineError) -> Self {
        Self::Timeline(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewState {
    Paused,
    Playing,
    Error,
    Stopped,
}

/// 预览画面/空档状态：首帧前空档与 EOF 分开，错误与停止统一清画面。
#[derive(Clone, Debug)]
pub enum PreviewDisplay {
    Cleared,
    Frame(Arc<PreviewFrame>),
    BeforeFirstFrame {
        #[cfg(test)]
        first_pts_100ns: Option<i64>,
    },
    Eof {},
}

/// 有界画布上的正式预览画面，携带生成它时的绝对输出时刻与真实 100 ns 源时钟。
#[derive(Debug)]
pub struct PreviewFrame {
    #[cfg(test)]
    pub generation: u64,
    #[cfg(test)]
    pub output_time: Rational,
    #[cfg(test)]
    pub canvas: Canvas,
    pub frame: BgraFrame,
    pub layout: FrameLayout,
    #[cfg(test)]
    pub source_timing: VideoFrameTiming,
}

#[derive(Clone, Debug)]
pub struct PreviewSnapshot {
    pub state: PreviewState,
    #[cfg(test)]
    pub generation: u64,
    pub position: Rational,
    #[cfg(test)]
    pub canvas: Canvas,
    pub display: PreviewDisplay,
    pub error: Option<PreviewError>,
    /// 当前是否由真实音频设备时钟驱动；false 时由单调时钟驱动。
    #[cfg(test)]
    pub audio_active: bool,
}

/// 单调时钟抽象；生产用 `Instant`，宿主测试注入可手动推进的模拟时钟。
pub trait MonotonicClock: Send + Sync {
    fn now_nanos(&self) -> u64;
}

#[derive(Debug)]
pub struct SystemMonotonicClock {
    origin: Instant,
}

impl SystemMonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock for SystemMonotonicClock {
    fn now_nanos(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

// ── 内部状态与时钟换算 ──────────────────────────────────────────────────────

type NotifyFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct MonoAnchor {
    clock_nanos: u64,
    position: Rational,
}

#[derive(Clone, Copy)]
struct AudioAnchor {
    generation: u64,
    token: u64,
}

struct Inner {
    plan: Arc<RenderPlan>,
    table: Arc<AssetTable>,
    asset_version: u64,
    total: Rational,
    sample_count: u64,
    frame_count: u64,
    generation: u64,
    play_token: u64,
    canvas: Canvas,
    options: PreviewConfig,
    playing: bool,
    position: Rational,
    monotonic_anchor: Option<MonoAnchor>,
    audio_anchor: Option<AudioAnchor>,
    audio_start_sample: u64,
    last_audio_sample: u64,
    audio_available: bool,
    display: PreviewDisplay,
    render_dirty: bool,
    stop: bool,
    error: Option<PreviewError>,
    notify: Option<NotifyFn>,
}

struct Shared {
    state: Mutex<Inner>,
    cv: Condvar,
    clock: Arc<dyn MonotonicClock>,
    audio: Option<Arc<dyn PlaybackAudio>>,
}

impl Shared {
    /// 在已持状态锁的前提下原子记录失败、清空画面并暂停旧播放；调用方负责锁外 notify_all/回调。
    fn fail_locked(&self, inner: &mut Inner, error: PreviewError) -> Option<NotifyFn> {
        if inner.stop {
            return None;
        }
        if inner.error.is_none() {
            inner.error = Some(error);
        }
        inner.playing = false;
        inner.render_dirty = false;
        inner.display = PreviewDisplay::Cleared;
        inner.audio_anchor = None;
        inner.monotonic_anchor = None;
        inner.play_token = inner.play_token.wrapping_add(1);
        if inner.audio_available {
            if let Some(audio) = &self.audio {
                let _ = audio.pause();
            }
        }
        inner.notify.clone()
    }

    /// 在状态锁内原子完成“判代 + 失败状态更新 + 暂停旧音频”；锁外只发通知。
    fn fail_if(&self, error: PreviewError, is_current: impl FnOnce(&Inner) -> bool) -> bool {
        let notify = {
            let mut inner = self.state.lock().unwrap();
            if inner.stop || !is_current(&inner) {
                return false;
            }
            self.fail_locked(&mut inner, error)
        };
        self.cv.notify_all();
        if let Some(notify) = notify {
            notify();
        }
        true
    }

    fn stop(&self) {
        let (audio, notify) = {
            let mut inner = self.state.lock().unwrap();
            if inner.stop {
                return;
            }
            inner.stop = true;
            inner.playing = false;
            inner.render_dirty = false;
            inner.display = PreviewDisplay::Cleared;
            inner.audio_anchor = None;
            inner.monotonic_anchor = None;
            inner.play_token = inner.play_token.wrapping_add(1);
            let audio = self.audio.clone();
            let notify = inner.notify.clone();
            (audio, notify)
        };
        self.cv.notify_all();
        if let Some(audio) = audio {
            audio.stop();
        }
        if let Some(notify) = notify {
            notify();
        }
    }
}

fn clamp_time(time: &Rational, total: &Rational) -> Rational {
    if *time < Rational::zero() {
        Rational::zero()
    } else if *time > *total {
        total.clone()
    } else {
        time.clone()
    }
}

fn time_to_sample(time: &Rational) -> Result<u64, PreviewError> {
    let scaled = time.checked_mul(&Rational::from_u64(u64::from(SAMPLE_RATE)))?;
    scaled
        .floor_u64()
        .ok_or(PreviewError::Timeline(TimelineError::ClockOverflow))
}

fn frame_index_at(time: &Rational, rate: FrameRate) -> Result<u64, PreviewError> {
    let scaled = time.checked_mul(&Rational::from_u64(u64::from(rate.fps())))?;
    scaled
        .floor_u64()
        .ok_or(PreviewError::Timeline(TimelineError::ClockOverflow))
}

fn compute_position_locked(inner: &mut Inner, shared: &Shared) -> Result<Rational, PreviewError> {
    if !inner.playing {
        return Ok(inner.position.clone());
    }
    let position = if inner.audio_available {
        let anchor = inner
            .audio_anchor
            .ok_or_else(|| PreviewError::Thread("播放中缺少音频锚点".to_string()))?;
        let audio = shared
            .audio
            .as_ref()
            .ok_or_else(|| PreviewError::Thread("播放中缺少音频输出".to_string()))?;
        if let Some(error) = audio.poll_error() {
            return Err(PreviewError::Audio(error));
        }
        let sample = match audio.position()? {
            Some(AudioClockPosition {
                generation,
                token,
                sample,
            }) if generation == inner.generation
                && anchor.generation == inner.generation
                && token == anchor.token =>
            {
                sample
            }
            // 旧代次/旧令牌回调或设备尚未发布新锚点：沿用本次锚点已接受的位置，绝不回跳。
            _ => inner.last_audio_sample,
        };
        inner.last_audio_sample = sample;
        Timeline::sample_time(sample)
    } else {
        let anchor = inner
            .monotonic_anchor
            .as_ref()
            .ok_or_else(|| PreviewError::Thread("播放中缺少单调时钟锚点".to_string()))?;
        let elapsed_nanos = shared.clock.now_nanos().saturating_sub(anchor.clock_nanos);
        let elapsed = Rational::new(elapsed_nanos as i128, 1_000_000_000)?;
        anchor.position.checked_add(&elapsed)?
    };
    Ok(clamp_time(&position, &inner.total))
}

/// 窗口预览区尺寸按宽高比等比缩放到配置上限（宽/高/总像素）内的有界画布。
fn compute_bounded_canvas(
    view_width: u32,
    view_height: u32,
    config: &PreviewConfig,
) -> Result<Canvas, PreviewError> {
    if view_width == 0 || view_height == 0 {
        return Err(PreviewError::InvalidViewport(format!(
            "预览区尺寸 {view_width}x{view_height} 必须为正"
        )));
    }
    let max_w = u128::from(config.max_width);
    let max_h = u128::from(config.max_height);
    let max_px = u128::from(config.max_pixels);
    let w = u128::from(view_width);
    let h = u128::from(view_height);
    let (mut cw, mut ch) = if w <= max_w && h <= max_h {
        (w, h)
    } else if w * max_h >= h * max_w {
        let width = max_w;
        let height = ((h * max_w + w / 2) / w).max(1).min(max_h);
        (width, height)
    } else {
        let height = max_h;
        let width = ((w * max_h + h / 2) / h).max(1).min(max_w);
        (width, height)
    };
    if cw * ch > max_px {
        let scale = ((max_px as f64) / ((cw * ch) as f64)).sqrt();
        cw = ((cw as f64 * scale).floor() as u128).max(1).min(max_w);
        ch = ((ch as f64 * scale).floor() as u128).max(1).min(max_h);
        while cw * ch > max_px {
            if cw >= ch {
                cw -= 1;
            } else {
                ch -= 1;
            }
        }
    }
    let width = u32::try_from(cw)
        .map_err(|_| PreviewError::InvalidViewport(format!("预览画布宽 {cw} 超出 u32 范围")))?;
    let height = u32::try_from(ch)
        .map_err(|_| PreviewError::InvalidViewport(format!("预览画布高 {ch} 超出 u32 范围")))?;
    Canvas::new(width, height).map_err(|error| PreviewError::Render(RenderError::Effect(error)))
}

// ── 后台视频与音频预解码线程 ────────────────────────────────────────────────

struct PausedJob {
    generation: u64,
    token: u64,
    position: Rational,
    canvas: Canvas,
    plan: Arc<RenderPlan>,
    asset_version: u64,
    table: Arc<AssetTable>,
}

struct PlayJob {
    generation: u64,
    token: u64,
    position: Rational,
    frame_index: u64,
    fps: FrameRate,
    canvas: Canvas,
    plan: Arc<RenderPlan>,
    asset_version: u64,
    table: Arc<AssetTable>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PlayKey {
    generation: u64,
    token: u64,
    frame_index: u64,
}

/// 在状态锁内原子完成 EOF 状态更新并暂停旧音频；锁外只发通知。
fn mark_eof_locked(inner: &mut Inner, audio: &Option<Arc<dyn PlaybackAudio>>) -> Option<NotifyFn> {
    inner.playing = false;
    inner.position = inner.total.clone();
    inner.display = PreviewDisplay::Eof {};
    inner.audio_anchor = None;
    inner.monotonic_anchor = None;
    inner.render_dirty = false;
    inner.play_token = inner.play_token.wrapping_add(1);
    if inner.audio_available {
        if let Some(audio) = audio {
            let _ = audio.pause();
        }
    }
    inner.notify.clone()
}

fn finish_eof(shared: &Shared, notify: Option<NotifyFn>) {
    shared.cv.notify_all();
    if let Some(notify) = notify {
        notify();
    }
}

enum VideoJob {
    Paused(PausedJob),
    Playing(PlayJob),
}

fn switch_asset_session<O>(
    session: &mut AssetSession<O>,
    session_version: &mut u64,
    job_version: u64,
    table: &Arc<AssetTable>,
    opener: &O,
    max_active_decoders: usize,
) -> Result<(), PreviewError>
where
    O: MediaOpener + Clone,
{
    if *session_version == job_version {
        return Ok(());
    }
    let next = AssetSession::with_opener_and_limit(
        Arc::clone(table),
        opener.clone(),
        max_active_decoders,
    )?;
    *session = next;
    *session_version = job_version;
    Ok(())
}

fn video_worker<O>(
    shared: Arc<Shared>,
    mut session: AssetSession<O>,
    opener: O,
    max_active_decoders: usize,
) where
    O: MediaOpener + Clone + Send + 'static,
    O::Reader: Send + 'static,
{
    let mut last_play: Option<PlayKey> = None;
    let mut session_version = INITIAL_ASSET_VERSION;
    'outer: loop {
        let job = {
            let mut inner = shared.state.lock().unwrap();
            loop {
                if inner.stop {
                    return;
                }
                if inner.error.is_some() {
                    inner = shared.cv.wait(inner).unwrap();
                    continue;
                }
                if !inner.playing {
                    if inner.render_dirty {
                        inner.render_dirty = false;
                        break VideoJob::Paused(PausedJob {
                            generation: inner.generation,
                            token: inner.play_token,
                            position: inner.position.clone(),
                            canvas: inner.canvas,
                            plan: Arc::clone(&inner.plan),
                            asset_version: inner.asset_version,
                            table: Arc::clone(&inner.table),
                        });
                    }
                    inner = shared.cv.wait(inner).unwrap();
                    continue;
                }
                let position = match compute_position_locked(&mut inner, &shared) {
                    Ok(position) => position,
                    Err(error) => {
                        let generation = inner.generation;
                        let token = inner.play_token;
                        drop(inner);
                        shared.fail_if(error, |current| {
                            !current.stop
                                && current.playing
                                && current.error.is_none()
                                && current.generation == generation
                                && current.play_token == token
                        });
                        continue 'outer;
                    }
                };
                if position >= inner.total {
                    let notify = mark_eof_locked(&mut inner, &shared.audio);
                    drop(inner);
                    finish_eof(&shared, notify);
                    last_play = None;
                    continue 'outer;
                }
                let fps = inner.options.fps;
                let frame_index = match frame_index_at(&position, fps) {
                    Ok(index) => index,
                    Err(error) => {
                        let generation = inner.generation;
                        let token = inner.play_token;
                        drop(inner);
                        shared.fail_if(error, |current| {
                            !current.stop
                                && current.playing
                                && current.error.is_none()
                                && current.generation == generation
                                && current.play_token == token
                        });
                        continue 'outer;
                    }
                };
                let key = PlayKey {
                    generation: inner.generation,
                    token: inner.play_token,
                    frame_index,
                };
                if last_play == Some(key) {
                    let next_time = Timeline::frame_time(frame_index.saturating_add(1), fps);
                    let wait_secs = next_time
                        .checked_sub(&position)
                        .map(|delta| delta.as_f64())
                        .unwrap_or(0.0);
                    let wait =
                        Duration::from_secs_f64(wait_secs.clamp(0.001, 0.05)).min(MAX_FRAME_WAIT);
                    let _ = shared.cv.wait_timeout(inner, wait).unwrap();
                    continue 'outer;
                }
                break VideoJob::Playing(PlayJob {
                    generation: inner.generation,
                    token: inner.play_token,
                    position,
                    frame_index,
                    fps,
                    canvas: inner.canvas,
                    plan: Arc::clone(&inner.plan),
                    asset_version: inner.asset_version,
                    table: Arc::clone(&inner.table),
                });
            }
        };
        match job {
            VideoJob::Paused(job) => {
                if let Err(error) = switch_asset_session(
                    &mut session,
                    &mut session_version,
                    job.asset_version,
                    &job.table,
                    &opener,
                    max_active_decoders,
                ) {
                    shared.fail_if(error, |inner| {
                        !inner.stop
                            && !inner.playing
                            && inner.error.is_none()
                            && inner.generation == job.generation
                            && inner.play_token == job.token
                            && inner.position == job.position
                    });
                    continue;
                }
                handle_paused_job(&shared, &mut session, job);
            }
            VideoJob::Playing(job) => {
                if let Err(error) = switch_asset_session(
                    &mut session,
                    &mut session_version,
                    job.asset_version,
                    &job.table,
                    &opener,
                    max_active_decoders,
                ) {
                    shared.fail_if(error, |inner| {
                        inner.playing
                            && inner.error.is_none()
                            && !inner.stop
                            && inner.generation == job.generation
                            && inner.play_token == job.token
                    });
                    continue;
                }
                handle_play_job(&shared, &mut session, job, &mut last_play);
            }
        }
    }
}

fn handle_paused_job<O>(shared: &Arc<Shared>, session: &mut AssetSession<O>, job: PausedJob)
where
    O: MediaOpener,
{
    let result = job.plan.render_time(session, &job.position, job.canvas);
    let is_current = |inner: &Inner| {
        !inner.stop
            && !inner.playing
            && inner.error.is_none()
            && inner.generation == job.generation
            && inner.play_token == job.token
            && inner.position == job.position
    };
    match result {
        Ok(Some(rendered)) => {
            let notify = {
                let mut inner = shared.state.lock().unwrap();
                if is_current(&inner) {
                    inner.display = PreviewDisplay::Frame(Arc::new(PreviewFrame {
                        #[cfg(test)]
                        generation: job.generation,
                        #[cfg(test)]
                        output_time: job.position.clone(),
                        #[cfg(test)]
                        canvas: job.canvas,
                        frame: rendered.frame,
                        layout: rendered.layout,
                        #[cfg(test)]
                        source_timing: rendered.source_timing,
                    }));
                    inner.notify.clone()
                } else {
                    None
                }
            };
            if let Some(notify) = notify {
                notify();
            }
        }
        Ok(None) => {
            let notify = {
                let mut inner = shared.state.lock().unwrap();
                if is_current(&inner) {
                    inner.display = PreviewDisplay::Eof {};
                    inner.notify.clone()
                } else {
                    None
                }
            };
            if let Some(notify) = notify {
                notify();
            }
        }
        Err(RenderError::BeforeFirstFrame {
            #[cfg(test)]
            first_pts_100ns,
            ..
        }) => {
            let notify = {
                let mut inner = shared.state.lock().unwrap();
                if is_current(&inner) {
                    inner.display = PreviewDisplay::BeforeFirstFrame {
                        #[cfg(test)]
                        first_pts_100ns,
                    };
                    inner.notify.clone()
                } else {
                    None
                }
            };
            if let Some(notify) = notify {
                notify();
            }
        }
        Err(error) => {
            shared.fail_if(PreviewError::Render(error), |inner| is_current(inner));
        }
    }
}

fn handle_play_job<O>(
    shared: &Arc<Shared>,
    session: &mut AssetSession<O>,
    job: PlayJob,
    last_play: &mut Option<PlayKey>,
) where
    O: MediaOpener,
{
    let result = job.plan.render_time(session, &job.position, job.canvas);
    let same_play = |inner: &Inner| {
        inner.playing
            && inner.error.is_none()
            && !inner.stop
            && inner.generation == job.generation
            && inner.play_token == job.token
    };
    match result {
        Ok(Some(rendered)) => {
            let mut publish_notify: Option<NotifyFn> = None;
            let mut published = false;
            let mut fail_error: Option<PreviewError> = None;
            let mut eof_notify: Option<Option<NotifyFn>> = None;
            let mut skipped_late = false;
            {
                let mut inner = shared.state.lock().unwrap();
                if inner.stop {
                    return;
                }
                if same_play(&inner) {
                    match compute_position_locked(&mut inner, shared) {
                        Ok(now_position) => {
                            if now_position >= inner.total {
                                eof_notify = Some(mark_eof_locked(&mut inner, &shared.audio));
                            } else {
                                match frame_index_at(&now_position, job.fps) {
                                    Ok(now_frame) if now_frame > job.frame_index => {
                                        skipped_late = true;
                                    }
                                    Ok(_) => {
                                        inner.display =
                                            PreviewDisplay::Frame(Arc::new(PreviewFrame {
                                                #[cfg(test)]
                                                generation: job.generation,
                                                #[cfg(test)]
                                                output_time: job.position.clone(),
                                                #[cfg(test)]
                                                canvas: job.canvas,
                                                frame: rendered.frame,
                                                layout: rendered.layout,
                                                #[cfg(test)]
                                                source_timing: rendered.source_timing,
                                            }));
                                        publish_notify = inner.notify.clone();
                                        published = true;
                                    }
                                    Err(error) => fail_error = Some(error),
                                }
                            }
                        }
                        Err(error) => fail_error = Some(error),
                    }
                }
            }
            if let Some(error) = fail_error {
                shared.fail_if(error, |inner| same_play(inner));
                return;
            }
            if let Some(notify) = eof_notify {
                *last_play = None;
                finish_eof(shared, notify);
                return;
            }
            if skipped_late {
                *last_play = None;
                return;
            }
            if published {
                *last_play = Some(PlayKey {
                    generation: job.generation,
                    token: job.token,
                    frame_index: job.frame_index,
                });
                if let Some(notify) = publish_notify {
                    notify();
                }
            }
        }
        Ok(None) => {
            let notify = {
                let mut inner = shared.state.lock().unwrap();
                if inner.stop || !same_play(&inner) {
                    None
                } else {
                    Some(mark_eof_locked(&mut inner, &shared.audio))
                }
            };
            if let Some(notify) = notify {
                *last_play = None;
                finish_eof(shared, notify);
            }
        }
        Err(RenderError::BeforeFirstFrame {
            #[cfg(test)]
            first_pts_100ns,
            ..
        }) => {
            let mut publish_notify: Option<NotifyFn> = None;
            let mut published = false;
            let mut skipped_late = false;
            let mut fail_error: Option<PreviewError> = None;
            {
                let mut inner = shared.state.lock().unwrap();
                if inner.stop {
                    return;
                }
                if same_play(&inner) {
                    match compute_position_locked(&mut inner, shared) {
                        Ok(now_position) => {
                            if now_position >= inner.total {
                                skipped_late = true;
                            } else {
                                match frame_index_at(&now_position, job.fps) {
                                    Ok(now_frame) if now_frame > job.frame_index => {
                                        skipped_late = true;
                                    }
                                    Ok(_) => {
                                        inner.display = PreviewDisplay::BeforeFirstFrame {
                                            #[cfg(test)]
                                            first_pts_100ns,
                                        };
                                        publish_notify = inner.notify.clone();
                                        published = true;
                                    }
                                    Err(error) => fail_error = Some(error),
                                }
                            }
                        }
                        Err(error) => fail_error = Some(error),
                    }
                }
            }
            if let Some(error) = fail_error {
                shared.fail_if(error, |inner| same_play(inner));
                return;
            }
            if skipped_late {
                *last_play = None;
                return;
            }
            if published {
                *last_play = Some(PlayKey {
                    generation: job.generation,
                    token: job.token,
                    frame_index: job.frame_index,
                });
                if let Some(notify) = publish_notify {
                    notify();
                }
            }
        }
        Err(error) => {
            if shared.fail_if(PreviewError::Render(error), |inner| same_play(inner)) {
                *last_play = None;
            }
        }
    }
}

fn audio_decode_worker<O>(
    shared: Arc<Shared>,
    mut session: AssetSession<O>,
    opener: O,
    max_active_decoders: usize,
) where
    O: MediaOpener + Clone + Send + 'static,
    O::Reader: Send + 'static,
{
    let mut out: Vec<f32> = Vec::with_capacity(STREAM_BLOCK_FRAMES * CHANNELS);
    let mut anchor: Option<(u64, u64)> = None;
    let mut next_sample = 0u64;
    let mut eof_anchor: Option<(u64, u64)> = None;
    let mut session_version = INITIAL_ASSET_VERSION;
    loop {
        let (generation, token, plan, audio, asset_version, table) = {
            let mut inner = shared.state.lock().unwrap();
            while !inner.stop
                && (inner.error.is_some()
                    || !inner.playing
                    || !inner.audio_available
                    || shared.audio.is_none())
            {
                inner = shared.cv.wait(inner).unwrap();
            }
            if inner.stop {
                return;
            }
            let key = (inner.generation, inner.play_token);
            if anchor != Some(key) {
                anchor = Some(key);
                next_sample = inner.audio_start_sample;
                eof_anchor = None;
            }
            if eof_anchor == Some(key) {
                inner = shared.cv.wait(inner).unwrap();
                continue;
            }
            let plan = Arc::clone(&inner.plan);
            let audio = match shared.audio.clone() {
                Some(audio) => audio,
                None => {
                    inner = shared.cv.wait(inner).unwrap();
                    continue;
                }
            };
            (
                inner.generation,
                inner.play_token,
                plan,
                audio,
                inner.asset_version,
                Arc::clone(&inner.table),
            )
        };
        if session_version != asset_version {
            match AssetSession::with_opener_and_limit(
                Arc::clone(&table),
                opener.clone(),
                max_active_decoders,
            ) {
                Ok(next) => {
                    session = next;
                    session_version = asset_version;
                }
                Err(error) => {
                    shared.fail_if(PreviewError::Asset(error), |inner| {
                        !inner.stop
                            && inner.playing
                            && inner.error.is_none()
                            && inner.generation == generation
                            && inner.play_token == token
                    });
                    anchor = None;
                    continue;
                }
            }
        }
        out.clear();
        let frames = match plan.render_audio_block(&mut session, next_sample, &mut out) {
            Ok(frames) => frames,
            Err(error) => {
                shared.fail_if(PreviewError::Render(error), |inner| {
                    !inner.stop
                        && inner.playing
                        && inner.error.is_none()
                        && inner.generation == generation
                        && inner.play_token == token
                });
                anchor = None;
                continue;
            }
        };
        if frames == 0 {
            audio.finish_stream(generation, token);
            eof_anchor = Some((generation, token));
            continue;
        }
        let block_frames = frames.min(STREAM_BLOCK_FRAMES);
        let pcm = out[..block_frames * CHANNELS].to_vec();
        let block = AudioBlock {
            generation,
            token,
            start_sample: next_sample,
            pcm,
        };
        match audio.enqueue(block) {
            AudioEnqueue::Queued => {
                next_sample = next_sample.saturating_add(block_frames as u64);
            }
            AudioEnqueue::DroppedStale | AudioEnqueue::Invalid => {
                anchor = None;
            }
            AudioEnqueue::Closed => {
                let polled_error = audio.poll_error();
                let error = match polled_error {
                    Some(error) => PreviewError::Audio(error),
                    None => PreviewError::Audio(PlaybackAudioError::Closed(
                        "音频输出已关闭".to_string(),
                    )),
                };
                shared.fail_if(error, |inner| {
                    !inner.stop
                        && inner.playing
                        && inner.error.is_none()
                        && inner.generation == generation
                        && inner.play_token == token
                });
                anchor = None;
            }
        }
    }
}

// ── 对外控制器 ──────────────────────────────────────────────────────────────

pub struct PreviewEngine<O: MediaOpener> {
    shared: Arc<Shared>,
    config: PreviewConfig,
    video_handle: Option<JoinHandle<()>>,
    audio_decode_handle: Option<JoinHandle<()>>,
    marker: PhantomData<O>,
}

#[cfg(windows)]
pub type Preview = PreviewEngine<SystemMediaOpener>;

impl<O> PreviewEngine<O>
where
    O: MediaOpener + Clone + Send + 'static,
    O::Reader: Send + 'static,
{
    /// 可注入读源器、音频输出与单调时钟的构造入口（宿主测试与生产初始化共用）。
    pub fn with_backends(
        table: Arc<super::assets::AssetTable>,
        opener: O,
        timeline: &Timeline,
        view_width: u32,
        view_height: u32,
        config: PreviewConfig,
        audio: Option<Arc<dyn PlaybackAudio>>,
        clock: Arc<dyn MonotonicClock>,
    ) -> Result<Self, PreviewError> {
        config.validate()?;
        let canvas = compute_bounded_canvas(view_width, view_height, &config)?;
        let plan = Arc::new(RenderPlan::new(timeline)?);
        let total = plan.total();
        let sample_count = plan.sample_count();
        let frame_count = plan.frame_count(config.fps)?;
        let audio = if config.audio_enabled { audio } else { None };
        let audio_available = audio.is_some() && config.audio_enabled && sample_count > 0;
        let shared_table = Arc::clone(&table);
        let shared = Arc::new(Shared {
            state: Mutex::new(Inner {
                plan,
                table: shared_table,
                asset_version: INITIAL_ASSET_VERSION,
                total,
                sample_count,
                frame_count,
                generation: 1,
                play_token: 1,
                canvas,
                options: config,
                playing: false,
                position: Rational::zero(),
                monotonic_anchor: None,
                audio_anchor: None,
                audio_start_sample: 0,
                last_audio_sample: 0,
                audio_available,
                display: PreviewDisplay::Cleared,
                render_dirty: true,
                stop: false,
                error: None,
                notify: None,
            }),
            cv: Condvar::new(),
            clock,
            audio,
        });
        let video_session = AssetSession::with_opener_and_limit(
            Arc::clone(&table),
            opener.clone(),
            config.max_active_decoders,
        )?;
        let audio_session = AssetSession::with_opener_and_limit(
            Arc::clone(&table),
            opener.clone(),
            config.max_active_decoders,
        )?;
        let video_opener = opener.clone();
        let audio_opener = opener;
        let video_shared = Arc::clone(&shared);
        let video_handle = thread::Builder::new()
            .name("quick-clip-preview-video".to_string())
            .spawn(move || {
                video_worker(
                    video_shared,
                    video_session,
                    video_opener,
                    config.max_active_decoders,
                )
            })
            .map_err(|error| PreviewError::Thread(format!("创建预览视频线程失败：{error}")))?;
        let audio_decode_handle = if shared.audio.is_some() {
            let audio_shared = Arc::clone(&shared);
            match thread::Builder::new()
                .name("quick-clip-preview-audio".to_string())
                .spawn(move || {
                    audio_decode_worker(
                        audio_shared,
                        audio_session,
                        audio_opener,
                        config.max_active_decoders,
                    )
                }) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    {
                        let mut inner = shared.state.lock().unwrap();
                        inner.stop = true;
                    }
                    shared.cv.notify_all();
                    if let Some(audio) = &shared.audio {
                        audio.stop();
                    }
                    let _ = video_handle.join();
                    return Err(PreviewError::Thread(format!(
                        "创建预览音频线程失败：{error}"
                    )));
                }
            }
        } else {
            None
        };
        Ok(Self {
            shared,
            config,
            video_handle: Some(video_handle),
            audio_decode_handle,
            marker: PhantomData,
        })
    }

    // ── 窗口/状态查询 ──────────────────────────────────────────────────────

    #[cfg(test)]
    pub fn canvas(&self) -> Canvas {
        self.shared.state.lock().unwrap().canvas
    }

    pub fn snapshot(&self) -> PreviewSnapshot {
        let mut inner = self.shared.state.lock().unwrap();
        let state = if inner.stop {
            PreviewState::Stopped
        } else if inner.error.is_some() {
            PreviewState::Error
        } else if inner.playing {
            PreviewState::Playing
        } else {
            PreviewState::Paused
        };
        let position = if inner.playing && !inner.stop && inner.error.is_none() {
            compute_position_locked(&mut inner, &self.shared)
                .unwrap_or_else(|_| inner.position.clone())
        } else {
            inner.position.clone()
        };
        PreviewSnapshot {
            state,
            #[cfg(test)]
            generation: inner.generation,
            position,
            #[cfg(test)]
            canvas: inner.canvas,
            display: inner.display.clone(),
            error: inner.error.clone(),
            #[cfg(test)]
            audio_active: inner.audio_available,
        }
    }

    /// 取走待上报错误（保留画面清空与停止状态，直到下一次显式命令重试）。
    #[cfg(test)]
    pub fn take_error(&self) -> Option<PreviewError> {
        self.shared.state.lock().unwrap().error.take()
    }

    /// 注册画面/状态变化通知；回调在工作线程调用，Win32 侧只应做 PostMessage，不得阻塞。
    pub fn set_notify(&self, callback: Option<Box<dyn Fn() + Send + Sync>>) {
        let previous = {
            let mut inner = self.shared.state.lock().unwrap();
            std::mem::replace(&mut inner.notify, callback.map(Arc::from))
        };
        drop(previous);
    }

    fn notify_after(notify: Option<NotifyFn>) {
        if let Some(notify) = notify {
            notify();
        }
    }

    fn finish_command(
        &self,
        result: Result<Option<NotifyFn>, PreviewError>,
    ) -> Result<(), PreviewError> {
        self.shared.cv.notify_all();
        match result {
            Ok(notify) => {
                Self::notify_after(notify);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    // ── 播放控制 ────────────────────────────────────────────────────────────

    pub fn play(&self) -> Result<(), PreviewError> {
        let result = (|| -> Result<Option<NotifyFn>, PreviewError> {
            let mut inner = self.shared.state.lock().unwrap();
            if inner.stop {
                Err(PreviewError::Stopped)
            } else if inner.playing {
                Ok(None)
            } else {
                inner.error = None;
                if inner.total.is_zero() {
                    inner.position = Rational::zero();
                    inner.display = PreviewDisplay::Eof {};
                    inner.render_dirty = false;
                    let notify = inner.notify.clone();
                    Ok(notify)
                } else {
                    if inner.position >= inner.total {
                        inner.position = Rational::zero();
                    }
                    let position = inner.position.clone();
                    let gen = inner.generation;
                    let token = inner.play_token.wrapping_add(1);
                    let start_sample = if inner.audio_available {
                        match time_to_sample(&position) {
                            Ok(sample) => sample.min(inner.sample_count.saturating_sub(1)),
                            Err(error) => {
                                self.shared.fail_locked(&mut inner, error.clone());
                                return Err(error);
                            }
                        }
                    } else {
                        0
                    };
                    inner.play_token = token;
                    inner.playing = true;
                    inner.render_dirty = false;
                    let start_result = if inner.audio_available {
                        inner.audio_start_sample = start_sample;
                        inner.last_audio_sample = start_sample;
                        inner.audio_anchor = Some(AudioAnchor {
                            generation: gen,
                            token,
                        });
                        inner.monotonic_anchor = None;
                        match &self.shared.audio {
                            Some(audio) => audio
                                .start(gen, token, start_sample)
                                .map_err(PreviewError::Audio),
                            None => Ok(()),
                        }
                    } else {
                        inner.audio_anchor = None;
                        inner.monotonic_anchor = Some(MonoAnchor {
                            clock_nanos: self.shared.clock.now_nanos(),
                            position,
                        });
                        Ok(())
                    };
                    let notify = inner.notify.clone();
                    match start_result {
                        Ok(()) => Ok(notify),
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            Err(error)
                        }
                    }
                }
            }
        })();
        self.finish_command(result)
    }

    pub fn pause(&self) -> Result<(), PreviewError> {
        let result = {
            let mut inner = self.shared.state.lock().unwrap();
            if inner.stop {
                Err(PreviewError::Stopped)
            } else if !inner.playing {
                Ok(None)
            } else {
                match compute_position_locked(&mut inner, &self.shared) {
                    Err(error) => {
                        self.shared.fail_locked(&mut inner, error.clone());
                        Err(error)
                    }
                    Ok(position) => {
                        let position = clamp_time(&position, &inner.total);
                        let mut audio_error = None;
                        if inner.audio_available {
                            if let Some(audio) = &self.shared.audio {
                                if let Err(error) = audio.pause() {
                                    audio_error = Some(error);
                                }
                            }
                        }
                        inner.position = position;
                        inner.playing = false;
                        inner.render_dirty = true;
                        inner.play_token = inner.play_token.wrapping_add(1);
                        inner.audio_anchor = None;
                        inner.monotonic_anchor = None;
                        let notify = inner.notify.clone();
                        match audio_error {
                            Some(error) => {
                                let err = PreviewError::Audio(error);
                                self.shared.fail_locked(&mut inner, err.clone());
                                Err(err)
                            }
                            None => Ok(notify),
                        }
                    }
                }
            }
        };
        self.finish_command(result)
    }

    pub fn seek(&self, time: &Rational) -> Result<(), PreviewError> {
        let result = (|| -> Result<Option<NotifyFn>, PreviewError> {
            let mut inner = self.shared.state.lock().unwrap();
            if inner.stop {
                Err(PreviewError::Stopped)
            } else {
                let target = clamp_time(time, &inner.total);
                let was_playing = inner.playing;
                let target_is_eof = !inner.total.is_zero() && target >= inner.total;
                let start_sample = if was_playing && !target_is_eof && inner.audio_available {
                    match time_to_sample(&target) {
                        Ok(sample) => sample.min(inner.sample_count.saturating_sub(1)),
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            return Err(error);
                        }
                    }
                } else {
                    0
                };
                inner.generation = inner.generation.wrapping_add(1);
                inner.play_token = inner.play_token.wrapping_add(1);
                inner.error = None;
                inner.display = PreviewDisplay::Cleared;
                inner.position = target.clone();
                let mut audio_error = None;
                if was_playing {
                    if target_is_eof || inner.total.is_zero() {
                        inner.playing = false;
                        inner.audio_anchor = None;
                        inner.monotonic_anchor = None;
                        inner.render_dirty = true;
                        if inner.audio_available {
                            if let Some(audio) = &self.shared.audio {
                                if let Err(error) = audio.pause() {
                                    audio_error = Some(error);
                                }
                            }
                        }
                    } else {
                        let gen = inner.generation;
                        let token = inner.play_token;
                        if inner.audio_available {
                            inner.audio_start_sample = start_sample;
                            inner.last_audio_sample = start_sample;
                            inner.audio_anchor = Some(AudioAnchor {
                                generation: gen,
                                token,
                            });
                            inner.monotonic_anchor = None;
                            if let Some(audio) = &self.shared.audio {
                                if let Err(error) = audio.start(gen, token, start_sample) {
                                    audio_error = Some(error);
                                }
                            }
                        } else {
                            inner.audio_anchor = None;
                            inner.monotonic_anchor = Some(MonoAnchor {
                                clock_nanos: self.shared.clock.now_nanos(),
                                position: target,
                            });
                        }
                        inner.render_dirty = false;
                    }
                } else {
                    inner.audio_anchor = None;
                    inner.monotonic_anchor = None;
                    inner.render_dirty = true;
                }
                let notify = inner.notify.clone();
                match audio_error {
                    Some(error) => {
                        let err = PreviewError::Audio(error);
                        self.shared.fail_locked(&mut inner, err.clone());
                        Err(err)
                    }
                    None => Ok(notify),
                }
            }
        })();
        self.finish_command(result)
    }

    /// 逐帧步进：若正在播放先暂停到当前设备位置，再按配置帧率定位到目标帧边界。
    pub fn step_frame(&self, delta: i32) -> Result<(), PreviewError> {
        if delta == 0 {
            return Ok(());
        }
        let result = (|| -> Result<Option<NotifyFn>, PreviewError> {
            let mut inner = self.shared.state.lock().unwrap();
            if inner.stop {
                Err(PreviewError::Stopped)
            } else {
                let mut audio_error = None;
                let current_position = if inner.playing {
                    match compute_position_locked(&mut inner, &self.shared) {
                        Ok(position) => {
                            let position = clamp_time(&position, &inner.total);
                            if inner.audio_available {
                                if let Some(audio) = &self.shared.audio {
                                    if let Err(error) = audio.pause() {
                                        audio_error = Some(error);
                                    }
                                }
                            }
                            position
                        }
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            return Err(error);
                        }
                    }
                } else {
                    clamp_time(&inner.position, &inner.total)
                };
                let fps = inner.options.fps;
                let target = if inner.frame_count == 0 {
                    Rational::zero()
                } else {
                    let last_frame = inner.frame_count - 1;
                    let base_frame = if current_position >= inner.total {
                        inner.frame_count
                    } else {
                        match frame_index_at(&current_position, fps) {
                            Ok(frame) => frame.min(last_frame),
                            Err(error) => {
                                self.shared.fail_locked(&mut inner, error.clone());
                                return Err(error);
                            }
                        }
                    };
                    let raw = base_frame as i128 + i128::from(delta);
                    let clamped = raw.clamp(0, i128::from(last_frame)) as u64;
                    Timeline::frame_time(clamped, fps)
                };
                let target = clamp_time(&target, &inner.total);
                inner.generation = inner.generation.wrapping_add(1);
                inner.play_token = inner.play_token.wrapping_add(1);
                inner.error = None;
                inner.display = PreviewDisplay::Cleared;
                inner.position = target;
                inner.playing = false;
                inner.render_dirty = true;
                inner.audio_anchor = None;
                inner.monotonic_anchor = None;
                let notify = inner.notify.clone();
                match audio_error {
                    Some(error) => {
                        let err = PreviewError::Audio(error);
                        self.shared.fail_locked(&mut inner, err.clone());
                        Err(err)
                    }
                    None => Ok(notify),
                }
            }
        })();
        self.finish_command(result)
    }

    // ── 快照/画布更新 ──────────────────────────────────────────────────────

    #[cfg(test)]
    pub fn update_timeline(&self, timeline: &Timeline) -> Result<(), PreviewError> {
        self.update_plan_inner(timeline, None)
    }

    /// 原子更新渲染计划与素材表版本：两个会话在后续代次按同一版本切换素材表，
    /// 新增素材无需重启预览；旧代次在途解码结果仍按代次/令牌丢弃。
    pub fn update_plan(
        &self,
        timeline: &Timeline,
        table: Arc<AssetTable>,
    ) -> Result<(), PreviewError> {
        self.update_plan_inner(timeline, Some(table))
    }

    fn update_plan_inner(
        &self,
        timeline: &Timeline,
        new_table: Option<Arc<AssetTable>>,
    ) -> Result<(), PreviewError> {
        let plan = Arc::new(RenderPlan::new(timeline)?);
        let total = plan.total();
        let sample_count = plan.sample_count();
        let frame_count = plan.frame_count(self.config.fps)?;
        let result = (|| -> Result<Option<NotifyFn>, PreviewError> {
            let mut inner = self.shared.state.lock().unwrap();
            if inner.stop {
                Err(PreviewError::Stopped)
            } else {
                let table_changed = new_table
                    .as_ref()
                    .is_some_and(|table| !Arc::ptr_eq(&inner.table, table));
                let current_position = if inner.playing {
                    match compute_position_locked(&mut inner, &self.shared) {
                        Ok(position) => clamp_time(&position, &inner.total),
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            return Err(error);
                        }
                    }
                } else {
                    inner.position.clone()
                };
                let position = clamp_time(&current_position, &total);
                let was_playing = inner.playing;
                let old_audio_available = inner.audio_available;
                let target_is_eof = total.is_zero() || position >= total;
                let start_sample = if was_playing
                    && !target_is_eof
                    && self.shared.audio.is_some()
                    && inner.options.audio_enabled
                    && sample_count > 0
                {
                    match time_to_sample(&position) {
                        Ok(sample) => sample.min(sample_count.saturating_sub(1)),
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            return Err(error);
                        }
                    }
                } else {
                    0
                };
                let mut audio_error = None;
                inner.plan = plan;
                if table_changed {
                    if let Some(table) = new_table {
                        inner.table = table;
                        inner.asset_version = inner.asset_version.wrapping_add(1);
                    }
                }
                inner.total = total.clone();
                inner.sample_count = sample_count;
                inner.frame_count = frame_count;
                inner.generation = inner.generation.wrapping_add(1);
                inner.play_token = inner.play_token.wrapping_add(1);
                inner.error = None;
                inner.display = PreviewDisplay::Cleared;
                inner.position = position.clone();
                inner.audio_available =
                    self.shared.audio.is_some() && inner.options.audio_enabled && sample_count > 0;
                if was_playing {
                    if target_is_eof {
                        if old_audio_available {
                            if let Some(audio) = &self.shared.audio {
                                if let Err(error) = audio.pause() {
                                    audio_error = Some(error);
                                }
                            }
                        }
                        inner.playing = false;
                        inner.audio_anchor = None;
                        inner.monotonic_anchor = None;
                        inner.render_dirty = true;
                    } else if inner.audio_available {
                        let gen = inner.generation;
                        let token = inner.play_token;
                        inner.audio_start_sample = start_sample;
                        inner.last_audio_sample = start_sample;
                        inner.audio_anchor = Some(AudioAnchor {
                            generation: gen,
                            token,
                        });
                        inner.monotonic_anchor = None;
                        inner.render_dirty = false;
                        if let Some(audio) = &self.shared.audio {
                            if let Err(error) = audio.start(gen, token, start_sample) {
                                audio_error = Some(error);
                            }
                        }
                    } else {
                        if old_audio_available {
                            if let Some(audio) = &self.shared.audio {
                                if let Err(error) = audio.pause() {
                                    audio_error = Some(error);
                                }
                            }
                        }
                        inner.audio_anchor = None;
                        inner.monotonic_anchor = Some(MonoAnchor {
                            clock_nanos: self.shared.clock.now_nanos(),
                            position: position.clone(),
                        });
                        inner.render_dirty = false;
                    }
                } else {
                    inner.playing = false;
                    inner.audio_anchor = None;
                    inner.monotonic_anchor = None;
                    inner.render_dirty = true;
                }
                let notify = inner.notify.clone();
                match audio_error {
                    Some(error) => {
                        let err = PreviewError::Audio(error);
                        self.shared.fail_locked(&mut inner, err.clone());
                        Err(err)
                    }
                    None => Ok(notify),
                }
            }
        })();
        self.finish_command(result)
    }

    pub fn update_viewport(
        &self,
        view_width: u32,
        view_height: u32,
    ) -> Result<Canvas, PreviewError> {
        let canvas = compute_bounded_canvas(view_width, view_height, &self.config)?;
        let result = (|| -> Result<Option<NotifyFn>, PreviewError> {
            let mut inner = self.shared.state.lock().unwrap();
            if inner.stop {
                Err(PreviewError::Stopped)
            } else if inner.canvas == canvas {
                Ok(None)
            } else {
                let current_position = if inner.playing {
                    match compute_position_locked(&mut inner, &self.shared) {
                        Ok(position) => clamp_time(&position, &inner.total),
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            return Err(error);
                        }
                    }
                } else {
                    inner.position.clone()
                };
                let position = clamp_time(&current_position, &inner.total);
                let was_playing = inner.playing;
                let continue_playing =
                    was_playing && !inner.total.is_zero() && position < inner.total;
                let start_sample = if continue_playing && inner.audio_available {
                    match time_to_sample(&position) {
                        Ok(sample) => sample.min(inner.sample_count.saturating_sub(1)),
                        Err(error) => {
                            self.shared.fail_locked(&mut inner, error.clone());
                            return Err(error);
                        }
                    }
                } else {
                    0
                };
                let mut audio_error = None;
                inner.canvas = canvas;
                inner.generation = inner.generation.wrapping_add(1);
                inner.play_token = inner.play_token.wrapping_add(1);
                inner.error = None;
                inner.display = PreviewDisplay::Cleared;
                inner.position = position.clone();
                if continue_playing {
                    let gen = inner.generation;
                    let token = inner.play_token;
                    if inner.audio_available {
                        inner.audio_start_sample = start_sample;
                        inner.last_audio_sample = start_sample;
                        inner.audio_anchor = Some(AudioAnchor {
                            generation: gen,
                            token,
                        });
                        inner.monotonic_anchor = None;
                        inner.render_dirty = false;
                        if let Some(audio) = &self.shared.audio {
                            if let Err(error) = audio.start(gen, token, start_sample) {
                                audio_error = Some(error);
                            }
                        }
                    } else {
                        inner.audio_anchor = None;
                        inner.monotonic_anchor = Some(MonoAnchor {
                            clock_nanos: self.shared.clock.now_nanos(),
                            position: position.clone(),
                        });
                        inner.render_dirty = false;
                    }
                } else {
                    if was_playing && inner.audio_available {
                        if let Some(audio) = &self.shared.audio {
                            if let Err(error) = audio.pause() {
                                audio_error = Some(error);
                            }
                        }
                    }
                    inner.playing = false;
                    inner.audio_anchor = None;
                    inner.monotonic_anchor = None;
                    inner.render_dirty = true;
                }
                let notify = inner.notify.clone();
                match audio_error {
                    Some(error) => {
                        let err = PreviewError::Audio(error);
                        self.shared.fail_locked(&mut inner, err.clone());
                        Err(err)
                    }
                    None => Ok(notify),
                }
            }
        })();
        self.finish_command(result)?;
        Ok(canvas)
    }

    /// 非阻塞停止：置停止位、唤醒工作线程并请求音频设备停止，不在 UI 线程等待 join。
    #[cfg(test)]
    pub fn stop(&self) {
        self.shared.stop();
    }

    /// 显式关闭：停止后由析构 join 工作线程并关闭音频设备句柄。
    pub fn close(self) {
        drop(self);
    }
}

#[cfg(windows)]
impl PreviewEngine<SystemMediaOpener> {
    /// Win32 生产入口：默认渲染设备可用时启用事件驱动 WASAPI，无设备时回退单调时钟。
    pub fn new(
        table: Arc<super::assets::AssetTable>,
        timeline: &Timeline,
        view_width: u32,
        view_height: u32,
        config: PreviewConfig,
    ) -> Result<Self, PreviewError> {
        config.validate()?;
        let audio: Option<Arc<dyn PlaybackAudio>> = if config.audio_enabled {
            match super::playback_audio::WasapiAudio::open(config.audio_queue_blocks) {
                Ok(audio) => Some(Arc::new(audio)),
                Err(PlaybackAudioError::DeviceUnavailable(_)) => None,
                Err(error) => return Err(PreviewError::Audio(error)),
            }
        } else {
            None
        };
        Self::with_backends(
            table,
            SystemMediaOpener { with_audio: config.audio_enabled },
            timeline,
            view_width,
            view_height,
            config,
            audio,
            Arc::new(SystemMonotonicClock::new()),
        )
    }
}

impl<O: MediaOpener> Drop for PreviewEngine<O> {
    fn drop(&mut self) {
        self.shared.stop();
        let current = std::thread::current().id();
        if let Some(handle) = self.video_handle.take() {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
        if let Some(handle) = self.audio_decode_handle.take() {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
        if let Some(audio) = &self.shared.audio {
            audio.close();
        }
    }
}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::super::assets::{AssetTable, MediaDecoder};
    use super::super::reader::{MediaError, PcmChunk, PcmStatus};
    use super::super::timeline::{NormRect, Source};
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::thread;

    fn r(num: i128, den: i128) -> Rational {
        Rational::new(num, den).unwrap()
    }

    fn wait_for<F: FnMut() -> bool>(timeout_ms: u64, mut condition: F) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    // ── 模拟解码器/素材 ────────────────────────────────────────────────────

    #[derive(Clone)]
    struct FakeSpec {
        width: u32,
        height: u32,
        tag: u8,
        first_pts_100ns: i64,
        frame_error: Option<MediaError>,
        pcm_error: Option<MediaError>,
    }

    impl FakeSpec {
        fn new(tag: u8, width: u32, height: u32) -> Self {
            Self {
                width,
                height,
                tag,
                first_pts_100ns: 0,
                frame_error: None,
                pcm_error: None,
            }
        }

        fn first_pts(mut self, first_pts_100ns: i64) -> Self {
            self.first_pts_100ns = first_pts_100ns;
            self
        }
    }

    struct FrameGate {
        inner: Mutex<GateState>,
        cv: Condvar,
    }

    struct GateState {
        armed: bool,
        entered: usize,
        released: bool,
    }

    impl FrameGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(GateState {
                    armed: false,
                    entered: 0,
                    released: false,
                }),
                cv: Condvar::new(),
            })
        }

        fn arm(&self) {
            let mut state = self.inner.lock().unwrap();
            state.armed = true;
            state.entered = 0;
            state.released = false;
        }

        fn enter(&self) {
            let mut state = self.inner.lock().unwrap();
            if state.armed {
                state.entered += 1;
                self.cv.notify_all();
                while !state.released {
                    state = self.cv.wait(state).unwrap();
                }
            }
        }

        fn release(&self) {
            let mut state = self.inner.lock().unwrap();
            state.armed = false;
            state.released = true;
            self.cv.notify_all();
        }

        fn wait_entered(&self, timeout_ms: u64) -> bool {
            wait_for(timeout_ms, || self.inner.lock().unwrap().entered > 0)
        }
    }

    struct FakeMediaState {
        specs: HashMap<PathBuf, FakeSpec>,
        open_count: usize,
        live_readers: usize,
        max_live_readers: usize,
        frame_requests: Vec<(PathBuf, i64)>,
        pcm_requests: Vec<(PathBuf, u64, usize)>,
        frame_error: Option<MediaError>,
        frame_error_once: Option<MediaError>,
        pcm_error: Option<MediaError>,
        gate: Option<Arc<FrameGate>>,
    }

    #[derive(Clone)]
    struct FakeMedia {
        state: Arc<Mutex<FakeMediaState>>,
    }

    impl FakeMedia {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeMediaState {
                    specs: HashMap::new(),
                    open_count: 0,
                    live_readers: 0,
                    max_live_readers: 0,
                    frame_requests: Vec::new(),
                    pcm_requests: Vec::new(),
                    frame_error: None,
                    frame_error_once: None,
                    pcm_error: None,
                    gate: None,
                })),
            }
        }

        fn register(&self, table: &mut AssetTable, source: &Source, path: &str, spec: FakeSpec) {
            table
                .register(source.id(), source.name.clone(), PathBuf::from(path))
                .unwrap();
            self.state
                .lock()
                .unwrap()
                .specs
                .insert(PathBuf::from(path), spec);
        }

        fn opener(&self) -> FakeOpener {
            FakeOpener {
                state: Arc::clone(&self.state),
            }
        }

        fn set_gate(&self, gate: Option<Arc<FrameGate>>) {
            self.state.lock().unwrap().gate = gate;
        }

        fn set_frame_error(&self, error: Option<MediaError>) {
            self.state.lock().unwrap().frame_error = error;
        }

        fn set_frame_error_once(&self, error: Option<MediaError>) {
            self.state.lock().unwrap().frame_error_once = error;
        }

        fn set_pcm_error(&self, error: Option<MediaError>) {
            self.state.lock().unwrap().pcm_error = error;
        }

        fn frame_requests(&self) -> Vec<(PathBuf, i64)> {
            self.state.lock().unwrap().frame_requests.clone()
        }

        fn pcm_request_count(&self) -> usize {
            self.state.lock().unwrap().pcm_requests.len()
        }

        fn pcm_requests_snapshot(&self) -> Vec<(PathBuf, u64, usize)> {
            self.state.lock().unwrap().pcm_requests.clone()
        }

        fn reader_stats(&self) -> (usize, usize, usize) {
            let state = self.state.lock().unwrap();
            (state.open_count, state.live_readers, state.max_live_readers)
        }
    }

    struct FakeOpener {
        state: Arc<Mutex<FakeMediaState>>,
    }

    impl Clone for FakeOpener {
        fn clone(&self) -> Self {
            Self {
                state: Arc::clone(&self.state),
            }
        }
    }

    struct FakeReader {
        state: Arc<Mutex<FakeMediaState>>,
        path: PathBuf,
        spec: FakeSpec,
    }

    impl MediaOpener for FakeOpener {
        type Reader = FakeReader;

        fn open(&self, path: &Path) -> Result<Self::Reader, MediaError> {
            let mut state = self.state.lock().unwrap();
            let spec = state
                .specs
                .get(path)
                .cloned()
                .ok_or_else(|| MediaError::Io(format!("未知模拟素材：{}", path.display())))?;
            state.open_count += 1;
            state.live_readers += 1;
            state.max_live_readers = state.max_live_readers.max(state.live_readers);
            Ok(FakeReader {
                state: Arc::clone(&self.state),
                path: path.to_path_buf(),
                spec,
            })
        }
    }

    impl Drop for FakeReader {
        fn drop(&mut self) {
            let mut state = self.state.lock().unwrap();
            state.live_readers = state.live_readers.saturating_sub(1);
        }
    }

    impl MediaDecoder for FakeReader {
        fn frame_at_100ns(
            &mut self,
            source_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, MediaError> {
            let gate = { self.state.lock().unwrap().gate.clone() };
            if let Some(gate) = gate {
                gate.enter();
            }
            let mut state = self.state.lock().unwrap();
            state.frame_requests.push((self.path.clone(), source_100ns));
            let once_error = state.frame_error_once.take();
            let runtime_error = state.frame_error.clone();
            drop(state);
            if let Some(error) = once_error {
                return Err(error);
            }
            if let Some(error) = runtime_error.or_else(|| self.spec.frame_error.clone()) {
                return Err(error);
            }
            if source_100ns < self.spec.first_pts_100ns {
                return Err(MediaError::BeforeStart {
                    first_pts_100ns: self.spec.first_pts_100ns,
                });
            }
            let width = self.spec.width;
            let height = self.spec.height;
            let stride = width * 4;
            let mut bgra = vec![0u8; stride as usize * height as usize];
            let red = ((source_100ns / 1_000_000) & 0xff) as u8;
            for y in 0..height {
                for x in 0..width {
                    let offset = y as usize * stride as usize + x as usize * 4;
                    bgra[offset] = self.spec.tag;
                    bgra[offset + 1] = (x * 17 + y * 31) as u8;
                    bgra[offset + 2] = red;
                    bgra[offset + 3] = 255;
                }
            }
            *out = BgraFrame {
                width,
                height,
                stride,
                pts_us: source_100ns / 10,
                duration_us: 33_333,
                bgra,
            };
            Ok(VideoFrameTiming {
                pts_100ns: source_100ns,
                duration_100ns: 333_333,
            })
        }

        fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            let mut state = self.state.lock().unwrap();
            state
                .pcm_requests
                .push((self.path.clone(), start_sample, frames));
            let runtime_error = state.pcm_error.clone();
            drop(state);
            if let Some(error) = runtime_error.or_else(|| self.spec.pcm_error.clone()) {
                return Err(error);
            }
            out.clear();
            out.resize(frames * CHANNELS, 0.0);
            for frame in 0..frames {
                let value = ((start_sample as usize + frame) % 97) as f32 / 97.0;
                out[frame * CHANNELS] = value;
                out[frame * CHANNELS + 1] = -value;
            }
            Ok(PcmChunk {
                frames,
                status: PcmStatus::Data,
                start_sample,
            })
        }
    }

    // ── 模拟时钟、模拟音频输出 ──────────────────────────────────────────────

    #[derive(Default)]
    struct FakeClock {
        now: AtomicU64,
    }

    impl FakeClock {
        fn advance_nanos(&self, delta: u64) {
            self.now.fetch_add(delta, Ordering::SeqCst);
        }
    }

    impl MonotonicClock for FakeClock {
        fn now_nanos(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }
    }

    struct FakeAudioInner {
        max_queue: usize,
        queue: VecDeque<AudioBlock>,
        playing: bool,
        generation: u64,
        token: u64,
        position: Option<AudioClockPosition>,
        error: Option<PlaybackAudioError>,
        stop: bool,
        closed: bool,
        starts: Vec<(u64, u64, u64)>,
        pauses: usize,
        stops: usize,
        closes: usize,
    }

    struct FakeAudio {
        inner: Mutex<FakeAudioInner>,
        cv: Condvar,
        pause_gate: Mutex<Option<Arc<FrameGate>>>,
    }

    impl FakeAudio {
        fn new(max_queue: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(FakeAudioInner {
                    max_queue,
                    queue: VecDeque::new(),
                    playing: false,
                    generation: 0,
                    token: 0,
                    position: None,
                    error: None,
                    stop: false,
                    closed: false,
                    starts: Vec::new(),
                    pauses: 0,
                    stops: 0,
                    closes: 0,
                }),
                cv: Condvar::new(),
                pause_gate: Mutex::new(None),
            })
        }

        fn set_pause_gate(&self, gate: Option<Arc<FrameGate>>) {
            *self.pause_gate.lock().unwrap() = gate;
        }

        fn is_playing(&self) -> bool {
            self.inner.lock().unwrap().playing
        }

        fn set_position(&self, generation: u64, token: u64, sample: u64) {
            self.inner.lock().unwrap().position = Some(AudioClockPosition {
                generation,
                token,
                sample,
            });
        }

        fn advance_position(&self, delta: u64) {
            let mut inner = self.inner.lock().unwrap();
            if inner.playing {
                let generation = inner.generation;
                let token = inner.token;
                if let Some(position) = inner.position.as_mut() {
                    if position.generation == generation && position.token == token {
                        position.sample = position.sample.saturating_add(delta);
                    }
                }
            }
        }

        fn trigger_error(&self, error: PlaybackAudioError) {
            let mut inner = self.inner.lock().unwrap();
            inner.error = Some(error);
            inner.playing = false;
            inner.queue.clear();
            self.cv.notify_all();
        }

        fn queued_len(&self) -> usize {
            self.inner.lock().unwrap().queue.len()
        }

        fn queued_blocks(&self) -> Vec<AudioBlock> {
            self.inner.lock().unwrap().queue.iter().cloned().collect()
        }

        fn drain_one(&self) -> Option<AudioBlock> {
            let mut inner = self.inner.lock().unwrap();
            let block = inner.queue.pop_front();
            self.cv.notify_all();
            block
        }

        fn starts(&self) -> Vec<(u64, u64, u64)> {
            self.inner.lock().unwrap().starts.clone()
        }

        fn pauses(&self) -> usize {
            self.inner.lock().unwrap().pauses
        }

        fn stops(&self) -> usize {
            self.inner.lock().unwrap().stops
        }

        fn closes(&self) -> usize {
            self.inner.lock().unwrap().closes
        }
    }

    impl PlaybackAudio for FakeAudio {
        fn start(
            &self,
            generation: u64,
            token: u64,
            start_sample: u64,
        ) -> Result<(), PlaybackAudioError> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(error) = inner.error.clone() {
                return Err(error);
            }
            if inner.stop || inner.closed {
                return Err(PlaybackAudioError::Closed("模拟音频已关闭".to_string()));
            }
            inner.starts.push((generation, token, start_sample));
            inner.playing = true;
            inner.generation = generation;
            inner.token = token;
            inner.position = Some(AudioClockPosition {
                generation,
                token,
                sample: start_sample,
            });
            inner.queue.clear();
            self.cv.notify_all();
            Ok(())
        }

        fn pause(&self) -> Result<(), PlaybackAudioError> {
            let gate = self.pause_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.enter();
            }
            let mut inner = self.inner.lock().unwrap();
            if let Some(error) = inner.error.clone() {
                return Err(error);
            }
            if inner.stop || inner.closed {
                return Err(PlaybackAudioError::Closed("模拟音频已关闭".to_string()));
            }
            inner.pauses += 1;
            inner.playing = false;
            self.cv.notify_all();
            Ok(())
        }

        fn stop(&self) {
            let mut inner = self.inner.lock().unwrap();
            if !inner.stop {
                inner.stop = true;
                inner.playing = false;
                inner.stops += 1;
            }
            self.cv.notify_all();
        }

        fn position(&self) -> Result<Option<AudioClockPosition>, PlaybackAudioError> {
            let inner = self.inner.lock().unwrap();
            if let Some(error) = inner.error.clone() {
                return Err(error);
            }
            Ok(inner.position)
        }

        fn poll_error(&self) -> Option<PlaybackAudioError> {
            self.inner.lock().unwrap().error.clone()
        }

        fn enqueue(&self, block: AudioBlock) -> AudioEnqueue {
            if block.pcm.is_empty()
                || block.pcm.len() % CHANNELS != 0
                || block.pcm.len() / CHANNELS > super::super::playback_audio::MAX_BLOCK_FRAMES
            {
                return AudioEnqueue::Invalid;
            }
            let mut inner = self.inner.lock().unwrap();
            loop {
                if inner.error.is_some() || inner.stop || inner.closed {
                    return AudioEnqueue::Closed;
                }
                if !inner.playing
                    || inner.generation != block.generation
                    || inner.token != block.token
                {
                    return AudioEnqueue::DroppedStale;
                }
                if inner.queue.len() < inner.max_queue {
                    inner.queue.push_back(block);
                    return AudioEnqueue::Queued;
                }
                let (guard, _) = self
                    .cv
                    .wait_timeout(inner, Duration::from_millis(5))
                    .unwrap();
                inner = guard;
            }
        }

        fn close(&self) {
            let mut inner = self.inner.lock().unwrap();
            inner.closed = true;
            inner.playing = false;
            inner.closes += 1;
            self.cv.notify_all();
        }
    }

    type TestPreview = PreviewEngine<FakeOpener>;

    fn build_preview(
        table: Arc<AssetTable>,
        media: &FakeMedia,
        timeline: &Timeline,
        view_width: u32,
        view_height: u32,
        config: PreviewConfig,
        audio: Option<Arc<FakeAudio>>,
        clock: Arc<FakeClock>,
    ) -> TestPreview {
        let audio_dyn: Option<Arc<dyn PlaybackAudio>> = audio.map(|a| a as Arc<dyn PlaybackAudio>);
        TestPreview::with_backends(
            table,
            media.opener(),
            timeline,
            view_width,
            view_height,
            config,
            audio_dyn,
            clock,
        )
        .expect("创建测试预览失败")
    }

    fn wait_snapshot<F>(preview: &TestPreview, timeout_ms: u64, mut predicate: F) -> PreviewSnapshot
    where
        F: FnMut(&PreviewSnapshot) -> bool,
    {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            preview.shared.cv.notify_all();
            let snapshot = preview.snapshot();
            if predicate(&snapshot) {
                return snapshot;
            }
            if Instant::now() >= deadline {
                panic!("等待预览状态超时，最后快照：{snapshot:?}");
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn frame_output_time(snapshot: &PreviewSnapshot) -> Option<Rational> {
        match &snapshot.display {
            PreviewDisplay::Frame(frame) => Some(frame.output_time.clone()),
            _ => None,
        }
    }

    // ── 测试用例 ────────────────────────────────────────────────────────────

    #[test]
    fn viewport_canvas_is_bounded_and_config_fails_fast() {
        let config = PreviewConfig::default();
        assert_eq!(
            compute_bounded_canvas(1600, 900, &config).unwrap(),
            Canvas {
                width: 1280,
                height: 720
            }
        );
        assert_eq!(
            compute_bounded_canvas(2560, 1080, &config).unwrap(),
            Canvas {
                width: 1280,
                height: 540
            }
        );
        assert_eq!(
            compute_bounded_canvas(800, 800, &config).unwrap(),
            Canvas {
                width: 720,
                height: 720
            }
        );
        assert_eq!(
            compute_bounded_canvas(100, 50, &config).unwrap(),
            Canvas {
                width: 100,
                height: 50
            }
        );
        assert!(matches!(
            compute_bounded_canvas(0, 100, &config),
            Err(PreviewError::InvalidViewport(_))
        ));
        let small_pixels = PreviewConfig {
            max_pixels: 10_000,
            ..PreviewConfig::default()
        };
        let canvas = compute_bounded_canvas(1280, 720, &small_pixels).unwrap();
        assert!(u64::from(canvas.width) * u64::from(canvas.height) <= 10_000);
        assert!(canvas.width >= 1 && canvas.height >= 1);
        assert!(canvas.width <= 1280 && canvas.height <= 720);

        let media = FakeMedia::new();
        let table = Arc::new(AssetTable::new());
        let timeline = Timeline::new();
        let clock = Arc::new(FakeClock::default());
        for bad in [
            PreviewConfig {
                max_width: 0,
                ..PreviewConfig::default()
            },
            PreviewConfig {
                max_width: MAX_PREVIEW_DIMENSION + 1,
                ..PreviewConfig::default()
            },
            PreviewConfig {
                max_pixels: 0,
                ..PreviewConfig::default()
            },
            PreviewConfig {
                max_active_decoders: 0,
                ..PreviewConfig::default()
            },
            PreviewConfig {
                max_active_decoders: MAX_ACTIVE_DECODER_LIMIT + 1,
                ..PreviewConfig::default()
            },
            PreviewConfig {
                audio_queue_blocks: 0,
                ..PreviewConfig::default()
            },
            PreviewConfig {
                audio_queue_blocks: MAX_QUEUE_BLOCKS + 1,
                ..PreviewConfig::default()
            },
        ] {
            let result = PreviewEngine::<FakeOpener>::with_backends(
                Arc::clone(&table),
                media.opener(),
                &timeline,
                160,
                90,
                bad,
                None,
                clock.clone(),
            );
            assert!(matches!(result, Err(PreviewError::InvalidConfig(_))));
        }
    }

    #[test]
    fn paused_seek_uses_shared_effects_pipeline_and_zoom_bumps_generation() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-pipeline.mp4",
            FakeSpec::new(7, 16, 8),
        );
        let mut timeline = Timeline::new();
        timeline
            .append(source.clone(), r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        timeline
            .set_crop(Some(NormRect::new(0.1, 0.2, 0.7, 0.6).unwrap()))
            .unwrap();
        timeline
            .add_mosaic(NormRect::new(0.2, 0.2, 0.3, 0.3).unwrap())
            .unwrap();
        let table = Arc::new(table);
        let config = PreviewConfig {
            audio_enabled: false,
            ..PreviewConfig::default()
        };
        let clock = Arc::new(FakeClock::default());
        let preview = build_preview(
            Arc::clone(&table),
            &media,
            &timeline,
            400,
            300,
            config,
            None,
            clock,
        );
        let initial = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let initial_frame = match &initial.display {
            PreviewDisplay::Frame(frame) => Arc::clone(frame),
            _ => unreachable!(),
        };
        assert_eq!(
            initial_frame.canvas,
            Canvas {
                width: 400,
                height: 300
            }
        );
        assert_eq!(initial_frame.generation, initial.generation);
        assert_eq!(
            initial_frame.layout.crop,
            NormRect::new(0.1, 0.2, 0.7, 0.6).unwrap()
        );
        assert_eq!(initial_frame.frame.bgra.len(), 400 * 300 * 4);
        assert!(
            u64::from(initial_frame.canvas.width) * u64::from(initial_frame.canvas.height)
                <= config.max_pixels
        );

        // 与正式导出的同一 RenderPlan/effects 管线逐像素一致。
        let export_canvas = Canvas::export(400, 300).unwrap();
        let direct_plan = RenderPlan::new(&timeline).unwrap();
        let mut direct_session =
            AssetSession::with_opener_and_limit(Arc::clone(&table), media.opener(), 1).unwrap();
        let exported = direct_plan
            .render_export_time(&mut direct_session, &r(0, 1), export_canvas)
            .unwrap()
            .unwrap();
        assert_eq!(initial_frame.frame.bgra, exported.frame.bgra);
        assert_eq!(initial_frame.layout, exported.layout);
        assert_eq!(initial_frame.source_timing.pts_100ns, 0);

        let generation_before = initial.generation;
        let new_canvas = preview.update_viewport(640, 360).unwrap();
        assert_eq!(
            new_canvas,
            Canvas {
                width: 640,
                height: 360
            }
        );
        let after = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.generation > generation_before
                && matches!(&snapshot.display, PreviewDisplay::Frame(frame) if frame.generation == snapshot.generation)
        });
        assert!(matches!(
            &after.display,
            PreviewDisplay::Frame(frame) if frame.canvas == new_canvas && frame.frame.bgra.len() == 640 * 360 * 4
        ));
        let generation_after = after.generation;
        assert_eq!(preview.update_viewport(640, 360).unwrap(), new_canvas);
        assert_eq!(preview.snapshot().generation, generation_after);
        assert!(matches!(
            preview.update_viewport(0, 10),
            Err(PreviewError::InvalidViewport(_))
        ));
        assert_eq!(preview.canvas(), new_canvas);
        assert_eq!(preview.snapshot().generation, generation_after);
    }

    #[test]
    fn monotonic_play_pause_resume_step_and_eof() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(&mut table, &source, "fake-mono.mp4", FakeSpec::new(3, 8, 8));
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let table = Arc::new(table);
        let config = PreviewConfig {
            fps: FrameRate::Fps30,
            audio_enabled: false,
            ..PreviewConfig::default()
        };
        let clock = Arc::new(FakeClock::default());
        let preview = build_preview(
            Arc::clone(&table),
            &media,
            &timeline,
            160,
            90,
            config,
            None,
            Arc::clone(&clock),
        );
        let notifications = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&notifications);
        preview.set_notify(Some(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        wait_snapshot(
            &preview,
            2000,
            |snapshot| matches!(&snapshot.display, PreviewDisplay::Frame(frame) if frame.output_time == Rational::zero()),
        );

        preview.play().unwrap();
        assert_eq!(preview.snapshot().state, PreviewState::Playing);
        clock.advance_nanos(100_000_000);
        let snap = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing
                && snapshot.position == r(1, 10)
                && frame_output_time(snapshot) == Some(r(1, 10))
        });
        assert_eq!(snap.error, None);
        assert!(notifications.load(Ordering::SeqCst) > 0);

        clock.advance_nanos(500_000_000);
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.position == r(3, 5) && frame_output_time(snapshot) == Some(r(3, 5))
        });

        preview.pause().unwrap();
        let paused = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Paused
                && snapshot.position == r(3, 5)
                && frame_output_time(snapshot) == Some(r(3, 5))
        });
        assert_eq!(paused.error, None);
        clock.advance_nanos(1_000_000_000);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(preview.snapshot().position, r(3, 5));
        assert_eq!(preview.snapshot().state, PreviewState::Paused);

        preview.step_frame(1).unwrap();
        let stepped = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.position == r(19, 30) && frame_output_time(snapshot) == Some(r(19, 30))
        });
        assert_eq!(stepped.state, PreviewState::Paused);
        preview.step_frame(-1).unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.position == r(3, 5) && frame_output_time(snapshot) == Some(r(3, 5))
        });
        preview.step_frame(0).unwrap();
        assert_eq!(preview.snapshot().position, r(3, 5));

        preview.play().unwrap();
        clock.advance_nanos(100_000_000);
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing && snapshot.position == r(7, 10)
        });
        // 续播跨过全片末尾：进入 EOF 且与首帧前空档区分。
        clock.advance_nanos(2_000_000_000);
        let ended = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Paused
                && matches!(&snapshot.display, PreviewDisplay::Eof { .. })
        });
        assert_eq!(ended.position, r(2, 1));
        assert_eq!(ended.error, None);
        // EOF 处后退一帧应回到最后一帧（第 59 帧），而不是倒数第二帧。
        preview.step_frame(-1).unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.position == r(59, 30) && frame_output_time(snapshot) == Some(r(59, 30))
        });
        // EOF 后重新播放应从头开始。
        preview.seek(&r(2, 1)).unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Eof { .. })
        });
        preview.play().unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing
                && matches!(&snapshot.display, PreviewDisplay::Frame(frame) if frame.generation == snapshot.generation && frame.output_time < r(1, 2))
        });
        preview.stop();
        assert_eq!(preview.snapshot().state, PreviewState::Stopped);
    }

    #[test]
    fn before_first_frame_gap_is_distinct_from_eof() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::vfr("vfr-gap", r(3, 2), vec![r(1, 2), r(3, 4), r(1, 1)]).unwrap();
        media.register(&mut table, &source, "fake-vfr.mp4", FakeSpec::new(5, 8, 8));
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(3, 2), r(1, 1)).unwrap();
        let table = Arc::new(table);
        let config = PreviewConfig {
            audio_enabled: false,
            ..PreviewConfig::default()
        };
        let clock = Arc::new(FakeClock::default());
        let preview = build_preview(
            table,
            &media,
            &timeline,
            160,
            90,
            config,
            None,
            Arc::clone(&clock),
        );
        let gap = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::BeforeFirstFrame { .. })
        });
        matched_gap(&gap, None);
        assert_eq!(gap.state, PreviewState::Paused);
        assert_eq!(gap.error, None);

        // 播放经过首帧前空档：空档期间继续播放，不当作错误或 EOF，越过首帧后显示画面。
        preview.play().unwrap();
        let playing_gap = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing
                && matches!(&snapshot.display, PreviewDisplay::BeforeFirstFrame { .. })
        });
        assert_eq!(playing_gap.error, None);
        clock.advance_nanos(600_000_000);
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing && frame_output_time(snapshot) == Some(r(3, 5))
        });
        preview.pause().unwrap();
        preview.seek(&r(3, 5)).unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        preview.seek(&r(3, 2)).unwrap();
        let eof = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Eof { .. })
        });
        assert_eq!(eof.position, r(3, 2));
        assert!(eof.error.is_none());
    }

    fn matched_gap(snapshot: &PreviewSnapshot, expected_pts: Option<i64>) {
        match &snapshot.display {
            PreviewDisplay::BeforeFirstFrame {
                first_pts_100ns, ..
            } => {
                assert_eq!(*first_pts_100ns, expected_pts);
            }
            other => panic!("期望首帧前空档，实际：{other:?}"),
        }
    }

    #[test]
    fn decoder_before_start_maps_to_gap_not_error() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("late-start", r(1, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-late.mp4",
            FakeSpec::new(6, 8, 8).first_pts(5_000_000),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        let gap = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::BeforeFirstFrame { .. })
        });
        matched_gap(&gap, Some(5_000_000));
        assert_eq!(gap.state, PreviewState::Paused);
        assert_eq!(gap.error, None);
        preview.seek(&r(3, 5)).unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
    }

    #[test]
    fn rapid_seeks_coalesce_and_discard_stale_frames() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("long", r(100, 1), FrameRate::Fps30).unwrap();
        media.register(&mut table, &source, "fake-long.mp4", FakeSpec::new(1, 8, 8));
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(100, 1), r(1, 1))
            .unwrap();
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let gate = FrameGate::new();
        media.set_gate(Some(Arc::clone(&gate)));
        gate.arm();
        preview.seek(&r(1, 1)).unwrap();
        assert!(gate.wait_entered(2000));
        for second in 2..=31 {
            preview.seek(&r(second, 1)).unwrap();
        }
        let latest_gen = preview.snapshot().generation;
        assert!(matches!(
            preview.snapshot().display,
            PreviewDisplay::Cleared
        ));
        gate.release();
        let done = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(frame)
                if frame.generation == latest_gen && frame.output_time == r(31, 1))
        });
        assert_eq!(done.generation, latest_gen);
        assert_eq!(done.position, r(31, 1));
        let requests: Vec<i64> = media
            .frame_requests()
            .into_iter()
            .map(|(_, time)| time)
            .collect();
        // 初始 0s、被阻塞的旧请求 1s（返回后按代次丢弃）、合并后的最终 31s。
        assert_eq!(requests, vec![0, 10_000_000, 310_000_000]);
    }

    #[test]
    fn late_playing_frame_is_skipped() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(10, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-late-frame.mp4",
            FakeSpec::new(2, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        let clock = Arc::new(FakeClock::default());
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::clone(&clock),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        preview.play().unwrap();
        let gate = FrameGate::new();
        media.set_gate(Some(Arc::clone(&gate)));
        gate.arm();
        clock.advance_nanos(33_333_334);
        preview.shared.cv.notify_all();
        assert!(gate.wait_entered(2000));
        // 渲染期间播放位置已经大幅前进，旧展示帧必须跳过。
        clock.advance_nanos(1_000_000_000);
        gate.release();
        let snapshot = wait_snapshot(&preview, 2000, |snapshot| {
            frame_output_time(snapshot).map_or(false, |time| time >= r(1, 1))
        });
        let output = frame_output_time(&snapshot).unwrap();
        assert!(output >= r(1, 1));
        assert!(matches!(
            &snapshot.display,
            PreviewDisplay::Frame(frame) if frame.generation == snapshot.generation
        ));
    }

    #[test]
    fn audio_sync_old_callback_isolation_pause_resume_and_bounded_queue() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(4, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-audio.mp4",
            FakeSpec::new(8, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(4, 1), r(1, 1)).unwrap();
        let table = Arc::new(table);
        let fake_audio = FakeAudio::new(2);
        let config = PreviewConfig {
            audio_enabled: true,
            audio_queue_blocks: 2,
            ..PreviewConfig::default()
        };
        let preview = build_preview(
            Arc::clone(&table),
            &media,
            &timeline,
            160,
            90,
            config,
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let initial = preview.snapshot();
        assert!(initial.audio_active);
        preview.play().unwrap();
        let playing = preview.snapshot();
        assert_eq!(playing.state, PreviewState::Playing);
        let starts = fake_audio.starts();
        assert_eq!(starts.len(), 1);
        let (generation, token, start_sample) = starts[0];
        assert_eq!(start_sample, 0);
        assert_eq!(generation, playing.generation);

        // 预解码队列有界：设备不消费时最多填满 max_queue，解码线程阻塞而非越界。
        assert!(
            wait_for(2000, || fake_audio.queued_len() == 2),
            "queued={} pcm={} starts={:?}",
            fake_audio.queued_len(),
            media.pcm_request_count(),
            fake_audio.starts()
        );
        let queued = fake_audio.queued_blocks();
        assert_eq!(queued[0].start_sample, 0);
        assert_eq!(queued[1].start_sample, 1024);
        assert!(queued.iter().all(|block| block.generation == generation
            && block.token == token
            && block.frames() <= STREAM_BLOCK_FRAMES));
        let requests_before = media.pcm_request_count();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(fake_audio.queued_len(), 2);
        assert_eq!(media.pcm_request_count(), requests_before);
        assert!(fake_audio.drain_one().is_some());
        assert!(wait_for(2000, || fake_audio.queued_len() == 2));
        let later = fake_audio.queued_blocks();
        assert_eq!(later[1].start_sample, 2048);

        // 设备实际播放位置同步。
        fake_audio.set_position(generation, token, 24_000);
        let synced = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.position == r(1, 2) && frame_output_time(snapshot) == Some(r(1, 2))
        });
        assert_eq!(synced.state, PreviewState::Playing);
        // 旧代次/旧令牌回调必须忽略且不能回跳。
        fake_audio.set_position(generation, token.wrapping_sub(1), 2_000_000);
        preview.shared.cv.notify_all();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(preview.snapshot().position, r(1, 2));
        fake_audio.set_position(generation.wrapping_add(9), token, 2_000_000);
        preview.shared.cv.notify_all();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(preview.snapshot().position, r(1, 2));
        // 恢复当前令牌位置以便暂停在 0.5s。
        fake_audio.set_position(generation, token, 24_000);

        preview.pause().unwrap();
        assert!(fake_audio.pauses() >= 1);
        assert_eq!(preview.snapshot().state, PreviewState::Paused);
        assert_eq!(preview.snapshot().position, r(1, 2));
        fake_audio.set_position(generation, token, 48_000);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(preview.snapshot().position, r(1, 2));

        preview.play().unwrap();
        let resumed_starts = fake_audio.starts();
        assert_eq!(resumed_starts.len(), 2);
        let (resumed_gen, resumed_token, resumed_start) = resumed_starts[1];
        assert_eq!(resumed_gen, generation);
        assert_eq!(resumed_start, 24_000);
        assert_ne!(resumed_token, token);
        // 续播预解码从暂停样本重新开始，旧令牌块已清空。
        assert!(
            wait_for(2000, || {
                fake_audio.queued_blocks().first().map_or(false, |block| {
                    block.generation == resumed_gen
                        && block.token == resumed_token
                        && block.start_sample == 24_000
                })
            }),
            "resumed_gen={resumed_gen} token={resumed_token} queued={:?}",
            fake_audio
                .queued_blocks()
                .iter()
                .map(|b| (b.generation, b.token, b.start_sample))
                .collect::<Vec<_>>()
        );
        assert!(fake_audio
            .queued_blocks()
            .iter()
            .all(|block| block.generation == resumed_gen && block.token == resumed_token));
        fake_audio.advance_position(24_000);
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing && snapshot.position == r(1, 1)
        });
        // 音频自然走到 EOF：停止播放并显示 EOF。
        fake_audio.set_position(resumed_gen, resumed_token, 4 * 48_000);
        let ended = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Paused
                && matches!(&snapshot.display, PreviewDisplay::Eof { .. })
        });
        assert_eq!(ended.position, r(4, 1));
        assert_eq!(ended.error, None);
        assert!(fake_audio.pauses() >= 2);
        drop(preview);
        assert!(fake_audio.closes() >= 1);
        assert_eq!(media.reader_stats().1, 0);
    }

    #[test]
    fn playing_seek_restarts_audio_anchor_and_drops_old_generation() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(4, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-seek-audio.mp4",
            FakeSpec::new(5, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(4, 1), r(1, 1)).unwrap();
        let fake_audio = FakeAudio::new(4);
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        preview.play().unwrap();
        let before = preview.snapshot();
        let (old_gen, old_token, _) = fake_audio.starts()[0];
        assert_eq!(old_gen, before.generation);
        assert!(wait_for(2000, || fake_audio.queued_len() > 0));
        preview.seek(&r(1, 2)).unwrap();
        let after = preview.snapshot();
        assert_eq!(after.state, PreviewState::Playing);
        assert_eq!(after.position, r(1, 2));
        assert_eq!(after.generation, before.generation + 1);
        let starts = fake_audio.starts();
        assert_eq!(starts.len(), 2);
        let (new_gen, new_token, new_start) = starts[1];
        assert_eq!(new_gen, after.generation);
        assert_ne!(new_token, old_token);
        assert_eq!(new_start, 24_000);
        assert!(wait_for(2000, || {
            let blocks = fake_audio.queued_blocks();
            !blocks.is_empty()
                && blocks.iter().all(|block| {
                    block.generation == new_gen
                        && block.token == new_token
                        && block.start_sample >= 24_000
                })
        }));
        fake_audio.set_position(new_gen, new_token, 72_000);
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing
                && snapshot.position == r(3, 2)
                && frame_output_time(snapshot) == Some(r(3, 2))
        });
        assert!(fake_audio
            .queued_blocks()
            .iter()
            .all(|block| block.generation == new_gen && block.token == new_token));
        preview.stop();
    }

    #[test]
    fn edit_and_zoom_bump_generation_and_discard_old_audio_and_frame() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-edit.mp4",
            FakeSpec::new(4, 16, 8),
        );
        let mut timeline = Timeline::new();
        timeline
            .append(source.clone(), r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let fake_audio = FakeAudio::new(4);
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        preview.play().unwrap();
        let before = preview.snapshot();
        assert!(wait_for(2000, || fake_audio.queued_len() > 0));
        let old_starts = fake_audio.starts();
        let (old_gen, old_token, _) = old_starts[0];
        assert_eq!(old_gen, before.generation);

        let crop = NormRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let mut edited = Timeline::new();
        edited.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        edited.set_crop(Some(crop)).unwrap();
        preview.update_timeline(&edited).unwrap();
        let after_edit = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.generation > before.generation
                && matches!(&snapshot.display, PreviewDisplay::Frame(frame)
                    if frame.generation == snapshot.generation && frame.layout.crop == crop)
        });
        assert_eq!(after_edit.generation, before.generation + 1);
        assert_eq!(after_edit.error, None);
        let edit_starts = fake_audio.starts();
        assert_eq!(edit_starts.len(), 2);
        let (edit_gen, edit_token, edit_start) = edit_starts[1];
        assert_eq!(edit_gen, after_edit.generation);
        assert_ne!(edit_token, old_token);
        assert_eq!(edit_start, 0);
        assert!(wait_for(2000, || {
            !fake_audio.queued_blocks().is_empty()
                && fake_audio
                    .queued_blocks()
                    .iter()
                    .all(|block| block.generation == edit_gen && block.token == edit_token)
        }));

        let new_canvas = preview.update_viewport(320, 180).unwrap();
        let after_zoom = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.generation > after_edit.generation
                && matches!(&snapshot.display, PreviewDisplay::Frame(frame)
                    if frame.generation == snapshot.generation
                        && frame.canvas == new_canvas
                        && frame.frame.bgra.len() == 320 * 180 * 4)
        });
        assert_eq!(after_zoom.generation, after_edit.generation + 1);
        assert_eq!(after_zoom.canvas, new_canvas);
        let zoom_starts = fake_audio.starts();
        assert_eq!(zoom_starts.len(), 3);
        let (zoom_gen, zoom_token, _) = zoom_starts[2];
        assert_eq!(zoom_gen, after_zoom.generation);
        assert_ne!(zoom_token, edit_token);
        assert!(wait_for(2000, || {
            !fake_audio.queued_blocks().is_empty()
                && fake_audio
                    .queued_blocks()
                    .iter()
                    .all(|block| block.generation == zoom_gen && block.token == zoom_token)
        }));
        preview.stop();
        drop(preview);
        assert_eq!(media.reader_stats().1, 0);
        assert!(fake_audio.stops() >= 1);
    }

    #[test]
    fn real_errors_clear_frame_stop_and_report() {
        // 画面错误：清画面、停止并上报，下一次显式命令可恢复。
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(&mut table, &source, "fake-err.mp4", FakeSpec::new(9, 8, 8));
        let mut timeline = Timeline::new();
        timeline
            .append(source.clone(), r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let table = Arc::new(table);
        let config = PreviewConfig {
            audio_enabled: false,
            ..PreviewConfig::default()
        };
        let preview = build_preview(
            Arc::clone(&table),
            &media,
            &timeline,
            160,
            90,
            config,
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        media.set_frame_error(Some(MediaError::Corrupt("模拟坏帧".to_string())));
        preview.seek(&r(1, 2)).unwrap();
        let failed = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Error
        });
        assert!(matches!(failed.display, PreviewDisplay::Cleared));
        assert!(failed
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("模拟坏帧"));
        assert!(preview.take_error().is_some());
        assert!(preview.take_error().is_none());
        media.set_frame_error(None);
        preview.seek(&r(1, 4)).unwrap();
        let recovered = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_)) && snapshot.error.is_none()
        });
        assert_eq!(recovered.position, r(1, 4));
        drop(preview);

        // 音频解码错误：同样清画面停止上报。
        let media2 = FakeMedia::new();
        let mut table2 = AssetTable::new();
        let source2 = Source::cfr("clip2", r(2, 1), FrameRate::Fps30).unwrap();
        media2.register(
            &mut table2,
            &source2,
            "fake-err-audio.mp4",
            FakeSpec::new(9, 8, 8),
        );
        let mut timeline2 = Timeline::new();
        timeline2
            .append(source2, r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let fake_audio = FakeAudio::new(4);
        let preview2 = build_preview(
            Arc::new(table2),
            &media2,
            &timeline2,
            160,
            90,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview2, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        media2.set_pcm_error(Some(MediaError::Corrupt("模拟坏音频".to_string())));
        preview2.play().unwrap();
        let failed_audio = wait_snapshot(&preview2, 2000, |snapshot| {
            snapshot.state == PreviewState::Error
        });
        assert!(matches!(failed_audio.display, PreviewDisplay::Cleared));
        assert!(failed_audio
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("模拟坏音频"));
        assert_eq!(preview2.snapshot().state, PreviewState::Error);
        drop(preview2);

        // 音频设备错误：同样清画面停止上报。
        let media3 = FakeMedia::new();
        let mut table3 = AssetTable::new();
        let source3 = Source::cfr("clip3", r(2, 1), FrameRate::Fps30).unwrap();
        media3.register(
            &mut table3,
            &source3,
            "fake-err-device.mp4",
            FakeSpec::new(9, 8, 8),
        );
        let mut timeline3 = Timeline::new();
        timeline3
            .append(source3, r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let fake_audio3 = FakeAudio::new(4);
        let preview3 = build_preview(
            Arc::new(table3),
            &media3,
            &timeline3,
            160,
            90,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio3)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview3, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        preview3.play().unwrap();
        fake_audio3.trigger_error(PlaybackAudioError::Device("模拟设备丢失".to_string()));
        preview3.shared.cv.notify_all();
        let failed_device = wait_snapshot(&preview3, 2000, |snapshot| {
            snapshot.state == PreviewState::Error
        });
        assert!(matches!(failed_device.display, PreviewDisplay::Cleared));
        assert!(failed_device
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("模拟设备丢失"));
        drop(preview3);
    }

    #[test]
    fn stop_is_non_blocking_and_drop_releases_threads_and_decoders() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(&mut table, &source, "fake-stop.mp4", FakeSpec::new(1, 8, 8));
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let gate = FrameGate::new();
        media.set_gate(Some(Arc::clone(&gate)));
        gate.arm();
        preview.seek(&r(1, 1)).unwrap();
        assert!(gate.wait_entered(2000));
        let started = Instant::now();
        preview.stop();
        let stopped_elapsed = started.elapsed();
        assert!(
            stopped_elapsed < Duration::from_millis(100),
            "stop 不应阻塞 UI：{stopped_elapsed:?}"
        );
        let stopped = preview.snapshot();
        assert_eq!(stopped.state, PreviewState::Stopped);
        assert!(matches!(stopped.display, PreviewDisplay::Cleared));
        assert!(matches!(preview.play(), Err(PreviewError::Stopped)));
        assert!(media.reader_stats().1 >= 1);
        gate.release();
        preview.close();
        assert_eq!(media.reader_stats().1, 0);
    }

    #[test]
    fn decoder_session_lru_bounds_live_readers() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let mut timeline = Timeline::new();
        for index in 0..3u8 {
            let source = Source::cfr(format!("clip-{index}"), r(1, 1), FrameRate::Fps30).unwrap();
            let path = format!("fake-lru-{index}.mp4");
            media.register(&mut table, &source, &path, FakeSpec::new(index + 1, 8, 8));
            timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        }
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            64,
            36,
            PreviewConfig {
                audio_enabled: false,
                max_active_decoders: 1,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        for (index, target) in [r(1, 2), r(3, 2), r(5, 2)].into_iter().enumerate() {
            preview.seek(&target).unwrap();
            wait_snapshot(&preview, 2000, |snapshot| {
                snapshot.position == target
                    && matches!(&snapshot.display, PreviewDisplay::Frame(frame)
                        if frame.output_time == target)
            });
            let (_, live, max_live) = media.reader_stats();
            assert_eq!(max_live, 1, "第 {index} 次 seek 后活跃解码器越界");
            assert_eq!(live, 1);
        }
        drop(preview);
        let (_, live, max_live) = media.reader_stats();
        assert_eq!(live, 0);
        assert_eq!(max_live, 1);
    }

    #[test]
    fn stale_frame_error_after_seek_is_discarded() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(10, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-stale-error.mp4",
            FakeSpec::new(1, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let gate = FrameGate::new();
        media.set_gate(Some(Arc::clone(&gate)));
        gate.arm();
        media.set_frame_error_once(Some(MediaError::Corrupt("旧代次帧错误".to_string())));
        preview.seek(&r(1, 1)).unwrap();
        assert!(gate.wait_entered(2000));
        for second in 2..=5 {
            preview.seek(&r(second, 1)).unwrap();
        }
        let latest_generation = preview.snapshot().generation;
        gate.release();
        let snapshot = wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(frame)
                if frame.generation == snapshot.generation
                    && snapshot.generation == latest_generation
                    && frame.output_time == r(5, 1))
        });
        assert_eq!(snapshot.state, PreviewState::Paused);
        assert_eq!(snapshot.error, None);
        assert_eq!(frame_output_time(&snapshot), Some(r(5, 1)));
    }

    #[test]
    fn old_fail_pause_cannot_pause_new_playback() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-fail-pause.mp4",
            FakeSpec::new(3, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let fake_audio = FakeAudio::new(4);
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let gate = FrameGate::new();
        fake_audio.set_pause_gate(Some(Arc::clone(&gate)));
        gate.arm();
        media.set_frame_error(Some(MediaError::Corrupt("触发旧失败".to_string())));
        preview.seek(&r(1, 2)).unwrap();
        assert!(gate.wait_entered(2000), "失败路径未调用旧暂停");
        media.set_frame_error(None);

        let play_done = Arc::new(AtomicBool::new(false));
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let result = preview.play();
                play_done.store(true, Ordering::SeqCst);
                result
            });
            thread::sleep(Duration::from_millis(30));
            let finished_before_release = play_done.load(Ordering::SeqCst);
            let starts_before_release = fake_audio.starts().len();
            gate.release();
            let play_result = handle.join().unwrap();
            assert!(
                !finished_before_release,
                "旧失败暂停完成前新 play 不得取得状态锁启动新播放"
            );
            assert_eq!(starts_before_release, 0);
            play_result.unwrap();
        });

        let snapshot = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing
                && snapshot.error.is_none()
                && frame_output_time(snapshot) == Some(r(1, 2))
        });
        assert_eq!(snapshot.position, r(1, 2));
        assert_eq!(fake_audio.starts().len(), 1);
        assert!(
            fake_audio.is_playing(),
            "旧失败暂停不得在新播放启动后关闭音频"
        );
        preview.stop();
    }

    #[test]
    fn old_eof_pause_cannot_pause_new_playback() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-eof-pause.mp4",
            FakeSpec::new(4, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let fake_audio = FakeAudio::new(4);
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        preview.play().unwrap();
        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing
        });
        let (generation, token, _) = fake_audio.starts()[0];

        let gate = FrameGate::new();
        fake_audio.set_pause_gate(Some(Arc::clone(&gate)));
        gate.arm();
        fake_audio.set_position(generation, token, 2 * 48_000);
        preview.shared.cv.notify_all();
        assert!(gate.wait_entered(2000), "EOF 路径未调用旧暂停");

        let play_done = Arc::new(AtomicBool::new(false));
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let result = preview.play();
                play_done.store(true, Ordering::SeqCst);
                result
            });
            thread::sleep(Duration::from_millis(30));
            assert!(
                !play_done.load(Ordering::SeqCst),
                "旧 EOF 暂停完成前新 play 不得取得状态锁启动新播放"
            );
            assert_eq!(fake_audio.starts().len(), 1);
            gate.release();
            handle.join().unwrap().unwrap();
        });

        wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.state == PreviewState::Playing && snapshot.error.is_none()
        });
        assert_eq!(fake_audio.starts().len(), 2);
        assert!(
            fake_audio.is_playing(),
            "旧 EOF 暂停不得在新播放启动后关闭音频"
        );
        preview.stop();
    }

    #[test]
    fn last_play_is_decoupled_from_notify_registration() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("clip", r(2, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-no-notify.mp4",
            FakeSpec::new(2, 8, 8),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::Frame(_))
        });
        let before = media.frame_requests().len();
        preview.play().unwrap();
        assert!(wait_for(2000, || media.frame_requests().len() == before + 1));
        for _ in 0..20 {
            preview.shared.cv.notify_all();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            media.frame_requests().len(),
            before + 1,
            "未注册通知回调时同一展示帧不得被反复渲染"
        );
        preview.stop();
    }

    #[test]
    fn update_plan_switches_video_and_audio_sessions_to_new_table() {
        let media = FakeMedia::new();
        let mut table_snapshot = AssetTable::new();
        let source_a = Source::cfr("clip-a", r(4, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table_snapshot,
            &source_a,
            "fake-asset-a.mp4",
            FakeSpec::new(1, 8, 8),
        );
        let mut timeline_a = Timeline::new();
        timeline_a
            .append(source_a, r(0, 1), r(4, 1), r(1, 1))
            .unwrap();
        let table_a = Arc::new(table_snapshot.clone());
        let fake_audio = FakeAudio::new(4);
        let preview = build_preview(
            table_a,
            &media,
            &timeline_a,
            100,
            100,
            PreviewConfig {
                audio_enabled: true,
                audio_queue_blocks: 4,
                ..PreviewConfig::default()
            },
            Some(Arc::clone(&fake_audio)),
            Arc::new(FakeClock::default()),
        );
        let initial = wait_snapshot(
            &preview,
            2000,
            |snapshot| matches!(&snapshot.display, PreviewDisplay::Frame(frame) if frame.frame.bgra[0] == 1),
        );
        preview.play().unwrap();
        assert_eq!(fake_audio.starts().len(), 1);
        assert!(wait_for(2000, || {
            media
                .pcm_requests_snapshot()
                .iter()
                .any(|(path, _, _)| path == &PathBuf::from("fake-asset-a.mp4"))
        }));

        let source_b = Source::cfr("clip-b", r(4, 1), FrameRate::Fps30).unwrap();
        let mut table_b = table_snapshot;
        media.register(
            &mut table_b,
            &source_b,
            "fake-asset-b.mp4",
            FakeSpec::new(9, 8, 8),
        );
        let mut timeline_b = Timeline::new();
        timeline_b
            .append(source_b, r(0, 1), r(4, 1), r(1, 1))
            .unwrap();
        preview.update_plan(&timeline_b, Arc::new(table_b)).unwrap();
        let expected_generation = initial.generation + 1;
        let updated = wait_snapshot(&preview, 2000, |snapshot| {
            snapshot.generation == expected_generation
                && matches!(&snapshot.display, PreviewDisplay::Frame(frame)
                    if frame.generation == expected_generation && frame.frame.bgra[0] == 9)
        });
        assert_eq!(updated.state, PreviewState::Playing);
        assert_eq!(updated.error, None);
        let starts = fake_audio.starts();
        assert_eq!(starts.len(), 2);
        let (new_generation, new_token, _) = starts[1];
        assert_eq!(new_generation, expected_generation);
        assert!(wait_for(2000, || {
            let blocks = fake_audio.queued_blocks();
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|block| block.generation == new_generation && block.token == new_token)
        }));
        assert!(wait_for(2000, || {
            media
                .pcm_requests_snapshot()
                .iter()
                .any(|(path, _, _)| path == &PathBuf::from("fake-asset-b.mp4"))
        }));
        preview.stop();
    }

    #[test]
    fn gap_display_last_play_is_decoupled_from_notify_registration() {
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = Source::cfr("late", r(1, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut table,
            &source,
            "fake-gap-no-notify.mp4",
            FakeSpec::new(1, 8, 8).first_pts(5_000_000),
        );
        let mut timeline = Timeline::new();
        timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        let preview = build_preview(
            Arc::new(table),
            &media,
            &timeline,
            160,
            90,
            PreviewConfig {
                audio_enabled: false,
                ..PreviewConfig::default()
            },
            None,
            Arc::new(FakeClock::default()),
        );
        wait_snapshot(&preview, 2000, |snapshot| {
            matches!(&snapshot.display, PreviewDisplay::BeforeFirstFrame { .. })
        });
        let before = media.frame_requests().len();
        preview.play().unwrap();
        assert!(wait_for(2000, || media.frame_requests().len() > before));
        let after = media.frame_requests().len();
        for _ in 0..20 {
            preview.shared.cv.notify_all();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            media.frame_requests().len(),
            after,
            "未注册通知回调时空档展示不得被反复重试"
        );
        preview.stop();
    }
}
