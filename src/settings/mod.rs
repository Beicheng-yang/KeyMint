pub(crate) mod startup;

use crate::{
    app::{
        scheduler, security, system,
        tray::{self, Resident},
    },
    core::{
        binding::Action,
        config::{
            self, effective_record_fps, DirectMods, PasteKey, RecordAudio, RecordFormat, Tab,
            AWAKE_MINUTES, RECORD_COUNTDOWNS, RECORD_FPS_GIF, RECORD_FPS_MP4,
        },
        gfx::{Area, Surface},
        hotkey::{Shortcut, DEFAULT, MODS, RECORD_DEFAULT, SEARCH_DEFAULT},
        win::*,
    },
    panel_layout::KEYS,
    tools::{
        clipboard::{service, window as history},
        ocr,
    },
    ui::{
        controls::*,
        form::{self, Form},
        icons, shell,
    },
};
use std::cell::{Cell, RefCell};
use windows_sys::Win32::{
    System::SystemServices::SS_CENTERIMAGE,
    UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED},
};

const W: i32 = 720;
const H: i32 = 520;
const TITLES: [&str; 6] = [
    "通用",
    "快捷键与键位",
    "截图与识字",
    "剪贴板",
    "保持唤醒",
    "录屏",
];
const NAV: i32 = 100;
const MINIMIZE: i32 = 110;
const AUTOSTART: i32 = 111;
const TAB: i32 = 120;
const CONFIG_DIR: i32 = 124;
const RUN_ADMIN: i32 = 125;
const RUN_LEVEL: i32 = 126;
const STARTUP_STATE: i32 = 127;
const EVERYTHING: i32 = 128;
const EVERYTHING_STATE: i32 = 129;
const RECORD: i32 = 130;
const CLEAR: i32 = 210;
const RESET: i32 = 220;
const MANAGE: i32 = 229;
const REC_START: i32 = 230;
const REC_DIR: i32 = 231;
const REC_BROWSE: i32 = 232;
const REC_OPEN: i32 = 233;
const REC_FORMAT: i32 = 240;
const REC_FPS: i32 = 245;
const REC_COUNTDOWN: i32 = 250;
const REC_AUDIO: i32 = 255;
const REC_AUTO_COPY: i32 = 260;
const REC_CURSOR_RIPPLE: i32 = 261;
const REC_TITLE: i32 = 262;
const REC_SUBTITLE: i32 = 263;
const OCR_CLEAR: i32 = 140;
const OCR_PATH: i32 = 141;
const OCR_STATUS: i32 = 142;
const CLIP_PATH: i32 = 150;
const CLIP_BROWSE: i32 = 151;
const CLIP_OPEN: i32 = 152;
const CLIP_SAVE: i32 = 153;
const CAPACITY: i32 = 160;
const CLIP_LIMIT: i32 = 165;
const LIMIT_SAVE: i32 = 166;
const SKIP: i32 = 167;
const CLIP_USED: i32 = 168;
const CLIP_CLEAR: i32 = 169;
const CLIP_NOTE: i32 = 181;
const AWAKE_DURATION: i32 = 170;
const AWAKE_DISPLAY: i32 = 177;
const AWAKE_STATE: i32 = 178;
const AWAKE_NOW: i32 = 179;
const STATUS: i32 = 180;
const CLOCK: usize = 1;
const HOVER: usize = 2;
const RECORDED: u32 = WM_APP + 1;
const WINDOW_TITLE: i32 = 190;
const VERSION_LABEL: i32 = 191;
const PAGE_TITLE: i32 = 192;
const DIRECT_MODS: i32 = 200;
const DIRECT_HINT: i32 = 204;
const DIRECT_STATUS: i32 = 205;
const RULE_NAME: i32 = 270;
const RULE_KEY: i32 = 271;
const RULE_SAVE: i32 = 274;
const RULE_DELETE: i32 = 275;
const RULE_PREV: i32 = 276;
const RULE_NEXT: i32 = 277;
const RULE_CURRENT: i32 = 278;
const RULE_FOLLOWING: i32 = 279;
const CHROME: u32 = 0xFFEEF4F2;
const CONTENT: u32 = 0xFFF5F8F7;
const ERROR_TEXT: u32 = 0xFFAD2929;
const CAPACITIES: [u32; 5] = [256, 512, 1024, 2048, 5120];

struct Settings {
    owner: HWND,
    anchor: HWND,
    app: *mut Resident,
    page: Cell<usize>,
    brushes: [HBRUSH; 3],
    status_color: Cell<u32>,
    record: Cell<Option<usize>>,
    button_proc: Cell<WNDPROC>,
    autorun: Cell<bool>,
    elevated: bool,
    rule_index: Cell<usize>,
    rule_key: Cell<PasteKey>,
    form: RefCell<Option<Form>>,
    backgrounds: RefCell<[Option<Background>; TITLES.len()]>,
    redraw_frozen: Cell<bool>,
    in_command: Cell<bool>,
    quit_pending: Cell<bool>,
    on_close: Cell<Option<Action>>,
}

struct Background {
    dpi: u32,
    surface: Surface,
}

struct Init {
    settings: *mut Settings,
    result: Result<()>,
}

struct RedrawGuard<'a> {
    hwnd: HWND,
    frozen: &'a Cell<bool>,
}

impl Drop for RedrawGuard<'_> {
    fn drop(&mut self) {
        self.frozen.set(false);
        unsafe {
            SendMessageW(self.hwnd, WM_SETREDRAW, 1, 0);
            RedrawWindow(
                self.hwnd,
                null(),
                null_mut(),
                RDW_ERASE | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
    }
}

struct CommandGuard<'a>(&'a Settings);

impl Drop for CommandGuard<'_> {
    fn drop(&mut self) {
        self.0.in_command.set(false);
        if self.0.quit_pending.replace(false) {
            unsafe { PostMessageW(self.0.owner, WM_CLOSE, 0, 0) };
        }
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        for brush in self.brushes {
            unsafe {
                DeleteObject(brush);
            }
        }
    }
}

