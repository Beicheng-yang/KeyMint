//! 特殊进程粘贴表的 Win32 绘制、消息与编辑框隔离层。
//! 作者：yangyang

use super::{
    rules::{self, Action, Focus, Hit, Layout, MenuTarget, Rect},
    Settings, ERROR_TEXT, RULE_ADD_EDIT, RULE_RENAME_EDIT, RULES_TABLE,
};
use crate::{
    core::{
        config::PasteKey,
        gfx::{Area, Surface},
        win::*,
    },
    ui::{
        controls::*,
        form::{self, Form},
    },
};
use std::cell::Cell;
use windows_sys::Win32::UI::{
    Controls::{
        EM_GETSEL, EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETMARGINS, EM_SETSEL, WM_MOUSELEAVE,
    },
    Input::Ime::{ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_COMPSTR},
};

const CLASS_NAME: &str = "KeyMintPasteRulesTable";
const ADD_CUE: &str = "进程名（如 xshell.exe）";
const HEAD_BG: u32 = 0xFFF7FBFA;
const ROW_HOVER: u32 = 0xFFF7FBFA;
const LINE: u32 = 0xFFE7EFED;
const FIELD_BG: u32 = 0xFFF5F8F7;
const BORDER: u32 = 0xFFD9E4E1;
const SOFT: u32 = 0xFFEDF3F1;
const DANGER: u32 = 0xFFAD2929;
const DANGER_BG: u32 = 0xFFFBECEA;
const DANGER_BORDER: u32 = 0xFFD24B45;
const CHECK_BG: u32 = 0xFFE3F4F0;
const HOVER_BG: u32 = 0xFFE3F4F0;
const SELECTED_BG: u32 = 0xFFF1F8F7;
const TRACK: u32 = 0xFFEEF3F2;
const THUMB: u32 = 0xFFB9C8C5;
const NOTICE_BG: u32 = 0xFFFFF8EC;
const NOTICE_BORDER: u32 = 0xFFEEDFBE;
const ADD_BG: u32 = 0xFFFAFCFC;

const ADD_BIT: u32 = 1;
const RENAME_BIT: u32 = 2;

