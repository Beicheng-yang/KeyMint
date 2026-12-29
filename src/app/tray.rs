use crate::{
    app::{handoff, scheduler, security, system},
    core::{
        binding::{Action, Binding},
        config::{Config, Tab},
        hotkey::State,
        win::*,
    },
    panel, search, settings,
    tray_timer::{Timer, ADMIN_TIMER, AWAKE_TIMER, BLUR_TIMER, PASTE_TIMER},
    tools::{
        awake::{self, Awake, Window},
        capture::{pin, run_with, CaptureOutcome, Mode},
        clipboard::{paste, window as history},
        ocr,
        quick_clip,
        record::{self, RecordPhase},
        translate,
    },
};
use std::{
    cell::Cell,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Graphics::Dwm::DwmFlush,
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        Shell::*,
    },
};

const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const CALLBACK: u32 = WM_APP + 1;
const DISPATCH: u32 = WM_APP + 2;
pub(crate) const CHANGE_TAB: u32 = WM_APP + 3;
pub(crate) const POPUP_BLUR: u32 = WM_APP + 8;
pub(crate) const FIT_EDITOR: u32 = WM_APP + 4;
pub(crate) const AWAKE_ACTION: u32 = WM_APP + 6;
pub(crate) const RENDER_ERROR: u32 = WM_APP + 7;
pub(crate) const OCR_COPY: u32 = WM_APP + 9;
pub const RUN_KEY: u32 = WM_APP + 10;
pub const EDIT_KEY: u32 = WM_APP + 11;
pub(crate) const RECORD_ACTION: u32 = WM_APP + 12;
pub(crate) const RECORD_NOTIFY: u32 = WM_APP + 13;
pub(crate) const SWITCH_CAPTURE: u32 = WM_APP + 14;
const TRAY_CLASS: &str = "LumaSnap.Tray";

thread_local! { static LAST_EXTERNAL: Cell<Option<paste::Target>> = const { Cell::new(None) }; }

unsafe extern "system" fn foreground_event(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if paste::external(hwnd) {
        LAST_EXTERNAL.with(|slot| slot.set(paste::Target::capture(hwnd)));
    } else if paste::desktop_surface(hwnd) {
        LAST_EXTERNAL.with(|slot| slot.set(None));
    }
}

struct ForegroundHook(HWINEVENTHOOK);
impl Drop for ForegroundHook {
    fn drop(&mut self) {
        unsafe {
            UnhookWinEvent(self.0);
        }
    }
}

pub(crate) unsafe fn notice(hwnd: HWND, title: &str) {
    let resident = state(hwnd);
    if resident.is_null() {
        return;
    }
    let mut n = icon(hwnd, &(*resident).awake);
    n.uFlags = NIF_INFO;
    let text = wide(title);
    let len = text.len().min(n.szInfo.len());
    n.szInfo[..len].copy_from_slice(&text[..len]);
    if !n.szInfo.is_empty() {
        n.szInfo[n.szInfo.len() - 1] = 0;
    }
    Shell_NotifyIconW(NIM_MODIFY, &n);
}

pub struct Resident {
    pub clipboard: crate::tools::clipboard::service::Library,
    pub config: Config,
    pub hotkey: State,
    pub awake: Awake,
    pub recorder: record::Controller,
    pub settings: HWND,
    window: Option<Window>,
    app_index: std::sync::Arc<search::apps::AppIndex>,
    search: Option<search::Window>,
    launcher: Option<panel::Window>,
    busy: bool,
    menu_anchor: HWND,
    timer_error: bool,
    clipboard_target: Option<paste::Target>,
    search_target: Option<paste::Target>,
    pending_paste: Option<paste::Pending>,
    listening: bool,
    instance: Option<security::Handle>,
    elevation: Option<Elevation>,
}

enum Elevation {
    Connecting(Receiver<Result<handoff::Pipe>>, bool),
    Draining(Receiver<Result<()>>, handoff::Pipe, bool),
    WaitingForAck(handoff::Pipe, Instant),
    Cleaning(Receiver<Result<()>>, scheduler::Disable),
    Recovering(String, Instant),
}

impl Resident {
    pub(crate) unsafe fn cancel_paste(&mut self, hwnd: HWND) {
        if self.pending_paste.take().is_some() {
            KillTimer(hwnd, PASTE_TIMER);
        }
    }

    fn can_elevate(&self) -> bool {
        !self.busy && !self.recorder.is_active() && self.pending_paste.is_none()
            && !ocr::busy() && !ocr::editing() && !unsafe { translate::busy() }
            && self.hotkey.recording.is_null() && !unsafe { history::busy() }
    }

    pub(crate) fn elevation_pending(&self) -> bool {
        self.elevation.is_some()
    }

    pub(crate) fn handoff_quiescing(&self) -> bool {
        self.busy && self.elevation_pending()
    }

    pub(crate) unsafe fn check_elevation(&self) -> Result<()> {
        if self.elevation_pending() {
            return Err("管理员权限请求正在进行。".into());
        }
        if !self.can_elevate() {
            return Err("截图、识字编辑、录屏或剪贴板操作正在进行，请完成后重试。".into());
        }
        Ok(())
    }

    pub(crate) unsafe fn request_elevation(&mut self, hwnd: HWND, copy: bool) -> Result<()> {
        self.check_elevation()?;
        if SetTimer(hwnd, ADMIN_TIMER, 100, None) == 0 {
            return Err("无法启动管理员交接计时器。".into());
        }
        match handoff::start(hwnd as isize) {
            Ok(receiver) => {
                self.elevation = Some(Elevation::Connecting(receiver, copy));
                Ok(())
            }
            Err(err) => {
                KillTimer(hwnd, ADMIN_TIMER);
                Err(err)
            }
        }
    }

