#[cfg(windows)]
use super::win::*;
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct Area {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
}
impl Area {
    #[cfg(windows)]
    pub(crate) fn between(a: (i32, i32), b: (i32, i32)) -> Self {
        Self {
            x: a.0.min(b.0),
            y: a.1.min(b.1),
            w: (a.0 - b.0).abs(),
            h: (a.1 - b.1).abs(),
        }
    }
    pub(crate) fn intersect(self, other: Area) -> Option<Area> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let w = (self.x + self.w).min(other.x + other.w) - x;
        let h = (self.y + self.h).min(other.y + other.h) - y;
        (w > 0 && h > 0).then_some(Area { x, y, w, h })
    }
    pub(crate) fn contains(self, p: (i32, i32)) -> bool {
        p.0 >= self.x && p.0 < self.x + self.w && p.1 >= self.y && p.1 < self.y + self.h
    }
}

// A top-down 32-bit DIB gives GDI and the PNG/clipboard exporters identical pixel coordinates.
#[cfg(windows)]
pub(crate) struct Surface {
    pub(crate) dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    pub(crate) bits: *mut u8,
    pub(crate) w: i32,
    pub(crate) h: i32,
}
#[cfg(windows)]
impl Surface {
    pub(crate) unsafe fn new(w: i32, h: i32) -> Result<Self> {
        let dc = CreateCompatibleDC(null_mut());
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader = header(w, -h);
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || dc.is_null() {
            DeleteDC(dc);
            DeleteObject(bitmap);
            return Err("无法创建桌面图像缓冲区。".into());
        }
        let old = SelectObject(dc, bitmap);
        Ok(Self {
            dc,
            bitmap,
            old,
            bits: bits.cast(),
            w,
            h,
        })
    }
    pub(crate) unsafe fn pixels(&self) -> &[u8] {
        slice::from_raw_parts(self.bits, self.w as usize * self.h as usize * 4)
    }
    pub(crate) unsafe fn row(&self, a: Area, y: i32) -> &[u8] {
        let i = ((a.y + y) as usize * self.w as usize + a.x as usize) * 4;
        &self.pixels()[i..i + a.w as usize * 4]
    }
}
#[cfg(windows)]
impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}
#[cfg(windows)]
pub(crate) fn header(w: i32, h: i32) -> BITMAPINFOHEADER {
    BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: h,
        biPlanes: 1,
        biBitCount: 32,
        ..unsafe { zeroed() }
    }
}
