//! 平面离线包清单、校验和原子发布。
//! 作者：yangyang

use super::{Cancel, Result};
use crate::{
    core::fs_safe::{ActivityLock, Directory},
    ocr_prepare::{regular_file, retry},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MANIFEST: &str = "manifest.json";
const MARKER: &str = ".keymint-translate";
const OWNER: &[u8] = b"KeyMint en-zh package v1\n";
const ACTIVE: &str = "active.json";
const ROOT_MARKER: &str = ".keymint-translate-store";
const ROOT_OWNER: &[u8] = b"KeyMint en-zh store v1\n";
const LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const MANIFEST_LIMIT: u64 = 64 * 1024;
const RETRY: &[u64] = &[100, 200, 300];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSpec {
    name: String,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    schema: u32,
    pub version: String,
    helper: FileSpec,
    models: Vec<FileSpec>,
}

impl Manifest {
    pub(super) fn helper(&self) -> &str {
        &self.helper.name
    }

    fn files(&self) -> impl Iterator<Item = &FileSpec> {
        std::iter::once(&self.helper).chain(&self.models)
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|e| format!("离线包 manifest.json 无效：{e}"))?;
        if manifest.schema != 1
            || manifest.version.is_empty()
            || manifest.version.len() > 64
            || !manifest
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
            || manifest.models.is_empty()
            || manifest.models.len() > 255
            || !manifest.helper().to_ascii_lowercase().ends_with(".exe")
        {
            return Err("离线包协议、版本、helper 或模型列表无效。".into());
        }
        let mut names = HashSet::from([MANIFEST.to_owned(), MARKER.to_owned()]);
        for file in manifest.files() {
            if !safe_name(&file.name)
                || !names.insert(file.name.to_ascii_lowercase())
                || file.sha256.len() != 64
                || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(format!(
                    "离线包文件名、重复项或 SHA-256 无效：{}",
                    file.name
                ));
            }
        }
        Ok(manifest)
    }
}

