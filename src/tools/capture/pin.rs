use super::overlay::*;
use super::save_name::CaptureKind;
use super::*;
use crate::tools::clipboard::monitor::{poll_copy, CopyReply};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use windows_sys::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DWMNCRP_ENABLED, DWMWA_NCRENDERING_POLICY,
};
use windows_sys::Win32::UI::Controls::MARGINS;

thread_local! {
    static PINS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

struct Pin {
    image: Surface,
    zoom: Cell<i32>,
    min_zoom: i32,
    wheel: Cell<i32>,
    drag: Cell<Option<(i32, i32)>>,
    copying: RefCell<Option<CopyReply>>,
}

impl Pin {
    fn area(&self) -> Area {
        Area {
            x: 0,
            y: 0,
            w: self.image.w,
            h: self.image.h,
        }
    }
    unsafe fn resize(&self, hwnd: HWND, zoom: i32) {
        self.zoom.set(zoom);
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            (self.image.w * zoom / 100).max(1) + 2,
            (self.image.h * zoom / 100).max(1) + 2,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        InvalidateRect(hwnd, null(), 0);
    }
}

pub unsafe fn show(image: &Surface, a: Area, x: i32, y: i32) -> Result<()> {
    spawn(image, a, x + a.x, y + a.y, 100)
}

pub(super) unsafe fn show_fitted(image: &Surface, a: Area, work: RECT) -> Result<()> {
    let w = work.right - work.left;
    let h = work.bottom - work.top;
    let zoom = (100 * (w - 2) / a.w).min(100 * (h - 2) / a.h).clamp(1, 100);
    spawn(
        image,
        a,
        work.left + (w - a.w * zoom / 100 - 2).max(0) / 2,
        work.top + (h - a.h * zoom / 100 - 2).max(0) / 2,
        zoom,
    )
}

unsafe fn spawn(image: &Surface, a: Area, x: i32, y: i32, zoom: i32) -> Result<()> {
    let saved = Surface::new(a.w, a.h)?;
    if BitBlt(saved.dc, 0, 0, a.w, a.h, image.dc, a.x, a.y, SRCCOPY) == 0 {
        return Err("无法准备贴图。".into());
    }
    let instance = GetModuleHandleW(null());
    let name = wide("LumaSnap.Pin");
    let wc = WNDCLASSW {
        style: CS_DBLCLKS | CS_DROPSHADOW,
        lpfnWndProc: Some(proc),
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_SIZEALL),
        lpszClassName: name.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err("无法注册贴图窗口。".into());
    }
    let pin = Rc::new(Pin {
        image: saved,
        zoom: zoom.into(),
        min_zoom: zoom.min(25),
        wheel: 0.into(),
        drag: Cell::new(None),
        copying: RefCell::new(None),
    });
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        name.as_ptr(),
        wide("灵键（KeyMint）贴图").as_ptr(),
        WS_POPUP,
        x,
        y,
        (a.w * zoom / 100).max(1) + 2,
        (a.h * zoom / 100).max(1) + 2,
        null_mut(),
        null_mut(),
        instance,
        Rc::as_ptr(&pin).cast(),
    );
    if hwnd.is_null() {
        return Err("无法显示贴图窗口。".into());
    }
    PINS.with(|pins| pins.borrow_mut().push(hwnd));
    mica::attribute(
        hwnd,
        DWMWA_NCRENDERING_POLICY as u32,
        DWMNCRP_ENABLED as u32,
    );
    DwmExtendFrameIntoClientArea(
        hwnd,
        &MARGINS {
            cxLeftWidth: 1,
            cxRightWidth: 1,
            cyTopHeight: 1,
            cyBottomHeight: 1,
        },
    );
    ShowWindow(hwnd, SW_SHOW);
    Ok(())
}

pub fn count() -> usize {
    PINS.with(|pins| pins.borrow().len())
}

