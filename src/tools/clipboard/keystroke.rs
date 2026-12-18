use crate::core::config::PasteKey;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_INSERT, VK_SHIFT};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stroke {
    pub vk: u16,
    pub up: bool,
}

pub(super) fn sequence(key: PasteKey) -> Vec<Stroke> {
    let keys: &[u16] = match key {
        PasteKey::CtrlV => &[VK_CONTROL, b'V' as u16],
        PasteKey::ShiftInsert => &[VK_SHIFT, VK_INSERT],
        PasteKey::CtrlShiftV => &[VK_CONTROL, VK_SHIFT, b'V' as u16],
    };
    keys.iter()
        .map(|&vk| Stroke { vk, up: false })
        .chain(keys.iter().rev().map(|&vk| Stroke { vk, up: true }))
        .collect()
}

pub(super) fn release(events: &[Stroke], sent: usize) -> impl Iterator<Item = Stroke> + '_ {
    // The sent prefix may include releases. Only release keys still down.
    let pressed = sent.min(events.len() - sent);
    events[events.len() - pressed..].iter().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_two_and_three_key_chords_and_releases_only_held_keys() {
        for (key, downs) in [
            (PasteKey::CtrlV, vec![VK_CONTROL, 86]),
            (PasteKey::ShiftInsert, vec![VK_SHIFT, VK_INSERT]),
            (PasteKey::CtrlShiftV, vec![VK_CONTROL, VK_SHIFT, 86]),
        ] {
            let events = sequence(key);
            let n = downs.len();
            assert_eq!(events.len(), n * 2);
            assert_eq!(events[..n].iter().map(|s| s.vk).collect::<Vec<_>>(), downs);
            assert!(events[..n].iter().all(|s| !s.up));
            for sent in 0..=events.len() {
                let expected: Vec<_> = downs[..sent.min(2 * n - sent)]
                    .iter()
                    .rev()
                    .map(|&vk| Stroke { vk, up: true })
                    .collect();
                assert_eq!(release(&events, sent).collect::<Vec<_>>(), expected);
            }
        }
    }
}
