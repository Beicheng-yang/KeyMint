mod stitch;

use super::{overlay::*, save_name::CaptureKind, *};
use crate::{
    tools::clipboard::monitor::{poll_copy, CopyReply},
    ui::{controls, shell},
};
use std::{cell::Cell, time::Duration};
use stitch::{dock, Bottom, Step, Stitch};
use windows_sys::Win32::{Graphics::Dwm::DwmFlush, UI::Controls::WM_MOUSELEAVE};

const BAR_CLASS: &str = "KeyMint.ScrollCapture";
const FRAME_CLASS: &str = "KeyMint.ScrollFrame";
const CAPTURE_TIMER: usize = 1;
const COMMAND: u32 = WM_APP + 0x6c;
const FINISH: usize = 1;
const CANCEL: usize = 2;
const TOGGLE: usize = 3;
const COPY: usize = 4;
const SAVE: usize = 5;
const PIN: usize = 6;
const OCR: usize = 7;

fn area(x: i32, y: i32, w: i32, h: i32) -> Area {
    Area { x, y, w, h }
}

struct Screen {
    work: RECT,
    dpi: u32,
}

unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    l: LPARAM,
) -> BOOL {
    if let Ok((work, _, dpi)) = shell::monitor(monitor) {
        (*(l as *mut Vec<Screen>)).push(Screen { work, dpi });
    }
    1
}

fn placement(selection: Area, screens: &[Screen]) -> Option<(Area, u32, bool)> {
    for side in 0..4 {
        for screen in screens {
            let vertical = side >= 2;
            let px = |n| controls::px(n, screen.dpi);
            let (w, h) = if vertical {
                (px(158), px(146))
            } else {
                (px(474), px(44))
            };
            let r = screen.work;
            if let Some((x, y)) = dock(
                (selection.x, selection.y, selection.w, selection.h),
                (r.left, r.top, r.right, r.bottom),
                (w, h),
                px(8),
                side,
            ) {
                return Some((area(x, y, w, h), screen.dpi, vertical));
            }
        }
    }
    None
}

struct Window(HWND);

impl Window {
    unsafe fn new(class: &str, a: Area, ex: u32, data: *const std::ffi::c_void) -> Result<Self> {
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | ex,
            wide(class).as_ptr(),
            wide("长截图").as_ptr(),
            WS_POPUP,
            a.x,
            a.y,
            a.w,
            a.h,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            data,
        );
        if hwnd.is_null() {
            return Err("无法创建长截图窗口。".into());
        }
        Ok(Self(hwnd))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn frame_windows(a: Area) -> Result<Vec<Window>> {
    shell::register(FRAME_CLASS, Some(frame_proc))?;
    let mut frames = Vec::with_capacity(4);
    // 框线离选区 1px，向外绘制 3px，独立窗口的矩形也不进入采集区域。
    for r in [
        area(a.x - 4, a.y - 4, a.w + 8, 3),
        area(a.x - 4, a.y + a.h + 1, a.w + 8, 3),
        area(a.x - 4, a.y - 1, 3, a.h + 2),
        area(a.x + a.w + 1, a.y - 1, 3, a.h + 2),
    ] {
        let frame = Window::new(
            FRAME_CLASS,
            r,
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            null(),
        )?;
        let s = Surface::new(r.w, r.h)?;
        controls::shape(&s, area(0, 0, r.w, r.h), 0, controls::TEAL, 0, 96);
        shell::present(frame.0, &s, Some(POINT { x: r.x, y: r.y }))?;
        ShowWindow(frame.0, SW_SHOWNOACTIVATE);
        frames.push(frame);
    }
    Ok(frames)
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Capture {
        height: usize,
        auto: bool,
        note: Option<&'static str>,
    },
    Result {
        height: usize,
        limited: bool,
        copying: bool,
    },
}

struct Bar {
    view: Cell<View>,
    font: HFONT,
    frame: Surface,
    dpi: u32,
    vertical: bool,
    hover: Cell<Option<usize>>,
}

impl Drop for Bar {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font);
        }
    }
}

impl Bar {
    unsafe fn new(r: Area, dpi: u32, vertical: bool, view: View) -> Result<Self> {
        let frame = Surface::new(r.w, r.h)?;
        let font = controls::font(13, dpi, false, false);
        if font.is_null() {
            return Err("无法创建长截图字体。".into());
        }
        Ok(Self {
            view: Cell::new(view),
            font,
            frame,
            dpi,
            vertical,
            hover: Cell::new(None),
        })
    }

