//! 灵键快速剪辑 P9：预览播放的事件驱动 WASAPI 音频输出与有界预解码队列。
//! 作者：yangyang
//!
//! 口径：
//! - 播放输出统一按全片绝对 48 kHz 立体声样本编号；每个 `AudioBlock` 携带逻辑代次
//!   `generation`、播放令牌 `token` 与绝对起始样本 `start_sample`，设备线程只按当前
//!   代次/令牌与期望样本消费，旧回调、旧队列块与迟到样本一律丢弃，绝不倒回或混播。
//! - 预解码队列块数固定上限（每块最多 1024 帧），解码线程在队满时阻塞等待；设备线程
//!   只做事件驱动搬运与写入，绝不在设备回调里读取媒体源，停止时唤醒队列并释放线程。
//! - 设备线程使用共享模式 `AUDCLNT_STREAMFLAGS_EVENTCALLBACK` 与
//!   `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` 输出 48 kHz 立体声 f32：事件到达才填充缓冲区，
//!   不靠定时器伪造播放；实际播放进度由 `IAudioClock::GetPosition` 提供的设备时钟换算为
//!   绝对 48 kHz 样本，供预览视频按设备真实进度同步。
//! - 暂停/继续/定位都通过递增控制 epoch 让设备线程 `Stop` + `Reset` 后从新的绝对样本重启；
//!   队列按令牌/代次过滤，重复块与已播过的块不会破坏绝对样本对齐；无音频设备时由上层
//!   回退单调时钟，本模块不生成假时钟。
//! - 宿主测试不触碰真实 WASAPI：验证有界队列、旧令牌/代次丢弃、绝对样本对齐与关闭唤醒；
//!   真实 Windows 设备事件、设备时钟与自动格式转换需在 Win10 1809/22H2 实机核验。

use std::fmt;

use super::audio::STREAM_BLOCK_FRAMES;

/// 播放输出固定 48 kHz 立体声 f32，与 `AudioRenderer` 的绝对样本时钟一致。
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const MAX_BLOCK_FRAMES: usize = STREAM_BLOCK_FRAMES;
/// 默认预解码队列块数（8 × 1024 帧 ≈ 171 ms @ 48 kHz）。
pub const DEFAULT_QUEUE_BLOCKS: usize = 8;
/// 队列块数上限，防止配置放大占用。
pub const MAX_QUEUE_BLOCKS: usize = 32;

// ── 错误与数据类型 ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlaybackAudioError {
    /// 系统没有可用的默认渲染端点，上层可回退单调时钟。
    DeviceUnavailable(String),
    /// 音频设备初始化、启动或运行失败；真实错误必须上报并停止。
    Device(String),
    /// 设备流格式或初始化参数不受支持。
    Format(String),
    /// 队列容量等调用参数非法。
    InvalidArgument(String),
    /// 音频输出已停止或关闭。
    Closed(String),
}

impl fmt::Display for PlaybackAudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceUnavailable(message) => write!(f, "无可用音频播放设备：{message}"),
            Self::Device(message) => write!(f, "音频设备失败：{message}"),
            Self::Format(message) => write!(f, "音频流格式不受支持：{message}"),
            Self::InvalidArgument(message) => write!(f, "音频播放参数非法：{message}"),
            Self::Closed(message) => write!(f, "音频输出已关闭：{message}"),
        }
    }
}

impl std::error::Error for PlaybackAudioError {}

/// 绝对 48 kHz 设备播放位置；代次/令牌不匹配的位置视为过期回调，上层必须忽略。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioClockPosition {
    pub generation: u64,
    pub token: u64,
    pub sample: u64,
}

/// 预解码音频块：48 kHz 交错立体声 f32，长度必须为偶数且不超过 `MAX_BLOCK_FRAMES` 帧。
#[derive(Clone, Debug, PartialEq)]
pub struct AudioBlock {
    pub generation: u64,
    pub token: u64,
    pub start_sample: u64,
    pub pcm: Vec<f32>,
}

impl AudioBlock {
    pub fn frames(&self) -> usize {
        self.pcm.len() / CHANNELS
    }

    fn validate(&self) -> bool {
        !self.pcm.is_empty() && self.pcm.len() % CHANNELS == 0 && self.frames() <= MAX_BLOCK_FRAMES
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioEnqueue {
    Queued,
    /// 代次/令牌已过期或当前不在播放，块被丢弃，不阻塞。
    DroppedStale,
    /// 音频输出已关闭或设备已失败。
    Closed,
    /// 块长度非法（空、奇数长度或超过单块上限）。
    Invalid,
}

/// 预览音频输出抽象：生产由事件驱动 WASAPI 实现，宿主测试注入模拟设备时钟与回调。
pub trait PlaybackAudio: Send + Sync {
    /// 从绝对 48 kHz 样本 `start_sample` 开始播放；`generation`/`token` 标识本次播放。
    fn start(
        &self,
        generation: u64,
        token: u64,
        start_sample: u64,
    ) -> Result<(), PlaybackAudioError>;
    /// 暂停并保留当前位置；下一次 `start` 从新锚点重启设备流。
    fn pause(&self) -> Result<(), PlaybackAudioError>;
    /// 非阻塞请求停止并唤醒所有阻塞方。
    fn stop(&self);
    /// 当前设备实际播放位置；过期或尚未开始时返回 `None`/旧位置，由上层按代次令牌过滤。
    fn position(&self) -> Result<Option<AudioClockPosition>, PlaybackAudioError>;
    /// 设备线程记录的粘性错误，供预览轮询后清画面停止上报。
    fn poll_error(&self) -> Option<PlaybackAudioError>;
    /// 解码线程入队；队列有界且可能阻塞等待空位，绝不会在设备回调中读源。
    fn enqueue(&self, block: AudioBlock) -> AudioEnqueue;
    /// 通知当前播放代次/令牌的生产端已到达 EOF；用于不足设备缓冲阈值的短片尾解除首播等待。
    fn finish_stream(&self, _generation: u64, _token: u64) {}
    /// 停止并等待设备线程退出、释放线程句柄；只在关闭预览时调用。
    fn close(&self);
}

// ── 有界队列与绝对样本消费器（宿主可测，不依赖 WASAPI） ────────────────────

#[cfg(any(windows, test))]
mod queue {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    /// 有界音频块队列：生产者仅在队列满时阻塞，停止/关闭会立即唤醒。
    pub(crate) struct AudioQueue {
        inner: Mutex<QueueInner>,
        space: Condvar,
    }

    struct QueueInner {
        blocks: VecDeque<AudioBlock>,
        capacity: usize,
        closed: bool,
        /// 当前生产令牌围栏：start 切换时与清队列在同一队列锁内原子更新，拒绝旧提交混入。
        fence: Option<(u64, u64)>,
    }

    impl AudioQueue {
        pub(crate) fn new(capacity: usize) -> Result<Self, PlaybackAudioError> {
            if capacity == 0 || capacity > MAX_QUEUE_BLOCKS {
                return Err(PlaybackAudioError::InvalidArgument(format!(
                    "预解码队列块数 {capacity} 必须在 1..={MAX_QUEUE_BLOCKS} 之间"
                )));
            }
            Ok(Self {
                inner: Mutex::new(QueueInner {
                    blocks: VecDeque::with_capacity(capacity),
                    capacity,
                    closed: false,
                    fence: None,
                }),
                space: Condvar::new(),
            })
        }

        pub(crate) fn capacity(&self) -> usize {
            self.inner.lock().unwrap().capacity
        }

        pub(crate) fn len(&self) -> usize {
            self.inner.lock().unwrap().blocks.len()
        }

        #[cfg(test)]
        pub(crate) fn clear(&self) {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.blocks.clear();
            }
            self.space.notify_all();
        }

        /// 切换生产围栏并清空旧队列块；返回是否清理了旧块（空间通知由调用方在锁外发出）。
        pub(crate) fn reset_for(&self, generation: u64, token: u64) -> bool {
            let mut inner = self.inner.lock().unwrap();
            let had_blocks = !inner.blocks.is_empty();
            inner.blocks.clear();
            inner.fence = Some((generation, token));
            had_blocks
        }

        pub(crate) fn notify_space(&self) {
            self.space.notify_all();
        }

        pub(crate) fn close(&self) {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.closed = true;
            }
            self.space.notify_all();
        }

        /// 入队；`valid` 在不持有队列锁时检查代次/令牌/停止状态，队满时每 5 ms 复查。
        pub(crate) fn push(
            &self,
            block: AudioBlock,
            mut valid: impl FnMut() -> bool,
        ) -> AudioEnqueue {
            if !block.validate() {
                return AudioEnqueue::Invalid;
            }
            loop {
                if !valid() {
                    return AudioEnqueue::DroppedStale;
                }
                let mut inner = self.inner.lock().unwrap();
                if inner.closed {
                    return AudioEnqueue::Closed;
                }
                if let Some((fence_generation, fence_token)) = inner.fence {
                    if block.generation != fence_generation || block.token != fence_token {
                        return AudioEnqueue::DroppedStale;
                    }
                }
                if inner.blocks.len() < inner.capacity {
                    inner.blocks.push_back(block);
                    return AudioEnqueue::Queued;
                }
                let (_guard, _) = self
                    .space
                    .wait_timeout(inner, Duration::from_millis(5))
                    .unwrap();
            }
        }

        pub(crate) fn pop(&self) -> Option<AudioBlock> {
            // 不在此处发通知：设备消费路径持有控制锁，生产方使用 5 ms 有界等待复查。
            self.inner.lock().unwrap().blocks.pop_front()
        }
    }

