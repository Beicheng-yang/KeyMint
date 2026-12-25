//! 录屏模块全部 Win32 原生浮窗：准备态选区与紧凑胶囊条、音频二级气泡、倒计时、1809 画外红框、迷你控制条与完成提示卡。
//! 作者：yangyang

use super::{
    prepare_damage::{
        clip, contains_area, expand, handle_rects, hovered_handle, intersect, intersects,
        resolve_prepare_cursor, window_shadow_bounds, PaintedSnapshot, PrepareCursor,
        HANDLE_POINTS,
    },
    session::{outer_frame_bands, place_outside_selection, Rect},
};
use crate::{
    app::{system, tray},
    core::{
        config::{
            Config, RecordAudio, RecordFormat, RecordQuality, RECORD_FPS_GIF, RECORD_FPS_MP4,
            effective_record_fps,
        },
        gfx::{Area, Surface},
        win::*,
    },
    stroke::{Stroke, Stroke::{Circle, Line}},
    tools::capture::{monitor_at, snapshot, Handle},
    ui::{
        controls::{
            blend_alpha, colorref, coverage, font, icon, px, shadow, shadow_in, shape, text,
            toggle, HINT, INK, SECONDARY, TEAL, TEAL_HOVER, TEAL_PRESSED, WHITE, WINDOW_SHADOW,
        },
        shell,
        theme::{inset, rgb},
    },
};
use std::{
    cell::RefCell,
    f32::consts::{FRAC_PI_4, PI, TAU},
    ffi::c_void,
    path::PathBuf,
    time::Instant,
};
use windows_sys::Win32::{
    Graphics::Gdi::{
        EnumDisplayMonitors, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    },
    UI::Controls::WM_MOUSELEAVE,
};

pub const NOTIFY_PREPARE_CANCEL: usize = 1;
pub const NOTIFY_PREPARE_START: usize = 2;
pub const NOTIFY_SWITCH_CAPTURE: usize = 3;
pub const NOTIFY_SESSION_DONE: usize = 6;
pub const NOTIFY_AUDIO_DEGRADED: usize = 7;

const PREPARE_CLASS: &str = "KeyMint.RecordPrepare";
const FRAME_CLASS: &str = "KeyMint.RecordFrame";
const COUNTDOWN_CLASS: &str = "KeyMint.RecordCountdown";
const MINIBAR_CLASS: &str = "KeyMint.RecordMiniBar";
const DONE_CLASS: &str = "KeyMint.RecordDone";

const RED: u32 = 0xFFDC3545;
const RED_SOFT: u32 = 0xFFFDECEE;
const AMBER: u32 = 0xFFE88B38;
const TINT_SOFT: u32 = 0xFFE3F4F0;
const BORDER_SUBTLE: u32 = 0x1A0F2B2A;
const DIVIDER: u32 = 0xFFD9E0E7;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioCaps {
    pub has_system: bool,
    pub has_mic: bool,
}

impl AudioCaps {
    pub fn any(self) -> bool {
        self.has_system || self.has_mic
    }
    pub fn supports(self, audio: RecordAudio) -> bool {
        match audio {
            RecordAudio::Off => true,
            RecordAudio::System => self.has_system,
            RecordAudio::Mic => self.has_mic,
            RecordAudio::Both => self.has_system && self.has_mic,
        }
    }
    pub fn normalize(self, audio: RecordAudio) -> RecordAudio {
        if self.supports(audio) {
            return audio;
        }
        match audio {
            RecordAudio::Both => {
                if self.has_system {
                    RecordAudio::System
                } else if self.has_mic {
                    RecordAudio::Mic
                } else {
                    RecordAudio::Off
                }
            }
            RecordAudio::System if self.has_mic => RecordAudio::Mic,
            RecordAudio::Mic if self.has_system => RecordAudio::System,
            _ => RecordAudio::Off,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PrepareResult {
    pub rect: Rect,
    pub format: RecordFormat,
    pub fps: u32,
    pub quality: RecordQuality,
    pub audio: RecordAudio,
    pub cursor_ripple: bool,
    pub countdown: u8,
}

#[derive(Clone, Copy, PartialEq)]
enum PrepBtn {
    Grip,
    SwitchCapture,
    Scope,
    Format,
    Fps,
    Quality,
    Audio,
    CursorRipple,
    Countdown,
    Cancel,
    Start,
    AudioSwitch,
    AudioChip(RecordAudio),
    BarBg,
    PopoverBg,
}

struct CursorSet {
    cross: HCURSOR,
    hand: HCURSOR,
    size_all: HCURSOR,
    size_ns: HCURSOR,
    size_we: HCURSOR,
    size_nwse: HCURSOR,
    size_nesw: HCURSOR,
}

impl CursorSet {
    unsafe fn load() -> Result<Self> {
        let load = |id: *const u16| -> Result<HCURSOR> {
            let cursor = LoadCursorW(null_mut(), id);
            if cursor.is_null() {
                return Err(format!("无法加载光标资源：{}", std::io::Error::last_os_error()));
            }
            Ok(cursor)
        };
        Ok(Self {
            cross: load(IDC_CROSS)?,
            hand: load(IDC_HAND)?,
            size_all: load(IDC_SIZEALL)?,
            size_ns: load(IDC_SIZENS)?,
            size_we: load(IDC_SIZEWE)?,
            size_nwse: load(IDC_SIZENWSE)?,
            size_nesw: load(IDC_SIZENESW)?,
        })
    }

    fn get(&self, kind: PrepareCursor) -> HCURSOR {
        match kind {
            PrepareCursor::Cross => self.cross,
            PrepareCursor::Hand => self.hand,
            PrepareCursor::SizeAll => self.size_all,
            PrepareCursor::SizeNs => self.size_ns,
            PrepareCursor::SizeWe => self.size_we,
            PrepareCursor::SizeNwse => self.size_nwse,
            PrepareCursor::SizeNesw => self.size_nesw,
        }
    }
}

fn cursor_from_id(id: *const u16) -> PrepareCursor {
    if id == IDC_SIZENS {
        PrepareCursor::SizeNs
    } else if id == IDC_SIZEWE {
        PrepareCursor::SizeWe
    } else if id == IDC_SIZENWSE {
        PrepareCursor::SizeNwse
    } else if id == IDC_SIZENESW {
        PrepareCursor::SizeNesw
    } else if id == IDC_SIZEALL {
        PrepareCursor::SizeAll
    } else if id == IDC_HAND {
        PrepareCursor::Hand
    } else {
        PrepareCursor::Cross
    }
}

struct PrepareState {
    tray: HWND,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
    original: Surface,
    shade: Surface,
    frame: Surface,
    font_ui: HFONT,
    font_bold: HFONT,
    cursors: CursorSet,
    windows: Vec<Area>,
    monitors: Vec<Rect>,
    monitor: Area,
    scale: f64,
    dpi: u32,
    pointer: (i32, i32),
    pointer_monitor: Area,
    start: Option<(i32, i32)>,
    selection: Option<Area>,
    saved_selection: Option<Area>,
    hover: Option<Area>,
    dragging: bool,
    adjustment: Option<(Area, (i32, i32), Option<Handle>)>,
    fullscreen_scope: bool,
    format: RecordFormat,
    fps: u32,
    quality: RecordQuality,
    audio: RecordAudio,
    last_audio: RecordAudio,
    audio_caps: AudioCaps,
    cursor_ripple: bool,
    countdown: u8,
    audio_popover: bool,
    bar_pos: Option<(i32, i32)>,
    bar_drag: Option<((i32, i32), (i32, i32))>,
    hover_btn: Option<PrepBtn>,
    hover_handle: Option<usize>,
    down_btn: Option<PrepBtn>,
    painted: Option<PaintedSnapshot>,
}

impl Drop for PrepareState {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font_ui);
            DeleteObject(self.font_bold);
        }
    }
}

struct CapsuleLayout {
    bar: Area,
    items: Vec<(PrepBtn, Area)>,
    dividers: Vec<Area>,
    popover: Option<(Area, i32, bool)>,
    pop_items: Vec<(PrepBtn, Area)>,
    pop_divider: Option<Area>,
}

impl PrepareState {
    fn u(&self, n: i32) -> i32 {
        (f64::from(n) * self.scale).round() as i32
    }

    unsafe fn monitor_for(&self, raw_pt: POINT, raw_p: (i32, i32), clamped: (i32, i32)) -> Area {
        // 指针仍落在当前显示器内时直接复用缓存，避免 1000Hz+ 移动每帧查询显示器。
        if raw_p == clamped && self.pointer_monitor.contains(clamped) {
            self.pointer_monitor
        } else {
            monitor_at(raw_pt, self.vx, self.vy, self.vw, self.vh)
        }
    }

    fn cursor_at(&self, pointer: (i32, i32)) -> PrepareCursor {
        if self.bar_drag.is_some() || self.adjustment.is_some() || self.start.is_some() {
            return resolve_prepare_cursor(
                self.bar_drag.is_some(),
                self.adjustment.is_some(),
                self.adjustment
                    .and_then(|(_, _, h)| h.map(|h| cursor_from_id(h.cursor()))),
                self.start.is_some(),
                false,
                false,
                None,
            );
        }
        let btn = self
            .selection
            .filter(|_| !self.dragging)
            .and_then(|a| self.hit(a, pointer));
        let hover_resize = self
            .selection
            .filter(|_| !self.dragging && btn.is_none())
            .and_then(|a| Handle::hit(a, pointer, self.scale))
            .map(|h| cursor_from_id(h.cursor()));
        resolve_prepare_cursor(
            false,
            false,
            None,
            false,
            btn == Some(PrepBtn::Grip),
            btn.is_some(),
            hover_resize,
        )
    }

    unsafe fn apply_cursor(&self, kind: PrepareCursor) {
        SetCursor(self.cursors.get(kind));
    }

    fn effective_audio(&self) -> RecordAudio {
        if self.format == RecordFormat::Gif || !self.audio_caps.any() {
            RecordAudio::Off
        } else {
            self.audio_caps.normalize(self.audio)
        }
    }