impl Settings {
    fn enter_command(&self) -> Option<CommandGuard<'_>> {
        if self.in_command.replace(true) {
            return None;
        }
        Some(CommandGuard(self))
    }

    unsafe fn init(&self, hwnd: HWND) -> Result<()> {
        let _guard = self.enter_command().unwrap();
        SetWindowTextW(hwnd, wide("灵键 KeyMint · 设置中心").as_ptr());
        self.autorun.set(startup::enabled()?);
        let mut f = Form::new(hwnd, CHROME)?;
        f.placement(self.anchor, W, H)?;
        form::round(hwnd, f.dpi);
        self.form.replace(Some(f));
        self.layout_shell();
        self.layout_page();
        if SetTimer(hwnd, CLOCK, 1000, None) == 0 || SetTimer(hwnd, HOVER, 40, None) == 0 {
            return Err("无法启动设置中心计时器。".into());
        }
        Ok(())
    }

    unsafe fn report(&self, hwnd: HWND, status: &str, color: u32) {
        self.status_color.set(color);
        let control = GetDlgItem(hwnd, STATUS);
        if !control.is_null() && (!status.is_empty() || GetWindowTextLengthW(control) != 0) {
            SetWindowTextW(control, wide(status).as_ptr());
            InvalidateRect(control, null(), 1);
        }
    }

    unsafe fn freeze_redraw(&self, hwnd: HWND) -> Option<RedrawGuard<'_>> {
        // DefWindowProc changes WS_VISIBLE for WM_SETREDRAW.
        if self.redraw_frozen.get() || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return None;
        }
        self.redraw_frozen.set(true);
        SendMessageW(hwnd, WM_SETREDRAW, 0, 0);
        Some(RedrawGuard {
            hwnd,
            frozen: &self.redraw_frozen,
        })
    }

    unsafe fn layout_shell(&self) {
        let form = self.form.borrow();
        let f = form.as_ref().unwrap();
        f.control(
            WINDOW_TITLE,
            "STATIC",
            "灵键 KeyMint",
            SS_CENTERIMAGE,
            (39, 0, 200, 31),
        );
        f.button(MINIMIZE, "−", (628, 0, 46, 31));
        f.button(IDCANCEL, "×", (674, 0, 46, 31));
        for (i, title) in TITLES.into_iter().enumerate() {
            f.button(NAV + i as i32, title, (8, 40 + i as i32 * 44, 152, 40));
        }
        f.control(
            VERSION_LABEL,
            "STATIC",
            concat!("v", env!("CARGO_PKG_VERSION")),
            SS_CENTERIMAGE,
            (16, 488, 130, 22),
        );
        let title = f.heading(TITLES[self.page.get()], (192, 44, 504, 34));
        SetWindowLongPtrW(title, GWLP_ID, PAGE_TITLE as isize);
        f.control(STATUS, "STATIC", "", SS_CENTERIMAGE, (192, 458, 504, 34));
    }

    unsafe fn layout_page(&self) {
        let form = self.form.borrow();
        let f = form.as_ref().unwrap();
        let cfg = &(*self.app).config;
        match self.page.get() {
            0 => {
                f.label("开机自启", (208, 94, 360, 27));
                f.button(AUTOSTART, "开机自启", (644, 98, 36, 20));
                f.control(STARTUP_STATE, "STATIC", "", SS_CENTERIMAGE, (208, 122, 472, 21));
                f.label("以管理员身份启动", (208, 159, 360, 27));
                f.button(RUN_ADMIN, "以管理员身份启动", (644, 163, 36, 20));
                f.control(RUN_LEVEL, "STATIC", "", SS_CENTERIMAGE, (208, 187, 472, 21));
                f.label("启动时自动拉起 Everything", (208, 222, 360, 27));
                f.button(EVERYTHING, "启动时自动拉起 Everything", (644, 226, 36, 20));
                f.control(EVERYTHING_STATE, "STATIC", "", SS_CENTERIMAGE, (208, 250, 472, 21));
                self.update_everything(f.hwnd);
                f.label("托盘左键默认页", (208, 291, 450, 26));
                for (i, title) in ["记住上次", "快捷工具", "保持唤醒", "近期剪贴板"]
                    .into_iter()
                    .enumerate()
                {
                    f.button(TAB + i as i32, title, (208 + i as i32 * 120, 318, 112, 28));
                }
                f.label(
                    concat!("关于灵键 KeyMint  v", env!("CARGO_PKG_VERSION")),
                    (208, 374, 470, 28),
                );
                let dir = config::directory()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|e| e);
                f.control(
                    0,
                    "EDIT",
                    &dir,
                    WS_TABSTOP | ES_READONLY as u32 | ES_AUTOHSCROLL as u32,
                    (208, 408, 354, 28),
                );
                f.button(CONFIG_DIR, "打开目录", (578, 408, 102, 28));
                if let Err(error) = self.update_startup(f.hwnd) {
                    self.report(f.hwnd, &error, ERROR_TEXT);
                }
                self.update_admin(f.hwnd);
            }
            1 => {
                for (row, (index, title)) in [
                    (1usize, "搜索框热键"),
                    (0usize, "区域截图热键"),
                    (3usize, "屏幕录制热键"),
                    (2usize, "键盘面板热键"),
                ]
                .into_iter()
                .enumerate()
                {
                    let y = 97 + row as i32 * 38;
                    f.label(title, (208, y, 136, 28));
                    f.button(RECORD + index as i32, "", (352, y, 132, 28));
                    f.button(CLEAR + index as i32, "清除", (494, y, 70, 28));
                    f.button(RESET + index as i32, "恢复默认", (573, y, 107, 28));
                }
                let mut previous = None;
                for index in 0..4 {
                    let child = GetDlgItem(f.hwnd, RECORD + index);
                    let old =
                        SetWindowLongPtrW(child, GWLP_WNDPROC, record_proc as *const () as isize);
                    if old == 0 {
                        self.report(f.hwnd, "无法初始化快捷键录制框。", ERROR_TEXT);
                        EnableWindow(child, 0);
                    } else {
                        previous = std::mem::transmute::<isize, WNDPROC>(old);
                    }
                }
                self.button_proc.set(previous);
                self.update_hotkeys(f.hwnd);
                let count = KEYS
                    .chars()
                    .filter(|key| cfg.binding(*key) != crate::core::binding::Binding::None)
                    .count();
                f.label(&format!("已绑定 {count} / 36 个键位"), (208, 265, 265, 30));
                f.button(MANAGE, "打开键盘面板管理键位", (477, 265, 203, 30));
                f.label("全局直达引导键", (208, 326, 108, 24));
                f.control(
                    DIRECT_HINT,
                    "STATIC",
                    "面板内所有已绑定键位可直接按「引导键 + 按键」触发",
                    SS_CENTERIMAGE,
                    (318, 326, 362, 24),
                );
                for (i, title) in ["关闭", "Alt", "Alt + Shift", "Ctrl + Alt"]
                    .into_iter()
                    .enumerate()
                {
                    f.button(
                        DIRECT_MODS + i as i32,
                        title,
                        (208 + i as i32 * 120, 358, 112, 28),
                    );
                }
                f.control(DIRECT_STATUS, "STATIC", "", SS_CENTERIMAGE, (208, 394, 472, 24));
                self.update_direct_status(f.hwnd);
            }
            2 => {
                f.control(OCR_STATUS, "STATIC", "", SS_CENTERIMAGE, (208, 99, 475, 26));
                f.control(
                    OCR_PATH,
                    "EDIT",
                    "",
                    WS_TABSTOP | ES_READONLY as u32 | ES_AUTOHSCROLL as u32,
                    (208, 133, 472, 28),
                );
                f.button(OCR_CLEAR, "立即清理缓存", (550, 174, 130, 28));
                self.update_ocr(f);
            }
            3 => {
                f.label("历史存储目录", (208, 93, 470, 24));
                f.edit(CLIP_PATH, &cfg.clipboard_dir, (208, 119, 262, 28));
                f.button(CLIP_BROWSE, "浏览…", (478, 119, 62, 28));
                f.button(CLIP_OPEN, "打开目录", (548, 119, 76, 28));
                f.button(CLIP_SAVE, "保存", (632, 119, 48, 28));
                f.label("空间上限", (208, 161, 450, 24));
                for (i, label) in ["256 MB", "512 MB", "1 GB", "2 GB", "5 GB"]
                    .into_iter()
                    .enumerate()
                {
                    f.button(
                        CAPACITY + i as i32,
                        label,
                        (208 + i as i32 * 94, 185, 86, 28),
                    );
                }
                f.label("自定义", (208, 219, 64, 28));
                f.edit(
                    CLIP_LIMIT,
                    &cfg.clipboard_limit_mb.to_string(),
                    (276, 219, 88, 28),
                );
                f.label("MB", (370, 219, 35, 28));
                f.button(LIMIT_SAVE, "保存上限", (408, 219, 100, 28));
                f.label("淘汰时跳过收藏项", (208, 266, 430, 28));
                f.button(SKIP, "淘汰时跳过收藏项", (644, 270, 36, 20));
                f.control(CLIP_USED, "STATIC", "", SS_CENTERIMAGE, (208, 300, 314, 28));
                f.button(CLIP_CLEAR, "清空未收藏历史", (536, 300, 144, 28));
                f.control(CLIP_NOTE, "STATIC", "", SS_CENTERIMAGE, (208, 333, 472, 24));
                f.button(RULE_PREV, "‹", (208, 371, 28, 25));
                f.button(RULE_NEXT, "›", (241, 371, 28, 25));
                f.control(RULE_CURRENT, "STATIC", "", SS_CENTERIMAGE, (278, 368, 326, 21));
                f.control(RULE_FOLLOWING, "STATIC", "", SS_CENTERIMAGE, (278, 389, 326, 20));
                f.button(RULE_DELETE, "删除规则", (608, 371, 72, 25));
                f.edit(RULE_NAME, "", (208, 415, 144, 28));
                let cue = wide("进程名（如 xshell.exe）");
                SendDlgItemMessageW(f.hwnd, RULE_NAME, windows_sys::Win32::UI::Controls::EM_SETCUEBANNER, 0, cue.as_ptr() as isize);
                for (i, key) in PasteKey::ALL.into_iter().enumerate() {
                    f.button(RULE_KEY + i as i32, key.label(), (359 + i as i32 * 87, 415, 82, 28));
                }
                f.button(RULE_SAVE, "添加", (621, 415, 59, 28));
                self.update_rules(f.hwnd);
                self.update_clipboard(f.hwnd);
            }
            4 => {
                f.label("默认唤醒时长", (208, 95, 470, 29));
                for (i, label) in ["15分钟", "30分钟", "1小时", "2小时", "4小时", "8小时", "∞"]
                    .into_iter()
                    .enumerate()
                {
                    f.button(
                        AWAKE_DURATION + i as i32,
                        label,
                        (208 + i as i32 * 68, 131, 62, 28),
                    );
                }
                f.label("默认同时保持屏幕常亮", (208, 176, 420, 28));
                f.button(AWAKE_DISPLAY, "默认同时保持屏幕常亮", (644, 180, 36, 20));
                f.control(
                    AWAKE_STATE,
                    "STATIC",
                    "",
                    SS_CENTERIMAGE,
                    (208, 247, 355, 28),
                );
                f.button(AWAKE_NOW, "", (570, 247, 110, 28));
                self.update_awake(f.hwnd);
            }
            5 => {
                f.control(
                    REC_TITLE,
                    "STATIC",
                    "屏幕录制",
                    SS_CENTERIMAGE,
                    (258, 95, 290, 24),
                );
                f.control(
                    REC_SUBTITLE,
                    "STATIC",
                    "选区或全屏录制 MP4 视频与 GIF 动图",
                    SS_CENTERIMAGE,
                    (258, 118, 300, 22),
                );
                f.button(REC_START, "▶ 开始录屏", (570, 101, 110, 36));
                f.label("保存目录", (208, 171, 68, 28));
                f.control(
                    REC_DIR,
                    "EDIT",
                    &cfg.record_dir,
                    WS_TABSTOP | ES_READONLY as u32 | ES_AUTOHSCROLL as u32,
                    (280, 171, 266, 28),
                );
                f.button(REC_BROWSE, "更改", (552, 171, 60, 28));
                f.button(REC_OPEN, "打开", (618, 171, 62, 28));
                f.label("默认格式", (208, 224, 120, 26));
                for (i, fmt) in RecordFormat::ALL.into_iter().enumerate() {
                    f.button(
                        REC_FORMAT + i as i32,
                        fmt.label(),
                        (552 + i as i32 * 66, 224, 60, 26),
                    );
                }
                f.label("默认帧率", (208, 262, 120, 26));
                let fps_choices = match cfg.record_format {
                    RecordFormat::Mp4 => RECORD_FPS_MP4,
                    RecordFormat::Gif => RECORD_FPS_GIF,
                };
                for (i, fps) in fps_choices.into_iter().enumerate() {
                    f.button(
                        REC_FPS + i as i32,
                        &format!("{fps} fps"),
                        (474 + i as i32 * 70, 262, 64, 26),
                    );
                }
                f.label("开始倒计时", (208, 308, 120, 26));
                for (i, sec) in RECORD_COUNTDOWNS.into_iter().enumerate() {
                    let label = if sec == 0 {
                        "关闭".into()
                    } else {
                        format!("{sec} 秒")
                    };
                    f.button(
                        REC_COUNTDOWN + i as i32,
                        &label,
                        (474 + i as i32 * 70, 308, 64, 26),
                    );
                }
                f.label("默认音频来源", (208, 346, 120, 26));
                for (i, label) in ["关闭", "系统", "麦克风", "全录"].into_iter().enumerate() {
                    f.button(
                        REC_AUDIO + i as i32,
                        label,
                        (404 + i as i32 * 70, 346, 64, 26),
                    );
                }
                f.label("录完自动复制文件到剪贴板", (208, 392, 390, 26));
                f.button(REC_AUTO_COPY, "录完自动复制文件到剪贴板", (644, 395, 36, 20));
                f.label("录制鼠标指针与点击波纹", (208, 425, 390, 26));
                f.button(
                    REC_CURSOR_RIPPLE,
                    "录制鼠标指针与点击波纹",
                    (644, 428, 36, 20),
                );
            }
            _ => unreachable!(),
        }
    }

    unsafe fn switch_page(&self, hwnd: HWND, page: usize) {
        self.stop_recording(hwnd);
        if self.page.get() == page {
            return;
        }
        let _redraw = self.freeze_redraw(hwnd);
        self.form.borrow().as_ref().unwrap().clear_except(|id| {
            matches!(
                id,
                WINDOW_TITLE | MINIMIZE | IDCANCEL | VERSION_LABEL | PAGE_TITLE | STATUS
            ) || (NAV..NAV + TITLES.len() as i32).contains(&id)
        });
        self.page.set(page);
        SetDlgItemTextW(hwnd, PAGE_TITLE, wide(TITLES[page]).as_ptr());
        self.report(hwnd, "", INK);
        self.layout_page();
        SetFocus(GetDlgItem(hwnd, NAV + page as i32));
        if page == 1 {
            let app = &*self.app;
            if [
                (app.config.shortcut, app.hotkey.ids[0]),
                (app.config.search_shortcut, app.hotkey.ids[1]),
                (app.config.launcher_shortcut, app.hotkey.ids[2]),
                (app.config.record_shortcut, app.hotkey.ids[3]),
            ]
            .into_iter()
            .any(|(key, id)| key.is_some() && id == 0)
            {
                self.report(hwnd, "有快捷键未能注册，请录制其他组合。", ERROR_TEXT);
            } else if app.config.search_shortcut.is_none()
                && app.config.shortcut == Some(SEARCH_DEFAULT)
            {
                self.report(
                    hwnd,
                    "搜索框默认热键 Alt + Space 已被区域截图占用，请录制其他组合。",
                    INK,
                );
            }
        }
    }

    unsafe fn update_ocr(&self, f: &Form) {
        match ocr::status() {
            Ok(status) => {
                f.set(OCR_PATH, &status.path.display().to_string());
                f.set(
                    OCR_STATUS,
                    &format!(
                        "{} · {:.1} MB",
                        if status.cached {
                            "内置 OCR 缓存"
                        } else {
                            "旁置 OCR 组件"
                        },
                        status.bytes as f64 / (1024. * 1024.)
                    ),
                );
                EnableWindow(GetDlgItem(f.hwnd, OCR_CLEAR), i32::from(status.cached));
            }
            Err(err) => {
                f.set(OCR_STATUS, &err);
                EnableWindow(GetDlgItem(f.hwnd, OCR_CLEAR), 0);
            }
        }
    }

    unsafe fn update_awake(&self, hwnd: HWND) {
        if self.page.get() != 4 {
            return;
        }
        let awake = &(*self.app).awake;
        let (status, button) = if awake.active() {
            (
                awake
                    .countdown()
                    .map_or("永久保持唤醒".into(), |time| format!("剩余 {time}")),
                "停止",
            )
        } else {
            ("当前未启用保持唤醒".into(), "立即唤醒")
        };
        if form::window_text(GetDlgItem(hwnd, AWAKE_STATE)) != status {
            SetDlgItemTextW(hwnd, AWAKE_STATE, wide(&status).as_ptr());
        }
        if form::window_text(GetDlgItem(hwnd, AWAKE_NOW)) != button {
            SetDlgItemTextW(hwnd, AWAKE_NOW, wide(button).as_ptr());
            InvalidateRect(GetDlgItem(hwnd, AWAKE_NOW), null(), 0);
        }
    }

    unsafe fn update_hotkeys(&self, hwnd: HWND) {
        if self.page.get() != 1 {
            return;
        }
        let cfg = &(*self.app).config;
        for (i, shortcut) in [
            cfg.shortcut,
            cfg.search_shortcut,
            cfg.launcher_shortcut,
            cfg.record_shortcut,
        ]
        .into_iter()
        .enumerate()
        {
            let title = if self.record.get() == Some(i) {
                "按下组合键…".into()
            } else {
                shortcut.map_or("点击录制".into(), Shortcut::label)
            };
            let control = GetDlgItem(hwnd, RECORD + i as i32);
            if !control.is_null() && form::window_text(control) != title {
                SetWindowTextW(control, wide(&title).as_ptr());
                InvalidateRect(control, null(), 0);
            }
        }
        self.update_direct_status(hwnd);
    }

    unsafe fn update_direct_status(&self, hwnd: HWND) {
        if self.page.get() != 1 {
            return;
        }
        let control = GetDlgItem(hwnd, DIRECT_STATUS);
        if control.is_null() {
            return;
        }
        let app = &*self.app;
        let text = if app.config.direct_mods == DirectMods::None {
            "已关闭（按面板热键唤出后再按键）".into()
        } else {
            let total = app.hotkey.direct_total;
            let failed = app.hotkey.direct_failed;
            let active = total.saturating_sub(failed);
            if failed == 0 {
                format!("已开启全局直达（{active} / {total} 个已绑键位生效）")
            } else {
                format!("已开启全局直达（{active} / {total} 个生效，{failed} 个被系统占用）")
            }
        };
        if form::window_text(control) != text {
            SetDlgItemTextW(hwnd, DIRECT_STATUS, wide(&text).as_ptr());
            InvalidateRect(control, null(), 1);
        }
    }

    unsafe fn stop_recording(&self, hwnd: HWND) {
        if self.record.take().is_some() {
            (*self.app).hotkey.recording = null_mut();
            self.update_hotkeys(hwnd);
        }
    }

    unsafe fn apply_hotkey(&self, hwnd: HWND, index: usize, new: Option<Shortcut>) -> Result<()> {
        (*self.app)
            .hotkey
            .apply(self.owner, &mut (*self.app).config, index, new)?;
        self.update_hotkeys(hwnd);
        (*self.app).refresh(self.owner)
    }

    unsafe fn change(&self, change: impl FnOnce(&mut config::Config)) -> Result<()> {
        let mut next = (*self.app).config.clone();
        change(&mut next);
        if next != (*self.app).config {
            let direct_changed = next.direct_mods != (*self.app).config.direct_mods;
            next.save()?;
            (*self.app).config = next;
            if direct_changed {
                (*self.app).hotkey.sync_direct(self.owner, &(*self.app).config);
            }
        }
        (*self.app).refresh(self.owner)
    }

    unsafe fn update_clipboard(&self, hwnd: HWND) {
        if self.page.get() != 3 {
            return;
        }
        let snapshot = (*self.app).clipboard.snapshot();
        let text = format!(
            "已用 {}",
            service::space(snapshot.used_bytes, snapshot.limit_bytes)
        );
        if form::window_text(GetDlgItem(hwnd, CLIP_USED)) != text {
            SetDlgItemTextW(hwnd, CLIP_USED, wide(&text).as_ptr());
        }
        if form::window_text(GetDlgItem(hwnd, CLIP_NOTE)) != snapshot.note {
            SetDlgItemTextW(hwnd, CLIP_NOTE, wide(&snapshot.note).as_ptr());
        }
        EnableWindow(GetDlgItem(hwnd, CLIP_CLEAR), i32::from(snapshot.total != 0));
    }

    unsafe fn rule_names(&self) -> Vec<&str> {
        let config = &(*self.app).config;
        let mut names: Vec<_> = config.paste_rules.keys().map(String::as_str)
            .chain(PasteKey::DEFAULTS.map(|(name, _)| name))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    unsafe fn update_rules(&self, hwnd: HWND) {
        let names = self.rule_names();
        let index = self.rule_index.get().min(names.len() - 1);
        self.rule_index.set(index);
        let cfg = &(*self.app).config;
        let name = names[index];
        let custom = cfg.paste_rules.contains_key(name);
        let label = format!("›  {}  {}  ({}/{})", name, cfg.paste_key(name).label(), index + 1, names.len());
        let following = names.get(index + 1).map_or_else(String::new, |name| {
            format!("    {}  {}", name, cfg.paste_key(name).label())
        });
        SetDlgItemTextW(hwnd, RULE_CURRENT, wide(&label).as_ptr());
        SetDlgItemTextW(hwnd, RULE_FOLLOWING, wide(&following).as_ptr());
        EnableWindow(GetDlgItem(hwnd, RULE_DELETE), i32::from(custom));
        EnableWindow(GetDlgItem(hwnd, RULE_PREV), i32::from(index != 0));
        EnableWindow(GetDlgItem(hwnd, RULE_NEXT), i32::from(index + 1 < names.len()));
    }

    unsafe fn clipboard_change(
        &self,
        hwnd: HWND,
        change: impl FnOnce(&mut config::Config),
    ) -> Result<()> {
        let mut next = (*self.app).config.clone();
        change(&mut next);
        if next != (*self.app).config {
            if next.clipboard_dir != (*self.app).config.clipboard_dir {
                history::close();
                (*self.app).cancel_paste(self.owner);
            }
            (*self.app).clipboard.configure(next.clone())?;
            (*self.app).config = next;
        }
        self.update_clipboard(hwnd);
        (*self.app).refresh(self.owner)
    }

    unsafe fn update_everything(&self, hwnd: HWND) {
        if self.page.get() == 0 {
            let status = crate::search::everything::startup_status();
            let label = GetDlgItem(hwnd, EVERYTHING_STATE);
            if form::window_text(label) != status {
                SetWindowTextW(label, wide(status).as_ptr());
            }
        }
    }

    unsafe fn update_admin(&self, hwnd: HWND) {
        let pending = (*self.app).elevation_pending();
        let status = if pending {
            "正在请求管理员权限…"
        } else if self.elevated {
            "当前：管理员权限"
        } else {
            "当前：普通权限"
        };
        SetDlgItemTextW(hwnd, RUN_LEVEL, wide(status).as_ptr());
        EnableWindow(GetDlgItem(hwnd, RUN_ADMIN), i32::from(!pending));
        EnableWindow(GetDlgItem(hwnd, AUTOSTART), i32::from(!pending));
        invalidate_button(hwnd, RUN_ADMIN);
    }

    unsafe fn startup_task(&self) -> Result<crate::scheduler_xml::StartupTask> {
        use crate::scheduler_xml::StartupTask;
        let admin_intent = (*self.app).config.run_as_admin;
        match scheduler::status() {
            Ok(task) => Ok(StartupTask::for_display(Some(task), self.elevated, admin_intent)),
            Err(_) if !self.elevated => Ok(StartupTask::for_display(None, false, admin_intent)),
            Err(error) => Err(error),
        }
    }

    unsafe fn update_startup(&self, hwnd: HWND) -> Result<()> {
        let normal = startup::enabled()?;
        let task = self.startup_task()?;
        self.autorun.set(normal || task.enabled());
        SetDlgItemTextW(hwnd, STARTUP_STATE, wide(task.label(normal)).as_ptr());
        invalidate_button(hwnd, AUTOSTART);
        Ok(())
    }

    unsafe fn save_admin(&self, enabled: bool) -> Result<()> {
        let mut next = (*self.app).config.clone();
        next.run_as_admin = enabled;
        next.save()?;
        (*self.app).config = next;
        Ok(())
    }

    unsafe fn change_admin(&self, hwnd: HWND) -> Result<()> {
        (*self.app).check_elevation()?;
        let enabled = (*self.app).config.run_as_admin;
        if enabled {
            if self.elevated {
                scheduler::disable(&mut (*self.app).config, scheduler::Disable::Admin)?;
                self.report(hwnd, "已关闭，当前窗口仍为管理员权限，下次启动将按普通权限运行。", INK);
            } else if self.startup_task()?.needs_cleanup() {
                (*self.app).request_startup_cleanup(self.owner, scheduler::Disable::Admin)?;
            } else {
                self.save_admin(false)?;
            }
        } else {
            let copy = self.autorun.get() && scheduler::confirm_copy(hwnd)?;
            if self.elevated {
                let upgrade = if self.autorun.get() { scheduler::enable(copy, scheduler::deadline())? } else { None };
                if let Err(error) = self.save_admin(true) {
                    return Err(if let Some(upgrade) = upgrade { upgrade.rollback(error) } else { error });
                }
            } else {
                (*self.app).request_elevation(self.owner, copy)?;
            }
        }
        self.update_admin(hwnd);
        self.update_startup(hwnd)
    }

    unsafe fn command(&self, hwnd: HWND, id: i32) -> Result<()> {
        if (*self.app).handoff_quiescing() {
            return Err("管理员交接正在进行。".into());
        }
        if (NAV..NAV + TITLES.len() as i32).contains(&id) {
            self.switch_page(hwnd, (id - NAV) as usize);
            return Ok(());
        }
        if !(RECORD..RECORD + 4).contains(&id) {
            self.stop_recording(hwnd);
        }
        self.report(hwnd, "", INK);
        match id {
            MINIMIZE => {
                ShowWindow(hwnd, SW_MINIMIZE);
            }
            RUN_ADMIN => self.change_admin(hwnd)?,
            EVERYTHING => self.change(|cfg| cfg.launch_everything = !cfg.launch_everything)?,
            AUTOSTART => {
                if (*self.app).elevation_pending() {
                    return Err("管理员权限请求正在进行。".into());
                }
                if self.autorun.get() {
                    if self.elevated {
                        scheduler::disable(&mut (*self.app).config, scheduler::Disable::Startup)?;
                    } else if self.startup_task()?.needs_cleanup() {
                        (*self.app).request_startup_cleanup(self.owner, scheduler::Disable::Startup)?;
                        self.update_admin(hwnd);
                        return Ok(());
                    } else {
                        startup::set(false)?;
                    }
                } else {
                    let admin = self.elevated && (*self.app).config.run_as_admin;
                    let upgrade = if admin { scheduler::enable(scheduler::confirm_copy(hwnd)?, scheduler::deadline())? } else { None };
                    if upgrade.is_none() {
                        startup::set(true)?;
                    }
                }
                self.update_startup(hwnd)?;
                (*self.app).refresh(self.owner)?;
            }
            id if (TAB..TAB + 4).contains(&id) => {
                let tab = (id - TAB)
                    .checked_sub(1)
                    .and_then(|index| Tab::ALL.get(index as usize).copied());
                self.change(|cfg| cfg.tray_tab_mode = tab)?;
            }
            CONFIG_DIR => system::open(hwnd, &config::directory()?.display().to_string())?,
            id if (RECORD..RECORD + 4).contains(&id) => {
                let index = (id - RECORD) as usize;
                let child = GetDlgItem(hwnd, id);
                SetFocus(child);
                if !child.is_null() && GetFocus() == child {
                    self.record.set(Some(index));
                    (*self.app).hotkey.recording = child;
                    self.update_hotkeys(hwnd);
                }
            }
            id if (CLEAR..CLEAR + 4).contains(&id) => {
                self.apply_hotkey(hwnd, (id - CLEAR) as usize, None)?;
            }
            id if (RESET..RESET + 4).contains(&id) => {
                let index = (id - RESET) as usize;
                let defaults = [Some(DEFAULT), Some(SEARCH_DEFAULT), None, Some(RECORD_DEFAULT)];
                self.apply_hotkey(hwnd, index, defaults[index])?;
            }
            id if (DIRECT_MODS..DIRECT_MODS + 4).contains(&id) => {
                let mods = DirectMods::ALL[(id - DIRECT_MODS) as usize];
                if mods != (*self.app).config.direct_mods {
                    let result = self.change(|cfg| cfg.direct_mods = mods);
                    self.update_direct_status(hwnd);
                    result?;
                }
            }
            OCR_CLEAR => {
                ocr::clear_cache()?;
                self.update_ocr(self.form.borrow().as_ref().unwrap());
            }
            CLIP_BROWSE => {
                if let Some(path) = system::folder(hwnd)? {
                    let path = config::clipboard_path(&path)?;
                    self.clipboard_change(hwnd, |cfg| cfg.clipboard_dir = path.clone())?;
                    self.form.borrow().as_ref().unwrap().set(CLIP_PATH, &path);
                }
            }
            CLIP_OPEN => {
                let path = &(*self.app).config.clipboard_dir;
                let path = if path.starts_with('%') {
                    let base =
                        std::env::var_os("LOCALAPPDATA").ok_or("找不到本地应用数据目录。")?;
                    PathBuf::from(base).join("KeyMint").join("clipboard")
                } else {
                    PathBuf::from(path)
                };
                let path = path.join("KeyMintClipboard");
                if !path.is_dir() {
                    return Err(format!("目录尚未创建：{}", path.display()));
                }
                system::open(hwnd, &path.display().to_string())?;
            }
            CLIP_SAVE => {
                let path = self.form.borrow().as_ref().unwrap().get(CLIP_PATH);
                let path = config::clipboard_path(&path)?;
                self.clipboard_change(hwnd, |cfg| cfg.clipboard_dir = path)?;
                self.report(hwnd, "目录已保存。", TEAL);
            }
            id if (CAPACITY..CAPACITY + 5).contains(&id) => {
                let limit = CAPACITIES[(id - CAPACITY) as usize];
                self.clipboard_change(hwnd, |cfg| cfg.clipboard_limit_mb = limit)?;
                self.form
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .set(CLIP_LIMIT, &limit.to_string());
            }
            LIMIT_SAVE => {
                let limit =
                    config::capacity(&self.form.borrow().as_ref().unwrap().get(CLIP_LIMIT))?;
                self.clipboard_change(hwnd, |cfg| cfg.clipboard_limit_mb = limit)?;
                self.report(hwnd, "空间上限已保存。", TEAL);
            }
            RULE_PREV | RULE_NEXT => {
                let delta = if id == RULE_PREV { -1 } else { 1 };
                self.rule_index.set(self.rule_index.get().saturating_add_signed(delta));
                self.update_rules(hwnd);
            }
            RULE_SAVE => {
                let name = config::process_name(&form::window_text(GetDlgItem(hwnd, RULE_NAME)))?;
                self.change(|cfg| {
                    cfg.paste_rules.insert(name.clone(), self.rule_key.get());
                })?;
                let index = self.rule_names().iter().position(|&rule| rule == name).unwrap();
                self.rule_index.set(index);
                SetDlgItemTextW(hwnd, RULE_NAME, wide("").as_ptr());
                self.update_rules(hwnd);
                self.report(hwnd, "粘贴规则已保存。", INK);
            }
            RULE_DELETE => {
                let name = self.rule_names()[self.rule_index.get()].to_owned();
                self.change(|cfg| { cfg.paste_rules.remove(&name); })?;
                self.update_rules(hwnd);
                self.report(hwnd, "自定义粘贴规则已删除。", INK);
            }
            id if (RULE_KEY..RULE_KEY + 3).contains(&id) => {
                self.rule_key.set(PasteKey::ALL[(id - RULE_KEY) as usize]);
            }
            CLIP_CLEAR => {
                let library = &(*self.app).clipboard;
                library.clear(library.snapshot().store_id)?;
            }
            SKIP => self.clipboard_change(hwnd, |cfg| {
                cfg.clipboard_skip_starred = !cfg.clipboard_skip_starred
            })?,
            id if (AWAKE_DURATION..AWAKE_DURATION + 7).contains(&id) => {
                self.change(|cfg| {
                    cfg.awake_default_minutes = AWAKE_MINUTES[(id - AWAKE_DURATION) as usize]
                })?;
            }
            AWAKE_DISPLAY => {
                (*self.app).awake_action(self.owner, 1, 0)?;
            }
            AWAKE_NOW => {
                let result = (*self.app).awake_action(self.owner, 0, 0);
                self.update_awake(hwnd);
                result?;
            }
            REC_BROWSE => {
                if let Some(path) = system::folder(hwnd)? {
                    let path = config::record_path(&path)?;
                    self.change(|cfg| cfg.record_dir = path.clone())?;
                    self.form.borrow().as_ref().unwrap().set(REC_DIR, &path);
                }
            }
            REC_OPEN => {
                let dir = config::resolve_record_dir(&(*self.app).config.record_dir)?;
                std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("无法创建录屏目录：{}（{e}）", dir.display()))?;
                system::open(hwnd, &dir.display().to_string())?;
            }
            id if (REC_FORMAT..REC_FORMAT + 2).contains(&id) => {
                let fmt = RecordFormat::ALL[(id - REC_FORMAT) as usize];
                let previous = (*self.app).config.record_format;
                let result = self.change(|cfg| {
                    cfg.record_format = fmt;
                    cfg.record_fps = effective_record_fps(fmt, cfg.record_fps);
                });
                let current = (*self.app).config.record_format;
                if current != previous {
                    let fps_choices = match current {
                        RecordFormat::Mp4 => RECORD_FPS_MP4,
                        RecordFormat::Gif => RECORD_FPS_GIF,
                    };
                    let form = self.form.borrow();
                    let f = form.as_ref().unwrap();
                    for (i, fps) in fps_choices.into_iter().enumerate() {
                        f.set(REC_FPS + i as i32, &format!("{fps} fps"));
                    }
                    for id in REC_FPS..REC_FPS + 3 {
                        invalidate_button(hwnd, id);
                    }
                }
                result?;
            }
            id if (REC_FPS..REC_FPS + 3).contains(&id) => {
                let idx = (id - REC_FPS) as usize;
                let fps = match (*self.app).config.record_format {
                    RecordFormat::Mp4 => RECORD_FPS_MP4[idx],
                    RecordFormat::Gif => RECORD_FPS_GIF[idx],
                };
                self.change(|cfg| cfg.record_fps = fps)?;
            }
            id if (REC_COUNTDOWN..REC_COUNTDOWN + 3).contains(&id) => {
                let sec = RECORD_COUNTDOWNS[(id - REC_COUNTDOWN) as usize];
                self.change(|cfg| cfg.record_countdown = sec)?;
            }
            id if (REC_AUDIO..REC_AUDIO + 4).contains(&id) => {
                let audio = RecordAudio::ALL[(id - REC_AUDIO) as usize];
                self.change(|cfg| cfg.record_audio = audio)?;
            }
            REC_AUTO_COPY => {
                self.change(|cfg| cfg.record_auto_copy = !cfg.record_auto_copy)?;
            }
            REC_CURSOR_RIPPLE => {
                self.change(|cfg| cfg.record_cursor_ripple = !cfg.record_cursor_ripple)?;
            }
            _ => {}
        }
        Ok(())
    }

    unsafe fn button_selected(&self, id: i32) -> bool {
        let cfg = &(*self.app).config;
        match id {
            AUTOSTART => self.autorun.get(),
            RUN_ADMIN => cfg.run_as_admin,
            EVERYTHING => cfg.launch_everything,
            SKIP => (*self.app).clipboard.snapshot().skip_starred,
            id if (RULE_KEY..RULE_KEY + 3).contains(&id) => {
                self.rule_key.get() == PasteKey::ALL[(id - RULE_KEY) as usize]
            }
            AWAKE_DISPLAY => cfg.display,
            id if (TAB..TAB + 4).contains(&id) => {
                cfg.tray_tab_mode.map_or(0, |tab| tab as i32 + 1) == id - TAB
            }
            id if (CAPACITY..CAPACITY + 5).contains(&id) => {
                CAPACITIES[(id - CAPACITY) as usize] == cfg.clipboard_limit_mb
            }
            id if (AWAKE_DURATION..AWAKE_DURATION + 7).contains(&id) => {
                AWAKE_MINUTES[(id - AWAKE_DURATION) as usize] == cfg.awake_default_minutes
            }
            id if (RECORD..RECORD + 4).contains(&id) => {
                self.record.get() == Some((id - RECORD) as usize)
            }
            id if (DIRECT_MODS..DIRECT_MODS + 4).contains(&id) => {
                DirectMods::ALL[(id - DIRECT_MODS) as usize] == cfg.direct_mods
            }
            id if (REC_FORMAT..REC_FORMAT + 2).contains(&id) => {
                RecordFormat::ALL[(id - REC_FORMAT) as usize] == cfg.record_format
            }
            id if (REC_FPS..REC_FPS + 3).contains(&id) => {
                let fps = match cfg.record_format {
                    RecordFormat::Mp4 => RECORD_FPS_MP4[(id - REC_FPS) as usize],
                    RecordFormat::Gif => RECORD_FPS_GIF[(id - REC_FPS) as usize],
                };
                effective_record_fps(cfg.record_format, cfg.record_fps) == fps
            }
            id if (REC_COUNTDOWN..REC_COUNTDOWN + 3).contains(&id) => {
                RECORD_COUNTDOWNS[(id - REC_COUNTDOWN) as usize] == cfg.record_countdown
            }
            id if (REC_AUDIO..REC_AUDIO + 4).contains(&id) => {
                RecordAudio::ALL[(id - REC_AUDIO) as usize] == cfg.record_audio
            }
            REC_AUTO_COPY => cfg.record_auto_copy,
            REC_CURSOR_RIPPLE => cfg.record_cursor_ripple,
            _ => false,
        }
    }

    unsafe fn paint_background(&self, hwnd: HWND, target: HDC, dpi: u32) -> bool {
        let mut client = zeroed();
        GetClientRect(hwnd, &mut client);
        let (w, h) = (client.right, client.bottom);
        if w <= 0 || h <= 0 {
            return false;
        }
        let page = self.page.get();
        let mut backgrounds = self.backgrounds.borrow_mut();
        let cached = &mut backgrounds[page];
        if cached
            .as_ref()
            .is_none_or(|bg| bg.dpi != dpi || bg.surface.w != w || bg.surface.h != h)
        {
            let Ok(surface) = Self::background(page, dpi, client) else {
                return FillRect(target, &client, self.brushes[1]) != 0;
            };
            *cached = Some(Background { dpi, surface });
        }
        let surface = &cached.as_ref().unwrap().surface;
        BitBlt(target, 0, 0, w, h, surface.dc, 0, 0, SRCCOPY) != 0
    }

    unsafe fn background(page: usize, d: u32, client: RECT) -> Result<Surface> {
        let r = |x, y, w, h| RECT {
            left: px(x, d),
            top: px(y, d),
            right: px(x + w, d),
            bottom: px(y + h, d),
        };
        let surface = Surface::new(client.right, client.bottom)?;
        let dc = surface.dc;
        form::fill(dc, &client, CONTENT);
        form::fill(dc, &r(0, 0, 720, 32), CHROME);
        form::fill(dc, &r(0, 32, 168, 488), CHROME);
        form::fill(dc, &r(0, 31, 720, 1), 0xFFE4ECEA);
        form::fill(dc, &r(167, 32, 1, 488), 0xFFD9E4E1);
        let icon_size = px(16, d);
        let app_icon = LoadImageW(
            GetModuleHandleW(null()),
            1 as _,
            IMAGE_ICON,
            icon_size,
            icon_size,
            LR_DEFAULTCOLOR,
        );
        if !app_icon.is_null() {
            DrawIconEx(
                dc,
                px(16, d),
                px(8, d),
                app_icon as HICON,
                icon_size,
                icon_size,
                0,
                null_mut(),
                DI_NORMAL,
            );
            DestroyIcon(app_icon as HICON);
        }
        let cards: &[(i32, i32)] = match page {
            0 => &[(87, 61), (151, 63), (217, 61), (282, 74), (365, 83)],
            1 => &[(88, 158), (256, 48), (314, 112)],
            2 => &[(89, 126)],
            3 => &[(85, 68), (157, 94), (257, 101), (364, 87)],
            4 => &[(85, 133), (230, 66)],
            _ => &[(86, 66), (160, 50), (218, 76), (302, 76), (386, 70)],
        };
        for &(y, h) in cards {
            shape(
                &surface,
                rect(d, 192, y, 504, h),
                px(12, d),
                WHITE,
                0xFFD9E4E1,
                96,
            );
        }
        if page == 5 {
            let box_size = px(40, d);
            let area = Area {
                x: px(206, d),
                y: px(99, d),
                w: box_size,
                h: box_size,
            };
            shape(&surface, area, px(10, d), 0xFFE3F4F0, 0, d);
            icon(&surface, area, d, icons::RECORD, TEAL);
            for y in [256, 340, 421] {
                form::fill(dc, &r(208, y, 472, 1), 0xFFEEF3F2);
            }
        }
        Ok(surface)
    }
}