    pub(crate) unsafe fn request_startup_cleanup(&mut self, hwnd: HWND, action: scheduler::Disable) -> Result<()> {
        self.check_elevation()?;
        if SetTimer(hwnd, ADMIN_TIMER, 100, None) == 0 {
            return Err("无法启动管理员自启清理计时器。".into());
        }
        match scheduler::request_cleanup(hwnd as isize, action) {
            Ok(receiver) => {
                self.busy = true;
                self.elevation = Some(Elevation::Cleaning(receiver, action));
                Ok(())
            }
            Err(error) => {
                KillTimer(hwnd, ADMIN_TIMER);
                Err(error)
            }
        }
    }

    unsafe fn drain_for_elevation(&mut self, hwnd: HWND) -> Result<Receiver<Result<()>>> {
        if !self.can_elevate() || settings::command_active(self.settings) {
            return Err("操作仍在进行，管理员交接已取消。".into());
        }
        if RemoveClipboardFormatListener(hwnd) == 0 {
            return Err(security::error("无法暂停剪贴板监听"));
        }
        self.listening = false;
        self.busy = true;
        let clipboard = self.clipboard.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("keymint-elevation-drain".into())
            .spawn(move || {
                let result = crate::tools::clipboard::monitor::drain(Duration::from_secs(2))
                    .and_then(|_| clipboard.drain(Duration::from_secs(2)));
                let _ = tx.send(result);
            })
            .map_err(|err| format!("无法启动管理员交接准备：{err}"))?;
        Ok(rx)
    }

