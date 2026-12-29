use super::{cleanup_result, path_error, Result, MODELS};
use crate::{
    app::security,
    core::fs_safe::{remove_ocr, ActivityLock, Directory, ManagedOcr, OcrDirectory},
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
            .copied()
            .chain(b"keymint-ocr-managed-v1".iter().copied());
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

pub(super) fn protected_root() -> Result<PathBuf> {
    unsafe {
        let root = security::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramData)?
            .join("KeyMint");
        security::secure_dir(&root)?;
        let cache = root.join("ocr");
        security::secure_dir(&cache)?;
        Ok(cache)
    }
}

pub(super) fn current() -> Result<PathBuf> {
    if unsafe { security::elevated()? } {
        return Ok(protected_root()?.join(format!("ocr-cache-{}", fingerprint())));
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

struct Staging {
    path: PathBuf,
    active: Option<ManagedOcr>,
    elevated: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        let result = match self.active.take() {
            Some(active) => active.remove(&self.path, OcrDirectory::Cache, self.elevated),
            None => remove_ocr(&self.path, OcrDirectory::Cache, self.elevated).map(|_| ()),
        };
        cleanup_result(result);
    }
}

fn extract(root: &Path, path: &Path, elevated: bool) -> Result<()> {
    let temporary = tempfile::Builder::new()
        .prefix("ocr-cache-stage-")
        .tempdir_in(root)
        .map_err(|e| path_error("无法创建解包暂存目录", root, e))?
        .keep();
    let mut stage = Staging {
        active: Some(ManagedOcr::create(&temporary)?),
        path: temporary,
        elevated,
    };
    let models = stage.path.join("models");
    fs::create_dir(&models).map_err(|e| path_error("无法创建模型目录", &models, e))?;
    unpack(ENGINE_DATA, &stage.path.join("RapidOcrOnnx.exe"))?;
    for (name, data) in MODELS.into_iter().zip(MODEL_DATA) {
        unpack(data, &models.join(name))?;
    }
    let licenses = stage.path.join("licenses.txt");
    fs::write(&licenses, asset!("licenses.txt"))
        .map_err(|e| path_error("无法写入许可文件", &licenses, e))?;
    let marker = stage.path.join(".ready");
    fs::write(&marker, fingerprint())
        .map_err(|e| path_error("无法写入缓存就绪标记", &marker, e))?;

    // Windows needs all child handles closed for the rename. The cache root lock
    // remains held from staging creation until the published directory is locked.
    drop(stage.active.take());
    retry(&[100, 200, 300], |_| fs::rename(&stage.path, path)).map_err(|e| {
        path_error(
            &format!("无法发布缓存「{}」到", stage.path.display()),
            path,
            e,
        )
    })
}

fn cache_gate(root: &Path) -> io::Result<Option<ActivityLock>> {
    ActivityLock::open(&root.join(".cache-publish.lock"), true)
}

fn prepare(path: &Path) -> Result<ManagedOcr> {
    let root = path.parent().unwrap();
    fs::create_dir_all(root).map_err(|e| path_error("无法创建缓存根目录", root, e))?;
    let _root = Directory::open(root)
        .and_then(|dir| dir.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)))
        .map_err(|e| path_error("无法检查缓存根目录", root, e))?;
    let _gate = retry(&[100, 200, 300, 450, 550], |_| {
        cache_gate(root)?.ok_or_else(|| io::Error::from_raw_os_error(32))
    })
    .map_err(|e| path_error("无法锁定缓存根目录", root, e))?;
    let elevated = unsafe { security::elevated()? };
    if elevated
        && Directory::open(path)
            .map_err(|e| path_error("无法检查识字缓存", path, e))?
            .is_some()
        && !unsafe { security::protected_path(path)? }
    {
        return Err(format!("识字缓存权限不安全：{}", path.display()));
    }
    if !ready(path).map_err(|e| path_error("无法检查缓存", path, e))? {
        if !remove_ocr(path, OcrDirectory::Cache, elevated)? {
            return Err("识字缓存正在使用，请稍后重试。".into());
        }
        extract(root, path, elevated)?;
    }
    let active = ManagedOcr::open(path)?.ok_or("识字缓存正在使用，请稍后重试。")?;
    active.verify_owner(path)?;
    Ok(active)
}

