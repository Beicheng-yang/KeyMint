use super::{live_text::DisplayLayer, overlay::*};
use super::*;
use crate::stroke::Stroke;
use mica::{inset, ACTIVE, EDGE, HOVER, SECONDARY};
use std::f32::consts::FRAC_PI_2;
#[derive(Clone, Copy, PartialEq)]
pub enum Button {
    Tool(marks::Tool),
    Undo,
    Save,
    Ocr,
    Translate,
    Layer(DisplayLayer),
    Pin,
    Scroll,
    Record,
    Copy,
    CopyAll,
    EditAll,
    ExitLiveText,
    Size(usize),
    MosaicMode(bool),
    Color(u32),
    Choose,
    Pick,
    Panel,
}
use Button::*;
const SWATCHES: [u32; 8] = [
    rgb(239, 68, 68),
    rgb(245, 158, 11),
    rgb(16, 185, 129),
    rgb(59, 130, 246),
    rgb(139, 92, 246),
    rgb(236, 72, 153),
    INK,
    WHITE,
];
const TOP: [Button; 15] = [
    Tool(marks::Tool::Select),
    Tool(marks::Tool::Rect),
    Tool(marks::Tool::Arrow),
    Tool(marks::Tool::Line),
    Tool(marks::Tool::Pen),
    Tool(marks::Tool::Text),
    Tool(marks::Tool::Mosaic),
    Undo,
    Ocr,
    Translate,
    Pin,
    Scroll,
    Record,
    Save,
    Copy,
];
struct Layout {
    rows: Vec<Area>,
    items: Vec<(Button, Area)>,
    dividers: Vec<Area>,
}
impl Overlay {
    fn live_toolbar(&self, a: Area) -> Layout {
        let m = self.monitor;
        let pad = self.u(4);
        let h_btn = self.u(32);
        let h = h_btn + 2 * pad;
        let selection_gap = self.u(12);
        let session = self.live_text.session().unwrap();
        let a = session.card_area().unwrap_or(a);
        let specs: &[(Button, i32)] = if session.show_translation {
            &[
                (CopyAll, 78), (EditAll, 78), (Layer(DisplayLayer::Translation), 54),
                (Layer(DisplayLayer::Original), 54), (Layer(DisplayLayer::Bilingual), 54),
                (ExitLiveText, 78),
            ]
        } else {
            &[(CopyAll, 78), (EditAll, 78), (Translate, 82), (ExitLiveText, 78)]
        };
        let div_indices = [2, specs.len() - 1];
        let raw_w = specs.iter().map(|&(_, w)| self.u(w)).sum::<i32>() + 6 * pad;
        let x = (a.x + (a.w - raw_w) / 2).clamp(m.x, (m.x + m.w - raw_w).max(m.x));
        let y = if a.y + a.h + selection_gap + h <= m.y + m.h {
            a.y + a.h + selection_gap
        } else if a.y - selection_gap - h >= m.y {
            a.y - selection_gap - h
        } else {
            m.y + (m.h - h).max(0)
        };
        let mut items = Vec::with_capacity(specs.len());
        let mut dividers = Vec::new();
        let mut bx = x + pad;
        for (i, &(b, width)) in specs.iter().enumerate() {
            let bw = self.u(width);
            if div_indices.contains(&i) {
                dividers.push(Area {
                    x: bx + pad,
                    y: y + 2 * pad,
                    w: 1,
                    h: h_btn - 2 * pad,
                });
                bx += 2 * pad;
            }
            items.push((
                b,
                Area {
                    x: bx,
                    y: y + pad,
                    w: bw,
                    h: h_btn,
                },
            ));
            bx += bw;
        }
        Layout {
            rows: vec![Area { x, y, w: raw_w, h }],
            items,
            dividers,
        }
    }

