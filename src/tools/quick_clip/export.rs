//! 灵键快速剪辑 P8：正式快速剪辑导出（默认 MP4 30，支持 60 与真实 QuickTime MOV）。
//! 作者：yangyang
//!
//! 口径：
//! - 导出请求在创建时冻结 `RenderPlan` 与同版本 `Arc<AssetTable>`，并校验每条片段的 `SourceId`
//!   已注册；之后时间轴或预览会话的变化不影响导出。实际编码在独立后台线程中创建自己的
//!   `AssetSession`（生产使用系统动态 Media Foundation `MediaReader`）。
//! - 固定导出画布宽高必须为正偶数（默认 `EXPORT_CANVAS`）；帧率默认 30 fps 并支持 60 fps；
//!   容器默认 MP4，MOV 在 MP4 finalize 后经 `mov::remux_with_options` 重封装为真实 `qt  ` MOV，
//!   绝不改名伪装格式。
//! - 仅导出画面，不打开音频解码器或创建 AAC 轨。音视频混合路径仅供回归测试显式启用。
//! - 视频时间戳按绝对帧序号换算为 100 ns，时长取相邻端点差，避免舍入漂移。
//! - 输出先在目标同目录生成唯一临时文件，编码完成后无覆盖发布：Windows 用同目录
//!   `MoveFileExW` 原子移动（不带 REPLACE_EXISTING），其他平台同目录硬链接后删除临时源；
//!   5/32 限时退避且可取消，取消与最终提交通过原子闸门互斥，完成由 join 返回；
//!   任意失败/取消清理临时文件，无法清理的残留路径显式上报，绝不删除目标目录或输入素材。
//! - finalize 后独立解析实际 MP4（及 MOV 输出）的 ftyp、轨道 handler、mdhd、stts/ctts、stsz、
//!   stsc、stco/co64、mdat 范围与 elst，核对视频轨数量、样本表和实际呈现时长。
//! - Windows 生产路径复用录屏的动态 MF Mp4Writer，原录屏的音频选项不变。
//!
//! 独立验证：独占临时目录用 `#[path]` 引入本目录真实模块，宿主注入模拟 `MediaOpener` 与
//! `EncoderBackend` 运行单测，并在 x86_64-pc-windows-gnu 目标以 `-D warnings` 联编生产适配层。

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::assets::AssetTable;
use super::audio::PcmSource;
use super::effects::{Canvas, EXPORT_CANVAS};
use super::mov::{self, AudioEditSpec, MovError, RemuxOptions, RemuxReport, TrackKind};
use super::render::{RenderError, RenderPlan, VideoFrameSource};
use super::timeline::{FrameRate, SourceId, Timeline, SAMPLE_RATE};

#[cfg(windows)]
use super::assets::AssetSession;
#[cfg(windows)]
use crate::{core::config::RecordQuality, tools::record::mp4::win_mp4::Mp4Writer};

const TICKS_PER_SECOND_100NS: u64 = 10_000_000;
const TEMP_PREFIX: &str = ".keymint-quickclip";
const RETRY_DELAYS_MS: [u64; 3] = [20, 50, 100];
const AUDIO_CHANNELS: usize = 2;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

// ── 公开选项、进度与错误 ────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    Mp4,
    Mov,
}

impl Default for ExportFormat {
    fn default() -> Self {
        Self::Mp4
    }
}

/// 导出设置：默认 MP4、30 fps、固定 1080p 偶数画布。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportSettings {
    pub format: ExportFormat,
    pub fps: FrameRate,
    pub canvas: Canvas,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            format: ExportFormat::Mp4,
            fps: FrameRate::Fps30,
            canvas: EXPORT_CANVAS,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportStage {
    Preparing,
    EncodingVideo,
    EncodingAudio,
    Finalizing,
    Remuxing,
    Publishing,
    /// 供调用方标记 `ExportHandle::join` 成功，工作线程不会发出此进度。
    #[cfg(test)]
    Done,
}

/// 导出进度快照；帧/样本计数均为全片绝对口径（48k 样本按每声道帧计）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportProgress {
    pub stage: ExportStage,
    pub video_frames_done: u64,
    pub video_frames_total: u64,
    pub audio_samples_done: u64,
    pub audio_samples_total: u64,
}

#[derive(Debug)]
pub enum ExportError {
    /// 渲染计划、源读取、遮挡/马赛克或音频渲染失败（原样保留具体原因）。
    Render(RenderError),
    /// 时间轴没有任何可导出的视频帧或音频样本。
    EmptyPlan,
    /// 冻结计划引用的素材 ID 未在同一份素材表中注册。
    MissingAsset(SourceId),
    InvalidOutputPath { path: PathBuf, reason: String },
    /// 输出目标与某个已注册源素材指向同一路径，禁止破坏原件。
    TargetIsSource { path: PathBuf },
    /// 输出目标已存在（含目录、符号链接）；拒绝覆盖。
    TargetConflict { path: PathBuf },
    Cancelled,
    CancelTokenUsed,
    /// 后台压缩/编码器打开失败。
    EncoderOpen(String),
    /// 编码样本写入失败。
    EncoderWrite(String),
    /// 编码器 finalize 失败或 finalize 后未产生非空普通 MP4 临时文件。
    EncoderFinalize(String),
    /// MP4 -> MOV 重封装失败（非缺失可信延迟类）。
    Remux(MovError),
    /// 输入 MP4 无可信 `elst` 且未提供实机验证过的 priming 帧数。
    MissingTrustedAudioTiming(String),
    /// MOV 音频 `elst` 与有效 48k PCM 帧数/报告不一致。
    AudioEditMismatch(String),
    /// 输出 MOV 结构或非音频属性校验失败（含非 `qt  ` 品牌）。
    MovVerification(String),
    /// 输出 MP4 结构或样本表/音轨校验失败。
    Mp4Verification(String),
    /// 主流程失败且临时文件无法清理；`paths` 为实际残留路径。
    ResidualTempFiles {
        paths: Vec<PathBuf>,
        cause: Box<ExportError>,
    },
    VideoEndedEarly { expected: u64, produced: u64 },
    AudioEndedEarly { expected: u64, produced: u64 },
    AudioSubmittedMismatch { expected: u64, submitted: u64 },
    InvalidAudioBlock { frames: usize, samples: usize },
    InvalidAudioSample { frame: u64 },
    TimestampOverflow,
    NonMonotonicTimestamp {
        stream: &'static str,
        previous: i64,
        current: i64,
    },
    Io {
        action: &'static str,
        path: PathBuf,
        error: io::Error,
    },
    ThreadStart(io::Error),
    WorkerPanicked,
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render(error) => write!(f, "导出渲染失败：{error}"),
            Self::EmptyPlan => write!(f, "时间轴为空，无法导出"),
            Self::MissingAsset(source_id) => write!(f, "素材 #{source_id} 未注册到素材表"),
            Self::InvalidOutputPath { path, reason } => {
                write!(f, "导出输出路径「{}」非法：{reason}", path.display())
            }
            Self::TargetIsSource { path } => {
                write!(f, "导出目标「{}」与源素材相同，禁止破坏原件", path.display())
            }
            Self::TargetConflict { path } => {
                write!(f, "导出目标「{}」已存在，拒绝覆盖", path.display())
            }
            Self::Cancelled => write!(f, "导出已取消"),
            Self::CancelTokenUsed => write!(f, "导出取消令牌已绑定到一次启动，不能复用"),
            Self::EncoderOpen(message) => write!(f, "无法初始化 MP4 编码器：{message}"),
            Self::EncoderWrite(message) => write!(f, "写入编码样本失败：{message}"),
            Self::EncoderFinalize(message) => write!(f, "完成 MP4 封装失败：{message}"),
            Self::Remux(error) => write!(f, "重封装失败：{error}"),
            Self::MissingTrustedAudioTiming(message) => write!(
                f,
                "导出缺少可信音频编码延迟（priming）且输入 MP4 无可用 elst，拒绝猜测固定值：{message}"
            ),
            Self::AudioEditMismatch(message) => write!(f, "音频 elst 校验失败：{message}"),
            Self::MovVerification(message) => write!(f, "输出 MOV 校验失败：{message}"),
            Self::Mp4Verification(message) => write!(f, "输出 MP4 校验失败：{message}"),
            Self::ResidualTempFiles { paths, cause } => write!(
                f,
                "导出失败（{cause}），且无法清理临时文件：{}",
                paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("、")
            ),
            Self::VideoEndedEarly { expected, produced } => {
                write!(f, "视频帧提前结束：计划 {expected} 帧，仅取得 {produced} 帧")
            }
            Self::AudioEndedEarly { expected, produced } => {
                write!(f, "音频提前结束：计划 {expected} 样本，仅取得 {produced} 样本")
            }
            Self::AudioSubmittedMismatch { expected, submitted } => write!(
                f,
                "音频提交样本数与有效帧数不一致：有效 {expected}，成功提交 {submitted}"
            ),
            Self::InvalidAudioBlock { frames, samples } => write!(
                f,
                "音频渲染块非法：{frames} 帧应对应 {} 个交错样本，实际 {samples}",
                frames * AUDIO_CHANNELS
            ),
            Self::InvalidAudioSample { frame } => {
                write!(f, "音频渲染在样本帧 {frame} 返回非有限值")
            }
            Self::TimestampOverflow => write!(f, "绝对帧/样本换算为 100ns 时间戳时溢出"),
            Self::NonMonotonicTimestamp {
                stream,
                previous,
                current,
            } => write!(
                f,
                "{stream} 时间戳非严格递增：上一值 {previous}，当前值 {current}"
            ),
            Self::Io {
                action,
                path,
                error,
            } => write!(f, "{action}「{}」失败：{error}", path.display()),
            Self::ThreadStart(error) => write!(f, "无法启动导出线程：{error}"),
            Self::WorkerPanicked => write!(f, "导出线程异常中止"),
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Render(error) => Some(error),
            Self::Remux(error) => Some(error),
            Self::ResidualTempFiles { cause, .. } => Some(cause),
            Self::Io { error, .. } | Self::ThreadStart(error) => Some(error),
            _ => None,
        }
    }
}

impl From<RenderError> for ExportError {
    fn from(error: RenderError) -> Self {
        Self::Render(error)
    }
}

// ── 取消、编码器注入边界与冻结请求 ──────────────────────────────────────────

const CANCEL_REQUESTED: u8 = 0x1;
const COMMIT_ATTEMPT: u8 = 0x2;
const COMMITTED: u8 = 0x4;
const TOKEN_USED: u8 = 0x8;