    fn capsule(&self, sel: Area) -> CapsuleLayout {
        let m = self.monitor;
        let pad_l = self.u(8);
        let pad_r = self.u(10);
        let h = self.u(46);
        let btn_h = self.u(32);
        let btn_y_off = (h - btn_h) / 2;
        let sep_h = self.u(20);
        let gap = self.u(4);
        let sep_gap = self.u(5);

        let specs: &[(PrepBtn, i32)] = &[
            (PrepBtn::Grip, self.u(18)),
            (PrepBtn::SwitchCapture, self.u(32)),
            (PrepBtn::Scope, self.u(32)),
            (PrepBtn::Format, self.u(46)),
            (PrepBtn::Fps, self.u(46)),
            (PrepBtn::Quality, self.u(46)),
            (PrepBtn::Audio, self.u(32)),
            (PrepBtn::CursorRipple, self.u(32)),
            (PrepBtn::Countdown, self.u(46)),
            (PrepBtn::Cancel, self.u(32)),
            (PrepBtn::Start, self.u(32)),
        ];
        let sep_after = [2usize, 5, 8];
        let mut total_w = pad_l + pad_r;
        for (idx, (_, bw)) in specs.iter().enumerate() {
            total_w += *bw;
            if idx + 1 < specs.len() {
                total_w += if sep_after.contains(&idx) {
                    2 * sep_gap + 1
                } else {
                    gap
                };
            }
        }

        let (bx, by) = if let Some((cx, cy)) = self.bar_pos {
            (
                cx.clamp(m.x, (m.x + m.w - total_w).max(m.x)),
                cy.clamp(m.y, (m.y + m.h - h).max(m.y)),
            )
        } else {
            let x = (sel.x + (sel.w - total_w) / 2).clamp(m.x, (m.x + m.w - total_w).max(m.x));
            let sgap = self.u(12);
            let y = if sel.y + sel.h + sgap + h <= m.y + m.h {
                sel.y + sel.h + sgap
            } else if sel.y - sgap - h >= m.y {
                sel.y - sgap - h
            } else {
                (sel.y + sel.h - h - sgap).clamp(m.y, (m.y + m.h - h).max(m.y))
            };
            (x, y)
        };

        let bar = Area {
            x: bx,
            y: by,
            w: total_w,
            h,
        };
        let mut items = Vec::with_capacity(16);
        let mut dividers = Vec::with_capacity(3);
        let mut cx = bx + pad_l;
        let mut audio_center_x = bx + total_w / 2;
        for (idx, &(btn, bw)) in specs.iter().enumerate() {
            let rect = Area {
                x: cx,
                y: by + btn_y_off,
                w: bw,
                h: btn_h,
            };
            if btn == PrepBtn::Audio {
                audio_center_x = rect.x + rect.w / 2;
            }
            items.push((btn, rect));
            cx += bw;
            if idx + 1 < specs.len() {
                if sep_after.contains(&idx) {
                    cx += sep_gap;
                    dividers.push(Area {
                        x: cx,
                        y: by + (h - sep_h) / 2,
                        w: 1,
                        h: sep_h,
                    });
                    cx += 1 + sep_gap;
                } else {
                    cx += gap;
                }
            }
        }

        let mut popover = None;
        let mut pop_items = Vec::new();
        let mut pop_divider = None;
        if self.audio_popover && self.format == RecordFormat::Mp4 {
            let pw = self.u(276);
            let ph = self.u(42);
            let arrow = self.u(6);
            let pgap = self.u(10);
            let px = (audio_center_x - pw / 2).clamp(m.x, (m.x + m.w - pw).max(m.x));
            let below = by + h + pgap + ph <= m.y + m.h;
            let py = if below {
                by + h + pgap
            } else {
                by - pgap - ph
            };
            let arrow_x = audio_center_x.clamp(px + self.u(18), px + pw - self.u(18));
            let _ = arrow;
            let parea = Area {
                x: px,
                y: py,
                w: pw,
                h: ph,
            };
            popover = Some((parea, arrow_x, below));
            let sw_x = px + self.u(42);
            let sw_w = self.u(34);
            let sw_h = self.u(18);
            pop_items.push((
                PrepBtn::AudioSwitch,
                Area {
                    x: sw_x,
                    y: py + (ph - sw_h) / 2,
                    w: sw_w,
                    h: sw_h,
                },
            ));
            let div_x = sw_x + sw_w + self.u(8);
            pop_divider = Some(Area {
                x: div_x,
                y: py + self.u(12),
                w: 1,
                h: self.u(18),
            });
            let mut chip_x = div_x + 1 + self.u(8);
            let chip_h = self.u(26);
            let chip_y = py + (ph - chip_h) / 2;
            for (kind, cw) in [
                (RecordAudio::System, self.u(48)),
                (RecordAudio::Mic, self.u(60)),
                (RecordAudio::Both, self.u(48)),
            ] {
                pop_items.push((
                    PrepBtn::AudioChip(kind),
                    Area {
                        x: chip_x,
                        y: chip_y,
                        w: cw,
                        h: chip_h,
                    },
                ));
                chip_x += cw + self.u(6);
            }
        }

        CapsuleLayout {
            bar,
            items,
            dividers,
            popover,
            pop_items,
            pop_divider,
        }
    }

    fn hit(&self, sel: Area, p: (i32, i32)) -> Option<PrepBtn> {
        let lay = self.capsule(sel);
        if let Some((pop, _, _)) = lay.popover {
            if let Some((btn, _)) = lay.pop_items.iter().find(|(_, r)| r.contains(p)) {
                return Some(*btn);
            }
            if pop.contains(p) {
                return Some(PrepBtn::PopoverBg);
            }
        }
        if let Some((btn, _)) = lay.items.iter().find(|(_, r)| r.contains(p)) {
            return Some(*btn);
        }
        if lay.bar.contains(p) {
            return Some(PrepBtn::BarBg);
        }
        None
    }

    fn size_badge_rect(&self, a: Area) -> Area {
        let m = self.monitor;
        let bw = self.u(156);
        let bh = self.u(24);
        let bx = a.x.clamp(m.x, (m.x + m.w - bw).max(m.x));
        let by = if a.y - self.u(30) >= m.y {
            a.y - self.u(30)
        } else {
            (a.y + self.u(6)).clamp(m.y, (m.y + m.h - bh).max(m.y))
        };
        Area {
            x: bx,
            y: by,
            w: bw,
            h: bh,
        }
    }

    fn show_fullscreen_hint(&self, a: Area) -> bool {
        let abs = Rect {
            x: a.x + self.vx,
            y: a.y + self.vy,
            w: a.w,
            h: a.h,
        };
        place_outside_selection(abs, (self.u(244), self.u(40)), &self.monitors, 6).is_none()
    }

    fn fullscreen_hint_rect(&self) -> Area {
        let m = self.monitor;
        let hw = self.u(390);
        let hh = self.u(28);
        Area {
            x: m.x + (m.w - hw) / 2,
            y: m.y + self.u(14),
            w: hw,
            h: hh,
        }
    }

    fn idle_bar_rect(&self) -> Area {
        let m = self.monitor;
        Area {
            x: m.x + (m.w - self.u(360)) / 2,
            y: m.y + self.u(30),
            w: self.u(360),
            h: self.u(42),
        }
    }

    fn popover_bounds(&self, pop: Area) -> Area {
        let shadow_box = window_shadow_bounds(pop, self.dpi);
        let arrow_pad = self.u(6) + 2;
        let arrow_box = expand(pop, arrow_pad);
        let x = shadow_box.x.min(arrow_box.x);
        let y = shadow_box.y.min(arrow_box.y);
        let right = (shadow_box.x + shadow_box.w).max(arrow_box.x + arrow_box.w);
        let bottom = (shadow_box.y + shadow_box.h).max(arrow_box.y + arrow_box.h);
        Area {
            x,
            y,
            w: right - x,
            h: bottom - y,
        }
    }

    fn tooltip_for(&self, lay: &CapsuleLayout) -> Option<(Area, String)> {
        let btn = self.hover_btn?;
        let (_, br) = lay.items.iter().find(|(b, _)| *b == btn)?;
        let tip = self.tooltip(btn)?;
        Some((self.tooltip_rect(lay.bar, *br, &tip, lay.popover.is_some()), tip))
    }

    fn tooltip_rect(&self, bar: Area, btn_rect: Area, tip: &str, pop_below: bool) -> Area {
        let m = self.monitor;
        let tw = self.u((tip.chars().count() as i32 * 12 + 20).clamp(64, 240));
        let th = self.u(26);
        let tx = (btn_rect.x + (btn_rect.w - tw) / 2).clamp(m.x, (m.x + m.w - tw).max(m.x));
        let gap = self.u(8);
        let ty = if bar.y - gap - th >= m.y && (pop_below || bar.y + bar.h + gap + th > m.y + m.h) {
            bar.y - gap - th
        } else {
            (bar.y + bar.h + gap).clamp(m.y, (m.y + m.h - th).max(m.y))
        };
        Area {
            x: tx,
            y: ty,
            w: tw,
            h: th,
        }
    }

    fn snapshot(&self) -> PaintedSnapshot {
        let active = self.selection.or(self.hover);
        let show_handles =
            self.selection.is_some() && (!self.dragging || self.adjustment.is_some());
        let handles = active
            .filter(|_| show_handles)
            .map_or([Area::default(); 8], |a| handle_rects(a, self.scale));
        let badge = active.map(|a| window_shadow_bounds(self.size_badge_rect(a), self.dpi));
        let (capsule, popover, tooltip, hover_btn_rect, fullscreen_hint) =
            if !self.dragging && self.selection.is_some() {
                let a = self.selection.unwrap();
                let lay = self.capsule(a);
                let hover_btn_rect = self.hover_btn.and_then(|btn| {
                    lay.items
                        .iter()
                        .chain(lay.pop_items.iter())
                        .find(|(b, _)| *b == btn)
                        .map(|(_, r)| *r)
                });
                let popover = lay.popover.map(|(p, _, _)| self.popover_bounds(p));
                let tooltip = self.tooltip_for(&lay).map(|(r, _)| expand(r, 1));
                let hint = self
                    .show_fullscreen_hint(a)
                    .then(|| window_shadow_bounds(self.fullscreen_hint_rect(), self.dpi));
                (
                    Some(window_shadow_bounds(lay.bar, self.dpi)),
                    popover,
                    tooltip,
                    hover_btn_rect,
                    hint,
                )
            } else {
                (None, None, None, None, None)
            };
        let idle_bar = (active.is_none() && self.start.is_none())
            .then(|| window_shadow_bounds(self.idle_bar_rect(), self.dpi));
        PaintedSnapshot {
            active,
            show_handles,
            handles,
            hover_btn_rect,
            hover_handle: self.hover_handle.filter(|_| show_handles),
            badge,
            capsule,
            popover,
            tooltip,
            fullscreen_hint,
            idle_bar,
        }
    }

    unsafe fn invalidate_rects(&self, hwnd: HWND, rects: &[Area]) {
        for &r in rects {
            if let Some(a) = clip(r, self.vw, self.vh) {
                let rc = RECT {
                    left: a.x,
                    top: a.y,
                    right: a.x + a.w,
                    bottom: a.y + a.h,
                };
                InvalidateRect(hwnd, &rc, 0);
            }
        }
    }

    unsafe fn invalidate_all(&mut self, hwnd: HWND) {
        self.painted = None;
        InvalidateRect(hwnd, null(), 0);
    }

    unsafe fn invalidate_scene_diff(&mut self, hwnd: HWND) {
        let Some(prev) = self.painted.as_ref() else {
            self.invalidate_all(hwnd);
            return;
        };
        let next = self.snapshot();
        let rects = prev.scene_damage(&next);
        self.invalidate_rects(hwnd, &rects);
    }

    unsafe fn invalidate_capsule_diff(&mut self, hwnd: HWND) {
        let Some(prev) = self.painted.as_ref() else {
            self.invalidate_all(hwnd);
            return;
        };
        let next = self.snapshot();
        let rects = prev.capsule_damage(&next);
        self.invalidate_rects(hwnd, &rects);
    }

    unsafe fn invalidate_hover_diff(&mut self, hwnd: HWND) {
        let Some(prev) = self.painted.as_ref() else {
            self.invalidate_all(hwnd);
            return;
        };
        let (next_btn_rect, next_tooltip) = if !self.dragging && self.selection.is_some() {
            let lay = self.capsule(self.selection.unwrap());
            let btn_rect = self.hover_btn.and_then(|btn| {
                lay.items
                    .iter()
                    .chain(lay.pop_items.iter())
                    .find(|(b, _)| *b == btn)
                    .map(|(_, r)| *r)
            });
            let tip = self.tooltip_for(&lay).map(|(r, _)| expand(r, 1));
            (btn_rect, tip)
        } else {
            (None, None)
        };
        let show_handles =
            self.selection.is_some() && (!self.dragging || self.adjustment.is_some());
        let active_handles = self
            .selection
            .filter(|_| show_handles)
            .map_or([Area::default(); 8], |a| handle_rects(a, self.scale));
        let rects = prev.hover_damage(
            next_btn_rect,
            next_tooltip,
            self.hover_handle.filter(|_| show_handles),
            &active_handles,
        );
        self.invalidate_rects(hwnd, &rects);
    }

    unsafe fn draw_card_shadow(&self, r: Area, radius: i32, dirty: Area) {
        // 卡片本体不透明，脏矩形完全落在内部圆角安全区时无需重算高斯模糊阴影。
        if !contains_area(inset(r, radius), dirty) {
            shadow_in(&self.frame, r, radius, self.dpi, &WINDOW_SHADOW, Some(dirty));
        }
    }

