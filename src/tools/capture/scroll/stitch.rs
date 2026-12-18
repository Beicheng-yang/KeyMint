const MAX_HEIGHT: usize = 20_000;
// 与剪贴板历史的 16 Mi 像素解码上限一致。
const MAX_BYTES: usize = 64 * 1024 * 1024;
const SESSION_BYTES: usize = 128 * 1024 * 1024;
const NO_MEMORY: &str = "长截图内存不足。";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    Still,
    Unmatched,
    Added(usize),
    Limit,
}

#[derive(Default)]
pub(super) struct Bottom(u8);

impl Bottom {
    pub(super) fn observe(&mut self, step: &Step, sent_wheel: bool) -> bool {
        self.0 = if sent_wheel && *step == Step::Still {
            self.0 + 1
        } else {
            0
        };
        self.0 >= 3
    }
}

pub(super) struct Stitch {
    width: usize,
    height: usize,
    limit: usize,
    bytes: Vec<u8>,
}

impl Stitch {
    pub(super) fn height_limit(width: usize, height: usize) -> Result<usize, &'static str> {
        let stride = width * 4;
        let frames = stride * height * 2;
        let limit = MAX_HEIGHT.min(MAX_BYTES.min(SESSION_BYTES.saturating_sub(frames)) / stride);
        if height > limit {
            return Err("选区超过长截图容量，请缩小选区。");
        }
        Ok(limit)
    }

    pub(super) fn new(width: usize, height: usize, first: &[u8]) -> Result<Self, &'static str> {
        Self::with_limit(width, height, first, Self::height_limit(width, height)?)
    }

    fn with_limit(
        width: usize,
        height: usize,
        first: &[u8],
        limit: usize,
    ) -> Result<Self, &'static str> {
        if height > limit {
            return Err("选区超过长截图容量，请缩小选区。");
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(first.len())
            .map_err(|_| NO_MEMORY)?;
        bytes.extend_from_slice(first);
        Ok(Self {
            width,
            height,
            limit,
            bytes,
        })
    }

    pub(super) fn height(&self) -> usize {
        self.bytes.len() / (self.width * 4)
    }

    pub(super) fn pixels(&self) -> &[u8] {
        &self.bytes
    }

    pub(super) fn at_limit(&self) -> bool {
        self.height() == self.limit
    }

    pub(super) fn append(&mut self, prev: &[u8], next: &[u8]) -> Result<Step, &'static str> {
        let stride = self.width * 4;
        let height = self.height;
        let prev = Frame {
            bytes: prev,
            stride,
        };
        let next = Frame {
            bytes: next,
            stride,
        };
        let (dy, footer) = match displacement(prev, next, height) {
            Some((0, _)) => return Ok(Step::Still),
            Some(pair) => pair,
            None => return Ok(Step::Unmatched),
        };
        let old_height = self.height();
        let added = dy.min(self.limit - old_height);
        let new_height = old_height + added;
        if new_height * stride > self.bytes.capacity() {
            let capacity = new_height.next_power_of_two().min(self.limit) * stride;
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|_| NO_MEMORY)?;
        }
        // 替换上一帧的固定底栏，最后一帧的底栏始终只保留一次。
        self.bytes.truncate((old_height - footer) * stride);
        let start = height - footer - dy;
        self.bytes
            .extend_from_slice(&next.bytes[start * stride..(start + added) * stride]);
        self.bytes
            .extend_from_slice(&next.bytes[(height - footer) * stride..]);
        Ok(if self.at_limit() {
            Step::Limit
        } else {
            Step::Added(added)
        })
    }
}

#[derive(Clone, Copy)]
struct Frame<'a> {
    bytes: &'a [u8],
    stride: usize,
}

impl Frame<'_> {
    fn pixel(self, x: usize, y: usize) -> [u8; 3] {
        let i = y * self.stride + x * 4;
        [self.bytes[i], self.bytes[i + 1], self.bytes[i + 2]]
    }

    fn width(self) -> usize {
        self.stride / 4
    }

    fn columns(self, limit: usize) -> impl Iterator<Item = usize> {
        // 滚动条会在水平方向的边沿改变位置，只用中间列估计滚动位移。
        let edge = (self.width() / 16).min(16);
        samples(self.width() - 2 * edge, limit).map(move |x| x + edge)
    }

    fn signatures(self, height: usize) -> Vec<(i32, i32)> {
        (0..height)
            .map(|y| {
                let mut sum = 0;
                let mut edges = 0;
                for x in self.columns(40) {
                    let gray = |x| {
                        let [b, g, r] = self.pixel(x, y).map(i32::from);
                        (b + 2 * g + r) / 4
                    };
                    let center = gray(x);
                    sum += center;
                    edges += (center - gray((x + 1).min(self.width() - 1))).abs();
                }
                (sum, edges)
            })
            .collect()
    }
}

fn samples(len: usize, limit: usize) -> impl Iterator<Item = usize> {
    let count = len.min(limit);
    (0..count).map(move |i| (2 * i + 1) * len / (2 * count))
}