    /// 设备侧按绝对样本消费：过滤旧代次/令牌、跳过已迟到帧、空档补静音，不阻塞读源。
    pub(crate) struct AudioQueueReader {
        generation: u64,
        token: u64,
        expected_sample: u64,
        pending: Option<PendingBlock>,
    }

    struct PendingBlock {
        block: AudioBlock,
        offset: usize,
    }

    impl AudioQueueReader {
        pub(crate) fn new(generation: u64, token: u64, start_sample: u64) -> Self {
            Self {
                generation,
                token,
                expected_sample: start_sample,
                pending: None,
            }
        }

        pub(crate) fn reset(&mut self, generation: u64, token: u64, start_sample: u64) {
            self.generation = generation;
            self.token = token;
            self.expected_sample = start_sample;
            self.pending = None;
        }

        #[cfg(test)]
        pub(crate) fn expected_sample(&self) -> u64 {
            self.expected_sample
        }

        /// 填满 `out`（交错立体声 f32，帧数 = `out.len() / 2`），返回填充帧数。
        pub(crate) fn fill(&mut self, queue: &AudioQueue, out: &mut [f32]) -> usize {
            assert!(
                out.len() % CHANNELS == 0,
                "音频输出缓冲长度必须为帧对齐的偶数"
            );
            let frames = out.len() / CHANNELS;
            out.fill(0.0);
            let mut written = 0usize;
            while written < frames {
                if self.pending.is_none() {
                    self.pending = self.pop_matching(queue);
                }
                let Some(pending) = self.pending.as_mut() else {
                    // 队列暂时为空：按绝对样本推进静音，迟到块到达后按期望样本裁掉前缀。
                    self.expected_sample += (frames - written) as u64;
                    return frames;
                };
                let block = &pending.block;
                let total = block.frames();
                if pending.offset >= total {
                    self.pending = None;
                    continue;
                }
                let block_pos = block.start_sample + pending.offset as u64;
                if block_pos > self.expected_sample {
                    let gap = block_pos - self.expected_sample;
                    let take = gap.min((frames - written) as u64) as usize;
                    written += take;
                    self.expected_sample += take as u64;
                    continue;
                }
                if block_pos < self.expected_sample {
                    let skip = (self.expected_sample - block_pos) as usize;
                    pending.offset = (pending.offset + skip).min(total);
                    if pending.offset >= total {
                        self.pending = None;
                    }
                    continue;
                }
                let take = (total - pending.offset).min(frames - written);
                let src_start = pending.offset * CHANNELS;
                let dst_start = written * CHANNELS;
                out[dst_start..dst_start + take * CHANNELS]
                    .copy_from_slice(&pending.block.pcm[src_start..src_start + take * CHANNELS]);
                pending.offset += take;
                written += take;
                self.expected_sample += take as u64;
                if pending.offset >= total {
                    self.pending = None;
                }
            }
            frames
        }

        fn pop_matching(&self, queue: &AudioQueue) -> Option<PendingBlock> {
            while let Some(block) = queue.pop() {
                let total = block.frames() as u64;
                if block.generation != self.generation
                    || block.token != self.token
                    || total == 0
                    || block.start_sample + total <= self.expected_sample
                {
                    continue;
                }
                return Some(PendingBlock { block, offset: 0 });
            }
            None
        }
    }
}

#[cfg(test)]
use queue::{AudioQueue, AudioQueueReader};

// ── 控制状态与设备消费/提交串行化（宿主可测） ──────────────────────────────

#[cfg(any(windows, test))]
mod control {
    use super::queue::AudioQueue;
    use super::*;
    use std::sync::{Condvar, Mutex};

    /// 统一锁序：`StreamControl::inner` → `AudioQueue::inner`；
    /// 控制切换与设备消费/提交都在同一控制锁内按 epoch 串行，锁内绝不执行等待或通知。
    pub(crate) struct StreamControl {
        pub(crate) inner: Mutex<StreamInner>,
        pub(crate) cv: Condvar,
    }

    pub(crate) struct StreamInner {
        pub(crate) epoch: u64,
        pub(crate) generation: u64,
        pub(crate) token: u64,
        pub(crate) start_sample: u64,
        pub(crate) playing: bool,
        pub(crate) stop: bool,
        pub(crate) eof: Option<(u64, u64)>,
        pub(crate) published: Option<AudioClockPosition>,
        pub(crate) error: Option<PlaybackAudioError>,
    }

    /// 设备首次启动前需要预填的预解码块数：覆盖一次设备缓冲填充所需块数，
    /// 并受队列容量上限约束；至少 1 块。
    pub(crate) fn prefill_target_blocks(buffer_frames: u32, queue_capacity: usize) -> usize {
        let buffer_frames = usize::try_from(buffer_frames).unwrap_or(usize::MAX);
        let needed =
            buffer_frames.saturating_add(MAX_BLOCK_FRAMES.saturating_sub(1)) / MAX_BLOCK_FRAMES;
        needed.max(1).min(queue_capacity.max(1))
    }

    /// 队列是否已达到首播预填阈值。
    #[cfg(any(windows, test))]
    pub(crate) fn prefill_ready(queue: &AudioQueue, buffer_frames: u32) -> bool {
        queue.len() >= prefill_target_blocks(buffer_frames, queue.capacity())
    }

