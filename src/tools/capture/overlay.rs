use super::{
    lens::{footprint, LensCache, LensLayout},
    save_name::{default_filename, CaptureKind},
    shortcuts::{self, Shortcut},
    *,
};
use crate::tools::clipboard::monitor::{self, CopyReply};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::Input::Ime::HIMC;

type AssociateContext = unsafe extern "system" fn(HWND, HIMC) -> HIMC;
type ImeVirtualKey = unsafe extern "system" fn(HWND) -> u32;

struct OverlayIme {
    module: HMODULE,
    associate: AssociateContext,
    virtual_key: ImeVirtualKey,
    saved: Option<(HWND, HIMC)>,
}

impl OverlayIme {
    unsafe fn load() -> Result<Self> {
        let module = LoadLibraryExW(wide("imm32.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return Err("无法加载截图输入法接口。".into());
        }
        let (Some(associate), Some(virtual_key)) = (
            GetProcAddress(module, c"ImmAssociateContext".as_ptr().cast()),
            GetProcAddress(module, c"ImmGetVirtualKey".as_ptr().cast()),
        ) else {
            FreeLibrary(module);
            return Err("找不到截图输入法接口。".into());
        };
        Ok(Self {
            module,
            associate: std::mem::transmute::<_, AssociateContext>(associate),
            virtual_key: std::mem::transmute::<_, ImeVirtualKey>(virtual_key),
            saved: None,
        })
    }

    unsafe fn disable(&mut self, hwnd: HWND) {
        // Child EDITs keep their own context for normal Chinese text entry.
        self.saved = Some((hwnd, (self.associate)(hwnd, null_mut())));
    }

    unsafe fn decode(&self, hwnd: HWND, msg: &MSG) -> u16 {
        shortcuts::decode(
            msg.wParam as u16,
            msg.lParam,
            || (self.virtual_key)(hwnd) as u16,
            |scan| MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK_EX, GetKeyboardLayout(0)) as u16,
        )
    }
}

impl Drop for OverlayIme {
    fn drop(&mut self) {
        unsafe {
            if let Some((hwnd, context)) = self.saved {
                (self.associate)(hwnd, context);
            }
            FreeLibrary(self.module);
        }
    }
}

unsafe fn activate(hwnd: HWND) -> bool {
    SetForegroundWindow(hwnd);
    if GetForegroundWindow() != hwnd {
        return false;
    }
    SetActiveWindow(hwnd);
    SetFocus(hwnd);
    GetFocus() == hwnd
}

pub(super) const COPY_TIMER: usize = 101;

pub(super) unsafe fn copy_image(image: &Surface, a: Area) -> Result<CopyReply> {
    let head = header(a.w, a.h);
    let stride = a.w as usize * 4;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size_of::<BITMAPINFOHEADER>() + stride * a.h as usize)
        .map_err(|_| "剪贴板内存不足。")?;
    bytes.extend_from_slice(slice::from_raw_parts(
        (&head as *const BITMAPINFOHEADER).cast(),
        size_of::<BITMAPINFOHEADER>(),
    ));
    for y in (0..a.h).rev() {
        bytes.extend_from_slice(image.row(a, y));
    }
    monitor::write_dib(bytes)
}
pub(super) unsafe fn begin_copy(
    hwnd: HWND,
    job: impl FnOnce() -> Result<CopyReply>,
) -> Result<CopyReply> {
    if SetTimer(hwnd, COPY_TIMER, 30, None) == 0 {
        return Err("无法启动剪贴板复制计时器。".into());
    }
    job().inspect_err(|_| {
        KillTimer(hwnd, COPY_TIMER);
    })
}

