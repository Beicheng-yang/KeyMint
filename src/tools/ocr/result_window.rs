use super::{copy_selection::{extract_copy_text, CopyState}, preview::Preview, Reply};
use crate::tools::clipboard::monitor::{poll_copy, CopyReply};
use crate::{
    core::{gfx::*, win::*},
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
use windows_sys::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_GETFIRSTVISIBLELINE, EM_GETLINECOUNT, EM_GETSEL, EM_LINESCROLL, EM_SETMARGINS,
    EM_SETREADONLY, EM_SETSEL, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, WM_MOUSELEAVE,
};

const EDIT: i32 = 202;
const COPY: i32 = 203;
const TOGGLE: i32 = 204;
const PIN: i32 = 205;
const POLL: usize = 1;
const BUTTON_TIMER: usize = 2;
const COPY_TIMER: usize = 3;
const COPY_MESSAGE: u32 = crate::app::tray::OCR_COPY;
const WIDTH: i32 = 880;
const HEIGHT: i32 = 560;
const TOP: i32 = 44;

thread_local! {
    static WINDOWS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Split,
    Canvas,
    Minus,
    Reset,
    Plus,
    Fit,
    Scroll,
}

struct Layout {
    preview: Area,
    divider: Area,
    bar: Area,
    zoom: [Area; 4],
    text: Area,
    edit_button: Area,
    scroll: Area,
    pin: Area,
    close: Area,
    copy: Area,
    footer: Area,
}

impl Layout {
    fn new(w: i32, h: i32, d: u32, ratio: f64) -> Self {
        let u = |n| px(n, d);
        let left = ((w as f64 * ratio).round() as i32).clamp(u(280), (w - u(280)).max(u(280)));
        let right = left + u(1);
        let bar = Area {
            x: (left - u(230)) / 2,
            y: h - u(52),
            w: u(230),
            h: u(36),
        };
        let zoom = [(6, 28), (38, 52), (94, 28), (139, 85)].map(|(x, w)| Area {
            x: bar.x + u(x),
            y: bar.y + u(4),
            w: u(w),
            h: u(28),
        });
        Self {
            preview: Area {
                x: 0,
                y: u(TOP),
                w: left,
                h: h - u(TOP),
            },
            divider: Area {
                x: left,
                y: u(TOP),
                w: u(1),
                h: h - u(TOP),
            },
            bar,
            zoom,
            text: Area {
                x: right + u(16),
                y: u(96),
                w: (w - right - u(28)).max(1),
                h: (h - u(168)).max(1),
            },
            scroll: Area {
                x: w - u(10),
                y: u(96),
                w: u(6),
                h: (h - u(168)).max(1),
            },
            edit_button: Area {
                x: right + u(16),
                y: u(50),
                w: u(78),
                h: u(28),
            },
            pin: Area {
                x: w - u(44),
                y: u(50),
                w: u(28),
                h: u(28),
            },
            close: Area {
                x: w - u(42),
                y: u(6),
                w: u(32),
                h: u(32),
            },
            copy: Area {
                x: right + u(16),
                y: h - u(46),
                w: (w - right - u(32)).max(1),
                h: u(36),
            },
            footer: Area {
                x: right,
                y: h - u(56),
                w: w - right,
                h: u(56),
            },
        }
    }

    fn target(&self, p: (i32, i32), d: u32) -> Option<Target> {
        for (area, target) in
            self.zoom
                .iter()
                .zip([Target::Minus, Target::Reset, Target::Plus, Target::Fit])
        {
            if area.contains(p) {
                return Some(target);
            }
        }
        if crate::ui::theme::inset(self.scroll, -px(3, d)).contains(p) {
            return Some(Target::Scroll);
        }
        if self.preview.contains(p) && self.bar.contains(p) {
            return None;
        }
        if p.1 >= self.divider.y && (p.0 - self.divider.x).abs() <= px(3, d) {
            return Some(Target::Split);
        }
        self.preview.contains(p).then_some(Target::Canvas)
    }