    fn px(&self, n: i32) -> i32 {
        controls::px(n, self.dpi)
    }

    fn items(&self) -> [(usize, &'static str, Area); 5] {
        let p = |n| self.px(n);
        let button = |action, name, x, y, w, h| (action, name, area(p(x), p(y), p(w), p(h)));
        let empty = button(0, "", 0, 0, 0, 0);
        match self.view.get() {
            View::Capture { auto, .. } => {
                let toggle = if auto {
                    "暂停自动滚动"
                } else {
                    "继续自动滚动"
                };
                if self.vertical {
                    [
                        button(TOGGLE, toggle, 8, 57, 142, 26),
                        button(FINISH, "完成 (Enter)", 8, 85, 142, 26),
                        button(CANCEL, "✕ (Esc)", 8, 113, 142, 26),
                        empty,
                        empty,
                    ]
                } else {
                    [
                        button(TOGGLE, toggle, 202, 6, 108, 32),
                        button(FINISH, "完成 (Enter)", 314, 6, 92, 32),
                        button(CANCEL, "✕ (Esc)", 411, 6, 55, 32),
                        empty,
                        empty,
                    ]
                }
            }
            View::Result { copying, .. } => {
                let copy = if copying { "复制中…" } else { "复制" };
                [
                    button(COPY, copy, 174, 6, 56, 32),
                    button(SAVE, "保存", 233, 6, 49, 32),
                    button(PIN, "贴图", 285, 6, 49, 32),
                    button(OCR, "识字", 337, 6, 49, 32),
                    button(CANCEL, "关闭 (Esc)", 390, 6, 76, 32),
                ]
            }
        }
    }

    fn hit(&self, l: LPARAM) -> Option<usize> {
        let p = shell::point(l);
        self.items()
            .into_iter()
            .find(|(_, _, r)| r.contains(p))
            .map(|(id, _, _)| id)
    }

    unsafe fn paint(&self, hwnd: HWND) {
        let frame = &self.frame;
        let p = |n| self.px(n);
        let r = area(0, 0, frame.w, frame.h);
        controls::shape(frame, r, 0, controls::WINDOW, controls::SOFT, self.dpi);
        for (id, _, bounds) in self.items() {
            if id == 0 {
                continue;
            }
            let fill = if id == FINISH {
                if self.hover.get() == Some(id) {
                    controls::TEAL_HOVER
                } else {
                    controls::TEAL
                }
            } else if self.hover.get() == Some(id) {
                0xFFE3F4F0
            } else {
                continue;
            };
            controls::shape(frame, bounds, p(7), fill, 0, self.dpi);
        }
        let dc = frame.dc;
        let old = SelectObject(dc, self.font);
        SetBkMode(dc, TRANSPARENT as _);
        let (height, note, width) = match self.view.get() {
            View::Capture { height, note, .. } => {
                (height, note, if self.vertical { 158 } else { 202 })
            }
            View::Result {
                height, limited, ..
            } => (height, limited.then_some("已达上限，保留已拼接部分"), 174),
        };
        let title_h = if note.is_some() || self.vertical {
            25
        } else {
            44
        };
        label(
            dc,
            area(0, 0, p(width), p(title_h)),
            &format!("长截图 · {height} px"),
            INK,
        );
        if let Some(note) = note {
            label(dc, area(0, p(22), p(width), p(18)), note, mica::SECONDARY);
        }
        for (id, name, bounds) in self.items() {
            if id != 0 {
                label(dc, bounds, name, if id == FINISH { WHITE } else { INK });
            }
        }
        SelectObject(dc, old);
        let mut ps: PAINTSTRUCT = zeroed();
        let target = BeginPaint(hwnd, &mut ps);
        BitBlt(target, 0, 0, r.w, r.h, dc, 0, 0, SRCCOPY);
        EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let data = (*(l as *const CREATESTRUCTW)).lpCreateParams;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, data as isize);
    }
    let bar = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Bar;
    if let Some(bar) = bar.as_ref() {
        match msg {
            WM_PAINT => {
                bar.paint(hwnd);
                return 0;
            }
            WM_MOUSEACTIVATE if matches!(bar.view.get(), View::Capture { .. }) => {
                return MA_NOACTIVATE as isize;
            }
            WM_MOUSEMOVE => {
                let hit = bar.hit(l);
                if bar.hover.replace(hit) != hit {
                    InvalidateRect(hwnd, null(), 0);
                }
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
            }
            WM_MOUSELEAVE => {
                bar.hover.set(None);
                InvalidateRect(hwnd, null(), 0);
            }
            WM_LBUTTONUP => {
                if let Some(id) = bar.hit(l) {
                    PostMessageW(hwnd, COMMAND, id, 0);
                }
            }
            _ => {}
        }
    }
    if matches!(msg, WM_CLOSE | WM_DISPLAYCHANGE) {
        PostMessageW(hwnd, COMMAND, CANCEL, 0);
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
}

unsafe fn make_bar(r: Area, bar: Option<&Bar>, no_activate: bool) -> Result<Window> {
    let flags = if no_activate { WS_EX_NOACTIVATE } else { 0 };
    let window = Window::new(
        BAR_CLASS,
        r,
        flags,
        bar.map_or(null(), |bar| (bar as *const Bar).cast()),
    )?;
    if let Some(bar) = bar {
        let radius = bar.px(20);
        let region = CreateRoundRectRgn(0, 0, r.w + 1, r.h + 1, radius, radius);
        if !region.is_null() && SetWindowRgn(window.0, region, 0) == 0 {
            DeleteObject(region);
        }
        ShowWindow(
            window.0,
            if no_activate {
                SW_SHOWNOACTIVATE
            } else {
                SW_SHOW
            },
        );
    }
    Ok(window)
}

thread_local! {
    static HOTKEY_WINDOW: Cell<HWND> = const { Cell::new(null_mut()) };
}

unsafe extern "system" fn keyboard(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let key = (*(l as *const KBDLLHOOKSTRUCT)).vkCode;
        let id = match key as u16 {
            VK_ESCAPE => CANCEL,
            VK_RETURN => FINISH,
            _ => 0,
        };
        if id != 0 {
            if matches!(w as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
                HOTKEY_WINDOW.with(|window| PostMessageW(window.get(), COMMAND, id, 0));
            }
            return 1;
        }
    }
    CallNextHookEx(null_mut(), code, w, l)
}

