//! 录屏会话状态、QPC 统一暂停时间线与选区/画外停靠纯几何计算。
//! 作者：yangyang

use crate::core::config::RecordQuality;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn intersects(self, other: Self) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    pub fn contains_rect(self, inner: Self) -> bool {
        inner.x >= self.x
            && inner.y >= self.y
            && inner.right() <= self.right()
            && inner.bottom() <= self.bottom()
    }

    pub fn inflated(self, pad: i32) -> Self {
        Self {
            x: self.x - pad,
            y: self.y - pad,
            w: self.w + 2 * pad,
            h: self.h + 2 * pad,
        }
    }
}

#[cfg(windows)]
impl From<crate::core::gfx::Area> for Rect {
    fn from(a: crate::core::gfx::Area) -> Self {
        Self {
            x: a.x,
            y: a.y,
            w: a.w,
            h: a.h,
        }
    }
}

#[cfg(windows)]
impl From<Rect> for crate::core::gfx::Area {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

/// 将选区物理宽高按画质档位等比缩放并向下偶数对齐（最小 2×2），绝不越界采样到选区之外。
pub fn compute_output_size(cap_w: i32, cap_h: i32, quality: RecordQuality) -> (i32, i32) {
    let w = (cap_w & !1).max(2);
    let h = (cap_h & !1).max(2);
    let max_long = match quality {
        RecordQuality::Standard => 1280,
        RecordQuality::Hd => 1920,
        RecordQuality::Original => return (w, h),
    };
    let long = w.max(h);
    if long <= max_long {
        return (w, h);
    }
    let scale = max_long as f64 / long as f64;
    let out_w = (((w as f64 * scale).round() as i32) & !1).clamp(2, max_long);
    let out_h = (((h as f64 * scale).round() as i32) & !1).clamp(2, max_long);
    (out_w, out_h)
}

/// 计算迷你控制条在选区外接矩形之外的停靠坐标（下 → 上 → 右/左 → 相邻屏），始终留出至少 `min_gap` 间距。
/// 若全屏等场景下没有任何合法画外空间，返回 `None` 以隐藏外置条并避免录进画面。
pub fn place_outside_selection(
    sel: Rect,
    bar_size: (i32, i32),
    monitors: &[Rect],
    min_gap: i32,
) -> Option<(i32, i32)> {
    let (bw, bh) = bar_size;
    if bw <= 0 || bh <= 0 || monitors.is_empty() {
        return None;
    }
    let forbidden = sel.inflated(min_gap);
    let preferred_gap = 14.max(min_gap);

    let fits = |x: i32, y: i32, monitor: Rect| -> bool {
        let candidate = Rect { x, y, w: bw, h: bh };
        monitor.contains_rect(candidate) && !candidate.intersects(forbidden)
    };

    let primary_monitor = monitors
        .iter()
        .copied()
        .max_by_key(|m| {
            let ix = (m.right().min(sel.right()) - m.x.max(sel.x)).max(0);
            let iy = (m.bottom().min(sel.bottom()) - m.y.max(sel.y)).max(0);
            i64::from(ix) * i64::from(iy)
        })
        .unwrap_or(monitors[0]);

    let center_x = |m: Rect| (sel.x + (sel.w - bw) / 2).clamp(m.x, (m.right() - bw).max(m.x));
    let center_y = |m: Rect| (sel.y + (sel.h - bh) / 2).clamp(m.y, (m.bottom() - bh).max(m.y));

    for gap in [preferred_gap, min_gap] {
        // 1. 选区下方居中
        let x = center_x(primary_monitor);
        let y_below = sel.bottom() + gap;
        if fits(x, y_below, primary_monitor) {
            return Some((x, y_below));
        }
        // 2. 选区上方居中
        let y_above = sel.y - gap - bh;
        if fits(x, y_above, primary_monitor) {
            return Some((x, y_above));
        }
        // 3. 选区右侧 / 左侧垂直居中
        let y = center_y(primary_monitor);
        let x_right = sel.right() + gap;
        if fits(x_right, y, primary_monitor) {
            return Some((x_right, y));
        }
        let x_left = sel.x - gap - bw;
        if fits(x_left, y, primary_monitor) {
            return Some((x_left, y));
        }
    }

    // 4. 尝试相邻显示器
    for &m in monitors {
        if m == primary_monitor || m.w < bw || m.h < bh {
            continue;
        }
        let candidates = [
            (m.x + (m.w - bw) / 2, m.bottom() - bh - preferred_gap),
            (m.x + (m.w - bw) / 2, m.y + preferred_gap),
            (m.x + preferred_gap, m.y + (m.h - bh) / 2),
            (m.right() - bw - preferred_gap, m.y + (m.h - bh) / 2),
        ];
        for (cx, cy) in candidates {
            let x = cx.clamp(m.x, m.right() - bw);
            let y = cy.clamp(m.y, m.bottom() - bh);
            if fits(x, y, m) {
                return Some((x, y));
            }
        }
    }

    None
}

/// 计算 1809 安全画外红框的四条独立矩形（上、下、左、右），全部像素严格落在 `sel` 外侧。
/// 若至少一条边完全超出虚拟桌面则仍可显示其余安全边；若选区覆盖整个虚拟桌面则返回 `None`。
pub fn outer_frame_bands(sel: Rect, virtual_bounds: Rect, pad: i32) -> Option<[Rect; 4]> {
    let top = Rect {
        x: sel.x - pad,
        y: sel.y - pad,
        w: sel.w + 2 * pad,
        h: pad,
    };
    let bottom = Rect {
        x: sel.x - pad,
        y: sel.bottom(),
        w: sel.w + 2 * pad,
        h: pad,
    };
    let left = Rect {
        x: sel.x - pad,
        y: sel.y,
        w: pad,
        h: sel.h,
    };
    let right = Rect {
        x: sel.right(),
        y: sel.y,
        w: pad,
        h: sel.h,
    };
    let any_visible = [top, bottom, left, right]
        .into_iter()
        .any(|band| band.intersects(virtual_bounds));
    if !any_visible || sel.contains_rect(virtual_bounds) {
        None
    } else {
        Some([top, bottom, left, right])
    }
}

/// 单调 QPC 时间线（映射到 100ns 单位），支持暂停期间零累计时长与单调不回退。
#[derive(Clone, Debug)]
pub struct Timeline {
    start_qpc: u64,
    freq: u64,
    paused_total_ticks: u64,
    pause_started_qpc: Option<u64>,
}

impl Timeline {
    pub fn new(start_qpc: u64, freq: u64) -> Self {
        Self {
            start_qpc,
            freq: freq.max(1),
            paused_total_ticks: 0,
            pause_started_qpc: None,
        }
    }