    fn toolbar(&self, a: Area) -> Layout {
        if self.live_text.is_ready() {
            return self.live_toolbar(a);
        }
        let m = self.monitor;
        let pad = self.u(4);
        let step = self.u(35).min((m.w - 8 * pad) / TOP.len() as i32).max(1);
        let small = (step * 2 / 3).max(1);
        let gap = self.u(5);
        let selection_gap = self.u(12);
        let w = step * TOP.len() as i32 + 8 * pad;
        let h = step + 2 * pad;
        let mosaic = self.tool == marks::Tool::Mosaic;
        let show_options = self.tool != marks::Tool::Select;
        let mode_width = if mosaic { 4 * small } else { 0 };
        let secondary_width = if show_options {
            13 * small + 6 * pad + mode_width
        } else {
            0
        };
        let x = (a.x + (a.w - w) / 2).clamp(m.x, (m.x + m.w - w.max(secondary_width)).max(m.x));
        let total = h + if show_options {
            gap + small + 2 * pad
        } else {
            0
        };
        let y = if a.y + a.h + selection_gap + total <= m.y + m.h {
            a.y + a.h + selection_gap
        } else if a.y - selection_gap - total >= m.y {
            a.y - selection_gap - total
        } else {
            m.y + (m.h - total).max(0)
        };
        let first = Area { x, y, w, h };
        let second = Area {
            x,
            y: y + h + gap,
            w: secondary_width,
            h: small + 2 * pad,
        };
        let mut items = Vec::with_capacity(24);
        let mut dividers = Vec::new();
        let mut bx = x + pad;
        for (i, b) in TOP.into_iter().enumerate() {
            if [7, 8, 13].contains(&i) {
                dividers.push(Area {
                    x: bx + pad,
                    y: y + 2 * pad,
                    w: 1,
                    h: step - 2 * pad,
                });
                bx += 2 * pad;
            }
            items.push((
                b,
                Area {
                    x: bx,
                    y: y + pad,
                    w: step,
                    h: step,
                },
            ));
            bx += step;
        }
        if mosaic {
            for (i, brush) in [false, true].into_iter().enumerate() {
                items.push((
                    MosaicMode(brush),
                    Area {
                        x: x + pad + (i as i32) * 2 * small,
                        y: second.y + pad,
                        w: 2 * small,
                        h: small,
                    },
                ));
            }
        }
        let mut rows = vec![first];
        if show_options {
            rows.push(second);
            for (n, pads) in [(3, 2), (11, 4)] {
                dividers.push(Area {
                    x: x + mode_width + n * small + pads * pad,
                    y: second.y + 2 * pad,
                    w: 1,
                    h: small - 2 * pad,
                });
            }
            for (i, b) in (0..3)
                .map(Size)
                .chain(SWATCHES.into_iter().map(Color))
                .chain([Choose, Pick])
                .enumerate()
            {
                items.push((
                    b,
                    Area {
                        x: x + pad
                            + mode_width
                            + i as i32 * small
                            + if i >= 11 {
                                4 * pad
                            } else if i >= 3 {
                                2 * pad
                            } else {
                                0
                            },
                        y: second.y + pad,
                        w: small,
                        h: small,
                    },
                ));
            }
        }
        Layout {
            rows,
            items,
            dividers,
        }
    }
    pub fn hit(&self, a: Area, p: (i32, i32)) -> Option<Button> {
        let layout = self.toolbar(a);
        layout
            .items
            .iter()
            .find(|(_, r)| r.contains(p))
            .map(|(b, _)| *b)
            .or_else(|| layout.rows.iter().any(|r| r.contains(p)).then_some(Panel))
    }
    pub unsafe fn draw_toolbar(&self, dc: HDC, a: Area) {
        let layout = self.toolbar(a);
        let frame = &self.frame;
        let top = layout.rows[0].y;
        let last = layout.rows.last().unwrap();
        let bottom = last.y + last.h;
        for r in layout.rows {
            frame.shadow(r, self.u(12));
            frost(frame, r, self.u(12), self.u(7));
            frame.rounded(r, self.u(12), PANEL, 0., Some((EDGE, 1.)));
        }
        for r in layout.dividers {
            frame.rounded(r, 0, EDGE, 1., None);
        }
        let mut tip = None;
        for (b, r) in layout.items {
            let active = match b {
                Tool(t) => self.tool == t,
                Size(i) => self.size == i,
                MosaicMode(brush) => self.mosaic_brush == brush,
                Color(c) => c == self.color,
                Pick => self.picking,
                Layer(layer) => self.live_text.session().is_some_and(|session| session.display_layer == layer),
                _ => false,
            };
            let hover = r.contains(self.pointer);
            if active || hover {
                frame.rounded(
                    inset(r, 1),
                    self.u(7),
                    if active { ACTIVE } else { HOVER },
                    1.,
                    None,
                );
            }
            if active {
                let w = r.w / 3;
                frame.rounded(
                    Area {
                        x: r.x + (r.w - w) / 2,
                        y: r.y + r.h - self.u(4),
                        w,
                        h: self.u(2),
                    },
                    1,
                    TEAL,
                    1.,
                    None,
                );
            }
            let center = |w: i32, h: i32| Area {
                x: r.x + (r.w - w) / 2,
                y: r.y + (r.h - h) / 2,
                w,
                h,
            };
            match b {
                Layer(layer) => label(dc, r, match layer {
                    DisplayLayer::Translation => "译文",
                    DisplayLayer::Original => "原文",
                    DisplayLayer::Bilingual => "双语",
                }, INK),
                CopyAll => label(dc, r, "复制全文", TEAL),
                EditAll => label(dc, r, "编辑全文", INK),
                ExitLiveText => label(dc, r, "退出识字", INK),
                Translate if self.live_text.is_ready() => label(dc, r, "翻译 (T)", SECONDARY),
                MosaicMode(brush) => label(dc, r, if brush { "涂抹" } else { "框选" }, INK),
                Size(i) if self.tool == marks::Tool::Text => {
                    label(dc, r, ["16", "24", "36"][i], INK)
                }
                Size(i) => {
                    let mosaic = self.tool == marks::Tool::Mosaic;
                    let h = self.u(if mosaic { [4, 7, 10] } else { [2, 4, 6] }[i]);
                    frame.rounded(
                        center(if mosaic { h } else { self.u(14) }, h),
                        h / 2,
                        INK,
                        1.,
                        None,
                    );
                }
                Color(c) => {
                    let d = self.u(15).min(r.w - 4);
                    frame.rounded(
                        center(d, d),
                        self.u(4),
                        c,
                        1.,
                        Some((if active { TEAL } else { EDGE }, 1.)),
                    );
                }
                _ => {
                    let d = self
                        .u(if matches!(b, Choose | Pick) { 16 } else { 21 })
                        .min(r.w);
                    draw_icon(
                        frame,
                        center(d, d),
                        b,
                        match b {
                            Copy => TEAL,
                            Translate => SECONDARY,
                            _ => INK,
                        },
                    );
                }
            }
            if hover {
                tip = hint(b, self.mode).map(|s| (r, s));
            }
        }
        if let Some((r, hint)) = tip {
            let m = self.monitor;
            let mut measure: RECT = zeroed();
            let text = wide(hint);
            DrawTextW(
                dc,
                text.as_ptr(),
                text.len() as i32 - 1,
                &mut measure,
                DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
            );
            let w = (measure.right + self.u(20)).min(m.w);
            let h = self.u(26);
            let y = if top - self.u(7) - h >= m.y {
                top - self.u(7) - h
            } else {
                (bottom + self.u(7)).min(m.y + m.h - h).max(m.y)
            };
            let badge = Area {
                x: (r.x + (r.w - w) / 2).clamp(m.x, m.x + m.w - w),
                y,
                w,
                h,
            };
            frame.card(badge, self.u(8));
            label(dc, badge, hint, SECONDARY);
        }
    }
}