unsafe extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && w == WM_LBUTTONDOWN as usize {
        HOTKEY_WINDOW.with(|window| PostMessageW(window.get(), COMMAND, FINISH, 0));
        return 1;
    }
    CallNextHookEx(null_mut(), code, w, l)
}

struct Hook(HHOOK);

impl Hook {
    unsafe fn new(kind: i32, proc: HOOKPROC) -> Result<Self> {
        let hook = SetWindowsHookExW(kind, proc, GetModuleHandleW(null()), 0);
        if hook.is_null() {
            return Err("无法监听长截图的结束操作。".into());
        }
        Ok(Self(hook))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe {
            UnhookWindowsHookEx(self.0);
        }
    }
}

struct SessionKeys {
    _key: Hook,
    _mouse: Option<Hook>,
}

impl SessionKeys {
    unsafe fn new(hwnd: HWND, hide_bar: bool) -> Result<Self> {
        let key = Hook::new(WH_KEYBOARD_LL, Some(keyboard))?;
        let mouse = hide_bar
            .then(|| Hook::new(WH_MOUSE_LL, Some(mouse)))
            .transpose()?;
        HOTKEY_WINDOW.with(|window| window.set(hwnd));
        Ok(Self {
            _key: key,
            _mouse: mouse,
        })
    }
}

impl Drop for SessionKeys {
    fn drop(&mut self) {
        HOTKEY_WINDOW.with(|window| window.set(null_mut()));
    }
}

unsafe fn get_message(msg: &mut MSG) -> bool {
    let result = GetMessageW(msg, null_mut(), 0, 0);
    if result == 0 {
        PostQuitMessage(msg.wParam as i32);
    }
    result > 0
}

unsafe fn dispatch(msg: &MSG) {
    TranslateMessage(msg);
    DispatchMessageW(msg);
}

unsafe fn read_frame(a: Area, s: &Surface) -> Result<()> {
    let screen = GetDC(null_mut());
    let ok = BitBlt(s.dc, 0, 0, a.w, a.h, screen, a.x, a.y, SRCCOPY | CAPTUREBLT);
    ReleaseDC(null_mut(), screen);
    if ok == 0 {
        return Err("无法读取滚动选区。".into());
    }
    GdiFlush();
    Ok(())
}

unsafe fn center_mouse(center: POINT) {
    let mut start = center;
    GetCursorPos(&mut start);
    for i in 1..=6 {
        SetCursorPos(
            start.x + (center.x - start.x) * i / 6,
            start.y + (center.y - start.y) * i / 6,
        );
        std::thread::sleep(Duration::from_millis(8));
    }
}

