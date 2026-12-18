//! WASAPI 系统声音（Loopback）与麦克风采集、重采样、QPC 漂移修正及限幅混音器。
//! 作者：yangyang

use std::collections::VecDeque;

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: usize = 2;
#[cfg_attr(not(windows), allow(dead_code))]
pub const CHUNK_FRAMES: usize = 960; // 20 ms @ 48 kHz
#[cfg_attr(not(windows), allow(dead_code))]
pub const CHUNK_DURATION_100NS: i64 = 200_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleFormat {
    F32,
    I16,
    I24,
    I32,
}

/// 将任意声道/位深的原始 PCM 数据归一化为交错双声道 f32（[-1.0, 1.0]）。
pub fn decode_to_stereo_f32(
    raw: &[u8],
    frames: usize,
    channels: usize,
    fmt: SampleFormat,
    silent: bool,
    out: &mut Vec<f32>,
) {
    out.clear();
    if frames == 0 || channels == 0 {
        return;
    }
    if silent {
        out.resize(frames * TARGET_CHANNELS, 0.0);
        return;
    }
    let bytes_per_sample = match fmt {
        SampleFormat::F32 | SampleFormat::I32 => 4,
        SampleFormat::I16 => 2,
        SampleFormat::I24 => 3,
    };
    let frame_bytes = channels * bytes_per_sample;
    let avail_frames = frames.min(raw.len() / frame_bytes);
    out.reserve(avail_frames * TARGET_CHANNELS);

    let read_sample = |ptr: &[u8]| -> f32 {
        match fmt {
            SampleFormat::F32 => {
                let v = f32::from_le_bytes([ptr[0], ptr[1], ptr[2], ptr[3]]);
                if v.is_finite() { v } else { 0.0 }
            }
            SampleFormat::I16 => f32::from(i16::from_le_bytes([ptr[0], ptr[1]])) / 32768.0,
            SampleFormat::I24 => {
                let sign = if ptr[2] & 0x80 != 0 { 0xFF } else { 0x00 };
                let v = i32::from_le_bytes([ptr[0], ptr[1], ptr[2], sign]);
                v as f32 / 8_388_608.0
            }
            SampleFormat::I32 => {
                i32::from_le_bytes([ptr[0], ptr[1], ptr[2], ptr[3]]) as f32 / 2_147_483_648.0
            }
        }
    };

    for f in 0..avail_frames {
        let base = f * frame_bytes;
        if channels == 1 {
            let s = read_sample(&raw[base..base + bytes_per_sample]);
            out.push(s);
            out.push(s);
        } else if channels == 2 {
            out.push(read_sample(&raw[base..base + bytes_per_sample]));
            out.push(read_sample(
                &raw[base + bytes_per_sample..base + 2 * bytes_per_sample],
            ));
        } else {
            // 5.1/7.1 等多声道混缩到立体声：FL/FR + 0.707*FC + 0.5*侧/后置
            let fl = read_sample(&raw[base..base + bytes_per_sample]);
            let fr = read_sample(&raw[base + bytes_per_sample..base + 2 * bytes_per_sample]);
            let fc = read_sample(&raw[base + 2 * bytes_per_sample..base + 3 * bytes_per_sample]);
            let mut l = fl + 0.707 * fc;
            let mut r = fr + 0.707 * fc;
            for ch in 4..channels {
                let s = read_sample(&raw[base + ch * bytes_per_sample..base + (ch + 1) * bytes_per_sample]);
                if ch % 2 == 0 {
                    l += 0.5 * s;
                } else {
                    r += 0.5 * s;
                }
            }
            out.push(l);
            out.push(r);
        }
    }
}

/// 连续双声道线性重采样器（支持实时 QPC 漂移比率微调）。
#[derive(Debug)]
pub struct LinearResampler {
    src_rate: f64,
    pos: f64,
    pending: VecDeque<(f32, f32)>,
}

impl LinearResampler {
    pub fn new(src_rate: u32) -> Self {
        Self {
            src_rate: f64::from(src_rate.max(8000)),
            pos: 0.0,
            pending: VecDeque::with_capacity(4096),
        }
    }

    pub fn reset(&mut self) {
        self.pos = 0.0;
        self.pending.clear();
    }