    unsafe fn elevation_tick(&mut self, hwnd: HWND) {
        let Some(elevation) = self.elevation.take() else { return };
        let error = match elevation {
            Elevation::Connecting(receiver, copy) => match receiver.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.elevation = Some(Elevation::Connecting(receiver, copy));
                    return;
                }
                Err(TryRecvError::Disconnected) => "管理员交接线程已停止。".into(),
                Ok(Err(error)) => error,
                Ok(Ok(pipe)) => match self.drain_for_elevation(hwnd) {
                    Ok(receiver) => {
                        self.elevation = Some(Elevation::Draining(receiver, pipe, copy));
                        return;
                    }
                    Err(error) => error,
                },
            },
            Elevation::Draining(receiver, pipe, copy) => match receiver.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.elevation = Some(Elevation::Draining(receiver, pipe, copy));
                    return;
                }
                Err(TryRecvError::Disconnected) => "管理员交接准备线程已停止。".into(),
                Ok(result) => match result.and_then(|_| {
                    if ocr::editing() || ocr::busy() || translate::busy() {
                        return Err("识字或翻译操作正在进行，管理员交接已取消。".into());
                    }
                    self.config.save()?;
                    self.hotkey.unregister(hwnd);
                    self.instance.take();
                    pipe.begin_handover(copy)
                }) {
                    Ok(deadline) => {
                        self.elevation = Some(Elevation::WaitingForAck(pipe, deadline));
                        return;
                    }
                    Err(error) => error,
                },
            },
            Elevation::WaitingForAck(pipe, deadline) => {
                let result = if ocr::editing() || ocr::busy() || translate::busy() {
                    Err("识字或翻译操作正在进行，管理员交接已取消。".into())
                } else {
                    pipe.poll_ack(deadline)
                };
                match result {
                    Ok(false) => {
                        self.elevation = Some(Elevation::WaitingForAck(pipe, deadline));
                        return;
                    }
                    Ok(true) => match pipe.commit() {
                        Ok(()) => {
                            KillTimer(hwnd, ADMIN_TIMER);
                            ocr::close_all();
                            translate::close_all();
                            PostQuitMessage(0);
                            return;
                        }
                        Err(error) => error,
                    },
                    Err(error) => error,
                }
            }
            Elevation::Cleaning(receiver, action) => {
                let result = match receiver.try_recv() {
                    Err(TryRecvError::Empty) => {
                        self.elevation = Some(Elevation::Cleaning(receiver, action));
                        return;
                    }
                    Err(TryRecvError::Disconnected) => Err("管理员自启清理线程已停止。".into()),
                    Ok(result) => result,
                };
                self.busy = false;
                KillTimer(hwnd, ADMIN_TIMER);
                if result.is_ok() && matches!(action, scheduler::Disable::Admin) {
                    self.config.run_as_admin = false;
                }
                settings::startup_cleanup_result(self.settings, hwnd, result);
                return;
            }
            Elevation::Recovering(error, deadline) => {
                let restored = (|| {
                    if self.instance.is_none() {
                        let lock = handoff::instance()?.ok_or("单实例锁仍由其他进程持有。")?;
                        self.instance = Some(lock);
                        self.hotkey = State::register(hwnd, &self.config);
                    }
                    if AddClipboardFormatListener(hwnd) == 0 {
                        return Err(security::error("无法恢复剪贴板监听"));
                    }
                    self.listening = true;
                    Ok::<_, String>(())
                })();
                let mut error = match restored {
                    Ok(()) => error,
                    Err(_) if Instant::now() < deadline => {
                        self.elevation = Some(Elevation::Recovering(error, deadline));
                        return;
                    }
                    Err(recovery_error) => format!("{error} 管理员交接恢复超时：{recovery_error}"),
                };
                if let Some(warning) = self.hotkey_warning() {
                    error = format!("{error} {warning}");
                }
                self.busy = false;
                self.finish_elevation(hwnd, &error);
                return;
            }
        };
        if self.listening {
            self.finish_elevation(hwnd, &error);
        } else {
            self.elevation = Some(Elevation::Recovering(
                error, Instant::now() + Duration::from_secs(5),
            ));
        }
    }

    unsafe fn finish_elevation(&mut self, hwnd: HWND, error: &str) {
        KillTimer(hwnd, ADMIN_TIMER);
        search::everything::start_installed(self.config.launch_everything);
        settings::elevation_result(self.settings, hwnd, error);
    }

    fn failed_primary_hotkeys(&self) -> Vec<&'static str> {
        [
            (self.config.shortcut, "区域截图"),
            (self.config.search_shortcut, "灵键搜索"),
            (self.config.launcher_shortcut, "灵键键盘"),
            (self.config.record_shortcut, "屏幕录制"),
            (self.config.quick_clip_shortcut, "快速剪辑"),
        ]
        .into_iter()
        .zip(self.hotkey.ids)
        .filter_map(|((shortcut, title), id)| (shortcut.is_some() && id == 0).then_some(title))
        .collect()
    }

    fn hotkey_warning(&self) -> Option<String> {
        let mut warnings = Vec::new();
        let failed = self.failed_primary_hotkeys();
        if !failed.is_empty() {
            warnings.push(format!("{}热键已被占用，可在设置中更改。", failed.join("、")));
        }
        if self.hotkey.direct_failed != 0 {
            warnings.push(format!("{} 个直达热键注册失败。", self.hotkey.direct_failed));
        }
        (!warnings.is_empty()).then(|| warnings.join(" "))
    }

    unsafe fn stop_listening(&mut self, hwnd: HWND) {
        if std::mem::take(&mut self.listening) && RemoveClipboardFormatListener(hwnd) == 0 {
            eprintln!("无法注销剪贴板监听。");
        }
    }

    unsafe fn capture_external(&mut self) {
        let foreground = GetForegroundWindow();
        if paste::external(foreground) {
            self.clipboard_target = paste::Target::capture(foreground);
        } else if paste::shell_surface(foreground) {
            self.clipboard_target = LAST_EXTERNAL.with(Cell::get);
        } else if foreground.is_null() || paste::desktop_surface(foreground) {
            self.clipboard_target = None;
        }
    }

    pub unsafe fn refresh(&self, hwnd: HWND) -> Result<()> {
        Shell_NotifyIconW(NIM_MODIFY, &icon(hwnd, &self.awake));
        if let Some(window) = &self.window {
            window.refresh(&self.awake, &self.config, self.recorder.status())?;
        }
        Ok(())
    }

    pub fn default_awake(&self) -> awake::Choice {
        match self.config.awake_default_minutes {
            0 => awake::Choice::Forever,
            minutes => awake::Choice::Minutes(minutes),
        }
    }

    pub unsafe fn awake_action(&mut self, hwnd: HWND, cmd: usize, arg: LPARAM) -> Result<()> {
        let display = self.config.display;
        match cmd {
            1 => {
                let mut next = self.config.clone();
                next.display = !display;
                self.awake.display(next.display)?;
                if let Err(err) = next.save() {
                    self.awake.display(display)?;
                    return Err(err);
                }
                self.config = next;
            }
            0 => self.awake.select(
                (!self.awake.active()).then(|| self.default_awake()),
                display,
            )?,
            2..=8 => {
                let choice = awake::duration(cmd - 2);
                self.awake.select(
                    (!self.awake.active() || self.awake.last != choice).then_some(choice),
                    display,
                )?;
            }
            9 => self.awake.select(None, display)?,
            10 => {
                let end = u64::try_from(arg)
                    .ok()
                    .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
                    .ok_or("无效的唤醒截止时刻。")?;
                self.awake
                    .select(Some(awake::Choice::Until(end)), display)?;
            }
            _ => return Ok(()),
        }
        self.refresh(hwnd)
    }

    unsafe fn show_search(&mut self, hwnd: HWND, anchor: HWND) -> Result<()> {
        if self.search.is_none() {
            self.search = Some(search::Window::new(
                hwnd,
                &self.config,
                self.app_index.clone(),
            )?);
        }
        self.search.as_ref().unwrap().show(anchor, &self.config)
    }

    unsafe fn show_launcher(&mut self, hwnd: HWND, anchor: HWND) -> Result<()> {
        if self.launcher.is_none() {
            self.launcher = Some(panel::Window::new(hwnd, &self.config)?);
        }
        self.launcher.as_ref().unwrap().show(anchor, &self.config)
    }

    unsafe fn show_tray(&mut self, hwnd: HWND, tab: Tab) -> Result<()> {
        if self.window.is_none() {
            self.window = Some(Window::new(hwnd, self.clipboard.clone())?);
        }
        self.refresh(hwnd)?;
        self.window.as_ref().unwrap().show(icon_rect(hwnd), tab)
    }
}

pub unsafe fn state(hwnd: HWND) -> *mut Resident {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Resident
}

unsafe fn icon(hwnd: HWND, awake: &Awake) -> NOTIFYICONDATAW {
    let mut n: NOTIFYICONDATAW = zeroed();
    n.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    n.hWnd = hwnd;
    n.uID = 1;
    n.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP;
    n.hIcon = LoadIconW(GetModuleHandleW(null()), 1 as _);
    n.uCallbackMessage = CALLBACK;
    let tip = if awake.active() {
        match awake.countdown() {
            Some(left) => format!("{TITLE} · 剩余 {left}"),
            None => format!("{TITLE} · 永久唤醒"),
        }
    } else {
        TITLE.into()
    };
    let tip = wide(&tip);
    n.szTip[..tip.len()].copy_from_slice(&tip);
    n
}

