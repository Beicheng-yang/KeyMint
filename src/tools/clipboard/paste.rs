use super::keystroke::{self, Stroke};
use crate::{
    core::{
        config::{process_name, Config, PasteKey},
        win::*,
    },
    ui::form::Form,
};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Clone, Copy)]
pub struct Target {
    hwnd: HWND,
    pid: u32,
    thread: u32,
    created: FILETIME,
}

pub unsafe fn external(hwnd: HWND) -> bool {
    if hwnd.is_null() || IsWindow(hwnd) == 0 {
        return false;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    pid != 0 && pid != GetCurrentProcessId() && !shell_surface(hwnd) && !desktop_surface(hwnd)
}

pub unsafe fn shell_surface(hwnd: HWND) -> bool {
    let mut name = [0; 64];
    let size = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32);
    matches!(
        String::from_utf16_lossy(&name[..size as usize]).as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

pub unsafe fn desktop_surface(hwnd: HWND) -> bool {
    let mut name = [0; 16];
    let size = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32);
    matches!(
        String::from_utf16_lossy(&name[..size as usize]).as_str(),
        "Progman" | "WorkerW"
    )
}

impl Target {
    pub unsafe fn capture(hwnd: HWND) -> Option<Self> {
        Self::inspect(hwnd, None)
    }

    unsafe fn inspect(hwnd: HWND, name: Option<&mut String>) -> Option<Self> {
        if !external(hwnd) {
            return None;
        }
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(hwnd, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let (mut created, mut exit, mut kernel, mut user) =
            (zeroed(), zeroed(), zeroed(), zeroed());
        let ok = GetProcessTimes(process, &mut created, &mut exit, &mut kernel, &mut user);
        if let Some(name) = name.filter(|_| ok != 0) {
            let mut buffer = vec![0; 32_768];
            let mut len = buffer.len() as u32;
            if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len) != 0 {
                let path = String::from_utf16_lossy(&buffer[..len as usize]);
                if let Some(file) = std::path::Path::new(&path)
                    .file_name()
                    .and_then(|s| s.to_str())
                {
                    if let Ok(normalized) = process_name(file) {
                        *name = normalized;
                    }
                }
            }
        }
        CloseHandle(process);
        (ok != 0).then_some(Self {
            hwnd,
            pid,
            thread,
            created,
        })
    }

    fn same(self, other: Self) -> bool {
        self.hwnd == other.hwnd
            && self.pid == other.pid
            && self.thread == other.thread
            && self.created.dwHighDateTime == other.created.dwHighDateTime
            && self.created.dwLowDateTime == other.created.dwLowDateTime
    }

    pub fn window(self) -> HWND {
        self.hwnd
    }

    unsafe fn valid(self) -> bool {
        Self::capture(self.hwnd).is_some_and(|other| self.same(other))
    }
}

pub const MANUAL: &str = "已复制，可手动粘贴";

pub struct Pending {
    target: Target,
    sequence: u32,
    key: PasteKey,
    deadline: Instant,
}

impl Pending {
    pub unsafe fn begin(
        target: Option<Target>,
        sequence: u32,
        form: &mut Form,
        config: &Config,
    ) -> Result<Self> {
        let target = target.ok_or(MANUAL)?;
        let mut name = String::new();
        if !Target::inspect(target.hwnd, Some(&mut name)).is_some_and(|other| target.same(other)) {
            return Err(MANUAL.into());
        }
        if GetForegroundWindow() != form.hwnd || GetClipboardSequenceNumber() != sequence {
            return Err(MANUAL.into());
        }
        ReleaseCapture();
        form.sync(Some(false))?;
        ShowWindow(form.hwnd, SW_HIDE);
        if SetForegroundWindow(target.hwnd) == 0 && GetForegroundWindow() != target.hwnd {
            return Err(MANUAL.into());
        }
        Ok(Self {
            target,
            sequence,
            key: config.paste_key(&name),
            deadline: Instant::now() + Duration::from_millis(750),
        })
    }

    pub unsafe fn tick(&self) -> Result<bool> {
        if Instant::now() >= self.deadline
            || GetForegroundWindow() != self.target.hwnd
            || GetClipboardSequenceNumber() != self.sequence
            || !self.target.valid()
        {
            return Err(MANUAL.into());
        }
        if [
            VK_CONTROL,
            VK_SHIFT,
            VK_MENU,
            VK_LWIN,
            VK_RWIN,
            VK_INSERT,
            b'V' as u16,
        ]
        .into_iter()
        .any(|key| GetAsyncKeyState(key as i32) < 0)
        {
            return Ok(false);
        }
        let events = keystroke::sequence(self.key);
        let scan = if self.key == PasteKey::ShiftInsert {
            let scan = MapVirtualKeyW(VK_INSERT.into(), MAPVK_VK_TO_VSC) as u16;
            if scan == 0 {
                return Err(MANUAL.into());
            }
            scan
        } else {
            0
        };
        let input = |event: Stroke| {
            let (vk, scan, flags) = if event.vk == VK_INSERT {
                (0, scan, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_SCANCODE)
            } else {
                (event.vk, 0, 0)
            };
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: scan,
                        dwFlags: flags | if event.up { KEYEVENTF_KEYUP } else { 0 },
                        ..zeroed()
                    },
                },
            }
        };
        let inputs: Vec<_> = events.iter().copied().map(input).collect();
        if GetForegroundWindow() != self.target.hwnd
            || GetClipboardSequenceNumber() != self.sequence
        {
            return Err(MANUAL.into());
        }
        let sent = SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
        if sent != inputs.len() as u32 {
            for release in keystroke::release(&events, sent as usize).map(input) {
                if SendInput(1, &release, size_of::<INPUT>() as i32) != 1 {
                    eprintln!("无法释放粘贴按键：{}", std::io::Error::last_os_error());
                }
            }
            return Err(MANUAL.into());
        }
        Ok(true)
    }
}
