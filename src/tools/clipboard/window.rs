use super::{
    codec::{pixels, Entry, Kind},
    cone::Hover,
    history_actions::{
        action_buttons, default_filename, edit_action, late_focus, search_enter_allowed,
        should_post_focus, status_color, Activation, CharPairs, EditAction, EditControl,
        FocusPlace, FocusRequests, Hit, LateFocus, Modifiers, PasteRequest, PasteRequests,
    },
    service::{self, EntryKey, Library, Preview, StoreData, StoreReply},
    store::{self, Row},
};
use crate::{
    core::{
        gfx::{Area, Surface},
        win::*,
    },
    stroke::Stroke::Line,
    ui::{
        controls::*,
        form::{self, Form},
        icons, shell,
    },
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io::Write,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    System::SystemInformation::GetLocalTime,
    UI::{
        Controls::{EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETSEL, WM_MOUSELEAVE},
        Input::Ime::{ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_COMPSTR},
    },
};

const W: i32 = 760;
const H: i32 = 520;
const SEARCH: i32 = 1;
const DETAIL: i32 = 2;
const CLOCK: usize = 1;
const HOVER_TIMER: usize = 2;
const EDIT_KEY: u32 = WM_APP + 1;
const FOCUS_FALLBACK: u32 = WM_APP + 2;
const SAVE_KEY: usize = b'S' as usize;
const CHROME: u32 = 0xFFEEF4F2;
const PAGE: u32 = 0xFFF5F8F7;
const EDGE: u32 = 0xFFD9E4E1;
const DIVIDER: u32 = 0xFFE4ECEA;
const NEUTRAL: u32 = 0xFFEDF3F1;
const PICKED: u32 = 0xFFE3F4F0;
const GOLD: u32 = 0xFFD9911A;
const RED: u32 = 0xFFB4453A;
const RED_BG: u32 = 0xFFF0D8D4;

type Reply<T> = mpsc::Receiver<Result<T>>;
type Paste = Rc<dyn Fn(u32, &mut Form) -> Result<()>>;

#[derive(Clone, Copy)]
struct PickUi {
    focus_parent: bool,
    hide_detail: bool,
    show_detail: bool,
}

impl PickUi {
    const fn new() -> Self {
        Self {
            focus_parent: false,
            hide_detail: false,
            show_detail: false,
        }
    }
}

thread_local! {
    static PICK_UI: std::cell::Cell<PickUi> = const { std::cell::Cell::new(PickUi::new()) };
    static PICK_UI_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn update_pick_ui(update: impl FnOnce(&mut PickUi)) {
    PICK_UI.with(|slot| {
        let mut ui = slot.get();
        update(&mut ui);
        slot.set(ui);
    });
}

enum ActivateUi {
    None,
    Minimize,
}

enum PendingSave {
    Reading(StoreReply<Entry>),
    Dialog,
}

enum CopyStage {
    Reading(StoreReply<Entry>),
    Writing(Reply<u32>),
}

struct PendingCopy {
    paste: Option<PasteRequest<Paste>>,
    stage: CopyStage,
}

const FILTERS: [(Option<Kind>, &str); 6] = [
    (None, "全部"),
    (Some(Kind::Text), "文本"),
    (Some(Kind::Image), "图片"),
    (Some(Kind::Link), "链接"),
    (Some(Kind::Color), "颜色"),
    (Some(Kind::Files), "文件"),
];

struct Painting {
    background: Surface,
    frame: Surface,
}

impl Painting {
    unsafe fn new(d: u32) -> Result<Self> {
        let a = |x, y, w, h| area(x, y, w, h, d);
        let background = Surface::new(px(W, d), px(H, d))?;
        let frame = Surface::new(background.w, background.h)?;
        let s = &background;
        let box_at = |r: Area, rad, fill, border| shape(s, r, px(rad, d), fill, border, d);
        let text_at = |r: Area, text_value: &str, ink, size, bold, center| {
            text(s, r, text_value, ink, size, bold, center, d)
        };
        form::fill(
            s.dc,
            &RECT {
                left: 0,
                top: 0,
                right: s.w,
                bottom: s.h,
            },
            PAGE,
        );
        box_at(a(0, 0, W, 32), 0, CHROME, 0);
        box_at(a(0, 31, W, 1), 0, EDGE, 0);
        box_at(a(0, 476, W, 44), 0, CHROME, 0);
        box_at(a(0, 476, W, 1), 0, DIVIDER, 0);
        text_at(a(16, 0, 250, 32), "剪贴板历史", INK, 13, true, false);
        box_at(a(16, 40, 200, 28), 6, WHITE, EDGE);
        icon(s, a(20, 43, 22, 21), d, icons::SEARCH, HINT);
        box_at(a(319, 76, 1, 400), 0, DIVIDER, 0);
        shadow(
            s,
            a(320, 76, 424, 400),
            px(12, d),
            d,
            &[(1, 2, 0, 0x0F14201E), (8, 24, 0, 0x1914201E)],
        );
        box_at(a(320, 76, 424, 400), 12, WHITE, EDGE);
        box_at(a(336, 92, 392, 264), 12, NEUTRAL, 0);
        Ok(Self { background, frame })
    }
}

struct View {
    form: Form,
    painting: Painting,
    library: Library,
    settings: Box<dyn Fn()>,
    paste: Paste,
    brushes: [HBRUSH; 2],
    search: String,
    filter: usize,
    starred: bool,
    hover: Option<Hit>,
    list_focus: bool,
    preview_hover: Hover,
    offset: usize,
    wheel: i32,
    store_id: u64,
    selected: Option<EntryKey>,
    rows: Vec<Row>,
    version: u64,
    request: u64,
    published_request: u64,
    query_at: Option<Instant>,
    query: Option<(u64, StoreReply<Vec<Row>>)>,
    detail: Option<(EntryKey, StoreReply<Preview>)>,
    preview: Option<(EntryKey, pixels::Image)>,
    thumbnails: VecDeque<(EntryKey, Option<pixels::Image>)>,
    thumb_jobs: Vec<(EntryKey, StoreReply<Option<pixels::Image>>)>,
    paste_requests: PasteRequests,
    copy: Option<PendingCopy>,
    save: Option<PendingSave>,
    status: String,
}

impl Drop for View {
    fn drop(&mut self) {
        for b in self.brushes {
            unsafe {
                DeleteObject(b);
            }
        }
    }
}

pub fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::Text => "文本",
        Kind::Image => "图片",
        Kind::Link => "链接",
        Kind::Color => "颜色",
        Kind::Files => "文件",
    }
}

fn relative(when: u64) -> String {
    let sec = store::now_ms().saturating_sub(when) / 1000;
    match sec {
        0..=59 => "刚刚".into(),
        60..=3599 => format!("{} 分钟前", sec / 60),
        3600..=86399 => format!("{} 小时前", sec / 3600),
        _ => format!("{} 天前", sec / 86400),
    }
}

pub fn area(x: i32, y: i32, w: i32, h: i32, dpi: u32) -> Area {
    Area {
        x: px(x, dpi),
        y: px(y, dpi),
        w: px(w, dpi),
        h: px(h, dpi),
    }
}

