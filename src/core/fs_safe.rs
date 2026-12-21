#[cfg(windows)]
use super::win::*;
#[cfg(not(windows))]
type Result<T> = std::result::Result<T, String>;
use crate::ocr_prepare::{regular_file, retry, CAPTURE_OUTPUTS, MODELS};
#[cfg(windows)]
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::*;

const MARKER: &str = ".keymint-ocr-work";
const OWNER: &[u8] = b"KeyMint OCR workspace v1\n";
const ACTIVE: &str = ".active.lock";

#[cfg(windows)]
pub(crate) struct Directory(HANDLE);

#[cfg(windows)]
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

#[cfg(windows)]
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

#[cfg(not(windows))]
pub(crate) struct Directory;

#[cfg(not(windows))]
impl Directory {
    pub(crate) fn open(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(info) if info.is_dir() => Ok(Some(Self)),
            Ok(_) => Err(io::Error::other("路径不是普通目录")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub(crate) struct ActivityLock(fs::File);

impl ActivityLock {
    pub(crate) fn open(path: &Path, create: bool) -> io::Result<Option<Self>> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(create);
        #[cfg(windows)]
        opts.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let file = match opts.open(path) {
            #[cfg(windows)]
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                return Ok(None)
            }
            result => result?,
        };
        let info = file.metadata()?;
        #[cfg(windows)]
        if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("活动锁文件是重解析点"));
        }
        if !info.is_file() {
            return Err(io::Error::other("活动锁不是普通文件"));
        }
        #[cfg(not(windows))]
        {
            if !regular_file(path)? {
                return Err(io::Error::other("活动锁不是普通文件"));
            }
            match file.try_lock() {
                Ok(()) => (),
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(Some(Self(file)))
    }

    fn remove(self, _path: &Path) -> io::Result<()> {
        #[cfg(windows)]
        unsafe {
            // Delete by handle while it is still exclusive. A new user cannot
            // open the lock between releasing our handle and unlinking it.
            let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            if SetFileInformationByHandle(
                self.0.as_raw_handle(),
                FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let result = fs::remove_file(_path);
            drop(self.0);
            result
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum OcrDirectory {
    Capture,
    #[cfg(any(feature = "bundled-ocr", test))]
    Cache,
}

pub(crate) struct ManagedOcr {
    directory: Directory,
    lock: ActivityLock,
}

impl ManagedOcr {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let held = Self::lock(path, true)
            .map_err(|e| path_error("无法创建 OCR 活动锁", path, e))?
            .ok_or_else(|| format!("OCR 目录正在使用：{}", path.display()))?;
        use io::Write;
        let marker = path.join(MARKER);
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&marker)
            .and_then(|mut file| file.write_all(OWNER))
            .map_err(|e| path_error("无法写入 OCR 归属标记", &marker, e))?;
        Ok(held)
    }

    pub(crate) fn open(path: &Path) -> Result<Option<Self>> {
        Self::lock(path, false).map_err(|e| path_error("无法核验 OCR 目录或活动锁", path, e))
    }

    fn lock(path: &Path, create: bool) -> io::Result<Option<Self>> {
        let directory = Directory::open(path)?.ok_or(io::ErrorKind::NotFound)?;
        let lock = ActivityLock::open(&path.join(ACTIVE), create)?;
        Ok(lock.map(|lock| Self { directory, lock }))
    }

    pub(crate) fn verify_owner(&self, path: &Path) -> Result<()> {
        let marker = path.join(MARKER);
        let owned = (|| {
            use io::Read;
            if !regular_file(&marker)? {
                return Ok(false);
            }
            let mut bytes = Vec::new();
            fs::File::open(&marker)?
                .take(OWNER.len() as u64 + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes == OWNER)
        })()
        .map_err(|e| path_error("无法读取 OCR 归属标记", &marker, e))?;
        if !owned {
            return Err(format!("保留归属未核实的 OCR 目录：{}", path.display()));
        }

        Ok(())
    }

    pub(crate) fn remove(self, path: &Path, kind: OcrDirectory, protected: bool) -> Result<()> {
        check_protection(path, protected)?;
        self.verify_owner(path)?;
        let marker = path.join(MARKER);
        #[cfg(any(feature = "bundled-ocr", test))]
        let models_path = path.join("models");
        #[cfg(any(feature = "bundled-ocr", test))]
        let models = if matches!(kind, OcrDirectory::Cache) {
            Directory::open(&models_path)
                .map_err(|e| path_error("保留无法核验的 OCR 模型目录", &models_path, e))?
        } else {
            None
        };
        let mut files = Vec::new();
        #[cfg(any(feature = "bundled-ocr", test))]
        if models.is_some() {
            check_protection(&models_path, protected)?;
            collect_files(&models_path, &MODELS, &[], &mut files)?;
        }
        match kind {
            OcrDirectory::Capture => {
                let mut allowed = MODELS.to_vec();
                allowed.push("capture.png");
                allowed.extend(CAPTURE_OUTPUTS);
                collect_files(path, &allowed, &[MARKER, ACTIVE], &mut files)?;
            }
            #[cfg(any(feature = "bundled-ocr", test))]
            OcrDirectory::Cache => collect_files(
                path,
                &["RapidOcrOnnx.exe", "licenses.txt", ".ready"],
                if models.is_some() {
                    &[MARKER, ACTIVE, "models"]
                } else {
                    &[MARKER, ACTIVE]
                },
                &mut files,
            )?,
        }
        for file in files {
            unlink(&file)?;
        }
        #[cfg(any(feature = "bundled-ocr", test))]
        if let Some(models) = models {
            drop(models);
            remove_empty(&models_path)?;
        }
        unlink(&marker)?;
        self.lock
            .remove(&path.join(ACTIVE))
            .map_err(|e| path_error("无法删除 OCR 活动锁", path, e))?;
        drop(self.directory);
        remove_empty(path)
    }
}

fn check_protection(_path: &Path, _protected: bool) -> Result<()> {
    #[cfg(windows)]
    if _protected && !unsafe { crate::app::security::protected_path(_path)? } {
        return Err(format!("保留权限不安全的 OCR 目录：{}", _path.display()));
    }
    Ok(())
}

fn collect_files(
    path: &Path,
    allowed: &[&str],
    checked: &[&str],
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    let entries = fs::read_dir(path).map_err(|e| path_error("无法枚举 OCR 目录", path, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| path_error("无法读取 OCR 目录项", path, e))?;
        let name = entry.file_name();
        let file = entry.path();
        if checked.iter().any(|name_allowed| name == *name_allowed) {
            continue;
        }
        if !allowed.iter().any(|name_allowed| name == *name_allowed)
            || !regular_file(&file).map_err(|e| path_error("无法核验 OCR 文件", &file, e))?
        {
            return Err(format!(
                "保留包含未知或不安全条目的 OCR 目录：{}",
                file.display()
            ));
        }
        files.push(file);
    }
    Ok(())
}

fn unlink(path: &Path) -> Result<()> {
    retry(&[100, 200, 300], |_| fs::remove_file(path))
        .map_err(|e| path_error("无法删除 OCR 文件", path, e))
}

fn remove_empty(path: &Path) -> Result<()> {
    retry(&[100, 200, 300], |_| fs::remove_dir(path))
        .map_err(|e| path_error("无法删除 OCR 目录", path, e))
}

/// Returns false when another process still holds the activity lock.
pub(crate) fn remove_ocr(path: &Path, kind: OcrDirectory, protected: bool) -> Result<bool> {
    let Some(_directory) =
        Directory::open(path).map_err(|e| path_error("无法核验待清理的 OCR 目录", path, e))?
    else {
        return Ok(true);
    };
    // Keep the original directory pinned until opening and verifying its lock.
    let held = ManagedOcr::open(path)?;
    drop(_directory);
    let Some(held) = held else {
        return Ok(false);
    };
    held.remove(path, kind, protected)?;
    Ok(true)
}

pub(crate) fn cleanup_result(result: Result<()>) {
    if let Err(error) = result {
        eprintln!("清理 OCR 文件失败：{error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_requires_ownership_and_a_complete_whitelist() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("capture-managed");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("capture.png"), []).unwrap();

        assert!(remove_ocr(&path, OcrDirectory::Capture, false).is_err());
        assert!(path.join("capture.png").is_file());
        drop(ManagedOcr::create(&path).unwrap());
        fs::write(path.join(MARKER), "foreign").unwrap();
        assert!(remove_ocr(&path, OcrDirectory::Capture, false).is_err());
        assert!(path.join("capture.png").is_file());

        fs::write(path.join(MARKER), OWNER).unwrap();
        let result_image = path.join("capture.png-result.jpg");
        let result_text = path.join("capture.png-result.txt");
        fs::write(&result_image, []).unwrap();
        fs::write(&result_text, []).unwrap();
        fs::write(path.join("unknown"), []).unwrap();
        assert!(remove_ocr(&path, OcrDirectory::Capture, false).is_err());
        assert!(path.join("capture.png").is_file());
        assert!(path.join("unknown").is_file());
        assert!(result_image.is_file());
        assert!(result_text.is_file());
        fs::remove_file(path.join("unknown")).unwrap();

        cleanup_result(remove_ocr(&path, OcrDirectory::Capture, false).map(|_| ()));
        assert!(!path.exists());
    }

    #[test]
    fn cache_skips_active_directories_then_validates_nested_model_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ocr-cache-stage");
        let models = path.join("models");
        fs::create_dir_all(&models).unwrap();
        let lock = ManagedOcr::create(&path).unwrap();
        fs::write(path.join("RapidOcrOnnx.exe"), []).unwrap();
        fs::write(models.join(MODELS[0]), []).unwrap();

        assert!(!remove_ocr(&path, OcrDirectory::Cache, false).unwrap());
        assert!(path.join("RapidOcrOnnx.exe").is_file());
        drop(lock);

        fs::write(models.join("unknown"), []).unwrap();
        assert!(remove_ocr(&path, OcrDirectory::Cache, false).is_err());
        assert!(models.join(MODELS[0]).is_file());
        assert!(path.join("RapidOcrOnnx.exe").is_file());
        fs::remove_file(models.join("unknown")).unwrap();

        assert!(remove_ocr(&path, OcrDirectory::Cache, false).unwrap());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cache_preserves_symlinked_model_directory() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ocr-cache-stage");
        fs::create_dir(&path).unwrap();
        drop(ManagedOcr::create(&path).unwrap());
        let foreign = root.path().join("foreign");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join(MODELS[0]), []).unwrap();
        std::os::unix::fs::symlink(&foreign, path.join("models")).unwrap();

        assert!(remove_ocr(&path, OcrDirectory::Cache, false).is_err());
        assert!(path.join("models").is_symlink());
        assert!(foreign.join(MODELS[0]).is_file());
    }
}