    pub fn ticks_to_100ns(ticks: u64, freq: u64) -> i64 {
        let freq = u128::from(freq.max(1));
        ((u128::from(ticks) * 10_000_000) / freq) as i64
    }

    pub fn is_paused(&self) -> bool {
        self.pause_started_qpc.is_some()
    }

    pub fn effective_ticks(&self, now_qpc: u64) -> u64 {
        let end = self.pause_started_qpc.unwrap_or(now_qpc);
        end.saturating_sub(self.start_qpc)
            .saturating_sub(self.paused_total_ticks)
    }

    pub fn effective_100ns(&self, now_qpc: u64) -> i64 {
        Self::ticks_to_100ns(self.effective_ticks(now_qpc), self.freq)
    }

    pub fn elapsed_secs(&self, now_qpc: u64) -> u64 {
        (self.effective_100ns(now_qpc).max(0) as u64) / 10_000_000
    }

    pub fn pause(&mut self, now_qpc: u64) {
        if self.pause_started_qpc.is_none() {
            self.pause_started_qpc = Some(now_qpc.max(self.start_qpc));
        }
    }

    pub fn resume(&mut self, now_qpc: u64) {
        if let Some(started) = self.pause_started_qpc.take() {
            self.paused_total_ticks = self
                .paused_total_ticks
                .saturating_add(now_qpc.saturating_sub(started));
        }
    }
}

#[cfg(windows)]
pub fn qpc_now() -> u64 {
    let mut v = 0i64;
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut v);
    }
    v.max(0) as u64
}

