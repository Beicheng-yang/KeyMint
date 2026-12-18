pub(super) enum CaptureKind {
    Region,
    Scroll,
    Pin,
}

pub(super) fn default_filename(
    kind: CaptureKind,
    [year, month, day, hour, minute, second]: [u16; 6],
) -> String {
    let prefix = match kind {
        CaptureKind::Region => "灵键截图",
        CaptureKind::Scroll => "灵键长截图",
        CaptureKind::Pin => "灵键贴图",
    };
    format!("{prefix}_{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}.png")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_filenames_use_capture_prefix_and_zero_padded_timestamp() {
        let time = [2026, 1, 3, 4, 5, 6];
        for (kind, expected) in [
            (CaptureKind::Region, "灵键截图_20260103_040506.png"),
            (CaptureKind::Scroll, "灵键长截图_20260103_040506.png"),
            (CaptureKind::Pin, "灵键贴图_20260103_040506.png"),
        ] {
            assert_eq!(default_filename(kind, time), expected);
        }
    }
}