pub(super) unsafe fn save_image(
    hwnd: HWND,
    image: &Surface,
    a: Area,
    kind: CaptureKind,
) -> Result<bool> {
    let mut time = zeroed();
    GetLocalTime(&mut time);
    let initial = wide(&default_filename(
        kind,
        [
            time.wYear,
            time.wMonth,
            time.wDay,
            time.wHour,
            time.wMinute,
            time.wSecond,
        ],
    ));
    let mut name = vec![0u16; 32768];
    name[..initial.len()].copy_from_slice(&initial);
    let filter = wide("PNG 图像 (*.png)\0*.png\0");
    let ext = wide("png");
    let mut dlg: OPENFILENAMEW = zeroed();
    dlg.lStructSize = size_of::<OPENFILENAMEW>() as _;
    dlg.hwndOwner = hwnd;
    dlg.lpstrFile = name.as_mut_ptr();
    dlg.nMaxFile = name.len() as _;
    dlg.lpstrFilter = filter.as_ptr();
    dlg.lpstrDefExt = ext.as_ptr();
    dlg.nFilterIndex = 1;
    dlg.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER;
    if GetSaveFileNameW(&mut dlg) == 0 {
        let err = CommDlgExtendedError();
        return if err == 0 {
            Ok(false)
        } else {
            Err(format!("无法打开保存窗口（{err}）。"))
        };
    }
    let path = PathBuf::from(OsString::from_wide(
        &name[..name.iter().position(|&v| v == 0).unwrap_or(name.len())],
    ));
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().ok_or("保存路径无效。")?)
        .map_err(|e| e.to_string())?;
    write_png(tmp.as_file_mut(), image, a)?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    Ok(true)
}

pub(super) unsafe fn write_png(
    output: impl std::io::Write,
    image: &Surface,
    a: Area,
) -> Result<()> {
    let mut enc = png::Encoder::new(output, a.w as u32, a.h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let mut stream = writer.stream_writer().map_err(|e| e.to_string())?;
    let mut rgb = Vec::with_capacity(a.w as usize * 3);
    for y in 0..a.h {
        rgb.clear();
        for px in image.row(a, y).chunks_exact(4) {
            rgb.extend_from_slice(&[px[2], px[1], px[0]])
        }
        std::io::Write::write_all(&mut stream, &rgb).map_err(|e| e.to_string())?;
    }
    stream.finish().map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) unsafe fn label(dc: HDC, r: Area, s: &str, color: u32) {
    let t = wide(s);
    let mut rect = RECT {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    };
    SetTextColor(dc, color);
    DrawTextW(
        dc,
        t.as_ptr(),
        (t.len() - 1) as i32,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
}
pub(super) struct Overlay {
    pub(super) mode: Mode,
    pub(super) original: Surface,
    pub(super) editor: Option<text::Editor>,
    pub(super) adjustment: Option<(Area, (i32, i32), Option<Handle>)>,
    pub(super) shade: Surface,
    pub(super) frame: Surface,
    pub(super) lens_layout: LensLayout,
    lens_backing: Surface,
    lens_cache: LensCache,
    pub(super) font: HFONT,
    pub(super) monitor: Area,
    pub(super) scale: f64,
    pub(super) start: Option<(i32, i32)>,
    pub(super) selection: Option<Area>,
    pub(super) hover: Option<Area>,
    pub(super) dragging: bool,
    pub(super) tool: Tool,
    pub(super) color: u32,
    pub(super) size: usize,
    pub(super) mosaic_brush: bool,
    pub(super) custom: [u32; 16],
    pub(super) picking: bool,
    pub(super) pointer: (i32, i32),
    pub(super) pointer_monitor: Area,
    pub(super) strokes: Vec<Stroke>,
    pub(super) draft: Option<Stroke>,
}
impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font);
        }
    }
}
impl Overlay {
    pub(super) fn u(&self, n: i32) -> i32 {
        (f64::from(n) * self.scale).round() as i32
    }
    pub(super) unsafe fn compose(&self, a: Area) {
        let dc = self.frame.dc;
        BitBlt(dc, a.x, a.y, a.w, a.h, self.original.dc, a.x, a.y, SRCCOPY);
        let saved = SaveDC(dc);
        IntersectClipRect(dc, a.x, a.y, a.x + a.w, a.y + a.h);
        for stroke in self.strokes.iter().chain(self.draft.iter()) {
            stroke.draw(&self.frame, a);
        }
        RestoreDC(dc, saved);
    }
    unsafe fn invalidate_all(&mut self, hwnd: HWND) {
        self.lens_cache.painted = None;
        InvalidateRect(hwnd, null(), 0);
    }

    unsafe fn update_hover(&mut self, hwnd: HWND, next: Option<Area>) {
        let changed = self.hover != next || self.monitor != self.pointer_monitor;
        self.hover = next;
        self.monitor = self.pointer_monitor;
        let card = self.lens_layout.card(self.pointer, self.pointer_monitor);
        let bounds = footprint(card, self.frame.w, self.frame.h);
        if let Some(regions) = self.lens_cache.damage(bounds, changed) {
            for a in regions {
                let rect = RECT { left: a.x, top: a.y, right: a.x + a.w, bottom: a.y + a.h };
                InvalidateRect(hwnd, &rect, 0);
            }
        } else {
            self.invalidate_all(hwnd);
        }
    }

