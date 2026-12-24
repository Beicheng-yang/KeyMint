//! 截图放大镜的布局和局部重绘范围。作者：yangyang

use crate::core::gfx::Area;

// theme::Surface::shadow 的最大模糊半径为 8，向下偏移 4 个物理像素。
const MARGIN: i32 = 12;

#[derive(Clone, Copy)]
pub(super) struct LensLayout {
    pub cell: i32,
    pub pad: i32,
    width: i32,
    height: i32,
    offset: i32,
}

impl LensLayout {
    pub fn new(scale: f64) -> Self {
        let u = |n: i32| (f64::from(n) * scale).round() as i32;
        let cell = u(12).max(1);
        let pad = u(5);
        let width = cell * 11 + pad * 2;
        Self {
            cell,
            pad,
            width,
            height: width + u(48),
            offset: u(22),
        }
    }

    pub fn buffer_size(self) -> (i32, i32) {
        (self.width + 2 * MARGIN, self.height + 2 * MARGIN)
    }

    pub fn card(self, (px, py): (i32, i32), monitor: Area) -> Area {
        let place = |p: i32, lo: i32, len: i32, size: i32| {
            let pos = if p + self.offset + size <= lo + len {
                p + self.offset
            } else {
                p - self.offset - size
            };
            pos.clamp(lo, (lo + len - size).max(lo))
        };
        Area {
            x: place(px, monitor.x, monitor.w, self.width),
            y: place(py, monitor.y, monitor.h, self.height),
            w: self.width,
            h: self.height,
        }
    }
}

// 阴影可以越过显示器边界，只按整个虚拟桌面的位图边界裁切。
pub(super) fn footprint(card: Area, width: i32, height: i32) -> Area {
    let x = (card.x - MARGIN).max(0);
    let y = (card.y - MARGIN).max(0);
    Area {
        x,
        y,
        w: (card.x + card.w + MARGIN).min(width) - x,
        h: (card.y + card.h + MARGIN).min(height) - y,
    }
}

// 保留上一次真正绘制的位置，不能用上一个鼠标消息的位置代替。
// Windows 可能把多次移动合并到同一次 WM_PAINT。
#[derive(Default)]
pub(super) struct LensCache {
    pub painted: Option<Area>,
}

impl LensCache {
    pub fn damage(&mut self, next: Area, background_changed: bool) -> Option<[Area; 2]> {
        if background_changed {
            self.painted = None;
        }
        self.painted.map(|old| [old, next])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(w: i32, h: i32) -> Area {
        Area { x: 0, y: 0, w, h }
    }

    #[test]
    fn lens_flips_at_edges_and_covers_shadow_at_all_scales() {
        let monitor = Area {
            x: 1920,
            y: 120,
            w: 2560,
            h: 1440,
        };
        for scale in [1., 1.25, 1.5, 1.75, 2., 3.] {
            let layout = LensLayout::new(scale);
            for p in [
                (1920, 120),
                (4479, 1559),
                (2200, 400),
                (4479, 120),
                (1920, 1559),
            ] {
                let card = layout.card(p, monitor);
                assert_eq!(card.w, layout.cell * 11 + layout.pad * 2);
                assert!(card.x >= monitor.x && card.y >= monitor.y);
                assert!(card.x + card.w <= 4480 && card.y + card.h <= 1560);
                assert_eq!(card.x > p.0, p.0 != 4479);
                assert_eq!(card.y > p.1, p.1 != 1559);
                let a = footprint(card, 4480, 1560);
                assert!(a.x <= card.x - 8 && a.y <= card.y - 8);
                assert!(a.x + a.w >= (card.x + card.w + 8).min(4480));
                assert!(a.y + a.h >= (card.y + card.h + 12).min(1560));
                assert!(a.w <= layout.buffer_size().0 && a.h <= layout.buffer_size().1);
            }
        }
    }

    #[test]
    fn desktop_edges_clip_the_patch_but_not_internal_monitor_seams() {
        let layout = LensLayout::new(1.);
        let small = layout.card((1, 1), screen(100, 100));
        assert!(footprint(small, 100, 100) == screen(100, 100));
        let edge = layout.card((1756, 868), screen(1920, 1080));
        let single = footprint(edge, 1920, 1080);
        let dual = footprint(edge, 3840, 1080);
        assert_eq!((single.x + single.w, single.y + single.h), (1920, 1080));
        assert_eq!(dual.x + dual.w, 1932);
    }

    #[test]
    fn coalesced_moves_restore_the_last_painted_position_until_background_changes() {
        let desktop = screen(3840, 2160);
        let layout = LensLayout::new(1.);
        let bounds = |p| footprint(layout.card(p, desktop), desktop.w, desktop.h);
        let mut cache = LensCache::default();
        let first = bounds((20, 40));
        assert!(cache.damage(first, false).is_none());
        cache.painted = Some(first);
        for p in [(21, 40), (650, 300), (3839, 2159)] {
            let next = bounds(p);
            let [old, new] = cache.damage(next, false).unwrap();
            assert!(old == first && new == next);
            assert!(old.w * old.h + new.w * new.h < desktop.w * desktop.h / 100);
        }
        assert!(cache.damage(bounds((5, 6)), true).is_none());
        assert!(cache.damage(first, false).is_none());
    }
}
