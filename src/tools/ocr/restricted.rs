use crate::{
    app::security::{self, Handle},
    core::win::*,
};
use std::{
    fs::File,
    io::{self, Read},
    os::windows::io::FromRawHandle,
    path::Path,
};
use windows_sys::Win32::{
    Security::{SECURITY_ATTRIBUTES, TOKEN_QUERY},
    System::{Pipes::CreatePipe, Threading::*},
};

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

struct RemoteHandle {
    explorer: HANDLE,
    handle: HANDLE,
}
impl Drop for RemoteHandle {
    fn drop(&mut self) {
        unsafe {
            DuplicateHandle(
                self.explorer,
                self.handle,
                null_mut(),
                null_mut(),
                0,
                0,
                DUPLICATE_CLOSE_SOURCE,
            );
        }
    }
}

struct Child {
    process: Handle,
    thread: Handle,
    resumed: bool,
}
impl Drop for Child {
    fn drop(&mut self) {
        unsafe {
            if !self.resumed {
                TerminateProcess(self.process.0, 1);
            }
        }
    }
}

fn other(error: String) -> io::Error {
    io::Error::new(io::ErrorKind::Other, error)
}

unsafe fn duplicate(explorer: HANDLE, local: HANDLE) -> Result<RemoteHandle> {
    let mut remote = null_mut();
    if DuplicateHandle(
        GetCurrentProcess(),
        local,
        explorer,
        &mut remote,
        0,
        1,
        DUPLICATE_SAME_ACCESS,
    ) == 0
    {
        return Err(security::error("无法复制识字进程管道句柄"));
    }
    Ok(RemoteHandle {
        explorer,
        handle: remote,
    })
}

unsafe fn pipe(attributes: &SECURITY_ATTRIBUTES, keep_read: bool) -> io::Result<(Handle, Handle)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    if CreatePipe(&mut read, &mut write, attributes, 0) == 0 {
        return Err(io::Error::last_os_error());
    }
    let (read, write) = (Handle(read), Handle(write));
    if SetHandleInformation(
        if keep_read { read.0 } else { write.0 },
        HANDLE_FLAG_INHERIT,
        0,
    ) == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((read, write))
}

pub(super) fn run(executable: &Path, work: &Path, args: &[&str]) -> Result<(u32, Vec<u8>)> {
    unsafe {
        let executable = security::path_wide(executable);
        let work = security::path_wide(work);
        // All argument values are fixed ASCII tokens. Only argv[0] needs quoting.
        let mut line = vec![34];
        line.extend_from_slice(&executable[..executable.len() - 1]);
        line.extend(wide(&format!("\" {}", args.join(" "))));
        let attr = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        let (stdout, write) = pipe(&attr, true).map_err(|e| e.to_string())?;
        let (stdin, input) = pipe(&attr, false).map_err(|e| e.to_string())?;
        drop(input);
        let child = crate::ocr_prepare::retry(&[150, 150], |_| -> io::Result<Child> {
            let explorer = security::shell_process(PROCESS_CREATE_PROCESS | PROCESS_DUP_HANDLE)
                .map_err(other)?;
            let remote_stdin = duplicate(explorer.0, stdin.0).map_err(other)?;
            let remote_write = duplicate(explorer.0, write.0).map_err(other)?;
            let mut size = 0;
            InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size);
            let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
            let list = storage.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(list, 2, 0, &mut size) == 0 {
                return Err(other(security::error("无法配置识字子进程句柄")));
            }
            let _list = Attributes(list);
            if UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_PARENT_PROCESS as usize,
                (&explorer.0 as *const HANDLE).cast(),
                size_of::<HANDLE>(),
                null_mut(),
                null(),
            ) == 0
            {
                return Err(other(security::error("无法配置识字子进程父进程")));
            }
            let handles = [remote_stdin.handle, remote_write.handle];
            if UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of::<[HANDLE; 2]>(),
                null_mut(),
                null(),
            ) == 0
            {
                return Err(other(security::error("无法限制识字子进程继承句柄")));
            }
            let mut info: STARTUPINFOEXW = zeroed();
            info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            info.StartupInfo.hStdInput = remote_stdin.handle;
            info.StartupInfo.hStdOutput = remote_write.handle;
            info.StartupInfo.hStdError = remote_write.handle;
            info.StartupInfo.lpDesktop = null_mut();
            info.lpAttributeList = list;
            let mut process: PROCESS_INFORMATION = zeroed();
            let mut command = line.clone();
            let created = CreateProcessW(
                executable.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                work.as_ptr(),
                &info.StartupInfo,
                &mut process,
            );
            drop(remote_stdin);
            drop(remote_write);
            if created == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut child = Child {
                process: Handle(process.hProcess),
                thread: Handle(process.hThread),
                resumed: false,
            };
            let token = security::token(child.process.0, TOKEN_QUERY).map_err(other)?;
            let current = security::token(GetCurrentProcess(), TOKEN_QUERY).map_err(other)?;
            if security::integrity(token.0).map_err(other)? != 8192
                || security::elevated_token(token.0).map_err(other)?
                || !security::same_session_user(token.0, current.0).map_err(other)?
            {
                return Err(other("识字进程未使用同会话、同用户的普通权限令牌。".into()));
            }
            if ResumeThread(child.thread.0) == u32::MAX {
                return Err(other(security::error("无法恢复识字引擎线程")));
            }
            child.resumed = true;
            Ok(child)
        })
        .map_err(|e| format!("无法启动普通权限识字引擎：{e}"))?;
        drop(write);
        drop(stdin);
        let mut output = Vec::new();
        let mut reader = File::from_raw_handle(stdout.0.cast());
        std::mem::forget(stdout);
        reader
            .read_to_end(&mut output)
            .map_err(|e| format!("无法读取识字引擎输出：{e}"))?;
        if WaitForSingleObject(child.process.0, INFINITE) != WAIT_OBJECT_0 {
            return Err(security::error("无法等待识字引擎退出"));
        }
        let mut exit = 0;
        if GetExitCodeProcess(child.process.0, &mut exit) == 0 {
            return Err(security::error("无法读取识字引擎退出码"));
        }
        Ok((exit, output))
    }
}