unsafe fn invalidate_button(hwnd: HWND, id: i32) {
    let child = GetDlgItem(hwnd, id);
    if !child.is_null() {
        InvalidateRect(child, null(), 0);
    }
}

fn command_buttons(id: i32) -> std::ops::Range<i32> {
    match id {
        AUTOSTART | RUN_ADMIN | EVERYTHING | SKIP | AWAKE_DISPLAY | REC_AUTO_COPY | REC_CURSOR_RIPPLE => id..id + 1,
        id if (TAB..TAB + 4).contains(&id) => TAB..TAB + 4,
        id if (DIRECT_MODS..DIRECT_MODS + 4).contains(&id) => DIRECT_MODS..DIRECT_MODS + 4,
        id if (RULE_KEY..RULE_KEY + 3).contains(&id) => RULE_KEY..RULE_KEY + 3,
        id if id == LIMIT_SAVE || (CAPACITY..CAPACITY + 5).contains(&id) => CAPACITY..CAPACITY + 5,
        id if (AWAKE_DURATION..AWAKE_DURATION + 7).contains(&id) => AWAKE_DURATION..AWAKE_DURATION + 7,
        id if (REC_FORMAT..REC_FORMAT + 2).contains(&id) => REC_FORMAT..REC_FORMAT + 2,
        id if (REC_FPS..REC_FPS + 3).contains(&id) => REC_FPS..REC_FPS + 3,
        id if (REC_COUNTDOWN..REC_COUNTDOWN + 3).contains(&id) => REC_COUNTDOWN..REC_COUNTDOWN + 3,
        id if (REC_AUDIO..REC_AUDIO + 4).contains(&id) => REC_AUDIO..REC_AUDIO + 4,
        _ => 0..0,
    }
}

