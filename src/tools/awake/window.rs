use super::{Awake, Choice};
use crate::{
    app::tray,
    core::{
        binding::Action,
        config::{Config, Tab},
        win::*,
    },
    tools::{
        clipboard::{
            codec::Entry,
            service::{self, Library, Snapshot, StoreReply},
            window as history,
        },
        record::{RecordPhase, RecordStatus},
    },
    ui::{
        controls::*,
        icons,
        shell::{self, Layer},
    },
};
use std::{
    cell::RefCell,
    sync::{mpsc, Arc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::System::{
    SystemInformation::GetSystemTimeAsFileTime,
    Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;

const ANIMATION: usize = 1;
const CLIPBOARD_TIMER: usize = 2;
const FILETIME_UNIX_OFFSET: u64 = 116_444_736_000_000_000;
const CLASS: &str = "KeyMint.Awake";
const DURATIONS: [Choice; 7] = [
    Choice::Minutes(15),
    Choice::Minutes(30),
    Choice::Minutes(60),
    Choice::Minutes(120),
    Choice::Minutes(240),
    Choice::Minutes(480),
    Choice::Forever,
];
const LABELS: [&str; 8] = [
    "15分钟",
    "30分钟",
    "1小时",
    "2小时",
    "4小时",
    "8小时",
    "∞",
    "直到…",
];

pub struct Window {
    hwnd: HWND,
    view: Box<RefCell<View>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Tab(Tab),
    Tool(Action),
    RecordPause,
    RecordStop,
    Master,
    Display,
    Duration(usize),
    Time(usize),
    History,
    Clip(u64),
    Star(u64),
    Settings,
    Quit,
}

struct View {
    tray: HWND,
    layer: Layer,
    active: bool,
    display: bool,
    selected: Choice,
    countdown: Option<String>,
    record: Option<RecordStatus>,
    choices: Vec<(String, SystemTime)>,
    hover: Option<Hit>,
    down: Option<Hit>,
    master_motion: Motion,
    display_motion: Motion,
    tab: Tab,
    tab_origin: f32,
    tab_start: Instant,
    library: Library,
    clipboard: Arc<Snapshot>,
    clip_read: Option<(u64, StoreReply<Entry>)>,
    clip_write: Option<(u64, mpsc::Receiver<Result<u32>>)>,
    clip_feedback: Option<(u64, Instant, bool)>,
    expired: bool,
}

struct Motion {
    from: f32,
    to: f32,
    start: Instant,
    duration: f32,
}

impl Motion {
    fn new(duration: f32) -> Self {
        Self {
            from: 0.,
            to: 0.,
            start: Instant::now(),
            duration,
        }
    }

    fn progress(&self) -> f32 {
        self.start.elapsed().as_secs_f32() / self.duration
    }

    fn value(&self) -> f32 {
        self.from + (self.to - self.from) * ease_out(self.progress())
    }

    fn change(&mut self, on: bool) -> bool {
        let to = f32::from(on);
        if self.to == to {
            return false;
        }
        self.from = self.value();
        self.to = to;
        self.start = Instant::now();
        true
    }

    fn running(&self) -> bool {
        self.from != self.to && self.progress() < 1.
    }
}

fn receive<T>(reply: &mpsc::Receiver<Result<T>>) -> Option<Result<T>> {
    match reply.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err("剪贴板后台任务已停止。".into())),
    }
}

impl View {
    fn feedback(&mut self, id: u64, ok: bool) {
        self.clip_feedback = Some((id, Instant::now() + Duration::from_millis(600), ok));
    }

    fn clipboard_tick(&mut self) -> bool {
        let snapshot = self.library.snapshot();
        let mut dirty = snapshot.generation != self.clipboard.generation;
        if snapshot.store_id != self.clipboard.store_id {
            self.clip_read = None;
            self.clip_write = None;
            self.clip_feedback = None;
            self.down = None;
        }
        if dirty {
            self.clipboard = snapshot;
        }
        if let Some((id, result)) = self
            .clip_read
            .as_ref()
            .and_then(|(id, r)| receive(r).map(|v| (*id, v)))
        {
            self.clip_read = None;
            match result.and_then(|entry| self.library.replay(entry)) {
                Ok(reply) => self.clip_write = Some((id, reply)),
                Err(error) => {
                    eprintln!("{error}");
                    self.feedback(id, false);
                    dirty = true;
                }
            }
        }
        if let Some((id, result)) = self
            .clip_write
            .as_ref()
            .and_then(|(id, r)| receive(r).map(|v| (*id, v)))
        {
            self.clip_write = None;
            self.feedback(id, result.is_ok());
            if let Err(error) = result {
                eprintln!("{error}");
            }
            dirty = true;
        }
        if self
            .clip_feedback
            .is_some_and(|(_, until, _)| until <= Instant::now())
        {
            self.clip_feedback = None;
            dirty = true;
        }
        dirty
    }

    unsafe fn animate(&self, hwnd: HWND) {
        SetTimer(hwnd, ANIMATION, 16, None);
    }

    fn tab_position(&self) -> f32 {
        let target = self.tab as u8 as f32;
        self.tab_origin
            + (target - self.tab_origin) * ease_out(self.tab_start.elapsed().as_secs_f32() / 0.15)
    }

    fn base_buttons(&self) -> impl Iterator<Item = (Hit, crate::core::gfx::Area)> + '_ {
        let r = |x, y, w, h| self.layer.local(x, y, w, h);
        let tools = [
            Action::Capture,
            Action::Ocr,
            Action::Color,
            Action::Launcher,
            Action::Desktop,
            Action::Lock,
        ];
        let common = [
            (Hit::Tab(Tab::Tools), r(12, 12, 105, 28)),
            (Hit::Tab(Tab::Awake), r(117, 12, 105, 28)),
            (Hit::Tab(Tab::Clipboard), r(222, 12, 106, 28)),
            (Hit::Settings, r(10, 314, 155, 34)),
            (Hit::Quit, r(175, 314, 155, 34)),
        ];
        let mut buttons = Vec::from(common);
        match self.tab {
            Tab::Tools => {
                buttons.extend(tools.into_iter().enumerate().map(|(i, action)| {
                    (
                        Hit::Tool(action),
                        r(10 + 110 * (i % 3) as i32, 50 + 68 * (i / 3) as i32, 100, 60),
                    )
                }));
                if let Some(rec) = &self.record {
                    if matches!(rec.phase, RecordPhase::Recording | RecordPhase::Paused) {
                        buttons.push((Hit::RecordPause, r(202, 203, 56, 30)));
                        buttons.push((Hit::RecordStop, r(264, 203, 56, 30)));
                    } else if rec.phase == RecordPhase::Prepare {
                        buttons.push((Hit::RecordStop, r(256, 203, 64, 30)));
                    }
                } else {
                    buttons.push((Hit::Tool(Action::Record), r(10, 188, 320, 60)));
                }
            }
            Tab::Awake => {
                buttons.extend([
                    (Hit::Master, r(278, 63, 40, 22)),
                    (Hit::Display, r(278, 201, 40, 22)),
                ]);
                buttons.extend((0..8).map(|i| {
                    (
                        Hit::Duration(i),
                        r(10 + 82 * (i % 4) as i32, 106 + 40 * (i / 4) as i32, 74, 32),
                    )
                }));
            }
            Tab::Clipboard => {
                buttons.push((Hit::History, r(254, 55, 64, 24)));
                for (i, (row, _)) in self.clipboard.recent.iter().enumerate() {
                    let y = 90 + i as i32 * 40;
                    buttons.push((Hit::Star(row.id), r(288, y + 6, 22, 24)));
                    buttons.push((Hit::Clip(row.id), r(22, y, 296, 36)));
                }
            }
        }
        buttons.into_iter()
    }

    fn time_panel(&self) -> crate::core::gfx::Area {
        self.layer.local(68, 56, 216, 234)
    }

    fn time_buttons(&self) -> impl Iterator<Item = crate::core::gfx::Area> + '_ {
        (0..self.choices.len()).map(|i| self.layer.local(80, 87 + i as i32 * 32, 192, 32))
    }

    fn hit(&self, p: (i32, i32)) -> Option<Hit> {
        self.base_buttons()
            .filter(|_| self.choices.is_empty())
            .chain(
                self.time_buttons()
                    .enumerate()
                    .map(|(i, area)| (Hit::Time(i), area)),
            )
            .find_map(|(hit, area)| area.contains(p).then_some(hit))
    }

    unsafe fn draw(&self, hwnd: HWND) -> Result<()> {
        let l = &self.layer;
        let s = &l.frame;
        let d = l.dpi;
        let r = |x, y, w, h| l.local(x, y, w, h);
        l.reset();
        let edge = 0xFFD9E4E1;
        let track = 0xFFEDF3F1;
        let tint = 0xFFE3F4F0;
        shape(s, l.area, px(12, d), 0xFFF5F8F7, edge, d);
        shape(s, r(10, 10, 320, 32), px(16, d), track, 0, d);
        let capsule = r(
            12 + (self.tab_position() * 105.).round() as i32,
            12,
            105,
            28,
        );
        shadow(s, capsule, capsule.h / 2, d, &[(1, 2, 0, 0x1A14201E)]);
        shape(s, capsule, capsule.h / 2, WHITE, 0, d);
        shape(s, r(10, 304, 320, 1), 0, 0xFFE4ECEA, 0, d);
        let label = |x, y, w, h, name: &str, color, size, bold, center| {
            text(s, r(x, y, w, h), name, color, size, bold, center, d)
        };
        match self.tab {
            Tab::Tools => {
                let pins = crate::tools::capture::pin::count();
                if let Some(rec) = &self.record {
                    shape(s, r(10, 188, 320, 60), px(12, d), WHITE, 0xFFDC3545, d);
                    let dot_color = if rec.phase == RecordPhase::Paused {
                        0xFFE88B38
                    } else {
                        0xFFDC3545
                    };
                    shape(s, r(24, 213, 10, 10), px(5, d), dot_color, 0, d);
                    let title = match rec.phase {
                        RecordPhase::Prepare => "正在选择录屏区域…".into(),
                        RecordPhase::Countdown => "即将开始录屏…".into(),
                        RecordPhase::Recording => format!(
                            "正在录制 {:02}:{:02}",
                            rec.elapsed_secs / 60,
                            rec.elapsed_secs % 60
                        ),
                        RecordPhase::Paused => format!(
                            "已暂停 {:02}:{:02}",
                            rec.elapsed_secs / 60,
                            rec.elapsed_secs % 60
                        ),
                        RecordPhase::Finalizing => "正在保存录屏…".into(),
                    };
                    label(44, 198, 152, 22, &title, INK, 13, true, false);
                    label(
                        44,
                        220,
                        152,
                        18,
                        &format!("格式：{}", rec.format.label()),
                        SECONDARY,
                        11,
                        false,
                        false,
                    );
                }
                shape(s, r(10, 262, 320, 28), px(8, d), track, 0, d);
                shape(
                    s,
                    r(22, 273, 6, 6),
                    px(3, d),
                    if pins > 0 { TEAL } else { HINT },
                    0,
                    d,
                );
                shape(
                    s,
                    r(183, 273, 6, 6),
                    px(3, d),
                    if self.active { TEAL } else { HINT },
                    0,
                    d,
                );
                shape(s, r(170, 269, 1, 14), 0, edge, 0, d);
                label(
                    34,
                    262,
                    120,
                    28,
                    &format!("贴图 {pins} 张"),
                    SECONDARY,
                    12,
                    false,
                    false,
                );
                label(
                    195,
                    262,
                    123,
                    28,
                    if self.active {
                        "防休眠 开"
                    } else {
                        "防休眠 关"
                    },
                    SECONDARY,
                    12,
                    false,
                    false,
                );
            }
            Tab::Awake => {
                for y in [52, 190] {
                    shape(s, r(10, y, 320, 44), px(12, d), WHITE, edge, d);
                }
                label(22, 54, 235, 23, "保持唤醒", INK, 14, true, false);
                label(22, 75, 235, 17, "阻止系统自动休眠", HINT, 11, false, false);
                label(22, 192, 235, 23, "同时保持屏幕常亮", INK, 14, true, false);
                label(
                    22,
                    213,
                    235,
                    17,
                    "仅在保持唤醒期间生效",
                    HINT,
                    11,
                    false,
                    false,
                );
                shape(s, r(10, 244, 320, 50), px(12, d), track, 0, d);
                if let Some(left) = &self.countdown {
                    digits(s, r(10, 245, 320, 33), left, TEAL, 28, d);
                } else {
                    label(
                        10,
                        245,
                        320,
                        33,
                        if self.active {
                            "∞"
                        } else if self.expired {
                            "已停止"
                        } else {
                            "未启用"
                        },
                        if self.active { TEAL } else { HINT },
                        22,
                        true,
                        true,
                    );
                }
                label(10, 276, 320, 16, "剩余时间", HINT, 11, false, true);
            }
            Tab::Clipboard => {
                shape(s, r(10, 52, 320, 30), px(6, d), track, 0, d);
                shape(s, r(10, 81, 320, 1), 0, 0xFFE4ECEA, 0, d);
                history::progress(
                    s,
                    r(22, 65, 72, 4),
                    d,
                    self.clipboard.used_bytes,
                    self.clipboard.limit_bytes,
                );
                label(
                    102,
                    52,
                    148,
                    30,
                    &service::space(self.clipboard.used_bytes, self.clipboard.limit_bytes),
                    SECONDARY,
                    12,
                    false,
                    false,
                );
                if self.clipboard.recent.is_empty() {
                    shape(s, r(60, 152, 220, 72), px(12, d), track, 0, d);
                    icon(s, r(158, 161, 24, 24), d, icons::CLIP, HINT);
                    label(60, 186, 220, 26, "暂无剪贴板记录", HINT, 12, false, true);
                }
                for (i, (row, thumb)) in self.clipboard.recent.iter().enumerate() {
                    let y = 90 + i as i32 * 40;
                    let area = r(22, y, 296, 36);
                    let hover =
                        matches!(self.hover, Some(Hit::Clip(id) | Hit::Star(id)) if id == row.id);
                    let feedback = self
                        .clip_feedback
                        .filter(|(id, until, _)| *id == row.id && *until > Instant::now());
                    shadow(s, area, px(8, d), d, &[(1, 2, 0, 0x0F14201E)]);
                    shape(
                        s,
                        area,
                        px(8, d),
                        if feedback.is_some() {
                            tint
                        } else if hover {
                            track
                        } else {
                            WHITE
                        },
                        0,
                        d,
                    );
                    history::mini(s, r(32, y + 10, 16, 16), d, row, thumb.as_deref());
                    let (summary, color) = match feedback {
                        Some((_, _, true)) => ("已复制", TEAL),
                        Some((_, _, false)) => ("复制失败", 0xFFB4453A),
                        None => (row.summary.as_str(), INK),
                    };
                    label(58, y, 228, 36, summary, color, 13, false, false);
                    history::star(s.dc, r(292, y + 10, 16, 16), d, row.starred);
                }
            }
        }
        for (hit, area) in self.base_buttons() {
            let hover = self.hover == Some(hit);
            let down = hover && self.down == Some(hit);
            let accent = if down { TEAL_PRESSED } else { TEAL };
            match hit {
                Hit::Tab(tab) => {
                    let active = self.tab == tab;
                    if hover && !active {
                        shape(s, area, area.h / 2, 0x142A8C85, 0, d);
                    }
                    let (title, glyph) = match tab {
                        Tab::Tools => ("快捷工具", icons::GRID),
                        Tab::Awake => ("保持唤醒", icons::CLOCK),
                        Tab::Clipboard => ("近期剪贴板", icons::CLIP),
                    };
                    let color = if active { TEAL } else { SECONDARY };
                    let offset = if tab == Tab::Clipboard { 7 } else { 13 };
                    let x = area.x - l.area.x;
                    let glyph_area = crate::core::gfx::Area {
                        x: l.area.x + x + px(offset, d),
                        w: px(16, d),
                        ..area
                    };
                    icon(s, glyph_area, d, glyph, color);
                    text(
                        s,
                        crate::core::gfx::Area {
                            x: glyph_area.x + px(22, d),
                            w: px(70, d),
                            ..area
                        },
                        title,
                        color,
                        13,
                        active,
                        false,
                        d,
                    );
                }
                Hit::Tool(Action::Record) => {
                    shape(
                        s,
                        area,
                        px(12, d),
                        if hover { tint } else { WHITE },
                        if hover { accent } else { edge },
                        d,
                    );
                    icon(
                        s,
                        crate::core::gfx::Area {
                            x: area.x + px(16, d),
                            w: px(28, d),
                            ..area
                        },
                        d,
                        icons::RECORD,
                        accent,
                    );
                    text(
                        s,
                        crate::core::gfx::Area {
                            x: area.x + px(54, d),
                            y: area.y + px(10, d),
                            w: px(180, d),
                            h: px(22, d),
                        },
                        "屏幕录制",
                        INK,
                        13,
                        true,
                        false,
                        d,
                    );
                    text(
                        s,
                        crate::core::gfx::Area {
                            x: area.x + px(54, d),
                            y: area.y + px(31, d),
                            w: px(210, d),
                            h: px(18, d),
                        },
                        "选区或全屏录制 MP4 / GIF",
                        HINT,
                        11,
                        false,
                        false,
                        d,
                    );
                }
                Hit::RecordPause => {
                    let paused = self
                        .record
                        .as_ref()
                        .is_some_and(|r| r.phase == RecordPhase::Paused);
                    shape(
                        s,
                        area,
                        px(14, d),
                        if hover { tint } else { track },
                        if hover { accent } else { edge },
                        d,
                    );
                    text(
                        s,
                        area,
                        if paused { "继续" } else { "暂停" },
                        if paused { TEAL } else { INK },
                        12,
                        true,
                        true,
                        d,
                    );
                }
                Hit::RecordStop => {
                    shape(
                        s,
                        area,
                        px(14, d),
                        if hover { 0xFFC82333 } else { 0xFFDC3545 },
                        0,
                        d,
                    );
                    text(s, area, "停止", WHITE, 12, true, true, d);
                }
                Hit::Tool(action) => {
                    shape(
                        s,
                        area,
                        px(12, d),
                        if hover { tint } else { WHITE },
                        if hover { accent } else { edge },
                        d,
                    );
                    icon(
                        s,
                        crate::core::gfx::Area {
                            y: area.y + px(10, d),
                            h: px(22, d),
                            ..area
                        },
                        d,
                        icons::action(action),
                        accent,
                    );
                    text(
                        s,
                        crate::core::gfx::Area {
                            y: area.y + px(35, d),
                            h: px(18, d),
                            ..area
                        },
                        action.name(),
                        INK,
                        12,
                        false,
                        true,
                        d,
                    );
                }
                Hit::History => {
                    text(
                        s,
                        area,
                        "全部历史",
                        if hover { 0xFF34A099 } else { TEAL },
                        12,
                        false,
                        true,
                        d,
                    );
                    if hover {
                        shape(s, r(262, 75, 48, 1), 0, 0xFF34A099, 0, d);
                    }
                }
                Hit::Clip(_) | Hit::Star(_) => {}
                Hit::Master | Hit::Display => toggle(
                    s,
                    area,
                    if hit == Hit::Master {
                        self.master_motion.value()
                    } else {
                        self.display_motion.value()
                    },
                    hover,
                    d,
                ),
                Hit::Duration(i) => {
                    let selected = self.active
                        && (DURATIONS.get(i) == Some(&self.selected)
                            || (i == 7 && matches!(self.selected, Choice::Until(_))));
                    shape(
                        s,
                        area,
                        area.h / 2,
                        if selected || hover { tint } else { track },
                        if selected || hover { accent } else { 0 },
                        d,
                    );
                    text(
                        s,
                        area,
                        LABELS[i],
                        if selected { TEAL } else { SECONDARY },
                        13,
                        selected,
                        true,
                        d,
                    );
                }
                Hit::Settings | Hit::Quit => {
                    let action = if hit == Hit::Settings {
                        Action::Settings
                    } else {
                        Action::Quit
                    };
                    shape(
                        s,
                        area,
                        px(8, d),
                        if hover { tint } else { track },
                        if hover { accent } else { edge },
                        d,
                    );
                    let color = if hover { accent } else { SECONDARY };
                    icon(
                        s,
                        crate::core::gfx::Area {
                            x: area.x + px(54, d),
                            w: px(16, d),
                            ..area
                        },
                        d,
                        icons::action(action),
                        color,
                    );
                    text(
                        s,
                        crate::core::gfx::Area {
                            x: area.x + px(76, d),
                            w: px(68, d),
                            ..area
                        },
                        action.name(),
                        color,
                        13,
                        false,
                        false,
                        d,
                    );
                }
                Hit::Time(_) => unreachable!(),
            }
        }
        if !self.choices.is_empty() {
            let panel = self.time_panel();
            shadow(s, panel, px(10, d), d, &WINDOW_SHADOW);
            shape(s, panel, px(10, d), WHITE, SOFT, d);
            text(s, r(80, 65, 190, 20), "直到", HINT, 12, false, false, d);
            for (i, area) in self.time_buttons().enumerate() {
                let hover = self.hover == Some(Hit::Time(i));
                let selected = self.active && self.selected == Choice::Until(self.choices[i].1);
                shape(
                    s,
                    area,
                    px(8, d),
                    if selected {
                        0x242A8C85
                    } else if hover {
                        0x142A8C85
                    } else {
                        WHITE
                    },
                    0,
                    d,
                );
                text(
                    s,
                    area,
                    &self.choices[i].0,
                    if selected { TEAL } else { SECONDARY },
                    13,
                    false,
                    true,
                    d,
                );
            }
        }
        shell::present(hwnd, s, None)
    }
}