    pub fn push_and_resample(
        &mut self,
        stereo_f32: &[f32],
        drift_ratio: f64,
        out_fifo: &mut VecDeque<f32>,
    ) {
        for pair in stereo_f32.chunks_exact(2) {
            self.pending.push_back((pair[0], pair[1]));
        }
        let step = (self.src_rate * drift_ratio.clamp(0.995, 1.005)) / f64::from(TARGET_SAMPLE_RATE);
        while self.pending.len() >= 2 {
            let idx = self.pos as usize;
            if idx + 1 >= self.pending.len() {
                break;
            }
            let frac = (self.pos - idx as f64) as f32;
            let (l0, r0) = self.pending[idx];
            let (l1, r1) = self.pending[idx + 1];
            out_fifo.push_back(l0 + (l1 - l0) * frac);
            out_fifo.push_back(r0 + (r1 - r0) * frac);
            self.pos += step;
        }
        let consume = (self.pos as usize).min(self.pending.len().saturating_sub(1));
        if consume > 0 {
            self.pending.drain(..consume);
            self.pos -= consume as f64;
        }
    }
}

/// 平滑软限幅器：[-0.85, 0.85] 内完全线性保真，超出后平滑压缩进 (-1.0, 1.0) 杜绝爆音削波。
pub fn soft_clip(x: f32) -> f32 {
    let ax = x.abs();
    if ax <= 0.85 {
        x
    } else {
        let excess = (ax - 0.85) / 0.15;
        let compressed = 0.85 + 0.15 * excess.tanh();
        x.signum() * compressed.min(1.0)
    }
}