    unsafe fn place(&self, hwnd: HWND, d: u32, editing: bool) {
        let edit = if editing {
            crate::ui::theme::inset(self.text, px(12, d))
        } else {
            self.text
        };
        for (id, r) in [
            (EDIT, edit),
            (COPY, self.copy),
            (TOGGLE, self.edit_button),
            (PIN, self.pin),
            (IDCANCEL, self.close),
        ] {
            SetWindowPos(
                GetDlgItem(hwnd, id),
                null_mut(),
                r.x,
                r.y,
                r.w,
                r.h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

struct Init {
    owner: HWND,
    monitor: HMONITOR,
    attached: bool,
    error: Option<String>,
}

struct View {
    init: *mut Init,
    backdrop: Option<Backdrop>,
    preview: Preview,
    result: mpsc::Receiver<Reply>,
    dpi: u32,
    ratio: f64,
    editing: bool,
    topmost: bool,
    status: Option<String>,
    has_selection: bool,
    copy: CopyState<CopyReply>,
    drag: Option<(Target, (i32, i32))>,
    hover: Option<Target>,
    button_hover: HWND,
    hover_since: Instant,
    tooltip: bool,
    scroll_line: i32,
    scroll_changed: Instant,
    scroll_alpha: u8,
    font: HFONT,
    frame: Option<Surface>,
    error: Option<String>,
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font);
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

unsafe fn layout(hwnd: HWND, view: &View) -> Layout {
    let (w, h) = client(hwnd);
    Layout::new(w, h, view.dpi, view.ratio)
}

unsafe fn update_layout(hwnd: HWND, cell: &RefCell<View>) {
    let (layout, dpi, editing) = {
        let v = cell.borrow();
        (layout(hwnd, &v), v.dpi, v.editing)
    };
    layout.place(hwnd, dpi, editing);
    InvalidateRect(hwnd, null(), 0);
}

unsafe fn set_font(hwnd: HWND, cell: &RefCell<View>, dpi: u32) {
    let font = font(13, dpi, false, false);
    let old = {
        let mut v = cell.borrow_mut();
        v.dpi = dpi;
        std::mem::replace(&mut v.font, font)
    };
    SendDlgItemMessageW(hwnd, EDIT, WM_SETFONT, font as usize, 1);
    SendDlgItemMessageW(hwnd, EDIT, EM_SETMARGINS, 3, 0);
    DeleteObject(old);
}

unsafe fn scroll_info(hwnd: HWND) -> (i32, i32) {
    let edit = GetDlgItem(hwnd, EDIT);
    (
        SendMessageW(edit, EM_GETFIRSTVISIBLELINE, 0, 0) as i32,
        SendMessageW(edit, EM_GETLINECOUNT, 0, 0) as i32,
    )
}

unsafe fn scroll_thumb(hwnd: HWND, l: &Layout, dpi: u32) -> Option<(i32, i32, Area)> {
    let (line, count) = scroll_info(hwnd);
    let edit = GetDlgItem(hwnd, EDIT);
    let (_, height) = client(edit);
    let dc = GetDC(edit);
    let previous = SelectObject(dc, SendMessageW(edit, WM_GETFONT, 0, 0) as HFONT);
    let mut metrics: TEXTMETRICW = zeroed();
    GetTextMetricsW(dc, &mut metrics);
    SelectObject(dc, previous);
    ReleaseDC(edit, dc);
    let visible = (height / metrics.tmHeight.max(1)).max(1);
    let overflow = count - visible;
    if overflow <= 0 {
        return None;
    }
    let h = (l.scroll.h * visible / count)
        .max(px(18, dpi))
        .min(l.scroll.h);
    let y = l.scroll.y + (l.scroll.h - h) * line.min(overflow) / overflow;
    Some((line, overflow, Area { y, h, ..l.scroll }))
}

unsafe fn scroll_to(hwnd: HWND, cell: &RefCell<View>, y: i32) {
    let v = cell.borrow();
    let l = layout(hwnd, &v);
    let metrics = scroll_thumb(hwnd, &l, v.dpi);
    drop(v);
    if let Some((line, max, thumb)) = metrics {
        let track = (l.scroll.h - thumb.h).max(1);
        let target = (y - l.scroll.y - thumb.h / 2).clamp(0, track) * max / track;
        SendDlgItemMessageW(hwnd, EDIT, EM_LINESCROLL, 0, (target - line) as isize);
        cell.borrow_mut().scroll_changed = Instant::now();
        InvalidateRect(hwnd, null(), 0);
    }
}

unsafe fn paint(hwnd: HWND, v: &mut View, dc: HDC) -> Result<()> {
    let (w, h) = client(hwnd);
    if w == 0 || h == 0 {
        return Ok(());
    }
    if v.frame.as_ref().is_none_or(|s| s.w != w || s.h != h) {
        v.frame = Some(Surface::new(w, h)?);
    }
    let s = v.frame.as_ref().unwrap();
    let d = v.dpi;
    let l = Layout::new(w, h, d, v.ratio);
    shape(s, Area { x: 0, y: 0, w, h }, 0, WINDOW, 0, d);
    v.preview.draw(s, l.preview, d);
    shape(s, l.divider, 0, SOFT, 0, d);
    shape(s, rect(d, 11, 15, 16, 14), px(4, d), TEAL, 0, d);
    text(
        s,
        Area {
            x: px(35, d),
            y: 0,
            w: px(180, d),
            h: px(TOP, d),
        },
        "提取文字结果",
        INK,
        13,
        true,
        false,
        d,
    );
    if v.editing {
        shape(s, l.text, px(8, d), WHITE, 0x4D2A8C85, d);
    }
    shape(s, l.footer, 0, 0x99FFFFFF, 0, d);
    shape(
        s,
        Area {
            h: px(1, d),
            ..l.footer
        },
        0,
        SOFT,
        0,
        d,
    );
    shadow(s, l.bar, l.bar.h / 2, d, &[(4, 12, -2, 0x1A0B1F1D)]);
    shape(s, l.bar, l.bar.h / 2, WHITE, SOFT, d);
    shape(
        s,
        Area {
            x: l.bar.x + px(130, d),
            y: l.bar.y + px(10, d),
            w: px(1, d),
            h: px(16, d),
        },
        0,
        STRONG,
        0,
        d,
    );
    let zoom = v.preview.percentage(l.preview, d);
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
            12,
            false,
            true,
            d,
        );
    }
    if let Some(status) = &v.status {
        text(s, l.text, status, HINT, 12, false, true, d);
    }
    if let Some((_, _, thumb)) = scroll_thumb(hwnd, &l, v.dpi) {
        shape(
            s,
            thumb,
            thumb.w / 2,
            (u32::from(v.scroll_alpha) << 24) | 0x0F2B2A,
            0,
            d,
        );
    }
    if v.tooltip {
        let tip = Area {
            x: l.copy.x,
            y: l.copy.y - px(28, d),
            w: px(130, d),
            h: px(24, d),
        };
        shape(s, tip, px(6, d), INK, 0, d);
        text(s, tip, if v.has_selection { "复制选中 Ctrl+C" } else { "复制全文 Ctrl+C" }, WHITE, 11, false, true, d);
    }
    BitBlt(dc, 0, 0, w, h, s.dc, 0, 0, SRCCOPY);
    Ok(())
}

unsafe fn draw_button(v: &View, item: &DRAWITEMSTRUCT) -> Result<()> {
    let r = item.rcItem;
    let size = Area {
        x: 0,
        y: 0,
        w: r.right - r.left,
        h: r.bottom - r.top,
    };
    let s = Surface::new(size.w, size.h)?;
    let base = if item.CtlID == COPY as u32 {
        0xFFFAFBFB
    } else {
        WINDOW
    };
    shape(&s, size, 0, base, 0, v.dpi);
    let pressed = item.itemState & ODS_SELECTED != 0;
    let disabled = item.itemState & ODS_DISABLED != 0;
    let hover = item.hwndItem == v.button_hover;
    let copy_label = if v.has_selection { "复制选中" } else { "复制全文" };
    let (label, fill, border, ink, pill) = match item.CtlID as i32 {
        COPY => (
            if v.copy.feedback().is_some() {
                "已复制"
            } else {
                copy_label
            },
            if disabled {
                0x592A8C85
            } else if pressed {
                TEAL_PRESSED
            } else if hover {
                TEAL_HOVER
            } else {
                TEAL
            },
            0,
            WHITE,
            false,
        ),
        TOGGLE => (
            "编辑",
            if v.editing {
                0x242A8C85
            } else if hover {
                0xFFF3F5F5
            } else {
                WHITE
            },
            if v.editing { 0x4D2A8C85 } else { SOFT },
            if v.editing { TEAL } else { SECONDARY },
            true,
        ),
        IDCANCEL => (
            "×",
            if pressed {
                0xFFD13A40
            } else if hover {
                0xFFE5484D
            } else {
                0
            },
            0,
            if hover || pressed { WHITE } else { SECONDARY },
            false,
        ),
        PIN => (
            "♧",
            if v.topmost {
                0x242A8C85
            } else if pressed {
                0x1A0F2B2A
            } else if hover {
                0x0F0F2B2A
            } else {
                0
            },
            0,
            if v.topmost { TEAL } else { SECONDARY },
            false,
        ),
        _ => unreachable!(),
    };
    shape(
        &s,
        size,
        if pill { size.h / 2 } else { px(8, v.dpi) },
        fill,
        border,
        v.dpi,
    );
    match item.CtlID as i32 {
        PIN => icon(&s, size, v.dpi, PIN_ICON, ink),
        IDCANCEL => icon(&s, size, v.dpi, CLOSE_ICON, ink),
        COPY => {
            let elapsed = v.copy.feedback().map_or(0, |start| start.elapsed().as_millis());
            let phase = v.copy.feedback().map_or(0., |_| {
                if elapsed < 150 {
                    elapsed as f32 / 150.
                } else {
                    (1. - elapsed.saturating_sub(1350) as f32 / 150.).clamp(0., 1.)
                }
            });
            let slot = px(16, v.dpi);
            let text_area = Area {
                x: slot,
                w: size.w - slot,
                ..size
            };
            let fill = if disabled { 0xFFB1D4D2 } else { fill };
            if phase < 0.5 {
                text(
                    &s,
                    text_area,
                    copy_label,
                    mix(ink, fill, phase * 2.),
                    13,
                    true,
                    true,
                    v.dpi,
                );
            } else {
                let color = mix(fill, ink, (phase - 0.5) * 2.);
                let icon_area = Area {
                    x: (size.w - px(58, v.dpi)) / 2,
                    w: slot,
                    ..size
                };
                icon(&s, icon_area, v.dpi, CHECK_ICON, color);
                text(&s, text_area, label, color, 13, true, true, v.dpi);
            }
            shape(
                &s,
                crate::ui::theme::inset(size, px(1, v.dpi)),
                px(7, v.dpi),
                0,
                0x2EFFFFFF,
                v.dpi,
            );
        }
        TOGGLE => {
            let slot = px(16, v.dpi);
            let icon_area = Area {
                x: (size.w - px(46, v.dpi)) / 2,
                w: slot,
                ..size
            };
            icon(&s, icon_area, v.dpi, EDIT_ICON, ink);
            text(
                &s,
                Area {
                    x: slot,
                    w: size.w - slot,
                    ..size
                },
                label,
                ink,
                13,
                false,
                true,
                v.dpi,
            );
        }
        _ => unreachable!(),
    }
    if item.itemState & ODS_FOCUS != 0 {
        let mut focus = r;
        InflateRect(&mut focus, -px(4, v.dpi), -px(4, v.dpi));
        DrawFocusRect(s.dc, &focus);
    }
    BitBlt(item.hDC, r.left, r.top, size.w, size.h, s.dc, 0, 0, SRCCOPY);
    Ok(())
}

unsafe fn selection(edit: HWND) -> (usize, usize) {
    let (mut start, mut end) = (0u32, 0u32);
    // Pointer output preserves full UTF-16 offsets beyond the packed 16-bit result.
    SendMessageW(edit, EM_GETSEL, &mut start as *mut u32 as usize, &mut end as *mut u32 as isize);
    (start as usize, end as usize)
}

unsafe fn copy(hwnd: HWND, cell: &RefCell<View>) -> Result<()> {
    if cell.borrow().copy.writing().is_some() {
        return Ok(());
    }
    let edit = GetDlgItem(hwnd, EDIT);
    let len = GetWindowTextLengthW(edit);
    if len == 0 {
        return Ok(());
    }
    let mut chars = vec![0; len as usize + 1];
    let size = GetWindowTextW(edit, chars.as_mut_ptr(), len + 1);
    if size == 0 {
        return Err("无法读取识字文本。".into());
    }
    let (start, end) = selection(edit);
    let chars = extract_copy_text(&chars[..size as usize], start, end);
    if SetTimer(hwnd, COPY_TIMER, 16, None) == 0 {
        return Err("无法启动复制反馈计时器。".into());
    }
    match copy_text(&chars) {
        Ok(receipt) => {
            cell.borrow_mut().copy = CopyState::Writing(receipt);
            InvalidateRect(GetDlgItem(hwnd, COPY), null(), 0);
        }
        Err(error) => {
            cell.borrow_mut().copy = CopyState::Idle;
            KillTimer(hwnd, COPY_TIMER);
            return Err(error);
        }
    }
    Ok(())
}

unsafe extern "system" fn control_proc(hwnd: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let host = GetParent(hwnd);
    let previous = std::mem::transmute::<isize, WNDPROC>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    if m == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, previous.map_or(0, |proc| proc as isize));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        return CallWindowProcW(previous, hwnd, m, w, l);
    }
    let edit = GetDlgCtrlID(hwnd) == EDIT;
    if m == WM_MOUSEWHEEL && edit {
        if SendMessageW(host, WM_MOUSEWHEEL, w, l) != 0 {
            return 0;
        }
        let delta = (w >> 16) as i16 as i32;
        SendMessageW(hwnd, EM_LINESCROLL, 0, (-3 * delta / 120) as isize);
        return 0;
    }
    if m == WM_KEYDOWN {
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        match w as u16 {
            VK_ESCAPE => {
                PostMessageW(host, WM_CLOSE, 0, 0);
                return 0;
            }
            65 if ctrl && edit => {
                SendMessageW(hwnd, EM_SETSEL, 0, -1);
                return 0;
            }
            67 if ctrl && edit => {
                let (start, end) = selection(hwnd);
                if start < end || state(host).as_ref().is_some_and(|cell| !cell.borrow().editing) {
                    SendMessageW(host, COPY_MESSAGE, 0, 0);
                }
                return 0;
            }
            67 if ctrl && state(host).as_ref().is_some_and(|cell| !cell.borrow().editing) => {
                SendMessageW(host, COPY_MESSAGE, 0, 0);
                return 0;
            }
            _ => {}
        }
    }
    if edit && m == WM_CHAR && matches!(w, 1 | 3) {
        return 0;
    }
    let result = CallWindowProcW(previous, hwnd, m, w, l);
    if edit && m == WM_GETDLGCODE && l != 0 && (*(l as *const MSG)).wParam == VK_TAB as usize {
        return result & !((DLGC_WANTTAB | DLGC_WANTALLKEYS) as isize);
    }
    result
}