    unsafe fn paint_background(&self) {
        let dc = self.frame.dc;
        BitBlt(dc, 0, 0, self.frame.w, self.frame.h, self.shade.dc, 0, 0, SRCCOPY);
        if let Some(a) = self.selection.or(self.hover) {
            self.compose(a);
            selection::draw(self, a);
            let m = self.monitor;
            let badge = Area {
                x: a.x.clamp(m.x, (m.x + m.w - self.u(126)).max(m.x)),
                y: (a.y - self.u(34)).clamp(m.y, (m.y + m.h - self.u(27)).max(m.y)),
                w: self.u(126),
                h: self.u(27),
            };
            self.frame.card(badge, self.u(13));
            label(dc, badge, &format!("{} × {} px", a.w, a.h), INK);
            if !self.dragging && self.selection.is_some() {
                self.draw_toolbar(dc, a);
            }
        }
        if self.selection.is_none() && self.start.is_none() {
            let m = self.monitor;
            let bar = Area {
                x: m.x + (m.w - self.u(320)) / 2,
                y: m.y + self.u(30),
                w: self.u(320),
                h: self.u(42),
            };
            self.frame.card(bar, self.u(21));
            label(dc, bar, "单击选中窗口   ·   拖动框选   ·   Esc 取消", INK);
        }
    }

    unsafe fn paint(&mut self, hwnd: HWND) {
        let mut ps: PAINTSTRUCT = zeroed();
        let target = BeginPaint(hwnd, &mut ps);
        let dc = self.frame.dc;
        let of = SelectObject(dc, self.font);
        SetBkMode(dc, TRANSPARENT as _);

        // 仅在未框选的静态悬停阶段复用底图。先还原旧位置再保存新位置，
        // 即便两个放大镜区域重叠，也不会把旧阴影带进下一帧。
        let restored = self.lens_cache.painted.take().is_some_and(|a| {
            BitBlt(dc, a.x, a.y, a.w, a.h, self.lens_backing.dc, 0, 0, SRCCOPY) != 0
        });
        if !restored {
            self.paint_background();
        }
        if self.lens_visible() {
            let card = self.lens_layout.card(self.pointer, self.pointer_monitor);
            if self.selection.is_none() && self.start.is_none() {
                let a = footprint(card, self.frame.w, self.frame.h);
                if BitBlt(self.lens_backing.dc, 0, 0, a.w, a.h, dc, a.x, a.y, SRCCOPY) != 0 {
                    self.lens_cache.painted = Some(a);
                }
            }
            self.lens(dc, card);
        }
        if let Some(editor) = &self.editor {
            editor.draw_guide(dc);
        }
        SelectObject(dc, of);
        let r = ps.rcPaint;
        BitBlt(
            target,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            dc,
            r.left,
            r.top,
            SRCCOPY,
        );
        EndPaint(hwnd, &ps);
    }
}
unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_COMMAND && (w >> 16) as u16 == EN_CHANGE as u16 {
        PostMessageW(hwnd, FIT_EDITOR, 0, 0);
        return 0;
    }
    if msg == WM_CTLCOLOREDIT {
        let edit = l as HWND;
        let color = GetWindowLongPtrW(edit, GWLP_USERDATA) as u32;
        SetTextColor(w as HDC, color);
        SetBkColor(w as HDC, WHITE);
        return GetStockObject(WHITE_BRUSH) as isize;
    }
    if msg == WM_CLOSE {
        PostMessageW(hwnd, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
}
pub(crate) unsafe fn monitor_at(p: POINT, x: i32, y: i32, w: i32, h: i32) -> Area {
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as _;
    if GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut info) == 0 {
        return Area { x: 0, y: 0, w, h };
    }
    let r = info.rcMonitor;
    Area {
        x: r.left - x,
        y: r.top - y,
        w: r.right - r.left,
        h: r.bottom - r.top,
    }
}
pub(super) enum CaptureAction {
    Copy,
    Save,
    Ocr,
    Pin,
    Scroll,
    Record,
}

