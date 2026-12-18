use super::overlay::*;
use super::*;

#[derive(Clone, Copy)]
pub struct Handle(i32, i32);
const HANDLES: [Handle; 8] = [
    Handle(-1, -1),
    Handle(1, -1),
    Handle(-1, 1),
    Handle(1, 1),
    Handle(0, -1),
    Handle(0, 1),
    Handle(-1, 0),
    Handle(1, 0),
];

impl Handle {
    fn area(self, a: Area, scale: f64) -> Area {
        let u = |n: f64| (n * scale).round() as i32;
        let w = u(if self.0 == 0 {
            14.
        } else if self.1 == 0 {
            6.
        } else {
            10.
        });
        let h = u(if self.1 == 0 {
            14.
        } else if self.0 == 0 {
            6.
        } else {
            10.
        });
        Area {
            x: a.x + (self.0 + 1) * a.w / 2 - w / 2,
            y: a.y + (self.1 + 1) * a.h / 2 - h / 2,
            w,
            h,
        }
    }
    pub fn hit(a: Area, p: (i32, i32), scale: f64) -> Option<Self> {
        HANDLES
            .into_iter()
            .find(|h| mica::inset(h.area(a, scale), -2).contains(p))
    }
    pub fn cursor(self) -> *const u16 {
        match (self.0, self.1) {
            (0, _) => IDC_SIZENS,
            (_, 0) => IDC_SIZEWE,
            (x, y) if x == y => IDC_SIZENWSE,
            _ => IDC_SIZENESW,
        }
    }
    pub fn resize(self, a: Area, (dx, dy): (i32, i32), (w, h): (i32, i32)) -> Area {
        let right = a.x + a.w;
        let bottom = a.y + a.h;
        let x = if self.0 < 0 {
            (a.x + dx).clamp(0, right - 1)
        } else {
            a.x
        };
        let y = if self.1 < 0 {
            (a.y + dy).clamp(0, bottom - 1)
        } else {
            a.y
        };
        let end_x = if self.0 > 0 {
            (right + dx).clamp(x + 1, w)
        } else {
            right
        };
        let end_y = if self.1 > 0 {
            (bottom + dy).clamp(y + 1, h)
        } else {
            bottom
        };
        Area {
            x,
            y,
            w: end_x - x,
            h: end_y - y,
        }
    }
}

pub unsafe fn draw(ui: &Overlay, a: Area) {
    let frame = &ui.frame;
    GdiFlush();
    for (r, color) in [(a, TEAL), (mica::inset(a, 1), WHITE)] {
        if r.w <= 0 || r.h <= 0 {
            continue;
        }
        let rect = RECT {
            left: r.x,
            top: r.y,
            right: r.x + r.w,
            bottom: r.y + r.h,
        };
        SetDCBrushColor(frame.dc, color);
        FrameRect(frame.dc, &rect, GetStockObject(DC_BRUSH));
    }
    if ui.selection.is_some() && (!ui.dragging || ui.adjustment.is_some()) {
        for handle in HANDLES {
            let r = handle.area(a, ui.scale);
            let radius = r.w.min(r.h) / 2;
            frame.shadow(r, radius);
            frame.rounded(r, radius, WHITE, 1., Some((TEAL, ui.u(2) as f32)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_and_resize_bounds() {
        let a = Area {
            x: 20,
            y: 30,
            w: 80,
            h: 60,
        };
        for handle in HANDLES {
            let r = handle.area(a, 1.);
            assert_eq!(
                Handle::hit(a, (r.x + r.w / 2, r.y + r.h / 2), 1.)
                    .unwrap()
                    .cursor(),
                handle.cursor()
            );
        }
        let r = Handle(-1, 1).resize(a, (-100, 300), (200, 200));
        assert_eq!((r.x, r.y, r.w, r.h), (0, 30, 100, 170));
        assert_eq!(Handle(1, 0).resize(a, (-100, 0), (200, 200)).w, 1);
    }
}
