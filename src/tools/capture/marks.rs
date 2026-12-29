use super::*;
#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(Debug))]
pub enum Tool {
    Select,
    Pen,
    Text,
    Rect,
    Arrow,
    Line,
    Mosaic,
    MosaicBrush,
}
pub struct Stroke {
    pub tool: Tool,
    pub color: u32,
    width: i32,
    points: Vec<(i32, i32)>,
    text: Option<(Area, Vec<u16>)>,
}
impl Stroke {
    pub fn new(tool: Tool, color: u32, width: i32, p: (i32, i32)) -> Self {
        Self {
            tool,
            color,
            width,
            points: vec![p, p],
            text: None,
        }
    }
    pub fn text(color: u32, size: i32, area: Area, text: Vec<u16>) -> Self {
        let mut stroke = Self::new(Tool::Text, color, size, (area.x, area.y));
        stroke.text = Some((area, text));
        stroke
    }
    pub fn update(&mut self, p: (i32, i32)) {
        if self.points.last() == Some(&p) {
            return;
        }
        if matches!(self.tool, Tool::Pen | Tool::MosaicBrush) {
            self.points.push(p)
        } else {
            self.points[1] = p
        }
    }
    pub unsafe fn draw(&self, frame: &Surface, clip: Area) {
        let dc = frame.dc;
        let width = self.width;
        if let Some((a, content)) = &self.text {
            let font = text::font(width);
            let saved = SaveDC(dc);
            SelectObject(dc, font);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, self.color);
            let mut rect = RECT {
                left: a.x,
                top: a.y,
                right: a.x + a.w,
                bottom: a.y + a.h,
            };
            DrawTextW(
                dc,
                content.as_ptr(),
                content.len() as i32,
                &mut rect,
                DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL,
            );
            RestoreDC(dc, saved);
            DeleteObject(font);
            return;
        }
        let (x, y) = self.points[0];
        let &(ex, ey) = self.points.last().unwrap();
        if matches!(self.tool, Tool::Mosaic | Tool::MosaicBrush) {
            self.draw_mosaic(frame, clip);
            return;
        }
        let pen = CreatePen(PS_SOLID, width, self.color);
        let old = SelectObject(dc, pen);
        let brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        MoveToEx(dc, x, y, null_mut());
        match self.tool {
            Tool::Pen => {
                for &(px, py) in &self.points[1..] {
                    LineTo(dc, px, py);
                }
                if self.points.len() == 2 && (ex, ey) == (x, y) {
                    LineTo(dc, x + 1, y);
                }
            }
            Tool::Rect => {
                Rectangle(dc, x.min(ex), y.min(ey), x.max(ex) + 1, y.max(ey) + 1);
            }
            Tool::Arrow => {
                LineTo(dc, ex, ey);
                let dx = (ex - x) as f64;
                let dy = (ey - y) as f64;
                let len = dx.hypot(dy);
                if len > 0.0 {
                    let head = (5.0 * width as f64).min(len * 0.5) / len;
                    for side in [-0.52, 0.52] {
                        MoveToEx(dc, ex, ey, null_mut());
                        LineTo(
                            dc,
                            ex - ((dx + side * dy) * head).round() as i32,
                            ey - ((dy - side * dx) * head).round() as i32,
                        );
                    }
                }
            }
            Tool::Line => {
                LineTo(dc, ex, ey);
            }
            Tool::Select | Tool::Text | Tool::Mosaic | Tool::MosaicBrush => {}
        }
        SelectObject(dc, brush);
        SelectObject(dc, old);
        DeleteObject(pen);
    }

    unsafe fn draw_mosaic(&self, frame: &Surface, clip: Area) {
        let block = self.width;
        GdiFlush();
        let pixels =
            std::slice::from_raw_parts_mut(frame.bits, frame.w as usize * frame.h as usize * 4);
        let (x, y) = self.points[0];
        let &(ex, ey) = self.points.last().unwrap();
        if self.tool == Tool::Mosaic {
            let right = (x.max(ex) + 1).min(clip.x + clip.w);
            let bottom = (y.max(ey) + 1).min(clip.y + clip.h);
            for y in (y.min(ey).max(clip.y)..bottom).step_by(block as usize) {
                for x in (x.min(ex).max(clip.x)..right).step_by(block as usize) {
                    pixelate(
                        pixels,
                        frame.w,
                        x,
                        y,
                        (x + block).min(right),
                        (y + block).min(bottom),
                    );
                }
            }
            return;
        }

        let mut blocks = std::collections::HashSet::new();
        for pair in self.points.windows(2) {
            let (ax, ay) = pair[0];
            let (bx, by) = pair[1];
            // Walk each segment in source pixels so fast drags still cover a continuous path.
            let steps = (bx - ax).abs().max((by - ay).abs()).max(1);
            for i in 0..=steps {
                let x = ax + ((bx - ax) as i64 * i as i64 / steps as i64) as i32;
                let y = ay + ((by - ay) as i64 * i as i64 / steps as i64) as i32;
                if !clip.contains((x, y)) {
                    continue;
                }
                blocks.insert((
                    clip.x + (x - clip.x) / block * block,
                    clip.y + (y - clip.y) / block * block,
                ));
            }
        }
        for (x, y) in blocks {
            pixelate(
                pixels,
                frame.w,
                x,
                y,
                (x + block).min(clip.x + clip.w),
                (y + block).min(clip.y + clip.h),
            );
        }
    }
}

fn pixelate(pixels: &mut [u8], stride: i32, x: i32, y: i32, right: i32, bottom: i32) {
    let row_range = |row: i32| {
        let offset = (row as usize * stride as usize + x as usize) * 4;
        offset..offset + (right - x) as usize * 4
    };
    let mut sum = [0u32; 3];
    for row in y..bottom {
        for px in pixels[row_range(row)].chunks_exact(4) {
            for ch in 0..3 {
                sum[ch] += px[ch] as u32;
            }
        }
    }
    let count = ((right - x) * (bottom - y)) as u32;
    let average = sum.map(|v| (v / count) as u8);
    for row in y..bottom {
        for px in pixels[row_range(row)].chunks_exact_mut(4) {
            px[..3].copy_from_slice(&average);
        }
    }
}
