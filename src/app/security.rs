use crate::core::win::*;
use windows_sys::Win32::{
    Security::*,
    System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
        PROCESS_QUERY_LIMITED_INFORMATION,
    },
};

pub(crate) struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(crate) fn error(action: &str) -> String {
    format!("{action}：{}", std::io::Error::last_os_error())
}

pub(crate) unsafe fn token(process: HANDLE, access: u32) -> Result<Handle> {
    let mut token = null_mut();
    if OpenProcessToken(process, access, &mut token) == 0 {
        return Err(error("无法读取进程令牌"));
    }
    Ok(Handle(token))
}

pub(crate) unsafe fn token_value<T>(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<T> {
    let mut data = zeroed();
    let mut length = 0;
    if GetTokenInformation(
        token,
        class,
        (&mut data as *mut T).cast(),
        size_of::<T>() as u32,
        &mut length,
    ) == 0
    {
        return Err(error("无法读取令牌属性"));
    }
    Ok(data)
}

pub(crate) unsafe fn token_data(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
) -> Result<Vec<usize>> {
    let mut length = 0;
    GetTokenInformation(token, class, null_mut(), 0, &mut length);
    if GetLastError() != ERROR_INSUFFICIENT_BUFFER {
        return Err(error("无法读取令牌属性大小"));
    }
    let mut data = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    if GetTokenInformation(token, class, data.as_mut_ptr().cast(), length, &mut length) == 0 {
        return Err(error("无法读取令牌属性"));
    }
    Ok(data)
}

pub(crate) unsafe fn sid(token: HANDLE) -> Result<Vec<u8>> {
    let data = token_data(token, TokenUser)?;
    let sid = (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid;
    Ok(slice::from_raw_parts(sid.cast(), GetLengthSid(sid) as usize).to_vec())
}

pub(crate) unsafe fn integrity(token: HANDLE) -> Result<u32> {
    let data = token_data(token, TokenIntegrityLevel)?;
    let sid = (*data.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
    Ok(*GetSidSubAuthority(
        sid,
        u32::from(*GetSidSubAuthorityCount(sid)) - 1,
    ))
}

pub(crate) unsafe fn elevated_token(token: HANDLE) -> Result<bool> {
    Ok(token_value::<TOKEN_ELEVATION>(token, TokenElevation)?.TokenIsElevated != 0)
}

pub(crate) unsafe fn elevated() -> Result<bool> {
    elevated_token(token(GetCurrentProcess(), TOKEN_QUERY)?.0)
}

pub(crate) unsafe fn same_session_user(first: HANDLE, second: HANDLE) -> Result<bool> {
    Ok(
        token_value::<u32>(first, TokenSessionId)? == token_value::<u32>(second, TokenSessionId)?
            && sid(first)? == sid(second)?,
    )
}

pub(crate) unsafe fn process_path(process: HANDLE) -> Result<PathBuf> {
    let mut path = vec![0; 32_768];
    let mut len = path.len() as u32;
    if QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) == 0 {
        return Err(error("无法读取进程映像路径"));
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

pub(crate) unsafe fn windows_dir() -> Result<PathBuf> {
    let mut path = vec![0; 32_768];
    let len = windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW(
        path.as_mut_ptr(),
        path.len() as u32,
    ) as usize;
    if len == 0 || len >= path.len() {
        return Err(error("无法定位 Windows 目录"));
    }
    Ok(OsString::from_wide(&path[..len]).into())
}

pub(crate) unsafe fn shell_process(access: u32) -> Result<Handle> {
    let shell = GetShellWindow();
    if shell.is_null() {
        return Err("找不到当前会话的桌面资源管理器。".into());
    }
    let mut pid = 0;
    if GetWindowThreadProcessId(shell, &mut pid) == 0 || pid == 0 {
        return Err(error("无法定位桌面资源管理器"));
    }
    let process = OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return Err(error("无法打开桌面资源管理器"));
    }
    let process = Handle(process);
    let actual = process_path(process.0)?;
    let expected = windows_dir()?.join("explorer.exe");
    if !actual.as_os_str().eq_ignore_ascii_case(expected.as_os_str()) {
        return Err("桌面资源管理器路径异常。".into());
    }
    let shell_token = token(process.0, TOKEN_QUERY)?;
    let current = token(GetCurrentProcess(), TOKEN_QUERY)?;
    if !same_session_user(shell_token.0, current.0)? {
        return Err("桌面资源管理器不是同会话、同用户进程。".into());
    }
    if integrity(shell_token.0)? != SECURITY_MANDATORY_MEDIUM_RID as u32 {
        return Err("桌面资源管理器完整性级别不是 Medium。".into());
    }
    if elevated_token(shell_token.0)? {
        return Err("桌面资源管理器处于管理员权限。".into());
    }
    Ok(process)
}

use std::{os::windows::ffi::OsStrExt, path::Path};
use windows_sys::Win32::{
    Security::Authorization::*, Storage::FileSystem::*, System::SystemServices::*,
};

pub(crate) struct Descriptor(pub PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub(crate) fn descriptor(sddl: &str) -> Result<Descriptor> {
    unsafe {
        let mut raw = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut raw,
            null_mut(),
        ) == 0
        {
            return Err(error("无法生成保护性访问控制列表"));
        }
        Ok(Descriptor(raw))
    }
}

fn known_sid(sid: PSID, known: WELL_KNOWN_SID_TYPE) -> bool {
    unsafe { IsWellKnownSid(sid, known) != 0 }
}

unsafe fn writer(sid: PSID) -> bool {
    if known_sid(sid, WinBuiltinAdministratorsSid) || known_sid(sid, WinLocalSystemSid) {
        return true;
    }
    // Windows owns some standard folders through the TrustedInstaller service SID.
    let mut installer = null_mut();
    if ConvertStringSidToSidW(
        wide("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464").as_ptr(),
        &mut installer,
    ) == 0
    {
        return false;
    }
    let matched = EqualSid(sid, installer) != 0;
    LocalFree(installer);
    matched
}

pub(crate) fn path_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub(crate) unsafe fn pin_image(path: &Path) -> Result<Vec<Handle>> {
    let mut current = PathBuf::new();
    let mut handles = Vec::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, std::path::Component::Prefix(_)) {
            continue;
        }
        let handle = CreateFileW(
            path_wide(&current).as_ptr(),
            FILE_READ_ATTRIBUTES | FILE_READ_DATA,
            if current == path {
                FILE_SHARE_READ
            } else {
                FILE_SHARE_READ | FILE_SHARE_WRITE
            },
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(error("无法锁定当前程序路径"));
        }
        let handle = Handle(handle);
        let mut info: BY_HANDLE_FILE_INFORMATION = zeroed();
        if GetFileInformationByHandle(handle.0, &mut info) == 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err("当前程序路径包含重解析点或无法核验。".into());
        }
        handles.push(handle);
    }
    Ok(handles)
}

