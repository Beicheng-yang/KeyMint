use super::{
    controls::*,
    shell::{self, Backdrop},
};
use crate::core::{
    gfx::{Area, Surface},
    win::*,
};
use std::cell::Cell;
use windows_sys::Win32::{
    System::SystemServices::SS_CENTERIMAGE,
    UI::Controls::{
        DRAWITEMSTRUCT, EM_SETLIMITTEXT, EM_SETMARGINS, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
    },
};

pub struct Form {
    pub dpi: u32,
    pub hwnd: HWND,
    font: HFONT,
    heading_font: HFONT,
    backdrop: Backdrop,
    hovered: Cell<HWND>,
}

impl Form {
    pub unsafe fn new(hwnd: HWND, fill: u32) -> Result<Self> {
        let backdrop = Backdrop::with_style(0, fill)?;
        let dpi = GetDpiForWindow(hwnd).max(96);
        Ok(Self {
            dpi,
            hwnd,
            font: font(13, dpi, false, false),
            heading_font: font(18, dpi, true, false),
            backdrop,
            hovered: Cell::new(null_mut()),
        })
    }

    pub unsafe fn placement(&mut self, anchor: HWND, width: i32, height: i32) -> Result<()> {
        let (work, _, dpi) = shell::monitor(MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST))?;
        self.set_dpi(dpi);
        let (w, h) = (px(width, dpi), px(height, dpi));
        let mut r = work;
        if IsWindowVisible(anchor) != 0 && IsIconic(anchor) == 0 {
            GetWindowRect(anchor, &mut r);
        }
        let x = ((r.left + r.right - w) / 2).clamp(work.left, (work.right - w).max(work.left));
        let y = ((r.top + r.bottom - h) / 2).clamp(work.top, (work.bottom - h).max(work.top));
        SetWindowPos(
            self.hwnd,
            null_mut(),
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        Ok(())
    }

    pub unsafe fn set_dpi(&mut self, dpi: u32) {
        if self.dpi != dpi {
            self.clear();
            self.update_dpi_keep_children(dpi);
        }
    }

    pub unsafe fn update_dpi_keep_children(&mut self, dpi: u32) {
        if self.dpi != dpi {
            DeleteObject(self.font);
            DeleteObject(self.heading_font);
            self.dpi = dpi;
            self.font = font(13, dpi, false, false);
            self.heading_font = font(18, dpi, true, false);
        }
    }

    pub unsafe fn sync(&mut self, visible: Option<bool>) -> Result<()> {
        self.backdrop.sync(self.hwnd, self.dpi, visible)
    }

    pub unsafe fn control(
        &self,
        id: i32,
        class: &str,
        text: &str,
        style: u32,
        bounds: (i32, i32, i32, i32),
    ) -> HWND {
        let (x, y, w, h) = bounds;
        let d = self.dpi;
        let child = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            px(x, d),
            px(y, d),
            px(w, d),
            px(h, d),
            self.hwnd,
            id as isize as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        SendMessageW(child, WM_SETFONT, self.font as usize, 1);
        if class == "EDIT" {
            SendMessageW(
                child,
                EM_SETMARGINS,
                3,
                ((px(7, d) << 16) | px(7, d)) as isize,
            );
            SendMessageW(child, EM_SETLIMITTEXT, 32767, 0);
        }
        child
    }

    pub unsafe fn label(&self, text: &str, bounds: (i32, i32, i32, i32)) -> HWND {
        self.control(0, "STATIC", text, SS_CENTERIMAGE as u32, bounds)
    }

    pub unsafe fn heading(&self, text: &str, bounds: (i32, i32, i32, i32)) -> HWND {
        let child = self.label(text, bounds);
        SendMessageW(child, WM_SETFONT, self.heading_font as usize, 1);
        child
    }

    pub unsafe fn button(&self, id: i32, text: &str, bounds: (i32, i32, i32, i32)) -> HWND {
        self.control(id, "BUTTON", text, BS_OWNERDRAW as u32 | WS_TABSTOP, bounds)
    }

