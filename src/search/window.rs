//! 极简悬浮搜索框窗口（方案 1 极简单条：未输入 640x58，展开最高 468）。
//! 作者：yangyang

use super::{
    actions::{self, FileAction},
    apps::{self, AppIndex, AppLaunch},
    calc::{self, CalcCard},
    everything::{EverythingClient, EverythingItem, EverythingStatus},
    items::{search_local, ItemKind, SearchItem},
    rank::{self, FrecencyStore},
};
use crate::{
    app::{system, tray},
    core::{
        binding::{Action, Binding},
        config::Config,
        gfx::{Area, Surface},
        win::*,
    },
    stroke::Stroke,
    tools::clipboard::monitor::{self, CopyReply},
    ui::{
        controls::*,
        form::{self, Form},
        icon_cache::{self, IconCache, IconSource},
        icons, shell,
    },
};
use std::{
    cell::RefCell,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::{
    Controls::{EM_GETSEL, EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETMARGINS, WM_MOUSELEAVE},
    Input::Ime::{ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_COMPSTR},
};

const CLASS: &str = "KeyMint.Search";
const EDIT_ID: i32 = 1;
const WIDTH: i32 = 640;
const BAR_H: i32 = 58;
const DIVIDER_H: i32 = 1;
const FOOTER_H: i32 = 32;
const VIEWPORT_MAX_H: i32 = 377;
const MAX_H: i32 = BAR_H + DIVIDER_H + VIEWPORT_MAX_H + FOOTER_H; // 468

const CALC_H: i32 = 64;
const GROUP_H: i32 = 28;
const ROW_H: i32 = 48;
const LIST_PAD: i32 = 8;

const BG_COLOR: u32 = 0xFFF5F8F7;
const BORDER_COLOR: u32 = 0xFFD9E4E1;
const DIVIDER_COLOR: u32 = 0xFFE4ECEA;
const HOVER_COLOR: u32 = 0xFFEDF3F1;
const DOWN_COLOR: u32 = 0xFFE4ECEA;
const ACTIVE_COLOR: u32 = 0xFFE3F4F0;

const EDIT_KEY_MSG: u32 = WM_APP + 1;
const EDIT_COPY_MSG: u32 = WM_APP + 2;
const CHECK_FOCUS: u32 = WM_APP + 3;
const EVERYTHING_MSG: u32 = WM_APP + 4;
const EM_SETSEL: u32 = 0x00B1;

const FEEDBACK_TIMER: usize = 1;
const COPY_TIMER: usize = 2;
const ICON_TIMER: usize = 3;
const EVERYTHING_TIMER: usize = 4;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Hit {
    LauncherBtn,
    SettingsBtn,
    CalcCard,
    Item(usize),
    File(usize),
}

struct LayoutEntry {
    hit: Hit,
    y: i32,
    h: i32,
}

pub struct Window {
    pub hwnd: HWND,
    view: Box<RefCell<View>>,
}

struct View {
    owner: HWND,
    form: Form,
    edit: HWND,
    edit_font: HFONT,
    bg_brush: HBRUSH,
    frame: Surface,
    config: Config,
    app_index: Arc<AppIndex>,
    frecency: FrecencyStore,
    icons: IconCache,
    everything: EverythingClient,
    everything_status: EverythingStatus,
    query_gen: u64,
    query: String,
    calc: Option<CalcCard>,
    items: Vec<SearchItem>,
    file_items: Vec<EverythingItem>,
    selected: Option<usize>,
    hover: Option<Hit>,
    down: Option<Hit>,
    scroll: i32,
    wheel_rem: i32,
    cur_h: i32,
    menu_open: bool,
    copy_reply: Option<CopyReply>,
    feedback: Option<(String, bool, Instant)>,
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.edit_font);
            DeleteObject(self.bg_brush);
        }
    }
}

impl View {
    fn total_selectables(&self) -> usize {
        usize::from(self.calc.is_some()) + self.items.len() + self.file_items.len()
    }

    fn content_height(&self) -> i32 {
        if self.query.trim().is_empty() {
            return 0;
        }
        let mut h = LIST_PAD;
        if self.calc.is_some() {
            h += CALC_H;
            if !self.items.is_empty() || !self.file_items.is_empty() {
                h += LIST_PAD;
            }
        }
        if !self.items.is_empty() {
            h += GROUP_H + self.items.len() as i32 * ROW_H;
        }
        if !self.file_items.is_empty() {
            h += GROUP_H + self.file_items.len() as i32 * ROW_H;
        }
        if self.calc.is_none() && self.items.is_empty() && self.file_items.is_empty() {
            h += ROW_H;
        }
        h + LIST_PAD
    }

    fn viewport_height(&self) -> i32 {
        let content = self.content_height();
        if content == 0 {
            0
        } else {
            content.min(VIEWPORT_MAX_H)
        }
    }

    fn desired_height(&self) -> i32 {
        let vp = self.viewport_height();
        if vp == 0 {
            BAR_H
        } else {
            (BAR_H + DIVIDER_H + vp + FOOTER_H).min(MAX_H)
        }
    }

    fn max_scroll(&self) -> i32 {
        (self.content_height() - self.viewport_height()).max(0)
    }

    fn layout_entries(&self) -> Vec<LayoutEntry> {
        let mut entries = Vec::new();
        let mut y = LIST_PAD;
        if self.calc.is_some() {
            entries.push(LayoutEntry {
                hit: Hit::CalcCard,
                y,
                h: CALC_H,
            });
            y += CALC_H;
            if !self.items.is_empty() || !self.file_items.is_empty() {
                y += LIST_PAD;
            }
        }
        if !self.items.is_empty() {
            y += GROUP_H;
            for idx in 0..self.items.len() {
                entries.push(LayoutEntry {
                    hit: Hit::Item(idx),
                    y,
                    h: ROW_H,
                });
                y += ROW_H;
            }
        }
        if !self.file_items.is_empty() {
            y += GROUP_H;
            for idx in 0..self.file_items.len() {
                entries.push(LayoutEntry {
                    hit: Hit::File(idx),
                    y,
                    h: ROW_H,
                });
                y += ROW_H;
            }
        }
        entries
    }