pub unsafe fn image(s: &Surface, r: Area, im: &pixels::Image) {
    let scale = (r.w as f64 / im.width as f64).min(r.h as f64 / im.height as f64);
    let w = (im.width as f64 * scale).round().max(1.) as i32;
    let h = (im.height as f64 * scale).round().max(1.) as i32;
    GdiFlush();
    let dest = slice::from_raw_parts_mut(s.bits, (s.w * s.h * 4) as usize);
    let ox = r.x + (r.w - w) / 2;
    let oy = r.y + (r.h - h) / 2;
    for y in 0..h {
        for x in 0..w {
            if ox + x < 0 || oy + y < 0 || ox + x >= s.w || oy + y >= s.h {
                continue;
            }
            let index = (((y as u64 * im.height as u64 / h as u64) * im.width as u64
                + x as u64 * im.width as u64 / w as u64)
                * 4) as usize;
            let i = (((oy + y) * s.w + ox + x) * 4) as usize;
            let a = im.rgba[index + 3] as u32;
            for c in 0..3 {
                dest[i + c] = ((im.rgba[index + 2 - c] as u32 * a + dest[i + c] as u32 * (255 - a))
                    / 255) as u8;
            }
            dest[i + 3] = 255;
        }
    }
}

fn rgb(color: [u8; 3]) -> u32 {
    u32::from_be_bytes([255, color[0], color[1], color[2]])
}

pub unsafe fn star(dc: HDC, r: Area, dpi: u32, filled: bool) {
    let mut points = [POINT { x: 0, y: 0 }; 10];
    for (i, p) in points.iter_mut().enumerate() {
        let angle = (i as f32 * 36. - 90.).to_radians();
        let radius = px(if i % 2 == 0 { 7 } else { 3 }, dpi) as f32;
        *p = POINT {
            x: r.x + r.w / 2 + (radius * angle.cos()).round() as i32,
            y: r.y + r.h / 2 + (radius * angle.sin()).round() as i32,
        };
    }
    let pen = CreatePen(
        PS_SOLID,
        px(1, dpi),
        colorref(if filled { GOLD } else { HINT }),
    );
    let brush = if filled {
        CreateSolidBrush(colorref(GOLD))
    } else {
        GetStockObject(NULL_BRUSH)
    };
    let old_pen = SelectObject(dc, pen);
    let old_brush = SelectObject(dc, brush);
    Polygon(dc, points.as_ptr(), points.len() as i32);
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    DeleteObject(pen);
    if filled {
        DeleteObject(brush);
    }
}

pub unsafe fn mini(s: &Surface, r: Area, dpi: u32, row: &Row, thumbnail: Option<&pixels::Image>) {
    if let Some(im) = thumbnail {
        image(s, r, im);
    } else if let Some(color) = row.color {
        shape(s, r, px(4, dpi), rgb(color), DIVIDER, dpi);
    } else {
        let glyph = match row.kind {
            Kind::Image => icons::CAPTURE,
            Kind::Files => icons::GRID,
            Kind::Link => &[
                Line((-7., 2.), (-3., -2.)),
                Line((-3., -2.), (1., -2.)),
                Line((-1., 2.), (3., 2.)),
                Line((3., 2.), (7., -2.)),
                Line((-2., 1.), (2., -1.)),
            ][..],
            _ => icons::CLIP,
        };
        icon(s, r, dpi, glyph, SECONDARY);
    }
}

pub unsafe fn progress(s: &Surface, r: Area, dpi: u32, used: u64, limit: u64) {
    shape(s, r, r.h / 2, EDGE, 0, dpi);
    let ratio = (used as f64 / limit.max(1) as f64).min(1.);
    let w = (r.w as f64 * ratio).round() as i32;
    if w > 0 {
        shape(
            s,
            Area { w, ..r },
            (r.h / 2).min(w / 2),
            if ratio >= 0.85 { GOLD } else { TEAL },
            0,
            dpi,
        );
    }
}

fn receive<T>(receiver: &Reply<T>) -> Option<Result<T>> {
    match receiver.try_recv() {
        Ok(value) => Some(value),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err("剪贴板后台任务已停止。".into())),
    }
}

unsafe fn save_image(hwnd: HWND, library: &Library, entry: StoreData<Entry>) -> Result<bool> {
    if entry.value.kind != Kind::Image {
        return Err("选中的记录已不是图片。".into());
    }
    let mut time = zeroed();
    GetLocalTime(&mut time);
    let initial = wide(&default_filename([
        time.wYear,
        time.wMonth,
        time.wDay,
        time.wHour,
        time.wMinute,
        time.wSecond,
    ]));
    let mut name = vec![0u16; 32768];
    name[..initial.len()].copy_from_slice(&initial);
    let filter = wide("PNG 图片 (*.png)\0*.png\0所有文件 (*.*)\0*.*\0");
    let ext = wide("png");
    let mut dlg: OPENFILENAMEW = zeroed();
    dlg.lStructSize = size_of::<OPENFILENAMEW>() as _;
    dlg.hwndOwner = hwnd;
    dlg.lpstrFile = name.as_mut_ptr();
    dlg.nMaxFile = name.len() as _;
    dlg.lpstrFilter = filter.as_ptr();
    dlg.lpstrDefExt = ext.as_ptr();
    dlg.nFilterIndex = 1;
    dlg.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if GetSaveFileNameW(&mut dlg) == 0 {
        let error = CommDlgExtendedError();
        return if error == 0 {
            Ok(false)
        } else {
            Err(format!("无法打开保存窗口（{error}）。"))
        };
    }
    let entry = entry.into_current(library.snapshot().store_id)?;
    let end = name.iter().position(|&v| v == 0).unwrap_or(name.len());
    let path = PathBuf::from(OsString::from_wide(&name[..end]));
    let dir = path.parent().ok_or("保存路径无效。")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| format!("保存失败：{e}"))?;
    tmp.write_all(&entry.main)
        .map_err(|e| format!("保存失败：{e}"))?;
    tmp.persist(path)
        .map_err(|e| format!("保存失败：{}", e.error))?;
    Ok(true)
}

impl View {
    unsafe fn controls(&self) -> Result<()> {
        let f = &self.form;
        let search = f.control(
            SEARCH,
            "EDIT",
            &self.search,
            ES_AUTOHSCROLL as u32 | WS_TABSTOP,
            (44, 42, 169, 24),
        );
        let detail = f.control(
            DETAIL,
            "EDIT",
            "",
            ES_MULTILINE as u32
                | ES_READONLY as u32
                | ES_AUTOVSCROLL as u32
                | WS_VSCROLL
                | WS_TABSTOP,
            (348, 103, 368, 240),
        );
        if search.is_null() || detail.is_null() {
            return Err("无法创建剪贴板编辑控件。".into());
        }
        SendMessageW(
            search,
            EM_SETCUEBANNER,
            1,
            wide("搜索剪贴板").as_ptr() as isize,
        );
        SendMessageW(detail, EM_SETLIMITTEXT, 0x7fff_fffe, 0);
        for child in [search, detail] {
            let prev = SetWindowLongPtrW(child, GWLP_WNDPROC, edit_proc as *const () as isize);
            if prev == 0 {
                return Err("无法注册剪贴板编辑控件的键盘事件。".into());
            }
            SetWindowLongPtrW(child, GWLP_USERDATA, prev);
        }
        Ok(())
    }

    fn cancel_hover(&mut self) {
        self.preview_hover.reset_rows();
        unsafe { KillTimer(self.form.hwnd, HOVER_TIMER); }
    }

    unsafe fn keyboard_pick(&mut self, index: usize) -> Result<()> {
        let mut cursor: POINT = zeroed();
        self.cancel_hover();
        if GetCursorPos(&mut cursor) != 0 && ScreenToClient(self.form.hwnd, &mut cursor) != 0 {
            self.preview_hover.keyboard((cursor.x, cursor.y));
        }
        self.pick(index, false)
    }

