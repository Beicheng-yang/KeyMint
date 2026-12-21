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
    Security::*,
    System::{Pipes::CreatePipe, SystemServices::SE_GROUP_INTEGRITY, Threading::*},
};

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

unsafe fn known_sid(kind: WELL_KNOWN_SID_TYPE, buffer: &mut [u32]) -> io::Result<PSID> {
    let mut size = std::mem::size_of_val(buffer) as u32;
    let sid = buffer.as_mut_ptr().cast();
    if CreateWellKnownSid(kind, null_mut(), sid, &mut size) == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

unsafe fn medium_token() -> Result<Handle> {
    let original = security::token(
        GetCurrentProcess(),
        // The restricted token inherits the source handle's access rights.
        TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
    )?;
    let mut administrators = [0; 17];
    let admin = SID_AND_ATTRIBUTES {
        Sid: known_sid(WinBuiltinAdministratorsSid, &mut administrators)
            .map_err(|e| e.to_string())?,
        Attributes: 0,
    };
    let mut raw = null_mut();
    let user = security::sid(original.0)?;
    let write = SID_AND_ATTRIBUTES {
        Sid: user.as_ptr().cast_mut().cast(),
        Attributes: 0,
    };
    if CreateRestrictedToken(
        original.0,
        DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
        1,
        &admin,
        0,
        null(),
        1,
        &write,
        &mut raw,
    ) == 0
    {
        return Err(security::error("无法限制识字进程权限"));
    }
    let token = Handle(raw);
    let size = size_of::<TOKEN_MANDATORY_LABEL>();
    let mut buffer =
        vec![0usize; (size + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
    let label = buffer.as_mut_ptr().cast::<TOKEN_MANDATORY_LABEL>();
    let medium = slice::from_raw_parts_mut(
        label.add(1).cast(),
        SECURITY_MAX_SID_SIZE as usize / size_of::<u32>(),
    );
    label.write(TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: known_sid(WinMediumLabelSid, medium).map_err(|e| e.to_string())?,
            Attributes: SE_GROUP_INTEGRITY as u32,
        },
    });
    let label_size = size as u32 + GetLengthSid((*label).Label.Sid);
    if SetTokenInformation(token.0, TokenIntegrityLevel, label.cast(), label_size) == 0 {
        return Err(security::error("无法设置识字进程完整性级别"));
    }
    if security::integrity(token.0)? != 8192 {
        return Err("识字进程令牌的完整性级别不是 Medium。".into());
    }
    Ok(token)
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
        let token = medium_token()?;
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
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
            return Err(security::error("无法配置识字子进程句柄"));
        }
        let _list = Attributes(list);
        let handles = [stdin.0, write.0];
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
            return Err(security::error("无法限制识字子进程继承句柄"));
        }
        let mut info: STARTUPINFOEXW = zeroed();
        info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        info.StartupInfo.hStdInput = stdin.0;
        info.StartupInfo.hStdOutput = write.0;
        info.StartupInfo.hStdError = write.0;
        info.lpAttributeList = list;
        let mut process: PROCESS_INFORMATION = zeroed();
        crate::ocr_prepare::retry(&[150, 150], |_| {
            let mut command = line.clone();
            if CreateProcessAsUserW(
                token.0,
                executable.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                // Use the supplied pipes without initializing a hidden console
                // for the write-restricted token.
                DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                work.as_ptr(),
                &info.StartupInfo,
                &mut process,
            ) == 0
            {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
        .map_err(|e| format!("无法启动普通权限识字引擎：{e}"))?;
        let process_handle = Handle(process.hProcess);
        drop(Handle(process.hThread));
        drop(write);
        drop(stdin);
        let mut output = Vec::new();
        let mut reader = File::from_raw_handle(stdout.0.cast());
        std::mem::forget(stdout);
        reader
            .read_to_end(&mut output)
            .map_err(|e| format!("无法读取识字引擎输出：{e}"))?;
        if WaitForSingleObject(process_handle.0, INFINITE) != WAIT_OBJECT_0 {
            return Err(security::error("无法等待识字引擎退出"));
        }
        let mut exit = 0;
        if GetExitCodeProcess(process_handle.0, &mut exit) == 0 {
            return Err(security::error("无法读取识字引擎退出码"));
        }
        Ok((exit, output))
    }
}