    fn ensure_selected_visible(&mut self) {
        let Some(sel) = self.selected else {
            self.scroll = 0;
            return;
        };
        let entries = self.layout_entries();
        let Some(entry) = entries.get(sel) else {
            self.scroll = 0;
            return;
        };
        let vp = self.viewport_height();
        if vp <= 0 {
            self.scroll = 0;
            return;
        }
        let top_pad = if sel == 0 { LIST_PAD } else { 0 };
        let top = (entry.y - top_pad).max(0);
        let bottom = entry.y + entry.h + LIST_PAD;
        if top < self.scroll {
            self.scroll = top;
        } else if bottom > self.scroll + vp {
            self.scroll = (bottom - vp).min(self.max_scroll());
        }
        self.scroll = self.scroll.clamp(0, self.max_scroll());
    }

    fn selected_file_path(&self) -> Option<(String, String)> {
        let sel = self.selected?;
        let has_calc = usize::from(self.calc.is_some());
        if sel < has_calc {
            return None;
        }
        let idx = sel - has_calc;
        if let Some(item) = self.items.get(idx) {
            return match &item.kind {
                ItemKind::Exe(p) | ItemKind::Dir(p) => Some((item.id.clone(), p.clone())),
                ItemKind::App {
                    launch: AppLaunch::Path(p),
                    ..
                } => Some((item.id.clone(), p.clone())),
                _ => None,
            };
        }
        let file_idx = idx - self.items.len();
        self.file_items.get(file_idx).map(|file| {
            (
                format!("file:{}", file.full_path.to_ascii_lowercase()),
                file.full_path.clone(),
            )
        })
    }

    fn file_path_for_hit(&self, hit: Hit) -> Option<(String, String)> {
        match hit {
            Hit::Item(idx) => {
                let item = self.items.get(idx)?;
                match &item.kind {
                    ItemKind::Exe(p) | ItemKind::Dir(p) => Some((item.id.clone(), p.clone())),
                    ItemKind::App {
                        launch: AppLaunch::Path(p),
                        ..
                    } => Some((item.id.clone(), p.clone())),
                    _ => None,
                }
            }
            Hit::File(idx) => {
                let file = self.file_items.get(idx)?;
                Some((
                    format!("file:{}", file.full_path.to_ascii_lowercase()),
                    file.full_path.clone(),
                ))
            }
            _ => None,
        }
    }

    unsafe fn refresh_query(&mut self, hwnd: HWND, query: String) {
        self.query = query;
        self.query_gen = self.query_gen.wrapping_add(1);
        self.file_items.clear();
        self.everything_status = EverythingStatus::Idle;
        self.calc = calc::match_query(&self.query);
        let apps = self.app_index.snapshot();
        self.items = search_local(
            &self.query,
            &self.config,
            &apps,
            &self.frecency,
            rank::now_secs(),
        );
        let count = self.total_selectables();
        self.selected = (count > 0).then_some(0);
        self.scroll = 0;
        self.ensure_selected_visible();
        self.set_target_height(hwnd, self.desired_height());
        if self.query.trim().is_empty() {
            KillTimer(hwnd, EVERYTHING_TIMER);
        } else {
            // 输入防抖 150ms 后向 Everything 发起异步查询
            SetTimer(hwnd, EVERYTHING_TIMER, 150, None);
        }
        InvalidateRect(hwnd, null(), 0);
    }

    unsafe fn set_target_height(&mut self, hwnd: HWND, target_h: i32) {
        self.apply_height(hwnd, target_h);
    }

    unsafe fn apply_height(&mut self, hwnd: HWND, logical_h: i32) {
        if self.cur_h == logical_h {
            return;
        }
        self.cur_h = logical_h;
        let d = self.form.dpi;
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            px(WIDTH, d),
            px(logical_h, d),
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        form::round(hwnd, d);
        InvalidateRect(hwnd, null(), 0);
    }

