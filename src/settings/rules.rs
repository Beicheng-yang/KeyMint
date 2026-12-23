//! 特殊进程粘贴规则的纯逻辑层：行排序、布局命中、状态流转与名称校验。
//! 作者：yangyang

use crate::core::config::{self, Config, PasteKey};
use std::collections::BTreeSet;

pub const DEFAULT_STATUS: &str = "未列入表格的程序默认使用 Ctrl+V 粘贴。";
pub const ADD_LABEL: &str = "新增";
pub const COLLAPSE_LABEL: &str = "收起新增";

pub fn default_status_visible(existing: &str, error: bool) -> bool {
    existing.is_empty() || !error
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
}

pub fn px(value: i32, dpi: u32) -> i32 {
    (value as f64 * dpi as f64 / 96.).round() as i32
}

/// 与 `mica_teal::rect` 一致按端点缩放，减少分数 DPI 下的累计误差。
pub fn scaled(dpi: u32, x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect {
        x: px(x, dpi),
        y: px(y, dpi),
        w: px(x + w, dpi) - px(x, dpi),
        h: px(y + h, dpi) - px(y, dpi),
    }
}

fn local(dpi: u32, origin: (i32, i32), x: i32, y: i32, w: i32, h: i32) -> Rect {
    let r = scaled(dpi, x, y, w, h);
    Rect {
        x: r.x - origin.0,
        y: r.y - origin.1,
        ..r
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub key: PasteKey,
    pub builtin: bool,
    pub default_key: Option<PasteKey>,
    pub explicit: bool,
    pub custom: bool,
    pub overridden: bool,
}

pub fn rows(config: &Config, removed: &BTreeSet<String>) -> Vec<Rule> {
    let mut names: Vec<String> = config
        .paste_rules
        .keys()
        .cloned()
        .chain(PasteKey::DEFAULTS.into_iter().map(|(name, _)| name.to_owned()))
        .filter(|name| !removed.contains(name))
        .collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let default_key = Config::builtin_paste_key(&name);
            let builtin = default_key.is_some();
            let key = config.paste_key(&name);
            let overridden = default_key.is_some_and(|default| key != default);
            Rule {
                explicit: config.paste_rules.contains_key(&name),
                custom: !builtin || overridden,
                name,
                key,
                builtin,
                default_key,
                overridden,
            }
        })
        .collect()
}

pub fn summary(rows: &[Rule]) -> String {
    let custom = rows.iter().filter(|rule| rule.custom).count();
    if custom > 0 {
        format!("共 {} 条 · {custom} 条自定义", rows.len())
    } else {
        format!("共 {} 条", rows.len())
    }
}

pub fn normalize_name(value: &str) -> Result<String, String> {
    config::process_name(value)
}

pub fn new_name(value: &str) -> Result<String, String> {
    let name = config::process_name(value)?;
    if name.contains('#') {
        return Err("进程名不能包含 #。".into());
    }
    Ok(name)
}

pub fn capacity(expanded: bool, hidden: bool) -> usize {
    (5 - 2 * i32::from(expanded) - i32::from(hidden)).max(0) as usize
}

fn capacity_of(state: &State) -> usize {
    capacity(state.expanded, !state.removed.is_empty())
}

fn clamp_offset(offset: usize, total: usize, cap: usize) -> usize {
    offset.min(total.saturating_sub(cap))
}

fn reveal_offset(offset: usize, total: usize, cap: usize, index: usize) -> usize {
    if total == 0 || cap == 0 || index >= total {
        return clamp_offset(offset, total, cap);
    }
    let max = total.saturating_sub(cap);
    let mut next = offset.min(max);
    if index < next {
        next = index;
    } else if index >= next + cap {
        next = index + 1 - cap;
    }
    next.min(max)
}

