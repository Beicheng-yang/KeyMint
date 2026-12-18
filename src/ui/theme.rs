use crate::core::{gfx::*, win::*};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;

pub use crate::shape::{distance, inset};

pub(crate) const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

pub const INK: u32 = rgb(27, 31, 36);
pub const SECONDARY: u32 = rgb(87, 96, 106);
pub const PANEL: u32 = rgb(245, 247, 249);
pub const EDGE: u32 = rgb(217, 224, 231);
pub const TEAL: u32 = rgb(15, 138, 120);
pub const HOVER: u32 = rgb(227, 244, 240);
pub const ACTIVE: u32 = rgb(215, 233, 232);
pub const WHITE: u32 = rgb(255, 255, 255);

impl Surface {
    pub unsafe fn raster(&self, r: Area, color: u32, alpha: impl Fn(i32, i32) -> f32) {
        GdiFlush();
        let channels = [(color >> 16) as u8, (color >> 8) as u8, color as u8];
        let pixels = slice::from_raw_parts_mut(self.bits, self.w as usize * self.h as usize * 4);
        for y in r.y.max(0)..(r.y + r.h).min(self.h) {
            for x in r.x.max(0)..(r.x + r.w).min(self.w) {
                let a = (alpha(x, y).clamp(0., 1.) * 255.).round() as u32;
                let offset = ((y * self.w + x) * 4) as usize;
                for (dst, src) in pixels[offset..offset + 3].iter_mut().zip(channels) {
                    *dst = ((*dst as u32 * (255 - a) + src as u32 * a + 127) / 255) as u8;
                }
            }
        }
    }
    pub unsafe fn rounded(
        &self,
        r: Area,
        radius: i32,
        color: u32,
        opacity: f32,
        border: Option<(u32, f32)>,
    ) {
        let d = |x, y| distance(r, radius as f32, x as f32 + 0.5, y as f32 + 0.5);
        if opacity > 0. {
            self.raster(inset(r, -1), color, |x, y| {
                (0.5 - d(x, y)).clamp(0., 1.) * opacity
            });
        }
        if let Some((edge, width)) = border {
            self.raster(inset(r, -1), edge, |x, y| {
                (0.5 - d(x, y)).clamp(0., 1.) - (0.5 - width - d(x, y)).clamp(0., 1.)
            });
        }
    }
    pub unsafe fn shadow(&self, r: Area, radius: i32) {
        for (offset, blur, opacity) in [(1, 3, 0.16), (4, 8, 0.20)] {
            let shifted = Area {
                y: r.y + offset,
                ..r
            };
            self.raster(inset(shifted, -blur), rgb(0, 0, 0), |x, y| {
                let d = distance(shifted, radius as f32, x as f32 + 0.5, y as f32 + 0.5);
                (1. - d / blur as f32).clamp(0., 1.).powi(2) * opacity
            });
        }
    }
    pub unsafe fn card(&self, r: Area, radius: i32) {
        self.shadow(r, radius);
        self.rounded(r, radius, PANEL, 1., Some((EDGE, 1.)));
    }
}

pub unsafe fn attribute(hwnd: HWND, id: u32, value: u32) {
    DwmSetWindowAttribute(hwnd, id, (&value as *const u32).cast(), 4);
}

#[cfg(test)]
mod tests {
    use super::rgb;
    #[test]
    fn colorref_order() {
        assert_eq!(rgb(0x12, 0x34, 0x56).to_le_bytes(), [0x12, 0x34, 0x56, 0]);
    }
}

pub mod mica_teal {
    use crate::core::gfx::Area;
    pub const WINDOW: u32 = 0xFFF2F5F5;
    pub const PANEL: u32 = 0xFFE9EDED;
    pub const WHITE: u32 = 0xFFFFFFFF;
    pub const SOFT: u32 = 0x140F2B2A;
    pub const STRONG: u32 = 0x240F2B2A;
    pub const TEAL: u32 = 0xFF2A8C85;
    pub const TEAL_HOVER: u32 = 0xFF34A099;
    pub const TEAL_PRESSED: u32 = 0xFF237671;
    pub const INK: u32 = 0xFF14201E;
    pub const SECONDARY: u32 = 0xFF4E5F5C;
    pub const HINT: u32 = 0xFF8A9A97;
    pub const DISABLED: u32 = 0xFFB4C0BE;

    pub fn px(value: i32, dpi: u32) -> i32 {
        (value as f64 * dpi as f64 / 96.).round() as i32
    }

    pub fn rect(dpi: u32, x: i32, y: i32, w: i32, h: i32) -> Area {
        Area {
            x: px(x, dpi),
            y: px(y, dpi),
            w: px(x + w, dpi) - px(x, dpi),
            h: px(y + h, dpi) - px(y, dpi),
        }
    }

    pub const WINDOW_SHADOW: [(i32, i32, i32, u32); 2] =
        [(1, 3, 0, 0x0F0B1F1D), (10, 28, -4, 0x1F0B1F1D)];
    pub const CARD_SHADOW: [(i32, i32, i32, u32); 2] =
        [(1, 2, 0, 0x0D0B1F1D), (4, 14, -2, 0x140B1F1D)];
}