fn safe_name(name: &str) -> bool {
    if name.len() > 120
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || name.ends_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|tail| tail.len() == 1 && tail.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn io_err(e: io::Error) -> String {
    format!("离线包文件操作失败：{e}")
}

fn file(path: &Path) -> Result<File> {
    if !regular_file(path).map_err(io_err)? {
        return Err(format!("离线包文件缺失或不是普通文件：{}", path.display()));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;
    let opened = retry(RETRY, |_| options.open(path)).map_err(io_err)?;
    let info = opened.metadata().map_err(io_err)?;
    if !info.is_file() {
        return Err("离线包文件不是普通文件。".into());
    }
    #[cfg(windows)]
    if info.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err("离线包文件是重解析点。".into());
    }
    Ok(opened)
}

fn small(mut source: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(io_err)?;
    if bytes.len() as u64 > limit {
        return Err("离线包元数据超过大小上限。".into());
    }
    Ok(bytes)
}

fn verify(
    path: &Path,
    spec: &FileSpec,
    mut source: impl Read,
    target: &mut impl Write,
    remaining: &mut u64,
    cancel: &Cancel,
) -> Result<()> {
    let mut sha = Sha256::new();
    let mut block = [0u8; 64 * 1024];
    loop {
        cancel.check()?;
        let len = source.read(&mut block).map_err(io_err)?;
        if len == 0 {
            break;
        }
        *remaining = remaining
            .checked_sub(len as u64)
            .ok_or("离线包超过大小上限。")?;
        sha.update(&block[..len]);
        target.write_all(&block[..len]).map_err(io_err)?;
    }
    if !format!("{:x}", sha.finalize()).eq_ignore_ascii_case(&spec.sha256) {
        return Err(format!("离线包 SHA-256 不匹配：{}", path.display()));
    }
    Ok(())
}

fn list_matches(names: &[String], manifest: &Manifest, managed: bool, partial: bool) -> Result<()> {
    let mut expected: HashSet<&str> = manifest.files().map(|spec| spec.name.as_str()).collect();
    expected.insert(MANIFEST);
    if managed {
        expected.insert(MARKER);
    }
    if names.iter().any(|name| !expected.remove(name.as_str()))
        || (!partial && !expected.is_empty())
    {
        return Err("离线包包含未知、重复或缺失的目录项。".into());
    }
    Ok(())
}

fn dir_names(path: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for item in fs::read_dir(path).map_err(io_err)? {
        let item = item.map_err(io_err)?;
        if !regular_file(&item.path()).map_err(io_err)? {
            return Err(format!(
                "保留包含非普通文件的目录：{}",
                item.path().display()
            ));
        }
        names.push(
            item.file_name()
                .into_string()
                .map_err(|_| "离线包文件名不是 UTF-8。")?,
        );
        if names.len() > 258 {
            return Err("离线包文件数量超过上限。".into());
        }
    }
    Ok(names)
}

enum Source {
    Folder(PathBuf, Directory),
    Zip(Box<zip::ZipArchive<File>>),
}

impl Source {
    fn open(path: &Path) -> Result<Self> {
        if regular_file(path).map_err(io_err)? {
            let source = file(path)?;
            if source.metadata().map_err(io_err)?.len() > LIMIT {
                return Err("离线 ZIP 超过大小上限。".into());
            }
            let archive =
                zip::ZipArchive::new(source).map_err(|e| format!("离线 ZIP 无效：{e}"))?;
            if archive.len() > 257 {
                return Err("离线 ZIP 文件数量超过上限。".into());
            }
            return Ok(Self::Zip(Box::new(archive)));
        }
        let guard = Directory::open(path)
            .map_err(io_err)?
            .ok_or("离线包目录不存在。")?;
        Ok(Self::Folder(path.into(), guard))
    }

    fn names(&mut self) -> Result<Vec<String>> {
        match self {
            Self::Folder(path, _guard) => dir_names(path),
            Self::Zip(zip) => {
                let mut names = Vec::new();
                let mut size = 0u64;
                for index in 0..zip.len() {
                    let entry = zip.by_index(index).map_err(|e| e.to_string())?;
                    if !entry.is_file() || entry.is_symlink() || !safe_name(entry.name()) {
                        return Err("离线 ZIP 只允许清单列出的平面普通文件。".into());
                    }
                    size = size
                        .checked_add(entry.size())
                        .filter(|&n| n <= LIMIT)
                        .ok_or("离线 ZIP 解包后超过大小上限。")?;
                    names.push(entry.name().to_owned());
                }
                Ok(names)
            }
        }
    }

    fn read(&mut self, name: &str) -> Result<Box<dyn Read + '_>> {
        match self {
            Self::Folder(path, _guard) => Ok(Box::new(file(&path.join(name))?)),
            Self::Zip(zip) => zip
                .by_name(name)
                .map(|entry| Box::new(entry) as Box<dyn Read>)
                .map_err(|_| format!("离线 ZIP 缺少文件：{name}")),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Index {
    active: Option<String>,
    retiring: Option<String>,
}

struct Store {
    root: PathBuf,
    _directory: Directory,
    _lock: ActivityLock,
}

impl Store {
    fn open(root: &Path) -> Result<Self> {
        let directory = store_directory(root)?;
        let lock = ActivityLock::open(&root.join(".lock"), true)
            .map_err(io_err)?
            .ok_or("离线包正在使用，请稍后重试。")?;
        Ok(Self {
            root: root.to_owned(),
            _directory: directory,
            _lock: lock,
        })
    }

    fn index(&self) -> Result<Index> {
        let pointer = self.root.join(ACTIVE);
        match fs::symlink_metadata(&pointer) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(err) => return Err(io_err(err)),
            Ok(_) => (),
        }
        let bytes = small(file(&pointer)?, 512)?;
        let index: Index = serde_json::from_slice(&bytes).map_err(|_| "离线包索引损坏。")?;
        if index.active.is_some() && index.active == index.retiring
            || [&index.active, &index.retiring]
                .into_iter()
                .flatten()
                .any(|name| !safe_name(name) || !name.starts_with("pkg-"))
        {
            return Err("离线包索引损坏。".into());
        }
        Ok(index)
    }

    fn active(&self) -> Result<Option<PathBuf>> {
        Ok(self.index()?.active.map(|name| self.root.join(name)))
    }

    fn publish(&self, index: &Index) -> Result<()> {
        let bytes = serde_json::to_vec(index).map_err(|e| e.to_string())?;
        let mut pending = tempfile::NamedTempFile::new_in(&self.root).map_err(io_err)?;
        pending.write_all(&bytes).map_err(io_err)?;
        pending.as_file().sync_all().map_err(io_err)?;
        retry(RETRY, |_| {
            fs::rename(pending.path(), self.root.join(ACTIVE))
        })
        .map_err(io_err)
    }

    fn reclaim(&self, index: &mut Index) -> Result<()> {
        if let Some(name) = &index.retiring {
            erase(&self.root.join(name))?;
            index.retiring = None;
            self.publish(index)?;
        }
        Ok(())
    }
}

fn store_directory(root: &Path) -> Result<Directory> {
    let parent = root.parent().ok_or("离线包路径没有父目录。")?;
    fs::create_dir_all(parent).map_err(io_err)?;
    match fs::create_dir(root) {
        Ok(()) => write_new(&root.join(ROOT_MARKER), ROOT_OWNER)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(io_err(error)),
    }
    let directory = Directory::open(root)
        .map_err(io_err)?
        .ok_or("离线包目录不存在。")?;
    if small(file(&root.join(ROOT_MARKER))?, ROOT_OWNER.len() as u64)? != ROOT_OWNER {
        return Err("保留归属未核实的离线包存储目录。".into());
    }
    Ok(directory)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = create_asset(path)?;
    file.write_all(bytes).map_err(io_err)?;
    file.sync_all().map_err(io_err)
}

fn create_asset(path: &Path) -> Result<File> {
    retry(RETRY, |_| {
        OpenOptions::new().write(true).create_new(true).open(path)
    })
    .map_err(io_err)
}

fn managed(path: &Path, partial: bool) -> Result<(Directory, Manifest)> {
    let directory = Directory::open(path)
        .map_err(io_err)?
        .ok_or("托管离线包目录缺失。")?;
    let owned = small(
        file(&path.join(MARKER))?,
        MANIFEST_LIMIT + OWNER.len() as u64,
    )?;
    let contents = owned
        .strip_prefix(OWNER)
        .ok_or("保留归属未核实的离线包目录。")?;
    let manifest = Manifest::parse(contents)?;
    list_matches(&dir_names(path)?, &manifest, true, partial)?;
    if (!partial || regular_file(&path.join(MANIFEST)).map_err(io_err)?)
        && small(file(&path.join(MANIFEST))?, MANIFEST_LIMIT)? != contents
    {
        return Err("离线包清单与归属记录不一致。".into());
    }
    Ok((directory, manifest))
}

fn erase(path: &Path) -> Result<()> {
    if Directory::open(path).map_err(io_err)?.is_none() {
        return Ok(());
    }
    if dir_names(path)?.is_empty() {
        // A previous retirement may have removed the owner marker just before interruption.
        return retry(RETRY, |_| fs::remove_dir(path)).map_err(io_err);
    }
    let (directory, manifest) = managed(path, true)?;
    for spec in manifest.files() {
        unlink(&path.join(&spec.name))?;
    }
    unlink(&path.join(MANIFEST))?;
    unlink(&path.join(MARKER))?;
    drop(directory);
    retry(RETRY, |_| fs::remove_dir(path)).map_err(io_err)
}

fn unlink(path: &Path) -> Result<()> {
    if regular_file(path).map_err(io_err)? {
        retry(RETRY, |_| fs::remove_file(path)).map_err(io_err)?;
    }
    Ok(())
}

struct Stage {
    path: PathBuf,
    directory: Option<Directory>,
    files: Vec<PathBuf>,
    published: bool,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published {
            for path in &self.files {
                let _ = unlink(path);
            }
            drop(self.directory.take());
            let _ = retry(RETRY, |_| fs::remove_dir(&self.path));
        }
    }
}

impl Stage {
    fn new(root: &Path) -> Result<Self> {
        let temporary = tempfile::Builder::new()
            .prefix("pkg-")
            .tempdir_in(root)
            .map_err(io_err)?;
        let directory = Directory::open(temporary.path())
            .map_err(io_err)?
            .ok_or("无法锁定离线包暂存目录。")?;
        Ok(Self {
            path: temporary.keep(),
            directory: Some(directory),
            files: Vec::new(),
            published: false,
        })
    }

    fn create(&mut self, name: &str) -> Result<(PathBuf, File)> {
        let path = self.path.join(name);
        let file = create_asset(&path)?;
        self.files.push(path.clone());
        Ok((path, file))
    }

    fn write(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let (_, mut file) = self.create(name)?;
        file.write_all(bytes).map_err(io_err)?;
        file.sync_all().map_err(io_err)
    }
}

fn install(root: &Path, source: &Path, cancel: &Cancel) -> Result<()> {
    cancel.check()?;
    let store = Store::open(root)?;
    let mut index = store.index()?;
    store.reclaim(&mut index)?;
    if let Some(name) = &index.active {
        managed(&root.join(name), true)?;
    }
    let mut source = Source::open(source)?;
    let names = source.names()?;
    let bytes = small(source.read(MANIFEST)?, MANIFEST_LIMIT)?;
    let manifest = Manifest::parse(&bytes)?;
    list_matches(&names, &manifest, false, false)?;
    let mut stage = Stage::new(root)?;
    let mut remaining = LIMIT;
    for spec in manifest.files() {
        let (path, mut target) = stage.create(&spec.name)?;
        verify(
            &path,
            spec,
            source.read(&spec.name)?,
            &mut target,
            &mut remaining,
            cancel,
        )?;
        target.sync_all().map_err(io_err)?;
    }
    stage.write(MANIFEST, &bytes)?;
    let mut marker = OWNER.to_vec();
    marker.extend_from_slice(&bytes);
    stage.write(MARKER, &marker)?;
    drop(source);
    cancel.check()?;
    let name = stage
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("离线包目录名无效。")?;
    index.retiring = index.active.replace(name.to_owned());
    store.publish(&index)?;
    stage.published = true;
    store
        .reclaim(&mut index)
        .map_err(|e| format!("新版已安装，旧包待清理：{e}"))
}

fn remove_at(root: &Path) -> Result<()> {
    let store = Store::open(root)?;
    let mut index = store.index()?;
    store.reclaim(&mut index)?;
    if let Some(name) = &index.active {
        managed(&root.join(name), true)?;
        index.retiring = index.active.take();
        store.publish(&index)?;
        store.reclaim(&mut index)?;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) struct Installed {
    pub path: PathBuf,
    pub manifest: Manifest,
    _directory: Directory,
    _files: Vec<File>,
}

#[cfg(windows)]
impl Installed {
    pub fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        [self.path.join(MANIFEST)]
            .into_iter()
            .chain(self.manifest.files().map(|spec| self.path.join(&spec.name)))
    }
}

#[cfg(windows)]
pub(super) fn installed(cancel: &Cancel) -> Result<Installed> {
    let store = Store::open(&root()?)?;
    let path = store
        .active()?
        .ok_or("未安装离线英翻中包，请前往设置 → 翻译下载或导入。")?;
    let (directory, manifest) = managed(&path, false)?;
    let mut remaining = LIMIT;
    let mut files = Vec::new();
    for spec in manifest.files() {
        let path = path.join(&spec.name);
        let mut opened = file(&path)?;
        verify(
            &path,
            spec,
            &mut opened,
            &mut io::sink(),
            &mut remaining,
            cancel,
        )?;
        files.push(opened);
    }
    files.push(file(&path.join(MANIFEST))?);
    Ok(Installed {
        path,
        manifest,
        _directory: directory,
        _files: files,
    })
}

#[cfg(windows)]
fn local_path(path: &Path, fixed_only: bool, include_leaf: bool) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err("离线包需要本机绝对路径。".into());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || parts.next() != Some(Component::RootDir)
        || parts.any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("离线包需要本机绝对路径。".into());
    }
    let drive = path.ancestors().last().ok_or("找不到离线包所在的盘符。")?;
    let drive: Vec<_> = drive.as_os_str().encode_wide().chain(Some(0)).collect();
    match unsafe { GetDriveTypeW(drive.as_ptr()) } {
        3 => (),                    // DRIVE_FIXED
        2 | 5 if !fixed_only => (), // DRIVE_REMOVABLE, DRIVE_CDROM
        _ => return Err("离线包仅支持本机磁盘。".into()),
    }
    let ancestors = path
        .ancestors()
        .skip(usize::from(!include_leaf))
        .collect::<Vec<_>>();
    for parent in ancestors.into_iter().rev() {
        Directory::open(parent).map_err(io_err)?;
    }
    Ok(())
}

