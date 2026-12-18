mod editor;
pub use editor::show as edit;

use crate::{
    app::tray,
    core::{
        binding::{Action, Binding},
        config::Config,
        gfx::Area,
        win::*,
    },
    panel_layout::{positions, HEIGHT, WIDTH},
    ui::{
        controls::*,
        icon_cache::{self, IconCache},
        icons,
        shell::{self, Layer},
    },
};
use std::cell::RefCell;
use windows_sys::Win32::UI::{Controls::WM_MOUSELEAVE, Input::Ime::ImmAssociateContextEx};

const CLASS: &str = "KeyMint.Launcher";
const CHECK_FOCUS: u32 = WM_APP + 1;

pub struct Window {
    pub hwnd: HWND,
    view: Box<RefCell<View>>,
}
#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Key(char),
    Settings,
}

struct View {
    owner: HWND,
    layer: Layer,
    config: Config,
    hover: Option<Hit>,
    down: Option<Hit>,
    editing: bool,
    icons: IconCache,
}

fn title(binding: &Binding) -> &str {
    match binding {
        Binding::Builtin(action) => action.name(),
        Binding::Exe(path) | Binding::Dir(path) => std::path::Path::new(path)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or(path),
        Binding::Url(_) => "网址",
        Binding::None => "",
    }
}

impl View {
    fn hit(&self, p: (i32, i32)) -> Option<Hit> {
        if self.layer.local(712, 32, 76, 32).contains(p) {
            return Some(Hit::Settings);
        }
        positions().find_map(|(key, x, y)| {
            self.layer
                .local(x, y, 66, 56)
                .contains(p)
                .then_some(Hit::Key(key))
        })
    }

    unsafe fn draw(&mut self, hwnd: HWND) -> Result<()> {
        let l = &self.layer;
        let s = &l.frame;
        let d = l.dpi;
        let edge = 0xFFD9E4E1;
        let tint = 0xFFE3F4F0;
        let r = |x, y, w, h| l.local(x, y, w, h);
        l.reset();
        shape(s, l.area, px(12, d), 0xFFF5F8F7, edge, d);
        text(
            s,
            r(24, 20, 152, 56),
            "灵键 KeyMint",
            INK,
            18,
            true,
            false,
            d,
        );
        let hotkey = self
            .config
            .launcher_shortcut
            .map_or("托盘打开".into(), |key| {
                format!("{} 唤出", key.label().replace(" + ", "+"))
            });
        text(
            s,
            r(178, 20, 420, 56),
            &format!("{hotkey} · Esc 关闭"),
            HINT,
            12,
            false,
            false,
            d,
        );
        let settings = self.hover == Some(Hit::Settings);
        shape(
            s,
            r(712, 32, 76, 32),
            px(16, d),
            if settings { tint } else { 0xFFEDF3F1 },
            if settings { TEAL } else { edge },
            d,
        );
        icon(s, r(724, 32, 16, 32), d, icons::SETTINGS, SECONDARY);
        text(
            s,
            r(746, 32, 42, 32),
            "设置",
            SECONDARY,
            13,
            false,
            false,
            d,
        );
        shape(s, r(20, 92, 772, 294), px(12, d), WHITE, edge, d);
        text(
            s,
            r(20, 398, 772, 24),
            "单击空键绑定 · 右键修改/解绑",
            HINT,
            12,
            false,
            true,
            d,
        );
        for (key, x, y) in positions() {
            let binding = self.config.binding(key);
            let bound = binding != Binding::None;
            let hover = self.hover == Some(Hit::Key(key));
            let down = hover && self.down == Some(Hit::Key(key));
            let glyph = r(x + 23, y + 14, 20, 20);
            shape(
                s,
                r(x, y, 66, 56),
                px(8, d),
                if bound {
                    WHITE
                } else if down {
                    0xFFEDF3F1
                } else if hover {
                    tint
                } else {
                    0xFFF1F5F4
                },
                if down {
                    TEAL_PRESSED
                } else if hover {
                    TEAL
                } else {
                    edge
                },
                d,
            );
            text(
                s,
                r(x + 8, y + 4, 20, 16),
                &key.to_string(),
                HINT,
                11,
                true,
                false,
                d,
            );
            if bound {
                let image = match &binding {
                    Binding::Exe(path) | Binding::Dir(path) => {
                        let key = icon_cache::Key(path.clone(), px(20, d), d);
                        self.icons.fetch(key)
                    }
                    _ => None,
                };
                if let Some(image) = image {
                    icon_cache::paint(
                        s,
                        Area {
                            w: px(20, d),
                            h: px(20, d),
                            ..glyph
                        },
                        image,
                    );
                } else {
                    icon(
                        s,
                        glyph,
                        d,
                        match binding {
                            Binding::Builtin(action) => icons::action(action),
                            Binding::Exe(_) => icons::MONITOR,
                            Binding::Dir(_) => icons::CLIP,
                            _ => icons::EXIT,
                        },
                        TEAL,
                    );
                }
                let name = self
                    .config
                    .labels
                    .get(&key)
                    .map_or_else(|| title(&binding), String::as_str);
                let mut chars = name.chars();
                let mut short = chars.by_ref().take(4).collect::<String>();
                if chars.next().is_some() {
                    short.push('…');
                }
                text(
                    s,
                    r(x + 3, y + 36, 60, 17),
                    &short,
                    SECONDARY,
                    11,
                    false,
                    true,
                    d,
                );
            } else if hover {
                icon(s, glyph, d, icons::PLUS, TEAL);
            }
        }
        if self.editing {
            GdiFlush();
            let area = l.area;
            for y in area.y..area.y + area.h {
                let offset = ((y * s.w + area.x) * 4) as usize;
                let row = slice::from_raw_parts_mut(s.bits.add(offset), (area.w * 4) as usize);
                for pixel in row.chunks_exact_mut(4) {
                    let a = pixel[3] as u32;
                    for (value, shade) in pixel[..3].iter_mut().zip([30, 32, 20]) {
                        *value = ((*value as u32 * 72 + shade * a * 28 / 255) / 100) as u8;
                    }
                }
            }
        }
        if self.icons.pending() != 0 {
            SetTimer(hwnd, 1, 50, None);
        }
        shell::present(hwnd, s, None)
    }
}

