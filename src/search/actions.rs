//! 文件/目录动作（打开、定位目录、复制文件本体、复制路径）与自绘圆角右键菜单。
//! 作者：yangyang

use crate::{
    app::system,
    core::{
        gfx::{Area, Surface},
        win::*,
    },
    stroke::Stroke,
    tools::clipboard::monitor::{self, CopyReply},
    ui::{
        controls::*,
        form::{self, Form},
        icons, shell,
    },
};
use std::{cell::RefCell, path::Path};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;

const MENU_CLASS: &str = "KeyMint.SearchMenu";
const MENU_W: i32 = 184;
const MENU_H: i32 = 137;
const ACTIVE_BG: u32 = 0xFFE3F4F0;
const BORDER: u32 = 0xFFD9E4E1;
const DIVIDER: u32 = 0xFFE4ECEA;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileAction {
    Open,
    RevealInFolder,
    CopyFile,
    CopyPath,
}

pub unsafe fn open_path(owner: HWND, path: &str) -> Result<()> {
    if !Path::new(path).exists() {
        return Err("找不到目标文件或目录，可能已被移动或删除。".into());
    }
    system::open(owner, path)
}

pub unsafe fn reveal_in_folder(path: &str) -> Result<()> {
    if !Path::new(path).exists() {
        return Err("找不到目标文件或目录，可能已被移动或删除。".into());
    }
    system::reveal(null_mut(), path)
}

pub fn copy_file_drop(path: &str) -> Result<CopyReply> {
    if !Path::new(path).exists() {
        return Err("找不到目标文件或目录，无法复制。".into());
    }
    monitor::write_files(&[path])
}

pub fn copy_full_path(path: &str) -> Result<CopyReply> {
    monitor::write_text(&wide(path))
}

struct MenuState {
    form: Form,
    frame: Surface,
    hover: Option<usize>,
    choice: Option<FileAction>,
    done: bool,
}

const MENU_ITEMS: [(FileAction, &str, i32, &[Stroke]); 4] = [
    (FileAction::Open, "打开", 4, icons::EXIT),
    (FileAction::RevealInFolder, "打开文件所在目录", 36, icons::CLIP),
    (FileAction::CopyFile, "复制文件", 69, icons::CAPTURE),
    (FileAction::CopyPath, "复制完整路径", 101, icons::OCR),
];

impl MenuState {
    fn hit_index(&self, x_px: i32, y_px: i32) -> Option<usize> {
        let d = self.form.dpi;
        let x = (x_px as f32 * 96. / d as f32).round() as i32;
        let y = (y_px as f32 * 96. / d as f32).round() as i32;
        if !(4..MENU_W - 4).contains(&x) {
            return None;
        }
        MENU_ITEMS
            .iter()
            .position(|&(_, _, top, _)| y >= top && y < top + 32)
    }

    unsafe fn draw(&self, dc: HDC) {
        let d = self.form.dpi;
        let s = &self.frame;
        let w = px(MENU_W, d);
        let h = px(MENU_H, d);
        let a = |x, y, rw, rh| Area {
            x: px(x, d),
            y: px(y, d),
            w: px(rw, d),
            h: px(rh, d),
        };
        form::fill(
            s.dc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            WHITE,
        );
        form::fill(
            s.dc,
            &RECT {
                left: px(10, d),
                top: px(68, d),
                right: px(MENU_W - 10, d),
                bottom: px(69, d),
            },
            DIVIDER,
        );

        for (idx, &(_, label, top, glyph)) in MENU_ITEMS.iter().enumerate() {
            let hovered = self.hover == Some(idx);
            if hovered {
                shape(s, a(4, top, MENU_W - 8, 32), px(8, d), ACTIVE_BG, 0, d);
            }
            icon(
                s,
                a(10, top + 8, 16, 16),
                d,
                glyph,
                if hovered { TEAL } else { SECONDARY },
            );
            draw_menu_text(s, a(34, top, MENU_W - 44, 32), label, INK, d);
        }

        shape(s, Area { x: 0, y: 0, w, h }, px(12, d), 0, BORDER, 96);

        BitBlt(dc, 0, 0, w, h, s.dc, 0, 0, SRCCOPY);
    }
}

