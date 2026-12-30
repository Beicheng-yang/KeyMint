#[cfg(windows)]
use super::{live_text::DisplayLayer, overlay::*};
#[cfg(windows)]
use super::*;
#[cfg(windows)]
use crate::stroke::Stroke;
#[cfg(windows)]
use mica::{inset, ACTIVE, EDGE, HOVER, SECONDARY};
#[cfg(windows)]
use std::f32::consts::FRAC_PI_2;

#[cfg(all(test, not(windows)))]
use crate::{capture_live_text::DisplayLayer, core::gfx::Area};
#[cfg(windows)]
use marks::Tool as DrawTool;
#[cfg(all(test, not(windows)))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DrawTool {
    Select,
    Rect,
    Arrow,
    Line,
    Pen,
    Text,
    Mosaic,
}
#[cfg(all(test, not(windows)))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Capture,
    Ocr,
}
#[cfg(all(test, not(windows)))]
const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}
#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(Debug))]
pub enum Button {
    Tool(DrawTool),
    Undo,
    Save,
    Ocr,
    Translate,
    Layer(DisplayLayer),
    ExpandTwoColumn,
    Pin,
    Scroll,
    Record,
    Close,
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
const CLOSE_RED: u32 = rgb(0xE5, 0x48, 0x4D);
#[cfg(windows)]
const CLOSE_HOVER: u32 = rgb(253, 232, 233);
#[cfg(windows)]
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
const TOP: [Button; 16] = [
    Tool(DrawTool::Select),
    Tool(DrawTool::Rect),
    Tool(DrawTool::Arrow),
    Tool(DrawTool::Line),
    Tool(DrawTool::Pen),
    Tool(DrawTool::Text),
    Tool(DrawTool::Mosaic),
    Undo,
    Ocr,
    Translate,
    Pin,
    Scroll,
    Record,
    Save,
    Close,
    Copy,
];
const TOP_DIVIDERS: [usize; 3] = [7, 8, 13];
const LIVE_OCR_SPECS: [(Button, i32); 5] = [
    (CopyAll, 74),
    (EditAll, 74),
    (Translate, 80),
    (ExitLiveText, 74),
    (Close, 32),
];
const LIVE_TRANSLATION_SPECS: [(Button, i32); 7] = [
    (CopyAll, 72),
    (ExpandTwoColumn, 98),
    (Layer(DisplayLayer::Translation), 48),
    (Layer(DisplayLayer::Original), 48),
    (Layer(DisplayLayer::Bilingual), 48),
    (ExitLiveText, 72),
    (Close, 32),
];

fn px(n: i32, scale: f64) -> i32 {
    (f64::from(n) * scale).round() as i32
}

fn live_specs(show_translation: bool) -> (&'static [(Button, i32)], [usize; 2]) {
    if show_translation {
        (&LIVE_TRANSLATION_SPECS, [2, 5])
    } else {
        (&LIVE_OCR_SPECS, [2, 3])
    }
}

fn build_live_row(
    monitor: Area,
    anchor: Area,
    scale: f64,
    show_translation: bool,
) -> (Area, Vec<(Button, Area)>, Vec<Area>) {
    let pad = px(4, scale);
    let h_btn = px(32, scale);
    let h = h_btn + 2 * pad;
    let selection_gap = px(12, scale);
    let (specs, div_indices) = live_specs(show_translation);
    let raw_w = specs.iter().map(|&(_, w)| px(w, scale)).sum::<i32>() + 6 * pad;
    let x = (anchor.x + (anchor.w - raw_w) / 2)
        .clamp(monitor.x, (monitor.x + monitor.w - raw_w).max(monitor.x));
    let y = if anchor.y + anchor.h + selection_gap + h <= monitor.y + monitor.h {
        anchor.y + anchor.h + selection_gap
    } else if anchor.y - selection_gap - h >= monitor.y {
        anchor.y - selection_gap - h
    } else {
        monitor.y + (monitor.h - h).max(0)
    };
    let mut items = Vec::with_capacity(specs.len());
    let mut dividers = Vec::new();
    let mut bx = x + pad;
    for (i, &(b, width)) in specs.iter().enumerate() {
        let bw = px(width, scale);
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
    (Area { x, y, w: raw_w, h }, items, dividers)
}

fn build_top_row(
    monitor: Area,
    anchor: Area,
    scale: f64,
    secondary_width: i32,
    secondary_height: i32,
) -> (Area, i32, i32, i32, Vec<(Button, Area)>, Vec<Area>) {
    let pad = px(4, scale);
    let step = px(35, scale)
        .min((monitor.w - 8 * pad) / TOP.len() as i32)
        .max(1);
    let small = (step * 2 / 3).max(1);
    let gap = px(5, scale);
    let selection_gap = px(12, scale);
    let w = step * TOP.len() as i32 + 8 * pad;
    let h = step + 2 * pad;
    let x = (anchor.x + (anchor.w - w) / 2).clamp(
        monitor.x,
        (monitor.x + monitor.w - w.max(secondary_width)).max(monitor.x),
    );
    let total = h + if secondary_height > 0 {
        gap + secondary_height
    } else {
        0
    };
    let y = if anchor.y + anchor.h + selection_gap + total <= monitor.y + monitor.h {
        anchor.y + anchor.h + selection_gap
    } else if anchor.y - selection_gap - total >= monitor.y {
        anchor.y - selection_gap - total
    } else {
        monitor.y + (monitor.h - total).max(0)
    };
    let first = Area { x, y, w, h };
    let mut items = Vec::with_capacity(25);
    let mut dividers = Vec::new();
    let mut bx = x + pad;
    for (i, b) in TOP.into_iter().enumerate() {
        if TOP_DIVIDERS.contains(&i) {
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
    (first, pad, small, gap, items, dividers)
}

#[cfg(windows)]
struct Layout {
    rows: Vec<Area>,
    items: Vec<(Button, Area)>,
    dividers: Vec<Area>,
}
#[cfg(windows)]
pub(super) struct CachedLayout {
    key: (Area, Area, f64, DrawTool, u8),
    layout: Layout,
}

#[cfg(windows)]
impl Overlay {
    fn toolbar_anchor(&self, a: Area) -> (Area, u8) {
        if let Some(session) = self.live_text.session() {
            let mode = if session.show_translation { 2 } else { 1 };
            (session.card_area().unwrap_or(a), mode)
        } else {
            (a, 0)
        }
    }

    // 悬停只改变绘制样式，命中测试和重绘共用几何布局。
    fn ensure_toolbar(&mut self, a: Area) {
        let (anchor, mode) = self.toolbar_anchor(a);
        let key = (anchor, self.monitor, self.scale, self.tool, mode);
        if self.toolbar_cache.as_ref().is_none_or(|cached| cached.key != key) {
            self.toolbar_cache = Some(CachedLayout { key, layout: self.toolbar(anchor, mode) });
        }
    }

    fn live_toolbar(&self, anchor: Area, show_translation: bool) -> Layout {
        let (row, items, dividers) = build_live_row(self.monitor, anchor, self.scale, show_translation);
        Layout {
            rows: vec![row],
            items,
            dividers,
        }
    }

    fn toolbar(&self, a: Area, live_mode: u8) -> Layout {
        if live_mode != 0 {
            return self.live_toolbar(a, live_mode == 2);
        }
        let m = self.monitor;
        let pad = self.u(4);
        let step = self.u(35).min((m.w - 8 * pad) / TOP.len() as i32).max(1);
        let small = (step * 2 / 3).max(1);
        let mosaic = self.tool == DrawTool::Mosaic;
        let show_options = self.tool != DrawTool::Select;
        let mode_width = if mosaic { 4 * small } else { 0 };
        let secondary_width = if show_options {
            13 * small + 6 * pad + mode_width
        } else {
            0
        };
        let secondary_height = if show_options { small + 2 * pad } else { 0 };
        let (first, pad, small, gap, mut items, mut dividers) =
            build_top_row(m, a, self.scale, secondary_width, secondary_height);
        let x = first.x;
        let y = first.y;
        let h = first.h;
        let second = Area {
            x,
            y: y + h + gap,
            w: secondary_width,
            h: secondary_height,
        };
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
    pub fn hit(&mut self, a: Area, p: (i32, i32)) -> Option<Button> {
        self.ensure_toolbar(a);
        let layout = &self.toolbar_cache.as_ref().unwrap().layout;
        layout
            .items
            .iter()
            .find(|(_, r)| r.contains(p))
            .map(|(b, _)| *b)
            .or_else(|| layout.rows.iter().any(|r| r.contains(p)).then_some(Panel))
    }
    pub unsafe fn draw_toolbar(&mut self, dc: HDC, a: Area) {
        self.ensure_toolbar(a);
        let layout = &self.toolbar_cache.as_ref().unwrap().layout;
        let frame = &self.frame;
        let top = layout.rows[0].y;
        let last = layout.rows.last().unwrap();
        let bottom = last.y + last.h;
        for &r in &layout.rows {
            frame.shadow(r, self.u(12));
            frost(frame, r, self.u(12), self.u(7));
            frame.rounded(r, self.u(12), PANEL, 0., Some((EDGE, 1.)));
        }
        for &r in &layout.dividers {
            frame.rounded(r, 0, EDGE, 1., None);
        }
        let show_translation = self
            .live_text
            .session()
            .is_some_and(|session| session.show_translation);
        let has_translation = self
            .live_text
            .session()
            .is_some_and(|session| session.has_translation());
        let mut tip = None;
        for &(b, r) in &layout.items {
            let disabled = matches!(b, Layer(_)) && !has_translation;
            let active = match b {
                Tool(t) => self.tool == t,
                Size(i) => self.size == i,
                MosaicMode(brush) => self.mosaic_brush == brush,
                Color(c) => c == self.color,
                Pick => self.picking,
                Layer(layer) => {
                    has_translation
                        && self
                            .live_text
                            .session()
                            .is_some_and(|session| session.display_layer == layer)
                }
                _ => false,
            };
            let hover = !disabled && r.contains(self.pointer);
            if active || hover {
                frame.rounded(
                    inset(r, 1),
                    self.u(7),
                    if active {
                        ACTIVE
                    } else if b == Close {
                        CLOSE_HOVER
                    } else {
                        HOVER
                    },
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
                Layer(layer) => {
                    let color = if disabled { SECONDARY } else { INK };
                    label(
                        dc,
                        r,
                        match layer {
                            DisplayLayer::Translation => "译文",
                            DisplayLayer::Original => "原文",
                            DisplayLayer::Bilingual => "双语",
                        },
                        color,
                    );
                }
                ExpandTwoColumn => {
                    let icon_d = self.u(15).min(r.h - self.u(8)).max(1);
                    let icon_x = r.x + self.u(9);
                    let icon_r = Area {
                        x: icon_x,
                        y: r.y + (r.h - icon_d) / 2,
                        w: icon_d,
                        h: icon_d,
                    };
                    draw_icon(frame, icon_r, b, TEAL);
                    let text_x = icon_r.x + icon_r.w + self.u(2);
                    let text_r = Area {
                        x: text_x,
                        w: (r.x + r.w - text_x - self.u(4)).max(1),
                        ..r
                    };
                    label(dc, text_r, "展开两栏", TEAL);
                }
                CopyAll => label(dc, r, "复制全文", TEAL),
                EditAll => label(dc, r, "编辑全文", INK),
                ExitLiveText => label(
                    dc,
                    r,
                    if show_translation { "退出翻译" } else { "退出识字" },
                    INK,
                ),
                Translate if self.live_text.is_ready() => label(dc, r, "翻译 (T)", SECONDARY),
                MosaicMode(brush) => label(dc, r, if brush { "涂抹" } else { "框选" }, INK),
                Size(i) if self.tool == DrawTool::Text => {
                    label(dc, r, ["16", "24", "36"][i], INK)
                }
                Size(i) => {
                    let mosaic = self.tool == DrawTool::Mosaic;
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
                            Close => CLOSE_RED,
                            Translate => SECONDARY,
                            _ => INK,
                        },
                    );
                }
            }
            if hover {
                tip = hint(b, self.mode, show_translation).map(|s| (r, s));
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

fn hint(b: Button, mode: Mode, show_translation: bool) -> Option<&'static str> {
    Some(match b {
        Tool(DrawTool::Select) => "框选",
        Tool(DrawTool::Rect) => "矩形",
        Tool(DrawTool::Arrow) => "箭头",
        Tool(DrawTool::Line) => "直线",
        Tool(DrawTool::Pen) => "画笔",
        Tool(DrawTool::Text) => "文字 (A)",
        Tool(DrawTool::Mosaic) => "马赛克",
        Undo => "撤销 (Ctrl+Z)",
        Ocr if mode == Mode::Ocr => "识字 (R / Enter)",
        Ocr => "识字 (R)",
        Translate => "翻译 (T)",
        Layer(DisplayLayer::Translation) => "原地显示译文",
        Layer(DisplayLayer::Original) => "切回原文",
        Layer(DisplayLayer::Bilingual) => "双语对照卡片",
        ExpandTwoColumn => "在两栏窗口对照查看（不重复请求）",
        Pin => "贴图 (P)",
        Scroll => "长截图 (L)",
        Record => "切换录屏",
        Save => "保存 (Ctrl+S)",
        Close => "退出截图 (Esc)",
        Copy if mode == Mode::Ocr => "复制 (Ctrl+C)",
        Copy => "复制 (Ctrl+C / Enter)",
        CopyAll if show_translation => "复制当前视图全文 (Ctrl+C)",
        CopyAll => "复制全部识别文字 (Ctrl+C)",
        EditAll => "打开非模态编辑窗口",
        ExitLiveText if show_translation => "退出翻译返回原文 (Esc)",
        ExitLiveText => "返回普通选区 (Esc)",
        Choose => "调色板",
        Pick => "吸管",
        _ => return None,
    })
}

#[cfg(windows)]
unsafe fn draw_icon(frame: &Surface, r: Area, b: Button, color: u32) {
    let palette;
    let paths: &[&[(f32, f32)]] = match b {
        Tool(DrawTool::Select) => &[
            &[(3., 8.), (3., 3.), (8., 3.)],
            &[(16., 3.), (21., 3.), (21., 8.)],
            &[(21., 16.), (21., 21.), (16., 21.)],
            &[(8., 21.), (3., 21.), (3., 16.)],
        ],
        Tool(DrawTool::Rect) => &[&[(3., 5.), (21., 5.), (21., 19.), (3., 19.), (3., 5.)]],
        Tool(DrawTool::Arrow) => &[&[(4., 20.), (20., 4.), (12., 4.)], &[(20., 4.), (20., 12.)]],
        Tool(DrawTool::Line) => &[&[(4., 20.), (20., 4.)]],
        Tool(DrawTool::Pen) => &[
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
        Tool(DrawTool::Text) => &[
            &[(4., 5.), (20., 5.)],
            &[(12., 5.), (12., 20.)],
            &[(9., 20.), (15., 20.)],
        ],
        Tool(DrawTool::Mosaic) => &[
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
        ExpandTwoColumn => &[
            &[(3., 5.), (21., 5.), (21., 19.), (3., 19.), (3., 5.)],
            &[(12., 5.), (12., 19.)],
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
        Close => &[&[(6., 6.), (18., 18.)], &[(18., 6.), (6., 18.)]],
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
    let radius = if matches!(b, Copy | Close) {
        1.4
    } else {
        0.9
    };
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

#[cfg(windows)]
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

#[cfg(windows)]
fn mix(background: u8, foreground: u8, alpha: u32) -> u8 {
    ((background as u32 * (255 - alpha) + foreground as u32 * alpha + 127) / 255) as u8
}

#[cfg(windows)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_button_sits_immediately_left_of_copy_with_red_color_and_tooltip() {
        assert_eq!(TOP.len(), 16);
        assert_eq!(TOP[13], Save);
        assert_eq!(TOP[14], Close);
        assert_eq!(TOP[15], Copy);
        assert_eq!(TOP_DIVIDERS, [7, 8, 13]);
        assert_eq!(CLOSE_RED, rgb(0xE5, 0x48, 0x4D));
        assert_eq!(hint(Close, Mode::Capture, false), Some("退出截图 (Esc)"));
        assert_eq!(hint(Close, Mode::Ocr, true), Some("退出截图 (Esc)"));
    }

    #[test]
    fn annotation_and_translation_hints_keep_separate_shortcuts() {
        assert_eq!(hint(Tool(DrawTool::Text), Mode::Capture, false), Some("文字 (A)"));
        assert_eq!(hint(Translate, Mode::Ocr, false), Some("翻译 (T)"));
        assert_eq!(
            hint(ExpandTwoColumn, Mode::Ocr, true),
            Some("在两栏窗口对照查看（不重复请求）")
        );
        assert_eq!(hint(Layer(DisplayLayer::Translation), Mode::Ocr, true), Some("原地显示译文"));
        assert_eq!(hint(Layer(DisplayLayer::Original), Mode::Ocr, true), Some("切回原文"));
        assert_eq!(hint(Layer(DisplayLayer::Bilingual), Mode::Ocr, true), Some("双语对照卡片"));
        assert_eq!(hint(ExitLiveText, Mode::Ocr, true), Some("退出翻译返回原文 (Esc)"));
        assert_eq!(hint(ExitLiveText, Mode::Ocr, false), Some("返回普通选区 (Esc)"));
        assert_eq!(hint(Choose, Mode::Capture, false), Some("调色板"));
        assert_eq!(hint(Pick, Mode::Capture, false), Some("吸管"));
        for button in [Size(0), MosaicMode(true), Color(0), Panel] {
            assert_eq!(hint(button, Mode::Capture, false), None);
        }
    }

    #[test]
    fn top_toolbar_geometry_is_aligned_and_clamped_across_scales() {
        let monitor = Area { x: 0, y: 0, w: 1920, h: 1080 };
        for scale in [1.0, 1.5] {
            let sel = Area { x: 400, y: 200, w: 600, h: 400 };
            let (row, pad, _, _, items, dividers) = build_top_row(monitor, sel, scale, 0, 0);
            assert_eq!(items.len(), TOP.len());
            assert_eq!(dividers.len(), TOP_DIVIDERS.len());
            let last = items.last().unwrap().1;
            assert_eq!(last.x + last.w + pad, row.x + row.w);
            assert_eq!(items[0].1.x, row.x + pad);
            for pair in items.windows(2) {
                assert!(pair[0].1.x + pair[0].1.w <= pair[1].1.x);
            }
            for (b, r) in &items {
                assert!(r.x >= row.x && r.x + r.w <= row.x + row.w);
                assert!(r.y >= row.y && r.y + r.h <= row.y + row.h);
                if *b == Close {
                    let copy = items[15].1;
                    assert_eq!(r.x + r.w, copy.x);
                    assert_eq!(r.y, copy.y);
                }
            }
            for d in &dividers {
                assert!(d.x > row.x && d.x + d.w < row.x + row.w);
                assert!(d.y >= row.y && d.y + d.h <= row.y + row.h);
            }
            assert!(row.x >= monitor.x && row.x + row.w <= monitor.x + monitor.w);
            assert!(row.y >= monitor.y && row.y + row.h <= monitor.y + monitor.h);
        }

        // Near bottom edge flips above selection; narrow monitor scales down cleanly.
        let bottom_sel = Area { x: 10, y: 1020, w: 300, h: 50 };
        let (flipped, _, _, _, _, _) = build_top_row(monitor, bottom_sel, 1.0, 0, 0);
        assert!(flipped.y + flipped.h <= bottom_sel.y);
        assert!(flipped.x >= monitor.x);

        let narrow = Area { x: 0, y: 0, w: 400, h: 300 };
        let (row, pad, _, _, items, dividers) =
            build_top_row(narrow, Area { x: 0, y: 0, w: 200, h: 100 }, 1.0, 0, 0);
        assert_eq!(items.last().unwrap().1.x + items.last().unwrap().1.w + pad, row.x + row.w);
        assert_eq!(dividers.len(), 3);
        assert!(row.x + row.w <= narrow.w);
    }

    #[test]
    fn live_toolbar_geometry_matches_button_widths_and_dividers() {
        let monitor = Area { x: 0, y: 0, w: 1920, h: 1080 };
        let sel = Area { x: 500, y: 300, w: 500, h: 250 };
        for show_translation in [false, true] {
            for scale in [1.0, 1.5] {
                let (row, items, dividers) = build_live_row(monitor, sel, scale, show_translation);
                let pad = px(4, scale);
                let (specs, _) = live_specs(show_translation);
                assert_eq!(items.len(), specs.len());
                assert_eq!(dividers.len(), 2);
                let last = items.last().unwrap().1;
                assert_eq!(last.x + last.w + pad, row.x + row.w);
                assert_eq!(items[0].1.x, row.x + pad);
                for pair in items.windows(2) {
                    assert!(pair[0].1.x + pair[0].1.w <= pair[1].1.x);
                }
                for d in &dividers {
                    assert!(d.x > row.x && d.x + d.w < row.x + row.w);
                }
            }
        }
    }
}
