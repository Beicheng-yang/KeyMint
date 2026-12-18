use super::{cleanup_result, path_error, remove_engine, Result, MODELS};
use crate::{
    app::security,
    core::fs_safe::Directory,
    ocr_prepare::{complete, regular_file, retry},
};
use flate2::read::GzDecoder;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

macro_rules! asset {
    ($name:literal) => {
        include_bytes!(concat!(env!("LUMASNAP_OCR_BUNDLE"), "/", $name))
    };
}

const ENGINE_DATA: &[u8] = asset!("RapidOcrOnnx.exe.gz");
const MODEL_DATA: [&[u8]; 4] = [
    asset!("ch_PP-OCRv4_det_infer.onnx.gz"),
    asset!("ch_PP-OCRv4_rec_infer.onnx.gz"),
    asset!("ch_ppocr_mobile_v2.0_cls_infer.onnx.gz"),
    asset!("ppocr_keys_v1.txt.gz"),
];
static FINGERPRINT: OnceLock<String> = OnceLock::new();

fn fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn fingerprint() -> &'static str {
    FINGERPRINT.get_or_init(|| {
        let bytes = std::iter::once(ENGINE_DATA)
            .chain(MODEL_DATA)
            .flatten()
            .copied();
        format!("{:016x}", fnv1a(bytes))
    })
}

fn cache_path(base: &Path, fingerprint: &str) -> PathBuf {
    base.join("LumaSnap")
        .join(format!("ocr-cache-{fingerprint}"))
}

fn local_cache() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    cache_path(&base, fingerprint())
}

pub(super) fn current() -> Result<PathBuf> {
    unsafe {
        if security::elevated()? {
            let root = security::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramData)?.join("KeyMint");
            security::secure_dir(&root)?;
            let cache = root.join("ocr");
            security::secure_dir(&cache)?;
            return Ok(cache.join(format!("ocr-cache-{}", fingerprint())));
        }
    }
    Ok(local_cache())
}

fn check_protected(path: &Path) -> Result<()> {
    if unsafe { security::elevated()? } {
        let validate = |path: &Path| {
            if unsafe { security::protected_path(path)? } {
                Ok(())
            } else {
                Err(format!("识字缓存权限不安全：{}", path.display()))
            }
        };
        validate(path)?;
        validate(&path.join("models"))?;
        validate(&path.join("RapidOcrOnnx.exe"))?;
        for model in MODELS {
            validate(&path.join("models").join(model))?;
        }
    }
    Ok(())
}

fn complete_directory(path: &Path) -> io::Result<bool> {
    let Some(_directory) = Directory::open(path)? else {
        return Ok(false);
    };
    let Some(_models) = Directory::open(&path.join("models"))? else {
        return Ok(false);
    };
    complete(path)
}

fn ready(path: &Path) -> io::Result<bool> {
    let Some(_directory) = Directory::open(path)? else {
        return Ok(false);
    };
    let marker = path.join(".ready");
    if !regular_file(&marker)? {
        return Ok(false);
    }
    match fs::read(marker) {
        Ok(mark) if mark == fingerprint().as_bytes() => complete_directory(path),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn sidecar() -> Result<Option<PathBuf>> {
    if unsafe { security::elevated()? } {
        return Ok(None);
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法定位主程序：{e}"))?;
    let path = exe.parent().ok_or("找不到程序目录。")?.join("ocr");
    complete_directory(&path)
        .map(|ready| ready.then_some(path.clone()))
        .map_err(|e| path_error("无法检查旁置识字组件", &path, e))
}

fn unpack(data: &[u8], path: &Path) -> Result<()> {
    let mut file = fs::File::create(path).map_err(|e| path_error("无法创建组件文件", path, e))?;
    io::copy(&mut GzDecoder::new(data), &mut file)
        .map_err(|e| path_error("无法解包组件文件", path, e))?;
    Ok(())
}

struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        cleanup_result(remove_engine(&self.0));
    }
}

fn extract(root: &Path, path: &Path) -> Result<()> {
    let stage = Staging(
        tempfile::Builder::new()
            .prefix("ocr-cache-stage-")
            .tempdir_in(root)
            .map_err(|e| path_error("无法创建解包暂存目录", root, e))?
            .keep(),
    );
    let models = stage.0.join("models");
    fs::create_dir(&models).map_err(|e| path_error("无法创建模型目录", &models, e))?;
    unpack(ENGINE_DATA, &stage.0.join("RapidOcrOnnx.exe"))?;
    for (name, data) in MODELS.into_iter().zip(MODEL_DATA) {
        unpack(data, &models.join(name))?;
    }
    let licenses = stage.0.join("licenses.txt");
    fs::write(&licenses, asset!("licenses.txt"))
        .map_err(|e| path_error("无法写入许可文件", &licenses, e))?;
    let marker = stage.0.join(".ready");
    fs::write(&marker, fingerprint())
        .map_err(|e| path_error("无法写入缓存就绪标记", &marker, e))?;

    // All unpack and marker handles are closed before publishing the directory.
    retry(&[100, 200, 300, 450, 550], |retried| {
        if retried && ready(path)? {
            return Ok(());
        }
        fs::rename(&stage.0, path)
    })
    .map_err(|e| path_error(&format!("无法发布缓存「{}」到", stage.0.display()), path, e))
}

fn prepare(path: &Path) -> Result<()> {
    let root = path.parent().unwrap();
    fs::create_dir_all(root).map_err(|e| path_error("无法创建缓存根目录", root, e))?;
    let _root = Directory::open(root)
        .and_then(|dir| dir.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)))
        .map_err(|e| path_error("无法检查缓存根目录", root, e))?;
    if unsafe { security::elevated()? }
        && Directory::open(path).map_err(|e| path_error("无法检查缓存", path, e))?.is_some()
        && !unsafe { security::protected_path(path)? }
    {
        return Err(format!("识字缓存权限不安全：{}", path.display()));
    }
    if !ready(path).map_err(|e| path_error("无法检查缓存", path, e))? {
        remove_checked(path)?;
        extract(root, path)?;
    }
    Ok(())
}