    unsafe fn move_pick(&mut self, down: bool) -> Result<()> {
        let index = self.selected_index().unwrap_or(0);
        let next = if down {
            (index + 1).min(self.rows.len().saturating_sub(1))
        } else {
            index.saturating_sub(1)
        };
        self.keyboard_pick(next)
    }

    unsafe fn hover_row(&mut self, x: i32, y: i32, hit: Option<Hit>) -> Result<()> {
        let row = match hit {
            Some(Hit::Row(index) | Hit::Star(index)) => Some(index),
            _ => None,
        };
        let current = self.selected_index();
        let d = self.form.dpi;
        let edge = [(px(336, d), px(80, d)), (px(336, d), px(456, d))];
        let deadline = self.preview_hover.deadline();
        let now = Instant::now();
        let choice = self.preview_hover.update((x, y), row, current, edge, now);
        if deadline != self.preview_hover.deadline() {
            KillTimer(self.form.hwnd, HOVER_TIMER);
            if let Some(deadline) = self.preview_hover.deadline() {
                let delay = deadline.duration_since(now).as_millis() as u32;
                if SetTimer(self.form.hwnd, HOVER_TIMER, delay, None) == 0 {
                    self.cancel_hover();
                    return Err("无法启动剪贴板预览计时器。".into());
                }
            }
        }
        if let Some(index) = choice {
            self.pick(index, false)?;
            InvalidateRect(self.form.hwnd, null(), 0);
        }
        Ok(())
    }

    fn queue_query(&mut self, delay: u64) {
        self.request = self.request.wrapping_add(1);
        self.query = None;
        self.query_at = Some(Instant::now() + Duration::from_millis(delay));
    }

    unsafe fn pick(&mut self, index: usize, force: bool) -> Result<()> {
        let id = self.rows.get(index).map(|r| (self.store_id, r.id));
        if self.selected == id && !force {
            return Ok(());
        }
        self.selected = id;
        self.preview = None;
        let edit = GetDlgItem(self.form.hwnd, DETAIL);
        let focus_parent = GetFocus() == edit;
        update_pick_ui(|ui| {
            ui.focus_parent |= focus_parent;
            ui.hide_detail = true;
        });
        self.detail = id
            .map(|id| self.library.preview(id).map(|r| (id, r)))
            .transpose()?;
        self.offset = self.offset.min(index).max(index.saturating_sub(6));
        Ok(())
    }

    fn selected_row(&self) -> Option<&Row> {
        self.selected_index().map(|index| &self.rows[index])
    }

