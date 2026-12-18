use crate::{
    core::{gfx::*, win::*},
    ui::controls::*,
};

pub struct Preview {
    image: Surface,
    transparent: bool,
    pub zoom: Option<i32>,
    pub pan: (f64, f64),
}

impl Preview {
    pub unsafe fn from_png(bytes: &[u8]) -> Result<Self> {
        let mut decoder = png::Decoder::new(bytes);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(|err| err.to_string())?;
        let mut pixels = vec![0; reader.output_buffer_size()];
        let image = reader
            .next_frame(&mut pixels)
            .map_err(|err| err.to_string())?;
        let surface = Surface::new(image.width as i32, image.height as i32)?;
        let channels = image.color_type.samples();
        if !matches!(image.color_type, png::ColorType::Rgb | png::ColorType::Rgba) {
            return Err("OCR 预览需要 RGB 图像。".into());
        }
        let out = slice::from_raw_parts_mut(surface.bits, (surface.w * surface.h * 4) as usize);
        for (src, dst) in pixels[..image.buffer_size()]
            .chunks_exact(channels)
            .zip(out.chunks_exact_mut(4))
        {
            let alpha = if channels == 4 { src[3] } else { 255 };
            let premultiply =
                |channel: u8| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
            dst.copy_from_slice(&[
                premultiply(src[2]),
                premultiply(src[1]),
                premultiply(src[0]),
                alpha,
            ]);
        }
        Ok(Self {
            image: surface,
            transparent: channels == 4,
            zoom: None,
            pan: (0., 0.),
        })
    }

    fn fit(&self, r: Area, dpi: u32) -> f64 {
        let pad = px(48, dpi);
        (f64::from((r.w - pad).max(1)) / f64::from(self.image.w))
            .min(f64::from((r.h - pad).max(1)) / f64::from(self.image.h))
            .min(1.)
    }

    pub fn percentage(&self, r: Area, dpi: u32) -> i32 {
        self.zoom
            .unwrap_or_else(|| (self.fit(r, dpi) * 100.).round().max(1.) as i32)
    }

    pub fn change_zoom(&mut self, zoom: i32, point: (i32, i32), r: Area, dpi: u32) {
        let old = self
            .zoom
            .map_or_else(|| self.fit(r, dpi), |p| f64::from(p) / 100.);
        let next = zoom.clamp(25, 400);
        let ratio = f64::from(next) / 100. / old;
        let dx = f64::from(point.0 - r.x - r.w / 2);
        let dy = f64::from(point.1 - r.y - r.h / 2);
        self.pan = (
            dx + (self.pan.0 - dx) * ratio,
            dy + (self.pan.1 - dy) * ratio,
        );
        self.zoom = Some(next);
    }

    pub fn reset(&mut self, zoom: Option<i32>) {
        self.zoom = zoom;
        self.pan = (0., 0.);
    }

    pub unsafe fn draw(&self, s: &Surface, r: Area, dpi: u32) {
        shape(s, r, 0, PANEL, 0, dpi);
        let scale = self
            .zoom
            .map_or_else(|| self.fit(r, dpi), |p| f64::from(p) / 100.);
        let w = (f64::from(self.image.w) * scale).round().max(1.) as i32;
        let h = (f64::from(self.image.h) * scale).round().max(1.) as i32;
        let image = Area {
            x: r.x + (r.w - w) / 2 + self.pan.0.round() as i32,
            y: r.y + (r.h - h) / 2 + self.pan.1.round() as i32,
            w,
            h,
        };
        let target = crate::ui::theme::inset(r, px(24, dpi));
        if target.w <= 0 || target.h <= 0 {
            return;
        }
        let base = colorref(PANEL);
        shadow_in(s, image, px(6, dpi), dpi, &CARD_SHADOW, Some(r));
        let clip = SaveDC(s.dc);
        IntersectClipRect(
            s.dc,
            target.x,
            target.y,
            target.x + target.w,
            target.y + target.h,
        );
        if self.transparent {
            let visible = intersection(image, target);
            let grid = px(8, dpi);
            let initial_x = (visible.x - image.x) / grid;
            let initial_y = (visible.y - image.y) / grid;
            for row in initial_y..(visible.y + visible.h - image.y + grid - 1) / grid {
                for col in initial_x..(visible.x + visible.w - image.x + grid - 1) / grid {
                    if (row + col) % 2 == 0 {
                        let tile = Area {
                            x: image.x + col * grid,
                            y: image.y + row * grid,
                            w: grid,
                            h: grid,
                        };
                        shape(s, intersection(tile, visible), 0, 0xFFDFE4E4, 0, dpi);
                    }
                }
            }
            AlphaBlend(
                s.dc,
                image.x,
                image.y,
                w,
                h,
                self.image.dc,
                0,
                0,
                self.image.w,
                self.image.h,
                BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                },
            );
        } else {
            SetStretchBltMode(s.dc, HALFTONE);
            SetBrushOrgEx(s.dc, 0, 0, null_mut());
            StretchBlt(
                s.dc,
                image.x,
                image.y,
                w,
                h,
                self.image.dc,
                0,
                0,
                self.image.w,
                self.image.h,
                SRCCOPY,
            );
        }
        RestoreDC(s.dc, clip);
        // GDI does the resampling; cover the four outside corner pixels with the canvas color.
        let radius = px(6, dpi).min(w / 2).min(h / 2);
        if radius > 0 {
            let corner = |x, y| Area {
                x,
                y,
                w: radius,
                h: radius,
            };
            for area in [
                corner(image.x, image.y),
                corner(image.x + w - radius, image.y),
                corner(image.x, image.y + h - radius),
                corner(image.x + w - radius, image.y + h - radius),
            ] {
                let x = area.x.max(target.x);
                let y = area.y.max(target.y);
                let w = (area.x + area.w).min(target.x + target.w) - x;
                let h = (area.y + area.h).min(target.y + target.h) - y;
                s.raster(Area { x, y, w, h }, base, |x, y| {
                    1. - coverage(crate::ui::theme::distance(
                        image,
                        radius as f32,
                        x as f32 + 0.5,
                        y as f32 + 0.5,
                    ))
                });
            }
        }
    }
}
