//! Windows AppContainer 离线推理进程与闲置回收。
//! 作者：yangyang

use super::{package, protocol, Cancel, Result};
use crate::{
    app::security::{self, Handle},
    core::win::*,
};
use serde::Serialize;
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::io::FromRawHandle,
    path::Path,
    sync::{mpsc, Mutex},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Security::{Authorization::*, Isolation::*, *},
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{
        JobObjects::*,
        Memory::{GetProcessHeap, HeapFree},
        Pipes::CreatePipe,
        Threading::*,
    },
};

const IDLE: Duration = Duration::from_secs(15);
const INFERENCE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(50);
const MAX_REPLY: u64 = 2 * 1024 * 1024;
type Exchange = (Vec<u8>, usize, Reply<Vec<String>>);

type Reply<T> = mpsc::SyncSender<Result<T>>;

enum Request {
    Translate(Vec<String>, Cancel, Reply<Vec<String>>),
    Stop(Reply<()>),
}

static WORKER: Mutex<Option<mpsc::SyncSender<Request>>> = Mutex::new(None);

fn service() -> Result<mpsc::SyncSender<Request>> {
    let mut worker = WORKER.lock().map_err(|_| "离线翻译服务锁不可用。")?;
    if let Some(request) = worker.as_ref() {
        return Ok(request.clone());
    }
    let (request, inbox) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("keymint-offline-translate".into())
        .spawn(move || run(inbox))
        .map_err(|e| format!("无法启动离线翻译服务：{e}"))?;
    *worker = Some(request.clone());
    Ok(request)
}

fn run(inbox: mpsc::Receiver<Request>) {
    let mut helper = None;
    loop {
        let request = match inbox.recv_timeout(IDLE) {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                helper = None;
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match request {
            Request::Stop(reply) => {
                helper = None;
                let _ = reply.send(Ok(()));
            }
            Request::Translate(lines, cancel, reply) => {
                let result = (|| {
                    cancel.check()?;
                    if helper.is_none() {
                        helper = Some(Helper::start(&cancel)?);
                    }
                    helper.as_ref().unwrap().infer(&lines, &cancel)
                })();
                if result.is_err() {
                    helper = None;
                }
                let _ = reply.send(result);
            }
        }
    }
}

pub(super) fn translate(lines: &[String], cancel: &Cancel) -> Result<Vec<String>> {
    let (reply, rx) = mpsc::sync_channel(1);
    service()?
        .try_send(Request::Translate(lines.to_vec(), cancel.clone(), reply))
        .map_err(|_| "离线翻译服务正忙，请稍后重试。")?;
    wait(rx, cancel)
}

pub(super) fn stop() -> Result<()> {
    let worker = WORKER.lock().map_err(|_| "离线翻译服务锁不可用。")?.clone();
    let Some(worker) = worker else {
        return Ok(());
    };
    let (reply, rx) = mpsc::sync_channel(1);
    worker
        .try_send(Request::Stop(reply))
        .map_err(|_| "离线翻译服务正忙，请稍后重试。")?;
    rx.recv_timeout(INFERENCE_TIMEOUT)
        .map_err(|_| "等待离线翻译进程结束超时。")?
        .map_err(|e| format!("无法结束离线翻译进程：{e}"))
}

fn wait<T>(rx: mpsc::Receiver<Result<T>>, cancel: &Cancel) -> Result<T> {
    let deadline = Instant::now() + INFERENCE_TIMEOUT;
    loop {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err("离线翻译超时。".into());
        }
        match rx.recv_timeout(POLL) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("离线翻译进程已退出。".into()),
        }
    }
}

struct Helper {
    job: Option<Handle>,
    process: Handle,
    pipe: mpsc::SyncSender<Exchange>,
    _profile: Profile,
    _package: package::Installed,
}

impl Drop for Helper {
    fn drop(&mut self) {
        drop(self.job.take()); // job closes before releasing file locks
        unsafe { WaitForSingleObject(self.process.0, 3000) };
    }
}

#[derive(Serialize)]
struct Input<'a> {
    protocol: u32,
    source: &'static str,
    target: &'static str,
    lines: Vec<protocol::Input<'a>>,
}

impl Helper {
    fn start(cancel: &Cancel) -> Result<Self> {
        let package = package::installed(cancel)?;
        cancel.check()?;
        let (job, process, input, output, profile) = unsafe { spawn(&package)? };
        let (pipe, requests) = mpsc::sync_channel::<Exchange>(1);
        let helper = Self {
            job: Some(job),
            process,
            pipe,
            _profile: profile,
            _package: package,
        };
        std::thread::Builder::new()
            .name("keymint-translate-pipe".into())
            .spawn(move || communicate(input, output, requests))
            .map_err(|e| format!("无法启动离线翻译管道：{e}"))?;
        Ok(helper)
    }

