//! 独立 GDI 区域抓帧线程、指针/点击波纹合成器、快速双线性缩放与有界帧队列。
//! 作者：yangyang

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
};

#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub bgra: Vec<u8>,
    pub pts_100ns: i64,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub struct ClickEvent {
    pub screen_x: i32,
    pub screen_y: i32,
    pub qpc: u64,
}

/// 在 top-down BGRA 缓冲区上合成云母青点击波纹（半径 8→22px，320ms，alpha 0.45→0），严格裁切在缓冲区内。
pub fn render_click_ripple(
    bgra: &mut [u8],
    stride_px: usize,
    w: i32,
    h: i32,
    cx: i32,
    cy: i32,
    progress: f32,
) {
    if progress < 0.0 || progress > 1.0 || w <= 0 || h <= 0 {
        return;
    }
    let radius = 8.0 + 14.0 * progress;
    let ring_alpha = 0.45 * (1.0 - progress);
    let fill_alpha = 0.14 * (1.0 - progress);
    let max_r = (radius + 2.5).ceil() as i32;
    let x0 = (cx - max_r).max(0);
    let x1 = (cx + max_r + 1).min(w);
    let y0 = (cy - max_r).max(0);
    let y1 = (cy + max_r + 1).min(h);
    // 云母青 #2A8C85（BGRA 顺序：B=0x85, G=0x8C, R=0x2A）
    let (sb, sg, sr) = (0x85u32, 0x8Cu32, 0x2Au32);

    for y in y0..y1 {
        let dy = y as f32 + 0.5 - cy as f32;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - cx as f32;
            let dist = dx.hypot(dy);
            let ring_cov = (1.2 - (dist - radius).abs()).clamp(0.0, 1.0);
            let fill_cov = if dist < radius {
                (radius - dist).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let alpha = (ring_cov * ring_alpha + fill_cov * fill_alpha).clamp(0.0, 1.0);
            if alpha <= 0.004 {
                continue;
            }
            let a = (alpha * 255.0).round() as u32;
            let off = (y as usize * stride_px + x as usize) * 4;
            bgra[off] = ((u32::from(bgra[off]) * (255 - a) + sb * a + 127) / 255) as u8;
            bgra[off + 1] = ((u32::from(bgra[off + 1]) * (255 - a) + sg * a + 127) / 255) as u8;
            bgra[off + 2] = ((u32::from(bgra[off + 2]) * (255 - a) + sr * a + 127) / 255) as u8;
        }
    }
}

/// 在光标热点周围绘制半透白色高亮环（直径 22px、2px 白 60%），严格裁切在缓冲区内。
pub fn render_cursor_halo(bgra: &mut [u8], stride_px: usize, w: i32, h: i32, cx: i32, cy: i32) {
    let radius = 10.0f32;
    let max_r = 13i32;
    let x0 = (cx - max_r).max(0);
    let x1 = (cx + max_r + 1).min(w);
    let y0 = (cy - max_r).max(0);
    let y1 = (cy + max_r + 1).min(h);
    for y in y0..y1 {
        let dy = y as f32 + 0.5 - cy as f32;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - cx as f32;
            let dist = dx.hypot(dy);
            let cov = (1.1 - (dist - radius).abs()).clamp(0.0, 1.0);
            let a = (cov * 0.60 * 255.0).round() as u32;
            if a == 0 {
                continue;
            }
            let off = (y as usize * stride_px + x as usize) * 4;
            for ch in 0..3 {
                bgra[off + ch] = ((u32::from(bgra[off + ch]) * (255 - a) + 255 * a + 127) / 255) as u8;
            }
        }
    }
}