unsafe fn draw_caption_button(item: &DRAWITEMSTRUCT, close: bool) {
    let mut cursor = zeroed();
    GetCursorPos(&mut cursor);
    let active = WindowFromPoint(cursor) == item.hwndItem || item.itemState & ODS_SELECTED != 0;
    let (background, ink) = match (active, close) {
        (true, true) => (0xFFD24B45, WHITE),
        (true, false) => (0xFFE4ECEA, SECONDARY),
        _ => (CHROME, SECONDARY),
    };
    let mut rect = item.rcItem;
    form::fill(item.hDC, &rect, background);
    SetBkMode(item.hDC, TRANSPARENT as i32);
    SetTextColor(item.hDC, colorref(ink));
    let glyph = wide(if close { "×" } else { "−" });
    DrawTextW(
        item.hDC,
        glyph.as_ptr(),
        -1,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
}

fn show_keyboard_focus(item: &DRAWITEMSTRUCT) -> bool {
    item.itemState & (ODS_FOCUS | ODS_NOFOCUSRECT) == ODS_FOCUS
}

unsafe fn draw_switch(item: &DRAWITEMSTRUCT, dpi: u32, selected: bool) {
    let r = item.rcItem;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return;
    }
    let Ok(surface) = Surface::new(w, h) else {
        return;
    };
    let area = Area { x: 0, y: 0, w, h };
    shape(&surface, area, 0, WHITE, 0, dpi);
    let track = if selected { TEAL } else { 0xFFD9E4E1 };
    let border = match (show_keyboard_focus(item), selected) {
        (true, true) => TEAL_PRESSED,
        (true, false) => TEAL,
        (false, _) => 0,
    };
    shape(&surface, area, h / 2, track, border, 96);
    let p = px(2, dpi);
    let knob = h - 2 * p;
    let x = if selected { w - h + p } else { p };
    let knob_area = Area {
        x,
        y: p,
        w: knob,
        h: knob,
    };
    shape(&surface, knob_area, knob / 2, WHITE, 0, dpi);
    BitBlt(item.hDC, r.left, r.top, w, h, surface.dc, 0, 0, SRCCOPY);
}

