//! 译文覆盖与双语卡片的静态绘制缓存。
//! 作者：yangyang

use super::{
    build_y_index, intersect_area, measure_norm_x, utf8_char_offsets, DisplayLayer, LiveLine,
    LiveTextSession, TranslationText, YEntry,
};
use crate::{
    core::{
        gfx::{Area, Surface},
        win::*,
    },
    tools::ocr::output::Point,
    ui::{
        controls::colorref,
        theme::{rgb, INK, SECONDARY},
    },
};

const PAPER: u32 = rgb(250, 250, 245);

pub(super) struct View {
    pub area: Area,
    pub surface: Surface,
    pub lines: Vec<LiveLine>,
    pub y_index: Vec<YEntry>,
    pub max_bottom: Vec<i32>,
    card: Option<Card>,
}

struct Card {
    rows: Vec<(String, u32)>,
    font_px: i32,
    line_px: i32,
    padding: i32,
    visible: usize,
    offset: usize,
}

struct Font(HFONT);

impl Font {
    unsafe fn new(px: i32) -> Result<Self> {
        let font = super::create_measure_font(f64::from(px) / 24.);
        if font.is_null() {
            return Err("无法创建译文字体。".into());
        }
        Ok(Self(font))
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}

unsafe fn rect_fill(dc: HDC, area: Area) {
    let brush = CreateSolidBrush(colorref(PAPER));
    if !brush.is_null() {
        let r = RECT {
            left: area.x,
            top: area.y,
            right: area.x + area.w,
            bottom: area.y + area.h,
        };
        FillRect(dc, &r, brush);
        DeleteObject(brush);
    }
}

unsafe fn extents(dc: HDC, chars: &[u16]) -> SIZE {
    let mut size: SIZE = zeroed();
    GetTextExtentPoint32W(dc, chars.as_ptr(), chars.len() as i32, &mut size);
    size
}

unsafe fn draw_line(dc: HDC, area: Area, x0: i32, y0: i32, text: &str, color: u32) -> LiveLine {
    let chars: Vec<_> = text.encode_utf16().collect();
    let size = extents(dc, &chars);
    let y = area.y + ((area.h - size.cy) / 2).max(0);
    SetTextColor(dc, colorref(color));
    SetBkMode(dc, TRANSPARENT as i32);
    TextOutW(dc, area.x - x0, y - y0, chars.as_ptr(), chars.len() as i32);
    let raw_rect = Area {
        x: area.x,
        y,
        w: size.cx.clamp(1, area.w),
        h: size.cy.clamp(1, area.h),
    };
    LiveLine {
        text: text.to_owned(),
        raw_rect,
        visual_rect: raw_rect,
        quad: [Point { x: 0, y: 0 }; 4],
        score: None,
        char_offsets: utf8_char_offsets(text),
        norm_x: measure_norm_x(dc, text),
    }
}

impl View {
    pub(super) unsafe fn build(
        session: &LiveTextSession,
        text: &TranslationText,
        layer: DisplayLayer,
        monitor: Area,
        scale: f64,
    ) -> Result<Self> {
        if layer == DisplayLayer::Translation
            && !session.geometry_degraded
            && !session.lines.is_empty()
        {
            if let Some(view) = Self::in_place(session, text, scale)? {
                return Ok(view);
            }
        }
        Self::card(text, layer, monitor, scale)
    }

    unsafe fn in_place(
        session: &LiveTextSession,
        text: &TranslationText,
        scale: f64,
    ) -> Result<Option<Self>> {
        let area = session.selection;
        let surface = Surface::new(area.w, area.h)?;
        let dc = surface.dc;
        BitBlt(dc, 0, 0, area.w, area.h, session.base.dc, 0, 0, SRCCOPY);
        let mut lines = Vec::with_capacity(session.lines.len());
        let floor = (11. * scale).round().max(9.) as i32;
        let mut painted = Vec::new();
        for (original, translation) in session.lines.iter().zip(&text.translated) {
            let rect = original.raw_rect;
            if rect.h < floor
                || rect.w < floor
                || painted.iter().any(|r| intersect_area(rect, *r).is_some())
            {
                return Ok(None);
            }
            let chars: Vec<_> = translation.encode_utf16().collect();
            let mut px = rect.h.min((36. * scale).round() as i32).max(floor);
            let font = loop {
                let font = Font::new(px)?;
                let old = SelectObject(dc, font.0);
                let size = extents(dc, &chars);
                SelectObject(dc, old);
                if size.cx > 0 && size.cx <= rect.w - 2 && size.cy > 0 && size.cy <= rect.h {
                    break font;
                }
                if px == floor {
                    return Ok(None);
                }
                px = (px * 4 / 5).clamp(floor, px - 1);
            };
            rect_fill(
                dc,
                Area {
                    x: rect.x - area.x,
                    y: rect.y - area.y,
                    ..rect
                },
            );
            let old = SelectObject(dc, font.0);
            lines.push(draw_line(
                dc,
                Area {
                    x: rect.x + 1,
                    w: rect.w - 2,
                    ..rect
                },
                area.x,
                area.y,
                translation,
                INK,
            ));
            SelectObject(dc, old);
            painted.push(rect);
        }
        let (y_index, max_bottom) = build_y_index(&lines);
        Ok(Some(Self {
            area,
            surface,
            lines,
            y_index,
            max_bottom,
            card: None,
        }))
    }