/// 快速定点双线性缩放 top-down BGRA 图像（16.16 定点运算，零额外分配）。
pub fn scale_bgra(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    if sw == dw && sh == dh {
        dst[..sw * sh * 4].copy_from_slice(&src[..sw * sh * 4]);
        return;
    }
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    let max_sx = (sw - 1) as u32;
    let max_sy = (sh - 1) as u32;
    let x_step = (((sw as u64) << 16) / dw as u64) as u32;
    let y_step = (((sh as u64) << 16) / dh as u64) as u32;

    for dy in 0..dh {
        let fy = (dy as u32 * y_step) + (y_step >> 1);
        let sy0 = (fy >> 16).min(max_sy) as usize;
        let sy1 = (sy0 + 1).min(sh - 1);
        let wy = ((fy & 0xFFFF) >> 8) as u32;
        let iwy = 256 - wy;
        let row0 = sy0 * sw * 4;
        let row1 = sy1 * sw * 4;
        let drow = dy * dw * 4;

        for dx in 0..dw {
            let fx = (dx as u32 * x_step) + (x_step >> 1);
            let sx0 = (fx >> 16).min(max_sx) as usize;
            let sx1 = (sx0 + 1).min(sw - 1);
            let wx = ((fx & 0xFFFF) >> 8) as u32;
            let iwx = 256 - wx;

            let p00 = row0 + sx0 * 4;
            let p10 = row0 + sx1 * 4;
            let p01 = row1 + sx0 * 4;
            let p11 = row1 + sx1 * 4;
            let doff = drow + dx * 4;

            let w00 = iwx * iwy;
            let w10 = wx * iwy;
            let w01 = iwx * wy;
            let w11 = wx * wy;

            for c in 0..3 {
                let v = u32::from(src[p00 + c]) * w00
                    + u32::from(src[p10 + c]) * w10
                    + u32::from(src[p01 + c]) * w01
                    + u32::from(src[p11 + c]) * w11
                    + 32768;
                dst[doff + c] = (v >> 16) as u8;
            }
            dst[doff + 3] = 255;
        }
    }
}

/// 有界帧队列（容量 4）：背压时丢弃最旧未编码帧并回收内存缓冲，始终保留携带真实时间戳的最新帧。
pub struct BoundedFrameQueue {
    state: Mutex<QueueInner>,
    cv: Condvar,
    cap: usize,
}

struct QueueInner {
    frames: VecDeque<CapturedFrame>,
    pool: Vec<Vec<u8>>,
    closed: bool,
    frame_bytes: usize,
}

impl BoundedFrameQueue {
    pub fn new(cap: usize, frame_bytes: usize) -> Self {
        Self {
            state: Mutex::new(QueueInner {
                frames: VecDeque::with_capacity(cap),
                pool: Vec::with_capacity(cap + 1),
                closed: false,
                frame_bytes,
            }),
            cv: Condvar::new(),
            cap: cap.max(1),
        }
    }

    pub fn acquire_buffer(&self) -> Vec<u8> {
        let mut inner = self.state.lock().unwrap();
        if let Some(mut buf) = inner.pool.pop() {
            buf.resize(inner.frame_bytes, 0);
            buf
        } else {
            vec![0u8; inner.frame_bytes]
        }
    }

    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        let mut inner = self.state.lock().unwrap();
        if inner.pool.len() < self.cap + 2 && buf.len() == inner.frame_bytes {
            inner.pool.push(buf);
        }
    }

    pub fn push(&self, frame: CapturedFrame) {
        let mut inner = self.state.lock().unwrap();
        if inner.closed {
            return;
        }
        while inner.frames.len() >= self.cap {
            if let Some(dropped) = inner.frames.pop_front() {
                if inner.pool.len() < self.cap + 2 {
                    inner.pool.push(dropped.bgra);
                }
            }
        }
        inner.frames.push_back(frame);
        self.cv.notify_one();
    }

    pub fn pop(&self) -> Option<CapturedFrame> {
        let mut inner = self.state.lock().unwrap();
        loop {
            if let Some(frame) = inner.frames.pop_front() {
                return Some(frame);
            }
            if inner.closed {
                return None;
            }
            inner = self.cv.wait(inner).unwrap();
        }
    }

    pub fn close(&self) {
        let mut inner = self.state.lock().unwrap();
        inner.closed = true;
        self.cv.notify_all();
    }
}

pub struct CaptureControl {
    pub paused: AtomicBool,
    pub stop: AtomicBool,
    pub abort: AtomicBool,
    pause_lock: Mutex<()>,
    pause_cv: Condvar,
}