#[cfg(windows)]
pub fn qpc_freq() -> u64 {
    let mut v = 1i64;
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut v);
    }
    v.max(1) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_aligns_even_and_scales_by_quality() {
        assert_eq!(
            compute_output_size(801, 603, RecordQuality::Original),
            (800, 602)
        );
        assert_eq!(
            compute_output_size(3840, 2160, RecordQuality::Hd),
            (1920, 1080)
        );
        assert_eq!(
            compute_output_size(2560, 1440, RecordQuality::Standard),
            (1280, 720)
        );
        assert_eq!(
            compute_output_size(1000, 501, RecordQuality::Standard),
            (1000, 500)
        );
        assert_eq!(compute_output_size(1, 1, RecordQuality::Standard), (2, 2));
    }

    #[test]
    fn outside_placement_respects_priority_and_hides_fullscreen() {
        let mon = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let bar = (220, 40);

        // 1. 默认停靠下方
        let below = place_outside_selection(
            Rect {
                x: 400,
                y: 200,
                w: 800,
                h: 500,
            },
            bar,
            &[mon],
            6,
        )
        .unwrap();
        assert_eq!(below, (690, 714));

        // 2. 贴底时自动翻到上方
        let above = place_outside_selection(
            Rect {
                x: 400,
                y: 500,
                w: 800,
                h: 570,
            },
            bar,
            &[mon],
            6,
        )
        .unwrap();
        assert_eq!(above, (690, 446));

        // 3. 上下都满时停靠右侧/左侧
        let side = place_outside_selection(
            Rect {
                x: 300,
                y: 0,
                w: 900,
                h: 1080,
            },
            bar,
            &[mon],
            6,
        )
        .unwrap();
        assert_eq!(side, (1214, 520));

        // 4. 单屏全屏：无任何画外空间，返回 None
        assert_eq!(place_outside_selection(mon, bar, &[mon], 6), None);

        // 5. 双屏全屏：自动停靠到相邻副屏
        let mon2 = Rect {
            x: 1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let adj = place_outside_selection(mon, bar, &[mon, mon2], 6).unwrap();
        assert!(mon2.contains_rect(Rect {
            x: adj.0,
            y: adj.1,
            w: bar.0,
            h: bar.1,
        }));
    }

    #[test]
    fn outer_frame_never_overlaps_selection() {
        let mon = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let sel = Rect {
            x: 100,
            y: 100,
            w: 640,
            h: 480,
        };
        let bands = outer_frame_bands(sel, mon, 6).unwrap();
        for band in bands {
            assert!(!band.intersects(sel), "band {band:?} overlaps sel");
        }
        assert!(outer_frame_bands(mon, mon, 6).is_none());
    }

    #[test]
    fn timeline_skips_paused_duration_accurately() {
        let freq = 10_000_000; // 1 tick = 100ns
        let mut tl = Timeline::new(1_000_000, freq);
        assert_eq!(tl.effective_100ns(11_000_000), 10_000_000); // 1s

        tl.pause(21_000_000); // 2s
        assert!(tl.is_paused());
        assert_eq!(tl.effective_100ns(51_000_000), 20_000_000); // frozen at 2s

        tl.resume(71_000_000); // 5s paused
        assert!(!tl.is_paused());
        assert_eq!(tl.effective_100ns(81_000_000), 30_000_000); // 3s effective
        assert_eq!(tl.elapsed_secs(81_000_000), 3);
    }
}