pub fn drag_offset(len: usize, cap: usize, start: usize, dy: i32, travel: i32) -> usize {
    let max = len.saturating_sub(cap);
    if max == 0 || travel <= 0 {
        return start.min(max);
    }
    let delta = (dy as f64 * max as f64 / travel as f64).round() as i32;
    start
        .saturating_add_signed(delta as isize)
        .min(max)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    Add,
    Row(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddState {
    pub draft: String,
    pub key: PasteKey,
    pub message: Option<(String, bool)>,
    pub sel: (usize, usize),
}

impl Default for AddState {
    fn default() -> Self {
        Self {
            draft: String::new(),
            key: PasteKey::ShiftInsert,
            message: None,
            sel: (0, 0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditState {
    pub name: String,
    pub draft: String,
    pub message: Option<(String, bool)>,
    pub sel: (usize, usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuState {
    pub target: MenuTarget,
    pub highlight: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub dpi: u32,
    pub removed: BTreeSet<String>,
    pub expanded: bool,
    pub offset: usize,
    pub add: AddState,
    pub edit: Option<EditState>,
    pub menu: Option<MenuState>,
    pub hover: Option<Hit>,
    pub pressed: Option<Hit>,
    pub cursor: Option<String>,
    pub key_focus: Option<Target>,
    pub wheel: i32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            dpi: 96,
            removed: BTreeSet::new(),
            expanded: false,
            offset: 0,
            add: AddState::default(),
            edit: None,
            menu: None,
            hover: None,
            pressed: None,
            cursor: None,
            key_focus: None,
            wheel: 0,
        }
    }
}

impl State {
    pub fn wheel(&mut self, delta: i32, total: usize, cap: usize) -> bool {
        self.wheel += delta;
        let steps = self.wheel / 120;
        self.wheel %= 120;
        let old = self.offset;
        let max = total.saturating_sub(cap);
        // Windows 滚轮向上为正，对应列表向上滚动。
        self.offset = self
            .offset
            .saturating_add_signed(-(steps as isize))
            .min(max);
        old != self.offset
    }

    pub fn press(&mut self, hit: Option<Hit>) {
        self.pressed = hit;
    }

    pub fn release(&mut self, hit: Option<Hit>) -> Option<Hit> {
        let pressed = self.pressed.take();
        pressed.filter(|pressed| Some(pressed) == hit.as_ref())
    }

    pub fn has_escape_layer(&self) -> bool {
        self.menu.is_some() || self.edit.is_some() || self.expanded
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    AddToggle,
    ResetDefault,
    RowName(String),
    EditRule(String),
    KeyBox(String),
    RestoreRule(String),
    DeleteRule(String),
    SaveRename(String),
    CancelRename(String),
    AddKey,
    AddSubmit,
    AddCancel,
    MenuItem(usize),
    MenuBlank,
    HiddenRestore,
    EmptyReset,
    ScrollThumb,
    ScrollTrack,
}

fn hit_rule_name(hit: &Hit) -> Option<&str> {
    match hit {
        Hit::RowName(name)
        | Hit::EditRule(name)
        | Hit::KeyBox(name)
        | Hit::RestoreRule(name)
        | Hit::DeleteRule(name)
        | Hit::SaveRename(name)
        | Hit::CancelRename(name) => Some(name),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpsLayout {
    Delete { delete: Rect },
    EditDelete { edit: Rect, delete: Rect },
    RestoreDelete { restore: Rect, delete: Rect },
    SaveCancel { save: Rect, cancel: Rect },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowLayout {
    pub index: usize,
    pub name: String,
    pub builtin: bool,
    pub custom: bool,
    pub overridden: bool,
    pub editing: bool,
    pub hovered: bool,
    pub selected: bool,
    pub rect: Rect,
    pub name_rect: Rect,
    pub tag_rect: Rect,
    pub edit_rect: Rect,
    pub key_rect: Rect,
    pub ops: OpsLayout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HiddenLayout {
    pub rect: Rect,
    pub text: Rect,
    pub restore: Rect,
    pub names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddLayout {
    pub rect: Rect,
    pub input: Rect,
    pub key: Rect,
    pub submit: Rect,
    pub cancel: Rect,
    pub message: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmptyLayout {
    pub rect: Rect,
    pub line1: Rect,
    pub line2: Rect,
    pub button: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuLayout {
    pub rect: Rect,
    pub items: [Rect; 3],
    pub target: MenuTarget,
    pub current: PasteKey,
    pub highlight: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrollLayout {
    pub track: Rect,
    pub thumb: Rect,
    pub len: usize,
    pub cap: usize,
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub dpi: u32,
    pub origin: (i32, i32),
    pub card: Rect,
    pub header_bg: Rect,
    pub title: Rect,
    pub stats: Rect,
    pub add_button: Rect,
    pub reset_button: Rect,
    pub col_name: Rect,
    pub col_key: Rect,
    pub col_ops: Rect,
    pub header_line: Rect,
    pub body_line: Rect,
    pub body: Rect,
    pub viewport: Rect,
    pub capacity: usize,
    pub total: usize,
    pub custom_count: usize,
    pub total_custom: bool,
    pub rows: Vec<RowLayout>,
    pub hidden: Option<HiddenLayout>,
    pub add: Option<AddLayout>,
    pub empty: Option<EmptyLayout>,
    pub menu: Option<MenuLayout>,
    pub scroll: Option<ScrollLayout>,
}

impl Layout {
    pub fn new(dpi: u32, origin: (i32, i32), rules: &[Rule], state: &State) -> Self {
        let hidden_flag = !state.removed.is_empty();
        let cap = capacity(state.expanded, hidden_flag);
        let total = rules.len();
        let offset = clamp_offset(state.offset, total, cap);
        let mut visible = Vec::new();
        for slot in 0..cap {
            let index = offset + slot;
            let Some(rule) = rules.get(index) else {
                break;
            };
            let t = 301 + slot as i32 * 30;
            let editing = state.edit.as_ref().is_some_and(|edit| edit.name == rule.name)
                && !rule.builtin;
            let hovered = state.menu.is_none()
                && state
                    .hover
                    .as_ref()
                    .and_then(hit_rule_name)
                    .is_some_and(|name| name == rule.name);
            let ops = if editing {
                OpsLayout::SaveCancel {
                    save: local(dpi, origin, 574, t + 3, 52, 24),
                    cancel: local(dpi, origin, 628, t + 3, 52, 24),
                }
            } else if rule.builtin && rule.overridden {
                OpsLayout::RestoreDelete {
                    restore: local(dpi, origin, 574, t + 3, 52, 24),
                    delete: local(dpi, origin, 628, t + 3, 52, 24),
                }
            } else if !rule.builtin {
                OpsLayout::EditDelete {
                    edit: local(dpi, origin, 574, t + 3, 52, 24),
                    delete: local(dpi, origin, 628, t + 3, 52, 24),
                }
            } else {
                OpsLayout::Delete {
                    delete: local(dpi, origin, 628, t + 3, 52, 24),
                }
            };
            visible.push(RowLayout {
                index,
                name: rule.name.clone(),
                builtin: rule.builtin,
                custom: rule.custom,
                overridden: rule.overridden,
                editing,
                hovered,
                selected: state.cursor.as_deref() == Some(rule.name.as_str()),
                rect: local(dpi, origin, 200, t, 480, 30),
                name_rect: local(dpi, origin, 208, t + 3, 133, 24),
                tag_rect: local(dpi, origin, 348, t + 6, 44, 18),
                edit_rect: local(dpi, origin, 208, t + 3, 184, 24),
                key_rect: local(dpi, origin, 402, t + 2, 152, 26),
                ops,
            });
        }

        let hidden = hidden_flag.then(|| {
            let y = 421 - 60 * i32::from(state.expanded);
            HiddenLayout {
                rect: local(dpi, origin, 200, y, 480, 30),
                text: local(dpi, origin, 208, y, 376, 30),
                restore: local(dpi, origin, 592, y + 3, 88, 24),
                names: state.removed.iter().cloned().collect(),
            }
        });

        let add = state.expanded.then(|| AddLayout {
            rect: local(dpi, origin, 200, 391, 480, 60),
            input: local(dpi, origin, 208, 395, 184, 28),
            key: local(dpi, origin, 402, 395, 152, 28),
            submit: local(dpi, origin, 564, 395, 56, 28),
            cancel: local(dpi, origin, 626, 395, 54, 28),
            message: local(dpi, origin, 208, 425, 472, 22),
        });

        let empty = (total == 0).then(|| {
            let area_h = cap as i32 * 30;
            let top = 301 + (area_h - 60).max(0) / 2;
            EmptyLayout {
                rect: local(dpi, origin, 208, 301, 472, area_h),
                line1: local(dpi, origin, 208, top, 472, 18),
                line2: local(dpi, origin, 208, top + 18, 472, 18),
                button: local(dpi, origin, 392, top + 36, 104, 24),
            }
        });

        let menu = state.menu.as_ref().and_then(|menu| {
            let (anchor_top, anchor_bottom, prefer_up, current) = match &menu.target {
                MenuTarget::Add => (395, 423, true, state.add.key),
                MenuTarget::Row(name) => {
                    let index = rules.iter().position(|rule| &rule.name == name)?;
                    if index < offset || index >= offset + cap {
                        return None;
                    }
                    let slot = (index - offset) as i32;
                    let t = 301 + 30 * slot;
                    let rule = &rules[index];
                    (t + 2, t + 28, false, rule.key)
                }
            };
            let gap = 2;
            let height = 94;
            let below = anchor_bottom + gap;
            let mut y = if prefer_up || below > 359 {
                anchor_top - gap - height
            } else {
                below
            };
            y = y.clamp(245, 359);
            let items = [0, 1, 2].map(|index| {
                local(dpi, origin, 402, y + 5 + 28 * index as i32, 152, 28)
            });
            Some(MenuLayout {
                rect: local(dpi, origin, 402, y, 152, height),
                items,
                target: menu.target.clone(),
                current,
                highlight: menu.highlight.min(2),
            })
        });

        let scroll = if total > cap && cap > 0 {
            let track_h = cap as i32 * 30;
            let thumb_h = ((track_h * cap as i32) / total as i32)
                .max(24)
                .min(track_h);
            let max_offset = total - cap;
            let travel = track_h - thumb_h;
            let thumb_y = 301
                + if max_offset == 0 {
                    0
                } else {
                    (travel as i64 * offset as i64 / max_offset as i64) as i32
                };
            Some(ScrollLayout {
                track: local(dpi, origin, 684, 301, 6, track_h),
                thumb: local(dpi, origin, 684, thumb_y, 6, thumb_h),
                len: total,
                cap,
                offset,
            })
        } else {
            None
        };

        let custom_count = rules.iter().filter(|rule| rule.custom).count();
        Layout {
            dpi,
            origin,
            card: local(dpi, origin, 192, 243, 504, 212),
            header_bg: local(dpi, origin, 200, 247, 480, 54),
            title: local(dpi, origin, 208, 248, 90, 24),
            stats: local(dpi, origin, 302, 248, 192, 24),
            add_button: local(dpi, origin, 500, 248, 96, 24),
            reset_button: local(dpi, origin, 602, 248, 78, 24),
            col_name: local(dpi, origin, 208, 277, 184, 24),
            col_key: local(dpi, origin, 402, 277, 152, 24),
            col_ops: local(dpi, origin, 564, 277, 116, 24),
            header_line: local(dpi, origin, 208, 277, 472, 1),
            body_line: local(dpi, origin, 200, 301, 480, 1),
            body: local(dpi, origin, 200, 301, 490, 150),
            viewport: local(dpi, origin, 200, 301, 480, cap as i32 * 30),
            capacity: cap,
            total,
            custom_count,
            total_custom: custom_count > 0,
            rows: visible,
            hidden,
            add,
            empty,
            menu,
            scroll,
        }
    }
}

pub fn hit(layout: &Layout, x: i32, y: i32) -> Option<Hit> {
    if let Some(menu) = &layout.menu {
        if menu.rect.contains(x, y) {
            for (index, item) in menu.items.iter().enumerate() {
                if item.contains(x, y) {
                    return Some(Hit::MenuItem(index));
                }
            }
            return Some(Hit::MenuBlank);
        }
    }
    if layout.add_button.contains(x, y) {
        return Some(Hit::AddToggle);
    }
    if layout.reset_button.contains(x, y) {
        return Some(Hit::ResetDefault);
    }
    for row in &layout.rows {
        match &row.ops {
            OpsLayout::Delete { delete } => {
                if delete.contains(x, y) {
                    return Some(Hit::DeleteRule(row.name.clone()));
                }
            }
            OpsLayout::EditDelete { edit, delete } => {
                if edit.contains(x, y) {
                    return Some(Hit::EditRule(row.name.clone()));
                }
                if delete.contains(x, y) {
                    return Some(Hit::DeleteRule(row.name.clone()));
                }
            }
            OpsLayout::RestoreDelete { restore, delete } => {
                if restore.contains(x, y) {
                    return Some(Hit::RestoreRule(row.name.clone()));
                }
                if delete.contains(x, y) {
                    return Some(Hit::DeleteRule(row.name.clone()));
                }
            }
            OpsLayout::SaveCancel { save, cancel } => {
                if save.contains(x, y) {
                    return Some(Hit::SaveRename(row.name.clone()));
                }
                if cancel.contains(x, y) {
                    return Some(Hit::CancelRename(row.name.clone()));
                }
            }
        }
        if row.key_rect.contains(x, y) {
            return Some(Hit::KeyBox(row.name.clone()));
        }
        if !row.editing && !row.builtin && row.name_rect.contains(x, y) {
            return Some(Hit::RowName(row.name.clone()));
        }
    }
    if let Some(hidden) = &layout.hidden {
        if hidden.restore.contains(x, y) {
            return Some(Hit::HiddenRestore);
        }
    }
    if let Some(add) = &layout.add {
        if add.key.contains(x, y) {
            return Some(Hit::AddKey);
        }
        if add.submit.contains(x, y) {
            return Some(Hit::AddSubmit);
        }
        if add.cancel.contains(x, y) {
            return Some(Hit::AddCancel);
        }
    }
    if let Some(empty) = &layout.empty {
        if empty.button.contains(x, y) {
            return Some(Hit::EmptyReset);
        }
    }
    if let Some(scroll) = &layout.scroll {
        if scroll.thumb.contains(x, y) {
            return Some(Hit::ScrollThumb);
        }
        if scroll.track.contains(x, y) {
            return Some(Hit::ScrollTrack);
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    ToggleAdd,
    AddInput(String),
    AddKey(PasteKey),
    AddSubmit,
    AddCancel,
    SelectKey { name: String, key: PasteKey },
    Delete { name: String },
    Restore { name: String },
    RestoreBuiltins,
    ResetDefaults,
    BeginRename { name: String },
    RenameInput(String),
    RenameCommit,
    RenameCancel,
    OpenMenu { target: MenuTarget },
    CloseMenu,
    MenuMove { delta: i32 },
    MenuChoose,
    MenuChooseAt(usize),
    Scroll { delta: i32 },
    Wheel { delta: i32 },
    FocusMove { delta: i32 },
    Enter,
    Escape,
    SetDpi(u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Focus {
    #[default]
    None,
    Table,
    AddInput,
    RenameInput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    AddToggle,
    ResetDefault,
    RenameEdit(String),
    AddInput,
    KeyBox(String),
    EditRule(String),
    RestoreRule(String),
    DeleteRule(String),
    SaveRename(String),
    CancelRename(String),
    HiddenRestore,
    EmptyReset,
    AddKey,
    AddSubmit,
    AddCancel,
}

fn target_row(target: &Target) -> Option<&str> {
    match target {
        Target::RenameEdit(name)
        | Target::KeyBox(name)
        | Target::EditRule(name)
        | Target::RestoreRule(name)
        | Target::DeleteRule(name)
        | Target::SaveRename(name)
        | Target::CancelRename(name) => Some(name),
        _ => None,
    }
}

pub fn keyboard_targets(config: &Config, state: &State) -> Vec<Target> {
    let mut targets = vec![Target::AddToggle, Target::ResetDefault];
    let rules = rows(config, &state.removed);
    if rules.is_empty() {
        targets.push(Target::EmptyReset);
    }
    for rule in &rules {
        let editing = state
            .edit
            .as_ref()
            .is_some_and(|edit| edit.name == rule.name)
            && !rule.builtin;
        if editing {
            targets.push(Target::RenameEdit(rule.name.clone()));
        }
        targets.push(Target::KeyBox(rule.name.clone()));
        if editing {
            targets.push(Target::SaveRename(rule.name.clone()));
            targets.push(Target::CancelRename(rule.name.clone()));
        } else if !rule.builtin {
            targets.push(Target::EditRule(rule.name.clone()));
            targets.push(Target::DeleteRule(rule.name.clone()));
        } else if rule.overridden {
            targets.push(Target::RestoreRule(rule.name.clone()));
            targets.push(Target::DeleteRule(rule.name.clone()));
        } else {
            targets.push(Target::DeleteRule(rule.name.clone()));
        }
    }
    if !state.removed.is_empty() {
        targets.push(Target::HiddenRestore);
    }
    if state.expanded {
        targets.push(Target::AddInput);
        targets.push(Target::AddKey);
        targets.push(Target::AddSubmit);
        targets.push(Target::AddCancel);
    }
    targets
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effect {
    pub status: Option<(String, bool)>,
    pub focus: Option<Focus>,
    pub redraw: bool,
    pub config_changed: bool,
    pub reset_status: bool,
}

impl Effect {
    fn redraw() -> Self {
        Self {
            redraw: true,
            ..Self::default()
        }
    }

    fn status(mut self, text: &str, ok: bool) -> Self {
        self.status = Some((text.to_owned(), ok));
        self
    }

    fn focus(mut self, focus: Focus) -> Self {
        self.focus = Some(focus);
        self
    }
}

impl State {
    pub fn apply(&mut self, config: &mut Config, action: Action) -> Result<Effect, String> {
        match action {
            Action::ToggleAdd => {
                if self.expanded {
                    return self.apply(config, Action::AddCancel);
                }
                self.expanded = true;
                self.menu = None;
                self.add.message = None;
                let rows = rows(config, &self.removed);
                self.offset = clamp_offset(self.offset, rows.len(), capacity_of(self));
                Ok(Effect::redraw().focus(Focus::AddInput))
            }
            Action::AddInput(text) => {
                if self.add.draft != text {
                    let had_error = self.add.message.take().is_some();
                    self.add.draft = text;
                    Ok(Effect {
                        reset_status: had_error,
                        ..Effect::redraw()
                    })
                } else {
                    Ok(Effect::default())
                }
            }
            Action::AddKey(key) => {
                if self.add.key != key {
                    self.add.key = key;
                }
                self.menu = None;
                Ok(Effect::redraw())
            }
            Action::AddSubmit => self.add_submit(config),
            Action::AddCancel => {
                if !self.expanded && self.add.draft.is_empty() && self.add.message.is_none() {
                    return Ok(Effect::default());
                }
                self.expanded = false;
                self.add = AddState::default();
                self.key_focus = Some(Target::AddToggle);
                self.menu = None;
                let rows = rows(config, &self.removed);
                self.offset = clamp_offset(self.offset, rows.len(), capacity_of(self));
                Ok(Effect::redraw().focus(Focus::Table))
            }
            Action::SelectKey { name, key } => {
                self.menu = None;
                self.select_key(config, &name, key)
            }
            Action::Delete { name } => self.delete(config, &name),
            Action::Restore { name } => self.restore(config, &name),
            Action::RestoreBuiltins => {
                config.restore_builtin_paste_rules();
                self.removed.clear();
                self.menu = None;
                self.key_focus = Some(Target::ResetDefault);
                let rows = rows(config, &self.removed);
                self.offset = clamp_offset(self.offset, rows.len(), capacity_of(self));
                Ok(Effect::redraw().status("已恢复内置规则。", true))
            }
            Action::ResetDefaults => {
                config.clear_paste_rules();
                self.removed.clear();
                self.expanded = false;
                self.offset = 0;
                self.add = AddState::default();
                self.edit = None;
                self.menu = None;
                self.cursor = None;
                self.key_focus = None;
                self.hover = None;
                self.pressed = None;
                self.wheel = 0;
                Ok(Effect::redraw()
                    .focus(Focus::Table)
                    .status("已恢复默认规则。", true))
            }
            Action::BeginRename { name } => {
                let rules = rows(config, &self.removed);
                let Some(rule) = rules.iter().find(|rule| rule.name == name) else {
                    return Ok(Effect::default());
                };
                if rule.builtin {
                    return Ok(Effect::default());
                }
                let len = name.encode_utf16().count();
                self.edit = Some(EditState {
                    name: name.clone(),
                    draft: name.clone(),
                    message: None,
                    sel: (0, len),
                });
                self.menu = None;
                self.cursor = Some(name.clone());
                self.key_focus = Some(Target::SaveRename(name));
                Ok(Effect::redraw().focus(Focus::RenameInput))
            }
            Action::RenameInput(text) => {
                if let Some(edit) = self.edit.as_mut() {
                    if edit.draft != text {
                        let had_error = edit.message.take().is_some();
                        edit.draft = text;
                        return Ok(Effect {
                            reset_status: had_error,
                            ..Effect::redraw()
                        });
                    }
                }
                Ok(Effect::default())
            }
            Action::RenameCommit => self.rename_commit(config),
            Action::RenameCancel => {
                if let Some(edit) = self.edit.take() {
                    self.key_focus = Some(Target::EditRule(edit.name));
                    self.menu = None;
                    Ok(Effect::redraw().focus(Focus::Table))
                } else {
                    Ok(Effect::default())
                }
            }
            Action::OpenMenu { target } => {
                let rules = rows(config, &self.removed);
                let current = match &target {
                    MenuTarget::Add if self.expanded => self.add.key,
                    MenuTarget::Add => return Ok(Effect::default()),
                    MenuTarget::Row(name) => match rules.iter().find(|rule| &rule.name == name) {
                        Some(rule) => rule.key,
                        None => return Ok(Effect::default()),
                    },
                };
                let highlight = PasteKey::ALL
                    .iter()
                    .position(|&key| key == current)
                    .unwrap_or(0);
                self.menu = Some(MenuState { target, highlight });
                self.pressed = None;
                Ok(Effect::redraw().focus(Focus::Table))
            }
            Action::CloseMenu => {
                if self.menu.take().is_some() {
                    self.pressed = None;
                    Ok(Effect::redraw())
                } else {
                    Ok(Effect::default())
                }
            }
            Action::MenuMove { delta } => {
                if let Some(menu) = self.menu.as_mut() {
                    let len = PasteKey::ALL.len() as i32;
                    menu.highlight = (menu.highlight as i32 + delta).rem_euclid(len) as usize;
                    Ok(Effect::redraw())
                } else {
                    Ok(Effect::default())
                }
            }
            Action::MenuChoose => {
                let Some(menu) = self.menu.as_ref() else {
                    return Ok(Effect::default());
                };
                let index = menu.highlight;
                self.apply(config, Action::MenuChooseAt(index))
            }
            Action::MenuChooseAt(index) => {
                let Some(menu) = self.menu.take() else {
                    return Ok(Effect::default());
                };
                let key = PasteKey::ALL[index % PasteKey::ALL.len()];
                match menu.target {
                    MenuTarget::Add => self.apply(config, Action::AddKey(key)),
                    MenuTarget::Row(name) => {
                        self.apply(config, Action::SelectKey { name, key })
                    }
                }
            }
            Action::Scroll { delta } => {
                let rows = rows(config, &self.removed);
                let max = rows.len().saturating_sub(capacity_of(self));
                let old = self.offset;
                self.offset = self
                    .offset
                    .saturating_add_signed(delta as isize)
                    .min(max);
                if old != self.offset {
                    Ok(Effect::redraw())
                } else {
                    Ok(Effect::default())
                }
            }
            Action::Wheel { delta } => {
                let rules = rows(config, &self.removed);
                if self.wheel(delta, rules.len(), capacity_of(self)) {
                    Ok(Effect::redraw())
                } else {
                    Ok(Effect::default())
                }
            }
            Action::FocusMove { delta } => {
                let targets = keyboard_targets(config, self);
                let current = self
                    .key_focus
                    .as_ref()
                    .and_then(|focus| targets.iter().position(|target| target == focus));
                let next = match current {
                    Some(index) => {
                        (index as i32 + delta).rem_euclid(targets.len() as i32) as usize
                    }
                    None if delta < 0 => targets.len() - 1,
                    None => 0,
                };
                self.key_focus = Some(targets[next].clone());
                if let Some(name) = target_row(&targets[next]) {
                    self.reveal_row(config, name);
                    self.cursor = Some(name.to_owned());
                } else {
                    self.cursor = None;
                }
                Ok(Effect::redraw())
            }
            Action::Enter => {
                if self.menu.is_some() {
                    return self.apply(config, Action::MenuChoose);
                }
                let targets = keyboard_targets(config, self);
                if let Some(target) = self
                    .key_focus
                    .clone()
                    .filter(|focus| targets.contains(focus))
                {
                    if let Some(name) = target_row(&target) {
                        let revealed = self.reveal_row(config, name);
                        if revealed && !matches!(target, Target::RenameEdit(_)) {
                            // The mouse may have scrolled a keyboard target out of sight.
                            return Ok(Effect::redraw());
                        }
                    }
                    let action = match target {
                        Target::AddToggle => Action::ToggleAdd,
                        Target::ResetDefault | Target::EmptyReset => Action::ResetDefaults,
                        Target::RenameEdit(_) => {
                            return Ok(Effect::redraw().focus(Focus::RenameInput));
                        }
                        Target::AddInput => return Ok(Effect::redraw().focus(Focus::AddInput)),
                        Target::KeyBox(name) => Action::OpenMenu {
                            target: MenuTarget::Row(name),
                        },
                        Target::EditRule(name) => Action::BeginRename { name },
                        Target::RestoreRule(name) => Action::Restore { name },
                        Target::DeleteRule(name) => Action::Delete { name },
                        Target::SaveRename(_) => Action::RenameCommit,
                        Target::CancelRename(_) => Action::RenameCancel,
                        Target::HiddenRestore => Action::RestoreBuiltins,
                        Target::AddKey => Action::OpenMenu {
                            target: MenuTarget::Add,
                        },
                        Target::AddSubmit => Action::AddSubmit,
                        Target::AddCancel => Action::AddCancel,
                    };
                    return self.apply(config, action);
                }
                if self.edit.is_some() {
                    return self.apply(config, Action::RenameCommit);
                }
                if self.expanded {
                    return self.apply(config, Action::AddSubmit);
                }
                Ok(Effect::default())
            }
            Action::Escape => {
                if self.menu.take().is_some() {
                    self.pressed = None;
                    return Ok(Effect::redraw());
                }
                if self.edit.is_some() {
                    return self.apply(config, Action::RenameCancel);
                }
                if self.expanded {
                    return self.apply(config, Action::AddCancel);
                }
                Ok(Effect::default())
            }
            Action::SetDpi(dpi) => {
                self.dpi = dpi.max(96);
                self.menu = None;
                self.hover = None;
                self.pressed = None;
                self.wheel = 0;
                let rules = rows(config, &self.removed);
                self.offset = clamp_offset(self.offset, rules.len(), capacity_of(self));
                Ok(Effect::redraw())
            }
        }
    }

    fn reveal_row(&mut self, config: &Config, name: &str) -> bool {
        let rules = rows(config, &self.removed);
        let Some(index) = rules.iter().position(|rule| rule.name == name) else {
            return false;
        };
        let offset = reveal_offset(self.offset, rules.len(), capacity_of(self), index);
        let changed = self.offset != offset;
        self.offset = offset;
        changed
    }

    fn select_key(&mut self, config: &mut Config, name: &str, key: PasteKey) -> Result<Effect, String> {
        let rules = rows(config, &self.removed);
        if !rules.iter().any(|rule| rule.name == name) {
            return Ok(Effect::default());
        }
        config.set_paste_rule(name, key);
        self.menu = None;
        let next = rows(config, &self.removed);
        self.offset = clamp_offset(self.offset, next.len(), capacity_of(self));
        Ok(Effect::redraw().status("粘贴方式已保存。", true))
    }

    fn add_submit(&mut self, config: &mut Config) -> Result<Effect, String> {
        let name = match new_name(&self.add.draft) {
            Ok(name) => name,
            Err(err) => {
                self.add.message = Some((err.clone(), true));
                return Err(err);
            }
        };
        let rules = rows(config, &self.removed);
        if rules.iter().any(|rule| rule.name == name) {
            let err = "已存在同名规则。".to_owned();
            self.add.message = Some((err.clone(), true));
            return Err(err);
        }
        let key = self.add.key;
        // 复加曾移除的内置进程时解除隐藏，并沿用新增面板选中的按键。
        self.removed.remove(&name);
        config.set_paste_rule(&name, key);
        self.add.draft.clear();
        self.add.sel = (0, 0);
        self.add.message = None;
        self.edit = None;
        self.menu = None;
        self.cursor = Some(name.clone());
        self.key_focus = Some(Target::KeyBox(name.clone()));
        let next = rows(config, &self.removed);
        if let Some(index) = next.iter().position(|rule| rule.name == name) {
            self.offset = reveal_offset(self.offset, next.len(), capacity_of(self), index);
        }
        Ok(Effect::redraw()
            .focus(Focus::AddInput)
            .status("粘贴规则已添加。", true))
    }

    fn delete(&mut self, config: &mut Config, name: &str) -> Result<Effect, String> {
        let rules = rows(config, &self.removed);
        let Some(rule) = rules.iter().find(|rule| rule.name == name) else {
            return Ok(Effect::default());
        };
        let builtin = rule.builtin;
        config.delete_paste_rule(name);
        if builtin {
            self.removed.insert(name.to_owned());
        }
        if self.edit.as_ref().is_some_and(|edit| edit.name == name) {
            self.edit = None;
        }
        if matches!(&self.menu, Some(menu) if matches!(&menu.target, MenuTarget::Row(row) if row == name))
        {
            self.menu = None;
        }
        if self.cursor.as_deref() == Some(name) {
            self.cursor = None;
        }
        if self
            .key_focus
            .as_ref()
            .and_then(target_row)
            .is_some_and(|row| row == name)
        {
            self.key_focus = None;
        }
        let next = rows(config, &self.removed);
        self.offset = clamp_offset(self.offset, next.len(), capacity_of(self));
        let (text, _) = if builtin {
            ("已移除内置规则，默认使用 Ctrl+V 粘贴。", true)
        } else {
            ("粘贴规则已删除。", true)
        };
        Ok(Effect::redraw().status(text, true))
    }

    fn restore(&mut self, config: &mut Config, name: &str) -> Result<Effect, String> {
        let rules = rows(config, &self.removed);
        let Some(rule) = rules.iter().find(|rule| rule.name == name) else {
            return Ok(Effect::default());
        };
        if !rule.builtin {
            return Ok(Effect::default());
        }
        config.restore_paste_rule(name);
        self.menu = None;
        self.key_focus = Some(Target::KeyBox(name.to_owned()));
        let next = rows(config, &self.removed);
        self.offset = clamp_offset(self.offset, next.len(), capacity_of(self));
        Ok(Effect::redraw().status("已恢复默认粘贴方式。", true))
    }

    fn rename_commit(&mut self, config: &mut Config) -> Result<Effect, String> {
        let Some(edit) = self.edit.clone() else {
            return Ok(Effect::default());
        };
        let old = edit.name.clone();
        let rules = rows(config, &self.removed);
        let Some(rule) = rules.iter().find(|rule| rule.name == old).cloned() else {
            self.edit = None;
            return Ok(Effect::redraw().focus(Focus::Table));
        };
        if rule.builtin {
            self.edit = None;
            return Ok(Effect::redraw().focus(Focus::Table));
        }
        let normalized = match normalize_name(&edit.draft) {
            Ok(name) => name,
            Err(err) => {
                if let Some(edit) = self.edit.as_mut() {
                    edit.message = Some((err.clone(), true));
                }
                return Err(err);
            }
        };
        if normalized == old {
            self.edit = None;
            self.menu = None;
            self.key_focus = Some(Target::KeyBox(old.clone()));
            self.cursor = Some(old);
            return Ok(Effect::redraw().focus(Focus::Table));
        }
        let name = match new_name(&edit.draft) {
            Ok(name) => name,
            Err(err) => {
                if let Some(edit) = self.edit.as_mut() {
                    edit.message = Some((err.clone(), true));
                }
                return Err(err);
            }
        };
        if rules
            .iter()
            .any(|rule| rule.name != old && rule.name == name)
        {
            let err = "已存在同名规则。".to_owned();
            if let Some(edit) = self.edit.as_mut() {
                edit.message = Some((err.clone(), true));
            }
            return Err(err);
        }
        let key = rule.key;
        config.paste_rules.remove(&old);
        self.removed.remove(&name);
        config.set_paste_rule(&name, key);
        self.edit = None;
        self.menu = None;
        self.cursor = Some(name.clone());
        self.key_focus = Some(Target::KeyBox(name.clone()));
        let next = rows(config, &self.removed);
        if let Some(index) = next.iter().position(|rule| rule.name == name) {
            self.offset = reveal_offset(self.offset, next.len(), capacity_of(self), index);
        }
        Ok(Effect::redraw()
            .focus(Focus::Table)
            .status("规则已重命名。", true))
    }
}

/// 配置修改先在副本上完成并落盘；失败时保留原配置、状态与草稿。
#[cfg(test)]
pub fn dispatch(
    config: &mut Config,
    state: &mut State,
    action: Action,
    save: impl FnOnce(&Config) -> Result<(), String>,
) -> Result<Effect, String> {
    let mut next_config = config.clone();
    let mut next_state = state.clone();
    match next_state.apply(&mut next_config, action) {
        Ok(mut effect) => {
            if next_config != *config {
                save(&next_config)?;
                effect.config_changed = true;
            }
            *config = next_config;
            *state = next_state;
            Ok(effect)
        }
        Err(err) => {
            if next_config == *config {
                *state = next_state;
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(entries: &[(&str, PasteKey)]) -> Config {
        let mut config = Config::default();
        for &(name, key) in entries {
            config.set_paste_rule(name, key);
        }
        config
    }

    fn ok_save(_: &Config) -> Result<(), String> {
        Ok(())
    }

    fn dispatch_ok(config: &mut Config, state: &mut State, action: Action) -> Effect {
        dispatch(config, state, action, ok_save).unwrap()
    }

    #[test]
    fn rows_sort_and_count_builtin_custom_and_explicit_default() {
        let mut config = Config::default();
        let state = State::default();
        let list = rows(&config, &state.removed);
        assert_eq!(
            list.iter().map(|rule| rule.name.as_str()).collect::<Vec<_>>(),
            ["finalshell.exe", "xshell.exe"]
        );
        assert!(list.iter().all(|rule| rule.builtin && !rule.custom));
        assert_eq!(summary(&list), "共 2 条");

        config.set_paste_rule("xshell.exe", PasteKey::CtrlV);
        config.set_paste_rule("app.exe", PasteKey::CtrlV);
        config.set_paste_rule("zeta.exe", PasteKey::ShiftInsert);
        let list = rows(&config, &state.removed);
        assert_eq!(
            list.iter().map(|rule| rule.name.as_str()).collect::<Vec<_>>(),
            ["app.exe", "finalshell.exe", "xshell.exe", "zeta.exe"]
        );
        let xshell = list.iter().find(|rule| rule.name == "xshell.exe").unwrap();
        assert!(xshell.builtin && xshell.overridden && xshell.custom);
        assert!(list.iter().any(|rule| rule.name == "app.exe" && rule.custom));
        assert_eq!(summary(&list), "共 4 条 · 3 条自定义");

        // 旧显式同默认仍显示内置，不计自定义。
        config
            .paste_rules
            .insert("xshell.exe".into(), PasteKey::ShiftInsert);
        let xshell = rows(&config, &state.removed)
            .into_iter()
            .find(|rule| rule.name == "xshell.exe")
            .unwrap();
        assert!(!xshell.custom && !xshell.overridden && xshell.explicit);

        let mut removed = BTreeSet::new();
        removed.insert("finalshell.exe".to_owned());
        assert!(!rows(&config, &removed).iter().any(|rule| rule.name == "finalshell.exe"));
    }

    #[test]
    fn validation_separates_legacy_hash_names_from_new_input() {
        assert_eq!(new_name(" XShell ").unwrap(), "xshell.exe");
        assert_eq!(normalize_name("xshell").unwrap(), "xshell.exe");
        assert!(new_name("a#b").is_err());
        assert_eq!(normalize_name("a#b").unwrap(), "a#b.exe");
        for bad in ["", "   ", ".exe", ".hidden", "a/b", "a:b", "a\tb"] {
            assert!(new_name(bad).is_err(), "{bad}");
        }
        // 旧合法含 # 名称保持可读取与切换按键。
        let mut config = config_with(&[("old#tool.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        let list = rows(&config, &state.removed);
        assert!(list.iter().any(|rule| rule.name == "old#tool.exe"));
        dispatch_ok(
            &mut config,
            &mut state,
            Action::SelectKey {
                name: "old#tool.exe".into(),
                key: PasteKey::CtrlShiftV,
            },
        );
        assert_eq!(config.paste_rules.get("old#tool.exe"), Some(&PasteKey::CtrlShiftV));
    }

    #[test]
    fn layout_capacities_rows_hidden_add_and_empty_states() {
        for (total, expanded, removed_count) in [
            (0usize, false, false),
            (1, false, false),
            (2, false, false),
            (5, false, false),
            (6, false, false),
            (100, false, false),
            (0, true, false),
            (1, true, false),
            (5, true, false),
            (100, true, true),
            (5, false, true),
            (100, false, true),
            (100, true, true),
        ] {
            let list: Vec<Rule> = (0..total)
                .map(|i| Rule {
                    name: format!("r{i:03}.exe"),
                    key: PasteKey::CtrlV,
                    builtin: false,
                    default_key: None,
                    explicit: true,
                    custom: true,
                    overridden: false,
                })
                .collect();
            let mut state = State::default();
            state.expanded = expanded;
            if removed_count {
                state.removed.insert("xshell.exe".to_owned());
            }
            let layout = Layout::new(96, (0, 0), &list, &state);
            let cap = capacity(expanded, removed_count);
            assert_eq!(layout.capacity, cap);
            assert!(layout.rows.len() <= cap);
            assert!(cap >= 2 && cap <= 5);
            if let Some(last) = layout.rows.last() {
                assert_eq!(layout.rows[0].rect.y, 301);
                assert_eq!(last.rect.bottom(), 301 + layout.rows.len() as i32 * 30);
                assert!(last.rect.bottom() <= 451);
            }
            assert_eq!(layout.hidden.is_some(), removed_count);
            if let Some(hidden) = &layout.hidden {
                assert_eq!(hidden.rect.y, if expanded { 361 } else { 421 });
                assert_eq!(hidden.rect.h, 30);
                assert_eq!(hidden.restore.x, 592);
                assert_eq!(hidden.restore.y, hidden.rect.y + 3);
            }
            assert_eq!(layout.add.is_some(), expanded);
            if let Some(add) = &layout.add {
                assert_eq!(add.rect.y, 391);
                assert_eq!(add.input.x, 208);
                assert_eq!(add.key.x, 402);
                assert_eq!(add.submit.x, 564);
                assert_eq!(add.cancel.x, 626);
            }
            assert_eq!(layout.empty.is_some(), total == 0);
            if let Some(empty) = &layout.empty {
                assert!(empty.button.h >= 24 && empty.line1.h == 18 && empty.line2.h == 18);
                let block_top = empty.line1.y;
                let block_bottom = empty.button.bottom();
                assert_eq!(block_bottom - block_top, 60);
                assert_eq!(
                    block_top + 30 - layout.viewport.y,
                    layout.viewport.h / 2
                );
            }
            assert_eq!(layout.scroll.is_some(), total > cap);
            if let Some(scroll) = &layout.scroll {
                assert_eq!(scroll.track.y, 301);
                assert_eq!(scroll.track.h, cap as i32 * 30);
                assert_eq!(scroll.track.x, 684);
                assert_eq!(scroll.track.w, 6);
                assert!(scroll.thumb.y >= scroll.track.y);
                assert!(scroll.thumb.bottom() <= scroll.track.bottom());
                assert!(scroll.thumb.h >= 24);
            }
        }
    }

    #[test]
    fn layout_first_last_pixels_column_gaps_and_scrollbar_hit() {
        let mut config = Config::default();
        for i in 0..4 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        let list = rows(&config, &state.removed);
        let layout = Layout::new(96, (0, 0), &list, &state);
        assert_eq!(layout.capacity, 5);
        assert_eq!(layout.rows.len(), 5);
        // 首末像素：表体 301..451，第 6 条需滚动。
        assert!(hit(&layout, 210, 300).is_none());
        assert!(hit(&layout, 210, 301).is_none());
        assert_eq!(hit(&layout, 402, 303), Some(Hit::KeyBox("finalshell.exe".into())));
        assert_eq!(hit(&layout, 210, 334), Some(Hit::RowName("r0.exe".into())));
        assert_eq!(hit(&layout, 450, 448), Some(Hit::KeyBox("r3.exe".into())));
        assert!(hit(&layout, 450, 449).is_none());
        assert!(hit(&layout, 210, 451).is_none());
        // 列缝 392..402 与 554..564 不可命中。
        for x in [392, 397, 401] {
            assert!(hit(&layout, x, 335).is_none(), "x={x}");
        }
        assert_eq!(hit(&layout, 402, 335), Some(Hit::KeyBox("r0.exe".into())));
        for x in [554, 559, 563] {
            assert!(hit(&layout, x, 335).is_none(), "x={x}");
        }
        assert_eq!(hit(&layout, 574, 335), Some(Hit::EditRule("r0.exe".into())));
        assert_eq!(hit(&layout, 628, 335), Some(Hit::DeleteRule("r0.exe".into())));
        // 滚动条像素 684..689，轨道高度等于可见表体。
        let scroll = layout.scroll.as_ref().unwrap();
        assert_eq!(scroll.thumb.y, 301);
        assert!(hit(&layout, 684, 301).is_some());
        assert!(hit(&layout, 689, 450).is_some());
        assert!(hit(&layout, 690, 301).is_none());
        assert!(hit(&layout, 683, 301).is_none());
        // 滚到底部后滑块贴轨道底。
        state.offset = 1;
        let layout = Layout::new(96, (0, 0), &list, &state);
        let scroll = layout.scroll.as_ref().unwrap();
        assert_eq!(scroll.offset, 1);
        assert_eq!(scroll.thumb.bottom(), scroll.track.bottom());
        assert_eq!(hit(&layout, 686, scroll.track.bottom() - 1), Some(Hit::ScrollThumb));
    }

    #[test]
    fn layout_menu_flips_and_clamps_with_overlay_priority() {
        let mut config = Config::default();
        for i in 0..4 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        // 第一行下方有空间：331..425。
        dispatch_ok(&mut config, &mut state, Action::OpenMenu {
            target: MenuTarget::Row("finalshell.exe".into()),
        });
        let layout = Layout::new(96, (0, 0), &rows(&config, &state.removed), &state);
        let menu = layout.menu.as_ref().unwrap();
        assert_eq!(menu.rect.y, 331);
        assert_eq!(menu.rect.h, 94);
        assert_eq!(menu.rect.w, 152);
        assert_eq!(menu.items[0].y, 336);
        assert_eq!(menu.items[2].bottom(), 420);
        // 菜单优先命中且遮挡下方行的选择框。
        assert_eq!(hit(&layout, 450, menu.rect.y + 1), Some(Hit::MenuBlank));
        assert_eq!(hit(&layout, 450, menu.items[0].y + 1), Some(Hit::MenuItem(0)));
        assert_eq!(hit(&layout, 450, menu.items[2].y + 4), Some(Hit::MenuItem(2)));
        assert_eq!(hit(&layout, 402, menu.rect.y), Some(Hit::MenuBlank));
        // 第二行下方放不下，上翻后夹在 245。
        dispatch_ok(&mut config, &mut state, Action::OpenMenu {
            target: MenuTarget::Row("r0.exe".into()),
        });
        let layout = Layout::new(96, (0, 0), &rows(&config, &state.removed), &state);
        assert_eq!(layout.menu.as_ref().unwrap().rect.y, 245);
        // 末行上翻。
        dispatch_ok(&mut config, &mut state, Action::OpenMenu {
            target: MenuTarget::Row("r3.exe".into()),
        });
        let layout = Layout::new(96, (0, 0), &rows(&config, &state.removed), &state);
        assert_eq!(layout.menu.as_ref().unwrap().rect.y, 327);
        // 新增面板始终向上。
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::OpenMenu { target: MenuTarget::Add });
        let layout = Layout::new(96, (0, 0), &rows(&config, &state.removed), &state);
        assert_eq!(layout.menu.as_ref().unwrap().rect.y, 299);
        // 菜单区域覆盖任何行选择框时仍然只命中菜单。
        assert!(layout.rows.iter().any(|row| row.key_rect.contains(450, layout.menu.as_ref().unwrap().rect.y + 20)));
        assert_eq!(hit(&layout, 450, layout.menu.as_ref().unwrap().rect.y + 20), Some(Hit::MenuItem(0)));
        for offset in 0..=1 {
            state.offset = offset;
            for name in ["finalshell.exe", "r0.exe", "r1.exe", "r2.exe", "r3.exe", "xshell.exe"] {
                dispatch_ok(&mut config, &mut state, Action::OpenMenu {
                    target: MenuTarget::Row(name.into()),
                });
                let layout = Layout::new(96, (0, 0), &rows(&config, &state.removed), &state);
                if let Some(menu) = &layout.menu {
                    assert!(menu.rect.y >= 245 && menu.rect.y <= 359);
                    assert!(menu.rect.bottom() <= 453);
                }
            }
        }
    }

    #[test]
    fn layout_operations_depend_on_builtin_override_and_edit_state() {
        let mut config = config_with(&[("app.exe", PasteKey::CtrlV)]);
        config.set_paste_rule("finalshell.exe", PasteKey::CtrlV);
        let mut state = State::default();
        let list = rows(&config, &state.removed);
        let layout = Layout::new(96, (0, 0), &list, &state);
        // app 普通规则：编辑 + 删除。
        assert_eq!(hit(&layout, 574, 305), Some(Hit::EditRule("app.exe".into())));
        assert_eq!(hit(&layout, 628, 305), Some(Hit::DeleteRule("app.exe".into())));
        // finalshell 被覆盖的内置：恢复 + 删除。
        assert_eq!(
            hit(&layout, 574, 335),
            Some(Hit::RestoreRule("finalshell.exe".into()))
        );
        assert_eq!(
            hit(&layout, 628, 335),
            Some(Hit::DeleteRule("finalshell.exe".into()))
        );
        // xshell 默认内置：仅删除。
        assert!(hit(&layout, 574, 365).is_none());
        assert_eq!(
            hit(&layout, 628, 365),
            Some(Hit::DeleteRule("xshell.exe".into()))
        );
        // 普通行进入编辑：操作换保存/取消，名称区由原生 EDIT 覆盖。
        state.edit = Some(EditState {
            name: "app.exe".into(),
            draft: "app.exe".into(),
            message: None,
            sel: (0, 7),
        });
        let layout = Layout::new(96, (0, 0), &list, &state);
        assert!(hit(&layout, 210, 305).is_none());
        assert_eq!(
            hit(&layout, 574, 305),
            Some(Hit::SaveRename("app.exe".into()))
        );
        assert_eq!(
            hit(&layout, 628, 305),
            Some(Hit::CancelRename("app.exe".into()))
        );
    }

    #[test]
    fn wheel_accumulates_60_units_per_row_and_drag_clamps() {
        let mut state = State::default();
        state.offset = 2;
        let max = 5;
        assert!(!state.wheel(60, 10, 5));
        assert_eq!(state.wheel, 60);
        assert_eq!(state.offset, 2);
        assert!(state.wheel(60, 10, 5));
        assert_eq!(state.wheel, 0);
        assert_eq!(state.offset, 1);
        assert!(!state.wheel(-60, 10, 5));
        assert_eq!(state.offset, 1);
        assert!(state.wheel(-60, 10, 5));
        assert_eq!(state.offset, 2);
        assert!(state.wheel(-120, 10, 5));
        assert_eq!(state.offset, 3);
        assert!(state.wheel(120 * 10, 10, 5));
        assert_eq!(state.offset, 0);
        assert!(state.wheel(-120 * 10, 10, 5));
        assert_eq!(state.offset, max);
        assert_eq!(drag_offset(100, 5, 0, 0, 100), 0);
        assert_eq!(drag_offset(100, 5, 0, 1000, 100), 95);
        assert_eq!(drag_offset(100, 5, 10, -100, 0), 10);
        assert_eq!(drag_offset(6, 5, 1, 50, 100), 1);
    }

    #[test]
    fn press_release_cursor_menu_close_and_labels() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        state.press(Some(Hit::AddToggle));
        assert_eq!(state.release(Some(Hit::AddToggle)), Some(Hit::AddToggle));
        state.press(Some(Hit::AddToggle));
        assert_eq!(state.release(Some(Hit::ResetDefault)), None);
        let effect = dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        assert!(effect.redraw);
        assert_eq!(state.key_focus, Some(Target::AddToggle));
        assert!(state.cursor.is_none());
        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        assert_eq!(state.key_focus, Some(Target::KeyBox("alpha.exe".into())));
        assert_eq!(state.cursor.as_deref(), Some("alpha.exe"));
        dispatch_ok(
            &mut config,
            &mut state,
            Action::OpenMenu {
                target: MenuTarget::Row("alpha.exe".into()),
            },
        );
        assert!(state.menu.is_some());
        dispatch_ok(&mut config, &mut state, Action::CloseMenu);
        assert!(state.menu.is_none());
        dispatch_ok(&mut config, &mut state, Action::Wheel { delta: 120 });
        assert_eq!(DEFAULT_STATUS, "未列入表格的程序默认使用 Ctrl+V 粘贴。");
        assert_eq!(ADD_LABEL, "新增");
        assert_eq!(COLLAPSE_LABEL, "收起新增");
    }

    #[test]
    fn blank_press_clears_stale_pressed_target() {
        let mut state = State::default();
        let delete = Hit::DeleteRule("xshell.exe".into());
        state.press(Some(delete.clone()));
        state.press(None);
        assert_eq!(state.release(Some(delete.clone())), None);
        state.press(Some(delete.clone()));
        assert_eq!(state.release(Some(delete.clone())), Some(delete.clone()));
        state.press(Some(delete.clone()));
        assert_eq!(state.release(Some(Hit::ResetDefault)), None);
        assert_eq!(state.release(Some(delete)), None);
    }

    #[test]
    fn keyboard_targets_traverse_and_trigger_each_action() {
        let mut config = config_with(&[
            ("alpha.exe", PasteKey::CtrlV),
            ("beta.exe", PasteKey::ShiftInsert),
        ]);
        let mut state = State::default();
        let targets = keyboard_targets(&config, &state);
        assert_eq!(targets[0], Target::AddToggle);
        assert_eq!(targets[1], Target::ResetDefault);
        assert!(targets.contains(&Target::KeyBox("alpha.exe".into())));
        assert!(targets.contains(&Target::EditRule("alpha.exe".into())));
        assert!(targets.contains(&Target::DeleteRule("alpha.exe".into())));
        assert!(targets.contains(&Target::KeyBox("xshell.exe".into())));
        assert!(targets.contains(&Target::DeleteRule("xshell.exe".into())));
        assert!(!targets.contains(&Target::RestoreRule("xshell.exe".into())));

        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        assert_eq!(state.key_focus, Some(Target::AddToggle));
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(state.expanded);
        let targets = keyboard_targets(&config, &state);
        assert!(targets.contains(&Target::AddKey));
        assert!(targets.contains(&Target::AddSubmit));
        assert!(targets.contains(&Target::AddCancel));
        assert!(state.has_escape_layer());
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(!state.expanded);
        assert_eq!(state.key_focus, Some(Target::AddToggle));

        // 行内粘贴方式选择框。
        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        assert_eq!(state.key_focus, Some(Target::KeyBox("alpha.exe".into())));
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert_eq!(
            state.menu.as_ref().map(|menu| menu.target.clone()),
            Some(MenuTarget::Row("alpha.exe".into()))
        );
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.menu.is_none());

        // 行内编辑与取消。
        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        assert_eq!(state.key_focus, Some(Target::EditRule("alpha.exe".into())));
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(state.edit.is_some());
        assert_eq!(
            state.key_focus,
            Some(Target::SaveRename("alpha.exe".into()))
        );
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.edit.is_none());
        assert_eq!(state.key_focus, Some(Target::EditRule("alpha.exe".into())));

        // 行内删除。
        dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
        assert_eq!(
            state.key_focus,
            Some(Target::DeleteRule("alpha.exe".into()))
        );
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(!config.paste_rules.contains_key("alpha.exe"));
        assert!(state.key_focus.is_none());

        // 被覆盖内置的恢复动作与隐藏提示的恢复内置动作。
        config.set_paste_rule("xshell.exe", PasteKey::CtrlV);
        assert!(keyboard_targets(&config, &state).contains(&Target::RestoreRule("xshell.exe".into())));
        state.key_focus = Some(Target::RestoreRule("xshell.exe".into()));
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(!config.paste_rules.contains_key("xshell.exe"));
        dispatch_ok(&mut config, &mut state, Action::Delete { name: "xshell.exe".into() });
        assert!(keyboard_targets(&config, &state).contains(&Target::HiddenRestore));
        state.key_focus = Some(Target::HiddenRestore);
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(state.removed.is_empty());

        // 新增面板逐动作目标与提交/取消。
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        assert!(keyboard_targets(&config, &state).contains(&Target::AddKey));
        state.key_focus = Some(Target::AddKey);
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert_eq!(
            state.menu.as_ref().map(|menu| menu.target.clone()),
            Some(MenuTarget::Add)
        );
        dispatch_ok(&mut config, &mut state, Action::Escape);
        dispatch_ok(&mut config, &mut state, Action::AddInput("gamma.exe".into()));
        state.key_focus = Some(Target::AddSubmit);
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(config.paste_rules.contains_key("gamma.exe"));
        dispatch_ok(&mut config, &mut state, Action::AddInput("discard.exe".into()));
        state.key_focus = Some(Target::AddCancel);
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(!state.expanded);

        state.key_focus = Some(Target::ResetDefault);
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(config.paste_rules.is_empty());
    }

    #[test]
    fn escape_layers_and_default_status_preserve_real_errors() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        assert!(!state.has_escape_layer());
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::OpenMenu { target: MenuTarget::Add });
        assert!(state.has_escape_layer());
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.menu.is_none());
        assert!(state.edit.is_some() && state.expanded);
        assert!(state.has_escape_layer());
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.edit.is_none() && state.expanded);
        assert!(state.has_escape_layer());
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(!state.has_escape_layer());
        assert!(default_status_visible("", false));
        assert!(default_status_visible("", true));
        assert!(default_status_visible("已保存。", false));
        assert!(!default_status_visible("写入失败", true));
    }

    #[test]
    fn long_table_keyboard_targets_reveal_all_rows() {
        let mut config = Config::default();
        config.paste_rules.clear();
        for i in 0..8 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        let targets = keyboard_targets(&config, &state);
        assert!(targets.contains(&Target::KeyBox("r7.exe".into())));
        assert!(targets.contains(&Target::DeleteRule("xshell.exe".into())));
        let mut steps = 0;
        while state.key_focus != Some(Target::KeyBox("xshell.exe".into())) && steps < 100 {
            dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
            steps += 1;
        }
        assert_eq!(state.key_focus, Some(Target::KeyBox("xshell.exe".into())));
        let list = rows(&config, &state.removed);
        let index = list.iter().position(|rule| rule.name == "xshell.exe").unwrap();
        let cap = capacity(false, false);
        assert_eq!(cap, 5);
        assert!(index >= state.offset && index < state.offset + cap);
        assert!(state.offset > 0);
        assert_eq!(state.cursor.as_deref(), Some("xshell.exe"));

        steps = 0;
        while state.key_focus != Some(Target::KeyBox("finalshell.exe".into())) && steps < 100 {
            dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: -1 });
            steps += 1;
        }
        assert_eq!(state.key_focus, Some(Target::KeyBox("finalshell.exe".into())));
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn existing_edits_are_keyboard_targets_and_refocus() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput("draft".into()));
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::RenameInput("rename draft".into()));
        assert!(state.expanded && state.edit.is_some());
        let targets = keyboard_targets(&config, &state);
        assert!(targets.contains(&Target::RenameEdit("alpha.exe".into())));
        assert!(targets.contains(&Target::AddInput));

        state.key_focus = None;
        let mut steps = 0;
        let mut rename_focus = None;
        while steps < 100 {
            dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
            if state.key_focus == Some(Target::RenameEdit("alpha.exe".into())) {
                rename_focus = Some(dispatch_ok(&mut config, &mut state, Action::Enter).focus);
                break;
            }
            steps += 1;
        }
        assert_eq!(rename_focus, Some(Some(Focus::RenameInput)));
        assert_eq!(state.edit.as_ref().unwrap().draft, "rename draft");

        let mut steps = 0;
        let mut add_focus = None;
        while steps < 100 {
            dispatch_ok(&mut config, &mut state, Action::FocusMove { delta: 1 });
            if state.key_focus == Some(Target::AddInput) {
                add_focus = Some(dispatch_ok(&mut config, &mut state, Action::Enter).focus);
                break;
            }
            steps += 1;
        }
        assert_eq!(add_focus, Some(Some(Focus::AddInput)));
        assert!(state.expanded);
        assert_eq!(state.add.draft, "draft");
    }

    #[test]
    fn enter_reveals_a_scrolled_away_delete_before_it_can_act() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        for i in 0..8 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State {
            key_focus: Some(Target::DeleteRule("alpha.exe".into())),
            ..State::default()
        };
        dispatch_ok(&mut config, &mut state, Action::Scroll { delta: 5 });
        assert!(state.offset > 0);

        let effect = dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(effect.redraw);
        assert_eq!(state.offset, 0);
        assert!(config.paste_rules.contains_key("alpha.exe"));

        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(!config.paste_rules.contains_key("alpha.exe"));
    }

    #[test]
    fn escape_with_add_and_rename_prefers_rename_then_add() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput("draft".into()));
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        assert!(state.edit.is_some() && state.expanded);
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.edit.is_none());
        assert!(state.expanded);
        assert_eq!(state.add.draft, "draft");
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(!state.expanded);
        assert!(state.add.draft.is_empty());
    }

    #[test]
    fn delete_last_row_clamps_offset_and_hidden_carries_view_state() {
        let mut config = Config::default();
        config.paste_rules.clear();
        for i in 0..4 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::Scroll { delta: 1 });
        assert_eq!(state.offset, 1);
        dispatch_ok(&mut config, &mut state, Action::Delete { name: "r3.exe".into() });
        assert_eq!(state.offset, 0);
        assert_eq!(rows(&config, &state.removed).len(), 5);

        // 内置删除落 ctrl_v；即使配置原本已是 ctrl_v（未变）也要立即隐藏。
        let mut config = Config::default();
        config.set_paste_rule("xshell.exe", PasteKey::CtrlV);
        let mut state = State::default();
        let saves = std::cell::Cell::new(0);
        let effect = dispatch(&mut config, &mut state, Action::Delete { name: "xshell.exe".into() }, |_| {
            saves.set(saves.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(saves.get(), 0);
        assert!(effect.redraw);
        assert!(state.removed.contains("xshell.exe"));
        assert!(!rows(&config, &state.removed).iter().any(|rule| rule.name == "xshell.exe"));
        assert_eq!(config.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlV));
        // 普通规则直接删除。
        config.set_paste_rule("app.exe", PasteKey::ShiftInsert);
        dispatch_ok(&mut config, &mut state, Action::Delete { name: "app.exe".into() });
        assert!(!config.paste_rules.contains_key("app.exe"));
    }

    #[test]
    fn select_key_saves_immediately_and_preserves_ordinary_ctrl_v() {
        let mut config = Config::default();
        let mut state = State::default();
        let saves = std::cell::Cell::new(0);
        dispatch(&mut config, &mut state, Action::SelectKey {
            name: "xshell.exe".into(),
            key: PasteKey::CtrlV,
        }, |_| { saves.set(saves.get() + 1); Ok(()) }).unwrap();
        assert_eq!(saves.get(), 1);
        assert_eq!(config.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlV));
        dispatch_ok(&mut config, &mut state, Action::SelectKey {
            name: "xshell.exe".into(),
            key: PasteKey::ShiftInsert,
        });
        assert!(!config.paste_rules.contains_key("xshell.exe"));
        config.set_paste_rule("custom.exe", PasteKey::CtrlV);
        dispatch_ok(&mut config, &mut state, Action::SelectKey {
            name: "custom.exe".into(),
            key: PasteKey::CtrlV,
        });
        assert_eq!(config.paste_rules.get("custom.exe"), Some(&PasteKey::CtrlV));
        dispatch_ok(&mut config, &mut state, Action::SelectKey {
            name: "custom.exe".into(),
            key: PasteKey::ShiftInsert,
        });
        assert_eq!(config.paste_rules.get("custom.exe"), Some(&PasteKey::ShiftInsert));
    }

    #[test]
    fn restore_and_reset_actions_obey_boundaries() {
        let mut config = Config::default();
        config.set_paste_rule("xshell.exe", PasteKey::CtrlV);
        config.set_paste_rule("finalshell.exe", PasteKey::CtrlShiftV);
        config.set_paste_rule("custom.exe", PasteKey::ShiftInsert);
        config.clipboard_limit_mb = 512;
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::Restore { name: "finalshell.exe".into() });
        assert!(!config.paste_rules.contains_key("finalshell.exe"));
        assert!(config.paste_rules.contains_key("custom.exe"));

        config.set_paste_rule("xshell.exe", PasteKey::CtrlV);
        config.set_paste_rule("finalshell.exe", PasteKey::CtrlShiftV);
        state.removed.insert("finalshell.exe".into());
        dispatch_ok(&mut config, &mut state, Action::RestoreBuiltins);
        assert!(!config.paste_rules.contains_key("xshell.exe"));
        assert!(!config.paste_rules.contains_key("finalshell.exe"));
        assert!(state.removed.is_empty());
        assert_eq!(config.paste_rules.get("custom.exe"), Some(&PasteKey::ShiftInsert));

        state.expanded = true;
        state.add.draft = "draft".into();
        state.edit = Some(EditState {
            name: "custom.exe".into(),
            draft: "custom.exe".into(),
            message: None,
            sel: (0, 10),
        });
        dispatch_ok(&mut config, &mut state, Action::ResetDefaults);
        assert!(config.paste_rules.is_empty());
        assert!(state.removed.is_empty());
        assert!(!state.expanded);
        assert!(state.edit.is_none());
        assert!(state.add.draft.is_empty());
        assert_eq!(config.clipboard_limit_mb, 512);
    }

    #[test]
    fn add_success_keeps_panel_and_key_ends_rename_and_reveals() {
        let mut config = Config::default();
        config.paste_rules.clear();
        for i in 0..7 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        let effect = dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        assert_eq!(effect.focus, Some(Focus::AddInput));
        assert!(state.expanded);
        assert_eq!(state.add.key, PasteKey::ShiftInsert);
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "r0.exe".into() });
        assert!(state.edit.is_some());
        dispatch_ok(&mut config, &mut state, Action::AddInput("  NewTool ".into()));
        dispatch_ok(&mut config, &mut state, Action::AddKey(PasteKey::CtrlShiftV));
        let effect = dispatch_ok(&mut config, &mut state, Action::AddSubmit);
        assert_eq!(effect.focus, Some(Focus::AddInput));
        assert!(state.expanded);
        assert_eq!(state.add.key, PasteKey::CtrlShiftV);
        assert!(state.add.draft.is_empty());
        assert!(state.edit.is_none());
        assert_eq!(config.paste_rules.get("newtool.exe"), Some(&PasteKey::CtrlShiftV));
        let list = rows(&config, &state.removed);
        let index = list.iter().position(|rule| rule.name == "newtool.exe").unwrap();
        assert!(index >= state.offset && index < state.offset + capacity_of(&state));
    }

    #[test]
    fn add_hidden_builtin_reveals_with_selected_key_and_validation_keeps_draft() {
        let mut config = Config::default();
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::Delete { name: "xshell.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput(" XShell ".into()));
        dispatch_ok(&mut config, &mut state, Action::AddKey(PasteKey::CtrlShiftV));
        dispatch_ok(&mut config, &mut state, Action::AddSubmit);
        assert!(!state.removed.contains("xshell.exe"));
        assert_eq!(config.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlShiftV));
        let xshell = rows(&config, &state.removed)
            .into_iter()
            .find(|rule| rule.name == "xshell.exe")
            .unwrap();
        assert!(xshell.builtin && xshell.key == PasteKey::CtrlShiftV);

        // 非法名保留草稿并给出错误消息。
        dispatch_ok(&mut config, &mut state, Action::AddInput("bad#name".into()));
        let saves = std::cell::Cell::new(0);
        let err = dispatch(&mut config, &mut state, Action::AddSubmit, |_| {
            saves.set(saves.get() + 1);
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains('#'));
        assert_eq!(saves.get(), 0);
        assert!(state.expanded);
        assert_eq!(state.add.draft, "bad#name");
        assert!(state.add.message.is_some());

        // 重名失败同样保留草稿，输入变化清除错误。
        dispatch_ok(&mut config, &mut state, Action::AddInput("xshell.exe".into()));
        assert!(state.add.message.is_none());
        assert!(dispatch(&mut config, &mut state, Action::AddSubmit, ok_save).is_err());
        assert_eq!(state.add.draft, "xshell.exe");
        assert!(state.add.message.is_some());
        dispatch_ok(&mut config, &mut state, Action::AddInput("xshell2.exe".into()));
        assert!(state.add.message.is_none());

        // 取消收起并清理草稿。
        let effect = dispatch_ok(&mut config, &mut state, Action::AddCancel);
        assert_eq!(effect.focus, Some(Focus::Table));
        assert!(!state.expanded);
        assert!(state.add.draft.is_empty());
        assert_eq!(state.add.key, PasteKey::ShiftInsert);
    }

    #[test]
    fn add_save_failure_keeps_draft_and_config() {
        let mut config = Config::default();
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput("diskfail".into()));
        let old = config.clone();
        let saves = std::cell::Cell::new(0);
        let err = dispatch(&mut config, &mut state, Action::AddSubmit, |_| {
            saves.set(saves.get() + 1);
            Err("写入失败".into())
        })
        .unwrap_err();
        assert_eq!(err, "写入失败");
        assert_eq!(saves.get(), 1);
        assert!(config == old);
        assert!(state.expanded);
        assert_eq!(state.add.draft, "diskfail");
    }

    #[test]
    fn rename_collision_self_and_save_failure_keep_draft() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV), ("beta.exe", PasteKey::ShiftInsert)]);
        let mut state = State::default();
        let effect = dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        assert_eq!(effect.focus, Some(Focus::RenameInput));
        dispatch_ok(&mut config, &mut state, Action::RenameInput("BETA".into()));
        let old = config.clone();
        assert!(dispatch(&mut config, &mut state, Action::RenameCommit, ok_save).is_err());
        assert!(config == old);
        assert!(state.edit.is_some());
        assert_eq!(state.edit.as_ref().unwrap().draft, "BETA");

        // 自名规范化后直接结束，不写配置。
        dispatch_ok(&mut config, &mut state, Action::RenameInput(" Alpha ".into()));
        let saves = std::cell::Cell::new(0);
        let effect = dispatch(&mut config, &mut state, Action::RenameCommit, |_| {
            saves.set(saves.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(saves.get(), 0);
        assert!(state.edit.is_none());
        assert_eq!(effect.focus, Some(Focus::Table));
        assert!(config == old);

        // 写盘失败保留编辑草稿。
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::RenameInput("gamma.exe".into()));
        assert_eq!(
            dispatch(&mut config, &mut state, Action::RenameCommit, |_| Err("磁盘".into())).unwrap_err(),
            "磁盘"
        );
        assert!(config == old);
        assert_eq!(state.edit.as_ref().unwrap().draft, "gamma.exe");

        // 取消不写。
        dispatch_ok(&mut config, &mut state, Action::RenameCancel);
        assert!(state.edit.is_none());
        assert!(config == old);
    }

    #[test]
    fn rename_reorders_reveals_and_merges_hidden_builtin() {
        let mut config = Config::default();
        config.paste_rules.clear();
        for i in 0..7 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::Scroll { delta: 2 });
        let saves = std::cell::Cell::new(0);
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "r2.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::RenameInput("zzz.exe".into()));
        dispatch(&mut config, &mut state, Action::RenameCommit, |_| { saves.set(saves.get() + 1); Ok(()) }).unwrap();
        assert_eq!(saves.get(), 1);
        assert!(!config.paste_rules.contains_key("r2.exe"));
        assert_eq!(config.paste_rules.get("zzz.exe"), Some(&PasteKey::CtrlV));
        let list = rows(&config, &state.removed);
        let index = list.iter().position(|rule| rule.name == "zzz.exe").unwrap();
        assert!(index >= state.offset && index < state.offset + capacity_of(&state));
        assert_eq!(state.cursor.as_deref(), Some("zzz.exe"));

        // 改名到隐藏内置名：合并为一条内置并解除隐藏，保留原按键。
        dispatch_ok(&mut config, &mut state, Action::Delete { name: "xshell.exe".into() });
        config.set_paste_rule("legacy.exe", PasteKey::CtrlV);
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "legacy.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::RenameInput("XShell".into()));
        dispatch_ok(&mut config, &mut state, Action::RenameCommit);
        assert!(!config.paste_rules.contains_key("legacy.exe"));
        assert!(!state.removed.contains("xshell.exe"));
        let list = rows(&config, &state.removed);
        let xshell: Vec<_> = list.iter().filter(|rule| rule.name == "xshell.exe").collect();
        assert_eq!(xshell.len(), 1);
        assert!(xshell[0].builtin && xshell[0].key == PasteKey::CtrlV);
        assert_eq!(config.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlV));
    }

    #[test]
    fn enter_and_escape_layer_menu_edit_add() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput("draft".into()));
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::OpenMenu { target: MenuTarget::Add });
        // Esc 第一层只关菜单，编辑与新增面板都保留。
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.menu.is_none());
        assert!(state.edit.is_some());
        assert!(state.expanded);
        assert_eq!(state.add.draft, "draft");
        // 第二层取消改名。
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(state.edit.is_none());
        assert!(state.expanded);
        // 第三层收起新增。
        dispatch_ok(&mut config, &mut state, Action::Escape);
        assert!(!state.expanded);
        assert!(state.add.draft.is_empty());

        // Enter：菜单选中 -> 编辑提交 -> 新增提交。
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput("draft".into()));
        dispatch_ok(&mut config, &mut state, Action::OpenMenu { target: MenuTarget::Add });
        dispatch_ok(&mut config, &mut state, Action::MenuMove { delta: 1 });
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(state.menu.is_none());
        assert_eq!(state.add.key, PasteKey::CtrlShiftV);
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::RenameInput("alpha2".into()));
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(state.edit.is_none());
        assert!(config.paste_rules.contains_key("alpha2.exe"));
        dispatch_ok(&mut config, &mut state, Action::AddInput("new.exe".into()));
        state.key_focus = None;
        dispatch_ok(&mut config, &mut state, Action::Enter);
        assert!(config.paste_rules.contains_key("new.exe"));
        assert!(state.add.draft.is_empty());
    }

    #[test]
    fn dpi_change_closes_menu_and_restores_drafts() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        let mut state = State::default();
        dispatch_ok(&mut config, &mut state, Action::ToggleAdd);
        dispatch_ok(&mut config, &mut state, Action::AddInput("half typed".into()));
        state.add.sel = (2, 5);
        dispatch_ok(&mut config, &mut state, Action::AddKey(PasteKey::CtrlV));
        dispatch_ok(&mut config, &mut state, Action::BeginRename { name: "alpha.exe".into() });
        dispatch_ok(&mut config, &mut state, Action::RenameInput("alpha2".into()));
        state.edit.as_mut().unwrap().sel = (1, 4);
        dispatch_ok(&mut config, &mut state, Action::OpenMenu { target: MenuTarget::Add });
        state.hover = Some(Hit::AddToggle);
        state.wheel = 60;
        let effect = dispatch_ok(&mut config, &mut state, Action::SetDpi(144));
        assert!(effect.redraw);
        assert_eq!(state.dpi, 144);
        assert!(state.menu.is_none());
        assert!(state.hover.is_none());
        assert_eq!(state.wheel, 0);
        assert!(state.expanded);
        assert_eq!(state.add.draft, "half typed");
        assert_eq!(state.add.key, PasteKey::CtrlV);
        assert_eq!(state.add.sel, (2, 5));
        let edit = state.edit.as_ref().unwrap();
        assert_eq!(edit.name, "alpha.exe");
        assert_eq!(edit.draft, "alpha2");
        assert_eq!(edit.sel, (1, 4));
    }

    #[test]
    fn layout_scales_endpoints_at_all_dpis() {
        let mut config = config_with(&[("alpha.exe", PasteKey::CtrlV)]);
        config.set_paste_rule("beta.exe", PasteKey::ShiftInsert);
        for i in 0..4 {
            config.set_paste_rule(&format!("r{i}.exe"), PasteKey::CtrlV);
        }
        let mut state = State::default();
        let origin = (192, 243);
        for dpi in [96u32, 120, 144, 192] {
            state.dpi = dpi;
            state.menu = Some(MenuState {
                target: MenuTarget::Row("alpha.exe".into()),
                highlight: 1,
            });
            let list = rows(&config, &state.removed);
            let layout = Layout::new(dpi, origin, &list, &state);
            let expected_add = scaled(dpi, 500, 248, 96, 24);
            assert_eq!(layout.add_button.x, expected_add.x - origin.0);
            assert_eq!(layout.add_button.y, expected_add.y - origin.1);
            assert_eq!(layout.add_button.w, expected_add.w);
            assert_eq!(layout.add_button.h, expected_add.h);
            let expected_row = scaled(dpi, 200, 301, 480, 30);
            assert_eq!(layout.rows[0].rect.x, expected_row.x - origin.0);
            assert_eq!(layout.rows[0].rect.y, expected_row.y - origin.1);
            // 绘制矩形命中与同源坐标一致：首像素命中、末像素之后不命中。
            assert_eq!(
                hit(&layout, layout.rows[0].name_rect.x, layout.rows[0].name_rect.y),
                Some(Hit::RowName("alpha.exe".into()))
            );
            assert!(hit(&layout, layout.rows[0].name_rect.x, layout.rows[0].name_rect.y - 1).is_none());
            assert!(hit(
                &layout,
                layout.rows[0].key_rect.right(),
                layout.rows[0].key_rect.y
            )
            .is_none());
            assert!(layout.add_button.w > 0 && layout.reset_button.w > 0);
            let menu = layout.menu.as_ref().unwrap();
            let min_y = scaled(dpi, 0, 245, 0, 0).y - origin.1;
            let max_y = scaled(dpi, 0, 359, 0, 0).y - origin.1;
            assert!(menu.rect.y >= min_y && menu.rect.y <= max_y);
            let item = menu.items[1];
            assert_eq!(
                hit(&layout, item.x + item.w / 2, item.y + item.h / 2),
                Some(Hit::MenuItem(1))
            );
            let scroll = layout.scroll.as_ref().unwrap();
            assert_eq!(scroll.track.x, scaled(dpi, 684, 0, 6, 0).x - origin.0);
            assert_eq!(
                scroll.track.h,
                scaled(dpi, 0, 301, 0, 5 * 30).h
            );
        }
    }
}