unsafe fn icon_rect(hwnd: HWND) -> RECT {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: 1,
        guidItem: zeroed(),
    };
    let mut rect = zeroed();
    if Shell_NotifyIconGetRect(&id, &mut rect) < 0 {
        let mut pt = zeroed();
        GetCursorPos(&mut pt);
        rect = RECT {
            left: pt.x,
            right: pt.x,
            top: pt.y,
            bottom: pt.y,
        };
    }
    rect
}

unsafe fn add_icon(n: &mut NOTIFYICONDATAW) -> bool {
    if Shell_NotifyIconW(NIM_ADD, n) == 0 {
        return false;
    }
    n.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    if Shell_NotifyIconW(NIM_SETVERSION, n) == 0 {
        Shell_NotifyIconW(NIM_DELETE, n);
        return false;
    }
    true
}

pub unsafe fn post(hwnd: HWND, action: Action) {
    PostMessageW(hwnd, DISPATCH, action.index(), 0);
}

pub unsafe fn post_from_search(hwnd: HWND, action: Action) {
    PostMessageW(hwnd, DISPATCH, action.index(), 1);
}

unsafe fn dismiss_popups(resident: &Resident) {
    if let Some(window) = &resident.window {
        window.hide();
    }
    if let Some(search) = &resident.search {
        search.hide();
    }
    if let Some(launcher) = &resident.launcher {
        launcher.hide();
    }
    ReleaseCapture();
}

unsafe fn open_binding(hwnd: HWND, binding: &Binding, path: &str) -> Result<()> {
    let ptr = state(hwnd);
    dismiss_popups(&*ptr);
    (*ptr).busy = true;
    let result = binding.validate().and_then(|_| system::open(hwnd, path));
    (*ptr).busy = false;
    result
}

unsafe fn run_direct(hwnd: HWND, key: char) -> Result<()> {
    let ptr = state(hwnd);
    (*ptr).capture_external();
    dismiss_popups(&*ptr);
    let binding = (*ptr).config.binding(key);
    match &binding {
        Binding::None => Ok(()),
        Binding::Builtin(action) => {
            post(hwnd, *action);
            Ok(())
        }
        Binding::Exe(path) | Binding::Dir(path) | Binding::Url(path) => {
            open_binding(hwnd, &binding, path)
        }
    }
}

unsafe fn dispatch(hwnd: HWND, action: Action, from_search: bool) -> Result<()> {
    let ptr = state(hwnd);
    if (*ptr).busy {
        return Ok(());
    }
    if (*ptr).recorder.is_active()
        && matches!(
            action,
            Action::Capture
                | Action::Record
                | Action::Ocr
                | Action::Color
                | Action::Settings
                | Action::ClipboardSettings
                | Action::Clipboard
                | Action::Search
                | Action::Launcher
        )
    {
        return Ok(());
    }
    if from_search {
        // 搜索框触发工具（如剪贴板历史）时沿用唤起前冻结的外部目标窗口
        (*ptr).clipboard_target = (*ptr).search_target;
    } else {
        (*ptr).capture_external();
    }
    let foreground = GetForegroundWindow();
    let menu_anchor = std::mem::replace(&mut (*ptr).menu_anchor, null_mut());
    let anchor = if from_search {
        (*ptr)
            .search_target
            .map_or(foreground, paste::Target::window)
    } else if menu_anchor.is_null() {
        foreground
    } else {
        menu_anchor
    };
    if action == Action::Search
        && (*ptr)
            .search
            .as_ref()
            .is_some_and(|s| IsWindowVisible(s.hwnd) != 0 && GetForegroundWindow() == s.hwnd)
    {
        dismiss_popups(&*ptr);
        return Ok(());
    }
    dismiss_popups(&*ptr);
    if matches!(action, Action::Settings | Action::ClipboardSettings) {
        history::close();
        return settings::show(hwnd, ptr, anchor, action == Action::ClipboardSettings);
    }
    if action == Action::QuickClip {
        return quick_clip::ui::open(hwnd);
    }
    if action == Action::Record {
        history::close();
        DwmFlush();
        let clipboard = (*ptr).clipboard.clone();
        let result = (*ptr)
            .recorder
            .start(hwnd, &mut (*ptr).config, clipboard, None);
        let _ = (*ptr).refresh(hwnd);
        return result;
    }
    (*ptr).busy = true;
    let mut switch_record = None;
    let result = match action {
        Action::Capture | Action::Ocr | Action::Color => {
            history::close();
            DwmFlush();
            run_with(
                match action {
                    Action::Ocr => Mode::Ocr,
                    Action::Color => Mode::Color,
                    _ => Mode::Capture,
                },
                None,
            )
            .map(|outcome| {
                if let CaptureOutcome::SwitchToRecord(area) = outcome {
                    switch_record = Some(area);
                }
            })
        }
        Action::Record | Action::QuickClip | Action::Settings | Action::ClipboardSettings => unreachable!(),
        Action::Clipboard => {
            (*ptr).cancel_paste(hwnd);
            let target = (*ptr).clipboard_target;
            let anchor = target.map_or(anchor, paste::Target::window);
            history::show(
                hwnd,
                anchor,
                (*ptr).clipboard.clone(),
                move || post(hwnd, Action::ClipboardSettings),
                move |sequence, form| match paste::Pending::begin(target, sequence, form, &(*state(hwnd)).config) {
                    Ok(pending) => {
                        if SetTimer(hwnd, PASTE_TIMER, 35, None) == 0 {
                            notice(hwnd, paste::MANUAL);
                            return Err(paste::MANUAL.into());
                        }
                        (*state(hwnd)).pending_paste = Some(pending);
                        Ok(())
                    }
                    Err(error) => {
                        notice(hwnd, paste::MANUAL);
                        Err(error)
                    }
                },
            )
        }
        Action::Awake => (*ptr).show_tray(hwnd, Tab::Awake),
        Action::Search => {
            (*ptr).search_target = (*ptr).clipboard_target;
            (*ptr).show_search(hwnd, anchor)
        }
        Action::Launcher => (*ptr).show_launcher(hwnd, anchor),
        Action::Desktop => system::desktop(),
        Action::Lock => {
            use windows_sys::Win32::System::Shutdown::LockWorkStation;
            if LockWorkStation() == 0 {
                Err("无法锁定工作站。".into())
            } else {
                Ok(())
            }
        }
        Action::Quit => {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
            Ok(())
        }
    };
    (*ptr).busy = false;
    if let (Ok(()), Some(area)) = (&result, switch_record) {
        DwmFlush();
        let clipboard = (*ptr).clipboard.clone();
        (*ptr)
            .recorder
            .start(hwnd, &mut (*ptr).config, clipboard, Some(area))?;
        let _ = (*ptr).refresh(hwnd);
        return Ok(());
    }
    result
}

