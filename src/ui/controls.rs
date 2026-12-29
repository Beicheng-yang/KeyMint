use super::theme::{distance, inset};
use crate::{
    core::{gfx::*, win::*},
    shape::raster_shape,
    stroke::{Stroke, Stroke::Line},
};

pub use super::theme::mica_teal::*;
pub use crate::shape::{blend_alpha, coverage};

pub fn colorref(argb: u32) -> u32 {
    (argb & 0xff) << 16 | (argb & 0xff00) | (argb >> 16) & 0xff
}

unsafe fn paint(s: &Surface, area: Area, color: u32, sample: impl Fn(f32, f32) -> f32) {
    GdiFlush();
    let pixels = slice::from_raw_parts_mut(s.bits, (s.w * s.h * 4) as usize);
    for y in area.y.max(0)..(area.y + area.h).min(s.h) {
        for x in area.x.max(0)..(area.x + area.w).min(s.w) {
            let i = ((y * s.w + x) * 4) as usize;
            blend_alpha(
                &mut pixels[i..i + 4],
                color,
                sample(x as f32 + 0.5, y as f32 + 0.5),
            );
        }
    }
}

pub unsafe fn shape(s: &Surface, r: Area, radius: i32, fill: u32, border: u32, dpi: u32) {
    if (fill | border) >> 24 == 0 {
        return;
    }
    GdiFlush();
    let pixels = slice::from_raw_parts_mut(s.bits, s.w as usize * s.h as usize * 4);
    raster_shape(pixels, (s.w, s.h), r, radius, fill, border, px(1, dpi).max(1));
}

pub unsafe fn shadow(s: &Surface, r: Area, radius: i32, dpi: u32, layers: &[(i32, i32, i32, u32)]) {
    shadow_in(s, r, radius, dpi, layers, None);
}

pub unsafe fn shadow_in(
    s: &Surface,
    r: Area,
    radius: i32,
    dpi: u32,
    layers: &[(i32, i32, i32, u32)],
    clip: Option<Area>,
) {
    for &(offset, blur, spread, argb) in layers {
        let spread = px(spread, dpi);
        let mut shifted = inset(r, -spread);
        shifted.y += px(offset, dpi);
        let blur = px(blur, dpi);
        let sigma = blur as f32 / 2.5;
        let outer = inset(shifted, -blur);
        let outer = clip.map_or(outer, |clip| intersection(outer, clip));
        paint(s, outer, argb, |x, y| {
            let d = distance(shifted, (radius + spread).max(0) as f32, x, y).max(0.);
            if d >= blur as f32 {
                0.
            } else {
                (-d * d / (2. * sigma * sigma)).exp()
            }
        });
    }
}

pub fn intersection(a: Area, b: Area) -> Area {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    Area {
        x,
        y,
        w: (a.x + a.w).min(b.x + b.w) - x,
        h: (a.y + a.h).min(b.y + b.h) - y,
    }
}

pub unsafe fn window_shadow(s: &Surface, r: Area, radius: i32, dpi: u32) {
    // The face overwrites the central opaque rectangle. Only shade the exposed perimeter.
    let inside = inset(r, radius);
    let bottom = inside.y + inside.h;
    let right = inside.x + inside.w;
    for area in [
        Area {
            x: 0,
            y: 0,
            w: s.w,
            h: inside.y,
        },
        Area {
            x: 0,
            y: inside.y,
            w: inside.x,
            h: inside.h,
        },
        Area {
            x: right,
            y: inside.y,
            w: s.w - right,
            h: inside.h,
        },
        Area {
            x: 0,
            y: bottom,
            w: s.w,
            h: s.h - bottom,
        },
    ] {
        shadow_in(s, r, radius, dpi, &WINDOW_SHADOW, Some(area));
    }
}

pub unsafe fn icon(s: &Surface, r: Area, dpi: u32, strokes: &[Stroke], ink: u32) {
    let scale = dpi as f32 / 96.;
    let cx = r.x as f32 + r.w as f32 / 2.;
    let cy = r.y as f32 + r.h as f32 / 2.;
    paint(
        s,
        intersection(
            r,
            Area {
                x: cx as i32 - px(9, dpi),
                y: cy as i32 - px(9, dpi),
                w: px(18, dpi),
                h: px(18, dpi),
            },
        ),
        ink,
        |x, y| {
            let point = ((x - cx) / scale, (y - cy) / scale);
            let distance = strokes
                .iter()
                .fold(f32::INFINITY, |d, stroke| d.min(stroke.distance(point)));
            coverage(distance * scale - 0.75 * scale)
        },
    );
}

pub const EDIT_ICON: &[Stroke] = &[
    Line((-5., 5.), (-4., 1.)),
    Line((-4., 1.), (2., -5.)),
    Line((2., -5.), (5., -2.)),
    Line((5., -2.), (-1., 4.)),
    Line((-1., 4.), (-5., 5.)),
    Line((0., -3.), (3., 0.)),
];
pub const CHECK_ICON: &[Stroke] = &[Line((-5., 0.), (-1., 4.)), Line((-1., 4.), (5., -4.))];

pub const CLOSE_ICON: &[Stroke] = &[Line((-4., -4.), (4., 4.)), Line((-4., 4.), (4., -4.))];
pub const PIN_ICON: &[Stroke] = &[
    Line((-3., -6.), (3., -6.)),
    Line((-2., -6.), (-2., -1.)),
    Line((2., -6.), (2., -1.)),
    Line((-2., -1.), (-5., 2.)),
    Line((2., -1.), (5., 2.)),
    Line((-5., 2.), (5., 2.)),
    Line((0., 2.), (0., 7.)),
];

