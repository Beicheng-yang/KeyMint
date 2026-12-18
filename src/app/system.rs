use super::security;
use crate::core::win::*;
use windows::{
    core::{Interface, BSTR, PCWSTR, VARIANT},
    Win32::{
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, IServiceProvider, CLSCTX_ALL, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
        },
        UI::Shell::{
            IShellBrowser, IShellDispatch2, IShellDispatch4, IShellFolderViewDual,
            IShellWindows, Shell, ShellWindows, CSIDL_DESKTOP, SID_STopLevelBrowser,
            SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
        },
    },
};
use windows_sys::Win32::{
    Security::TOKEN_QUERY,
    System::SystemServices::SECURITY_MANDATORY_MEDIUM_RID,
    System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    UI::Shell::ShellExecuteW,
};

pub struct Apartment;

impl Apartment {
    pub unsafe fn enter() -> Result<Self> {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|err| err.to_string())?;
        Ok(Self)
    }

    pub(crate) unsafe fn enter_if_needed() -> Result<Option<Self>> {
        use windows::Win32::System::Com::{CoGetApartmentType, APTTYPE, APTTYPEQUALIFIER};
        let (mut kind, mut qualifier) = (APTTYPE(0), APTTYPEQUALIFIER(0));
        match CoGetApartmentType(&mut kind, &mut qualifier) {
            Ok(()) => Ok(None),
            Err(err) if err.code().0 == CO_E_NOTINITIALIZED => Self::enter().map(Some),
            Err(err) => Err(err.to_string()),
        }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub unsafe fn desktop() -> Result<()> {
    let shell: IShellDispatch4 = CoCreateInstance(&Shell, None, CLSCTX_ALL)
        .map_err(|err| format!("无法连接 Windows Shell：{err}"))?;
    shell
        .ToggleDesktop()
        .map_err(|err| format!("无法切换显示桌面：{err}"))
}

pub unsafe fn open(owner: HWND, target: &str) -> Result<()> {
    launch(owner, target, None)
}

pub unsafe fn reveal(owner: HWND, target: &str) -> Result<()> {
    let explorer = security::windows_dir()?.join("explorer.exe");
    let explorer = explorer.to_str().ok_or("无法读取资源管理器路径。")?;
    launch(owner, explorer, Some(&format!("/select,\"{target}\"")))
}

pub unsafe fn launch(owner: HWND, target: &str, args: Option<&str>) -> Result<()> {
    if security::elevated()? {
        return explorer_launch(target, args);
    }
    let verb = wide("open");
    let target_wide = wide(target);
    let args = args.map(wide);
    let result = ShellExecuteW(
        owner,
        verb.as_ptr(),
        target_wide.as_ptr(),
        args.as_ref().map_or(null(), |args| args.as_ptr()),
        null(),
        SW_SHOWNORMAL,
    );
    if result as usize <= 32 {
        Err(format!(
            "无法打开 {target}（Windows 错误 {}）。",
            result as usize
        ))
    } else {
        Ok(())
    }
}

unsafe fn explorer_launch(target: &str, args: Option<&str>) -> Result<()> {
    let _apartment = Apartment::enter()?;
    let verify = |window: HWND| -> Result<()> {
        let mut shell_pid = 0;
        let mut pid = 0;
        if GetWindowThreadProcessId(GetShellWindow(), &mut shell_pid) == 0
            || GetWindowThreadProcessId(window, &mut pid) == 0 || pid != shell_pid
        {
            return Err("找不到当前会话的桌面资源管理器。".into());
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Err(security::error("无法检查桌面资源管理器"));
        }
        let process = security::Handle(process);
        let actual = security::process_path(process.0)?;
        let expected = security::windows_dir()?.join("explorer.exe");
        let token = security::token(process.0, TOKEN_QUERY)?;
        let current = security::token(GetCurrentProcess(), TOKEN_QUERY)?;
        if !actual.as_os_str().eq_ignore_ascii_case(expected.as_os_str())
            || !security::same_session_user(token.0, current.0)?
            || security::integrity(token.0)? != SECURITY_MANDATORY_MEDIUM_RID as u32
            || security::elevated_token(token.0)?
        {
            return Err("桌面资源管理器不是同会话、同用户的普通权限进程。".into());
        }
        Ok(())
    };
    let com_error = |err| format!("无法通过普通权限的桌面资源管理器打开 {target}：{err}");
    let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).map_err(com_error)?;
    let mut hwnd = 0;
    let desktop = windows.FindWindowSW(
        &VARIANT::from(CSIDL_DESKTOP as i32), &VARIANT::default(), SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH,
    ).map_err(com_error)?;
    verify(hwnd as u32 as usize as HWND)?;
    let provider: IServiceProvider = desktop.cast().map_err(com_error)?;
    let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser).map_err(com_error)?;
    let view = browser.QueryActiveShellView().map_err(com_error)?;
    verify(view.GetWindow().map_err(com_error)?.0)?;
    let background: IDispatch = view.GetItemObject(SVGIO_BACKGROUND).map_err(com_error)?;
    let folder: IShellFolderViewDual = background.cast().map_err(com_error)?;
    let shell: IShellDispatch2 = folder.Application().map_err(com_error)?.cast().map_err(com_error)?;
    shell.ShellExecute(
        &BSTR::from(target),
        &args.map_or_else(VARIANT::default, |args| VARIANT::from(BSTR::from(args))),
        &VARIANT::default(),
        &VARIANT::from(BSTR::from("open")),
        &VARIANT::from(SW_SHOWNORMAL),
    ).map_err(com_error)
}

pub unsafe fn folder(owner: HWND) -> Result<Option<String>> {
    choose_path(owner, true)
}

pub unsafe fn choose_path(owner: HWND, folder: bool) -> Result<Option<String>> {
    use windows::Win32::{
        Foundation::HWND as WinHwnd,
        System::Com::CoTaskMemFree,
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST,
            FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        },
    };
    let choose = || -> windows::core::Result<Option<String>> {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
        let flags = FOS_FORCEFILESYSTEM
            | FOS_PATHMUSTEXIST
            | if folder {
                FOS_PICKFOLDERS
            } else {
                FOS_FILEMUSTEXIST
            };
        dialog.SetOptions(dialog.GetOptions()? | flags)?;
        if !folder {
            let label = wide("应用程序 (*.exe)");
            let pattern = wide("*.exe");
            dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
                pszName: PCWSTR(label.as_ptr()),
                pszSpec: PCWSTR(pattern.as_ptr()),
            }])?;
        }
        if let Err(err) = dialog.Show(WinHwnd(owner)) {
            if err.code().0 as u32 == 0x800704C7 {
                return Ok(None);
            }
            return Err(err);
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let value = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(value?))
    };
    choose().map_err(|err| format!("无法选择路径：{err}"))
}