fn mad(a: Frame, b: Frame, y_a: usize, y_b: usize, rows: usize, x_limit: usize) -> f64 {
    let mut error = 0;
    let mut count = 0;
    for dy in samples(rows, 113) {
        for x in a.columns(x_limit) {
            let p = a.pixel(x, y_a + dy);
            let q = b.pixel(x, y_b + dy);
            error += u32::from(p[0].abs_diff(q[0]))
                + u32::from(p[1].abs_diff(q[1]))
                + u32::from(p[2].abs_diff(q[2]));
            count += 3;
        }
    }
    f64::from(error) / f64::from(count)
}

fn displacement(a: Frame, b: Frame, h: usize) -> Option<(usize, usize)> {
    let cap = h / 4;
    let static_row = |y| mad(a, b, y, y, 1, 89) < 0.8;
    let top = (0..cap).take_while(|&y| static_row(y)).count();
    let bottom = (h - cap..h).rev().take_while(|&y| static_row(y)).count();
    let dynamic = h - top - bottom;
    // 按全宽抽样逐行确认重复帧，避免稀疏文字正好落在行采样之间。
    if (top..h - bottom)
        .filter(|&y| mad(a, b, y, y, 1, 89) >= 1.0)
        .take(3)
        .count()
        < 3.min(dynamic)
    {
        return Some((0, 0));
    }
    let minimum = 64.min(dynamic / 4).max(1);
    let sa = a.signatures(h);
    let sb = b.signatures(h);
    let mut candidates = (1..=dynamic - minimum)
        .map(|dy| {
            let overlap = dynamic - dy;
            let sum: i32 = samples(overlap, 128)
                .map(|y| {
                    let (light_a, edges_a) = sa[top + y + dy];
                    let (light_b, edges_b) = sb[top + y];
                    (light_a - light_b).abs() + 2 * (edges_a - edges_b).abs()
                })
                .sum();
            (f64::from(sum) / overlap.min(128) as f64, dy)
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut scores = candidates
        .into_iter()
        .take(8)
        .map(|(_, dy)| (mad(a, b, top + dy, top, dynamic - dy, 97), dy))
        .collect::<Vec<_>>();
    scores.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let &(error, dy) = scores.first()?;
    if error > 3.0
        || scores
            .get(1)
            .is_some_and(|(second, _)| second - error <= 0.15)
    {
        return None;
    }
    Some((dy, bottom))
}

// 坐标为物理像素，工作区可以位于主屏左侧或上方。
pub(super) fn dock(
    (x, y, w, h): (i32, i32, i32, i32),
    (left, top, right, bottom): (i32, i32, i32, i32),
    (bw, bh): (i32, i32),
    gap: i32,
    side: usize,
) -> Option<(i32, i32)> {
    if bw > right - left || bh > bottom - top {
        return None;
    }
    let cx = (x + (w - bw) / 2).clamp(left, right - bw);
    let cy = (y + (h - bh) / 2).clamp(top, bottom - bh);
    let (bx, by) = match side {
        0 => (cx, (y + h + gap).max(top)),
        1 => (cx, (y - gap - bh).min(bottom - bh)),
        2 => ((x - gap - bw).min(right - bw), cy),
        _ => ((x + w + gap).max(left), cy),
    };
    (bx >= left && bx + bw <= right && by >= top && by + bh <= bottom).then_some((bx, by))
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 91;
    const H: usize = 176;

    fn rows(start: usize, end: usize) -> Vec<u8> {
        (start..end)
            .flat_map(|y| {
                // 模拟段落、空行、色块和随行变化的字形。
                (0..W).flat_map(move |x| {
                    let seed = (y as u32 * 13579).wrapping_mul(0x9e37_79b9);
                    let ink = y % 18 < 12 && (seed.rotate_left(x as u32) & 7) < 3;
                    if ink {
                        [60, 48, (seed >> 24) as u8, 0]
                    } else {
                        [246, 249, 250, 0]
                    }
                })
            })
            .collect()
    }

    #[test]
    fn variable_steps_overlap_without_seams() {
        let mut prev = rows(0, H);
        let mut stitch = Stitch::new(W, H, &prev).unwrap();
        let mut offset = 0;
        for dy in [19, 57, 36, 94, 13] {
            offset += dy;
            let frame = rows(offset, H + offset);
            assert_eq!(stitch.append(&prev, &frame), Ok(Step::Added(dy)));
            prev = frame;
        }
        assert_eq!(stitch.height(), H + offset);
        assert_eq!(stitch.pixels(), rows(0, H + offset));
    }

    #[test]
    fn keeps_sticky_header_and_footer_once() {
        let (head, foot) = (17, 21);
        let bar = |height, color| [color, 102, 237, 0].repeat(W * height);
        let frame = |offset| {
            [
                bar(head, 15),
                rows(offset, H - head - foot + offset),
                bar(foot, 171),
            ]
            .concat()
        };
        let mut prev = frame(0);
        let mut stitch = Stitch::new(W, H, &prev).unwrap();
        let mut offset = 0;
        for dy in [38, 21, 66, 27] {
            offset += dy;
            let next = frame(offset);
            assert_eq!(stitch.append(&prev, &next), Ok(Step::Added(dy)));
            prev = next;
        }
        assert_eq!(
            stitch.pixels(),
            [
                bar(head, 15),
                rows(0, H - head - foot + offset),
                bar(foot, 171)
            ]
            .concat()
        );
    }

    #[test]
    fn stops_on_still_frames_and_rejects_ambiguous_motion() {
        let first = rows(0, H);
        let mut stitch = Stitch::new(W, H, &first).unwrap();
        let mut bottom = Bottom::default();
        for _ in 0..5 {
            assert!(!bottom.observe(&Step::Still, false));
        }
        for i in 1..=3 {
            let step = stitch.append(&first, &first).unwrap();
            assert_eq!(step, Step::Still);
            assert_eq!(bottom.observe(&step, true), i == 3);
        }
        assert!(!bottom.observe(&Step::Added(1), true));
        assert!(!bottom.observe(&Step::Still, true));
        let flat = vec![240; W * H * 4];
        assert_eq!(stitch.append(&flat, &flat), Ok(Step::Still));
        let alternating = |shift| {
            (0..H)
                .flat_map(|y| vec![if (y + shift) % 2 == 0 { 230 } else { 20 }; W * 4])
                .collect::<Vec<_>>()
        };
        assert_eq!(
            stitch.append(&alternating(0), &alternating(1)),
            Ok(Step::Unmatched)
        );
        assert_eq!(stitch.pixels(), first);
    }

    #[test]
    fn cap_keeps_partial_step_and_final_footer() {
        let frame = |offset| [rows(offset, H - 8 + offset), vec![238; 8 * W * 4]].concat();
        let first = frame(0);
        let mut stitch = Stitch::with_limit(W, H, &first, H + 11).unwrap();
        assert_eq!(stitch.append(&first, &frame(38)), Ok(Step::Limit));
        assert_eq!(stitch.height(), H + 11);
        assert_eq!(
            stitch.pixels(),
            frame(0)[..(H - 8) * W * 4]
                .iter()
                .copied()
                .chain(rows(H - 8, H - 8 + 11))
                .chain(vec![238; 8 * W * 4])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn production_limit_accounts_for_frame_buffers() {
        assert_eq!(Stitch::height_limit(700, 600), Ok(MAX_HEIGHT));
        assert_eq!(Stitch::height_limit(3840, 2160), Ok(MAX_BYTES / (3840 * 4)));
        assert_eq!(
            Stitch::height_limit(4000, 2650),
            Ok((SESSION_BYTES - 2 * 4000 * 2650 * 4) / (4000 * 4))
        );
        assert!(Stitch::height_limit(5000, 3000).is_err());
    }

    #[test]
    fn moving_scrollbar_does_not_hide_sticky_bands() {
        let frame = |offset| {
            let mut pixels = [
                [15, 102, 237, 0].repeat(W * 12),
                rows(offset, H - 24 + offset),
                [171, 102, 237, 0].repeat(W * 12),
            ]
            .concat();
            for (y, row) in pixels.chunks_exact_mut(W * 4).enumerate() {
                let color = if (offset..offset + 75).contains(&y) {
                    50
                } else {
                    220
                };
                row[(W - 4) * 4..].fill(color);
            }
            pixels
        };
        let first = frame(0);
        let second = frame(31);
        let mut stitch = Stitch::new(W, H, &first).unwrap();
        assert_eq!(stitch.append(&first, &second), Ok(Step::Added(31)));
        assert_eq!(stitch.height(), H + 31);
        assert_eq!(stitch.pixels()[..4], first[..4]);
        assert_eq!(
            stitch.pixels()[(H + 30) * W * 4..][..4],
            second[(H - 1) * W * 4..][..4]
        );
    }

    #[test]
    fn dock_checks_fullscreen_negative_origins_and_edges() {
        let screen = (-1920, -160, 0, 920);
        let full = (-1920, -160, 1920, 1080);
        for side in 0..4 {
            assert_eq!(dock(full, screen, (300, 46), 8, side), None);
        }
        let rect = (-1910, 100, 700, 400);
        assert_eq!(dock(rect, screen, (300, 46), 8, 0), Some((-1710, 508)));
        assert_eq!(dock(rect, screen, (300, 46), 8, 1), Some((-1710, 46)));
        assert_eq!(dock(rect, screen, (128, 142), 8, 2), None);
        assert_eq!(dock(rect, screen, (128, 142), 8, 3), Some((-1202, 229)));
        assert_eq!(
            dock((-150, 100, 150, 400), screen, (300, 46), 8, 0),
            Some((-300, 508))
        );
        assert_eq!(
            dock(full, (0, -160, 1920, 920), (128, 142), 8, 3),
            Some((8, 309))
        );
    }
}