pub(super) fn with_engine<T>(run: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    if let Some(path) = sidecar()? {
        return run(&path);
    }
    let path = current()?;
    prepare(&path).map_err(|e| format!("无法准备内置识字组件：{e}"))?;
    check_protected(&path)?;
    run(&path)
}

pub(super) fn remove_checked(path: &Path) -> Result<()> {
    if unsafe { security::elevated()? } {
        if Directory::open(path).map_err(|e| path_error("无法检查识字缓存", path, e))?.is_none() {
            return Ok(());
        }
        let validate = |path: &Path| {
            if unsafe { security::protected_path(path)? } {
                Ok(())
            } else {
                Err(format!("无法清理权限不安全的识字缓存：{}", path.display()))
            }
        };
        validate(path)?;
        let models = path.join("models");
        if Directory::open(&models).map_err(|e| path_error("无法检查模型目录", &models, e))?.is_some() {
            validate(&models)?;
        }
    }
    remove_engine(path)
}

pub(super) fn cleanup() {
    // Hold the OCR reservation until the directory scan and cleanup finish.
    let Ok(_engine) = super::EngineUse::begin() else {
        return;
    };
    let elevated = match unsafe { security::elevated() } {
        Ok(elevated) => elevated,
        Err(error) => return cleanup_result(Err(error)),
    };
    match sidecar() {
        Ok(Some(_)) => return,
        Ok(None) => (),
        Err(error) => {
            cleanup_result(Err(error));
            return;
        }
    }
    let path = match current() {
        Ok(path) => path,
        Err(error) => return cleanup_result(Err(error)),
    };
    let root = path.parent().unwrap();
    let _root = match Directory::open(root) {
        Ok(Some(directory)) => directory,
        Ok(None) => return,
        Err(error) => {
            cleanup_result(Err(path_error("无法检查缓存根目录", root, error)));
            return;
        }
    };
    let result = (|| {
        let entries = fs::read_dir(root).map_err(|e| path_error("无法枚举缓存根目录", root, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| path_error("无法读取缓存目录项", root, e))?;
            let old = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if old != path && name.starts_with("ocr-cache-") {
                cleanup_result(remove_checked(&old));
            } else if elevated && name.starts_with("capture-") {
                let directory = entry.file_type()
                    .map_err(|e| path_error("无法检查截图工作目录", &old, e))?;
                if directory.is_dir() {
                    let cleaned = match unsafe { security::protected_path(&old) } {
                        Ok(true) => crate::core::fs_safe::remove_files(&old),
                        Ok(false) => Err(format!("无法清理权限不安全的截图工作目录：{}", old.display())),
                        Err(error) => Err(error),
                    };
                    cleanup_result(cleaned);
                }
            }
        }
        Ok(())
    })();
    cleanup_result(result);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fails_before_staging_when_an_incomplete_target_cannot_be_removed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("ocr-cache-test");
        let unexpected = target.join("unexpected");
        fs::create_dir_all(&unexpected).unwrap();

        let error = prepare(&target).unwrap_err();
        assert!(error.contains("无法删除文件"));
        assert!(error.contains(&unexpected.display().to_string()));
        assert!(unexpected.is_dir());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn stable_hash_and_path() {
        assert_eq!(fnv1a(b"hello".iter().copied()), 0xa430d84680aabd0b);
        assert_eq!(
            cache_path(Path::new("base"), "abc"),
            Path::new("base").join("LumaSnap").join("ocr-cache-abc")
        );
    }
}
