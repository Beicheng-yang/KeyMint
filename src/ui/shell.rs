use super::controls::*;
use crate::core::{gfx::*, win::*};

pub const DECORATION_CLASS: &str = "KeyMint.Shell.Decoration";
pub const SHADOW_MARGIN: i32 = 32;

pub unsafe fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    (r.right, r.bottom)
}

pub unsafe fn work_area(hwnd: HWND) -> RECT {
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    info.rcWork
}

pub unsafe fn dialog_message(windows: &std::cell::RefCell<Vec<HWND>>, msg: &MSG) -> bool {
    if msg.hwnd.is_null() || windows.borrow().is_empty() {
        return false;
    }
    let root = GetAncestor(msg.hwnd, GA_ROOT);
    // IsDialogMessageW 可能同步关闭窗口，调用前释放列表借用。
    let active = windows.borrow().contains(&root);
    active && IsDialogMessageW(root, msg) != 0
}

pub unsafe fn close_dialogs(windows: &std::cell::RefCell<Vec<HWND>>) {
    let windows = windows.borrow().clone();
    for window in windows {
        if IsWindow(window) != 0 {
            DestroyWindow(window);
        }
    }
}

pub fn point(l: LPARAM) -> (i32, i32) {
    (l as i16 as i32, (l >> 16) as i16 as i32)
}

pub unsafe fn register(class: &str, proc: WNDPROC) -> Result<()> {
    let class = wide(class);
    let instance = GetModuleHandleW(null());
    let mut existing: WNDCLASSW = zeroed();
    if GetClassInfoW(instance, class.as_ptr(), &mut existing) != 0 {
        return Ok(());
    }
    let wc = WNDCLASSW {
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        lpfnWndProc: proc,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 {
        return Err(format!("无法注册窗口：{}", std::io::Error::last_os_error()));
    }
    Ok(())
}

pub unsafe fn present(hwnd: HWND, s: &Surface, at: Option<POINT>) -> Result<()> {
    let size = SIZE { cx: s.w, cy: s.h };
    let source = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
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
            "无法提交圆角窗口：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub struct Layer {
    pub area: Area,
    pub dpi: u32,
    background: Surface,
    pub frame: Surface,
}

impl Layer {
    pub unsafe fn new(w: i32, h: i32, dpi: u32) -> Result<Self> {
        Self::with_fill(w, h, dpi, WINDOW)
    }

    unsafe fn with_fill(w: i32, h: i32, dpi: u32, fill: u32) -> Result<Self> {
        let margin = px(SHADOW_MARGIN, dpi);
        let area = Area {
            x: margin,
            y: margin,
            w,
            h,
        };
        let background = Surface::new(w + 2 * margin, h + 2 * margin)?;
        let frame = Surface::new(background.w, background.h)?;
        background
            .bits
            .write_bytes(0, (background.w * background.h * 4) as usize);
        let radius = px(12, dpi);
        window_shadow(&background, area, radius, dpi);
        shape(&background, area, radius, fill, SOFT, dpi);
        Ok(Self {
            area,
            dpi,
            background,
            frame,
        })
    }

    pub unsafe fn reset(&self) {
        BitBlt(
            self.frame.dc,
            0,
            0,
            self.frame.w,
            self.frame.h,
            self.background.dc,
            0,
            0,
            SRCCOPY,
        );
    }

    pub fn local(&self, x: i32, y: i32, w: i32, h: i32) -> Area {
        let r = rect(self.dpi, x, y, w, h);
        Area {
            x: r.x + self.area.x,
            y: r.y + self.area.y,
            ..r
        }
    }
}

unsafe extern "system" fn decoration(hwnd: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        _ => DefWindowProcW(hwnd, m, w, l),
    }
}

pub struct Backdrop {
    hwnd: HWND,
    layer: Option<Layer>,
    inset: i32,
    fill: u32,
}

impl Backdrop {
    pub unsafe fn new() -> Result<Self> {
        Self::with_style(5, WINDOW)
    }

    pub unsafe fn with_style(inset: i32, fill: u32) -> Result<Self> {
        register(DECORATION_CLASS, Some(decoration))?;
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            wide(DECORATION_CLASS).as_ptr(),
            null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "无法创建窗口装饰：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            hwnd,
            layer: None,
            inset,
            fill,
        })
    }

    pub unsafe fn sync(&mut self, host: HWND, dpi: u32, visible: Option<bool>) -> Result<()> {
        let mut r: RECT = zeroed();
        GetWindowRect(host, &mut r);
        let inset = px(self.inset, dpi);
        let margin = px(SHADOW_MARGIN, dpi) + inset;
        let w = r.right - r.left + 2 * inset;
        let h = r.bottom - r.top + 2 * inset;
        if self
            .layer
            .as_ref()
            .is_none_or(|layer| layer.area.w != w || layer.area.h != h || layer.dpi != dpi)
        {
            let layer = Layer::with_fill(w, h, dpi, self.fill)?;
            layer.reset();
            present(
                self.hwnd,
                &layer.frame,
                Some(POINT {
                    x: r.left - margin,
                    y: r.top - margin,
                }),
            )?;
            self.layer = Some(layer);
        }
        // Match the host's band before putting the unowned decoration immediately behind it.
        let top = GetWindowLongW(host, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST;
        if GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != top {
            SetWindowPos(
                self.hwnd,
                if top != 0 {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        let visibility =
            if visible.unwrap_or_else(|| IsWindowVisible(host) != 0) && IsIconic(host) == 0 {
                SWP_SHOWWINDOW
            } else {
                SWP_HIDEWINDOW
            };
        if SetWindowPos(
            self.hwnd,
            host,
            r.left - margin,
            r.top - margin,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | visibility,
        ) == 0
        {
            return Err(format!(
                "无法同步圆角窗口：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

pub unsafe fn monitor(monitor: HMONITOR) -> Result<(RECT, RECT, u32)> {
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return Err("无法读取显示器工作区。".into());
    }
    let mut dpi = 96;
    let mut vertical = 96;
    if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) < 0 {
        return Err("无法读取显示器 DPI。".into());
    }
    Ok((info.rcWork, info.rcMonitor, dpi))
}