pub unsafe fn close_all() {
    for hwnd in PINS.with(|pins| std::mem::take(&mut *pins.borrow_mut())) {
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let p = (*(l as *const CREATESTRUCTW)).lpCreateParams.cast::<Pin>();
        Rc::increment_strong_count(p);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, p as isize);
        return 1;
    }
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Pin;
    if p.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        PINS.with(|pins| pins.borrow_mut().retain(|&h| h != hwnd));
        drop(Rc::from_raw(p));
        return DefWindowProcW(hwnd, msg, w, l);
    }
    Rc::increment_strong_count(p);
    let pin = Rc::from_raw(p);
    match msg {
        WM_TIMER if w == COPY_TIMER => {
            let status = pin.copying.borrow().as_ref().and_then(poll_copy);
            if let Some(result) = status {
                pin.copying.borrow_mut().take();
                KillTimer(hwnd, COPY_TIMER);
                if let Err(error) = result {
                    show_error(hwnd, &error);
                }
            }
        }
        WM_PAINT => {
            let mut ps = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut r = zeroed();
            GetClientRect(hwnd, &mut r);
            SetDCBrushColor(dc, TEAL);
            FillRect(dc, &r, GetStockObject(DC_BRUSH));
            SetStretchBltMode(dc, HALFTONE);
            SetBrushOrgEx(dc, 0, 0, null_mut());
            StretchBlt(
                dc,
                1,
                1,
                r.right - 2,
                r.bottom - 2,
                pin.image.dc,
                0,
                0,
                pin.image.w,
                pin.image.h,
                SRCCOPY,
            );
            EndPaint(hwnd, &ps);
        }
        WM_LBUTTONDOWN => {
            SetFocus(hwnd);
            let mut pt = zeroed();
            let mut rect = zeroed();
            GetCursorPos(&mut pt);
            GetWindowRect(hwnd, &mut rect);
            pin.drag.set(Some((pt.x - rect.left, pt.y - rect.top)));
            SetCapture(hwnd);
        }
        WM_MOUSEMOVE => {
            if let Some((dx, dy)) = pin.drag.get() {
                let mut pt = zeroed();
                GetCursorPos(&mut pt);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    pt.x - dx,
                    pt.y - dy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        WM_LBUTTONUP if pin.drag.replace(None).is_some() => {
            ReleaseCapture();
        }
        WM_CAPTURECHANGED => {
            pin.drag.set(None);
        }
        WM_MOUSEWHEEL => {
            let delta = pin.wheel.get() + ((w >> 16) as i16 as i32);
            pin.wheel.set(delta % 120);
            if delta.abs() >= 120 {
                pin.resize(hwnd, (pin.zoom.get() + delta / 120 * 15).clamp(pin.min_zoom, 400));
            }
        }
        WM_LBUTTONDBLCLK => {
            DestroyWindow(hwnd);
        }
        WM_KEYDOWN if w == VK_ESCAPE as usize => {
            DestroyWindow(hwnd);
        }
        WM_CONTEXTMENU => {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return 0;
            }
            for (i, label) in [
                "复制图片",
                "保存图片…",
                "恢复原始尺寸",
                "关闭此贴图",
                "关闭全部贴图",
            ]
            .into_iter()
            .enumerate()
            {
                AppendMenuW(menu, MF_STRING, i + 1, wide(label).as_ptr());
            }
            let mut pt = zeroed();
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let choice = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                null(),
            );
            DestroyMenu(menu);
            if IsWindow(hwnd) == 0 {
                return 0;
            }
            let result = match choice {
                1 if pin.copying.borrow().is_none() => {
                    begin_copy(hwnd, || copy_image(&pin.image, pin.area()))
                        .map(|reply| pin.copying.replace(Some(reply)))
                        .map(|_| ())
                }
                2 => save_image(hwnd, &pin.image, pin.area(), CaptureKind::Pin).map(|_| ()),
                3 => {
                    pin.resize(hwnd, 100);
                    Ok(())
                }
                4 => {
                    DestroyWindow(hwnd);
                    Ok(())
                }
                5 => {
                    close_all();
                    Ok(())
                }
                _ => Ok(()),
            };
            if let Err(e) = result {
                MessageBoxW(hwnd, wide(&e).as_ptr(), wide(TITLE).as_ptr(), MB_ICONERROR);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}