/// 取消令牌同时充当最终提交闸门：`begin_commit_attempt` 与 `cancel` 通过同一原子状态
/// 线性化，保证取消与最终发布互斥；重试退避期间仍可取消，提交成功后取消不再生效。
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    state: Arc<AtomicU8>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    fn claim(&self) -> Result<(), ExportError> {
        if self.state.fetch_or(TOKEN_USED, Ordering::AcqRel) & TOKEN_USED != 0 {
            return Err(ExportError::CancelTokenUsed);
        }
        Ok(())
    }

    pub fn cancel(&self) {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if state & (CANCEL_REQUESTED | COMMITTED) != 0 {
                return;
            }
            if self
                .state
                .compare_exchange(
                    state,
                    state | CANCEL_REQUESTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        let state = self.state.load(Ordering::Acquire);
        state & CANCEL_REQUESTED != 0 && state & COMMITTED == 0
    }

    #[cfg(test)]
    pub fn is_committed(&self) -> bool {
        self.state.load(Ordering::Acquire) & COMMITTED != 0
    }

    fn begin_commit_attempt(&self) -> Result<(), PublishAttemptError> {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if state & COMMITTED != 0 {
                return Err(PublishAttemptError::TokenUsed);
            }
            if state & CANCEL_REQUESTED != 0 {
                return Err(PublishAttemptError::Cancelled);
            }
            if state & COMMIT_ATTEMPT != 0 {
                thread::yield_now();
                continue;
            }
            if self
                .state
                .compare_exchange(
                    state,
                    state | COMMIT_ATTEMPT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    fn end_commit_attempt(&self, succeeded: bool) {
        loop {
            let state = self.state.load(Ordering::Acquire);
            let next = if succeeded {
                (state | COMMITTED) & !(COMMIT_ATTEMPT | CANCEL_REQUESTED)
            } else {
                state & !COMMIT_ATTEMPT
            };
            if self
                .state
                .compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }
}

/// 传给编码后端的临时路径；后端只写这两个尚未存在的同目录临时文件，不得自行发布/覆盖目标。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub with_audio: bool,
    /// Media Foundation SinkWriter 原始输出临时路径（未预创建）。
    pub temp_path: PathBuf,
    /// 编码器 finalize 后的受控 MP4 暂存路径（未预创建），供导出校验/发布。
    pub stage_path: PathBuf,
}

pub trait ClipEncoder {
    fn write_video_bgra(&mut self, bgra: &[u8], pts_100ns: i64) -> Result<(), String>;

    /// 显式视频样本时长版本；默认回退旧接口以兼容既有注入实现，生产实现写入显式时长。
    fn write_video_bgra_with_duration(
        &mut self,
        bgra: &[u8],
        pts_100ns: i64,
        _duration_100ns: i64,
    ) -> Result<(), String> {
        self.write_video_bgra(bgra, pts_100ns)
    }

    fn write_audio_pcm16(
        &mut self,
        pcm16: &[i16],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<(), String>;

    fn finish(self) -> Result<(), String>;
}

pub trait EncoderBackend {
    type Encoder: ClipEncoder;

    fn open(&self, spec: &EncoderSpec) -> Result<Self::Encoder, String>;
}

/// 冻结后的导出请求：创建时克隆时间轴快照并校验素材表版本与输出目标。
#[derive(Debug)]
pub struct ExportRequest {
    plan: RenderPlan,
    assets: Arc<AssetTable>,
    output: PathBuf,
    settings: ExportSettings,
    with_audio: bool,
    trusted_priming_frames: Option<u64>,
}

impl ExportRequest {
    pub fn new(
        timeline: &Timeline,
        assets: Arc<AssetTable>,
        output: impl Into<PathBuf>,
        settings: ExportSettings,
    ) -> Result<Self, ExportError> {
        let canvas = Canvas::export(settings.canvas.width, settings.canvas.height)
            .map_err(|error| ExportError::Render(RenderError::Effect(error)))?;
        let settings = ExportSettings { canvas, ..settings };
        let plan = RenderPlan::new(timeline)?;
        let video_frames = plan.frame_count(settings.fps)?;
        if video_frames == 0 {
            return Err(ExportError::EmptyPlan);
        }
        for segment in plan.segments() {
            if assets.get(segment.source.id()).is_none() {
                return Err(ExportError::MissingAsset(segment.source.id()));
            }
        }
        let output = output.into();
        validate_output_target(&output, &assets)?;
        Ok(Self {
            plan,
            assets,
            output,
            settings,
            with_audio: false,
            trusted_priming_frames: None,
        })
    }

    #[cfg(test)]
    pub(super) fn with_test_audio(mut self) -> Self {
        self.with_audio = true;
        self
    }

    #[cfg(test)]
    /// 仅传入通过当前编码路径的无编辑 AAC 脉冲校准所得的 priming 帧数。
    /// 缺失 elst 时 MP4/MOV 均据此构造精确编辑；缺少校准时两者均拒绝发布。
    pub fn with_trusted_audio_priming(mut self, priming_frames: u64) -> Self {
        self.trusted_priming_frames = Some(priming_frames);
        self
    }

    #[cfg(test)]
    pub fn plan(&self) -> &RenderPlan {
        &self.plan
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportReport {
    pub path: PathBuf,
    pub format: ExportFormat,
    pub fps: FrameRate,
    pub canvas: Canvas,
    pub video_frames: u64,
    pub audio_valid_samples: u64,
    pub audio_submitted_samples: u64,
    /// 计划帧数按绝对帧端点换算的 100ns 时长（非整数秒取整）。
    pub video_duration_100ns: i64,
    /// 有效 48k 样本端点换算的 100ns 时长（非整数秒取整）。
    pub audio_duration_100ns: i64,
    pub file_bytes: u64,
    /// MOV 输出的重封装报告；MP4 为 None。
    pub mov: Option<RemuxReport>,
    /// 导出成功但临时文件重试清理后仍残留的路径；正常为空。
    pub residual_paths: Vec<PathBuf>,
}

pub struct ExportHandle {
    join: JoinHandle<Result<ExportReport, ExportError>>,
}

impl ExportHandle {
    pub fn join(self) -> Result<ExportReport, ExportError> {
        match self.join.join() {
            Ok(result) => result,
            Err(_) => Err(ExportError::WorkerPanicked),
        }
    }
}

/// 宿主注入入口：在独立后台线程中用 `open_session` 创建导出自己的会话，并调用注入编码后端。
pub fn start_export_with<S, F, B, P>(
    request: ExportRequest,
    cancel: CancelToken,
    open_session: F,
    backend: B,
    progress: P,
) -> Result<ExportHandle, ExportError>
where
    S: VideoFrameSource + PcmSource,
    F: FnOnce(Arc<AssetTable>) -> S + Send + 'static,
    B: EncoderBackend + Send + 'static,
    P: FnMut(ExportProgress) + Send + 'static,
{
    // 所有克隆共享一次启动资格，包括失败或已取消的启动。
    cancel.claim()?;
    validate_output_target(&request.output, &request.assets)?;
    let worker_cancel = cancel.clone();
    let join = thread::Builder::new()
        .name("keymint-quickclip-export".to_string())
        .spawn(move || run_export(request, &worker_cancel, open_session, backend, progress))
        .map_err(ExportError::ThreadStart)?;
    Ok(ExportHandle { join })
}

/// Windows 生产入口：后台线程内创建独立系统 `AssetSession`，并复用录屏动态 MF `Mp4Writer`。
#[cfg(windows)]
pub fn start_export(
    request: ExportRequest,
    cancel: CancelToken,
    progress: impl FnMut(ExportProgress) + Send + 'static,
) -> Result<ExportHandle, ExportError> {
    let opener = super::assets::SystemMediaOpener { with_audio: request.with_audio };
    start_export_with(
        request,
        cancel,
        move |table| AssetSession::with_opener(table, opener),
        SystemEncoderBackend,
        progress,
    )
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemEncoderBackend;

#[cfg(windows)]
pub struct SystemMp4Encoder {
    writer: Mp4Writer,
    stage_path: PathBuf,
}

#[cfg(windows)]
impl EncoderBackend for SystemEncoderBackend {
    type Encoder = SystemMp4Encoder;

    fn open(&self, spec: &EncoderSpec) -> Result<Self::Encoder, String> {
        let width = i32::try_from(spec.width)
            .map_err(|_| format!("导出画布宽度 {} 超出编码器范围", spec.width))?;
        let height = i32::try_from(spec.height)
            .map_err(|_| format!("导出画布高度 {} 超出编码器范围", spec.height))?;
        let writer = unsafe {
            Mp4Writer::open(
                spec.temp_path.clone(),
                spec.stage_path.clone(),
                width,
                height,
                spec.fps,
                RecordQuality::Hd,
                spec.with_audio,
            )?
        };
        Ok(SystemMp4Encoder {
            writer,
            stage_path: spec.stage_path.clone(),
        })
    }
}

#[cfg(windows)]
impl ClipEncoder for SystemMp4Encoder {
    fn write_video_bgra(&mut self, bgra: &[u8], pts_100ns: i64) -> Result<(), String> {
        unsafe { self.writer.write_video_bgra(bgra, pts_100ns) }
    }

    fn write_video_bgra_with_duration(
        &mut self,
        bgra: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<(), String> {
        unsafe {
            self.writer
                .write_video_bgra_with_duration(bgra, pts_100ns, duration_100ns)
        }
    }

    fn write_audio_pcm16(
        &mut self,
        pcm16: &[i16],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<(), String> {
        unsafe {
            self.writer
                .write_audio_pcm16(pcm16, pts_100ns, duration_100ns)
        }
    }

    fn finish(self) -> Result<(), String> {
        let stage_path = self.stage_path;
        let (path, _bytes, _rounded_duration_secs) = unsafe { self.writer.finish()? };
        if path != stage_path {
            return Err(format!(
                "MP4 编码器发布路径异常：期望「{}」，实际「{}」",
                stage_path.display(),
                path.display()
            ));
        }
        Ok(())
    }
}

// ── 导出编排 ────────────────────────────────────────────────────────────────

fn run_export<S, F, B, P>(
    request: ExportRequest,
    cancel: &CancelToken,
    open_session: F,
    backend: B,
    mut progress: P,
) -> Result<ExportReport, ExportError>
where
    S: VideoFrameSource + PcmSource,
    F: FnOnce(Arc<AssetTable>) -> S,
    B: EncoderBackend,
    P: FnMut(ExportProgress),
{
    check_cancel(cancel)?;
    let ExportRequest {
        plan,
        assets,
        output,
        settings,
        with_audio,
        trusted_priming_frames,
    } = request;
    let video_frames = plan.frame_count(settings.fps)?;
    let audio_samples = if with_audio { plan.sample_count() } else { 0 };
    if video_frames == 0 || (with_audio && audio_samples == 0) {
        return Err(ExportError::EmptyPlan);
    }
    let mut workspace = OutputWorkspace::prepare(&output, &assets, settings.format)?;
    report_progress(
        &mut progress,
        ExportStage::Preparing,
        0,
        video_frames,
        0,
        audio_samples,
    );
    check_cancel(cancel)?;
    let outcome = (|| -> Result<ExportReport, ExportError> {
    let mut session = open_session(Arc::clone(&assets));
    check_cancel(cancel)?;
    let spec = EncoderSpec {
        width: settings.canvas.width,
        height: settings.canvas.height,
        fps: settings.fps.fps(),
        with_audio,
        temp_path: workspace.raw_temp.clone(),
        stage_path: workspace.stage_path.clone(),
    };
    let mut encoder = backend.open(&spec).map_err(ExportError::EncoderOpen)?;
    check_cancel(cancel)?;

    let fps = settings.fps.fps();
    report_progress(
        &mut progress,
        ExportStage::EncodingVideo,
        0,
        video_frames,
        0,
        audio_samples,
    );
    let mut last_video_pts = None;
    for frame in 0..video_frames {
        check_cancel(cancel)?;
        let rendered = plan
            .render_export_frame(&mut session, frame, settings.fps, settings.canvas)?
            .ok_or(ExportError::VideoEndedEarly {
                expected: video_frames,
                produced: frame,
            })?;
        let pts_100ns = endpoint_100ns(frame, fps)?;
        let end_100ns = endpoint_100ns(
            frame.checked_add(1).ok_or(ExportError::TimestampOverflow)?,
            fps,
        )?;
        let duration_100ns = end_100ns
            .checked_sub(pts_100ns)
            .filter(|duration| *duration > 0)
            .ok_or(ExportError::NonMonotonicTimestamp {
                stream: "视频",
                previous: pts_100ns,
                current: end_100ns,
            })?;
        if let Some(previous) = last_video_pts {
            if pts_100ns <= previous {
                return Err(ExportError::NonMonotonicTimestamp {
                    stream: "视频",
                    previous,
                    current: pts_100ns,
                });
            }
        }
        last_video_pts = Some(pts_100ns);
        encoder
            .write_video_bgra_with_duration(&rendered.frame.bgra, pts_100ns, duration_100ns)
            .map_err(ExportError::EncoderWrite)?;
        report_progress(
            &mut progress,
            ExportStage::EncodingVideo,
            frame + 1,
            video_frames,
            0,
            audio_samples,
        );
    }
    check_cancel(cancel)?;

    if with_audio {
        report_progress(
            &mut progress,
            ExportStage::EncodingAudio,
            video_frames,
            video_frames,
            0,
            audio_samples,
        );
    }
    let mut audio_cursor = 0u64;
    let mut submitted_samples = 0u64;
    let mut last_audio_end = None;
    let mut pcm_f32 = Vec::new();
    let mut pcm16 = Vec::new();
    while audio_cursor < audio_samples {
        check_cancel(cancel)?;
        let frames = plan.render_audio_block(&mut session, audio_cursor, &mut pcm_f32)?;
        if frames == 0 {
            return Err(ExportError::AudioEndedEarly {
                expected: audio_samples,
                produced: audio_cursor,
            });
        }
        let expected_samples = frames
            .checked_mul(AUDIO_CHANNELS)
            .ok_or(ExportError::InvalidAudioBlock {
                frames,
                samples: usize::MAX,
            })?;
        if pcm_f32.len() != expected_samples {
            return Err(ExportError::InvalidAudioBlock {
                frames,
                samples: pcm_f32.len(),
            });
        }
        let frames_u64 = u64::try_from(frames).map_err(|_| ExportError::TimestampOverflow)?;
        let next_cursor = audio_cursor
            .checked_add(frames_u64)
            .filter(|next| *next <= audio_samples)
            .ok_or(ExportError::AudioEndedEarly {
                expected: audio_samples,
                produced: audio_cursor,
            })?;
        let start_pts = endpoint_100ns(audio_cursor, SAMPLE_RATE)?;
        let end_pts = endpoint_100ns(next_cursor, SAMPLE_RATE)?;
        let duration_100ns = end_pts
            .checked_sub(start_pts)
            .filter(|duration| *duration > 0)
            .ok_or(ExportError::NonMonotonicTimestamp {
                stream: "音频",
                previous: start_pts,
                current: end_pts,
            })?;
        if let Some(previous) = last_audio_end {
            if start_pts < previous {
                return Err(ExportError::NonMonotonicTimestamp {
                    stream: "音频",
                    previous,
                    current: start_pts,
                });
            }
        }
        encode_pcm16(&pcm_f32, audio_cursor, &mut pcm16)?;
        encoder
            .write_audio_pcm16(&pcm16, start_pts, duration_100ns)
            .map_err(ExportError::EncoderWrite)?;
        submitted_samples = next_cursor;
        audio_cursor = next_cursor;
        last_audio_end = Some(end_pts);
        report_progress(
            &mut progress,
            ExportStage::EncodingAudio,
            video_frames,
            video_frames,
            audio_cursor,
            audio_samples,
        );
    }
    if audio_cursor != audio_samples || submitted_samples != audio_samples {
        return Err(ExportError::AudioSubmittedMismatch {
            expected: audio_samples,
            submitted: submitted_samples,
        });
    }
    check_cancel(cancel)?;

    report_progress(
        &mut progress,
        ExportStage::Finalizing,
        video_frames,
        video_frames,
        audio_samples,
        audio_samples,
    );
    check_cancel(cancel)?;
    encoder.finish().map_err(ExportError::EncoderFinalize)?;
    let stage_meta = fs::metadata(&workspace.stage_path).map_err(|error| {
        ExportError::EncoderFinalize(format!(
            "完成封装后无法读取临时 MP4「{}」：{error}",
            workspace.stage_path.display()
        ))
    })?;
    if !stage_meta.is_file() || stage_meta.len() == 0 {
        return Err(ExportError::EncoderFinalize(format!(
            "完成封装后临时 MP4 不是非空普通文件：{}",
            workspace.stage_path.display()
        )));
    }
    let base_expectations = ContainerExpectations {
        video_frames,
        fps,
        audio_valid_samples: audio_samples,
        submitted_samples,
        trusted_priming_frames,
        require_audio_elst: false,
    };
    let output_kind = match settings.format {
        ExportFormat::Mp4 => ContainerKind::Mp4,
        ExportFormat::Mov => ContainerKind::Mov,
    };
    let stage_err = |error: ExportError| -> ExportError {
        if output_kind == ContainerKind::Mov {
            match error {
                ExportError::Mp4Verification(msg) => {
                    ExportError::Mp4Verification(format!("目标 MOV（中间 MP4 校验阶段）：{msg}"))
                }
                ExportError::AudioEditMismatch(msg) => {
                    ExportError::AudioEditMismatch(format!("目标 MOV（中间 MP4 校验阶段）：{msg}"))
                }
                other => other,
            }
        } else {
            error
        }
    };
    let stage_inspection = inspect_container(&workspace.stage_path, ContainerKind::Mp4)
        .map_err(|error| stage_err(ExportError::Mp4Verification(error)))?;
    validate_container(&stage_inspection, ContainerKind::Mp4, &base_expectations, None)
        .map_err(stage_err)?;
    let missing_audio_edit = stage_inspection.tracks.iter()
        .any(|track| track.kind == TrackKind::Audio && track.edits.is_none());
    if missing_audio_edit && trusted_priming_frames.is_none() {
        return Err(ExportError::MissingTrustedAudioTiming(format!(
            "目标 {}（中间 MP4 音轨检查阶段）：需提供当前 AAC 编码路径实测的 priming 帧数",
            output_kind.label()
        )));
    }
    let remuxed = output_kind == ContainerKind::Mov || missing_audio_edit;
    let mov_report = if remuxed {
        check_cancel(cancel)?;
        report_progress(
            &mut progress,
            ExportStage::Remuxing,
            video_frames,
            video_frames,
            audio_samples,
            audio_samples,
        );
        check_cancel(cancel)?;
        let video_edit = stage_inspection.tracks.iter().find_map(|track| {
            if track.kind == TrackKind::Video {
                track.edits_start_media_ticks()
            } else {
                None
            }
        });
        let report = remux_output(&workspace, output_kind, &base_expectations, video_edit)?;
        let inspection = inspect_container(&workspace.remux_temp, output_kind)
            .map_err(|error| verification_error(output_kind, error))?;
        let expectations = ContainerExpectations { require_audio_elst: true, ..base_expectations };
        validate_container(&inspection, output_kind, &expectations, Some(&report))?;
        (output_kind == ContainerKind::Mov).then_some(report)
    } else {
        None
    };

    check_cancel(cancel)?;
    report_progress(
        &mut progress,
        ExportStage::Publishing,
        video_frames,
        video_frames,
        audio_samples,
        audio_samples,
    );
    // 进度回调的捕获对象也在最终提交前释放。
    drop(progress);
    let video_duration_100ns = endpoint_100ns(video_frames, fps)?;
    let audio_duration_100ns = endpoint_100ns(audio_samples, SAMPLE_RATE)?;
    let publish_source = if remuxed {
        &workspace.remux_temp
    } else {
        &workspace.stage_path
    };
    let file_bytes = publish_no_overwrite(publish_source, &workspace.target, cancel)?;
    let report = ExportReport {
        path: workspace.target.clone(),
        format: settings.format,
        fps: settings.fps,
        canvas: settings.canvas,
        video_frames,
        audio_valid_samples: audio_samples,
        audio_submitted_samples: submitted_samples,
        video_duration_100ns,
        audio_duration_100ns,
        file_bytes,
        mov: mov_report,
        residual_paths: Vec::new(),
    };
    Ok(report)
    })();
    let residual_paths = workspace.cleanup();
    match outcome {
        Ok(mut report) => {
            report.residual_paths = residual_paths;
            Ok(report)
        }
        Err(error) => Err(attach_residual_paths(error, residual_paths)),
    }
}

fn attach_residual_paths(error: ExportError, residual_paths: Vec<PathBuf>) -> ExportError {
    if residual_paths.is_empty() {
        return error;
    }
    ExportError::ResidualTempFiles {
        paths: residual_paths,
        cause: Box::new(error),
    }
}

fn report_progress<P: FnMut(ExportProgress)>(
    progress: &mut P,
    stage: ExportStage,
    video_frames_done: u64,
    video_frames_total: u64,
    audio_samples_done: u64,
    audio_samples_total: u64,
) {
    progress(ExportProgress {
        stage,
        video_frames_done,
        video_frames_total,
        audio_samples_done,
        audio_samples_total,
    });
}

fn check_cancel(cancel: &CancelToken) -> Result<(), ExportError> {
    if cancel.is_cancelled() {
        Err(ExportError::Cancelled)
    } else {
        Ok(())
    }
}

/// 绝对单位端点换算 100ns：`floor(units * 10_000_000 / rate)`，相邻端点差即该区间时长。
fn endpoint_100ns(units: u64, rate: u32) -> Result<i64, ExportError> {
    if rate == 0 {
        return Err(ExportError::TimestampOverflow);
    }
    let ticks = u128::from(units)
        .checked_mul(u128::from(TICKS_PER_SECOND_100NS))
        .ok_or(ExportError::TimestampOverflow)?
        / u128::from(rate);
    i64::try_from(ticks).map_err(|_| ExportError::TimestampOverflow)
}

fn encode_pcm16(samples: &[f32], frame_start: u64, out: &mut Vec<i16>) -> Result<(), ExportError> {
    if samples.len() % AUDIO_CHANNELS != 0 {
        return Err(ExportError::InvalidAudioBlock {
            frames: samples.len() / AUDIO_CHANNELS,
            samples: samples.len(),
        });
    }
    out.clear();
    out.reserve(samples.len());
    for (index, &sample) in samples.iter().enumerate() {
        if !sample.is_finite() {
            let frame = frame_start + (index / AUDIO_CHANNELS) as u64;
            return Err(ExportError::InvalidAudioSample { frame });
        }
        let converted = (sample * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        out.push(converted);
    }
    Ok(())
}

// ── 输出路径、唯一临时文件与无覆盖发布 ──────────────────────────────────────

struct OutputWorkspace {
    target: PathBuf,
    raw_temp: PathBuf,
    stage_path: PathBuf,
    remux_temp: PathBuf,
    cleaned: bool,
}

impl OutputWorkspace {
    fn prepare(target: &Path, assets: &AssetTable, format: ExportFormat) -> Result<Self, ExportError> {
        let parent = validate_output_target(target, assets)?;
        let (raw_temp, stage_path, remux_temp) = unique_temp_paths(target, &parent, format)?;
        Ok(Self {
            target: target.to_path_buf(),
            raw_temp,
            stage_path,
            remux_temp,
            cleaned: false,
        })
    }

    fn create_remux_file(&self) -> Result<File, ExportError> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&self.remux_temp)
            .map_err(|error| ExportError::Io {
                action: "创建重封装临时文件",
                path: self.remux_temp.clone(),
                error,
            })
    }

    fn cleanup(&mut self) -> Vec<PathBuf> {
        if self.cleaned {
            return Vec::new();
        }
        self.cleaned = true;
        let mut residual = Vec::new();
        for path in [&self.raw_temp, &self.stage_path, &self.remux_temp] {
            if !remove_temp_file(path) {
                residual.push(path.clone());
            }
        }
        residual
    }
}

impl Drop for OutputWorkspace {
    fn drop(&mut self) {
        let residual = self.cleanup();
        if !residual.is_empty() {
            eprintln!(
                "无法清理快速剪辑临时文件：{}",
                residual
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("、")
            );
        }
    }
}

fn validate_output_target(target: &Path, assets: &AssetTable) -> Result<PathBuf, ExportError> {
    if target.as_os_str().is_empty() {
        return Err(ExportError::InvalidOutputPath {
            path: target.to_path_buf(),
            reason: "输出路径为空".to_string(),
        });
    }
    if target.file_name().is_none_or(|name| name.is_empty()) {
        return Err(ExportError::InvalidOutputPath {
            path: target.to_path_buf(),
            reason: "输出路径缺少文件名".to_string(),
        });
    }
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let metadata = fs::metadata(parent).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ExportError::InvalidOutputPath {
                path: target.to_path_buf(),
                reason: format!("输出目录不存在：{}", parent.display()),
            }
        } else {
            ExportError::Io {
                action: "检查输出目录",
                path: parent.to_path_buf(),
                error,
            }
        }
    })?;
    if !metadata.is_dir() {
        return Err(ExportError::InvalidOutputPath {
            path: target.to_path_buf(),
            reason: format!("输出目录不是目录：{}", parent.display()),
        });
    }
    for entry in assets.iter() {
        if paths_refer_to_same(&entry.path, target) {
            return Err(ExportError::TargetIsSource {
                path: target.to_path_buf(),
            });
        }
    }
    match fs::symlink_metadata(target) {
        Ok(_) => Err(ExportError::TargetConflict {
            path: target.to_path_buf(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(parent.to_path_buf()),
        Err(error) => Err(ExportError::Io {
            action: "检查输出目标",
            path: target.to_path_buf(),
            error,
        }),
    }
}

fn unique_temp_paths(
    target: &Path,
    parent: &Path,
    format: ExportFormat,
) -> Result<(PathBuf, PathBuf, PathBuf), ExportError> {
    let extension = match format {
        ExportFormat::Mp4 => "mp4",
        ExportFormat::Mov => "mov",
    };
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    for _ in 0..1024 {
        let index = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stem = format!("{TEMP_PREFIX}-{pid}-{nanos:x}-{index}");
        let raw = parent.join(format!("{stem}-raw.mp4"));
        let stage = parent.join(format!("{stem}-stage.mp4"));
        let remuxed = parent.join(format!("{stem}-out.{extension}"));
        if paths_equal(&raw, target) || paths_equal(&stage, target) || paths_equal(&remuxed, target) {
            continue;
        }
        if path_entry_free(&raw)? && path_entry_free(&stage)? && path_entry_free(&remuxed)? {
            return Ok((raw, stage, remuxed));
        }
    }
    Err(ExportError::InvalidOutputPath {
        path: target.to_path_buf(),
        reason: "无法在输出目录生成唯一临时文件".to_string(),
    })
}

fn path_entry_free(path: &Path) -> Result<bool, ExportError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(ExportError::Io {
            action: "检查临时路径",
            path: path.to_path_buf(),
            error,
        }),
    }
}

fn paths_refer_to_same(left: &Path, right: &Path) -> bool {
    if let (Ok(left), Ok(right)) = (fs::canonicalize(left), fs::canonicalize(right)) {
        if left == right {
            return true;
        }
    }
    match (normalize_for_compare(left), normalize_for_compare(right)) {
        (Some(left), Some(right)) => paths_equal(&left, &right),
        _ => paths_equal(left, right),
    }
}

fn normalize_for_compare(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Some(canonical);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).ok()?;
    Some(parent.join(path.file_name()?))
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

enum PublishAttemptError {
    Cancelled,
    TokenUsed,
    Conflict,
    Io(io::Error),
}

/// Windows 同目录无覆盖原子移动使用 `MoveFileExW`（不带 REPLACE_EXISTING）；
/// 其它平台用同目录硬链接 + 删除临时源，语义同样是无覆盖发布。
fn move_no_overwrite(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

        let source_wide: Vec<u16> = source
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let target_wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                source_wide.as_ptr(),
                target_wide.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        fs::hard_link(source, target)?;
        let _ = fs::remove_file(source);
        Ok(())
    }
}

fn sleep_cancellable(delay_ms: u64, cancel: &CancelToken) -> bool {
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(5)));
    }
}

/// 每次实际移动前原子获取提交闸门，与 `CancelToken::cancel` 互斥；5/32 限时退避且
/// 退避期间检查取消，一旦某次移动成功即提交完成，后续取消不再影响结果。
fn commit_move_with_retries(
    cancel: &CancelToken,
    delays_ms: &[u64],
    mut attempt: impl FnMut() -> io::Result<()>,
) -> Result<(), PublishAttemptError> {
    let mut delay_index = 0usize;
    loop {
        cancel.begin_commit_attempt()?;
        match attempt() {
            Ok(()) => {
                cancel.end_commit_attempt(true);
                return Ok(());
            }
            Err(error) => {
                cancel.end_commit_attempt(false);
                if error.kind() == io::ErrorKind::AlreadyExists {
                    return Err(PublishAttemptError::Conflict);
                }
                if matches!(error.raw_os_error(), Some(5 | 32)) {
                    if cancel.is_cancelled() {
                        return Err(PublishAttemptError::Cancelled);
                    }
                    if let Some(&delay) = delays_ms.get(delay_index) {
                        delay_index += 1;
                        if !sleep_cancellable(delay, cancel) {
                            return Err(PublishAttemptError::Cancelled);
                        }
                        continue;
                    }
                }
                return Err(PublishAttemptError::Io(error));
            }
        }
    }
}

fn publish_no_overwrite(
    source: &Path,
    target: &Path,
    cancel: &CancelToken,
) -> Result<u64, ExportError> {
    match fs::symlink_metadata(target) {
        Ok(_) => {
            return Err(ExportError::TargetConflict {
                path: target.to_path_buf(),
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ExportError::Io {
                action: "检查输出目标",
                path: target.to_path_buf(),
                error,
            })
        }
    }
    let source_meta = fs::metadata(source).map_err(|error| ExportError::Io {
        action: "读取待发布临时文件",
        path: source.to_path_buf(),
        error,
    })?;
    if !source_meta.is_file() {
        return Err(ExportError::Io {
            action: "发布导出文件",
            path: target.to_path_buf(),
            error: io::Error::other("待发布临时路径不是普通文件"),
        });
    }
    let bytes = source_meta.len();
    let mut attempt = || {
        let result = move_no_overwrite(source, target);
        if let Err(error) = &result {
            if error.kind() != io::ErrorKind::AlreadyExists
                && matches!(fs::symlink_metadata(target), Ok(_))
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "输出目标在发布前已存在",
                ));
            }
        }
        result
    };
    match commit_move_with_retries(cancel, &RETRY_DELAYS_MS, &mut attempt) {
        Ok(()) => Ok(bytes),
        Err(PublishAttemptError::Cancelled) => Err(ExportError::Cancelled),
        Err(PublishAttemptError::TokenUsed) => Err(ExportError::CancelTokenUsed),
        Err(PublishAttemptError::Conflict) => Err(ExportError::TargetConflict {
            path: target.to_path_buf(),
        }),
        Err(PublishAttemptError::Io(error)) => Err(ExportError::Io {
            action: "无覆盖原子移动导出文件",
            path: target.to_path_buf(),
            error,
        }),
    }
}

fn remove_temp_file(path: &Path) -> bool {
    match retry_io(&RETRY_DELAYS_MS, || fs::remove_file(path)) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn retry_io<T>(delays_ms: &[u64], mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut result = operation();
    for &delay in delays_ms {
        match &result {
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32)) => {
                if delay > 0 {
                    thread::sleep(Duration::from_millis(delay));
                }
                result = operation();
            }
            _ => break,
        }
    }
    result
}

// ── MOV 重封装与 elst / 品牌独立核对 ────────────────────────────────────────

fn remux_output(
    workspace: &OutputWorkspace,
    kind: ContainerKind,
    expectations: &ContainerExpectations,
    video_edit_start: Option<u64>,
) -> Result<RemuxReport, ExportError> {
    let audio_edit = expectations.trusted_priming_frames.map(|priming_frames| AudioEditSpec {
        priming_frames,
        leading_padding_frames: 0,
        valid_pcm_frames: expectations.audio_valid_samples,
        presentation_start_frames: 0,
        submitted_pcm_frames: expectations.submitted_samples,
    });
    let options = RemuxOptions { audio_edit };
    let mut input = File::open(&workspace.stage_path).map_err(|error| ExportError::Io {
        action: "打开待重封装 MP4",
        path: workspace.stage_path.clone(),
        error,
    })?;
    let mut output = workspace.create_remux_file()?;
    let format = match kind {
        ContainerKind::Mp4 => mov::OutputFormat::Mp4,
        ContainerKind::Mov => mov::OutputFormat::QuickTime,
    };
    let report = if kind == ContainerKind::Mov && video_edit_start.is_none() {
        mov::remux_with_options(&mut input, &mut output, &options)
    } else {
        mov::remux_container(&mut input, &mut output, &options, format, video_edit_start)
    }.map_err(|error| ExportError::Remux(error))?;
    output.sync_all().map_err(|error| ExportError::Io {
        action: "同步重封装临时文件",
        path: workspace.remux_temp.clone(),
        error,
    })?;
    Ok(report)
}

// ── 实际 MP4/MOV 样本表与音轨核对 ──────────────────────────────────────────

const MAX_CONTAINER_MOOV_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContainerKind {
    Mp4,
    Mov,
}

impl ContainerKind {
    fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4",
            Self::Mov => "MOV",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MovEditEntry {
    segment_duration: u64,
    media_time: i64,
}

#[derive(Clone, Debug)]
enum SampleSizes {
    Constant(u32),
    Table(Vec<u32>),
}

impl SampleSizes {
    fn size_at(&self, index: u32) -> Option<u32> {
        match self {
            Self::Constant(size) => Some(*size),
            Self::Table(sizes) => usize::try_from(index)
                .ok()
                .and_then(|index| sizes.get(index).copied()),
        }
    }
}

#[derive(Clone, Debug)]
struct ContainerTrack {
    kind: TrackKind,
    sample_entry: [u8; 4],
    track_id: u32,
    media_timescale: u32,
    media_duration: u64,
    sample_count: u32,
    presentation_end_media: u64,
    stts: Vec<(u32, u32)>,
    ctts: Option<Vec<(u32, i64)>>,
    edits: Option<Vec<MovEditEntry>>,
}

impl ContainerTrack {
    fn edits_start_media_ticks(&self) -> Option<u64> {
        self.edits
            .as_ref()?
            .iter()
            .rev()
            .find(|entry| entry.media_time >= 0)
            .map(|entry| entry.media_time as u64)
    }