pub(super) fn with_engine<T>(run: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    if let Some(path) = sidecar()? {
        return run(&path);
    }
    let path = current()?;
    let _active = prepare(&path).map_err(|e| format!("无法准备内置识字组件：{e}"))?;
    check_protected(&path)?;
    run(&path)
}

pub(super) fn clear() -> Result<()> {
    let path = current()?;
    let root = path.parent().unwrap();
    let Some(_root) =
        Directory::open(root).map_err(|e| path_error("无法检查缓存根目录", root, e))?
    else {
        return Ok(());
    };
    let _gate = cache_gate(root)
        .map_err(|e| path_error("无法锁定缓存根目录", root, e))?
        .ok_or("识字缓存正在准备，请稍后重试。")?;
    if !remove_ocr(&path, OcrDirectory::Cache, unsafe { security::elevated()? })? {
        return Err("识字缓存正在使用，请稍后重试。".into());
    }
    Ok(())
}

pub(super) fn cleanup() {
    cleanup_result((|| {
        let elevated = unsafe { security::elevated()? };
        let path = current()?;
        let root = path.parent().unwrap();
        let Some(_root) =
            Directory::open(root).map_err(|e| path_error("无法检查缓存根目录", root, e))?
        else {
            return Ok(());
        };
        let Some(_gate) =
            cache_gate(root).map_err(|e| path_error("无法锁定缓存根目录", root, e))?
        else {
            return Ok(());
        };
        let entries = fs::read_dir(root).map_err(|e| path_error("无法枚举缓存根目录", root, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| path_error("无法读取缓存目录项", root, e))?;
            let old = entry.path();
            if old != path
                && entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("ocr-cache-")
            {
                cleanup_result(remove_ocr(&old, OcrDirectory::Cache, elevated).map(|_| ()));
            }
        }
        Ok(())
    })());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "run on Windows under both a normal and an elevated interactive token"]
    fn cold_cache_and_capture_run_with_current_token() {
        let elevated = unsafe { security::elevated().unwrap() };
        let root = if elevated {
            tempfile::tempdir_in(protected_root().unwrap()).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        let mut image = Vec::new();
        {
            let mut png = png::Encoder::new(&mut image, 256, 128);
            png.set_color(png::ColorType::Rgb);
            png.write_header()
                .unwrap()
                .write_image_data(&vec![255; 256 * 128 * 3])
                .unwrap();
        }
        let target = root.path().join("ocr-cache-test");
        let active = prepare(&target).unwrap();
        let result = check_protected(&target)
            .and_then(|()| super::super::recognize(&target, &image, false));
        active.remove(&target, OcrDirectory::Cache, elevated).unwrap();
        assert_eq!(result.unwrap().full_text, "");
        assert!(!target.exists());
    }

    #[test]
    fn publishes_staging_directory_and_reopens_its_activity_lock() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("ocr-cache-test");
        let _gate = cache_gate(root.path()).unwrap().unwrap();
        extract(root.path(), &target, false).unwrap();

        assert!(ready(&target).unwrap());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        let active = ManagedOcr::open(&target).unwrap().unwrap();
        assert!(!remove_ocr(&target, OcrDirectory::Cache, false).unwrap());
        active.remove(&target, OcrDirectory::Cache, false).unwrap();
        assert!(!target.exists());
    }

    #[test]
    fn fails_before_staging_when_an_incomplete_target_cannot_be_removed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("ocr-cache-test");
        let unexpected = target.join("unexpected");
        fs::create_dir_all(&unexpected).unwrap();

        let error = prepare(&target).err().unwrap();
        assert!(error.contains(&target.display().to_string()));
        assert!(unexpected.is_dir());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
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