    /// 队列是否已达到首播预填阈值，或当前代次/令牌生产端已到达 EOF（短片尾可直接起播）。
    pub(crate) fn prefill_ready_for_stream(
        queue: &AudioQueue,
        buffer_frames: u32,
        eof_ready: bool,
    ) -> bool {
        eof_ready || prefill_ready(queue, buffer_frames)
    }

    impl StreamControl {
        pub(crate) fn new() -> Self {
            Self {
                inner: Mutex::new(StreamInner {
                    epoch: 0,
                    generation: 0,
                    token: 0,
                    start_sample: 0,
                    playing: false,
                    stop: false,
                    eof: None,
                    published: None,
                    error: None,
                }),
                cv: Condvar::new(),
            }
        }

        #[cfg(test)]
        pub(crate) fn epoch(&self) -> u64 {
            self.inner.lock().unwrap().epoch
        }

        /// 开始/定位切换：在控制锁内递增 epoch、更新代次令牌并清旧队列；
        /// 设备侧旧 epoch 消费提交无法越过该锁触碰新队列。
        pub(crate) fn start(
            &self,
            queue: &AudioQueue,
            generation: u64,
            token: u64,
            start_sample: u64,
        ) -> Result<(), PlaybackAudioError> {
            let had_blocks = {
                let mut inner = self.inner.lock().unwrap();
                if let Some(error) = &inner.error {
                    return Err(error.clone());
                }
                if inner.stop {
                    return Err(PlaybackAudioError::Closed("音频播放已停止".to_string()));
                }
                inner.epoch = inner.epoch.wrapping_add(1);
                inner.generation = generation;
                inner.token = token;
                inner.start_sample = start_sample;
                inner.playing = true;
                inner.eof = None;
                inner.published = Some(AudioClockPosition {
                    generation,
                    token,
                    sample: start_sample,
                });
                queue.reset_for(generation, token)
            };
            if had_blocks {
                queue.notify_space();
            }
            Ok(())
        }

        /// 暂停切换：控制锁内递增 epoch 并标记非播放，通知由调用方在锁外发出。
        pub(crate) fn pause(&self) -> Result<(), PlaybackAudioError> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            if inner.stop {
                return Err(PlaybackAudioError::Closed("音频播放已停止".to_string()));
            }
            inner.epoch = inner.epoch.wrapping_add(1);
            inner.playing = false;
            inner.eof = None;
            Ok(())
        }

        /// 标记当前代次/令牌的生产端已到达 EOF；迟到旧代 EOF 直接忽略，绝不解除新代预填门槛。
        pub(crate) fn finish_stream(&self, generation: u64, token: u64) -> bool {
            let mut inner = self.inner.lock().unwrap();
            if inner.stop
                || inner.error.is_some()
                || !inner.playing
                || inner.generation != generation
                || inner.token != token
            {
                return false;
            }
            inner.eof = Some((generation, token));
            true
        }

        /// 停止只执行一次状态切换，返回是否本次完成切换。
        pub(crate) fn stop(&self) -> bool {
            let mut inner = self.inner.lock().unwrap();
            if inner.stop {
                return false;
            }
            inner.stop = true;
            inner.playing = false;
            inner.eof = None;
            inner.epoch = inner.epoch.wrapping_add(1);
            true
        }

        /// 设备线程旧回调的消费+提交入口：在控制锁内校验 epoch/代次/令牌仍为当前后才执行；
        /// 旧 epoch 直接返回 None（不读队列、不写设备、不记录旧错）；当前 epoch 的操作错误
        /// 在同一控制锁内原子落盘，通知由调用方在锁外发出。
        pub(crate) fn commit_io<R>(
            &self,
            applied_epoch: u64,
            generation: u64,
            token: u64,
            io: impl FnOnce(&mut StreamInner) -> Result<R, PlaybackAudioError>,
        ) -> Option<Result<R, PlaybackAudioError>> {
            let mut inner = self.inner.lock().unwrap();
            if inner.stop
                || inner.error.is_some()
                || inner.epoch != applied_epoch
                || inner.generation != generation
                || inner.token != token
                || !inner.playing
            {
                return None;
            }
            match io(&mut inner) {
                Ok(value) => Some(Ok(value)),
                Err(error) => {
                    if inner.error.is_none() {
                        inner.error = Some(error.clone());
                    }
                    inner.playing = false;
                    Some(Err(error))
                }
            }
        }

        /// 设备线程记录共享设备错误并停止播放；不覆写已有错误或已停止状态。
        #[cfg(windows)]
        pub(crate) fn record_device_error(&self, error: PlaybackAudioError) {
            let mut inner = self.inner.lock().unwrap();
            if !inner.stop {
                Self::set_error_locked(&mut inner, error);
            }
        }

        /// 仅在持有控制锁时调用：记录设备线程错误并停止播放，避免旧 epoch 错误覆盖新切换。
        #[cfg(windows)]
        pub(crate) fn set_error_locked(inner: &mut StreamInner, error: PlaybackAudioError) {
            if inner.error.is_none() {
                inner.error = Some(error);
            }
            inner.playing = false;
        }
    }
}

// ── 生产事件驱动 WASAPI 输出 ────────────────────────────────────────────────

