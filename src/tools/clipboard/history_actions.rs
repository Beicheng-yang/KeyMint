use super::codec::Kind;
use windows_sys::Win32::UI::{
    Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_PROCESSKEY, VK_RETURN, VK_TAB, VK_UP},
    WindowsAndMessaging::{SWP_HIDEWINDOW, WM_CHAR, WM_KEYDOWN},
};

const SAVE_KEY: u16 = b'S' as u16;
const CHAR_RETURN: u16 = 13;
const CHAR_TAB: u16 = 9;
const CHAR_ESCAPE: u16 = 27;
const CHAR_CTRL_S: u16 = 0x13;

#[derive(Default)]
pub(super) struct PasteRequests(u64);

pub(super) struct PasteRequest<T> {
    request_id: u64,
    target: T,
}

impl PasteRequests {
    pub fn cancel(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    pub fn capture<T>(&mut self, target: T) -> PasteRequest<T> {
        self.cancel();
        PasteRequest {
            request_id: self.0,
            target,
        }
    }

    pub fn resolve<T>(&self, request: PasteRequest<T>) -> Option<T> {
        (self.0 == request.request_id).then_some(request.target)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Hit {
    Min,
    Close,
    Filter(usize),
    Stars,
    Row(usize),
    Star(usize),
    Paste,
    Copy,
    SaveAs,
    Favorite,
    Delete,
    Clear,
    Settings,
}

pub(super) fn action_buttons(kind: Kind) -> &'static [(Hit, i32, i32)] {
    if kind == Kind::Image {
        &[
            (Hit::Paste, 336, 128),
            (Hit::Copy, 472, 58),
            (Hit::SaveAs, 538, 58),
            (Hit::Favorite, 604, 58),
            (Hit::Delete, 670, 58),
        ]
    } else {
        &[
            (Hit::Paste, 336, 148),
            (Hit::Copy, 492, 64),
            (Hit::Favorite, 564, 64),
            (Hit::Delete, 664, 64),
        ]
    }
}

pub(super) fn default_filename([year, month, day, hour, minute, second]: [u16; 6]) -> String {
    format!("KeyMint_{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}.png")
}

pub(super) fn status_color(status: &str, teal: u32, red: u32) -> u32 {
    if matches!(status, "已复制" | "已保存") {
        teal
    } else {
        red
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum EditControl {
    Search,
    Detail,
}

// 仅配对每个编辑控件最近一次已消费控制键的待吞 WM_CHAR（含扫描码/扩展位），无配对或键位不符不误吞。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CharPairs {
    search: Option<(u16, u16)>,
    detail: Option<(u16, u16)>,
}

impl CharPairs {
    pub(super) const fn new() -> Self {
        Self {
            search: None,
            detail: None,
        }
    }

    fn slot_mut(&mut self, control: EditControl) -> &mut Option<(u16, u16)> {
        match control {
            EditControl::Search => &mut self.search,
            EditControl::Detail => &mut self.detail,
        }
    }

    pub(super) fn clear(&mut self, control: EditControl) {
        *self.slot_mut(control) = None;
    }

    fn record(&mut self, control: EditControl, code: u16, scan: u16) {
        *self.slot_mut(control) = Some((code, scan));
    }

    fn take(&mut self, control: EditControl, code: u16, scan: u16) -> bool {
        let slot = self.slot_mut(control);
        let matched = *slot == Some((code, scan));
        *slot = None;
        matched
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl Modifiers {
    pub(super) const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
    };

    pub(super) const CTRL: Self = Self {
        ctrl: true,
        alt: false,
        shift: false,
        win: false,
    };

    pub(super) fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum EditAction {
    Original,
    Forward,
    Swallow,
}

// 编辑框子类化后的按键去向：组合输入优先原控件，其余按焦点控件和修饰键决定转发或吞掉重复消息。
// 被消费的控制键会登记一次待吞 WM_CHAR，失焦/销毁/后续按键时清理，未配对的控制字符不误吞。
pub(super) fn edit_action(
    control: EditControl,
    msg: u32,
    code: u16,
    scan: u16,
    modifiers: Modifiers,
    repeat: bool,
    composing: bool,
    pairs: &mut CharPairs,
) -> EditAction {
    if msg == WM_CHAR {
        if composing {
            pairs.clear(control);
            return EditAction::Original;
        }
        return if pairs.take(control, code, scan) {
            EditAction::Swallow
        } else {
            EditAction::Original
        };
    }
    if msg != WM_KEYDOWN {
        pairs.clear(control);
        return EditAction::Original;
    }
    pairs.clear(control);
    if composing || code == VK_PROCESSKEY {
        return EditAction::Original;
    }
    let save = code == SAVE_KEY && modifiers == Modifiers::CTRL;
    let action = match control {
        EditControl::Search => match code {
            VK_UP | VK_DOWN if !modifiers.any() => EditAction::Forward,
            VK_RETURN if !modifiers.any() => {
                if repeat {
                    EditAction::Swallow
                } else {
                    EditAction::Forward
                }
            }
            VK_ESCAPE if modifiers == Modifiers::NONE => {
                if repeat {
                    EditAction::Swallow
                } else {
                    EditAction::Forward
                }
            }
            VK_TAB if !modifiers.ctrl && !modifiers.alt && !modifiers.win => {
                if repeat {
                    EditAction::Swallow
                } else {
                    EditAction::Forward
                }
            }
            _ if save => {
                if repeat {
                    EditAction::Swallow
                } else {
                    EditAction::Forward
                }
            }
            _ => EditAction::Original,
        },
        EditControl::Detail => match code {
            VK_ESCAPE | VK_TAB => {
                if repeat {
                    EditAction::Swallow
                } else {
                    EditAction::Forward
                }
            }
            _ if save => {
                if repeat {
                    EditAction::Swallow
                } else {
                    EditAction::Forward
                }
            }
            _ => EditAction::Original,
        },
    };
    if matches!(action, EditAction::Forward | EditAction::Swallow) {
        if let Some(ch) = paired_char(control, code) {
            pairs.record(control, ch, scan);
        }
    }
    action
}

fn paired_char(control: EditControl, code: u16) -> Option<u16> {
    match code {
        VK_RETURN if control == EditControl::Search => Some(CHAR_RETURN),
        VK_ESCAPE => Some(CHAR_ESCAPE),
        VK_TAB => Some(CHAR_TAB),
        SAVE_KEY => Some(CHAR_CTRL_S),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Activation {
    pub visible: bool,
    pub minimized: bool,
    pub enabled: bool,
    pub foreground: bool,
}

impl Activation {
    pub(super) fn ready(self) -> bool {
        self.visible && !self.minimized && self.enabled && self.foreground
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum FocusPlace {
    None,
    Parent,
    Search,
    Detail,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum LateFocus {
    Ignore,
    Cancel,
    Focus,
}

// 独立于窗口 View 的代际状态，同步 Win32 重入期间也能无条件取消延迟聚焦请求。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FocusRequests {
    generation: u64,
    pending: Option<u64>,
    expected_focus: Option<(usize, usize)>,
}

impl FocusRequests {
    pub(super) const fn new() -> Self {
        Self {
            generation: 0,
            pending: None,
            expected_focus: None,
        }
    }

    pub(super) fn begin(&mut self) -> u64 {
        self.cancel();
        self.generation
    }

    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
        self.expected_focus = None;
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    pub(super) fn expect_focus(
        &mut self,
        generation: u64,
        transition: Option<(usize, usize)>,
    ) -> bool {
        if !self.is_current(generation) {
            return false;
        }
        self.expected_focus = transition;
        true
    }

    pub(super) fn focus_changed(&mut self, from: usize, to: usize) {
        if self.expected_focus != Some((from, to)) {
            self.cancel();
        }
    }

    pub(super) fn window_position_changed(&mut self, flags: u32, visible: bool, minimized: bool) {
        if minimized || windowpos_hidden(flags, visible) {
            self.cancel();
        }
    }

    pub(super) fn schedule(&mut self, generation: u64) -> bool {
        if !self.is_current(generation) {
            return false;
        }
        self.pending = Some(generation);
        true
    }

    pub(super) fn delivery_failed(&mut self, generation: u64) {
        if self.pending == Some(generation) {
            self.pending = None;
        }
    }

    pub(super) fn take(&mut self, generation: u64) -> Option<u64> {
        if self.pending != Some(generation) || !self.is_current(generation) {
            return None;
        }
        self.pending = None;
        Some(generation)
    }
}

// 同步聚焦未生效时只补投一次消息，不处理已隐藏、最小化或未启用的窗口。
pub(super) fn should_post_focus(activation: Activation, place: FocusPlace) -> bool {
    activation.visible
        && !activation.minimized
        && activation.enabled
        && (!activation.foreground || matches!(place, FocusPlace::None | FocusPlace::Parent))
}

// 延迟聚焦只消费最新请求一次；失活、隐藏、最小化或焦点已在子控件时不重置焦点。
pub(super) fn late_focus(
    pending: Option<u64>,
    request: u64,
    activation: Activation,
    place: FocusPlace,
) -> LateFocus {
    if pending != Some(request) {
        return LateFocus::Ignore;
    }
    if activation.ready() && matches!(place, FocusPlace::None | FocusPlace::Parent) {
        LateFocus::Focus
    } else {
        LateFocus::Cancel
    }
}

// 防抖期、查询未回包、未发布最新请求结果或空结果时，搜索框 Enter 不能回填旧选中项。
pub(super) fn search_enter_allowed(
    debouncing: bool,
    querying: bool,
    rows: usize,
    request: u64,
    published_request: u64,
) -> bool {
    !debouncing && !querying && rows > 0 && request == published_request
}

// WM_WINDOWPOSCHANGED 同步识别 SWP_HIDEWINDOW 或窗口不可见时的隐藏取消。
fn windowpos_hidden(flags: u32, visible: bool) -> bool {
    (flags & SWP_HIDEWINDOW) != 0 || !visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{
            VK_BACK, VK_DELETE, VK_END, VK_HOME, VK_LEFT, VK_NUMPAD0, VK_NUMPAD9, VK_RIGHT,
            VK_SPACE,
        },
        WindowsAndMessaging::{
            WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYUP,
            WM_SYSKEYDOWN,
        },
    };

    fn mods(ctrl: bool, alt: bool, shift: bool, win: bool) -> Modifiers {
        Modifiers {
            ctrl,
            alt,
            shift,
            win,
        }
    }

    fn active() -> Activation {
        Activation {
            visible: true,
            minimized: false,
            enabled: true,
            foreground: true,
        }
    }

    const SEARCH: EditControl = EditControl::Search;
    const DETAIL: EditControl = EditControl::Detail;

    fn key(
        control: EditControl,
        code: u16,
        modifiers: Modifiers,
        repeat: bool,
        composing: bool,
    ) -> (EditAction, CharPairs) {
        key_scan(control, code, 0, modifiers, repeat, composing)
    }

    fn key_scan(
        control: EditControl,
        code: u16,
        scan: u16,
        modifiers: Modifiers,
        repeat: bool,
        composing: bool,
    ) -> (EditAction, CharPairs) {
        let mut pairs = CharPairs::new();
        let action = edit_action(
            control, WM_KEYDOWN, code, scan, modifiers, repeat, composing, &mut pairs,
        );
        (action, pairs)
    }

    fn char_msg(
        control: EditControl,
        code: u16,
        modifiers: Modifiers,
        composing: bool,
        pairs: &mut CharPairs,
    ) -> EditAction {
        char_scan(control, code, 0, modifiers, composing, pairs)
    }

    fn char_scan(
        control: EditControl,
        code: u16,
        scan: u16,
        modifiers: Modifiers,
        composing: bool,
        pairs: &mut CharPairs,
    ) -> EditAction {
        edit_action(
            control, WM_CHAR, code, scan, modifiers, false, composing, pairs,
        )
    }

    #[test]
    fn relaunch_cancels_late_paste_to_either_target() {
        let mut requests = PasteRequests::default();
        let old = requests.capture("window A");
        requests.cancel();
        let current = requests.capture("window B");
        assert_eq!(requests.resolve(old), None);
        assert_eq!(requests.resolve(current), Some("window B"));
    }

    #[test]
    fn history_actions_fit_with_and_without_save_as() {
        for kind in [
            Kind::Image,
            Kind::Text,
            Kind::Link,
            Kind::Color,
            Kind::Files,
        ] {
            let buttons = action_buttons(kind);
            let mut right = 336;
            for &(_, x, w) in buttons {
                assert!(x >= right && w > 0 && x + w <= 728);
                right = x + w;
            }
            assert_eq!(buttons[0].1, 336);
            assert_eq!(right, 728);
            if kind == Kind::Image {
                assert_eq!(
                    buttons.iter().map(|&(hit, _, _)| hit).collect::<Vec<_>>(),
                    [
                        Hit::Paste,
                        Hit::Copy,
                        Hit::SaveAs,
                        Hit::Favorite,
                        Hit::Delete
                    ]
                );
                assert!(buttons.windows(2).all(|b| b[1].1 - b[0].1 - b[0].2 == 8));
            } else {
                assert_eq!(
                    buttons,
                    [
                        (Hit::Paste, 336, 148),
                        (Hit::Copy, 492, 64),
                        (Hit::Favorite, 564, 64),
                        (Hit::Delete, 664, 64),
                    ]
                );
            }
        }
    }

    #[test]
    fn image_filename_pads_calendar_and_clock_fields() {
        assert_eq!(
            default_filename([2026, 1, 3, 4, 5, 6]),
            "KeyMint_20260103_040506.png"
        );
    }

    #[test]
    fn successful_copy_and_save_use_the_teal_status_color() {
        assert_eq!(status_color("已复制", 1, 2), 1);
        assert_eq!(status_color("已保存", 1, 2), 1);
        assert_eq!(status_color("保存失败：无法写入。", 1, 2), 2);
    }

    #[test]
    fn edit_key_routing_is_table_driven() {
        let none = Modifiers::NONE;
        let ctrl = Modifiers::CTRL;
        let shift = mods(false, false, true, false);
        let alt = mods(false, true, false, false);
        let win = mods(false, false, false, true);
        let cases = [
            (SEARCH, VK_UP, none, false, EditAction::Forward),
            (SEARCH, VK_DOWN, none, true, EditAction::Forward),
            (SEARCH, VK_UP, shift, false, EditAction::Original),
            (SEARCH, VK_UP, ctrl, false, EditAction::Original),
            (DETAIL, VK_UP, none, false, EditAction::Original),
            (DETAIL, VK_DOWN, none, true, EditAction::Original),
            (SEARCH, VK_RETURN, none, false, EditAction::Forward),
            (SEARCH, VK_RETURN, none, true, EditAction::Swallow),
            (SEARCH, VK_RETURN, ctrl, false, EditAction::Original),
            (SEARCH, VK_RETURN, alt, false, EditAction::Original),
            (DETAIL, VK_RETURN, none, false, EditAction::Original),
            (SEARCH, VK_TAB, none, false, EditAction::Forward),
            (SEARCH, VK_TAB, shift, false, EditAction::Forward),
            (SEARCH, VK_TAB, ctrl, false, EditAction::Original),
            (SEARCH, VK_TAB, none, true, EditAction::Swallow),
            (DETAIL, VK_TAB, none, false, EditAction::Forward),
            (DETAIL, VK_TAB, none, true, EditAction::Swallow),
            (SEARCH, VK_ESCAPE, none, false, EditAction::Forward),
            (SEARCH, VK_ESCAPE, none, true, EditAction::Swallow),
            (SEARCH, VK_ESCAPE, shift, false, EditAction::Original),
            (SEARCH, VK_ESCAPE, ctrl, false, EditAction::Original),
            (SEARCH, VK_ESCAPE, alt, false, EditAction::Original),
            (SEARCH, VK_ESCAPE, win, false, EditAction::Original),
            (DETAIL, VK_ESCAPE, none, false, EditAction::Forward),
            (DETAIL, VK_ESCAPE, none, true, EditAction::Swallow),
            (SEARCH, SAVE_KEY, ctrl, false, EditAction::Forward),
            (SEARCH, SAVE_KEY, ctrl, true, EditAction::Swallow),
            (DETAIL, SAVE_KEY, ctrl, false, EditAction::Forward),
            (DETAIL, SAVE_KEY, ctrl, true, EditAction::Swallow),
            (SEARCH, SAVE_KEY, none, false, EditAction::Original),
            (
                SEARCH,
                SAVE_KEY,
                mods(true, false, true, false),
                false,
                EditAction::Original,
            ),
            (DETAIL, SAVE_KEY, alt, false, EditAction::Original),
        ];
        for (control, code, modifiers, repeat, expected) in cases {
            let (action, _) = key(control, code, modifiers, repeat, false);
            assert_eq!(
                action, expected,
                "control {control:?} key {code:#x} {modifiers:?} repeat {repeat}"
            );
        }
    }

    #[test]
    fn digits_text_and_edit_combos_stay_with_the_edit_control() {
        let codes = [
            0x30u16,
            0x31,
            0x39,
            VK_NUMPAD0,
            VK_NUMPAD9,
            VK_SPACE,
            b'1' as u16,
            b' ' as u16,
            VK_BACK,
            VK_DELETE,
            VK_LEFT,
            VK_RIGHT,
            VK_HOME,
            VK_END,
            b'A' as u16,
            b'C' as u16,
            b'V' as u16,
            b'X' as u16,
            b'Z' as u16,
        ];
        let modifiers = [
            Modifiers::NONE,
            Modifiers::CTRL,
            mods(false, false, true, false),
        ];
        for control in [SEARCH, DETAIL] {
            for code in codes {
                for modifiers in modifiers {
                    for repeat in [false, true] {
                        let (action, _) = key(control, code, modifiers, repeat, false);
                        assert_eq!(
                            action,
                            EditAction::Original,
                            "control {control:?} key {code:#x}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ime_composition_has_priority_over_shortcuts_and_chars() {
        let shortcuts = [
            VK_UP,
            VK_DOWN,
            VK_RETURN,
            VK_ESCAPE,
            VK_TAB,
            SAVE_KEY,
            0x31,
            VK_SPACE,
            VK_PROCESSKEY,
        ];
        for control in [SEARCH, DETAIL] {
            for code in shortcuts {
                for modifiers in [
                    Modifiers::NONE,
                    Modifiers::CTRL,
                    mods(false, false, true, false),
                ] {
                    let (action, _) = key(control, code, modifiers, false, true);
                    assert_eq!(action, EditAction::Original);
                }
            }
            for code in [
                CHAR_RETURN,
                CHAR_ESCAPE,
                CHAR_TAB,
                CHAR_CTRL_S,
                b'1' as u16,
                b' ' as u16,
            ] {
                let mut pairs = CharPairs::new();
                assert_eq!(
                    char_msg(control, code, Modifiers::NONE, true, &mut pairs),
                    EditAction::Original
                );
            }
            for msg in [
                WM_IME_STARTCOMPOSITION,
                WM_IME_COMPOSITION,
                WM_IME_ENDCOMPOSITION,
                WM_KEYUP,
                WM_SYSKEYDOWN,
            ] {
                let mut pairs = CharPairs::new();
                assert_eq!(
                    edit_action(
                        control,
                        msg,
                        VK_RETURN,
                        0,
                        Modifiers::NONE,
                        false,
                        false,
                        &mut pairs
                    ),
                    EditAction::Original
                );
            }
        }
        let (action, _) = key(SEARCH, VK_PROCESSKEY, Modifiers::NONE, false, false);
        assert_eq!(action, EditAction::Original);
        let (action, mut pairs) = key(SEARCH, VK_RETURN, Modifiers::NONE, false, false);
        assert_eq!(action, EditAction::Forward);
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, true, &mut pairs),
            EditAction::Original
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
    }

    #[test]
    fn paired_wm_char_is_swallowed_once_and_only_when_consumed() {
        let mut pairs = CharPairs::new();
        for control in [SEARCH, DETAIL] {
            for code in [CHAR_RETURN, CHAR_ESCAPE, CHAR_TAB, CHAR_CTRL_S] {
                assert_eq!(
                    char_msg(control, code, Modifiers::NONE, false, &mut pairs),
                    EditAction::Original
                );
            }
        }
        let (action, mut pairs) = key(SEARCH, VK_RETURN, Modifiers::NONE, false, false);
        assert_eq!(action, EditAction::Forward);
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, false, &mut pairs),
            EditAction::Swallow
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        let (action, mut pairs) = key(DETAIL, VK_ESCAPE, Modifiers::NONE, false, false);
        assert_eq!(action, EditAction::Forward);
        assert_eq!(
            char_msg(DETAIL, CHAR_ESCAPE, Modifiers::NONE, false, &mut pairs),
            EditAction::Swallow
        );
        assert_eq!(
            char_msg(DETAIL, CHAR_ESCAPE, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        let (_, mut pairs) = key(SEARCH, VK_TAB, Modifiers::NONE, false, false);
        assert_eq!(
            char_msg(DETAIL, CHAR_TAB, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_TAB, Modifiers::NONE, false, &mut pairs),
            EditAction::Swallow
        );
        let (_, mut pairs) = key(SEARCH, VK_RETURN, Modifiers::NONE, false, false);
        assert_eq!(
            char_msg(SEARCH, b'a' as u16, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        let (_, mut pairs) = key(SEARCH, VK_RETURN, Modifiers::NONE, false, false);
        let _ = edit_action(
            SEARCH,
            WM_KEYDOWN,
            b'A' as u16,
            0,
            Modifiers::NONE,
            false,
            false,
            &mut pairs,
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        let (_, mut pairs) = key(SEARCH, VK_ESCAPE, Modifiers::NONE, false, false);
        pairs.clear(SEARCH);
        assert_eq!(
            char_msg(SEARCH, CHAR_ESCAPE, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        let (_, mut pairs) = key(SEARCH, VK_RETURN, Modifiers::NONE, false, false);
        assert_eq!(
            edit_action(
                SEARCH,
                WM_IME_STARTCOMPOSITION,
                VK_RETURN,
                0,
                Modifiers::NONE,
                false,
                false,
                &mut pairs
            ),
            EditAction::Original
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_RETURN, Modifiers::NONE, false, &mut pairs),
            EditAction::Original
        );
        for modifiers in [
            mods(false, false, true, false),
            Modifiers::CTRL,
            mods(false, true, false, false),
            mods(false, false, false, true),
        ] {
            let (action, mut pairs) = key(SEARCH, VK_ESCAPE, modifiers, false, false);
            assert_eq!(action, EditAction::Original);
            assert_eq!(
                char_msg(SEARCH, CHAR_ESCAPE, modifiers, false, &mut pairs),
                EditAction::Original
            );
        }
        let (action, mut pairs) = key(SEARCH, SAVE_KEY, Modifiers::CTRL, false, false);
        assert_eq!(action, EditAction::Forward);
        assert_eq!(
            char_msg(SEARCH, CHAR_CTRL_S, Modifiers::CTRL, false, &mut pairs),
            EditAction::Swallow
        );
        assert_eq!(
            char_msg(SEARCH, CHAR_CTRL_S, Modifiers::CTRL, false, &mut pairs),
            EditAction::Original
        );
    }

    #[test]
    fn wm_char_pair_checks_scan_code_and_keyup_cleanup() {
        let none = Modifiers::NONE;
        let cases = [
            (
                SEARCH,
                VK_RETURN,
                0x1c,
                CHAR_RETURN,
                0x1c,
                EditAction::Swallow,
            ),
            (
                SEARCH,
                VK_RETURN,
                0x1c,
                CHAR_RETURN,
                0x11c,
                EditAction::Original,
            ),
            (
                SEARCH,
                VK_ESCAPE,
                0x01,
                CHAR_ESCAPE,
                0x01,
                EditAction::Swallow,
            ),
            (
                SEARCH,
                VK_ESCAPE,
                0x01,
                CHAR_ESCAPE,
                0x101,
                EditAction::Original,
            ),
            (DETAIL, VK_TAB, 0x0f, CHAR_TAB, 0x0f, EditAction::Swallow),
            (DETAIL, VK_TAB, 0x0f, CHAR_TAB, 0x10, EditAction::Original),
        ];
        for (control, key_code, key_scan_code, char_code, char_scan_code, expected) in cases {
            let (action, mut pairs) =
                key_scan(control, key_code, key_scan_code, none, false, false);
            assert_eq!(action, EditAction::Forward);
            assert_eq!(
                char_scan(control, char_code, char_scan_code, none, false, &mut pairs),
                expected,
                "control {control:?} key {key_code:#x} scan {key_scan_code:#x} \
                 char {char_code:#x} scan {char_scan_code:#x}"
            );
        }
        let (_, mut pairs) = key_scan(SEARCH, VK_RETURN, 0x1c, none, false, false);
        assert_eq!(
            char_scan(SEARCH, CHAR_RETURN, 0x11c, none, false, &mut pairs),
            EditAction::Original
        );
        assert_eq!(
            char_scan(SEARCH, CHAR_RETURN, 0x1c, none, false, &mut pairs),
            EditAction::Original
        );
        let (_, mut pairs) = key_scan(SEARCH, VK_ESCAPE, 0x01, none, false, false);
        assert_eq!(
            edit_action(SEARCH, WM_KEYUP, VK_ESCAPE, 0x01, none, false, false, &mut pairs),
            EditAction::Original
        );
        assert_eq!(
            char_scan(SEARCH, CHAR_ESCAPE, 0x01, none, false, &mut pairs),
            EditAction::Original
        );
        let (_, mut pairs) = key_scan(SEARCH, VK_TAB, 0x0f, none, false, false);
        assert_eq!(
            char_scan(DETAIL, CHAR_TAB, 0x0f, none, false, &mut pairs),
            EditAction::Original
        );
        assert_eq!(
            char_scan(SEARCH, CHAR_TAB, 0x0f, none, false, &mut pairs),
            EditAction::Swallow
        );
    }

    #[test]
    fn search_enter_requires_published_nonempty_results() {
        assert!(!search_enter_allowed(true, false, 3, 1, 1));
        assert!(!search_enter_allowed(false, true, 3, 1, 1));
        assert!(!search_enter_allowed(false, false, 0, 1, 1));
        assert!(search_enter_allowed(false, false, 1, 1, 1));
        assert!(!search_enter_allowed(false, false, 3, 2, 1));
        assert!(!search_enter_allowed(false, false, 3, 1, 0));
    }

    #[test]
    fn focus_generation_cancel_or_replace_blocks_late_delivery() {
        let mut requests = FocusRequests::new();
        let generation = requests.begin();
        assert!(requests.is_current(generation));
        requests.cancel();
        assert!(!requests.is_current(generation));
        assert!(!requests.schedule(generation));
        assert_eq!(requests.take(generation), None);

        let old = requests.begin();
        let new = requests.begin();
        assert_ne!(old, new);
        assert!(!requests.schedule(old));
        assert!(requests.schedule(new));
        assert_eq!(requests.take(old), None);
        assert_eq!(requests.take(new), Some(new));
        assert_eq!(requests.take(new), None);

        let generation = requests.begin();
        assert!(requests.schedule(generation));
        requests.delivery_failed(generation);
        assert!(requests.is_current(generation));
        assert_eq!(requests.take(generation), None);

        let generation = requests.begin();
        assert!(requests.schedule(generation));
        requests.cancel();
        assert_eq!(requests.take(generation), None);
    }

    #[test]
    fn windowpos_hidden_and_cross_call_cancel_stop_focus_steps() {
        let hide_cases = [
            (SWP_HIDEWINDOW, true, true),
            (SWP_HIDEWINDOW | 0x0004, true, true),
            (0, false, true),
            (0x0004, true, false),
        ];
        for (flags, visible, hidden) in hide_cases {
            assert_eq!(windowpos_hidden(flags, visible), hidden);
        }
        let mut requests = FocusRequests::new();
        let generation = requests.begin();
        requests.cancel();
        assert!(!requests.is_current(generation));
        assert!(!requests.schedule(generation));
        assert_eq!(requests.take(generation), None);
        let old = requests.begin();
        assert!(requests.schedule(old));
        let new = requests.begin();
        assert!(!requests.is_current(old));
        assert_eq!(requests.take(old), None);
        assert!(requests.schedule(new));
        assert_eq!(requests.take(new), Some(new));
        assert_eq!(requests.take(new), None);
    }

    #[test]
    fn only_the_current_expected_focus_pair_survives_a_sync_call() {
        let parent = 1;
        let search = 2;
        let detail = 3;
        let external = 4;
        let mut requests = FocusRequests::new();
        let request = requests.begin();
        assert!(requests.expect_focus(request, Some((0, parent))));
        requests.focus_changed(0, parent);
        assert!(requests.is_current(request));
        assert!(requests.expect_focus(request, Some((parent, search))));
        requests.focus_changed(parent, search); // Parent loses focus.
        requests.focus_changed(parent, search); // Search gains focus.
        assert!(requests.is_current(request));
        assert!(requests.expect_focus(request, None));
        requests.focus_changed(search, detail);
        assert!(!requests.is_current(request));

        for (from, to) in [
            (parent, detail),
            (parent, external),
            (detail, search),
            (external, search),
        ] {
            let request = requests.begin();
            assert!(requests.expect_focus(request, Some((parent, search))));
            assert!(requests.schedule(request));
            requests.focus_changed(from, to);
            assert!(!requests.is_current(request));
            assert!(!requests.expect_focus(request, None));
            assert_eq!(requests.take(request), None);
        }

        let old = requests.begin();
        assert!(requests.expect_focus(old, Some((parent, search))));
        let current = requests.begin();
        assert!(requests.expect_focus(current, Some((detail, parent))));
        assert!(!requests.expect_focus(old, None));
        requests.focus_changed(detail, parent);
        assert!(requests.is_current(current));
    }

    #[test]
    fn hiding_or_minimizing_during_an_expected_transition_cancels_it() {
        for (flags, visible, minimized) in [
            (SWP_HIDEWINDOW, true, false),
            (0, false, false),
            (0, true, true),
        ] {
            let mut requests = FocusRequests::new();
            let request = requests.begin();
            assert!(requests.expect_focus(request, Some((1, 2))));
            assert!(requests.schedule(request));
            requests.window_position_changed(0, true, false);
            assert!(requests.is_current(request));
            requests.window_position_changed(flags, visible, minimized);
            assert!(!requests.is_current(request));
            assert!(!requests.expect_focus(request, None));
            assert_eq!(requests.take(request), None);
        }
    }

    #[test]
    fn late_focus_requires_latest_ready_request_and_free_focus() {
        let active = active();
        assert_eq!(
            late_focus(None, 7, active, FocusPlace::None),
            LateFocus::Ignore
        );
        assert_eq!(
            late_focus(Some(8), 7, active, FocusPlace::None),
            LateFocus::Ignore
        );
        assert_eq!(
            late_focus(Some(7), 7, active, FocusPlace::None),
            LateFocus::Focus
        );
        assert_eq!(
            late_focus(Some(7), 7, active, FocusPlace::Parent),
            LateFocus::Focus
        );
        for place in [FocusPlace::Search, FocusPlace::Detail, FocusPlace::Other] {
            assert_eq!(late_focus(Some(7), 7, active, place), LateFocus::Cancel);
        }
        for activation in [
            Activation {
                visible: false,
                ..active
            },
            Activation {
                minimized: true,
                ..active
            },
            Activation {
                enabled: false,
                ..active
            },
            Activation {
                foreground: false,
                ..active
            },
        ] {
            for place in [FocusPlace::None, FocusPlace::Parent] {
                assert_eq!(late_focus(Some(3), 3, activation, place), LateFocus::Cancel);
            }
        }
    }

    #[test]
    fn focus_fallback_posts_only_while_activation_is_pending_or_focus_is_empty() {
        let active = active();
        assert!(should_post_focus(active, FocusPlace::None));
        assert!(should_post_focus(active, FocusPlace::Parent));
        for place in [FocusPlace::Search, FocusPlace::Detail, FocusPlace::Other] {
            assert!(!should_post_focus(active, place));
        }
        let pending = Activation {
            foreground: false,
            ..active
        };
        assert!(should_post_focus(pending, FocusPlace::None));
        assert!(should_post_focus(pending, FocusPlace::Detail));
        for activation in [
            Activation {
                visible: false,
                ..active
            },
            Activation {
                minimized: true,
                ..active
            },
            Activation {
                enabled: false,
                ..active
            },
        ] {
            assert!(!should_post_focus(activation, FocusPlace::None));
        }
    }
}