    fn infer(&self, lines: &[String], cancel: &Cancel) -> Result<Vec<String>> {
        let request = Input {
            protocol: 1,
            source: "en",
            target: "zh-CN",
            lines: protocol::indexed(lines),
        };
        let mut bytes = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let (reply, rx) = mpsc::sync_channel(1);
        self.pipe
            .try_send((bytes, lines.len(), reply))
            .map_err(|_| "离线翻译进程不可用。")?;
        wait(rx, cancel)
    }
}

fn communicate(mut input: File, output: File, requests: mpsc::Receiver<Exchange>) {
    let mut output = BufReader::new(output);
    for (bytes, count, reply) in requests {
        let result = (|| {
            input
                .write_all(&bytes)
                .map_err(|e| format!("无法发送离线翻译请求：{e}"))?;
            let mut line = Vec::new();
            (&mut output)
                .take(MAX_REPLY + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| format!("无法读取离线译文：{e}"))?;
            if line.last() != Some(&b'\n') || line.len() as u64 > MAX_REPLY {
                return Err("离线引擎没有返回完整且有界的 JSON 行。".into());
            }
            protocol::parse_batch(&line, count)
        })();
        let failed = result.is_err();
        if reply.send(result).is_err() || failed {
            break;
        }
    }
}

struct Sid(PSID);
impl Drop for Sid {
    fn drop(&mut self) {
        unsafe { FreeSid(self.0) };
    }
}

struct Local(*mut std::ffi::c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

fn win_code(code: u32, action: &str) -> Result<()> {
    if code != 0 {
        return Err(format!(
            "{action}：{}",
            io::Error::from_raw_os_error(code as i32)
        ));
    }
    Ok(())
}

struct Profile {
    sid: Sid,
    name: Vec<u16>,
}

impl Drop for Profile {
    fn drop(&mut self) {
        unsafe { DeleteAppContainerProfile(self.name.as_ptr()) };
    }
}

struct Library(HMODULE);
impl Drop for Library {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

unsafe fn verify_loopback(sid: PSID) -> Result<()> {
    let lib = LoadLibraryExW(
        wide("FirewallAPI.dll").as_ptr(),
        null_mut(),
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    );
    if lib.is_null() {
        return Err(security::error("无法加载离线网络隔离接口"));
    }
    let lib = Library(lib);
    let query = GetProcAddress(
        lib.0,
        c"NetworkIsolationGetAppContainerConfig".as_ptr().cast(),
    )
    .ok_or("找不到离线网络隔离接口。")?;
    let query: unsafe extern "system" fn(*mut u32, *mut *mut SID_AND_ATTRIBUTES) -> u32 =
        std::mem::transmute(query);
    let (mut count, mut entries) = (0, null_mut());
    win_code(query(&mut count, &mut entries), "无法验证离线网络隔离")?;
    if entries.is_null() {
        return if count == 0 {
            Ok(())
        } else {
            Err("离线网络隔离名单无效。".into())
        };
    }
    let mut exempt = false;
    let heap = GetProcessHeap();
    for entry in std::slice::from_raw_parts(entries, count as usize) {
        exempt |= EqualSid(entry.Sid, sid) != 0;
        HeapFree(heap, 0, entry.Sid);
    }
    HeapFree(heap, 0, entries.cast());
    if exempt {
        return Err("离线翻译沙箱存在回环网络豁免。".into());
    }
    Ok(())
}

unsafe fn app_profile(path: &Path) -> Result<Profile> {
    let generation = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("离线包目录名无效。")?;
    let name = wide(&format!("KeyMint.Translate.{generation}"));
    let label = wide("KeyMint Offline Translation");
    let mut sid = null_mut();
    let mut result = CreateAppContainerProfile(
        name.as_ptr(),
        label.as_ptr(),
        label.as_ptr(),
        null(),
        0,
        &mut sid,
    );
    if result as u32 == 0x800700B7 {
        result = DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid);
    }
    if result < 0 || sid.is_null() {
        return Err(format!(
            "无法创建离线翻译 AppContainer（0x{:08X}）。",
            result as u32
        ));
    }
    let profile = Profile {
        sid: Sid(sid),
        name,
    };
    verify_loopback(profile.sid.0)?;
    Ok(profile)
}

unsafe fn grant_read(path: &Path, sid: PSID) -> Result<()> {
    let path = security::path_wide(path);
    let (mut dacl, mut descriptor) = (null_mut(), null_mut());
    win_code(
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        ),
        "无法读取离线包权限",
    )?;
    let _descriptor = Local(descriptor);
    if dacl.is_null() {
        return Err("离线包权限无效。".into());
    }
    let mut entry: EXPLICIT_ACCESS_W = zeroed();
    entry.grfAccessPermissions = GENERIC_READ | GENERIC_EXECUTE;
    entry.grfAccessMode = SET_ACCESS;
    entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
    entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    entry.Trustee.ptstrName = sid.cast();
    let mut next = null_mut();
    win_code(
        SetEntriesInAclW(1, &entry, dacl, &mut next),
        "无法构建离线沙箱权限",
    )?;
    let _next = Local(next.cast());
    win_code(
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            next,
            null(),
        ),
        "无法授予沙箱只读权限",
    )
}

