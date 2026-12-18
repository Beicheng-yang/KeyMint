//! 后台 STA 本地应用索引：开始菜单 .lnk、AppsFolder UWP 与注册表 App Paths。
//! 作者：yangyang

use super::pinyin::{self, PinyinKeys};
#[cfg(windows)]
use std::path::{Path, PathBuf};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AppLaunch {
    Path(String),
    Uwp(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppEntry {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub launch: AppLaunch,
    pub icon_key: String,
    pub pinyin: PinyinKeys,
    pub aliases: Vec<String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub struct AppIndex {
    snapshot: Arc<RwLock<Arc<Vec<AppEntry>>>>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl AppIndex {
    pub fn start() -> Self {
        let snapshot = Arc::new(RwLock::new(Arc::new(Vec::new())));
        #[cfg(windows)]
        {
            let target = snapshot.clone();
            if let Err(err) = std::thread::Builder::new()
                .name("keymint-apps".into())
                .spawn(move || unsafe { run_indexer(target) })
            {
                eprintln!("无法启动本地应用索引线程：{err}");
            }
        }
        Self { snapshot }
    }

    pub fn snapshot(&self) -> Arc<Vec<AppEntry>> {
        self.snapshot
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poison| poison.into_inner().clone())
    }
}

pub(crate) fn is_junk_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    lower.is_empty()
        || lower.contains("uninstall")
        || lower.contains("卸载")
        || lower.contains("readme")
        || lower.contains("自述")
        || lower.contains("帮助")
        || lower == "help"
        || lower.starts_with("help ")
        || lower.ends_with(" help")
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn normalize_path(path: &str) -> String {
    path.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_ascii_lowercase()
}

pub(crate) struct RawApp {
    pub dedup_key: String,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub launch: AppLaunch,
    pub icon_key: String,
    pub aliases: Vec<String>,
    pub priority: u8,
}

pub(crate) fn merge_entries(raws: Vec<RawApp>) -> Vec<AppEntry> {
    let mut map: HashMap<String, (u8, AppEntry)> = HashMap::new();
    for raw in raws {
        if raw.title.is_empty() || is_junk_name(&raw.title) {
            continue;
        }
        if let Some((prio, existing)) = map.get_mut(&raw.dedup_key) {
            for alias in raw.aliases.into_iter().chain(std::iter::once(raw.title.clone())) {
                if !alias.is_empty()
                    && alias != existing.title
                    && !existing.aliases.iter().any(|a| a.eq_ignore_ascii_case(&alias))
                {
                    existing.aliases.push(alias);
                }
            }
            // Start Menu .lnk 优先级高于 App Paths，保留参数与工作目录
            if raw.priority > *prio {
                *prio = raw.priority;
                existing.id = raw.id;
                if existing.title != raw.title {
                    let old_title = std::mem::replace(&mut existing.title, raw.title);
                    if !existing.aliases.iter().any(|a| a.eq_ignore_ascii_case(&old_title)) {
                        existing.aliases.push(old_title);
                    }
                }
                existing.subtitle = raw.subtitle;
                existing.launch = raw.launch;
                existing.icon_key = raw.icon_key;
                existing.pinyin = pinyin::encode(&existing.title);
            }
        } else {
            let pinyin_keys = pinyin::encode(&raw.title);
            let mut aliases = Vec::new();
            for alias in raw.aliases {
                if !alias.is_empty()
                    && alias != raw.title
                    && !aliases.iter().any(|a: &String| a.eq_ignore_ascii_case(&alias))
                {
                    aliases.push(alias);
                }
            }
            map.insert(
                raw.dedup_key,
                (
                    raw.priority,
                    AppEntry {
                        id: raw.id,
                        title: raw.title,
                        subtitle: raw.subtitle,
                        launch: raw.launch,
                        icon_key: raw.icon_key,
                        pinyin: pinyin_keys,
                        aliases,
                    },
                ),
            );
        }
    }
    let mut result: Vec<AppEntry> = map.into_values().map(|(_, e)| e).collect();
    result.sort_by(|a, b| a.title.cmp(&b.title));
    result
}

#[cfg(windows)]
pub unsafe fn launch(hwnd: crate::core::win::HWND, target: &AppLaunch) -> crate::core::win::Result<()> {
    match target {
        AppLaunch::Path(path) => {
            if !Path::new(path).exists() {
                return Err(format!("找不到目标程序：{path}"));
            }
            crate::app::system::open(hwnd, path)
        }
        AppLaunch::Uwp(aumid) => {
            crate::app::system::open(hwnd, &format!(r"shell:AppsFolder\{aumid}"))
        }
    }
}

#[cfg(windows)]
unsafe fn run_indexer(snapshot: Arc<RwLock<Arc<Vec<AppEntry>>>>) {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::{
            CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
            FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
            FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        System::{
            Threading::{CreateEventW, ResetEvent, WaitForMultipleObjects},
            IO::OVERLAPPED,
        },
    };

    let _apartment = crate::app::system::Apartment::enter().ok();

    let publish = |snapshot: &Arc<RwLock<Arc<Vec<AppEntry>>>>| {
        let entries = Arc::new(build_snapshot());
        if let Ok(mut guard) = snapshot.write() {
            *guard = entries;
        }
    };

    publish(&snapshot);

    struct DirWatch {
        dir: HANDLE,
        event: HANDLE,
        overlapped: Box<OVERLAPPED>,
        buf: Box<[u8; 4096]>,
    }
    impl Drop for DirWatch {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.event);
                CloseHandle(self.dir);
            }
        }
    }

    let mut watches = Vec::new();
    for dir in start_menu_dirs() {
        let dir_handle = CreateFileW(
            crate::core::win::wide(&dir.to_string_lossy()).as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        );
        if dir_handle == INVALID_HANDLE_VALUE || dir_handle.is_null() {
            continue;
        }
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() {
            CloseHandle(dir_handle);
            continue;
        }
        let mut overlapped: Box<OVERLAPPED> = Box::new(std::mem::zeroed());
        overlapped.hEvent = event;
        let mut buf = Box::new([0u8; 4096]);
        let mut bytes = 0u32;
        let ok = ReadDirectoryChangesW(
            dir_handle,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            1,
            FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_LAST_WRITE,
            &mut bytes,
            &mut *overlapped,
            None,
        );
        if ok != 0 {
            watches.push(DirWatch {
                dir: dir_handle,
                event,
                overlapped,
                buf,
            });
        } else {
            CloseHandle(event);
            CloseHandle(dir_handle);
        }
    }

    let _ = (
        FILE_ACTION_ADDED,
        FILE_ACTION_MODIFIED,
        FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME,
        FILE_ACTION_RENAMED_OLD_NAME,
    );

    if watches.is_empty() {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(300));
            publish(&snapshot);
        }
    }

    loop {
        let events: Vec<HANDLE> = watches.iter().map(|w| w.event).collect();
        let wait = WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, 300_000);
        if wait == WAIT_TIMEOUT {
            publish(&snapshot);
            continue;
        }
        let idx = (wait.wrapping_sub(WAIT_OBJECT_0)) as usize;
        if idx >= watches.len() {
            std::thread::sleep(std::time::Duration::from_secs(30));
            continue;
        }
        // 防抖合并 500ms 内的安装器批量写入
        std::thread::sleep(std::time::Duration::from_millis(500));
        for w in &mut watches {
            ResetEvent(w.event);
            let mut bytes = 0u32;
            let _ = ReadDirectoryChangesW(
                w.dir,
                w.buf.as_mut_ptr().cast(),
                w.buf.len() as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                &mut bytes,
                &mut *w.overlapped,
                None,
            );
        }
        publish(&snapshot);
    }
}

