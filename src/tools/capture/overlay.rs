use super::{
    lens::{footprint, LensCache, LensLayout},
    live_text::{
        self, DisplayLayer, LiveTextSession, LiveTextState, TextSelection, TranslationJob,
        TranslationText,
    },
    save_name::{default_filename, CaptureKind},
    shortcuts::{self, Shortcut},
    *,
};
use crate::{
    core::config::Config,
    tools::{
        clipboard::monitor::{self, CopyReply},
        translate,
    },
};
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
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
const NOTICE_TIMER: usize = 102;
const OCR_ANIM_TIMER: usize = 103;
const OCR_DONE: u32 = WM_APP + 101;
const TRANSLATE_DONE: u32 = WM_APP + 102;

enum PendingCopy {
    Image(CopyReply),
    Text(CopyReply, &'static str),
}

impl PendingCopy {
    fn reply(&self) -> &CopyReply {
        match self {
            Self::Image(reply) | Self::Text(reply, _) => reply,
        }
    }
}

struct Cursors {
    cross: HCURSOR,
    hand: HCURSOR,
    ibeam: HCURSOR,
    arrow: HCURSOR,
    size_ns: HCURSOR,
    size_we: HCURSOR,
    size_nwse: HCURSOR,
    size_nesw: HCURSOR,
}

impl Cursors {
    unsafe fn load() -> Self {
        Self {
            cross: LoadCursorW(null_mut(), IDC_CROSS),
            hand: LoadCursorW(null_mut(), IDC_HAND),
            ibeam: LoadCursorW(null_mut(), IDC_IBEAM),
            arrow: LoadCursorW(null_mut(), IDC_ARROW),
            size_ns: LoadCursorW(null_mut(), IDC_SIZENS),
            size_we: LoadCursorW(null_mut(), IDC_SIZEWE),
            size_nwse: LoadCursorW(null_mut(), IDC_SIZENWSE),
            size_nesw: LoadCursorW(null_mut(), IDC_SIZENESW),
        }
    }

