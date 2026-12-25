//! 录屏准备态选区覆盖层的局部重绘矩形与手柄命中范围。作者：yangyang

use crate::core::gfx::Area;

// 与 src/ui/theme.rs 的 mica_teal::WINDOW_SHADOW 保持一致：(offset, blur, spread)。
const WINDOW_SHADOW_EXTENTS: [(i32, i32, i32); 2] = [(1, 3, 0), (10, 28, -4)];

pub(super) const HANDLE_POINTS: [(i32, i32); 8] = [
    (-1, -1),
    (1, -1),
    (-1, 1),
    (1, 1),
    (0, -1),
    (0, 1),
    (-1, 0),
    (1, 0),
];

fn px(value: i32, dpi: u32) -> i32 {
    (f64::from(value) * f64::from(dpi) / 96.0).round() as i32
}

pub(super) fn expand(r: Area, pad: i32) -> Area {
    Area {
        x: r.x - pad,
        y: r.y - pad,
        w: r.w + 2 * pad,
        h: r.h + 2 * pad,
    }
}

pub(super) fn intersect(a: Area, b: Area) -> Option<Area> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = (a.x + a.w).min(b.x + b.w) - x;
    let h = (a.y + a.h).min(b.y + b.h) - y;
    (w > 0 && h > 0).then_some(Area { x, y, w, h })
}

pub(super) fn intersects(a: Area, b: Area) -> bool {
    intersect(a, b).is_some()
}

pub(super) fn contains_area(outer: Area, inner: Area) -> bool {
    inner.w >= 0
        && inner.h >= 0
        && inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.w <= outer.x + outer.w
        && inner.y + inner.h <= outer.y + outer.h
}

pub(super) fn clip(a: Area, width: i32, height: i32) -> Option<Area> {
    intersect(
        a,
        Area {
            x: 0,
            y: 0,
            w: width,
            h: height,
        },
    )
}

/// 覆盖 WINDOW_SHADOW 两层高斯模糊阴影及 shape() 的 1px 抗锯齿外扩边界。
pub(super) fn window_shadow_bounds(r: Area, dpi: u32) -> Area {
    let mut left = r.x - 1;
    let mut top = r.y - 1;
    let mut right = r.x + r.w + 1;
    let mut bottom = r.y + r.h + 1;
    for (offset, blur, spread) in WINDOW_SHADOW_EXTENTS {
        let pad = px(blur, dpi) + px(spread, dpi);
        let off = px(offset, dpi);
        left = left.min(r.x - pad);
        top = top.min(r.y + off - pad);
        right = right.max(r.x + r.w + pad);
        bottom = bottom.max(r.y + r.h + off + pad);
    }
    Area {
        x: left,
        y: top,
        w: (right - left).max(0),
        h: (bottom - top).max(0),
    }
}

/// 计算 `a` 中选区外框（外 1px 对比白边 + 内 1px 青色边）的四条瘦矩形。
fn selection_border_strips(a: Area) -> [Area; 4] {
    let outer = expand(a, 2);
    let thick = 4;
    [
        Area {
            x: outer.x,
            y: outer.y,
            w: outer.w,
            h: thick,
        },
        Area {
            x: outer.x,
            y: outer.y + outer.h - thick,
            w: outer.w,
            h: thick,
        },
        Area {
            x: outer.x,
            y: outer.y,
            w: thick,
            h: outer.h,
        },
        Area {
            x: outer.x + outer.w - thick,
            y: outer.y,
            w: thick,
            h: outer.h,
        },
    ]
}

/// 将 `a \ b` 拆分为最多 4 条不重叠矩形，避免窗口悬停或拖拽选区时无效重绘重叠内部。
fn push_diff(out: &mut Vec<Area>, a: Area, b: Area) {
    let Some(ix) = intersect(a, b) else {
        if a.w > 0 && a.h > 0 {
            out.push(a);
        }
        return;
    };
    let candidates = [
        Area {
            x: a.x,
            y: a.y,
            w: a.w,
            h: ix.y - a.y,
        },
        Area {
            x: a.x,
            y: ix.y + ix.h,
            w: a.w,
            h: (a.y + a.h) - (ix.y + ix.h),
        },
        Area {
            x: a.x,
            y: ix.y,
            w: ix.x - a.x,
            h: ix.h,
        },
        Area {
            x: ix.x + ix.w,
            y: ix.y,
            w: (a.x + a.w) - (ix.x + ix.w),
            h: ix.h,
        },
    ];
    for r in candidates {
        if r.w > 0 && r.h > 0 {
            out.push(r);
        }
    }
}