unsafe fn work_area(hwnd: HWND) -> RECT {
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    info.rcWork
}

unsafe fn fail(hwnd: HWND, cell: &RefCell<View>, e: String) {
    let ptr = std::ptr::from_ref(cell);
    let init = cell.borrow().init;
    if let Some(init) = init.as_mut() {
        init.error = Some(e);
    } else {
        KillTimer(hwnd, BUTTON_TIMER);
        show_error(hwnd, &e);
    }
    if std::ptr::eq(state(hwnd), ptr) {
        DestroyWindow(hwnd);
    }
}

// Drawing and positioning can reenter the dialog. Close after those callbacks unwind.
fn record_error(cell: &RefCell<View>, error: String) {
    cell.borrow_mut().error.get_or_insert(error);
}

unsafe fn sync_backdrop(hwnd: HWND, cell: &RefCell<View>, visible: Option<bool>) {
    let (backdrop, dpi) = {
        let mut view = cell.borrow_mut();
        (view.backdrop.take(), view.dpi)
    };
    // SetWindowPos can synchronously deliver more dialog messages. Release the View
    // borrow and let nested sync calls return while this call owns the decoration.
    let Some(mut backdrop) = backdrop else {
        return;
    };
    match backdrop.sync(hwnd, dpi, visible) {
        Ok(()) => {
            cell.borrow_mut().backdrop = Some(backdrop);
        }
        Err(err) => {
            record_error(cell, err);
        }
    }
}