unsafe extern "system" fn record_proc(child: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let hwnd = GetParent(child);
    let s = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Settings);
    let previous = s.button_proc.get();
    let recording = s
        .record
        .get()
        .is_some_and(|i| GetDlgCtrlID(child) == RECORD + i as i32);
    if recording {
        match msg {
            WM_GETDLGCODE => return DLGC_WANTALLKEYS as isize,
            WM_KILLFOCUS => s.stop_recording(hwnd),
            WM_CHAR | WM_SYSCHAR => return 0,
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP | WM_HOTKEY => {
                let key = if msg == WM_HOTKEY {
                    (l >> 16) as u16
                } else {
                    w as u16
                };
                if key == VK_ESCAPE {
                    s.stop_recording(hwnd);
                    return 0;
                }
                if matches!(msg, WM_KEYUP | WM_SYSKEYUP) && key != VK_SNAPSHOT {
                    return 0;
                }
                if msg != WM_HOTKEY && l & (1 << 30) != 0 && key != VK_SNAPSHOT {
                    return 0;
                }
                let mods = if msg == WM_HOTKEY {
                    l as u32 & 15
                } else {
                    MODS.iter()
                        .filter(|(_, vk, _)| {
                            GetKeyState(*vk) < 0
                                || (*vk == VK_LWIN as i32 && GetKeyState(VK_RWIN as i32) < 0)
                        })
                        .fold(0, |mods, (flag, _, _)| mods | flag)
                };
                let shortcut = Shortcut {
                    key: key as u32,
                    mods,
                };
                if shortcut.valid() {
                    SendMessageW(hwnd, RECORDED, key as usize, mods as isize);
                }
                return 0;
            }
            _ => {}
        }
    }
    // Esc 取消录制后，按住产生的重复按键不能再触发对话框关闭。
    if msg == WM_GETDLGCODE && l != 0 {
        let input = &*(l as *const MSG);
        if repeated_escape(input.message, input.wParam, input.lParam) {
            return DLGC_WANTMESSAGE as isize;
        }
    }
    if repeated_escape(msg, w, l) {
        return 0;
    }
    CallWindowProcW(previous, child, msg, w, l)
}

