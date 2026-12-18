use super::win::*;
use std::{fs, io, os::windows::ffi::OsStrExt, path::Path};
use windows_sys::Win32::Storage::FileSystem::*;

pub(crate) struct Directory(HANDLE);

impl Directory {
    pub(crate) fn open(path: &Path) -> io::Result<Option<Self>> {
        let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            // Deny renames while walking, and inspect the directory itself instead of its target.
            let handle = CreateFileW(
                path.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                let error = io::Error::last_os_error();
                return if error.kind() == io::ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            let dir = Self(handle);
            let mut info: BY_HANDLE_FILE_INFORMATION = zeroed();
            if GetFileInformationByHandle(handle, &mut info) == 0 {
                return Err(io::Error::last_os_error());
            }
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other("目录是重解析点"));
            }
            if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                return Err(io::Error::other("路径不是目录"));
            }
            Ok(Some(dir))
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(crate) fn path_error(action: &str, path: &Path, error: io::Error) -> String {
    format!("{action}「{}」：{error}", path.display())
}

fn unlink_files(path: &Path) -> Result<()> {
    let entries = fs::read_dir(path).map_err(|e| path_error("无法枚举目录", path, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| path_error("无法读取目录项", path, e))?;
        let file = entry.path();
        crate::ocr_prepare::retry(&[100, 200, 300], |_| fs::remove_file(&file))
            .map_err(|e| path_error("无法删除文件", &file, e))?;
    }
    Ok(())
}

fn remove(path: &Path, engine: bool) -> Result<()> {
    let Some(dir) = Directory::open(path).map_err(|e| path_error("无法检查待清理目录", path, e))?
    else {
        return Ok(());
    };
    if engine {
        remove_files(&path.join("models"))?;
    }
    unlink_files(path)?;
    drop(dir);
    crate::ocr_prepare::retry(&[100, 200, 300], |_| fs::remove_dir(path))
        .map_err(|e| path_error("无法删除目录", path, e))
}

pub(crate) fn remove_files(path: &Path) -> Result<()> {
    remove(path, false)
}

pub(crate) fn remove_engine(path: &Path) -> Result<()> {
    // Only visit the known models directory. Never recurse into arbitrary children.
    remove(path, true)
}

pub(crate) fn cleanup_result(result: Result<()>) {
    if let Err(error) = result {
        eprintln!("清理 OCR 文件失败：{error}");
    }
}