#[cfg(windows)]
mod wasapi {
    use super::control::{prefill_ready_for_stream, StreamControl};
    use super::queue::{AudioQueue, AudioQueueReader};
    use super::*;
    use std::{
        ffi::c_void,
        ptr::{null, null_mut},
        sync::{
            mpsc::{self, SyncSender},
            Arc, Mutex,
        },
        thread::{self, JoinHandle},
    };
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::{
        core::GUID,
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            System::{
                Com::{
                    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL,
                    COINIT_MULTITHREADED,
                },
                Threading::{CreateEventW, SetEvent, WaitForSingleObject},
            },
        },
    };

    const CLSID_MM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
    const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
    const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);
    const IID_IAUDIO_RENDER_CLIENT: GUID = GUID::from_u128(0xf294acfc_3146_4483_a7bf_addca7c260e2);
    const IID_IAUDIO_CLOCK: GUID = GUID::from_u128(0xcd63314f_3fba_4a1b_812c_ef96358728e7);
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
    const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
    const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
    const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
    /// 共享模式请求缓冲 100 ms；真实播放进度始终来自 `IAudioClock`。
    const BUFFER_DURATION_100NS: i64 = 1_000_000;
    const WAIT_TIMEOUT_MS: u32 = 10;

    #[repr(C, packed(1))]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct IUnknownVtbl {
        _query_interface: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IMMDeviceEnumeratorVtbl {
        base: IUnknownVtbl,
        _enum_endpoints: usize,
        get_default_audio_endpoint:
            unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IMMDeviceVtbl {
        base: IUnknownVtbl,
        activate: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            u32,
            *const c_void,
            *mut *mut c_void,
        ) -> i32,
    }

    #[repr(C)]
    struct IAudioClientVtbl {
        base: IUnknownVtbl,
        initialize: unsafe extern "system" fn(
            *mut c_void,
            i32,
            u32,
            i64,
            i64,
            *const WaveFormatEx,
            *const GUID,
        ) -> i32,
        get_buffer_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
        _get_stream_latency: usize,
        get_current_padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
        _is_format_supported: usize,
        _get_mix_format: usize,
        _get_device_period: usize,
        start: unsafe extern "system" fn(*mut c_void) -> i32,
        stop: unsafe extern "system" fn(*mut c_void) -> i32,
        reset: unsafe extern "system" fn(*mut c_void) -> i32,
        set_event_handle: unsafe extern "system" fn(*mut c_void, HANDLE) -> i32,
        get_service: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IAudioRenderClientVtbl {
        base: IUnknownVtbl,
        get_buffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32,
        release_buffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    }

    #[repr(C)]
    struct IAudioClockVtbl {
        base: IUnknownVtbl,
        get_frequency: unsafe extern "system" fn(*mut c_void, *mut u64) -> i32,
        get_position: unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32,
        _get_characteristics: usize,
    }

    struct ComPtr(*mut c_void);
    impl ComPtr {
        unsafe fn vtbl<T>(&self) -> &T {
            &*(*(self.0 as *const *const T))
        }
    }
    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    (self.vtbl::<IUnknownVtbl>().release)(self.0);
                }
            }
        }
    }

    struct EventHandle(HANDLE);
    unsafe impl Send for EventHandle {}
    unsafe impl Sync for EventHandle {}
    impl EventHandle {
        fn create() -> Result<Arc<Self>, PlaybackAudioError> {
            let handle = unsafe { CreateEventW(null(), 0, 0, null()) };
            if handle.is_null() {
                return Err(PlaybackAudioError::Device(format!(
                    "创建 WASAPI 事件失败（{}）",
                    std::io::Error::last_os_error()
                )));
            }
            Ok(Arc::new(Self(handle)))
        }
        fn set(&self) {
            unsafe {
                let _ = SetEvent(self.0);
            }
        }
    }
    impl Drop for EventHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct CoInitGuard(bool);
    impl Drop for CoInitGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct WinAudioDevice {
        client: ComPtr,
        render: ComPtr,
        clock: ComPtr,
        buffer_frames: u32,
        clock_frequency: u64,
        // 字段顺序保证先释放 COM 指针，再 CoUninitialize。
        _co_init: CoInitGuard,
    }

    impl WinAudioDevice {
        unsafe fn open(event: &EventHandle) -> Result<Self, PlaybackAudioError> {
            let hr = CoInitializeEx(null(), COINIT_MULTITHREADED as u32);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "初始化音频线程 COM 失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let co_init = CoInitGuard(true);
            let mut enum_raw = null_mut();
            let hr = CoCreateInstance(
                &CLSID_MM_DEVICE_ENUMERATOR,
                null_mut(),
                CLSCTX_ALL,
                &IID_IMM_DEVICE_ENUMERATOR,
                &mut enum_raw,
            );
            if hr < 0 || enum_raw.is_null() {
                return Err(PlaybackAudioError::DeviceUnavailable(format!(
                    "无法创建音频设备枚举器（0x{:08X}）",
                    hr as u32
                )));
            }
            let enumerator = ComPtr(enum_raw);
            let ev = enumerator.vtbl::<IMMDeviceEnumeratorVtbl>();
            let mut dev_raw = null_mut();
            let hr = (ev.get_default_audio_endpoint)(enumerator.0, 0, 0, &mut dev_raw);
            if hr < 0 || dev_raw.is_null() {
                return Err(PlaybackAudioError::DeviceUnavailable(format!(
                    "找不到默认播放设备（0x{:08X}）",
                    hr as u32
                )));
            }
            let device = ComPtr(dev_raw);
            let dv = device.vtbl::<IMMDeviceVtbl>();
            let mut client_raw = null_mut();
            let hr = (dv.activate)(
                device.0,
                &IID_IAUDIO_CLIENT,
                CLSCTX_ALL,
                null(),
                &mut client_raw,
            );
            if hr < 0 || client_raw.is_null() {
                return Err(PlaybackAudioError::Device(format!(
                    "无法激活 WASAPI AudioClient（0x{:08X}）",
                    hr as u32
                )));
            }
            let client = ComPtr(client_raw);
            let cv = client.vtbl::<IAudioClientVtbl>();
            let wfx = WaveFormatEx {
                w_format_tag: WAVE_FORMAT_IEEE_FLOAT,
                n_channels: CHANNELS as u16,
                n_samples_per_sec: SAMPLE_RATE,
                n_avg_bytes_per_sec: SAMPLE_RATE * CHANNELS as u32 * 4,
                n_block_align: (CHANNELS * 4) as u16,
                w_bits_per_sample: 32,
                cb_size: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let hr = (cv.initialize)(
                client.0,
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_DURATION_100NS,
                0,
                &wfx,
                null(),
            );
            if hr < 0 {
                return Err(PlaybackAudioError::Format(format!(
                    "初始化共享事件驱动 WASAPI 失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let mut buffer_frames = 0u32;
            let hr = (cv.get_buffer_size)(client.0, &mut buffer_frames);
            if hr < 0 || buffer_frames == 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "读取 WASAPI 缓冲帧数失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let hr = (cv.set_event_handle)(client.0, event.0);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "绑定 WASAPI 事件句柄失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let mut render_raw = null_mut();
            let hr = (cv.get_service)(client.0, &IID_IAUDIO_RENDER_CLIENT, &mut render_raw);
            if hr < 0 || render_raw.is_null() {
                return Err(PlaybackAudioError::Device(format!(
                    "获取 WASAPI RenderClient 失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let render = ComPtr(render_raw);
            let mut clock_raw = null_mut();
            let hr = (cv.get_service)(client.0, &IID_IAUDIO_CLOCK, &mut clock_raw);
            if hr < 0 || clock_raw.is_null() {
                return Err(PlaybackAudioError::Device(format!(
                    "获取 WASAPI 设备时钟失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let clock = ComPtr(clock_raw);
            let clock_v = clock.vtbl::<IAudioClockVtbl>();
            let mut clock_frequency = 0u64;
            let hr = (clock_v.get_frequency)(clock.0, &mut clock_frequency);
            if hr < 0 || clock_frequency == 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "读取 WASAPI 设备时钟频率失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(Self {
                client,
                render,
                clock,
                buffer_frames,
                clock_frequency,
                _co_init: co_init,
            })
        }

        unsafe fn start(&self) -> Result<(), PlaybackAudioError> {
            let cv = self.client.vtbl::<IAudioClientVtbl>();
            let hr = (cv.start)(self.client.0);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "启动 WASAPI 播放失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(())
        }

        unsafe fn stop(&self) -> Result<(), PlaybackAudioError> {
            let cv = self.client.vtbl::<IAudioClientVtbl>();
            let hr = (cv.stop)(self.client.0);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "停止 WASAPI 播放失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(())
        }

        unsafe fn reset(&self) -> Result<(), PlaybackAudioError> {
            let cv = self.client.vtbl::<IAudioClientVtbl>();
            let hr = (cv.reset)(self.client.0);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "重置 WASAPI 播放失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(())
        }

        unsafe fn available_frames(&self) -> Result<u32, PlaybackAudioError> {
            let cv = self.client.vtbl::<IAudioClientVtbl>();
            let mut padding = 0u32;
            let hr = (cv.get_current_padding)(self.client.0, &mut padding);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "读取 WASAPI 缓冲占用失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(self.buffer_frames.saturating_sub(padding))
        }

        unsafe fn write_frames(&self, pcm: &[f32], frames: u32) -> Result<(), PlaybackAudioError> {
            let rv = self.render.vtbl::<IAudioRenderClientVtbl>();
            let mut data = null_mut();
            let hr = (rv.get_buffer)(self.render.0, frames, &mut data);
            if hr < 0 || data.is_null() {
                return Err(PlaybackAudioError::Device(format!(
                    "获取 WASAPI 渲染缓冲失败（0x{:08X}）",
                    hr as u32
                )));
            }
            let bytes = frames as usize * CHANNELS * std::mem::size_of::<f32>();
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, data, bytes);
            let hr = (rv.release_buffer)(self.render.0, frames, 0);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "提交 WASAPI 渲染缓冲失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(())
        }

        unsafe fn played_frames(&self) -> Result<u64, PlaybackAudioError> {
            let clock_v = self.clock.vtbl::<IAudioClockVtbl>();
            let mut position = 0u64;
            let mut qpc = 0u64;
            let hr = (clock_v.get_position)(self.clock.0, &mut position, &mut qpc);
            if hr < 0 {
                return Err(PlaybackAudioError::Device(format!(
                    "读取 WASAPI 设备播放进度失败（0x{:08X}）",
                    hr as u32
                )));
            }
            Ok(position)
        }
    }

    impl Drop for WinAudioDevice {
        fn drop(&mut self) {
            unsafe {
                let _ = self.stop();
            }
        }
    }

    struct Control {
        sync: StreamControl,
        event: Arc<EventHandle>,
    }

    /// 事件驱动 WASAPI 渲染输出；设备线程独占 COM 与 IAudioClient，服务线程只读控制状态。
    pub struct WasapiAudio {
        control: Arc<Control>,
        queue: Arc<AudioQueue>,
        handle: Mutex<Option<JoinHandle<()>>>,
    }

    impl WasapiAudio {
        pub fn open(queue_blocks: usize) -> Result<Self, PlaybackAudioError> {
            let queue = Arc::new(AudioQueue::new(queue_blocks)?);
            let event = EventHandle::create()?;
            let control = Arc::new(Control {
                sync: StreamControl::new(),
                event: Arc::clone(&event),
            });
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let thread_queue = Arc::clone(&queue);
            let thread_control = Arc::clone(&control);
            let handle = thread::Builder::new()
                .name("quick-clip-audio-device".to_string())
                .spawn(move || device_thread(thread_queue, thread_control, event, ready_tx))
                .map_err(|error| {
                    PlaybackAudioError::Device(format!("创建音频播放线程失败：{error}"))
                })?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    control,
                    queue,
                    handle: Mutex::new(Some(handle)),
                }),
                Ok(Err(error)) => {
                    let _ = handle.join();
                    Err(error)
                }
                Err(_) => {
                    let _ = handle.join();
                    Err(PlaybackAudioError::Device(
                        "音频播放线程初始化时退出".to_string(),
                    ))
                }
            }
        }
    }

    impl PlaybackAudio for WasapiAudio {
        fn start(
            &self,
            generation: u64,
            token: u64,
            start_sample: u64,
        ) -> Result<(), PlaybackAudioError> {
            let result = self
                .control
                .sync
                .start(&self.queue, generation, token, start_sample);
            if result.is_ok() {
                self.control.sync.cv.notify_all();
                self.control.event.set();
            }
            result
        }

        fn pause(&self) -> Result<(), PlaybackAudioError> {
            let result = self.control.sync.pause();
            if result.is_ok() {
                self.control.sync.cv.notify_all();
                self.control.event.set();
            }
            result
        }

        fn stop(&self) {
            if !self.control.sync.stop() {
                return;
            }
            self.queue.close();
            self.control.sync.cv.notify_all();
            self.control.event.set();
        }

        fn position(&self) -> Result<Option<AudioClockPosition>, PlaybackAudioError> {
            let inner = self.control.sync.inner.lock().unwrap();
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            Ok(inner.published)
        }

        fn poll_error(&self) -> Option<PlaybackAudioError> {
            self.control.sync.inner.lock().unwrap().error.clone()
        }

        fn enqueue(&self, block: AudioBlock) -> AudioEnqueue {
            if !block.validate() {
                return AudioEnqueue::Invalid;
            }
            let generation = block.generation;
            let token = block.token;
            let control = Arc::clone(&self.control);
            let valid = || {
                let inner = control.sync.inner.lock().unwrap();
                inner.error.is_none()
                    && !inner.stop
                    && inner.playing
                    && inner.generation == generation
                    && inner.token == token
            };
            let closed = || {
                let inner = self.control.sync.inner.lock().unwrap();
                inner.error.is_some() || inner.stop
            };
            if closed() {
                return AudioEnqueue::Closed;
            }
            if !valid() {
                return AudioEnqueue::DroppedStale;
            }
            match self.queue.push(block, valid) {
                AudioEnqueue::Queued => {
                    // 唤醒等待首播预填的设备线程；通知在锁外发出。
                    self.control.sync.cv.notify_all();
                    AudioEnqueue::Queued
                }
                AudioEnqueue::DroppedStale => {
                    if closed() {
                        AudioEnqueue::Closed
                    } else {
                        AudioEnqueue::DroppedStale
                    }
                }
                other => other,
            }
        }

        fn finish_stream(&self, generation: u64, token: u64) {
            if self.control.sync.finish_stream(generation, token) {
                self.control.sync.cv.notify_all();
                self.control.event.set();
            }
        }

        fn close(&self) {
            self.stop();
            let handle = self.handle.lock().unwrap().take();
            if let Some(handle) = handle {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }

    impl Drop for WasapiAudio {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn sample_from_clock(played_device_frames: u64, frequency: u64) -> u64 {
        if frequency == u64::from(SAMPLE_RATE) {
            played_device_frames
        } else {
            let converted = (u128::from(played_device_frames) * u128::from(SAMPLE_RATE))
                / u128::from(frequency);
            u64::try_from(converted).unwrap_or(u64::MAX)
        }
    }

    fn device_thread(
        queue: Arc<AudioQueue>,
        control: Arc<Control>,
        event: Arc<EventHandle>,
        ready: SyncSender<Result<(), PlaybackAudioError>>,
    ) {
        let device = match unsafe { WinAudioDevice::open(&event) } {
            Ok(device) => device,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let _ = ready.send(Ok(()));

        let mut applied_epoch = 0u64;
        let mut reader = AudioQueueReader::new(0, 0, 0);
        let mut current_generation = 0u64;
        let mut current_token = 0u64;
        let mut current_start = 0u64;
        let mut playing = false;
        let mut pending_start = false;
        let mut scratch: Vec<f32> = Vec::new();

        loop {
            enum Step {
                Break,
                SwitchStart {
                    epoch: u64,
                    generation: u64,
                    token: u64,
                    start_sample: u64,
                },
                SwitchPause {
                    epoch: u64,
                    had_playing: bool,
                },
                PrefillAndStart {
                    epoch: u64,
                    generation: u64,
                    token: u64,
                },
                WaitEvent,
            }

            // 一阶段：仅在控制锁内读取/等待纯内存状态；所有 COM 调用均在锁外执行，
            // 避免驱动阻塞时拖住 seek/pause/stop/position。
            let step = {
                let inner = control.sync.inner.lock().unwrap();
                if inner.stop || inner.error.is_some() {
                    Step::Break
                } else if inner.epoch != applied_epoch {
                    let epoch = inner.epoch;
                    applied_epoch = epoch;
                    pending_start = false;
                    if inner.playing {
                        Step::SwitchStart {
                            epoch,
                            generation: inner.generation,
                            token: inner.token,
                            start_sample: inner.start_sample,
                        }
                    } else {
                        Step::SwitchPause {
                            epoch,
                            had_playing: playing,
                        }
                    }
                } else if pending_start {
                    let eof_ready = inner.eof == Some((current_generation, current_token));
                    if !prefill_ready_for_stream(&queue, device.buffer_frames, eof_ready) {
                        let _guard = control
                            .sync
                            .cv
                            .wait_timeout(inner, std::time::Duration::from_millis(5))
                            .unwrap();
                        continue;
                    }
                    Step::PrefillAndStart {
                        epoch: applied_epoch,
                        generation: current_generation,
                        token: current_token,
                    }
                } else if !playing {
                    if inner.epoch == applied_epoch
                        && !inner.stop
                        && inner.error.is_none()
                        && !inner.playing
                    {
                        let _guard = control.sync.cv.wait(inner).unwrap();
                    }
                    continue;
                } else {
                    Step::WaitEvent
                }
            };

            match step {
                Step::Break => break,
                Step::SwitchStart {
                    epoch,
                    generation,
                    token,
                    start_sample,
                } => {
                    if let Err(error) = unsafe { device.stop() } {
                        control.sync.record_device_error(error);
                        break;
                    }
                    if let Err(error) = unsafe { device.reset() } {
                        control.sync.record_device_error(error);
                        break;
                    }
                    current_generation = generation;
                    current_token = token;
                    current_start = start_sample;
                    reader.reset(current_generation, current_token, current_start);
                    playing = false;
                    pending_start = true;
                    let mut inner = control.sync.inner.lock().unwrap();
                    if !inner.stop
                        && inner.error.is_none()
                        && inner.epoch == epoch
                        && inner.generation == generation
                        && inner.token == token
                        && inner.playing
                    {
                        inner.published = Some(AudioClockPosition {
                            generation,
                            token,
                            sample: start_sample,
                        });
                    }
                }
                Step::SwitchPause { epoch, had_playing } => {
                    if had_playing {
                        if let Ok(played) = unsafe { device.played_frames() } {
                            let sample = current_start.saturating_add(sample_from_clock(
                                played,
                                device.clock_frequency,
                            ));
                            let mut inner = control.sync.inner.lock().unwrap();
                            if !inner.stop && inner.error.is_none() && inner.epoch == epoch {
                                inner.published = Some(AudioClockPosition {
                                    generation: current_generation,
                                    token: current_token,
                                    sample,
                                });
                            }
                        }
                    }
                    if let Err(error) = unsafe { device.stop() } {
                        control.sync.record_device_error(error);
                        break;
                    }
                    if let Err(error) = unsafe { device.reset() } {
                        control.sync.record_device_error(error);
                        break;
                    }
                    playing = false;
                }
                Step::PrefillAndStart {
                    epoch,
                    generation,
                    token,
                } => {
                    // 首播/切流顺序：先在停止状态下预填设备缓冲（有效 PCM + 必要尾部静音），再 Start。
                    match unsafe { device.available_frames() } {
                        Ok(0) => {}
                        Ok(available) => {
                            let frames = available.min(device.buffer_frames);
                            let samples = frames as usize * CHANNELS;
                            scratch.resize(samples, 0.0);
                            let current = {
                                let inner = control.sync.inner.lock().unwrap();
                                if inner.stop
                                    || inner.error.is_some()
                                    || inner.epoch != epoch
                                    || inner.generation != generation
                                    || inner.token != token
                                    || !inner.playing
                                {
                                    false
                                } else {
                                    reader.fill(&queue, &mut scratch[..samples]);
                                    true
                                }
                            };
                            if !current {
                                continue;
                            }
                            if let Err(error) =
                                unsafe { device.write_frames(&scratch[..samples], frames) }
                            {
                                control.sync.record_device_error(error);
                                break;
                            }
                        }
                        Err(error) => {
                            control.sync.record_device_error(error);
                            break;
                        }
                    }
                    let still_current = {
                        let inner = control.sync.inner.lock().unwrap();
                        !inner.stop
                            && inner.error.is_none()
                            && inner.epoch == epoch
                            && inner.generation == generation
                            && inner.token == token
                            && inner.playing
                    };
                    if !still_current {
                        continue;
                    }
                    if let Err(error) = unsafe { device.start() } {
                        control.sync.record_device_error(error);
                        break;
                    }
                    playing = true;
                    pending_start = false;
                }
                Step::WaitEvent => {
                    // 事件等待与 COM I/O 均在锁外执行；仅在内存队列读取与进度校验时短暂持锁。
                    let wait = unsafe { WaitForSingleObject(event.0, WAIT_TIMEOUT_MS) };
                    if wait != WAIT_OBJECT_0 && wait != WAIT_TIMEOUT {
                        control.sync.record_device_error(PlaybackAudioError::Device(
                            format!(
                                "等待 WASAPI 事件失败（{}）",
                                std::io::Error::last_os_error()
                            ),
                        ));
                        break;
                    }
                    if wait == WAIT_OBJECT_0 {
                        match unsafe { device.available_frames() } {
                            Ok(0) => {}
                            Ok(available) => {
                                let frames = available.min(device.buffer_frames);
                                let samples = frames as usize * CHANNELS;
                                scratch.resize(samples, 0.0);
                                let current = {
                                    let inner = control.sync.inner.lock().unwrap();
                                    if inner.stop
                                        || inner.error.is_some()
                                        || inner.epoch != applied_epoch
                                        || inner.generation != current_generation
                                        || inner.token != current_token
                                        || !inner.playing
                                    {
                                        false
                                    } else {
                                        reader.fill(&queue, &mut scratch[..samples]);
                                        true
                                    }
                                };
                                if !current {
                                    continue;
                                }
                                if let Err(error) =
                                    unsafe { device.write_frames(&scratch[..samples], frames) }
                                {
                                    control.sync.record_device_error(error);
                                    break;
                                }
                            }
                            Err(error) => {
                                control.sync.record_device_error(error);
                                break;
                            }
                        }
                    }
                    let played = match unsafe { device.played_frames() } {
                        Ok(played) => played,
                        Err(error) => {
                            control.sync.record_device_error(error);
                            break;
                        }
                    };
                    let sample = current_start
                        .saturating_add(sample_from_clock(played, device.clock_frequency));
                    let _ = control.sync.commit_io(
                        applied_epoch,
                        current_generation,
                        current_token,
                        |inner| {
                            inner.published = Some(AudioClockPosition {
                                generation: current_generation,
                                token: current_token,
                                sample,
                            });
                            Ok(())
                        },
                    );
                }
            }
        }

        let has_error = control.sync.inner.lock().unwrap().error.is_some();
        if has_error {
            queue.close();
        }
        control.sync.cv.notify_all();
        control.event.set();
    }
}

#[cfg(windows)]
pub use wasapi::WasapiAudio;

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn block(generation: u64, token: u64, start: u64, frames: usize, base: f32) -> AudioBlock {
        let mut pcm = Vec::with_capacity(frames * CHANNELS);
        for i in 0..frames * CHANNELS {
            pcm.push(base + i as f32);
        }
        AudioBlock {
            generation,
            token,
            start_sample: start,
            pcm,
        }
    }

    #[test]
    fn queue_is_bounded_and_close_wakes_producer() {
        let queue = std::sync::Arc::new(AudioQueue::new(2).unwrap());
        assert_eq!(queue.capacity(), 2);
        assert_eq!(
            queue.push(block(1, 1, 0, 4, 0.0), || true),
            AudioEnqueue::Queued
        );
        assert_eq!(
            queue.push(block(1, 1, 4, 4, 10.0), || true),
            AudioEnqueue::Queued
        );
        assert_eq!(queue.len(), 2);
        queue.clear();
        assert_eq!(queue.len(), 0);
        assert_eq!(
            queue.push(block(1, 1, 0, 4, 0.0), || true),
            AudioEnqueue::Queued
        );
        assert_eq!(
            queue.push(block(1, 1, 4, 4, 10.0), || true),
            AudioEnqueue::Queued
        );
        assert_eq!(
            queue.push(block(1, 1, 8, 4, 20.0), || false),
            AudioEnqueue::DroppedStale
        );
        let q2 = std::sync::Arc::clone(&queue);
        let handle = std::thread::spawn(move || q2.push(block(1, 1, 8, 4, 20.0), || true));
        std::thread::sleep(std::time::Duration::from_millis(20));
        queue.close();
        assert_eq!(handle.join().unwrap(), AudioEnqueue::Closed);
        assert!(matches!(
            AudioQueue::new(0),
            Err(PlaybackAudioError::InvalidArgument(_))
        ));
        assert!(AudioQueue::new(MAX_QUEUE_BLOCKS + 1).is_err());
        assert_eq!(
            queue.push(
                AudioBlock {
                    generation: 1,
                    token: 1,
                    start_sample: 0,
                    pcm: vec![0.0; 3],
                },
                || true
            ),
            AudioEnqueue::Invalid
        );
    }

    #[test]
    fn reader_filters_stale_generation_and_token_and_keeps_absolute_alignment() {
        let queue = AudioQueue::new(4).unwrap();
        // 旧代次块先入队，必须被丢弃。
        queue.push(block(1, 1, 0, 4, 100.0), || true);
        // 当前代次但旧令牌块，也必须被丢弃。
        queue.push(block(2, 1, 0, 4, 200.0), || true);
        queue.push(block(2, 2, 8, 4, 1.0), || true);
        let mut reader = AudioQueueReader::new(2, 2, 8);
        let mut out = vec![0.0f32; 6 * CHANNELS];
        assert_eq!(reader.fill(&queue, &mut out), 6);
        assert_eq!(reader.expected_sample(), 14);
        for frame in 0..4 {
            assert_eq!(out[frame * 2], 1.0 + (frame * 2) as f32);
        }
        // 后两帧无新块，静音但绝对样本已推进。
        assert_eq!(out[4 * 2], 0.0);
        assert_eq!(out[5 * 2], 0.0);
    }

    #[test]
    fn reader_skips_late_frames_and_fills_gaps_with_silence() {
        let queue = AudioQueue::new(4).unwrap();
        // 期望从 10 开始，块从 8 开始且长 4：前 2 帧（8,9）已迟到，只保留 10,11。
        queue.push(block(1, 1, 8, 4, 0.0), || true);
        // 下一块从 14 开始，与期望 12 之间空档 12,13 补静音。
        queue.push(block(1, 1, 14, 2, 50.0), || true);
        let mut reader = AudioQueueReader::new(1, 1, 10);
        let mut out = vec![0.0f32; 8 * CHANNELS];
        assert_eq!(reader.fill(&queue, &mut out), 8);
        assert_eq!(reader.expected_sample(), 18);
        assert_eq!(out[0], 4.0);
        assert_eq!(out[2], 6.0);
        assert_eq!(out[4], 0.0);
        assert_eq!(out[6], 0.0);
        assert_eq!(out[8], 50.0);
        assert_eq!(out[10], 52.0);
        assert_eq!(out[12], 0.0);
    }

    #[test]
    fn reader_handles_partial_block_across_device_buffers() {
        let queue = AudioQueue::new(4).unwrap();
        queue.push(block(3, 4, 0, 5, 0.0), || true);
        let mut reader = AudioQueueReader::new(3, 4, 0);
        let mut first = vec![0.0f32; 2 * CHANNELS];
        let mut second = vec![0.0f32; 4 * CHANNELS];
        reader.fill(&queue, &mut first);
        reader.fill(&queue, &mut second);
        assert_eq!(reader.expected_sample(), 6);
        assert_eq!(first[0], 0.0);
        assert_eq!(first[2], 2.0);
        assert_eq!(second[0], 4.0);
        assert_eq!(second[2], 6.0);
        assert_eq!(second[4], 8.0);
        assert_eq!(second[6], 0.0);
    }

    #[test]
    fn reader_reset_discards_pending_block_and_starts_new_anchor() {
        let queue = AudioQueue::new(4).unwrap();
        queue.push(block(1, 1, 0, 4, 0.0), || true);
        queue.push(block(2, 2, 10, 2, 50.0), || true);
        let mut reader = AudioQueueReader::new(1, 1, 0);
        let mut first = vec![0.0f32; 2 * CHANNELS];
        reader.fill(&queue, &mut first);
        assert_eq!(reader.expected_sample(), 2);
        reader.reset(2, 2, 10);
        assert_eq!(reader.expected_sample(), 10);
        let mut second = vec![0.0f32; 2 * CHANNELS];
        reader.fill(&queue, &mut second);
        assert_eq!(reader.expected_sample(), 12);
        assert_eq!(second[0], 50.0);
        assert_eq!(second[2], 52.0);
    }

    #[test]
    fn block_validation_rejects_oversize_and_odd_pcm() {
        assert!(!AudioBlock {
            generation: 1,
            token: 1,
            start_sample: 0,
            pcm: vec![0.0; (MAX_BLOCK_FRAMES + 1) * CHANNELS],
        }
        .validate());
        assert!(!AudioBlock {
            generation: 1,
            token: 1,
            start_sample: 0,
            pcm: vec![0.0; 3],
        }
        .validate());
        assert!(block(1, 1, 0, MAX_BLOCK_FRAMES, 0.0).validate());
    }

    #[test]
    fn old_epoch_commit_cannot_drop_new_queue_after_start_switch() {
        use super::control::StreamControl;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        use std::thread;

        let control = Arc::new(StreamControl::new());
        let queue = Arc::new(AudioQueue::new(4).unwrap());
        control.start(&queue, 1, 1, 0).unwrap();
        let old_epoch = control.epoch();
        assert_eq!(old_epoch, 1);

        let ready = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        let submitted = Arc::new(AtomicBool::new(false));
        let old_control = Arc::clone(&control);
        let old_queue = Arc::clone(&queue);
        let ready_old = Arc::clone(&ready);
        let proceed_old = Arc::clone(&proceed);
        let submitted_old = Arc::clone(&submitted);
        let old_thread = thread::spawn(move || {
            ready_old.wait();
            proceed_old.wait();
            let mut reader = AudioQueueReader::new(1, 1, 0);
            let mut out = vec![0.0f32; 4 * CHANNELS];
            let outcome = old_control.commit_io(old_epoch, 1, 1, |inner| {
                reader.fill(&old_queue, &mut out);
                inner.published = Some(AudioClockPosition {
                    generation: 1,
                    token: 1,
                    sample: 999,
                });
                submitted_old.store(true, Ordering::SeqCst);
                Ok(())
            });
            outcome.is_none()
        });
        ready.wait();

        // seek/start 切换：清旧队列、推进 epoch/代次/令牌，并写入新队列块。
        control.start(&queue, 2, 2, 24_000).unwrap();
        let new_epoch = control.epoch();
        assert_eq!(new_epoch, old_epoch + 1);
        assert_eq!(
            queue.push(block(2, 2, 24_000, 4, 50.0), || true),
            AudioEnqueue::Queued
        );
        proceed.wait();

        assert!(old_thread.join().unwrap(), "旧 epoch 提交必须返回 None");
        assert!(!submitted.load(Ordering::SeqCst), "旧提交不得写入设备状态");
        {
            let inner = control.inner.lock().unwrap();
            assert_eq!(
                inner.published,
                Some(AudioClockPosition {
                    generation: 2,
                    token: 2,
                    sample: 24_000,
                })
            );
            assert!(inner.error.is_none());
        }
        assert_eq!(queue.len(), 1, "旧读取器不得误弹新队列块");
        let mut new_reader = AudioQueueReader::new(2, 2, 24_000);
        let mut out = vec![0.0f32; 4 * CHANNELS];
        assert_eq!(new_reader.fill(&queue, &mut out), 4);
        assert_eq!(out[0], 50.0);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn start_switch_waits_for_inflight_commit_without_crossing_epochs() {
        use super::control::StreamControl;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        use std::thread;

        let control = Arc::new(StreamControl::new());
        let queue = Arc::new(AudioQueue::new(4).unwrap());
        control.start(&queue, 1, 1, 0).unwrap();
        let old_epoch = control.epoch();
        queue.push(block(1, 1, 0, 4, 0.0), || true);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let old_submitted = Arc::new(AtomicBool::new(false));
        let old_control = Arc::clone(&control);
        let old_queue = Arc::clone(&queue);
        let entered_old = Arc::clone(&entered);
        let release_old = Arc::clone(&release);
        let submitted_old = Arc::clone(&old_submitted);
        let old_thread = thread::spawn(move || {
            let mut reader = AudioQueueReader::new(1, 1, 0);
            let mut out = vec![0.0f32; 4 * CHANNELS];
            let outcome = old_control.commit_io(old_epoch, 1, 1, |_inner| {
                entered_old.wait();
                release_old.wait();
                reader.fill(&old_queue, &mut out);
                submitted_old.store(true, Ordering::SeqCst);
                Ok(())
            });
            outcome.is_some()
        });
        entered.wait();

        let start_done = Arc::new(AtomicBool::new(false));
        let start_control = Arc::clone(&control);
        let start_queue = Arc::clone(&queue);
        let start_done_thread = Arc::clone(&start_done);
        let start_thread = thread::spawn(move || {
            start_control.start(&start_queue, 2, 2, 0).unwrap();
            start_done_thread.store(true, Ordering::SeqCst);
        });
        thread::sleep(std::time::Duration::from_millis(30));
        assert!(!start_done.load(Ordering::SeqCst));
        assert_eq!(queue.len(), 1);

        release.wait();
        assert!(old_thread.join().unwrap());
        start_thread.join().unwrap();
        assert!(start_done.load(Ordering::SeqCst));
        assert!(old_submitted.load(Ordering::SeqCst));
        assert_eq!(control.epoch(), old_epoch + 1);
        assert_eq!(queue.len(), 0, "旧提交完成后 start 才清空旧队列");
    }

    #[test]
    fn stale_error_is_ignored_and_new_error_is_atomic() {
        use super::control::StreamControl;

        let control = StreamControl::new();
        let queue = AudioQueue::new(4).unwrap();
        control.start(&queue, 1, 1, 0).unwrap();
        let old_epoch = control.epoch();
        control.start(&queue, 2, 2, 0).unwrap();
        let new_epoch = control.epoch();
        assert_eq!(new_epoch, old_epoch + 1);
        assert_eq!(
            queue.push(block(1, 1, 0, 4, 0.0), || true),
            AudioEnqueue::DroppedStale,
            "start 围栏必须拒绝旧令牌块占用新队列容量"
        );
        assert_eq!(queue.len(), 0);

        let outcome = control.commit_io(old_epoch, 1, 1, |_| -> Result<(), PlaybackAudioError> {
            Err(PlaybackAudioError::Device("旧设备错误".to_string()))
        });
        assert!(outcome.is_none());
        {
            let inner = control.inner.lock().unwrap();
            assert!(inner.error.is_none());
            assert!(inner.playing);
            assert_eq!(inner.generation, 2);
            assert_eq!(inner.token, 2);
        }

        let outcome = control.commit_io(new_epoch, 2, 2, |_| -> Result<(), PlaybackAudioError> {
            Err(PlaybackAudioError::Device("新设备错误".to_string()))
        });
        assert!(matches!(outcome, Some(Err(PlaybackAudioError::Device(_)))));
        {
            let inner = control.inner.lock().unwrap();
            assert!(matches!(inner.error, Some(PlaybackAudioError::Device(_))));
            assert!(!inner.playing);
        }
        assert!(matches!(
            control.start(&queue, 3, 3, 0),
            Err(PlaybackAudioError::Device(_))
        ));
    }

    #[test]
    fn prefill_target_covers_initial_device_buffer_and_waits_for_blocks() {
        use super::control::{prefill_ready, prefill_target_blocks};

        assert_eq!(prefill_target_blocks(4800, 8), 5);
        assert_eq!(prefill_target_blocks(4800, 2), 2);
        assert_eq!(prefill_target_blocks(1024, 8), 1);
        assert_eq!(prefill_target_blocks(1025, 8), 2);
        assert_eq!(prefill_target_blocks(0, 8), 1);

        let queue = AudioQueue::new(8).unwrap();
        assert!(!prefill_ready(&queue, 4800));
        for index in 0..5u64 {
            assert_eq!(
                queue.push(
                    block(1, 1, index * MAX_BLOCK_FRAMES as u64, MAX_BLOCK_FRAMES, 0.0),
                    || true
                ),
                AudioEnqueue::Queued
            );
            if index < 4 {
                assert!(!prefill_ready(&queue, 4800));
            }
        }
        assert!(prefill_ready(&queue, 4800));
        let small = AudioQueue::new(2).unwrap();
        small.push(block(1, 1, 0, MAX_BLOCK_FRAMES, 0.0), || true);
        assert!(!prefill_ready(&small, 4800));
        small.push(block(1, 1, 1024, MAX_BLOCK_FRAMES, 0.0), || true);
        assert!(prefill_ready(&small, 4800));
    }

    #[test]
    fn pause_and_stop_switch_epochs_for_producer_validity() {
        use super::control::StreamControl;

        let control = StreamControl::new();
        let queue = AudioQueue::new(2).unwrap();
        control.start(&queue, 1, 1, 0).unwrap();
        let start_epoch = control.epoch();
        control.pause().unwrap();
        assert_eq!(control.epoch(), start_epoch + 1);
        assert!(!control.inner.lock().unwrap().playing);
        assert!(control
            .commit_io(start_epoch + 1, 1, 1, |_| Ok(()))
            .is_none());
        control.cv.notify_all();
        control.start(&queue, 1, 2, 0).unwrap();
        assert_eq!(control.epoch(), start_epoch + 2);
        assert!(control.stop());
        assert!(!control.stop());
        assert!(matches!(
            control.start(&queue, 1, 3, 0),
            Err(PlaybackAudioError::Closed(_))
        ));
        assert!(matches!(
            control.pause(),
            Err(PlaybackAudioError::Closed(_))
        ));
    }
}