fn repeated_escape(msg: u32, w: WPARAM, l: LPARAM) -> bool {
    msg == WM_KEYDOWN && w == VK_ESCAPE as usize && l & (1 << 30) != 0
}

unsafe fn destroy(hwnd: HWND) -> Result<()> {
    if DestroyWindow(hwnd) == 0 {
        Err(format!(
            "无法关闭设置中心：{}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    if msg == WM_INITDIALOG {
        let init = &mut *(l as *mut Init);
        SetLastError(0);
        if SetWindowLongPtrW(hwnd, GWLP_USERDATA, init.settings as isize) == 0 && GetLastError() != 0
        {
            init.result = Err(format!(
                "无法初始化设置中心窗口：{}",
                std::io::Error::last_os_error()
            ));
        } else {
            // WM_NCDESTROY now owns the allocation, even if initialization fails.
            let s = &*std::mem::replace(&mut init.settings, null_mut());
            (*s.app).settings = hwnd;
            init.result = s.init(hwnd);
        }
        if init.result.is_err() {
            DestroyWindow(hwnd);
            return 0;
        }
        return 1;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Settings;
    if ptr.is_null() {
        return 0;
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let s = Box::from_raw(ptr);
        let (app, owner, action) = (s.app, s.owner, s.on_close.get());
        (*app).settings = null_mut();
        drop(s);
        if let Err(err) = (*app).refresh(owner) {
            eprintln!("{err}");
        }
        if let Some(action) = action {
            tray::post(owner, action);
        }
        return 0;
    }
    let action = match (msg, w) {
        (WM_CLOSE, _) => Some(None),
        (WM_COMMAND, w) if w == IDCANCEL as usize => Some(None),
        (WM_COMMAND, w) if w == MANAGE as usize => Some(Some(Action::Launcher)),
        (WM_COMMAND, w) if w == REC_START as usize => Some(Some(Action::Record)),
        _ => None,
    };
    if let Some(action) = action {
        if !(*ptr).in_command.get() {
            (*ptr).on_close.set(action);
            if let Err(err) = destroy(hwnd) {
                (*ptr).on_close.set(None);
                (*ptr).report(hwnd, &err, ERROR_TEXT);
            }
        }
        return 1;
    }
    let s = &*ptr;
    match msg {
        WM_COMMAND if w >> 16 == 0 => {
            // The COM folder picker dispatches messages while the command still uses Settings.
            let Some(_guard) = s.enter_command() else {
                return 1;
            };
            let id = w as u16 as i32;
            let mut buttons = command_buttons(id);
            let before = buttons.clone().find(|&id| s.button_selected(id));
            if let Err(err) = s.command(hwnd, id) {
                s.report(hwnd, &err, ERROR_TEXT);
            }
            let after = buttons.find(|&id| s.button_selected(id));
            if before != after {
                for id in before.into_iter().chain(after) {
                    invalidate_button(hwnd, id);
                }
            }
            1
        }
        RECORDED => {
            if let Some(index) = s.record.get() {
                s.stop_recording(hwnd);
                let result = s.apply_hotkey(
                    hwnd,
                    index,
                    Some(Shortcut {
                        key: w as u32,
                        mods: l as u32,
                    }),
                );
                s.report(hwnd, &result.err().unwrap_or_default(), ERROR_TEXT);
            }
            1
        }
        WM_TIMER if w == HOVER => {
            if let Some(f) = s.form.borrow().as_ref() {
                f.update_hover();
            }
            1
        }
        WM_TIMER if w == CLOCK => {
            s.update_awake(hwnd);
            s.update_clipboard(hwnd);
            s.update_everything(hwnd);
            1
        }
        WM_DESTROY => {
            KillTimer(hwnd, CLOCK);
            KillTimer(hwnd, HOVER);
            if s.record.take().is_some() {
                (*s.app).hotkey.recording = null_mut();
            }
            0
        }
        WM_NCHITTEST => {
            let (x, y) = shell::point(l);
            let mut p = POINT { x, y };
            ScreenToClient(hwnd, &mut p);
            if s.form.borrow().as_ref().is_some_and(|f| {
                p.x >= 0 && p.x < px(628, f.dpi) && p.y >= 0 && p.y < px(32, f.dpi)
            }) {
                SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, HTCAPTION as isize);
                1
            } else {
                0
            }
        }
        WM_DRAWITEM => {
            let item = &*(l as *const DRAWITEMSTRUCT);
            if let Some(f) = s.form.borrow().as_ref() {
                let id = item.CtlID as i32;
                let selected = s.button_selected(id);
                if matches!(id, MINIMIZE | IDCANCEL) {
                    draw_caption_button(item, id == IDCANCEL);
                } else if matches!(
                    id,
                    AUTOSTART | RUN_ADMIN | EVERYTHING | SKIP | AWAKE_DISPLAY | REC_AUTO_COPY | REC_CURSOR_RIPPLE
                ) {
                    draw_switch(item, f.dpi, selected);
                } else if (NAV..NAV + 6).contains(&id) {
                    let index = (id - NAV) as usize;
                    let active = index == s.page.get();
                    let r = item.rcItem;
                    let width = r.right - r.left;
                    let height = r.bottom - r.top;
                    if let Ok(surface) = Surface::new(width, height) {
                        let area = Area {
                            x: 0,
                            y: 0,
                            w: width,
                            h: height,
                        };
                        shape(&surface, area, 0, CHROME, 0, f.dpi);
                        let border = if show_keyboard_focus(item) {
                            TEAL
                        } else if active {
                            0xFFE4ECEA
                        } else {
                            0
                        };
                        let fill = if active { WHITE } else { 0 };
                        shape(&surface, area, px(12, f.dpi), fill, border, f.dpi);
                        if active {
                            shape(
                                &surface,
                                rect(f.dpi, 1, 10, 3, 20),
                                px(2, f.dpi),
                                TEAL,
                                0,
                                f.dpi,
                            );
                        }
                        let glyph = [
                            icons::SETTINGS,
                            icons::GRID,
                            icons::CAPTURE,
                            icons::CLIP,
                            icons::CLOCK,
                            icons::RECORD,
                        ][index];
                        icon(
                            &surface,
                            rect(f.dpi, 14, 0, 18, 40),
                            f.dpi,
                            glyph,
                            if active { TEAL } else { SECONDARY },
                        );
                        text(
                            &surface,
                            rect(f.dpi, 42, 0, 108, 40),
                            TITLES[index],
                            INK,
                            13,
                            active,
                            false,
                            f.dpi,
                        );
                        BitBlt(item.hDC, r.left, r.top, width, height, surface.dc, 0, 0, SRCCOPY);
                    }
                } else {
                    form::draw_button(
                        item,
                        f.dpi,
                        selected,
                        id == MANAGE
                            || id == REC_START
                            || (id == AWAKE_NOW && !(*s.app).awake.active()),
                        (TAB..TAB + 4).contains(&id)
                            || (DIRECT_MODS..DIRECT_MODS + 4).contains(&id)
                            || (CAPACITY..CAPACITY + 5).contains(&id)
                            || (RULE_KEY..RULE_KEY + 3).contains(&id)
                            || (AWAKE_DURATION..AWAKE_DURATION + 7).contains(&id)
                            || id == REC_START
                            || (REC_FORMAT..REC_FORMAT + 2).contains(&id)
                            || (REC_FPS..REC_FPS + 3).contains(&id)
                            || (REC_COUNTDOWN..REC_COUNTDOWN + 3).contains(&id)
                            || (REC_AUDIO..REC_AUDIO + 4).contains(&id),
                    );
                }
            }
            1
        }
        WM_ERASEBKGND => {
            if s.form
                .borrow()
                .as_ref()
                .is_some_and(|f| s.paint_background(hwnd, w as HDC, f.dpi))
            {
                SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, 1);
                1
            } else {
                0
            }
        }
        WM_CTLCOLORSTATIC => {
            let dc = w as HDC;
            let id = GetDlgCtrlID(l as HWND);
            let (background, brush) = match id {
                WINDOW_TITLE | VERSION_LABEL => (CHROME, s.brushes[0]),
                PAGE_TITLE | STATUS => (CONTENT, s.brushes[1]),
                _ => (WHITE, s.brushes[2]),
            };
            SetBkMode(dc, OPAQUE as i32);
            SetBkColor(dc, colorref(background));
            SetTextColor(
                dc,
                colorref(match id {
                    STATUS => s.status_color.get(),
                    CLIP_NOTE if GetWindowTextLengthW(l as HWND) > 0 => ERROR_TEXT,
                    CLIP_NOTE | DIRECT_HINT | DIRECT_STATUS | REC_SUBTITLE | RUN_LEVEL | STARTUP_STATE | EVERYTHING_STATE => SECONDARY,
                    _ => INK,
                }),
            );
            brush as isize
        }
        WM_DPICHANGED => {
            if s.form.borrow().is_none() {
                return 0;
            }
            let draft = if s.page.get() == 3 {
                let form = s.form.borrow();
                let f = form.as_ref().unwrap();
                Some((f.get(CLIP_PATH), f.get(CLIP_LIMIT), f.get(RULE_NAME)))
            } else {
                None
            };
            let focus = GetFocus();
            let focused = if GetParent(focus) == hwnd {
                GetDlgCtrlID(focus)
            } else {
                0
            };
            s.stop_recording(hwnd);
            let _redraw = s.freeze_redraw(hwnd);
            let dpi = w as u16 as u32;
            s.form.borrow().as_ref().unwrap().clear();
            if let Some(f) = s.form.borrow_mut().as_mut() {
                f.update_dpi_keep_children(dpi);
            }
            s.backgrounds.replace(Default::default());
            form::dpi_rect(hwnd, l, W, H, dpi);
            s.layout_shell();
            s.layout_page();
            if let Some((path, limit, rule)) = draft {
                let form = s.form.borrow();
                let f = form.as_ref().unwrap();
                f.set(CLIP_PATH, &path);
                f.set(CLIP_LIMIT, &limit);
                f.set(RULE_NAME, &rule);
            }
            if focused > 0 {
                SetFocus(GetDlgItem(hwnd, focused));
            }
            1
        }
        WM_MOVE | WM_SIZE | WM_SHOWWINDOW | WM_WINDOWPOSCHANGED => {
            if let Ok(mut form) = s.form.try_borrow_mut() {
                if let Some(f) = form.as_mut() {
                    let visible = if msg == WM_SHOWWINDOW {
                        Some(w != 0)
                    } else {
                        s.redraw_frozen.get().then_some(true)
                    };
                    if let Err(err) = f.sync(visible) {
                        eprintln!("{err}");
                    }
                }
            }
            0
        }
        _ => 0,
    }
}

unsafe fn focus(hwnd: HWND, clipboard: bool) {
    let s = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Settings);
    let Some(_guard) = s.enter_command() else {
        return;
    };
    let switch_page = clipboard && s.page.get() != 3;
    let first_show = IsWindowVisible(hwnd) == 0;
    if switch_page {
        s.switch_page(hwnd, 3);
    }
    ShowWindow(hwnd, SW_RESTORE);
    SetForegroundWindow(hwnd);
    if switch_page || first_show {
        SetFocus(GetDlgItem(hwnd, NAV + s.page.get() as i32));
    }
}