unsafe fn wheel(a: Area, target: HWND) -> std::result::Result<bool, &'static str> {
    let mut point: POINT = zeroed();
    if GetCursorPos(&mut point) == 0 || !a.contains((point.x, point.y)) {
        return Ok(false);
    }
    if [VK_CONTROL, VK_SHIFT, VK_MENU]
        .into_iter()
        .any(|key| GetAsyncKeyState(i32::from(key)) < 0)
    {
        return Ok(false);
    }
    if target.is_null() || GetAncestor(WindowFromPoint(point), GA_ROOT) != target {
        return Err("未命中窗口，请手动滚动");
    }
    let mut routing = MOUSEWHEEL_ROUTING_FOCUS;
    SystemParametersInfoW(
        SPI_GETMOUSEWHEELROUTING,
        0,
        (&mut routing as *mut u32).cast(),
        0,
    );
    if routing != MOUSEWHEEL_ROUTING_MOUSE_POS
        && GetAncestor(GetForegroundWindow(), GA_ROOT) != target
    {
        return Err("请激活原窗口后继续");
    }
    // 单格滚轮为常见网页保留较大的重叠区域。
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                mouseData: (-120i32) as u32,
                dwFlags: MOUSEEVENTF_WHEEL,
                ..zeroed()
            },
        },
    };
    if SendInput(1, &input, size_of::<INPUT>() as i32) != 1 {
        return Err("滚动受限，请手动滚动");
    }
    Ok(true)
}