fn future_times() -> Vec<(String, SystemTime)> {
    let mut ft: FILETIME = unsafe { zeroed() };
    unsafe {
        GetSystemTimeAsFileTime(&mut ft);
    }
    let now = u64::from(ft.dwHighDateTime) << 32 | u64::from(ft.dwLowDateTime);
    let minute = 600_000_000;
    ((now / minute + 1)..)
        .filter_map(|n| {
            let ticks = n * minute;
            let ft = FILETIME {
                dwLowDateTime: ticks as u32,
                dwHighDateTime: (ticks >> 32) as u32,
            };
            let mut utc: SYSTEMTIME = unsafe { zeroed() };
            let mut local: SYSTEMTIME = unsafe { zeroed() };
            unsafe {
                assert_ne!(FileTimeToSystemTime(&ft, &mut utc), 0);
                assert_ne!(SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local), 0);
            }
            (local.wMinute % 30 == 0).then(|| {
                (
                    format!("{:02}:{:02}", local.wHour, local.wMinute),
                    UNIX_EPOCH + Duration::from_secs((ticks - FILETIME_UNIX_OFFSET) / 10_000_000),
                )
            })
        })
        .take(6)
        .collect()
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(l as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
    }
    let view = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<View>;
    if view.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let cell = &*view;
    match msg {
        WM_NCHITTEST => {
            let mut p: POINT = zeroed();
            (p.x, p.y) = shell::point(l);
            ScreenToClient(hwnd, &mut p);
            let v = cell.borrow();
            if !v.layer.area.contains((p.x, p.y)) {
                HTTRANSPARENT as isize
            } else {
                HTCLIENT as isize
            }
        }
        WM_MOUSEMOVE => {
            let mut v = cell.borrow_mut();
            let hit = v.hit(shell::point(l));
            if hit != v.hover {
                v.hover = hit;
                redraw(hwnd, &v);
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
        WM_MOUSELEAVE | WM_CAPTURECHANGED => {
            let mut v = cell.borrow_mut();
            v.hover = None;
            v.down = None;
            redraw(hwnd, &v);
            0
        }
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let mut v = cell.borrow_mut();
            v.down = v.hit(shell::point(l));
            v.hover = v.down;
            redraw(hwnd, &v);
            0
        }
        WM_LBUTTONUP => {
            let (hit, owner) = {
                let mut v = cell.borrow_mut();
                let hit = v.hit(shell::point(l));
                (hit.filter(|hit| Some(*hit) == v.down.take()), v.tray)
            };
            ReleaseCapture();
            match hit {
                Some(Hit::Tab(tab)) => {
                    PostMessageW(owner, tray::CHANGE_TAB, tab as usize, 0);
                }
                Some(Hit::Tool(action)) => tray::post(owner, action),
                Some(Hit::RecordPause) => {
                    PostMessageW(owner, tray::RECORD_ACTION, 1, 0);
                }
                Some(Hit::RecordStop) => {
                    PostMessageW(owner, tray::RECORD_ACTION, 2, 0);
                }
                Some(Hit::History) => tray::post(owner, Action::Clipboard),
                Some(Hit::Star(id)) => {
                    let v = cell.borrow();
                    if let Err(error) = v.library.star((v.clipboard.store_id, id)) {
                        show_error(hwnd, &error);
                    }
                }
                Some(Hit::Clip(id)) => {
                    let mut v = cell.borrow_mut();
                    if v.clip_read.is_none() && v.clip_write.is_none() {
                        match v.library.detail((v.clipboard.store_id, id)) {
                            Ok(recv) => v.clip_read = Some((id, recv)),
                            Err(error) => {
                                eprintln!("{error}");
                                v.feedback(id, false);
                                redraw(hwnd, &v);
                            }
                        }
                    }
                }
                Some(Hit::Master) => {
                    PostMessageW(owner, tray::AWAKE_ACTION, 0, 0);
                }
                Some(Hit::Display) => {
                    PostMessageW(owner, tray::AWAKE_ACTION, 1, 0);
                }
                Some(Hit::Duration(i)) if i < 7 => {
                    PostMessageW(owner, tray::AWAKE_ACTION, 2 + i, 0);
                }
                Some(Hit::Duration(_))
                    if cell.borrow().active
                        && matches!(cell.borrow().selected, Choice::Until(_)) =>
                {
                    PostMessageW(owner, tray::AWAKE_ACTION, 9, 0);
                }
                Some(Hit::Duration(_)) => {
                    let mut v = cell.borrow_mut();
                    v.choices = future_times();
                    redraw(hwnd, &v);
                }
                Some(Hit::Time(i)) => {
                    let time = {
                        let mut v = cell.borrow_mut();
                        let time = v.choices[i].1;
                        v.choices.clear();
                        time
                    };
                    let seconds = time.duration_since(UNIX_EPOCH).unwrap().as_secs();
                    PostMessageW(owner, tray::AWAKE_ACTION, 10, seconds as isize);
                }
                Some(Hit::Settings) => {
                    tray::post(owner, Action::Settings);
                }
                Some(Hit::Quit) => {
                    tray::post(owner, Action::Quit);
                }
                None => {
                    let mut v = cell.borrow_mut();
                    if !v.choices.is_empty() && !v.time_panel().contains(shell::point(l)) {
                        v.choices.clear();
                        redraw(hwnd, &v);
                    }
                }
            }
            0
        }
        WM_KEYDOWN if w == VK_ESCAPE as usize => {
            let mut v = cell.borrow_mut();
            if v.choices.is_empty() {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            } else {
                v.choices.clear();
                redraw(hwnd, &v);
            }
            0
        }
        WM_TIMER if w == ANIMATION => {
            let v = cell.borrow();
            redraw(hwnd, &v);
            if !v.master_motion.running()
                && !v.display_motion.running()
                && v.tab_start.elapsed().as_millis() >= 150
            {
                KillTimer(hwnd, ANIMATION);
            }
            0
        }
        WM_TIMER if w == CLIPBOARD_TIMER => {
            let mut v = cell.borrow_mut();
            if v.clipboard_tick() && v.tab == Tab::Clipboard {
                redraw(hwnd, &v);
            }
            0
        }
        WM_CLOSE => {
            KillTimer(hwnd, ANIMATION);
            KillTimer(hwnd, CLIPBOARD_TIMER);
            {
                let mut v = cell.borrow_mut();
                v.clip_read.take();
                v.clip_write.take();
                v.clip_feedback.take();
            }
            cell.borrow_mut().choices.clear();
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_ACTIVATE if w as u16 == WA_INACTIVE as u16 => {
            PostMessageW(hwnd, WM_APP + 1, 0, 0);
            0
        }
        msg if msg == WM_APP + 1 => {
            if GetForegroundWindow() != hwnd {
                let owner = cell.borrow().tray;
                PostMessageW(owner, tray::POPUP_BLUR, 0, 0);
            }
            0
        }
        WM_DPICHANGED => 0,
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn redraw(hwnd: HWND, v: &View) {
    if let Err(e) = v.draw(hwnd) {
        eprintln!("{e}");
        PostMessageW(v.tray, tray::RENDER_ERROR, 0, 0);
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
}

impl Window {
    pub unsafe fn new(owner: HWND, library: Library) -> Result<Self> {
        shell::register(CLASS, Some(proc))?;
        let layer = Layer::new(340, 358, 96)?;
        let mut view = Box::new(RefCell::new(View {
            tray: owner,
            layer,
            active: false,
            display: false,
            selected: Choice::Forever,
            countdown: None,
            record: None,
            choices: Vec::new(),
            hover: None,
            down: None,
            master_motion: Motion::new(0.14),
            display_motion: Motion::new(0.14),
            tab: Tab::Tools,
            tab_origin: 0.,
            tab_start: Instant::now(),
            clipboard: library.snapshot(),
            library,
            clip_read: None,
            clip_write: None,
            clip_feedback: None,
            expired: false,
        }));
        let (width, height) = {
            let v = view.borrow();
            (v.layer.frame.w, v.layer.frame.h)
        };
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            wide(CLASS).as_ptr(),
            wide(TITLE).as_ptr(),
            WS_POPUP,
            0,
            0,
            width,
            height,
            owner,
            null_mut(),
            GetModuleHandleW(null()),
            (&mut *view as *mut RefCell<View>).cast(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "无法打开保持唤醒窗口：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { hwnd, view })
    }

    pub unsafe fn hide(&self) {
        SendMessageW(self.hwnd, WM_CLOSE, 0, 0);
    }

    pub unsafe fn visible(&self) -> bool {
        IsWindowVisible(self.hwnd) != 0
    }

    pub unsafe fn show(&self, anchor: RECT, tab: Tab) -> Result<()> {
        let monitor = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
        let (work, bounds, dpi) = shell::monitor(monitor)?;
        let mut v = self.view.borrow_mut();
        if v.layer.dpi != dpi {
            v.layer = Layer::new(px(340, dpi), px(358, dpi), dpi)?;
        }
        v.clipboard = v.library.snapshot();
        v.tab = tab;
        v.tab_origin = tab as u8 as f32;
        v.hover = None;
        v.down = None;
        let frame = &v.layer.frame;
        let m = v.layer.area.x;
        let gap = px(8, dpi);
        let cx = (anchor.left + anchor.right) / 2;
        let cy = (anchor.top + anchor.bottom) / 2;
        let edges = [
            (work.bottom < bounds.bottom, (bounds.bottom - cy).abs()),
            (work.top > bounds.top, (cy - bounds.top).abs()),
            (work.left > bounds.left, (cx - bounds.left).abs()),
            (work.right < bounds.right, (bounds.right - cx).abs()),
        ];
        let edge = edges
            .iter()
            .enumerate()
            .min_by_key(|(_, (reserved, distance))| (!*reserved, *distance))
            .unwrap()
            .0;
        let (x, y) = match edge {
            1 => (cx - frame.w / 2, anchor.bottom + gap - m),
            2 => (anchor.right + gap - m, cy - frame.h / 2),
            3 => (anchor.left - gap - frame.w + m, cy - frame.h / 2),
            _ => (cx - frame.w / 2, anchor.top - gap - frame.h + m),
        };
        SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            x.clamp(work.left, (work.right - frame.w).max(work.left)),
            y.clamp(work.top, (work.bottom - frame.h).max(work.top)),
            frame.w,
            frame.h,
            SWP_NOACTIVATE,
        );
        v.draw(self.hwnd)?;
        drop(v);
        if SetTimer(self.hwnd, CLIPBOARD_TIMER, 40, None) == 0 {
            return Err("无法启动近期剪贴板刷新计时器。".into());
        }
        ShowWindow(self.hwnd, SW_SHOW);
        SetForegroundWindow(self.hwnd);
        Ok(())
    }

    pub unsafe fn set_tab(&self, tab: Tab) -> Result<()> {
        let mut v = self.view.borrow_mut();
        v.tab_origin = v.tab_position();
        v.tab_start = Instant::now();
        v.tab = tab;
        v.animate(self.hwnd);
        v.draw(self.hwnd)
    }

    pub fn tab(&self) -> Tab {
        self.view.borrow().tab
    }

    pub unsafe fn refresh(
        &self,
        engine: &Awake,
        config: &Config,
        record: Option<RecordStatus>,
    ) -> Result<()> {
        let display = config.display;
        let mut v = self.view.borrow_mut();
        let active = engine.active();
        let visible = IsWindowVisible(self.hwnd) != 0;
        if visible {
            let changed = v.master_motion.change(active) | v.display_motion.change(display);
            if changed {
                v.animate(self.hwnd);
            }
        } else {
            v.master_motion.from = f32::from(active);
            v.master_motion.to = f32::from(active);
            v.display_motion.from = f32::from(display);
            v.display_motion.to = f32::from(display);
        }
        v.expired = engine.expired();
        let countdown = engine.countdown();
        let dirty = v.active != active
            || v.display != display
            || v.selected != engine.last
            || v.countdown != countdown
            || v.record != record;
        v.active = active;
        v.display = display;
        v.selected = engine.last;
        v.countdown = countdown;
        v.record = record;
        if visible && (dirty || v.tab == Tab::Tools) {
            v.draw(self.hwnd)?;
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

pub fn duration(index: usize) -> Choice {
    DURATIONS[index]
}