unsafe fn redraw(hwnd: HWND, view: &mut View) {
    if let Err(err) = view.draw(hwnd) {
        eprintln!("{err}");
        PostMessageW(view.owner, tray::RENDER_ERROR, 0, 0);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (*(l as *const CREATESTRUCTW)).lpCreateParams as isize,
        );
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<View>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let cell = &*ptr;
    match msg {
        WM_NCHITTEST => {
            let (x, y) = shell::point(l);
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            return if cell.borrow().layer.area.contains((pt.x, pt.y)) {
                HTCLIENT as isize
            } else {
                HTTRANSPARENT as isize
            };
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let mut view = cell.borrow_mut();
            let hit = if msg == WM_MOUSEMOVE {
                view.hit(shell::point(l))
            } else {
                None
            };
            if hit != view.hover {
                view.hover = hit;
                redraw(hwnd, &mut view);
            }
            if msg == WM_MOUSEMOVE {
                TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                });
            }
        }
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let mut view = cell.borrow_mut();
            view.down = view.hit(shell::point(l));
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let (hit, owner) = {
                let mut view = cell.borrow_mut();
                let hit = view.hit(shell::point(l));
                let down = view.down.take();
                (
                    hit.filter(|_| msg == WM_RBUTTONUP || hit == down),
                    view.owner,
                )
            };
            ReleaseCapture();
            match hit {
                Some(Hit::Key(key)) => {
                    let empty = cell.borrow().config.binding(key) == Binding::None;
                    if msg == WM_LBUTTONUP || !empty {
                        PostMessageW(
                            owner,
                            if empty || msg == WM_RBUTTONUP {
                                tray::EDIT_KEY
                            } else {
                                tray::RUN_KEY
                            },
                            key as usize,
                            0,
                        );
                    }
                }
                Some(Hit::Settings) if msg == WM_LBUTTONUP => tray::post(owner, Action::Settings),
                _ => {}
            }
        }
        WM_CAPTURECHANGED => {
            cell.borrow_mut().down = None;
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if cell.borrow().editing || GetForegroundWindow() != hwnd {
                return 0;
            }
            if w == VK_ESCAPE as usize {
                ShowWindow(hwnd, SW_HIDE);
            } else if l & (1 << 30) == 0
                // 唤出面板后允许仍按住 Alt 直接连按字符键，仅屏蔽 Ctrl/Shift/Win 组合
                && [VK_CONTROL, VK_SHIFT, VK_LWIN, VK_RWIN]
                    .into_iter()
                    .all(|vk| GetKeyState(vk as i32) >= 0 && GetAsyncKeyState(vk as i32) >= 0)
            {
                let view = cell.borrow();
                if let Some(key) = char::from_u32(w as u32)
                    .filter(|k| k.is_ascii_uppercase() || k.is_ascii_digit())
                {
                    if view.config.binding(key) != Binding::None {
                        PostMessageW(view.owner, tray::RUN_KEY, w, 0);
                    }
                }
            }
        }
        WM_CHAR | WM_SYSCHAR => {}
        WM_ACTIVATE if w as u16 == WA_INACTIVE as u16 => {
            PostMessageW(hwnd, CHECK_FOCUS, 0, 0);
        }
        CHECK_FOCUS => {
            if !cell.borrow().editing && GetForegroundWindow() != hwnd {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
        WM_TIMER if w == 1 => {
            let mut view = cell.borrow_mut();
            let changed = view.icons.poll();
            if view.icons.pending() == 0 {
                KillTimer(hwnd, 1);
            }
            if changed && IsWindowVisible(hwnd) != 0 {
                redraw(hwnd, &mut view);
            }
        }
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
        }
        WM_DPICHANGED => {}
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

impl Window {
    pub unsafe fn new(owner: HWND, config: &Config) -> Result<Self> {
        shell::register(CLASS, Some(proc))?;
        let icons = IconCache::new("KeyMint icons")?;
        let layer = Layer::new(WIDTH, HEIGHT, 96)?;
        let mut view = Box::new(RefCell::new(View {
            owner,
            layer,
            config: config.clone(),
            hover: None,
            down: None,
            editing: false,
            icons,
        }));
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            wide(CLASS).as_ptr(),
            wide("灵键 KeyMint").as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            owner,
            null_mut(),
            GetModuleHandleW(null()),
            (&mut *view as *mut RefCell<View>).cast(),
        );
        if hwnd.is_null() {
            return Err("无法创建灵键键盘。".into());
        }
        if ImmAssociateContextEx(hwnd, null_mut(), 0) == 0 {
            DestroyWindow(hwnd);
            return Err("无法为灵键键盘关闭输入法上下文。".into());
        }
        Ok(Self { hwnd, view })
    }

    pub unsafe fn show(&self, foreground: HWND, config: &Config) -> Result<()> {
        let (work, _, dpi) =
            shell::monitor(MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST))?;
        let mut view = self.view.borrow_mut();
        if view.layer.dpi != dpi {
            view.layer = Layer::new(px(WIDTH, dpi), px(HEIGHT, dpi), dpi)?;
        }
        view.config = config.clone();
        view.hover = None;
        view.down = None;
        let w = view.layer.frame.w;
        let h = view.layer.frame.h;
        drop(view);
        if SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
            w,
            h,
            SWP_NOACTIVATE,
        ) == 0
        {
            return Err("无法定位灵键键盘。".into());
        }
        self.view.borrow_mut().draw(self.hwnd)?;
        ShowWindow(self.hwnd, SW_SHOW);
        SetForegroundWindow(self.hwnd);
        Ok(())
    }

    pub unsafe fn hide(&self) {
        ShowWindow(self.hwnd, SW_HIDE);
    }

    pub unsafe fn editing(&self, editing: bool) -> Result<()> {
        let mut view = self.view.borrow_mut();
        view.editing = editing;
        view.draw(self.hwnd)
    }

    pub unsafe fn update(&self, config: &Config) -> Result<()> {
        let mut view = self.view.borrow_mut();
        view.config = config.clone();
        view.draw(self.hwnd)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}
