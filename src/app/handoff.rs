use super::{
    security::{self, Handle},
    system,
};
use crate::core::win::*;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Security::{SECURITY_ATTRIBUTES, TOKEN_QUERY},
    Storage::FileSystem::*,
    System::{Com::CoCreateGuid, Pipes::*, Threading::*},
    UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
};

pub(super) const INSTANCE: &str = r"Local\LumaSnap.Tray.Instance";
const GATE: &str = r"Local\KeyMint.StartupGate.v5";
pub(crate) const ARG: &str = "--elevated-handoff";
const PIPE_PREFIX: &str = r"\\.\pipe\KeyMint.Elevation.";
const READY: u8 = 1;
const GO: u8 = 2;
const ACK: u8 = 3;
const COMMIT: u8 = 4;
const COPY: u8 = 5;

pub(super) struct Pipe(Handle, Vec<Handle>);
// A pipe endpoint is transferred once from the UAC worker to the UI thread.
unsafe impl Send for Pipe {}

impl Pipe {
    unsafe fn write(&self, byte: u8) -> Result<()> {
        let mut count = 0;
        if WriteFile(self.0 .0, &byte, 1, &mut count, null_mut()) == 0 || count != 1 {
            return Err(security::error("无法写入管理员交接通道"));
        }
        Ok(())
    }

    unsafe fn poll(&self, deadline: Instant) -> Result<Option<u8>> {
        if Instant::now() >= deadline {
            return Err("管理员交接超时。".into());
        }
        let (mut byte, mut count) = (0, 0);
        if ReadFile(self.0 .0, &mut byte, 1, &mut count, null_mut()) != 0 {
            return Ok((count == 1).then_some(byte));
        }
        let err = GetLastError();
        match err {
            ERROR_NO_DATA | ERROR_PIPE_LISTENING => Ok(None),
            _ => Err(format!("管理员交接通道已断开（Windows 错误 {err}）。")),
        }
    }