    unsafe fn paint(&mut self, hwnd: HWND) {
        let mut ps: PAINTSTRUCT = zeroed();
        let target = BeginPaint(hwnd, &mut ps);
        let r = ps.rcPaint;
        let Some(dirty) = clip(
            Area {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            },
            self.frame.w,
            self.frame.h,
        ) else {
            EndPaint(hwnd, &ps);
            return;
        };
        let dc = self.frame.dc;
        let saved = SaveDC(dc);
        IntersectClipRect(dc, dirty.x, dirty.y, dirty.x + dirty.w, dirty.y + dirty.h);
        BitBlt(
            dc,
            dirty.x,
            dirty.y,
            dirty.w,
            dirty.h,
            self.shade.dc,
            dirty.x,
            dirty.y,
            SRCCOPY,
        );
        SetBkMode(dc, TRANSPARENT as _);

        if let Some(a) = self.selection.or(self.hover) {
            if let Some(inner) = intersect(a, dirty) {
                BitBlt(
                    dc,
                    inner.x,
                    inner.y,
                    inner.w,
                    inner.h,
                    self.original.dc,
                    inner.x,
                    inner.y,
                    SRCCOPY,
                );
            }
            self.draw_selection(a, dirty);
            let badge = self.size_badge_rect(a);
            if intersects(window_shadow_bounds(badge, self.dpi), dirty) {
                self.draw_size_badge(a, badge, dirty);
            }
            if !self.dragging && self.selection.is_some() {
                self.draw_capsule(a, dirty);
                if self.show_fullscreen_hint(a) {
                    let hint_r = self.fullscreen_hint_rect();
                    if intersects(window_shadow_bounds(hint_r, self.dpi), dirty) {
                        self.draw_card_shadow(hint_r, hint_r.h / 2, dirty);
                        if intersects(expand(hint_r, 1), dirty) {
                            shape(&self.frame, hint_r, hint_r.h / 2, 0xEB14201E, 0, self.dpi);
                            text(
                                &self.frame,
                                hint_r,
                                "全屏将自动隐藏边框与控制条 · 可按 Ctrl+Shift+F9 或托盘停止",
                                WHITE,
                                11,
                                false,
                                true,
                                self.dpi,
                            );
                        }
                    }
                }
            }
        } else if self.start.is_none() {
            let bar = self.idle_bar_rect();
            if intersects(window_shadow_bounds(bar, self.dpi), dirty) {
                self.draw_card_shadow(bar, self.u(21), dirty);
                if intersects(expand(bar, 1), dirty) {
                    shape(&self.frame, bar, self.u(21), WHITE, BORDER_SUBTLE, self.dpi);
                    text(
                        &self.frame,
                        bar,
                        "单击选中窗口 · 拖动框选录屏区域 · Esc 取消",
                        INK,
                        12,
                        false,
                        true,
                        self.dpi,
                    );
                }
            }
        }

        RestoreDC(dc, saved);
        self.painted = Some(self.snapshot());
        BitBlt(
            target,
            dirty.x,
            dirty.y,
            dirty.w,
            dirty.h,
            dc,
            dirty.x,
            dirty.y,
            SRCCOPY,
        );
        EndPaint(hwnd, &ps);
    }

    unsafe fn draw_selection(&self, a: Area, dirty: Area) {
        if !intersects(expand(a, 2), dirty) {
            return;
        }
        GdiFlush();
        // 外侧 1px 半透白对比边 + 内描边 1px 云母青 #2A8C85
        let outer = inset(a, -1);
        if outer.w > 0 && outer.h > 0 {
            let rc = RECT {
                left: outer.x,
                top: outer.y,
                right: outer.x + outer.w,
                bottom: outer.y + outer.h,
            };
            SetDCBrushColor(self.frame.dc, rgb(245, 248, 247));
            FrameRect(self.frame.dc, &rc, GetStockObject(DC_BRUSH));
        }
        if a.w > 0 && a.h > 0 {
            let rc = RECT {
                left: a.x,
                top: a.y,
                right: a.x + a.w,
                bottom: a.y + a.h,
            };
            SetDCBrushColor(self.frame.dc, colorref(TEAL));
            FrameRect(self.frame.dc, &rc, GetStockObject(DC_BRUSH));
        }
        if self.selection.is_some() && (!self.dragging || self.adjustment.is_some()) {
            let rects = handle_rects(a, self.scale);
            for (idx, (&(hx, hy), &r)) in HANDLE_POINTS.iter().zip(rects.iter()).enumerate() {
                if !intersects(expand(r, 1), dirty) {
                    continue;
                }
                let radius = r.w.min(r.h) / 2;
                let border = if self.adjustment.is_some() {
                    TEAL_PRESSED
                } else if self.hover_handle == Some(idx) {
                    TEAL_HOVER
                } else {
                    TEAL
                };
                shape(&self.frame, r, radius, WHITE, border, self.dpi);
                if hx != 0 && hy != 0 {
                    let dot = self.u(2).max(2);
                    shape(
                        &self.frame,
                        Area {
                            x: r.x + (r.w - dot) / 2,
                            y: r.y + (r.h - dot) / 2,
                            w: dot,
                            h: dot,
                        },
                        0,
                        TEAL,
                        0,
                        self.dpi,
                    );
                }
            }
        }
    }

    unsafe fn draw_size_badge(&self, a: Area, badge: Area, dirty: Area) {
        let tag = if self.fullscreen_scope {
            "全屏"
        } else {
            "区域录屏"
        };
        let dim = format!("{} × {}", a.w & !1, a.h & !1);
        let Area {
            x: bx,
            y: by,
            w: _,
            h: bh,
        } = badge;
        self.draw_card_shadow(badge, self.u(6), dirty);
        if !intersects(expand(badge, 1), dirty) {
            return;
        }
        shape(&self.frame, badge, self.u(6), WHITE, BORDER_SUBTLE, self.dpi);
        text(
            &self.frame,
            Area {
                x: bx + self.u(8),
                y: by,
                w: self.u(84),
                h: bh,
            },
            &dim,
            INK,
            11,
            true,
            false,
            self.dpi,
        );
        let pill = Area {
            x: bx + self.u(94),
            y: by + self.u(3),
            w: self.u(54),
            h: bh - self.u(6),
        };
        shape(&self.frame, pill, self.u(9), TINT_SOFT, 0, self.dpi);
        text(&self.frame, pill, tag, TEAL, 10, true, true, self.dpi);
    }