    fn movie_presentation_duration(&self, movie_timescale: u32) -> Result<u64, String> {
        if let Some(entries) = &self.edits {
            let total = entries.iter().try_fold(0u64, |sum, entry| {
                sum.checked_add(entry.segment_duration)
                    .ok_or_else(|| "轨道 elst 总时长溢出".to_string())
            })?;
            return Ok(total);
        }
        rescale_round(
            self.presentation_end_media,
            self.media_timescale,
            movie_timescale,
        )
    }
}

#[derive(Debug)]
struct ContainerInspection {
    kind: ContainerKind,
    movie_timescale: u32,
    movie_duration: u64,
    file_bytes: u64,
    tracks: Vec<ContainerTrack>,
}

#[derive(Clone, Copy, Debug)]
struct ContainerExpectations {
    video_frames: u64,
    fps: u32,
    audio_valid_samples: u64,
    submitted_samples: u64,
    trusted_priming_frames: Option<u64>,
    require_audio_elst: bool,
}

fn verification_error(kind: ContainerKind, message: impl Into<String>) -> ExportError {
    let message = message.into();
    match kind {
        ContainerKind::Mp4 => ExportError::Mp4Verification(message),
        ContainerKind::Mov => ExportError::MovVerification(message),
    }
}

fn be_u16(data: &[u8], position: usize) -> Result<u16, String> {
    let bytes = data
        .get(position..position + 2)
        .ok_or_else(|| "盒字段越界（u16）".to_string())?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn be_u32(data: &[u8], position: usize) -> Result<u32, String> {
    let bytes = data
        .get(position..position + 4)
        .ok_or_else(|| "盒字段越界（u32）".to_string())?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn be_i32(data: &[u8], position: usize) -> Result<i32, String> {
    Ok(be_u32(data, position)? as i32)
}

fn be_u64(data: &[u8], position: usize) -> Result<u64, String> {
    let bytes = data
        .get(position..position + 8)
        .ok_or_else(|| "盒字段越界（u64）".to_string())?;
    Ok(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn be_i64(data: &[u8], position: usize) -> Result<i64, String> {
    Ok(be_u64(data, position)? as i64)
}

fn parse_mov_boxes(data: &[u8]) -> Result<Vec<MovBoxSlice<'_>>, String> {
    let mut boxes = Vec::new();
    let mut position = 0usize;
    while position < data.len() {
        if data.len() - position < 8 {
            return Err("容器尾部不足 8 字节".to_string());
        }
        let size32 = be_u32(data, position)?;
        let typ = [
            data[position + 4],
            data[position + 5],
            data[position + 6],
            data[position + 7],
        ];
        let (size, header_len) = match size32 {
            0 => (data.len() - position, 8usize),
            1 => {
                if data.len() - position < 16 {
                    return Err("容器 64 位盒头越界".to_string());
                }
                let large = be_u64(data, position + 8)?;
                (
                    usize::try_from(large).map_err(|_| "容器盒大小越界".to_string())?,
                    16usize,
                )
            }
            value => (value as usize, 8usize),
        };
        if size < header_len || size > data.len() - position {
            return Err("容器盒大小非法".to_string());
        }
        boxes.push(MovBoxSlice {
            typ,
            payload: &data[position + header_len..position + size],
        });
        position += size;
    }
    Ok(boxes)
}

struct MovBoxSlice<'a> {
    typ: [u8; 4],
    payload: &'a [u8],
}

fn parse_mvhd(payload: &[u8]) -> Result<(u32, u64), String> {
    if payload.len() < 4 {
        return Err("mvhd 过短".to_string());
    }
    match payload[0] {
        0 => {
            if payload.len() < 20 {
                return Err("mvhd v0 过短".to_string());
            }
            let timescale = be_u32(payload, 12)?;
            let duration = u64::from(be_u32(payload, 16)?);
            if timescale == 0 {
                return Err("mvhd timescale 为 0".to_string());
            }
            Ok((timescale, duration))
        }
        1 => {
            if payload.len() < 32 {
                return Err("mvhd v1 过短".to_string());
            }
            let timescale = be_u32(payload, 20)?;
            let duration = be_u64(payload, 24)?;
            if timescale == 0 {
                return Err("mvhd timescale 为 0".to_string());
            }
            Ok((timescale, duration))
        }
        version => Err(format!("mvhd 版本 {version} 不支持")),
    }
}

fn parse_tkhd_id(payload: &[u8]) -> Result<u32, String> {
    if payload.len() < 4 {
        return Err("tkhd 过短".to_string());
    }
    match payload[0] {
        0 if payload.len() >= 16 => be_u32(payload, 12),
        1 if payload.len() >= 24 => be_u32(payload, 20),
        _ => Err("tkhd 版本或长度非法".to_string()),
    }
}

fn parse_mdhd(payload: &[u8]) -> Result<(u32, u64), String> {
    if payload.len() < 4 {
        return Err("mdhd 过短".to_string());
    }
    match payload[0] {
        0 => {
            if payload.len() < 20 {
                return Err("mdhd v0 过短".to_string());
            }
            let timescale = be_u32(payload, 12)?;
            if timescale == 0 {
                return Err("mdhd timescale 为 0".to_string());
            }
            Ok((timescale, u64::from(be_u32(payload, 16)?)))
        }
        1 => {
            if payload.len() < 32 {
                return Err("mdhd v1 过短".to_string());
            }
            let timescale = be_u32(payload, 20)?;
            if timescale == 0 {
                return Err("mdhd timescale 为 0".to_string());
            }
            Ok((timescale, be_u64(payload, 24)?))
        }
        version => Err(format!("mdhd 版本 {version} 不支持")),
    }
}

fn parse_hdlr_kind(payload: &[u8]) -> Result<TrackKind, String> {
    if payload.len() < 12 {
        return Err("hdlr 过短".to_string());
    }
    match &payload[8..12] {
        b"vide" => Ok(TrackKind::Video),
        b"soun" => Ok(TrackKind::Audio),
        other => Err(format!("不支持的轨道 handler {:?}", String::from_utf8_lossy(other))),
    }
}

fn parse_stsd_entry(payload: &[u8]) -> Result<[u8; 4], String> {
    if payload.len() < 16 {
        return Err("stsd 过短".to_string());
    }
    let entry_count = be_u32(payload, 4)?;
    if entry_count != 1 {
        return Err(format!("stsd 应仅有 1 条样本描述，实际 {entry_count}"));
    }
    let size = be_u32(payload, 8)?;
    if size < 8 || payload.len() < 8 + size as usize {
        return Err("stsd 样本描述大小非法".to_string());
    }
    Ok([payload[12], payload[13], payload[14], payload[15]])
}

fn parse_elst(payload: &[u8]) -> Result<Vec<MovEditEntry>, String> {
    if payload.len() < 8 {
        return Err("elst 过短".to_string());
    }
    if payload[1..4] != [0, 0, 0] {
        return Err("elst flags 非 0".to_string());
    }
    let version = payload[0];
    let count = be_u32(payload, 4)?;
    if count == 0 {
        return Err("elst 条目数为 0".to_string());
    }
    let entry_size = match version {
        0 => 12usize,
        1 => 20usize,
        other => return Err(format!("elst 版本 {other} 不支持")),
    };
    let count_usize = usize::try_from(count).map_err(|_| "elst 条目数溢出".to_string())?;
    let expected = count_usize
        .checked_mul(entry_size)
        .and_then(|body| body.checked_add(8))
        .ok_or_else(|| "elst 长度溢出".to_string())?;
    if payload.len() != expected {
        return Err("elst 长度与条目数不一致".to_string());
    }
    let mut entries = Vec::with_capacity(count_usize);
    for index in 0..count_usize {
        let start = 8 + index * entry_size;
        let (segment_duration, media_time) = if version == 0 {
            (
                u64::from(be_u32(payload, start)?),
                i64::from(be_i32(payload, start + 4)?),
            )
        } else {
            (be_u64(payload, start)?, be_i64(payload, start + 8)?)
        };
        let rate_integer = be_u16(payload, start + if version == 0 { 8 } else { 16 })?;
        let rate_fraction = be_u16(payload, start + if version == 0 { 10 } else { 18 })?;
        if rate_integer != 1 || rate_fraction != 0 {
            return Err("elst 编辑倍率非 1.0".to_string());
        }
        if segment_duration == 0 {
            return Err("elst 编辑时长为 0".to_string());
        }
        if media_time < -1 {
            return Err("elst media_time 小于 -1".to_string());
        }
        entries.push(MovEditEntry {
            segment_duration,
            media_time,
        });
    }
    Ok(entries)
}

fn parse_stts(payload: &[u8]) -> Result<(Vec<(u32, u32)>, u64, u64), String> {
    if payload.len() < 8 {
        return Err("stts 过短".to_string());
    }
    if payload[0] != 0 || payload[1..4] != [0, 0, 0] {
        return Err("stts 版本/flags 非法".to_string());
    }
    let count = be_u32(payload, 4)?;
    if count == 0 {
        return Err("stts 条目数为 0".to_string());
    }
    let count_usize = usize::try_from(count).map_err(|_| "stts 条目数溢出".to_string())?;
    let expected = count_usize
        .checked_mul(8)
        .and_then(|body| body.checked_add(8))
        .ok_or_else(|| "stts 长度溢出".to_string())?;
    if payload.len() != expected {
        return Err("stts 长度与条目数不一致".to_string());
    }
    let mut entries = Vec::with_capacity(count_usize);
    let mut samples = 0u64;
    let mut duration = 0u64;
    for index in 0..count_usize {
        let start = 8 + index * 8;
        let sample_count = be_u32(payload, start)?;
        let delta = be_u32(payload, start + 4)?;
        if sample_count == 0 || delta == 0 {
            return Err("stts 存在 0 计数或 0 时长".to_string());
        }
        samples = samples
            .checked_add(u64::from(sample_count))
            .ok_or_else(|| "stts 样本数溢出".to_string())?;
        let run = u64::from(sample_count)
            .checked_mul(u64::from(delta))
            .ok_or_else(|| "stts 时长溢出".to_string())?;
        duration = duration
            .checked_add(run)
            .ok_or_else(|| "stts 总时长溢出".to_string())?;
        entries.push((sample_count, delta));
    }
    Ok((entries, samples, duration))
}

fn parse_ctts(payload: &[u8]) -> Result<Vec<(u32, i64)>, String> {
    if payload.len() < 8 {
        return Err("ctts 过短".to_string());
    }
    let version = payload[0];
    if version > 1 || payload[1..4] != [0, 0, 0] {
        return Err("ctts 版本/flags 非法".to_string());
    }
    let count = be_u32(payload, 4)?;
    if count == 0 {
        return Err("ctts 条目数为 0".to_string());
    }
    let count_usize = usize::try_from(count).map_err(|_| "ctts 条目数溢出".to_string())?;
    let expected = count_usize
        .checked_mul(8)
        .and_then(|body| body.checked_add(8))
        .ok_or_else(|| "ctts 长度溢出".to_string())?;
    if payload.len() != expected {
        return Err("ctts 长度与条目数不一致".to_string());
    }
    let mut entries = Vec::with_capacity(count_usize);
    for index in 0..count_usize {
        let start = 8 + index * 8;
        let sample_count = be_u32(payload, start)?;
        if sample_count == 0 {
            return Err("ctts 存在 0 计数".to_string());
        }
        let offset = if version == 0 {
            i64::from(be_u32(payload, start + 4)?)
        } else {
            i64::from(be_i32(payload, start + 4)?)
        };
        entries.push((sample_count, offset));
    }
    Ok(entries)
}

fn parse_stsz(payload: &[u8]) -> Result<(SampleSizes, u32), String> {
    if payload.len() < 12 {
        return Err("stsz 过短".to_string());
    }
    let version = payload[0];
    if version != 0 || payload[1..4] != [0, 0, 0] {
        return Err("stsz 版本/flags 非法".to_string());
    }
    let sample_size = be_u32(payload, 4)?;
    let sample_count = be_u32(payload, 8)?;
    if sample_count == 0 {
        return Err("stsz 样本数为 0".to_string());
    }
    if sample_size != 0 {
        if payload.len() != 12 {
            return Err("stsz 定长表长度非法".to_string());
        }
        return Ok((SampleSizes::Constant(sample_size), sample_count));
    }
    let count_usize = usize::try_from(sample_count).map_err(|_| "stsz 样本数溢出".to_string())?;
    let expected = count_usize
        .checked_mul(4)
        .and_then(|body| body.checked_add(12))
        .ok_or_else(|| "stsz 长度溢出".to_string())?;
    if payload.len() != expected {
        return Err("stsz 长度与样本数不一致".to_string());
    }
    let mut sizes = Vec::with_capacity(count_usize);
    for index in 0..count_usize {
        let size = be_u32(payload, 12 + index * 4)?;
        if size == 0 {
            return Err("stsz 存在 0 字节样本".to_string());
        }
        sizes.push(size);
    }
    Ok((SampleSizes::Table(sizes), sample_count))
}

fn parse_stsc(payload: &[u8]) -> Result<Vec<(u32, u32, u32)>, String> {
    if payload.len() < 8 {
        return Err("stsc 过短".to_string());
    }
    let version = payload[0];
    if version != 0 || payload[1..4] != [0, 0, 0] {
        return Err("stsc 版本/flags 非法".to_string());
    }
    let count = be_u32(payload, 4)?;
    if count == 0 {
        return Err("stsc 条目数为 0".to_string());
    }
    let count_usize = usize::try_from(count).map_err(|_| "stsc 条目数溢出".to_string())?;
    let expected = count_usize
        .checked_mul(12)
        .and_then(|body| body.checked_add(8))
        .ok_or_else(|| "stsc 长度溢出".to_string())?;
    if payload.len() != expected {
        return Err("stsc 长度与条目数不一致".to_string());
    }
    let mut entries = Vec::with_capacity(count_usize);
    let mut previous_first = 0u32;
    for index in 0..count_usize {
        let start = 8 + index * 12;
        let first_chunk = be_u32(payload, start)?;
        let samples_per_chunk = be_u32(payload, start + 4)?;
        let sample_description_index = be_u32(payload, start + 8)?;
        if first_chunk == 0
            || samples_per_chunk == 0
            || sample_description_index != 1
            || (index == 0 && first_chunk != 1)
            || (index > 0 && first_chunk <= previous_first)
        {
            return Err("stsc 条目非法".to_string());
        }
        previous_first = first_chunk;
        entries.push((first_chunk, samples_per_chunk, sample_description_index));
    }
    Ok(entries)
}

fn parse_chunk_offsets(payload: &[u8], wide: bool) -> Result<Vec<u64>, String> {
    if payload.len() < 8 {
        return Err("stco/co64 过短".to_string());
    }
    let version = payload[0];
    if version != 0 || payload[1..4] != [0, 0, 0] {
        return Err("stco/co64 版本/flags 非法".to_string());
    }
    let count = be_u32(payload, 4)?;
    if count == 0 {
        return Err("stco/co64 块数为 0".to_string());
    }
    let count_usize = usize::try_from(count).map_err(|_| "stco/co64 块数溢出".to_string())?;
    let width = if wide { 8usize } else { 4usize };
    let expected = count_usize
        .checked_mul(width)
        .and_then(|body| body.checked_add(8))
        .ok_or_else(|| "stco/co64 长度溢出".to_string())?;
    if payload.len() != expected {
        return Err("stco/co64 长度与块数不一致".to_string());
    }
    let mut offsets = Vec::with_capacity(count_usize);
    let mut previous = None;
    for index in 0..count_usize {
        let offset = if wide {
            be_u64(payload, 8 + index * 8)?
        } else {
            u64::from(be_u32(payload, 8 + index * 4)?)
        };
        if let Some(previous) = previous {
            if offset <= previous {
                return Err("块偏移未严格递增".to_string());
            }
        }
        previous = Some(offset);
        offsets.push(offset);
    }
    Ok(offsets)
}

fn compute_presentation_end(
    stts: &[(u32, u32)],
    ctts: Option<&[(u32, i64)]>,
    sample_count: u32,
    media_duration: u64,
) -> Result<u64, String> {
    let Some(ctts) = ctts else {
        return Ok(media_duration);
    };
    let ctts_samples = ctts.iter().try_fold(0u64, |sum, &(count, _)| {
        sum.checked_add(u64::from(count))
            .ok_or_else(|| "ctts 样本数溢出".to_string())
    })?;
    if ctts_samples != u64::from(sample_count) {
        return Err(format!(
            "ctts 样本数 {ctts_samples} 与样本数 {sample_count} 不一致"
        ));
    }
    let mut stts_index = 0usize;
    let mut ctts_index = 0usize;
    let mut stts_remaining = u64::from(stts[0].0);
    let mut ctts_remaining = u64::from(ctts[0].0);
    let mut dts = 0u64;
    let mut max_end = 0u64;
    let mut processed = 0u64;
    while processed < u64::from(sample_count) {
        if stts_index >= stts.len() || ctts_index >= ctts.len() {
            return Err("stts/ctts 分段不足".to_string());
        }
        let take = stts_remaining.min(ctts_remaining);
        let delta = u64::from(stts[stts_index].1);
        let offset = ctts[ctts_index].1;
        let first_pts = i128::from(dts) + i128::from(offset);
        if first_pts < 0 {
            return Err("ctts 组合 PTS 为负".to_string());
        }
        let segment_duration = take
            .checked_mul(delta)
            .ok_or_else(|| "ctts 分段时长溢出".to_string())?;
        let segment_end_dts = dts
            .checked_add(segment_duration)
            .ok_or_else(|| "ctts 时间戳溢出".to_string())?;
        let last_end = i128::from(segment_end_dts) + i128::from(offset);
        if last_end < 0 || last_end > i128::from(u64::MAX) {
            return Err("ctts 组合 PTS 越界".to_string());
        }
        max_end = max_end.max(last_end as u64);
        dts = segment_end_dts;
        processed += take;
        stts_remaining -= take;
        ctts_remaining -= take;
        if stts_remaining == 0 {
            stts_index += 1;
            if stts_index < stts.len() {
                stts_remaining = u64::from(stts[stts_index].0);
            }
        }
        if ctts_remaining == 0 {
            ctts_index += 1;
            if ctts_index < ctts.len() {
                ctts_remaining = u64::from(ctts[ctts_index].0);
            }
        }
    }
    Ok(max_end)
}

fn validate_chunk_tables(
    sample_sizes: &SampleSizes,
    sample_count: u32,
    stsc: &[(u32, u32, u32)],
    chunk_offsets: &[u64],
    mdat_start: u64,
    mdat_end: u64,
) -> Result<(), String> {
    let mut sample_index = 0u64;
    let mut stsc_index = 0usize;
    let mut previous_chunk_end = None;
    for (chunk_index, &offset) in chunk_offsets.iter().enumerate() {
        let chunk_number = chunk_index as u64 + 1;
        while stsc_index + 1 < stsc.len()
            && u64::from(stsc[stsc_index + 1].0) <= chunk_number
        {
            stsc_index += 1;
        }
        if u64::from(stsc[stsc_index].0) > chunk_number {
            return Err("stsc 未覆盖全部数据块".to_string());
        }
        let samples_in_chunk = u64::from(stsc[stsc_index].1);
        let next_sample = sample_index
            .checked_add(samples_in_chunk)
            .filter(|next| *next <= u64::from(sample_count))
            .ok_or_else(|| "stsc 样本数超出 stsz".to_string())?;
        let mut chunk_bytes = 0u64;
        for index in sample_index..next_sample {
            let sample_index_u32 =
                u32::try_from(index).map_err(|_| "样本索引溢出".to_string())?;
            let size = sample_sizes
                .size_at(sample_index_u32)
                .ok_or_else(|| "样本大小表缺少索引".to_string())?;
            if size == 0 {
                return Err("样本大小为 0".to_string());
            }
            chunk_bytes = chunk_bytes
                .checked_add(u64::from(size))
                .ok_or_else(|| "数据块字节数溢出".to_string())?;
        }
        if chunk_bytes == 0 {
            return Err("数据块字节数为 0".to_string());
        }
        let chunk_end = offset
            .checked_add(chunk_bytes)
            .ok_or_else(|| "数据块偏移溢出".to_string())?;
        if offset < mdat_start || chunk_end > mdat_end {
            return Err(format!(
                "数据块 [{offset}, {chunk_end}) 超出 mdat 载荷范围 [{mdat_start}, {mdat_end})"
            ));
        }
        if let Some(previous) = previous_chunk_end {
            if offset < previous {
                return Err("同一轨道数据块重叠".to_string());
            }
        }
        previous_chunk_end = Some(chunk_end);
        sample_index = next_sample;
    }
    if stsc_index + 1 != stsc.len() {
        return Err("stsc 含未使用条目".to_string());
    }
    if sample_index != u64::from(sample_count) {
        return Err(format!(
            "stsc/stco 仅覆盖 {sample_index} 个样本，stsz 为 {sample_count}"
        ));
    }
    Ok(())
}

fn parse_container_track(
    payload: &[u8],
    mdat_start: u64,
    mdat_end: u64,
) -> Result<ContainerTrack, String> {
    let children = parse_mov_boxes(payload)?;
    let mut track_id = None;
    let mut edts = None;
    let mut mdia = None;
    for child in children {
        match &child.typ {
            b"tkhd" => {
                if track_id.is_some() {
                    return Err("重复 tkhd".to_string());
                }
                track_id = Some(parse_tkhd_id(child.payload)?);
            }
            b"edts" => {
                if edts.is_some() {
                    return Err("重复 edts".to_string());
                }
                edts = Some(child.payload);
            }
            b"mdia" => {
                if mdia.is_some() {
                    return Err("重复 mdia".to_string());
                }
                mdia = Some(child.payload);
            }
            _ => {}
        }
    }
    let track_id = track_id.ok_or_else(|| "trak 缺少 tkhd".to_string())?;
    let mdia = mdia.ok_or_else(|| "trak 缺少 mdia".to_string())?;
    let mut media_timescale = 0u32;
    let mut media_duration = 0u64;
    let mut kind = None;
    let mut stbl = None;
    for child in parse_mov_boxes(mdia)? {
        match &child.typ {
            b"mdhd" => {
                let (timescale, duration) = parse_mdhd(child.payload)?;
                media_timescale = timescale;
                media_duration = duration;
            }
            b"hdlr" => {
                kind = Some(parse_hdlr_kind(child.payload)?);
            }
            b"minf" => {
                for minf_child in parse_mov_boxes(child.payload)? {
                    if &minf_child.typ == b"stbl" {
                        if stbl.is_some() {
                            return Err("重复 stbl".to_string());
                        }
                        stbl = Some(minf_child.payload);
                    }
                }
            }
            _ => {}
        }
    }
    let kind = kind.ok_or_else(|| "mdia 缺少 hdlr".to_string())?;
    if media_timescale == 0 {
        return Err("mdhd 缺失".to_string());
    }
    let stbl = stbl.ok_or_else(|| "minf 缺少 stbl".to_string())?;
    let mut sample_entry = None;
    let mut stts = None;
    let mut ctts = None;
    let mut stsz = None;
    let mut stsc = None;
    let mut chunk_offsets = None;
    for child in parse_mov_boxes(stbl)? {
        match &child.typ {
            b"stsd" => {
                if sample_entry.is_some() {
                    return Err("重复 stsd".to_string());
                }
                sample_entry = Some(parse_stsd_entry(child.payload)?);
            }
            b"stts" => {
                if stts.is_some() {
                    return Err("重复 stts".to_string());
                }
                stts = Some(parse_stts(child.payload)?);
            }
            b"ctts" => {
                if ctts.is_some() {
                    return Err("重复 ctts".to_string());
                }
                ctts = Some(parse_ctts(child.payload)?);
            }
            b"stsz" => {
                if stsz.is_some() {
                    return Err("重复 stsz".to_string());
                }
                stsz = Some(parse_stsz(child.payload)?);
            }
            b"stsc" => {
                if stsc.is_some() {
                    return Err("重复 stsc".to_string());
                }
                stsc = Some(parse_stsc(child.payload)?);
            }
            b"stco" => {
                if chunk_offsets.is_some() {
                    return Err("重复 stco/co64".to_string());
                }
                chunk_offsets = Some(parse_chunk_offsets(child.payload, false)?);
            }
            b"co64" => {
                if chunk_offsets.is_some() {
                    return Err("重复 stco/co64".to_string());
                }
                chunk_offsets = Some(parse_chunk_offsets(child.payload, true)?);
            }
            _ => {}
        }
    }
    let sample_entry = sample_entry.ok_or_else(|| "stbl 缺少 stsd".to_string())?;
    let (stts, stts_samples, stts_duration) =
        stts.ok_or_else(|| "stbl 缺少 stts".to_string())?;
    let (sample_sizes, sample_count) =
        stsz.ok_or_else(|| "stbl 缺少 stsz".to_string())?;
    let stsc = stsc.ok_or_else(|| "stbl 缺少 stsc".to_string())?;
    let chunk_offsets = chunk_offsets.ok_or_else(|| "stbl 缺少 stco/co64".to_string())?;
    if stts_samples != u64::from(sample_count) {
        return Err(format!(
            "stts 样本数 {stts_samples} 与 stsz 样本数 {sample_count} 不一致"
        ));
    }
    if stts_duration != media_duration {
        // Windows Media Foundation 可能对 duration_100ns -> media_timescale 做截断取整，
        // 产生 1 tick 舍入差（如 91999 vs 92000）。仅放行正时长下的单 tick 差，
        // 后续校验与呈现末端统一使用样本表实际总时长；>=2 tick 差或零值仍拒绝。
        if media_duration == 0
            || stts_duration == 0
            || media_duration.abs_diff(stts_duration) > 1
        {
            return Err(format!(
                "mdhd 时长 {media_duration} 与 stts 总时长 {stts_duration} 不一致"
            ));
        }
    }
    let media_duration = stts_duration;
    validate_chunk_tables(
        &sample_sizes,
        sample_count,
        &stsc,
        &chunk_offsets,
        mdat_start,
        mdat_end,
    )?;
    let presentation_end_media =
        compute_presentation_end(&stts, ctts.as_deref(), sample_count, media_duration)?;
    let edits = match edts {
        Some(payload) => {
            let mut entries = None;
            for child in parse_mov_boxes(payload)? {
                if &child.typ == b"elst" {
                    if entries.is_some() {
                        return Err("重复 elst".to_string());
                    }
                    entries = Some(parse_elst(child.payload)?);
                }
            }
            Some(entries.ok_or_else(|| "edts 缺少 elst".to_string())?)
        }
        None => None,
    };
    Ok(ContainerTrack {
        kind,
        sample_entry,
        track_id,
        media_timescale,
        media_duration,
        sample_count,
        presentation_end_media,
        stts,
        ctts,
        edits,
    })
}

fn inspect_container(path: &Path, kind: ContainerKind) -> Result<ContainerInspection, String> {
    let file_bytes = fs::metadata(path)
        .map_err(|error| format!("无法读取输出 {} 元数据：{error}", kind.label()))?
        .len();
    if file_bytes < 8 {
        return Err(format!("输出 {} 不足 8 字节", kind.label()));
    }
    let mut file =
        File::open(path).map_err(|error| format!("无法打开输出 {}：{error}", kind.label()))?;
    let mut ftyp_seen = false;
    let mut moov = None;
    let mut mdat = None;
    let mut offset = 0u64;
    while offset < file_bytes {
        if file_bytes - offset < 8 {
            return Err("顶层盒头部不足 8 字节".to_string());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| format!("定位顶层盒失败：{error}"))?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header)
            .map_err(|error| format!("读取顶层盒头失败：{error}"))?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let typ = [header[4], header[5], header[6], header[7]];
        let (size, header_len) = match size32 {
            0 => return Err("顶层盒大小字段为 0".to_string()),
            1 => {
                if file_bytes - offset < 16 {
                    return Err("64 位顶层盒头越界".to_string());
                }
                let mut large = [0u8; 8];
                file.read_exact(&mut large)
                    .map_err(|error| format!("读取 64 位盒大小失败：{error}"))?;
                (u64::from_be_bytes(large), 16u64)
            }
            value => (u64::from(value), 8u64),
        };
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= file_bytes)
            .ok_or_else(|| "顶层盒大小越界".to_string())?;
        if size < header_len {
            return Err("顶层盒大小小于盒头".to_string());
        }
        let payload_len = size - header_len;
        match &typ {
            b"ftyp" => {
                if ftyp_seen {
                    return Err("重复 ftyp".to_string());
                }
                if payload_len < 4 {
                    return Err("ftyp 缺少品牌".to_string());
                }
                let mut brand = [0u8; 4];
                file.read_exact(&mut brand)
                    .map_err(|error| format!("读取 ftyp 品牌失败：{error}"))?;
                match kind {
                    ContainerKind::Mov => {
                        if &brand != b"qt  " {
                            return Err(format!(
                                "输出文件不是真实 QuickTime MOV：ftyp 品牌为 {:?}",
                                String::from_utf8_lossy(&brand)
                            ));
                        }
                    }
                    ContainerKind::Mp4 => {
                        if !matches!(&brand, b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1") {
                            return Err(format!(
                                "输出文件不是受控 MP4：ftyp 品牌为 {:?}",
                                String::from_utf8_lossy(&brand)
                            ));
                        }
                    }
                }
                ftyp_seen = true;
            }
            b"moov" => {
                if moov.is_some() {
                    return Err("重复 moov".to_string());
                }
                if payload_len > MAX_CONTAINER_MOOV_BYTES {
                    return Err("moov 超出大小上限".to_string());
                }
                let mut payload = vec![0u8; payload_len as usize];
                file.read_exact(&mut payload)
                    .map_err(|error| format!("读取 moov 失败：{error}"))?;
                moov = Some(payload);
            }
            b"mdat" => {
                if mdat.is_some() {
                    return Err("重复 mdat".to_string());
                }
                let start = offset
                    .checked_add(header_len)
                    .ok_or_else(|| "mdat 起点溢出".to_string())?;
                if end <= start {
                    return Err("mdat 载荷为空".to_string());
                }
                mdat = Some((start, end));
            }
            b"free" | b"skip" => {}
            b"uuid" => {
                if payload_len < 16 {
                    return Err("顶层 uuid box 缺少 16 字节 usertype".to_string());
                }
                let mut usertype = [0u8; 16];
                file.read_exact(&mut usertype)
                    .map_err(|error| format!("读取顶层 uuid usertype 失败：{error}"))?;
            }
            _ => {
                return Err(format!(
                    "不支持的顶层 box `{}`",
                    String::from_utf8_lossy(&typ)
                ));
            }
        }
        offset = end;
    }
    if !ftyp_seen {
        return Err(format!("缺少 ftyp（非真实 {}）", kind.label()));
    }
    let moov = moov.ok_or_else(|| "缺少 moov".to_string())?;
    let (mdat_start, mdat_end) = mdat.ok_or_else(|| "缺少 mdat".to_string())?;
    let top = parse_mov_boxes(&moov)?;
    let mut movie_timescale = 0u32;
    let mut movie_duration = 0u64;
    let mut tracks = Vec::new();
    let mut mvhd_seen = false;
    for item in top {
        match &item.typ {
            b"mvhd" => {
                if mvhd_seen {
                    return Err("重复 mvhd".to_string());
                }
                let (timescale, duration) = parse_mvhd(item.payload)?;
                movie_timescale = timescale;
                movie_duration = duration;
                mvhd_seen = true;
            }
            b"trak" => {
                tracks.push(parse_container_track(
                    item.payload,
                    mdat_start,
                    mdat_end,
                )?);
            }
            _ => {}
        }
    }
    if !mvhd_seen {
        return Err("缺少 mvhd".to_string());
    }
    Ok(ContainerInspection {
        kind,
        movie_timescale,
        movie_duration,
        file_bytes,
        tracks,
    })
}

/// 用媒体时基的绝对 CFR 网格核对每个样本。B 帧按合成 PTS 定位，允许解码顺序重排。
fn validate_video_timing(video: &ContainerTrack, movie_timescale: u32, fps: u32) -> Result<(), String> {
    let (start, edit_duration) = match video.edits.as_deref() {
        Some([edit]) if edit.media_time >= 0 => (edit.media_time as u64, Some(edit.segment_duration)),
        Some(_) => return Err("视频 elst 必须为一条从影片零点开始的媒体编辑".to_string()),
        None => (0, None),
    };
    let scale = u128::from(video.media_timescale);
    let fps = u128::from(fps);
    let count = u128::from(video.sample_count);
    let endpoint = |frame| frame * scale / fps;
    let media_length = u64::try_from(endpoint(count)).map_err(|_| "视频端点溢出".to_string())?;
    if start.checked_add(media_length) != Some(video.presentation_end_media) {
        return Err("视频样本表时长与绝对帧端点不一致".to_string());
    }
    if let Some(duration) = edit_duration {
        let expected = rescale_round(media_length, video.media_timescale, movie_timescale)?;
        // 电影时基只能保存整数。比较唯一的换算值，不接受额外容差。
        if duration != expected {
            return Err(format!("视频 elst 时长 {duration} 与实际覆盖全部帧的时长 {expected} 不一致"));
        }
    }

    let mut seen = Vec::new();
    if video.ctts.is_some() {
        let bytes = (video.sample_count as usize).div_ceil(8);
        if bytes as u64 > MAX_CONTAINER_MOOV_BYTES {
            return Err("重排视频的样本数超出校验上限".to_string());
        }
        seen.try_reserve_exact(bytes).map_err(|_| "无法分配视频重排校验表".to_string())?;
        seen.resize(bytes, 0u8);
    }
    let mut offsets = video.ctts.iter().flatten().flat_map(|&(run, offset)| {
        std::iter::repeat_n(offset, run as usize)
    });
    let mut dts = 0u64;
    for (decode_index, duration) in video.stts.iter().flat_map(|&(run, duration)| {
        std::iter::repeat_n(u64::from(duration), run as usize)
    }).enumerate() {
        let offset = offsets.next().unwrap_or(0);
        let pts = i128::from(dts) + i128::from(offset) - i128::from(start);
        let pts = u128::try_from(pts).map_err(|_| "视频 elst 起点之后未覆盖全部帧".to_string())?;
        let frame = (pts * fps).div_ceil(scale);
        if frame >= count || pts != endpoint(frame) || pts + u128::from(duration) != endpoint(frame + 1) {
            return Err(format!("视频样本 {decode_index} 的 PTS 或时长不符合 CFR 帧端点"));
        }
        if !seen.is_empty() {
            let frame = frame as usize;
            let mask = 1 << (frame % 8);
            if seen[frame / 8] & mask != 0 {
                return Err(format!("视频 CFR 网格中第 {frame} 帧重复"));
            }
            seen[frame / 8] |= mask;
        }
        dts += duration;
    }
    Ok(())
}

fn rescale_round(value: u64, from_timescale: u32, to_timescale: u32) -> Result<u64, String> {
    if from_timescale == 0 || to_timescale == 0 {
        return Err("时基为 0".to_string());
    }
    let numerator = u128::from(value) * u128::from(to_timescale);
    let rounded = (numerator + u128::from(from_timescale) / 2) / u128::from(from_timescale);
    u64::try_from(rounded).map_err(|_| "时基换算溢出".to_string())
}

fn validate_container(
    inspection: &ContainerInspection,
    kind: ContainerKind,
    expectations: &ContainerExpectations,
    remux_report: Option<&RemuxReport>,
) -> Result<(), ExportError> {
    if inspection.kind != kind {
        return Err(verification_error(kind, "容器类型与校验上下文不一致"));
    }
    let label = kind.label();
    let videos: Vec<&ContainerTrack> = inspection
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video)
        .collect();
    let audios: Vec<&ContainerTrack> = inspection
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Audio)
        .collect();
    if videos.len() != 1 {
        return Err(verification_error(
            kind,
            format!("{label} 应恰有 1 条视频轨，实际 {} 条", videos.len()),
        ));
    }
    let expected_audio_tracks = usize::from(expectations.audio_valid_samples != 0);
    if audios.len() != expected_audio_tracks {
        return Err(verification_error(
            kind,
            format!("{label} 应恰有 {expected_audio_tracks} 条音频轨，实际 {} 条", audios.len()),
        ));
    }
    let video = videos[0];

    if &video.sample_entry != b"avc1" {
        return Err(verification_error(
            kind,
            format!(
                "{label} 视频样本描述为 {:?}，非 avc1",
                String::from_utf8_lossy(&video.sample_entry)
            ),
        ));
    }
    if video.media_timescale == 0 {
        return Err(verification_error(kind, format!("{label} 视频时基为 0")));
    }
    if u64::from(video.sample_count) != expectations.video_frames {
        return Err(verification_error(
            kind,
            format!(
                "{label} 视频样本表 stsz={} 与计划帧数 {} 不一致",
                video.sample_count, expectations.video_frames
            ),
        ));
    }
    if let Some(audio) = audios.first() {
        validate_audio_track(audio, inspection, expectations, label)?;
    }
    validate_video_timing(video, inspection.movie_timescale, expectations.fps)
        .map_err(|message| verification_error(kind, format!("{label} {message}")))?;
    if let Some(report) = remux_report {
        verify_remux_report(inspection, report, expectations, kind)?;
    }
    Ok(())
}