unsafe fn pipe(inherit_read: bool) -> Result<(Handle, Handle)> {
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write) = (null_mut(), null_mut());
    if CreatePipe(&mut read, &mut write, &attrs, 0) == 0 {
        return Err(security::error("无法创建离线翻译管道"));
    }
    let (read, write) = (Handle(read), Handle(write));
    if SetHandleInformation(
        if inherit_read { write.0 } else { read.0 },
        HANDLE_FLAG_INHERIT,
        0,
    ) == 0
    {
        return Err(security::error("无法限制离线翻译管道继承"));
    }
    Ok((read, write))
}

unsafe fn attribute(list: &Attributes, key: u32, value: &[impl Sized]) -> Result<()> {
    if UpdateProcThreadAttribute(
        list.0,
        0,
        key as usize,
        value.as_ptr().cast(),
        size_of_val(value),
        null_mut(),
        null(),
    ) == 0
    {
        return Err(security::error("无法设置离线翻译进程隔离"));
    }
    Ok(())
}

unsafe fn spawn(package: &package::Installed) -> Result<(Handle, Handle, File, File, Profile)> {
    let profile = app_profile(&package.path)?;
    let sid = &profile.sid;
    grant_read(&package.path, sid.0)?;
    for path in package.paths() {
        grant_read(&path, sid.0)?;
    }
    let (stdin, input) = pipe(true)?;
    let (output, stdout) = pipe(false)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let stderr = CreateFileW(
        wide("NUL").as_ptr(),
        GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        &attrs,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        null_mut(),
    );
    if stderr == INVALID_HANDLE_VALUE {
        return Err(security::error("无法初始化离线引擎日志句柄"));
    }
    let stderr_sink = Handle(stderr);
    let raw_job = CreateJobObjectW(null(), null());
    if raw_job.is_null() {
        return Err(security::error("无法创建离线翻译作业"));
    }
    let job = Handle(raw_job);
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    if SetInformationJobObject(
        job.0,
        JobObjectExtendedLimitInformation,
        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
        size_of_val(&limits) as u32,
    ) == 0
    {
        return Err(security::error("无法限制离线翻译作业"));
    }

    let mut size = 0;
    InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut size);
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let list = storage.as_mut_ptr().cast();
    if InitializeProcThreadAttributeList(list, 3, 0, &mut size) == 0 {
        return Err(security::error("无法初始化离线翻译沙箱"));
    }
    // Win32 borrows these values until the attribute list is deleted.
    let caps = [SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        Capabilities: null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    }];
    let handles = [stdin.0, stdout.0, stderr_sink.0];
    let jobs = [job.0];
    let list = Attributes(list);
    attribute(&list, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &caps)?;
    attribute(&list, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
    attribute(&list, PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;

    let exe = security::path_wide(&package.path.join(package.manifest.helper()));
    let dir = security::path_wide(&package.path);
    let mut command = vec![b'"' as u16];
    command.extend_from_slice(&exe[..exe.len() - 1]);
    command.extend(wide("\" --stdio"));
    let system = std::env::var_os("SystemRoot").ok_or("找不到 Windows 系统目录。")?;
    let mut environment = wide(&format!("SystemRoot={}", system.to_string_lossy()));
    environment.push(0);
    let mut info: STARTUPINFOEXW = zeroed();
    info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = stdin.0;
    info.StartupInfo.hStdOutput = stdout.0;
    info.StartupInfo.hStdError = stderr_sink.0;
    info.lpAttributeList = list.0;
    let mut process: PROCESS_INFORMATION = zeroed();
    crate::ocr_prepare::retry(&[100, 200, 300], |_| {
        let mut line = command.clone();
        if CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            dir.as_ptr(),
            &info.StartupInfo,
            &mut process,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
    .map_err(|e| format!("无法在无网络权限的沙箱内启动离线引擎：{e}"))?;
    let process_handle = Handle(process.hProcess);
    let thread = Handle(process.hThread);
    let token = security::token(process_handle.0, TOKEN_QUERY)?;
    let (mut container, mut bytes) = (0u32, 0);
    if GetTokenInformation(
        token.0,
        TokenIsAppContainer,
        (&mut container as *mut u32).cast(),
        4,
        &mut bytes,
    ) == 0
        || container != 1
    {
        return Err("离线引擎未取得 AppContainer 令牌，启动已中止。".into());
    }
    if ResumeThread(thread.0) == u32::MAX {
        return Err(security::error("无法恢复离线引擎沙箱线程"));
    }
    let input_file = File::from_raw_handle(input.0.cast());
    let output_file = File::from_raw_handle(output.0.cast());
    std::mem::forget(input);
    std::mem::forget(output);
    Ok((job, process_handle, input_file, output_file, profile))
}
