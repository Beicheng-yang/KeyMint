use crate::core::gfx::Area;

pub fn distance(r: Area, radius: f32, x: f32, y: f32) -> f32 {
    let half = (r.w as f32 / 2., r.h as f32 / 2.);
    let radius = radius.min(half.0.min(half.1));
    let dx = (x - r.x as f32 - half.0).abs() - half.0 + radius;
    let dy = (y - r.y as f32 - half.1).abs() - half.1 + radius;
    dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - radius
}

pub fn inset(r: Area, n: i32) -> Area {
    Area {
        x: r.x + n,
        y: r.y + n,
        w: r.w - 2 * n,
        h: r.h - 2 * n,
    }
}

pub fn coverage(distance: f32) -> f32 {
    let t = (0.5 - distance).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

pub fn blend_alpha(dst: &mut [u8], color: u32, coverage: f32) {
    let a = (coverage * (color >> 24) as f32).round() as u32;
    for (i, channel) in dst.iter_mut().enumerate() {
        let src = if i == 3 {
            255
        } else {
            (color >> (8 * i)) & 255
        };
        *channel = ((u32::from(*channel) * (255 - a) + src * a + 127) / 255) as u8;
    }
}

pub(crate) fn raster_shape(
    pixels: &mut [u8],
    size: (i32, i32),
    r: Area,
    radius: i32,
    fill: u32,
    border: u32,
    width: i32,
) {
    let d = |x, y| distance(r, radius as f32, x, y);
    let corner = radius.max(0).min(r.w.min(r.h).max(0) / 2);
    let inside = |margin: i32| {
        // Constrain one axis to the straight section and both to the inset edges.
        // This also leaves a fast span through the middle of a capsule.
        let (x, y) = if r.w >= r.h {
            (corner.max(margin), margin)
        } else {
            (margin, corner.max(margin))
        };
        Area {
            x: r.x + x,
            y: r.y + y,
            w: r.w - 2 * x,
            h: r.h - 2 * y,
        }
    };
    let opaque = fill >> 24 == 255;
    if fill >> 24 != 0 {
        raster_pass(
            pixels,
            size,
            r,
            if opaque { inside(0) } else { Area::default() },
            fill,
            opaque.then_some(fill.to_le_bytes()),
            |x, y| coverage(d(x, y)),
        );
    }
    if border >> 24 != 0 {
        raster_pass(pixels, size, r, inside(width), border, None, |x, y| {
            let d = d(x, y);
            coverage(d) - coverage(d + width as f32)
        });
    }
}

fn raster_pass(
    pixels: &mut [u8],
    (w, h): (i32, i32),
    r: Area,
    inside: Area,
    color: u32,
    solid: Option<[u8; 4]>,
    sample: impl Fn(f32, f32) -> f32,
) {
    let outer = inset(r, -1);
    let left = outer.x.max(0);
    let right = (outer.x + outer.w).min(w);
    if left >= right {
        return;
    }
    for y in outer.y.max(0)..(outer.y + outer.h).min(h) {
        let (start, end) = if inside.w > 0 && (inside.y..inside.y + inside.h).contains(&y) {
            (
                inside.x.clamp(left, right),
                (inside.x + inside.w).clamp(left, right),
            )
        } else {
            (right, right)
        };
        let offset = y as usize * w as usize * 4;
        let row = &mut pixels[offset + left as usize * 4..offset + right as usize * 4];
        let (before, rest) = row.split_at_mut((start - left) as usize * 4);
        let (middle, after) = rest.split_at_mut((end - start) as usize * 4);
        if let Some(pixel) = solid {
            for dst in middle.chunks_exact_mut(4) {
                dst.copy_from_slice(&pixel);
            }
        }
        for (x, edge) in [(left, before), (end, after)] {
            for (i, dst) in edge.chunks_exact_mut(4).enumerate() {
                blend_alpha(
                    dst,
                    color,
                    sample((x + i as i32) as f32 + 0.5, y as f32 + 0.5),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(
        pixels: &mut [u8],
        (w, h): (i32, i32),
        r: Area,
        radius: i32,
        fill: u32,
        border: u32,
        width: i32,
    ) {
        let outer = inset(r, -1);
        let mut paint = |color: u32, sample: &dyn Fn(f32) -> f32| {
            if color >> 24 != 0 {
                for y in outer.y.max(0)..(outer.y + outer.h).min(h) {
                    for x in outer.x.max(0)..(outer.x + outer.w).min(w) {
                        let i = ((y * w + x) * 4) as usize;
                        let d = distance(r, radius as f32, x as f32 + 0.5, y as f32 + 0.5);
                        blend_alpha(&mut pixels[i..i + 4], color, sample(d));
                    }
                }
            }
        };
        paint(fill, &coverage);
        paint(border, &|d| coverage(d) - coverage(d + width as f32));
    }

    #[test]
    fn fast_shape_matches_per_pixel_sdf() {
        let small = (64, 48);
        for (size, x, y, w, h) in [
            (small, 0, 0, 1, 1),
            (small, 9, 4, 2, 3),
            (small, 0, 0, 64, 48),
            (small, 5, 7, 42, 27),
            (small, 3, 6, 36, 20),
            (small, 8, 7, 21, 35),
            (small, -7, -9, 36, 21),
            (small, 42, 38, 504, 76),
            (small, 70, 50, 35, 20),
            ((534, 106), 13, 15, 504, 76),
        ] {
            let initial: Vec<_> = (0..size.0 * size.1 * 4)
                .map(|i| (i * 73 + i / 257) as u8)
                .collect();
            let r = Area { x, y, w, h };
            for radius in [0, 1, 12, h / 2, w.min(h)] {
                for fill in [0, 0xFF2A8C85, 0xFFFFFFFF, 0x804281C0] {
                    for border in [0, 0xFFD9E4E1, 0x75112233] {
                        for width in [1, 2, 3] {
                            let mut actual = initial.clone();
                            let mut expected = initial.clone();
                            raster_shape(&mut actual, size, r, radius, fill, border, width);
                            reference(&mut expected, size, r, radius, fill, border, width);
                            assert!(
                                actual == expected,
                                "bounds {x},{y} {w}x{h}, radius {radius}, fill {fill:#010x}, border {border:#010x}, width {width}"
                            );
                        }
                    }
                }
            }
        }
    }
}