pub(crate) enum CaptureOutcome {
    Done,
    SwitchToRecord(Area),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Capture,
    Ocr,
    Color,
}

pub(crate) unsafe fn run_with(mode: Mode, initial: Option<Area>) -> Result<CaptureOutcome> {
    let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    if w < 1 || h < 1 {
        return Err("未找到可截图的显示器。".into());
    }
    let original = Surface::new(w, h)?;
    let shade = Surface::new(w, h)?;
    let frame = Surface::new(w, h)?;
    let windows = targets::snapshot(x, y, w, h);
    let window_at = |p| windows.iter().copied().find(|r| r.contains(p));
    let screen = GetDC(null_mut());
    let ok = BitBlt(original.dc, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT);
    ReleaseDC(null_mut(), screen);
    if ok == 0 {
        return Err("读取桌面失败，请重试。".into());
    }
    GdiFlush();
    for (out, &v) in slice::from_raw_parts_mut(shade.bits, original.pixels().len())
        .iter_mut()
        .zip(original.pixels())
    {
        *out = (v as u16 * 54 / 100) as u8;
    }
    let instance = GetModuleHandleW(null());
    let class = wide("LumaSnap.Overlay");
    let cross = LoadCursorW(null_mut(), IDC_CROSS);
    let hand = LoadCursorW(null_mut(), IDC_HAND);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(procedure),
        hInstance: instance,
        hIcon: LoadIconW(instance, 1 as _),
        lpszClassName: class.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err("无法注册截图窗口。".into());
    }
    let mut ime = OverlayIme::load()?;
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class.as_ptr(),
        wide(TITLE).as_ptr(),
        WS_POPUP | WS_CLIPCHILDREN,
        x,
        y,
        w,
        h,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        return Err("无法显示截图窗口。".into());
    }
    let scale = GetDpiForWindow(hwnd).max(96) as f64 / 96.0;
    let lens_layout = LensLayout::new(scale);
    let (lw, lh) = lens_layout.buffer_size();
    let lens_backing = match Surface::new(lw, lh) {
        Ok(surface) => surface,
        Err(error) => {
            DestroyWindow(hwnd);
            return Err(error);
        }
    };
    let font = CreateFontW(
        -(15.0 * scale).round() as i32,
        0,
        0,
        0,
        500,
        0,
        0,
        0,
        DEFAULT_CHARSET as _,
        0,
        0,
        CLEARTYPE_QUALITY as _,
        0,
        wide("Microsoft YaHei UI").as_ptr(),
    );
    if font.is_null() {
        DestroyWindow(hwnd);
        return Err("无法创建截图字体。".into());
    }
    let mut cursor = zeroed();
    GetCursorPos(&mut cursor);
    let initial_sel = initial.and_then(|s| {
        let lx = (s.x - x).clamp(0, w - 1);
        let ly = (s.y - y).clamp(0, h - 1);
        let rx = (s.x + s.w - x).clamp(0, w);
        let by = (s.y + s.h - y).clamp(0, h);
        (rx > lx && by > ly).then_some(Area {
            x: lx,
            y: ly,
            w: rx - lx,
            h: by - ly,
        })
    });
    let mut ui = Overlay {
        mode,
        original,
        editor: None,
        adjustment: None,
        shade,
        frame,
        lens_layout,
        lens_backing,
        lens_cache: LensCache::default(),
        font,
        monitor: monitor_at(cursor, x, y, w, h),
        scale,
        start: None,
        selection: initial_sel,
        hover: if initial_sel.is_some() {
            None
        } else {
            window_at((cursor.x - x, cursor.y - y))
        },
        dragging: false,
        tool: Tool::Select,
        color: rgb(239, 68, 68),
        size: 1,
        mosaic_brush: false,
        custom: [WHITE; 16],
        picking: mode == Mode::Color,
        pointer: (
            (cursor.x - x).clamp(0, w - 1),
            (cursor.y - y).clamp(0, h - 1),
        ),
        pointer_monitor: monitor_at(cursor, x, y, w, h),
        strokes: Vec::new(),
        draft: None,
    };
    ime.disable(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    activate(hwnd);
    SetCursor(cross);
    let mut msg: MSG = zeroed();
    let mut copying: Option<CopyReply> = None;
    let mut outcome = CaptureOutcome::Done;
    let mut scrolling = None;
    loop {
        let rc = GetMessageW(&mut msg, null_mut(), 0, 0);
        if rc <= 0 {
            if rc == 0 {
                PostQuitMessage(msg.wParam as i32);
            }
            break;
        }
        if msg.hwnd == hwnd && msg.message == WM_TIMER && msg.wParam == COPY_TIMER {
            if let Some(result) = copying.as_ref().and_then(monitor::poll_copy) {
                KillTimer(hwnd, COPY_TIMER);
                copying = None;
                match result {
                    Ok(_) => break,
                    Err(error) => show_error(hwnd, &error),
                }
            }
            continue;
        }
        if copying.is_some()
            && msg.hwnd == hwnd
            && matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_KEYDOWN)
        {
            if msg.message == WM_KEYDOWN && shortcuts::shortcut(
                ime.decode(hwnd, &msg), false, GetKeyState(VK_MENU as i32) < 0, ui.editor.is_some(),
            ) == Some(Shortcut::Cancel) {
                break;
            }
            continue;
        }
        let mut committed_click = false;
        if let Some(editor) = &ui.editor {
            let key = msg.wParam as u16;
            let editing = msg.hwnd == editor.hwnd;
            let cancel =
                msg.message == WM_KEYDOWN && key == VK_ESCAPE && (editing || msg.hwnd == hwnd);
            let submit = editing
                && msg.message == WM_KEYDOWN
                && key == VK_RETURN
                && GetKeyState(VK_CONTROL as i32) < 0;
            let outside =
                msg.hwnd == hwnd && matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN);
            if cancel || submit || outside {
                let editor = ui.editor.take().unwrap();
                if !cancel {
                    ui.strokes.extend(editor.stroke());
                }
                drop(editor);
                SetFocus(hwnd);
                ui.invalidate_all(hwnd);
                committed_click = outside;
                if cancel || submit || msg.message == WM_RBUTTONDOWN {
                    continue;
                }
            }
        }
        if msg.hwnd != hwnd {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            continue;
        }
        let mut action = None;
        let previous_pointer = ui.pointer;
        // MSG.pt stays in physical screen coordinates, including monitors left of the primary.
        let p = (
            (msg.pt.x - x).clamp(0, w - 1),
            (msg.pt.y - y).clamp(0, h - 1),
        );
        if matches!(
            msg.message,
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN
        ) {
            ui.pointer = p;
            ui.pointer_monitor = monitor_at(msg.pt, x, y, w, h);
        }
        let button = ui
            .selection
            .filter(|_| !ui.dragging)
            .and_then(|a| ui.hit(a, p));
        let handle = ui
            .selection
            .filter(|_| !ui.dragging && button.is_none() && !ui.picking)
            .and_then(|a| Handle::hit(a, p, ui.scale));
        match msg.message {
            FIT_EDITOR => {
                if let Some(editor) = &ui.editor {
                    editor.fit();
                }
                continue;
            }
            WM_PAINT => {
                ui.paint(hwnd);
                continue;
            }
            WM_LBUTTONDOWN if mode == Mode::Color => {
                match begin_copy(hwnd, || picker::copy_hex(ui.sample(p))) {
                    Ok(reply) => copying = Some(reply),
                    Err(err) => show_error(hwnd, &err),
                }
                continue;
            }
            WM_LBUTTONDOWN => {
                if ui.picking {
                    ui.color = ui.sample(p);
                    ui.picking = false;
                    if ui.tool == Tool::Select {
                        ui.tool = Tool::Pen;
                    }
                } else if let Some(i) = button {
                    if !matches!(i, Button::Tool(Tool::Text)) && ui.editor.is_none() && GetFocus() != hwnd {
                        activate(hwnd);
                    }
                    match i {
                        Button::Tool(t) => ui.tool = t,
                        Button::Size(i) => ui.size = i,
                        Button::MosaicMode(brush) => ui.mosaic_brush = brush,
                        Button::Color(c) => ui.color = c,
                        Button::Pick => ui.picking = true,
                        Button::Choose => ui.choose_color(hwnd),
                        Button::Undo => {
                            ui.strokes.pop();
                        }
                        Button::Save => action = Some(CaptureAction::Save),
                        Button::Copy => action = Some(CaptureAction::Copy),
                        Button::Pin => action = Some(CaptureAction::Pin),
                        Button::Scroll => action = Some(CaptureAction::Scroll),
                        Button::Record => action = Some(CaptureAction::Record),
                        Button::Ocr => action = Some(CaptureAction::Ocr),
                        Button::Panel => {}
                    }
                } else if let Some(a) = ui
                    .selection
                    .filter(|a| handle.is_some() || ui.tool == Tool::Select && a.contains(p))
                {
                    ui.adjustment = Some((a, p, handle));
                    SetCapture(hwnd);
                } else if ui.tool != Tool::Select && ui.selection.is_some() {
                    if let Some(a) = ui.selection.filter(|a| a.contains(p)) {
                        if ui.tool == Tool::Text {
                            if committed_click {
                                continue;
                            }
                            match text::Editor::new(
                                hwnd,
                                a,
                                p,
                                ui.u([16, 24, 36][ui.size]),
                                ui.color,
                            ) {
                                Ok(edit) => ui.editor = Some(edit),
                                Err(e) => {
                                    MessageBoxW(
                                        hwnd,
                                        wide(&e).as_ptr(),
                                        wide(TITLE).as_ptr(),
                                        MB_ICONERROR,
                                    );
                                }
                            }
                            continue;
                        }
                        ui.draft = Some(Stroke::new(
                            if ui.tool == Tool::Mosaic && ui.mosaic_brush {
                                Tool::MosaicBrush
                            } else {
                                ui.tool
                            },
                            ui.color,
                            ui.u(if ui.tool == Tool::Mosaic {
                                [8, 16, 32]
                            } else {
                                [2, 4, 7]
                            }[ui.size]),
                            p,
                        ));
                        SetCapture(hwnd);
                    }
                } else {
                    ui.strokes.clear();
                    ui.start = Some(p);
                    ui.selection = None;
                    ui.dragging = false;
                    ui.hover = window_at(p);
                    SetCapture(hwnd);
                    ui.monitor = ui.pointer_monitor;
                }
            }
            WM_MOUSEMOVE | WM_LBUTTONUP => {
                if msg.message == WM_LBUTTONUP
                    && (ui.start.is_some() || ui.adjustment.is_some())
                    && ui.editor.is_none() && GetFocus() != hwnd
                {
                    activate(hwnd);
                }
                if let Some((a, anchor, handle)) = ui.adjustment {
                    let delta = (msg.pt.x - x - anchor.0, msg.pt.y - y - anchor.1);
                    let next = if let Some(handle) = handle {
                        handle.resize(a, delta, (w, h))
                    } else {
                        Area {
                            x: (a.x + delta.0).clamp(0, w - a.w),
                            y: (a.y + delta.1).clamp(0, h - a.h),
                            ..a
                        }
                    };
                    ui.selection = Some(next);
                    ui.monitor = ui.pointer_monitor;
                    ui.dragging = msg.message != WM_LBUTTONUP;
                    if !ui.dragging {
                        ui.adjustment = None;
                        ReleaseCapture();
                    }
                } else if let (Some(mark), Some(a)) = (&mut ui.draft, ui.selection) {
                    mark.update((p.0.clamp(a.x, a.x + a.w - 1), p.1.clamp(a.y, a.y + a.h - 1)));
                    if msg.message == WM_LBUTTONUP {
                        ui.strokes.push(ui.draft.take().unwrap());
                        ReleaseCapture();
                    }
                } else if let Some(anchor) = ui.start {
                    let mut a = Area::between(anchor, p);
                    if a.x + a.w == w - 1 {
                        a.w += 1
                    }
                    if a.y + a.h == h - 1 {
                        a.h += 1
                    }
                    ui.dragging |= a.w >= GetSystemMetrics(SM_CXDRAG).max(2)
                        || a.h >= GetSystemMetrics(SM_CYDRAG).max(2);
                    if ui.dragging {
                        ui.hover = None;
                        ui.selection = Some(a).filter(|r| r.w > 0 && r.h > 0);
                    } else if msg.message == WM_LBUTTONUP {
                        ui.selection = window_at(anchor);
                        ui.hover = None;
                    }
                    ui.monitor = ui.pointer_monitor;
                    if msg.message == WM_LBUTTONUP {
                        ui.dragging = false;
                        ui.start = None;
                        ReleaseCapture();
                    }
                } else {
                    SetCursor(if !ui.picking && button.is_some() {
                        hand
                    } else if let Some(handle) = handle {
                        LoadCursorW(null_mut(), handle.cursor())
                    } else {
                        cross
                    });
                    if ui.selection.is_none() {
                        ui.update_hover(hwnd, window_at(p));
                    } else if ui.lens_visible()
                        || ui.selection.is_some_and(|a| ui.hit(a, previous_pointer) != button)
                    {
                        ui.invalidate_all(hwnd);
                    }
                    continue;
                }
            }
            WM_RBUTTONDOWN => break,
            WM_KEYDOWN => {
                let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                let alt = GetKeyState(VK_MENU as i32) < 0;
                match shortcuts::shortcut(ime.decode(hwnd, &msg), ctrl, alt, ui.editor.is_some()) {
                    Some(Shortcut::Cancel) if ui.picking && mode != Mode::Color => ui.picking = false,
                    Some(Shortcut::Cancel) => break,
                    Some(Shortcut::Color) if ui.lens_visible() => {
                        match begin_copy(hwnd, || picker::copy_hex(ui.sample(p))) {
                            Ok(reply) => copying = Some(reply),
                            Err(error) => show_error(hwnd, &error),
                        }
                    }
                    Some(Shortcut::Undo) if ui.draft.is_none() => { ui.strokes.pop(); }
                    Some(Shortcut::Text) if !ui.picking => ui.tool = Tool::Text,
                    Some(Shortcut::Pin) if !ui.picking => action = Some(CaptureAction::Pin),
                    Some(Shortcut::Ocr) if !ui.picking => action = Some(CaptureAction::Ocr),
                    Some(Shortcut::Scroll) if !ui.picking => action = Some(CaptureAction::Scroll),
                    Some(Shortcut::Enter) if mode == Mode::Ocr => action = Some(CaptureAction::Ocr),
                    Some(Shortcut::Enter | Shortcut::Copy) => action = Some(CaptureAction::Copy),
                    Some(Shortcut::Save) => action = Some(CaptureAction::Save),
                    _ => continue,
                }
            }
            _ => {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
                continue;
            }
        }
        if let (Some(action), Some(a)) = (
            action,
            ui.selection
                .filter(|_| ui.start.is_none() && ui.draft.is_none() && ui.adjustment.is_none()),
        ) {
            let result = match action {
                CaptureAction::Scroll => {
                    scrolling = Some(Area { x: x + a.x, y: y + a.y, ..a });
                    ShowWindow(hwnd, SW_HIDE);
                    break;
                }
                CaptureAction::Ocr => {
                    let mut png = Vec::new();
                    write_png(&mut png, &ui.original, a).and_then(|_| {
                        // The overlay spans the virtual desktop, so use the selected region.
                        let rect = RECT {
                            left: x + a.x,
                            top: y + a.y,
                            right: x + a.x + a.w,
                            bottom: y + a.y + a.h,
                        };
                        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
                        ShowWindow(hwnd, SW_HIDE);
                        let result = ocr::show(hwnd, monitor, png).map(|_| true);
                        if result.is_err() {
                            ShowWindow(hwnd, SW_SHOW);
                        }
                        result
                    })
                }
                CaptureAction::Record => {
                    outcome = CaptureOutcome::SwitchToRecord(Area {
                        x: a.x + x,
                        y: a.y + y,
                        w: a.w,
                        h: a.h,
                    });
                    Ok(true)
                }
                CaptureAction::Copy | CaptureAction::Save | CaptureAction::Pin => {
                    ui.compose(a);
                    GdiFlush();
                    match action {
                        CaptureAction::Copy => {
                            begin_copy(hwnd, || copy_image(&ui.frame, a)).map(|reply| {
                                copying = Some(reply);
                                false
                            })
                        }
                        CaptureAction::Pin => pin::show(&ui.frame, a, x, y).map(|_| true),
                        _ => save_image(hwnd, &ui.frame, a, CaptureKind::Region),
                    }
                }
            };
            match result {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => {
                    MessageBoxW(hwnd, wide(&e).as_ptr(), wide(TITLE).as_ptr(), MB_ICONERROR);
                }
            }
        }
        ui.invalidate_all(hwnd);
    }
    drop(ui.editor.take());
    drop(ime);
    if IsWindow(hwnd) != 0 {
        DestroyWindow(hwnd);
    }
    drop(ui);
    if let Some(area) = scrolling {
        return scroll::run(area).map(|()| CaptureOutcome::Done);
    }
    Ok(outcome)
}
