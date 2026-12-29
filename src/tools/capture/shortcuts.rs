use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

pub(super) const PROCESS_KEY: u16 = 0xe5;

pub(super) fn decode(
    key: u16,
    lparam: isize,
    ime: impl FnOnce() -> u16,
    scan: impl FnOnce(u32) -> u16,
) -> u16 {
    if key != PROCESS_KEY {
        return key;
    }
    let key = ime();
    if key != 0 && key != PROCESS_KEY {
        return key;
    }
    let code = (lparam as u32 >> 16) & 0xff;
    let extended = lparam & (1 << 24) != 0;
    scan(code | if extended { 0xe000 } else { 0 })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Shortcut {
    Cancel,
    Color,
    Undo,
    Text,
    Translate,
    Pin,
    Ocr,
    Scroll,
    Enter,
    Copy,
    Save,
}

pub(super) fn is_repeat(lparam: isize) -> bool {
    lparam & (1 << 30) != 0
}

pub(super) fn shortcut(key: u16, ctrl: bool, alt: bool, editor: bool) -> Option<Shortcut> {
    use Shortcut::*;
    if alt || editor {
        return None;
    }
    Some(match (key, ctrl) {
        (VK_ESCAPE, _) => Cancel,
        (VK_RETURN, false) => Enter,
        (0x41, false) => Text,
        (0x43, false) => Color,
        (0x5a, true) => Undo,
        (0x54, false) => Translate,
        (0x50, false) => Pin,
        (0x52, false) => Ocr,
        (0x4c, false) => Scroll,
        (0x43, true) => Copy,
        (0x53, true) => Save,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_process_key_before_dispatch() {
        assert_eq!(decode(0x52, 0, || unreachable!(), |_| unreachable!()), 0x52);
        assert_eq!(decode(PROCESS_KEY, 0, || 0x54, |_| unreachable!()), 0x54);
        assert_eq!(
            decode(
                PROCESS_KEY,
                0x11c0000,
                || PROCESS_KEY,
                |scan| {
                    assert_eq!(scan, 0xe01c);
                    VK_RETURN
                }
            ),
            VK_RETURN
        );
    }

    #[test]
    fn filters_shortcuts_when_alt_or_editor_is_active() {
        assert_eq!(shortcut(0x41, false, false, false), Some(Shortcut::Text));
        assert_eq!(
            shortcut(0x54, false, false, false),
            Some(Shortcut::Translate)
        );
        assert_eq!(shortcut(0x52, false, false, false), Some(Shortcut::Ocr));
        assert_eq!(shortcut(0x43, false, false, false), Some(Shortcut::Color));
        assert_eq!(shortcut(0x43, true, false, false), Some(Shortcut::Copy));
        assert_eq!(shortcut(0x41, true, false, false), None);
        assert_eq!(shortcut(0x54, true, false, false), None);
        assert_eq!(shortcut(0x52, true, false, false), None);
        assert_eq!(shortcut(0x52, false, true, false), None);
        assert_eq!(shortcut(0x54, false, true, false), None);
        assert_eq!(shortcut(VK_ESCAPE, false, false, true), None);
    }

    #[test]
    fn detects_auto_repeat_from_lparam() {
        assert!(!is_repeat(0));
        assert!(!is_repeat(1));
        assert!(is_repeat(1 << 30));
        assert!(is_repeat((1 << 30) | 1));
    }
}
