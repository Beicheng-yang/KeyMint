//! 屏幕录制模块入口与生命周期控制（与托盘主流程解耦）。
//! 作者：yangyang

pub mod audio;
pub mod capture;
pub mod gif;
pub mod mp4;
pub mod session;
pub mod windows;

use crate::{
    app::tray,
    core::{
        binding::Action,
        config::{resolve_record_dir, Config, RecordAudio, RecordFormat},
        gfx::Area,
        win::*,
    },
    tools::clipboard::{monitor, service::Library},
};
use audio::win_audio::{probe_devices, AudioThread, Mp4Item, Mp4MuxQueue};
use capture::{
    join_capture,
    win_capture::{CaptureThread, FrameSink},
    BoundedFrameQueue, CaptureControl, StartedRecording, StartupGuard,
};
use gif::{bounded_gif_size, GifStream};
use mp4::win_mp4::Mp4Writer;
use session::{compute_output_size, qpc_freq, qpc_now, Timeline};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
};
use windows::{
    CompletionCard, CountdownWindow, MiniBar, OuterFrame, PrepareOverlay, PrepareResult,
    NOTIFY_AUDIO_DEGRADED, NOTIFY_PREPARE_CANCEL, NOTIFY_PREPARE_START, NOTIFY_SESSION_DONE,
    NOTIFY_SWITCH_CAPTURE,
};
use windows_sys::Win32::{
    Graphics::Dwm::DwmFlush,
    System::SystemInformation::GetLocalTime,
    UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_F9,
    },
};

