#[cfg(feature = "bundled-ocr")]
mod bundle;
#[cfg(feature = "bundled-ocr")]
mod restricted;

use crate::core::{
    fs_safe::{cleanup_result, path_error, remove_ocr, Directory, ManagedOcr, OcrDirectory},
    win::*,
};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::{mpsc, Mutex},
};
mod copy_selection;
mod preview;
mod result_window;
use crate::ocr_prepare::{retry, MODELS};

static ENGINE: Mutex<bool> = Mutex::new(false);
pub(crate) fn busy() -> bool {
    ENGINE.try_lock().map_or(true, |engine| *engine) || unsafe { result_window::has_copying() }
}

pub(crate) fn editing() -> bool {
    unsafe { result_window::has_editing() }
}

pub(crate) unsafe fn handle_dialog_message(msg: &MSG) -> bool {
    result_window::handle_dialog_message(msg)
}

pub(crate) unsafe fn close_all() {
    result_window::close_all();
}

struct EngineUse;
impl EngineUse {
    fn begin() -> Result<Self> {
        let mut engine = ENGINE.lock().map_err(|_| "无法访问识字组件。")?;
        if *engine {
            return Err("识字正在运行，请稍后重试。".into());
        }
        *engine = true;
        Ok(Self)
    }
}
impl Drop for EngineUse {
    fn drop(&mut self) {
        *ENGINE.lock().unwrap() = false;
    }
}

pub struct Status {
    pub path: PathBuf,
    pub bytes: u64,
    pub cached: bool,
}

#[cfg(not(feature = "bundled-ocr"))]
fn sidecar_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|err| format!("无法定位灵键程序：{err}"))?;
    Ok(exe.parent().ok_or("找不到程序目录。")?.join("ocr"))
}

fn directory_size(path: &Path, models: bool) -> Result<u64> {
    let Some(_dir) =
        Directory::open(path).map_err(|err| path_error("无法检查 OCR 目录", path, err))?
    else {
        return Ok(0);
    };
    let mut bytes = 0;
    for entry in fs::read_dir(path).map_err(|err| path_error("无法读取 OCR 目录", path, err))?
    {
        let entry = entry.map_err(|err| path_error("无法读取 OCR 目录项", path, err))?;
        if crate::ocr_prepare::regular_file(&entry.path())
            .map_err(|err| path_error("无法读取 OCR 文件", &entry.path(), err))?
        {
            bytes += entry
                .metadata()
                .map_err(|err| path_error("无法读取 OCR 文件大小", &entry.path(), err))?
                .len();
        }
    }
    if models {
        bytes += directory_size(&path.join("models"), false)?;
    }
    Ok(bytes)
}

pub fn status() -> Result<Status> {
    #[cfg(feature = "bundled-ocr")]
    let (path, cached) = match bundle::sidecar()? {
        Some(path) => (path, false),
        None => (bundle::current()?, true),
    };
    #[cfg(not(feature = "bundled-ocr"))]
    let (path, cached) = (sidecar_path()?, false);
    let _root = if cached {
        let directory = path.parent().unwrap();
        Directory::open(directory)
            .map_err(|err| path_error("无法检查缓存根目录", directory, err))?
    } else {
        None
    };
    let bytes = if cached && _root.is_none() {
        0
    } else {
        directory_size(&path, true)?
    };
    Ok(Status {
        path,
        bytes,
        cached,
    })
}

pub fn clear_cache() -> Result<()> {
    let _use = EngineUse::begin()?;
    #[cfg(feature = "bundled-ocr")]
    {
        bundle::clear()
    }
    #[cfg(not(feature = "bundled-ocr"))]
    Err("当前版本使用程序旁置 OCR 组件。".into())
}

fn work_root(elevated: bool) -> Result<PathBuf> {
    #[cfg(feature = "bundled-ocr")]
    if elevated {
        return bundle::protected_root();
    }
    if elevated {
        return Err("管理员模式仅支持内置 OCR 组件。".into());
    }
    Ok(std::env::temp_dir().join("KeyMint-OCR-Work"))
}