    pub unsafe fn edit(&self, id: i32, text: &str, bounds: (i32, i32, i32, i32)) -> HWND {
        self.control(
            id,
            "EDIT",
            text,
            ES_AUTOHSCROLL as u32 | WS_BORDER | WS_TABSTOP,
            bounds,
        )
    }

    pub unsafe fn get(&self, id: i32) -> String {
        window_text(GetDlgItem(self.hwnd, id))
    }

    pub unsafe fn set(&self, id: i32, value: &str) {
        SetDlgItemTextW(self.hwnd, id, wide(value).as_ptr());
    }

    pub unsafe fn update_hover(&self) {
        let mut point = zeroed();
        GetCursorPos(&mut point);
        let under = WindowFromPoint(point);
        let child = if GetParent(under) == self.hwnd
            && GetWindowLongW(under, GWL_STYLE) as u32 & BS_TYPEMASK as u32 == BS_OWNERDRAW as u32
        {
            under
        } else {
            null_mut()
        };
        let old = self.hovered.replace(child);
        if old != child {
            if !old.is_null() {
                InvalidateRect(old, null(), 0);
            }
            if !child.is_null() {
                InvalidateRect(child, null(), 0);
            }
        }
    }

    pub unsafe fn clear(&self) {
        self.hovered.set(null_mut());
        self.clear_except(|_| false);
    }

    pub unsafe fn clear_except(&self, keep: impl Fn(i32) -> bool) {
        let mut child = GetWindow(self.hwnd, GW_CHILD);
        while !child.is_null() {
            let next = GetWindow(child, GW_HWNDNEXT);
            if !keep(GetDlgCtrlID(child)) {
                if self.hovered.get() == child {
                    self.hovered.set(null_mut());
                }
                DestroyWindow(child);
            }
            child = next;
        }
    }
}

impl Drop for Form {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font);
            DeleteObject(self.heading_font);
        }
    }
}

pub unsafe fn window_text(hwnd: HWND) -> String {
    let mut text = vec![0; GetWindowTextLengthW(hwnd) as usize + 1];
    let len = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
    String::from_utf16_lossy(&text[..len as usize])
}

pub unsafe fn fill(dc: HDC, r: &RECT, color: u32) {
    let previous = SetDCBrushColor(dc, colorref(color));
    FillRect(dc, r, GetStockObject(DC_BRUSH));
    SetDCBrushColor(dc, previous);
}

pub unsafe fn draw_button(
    item: &DRAWITEMSTRUCT,
    dpi: u32,
    selected: bool,
    primary: bool,
    pill: bool,
) {
    let r = item.rcItem;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return;
    }
    let Ok(surface) = Surface::new(w, h) else {
        return;
    };
    let area = Area { x: 0, y: 0, w, h };
    let mut local = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    let down = item.itemState & ODS_SELECTED != 0;
    let focus = item.itemState & ODS_FOCUS != 0;
    let disabled = item.itemState & ODS_DISABLED != 0;
    let mut point = zeroed();
    GetCursorPos(&mut point);
    let hover = WindowFromPoint(point) == item.hwndItem && !disabled;
    let bg = if primary && !disabled {
        if down {
            TEAL_PRESSED
        } else if hover {
            TEAL_HOVER
        } else {
            TEAL
        }
    } else if selected || hover {
        0xFFE3F4F0
    } else {
        0xFFEDF3F1
    };
    let border = if focus || selected || hover {
        TEAL
    } else {
        0xFFD9E4E1
    };
    let radius = if pill { h / 2 } else { px(8, dpi) };
    // Both callers draw on white. The SDF stroke lies inside the bounds.
    fill(surface.dc, &local, WHITE);
    shape(&surface, area, radius, bg, border, 96);

    let caption = wide(&window_text(item.hwndItem));
    let font = GetCurrentObject(item.hDC, OBJ_FONT as u32);
    let old_font = SelectObject(surface.dc, font);
    SetBkMode(surface.dc, TRANSPARENT as i32);
    SetTextColor(
        surface.dc,
        colorref(if disabled {
            HINT
        } else if primary {
            WHITE
        } else if selected {
            TEAL
        } else {
            SECONDARY
        }),
    );
    DrawTextW(
        surface.dc,
        caption.as_ptr(),
        -1,
        &mut local,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    if !old_font.is_null() {
        SelectObject(surface.dc, old_font);
    }
    BitBlt(item.hDC, r.left, r.top, w, h, surface.dc, 0, 0, SRCCOPY);
}