thread_local! {
    static COMPOSING: Cell<u32> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct ThumbDrag {
    start_y: i32,
    start_offset: usize,
    travel: i32,
}

pub(super) struct Rules {
    pub(crate) state: rules::State,
    table: Cell<HWND>,
    add: Cell<HWND>,
    rename: Cell<HWND>,
    drag: Cell<Option<ThumbDrag>>,
    menu_focus: Cell<HWND>,
    font: Cell<HFONT>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            state: rules::State::default(),
            table: Cell::new(null_mut()),
            add: Cell::new(null_mut()),
            rename: Cell::new(null_mut()),
            drag: Cell::new(None),
            menu_focus: Cell::new(null_mut()),
            font: Cell::new(null_mut()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusSlot {
    None,
    Table,
    Add,
    Rename,
}

#[derive(Clone, Copy)]
struct Handles {
    table: HWND,
    add: HWND,
    rename: HWND,
}

unsafe fn handles(s: &Settings) -> Handles {
    match s.rules.try_borrow() {
        Ok(rules) => Handles {
            table: rules.table.get(),
            add: rules.add.get(),
            rename: rules.rename.get(),
        },
        Err(_) => Handles {
            table: null_mut(),
            add: null_mut(),
            rename: null_mut(),
        },
    }
}

unsafe fn table_bound(s: &Settings, table: HWND) -> bool {
    if table.is_null() || IsWindow(table) == 0 {
        return false;
    }
    if !s.bound_to(GetParent(table)) {
        return false;
    }
    s.rules
        .try_borrow()
        .map(|rules| rules.table.get() == table)
        .unwrap_or(false)
}

unsafe fn child_ok(table: HWND, child: HWND) -> bool {
    !child.is_null() && IsWindow(child) != 0 && GetParent(child) == table
}

unsafe fn clear_pointer_state(s: &Settings, table: HWND) {
    if !table.is_null() && IsWindow(table) != 0 && GetCapture() == table {
        ReleaseCapture();
    }
    if let Ok(mut rules) = s.rules.try_borrow_mut() {
        rules.state.pressed = None;
        rules.drag.set(None);
    }
}

unsafe fn origin_in_parent(table: HWND) -> (i32, i32) {
    let parent = GetParent(table);
    let mut point = POINT { x: 0, y: 0 };
    MapWindowPoints(table, parent, &mut point, 1);
    (point.x, point.y)
}

unsafe fn layout_with(
    state: &rules::State,
    origin: (i32, i32),
    rows: &[rules::Rule],
) -> Layout {
    Layout::new(state.dpi, origin, rows, state)
}

unsafe fn hit_at(s: &Settings, table: HWND, x: i32, y: i32) -> Option<Hit> {
    if !table_bound(s, table) {
        return None;
    }
    let origin = origin_in_parent(table);
    let rules = s.rules.try_borrow().ok()?;
    let rows = rules::rows(&(*s.app).config, &rules.state.removed);
    let layout = layout_with(&rules.state, origin, &rows);
    rules::hit(&layout, x, y)
}

unsafe fn scroll_metrics(s: &Settings, table: HWND) -> Option<(usize, i32)> {
    if !table_bound(s, table) {
        return None;
    }
    let origin = origin_in_parent(table);
    let rules = s.rules.try_borrow().ok()?;
    let rows = rules::rows(&(*s.app).config, &rules.state.removed);
    let layout = layout_with(&rules.state, origin, &rows);
    let scroll = layout.scroll?;
    Some((rules.state.offset, scroll.track.h - scroll.thumb.h))
}

unsafe fn page_scroll_delta(s: &Settings, table: HWND, y: i32) -> i32 {
    if !table_bound(s, table) {
        return 0;
    }
    let origin = origin_in_parent(table);
    let Ok(rules) = s.rules.try_borrow() else {
        return 0;
    };
    let rows = rules::rows(&(*s.app).config, &rules.state.removed);
    let layout = layout_with(&rules.state, origin, &rows);
    let Some(scroll) = layout.scroll else {
        return 0;
    };
    if y < scroll.thumb.y {
        -(scroll.cap as i32)
    } else if y >= scroll.thumb.bottom() {
        scroll.cap as i32
    } else {
        0
    }
}

unsafe fn set_menu_focus(s: &Settings, focus: HWND) {
    if let Ok(rules) = s.rules.try_borrow() {
        rules.menu_focus.set(focus);
    }
}

unsafe fn clear_menu_focus_if_closed(s: &Settings) {
    if let Ok(rules) = s.rules.try_borrow() {
        if rules.state.menu.is_none() {
            rules.menu_focus.set(null_mut());
        }
    }
}

unsafe fn restore_menu_focus(s: &Settings) {
    let (saved, table) = match s.rules.try_borrow() {
        Ok(rules) => (rules.menu_focus.replace(null_mut()), rules.table.get()),
        Err(_) => return,
    };
    let target = if !saved.is_null()
        && IsWindow(saved) != 0
        && IsWindowVisible(saved) != 0
        && IsWindowEnabled(saved) != 0
    {
        saved
    } else if table_bound(s, table) {
        table
    } else {
        null_mut()
    };
    if !target.is_null() && IsWindow(target) != 0 {
        SetFocus(target);
    }
}

unsafe fn close_menu(s: &Settings, table: HWND, restore_focus: bool) {
    let had_menu = s
        .rules
        .try_borrow()
        .map(|rules| rules.state.menu.is_some())
        .unwrap_or(false);
    if had_menu && table_bound(s, table) {
        apply(s, table, Action::CloseMenu);
    }
    clear_pointer_state(s, table);
    let closed = if let Ok(mut rules) = s.rules.try_borrow_mut() {
        let closed = rules.state.menu.take().is_some();
        if !restore_focus {
            rules.menu_focus.set(null_mut());
        }
        closed
    } else {
        false
    };
    if closed && table_bound(s, table) {
        InvalidateRect(table, null(), 0);
    }
    if restore_focus && had_menu {
        restore_menu_focus(s);
    }
}

unsafe fn apply(s: &Settings, table: HWND, action: Action) {
    if !table_bound(s, table) {
        return;
    }
    let hwnd = GetParent(table);
    let Some(_guard) = s.enter_command() else {
        return;
    };
    if !table_bound(s, table) {
        return;
    }
    let old_config = (*s.app).config.clone();
    let mut next_config = old_config.clone();
    let mut next_state = match s.rules.try_borrow() {
        Ok(rules) => rules.state.clone(),
        Err(_) => return,
    };
    let had_menu = next_state.menu.is_some();
    let had_menu_focus = s
        .rules
        .try_borrow()
        .map(|rules| !rules.menu_focus.get().is_null())
        .unwrap_or(false);
    let previous_focus = GetFocus();
    match next_state.apply(&mut next_config, action) {
        Ok(effect) => {
            let config_changed = next_config != old_config;
            let reset_status = effect.reset_status;
            let menu_open = next_state.menu.is_some();
            let status = effect.status;
            let focus = effect.focus;
            let redraw = effect.redraw;
            let mut change_error = None;
            let mut applied = true;
            if config_changed {
                let expected = next_config.clone();
                if let Err(error) = s.change(|cfg| *cfg = next_config) {
                    applied = (*s.app).config == expected;
                    change_error = Some(error);
                }
            }
            if applied {
                if table_bound(s, table) {
                    if let Ok(mut rules) = s.rules.try_borrow_mut() {
                        rules.state = next_state;
                        if !had_menu && menu_open && !had_menu_focus {
                            rules.menu_focus.set(previous_focus);
                        }
                    }
                    sync(s, table, redraw);
                    if table_bound(s, table) {
                        if let Some(focus) = focus {
                            apply_focus(s, focus);
                        }
                    }
                    if s.bound_to(hwnd) {
                        if let Some(error) = change_error {
                            s.report(hwnd, &error, ERROR_TEXT);
                        } else if let Some((text, ok)) = status {
                            s.report(hwnd, &text, if ok { TEAL } else { ERROR_TEXT });
                        } else if reset_status {
                            s.report(hwnd, rules::DEFAULT_STATUS, INK);
                        }
                    }
                } else if let Some(error) = change_error {
                    if s.bound_to(hwnd) {
                        s.report(hwnd, &error, ERROR_TEXT);
                    }
                }
            } else {
                if table_bound(s, table) {
                    sync(s, table, false);
                }
                if let Some(error) = change_error {
                    if s.bound_to(hwnd) {
                        s.report(hwnd, &error, ERROR_TEXT);
                    }
                }
            }
        }
        Err(error) => {
            if next_config == old_config && table_bound(s, table) {
                if let Ok(mut rules) = s.rules.try_borrow_mut() {
                    rules.state = next_state;
                }
                sync(s, table, true);
            }
            if s.bound_to(hwnd) {
                s.report(hwnd, &error, ERROR_TEXT);
            }
        }
    }
}

unsafe fn apply_focus(s: &Settings, focus: Focus) {
    let h = handles(s);
    if !table_bound(s, h.table) {
        return;
    }
    let target = match focus {
        Focus::None => return,
        Focus::Table => h.table,
        Focus::AddInput => {
            if child_ok(h.table, h.add) && IsWindowVisible(h.add) != 0 {
                h.add
            } else {
                h.table
            }
        }
        Focus::RenameInput => {
            if child_ok(h.table, h.rename) && IsWindowVisible(h.rename) != 0 {
                h.rename
            } else {
                h.table
            }
        }
    };
    if !target.is_null() && IsWindow(target) != 0 {
        SetFocus(target);
    }
}

unsafe fn select_range(edit: HWND, (start, end): (usize, usize)) {
    let max = i32::MAX as usize;
    SendMessageW(
        edit,
        EM_SETSEL,
        start.min(max) as usize,
        end.min(max) as isize,
    );
}

unsafe fn edit_selection(edit: HWND) -> (usize, usize) {
    let (mut start, mut end) = (0u32, 0u32);
    SendMessageW(
        edit,
        EM_GETSEL,
        &mut start as *mut u32 as usize,
        &mut end as *mut u32 as isize,
    );
    (start as usize, end as usize)
}

unsafe fn sync(s: &Settings, table: HWND, redraw: bool) {
    if !table_bound(s, table) {
        return;
    }
    let (state, add, rename) = match s.rules.try_borrow() {
        Ok(rules) => (
            rules.state.clone(),
            rules.add.get(),
            rules.rename.get(),
        ),
        Err(_) => return,
    };
    if !table_bound(s, table) {
        return;
    }
    let origin = origin_in_parent(table);
    let rows = rules::rows(&(*s.app).config, &state.removed);
    let layout = Layout::new(state.dpi, origin, &rows, &state);
    if child_ok(table, add) {
        if state.expanded {
            if let Some(add_layout) = &layout.add {
                let was_visible = IsWindowVisible(add) != 0;
                let current = form::window_text(add);
                if !table_bound(s, table) {
                    return;
                }
                if !was_visible {
                    ShowWindow(add, SW_SHOWNA);
                }
                if !table_bound(s, table) || !child_ok(table, add) {
                    return;
                }
                let r = add_layout.input;
                SetWindowPos(
                    add,
                    null_mut(),
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                if !table_bound(s, table) || !child_ok(table, add) {
                    return;
                }
                let changed = current != state.add.draft;
                if changed {
                    SetWindowTextW(add, wide(&state.add.draft).as_ptr());
                    if !table_bound(s, table) || !child_ok(table, add) {
                        return;
                    }
                }
                if changed || !was_visible {
                    if table_bound(s, table) && child_ok(table, add) {
                        select_range(add, state.add.sel);
                    }
                }
            }
        } else if IsWindowVisible(add) != 0 {
            ShowWindow(add, SW_HIDE);
            if !table_bound(s, table) {
                return;
            }
            if GetFocus() == add && table_bound(s, table) {
                SetFocus(table);
            }
            if !table_bound(s, table) {
                return;
            }
        }
    }
    if table_bound(s, table) && child_ok(table, rename) {
        let editing = state.edit.as_ref();
        let row = editing.and_then(|edit| {
            layout
                .rows
                .iter()
                .find(|row| row.name == edit.name && !row.builtin)
        });
        if let (Some(edit), Some(row)) = (editing, row) {
            let was_visible = IsWindowVisible(rename) != 0;
            let current = form::window_text(rename);
            if !table_bound(s, table) {
                return;
            }
            if !was_visible {
                ShowWindow(rename, SW_SHOWNA);
            }
            if !table_bound(s, table) || !child_ok(table, rename) {
                return;
            }
            let r = row.edit_rect;
            SetWindowPos(
                rename,
                null_mut(),
                r.x,
                r.y,
                r.w,
                r.h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if !table_bound(s, table) || !child_ok(table, rename) {
                return;
            }
            let changed = current != edit.draft;
            if changed {
                SetWindowTextW(rename, wide(&edit.draft).as_ptr());
                if !table_bound(s, table) || !child_ok(table, rename) {
                    return;
                }
            }
            if changed || !was_visible {
                if table_bound(s, table) && child_ok(table, rename) {
                    select_range(rename, edit.sel);
                }
            }
        } else if editing.is_some() {
            let was_visible = IsWindowVisible(rename) != 0;
            if was_visible {
                let text = form::window_text(rename);
                let sel = edit_selection(rename);
                let focused = GetFocus() == rename;
                if !table_bound(s, table) {
                    return;
                }
                if let Ok(mut rules) = s.rules.try_borrow_mut() {
                    if let Some(edit) = rules.state.edit.as_mut() {
                        edit.draft = text;
                        edit.sel = sel;
                    }
                }
                if table_bound(s, table) && child_ok(table, rename) {
                    ShowWindow(rename, SW_HIDE);
                }
                if !table_bound(s, table) {
                    return;
                }
                if focused && table_bound(s, table) {
                    SetFocus(table);
                }
                if !table_bound(s, table) {
                    return;
                }
            }
        } else if IsWindowVisible(rename) != 0 {
            ShowWindow(rename, SW_HIDE);
            if !table_bound(s, table) {
                return;
            }
            if GetFocus() == rename && table_bound(s, table) {
                SetFocus(table);
            }
            if !table_bound(s, table) {
                return;
            }
        }
    }
    if redraw && table_bound(s, table) {
        InvalidateRect(table, null(), 0);
    }
}

unsafe fn register_class() -> Result<()> {
    let instance = GetModuleHandleW(null());
    let class = wide(CLASS_NAME);
    let wc = WNDCLASSW {
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        lpfnWndProc: Some(table_proc),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(format!(
            "无法注册特殊进程粘贴表窗口：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

unsafe fn create_edit(table: HWND, id: i32, cue: Option<&str>, dpi: u32) -> Result<HWND> {
    let edit = CreateWindowExW(
        0,
        wide("EDIT").as_ptr(),
        wide("").as_ptr(),
        (WS_CHILD | WS_TABSTOP | WS_BORDER) | ES_AUTOHSCROLL as u32,
        0,
        0,
        1,
        1,
        table,
        id as isize as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    if edit.is_null() {
        return Err(format!(
            "无法创建规则输入框：{}",
            std::io::Error::last_os_error()
        ));
    }
    let font = SendMessageW(table, WM_GETFONT, 0, 0);
    if font != 0 {
        SendMessageW(edit, WM_SETFONT, font as usize, 1);
    }
    SendMessageW(
        edit,
        EM_SETMARGINS,
        3,
        ((px(7, dpi) << 16) | px(7, dpi)) as isize,
    );
    SendMessageW(edit, EM_SETLIMITTEXT, 32767, 0);
    if let Some(cue) = cue {
        let cue = wide(cue);
        SendMessageW(edit, EM_SETCUEBANNER, 0, cue.as_ptr() as isize);
    }
    SetLastError(0);
    let previous = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize);
    if previous == 0 {
        let error = std::io::Error::last_os_error();
        DestroyWindow(edit);
        return Err(format!("无法初始化规则输入框：{error}"));
    }
    SetLastError(0);
    if SetWindowLongPtrW(edit, GWLP_USERDATA, previous) == 0 && GetLastError() != 0 {
        let error = std::io::Error::last_os_error();
        SetWindowLongPtrW(edit, GWLP_WNDPROC, previous);
        DestroyWindow(edit);
        return Err(format!("无法初始化规则输入框：{error}"));
    }
    Ok(edit)
}

pub(super) unsafe fn layout(s: &Settings, f: &Form) -> Result<()> {
    {
        let mut rules = s
            .rules
            .try_borrow_mut()
            .map_err(|_| "规则界面正忙。".to_owned())?;
        if rules.state.dpi != f.dpi {
            let mut config = (*s.app).config.clone();
            let mut state = rules.state.clone();
            state
                .apply(&mut config, Action::SetDpi(f.dpi))
                .map_err(|_| "无法切换规则界面缩放。".to_owned())?;
            rules.state = state;
        }
        let rows = rules::rows(&(*s.app).config, &rules.state.removed);
        let cap = rules::capacity(rules.state.expanded, !rules.state.removed.is_empty());
        rules.state.offset = rules.state.offset.min(rows.len().saturating_sub(cap));
    }
    let existing = s
        .rules
        .try_borrow()
        .map_err(|_| "规则界面正忙。".to_owned())?
        .table
        .get();
    if table_bound(s, existing) {
        sync(s, existing, true);
        return Ok(());
    }
    register_class()?;
    let parent = f.hwnd;
    let dpi = f.dpi;
    let table = CreateWindowExW(
        0,
        wide(CLASS_NAME).as_ptr(),
        wide("").as_ptr(),
        (WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_CLIPCHILDREN) as u32,
        px(192, dpi),
        px(243, dpi),
        px(504, dpi),
        px(212, dpi),
        parent,
        RULES_TABLE as isize as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    if table.is_null() {
        return Err(format!(
            "无法创建特殊进程粘贴表格：{}",
            std::io::Error::last_os_error()
        ));
    }
    let sample = GetDlgItem(parent, super::WINDOW_TITLE);
    if !sample.is_null() {
        let font = SendMessageW(sample, WM_GETFONT, 0, 0);
        if font != 0 {
            SendMessageW(table, WM_SETFONT, font as usize, 1);
        }
    }
    let add = match create_edit(table, RULE_ADD_EDIT, Some(ADD_CUE), dpi) {
        Ok(edit) => edit,
        Err(error) => {
            DestroyWindow(table);
            return Err(error);
        }
    };
    let rename = match create_edit(table, RULE_RENAME_EDIT, None, dpi) {
        Ok(edit) => edit,
        Err(error) => {
            DestroyWindow(table);
            return Err(error);
        }
    };
    if let Ok(rules) = s.rules.try_borrow_mut() {
        rules.table.set(table);
        rules.add.set(add);
        rules.rename.set(rename);
        rules.drag.set(None);
        rules.menu_focus.set(null_mut());
    }
    sync(s, table, true);
    Ok(())
}

pub(super) unsafe fn leave(s: &Settings) {
    let table = handles(s).table;
    clear_pointer_state(s, table);
    if let Ok(mut rules) = s.rules.try_borrow_mut() {
        rules.state.expanded = false;
        rules.state.offset = 0;
        rules.state.add = rules::AddState::default();
        rules.state.edit = None;
        rules.state.menu = None;
        rules.state.hover = None;
        rules.state.pressed = None;
        rules.state.cursor = None;
        rules.state.key_focus = None;
        rules.state.wheel = 0;
        rules.drag.set(None);
        rules.menu_focus.set(null_mut());
    }
}

pub(super) unsafe fn capture(s: &Settings) -> FocusSlot {
    let h = handles(s);
    let focus = GetFocus();
    let slot = if child_ok(h.table, h.add) && focus == h.add {
        FocusSlot::Add
    } else if child_ok(h.table, h.rename) && focus == h.rename {
        FocusSlot::Rename
    } else if !h.table.is_null() && focus == h.table {
        FocusSlot::Table
    } else {
        FocusSlot::None
    };
    let add_data = if child_ok(h.table, h.add) && IsWindowVisible(h.add) != 0 {
        Some((form::window_text(h.add), edit_selection(h.add)))
    } else {
        None
    };
    let rename_data = if child_ok(h.table, h.rename) && IsWindowVisible(h.rename) != 0 {
        Some((form::window_text(h.rename), edit_selection(h.rename)))
    } else {
        None
    };
    clear_pointer_state(s, h.table);
    if let Ok(mut rules) = s.rules.try_borrow_mut() {
        rules.state.menu = None;
        rules.state.hover = None;
        rules.state.wheel = 0;
        rules.menu_focus.set(null_mut());
        if let Some((text, sel)) = add_data {
            rules.state.add.draft = text;
            rules.state.add.sel = sel;
        }
        if let Some((text, sel)) = rename_data {
            if let Some(edit) = rules.state.edit.as_mut() {
                edit.draft = text;
                edit.sel = sel;
            }
        }
    }
    slot
}

pub(super) unsafe fn restore(s: &Settings, slot: FocusSlot) {
    let h = handles(s);
    if !table_bound(s, h.table) {
        return;
    }
    let target = match slot {
        FocusSlot::Add if child_ok(h.table, h.add) && IsWindowVisible(h.add) != 0 => h.add,
        FocusSlot::Rename if child_ok(h.table, h.rename) && IsWindowVisible(h.rename) != 0 => {
            h.rename
        }
        FocusSlot::None => return,
        _ => h.table,
    };
    if !target.is_null() && IsWindow(target) != 0 {
        SetFocus(target);
    }
}

pub(super) unsafe fn deactivate(s: &Settings) {
    let table = handles(s).table;
    if table_bound(s, table) {
        close_menu(s, table, false);
        return;
    }
    if let Ok(mut rules) = s.rules.try_borrow_mut() {
        rules.state.menu = None;
        rules.state.pressed = None;
        rules.state.hover = None;
        rules.drag.set(None);
        rules.menu_focus.set(null_mut());
    }
}

pub(super) unsafe fn escape_layer(s: &Settings, dialog: HWND) -> bool {
    let table = handles(s).table;
    let (has_layer, had_menu) = match s.rules.try_borrow() {
        Ok(rules) => (rules.state.has_escape_layer(), rules.state.menu.is_some()),
        Err(_) => return true,
    };
    if !has_layer {
        return false;
    }
    if table_bound(s, table) && GetParent(table) == dialog {
        key_apply(s, table, Action::Escape, had_menu);
        return true;
    }
    if let Ok(mut rules) = s.rules.try_borrow_mut() {
        if rules.state.menu.take().is_some() {
            // 菜单层已关闭。
        } else if rules.state.edit.take().is_some() {
            // 行内编辑已取消。
        } else {
            rules.state.expanded = false;
            rules.state.add = rules::AddState::default();
        }
        rules.state.key_focus = Some(rules::Target::AddToggle);
        rules.state.pressed = None;
        rules.drag.set(None);
        rules.menu_focus.set(null_mut());
    }
    true
}

pub(super) unsafe fn wheel(s: &Settings, w: WPARAM, l: LPARAM) -> bool {
    let table = handles(s).table;
    if !table_bound(s, table) {
        return false;
    }
    let x = (l & 0xffff) as u16 as i16 as i32;
    let y = ((l >> 16) & 0xffff) as u16 as i16 as i32;
    let mut point = POINT { x, y };
    ScreenToClient(table, &mut point);
    let origin = origin_in_parent(table);
    let (in_body, menu_open) = match s.rules.try_borrow() {
        Ok(rules) => {
            let rows = rules::rows(&(*s.app).config, &rules.state.removed);
            let layout = layout_with(&rules.state, origin, &rows);
            (
                layout.body.contains(point.x, point.y),
                rules.state.menu.is_some(),
            )
        }
        Err(_) => return false,
    };
    if menu_open {
        close_menu(s, table, false);
        return true;
    }
    if !in_body {
        return false;
    }
    let delta = ((w >> 16) as u16 as i16) as i32;
    apply(s, table, Action::Wheel { delta });
    true
}

unsafe fn tab_out(table: HWND, backwards: bool) {
    if table.is_null() || IsWindow(table) == 0 {
        return;
    }
    let dialog = GetParent(table);
    if dialog.is_null() || IsWindow(dialog) == 0 {
        return;
    }
    let target = GetNextDlgTabItem(dialog, table, backwards as i32);
    if !target.is_null() && target != table && IsWindow(target) != 0 {
        SetFocus(target);
    }
}

unsafe fn table_key_wanted(l: LPARAM) -> bool {
    if l == 0 {
        return false;
    }
    let input = &*(l as *const MSG);
    if !matches!(input.message, WM_KEYDOWN | WM_CHAR) {
        return false;
    }
    matches!(
        input.wParam as u16,
        VK_RETURN | VK_ESCAPE | VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT | VK_TAB
    )
}

unsafe fn edit_key_wanted(l: LPARAM) -> bool {
    if l == 0 {
        return false;
    }
    let input = &*(l as *const MSG);
    if !matches!(input.message, WM_KEYDOWN | WM_CHAR) {
        return false;
    }
    matches!(input.wParam as u16, VK_RETURN | VK_ESCAPE | VK_TAB)
}

unsafe fn key_apply(s: &Settings, table: HWND, action: Action, had_menu: bool) {
    apply(s, table, action);
    if had_menu {
        let open = s
            .rules
            .try_borrow()
            .map(|rules| rules.state.menu.is_some())
            .unwrap_or(false);
        if !open {
            restore_menu_focus(s);
            clear_pointer_state(s, table);
        }
    }
}

unsafe fn table_key_action(s: &Settings, table: HWND, key: u16) {
    if !table_bound(s, table) {
        return;
    }
    let (menu_open, has_layer) = s
        .rules
        .try_borrow()
        .map(|rules| (rules.state.menu.is_some(), rules.state.has_escape_layer()))
        .unwrap_or((false, false));
    match key {
        VK_RETURN => key_apply(s, table, Action::Enter, menu_open),
        VK_ESCAPE => {
            if has_layer {
                key_apply(s, table, Action::Escape, menu_open);
            } else {
                let dialog = GetParent(table);
                if !dialog.is_null() && IsWindow(dialog) != 0 {
                    PostMessageW(dialog, WM_COMMAND, IDCANCEL as usize, 0);
                }
            }
        }
        VK_UP | VK_LEFT => {
            if menu_open {
                apply(s, table, Action::MenuMove { delta: -1 });
            } else {
                apply(s, table, Action::FocusMove { delta: -1 });
            }
        }
        VK_DOWN | VK_RIGHT => {
            if menu_open {
                apply(s, table, Action::MenuMove { delta: 1 });
            } else {
                apply(s, table, Action::FocusMove { delta: 1 });
            }
        }
        VK_TAB => tab_out(table, GetKeyState(VK_SHIFT as i32) < 0),
        _ => {}
    }
}

unsafe fn edit_key_action(s: &Settings, table: HWND, edit_id: i32, key: u16) {
    let action = match (edit_id, key) {
        (RULE_ADD_EDIT, VK_RETURN) => Action::AddSubmit,
        (RULE_RENAME_EDIT, VK_RETURN) => Action::RenameCommit,
        (RULE_ADD_EDIT | RULE_RENAME_EDIT, VK_ESCAPE) => Action::Escape,
        _ => return,
    };
    apply(s, table, action);
}

fn edit_bit(id: i32) -> u32 {
    if id == RULE_ADD_EDIT {
        ADD_BIT
    } else {
        RENAME_BIT
    }
}

fn set_composing(bit: u32, on: bool) {
    COMPOSING.with(|slot| {
        let value = slot.get();
        slot.set(if on { value | bit } else { value & !bit });
    });
}

unsafe fn ime_composing(hwnd: HWND, bit: u32) -> bool {
    if COMPOSING.with(|slot| slot.get() & bit != 0) {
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
    let id = GetDlgCtrlID(hwnd);
    let bit = edit_bit(id);
    match msg {
        WM_IME_STARTCOMPOSITION => set_composing(bit, true),
        WM_IME_ENDCOMPOSITION | WM_KILLFOCUS => set_composing(bit, false),
        WM_NCDESTROY => {
            set_composing(bit, false);
            if previous != 0 {
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, previous);
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if previous == 0 {
                return DefWindowProcW(hwnd, msg, w, l);
            }
            return CallWindowProcW(
                std::mem::transmute::<isize, WNDPROC>(previous),
                hwnd,
                msg,
                w,
                l,
            );
        }
        _ => {}
    }
    if msg == WM_GETDLGCODE {
        let result = if previous != 0 {
            CallWindowProcW(
                std::mem::transmute::<isize, WNDPROC>(previous),
                hwnd,
                msg,
                w,
                l,
            )
        } else {
            DefWindowProcW(hwnd, msg, w, l)
        };
        if edit_key_wanted(l) {
            return result | DLGC_WANTMESSAGE as isize;
        }
        return result;
    }
    match msg {
        WM_KEYDOWN => {
            let key = w as u16;
            if key == VK_TAB && !ime_composing(hwnd, bit) {
                if l & (1 << 30) != 0 {
                    return 0;
                }
                tab_out(GetParent(hwnd), GetKeyState(VK_SHIFT as i32) < 0);
                return 0;
            }
            if matches!(key, VK_RETURN | VK_ESCAPE) && !ime_composing(hwnd, bit) {
                if l & (1 << 30) != 0 {
                    return 0;
                }
                let table = GetParent(hwnd);
                if let Some(s) = super::window_settings(GetParent(table)) {
                    edit_key_action(&s, table, id, key);
                }
                return 0;
            }
        }
        WM_CHAR => {
            let key = w as u16;
            if matches!(key, 9 | 13 | 27) && !ime_composing(hwnd, bit) {
                return 0;
            }
        }
        WM_MOUSEWHEEL => {
            let table = GetParent(hwnd);
            if let Some(s) = super::window_settings(GetParent(table)) {
                wheel(&s, w, l);
            }
            return 0;
        }
        _ => {}
    }
    if previous == 0 {
        DefWindowProcW(hwnd, msg, w, l)
    } else {
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(previous),
            hwnd,
            msg,
            w,
            l,
        )
    }
}

unsafe extern "system" fn table_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(settings) = super::window_settings(GetParent(hwnd)) else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    let s = settings.as_ref();
    match msg {
        WM_NCDESTROY => {
            if let Ok(mut rules) = s.rules.try_borrow_mut() {
                if rules.table.get() == hwnd {
                    rules.table.set(null_mut());
                    rules.add.set(null_mut());
                    rules.rename.set(null_mut());
                    rules.drag.set(None);
                    rules.menu_focus.set(null_mut());
                    rules.state.menu = None;
                    rules.state.hover = None;
                    rules.state.pressed = None;
                }
            }
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_ERASEBKGND => return 1,
        WM_SETFONT => {
            if let Ok(rules) = s.rules.try_borrow() {
                rules.font.set(w as HFONT);
            }
            return 0;
        }
        WM_GETFONT => {
            return s
                .rules
                .try_borrow()
                .map(|rules| rules.font.get() as isize)
                .unwrap_or(0);
        }
        WM_PAINT => {
            paint(s, hwnd);
            return 0;
        }
        WM_GETDLGCODE => {
            if table_key_wanted(l) {
                return DLGC_WANTMESSAGE as isize;
            }
            return 0;
        }
        WM_KEYDOWN => {
            let key = w as u16;
            if matches!(key, VK_RETURN | VK_ESCAPE) {
                if l & (1 << 30) != 0 {
                    return 0;
                }
                table_key_action(s, hwnd, key);
                return 0;
            }
            if matches!(key, VK_UP | VK_DOWN) {
                table_key_action(s, hwnd, key);
                return 0;
            }
            if matches!(key, VK_LEFT | VK_RIGHT | VK_TAB) {
                table_key_action(s, hwnd, key);
                return 0;
            }
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_CHAR => {
            if matches!(w as u16, 9 | 13 | 27) {
                return 0;
            }
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_MOUSEMOVE => {
            if !table_bound(s, hwnd) {
                return 0;
            }
            let point = shell_point(l);
            let drag = s.rules.try_borrow().ok().and_then(|rules| rules.drag.get());
            if let Some(drag) = drag {
                let dy = point.1 - drag.start_y;
                let changed = if let Ok(mut rules) = s.rules.try_borrow_mut() {
                    let rows = rules::rows(&(*s.app).config, &rules.state.removed);
                    let cap = rules::capacity(
                        rules.state.expanded,
                        !rules.state.removed.is_empty(),
                    );
                    let next = rules::drag_offset(
                        rows.len(),
                        cap,
                        drag.start_offset,
                        dy,
                        drag.travel,
                    );
                    if next != rules.state.offset {
                        rules.state.offset = next;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if changed {
                    sync(s, hwnd, true);
                }
                return 0;
            }
            let hit = hit_at(s, hwnd, point.0, point.1);
            let changed = if let Ok(mut rules) = s.rules.try_borrow_mut() {
                if rules.state.hover != hit {
                    rules.state.hover = hit;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if changed && table_bound(s, hwnd) {
                InvalidateRect(hwnd, null(), 0);
            }
            if table_bound(s, hwnd) {
                track_leave(hwnd);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            let changed = if let Ok(mut rules) = s.rules.try_borrow_mut() {
                rules.state.hover.take().is_some()
            } else {
                false
            };
            if changed && table_bound(s, hwnd) {
                InvalidateRect(hwnd, null(), 0);
            }
            return 0;
        }
        WM_LBUTTONDOWN => {
            if !table_bound(s, hwnd) {
                return 0;
            }
            let point = shell_point(l);
            let hit = hit_at(s, hwnd, point.0, point.1);
            let menu_open = s
                .rules
                .try_borrow()
                .map(|rules| rules.state.menu.is_some())
                .unwrap_or(false);
            if menu_open {
                match hit {
                    Some(Hit::MenuItem(index)) => {
                        clear_pointer_state(s, hwnd);
                        if let Ok(mut rules) = s.rules.try_borrow_mut() {
                            if let Some(menu) = rules.state.menu.as_mut() {
                                menu.highlight = index;
                            }
                            rules.state.press(Some(Hit::MenuItem(index)));
                        }
                        if table_bound(s, hwnd) {
                            SetCapture(hwnd);
                        }
                        if table_bound(s, hwnd) {
                            InvalidateRect(hwnd, null(), 0);
                        }
                    }
                    _ => {
                        close_menu(s, hwnd, false);
                        if table_bound(s, hwnd) {
                            SetFocus(hwnd);
                        }
                    }
                }
                return 0;
            }
            clear_pointer_state(s, hwnd);
            if !table_bound(s, hwnd) {
                return 0;
            }
            match hit {
                Some(Hit::ScrollThumb) => {
                    if let Some((start_offset, travel)) = scroll_metrics(s, hwnd) {
                        if let Ok(mut rules) = s.rules.try_borrow_mut() {
                            rules.state.press(Some(Hit::ScrollThumb));
                            rules.drag.set(Some(ThumbDrag {
                                start_y: point.1,
                                start_offset,
                                travel,
                            }));
                        }
                        if table_bound(s, hwnd) {
                            SetCapture(hwnd);
                        }
                    }
                    if table_bound(s, hwnd) {
                        SetFocus(hwnd);
                    }
                    if table_bound(s, hwnd) {
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                Some(Hit::ScrollTrack) => {
                    if let Ok(mut rules) = s.rules.try_borrow_mut() {
                        rules.state.press(Some(Hit::ScrollTrack));
                    }
                    if table_bound(s, hwnd) {
                        SetCapture(hwnd);
                    }
                    if table_bound(s, hwnd) {
                        SetFocus(hwnd);
                    }
                    if table_bound(s, hwnd) {
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                Some(hit) => {
                    if matches!(hit, Hit::KeyBox(_) | Hit::AddKey) {
                        set_menu_focus(s, GetFocus());
                    }
                    if let Ok(mut rules) = s.rules.try_borrow_mut() {
                        rules.state.press(Some(hit.clone()));
                        rules.state.hover = Some(hit);
                    }
                    if table_bound(s, hwnd) {
                        SetCapture(hwnd);
                    }
                    if table_bound(s, hwnd) {
                        SetFocus(hwnd);
                    }
                    if table_bound(s, hwnd) {
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                None => {
                    if table_bound(s, hwnd) {
                        SetFocus(hwnd);
                    }
                }
            }
            return 0;
        }
        WM_LBUTTONUP => {
            if !table_bound(s, hwnd) {
                clear_pointer_state(s, hwnd);
                return 0;
            }
            let point = shell_point(l);
            let hit = hit_at(s, hwnd, point.0, point.1);
            let (pressed, drag) = if let Ok(mut rules) = s.rules.try_borrow_mut() {
                (rules.state.release(hit.clone()), rules.drag.take())
            } else {
                (None, None)
            };
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            clear_pointer_state(s, hwnd);
            if !table_bound(s, hwnd) {
                clear_menu_focus_if_closed(s);
                return 0;
            }
            if drag.is_some() {
                clear_menu_focus_if_closed(s);
                return 0;
            }
            let Some(pressed) = pressed else {
                clear_menu_focus_if_closed(s);
                return 0;
            };
            if hit_at(s, hwnd, point.0, point.1) != Some(pressed.clone()) {
                clear_menu_focus_if_closed(s);
                return 0;
            }
            match pressed {
                Hit::MenuBlank => {}
                Hit::MenuItem(index) => {
                    apply(s, hwnd, Action::MenuChooseAt(index));
                    if table_bound(s, hwnd) {
                        let open = s
                            .rules
                            .try_borrow()
                            .map(|rules| rules.state.menu.is_some())
                            .unwrap_or(false);
                        if !open {
                            restore_menu_focus(s);
                        }
                    }
                }
                Hit::ScrollThumb => {}
                Hit::ScrollTrack => {
                    let delta = page_scroll_delta(s, hwnd, point.1);
                    if delta != 0 {
                        apply(s, hwnd, Action::Scroll { delta });
                    }
                }
                Hit::AddToggle => apply(s, hwnd, Action::ToggleAdd),
                Hit::ResetDefault | Hit::EmptyReset => {
                    apply(s, hwnd, Action::ResetDefaults)
                }
                Hit::RowName(name) => apply(s, hwnd, Action::BeginRename { name }),
                Hit::EditRule(name) => apply(s, hwnd, Action::BeginRename { name }),
                Hit::KeyBox(name) => apply(
                    s,
                    hwnd,
                    Action::OpenMenu {
                        target: MenuTarget::Row(name),
                    },
                ),
                Hit::AddKey => apply(
                    s,
                    hwnd,
                    Action::OpenMenu {
                        target: MenuTarget::Add,
                    },
                ),
                Hit::RestoreRule(name) => apply(s, hwnd, Action::Restore { name }),
                Hit::DeleteRule(name) => apply(s, hwnd, Action::Delete { name }),
                Hit::SaveRename(_) => apply(s, hwnd, Action::RenameCommit),
                Hit::CancelRename(_) => apply(s, hwnd, Action::RenameCancel),
                Hit::AddSubmit => apply(s, hwnd, Action::AddSubmit),
                Hit::AddCancel => apply(s, hwnd, Action::AddCancel),
                Hit::HiddenRestore => apply(s, hwnd, Action::RestoreBuiltins),
            }
            clear_menu_focus_if_closed(s);
            return 0;
        }
        WM_CAPTURECHANGED => {
            let changed = if let Ok(rules) = s.rules.try_borrow() {
                rules.drag.get().is_some() || rules.state.pressed.is_some()
            } else {
                false
            };
            clear_pointer_state(s, hwnd);
            if changed && table_bound(s, hwnd) {
                InvalidateRect(hwnd, null(), 0);
            }
            clear_menu_focus_if_closed(s);
            return 0;
        }
        WM_CANCELMODE => {
            clear_pointer_state(s, hwnd);
            let changed = if let Ok(mut rules) = s.rules.try_borrow_mut() {
                let menu = rules.state.menu.take().is_some();
                rules.menu_focus.set(null_mut());
                menu
            } else {
                false
            };
            if changed && table_bound(s, hwnd) {
                InvalidateRect(hwnd, null(), 0);
            }
            return 0;
        }
        WM_MOUSEWHEEL => {
            wheel(s, w, l);
            return 0;
        }
        WM_SETFOCUS => {
            InvalidateRect(hwnd, null(), 0);
            return 0;
        }
        WM_KILLFOCUS => {
            close_menu(s, hwnd, false);
            if table_bound(s, hwnd) {
                InvalidateRect(hwnd, null(), 0);
            }
            return 0;
        }
        WM_COMMAND => {
            if (w >> 16) as u32 == EN_CHANGE {
                let id = w as u16 as i32;
                if id == RULE_ADD_EDIT || id == RULE_RENAME_EDIT {
                    let child = l as HWND;
                    if child.is_null() || GetParent(child) != hwnd {
                        return 0;
                    }
                    let text = form::window_text(child);
                    let action = if id == RULE_ADD_EDIT {
                        Action::AddInput(text)
                    } else {
                        Action::RenameInput(text)
                    };
                    apply(s, hwnd, action);
                }
            }
            return 0;
        }
        WM_CTLCOLOREDIT => {
            let dc = w as HDC;
            SetTextColor(dc, colorref(INK));
            SetBkColor(dc, colorref(WHITE));
            return GetStockObject(WHITE_BRUSH) as isize;
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn shell_point(l: LPARAM) -> (i32, i32) {
    let x = (l & 0xffff) as u16 as i16 as i32;
    let y = ((l >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

unsafe fn track_leave(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    TrackMouseEvent(&mut track);
}

fn to_area(r: Rect) -> Area {
    Area {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
    }
}

fn to_rect(r: Rect) -> RECT {
    RECT {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    }
}

fn target_rect(layout: &Layout, target: &rules::Target) -> Option<Rect> {
    match target {
        rules::Target::AddToggle => Some(layout.add_button),
        rules::Target::ResetDefault => Some(layout.reset_button),
        rules::Target::EmptyReset => layout.empty.as_ref().map(|empty| empty.button),
        rules::Target::HiddenRestore => layout.hidden.as_ref().map(|hidden| hidden.restore),
        rules::Target::AddKey => layout.add.as_ref().map(|add| add.key),
        rules::Target::AddSubmit => layout.add.as_ref().map(|add| add.submit),
        rules::Target::AddCancel => layout.add.as_ref().map(|add| add.cancel),
        rules::Target::AddInput => layout.add.as_ref().map(|add| add.input),
        rules::Target::RenameEdit(name) => layout
            .rows
            .iter()
            .find(|row| &row.name == name)
            .map(|row| row.edit_rect),
        rules::Target::KeyBox(name) => layout
            .rows
            .iter()
            .find(|row| &row.name == name)
            .map(|row| row.key_rect),
        rules::Target::EditRule(name) => layout.rows.iter().find_map(|row| {
            (&row.name == name).then(|| match &row.ops {
                rules::OpsLayout::EditDelete { edit, .. } => Some(*edit),
                _ => None,
            })?
        }),
        rules::Target::RestoreRule(name) => layout.rows.iter().find_map(|row| {
            (&row.name == name).then(|| match &row.ops {
                rules::OpsLayout::RestoreDelete { restore, .. } => Some(*restore),
                _ => None,
            })?
        }),
        rules::Target::SaveRename(name) => layout.rows.iter().find_map(|row| {
            (&row.name == name).then(|| match &row.ops {
                rules::OpsLayout::SaveCancel { save, .. } => Some(*save),
                _ => None,
            })?
        }),
        rules::Target::CancelRename(name) => layout.rows.iter().find_map(|row| {
            (&row.name == name).then(|| match &row.ops {
                rules::OpsLayout::SaveCancel { cancel, .. } => Some(*cancel),
                _ => None,
            })?
        }),
        rules::Target::DeleteRule(name) => layout.rows.iter().find_map(|row| {
            (&row.name == name).then(|| match &row.ops {
                rules::OpsLayout::Delete { delete }
                | rules::OpsLayout::EditDelete { delete, .. }
                | rules::OpsLayout::RestoreDelete { delete, .. } => Some(*delete),
                rules::OpsLayout::SaveCancel { .. } => None,
            })?
        }),
    }
}

enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

unsafe fn draw_button(
    surface: &Surface,
    r: Rect,
    label: &str,
    dpi: u32,
    kind: ButtonKind,
    hover: bool,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let (fill, border, ink) = match kind {
        ButtonKind::Primary => (
            if hover { TEAL_HOVER } else { TEAL },
            0,
            WHITE,
        ),
        ButtonKind::Danger => {
            if hover {
                (DANGER_BG, DANGER_BORDER, DANGER)
            } else {
                (SOFT, BORDER, SECONDARY)
            }
        }
        ButtonKind::Secondary => {
            if hover {
                (HOVER_BG, TEAL, TEAL)
            } else {
                (SOFT, BORDER, SECONDARY)
            }
        }
    };
    shape(surface, to_area(r), px(8, dpi), fill, border, dpi);
    text(surface, to_area(r), label, ink, 12, false, true, dpi);
}

unsafe fn draw_tag(surface: &Surface, r: Rect, label: &str, dpi: u32, custom: bool) {
    if custom {
        shape(surface, to_area(r), r.h / 2, CHECK_BG, 0, dpi);
        text(surface, to_area(r), label, TEAL, 10, false, true, dpi);
    } else {
        shape(surface, to_area(r), r.h / 2, 0xFFEEF3F2, 0, dpi);
        text(surface, to_area(r), label, HINT, 10, false, true, dpi);
    }
}

unsafe fn draw_select(
    surface: &Surface,
    r: Rect,
    label: &str,
    dpi: u32,
    hover: bool,
    open: bool,
) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    shape(
        surface,
        to_area(r),
        px(8, dpi),
        if hover || open { WHITE } else { FIELD_BG },
        if open || hover { TEAL } else { BORDER },
        dpi,
    );
    let pad = px(10, dpi);
    let text_rect = Rect {
        x: r.x + pad,
        y: r.y,
        w: r.w - pad * 2 - px(14, dpi),
        h: r.h,
    };
    text(surface, to_area(text_rect), label, INK, 12, false, false, dpi);
    let arrow = Rect {
        x: r.right() - px(18, dpi),
        y: r.y,
        w: px(12, dpi),
        h: r.h,
    };
    text(surface, to_area(arrow), "▾", if open { TEAL } else { SECONDARY }, 10, false, true, dpi);
}

unsafe fn ellipsize(
    surface: &Surface,
    label: &str,
    width: i32,
    dpi: u32,
    size: i32,
) -> String {
    if width <= 0 {
        return String::new();
    }
    let f = font(size, dpi, false, false);
    let old = SelectObject(surface.dc, f);
    let fits = |candidate: &str| {
        let units: Vec<u16> = candidate.encode_utf16().collect();
        let mut extent: SIZE = zeroed();
        GetTextExtentPoint32W(
            surface.dc,
            units.as_ptr(),
            units.len() as i32,
            &mut extent,
        );
        extent.cx <= width
    };
    let result = if fits(label) {
        label.to_owned()
    } else {
        let chars: Vec<char> = label.chars().collect();
        let mut low = 0usize;
        let mut high = chars.len();
        while low < high {
            let mid = (low + high + 1) / 2;
            let mut candidate: String = chars[..mid].iter().collect();
            candidate.push('…');
            if fits(&candidate) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let mut candidate: String = chars[..low].iter().collect();
        candidate.push('…');
        candidate
    };
    SelectObject(surface.dc, old);
    DeleteObject(f);
    result
}

unsafe fn paint(s: &Settings, table: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let target = BeginPaint(table, &mut ps);
    let mut client: RECT = zeroed();
    GetClientRect(table, &mut client);
    let (w, h) = (client.right, client.bottom);
    if w > 0 && h > 0 {
        if let Ok(surface) = Surface::new(w, h) {
            let dpi = s
                .rules
                .try_borrow()
                .map(|rules| rules.state.dpi)
                .unwrap_or(96);
            let parent = GetParent(table);
            if !s.rules_card_background(parent, table, &surface, dpi, 3) {
                form::fill(surface.dc, &client, WHITE);
            }
            let origin = origin_in_parent(table);
            if let Ok(rules) = s.rules.try_borrow() {
                let state = &rules.state;
                let rows = rules::rows(&(*s.app).config, &state.removed);
                let layout = layout_with(state, origin, &rows);
                draw(&surface, &layout, state, &rows, GetFocus() == table);
            }
            BitBlt(target, 0, 0, w, h, surface.dc, 0, 0, SRCCOPY);
        }
    }
    EndPaint(table, &ps);
}

unsafe fn draw(
    surface: &Surface,
    layout: &Layout,
    state: &rules::State,
    rows: &[rules::Rule],
    table_focused: bool,
) {
    let dpi = layout.dpi;
    shape(
        surface,
        to_area(layout.header_bg),
        px(8, dpi),
        HEAD_BG,
        0,
        dpi,
    );
    form::fill(surface.dc, &to_rect(layout.header_line), LINE);
    form::fill(surface.dc, &to_rect(layout.body_line), LINE);
    text(
        surface,
        to_area(layout.title),
        "特殊进程粘贴",
        INK,
        13,
        true,
        false,
        dpi,
    );
    let summary = rules::summary(rows);
    text(
        surface,
        to_area(layout.stats),
        &summary,
        SECONDARY,
        11,
        false,
        false,
        dpi,
    );
    let add_label = if state.expanded {
        rules::COLLAPSE_LABEL
    } else {
        rules::ADD_LABEL
    };
    draw_button(
        surface,
        layout.add_button,
        add_label,
        dpi,
        if state.expanded {
            ButtonKind::Secondary
        } else {
            ButtonKind::Primary
        },
        matches!(state.hover, Some(Hit::AddToggle)),
    );
    draw_button(
        surface,
        layout.reset_button,
        "恢复默认",
        dpi,
        ButtonKind::Secondary,
        matches!(state.hover, Some(Hit::ResetDefault)),
    );
    text(surface, to_area(layout.col_name), "进程名", HINT, 11, false, false, dpi);
    text(surface, to_area(layout.col_key), "粘贴方式", HINT, 11, false, false, dpi);
    text(surface, to_area(layout.col_ops), "操作", HINT, 11, false, false, dpi);

    for row in &layout.rows {
        if row.selected && !row.hovered {
            form::fill(surface.dc, &to_rect(row.rect), SELECTED_BG);
        }
        if row.hovered {
            form::fill(surface.dc, &to_rect(row.rect), ROW_HOVER);
        }
        let line = Rect {
            x: row.rect.x,
            y: row.rect.bottom() - 1,
            w: row.rect.w,
            h: 1,
        };
        form::fill(surface.dc, &to_rect(line), LINE);
        if !row.editing {
            let name = ellipsize(surface, &row.name, row.name_rect.w, dpi, 12);
            text(
                surface,
                to_area(row.name_rect),
                &name,
                INK,
                12,
                false,
                false,
                dpi,
            );
            draw_tag(
                surface,
                row.tag_rect,
                if row.custom { "自定义" } else { "内置" },
                dpi,
                row.custom,
            );
        }
        if let Some(rule) = rows.get(row.index) {
            let key_label = rule.key.label();
            let open = matches!(
                &state.menu,
                Some(menu) if matches!(&menu.target, MenuTarget::Row(name) if name == &row.name)
            );
            draw_select(
                surface,
                row.key_rect,
                key_label,
                dpi,
                matches!(&state.hover, Some(Hit::KeyBox(name)) if name == &row.name),
                open,
            );
        }
        match &row.ops {
            rules::OpsLayout::Delete { delete } => draw_button(
                surface,
                *delete,
                "删除",
                dpi,
                ButtonKind::Danger,
                matches!(&state.hover, Some(Hit::DeleteRule(name)) if name == &row.name),
            ),
            rules::OpsLayout::EditDelete { edit, delete } => {
                draw_button(
                    surface,
                    *edit,
                    "编辑",
                    dpi,
                    ButtonKind::Secondary,
                    matches!(&state.hover, Some(Hit::EditRule(name)) if name == &row.name),
                );
                draw_button(
                    surface,
                    *delete,
                    "删除",
                    dpi,
                    ButtonKind::Danger,
                    matches!(&state.hover, Some(Hit::DeleteRule(name)) if name == &row.name),
                );
            }
            rules::OpsLayout::RestoreDelete { restore, delete } => {
                draw_button(
                    surface,
                    *restore,
                    "恢复",
                    dpi,
                    ButtonKind::Secondary,
                    matches!(&state.hover, Some(Hit::RestoreRule(name)) if name == &row.name),
                );
                draw_button(
                    surface,
                    *delete,
                    "删除",
                    dpi,
                    ButtonKind::Danger,
                    matches!(&state.hover, Some(Hit::DeleteRule(name)) if name == &row.name),
                );
            }
            rules::OpsLayout::SaveCancel { save, cancel } => {
                draw_button(
                    surface,
                    *save,
                    "保存",
                    dpi,
                    ButtonKind::Primary,
                    matches!(&state.hover, Some(Hit::SaveRename(name)) if name == &row.name),
                );
                draw_button(
                    surface,
                    *cancel,
                    "取消",
                    dpi,
                    ButtonKind::Secondary,
                    matches!(&state.hover, Some(Hit::CancelRename(name)) if name == &row.name),
                );
            }
        }
    }

    if let Some(empty) = &layout.empty {
        text(
            surface,
            to_area(empty.line1),
            "暂无特殊进程粘贴规则",
            INK,
            13,
            true,
            true,
            dpi,
        );
        text(
            surface,
            to_area(empty.line2),
            "未列入表格的程序默认使用 Ctrl+V 粘贴。",
            HINT,
            11,
            false,
            true,
            dpi,
        );
        draw_button(
            surface,
            empty.button,
            "恢复默认规则",
            dpi,
            ButtonKind::Secondary,
            matches!(state.hover, Some(Hit::EmptyReset)),
        );
    }

    if let Some(hidden) = &layout.hidden {
        shape(
            surface,
            to_area(hidden.rect),
            px(8, dpi),
            NOTICE_BG,
            NOTICE_BORDER,
            dpi,
        );
        let names = hidden.names.join("、");
        let message = format!("已移除：{names}（默认使用 Ctrl+V 粘贴）");
        let clipped = ellipsize(surface, &message, hidden.text.w - px(8, dpi), dpi, 11);
        text(
            surface,
            to_area(hidden.text),
            &clipped,
            SECONDARY,
            11,
            false,
            false,
            dpi,
        );
        draw_button(
            surface,
            hidden.restore,
            "恢复内置",
            dpi,
            ButtonKind::Secondary,
            matches!(state.hover, Some(Hit::HiddenRestore)),
        );
    }

    if let Some(add) = &layout.add {
        shape(
            surface,
            to_area(add.rect),
            px(8, dpi),
            ADD_BG,
            0,
            dpi,
        );
        let key_label = state.add.key.label();
        let open = matches!(
            &state.menu,
            Some(menu) if matches!(menu.target, MenuTarget::Add)
        );
        draw_select(
            surface,
            add.key,
            key_label,
            dpi,
            matches!(state.hover, Some(Hit::AddKey)),
            open,
        );
        draw_button(
            surface,
            add.submit,
            "添加",
            dpi,
            ButtonKind::Primary,
            matches!(state.hover, Some(Hit::AddSubmit)),
        );
        draw_button(
            surface,
            add.cancel,
            "取消",
            dpi,
            ButtonKind::Secondary,
            matches!(state.hover, Some(Hit::AddCancel)),
        );
        if let Some((message, error)) = &state.add.message {
            let clipped = ellipsize(surface, message, add.message.w, dpi, 11);
            text(
                surface,
                to_area(add.message),
                &clipped,
                if *error { ERROR_TEXT } else { TEAL },
                11,
                false,
                false,
                dpi,
            );
        }
    }

    if table_focused && state.menu.is_none() {
        if let Some(target) = &state.key_focus {
            if let Some(mut rect) = target_rect(layout, target) {
                if matches!(target, rules::Target::AddInput | rules::Target::RenameEdit(_)) {
                    let inset = px(2, dpi);
                    rect.x -= inset;
                    rect.y -= inset;
                    rect.w += 2 * inset;
                    rect.h += 2 * inset;
                }
                shape(surface, to_area(rect), px(8, dpi), 0, TEAL, dpi);
            }
        }
    }

    if let Some(scroll) = &layout.scroll {
        shape(surface, to_area(scroll.track), px(3, dpi), TRACK, 0, dpi);
        let thumb_hover = matches!(state.hover, Some(Hit::ScrollThumb))
            || matches!(state.pressed, Some(Hit::ScrollThumb));
        shape(
            surface,
            to_area(scroll.thumb),
            px(3, dpi),
            if thumb_hover { TEAL_HOVER } else { THUMB },
            0,
            dpi,
        );
    }

    if let Some(menu) = &layout.menu {
        shadow(surface, to_area(menu.rect), px(8, dpi), dpi, &CARD_SHADOW);
        shape(
            surface,
            to_area(menu.rect),
            px(8, dpi),
            WHITE,
            BORDER,
            dpi,
        );
        for (index, item) in menu.items.iter().enumerate() {
            if index == menu.highlight {
                shape(
                    surface,
                    to_area(Rect {
                        x: item.x + px(4, dpi),
                        y: item.y + px(2, dpi),
                        w: item.w - px(8, dpi),
                        h: item.h - px(4, dpi),
                    }),
                    px(6, dpi),
                    HOVER_BG,
                    0,
                    dpi,
                );
            }
            let key = PasteKey::ALL[index];
            let label = key.label();
            let text_rect = Rect {
                x: item.x + px(12, dpi),
                y: item.y,
                w: item.w - px(36, dpi),
                h: item.h,
            };
            text(
                surface,
                to_area(text_rect),
                label,
                INK,
                12,
                false,
                false,
                dpi,
            );
            if key == menu.current {
                let size = px(16, dpi);
                let check = Rect {
                    x: item.right() - size - px(10, dpi),
                    y: item.y + (item.h - size) / 2,
                    w: size,
                    h: size,
                };
                icon(surface, to_area(check), dpi, CHECK_ICON, TEAL);
            }
        }
    }
}
