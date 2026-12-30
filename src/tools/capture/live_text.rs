//! 截图选区原地识字（Live Text 风格）的排版排序、划词定位与局部重绘。
//! 作者：yangyang

use crate::core::gfx::Area;
#[cfg(windows)]
use crate::core::gfx::Surface;
#[cfg(all(test, not(windows)))]
use crate::ocr_output::{OcrLine, OcrOutput, Point, Rect};
#[cfg(windows)]
use crate::{
    core::win::*,
    tools::ocr::output::{OcrLine, OcrOutput, Rect},
    ui::theme as mica,
};

#[cfg(windows)]
const DIM_COLOR: [u8; 3] = [34, 30, 26]; // BGRA 顺序：深灰压暗蒙层
#[cfg(windows)]
const DIM_ALPHA: u32 = 112; // ~44%
#[cfg(windows)]
const HIGHLIGHT_COLOR: [u8; 3] = [255, 160, 56]; // BGRA 顺序：浅蓝划词高亮
#[cfg(windows)]
const HIGHLIGHT_ALPHA: u32 = 96; // ~38%

#[cfg(windows)]
#[path = "translation_view.rs"]
mod translation_view;
#[cfg(windows)]
use translation_view::View;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayLayer {
    Original,
    Translation,
    Bilingual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TranslationJob {
    pub session: u64,
    pub revision: u64,
    pub request: u64,
}

impl TranslationJob {
    pub(super) fn matches(self, active: Option<Self>, session: u64, revision: u64) -> bool {
        active == Some(self) && self.session == session && self.revision == revision
    }
}

pub(super) struct TranslationText {
    pub source: Vec<String>,
    pub translated: Vec<String>,
    pub engine: String,
}

impl TranslationText {
    pub(super) fn new(source: Vec<String>, translated: Vec<String>, engine: String) -> Option<Self> {
        (!source.is_empty() && source.len() == translated.len()).then_some(Self {
            source,
            translated,
            engine,
        })
    }

    pub(super) fn full(&self, layer: DisplayLayer) -> String {
        match layer {
            DisplayLayer::Original => self.source.join("\n"),
            DisplayLayer::Translation => self.translated.join("\n"),
            DisplayLayer::Bilingual => self
                .source
                .iter()
                .zip(&self.translated)
                .map(|(source, translated)| format!("{source}\n{translated}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }
}

/// 识字态状态机。
pub(super) enum LiveTextState {
    /// 普通截图态。
    Idle,
    /// 后台识别中，绑定 session + revision 防止旧作业覆盖。
    Loading { session: u64, revision: u64 },
    /// 原地识字就绪（包含 geometry_degraded 降级兜底）。
    Ready(Box<LiveTextSession>),
    /// 识别失败或无文字的轻量提示态。
    Failed,
}

impl LiveTextState {
    pub(super) fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    pub(super) fn is_loading(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }

    pub(super) fn matches_job(&self, session: u64, revision: u64) -> bool {
        matches!(self, Self::Loading { session: s, revision: r } if (*s, *r) == (session, revision))
    }

    pub(super) fn session(&self) -> Option<&LiveTextSession> {
        match self {
            Self::Ready(session) => Some(session),
            _ => None,
        }
    }

    pub(super) fn session_mut(&mut self) -> Option<&mut LiveTextSession> {
        match self {
            Self::Ready(session) => Some(session),
            _ => None,
        }
    }

    #[cfg(windows)]
    pub(super) fn has_text_selection(&self) -> bool {
        self.session()
            .and_then(|s| s.selection_range)
            .is_some_and(|r| !r.is_empty())
    }
}

/// 单行识字结果及划词所需的归一化字符边界。
pub(super) struct LiveLine {
    pub text: String,
    /// 覆盖层坐标下的原始行框。
    pub raw_rect: Area,
    /// 覆盖层坐标下微扩后的圆角亮出区域（用于挖空与选中底色）。
    pub visual_rect: Area,
    /// 各 UTF-8 字符边界字节偏移，长度 = char_count + 1。
    pub char_offsets: Vec<usize>,
    /// 各 UTF-8 字符边界在 [0.0, 1.0] 内的归一化累计宽度，长度 = char_count + 1。
    pub norm_x: Vec<f32>,
}

impl LiveLine {
    pub(super) fn char_count(&self) -> usize {
        self.char_offsets.len().saturating_sub(1)
    }

    /// 严格按 UTF-8 字符边界切片，自动规范化起止顺序并钳制越界。
    pub(super) fn slice(&self, start: usize, end: usize) -> &str {
        let count = self.char_count();
        let lo = start.min(end).min(count);
        let hi = start.max(end).min(count);
        &self.text[self.char_offsets[lo]..self.char_offsets[hi]]
    }

    /// 中点二分定位屏幕 x 坐标对应的字符插字符索引（0..=char_count）。
    pub(super) fn char_index_at_x(&self, px: i32) -> usize {
        char_index_at_x(&self.norm_x, self.raw_rect.x, self.raw_rect.x + self.raw_rect.w, px)
    }

    /// 计算字符范围 `[start, end)` 在覆盖层上的高亮矩形。
    pub(super) fn range_rect(&self, start: usize, end: usize) -> Option<Area> {
        let count = self.char_count();
        let lo = start.min(end).min(count);
        let hi = start.max(end).min(count);
        if lo == hi {
            return None;
        }
        let width = self.raw_rect.w as f32;
        let x0 = self.raw_rect.x + (self.norm_x[lo] * width).round() as i32;
        let x1 = self.raw_rect.x + (self.norm_x[hi] * width).round() as i32;
        let left = x0.max(self.visual_rect.x);
        let right = x1.min(self.visual_rect.x + self.visual_rect.w).max(left + 1);
        Some(Area {
            x: left,
            y: self.visual_rect.y,
            w: right - left,
            h: self.visual_rect.h,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TextPos {
    pub line: usize,
    pub char_idx: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TextSelection {
    pub anchor: TextPos,
    pub focus: TextPos,
}

impl TextSelection {
    pub(super) fn ordered(&self) -> (TextPos, TextPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

/// 按 `top` 排序的 y 区间索引项，配合前缀最大 `bottom` 实现 O(log N + k) 命中。
#[derive(Clone, Copy, Debug)]
struct YEntry {
    top: i32,
    bottom: i32,
    line_idx: usize,
}

/// 原地识字会话数据（包含几何缓存、划词状态、译文展示层）。
pub(super) struct LiveTextSession {
    pub session_id: u64,
    pub revision: u64,
    /// 创建该会话时的选区（覆盖层坐标）。
    pub selection: Area,
    /// 原始识别全文。
    pub full_text: String,
    /// 按阅读顺序（分栏 + 行序）排列的文字行。
    pub lines: Vec<LiveLine>,
    /// 行框几何是否降级（true 时 lines 为空，仅支持复制全文或打开编辑窗）。
    pub geometry_degraded: bool,
    /// 供「编辑全文」「两栏翻译」复用的选区 PNG，避免 UI 线程重复编码。
    pub png: Vec<u8>,
    pub display_layer: DisplayLayer,
    pub show_translation: bool,
    pub translation: Option<TranslationText>,
    #[cfg(windows)]
    view: Option<View>,
    /// 当前划词选区。
    pub selection_range: Option<TextSelection>,
    /// 是否正在拖拽划词。
    pub dragging: bool,
    /// 上一次实际绘制的高亮区域边界（防止合并 WM_MOUSEMOVE 漏刷旧选区）。
    pub painted_bounds: Option<Area>,
    /// 预合成静态底图（压暗蒙层 + 挖空亮出文字行），仅在 Windows 渲染时创建。
    #[cfg(windows)]
    pub base: Surface,
    y_index: Vec<YEntry>,
    max_bottom: Vec<i32>,
}

impl LiveTextSession {
    /// 构建纯逻辑会话（供跨平台单元测试与 Windows 包装调用）。
    fn build_core(
        selection: Area,
        output: OcrOutput,
        mut measure: impl FnMut(&str) -> Vec<f32>,
    ) -> (String, Vec<LiveLine>, bool, Vec<YEntry>, Vec<i32>) {
        let OcrOutput {
            full_text,
            lines: mut raw_lines,
            geometry_degraded,
        } = output;
        let ordered = if geometry_degraded {
            Vec::new()
        } else {
            let order = sort_reading_order(&raw_lines);
            order
                .into_iter()
                .filter_map(|idx| {
                    let line = &mut raw_lines[idx];
                    if line.text.is_empty() {
                        return None;
                    }
                    let raw_rect = rect_to_area(line.rect, selection);
                    if raw_rect.w <= 0 || raw_rect.h <= 0 {
                        return None;
                    }
                    let visual_rect = expand_visual_rect(raw_rect, selection);
                    let char_offsets = utf8_char_offsets(&line.text);
                    let norm_x = measure(&line.text);
                    Some(LiveLine {
                        text: std::mem::take(&mut line.text),
                        raw_rect,
                        visual_rect,
                        char_offsets,
                        norm_x,
                    })
                })
                .collect::<Vec<_>>()
        };
        let (y_index, max_bottom) = build_y_index(&ordered);
        (full_text, ordered, geometry_degraded, y_index, max_bottom)
    }

    #[cfg(windows)]
    pub(super) unsafe fn new(
        session_id: u64,
        revision: u64,
        selection: Area,
        output: OcrOutput,
        png: Vec<u8>,
        original: &Surface,
        measure_dc: HDC,
    ) -> Result<Self> {
        let (full_text, lines, geometry_degraded, y_index, max_bottom) =
            Self::build_core(selection, output, |text| measure_norm_x(measure_dc, text));
        let base = compose_static_base(original, selection, &lines)?;
        Ok(Self {
            session_id,
            revision,
            selection,
            full_text,
            lines,
            geometry_degraded,
            png,
            display_layer: DisplayLayer::Original,
            show_translation: false,
            translation: None,
            view: None,
            selection_range: None,
            dragging: false,
            painted_bounds: None,
            base,
            y_index,
            max_bottom,
        })
    }

    pub(super) fn source_lines(&self) -> Vec<String> {
        if !self.lines.is_empty() {
            return self.lines.iter().map(|line| line.text.clone()).collect();
        }
        self.full_text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn has_translation(&self) -> bool {
        self.translation.is_some()
    }

    #[cfg(windows)]
    pub(super) fn active_area(&self) -> Area {
        self.view.as_ref().map_or(self.selection, |view| view.area)
    }

    #[cfg(windows)]
    pub(super) fn card_area(&self) -> Option<Area> {
        self.view.as_ref().filter(|view| view.is_card()).map(|view| view.area)
    }

    fn active_lines(&self) -> &[LiveLine] {
        #[cfg(windows)]
        if let Some(view) = &self.view {
            return &view.lines;
        }
        &self.lines
    }

    fn active_y_index(&self) -> (&[YEntry], &[i32]) {
        #[cfg(windows)]
        if let Some(view) = &self.view {
            return (&view.y_index, &view.max_bottom);
        }
        (&self.y_index, &self.max_bottom)
    }

    pub(super) fn layer_text(&self) -> String {
        if self.display_layer != DisplayLayer::Original {
            if let Some(translation) = &self.translation {
                return translation.full(self.display_layer);
            }
        }
        self.full_text.clone()
    }

    pub(super) fn reset_for_layer(&mut self, layer: DisplayLayer, show_translation: bool) {
        self.display_layer = layer;
        self.show_translation = show_translation;
        self.selection_range = None;
        self.dragging = false;
        self.painted_bounds = None;
    }

    #[cfg(windows)]
    pub(super) unsafe fn set_layer(
        &mut self,
        layer: DisplayLayer,
        monitor: Area,
        scale: f64,
    ) -> Result<()> {
        if layer == DisplayLayer::Original {
            self.view = None;
            self.reset_for_layer(layer, self.show_translation);
            return Ok(());
        }
        let text = self.translation.as_ref().ok_or("尚无译文结果。")?;
        let view = View::build(self, text, layer, monitor, scale)?;
        self.view = Some(view);
        self.reset_for_layer(layer, true);
        Ok(())
    }

    #[cfg(windows)]
    pub(super) unsafe fn set_translation(
        &mut self,
        text: TranslationText,
        monitor: Area,
        scale: f64,
    ) -> Result<()> {
        self.translation = Some(text);
        self.show_translation = true;
        let view = View::build(
            self,
            self.translation.as_ref().unwrap(),
            DisplayLayer::Translation,
            monitor,
            scale,
        )?;
        self.view = Some(view);
        self.reset_for_layer(DisplayLayer::Translation, true);
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn exit_translation(&mut self) {
        self.view = None;
        self.reset_for_layer(DisplayLayer::Original, false);
    }

    #[cfg(windows)]
    pub(super) unsafe fn scroll_view(&mut self, steps: i32) -> Result<bool> {
        let Some(view) = &mut self.view else {
            return Ok(false);
        };
        let scrolled = view.scroll(steps)?;
        if scrolled {
            self.selection_range = None;
            self.dragging = false;
            self.painted_bounds = None;
        }
        Ok(scrolled)
    }

    /// 通过 y 区间索引快速命中当前展示层的文字行（严格检查高亮框）。
    pub(super) fn hit_line(&self, p: (i32, i32)) -> Option<usize> {
        let (index, bottoms) = self.active_y_index();
        let lines = self.active_lines();
        let hi = index.partition_point(|e| e.top <= p.1);
        for i in (0..hi).rev() {
            if bottoms[i] < p.1 {
                break;
            }
            let entry = index[i];
            if entry.bottom >= p.1 && lines[entry.line_idx].visual_rect.contains(p) {
                return Some(entry.line_idx);
            }
        }
        None
    }

    /// 精确命中或吸附到最近文字行的字符插字符位置（拖拽跨行间隙时使用）。
    pub(super) fn nearest_caret(&self, p: (i32, i32)) -> Option<TextPos> {
        let lines = self.active_lines();
        if lines.is_empty() {
            return None;
        }
        if let Some(idx) = self.hit_line(p) {
            return Some(TextPos {
                line: idx,
                char_idx: lines[idx].char_index_at_x(p.0),
            });
        }
        // 未直接命中时优先按垂直距离吸附，同 y 带内按水平距离区分左右分栏。
        let best = lines
            .iter()
            .enumerate()
            .min_by_key(|(_, line)| {
                let r = line.visual_rect;
                let dy = if p.1 < r.y {
                    r.y - p.1
                } else if p.1 >= r.y + r.h {
                    p.1 - (r.y + r.h - 1)
                } else {
                    0
                };
                let dx = if p.0 < r.x {
                    r.x - p.0
                } else if p.0 >= r.x + r.w {
                    p.0 - (r.x + r.w - 1)
                } else {
                    0
                };
                (dy, dx)
            })
            .map(|(idx, _)| idx)?;
        Some(TextPos {
            line: best,
            char_idx: lines[best].char_index_at_x(p.0),
        })
    }

    pub(super) fn extend_selection(&mut self, p: (i32, i32)) -> Option<Area> {
        let selection = self.selection_range?;
        let focus = self.nearest_caret(p)?;
        if selection.focus == focus {
            return None;
        }
        self.selection_range = Some(TextSelection { focus, ..selection });
        self.damage_for_current()
    }

    fn highlight_rects(&self) -> impl Iterator<Item = Area> + '_ {
        let lines = self.active_lines();
        self.selection_range.filter(|s| !s.is_empty()).into_iter().flat_map(move |sel| {
            let (start, end) = sel.ordered();
            (start.line..=end.line.min(lines.len().saturating_sub(1))).filter_map(move |idx| {
                let line = &lines[idx];
                let lo = if idx == start.line { start.char_idx } else { 0 };
                let hi = if idx == end.line { end.char_idx } else { line.char_count() };
                line.range_rect(lo, hi)
            })
        })
    }

    /// 提取当前选中文本（按阅读顺序跨行以 `\n` 连接，严格 UTF-8 字符边界）。
    pub(super) fn selected_text(&self) -> Option<String> {
        let sel = self.selection_range.filter(|s| !s.is_empty())?;
        let (start, end) = sel.ordered();
        extract_selected_text(self.active_lines(), start, end)
    }

    /// 返回用于 Ctrl+C 的文本及提示文案：有蓝选复制选区，否则复制当前层全文。
    #[cfg(windows)]
    pub(super) fn copy_payload(&self) -> (&'static str, std::borrow::Cow<'_, str>) {
        if let Some(selected) = self.selected_text().filter(|s| !s.is_empty()) {
            ("已复制选中文字", selected.into())
        } else if self.display_layer != DisplayLayer::Original && self.translation.is_some() {
            ("已复制全文", self.layer_text().into())
        } else {
            ("已复制全文", self.full_text.as_str().into())
        }
    }

    /// 更新划词状态并返回需要局部刷新的脏矩形（旧选区 ∪ 新选区）。
    pub(super) fn damage_for_current(&mut self) -> Option<Area> {
        let next_bounds = self.highlight_rects().filter(|r| r.w > 0 && r.h > 0).reduce(merge_rect);
        let damage = merge_damage(self.painted_bounds, next_bounds);
        // 同步更新已绘制目标边界，若无变化则返回 None 避免多余重绘。
        if self.painted_bounds == next_bounds {
            None
        } else {
            self.painted_bounds = next_bounds;
            damage
        }
    }

    /// 清除蓝选并返回需局部刷新的旧选区矩形。
    pub(super) fn clear_selection(&mut self) -> Option<Area> {
        self.selection_range = None;
        self.dragging = false;
        self.damage_for_current()
    }

    /// 在 `WM_PAINT` 中将缓存底图与当前划词高亮合成到 `frame`（仅触碰 `clip` 内像素）。
    #[cfg(windows)]
    pub(super) unsafe fn paint_into(&self, frame: &Surface, clip: Area) {
        self.blit_layer(frame, clip, self.selection, &self.base);
        if let Some(view) = &self.view {
            self.blit_layer(frame, clip, view.area, &view.surface);
        }
        let mut rects = self.highlight_rects().filter_map(|r| r.intersect(clip)).peekable();
        if rects.peek().is_none() {
            return;
        }
        GdiFlush();
        let pixels = std::slice::from_raw_parts_mut(frame.bits, (frame.w * frame.h) as usize * 4);
        for area in rects {
            blend_rect_bgra(pixels, frame.w, area, HIGHLIGHT_COLOR, HIGHLIGHT_ALPHA);
        }
    }
    #[cfg(windows)]
    unsafe fn blit_layer(&self, frame: &Surface, clip: Area, area: Area, surface: &Surface) {
        if let Some(target) = area.intersect(clip) {
            BitBlt(frame.dc, target.x, target.y, target.w, target.h, surface.dc,
                target.x - area.x, target.y - area.y, SRCCOPY);
        }
    }

}

/// 合并两个矩形为包含两者的最小外接矩形。
pub(super) fn merge_rect(a: Area, b: Area) -> Area {
    let left = a.x.min(b.x);
    let top = a.y.min(b.y);
    let right = (a.x + a.w).max(b.x + b.w);
    let bottom = (a.y + a.h).max(b.y + b.h);
    Area {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    }
}

/// 合并旧选区与新选区为局部脏矩形（旧选区 ∪ 新选区）。
pub(super) fn merge_damage(old: Option<Area>, new: Option<Area>) -> Option<Area> {
    match (old, new) {
        (Some(a), Some(b)) => Some(merge_rect(a, b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[cfg(windows)]
pub(super) fn expand_shadow(a: Area, pad: i32) -> Area {
    Area {
        x: a.x - pad,
        y: a.y - pad,
        w: a.w + 2 * pad,
        h: a.h + 2 * pad,
    }
}

fn rect_to_area(r: Rect, sel: Area) -> Area {
    let x = sel.x + r.left as i32;
    let y = sel.y + r.top as i32;
    let right = (sel.x + r.right as i32 + 1).min(sel.x + sel.w);
    let bottom = (sel.y + r.bottom as i32 + 1).min(sel.y + sel.h);
    Area {
        x: x.max(sel.x),
        y: y.max(sel.y),
        w: (right - x.max(sel.x)).max(0),
        h: (bottom - y.max(sel.y)).max(0),
    }
}

/// 按行高微扩亮出矩形并钳制在选区范围内。
fn expand_visual_rect(raw: Area, sel: Area) -> Area {
    let pad_x = ((raw.h as f32 * 0.14).round() as i32).clamp(2, 6);
    let pad_y = ((raw.h as f32 * 0.10).round() as i32).clamp(1, 4);
    let left = (raw.x - pad_x).max(sel.x);
    let top = (raw.y - pad_y).max(sel.y);
    let right = (raw.x + raw.w + pad_x).min(sel.x + sel.w);
    let bottom = (raw.y + raw.h + pad_y).min(sel.y + sel.h);
    Area {
        x: left,
        y: top,
        w: (right - left).max(1),
        h: (bottom - top).max(1),
    }
}

fn utf8_char_offsets(text: &str) -> Vec<usize> {
    let mut offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    offsets.push(text.len());
    offsets
}

/// 按 UTF-16 累计宽度归一化到 `[0.0, 1.0]`，严格对应每个 UTF-8 字符边界。
pub(super) fn normalize_extents(utf16_extents: &[i32], char_utf16_ends: &[usize]) -> Vec<f32> {
    let n = char_utf16_ends.len();
    if n == 0 {
        return vec![0.0];
    }
    let mut norm = Vec::with_capacity(n + 1);
    norm.push(0.0);
    let last_extent = char_utf16_ends
        .last()
        .and_then(|&end| end.checked_sub(1))
        .and_then(|i| utf16_extents.get(i).copied())
        .unwrap_or(0);
    if last_extent <= 0 {
        for i in 1..=n {
            norm.push(i as f32 / n as f32);
        }
        return norm;
    }
    let total = last_extent as f32;
    let mut prev = 0.0f32;
    for (i, &end) in char_utf16_ends.iter().enumerate() {
        let raw = end
            .checked_sub(1)
            .and_then(|idx| utf16_extents.get(idx).copied())
            .unwrap_or(last_extent)
            .max(0) as f32;
        let value = (raw / total).clamp(prev, 1.0);
        norm.push(if i + 1 == n { 1.0 } else { value });
        prev = value;
    }
    norm
}

/// 基于字符视觉宽度的兜底归一化估算（非 Windows 单测及 GDI 失败回退共用）。
pub(super) fn estimate_norm_x(text: &str) -> Vec<f32> {
    let mut cum = Vec::with_capacity(text.chars().count() + 1);
    cum.push(0.0f32);
    let mut total = 0.0f32;
    for ch in text.chars() {
        let w = if ch.is_ascii() {
            match ch {
                ' ' | '.' | ',' | ':' | ';' | '!' | '\'' | '`' | 'i' | 'l' | '|' => 0.6,
                'W' | 'M' | 'm' | 'w' => 1.35,
                'A'..='Z' => 1.15,
                _ => 1.0,
            }
        } else {
            // 中日韩字符与全角标点按双倍窄字符宽度估算。
            2.0
        };
        total += w;
        cum.push(total);
    }
    if total <= 0.0 {
        return vec![0.0];
    }
    for v in &mut cum {
        *v /= total;
    }
    if let Some(last) = cum.last_mut() {
        *last = 1.0;
    }
    cum
}

/// 中点二分定位 x 坐标对应的字符边界索引。
pub(super) fn char_index_at_x(norm_x: &[f32], left: i32, right: i32, px: i32) -> usize {
    let n = norm_x.len().saturating_sub(1);
    if n == 0 || px <= left {
        return 0;
    }
    if px >= right || right <= left {
        return n;
    }
    let target = (px - left) as f32 / (right - left) as f32;
    let mut lo = 0;
    let mut hi = n;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let center = (norm_x[mid] + norm_x[mid + 1]) * 0.5;
        if target < center {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

fn extract_selected_text(lines: &[LiveLine], start: TextPos, end: TextPos) -> Option<String> {
    if start >= end || start.line >= lines.len() {
        return None;
    }
    let end_line = end.line.min(lines.len() - 1);
    let mut out = String::new();
    for (offset, line) in lines[start.line..=end_line].iter().enumerate() {
        let idx = start.line + offset;
        let lo = if idx == start.line { start.char_idx } else { 0 };
        let hi = if idx == end.line {
            end.char_idx
        } else {
            line.char_count()
        };
        if offset > 0 {
            out.push('\n');
        }
        out.push_str(line.slice(lo, hi));
    }
    Some(out)
}

fn build_y_index(lines: &[LiveLine]) -> (Vec<YEntry>, Vec<i32>) {
    let mut entries: Vec<YEntry> = lines
        .iter()
        .enumerate()
        .map(|(line_idx, line)| YEntry {
            top: line.visual_rect.y,
            bottom: line.visual_rect.y + line.visual_rect.h - 1,
            line_idx,
        })
        .collect();
    entries.sort_by_key(|e| (e.top, e.bottom));
    let mut max_bottom = Vec::with_capacity(entries.len());
    let mut current_max = i32::MIN;
    for entry in &entries {
        current_max = current_max.max(entry.bottom);
        max_bottom.push(current_max);
    }
    (entries, max_bottom)
}

/// 分栏 + 行序阅读顺序排序（递归 XY-cut）。
pub(super) fn sort_reading_order(lines: &[OcrLine]) -> Vec<usize> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut heights: Vec<u32> = lines
        .iter()
        .map(|l| l.rect.bottom.saturating_sub(l.rect.top) + 1)
        .collect();
    heights.sort_unstable();
    let h_med = heights[heights.len() / 2].max(1) as f32;
    let mut idxs: Vec<usize> = (0..lines.len()).collect();
    sort_region(lines, &mut idxs, h_med);
    idxs
}

fn sort_region(lines: &[OcrLine], idxs: &mut [usize], h_med: f32) {
    if idxs.len() <= 1 {
        return;
    }
    // 1. 优先尝试垂直分栏切分（需存在明显列间距且两侧在纵向上有重叠）。
    if let Some(split) = find_vertical_split(lines, idxs, h_med) {
        let (left, right) = idxs.split_at_mut(split);
        sort_region(lines, left, h_med);
        sort_region(lines, right, h_med);
        return;
    }
    // 2. 若因通栏标题/页脚无法整体垂直切分，则按水平间隙分带后递归。
    if let Some(split) = find_horizontal_split(lines, idxs) {
        let (top, bottom) = idxs.split_at_mut(split);
        sort_region(lines, top, h_med);
        sort_region(lines, bottom, h_med);
        return;
    }
    // 3. 基础情况：按视觉行中心聚类后从左到右排序。
    sort_rows(lines, idxs, h_med);
}

fn find_vertical_split(lines: &[OcrLine], idxs: &mut [usize], h_med: f32) -> Option<usize> {
    if idxs.len() < 2 {
        return None;
    }
    let col_gap = (h_med * 1.2).max(20.0) as i64;
    idxs.sort_by_key(|&i| (lines[i].rect.left, lines[i].rect.top));
    let mut best: Option<(i64, usize)> = None;
    let mut left_max = i64::MIN;
    for split in 1..idxs.len() {
        left_max = left_max.max(i64::from(lines[idxs[split - 1]].rect.right));
        let right_min = i64::from(lines[idxs[split]].rect.left);
        let gap = right_min - left_max;
        if gap < col_gap {
            continue;
        }
        // 要求左右两侧在纵向区间上存在重叠，避免单列缩进被误判为双栏。
        let (lt, lb) = y_span(lines, &idxs[..split]);
        let (rt, rb) = y_span(lines, &idxs[split..]);
        if lb >= rt && rb >= lt && best.is_none_or(|(best_gap, _)| gap > best_gap) {
            best = Some((gap, split));
        }
    }
    best.map(|(_, split)| split)
}

fn find_horizontal_split(lines: &[OcrLine], idxs: &mut [usize]) -> Option<usize> {
    if idxs.len() < 2 {
        return None;
    }
    idxs.sort_by_key(|&i| (lines[i].rect.top, lines[i].rect.left));
    // 优先剥离全宽通栏行（标题、页脚、通栏分隔行），避免误切分两栏内部的行间距。
    let min_left = idxs.iter().map(|&i| lines[i].rect.left).min().unwrap_or(0);
    let max_right = idxs.iter().map(|&i| lines[i].rect.right).max().unwrap_or(0);
    let total_w = (max_right.saturating_sub(min_left)).max(1) as f32;
    let is_wide = |i: usize| {
        (lines[i].rect.right.saturating_sub(lines[i].rect.left) + 1) as f32 >= total_w * 0.75
    };
    // 首末窄行之间的切点两侧均含窄行，无需逐个重扫上下两段。
    let first = idxs.iter().position(|&i| !is_wide(i))?;
    let last = idxs.iter().rposition(|&i| !is_wide(i))?;
    let mut upper_max = 0;
    for split in 1..idxs.len() {
        upper_max = upper_max.max(lines[idxs[split - 1]].rect.bottom);
        if (split <= first || split > last) && lines[idxs[split]].rect.top > upper_max {
            return Some(split);
        }
    }
    None
}

fn y_span(lines: &[OcrLine], idxs: &[usize]) -> (u32, u32) {
    let top = idxs.iter().map(|&i| lines[i].rect.top).min().unwrap_or(0);
    let bottom = idxs
        .iter()
        .map(|&i| lines[i].rect.bottom)
        .max()
        .unwrap_or(0);
    (top, bottom)
}

fn sort_rows(lines: &[OcrLine], idxs: &mut [usize], h_med: f32) {
    let row_tol = (h_med * 0.55).max(4.0);
    let center_y = |i: usize| (lines[i].rect.top + lines[i].rect.bottom) as f32 * 0.5;
    idxs.sort_by(|&a, &b| center_y(a).total_cmp(&center_y(b)));
    let mut start = 0;
    while start < idxs.len() {
        let mut end = start + 1;
        let anchor_y = center_y(idxs[start]);
        while end < idxs.len() && (center_y(idxs[end]) - anchor_y).abs() <= row_tol {
            end += 1;
        }
        idxs[start..end].sort_by_key(|&i| lines[i].rect.left);
        start = end;
    }
}

#[cfg(windows)]
pub(super) unsafe fn create_measure_font(scale: f64) -> HFONT {
    CreateFontW(
        -(24.0 * scale).round() as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        DEFAULT_CHARSET as _,
        0,
        0,
        CLEARTYPE_QUALITY as _,
        0,
        wide("Microsoft YaHei UI").as_ptr(),
    )
}

/// 使用 Win32 `GetTextExtentExPointW` 获取 UTF-16 字素累计宽度并归一化。
#[cfg(windows)]
pub(super) unsafe fn measure_norm_x(dc: HDC, text: &str) -> Vec<f32> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return vec![0.0];
    }
    let char_utf16_ends: Vec<usize> = {
        let mut ends = Vec::with_capacity(text.chars().count());
        let mut pos = 0;
        for ch in text.chars() {
            pos += ch.len_utf16();
            ends.push(pos);
        }
        ends
    };
    let mut partial = vec![0i32; utf16.len()];
    let mut size: SIZE = zeroed();
    let ok = GetTextExtentExPointW(
        dc,
        utf16.as_ptr(),
        utf16.len() as i32,
        i32::MAX,
        null_mut(),
        partial.as_mut_ptr(),
        &mut size,
    );
    if ok == 0 {
        return estimate_norm_x(text);
    }
    normalize_extents(&partial, &char_utf16_ends)
}

/// 预合成静态底图：整个选区压暗蒙层，识别到的文字行以圆角抗锯齿方式还原原图。
#[cfg(windows)]
unsafe fn compose_static_base(
    original: &Surface,
    selection: Area,
    lines: &[LiveLine],
) -> Result<Surface> {
    let base = Surface::new(selection.w, selection.h)?;
    BitBlt(
        base.dc,
        0,
        0,
        selection.w,
        selection.h,
        original.dc,
        selection.x,
        selection.y,
        SRCCOPY,
    );
    GdiFlush();
    let total_len = (selection.w * selection.h) as usize * 4;
    let dst = std::slice::from_raw_parts_mut(base.bits, total_len);
    blend_rect_bgra(
        dst,
        selection.w,
        Area {
            x: 0,
            y: 0,
            w: selection.w,
            h: selection.h,
        },
        DIM_COLOR,
        DIM_ALPHA,
    );
    let src = original.pixels();
    for line in lines {
        let r = Area {
            x: line.visual_rect.x - selection.x,
            y: line.visual_rect.y - selection.y,
            w: line.visual_rect.w,
            h: line.visual_rect.h,
        };
        let radius = ((r.h as f32 * 0.22).round() as i32).clamp(3, 6) as f32;
        for y in r.y.max(0)..(r.y + r.h).min(selection.h) {
            for x in r.x.max(0)..(r.x + r.w).min(selection.w) {
                let d = mica::distance(r, radius, x as f32 + 0.5, y as f32 + 0.5);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = (cov * 255.0).round() as u32;
                let di = ((y * selection.w + x) * 4) as usize;
                let si = (((selection.y + y) * original.w + (selection.x + x)) * 4) as usize;
                for ch in 0..3 {
                    dst[di + ch] =
                        ((dst[di + ch] as u32 * (255 - a) + src[si + ch] as u32 * a + 127) / 255)
                            as u8;
                }
            }
        }
    }
    Ok(base)
}

#[cfg(windows)]
fn blend_rect_bgra(pixels: &mut [u8], stride_px: i32, area: Area, bgr: [u8; 3], alpha: u32) {
    let inv = 255 - alpha;
    for y in area.y..(area.y + area.h) {
        let row_start = (y * stride_px + area.x) as usize * 4;
        let row_end = row_start + area.w as usize * 4;
        for px in pixels[row_start..row_end].chunks_exact_mut(4) {
            for ch in 0..3 {
                px[ch] = ((px[ch] as u32 * inv + bgr[ch] as u32 * alpha + 127) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::tools::ocr::output::Point;

    #[test]
    fn translation_job_rejects_old_revisions_sessions_retries_and_closed_capture() {
        let job = TranslationJob {
            session: 5,
            revision: 3,
            request: 2,
        };
        assert!(job.matches(Some(job), 5, 3));
        assert!(!job.matches(Some(job), 5, 4));
        assert!(!job.matches(Some(job), 6, 3));
        assert!(!job.matches(Some(TranslationJob { request: 3, ..job }), 5, 3));
        assert!(!job.matches(None, 5, 3));
    }

    #[test]
    fn translation_text_preserves_pair_order_for_each_view() {
        let text = TranslationText::new(
            vec!["first".into(), "second".into()],
            vec!["甲".into(), "乙".into()],
            "在线 · 火山翻译".into(),
        )
        .unwrap();
        assert_eq!(text.full(DisplayLayer::Original), "first\nsecond");
        assert_eq!(text.full(DisplayLayer::Translation), "甲\n乙");
        assert_eq!(text.full(DisplayLayer::Bilingual), "first\n甲\n\nsecond\n乙");
        assert_eq!(text.engine, "在线 · 火山翻译");
        assert!(TranslationText::new(vec!["first".into()], vec![], "离线英翻中".into()).is_none());
    }

    fn line(left: u32, top: u32, right: u32, bottom: u32, text: &str) -> OcrLine {
        OcrLine {
            quad: [
                Point { x: left, y: top },
                Point { x: right, y: top },
                Point {
                    x: right,
                    y: bottom,
                },
                Point { x: left, y: bottom },
            ],
            rect: Rect {
                left,
                top,
                right,
                bottom,
            },
            text: text.into(),
            score: Some(0.95),
        }
    }

    #[test]
    fn normalize_extents_maps_cumulative_widths_and_handles_surrogate_pairs() {
        // "A😀中" -> UTF-16 code units: A(1), 😀(2), 中(1)
        let ends = [1, 3, 4];
        let extents = [10, 22, 30, 50];
        let norm = normalize_extents(&extents, &ends);
        assert_eq!(norm.len(), 4);
        assert!((norm[0] - 0.0).abs() < 1e-6);
        assert!((norm[1] - 0.2).abs() < 1e-6);
        assert!((norm[2] - 0.6).abs() < 1e-6);
        assert!((norm[3] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn normalize_extents_falls_back_uniformly_when_total_width_invalid() {
        let norm = normalize_extents(&[0, 0, 0], &[1, 2, 3]);
        assert_eq!(norm.len(), 4);
        assert!((norm[1] - 1.0 / 3.0).abs() < 1e-6);
        assert!((norm[2] - 2.0 / 3.0).abs() < 1e-6);
        assert!((norm[3] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn mixed_cjk_ascii_punctuation_midpoint_lookup() {
        let text = "中a,文!OK";
        let norm = estimate_norm_x(text);
        let left = 100;
        let right = 300;
        assert_eq!(char_index_at_x(&norm, left, right, 90), 0);
        assert_eq!(char_index_at_x(&norm, left, right, 310), text.chars().count());
        // 每个字符的左半区映射到自身索引，右半区映射到下一边界。
        for i in 0..text.chars().count() {
            let x0 = left as f32 + norm[i] * (right - left) as f32;
            let x1 = left as f32 + norm[i + 1] * (right - left) as f32;
            let probe_left = (x0 + (x1 - x0) * 0.25).round() as i32;
            let probe_right = (x0 + (x1 - x0) * 0.75).round() as i32;
            assert_eq!(char_index_at_x(&norm, left, right, probe_left), i);
            assert_eq!(char_index_at_x(&norm, left, right, probe_right), i + 1);
        }
    }

    #[test]
    fn cross_line_selection_slices_strictly_on_utf8_boundaries() {
        let sel = Area {
            x: 0,
            y: 0,
            w: 400,
            h: 200,
        };
        let lines = vec![
            LiveLine {
                text: "第一行Hello".into(),
                raw_rect: Area {
                    x: 10,
                    y: 10,
                    w: 180,
                    h: 24,
                },
                visual_rect: Area {
                    x: 8,
                    y: 8,
                    w: 184,
                    h: 28,
                },
                char_offsets: utf8_char_offsets("第一行Hello"),
                norm_x: estimate_norm_x("第一行Hello"),
            },
            LiveLine {
                text: "😀第二行，end".into(),
                raw_rect: Area {
                    x: 10,
                    y: 44,
                    w: 200,
                    h: 24,
                },
                visual_rect: Area {
                    x: 8,
                    y: 42,
                    w: 204,
                    h: 28,
                },
                char_offsets: utf8_char_offsets("😀第二行，end"),
                norm_x: estimate_norm_x("😀第二行，end"),
            },
        ];
        // "行Hello\n😀第"
        let text = extract_selected_text(
            &lines,
            TextPos {
                line: 0,
                char_idx: 2,
            },
            TextPos {
                line: 1,
                char_idx: 2,
            },
        )
        .unwrap();
        assert_eq!(text, "行Hello\n😀第");
        // 反向拖拽通过 TextSelection::ordered 获得一致文本。
        let rev = TextSelection {
            anchor: TextPos {
                line: 1,
                char_idx: 2,
            },
            focus: TextPos {
                line: 0,
                char_idx: 2,
            },
        };
        let (s, e) = rev.ordered();
        assert_eq!(extract_selected_text(&lines, s, e).unwrap(), "行Hello\n😀第");
        assert!(sel.w > 0);
    }

    #[test]
    fn reading_order_handles_two_columns_with_spanning_header() {
        let lines = vec![
            line(20, 10, 500, 34, "通栏标题"),
            line(300, 50, 500, 72, "右栏1"),
            line(20, 82, 220, 104, "左栏2"),
            line(20, 50, 220, 72, "左栏1"),
            line(300, 82, 500, 104, "右栏2"),
            line(20, 130, 500, 152, "通栏页脚"),
        ];
        let order = sort_reading_order(&lines);
        let texts: Vec<_> = order.into_iter().map(|i| lines[i].text.as_str()).collect();
        assert_eq!(
            texts,
            ["通栏标题", "左栏1", "左栏2", "右栏1", "右栏2", "通栏页脚"]
        );
    }

    #[test]
    fn reading_order_keeps_same_row_segments_left_to_right() {
        let lines = vec![
            line(200, 12, 300, 32, "右侧"),
            line(20, 10, 120, 30, "左侧"),
            line(20, 50, 220, 70, "第二行"),
        ];
        let order = sort_reading_order(&lines);
        let texts: Vec<_> = order.into_iter().map(|i| lines[i].text.as_str()).collect();
        assert_eq!(texts, ["左侧", "右侧", "第二行"]);
    }

    #[test]
    fn dirty_rect_merges_old_and_new_selection_bounds() {
        let a = Area {
            x: 100,
            y: 50,
            w: 60,
            h: 24,
        };
        let b = Area {
            x: 120,
            y: 80,
            w: 90,
            h: 26,
        };
        let merged = merge_damage(Some(a), Some(b)).unwrap();
        assert_eq!((merged.x, merged.y, merged.w, merged.h), (100, 50, 110, 56));
        assert!(merge_damage(Some(a), None) == Some(a));
        assert!(merge_damage(None, Some(b)) == Some(b));
        assert!(merge_damage(None, None).is_none());
    }

    #[test]
    fn live_ocr_accepts_only_the_current_loading_job() {
        let loading = LiveTextState::Loading { session: 7, revision: 12 };
        assert!(loading.is_loading() && loading.matches_job(7, 12));
        assert!(!loading.matches_job(6, 12));
        assert!(!loading.matches_job(7, 11));
        assert!(LiveTextState::Idle.is_idle());
        assert!(!LiveTextState::Idle.matches_job(7, 12));
        assert!(!LiveTextState::Failed.matches_job(7, 12));
    }

    #[test]
    fn y_index_hits_lines_and_handles_degraded_output() {
        let sel = Area {
            x: 10,
            y: 20,
            w: 400,
            h: 200,
        };
        let output = OcrOutput {
            full_text: "A\nB".into(),
            lines: vec![
                line(10, 10, 100, 30, "Alpha"),
                line(10, 50, 100, 70, "Beta"),
            ],
            geometry_degraded: false,
        };
        let (full_text, lines, degraded, y_index, max_bottom) =
            LiveTextSession::build_core(sel, output, estimate_norm_x);
        assert!(!degraded);
        assert_eq!(lines.len(), 2);
        let session = LiveTextSession {
            session_id: 1,
            revision: 2,
            selection: sel,
            full_text,
            lines,
            geometry_degraded: degraded,
            png: vec![1, 2, 3],
            display_layer: DisplayLayer::Original,
            show_translation: false,
            translation: None,
            #[cfg(windows)]
            view: None,
            #[cfg(windows)]
            base: unsafe { Surface::new(sel.w, sel.h).unwrap() },
            selection_range: None,
            dragging: false,
            painted_bounds: None,
            y_index,
            max_bottom,
        };
        let mut state = LiveTextState::Ready(Box::new(session));
        assert!(state.is_ready());
        assert_eq!(state.session().unwrap().png, [1, 2, 3]);
        let session = state.session_mut().unwrap();
        assert!((session.session_id, session.revision) == (1, 2));
        assert!(session.selection == sel && !session.geometry_degraded);
        assert_eq!(session.full_text, "A\nB");
        assert_eq!(session.hit_line((40, 40)), Some(0));
        assert_eq!(session.hit_line((40, 80)), Some(1));
        assert_eq!(session.hit_line((300, 40)), None);
        // 间隙吸附到最近行（line 0 visual bottom=52，line 1 visual top=68，中点为 60）。
        assert_eq!(session.nearest_caret((40, 58)).unwrap().line, 0);
        assert_eq!(session.nearest_caret((40, 62)).unwrap().line, 1);
        session.selection_range = Some(TextSelection {
            anchor: TextPos { line: 0, char_idx: 0 },
            focus: TextPos { line: 0, char_idx: 1 },
        });
        assert_eq!(session.selected_text().as_deref(), Some("A"));
        assert!(session.damage_for_current().is_some());
        assert!(session.damage_for_current().is_none());
        assert!(session.extend_selection((200, 80)).is_some());
        assert!(session.extend_selection((201, 80)).is_none());
        session.selection_range.as_mut().unwrap().focus = TextPos { line: 1, char_idx: 2 };
        assert_eq!(session.highlight_rects().count(), 2);
        assert_eq!(session.selected_text().as_deref(), Some("Alpha\nBe"));
        assert!(session.clear_selection().is_some());
        assert_eq!(session.highlight_rects().count(), 0);
        assert!(session.selected_text().is_none());

        session.translation = TranslationText::new(
            vec!["Alpha".into(), "Beta".into()],
            vec!["甲".into(), "乙".into()],
            "在线 · 火山翻译".into(),
        );
        assert!(session.has_translation());
        session.selection_range = Some(TextSelection {
            anchor: TextPos { line: 0, char_idx: 0 },
            focus: TextPos { line: 0, char_idx: 2 },
        });
        session.reset_for_layer(DisplayLayer::Translation, true);
        assert!(session.show_translation);
        assert!(session.selected_text().is_none());
        assert_eq!(session.layer_text(), "甲\n乙");
        session.reset_for_layer(DisplayLayer::Bilingual, true);
        assert_eq!(session.layer_text(), "Alpha\n甲\n\nBeta\n乙");
        // 在翻译工具栏切回「原文」仍保留翻译模式工具条，便于原地再次切换。
        session.reset_for_layer(DisplayLayer::Original, true);
        assert!(session.show_translation);
        assert_eq!(session.layer_text(), "A\nB");

        let degraded_out = OcrOutput {
            full_text: "仅全文".into(),
            lines: Vec::new(),
            geometry_degraded: true,
        };
        let (full_text, lines, degraded, _, _) =
            LiveTextSession::build_core(sel, degraded_out, estimate_norm_x);
        assert!(degraded);
        assert_eq!(full_text, "仅全文");
        assert!(lines.is_empty());
    }
}