#[cfg(windows)]
fn root() -> Result<PathBuf> {
    let base = crate::core::config::directory()?;
    local_path(&base, true, true)?;
    Ok(base.join("translate-en-zh"))
}

#[cfg(windows)]
pub(crate) fn status() -> Result<Option<String>> {
    let root = root()?;
    if Directory::open(&root).map_err(io_err)?.is_none() {
        return Ok(None);
    }
    let store = Store::open(&root)?;
    let index = store.index()?;
    match (index.active, index.retiring) {
        (Some(name), _) => managed(&root.join(name), false).map(|(_, m)| Some(m.version)),
        (None, Some(_)) => Err("离线包待清理，请重试移除。".into()),
        (None, None) => Ok(None),
    }
}

#[cfg(windows)]
pub(crate) fn import(path: &Path, cancel: &Cancel) -> Result<()> {
    local_path(path, false, false)?;
    super::helper::stop()?;
    install(&root()?, path, cancel)
}

#[cfg(windows)]
pub(crate) fn remove() -> Result<()> {
    super::helper::stop()?;
    remove_at(&root()?)
}

const DEFAULT_PACKAGE_URLS: &[&str] = &[
    "https://ghfast.top/https://github.com/Beicheng-yang/KeyMint/releases/latest/download/KeyMint-translate-en-zh.zip",
    "https://gh-proxy.com/https://github.com/Beicheng-yang/KeyMint/releases/latest/download/KeyMint-translate-en-zh.zip",
    "https://ghproxy.net/https://github.com/Beicheng-yang/KeyMint/releases/latest/download/KeyMint-translate-en-zh.zip",
    "https://github.com/Beicheng-yang/KeyMint/releases/latest/download/KeyMint-translate-en-zh.zip",
];

