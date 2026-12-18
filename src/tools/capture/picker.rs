use super::overlay::*;
use super::*;
pub fn hex(c: u32) -> String {
    format!(
        "#{:02X}{:02X}{:02X}",
        c & 255,
        (c >> 8) & 255,
        (c >> 16) & 255
    )
}
impl Overlay {
    pub unsafe fn sample(&self, p: (i32, i32)) -> u32 {
        let i = (p.1 as usize * self.original.w as usize + p.0 as usize) * 4;
        let b = &self.original.pixels()[i..i + 3];
        u32::from_le_bytes([b[2], b[1], b[0], 0])
    }
    pub fn lens_visible(&self) -> bool {
        self.picking || self.selection.is_none() || self.start.is_some()
    }
    pub unsafe fn lens(&self, dc: HDC) {
        let (px, py) = self.pointer;
        let m = self.pointer_monitor;
        let cell = self.u(12).max(1);
        let side = cell * 11;
        let pad = self.u(5);
        let width = side + pad * 2;
        let height = width + self.u(48);
        let offset = self.u(22);
        let place = |p: i32, lo: i32, len: i32, sz: i32| {
            let pos = if p + offset + sz <= lo + len {
                p + offset
            } else {
                p - offset - sz
            };
            pos.clamp(lo, (lo + len - sz).max(lo))
        };
        let x = place(px, m.x, m.w, width);
        let y = place(py, m.y, m.h, height);
        self.frame.card(
            Area {
                x,
                y,
                w: width,
                h: height,
            },
            self.u(12),
        );
        let gx = x + pad;
        let gy = y + pad;
        // Keep the sampled pixel in the middle even when the source intersects a desktop edge.
        let left = (px - 5).max(0);
        let top = (py - 5).max(0);
        let sw = (px + 6).min(self.original.w) - left;
        let sh = (py + 6).min(self.original.h) - top;
        SetStretchBltMode(dc, COLORONCOLOR);
        StretchBlt(
            dc,
            gx + (left - px + 5) * cell,
            gy + (top - py + 5) * cell,
            sw * cell,
            sh * cell,
            self.original.dc,
            left,
            top,
            sw,
            sh,
            SRCCOPY,
        );
        let pen = CreatePen(PS_SOLID, 1, mica::SECONDARY);
        let old = SelectObject(dc, pen);
        for i in 0..=11 {
            MoveToEx(dc, gx + i * cell, gy, null_mut());
            LineTo(dc, gx + i * cell, gy + side);
            MoveToEx(dc, gx, gy + i * cell, null_mut());
            LineTo(dc, gx + side, gy + i * cell);
        }
        SelectObject(dc, old);
        DeleteObject(pen);
        let outline = CreatePen(PS_SOLID, self.u(2), TEAL);
        let old = SelectObject(dc, outline);
        let brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        let (left, top) = (gx + 5 * cell, gy + 5 * cell);
        let (right, bottom) = (left + cell, top + cell);
        Rectangle(dc, left, top, right + 1, bottom + 1);
        let (cx, cy) = (left + cell / 2, top + cell / 2);
        let tick = cell / 2;
        for ((x, y), (end_x, end_y)) in [
            ((left, cy), (left - tick, cy)),
            ((right, cy), (right + tick, cy)),
            ((cx, top), (cx, top - tick)),
            ((cx, bottom), (cx, bottom + tick)),
        ] {
            MoveToEx(dc, x, y, null_mut());
            LineTo(dc, end_x, end_y);
        }
        SelectObject(dc, brush);
        SelectObject(dc, old);
        DeleteObject(outline);
        let c = self.sample(self.pointer);
        let line = Area {
            x,
            y: gy + side + self.u(2),
            w: width,
            h: self.u(23),
        };
        label(dc, line, &hex(c), INK);
        label(
            dc,
            Area {
                y: line.y + line.h,
                ..line
            },
            if self.picking {
                "单击用色 · C 复制"
            } else {
                "C 复制色值"
            },
            TEAL,
        );
    }
    pub unsafe fn choose_color(&mut self, hwnd: HWND) {
        let mut dlg: CHOOSECOLORW = zeroed();
        dlg.lStructSize = size_of::<CHOOSECOLORW>() as _;
        dlg.hwndOwner = hwnd;
        dlg.rgbResult = self.color;
        dlg.lpCustColors = self.custom.as_mut_ptr();
        dlg.Flags = CC_RGBINIT | CC_FULLOPEN;
        if ChooseColorW(&mut dlg) != 0 {
            self.color = dlg.rgbResult;
        }
    }
}
pub fn copy_hex(c: u32) -> Result<crate::tools::clipboard::monitor::CopyReply> {
    let text = wide(&hex(c));
    copy_text(&text)
}
