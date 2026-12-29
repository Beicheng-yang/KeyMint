//! 截图翻译两栏非模态窗口（左侧原文/原图，右侧译文结果）。
//! 作者：yangyang

use crate::core::gfx::Area;

const DEFAULT_WIDTH: i32 = 940;
const DEFAULT_HEIGHT: i32 = 560;
const MIN_WIDTH: i32 = 680;
const MIN_HEIGHT: i32 = 440;
const TOP: i32 = 44;
const FOOTER: i32 = 56;
const OUTER_PAD: i32 = 14;
const BODY_TOP_PAD: i32 = 8;
const BODY_BOT_PAD: i32 = 12;
const COL_GAP: i32 = 12;
const CARD_HEADER: i32 = 38;
const CARD_PAD_X: i32 = 12;
const CARD_PAD_Y: i32 = 8;
const MIN_COL: i32 = 260;

fn px(value: i32, dpi: u32) -> i32 {
    (f64::from(value) * f64::from(dpi) / 96.).round() as i32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeftTab {
    Source,
    Image,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Ocr,
    Translating,
    Ready,
    Error,
}

impl Phase {
    fn is_loading(self) -> bool {
        matches!(self, Self::Ocr | Self::Translating)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Split,
    Canvas,
    Minus,
    Reset,
    Plus,
    Fit,
}

struct Layout {
    title: Area,
    pin: Area,
    close_top: Area,
    left_card: Area,
    left_header: Area,
    tab_group: Area,
    tab_source: Area,
    tab_image: Area,
    left_hint: Area,
    left_body: Area,
    left_edit: Area,
    zoom_bar: Area,
    zoom: [Area; 4],
    divider: Area,
    right_card: Area,
    right_header: Area,
    right_title: Area,
    right_hint: Area,
    right_body: Area,
    right_edit: Area,
    right_error_edit: Area,
    retry_inline: Area,
    footer: Area,
    engine_badge: Area,
    btn_close: Area,
    btn_retranslate: Area,
    btn_copy_bilingual: Area,
    btn_copy_translation: Area,
}

fn contains(a: Area, p: (i32, i32)) -> bool {
    p.0 >= a.x && p.0 < a.x + a.w && p.1 >= a.y && p.1 < a.y + a.h
}

impl Layout {
    fn new(w: i32, h: i32, dpi: u32, ratio: f64) -> Self {
        let u = |n| px(n, dpi);
        let pad_x = u(OUTER_PAD);
        let gap = u(COL_GAP);
        let avail = (w - 2 * pad_x - gap).max(1);
        let min_col = u(MIN_COL).min(avail / 2);
        let left_w = ((f64::from(avail) * ratio).round() as i32)
            .clamp(min_col, (avail - min_col).max(min_col));
        let right_x = pad_x + left_w + gap;
        let right_w = (w - pad_x - right_x).max(1);
        let card_y = u(TOP) + u(BODY_TOP_PAD);
        let card_h = (h - u(FOOTER) - u(BODY_BOT_PAD) - card_y).max(u(120));
        let header_h = u(CARD_HEADER);
        let body_y = card_y + header_h + u(1);
        let body_h = (card_y + card_h - body_y).max(1);

        let left_card = Area { x: pad_x, y: card_y, w: left_w, h: card_h };
        let left_header = Area { x: pad_x, y: card_y, w: left_w, h: header_h };
        let tab_group = Area {
            x: pad_x + u(10),
            y: card_y + (header_h - u(26)) / 2,
            w: u(116),
            h: u(26),
        };
        let tab_source = Area {
            x: tab_group.x + u(2),
            y: tab_group.y + u(2),
            w: u(55),
            h: tab_group.h - u(4),
        };
        let tab_image = Area {
            x: tab_source.x + tab_source.w + u(2),
            y: tab_source.y,
            w: tab_group.x + tab_group.w - u(2) - (tab_source.x + tab_source.w + u(2)),
            h: tab_source.h,
        };
        let left_hint = Area {
            x: tab_group.x + tab_group.w + u(8),
            y: card_y,
            w: (left_card.x + left_card.w - u(12) - (tab_group.x + tab_group.w + u(8))).max(0),
            h: header_h,
        };
        let left_body = Area { x: pad_x, y: body_y, w: left_w, h: body_h };
        let left_edit = Area {
            x: left_body.x + u(CARD_PAD_X),
            y: left_body.y + u(CARD_PAD_Y),
            w: (left_body.w - 2 * u(CARD_PAD_X)).max(1),
            h: (left_body.h - 2 * u(CARD_PAD_Y)).max(1),
        };
        let bar_w = u(220).min((left_body.w - u(16)).max(u(120)));
        let zoom_bar = Area {
            x: left_body.x + (left_body.w - bar_w) / 2,
            y: left_body.y + left_body.h - u(46),
            w: bar_w,
            h: u(34),
        };
        let zoom = [(6, 26), (36, 50), (90, 26), (131, 83)].map(|(x, width)| Area {
            x: zoom_bar.x + u(x).min(zoom_bar.w),
            y: zoom_bar.y + u(4),
            w: u(width).min((zoom_bar.w - u(x).min(zoom_bar.w)).max(1)),
            h: u(26),
        });

        let divider = Area {
            x: pad_x + left_w,
            y: card_y,
            w: gap,
            h: card_h,
        };

        let right_card = Area { x: right_x, y: card_y, w: right_w, h: card_h };
        let right_header = Area { x: right_x, y: card_y, w: right_w, h: header_h };
        let right_title = Area {
            x: right_x + u(14),
            y: card_y,
            w: u(88),
            h: header_h,
        };
        let right_hint = Area {
            x: right_title.x + right_title.w + u(4),
            y: card_y,
            w: (right_card.x + right_card.w - u(12) - (right_title.x + right_title.w + u(4)))
                .max(0),
            h: header_h,
        };
        let right_body = Area { x: right_x, y: body_y, w: right_w, h: body_h };
        let right_edit = Area {
            x: right_body.x + u(CARD_PAD_X),
            y: right_body.y + u(CARD_PAD_Y),
            w: (right_body.w - 2 * u(CARD_PAD_X)).max(1),
            h: (right_body.h - 2 * u(CARD_PAD_Y)).max(1),
        };
        let retry_w = u(96);
        let retry_h = u(32);
        let retry_inline = Area {
            x: right_body.x + (right_body.w - retry_w) / 2,
            y: right_body.y + right_body.h - retry_h - u(20),
            w: retry_w,
            h: retry_h,
        };
        let right_error_edit = Area {
            h: (retry_inline.y - u(14) - right_edit.y).max(u(48)),
            ..right_edit
        };

        let footer = Area { x: 0, y: h - u(FOOTER), w, h: u(FOOTER) };
        let btn_h = u(34);
        let btn_y = footer.y + (footer.h - btn_h) / 2;
        let btn_gap = u(8);
        let btn_copy_translation = Area {
            x: w - pad_x - u(104),
            y: btn_y,
            w: u(104),
            h: btn_h,
        };
        let btn_copy_bilingual = Area {
            x: btn_copy_translation.x - btn_gap - u(86),
            y: btn_y,
            w: u(86),
            h: btn_h,
        };
        let btn_retranslate = Area {
            x: btn_copy_bilingual.x - btn_gap - u(86),
            y: btn_y,
            w: u(86),
            h: btn_h,
        };
        let btn_close = Area {
            x: btn_retranslate.x - btn_gap - u(64),
            y: btn_y,
            w: u(64),
            h: btn_h,
        };
        let engine_badge = Area {
            x: pad_x,
            y: btn_y,
            w: (btn_close.x - u(12) - pad_x).max(0),
            h: btn_h,
        };

        let close_top = Area { x: w - u(42), y: u(6), w: u(32), h: u(32) };
        let pin = Area { x: close_top.x - u(36), y: u(8), w: u(28), h: u(28) };
        let title = Area { x: u(36), y: 0, w: (pin.x - u(44)).max(0), h: u(TOP) };

        Self {
            title,
            pin,
            close_top,
            left_card,
            left_header,
            tab_group,
            tab_source,
            tab_image,
            left_hint,
            left_body,
            left_edit,
            zoom_bar,
            zoom,
            divider,
            right_card,
            right_header,
            right_title,
            right_hint,
            right_body,
            right_edit,
            right_error_edit,
            retry_inline,
            footer,
            engine_badge,
            btn_close,
            btn_retranslate,
            btn_copy_bilingual,
            btn_copy_translation,
        }
    }

    fn target(&self, p: (i32, i32), tab: LeftTab) -> Option<Target> {
        if contains(self.divider, p) {
            return Some(Target::Split);
        }
        if tab == LeftTab::Image {
            for (area, target) in self
                .zoom
                .iter()
                .zip([Target::Minus, Target::Reset, Target::Plus, Target::Fit])
            {
                if contains(*area, p) {
                    return Some(target);
                }
            }
            if contains(self.left_body, p) && contains(self.zoom_bar, p) {
                return None;
            }
            if contains(self.left_body, p) {
                return Some(Target::Canvas);
            }
        }
        None
    }
}

fn initial_window_size(work_w: i32, work_h: i32, dpi: u32) -> (i32, i32) {
    let inset = px(5, dpi) * 2;
    let width = (px(DEFAULT_WIDTH, dpi) - inset)
        .min(work_w - px(48, dpi))
        .max(px(MIN_WIDTH, dpi) - inset)
        .min(work_w);
    let height = (px(DEFAULT_HEIGHT, dpi) - inset)
        .min(work_h - px(48, dpi))
        .max(px(MIN_HEIGHT, dpi) - inset)
        .min(work_h);
    (width.max(1), height.max(1))
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn to_edit_text(text: &str) -> String {
    normalize_newlines(text).replace('\n', "\r\n")
}

fn parse_source_lines(raw: &str) -> Vec<String> {
    normalize_newlines(raw)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn format_bilingual(source_text: &str, translated_text: &str) -> String {
    let source_lines = parse_source_lines(source_text);
    let translated_lines = parse_source_lines(translated_text);
    if !source_lines.is_empty() && source_lines.len() == translated_lines.len() {
        source_lines
            .iter()
            .zip(&translated_lines)
            .map(|(source, translated)| format!("{source}\n{translated}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    } else if source_lines.is_empty() {
        translated_lines.join("\n")
    } else if translated_lines.is_empty() {
        source_lines.join("\n")
    } else {
        format!("{}\n\n---\n\n{}", source_lines.join("\n"), translated_lines.join("\n"))
    }
}

fn char_count(text: &str) -> usize {
    text.chars().filter(|ch| !ch.is_whitespace()).count()
}

fn source_hint(phase: Phase, tab: LeftTab, text: &str) -> String {
    if tab == LeftTab::Image {
        return "滚轮缩放 · 拖动平移".into();
    }
    if phase == Phase::Ocr {
        return "识别中…".into();
    }
    let count = char_count(text);
    if count == 0 {
        "可编辑或输入原文".into()
    } else {
        format!("可编辑 · {count} 字")
    }
}

fn result_hint(phase: Phase) -> &'static str {
    match phase {
        Phase::Ocr => "等待识字完成",
        Phase::Translating => "正在翻译…",
        Phase::Ready => "简体中文",
        Phase::Error => "翻译失败",
    }
}

#[cfg(windows)]
mod win {
    use super::{px, *};
    use crate::{
        core::{
            config::{Config, TranslateConfig},
            gfx::Surface,
            win::*,
        },
        tools::{
            clipboard::monitor::{poll_copy, CopyReply},
            ocr::{copy_selection::CopyState, output::OcrError, preview::Preview, EngineUse, PendingOcr},
            translate::{self, Cancel},
        },
        ui::{
            controls::*,
            shell::{self, Backdrop},
        },
    };
    use std::{
        cell::RefCell,
        sync::mpsc,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Graphics::Dwm::{DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY},
        UI::Controls::{
            DRAWITEMSTRUCT, EM_SETMARGINS, EM_SETREADONLY, EM_SETSEL, ODS_DISABLED, ODS_FOCUS,
            ODS_SELECTED, WM_MOUSELEAVE,
        },
    };

    const CLASS_NAME: &str = "KeyMint.Translate.Window";
    const WINDOW_TITLE: &str = "灵键 · 翻译";
    const ERROR_INK: u32 = 0xFFB42318;
    const ERROR_BG: u32 = 0xFFFDF3F2;
    const ERROR_BORDER: u32 = 0x33D92D20;
    const ERROR_DOT: u32 = 0xFFE5484D;

    const ID_CLOSE_TOP: i32 = IDCANCEL;
    const ID_PIN: i32 = 301;
    const ID_TAB_SOURCE: i32 = 302;
    const ID_TAB_IMAGE: i32 = 303;
    const ID_LEFT_EDIT: i32 = 304;
    const ID_RIGHT_EDIT: i32 = 305;
    const ID_RETRY_INLINE: i32 = 306;
    const ID_BTN_CLOSE: i32 = 307;
    const ID_BTN_RETRANSLATE: i32 = 308;
    const ID_BTN_COPY_BILINGUAL: i32 = 309;
    const ID_BTN_COPY_TRANSLATION: i32 = 310;

    const POLL_TIMER: usize = 1;
    const UI_TIMER: usize = 2;
    const COPY_TIMER: usize = 3;

    const WS_VSCROLL: u32 = 0x00200000;

    thread_local! {
        static WINDOWS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CopyKind {
        Translation,
        Bilingual,
    }

    enum JobMessage {
        OcrDone {
            request_id: u64,
            png: Vec<u8>,
            result: std::result::Result<Vec<String>, String>,
        },
        TranslationDone {
            request_id: u64,
            result: translate::Result<translate::Output>,
        },
    }

    struct ActiveJob {
        request_id: u64,
        cancel: Cancel,
        rx: mpsc::Receiver<JobMessage>,
    }

    impl Drop for ActiveJob {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }

    struct Init {
        monitor: HMONITOR,
        attached: bool,
        error: Option<String>,
    }

    struct View {
        init: *mut Init,
        backdrop: Option<Backdrop>,
        dpi: u32,
        ratio: f64,
        tab: LeftTab,
        phase: Phase,
        topmost: bool,
        preview: Option<Preview>,
        source_text: String,
        translated_text: String,
        error_text: String,
        engine_text: String,
        request_id: u64,
        job: Option<ActiveJob>,
        loading_tick: u8,
        copy: CopyState<CopyReply>,
        copy_kind: CopyKind,
        drag: Option<(Target, (i32, i32))>,
        hover: Option<Target>,
        button_hover: HWND,
        font: HFONT,
        frame: Option<Surface>,
        fatal: Option<String>,
    }

    impl View {
        fn cancel_job(&mut self) {
            self.request_id = self.request_id.wrapping_add(1);
            self.job = None;
        }

        fn is_copying(&self) -> bool {
            self.copy.writing().is_some()
        }

        fn is_busy(&self) -> bool {
            self.is_copying() || self.phase.is_loading()
        }
    }

    impl Drop for View {
        fn drop(&mut self) {
            self.cancel_job();
            unsafe {
                if !self.font.is_null() {
                    DeleteObject(self.font);
                }
            }
        }
    }

    unsafe fn client(hwnd: HWND) -> (i32, i32) {
        let mut r: RECT = zeroed();
        GetClientRect(hwnd, &mut r);
        (r.right, r.bottom)
    }

    unsafe fn state(hwnd: HWND) -> *mut RefCell<View> {
        GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _
    }

    unsafe fn layout_of(hwnd: HWND, view: &View) -> Layout {
        let (w, h) = client(hwnd);
        Layout::new(w, h, view.dpi, view.ratio)
    }

    unsafe fn read_control_text(hwnd: HWND, id: i32) -> String {
        let control = GetDlgItem(hwnd, id);
        if control.is_null() {
            return String::new();
        }
        let len = GetWindowTextLengthW(control);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(control, buf.as_mut_ptr(), len + 1);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }

    unsafe fn write_control_text(hwnd: HWND, id: i32, text: &str) {
        let control = GetDlgItem(hwnd, id);
        if !control.is_null() {
            SetWindowTextW(control, wide(&to_edit_text(text)).as_ptr());
        }
    }

    unsafe fn set_font(hwnd: HWND, cell: &RefCell<View>, dpi: u32) {
        let new_font = font(13, dpi, false, false);
        let old = {
            let mut v = cell.borrow_mut();
            v.dpi = dpi;
            std::mem::replace(&mut v.font, new_font)
        };
        for id in [ID_LEFT_EDIT, ID_RIGHT_EDIT] {
            let control = GetDlgItem(hwnd, id);
            if !control.is_null() {
                SendMessageW(control, WM_SETFONT, new_font as usize, 1);
                SendMessageW(control, EM_SETMARGINS, 3, 0);
            }
        }
        if !old.is_null() {
            DeleteObject(old);
        }
    }

    unsafe fn update_layout_and_visibility(hwnd: HWND, cell: &RefCell<View>) {
        let (l, tab, phase, has_source, has_translation) = {
            let v = cell.borrow();
            (
                layout_of(hwnd, &v),
                v.tab,
                v.phase,
                !parse_source_lines(&v.source_text).is_empty(),
                !v.translated_text.trim().is_empty(),
            )
        };
        let show_left_edit = tab == LeftTab::Source && phase != Phase::Ocr;
        let show_right_edit = matches!(phase, Phase::Ready | Phase::Error);
        let show_retry = phase == Phase::Error;
        let right_rect = if phase == Phase::Error {
            l.right_error_edit
        } else {
            l.right_edit
        };

        for (id, r) in [
            (ID_CLOSE_TOP, l.close_top),
            (ID_PIN, l.pin),
            (ID_TAB_SOURCE, l.tab_source),
            (ID_TAB_IMAGE, l.tab_image),
            (ID_LEFT_EDIT, l.left_edit),
            (ID_RIGHT_EDIT, right_rect),
            (ID_RETRY_INLINE, l.retry_inline),
            (ID_BTN_CLOSE, l.btn_close),
            (ID_BTN_RETRANSLATE, l.btn_retranslate),
            (ID_BTN_COPY_BILINGUAL, l.btn_copy_bilingual),
            (ID_BTN_COPY_TRANSLATION, l.btn_copy_translation),
        ] {
            let control = GetDlgItem(hwnd, id);
            if !control.is_null() {
                SetWindowPos(
                    control,
                    null_mut(),
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        ShowWindow(GetDlgItem(hwnd, ID_LEFT_EDIT), if show_left_edit { SW_SHOW } else { SW_HIDE });
        ShowWindow(GetDlgItem(hwnd, ID_RIGHT_EDIT), if show_right_edit { SW_SHOW } else { SW_HIDE });
        ShowWindow(GetDlgItem(hwnd, ID_RETRY_INLINE), if show_retry { SW_SHOW } else { SW_HIDE });
        SendDlgItemMessageW(
            hwnd,
            ID_RIGHT_EDIT,
            EM_SETREADONLY,
            usize::from(phase == Phase::Error),
            0,
        );
        EnableWindow(
            GetDlgItem(hwnd, ID_BTN_RETRANSLATE),
            i32::from(!phase.is_loading() && has_source),
        );
        EnableWindow(
            GetDlgItem(hwnd, ID_BTN_COPY_TRANSLATION),
            i32::from(phase == Phase::Ready && has_translation),
        );
        EnableWindow(
            GetDlgItem(hwnd, ID_BTN_COPY_BILINGUAL),
            i32::from(phase == Phase::Ready && has_translation && has_source),
        );
        EnableWindow(
            GetDlgItem(hwnd, ID_TAB_IMAGE),
            i32::from(cell.borrow().preview.is_some()),
        );
        InvalidateRect(hwnd, null(), 0);
    }

    fn record_error(cell: &RefCell<View>, error: String) {
        cell.borrow_mut().fatal.get_or_insert(error);
    }

    unsafe fn sync_backdrop(hwnd: HWND, cell: &RefCell<View>, visible: Option<bool>) {
        let (backdrop, dpi) = {
            let mut view = cell.borrow_mut();
            (view.backdrop.take(), view.dpi)
        };
        let Some(mut backdrop) = backdrop else {
            return;
        };
        match backdrop.sync(hwnd, dpi, visible) {
            Ok(()) => {
                cell.borrow_mut().backdrop = Some(backdrop);
            }
            Err(err) => record_error(cell, err),
        }
    }

    unsafe fn load_config_label() -> (std::result::Result<TranslateConfig, String>, String) {
        match Config::load() {
            Ok(config) => {
                let label = super::super::engine_label(config.translate.mode, None);
                (Ok(config.translate), label)
            }
            Err(error) => (Err(error), "配置读取失败".into()),
        }
    }

    unsafe fn spawn_translate(
        hwnd: HWND,
        cell: &RefCell<View>,
        lines: Vec<String>,
        config: TranslateConfig,
        configured_label: String,
    ) {
        if lines.is_empty() {
            let mut v = cell.borrow_mut();
            v.cancel_job();
            v.phase = Phase::Error;
            v.translated_text.clear();
            v.error_text = "未识别到可翻译的文字。可在左侧「原文」中输入文字后重试。".into();
            v.engine_text = configured_label;
            drop(v);
            write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
            update_layout_and_visibility(hwnd, cell);
            return;
        }
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let request_id = {
            let mut v = cell.borrow_mut();
            v.cancel_job();
            v.phase = Phase::Translating;
            v.error_text.clear();
            v.engine_text = configured_label;
            v.loading_tick = 0;
            v.request_id
        };
        match std::thread::Builder::new()
            .name("keymint-translate-win".into())
            .spawn(move || {
                let result = translate::lines(&config, &lines, &worker_cancel);
                let _ = tx.send(JobMessage::TranslationDone { request_id, result });
            }) {
            Ok(_) => {
                cell.borrow_mut().job = Some(ActiveJob { request_id, cancel, rx });
                if SetTimer(hwnd, POLL_TIMER, 50, None) == 0 {
                    let mut v = cell.borrow_mut();
                    v.cancel_job();
                    v.phase = Phase::Error;
                    v.error_text = "无法启动翻译轮询计时器。".into();
                    drop(v);
                    write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
                }
            }
            Err(error) => {
                let mut v = cell.borrow_mut();
                v.phase = Phase::Error;
                v.error_text = format!("无法启动翻译线程：{error}");
                drop(v);
                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
            }
        }
        update_layout_and_visibility(hwnd, cell);
    }

    unsafe fn start_translate_from_left(hwnd: HWND, cell: &RefCell<View>) {
        let raw = read_control_text(hwnd, ID_LEFT_EDIT);
        let lines = parse_source_lines(&raw);
        {
            let mut v = cell.borrow_mut();
            v.source_text = normalize_newlines(&raw);
        }
        let (config, label) = load_config_label();
        match config {
            Ok(config) => spawn_translate(hwnd, cell, lines, config, label),
            Err(error) => {
                let mut v = cell.borrow_mut();
                v.cancel_job();
                v.phase = Phase::Error;
                v.error_text = error;
                v.engine_text = label;
                drop(v);
                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
                update_layout_and_visibility(hwnd, cell);
            }
        }
    }

    unsafe fn spawn_ocr_then_translate(hwnd: HWND, cell: &RefCell<View>, png: Vec<u8>) {
        let (config, label) = load_config_label();
        if let Err(error) = config {
            let mut v = cell.borrow_mut();
            v.phase = Phase::Error;
            v.error_text = error;
            v.engine_text = label;
            drop(v);
            write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
            update_layout_and_visibility(hwnd, cell);
            return;
        }
        let mut engine = match EngineUse::begin() {
            Ok(engine) => engine,
            Err(error) => {
                let mut v = cell.borrow_mut();
                v.phase = Phase::Error;
                v.error_text = error;
                v.engine_text = label;
                drop(v);
                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
                update_layout_and_visibility(hwnd, cell);
                return;
            }
        };
        let cancel = Cancel::default();
        let (tx, rx) = mpsc::channel();
        let request_id = {
            let mut v = cell.borrow_mut();
            v.cancel_job();
            v.phase = Phase::Ocr;
            v.error_text.clear();
            v.engine_text = label;
            v.loading_tick = 0;
            v.request_id
        };
        match std::thread::Builder::new()
            .name("keymint-translate-ocr".into())
            .spawn(move || {
                let reply = engine.recognize(png.clone(), false);
                drop(engine);
                let result = match reply {
                    Ok(output) => {
                        let lines = if !output.lines.is_empty() {
                            output.lines.into_iter().map(|line| line.text).collect()
                        } else {
                            parse_source_lines(&output.full_text)
                        };
                        Ok(lines)
                    }
                    Err(OcrError::NoText) => Ok(Vec::new()),
                    Err(OcrError::Engine(err)) => Err(err),
                };
                let _ = tx.send(JobMessage::OcrDone { request_id, png, result });
            }) {
            Ok(_) => {
                cell.borrow_mut().job = Some(ActiveJob { request_id, cancel, rx });
                let _ = SetTimer(hwnd, POLL_TIMER, 50, None);
            }
            Err(error) => {
                let mut v = cell.borrow_mut();
                v.phase = Phase::Error;
                v.error_text = format!("无法启动识字线程：{error}");
                drop(v);
                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
            }
        }
        update_layout_and_visibility(hwnd, cell);
    }

    unsafe fn attach_pending_ocr(
        hwnd: HWND,
        cell: &RefCell<View>,
        ocr_rx: mpsc::Receiver<PendingOcr>,
    ) {
        let (_, label) = load_config_label();
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let request_id = {
            let mut v = cell.borrow_mut();
            v.cancel_job();
            v.phase = Phase::Ocr;
            v.error_text.clear();
            v.engine_text = label;
            v.loading_tick = 0;
            v.request_id
        };
        match std::thread::Builder::new()
            .name("keymint-translate-ocr-wait".into())
            .spawn(move || {
                loop {
                    if worker_cancel.check().is_err() {
                        return;
                    }
                    match ocr_rx.recv_timeout(Duration::from_millis(80)) {
                        Ok((_session, _rev, png, reply)) => {
                            let result = match reply {
                                Ok(output) => {
                                    let lines = if !output.lines.is_empty() {
                                        output.lines.into_iter().map(|line| line.text).collect()
                                    } else {
                                        parse_source_lines(&output.full_text)
                                    };
                                    Ok(lines)
                                }
                                Err(OcrError::NoText) => Ok(Vec::new()),
                                Err(OcrError::Engine(err)) => Err(err),
                            };
                            let _ = tx.send(JobMessage::OcrDone { request_id, png, result });
                            return;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = tx.send(JobMessage::OcrDone {
                                request_id,
                                png: Vec::new(),
                                result: Err("识字任务已意外结束。".into()),
                            });
                            return;
                        }
                    }
                }
            }) {
            Ok(_) => {
                cell.borrow_mut().job = Some(ActiveJob { request_id, cancel, rx });
                let _ = SetTimer(hwnd, POLL_TIMER, 50, None);
            }
            Err(error) => {
                let mut v = cell.borrow_mut();
                v.phase = Phase::Error;
                v.error_text = format!("无法等待识字任务：{error}");
                drop(v);
                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
            }
        }
        update_layout_and_visibility(hwnd, cell);
    }

    unsafe fn poll_job(hwnd: HWND, cell: &RefCell<View>) {
        let message = {
            let v = cell.borrow();
            let Some(job) = &v.job else {
                return;
            };
            match job.rx.try_recv() {
                Ok(msg) => Some(msg),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Some(JobMessage::TranslationDone {
                    request_id: job.request_id,
                    result: Err("后台任务已意外退出。".into()),
                }),
            }
        };
        let Some(msg) = message else { return };
        KillTimer(hwnd, POLL_TIMER);
        let expected = cell.borrow().request_id;
        match msg {
            JobMessage::OcrDone { request_id, png, result } if request_id == expected => {
                cell.borrow_mut().job = None;
                if cell.borrow().preview.is_none() && !png.is_empty() {
                    if let Ok(preview) = Preview::from_png(&png) {
                        cell.borrow_mut().preview = Some(preview);
                    }
                }
                match result {
                    Ok(lines) => {
                        let source_text = lines.join("\n");
                        cell.borrow_mut().source_text = source_text.clone();
                        write_control_text(hwnd, ID_LEFT_EDIT, &source_text);
                        let (config, label) = load_config_label();
                        match config {
                            Ok(config) => spawn_translate(hwnd, cell, lines, config, label),
                            Err(error) => {
                                let mut v = cell.borrow_mut();
                                v.phase = Phase::Error;
                                v.error_text = error;
                                v.engine_text = label;
                                drop(v);
                                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
                                update_layout_and_visibility(hwnd, cell);
                            }
                        }
                    }
                    Err(error) => {
                        let mut v = cell.borrow_mut();
                        v.phase = Phase::Error;
                        v.error_text = error;
                        drop(v);
                        write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
                        update_layout_and_visibility(hwnd, cell);
                    }
                }
            }
            JobMessage::TranslationDone { request_id, result } if request_id == expected => {
                cell.borrow_mut().job = None;
                match result {
                    Ok(output) => {
                        let translated = output.lines.join("\n");
                        {
                            let mut v = cell.borrow_mut();
                            v.phase = Phase::Ready;
                            v.translated_text = translated.clone();
                            v.error_text.clear();
                            v.engine_text = output.engine;
                        }
                        write_control_text(hwnd, ID_RIGHT_EDIT, &translated);
                    }
                    Err(error) => {
                        {
                            let mut v = cell.borrow_mut();
                            v.phase = Phase::Error;
                            v.translated_text.clear();
                            v.error_text = error.clone();
                        }
                        write_control_text(hwnd, ID_RIGHT_EDIT, &error);
                    }
                }
                update_layout_and_visibility(hwnd, cell);
            }
            _ => {}
        }
    }

    unsafe fn paint(hwnd: HWND, v: &mut View, dc: HDC) -> Result<()> {
        let (w, h) = client(hwnd);
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        if v.frame.as_ref().is_none_or(|s| s.w != w || s.h != h) {
            v.frame = Some(Surface::new(w, h)?);
        }
        let s = v.frame.as_ref().unwrap();
        let d = v.dpi;
        let l = Layout::new(w, h, d, v.ratio);

        shape(s, Area { x: 0, y: 0, w, h }, 0, WINDOW, 0, d);
        shape(s, rect(d, 14, 15, 16, 14), px(4, d), TEAL, 0, d);
        text(s, l.title, WINDOW_TITLE, INK, 13, true, false, d);

        let card_r = px(10, d);
        // Left card (source text or original image)
        shape(s, l.left_card, card_r, WHITE, SOFT, d);
        shape(
            s,
            Area { x: l.left_header.x + px(1, d), y: l.left_body.y - px(1, d), w: l.left_header.w - px(2, d), h: px(1, d) },
            0,
            SOFT,
            0,
            d,
        );
        shape(s, l.tab_group, px(7, d), PANEL, 0, d);
        let l_hint = source_hint(v.phase, v.tab, &v.source_text);
        if l.left_hint.w > px(40, d) {
            text(s, l.left_hint, &l_hint, HINT, 11, false, false, d);
        }
        if v.tab == LeftTab::Image {
            if let Some(preview) = &v.preview {
                let saved = SaveDC(s.dc);
                let body = crate::ui::theme::inset(l.left_body, px(1, d));
                IntersectClipRect(s.dc, body.x, body.y, body.x + body.w, body.y + body.h);
                preview.draw(s, body, d);
                RestoreDC(s.dc, saved);
                // Re-stroke card border lightly over bottom edges.
                shape(s, l.left_card, card_r, 0, SOFT, d);
                shadow(s, l.zoom_bar, l.zoom_bar.h / 2, d, &[(4, 12, -2, 0x1A0B1F1D)]);
                shape(s, l.zoom_bar, l.zoom_bar.h / 2, WHITE, SOFT, d);
                if l.zoom_bar.w >= px(160, d) {
                    shape(
                        s,
                        Area {
                            x: l.zoom_bar.x + px(122, d),
                            y: l.zoom_bar.y + px(9, d),
                            w: px(1, d),
                            h: px(16, d),
                        },
                        0,
                        STRONG,
                        0,
                        d,
                    );
                }
                let zoom = preview.percentage(body, d);
                for (i, (area, target)) in l
                    .zoom
                    .into_iter()
                    .zip([Target::Minus, Target::Reset, Target::Plus, Target::Fit])
                    .enumerate()
                {
                    if v.hover == Some(target) {
                        shape(s, area, area.h / 2, 0x0F0F2B2A, 0, d);
                    }
                    let label = match i {
                        0 => "−".into(),
                        1 => format!("{zoom}%"),
                        2 => "+".into(),
                        _ => "适应窗口".into(),
                    };
                    text(
                        s,
                        area,
                        &label,
                        if (i == 0 && zoom <= 25) || (i == 2 && zoom >= 400) {
                            DISABLED
                        } else {
                            SECONDARY
                        },
                        11,
                        false,
                        true,
                        d,
                    );
                }
            }
        } else if v.phase == Phase::Ocr {
            let dots = match v.loading_tick % 4 {
                0 => "",
                1 => ".",
                2 => "..",
                _ => "...",
            };
            text(
                s,
                l.left_body,
                &format!("正在识别截图文字{dots}"),
                HINT,
                13,
                false,
                true,
                d,
            );
        }

        // Right card (translated text / loading / error)
        let right_bg = if v.phase == Phase::Error { ERROR_BG } else { WHITE };
        let right_border = if v.phase == Phase::Error { ERROR_BORDER } else { SOFT };
        shape(s, l.right_card, card_r, right_bg, right_border, d);
        shape(
            s,
            Area { x: l.right_header.x + px(1, d), y: l.right_body.y - px(1, d), w: l.right_header.w - px(2, d), h: px(1, d) },
            0,
            if v.phase == Phase::Error { ERROR_BORDER } else { SOFT },
            0,
            d,
        );
        text(s, l.right_title, "翻译结果", INK, 12, true, false, d);
        if l.right_hint.w > px(40, d) {
            let hint_color = if v.phase == Phase::Error { ERROR_DOT } else { HINT };
            text(s, l.right_hint, result_hint(v.phase), hint_color, 11, false, false, d);
        }
        if v.phase.is_loading() {
            let dots = match v.loading_tick % 4 {
                0 => "",
                1 => ".",
                2 => "..",
                _ => "...",
            };
            let primary = if v.phase == Phase::Ocr {
                format!("等待识字完成后自动翻译{dots}")
            } else {
                format!("正在使用 {} 翻译{dots}", v.engine_text)
            };
            let cy = l.right_body.y + l.right_body.h / 2;
            text(
                s,
                Area { x: l.right_body.x, y: cy - px(20, d), w: l.right_body.w, h: px(24, d) },
                &primary,
                SECONDARY,
                13,
                false,
                true,
                d,
            );
            text(
                s,
                Area { x: l.right_body.x, y: cy + px(8, d), w: l.right_body.w, h: px(20, d) },
                "按 Esc 可取消并关闭",
                HINT,
                11,
                false,
                true,
                d,
            );
        }

        // Subtle drag handle dot inside column gap
        let handle_h = px(28, d);
        shape(
            s,
            Area {
                x: l.divider.x + (l.divider.w - px(3, d)) / 2,
                y: l.divider.y + (l.divider.h - handle_h) / 2,
                w: px(3, d).max(2),
                h: handle_h,
            },
            px(2, d),
            if v.hover == Some(Target::Split) { STRONG } else { SOFT },
            0,
            d,
        );

        // Footer bar + engine source indicator
        shape(s, l.footer, 0, 0x99FFFFFF, 0, d);
        shape(s, Area { h: px(1, d), ..l.footer }, 0, SOFT, 0, d);
        if l.engine_badge.w > px(40, d) {
            let dot_size = px(7, d);
            let dot_color = match v.phase {
                Phase::Ready => TEAL,
                Phase::Error => ERROR_DOT,
                Phase::Ocr | Phase::Translating => HINT,
            };
            let badge_y = l.engine_badge.y + (l.engine_badge.h - dot_size) / 2;
            shape(
                s,
                Area { x: l.engine_badge.x + px(2, d), y: badge_y, w: dot_size, h: dot_size },
                dot_size / 2,
                dot_color,
                0,
                d,
            );
            let label = match v.phase {
                Phase::Ready => v.engine_text.clone(),
                Phase::Ocr => format!("{} · 识别中", v.engine_text),
                Phase::Translating => format!("{} · 翻译中", v.engine_text),
                Phase::Error => format!("{} · 失败", v.engine_text),
            };
            text(
                s,
                Area {
                    x: l.engine_badge.x + dot_size + px(10, d),
                    w: (l.engine_badge.w - dot_size - px(10, d)).max(0),
                    ..l.engine_badge
                },
                &label,
                if v.phase == Phase::Error { ERROR_INK } else { SECONDARY },
                12,
                false,
                false,
                d,
            );
        }

        BitBlt(dc, 0, 0, w, h, s.dc, 0, 0, SRCCOPY);
        Ok(())
    }

    unsafe fn draw_button(v: &View, item: &DRAWITEMSTRUCT) -> Result<()> {
        let r = item.rcItem;
        let size = Area { x: 0, y: 0, w: r.right - r.left, h: r.bottom - r.top };
        if size.w <= 0 || size.h <= 0 {
            return Ok(());
        }
        let s = Surface::new(size.w, size.h)?;
        let id = item.CtlID as i32;
        let pressed = item.itemState & ODS_SELECTED != 0;
        let disabled = item.itemState & ODS_DISABLED != 0;
        let hover = item.hwndItem == v.button_hover;
        let d = v.dpi;

        let base = match id {
            ID_TAB_SOURCE | ID_TAB_IMAGE => PANEL,
            ID_PIN | ID_CLOSE_TOP => WINDOW,
            ID_RETRY_INLINE => ERROR_BG,
            _ => 0xFFFAFBFB,
        };
        shape(&s, size, 0, base, 0, d);

        let copied_translation =
            v.copy_kind == CopyKind::Translation && v.copy.feedback().is_some();
        let copied_bilingual =
            v.copy_kind == CopyKind::Bilingual && v.copy.feedback().is_some();

        match id {
            ID_TAB_SOURCE | ID_TAB_IMAGE => {
                let active = (id == ID_TAB_SOURCE && v.tab == LeftTab::Source)
                    || (id == ID_TAB_IMAGE && v.tab == LeftTab::Image);
                let fill = if active {
                    WHITE
                } else if hover && !disabled {
                    0x140F2B2A
                } else {
                    0
                };
                let border = if active { SOFT } else { 0 };
                shape(&s, size, px(5, d), fill, border, d);
                let ink = if disabled {
                    DISABLED
                } else if active {
                    TEAL
                } else {
                    SECONDARY
                };
                let label = if id == ID_TAB_SOURCE { "原文" } else { "原图" };
                text(&s, size, label, ink, 12, active, true, d);
            }
            ID_CLOSE_TOP => {
                let fill = if pressed {
                    0xFFD13A40
                } else if hover {
                    0xFFE5484D
                } else {
                    0
                };
                let ink = if hover || pressed { WHITE } else { SECONDARY };
                shape(&s, size, px(8, d), fill, 0, d);
                icon(&s, size, d, CLOSE_ICON, ink);
            }
            ID_PIN => {
                let fill = if v.topmost {
                    0x242A8C85
                } else if pressed {
                    0x1A0F2B2A
                } else if hover {
                    0x0F0F2B2A
                } else {
                    0
                };
                let ink = if v.topmost { TEAL } else { SECONDARY };
                shape(&s, size, px(8, d), fill, 0, d);
                icon(&s, size, d, PIN_ICON, ink);
            }
            ID_BTN_COPY_TRANSLATION => {
                let fill = if disabled {
                    0x592A8C85
                } else if pressed {
                    TEAL_PRESSED
                } else if hover {
                    TEAL_HOVER
                } else {
                    TEAL
                };
                shape(&s, size, px(8, d), fill, 0, d);
                if copied_translation {
                    let slot = px(16, d);
                    icon(
                        &s,
                        Area { x: (size.w - px(58, d)) / 2, w: slot, ..size },
                        d,
                        CHECK_ICON,
                        WHITE,
                    );
                    text(
                        &s,
                        Area { x: slot, w: size.w - slot, ..size },
                        "已复制",
                        WHITE,
                        12,
                        true,
                        true,
                        d,
                    );
                } else {
                    text(&s, size, "复制译文", WHITE, 12, true, true, d);
                }
            }
            ID_BTN_COPY_BILINGUAL | ID_BTN_RETRANSLATE | ID_BTN_CLOSE | ID_RETRY_INLINE => {
                let (fill, border, ink, label) = match id {
                    ID_BTN_COPY_BILINGUAL => (
                        if disabled {
                            0xFFF6F7F7
                        } else if pressed {
                            0xFFE5EAE9
                        } else if hover {
                            0xFFF1F4F4
                        } else {
                            WHITE
                        },
                        SOFT,
                        if disabled {
                            DISABLED
                        } else if copied_bilingual {
                            TEAL
                        } else {
                            INK
                        },
                        if copied_bilingual { "已复制" } else { "复制双语" },
                    ),
                    ID_BTN_RETRANSLATE => (
                        if disabled {
                            0xFFF6F7F7
                        } else if pressed {
                            0xFFE5EAE9
                        } else if hover {
                            0xFFF1F4F4
                        } else {
                            WHITE
                        },
                        SOFT,
                        if disabled { DISABLED } else { INK },
                        "重新翻译",
                    ),
                    ID_BTN_CLOSE => (
                        if pressed {
                            0xFFE5EAE9
                        } else if hover {
                            0xFFF1F4F4
                        } else {
                            WHITE
                        },
                        SOFT,
                        SECONDARY,
                        "关闭",
                    ),
                    _ => (
                        if pressed {
                            0x2E2A8C85
                        } else if hover {
                            0x1F2A8C85
                        } else {
                            WHITE
                        },
                        0x4D2A8C85,
                        TEAL,
                        "重试翻译",
                    ),
                };
                shape(&s, size, px(8, d), fill, border, d);
                if id == ID_BTN_COPY_BILINGUAL && copied_bilingual {
                    let slot = px(15, d);
                    icon(
                        &s,
                        Area { x: (size.w - px(58, d)) / 2, w: slot, ..size },
                        d,
                        CHECK_ICON,
                        TEAL,
                    );
                    text(
                        &s,
                        Area { x: slot, w: size.w - slot, ..size },
                        label,
                        TEAL,
                        12,
                        true,
                        true,
                        d,
                    );
                } else {
                    text(&s, size, label, ink, 12, id == ID_RETRY_INLINE, true, d);
                }
            }
            _ => {}
        }

        if item.itemState & ODS_FOCUS != 0 {
            let mut focus = RECT { left: 0, top: 0, right: size.w, bottom: size.h };
            InflateRect(&mut focus, -px(3, d), -px(3, d));
            DrawFocusRect(s.dc, &focus);
        }
        BitBlt(item.hDC, r.left, r.top, size.w, size.h, s.dc, 0, 0, SRCCOPY);
        Ok(())
    }

    unsafe fn start_copy(hwnd: HWND, cell: &RefCell<View>, kind: CopyKind) -> Result<()> {
        if cell.borrow().is_copying() {
            return Ok(());
        }
        let source = read_control_text(hwnd, ID_LEFT_EDIT);
        let translated = read_control_text(hwnd, ID_RIGHT_EDIT);
        let text = match kind {
            CopyKind::Translation => normalize_newlines(&translated),
            CopyKind::Bilingual => format_bilingual(&source, &translated),
        };
        if text.is_empty() {
            return Ok(());
        }
        let payload = wide(&to_edit_text(&text));
        if SetTimer(hwnd, COPY_TIMER, 16, None) == 0 {
            return Err("无法启动复制反馈计时器。".into());
        }
        match copy_text(&payload) {
            Ok(receipt) => {
                let mut v = cell.borrow_mut();
                v.copy = CopyState::Writing(receipt);
                v.copy_kind = kind;
                drop(v);
                InvalidateRect(
                    GetDlgItem(
                        hwnd,
                        if kind == CopyKind::Translation {
                            ID_BTN_COPY_TRANSLATION
                        } else {
                            ID_BTN_COPY_BILINGUAL
                        },
                    ),
                    null(),
                    0,
                );
                Ok(())
            }
            Err(error) => {
                cell.borrow_mut().copy = CopyState::Idle;
                KillTimer(hwnd, COPY_TIMER);
                Err(error)
            }
        }
    }

    unsafe extern "system" fn control_proc(hwnd: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let host = GetParent(hwnd);
        let previous =
            std::mem::transmute::<isize, WNDPROC>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if m == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, previous.map_or(0, |proc| proc as isize));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return CallWindowProcW(previous, hwnd, m, w, l);
        }
        let id = GetDlgCtrlID(hwnd);
        let is_edit = id == ID_LEFT_EDIT || id == ID_RIGHT_EDIT;
        if m == WM_KEYDOWN {
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            match w as u16 {
                VK_ESCAPE => {
                    PostMessageW(host, WM_CLOSE, 0, 0);
                    return 0;
                }
                65 if ctrl && is_edit => {
                    SendMessageW(hwnd, EM_SETSEL, 0, -1);
                    return 0;
                }
                VK_RETURN if ctrl && id == ID_LEFT_EDIT => {
                    PostMessageW(host, WM_COMMAND, ID_BTN_RETRANSLATE as usize, 0);
                    return 0;
                }
                _ => {}
            }
        }
        if is_edit && m == WM_CHAR && w == 1 {
            return 0;
        }
        let result = CallWindowProcW(previous, hwnd, m, w, l);
        if is_edit && m == WM_GETDLGCODE && l != 0 && (*(l as *const MSG)).wParam == VK_TAB as usize
        {
            return result & !((DLGC_WANTTAB | DLGC_WANTALLKEYS) as isize);
        }
        result
    }

    unsafe fn create_child(
        parent: HWND,
        instance: HINSTANCE,
        class: &str,
        caption: &str,
        style: u32,
        id: i32,
    ) -> Result<HWND> {
        let hwnd = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(caption).as_ptr(),
            WS_CHILD | WS_TABSTOP | style,
            0,
            0,
            10,
            10,
            parent,
            id as isize as HMENU,
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(format!("无法创建翻译窗口控件（{id}）。"));
        }
        let previous = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, control_proc as *const () as isize);
        if previous == 0 {
            return Err(format!("无法绑定翻译窗口控件（{id}）。"));
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, previous);
        Ok(hwnd)
    }

    unsafe fn work_area(hwnd: HWND) -> RECT {
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
        info.rcWork
    }

    unsafe fn initialize(hwnd: HWND, cell: &RefCell<View>, monitor: HMONITOR) -> Result<()> {
        let nc_policy = DWMNCRP_DISABLED;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY as u32,
            (&nc_policy as *const i32).cast(),
            4,
        );
        let (work, _, d) = shell::monitor(monitor)?;
        let (work_w, work_h) = (work.right - work.left, work.bottom - work.top);
        let (width, height) = initial_window_size(work_w, work_h, d);
        let left = work.left + (work_w - width) / 2;
        let top = work.top + (work_h - height) / 2;
        let (x, y) = WINDOWS.with(|windows| {
            let windows = windows.borrow();
            let start = i32::from(!windows.is_empty());
            (start..=windows.len() as i32 + 1)
                .flat_map(|step| [step, -step])
                .map(|step| {
                    let offset = px(24, d) * step;
                    (
                        (left + offset).clamp(work.left, work.right - width),
                        (top + offset).clamp(work.top, work.bottom - height),
                    )
                })
                .find(|&(x, y)| {
                    windows.iter().all(|&window| {
                        let mut rect = zeroed();
                        GetWindowRect(window, &mut rect) == 0 || (rect.left, rect.top) != (x, y)
                    })
                })
                .unwrap_or((left, top))
        });

        let instance = GetModuleHandleW(null());
        let edit_style = WS_VISIBLE
            | WS_VSCROLL
            | ES_MULTILINE as u32
            | ES_AUTOVSCROLL as u32
            | ES_WANTRETURN as u32
            | ES_NOHIDESEL as u32;
        let btn_style = WS_VISIBLE | BS_OWNERDRAW as u32;
        create_child(hwnd, instance, "BUTTON", "关闭", btn_style, ID_CLOSE_TOP)?;
        create_child(hwnd, instance, "BUTTON", "置顶", btn_style, ID_PIN)?;
        create_child(hwnd, instance, "BUTTON", "原文", btn_style, ID_TAB_SOURCE)?;
        create_child(hwnd, instance, "BUTTON", "原图", btn_style, ID_TAB_IMAGE)?;
        create_child(hwnd, instance, "EDIT", "", edit_style, ID_LEFT_EDIT)?;
        create_child(hwnd, instance, "EDIT", "", edit_style, ID_RIGHT_EDIT)?;
        create_child(hwnd, instance, "BUTTON", "重试翻译", BS_OWNERDRAW as u32, ID_RETRY_INLINE)?;
        create_child(hwnd, instance, "BUTTON", "关闭", btn_style, ID_BTN_CLOSE)?;
        create_child(hwnd, instance, "BUTTON", "重新翻译", btn_style, ID_BTN_RETRANSLATE)?;
        create_child(hwnd, instance, "BUTTON", "复制双语", btn_style, ID_BTN_COPY_BILINGUAL)?;
        create_child(hwnd, instance, "BUTTON", "复制译文", btn_style, ID_BTN_COPY_TRANSLATION)?;

        set_font(hwnd, cell, d);
        if SetWindowPos(hwnd, HWND_NOTOPMOST, x, y, width, height, SWP_NOACTIVATE) == 0 {
            return Err(format!("无法定位翻译窗口：{}", std::io::Error::last_os_error()));
        }
        let initial_source = cell.borrow().source_text.clone();
        if !initial_source.is_empty() {
            write_control_text(hwnd, ID_LEFT_EDIT, &initial_source);
        }
        update_layout_and_visibility(hwnd, cell);
        sync_backdrop(hwnd, cell, None);
        if let Some(error) = cell.borrow_mut().fatal.take() {
            return Err(error);
        }
        if SetTimer(hwnd, UI_TIMER, 120, None) == 0 {
            return Err("无法启动翻译窗口计时器。".into());
        }
        Ok(())
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_NCCREATE {
            let cs = &*(l as *const CREATESTRUCTW);
            let raw = cs.lpCreateParams as *mut RefCell<View>;
            if raw.is_null() {
                return 0;
            }
            SetLastError(0);
            if SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize) == 0 && GetLastError() != 0 {
                return 0;
            }
            let init = (*raw).borrow().init;
            (*init).attached = true;
            return 1;
        }
        if matches!(msg, WM_NCCALCSIZE | WM_NCPAINT) {
            return 0;
        }
        if msg == WM_NCACTIVATE {
            return 1;
        }
        let cell = state(hwnd);
        if cell.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(cell));
            return 0;
        }
        let cell = &*cell;
        match msg {
            WM_CREATE => {
                let init = cell.borrow().init;
                let monitor = (*init).monitor;
                if let Err(error) = initialize(hwnd, cell, monitor) {
                    (*init).error = Some(error);
                    return -1;
                }
                0
            }
            WM_DESTROY => {
                cell.borrow_mut().cancel_job();
                for timer in [POLL_TIMER, UI_TIMER, COPY_TIMER] {
                    KillTimer(hwnd, timer);
                }
                WINDOWS.with(|windows| windows.borrow_mut().retain(|&window| window != hwnd));
                let backdrop = cell.borrow_mut().backdrop.take();
                drop(backdrop);
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut ps);
                let result = paint(hwnd, &mut cell.borrow_mut(), dc);
                EndPaint(hwnd, &ps);
                if let Err(err) = result {
                    record_error(cell, err);
                }
                0
            }
            WM_DRAWITEM => {
                let result = draw_button(&cell.borrow(), &*(l as *const DRAWITEMSTRUCT));
                if let Err(err) = result {
                    record_error(cell, err);
                }
                1
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let is_right_error =
                    l as HWND == GetDlgItem(hwnd, ID_RIGHT_EDIT) && cell.borrow().phase == Phase::Error;
                SetTextColor(w as HDC, colorref(if is_right_error { ERROR_INK } else { INK }));
                let fill = colorref(if is_right_error { ERROR_BG } else { WHITE });
                SetBkColor(w as HDC, fill);
                SetDCBrushColor(w as HDC, fill);
                GetStockObject(DC_BRUSH) as isize
            }
            WM_SIZE => {
                update_layout_and_visibility(hwnd, cell);
                0
            }
            WM_WINDOWPOSCHANGED | WM_ACTIVATE => {
                sync_backdrop(hwnd, cell, None);
                DefWindowProcW(hwnd, msg, w, l)
            }
            WM_SHOWWINDOW => {
                sync_backdrop(hwnd, cell, Some(w != 0));
                DefWindowProcW(hwnd, msg, w, l)
            }
            WM_DPICHANGED if cell.borrow().init.is_null() => {
                let dpi = w as u16 as u32;
                set_font(hwnd, cell, dpi);
                let r = &*(l as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                update_layout_and_visibility(hwnd, cell);
                0
            }
            WM_GETMINMAXINFO => {
                let dpi = cell.borrow().dpi;
                let inset = px(5, dpi) * 2;
                let info = &mut *(l as *mut MINMAXINFO);
                let work = work_area(hwnd);
                info.ptMinTrackSize = POINT {
                    x: px(MIN_WIDTH, dpi) - inset,
                    y: px(MIN_HEIGHT, dpi) - inset,
                };
                info.ptMaxTrackSize = POINT {
                    x: (work.right - work.left - px(48, dpi) - inset).max(info.ptMinTrackSize.x),
                    y: (work.bottom - work.top - px(48, dpi) - inset).max(info.ptMinTrackSize.y),
                };
                0
            }
            WM_NCHITTEST => {
                let (x, y) = shell::point(l);
                let mut p = POINT { x, y };
                ScreenToClient(hwnd, &mut p);
                let v = cell.borrow();
                let lay = layout_of(hwnd, &v);
                let (width, height) = client(hwnd);
                let edge = px(6, v.dpi);
                let corner = px(10, v.dpi);
                match (p.x, p.y) {
                    (x, y) if x < corner && y < edge || x < edge && y < corner => HTTOPLEFT as isize,
                    (x, y) if x >= width - corner && y < edge || x >= width - edge && y < corner => {
                        HTTOPRIGHT as isize
                    }
                    (x, y) if x < corner && y >= height - edge || x < edge && y >= height - corner => {
                        HTBOTTOMLEFT as isize
                    }
                    (x, y)
                        if x >= width - corner && y >= height - edge
                            || x >= width - edge && y >= height - corner =>
                    {
                        HTBOTTOMRIGHT as isize
                    }
                    (x, _) if x < edge => HTLEFT as isize,
                    (x, _) if x >= width - edge => HTRIGHT as isize,
                    (_, y) if y < edge => HTTOP as isize,
                    (_, y) if y >= height - edge => HTBOTTOM as isize,
                    (_, y)
                        if y < px(TOP, v.dpi)
                            && !lay.close_top.contains((p.x, p.y))
                            && !lay.pin.contains((p.x, p.y)) =>
                    {
                        HTCAPTION as isize
                    }
                    _ => HTCLIENT as isize,
                }
            }
            WM_NCLBUTTONDBLCLK if w == HTCAPTION as usize => 0,
            WM_LBUTTONDOWN => {
                let at = shell::point(l);
                let hit = {
                    let v = cell.borrow();
                    layout_of(hwnd, &v).target(at, v.tab)
                };
                if let Some(hit) = hit {
                    SetCapture(hwnd);
                    cell.borrow_mut().drag = Some((hit, at));
                }
                0
            }
            WM_MOUSEMOVE => {
                let at = shell::point(l);
                let mut view = cell.borrow_mut();
                let lay = layout_of(hwnd, &view);
                let new = lay.target(at, view.tab);
                let mut resize = false;
                if let Some((target, last)) = view.drag {
                    match target {
                        Target::Split => {
                            let (width, _) = client(hwnd);
                            let pad_x = px(OUTER_PAD, view.dpi);
                            let gap = px(COL_GAP, view.dpi);
                            let avail = (width - 2 * pad_x - gap).max(1);
                            let min_col = px(MIN_COL, view.dpi).min(avail / 2);
                            let left_w = (at.0 - pad_x - gap / 2)
                                .clamp(min_col, (avail - min_col).max(min_col));
                            view.ratio = f64::from(left_w) / f64::from(avail);
                            resize = true;
                        }
                        Target::Canvas => {
                            if let Some(preview) = &mut view.preview {
                                preview.pan.0 += f64::from(at.0 - last.0);
                                preview.pan.1 += f64::from(at.1 - last.1);
                            }
                        }
                        _ => {}
                    }
                    view.drag = Some((target, at));
                }
                let moved = view.hover != new || view.drag.is_some();
                view.hover = new;
                drop(view);
                let cursor = match new {
                    Some(Target::Split) => IDC_SIZEWE,
                    Some(Target::Canvas) => IDC_HAND,
                    _ => IDC_ARROW,
                };
                SetCursor(LoadCursorW(null_mut(), cursor));
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                if resize {
                    update_layout_and_visibility(hwnd, cell);
                } else if moved {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_MOUSELEAVE => {
                cell.borrow_mut().hover = None;
                InvalidateRect(hwnd, null(), 0);
                0
            }
            WM_CAPTURECHANGED => {
                cell.borrow_mut().drag = None;
                0
            }
            WM_LBUTTONUP => {
                let mut v = cell.borrow_mut();
                let target = v.drag.take();
                let lay = layout_of(hwnd, &v);
                let d = v.dpi;
                if let Some((target, _)) =
                    target.filter(|(target, _)| Some(*target) == lay.target(shell::point(l), v.tab))
                {
                    if let Some(preview) = &mut v.preview {
                        let body = crate::ui::theme::inset(lay.left_body, px(1, d));
                        let zoom = preview.percentage(body, d);
                        let center = (body.x + body.w / 2, body.y + body.h / 2);
                        match target {
                            Target::Minus if zoom > 25 => {
                                preview.change_zoom(zoom - 10, center, body, d)
                            }
                            Target::Plus if zoom < 400 => {
                                preview.change_zoom(zoom + 10, center, body, d)
                            }
                            Target::Reset => preview.reset(Some(100)),
                            Target::Fit => preview.reset(None),
                            _ => {}
                        }
                    }
                }
                drop(v);
                if GetCapture() == hwnd {
                    ReleaseCapture();
                }
                InvalidateRect(hwnd, null(), 0);
                0
            }
            WM_MOUSEWHEEL => {
                let (x, y) = shell::point(l);
                let mut p = POINT { x, y };
                ScreenToClient(hwnd, &mut p);
                let mut v = cell.borrow_mut();
                if v.tab != LeftTab::Image {
                    return DefWindowProcW(hwnd, msg, w, l);
                }
                let lay = layout_of(hwnd, &v);
                let d = v.dpi;
                let body = crate::ui::theme::inset(lay.left_body, px(1, d));
                if !body.contains((p.x, p.y)) {
                    return DefWindowProcW(hwnd, msg, w, l);
                }
                if let Some(preview) = &mut v.preview {
                    let zoom = preview.percentage(body, d);
                    let delta = (w >> 16) as i16 as i32;
                    let change = 10 * delta.signum() * (delta.abs() / 120).max(1);
                    preview.change_zoom(zoom + change, (p.x, p.y), body, d);
                    InvalidateRect(hwnd, null(), 0);
                    return 0;
                }
                DefWindowProcW(hwnd, msg, w, l)
            }
            WM_KEYDOWN if w as u16 == VK_ESCAPE => {
                DestroyWindow(hwnd);
                0
            }
            WM_TIMER if w == POLL_TIMER => {
                poll_job(hwnd, cell);
                0
            }
            WM_TIMER if w == UI_TIMER => {
                if let Some(error) = cell.borrow_mut().fatal.take() {
                    show_error(hwnd, &error);
                    DestroyWindow(hwnd);
                    return 0;
                }
                let mut p: POINT = zeroed();
                GetCursorPos(&mut p);
                let hit = WindowFromPoint(p);
                let hover = if GetParent(hit) == hwnd
                    && hit != GetDlgItem(hwnd, ID_LEFT_EDIT)
                    && hit != GetDlgItem(hwnd, ID_RIGHT_EDIT)
                {
                    hit
                } else {
                    null_mut()
                };
                let (old, animate) = {
                    let mut v = cell.borrow_mut();
                    let old = std::mem::replace(&mut v.button_hover, hover);
                    let animate = v.phase.is_loading();
                    if animate {
                        v.loading_tick = v.loading_tick.wrapping_add(1);
                    }
                    (old, animate)
                };
                if old != hover {
                    if !old.is_null() {
                        InvalidateRect(old, null(), 0);
                    }
                    if !hover.is_null() {
                        InvalidateRect(hover, null(), 0);
                    }
                }
                if animate {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_TIMER if w == COPY_TIMER => {
                let status = cell.borrow().copy.writing().and_then(poll_copy);
                if let Some(result) = status {
                    match result {
                        Ok(_) => cell.borrow_mut().copy.complete(Instant::now()),
                        Err(error) => {
                            cell.borrow_mut().copy = CopyState::Idle;
                            KillTimer(hwnd, COPY_TIMER);
                            show_error(hwnd, &error);
                            return 0;
                        }
                    }
                }
                if cell.borrow_mut().copy.expire(Instant::now()) {
                    KillTimer(hwnd, COPY_TIMER);
                }
                InvalidateRect(GetDlgItem(hwnd, ID_BTN_COPY_TRANSLATION), null(), 0);
                InvalidateRect(GetDlgItem(hwnd, ID_BTN_COPY_BILINGUAL), null(), 0);
                0
            }
            WM_COMMAND => match (w & 0xFFFF) as i32 {
                ID_CLOSE_TOP | ID_BTN_CLOSE => {
                    DestroyWindow(hwnd);
                    0
                }
                ID_PIN => {
                    let next = !cell.borrow().topmost;
                    if SetWindowPos(
                        hwnd,
                        if next { HWND_TOPMOST } else { HWND_NOTOPMOST },
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    ) != 0
                    {
                        cell.borrow_mut().topmost = next;
                        InvalidateRect(GetDlgItem(hwnd, ID_PIN), null(), 0);
                    } else {
                        show_error(hwnd, "无法切换窗口置顶。");
                    }
                    0
                }
                ID_TAB_SOURCE => {
                    if cell.borrow().tab != LeftTab::Source {
                        cell.borrow_mut().tab = LeftTab::Source;
                        update_layout_and_visibility(hwnd, cell);
                        InvalidateRect(GetDlgItem(hwnd, ID_TAB_SOURCE), null(), 0);
                        InvalidateRect(GetDlgItem(hwnd, ID_TAB_IMAGE), null(), 0);
                    }
                    0
                }
                ID_TAB_IMAGE => {
                    let can_switch = cell.borrow().preview.is_some();
                    if can_switch && cell.borrow().tab != LeftTab::Image {
                        cell.borrow_mut().tab = LeftTab::Image;
                        update_layout_and_visibility(hwnd, cell);
                        InvalidateRect(GetDlgItem(hwnd, ID_TAB_SOURCE), null(), 0);
                        InvalidateRect(GetDlgItem(hwnd, ID_TAB_IMAGE), null(), 0);
                    }
                    0
                }
                ID_BTN_RETRANSLATE | ID_RETRY_INLINE => {
                    if !cell.borrow().phase.is_loading() {
                        start_translate_from_left(hwnd, cell);
                    }
                    0
                }
                ID_BTN_COPY_TRANSLATION => {
                    if let Err(err) = start_copy(hwnd, cell, CopyKind::Translation) {
                        show_error(hwnd, &err);
                    }
                    0
                }
                ID_BTN_COPY_BILINGUAL => {
                    if let Err(err) = start_copy(hwnd, cell, CopyKind::Bilingual) {
                        show_error(hwnd, &err);
                    }
                    0
                }
                ID_LEFT_EDIT if (w >> 16) as u32 == EN_CHANGE => {
                    let raw = read_control_text(hwnd, ID_LEFT_EDIT);
                    let has_source = !parse_source_lines(&raw).is_empty();
                    let (loading, header) = {
                        let mut v = cell.borrow_mut();
                        v.source_text = normalize_newlines(&raw);
                        (v.phase.is_loading(), layout_of(hwnd, &v).left_header)
                    };
                    EnableWindow(
                        GetDlgItem(hwnd, ID_BTN_RETRANSLATE),
                        i32::from(!loading && has_source),
                    );
                    let r = RECT {
                        left: header.x,
                        top: header.y,
                        right: header.x + header.w,
                        bottom: header.y + header.h,
                    };
                    InvalidateRect(hwnd, &r, 0);
                    0
                }
                ID_RIGHT_EDIT if (w >> 16) as u32 == EN_CHANGE && cell.borrow().phase == Phase::Ready => {
                    let raw = read_control_text(hwnd, ID_RIGHT_EDIT);
                    let has_translation = !raw.trim().is_empty();
                    let has_source = !parse_source_lines(&cell.borrow().source_text).is_empty();
                    cell.borrow_mut().translated_text = normalize_newlines(&raw);
                    EnableWindow(GetDlgItem(hwnd, ID_BTN_COPY_TRANSLATION), i32::from(has_translation));
                    EnableWindow(
                        GetDlgItem(hwnd, ID_BTN_COPY_BILINGUAL),
                        i32::from(has_translation && has_source),
                    );
                    0
                }
                _ => 0,
            },
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }

    unsafe fn create_window(
        monitor: HMONITOR,
        preview: Option<Preview>,
        source_text: String,
    ) -> Result<(HWND, *mut RefCell<View>)> {
        let class = wide(CLASS_NAME);
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!("无法注册翻译窗口：{}", std::io::Error::last_os_error()));
        }
        let mut init = Init {
            monitor,
            attached: false,
            error: None,
        };
        let raw = Box::into_raw(Box::new(RefCell::new(View {
            init: &raw mut init,
            backdrop: Some(Backdrop::new()?),
            dpi: 96,
            ratio: 0.5,
            tab: LeftTab::Source,
            phase: Phase::Ocr,
            topmost: false,
            preview,
            source_text,
            translated_text: String::new(),
            error_text: String::new(),
            engine_text: "在线 · 免配翻译".into(),
            request_id: 0,
            job: None,
            loading_tick: 0,
            copy: CopyState::Idle,
            copy_kind: CopyKind::Translation,
            drag: None,
            hover: None,
            button_hover: null_mut(),
            font: null_mut(),
            frame: None,
            fatal: None,
        })));
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide(WINDOW_TITLE).as_ptr(),
            WS_POPUP | WS_THICKFRAME | WS_CLIPCHILDREN,
            0,
            0,
            DEFAULT_WIDTH,
            DEFAULT_HEIGHT,
            null_mut(),
            null_mut(),
            instance,
            raw.cast(),
        );
        let creation_error = hwnd.is_null().then(std::io::Error::last_os_error);
        if !init.attached {
            drop(Box::from_raw(raw));
        }
        if let Some(error) = init.error {
            return Err(error);
        }
        if !init.attached || hwnd.is_null() || state(hwnd) != raw {
            return Err(format!(
                "无法打开翻译窗口：{}",
                creation_error.map_or_else(|| "窗口已关闭。".into(), |error| error.to_string())
            ));
        }
        (*raw).borrow_mut().init = null_mut();
        WINDOWS.with(|windows| windows.borrow_mut().push(hwnd));
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        Ok((hwnd, raw))
    }

    /// 复用原地识字结果打开两栏翻译窗口（不重复运行 OCR）。
    pub(crate) unsafe fn open_text(
        monitor: HMONITOR,
        png: Vec<u8>,
        source_lines: Vec<String>,
    ) -> Result<()> {
        let preview = if png.is_empty() {
            None
        } else {
            Some(Preview::from_png(&png)?)
        };
        let source_text = source_lines.join("\n");
        let (hwnd, raw) = create_window(monitor, preview, source_text)?;
        let cell = &*raw;
        let (config, label) = load_config_label();
        match config {
            Ok(config) => spawn_translate(hwnd, cell, source_lines, config, label),
            Err(error) => {
                let mut v = cell.borrow_mut();
                v.phase = Phase::Error;
                v.error_text = error;
                v.engine_text = label;
                drop(v);
                write_control_text(hwnd, ID_RIGHT_EDIT, &cell.borrow().error_text);
                update_layout_and_visibility(hwnd, cell);
            }
        }
        Ok(())
    }

    /// 关闭截图后先在后台执行 OCR，再自动发起翻译。
    pub(crate) unsafe fn open_image(monitor: HMONITOR, png: Vec<u8>) -> Result<()> {
        let preview = Some(Preview::from_png(&png)?);
        let (hwnd, raw) = create_window(monitor, preview, String::new())?;
        spawn_ocr_then_translate(hwnd, &*raw, png);
        Ok(())
    }

    /// 接管已在途的 Live Text OCR 任务，避免重复识字。
    pub(crate) unsafe fn open_pending_ocr(
        monitor: HMONITOR,
        png: Vec<u8>,
        ocr_rx: mpsc::Receiver<PendingOcr>,
    ) -> Result<()> {
        let preview = if png.is_empty() {
            None
        } else {
            Preview::from_png(&png).ok()
        };
        let (hwnd, raw) = create_window(monitor, preview, String::new())?;
        attach_pending_ocr(hwnd, &*raw, ocr_rx);
        Ok(())
    }

    pub(crate) unsafe fn handle_message(msg: &MSG) -> bool {
        if msg.hwnd.is_null() {
            return false;
        }
        let root = GetAncestor(msg.hwnd, GA_ROOT);
        let active = WINDOWS.with(|windows| windows.borrow().contains(&root));
        active && IsDialogMessageW(root, msg) != 0
    }

    pub(crate) unsafe fn busy() -> bool {
        WINDOWS.with(|windows| {
            windows.borrow().iter().any(|&window| {
                state(window).as_ref().is_some_and(|cell| cell.borrow().is_busy())
            })
        })
    }

    pub(crate) unsafe fn close_all() {
        let windows = WINDOWS.with(|windows| windows.borrow().clone());
        for window in windows {
            if IsWindow(window) != 0 {
                DestroyWindow(window);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) use win::{busy, close_all, handle_message, open_image, open_pending_ocr, open_text};

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: Area, b: Area) -> bool {
        a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
    }

    #[test]
    fn two_column_layout_keeps_cards_controls_and_footer_non_overlapping() {
        for dpi in [96u32, 120, 144] {
            for (w, h) in [(MIN_WIDTH, MIN_HEIGHT), (DEFAULT_WIDTH, DEFAULT_HEIGHT), (1280, 760)] {
                let (w, h) = (px(w, dpi), px(h, dpi));
                let l = Layout::new(w, h, dpi, 0.5);
                assert!(!overlaps(l.left_card, l.right_card));
                assert!(l.left_card.w >= px(MIN_COL, dpi));
                assert!(l.right_card.w >= px(MIN_COL, dpi));
                assert!(l.left_card.x >= 0 && l.right_card.x + l.right_card.w <= w);
                assert!(l.left_card.y >= px(TOP, dpi));
                assert!(l.left_card.y + l.left_card.h <= l.footer.y);
                assert!(!overlaps(l.tab_source, l.tab_image));
                assert!(l.tab_source.x >= l.tab_group.x);
                assert!(l.tab_image.x + l.tab_image.w <= l.tab_group.x + l.tab_group.w);
                assert!(l.left_edit.x >= l.left_body.x && l.left_edit.y >= l.left_body.y);
                assert!(l.right_edit.x >= l.right_body.x && l.right_edit.y >= l.right_body.y);
                assert!(l.right_error_edit.y + l.right_error_edit.h <= l.retry_inline.y);
                assert!(l.engine_badge.x + l.engine_badge.w <= l.btn_close.x);
                assert!(!overlaps(l.btn_close, l.btn_retranslate));
                assert!(!overlaps(l.btn_retranslate, l.btn_copy_bilingual));
                assert!(!overlaps(l.btn_copy_bilingual, l.btn_copy_translation));
                assert!(l.btn_copy_translation.x + l.btn_copy_translation.w <= w);
            }
        }
    }

    #[test]
    fn layout_clamps_split_ratio_and_routes_image_hit_targets() {
        let l = Layout::new(940, 560, 96, 0.05);
        assert_eq!(l.left_card.w, MIN_COL);
        let l = Layout::new(940, 560, 96, 0.95);
        assert_eq!(l.right_card.w, MIN_COL);
        let l = Layout::new(940, 560, 96, 0.5);
        let div_center = (l.divider.x + l.divider.w / 2, l.divider.y + l.divider.h / 2);
        assert_eq!(l.target(div_center, LeftTab::Source), Some(Target::Split));
        let body_center = (l.left_body.x + l.left_body.w / 2, l.left_body.y + l.left_body.h / 2);
        assert_eq!(l.target(body_center, LeftTab::Source), None);
        assert_eq!(l.target(body_center, LeftTab::Image), Some(Target::Canvas));
        let minus = (l.zoom[0].x + l.zoom[0].w / 2, l.zoom[0].y + l.zoom[0].h / 2);
        assert_eq!(l.target(minus, LeftTab::Image), Some(Target::Minus));
    }

    #[test]
    fn source_parsing_and_bilingual_formatting_handle_crlf_and_edits() {
        assert_eq!(
            parse_source_lines("  Hello  \r\n\r\n World \r Third "),
            vec!["Hello", "World", "Third"]
        );
        assert_eq!(to_edit_text("a\r\nb\rc\nd"), "a\r\nb\r\nc\r\nd");
        assert_eq!(
            format_bilingual("Hello\r\nWorld", "你好\n世界"),
            "Hello\n你好\n\nWorld\n世界"
        );
        assert_eq!(
            format_bilingual("Line 1\nLine 2", "合并后的译文"),
            "Line 1\nLine 2\n\n---\n\n合并后的译文"
        );
        assert_eq!(format_bilingual("", "你好"), "你好");
        assert_eq!(source_hint(Phase::Ocr, LeftTab::Source, ""), "识别中…");
        assert_eq!(source_hint(Phase::Ready, LeftTab::Image, "abc"), "滚轮缩放 · 拖动平移");
        assert_eq!(source_hint(Phase::Ready, LeftTab::Source, "Hi 你"), "可编辑 · 3 字");
    }

    #[test]
    fn initial_window_size_clamps_to_small_monitors() {
        let (w, h) = initial_window_size(1920, 1080, 96);
        assert_eq!((w, h), (DEFAULT_WIDTH - 10, DEFAULT_HEIGHT - 10));
        let (sw, sh) = initial_window_size(700, 460, 96);
        assert!(sw <= 700 && sh <= 460);
    }
}