unsafe fn key_action(hwnd: HWND, key: char, edit: bool) -> Result<()> {
    let ptr = state(hwnd);
    if (*ptr).busy {
        return Ok(());
    }
    let Some(panel) = (*ptr).launcher.as_ref() else {
        return Ok(());
    };
    if IsWindowVisible(panel.hwnd) == 0 {
        return Ok(());
    }
    let binding = (*ptr).config.binding(key);
    if edit {
        let label = (*ptr).config.labels.get(&key).cloned().unwrap_or_default();
        let panel_hwnd = panel.hwnd;
        if let Err(err) = panel.editing(true) {
            panel.editing(false)?;
            return Err(err);
        }
        (*ptr).busy = true;
        let result = panel::edit(panel_hwnd, key, binding, label);
        (*ptr).busy = false;
        let panel = (*ptr).launcher.as_ref().unwrap();
        panel.editing(false)?;
        if let Some((binding, label)) = result? {
            let mut next = (*ptr).config.clone();
            next.bindings.insert(key, binding);
            if label.is_empty() {
                next.labels.remove(&key);
            } else {
                next.labels.insert(key, label);
            }
            next.save()?;
            (*ptr).config = next;
            (*ptr).hotkey.sync_direct(hwnd, &(*ptr).config);
            panel.update(&(*ptr).config)?;
        }
        return Ok(());
    }
    match binding {
        Binding::None => Ok(()),
        Binding::Builtin(action) => dispatch(hwnd, action, false),
        Binding::Exe(ref path) | Binding::Dir(ref path) | Binding::Url(ref path) => {
            open_binding(hwnd, &binding, path)
        }
    }
}