#[repr(C, align(4))]
struct Template {
    head: DLGTEMPLATE,
    menu: u16,
    class: u16,
    title: u16,
}

impl Template {
    const EMPTY: Self = Self {
        head: DLGTEMPLATE {
            style: WS_POPUP | WS_CLIPCHILDREN | WS_SYSMENU,
            dwExtendedStyle: WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT,
            cdit: 0,
            x: 0,
            y: 0,
            cx: 1,
            cy: 1,
        },
        menu: 0,
        class: 0,
        title: 0,
    };
}

pub unsafe fn modal(owner: HWND, proc: DLGPROC, data: LPARAM) -> Result<()> {
    let template = Template::EMPTY;
    if DialogBoxIndirectParamW(GetModuleHandleW(null()), &template.head, owner, proc, data) == -1 {
        Err(format!(
            "无法打开对话框：{}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

pub unsafe fn modeless(owner: HWND, proc: DLGPROC, data: LPARAM, ex_style: u32) -> Result<HWND> {
    let mut template = Template::EMPTY;
    template.head.dwExtendedStyle |= ex_style;
    let hwnd =
        CreateDialogIndirectParamW(GetModuleHandleW(null()), &template.head, owner, proc, data);
    if hwnd.is_null() {
        Err(format!(
            "无法打开对话框：{}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(hwnd)
    }
}

pub unsafe fn round(hwnd: HWND, dpi: u32) {
    let mut r = zeroed();
    GetClientRect(hwnd, &mut r);
    if r.right > 0 && r.bottom > 0 {
        let corner = px(24, dpi);
        let region = CreateRoundRectRgn(0, 0, r.right + 1, r.bottom + 1, corner, corner);
        if SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
        }
    }
}

pub unsafe fn dpi_rect(hwnd: HWND, l: LPARAM, w: i32, h: i32, dpi: u32) {
    let r = &*(l as *const RECT);
    SetWindowPos(
        hwnd,
        null_mut(),
        r.left,
        r.top,
        px(w, dpi),
        px(h, dpi),
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    round(hwnd, dpi);
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "system" fn dialog_proc(_: HWND, _: u32, _: WPARAM, _: LPARAM) -> isize {
        0
    }

    #[test]
    fn modeless_dialog_leaves_owner_enabled_and_does_not_consume_its_hotkeys() {
        unsafe {
            let owner = modeless(null_mut(), Some(dialog_proc), 0, 0).unwrap();
            let dialog = modeless(owner, Some(dialog_proc), 0, 0);
            if let Ok(dialog) = dialog {
                let msg = MSG {
                    hwnd: owner,
                    message: WM_HOTKEY,
                    ..zeroed()
                };
                let actual_owner = GetWindow(dialog, GW_OWNER);
                let enabled = IsWindowEnabled(owner);
                let consumed = IsDialogMessageW(dialog, &msg);
                assert_ne!(DestroyWindow(dialog), 0);
                assert_ne!(DestroyWindow(owner), 0);
                assert_eq!(actual_owner, owner);
                assert_ne!(enabled, 0);
                assert_eq!(consumed, 0);
            } else {
                DestroyWindow(owner);
                panic!("{}", dialog.unwrap_err());
            }
        }
    }
}