#[cfg(windows)]
fn start_menu_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs");
        if p.is_dir() {
            dirs.push(p);
        }
    }
    let prog_data = std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let common = prog_data.join(r"Microsoft\Windows\Start Menu\Programs");
    if common.is_dir() {
        dirs.push(common);
    }
    dirs
}

#[cfg(windows)]
unsafe fn build_snapshot() -> Vec<AppEntry> {
    let mut raws = Vec::new();
    collect_start_menu(&mut raws);
    collect_uwp(&mut raws);
    collect_app_paths(&mut raws);
    merge_entries(raws)
}

#[cfg(windows)]
unsafe fn collect_start_menu(out: &mut Vec<RawApp>) {
    use windows::{
        core::Interface,
        Win32::{
            Storage::FileSystem::WIN32_FIND_DATAW,
            System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ},
            UI::Shell::{IShellLinkW, ShellLink, SLGP_RAWPATH},
        },
    };

    let mut lnk_files = Vec::new();
    for dir in start_menu_dirs() {
        walk_lnk(&dir, 0, &mut lnk_files);
    }

    let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) else {
        return;
    };
    let Ok(persist) = link.cast::<IPersistFile>() else {
        return;
    };

    for lnk in lnk_files {
        let Some(stem) = lnk.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if is_junk_name(stem) {
            continue;
        }
        let lnk_str = lnk.to_string_lossy().into_owned();
        let lnk_wide = crate::core::win::wide(&lnk_str);
        if persist
            .Load(windows::core::PCWSTR(lnk_wide.as_ptr()), STGM_READ)
            .is_err()
        {
            continue;
        }
        let mut target_buf = [0u16; 1024];
        let mut find_data: WIN32_FIND_DATAW = std::mem::zeroed();
        let target = if link
            .GetPath(&mut target_buf, &mut find_data, SLGP_RAWPATH.0 as u32)
            .is_ok()
        {
            let len = target_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(target_buf.len());
            expand_env(&String::from_utf16_lossy(&target_buf[..len]))
        } else {
            String::new()
        };

        if !target.is_empty() {
            let target_lower = target.to_ascii_lowercase();
            if target_lower.contains("unins") {
                continue;
            }
            if !Path::new(&target).exists() {
                continue;
            }
        }

        let mut desc_buf = [0u16; 260];
        let desc = if link.GetDescription(&mut desc_buf).is_ok() {
            let len = desc_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc_buf.len());
            String::from_utf16_lossy(&desc_buf[..len])
        } else {
            String::new()
        };

        let dedup_key = if !target.is_empty()
            && Path::new(&target)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        {
            format!("path:{}", normalize_path(&target))
        } else {
            format!("lnk:{}", normalize_path(&lnk_str))
        };

        let mut aliases = Vec::new();
        if let Some(target_stem) = Path::new(&target).file_stem().and_then(|s| s.to_str()) {
            aliases.push(target_stem.to_string());
        }
        if !desc.trim().is_empty() && desc.trim() != stem {
            aliases.push(desc.trim().to_string());
        }

        let subtitle = if !target.is_empty() {
            target
        } else {
            lnk_str.clone()
        };

        out.push(RawApp {
            dedup_key,
            id: format!("app:lnk:{}", normalize_path(&lnk_str)),
            title: stem.to_string(),
            subtitle,
            launch: AppLaunch::Path(lnk_str.clone()),
            icon_key: lnk_str,
            aliases,
            priority: 3,
        });
    }
}