unsafe fn menu(hwnd: HWND, point: POINT) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        show_error(hwnd, "无法创建托盘菜单。");
        return;
    }
    enum MenuCmd {
        Action(Action),
        RecordPause,
        RecordMute,
        RecordStop,
        RecordCancel,
    }
    let ptr = state(hwnd);
    let mut items: Vec<(MenuCmd, String)> = Vec::new();
    if let Some(rec) = (*ptr).recorder.status() {
        match rec.phase {
            RecordPhase::Recording | RecordPhase::Paused => {
                items.push((
                    MenuCmd::RecordPause,
                    if rec.phase == RecordPhase::Paused {
                        "继续录屏".into()
                    } else {
                        "暂停录屏".into()
                    },
                ));
                if rec.has_audio {
                    items.push((
                        MenuCmd::RecordMute,
                        if rec.muted {
                            "恢复音频".into()
                        } else {
                            "临时静音".into()
                        },
                    ));
                }
                items.push((MenuCmd::RecordStop, "停止并保存录屏".into()));
                items.push((MenuCmd::RecordCancel, "放弃本次录屏".into()));
            }
            RecordPhase::Prepare | RecordPhase::Countdown => {
                items.push((MenuCmd::RecordCancel, "取消录屏准备".into()));
            }
            RecordPhase::Finalizing => {}
        }
    } else {
        items.push((MenuCmd::Action(Action::Record), "屏幕录制".into()));
    }
    items.push((MenuCmd::Action(Action::QuickClip), "快速剪辑".into()));
    for action in [Action::Search, Action::Launcher, Action::Settings, Action::Quit] {
        let label = match action {
            Action::Search => "打开灵键搜索",
            Action::Launcher => "打开灵键面板",
            _ => action.name(),
        };
        items.push((MenuCmd::Action(action), label.into()));
    }
    for (index, (_, label)) in items.iter().enumerate() {
        AppendMenuW(menu, MF_STRING, index + 1, wide(label).as_ptr());
    }
    let previous = GetForegroundWindow();
    (*ptr).capture_external();
    SetForegroundWindow(hwnd);
    let choice = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        point.x,
        point.y,
        0,
        hwnd,
        null(),
    );
    DestroyMenu(menu);
    if let Some((cmd, _)) = items.get((choice as usize).wrapping_sub(1)) {
        match cmd {
            MenuCmd::Action(action) => {
                (*ptr).menu_anchor = previous;
                post(hwnd, *action);
            }
            MenuCmd::RecordPause => {
                PostMessageW(hwnd, RECORD_ACTION, 1, 0);
            }
            MenuCmd::RecordStop => {
                PostMessageW(hwnd, RECORD_ACTION, 2, 0);
            }
            MenuCmd::RecordCancel => {
                PostMessageW(hwnd, RECORD_ACTION, 3, 0);
            }
            MenuCmd::RecordMute => {
                PostMessageW(hwnd, RECORD_ACTION, 4, 0);
            }
        }
    }
    PostMessageW(hwnd, WM_NULL, 0, 0);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let ptr = state(hwnd);
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    match msg {
        DISPATCH => {
            if let Some((action, _, _)) = Action::ALL.get(w) {
                if let Err(err) = dispatch(hwnd, *action, l != 0) {
                    show_error(hwnd, &err);
                }
            }
        }
        RUN_KEY | EDIT_KEY => {
            if let Some(key) =
                char::from_u32(w as u32).filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                if let Err(err) = key_action(hwnd, key, msg == EDIT_KEY) {
                    show_error(hwnd, &err);
                }
            }
        }
        CHANGE_TAB if !(*ptr).handoff_quiescing() => {
            if let (Some(tab), Some(window)) = (Tab::ALL.get(w).copied(), &(*ptr).window) {
                if tab != window.tab() {
                    let mut next = (*ptr).config.clone();
                    next.tray_last_tab = tab;
                    let result = (|| {
                        if next != (*ptr).config {
                            next.save()?;
                            (*ptr).config = next;
                        }
                        window.set_tab(tab)
                    })();
                    if let Err(err) = result {
                        show_error(hwnd, &err);
                    }
                }
            }
        }
        POPUP_BLUR => {
            let mut pt = zeroed();
            GetCursorPos(&mut pt);
            let rect = icon_rect(hwnd);
            if GetAsyncKeyState(VK_LBUTTON as i32) < 0 && PtInRect(&rect, pt) != 0 {
                SetTimer(hwnd, BLUR_TIMER, 450, None);
            } else if let Some(window) = &(*ptr).window {
                window.hide();
            }
        }
        AWAKE_ACTION if !(*ptr).handoff_quiescing() => {
            if let Err(err) = (*ptr).awake_action(hwnd, w, l) {
                show_error(hwnd, &err);
            }
        }
        RECORD_ACTION => {
            let res = match w {
                1 => (*ptr).recorder.toggle_pause(),
                2 => (*ptr).recorder.stop(hwnd),
                3 => (*ptr).recorder.cancel(hwnd),
                4 => (*ptr).recorder.toggle_mute(),
                _ => Ok(()),
            };
            if let Err(err) = res {
                show_error(hwnd, &err);
            }
            let _ = (*ptr).refresh(hwnd);
        }
        RECORD_NOTIFY => {
            if let Err(err) = (*ptr).recorder.handle_message(hwnd, w, l) {
                show_error(hwnd, &err);
            }
            let _ = (*ptr).refresh(hwnd);
        }
        SWITCH_CAPTURE => {
            if !(*ptr).busy {
                let area = (*ptr).recorder.take_capture_area();
                (*ptr).busy = true;
                history::close();
                DwmFlush();
                let outcome = run_with(Mode::Capture, area);
                (*ptr).busy = false;
                match outcome {
                    Ok(CaptureOutcome::Done) => {}
                    Ok(CaptureOutcome::SwitchToRecord(area)) => {
                        DwmFlush();
                        let clipboard = (*ptr).clipboard.clone();
                        if let Err(err) =
                            (*ptr)
                                .recorder
                                .start(hwnd, &mut (*ptr).config, clipboard, Some(area))
                        {
                            show_error(hwnd, &err);
                        }
                    }
                    Err(err) => show_error(hwnd, &err),
                }
                let _ = (*ptr).refresh(hwnd);
            }
        }
        RENDER_ERROR => show_error(hwnd, "无法绘制灵键面板。"),
        WM_TIMER => match Timer::from_id(w) {
            Some(Timer::Blur) => {
                KillTimer(hwnd, BLUR_TIMER);
                if let Some(window) = &(*ptr).window {
                    window.hide();
                }
            }
            Some(Timer::Record) => {
                if let Err(err) = (*ptr).recorder.on_timer(hwnd) {
                    show_error(hwnd, &err);
                }
                let _ = (*ptr).refresh(hwnd);
            }
            Some(Timer::Admin) => (*ptr).elevation_tick(hwnd),
            Some(Timer::Paste) => {
                if let Some(pending) = &(*ptr).pending_paste {
                    match pending.tick() {
                        Ok(false) => {}
                        result => {
                            KillTimer(hwnd, PASTE_TIMER);
                            (*ptr).pending_paste = None;
                            if result.is_err() {
                                notice(hwnd, paste::MANUAL);
                            }
                        }
                    }
                } else {
                    KillTimer(hwnd, PASTE_TIMER);
                }
            }
            Some(Timer::Awake) => {
                let resident = &mut *ptr;
                if resident.awake.active() {
                    let result = resident.awake.tick().and_then(|_| resident.refresh(hwnd));
                    let first_error = result.is_err() && !resident.timer_error;
                    resident.timer_error = result.is_err();
                    if first_error {
                        if let Err(err) = result {
                            show_error(hwnd, &err);
                        }
                    }
                } else if (*ptr)
                    .window
                    .as_ref()
                    .is_some_and(|window| window.visible())
                {
                    if let Err(err) = (*ptr).refresh(hwnd) {
                        show_error(hwnd, &err);
                    }
                }
            }
            None => return DefWindowProcW(hwnd, msg, w, l),
        },
        WM_CLOSE => {
            if (*ptr).busy {
                return 0;
            }
            match settings::close_for_exit((*ptr).settings) {
                Ok(true) => {}
                Ok(false) => return 0,
                Err(err) => {
                    show_error(hwnd, &err);
                    return 0;
                }
            }
            quick_clip::ui::close();
            (*ptr).recorder.shutdown(hwnd);
            if (*ptr).awake.active() {
                if let Err(err) = (*ptr).awake.select(None, false) {
                    show_error(hwnd, &err);
                    return 0;
                }
            }
            (*ptr).window.take();
            (*ptr).search.take();
            (*ptr).launcher.take();
            (*ptr).stop_listening(hwnd);
            DestroyWindow(hwnd);
        }
        WM_HOTKEY => {
            let recording = (*ptr).hotkey.recording;
            if !recording.is_null() {
                SendMessageW(recording, msg, w, l);
            } else if (*ptr).recorder.handle_hotkey(hwnd, w as i32) {
                let _ = (*ptr).refresh(hwnd);
            } else if !(*ptr).busy && w != 0 {
                if w == (*ptr).hotkey.ids[0] as usize {
                    post(hwnd, Action::Capture);
                } else if w == (*ptr).hotkey.ids[1] as usize {
                    (*ptr).capture_external();
                    post(hwnd, Action::Search);
                } else if w == (*ptr).hotkey.ids[2] as usize {
                    (*ptr).capture_external();
                    post(hwnd, Action::Launcher);
                } else if w == (*ptr).hotkey.ids[3] as usize {
                    post(hwnd, Action::Record);
                } else if w == (*ptr).hotkey.ids[4] as usize {
                    post(hwnd, Action::QuickClip);
                } else if let Some(key) = (*ptr).hotkey.direct_key(w as i32) {
                    if let Err(err) = run_direct(hwnd, key) {
                        show_error(hwnd, &err);
                    }
                }
            }
        }
        CALLBACK if !(*ptr).busy => match l as u16 as u32 {
            NIN_SELECT | NIN_KEYSELECT => {
                KillTimer(hwnd, BLUR_TIMER);
                if let Some(window) = (*ptr).window.as_ref().filter(|window| window.visible()) {
                    window.hide();
                } else {
                    (*ptr).capture_external();
                    let tab = (*ptr)
                        .config
                        .tray_tab_mode
                        .unwrap_or((*ptr).config.tray_last_tab);
                    if let Err(err) = (*ptr).show_tray(hwnd, tab) {
                        show_error(hwnd, &err);
                    }
                }
            }
            WM_CONTEXTMENU => {
                let (x, y) = crate::ui::shell::point(w as LPARAM);
                let point = if x == -1 && y == -1 {
                    let rect = icon_rect(hwnd);
                    POINT {
                        x: rect.left,
                        y: rect.top,
                    }
                } else {
                    POINT { x, y }
                };
                menu(hwnd, point)
            }
            _ => {}
        },
        WM_CLIPBOARDUPDATE if (*ptr).listening => crate::tools::clipboard::monitor::notify(),
        WM_DESTROY => {
            (*ptr).stop_listening(hwnd);
            KillTimer(hwnd, AWAKE_TIMER);
            pin::close_all();
            ocr::close_all();
            translate::close_all();
            quick_clip::ui::close();
            (*ptr).hotkey.unregister(hwnd);
            Shell_NotifyIconW(NIM_DELETE, &icon(hwnd, &(*ptr).awake));
            PostQuitMessage(0);
        }
        _ if msg >= 0xc000 && msg == RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) => {
            if !add_icon(&mut icon(hwnd, &(*ptr).awake)) {
                show_error(hwnd, "无法重建托盘图标。");
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

unsafe fn complete_elevation(arrival: &handoff::Arrival, config: &mut Config) -> Result<()> {
    let run = settings::startup::snapshot()?;
    let mut upgrade = None;
    let mut kept_normal = false;
    let mut next = config.clone();
    next.run_as_admin = true;
    let result = (|| {
        if run.is_some() {
            upgrade = scheduler::enable(arrival.copy, arrival.deadline)?;
            if upgrade.is_none() {
                settings::startup::set(true)?;
                kept_normal = true;
            }
        }
        next.save()?;
        arrival.acknowledge()
    })();
    if let Err(error) = result {
        let error = if let Some(upgrade) = upgrade { upgrade.rollback(error) } else { error };
        let mut errors = vec![error];
        if kept_normal {
            if let Err(error) = settings::startup::restore(run) {
                errors.push(error);
            }
        }
        if let Err(error) = config.save() {
            errors.push(error);
        }
        return Err(errors.join(" / "));
    }
    *config = next;
    Ok(())
}

pub(crate) unsafe fn scheduled_resident() -> Result<()> {
    if !security::elevated()? || !security::protected_path(&security::process_path(windows_sys::Win32::System::Threading::GetCurrentProcess())?)? {
        return Err("管理员自启程序路径或权限验证失败。".into());
    }
    resident_impl(None, false, true)
}

pub unsafe fn resident(arrival: Option<handoff::Arrival>, normal_autostart: bool) -> Result<()> {
    resident_impl(arrival, normal_autostart, false)
}

unsafe fn resident_impl(arrival: Option<handoff::Arrival>, normal_autostart: bool, scheduled: bool) -> Result<()> {
    if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
        return Err(format!(
            "无法设置 DPI 模式：{}",
            std::io::Error::last_os_error()
        ));
    }
    let class = wide(TRAY_CLASS);
    let open_existing = || {
        let existing = FindWindowW(class.as_ptr(), null());
        if !existing.is_null() {
            post(existing, Action::Search);
        }
    };
    let _gate = if arrival.is_none() {
        let Some(gate) = handoff::gate()? else {
            open_existing();
            return Ok(());
        };
        Some(gate)
    } else {
        None
    };
    let Some(lock) = handoff::instance()? else {
        if arrival.is_some() {
            return Err("新实例无法取得单实例锁。".into());
        }
        open_existing();
        return Ok(());
    };
    let _apartment = system::Apartment::enter()?;
    LAST_EXTERNAL.with(|slot| slot.set(paste::Target::capture(GetForegroundWindow())));
    let focus_hook = SetWinEventHook(
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_FOREGROUND,
        null_mut(),
        Some(foreground_event),
        0,
        0,
        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
    );
    if focus_hook.is_null() {
        return Err("无法监听外部窗口焦点。".into());
    }
    let _focus_hook = ForegroundHook(focus_hook);
    let config = Config::load()?;
    if scheduled && !config.run_as_admin {
        return Ok(());
    }
    if arrival.is_none() {
        ocr::cleanup();
    }
    let instance = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 {
        return Err("无法注册托盘窗口。".into());
    }
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class.as_ptr(),
        wide(TITLE).as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        return Err("无法创建托盘窗口。".into());
    }
    let capacity = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
        config.clipboard_limit_mb as u64 * 1024 * 1024,
    ));
    let clipboard =
        match crate::tools::clipboard::service::Library::start(&config, capacity.clone()) {
            Ok(library) => library,
            Err(error) => {
                DestroyWindow(hwnd);
                return Err(error);
            }
        };
    let capture = clipboard.clone();
    if let Err(error) = crate::tools::clipboard::monitor::start(capacity, move |entry, source| {
        capture.ingest(entry, source)
    }) {
        DestroyWindow(hwnd);
        return Err(error);
    }
    if AddClipboardFormatListener(hwnd) == 0 {
        DestroyWindow(hwnd);
        return Err("无法注册剪贴板监听。".into());
    }
    let mut resident = Box::new(Resident {
        clipboard,
        hotkey: State::register(hwnd, &config),
        config,
        awake: Awake::default(),
        recorder: record::Controller::default(),
        settings: null_mut(),
        window: None,
        app_index: std::sync::Arc::new(search::apps::AppIndex::start()),
        search: None,
        launcher: None,
        busy: false,
        menu_anchor: null_mut(),
        timer_error: false,
        clipboard_target: None,
        search_target: None,
        pending_paste: None,
        listening: true,
        instance: Some(lock),
        elevation: None,
    });
    let ptr = &mut *resident as *mut Resident;
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
    if SetTimer(hwnd, AWAKE_TIMER, 1000, None) == 0 {
        DestroyWindow(hwnd);
        return Err("无法启动唤醒计时器。".into());
    }
    let mut n = icon(hwnd, &(*ptr).awake);
    let warning = resident.hotkey_warning();
    if let Some(warning) = &warning {
        n.uFlags |= NIF_INFO;
        let title = wide(TITLE);
        let description = wide(warning);
        n.szInfoTitle[..title.len()].copy_from_slice(&title);
        let len = description.len().min(n.szInfo.len() - 1);
        n.szInfo[..len].copy_from_slice(&description[..len]);
    }
    if !add_icon(&mut n) {
        DestroyWindow(hwnd);
        return Err("添加通知区域图标失败。".into());
    }
    if let Some(arrival) = arrival.as_ref() {
        let result = if resident.failed_primary_hotkeys().is_empty() {
            complete_elevation(arrival, &mut resident.config)
        } else {
            Err(format!("新实例无法注册全部主热键。{}", warning.as_deref().unwrap_or_default()))
        };
        if let Err(error) = result {
            DestroyWindow(hwnd);
            return Err(error);
        }
        ocr::cleanup();
    }
    if security::elevated()? && resident.config.run_as_admin {
        match scheduler::status() {
            Ok(crate::scheduler_xml::StartupTask::OtherCopy) => notice(hwnd, "管理员自启使用另一个受保护副本，请在设置中查看路径。"),
            Err(error) => notice(hwnd, &error),
            _ => {}
        }
    }
    if !normal_autostart && resident.config.run_as_admin && !security::elevated()? {
        if let Err(error) = resident.request_elevation(hwnd, false) {
            notice(hwnd, &error);
        }
    }
    if !resident.elevation_pending() {
        search::everything::start_installed(resident.config.launch_everything);
    }
    let mut msg = zeroed();
    let result = loop {
        match GetMessageW(&mut msg, null_mut(), 0, 0) {
            -1 => break Err(format!("消息循环失败：{}", std::io::Error::last_os_error())),
            0 => break Ok(()),
            _ => {
                let settings = (*ptr).settings;
                if !settings.is_null()
                    && (*ptr).hotkey.recording.is_null()
                    && IsDialogMessageW(settings, &msg) != 0
                {
                    continue;
                }
                if ocr::handle_dialog_message(&msg) {
                    continue;
                }
                if translate::handle_message(&msg) {
                    continue;
                }
                if quick_clip::ui::handle_message(&msg) {
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    };
    let awake_result = if (*ptr).awake.active() {
        (*ptr).awake.select(None, false)
    } else {
        Ok(())
    };
    if IsWindow(hwnd) != 0 {
        (*ptr).window.take();
        (*ptr).search.take();
        (*ptr).launcher.take();
        (*ptr).stop_listening(hwnd);
        DestroyWindow(hwnd);
    }
    awake_result.and(result)
}