fn validate_audio_track(
    audio: &ContainerTrack,
    inspection: &ContainerInspection,
    expectations: &ContainerExpectations,
    label: &str,
) -> Result<(), ExportError> {
    if &audio.sample_entry != b"mp4a" {
        return Err(ExportError::AudioEditMismatch(format!(
            "{label} 音频样本描述为 {:?}，非 mp4a",
            String::from_utf8_lossy(&audio.sample_entry)
        )));
    }
    if audio.media_timescale != SAMPLE_RATE {
        return Err(ExportError::AudioEditMismatch(format!(
            "{label} 音频媒体时基 {} 与 48k 采样率不一致",
            audio.media_timescale
        )));
    }
    if audio.sample_count == 0 {
        return Err(ExportError::AudioEditMismatch(format!(
            "{label} 音频样本数为 0"
        )));
    }
    if audio.media_duration < expectations.audio_valid_samples {
        return Err(ExportError::AudioEditMismatch(format!(
            "{label} 音频实际媒体时长 {} tick 小于有效 PCM 帧数 {}",
            audio.media_duration, expectations.audio_valid_samples
        )));
    }
    match &audio.edits {
        Some(entries) => {
            if entries.len() != 1 {
                return Err(ExportError::AudioEditMismatch(format!(
                    "{label} 音频 elst 应为 1 条媒体编辑（不含前后空档），实际 {} 条",
                    entries.len()
                )));
            }
            let entry = entries[0];
            if entry.media_time < 0 {
                return Err(ExportError::AudioEditMismatch(format!(
                    "{label} 音频 elst media_time {} 非法（应为非负媒体起点）",
                    entry.media_time
                )));
            }
            let expected_scaled = u128::from(expectations.audio_valid_samples)
                * u128::from(inspection.movie_timescale);
            let actual_scaled = u128::from(entry.segment_duration)
                * u128::from(SAMPLE_RATE);
            if expected_scaled != actual_scaled {
                return Err(ExportError::AudioEditMismatch(format!(
                    "{label} 音频 elst 段时长 {} / {} 与有效 PCM 帧数 {} / {SAMPLE_RATE} 不一致",
                    entry.segment_duration,
                    inspection.movie_timescale,
                    expectations.audio_valid_samples
                )));
            }
            if let Some(priming) = expectations.trusted_priming_frames {
                let expected_media_time = i64::try_from(priming).map_err(|_| {
                    ExportError::AudioEditMismatch(
                        "可信 priming 帧数超出 elst 表示范围".to_string(),
                    )
                })?;
                if entry.media_time != expected_media_time {
                    return Err(ExportError::AudioEditMismatch(format!(
                        "{label} 已有音频 elst media_time {} 与可信 priming 帧数 {priming} 矛盾",
                        entry.media_time
                    )));
                }
            }
            let effective_end = u64::try_from(entry.media_time)
                .ok()
                .and_then(|start| start.checked_add(expectations.audio_valid_samples));
            if effective_end.is_none_or(|end| end > audio.media_duration) {
                return Err(ExportError::AudioEditMismatch(format!(
                    "{label} 音频 elst 有效区间起点 {} + 有效帧数 {} 超出媒体时长 {}",
                    entry.media_time,
                    expectations.audio_valid_samples,
                    audio.media_duration
                )));
            }
        }
        None => {
            if expectations.require_audio_elst {
                return Err(ExportError::AudioEditMismatch(format!(
                    "{label} 音频轨缺少 edts/elst，无法按有效 PCM 帧数 {} 核对",
                    expectations.audio_valid_samples
                )));
            }
            if let Some(priming) = expectations.trusted_priming_frames {
                let required = priming
                    .checked_add(expectations.audio_valid_samples)
                    .ok_or_else(|| {
                        ExportError::AudioEditMismatch(
                            "可信 priming + 有效帧数溢出".to_string(),
                        )
                    })?;
                if audio.media_duration < required {
                    return Err(ExportError::AudioEditMismatch(format!(
                        "{label} 可信 priming {priming} + 有效帧数 {} 超出音频媒体时长 {}",
                        expectations.audio_valid_samples, audio.media_duration
                    )));
                }
            }
        }
    }
    Ok(())
}

fn verify_remux_report(
    inspection: &ContainerInspection,
    report: &RemuxReport,
    expectations: &ContainerExpectations,
    kind: ContainerKind,
) -> Result<(), ExportError> {
    let label = kind.label();
    if report.movie_timescale == 0 {
        return Err(verification_error(
            kind,
            format!("{label} report movie_timescale 为 0"),
        ));
    }
    if inspection.movie_timescale != report.movie_timescale {
        return Err(verification_error(
            kind,
            format!(
                "{label} 实际 movie_timescale {} 与报告 {} 不一致",
                inspection.movie_timescale, report.movie_timescale
            ),
        ));
    }
    if inspection.movie_duration != report.movie_duration {
        return Err(verification_error(
            kind,
            format!(
                "{label} 实际 movie_duration {} 与报告 {} 不一致",
                inspection.movie_duration, report.movie_duration
            ),
        ));
    }
    if inspection.file_bytes != report.file_bytes {
        return Err(verification_error(
            kind,
            format!(
                "{label} 实际大小 {} 字节与报告 {} 字节不一致",
                inspection.file_bytes, report.file_bytes
            ),
        ));
    }
    if report.tracks.len() != inspection.tracks.len() {
        return Err(verification_error(
            kind,
            format!(
                "{label} 实际轨道数 {} 与报告 {} 不一致",
                inspection.tracks.len(),
                report.tracks.len()
            ),
        ));
    }
    for (actual, reported) in inspection.tracks.iter().zip(report.tracks.iter()) {
        if actual.kind != reported.kind {
            return Err(verification_error(
                kind,
                format!("{label} 轨道顺序或类型与报告不一致"),
            ));
        }
        if reported.track_id != actual.track_id
            || reported.media_timescale != actual.media_timescale
            || reported.media_duration != actual.media_duration
            || reported.sample_count != actual.sample_count
        {
            return Err(verification_error(
                kind,
                format!(
                    "{label} 轨道 #{} 报告（timescale {} duration {} samples {}）与实际（timescale {} duration {} samples {}）不一致",
                    actual.track_id,
                    reported.media_timescale,
                    reported.media_duration,
                    reported.sample_count,
                    actual.media_timescale,
                    actual.media_duration,
                    actual.sample_count
                ),
            ));
        }
        let actual_presentation = actual
            .movie_presentation_duration(report.movie_timescale)
            .map_err(|message| verification_error(kind, message))?;
        if reported.presentation_duration_movie != actual_presentation {
            return Err(verification_error(
                kind,
                format!(
                    "{label} 轨道 #{} 报告呈现时长 {} 与实际 elst/样本表 {} 不一致",
                    actual.track_id,
                    reported.presentation_duration_movie,
                    actual_presentation
                ),
            ));
        }
        if reported.edit_start_media_ticks != actual.edits_start_media_ticks() {
            return Err(verification_error(
                kind,
                format!(
                    "{label} 轨道 #{} 报告编辑起点 {:?} 与实际 {:?} 不一致",
                    actual.track_id,
                    reported.edit_start_media_ticks,
                    actual.edits_start_media_ticks()
                ),
            ));
        }
        if actual.kind == TrackKind::Audio {
            if let Some(reported_submitted) = reported.audio_submitted_pcm_frames {
                if reported_submitted != expectations.submitted_samples {
                    return Err(ExportError::AudioEditMismatch(format!(
                        "{label} 重封装报告提交 PCM 帧数 {reported_submitted} 与实际成功提交 {} 不一致",
                        expectations.submitted_samples
                    )));
                }
                if expectations.trusted_priming_frames.is_none() {
                    return Err(ExportError::AudioEditMismatch(format!(
                        "{label} 使用合成 AudioEditSpec 却缺少可信 priming 帧数记录"
                    )));
                }
            }
            if let Some(tail_padding) = reported.audio_tail_padding_frames {
                let Some(entry) = actual
                    .edits
                    .as_ref()
                    .and_then(|entries| entries.iter().rev().find(|entry| entry.media_time >= 0))
                else {
                    return Err(ExportError::AudioEditMismatch(format!(
                        "{label} 报告含尾部填充但实际音频轨没有媒体编辑"
                    )));
                };
                let end = u64::try_from(entry.media_time)
                    .ok()
                    .and_then(|start| start.checked_add(expectations.audio_valid_samples));
                if end.and_then(|end| end.checked_add(tail_padding))
                    != Some(actual.media_duration)
                {
                    return Err(ExportError::AudioEditMismatch(format!(
                        "{label} 音频尾部填充 {tail_padding} 与媒体时长 {} 不一致（起点 {}，有效帧 {}）",
                        actual.media_duration,
                        entry.media_time,
                        expectations.audio_valid_samples
                    )));
                }
            }
        }
    }
    Ok(())
}

// ── 单元测试（宿主注入模拟素材与编码后端） ──────────────────────────────────

#[cfg(test)]
mod tests {
    use super::super::assets::{AssetSession, MediaDecoder, MediaOpener};
    use super::super::effects::EffectError;
    use super::super::reader::{BgraFrame, MediaError, PcmChunk, PcmStatus, VideoFrameTiming};
    use super::super::timeline::{NormRect, Rational, Source, Timeline};
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::Mutex;
    use std::thread::{self, ThreadId};

    static TEST_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn r(num: i128, den: i128) -> Rational {
        Rational::new(num, den).unwrap()
    }

    struct TempFolder {
        path: PathBuf,
        files: Vec<PathBuf>,
    }

    impl TempFolder {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "keymint_quick_clip_export_{}_{}_{}",
                std::process::id(),
                tag,
                TEST_TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            fs::create_dir(&path).expect("无法创建独占测试临时目录");
            Self {
                path,
                files: Vec::new(),
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn register(&mut self, name: &str) -> PathBuf {
            let path = self.path.join(name);
            self.files.push(path.clone());
            path
        }

        fn write_file(&mut self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path.join(name);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .expect("无法创建测试夹具文件");
            file.write_all(bytes).expect("无法写入测试夹具文件");
            file.flush().expect("无法刷新测试夹具文件");
            self.files.push(path.clone());
            path
        }
    }