/// 双路对齐混音并转为交错双声道 PCM16。
pub fn mix_to_pcm16(sys: &[f32], mic: &[f32], out: &mut Vec<i16>) {
    let len = sys.len().max(mic.len());
    out.clear();
    out.reserve(len);
    for i in 0..len {
        let s = sys.get(i).copied().unwrap_or(0.0);
        let m = mic.get(i).copied().unwrap_or(0.0);
        let mixed = soft_clip(s + m);
        out.push((mixed * 32767.0).round().clamp(-32768.0, 32767.0) as i16);
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct AudioChunk {
    pub pcm16: Vec<i16>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

#[cfg(windows)]
pub mod win_audio {
    use super::*;
    use crate::{
        app::tray,
        core::{config::RecordAudio, win::*},
        tools::record::{
            capture::{CaptureControl, CapturedFrame},
            session::{qpc_now, Timeline},
            windows::{AudioCaps, NOTIFY_AUDIO_DEGRADED},
        },
    };
    use std::{
        ffi::c_void,
        sync::{atomic::Ordering, Arc, Condvar, Mutex},
        thread::{self, JoinHandle},
        time::Duration,
    };
    use windows_sys::core::GUID;
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    const CLSID_MM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
    const IID_IMM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
    const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);
    const IID_IAUDIO_CAPTURE_CLIENT: GUID =
        GUID::from_u128(0xc8adbd64_e71e_48a0_a4de_185c395cd317);
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
        GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    const KSDATAFORMAT_SUBTYPE_PCM: GUID =
        GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

    const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
    const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
    const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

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

    #[repr(C, packed(1))]
    struct WaveFormatExtensible {
        format: WaveFormatEx,
        valid_bits_per_sample: u16,
        channel_mask: u32,
        sub_format: GUID,
    }

    #[repr(C)]
    struct IUnknownVtbl {
        _qi: usize,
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
        _get_buffer_size: usize,
        _get_stream_latency: usize,
        _get_current_padding: usize,
        _is_format_supported: usize,
        get_mix_format: unsafe extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> i32,
        _get_device_period: usize,
        start: unsafe extern "system" fn(*mut c_void) -> i32,
        stop: unsafe extern "system" fn(*mut c_void) -> i32,
        _reset: usize,
        _set_event_handle: usize,
        get_service:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IAudioCaptureClientVtbl {
        base: IUnknownVtbl,
        get_buffer: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut u8,
            *mut u32,
            *mut u32,
            *mut u64,
            *mut u64,
        ) -> i32,
        release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> i32,
        get_next_packet_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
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

    /// 探测当前系统默认渲染（系统声）和采集（麦克风）端点是否可用。
    pub unsafe fn probe_devices() -> AudioCaps {
        let mut caps = AudioCaps::default();
        let co_hr = CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32);
        let need_uninit = co_hr >= 0;
        let Ok(enum_obj) = create_enumerator() else {
            if need_uninit {
                CoUninitialize();
            }
            return caps;
        };
        let ev = enum_obj.vtbl::<IMMDeviceEnumeratorVtbl>();
        let mut dev = null_mut();
        if (ev.get_default_audio_endpoint)(enum_obj.0, 0, 0, &mut dev) >= 0 && !dev.is_null() {
            caps.has_system = true;
            drop(ComPtr(dev));
        }
        let mut mic = null_mut();
        if (ev.get_default_audio_endpoint)(enum_obj.0, 1, 0, &mut mic) >= 0 && !mic.is_null() {
            caps.has_mic = true;
            drop(ComPtr(mic));
        }
        drop(enum_obj);
        if need_uninit {
            CoUninitialize();
        }
        caps
    }

    unsafe fn create_enumerator() -> Result<ComPtr> {
        let mut raw = null_mut();
        let hr = CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut raw,
        );
        if hr < 0 || raw.is_null() {
            return Err(format!("无法创建音频设备枚举器（0x{:08X}）。", hr as u32));
        }
        Ok(ComPtr(raw))
    }

    struct CaptureStream {
        client: ComPtr,
        capture: ComPtr,
        channels: usize,
        sample_rate: u32,
        fmt: SampleFormat,
        resampler: LinearResampler,
        fifo: VecDeque<f32>,
        total_src_frames: u64,
        scratch: Vec<f32>,
        active: bool,
    }

    impl CaptureStream {
        unsafe fn open(enum_obj: &ComPtr, loopback: bool) -> Result<Self> {
            let ev = enum_obj.vtbl::<IMMDeviceEnumeratorVtbl>();
            let mut dev_raw = null_mut();
            let flow = if loopback { 0 } else { 1 };
            let hr = (ev.get_default_audio_endpoint)(enum_obj.0, flow, 0, &mut dev_raw);
            if hr < 0 || dev_raw.is_null() {
                return Err(if loopback {
                    "找不到默认系统播放设备。"
                } else {
                    "找不到默认麦克风设备。"
                }
                .into());
            }
            let dev = ComPtr(dev_raw);
            let dv = dev.vtbl::<IMMDeviceVtbl>();
            let mut client_raw = null_mut();
            let hr = (dv.activate)(dev.0, &IID_IAUDIO_CLIENT, CLSCTX_ALL, null(), &mut client_raw);
            if hr < 0 || client_raw.is_null() {
                return Err("无法激活 WASAPI AudioClient。".into());
            }
            let client = ComPtr(client_raw);
            let cv = client.vtbl::<IAudioClientVtbl>();

            let mut wfx_ptr = null_mut();
            let hr = (cv.get_mix_format)(client.0, &mut wfx_ptr);
            if hr < 0 || wfx_ptr.is_null() {
                return Err("无法读取音频设备混音格式。".into());
            }
            let (channels, sample_rate, fmt) = parse_mix_format(wfx_ptr);
            let flags = if loopback {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            } else {
                0
            };
            let hr = (cv.initialize)(
                client.0,
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_000_000, // 100ms 共享缓冲
                0,
                wfx_ptr,
                null(),
            );
            CoTaskMemFree(wfx_ptr.cast());
            if hr < 0 {
                return Err(format!("初始化 WASAPI 采集失败（0x{:08X}）。", hr as u32));
            }

            let mut cap_raw = null_mut();
            let hr = (cv.get_service)(client.0, &IID_IAUDIO_CAPTURE_CLIENT, &mut cap_raw);
            if hr < 0 || cap_raw.is_null() {
                return Err("无法获取 IAudioCaptureClient 服务。".into());
            }
            let capture = ComPtr(cap_raw);
            if (cv.start)(client.0) < 0 {
                return Err("启动 WASAPI 音频流失败。".into());
            }

            Ok(Self {
                client,
                capture,
                channels,
                sample_rate,
                fmt,
                resampler: LinearResampler::new(sample_rate),
                fifo: VecDeque::with_capacity(TARGET_SAMPLE_RATE as usize),
                total_src_frames: 0,
                scratch: Vec::with_capacity(4096),
                active: true,
            })
        }

        unsafe fn drain(&mut self, discard: bool, drift_ratio: f64) -> bool {
            if !self.active {
                return false;
            }
            let cap_v = self.capture.vtbl::<IAudioCaptureClientVtbl>();
            loop {
                let mut pkt_frames = 0u32;
                if (cap_v.get_next_packet_size)(self.capture.0, &mut pkt_frames) < 0 {
                    self.active = false;
                    return true;
                }
                if pkt_frames == 0 {
                    break;
                }
                let mut data = null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let hr = (cap_v.get_buffer)(
                    self.capture.0,
                    &mut data,
                    &mut frames,
                    &mut flags,
                    null_mut(),
                    null_mut(),
                );
                if hr < 0 {
                    self.active = false;
                    return true;
                }
                if !discard && frames > 0 {
                    let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data.is_null();
                    let bps = match self.fmt {
                        SampleFormat::F32 | SampleFormat::I32 => 4,
                        SampleFormat::I16 => 2,
                        SampleFormat::I24 => 3,
                    };
                    let slice = if silent {
                        &[]
                    } else {
                        std::slice::from_raw_parts(
                            data,
                            frames as usize * self.channels * bps,
                        )
                    };
                    decode_to_stereo_f32(
                        slice,
                        frames as usize,
                        self.channels,
                        self.fmt,
                        silent,
                        &mut self.scratch,
                    );
                    self.total_src_frames += u64::from(frames);
                    self.resampler
                        .push_and_resample(&self.scratch, drift_ratio, &mut self.fifo);
                }
                let _ = (cap_v.release_buffer)(self.capture.0, frames);
            }
            // 避免极端阻塞后缓存累积过多延迟：最多保留 150ms 队列
            let max_samples = (TARGET_SAMPLE_RATE as usize * TARGET_CHANNELS * 150) / 1000;
            if self.fifo.len() > max_samples {
                let drop_n = self.fifo.len() - max_samples;
                self.fifo.drain(..drop_n);
            }
            false
        }

        fn pop_chunk(&mut self, out: &mut [f32; CHUNK_FRAMES * TARGET_CHANNELS]) {
            let need = out.len();
            let avail = self.fifo.len().min(need);
            for (i, v) in self.fifo.drain(..avail).enumerate() {
                out[i] = v;
            }
            out[avail..].fill(0.0);
        }
    }

    impl Drop for CaptureStream {
        fn drop(&mut self) {
            unsafe {
                let cv = self.client.vtbl::<IAudioClientVtbl>();
                let _ = (cv.stop)(self.client.0);
            }
        }
    }

    unsafe fn parse_mix_format(ptr: *const WaveFormatEx) -> (usize, u32, SampleFormat) {
        let wfx = &*ptr;
        let channels = usize::from(wfx.n_channels.max(1));
        let rate = wfx.n_samples_per_sec.max(8000);
        let bits = wfx.w_bits_per_sample;
        let tag = wfx.w_format_tag;
        let fmt = if tag == WAVE_FORMAT_IEEE_FLOAT {
            SampleFormat::F32
        } else if tag == WAVE_FORMAT_PCM {
            match bits {
                16 => SampleFormat::I16,
                24 => SampleFormat::I24,
                32 => SampleFormat::I32,
                _ => SampleFormat::I16,
            }
        } else if tag == WAVE_FORMAT_EXTENSIBLE && wfx.cb_size >= 22 {
            let ext = &*(ptr.cast::<WaveFormatExtensible>());
            let sub_format = std::ptr::addr_of!(ext.sub_format).read_unaligned();
            let guid_eq = |a: GUID, b: GUID| {
                a.data1 == b.data1
                    && a.data2 == b.data2
                    && a.data3 == b.data3
                    && a.data4 == b.data4
            };
            if guid_eq(sub_format, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT) {
                SampleFormat::F32
            } else if guid_eq(sub_format, KSDATAFORMAT_SUBTYPE_PCM) {
                match bits {
                    16 => SampleFormat::I16,
                    24 => SampleFormat::I24,
                    32 => SampleFormat::I32,
                    _ => SampleFormat::I16,
                }
            } else {
                SampleFormat::F32
            }
        } else {
            SampleFormat::F32
        };
        (channels, rate, fmt)
    }

    /// 供 MP4 编码线程统一消费音视频队列（按时间戳交错出队）。
    pub enum Mp4Item {
        Video(CapturedFrame),
        Audio(AudioChunk),
    }

    pub struct Mp4MuxQueue {
        inner: Mutex<MuxInner>,
        cv: Condvar,
    }

    struct MuxInner {
        video: VecDeque<CapturedFrame>,
        audio: VecDeque<AudioChunk>,
        pool: Vec<Vec<u8>>,
        frame_bytes: usize,
        video_closed: bool,
        audio_closed: bool,
    }

    impl Mp4MuxQueue {
        pub fn new(frame_bytes: usize, has_audio: bool) -> Self {
            Self {
                inner: Mutex::new(MuxInner {
                    video: VecDeque::with_capacity(4),
                    audio: VecDeque::with_capacity(32),
                    pool: Vec::with_capacity(6),
                    frame_bytes,
                    video_closed: false,
                    audio_closed: !has_audio,
                }),
                cv: Condvar::new(),
            }
        }

        pub fn acquire_video_buf(&self) -> Vec<u8> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(mut buf) = inner.pool.pop() {
                buf.resize(inner.frame_bytes, 0);
                buf
            } else {
                vec![0u8; inner.frame_bytes]
            }
        }

        pub fn recycle_video_buf(&self, buf: Vec<u8>) {
            let mut inner = self.inner.lock().unwrap();
            if inner.pool.len() < 6 && buf.len() == inner.frame_bytes {
                inner.pool.push(buf);
            }
        }

        pub fn push_video(&self, frame: CapturedFrame) {
            let mut inner = self.inner.lock().unwrap();
            if inner.video_closed {
                return;
            }
            while inner.video.len() >= 4 {
                if let Some(dropped) = inner.video.pop_front() {
                    if inner.pool.len() < 6 {
                        inner.pool.push(dropped.bgra);
                    }
                }
            }
            inner.video.push_back(frame);
            self.cv.notify_one();
        }

        pub fn push_audio(&self, chunk: AudioChunk) {
            let mut inner = self.inner.lock().unwrap();
            if inner.audio_closed {
                return;
            }
            while inner.audio.len() >= 50 {
                inner.audio.pop_front();
            }
            inner.audio.push_back(chunk);
            self.cv.notify_one();
        }

        pub fn close_video(&self) {
            let mut inner = self.inner.lock().unwrap();
            inner.video_closed = true;
            self.cv.notify_all();
        }

        pub fn close_audio(&self) {
            let mut inner = self.inner.lock().unwrap();
            inner.audio_closed = true;
            self.cv.notify_all();
        }

        pub fn pop(&self) -> Option<Mp4Item> {
            let mut inner = self.inner.lock().unwrap();
            loop {
                match (inner.video.front(), inner.audio.front()) {
                    (Some(v), Some(a)) => {
                        if v.pts_100ns <= a.pts_100ns {
                            return Some(Mp4Item::Video(inner.video.pop_front().unwrap()));
                        } else {
                            return Some(Mp4Item::Audio(inner.audio.pop_front().unwrap()));
                        }
                    }
                    (Some(_), None) if inner.audio_closed || inner.video.len() >= 2 => {
                        return Some(Mp4Item::Video(inner.video.pop_front().unwrap()));
                    }
                    (None, Some(_)) if inner.video_closed || inner.audio.len() >= 4 => {
                        return Some(Mp4Item::Audio(inner.audio.pop_front().unwrap()));
                    }
                    (Some(_), None) if !inner.audio_closed => {}
                    (None, Some(_)) if !inner.video_closed => {}
                    (None, None) if inner.video_closed && inner.audio_closed => return None,
                    _ => {}
                }
                inner = self.cv.wait(inner).unwrap();
            }
        }
    }

    pub struct AudioThread {
        handle: Option<JoinHandle<()>>,
    }

    impl AudioThread {
        pub fn spawn(
            tray: HWND,
            mode: RecordAudio,
            timeline: Arc<Mutex<Timeline>>,
            control: Arc<CaptureControl>,
            muted: Arc<std::sync::atomic::AtomicBool>,
            mux: Arc<Mp4MuxQueue>,
        ) -> Result<Self> {
            let tray_addr = tray as usize;
            let handle = thread::Builder::new()
                .name("keymint-rec-audio".into())
                .spawn(move || unsafe {
                    struct CloseAudio(Arc<Mp4MuxQueue>);
                    impl Drop for CloseAudio {
                        fn drop(&mut self) {
                            self.0.close_audio();
                        }
                    }
                    let _close = CloseAudio(mux.clone());

                    let co_hr = CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32);
                    struct ComUninit(bool);
                    impl Drop for ComUninit {
                        fn drop(&mut self) {
                            if self.0 {
                                unsafe {
                                    CoUninitialize();
                                }
                            }
                        }
                    }
                    let _com = ComUninit(co_hr >= 0);

                    let enum_obj = match create_enumerator() {
                        Ok(e) => e,
                        Err(_) => {
                            PostMessageW(
                                tray_addr as HWND,
                                tray::RECORD_NOTIFY,
                                NOTIFY_AUDIO_DEGRADED,
                                0,
                            );
                            return;
                        }
                    };

                    let want_sys = matches!(mode, RecordAudio::System | RecordAudio::Both);
                    let want_mic = matches!(mode, RecordAudio::Mic | RecordAudio::Both);
                    let mut sys = if want_sys {
                        CaptureStream::open(&enum_obj, true).ok()
                    } else {
                        None
                    };
                    let mut mic = if want_mic {
                        CaptureStream::open(&enum_obj, false).ok()
                    } else {
                        None
                    };
                    if (want_sys && sys.is_none()) || (want_mic && mic.is_none()) {
                        PostMessageW(
                            tray_addr as HWND,
                            tray::RECORD_NOTIFY,
                            NOTIFY_AUDIO_DEGRADED,
                            0,
                        );
                    }

                    let mut emitted_pts = 0i64;
                    let mut was_paused = false;
                    let mut sys_buf = [0.0f32; CHUNK_FRAMES * TARGET_CHANNELS];
                    let mut mic_buf = [0.0f32; CHUNK_FRAMES * TARGET_CHANNELS];
                    let mut degraded_notified = false;

                    while !control.stop.load(Ordering::Acquire) {
                        let paused = control.paused.load(Ordering::Acquire);
                        if paused {
                            if !was_paused {
                                if let Some(s) = sys.as_mut() {
                                    s.resampler.reset();
                                    s.fifo.clear();
                                }
                                if let Some(m) = mic.as_mut() {
                                    m.resampler.reset();
                                    m.fifo.clear();
                                }
                                was_paused = true;
                            }
                            if let Some(s) = sys.as_mut() {
                                s.drain(true, 1.0);
                            }
                            if let Some(m) = mic.as_mut() {
                                m.drain(true, 1.0);
                            }
                            thread::sleep(Duration::from_millis(15));
                            continue;
                        }
                        if was_paused {
                            was_paused = false;
                            if let Some(s) = sys.as_mut() {
                                s.drain(true, 1.0);
                            }
                            if let Some(m) = mic.as_mut() {
                                m.drain(true, 1.0);
                            }
                        }

                        let now_pts = timeline.lock().unwrap().effective_100ns(qpc_now());
                        let drift_for = |stream: &CaptureStream| -> f64 {
                            if now_pts > 5_000_000 && stream.total_src_frames > 0 {
                                let expected =
                                    (now_pts as f64 / 10_000_000.0) * f64::from(stream.sample_rate);
                                (expected / stream.total_src_frames as f64).clamp(0.995, 1.005)
                            } else {
                                1.0
                            }
                        };

                        let mut lost = false;
                        if let Some(s) = sys.as_mut() {
                            let d = drift_for(s);
                            if s.drain(false, d) {
                                lost = true;
                            }
                        }
                        if let Some(m) = mic.as_mut() {
                            let d = drift_for(m);
                            if m.drain(false, d) {
                                lost = true;
                            }
                        }
                        if lost && !degraded_notified {
                            degraded_notified = true;
                            PostMessageW(
                                tray_addr as HWND,
                                tray::RECORD_NOTIFY,
                                NOTIFY_AUDIO_DEGRADED,
                                0,
                            );
                        }

                        // 按 20ms 时间步推进（Loopback 静音无包时自动补零静音帧，绝不阻塞或漂移）
                        while now_pts >= emitted_pts + CHUNK_DURATION_100NS
                            && !control.stop.load(Ordering::Acquire)
                        {
                            if muted.load(Ordering::Acquire) {
                                if let Some(s) = sys.as_mut() {
                                    s.pop_chunk(&mut sys_buf);
                                }
                                if let Some(m) = mic.as_mut() {
                                    m.pop_chunk(&mut mic_buf);
                                }
                                mux.push_audio(AudioChunk {
                                    pcm16: vec![0i16; CHUNK_FRAMES * TARGET_CHANNELS],
                                    pts_100ns: emitted_pts,
                                    duration_100ns: CHUNK_DURATION_100NS,
                                });
                            } else {
                                if let Some(s) = sys.as_mut() {
                                    s.pop_chunk(&mut sys_buf);
                                } else {
                                    sys_buf.fill(0.0);
                                }
                                if let Some(m) = mic.as_mut() {
                                    m.pop_chunk(&mut mic_buf);
                                } else {
                                    mic_buf.fill(0.0);
                                }
                                let mut pcm16 = Vec::with_capacity(CHUNK_FRAMES * TARGET_CHANNELS);
                                mix_to_pcm16(&sys_buf, &mic_buf, &mut pcm16);
                                mux.push_audio(AudioChunk {
                                    pcm16,
                                    pts_100ns: emitted_pts,
                                    duration_100ns: CHUNK_DURATION_100NS,
                                });
                            }
                            emitted_pts += CHUNK_DURATION_100NS;
                        }

                        thread::sleep(Duration::from_millis(8));
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(Self {
                handle: Some(handle),
            })
        }

        pub fn join(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_mono_i16_i24_i32_and_multichannel_f32_to_stereo() {
        let mut out = Vec::new();
        let raw_i16: Vec<u8> = [16384i16, -16384i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        decode_to_stereo_f32(&raw_i16, 2, 1, SampleFormat::I16, false, &mut out);
        assert_eq!(out.len(), 4);
        assert!((out[0] - 0.5).abs() < 1e-3);
        assert!((out[1] - 0.5).abs() < 1e-3);
        assert!((out[2] + 0.5).abs() < 1e-3);

        // 24-bit signed 0x400000 = 0.5
        decode_to_stereo_f32(&[0x00, 0x00, 0x40], 1, 1, SampleFormat::I24, false, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-3);

        // 32-bit signed i32::MAX / 2 ~ 0.5
        let raw_i32 = (i32::MAX / 2).to_le_bytes();
        decode_to_stereo_f32(&raw_i32, 1, 1, SampleFormat::I32, false, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-3);

        decode_to_stereo_f32(&[], 3, 2, SampleFormat::F32, true, &mut out);
        assert_eq!(out, vec![0.0; 6]);
    }

    #[test]
    fn resampler_upsamples_44100_to_48000_smoothly() {
        let mut resampler = LinearResampler::new(44_100);
        let input: Vec<f32> = (0..4410)
            .flat_map(|i| {
                let v = (i as f32 * 0.02).sin() * 0.5;
                [v, -v]
            })
            .collect();
        let mut fifo = VecDeque::new();
        resampler.push_and_resample(&input, 1.0, &mut fifo);
        let frames = fifo.len() / 2;
        // 0.1s @ 44.1kHz -> ~4800 frames @ 48kHz
        assert!((4780..=4820).contains(&frames), "frames={frames}");
        resampler.reset();
        fifo.clear();
        resampler.push_and_resample(&input[..200], 1.0, &mut fifo);
        assert!(!fifo.is_empty());
    }

    #[test]
    fn soft_clip_and_mix_prevent_overflow_and_preserve_linear_range() {
        assert!((soft_clip(0.5) - 0.5).abs() < 1e-6);
        assert!(soft_clip(2.0) <= 1.0 && soft_clip(2.0) > 0.95);
        assert!(soft_clip(-2.0) >= -1.0 && soft_clip(-2.0) < -0.95);

        let sys = [0.8f32, -0.8, 0.25, -0.25];
        let mic = [0.8f32, -0.8, 0.25, -0.25];
        let mut pcm = Vec::new();
        mix_to_pcm16(&sys, &mic, &mut pcm);
        assert_eq!(pcm.len(), 4);
        assert!(pcm[0] > 30000);
        assert!(pcm[1] < -30000);
        assert!((pcm[2] - 16384).abs() <= 2);
    }
}