unsafe fn initialize(hwnd: HWND, cell: &RefCell<View>, monitor: HMONITOR) -> Result<()> {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
    };
    let nc_policy = DWMNCRP_DISABLED;
    DwmSetWindowAttribute(
        hwnd,
        DWMWA_NCRENDERING_POLICY as u32,
        (&nc_policy as *const i32).cast(),
        4,
    );
    SetDialogDpiChangeBehavior(hwnd, DDC_DISABLE_ALL, DDC_DISABLE_ALL);
    let (work, _, d) = shell::monitor(monitor)?;
    let inset = px(5, d) * 2;
    let (work_width, work_height) = (work.right - work.left, work.bottom - work.top);
    let width = (px(WIDTH, d) - inset)
        .min(work_width - px(48, d))
        .max(px(640, d) - inset)
        .min(work_width);
    let height = (px(HEIGHT, d) - inset)
        .min(work_height - px(48, d))
        .max(px(420, d) - inset)
        .min(work_height);
    let left = work.left + (work_width - width) / 2;
    let top = work.top + (work_height - height) / 2;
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
    set_font(hwnd, cell, d);
    if SetWindowPos(hwnd, HWND_NOTOPMOST, x, y, width, height, SWP_NOACTIVATE) == 0 {
        return Err(format!(
            "无法定位识字窗口：{}",
            std::io::Error::last_os_error()
        ));
    }
    for id in [EDIT, COPY, TOGGLE, PIN, IDCANCEL] {
        let control = GetDlgItem(hwnd, id);
        let previous = SetWindowLongPtrW(control, GWLP_WNDPROC, control_proc as *const () as isize);
        if previous == 0 {
            return Err("无法连接 OCR 控件。".into());
        }
        SetWindowLongPtrW(control, GWLP_USERDATA, previous);
    }
    EnableWindow(GetDlgItem(hwnd, COPY), 0);
    EnableWindow(GetDlgItem(hwnd, TOGGLE), 0);
    ShowWindow(GetDlgItem(hwnd, EDIT), SW_HIDE);
    update_layout(hwnd, cell);
    sync_backdrop(hwnd, cell, None);
    if let Some(error) = cell.borrow_mut().error.take() {
        return Err(error);
    }
    if let Ok(reply) = cell.borrow().result.try_recv() {
        apply_reply(hwnd, cell, Ok(reply));
    } else if SetTimer(hwnd, POLL, 50, None) == 0 {
        return Err("无法启动 OCR 窗口计时器。".into());
    }
    if SetTimer(hwnd, BUTTON_TIMER, 40, None) == 0 {
        return Err("无法启动 OCR 窗口计时器。".into());
    }
    Ok(())
}