    impl Drop for TempFolder {
        fn drop(&mut self) {
            for path in &self.files {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("无法清理测试临时文件「{}」：{error}", path.display())
                    }
                }
            }
            if let Err(error) = fs::remove_dir(&self.path) {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("无法清理测试临时目录「{}」：{error}", self.path.display());
                }
            }
        }
    }

    fn temp_entries(folder: &TempFolder) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn assert_no_temp_files(folder: &TempFolder) {
        let leftovers: Vec<String> = temp_entries(folder)
            .into_iter()
            .filter(|name| name.starts_with(TEMP_PREFIX))
            .collect();
        assert!(
            leftovers.is_empty(),
            "导出失败/取消/成功后仍残留临时文件：{leftovers:?}"
        );
    }

    #[derive(Clone, Debug)]
    struct FakeSourceSpec {
        width: u32,
        height: u32,
        tag: u8,
        video_fail_at_call: Option<usize>,
        pcm_fail_at_call: Option<usize>,
        first_pts_100ns: Option<i64>,
    }

    impl FakeSourceSpec {
        fn video(width: u32, height: u32, tag: u8) -> Self {
            Self {
                width,
                height,
                tag,
                video_fail_at_call: None,
                pcm_fail_at_call: None,
                first_pts_100ns: None,
            }
        }
    }

    #[derive(Default)]
    struct FakeMediaState {
        specs: HashMap<String, FakeSourceSpec>,
        opener_threads: Vec<ThreadId>,
        frame_calls: Vec<(String, i64)>,
        pcm_calls: Vec<(String, u64, usize)>,
        frame_call_count: usize,
        pcm_call_count: usize,
    }

    struct FakeMedia {
        state: Arc<Mutex<FakeMediaState>>,
    }

    impl FakeMedia {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeMediaState::default())),
            }
        }

        fn register(
            &self,
            table: &mut AssetTable,
            source: &Source,
            path: &Path,
            spec: FakeSourceSpec,
        ) {
            table
                .register(source.id(), source.name.clone(), path)
                .unwrap();
            self.state
                .lock()
                .unwrap()
                .specs
                .insert(path.to_string_lossy().into_owned(), spec);
        }

        fn opener(&self) -> FakeOpener {
            FakeOpener {
                state: Arc::clone(&self.state),
            }
        }

        fn snapshot(&self) -> FakeMediaSnapshot {
            let state = self.state.lock().unwrap();
            FakeMediaSnapshot {
                opener_threads: state.opener_threads.clone(),
                frame_calls: state.frame_calls.clone(),
                pcm_calls: state.pcm_calls.clone(),
            }
        }
    }

    struct FakeMediaSnapshot {
        opener_threads: Vec<ThreadId>,
        frame_calls: Vec<(String, i64)>,
        pcm_calls: Vec<(String, u64, usize)>,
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

    struct FakeDecoder {
        path: String,
        spec: FakeSourceSpec,
        state: Arc<Mutex<FakeMediaState>>,
    }

    impl MediaOpener for FakeOpener {
        type Reader = FakeDecoder;

        fn open(&self, path: &Path) -> Result<Self::Reader, MediaError> {
            let key = path.to_string_lossy().into_owned();
            let mut state = self.state.lock().unwrap();
            state.opener_threads.push(thread::current().id());
            let spec = state
                .specs
                .get(&key)
                .cloned()
                .ok_or_else(|| MediaError::Corrupt(format!("模拟素材未注册：{key}")))?;
            drop(state);
            Ok(FakeDecoder {
                path: key,
                spec,
                state: Arc::clone(&self.state),
            })
        }
    }

    impl MediaDecoder for FakeDecoder {
        fn frame_at_100ns(
            &mut self,
            source_100ns: i64,
            out: &mut BgraFrame,
        ) -> Result<VideoFrameTiming, MediaError> {
            let mut state = self.state.lock().unwrap();
            state.frame_call_count += 1;
            let call = state.frame_call_count;
            state.frame_calls.push((self.path.clone(), source_100ns));
            drop(state);
            if self.spec.video_fail_at_call == Some(call) {
                return Err(MediaError::Corrupt(format!(
                    "模拟视频读源损坏第 {call} 次"
                )));
            }
            if let Some(first_pts_100ns) = self.spec.first_pts_100ns {
                if source_100ns < first_pts_100ns {
                    return Err(MediaError::BeforeStart { first_pts_100ns });
                }
            }
            let width = self.spec.width;
            let height = self.spec.height;
            let stride = width * 4;
            let len = (width as usize) * (height as usize) * 4;
            let mut bgra = vec![0u8; len];
            let shade = (source_100ns.rem_euclid(97)) as u8;
            for pixel in bgra.chunks_exact_mut(4) {
                pixel[0] = self.spec.tag;
                pixel[1] = shade;
                pixel[2] = self.spec.tag.wrapping_add(1);
                pixel[3] = 255;
            }
            *out = BgraFrame {
                width,
                height,
                stride,
                pts_us: (source_100ns / 10).max(0),
                duration_us: 0,
                bgra,
            };
            Ok(VideoFrameTiming {
                pts_100ns: source_100ns,
                duration_100ns: 0,
            })
        }

        fn pcm_at(
            &mut self,
            start_sample: u64,
            frames: usize,
            out: &mut Vec<f32>,
        ) -> Result<PcmChunk, MediaError> {
            let mut state = self.state.lock().unwrap();
            state.pcm_call_count += 1;
            let call = state.pcm_call_count;
            state.pcm_calls.push((self.path.clone(), start_sample, frames));
            drop(state);
            if self.spec.pcm_fail_at_call == Some(call) {
                return Err(MediaError::Corrupt(format!(
                    "模拟 PCM 读源损坏第 {call} 次"
                )));
            }
            out.clear();
            out.resize(frames * 2, 0.0);
            for index in 0..frames {
                let absolute = start_sample + index as u64;
                let value = if absolute % 2 == 0 { 0.5 } else { -0.25 };
                out[index * 2] = value;
                out[index * 2 + 1] = -value;
            }
            Ok(PcmChunk {
                frames,
                status: PcmStatus::Data,
                start_sample,
            })
        }
    }

    #[derive(Clone, Debug)]
    struct VideoWrite {
        pts_100ns: i64,
        duration_100ns: i64,
        bgra_len: usize,
        first_byte: u8,
    }

    #[derive(Clone, Debug)]
    struct AudioWrite {
        pts_100ns: i64,
        duration_100ns: i64,
        pcm16: Vec<i16>,
    }

    #[derive(Default)]
    struct EncoderLog {
        specs: Vec<EncoderSpec>,
        videos: Vec<VideoWrite>,
        audios: Vec<AudioWrite>,
        open_calls: usize,
        video_attempts: usize,
        audio_attempts: usize,
        finish_calls: usize,
        fail_open: Option<String>,
        fail_video_at: Option<usize>,
        fail_audio_at: Option<usize>,
        fail_finish: bool,
        omit_stage_on_finish: bool,
        finish_payload: Option<Vec<u8>>,
        create_target_on_finish: Option<(PathBuf, Vec<u8>)>,
        residual_dir_at_stage_on_fail: bool,
        replace_raw_with_residual_dir_on_finish: bool,
    }

    struct FakeBackend {
        log: Arc<Mutex<EncoderLog>>,
    }

    impl FakeBackend {
        fn new(log: Arc<Mutex<EncoderLog>>) -> Self {
            Self { log }
        }
    }

    impl EncoderBackend for FakeBackend {
        type Encoder = FakeEncoder;

        fn open(&self, spec: &EncoderSpec) -> Result<Self::Encoder, String> {
            {
                let mut log = self.log.lock().unwrap();
                log.open_calls += 1;
                log.specs.push(spec.clone());
                if let Some(message) = &log.fail_open {
                    return Err(message.clone());
                }
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&spec.temp_path)
                .map_err(|error| format!("模拟编码器创建原始临时文件失败：{error}"))?;
            file.write_all(b"fake-raw-mp4")
                .map_err(|error| format!("模拟编码器写入原始临时文件失败：{error}"))?;
            file.flush()
                .map_err(|error| format!("模拟编码器刷新原始临时文件失败：{error}"))?;
            let (video_start, audio_start) = {
                let log = self.log.lock().unwrap();
                (log.videos.len(), log.audios.len())
            };
            Ok(FakeEncoder {
                log: Arc::clone(&self.log),
                stage_path: spec.stage_path.clone(),
                temp_path: spec.temp_path.clone(),
                video_start,
                audio_start,
            })
        }
    }

    struct FakeEncoder {
        log: Arc<Mutex<EncoderLog>>,
        stage_path: PathBuf,
        temp_path: PathBuf,
        video_start: usize,
        audio_start: usize,
    }

    impl ClipEncoder for FakeEncoder {
        fn write_video_bgra(&mut self, bgra: &[u8], pts_100ns: i64) -> Result<(), String> {
            self.write_video_bgra_with_duration(bgra, pts_100ns, 333_333)
        }

        fn write_video_bgra_with_duration(
            &mut self,
            bgra: &[u8],
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<(), String> {
            let mut log = self.log.lock().unwrap();
            log.video_attempts += 1;
            let attempt = log.video_attempts;
            if log.fail_video_at == Some(attempt) {
                return Err(format!("模拟视频写入失败第 {attempt} 次"));
            }
            log.videos.push(VideoWrite {
                pts_100ns,
                duration_100ns,
                bgra_len: bgra.len(),
                first_byte: bgra.first().copied().unwrap_or(0),
            });
            Ok(())
        }

        fn write_audio_pcm16(
            &mut self,
            pcm16: &[i16],
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<(), String> {
            let mut log = self.log.lock().unwrap();
            log.audio_attempts += 1;
            let attempt = log.audio_attempts;
            if log.fail_audio_at == Some(attempt) {
                return Err(format!("模拟音频写入失败第 {attempt} 次"));
            }
            log.audios.push(AudioWrite {
                pts_100ns,
                duration_100ns,
                pcm16: pcm16.to_vec(),
            });
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            let (
                stage_path,
                temp_path,
                payload,
                omit_stage,
                create_target,
                fail_finish,
                residual_dir_on_fail,
                replace_raw_with_dir,
            ) = {
                let mut log = self.log.lock().unwrap();
                log.finish_calls += 1;
                let payload = log.finish_payload.clone().or_else(|| {
                    let durations: Vec<i64> = log.videos[self.video_start..]
                        .iter()
                        .map(|video| video.duration_100ns)
                        .collect();
                    let audio_frames: u64 = log.audios[self.audio_start..]
                        .iter()
                        .map(|audio| (audio.pcm16.len() / 2) as u64)
                        .sum();
                    Some(build_test_mp4_from_writes(&durations, audio_frames))
                });
                (
                    self.stage_path.clone(),
                    self.temp_path.clone(),
                    payload,
                    log.omit_stage_on_finish,
                    log.create_target_on_finish.clone(),
                    log.fail_finish,
                    log.residual_dir_at_stage_on_fail,
                    log.replace_raw_with_residual_dir_on_finish,
                )
            };
            if fail_finish {
                if residual_dir_on_fail {
                    let _ = fs::remove_file(&temp_path);
                    let _ = fs::create_dir(&stage_path);
                    let _ = fs::write(stage_path.join("残留"), b"block");
                }
                return Err("模拟编码器 finalize 失败".to_string());
            }
            match fs::remove_file(&temp_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("模拟清理原始临时文件失败：{error}")),
            }
            if replace_raw_with_dir {
                fs::create_dir(&temp_path)
                    .map_err(|error| format!("模拟残留目录创建失败：{error}"))?;
                fs::write(temp_path.join("残留"), b"block")
                    .map_err(|error| format!("模拟残留目录写入失败：{error}"))?;
            }
            if let Some((target, bytes)) = create_target {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|error| format!("模拟并发目标创建失败：{error}"))?;
                file.write_all(&bytes)
                    .map_err(|error| format!("模拟并发目标写入失败：{error}"))?;
                file.flush()
                    .map_err(|error| format!("模拟并发目标刷新失败：{error}"))?;
            }
            if omit_stage {
                return Ok(());
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&stage_path)
                .map_err(|error| format!("模拟暂存 MP4 创建失败：{error}"))?;
            let bytes = payload.unwrap_or_else(|| b"fake-mp4-output".to_vec());
            file.write_all(&bytes)
                .map_err(|error| format!("模拟暂存 MP4 写入失败：{error}"))?;
            file.flush()
                .map_err(|error| format!("模拟暂存 MP4 刷新失败：{error}"))?;
            Ok(())
        }
    }

    fn register_source(
        media: &FakeMedia,
        table: &mut AssetTable,
        duration: Rational,
        tag: u8,
        path_name: &str,
    ) -> Source {
        let source = Source::cfr(format!("源{tag}.mp4"), duration, FrameRate::Fps30).unwrap();
        let path = PathBuf::from(path_name);
        media.register(
            table,
            &source,
            &path,
            FakeSourceSpec::video(4, 2, tag),
        );
        source
    }

    fn make_request(
        timeline: &Timeline,
        assets: Arc<AssetTable>,
        output: PathBuf,
        settings: ExportSettings,
    ) -> ExportRequest {
        ExportRequest::new(timeline, assets, output, settings).unwrap().with_test_audio()
    }

    fn run_export_with_fakes(
        request: ExportRequest,
        cancel: CancelToken,
        media: &FakeMedia,
        log: Arc<Mutex<EncoderLog>>,
        progress: impl FnMut(ExportProgress) + Send + 'static,
    ) -> Result<ExportReport, ExportError> {
        let opener = media.opener();
        start_export_with(
            request,
            cancel,
            move |table| AssetSession::with_opener(table, opener),
            FakeBackend::new(log),
            progress,
        )?
        .join()
    }

    fn small_canvas(width: u32, height: u32) -> Canvas {
        Canvas { width, height }
    }

    fn eleven_second_timeline(
        media: &FakeMedia,
        table: &mut AssetTable,
        mute_middle: bool,
    ) -> Timeline {
        let sources: Vec<Source> = (1..=3)
            .map(|tag| register_source(media, table, r(1, 1), tag, &format!("fake-{tag}.mp4")))
            .collect();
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
        if mute_middle {
            timeline.select(ids[1]).unwrap();
            assert!(timeline.toggle_mute().unwrap());
        }
        timeline
    }

    #[test]
    fn defaults_are_mp4_30_with_fixed_even_export_canvas() {
        let settings = ExportSettings::default();
        assert_eq!(settings.format, ExportFormat::Mp4);
        assert_eq!(settings.fps, FrameRate::Fps30);
        assert_eq!(settings.canvas, EXPORT_CANVAS);
        assert_eq!(
            settings.canvas,
            Canvas {
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(settings.canvas.width % 2, 0);
        assert_eq!(settings.canvas.height % 2, 0);
    }

    #[test]
    fn absolute_endpoint_math_and_pcm16_conversion_are_exact_and_fail_fast() {
        assert_eq!(endpoint_100ns(0, SAMPLE_RATE).unwrap(), 0);
        assert_eq!(endpoint_100ns(1, SAMPLE_RATE).unwrap(), 208);
        assert_eq!(endpoint_100ns(2, SAMPLE_RATE).unwrap(), 416);
        assert_eq!(endpoint_100ns(3, SAMPLE_RATE).unwrap(), 625);
        assert_eq!(endpoint_100ns(48_000, SAMPLE_RATE).unwrap(), 10_000_000);
        assert_eq!(
            endpoint_100ns(333, FrameRate::Fps30.fps()).unwrap(),
            111_000_000
        );
        assert_eq!(
            endpoint_100ns(666, FrameRate::Fps60.fps()).unwrap(),
            111_000_000
        );
        assert_eq!(
            endpoint_100ns(334, FrameRate::Fps30.fps()).unwrap(),
            111_333_333
        );
        assert_eq!(
            endpoint_100ns(532_801, SAMPLE_RATE).unwrap(),
            111_000_208
        );
        assert!(matches!(
            endpoint_100ns(u64::MAX, FrameRate::Fps30.fps()),
            Err(ExportError::TimestampOverflow)
        ));
        assert!(matches!(
            endpoint_100ns(1, 0),
            Err(ExportError::TimestampOverflow)
        ));

        let mut pcm = Vec::new();
        encode_pcm16(&[0.0, -1.0, 1.0, 2.0, -2.0, 0.5], 0, &mut pcm).unwrap();
        assert_eq!(pcm, vec![0, -32767, 32767, 32767, -32768, 16384]);
        assert!(matches!(
            encode_pcm16(&[0.0, 1.0, 2.0], 7, &mut pcm),
            Err(ExportError::InvalidAudioBlock {
                frames: 1,
                samples: 3
            })
        ));
        assert!(matches!(
            encode_pcm16(&[0.0, f32::NAN, 1.0, 1.0], 42, &mut pcm),
            Err(ExportError::InvalidAudioSample { frame: 42 })
        ));
        assert!(matches!(
            encode_pcm16(&[0.0, 1.0, f32::INFINITY, 0.0], 9, &mut pcm),
            Err(ExportError::InvalidAudioSample { frame: 10 })
        ));
    }

    #[test]
    fn exports_11_1s_with_333_and_666_frames_532800_samples_exact_timestamps_and_silence() {
        let mut folder = TempFolder::new("eleven");
        for (fps, expected_frames, expected_joints) in [
            (
                FrameRate::Fps30,
                333u64,
                [(0usize, 1u8), (299, 1), (300, 2), (329, 2), (330, 3), (332, 3)],
            ),
            (
                FrameRate::Fps60,
                666u64,
                [
                    (0usize, 1u8),
                    (599, 1),
                    (600, 2),
                    (659, 2),
                    (660, 3),
                    (665, 3),
                ],
            ),
        ] {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let timeline = eleven_second_timeline(&media, &mut table, true);
            let assets = Arc::new(table);
            let canvas = small_canvas(16, 8);
            let settings = ExportSettings {
                format: ExportFormat::Mp4,
                fps,
                canvas,
            };
            let target = folder.register(&format!("clip-{}.mp4", fps.fps()));
            let request = make_request(&timeline, Arc::clone(&assets), target.clone(), settings);
            let frozen_plan_frames = request.plan().frame_count(fps).unwrap();
            assert_eq!(frozen_plan_frames, expected_frames);
            assert_eq!(request.plan().sample_count(), 532_800);
            // 冻结后继续改时间轴（删除片段），不得影响已建请求。
            let mut mutated = timeline;
            mutated.select(mutated.segments()[1].id).unwrap();
            mutated.delete().unwrap();
            assert!(mutated.total() != request.plan().total());

            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let records: Arc<Mutex<Vec<(ThreadId, ExportProgress)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let record_thread = thread::current().id();
            let progress_records = Arc::clone(&records);
            let report = run_export_with_fakes(
                request,
                CancelToken::new(),
                &media,
                Arc::clone(&log),
                move |progress| {
                    progress_records
                        .lock()
                        .unwrap()
                        .push((thread::current().id(), progress));
                },
            )
            .unwrap();
            assert_eq!(report.path, target);
            assert_eq!(report.format, ExportFormat::Mp4);
            assert_eq!(report.fps, fps);
            assert_eq!(report.canvas, canvas);
            assert_eq!(report.video_frames, expected_frames);
            assert_eq!(report.audio_valid_samples, 532_800);
            assert_eq!(report.audio_submitted_samples, 532_800);
            assert_eq!(report.video_duration_100ns, 111_000_000);
            assert_eq!(report.audio_duration_100ns, 111_000_000);
            assert_ne!(report.audio_duration_100ns % 10_000_000, 0);
            assert!(report.mov.is_none());
            assert_eq!(report.file_bytes, fs::metadata(&target).unwrap().len());
            let target_inspection =
                inspect_container(&target, ContainerKind::Mp4).unwrap();
            assert_eq!(target_inspection.kind, ContainerKind::Mp4);
            assert_eq!(target_inspection.tracks.len(), 2);
            let inspected_video = target_inspection
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Video)
                .unwrap();
            assert_eq!(inspected_video.sample_count as u64, expected_frames);
            assert_eq!(inspected_video.media_duration, 111_000_000);
            assert_eq!(inspected_video.media_timescale, 10_000_000);
            assert_eq!(inspected_video.sample_entry, *b"avc1");
            let inspected_audio = target_inspection
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Audio)
                .unwrap();
            assert_eq!(inspected_audio.sample_entry, *b"mp4a");
            assert_eq!(inspected_audio.media_timescale, SAMPLE_RATE);
            assert!(inspected_audio.sample_count > 0);
            assert!(inspected_audio.media_duration >= 532_800);
            assert!(target.exists());
            assert_no_temp_files(&folder);

            let log = log.lock().unwrap();
            assert_eq!(log.open_calls, 1);
            assert_eq!(log.finish_calls, 1);
            assert_eq!(log.videos.len() as u64, expected_frames);
            for (index, write) in log.videos.iter().enumerate() {
                let frame = index as u64;
                assert_eq!(
                    write.pts_100ns,
                    endpoint_100ns(frame, fps.fps()).unwrap()
                );
                assert_eq!(
                    write.duration_100ns,
                    endpoint_100ns(frame + 1, fps.fps()).unwrap() - write.pts_100ns
                );
                assert_eq!(write.bgra_len, (canvas.width * canvas.height * 4) as usize);
            }
            let video_duration_sum: i64 = log
                .videos
                .iter()
                .map(|write| write.duration_100ns)
                .sum();
            assert_eq!(video_duration_sum, 111_000_000);
            for (index, write) in log.videos.iter().enumerate() {
                if index > 0 {
                    assert!(write.pts_100ns > log.videos[index - 1].pts_100ns);
                }
            }
            for (frame, tag) in expected_joints {
                assert_eq!(log.videos[frame].first_byte, tag, "帧 {frame} 源段标签");
            }
            assert_eq!(log.audios.len(), 521);
            let mut cursor = 0u64;
            let mut duration_sum = 0i64;
            let mut muted_block_checked = false;
            for (index, write) in log.audios.iter().enumerate() {
                let frames = write.pcm16.len() / 2;
                assert!(frames <= 1024);
                if index + 1 == log.audios.len() {
                    assert_eq!(frames, 320);
                } else {
                    assert_eq!(frames, 1024);
                }
                assert_eq!(write.pcm16.len(), frames * 2);
                let start = endpoint_100ns(cursor, SAMPLE_RATE).unwrap();
                let next = cursor + frames as u64;
                let end = endpoint_100ns(next, SAMPLE_RATE).unwrap();
                assert_eq!(write.pts_100ns, start);
                assert_eq!(write.duration_100ns, end - start);
                duration_sum += write.duration_100ns;
                if cursor <= 499_712 && next >= 500_736 {
                    assert!(
                        write.pcm16.iter().all(|sample| *sample == 0),
                        "静音片段应显式编码为全零 PCM"
                    );
                    muted_block_checked = true;
                }
                cursor = next;
            }
            assert_eq!(cursor, 532_800);
            assert_eq!(duration_sum, 111_000_000);
            assert!(muted_block_checked);
            assert!(log.audios[0].pcm16.iter().any(|sample| *sample != 0));
            assert!(log.audios.last().unwrap().pcm16.iter().any(|sample| *sample != 0));
            let spec = &log.specs[0];
            assert_eq!(spec.width, 16);
            assert_eq!(spec.height, 8);
            assert_eq!(spec.fps, fps.fps());
            assert!(spec.with_audio);
            assert_eq!(spec.temp_path.parent().unwrap(), folder.path());
            assert_eq!(spec.stage_path.parent().unwrap(), folder.path());
            assert_ne!(spec.temp_path, spec.stage_path);
            assert_ne!(spec.temp_path, target);
            assert_ne!(spec.stage_path, target);
            assert!(spec
                .temp_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(TEMP_PREFIX));
            drop(log);

            let media_snapshot = media.snapshot();
            assert!(!media_snapshot.opener_threads.is_empty());
            assert!(media_snapshot
                .opener_threads
                .iter()
                .all(|thread_id| *thread_id != record_thread));
            assert!(!media_snapshot.frame_calls.is_empty());
            assert!(!media_snapshot.pcm_calls.is_empty());
            let records = records.lock().unwrap();
            assert!(!records.is_empty());
            assert_eq!(records[0].1.stage, ExportStage::Preparing);
            assert!(records.iter().all(|(thread_id, _)| *thread_id != record_thread));
            assert_eq!(records.last().unwrap().1.stage, ExportStage::Publishing);
            assert_eq!(records.last().unwrap().1.video_frames_done, expected_frames);
            assert_eq!(records.last().unwrap().1.audio_samples_done, 532_800);
            let video_progress: Vec<u64> = records
                .iter()
                .filter(|(_, progress)| progress.stage == ExportStage::EncodingVideo)
                .map(|(_, progress)| progress.video_frames_done)
                .collect();
            assert_eq!(video_progress.first().copied(), Some(0));
            assert_eq!(video_progress.last().copied(), Some(expected_frames));
            let audio_progress: Vec<u64> = records
                .iter()
                .filter(|(_, progress)| progress.stage == ExportStage::EncodingAudio)
                .map(|(_, progress)| progress.audio_samples_done)
                .collect();
            assert_eq!(audio_progress.first().copied(), Some(0));
            assert_eq!(audio_progress.last().copied(), Some(532_800));
        }
        assert_eq!(
            temp_entries(&folder),
            vec![
                "clip-30.mp4".to_string(),
                "clip-60.mp4".to_string()
            ]
        );
        assert_no_temp_files(&folder);
    }

    #[test]
    fn fractional_tail_uses_absolute_endpoints_not_integer_seconds() {
        let mut folder = TempFolder::new("fraction");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let duration = r(11_100_001, 1_000_000);
        let source = register_source(&media, &mut table, duration.clone(), 1, "tail.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), duration, r(1, 1))
            .unwrap();
        let assets = Arc::new(table);
        let target = folder.register("fraction.mp4");
        let settings = ExportSettings {
            format: ExportFormat::Mp4,
            fps: FrameRate::Fps30,
            canvas: small_canvas(8, 8),
        };
        let request = make_request(&timeline, assets, target.clone(), settings);
        assert_eq!(request.plan().frame_count(FrameRate::Fps30).unwrap(), 334);
        assert_eq!(request.plan().sample_count(), 532_801);
        let log = Arc::new(Mutex::new(EncoderLog::default()));
        let report = run_export_with_fakes(
            request,
            CancelToken::new(),
            &media,
            Arc::clone(&log),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.video_frames, 334);
        assert_eq!(report.audio_valid_samples, 532_801);
        assert_eq!(report.audio_submitted_samples, 532_801);
        assert_eq!(report.video_duration_100ns, 111_333_333);
        assert_eq!(report.audio_duration_100ns, 111_000_208);
        assert_ne!(report.video_duration_100ns % 10_000_000, 0);
        assert_ne!(report.audio_duration_100ns % 10_000_000, 0);
        let log = log.lock().unwrap();
        assert_eq!(log.videos.len(), 334);
        assert_eq!(log.videos.last().unwrap().pts_100ns, 111_000_000);
        let video_duration_sum: i64 = log
            .videos
            .iter()
            .map(|write| write.duration_100ns)
            .sum();
        assert_eq!(video_duration_sum, 111_333_333);
        assert_eq!(
            log.videos.last().unwrap().duration_100ns,
            endpoint_100ns(334, 30).unwrap() - endpoint_100ns(333, 30).unwrap()
        );
        assert_eq!(log.audios.len(), 521);
        let last = log.audios.last().unwrap();
        assert_eq!(last.pcm16.len(), 321 * 2);
        let start = endpoint_100ns(532_480, SAMPLE_RATE).unwrap();
        let end = endpoint_100ns(532_801, SAMPLE_RATE).unwrap();
        assert_eq!(last.pts_100ns, start);
        assert_eq!(last.duration_100ns, end - start);
        let sum: i64 = log.audios.iter().map(|write| write.duration_100ns).sum();
        assert_eq!(sum, 111_000_208);
        drop(log);
        let inspection = inspect_container(&target, ContainerKind::Mp4).unwrap();
        let video_track = inspection
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .unwrap();
        assert_eq!(video_track.sample_count, 334);
        assert_eq!(video_track.media_timescale, 10_000_000);
        assert_eq!(video_track.media_duration, 111_333_333);
        let audio_track = inspection
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Audio)
            .unwrap();
        assert!(audio_track.sample_count > 0);
        assert!(audio_track.media_duration >= 532_801);
        assert_eq!(fs::metadata(&target).unwrap().len(), report.file_bytes);
        assert_no_temp_files(&folder);
    }

    #[test]
    fn rejects_empty_unknown_asset_odd_canvas_bad_output_and_source_target() {
        let mut folder = TempFolder::new("validation");
        let empty_timeline = Timeline::new();
        let target = folder.register("empty.mp4");
        let error = ExportRequest::new(
            &empty_timeline,
            Arc::new(AssetTable::new()),
            target.clone(),
            ExportSettings::default(),
        )
        .unwrap_err();
        assert!(matches!(error, ExportError::EmptyPlan), "实际：{error:?}");
        assert!(!target.exists());

        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = register_source(&media, &mut table, r(1, 1), 1, "fake-1.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source.clone(), r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let missing_target = folder.register("missing.mp4");
        let error = ExportRequest::new(
            &timeline,
            Arc::new(AssetTable::new()),
            missing_target.clone(),
            ExportSettings::default(),
        )
        .unwrap_err();
        assert!(matches!(error, ExportError::MissingAsset(id) if id == source.id()));
        assert!(!missing_target.exists());

        let assets = Arc::new(table.clone());
        let odd_target = folder.register("odd.mp4");
        let odd = ExportSettings {
            format: ExportFormat::Mp4,
            fps: FrameRate::Fps30,
            canvas: small_canvas(15, 16),
        };
        let error = ExportRequest::new(&timeline, Arc::clone(&assets), odd_target.clone(), odd)
            .unwrap_err();
        assert!(matches!(
            error,
            ExportError::Render(RenderError::Effect(EffectError::InvalidCanvas(_)))
        ));
        assert!(!odd_target.exists());

        let missing_parent = folder.path().join("does-not-exist").join("out.mp4");
        let error = ExportRequest::new(
            &timeline,
            Arc::clone(&assets),
            missing_parent.clone(),
            ExportSettings {
                canvas: small_canvas(8, 8),
                ..ExportSettings::default()
            },
        )
        .unwrap_err();
        assert!(matches!(error, ExportError::InvalidOutputPath { .. }));

        // 目标与注册源素材相同：即使文件真实存在也拒绝并保留原件。
        let source_file = folder.write_file("source.mp4", b"SOURCE-ORIGINAL");
        let mut source_table = AssetTable::new();
        let source_source =
            Source::cfr("源2.mp4", r(1, 1), FrameRate::Fps30).unwrap();
        media.register(
            &mut source_table,
            &source_source,
            &source_file,
            FakeSourceSpec::video(4, 2, 2),
        );
        let mut source_timeline = Timeline::new();
        source_timeline
            .append(source_source, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let error = ExportRequest::new(
            &source_timeline,
            Arc::new(source_table),
            source_file.clone(),
            ExportSettings {
                canvas: small_canvas(8, 8),
                ..ExportSettings::default()
            },
        )
        .unwrap_err();
        assert!(matches!(error, ExportError::TargetIsSource { .. }));
        assert_eq!(fs::read(&source_file).unwrap(), b"SOURCE-ORIGINAL");
        assert_no_temp_files(&folder);
    }

    #[test]
    fn mosaic_failure_and_source_read_errors_abort_without_publish_or_temp_residue() {
        let mut folder = TempFolder::new("failures");
        // 马赛克映射失败必须中止，不得回退未遮挡画面。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let source = register_source(&media, &mut table, r(1, 1), 3, "mosaic.mp4");
            {
                let mut state = media.state.lock().unwrap();
                let spec = state.specs.get_mut("mosaic.mp4").unwrap();
                spec.width = 16;
                spec.height = 16;
            }
            let mut timeline = Timeline::new();
            let id = timeline
                .append(source, r(0, 1), r(1, 1), r(1, 1))
                .unwrap();
            timeline.select(id).unwrap();
            timeline
                .add_mosaic(NormRect::new(0.25, 0.25, 1e-20, 1e-20).unwrap())
                .unwrap();
            let target = folder.register("mosaic.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(16, 16),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let error = run_export_with_fakes(
                request,
                CancelToken::new(),
                &media,
                Arc::clone(&log),
                |_| {},
            )
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    ExportError::Render(RenderError::Effect(EffectError::MosaicFailed(_)))
                ),
                "实际：{error:?}"
            );
            assert!(!target.exists());
            let log = log.lock().unwrap();
            assert_eq!(log.open_calls, 1);
            assert!(log.videos.is_empty());
            assert_eq!(log.finish_calls, 0);
            assert_no_temp_files(&folder);
        }

        // 视频读源损坏：第一帧后失败立即中止。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let source = register_source(&media, &mut table, r(1, 1), 4, "video-corrupt.mp4");
            {
                let mut state = media.state.lock().unwrap();
                state
                    .specs
                    .get_mut("video-corrupt.mp4")
                    .unwrap()
                    .video_fail_at_call = Some(2);
            }
            let mut timeline = Timeline::new();
            timeline
                .append(source, r(0, 1), r(1, 1), r(1, 1))
                .unwrap();
            let target = folder.register("video-corrupt.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(8, 8),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let error = run_export_with_fakes(
                request,
                CancelToken::new(),
                &media,
                Arc::clone(&log),
                |_| {},
            )
            .unwrap_err();
            match &error {
                ExportError::Render(RenderError::Asset(super::super::assets::AssetError::Media {
                    error: MediaError::Corrupt(_),
                    ..
                })) => {}
                other => panic!("应返回读源损坏错误，实际：{other:?}"),
            }
            assert!(!target.exists());
            let log = log.lock().unwrap();
            assert_eq!(log.videos.len(), 1);
            assert_eq!(log.finish_calls, 0);
            assert_no_temp_files(&folder);
        }

        // 前导空档（VFR 首帧前）与读取器 BeforeStart 必须明确归类为 BeforeFirstFrame，
        // 不得与读源损坏混淆，也不得以黑帧/未来帧兜底。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let source = Source::vfr(
                "前导空档.mp4",
                r(1, 1),
                vec![r(1, 2)],
            )
            .unwrap();
            media.register(
                &mut table,
                &source,
                Path::new("vfr-leading-gap.mp4"),
                FakeSourceSpec::video(4, 2, 21),
            );
            let mut timeline = Timeline::new();
            timeline
                .append(source, r(0, 1), r(1, 1), r(1, 1))
                .unwrap();
            let target = folder.register("vfr-leading-gap.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(8, 8),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let error = run_export_with_fakes(
                request,
                CancelToken::new(),
                &media,
                Arc::clone(&log),
                |_| {},
            )
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    ExportError::Render(RenderError::BeforeFirstFrame {
                        first_pts_100ns: None,
                        ..
                    })
                ),
                "实际：{error:?}"
            );
            assert!(media.snapshot().frame_calls.is_empty());
            assert!(log.lock().unwrap().videos.is_empty());
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let source = register_source(&media, &mut table, r(1, 1), 22, "before-start.mp4");
            {
                let mut state = media.state.lock().unwrap();
                state
                    .specs
                    .get_mut("before-start.mp4")
                    .unwrap()
                    .first_pts_100ns = Some(5_000_000);
            }
            let mut timeline = Timeline::new();
            timeline
                .append(source, r(0, 1), r(1, 1), r(1, 1))
                .unwrap();
            let target = folder.register("before-start.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(8, 8),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let error = run_export_with_fakes(
                request,
                CancelToken::new(),
                &media,
                Arc::clone(&log),
                |_| {},
            )
            .unwrap_err();
            match &error {
                ExportError::Render(RenderError::BeforeFirstFrame {
                    first_pts_100ns: Some(5_000_000),
                    ..
                }) => {}
                other => panic!("应归类为首帧前空档而非读源损坏，实际：{other:?}"),
            }
            assert!(log.lock().unwrap().videos.is_empty());
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 音频读源损坏：视频完成后在音频阶段立即中止。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let source = register_source(&media, &mut table, r(1, 1), 5, "audio-corrupt.mp4");
            {
                let mut state = media.state.lock().unwrap();
                state
                    .specs
                    .get_mut("audio-corrupt.mp4")
                    .unwrap()
                    .pcm_fail_at_call = Some(2);
            }
            let mut timeline = Timeline::new();
            timeline
                .append(source, r(0, 1), r(1, 1), r(1, 1))
                .unwrap();
            let target = folder.register("audio-corrupt.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(8, 8),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let error = run_export_with_fakes(
                request,
                CancelToken::new(),
                &media,
                Arc::clone(&log),
                |_| {},
            )
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    ExportError::Render(RenderError::Audio(super::super::audio::AudioError::SourceRead { .. }))
                ),
                "实际：{error:?}"
            );
            assert!(!target.exists());
            let log = log.lock().unwrap();
            assert_eq!(log.videos.len(), 30);
            assert!(!log.audios.is_empty());
            assert_eq!(log.finish_calls, 0);
            assert_no_temp_files(&folder);
        }
    }

    fn one_second_request(
        media: &FakeMedia,
        table: &mut AssetTable,
        folder: &mut TempFolder,
        target_name: &str,
    ) -> (ExportRequest, PathBuf) {
        let source = register_source(media, table, r(1, 1), 6, "cancel.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let target = folder.register(target_name);
        let request = make_request(
            &timeline,
            Arc::new(table.clone()),
            target.clone(),
            ExportSettings {
                canvas: small_canvas(8, 8),
                ..ExportSettings::default()
            },
        );
        (request, target)
    }

    #[test]
    fn cancellation_at_start_video_audio_and_finalizing_cleans_all_temporary_files() {
        let mut folder = TempFolder::new("cancel");

        // 启动前已取消：不打开编码器、不创建目标/临时文件。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "pre-cancel.mp4");
            let cancel = CancelToken::new();
            cancel.cancel();
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let error = run_export_with_fakes(
                request,
                cancel,
                &media,
                Arc::clone(&log),
                |_| {},
            )
            .unwrap_err();
            assert!(matches!(error, ExportError::Cancelled));
            assert_eq!(log.lock().unwrap().open_calls, 0);
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 视频阶段取消。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "video-cancel.mp4");
            let cancel = CancelToken::new();
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let cancel_for_progress = cancel.clone();
            let error = run_export_with_fakes(
                request,
                cancel,
                &media,
                Arc::clone(&log),
                move |progress| {
                    if progress.stage == ExportStage::EncodingVideo
                        && progress.video_frames_done >= 3
                    {
                        cancel_for_progress.cancel();
                    }
                },
            )
            .unwrap_err();
            assert!(matches!(error, ExportError::Cancelled));
            let log = log.lock().unwrap();
            assert_eq!(log.videos.len(), 3);
            assert_eq!(log.finish_calls, 0);
            assert!(!target.exists());
            drop(log);
            assert_no_temp_files(&folder);
        }

        // 音频阶段取消。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "audio-cancel.mp4");
            let cancel = CancelToken::new();
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let cancel_for_progress = cancel.clone();
            let error = run_export_with_fakes(
                request,
                cancel,
                &media,
                Arc::clone(&log),
                move |progress| {
                    if progress.stage == ExportStage::EncodingAudio
                        && progress.audio_samples_done >= 1024
                    {
                        cancel_for_progress.cancel();
                    }
                },
            )
            .unwrap_err();
            assert!(matches!(error, ExportError::Cancelled));
            let log = log.lock().unwrap();
            assert_eq!(log.audios.len(), 1);
            assert_eq!(log.finish_calls, 0);
            assert!(!target.exists());
            drop(log);
            assert_no_temp_files(&folder);
        }

        // finalize 前取消。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "finalize-cancel.mp4");
            let cancel = CancelToken::new();
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let cancel_for_progress = cancel.clone();
            let error = run_export_with_fakes(
                request,
                cancel,
                &media,
                Arc::clone(&log),
                move |progress| {
                    if progress.stage == ExportStage::Finalizing {
                        cancel_for_progress.cancel();
                    }
                },
            )
            .unwrap_err();
            assert!(matches!(error, ExportError::Cancelled));
            let log = log.lock().unwrap();
            assert_eq!(log.videos.len(), 30);
            assert_eq!(log.finish_calls, 0);
            assert!(!target.exists());
            drop(log);
            assert_no_temp_files(&folder);
        }
    }

    #[test]
    fn encoder_open_write_finalize_and_stage_failures_clean_temp_files() {
        let mut folder = TempFolder::new("encoder-fail");

        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "open-fail.mp4");
            let log = Arc::new(Mutex::new(EncoderLog {
                fail_open: Some("模拟打开失败".to_string()),
                ..EncoderLog::default()
            }));
            let error =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap_err();
            match error {
                ExportError::EncoderOpen(message) => assert!(message.contains("模拟打开失败")),
                other => panic!("实际：{other:?}"),
            }
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "video-write-fail.mp4");
            let log = Arc::new(Mutex::new(EncoderLog {
                fail_video_at: Some(3),
                ..EncoderLog::default()
            }));
            let error =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap_err();
            assert!(matches!(error, ExportError::EncoderWrite(_)), "实际：{error:?}");
            let log = log.lock().unwrap();
            assert_eq!(log.videos.len(), 2);
            assert_eq!(log.finish_calls, 0);
            assert!(!target.exists());
            drop(log);
            assert_no_temp_files(&folder);
        }

        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "audio-write-fail.mp4");
            let log = Arc::new(Mutex::new(EncoderLog {
                fail_audio_at: Some(1),
                ..EncoderLog::default()
            }));
            let error =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap_err();
            assert!(matches!(error, ExportError::EncoderWrite(_)), "实际：{error:?}");
            let log = log.lock().unwrap();
            assert_eq!(log.videos.len(), 30);
            assert_eq!(log.audios.len(), 0);
            assert_eq!(log.finish_calls, 0);
            assert!(!target.exists());
            drop(log);
            assert_no_temp_files(&folder);
        }

        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "finalize-fail.mp4");
            let log = Arc::new(Mutex::new(EncoderLog {
                fail_finish: true,
                ..EncoderLog::default()
            }));
            let error =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap_err();
            assert!(matches!(error, ExportError::EncoderFinalize(_)), "实际：{error:?}");
            let log = log.lock().unwrap();
            assert_eq!(log.finish_calls, 1);
            assert!(!target.exists());
            drop(log);
            assert_no_temp_files(&folder);
        }

        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (request, target) =
                one_second_request(&media, &mut table, &mut folder, "stage-missing.mp4");
            let log = Arc::new(Mutex::new(EncoderLog {
                omit_stage_on_finish: true,
                ..EncoderLog::default()
            }));
            let error =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap_err();
            assert!(matches!(error, ExportError::EncoderFinalize(_)), "实际：{error:?}");
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }
    }

    #[test]
    fn target_conflicts_and_publish_races_never_overwrite_existing_target() {
        let mut folder = TempFolder::new("target-conflict");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = register_source(&media, &mut table, r(1, 1), 8, "conflict.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let assets = Arc::new(table);
        let settings = ExportSettings {
            canvas: small_canvas(8, 8),
            ..ExportSettings::default()
        };

        // 请求创建时目标已存在。
        let existing = folder.write_file("existing.mp4", b"KEEP-ME");
        let error =
            ExportRequest::new(&timeline, Arc::clone(&assets), existing.clone(), settings)
                .unwrap_err();
        assert!(matches!(error, ExportError::TargetConflict { .. }));
        assert_eq!(fs::read(&existing).unwrap(), b"KEEP-ME");
        assert_no_temp_files(&folder);

        // 提交后发现目标被抢占：start 即拒绝且不覆盖。
        let race = folder.register("race-before-start.mp4");
        let request = make_request(&timeline, Arc::clone(&assets), race.clone(), settings);
        fs::write(&race, b"RACED-BEFORE-START").unwrap();
        let log = Arc::new(Mutex::new(EncoderLog::default()));
        let error = start_export_with(
            request,
            CancelToken::new(),
            {
                let opener = media.opener();
                move |table| AssetSession::with_opener(table, opener)
            },
            FakeBackend::new(Arc::clone(&log)),
            |_| {},
        )
        .err()
        .expect("抢占目标应在启动前被拒绝");
        assert!(matches!(error, ExportError::TargetConflict { .. }));
        assert_eq!(fs::read(&race).unwrap(), b"RACED-BEFORE-START");
        assert_eq!(log.lock().unwrap().open_calls, 0);
        assert_no_temp_files(&folder);

        // finalize 后、发布前目标被创建：无覆盖发布失败且保留原目标，清理所有临时文件。
        let late = folder.register("race-before-publish.mp4");
        let request = make_request(&timeline, Arc::clone(&assets), late.clone(), settings);
        let log = Arc::new(Mutex::new(EncoderLog {
            create_target_on_finish: Some((late.clone(), b"RACED-BEFORE-PUBLISH".to_vec())),
            ..EncoderLog::default()
        }));
        let error =
            run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                .unwrap_err();
        assert!(matches!(error, ExportError::TargetConflict { .. }), "实际：{error:?}");
        assert_eq!(fs::read(&late).unwrap(), b"RACED-BEFORE-PUBLISH");
        assert_eq!(log.lock().unwrap().finish_calls, 1);
        assert_no_temp_files(&folder);
    }

    #[test]
    fn temporary_paths_are_same_directory_unique_and_removed_after_success() {
        let mut folder = TempFolder::new("unique-temp");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = register_source(&media, &mut table, r(1, 1), 9, "unique.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let assets = Arc::new(table);
        let settings = ExportSettings {
            canvas: small_canvas(8, 8),
            ..ExportSettings::default()
        };
        let target_a = folder.register("a.mp4");
        let target_b = folder.register("b.mp4");
        let log = Arc::new(Mutex::new(EncoderLog::default()));
        let report_a = run_export_with_fakes(
            make_request(&timeline, Arc::clone(&assets), target_a.clone(), settings),
            CancelToken::new(),
            &media,
            Arc::clone(&log),
            |_| {},
        )
        .unwrap();
        let report_b = run_export_with_fakes(
            make_request(&timeline, Arc::clone(&assets), target_b.clone(), settings),
            CancelToken::new(),
            &media,
            Arc::clone(&log),
            |_| {},
        )
        .unwrap();
        assert_eq!(report_a.path, target_a);
        assert_eq!(report_b.path, target_b);
        let log = log.lock().unwrap();
        assert_eq!(log.specs.len(), 2);
        let spec_a = &log.specs[0];
        let spec_b = &log.specs[1];
        for spec in [spec_a, spec_b] {
            assert_eq!(spec.temp_path.parent().unwrap(), folder.path());
            assert_eq!(spec.stage_path.parent().unwrap(), folder.path());
            assert_ne!(spec.temp_path, spec.stage_path);
            assert_ne!(spec.temp_path, target_a);
            assert_ne!(spec.stage_path, target_a);
            assert_ne!(spec.temp_path, target_b);
            assert_ne!(spec.stage_path, target_b);
            assert!(spec
                .temp_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(TEMP_PREFIX));
            assert_eq!(
                spec.temp_path.extension().and_then(|ext| ext.to_str()),
                Some("mp4")
            );
            assert_eq!(
                spec.stage_path.extension().and_then(|ext| ext.to_str()),
                Some("mp4")
            );
        }
        assert_ne!(spec_a.temp_path, spec_b.temp_path);
        assert_ne!(spec_a.stage_path, spec_b.stage_path);
        drop(log);
        assert_eq!(temp_entries(&folder), vec!["a.mp4", "b.mp4"]);
    }

    // ── 最小受控 MP4 夹具（真实 mov::remux_with_options 输入） ──────────────

    const TEST_SPS: &[u8] = &[
        0x67, 0x4d, 0x40, 0x0a, 0xec, 0xa2, 0x3d, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00, 0x08,
        0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0x91, 0x2c, 0xb0,
    ];
    const TEST_PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x20];

    struct TestBoxWriter {
        data: Vec<u8>,
    }

    impl TestBoxWriter {
        fn new() -> Self {
            Self { data: Vec::new() }
        }

        fn into_vec(self) -> Vec<u8> {
            self.data
        }

        fn start_box(&mut self, typ: &[u8; 4]) -> usize {
            let start = self.data.len();
            self.data.extend_from_slice(&0u32.to_be_bytes());
            self.data.extend_from_slice(typ);
            start
        }

        fn end_box(&mut self, start: usize) {
            let size = (self.data.len() - start) as u32;
            self.data[start..start + 4].copy_from_slice(&size.to_be_bytes());
        }

        fn u8(&mut self, value: u8) {
            self.data.push(value);
        }

        fn u16(&mut self, value: u16) {
            self.data.extend_from_slice(&value.to_be_bytes());
        }

        fn u32(&mut self, value: u32) {
            self.data.extend_from_slice(&value.to_be_bytes());
        }

        fn i16(&mut self, value: i16) {
            self.data.extend_from_slice(&value.to_be_bytes());
        }

        fn i32(&mut self, value: i32) {
            self.data.extend_from_slice(&value.to_be_bytes());
        }

        fn bytes(&mut self, value: &[u8]) {
            self.data.extend_from_slice(value);
        }

        fn fullbox(&mut self, version: u8, flags: u32) {
            self.u8(version);
            self.bytes(&[
                (flags >> 16) as u8,
                (flags >> 8) as u8,
                flags as u8,
            ]);
        }

        fn boxed(&mut self, typ: &[u8; 4], body: impl FnOnce(&mut Self)) {
            let start = self.start_box(typ);
            body(self);
            self.end_box(start);
        }
    }

    fn write_identity_matrix(writer: &mut TestBoxWriter) {
        for value in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            writer.u32(value);
        }
    }

    fn test_descriptor(writer: &mut TestBoxWriter, tag: u8, body: &[u8]) {
        writer.u8(tag);
        writer.bytes(&[0x80, 0x80, 0x80, body.len() as u8]);
        writer.bytes(body);
    }

    fn write_test_esds(writer: &mut TestBoxWriter) {
        let asc = [0x11u8, 0x90u8]; // AAC-LC 48 kHz stereo
        let mut specific = TestBoxWriter::new();
        test_descriptor(&mut specific, 0x05, &asc);
        let specific = specific.into_vec();
        let mut decoder = TestBoxWriter::new();
        decoder.u8(0x40);
        decoder.u8(0x15);
        decoder.bytes(&[0, 0, 0]);
        decoder.u32(128_000);
        decoder.u32(120_000);
        decoder.bytes(&specific);
        let decoder = decoder.into_vec();
        let mut decoder_descriptor = TestBoxWriter::new();
        test_descriptor(&mut decoder_descriptor, 0x04, &decoder);
        let decoder_descriptor = decoder_descriptor.into_vec();
        let mut sl = TestBoxWriter::new();
        sl.u8(0x02);
        let sl = sl.into_vec();
        let mut sl_descriptor = TestBoxWriter::new();
        test_descriptor(&mut sl_descriptor, 0x06, &sl);
        let sl_descriptor = sl_descriptor.into_vec();
        let mut es = TestBoxWriter::new();
        es.u16(2);
        es.u8(0);
        es.bytes(&decoder_descriptor);
        es.bytes(&sl_descriptor);
        let es = es.into_vec();
        let start = writer.start_box(b"esds");
        writer.fullbox(0, 0);
        test_descriptor(writer, 0x03, &es);
        writer.end_box(start);
    }

    fn write_test_stsd(writer: &mut TestBoxWriter, video: bool) {
        let start = writer.start_box(b"stsd");
        writer.fullbox(0, 0);
        writer.u32(1);
        if video {
            writer.boxed(b"avc1", |w| {
                w.bytes(&[0; 6]);
                w.u16(1);
                w.bytes(&[0; 16]);
                w.u16(16);
                w.u16(16);
                w.u32(0x0048_0000);
                w.u32(0x0048_0000);
                w.u32(0);
                w.u16(1);
                w.bytes(&[0; 32]);
                w.u16(0x0018);
                w.i16(-1);
                w.boxed(b"avcC", |w| {
                    w.u8(1);
                    w.u8(0x4d);
                    w.u8(0x40);
                    w.u8(0x0a);
                    w.u8(0xff);
                    w.u8(0xe1);
                    w.u16(TEST_SPS.len() as u16);
                    w.bytes(TEST_SPS);
                    w.u8(1);
                    w.u16(TEST_PPS.len() as u16);
                    w.bytes(TEST_PPS);
                });
            });
        } else {
            writer.boxed(b"mp4a", |w| {
                w.bytes(&[0; 6]);
                w.u16(1);
                w.u16(0);
                w.u16(0);
                w.u32(0);
                w.u16(2);
                w.u16(16);
                w.u16(0);
                w.u16(0);
                w.u32(48_000 << 16);
                write_test_esds(w);
            });
        }
        writer.end_box(start);
    }

    fn write_test_trak(
        writer: &mut TestBoxWriter,
        track_id: u32,
        video: bool,
        media_timescale: u32,
        stts: &[(u32, u32)],
        sample_size: u32,
        movie_duration: u32,
        chunk_offset: u32,
        elst: Option<&[(u64, i64)]>,
    ) {
        let sample_count: u32 = stts.iter().map(|&(count, _)| count).sum();
        let media_duration: u64 = stts
            .iter()
            .map(|&(count, delta)| u64::from(count) * u64::from(delta))
            .sum();
        writer.boxed(b"trak", |w| {
            w.boxed(b"tkhd", |w| {
                w.fullbox(0, 3);
                w.u32(0);
                w.u32(0);
                w.u32(track_id);
                w.u32(0);
                w.u32(movie_duration);
                w.u32(0);
                w.u32(0);
                w.i16(0);
                w.i16(0);
                w.u16(if video { 0 } else { 0x0100 });
                w.u16(0);
                write_identity_matrix(w);
                if video {
                    w.u32(16 << 16);
                    w.u32(16 << 16);
                } else {
                    w.u32(0);
                    w.u32(0);
                }
            });
            if let Some(entries) = elst {
                w.boxed(b"edts", |w| {
                    w.boxed(b"elst", |w| {
                        w.fullbox(0, 0);
                        w.u32(entries.len() as u32);
                        for &(duration, media_time) in entries {
                            w.u32(duration as u32);
                            w.i32(media_time as i32);
                            w.u16(1);
                            w.u16(0);
                        }
                    });
                });
            }
            w.boxed(b"mdia", |w| {
                w.boxed(b"mdhd", |w| {
                    w.fullbox(0, 0);
                    w.u32(0);
                    w.u32(0);
                    w.u32(media_timescale);
                    w.u32(media_duration as u32);
                    w.u16(0x7fff);
                    w.u16(0);
                });
                w.boxed(b"hdlr", |w| {
                    w.fullbox(0, 0);
                    w.u32(0);
                    w.bytes(if video { b"vide" } else { b"soun" });
                    w.u32(0);
                    w.u32(0);
                    w.u32(0);
                    w.bytes(if video {
                        b"VideoHandler\0"
                    } else {
                        b"SoundHandler\0"
                    });
                });
                w.boxed(b"minf", |w| {
                    if video {
                        w.boxed(b"vmhd", |w| {
                            w.fullbox(0, 1);
                            for _ in 0..4 {
                                w.u16(0);
                            }
                        });
                    } else {
                        w.boxed(b"smhd", |w| {
                            w.fullbox(0, 0);
                            w.i16(0);
                            w.u16(0);
                        });
                    }
                    w.boxed(b"dinf", |w| {
                        w.boxed(b"dref", |w| {
                            w.fullbox(0, 0);
                            w.u32(1);
                            w.boxed(b"url ", |w| {
                                w.fullbox(0, 1);
                            });
                        });
                    });
                    w.boxed(b"stbl", |w| {
                        write_test_stsd(w, video);
                        w.boxed(b"stts", |w| {
                            w.fullbox(0, 0);
                            w.u32(stts.len() as u32);
                            for &(count, delta) in stts {
                                w.u32(count);
                                w.u32(delta);
                            }
                        });
                        w.boxed(b"stsc", |w| {
                            w.fullbox(0, 0);
                            w.u32(1);
                            w.u32(1);
                            w.u32(sample_count);
                            w.u32(1);
                        });
                        w.boxed(b"stsz", |w| {
                            w.fullbox(0, 0);
                            w.u32(sample_size);
                            w.u32(sample_count);
                        });
                        w.boxed(b"stco", |w| {
                            w.fullbox(0, 0);
                            w.u32(1);
                            w.u32(chunk_offset);
                        });
                    });
                });
            });
        });
    }

    fn build_test_mp4_tracks(
        video_stts: &[(u32, u32)],
        video_timescale: u32,
        video_sample_size: u32,
        audio_stts: &[(u32, u32)],
        audio_sample_size: u32,
        audio_elst: Option<&[(u64, i64)]>,
        movie_timescale: u32,
        movie_duration: u32,
    ) -> Vec<u8> {
        let video_bytes = video_stts
            .iter()
            .map(|&(count, _)| usize::try_from(count).unwrap() * video_sample_size as usize)
            .sum::<usize>();
        let audio_bytes = audio_stts
            .iter()
            .map(|&(count, _)| usize::try_from(count).unwrap() * audio_sample_size as usize)
            .sum::<usize>();
        let payload_len = video_bytes + audio_bytes;
        let mut ftyp = TestBoxWriter::new();
        ftyp.boxed(b"ftyp", |w| {
            w.bytes(b"isom");
            w.u32(0x0000_0200);
            w.bytes(b"isom");
        });
        let ftyp = ftyp.into_vec();
        let mdat_header = 8usize;
        let video_offset = (ftyp.len() + mdat_header) as u32;
        let audio_offset = video_offset + video_bytes as u32;
        let mut moov = TestBoxWriter::new();
        moov.boxed(b"moov", |w| {
            w.boxed(b"mvhd", |w| {
                w.fullbox(0, 0);
                w.u32(0);
                w.u32(0);
                w.u32(movie_timescale);
                w.u32(movie_duration);
                w.u32(0x0001_0000);
                w.u16(0x0100);
                w.u16(0);
                w.u32(0);
                w.u32(0);
                write_identity_matrix(w);
                for _ in 0..6 {
                    w.u32(0);
                }
                w.u32(3);
            });
            write_test_trak(
                w,
                1,
                true,
                video_timescale,
                video_stts,
                video_sample_size,
                movie_duration,
                video_offset,
                None,
            );
            if audio_stts.is_empty() { return; }
            write_test_trak(
                w,
                2,
                false,
                48_000,
                audio_stts,
                audio_sample_size,
                movie_duration,
                audio_offset,
                audio_elst,
            );
        });
        let moov = moov.into_vec();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ftyp);
        bytes.extend_from_slice(&((mdat_header + payload_len) as u32).to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        bytes.extend(std::iter::repeat(0x1a_u8).take(video_bytes));
        bytes.extend(std::iter::repeat(0x7c_u8).take(audio_bytes));
        bytes.extend_from_slice(&moov);
        bytes
    }

    /// 生成 0.2s 最小受控 MP4 夹具：video_samples 帧（30fps）与 audio_packets 个 AAC 包；
    /// 可选写入音频 `elst`（movie timescale 固定 48 kHz）。
    fn build_test_mp4(
        video_samples: u32,
        audio_packets: u32,
        audio_elst: Option<&[(u64, i64)]>,
    ) -> Vec<u8> {
        build_test_mp4_tracks(
            &[(video_samples, 3000)],
            90_000,
            4,
            &[(audio_packets, 1024)],
            2,
            audio_elst,
            48_000,
            9_600,
        )
    }

    /// 按本次实际编码写入的视频样本时长（100ns）与有效音频帧数生成真实 MP4 容器，
    /// 供模拟编码器 finalize 输出，使导出核验真正的 stts/stsz/stsc/stco/音轨样本表。
    fn build_test_mp4_from_writes(video_durations: &[i64], audio_valid_frames: u64) -> Vec<u8> {
        assert!(!video_durations.is_empty());
        let mut video_stts: Vec<(u32, u32)> = Vec::new();
        for &duration in video_durations {
            let delta = u32::try_from(duration).expect("测试视频样本时长需在 u32 范围");
            if let Some(last) = video_stts.last_mut() {
                if last.1 == delta {
                    last.0 += 1;
                    continue;
                }
            }
            video_stts.push((1, delta));
        }
        let total_video_ticks: u64 = video_durations
            .iter()
            .map(|&duration| u64::try_from(duration).unwrap())
            .sum();
        if audio_valid_frames == 0 {
            return build_test_mp4_tracks(
                &video_stts, 10_000_000, 4, &[], 0, None, 10_000_000,
                u32::try_from(total_video_ticks).unwrap(),
            );
        }
        let audio_packets = u32::try_from(((audio_valid_frames + 1023) / 1024).max(1)).unwrap();
        let audio_duration = u64::from(audio_packets) * 1024;
        let movie_duration = ((total_video_ticks as u128 * 48_000 + 5_000_000) / 10_000_000)
            .max(audio_duration as u128) as u32;
        build_test_mp4_tracks(
            &video_stts,
            10_000_000,
            4,
            &[(audio_packets, 1024)],
            2,
            Some(&[(audio_valid_frames, 0)]),
            48_000,
            movie_duration,
        )
    }

    fn mov_case(
        media: &FakeMedia,
        table: &mut AssetTable,
        folder: &mut TempFolder,
        name: &str,
        trusted_priming: Option<u64>,
        payload: Option<Vec<u8>>,
    ) -> (Result<ExportReport, ExportError>, PathBuf, Arc<Mutex<EncoderLog>>) {
        let source = register_source(media, table, r(1, 1), 10, "mov-source.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 5), r(1, 1))
            .unwrap();
        let target = folder.register(name);
        let mut request = make_request(
            &timeline,
            Arc::new(table.clone()),
            target.clone(),
            ExportSettings {
                format: ExportFormat::Mov,
                fps: FrameRate::Fps30,
                canvas: small_canvas(8, 8),
            },
        );
        if let Some(priming) = trusted_priming {
            request = request.with_trusted_audio_priming(priming);
        }
        let log = Arc::new(Mutex::new(EncoderLog {
            finish_payload: Some(
                payload.unwrap_or_else(|| build_test_mp4(6, 11, None)),
            ),
            ..EncoderLog::default()
        }));
        let result =
            run_export_with_fakes(request, CancelToken::new(), media, Arc::clone(&log), |_| {});
        (result, target, log)
    }

    #[test]
    fn mov_uses_trusted_priming_or_source_elst_and_independently_verifies_qt_elst() {
        let mut folder = TempFolder::new("mov");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();

        // 无 elst 且无可信延迟：明确失败，不猜测 1024/2112，不发布、不留临时文件。
        {
            let (result, target, log) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "no-elst-no-priming.mov",
                None,
                None,
            );
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::MissingTrustedAudioTiming(_)),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("拒绝猜测固定值"));
            assert!(!target.exists());
            assert_eq!(log.lock().unwrap().finish_calls, 1);
            assert_no_temp_files(&folder);
        }

        // 无 elst + 已实机验证 priming=1024：构造 AudioEditSpec 并生成真实 qt MOV。
        {
            let (result, target, _) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "trusted-priming.mov",
                Some(1024),
                None,
            );
            let report = result.unwrap();
            assert_eq!(report.format, ExportFormat::Mov);
            assert_eq!(report.video_frames, 6);
            assert_eq!(report.audio_valid_samples, 9_600);
            assert_eq!(report.audio_submitted_samples, 9_600);
            assert_eq!(report.video_duration_100ns, 2_000_000);
            assert_eq!(report.audio_duration_100ns, 2_000_000);
            let mov = report.mov.as_ref().unwrap();
            assert_eq!(mov.movie_timescale, 48_000);
            assert_eq!(mov.movie_duration, 9_600);
            let audio_track = mov
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Audio)
                .unwrap();
            assert_eq!(audio_track.media_duration, 11_264);
            assert_eq!(audio_track.presentation_duration_movie, 9_600);
            assert_eq!(audio_track.edit_start_media_ticks, Some(1024));
            assert_eq!(audio_track.audio_tail_padding_frames, Some(640));
            assert_eq!(audio_track.audio_submitted_pcm_frames, Some(9_600));
            let bytes = fs::read(&target).unwrap();
            assert_eq!(&bytes[4..8], b"ftyp");
            assert_eq!(&bytes[8..12], b"qt  ");
            assert_eq!(report.file_bytes as usize, bytes.len());
            assert_no_temp_files(&folder);
        }

        // 源 MP4 自带可信 elst：未传 priming 也可成功，并按有效帧数核对输出 elst。
        {
            let payload = build_test_mp4(6, 11, Some(&[(9_600, 1024)]));
            let (result, target, _) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "source-elst.mov",
                None,
                Some(payload),
            );
            let report = result.unwrap();
            let mov = report.mov.as_ref().unwrap();
            let audio_track = mov
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Audio)
                .unwrap();
            assert_eq!(audio_track.presentation_duration_movie, 9_600);
            assert_eq!(audio_track.edit_start_media_ticks, Some(1024));
            assert_eq!(audio_track.audio_submitted_pcm_frames, None);
            let bytes = fs::read(&target).unwrap();
            assert_eq!(&bytes[8..12], b"qt  ");
            assert_no_temp_files(&folder);
        }

        // 源 elst 时长与有效 PCM 帧数冲突（即使传了 priming 也由源 elst 优先）：必须失败。
        {
            let payload = build_test_mp4(6, 11, Some(&[(9_500, 1024)]));
            let (result, target, log) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "conflicting-elst.mov",
                Some(1024),
                Some(payload),
            );
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::AudioEditMismatch(_)),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("9500"));
            assert!(!target.exists());
            assert_eq!(log.lock().unwrap().finish_calls, 1);
            assert_no_temp_files(&folder);
        }

        // 带前导空编辑的两条 elst 也不符合“影片 0 起点有效帧段”口径。
        {
            let payload = build_test_mp4(6, 11, Some(&[(100, -1), (9_500, 1024)]));
            let (result, target, _) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "empty-edit-elst.mov",
                None,
                Some(payload),
            );
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::AudioEditMismatch(_)),
                "实际：{error:?}"
            );
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 损坏 MP4：重封装失败即中止，不发布、不留临时文件。
        {
            let (result, target, _) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "corrupt.mp4.mov",
                Some(1024),
                Some(b"not-an-mp4".to_vec()),
            );
            let error = result.unwrap_err();
            assert!(matches!(error, ExportError::Mp4Verification(_)), "实际：{error:?}");
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 独立校验器拒绝把非 qt 品牌文件当 MOV（防伪装格式）。
        {
            let mp4 = build_test_mp4(6, 11, None);
            let path = folder.write_file("not-mov.bin", &mp4);
            let message = inspect_container(&path, ContainerKind::Mov).unwrap_err();
            assert!(message.contains("不是真实 QuickTime MOV"));
        }
    }
    #[test]
    fn cancel_commit_gate_is_atomic_and_retry_is_cancellable() {
        // 取消先于提交：不会调用原子移动。
        let token = CancelToken::new();
        token.cancel();
        assert!(token.is_cancelled() && !token.is_committed());
        let mut called = false;
        let result = commit_move_with_retries(&token, &[5, 5], || {
            called = true;
            Ok(())
        });
        assert!(matches!(result, Err(PublishAttemptError::Cancelled)));
        assert!(!called);

        // 取消与提交并发：移动已进入提交闸门，取消请求被忽略，提交成功后不算取消。
        let token = CancelToken::new();
        let token_in_attempt = token.clone();
        let result = commit_move_with_retries(&token, &[5, 5], move || {
            token_in_attempt.cancel();
            Ok(())
        });
        assert!(result.is_ok());
        assert!(token.is_committed());
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(!token.is_cancelled(), "提交后的取消不得改写已成功结果");

        // 5/32 重试期间取消立即中止，不再进行下一次尝试。
        let token = CancelToken::new();
        let token_in_attempt = token.clone();
        let mut attempts = 0usize;
        let result = commit_move_with_retries(&token, &[5, 5, 5], || {
            attempts += 1;
            token_in_attempt.cancel();
            Err(io::Error::from_raw_os_error(5))
        });
        assert!(matches!(result, Err(PublishAttemptError::Cancelled)));
        assert_eq!(attempts, 1);
        assert!(!token.is_committed());

        // 退避期间（sleep_cancellable）取消也能及时唤醒结束重试。
        let token = CancelToken::new();
        let token_for_cancel = token.clone();
        let mut attempts = 0usize;
        let result = commit_move_with_retries(&token, &[80], || {
            attempts += 1;
            assert_eq!(attempts, 1);
            let canceller = token_for_cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(10));
                canceller.cancel();
            });
            Err(io::Error::from_raw_os_error(32))
        });
        assert!(matches!(result, Err(PublishAttemptError::Cancelled)));
        assert_eq!(attempts, 1);

        // 5/32 限时退避后仍有界失败：初始尝试 + 每段退避各一次。
        let token = CancelToken::new();
        let mut attempts = 0usize;
        let result = commit_move_with_retries(&token, &[1, 1, 1], || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(32))
        });
        assert!(matches!(result, Err(PublishAttemptError::Io(_))));
        assert_eq!(attempts, 4);
        assert!(RETRY_DELAYS_MS.iter().sum::<u64>() <= 500);
        assert!(!token.is_committed());

        // 目标冲突（AlreadyExists）不误入 5/32 重试。
        let token = CancelToken::new();
        let mut attempts = 0usize;
        let result = commit_move_with_retries(&token, &[1, 1], || {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        });
        assert!(matches!(result, Err(PublishAttemptError::Conflict)));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn publishing_stage_cancel_and_join_owns_success() {
        let mut folder = TempFolder::new("commit-lifecycle");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = register_source(&media, &mut table, r(1, 1), 23, "commit.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let assets = Arc::new(table);
        let settings = ExportSettings {
            canvas: small_canvas(8, 8),
            ..ExportSettings::default()
        };

        // 进度回调在 Publishing 阶段请求取消：最终提交被互斥拒绝，不发布目标。
        let cancelled_target = folder.register("publish-cancel.mp4");
        let request = make_request(
            &timeline,
            Arc::clone(&assets),
            cancelled_target.clone(),
            settings,
        );
        let cancel = CancelToken::new();
        let cancel_for_progress = cancel.clone();
        let log = Arc::new(Mutex::new(EncoderLog::default()));
        let error = run_export_with_fakes(
            request,
            cancel,
            &media,
            Arc::clone(&log),
            move |progress| {
                if progress.stage == ExportStage::Publishing {
                    cancel_for_progress.cancel();
                }
            },
        )
        .unwrap_err();
        assert!(matches!(error, ExportError::Cancelled), "实际：{error:?}");
        assert!(!cancelled_target.exists());
        assert_eq!(log.lock().unwrap().finish_calls, 1);
        assert_no_temp_files(&folder);

        // 即使 Done 通知中的代码会 panic，成功路径也不会调用它。
        let done_target = folder.register("done-panic.mp4");
        let request = make_request(
            &timeline,
            Arc::clone(&assets),
            done_target.clone(),
            settings,
        );
        let log = Arc::new(Mutex::new(EncoderLog::default()));
        let token = CancelToken::new();
        let report = run_export_with_fakes(
            request,
            token.clone(),
            &media,
            Arc::clone(&log),
            |progress| {
                if progress.stage == ExportStage::Done {
                    panic!("模拟 Done 进度通知异常");
                }
            },
        )
        .expect("Done 通知异常不得把已提交导出误报为失败");
        assert_eq!(report.path, done_target);
        assert!(done_target.exists());
        assert!(report.residual_paths.is_empty());
        let reused_target = folder.register("same-token.mp4");
        let request = make_request(&timeline, assets, reused_target.clone(), settings);
        let calls_before = log.lock().unwrap().open_calls;
        assert!(matches!(
            run_export_with_fakes(request, token, &media, Arc::clone(&log), |_| {}),
            Err(ExportError::CancelTokenUsed)
        ));
        assert_eq!(log.lock().unwrap().open_calls, calls_before);
        assert!(!reused_target.exists());
        assert_no_temp_files(&folder);
    }

    #[test]
    fn residual_temporary_paths_are_reported_on_failure_and_success() {
        let mut folder = TempFolder::new("residual-paths");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let source = register_source(&media, &mut table, r(1, 1), 24, "residual.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 1), r(1, 1))
            .unwrap();
        let assets = Arc::new(table);
        let settings = ExportSettings {
            canvas: small_canvas(8, 8),
            ..ExportSettings::default()
        };

        // 失败路径：暂存目录被非空目录占用，清理失败必须携带残留路径上报。
        let failed_target = folder.register("residual-fail.mp4");
        let request = make_request(
            &timeline,
            Arc::clone(&assets),
            failed_target.clone(),
            settings,
        );
        let log = Arc::new(Mutex::new(EncoderLog {
            fail_finish: true,
            residual_dir_at_stage_on_fail: true,
            ..EncoderLog::default()
        }));
        let error =
            run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                .unwrap_err();
        let (paths, cause) = match &error {
            ExportError::ResidualTempFiles { paths, cause } => (paths, cause),
            other => panic!("应上报残留临时路径，实际：{other:?}"),
        };
        assert!(matches!(**cause, ExportError::EncoderFinalize(_)));
        assert_eq!(paths.len(), 1);
        assert!(paths[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-stage.mp4"));
        assert!(error.to_string().contains(&paths[0].display().to_string()));
        assert!(!failed_target.exists());
        // 清理测试自己制造的不可删除残留目录，避免污染宿主临时目录。
        fs::remove_file(paths[0].join("残留")).unwrap();
        fs::remove_dir(&paths[0]).unwrap();
        assert_no_temp_files(&folder);

        // 成功路径：原始临时路径被目录占用导致清理失败，成功报告仍须列出残留路径。
        let ok_target = folder.register("residual-ok.mp4");
        let request = make_request(
            &timeline,
            Arc::clone(&assets),
            ok_target.clone(),
            settings,
        );
        let log = Arc::new(Mutex::new(EncoderLog {
            replace_raw_with_residual_dir_on_finish: true,
            ..EncoderLog::default()
        }));
        let report =
            run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                .unwrap();
        assert_eq!(report.path, ok_target);
        assert!(ok_target.exists());
        assert_eq!(report.residual_paths.len(), 1);
        assert!(report.residual_paths[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-raw.mp4"));
        fs::remove_file(report.residual_paths[0].join("残留")).unwrap();
        fs::remove_dir(&report.residual_paths[0]).unwrap();
        assert_no_temp_files(&folder);
    }
    fn mp4_payload_case(
        media: &FakeMedia,
        table: &mut AssetTable,
        folder: &mut TempFolder,
        name: &str,
        payload: Vec<u8>,
        trusted_priming: Option<u64>,
    ) -> (Result<ExportReport, ExportError>, PathBuf) {
        let source = register_source(media, table, r(1, 1), 32, "container-source.mp4");
        let mut timeline = Timeline::new();
        timeline
            .append(source, r(0, 1), r(1, 5), r(1, 1))
            .unwrap();
        let target = folder.register(name);
        let mut request = make_request(
            &timeline,
            Arc::new(table.clone()),
            target.clone(),
            ExportSettings {
                format: ExportFormat::Mp4,
                fps: FrameRate::Fps30,
                canvas: small_canvas(8, 8),
            },
        );
        if let Some(priming) = trusted_priming {
            request = request.with_trusted_audio_priming(priming);
        }
        let log = Arc::new(Mutex::new(EncoderLog {
            finish_payload: Some(payload),
            ..EncoderLog::default()
        }));
        let result =
            run_export_with_fakes(request, CancelToken::new(), media, log, |_| {});
        (result, target)
    }

    #[test]
    fn all_silent_and_mixed_audio_policy_is_explicit_and_verified_consistently() {
        let mut folder = TempFolder::new("audio-policy");

        // 全无声：整条时间轴仅一个静音片段，仍显式编码 48k 全零 PCM 并保留 mp4a 音轨。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let source = register_source(&media, &mut table, r(1, 1), 30, "all-silent.mp4");
            let mut timeline = Timeline::new();
            let id = timeline
                .append(source, r(0, 1), r(1, 1), r(1, 1))
                .unwrap();
            timeline.select(id).unwrap();
            assert!(timeline.toggle_mute().unwrap());
            let target = folder.register("all-silent.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(8, 8),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let report =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap();
            assert_eq!(report.audio_valid_samples, 48_000);
            assert_eq!(report.audio_submitted_samples, 48_000);
            assert!(report.residual_paths.is_empty());
            let log = log.lock().unwrap();
            assert!(log.specs[0].with_audio);
            let total_frames: usize = log
                .audios
                .iter()
                .map(|write| write.pcm16.len() / 2)
                .sum();
            assert_eq!(total_frames, 48_000);
            assert!(log
                .audios
                .iter()
                .all(|write| write.pcm16.iter().all(|sample| *sample == 0)));
            assert!(log.videos.len() == 30);
            drop(log);
            let inspection = inspect_container(&target, ContainerKind::Mp4).unwrap();
            let audio = inspection
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Audio)
                .unwrap();
            assert_eq!(audio.sample_entry, *b"mp4a");
            assert_eq!(audio.media_timescale, SAMPLE_RATE);
            assert!(audio.sample_count > 0);
            assert!(audio.media_duration >= 48_000);
            assert!(inspection
                .tracks
                .iter()
                .any(|track| track.kind == TrackKind::Video && track.sample_count == 30));
            assert_no_temp_files(&folder);
        }

        // 混剪：前半有声、后半静音片段；静音区间仍显式写零块，音轨验收与全无声一致。
        {
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let first = register_source(&media, &mut table, r(1, 1), 33, "mixed-audible.mp4");
            let second = register_source(&media, &mut table, r(1, 1), 34, "mixed-silent.mp4");
            let mut timeline = Timeline::new();
            timeline
                .append(first, r(0, 1), r(1, 2), r(1, 1))
                .unwrap();
            let id = timeline
                .append(second, r(0, 1), r(1, 2), r(1, 1))
                .unwrap();
            timeline.select(id).unwrap();
            assert!(timeline.toggle_mute().unwrap());
            let target = folder.register("mixed.mp4");
            let request = make_request(
                &timeline,
                Arc::new(table),
                target.clone(),
                ExportSettings {
                    canvas: small_canvas(8, 8),
                    ..ExportSettings::default()
                },
            );
            let log = Arc::new(Mutex::new(EncoderLog::default()));
            let report =
                run_export_with_fakes(request, CancelToken::new(), &media, Arc::clone(&log), |_| {})
                    .unwrap();
            assert_eq!(report.audio_valid_samples, 48_000);
            let log = log.lock().unwrap();
            assert!(log.specs[0].with_audio);
            let mut cursor = 0u64;
            let mut saw_tone = false;
            let mut saw_silence_block = false;
            for write in &log.audios {
                let frames = (write.pcm16.len() / 2) as u64;
                let next = cursor + frames;
                if write.pcm16.iter().any(|sample| *sample != 0) {
                    saw_tone = true;
                }
                if cursor >= 24_576 && next <= 48_000 {
                    assert!(write.pcm16.iter().all(|sample| *sample == 0));
                    saw_silence_block = true;
                }
                cursor = next;
            }
            assert_eq!(cursor, 48_000);
            assert!(saw_tone && saw_silence_block);
            drop(log);
            let inspection = inspect_container(&target, ContainerKind::Mp4).unwrap();
            let audio = inspection
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Audio)
                .unwrap();
            assert_eq!(audio.sample_entry, *b"mp4a");
            assert!(audio.sample_count > 0);
            assert!(audio.media_duration >= 48_000);
            assert_no_temp_files(&folder);
        }
    }

    #[test]
    fn actual_container_sample_tables_and_elst_are_verified_and_corruption_rejected() {
        let mut folder = TempFolder::new("container-checks");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();

        // 正确 elst（按有效帧数 9600）且无外参：实际 MP4 样本表与音轨核对通过。
        {
            let payload = build_test_mp4(6, 11, Some(&[(9_600, 1024)]));
            let (result, target) =
                mp4_payload_case(&media, &mut table, &mut folder, "elst-ok.mp4", payload, None);
            let report = result.expect("正确 elst 应通过实际容器核验");
            assert!(report.residual_paths.is_empty());
            let inspection = inspect_container(&target, ContainerKind::Mp4).unwrap();
            let audio = inspection
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Audio)
                .unwrap();
            assert_eq!(
                audio.edits,
                Some(vec![MovEditEntry {
                    segment_duration: 9_600,
                    media_time: 1024
                }])
            );
            assert_eq!(
                inspection
                    .tracks
                    .iter()
                    .find(|track| track.kind == TrackKind::Video)
                    .unwrap()
                    .sample_count,
                6
            );
            assert_no_temp_files(&folder);
        }

        // 已有 elst 段时长与有效 PCM 帧数矛盾：显式失败且清理临时文件。
        {
            let payload = build_test_mp4(6, 11, Some(&[(9_500, 1024)]));
            let (result, target) =
                mp4_payload_case(&media, &mut table, &mut folder, "elst-duration.mp4", payload, None);
            let error = result.unwrap_err();
            assert!(matches!(error, ExportError::AudioEditMismatch(_)), "实际：{error:?}");
            assert!(error.to_string().contains("9500"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 已有 elst 起点与可信 priming 矛盾：显式失败。
        {
            let payload = build_test_mp4(6, 11, Some(&[(9_600, 1024)]));
            let (result, target) = mp4_payload_case(
                &media,
                &mut table,
                &mut folder,
                "elst-priming-conflict.mp4",
                payload,
                Some(2112),
            );
            let error = result.unwrap_err();
            assert!(matches!(error, ExportError::AudioEditMismatch(_)), "实际：{error:?}");
            assert!(error.to_string().contains("矛盾"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // elst 有效区间超出实际媒体时长：显式失败。
        {
            let payload = build_test_mp4(6, 11, Some(&[(9_600, 2000)]));
            let (result, target) =
                mp4_payload_case(&media, &mut table, &mut folder, "elst-range.mp4", payload, None);
            let error = result.unwrap_err();
            assert!(matches!(error, ExportError::AudioEditMismatch(_)), "实际：{error:?}");
            assert!(error.to_string().contains("超出"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 音轨实际媒体时长不足有效 PCM 帧数：不能仅凭文件非空/写入计数通过。
        {
            let payload = build_test_mp4(6, 9, None);
            let (result, target) =
                mp4_payload_case(&media, &mut table, &mut folder, "audio-short.mp4", payload, None);
            let error = result.unwrap_err();
            assert!(matches!(error, ExportError::AudioEditMismatch(_)), "实际：{error:?}");
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 视频 stsz 样本数与计划帧数不符：实际样本表核验失败。
        {
            let payload = build_test_mp4(5, 11, None);
            let (result, target) =
                mp4_payload_case(&media, &mut table, &mut folder, "video-samples.mp4", payload, None);
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::Mp4Verification(_)),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("stsz"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 视频 stts 样本表时长与绝对帧端点不一致：核验失败。
        {
            let payload = build_test_mp4_tracks(
                &[(6, 2999)],
                90_000,
                4,
                &[(11, 1024)],
                2,
                None,
                48_000,
                9_600,
            );
            let (result, target) =
                mp4_payload_case(&media, &mut table, &mut folder, "video-duration.mp4", payload, None);
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::Mp4Verification(_)),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("视频样本表时长"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 破坏 stsz 样本计数：mdhd/stts/stsz 交叉不一致必须拒绝。
        {
            let mut payload = build_test_mp4(6, 11, None);
            let stsz = payload
                .windows(4)
                .position(|window| window == b"stsz")
                .unwrap();
            let sample_count_at = stsz + 4 + 8;
            payload[sample_count_at..sample_count_at + 4]
                .copy_from_slice(&99u32.to_be_bytes());
            let (result, target) = mp4_payload_case(
                &media,
                &mut table,
                &mut folder,
                "corrupt-stsz.mp4",
                payload,
                None,
            );
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::Mp4Verification(_)),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("stsz"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }

        // 截断 moov / 非受控品牌：拒绝并清理。
        {
            let payload = build_test_mp4(6, 11, None);
            let (result, target) = mp4_payload_case(
                &media,
                &mut table,
                &mut folder,
                "truncated.mp4",
                payload[..payload.len() / 2].to_vec(),
                None,
            );
            assert!(matches!(
                result.unwrap_err(),
                ExportError::Mp4Verification(_)
            ));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }
        {
            let mut payload = build_test_mp4(6, 11, None);
            payload[8..12].copy_from_slice(b"qt  ");
            let (result, target) = mp4_payload_case(
                &media,
                &mut table,
                &mut folder,
                "fake-brand.mp4",
                payload,
                None,
            );
            let error = result.unwrap_err();
            assert!(
                matches!(error, ExportError::Mp4Verification(_)),
                "实际：{error:?}"
            );
            assert!(error.to_string().contains("不是受控 MP4"));
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }
    }

    #[test]
    fn mp4_missing_edit_requires_calibration_and_publishes_trimmed_audio() {
        let mut folder = TempFolder::new("mp4-audio-edit");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let payload = build_test_mp4(6, 11, None);
        let (result, target) =
            mp4_payload_case(&media, &mut table, &mut folder, "uncalibrated.mp4", payload.clone(), None);
        assert!(matches!(result, Err(ExportError::MissingTrustedAudioTiming(_))));
        assert!(!target.exists());

        let (result, target) =
            mp4_payload_case(&media, &mut table, &mut folder, "calibrated.mp4", payload, Some(1024));
        let report = result.unwrap();
        assert!(report.mov.is_none());
        let inspection = inspect_container(&target, ContainerKind::Mp4).unwrap();
        let audio = inspection.tracks.iter().find(|track| track.kind == TrackKind::Audio).unwrap();
        let edits = audio.edits.as_deref().unwrap();
        assert_eq!(edits, &[MovEditEntry { segment_duration: 9600, media_time: 1024 }]);
        assert_eq!(audio.media_duration, 11264);
        assert_no_temp_files(&folder);
    }

    #[test]
    fn cfr_rejects_uneven_samples_with_the_same_total_duration() {
        let mut folder = TempFolder::new("irregular-cfr");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let payload = build_test_mp4_tracks(
            &[(1, 1500), (1, 4500), (4, 3000)], 90_000, 4,
            &[(11, 1024)], 2, Some(&[(9600, 0)]), 48_000, 9600,
        );
        let (result, target) =
            mp4_payload_case(&media, &mut table, &mut folder, "irregular.mp4", payload, None);
        assert!(matches!(result, Err(ExportError::Mp4Verification(message)) if message.contains("CFR")));
        assert!(!target.exists());
        assert_no_temp_files(&folder);
    }

    #[test]
    fn mov_elst_conflicting_with_trusted_priming_fails_explicitly() {
        let mut folder = TempFolder::new("mov-elst-conflict");
        let media = FakeMedia::new();
        let mut table = AssetTable::new();
        let payload = build_test_mp4(6, 11, Some(&[(9_600, 1024)]));
        let (result, target, log) = mov_case(
            &media,
            &mut table,
            &mut folder,
            "mov-conflict.mov",
            Some(2112),
            Some(payload),
        );
        let error = result.unwrap_err();
        assert!(
            matches!(error, ExportError::AudioEditMismatch(_)),
            "实际：{error:?}"
        );
        assert!(error.to_string().contains("矛盾"));
        assert!(!target.exists());
        assert_eq!(log.lock().unwrap().finish_calls, 1);
        assert_no_temp_files(&folder);
    }

    fn append_uuid_box(bytes: &mut Vec<u8>, large: bool, usertype_len: usize, extra_len: usize) {
        let header_len = if large { 16 } else { 8 };
        let total = header_len + usertype_len + extra_len;
        if large {
            bytes.extend_from_slice(&1u32.to_be_bytes());
            bytes.extend_from_slice(b"uuid");
            bytes.extend_from_slice(&(total as u64).to_be_bytes());
        } else {
            bytes.extend_from_slice(&(total as u32).to_be_bytes());
            bytes.extend_from_slice(b"uuid");
        }
        bytes.resize(bytes.len() + usertype_len + extra_len, 0x5a);
    }

    #[test]
    fn quick_clip_exports_one_video_track_without_pcm_or_aac() {
        for (format, ext, kind) in [
            (ExportFormat::Mp4, "mp4", ContainerKind::Mp4),
            (ExportFormat::Mov, "mov", ContainerKind::Mov),
        ] {
            for fps in [FrameRate::Fps30, FrameRate::Fps60] {
                let mut folder = TempFolder::new("video-only");
                let media = FakeMedia::new();
                let mut table = AssetTable::new();
                let source = register_source(&media, &mut table, r(1, 1), 10, "video.mp4");
                let mut timeline = Timeline::new();
                timeline.append(source, r(0, 1), r(1, 5), r(1, 1)).unwrap();
                let target = folder.register(&format!("out-{}.{ext}", fps.fps()));
                let request = ExportRequest::new(
                    &timeline, Arc::new(table), target.clone(),
                    ExportSettings { format, fps, canvas: small_canvas(8, 8) },
                ).unwrap();
                let log = Arc::new(Mutex::new(EncoderLog::default()));
                let report = run_export_with_fakes(
                    request, CancelToken::new(), &media, Arc::clone(&log),
                    |p| assert_ne!(p.stage, ExportStage::EncodingAudio),
                ).unwrap();
                let log = log.lock().unwrap();
                assert!(!log.specs[0].with_audio);
                assert_eq!(log.audio_attempts, 0);
                assert_eq!(report.audio_submitted_samples, 0);
                let output = inspect_container(&target, kind).unwrap();
                assert_eq!(output.tracks.len(), 1);
                assert_eq!(output.tracks[0].kind, TrackKind::Video);
                assert_eq!(output.tracks[0].sample_count, fps.fps() / 5);
                assert_no_temp_files(&folder);
            }
        }
    }

    #[test]
    fn mf_top_level_uuid_box_allows_mp4_and_mov_30_60_and_rejects_bad_uuid() {
        // 合法 32/64 位 uuid 在 MP4 与 MOV 30/60 均可通过且输出真实容器品牌；损坏目标与原件不被破坏。
        for (format, ext, expected_brand) in [
            (ExportFormat::Mp4, "mp4", b"isom"),
            (ExportFormat::Mov, "mov", b"qt  "),
        ] {
            for fps in [FrameRate::Fps30, FrameRate::Fps60] {
                let video_frames = if fps == FrameRate::Fps30 { 6 } else { 12 };
                let video_durations: Vec<i64> = (0..video_frames)
                    .map(|i| ((i + 1) * 10_000_000 / u64::from(fps.fps()) - i * 10_000_000 / u64::from(fps.fps())) as i64)
                    .collect();
                let mut payload = build_test_mp4_from_writes(&video_durations, 9_600);
                append_uuid_box(&mut payload, false, 16, 4);
                append_uuid_box(&mut payload, true, 16, 0);

                let mut folder = TempFolder::new("uuid-export");
                let media = FakeMedia::new();
                let mut table = AssetTable::new();
                let source = register_source(&media, &mut table, r(1, 1), 10, "uuid-src.mp4");
                let mut timeline = Timeline::new();
                timeline
                    .append(source, r(0, 1), r(1, 5), r(1, 1))
                    .unwrap();
                let target = folder.register(&format!("out-{}.{ext}", fps.fps()));
                let request = make_request(
                    &timeline,
                    Arc::new(table),
                    target.clone(),
                    ExportSettings {
                        format,
                        fps,
                        canvas: small_canvas(8, 8),
                    },
                );
                let log = Arc::new(Mutex::new(EncoderLog {
                    finish_payload: Some(payload),
                    ..EncoderLog::default()
                }));
                let report = run_export_with_fakes(
                    request,
                    CancelToken::new(),
                    &media,
                    Arc::clone(&log),
                    |_| {},
                )
                .expect("合法顶层 uuid 应导出成功");
                assert_eq!(report.format, format);
                let bytes = fs::read(&target).unwrap();
                assert_eq!(&bytes[4..8], b"ftyp");
                assert_eq!(&bytes[8..12], expected_brand);
                assert_no_temp_files(&folder);
            }
        }

        // 截断或缺少 16 字节 usertype 的顶层 uuid 在 MOV 目标下必须明确标注“目标 MOV（中间 MP4 校验阶段）”且不产生目标文件。
        for (bad_size, written_tail) in [(16u32, 8usize), (48u32, 16usize)] {
            let mut bad_payload = build_test_mp4(6, 11, Some(&[(9_600, 1024)]));
            bad_payload.extend_from_slice(&bad_size.to_be_bytes());
            bad_payload.extend_from_slice(b"uuid");
            bad_payload.resize(bad_payload.len() + written_tail, 0x33);

            let mut folder = TempFolder::new("uuid-bad-mov");
            let media = FakeMedia::new();
            let mut table = AssetTable::new();
            let (result, target, _) = mov_case(
                &media,
                &mut table,
                &mut folder,
                "bad-uuid.mov",
                None,
                Some(bad_payload),
            );
            let err = result.unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("目标 MOV（中间 MP4 校验阶段）"),
                "MOV 中间阶段错误应明确目标与阶段，实际：{msg}"
            );
            assert!(!target.exists());
            assert_no_temp_files(&folder);
        }
    }

    fn patch_video_mdhd_duration(bytes: &mut [u8], expected_old: u32, new_val: u32) -> usize {
        let mut patched = 0;
        let mut i = 0;
        while i + 24 <= bytes.len() {
            if &bytes[i..i + 4] == b"mdhd" && bytes[i + 4] == 0 {
                let dur = u32::from_be_bytes([
                    bytes[i + 20],
                    bytes[i + 21],
                    bytes[i + 22],
                    bytes[i + 23],
                ]);
                if dur == expected_old {
                    bytes[i + 20..i + 24].copy_from_slice(&new_val.to_be_bytes());
                    patched += 1;
                }
            }
            i += 1;
        }
        patched
    }

    #[test]
    fn mdhd_one_tick_rounding_91999_vs_92000_passes_mp4_and_mov_with_uuid_and_rejects_truncation() {
        // 复现 Windows MF 91999 vs 92000 单 tick 差：MP4/MOV 30/60 均含 uuid 顶层盒，
        // 单 tick 舍入差允许并按 stts 实际时长通过后续校验；>=2 tick 与 0 仍严格拒绝。
        for (format, ext, expected_brand) in [
            (ExportFormat::Mp4, "mp4", b"isom"),
            (ExportFormat::Mov, "mov", b"qt  "),
        ] {
            for fps in [FrameRate::Fps30, FrameRate::Fps60] {
                let video_frames = if fps == FrameRate::Fps30 { 6 } else { 12 };
                let video_durations: Vec<i64> = (0..video_frames)
                    .map(|i| {
                        ((i + 1) * 10_000_000 / u64::from(fps.fps())
                            - i * 10_000_000 / u64::from(fps.fps())) as i64
                    })
                    .collect();
                let stts_total: u32 = video_durations.iter().map(|&d| d as u32).sum();
                let mut payload = build_test_mp4_from_writes(&video_durations, 9_600);
                assert_eq!(patch_video_mdhd_duration(&mut payload, stts_total, stts_total - 1), 1);
                append_uuid_box(&mut payload, false, 16, 4);

                let mut folder = TempFolder::new("mdhd-1tick");
                let media = FakeMedia::new();
                let mut table = AssetTable::new();
                let source = register_source(&media, &mut table, r(1, 1), 10, "tick-src.mp4");
                let mut timeline = Timeline::new();
                timeline.append(source, r(0, 1), r(1, 5), r(1, 1)).unwrap();
                let target = folder.register(&format!("ok-1tick-{}.{ext}", fps.fps()));
                let request = make_request(
                    &timeline,
                    Arc::new(table),
                    target.clone(),
                    ExportSettings {
                        format,
                        fps,
                        canvas: small_canvas(8, 8),
                    },
                );
                let log = Arc::new(Mutex::new(EncoderLog {
                    finish_payload: Some(payload),
                    ..EncoderLog::default()
                }));
                let report = run_export_with_fakes(
                    request,
                    CancelToken::new(),
                    &media,
                    Arc::clone(&log),
                    |_| {},
                )
                .expect("单 tick 舍入差应完整通过 MP4/MOV 全部校验阶段");
                assert_eq!(report.format, format);
                let bytes = fs::read(&target).unwrap();
                assert_eq!(&bytes[8..12], expected_brand);
                assert_no_temp_files(&folder);
            }
        }

        // 显式用 91999 vs 92000 数值验证 inspect_container（含 audio 轨 92000 ticks）与 91998/0 反例。
        let mut exact_92000 = build_test_mp4_tracks(
            &[(1, 92_000)],
            48_000,
            4,
            &[(90, 1024)],
            2,
            Some(&[(92_000, 0)]),
            48_000,
            92_000,
        );
        let folder = TempFolder::new("mdhd-92000-check");
        let path_ok = folder.path().join("ok_91999.mp4");
        assert_eq!(patch_video_mdhd_duration(&mut exact_92000, 92_000, 91_999), 1);
        fs::write(&path_ok, &exact_92000).unwrap();
        let inspected = inspect_container(&path_ok, ContainerKind::Mp4)
            .expect("mdhd=91999 vs stts=92000 应通过");
        let vtrack = inspected.tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap();
        assert_eq!(vtrack.media_duration, 92_000);
        assert_eq!(vtrack.presentation_end_media, 92_000);

        let mut bad_2tick = exact_92000.clone();
        assert_eq!(patch_video_mdhd_duration(&mut bad_2tick, 91_999, 91_998), 1);
        let path_bad = folder.path().join("bad_91998.mp4");
        fs::write(&path_bad, &bad_2tick).unwrap();
        let err = inspect_container(&path_bad, ContainerKind::Mp4).unwrap_err();
        assert!(err.contains("91998") && err.contains("92000"), "实际：{err}");

        let mut bad_zero = exact_92000;
        assert_eq!(patch_video_mdhd_duration(&mut bad_zero, 91_999, 0), 1);
        let path_zero = folder.path().join("bad_0.mp4");
        fs::write(&path_zero, &bad_zero).unwrap();
        assert!(inspect_container(&path_zero, ContainerKind::Mp4).is_err());
    }
}
