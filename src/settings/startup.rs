use crate::core::win::*;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::System::Registry::*;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "KeyMint";

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

unsafe fn key(write: bool) -> Result<Option<Key>> {
    let mut key = null_mut();
    let status = if write {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN).as_ptr(),
            0,
            null(),
            0,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            null(),
            &mut key,
            null_mut(),
        )
    } else {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN).as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    match status {
        ERROR_SUCCESS => Ok(Some(Key(key))),
        ERROR_FILE_NOT_FOUND if !write => Ok(None),
        _ => Err(format!("无法访问开机自启设置：Windows 错误 {status}。")),
    }
}

unsafe fn value(key: &Key) -> Result<Option<Vec<u16>>> {
    let mut bytes = 0;
    let mut kind = 0;
    let name = wide(NAME);
    let status = RegQueryValueExW(
        key.0,
        name.as_ptr(),
        null(),
        &mut kind,
        null_mut(),
        &mut bytes,
    );
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!("无法读取开机自启设置：Windows 错误 {status}。"));
    }
    if kind != REG_SZ || bytes % 2 != 0 {
        return Ok(Some(Vec::new()));
    }
    let mut value = vec![0_u16; bytes as usize / 2];
    let status = RegQueryValueExW(
        key.0,
        name.as_ptr(),
        null(),
        &mut kind,
        value.as_mut_ptr().cast(),
        &mut bytes,
    );
    if status != ERROR_SUCCESS {
        return Err(format!("无法读取开机自启路径：Windows 错误 {status}。"));
    }
    value.truncate(bytes as usize / 2);
    Ok(Some(value))
}

pub unsafe fn enabled() -> Result<bool> {
    Ok(snapshot()?.is_some())
}

pub(crate) unsafe fn snapshot() -> Result<Option<Vec<u16>>> {
    match key(false)? {
        Some(key) => value(&key),
        None => Ok(None),
    }
}

pub(crate) unsafe fn restore(expected: Option<Vec<u16>>) -> Result<()> {
    let key = key(true)?.ok_or("找不到开机自启设置。")?;
    let name = wide(NAME);
    if let Some(text) = &expected {
        let status = RegSetValueExW(
            key.0,
            name.as_ptr(),
            0,
            REG_SZ,
            text.as_ptr().cast(),
            (text.len() * 2) as u32,
        );
        if status != ERROR_SUCCESS {
            return Err(format!("无法写入开机自启设置：Windows 错误 {status}。"));
        }
    } else {
        let status = RegDeleteValueW(key.0, name.as_ptr());
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(format!("无法删除开机自启设置：Windows 错误 {status}。"));
        }
    }
    if value(&key)? != expected {
        return Err("开机自启设置回读结果与写入值不一致。".into());
    }
    Ok(())
}

pub(crate) const NORMAL_ARG: &str = "--normal-autostart";

pub unsafe fn set(enabled: bool) -> Result<()> {
    let expected = if enabled {
        let exe = std::env::current_exe().map_err(|err| format!("无法定位灵键程序：{err}"))?;
        if !exe.is_absolute() {
            return Err("无法取得灵键的绝对路径。".into());
        }
        Some(std::iter::once(b'"' as u16)
            .chain(exe.as_os_str().encode_wide())
            .chain(wide(&format!("\" {NORMAL_ARG}")))
            .collect())
    } else {
        None
    };
    restore(expected)
}