#[cfg(windows)]
fn walk_lnk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_lnk(&path, depth + 1, out);
        } else if meta.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
        {
            out.push(path);
        }
    }
}

#[cfg(windows)]
unsafe fn collect_uwp(out: &mut Vec<RawApp>) {
    use windows::{
        core::{GUID, Interface},
        Win32::{
            Foundation::HANDLE,
            System::Com::CoTaskMemFree,
            UI::Shell::{
                FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2,
                PropertiesSystem::PROPERTYKEY, SHGetKnownFolderItem, KF_FLAG_DEFAULT,
                SIGDN_NORMALDISPLAY,
            },
        },
    };

    const BHID_ENUM_ITEMS: GUID = GUID::from_u128(0x94f60519_2850_4924_aa5a_d15e84868039);
    const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };

    let Ok(folder) = SHGetKnownFolderItem::<HANDLE, IShellItem>(
        &FOLDERID_AppsFolder,
        KF_FLAG_DEFAULT,
        HANDLE::default(),
    ) else {
        return;
    };
    let Ok(enumerator) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_ENUM_ITEMS) else {
        return;
    };

    loop {
        let mut item: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0u32;
        if enumerator.Next(&mut item, Some(&mut fetched)).is_err() || fetched == 0 {
            break;
        }
        let Some(shell_item) = item[0].take() else {
            break;
        };
        let Ok(name_pwstr) = shell_item.GetDisplayName(SIGDN_NORMALDISPLAY) else {
            continue;
        };
        let title = name_pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name_pwstr.0.cast()));
        if title.is_empty() || is_junk_name(&title) {
            continue;
        }
        let Ok(item2) = shell_item.cast::<IShellItem2>() else {
            continue;
        };
        let Ok(aumid_pwstr) = item2.GetString(&PKEY_AUMID) else {
            continue;
        };
        let aumid = aumid_pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(aumid_pwstr.0.cast()));
        if aumid.is_empty() {
            continue;
        }
        // 只保留含 '!' 的 Store/UWP AUMID 或标准应用标识，并按 AUMID 去重
        if !aumid.contains('!') {
            continue;
        }
        let key = format!("uwp:{}", aumid.to_ascii_lowercase());
        out.push(RawApp {
            dedup_key: key.clone(),
            id: format!("app:{key}"),
            title,
            subtitle: "Microsoft Store 应用".into(),
            launch: AppLaunch::Uwp(aumid.clone()),
            icon_key: format!("aumid:{aumid}"),
            aliases: Vec::new(),
            priority: 2,
        });
    }
}