fn hint(b: Button, mode: Mode) -> Option<&'static str> {
    use marks::Tool as T;
    Some(match b {
        Tool(T::Select) => "框选",
        Tool(T::Rect) => "矩形",
        Tool(T::Arrow) => "箭头",
        Tool(T::Line) => "直线",
        Tool(T::Pen) => "画笔",
        Tool(T::Text) => "文字 (A)",
        Tool(T::Mosaic) => "马赛克",
        Undo => "撤销 (Ctrl+Z)",
        Ocr if mode == Mode::Ocr => "识字 (R / Enter)",
        Ocr => "识字 (R)",
        Translate => "翻译 (T)",
        Pin => "贴图 (P)",
        Scroll => "长截图 (L)",
        Record => "切换录屏",
        Save => "保存 (Ctrl+S)",
        Copy if mode == Mode::Ocr => "复制 (Ctrl+C)",
        Copy => "复制 (Ctrl+C / Enter)",
        CopyAll => "复制当前视图全文 (Ctrl+C)",
        EditAll => "打开非模态编辑窗口",
        ExitLiveText => "返回普通选区 (Esc)",
        Choose => "调色板",
        Pick => "吸管",
        _ => return None,
    })
}

unsafe fn draw_icon(frame: &Surface, r: Area, b: Button, color: u32) {
    use marks::Tool as T;
    let palette;
    let paths: &[&[(f32, f32)]] = match b {
        Tool(T::Select) => &[
            &[(3., 8.), (3., 3.), (8., 3.)],
            &[(16., 3.), (21., 3.), (21., 8.)],
            &[(21., 16.), (21., 21.), (16., 21.)],
            &[(8., 21.), (3., 21.), (3., 16.)],
        ],
        Tool(T::Rect) => &[&[(3., 5.), (21., 5.), (21., 19.), (3., 19.), (3., 5.)]],
        Tool(T::Arrow) => &[&[(4., 20.), (20., 4.), (12., 4.)], &[(20., 4.), (20., 12.)]],
        Tool(T::Line) => &[&[(4., 20.), (20., 4.)]],
        Tool(T::Pen) => &[
            &[
                (3., 21.),
                (5., 14.),
                (16., 3.),
                (21., 8.),
                (10., 19.),
                (3., 21.),
            ],
            &[(13., 6.), (18., 11.)],
        ],
        Tool(T::Text) => &[
            &[(4., 5.), (20., 5.)],
            &[(12., 5.), (12., 20.)],
            &[(9., 20.), (15., 20.)],
        ],
        Tool(T::Mosaic) => &[
            &[(4., 5.), (9., 5.)],
            &[(14., 5.), (19., 5.)],
            &[(9., 12.), (14., 12.)],
            &[(4., 19.), (9., 19.)],
            &[(14., 19.), (19., 19.)],
        ],
        Undo => &[
            &[(8., 3.), (3., 8.), (8., 13.)],
            &[(3., 8.), (15., 8.)],
            &[(15., 20.), (9., 20.)],
        ],
        Ocr => &[
            &[(3., 8.), (3., 3.), (8., 3.)],
            &[(16., 3.), (21., 3.), (21., 8.)],
            &[(21., 16.), (21., 21.), (16., 21.)],
            &[(8., 21.), (3., 21.), (3., 16.)],
            &[(7., 9.), (17., 9.)],
            &[(7., 12.), (17., 12.)],
            &[(7., 15.), (14., 15.)],
        ],
        Translate => &[
            &[(4., 6.), (13., 6.)],
            &[(8.5, 3.), (8.5, 6.)],
            &[(11.5, 6.), (8.5, 11.5), (5., 15.)],
            &[(6., 9.), (10.5, 14.)],
            &[(13., 20.), (16.5, 10.), (20., 20.)],
            &[(14.2, 16.5), (18.8, 16.5)],
        ],
        Pin => &[
            &[
                (12., 3.),
                (21., 12.),
                (17., 12.),
                (14., 15.),
                (14., 18.),
                (6., 10.),
                (9., 10.),
                (12., 7.),
                (12., 3.),
            ],
            &[(10., 14.), (3., 21.)],
        ],
        Scroll => &[
            &[(5., 21.), (5., 3.), (19., 3.), (19., 21.), (5., 21.)],
            &[(12., 7.), (12., 17.)],
            &[(8.5, 13.5), (12., 17.), (15.5, 13.5)],
        ],
        Record => &[
            &[(3., 7.), (15., 7.), (15., 17.), (3., 17.), (3., 7.)],
            &[(15., 10.), (21., 7.), (21., 17.), (15., 14.)],
        ],
        Save => &[
            &[
                (4., 3.),
                (17., 3.),
                (21., 7.),
                (21., 21.),
                (3., 21.),
                (3., 3.),
                (4., 3.),
            ],
            &[(8., 3.), (8., 9.), (15., 9.), (15., 3.)],
            &[(7., 21.), (7., 14.), (17., 14.), (17., 21.)],
        ],
        Copy => &[&[(4., 12.), (9., 17.), (20., 6.)]],
        Choose => {
            palette = palette_outline();
            &[
                &palette,
                &[(7., 10.), (7., 10.)],
                &[(11., 6.), (11., 6.)],
                &[(16., 7.), (16., 7.)],
            ]
        }
        Pick => &[
            &[
                (3., 21.),
                (5., 15.),
                (16., 4.),
                (20., 8.),
                (9., 19.),
                (3., 21.),
            ],
            &[(12., 7.), (17., 12.)],
        ],
        _ => return,
    };
    let scale = r.w as f32 / 24.;
    let radius = if b == Copy { 1.4 } else { 0.9 };
    let arc = (b == Undo).then_some(Stroke::Arc((15., 14.), 6., -FRAC_PI_2, FRAC_PI_2));
    frame.raster(r, color, |x, y| {
        let mut count = 0;
        for sy in [0.125, 0.375, 0.625, 0.875] {
            for sx in [0.125, 0.375, 0.625, 0.875] {
                let px = ((x - r.x) as f32 + sx) / scale;
                let py = ((y - r.y) as f32 + sy) / scale;
                let on_path = paths.iter().flat_map(|p| p.windows(2)).any(|p| {
                    let [(ax, ay), (bx, by)] = [p[0], p[1]];
                    let (dx, dy) = (bx - ax, by - ay);
                    let length = dx * dx + dy * dy;
                    let t = if length == 0. {
                        0.
                    } else {
                        (((px - ax) * dx + (py - ay) * dy) / length).clamp(0., 1.)
                    };
                    (px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2) <= radius * radius
                });
                if on_path || arc.is_some_and(|arc| arc.distance((px, py)) <= radius) {
                    count += 1;
                }
            }
        }
        count as f32 / 16.
    });
}