pub unsafe fn font(size: i32, dpi: u32, bold: bool, latin: bool) -> HFONT {
    CreateFontW(
        -px(size, dpi),
        0,
        0,
        0,
        if bold {
            if latin {
                600
            } else {
                700
            }
        } else {
            400
        },
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        ANTIALIASED_QUALITY as u32,
        DEFAULT_PITCH as u32,
        if latin {
            windows_sys::w!("Segoe UI")
        } else {
            windows_sys::w!("Microsoft YaHei UI")
        },
    )
}

pub unsafe fn text(
    s: &Surface,
    r: Area,
    label: &str,
    color: u32,
    size: i32,
    bold: bool,
    centered: bool,
    dpi: u32,
) {
    text_impl(s, r, label, color, size, bold, centered, dpi, false);
}

pub unsafe fn digits(s: &Surface, r: Area, label: &str, color: u32, size: i32, dpi: u32) {
    text_impl(s, r, label, color, size, true, false, dpi, true);
}

unsafe fn text_impl(
    s: &Surface,
    r: Area,
    label: &str,
    color: u32,
    size: i32,
    bold: bool,
    centered: bool,
    dpi: u32,
    mono: bool,
) {
    // 每段只记 UTF-16 结束位置和测量结果，等宽数字仍逐个居中。
    let mut chars = Vec::with_capacity(label.len());
    let mut runs = Vec::<(bool, usize, SIZE)>::new();
    for ch in label.chars() {
        let latin = mono || ch.is_ascii_alphanumeric();
        chars.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
        if mono || runs.last().is_none_or(|run| run.0 != latin) {
            runs.push((latin, chars.len(), zeroed()));
        } else {
            runs.last_mut().unwrap().1 = chars.len();
        }
    }
    let mut fonts: [HFONT; 2] = [null_mut(); 2];
    let mut old: HGDIOBJ = null_mut();
    let mut width = 0;
    let mut start = 0;
    for (latin, end, extent) in &mut runs {
        let handle = &mut fonts[usize::from(*latin)];
        if handle.is_null() {
            *handle = font(size, dpi, bold, *latin);
        }
        let previous = SelectObject(s.dc, *handle);
        if old.is_null() {
            old = previous;
        }
        let run = &chars[start..*end];
        GetTextExtentPoint32W(s.dc, run.as_ptr(), run.len() as i32, extent);
        width += extent.cx;
        start = *end;
    }
    let step = (px(size, dpi) as f32 * 0.6).round() as i32;
    let mut x = r.x + if centered { (r.w - width) / 2 } else { 0 };
    let clip = RECT {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    };
    SetBkMode(s.dc, TRANSPARENT as i32);
    SetTextColor(s.dc, colorref(color));
    let mut start = 0;
    for (latin, end, metric) in runs {
        let chars = &chars[start..end];
        start = end;
        SelectObject(s.dc, fonts[usize::from(latin)]);
        let dx = if mono { (step - metric.cx) / 2 } else { 0 };
        ExtTextOutW(
            s.dc,
            x + dx,
            r.y + (r.h - metric.cy) / 2,
            ETO_CLIPPED,
            &clip,
            chars.as_ptr(),
            chars.len() as u32,
            null(),
        );
        x += if mono { step } else { metric.cx };
    }
    if !old.is_null() {
        SelectObject(s.dc, old);
    }
    for f in fonts {
        if !f.is_null() {
            DeleteObject(f);
        }
    }
    // GDI clears the DIB alpha byte. Text slots are entirely inside the opaque surface.
    GdiFlush();
    for y in r.y.max(0)..(r.y + r.h).min(s.h) {
        for x in r.x.max(0)..(r.x + r.w).min(s.w) {
            *s.bits.add(((y * s.w + x) * 4 + 3) as usize) = 255;
        }
    }
}

pub unsafe fn toggle(s: &Surface, r: Area, position: f32, hover: bool, dpi: u32) {
    let off = if hover { 0xFFBCC7C5 } else { 0xFFC9D2D0 };
    let on = if hover { TEAL_HOVER } else { TEAL };
    let fill = mix(off, on, position);
    shape(s, r, r.h / 2, fill, 0, dpi);
    let dot = inset(r, px(2, dpi));
    let dot = Area {
        x: dot.x + ((dot.w - dot.h) as f32 * position).round() as i32,
        w: dot.h,
        ..dot
    };
    shadow(s, dot, dot.h / 2, dpi, &[(1, 2, 0, 0x330B1F1D)]);
    shape(s, dot, dot.h / 2, WHITE, 0, dpi);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn premultiplies_and_composites() {
        let mut pixel = [0; 4];
        blend_alpha(&mut pixel, 0x802A8C85, 1.);
        assert_eq!(pixel, [67, 70, 21, 128]);
        blend_alpha(&mut pixel, 0xFFFFFFFF, 1.);
        assert_eq!(pixel, [255; 4]);
        assert_eq!(coverage(0.), 0.5);
        assert_eq!(px(12, 144), 18);
    }
}

pub fn ease_out(progress: f32) -> f32 {
    1. - (1. - progress.clamp(0., 1.)).powi(3)
}

pub fn mix(from: u32, to: u32, t: f32) -> u32 {
    let mut value = 0;
    for shift in [0, 8, 16, 24] {
        let a = ((from >> shift) & 255) as f32;
        let b = ((to >> shift) & 255) as f32;
        value |= ((a + (b - a) * t).round() as u32) << shift;
    }
    value
}