    unsafe fn draw_capsule(&self, sel: Area, dirty: Area) {
        let lay = self.capsule(sel);
        let radius = lay.bar.h / 2;
        let audio = self.effective_audio();
        let bar_face = intersects(expand(lay.bar, 1), dirty);
        if intersects(window_shadow_bounds(lay.bar, self.dpi), dirty) {
            self.draw_card_shadow(lay.bar, radius, dirty);
        }
        if bar_face {
            shape(
                &self.frame,
                lay.bar,
                radius,
                WHITE,
                BORDER_SUBTLE,
                self.dpi,
            );
            for d in &lay.dividers {
                shape(&self.frame, *d, 0, DIVIDER, 0, self.dpi);
            }

            let gif = self.format == RecordFormat::Gif;

            for &(btn, r) in &lay.items {
                let hover = self.hover_btn == Some(btn);
                let disabled = btn == PrepBtn::Audio && (gif || !self.audio_caps.any());
                let active = match btn {
                    PrepBtn::Scope => self.fullscreen_scope,
                    PrepBtn::Format => true,
                    PrepBtn::Audio => !disabled && audio != RecordAudio::Off,
                    PrepBtn::CursorRipple => self.cursor_ripple,
                    PrepBtn::Countdown => self.countdown > 0,
                    _ => false,
                };
            match btn {
                PrepBtn::Grip => {
                    for ry in [-5, 0, 5] {
                        for rx in [-2, 2] {
                            let dot = self.u(2).max(2);
                            shape(
                                &self.frame,
                                Area {
                                    x: r.x + r.w / 2 + self.u(rx) - dot / 2,
                                    y: r.y + r.h / 2 + self.u(ry) - dot / 2,
                                    w: dot,
                                    h: dot,
                                },
                                dot / 2,
                                0xFF9AA8A5,
                                0,
                                self.dpi,
                            );
                        }
                    }
                }
                PrepBtn::Start => {
                    let fill = if hover { TEAL } else { TINT_SOFT };
                    let fg = if hover { WHITE } else { TEAL };
                    shape(&self.frame, r, r.h / 2, fill, TEAL, self.dpi);
                    draw_play_triangle(&self.frame, r, self.dpi, fg);
                }
                PrepBtn::Cancel => {
                    if hover {
                        shape(&self.frame, r, self.u(9), RED_SOFT, 0, self.dpi);
                    }
                    let fg = if hover { RED } else { SECONDARY };
                    icon(
                        &self.frame,
                        r,
                        self.dpi,
                        &[
                            Line((-4.5, -4.5), (4.5, 4.5)),
                            Line((-4.5, 4.5), (4.5, -4.5)),
                        ],
                        fg,
                    );
                }
                PrepBtn::Format | PrepBtn::Quality => {
                    let bg = if active {
                        TINT_SOFT
                    } else if hover {
                        0xFFF5F8F7
                    } else {
                        0
                    };
                    let fg = if active { TEAL } else { INK };
                    if bg != 0 {
                        shape(&self.frame, r, self.u(9), bg, 0, self.dpi);
                    }
                    let box_r = Area {
                        x: r.x + self.u(5),
                        y: r.y + self.u(6),
                        w: r.w - self.u(10),
                        h: r.h - self.u(12),
                    };
                    shape(&self.frame, box_r, self.u(4), 0, fg, self.dpi);
                    let label = if btn == PrepBtn::Format {
                        self.format.label()
                    } else {
                        self.quality.label()
                    };
                    text(&self.frame, r, label, fg, 10, true, true, self.dpi);
                }
                PrepBtn::Fps => {
                    if hover {
                        shape(&self.frame, r, self.u(9), 0xFFF5F8F7, 0, self.dpi);
                    }
                    icon(
                        &self.frame,
                        Area {
                            x: r.x + self.u(4),
                            y: r.y,
                            w: self.u(16),
                            h: r.h,
                        },
                        self.dpi,
                        &[
                            Stroke::Arc((0., 0.5), 5.2, PI - FRAC_PI_4, TAU + FRAC_PI_4),
                            Line((0., 0.5), (3., -2.5)),
                        ],
                        INK,
                    );
                    text(
                        &self.frame,
                        Area {
                            x: r.x + self.u(19),
                            y: r.y,
                            w: self.u(23),
                            h: r.h,
                        },
                        &self.fps.to_string(),
                        INK,
                        11,
                        true,
                        true,
                        self.dpi,
                    );
                }
                PrepBtn::Countdown => {
                    let bg = if active {
                        TINT_SOFT
                    } else if hover {
                        0xFFF5F8F7
                    } else {
                        0
                    };
                    if bg != 0 {
                        shape(&self.frame, r, self.u(9), bg, 0, self.dpi);
                    }
                    let fg = if active { TEAL } else { INK };
                    icon(
                        &self.frame,
                        Area {
                            x: r.x + self.u(3),
                            y: r.y,
                            w: self.u(18),
                            h: r.h,
                        },
                        self.dpi,
                        &[
                            Line((-2., -6.5), (2., -6.5)),
                            Line((0., -6.5), (0., -4.3)),
                            Circle((0., 0.5), 4.8),
                            Line((0., -2.), (0., 0.5)),
                            Line((0., 0.5), (2.1, 1.8)),
                        ],
                        fg,
                    );
                    let badge = if self.countdown == 0 {
                        "关".into()
                    } else {
                        format!("{}s", self.countdown)
                    };
                    text(
                        &self.frame,
                        Area {
                            x: r.x + self.u(21),
                            y: r.y,
                            w: self.u(22),
                            h: r.h,
                        },
                        &badge,
                        fg,
                        10,
                        true,
                        true,
                        self.dpi,
                    );
                }
                PrepBtn::SwitchCapture | PrepBtn::Scope | PrepBtn::Audio | PrepBtn::CursorRipple => {
                    let bg = if disabled {
                        0
                    } else if active {
                        TINT_SOFT
                    } else if hover {
                        0xFFF5F8F7
                    } else {
                        0
                    };
                    if bg != 0 {
                        shape(&self.frame, r, self.u(9), bg, 0, self.dpi);
                    }
                    let fg = if btn == PrepBtn::Audio && !self.audio_caps.any() {
                        0x66DC3545
                    } else if disabled {
                        0xFF9AA8A5
                    } else if active {
                        TEAL
                    } else {
                        INK
                    };
                    let strokes: &[Stroke] = match btn {
                        PrepBtn::SwitchCapture => &[
                            Line((-4., -6.), (-4., 4.)),
                            Line((-4., 4.), (6., 4.)),
                            Line((4., 6.), (4., -4.)),
                            Line((4., -4.), (-6., -4.)),
                        ],
                        PrepBtn::Scope => &[
                            Line((-6., -2.5), (-6., -6.)),
                            Line((-6., -6.), (-2.5, -6.)),
                            Line((2.5, -6.), (6., -6.)),
                            Line((6., -6.), (6., -2.5)),
                            Line((6., 2.5), (6., 6.)),
                            Line((6., 6.), (2.5, 6.)),
                            Line((-2.5, 6.), (-6., 6.)),
                            Line((-6., 6.), (-6., 2.5)),
                        ],
                        PrepBtn::Audio => &[
                            Stroke::Arc((0., 0.5), 6., PI, TAU),
                            Line((-6., 0.5), (-6., 5.)),
                            Line((-6., 5.), (-4., 5.)),
                            Line((-4., 5.), (-4., 1.)),
                            Line((-4., 1.), (-6., 1.)),
                            Line((6., 0.5), (6., 5.)),
                            Line((6., 5.), (4., 5.)),
                            Line((4., 5.), (4., 1.)),
                            Line((4., 1.), (6., 1.)),
                            Line((0., -1.), (0., 1.5)),
                            Stroke::Arc((0., 1.5), 1.6, 0., PI),
                            Line((0., 3.1), (0., 5.)),
                        ],
                        PrepBtn::CursorRipple => &[
                            Line((-4., -6.), (-4., 5.)),
                            Line((-4., 5.), (-1., 2.)),
                            Line((-1., 2.), (2., 6.)),
                            Line((2., 6.), (4., 5.)),
                            Line((4., 5.), (1., 1.)),
                            Line((1., 1.), (5., 1.)),
                            Line((5., 1.), (-4., -6.)),
                        ],
                        _ => &[],
                    };
                    icon(&self.frame, r, self.dpi, strokes, fg);
                }
                _ => {}
            }
            }
        }

        // 二级音频气泡（含 6px 指向三角）
        if let Some((pop, arrow_x, below)) = lay.popover {
            if intersects(self.popover_bounds(pop), dirty) {
                let pr = pop.h / 2;
                self.draw_card_shadow(pop, pr, dirty);
                if intersects(expand(pop, self.u(6) + 2), dirty) {
                    shape(&self.frame, pop, pr, WHITE, BORDER_SUBTLE, self.dpi);
                    draw_popover_arrow(&self.frame, pop, arrow_x, below, self.u(6), self.dpi);

                    if let Some(div) = lay.pop_divider {
                        shape(&self.frame, div, 0, DIVIDER, 0, self.dpi);
                    }
                    text(
                        &self.frame,
                        Area {
                            x: pop.x + self.u(12),
                            y: pop.y,
                            w: self.u(30),
                            h: pop.h,
                        },
                        "开启",
                        INK,
                        12,
                        true,
                        false,
                        self.dpi,
                    );
                    for &(btn, r) in &lay.pop_items {
                        match btn {
                            PrepBtn::AudioSwitch => {
                                let on = audio != RecordAudio::Off;
                                toggle(
                                    &self.frame,
                                    r,
                                    f32::from(on),
                                    self.hover_btn == Some(btn),
                                    self.dpi,
                                );
                            }
                            PrepBtn::AudioChip(kind) => {
                                let supported = self.audio_caps.supports(kind);
                                let selected = audio == kind;
                                let hover = self.hover_btn == Some(btn) && supported;
                                let (bg, border, fg) = if !supported {
                                    (0xFFF5F8F7, 0, HINT)
                                } else if selected {
                                    (TEAL, TEAL, WHITE)
                                } else if hover {
                                    (TINT_SOFT, TEAL, TEAL)
                                } else {
                                    (0xFFF1F5F4, 0, SECONDARY)
                                };
                                shape(&self.frame, r, r.h / 2, bg, border, self.dpi);
                                let label = match kind {
                                    RecordAudio::System => "系统",
                                    RecordAudio::Mic => "麦克风",
                                    RecordAudio::Both => "全录",
                                    RecordAudio::Off => "",
                                };
                                text(&self.frame, r, label, fg, 11, true, true, self.dpi);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        // Hover 提示条
        if let Some((tip_rect, tip)) = self.tooltip_for(&lay) {
            if intersects(expand(tip_rect, 1), dirty) || (bar_face && intersects(tip_rect, lay.bar))
            {
                shape(&self.frame, tip_rect, self.u(6), 0xEB14201E, 0, self.dpi);
                text(&self.frame, tip_rect, &tip, WHITE, 11, false, true, self.dpi);
            }
        }
    }

    fn tooltip(&self, btn: PrepBtn) -> Option<String> {
        Some(match btn {
            PrepBtn::Grip => "拖动工具条".into(),
            PrepBtn::SwitchCapture => "切换为截图模式".into(),
            PrepBtn::Scope => if self.fullscreen_scope {
                "切换为区域录屏"
            } else {
                "切换为全屏录制"
            }
            .into(),
            PrepBtn::Format => format!("输出格式：{}（点击切换）", self.format.label()),
            PrepBtn::Fps => format!("帧率：{} fps（点击切换）", self.fps),
            PrepBtn::Quality => format!("画质：{}（点击切换）", self.quality.label()),
            PrepBtn::Audio => {
                if self.format == RecordFormat::Gif {
                    "GIF 不支持音频".into()
                } else if !self.audio_caps.any() {
                    "未检测到可用音频设备".into()
                } else {
                    "音频来源：系统 / 麦克风 / 全录".into()
                }
            }
            PrepBtn::CursorRipple => if self.cursor_ripple {
                "录制鼠标与点击波纹（已开）"
            } else {
                "录制鼠标与点击波纹（已关）"
            }
            .into(),
            PrepBtn::Countdown => if self.countdown == 0 {
                "倒计时：关闭".into()
            } else {
                format!("开始前倒计时：{} 秒", self.countdown)
            },
            PrepBtn::Cancel => "取消（Esc）".into(),
            PrepBtn::Start => "开始录制（Enter）".into(),
            _ => return None,
        })
    }
}

pub struct PrepareOverlay {
    hwnd: HWND,
}

impl PrepareOverlay {
    pub unsafe fn open(
        tray: HWND,
        config: &Config,
        initial: Option<Area>,
        audio_caps: AudioCaps,
    ) -> Result<Self> {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw < 2 || vh < 2 {
            return Err("未找到可录制的显示器。".into());
        }

        let original = Surface::new(vw, vh)?;
        let shade = Surface::new(vw, vh)?;
        let frame = Surface::new(vw, vh)?;
        let windows = snapshot(vx, vy, vw, vh);
        let monitors = enum_monitors();
        let screen = GetDC(null_mut());
        let ok = BitBlt(original.dc, 0, 0, vw, vh, screen, vx, vy, SRCCOPY | CAPTUREBLT);
        ReleaseDC(null_mut(), screen);
        if ok == 0 {
            return Err("读取桌面失败，请重试。".into());
        }
        GdiFlush();
        // rgba(15, 43, 42, 0.42) 遮罩（BGRA 顺序：B=42, G=43, R=15）
        let src_px = original.pixels();
        let dst_px = std::slice::from_raw_parts_mut(shade.bits, src_px.len());
        for (dst, src) in dst_px.chunks_exact_mut(4).zip(src_px.chunks_exact(4)) {
            dst[0] = ((src[0] as u16 * 58 + 42 * 42) / 100) as u8;
            dst[1] = ((src[1] as u16 * 58 + 43 * 42) / 100) as u8;
            dst[2] = ((src[2] as u16 * 58 + 15 * 42) / 100) as u8;
            dst[3] = 255;
        }

        let cursors = CursorSet::load()?;
        let initial_cursor = cursors.cross;
        register_prepare_class()?;

        let mut cursor = zeroed();
        GetCursorPos(&mut cursor);
        let mon = monitor_at(cursor, vx, vy, vw, vh);

        let initial_sel = initial.and_then(|s| {
            let lx = (s.x - vx).clamp(0, vw - 2);
            let ly = (s.y - vy).clamp(0, vh - 2);
            let rx = (s.x + s.w - vx).clamp(lx + 2, vw);
            let by = (s.y + s.h - vy).clamp(ly + 2, vh);
            (rx > lx && by > ly).then_some(Area {
                x: lx,
                y: ly,
                w: rx - lx,
                h: by - ly,
            })
        });

        let audio = audio_caps.normalize(config.record_audio);
        let last_audio = if audio == RecordAudio::Off {
            if audio_caps.has_system {
                RecordAudio::System
            } else if audio_caps.has_mic {
                RecordAudio::Mic
            } else {
                RecordAudio::Off
            }
        } else {
            audio
        };

        let pointer = ((cursor.x - vx).clamp(0, vw - 1), (cursor.y - vy).clamp(0, vh - 1));
        let hover = if initial_sel.is_some() {
            None
        } else {
            windows.iter().copied().find(|r| r.contains(pointer))
        };

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            wide(PREPARE_CLASS).as_ptr(),
            wide(TITLE).as_ptr(),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if hwnd.is_null() {
            return Err("无法创建录屏选区窗口。".into());
        }
        let dpi = GetDpiForWindow(hwnd).max(96);
        let scale = dpi as f64 / 96.0;
        let state = Box::new(PrepareState {
            tray,
            vx,
            vy,
            vw,
            vh,
            original,
            shade,
            frame,
            font_ui: font(12, dpi, false, false),
            font_bold: font(12, dpi, true, false),
            cursors,
            windows,
            monitors,
            monitor: mon,
            scale,
            dpi,
            pointer,
            pointer_monitor: mon,
            start: None,
            selection: initial_sel,
            saved_selection: None,
            hover,
            dragging: false,
            adjustment: None,
            fullscreen_scope: false,
            format: config.record_format,
            fps: effective_record_fps(config.record_format, config.record_fps),
            quality: config.record_quality,
            audio,
            last_audio,
            audio_caps,
            cursor_ripple: config.record_cursor_ripple,
            countdown: config.record_countdown,
            audio_popover: false,
            bar_pos: None,
            bar_drag: None,
            hover_btn: None,
            hover_handle: None,
            down_btn: None,
            painted: None,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        SetCursor(initial_cursor);
        Ok(Self { hwnd })
    }

    pub unsafe fn take_result(&self) -> Option<PrepareResult> {
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut PrepareState;
        if ptr.is_null() {
            return None;
        }
        let st = &*ptr;
        let a = st.selection?;
        Some(PrepareResult {
            rect: Rect {
                x: a.x + st.vx,
                y: a.y + st.vy,
                w: a.w,
                h: a.h,
            },
            format: st.format,
            fps: st.fps,
            quality: st.quality,
            audio: st.effective_audio(),
            cursor_ripple: st.cursor_ripple,
            countdown: st.countdown,
        })
    }

    pub unsafe fn take_capture_area(&self) -> Option<Area> {
        let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut PrepareState;
        if ptr.is_null() {
            return None;
        }
        let st = &*ptr;
        st.selection.map(|a| Area {
            x: a.x + st.vx,
            y: a.y + st.vy,
            w: a.w,
            h: a.h,
        })
    }
}

impl Drop for PrepareOverlay {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe fn register_prepare_class() -> Result<()> {
    let instance = GetModuleHandleW(null());
    let class = wide(PREPARE_CLASS);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(prepare_proc),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        // 与截图覆盖层一致保持 hCursor 为 NULL，避免 DefWindowProcW 在 WM_SETCURSOR
        // 中将十字准心改回默认箭头导致快速滑动闪烁与高回报率鼠标抖动。
        hCursor: null_mut(),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(format!(
            "无法注册录屏选区窗口：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

unsafe extern "system" fn prepare_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PrepareState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let st = &mut *ptr;
    match msg {
        WM_PAINT => {
            st.paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SETCURSOR => {
            if (l as u32 & 0xFFFF) == HTCLIENT {
                let pointer = if st.bar_drag.is_some()
                    || st.adjustment.is_some()
                    || st.start.is_some()
                {
                    st.pointer
                } else {
                    let mut pt: POINT = zeroed();
                    if GetCursorPos(&mut pt) != 0 {
                        (
                            (pt.x - st.vx).clamp(0, st.vw - 1),
                            (pt.y - st.vy).clamp(0, st.vh - 1),
                        )
                    } else {
                        st.pointer
                    }
                };
                st.apply_cursor(st.cursor_at(pointer));
                return 1;
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            0
        }
        WM_RBUTTONDOWN => {
            if st.audio_popover {
                st.audio_popover = false;
                st.invalidate_capsule_diff(hwnd);
            } else {
                PostMessageW(st.tray, tray::RECORD_NOTIFY, NOTIFY_PREPARE_CANCEL, 0);
            }
            0
        }
        WM_KEYDOWN => {
            match w as u16 {
                VK_ESCAPE => {
                    if st.audio_popover {
                        st.audio_popover = false;
                        st.invalidate_capsule_diff(hwnd);
                    } else {
                        PostMessageW(st.tray, tray::RECORD_NOTIFY, NOTIFY_PREPARE_CANCEL, 0);
                    }
                }
                VK_RETURN => {
                    if st.selection.is_some() && !st.dragging && st.adjustment.is_none() {
                        PostMessageW(st.tray, tray::RECORD_NOTIFY, NOTIFY_PREPARE_START, 0);
                    }
                }
                _ => {}
            }
            0
        }
        WM_LBUTTONDOWN => {
            let p = shell::point(l);
            st.pointer = p;
            let btn = st
                .selection
                .filter(|_| !st.dragging)
                .and_then(|a| st.hit(a, p));
            let handle = st
                .selection
                .filter(|_| !st.dragging && btn.is_none())
                .and_then(|a| Handle::hit(a, p, st.scale));

            if let Some(b) = btn {
                st.down_btn = Some(b);
                if b == PrepBtn::Grip {
                    if let Some(a) = st.selection {
                        let lay = st.capsule(a);
                        st.bar_drag = Some((p, (lay.bar.x, lay.bar.y)));
                        st.apply_cursor(PrepareCursor::SizeAll);
                        SetCapture(hwnd);
                    }
                }
                if st.audio_popover
                    && !matches!(
                        b,
                        PrepBtn::Audio
                            | PrepBtn::AudioSwitch
                            | PrepBtn::AudioChip(_)
                            | PrepBtn::PopoverBg
                    )
                {
                    st.audio_popover = false;
                    st.invalidate_capsule_diff(hwnd);
                }
                return 0;
            }

            if st.audio_popover {
                st.audio_popover = false;
                st.invalidate_capsule_diff(hwnd);
                return 0;
            }

            if let Some(a) = st
                .selection
                .filter(|a| handle.is_some() || a.contains(p))
            {
                st.fullscreen_scope = false;
                st.adjustment = Some((a, p, handle));
                st.apply_cursor(st.cursor_at(p));
                SetCapture(hwnd);
            } else {
                st.fullscreen_scope = false;
                st.bar_pos = None;
                st.start = Some(p);
                st.selection = None;
                st.dragging = false;
                st.hover = st.windows.iter().copied().find(|r| r.contains(p));
                st.hover_btn = None;
                st.hover_handle = None;
                st.apply_cursor(PrepareCursor::Cross);
                SetCapture(hwnd);
            }
            st.invalidate_scene_diff(hwnd);
            0
        }
        WM_MOUSEMOVE | WM_LBUTTONUP => {
            let p = shell::point(l);
            let pt = POINT {
                x: p.0 + st.vx,
                y: p.1 + st.vy,
            };
            let clamped = (p.0.clamp(0, st.vw - 1), p.1.clamp(0, st.vh - 1));
            st.pointer = clamped;
            st.pointer_monitor = st.monitor_for(pt, p, clamped);

            if let Some((anchor, orig)) = st.bar_drag {
                let dx = p.0 - anchor.0;
                let dy = p.1 - anchor.1;
                let next_pos = Some((orig.0 + dx, orig.1 + dy));
                let moved = next_pos != st.bar_pos;
                st.bar_pos = next_pos;
                if msg == WM_LBUTTONUP {
                    st.bar_drag = None;
                    st.down_btn = None;
                    ReleaseCapture();
                    st.apply_cursor(st.cursor_at(st.pointer));
                }
                if moved {
                    st.invalidate_capsule_diff(hwnd);
                }
                return 0;
            }

            if let Some((a, anchor, handle)) = st.adjustment {
                let delta = (p.0 - anchor.0, p.1 - anchor.1);
                let next = if let Some(handle) = handle {
                    handle.resize(a, delta, (st.vw, st.vh))
                } else {
                    Area {
                        x: (a.x + delta.0).clamp(0, st.vw - a.w),
                        y: (a.y + delta.1).clamp(0, st.vh - a.h),
                        ..a
                    }
                };
                let old_selection = st.selection;
                let old_monitor = st.monitor;
                st.selection = Some(next);
                st.monitor = st.pointer_monitor;
                st.bar_pos = None;
                st.dragging = msg != WM_LBUTTONUP;
                if !st.dragging {
                    st.adjustment = None;
                    st.hover_handle = hovered_handle(next, st.pointer, st.scale);
                    ReleaseCapture();
                    st.apply_cursor(st.cursor_at(st.pointer));
                }
                if st.monitor != old_monitor {
                    st.invalidate_all(hwnd);
                } else if st.selection != old_selection || msg == WM_LBUTTONUP {
                    st.invalidate_scene_diff(hwnd);
                }
                return 0;
            }

            if let Some(anchor) = st.start {
                let mut a = crate::core::gfx::Area::between(anchor, st.pointer);
                if a.x + a.w == st.vw - 1 {
                    a.w += 1;
                }
                if a.y + a.h == st.vh - 1 {
                    a.h += 1;
                }
                let old_selection = st.selection;
                let old_hover = st.hover;
                let old_dragging = st.dragging;
                let old_monitor = st.monitor;
                st.dragging |= a.w >= GetSystemMetrics(SM_CXDRAG).max(2)
                    || a.h >= GetSystemMetrics(SM_CYDRAG).max(2);
                if st.dragging {
                    st.hover = None;
                    st.selection = Some(a).filter(|r| r.w > 1 && r.h > 1);
                } else if msg == WM_LBUTTONUP {
                    st.selection = st.windows.iter().copied().find(|r| r.contains(anchor));
                    st.hover = None;
                }
                st.monitor = st.pointer_monitor;
                if msg == WM_LBUTTONUP {
                    st.dragging = false;
                    st.start = None;
                    st.hover_handle = st
                        .selection
                        .and_then(|s| hovered_handle(s, st.pointer, st.scale));
                    ReleaseCapture();
                    st.apply_cursor(st.cursor_at(st.pointer));
                }
                if st.monitor != old_monitor {
                    st.invalidate_all(hwnd);
                } else if st.selection != old_selection
                    || st.hover != old_hover
                    || st.dragging != old_dragging
                    || msg == WM_LBUTTONUP
                {
                    st.invalidate_scene_diff(hwnd);
                }
                return 0;
            }

            let btn = st
                .selection
                .filter(|_| !st.dragging)
                .and_then(|a| st.hit(a, st.pointer));

            if msg == WM_LBUTTONUP {
                let clicked = st.down_btn.take().filter(|b| Some(*b) == btn);
                if let Some(b) = clicked {
                    handle_prepare_click(hwnd, st, b);
                    st.invalidate_all(hwnd);
                    st.apply_cursor(st.cursor_at(st.pointer));
                }
                return 0;
            }

            let handle = st
                .selection
                .filter(|_| !st.dragging && btn.is_none())
                .and_then(|a| Handle::hit(a, st.pointer, st.scale));
            let handle_hover = if btn.is_none() && !st.dragging {
                st.selection
                    .and_then(|a| hovered_handle(a, st.pointer, st.scale))
            } else {
                None
            };
            st.apply_cursor(resolve_prepare_cursor(
                false,
                false,
                None,
                false,
                btn == Some(PrepBtn::Grip),
                btn.is_some(),
                handle.map(|h| cursor_from_id(h.cursor())),
            ));

            if btn != st.hover_btn || handle_hover != st.hover_handle {
                st.hover_btn = btn;
                st.hover_handle = handle_hover;
                st.invalidate_hover_diff(hwnd);
            } else if st.selection.is_none() {
                let next = st.windows.iter().copied().find(|r| r.contains(st.pointer));
                let m = st.pointer_monitor;
                if m != st.monitor {
                    st.hover = next;
                    st.monitor = m;
                    st.invalidate_all(hwnd);
                } else if next != st.hover {
                    st.hover = next;
                    st.invalidate_scene_diff(hwnd);
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn handle_prepare_click(_hwnd: HWND, st: &mut PrepareState, btn: PrepBtn) {
    match btn {
        PrepBtn::SwitchCapture => {
            PostMessageW(st.tray, tray::RECORD_NOTIFY, NOTIFY_SWITCH_CAPTURE, 0);
        }
        PrepBtn::Scope => {
            st.bar_pos = None;
            if st.fullscreen_scope {
                st.fullscreen_scope = false;
                if let Some(prev) = st.saved_selection.take() {
                    st.selection = Some(prev);
                }
            } else {
                st.saved_selection = st.selection;
                st.fullscreen_scope = true;
                st.selection = Some(st.monitor);
            }
        }
        PrepBtn::Format => {
            st.format = match st.format {
                RecordFormat::Mp4 => RecordFormat::Gif,
                RecordFormat::Gif => RecordFormat::Mp4,
            };
            st.fps = effective_record_fps(st.format, st.fps);
            if st.format == RecordFormat::Gif {
                st.audio_popover = false;
            }
        }
        PrepBtn::Fps => {
            let list = match st.format {
                RecordFormat::Mp4 => RECORD_FPS_MP4,
                RecordFormat::Gif => RECORD_FPS_GIF,
            };
            let idx = list.iter().position(|&v| v == st.fps).unwrap_or(1);
            st.fps = list[(idx + 1) % list.len()];
        }
        PrepBtn::Quality => {
            st.quality = match st.quality {
                RecordQuality::Standard => RecordQuality::Hd,
                RecordQuality::Hd => RecordQuality::Original,
                RecordQuality::Original => RecordQuality::Standard,
            };
        }
        PrepBtn::Audio => {
            if st.format == RecordFormat::Mp4 && st.audio_caps.any() {
                st.audio_popover = !st.audio_popover;
            }
        }
        PrepBtn::AudioSwitch => {
            if st.audio == RecordAudio::Off {
                st.audio = st.audio_caps.normalize(st.last_audio);
                if st.audio == RecordAudio::Off {
                    st.audio = if st.audio_caps.has_system {
                        RecordAudio::System
                    } else if st.audio_caps.has_mic {
                        RecordAudio::Mic
                    } else {
                        RecordAudio::Off
                    };
                }
            } else {
                st.last_audio = st.audio;
                st.audio = RecordAudio::Off;
            }
        }
        PrepBtn::AudioChip(kind) => {
            if st.audio_caps.supports(kind) {
                st.audio = kind;
                st.last_audio = kind;
            }
        }
        PrepBtn::CursorRipple => {
            st.cursor_ripple = !st.cursor_ripple;
        }
        PrepBtn::Countdown => {
            st.countdown = match st.countdown {
                0 => 3,
                3 => 5,
                _ => 0,
            };
        }
        PrepBtn::Cancel => {
            PostMessageW(st.tray, tray::RECORD_NOTIFY, NOTIFY_PREPARE_CANCEL, 0);
        }
        PrepBtn::Start => {
            if st.selection.is_some() {
                PostMessageW(st.tray, tray::RECORD_NOTIFY, NOTIFY_PREPARE_START, 0);
            }
        }
        PrepBtn::Grip | PrepBtn::BarBg | PrepBtn::PopoverBg => {}
    }
}

/// 1809 安全画外红框（四条独立分层透明窗，选区内 0 像素绘制）。
pub struct OuterFrame {
    bands: [HWND; 4],
    rects: [Rect; 4],
    paused: bool,
}

impl OuterFrame {
    pub unsafe fn new(sel: Rect) -> Result<Option<Self>> {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let vbounds = Rect {
            x: vx,
            y: vy,
            w: vw,
            h: vh,
        };
        let pad = 6;
        let Some(rects) = outer_frame_bands(sel, vbounds, pad) else {
            return Ok(None);
        };
        shell::register(FRAME_CLASS, Some(noop_transparent_proc))?;
        let mut bands: [HWND; 4] = [null_mut(); 4];
        for (idx, r) in rects.iter().enumerate() {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide(FRAME_CLASS).as_ptr(),
                null(),
                WS_POPUP,
                r.x,
                r.y,
                r.w,
                r.h,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            if hwnd.is_null() {
                for h in bands.into_iter().filter(|h| !h.is_null()) {
                    DestroyWindow(h);
                }
                return Err("无法创建录制外框窗口。".into());
            }
            bands[idx] = hwnd;
        }
        let frame = Self {
            bands,
            rects,
            paused: false,
        };
        frame.redraw()?;
        for hwnd in frame.bands {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        Ok(Some(frame))
    }

    pub unsafe fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.paused != paused {
            self.paused = paused;
            self.redraw()?;
        }
        Ok(())
    }

    unsafe fn redraw(&self) -> Result<()> {
        let color = if self.paused { AMBER } else { RED };
        let pad = 6i32;
        let gap = 2i32;
        let border = 2i32;
        let corner = 12i32;

        for (idx, (&hwnd, &r)) in self.bands.iter().zip(self.rects.iter()).enumerate() {
            let surf = Surface::new(r.w.max(1), r.h.max(1))?;
            surf.bits.write_bytes(0, (surf.w * surf.h * 4) as usize);
            let px = std::slice::from_raw_parts_mut(surf.bits, (surf.w * surf.h * 4) as usize);
            for y in 0..surf.h {
                for x in 0..surf.w {
                    let on = match idx {
                        // Top: bottom 2px = gap; [pad-gap-border .. pad-gap) = border; corners extend up
                        0 => {
                            let in_border = y >= pad - gap - border
                                && y < pad - gap
                                && x >= pad - gap - border
                                && x < surf.w - (pad - gap - border);
                            let in_corner = y < pad - gap - border
                                && (x < corner + pad - gap || x >= surf.w - corner - (pad - gap));
                            let dash = !self.paused || ((x / 8) % 2 == 0);
                            (in_border && dash) || in_corner
                        }
                        // Bottom: top 2px = gap; [gap .. gap+border) = border; corners extend down
                        1 => {
                            let in_border = y >= gap
                                && y < gap + border
                                && x >= pad - gap - border
                                && x < surf.w - (pad - gap - border);
                            let in_corner = y >= gap + border
                                && (x < corner + pad - gap || x >= surf.w - corner - (pad - gap));
                            let dash = !self.paused || ((x / 8) % 2 == 0);
                            (in_border && dash) || in_corner
                        }
                        // Left: right 2px = gap; [pad-gap-border .. pad-gap) = border; corners extend left
                        2 => {
                            let in_border = x >= pad - gap - border && x < pad - gap;
                            let in_corner =
                                x < pad - gap - border && (y < corner || y >= surf.h - corner);
                            let dash = !self.paused || ((y / 8) % 2 == 0);
                            (in_border && dash) || in_corner
                        }
                        // Right: left 2px = gap; [gap .. gap+border) = border; corners extend right
                        _ => {
                            let in_border = x >= gap && x < gap + border;
                            let in_corner =
                                x >= gap + border && (y < corner || y >= surf.h - corner);
                            let dash = !self.paused || ((y / 8) % 2 == 0);
                            (in_border && dash) || in_corner
                        }
                    };
                    if on {
                        let off = ((y * surf.w + x) * 4) as usize;
                        blend_alpha(&mut px[off..off + 4], color, 1.0);
                    }
                }
            }
            shell::present(hwnd, &surf, Some(POINT { x: r.x, y: r.y }))?;
        }
        Ok(())
    }
}

impl Drop for OuterFrame {
    fn drop(&mut self) {
        unsafe {
            for hwnd in self.bands {
                if !hwnd.is_null() && IsWindow(hwnd) != 0 {
                    DestroyWindow(hwnd);
                }
            }
        }
    }
}

unsafe extern "system" fn noop_transparent_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// 录制前中央倒计时窗（无焦点、点击穿透）。
pub struct CountdownWindow {
    hwnd: HWND,
    dpi: u32,
    remaining: u8,
    center: (i32, i32),
}

impl CountdownWindow {
    pub unsafe fn open(sel: Rect, seconds: u8) -> Result<Self> {
        shell::register(COUNTDOWN_CLASS, Some(noop_transparent_proc))?;
        let mon = MonitorFromRect(
            &RECT {
                left: sel.x,
                top: sel.y,
                right: sel.right(),
                bottom: sel.bottom(),
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let (_, _, dpi) = shell::monitor(mon).unwrap_or((zeroed(), zeroed(), 96));
        let size = px(120, dpi);
        let cx = sel.x + sel.w / 2 - size / 2;
        let cy = sel.y + sel.h / 2 - size / 2;
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            wide(COUNTDOWN_CLASS).as_ptr(),
            null(),
            WS_POPUP,
            cx,
            cy,
            size,
            size,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if hwnd.is_null() {
            return Err("无法创建倒计时窗口。".into());
        }
        let win = Self {
            hwnd,
            dpi,
            remaining: seconds,
            center: (cx, cy),
        };
        win.draw()?;
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(win)
    }

    pub unsafe fn set_remaining(&mut self, seconds: u8) -> Result<()> {
        if self.remaining != seconds {
            self.remaining = seconds;
            self.draw()?;
        }
        Ok(())
    }

    unsafe fn draw(&self) -> Result<()> {
        let size = px(120, self.dpi);
        let surf = Surface::new(size, size)?;
        surf.bits.write_bytes(0, (size * size * 4) as usize);
        let r = Area {
            x: px(12, self.dpi),
            y: px(12, self.dpi),
            w: size - px(24, self.dpi),
            h: size - px(24, self.dpi),
        };
        shadow(&surf, r, r.h / 2, self.dpi, &WINDOW_SHADOW);
        shape(&surf, r, r.h / 2, 0xD92A8C85, 0xCCFFFFFF, self.dpi);
        let f = font(42, self.dpi, true, true);
        let old = SelectObject(surf.dc, f);
        SetBkMode(surf.dc, TRANSPARENT as _);
        SetTextColor(surf.dc, colorref(WHITE));
        let label = wide(&self.remaining.to_string());
        let mut rc = RECT {
            left: r.x,
            top: r.y,
            right: r.x + r.w,
            bottom: r.y + r.h,
        };
        DrawTextW(
            surf.dc,
            label.as_ptr(),
            -1,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(surf.dc, old);
        DeleteObject(f);
        // DrawTextW 仅覆盖内部区域且会清空 alpha，把圆内像素 alpha 补回不透明
        GdiFlush();
        let px_buf = std::slice::from_raw_parts_mut(surf.bits, (size * size * 4) as usize);
        let radius = r.h as f32 / 2.0;
        let cx = r.x as f32 + radius;
        let cy = r.y as f32 + radius;
        for y in r.y..(r.y + r.h) {
            for x in r.x..(r.x + r.w) {
                let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - radius;
                if d < -2.0 {
                    let off = ((y * size + x) * 4) as usize;
                    if px_buf[off + 3] < 217 {
                        px_buf[off + 3] = 217;
                    }
                }
            }
        }
        shell::present(
            self.hwnd,
            &surf,
            Some(POINT {
                x: self.center.0,
                y: self.center.1,
            }),
        )
    }
}

impl Drop for CountdownWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum MiniBtn {
    Pause,
    Mute,
    Stop,
    Cancel,
    ConfirmKeep,
    ConfirmDiscard,
}

#[derive(Clone, Copy, PartialEq)]
struct MiniVisual {
    paused: bool,
    muted: bool,
    elapsed_secs: u64,
    pulse_frame: u8,
    confirm_cancel: bool,
    hover: Option<MiniBtn>,
    alpha: u8,
}

struct MiniState {
    tray: HWND,
    dpi: u32,
    origin: (i32, i32),
    win_w: i32,
    win_h: i32,
    margin: i32,
    bar_w: i32,
    bar_h: i32,
    // 预渲染固定阴影与白色胶囊底图，并复用帧缓冲，避免 150ms 定时器反复创建 DIB 和重算高斯模糊阴影。
    base: Surface,
    frame: Surface,
    last_visual: Option<MiniVisual>,
    format: RecordFormat,
    fps: u32,
    has_audio: bool,
    paused: bool,
    muted: bool,
    elapsed_secs: u64,
    pulse_step: u8,
    confirm_cancel: bool,
    hover: Option<MiniBtn>,
    down: Option<MiniBtn>,
    alpha: u8,
    last_cursor: POINT,
    last_move_at: Instant,
}

impl MiniState {
    fn u(&self, n: i32) -> i32 {
        px(n, self.dpi)
    }

    fn bar_area(&self) -> Area {
        Area {
            x: self.margin,
            y: self.margin,
            w: self.bar_w,
            h: self.bar_h,
        }
    }

    fn buttons(&self) -> Vec<(MiniBtn, Area)> {
        let b = self.bar_area();
        let bh = self.u(28);
        let by = b.y + (b.h - bh) / 2;
        if self.confirm_cancel {
            return vec![
                (
                    MiniBtn::ConfirmKeep,
                    Area {
                        x: b.x + self.u(108),
                        y: by,
                        w: self.u(56),
                        h: bh,
                    },
                ),
                (
                    MiniBtn::ConfirmDiscard,
                    Area {
                        x: b.x + self.u(170),
                        y: by,
                        w: self.u(56),
                        h: bh,
                    },
                ),
            ];
        }
        let mut x = b.x + self.u(112);
        let step = self.u(31);
        let mut list = Vec::with_capacity(4);
        for btn in [MiniBtn::Pause, MiniBtn::Mute, MiniBtn::Stop, MiniBtn::Cancel] {
            list.push((
                btn,
                Area {
                    x,
                    y: by,
                    w: bh,
                    h: bh,
                },
            ));
            x += step;
        }
        list
    }

    fn hit(&self, p: (i32, i32)) -> Option<MiniBtn> {
        self.buttons()
            .into_iter()
            .find(|(_, r)| r.contains(p))
            .map(|(b, _)| b)
    }

    fn visual(&self) -> MiniVisual {
        MiniVisual {
            paused: self.paused,
            muted: self.muted,
            elapsed_secs: self.elapsed_secs,
            pulse_frame: if self.paused { 0 } else { self.pulse_step % 8 },
            confirm_cancel: self.confirm_cancel,
            hover: self.hover,
            alpha: self.alpha,
        }
    }

    unsafe fn draw(&mut self, hwnd: HWND) -> Result<()> {
        let px_len = (self.win_w * self.win_h * 4) as usize;
        std::ptr::copy_nonoverlapping(self.base.bits, self.frame.bits, px_len);
        let surf = &self.frame;
        let bar = self.bar_area();

        if self.confirm_cancel {
            text(
                &surf,
                Area {
                    x: bar.x + self.u(14),
                    y: bar.y,
                    w: self.u(90),
                    h: bar.h,
                },
                "放弃录制？",
                INK,
                12,
                true,
                false,
                self.dpi,
            );
            for (btn, r) in self.buttons() {
                let hover = self.hover == Some(btn);
                match btn {
                    MiniBtn::ConfirmKeep => {
                        shape(
                            &surf,
                            r,
                            r.h / 2,
                            if hover { TINT_SOFT } else { 0xFFF1F5F4 },
                            0,
                            self.dpi,
                        );
                        text(&surf, r, "继续", SECONDARY, 12, true, true, self.dpi);
                    }
                    MiniBtn::ConfirmDiscard => {
                        shape(
                            &surf,
                            r,
                            r.h / 2,
                            if hover { 0xFFC82333 } else { RED },
                            0,
                            self.dpi,
                        );
                        text(&surf, r, "放弃", WHITE, 12, true, true, self.dpi);
                    }
                    _ => {}
                }
            }
        } else {
            // 呼吸红点 / 暂停琥珀环
            let dot = Area {
                x: bar.x + self.u(12),
                y: bar.y + (bar.h - self.u(9)) / 2,
                w: self.u(9),
                h: self.u(9),
            };
            if self.paused {
                shape(&surf, dot, dot.h / 2, 0, AMBER, self.dpi);
            } else {
                let a = match self.pulse_step % 8 {
                    0 | 7 => 255,
                    1 | 6 => 210,
                    2 | 5 => 150,
                    _ => 100,
                };
                let color = (a << 24) | (RED & 0x00FF_FFFF);
                shape(&surf, dot, dot.h / 2, color, 0, self.dpi);
            }

            let timer = format!("{:02}:{:02}", self.elapsed_secs / 60, self.elapsed_secs % 60);
            text(
                &surf,
                Area {
                    x: bar.x + self.u(25),
                    y: bar.y,
                    w: self.u(40),
                    h: bar.h,
                },
                &timer,
                if self.paused { SECONDARY } else { INK },
                12,
                true,
                false,
                self.dpi,
            );
            let meta = Area {
                x: bar.x + self.u(66),
                y: bar.y + self.u(10),
                w: self.u(38),
                h: self.u(20),
            };
            shape(&surf, meta, self.u(10), TINT_SOFT, 0, self.dpi);
            text(
                &surf,
                meta,
                &format!("{}", self.fps),
                TEAL,
                10,
                true,
                true,
                self.dpi,
            );
            shape(
                &surf,
                Area {
                    x: bar.x + self.u(108),
                    y: bar.y + self.u(10),
                    w: 1,
                    h: self.u(20),
                },
                0,
                DIVIDER,
                0,
                self.dpi,
            );

            for (btn, r) in self.buttons() {
                let hover = self.hover == Some(btn);
                match btn {
                    MiniBtn::Pause => {
                        let bg = if self.paused {
                            TINT_SOFT
                        } else if hover {
                            0xFFF1F5F4
                        } else {
                            0
                        };
                        if bg != 0 {
                            shape(&surf, r, r.h / 2, bg, 0, self.dpi);
                        }
                        let fg = if self.paused { TEAL } else { SECONDARY };
                        if self.paused {
                            draw_play_triangle(&surf, r, self.dpi, fg);
                        } else {
                            icon(
                                &surf,
                                r,
                                self.dpi,
                                &[
                                    Line((-2.5, -4.5), (-2.5, 4.5)),
                                    Line((2.5, -4.5), (2.5, 4.5)),
                                ],
                                fg,
                            );
                        }
                    }
                    MiniBtn::Mute => {
                        let disabled = !self.has_audio;
                        let bg = if !disabled && self.muted {
                            RED_SOFT
                        } else if !disabled && hover {
                            0xFFF1F5F4
                        } else {
                            0
                        };
                        if bg != 0 {
                            shape(&surf, r, r.h / 2, bg, 0, self.dpi);
                        }
                        let fg = if disabled {
                            0xFFB4C0BE
                        } else if self.muted {
                            RED
                        } else {
                            SECONDARY
                        };
                        let strokes = [
                            Stroke::Arc((0., -4.), 1.5, PI, TAU),
                            Line((1.5, -4.), (1.5, -0.5)),
                            Stroke::Arc((0., -0.5), 1.5, 0., PI),
                            Line((-1.5, -0.5), (-1.5, -4.)),
                            Stroke::Arc((0., -0.5), 4., 0., PI),
                            Line((0., 3.5), (0., 5.5)),
                            Line((-5., -5.), (5., 5.)),
                        ];
                        let stroke_count = strokes.len() - usize::from(!self.muted && !disabled);
                        icon(&surf, r, self.dpi, &strokes[..stroke_count], fg);
                    }
                    MiniBtn::Stop => {
                        shape(
                            &surf,
                            r,
                            r.h / 2,
                            if hover { 0xFFC82333 } else { RED },
                            0,
                            self.dpi,
                        );
                        let sq = self.u(10);
                        shape(
                            &surf,
                            Area {
                                x: r.x + (r.w - sq) / 2,
                                y: r.y + (r.h - sq) / 2,
                                w: sq,
                                h: sq,
                            },
                            self.u(2),
                            WHITE,
                            0,
                            self.dpi,
                        );
                    }
                    MiniBtn::Cancel => {
                        if hover {
                            shape(&surf, r, r.h / 2, 0xFFF1F5F4, 0, self.dpi);
                        }
                        icon(
                            &surf,
                            r,
                            self.dpi,
                            &[Line((-4., -4.), (4., 4.)), Line((-4., 4.), (4., -4.))],
                            SECONDARY,
                        );
                    }
                    _ => {}
                }
            }
        }

        let visual = self.visual();
        present_alpha(
            hwnd,
            &self.frame,
            Some(POINT {
                x: self.origin.0,
                y: self.origin.1,
            }),
            self.alpha,
        )?;
        self.last_visual = Some(visual);
        Ok(())
    }
}

pub struct MiniBar {
    hwnd: HWND,
    state: Box<RefCell<MiniState>>,
}

impl MiniBar {
    pub unsafe fn open(
        tray: HWND,
        sel: Rect,
        format: RecordFormat,
        fps: u32,
        has_audio: bool,
    ) -> Result<Option<Self>> {
        let monitors = enum_monitors();
        let mon = MonitorFromRect(
            &RECT {
                left: sel.x,
                top: sel.y,
                right: sel.right(),
                bottom: sel.bottom(),
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let (_, _, dpi) = shell::monitor(mon).unwrap_or((zeroed(), zeroed(), 96));
        let bar_w = px(244, dpi);
        let bar_h = px(40, dpi);
        let Some((bx, by)) = place_outside_selection(sel, (bar_w, bar_h), &monitors, 6) else {
            return Ok(None);
        };

        shell::register(MINIBAR_CLASS, Some(minibar_proc))?;
        let margin = px(16, dpi);
        let win_w = bar_w + 2 * margin;
        let win_h = bar_h + 2 * margin;
        let origin = (bx - margin, by - margin);

        let base = Surface::new(win_w, win_h)?;
        base.bits.write_bytes(0, (win_w * win_h * 4) as usize);
        let base_bar = Area {
            x: margin,
            y: margin,
            w: bar_w,
            h: bar_h,
        };
        shadow(&base, base_bar, base_bar.h / 2, dpi, &WINDOW_SHADOW);
        shape(&base, base_bar, base_bar.h / 2, WHITE, BORDER_SUBTLE, dpi);
        GdiFlush();
        let frame = Surface::new(win_w, win_h)?;

        let mut cursor = zeroed();
        GetCursorPos(&mut cursor);

        let state = Box::new(RefCell::new(MiniState {
            tray,
            dpi,
            origin,
            win_w,
            win_h,
            margin,
            bar_w,
            bar_h,
            base,
            frame,
            last_visual: None,
            format,
            fps,
            has_audio,
            paused: false,
            muted: false,
            elapsed_secs: 0,
            pulse_step: 0,
            confirm_cancel: false,
            hover: None,
            down: None,
            alpha: 255,
            last_cursor: cursor,
            last_move_at: Instant::now(),
        }));

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            wide(MINIBAR_CLASS).as_ptr(),
            null(),
            WS_POPUP,
            origin.0,
            origin.1,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            (&*state as *const RefCell<MiniState>).cast(),
        );
        if hwnd.is_null() {
            return Err("无法创建录制控制条。".into());
        }
        let window = Self { hwnd, state };
        window.state.borrow_mut().draw(window.hwnd)?;
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(Some(window))
    }

    pub unsafe fn sync(&self, paused: bool, muted: bool, elapsed_secs: u64) -> Result<()> {
        let mut st = self.state.borrow_mut();
        let prev_alpha = st.alpha;
        st.paused = paused;
        st.muted = muted;
        st.elapsed_secs = elapsed_secs;
        st.pulse_step = st.pulse_step.wrapping_add(1);

        let mut pt = zeroed();
        GetCursorPos(&mut pt);
        let now = Instant::now();
        let bar = Area {
            x: st.origin.0 + st.margin,
            y: st.origin.1 + st.margin,
            w: st.bar_w,
            h: st.bar_h,
        };
        if pt.x != st.last_cursor.x
            || pt.y != st.last_cursor.y
            || bar.contains((pt.x, pt.y))
            || st.confirm_cancel
        {
            st.last_cursor = pt;
            st.last_move_at = now;
            st.alpha = 255;
        } else if now.duration_since(st.last_move_at).as_millis() > 3000 {
            st.alpha = st.alpha.saturating_sub(64);
        }
        // 已完全淡出或状态未变化时跳过重绘，减少录屏期间 UI 线程负担。
        if st.alpha == 0 && prev_alpha == 0 {
            return Ok(());
        }
        if st.last_visual == Some(st.visual()) {
            return Ok(());
        }
        st.draw(self.hwnd)
    }

    pub fn format(&self) -> RecordFormat {
        self.state.borrow().format
    }
}

impl Drop for MiniBar {
    fn drop(&mut self) {
        unsafe {
            destroy_record_popup(self.hwnd, (&*self.state as *const RefCell<MiniState>).cast());
        }
    }
}

unsafe extern "system" fn minibar_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        return attach_record_popup(hwnd, msg, w, l);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<MiniState>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let cell = &*ptr;
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_NCHITTEST => {
            let mut p = POINT {
                x: shell::point(l).0,
                y: shell::point(l).1,
            };
            ScreenToClient(hwnd, &mut p);
            if cell.borrow().bar_area().contains((p.x, p.y)) {
                HTCLIENT as isize
            } else {
                HTTRANSPARENT as isize
            }
        }
        WM_MOUSEMOVE => {
            let mut st = cell.borrow_mut();
            let prev_alpha = st.alpha;
            st.alpha = 255;
            st.last_move_at = Instant::now();
            let hit = st.hit(shell::point(l));
            if hit != st.hover || prev_alpha != 255 {
                st.hover = hit;
                let _ = st.draw(hwnd);
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut track);
            0
        }
        WM_MOUSELEAVE => {
            let mut st = cell.borrow_mut();
            if st.hover.is_some() || st.down.is_some() {
                st.hover = None;
                st.down = None;
                let _ = st.draw(hwnd);
            }
            0
        }
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let mut st = cell.borrow_mut();
            let prev_alpha = st.alpha;
            st.alpha = 255;
            st.last_move_at = Instant::now();
            let hit = st.hit(shell::point(l));
            st.down = hit;
            if hit != st.hover || prev_alpha != 255 {
                st.hover = hit;
                let _ = st.draw(hwnd);
            }
            0
        }
        WM_LBUTTONUP => {
            let (clicked, tray) = {
                let mut st = cell.borrow_mut();
                let hit = st.hit(shell::point(l));
                let clicked = hit.filter(|h| Some(*h) == st.down.take());
                (clicked, st.tray)
            };
            ReleaseCapture();
            if let Some(btn) = clicked {
                match btn {
                    MiniBtn::Pause => {
                        PostMessageW(tray, tray::RECORD_ACTION, 1, 0);
                    }
                    MiniBtn::Mute => {
                        let has_audio = cell.borrow().has_audio;
                        if has_audio {
                            PostMessageW(tray, tray::RECORD_ACTION, 4, 0);
                        }
                    }
                    MiniBtn::Stop => {
                        PostMessageW(tray, tray::RECORD_ACTION, 2, 0);
                    }
                    MiniBtn::Cancel => {
                        let mut st = cell.borrow_mut();
                        st.confirm_cancel = true;
                        let _ = st.draw(hwnd);
                    }
                    MiniBtn::ConfirmKeep => {
                        let mut st = cell.borrow_mut();
                        st.confirm_cancel = false;
                        let _ = st.draw(hwnd);
                    }
                    MiniBtn::ConfirmDiscard => {
                        PostMessageW(tray, tray::RECORD_ACTION, 3, 0);
                    }
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DoneBtn {
    CopyFile,
    OpenDir,
    Play,
    Close,
}

struct DoneState {
    tray: HWND,
    dpi: u32,
    origin: (i32, i32),
    win_w: i32,
    win_h: i32,
    margin: i32,
    card_w: i32,
    card_h: i32,
    path: PathBuf,
    summary: String,
    note: Option<String>,
    copied: bool,
    hover: Option<DoneBtn>,
    down: Option<DoneBtn>,
}

impl DoneState {
    fn u(&self, n: i32) -> i32 {
        px(n, self.dpi)
    }

    fn card(&self) -> Area {
        Area {
            x: self.margin,
            y: self.margin,
            w: self.card_w,
            h: self.card_h,
        }
    }

    fn buttons(&self) -> Vec<(DoneBtn, Area)> {
        let c = self.card();
        let y = c.y + self.u(68);
        let h = self.u(28);
        vec![
            (
                DoneBtn::CopyFile,
                Area {
                    x: c.x + self.u(16),
                    y,
                    w: self.u(80),
                    h,
                },
            ),
            (
                DoneBtn::OpenDir,
                Area {
                    x: c.x + self.u(104),
                    y,
                    w: self.u(80),
                    h,
                },
            ),
            (
                DoneBtn::Play,
                Area {
                    x: c.x + self.u(192),
                    y,
                    w: self.u(80),
                    h,
                },
            ),
            (
                DoneBtn::Close,
                Area {
                    x: c.x + self.u(280),
                    y,
                    w: self.u(64),
                    h,
                },
            ),
        ]
    }

    unsafe fn draw(&self, hwnd: HWND) -> Result<()> {
        let surf = Surface::new(self.win_w, self.win_h)?;
        surf.bits
            .write_bytes(0, (self.win_w * self.win_h * 4) as usize);
        let c = self.card();
        shadow(&surf, c, self.u(14), self.dpi, &WINDOW_SHADOW);
        shape(&surf, c, self.u(14), WHITE, BORDER_SUBTLE, self.dpi);
        shape(
            &surf,
            Area {
                x: c.x + self.u(16),
                y: c.y + self.u(19),
                w: self.u(8),
                h: self.u(8),
            },
            self.u(4),
            TEAL,
            0,
            self.dpi,
        );
        let title = if self.copied {
            "录制已保存 · 已复制文件"
        } else {
            "录制已保存"
        };
        text(
            &surf,
            Area {
                x: c.x + self.u(30),
                y: c.y + self.u(12),
                w: self.u(200),
                h: self.u(22),
            },
            title,
            INK,
            13,
            true,
            false,
            self.dpi,
        );
        text(
            &surf,
            Area {
                x: c.x + self.u(220),
                y: c.y + self.u(12),
                w: self.u(124),
                h: self.u(22),
            },
            &self.summary,
            TEAL,
            11,
            true,
            false,
            self.dpi,
        );
        let sub = self.note.clone().unwrap_or_else(|| {
            self.path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        text(
            &surf,
            Area {
                x: c.x + self.u(16),
                y: c.y + self.u(38),
                w: self.card_w - self.u(32),
                h: self.u(20),
            },
            &sub,
            SECONDARY,
            11,
            false,
            false,
            self.dpi,
        );
        for (btn, r) in self.buttons() {
            let hover = self.hover == Some(btn);
            let (bg, border, fg, label) = match btn {
                DoneBtn::CopyFile => (
                    if hover { TEAL_HOVER } else { TEAL },
                    TEAL,
                    WHITE,
                    if self.copied { "再复制" } else { "复制文件" },
                ),
                DoneBtn::OpenDir => (
                    if hover { TINT_SOFT } else { WHITE },
                    DIVIDER,
                    SECONDARY,
                    "打开目录",
                ),
                DoneBtn::Play => (
                    if hover { TINT_SOFT } else { WHITE },
                    DIVIDER,
                    SECONDARY,
                    "播放预览",
                ),
                DoneBtn::Close => (
                    if hover { TINT_SOFT } else { WHITE },
                    DIVIDER,
                    SECONDARY,
                    "关闭",
                ),
            };
            shape(&surf, r, r.h / 2, bg, border, self.dpi);
            text(&surf, r, label, fg, 12, true, true, self.dpi);
        }
        shell::present(
            hwnd,
            &surf,
            Some(POINT {
                x: self.origin.0,
                y: self.origin.1,
            }),
        )
    }
}

pub struct CompletionCard {
    hwnd: HWND,
    state: Box<RefCell<DoneState>>,
}

impl CompletionCard {
    pub unsafe fn open(
        tray: HWND,
        sel: Rect,
        path: PathBuf,
        summary: String,
        note: Option<String>,
        copied: bool,
    ) -> Result<Self> {
        let mon = MonitorFromRect(
            &RECT {
                left: sel.x,
                top: sel.y,
                right: sel.right(),
                bottom: sel.bottom(),
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let (work, _, dpi) = shell::monitor(mon)?;
        let card_w = px(360, dpi);
        let card_h = px(110, dpi);
        let margin = px(20, dpi);
        let win_w = card_w + 2 * margin;
        let win_h = card_h + 2 * margin;
        let cx = work.right - px(20, dpi) - card_w;
        let cy = work.bottom - px(20, dpi) - card_h;
        let origin = (cx - margin, cy - margin);

        shell::register(DONE_CLASS, Some(done_proc))?;
        let state = Box::new(RefCell::new(DoneState {
            tray,
            dpi,
            origin,
            win_w,
            win_h,
            margin,
            card_w,
            card_h,
            path,
            summary,
            note,
            copied,
            hover: None,
            down: None,
        }));
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            wide(DONE_CLASS).as_ptr(),
            null(),
            WS_POPUP,
            origin.0,
            origin.1,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            (&*state as *const RefCell<DoneState>).cast(),
        );
        if hwnd.is_null() {
            return Err("无法创建完成提示卡。".into());
        }
        let window = Self { hwnd, state };
        window.state.borrow().draw(window.hwnd)?;
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, 10_000, None);
        Ok(window)
    }
}

impl Drop for CompletionCard {
    fn drop(&mut self) {
        unsafe {
            destroy_record_popup(self.hwnd, (&*self.state as *const RefCell<DoneState>).cast());
        }
    }
}

unsafe fn attach_record_popup(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let cs = &*(l as *const CREATESTRUCTW);
    SetLastError(0);
    if SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize) == 0
        && GetLastError() != 0
    {
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
}

unsafe fn destroy_record_popup(hwnd: HWND, state: *const c_void) {
    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == state as isize && DestroyWindow(hwnd) == 0 {
        let error = std::io::Error::last_os_error();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        eprintln!("无法销毁录屏浮窗：{error}");
    }
}

unsafe extern "system" fn done_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        return attach_record_popup(hwnd, msg, w, l);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<DoneState>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let cell = &*ptr;
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_TIMER if w == 1 => {
            KillTimer(hwnd, 1);
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_MOUSEMOVE => {
            SetTimer(hwnd, 1, 10_000, None);
            let mut st = cell.borrow_mut();
            let p = shell::point(l);
            let hit = st
                .buttons()
                .into_iter()
                .find(|(_, r)| r.contains(p))
                .map(|(b, _)| b);
            if hit != st.hover {
                st.hover = hit;
                let _ = st.draw(hwnd);
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut track);
            0
        }
        WM_MOUSELEAVE => {
            let mut st = cell.borrow_mut();
            st.hover = None;
            st.down = None;
            let _ = st.draw(hwnd);
            0
        }
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let mut st = cell.borrow_mut();
            let p = shell::point(l);
            st.down = st
                .buttons()
                .into_iter()
                .find(|(_, r)| r.contains(p))
                .map(|(b, _)| b);
            st.hover = st.down;
            let _ = st.draw(hwnd);
            0
        }
        WM_LBUTTONUP => {
            let (clicked, path, tray) = {
                let mut st = cell.borrow_mut();
                let p = shell::point(l);
                let hit = st
                    .buttons()
                    .into_iter()
                    .find(|(_, r)| r.contains(p))
                    .map(|(b, _)| b);
                (
                    hit.filter(|b| Some(*b) == st.down.take()),
                    st.path.clone(),
                    st.tray,
                )
            };
            ReleaseCapture();
            if let Some(btn) = clicked {
                match btn {
                    DoneBtn::CopyFile => {
                        let s = path.display().to_string();
                        if let Ok(reply) = crate::tools::clipboard::monitor::write_files(&[&s]) {
                            let _ = reply.recv();
                            let mut st = cell.borrow_mut();
                            st.copied = true;
                            let _ = st.draw(hwnd);
                        }
                    }
                    DoneBtn::OpenDir => {
                        if let Err(error) = system::reveal(tray, &path.display().to_string()) {
                            show_error(hwnd, &error);
                        }
                    }
                    DoneBtn::Play => {
                        if let Err(error) = system::open(tray, &path.display().to_string()) {
                            show_error(hwnd, &error);
                        }
                    }
                    DoneBtn::Close => {
                        KillTimer(hwnd, 1);
                        ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn draw_play_triangle(s: &Surface, r: Area, dpi: u32, ink: u32) {
    let scale = dpi as f32 / 96.0;
    let cx = r.x as f32 + r.w as f32 / 2.0 + 1.0 * scale;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let half_h = 5.5 * scale;
    let half_w = 4.5 * scale;
    GdiFlush();
    let px = std::slice::from_raw_parts_mut(s.bits, (s.w * s.h * 4) as usize);
    for y in r.y.max(0)..(r.y + r.h).min(s.h) {
        for x in r.x.max(0)..(r.x + r.w).min(s.w) {
            let fx = x as f32 + 0.5 - cx;
            let fy = (y as f32 + 0.5 - cy).abs();
            if fx >= -half_w - 1.0 && fx <= half_w + 1.0 && fy <= half_h + 1.0 {
                let right_limit = half_w * (1.0 - fy / half_h);
                let d_left = -half_w - fx;
                let d_slope = (fx - right_limit) * 0.78;
                let d = d_left.max(d_slope);
                let a = coverage(d);
                if a > 0.0 {
                    let off = ((y * s.w + x) * 4) as usize;
                    blend_alpha(&mut px[off..off + 4], ink, a);
                }
            }
        }
    }
}

unsafe fn draw_popover_arrow(
    s: &Surface,
    pop: Area,
    arrow_x: i32,
    below: bool,
    h: i32,
    dpi: u32,
) {
    let half = h as f32;
    let stroke = px(1, dpi).max(1) as f32;
    GdiFlush();
    let px_buf = std::slice::from_raw_parts_mut(s.bits, (s.w * s.h * 4) as usize);
    let (y0, y1) = if below {
        (pop.y - h, pop.y + 1)
    } else {
        (pop.y + pop.h - 1, pop.y + pop.h + h)
    };
    for y in y0.max(0)..y1.min(s.h) {
        let dy = if below {
            (y - (pop.y - h)) as f32 + 0.5
        } else {
            ((pop.y + pop.h + h) - y) as f32 - 0.5
        };
        let span = (dy / h as f32) * half;
        for x in (arrow_x - h - 2).max(0)..(arrow_x + h + 3).min(s.w) {
            let dx = (x as f32 + 0.5 - arrow_x as f32).abs();
            let dist = (dx - span) * 0.707;
            let fill_a = coverage(dist);
            if fill_a > 0.0 {
                let off = ((y * s.w + x) * 4) as usize;
                blend_alpha(&mut px_buf[off..off + 4], WHITE, fill_a);
                let on_seam = if below { y < pop.y } else { y >= pop.y + pop.h };
                if on_seam {
                    let edge_a = (coverage(dist) - coverage(dist + stroke)).max(0.0);
                    if edge_a > 0.0 {
                        blend_alpha(&mut px_buf[off..off + 4], BORDER_SUBTLE, edge_a);
                    }
                }
            }
        }
    }
}

unsafe fn present_alpha(hwnd: HWND, s: &Surface, at: Option<POINT>, alpha: u8) -> Result<()> {
    let size = SIZE { cx: s.w, cy: s.h };
    let source = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    if UpdateLayeredWindow(
        hwnd,
        null_mut(),
        at.as_ref().map_or(null(), |p| p),
        &size,
        s.dc,
        &source,
        0,
        &blend,
        ULW_ALPHA,
    ) == 0
    {
        return Err(format!(
            "无法更新透明窗口：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

unsafe fn enum_monitors() -> Vec<Rect> {
    unsafe extern "system" fn cb(
        mon: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        let list = &mut *(data as *mut Vec<Rect>);
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut info) != 0 {
            let r = info.rcMonitor;
            list.push(Rect {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            });
        }
        1
    }
    let mut list = Vec::new();
    EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(cb),
        &mut list as *mut Vec<Rect> as LPARAM,
    );
    let _ = size_of::<*mut c_void>();
    list
}
