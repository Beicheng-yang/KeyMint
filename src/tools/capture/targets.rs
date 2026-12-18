use super::*;
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};

// Snapshot top-level windows in front-to-back order before showing the capture overlay.
pub unsafe fn snapshot(x: i32, y: i32, w: i32, h: i32) -> Vec<Area> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> i32 {
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 || hwnd == GetShellWindow() {
            return 1;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as _,
            (&mut cloaked as *mut u32).cast(),
            4,
        );
        if cloaked != 0 {
            return 1;
        }
        let mut class = [0u16; 128];
        let n = GetClassNameW(hwnd, class.as_mut_ptr(), 128);
        if matches!(
            String::from_utf16_lossy(&class[..n as usize]).as_str(),
            "Progman" | "WorkerW" | "tooltips_class32" | crate::ui::shell::DECORATION_CLASS
        ) {
            return 1;
        }
        let mut r: RECT = zeroed();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as _,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as _,
        ) < 0
            || r.left >= r.right
            || r.top >= r.bottom
        {
            if GetWindowRect(hwnd, &mut r) == 0 {
                return 1;
            }
        }
        (*(data as *mut Vec<RECT>)).push(r);
        1
    }
    let mut rects = Vec::<RECT>::new();
    EnumWindows(Some(collect), &mut rects as *mut _ as isize);
    rects
        .into_iter()
        .filter_map(|r| {
            let left = (r.left - x).clamp(0, w);
            let right = (r.right - x).clamp(0, w);
            let top = (r.top - y).clamp(0, h);
            let bottom = (r.bottom - y).clamp(0, h);
            (right > left && bottom > top).then_some(Area {
                x: left,
                y: top,
                w: right - left,
                h: bottom - top,
            })
        })
        .collect()
}