fn download_candidates(custom: &str) -> Result<Vec<url::Url>> {
    use crate::core::config::translate_url;
    let custom = custom.trim();
    if !custom.is_empty() {
        let url = translate_url(custom)?;
        if url.scheme() != "https" {
            return Err("离线包下载地址必须使用 HTTPS。".into());
        }
        return Ok(vec![url]);
    }
    DEFAULT_PACKAGE_URLS
        .iter()
        .map(|raw| translate_url(raw))
        .collect()
}

fn format_download_error(failures: &[(String, String)]) -> String {
    if failures.is_empty() {
        return "离线包下载失败：没有可用的下载源，请检查网络或使用本地导入。".into();
    }
    if failures.len() == 1 {
        let (source, err) = &failures[0];
        return format!(
            "离线包下载失败（{source}）：{err}。请检查网络或系统代理，也可使用「导入 ZIP / 导入目录」。"
        );
    }
    let summary = failures
        .iter()
        .map(|(source, err)| format!("{source}：{err}"))
        .collect::<Vec<_>>()
        .join("；");
    format!(
        "所有离线包下载源均失败（{summary}）。请检查网络或系统代理，也可使用「导入 ZIP / 导入目录」。"
    )
}

#[cfg(windows)]
pub(crate) fn download(
    config: &crate::core::config::TranslateConfig,
    cancel: &Cancel,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<()> {
    use crate::core::config::TranslateMode;
    use std::io::{Seek, SeekFrom};
    if config.mode == TranslateMode::OfflineLocal {
        return Err("离线模式禁止联网下载，请导入本地包。".into());
    }
    let candidates = download_candidates(&config.package_url)?;
    let root = root()?;
    let _directory = store_directory(&root)?;
    let client = super::http::Client::open()?;
    let mut archive = tempfile::NamedTempFile::new_in(&root).map_err(io_err)?;
    let mut failures = Vec::new();
    let mut downloaded = false;
    for url in candidates {
        cancel.check()?;
        let writer = archive.as_file_mut();
        writer.set_len(0).map_err(io_err)?;
        writer.seek(SeekFrom::Start(0)).map_err(io_err)?;
        if !failures.is_empty() {
            progress(0, None);
        }
        match client.transfer(&url, None, true, LIMIT, cancel, |chunk, read, total| {
            writer.write_all(chunk).map_err(io_err)?;
            progress(read, total);
            Ok(())
        }) {
            Ok(()) => {
                downloaded = true;
                break;
            }
            Err(err) => {
                cancel.check()?;
                let host = url.host_str().unwrap_or("未知源").to_owned();
                failures.push((host, err));
            }
        }
    }
    if !downloaded {
        return Err(format_download_error(&failures));
    }
    // Reopen after dropping the exclusive writer handle on Windows.
    let archive = archive.into_temp_path();
    super::helper::stop()?;
    install(&root, &archive, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(path: &Path, version: &str) {
        fs::create_dir(path).unwrap();
        let sha = format!("{:x}", Sha256::digest(b"test"));
        let manifest = serde_json::json!({
            "schema": 1, "version": version,
            "helper": {"name": "helper.exe", "sha256": sha},
            "models": [{"name": "model.bin", "sha256": sha}]
        });
        fs::write(path.join(MANIFEST), manifest.to_string()).unwrap();
        fs::write(path.join("helper.exe"), b"test").unwrap();
        fs::write(path.join("model.bin"), b"test").unwrap();
    }

    #[test]
    fn refuses_traversal_ads_reserved_devices_and_case_collisions() {
        for invalid in [
            "../x", "a/b", "a\\b", "c:x", "CON.bin", "LPT1.txt", ".hidden", "a.",
        ] {
            assert!(!safe_name(invalid));
        }
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        fixture(&input, "1");
        let raw = fs::read_to_string(input.join(MANIFEST))
            .unwrap()
            .replace("model.bin", "HELPER.EXE");
        assert!(Manifest::parse(raw.as_bytes()).is_err());
    }

    #[test]
    fn installs_and_replaces_only_after_verifying_every_digest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("managed");
        let input = dir.path().join("input");
        fixture(&input, "1");
        let cancel = Cancel::default();
        install(&root, &input, &cancel).unwrap();
        let active = || Store::open(&root).unwrap().active().unwrap().unwrap();
        let first = active();
        assert_eq!(managed(&first, false).unwrap().1.version, "1");

        fs::write(input.join("model.bin"), b"tampered").unwrap();
        assert!(install(&root, &input, &cancel)
            .unwrap_err()
            .contains("SHA-256"));
        assert_eq!(active(), first);
        fs::write(input.join("model.bin"), b"test").unwrap();
        install(&root, &input, &cancel).unwrap();
        assert_ne!(active(), first);
        assert!(!first.exists());

        fs::write(active().join("foreign"), b"keep").unwrap();
        assert!(remove_at(&root).is_err());
        assert!(active().join("foreign").exists());
        fs::remove_file(active().join("foreign")).unwrap();
        remove_at(&root).unwrap();
        assert!(Store::open(&root).unwrap().active().unwrap().is_none());
    }

    #[test]
    fn imports_flat_zip_and_preserves_the_active_package_on_cancel_or_unknown_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("managed");
        let input = dir.path().join("input");
        fixture(&input, "1");
        let zip = dir.path().join("bundle.zip");
        let make_zip = |foreign| {
            let mut writer = zip::ZipWriter::new(File::create(&zip).unwrap());
            for name in [MANIFEST, "helper.exe", "model.bin"] {
                writer
                    .start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer
                    .write_all(&fs::read(input.join(name)).unwrap())
                    .unwrap();
            }
            if foreign {
                writer
                    .start_file("../foreign", zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(b"keep").unwrap();
            }
            writer.finish().unwrap();
        };
        make_zip(false);
        install(&root, &zip, &Cancel::default()).unwrap();
        let before = fs::read(root.join(ACTIVE)).unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(install(&root, &zip, &cancel).is_err());
        make_zip(true);
        assert!(install(&root, &zip, &Cancel::default()).is_err());
        assert_eq!(fs::read(root.join(ACTIVE)).unwrap(), before);
        assert!(!dir.path().join("foreign").exists());
    }

    #[test]
    fn retirement_resumes_after_missing_files_without_touching_foreign_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("managed");
        let input = dir.path().join("input");
        fixture(&input, "1");
        install(&root, &input, &Cancel::default()).unwrap();
        let store = Store::open(&root).unwrap();
        let mut index = store.index().unwrap();
        let active = store.active().unwrap().unwrap();
        index.retiring = index.active.take();
        store.publish(&index).unwrap();
        drop(store);
        fs::remove_file(active.join("helper.exe")).unwrap();
        fs::remove_file(active.join(MANIFEST)).unwrap();
        fs::write(active.join("foreign.txt"), "keep").unwrap();
        assert!(remove_at(&root).is_err());
        assert_eq!(
            fs::read_to_string(active.join("foreign.txt")).unwrap(),
            "keep"
        );
        assert!(active.join("model.bin").is_file());
        fs::remove_file(active.join("foreign.txt")).unwrap();
        remove_at(&root).unwrap();
        assert!(!active.exists());
        assert!(Store::open(&root)
            .unwrap()
            .index()
            .unwrap()
            .retiring
            .is_none());
    }

    #[test]
    fn download_candidates_prefer_mirrors_and_respect_custom_url() {
        let defaults = download_candidates("").unwrap();
        assert!(defaults.len() >= 3);
        let hosts: Vec<_> = defaults.iter().filter_map(|u| u.host_str()).collect();
        assert_eq!(hosts[0], "ghfast.top");
        assert_eq!(hosts[1], "gh-proxy.com");
        assert_eq!(hosts[2], "ghproxy.net");
        assert_eq!(*hosts.last().unwrap(), "github.com");

        let custom = download_candidates("  https://example.com/custom.zip  ").unwrap();
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].as_str(), "https://example.com/custom.zip");

        assert!(download_candidates("http://example.com/insecure.zip").is_err());

        let single = format_download_error(&[("example.com".into(), "连接超时".into())]);
        assert!(single.contains("example.com") && single.contains("导入 ZIP"));
        let multi = format_download_error(&[
            ("ghfast.top".into(), "域名解析失败".into()),
            ("github.com".into(), "连接中断".into()),
        ]);
        assert!(multi.contains("ghfast.top") && multi.contains("github.com"));
        assert!(multi.contains("导入 ZIP"));
    }

    #[test]
    fn refuses_to_initialize_a_foreign_store() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        fixture(&input, "1");
        let root = dir.path().join("managed");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("foreign"), "keep").unwrap();
        assert!(install(&root, &input, &Cancel::default()).is_err());
        assert_eq!(fs::read_to_string(root.join("foreign")).unwrap(), "keep");
        assert!(!root.join(ROOT_MARKER).exists());
    }
}