/// 计算两个选区状态变化时需要重绘的矩形集合（内部差集 + 双边描边）。
fn selection_diff(old: Option<Area>, new: Option<Area>) -> Vec<Area> {
    let mut out = Vec::with_capacity(16);
    match (old, new) {
        (Some(a), Some(b)) if a == b => {}
        (Some(a), Some(b)) => {
            push_diff(&mut out, a, b);
            push_diff(&mut out, b, a);
            out.extend_from_slice(&selection_border_strips(a));
            out.extend_from_slice(&selection_border_strips(b));
        }
        (Some(a), None) => {
            out.push(expand(a, 2));
        }
        (None, Some(b)) => {
            out.push(expand(b, 2));
        }
        (None, None) => {}
    }
    out
}

fn handle_rect(a: Area, (hx, hy): (i32, i32), scale: f64) -> Area {
    let u = |n: i32| (f64::from(n) * scale).round() as i32;
    let w = u(if hx == 0 {
        16
    } else if hy == 0 {
        6
    } else {
        10
    });
    let h = u(if hy == 0 {
        16
    } else if hx == 0 {
        6
    } else {
        10
    });
    Area {
        x: a.x + (hx + 1) * a.w / 2 - w / 2,
        y: a.y + (hy + 1) * a.h / 2 - h / 2,
        w,
        h,
    }
}

pub(super) fn handle_rects(a: Area, scale: f64) -> [Area; 8] {
    let mut rects = [Area::default(); 8];
    for (idx, pt) in HANDLE_POINTS.into_iter().enumerate() {
        rects[idx] = handle_rect(a, pt, scale);
    }
    rects
}