#[cfg(windows)]
unsafe fn collect_app_paths(out: &mut Vec<RawApp>) {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_EXPAND_SZ, REG_SZ,
    };

    let subkey = crate::core::win::wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths");
    for (root, wow) in [
        (HKEY_CURRENT_USER, 0),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
    ] {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ | wow, &mut hkey) != 0 {
            continue;
        }
        let mut index = 0u32;
        loop {
            let mut name_buf = [0u16; 260];
            let mut name_len = name_buf.len() as u32;
            let rc = RegEnumKeyExW(
                hkey,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc != 0 {
                break;
            }
            index += 1;
            let key_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let mut app_key: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(
                hkey,
                crate::core::win::wide(&key_name).as_ptr(),
                0,
                KEY_READ | wow,
                &mut app_key,
            ) != 0
            {
                continue;
            }
            let mut kind = 0u32;
            let mut val_buf = [0u16; 1024];
            let mut val_bytes = (val_buf.len() * 2) as u32;
            let ok = RegQueryValueExW(
                app_key,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut kind,
                val_buf.as_mut_ptr().cast(),
                &mut val_bytes,
            ) == 0;
            RegCloseKey(app_key);
            if !ok || !matches!(kind, REG_SZ | REG_EXPAND_SZ) {
                continue;
            }
            let u16_len = (val_bytes as usize / 2).min(val_buf.len());
            let raw = String::from_utf16_lossy(&val_buf[..u16_len])
                .trim_end_matches('\0')
                .trim()
                .trim_matches('"')
                .to_string();
            let exe = expand_env(&raw);
            let p = Path::new(&exe);
            if !exe.is_empty()
                && p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                && p.is_file()
            {
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&key_name)
                    .to_string();
                let cmd_alias = key_name.strip_suffix(".exe").unwrap_or(&key_name).to_string();
                let norm = normalize_path(&exe);
                out.push(RawApp {
                    dedup_key: format!("path:{norm}"),
                    id: format!("app:exe:{norm}"),
                    title: stem,
                    subtitle: exe.clone(),
                    launch: AppLaunch::Path(exe.clone()),
                    icon_key: exe,
                    aliases: vec![key_name, cmd_alias],
                    priority: 1,
                });
            }
        }
        RegCloseKey(hkey);
    }
}

#[cfg(windows)]
unsafe fn expand_env(input: &str) -> String {
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    if !input.contains('%') {
        return input.to_string();
    }
    let src = crate::core::win::wide(input);
    let needed = ExpandEnvironmentStringsW(src.as_ptr(), std::ptr::null_mut(), 0);
    if needed == 0 || needed > 4096 {
        return input.to_string();
    }
    let mut dst = vec![0u16; needed as usize];
    let written = ExpandEnvironmentStringsW(src.as_ptr(), dst.as_mut_ptr(), needed);
    if written == 0 {
        input.to_string()
    } else {
        String::from_utf16_lossy(&dst[..(written as usize).saturating_sub(1)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_by_normalized_path_and_aumid_merging_aliases() {
        let merged = merge_entries(vec![
            RawApp {
                dedup_key: "path:c:\\tools\\code.exe".into(),
                id: "app:exe:c:\\tools\\code.exe".into(),
                title: "Code".into(),
                subtitle: r"C:\Tools\Code.exe".into(),
                launch: AppLaunch::Path(r"C:\Tools\Code.exe".into()),
                icon_key: r"C:\Tools\Code.exe".into(),
                aliases: vec!["code.exe".into()],
                priority: 1,
            },
            RawApp {
                dedup_key: "path:c:\\tools\\code.exe".into(),
                id: "app:lnk:code".into(),
                title: "Visual Studio Code".into(),
                subtitle: r"C:\Tools\Code.exe".into(),
                launch: AppLaunch::Path(r"C:\Start\Visual Studio Code.lnk".into()),
                icon_key: r"C:\Start\Visual Studio Code.lnk".into(),
                aliases: vec!["代码编辑器".into()],
                priority: 3,
            },
            RawApp {
                dedup_key: "uwp:microsoft.windowscalculator_8wekyb3d8bbwe!app".into(),
                id: "app:uwp:calc".into(),
                title: "计算器".into(),
                subtitle: "Microsoft Store 应用".into(),
                launch: AppLaunch::Uwp("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()),
                icon_key: "aumid:Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
                aliases: vec![],
                priority: 2,
            },
            RawApp {
                dedup_key: "lnk:uninstall".into(),
                id: "app:lnk:uninstall".into(),
                title: "卸载 Visual Studio Code".into(),
                subtitle: "".into(),
                launch: AppLaunch::Path("".into()),
                icon_key: "".into(),
                aliases: vec![],
                priority: 3,
            },
        ]);
        assert_eq!(merged.len(), 2);
        let vscode = merged.iter().find(|e| e.title == "Visual Studio Code").unwrap();
        assert_eq!(vscode.launch, AppLaunch::Path(r"C:\Start\Visual Studio Code.lnk".into()));
        assert!(vscode.aliases.contains(&"Code".to_string()));
        assert!(vscode.aliases.contains(&"code.exe".to_string()));
    }
}
