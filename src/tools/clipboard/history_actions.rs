use super::codec::Kind;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