fn palette_outline() -> Vec<(f32, f32)> {
    // Joined cubic Béziers follow the outer edge and the thumb recess.
    let curves = [
        [(3., 7.), (5., 3.), (9., 1.), (14., 2.5)],
        [(14., 2.5), (19., 4.), (22., 7.), (22., 11.)],
        [(22., 11.), (22., 15.), (19.5, 15.), (17., 15.)],
        [(17., 15.), (14.5, 15.), (13., 16.5), (14.5, 19.)],
        [(14.5, 19.), (16., 21.5), (12.5, 23.), (8.5, 21.5)],
        [(8.5, 21.5), (4.5, 20.), (0., 13.), (3., 7.)],
    ];
    const STEPS: usize = 12;
    let mut points = Vec::with_capacity(curves.len() * STEPS + 1);
    points.push(curves[0][0]);
    for [a, b, c, d] in curves {
        for step in 1..=STEPS {
            let t = step as f32 / STEPS as f32;
            let u = 1. - t;
            let cubic = |a, b, c, d| {
                u * u * u * a + 3. * u * u * t * b + 3. * u * t * t * c + t * t * t * d
            };
            points.push((cubic(a.0, b.0, c.0, d.0), cubic(a.1, b.1, c.1, d.1)));
        }
    }
    points
}