unsafe fn capture(
    a: Area,
    placed: Option<(Area, u32, bool)>,
    center: POINT,
) -> Result<Option<(Stitch, bool)>> {
    Stitch::height_limit(a.w as usize, a.h as usize)?;
    let mut prev = Surface::new(a.w, a.h)?;
    let mut next = Surface::new(a.w, a.h)?;
    let target = GetAncestor(WindowFromPoint(center), GA_ROOT);
    center_mouse(center);
    read_frame(a, &prev)?;
    let mut stitch = Stitch::new(a.w as usize, a.h as usize, prev.pixels())?;
    if stitch.at_limit() {
        return Ok(Some((stitch, true)));
    }
    let mut auto = true;
    let mut note = None;
    let mut bottom = Bottom::default();
    let mut missed = 0;
    let view = View::Capture {
        height: stitch.height(),
        auto,
        note,
    };
    let bar = placed
        .map(|(r, dpi, vertical)| Bar::new(r, dpi, vertical, view))
        .transpose()?;
    let window = make_bar(placed.map_or(area(0, 0, 0, 0), |p| p.0), bar.as_ref(), true)?;
    let _frames = if bar.is_some() {
        frame_windows(a)?
    } else {
        Vec::new()
    };
    let hwnd = window.0;
    let keys = SessionKeys::new(hwnd, bar.is_none())?;
    if SetTimer(hwnd, CAPTURE_TIMER, 220, None) == 0 {
        return Err("无法启动长截图计时器。".into());
    }
    let mut sent = false;
    let mut msg = zeroed();
    while get_message(&mut msg) {
        if msg.hwnd != hwnd {
            dispatch(&msg);
            continue;
        }
        let finishing = msg.message == COMMAND && msg.wParam == FINISH;
        match (msg.message, msg.wParam) {
            (COMMAND, CANCEL) => break,
            (COMMAND, TOGGLE) => {
                auto = !auto;
                if auto {
                    note = None;
                }
                bottom = Bottom::default();
                missed = 0;
                sent = false;
            }
            (COMMAND, FINISH) | (WM_TIMER, CAPTURE_TIMER) => {
                read_frame(a, &next)?;
                let Ok(step) = stitch.append(prev.pixels(), next.pixels()) else {
                    return Ok(Some((stitch, true)));
                };
                if bottom.observe(&step, sent) {
                    return Ok(Some((stitch, false)));
                }
                match step {
                    Step::Limit => return Ok(Some((stitch, true))),
                    Step::Added(_) => {
                        std::mem::swap(&mut prev, &mut next);
                        missed = 0;
                        note = None;
                    }
                    Step::Still => {
                        missed = 0;
                    }
                    Step::Unmatched => {
                        missed = (missed + 1).min(2);
                        if missed >= 2 {
                            note.get_or_insert("无重叠，请向上回滚");
                            auto = false;
                        }
                    }
                }
                if finishing {
                    return Ok(Some((stitch, false)));
                }
                sent = false;
                if auto && missed == 0 {
                    match wheel(a, target) {
                        Ok(delivered) => sent = delivered,
                        Err(err) => {
                            if bar.is_none() {
                                KillTimer(hwnd, CAPTURE_TIMER);
                                drop(keys);
                                return Err(err.into());
                            }
                            auto = false;
                            note = Some(err);
                        }
                    }
                }
            }
            _ => {
                dispatch(&msg);
                continue;
            }
        }
        let view = View::Capture {
            height: stitch.height(),
            auto,
            note,
        };
        if let Some(bar) = &bar {
            if bar.view.replace(view) != view {
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }
    Ok(None)
}

unsafe fn results(
    selection: Area,
    preferred: Option<(Area, u32, bool)>,
    screen: &Screen,
    stitched: Stitch,
    limited: bool,
) -> Result<()> {
    let height = stitched.height();
    let a = area(0, 0, selection.w, height as i32);
    let image = Surface::new(a.w, a.h)?;
    std::ptr::copy_nonoverlapping(
        stitched.pixels().as_ptr(),
        image.bits,
        stitched.pixels().len(),
    );
    drop(stitched);
    let work = screen.work;
    let (r, dpi) = preferred.filter(|p| !p.2).map_or_else(
        || {
            let dpi = screen
                .dpi
                .min(((work.right - work.left) * 96 / 474).max(1) as u32);
            let w = controls::px(474, dpi);
            let h = controls::px(44, dpi);
            let x = work.left + ((work.right - work.left - w) / 2).max(0);
            let y = (work.bottom - h - controls::px(12, screen.dpi)).max(work.top);
            (area(x, y, w, h), dpi)
        },
        |(r, dpi, _)| (r, dpi),
    );
    let bar = Bar::new(
        r,
        dpi,
        false,
        View::Result {
            height,
            limited,
            copying: false,
        },
    )?;
    let window = make_bar(r, Some(&bar), false)?;
    let hwnd = window.0;
    SetForegroundWindow(hwnd);
    let mut copying: Option<CopyReply> = None;
    let mut msg = zeroed();
    while get_message(&mut msg) {
        if msg.hwnd != hwnd {
            dispatch(&msg);
            continue;
        }
        let result = match (msg.message, msg.wParam) {
            (COMMAND, CANCEL) => break,
            (WM_KEYDOWN, key) if key == VK_ESCAPE as usize => break,
            (WM_TIMER, COPY_TIMER) => {
                let Some(status) = copying.as_ref().and_then(poll_copy) else {
                    continue;
                };
                copying = None;
                KillTimer(hwnd, COPY_TIMER);
                status.map(|_| true)
            }
            (COMMAND, COPY) if copying.is_none() => {
                begin_copy(hwnd, || copy_image(&image, a)).map(|reply| {
                    copying = Some(reply);
                    false
                })
            }
            (COMMAND, SAVE) if copying.is_none() => {
                save_image(hwnd, &image, a, CaptureKind::Scroll)
            }
            (COMMAND, PIN) if copying.is_none() => pin::show_fitted(&image, a, work).map(|_| true),
            (COMMAND, OCR) if copying.is_none() => {
                let mut png = Vec::new();
                write_png(&mut png, &image, a).and_then(|_| {
                    ShowWindow(hwnd, SW_HIDE);
                    let result = ocr::show_long(hwnd, png).map(|_| true);
                    if result.is_err() {
                        ShowWindow(hwnd, SW_SHOW);
                    }
                    result
                })
            }
            _ => {
                dispatch(&msg);
                continue;
            }
        };
        match result {
            Ok(true) => break,
            Ok(false) => {}
            Err(err) => show_error(hwnd, &err),
        }
        bar.view.set(View::Result {
            height,
            limited,
            copying: copying.is_some(),
        });
        InvalidateRect(hwnd, null(), 0);
    }
    Ok(())
}

pub(super) unsafe fn run(selection: Area) -> Result<()> {
    if DwmFlush() < 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    let center = POINT {
        x: selection.x + selection.w / 2,
        y: selection.y + selection.h / 2,
    };
    let (work, _, dpi) = shell::monitor(MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST))?;
    let mut screens = vec![Screen { work, dpi }];
    EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(collect_monitor),
        (&mut screens as *mut Vec<Screen>) as isize,
    );
    let placed = placement(selection, &screens);
    shell::register(BAR_CLASS, Some(bar_proc))?;
    if let Some((stitched, limited)) = capture(selection, placed, center)? {
        results(selection, placed, &screens[0], stitched, limited)?;
    }
    Ok(())
}