unsafe fn apply_reply(hwnd: HWND, cell: &RefCell<View>, reply: std::result::Result<Reply, mpsc::TryRecvError>) {
    let (text, status) = match reply {
        Ok(Ok(text)) if text.is_empty() => (String::new(), Some("未识别到文字".into())),
        Ok(Ok(text)) => (text, None),
        Ok(Err(err)) => (err, Some("识别失败".into())),
        Err(mpsc::TryRecvError::Empty) => return,
        Err(mpsc::TryRecvError::Disconnected) => {
            ("识字任务意外退出。".into(), Some("识别失败".into()))
        }
    };
    KillTimer(hwnd, POLL);
    let success = status.is_none();
    cell.borrow_mut().status = if text.is_empty() { status } else { None };
    if !text.is_empty() {
        SetDlgItemTextW(
            hwnd,
            EDIT,
            wide(&text.replace("\r\n", "\n").replace('\n', "\r\n")).as_ptr(),
        );
        ShowWindow(GetDlgItem(hwnd, EDIT), SW_SHOW);
        if GetForegroundWindow() == hwnd {
            SetFocus(GetDlgItem(hwnd, EDIT));
        }
    }
    EnableWindow(GetDlgItem(hwnd, COPY), success as i32);
    EnableWindow(GetDlgItem(hwnd, TOGGLE), success as i32);
    InvalidateRect(hwnd, null(), 0);
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    if msg == WM_INITDIALOG {
        let cell = &*(l as *const RefCell<View>);
        let init = cell.borrow().init;
        SetLastError(0);
        if SetWindowLongPtrW(hwnd, GWLP_USERDATA, l) == 0 && GetLastError() != 0 {
            (*init).error = Some(format!(
                "无法初始化识字窗口：{}",
                std::io::Error::last_os_error()
            ));
            DestroyWindow(hwnd);
            return 0;
        }
        // WM_NCDESTROY owns the allocation from this point on.
        (*init).attached = true;
        let monitor = if (*init).monitor.is_null() {
            MonitorFromWindow((*init).owner, MONITOR_DEFAULTTONEAREST)
        } else {
            (*init).monitor
        };
        if let Err(error) = initialize(hwnd, cell, monitor) {
            fail(hwnd, cell, error);
            return 0;
        }
        return 1;
    }
    // Retain WS_THICKFRAME for the system sizing loop while using the full HWND as client area.
    if matches!(msg, WM_NCCALCSIZE | WM_NCPAINT | WM_NCACTIVATE) {
        SetWindowLongPtrW(
            hwnd,
            DWLP_MSGRESULT as i32,
            if msg == WM_NCACTIVATE { 1 } else { 0 },
        );
        return 1;
    }
    let cell = state(hwnd);
    if cell.is_null() {
        return 0;
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(cell));
        return 0;
    }
    let cell = &*cell;
    match msg {
        WM_DESTROY => {
            for timer in [POLL, BUTTON_TIMER, COPY_TIMER] {
                KillTimer(hwnd, timer);
            }
            WINDOWS.with(|windows| windows.borrow_mut().retain(|&window| window != hwnd));
            let backdrop = cell.borrow_mut().backdrop.take();
            drop(backdrop);
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut p: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut p);
            let result = paint(hwnd, &mut cell.borrow_mut(), dc);
            EndPaint(hwnd, &p);
            if let Err(err) = result {
                record_error(cell, err);
            }
            1
        }
        WM_DRAWITEM => {
            let result = draw_button(&cell.borrow(), &*(l as *const DRAWITEMSTRUCT));
            if let Err(err) = result {
                record_error(cell, err);
            }
            1
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            SetTextColor(w as HDC, colorref(INK));
            let fill = colorref(if cell.borrow().editing { WHITE } else { WINDOW });
            SetBkColor(w as HDC, fill);
            SetDCBrushColor(w as HDC, fill);
            GetStockObject(DC_BRUSH) as isize
        }
        WM_SIZE => {
            update_layout(hwnd, cell);
            1
        }
        WM_WINDOWPOSCHANGED | WM_ACTIVATE => {
            sync_backdrop(hwnd, cell, None);
            0
        }
        WM_SHOWWINDOW => {
            sync_backdrop(hwnd, cell, Some(w != 0));
            0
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
            update_layout(hwnd, cell);
            1
        }
        WM_GETMINMAXINFO => {
            let dpi = cell.borrow().dpi;
            let inset = px(5, dpi) * 2;
            let info = &mut *(l as *mut MINMAXINFO);
            let work = work_area(hwnd);
            info.ptMinTrackSize = POINT {
                x: px(640, dpi) - inset,
                y: px(420, dpi) - inset,
            };
            info.ptMaxTrackSize = POINT {
                x: (work.right - work.left - px(48, dpi) - inset).max(info.ptMinTrackSize.x),
                y: (work.bottom - work.top - px(48, dpi) - inset).max(info.ptMinTrackSize.y),
            };
            1
        }
        WM_NCHITTEST => {
            let (x, y) = shell::point(l);
            let mut p = POINT { x, y };
            ScreenToClient(hwnd, &mut p);
            let v = cell.borrow();
            let lay = layout(hwnd, &v);
            let (width, height) = client(hwnd);
            let edge = px(6, v.dpi);
            let corner = px(10, v.dpi);
            let hit = match (p.x, p.y) {
                (x, y) if x < corner && y < edge || x < edge && y < corner => HTTOPLEFT,
                (x, y) if x >= width - corner && y < edge || x >= width - edge && y < corner => {
                    HTTOPRIGHT
                }
                (x, y) if x < corner && y >= height - edge || x < edge && y >= height - corner => {
                    HTBOTTOMLEFT
                }
                (x, y)
                    if x >= width - corner && y >= height - edge
                        || x >= width - edge && y >= height - corner =>
                {
                    HTBOTTOMRIGHT
                }
                (x, _) if x < edge => HTLEFT,
                (x, _) if x >= width - edge => HTRIGHT,
                (_, y) if y < edge => HTTOP,
                (_, y) if y >= height - edge => HTBOTTOM,
                (_, y) if y < px(TOP, v.dpi) && !lay.close.contains((p.x, p.y)) => HTCAPTION,
                _ => HTCLIENT,
            };
            SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, hit as isize);
            1
        }
        WM_NCLBUTTONDBLCLK if w == HTCAPTION as usize => 1,
        WM_LBUTTONDOWN => {
            let at = shell::point(l);
            let hit = {
                let v = cell.borrow();
                layout(hwnd, &v).target(at, v.dpi)
            };
            if let Some(hit) = hit {
                if hit == Target::Scroll {
                    scroll_to(hwnd, cell, at.1);
                }
                SetCapture(hwnd);
                cell.borrow_mut().drag = Some((hit, at));
            }
            1
        }
        WM_MOUSEMOVE => {
            let at = shell::point(l);
            let mut view = cell.borrow_mut();
            let lay = layout(hwnd, &view);
            let new = lay.target(at, view.dpi);
            let mut resize = false;
            let mut scroll = false;
            if let Some((target, last)) = view.drag {
                match target {
                    Target::Split => {
                        let (width, _) = client(hwnd);
                        let min = px(280, view.dpi);
                        view.ratio =
                            f64::from(at.0.clamp(min, (width - min).max(min))) / f64::from(width);
                        resize = true;
                    }
                    Target::Scroll => scroll = true,
                    Target::Canvas => {
                        view.preview.pan.0 += f64::from(at.0 - last.0);
                        view.preview.pan.1 += f64::from(at.1 - last.1);
                    }
                    _ => {}
                }
                view.drag = Some((target, at));
            }
            let moved = view.hover != new || view.drag.is_some();
            view.hover = new;
            drop(view);
            if scroll {
                scroll_to(hwnd, cell, at.1);
            }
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
                update_layout(hwnd, cell);
            } else if moved {
                InvalidateRect(hwnd, null(), 0);
            }
            1
        }
        WM_MOUSELEAVE => {
            cell.borrow_mut().hover = None;
            InvalidateRect(hwnd, null(), 0);
            1
        }
        WM_CAPTURECHANGED => {
            cell.borrow_mut().drag = None;
            1
        }
        WM_LBUTTONUP => {
            let mut v = cell.borrow_mut();
            let target = v.drag.take();
            let lay = layout(hwnd, &v);
            let d = v.dpi;
            if let Some((target, _)) =
                target.filter(|(target, _)| Some(*target) == lay.target(shell::point(l), d))
            {
                let zoom = v.preview.percentage(lay.preview, d);
                let center = (
                    lay.preview.x + lay.preview.w / 2,
                    lay.preview.y + lay.preview.h / 2,
                );
                match target {
                    Target::Minus if zoom > 25 => {
                        v.preview.change_zoom(zoom - 10, center, lay.preview, d)
                    }
                    Target::Plus if zoom < 400 => {
                        v.preview.change_zoom(zoom + 10, center, lay.preview, d)
                    }
                    Target::Reset => v.preview.reset(Some(100)),
                    Target::Fit => v.preview.reset(None),
                    _ => {}
                }
            }
            drop(v);
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            InvalidateRect(hwnd, null(), 0);
            1
        }
        WM_MOUSEWHEEL => {
            let (x, y) = shell::point(l);
            let mut p = POINT { x, y };
            ScreenToClient(hwnd, &mut p);
            let mut v = cell.borrow_mut();
            let lay = layout(hwnd, &v);
            let dpi = v.dpi;
            if !lay.preview.contains((p.x, p.y)) {
                return 0;
            }
            let zoom = v.preview.percentage(lay.preview, dpi);
            let delta = (w >> 16) as i16 as i32;
            let change = 10 * delta.signum() * (delta.abs() / 120).max(1);
            v.preview
                .change_zoom(zoom + change, (p.x, p.y), lay.preview, dpi);
            InvalidateRect(hwnd, null(), 0);
            SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, 1);
            1
        }
        WM_TIMER if w == POLL => {
            let reply = cell.borrow().result.try_recv();
            if matches!(reply, Err(mpsc::TryRecvError::Empty)) {
                return 1;
            }
            apply_reply(hwnd, cell, reply);
            1
        }
        WM_TIMER if w == BUTTON_TIMER => {
            let error = cell.borrow_mut().error.take();
            if let Some(error) = error {
                fail(hwnd, cell, error);
                return 1;
            }
            let mut p: POINT = zeroed();
            GetCursorPos(&mut p);
            let hit = WindowFromPoint(p);
            let hover = if GetParent(hit) == hwnd && hit != GetDlgItem(hwnd, EDIT) {
                hit
            } else {
                null_mut()
            };
            let (line, count) = scroll_info(hwnd);
            let (start, end) = selection(GetDlgItem(hwnd, EDIT));
            let mut view = cell.borrow_mut();
            let selection_changed = view.has_selection != (start < end);
            view.has_selection = start < end;
            let old = std::mem::replace(&mut view.button_hover, hover);
            if old != hover {
                view.hover_since = Instant::now();
            }
            if line != view.scroll_line {
                view.scroll_line = line;
                view.scroll_changed = Instant::now();
            }
            let elapsed = view.scroll_changed.elapsed().as_millis();
            let alpha = if view.hover == Some(Target::Scroll) {
                71
            } else if elapsed <= 1200 {
                46
            } else {
                (46 * (1400 - elapsed.min(1400)) / 200) as u8
            };
            let tooltip = hover == GetDlgItem(hwnd, COPY)
                && view.hover_since.elapsed() >= Duration::from_millis(650);
            let changed = (count > 1 && alpha != view.scroll_alpha) || tooltip != view.tooltip || (selection_changed && tooltip);
            view.scroll_alpha = alpha;
            view.tooltip = tooltip;
            drop(view);
            if changed {
                InvalidateRect(hwnd, null(), 0);
            }
            if selection_changed {
                InvalidateRect(GetDlgItem(hwnd, COPY), null(), 0);
            }
            if old != hover {
                if !old.is_null() {
                    InvalidateRect(old, null(), 0);
                }
                if !hover.is_null() {
                    InvalidateRect(hover, null(), 0);
                }
            }
            1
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
                        return 1;
                    }
                }
            }
            if cell.borrow_mut().copy.expire(Instant::now()) {
                KillTimer(hwnd, COPY_TIMER);
            }
            InvalidateRect(GetDlgItem(hwnd, COPY), null(), 0);
            1
        }
        COPY_MESSAGE => {
            if IsWindowEnabled(GetDlgItem(hwnd, COPY)) != 0 {
                if let Err(err) = copy(hwnd, cell) {
                    show_error(hwnd, &err);
                }
            }
            1
        }
        WM_COMMAND => match (w & 65535) as i32 {
            IDCANCEL => {
                DestroyWindow(hwnd);
                1
            }
            COPY => {
                SendMessageW(hwnd, COPY_MESSAGE, 0, 0);
                1
            }
            TOGGLE => {
                let editing = {
                    let mut v = cell.borrow_mut();
                    v.editing = !v.editing;
                    v.editing
                };
                SendDlgItemMessageW(hwnd, EDIT, EM_SETREADONLY, (!editing) as usize, 0);
                update_layout(hwnd, cell);
                SetFocus(GetDlgItem(hwnd, EDIT));
                InvalidateRect(GetDlgItem(hwnd, TOGGLE), null(), 0);
                1
            }
            PIN => {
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
                    InvalidateRect(GetDlgItem(hwnd, PIN), null(), 0);
                } else {
                    show_error(hwnd, "无法切换窗口置顶。");
                }
                1
            }
            EDIT if (w >> 16) as u32 == EN_CHANGE && cell.borrow().editing => {
                EnableWindow(
                    GetDlgItem(hwnd, COPY),
                    (GetWindowTextLengthW(GetDlgItem(hwnd, EDIT)) != 0) as i32,
                );
                1
            }
            _ => 0,
        },
        WM_CLOSE => {
            DestroyWindow(hwnd);
            1
        }
        _ => 0,
    }
}

