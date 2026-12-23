//! 灵键快速剪辑原生 Win32 界面（非模态单例，独立于录屏）。
//! 作者：yangyang
//!
//! 严格复用 `import`、`timeline`、`assets`、`effects`、`preview`、`export` 既有实现：
//! - 窗口默认 1120×720，最小 620×470，可缩放、支持 DPI 变化，打开期间不阻塞托盘与热键。
//! - 纯画面剪辑，当前倍速按钮，锚定 288px 宽紧凑变速浮层（0.1×–10× 对数滑条，1× 居中，
//!   双击滑条或点复位回到 1×，实时显示片段及全片时长，Esc/点外保留，一拖一撤销历史）。
//! - 单轨缩略图时间轴支持缩放、排序、分割、删除、拖剪、80 步撤销重做、播放定位逐帧。
//! - 裁剪、截帧、每段最多 3 处马赛克（第 4 处拒绝且保留原有遮挡；渲染失败不显示原图）。
//! - 导出支持 MP4/MOV 与 30/60 fps（默认 MP4 30 fps），带时间戳默认文件名，不覆盖已有目标。

#![cfg(windows)]

use super::{
    assets::{AssetSession, AssetTable, SystemMediaOpener},
    effects::{render_frame, Canvas, FrameLayout, EXPORT_CANVAS},
    export::{
        start_export, CancelToken, ExportError, ExportFormat, ExportProgress, ExportReport,
        ExportRequest, ExportSettings, ExportStage,
    },
    import::{ImportError, ImportJob},
    preview::{Preview, PreviewConfig, PreviewDisplay, PreviewState},
    reader::BgraFrame,
    timeline::{
        FrameRate, NormRect, Rational, SegmentId, SourceId, Timeline, TimelineError, TrimSide,
        MAX_MOSAICS,
    },
};
use crate::{
    core::{gfx::*, win::*},
    shape::{distance, inset},
    stroke::Stroke,
    ui::theme::rgb,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
};
use windows_sys::Win32::{
    Graphics::Gdi::{
        CreateFontW, DeleteObject, DrawTextW, GdiFlush, InvalidateRect, SelectObject, SetBkMode,
        SetTextColor, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
        DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE,
        FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS, SRCCOPY, TRANSPARENT,
    },
    System::SystemInformation::GetLocalTime,
    UI::{
        Input::KeyboardAndMouse::{
            GetFocus, GetKeyState, ReleaseCapture, SetCapture, VK_BACK, VK_CONTROL, VK_DELETE,
            VK_ESCAPE, VK_LEFT, VK_RIGHT, VK_SHIFT, VK_SPACE,
        },
        Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
        WindowsAndMessaging::{
            ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
            GetClassNameW, GetClientRect, GetWindowLongPtrW, IsIconic, IsWindow, KillTimer,
            LoadCursorW, PostMessageW, RegisterClassW, SetForegroundWindow, SetTimer,
            SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW,
            GWLP_USERDATA, IDC_ARROW, MINMAXINFO, MSG, MSGFLT_ALLOW, SWP_NOACTIVATE, SWP_NOZORDER,
            SW_RESTORE, SW_SHOW, WM_APP, WM_CLOSE, WM_COPYDATA, WM_CREATE, WM_DESTROY,
            WM_DPICHANGED, WM_DROPFILES, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN,
            WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
            WM_SIZE, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW, WS_CLIPCHILDREN, WS_EX_ACCEPTFILES,
            WS_OVERLAPPEDWINDOW,
        },
    },
};

// ── 常量与色板（对齐 keymint-quick-clip.html） ───────────────────────────────

const CLASS_NAME: &str = "KeyMint.QuickClip";
const WINDOW_TITLE: &str = "灵键 KeyMint · 快速剪辑";
const WM_QC_NOTIFY: u32 = WM_APP + 41;
const WM_QC_THUMB: u32 = WM_APP + 43;
const WM_QC_EXPORT: u32 = WM_APP + 44;
const TIMER_POLL: usize = 1;

const DEFAULT_W: i32 = 1120;
const DEFAULT_H: i32 = 720;
const MIN_W: i32 = 620;
const MIN_H: i32 = 470;
const SPEED_POP_W: i32 = 288;
const SPEED_POP_H: i32 = 118;
const SIDE_W: i32 = 308;
const MAX_CAPTURED_FRAMES: usize = 6;
const THUMB_W: u32 = 96;
const THUMB_H: u32 = 54;
const SPEED_TICKS: [f64; 7] = [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0];
const C_CHROME: u32 = 0xEEF4F2;
const C_CONTENT: u32 = 0xF5F8F7;
const C_WHITE: u32 = 0xFFFFFF;
const C_LINE: u32 = 0xD9E4E1;
const C_LINE_SOFT: u32 = 0xE4ECEA;
const C_HAIR: u32 = 0xEEF3F2;
const C_TEAL: u32 = 0x2A8C85;
const C_TEAL_HOVER: u32 = 0x34A099;
const C_INK: u32 = 0x14201E;
const C_SEC: u32 = 0x4E5F5C;
const C_HINT: u32 = 0x8A9A97;
const C_DIS: u32 = 0xB4C0BE;
const C_BTN: u32 = 0xEDF3F1;
const C_BTN_HOVER: u32 = 0xE3F4F0;
const C_BTN_ON_BORDER: u32 = 0xBFE0DC;
const C_PV_BG: u32 = 0xE4EAE9;
const C_ERR: u32 = 0xAD2929;
const C_ERR_BG: u32 = 0xFBEAEA;
const C_ROW_HOVER: u32 = 0xF7FBFA;

thread_local! {
    static INSTANCE: RefCell<Option<HWND>> = const { RefCell::new(None) };
}

// ── 细线图标（与原型 stroke 定义一致） ───────────────────────────────────────

const IC_PLUS: &[Stroke] = &[Stroke::Line((-5., 0.), (5., 0.)), Stroke::Line((0., -5.), (0., 5.))];
const IC_SPLIT: &[Stroke] = &[
    Stroke::Line((0., -6.), (0., 6.)),
    Stroke::Line((-3.5, -2.5), (-6., 0.)),
    Stroke::Line((-6., 0.), (-3.5, 2.5)),
    Stroke::Line((3.5, -2.5), (6., 0.)),
    Stroke::Line((6., 0.), (3.5, 2.5)),
];
const IC_TRASH: &[Stroke] = &[
    Stroke::Line((-5., -3.5), (5., -3.5)),
    Stroke::Line((-2., -5.5), (2., -5.5)),
    Stroke::Line((-4., -3.5), (-3.2, 5.5)),
    Stroke::Line((-3.2, 5.5), (3.2, 5.5)),
    Stroke::Line((3.2, 5.5), (4., -3.5)),
];
const IC_TIN: &[Stroke] = &[
    Stroke::Line((-4.5, -5.5), (-4.5, 5.5)),
    Stroke::Line((-1.5, 0.), (5., 0.)),
    Stroke::Line((2.5, -2.5), (5., 0.)),
    Stroke::Line((5., 0.), (2.5, 2.5)),
];
const IC_TOUT: &[Stroke] = &[
    Stroke::Line((4.5, -5.5), (4.5, 5.5)),
    Stroke::Line((1.5, 0.), (-5., 0.)),
    Stroke::Line((-2.5, -2.5), (-5., 0.)),
    Stroke::Line((-5., 0.), (-2.5, 2.5)),
];
const IC_UNDO: &[Stroke] = &[
    Stroke::Line((-5., -1.5), (-2.2, -4.3)),
    Stroke::Line((-5., -1.5), (-2.2, 1.3)),
    Stroke::Line((-5., -1.5), (1.5, -1.5)),
    Stroke::Arc((1.5, 1.8), 3.3, -std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2),
    Stroke::Line((-1., 5.1), (1.5, 5.1)),
];
const IC_REDO: &[Stroke] = &[
    Stroke::Line((5., -1.5), (2.2, -4.3)),
    Stroke::Line((5., -1.5), (2.2, 1.3)),
    Stroke::Line((5., -1.5), (-1.5, -1.5)),
    Stroke::Arc((-1.5, 1.8), 3.3, std::f32::consts::FRAC_PI_2, 3.0 * std::f32::consts::FRAC_PI_2),
    Stroke::Line((1., 5.1), (-1.5, 5.1)),
];
const IC_CROP: &[Stroke] = &[
    Stroke::Line((-3.5, -5.5), (-3.5, 3.5)),
    Stroke::Line((-3.5, 3.5), (5.5, 3.5)),
    Stroke::Line((-5.5, -3.5), (3.5, -3.5)),
    Stroke::Line((3.5, -3.5), (3.5, 5.5)),
];
const IC_MOSAIC: &[Stroke] = &[
    Stroke::Line((-5., -5.), (-1., -5.)),
    Stroke::Line((-1., -5.), (-1., -1.)),
    Stroke::Line((-1., -1.), (-5., -1.)),
    Stroke::Line((-5., -1.), (-5., -5.)),
    Stroke::Line((1., -5.), (5., -5.)),
    Stroke::Line((5., -5.), (5., -1.)),
    Stroke::Line((5., -1.), (1., -1.)),
    Stroke::Line((1., -1.), (1., -5.)),
    Stroke::Line((-5., 1.), (-1., 1.)),
    Stroke::Line((-1., 1.), (-1., 5.)),
    Stroke::Line((-1., 5.), (-5., 5.)),
    Stroke::Line((-5., 5.), (-5., 1.)),
    Stroke::Line((1., 1.), (5., 1.)),
    Stroke::Line((5., 1.), (5., 5.)),
    Stroke::Line((5., 5.), (1., 5.)),
    Stroke::Line((1., 5.), (1., 1.)),
];
const IC_CAMERA: &[Stroke] = &[
    Stroke::Line((-6., -2.5), (-3., -2.5)),
    Stroke::Line((-3., -2.5), (-1.8, -4.5)),
    Stroke::Line((-1.8, -4.5), (1.8, -4.5)),
    Stroke::Line((1.8, -4.5), (3., -2.5)),
    Stroke::Line((3., -2.5), (6., -2.5)),
    Stroke::Line((6., -2.5), (6., 5.)),
    Stroke::Line((6., 5.), (-6., 5.)),
    Stroke::Line((-6., 5.), (-6., -2.5)),
    Stroke::Circle((0., 1.2), 2.3),
];
const IC_EXPORT: &[Stroke] = &[
    Stroke::Line((0., 2.5), (0., -5.)),
    Stroke::Line((-3., -2.), (0., -5.)),
    Stroke::Line((0., -5.), (3., -2.)),
    Stroke::Line((-5., 2.), (-5., 5.)),
    Stroke::Line((-5., 5.), (5., 5.)),
    Stroke::Line((5., 5.), (5., 2.)),
];
const IC_PLAY: &[Stroke] = &[
    Stroke::Line((-3., -4.8), (4.5, 0.)),
    Stroke::Line((4.5, 0.), (-3., 4.8)),
    Stroke::Line((-3., 4.8), (-3., -4.8)),
];
const IC_PAUSE: &[Stroke] = &[Stroke::Line((-2.5, -4.5), (-2.5, 4.5)), Stroke::Line((2.5, -4.5), (2.5, 4.5))];
const IC_PREV: &[Stroke] = &[
    Stroke::Line((-4., -4.5), (-4., 4.5)),
    Stroke::Line((3.5, -4.5), (-2.5, 0.)),
    Stroke::Line((-2.5, 0.), (3.5, 4.5)),
];
const IC_NEXT: &[Stroke] = &[
    Stroke::Line((4., -4.5), (4., 4.5)),
    Stroke::Line((-3.5, -4.5), (2.5, 0.)),
    Stroke::Line((2.5, 0.), (-3.5, 4.5)),
];
const IC_STEP_BACK: &[Stroke] = &[
    Stroke::Line((2.5, -4.2), (-2.5, 0.)),
    Stroke::Line((-2.5, 0.), (2.5, 4.2)),
];
const IC_STEP_FWD: &[Stroke] = &[
    Stroke::Line((-2.5, -4.2), (2.5, 0.)),
    Stroke::Line((2.5, 0.), (-2.5, 4.2)),
];
const IC_UP: &[Stroke] = &[Stroke::Line((-3.5, 2.), (0., -2.)), Stroke::Line((0., -2.), (3.5, 2.))];
const IC_DOWN: &[Stroke] = &[Stroke::Line((-3.5, -2.), (0., 2.)), Stroke::Line((0., 2.), (3.5, -2.))];

// ── 公开生命周期 API ─────────────────────────────────────────────────────────

const WM_COPYGLOBALDATA: u32 = 0x0049;

/// 仅对快速剪辑窗口开启文件拖放消息过滤（兼容管理员提权运行下资源管理器拖入），不放宽全局安全策略。
unsafe fn enable_window_file_drop(hwnd: HWND) {
    DragAcceptFiles(hwnd, 1);
    for msg in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
        let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, null_mut());
    }
}

/// 判断焦点是否位于可编辑输入框（保护 Delete / Backspace 不误删片段）。
unsafe fn focus_is_text_input() -> bool {
    let focused = GetFocus();
    if focused.is_null() {
        return false;
    }
    let mut class = [0u16; 64];
    let len = GetClassNameW(focused, class.as_mut_ptr(), class.len() as i32);
    if len <= 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&class[..len as usize]);
    name.eq_ignore_ascii_case("Edit") || name.eq_ignore_ascii_case("RichEdit20W")
}

/// 判断快捷键是否应触发删除（纯逻辑，供宿主回归测试）。
fn should_delete_on_key(
    vk: u16,
    is_repeat: bool,
    ctrl: bool,
    shift: bool,
    has_selection: bool,
    speed_open: bool,
    focus_in_input: bool,
) -> bool {
    (vk == VK_DELETE || vk == VK_BACK)
        && !is_repeat
        && !ctrl
        && !shift
        && has_selection
        && !speed_open
        && !focus_in_input
}

/// 轨道单击语义：片段上只选中不跳播放头，时间尺才定位。
fn should_seek_on_timeline_click(is_ruler: bool) -> bool {
    is_ruler
}

/// 从资源管理器 HDROP 解析路径，保留拖入顺序；空路径或失败可见。
unsafe fn collect_dropped_paths(hdrop: HDROP) -> (Vec<PathBuf>, usize) {
    let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
    let mut paths = Vec::with_capacity(count as usize);
    let mut failed = 0usize;
    for i in 0..count {
        let len = DragQueryFileW(hdrop, i, null_mut(), 0);
        if len == 0 {
            failed += 1;
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
        if copied == 0 {
            failed += 1;
            continue;
        }
        paths.push(PathBuf::from(OsString::from_wide(&buf[..copied as usize])));
    }
    (paths, failed)
}

/// 打开或激活单例非模态快速剪辑窗口；不阻塞托盘与热键，也不联动录屏。
pub(crate) unsafe fn open(_owner: HWND) -> Result<()> {
    if let Some(existing) = INSTANCE.with(|slot| *slot.borrow()) {
        if IsWindow(existing) != 0 {
            if IsIconic(existing) != 0 {
                ShowWindow(existing, SW_RESTORE);
            } else {
                ShowWindow(existing, SW_SHOW);
            }
            SetForegroundWindow(existing);
            return Ok(());
        }
        INSTANCE.with(|slot| *slot.borrow_mut() = None);
    }

    let class = wide(CLASS_NAME);
    let hinstance = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        lpszClassName: class.as_ptr(),
        ..zeroed()
    };
    RegisterClassW(&wc);

    let dpi = GetDpiForSystem().max(96);
    let mut work: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
    let work_w = (work.right - work.left).max(px(MIN_W, dpi));
    let work_h = (work.bottom - work.top).max(px(MIN_H, dpi));
    let w = px(DEFAULT_W, dpi).min((work_w - 32).max(px(MIN_W, dpi)));
    let h = px(DEFAULT_H, dpi).min((work_h - 32).max(px(MIN_H, dpi)));
    let x = work.left + (work_w - w) / 2;
    let y = work.top + (work_h - h) / 2;

    let hwnd = CreateWindowExW(
        WS_EX_ACCEPTFILES,
        class.as_ptr(),
        wide(WINDOW_TITLE).as_ptr(),
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        x,
        y,
        w,
        h,
        null_mut(),
        null_mut(),
        hinstance,
        null(),
    );
    if hwnd.is_null() {
        return Err(format!("无法创建快速剪辑窗口：{}", std::io::Error::last_os_error()));
    }
    enable_window_file_drop(hwnd);
    INSTANCE.with(|slot| *slot.borrow_mut() = Some(hwnd));
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    Ok(())
}

/// 关闭快速剪辑窗口并释放预览/导入/导出资源。
pub(crate) unsafe fn close() {
    let hwnd = INSTANCE.with(|slot| slot.borrow_mut().take());
    if let Some(hwnd) = hwnd {
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
    }
}