fn mix(background: u8, foreground: u8, alpha: u32) -> u8 {
    ((background as u32 * (255 - alpha) + foreground as u32 * alpha + 127) / 255) as u8
}

unsafe fn frost(frame: &Surface, r: Area, radius: i32, blur: i32) {
    GdiFlush();
    let pixels = std::slice::from_raw_parts_mut(frame.bits, (frame.w * frame.h) as usize * 4);
    let left = r.x.max(0);
    let right = (r.x + r.w).min(frame.w);
    let top = (r.y - blur).max(0);
    let bottom = (r.y + r.h + blur).min(frame.h);
    let width = (right - left).max(0) as usize;
    let mut horizontal = Vec::with_capacity(width * (bottom - top).max(0) as usize);
    for y in top..bottom {
        for x in left..right {
            let mut sum = [0u32; 3];
            let start = (x - blur).max(0);
            let end = (x + blur + 1).min(frame.w);
            for sx in start..end {
                let offset = ((y * frame.w + sx) * 4) as usize;
                for ch in 0..3 {
                    sum[ch] += pixels[offset + ch] as u32;
                }
            }
            horizontal.push(sum.map(|v| v / (end - start) as u32));
        }
    }
    for y in r.y.max(0)..(r.y + r.h).min(frame.h) {
        for x in left..right {
            let coverage = (0.5 - mica::distance(r, radius as f32, x as f32 + 0.5, y as f32 + 0.5))
                .clamp(0., 1.);
            let start = (y - blur).max(top);
            let end = (y + blur + 1).min(bottom);
            let mut sum = [0u32; 3];
            for sy in start..end {
                let color = horizontal[(sy - top) as usize * width + (x - left) as usize];
                for ch in 0..3 {
                    sum[ch] += color[ch];
                }
            }
            let offset = ((y * frame.w + x) * 4) as usize;
            for ch in 0..3 {
                let blurred = (sum[ch] / (end - start) as u32) as u8;
                let tinted = mix(blurred, [249, 247, 245][ch], 230);
                pixels[offset + ch] = mix(
                    pixels[offset + ch],
                    tinted,
                    (coverage * 255.).round() as u32,
                );
            }
        }
    }
}