pub(super) unsafe fn show(
    owner: HWND,
    monitor: HMONITOR,
    preview: Preview,
    result: mpsc::Receiver<Reply>,
) -> Result<()> {
    let mut init = Init {
        owner,
        monitor,
        attached: false,
        error: None,
    };
    let raw = Box::into_raw(Box::new(RefCell::new(View {
        init: &raw mut init,
        backdrop: Some(Backdrop::new()?),
        preview,
        result,
        dpi: 96,
        ratio: 0.55,
        editing: false,
        topmost: false,
        status: Some("正在用 CPU 识别…".into()),
        has_selection: false,
        copy: CopyState::Idle,
        drag: None,
        hover: None,
        button_hover: null_mut(),
        hover_since: Instant::now(),
        tooltip: false,
        scroll_line: 0,
        scroll_changed: Instant::now(),
        scroll_alpha: 0,
        font: null_mut(),
        frame: None,
        error: None,
    })));
    // The overlay is destroyed on return. It only supplies the monitor during init.
    let instance = GetModuleHandleW(null());
    let dialog = CreateDialogParamW(instance, 21 as _, null_mut(), Some(procedure), raw as isize);
    let creation_error = dialog.is_null().then(std::io::Error::last_os_error);
    if !init.attached {
        drop(Box::from_raw(raw));
    }
    if let Some(error) = init.error {
        return Err(error);
    }
    if !init.attached || dialog.is_null() || state(dialog) != raw {
        return Err(format!(
            "无法打开识字窗口：{}",
            creation_error.map_or_else(|| "窗口已关闭。".into(), |error| error.to_string())
        ));
    }
    ShowWindow(dialog, SW_SHOW);
    SetForegroundWindow(dialog);
    if state(dialog) != raw {
        return Err(init.error.unwrap_or_else(|| "识字窗口已关闭。".into()));
    }
    let cell = &*raw;
    let error = cell.borrow_mut().error.take();
    if let Some(error) = error {
        fail(dialog, cell, error);
    } else {
        cell.borrow_mut().init = null_mut();
        WINDOWS.with(|windows| windows.borrow_mut().push(dialog));
    }
    init.error.map_or(Ok(()), Err)
}

pub(super) unsafe fn handle_dialog_message(msg: &MSG) -> bool {
    if msg.hwnd.is_null() {
        return false;
    }
    let root = GetAncestor(msg.hwnd, GA_ROOT);
    let active = WINDOWS.with(|windows| windows.borrow().contains(&root));
    // IsDialogMessageW can dispatch a close synchronously.
    active && IsDialogMessageW(root, msg) != 0
}

pub(super) unsafe fn has_copying() -> bool {
    WINDOWS.with(|windows| {
        windows.borrow().iter().any(|&window| {
            state(window).as_ref().is_some_and(|cell| cell.borrow().copy.writing().is_some())
        })
    })
}

pub(super) unsafe fn has_editing() -> bool {
    WINDOWS.with(|windows| {
        windows.borrow().iter().any(|&window| {
            state(window).as_ref().is_some_and(|cell| cell.borrow().editing)
        })
    })
}

pub(super) unsafe fn close_all() {
    let windows = WINDOWS.with(|windows| windows.borrow().clone());
    for window in windows {
        if IsWindow(window) != 0 {
            DestroyWindow(window);
        }
    }
}