/// 在托盘消息循环中处理快速剪辑窗口快捷键，不阻塞其他窗口。
pub(crate) unsafe fn handle_message(msg: &MSG) -> bool {
    let Some(root) = INSTANCE.with(|slot| *slot.borrow()) else {
        return false;
    };
    if IsWindow(root) == 0 || msg.hwnd != root {
        return false;
    }
    if msg.message == WM_KEYDOWN || msg.message == WM_SYSKEYDOWN {
        let vk = msg.wParam as u16;
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        let shift = GetKeyState(VK_SHIFT as i32) < 0;
        if ctrl && (vk == b'Z' as u16 || vk == b'Y' as u16) {
            let ptr = GetWindowLongPtrW(root, GWLP_USERDATA) as *mut AppState;
            if !ptr.is_null() {
                if vk == b'Y' as u16 || shift {
                    (*ptr).do_redo();
                } else {
                    (*ptr).do_undo();
                }
                InvalidateRect(root, null(), 0);
            }
            return true;
        }
        if vk == VK_SPACE || vk == VK_ESCAPE || vk == VK_LEFT || vk == VK_RIGHT {
            let ptr = GetWindowLongPtrW(root, GWLP_USERDATA) as *mut AppState;
            if !ptr.is_null() {
                (*ptr).handle_key(vk);
                InvalidateRect(root, null(), 0);
            }
            return true;
        }
        if vk == VK_DELETE || vk == VK_BACK {
            let is_repeat = (msg.lParam & (1 << 30)) != 0;
            let ptr = GetWindowLongPtrW(root, GWLP_USERDATA) as *mut AppState;
            if !ptr.is_null()
                && should_delete_on_key(
                    vk,
                    is_repeat,
                    ctrl,
                    shift,
                    (*ptr).timeline.selected_segment().is_some(),
                    (*ptr).speed_open,
                    focus_is_text_input(),
                )
            {
                (*ptr).do_delete();
                InvalidateRect(root, null(), 0);
                return true;
            }
            // 无选中/长按/输入框时不误删，直接吞掉重复的 Delete/Backspace 防止系统蜂鸣。
            return true;
        }
    }
    false
}

// ── 工具函数 ─────────────────────────────────────────────────────────────────

fn status_bar_height(dpi: u32) -> i32 {
    // 11px 字体 + 上下各留足够内边距与 1px 顶边框间距（100%/125%/150% DPI 均不压线）
    px(30, dpi)
}

fn export_panel_height(dpi: u32) -> i32 {
    // 8(上内边距)+26(格式)+26(帧率)+20(输出信息)+28(按钮)+6(间距)+4(进度条)+4(间距)+22(状态文字)+8(下内边距) = 152
    px(152, dpi)
}

fn side_panel_heights(side_h: i32, head_h: i32, dpi: u32) -> (i32, i32, i32) {
    let export_h = export_panel_height(dpi).min(side_h.max(0));
    let remaining = (side_h - head_h - export_h).max(0);
    let frames_h = if remaining >= px(108, dpi) {
        px(66, dpi)
    } else if remaining >= px(46, dpi) {
        px(46, dpi)
    } else {
        0
    };
    let list_h = (remaining - frames_h).max(0);
    (list_h, frames_h, export_h)
}

fn px(logical: i32, dpi: u32) -> i32 {
    (logical as f64 * dpi as f64 / 96.0).round() as i32
}

fn color_rgb(hex: u32) -> u32 {
    let r = ((hex >> 16) & 0xFF) as u8;
    let g = ((hex >> 8) & 0xFF) as u8;
    let b = (hex & 0xFF) as u8;
    rgb(r, g, b)
}

fn t_to_speed_hundredths(t: f64) -> u64 {
    let clamped = t.clamp(0.0, 1.0);
    let raw = 10.0_f64.powf(clamped * 2.0 - 1.0);
    let hundredths = (raw * 100.0).round().clamp(10.0, 1000.0) as u64;
    hundredths
}

fn speed_to_t(speed: f64) -> f64 {
    let s = speed.clamp(0.1, 10.0);
    ((s.log10() + 1.0) / 2.0).clamp(0.0, 1.0)
}

fn speed_rational(hundredths: u64) -> Rational {
    Rational::new(hundredths.clamp(10, 1000) as i128, 100).unwrap_or_else(|_| Rational::from_u64(1))
}

fn format_tc(secs: f64) -> String {
    let s = secs.max(0.0);
    let mins = (s / 60.0).floor() as u64;
    let rem = s - mins as f64 * 60.0;
    format!("{mins:02}:{rem:05.2}")
}

fn format_dur(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.2}s")
    } else {
        format_tc(secs)
    }
}

fn format_rate(speed: &Rational) -> String {
    format!("{:.2}×", speed.as_f64())
}

fn timestamp_filename(prefix: &str, ext: &str) -> String {
    let mut st = unsafe { zeroed() };
    unsafe { GetLocalTime(&mut st) };
    format!(
        "{prefix}_{:04}{:02}{:02}_{:02}{:02}{:02}.{ext}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

fn norm_to_rational(fraction: f64, duration: &Rational) -> Rational {
    let f = fraction.clamp(0.0, 1.0);
    let scaled = (f * 1_000_000.0).round() as i128;
    let factor = Rational::new(scaled, 1_000_000).unwrap_or_else(|_| Rational::zero());
    duration.checked_mul(&factor).unwrap_or_else(|_| Rational::zero())
}

fn is_playhead_inside_selected(timeline: &Timeline) -> bool {
    let Some(seg) = timeline.selected_segment() else {
        return false;
    };
    let Some(loc) = timeline.locate(timeline.playhead()) else {
        return false;
    };
    if loc.segment.id != seg.id {
        return false;
    }
    let edge = Rational::new(1, 5).expect("0.2s");
    let left = loc.source_time.checked_sub(&seg.src_in);
    let right = seg.src_out.checked_sub(&loc.source_time);
    matches!((left, right), (Ok(l), Ok(r)) if l > edge && r > edge)
}

fn open_video_dialog(owner: HWND) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let filter: Vec<u16> = "视频文件 (*.mp4;*.mov;*.mkv;*.m4v;*.avi;*.wmv)\0*.mp4;*.mov;*.mkv;*.m4v;*.avi;*.wmv\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = wide("选择要追加的视频片段");
    let mut dlg: OPENFILENAMEW = unsafe { zeroed() };
    dlg.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    dlg.hwndOwner = owner;
    dlg.lpstrFilter = filter.as_ptr();
    dlg.lpstrFile = buffer.as_mut_ptr();
    dlg.nMaxFile = buffer.len() as u32;
    dlg.lpstrTitle = title.as_ptr();
    dlg.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut dlg) } == 0 {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(PathBuf::from(OsString::from_wide(&buffer[..end])))
}

fn save_file_dialog(owner: HWND, default_name: &str, filter_text: &str, def_ext: &str) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let initial = wide(default_name);
    let copy_len = initial.len().min(buffer.len());
    buffer[..copy_len].copy_from_slice(&initial[..copy_len]);
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let ext = wide(def_ext);
    let title = wide("选择保存位置");
    let mut dlg: OPENFILENAMEW = unsafe { zeroed() };
    dlg.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    dlg.hwndOwner = owner;
    dlg.lpstrFilter = filter.as_ptr();
    dlg.lpstrFile = buffer.as_mut_ptr();
    dlg.nMaxFile = buffer.len() as u32;
    dlg.lpstrDefExt = ext.as_ptr();
    dlg.lpstrTitle = title.as_ptr();
    dlg.Flags = OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR;
    if unsafe { GetSaveFileNameW(&mut dlg) } == 0 {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(PathBuf::from(OsString::from_wide(&buffer[..end])))
}

fn save_png(path: &Path, bgra: &[u8], width: u32, height: u32) -> std::result::Result<(), String> {
    let file = fs::File::create(path).map_err(|e| format!("无法创建 PNG 文件：{e}"))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("写入 PNG 文件头失败：{e}"))?;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for px in bgra.chunks_exact(4) {
        rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("写入 PNG 像素失败：{e}"))
}

// ── 缩略图后台解码器 ──────────────────────────────────────────────────────────

#[derive(Clone, Hash, Eq, PartialEq)]
struct ThumbKey {
    source_id: SourceId,
    time_100ms: i64,
}

struct ThumbRequest {
    key: ThumbKey,
    table: Arc<AssetTable>,
    source_time: Rational,
}

struct ThumbResult {
    key: ThumbKey,
    bgra: Vec<u8>,
}

struct ThumbWorker {
    tx: Sender<ThumbRequest>,
    rx: Receiver<ThumbResult>,
    pending: HashSet<ThumbKey>,
}

impl ThumbWorker {
    fn spawn(hwnd: HWND) -> Self {
        let hwnd_val = hwnd as isize;
        let (req_tx, req_rx) = mpsc::channel::<ThumbRequest>();
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();
        std::thread::Builder::new()
            .name("keymint-qc-thumbs".into())
            .spawn(move || {
                let mut session: Option<(usize, AssetSession<SystemMediaOpener>)> = None;
                let mut frame = BgraFrame::default();
                while let Ok(req) = req_rx.recv() {
                    let table_ptr = Arc::as_ptr(&req.table) as usize;
                    if session.as_ref().is_none_or(|(ptr, _)| *ptr != table_ptr) {
                        session = Some((table_ptr, AssetSession::new(Arc::clone(&req.table))));
                    }
                    let Some((_, sess)) = session.as_mut() else {
                        continue;
                    };
                    if sess.frame_at(req.key.source_id, &req.source_time, &mut frame).is_ok()
                        && frame.width > 0
                        && frame.height > 0
                    {
                        let bgra = downscale_bgra(&frame, THUMB_W, THUMB_H);
                        let _ = res_tx.send(ThumbResult { key: req.key, bgra });
                        unsafe {
                            PostMessageW(hwnd_val as HWND, WM_QC_THUMB, 0, 0);
                        }
                    }
                }
            })
            .ok();
        Self {
            tx: req_tx,
            rx: res_rx,
            pending: HashSet::new(),
        }
    }

    fn request(&mut self, key: ThumbKey, table: Arc<AssetTable>, source_time: Rational) {
        if self.pending.len() >= 24 || !self.pending.insert(key.clone()) {
            return;
        }
        let _ = self.tx.send(ThumbRequest {
            key,
            table,
            source_time,
        });
    }

    fn drain(&mut self, cache: &mut HashMap<ThumbKey, Vec<u8>>) -> bool {
        let mut updated = false;
        while let Ok(res) = self.rx.try_recv() {
            self.pending.remove(&res.key);
            if cache.len() > 240 {
                cache.clear();
            }
            cache.insert(res.key, res.bgra);
            updated = true;
        }
        updated
    }
}

fn downscale_bgra(src: &BgraFrame, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];
    let stride = src.stride as usize;
    for y in 0..dst_h {
        let sy = (y as u64 * src.height as u64 / dst_h as u64).min(src.height.saturating_sub(1) as u64) as usize;
        for x in 0..dst_w {
            let sx = (x as u64 * src.width as u64 / dst_w as u64).min(src.width.saturating_sub(1) as u64) as usize;
            let si = sy * stride + sx * 4;
            let di = ((y * dst_w + x) * 4) as usize;
            if si + 4 <= src.bgra.len() {
                out[di..di + 4].copy_from_slice(&src.bgra[si..si + 4]);
            }
        }
    }
    out
}

// ── 后台导出协调器 ───────────────────────────────────────────────────────────

struct ExportUiState {
    progress: ExportProgress,
    done: Option<std::result::Result<ExportReport, String>>,
}

struct ActiveExport {
    cancel: CancelToken,
    state: Arc<Mutex<ExportUiState>>,
}

impl ActiveExport {
    fn start(
        hwnd: HWND,
        timeline: Timeline,
        assets: Arc<AssetTable>,
        output: PathBuf,
        settings: ExportSettings,
    ) -> std::result::Result<Self, String> {
        let cancel = CancelToken::new();
        let state = Arc::new(Mutex::new(ExportUiState {
            progress: ExportProgress {
                stage: ExportStage::Preparing,
                video_frames_done: 0,
                video_frames_total: 0,
                audio_samples_done: 0,
                audio_samples_total: 0,
            },
            done: None,
        }));
        let hwnd_val = hwnd as isize;
        let worker_state = Arc::clone(&state);
        let worker_cancel = cancel.clone();
        std::thread::Builder::new()
            .name("keymint-qc-export-ui".into())
            .spawn(move || {
                let result = (|| -> std::result::Result<ExportReport, ExportError> {
                    let req = ExportRequest::new(&timeline, assets, &output, settings)?;
                    let prog_state = Arc::clone(&worker_state);
                    let handle = start_export(req, worker_cancel, move |p| {
                        if let Ok(mut guard) = prog_state.lock() {
                            guard.progress = p;
                        }
                        unsafe {
                            PostMessageW(hwnd_val as HWND, WM_QC_EXPORT, 0, 0);
                        }
                    })?;
                    handle.join()
                })();
                if let Ok(mut guard) = worker_state.lock() {
                    guard.done = Some(result.map_err(|e| e.to_string()));
                }
                unsafe {
                    PostMessageW(hwnd_val as HWND, WM_QC_EXPORT, 1, 0);
                }
            })
            .map_err(|e| format!("无法启动导出线程：{e}"))?;
        Ok(Self { cancel, state })
    }

    fn cancel(&self) {
        self.cancel.cancel();
    }
}

// ── 布局与命中区域 ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, Eq, PartialEq)]
enum Hit {
    Append,
    Split,
    Delete,
    TrimIn,
    TrimOut,
    SpeedBtn,
    Undo,
    Redo,
    CropMode,
    MosaicMode,
    CaptureFrame,
    ExportTop,
    ModePreset(u8),
    ModeCropReset,
    ModeMosaicClear,
    ModeDone,
    PrevSeg,
    StepBack,
    PlayPause,
    StepFwd,
    NextSeg,
    ZoomOut,
    ZoomIn,
    ZoomFit,
    TimelineRuler,
    TimelineTrack,
    TrimHandle(SegmentId, TrimSide),
    SegRow(SegmentId),
    SegUp(SegmentId),
    SegDown(SegmentId),
    ClearFrames,
    CapturedFrame(usize),
    FmtMp4,
    FmtMov,
    Fps30,
    Fps60,
    ExportGo,
    ExportNote,
    StatusNote,
    SpeedReset,
    SpeedSlider,
    SpeedTick(u64),
    SpeedPopBg,
    PreviewArea,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum EditMode {
    Preview,
    Crop,
    Mosaic,
}

enum DragState {
    Seek,
    Trim {
        id: SegmentId,
        side: TrimSide,
        start_x: i32,
        orig_in: Rational,
        orig_out: Rational,
        speed: Rational,
        per_px_secs: f64,
        span_dur_secs: f64,
    },
    SpeedSlider,
    Crop {
        mode: CropDrag,
        orig: NormRect,
        start_norm: (f64, f64),
    },
    Mosaic {
        start_norm: (f64, f64),
        current: Option<NormRect>,
    },
    Reorder {
        id: SegmentId,
    },
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CropDrag {
    Move,
    Nw,
    N,
    Ne,
    E,
    Se,
    S,
    Sw,
    W,
}

struct CapturedFrame {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    thumb: Vec<u8>,
}

struct BlockLayout {
    id: SegmentId,
    area: Area,
    start_secs: f64,
    end_secs: f64,
}

#[derive(Clone, Copy)]
struct ImageView {
    dx: i32,
    dy: i32,
    dw: i32,
    dh: i32,
    layout: FrameLayout,
}

impl ImageView {
    fn src_to_screen(&self, nx: f64, ny: f64) -> (f64, f64) {
        let sx = self.dx as f64 + nx * self.dw as f64;
        let sy = self.dy as f64 + ny * self.dh as f64;
        (sx, sy)
    }

    fn screen_to_src(&self, px_x: i32, px_y: i32) -> (f64, f64) {
        let nx = (px_x - self.dx) as f64 / (self.dw.max(1) as f64);
        let ny = (px_y - self.dy) as f64 / (self.dh.max(1) as f64);
        (nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0))
    }

    fn full_to_screen(&self, nx: f64, ny: f64) -> (f64, f64) {
        if let Ok((cx, cy)) = self.layout.source_to_canvas(nx, ny) {
            let sx = self.dx as f64 + cx / self.layout.canvas.width.max(1) as f64 * self.dw as f64;
            let sy = self.dy as f64 + cy / self.layout.canvas.height.max(1) as f64 * self.dh as f64;
            (sx, sy)
        } else {
            self.src_to_screen(nx, ny)
        }
    }

    fn screen_to_full(&self, px_x: i32, px_y: i32) -> (f64, f64) {
        let cx = ((px_x - self.dx) as f64 / self.dw.max(1) as f64) * self.layout.canvas.width as f64;
        let cy = ((px_y - self.dy) as f64 / self.dh.max(1) as f64) * self.layout.canvas.height as f64;
        let (nx, ny) = self
            .layout
            .canvas_to_source_clamped(cx, cy)
            .unwrap_or((0.0, 0.0));
        (nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0))
    }
}

struct FontSet {
    regular: HFONT,
    semi: HFONT,
    small: HFONT,
    speed_big: HFONT,
}

impl FontSet {
    unsafe fn new(dpi: u32) -> Self {
        let mk = |logical_pt: i32, weight: i32| -> HFONT {
            CreateFontW(
                -px(logical_pt, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                wide("Microsoft YaHei UI").as_ptr(),
            )
        };
        Self {
            regular: mk(12, FW_NORMAL as i32),
            semi: mk(12, FW_SEMIBOLD as i32),
            small: mk(11, FW_NORMAL as i32),
            speed_big: mk(15, FW_BOLD as i32),
        }
    }
}

impl Drop for FontSet {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.regular);
            DeleteObject(self.semi);
            DeleteObject(self.small);
            DeleteObject(self.speed_big);
        }
    }
}