use crate::tray_timer::RECORD_TIMER;
const STOP_HOTKEY_ID: i32 = 9001;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordPhase {
    Prepare,
    Countdown,
    Recording,
    Paused,
    Finalizing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordStatus {
    pub phase: RecordPhase,
    pub elapsed_secs: u64,
    pub format: RecordFormat,
    pub muted: bool,
    pub has_audio: bool,
}

struct EncodedOutcome {
    path: PathBuf,
    bytes: u64,
    duration_secs: u64,
    note: Option<String>,
}

struct WorkerBundle {
    capture: JoinHandle<Result<()>>,
    audio: Option<JoinHandle<()>>,
    encoder: Option<JoinHandle<()>>,
    result: Arc<Mutex<Option<Result<Option<EncodedOutcome>>>>>,
    control: Arc<CaptureControl>,
    queue: FrameSink,
}

struct StopHotkey(HWND);

impl Drop for StopHotkey {
    fn drop(&mut self) {
        unsafe {
            UnregisterHotKey(self.0, STOP_HOTKEY_ID);
        }
    }
}

#[derive(Default)]
struct RecordingUi {
    frame: Option<OuterFrame>,
    bar: Option<MiniBar>,
    stop_hotkey: Option<StopHotkey>,
}

enum ActiveState {
    Prepare(PrepareOverlay),
    Countdown {
        opts: PrepareResult,
        frame: Option<OuterFrame>,
        window: CountdownWindow,
        remaining: u8,
        ticks: u8,
    },
    Running {
        opts: PrepareResult,
        timeline: Arc<Mutex<Timeline>>,
        frame: Option<OuterFrame>,
        bar: Option<MiniBar>,
        muted: Arc<AtomicBool>,
        _stop_hotkey: Option<StopHotkey>,
        workers: WorkerBundle,
    },
    Finalizing {
        opts: PrepareResult,
        workers: WorkerBundle,
    },
}

#[derive(Default)]
pub struct Controller {
    active: Option<ActiveState>,
    completion: Option<CompletionCard>,
    pending_capture: Option<Area>,
    last_config: Option<Config>,
    clipboard: Option<Library>,
}

impl Controller {
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn status(&self) -> Option<RecordStatus> {
        match self.active.as_ref()? {
            ActiveState::Prepare(_) => Some(RecordStatus {
                phase: RecordPhase::Prepare,
                elapsed_secs: 0,
                format: self
                    .last_config
                    .as_ref()
                    .map_or(RecordFormat::Mp4, |c| c.record_format),
                muted: false,
                has_audio: false,
            }),
            ActiveState::Countdown { opts, .. } => Some(RecordStatus {
                phase: RecordPhase::Countdown,
                elapsed_secs: 0,
                format: opts.format,
                muted: false,
                has_audio: opts.audio != RecordAudio::Off,
            }),
            ActiveState::Running {
                opts,
                timeline,
                muted,
                ..
            } => {
                let tl = timeline.lock().unwrap();
                Some(RecordStatus {
                    phase: if tl.is_paused() {
                        RecordPhase::Paused
                    } else {
                        RecordPhase::Recording
                    },
                    elapsed_secs: tl.elapsed_secs(qpc_now()),
                    format: opts.format,
                    muted: muted.load(Ordering::Acquire),
                    has_audio: opts.format == RecordFormat::Mp4 && opts.audio != RecordAudio::Off,
                })
            }
            ActiveState::Finalizing { opts, .. } => Some(RecordStatus {
                phase: RecordPhase::Finalizing,
                elapsed_secs: 0,
                format: opts.format,
                muted: false,
                has_audio: false,
            }),
        }
    }

    pub fn take_capture_area(&mut self) -> Option<Area> {
        self.pending_capture.take()
    }

    pub unsafe fn start(
        &mut self,
        tray: HWND,
        config: &mut Config,
        clipboard: Library,
        initial: Option<Area>,
    ) -> Result<()> {
        if self.is_active() {
            return Ok(());
        }
        self.completion.take();
        self.clipboard = Some(clipboard);
        self.last_config = Some(config.clone());
        let caps = probe_devices();
        let overlay = PrepareOverlay::open(tray, config, initial, caps)?;
        self.active = Some(ActiveState::Prepare(overlay));
        Ok(())
    }

    pub unsafe fn toggle_pause(&mut self) -> Result<()> {
        let Some(ActiveState::Running {
            timeline,
            frame,
            bar,
            muted,
            workers,
            ..
        }) = self.active.as_mut()
        else {
            return Ok(());
        };
        let now = qpc_now();
        let (paused, secs) = {
            let mut tl = timeline.lock().unwrap();
            if tl.is_paused() {
                tl.resume(now);
            } else {
                tl.pause(now);
            }
            (tl.is_paused(), tl.elapsed_secs(now))
        };
        workers.control.set_paused(paused);
        if let Some(f) = frame {
            f.set_paused(paused)?;
        }
        if let Some(b) = bar {
            b.sync(paused, muted.load(Ordering::Acquire), secs)?;
        }
        Ok(())
    }

    pub unsafe fn toggle_mute(&mut self) -> Result<()> {
        let Some(ActiveState::Running {
            opts,
            timeline,
            bar,
            muted,
            ..
        }) = self.active.as_mut()
        else {
            return Ok(());
        };
        if opts.format == RecordFormat::Mp4 && opts.audio != RecordAudio::Off {
            let next = !muted.load(Ordering::Acquire);
            muted.store(next, Ordering::Release);
            if let Some(b) = bar {
                let (paused, secs) = {
                    let tl = timeline.lock().unwrap();
                    (tl.is_paused(), tl.elapsed_secs(qpc_now()))
                };
                b.sync(paused, next, secs)?;
            }
        }
        Ok(())
    }

    pub unsafe fn stop(&mut self, tray: HWND) -> Result<()> {
        KillTimer(tray, RECORD_TIMER);
        let prev = self.active.take();
        if let Some(ActiveState::Running { opts, workers, .. }) = prev {
            workers.control.signal_stop(false);
            self.active = Some(ActiveState::Finalizing { opts, workers });
        }
        Ok(())
    }

    pub unsafe fn cancel(&mut self, tray: HWND) -> Result<()> {
        KillTimer(tray, RECORD_TIMER);
        match self.active.take() {
            Some(ActiveState::Running { mut workers, .. })
            | Some(ActiveState::Finalizing { mut workers, .. }) => {
                workers.control.signal_stop(true);
                workers.queue.close_all();
                let _ = join_capture(workers.capture);
                if let Some(a) = workers.audio.take() {
                    let _ = a.join();
                }
                if let Some(enc) = workers.encoder.take() {
                    let _ = enc.join();
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub unsafe fn on_timer(&mut self, tray: HWND) -> Result<()> {
        match self.active.as_mut() {
            Some(ActiveState::Countdown {
                opts,
                frame,
                window,
                remaining,
                ticks,
            }) => {
                *ticks += 1;
                if *ticks >= 8 {
                    *ticks = 0;
                    *remaining = remaining.saturating_sub(1);
                    if *remaining == 0 {
                        let opts = opts.clone();
                        let frame = frame.take();
                        let _ = window;
                        self.active.take();
                        KillTimer(tray, RECORD_TIMER);
                        DwmFlush();
                        self.begin_running(tray, opts, frame)?;
                    } else {
                        window.set_remaining(*remaining)?;
                    }
                }
            }
            Some(ActiveState::Running {
                timeline,
                bar,
                muted,
                ..
            }) => {
                if let Some(b) = bar {
                    let _ = b.format();
                    let (paused, secs) = {
                        let tl = timeline.lock().unwrap();
                        (tl.is_paused(), tl.elapsed_secs(qpc_now()))
                    };
                    b.sync(paused, muted.load(Ordering::Acquire), secs)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub unsafe fn handle_message(&mut self, tray: HWND, w: WPARAM, _l: LPARAM) -> Result<()> {
        match w {
            NOTIFY_PREPARE_CANCEL => {
                self.cancel(tray)?;
            }
            NOTIFY_SWITCH_CAPTURE => {
                let area = match self.active.take() {
                    Some(ActiveState::Prepare(overlay)) => overlay.take_capture_area(),
                    _ => None,
                };
                if let Some(area) = area {
                    self.switch_to_capture(tray, area);
                }
            }
            NOTIFY_PREPARE_START => {
                let opts = match self.active.take() {
                    Some(ActiveState::Prepare(overlay)) => overlay.take_result(),
                    _ => None,
                };
                DwmFlush();
                if let Some(opts) = opts {
                    let frame = OuterFrame::new(opts.rect)?;
                    if opts.countdown > 0 {
                        let window = CountdownWindow::open(opts.rect, opts.countdown)?;
                        self.active = Some(ActiveState::Countdown {
                            remaining: opts.countdown,
                            ticks: 0,
                            opts,
                            frame,
                            window,
                        });
                        SetTimer(tray, RECORD_TIMER, 125, None);
                    } else {
                        self.begin_running(tray, opts, frame)?;
                    }
                }
            }
            NOTIFY_AUDIO_DEGRADED => {
                tray::notice(tray, "部分音频设备不可用或已断开，已自动静音该路并继续录屏。");
            }
            NOTIFY_SESSION_DONE => {
                self.finish_session(tray)?;
            }
            _ => {}
        }
        Ok(())
    }

    unsafe fn finish_session(&mut self, tray: HWND) -> Result<()> {
        KillTimer(tray, RECORD_TIMER);
        let (opts, mut workers) = match self.active.take() {
            Some(ActiveState::Running { opts, workers, .. })
            | Some(ActiveState::Finalizing { opts, workers }) => (opts, workers),
            _ => return Ok(()),
        };
        workers.control.signal_stop(false);
        workers.queue.close_all();
        let cap_res = join_capture(workers.capture);
        if let Some(a) = workers.audio.take() {
            let _ = a.join();
        }
        if let Some(enc) = workers.encoder.take() {
            let _ = enc.join();
        }
        let enc_res = workers
            .result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Err("录屏编码线程未返回结果。".into()));
        cap_res?;
        let Some(outcome) = enc_res? else {
            return Ok(());
        };
        let auto_copy = self
            .last_config
            .as_ref()
            .is_some_and(|c| c.record_auto_copy);
        let mut copied = false;
        if auto_copy {
            let path_str = outcome.path.display().to_string();
            if monitor::write_files(&[&path_str]).is_ok() {
                copied = true;
            }
        }
        let summary = format!(
            "{} · {:02}:{:02} · {}",
            opts.format.label(),
            outcome.duration_secs / 60,
            outcome.duration_secs % 60,
            format_bytes(outcome.bytes),
        );
        self.completion = Some(CompletionCard::open(
            tray,
            opts.rect,
            outcome.path,
            summary,
            outcome.note,
            copied,
        )?);
        Ok(())
    }

    unsafe fn begin_running(
        &mut self,
        tray: HWND,
        opts: PrepareResult,
        frame: Option<OuterFrame>,
    ) -> Result<()> {
        let dir_raw = self
            .last_config
            .as_ref()
            .map(|c| c.record_dir.as_str())
            .unwrap_or(r"%USERPROFILE%\Videos\KeyMint");
        let dir = resolve_record_dir(dir_raw)?;
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("无法创建录屏目录：{}（{e}）", dir.display()))?;

        let (qw, qh) = compute_output_size(opts.rect.w, opts.rect.h, opts.quality);
        let (out_w, out_h) = match opts.format {
            RecordFormat::Mp4 => (qw, qh),
            RecordFormat::Gif => bounded_gif_size(qw, qh),
        };

        let timeline = Arc::new(Mutex::new(Timeline::new(qpc_now(), qpc_freq())));
        let control = Arc::new(CaptureControl::new());
        let result = Arc::new(Mutex::new(None));
        let muted = Arc::new(AtomicBool::new(false));
        let has_audio = opts.format == RecordFormat::Mp4 && opts.audio != RecordAudio::Off;

        let tl_enc = timeline.clone();
        let ctrl_enc = control.clone();
        let res_enc = result.clone();
        let tray_addr = tray as usize;

        let frame_bytes = (out_w * out_h * 4) as usize;
        let sink = match opts.format {
            RecordFormat::Gif => FrameSink::Gif(Arc::new(BoundedFrameQueue::new(4, frame_bytes))),
            RecordFormat::Mp4 => FrameSink::Mp4(Arc::new(Mp4MuxQueue::new(frame_bytes, has_audio))),
        };
        // Wait for the whole startup to succeed before producing frames.
        control.set_paused(true);
        let mut startup = StartupGuard::new(
            sink.clone(),
            FrameSink::close_all,
            control.clone(),
            RecordingUi {
                frame,
                ..RecordingUi::default()
            },
        );

        match &sink {
            FrameSink::Gif(queue) => {
                let q_enc = queue.clone();
                let (final_path, temp_path) = next_output_paths(&dir, "gif");
                let mut stream =
                    GifStream::create(temp_path, final_path, out_w as u16, out_h as u16)?;
                let encoder = thread::Builder::new()
                    .name("keymint-rec-gif".into())
                    .spawn(move || {
                        let outcome = (|| -> Result<Option<EncodedOutcome>> {
                            while let Some(frame) = q_enc.pop() {
                                if ctrl_enc.abort.load(Ordering::Acquire) {
                                    stream.abort();
                                    return Ok(None);
                                }
                                let (keep_going, recycled) =
                                    stream.push_frame(frame.bgra, frame.pts_100ns)?;
                                if let Some(buf) = recycled {
                                    q_enc.recycle_buffer(buf);
                                }
                                if !keep_going {
                                    ctrl_enc.signal_stop(false);
                                    break;
                                }
                            }
                            if ctrl_enc.abort.load(Ordering::Acquire) {
                                stream.abort();
                                return Ok(None);
                            }
                            let end_pts = tl_enc.lock().unwrap().effective_100ns(qpc_now());
                            let out = stream.finish(end_pts)?;
                            Ok(Some(EncodedOutcome {
                                path: out.path,
                                bytes: out.bytes,
                                duration_secs: out.duration_secs,
                                note: out.limit_reason,
                            }))
                        })();
                        *res_enc.lock().unwrap() = Some(outcome);
                        if !ctrl_enc.abort.load(Ordering::Acquire) {
                            unsafe {
                                PostMessageW(
                                    tray_addr as HWND,
                                    tray::RECORD_NOTIFY,
                                    NOTIFY_SESSION_DONE,
                                    0,
                                );
                            }
                        }
                    })
                    .map_err(|e| e.to_string())?;
                startup.encoder = Some(encoder);
            }
            FrameSink::Mp4(mux) => {
                let mux_enc = mux.clone();
                let (final_path, temp_path) = next_output_paths(&dir, "mp4");
                let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(0);
                let fps = opts.fps;
                let quality = opts.quality;
                let encoder = thread::Builder::new()
                    .name("keymint-rec-mp4".into())
                    .spawn(move || unsafe {
                        let mut writer = match Mp4Writer::open(
                            temp_path,
                            final_path,
                            out_w,
                            out_h,
                            fps,
                            quality,
                            has_audio,
                        ) {
                            Ok(w) => {
                                let _ = ready_tx.send(Ok(()));
                                w
                            }
                            Err(err) => {
                                let _ = ready_tx.send(Err(err));
                                return;
                            }
                        };
                        let outcome = (|| -> Result<Option<EncodedOutcome>> {
                            while let Some(item) = mux_enc.pop() {
                                if ctrl_enc.abort.load(Ordering::Acquire) {
                                    writer.abort();
                                    return Ok(None);
                                }
                                match item {
                                    Mp4Item::Video(frame) => {
                                        let write_res =
                                            writer.write_video_bgra(&frame.bgra, frame.pts_100ns);
                                        mux_enc.recycle_video_buf(frame.bgra);
                                        write_res?;
                                    }
                                    Mp4Item::Audio(chunk) => {
                                        writer.write_audio_pcm16(
                                            &chunk.pcm16,
                                            chunk.pts_100ns,
                                            chunk.duration_100ns,
                                        )?;
                                    }
                                }
                            }
                            if ctrl_enc.abort.load(Ordering::Acquire) {
                                writer.abort();
                                return Ok(None);
                            }
                            let (path, bytes, duration_secs) = writer.finish()?;
                            Ok(Some(EncodedOutcome {
                                path,
                                bytes,
                                duration_secs,
                                note: None,
                            }))
                        })();
                        *res_enc.lock().unwrap() = Some(outcome);
                        if !ctrl_enc.abort.load(Ordering::Acquire) {
                            PostMessageW(
                                tray_addr as HWND,
                                tray::RECORD_NOTIFY,
                                NOTIFY_SESSION_DONE,
                                0,
                            );
                        }
                    })
                    .map_err(|e| e.to_string())?;
                startup.encoder = Some(encoder);
                match ready_rx.recv() {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(_) => return Err("MP4 编码线程启动失败。".into()),
                }
                if has_audio {
                    startup.audio = Some(AudioThread::spawn(
                        tray,
                        opts.audio,
                        timeline.clone(),
                        control.clone(),
                        muted.clone(),
                        mux.clone(),
                    )?);
                }
            }
        }

        startup.capture = Some(CaptureThread::spawn(
            opts.rect,
            out_w,
            out_h,
            opts.fps,
            opts.cursor_ripple,
            timeline.clone(),
            control.clone(),
            sink,
        )?);

        let ui = startup.ui.as_mut().unwrap();
        ui.bar = MiniBar::open(tray, opts.rect, opts.format, opts.fps, has_audio)?;
        if RegisterHotKey(tray, STOP_HOTKEY_ID, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, VK_F9 as u32)
            != 0
        {
            ui.stop_hotkey = Some(StopHotkey(tray));
        }
        if SetTimer(tray, RECORD_TIMER, 150, None) == 0 {
            return Err("无法启动录屏计时器。".into());
        }
        let StartedRecording {
            capture,
            audio,
            encoder,
            control,
            queue,
            ui,
        } = startup.disarm();
        let workers = WorkerBundle {
            capture,
            audio,
            encoder: Some(encoder),
            result,
            control: control.clone(),
            queue,
        };
        self.active = Some(ActiveState::Running {
            opts,
            timeline,
            frame: ui.frame,
            bar: ui.bar,
            muted,
            _stop_hotkey: ui.stop_hotkey,
            workers,
        });
        control.set_paused(false);
        Ok(())
    }

    pub unsafe fn handle_hotkey(&mut self, tray: HWND, id: i32) -> bool {
        if id == STOP_HOTKEY_ID && matches!(self.active, Some(ActiveState::Running { .. })) {
            let _ = self.stop(tray);
            true
        } else {
            false
        }
    }

    pub unsafe fn switch_to_capture(&mut self, tray: HWND, area: Area) {
        self.active = None;
        self.pending_capture = Some(area);
        PostMessageW(tray, tray::SWITCH_CAPTURE, 0, 0);
        let _ = Action::Capture;
    }

    pub unsafe fn shutdown(&mut self, tray: HWND) {
        let _ = self.cancel(tray);
        self.completion.take();
    }
}

unsafe fn next_output_paths(dir: &Path, ext: &str) -> (PathBuf, PathBuf) {
    let mut st = zeroed();
    GetLocalTime(&mut st);
    let stamp = format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    let mut final_path = dir.join(format!("KeyMint_{stamp}.{ext}"));
    let mut idx = 1u32;
    while final_path.exists() {
        final_path = dir.join(format!("KeyMint_{stamp}_{idx}.{ext}"));
        idx += 1;
    }
    let temp_path = dir.join(format!(".keymint-tmp-{stamp}-{idx}.{ext}"));
    (final_path, temp_path)
}

fn format_bytes(n: u64) -> String {
    match n {
        1_048_576.. => format!("{:.1} MB", n as f64 / 1_048_576.0),
        1024.. => format!("{} KB", n / 1024),
        _ => format!("{n} B"),
    }
}