pub(crate) unsafe fn elevation_result(hwnd: HWND, owner: HWND, text: &str) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Settings;
    if hwnd.is_null() || ptr.is_null() {
        tray::notice(owner, text);
        return;
    }
    (*ptr).update_admin(hwnd);
    let message = match (*ptr).update_startup(hwnd) {
        Ok(()) => text.to_owned(),
        Err(error) => format!("{text} {error}"),
    };
    (*ptr).report(hwnd, &message, ERROR_TEXT);
}

pub(crate) unsafe fn startup_cleanup_result(hwnd: HWND, owner: HWND, result: Result<()>) {
    if let Err(error) = result {
        elevation_result(hwnd, owner, &error);
        return;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Settings;
    if let Some(settings) = ptr.as_ref() {
        settings.update_admin(hwnd);
        match settings.update_startup(hwnd) {
            Ok(()) => settings.report(hwnd, "管理员自启任务已清理。", INK),
            Err(error) => settings.report(hwnd, &error, ERROR_TEXT),
        }
    } else {
        tray::notice(owner, "管理员自启任务已清理。");
    }
}

pub(crate) unsafe fn command_active(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Settings;
    ptr.as_ref().is_some_and(|settings| settings.in_command.get())
}

pub unsafe fn close_for_exit(hwnd: HWND) -> Result<bool> {
    if hwnd.is_null() {
        return Ok(true);
    }
    let s = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Settings);
    if s.in_command.get() {
        s.quit_pending.set(true);
        return Ok(false);
    }
    destroy(hwnd)?;
    Ok(true)
}