    unsafe fn card(
        text: &TranslationText,
        layer: DisplayLayer,
        monitor: Area,
        scale: f64,
    ) -> Result<Self> {
        let px = |n: i32| (f64::from(n) * scale).round().max(1.) as i32;
        let pad = px(16);
        let w = (monitor.w - 2 * pad).min(px(760));
        let h = (monitor.h - px(130)).min(px(660));
        let font_px = px(16);
        let line_px = px(26);
        if w <= 2 * pad + font_px || h <= 2 * pad + 2 * line_px {
            return Err("当前显示区域太小，无法打开译文卡片。".into());
        }
        let area = Area {
            x: monitor.x + (monitor.w - w) / 2,
            y: monitor.y + px(48),
            w,
            h,
        };
        let surface = Surface::new(w, h)?;
        let font = Font::new(font_px)?;
        let old = SelectObject(surface.dc, font.0);
        let mut rows = Vec::new();
        for (original, translated) in text.source.iter().zip(&text.translated) {
            if layer == DisplayLayer::Bilingual {
                wrap(surface.dc, w - 2 * pad, original, SECONDARY, &mut rows);
            }
            wrap(surface.dc, w - 2 * pad, translated, INK, &mut rows);
        }
        SelectObject(surface.dc, old);
        let visible = ((h - 2 * pad) / line_px - 1) as usize;
        let mut view = Self {
            area,
            surface,
            lines: Vec::new(),
            y_index: Vec::new(),
            max_bottom: Vec::new(),
            card: Some(Card {
                rows,
                font_px,
                line_px,
                padding: pad,
                visible,
                offset: 0,
            }),
        };
        view.draw_card()?;
        Ok(view)
    }

    pub(super) fn is_card(&self) -> bool {
        self.card.is_some()
    }

    pub(super) unsafe fn scroll(&mut self, steps: i32) -> Result<bool> {
        let Some(card) = &mut self.card else {
            return Ok(false);
        };
        let next = card
            .offset
            .saturating_add_signed(steps as isize)
            .min(card.rows.len().saturating_sub(card.visible));
        if next == card.offset {
            return Ok(false);
        }
        card.offset = next;
        self.draw_card()?;
        Ok(true)
    }

    unsafe fn draw_card(&mut self) -> Result<()> {
        let card = self.card.as_ref().ok_or("译文卡片不可用。")?;
        let dc = self.surface.dc;
        let font = Font::new(card.font_px)?;
        rect_fill(
            dc,
            Area {
                x: 0,
                y: 0,
                ..self.area
            },
        );
        let old = SelectObject(dc, font.0);
        let row = |idx| Area {
            x: self.area.x + card.padding,
            y: self.area.y + card.padding + idx as i32 * card.line_px,
            w: self.area.w - 2 * card.padding,
            h: card.line_px,
        };
        self.lines.clear();
        for (idx, (text, color)) in card
            .rows
            .iter()
            .skip(card.offset)
            .take(card.visible)
            .enumerate()
        {
            self.lines.push(draw_line(
                dc,
                row(idx),
                self.area.x,
                self.area.y,
                text,
                *color,
            ));
        }
        if card.rows.len() > card.visible {
            let progress = format!(
                "滚轮浏览 · {}–{} / {}",
                card.offset + 1,
                card.offset + self.lines.len(),
                card.rows.len()
            );
            draw_line(
                dc,
                row(card.visible),
                self.area.x,
                self.area.y,
                &progress,
                SECONDARY,
            );
        }
        SelectObject(dc, old);
        (self.y_index, self.max_bottom) = build_y_index(&self.lines);
        Ok(())
    }
}

unsafe fn wrap(dc: HDC, width: i32, mut text: &str, color: u32, rows: &mut Vec<(String, u32)>) {
    while !text.is_empty() {
        // Limit the probe to one reasonable screen line, even for very long responses.
        let bytes = text.char_indices().nth(512).map_or(text.len(), |(i, _)| i);
        let chars: Vec<_> = text[..bytes].encode_utf16().collect();
        let mut count = 0;
        let mut size: SIZE = zeroed();
        let ok = GetTextExtentExPointW(
            dc,
            chars.as_ptr(),
            chars.len() as i32,
            width,
            &mut count,
            null_mut(),
            &mut size,
        );
        let mut units = 0;
        let mut end = 0;
        if ok != 0 {
            for ch in text[..bytes].chars() {
                units += ch.len_utf16();
                if units > count as usize {
                    break;
                }
                end += ch.len_utf8();
            }
        }
        if end == 0 {
            end = text.chars().next().unwrap().len_utf8();
        }
        if end < text.len() && text[..end].ends_with(|c: char| c.is_ascii_alphanumeric()) {
            if let Some(space) = text[..end]
                .rfind(char::is_whitespace)
                .filter(|&space| space != 0)
            {
                end = space;
            }
        }
        rows.push((text[..end].trim_end().to_owned(), color));
        text = text[end..].trim_start();
    }
}