impl CaptureControl {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            abort: AtomicBool::new(false),
            pause_lock: Mutex::new(()),
            pause_cv: Condvar::new(),
        }
    }

    pub fn set_paused(&self, paused: bool) {
        let _guard = self.pause_lock.lock().unwrap();
        self.paused.store(paused, Ordering::Release);
        self.pause_cv.notify_all();
    }

    pub fn signal_stop(&self, abort: bool) {
        let _guard = self.pause_lock.lock().unwrap();
        if abort {
            self.abort.store(true, Ordering::Release);
        }
        self.stop.store(true, Ordering::Release);
        self.pause_cv.notify_all();
    }

    pub fn wait_while_paused(&self) -> bool {
        self.wait_before_sleep(|| {})
    }

    fn wait_before_sleep(&self, mut before_wait: impl FnMut()) -> bool {
        if !self.paused.load(Ordering::Acquire) {
            return !self.stop.load(Ordering::Acquire);
        }
        let mut guard = self.pause_lock.lock().unwrap();
        while self.paused.load(Ordering::Acquire) && !self.stop.load(Ordering::Acquire) {
            before_wait();
            guard = self.pause_cv.wait(guard).unwrap();
        }
        !self.stop.load(Ordering::Acquire)
    }
}

pub(super) struct StartedRecording<Q, U> {
    pub capture: JoinHandle<Result<(), String>>,
    pub audio: Option<JoinHandle<()>>,
    pub encoder: JoinHandle<()>,
    pub control: Arc<CaptureControl>,
    pub queue: Q,
    pub ui: U,
}

pub(super) struct StartupGuard<Q, U> {
    queue: Option<Q>,
    close_queue: fn(&Q),
    control: Arc<CaptureControl>,
    pub capture: Option<JoinHandle<Result<(), String>>>,
    pub audio: Option<JoinHandle<()>>,
    pub encoder: Option<JoinHandle<()>>,
    pub ui: Option<U>,
}

impl<Q, U> StartupGuard<Q, U> {
    pub fn new(queue: Q, close_queue: fn(&Q), control: Arc<CaptureControl>, ui: U) -> Self {
        Self {
            queue: Some(queue),
            close_queue,
            control,
            capture: None,
            audio: None,
            encoder: None,
            ui: Some(ui),
        }
    }

    pub fn disarm(mut self) -> StartedRecording<Q, U> {
        StartedRecording {
            capture: self.capture.take().expect("capture started"),
            audio: self.audio.take(),
            encoder: self.encoder.take().expect("encoder started"),
            control: self.control.clone(),
            ui: self.ui.take().expect("startup UI"),
            queue: self.queue.take().expect("startup queue"),
        }
    }
}

impl<Q, U> Drop for StartupGuard<Q, U> {
    fn drop(&mut self) {
        let Some(queue) = self.queue.take() else {
            return;
        };
        self.control.signal_stop(true);
        (self.close_queue)(&queue);
        drop(queue);
        if let Some(capture) = self.capture.take() {
            if let Err(error) = join_capture(capture) {
                eprintln!("{error}");
            }
        }
        if let Some(audio) = self.audio.take() {
            if audio.join().is_err() {
                eprintln!("录屏音频线程异常退出。");
            }
        }
        if let Some(encoder) = self.encoder.take() {
            if encoder.join().is_err() {
                eprintln!("录屏编码线程异常退出。");
            }
        }
        drop(self.ui.take());
    }
}

/// 计算下一帧抓帧目标 QPC，避免单帧偏慢时连续零休眠调用 BitBlt 拖垮 DWM 与鼠标响应。
/// 正常耗时仍按原 `next_tick + interval_ticks` 节拍保持稳定帧率；
/// 若本帧结束时距下一拍不足 `interval / 4`，则至少留出四分之一帧间隔的喘息窗口；
/// 若已落后超过一帧，则从当前时刻重新排程，防止卡顿后爆发补抓。
pub fn next_capture_tick(next_tick: u64, after: u64, interval_ticks: u64) -> u64 {
    let interval = interval_ticks.max(1);
    let scheduled = next_tick.saturating_add(interval);
    if after > scheduled.saturating_add(interval) {
        after.saturating_add(interval)
    } else {
        scheduled.max(after.saturating_add(interval / 4))
    }
}