pub(super) fn hovered_handle(a: Area, p: (i32, i32), scale: f64) -> Option<usize> {
    HANDLE_POINTS.into_iter().position(|pt| {
        let r = expand(handle_rect(a, pt, scale), 4);
        p.0 >= r.x && p.0 < r.x + r.w && p.1 >= r.y && p.1 < r.y + r.h
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PrepareCursor {
    Cross,
    Hand,
    SizeAll,
    SizeNs,
    SizeWe,
    SizeNwse,
    SizeNesw,
}

/// 根据选区交互状态决定准备态浮窗光标，确保 WM_SETCURSOR 与 WM_MOUSEMOVE 结果严格一致。
pub(super) fn resolve_prepare_cursor(
    dragging_bar: bool,
    adjusting: bool,
    adjust_resize: Option<PrepareCursor>,
    selecting: bool,
    is_grip: bool,
    over_button: bool,
    hover_resize: Option<PrepareCursor>,
) -> PrepareCursor {
    if dragging_bar {
        PrepareCursor::SizeAll
    } else if adjusting {
        adjust_resize.unwrap_or(PrepareCursor::Cross)
    } else if selecting {
        PrepareCursor::Cross
    } else if is_grip {
        PrepareCursor::SizeAll
    } else if over_button {
        PrepareCursor::Hand
    } else if let Some(resize) = hover_resize {
        resize
    } else {
        PrepareCursor::Cross
    }
}

#[derive(Clone, Default)]
pub(super) struct PaintedSnapshot {
    pub active: Option<Area>,
    pub show_handles: bool,
    pub handles: [Area; 8],
    pub hover_btn_rect: Option<Area>,
    pub hover_handle: Option<usize>,
    pub badge: Option<Area>,
    pub capsule: Option<Area>,
    pub popover: Option<Area>,
    pub tooltip: Option<Area>,
    pub fullscreen_hint: Option<Area>,
    pub idle_bar: Option<Area>,
}

impl PaintedSnapshot {
    /// 汇总“上次真正绘制”与“当前待绘制”之间变化的所有脏矩形。
    /// 使用上次实际绘制快照可确保合并多次 WM_MOUSEMOVE 后不留残影。
    pub fn scene_damage(&self, next: &Self) -> Vec<Area> {
        let mut out = selection_diff(self.active, next.active);
        if self.show_handles != next.show_handles || self.active != next.active {
            if self.show_handles {
                out.extend(self.handles.into_iter().map(|r| expand(r, 2)));
            }
            if next.show_handles {
                out.extend(next.handles.into_iter().map(|r| expand(r, 2)));
            }
        } else if self.hover_handle != next.hover_handle {
            if let Some(i) = self.hover_handle {
                out.push(expand(self.handles[i], 2));
            }
            if let Some(i) = next.hover_handle {
                out.push(expand(next.handles[i], 2));
            }
        }
        for (a, b) in [
            (self.badge, next.badge),
            (self.capsule, next.capsule),
            (self.popover, next.popover),
            (self.tooltip, next.tooltip),
            (self.fullscreen_hint, next.fullscreen_hint),
            (self.idle_bar, next.idle_bar),
        ] {
            if a != b {
                if let Some(r) = a {
                    out.push(r);
                }
                if let Some(r) = b {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn capsule_damage(&self, next: &Self) -> Vec<Area> {
        let mut out = Vec::with_capacity(6);
        for (a, b) in [
            (self.capsule, next.capsule),
            (self.popover, next.popover),
            (self.tooltip, next.tooltip),
        ] {
            if a != b {
                if let Some(r) = a {
                    out.push(r);
                }
                if let Some(r) = b {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn hover_damage(
        &self,
        next_btn_rect: Option<Area>,
        next_tooltip: Option<Area>,
        next_handle: Option<usize>,
        active_handles: &[Area; 8],
    ) -> Vec<Area> {
        let mut out = Vec::with_capacity(6);
        if self.hover_btn_rect != next_btn_rect {
            if let Some(r) = self.hover_btn_rect {
                out.push(expand(r, 2));
            }
            if let Some(r) = next_btn_rect {
                out.push(expand(r, 2));
            }
        }
        if self.tooltip != next_tooltip {
            if let Some(r) = self.tooltip {
                out.push(expand(r, 2));
            }
            if let Some(r) = next_tooltip {
                out.push(expand(r, 2));
            }
        }
        if self.hover_handle != next_handle {
            if let Some(i) = self.hover_handle {
                out.push(expand(self.handles[i], 2));
            }
            if let Some(i) = next_handle {
                out.push(expand(active_handles[i], 2));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, w: i32, h: i32) -> Area {
        Area { x, y, w, h }
    }

    #[test]
    fn window_shadow_bounds_cover_all_dpi_scales_and_aa_border() {
        let card = area(100, 200, 320, 46);
        let s96 = window_shadow_bounds(card, 96);
        assert_eq!(s96.x, card.x - 24);
        assert_eq!(s96.y, card.y - 14);
        assert_eq!(s96.x + s96.w, card.x + card.w + 24);
        assert_eq!(s96.y + s96.h, card.y + card.h + 34);

        for dpi in [96u32, 120, 144, 168, 192, 288] {
            let b = window_shadow_bounds(card, dpi);
            let outer_pad = px(28, dpi) + px(-4, dpi);
            let off = px(10, dpi);
            assert!(b.x <= card.x - outer_pad);
            assert!(b.y <= card.y + off - outer_pad);
            assert!(b.x + b.w >= card.x + card.w + outer_pad);
            assert!(b.y + b.h >= card.y + card.h + off + outer_pad);
            assert!(contains_area(b, expand(card, 1)));
        }
    }

    #[test]
    fn push_diff_emits_only_symmetric_difference_without_interior_repaint() {
        let a = area(100, 100, 500, 400);
        let b = area(200, 150, 200, 150);
        let mut diff = Vec::new();
        push_diff(&mut diff, a, b);
        assert!(!diff.is_empty());
        let total: i32 = diff.iter().map(|r| r.w * r.h).sum();
        assert_eq!(total, a.w * a.h - b.w * b.h);
        for r in &diff {
            assert!(!intersects(*r, b));
        }

        let mut same = Vec::new();
        push_diff(&mut same, a, a);
        assert!(same.is_empty());

        let mut disjoint = Vec::new();
        let c = area(800, 800, 50, 50);
        push_diff(&mut disjoint, a, c);
        assert_eq!(disjoint.len(), 1);
        assert!(disjoint[0] == a);
    }

    #[test]
    fn hover_damage_is_empty_when_pointer_stays_off_buttons_and_handles() {
        let sel = area(200, 200, 600, 400);
        let handles = handle_rects(sel, 1.5);
        assert!(hovered_handle(sel, (400, 400), 1.5).is_none());
        let painted = PaintedSnapshot {
            active: Some(sel),
            show_handles: true,
            handles,
            ..Default::default()
        };
        // 在选区内或空白处移动，未命中按钮或手柄时零脏矩形。
        assert!(painted.hover_damage(None, None, None, &handles).is_empty());

        // 进入左上角手柄时仅重绘该手柄区域。
        let h0 = hovered_handle(sel, (200, 200), 1.5).unwrap();
        let d = painted.hover_damage(None, None, Some(h0), &handles);
        assert_eq!(d.len(), 1);
        assert!(contains_area(d[0], handles[h0]));
        assert!(d[0].w * d[0].h < 1000);
    }

    #[test]
    fn coalesced_hover_and_capsule_moves_clear_last_painted_state() {
        let btn_a = area(100, 500, 32, 32);
        let tip_a = area(80, 466, 90, 26);
        let btn_c = area(180, 500, 32, 32);
        let tip_c = area(160, 466, 90, 26);
        let handles = handle_rects(area(100, 100, 400, 300), 1.0);
        let painted = PaintedSnapshot {
            active: Some(area(100, 100, 400, 300)),
            show_handles: true,
            handles,
            hover_btn_rect: Some(btn_a),
            tooltip: Some(tip_a),
            capsule: Some(area(70, 480, 420, 90)),
            ..Default::default()
        };
        let d = painted.hover_damage(Some(btn_c), Some(tip_c), None, &handles);
        assert!(d.iter().any(|r| contains_area(*r, btn_a)));
        assert!(d.iter().any(|r| contains_area(*r, btn_c)));
        assert!(d.iter().any(|r| contains_area(*r, tip_a)));
        assert!(d.iter().any(|r| contains_area(*r, tip_c)));

        let mut moved = painted.clone();
        moved.capsule = Some(area(120, 510, 420, 90));
        let cap_diff = painted.capsule_damage(&moved);
        assert_eq!(cap_diff.len(), 2);
        assert!(cap_diff[0] == painted.capsule.unwrap());
        assert!(cap_diff[1] == moved.capsule.unwrap());
    }

    #[test]
    fn handle_rects_hit_and_clip_respect_desktop_bounds() {
        let sel = area(100, 120, 300, 200);
        let rects = handle_rects(sel, 1.0);
        for (idx, r) in rects.iter().enumerate() {
            assert_eq!(
                hovered_handle(sel, (r.x + r.w / 2, r.y + r.h / 2), 1.0),
                Some(idx)
            );
        }
        assert!(clip(area(-10, -10, 20, 20), 100, 100).unwrap() == area(0, 0, 10, 10));
        assert!(clip(area(100, 100, 20, 20), 100, 100).is_none());
    }

    #[test]
    fn resolve_prepare_cursor_matches_every_interaction_state() {
        // 默认/悬停空白处与框选拖拽中：始终保持十字准心。
        assert_eq!(
            resolve_prepare_cursor(false, false, None, false, false, false, None),
            PrepareCursor::Cross
        );
        assert_eq!(
            resolve_prepare_cursor(false, false, None, true, false, true, Some(PrepareCursor::SizeNs)),
            PrepareCursor::Cross
        );
        // 拖动工具条手柄优先于按钮与缩放手柄。
        assert_eq!(
            resolve_prepare_cursor(true, false, None, false, false, false, None),
            PrepareCursor::SizeAll
        );
        assert_eq!(
            resolve_prepare_cursor(false, false, None, false, true, true, None),
            PrepareCursor::SizeAll
        );
        // 调整选区时保持对应方向缩放光标，整体移动保持十字准心。
        assert_eq!(
            resolve_prepare_cursor(false, true, Some(PrepareCursor::SizeNwse), false, false, true, None),
            PrepareCursor::SizeNwse
        );
        assert_eq!(
            resolve_prepare_cursor(false, true, None, false, false, true, Some(PrepareCursor::SizeWe)),
            PrepareCursor::Cross
        );
        // 悬停普通按钮优先于缩放手柄。
        assert_eq!(
            resolve_prepare_cursor(false, false, None, false, false, true, Some(PrepareCursor::SizeNesw)),
            PrepareCursor::Hand
        );
        assert_eq!(
            resolve_prepare_cursor(false, false, None, false, false, false, Some(PrepareCursor::SizeWe)),
            PrepareCursor::SizeWe
        );
    }
}