    fn for_handle(&self, handle: Handle) -> HCURSOR {
        let id = handle.cursor();
        if id == IDC_SIZENS {
            self.size_ns
        } else if id == IDC_SIZEWE {
            self.size_we
        } else if id == IDC_SIZENWSE {
            self.size_nwse
        } else {
            self.size_nesw
        }
    }
}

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
    pub(super) lens_pens: [HPEN; 2],
    pub(super) toolbar_cache: Option<toolbar::CachedLayout>,
    pub(super) font: HFONT,
    measure_dc: HDC,
    measure_font: HFONT,
    old_measure_font: HGDIOBJ,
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
    pub(super) live_text: LiveTextState,
    ocr_session: u64,
    selection_revision: u64,
    translation_request: u64,
    pending_ocr: Option<(u64, u64, ocr::PendingOcr)>,
    pending_translation: Option<(TranslationJob, translate::PendingTranslation)>,
    pending_translate_after_ocr: bool,
    translation_error: Option<(String, String)>,
    notice: Option<(String, Option<Instant>)>,
    loading_tick: u8,
    cursors: Cursors,
    current_cursor: HCURSOR,
}
impl Drop for Overlay {
    fn drop(&mut self) {
        if let Some((_, pending)) = self.pending_translation.take() {
            pending.cancel.cancel();
        }
        unsafe {
            if !self.measure_dc.is_null() {
                if !self.old_measure_font.is_null() {
                    SelectObject(self.measure_dc, self.old_measure_font);
                }
                DeleteDC(self.measure_dc);
            }
            if !self.measure_font.is_null() {
                DeleteObject(self.measure_font);
            }
            for pen in self.lens_pens {
                DeleteObject(pen);
            }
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

    unsafe fn invalidate_area(&self, hwnd: HWND, a: Area) {
        if a.w <= 0 || a.h <= 0 {
            return;
        }
        let rect = RECT {
            left: a.x,
            top: a.y,
            right: a.x + a.w,
            bottom: a.y + a.h,
        };
        InvalidateRect(hwnd, &rect, 0);
    }

    unsafe fn set_cursor(&mut self, hwnd: HWND, cursor: HCURSOR) {
        if self.current_cursor != cursor {
            self.current_cursor = cursor;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cursor as isize);
            SetCursor(cursor);
        }
    }

    fn cursor_at(&self, p: (i32, i32), button: Option<Button>, handle: Option<Handle>) -> HCURSOR {
        if !self.picking && button.is_some() {
            self.cursors.hand
        } else if let Some(handle) = handle {
            self.cursors.for_handle(handle)
        } else if let Some(session) = self.live_text.session() {
            if session.dragging || session.hit_line(p).is_some() {
                self.cursors.ibeam
            } else {
                self.cursors.arrow
            }
        } else {
            self.cursors.cross
        }
    }

    fn can_translate(&self) -> bool {
        self.selection.is_some()
            && !self.dragging
            && self.start.is_none()
            && self.draft.is_none()
            && self.adjustment.is_none()
            && self.editor.is_none()
            && !self.picking
            && self.pending_translation.is_none()
    }

    unsafe fn cancel_translation(&mut self) {
        self.translation_request = self.translation_request.wrapping_add(1);
        if let Some((_, pending)) = self.pending_translation.take() {
            pending.cancel.cancel();
        }
    }

    unsafe fn start_translation(&mut self, hwnd: HWND) {
        if self.pending_translation.is_some() {
            return;
        }
        let Some((session_id, revision, source_lines)) = self
            .live_text
            .session()
            .map(|s| (s.session_id, s.revision, s.source_lines()))
        else {
            return;
        };
        if source_lines.is_empty() {
            self.translation_error = Some(("未识别到可翻译的文字。".into(), "翻译".into()));
            if let Some(session) = self.live_text.session_mut() {
                session.show_translation = true;
            }
            self.show_notice(hwnd, "未识别到可翻译的文字", Some(2600));
            self.invalidate_all(hwnd);
            return;
        }
        let config = match Config::load() {
            Ok(config) => config.translate,
            Err(err) => {
                self.translation_error = Some((err.clone(), "配置读取失败".into()));
                if let Some(session) = self.live_text.session_mut() {
                    session.show_translation = true;
                }
                self.show_notice(hwnd, err, None);
                self.invalidate_all(hwnd);
                return;
            }
        };
        let engine = translate::engine_label(config.mode, None);
        self.translation_request = self.translation_request.wrapping_add(1);
        let job = TranslationJob {
            session: session_id,
            revision,
            request: self.translation_request,
        };
        let cancel = translate::Cancel::default();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let target_hwnd = hwnd as usize;
        if let Err(err) = std::thread::Builder::new()
            .name("keymint-live-translate".into())
            .spawn(move || {
                let result = translate::lines(&config, &source_lines, &worker_cancel);
                let _ = tx.send(result);
                PostMessageW(target_hwnd as HWND, TRANSLATE_DONE, 0, 0);
            })
        {
            let msg = format!("无法启动翻译线程：{err}");
            self.translation_error = Some((msg.clone(), engine));
            if let Some(session) = self.live_text.session_mut() {
                session.show_translation = true;
            }
            self.show_notice(hwnd, msg, None);
            self.invalidate_all(hwnd);
            return;
        }
        if let Some(session) = self.live_text.session_mut() {
            session.show_translation = true;
        }
        self.translation_error = None;
        self.notice = None;
        KillTimer(hwnd, NOTICE_TIMER);
        self.pending_translation = Some((
            job,
            translate::PendingTranslation { cancel, rx, engine },
        ));
        self.loading_tick = 0;
        SetTimer(hwnd, OCR_ANIM_TIMER, 220, None);
        self.invalidate_all(hwnd);
    }

    unsafe fn handle_translate_done(&mut self, hwnd: HWND) {
        let Some((_, pending)) = &self.pending_translation else {
            return;
        };
        let Ok(result) = pending.rx.try_recv() else {
            return;
        };
        let (job, pending) = self.pending_translation.take().unwrap();
        let active = Some(TranslationJob {
            session: self.ocr_session,
            revision: self.selection_revision,
            request: self.translation_request,
        });
        if !job.matches(active, self.ocr_session, self.selection_revision) {
            return;
        }
        if !self.live_text.is_loading() {
            KillTimer(hwnd, OCR_ANIM_TIMER);
        }
        let monitor = self.monitor;
        let scale = self.scale;
        match result {
            Ok(output) => {
                let engine = output.engine.clone();
                let source = self
                    .live_text
                    .session()
                    .map(LiveTextSession::source_lines)
                    .unwrap_or_default();
                let Some(text) = TranslationText::new(source, output.lines, output.engine) else {
                    let msg = "译文行数与原文不一致，请重试或展开两栏查看。".to_owned();
                    self.translation_error = Some((msg.clone(), engine));
                    self.show_notice(hwnd, msg, None);
                    self.invalidate_all(hwnd);
                    return;
                };
                if let Some(session) = self.live_text.session_mut() {
                    match session.set_translation(text, monitor, scale) {
                        Ok(()) => {
                            self.translation_error = None;
                            self.clear_notice(hwnd);
                        }
                        Err(err) => {
                            self.translation_error = Some((err.clone(), engine));
                            self.show_notice(hwnd, err, None);
                        }
                    }
                }
            }
            Err(err) => {
                self.translation_error = Some((err.clone(), pending.engine));
                self.show_notice(hwnd, format!("翻译失败：{err}"), None);
            }
        }
        let button = self
            .selection
            .filter(|_| !self.dragging)
            .and_then(|a| self.hit(a, self.pointer));
        let handle = self
            .selection
            .filter(|_| !self.dragging && button.is_none() && !self.picking)
            .and_then(|a| Handle::hit(a, self.pointer, self.scale));
        let cursor = self.cursor_at(self.pointer, button, handle);
        self.set_cursor(hwnd, cursor);
        self.invalidate_all(hwnd);
    }

    unsafe fn exit_translation(&mut self, hwnd: HWND) {
        self.cancel_translation();
        self.pending_translate_after_ocr = false;
        self.translation_error = None;
        if !self.live_text.is_loading() {
            KillTimer(hwnd, OCR_ANIM_TIMER);
            self.loading_tick = 0;
        }
        if let Some(session) = self.live_text.session_mut() {
            session.exit_translation();
        }
        if self.notice.as_ref().is_some_and(|(_, deadline)| deadline.is_none()) {
            self.clear_notice(hwnd);
        }
        let button = self
            .selection
            .filter(|_| !self.dragging)
            .and_then(|a| self.hit(a, self.pointer));
        let handle = self
            .selection
            .filter(|_| !self.dragging && button.is_none() && !self.picking)
            .and_then(|a| Handle::hit(a, self.pointer, self.scale));
        let cursor = self.cursor_at(self.pointer, button, handle);
        self.set_cursor(hwnd, cursor);
        self.invalidate_all(hwnd);
    }

    unsafe fn open_translate_window(&mut self, screen_x: i32, screen_y: i32, area: Area) -> Result<bool> {
        let rect = RECT {
            left: screen_x + area.x,
            top: screen_y + area.y,
            right: screen_x + area.x + area.w,
            bottom: screen_y + area.y + area.h,
        };
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
        if let Some(session) = self.live_text.session() {
            let source_lines = session.source_lines();
            let mut pending_engine = None;
            let initial = if let Some(text) = &session.translation {
                translate::InitialState::Ready {
                    translated_lines: text.translated.clone(),
                    engine: text.engine.clone(),
                }
            } else if let Some((_, pending)) = self.pending_translation.take() {
                pending_engine = Some(pending.engine.clone());
                translate::InitialState::Pending(pending)
            } else if let Some((message, engine)) = &self.translation_error {
                translate::InitialState::Error {
                    message: message.clone(),
                    engine: engine.clone(),
                }
            } else {
                translate::InitialState::SourceOnly
            };
            if let Err(err) = translate::open_state(monitor, &session.png, source_lines, initial) {
                if let Some(engine) = pending_engine {
                    self.translation_error = Some((err.clone(), engine));
                }
                return Err(err);
            }
            return Ok(true);
        }
        if self.live_text.is_loading() {
            if let Some((_, _, pending)) = self.pending_ocr.take() {
                self.pending_translate_after_ocr = false;
                self.live_text = LiveTextState::Idle;
                translate::open_pending_ocr(monitor, pending)?;
                return Ok(true);
            }
        }
        let mut png = Vec::new();
        write_png(&mut png, &self.original, area)?;
        translate::open_image(monitor, png)?;
        Ok(true)
    }

    unsafe fn back(&mut self, hwnd: HWND) -> bool {
        if self.live_text.has_text_selection() || self.live_text.session().is_some_and(|s| s.dragging) {
            if let Some(damage) = self.live_text.session_mut().and_then(LiveTextSession::clear_selection) {
                self.invalidate_area(hwnd, damage);
            }
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
        } else if self.pending_translation.is_some()
            || self.live_text.session().is_some_and(|s| s.show_translation)
        {
            self.exit_translation(hwnd);
        } else if !self.live_text.is_idle() {
            self.exit_live_text(hwnd);
        } else {
            return false;
        }
        true
    }

    fn notice_text(&self) -> Option<&str> {
        if self.live_text.is_loading() {
            return Some(if self.pending_translate_after_ocr {
                match self.loading_tick % 4 {
                    0 => "正在识别并准备翻译",
                    1 => "正在识别并准备翻译.",
                    2 => "正在识别并准备翻译..",
                    _ => "正在识别并准备翻译...",
                }
            } else {
                match self.loading_tick % 4 {
                    0 => "正在识别文字",
                    1 => "正在识别文字.",
                    2 => "正在识别文字..",
                    _ => "正在识别文字...",
                }
            });
        }
        if self.pending_translation.is_some() {
            return Some(match self.loading_tick % 4 {
                0 => "正在翻译",
                1 => "正在翻译.",
                2 => "正在翻译..",
                _ => "正在翻译...",
            });
        }
        self.notice.as_ref().map(|(text, _)| text.as_str())
    }

    unsafe fn notice_rect(&self, a: Area, text: &str) -> Area {
        let mut measure: RECT = zeroed();
        let wide_text = wide(text);
        let old = SelectObject(self.frame.dc, self.font);
        DrawTextW(
            self.frame.dc,
            wide_text.as_ptr(),
            (wide_text.len() - 1) as i32,
            &mut measure,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(self.frame.dc, old);
        let m = self.monitor;
        let w = (measure.right + self.u(28)).min(m.w).max(self.u(120));
        let h = self.u(32);
        let x = (a.x + (a.w - w) / 2).clamp(m.x, (m.x + m.w - w).max(m.x));
        let y = if self.live_text.is_loading() || self.pending_translation.is_some() {
            (a.y + (a.h - h) / 2).clamp(m.y, (m.y + m.h - h).max(m.y))
        } else {
            (a.y + self.u(12)).clamp(m.y, (m.y + m.h - h).max(m.y))
        };
        Area { x, y, w, h }
    }

    unsafe fn draw_notice(&self, dc: HDC, a: Area) {
        let Some(text) = self.notice_text() else {
            return;
        };
        let pill = self.notice_rect(a, text);
        self.frame.card(pill, pill.h / 2);
        let wide_text = wide(text);
        let mut rect = RECT {
            left: pill.x + self.u(10),
            top: pill.y,
            right: pill.x + pill.w - self.u(10),
            bottom: pill.y + pill.h,
        };
        SetTextColor(dc, INK);
        DrawTextW(
            dc,
            wide_text.as_ptr(),
            (wide_text.len() - 1) as i32,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    unsafe fn show_notice(&mut self, hwnd: HWND, text: impl Into<String>, duration_ms: Option<u32>) {
        if let Some(a) = self.selection {
            if let Some(old) = self.notice_text() {
                self.invalidate_area(hwnd, live_text::expand_shadow(self.notice_rect(a, old), self.u(10)));
            }
        }
        let deadline = duration_ms.map(|ms| Instant::now() + Duration::from_millis(u64::from(ms)));
        self.notice = Some((text.into(), deadline));
        if let Some(ms) = duration_ms {
            SetTimer(hwnd, NOTICE_TIMER, ms, None);
        } else {
            KillTimer(hwnd, NOTICE_TIMER);
        }
        if let Some(a) = self.selection {
            if let Some(next) = self.notice_text() {
                self.invalidate_area(hwnd, live_text::expand_shadow(self.notice_rect(a, next), self.u(10)));
            }
        }
    }

    unsafe fn clear_notice(&mut self, hwnd: HWND) {
        KillTimer(hwnd, NOTICE_TIMER);
        if let (Some(a), Some(old)) = (self.selection, self.notice_text()) {
            self.invalidate_area(hwnd, live_text::expand_shadow(self.notice_rect(a, old), self.u(10)));
        }
        self.notice = None;
    }

    unsafe fn exit_live_text(&mut self, hwnd: HWND) {
        KillTimer(hwnd, OCR_ANIM_TIMER);
        self.ocr_session = self.ocr_session.wrapping_add(1);
        self.cancel_translation();
        self.pending_ocr = None;
        self.pending_translate_after_ocr = false;
        self.translation_error = None;
        self.live_text = LiveTextState::Idle;
        self.loading_tick = 0;
        if self.notice.as_ref().is_some_and(|(_, deadline)| deadline.is_none()) {
            self.clear_notice(hwnd);
        }
        let button = self
            .selection
            .filter(|_| !self.dragging)
            .and_then(|a| self.hit(a, self.pointer));
        let handle = self
            .selection
            .filter(|_| !self.dragging && button.is_none() && !self.picking)
            .and_then(|a| Handle::hit(a, self.pointer, self.scale));
        let cursor = self.cursor_at(self.pointer, button, handle);
        self.set_cursor(hwnd, cursor);
        self.invalidate_all(hwnd);
    }

    unsafe fn bump_selection_revision(&mut self, hwnd: HWND) {
        self.selection_revision = self.selection_revision.wrapping_add(1);
        if !self.live_text.is_idle() {
            self.exit_live_text(hwnd);
        }
    }

    unsafe fn start_live_ocr(&mut self, hwnd: HWND, a: Area) {
        if self.live_text.is_loading() {
            return;
        }
        let mut png = Vec::new();
        if let Err(err) = write_png(&mut png, &self.original, a) {
            self.show_notice(hwnd, err, Some(2800));
            return;
        }
        let mut engine = match ocr::EngineUse::begin() {
            Ok(engine) => engine,
            Err(err) => {
                self.show_notice(hwnd, err, Some(2600));
                return;
            }
        };
        self.ocr_session = self.ocr_session.wrapping_add(1);
        let session = self.ocr_session;
        let revision = self.selection_revision;
        let (tx, rx) = mpsc::channel();
        let pending = ocr::PendingOcr { png: Arc::new(png), rx };
        let png = Arc::clone(&pending.png);
        let target_hwnd = hwnd as usize;
        if let Err(err) = std::thread::Builder::new()
            .name("keymint-live-ocr".into())
            .spawn(move || {
                let reply = engine.recognize(&png, false);
                drop(png);
                drop(engine);
                let _ = tx.send(reply);
                PostMessageW(target_hwnd as HWND, OCR_DONE, 0, 0);
            })
        {
            self.show_notice(hwnd, format!("无法启动识字线程：{err}"), Some(2800));
            return;
        }
        self.notice = None;
        KillTimer(hwnd, NOTICE_TIMER);
        self.pending_ocr = Some((session, revision, pending));
        self.live_text = LiveTextState::Loading { session, revision };
        self.loading_tick = 0;
        SetTimer(hwnd, OCR_ANIM_TIMER, 220, None);
        self.invalidate_all(hwnd);
    }

    unsafe fn handle_ocr_done(&mut self, hwnd: HWND) {
        let Some((_, _, pending)) = &self.pending_ocr else {
            return;
        };
        let Ok(reply) = pending.rx.try_recv() else {
            return;
        };
        let (session, revision, pending) = self.pending_ocr.take().unwrap();
        let still_valid = session == self.ocr_session
            && revision == self.selection_revision
            && self.live_text.matches_job(session, revision);
        if !still_valid {
            return;
        }
        KillTimer(hwnd, OCR_ANIM_TIMER);
        let auto_translate = self.pending_translate_after_ocr;
        self.pending_translate_after_ocr = false;
        let Some(sel) = self.selection else {
            self.live_text = LiveTextState::Idle;
            return;
        };
        match reply {
            Ok(output) => {
                match LiveTextSession::new(
                    session,
                    revision,
                    sel,
                    output,
                    Arc::unwrap_or_clone(pending.png),
                    &self.original,
                    self.measure_dc,
                ) {
                    Ok(sess) => {
                        let degraded = sess.geometry_degraded;
                        self.live_text = LiveTextState::Ready(Box::new(sess));
                        if auto_translate {
                            self.start_translation(hwnd);
                            return;
                        }
                        if degraded {
                            self.show_notice(
                                hwnd,
                                "未能定位文字位置 · Ctrl+C 复制全文或点「编辑全文」",
                                None,
                            );
                        } else {
                            self.clear_notice(hwnd);
                        }
                    }
                    Err(err) => {
                        self.live_text = LiveTextState::Failed;
                        self.show_notice(hwnd, err, Some(3000));
                    }
                }
            }
            Err(ocr::output::OcrError::NoText) => {
                self.live_text = LiveTextState::Failed;
                self.show_notice(hwnd, "未识别到文字", Some(2200));
            }
            Err(ocr::output::OcrError::Engine(err)) => {
                self.live_text = LiveTextState::Failed;
                self.show_notice(hwnd, err, Some(3500));
            }
        }
        let button = self
            .selection
            .filter(|_| !self.dragging)
            .and_then(|a| self.hit(a, self.pointer));
        let handle = self
            .selection
            .filter(|_| !self.dragging && button.is_none() && !self.picking)
            .and_then(|a| Handle::hit(a, self.pointer, self.scale));
        let cursor = self.cursor_at(self.pointer, button, handle);
        self.set_cursor(hwnd, cursor);
        self.invalidate_all(hwnd);
    }

    unsafe fn update_hover(&mut self, hwnd: HWND, next: Option<Area>) {
        let changed = self.hover != next || self.monitor != self.pointer_monitor;
        self.hover = next;
        self.monitor = self.pointer_monitor;
        let card = self.lens_layout.card(self.pointer, self.pointer_monitor);
        let bounds = footprint(card, self.frame.w, self.frame.h);
        if let Some(regions) = self.lens_cache.damage(bounds, changed) {
            for a in regions {
                self.invalidate_area(hwnd, a);
            }
        } else {
            self.invalidate_all(hwnd);
        }
    }

    unsafe fn paint_background(&mut self) {
        let dc = self.frame.dc;
        BitBlt(dc, 0, 0, self.frame.w, self.frame.h, self.shade.dc, 0, 0, SRCCOPY);
        if let Some(a) = self.selection.or(self.hover) {
            let card_on_top = self
                .live_text
                .session()
                .is_some_and(|session| session.card_area().is_some());
            if card_on_top {
                selection::draw(self, a);
            }
            if let LiveTextState::Ready(session) = &self.live_text {
                session.paint_into(
                    &self.frame,
                    Area {
                        x: 0,
                        y: 0,
                        w: self.frame.w,
                        h: self.frame.h,
                    },
                );
            } else {
                self.compose(a);
            }
            if !card_on_top {
                selection::draw(self, a);
            }
            let m = self.monitor;
            let badge = Area {
                x: a.x.clamp(m.x, (m.x + m.w - self.u(126)).max(m.x)),
                y: (a.y - self.u(34)).clamp(m.y, (m.y + m.h - self.u(27)).max(m.y)),
                w: self.u(126),
                h: self.u(27),
            };
            if !self.live_text.is_ready() {
                self.frame.card(badge, self.u(13));
                label(dc, badge, &format!("{} × {} px", a.w, a.h), INK);
            }
            if !self.dragging && self.selection.is_some() {
                self.draw_toolbar(dc, a);
                self.draw_notice(dc, a);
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

        let r = ps.rcPaint;
        let clip = Area {
            x: r.left,
            y: r.top,
            w: (r.right - r.left).max(0),
            h: (r.bottom - r.top).max(0),
        };
        let fast_live = if let LiveTextState::Ready(session) = &self.live_text {
            let active = session.active_area();
            let inside = clip.w > 0 && clip.h > 0 && clip.intersect(active) == Some(clip);
            if inside {
                session.paint_into(&self.frame, clip);
                // 若局部脏矩形触及选区边缘或手柄，补画边框保证不撕裂。
                if session.card_area().is_none() {
                    let inner = mica::inset(session.selection, self.u(9));
                    if inner.w <= 0 || inner.h <= 0 || clip.intersect(inner) != Some(clip) {
                        selection::draw(self, session.selection);
                    }
                }
                if let Some(text) = self.notice_text() {
                    let pill = live_text::expand_shadow(
                        self.notice_rect(session.selection, text),
                        self.u(10),
                    );
                    if clip.intersect(pill).is_some() {
                        self.draw_notice(dc, session.selection);
                    }
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        if !fast_live {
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
        }
        SelectObject(dc, of);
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
    if msg == WM_SETCURSOR && (l as u32 & 0xFFFF) == HTCLIENT {
        let cursor = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as HCURSOR;
        if !cursor.is_null() {
            SetCursor(cursor);
            return 1;
        }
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
    Close,
    Save,
    Ocr,
    Translate,
    Layer(DisplayLayer),
    ExpandTwoColumn,
    CopyAll,
    EditAll,
    ExitLiveText,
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
    let cursors = Cursors::load();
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
    let measure_dc = CreateCompatibleDC(null_mut());
    let measure_font = live_text::create_measure_font(scale);
    let old_measure_font = if !measure_dc.is_null() && !measure_font.is_null() {
        SelectObject(measure_dc, measure_font)
    } else {
        null_mut()
    };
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
        lens_pens: [
            CreatePen(PS_SOLID, 1, mica::SECONDARY),
            CreatePen(PS_SOLID, (2.0 * scale).round() as i32, TEAL),
        ],
        toolbar_cache: None,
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
        live_text: LiveTextState::Idle,
        ocr_session: 0,
        selection_revision: 0,
        translation_request: 0,
        pending_ocr: None,
        pending_translation: None,
        pending_translate_after_ocr: false,
        translation_error: None,
        notice: None,
        loading_tick: 0,
        current_cursor: null_mut(),
        cursors,
        measure_dc,
        measure_font,
        old_measure_font,
    };
    if ui.lens_pens.iter().any(|pen| pen.is_null()) {
        DestroyWindow(hwnd);
        return Err("无法创建放大镜画笔。".into());
    }
    ime.disable(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    activate(hwnd);
    ui.set_cursor(hwnd, ui.cursors.cross);
    let mut msg: MSG = zeroed();
    let mut copying: Option<PendingCopy> = None;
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
        if msg.hwnd == hwnd && msg.message == OCR_DONE {
            ui.handle_ocr_done(hwnd);
            continue;
        }
        if msg.hwnd == hwnd && msg.message == TRANSLATE_DONE {
            ui.handle_translate_done(hwnd);
            continue;
        }
        if msg.hwnd == hwnd && msg.message == WM_TIMER {
            match msg.wParam {
                COPY_TIMER => {
                    if let Some(result) = copying.as_ref().and_then(|c| monitor::poll_copy(c.reply())) {
                        KillTimer(hwnd, COPY_TIMER);
                        let pending = copying.take().unwrap();
                        match (pending, result) {
                            (PendingCopy::Image(_), Ok(_)) => break,
                            (PendingCopy::Text(_, label), Ok(_)) => {
                                ui.show_notice(hwnd, label, Some(1800));
                            }
                            (_, Err(error)) => show_error(hwnd, &error),
                        }
                    }
                    continue;
                }
                NOTICE_TIMER => {
                    if ui
                        .notice
                        .as_ref()
                        .and_then(|(_, d)| *d)
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        ui.clear_notice(hwnd);
                    }
                    continue;
                }
                OCR_ANIM_TIMER => {
                    if ui.live_text.is_loading() || ui.pending_translation.is_some() {
                        if let Some(a) = ui.selection {
                            if let Some(old) = ui.notice_text() {
                                ui.invalidate_area(
                                    hwnd,
                                    live_text::expand_shadow(ui.notice_rect(a, old), ui.u(10)),
                                );
                            }
                            ui.loading_tick = ui.loading_tick.wrapping_add(1);
                            if let Some(next) = ui.notice_text() {
                                ui.invalidate_area(
                                    hwnd,
                                    live_text::expand_shadow(ui.notice_rect(a, next), ui.u(10)),
                                );
                            }
                        }
                    } else {
                        KillTimer(hwnd, OCR_ANIM_TIMER);
                    }
                    continue;
                }
                _ => {}
            }
        }
        if copying.is_some()
            && msg.hwnd == hwnd
            && matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_KEYDOWN)
        {
            if msg.message == WM_KEYDOWN && shortcuts::shortcut(
                ime.decode(hwnd, &msg), false, GetKeyState(VK_MENU as i32) < 0, ui.editor.is_some(),
            ) == Some(Shortcut::Cancel) && !ui.back(hwnd) {
                break;
            }
            if msg.message == WM_RBUTTONDOWN && ui.back(hwnd) {
                continue;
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
                    Ok(reply) => copying = Some(PendingCopy::Image(reply)),
                    Err(err) => show_error(hwnd, &err),
                }
                continue;
            }
            WM_LBUTTONDOWN => {
                if ui.live_text.is_ready() {
                    if let Some(i) = button {
                        if ui.editor.is_none() && GetFocus() != hwnd {
                            activate(hwnd);
                        }
                        match i {
                            Button::CopyAll => action = Some(CaptureAction::CopyAll),
                            Button::EditAll => action = Some(CaptureAction::EditAll),
                            Button::Translate => action = Some(CaptureAction::Translate),
                            Button::Layer(layer) => action = Some(CaptureAction::Layer(layer)),
                            Button::ExpandTwoColumn => action = Some(CaptureAction::ExpandTwoColumn),
                            Button::ExitLiveText => action = Some(CaptureAction::ExitLiveText),
                            Button::Close => action = Some(CaptureAction::Close),
                            _ => {}
                        }
                    } else if let (Some(a), Some(h)) = (ui.selection, handle) {
                        ui.exit_live_text(hwnd);
                        ui.adjustment = Some((a, p, Some(h)));
                        SetCapture(hwnd);
                    } else if ui.live_text.session().is_some_and(|session| session.active_area().contains(p)) {
                        let damage = if let Some(session) = ui.live_text.session_mut() {
                            if let Some(line_idx) = session.hit_line(p) {
                                let pos = live_text::TextPos {
                                    line: line_idx,
                                    char_idx: session.lines[line_idx].char_index_at_x(p.0),
                                };
                                session.selection_range = Some(TextSelection {
                                    anchor: pos,
                                    focus: pos,
                                });
                                session.dragging = true;
                                SetCapture(hwnd);
                                session.damage_for_current()
                            } else {
                                session.clear_selection()
                            }
                        } else {
                            None
                        };
                        if let Some(damage) = damage {
                            ui.invalidate_area(hwnd, damage);
                        }
                        let cursor = ui.cursor_at(p, None, None);
                        ui.set_cursor(hwnd, cursor);
                        continue;
                    } else {
                        continue;
                    }
                } else if ui.picking {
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
                        Button::Close => action = Some(CaptureAction::Close),
                        Button::Copy => action = Some(CaptureAction::Copy),
                        Button::Pin => action = Some(CaptureAction::Pin),
                        Button::Scroll => action = Some(CaptureAction::Scroll),
                        Button::Record => action = Some(CaptureAction::Record),
                        Button::Ocr => action = Some(CaptureAction::Ocr),
                        Button::Translate => action = Some(CaptureAction::Translate),
                        Button::Layer(layer) => action = Some(CaptureAction::Layer(layer)),
                        Button::ExpandTwoColumn => action = Some(CaptureAction::ExpandTwoColumn),
                        Button::CopyAll => action = Some(CaptureAction::CopyAll),
                        Button::EditAll => action = Some(CaptureAction::EditAll),
                        Button::ExitLiveText => action = Some(CaptureAction::ExitLiveText),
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
                    ui.bump_selection_revision(hwnd);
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
                if let Some(session) = ui.live_text.session_mut().filter(|s| s.dragging) {
                    let damage = session.extend_selection(p);
                    let finished = msg.message == WM_LBUTTONUP;
                    if finished {
                        session.dragging = false;
                        ReleaseCapture();
                    }
                    if let Some(damage) = damage {
                        ui.invalidate_area(hwnd, damage);
                    }
                    let cursor = ui.cursor_at(p, button, handle);
                    ui.set_cursor(hwnd, cursor);
                    continue;
                }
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
                    if ui.selection != Some(next) {
                        ui.bump_selection_revision(hwnd);
                        ui.selection = Some(next);
                    }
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
                    let cursor = ui.cursor_at(p, button, handle);
                    ui.set_cursor(hwnd, cursor);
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
            WM_MOUSEWHEEL => {
                if let Some(session) = ui.live_text.session_mut() {
                    let delta = (msg.wParam >> 16) as i16 as i32;
                    if delta != 0 {
                        let steps = -(delta / 120 * 3);
                        let steps = if steps == 0 { -delta.signum() } else { steps };
                        if let Ok(true) = session.scroll_view(steps) {
                            let area = session.active_area();
                            ui.invalidate_area(hwnd, live_text::expand_shadow(area, ui.u(10)));
                        }
                    }
                }
                continue;
            }
            WM_RBUTTONDOWN => {
                if ui.back(hwnd) {
                    continue;
                }
                break;
            }
            WM_KEYDOWN => {
                let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                let alt = GetKeyState(VK_MENU as i32) < 0;
                let key = ime.decode(hwnd, &msg);
                let repeat = shortcuts::is_repeat(msg.lParam);
                match shortcuts::shortcut(key, ctrl, alt, ui.editor.is_some()) {
                    Some(Shortcut::Cancel) if repeat => continue,
                    Some(Shortcut::Cancel) if ui.picking && mode != Mode::Color => {
                        ui.picking = false
                    }
                    Some(Shortcut::Cancel) if ui.back(hwnd) => continue,
                    Some(Shortcut::Cancel) => break,
                    Some(Shortcut::Copy | Shortcut::Enter) if ui.live_text.is_ready() => {
                        if let Some((notice, text)) =
                            ui.live_text.session().map(|s| s.copy_payload())
                        {
                            let payload = wide(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
                            match begin_copy(hwnd, || copy_text(&payload)) {
                                Ok(reply) => copying = Some(PendingCopy::Text(reply, notice)),
                                Err(error) => show_error(hwnd, &error),
                            }
                        }
                        continue;
                    }
                    Some(Shortcut::Copy | Shortcut::Enter) if ui.live_text.is_loading() => continue,
                    Some(Shortcut::Translate) if !repeat && ui.can_translate() => {
                        action = Some(CaptureAction::Translate);
                    }
                    Some(Shortcut::Color) if ui.lens_visible() => {
                        match begin_copy(hwnd, || picker::copy_hex(ui.sample(p))) {
                            Ok(reply) => copying = Some(PendingCopy::Image(reply)),
                            Err(error) => show_error(hwnd, &error),
                        }
                    }
                    Some(Shortcut::Undo) if ui.draft.is_none() && ui.live_text.is_idle() => {
                        ui.strokes.pop();
                    }
                    Some(Shortcut::Text) if !ui.picking && ui.live_text.is_idle() => {
                        ui.tool = Tool::Text
                    }
                    Some(Shortcut::Pin) if !ui.picking && ui.live_text.is_idle() => {
                        action = Some(CaptureAction::Pin)
                    }
                    Some(Shortcut::Ocr)
                        if !repeat
                            && !ui.picking
                            && !ui.live_text.is_loading()
                            && !ui.live_text.is_ready() =>
                    {
                        action = Some(CaptureAction::Ocr)
                    }
                    Some(Shortcut::Scroll) if !ui.picking && ui.live_text.is_idle() => {
                        action = Some(CaptureAction::Scroll)
                    }
                    Some(Shortcut::Enter)
                        if mode == Mode::Ocr
                            && !ui.live_text.is_loading()
                            && !ui.live_text.is_ready() =>
                    {
                        action = Some(CaptureAction::Ocr)
                    }
                    Some(Shortcut::Enter | Shortcut::Copy) if ui.live_text.is_idle() => {
                        action = Some(CaptureAction::Copy)
                    }
                    Some(Shortcut::Save) if ui.live_text.is_idle() => {
                        action = Some(CaptureAction::Save)
                    }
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
                    ui.pending_translate_after_ocr = false;
                    ui.start_live_ocr(hwnd, a);
                    Ok(false)
                }
                CaptureAction::Translate => {
                    if let Some(session) = ui.live_text.session() {
                        if session.has_translation() {
                            if session.display_layer != DisplayLayer::Translation {
                                let monitor = ui.monitor;
                                let scale = ui.scale;
                                let session = ui.live_text.session_mut().unwrap();
                                session.set_layer(DisplayLayer::Translation, monitor, scale)?;
                                let button = ui
                                    .selection
                                    .filter(|_| !ui.dragging)
                                    .and_then(|sel| ui.hit(sel, ui.pointer));
                                let handle = ui
                                    .selection
                                    .filter(|_| !ui.dragging && button.is_none() && !ui.picking)
                                    .and_then(|sel| Handle::hit(sel, ui.pointer, ui.scale));
                                let cursor = ui.cursor_at(ui.pointer, button, handle);
                                ui.set_cursor(hwnd, cursor);
                                ui.invalidate_all(hwnd);
                            }
                        } else if ui.pending_translation.is_none() {
                            ui.start_translation(hwnd);
                        }
                    } else if ui.live_text.is_loading() {
                        ui.pending_translate_after_ocr = true;
                        ui.invalidate_all(hwnd);
                    } else {
                        ui.pending_translate_after_ocr = true;
                        ui.start_live_ocr(hwnd, a);
                    }
                    Ok(false)
                }
                CaptureAction::Layer(layer) => {
                    let monitor = ui.monitor;
                    let scale = ui.scale;
                    if let Some(session) = ui.live_text.session_mut() {
                        if session.has_translation() && session.display_layer != layer {
                            session.set_layer(layer, monitor, scale)?;
                            let button = ui
                                .selection
                                .filter(|_| !ui.dragging)
                                .and_then(|sel| ui.hit(sel, ui.pointer));
                            let handle = ui
                                .selection
                                .filter(|_| !ui.dragging && button.is_none() && !ui.picking)
                                .and_then(|sel| Handle::hit(sel, ui.pointer, ui.scale));
                            let cursor = ui.cursor_at(ui.pointer, button, handle);
                            ui.set_cursor(hwnd, cursor);
                            ui.invalidate_all(hwnd);
                        }
                    }
                    Ok(false)
                }
                CaptureAction::ExpandTwoColumn => ui.open_translate_window(x, y, a),
                CaptureAction::CopyAll => {
                    if let Some(text) = ui.live_text.session().map(LiveTextSession::layer_text) {
                        let payload = wide(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
                        begin_copy(hwnd, || copy_text(&payload)).map(|reply| {
                            copying = Some(PendingCopy::Text(reply, "已复制全文"));
                            false
                        })
                    } else {
                        Ok(false)
                    }
                }
                CaptureAction::EditAll => {
                    if let Some(session) = ui.live_text.session() {
                        let rect = RECT {
                            left: x + a.x,
                            top: y + a.y,
                            right: x + a.x + a.w,
                            bottom: y + a.y + a.h,
                        };
                        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
                        ocr::show_text(hwnd, monitor, &session.png, session.full_text.clone()).map(|()| true)
                    } else {
                        Ok(false)
                    }
                }
                CaptureAction::Close => {
                    KillTimer(hwnd, COPY_TIMER);
                    ui.exit_live_text(hwnd);
                    Ok(true)
                }
                CaptureAction::ExitLiveText => {
                    if ui.pending_translation.is_some()
                        || ui.live_text.session().is_some_and(|s| s.show_translation)
                    {
                        ui.exit_translation(hwnd);
                    } else {
                        ui.exit_live_text(hwnd);
                    }
                    Ok(false)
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
                                copying = Some(PendingCopy::Image(reply));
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
                Ok(false) => {
                    if matches!(
                        action,
                        CaptureAction::Ocr
                            | CaptureAction::Translate
                            | CaptureAction::Layer(_)
                            | CaptureAction::CopyAll
                            | CaptureAction::ExitLiveText
                    ) {
                        continue;
                    }
                }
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