    unsafe fn read(&self, deadline: Instant) -> Result<u8> {
        loop {
            if let Some(byte) = self.poll(deadline)? {
                return Ok(byte);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    unsafe fn expect(&self, signal: u8, deadline: Instant) -> Result<()> {
        if self.read(deadline)? != signal {
            return Err("管理员交接协议状态不一致。".into());
        }
        Ok(())
    }

    pub(super) unsafe fn begin_handover(&self, copy: bool) -> Result<Instant> {
        self.write(if copy { COPY } else { GO })?;
        Ok(Instant::now() + Duration::from_secs(5))
    }

    pub(super) unsafe fn poll_ack(&self, deadline: Instant) -> Result<bool> {
        match self.poll(deadline)? {
            None => Ok(false),
            Some(ACK) => Ok(true),
            _ => Err("管理员交接协议状态不一致。".into()),
        }
    }

    pub(super) unsafe fn commit(&self) -> Result<()> {
        self.write(COMMIT)
    }
}

unsafe fn mutex(name: &str) -> Result<Option<Handle>> {
    let token = security::token(GetCurrentProcess(), TOKEN_QUERY)?;
    let sid = security::sid_text(token.0)?;
    let access = if security::elevated_token(token.0)? {
        "0x00100000"
    } else {
        "GA"
    };
    let descriptor =
        security::descriptor(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;{access};;;{sid})"))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let handle = CreateMutexW(&attributes, 0, wide(name).as_ptr());
    let status = GetLastError();
    if handle.is_null() {
        if status == ERROR_ACCESS_DENIED {
            // Ordinary instances can encounter the elevated instance's DACL.
            let existing = OpenMutexW(SYNCHRONIZE, 0, wide(name).as_ptr());
            if !existing.is_null() {
                CloseHandle(existing);
                return Ok(None);
            }
        }
        return Err(format!("无法检查灵键单实例锁（Windows 错误 {status}）。"));
    }
    let handle = Handle(handle);
    Ok((status != ERROR_ALREADY_EXISTS).then_some(handle))
}

pub(super) unsafe fn instance() -> Result<Option<Handle>> {
    mutex(INSTANCE)
}

pub(super) unsafe fn gate() -> Result<Option<Handle>> {
    mutex(GATE)
}

pub(super) unsafe fn verify_peer(process: HANDLE, elevated: bool) -> Result<()> {
    let me = GetCurrentProcess();
    let local = security::token(me, TOKEN_QUERY)?;
    let peer = security::token(process, TOKEN_QUERY)?;
    if !security::same_session_user(local.0, peer.0)?
        || security::elevated_token(peer.0)? != elevated
        || !security::process_path(me)?
            .as_os_str()
            .eq_ignore_ascii_case(security::process_path(process)?.as_os_str())
    {
        return Err("管理员交接要求同一账号、同一会话及同一灵键程序。".into());
    }
    Ok(())
}

pub(super) fn start(owner: isize) -> Result<mpsc::Receiver<Result<Pipe>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("keymint-elevation".into())
        .spawn(move || unsafe {
            let _ = tx.send(launch(owner as HWND));
        })
        .map_err(|e| format!("无法启动管理员交接：{e}"))?;
    Ok(rx)
}

unsafe fn launch(owner: HWND) -> Result<Pipe> {
    let _apartment = system::Apartment::enter()?;
    let mut guid = zeroed::<windows_sys::core::GUID>();
    if CoCreateGuid(&mut guid) < 0 {
        return Err("无法生成管理员交接标识。".into());
    }
    let nonce = format!("{:08x}{:04x}{:04x}", guid.data1, guid.data2, guid.data3)
        + &guid
            .data4
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
    let path = wide(&format!("{PIPE_PREFIX}{nonce}"));
    let sid = security::sid_text(security::token(GetCurrentProcess(), TOKEN_QUERY)?.0)?;
    let desc = security::descriptor(&format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})"))?;
    let attr = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: desc.0,
        bInheritHandle: 0,
    };
    let raw = CreateNamedPipeW(
        path.as_ptr(),
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
        1,
        32,
        32,
        0,
        &attr,
    );
    if raw == INVALID_HANDLE_VALUE {
        return Err(security::error("无法创建管理员交接通道"));
    }
    let mut pipe = Pipe(Handle(raw), Vec::new());
    let exe_path = security::process_path(GetCurrentProcess())?;
    // Keep the selected image and all directories stable throughout the UAC exchange.
    pipe.1 = security::pin_image(&exe_path)?;
    let parameters = format!("{ARG} {} {nonce}", GetCurrentProcessId());
    let process = run_elevated(owner, &exe_path, &parameters)?;
    let expected = GetProcessId(process.0);
    if expected == 0 {
        return Err(security::error("无法读取管理员子进程标识"));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if Instant::now() >= deadline || WaitForSingleObject(process.0, 0) == WAIT_OBJECT_0 {
            return Err("管理员实例预检超时。".into());
        }
        if ConnectNamedPipe(pipe.0 .0, null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED {
            let mut actual = 0;
            if GetNamedPipeClientProcessId(pipe.0 .0, &mut actual) == 0 || actual != expected {
                DisconnectNamedPipe(pipe.0 .0);
            } else {
                verify_peer(process.0, true)?;
                pipe.expect(READY, deadline)?;
                return Ok(pipe);
            }
        } else if GetLastError() != ERROR_PIPE_LISTENING {
            return Err(security::error("管理员交接通道连接失败"));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

pub(super) unsafe fn run_elevated(owner: HWND, exe_path: &std::path::Path, parameters: &str) -> Result<Handle> {
    let exe = security::path_wide(exe_path);
    let parameters = wide(parameters);
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: parameters.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..zeroed()
    };
    if ShellExecuteExW(&mut info) == 0 {
        if GetLastError() == ERROR_CANCELLED {
            return Err("已取消管理员权限请求。".into());
        }
        return Err(security::error("无法请求管理员权限"));
    }
    if info.hProcess.is_null() {
        return Err("无法验证管理员子进程。".into());
    }
    Ok(Handle(info.hProcess))
}

pub(crate) struct Arrival {
    pipe: Pipe,
    _gate: Handle,
    pub(super) deadline: Instant,
    pub(super) copy: bool,
}

impl Arrival {
    pub(crate) unsafe fn connect(parent: u32, nonce: &str) -> Result<Self> {
        if nonce.len() != 32
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || !security::elevated()?
        {
            return Err("管理员交接参数或权限无效。".into());
        }
        let name = wide(&format!("{PIPE_PREFIX}{nonce}"));
        let raw = CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        );
        if raw == INVALID_HANDLE_VALUE {
            return Err(security::error("无法连接旧实例"));
        }
        let pipe = Pipe(Handle(raw), Vec::new());
        let mut actual = 0;
        if GetNamedPipeServerProcessId(raw, &mut actual) == 0 || actual != parent {
            return Err("旧实例的通道进程标识不一致。".into());
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, parent);
        if process.is_null() {
            return Err(security::error("无法验证旧实例"));
        }
        verify_peer(Handle(process).0, false)?;
        let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
        if SetNamedPipeHandleState(raw, &mode, null(), null()) == 0 {
            return Err(security::error("无法设置管理员交接通道"));
        }
        let gate = OpenMutexW(SYNCHRONIZE, 0, wide(GATE).as_ptr());
        if gate.is_null() {
            return Err(security::error("无法保留交接期间的单实例保护"));
        }
        let gate = Handle(gate);
        pipe.write(READY)?;
        let copy = match pipe.read(Instant::now() + Duration::from_secs(10))? {
            GO => false,
            COPY => true,
            _ => return Err("旧实例拒绝移交。".into()),
        };
        Ok(Self {
            pipe,
            _gate: gate,
            deadline: Instant::now() + Duration::from_secs(5),
            copy,
        })
    }

    pub(super) unsafe fn acknowledge(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err("新实例注册超时。".into());
        }
        self.pipe.write(ACK)?;
        self.pipe.expect(COMMIT, self.deadline)
    }
}