    fn selected_index(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| self.selected == Some((self.store_id, row.id)))
    }

    unsafe fn show_detail(&mut self, key: EntryKey, preview: Preview) {
        match preview {
            Preview::Image(image) => self.preview = Some((key, image)),
            Preview::Text(text) => {
                self.form.set(DETAIL, &text);
                update_pick_ui(|ui| ui.show_detail = true);
            }
            Preview::Color => {}
        }
    }

    fn start_copy(&mut self, paste: bool) -> Result<()> {
        if self.copy.is_some() || self.save.is_some() {
            return Ok(());
        }
        if let Some(id) = self.selected {
            let stage = CopyStage::Reading(self.library.detail(id)?);
            let paste = paste.then(|| self.paste_requests.capture(self.paste.clone()));
            self.copy = Some(PendingCopy { paste, stage });
        }
        Ok(())
    }

    fn start_save(&mut self) -> Result<()> {
        if self.copy.is_some() || self.save.is_some() {
            return Ok(());
        }
        if let Some(row) = self.selected_row().filter(|row| row.kind == Kind::Image) {
            self.save = Some(PendingSave::Reading(
                self.library
                    .detail((self.store_id, row.id))
                    .map_err(|e| format!("无法读取历史图片：{e}"))?,
            ));
        }
        Ok(())
    }

    unsafe fn tick(&mut self) -> Result<bool> {
        let current = self.library.snapshot();
        let mut paint = false;
        if self.store_id != current.store_id {
            self.store_id = current.store_id;
            self.rows.clear();
            self.cancel_hover();
            self.hover = None;
            self.thumbnails.clear();
            self.thumb_jobs.clear();
            self.paste_requests.cancel();
            self.copy = None;
            if matches!(self.save, Some(PendingSave::Reading(_))) {
                self.save = None;
            }
            self.pick(0, true)?;
            self.form.set(DETAIL, "");
        }
        if self.version != current.generation {
            self.version = current.generation;
            self.status = current.note.clone();
            self.queue_query(20);
            paint = true;
        }
        if self.query_at.is_some_and(|time| time <= Instant::now()) {
            self.query_at = None;
            self.query = Some((
                self.request,
                self.library
                    .query(FILTERS[self.filter].0, self.starred, self.search.clone())?,
            ));
        }
        if let Some((request, result)) = self
            .query
            .as_ref()
            .and_then(|(g, r)| receive(r).map(|v| (*g, v)))
        {
            self.query = None;
            if request == self.request {
                self.cancel_hover();
                self.rows = result?.into_current(self.store_id)?;
                self.offset = self.offset.min(self.rows.len().saturating_sub(7));
                let index = self.selected_index().unwrap_or(0);
                self.pick(index, false)?;
                self.published_request = request;
                paint = true;
            }
        }
        if let Some((id, result)) = self
            .detail
            .as_ref()
            .and_then(|(id, r)| receive(r).map(|v| (*id, v)))
        {
            self.detail = None;
            if Some(id) == self.selected {
                self.show_detail(id, result?.into_current(self.store_id)?);
                paint = true;
            }
        }
        for i in (0..self.thumb_jobs.len()).rev() {
            let (id, receiver) = &self.thumb_jobs[i];
            if let Some(result) = receive(receiver) {
                let id = *id;
                self.thumb_jobs.swap_remove(i);
                self.thumbnails
                    .push_front((id, result?.into_current(self.store_id)?));
                self.thumbnails.truncate(32);
                paint = true;
            }
        }
        for row in self
            .rows
            .iter()
            .skip(self.offset)
            .take(7)
            .filter(|r| r.kind == Kind::Image)
        {
            if self.thumb_jobs.len() >= 7 {
                break;
            }
            let key = (self.store_id, row.id);
            if !self.thumbnails.iter().any(|(id, _)| *id == key)
                && !self.thumb_jobs.iter().any(|(id, _)| *id == key)
            {
                self.thumb_jobs.push((key, self.library.thumbnail(key)?));
            }
        }
        if let Some(mut copy) = self.copy.take() {
            match &copy.stage {
                CopyStage::Reading(reply) => {
                    if let Some(result) = receive(reply) {
                        copy.stage = CopyStage::Writing(self.library.replay(result?)?);
                    }
                    self.copy = Some(copy);
                }
                CopyStage::Writing(reply) => {
                    if let Some(result) = receive(reply) {
                        let seq = result.map_err(|e| format!("复制失败：{e}"))?;
                        self.status = "已复制".into();
                        if let Some(paste) = copy.paste.and_then(|p| self.paste_requests.resolve(p))
                        {
                            paste(seq, &mut self.form)?;
                        }
                        paint = true;
                    } else {
                        self.copy = Some(copy);
                    }
                }
            }
        }
        Ok(paint)
    }

    fn hits(&self) -> Vec<(Hit, Area)> {
        let d = self.form.dpi;
        let mut hits = vec![
            (Hit::Min, area(696, 0, 32, 32, d)),
            (Hit::Close, area(728, 0, 32, 32, d)),
            (Hit::Stars, area(644, 42, 84, 24, d)),
            (Hit::Clear, area(556, 484, 96, 28, d)),
            (Hit::Settings, area(656, 484, 88, 28, d)),
        ];
        for i in 0..6 {
            hits.push((Hit::Filter(i), area(228 + i as i32 * 54, 42, 48, 24, d)));
        }
        for i in 0..self.rows.len().saturating_sub(self.offset).min(7) {
            let y = 80 + i as i32 * 56;
            hits.push((Hit::Star(self.offset + i), area(284, y + 16, 24, 24, d)));
            hits.push((Hit::Row(self.offset + i), area(16, y, 303, 56, d)));
        }
        if let Some(row) = self.selected_row() {
            for &(action, x, w) in action_buttons(row.kind) {
                let bounds = if row.kind == Kind::Image {
                    rect(d, x, 408, w, 36)
                } else {
                    area(x, 408, w, 36, d)
                };
                hits.push((action, bounds));
            }
        }
        hits
    }

    fn at(&self, x: i32, y: i32) -> Option<Hit> {
        self.hits()
            .into_iter()
            .find(|(_, r)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
            .map(|(hit, _)| hit)
    }

    unsafe fn activate(&mut self, hit: Hit) -> Result<ActivateUi> {
        let hwnd = self.form.hwnd;
        focus_cancel();
        match hit {
            Hit::Min => {
                self.paste_requests.cancel();
                return Ok(ActivateUi::Minimize);
            }
            Hit::Close => {
                self.paste_requests.cancel();
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            Hit::Filter(i) => {
                self.paste_requests.cancel();
                self.filter = i;
                self.offset = 0;
                self.queue_query(0);
            }
            Hit::Stars => {
                self.paste_requests.cancel();
                self.starred = !self.starred;
                self.offset = 0;
                self.queue_query(0);
            }
            Hit::Row(i) => {
                self.list_focus = true;
                update_pick_ui(|ui| ui.focus_parent = true);
                self.cancel_hover();
                self.pick(i, false)?;
                self.start_copy(true)?;
            }
            Hit::Star(i) => self.library.star((self.store_id, self.rows[i].id))?,
            Hit::Paste => self.start_copy(true)?,
            Hit::Copy => self.start_copy(false)?,
            Hit::SaveAs => self.start_save()?,
            Hit::Favorite => {
                if let Some(id) = self.selected {
                    self.library.star(id)?;
                }
            }
            Hit::Delete => {
                if let Some(id) = self.selected {
                    self.library.delete(id)?;
                }
            }
            Hit::Clear => self.library.clear(self.store_id)?,
            Hit::Settings => {
                self.paste_requests.cancel();
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
                (self.settings)();
            }
        }
        Ok(ActivateUi::None)
    }

    unsafe fn draw(&self, dc: HDC) -> Result<()> {
        let d = self.form.dpi;
        let a = |x, y, w, h| area(x, y, w, h, d);
        let s = &self.painting.frame;
        if BitBlt(
            s.dc,
            0,
            0,
            s.w,
            s.h,
            self.painting.background.dc,
            0,
            0,
            SRCCOPY,
        ) == 0
        {
            return Err("无法绘制剪贴板历史背景。".into());
        }
        let box_at = |r: Area, rad, fill, border| shape(s, r, px(rad, d), fill, border, d);
        let text_at = |r: Area, text_value: &str, ink, size, bold, center| {
            text(s, r, text_value, ink, size, bold, center, d)
        };
        if let Some((_, im)) = self
            .preview
            .as_ref()
            .filter(|(key, _)| Some(*key) == self.selected)
        {
            image(s, a(348, 104, 368, 240), im);
        }
        let selected_row = self.selected_row();
        if let Some(row) = selected_row {
            if let Some(color) = row.color {
                box_at(a(348, 104, 368, 209), 8, rgb(color), EDGE);
                text_at(
                    a(348, 313, 368, 36),
                    &format!("#{:02X}{:02X}{:02X}", color[0], color[1], color[2]),
                    INK,
                    13,
                    false,
                    true,
                );
            }
            let source = if row.source_app.is_empty() {
                "未知来源"
            } else {
                &row.source_app
            };
            let size = service::space(row.bytes, 0);
            for (i, value) in [
                source,
                label(row.kind),
                size.split(" / ").next().unwrap_or(""),
                &relative(row.last_copied_ms),
            ]
            .into_iter()
            .enumerate()
            {
                text_at(
                    a(338 + i as i32 * 98, 368, 94, 20),
                    value,
                    SECONDARY,
                    12,
                    false,
                    true,
                );
                if i != 3 {
                    box_at(a(434 + i as i32 * 98, 372, 1, 12), 0, DIVIDER, 0);
                }
            }
        } else {
            text_at(
                a(336, 92, 392, 264),
                "暂无剪贴板记录",
                HINT,
                13,
                false,
                true,
            );
        }
        for (i, row) in self.rows.iter().enumerate().skip(self.offset).take(7) {
            let y = 80 + (i - self.offset) as i32 * 56;
            let key = (self.store_id, row.id);
            let selected = self.selected == Some(key);
            if selected || matches!(self.hover, Some(Hit::Row(n) | Hit::Star(n)) if n == i) {
                box_at(
                    a(16, y, 303, 56),
                    0,
                    if selected { PICKED } else { NEUTRAL },
                    0,
                );
            }
            if selected {
                box_at(a(16, y, 3, 56), 0, TEAL, 0);
            }
            if i < 9 {
                box_at(a(28, y + 19, 18, 18), 9, NEUTRAL, 0);
                text_at(
                    a(28, y + 19, 18, 18),
                    &(i + 1).to_string(),
                    SECONDARY,
                    11,
                    false,
                    true,
                );
            }
            let thumb = a(54, y + 10, 36, 36);
            box_at(thumb, 6, WHITE, DIVIDER);
            if row.kind == Kind::Text || row.kind == Kind::Link {
                let first: String = row.summary.chars().take(2).collect();
                let second: String = row.summary.chars().skip(2).take(2).collect();
                text_at(a(55, y + 11, 34, 17), &first, SECONDARY, 11, false, true);
                text_at(a(55, y + 27, 34, 17), &second, SECONDARY, 11, false, true);
            } else {
                mini(
                    s,
                    a(56, y + 12, 32, 32),
                    d,
                    row,
                    self.thumbnails
                        .iter()
                        .find(|(id, _)| *id == key)
                        .and_then(|(_, im)| im.as_ref()),
                );
            }
            text_at(a(102, y + 6, 178, 23), &row.summary, INK, 14, false, false);
            let source = if row.source_app.is_empty() {
                "未知来源"
            } else {
                &row.source_app
            };
            text_at(
                a(102, y + 30, 178, 20),
                &format!("{source} · {}", relative(row.last_copied_ms)),
                HINT,
                12,
                false,
                false,
            );
            star(s.dc, a(284, y + 16, 24, 24), d, row.starred);
        }
        let snapshot = self.library.snapshot();
        progress(
            s,
            a(16, 495, 160, 6),
            d,
            snapshot.used_bytes,
            snapshot.limit_bytes,
        );
        let capacity = service::space(snapshot.used_bytes, snapshot.limit_bytes);
        text_at(a(188, 478, 360, 20), &capacity, SECONDARY, 12, false, false);
        text_at(
            a(188, 499, 360, 15),
            &self.status,
            status_color(&self.status, TEAL, RED),
            11,
            false,
            false,
        );
        for (hit, r) in self.hits() {
            let hover = self.hover == Some(hit);
            let (caption, selected, primary, radius) = match hit {
                Hit::Min | Hit::Close => {
                    if hover {
                        box_at(r, 0, if hit == Hit::Close { RED_BG } else { DIVIDER }, 0);
                    }
                    text_at(
                        r,
                        if hit == Hit::Close { "×" } else { "−" },
                        if hover && hit == Hit::Close {
                            RED
                        } else {
                            SECONDARY
                        },
                        16,
                        false,
                        true,
                    );
                    continue;
                }
                Hit::Filter(i) => (FILTERS[i].1, false, self.filter == i, 12),
                Hit::Stars => ("仅看收藏", self.starred, false, 12),
                Hit::Paste if selected_row.is_some_and(|r| r.kind == Kind::Image) => {
                    ("粘贴 (Enter)", false, true, 8)
                }
                Hit::Paste => ("回填粘贴 (Enter)", false, true, 8),
                Hit::Copy => ("复制", false, false, 8),
                Hit::SaveAs => ("另存为", false, false, 8),
                Hit::Favorite => ("收藏", selected_row.is_some_and(|r| r.starred), false, 8),
                Hit::Delete => ("删除", false, false, 8),
                Hit::Clear => ("清空未收藏", false, false, 8),
                Hit::Settings => ("存储设置", false, false, 8),
                _ => continue,
            };
            let fill = if primary {
                if hover {
                    0xFF34A099
                } else {
                    TEAL
                }
            } else if selected {
                PICKED
            } else if hover && hit == Hit::Delete {
                RED_BG
            } else if hover {
                NEUTRAL
            } else if matches!(hit, Hit::Filter(_)) {
                NEUTRAL
            } else {
                WHITE
            };
            let border = if primary || matches!(hit, Hit::Filter(_)) {
                0
            } else if selected {
                GOLD
            } else {
                EDGE
            };
            box_at(r, radius, fill, border);
            let caption_area = if hit == Hit::Stars || (hit == Hit::Favorite && selected) {
                star(s.dc, Area { w: px(27, d), ..r }, d, selected);
                Area {
                    x: r.x + px(16, d),
                    w: r.w - px(16, d),
                    ..r
                }
            } else {
                r
            };
            text_at(
                caption_area,
                caption,
                if primary {
                    WHITE
                } else if hit == Hit::Delete {
                    RED
                } else {
                    SECONDARY
                },
                if matches!(hit, Hit::Filter(_) | Hit::Stars) {
                    12
                } else {
                    13
                },
                primary,
                true,
            );
        }
        BitBlt(dc, 0, 0, s.w, s.h, s.dc, 0, 0, SRCCOPY);
        Ok(())
    }
}

thread_local! { static HISTORY: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) }; }