pub(super) fn join_capture(handle: JoinHandle<Result<(), String>>) -> Result<(), String> {
    handle
        .join()
        .unwrap_or_else(|_| Err("录屏抓帧线程异常退出。".into()))
}

#[cfg(windows)]
pub mod win_capture {
    use super::*;
    use crate::{
        core::{
            gfx::Surface,
            win::*,
        },
        tools::record::{
            audio::win_audio::Mp4MuxQueue,
            session::{qpc_freq, qpc_now, Rect, Timeline},
        },
    };
    use std::{
        sync::mpsc,
        thread::{self, JoinHandle},
        time::Duration,
    };
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
    };

    const RI_MOUSE_LEFT_BUTTON_DOWN: u32 = 0x0001;
    const RI_MOUSE_RIGHT_BUTTON_DOWN: u32 = 0x0004;

    const RAW_CLASS: &str = "KeyMint.RecordRawMouse";

    struct RawMouseListener {
        hwnd: HWND,
        thread: Option<JoinHandle<()>>,
        clicks: Arc<Mutex<VecDeque<ClickEvent>>>,
    }

    impl RawMouseListener {
        unsafe fn start() -> Result<Self> {
            let clicks = Arc::new(Mutex::new(VecDeque::with_capacity(32)));
            let clicks_bg = clicks.clone();
            let (tx, rx) = mpsc::sync_channel::<Result<isize>>(0);

            let thread = thread::Builder::new()
                .name("keymint-rec-mouse".into())
                .spawn(move || unsafe {
                    if let Err(err) = crate::ui::shell::register(RAW_CLASS, Some(raw_proc)) {
                        let _ = tx.send(Err(err));
                        return;
                    }
                    let boxed = Box::into_raw(Box::new(clicks_bg));
                    let hwnd = CreateWindowExW(
                        0,
                        wide(RAW_CLASS).as_ptr(),
                        null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        null_mut(),
                        GetModuleHandleW(null()),
                        boxed.cast(),
                    );
                    if hwnd.is_null() {
                        drop(Box::from_raw(boxed));
                        let _ = tx.send(Err("无法创建鼠标监听窗口。".into()));
                        return;
                    }
                    let rid = RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x02,
                        dwFlags: RIDEV_INPUTSINK,
                        hwndTarget: hwnd,
                    };
                    if RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
                        DestroyWindow(hwnd);
                        let _ = tx.send(Err("无法注册全局鼠标波纹监听。".into()));
                        return;
                    }
                    let _ = tx.send(Ok(hwnd as isize));

                    let mut msg: MSG = zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let remove = RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x02,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: null_mut(),
                    };
                    RegisterRawInputDevices(&remove, 1, size_of::<RAWINPUTDEVICE>() as u32);
                })
                .map_err(|e| e.to_string())?;

            let hwnd = rx.recv().map_err(|_| "鼠标监听线程启动失败。")?? as HWND;
            Ok(Self {
                hwnd,
                thread: Some(thread),
                clicks,
            })
        }

        fn snapshot_and_prune(&self, now_qpc: u64, max_age_ticks: u64) -> Vec<ClickEvent> {
            let mut list = self.clicks.lock().unwrap();
            while list
                .front()
                .is_some_and(|c| now_qpc.saturating_sub(c.qpc) > max_age_ticks)
            {
                list.pop_front();
            }
            list.iter().copied().collect()
        }
    }

    impl Drop for RawMouseListener {
        fn drop(&mut self) {
            unsafe {
                if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 {
                    PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
                }
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    unsafe extern "system" fn raw_proc(
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            let cs = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Arc<Mutex<VecDeque<ClickEvent>>>;
        match msg {
            WM_INPUT if !ptr.is_null() => {
                let mut size = 0u32;
                let hraw = l as HRAWINPUT;
                GetRawInputData(
                    hraw,
                    RID_INPUT,
                    null_mut(),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                );
                if size > 0 && size <= 1024 {
                    let mut buf = [0u8; 1024];
                    if GetRawInputData(
                        hraw,
                        RID_INPUT,
                        buf.as_mut_ptr().cast(),
                        &mut size,
                        size_of::<RAWINPUTHEADER>() as u32,
                    ) == size
                    {
                        let raw = &*(buf.as_ptr().cast::<RAWINPUT>());
                        if raw.header.dwType == RIM_TYPEMOUSE {
                            let flags = raw.data.mouse.Anonymous.Anonymous.usButtonFlags;
                            if flags as u32
                                & (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_RIGHT_BUTTON_DOWN)
                                != 0
                            {
                                let mut pt = zeroed();
                                GetCursorPos(&mut pt);
                                let ev = ClickEvent {
                                    screen_x: pt.x,
                                    screen_y: pt.y,
                                    qpc: qpc_now(),
                                };
                                let mut q = (*ptr).lock().unwrap();
                                if q.len() >= 32 {
                                    q.pop_front();
                                }
                                q.push_back(ev);
                            }
                        }
                    }
                }
                DefWindowProcW(hwnd, msg, w, l)
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                if !ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }

    #[derive(Clone)]
    pub enum FrameSink {
        Gif(Arc<BoundedFrameQueue>),
        Mp4(Arc<Mp4MuxQueue>),
    }

    impl FrameSink {
        fn acquire_buffer(&self) -> Vec<u8> {
            match self {
                Self::Gif(q) => q.acquire_buffer(),
                Self::Mp4(q) => q.acquire_video_buf(),
            }
        }
        fn push(&self, frame: CapturedFrame) {
            match self {
                Self::Gif(q) => q.push(frame),
                Self::Mp4(q) => q.push_video(frame),
            }
        }
        fn close(&self) {
            match self {
                Self::Gif(q) => q.close(),
                Self::Mp4(q) => q.close_video(),
            }
        }

        pub fn close_all(&self) {
            self.close();
            if let Self::Mp4(q) = self {
                q.close_audio();
            }
        }
    }

    pub struct CaptureThread;

    impl CaptureThread {
        pub fn spawn(
            sel: Rect,
            out_w: i32,
            out_h: i32,
            fps: u32,
            cursor_ripple: bool,
            timeline: Arc<Mutex<Timeline>>,
            control: Arc<CaptureControl>,
            sink: FrameSink,
        ) -> Result<JoinHandle<Result<()>>> {
            let (ready_tx, ready_rx) = mpsc::sync_channel(0);
            let handle = thread::Builder::new()
                .name("keymint-rec-capture".into())
                .spawn(move || unsafe {
                    struct CloseSink(FrameSink);
                    impl Drop for CloseSink {
                        fn drop(&mut self) {
                            self.0.close();
                        }
                    }
                    let cap_w = (sel.w & !1).max(2);
                    let cap_h = (sel.h & !1).max(2);
                    let mut surf = Surface::new(cap_w, cap_h)?;
                    let screen_dc = GetDC(null_mut());
                    if screen_dc.is_null() {
                        return Err("无法获取屏幕绘制上下文。".into());
                    }
                    struct DcGuard(HDC);
                    impl Drop for DcGuard {
                        fn drop(&mut self) {
                            unsafe {
                                ReleaseDC(null_mut(), self.0);
                            }
                        }
                    }
                    let _dc_guard = DcGuard(screen_dc);

                    let mouse = if cursor_ripple {
                        RawMouseListener::start().ok()
                    } else {
                        None
                    };

                    if ready_tx.send(()).is_err() {
                        return Err("录屏抓帧线程启动已取消。".into());
                    }
                    let _close_sink = CloseSink(sink.clone());
                    let freq = qpc_freq();
                    let interval_ticks = (freq / u64::from(fps.max(1))).max(1);
                    let ripple_ticks = (freq * 320) / 1000;
                    let mut next_tick = qpc_now();

                    while !control.stop.load(Ordering::Acquire) {
                        if !control.wait_while_paused() {
                            break;
                        }
                        let now = qpc_now();
                        if now + (freq / 1000) < next_tick {
                            let wait_ms = ((next_tick - now) * 1000 / freq).clamp(1, 20);
                            thread::sleep(Duration::from_millis(wait_ms));
                            continue;
                        }
                        let capture_qpc = qpc_now();
                        // 持续抓帧循环仅用 SRCCOPY，避免 CAPTUREBLT 在 Intel 核显 WDDM/DWM 上
                        // 每帧强制分层窗口同步合成与显存回读，导致硬件光标/桌面掉帧卡顿；
                        // 外框与迷你条严格位于选区外，光标在 cursor_ripple 开启时由下方 DrawIconEx 手动绘制。
                        if BitBlt(
                            surf.dc,
                            0,
                            0,
                            cap_w,
                            cap_h,
                            screen_dc,
                            sel.x,
                            sel.y,
                            SRCCOPY,
                        ) != 0
                        {
                            if cursor_ripple {
                                GdiFlush();
                                let px_buf = std::slice::from_raw_parts_mut(
                                    surf.bits,
                                    (cap_w * cap_h * 4) as usize,
                                );
                                if let Some(ref listener) = mouse {
                                    for ev in listener.snapshot_and_prune(capture_qpc, ripple_ticks) {
                                        let progress = capture_qpc.saturating_sub(ev.qpc) as f32
                                            / ripple_ticks.max(1) as f32;
                                        render_click_ripple(
                                            px_buf,
                                            cap_w as usize,
                                            cap_w,
                                            cap_h,
                                            ev.screen_x - sel.x,
                                            ev.screen_y - sel.y,
                                            progress,
                                        );
                                    }
                                }
                                draw_cursor_into_surface(&mut surf, sel, cap_w, cap_h);
                            } else {
                                GdiFlush();
                            }

                            let pts = timeline.lock().unwrap().effective_100ns(capture_qpc);
                            let mut dst = sink.acquire_buffer();
                            let src_px = surf.pixels();
                            scale_bgra(
                                src_px,
                                cap_w as usize,
                                cap_h as usize,
                                &mut dst,
                                out_w as usize,
                                out_h as usize,
                            );
                            sink.push(CapturedFrame {
                                bgra: dst,
                                pts_100ns: pts,
                            });
                        }
                        let after = qpc_now();
                        next_tick = next_capture_tick(next_tick, after, interval_ticks);
                    }
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
            if ready_rx.recv().is_err() {
                join_capture(handle)?;
                return Err("录屏抓帧线程启动失败。".into());
            }
            Ok(handle)
        }
    }

    unsafe fn draw_cursor_into_surface(surf: &mut Surface, sel: Rect, cap_w: i32, cap_h: i32) {
        let mut ci: CURSORINFO = zeroed();
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 || (ci.flags & CURSOR_SHOWING) == 0 || ci.hCursor.is_null() {
            return;
        }
        let cx = ci.ptScreenPos.x - sel.x;
        let cy = ci.ptScreenPos.y - sel.y;
        if cx < -48 || cy < -48 || cx >= cap_w + 48 || cy >= cap_h + 48 {
            return;
        }
        if cx >= -16 && cy >= -16 && cx < cap_w + 16 && cy < cap_h + 16 {
            let px_buf =
                std::slice::from_raw_parts_mut(surf.bits, (cap_w * cap_h * 4) as usize);
            render_cursor_halo(px_buf, cap_w as usize, cap_w, cap_h, cx, cy);
        }
        let mut ii: ICONINFO = zeroed();
        if GetIconInfo(ci.hCursor, &mut ii) != 0 {
            let draw_x = cx - ii.xHotspot as i32;
            let draw_y = cy - ii.yHotspot as i32;
            DrawIconEx(
                surf.dc,
                draw_x,
                draw_y,
                ci.hCursor,
                0,
                0,
                0,
                null_mut(),
                DI_NORMAL,
            );
            if !ii.hbmMask.is_null() {
                DeleteObject(ii.hbmMask);
            }
            if !ii.hbmColor.is_null() {
                DeleteObject(ii.hbmColor);
            }
            GdiFlush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{atomic::AtomicUsize, mpsc, Arc, Barrier},
        thread,
        time::Duration,
    };

    fn wake_during_pause_check(update: fn(&CaptureControl), keeps_running: bool, abort: bool) {
        let control = Arc::new(CaptureControl::new());
        control.set_paused(true);
        let barrier = Arc::new(Barrier::new(2));
        let (done_tx, done_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let waiter = thread::spawn({
            let control = control.clone();
            let barrier = barrier.clone();
            move || {
                let mut first_wait = true;
                let running = control.wait_before_sleep(|| {
                    if first_wait {
                        first_wait = false;
                        barrier.wait();
                        assert_eq!(
                            update_rx.recv_timeout(Duration::from_millis(30)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        );
                        assert!(control.paused.load(Ordering::Acquire));
                        assert!(!control.stop.load(Ordering::Acquire));
                    }
                });
                done_tx.send(running).unwrap();
            }
        });
        barrier.wait();
        update(&control);
        update_tx.send(()).unwrap();
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            keeps_running
        );
        waiter.join().unwrap();
        assert_eq!(control.abort.load(Ordering::Acquire), abort);
    }

    #[test]
    fn resume_wakes_capture_entering_pause_wait() {
        wake_during_pause_check(|control| control.set_paused(false), true, false);
    }

    #[test]
    fn stop_wakes_capture_entering_pause_wait() {
        wake_during_pause_check(|control| control.signal_stop(false), false, false);
    }

    #[test]
    fn cancel_wakes_capture_entering_pause_wait() {
        wake_during_pause_check(|control| control.signal_stop(true), false, true);
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum StartupFailure {
        Audio,
        Capture,
        MiniBar,
    }

    fn check_startup_rollback(failure: StartupFailure, expected_workers: usize) {
        struct StartupWindow(Arc<AtomicUsize>, usize);

        impl Drop for StartupWindow {
            fn drop(&mut self) {
                assert_eq!(self.0.load(Ordering::Acquire), self.1);
            }
        }

        let (done_tx, done_rx) = mpsc::channel();
        let starter = thread::spawn(move || {
            let queue = Arc::new(BoundedFrameQueue::new(2, 4));
            let control = Arc::new(CaptureControl::new());
            control.set_paused(true);
            let exited = Arc::new(AtomicUsize::new(0));
            let launch = || -> Result<(), StartupFailure> {
                let mut guard = StartupGuard::new(
                    queue.clone(),
                    |queue| queue.close(),
                    control.clone(),
                    StartupWindow(exited.clone(), expected_workers),
                );
                guard.encoder = Some(thread::spawn({
                    let queue = queue.clone();
                    let control = control.clone();
                    let exited = exited.clone();
                    move || {
                        assert!(queue.pop().is_none());
                        assert!(control.abort.load(Ordering::Acquire));
                        exited.fetch_or(1, Ordering::Release);
                    }
                }));
                let producer = |worker| {
                    let control = control.clone();
                    let exited = exited.clone();
                    move || {
                        assert!(!control.wait_while_paused());
                        assert!(control.abort.load(Ordering::Acquire));
                        exited.fetch_or(worker, Ordering::Release);
                    }
                };
                if failure == StartupFailure::Audio {
                    return Err(failure);
                }
                guard.audio = Some(thread::spawn(producer(2)));
                if failure == StartupFailure::Capture {
                    return Err(failure);
                }
                let capture = producer(4);
                guard.capture = Some(thread::spawn(move || {
                    capture();
                    Ok(())
                }));
                Err(StartupFailure::MiniBar)
            };
            assert_eq!(launch(), Err(failure));
            assert_eq!(Arc::strong_count(&queue), 1);
            assert_eq!(Arc::strong_count(&control), 1);
            done_tx.send(()).unwrap();
        });
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        starter.join().unwrap();
    }

    #[test]
    fn audio_start_failure_reclaims_encoder_and_queue() {
        check_startup_rollback(StartupFailure::Audio, 0b001);
    }

    #[test]
    fn capture_start_failure_reclaims_audio_and_encoder() {
        check_startup_rollback(StartupFailure::Capture, 0b011);
    }

    #[test]
    fn minibar_start_failure_reclaims_all_workers_before_ui() {
        check_startup_rollback(StartupFailure::MiniBar, 0b111);
    }

    #[test]
    fn startup_disarm_transfers_live_resources() {
        let control = Arc::new(CaptureControl::new());
        let mut guard = StartupGuard::new(
            BoundedFrameQueue::new(2, 4),
            BoundedFrameQueue::close,
            control,
            "mini bar",
        );
        guard.encoder = Some(thread::spawn(|| {}));
        guard.audio = Some(thread::spawn(|| {}));
        guard.capture = Some(thread::spawn(|| Ok(())));
        let started = guard.disarm();
        assert!(!started.control.stop.load(Ordering::Acquire));
        started.queue.push(CapturedFrame {
            bgra: vec![0; 4],
            pts_100ns: 1,
        });
        assert_eq!(started.queue.pop().unwrap().pts_100ns, 1);
        assert_eq!(started.ui, "mini bar");
        join_capture(started.capture).unwrap();
        started.audio.unwrap().join().unwrap();
        started.encoder.join().unwrap();
    }

    #[test]
    fn scale_bgra_preserves_uniform_colors_and_dimensions() {
        let src = vec![40u8, 120, 200, 255].repeat(8 * 8);
        let mut dst = vec![0u8; 4 * 4 * 4];
        scale_bgra(&src, 8, 8, &mut dst, 4, 4);
        for px in dst.chunks_exact(4) {
            assert_eq!(px, [40, 120, 200, 255]);
        }
    }

    #[test]
    fn click_ripple_and_halo_render_and_clip_safely() {
        let mut buf = vec![0u8; 32 * 32 * 4];
        render_click_ripple(&mut buf, 32, 32, 32, 2, 2, 0.2);
        render_cursor_halo(&mut buf, 32, 32, 32, 16, 16);
        assert!(buf.iter().any(|&v| v > 0));
    }

    #[test]
    fn bounded_queue_and_capture_control_behave_correctly() {
        let q = BoundedFrameQueue::new(2, 4);
        let mut b1 = q.acquire_buffer();
        b1.fill(1);
        q.push(CapturedFrame {
            bgra: b1,
            pts_100ns: 10,
        });
        q.push(CapturedFrame {
            bgra: vec![2; 4],
            pts_100ns: 20,
        });
        q.push(CapturedFrame {
            bgra: vec![3; 4],
            pts_100ns: 30,
        });
        q.close();
        let f1 = q.pop().unwrap();
        assert_eq!(f1.pts_100ns, 20);
        q.recycle_buffer(f1.bgra);
        assert_eq!(q.pop().unwrap().pts_100ns, 30);
        assert!(q.pop().is_none());

        let ctrl = CaptureControl::new();
        assert!(ctrl.wait_while_paused());
        ctrl.set_paused(true);
        ctrl.signal_stop(false);
        assert!(!ctrl.wait_while_paused());
    }

    #[test]
    fn next_capture_tick_preserves_cadence_and_yields_when_behind() {
        let interval = 1000;
        // 正常耗时：严格保持原定节拍，不产生漂移。
        assert_eq!(next_capture_tick(10_000, 10_200, interval), 11_000);
        assert_eq!(next_capture_tick(10_000, 10_750, interval), 11_000);
        // 略微偏慢：至少留出 interval / 4 喘息窗口，避免零休眠连续抓帧。
        assert_eq!(next_capture_tick(10_000, 10_900, interval), 11_150);
        assert_eq!(next_capture_tick(10_000, 11_200, interval), 11_450);
        // 严重落后（超过一帧）：直接从当前时刻重新排程，防止爆发补抓。
        assert_eq!(next_capture_tick(10_000, 12_500, interval), 13_500);
        // 间隔为 0 时防除零/不卡死。
        assert_eq!(next_capture_tick(100, 100, 0), 101);
    }
}