    unsafe fn update_dpi(&mut self, dpi: u32) -> Result<()> {
        if self.form.dpi == dpi {
            return Ok(());
        }
        self.form.update_dpi_keep_children(dpi);
        let new_font = font(16, dpi, false, false);
        SendMessageW(self.edit, WM_SETFONT, new_font as usize, 1);
        DeleteObject(self.edit_font);
        self.edit_font = new_font;
        SetWindowPos(
            self.edit,
            null_mut(),
            px(52, dpi),
            px(18, dpi),
            px(496, dpi),
            px(22, dpi),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        self.frame = Surface::new(px(WIDTH, dpi), px(MAX_H, dpi))?;
        Ok(())
    }

    fn hit_test(&self, x_px: i32, y_px: i32) -> Option<Hit> {
        let d = self.form.dpi;
        let x = (x_px as f32 * 96. / d as f32).round() as i32;
        let y = (y_px as f32 * 96. / d as f32).round() as i32;
        if (13..45).contains(&y) {
            if (556..588).contains(&x) {
                return Some(Hit::LauncherBtn);
            }
            if (596..628).contains(&x) {
                return Some(Hit::SettingsBtn);
            }
        }
        let vp_h = self.viewport_height();
        let vp_top = BAR_H + DIVIDER_H;
        if vp_h <= 0 || y < vp_top || y >= vp_top + vp_h {
            return None;
        }
        let local_y = y - vp_top + self.scroll;
        for entry in self.layout_entries() {
            if local_y >= entry.y && local_y < entry.y + entry.h && (8..WIDTH - 8).contains(&x) {
                return Some(entry.hit);
            }
        }
        None
    }

    unsafe fn hide(&mut self, hwnd: HWND) {
        self.query_gen = self.query_gen.wrapping_add(1);
        KillTimer(hwnd, FEEDBACK_TIMER);
        KillTimer(hwnd, EVERYTHING_TIMER);
        self.feedback = None;
        ShowWindow(hwnd, SW_HIDE);
        let _ = self.form.sync(Some(false));
    }

    unsafe fn show_feedback(&mut self, hwnd: HWND, message: impl Into<String>, is_err: bool) {
        let ms = if is_err { 2400 } else { 1800 };
        self.feedback = Some((
            message.into(),
            is_err,
            Instant::now() + Duration::from_millis(ms),
        ));
        SetTimer(hwnd, FEEDBACK_TIMER, ms as u32, None);
        InvalidateRect(hwnd, null(), 0);
    }

    unsafe fn start_copy(&mut self, hwnd: HWND, reply: Result<CopyReply>, ok_message: &str) {
        match reply {
            Ok(rx) => {
                self.copy_reply = Some(rx);
                self.show_feedback(hwnd, ok_message, false);
                SetTimer(hwnd, COPY_TIMER, 30, None);
            }
            Err(err) => self.show_feedback(hwnd, err, true),
        }
    }

    unsafe fn execute_file_action(
        &mut self,
        hwnd: HWND,
        id: &str,
        path: &str,
        action: FileAction,
    ) {
        match action {
            FileAction::Open => match actions::open_path(self.owner, path) {
                Ok(()) => {
                    self.frecency.record_and_save(id);
                    self.hide(hwnd);
                }
                Err(err) => self.show_feedback(hwnd, err, true),
            },
            FileAction::RevealInFolder => match actions::reveal_in_folder(path) {
                Ok(()) => {
                    self.frecency.record_and_save(id);
                    self.hide(hwnd);
                }
                Err(err) => self.show_feedback(hwnd, err, true),
            },
            FileAction::CopyFile => {
                self.start_copy(
                    hwnd,
                    actions::copy_file_drop(path),
                    "已复制文件，可直接 Ctrl+V 发送",
                );
            }
            FileAction::CopyPath => {
                self.start_copy(hwnd, actions::copy_full_path(path), "已复制完整路径");
            }
        }
    }

    unsafe fn activate_selected(&mut self, hwnd: HWND, ctrl: bool) {
        let Some(sel) = self.selected else {
            return;
        };
        let has_calc = self.calc.is_some();
        if has_calc && sel == 0 {
            if let Some(val) = self.calc.as_ref().and_then(|c| c.value.clone()) {
                self.start_copy(hwnd, monitor::write_text(&wide(&val)), &format!("已复制结果 {val}"));
            }
            return;
        }
        let idx = sel - usize::from(has_calc);
        if let Some(item) = self.items.get(idx).cloned() {
            if ctrl {
                if let Some((id, path)) = self.selected_file_path() {
                    self.execute_file_action(hwnd, &id, &path, FileAction::RevealInFolder);
                    return;
                }
            }
            match item.kind {
                ItemKind::Builtin(action) => {
                    self.frecency.record_and_save(&item.id);
                    self.hide(hwnd);
                    tray::post_from_search(self.owner, action);
                }
                ItemKind::Exe(ref path) | ItemKind::Dir(ref path) | ItemKind::Url(ref path) => {
                    let binding = match &item.kind {
                        ItemKind::Exe(p) => Binding::Exe(p.clone()),
                        ItemKind::Dir(p) => Binding::Dir(p.clone()),
                        ItemKind::Url(p) => Binding::Url(p.clone()),
                        _ => unreachable!(),
                    };
                    if let Err(err) = binding.validate() {
                        self.show_feedback(hwnd, err, true);
                        return;
                    }
                    self.frecency.record_and_save(&item.id);
                    self.hide(hwnd);
                    if let Err(err) = system::open(self.owner, path) {
                        show_error(self.owner, &err);
                    }
                }
                ItemKind::App { launch, .. } => {
                    self.hide(hwnd);
                    match apps::launch(self.owner, &launch) {
                        Ok(()) => self.frecency.record_and_save(&item.id),
                        Err(err) => show_error(self.owner, &err),
                    }
                }
            }
            return;
        }

        let file_idx = idx - self.items.len();
        if let Some(file) = self.file_items.get(file_idx).cloned() {
            let id = format!("file:{}", file.full_path.to_ascii_lowercase());
            let action = if ctrl {
                FileAction::RevealInFolder
            } else {
                FileAction::Open
            };
            self.execute_file_action(hwnd, &id, &file.full_path, action);
        }
    }

    unsafe fn activate_hit(&mut self, hwnd: HWND, hit: Hit) {
        let local_base = usize::from(self.calc.is_some());
        match hit {
            Hit::LauncherBtn => {
                self.hide(hwnd);
                tray::post_from_search(self.owner, Action::Launcher);
            }
            Hit::SettingsBtn => {
                self.hide(hwnd);
                tray::post_from_search(self.owner, Action::Settings);
            }
            Hit::CalcCard => {
                self.selected = Some(0);
                self.activate_selected(hwnd, false);
            }
            Hit::Item(idx) => {
                self.selected = Some(local_base + idx);
                self.activate_selected(hwnd, false);
            }
            Hit::File(idx) => {
                self.selected = Some(local_base + self.items.len() + idx);
                self.activate_selected(hwnd, false);
            }
        }
    }

    unsafe fn draw(&mut self, hwnd: HWND, dc: HDC) -> Result<()> {
        let d = self.form.dpi;
        let s = &self.frame;
        let cur_w = px(WIDTH, d);
        let cur_h = px(self.cur_h, d);
        let a = |x, y, w, h| Area {
            x: px(x, d),
            y: px(y, d),
            w: px(w, d),
            h: px(h, d),
        };
        let box_at = |r: Area, rad, fill, border| shape(s, r, px(rad, d), fill, border, d);

        form::fill(
            s.dc,
            &RECT {
                left: 0,
                top: 0,
                right: cur_w,
                bottom: cur_h,
            },
            BG_COLOR,
        );

        icon(s, a(20, 19, 20, 20), d, icons::SEARCH, SECONDARY);

        for (hit, x, glyph) in [
            (Hit::LauncherBtn, 556, icons::GRID),
            (Hit::SettingsBtn, 596, icons::SETTINGS),
        ] {
            let hovered = self.hover == Some(hit);
            let down = hovered && self.down == Some(hit);
            let fill = if down {
                DOWN_COLOR
            } else if hovered {
                HOVER_COLOR
            } else {
                0
            };
            if fill != 0 {
                box_at(a(x, 13, 32, 32), 8, fill, 0);
            }
            icon(
                s,
                a(x + 6, 19, 20, 20),
                d,
                glyph,
                if hovered { TEAL } else { SECONDARY },
            );
        }

        if self.cur_h > BAR_H {
            form::fill(
                s.dc,
                &RECT {
                    left: 0,
                    top: px(BAR_H, d),
                    right: cur_w,
                    bottom: px(BAR_H + DIVIDER_H, d),
                },
                DIVIDER_COLOR,
            );
            let vp_top = BAR_H + DIVIDER_H;
            let vp_h = (self.cur_h - vp_top - FOOTER_H).max(0);
            let vp_top_px = px(vp_top, d);
            let vp_bot_px = px(vp_top + vp_h, d);

            let saved_dc = SaveDC(s.dc);
            IntersectClipRect(s.dc, 0, vp_top_px, cur_w, vp_bot_px);

            let mut y = vp_top - self.scroll + LIST_PAD;
            let has_calc = self.calc.is_some();
            if let Some(calc) = &self.calc {
                let selected = self.selected == Some(0);
                let hovered = self.hover == Some(Hit::CalcCard);
                let fill = if hovered && !selected {
                    HOVER_COLOR
                } else {
                    WHITE
                };
                let border = if selected { TEAL } else { BORDER_COLOR };
                box_at(a(8, y, WIDTH - 16, CALC_H), 12, fill, border);
                draw_text(
                    s,
                    a(24, y + 10, 260, 22),
                    &calc.expr,
                    SECONDARY,
                    14,
                    false,
                    false,
                    d,
                );
                draw_text(
                    s,
                    a(24, y + 34, 260, 18),
                    calc.hint.unwrap_or("计算结果"),
                    if calc.hint.is_some() { 0xFFB4453A } else { HINT },
                    11,
                    false,
                    false,
                    d,
                );
                if let Some(val) = &calc.value {
                    draw_text(
                        s,
                        a(290, y + 8, 252, 48),
                        &format!("= {val}"),
                        TEAL,
                        24,
                        true,
                        true,
                        d,
                    );
                    box_at(a(554, y + 21, 62, 22), 11, ACTIVE_COLOR, 0);
                    draw_text(s, a(554, y + 21, 62, 22), "回车复制", TEAL, 11, false, false, d);
                }
                y += CALC_H;
                if !self.items.is_empty() || !self.file_items.is_empty() {
                    y += LIST_PAD;
                }
            }

            if !self.items.is_empty() {
                draw_text(
                    s,
                    a(16, y, WIDTH - 32, GROUP_H),
                    "应用与功能",
                    HINT,
                    11,
                    false,
                    false,
                    d,
                );
                y += GROUP_H;
                let items_len = self.items.len();
                for idx in 0..items_len {
                    let slot = usize::from(has_calc) + idx;
                    let selected = self.selected == Some(slot);
                    let hovered = self.hover == Some(Hit::Item(idx));
                    if y + ROW_H >= vp_top && y <= vp_top + vp_h {
                        if selected || hovered {
                            box_at(
                                a(8, y, WIDTH - 16, ROW_H),
                                8,
                                if selected { ACTIVE_COLOR } else { HOVER_COLOR },
                                0,
                            );
                        }
                        if selected {
                            box_at(a(8, y + 12, 3, 24), 2, TEAL, 0);
                        }
                        let item = &self.items[idx];
                        let title = item.title.clone();
                        let subtitle = item.subtitle.clone();
                        let badge = item.badge;
                        let keycap = item.keycap;
                        let kind = item.kind.clone();
                        let fallback = match &kind {
                            ItemKind::Builtin(action) => icons::action(*action),
                            ItemKind::Exe(_) | ItemKind::App { .. } => icons::MONITOR,
                            ItemKind::Dir(_) => icons::CLIP,
                            ItemKind::Url(_) => icons::EXIT,
                        };
                        let icon_area = a(20, y + 12, 24, 24);
                        let src = match &kind {
                            ItemKind::Exe(p) => Some(IconSource::Path(p)),
                            ItemKind::Dir(_) => Some(IconSource::Directory),
                            ItemKind::App { icon_key, .. } => {
                                if let Some(aumid) = icon_key.strip_prefix("aumid:") {
                                    Some(IconSource::Aumid(aumid))
                                } else {
                                    Some(IconSource::Path(icon_key))
                                }
                            }
                            _ => None,
                        };
                        draw_row_icon(
                            &mut self.icons,
                            s,
                            icon_area,
                            src,
                            fallback,
                            selected,
                            d,
                        );

                        let right_reserve = if keycap.is_some() { 82 } else { 56 };
                        let text_w = WIDTH - 20 - 24 - 12 - right_reserve - 16;
                        draw_text(s, a(56, y + 6, text_w, 18), &title, INK, 14, false, false, d);
                        draw_text(
                            s,
                            a(56, y + 25, text_w, 16),
                            &subtitle,
                            HINT,
                            12,
                            false,
                            false,
                            d,
                        );

                        let mut right_edge = WIDTH - 20;
                        if let Some(key) = keycap {
                            let kx = right_edge - 18;
                            box_at(a(kx, y + 15, 18, 18), 4, WHITE, BORDER_COLOR);
                            draw_text(
                                s,
                                a(kx, y + 15, 18, 18),
                                &key.to_string(),
                                SECONDARY,
                                11,
                                false,
                                false,
                                d,
                            );
                            right_edge = kx - 6;
                        }
                        let bw = 38;
                        let bx = right_edge - bw;
                        box_at(a(bx, y + 14, bw, 20), 6, HOVER_COLOR, 0);
                        draw_text(s, a(bx, y + 14, bw, 20), badge, SECONDARY, 11, false, false, d);
                    }
                    y += ROW_H;
                }
            }

            if !self.file_items.is_empty() {
                draw_text(
                    s,
                    a(16, y, WIDTH - 32, GROUP_H),
                    "Everything 文件",
                    HINT,
                    11,
                    false,
                    false,
                    d,
                );
                y += GROUP_H;
                let files_len = self.file_items.len();
                let base_slot = usize::from(has_calc) + self.items.len();
                for idx in 0..files_len {
                    let slot = base_slot + idx;
                    let selected = self.selected == Some(slot);
                    let hovered = self.hover == Some(Hit::File(idx));
                    if y + ROW_H >= vp_top && y <= vp_top + vp_h {
                        if selected || hovered {
                            box_at(
                                a(8, y, WIDTH - 16, ROW_H),
                                8,
                                if selected { ACTIVE_COLOR } else { HOVER_COLOR },
                                0,
                            );
                        }
                        if selected {
                            box_at(a(8, y + 12, 3, 24), 2, TEAL, 0);
                        }
                        let name = self.file_items[idx].name.clone();
                        let parent = self.file_items[idx].parent.clone();
                        let full_path = self.file_items[idx].full_path.clone();
                        let is_dir = self.file_items[idx].is_dir;
                        let ext = Path::new(&full_path)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| format!(".{e}"))
                            .unwrap_or_default();
                        let ext_lower = ext.to_ascii_lowercase();
                        let icon_area = a(20, y + 12, 24, 24);
                        if is_dir {
                            draw_row_icon(
                                &mut self.icons,
                                s,
                                icon_area,
                                Some(IconSource::Directory),
                                icons::CLIP,
                                selected,
                                d,
                            );
                        } else if matches!(ext_lower.as_str(), ".exe" | ".lnk" | ".ico") {
                            draw_row_icon(
                                &mut self.icons,
                                s,
                                icon_area,
                                Some(IconSource::Path(&full_path)),
                                icons::MONITOR,
                                selected,
                                d,
                            );
                        } else {
                            draw_row_icon(
                                &mut self.icons,
                                s,
                                icon_area,
                                Some(IconSource::Extension(&ext_lower)),
                                icons::OCR,
                                selected,
                                d,
                            );
                        }

                        let badge = if is_dir { "目录" } else { "文件" };
                        let text_w = WIDTH - 20 - 24 - 12 - 56 - 16;
                        draw_text(s, a(56, y + 6, text_w, 18), &name, INK, 14, false, false, d);
                        draw_text(
                            s,
                            a(56, y + 25, text_w, 16),
                            &parent,
                            HINT,
                            12,
                            false,
                            false,
                            d,
                        );
                        let bx = WIDTH - 20 - 38;
                        box_at(a(bx, y + 14, 38, 20), 6, HOVER_COLOR, 0);
                        draw_text(s, a(bx, y + 14, 38, 20), badge, SECONDARY, 11, false, false, d);
                    }
                    y += ROW_H;
                }
            }

            if self.calc.is_none() && self.items.is_empty() && self.file_items.is_empty() {
                let empty_msg = match &self.everything_status {
                    EverythingStatus::Empty => "未找到匹配的文件或应用",
                    EverythingStatus::Idle => "正在搜索应用与文件…",
                    _ => "未找到匹配的应用或功能",
                };
                draw_text(
                    s,
                    a(24, y, WIDTH - 48, ROW_H),
                    empty_msg,
                    HINT,
                    13,
                    false,
                    false,
                    d,
                );
            }

            let total_h = self.content_height();
            if total_h > VIEWPORT_MAX_H && vp_h > 0 {
                let track_h = vp_h - 12;
                let thumb_h = ((vp_h * track_h) / total_h).max(24);
                let max_s = (total_h - vp_h).max(1);
                let thumb_y = vp_top + 6 + ((track_h - thumb_h) * self.scroll) / max_s;
                box_at(a(WIDTH - 8, thumb_y, 4, thumb_h), 2, BORDER_COLOR, 0);
            }

            RestoreDC(s.dc, saved_dc);

            let footer_y = self.cur_h - FOOTER_H;
            form::fill(
                s.dc,
                &RECT {
                    left: 0,
                    top: px(footer_y, d),
                    right: cur_w,
                    bottom: cur_h,
                },
                HOVER_COLOR,
            );
            form::fill(
                s.dc,
                &RECT {
                    left: 0,
                    top: px(footer_y, d),
                    right: cur_w,
                    bottom: px(footer_y + 1, d),
                },
                DIVIDER_COLOR,
            );
            let (footer_text, footer_ink) = match &self.feedback {
                Some((msg, is_err, exp)) if Instant::now() < *exp => (
                    msg.as_str(),
                    if *is_err { 0xFFB4453A } else { TEAL },
                ),
                _ => match &self.everything_status {
                    EverythingStatus::NotRunning => ("未检测到 Everything 运行", HINT),
                    EverythingStatus::ElevationMismatch => {
                        ("Everything 权限不匹配（请用普通权限运行）", 0xFFB4453A)
                    }
                    EverythingStatus::Indexing => ("Everything 正在索引…", HINT),
                    EverythingStatus::TimeoutOrUnaccepted => ("Everything 响应超时/未受理", HINT),
                    _ if self.selected_file_path().is_some() => (
                        "Enter 打开 · Ctrl+Enter 打开目录 · Ctrl+C 复制文件 · 右键更多",
                        HINT,
                    ),
                    _ => (
                        "Enter 打开/复制 · ↑↓ 切换 · Esc 清空或收起 · Ctrl+C 复制",
                        HINT,
                    ),
                },
            };
            draw_text(
                s,
                a(16, footer_y + 1, WIDTH - 32, FOOTER_H - 1),
                footer_text,
                footer_ink,
                11,
                false,
                false,
                d,
            );
        }

        draw_window_border(s, cur_w, cur_h, d);
        if self.icons.pending() > 0 {
            SetTimer(hwnd, ICON_TIMER, 50, None);
        }
        BitBlt(dc, 0, 0, cur_w, cur_h, s.dc, 0, 0, SRCCOPY);
        Ok(())
    }
}