unsafe fn save_key(w: WPARAM) -> bool {
    w == SAVE_KEY
        && GetKeyState(VK_CONTROL as i32) < 0
        && [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .into_iter()
            .all(|vk| GetKeyState(vk as i32) >= 0)
}

unsafe fn key_modifiers() -> Modifiers {
    Modifiers {
        ctrl: GetKeyState(VK_CONTROL as i32) < 0,
        alt: GetKeyState(VK_MENU as i32) < 0,
        shift: GetKeyState(VK_SHIFT as i32) < 0,
        win: GetKeyState(VK_LWIN as i32) < 0 || GetKeyState(VK_RWIN as i32) < 0,
    }
}

thread_local! {
    static CHAR_PAIRS: std::cell::Cell<CharPairs> = const { std::cell::Cell::new(CharPairs::new()) };
    static COMPOSING: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

fn control_bit(control: EditControl) -> u8 {
    match control {
        EditControl::Search => 1,
        EditControl::Detail => 2,
    }
}

fn set_composing(control: EditControl, composing: bool) {
    let bit = control_bit(control);
    COMPOSING.with(|slot| {
        let current = slot.get();
        slot.set(if composing {
            current | bit
        } else {
            current & !bit
        });
    });
}

fn clear_pending(control: EditControl) {
    CHAR_PAIRS.with(|slot| {
        let mut pairs = slot.get();
        pairs.clear(control);
        slot.set(pairs);
    });
}

fn reset_edit_state() {
    CHAR_PAIRS.with(|slot| slot.set(CharPairs::new()));
    COMPOSING.with(|slot| slot.set(0));
}

unsafe fn ime_composing(hwnd: HWND, control: EditControl) -> bool {
    // IME 组合串可能短暂为空，用线程局部状态覆盖从开始到结束的整个组合期。
    if COMPOSING.with(|slot| slot.get() & control_bit(control) != 0) {
        return true;
    }
    let ctx = ImmGetContext(hwnd);
    if ctx.is_null() {
        return false;
    }
    let composing = ImmGetCompositionStringW(ctx, GCS_COMPSTR, null_mut(), 0) > 0;
    ImmReleaseContext(hwnd, ctx);
    composing
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let previous = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    let control = if GetDlgCtrlID(hwnd) == SEARCH {
        EditControl::Search
    } else {
        EditControl::Detail
    };
    match msg {
        WM_IME_STARTCOMPOSITION => {
            set_composing(control, true);
            clear_pending(control);
        }
        WM_SETFOCUS => focus_changed(hwnd, msg, w),
        WM_IME_ENDCOMPOSITION | WM_KILLFOCUS => {
            set_composing(control, false);
            clear_pending(control);
            if msg == WM_KILLFOCUS {
                focus_changed(hwnd, msg, w);
            }
        }
        WM_NCDESTROY => {
            set_composing(control, false);
            clear_pending(control);
            focus_cancel();
        }
        WM_SYSKEYDOWN | WM_KEYUP => clear_pending(control),
        _ => {}
    }
    if matches!(msg, WM_KEYDOWN | WM_CHAR) {
        let composing = ime_composing(hwnd, control);
        let scan = ((l as u32 >> 16) & 0x1ff) as u16;
        let action = CHAR_PAIRS.with(|slot| {
            let mut pairs = slot.get();
            let action = edit_action(
                control,
                msg,
                w as u16,
                scan,
                key_modifiers(),
                l & (1 << 30) != 0,
                composing,
                &mut pairs,
            );
            slot.set(pairs);
            action
        });
        match action {
            EditAction::Original => {}
            EditAction::Forward => {
                if PostMessageW(GetParent(hwnd), EDIT_KEY, w, hwnd as isize) != 0 {
                    return 0;
                }
                clear_pending(control);
            }
            EditAction::Swallow => return 0,
        }
    }
    if previous == 0 {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    CallWindowProcW(
        std::mem::transmute::<isize, WNDPROC>(previous),
        hwnd,
        msg,
        w,
        l,
    )
}

unsafe fn edit_source(hwnd: HWND, source: HWND) -> Option<EditControl> {
    // 编辑子窗可能因 DPI 变化重建或焦点转移，只接受当前焦点的本窗对应控件来源。
    if source.is_null() || GetFocus() != source || GetParent(source) != hwnd {
        return None;
    }
    if source == GetDlgItem(hwnd, SEARCH) {
        Some(EditControl::Search)
    } else if source == GetDlgItem(hwnd, DETAIL) {
        Some(EditControl::Detail)
    } else {
        None
    }
}

unsafe fn cancels_focus(msg: u32, w: WPARAM, hwnd: HWND) -> bool {
    match msg {
        WM_ACTIVATE => (w & 0xffff) as u32 == WA_INACTIVE,
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_MOUSEWHEEL
        | WM_KEYDOWN | WM_SYSKEYDOWN | EDIT_KEY | WM_CLOSE | WM_NCDESTROY => true,
        WM_COMMAND => w as u16 as i32 == SEARCH && (w >> 16) as u32 == EN_CHANGE,
        WM_SHOWWINDOW => w == 0,
        WM_SIZE => w == SIZE_MINIMIZED as usize || IsIconic(hwnd) != 0,
        WM_TIMER => w == HOVER_TIMER,
        _ => false,
    }
}

// 分离 View 状态更新与 pick/show_detail 的 Win32 调用，等借用释放后再刷新并复核窗口。
struct UiFlush {
    hwnd: HWND,
    root: bool,
}

impl UiFlush {
    fn new(hwnd: HWND) -> Self {
        let depth = PICK_UI_DEPTH.with(|slot| {
            let depth = slot.get();
            slot.set(depth.wrapping_add(1));
            depth
        });
        Self {
            hwnd,
            root: depth == 0,
        }
    }
}

impl Drop for UiFlush {
    fn drop(&mut self) {
        PICK_UI_DEPTH.with(|slot| slot.set(slot.get().saturating_sub(1)));
        if !self.root {
            return;
        }
        let ui = PICK_UI.with(|slot| slot.replace(PickUi::new()));
        unsafe {
            if IsWindow(self.hwnd) == 0 {
                return;
            }
            if ui.focus_parent {
                SetFocus(self.hwnd);
                if IsWindow(self.hwnd) == 0 {
                    return;
                }
            }
            if ui.hide_detail {
                let detail = GetDlgItem(self.hwnd, DETAIL);
                if !detail.is_null() {
                    ShowWindow(detail, SW_HIDE);
                }
                if IsWindow(self.hwnd) == 0 {
                    return;
                }
            }
            if ui.show_detail {
                let detail = GetDlgItem(self.hwnd, DETAIL);
                if !detail.is_null() {
                    ShowWindow(detail, SW_SHOW);
                }
            }
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<View>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    // 在借用 View 前处理焦点和可见性通知，保留同步重入期间的取消。
    match msg {
        WM_SETFOCUS | WM_KILLFOCUS => focus_changed(hwnd, msg, w),
        WM_WINDOWPOSCHANGED => {
            let flags = if l == 0 {
                0
            } else {
                (*(l as *const WINDOWPOS)).flags
            };
            let visible = IsWindowVisible(hwnd) != 0;
            let minimized = IsIconic(hwnd) != 0;
            focus_state(|state| state.window_position_changed(flags, visible, minimized));
        }
        _ if cancels_focus(msg, w, hwnd) => focus_cancel(),
        _ => {}
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        HISTORY.with(|slot| slot.set(null_mut()));
        reset_edit_state();
        drop(Box::from_raw(ptr));
        return DefWindowProcW(hwnd, msg, w, l);
    }
    if msg == FOCUS_FALLBACK {
        // 仅最新且仍待处理的请求消费一次；用户已切到搜索框、详情或其他子控件时不重置焦点。
        if let Some(request) = focus_take(w as u64) {
            let action = late_focus(
                Some(request),
                request,
                activation(hwnd),
                focus_place(hwnd, GetDlgItem(hwnd, SEARCH), GetDlgItem(hwnd, DETAIL)),
            );
            if action == LateFocus::Focus {
                focus_search(hwnd, request, true);
            }
        }
        return 0;
    }
    if msg == WM_CLOSE {
        let Ok(mut view) = (*ptr).try_borrow_mut() else {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
            return 0;
        };
        view.paste_requests.cancel();
        drop(view);
        KillTimer(hwnd, CLOCK);
        DestroyWindow(hwnd);
        return 0;
    }
    let _flush = UiFlush::new(hwnd);
    let Ok(mut view) = (*ptr).try_borrow_mut() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    let result = match msg {
        WM_ERASEBKGND => return 1,
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            let dc = w as HDC;
            let is_search = GetDlgCtrlID(l as HWND) == SEARCH;
            SetTextColor(dc, colorref(INK));
            SetBkColor(dc, colorref(if is_search { WHITE } else { NEUTRAL }));
            return view.brushes[usize::from(!is_search)] as isize;
        }
        WM_NCHITTEST => {
            let (x, y) = shell::point(l);
            let mut point = POINT { x, y };
            ScreenToClient(hwnd, &mut point);
            if point.y >= 0 && point.y < px(32, view.form.dpi) && point.x < px(696, view.form.dpi) {
                return HTCAPTION as isize;
            }
            return HTCLIENT as isize;
        }
        WM_ACTIVATE | WM_SETFOCUS | WM_KILLFOCUS | WM_LBUTTONDOWN => {
            // 激活时的焦点落位保留给默认过程处理。
            drop(view);
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_COMMAND if w as u16 as i32 == SEARCH && (w >> 16) as u32 == EN_CHANGE => {
            view.paste_requests.cancel();
            view.search = view.form.get(SEARCH);
            view.offset = 0;
            view.queue_query(100);
            return 0;
        }
        WM_MOUSEMOVE => {
            let (x, y) = shell::point(l);
            let hit = view.at(x, y);
            if view.hover != hit {
                view.hover = hit;
                InvalidateRect(hwnd, null(), 0);
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut track);
            if let Err(error) = view.hover_row(x, y, hit) {
                Err(error)
            } else {
                return 0;
            }
        }
        WM_MOUSELEAVE => {
            view.cancel_hover();
            view.hover = None;
            InvalidateRect(hwnd, null(), 0);
            return 0;
        }
        WM_LBUTTONUP => {
            let (x, y) = shell::point(l);
            let Some(hit) = view.at(x, y) else {
                return 0;
            };
            match view.activate(hit) {
                Ok(ActivateUi::Minimize) => {
                    drop(view);
                    ShowWindow(hwnd, SW_MINIMIZE);
                    let current = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<View>;
                    if current != ptr || IsWindow(hwnd) == 0 {
                        return 0;
                    }
                    let Ok(mut view) = (*current).try_borrow_mut() else {
                        return 0;
                    };
                    if let Err(error) = view.form.sync(Some(false)) {
                        view.status = error;
                    }
                    drop(view);
                    InvalidateRect(hwnd, null(), 0);
                    return 0;
                }
                Ok(ActivateUi::None) => Ok(()),
                Err(error) => Err(error),
            }
        }
        WM_MOUSEWHEEL => {
            let (x, y) = shell::point(l);
            let mut point = POINT { x, y };
            ScreenToClient(hwnd, &mut point);
            if point.x >= px(320, view.form.dpi) {
                return 0;
            }
            view.cancel_hover();
            view.wheel += ((w >> 16) as u16 as i16) as i32;
            let steps = view.wheel / 120;
            view.wheel %= 120;
            view.offset = view
                .offset
                .saturating_add_signed((-steps * 3) as isize)
                .min(view.rows.len().saturating_sub(7));
            Ok(())
        }
        EDIT_KEY => {
            let Some(control) = edit_source(hwnd, l as HWND) else {
                return 0;
            };
            if w == SAVE_KEY {
                view.start_save()
            } else {
                let key = w as u16;
                match control {
                    EditControl::Search => match key {
                        VK_UP | VK_DOWN => {
                            view.list_focus = true;
                            drop(view);
                            SetFocus(hwnd);
                            if IsWindow(hwnd) == 0 {
                                return 0;
                            }
                            let current =
                                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<View>;
                            if current.is_null() {
                                return 0;
                            }
                            let Ok(mut view) = (*current).try_borrow_mut() else {
                                return 0;
                            };
                            if let Err(error) = view.move_pick(key == VK_DOWN) {
                                view.status = error;
                            }
                            InvalidateRect(hwnd, null(), 0);
                            return 0;
                        }
                        VK_RETURN => {
                            if search_enter_allowed(
                                view.query_at.is_some(),
                                view.query.is_some(),
                                view.rows.len(),
                                view.request,
                                view.published_request,
                            ) {
                                view.start_copy(true)
                            } else {
                                Ok(())
                            }
                        }
                        VK_ESCAPE => {
                            if !view.search.is_empty() {
                                view.search.clear();
                                view.paste_requests.cancel();
                                view.form.set(SEARCH, "");
                                view.queue_query(0);
                            } else {
                                view.paste_requests.cancel();
                                PostMessageW(hwnd, WM_CLOSE, 0, 0);
                            }
                            Ok(())
                        }
                        VK_TAB => {
                            view.list_focus = true;
                            drop(view);
                            SetFocus(hwnd);
                            return 0;
                        }
                        _ => return 0,
                    },
                    EditControl::Detail => match key {
                        VK_ESCAPE | VK_TAB => {
                            view.list_focus = true;
                            drop(view);
                            SetFocus(hwnd);
                            return 0;
                        }
                        _ => return 0,
                    },
                }
            }
        }
        WM_KEYDOWN if save_key(w) && l & (1 << 30) == 0 => view.start_save(),
        WM_KEYDOWN => {
            if w == VK_ESCAPE as usize {
                view.paste_requests.cancel();
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
                return 0;
            }
            if w == VK_TAB as usize {
                let detail = GetDlgItem(hwnd, DETAIL);
                let target = if view.list_focus
                    && IsWindowVisible(detail) != 0
                    && GetKeyState(VK_SHIFT as i32) >= 0
                {
                    detail
                } else {
                    GetDlgItem(hwnd, SEARCH)
                };
                view.list_focus = false;
                drop(view);
                SetFocus(target);
                return 0;
            }
            if !view.list_focus || GetFocus() != hwnd || key_modifiers().any() {
                return 0;
            }
            match w as u16 {
                VK_UP => view.move_pick(false),
                VK_DOWN => view.move_pick(true),
                VK_RETURN if l & (1 << 30) == 0 => view.start_copy(true),
                0x31..=0x39 if w - 0x31 < view.rows.len() && l & (1 << 30) == 0 => view
                    .pick(w - 0x31, false)
                    .and_then(|_| view.start_copy(true)),
                _ => return 0,
            }
        }
        WM_DPICHANGED => {
            view.cancel_hover();
            let focused = GetDlgCtrlID(GetFocus());
            let dpi = w as u16 as u32;
            if view.form.dpi != dpi {
                match Painting::new(dpi) {
                    Ok(painting) => view.painting = painting,
                    Err(error) => {
                        view.status = error;
                        InvalidateRect(hwnd, null(), 0);
                        return 0;
                    }
                }
                view.form.set_dpi(dpi);
            }
            form::dpi_rect(hwnd, l, W, H, dpi);
            if let Err(error) = view.controls() {
                view.status = error;
                InvalidateRect(hwnd, null(), 0);
                return 0;
            }
            let idx = view.selected_index().unwrap_or(0);
            drop(view);
            ShowWindow(GetDlgItem(hwnd, DETAIL), SW_HIDE);
            if focused > 0 {
                SetFocus(GetDlgItem(hwnd, focused));
            }
            let current = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<View>;
            if current != ptr || IsWindow(hwnd) == 0 {
                return 0;
            }
            let Ok(mut view) = (*current).try_borrow_mut() else {
                return 0;
            };
            if let Err(error) = view.pick(idx, true).and_then(|_| view.form.sync(None)) {
                view.status = error;
            }
            drop(view);
            InvalidateRect(hwnd, null(), 0);
            return 0;
        }
        WM_WINDOWPOSCHANGED | WM_SHOWWINDOW | WM_SIZE => {
            let synced = view.form.sync((msg == WM_SHOWWINDOW).then_some(w != 0));
            drop(view);
            if let Err(error) = synced {
                eprintln!("{error}");
            }
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_TIMER if w == HOVER_TIMER => {
            if let Some(index) = view.preview_hover.confirm(Instant::now()) {
                KillTimer(hwnd, HOVER_TIMER);
                view.pick(index, false)
            } else {
                return 0;
            }
        }
        WM_TIMER if w == CLOCK => {
            let tick = view.tick();
            if let Some(PendingSave::Reading(reply)) = &view.save {
                if let Some(entry) = receive(reply) {
                    view.save = Some(PendingSave::Dialog);
                    let library = view.library.clone();
                    // The common dialog dispatches messages to its owner on this thread.
                    drop(view);
                    let saved = entry
                        .map_err(|e| format!("无法读取历史图片：{e}"))
                        .and_then(|entry| save_image(hwnd, &library, entry));
                    let current = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<View>;
                    if current == ptr {
                        let mut view = (*current).borrow_mut();
                        view.save = None;
                        match saved {
                            Ok(true) => view.status = "已保存".into(),
                            Ok(false) => return 0,
                            Err(error) => view.status = error,
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                    return 0;
                }
            }
            // Paste may hide the host even if restoring the target subsequently fails.
            if !matches!(view.save, Some(PendingSave::Dialog)) && IsWindowVisible(hwnd) == 0 {
                drop(view);
                SendMessageW(hwnd, WM_CLOSE, 0, 0);
                return 0;
            }
            match tick {
                Ok(false) => return 0,
                Ok(true) => Ok(()),
                Err(error) => Err(error),
            }
        }
        WM_PAINT => {
            let mut paint = zeroed();
            let dc = BeginPaint(hwnd, &mut paint);
            let result = view.draw(dc);
            EndPaint(hwnd, &paint);
            if let Err(error) = result {
                eprintln!("{error}");
            }
            return 0;
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    };
    if let Err(error) = result {
        view.status = error;
    }
    InvalidateRect(hwnd, null(), 0);
    0
}

pub unsafe fn close() {
    let hwnd = HISTORY.with(|slot| slot.get());
    if !hwnd.is_null() {
        SendMessageW(hwnd, WM_CLOSE, 0, 0);
    }
}

pub(crate) unsafe fn busy() -> bool {
    let hwnd = HISTORY.with(|slot| slot.get());
    if hwnd.is_null() {
        return false;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<View>;
    (*ptr).try_borrow().map_or(true, |view| {
        view.copy.is_some() || view.save.is_some()
    })
}

thread_local! {
    static FOCUS: std::cell::Cell<FocusRequests> = const { std::cell::Cell::new(FocusRequests::new()) };
}

fn focus_state<R>(update: impl FnOnce(&mut FocusRequests) -> R) -> R {
    FOCUS.with(|slot| {
        let mut state = slot.get();
        let result = update(&mut state);
        slot.set(state);
        result
    })
}

fn focus_begin() -> u64 {
    focus_state(|state| state.begin())
}

fn focus_cancel() {
    focus_state(|state| state.cancel());
}

fn focus_current(generation: u64) -> bool {
    FOCUS.with(|slot| slot.get().is_current(generation))
}

fn focus_schedule(generation: u64) -> bool {
    focus_state(|state| state.schedule(generation))
}

fn focus_delivery_failed(generation: u64) {
    focus_state(|state| state.delivery_failed(generation));
}

fn focus_take(generation: u64) -> Option<u64> {
    focus_state(|state| state.take(generation))
}

fn focus_changed(hwnd: HWND, msg: u32, other: WPARAM) {
    let (from, to) = if msg == WM_SETFOCUS {
        (other, hwnd as usize)
    } else {
        (hwnd as usize, other)
    };
    focus_state(|state| state.focus_changed(from, to));
}

// 两条焦点通知的方向一致，只放行当前同步调用预期的源和目标。
unsafe fn with_expected_focus(request: u64, target: HWND, call: impl FnOnce()) {
    let transition = (GetFocus() as usize, target as usize);
    if focus_state(|state| state.expect_focus(request, Some(transition))) {
        call();
        focus_state(|state| state.expect_focus(request, None));
    }
}

unsafe fn focus_can_continue(hwnd: HWND, request: u64) -> bool {
    if !focus_current(request) {
        return false;
    }
    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        focus_cancel();
        return false;
    }
    true
}

unsafe fn activation(hwnd: HWND) -> Activation {
    Activation {
        visible: IsWindowVisible(hwnd) != 0,
        minimized: IsIconic(hwnd) != 0,
        enabled: IsWindowEnabled(hwnd) != 0,
        foreground: GetForegroundWindow() == hwnd,
    }
}

unsafe fn focus_place(hwnd: HWND, search: HWND, detail: HWND) -> FocusPlace {
    let focus = GetFocus();
    if focus.is_null() {
        FocusPlace::None
    } else if focus == hwnd {
        FocusPlace::Parent
    } else if focus == search {
        FocusPlace::Search
    } else if focus == detail {
        FocusPlace::Detail
    } else {
        FocusPlace::Other
    }
}

// 聚焦前核验激活条件；借用 View 只用于清列表焦点，SetFocus 重入前必须释放。
unsafe fn focus_search(hwnd: HWND, request: u64, select_all: bool) -> bool {
    if !focus_can_continue(hwnd, request) || !activation(hwnd).ready() {
        return false;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<View>;
    if ptr.is_null() {
        return false;
    }
    let search = GetDlgItem(hwnd, SEARCH);
    if search.is_null() {
        return false;
    }
    {
        let Ok(mut view) = (*ptr).try_borrow_mut() else {
            return false;
        };
        view.list_focus = false;
    }
    with_expected_focus(request, search, || {
        SetFocus(search);
    });
    if !focus_can_continue(hwnd, request)
        || GetDlgItem(hwnd, SEARCH) != search
        || GetFocus() != search
    {
        return false;
    }
    if select_all && !ime_composing(search, EditControl::Search) && GetWindowTextLengthW(search) > 0
    {
        if !focus_can_continue(hwnd, request)
            || !activation(hwnd).ready()
            || GetDlgItem(hwnd, SEARCH) != search
            || GetFocus() != search
        {
            return false;
        }
        SendMessageW(search, EM_SETSEL, 0, -1);
    }
    true
}

// 一次性兜底：代际在同步调用前分配，返回后校验未被取消或替换，再按激活和焦点状态补投。
unsafe fn focus_after_show(hwnd: HWND, request: u64, select_all: bool) {
    if !focus_current(request) {
        return;
    }
    if focus_search(hwnd, request, select_all) {
        return;
    }
    if !focus_current(request) {
        return;
    }
    let place = focus_place(hwnd, GetDlgItem(hwnd, SEARCH), GetDlgItem(hwnd, DETAIL));
    if !should_post_focus(activation(hwnd), place) {
        return;
    }
    if !focus_schedule(request) {
        return;
    }
    if PostMessageW(hwnd, FOCUS_FALLBACK, request as usize, 0) == 0 {
        focus_delivery_failed(request);
    }
}

unsafe fn show_and_focus(hwnd: HWND, request: u64, command: i32, select_all: bool) {
    with_expected_focus(request, hwnd, || {
        ShowWindow(hwnd, command);
    });
    if !focus_can_continue(hwnd, request) {
        return;
    }
    with_expected_focus(request, hwnd, || {
        SetForegroundWindow(hwnd);
    });
    if focus_can_continue(hwnd, request) {
        focus_after_show(hwnd, request, select_all);
    }
}

pub unsafe fn show(
    owner: HWND,
    anchor: HWND,
    library: Library,
    settings: impl Fn() + 'static,
    paste: impl Fn(u32, &mut Form) -> Result<()> + 'static,
) -> Result<()> {
    let request = focus_begin();
    let current = HISTORY.with(|slot| slot.get());
    if !current.is_null() {
        let ptr = GetWindowLongPtrW(current, GWLP_USERDATA) as *mut RefCell<View>;
        let mut view = (*ptr)
            .try_borrow_mut()
            .map_err(|_| "剪贴板历史窗口正忙。")?;
        view.paste_requests.cancel();
        view.paste = Rc::new(paste);
        drop(view);
        show_and_focus(current, request, SW_RESTORE, true);
        return Ok(());
    }
    let class = wide("KeyMintClipboardHistory");
    let instance = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        lpfnWndProc: Some(proc),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err("无法注册剪贴板历史窗口。".into());
    }
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT,
        class.as_ptr(),
        wide("剪贴板历史").as_ptr(),
        WS_POPUP | WS_CLIPCHILDREN | WS_SYSMENU | WS_MINIMIZEBOX,
        0,
        0,
        1,
        1,
        owner,
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        return Err("无法创建剪贴板历史窗口。".into());
    }
    let form = Form::new(hwnd, PAGE).and_then(|mut form| {
        form.placement(anchor, W, H)?;
        Ok(form)
    });
    let form = match form {
        Ok(form) => form,
        Err(error) => {
            DestroyWindow(hwnd);
            return Err(error);
        }
    };
    let painting = match Painting::new(form.dpi) {
        Ok(painting) => painting,
        Err(error) => {
            DestroyWindow(hwnd);
            return Err(error);
        }
    };
    let mut view = View {
        form,
        painting,
        library,
        settings: Box::new(settings),
        paste: Rc::new(paste),
        brushes: [WHITE, NEUTRAL].map(|color| CreateSolidBrush(colorref(color))),
        search: String::new(),
        filter: 0,
        starred: false,
        hover: None,
        list_focus: false,
        preview_hover: Hover::default(),
        offset: 0,
        wheel: 0,
        store_id: 0,
        selected: None,
        rows: Vec::new(),
        version: 0,
        request: 0,
        published_request: 0,
        query_at: None,
        query: None,
        detail: None,
        preview: None,
        thumbnails: VecDeque::new(),
        thumb_jobs: Vec::new(),
        paste_requests: PasteRequests::default(),
        copy: None,
        save: None,
        status: String::new(),
    };
    if view.brushes.iter().any(|b| b.is_null()) {
        DestroyWindow(hwnd);
        return Err("无法初始化剪贴板窗口背景。".into());
    }
    view.queue_query(0);
    if let Err(error) = view.controls() {
        DestroyWindow(hwnd);
        return Err(error);
    }
    ShowWindow(GetDlgItem(hwnd, DETAIL), SW_HIDE);
    form::round(hwnd, view.form.dpi);
    SetWindowLongPtrW(
        hwnd,
        GWLP_USERDATA,
        Box::into_raw(Box::new(RefCell::new(view))) as isize,
    );
    HISTORY.with(|slot| slot.set(hwnd));
    if SetTimer(hwnd, CLOCK, 40, None) == 0 {
        DestroyWindow(hwnd);
        return Err("无法启动剪贴板窗口计时器。".into());
    }
    show_and_focus(hwnd, request, SW_SHOW, false);
    Ok(())
}