pub fn cleanup() {
    let result = (|| {
        let elevated = unsafe { crate::app::security::elevated()? };
        if elevated && !cfg!(feature = "bundled-ocr") {
            return Ok(());
        }
        let root = work_root(elevated)?;
        let Some(_root) = Directory::open(&root)
            .map_err(|e| path_error("无法核验 OCR 工作根目录", &root, e))? else {
            return Ok(());
        };
        for entry in fs::read_dir(&root).map_err(|e| path_error("无法枚举 OCR 工作根目录", &root, e))? {
            let entry = entry.map_err(|e| path_error("无法读取 OCR 工作目录项", &root, e))?;
            if entry.file_name().to_string_lossy().starts_with("capture-") {
                let path = entry.path();
                cleanup_result(remove_ocr(&path, OcrDirectory::Capture, elevated).map(|_| ()));
            }
        }
        Ok(())
    })();
    cleanup_result(result);
    #[cfg(feature = "bundled-ocr")]
    bundle::cleanup();
}

struct CaptureWorkspace {
    path: PathBuf,
    active: Option<ManagedOcr>,
    elevated: bool,
}

impl Drop for CaptureWorkspace {
    fn drop(&mut self) {
        cleanup_result(self.active.take().unwrap().remove(&self.path, OcrDirectory::Capture, self.elevated));
    }
}

fn recognize(engine: &Path, image: Vec<u8>, long: bool) -> Result<String> {
    let elevated = unsafe { crate::app::security::elevated()? };
    if elevated && !cfg!(feature = "bundled-ocr") {
        return Err("管理员模式仅支持内置 OCR 组件。".into());
    }
    let root = work_root(elevated)?;
    if !elevated {
        fs::create_dir_all(&root).map_err(|e| path_error("无法创建 OCR 工作根目录", &root, e))?;
    }
    let _root = Directory::open(&root)
        .and_then(|dir| dir.ok_or_else(|| std::io::ErrorKind::NotFound.into()))
        .map_err(|e| path_error("无法检查 OCR 工作根目录", &root, e))?;
    let directory = if elevated {
        crate::app::security::capture_dir(&root)?
    } else {
        tempfile::Builder::new().prefix("capture-").tempdir_in(&root)
            .map_err(|e| path_error("无法创建 OCR 工作目录", &root, e))?.keep()
    };
    let work = CaptureWorkspace {
        active: Some(ManagedOcr::create(&directory)?),
        path: directory,
        elevated,
    };
    let work_dir = &work.path;
    if elevated {
        crate::app::security::create_capture_outputs(work_dir)?;
    }
    // The OCR CLI uses narrow paths. A private working directory lets all arguments
    // stay ASCII even if the Windows username or installation path is Unicode.
    for model in MODELS {
        let source = engine.join("models").join(model);
        let dest = work_dir.join(model);
        if elevated || fs::hard_link(&source, &dest).is_err() {
            fs::copy(source, dest).map_err(|e| format!("无法读取识字模型 {model}：{e}"))?;
        }
    }
    let executable = engine.join("RapidOcrOnnx.exe");
    if long {
        recognize_strips(&executable, work_dir, &image)
    } else {
        fs::write(work_dir.join("capture.png"), image).map_err(|e| e.to_string())?;
        recognize_file(&executable, work_dir)
    }
}