pub unsafe fn show(owner: HWND, app: *mut Resident, anchor: HWND, clipboard: bool) -> Result<()> {
    let hwnd = (*app).settings;
    if !hwnd.is_null() {
        focus(hwnd, clipboard);
        return Ok(());
    }
    let settings = Box::new(Settings {
        owner,
        anchor,
        app,
        page: Cell::new(if clipboard { 3 } else { 0 }),
        brushes: [CHROME, CONTENT, WHITE].map(|color| CreateSolidBrush(colorref(color))),
        status_color: Cell::new(INK),
        record: Cell::new(None),
        button_proc: Cell::new(None),
        autorun: Cell::new(false),
        elevated: security::elevated()?,
        rule_index: Cell::new(0),
        rule_key: Cell::new(PasteKey::CtrlV),
        form: RefCell::new(None),
        backgrounds: RefCell::new(Default::default()),
        redraw_frozen: Cell::new(false),
        in_command: Cell::new(false),
        quit_pending: Cell::new(false),
        on_close: Cell::new(None),
    });
    if settings.brushes.iter().any(|brush| brush.is_null()) {
        return Err("无法创建设置中心背景画刷。".into());
    }
    let mut init = Init {
        settings: Box::into_raw(settings),
        result: Ok(()),
    };
    // Present the child HWND paints together with the dialog background.
    let dialog = form::modeless(
        owner,
        Some(proc),
        &mut init as *mut Init as isize,
        WS_EX_COMPOSITED,
    );
    if !init.settings.is_null() {
        drop(Box::from_raw(init.settings));
    }
    init.result?;
    let hwnd = dialog?;
    focus(hwnd, clipboard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_escape_after_recording_cancels_without_closing() {
        let escape = VK_ESCAPE as usize;
        assert!(repeated_escape(WM_KEYDOWN, escape, 1 << 30));
        assert!(!repeated_escape(WM_KEYDOWN, escape, 0));
        assert!(!repeated_escape(WM_KEYUP, escape, 1 << 30));
        assert!(!repeated_escape(WM_KEYDOWN, VK_TAB as usize, 1 << 30));
    }
}