unsafe fn protected_component(path: &Path, ancestors_only: bool) -> Result<bool> {
    let handle = CreateFileW(
        path_wide(path).as_ptr(),
        READ_CONTROL | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        null(),
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        null_mut(),
    );
    if handle == INVALID_HANDLE_VALUE {
        return Err(error("无法打开路径以检查安全性"));
    }
    let handle = Handle(handle);
    let mut info = zeroed::<BY_HANDLE_FILE_INFORMATION>();
    if GetFileInformationByHandle(handle.0, &mut info) == 0 {
        return Err(error("无法检查路径属性"));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(false);
    }
    let (mut owner, mut acl, mut sd) = (null_mut(), null_mut(), null_mut());
    let status = GetSecurityInfo(
        handle.0,
        SE_FILE_OBJECT,
        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
        &mut owner,
        null_mut(),
        &mut acl,
        null_mut(),
        &mut sd,
    );
    let _sd = Descriptor(sd);
    if status != ERROR_SUCCESS {
        return Err(format!("无法检查访问权限：Windows 错误 {status}。"));
    }
    if owner.is_null() || acl.is_null() || !writer(owner) {
        return Ok(false);
    }
    let mut changes =
        DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_ALL | GENERIC_WRITE | FILE_DELETE_CHILD;
    if !ancestors_only {
        changes |= FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_ATTRIBUTES | FILE_WRITE_EA;
    }
    for index in 0..u32::from((*acl).AceCount) {
        let mut ace = null_mut();
        if GetAce(acl, index, &mut ace) == 0 {
            return Err(error("无法读取访问控制项"));
        }
        let header = &*ace.cast::<ACE_HEADER>();
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        match u32::from(header.AceType) {
            ACCESS_ALLOWED_ACE_TYPE => {
                let ace = &*ace.cast::<ACCESS_ALLOWED_ACE>();
                if ace.Mask & changes != 0
                    && !writer((&ace.SidStart as *const u32).cast_mut().cast())
                {
                    return Ok(false);
                }
            }
            ACCESS_DENIED_ACE_TYPE => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

pub(crate) unsafe fn trusted_owner(sddl: &str, sid: &str) -> Result<bool> {
    let sd = descriptor(sddl)?;
    let mut owner = null_mut();
    let mut defaulted = 0;
    if GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted) == 0 || owner.is_null() {
        return Err(error("无法核验任务所有者"));
    }
    let mut user = null_mut();
    if ConvertStringSidToSidW(wide(sid).as_ptr(), &mut user) == 0 {
        return Err(error("无法核验任务用户 SID"));
    }
    let result = writer(owner) || EqualSid(owner, user) != 0;
    LocalFree(user);
    Ok(result)
}

pub(crate) unsafe fn protected_path(path: &Path) -> Result<bool> {
    verify_path(path, false)
}

pub(crate) unsafe fn verify_path(path: &Path, ancestor_only: bool) -> Result<bool> {
    use std::path::Component;
    let components: Vec<_> = path.components().collect();
    if !matches!(components.as_slice(), [Component::Prefix(prefix), Component::RootDir, ..]
        if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return Ok(false);
    }
    let mut current = PathBuf::new();
    for (i, component) in components.iter().enumerate() {
        if !matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::Normal(_)
        ) {
            return Ok(false);
        }
        current.push(component.as_os_str());
        if i > 0 && !protected_component(&current, ancestor_only || i + 2 < components.len())? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) unsafe fn secure_dir(path: &Path) -> Result<()> {
    if !verify_path(path.parent().ok_or("找不到目录的上级路径。")?, true)? {
        return Err(format!("上级目录访问权限不安全：{}", path.display()));
    }
    let sd = descriptor("O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)")?;
    let attr = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    if CreateDirectoryW(path_wide(path).as_ptr(), &attr) == 0
        && GetLastError() != ERROR_ALREADY_EXISTS
    {
        return Err(error("无法创建受保护目录"));
    }
    if !protected_component(path, false)? {
        return Err(format!("目录访问控制不安全：{}", path.display()));
    }
    Ok(())
}

pub(crate) unsafe fn known_folder(id: &windows_sys::core::GUID) -> Result<PathBuf> {
    let mut path = null_mut();
    let status = windows_sys::Win32::UI::Shell::SHGetKnownFolderPath(id, 0, null_mut(), &mut path);
    if status < 0 || path.is_null() {
        return Err(format!("无法定位受保护的系统目录（{status:#010x}）。"));
    }
    let len = (0..).position(|i| *path.add(i) == 0).unwrap();
    let output = OsString::from_wide(slice::from_raw_parts(path, len)).into();
    windows_sys::Win32::System::Com::CoTaskMemFree(path.cast());
    Ok(output)
}

pub(crate) unsafe fn sid_text(token: HANDLE) -> Result<String> {
    let bytes = sid(token)?;
    sid_to_text(bytes.as_ptr().cast_mut().cast())
}

unsafe fn sid_to_text(sid: PSID) -> Result<String> {
    let mut text = null_mut();
    if ConvertSidToStringSidW(sid, &mut text) == 0 {
        return Err(error("无法读取用户 SID"));
    }
    let len = (0..).position(|i| *text.add(i) == 0).unwrap();
    let result = String::from_utf16_lossy(slice::from_raw_parts(text, len));
    LocalFree(text.cast());
    Ok(result)
}

pub(crate) unsafe fn account_sid_text(account: &str) -> Result<String> {
    let account = wide(account);
    let (mut sid_size, mut domain_len, mut kind) = (0, 0, 0);
    if LookupAccountNameW(
        null(),
        account.as_ptr(),
        null_mut(),
        &mut sid_size,
        null_mut(),
        &mut domain_len,
        &mut kind,
    ) != 0
        || GetLastError() != ERROR_INSUFFICIENT_BUFFER
    {
        return Err(error("无法查询任务账户 SID"));
    }
    let mut sid = vec![0u32; (sid_size as usize).div_ceil(size_of::<u32>())];
    let mut domain = vec![0u16; domain_len as usize];
    if LookupAccountNameW(
        null(),
        account.as_ptr(),
        sid.as_mut_ptr().cast(),
        &mut sid_size,
        domain.as_mut_ptr(),
        &mut domain_len,
        &mut kind,
    ) == 0
    {
        return Err(error("无法解析任务账户 SID"));
    }
    sid_to_text(sid.as_mut_ptr().cast())
}

pub(crate) fn capture_dir(root: &Path) -> Result<PathBuf> {
    unsafe {
        let user = sid_text(
            token(
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
                TOKEN_QUERY,
            )?
            .0,
        )?;
        let sd = descriptor(&format!(
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;{user})"
        ))?;
        let directory = tempfile::Builder::new()
            .prefix("capture-")
            .tempdir_in(root)
            .map_err(|e| e.to_string())?;
        let (mut dacl, mut present, mut defaulted) = (null_mut(), 0, 0);
        if GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) == 0
            || present == 0
        {
            return Err(error("无法生成截图临时目录权限"));
        }
        let (mut owner, mut defaulted) = (null_mut(), 0);
        if GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted) == 0 || owner.is_null() {
            return Err(error("无法设置截图临时目录所有者"));
        }
        let path = path_wide(directory.path());
        let status = SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            null_mut(),
            dacl,
            null_mut(),
        );
        if status != ERROR_SUCCESS {
            return Err(format!("无法限制截图临时目录访问：Windows 错误 {status}。"));
        }
        Ok(directory.keep())
    }
}

pub(crate) fn create_capture_outputs(path: &Path) -> Result<()> {
    unsafe {
        let user = sid_text(token(GetCurrentProcess(), TOKEN_QUERY)?.0)?;
        // RapidOCR opens these exact files for writing. Only administrators can
        // add or replace entries in the capture directory.
        let sd = descriptor(&format!(
            "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFW;;;{user})"
        ))?;
        let attr = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        for name in crate::ocr_prepare::CAPTURE_OUTPUTS {
            let output = path.join(name);
            let handle = CreateFileW(
                path_wide(&output).as_ptr(),
                GENERIC_WRITE,
                0,
                &attr,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(crate::core::fs_safe::path_error(
                    "无法预建识字输出文件",
                    &output,
                    std::io::Error::last_os_error(),
                ));
            }
            drop(Handle(handle));
        }
    }
    Ok(())
}