// ── 应用状态 ─────────────────────────────────────────────────────────────────

struct AppState {
    hwnd: HWND,
    dpi: u32,
    width: i32,
    height: i32,
    surface: Option<Surface>,
    fonts: FontSet,

    timeline: Timeline,
    assets: Arc<AssetTable>,
    preview: Option<Preview>,
    import_queue: VecDeque<PathBuf>,
    active_import: Option<(PathBuf, ImportJob)>,
    thumbs: ThumbWorker,
    thumb_cache: HashMap<ThumbKey, Vec<u8>>,
    captured: Vec<CapturedFrame>,

    mode: EditMode,
    speed_open: bool,
    zoom: f64,
    scroll_x: f64,
    export_format: ExportFormat,
    export_fps: FrameRate,
    export_job: Option<ActiveExport>,
    export_note: String,
    status_msg: String,
    status_err: bool,

    hover: Option<Hit>,
    drag: Option<DragState>,
    hits: Vec<(Area, Hit)>,
    blocks: Vec<BlockLayout>,
    track_area: Area,
    preview_area: Area,
    preview_view: Option<ImageView>,
    speed_btn_area: Area,
    speed_pop_area: Area,
    speed_slider_area: Area,
    crop_edit_draft: Option<NormRect>,
    last_preview_error: Option<String>,
}

impl AppState {
    unsafe fn new(hwnd: HWND) -> Self {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut rc: RECT = zeroed();
        GetClientRect(hwnd, &mut rc);
        let timeline = Timeline::new();
        let assets = Arc::new(AssetTable::new());
        let thumbs = ThumbWorker::spawn(hwnd);
        let fonts = FontSet::new(dpi);
        let mut state = Self {
            hwnd,
            dpi,
            width: (rc.right - rc.left).max(1),
            height: (rc.bottom - rc.top).max(1),
            surface: None,
            fonts,
            timeline,
            assets,
            preview: None,
            import_queue: VecDeque::new(),
            active_import: None,
            thumbs,
            thumb_cache: HashMap::new(),
            captured: Vec::new(),
            mode: EditMode::Preview,
            speed_open: false,
            zoom: 1.0,
            scroll_x: 0.0,
            export_format: ExportFormat::Mp4,
            export_fps: FrameRate::Fps30,
            export_job: None,
            export_note: "仅导出画面 · 无音轨".into(),
            status_msg: "点击「追加片段」或拖入视频文件开始剪辑。".into(),
            status_err: false,
            hover: None,
            drag: None,
            hits: Vec::new(),
            blocks: Vec::new(),
            track_area: Area::default(),
            preview_area: Area::default(),
            preview_view: None,
            speed_btn_area: Area::default(),
            speed_pop_area: Area::default(),
            speed_slider_area: Area::default(),
            crop_edit_draft: None,
            last_preview_error: None,
        };
        state.init_preview();
        state
    }

    fn init_preview(&mut self) {
        let pw = (self.width - px(SIDE_W, self.dpi)).max(320) as u32;
        let ph = (self.height - px(220, self.dpi)).max(180) as u32;
        let config = PreviewConfig {
            audio_enabled: false,
            fps: self.export_fps,
            ..PreviewConfig::default()
        };
        match Preview::new(Arc::clone(&self.assets), &self.timeline, pw, ph, config) {
            Ok(engine) => {
                let hwnd_val = self.hwnd as isize;
                engine.set_notify(Some(Box::new(move || unsafe {
                    PostMessageW(hwnd_val as HWND, WM_QC_NOTIFY, 0, 0);
                })));
                self.preview = Some(engine);
            }
            Err(err) => {
                self.set_error(format!("预览初始化失败：{err}"));
            }
        }
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_err = false;
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.status_msg = msg.into();
        self.status_err = true;
    }

    fn sync_preview_plan(&mut self) {
        if let Some(preview) = &self.preview {
            if let Err(err) = preview.update_plan(&self.timeline, Arc::clone(&self.assets)) {
                self.set_error(format!("更新预览失败：{err}"));
            }
        }
    }

    fn sync_playhead_from_preview(&mut self) {
        if let Some(preview) = &self.preview {
            let snap = preview.snapshot();
            if snap.state == PreviewState::Playing {
                self.timeline.seek(snap.position);
            }
            if let Some(err) = snap.error {
                let msg = err.to_string();
                if self.last_preview_error.as_deref() != Some(msg.as_str()) {
                    self.last_preview_error = Some(msg.clone());
                    self.set_error(format!("预览错误：{msg}"));
                }
            } else {
                self.last_preview_error = None;
            }
        }
    }

