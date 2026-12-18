use crate::{
    app::system,
    core::{
        binding::{Action, Binding},
        win::*,
    },
    ui::{
        controls::*,
        form::{self, Form},
    },
};
use std::cell::{Cell, RefCell};
use windows_sys::Win32::{System::SystemServices::SS_CENTERIMAGE, UI::Controls::DRAWITEMSTRUCT};

const KIND: i32 = 100;
const VALUE: i32 = 110;
const NAME: i32 = 111;
const BROWSE: i32 = 112;
const UNBIND: i32 = 113;
const ERROR: i32 = 114;

struct Editor {
    owner: HWND,
    key: char,
    kind: Cell<usize>,
    original: Binding,
    label: String,
    form: RefCell<Option<Form>>,
    result: RefCell<Option<(Binding, String)>>,
    error: RefCell<Option<String>>,
}

impl Editor {
    unsafe fn layout(&self, value: &str, name: &str, selection: usize) {
        let view = self.form.borrow();
        let f = view.as_ref().unwrap();
        f.clear();
        f.heading(&format!("绑定按键 [{}]", self.key), (24, 20, 332, 30));
        for (i, title) in ["内置功能", "本地程序", "文件夹", "网址"]
            .into_iter()
            .enumerate()
        {
            f.button(KIND + i as i32, title, (24 + i as i32 * 83, 64, 80, 32));
        }
        let kind = self.kind.get();
        let path = kind == 1 || kind == 2;
        f.label(
            if kind == 0 {
                "功能"
            } else if kind == 3 {
                "网址"
            } else {
                "路径"
            },
            (24, 116, 332, 20),
        );
        if kind == 0 {
            let combo = f.control(
                VALUE,
                "COMBOBOX",
                "",
                CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
                (24, 140, 332, 180),
            );
            for (action, _, _) in Action::ALL {
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    0,
                    wide(action.name()).as_ptr() as isize,
                );
            }
            SendMessageW(combo, CB_SETCURSEL, selection, 0);
        } else {
            f.edit(VALUE, value, (24, 140, if path { 252 } else { 332 }, 36));
            if path {
                f.button(BROWSE, "浏览…", (284, 140, 72, 36));
            }
        }
        f.label("显示名（可选）", (24, 185, 332, 20));
        f.edit(NAME, name, (24, 207, 332, 36));
        f.control(
            ERROR,
            "STATIC",
            "",
            SS_CENTERIMAGE as u32,
            (24, 247, 332, 24),
        );
        f.button(
            IDCANCEL,
            "取消",
            (
                if self.original == Binding::None {
                    188
                } else {
                    108
                },
                274,
                72,
                36,
            ),
        );
        if self.original != Binding::None {
            f.button(UNBIND, "解绑", (188, 274, 72, 36));
        }
        f.button(IDOK, "保存", (268, 274, 88, 36));
        self.refresh_save(f.hwnd);
    }

    unsafe fn values(&self, hwnd: HWND) -> (String, String, usize) {
        (
            form::window_text(GetDlgItem(hwnd, VALUE)),
            form::window_text(GetDlgItem(hwnd, NAME)),
            SendDlgItemMessageW(hwnd, VALUE, CB_GETCURSEL, 0, 0).max(0) as usize,
        )
    }

    unsafe fn draft(&self, hwnd: HWND) -> (Binding, String) {
        let (value, label, index) = self.values(hwnd);
        let binding = match self.kind.get() {
            0 => Binding::Builtin(Action::ALL[index].0),
            1 => Binding::Exe(value),
            2 => Binding::Dir(value),
            _ => Binding::Url(value),
        };
        (binding, label)
    }

    unsafe fn refresh_save(&self, hwnd: HWND) {
        let (binding, label) = self.draft(hwnd);
        EnableWindow(
            GetDlgItem(hwnd, IDOK),
            i32::from(binding != self.original || label != self.label),
        );
    }

    unsafe fn save(&self, hwnd: HWND) -> Result<()> {
        let (binding, label) = self.draft(hwnd);
        binding.validate()?;
        if label.chars().any(char::is_control) {
            return Err("显示名含有控制字符。".into());
        }
        self.result.replace(Some((binding, label)));
        EndDialog(hwnd, 1);
        Ok(())
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    if msg == WM_INITDIALOG {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, l);
        let e = &*(l as *const Editor);
        let init = (|| {
            let mut f = Form::new(hwnd, WHITE)?;
            f.placement(e.owner, 380, 334)?;
            form::round(hwnd, f.dpi);
            e.form.replace(Some(f));
            let (value, index) = match &e.original {
                Binding::Builtin(action) => ("", action.index()),
                Binding::Exe(path) | Binding::Dir(path) | Binding::Url(path) => (path.as_str(), 0),
                Binding::None => ("", 0),
            };
            e.layout(value, &e.label, index);
            SetTimer(hwnd, 1, 40, None);
            Ok::<_, String>(())
        })();
        if let Err(err) = init {
            e.error.replace(Some(err));
            EndDialog(hwnd, 0);
        }
        return 1;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Editor;
    if ptr.is_null() {
        return 0;
    }
    let e = &*ptr;
    match msg {
        WM_COMMAND
            if (w as u16 as i32 == VALUE || w as u16 as i32 == NAME)
                && matches!((w >> 16) as u32, EN_CHANGE | CBN_SELCHANGE) =>
        {
            e.refresh_save(hwnd);
            1
        }
        WM_COMMAND if w >> 16 == 0 => {
            let id = w as u16 as i32;
            let result = match id {
                IDOK => e.save(hwnd),
                IDCANCEL => {
                    EndDialog(hwnd, 0);
                    Ok(())
                }
                UNBIND => {
                    e.result.replace(Some((Binding::None, String::new())));
                    EndDialog(hwnd, 1);
                    Ok(())
                }
                BROWSE => system::choose_path(hwnd, e.kind.get() == 2).map(|path| {
                    if let Some(path) = path {
                        SetDlgItemTextW(hwnd, VALUE, wide(&path).as_ptr());
                    }
                }),
                id if (KIND..KIND + 4).contains(&id) => {
                    let (_, label, _) = e.values(hwnd);
                    e.kind.set((id - KIND) as usize);
                    e.layout("", &label, 0);
                    SetFocus(GetDlgItem(hwnd, VALUE));
                    Ok(())
                }
                _ => return 0,
            };
            if let Err(err) = result {
                SetDlgItemTextW(hwnd, ERROR, wide(&err).as_ptr());
            }
            1
        }
        WM_TIMER if w == 1 => {
            if let Some(f) = e.form.borrow().as_ref() {
                f.update_hover();
            }
            1
        }
        WM_DESTROY => {
            KillTimer(hwnd, 1);
            0
        }
        WM_CLOSE => {
            EndDialog(hwnd, 0);
            1
        }
        WM_NCHITTEST => {
            let (x, y) = crate::ui::shell::point(l);
            let mut p = POINT { x, y };
            ScreenToClient(hwnd, &mut p);
            if e.form
                .borrow()
                .as_ref()
                .is_some_and(|f| p.y >= 0 && p.y < px(56, f.dpi))
            {
                SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, HTCAPTION as isize);
                1
            } else {
                0
            }
        }
        WM_DRAWITEM => {
            let item = &*(l as *const DRAWITEMSTRUCT);
            if let Some(f) = e.form.borrow().as_ref() {
                let id = item.CtlID as i32;
                form::draw_button(
                    item,
                    f.dpi,
                    id == KIND + e.kind.get() as i32,
                    id == IDOK,
                    (KIND..KIND + 4).contains(&id),
                );
            }
            1
        }
        WM_ERASEBKGND => {
            let mut r = zeroed();
            GetClientRect(hwnd, &mut r);
            form::fill(w as HDC, &r, WHITE);
            1
        }
        WM_CTLCOLORSTATIC => {
            let dc = w as HDC;
            let ink = if GetDlgCtrlID(l as HWND) == ERROR {
                0xFFAD2929
            } else {
                INK
            };
            SetTextColor(dc, colorref(ink));
            SetBkMode(dc, OPAQUE as i32);
            SetBkColor(dc, colorref(WHITE));
            GetStockObject(WHITE_BRUSH) as isize
        }
        WM_DPICHANGED => {
            if e.form.borrow().is_none() {
                return 0;
            }
            let (value, label, selected) = e.values(hwnd);
            let dpi = w as u16 as u32;
            if let Some(f) = e.form.borrow_mut().as_mut() {
                f.set_dpi(dpi);
            }
            form::dpi_rect(hwnd, l, 380, 334, dpi);
            e.layout(&value, &label, selected);
            1
        }
        WM_MOVE | WM_SIZE | WM_SHOWWINDOW | WM_WINDOWPOSCHANGED => {
            if let Ok(mut view) = e.form.try_borrow_mut() {
                if let Some(f) = view.as_mut() {
                    if let Err(err) = f.sync((msg == WM_SHOWWINDOW).then_some(w != 0)) {
                        e.error.replace(Some(err));
                    }
                }
            }
            0
        }
        _ => 0,
    }
}

pub unsafe fn show(
    owner: HWND,
    key: char,
    binding: Binding,
    label: String,
) -> Result<Option<(Binding, String)>> {
    let kind = match binding {
        Binding::None | Binding::Builtin(_) => 0,
        Binding::Exe(_) => 1,
        Binding::Dir(_) => 2,
        Binding::Url(_) => 3,
    };
    let editor = Editor {
        owner,
        key,
        kind: Cell::new(kind),
        original: binding,
        label,
        form: RefCell::new(None),
        result: RefCell::new(None),
        error: RefCell::new(None),
    };
    form::modal(owner, Some(proc), &editor as *const _ as isize)?;
    if let Some(err) = editor.error.into_inner() {
        Err(err)
    } else {
        Ok(editor.result.into_inner())
    }
}