fn recognize_file(executable: &Path, work_dir: &Path) -> Result<String> {
    let args = [
            "--models",
            ".",
            "--det",
            MODELS[0],
            "--rec",
            MODELS[1],
            "--cls",
            MODELS[2],
            "--keys",
            MODELS[3],
            "--image",
            "./capture.png",
            "--numThread",
            "2",
            "--doAngle",
            "0",
            "--maxSideLen",
            "1280",
            "--GPU",
            "-1",
    ];
    #[cfg(feature = "bundled-ocr")]
    if unsafe { crate::app::security::elevated()? } {
        let (exit, log) = restricted::run(executable, work_dir, &args)?;
        if exit != 0 {
            return Err(format!("识字引擎退出（{exit}）。{}", String::from_utf8_lossy(&log).trim()));
        }
        return recognized_text(&log);
    }
    let mut command = Command::new(executable);
    command.current_dir(work_dir)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .creation_flags(0x08000000).args(args);
    let child = retry(&[150, 150], |_| command.spawn()).map_err(|e| {
        path_error(
            &format!("无法启动识字引擎（工作目录「{}」）", work_dir.display()),
            executable,
            e,
        )
    })?;
    let output = child
        .wait_with_output()
        .map_err(|e| path_error("无法读取识字引擎输出", executable, e))?;
    if !output.status.success() {
        return Err(format!(
            "识字引擎退出（{}）。{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    recognized_text(&output.stdout)
}

fn recognized_text(output: &[u8]) -> Result<String> {
    let log = String::from_utf8_lossy(output);
    let text = log
        .rsplit_once("FullDetectTime(")
        .and_then(|(_, tail)| tail.split_once('\n'))
        .map(|(_, text)| text.trim().to_owned())
        .ok_or("识字引擎未返回结果。")?;
    Ok(text)
}

fn recognize_strips(executable: &Path, work_dir: &Path, image: &[u8]) -> Result<String> {
    const HEIGHT: usize = 1280;
    const OVERLAP: usize = 80;
    let mut reader = png::Decoder::new(image)
        .read_info()
        .map_err(|e| e.to_string())?;
    let info = reader.info();
    let (width, height) = (info.width, info.height as usize);
    let stride = width as usize * 3;
    let path = work_dir.join("capture.png");
    if height <= HEIGHT {
        fs::write(path, image).map_err(|e| e.to_string())?;
        return recognize_file(executable, work_dir);
    }
    // 引擎会缩小长边，按行解码分段可保留长图中的文字像素。
    let mut pixels = Vec::with_capacity(stride * HEIGHT);
    let mut lines: Vec<String> = Vec::new();
    let mut y = 0;
    while y < height {
        while y < height && pixels.len() < stride * HEIGHT {
            let row = reader
                .next_row()
                .map_err(|e| e.to_string())?
                .ok_or("长截图行数据不完整。")?;
            pixels.extend_from_slice(row.data());
            y += 1;
        }
        let file = fs::File::create(&path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(
            std::io::BufWriter::new(file),
            width,
            (pixels.len() / stride) as u32,
        );
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer
            .write_image_data(&pixels)
            .map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
        let text = recognize_file(executable, work_dir)?;
        let next = text.lines().collect::<Vec<_>>();
        let repeated = (1..=8.min(next.len()).min(lines.len()))
            .rev()
            .find(|&n| {
                lines[lines.len() - n..]
                    .iter()
                    .map(|s| s.trim())
                    .eq(next[..n].iter().map(|s| s.trim()))
            })
            .unwrap_or(0);
        lines.extend(next[repeated..].iter().map(|line| (*line).to_owned()));
        if y < height {
            pixels.copy_within(stride * (HEIGHT - OVERLAP).., 0);
            pixels.truncate(stride * OVERLAP);
        }
    }
    Ok(lines.join("\n"))
}

type Reply = Result<String>;
#[cfg(not(feature = "bundled-ocr"))]
fn recognize_image(png: Vec<u8>, long: bool) -> Result<String> {
    let engine = sidecar_path()?;
    if !engine.join("RapidOcrOnnx.exe").is_file() {
        return Err("找不到 OCR 组件。请解压整个压缩包，并保留 EXE 旁的 ocr 文件夹。".into());
    }
    recognize(&engine, png, long)
}

#[cfg(feature = "bundled-ocr")]
fn recognize_image(png: Vec<u8>, long: bool) -> Result<String> {
    bundle::with_engine(|engine| recognize(engine, png, long))
}

pub unsafe fn show(hwnd: HWND, monitor: HMONITOR, png: Vec<u8>) -> Result<()> {
    show_image(hwnd, monitor, png, false)
}

// 接收截图工具生成的非交错 RGB PNG。
pub(crate) unsafe fn show_long(hwnd: HWND, png: Vec<u8>) -> Result<()> {
    show_image(hwnd, null_mut(), png, true)
}

unsafe fn show_image(hwnd: HWND, monitor: HMONITOR, png: Vec<u8>, long: bool) -> Result<()> {
    let preview = preview::Preview::from_png(&png)?;
    let engine = EngineUse::begin()?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let reply = recognize_image(png, long);
            drop(engine);
            let _ = tx.send(reply);
        })
        .map_err(|e| e.to_string())?;
    result_window::show(hwnd, monitor, preview, rx)
}