    fn pump_import_queue(&mut self) {
        if self.active_import.is_some() {
            return;
        }
        while let Some(path) = self.import_queue.pop_front() {
            match ImportJob::start(&path, None) {
                Ok(job) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let remaining = self.import_queue.len();
                    if remaining > 0 {
                        self.set_status(format!("正在后台扫描「{name}」（队列剩余 {remaining} 个）…"));
                    } else {
                        self.set_status(format!("正在后台扫描「{name}」…"));
                    }
                    self.active_import = Some((path, job));
                    return;
                }
                Err(err) => {
                    self.set_error(format!("无法导入「{}」：{err}", path.display()));
                }
            }
        }
    }

    fn poll_imports(&mut self) {
        let mut changed = false;
        let mut errors = Vec::new();
        if let Some((path, job)) = self.active_import.as_mut() {
            if let Some(result) = job.try_result() {
                let path = path.clone();
                self.active_import = None;
                match result {
                    Ok(imported) => {
                        let mut next_table = AssetTable::new();
                        for entry in self.assets.iter() {
                            let _ = next_table.register(
                                entry.source_id,
                                entry.display_name.clone(),
                                entry.path.clone(),
                            );
                        }
                        if let Err(err) = imported.register(&mut next_table) {
                            errors.push(format!("登记素材「{}」失败：{err}", path.display()));
                        } else {
                            let src = imported.source().clone();
                            let name = src.name.clone();
                            let start = Rational::new(i128::from(imported.first_video_pts_100ns), 10_000_000)
                                .unwrap_or_else(|_| Rational::zero());
                            let end = src.duration.clone();
                            if let Err(err) = self.timeline.append(src, start, end, Rational::from_u64(1)) {
                                errors.push(format!("追加片段「{name}」失败：{err}"));
                            } else {
                                self.assets = Arc::new(next_table);
                                self.sync_preview_plan();
                                if let Some(preview) = &self.preview {
                                    let _ = preview.seek(self.timeline.playhead());
                                }
                                changed = true;
                                self.set_status(format!("已导入并追加「{name}」。"));
                            }
                        }
                    }
                    Err(ImportError::Cancelled) => {}
                    Err(err) => {
                        errors.push(format!("导入「{}」失败：{err}", path.display()));
                    }
                }
            }
        }
        if !errors.is_empty() {
            self.set_error(errors.join("；"));
            changed = true;
        }
        self.pump_import_queue();
        if changed || self.active_import.is_some() {
            unsafe { InvalidateRect(self.hwnd, null(), 0) };
        }
    }

    fn poll_export(&mut self) {
        let mut finished = None;
        if let Some(job) = &self.export_job {
            if let Ok(guard) = job.state.lock() {
                if let Some(done) = guard.done.clone() {
                    finished = Some(done);
                } else {
                    let p = guard.progress;
                    self.export_note = match p.stage {
                        ExportStage::Preparing => "正在准备导出…".into(),
                        ExportStage::EncodingVideo => format!(
                            "正在编码视频 {}/{} 帧…",
                            p.video_frames_done, p.video_frames_total
                        ),
                        ExportStage::EncodingAudio => "正在编码…".into(),
                        ExportStage::Finalizing => "正在完成视频封装…".into(),
                        ExportStage::Remuxing => "正在封装视频…".into(),
                        ExportStage::Publishing => "正在发布成品文件…".into(),
                        #[cfg(test)]
                        ExportStage::Done => "导出完成".into(),
                    };
                }
            }
        }
        if let Some(done) = finished {
            self.export_job = None;
            match done {
                Ok(report) => {
                    let mb = report.file_bytes as f64 / (1024.0 * 1024.0);
                    if report.residual_paths.is_empty() {
                        let msg = format!(
                            "导出完成：{}（{:.2} MB，{} 帧）",
                            report.path.display(),
                            mb,
                            report.video_frames
                        );
                        self.export_note = msg.clone();
                        self.set_status(msg);
                    } else {
                        let msg = format!(
                            "已导出 {}（{:.2} MB），但存在未清理临时文件：{}",
                            report.path.display(),
                            mb,
                            report
                                .residual_paths
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join("；")
                        );
                        self.export_note = msg.clone();
                        self.set_error(msg);
                    }
                }
                Err(err) => {
                    self.export_note = format!("导出失败：{err}");
                    self.set_error(format!("导出失败：{err}"));
                }
            }
        }
    }

    fn start_import_path(&mut self, path: PathBuf) {
        self.import_queue.push_back(path);
        self.pump_import_queue();
    }

    fn enqueue_import_paths(&mut self, paths: Vec<PathBuf>, failed_count: usize) {
        if paths.is_empty() && failed_count > 0 {
            self.set_error(format!("拖入路径读取失败（{failed_count} 项），请重试。"));
            return;
        }
        for path in paths {
            self.import_queue.push_back(path);
        }
        if failed_count > 0 {
            self.set_error(format!("部分拖入路径读取失败（{failed_count} 项），其余已加入导入队列。"));
        }
        self.pump_import_queue();
    }

    fn do_append(&mut self) {
        if let Some(path) = open_video_dialog(self.hwnd) {
            self.start_import_path(path);
        }
    }

    fn do_split(&mut self) {
        if self.timeline.selected_segment().is_none() {
            self.set_status("请先选中要分割的片段。");
            return;
        }
        if !is_playhead_inside_selected(&self.timeline) {
            self.set_status("播放头不在所选片段内部（需距两端 >0.2s），未分割任何片段。");
            return;
        }
        match self.timeline.split() {
            Ok(_) => {
                self.sync_preview_plan();
                self.set_status("已在播放头处分割，前后自动衔接。");
            }
            Err(err) => self.set_error(format!("分割失败：{err}")),
        }
    }

    fn do_delete(&mut self) {
        if self.timeline.selected_segment().is_none() {
            return;
        }
        match self.timeline.delete() {
            Ok(()) => {
                self.sync_preview_plan();
                if let Some(preview) = &self.preview {
                    let _ = preview.seek(self.timeline.playhead());
                }
                self.set_status("已删除片段，前后自动衔接。");
            }
            Err(err) => self.set_error(format!("删除失败：{err}")),
        }
    }

    fn do_trim_edge(&mut self, side: TrimSide) {
        let Some(seg) = self.timeline.selected_segment().cloned() else {
            return;
        };
        let Some(loc) = self.timeline.locate(self.timeline.playhead()) else {
            self.set_status("播放头需位于所选片段内部。");
            return;
        };
        if loc.segment.id != seg.id {
            self.set_status("播放头需位于所选片段内部。");
            return;
        }
        let target = loc.source_time.clone();
        match self.timeline.trim_drag(seg.id, side, target) {
            Ok(()) => {
                self.sync_preview_plan();
                self.set_status(if side == TrimSide::In {
                    "已将播放头设为入点。"
                } else {
                    "已将播放头设为出点。"
                });
            }
            Err(err) => self.set_error(format!("修剪失败：{err}")),
        }
    }

    fn do_speed_set(&mut self, hundredths: u64) {
        let speed = speed_rational(hundredths);
        match self.timeline.set_speed(speed.clone()) {
            Ok(()) => {
                self.sync_preview_plan();
                let seg_dur = self
                    .timeline
                    .selected_segment()
                    .and_then(|s| s.output_duration().ok())
                    .map(|d| d.as_f64())
                    .unwrap_or(0.0);
                self.set_status(format!(
                    "变速 {}：片段 {}，全片 {}。",
                    format_rate(&speed),
                    format_dur(seg_dur),
                    format_dur(self.timeline.total().as_f64())
                ));
            }
            Err(err) => self.set_error(format!("变速失败：{err}")),
        }
    }

    fn do_undo(&mut self) {
        self.close_speed_pop();
        match self.timeline.undo() {
            Ok(true) => {
                self.sync_preview_plan();
                if let Some(preview) = &self.preview {
                    let _ = preview.seek(self.timeline.playhead());
                }
                self.set_status("已撤销。");
            }
            Ok(false) => {}
            Err(err) => self.set_error(format!("撤销失败：{err}")),
        }
    }

    fn do_redo(&mut self) {
        self.close_speed_pop();
        match self.timeline.redo() {
            Ok(true) => {
                self.sync_preview_plan();
                if let Some(preview) = &self.preview {
                    let _ = preview.seek(self.timeline.playhead());
                }
                self.set_status("已重做。");
            }
            Ok(false) => {}
            Err(err) => self.set_error(format!("重做失败：{err}")),
        }
    }

    fn toggle_play(&mut self) {
        let Some(preview) = &self.preview else {
            return;
        };
        let snap = preview.snapshot();
        if snap.state == PreviewState::Playing {
            if let Err(err) = preview.pause() {
                self.set_error(format!("暂停失败：{err}"));
            }
        } else {
            if self.timeline.segments().is_empty() {
                return;
            }
            if let Err(err) = preview.play() {
                self.set_error(format!("播放失败：{err}"));
            }
        }
    }

    fn step_frame(&mut self, delta: i32) {
        let Some(preview) = &self.preview else {
            return;
        };
        match preview.step_frame(delta) {
            Ok(()) => {
                let pos = preview.snapshot().position;
                self.timeline.seek(pos);
            }
            Err(err) => self.set_error(format!("逐帧定位失败：{err}")),
        }
    }

    fn step_seg(&mut self, dir: i32) {
        let segs = self.timeline.segments();
        if segs.is_empty() {
            return;
        }
        let cur_idx = self
            .timeline
            .locate(self.timeline.playhead())
            .map(|l| l.index)
            .unwrap_or(0);
        let target_idx = (cur_idx as i32 + dir).clamp(0, segs.len() as i32 - 1) as usize;
        let id = segs[target_idx].id;
        let start = self.timeline.spans()[target_idx].start.clone();
        let _ = self.timeline.select(id);
        self.timeline.seek(start.clone());
        if let Some(preview) = &self.preview {
            let _ = preview.seek(&start);
        }
    }

    fn focus_selected(&mut self) {
        let Some(sel) = self.timeline.selected_id() else {
            return;
        };
        let cur_id = self.timeline.locate(self.timeline.playhead()).map(|l| l.segment.id);
        if cur_id == Some(sel) {
            return;
        }
        if let Some(span) = self.timeline.spans().iter().find(|s| s.id == sel) {
            let dur = span.end.checked_sub(&span.start).unwrap_or_else(|_| Rational::zero());
            let offset = dur.checked_mul(&Rational::new(3, 10).unwrap()).unwrap_or_else(|_| Rational::zero());
            let pos = span.start.checked_add(&offset).unwrap_or_else(|_| span.start.clone());
            self.timeline.seek(pos.clone());
            if let Some(preview) = &self.preview {
                let _ = preview.seek(&pos);
            }
        }
    }

    fn capture_frame(&mut self) {
        let Some(loc) = self.timeline.locate(self.timeline.playhead()) else {
            self.set_status("当前无可用画面可截帧。");
            return;
        };
        let seg = loc.segment.clone();
        let source_time = loc.source_time.clone();
        let mut sess = AssetSession::new(Arc::clone(&self.assets));
        let mut raw = BgraFrame::default();
        if let Err(err) = sess.frame_at(seg.source.id(), &source_time, &mut raw) {
            self.set_error(format!("截帧解码失败：{err}"));
            return;
        }
        let canvas = Canvas::new(raw.width.min(1920), raw.height.min(1080)).unwrap_or(EXPORT_CANVAS);
        match render_frame(&raw, &seg, canvas) {
            Ok(rendered) => {
                let thumb = downscale_bgra(&rendered.frame, 60, 34);
                self.captured.insert(
                    0,
                    CapturedFrame {
                        width: rendered.frame.width,
                        height: rendered.frame.height,
                        bgra: rendered.frame.bgra,
                        thumb,
                    },
                );
                if self.captured.len() > MAX_CAPTURED_FRAMES {
                    self.captured.pop();
                }
                self.set_status("已截帧（点击右侧缩略图可保存为 PNG）。");
            }
            Err(err) => {
                self.set_error(format!("截帧渲染失败（未显示原图）：{err}"));
            }
        }
    }

    fn save_captured_frame(&mut self, index: usize) {
        let Some(frame) = self.captured.get(index) else {
            return;
        };
        let default = timestamp_filename("灵键截帧", "png");
        if let Some(path) = save_file_dialog(self.hwnd, &default, "PNG 图片 (*.png)\0*.png\0\0", "png") {
            match save_png(&path, &frame.bgra, frame.width, frame.height) {
                Ok(()) => self.set_status(format!("已保存截帧：{}", path.display())),
                Err(err) => self.set_error(err),
            }
        }
    }

    fn do_export_toggle(&mut self) {
        if let Some(job) = &self.export_job {
            job.cancel();
            self.export_note = "正在取消导出…".into();
            self.set_status("正在取消导出…");
            return;
        }
        if self.timeline.segments().is_empty() {
            self.set_status("时间轴为空，请先追加视频片段。");
            return;
        }
        let (ext, filter) = match self.export_format {
            ExportFormat::Mp4 => ("mp4", "MP4 视频 (*.mp4)\0*.mp4\0\0"),
            ExportFormat::Mov => ("mov", "MOV 视频 (*.mov)\0*.mov\0\0"),
        };
        let default = timestamp_filename("灵键剪辑", ext);
        let Some(path) = save_file_dialog(self.hwnd, &default, filter, ext) else {
            return;
        };
        let settings = ExportSettings {
            format: self.export_format,
            fps: self.export_fps,
            canvas: EXPORT_CANVAS,
        };
        match ActiveExport::start(
            self.hwnd,
            self.timeline_clone(),
            Arc::clone(&self.assets),
            path,
            settings,
        ) {
            Ok(job) => {
                self.export_job = Some(job);
                self.export_note = "正在导出…".into();
                self.set_status("已开始后台导出。");
            }
            Err(err) => {
                self.export_note = format!("无法启动导出：{err}");
                self.set_error(format!("无法启动导出：{err}"));
            }
        }
    }

    fn timeline_clone(&self) -> Timeline {
        let mut copy = Timeline::new();
        for seg in self.timeline.segments() {
            if let Ok(id) = copy.append(
                seg.source.clone(),
                seg.src_in.clone(),
                seg.src_out.clone(),
                seg.speed.clone(),
            ) {
                let _ = copy.select(id);
                if seg.crop.is_some() {
                    let _ = copy.set_crop(seg.crop);
                }
                for m in &seg.mosaic {
                    let _ = copy.add_mosaic(*m);
                }
            }
        }
        copy
    }

    fn open_speed_pop(&mut self) {
        if self.timeline.selected_segment().is_some() {
            self.speed_open = true;
        }
    }

    fn close_speed_pop(&mut self) {
        if matches!(self.drag, Some(DragState::SpeedSlider)) {
            self.finish_drag();
        }
        self.speed_open = false;
    }

    fn toggle_speed_pop(&mut self) {
        if self.speed_open {
            self.close_speed_pop();
        } else {
            self.open_speed_pop();
        }
    }

    fn apply_crop_preset(&mut self, preset: u8) {
        let Some(seg) = self.timeline.selected_segment().cloned() else {
            return;
        };
        let aspect = match preset {
            0 => 16.0 / 9.0,
            1 => 4.0 / 3.0,
            2 => 1.0,
            _ => {
                if seg.crop.is_none() {
                    let _ = self.timeline.set_crop(Some(NormRect {
                        x: 0.1,
                        y: 0.1,
                        w: 0.8,
                        h: 0.8,
                    }));
                    self.sync_preview_plan();
                }
                return;
            }
        };
        let base = 16.0 / 9.0;
        let (w, h) = if aspect > base {
            (1.0, base / aspect)
        } else {
            (aspect / base, 1.0)
        };
        let rect = NormRect {
            x: (1.0 - w) * 0.5,
            y: (1.0 - h) * 0.5,
            w,
            h,
        };
        match self.timeline.set_crop(Some(rect)) {
            Ok(()) => {
                self.sync_preview_plan();
                self.set_status("已应用裁剪比例。");
            }
            Err(err) => self.set_error(format!("裁剪失败：{err}")),
        }
    }

    fn handle_key(&mut self, vk: u16) {
        match vk {
            VK_ESCAPE => {
                if self.speed_open {
                    self.close_speed_pop();
                } else if self.mode != EditMode::Preview {
                    self.mode = EditMode::Preview;
                    self.set_status("已退出编辑模式。");
                }
            }
            VK_SPACE => self.toggle_play(),
            VK_LEFT => self.step_frame(-1),
            VK_RIGHT => self.step_frame(1),
            _ => {}
        }
    }

    fn handle_action(&mut self, hit: Hit) {
        match hit {
            Hit::Append => self.do_append(),
            Hit::Split => self.do_split(),
            Hit::Delete => self.do_delete(),
            Hit::TrimIn => self.do_trim_edge(TrimSide::In),
            Hit::TrimOut => self.do_trim_edge(TrimSide::Out),
            Hit::SpeedBtn => self.toggle_speed_pop(),
            Hit::Undo => self.do_undo(),
            Hit::Redo => self.do_redo(),
            Hit::CropMode => {
                if self.timeline.selected_segment().is_some() {
                    self.mode = if self.mode == EditMode::Crop {
                        EditMode::Preview
                    } else {
                        self.focus_selected();
                        if self.timeline.selected_segment().is_some_and(|s| s.crop.is_none()) {
                            let _ = self.timeline.set_crop(Some(NormRect {
                                x: 0.1,
                                y: 0.1,
                                w: 0.8,
                                h: 0.8,
                            }));
                            self.sync_preview_plan();
                        }
                        EditMode::Crop
                    };
                    self.set_status(if self.mode == EditMode::Crop {
                        "画面裁剪：拖动选框或手柄，完成后点「完成」。"
                    } else {
                        "已退出画面裁剪。"
                    });
                }
            }
            Hit::MosaicMode => {
                if self.timeline.selected_segment().is_some() {
                    self.mode = if self.mode == EditMode::Mosaic {
                        EditMode::Preview
                    } else {
                        self.focus_selected();
                        EditMode::Mosaic
                    };
                    self.set_status(if self.mode == EditMode::Mosaic {
                        "马赛克：在画面上拖拽框选区域（每段最多 3 处）。"
                    } else {
                        "已退出马赛克。"
                    });
                }
            }
            Hit::CaptureFrame => self.capture_frame(),
            Hit::ExportTop | Hit::ExportGo => self.do_export_toggle(),
            Hit::ModePreset(p) => self.apply_crop_preset(p),
            Hit::ModeCropReset => {
                if self.timeline.set_crop(None).is_ok() {
                    self.sync_preview_plan();
                    self.set_status("已复位裁剪。");
                }
            }
            Hit::ModeMosaicClear => {
                if self.timeline.clear_mosaic().is_ok() {
                    self.sync_preview_plan();
                    self.set_status("已清除该段马赛克。");
                }
            }
            Hit::ModeDone => {
                self.mode = EditMode::Preview;
                self.set_status("已退出编辑模式。");
            }
            Hit::PrevSeg => self.step_seg(-1),
            Hit::StepBack => self.step_frame(-1),
            Hit::PlayPause => self.toggle_play(),
            Hit::StepFwd => self.step_frame(1),
            Hit::NextSeg => self.step_seg(1),
            Hit::ZoomOut => {
                self.zoom = (self.zoom / 1.4).max(1.0);
                self.clamp_scroll();
            }
            Hit::ZoomIn => {
                self.zoom = (self.zoom * 1.4).min(8.0);
                self.clamp_scroll();
            }
            Hit::ZoomFit => {
                self.zoom = 1.0;
                self.scroll_x = 0.0;
            }
            Hit::SegUp(id) => {
                if self.timeline.move_segment(id, -1).is_ok() {
                    self.sync_preview_plan();
                    self.set_status("已上移片段。");
                }
            }
            Hit::SegDown(id) => {
                if self.timeline.move_segment(id, 1).is_ok() {
                    self.sync_preview_plan();
                    self.set_status("已下移片段。");
                }
            }
            Hit::ClearFrames => {
                self.captured.clear();
                self.set_status("已清空截帧。");
            }
            Hit::CapturedFrame(idx) => self.save_captured_frame(idx),
            Hit::FmtMp4 => {
                self.export_format = ExportFormat::Mp4;
                self.set_status("导出格式：MP4。");
            }
            Hit::FmtMov => {
                self.export_format = ExportFormat::Mov;
                self.set_status("导出格式：MOV。");
            }
            Hit::Fps30 => {
                self.export_fps = FrameRate::Fps30;
                self.set_status("导出帧率：30 fps。");
            }
            Hit::Fps60 => {
                self.export_fps = FrameRate::Fps60;
                self.set_status("导出帧率：60 fps。");
            }
            Hit::SpeedReset => self.do_speed_set(100),
            Hit::SpeedTick(hundredths) => self.do_speed_set(hundredths),
            Hit::ExportNote => {
                if !self.export_note.is_empty() {
                    let is_err = self.export_note.contains("失败")
                        || self.export_note.contains("残留")
                        || self.export_note.contains("无法");
                    unsafe {
                        let icon = if is_err { MB_ICONERROR } else { MB_ICONINFORMATION };
                        MessageBoxW(
                            self.hwnd,
                            wide(&self.export_note).as_ptr(),
                            wide("导出信息").as_ptr(),
                            icon,
                        );
                    }
                }
            }
            Hit::StatusNote => {
                if !self.status_msg.is_empty() {
                    unsafe {
                        let icon = if self.status_err { MB_ICONERROR } else { MB_ICONINFORMATION };
                        MessageBoxW(
                            self.hwnd,
                            wide(&self.status_msg).as_ptr(),
                            wide("状态详情").as_ptr(),
                            icon,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn clamp_scroll(&mut self) {
        let content_w = self.track_area.w as f64 * self.zoom;
        let max_scroll = (content_w - self.track_area.w as f64).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_scroll);
    }

    fn x_to_out_secs(&self, x: i32) -> f64 {
        let Some(last) = self.blocks.last() else {
            return 0.0;
        };
        if x <= self.blocks[0].area.x {
            return 0.0;
        }
        if x >= last.area.x + last.area.w {
            return last.end_secs;
        }
        for b in &self.blocks {
            if x <= b.area.x + b.area.w {
                let f = ((x - b.area.x) as f64 / b.area.w.max(1) as f64).clamp(0.0, 1.0);
                return b.start_secs + f * (b.end_secs - b.start_secs);
            }
        }
        last.end_secs
    }

    fn out_secs_to_x(&self, secs: f64) -> i32 {
        let Some(first) = self.blocks.first() else {
            return self.track_area.x;
        };
        let last = self.blocks.last().unwrap();
        if secs <= 0.0 {
            return first.area.x;
        }
        if secs >= last.end_secs {
            return last.area.x + last.area.w;
        }
        for b in &self.blocks {
            if secs <= b.end_secs {
                let dur = (b.end_secs - b.start_secs).max(1e-9);
                let f = ((secs - b.start_secs) / dur).clamp(0.0, 1.0);
                return b.area.x + (f * b.area.w as f64).round() as i32;
            }
        }
        last.area.x + last.area.w
    }

    fn seek_from_x(&mut self, x: i32) {
        let total = self.timeline.total();
        if total.is_zero() {
            return;
        }
        let secs = self.x_to_out_secs(x);
        let frac = (secs / total.as_f64()).clamp(0.0, 1.0);
        let target = norm_to_rational(frac, &total);
        self.timeline.seek(target.clone());
        if let Some(preview) = &self.preview {
            let _ = preview.seek(&target);
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<Hit> {
        for (area, hit) in self.hits.iter().rev() {
            if area.contains((x, y)) {
                return Some(*hit);
            }
        }
        None
    }

    fn on_pointer_down(&mut self, x: i32, y: i32) {
        let hit = self.hit_test(x, y);
        if self.speed_open {
            match hit {
                Some(Hit::SpeedSlider) => {
                    if self.timeline.selected_segment().is_some() {
                        let _ = self.timeline.begin_edit();
                        self.drag = Some(DragState::SpeedSlider);
                        self.update_speed_drag(x);
                        unsafe { SetCapture(self.hwnd) };
                        return;
                    }
                }
                Some(Hit::SpeedReset) | Some(Hit::SpeedTick(_)) => {
                    if let Some(h) = hit {
                        self.handle_action(h);
                    }
                    return;
                }
                Some(Hit::SpeedPopBg) => return,
                Some(Hit::SpeedBtn) => {
                    self.close_speed_pop();
                    return;
                }
                _ => {
                    self.close_speed_pop();
                }
            }
        }
        let Some(hit) = hit else {
            return;
        };
        match hit {
            Hit::TrimHandle(id, side) => {
                if let (Some(seg), Some(blk)) = (
                    self.timeline.segment(id).cloned(),
                    self.blocks.iter().find(|b| b.id == id),
                ) {
                    let span_dur = (blk.end_secs - blk.start_secs).max(0.001);
                    let per_px = span_dur / blk.area.w.max(1) as f64;
                    let _ = self.timeline.select(id);
                    let _ = self.timeline.begin_edit();
                    self.drag = Some(DragState::Trim {
                        id,
                        side,
                        start_x: x,
                        orig_in: seg.src_in,
                        orig_out: seg.src_out,
                        speed: seg.speed,
                        per_px_secs: per_px,
                        span_dur_secs: span_dur,
                    });
                    unsafe { SetCapture(self.hwnd) };
                }
            }
            Hit::TimelineRuler => {
                if should_seek_on_timeline_click(true) {
                    self.drag = Some(DragState::Seek);
                    self.seek_from_x(x);
                    unsafe { SetCapture(self.hwnd) };
                }
            }
            Hit::TimelineTrack => {
                // 单击轨道片段只选中，不移动播放头、不自动滚动；仅时间尺定位播放头。
                if let Some(blk) = self.blocks.iter().find(|b| b.area.contains((x, y))) {
                    let _ = self.timeline.select(blk.id);
                    self.set_status("已选中片段（播放头未移动；点击时间尺定位）。");
                }
                let _ = should_seek_on_timeline_click(false);
            }
            Hit::SegRow(id) => {
                let _ = self.timeline.select(id);
                self.drag = Some(DragState::Reorder { id });
                unsafe { SetCapture(self.hwnd) };
            }
            Hit::PreviewArea if self.mode == EditMode::Crop => {
                self.begin_crop_drag(x, y);
            }
            Hit::PreviewArea if self.mode == EditMode::Mosaic => {
                if let Some(view) = self.preview_view {
                    let start_norm = view.screen_to_full(x, y);
                    self.drag = Some(DragState::Mosaic {
                        start_norm,
                        current: None,
                    });
                    unsafe { SetCapture(self.hwnd) };
                }
            }
            other => self.handle_action(other),
        }
    }

    fn begin_crop_drag(&mut self, x: i32, y: i32) {
        let Some(view) = self.preview_view else {
            return;
        };
        let Some(seg) = self.timeline.selected_segment().cloned() else {
            return;
        };
        let crop = seg.crop.unwrap_or(NormRect {
            x: 0.1,
            y: 0.1,
            w: 0.8,
            h: 0.8,
        });
        let (x1, y1) = view.src_to_screen(crop.x, crop.y);
        let (x2, y2) = view.src_to_screen(crop.x + crop.w, crop.y + crop.h);
        let xm = (x1 + x2) * 0.5;
        let ym = (y1 + y2) * 0.5;
        let tol = px(10, self.dpi) as f64;
        let handles = [
            (CropDrag::Nw, x1, y1),
            (CropDrag::N, xm, y1),
            (CropDrag::Ne, x2, y1),
            (CropDrag::E, x2, ym),
            (CropDrag::Se, x2, y2),
            (CropDrag::S, xm, y2),
            (CropDrag::Sw, x1, y2),
            (CropDrag::W, x1, ym),
        ];
        let mode = handles
            .into_iter()
            .find(|&(_, hx, hy)| (x as f64 - hx).hypot(y as f64 - hy) <= tol)
            .map(|(m, _, _)| m)
            .or_else(|| {
                ((x as f64) >= x1 && (x as f64) <= x2 && (y as f64) >= y1 && (y as f64) <= y2)
                    .then_some(CropDrag::Move)
            });
        if let Some(mode) = mode {
            let _ = self.timeline.begin_edit();
            self.crop_edit_draft = Some(crop);
            self.drag = Some(DragState::Crop {
                mode,
                orig: crop,
                start_norm: view.screen_to_src(x, y),
            });
            unsafe { SetCapture(self.hwnd) };
        }
    }

    fn update_speed_drag(&mut self, x: i32) {
        let pad = px(7, self.dpi);
        let left = self.speed_slider_area.x + pad;
        let w = (self.speed_slider_area.w - pad * 2).max(1);
        let t = ((x - left) as f64 / w as f64).clamp(0.0, 1.0);
        let hundredths = t_to_speed_hundredths(t);
        let speed = speed_rational(hundredths);
        if self.timeline.set_speed(speed.clone()).is_ok() {
            self.sync_preview_plan();
            let seg_dur = self
                .timeline
                .selected_segment()
                .and_then(|s| s.output_duration().ok())
                .map(|d| d.as_f64())
                .unwrap_or(0.0);
            self.set_status(format!(
                "变速 {}：片段 {}，全片 {}。",
                format_rate(&speed),
                format_dur(seg_dur),
                format_dur(self.timeline.total().as_f64())
            ));
        }
    }

    fn on_pointer_move(&mut self, x: i32, y: i32) {
        if self.drag.is_none() {
            self.hover = self.hit_test(x, y);
            return;
        }
        let drag_kind = match self.drag.as_ref().unwrap() {
            DragState::Seek => 0,
            DragState::SpeedSlider => 1,
            DragState::Trim { .. } => 2,
            DragState::Crop { .. } => 3,
            DragState::Mosaic { .. } => 4,
            DragState::Reorder { .. } => 5,
        };
        match drag_kind {
            0 => self.seek_from_x(x),
            1 => self.update_speed_drag(x),
            2 => {
                if let Some(DragState::Trim {
                    id,
                    side,
                    start_x,
                    orig_in,
                    orig_out,
                    speed,
                    per_px_secs,
                    ..
                }) = self.drag.as_ref().and_then(DragState::clone_trim)
                {
                    let delta_src = (x - start_x) as f64 * per_px_secs * speed.as_f64();
                    let delta_r = Rational::new((delta_src * 1000.0).round() as i128, 1000)
                        .unwrap_or_else(|_| Rational::zero());
                    let target = match side {
                        TrimSide::In => orig_in.checked_add(&delta_r).unwrap_or(orig_in),
                        TrimSide::Out => orig_out.checked_add(&delta_r).unwrap_or(orig_out),
                    };
                    if self.timeline.trim_drag(id, side, target).is_ok() {
                        self.sync_preview_plan();
                    }
                }
            }
            3 => {
                if let (Some(view), Some(DragState::Crop { mode, orig, start_norm })) =
                    (self.preview_view, self.drag.as_ref())
                {
                    let q = view.screen_to_src(x, y);
                    let dx = q.0 - start_norm.0;
                    let dy = q.1 - start_norm.1;
                    let mut x1 = orig.x;
                    let mut y1 = orig.y;
                    let mut x2 = orig.x + orig.w;
                    let mut y2 = orig.y + orig.h;
                    match mode {
                        CropDrag::Move => {
                            let nx = (orig.x + dx).clamp(0.0, 1.0 - orig.w);
                            let ny = (orig.y + dy).clamp(0.0, 1.0 - orig.h);
                            x1 = nx;
                            y1 = ny;
                            x2 = nx + orig.w;
                            y2 = ny + orig.h;
                        }
                        m => {
                            if matches!(m, CropDrag::Nw | CropDrag::W | CropDrag::Sw) {
                                x1 = (orig.x + dx).clamp(0.0, x2 - 0.05);
                            }
                            if matches!(m, CropDrag::Ne | CropDrag::E | CropDrag::Se) {
                                x2 = (orig.x + orig.w + dx).clamp(x1 + 0.05, 1.0);
                            }
                            if matches!(m, CropDrag::Nw | CropDrag::N | CropDrag::Ne) {
                                y1 = (orig.y + dy).clamp(0.0, y2 - 0.05);
                            }
                            if matches!(m, CropDrag::Sw | CropDrag::S | CropDrag::Se) {
                                y2 = (orig.y + orig.h + dy).clamp(y1 + 0.05, 1.0);
                            }
                        }
                    }
                    self.crop_edit_draft = Some(NormRect {
                        x: x1,
                        y: y1,
                        w: (x2 - x1).max(0.05),
                        h: (y2 - y1).max(0.05),
                    });
                }
            }
            4 => {
                if let Some(view) = self.preview_view {
                    let q = view.screen_to_full(x, y);
                    if let Some(DragState::Mosaic { start_norm, current }) = self.drag.as_mut() {
                        let rx = start_norm.0.min(q.0);
                        let ry = start_norm.1.min(q.1);
                        let rw = (q.0 - start_norm.0).abs();
                        let rh = (q.1 - start_norm.1).abs();
                        *current = Some(NormRect { x: rx, y: ry, w: rw, h: rh });
                    }
                }
            }
            5 => {
                if let Some(DragState::Reorder { id }) = self.drag.as_ref() {
                    let from_id = *id;
                    if let Some(Hit::SegRow(to_id)) = self.hit_test(x, y) {
                        if to_id != from_id {
                            if let Some(target_idx) = self
                                .timeline
                                .segments()
                                .iter()
                                .position(|s| s.id == to_id)
                            {
                                if self.timeline.reorder_segment(from_id, target_idx).is_ok() {
                                    self.sync_preview_plan();
                                    self.set_status("已调整拼接顺序。");
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn finish_drag(&mut self) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        unsafe { ReleaseCapture() };
        match drag {
            DragState::SpeedSlider | DragState::Trim { .. } => {
                let _ = self.timeline.end_edit();
            }
            DragState::Crop { .. } => {
                if let Some(rect) = self.crop_edit_draft.take() {
                    let _ = self.timeline.set_crop(Some(rect));
                    self.sync_preview_plan();
                    self.set_status("已更新裁剪区域。");
                }
                let _ = self.timeline.end_edit();
            }
            DragState::Mosaic { current, .. } => {
                if let Some(rect) = current {
                    if rect.w > 0.02 && rect.h > 0.02 {
                        match self.timeline.add_mosaic(rect) {
                            Ok(()) => {
                                self.sync_preview_plan();
                                let count = self
                                    .timeline
                                    .selected_segment()
                                    .map(|s| s.mosaic.len())
                                    .unwrap_or(0);
                                self.set_status(format!("已添加马赛克遮挡（{count}/{MAX_MOSAICS}）。"));
                            }
                            Err(TimelineError::MosaicLimitReached) => {
                                // 严格拒绝第 4 处，保留原有 3 处遮挡不变
                                self.set_error(format!(
                                    "每段最多 {MAX_MOSAICS} 处马赛克，已拒绝新增并保留原有遮挡。"
                                ));
                            }
                            Err(err) => {
                                self.set_error(format!("添加马赛克失败：{err}"));
                            }
                        }
                    }
                }
            }
            DragState::Seek | DragState::Reorder { .. } => {}
        }
    }

    fn on_dblclick(&mut self, x: i32, y: i32) {
        if self.speed_open && self.speed_slider_area.contains((x, y)) {
            self.do_speed_set(100);
        }
    }

    fn ensure_surface(&mut self) -> Option<&Surface> {
        let need = self
            .surface
            .as_ref()
            .is_none_or(|s| s.w != self.width || s.h != self.height);
        if need {
            self.surface = unsafe { Surface::new(self.width.max(1), self.height.max(1)) }.ok();
        }
        self.surface.as_ref()
    }

    unsafe fn paint(&mut self, hdc: HDC) {
        self.sync_playhead_from_preview();
        self.thumbs.drain(&mut self.thumb_cache);
        let Some(surf_ref) = self.ensure_surface() else {
            return;
        };
        let surf_dc = surf_ref.dc;
        let surf_w = surf_ref.w;
        let surf_h = surf_ref.h;
        let surf_bits = surf_ref.bits;
        let surf = SurfaceView {
            dc: surf_dc,
            bits: surf_bits,
            w: surf_w,
            h: surf_h,
        };

        self.hits.clear();
        self.blocks.clear();
        self.preview_view = None;
        self.speed_btn_area = Area::default();
        self.speed_pop_area = Area::default();
        self.speed_slider_area = Area::default();

        let dpi = self.dpi;
        let w = self.width;
        let h = self.height;
        let compact = w < px(720, dpi);
        let stacked = w <= px(900, dpi);

        // 全背景
        surf.fill(Area { x: 0, y: 0, w, h }, C_CONTENT);

        // 工具栏
        let tb_h = px(38, dpi);
        surf.fill(Area { x: 0, y: 0, w, h: tb_h }, C_WHITE);
        surf.fill(Area { x: 0, y: tb_h - 1, w, h: 1 }, C_LINE);
        self.paint_toolbar(&surf, w, tb_h, compact);

        // 状态栏（按 DPI 预留上下内边距，避免文字压到上/下边框）
        let st_h = status_bar_height(dpi);
        let st_y = h - st_h;
        surf.fill(Area { x: 0, y: st_y, w, h: st_h }, C_CHROME);
        surf.fill(Area { x: 0, y: st_y, w, h: 1 }, C_LINE);
        self.paint_status(&surf, Area { x: 0, y: st_y, w, h: st_h });

        // 主体区域
        let body_y = tb_h;
        let body_h = (st_y - body_y).max(100);
        let (left_area, side_area) = if stacked {
            let min_export = export_panel_height(dpi);
            let preferred_side = min_export + px(92, dpi);
            let max_side = (body_h - px(160, dpi)).max(min_export);
            let side_h = preferred_side.min(max_side).min(body_h);
            (
                Area { x: 0, y: body_y, w, h: (body_h - side_h).max(80) },
                Area { x: 0, y: body_y + body_h - side_h, w, h: side_h },
            )
        } else {
            let sw = px(SIDE_W, dpi);
            (
                Area { x: 0, y: body_y, w: (w - sw).max(200), h: body_h },
                Area { x: w - sw, y: body_y, w: sw, h: body_h },
            )
        };

        // 左侧：模式条 + 预览 + 播控 + 时间轴
        let mb_h = px(28, dpi);
        let tp_h = px(30, dpi);
        let tl_h = px(108, dpi).min((left_area.h / 2).max(px(90, dpi)));
        let pv_h = (left_area.h - mb_h - tp_h - tl_h).max(px(90, dpi));
        let mb_area = Area { x: left_area.x, y: left_area.y, w: left_area.w, h: mb_h };
        let pv_area = Area { x: left_area.x, y: left_area.y + mb_h, w: left_area.w, h: pv_h };
        let tp_area = Area { x: left_area.x, y: pv_area.y + pv_area.h, w: left_area.w, h: tp_h };
        let tl_area = Area { x: left_area.x, y: tp_area.y + tp_area.h, w: left_area.w, h: (left_area.y + left_area.h - (tp_area.y + tp_area.h)).max(60) };

        self.paint_modebar(&surf, mb_area);
        self.paint_preview(&surf, pv_area);
        self.paint_transport(&surf, tp_area);
        self.paint_timeline(&surf, tl_area);

        // 右侧：拼接列表 + 截帧 + 导出面板
        if stacked {
            surf.fill(Area { x: side_area.x, y: side_area.y, w: side_area.w, h: 1 }, C_LINE);
        } else {
            surf.fill(Area { x: side_area.x, y: side_area.y, w: 1, h: side_area.h }, C_LINE);
        }
        self.paint_side(&surf, side_area);

        // 紧凑变速浮层（最后绘制，确保浮在最上层）
        if self.speed_open {
            self.paint_speed_popover(&surf);
        }

        GdiFlush();
        BitBlt(hdc, 0, 0, w, h, surf_dc, 0, 0, SRCCOPY);
    }

    unsafe fn paint_toolbar(&mut self, surf: &SurfaceView, w: i32, tb_h: i32, compact: bool) {
        let dpi = self.dpi;
        let btn_h = px(26, dpi);
        let y = (tb_h - btn_h) / 2;
        let mut x = px(8, dpi);
        let gap = px(3, dpi);
        let seg = self.timeline.selected_segment();
        let has_sel = seg.is_some();
        let can_split = is_playhead_inside_selected(&self.timeline);
        let speed_text = seg.map(|s| format_rate(&s.speed)).unwrap_or_else(|| "—".into());

        let sep = |surf: &SurfaceView, x: &mut i32| {
            *x += px(4, dpi);
            surf.fill(Area { x: *x, y: y + px(5, dpi), w: 1, h: btn_h - px(10, dpi) }, C_LINE);
            *x += px(5, dpi);
        };

        // 追加片段
        let bw = self.draw_tb_btn(surf, x, y, btn_h, "追加片段", Some(IC_PLUS), true, false, false, compact, Hit::Append);
        x += bw + gap;
        sep(surf, &mut x);

        let bw = self.draw_tb_btn(surf, x, y, btn_h, "分割", Some(IC_SPLIT), can_split, false, false, compact, Hit::Split);
        x += bw + gap;
        let bw = self.draw_tb_btn(surf, x, y, btn_h, "删除", Some(IC_TRASH), has_sel, false, false, compact, Hit::Delete);
        x += bw + gap;
        let bw = self.draw_tb_btn(surf, x, y, btn_h, "设为入点", Some(IC_TIN), can_split, false, false, compact, Hit::TrimIn);
        x += bw + gap;
        let bw = self.draw_tb_btn(surf, x, y, btn_h, "设为出点", Some(IC_TOUT), can_split, false, false, compact, Hit::TrimOut);
        x += bw + gap;

        let spd_label = if compact {
            format!("{speed_text}")
        } else {
            format!("变速 {speed_text}")
        };
        let spd_w = if compact { px(66, dpi) } else { px(96, dpi) };
        let spd_area = Area { x, y, w: spd_w, h: btn_h };
        let spd_hovered = self.hover == Some(Hit::SpeedBtn);
        let spd_bg = if self.speed_open {
            C_BTN_HOVER
        } else if spd_hovered && has_sel {
            C_BTN_HOVER
        } else {
            C_WHITE
        };
        let spd_border = if self.speed_open {
            Some((C_BTN_ON_BORDER, 1.0))
        } else if spd_hovered && has_sel {
            Some((C_LINE_SOFT, 1.0))
        } else {
            None
        };
        surf.rounded(spd_area, px(6, dpi), spd_bg, 1.0, spd_border);
        let text_area = Area {
            x: spd_area.x + px(6, dpi),
            y: spd_area.y,
            w: spd_area.w - px(20, dpi),
            h: spd_area.h,
        };
        surf.text(
            text_area,
            &spd_label,
            self.fonts.semi,
            if !has_sel {
                C_DIS
            } else if self.speed_open {
                C_TEAL
            } else {
                C_INK
            },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        surf.icon(
            spd_area.x + spd_area.w - px(10, dpi),
            spd_area.y + spd_area.h / 2,
            px(8, dpi) as f32 / 10.0,
            IC_DOWN,
            if has_sel { C_SEC } else { C_DIS },
        );
        if has_sel {
            self.hits.push((spd_area, Hit::SpeedBtn));
        }
        self.speed_btn_area = spd_area;
        x += spd_w + gap;
        sep(surf, &mut x);

        let bw = self.draw_tb_btn(surf, x, y, btn_h, "撤销", Some(IC_UNDO), self.timeline.can_undo(), false, false, compact, Hit::Undo);
        x += bw + gap;
        let bw = self.draw_tb_btn(surf, x, y, btn_h, "重做", Some(IC_REDO), self.timeline.can_redo(), false, false, compact, Hit::Redo);
        x += bw + gap;
        sep(surf, &mut x);

        let bw = self.draw_tb_btn(surf, x, y, btn_h, "画面裁剪", Some(IC_CROP), has_sel, self.mode == EditMode::Crop, false, compact, Hit::CropMode);
        x += bw + gap;
        let bw = self.draw_tb_btn(surf, x, y, btn_h, "马赛克", Some(IC_MOSAIC), has_sel, self.mode == EditMode::Mosaic, false, compact, Hit::MosaicMode);
        x += bw + gap;
        let _ = self.draw_tb_btn(surf, x, y, btn_h, "截帧", Some(IC_CAMERA), !self.timeline.segments().is_empty(), false, false, compact, Hit::CaptureFrame);

        // 右对齐主按钮：导出
        let ex_w = if compact { px(32, dpi) } else { px(68, dpi) };
        let ex_x = (w - px(10, dpi) - ex_w).max(x + px(36, dpi));
        let ex_label = if self.export_job.is_some() { "取消" } else { "导出" };
        let _ = self.draw_tb_btn(
            surf,
            ex_x,
            y,
            btn_h,
            ex_label,
            Some(IC_EXPORT),
            !self.timeline.segments().is_empty() || self.export_job.is_some(),
            false,
            true,
            compact,
            Hit::ExportTop,
        );
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_tb_btn(
        &mut self,
        surf: &SurfaceView,
        x: i32,
        y: i32,
        h: i32,
        label: &str,
        icon: Option<&[Stroke]>,
        enabled: bool,
        active: bool,
        primary: bool,
        compact: bool,
        hit: Hit,
    ) -> i32 {
        let dpi = self.dpi;
        let text_w = if compact {
            0
        } else {
            px(label.chars().count() as i32 * 12 + 4, dpi)
        };
        let bw = if compact {
            px(28, dpi)
        } else {
            px(26, dpi) + text_w
        };
        let area = Area { x, y, w: bw, h };
        let hovered = self.hover == Some(hit);
        let (bg, border, fg) = if primary {
            if !enabled {
                (C_DIS, None, C_WHITE)
            } else if hovered {
                (C_TEAL_HOVER, None, C_WHITE)
            } else {
                (C_TEAL, None, C_WHITE)
            }
        } else if active {
            (C_BTN_HOVER, Some((C_BTN_ON_BORDER, 1.0)), C_TEAL)
        } else if hovered && enabled {
            (C_BTN_HOVER, Some((C_LINE_SOFT, 1.0)), C_INK)
        } else {
            (C_WHITE, None, if enabled { C_INK } else { C_DIS })
        };
        surf.rounded(area, px(6, dpi), bg, 1.0, border);
        let icon_fg = if primary {
            C_WHITE
        } else if active {
            C_TEAL
        } else if enabled {
            C_SEC
        } else {
            C_DIS
        };
        if let Some(ic) = icon {
            let cx = if compact { x + bw / 2 } else { x + px(13, dpi) };
            surf.icon(cx, y + h / 2, px(10, dpi) as f32 / 10.0, ic, icon_fg);
        }
        if !compact {
            surf.text(
                Area {
                    x: x + px(22, dpi),
                    y,
                    w: bw - px(25, dpi),
                    h,
                },
                label,
                self.fonts.regular,
                fg,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }
        if enabled {
            self.hits.push((area, hit));
        }
        bw
    }

    unsafe fn paint_modebar(&mut self, surf: &SurfaceView, area: Area) {
        let dpi = self.dpi;
        surf.fill(area, C_CHROME);
        surf.fill(Area { x: area.x, y: area.y + area.h - 1, w: area.w, h: 1 }, C_LINE_SOFT);
        let mut x = area.x + px(10, dpi);
        let y = area.y;
        let h = area.h;
        match self.mode {
            EditMode::Preview => {
                surf.text(Area { x, y, w: px(36, dpi), h }, "预览", self.fonts.semi, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                x += px(38, dpi);
                surf.text(
                    Area { x, y, w: (area.w - px(52, dpi)).max(10), h },
                    "点击时间轴定位 · 空格播放/暂停 · 左右方向键逐帧 · 可直接拖入视频",
                    self.fonts.small,
                    C_SEC,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            EditMode::Crop => {
                surf.text(Area { x, y, w: px(56, dpi), h }, "画面裁剪", self.fonts.semi, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                x += px(62, dpi);
                for (i, label) in ["16:9", "4:3", "1:1", "自由"].into_iter().enumerate() {
                    let bw = px(38, dpi);
                    let ba = Area { x, y: y + px(4, dpi), w: bw, h: px(20, dpi) };
                    let bg = if self.hover == Some(Hit::ModePreset(i as u8)) { C_BTN_HOVER } else { C_WHITE };
                    surf.rounded(ba, px(5, dpi), bg, 1.0, Some((C_LINE, 1.0)));
                    surf.text(ba, label, self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    self.hits.push((ba, Hit::ModePreset(i as u8)));
                    x += bw + px(4, dpi);
                }
                let done_w = px(44, dpi);
                let reset_w = px(44, dpi);
                let done_a = Area { x: area.x + area.w - px(10, dpi) - done_w, y: y + px(4, dpi), w: done_w, h: px(20, dpi) };
                let reset_a = Area { x: done_a.x - px(5, dpi) - reset_w, y: y + px(4, dpi), w: reset_w, h: px(20, dpi) };
                surf.rounded(reset_a, px(5, dpi), C_WHITE, 1.0, Some((C_LINE, 1.0)));
                surf.text(reset_a, "复位", self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                self.hits.push((reset_a, Hit::ModeCropReset));
                surf.rounded(done_a, px(5, dpi), C_TEAL, 1.0, None);
                surf.text(done_a, "完成", self.fonts.small, C_WHITE, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                self.hits.push((done_a, Hit::ModeDone));
            }
            EditMode::Mosaic => {
                surf.text(Area { x, y, w: px(46, dpi), h }, "马赛克", self.fonts.semi, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                x += px(50, dpi);
                let count = self.timeline.selected_segment().map(|s| s.mosaic.len()).unwrap_or(0);
                surf.text(
                    Area { x, y, w: (area.w - px(168, dpi)).max(10), h },
                    &format!("拖拽框选遮挡区域（当前 {count}/{MAX_MOSAICS}，第 4 处将拒绝）"),
                    self.fonts.small,
                    C_SEC,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                let done_w = px(44, dpi);
                let clear_w = px(44, dpi);
                let done_a = Area { x: area.x + area.w - px(10, dpi) - done_w, y: y + px(4, dpi), w: done_w, h: px(20, dpi) };
                let clear_a = Area { x: done_a.x - px(5, dpi) - clear_w, y: y + px(4, dpi), w: clear_w, h: px(20, dpi) };
                surf.rounded(clear_a, px(5, dpi), C_WHITE, 1.0, Some((C_LINE, 1.0)));
                surf.text(clear_a, "清除", self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                self.hits.push((clear_a, Hit::ModeMosaicClear));
                surf.rounded(done_a, px(5, dpi), C_TEAL, 1.0, None);
                surf.text(done_a, "完成", self.fonts.small, C_WHITE, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                self.hits.push((done_a, Hit::ModeDone));
            }
        }
    }

    unsafe fn paint_preview(&mut self, surf: &SurfaceView, area: Area) {
        let dpi = self.dpi;
        self.preview_area = area;
        surf.fill(area, C_PV_BG);
        if self.timeline.segments().is_empty() {
            surf.text(area, "时间轴为空 · 点击「追加片段」或拖入视频文件", self.fonts.regular, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            return;
        }
        let snap = self.preview.as_ref().map(|p| p.snapshot());
        let Some(snap) = snap else {
            surf.text(area, "预览引擎未就绪", self.fonts.regular, C_ERR, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            return;
        };

        // 严禁在失败/未遮挡状态下显示原图
        match &snap.display {
            PreviewDisplay::Frame(frame) => {
                let fw = frame.frame.width.max(1);
                let fh = frame.frame.height.max(1);
                let scale = (area.w as f64 / fw as f64).min(area.h as f64 / fh as f64);
                let dw = (fw as f64 * scale).round().max(1.0) as i32;
                let dh = (fh as f64 * scale).round().max(1.0) as i32;
                let dx = area.x + (area.w - dw) / 2;
                let dy = area.y + (area.h - dh) / 2;
                surf.blit_bgra(&frame.frame.bgra, fw as i32, fh as i32, dx, dy, dw, dh);
                surf.stroke_rect(Area { x: dx, y: dy, w: dw, h: dh }, 0xC9D6D3);

                let view = ImageView {
                    dx,
                    dy,
                    dw,
                    dh,
                    layout: frame.layout,
                };
                self.preview_view = Some(view);

                if self.mode == EditMode::Crop {
                    let crop = self
                        .crop_edit_draft
                        .or_else(|| self.timeline.selected_segment().and_then(|s| s.crop))
                        .unwrap_or(NormRect { x: 0.1, y: 0.1, w: 0.8, h: 0.8 });
                    let (x1, y1) = view.src_to_screen(crop.x, crop.y);
                    let (x2, y2) = view.src_to_screen(crop.x + crop.w, crop.y + crop.h);
                    let cx1 = x1.round() as i32;
                    let cy1 = y1.round() as i32;
                    let cx2 = x2.round() as i32;
                    let cy2 = y2.round() as i32;
                    surf.stroke_rect(Area { x: cx1, y: cy1, w: (cx2 - cx1).max(2), h: (cy2 - cy1).max(2) }, C_TEAL);
                    let xm = (cx1 + cx2) / 2;
                    let ym = (cy1 + cy2) / 2;
                    let r = px(4, dpi);
                    for (hx, hy) in [
                        (cx1, cy1), (xm, cy1), (cx2, cy1), (cx2, ym),
                        (cx2, cy2), (xm, cy2), (cx1, cy2), (cx1, ym),
                    ] {
                        let ha = Area { x: hx - r, y: hy - r, w: r * 2, h: r * 2 };
                        surf.fill(ha, C_WHITE);
                        surf.stroke_rect(ha, C_TEAL);
                    }
                } else if self.mode == EditMode::Mosaic {
                    if let Some(seg) = self.timeline.selected_segment() {
                        for m in &seg.mosaic {
                            let (mx1, my1) = view.full_to_screen(m.x, m.y);
                            let (mx2, my2) = view.full_to_screen(m.x + m.w, m.y + m.h);
                            surf.stroke_rect(
                                Area {
                                    x: mx1.round() as i32,
                                    y: my1.round() as i32,
                                    w: (mx2 - mx1).round().max(2.0) as i32,
                                    h: (my2 - my1).round().max(2.0) as i32,
                                },
                                C_TEAL,
                            );
                        }
                    }
                    if let Some(DragState::Mosaic { current: Some(m), .. }) = &self.drag {
                        let (mx1, my1) = view.full_to_screen(m.x, m.y);
                        let (mx2, my2) = view.full_to_screen(m.x + m.w, m.y + m.h);
                        surf.stroke_rect(
                            Area {
                                x: mx1.round() as i32,
                                y: my1.round() as i32,
                                w: (mx2 - mx1).round().max(2.0) as i32,
                                h: (my2 - my1).round().max(2.0) as i32,
                            },
                            C_TEAL_HOVER,
                        );
                    }
                }
            }
            PreviewDisplay::BeforeFirstFrame { .. } => {
                surf.text(area, "首帧前空档…", self.fonts.regular, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            PreviewDisplay::Eof { .. } => {
                surf.text(area, "已到达片尾", self.fonts.regular, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            PreviewDisplay::Cleared => {
                if let Some(err) = &snap.error {
                    let msg = format!("预览已清空（渲染/遮挡失败不显示原图）：{err}");
                    let box_a = inset(area, -px(24, dpi));
                    surf.rounded(box_a, px(8, dpi), C_ERR_BG, 1.0, Some((C_ERR, 1.0)));
                    surf.text(inset(box_a, -px(12, dpi)), &msg, self.fonts.regular, C_ERR, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                } else {
                    surf.text(area, "正在解码画面…", self.fonts.regular, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
        }

        // 角标 chips
        if let Some(loc) = self.timeline.locate(self.timeline.playhead()) {
            let left_chip = format!("{}  {}", loc.index + 1, loc.segment.source.name);
            let lc_w = (px(left_chip.chars().count() as i32 * 9 + 18, dpi)).min(area.w / 2);
            let lc_a = Area { x: area.x + px(10, dpi), y: area.y + px(8, dpi), w: lc_w, h: px(20, dpi) };
            surf.rounded(lc_a, px(5, dpi), C_WHITE, 0.9, Some((C_LINE, 1.0)));
            surf.text(Area { x: lc_a.x + px(6, dpi), y: lc_a.y, w: lc_a.w - px(12, dpi), h: lc_a.h }, &left_chip, self.fonts.small, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);

            let right_chip = format!(
                "源 {} · {}",
                format_tc(loc.source_time.as_f64()),
                format_rate(&loc.segment.speed),
            );
            let rc_w = px(right_chip.chars().count() as i32 * 7 + 18, dpi).min(area.w / 2);
            let rc_a = Area { x: area.x + area.w - px(10, dpi) - rc_w, y: area.y + px(8, dpi), w: rc_w, h: px(20, dpi) };
            surf.rounded(rc_a, px(5, dpi), C_WHITE, 0.9, Some((C_LINE, 1.0)));
            surf.text(Area { x: rc_a.x + px(6, dpi), y: rc_a.y, w: rc_a.w - px(12, dpi), h: rc_a.h }, &right_chip, self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }

        self.hits.push((area, Hit::PreviewArea));
    }

    unsafe fn paint_transport(&mut self, surf: &SurfaceView, area: Area) {
        let dpi = self.dpi;
        surf.fill(area, C_WHITE);
        surf.fill(Area { x: area.x, y: area.y, w: area.w, h: 1 }, C_LINE_SOFT);
        surf.fill(Area { x: area.x, y: area.y + area.h - 1, w: area.w, h: 1 }, C_LINE_SOFT);

        let playing = self.preview.as_ref().is_some_and(|p| p.snapshot().state == PreviewState::Playing);
        let mut x = area.x + px(8, dpi);
        let bw = px(26, dpi);
        let bh = px(22, dpi);
        let by = area.y + (area.h - bh) / 2;
        for (ic, hit) in [
            (IC_PREV, Hit::PrevSeg),
            (IC_STEP_BACK, Hit::StepBack),
            (if playing { IC_PAUSE } else { IC_PLAY }, Hit::PlayPause),
            (IC_STEP_FWD, Hit::StepFwd),
            (IC_NEXT, Hit::NextSeg),
        ] {
            let ba = Area { x, y: by, w: bw, h: bh };
            if self.hover == Some(hit) {
                surf.rounded(ba, px(5, dpi), C_BTN_HOVER, 1.0, None);
            }
            surf.icon(ba.x + ba.w / 2, ba.y + ba.h / 2, px(10, dpi) as f32 / 10.0, ic, if self.hover == Some(hit) { C_TEAL } else { C_SEC });
            self.hits.push((ba, hit));
            x += bw + px(3, dpi);
        }

        let pos = self.timeline.playhead().as_f64();
        let total = self.timeline.total().as_f64();
        let tc_text = format!("{} / {}", format_tc(pos), format_tc(total));
        surf.text(Area { x: x + px(6, dpi), y: area.y, w: px(160, dpi), h: area.h }, &tc_text, self.fonts.semi, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

        if let Some(loc) = self.timeline.locate(self.timeline.playhead()) {
            let src_text = format!("源 {}", format_tc(loc.source_time.as_f64()));
            surf.text(Area { x: area.x + area.w - px(120, dpi), y: area.y, w: px(108, dpi), h: area.h }, &src_text, self.fonts.small, C_SEC, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
        }
    }

    unsafe fn paint_timeline(&mut self, surf: &SurfaceView, area: Area) {
        let dpi = self.dpi;
        surf.fill(area, C_CONTENT);
        let pad_x = px(12, dpi);
        let head_y = area.y + px(6, dpi);
        let head_h = px(20, dpi);
        surf.text(Area { x: area.x + pad_x, y: head_y, w: px(90, dpi), h: head_h }, "单轨时间轴", self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

        // 缩放按钮
        let mut zx = area.x + area.w - pad_x;
        for (label, w_log, hit) in [("适应", 38, Hit::ZoomFit), ("+", 22, Hit::ZoomIn), ("-", 22, Hit::ZoomOut)] {
            let bw = px(w_log, dpi);
            zx -= bw;
            let ba = Area { x: zx, y: head_y + px(1, dpi), w: bw, h: px(18, dpi) };
            let bg = if self.hover == Some(hit) { C_BTN_HOVER } else { C_WHITE };
            surf.rounded(ba, px(4, dpi), bg, 1.0, Some((C_LINE, 1.0)));
            surf.text(ba, label, self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.push((ba, hit));
            zx -= px(4, dpi);
        }
        let zoom_lbl = format!("{:.0}%", self.zoom * 100.0);
        surf.text(Area { x: zx - px(44, dpi), y: head_y, w: px(42, dpi), h: head_h }, &zoom_lbl, self.fonts.small, C_HINT, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

        let ruler_a = Area { x: area.x + pad_x, y: head_y + head_h + px(2, dpi), w: (area.w - pad_x * 2).max(20), h: px(16, dpi) };
        let track_a = Area { x: ruler_a.x, y: ruler_a.y + ruler_a.h + px(4, dpi), w: ruler_a.w, h: px(56, dpi).min((area.y + area.h - (ruler_a.y + ruler_a.h + px(10, dpi))).max(34)) };
        self.track_area = track_a;
        self.clamp_scroll();

        surf.fill(Area { x: ruler_a.x, y: ruler_a.y + ruler_a.h - 1, w: ruler_a.w, h: 1 }, C_LINE);
        surf.rounded(track_a, px(4, dpi), C_WHITE, 1.0, Some((C_LINE, 1.0)));

        let segs = self.timeline.segments();
        let spans = self.timeline.spans();
        let total = self.timeline.total().as_f64();
        if segs.is_empty() || total <= 0.0 {
            self.hits.push((ruler_a, Hit::TimelineRuler));
            self.hits.push((track_a, Hit::TimelineTrack));
            return;
        }

        // 计算片段块布局（支持缩放与水平滚动）
        let virtual_w = (track_a.w as f64 * self.zoom).max(track_a.w as f64);
        let min_w = px(26, dpi) as f64;
        let mut widths = Vec::with_capacity(segs.len());
        let mut sum = 0.0;
        for span in spans {
            let d = span.end.checked_sub(&span.start).map(|r| r.as_f64()).unwrap_or(0.0);
            let w_raw = (d / total * virtual_w).max(min_w);
            widths.push(w_raw);
            sum += w_raw;
        }
        if sum > virtual_w {
            for w_val in &mut widths {
                *w_val = *w_val / sum * virtual_w;
            }
        }
        let mut bx = track_a.x as f64 - self.scroll_x;
        let sel_id = self.timeline.selected_id();
        for (i, (seg, span)) in segs.iter().zip(spans.iter()).enumerate() {
            let bw = widths[i];
            let ix = bx.round() as i32;
            let iw = (bw.round() as i32 - 1).max(2);
            let start_secs = span.start.as_f64();
            let end_secs = span.end.as_f64();
            let b_area = Area { x: ix, y: track_a.y + 1, w: iw, h: (track_a.h - 2).max(1) };
            self.blocks.push(BlockLayout {
                id: seg.id,
                area: b_area,
                start_secs,
                end_secs,
            });

            // 裁剪到 track_a 可见区
            let vx1 = b_area.x.max(track_a.x + 1);
            let vx2 = (b_area.x + b_area.w).min(track_a.x + track_a.w - 1);
            if vx2 > vx1 {
                let vis = Area { x: vx1, y: b_area.y, w: vx2 - vx1, h: b_area.h };
                surf.fill(vis, C_BTN);

                // 真实后台解码缩略图铺排
                let tile_w = px(96, dpi).max(40);
                let count = ((iw + tile_w - 1) / tile_w).max(1);
                let trim_dur = seg.trim_duration().map(|r| r.as_f64()).unwrap_or(0.0);
                for ti in 0..count {
                    let frac = (ti as f64 + 0.5) / count as f64;
                    let src_secs = seg.src_in.as_f64() + frac * trim_dur;
                    let key = ThumbKey {
                        source_id: seg.source.id(),
                        time_100ms: (src_secs * 10.0).round() as i64,
                    };
                    if let Some(bgra) = self.thumb_cache.get(&key) {
                        let tx = b_area.x + ti * tile_w;
                        let tw = tile_w.min(b_area.x + b_area.w - tx);
                        if tx >= track_a.x && tx + tw <= track_a.x + track_a.w && tw > 0 {
                            surf.blit_bgra(bgra, THUMB_W as i32, THUMB_H as i32, tx, b_area.y, tw, b_area.h);
                        }
                    } else {
                        let src_t = Rational::new((src_secs * 1000.0).round() as i128, 1000).unwrap_or_else(|_| seg.src_in.clone());
                        self.thumbs.request(key, Arc::clone(&self.assets), src_t);
                    }
                }

                // 顶部名称标签
                let tag = format!("{} · {}", i + 1, seg.source.name);
                let tag_w = (vis.w - px(8, dpi)).min(px(tag.chars().count() as i32 * 8 + 12, dpi));
                if tag_w > px(18, dpi) {
                    let ta = Area { x: vis.x + px(4, dpi), y: vis.y + px(3, dpi), w: tag_w, h: px(15, dpi) };
                    surf.rounded(ta, px(3, dpi), C_WHITE, 0.9, None);
                    surf.text(Area { x: ta.x + px(3, dpi), y: ta.y, w: ta.w - px(6, dpi), h: ta.h }, &tag, self.fonts.small, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                }

                // 底部倍速与时长
                let meta = format!("{} · {}", format_rate(&seg.speed), format_dur(end_secs - start_secs));
                let mw = px(meta.chars().count() as i32 * 7 + 8, dpi).min(vis.w - px(8, dpi));
                if mw > px(26, dpi) {
                    let ma = Area { x: vis.x + vis.w - px(4, dpi) - mw, y: vis.y + vis.h - px(18, dpi), w: mw, h: px(14, dpi) };
                    surf.rounded(ma, px(3, dpi), C_WHITE, 0.9, None);
                    surf.text(ma, &meta, self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }

                // 裁剪/马赛克角标
                let mut fx = vis.x + px(4, dpi);
                if seg.crop.is_some() && vis.w > px(64, dpi) {
                    let fa = Area { x: fx, y: vis.y + vis.h - px(18, dpi), w: px(32, dpi), h: px(14, dpi) };
                    surf.rounded(fa, px(3, dpi), C_BTN_HOVER, 0.95, None);
                    surf.text(fa, "裁剪", self.fonts.small, C_TEAL, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    fx += px(35, dpi);
                }
                if !seg.mosaic.is_empty() && vis.w > px(96, dpi) {
                    let fa = Area { x: fx, y: vis.y + vis.h - px(18, dpi), w: px(42, dpi), h: px(14, dpi) };
                    surf.rounded(fa, px(3, dpi), C_BTN_HOVER, 0.95, None);
                    surf.text(fa, "马赛克", self.fonts.small, C_TEAL, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }

                if sel_id == Some(seg.id) {
                    surf.stroke_rect(vis, C_TEAL);
                    let hw = px(7, dpi);
                    let in_h = Area { x: b_area.x, y: b_area.y, w: hw, h: b_area.h };
                    let out_h = Area { x: b_area.x + b_area.w - hw, y: b_area.y, w: hw, h: b_area.h };
                    if in_h.x >= track_a.x {
                        surf.fill(in_h, C_TEAL);
                        self.hits.push((in_h, Hit::TrimHandle(seg.id, TrimSide::In)));
                    }
                    if out_h.x + out_h.w <= track_a.x + track_a.w {
                        surf.fill(out_h, C_TEAL);
                        self.hits.push((out_h, Hit::TrimHandle(seg.id, TrimSide::Out)));
                    }
                }
            }
            bx += bw;
        }

        // 标尺刻度
        let px_per_sec = virtual_w / total;
        let steps = [0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0];
        let step = steps.into_iter().find(|&s| s * px_per_sec >= px(64, dpi) as f64).unwrap_or(120.0);
        let mut t = 0.0;
        while t <= total + 1e-6 {
            let x = self.out_secs_to_x(t);
            if x >= ruler_a.x && x <= ruler_a.x + ruler_a.w - px(24, dpi) {
                surf.fill(Area { x, y: ruler_a.y, w: 1, h: ruler_a.h }, C_LINE);
                let label = if t >= 60.0 {
                    let m = (t / 60.0).floor() as u64;
                    format!("{m}:{:04.1}", t - m as f64 * 60.0)
                } else {
                    format!("{t:.1}s")
                };
                surf.text(Area { x: x + 3, y: ruler_a.y, w: px(44, dpi), h: ruler_a.h }, &label, self.fonts.small, C_HINT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            }
            t += step;
        }

        // 播放头指针
        let ph_x = self.out_secs_to_x(self.timeline.playhead().as_f64());
        if ph_x >= track_a.x && ph_x <= track_a.x + track_a.w {
            surf.fill(Area { x: ph_x, y: ruler_a.y + px(8, dpi), w: 2, h: track_a.y + track_a.h - ruler_a.y - px(6, dpi) }, C_TEAL);
            surf.fill(Area { x: ph_x - 3, y: ruler_a.y + px(6, dpi), w: 8, h: 4 }, C_TEAL);
        }

        // 注册 ruler/track 在 TrimHandle 之后？不，我们要 TrimHandle 优先，所以倒序命中时先 push Track/Ruler，
        // Wait: 刚才已先 push 了 TrimHandle。我们把 Track/Ruler 插到 index 0（最底层）。
        self.hits.insert(0, (ruler_a, Hit::TimelineRuler));
        self.hits.insert(0, (track_a, Hit::TimelineTrack));
    }

    unsafe fn paint_side(&mut self, surf: &SurfaceView, area: Area) {
        let dpi = self.dpi;
        surf.fill(area, C_WHITE);
        let x = area.x + 1;
        let w = (area.w - 1).max(20);

        let head_h = px(28, dpi);
        let head_a = Area { x, y: area.y, w, h: head_h };
        surf.fill(Area { x, y: head_a.y + head_a.h - 1, w, h: 1 }, C_LINE_SOFT);
        let cnt = format!("拼接  {} 段 · {}", self.timeline.segments().len(), format_dur(self.timeline.total().as_f64()));
        surf.text(Area { x: x + px(10, dpi), y: head_a.y, w: w - px(68, dpi), h: head_h }, &cnt, self.fonts.semi, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        let add_w = px(48, dpi);
        let add_a = Area { x: x + w - px(10, dpi) - add_w, y: head_a.y + px(4, dpi), w: add_w, h: px(20, dpi) };
        surf.rounded(add_a, px(5, dpi), if self.hover == Some(Hit::Append) { C_BTN_HOVER } else { C_BTN }, 1.0, Some((C_LINE, 1.0)));
        surf.text(add_a, "追加", self.fonts.small, C_INK, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.push((add_a, Hit::Append));

        let (list_h, frames_h, export_h) = side_panel_heights(area.h, head_h, dpi);
        let list_y = head_a.y + head_a.h;
        let list_a = Area { x, y: list_y, w, h: list_h };
        let frames_a = Area { x, y: list_a.y + list_a.h, w, h: frames_h };
        // 导出区底边锚定 side_area 底部，杜绝小窗口下文字溢出压到状态栏上边框
        let export_a = Area { x, y: area.y + area.h - export_h, w, h: export_h };

        // 拼接列表
        if self.timeline.segments().is_empty() {
            surf.text(list_a, "暂无片段 · 点击「追加」", self.fonts.small, C_HINT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        } else {
            let row_h = px(28, dpi);
            let mut ry = list_a.y;
            let sel_id = self.timeline.selected_id();
            let segs = self.timeline.segments();
            let spans = self.timeline.spans();
            for (i, (seg, span)) in segs.iter().zip(spans.iter()).enumerate() {
                if ry + row_h > list_a.y + list_a.h {
                    break;
                }
                let ra = Area { x, y: ry, w, h: row_h };
                let is_sel = sel_id == Some(seg.id);
                if is_sel {
                    surf.fill(ra, C_BTN_HOVER);
                    surf.fill(Area { x, y: ry, w: 2, h: row_h }, C_TEAL);
                } else if self.hover == Some(Hit::SegRow(seg.id)) {
                    surf.fill(ra, C_ROW_HOVER);
                }
                surf.fill(Area { x, y: ry + row_h - 1, w, h: 1 }, C_HAIR);

                let name = &seg.source.name;
                surf.text(Area { x: x + px(10, dpi), y: ry, w: px(16, dpi), h: row_h }, &format!("{}", i + 1), self.fonts.small, C_HINT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                surf.text(Area { x: x + px(26, dpi), y: ry, w: (w - px(160, dpi)).max(24), h: row_h }, name, self.fonts.small, C_INK, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                let out_d = span.end.checked_sub(&span.start).map(|r| r.as_f64()).unwrap_or(0.0);
                let meta = format!("{}  {}", format_rate(&seg.speed), format_dur(out_d));
                surf.text(Area { x: x + w - px(132, dpi), y: ry, w: px(84, dpi), h: row_h }, &meta, self.fonts.small, C_SEC, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

                let up_a = Area { x: x + w - px(44, dpi), y: ry + px(5, dpi), w: px(18, dpi), h: px(18, dpi) };
                let dn_a = Area { x: x + w - px(24, dpi), y: ry + px(5, dpi), w: px(18, dpi), h: px(18, dpi) };
                self.hits.push((ra, Hit::SegRow(seg.id)));
                if i > 0 {
                    surf.icon(up_a.x + up_a.w / 2, up_a.y + up_a.h / 2, 0.85, IC_UP, C_HINT);
                    self.hits.push((up_a, Hit::SegUp(seg.id)));
                }
                if i + 1 < segs.len() {
                    surf.icon(dn_a.x + dn_a.w / 2, dn_a.y + dn_a.h / 2, 0.85, IC_DOWN, C_HINT);
                    self.hits.push((dn_a, Hit::SegDown(seg.id)));
                }
                ry += row_h;
            }
        }

        // 截帧条（小窗口压缩时隐藏，优先保住导出信息可读性）
        if frames_h > 0 {
            surf.fill(Area { x, y: frames_a.y, w, h: 1 }, C_LINE);
            surf.text(Area { x: x + px(10, dpi), y: frames_a.y + px(4, dpi), w: px(60, dpi), h: px(18, dpi) }, "截帧", self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            let clr_a = Area { x: x + w - px(52, dpi), y: frames_a.y + px(4, dpi), w: px(42, dpi), h: px(18, dpi) };
            surf.rounded(clr_a, px(4, dpi), C_WHITE, 1.0, Some((C_LINE, 1.0)));
            surf.text(clr_a, "清空", self.fonts.small, C_SEC, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.push((clr_a, Hit::ClearFrames));
            let thumb_h = (frames_h - px(30, dpi)).max(16);
            if self.captured.is_empty() {
                surf.text(Area { x: x + px(10, dpi), y: frames_a.y + px(24, dpi), w: w - px(20, dpi), h: thumb_h }, "尚未截帧", self.fonts.small, C_HINT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            } else {
                let mut fx = x + px(10, dpi);
                let fy = frames_a.y + px(24, dpi);
                let fw = px(44, dpi);
                let fh = px(30, dpi).min(thumb_h);
                for (i, frame) in self.captured.iter().enumerate() {
                    if fx + fw > x + w - px(8, dpi) {
                        break;
                    }
                    let fa = Area { x: fx, y: fy, w: fw, h: fh };
                    surf.blit_bgra(&frame.thumb, 60, 34, fa.x, fa.y, fa.w, fa.h);
                    surf.stroke_rect(fa, C_LINE);
                    self.hits.push((fa, Hit::CapturedFrame(i)));
                    fx += fw + px(4, dpi);
                }
            }
        }

        // 导出面板（独立内容区与上下内边距，文字绝不压底边框）
        surf.fill(export_a, C_CHROME);
        surf.fill(Area { x, y: export_a.y, w, h: 1 }, C_LINE);
        let mut ey = export_a.y + px(8, dpi);
        surf.text(Area { x: x + px(10, dpi), y: ey, w: px(32, dpi), h: px(22, dpi) }, "格式", self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        self.draw_seg_pair(surf, x + px(46, dpi), ey, [("MP4", self.export_format == ExportFormat::Mp4, Hit::FmtMp4), ("MOV", self.export_format == ExportFormat::Mov, Hit::FmtMov)]);
        ey += px(26, dpi);
        surf.text(Area { x: x + px(10, dpi), y: ey, w: px(32, dpi), h: px(22, dpi) }, "帧率", self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        self.draw_seg_pair(surf, x + px(46, dpi), ey, [("30 fps", self.export_fps == FrameRate::Fps30, Hit::Fps30), ("60 fps", self.export_fps == FrameRate::Fps60, Hit::Fps60)]);
        ey += px(26, dpi);

        let info = format!(
            "输出 {} · {} fps · {} 段 · {}",
            if self.export_format == ExportFormat::Mp4 { "MP4" } else { "MOV" },
            self.export_fps.fps(),
            self.timeline.segments().len(),
            format_dur(self.timeline.total().as_f64())
        );
        surf.text(Area { x: x + px(10, dpi), y: ey, w: w - px(20, dpi), h: px(18, dpi) }, &info, self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        ey += px(20, dpi);

        let go_a = Area { x: x + px(10, dpi), y: ey, w: w - px(20, dpi), h: px(28, dpi) };
        let enabled = !self.timeline.segments().is_empty() || self.export_job.is_some();
        let exporting = self.export_job.is_some();
        surf.rounded(
            go_a,
            px(6, dpi),
            if !enabled {
                C_DIS
            } else if self.hover == Some(Hit::ExportGo) {
                C_TEAL_HOVER
            } else {
                C_TEAL
            },
            1.0,
            None,
        );
        surf.text(go_a, if exporting { "取消导出" } else { "导出视频" }, self.fonts.semi, C_WHITE, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        if enabled {
            self.hits.push((go_a, Hit::ExportGo));
        }
        ey += px(34, dpi);

        // 进度条
        let bar_a = Area { x: x + px(10, dpi), y: ey, w: w - px(20, dpi), h: px(4, dpi) };
        surf.fill(bar_a, C_LINE_SOFT);
        if let Some(job) = &self.export_job {
            if let Ok(guard) = job.state.lock() {
                let p = guard.progress;
                let frac = if p.video_frames_total > 0 {
                    (p.video_frames_done as f64 / p.video_frames_total as f64).clamp(0.05, 1.0)
                } else {
                    0.1
                };
                surf.fill(Area { x: bar_a.x, y: bar_a.y, w: (bar_a.w as f64 * frac).round() as i32, h: bar_a.h }, C_TEAL);
            }
        }
        let note_top = ey + px(8, dpi);
        let note_bottom = export_a.y + export_a.h - px(6, dpi);
        let note_a = Area {
            x: x + px(10, dpi),
            y: note_top,
            w: (w - px(20, dpi)).max(10),
            h: (note_bottom - note_top).max(px(16, dpi)),
        };
        let note_color = if self.export_note.contains("失败")
            || self.export_note.contains("残留")
            || self.export_note.contains("无法")
        {
            C_ERR
        } else if self.export_note.contains("导出完成") {
            C_TEAL
        } else if self.export_job.is_some() {
            C_SEC
        } else {
            C_HINT
        };
        surf.text(
            note_a,
            &self.export_note,
            self.fonts.small,
            note_color,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if !self.export_note.is_empty() {
            self.hits.push((note_a, Hit::ExportNote));
        }
    }

    unsafe fn draw_seg_pair(&mut self, surf: &SurfaceView, x: i32, y: i32, pair: [(&str, bool, Hit); 2]) {
        let dpi = self.dpi;
        let bw = px(56, dpi);
        let bh = px(22, dpi);
        for (i, (label, on, hit)) in pair.into_iter().enumerate() {
            let ba = Area { x: x + i as i32 * bw, y, w: bw, h: bh };
            surf.fill(ba, if on { C_TEAL } else { C_WHITE });
            surf.stroke_rect(ba, C_LINE);
            surf.text(ba, label, self.fonts.small, if on { C_WHITE } else { C_SEC }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.push((ba, hit));
        }
    }

    unsafe fn paint_speed_popover(&mut self, surf: &SurfaceView) {
        let Some(seg) = self.timeline.selected_segment() else {
            return;
        };
        let dpi = self.dpi;
        let max_w = (self.width - px(16, dpi)).max(px(200, dpi));
        let pw = px(SPEED_POP_W, dpi).min(max_w);
        let ph = px(SPEED_POP_H, dpi);
        let left = self
            .speed_btn_area
            .x
            .clamp(px(8, dpi), (self.width - pw - px(8, dpi)).max(px(8, dpi)));
        let mut top = self.speed_btn_area.y + self.speed_btn_area.h + px(4, dpi);
        if top + ph > self.height - px(8, dpi) {
            top = (self.speed_btn_area.y - ph - px(4, dpi)).max(px(8, dpi));
        }
        let pop = Area { x: left, y: top, w: pw, h: ph };
        self.speed_pop_area = pop;
        surf.shadow(pop, px(8, dpi));
        surf.rounded(pop, px(8, dpi), C_WHITE, 1.0, Some((C_LINE, 1.0)));

        // 头行：变速 + 1.50× + 复位 1×
        let pad_x = px(12, dpi);
        let head_y = pop.y + px(9, dpi);
        surf.text(Area { x: pop.x + pad_x, y: head_y, w: px(32, dpi), h: px(20, dpi) }, "变速", self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        surf.text(Area { x: pop.x + pad_x + px(34, dpi), y: head_y, w: px(78, dpi), h: px(20, dpi) }, &format_rate(&seg.speed), self.fonts.speed_big, C_TEAL, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        let rst_w = px(58, dpi);
        let rst_a = Area { x: pop.x + pop.w - pad_x - rst_w, y: head_y - px(1, dpi), w: rst_w, h: px(22, dpi) };
        surf.rounded(rst_a, px(5, dpi), if self.hover == Some(Hit::SpeedReset) { C_BTN_HOVER } else { C_BTN }, 1.0, Some((C_LINE, 1.0)));
        surf.text(rst_a, "复位 1×", self.fonts.small, C_INK, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

        // 对数滑条（0.1×–10×，1× 居中）
        let slider_a = Area { x: pop.x + pad_x, y: head_y + px(28, dpi), w: pop.w - pad_x * 2, h: px(22, dpi) };
        self.speed_slider_area = slider_a;
        let thumb_r = px(7, dpi);
        let track_x = slider_a.x + thumb_r;
        let track_w = (slider_a.w - thumb_r * 2).max(10);
        let track_cy = slider_a.y + slider_a.h / 2;
        surf.rounded(Area { x: track_x, y: track_cy - 1, w: track_w, h: 3 }, 1, C_LINE, 1.0, None);
        // 中心 1× 竖线
        let mid_x = track_x + track_w / 2;
        surf.fill(Area { x: mid_x, y: track_cy - px(6, dpi), w: 1, h: px(12, dpi) }, C_LINE);
        // 圆形 SDF 滑块
        let t = speed_to_t(seg.speed.as_f64());
        let thumb_x = track_x + (t * track_w as f64).round() as i32;
        surf.rounded(Area { x: thumb_x - thumb_r, y: track_cy - thumb_r, w: thumb_r * 2, h: thumb_r * 2 }, thumb_r, C_WHITE, 1.0, Some((C_TEAL, 2.0)));

        // 刻度按钮
        let tick_y = slider_a.y + slider_a.h + px(2, dpi);
        let mut tick_hits = Vec::new();
        for rate in SPEED_TICKS {
            let tx = track_x + (speed_to_t(rate) * track_w as f64).round() as i32;
            surf.fill(Area { x: tx, y: tick_y - 2, w: 1, h: 4 }, C_LINE);
            let label = if rate < 1.0 { format!("{rate}×") } else { format!("{}×", rate as u32) };
            let ta = Area { x: tx - px(16, dpi), y: tick_y + 2, w: px(32, dpi), h: px(16, dpi) };
            let is_one = (rate - 1.0).abs() < 1e-6;
            surf.text(ta, &label, if is_one { self.fonts.semi } else { self.fonts.small }, if is_one { C_TEAL } else { C_HINT }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            tick_hits.push((ta, Hit::SpeedTick((rate * 100.0).round() as u64)));
        }

        // 实时时长 readout
        let seg_dur = seg.output_duration().map(|r| r.as_f64()).unwrap_or(0.0);
        let total_dur = self.timeline.total().as_f64();
        let dur_text = format!("片段 {} · 全片 {}", format_dur(seg_dur), format_dur(total_dur));
        surf.text(Area { x: pop.x + pad_x, y: tick_y + px(22, dpi), w: pop.w - pad_x * 2, h: px(18, dpi) }, &dur_text, self.fonts.small, C_SEC, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

        // 确保浮层本身拦截点击，滑条/复位/刻度优先于背景
        self.hits.push((pop, Hit::SpeedPopBg));
        self.hits.push((rst_a, Hit::SpeedReset));
        self.hits.push((slider_a, Hit::SpeedSlider));
        for th in tick_hits {
            self.hits.push(th);
        }
    }

    unsafe fn paint_status(&mut self, surf: &SurfaceView, area: Area) {
        let dpi = self.dpi;
        let msg_color = if self.status_err { C_ERR } else { C_SEC };
        let mode_tag = "Alt+J · 纯画面剪辑";
        let pad_x = px(12, dpi);
        let pad_y = px(4, dpi);
        let text_h = (area.h - pad_y * 2).max(px(14, dpi));
        let text_y = area.y + (area.h - text_h) / 2;
        let show_right = area.w >= px(520, dpi);
        let right_w = if show_right {
            px(204, dpi).min((area.w / 3).max(px(120, dpi)))
        } else {
            0
        };
        let left_w = (area.w - pad_x * 2 - if show_right { right_w + px(10, dpi) } else { 0 }).max(40);
        let left_a = Area {
            x: area.x + pad_x,
            y: text_y,
            w: left_w,
            h: text_h,
        };
        surf.text(
            left_a,
            &self.status_msg,
            self.fonts.small,
            msg_color,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        if !self.status_msg.is_empty() {
            self.hits.push((left_a, Hit::StatusNote));
        }
        if show_right {
            surf.text(
                Area {
                    x: area.x + area.w - pad_x - right_w,
                    y: text_y,
                    w: right_w,
                    h: text_h,
                },
                mode_tag,
                self.fonts.small,
                C_HINT,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    }
}

impl DragState {
    fn clone_trim(&self) -> Option<Self> {
        match self {
            Self::Trim {
                id,
                side,
                start_x,
                orig_in,
                orig_out,
                speed,
                per_px_secs,
                span_dur_secs,
            } => Some(Self::Trim {
                id: *id,
                side: *side,
                start_x: *start_x,
                orig_in: orig_in.clone(),
                orig_out: orig_out.clone(),
                speed: speed.clone(),
                per_px_secs: *per_px_secs,
                span_dur_secs: *span_dur_secs,
            }),
            _ => None,
        }
    }
}

struct SurfaceView {
    dc: HDC,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl SurfaceView {
    unsafe fn fill(&self, r: Area, hex: u32) {
        let b = (hex & 0xFF) as u8;
        let g = ((hex >> 8) & 0xFF) as u8;
        let red = ((hex >> 16) & 0xFF) as u8;
        let x0 = r.x.max(0);
        let y0 = r.y.max(0);
        let x1 = (r.x + r.w).min(self.w);
        let y1 = (r.y + r.h).min(self.h);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let pixels = slice::from_raw_parts_mut(self.bits, (self.w as usize) * (self.h as usize) * 4);
        for y in y0..y1 {
            let row = (y as usize) * (self.w as usize) * 4;
            for x in x0..x1 {
                let off = row + (x as usize) * 4;
                pixels[off] = b;
                pixels[off + 1] = g;
                pixels[off + 2] = red;
                pixels[off + 3] = 255;
            }
        }
    }

    unsafe fn stroke_rect(&self, r: Area, hex: u32) {
        self.fill(Area { x: r.x, y: r.y, w: r.w, h: 1 }, hex);
        self.fill(Area { x: r.x, y: r.y + r.h - 1, w: r.w, h: 1 }, hex);
        self.fill(Area { x: r.x, y: r.y, w: 1, h: r.h }, hex);
        self.fill(Area { x: r.x + r.w - 1, y: r.y, w: 1, h: r.h }, hex);
    }

    unsafe fn raster(&self, r: Area, hex: u32, alpha: impl Fn(i32, i32) -> f32) {
        let b = (hex & 0xFF) as u32;
        let g = ((hex >> 8) & 0xFF) as u32;
        let red = ((hex >> 16) & 0xFF) as u32;
        let pixels = slice::from_raw_parts_mut(self.bits, (self.w as usize) * (self.h as usize) * 4);
        for y in r.y.max(0)..(r.y + r.h).min(self.h) {
            for x in r.x.max(0)..(r.x + r.w).min(self.w) {
                let a = (alpha(x, y).clamp(0.0, 1.0) * 255.0).round() as u32;
                if a == 0 {
                    continue;
                }
                let off = ((y * self.w + x) * 4) as usize;
                let inv = 255 - a;
                pixels[off] = ((pixels[off] as u32 * inv + b * a + 127) / 255) as u8;
                pixels[off + 1] = ((pixels[off + 1] as u32 * inv + g * a + 127) / 255) as u8;
                pixels[off + 2] = ((pixels[off + 2] as u32 * inv + red * a + 127) / 255) as u8;
                pixels[off + 3] = 255;
            }
        }
    }

    unsafe fn rounded(&self, r: Area, radius: i32, hex: u32, opacity: f32, border: Option<(u32, f32)>) {
        let d = |x, y| distance(r, radius as f32, x as f32 + 0.5, y as f32 + 0.5);
        if opacity > 0.0 {
            self.raster(inset(r, -1), hex, |x, y| (0.5 - d(x, y)).clamp(0.0, 1.0) * opacity);
        }
        if let Some((edge, width)) = border {
            self.raster(inset(r, -1), edge, |x, y| {
                (0.5 - d(x, y)).clamp(0.0, 1.0) - (0.5 - width - d(x, y)).clamp(0.0, 1.0)
            });
        }
    }

    unsafe fn shadow(&self, r: Area, radius: i32) {
        for (offset, blur, opacity) in [(2, 6, 0.10), (6, 14, 0.14)] {
            let shifted = Area { y: r.y + offset, ..r };
            self.raster(inset(shifted, -blur), 0x0B1F1D, |x, y| {
                let d = distance(shifted, radius as f32, x as f32 + 0.5, y as f32 + 0.5);
                (1.0 - d / blur as f32).clamp(0.0, 1.0).powi(2) * opacity
            });
        }
    }

    unsafe fn icon(&self, cx: i32, cy: i32, scale: f32, strokes: &[Stroke], hex: u32) {
        let half_w = 0.65_f32;
        let radius = (8.5 * scale).ceil() as i32;
        let r = Area {
            x: cx - radius,
            y: cy - radius,
            w: radius * 2 + 1,
            h: radius * 2 + 1,
        };
        self.raster(r, hex, |x, y| {
            let lx = (x as f32 + 0.5 - cx as f32) / scale.max(0.1);
            let ly = (y as f32 + 0.5 - cy as f32) / scale.max(0.1);
            let mut min_d = f32::INFINITY;
            for &s in strokes {
                min_d = min_d.min(s.distance((lx, ly)));
            }
            (0.5 + (half_w - min_d) * scale).clamp(0.0, 1.0)
        });
    }

    unsafe fn blit_bgra(&self, bgra: &[u8], src_w: i32, src_h: i32, dx: i32, dy: i32, dw: i32, dh: i32) {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: src_w,
                biHeight: -src_h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            },
            bmiColors: [zeroed(); 1],
        };
        GdiFlush();
        StretchDIBits(
            self.dc,
            dx,
            dy,
            dw,
            dh,
            0,
            0,
            src_w,
            src_h,
            bgra.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }

    unsafe fn text(&self, area: Area, text: &str, font: HFONT, hex: u32, flags: u32) {
        if area.w <= 0 || area.h <= 0 || text.is_empty() {
            return;
        }
        let old = SelectObject(self.dc, font);
        SetBkMode(self.dc, TRANSPARENT as i32);
        SetTextColor(self.dc, color_rgb(hex));
        let mut rect = RECT {
            left: area.x,
            top: area.y,
            right: area.x + area.w,
            bottom: area.y + area.h,
        };
        let utf16: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(self.dc, utf16.as_ptr(), utf16.len() as i32, &mut rect, flags | DT_NOPREFIX);
        SelectObject(self.dc, old);
    }
}

// ── 窗口过程 ─────────────────────────────────────────────────────────────────

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CREATE {
        let state = Box::new(AppState::new(hwnd));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        SetTimer(hwnd, TIMER_POLL, 50, None);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;
    match msg {
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam as *mut MINMAXINFO);
            mmi.ptMinTrackSize.x = px(MIN_W, app.dpi);
            mmi.ptMinTrackSize.y = px(MIN_H, app.dpi);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            let nw = (lparam & 0xFFFF) as i16 as i32;
            let nh = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            if nw > 0 && nh > 0 {
                app.width = nw;
                app.height = nh;
                if let Some(preview) = &app.preview {
                    let pw = (nw - px(SIDE_W, app.dpi)).max(160) as u32;
                    let ph = (nh - px(220, app.dpi)).max(120) as u32;
                    let _ = preview.update_viewport(pw, ph);
                }
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_DPICHANGED => {
            let dpi = (wparam & 0xFFFF) as u32;
            if dpi >= 96 {
                app.dpi = dpi;
                app.fonts = FontSet::new(dpi);
                let suggested = &*(lparam as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_DROPFILES => {
            let hdrop = wparam as HDROP;
            let (paths, failed) = collect_dropped_paths(hdrop);
            DragFinish(hdrop);
            app.enqueue_import_paths(paths, failed);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            app.on_pointer_down(x, y);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONDBLCLK => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            app.on_dblclick(x, y);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            app.on_pointer_move(x, y);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONUP => {
            app.finish_drag();
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as i16 as i32;
            if app.zoom > 1.0 {
                app.scroll_x -= (delta as f64 / 120.0) * px(80, app.dpi) as f64;
                app.clamp_scroll();
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_TIMER if wparam == TIMER_POLL => {
            app.poll_imports();
            app.poll_export();
            let playing = app.preview.as_ref().is_some_and(|p| p.snapshot().state == PreviewState::Playing);
            if playing || app.active_import.is_some() || !app.import_queue.is_empty() || app.export_job.is_some() {
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_QC_NOTIFY | WM_QC_THUMB | WM_QC_EXPORT => {
            if msg == WM_QC_EXPORT {
                app.poll_export();
            }
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_PAINT => {
            let mut ps = zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            app.paint(hdc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_CLOSE => {
            if let Some(job) = &app.export_job {
                job.cancel();
            }
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_POLL);
            INSTANCE.with(|slot| *slot.borrow_mut() = None);
            let mut boxed = Box::from_raw(ptr);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            boxed.import_queue.clear();
            if let Some((_, job)) = boxed.active_import.take() {
                job.cancel();
            }
            if let Some(job) = boxed.export_job.take() {
                job.cancel();
            }
            if let Some(preview) = boxed.preview.take() {
                // 避免驱动停止慢时卡死 UI 消息循环
                std::thread::Builder::new()
                    .name("keymint-qc-close".into())
                    .spawn(move || preview.close())
                    .ok();
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_shortcut_guards_repeat_selection_modifiers_popover_and_input() {
        assert!(should_delete_on_key(VK_DELETE, false, false, false, true, false, false));
        assert!(should_delete_on_key(VK_BACK, false, false, false, true, false, false));
        // 长按重复、无选中、修饰键、变速浮层打开、输入框聚焦均不得误删
        assert!(!should_delete_on_key(VK_DELETE, true, false, false, true, false, false));
        assert!(!should_delete_on_key(VK_BACK, true, false, false, true, false, false));
        assert!(!should_delete_on_key(VK_DELETE, false, false, false, false, false, false));
        assert!(!should_delete_on_key(VK_DELETE, false, true, false, true, false, false));
        assert!(!should_delete_on_key(VK_DELETE, false, false, true, true, false, false));
        assert!(!should_delete_on_key(VK_DELETE, false, false, false, true, true, false));
        assert!(!should_delete_on_key(VK_BACK, false, false, false, true, false, true));
        assert!(!should_delete_on_key(VK_SPACE, false, false, false, true, false, false));
    }

    #[test]
    fn timeline_click_seeks_only_on_ruler_not_track() {
        assert!(should_seek_on_timeline_click(true));
        assert!(!should_seek_on_timeline_click(false));
    }

    #[test]
    fn export_and_status_layouts_keep_vertical_padding_across_dpis_and_min_window() {
        for dpi in [96u32, 120, 144] {
            let st_h = status_bar_height(dpi);
            let pad_y = px(4, dpi);
            let font_h = px(11, dpi);
            let text_h = (st_h - pad_y * 2).max(px(14, dpi));
            assert!(text_h >= font_h + 2, "dpi={dpi} st_h={st_h} text_h={text_h}");
            assert!(st_h - (pad_y + text_h) >= 4, "status bottom margin too small at dpi={dpi}");

            let export_h = export_panel_height(dpi);
            let note_top = px(8 + 26 + 26 + 20 + 34 + 8, dpi);
            let note_bottom = export_h - px(6, dpi);
            assert!(
                note_bottom - note_top >= px(16, dpi),
                "dpi={dpi} export_h={export_h} note_h={}",
                note_bottom - note_top
            );

            // 最小窗口 620x470（逻辑像素）和默认 1120x720 下均不越界
            for (win_w, win_h) in [(MIN_W, MIN_H), (DEFAULT_W, DEFAULT_H)] {
                let w = px(win_w, dpi);
                let h = px(win_h, dpi);
                let tb_h = px(38, dpi);
                let body_h = h - tb_h - st_h;
                let side_h = if w <= px(900, dpi) {
                    let min_export = export_panel_height(dpi);
                    let preferred_side = min_export + px(92, dpi);
                    let max_side = (body_h - px(160, dpi)).max(min_export);
                    preferred_side.min(max_side).min(body_h)
                } else {
                    body_h
                };
                let head_h = px(28, dpi);
                let (list_h, frames_h, ex_h) = side_panel_heights(side_h, head_h, dpi);
                assert_eq!(ex_h, export_h, "export panel must keep full height at {win_w}x{win_h}@{dpi}");
                assert!(head_h + list_h + frames_h + ex_h <= side_h, "side panel overflow at {win_w}x{win_h}@{dpi}");
            }
        }
    }
}
