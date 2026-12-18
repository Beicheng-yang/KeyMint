pub const WIDTH: i32 = 812;
pub const HEIGHT: i32 = 438;
pub const KEYS: &str = "1234567890QWERTYUIOPASDFGHJKLZXCVBNM";

pub fn positions() -> impl Iterator<Item = (char, i32, i32)> {
    [
        (0, &KEYS[..10]),
        (0, &KEYS[10..20]),
        (37, &KEYS[20..29]),
        (74, &KEYS[29..]),
    ]
    .into_iter()
    .enumerate()
    .flat_map(|(row, (indent, keys))| {
        keys.chars()
            .enumerate()
            .map(move |(col, key)| (key, 40 + indent + col as i32 * 74, 112 + row as i32 * 66))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rows_use_exact_inner_width() {
        assert_eq!(positions().count(), 36);
        assert_eq!(positions().nth(9), Some(('0', 706, 112)));
        assert_eq!(706 + 66, WIDTH - 40);
        assert_eq!(positions().nth(20), Some(('A', 77, 244)));
        assert_eq!(positions().nth(29), Some(('Z', 114, 310)));
        assert_eq!(HEIGHT, 438);
    }
}