unsafe fn draw_menu_text(s: &Surface, r: Area, label: &str, color: u32, dpi: u32) {
    let f = font(13, dpi, false, false);
    let old = SelectObject(s.dc, f);
    SetBkMode(s.dc, TRANSPARENT as i32);
    SetTextColor(s.dc, colorref(color));
    let mut rc = RECT {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    };
    let mut wide_text = wide(label);
    DrawTextW(
        s.dc,
        wide_text.as_mut_ptr(),
        -1,
        &mut rc,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    SelectObject(s.dc, old);
    DeleteObject(f);
    GdiFlush();
    for y in r.y.max(0)..(r.y + r.h).min(s.h) {
        for x in r.x.max(0)..(r.x + r.w).min(s.w) {
            *s.bits.add(((y * s.w + x) * 4 + 3) as usize) = 255;
        }
    }
}

unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<MenuState>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let Ok(mut state) = (*ptr).try_borrow_mut() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    match msg {
        WM_ERASEBKGND => return 1,
        WM_MOUSEMOVE => {
            let (x, y) = shell::point(l);
            let hover = state.hit_index(x, y);
            if hover != state.hover {
                state.hover = hover;
                InvalidateRect(hwnd, null(), 0);
            }
            TrackMouseEvent(&mut TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            });
        }
        WM_MOUSELEAVE => {
            if state.hover.is_some() {
                state.hover = None;
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_LBUTTONUP => {
            let (x, y) = shell::point(l);
            if let Some(idx) = state.hit_index(x, y) {
                state.choice = Some(MENU_ITEMS[idx].0);
            }
            state.done = true;
        }
        WM_KEYDOWN => match w as u16 {
            VK_ESCAPE => state.done = true,
            VK_UP => {
                state.hover = Some(state.hover.map_or(3, |i| i.saturating_sub(1)));
                InvalidateRect(hwnd, null(), 0);
            }
            VK_DOWN => {
                state.hover = Some(state.hover.map_or(0, |i| (i + 1).min(3)));
                InvalidateRect(hwnd, null(), 0);
            }
            VK_RETURN => {
                if let Some(idx) = state.hover {
                    state.choice = Some(MENU_ITEMS[idx].0);
                }
                state.done = true;
            }
            _ => {}
        },
        WM_ACTIVATE if w as u16 == WA_INACTIVE as u16 => {
            state.done = true;
        }
        WM_WINDOWPOSCHANGED | WM_SHOWWINDOW | WM_SIZE => {
            let _ = state.form.sync((msg == WM_SHOWWINDOW).then_some(w != 0));
            return DefWindowProcW(hwnd, msg, w, l);
        }
        WM_PAINT => {
            let mut ps = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            state.draw(dc);
            EndPaint(hwnd, &ps);
            return 0;
        }
        WM_CLOSE => {
            state.done = true;
            return 0;
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

pub unsafe fn show_context_menu(owner: HWND, screen_pt: POINT) -> Option<FileAction> {
    if shell::register(MENU_CLASS, Some(menu_proc)).is_err() {
        return None;
    }
    let monitor = MonitorFromPoint(screen_pt, MONITOR_DEFAULTTONEAREST);
    let Ok((work, _, dpi)) = shell::monitor(monitor) else {
        return None;
    };
    let w = px(MENU_W, dpi);
    let h = px(MENU_H, dpi);
    let x = screen_pt.x.clamp(work.left, (work.right - w).max(work.left));
    let y = screen_pt.y.clamp(work.top, (work.bottom - h).max(work.top));

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        wide(MENU_CLASS).as_ptr(),
        wide("").as_ptr(),
        WS_POPUP,
        x,
        y,
        w,
        h,
        owner,
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    if hwnd.is_null() {
        return None;
    }
    let Ok(form) = Form::new(hwnd, WHITE) else {
        DestroyWindow(hwnd);
        return None;
    };
    let Ok(frame) = Surface::new(w, h) else {
        DestroyWindow(hwnd);
        return None;
    };
    let mut state = Box::new(RefCell::new(MenuState {
        form,
        frame,
        hover: None,
        choice: None,
        done: false,
    }));
    SetWindowLongPtrW(
        hwnd,
        GWLP_USERDATA,
        (&mut *state as *mut RefCell<MenuState>).cast::<std::ffi::c_void>() as isize,
    );
    form::round(hwnd, dpi);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    SetFocus(hwnd);

    let mut msg = zeroed();
    while !state.borrow().done {
        match GetMessageW(&mut msg, null_mut(), 0, 0) {
            -1 | 0 => break,
            _ => {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let choice = state.borrow().choice;
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    DestroyWindow(hwnd);
    if msg.message == WM_QUIT {
        PostQuitMessage(msg.wParam as i32);
    }
    choice
}