unsafe fn draw_row_icon(
    icons: &mut IconCache,
    s: &Surface,
    icon_area: Area,
    source: Option<IconSource<'_>>,
    fallback: &[Stroke],
    selected: bool,
    d: u32,
) {
    let icon_side = px(24, d);
    let cached = source.and_then(|src| icons.fetch(icon_cache::Key::from_source(src, icon_side, d)));
    if let Some(pixels) = cached {
        icon_cache::paint(
            s,
            Area {
                w: icon_side,
                h: icon_side,
                ..icon_area
            },
            pixels,
        );
    } else {
        icon(
            s,
            icon_area,
            d,
            fallback,
            if selected { TEAL } else { SECONDARY },
        );
    }
}

unsafe fn draw_window_border(s: &Surface, w: i32, h: i32, dpi: u32) {
    shape(
        s,
        Area { x: 0, y: 0, w, h },
        px(12, dpi),
        0,
        BORDER_COLOR,
        96,
    );
}

unsafe fn draw_text(
    s: &Surface,
    r: Area,
    label: &str,
    color: u32,
    size: i32,
    bold: bool,
    right_or_center: bool,
    dpi: u32,
) {
    if r.w <= 0 || r.h <= 0 || label.is_empty() {
        return;
    }
    let f = font(size, dpi, bold, false);
    let old = SelectObject(s.dc, f);
    SetBkMode(s.dc, TRANSPARENT as i32);
    SetTextColor(s.dc, colorref(color));
    let mut rc = RECT {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    };
    let flags = DT_SINGLELINE
        | DT_VCENTER
        | DT_NOPREFIX
        | DT_END_ELLIPSIS
        | if right_or_center {
            DT_RIGHT
        } else if r.w <= 80 && r.h <= 26 {
            DT_CENTER
        } else {
            DT_LEFT
        };
    let mut wide_text = wide(label);
    DrawTextW(s.dc, wide_text.as_mut_ptr(), -1, &mut rc, flags);
    SelectObject(s.dc, old);
    DeleteObject(f);
    GdiFlush();
    for y in r.y.max(0)..(r.y + r.h).min(s.h) {
        for x in r.x.max(0)..(r.x + r.w).min(s.w) {
            *s.bits.add(((y * s.w + x) * 4 + 3) as usize) = 255;
        }
    }
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let previous = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) {
        let ctx = ImmGetContext(hwnd);
        let composing =
            !ctx.is_null() && ImmGetCompositionStringW(ctx, GCS_COMPSTR, null_mut(), 0) > 0;
        if !ctx.is_null() {
            ImmReleaseContext(hwnd, ctx);
        }
        if !composing {
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            if matches!(w as u16, VK_UP | VK_DOWN | VK_RETURN | VK_ESCAPE) {
                PostMessageW(GetParent(hwnd), EDIT_KEY_MSG, w, isize::from(ctrl));
                return 0;
            }
            if ctrl && w == b'C' as usize {
                let mut start: u32 = 0;
                let mut end: u32 = 0;
                SendMessageW(
                    hwnd,
                    EM_GETSEL,
                    (&mut start as *mut u32) as usize,
                    (&mut end as *mut u32) as isize,
                );
                if start == end {
                    PostMessageW(GetParent(hwnd), EDIT_COPY_MSG, 0, 0);
                    return 0;
                }
            }
            if ctrl && w == b'A' as usize {
                SendMessageW(hwnd, EM_SETSEL, 0, -1);
                return 0;
            }
        }
    } else if msg == WM_CHAR && matches!(w as u16, 13 | 27) {
        let ctx = ImmGetContext(hwnd);
        let composing =
            !ctx.is_null() && ImmGetCompositionStringW(ctx, GCS_COMPSTR, null_mut(), 0) > 0;
        if !ctx.is_null() {
            ImmReleaseContext(hwnd, ctx);
        }
        if !composing {
            return 0;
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

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<View>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    if msg == WM_RBUTTONUP {
        let (menu_target, hit_slot) = {
            let Ok(mut view) = (*ptr).try_borrow_mut() else {
                return 0;
            };
            let (x, y) = shell::point(l);
            let Some(hit) = view.hit_test(x, y) else {
                return 0;
            };
            let Some((id, path)) = view.file_path_for_hit(hit) else {
                return 0;
            };
            let slot = match hit {
                Hit::Item(i) => usize::from(view.calc.is_some()) + i,
                Hit::File(i) => usize::from(view.calc.is_some()) + view.items.len() + i,
                _ => return 0,
            };
            view.selected = Some(slot);
            view.menu_open = true;
            InvalidateRect(hwnd, null(), 0);
            ((id, path), (x, y))
        };
        let mut pt = POINT {
            x: hit_slot.0,
            y: hit_slot.1,
        };
        ClientToScreen(hwnd, &mut pt);
        let choice = actions::show_context_menu(hwnd, pt);
        let Ok(mut view) = (*ptr).try_borrow_mut() else {
            return 0;
        };
        view.menu_open = false;
        if let Some(action) = choice {
            view.execute_file_action(hwnd, &menu_target.0, &menu_target.1, action);
        }
        if IsWindowVisible(hwnd) != 0 && GetForegroundWindow() == hwnd {
            SetFocus(view.edit);
        }
        PostMessageW(hwnd, CHECK_FOCUS, 0, 0);
        return 0;
    }

    let Ok(mut view) = (*ptr).try_borrow_mut() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    match msg {
        WM_ERASEBKGND => return 1,
        WM_CTLCOLOREDIT => {
            let dc = w as HDC;
            SetTextColor(dc, colorref(INK));
            SetBkColor(dc, colorref(BG_COLOR));
            return view.bg_brush as isize;
        }
        WM_COMMAND if w as u16 as i32 == EDIT_ID && (w >> 16) as u32 == EN_CHANGE => {
            let text = form::window_text(view.edit);
            if text != view.query {
                view.refresh_query(hwnd, text);
            }
        }
        EDIT_KEY_MSG => match w as u16 {
            VK_UP => {
                let count = view.total_selectables();
                if count > 0 {
                    let cur = view.selected.unwrap_or(0);
                    view.selected = Some(cur.saturating_sub(1));
                    view.ensure_selected_visible();
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            VK_DOWN => {
                let count = view.total_selectables();
                if count > 0 {
                    let cur = view.selected.unwrap_or(0);
                    view.selected = Some((cur + 1).min(count - 1));
                    view.ensure_selected_visible();
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            VK_RETURN => {
                view.activate_selected(hwnd, l != 0);
            }
            VK_ESCAPE => {
                if !view.query.is_empty() {
                    SetWindowTextW(view.edit, wide("").as_ptr());
                } else {
                    view.hide(hwnd);
                }
            }
            _ => {}
        },
        EDIT_COPY_MSG => {
            if view.calc.is_some() && view.selected == Some(0) {
                if let Some(val) = view.calc.as_ref().and_then(|c| c.value.clone()) {
                    view.start_copy(
                        hwnd,
                        monitor::write_text(&wide(&val)),
                        &format!("已复制结果 {val}"),
                    );
                }
            } else if let Some((_, path)) = view.selected_file_path() {
                view.start_copy(
                    hwnd,
                    actions::copy_file_drop(&path),
                    "已复制文件，可直接 Ctrl+V 发送",
                );
            }
        }
        WM_TIMER if w == EVERYTHING_TIMER => {
            KillTimer(hwnd, EVERYTHING_TIMER);
            let q = view.query.trim().to_string();
            if !q.is_empty() {
                view.everything.query(view.query_gen, q);
            }
        }
        EVERYTHING_MSG => {
            if let Some(reply) = view.everything.poll() {
                if reply.gen_id == view.query_gen {
                    match reply.status {
                        EverythingStatus::Results(items) => {
                            view.file_items = items;
                            view.everything_status = EverythingStatus::Idle;
                            let local_end = usize::from(view.calc.is_some()) + view.items.len();
                            // 异步回包绝不抢占用户已在「应用与功能」区选中的条目
                            if view.selected.is_none() && !view.file_items.is_empty() {
                                view.selected = Some(local_end);
                            }
                        }
                        other => {
                            view.file_items.clear();
                            view.everything_status = other;
                        }
                    }
                    let target_h = view.desired_height();
                    view.set_target_height(hwnd, target_h);
                    InvalidateRect(hwnd, null(), 0);
                }
            }
        }
        WM_MOUSEMOVE => {
            let (x, y) = shell::point(l);
            let hit = view.hit_test(x, y);
            if hit != view.hover {
                view.hover = hit;
                InvalidateRect(hwnd, null(), 0);
            }
            TrackMouseEvent(&mut TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            });
        }
        WM_MOUSELEAVE => {
            if view.hover.is_some() {
                view.hover = None;
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let (x, y) = shell::point(l);
            view.down = view.hit_test(x, y);
        }
        WM_LBUTTONUP => {
            let (x, y) = shell::point(l);
            let hit = view.hit_test(x, y);
            let down = view.down.take();
            ReleaseCapture();
            if let Some(hit) = hit.filter(|h| Some(*h) == down) {
                view.activate_hit(hwnd, hit);
            }
        }
        WM_CAPTURECHANGED => {
            view.down = None;
        }
        WM_MOUSEWHEEL => {
            let max_s = view.max_scroll();
            if max_s > 0 {
                view.wheel_rem += ((w >> 16) as u16 as i16) as i32;
                let steps = view.wheel_rem / 120;
                view.wheel_rem %= 120;
                if steps != 0 {
                    view.scroll = (view.scroll - steps * ROW_H).clamp(0, max_s);
                    InvalidateRect(hwnd, null(), 0);
                }
            }
        }
        WM_TIMER if w == FEEDBACK_TIMER => {
            KillTimer(hwnd, FEEDBACK_TIMER);
            if view.feedback.take().is_some() && IsWindowVisible(hwnd) != 0 {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_TIMER if w == COPY_TIMER => {
            if let Some(reply) = &view.copy_reply {
                if let Some(result) = monitor::poll_copy(reply) {
                    view.copy_reply = None;
                    KillTimer(hwnd, COPY_TIMER);
                    if let Err(err) = result {
                        view.show_feedback(hwnd, err, true);
                    }
                }
            } else {
                KillTimer(hwnd, COPY_TIMER);
            }
        }
        WM_TIMER if w == ICON_TIMER => {
            let changed = view.icons.poll();
            if view.icons.pending() == 0 {
                KillTimer(hwnd, ICON_TIMER);
            }
            if changed && IsWindowVisible(hwnd) != 0 {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_ACTIVATE if w as u16 == WA_INACTIVE as u16 => {
            if !view.menu_open {
                PostMessageW(hwnd, CHECK_FOCUS, 0, 0);
            }
        }
        CHECK_FOCUS => {
            if !view.menu_open {
                let fg = GetForegroundWindow();
                if fg != hwnd && fg != view.edit {
                    view.hide(hwnd);
                }
            }
        }
        WM_DPICHANGED => {
            let dpi = w as u16 as u32;
            if let Err(err) = view.update_dpi(dpi) {
                eprintln!("{err}");
            }
            let suggested = &*(l as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                suggested.left,
                suggested.top,
                px(WIDTH, dpi),
                px(view.cur_h, dpi),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            form::round(hwnd, dpi);
            let _ = view.form.sync(None);
            InvalidateRect(hwnd, null(), 0);
        }
        WM_WINDOWPOSCHANGED | WM_SHOWWINDOW | WM_SIZE => {
            if let Err(err) = view.form.sync((msg == WM_SHOWWINDOW).then_some(w != 0)) {
                eprintln!("{err}");
            }
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_PAINT => {
            let mut ps = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            if let Err(err) = view.draw(hwnd, dc) {
                eprintln!("{err}");
            }
            EndPaint(hwnd, &ps);
            return 0;
        }
        WM_CLOSE => {
            view.hide(hwnd);
            return 0;
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

impl Window {
    pub unsafe fn new(owner: HWND, config: &Config, app_index: Arc<AppIndex>) -> Result<Self> {
        shell::register(CLASS, Some(proc))?;
        let icons = IconCache::new("KeyMint search icons")?;
        let instance = GetModuleHandleW(null());
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT,
            wide(CLASS).as_ptr(),
            wide("灵键搜索").as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            WIDTH,
            BAR_H,
            owner,
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err("无法创建灵键搜索框。".into());
        }
        let everything = match EverythingClient::start(hwnd, EVERYTHING_MSG) {
            Ok(client) => client,
            Err(err) => {
                DestroyWindow(hwnd);
                return Err(err);
            }
        };
        let form = match Form::new(hwnd, BG_COLOR) {
            Ok(form) => form,
            Err(err) => {
                DestroyWindow(hwnd);
                return Err(err);
            }
        };
        let dpi = form.dpi;
        let edit = CreateWindowExW(
            0,
            wide("EDIT").as_ptr(),
            wide("").as_ptr(),
            WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32 | WS_TABSTOP,
            px(52, dpi),
            px(18, dpi),
            px(496, dpi),
            px(22, dpi),
            hwnd,
            EDIT_ID as isize as HMENU,
            instance,
            null(),
        );
        if edit.is_null() {
            DestroyWindow(hwnd);
            return Err("无法创建搜索输入框。".into());
        }
        let edit_font = font(16, dpi, false, false);
        SendMessageW(edit, WM_SETFONT, edit_font as usize, 1);
        SendMessageW(edit, EM_SETMARGINS, 3, 0);
        SendMessageW(edit, EM_SETLIMITTEXT, 256, 0);
        SendMessageW(
            edit,
            EM_SETCUEBANNER,
            1,
            wide("搜索应用、功能、文件，或输入算式").as_ptr() as isize,
        );
        let prev = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize);
        if prev == 0 {
            DeleteObject(edit_font);
            DestroyWindow(hwnd);
            return Err("无法注册搜索输入框键盘事件。".into());
        }
        SetWindowLongPtrW(edit, GWLP_USERDATA, prev);

        let bg_brush = CreateSolidBrush(colorref(BG_COLOR));
        if bg_brush.is_null() {
            DeleteObject(edit_font);
            DestroyWindow(hwnd);
            return Err("无法创建搜索框画刷。".into());
        }
        let frame = match Surface::new(px(WIDTH, dpi), px(MAX_H, dpi)) {
            Ok(surface) => surface,
            Err(err) => {
                DeleteObject(edit_font);
                DeleteObject(bg_brush);
                DestroyWindow(hwnd);
                return Err(err);
            }
        };
        let mut view = Box::new(RefCell::new(View {
            owner,
            form,
            edit,
            edit_font,
            bg_brush,
            frame,
            config: config.clone(),
            app_index,
            frecency: FrecencyStore::load(),
            icons,
            everything,
            everything_status: EverythingStatus::Idle,
            query_gen: 0,
            query: String::new(),
            calc: None,
            items: Vec::new(),
            file_items: Vec::new(),
            selected: None,
            hover: None,
            down: None,
            scroll: 0,
            wheel_rem: 0,
            cur_h: BAR_H,
            menu_open: false,
            copy_reply: None,
            feedback: None,
        }));
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&mut *view as *mut RefCell<View>).cast::<std::ffi::c_void>() as isize,
        );
        form::round(hwnd, dpi);
        Ok(Self { hwnd, view })
    }

    pub unsafe fn show(&self, anchor: HWND, config: &Config) -> Result<()> {
        if IsWindowVisible(self.hwnd) != 0 && GetForegroundWindow() == self.hwnd {
            self.hide();
            return Ok(());
        }
        let (work, _, dpi) = shell::monitor(MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST))?;
        let mut view = self.view.borrow_mut();
        view.config = config.clone();
        view.update_dpi(dpi)?;
        view.query_gen = view.query_gen.wrapping_add(1);
        view.query.clear();
        view.calc = None;
        view.items.clear();
        view.file_items.clear();
        view.everything_status = EverythingStatus::Idle;
        view.selected = None;
        view.hover = None;
        view.down = None;
        view.scroll = 0;
        view.feedback = None;
        view.cur_h = BAR_H;
        KillTimer(self.hwnd, FEEDBACK_TIMER);
        KillTimer(self.hwnd, EVERYTHING_TIMER);
        SetWindowTextW(view.edit, wide("").as_ptr());

        let shadow = px(shell::SHADOW_MARGIN, dpi);
        let w = px(WIDTH, dpi);
        let h = px(BAR_H, dpi);
        let max_h = px(MAX_H, dpi);
        let min_x = work.left + shadow;
        let max_x = (work.right - shadow - w).max(min_x);
        let x = (work.left + (work.right - work.left - w) / 2).clamp(min_x, max_x);
        let min_y = work.top + shadow;
        let max_y = (work.bottom - shadow - max_h).max(min_y);
        let y = (work.top + ((work.bottom - work.top - max_h) as f32 * 0.28).round() as i32)
            .clamp(min_y, max_y);

        let edit = view.edit;
        drop(view);
        SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
        form::round(self.hwnd, dpi);
        ShowWindow(self.hwnd, SW_SHOW);
        SetForegroundWindow(self.hwnd);
        SetFocus(edit);
        InvalidateRect(self.hwnd, null(), 0);
        Ok(())
    }

    pub unsafe fn hide(&self) {
        if let Ok(mut view) = self.view.try_borrow_mut() {
            view.hide(self.hwnd);
        } else {
            ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}
