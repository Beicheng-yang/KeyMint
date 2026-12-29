use super::{
    binding::{binding_key, default_binding, local_absolute, Binding},
    hotkey::{any_conflict, conflict, Shortcut, DEFAULT, QUICK_CLIP_DEFAULT, RECORD_DEFAULT, SEARCH_DEFAULT},
};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tab {
    Tools,
    Awake,
    Clipboard,
}

impl Tab {
    pub const ALL: [Self; 3] = [Self::Tools, Self::Awake, Self::Clipboard];
    pub fn name(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Awake => "awake",
            Self::Clipboard => "clipboard",
        }
    }
    fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|tab| tab.name() == text)
            .ok_or("无效的托盘分页。".into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectMods {
    None,
    Alt,
    AltShift,
    CtrlAlt,
}

impl DirectMods {
    pub const ALL: [Self; 4] = [Self::None, Self::Alt, Self::AltShift, Self::CtrlAlt];

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Alt => "alt",
            Self::AltShift => "alt_shift",
            Self::CtrlAlt => "ctrl_alt",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|mods| mods.name() == text)
            .ok_or("无效的全局直达引导键。".into())
    }

    pub fn mask(self) -> u32 {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
        match self {
            Self::None => 0,
            Self::Alt => MOD_ALT,
            Self::AltShift => MOD_ALT | MOD_SHIFT,
            Self::CtrlAlt => MOD_CONTROL | MOD_ALT,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordFormat {
    Mp4,
    Gif,
}

impl RecordFormat {
    pub const ALL: [Self; 2] = [Self::Mp4, Self::Gif];
    pub fn name(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Gif => "gif",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4",
            Self::Gif => "GIF",
        }
    }
    pub fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name() == text)
            .ok_or("无效的录屏格式。".into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordQuality {
    Standard,
    Hd,
    Original,
}

impl RecordQuality {
    pub const ALL: [Self; 3] = [Self::Standard, Self::Hd, Self::Original];
    pub fn name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Hd => "hd",
            Self::Original => "original",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "标清",
            Self::Hd => "HD",
            Self::Original => "原画",
        }
    }
    pub fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name() == text)
            .ok_or("无效的录屏画质。".into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordAudio {
    Off,
    System,
    Mic,
    Both,
}

impl RecordAudio {
    pub const ALL: [Self; 4] = [Self::Off, Self::System, Self::Mic, Self::Both];
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::System => "system",
            Self::Mic => "mic",
            Self::Both => "both",
        }
    }
    pub fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name() == text)
            .ok_or("无效的录屏音频来源。".into())
    }
}

pub const RECORD_FPS_MP4: [u32; 3] = [24, 30, 60];
pub const RECORD_FPS_GIF: [u32; 3] = [10, 15, 20];
pub const RECORD_FPS_ALL: [u32; 6] = [10, 15, 20, 24, 30, 60];
pub const RECORD_COUNTDOWNS: [u8; 3] = [0, 3, 5];

pub fn effective_record_fps(format: RecordFormat, fps: u32) -> u32 {
    match format {
        RecordFormat::Mp4 => {
            if RECORD_FPS_MP4.contains(&fps) {
                fps
            } else {
                match fps {
                    10 => 24,
                    15 => 30,
                    20 => 60,
                    _ => 30,
                }
            }
        }
        RecordFormat::Gif => {
            if RECORD_FPS_GIF.contains(&fps) {
                fps
            } else {
                match fps {
                    24 => 10,
                    30 => 15,
                    60 => 20,
                    _ => 15,
                }
            }
        }
    }
}

pub fn record_path(text: &str) -> Result<String> {
    if local_absolute(text) || text == r"%USERPROFILE%\Videos\KeyMint" {
        Ok(text.into())
    } else {
        Err("请输入本地绝对目录。".into())
    }
}

pub fn resolve_record_dir(text: &str) -> Result<PathBuf> {
    if text == r"%USERPROFILE%\Videos\KeyMint" {
        let base = std::env::var_os("USERPROFILE").ok_or("找不到用户主目录。")?;
        Ok(PathBuf::from(base).join("Videos").join("KeyMint"))
    } else {
        Ok(PathBuf::from(text))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasteKey {
    CtrlV,
    ShiftInsert,
    CtrlShiftV,
}

impl PasteKey {
    pub const ALL: [Self; 3] = [Self::CtrlV, Self::ShiftInsert, Self::CtrlShiftV];

    pub const DEFAULTS: [(&'static str, Self); 2] = [
        ("finalshell.exe", Self::ShiftInsert),
        ("xshell.exe", Self::ShiftInsert),
    ];

    #[cfg(windows)]
    pub fn label(self) -> &'static str {
        match self {
            Self::CtrlV => "Ctrl+V",
            Self::ShiftInsert => "Shift+Insert",
            Self::CtrlShiftV => "Ctrl+Shift+V",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::CtrlV => "ctrl_v",
            Self::ShiftInsert => "shift_insert",
            Self::CtrlShiftV => "ctrl_shift_v",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Self::ALL.into_iter().find(|key| key.name() == value)
            .ok_or("无效的粘贴方式。".into())
    }
}

pub fn process_name(value: &str) -> Result<String> {
    let mut name = value.trim().to_lowercase();
    if !name.ends_with(".exe") {
        name.push_str(".exe");
    }
    if name.len() == 4 || name.starts_with('.') || name.chars().any(|ch| {
        ch.is_control() || r#"\/:*?"<>|="#.contains(ch)
    }) {
        return Err("请输入进程文件名，例如 xshell.exe。".into());
    }
    Ok(name)
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Debug)]
pub(crate) enum TranslateMode {
    #[default]
    OnlineFree,
    OnlineCustom,
    OfflineLocal,
}

impl TranslateMode {
    #[cfg(windows)]
    pub const ALL: [Self; 3] = [Self::OnlineFree, Self::OnlineCustom, Self::OfflineLocal];

    fn name(self) -> &'static str {
        match self {
            Self::OnlineFree => "online_free",
            Self::OnlineCustom => "online_custom",
            Self::OfflineLocal => "offline_local",
        }
    }
}

#[derive(Clone, Default, Eq, PartialEq)]
pub(crate) struct TranslateConfig {
    pub mode: TranslateMode,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub package_url: String,
}

pub(crate) fn translate_url(value: &str) -> Result<url::Url> {
    let url = url::Url::parse(value).map_err(|_| "翻译 URL 无效。")?;
    if value.trim() != value || url.host().is_none() || !url.username().is_empty()
        || url.password().is_some() || url.fragment().is_some()
        || !(url.scheme() == "https" || (url.scheme() == "http"
            && match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                Some(url::Host::Domain(host)) => host == "localhost",
                None => false,
            }))
    {
        return Err("翻译 URL 必须使用 HTTPS，本机回环服务可使用 HTTP。".into());
    }
    Ok(url)
}

impl TranslateConfig {
    fn validate(&self) -> Result<()> {
        if !self.base_url.is_empty() && translate_url(&self.base_url)?.query().is_some() {
            return Err("自定义 API 基础地址不能包含查询参数。".into());
        }
        if !self.package_url.is_empty() && translate_url(&self.package_url)?.scheme() != "https" {
            return Err("离线包下载地址必须使用 HTTPS。".into());
        }
        if !self.api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err("API 密钥必须是无空格的 ASCII 字符。".into());
        }
        if self.mode == TranslateMode::OnlineCustom
            && (self.base_url.is_empty() || self.model.trim().is_empty())
        {
            return Err("请填写自定义 API 地址和模型。".into());
        }
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Config {
    pub shortcut: Option<Shortcut>,
    pub search_shortcut: Option<Shortcut>,
    pub launcher_shortcut: Option<Shortcut>,
    pub record_shortcut: Option<Shortcut>,
    pub quick_clip_shortcut: Option<Shortcut>,
    pub direct_mods: DirectMods,
    pub display: bool,
    pub run_as_admin: bool,
    pub launch_everything: bool,
    pub paste_rules: BTreeMap<String, PasteKey>,
    pub tray_tab_mode: Option<Tab>,
    pub tray_last_tab: Tab,
    pub bindings: BTreeMap<char, Binding>,
    pub labels: BTreeMap<char, String>,
    pub clipboard_dir: String,
    pub clipboard_limit_mb: u32,
    pub clipboard_skip_starred: bool,
    pub awake_default_minutes: u64,
    pub record_dir: String,
    pub record_format: RecordFormat,
    pub record_fps: u32,
    pub record_quality: RecordQuality,
    pub record_audio: RecordAudio,
    pub record_countdown: u8,
    pub record_auto_copy: bool,
    pub record_cursor_ripple: bool,
    pub translate: TranslateConfig,
}

#[cfg(windows)]
pub fn directory() -> Result<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("KeyMint"))
        .ok_or("找不到应用数据目录。".into())
}

pub const AWAKE_MINUTES: [u64; 7] = [15, 30, 60, 120, 240, 480, 0];

pub fn capacity(text: &str) -> Result<u32> {
    text.parse::<u32>()
        .ok()
        .filter(|v| (64..=102400).contains(v))
        .ok_or("请输入 64 到 102400 之间的整数 MB。".into())
}

pub fn clipboard_path(text: &str) -> Result<String> {
    if local_absolute(text) || text == r"%LOCALAPPDATA%\KeyMint\clipboard" {
        Ok(text.into())
    } else {
        Err("请输入本地绝对目录。".into())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            shortcut: Some(DEFAULT),
            search_shortcut: Some(SEARCH_DEFAULT),
            launcher_shortcut: None,
            record_shortcut: Some(RECORD_DEFAULT),
            quick_clip_shortcut: Some(QUICK_CLIP_DEFAULT),
            direct_mods: DirectMods::Alt,
            display: false,
            run_as_admin: false,
            launch_everything: true,
            paste_rules: BTreeMap::new(),
            tray_tab_mode: None,
            tray_last_tab: Tab::Tools,
            bindings: BTreeMap::new(),
            labels: BTreeMap::new(),
            clipboard_dir: std::env::var_os("LOCALAPPDATA")
                .map(|dir| {
                    PathBuf::from(dir)
                        .join("KeyMint")
                        .join("clipboard")
                        .to_string_lossy()
                        .into()
                })
                .unwrap_or_else(|| r"%LOCALAPPDATA%\KeyMint\clipboard".into()),
            clipboard_limit_mb: 1024,
            clipboard_skip_starred: true,
            awake_default_minutes: 60,
            record_dir: std::env::var_os("USERPROFILE")
                .map(|dir| {
                    PathBuf::from(dir)
                        .join("Videos")
                        .join("KeyMint")
                        .to_string_lossy()
                        .into()
                })
                .unwrap_or_else(|| r"%USERPROFILE%\Videos\KeyMint".into()),
            record_format: RecordFormat::Mp4,
            record_fps: 30,
            record_quality: RecordQuality::Hd,
            record_audio: RecordAudio::System,
            record_countdown: 3,
            record_auto_copy: true,
            record_cursor_ripple: true,
            translate: TranslateConfig::default(),
        }
    }
}

impl Config {
    pub fn binding(&self, key: char) -> Binding {
        self.bindings
            .get(&key)
            .cloned()
            .unwrap_or_else(|| default_binding(key))
    }

    pub fn paste_key(&self, process: &str) -> PasteKey {
        self.paste_rules.get(process).copied()
            .or_else(|| PasteKey::DEFAULTS.into_iter()
                .find_map(|(name, key)| (process == name).then_some(key)))
            .unwrap_or(PasteKey::CtrlV)
    }

    pub fn builtin_paste_key(name: &str) -> Option<PasteKey> {
        PasteKey::DEFAULTS
            .into_iter()
            .find_map(|(builtin, key)| (builtin == name).then_some(key))
    }

    pub fn set_paste_rule(&mut self, name: &str, key: PasteKey) {
        // 内置进程选回默认键时移除显式覆盖，其余情况（含普通进程 Ctrl+V）都显式落盘。
        if Self::builtin_paste_key(name) == Some(key) {
            self.paste_rules.remove(name);
        } else {
            self.paste_rules.insert(name.to_owned(), key);
        }
    }

    pub fn delete_paste_rule(&mut self, name: &str) {
        // 内置进程删除后必须保留 ctrl_v 覆盖，否则重启会重新回到 Shift+Insert。
        if Self::builtin_paste_key(name).is_some() {
            self.paste_rules.insert(name.to_owned(), PasteKey::CtrlV);
        } else {
            self.paste_rules.remove(name);
        }
    }

    pub fn restore_paste_rule(&mut self, name: &str) {
        self.paste_rules.remove(name);
    }

    pub fn restore_builtin_paste_rules(&mut self) {
        for (name, _) in PasteKey::DEFAULTS {
            self.paste_rules.remove(name);
        }
    }

    pub fn clear_paste_rules(&mut self) {
        self.paste_rules.clear();
    }

    fn default_record_shortcut(&self) -> Option<Shortcut> {
        let existing = [self.shortcut, self.search_shortcut, self.launcher_shortcut];
        (!existing.contains(&Some(RECORD_DEFAULT))).then_some(RECORD_DEFAULT)
    }

    fn default_quick_clip_shortcut(&self) -> Option<Shortcut> {
        let existing = [
            self.shortcut,
            self.search_shortcut,
            self.launcher_shortcut,
            self.record_shortcut,
        ];
        (!existing.contains(&Some(QUICK_CLIP_DEFAULT))).then_some(QUICK_CLIP_DEFAULT)
    }

    fn version(text: &str) -> Option<&str> {
        text.lines().find_map(|line| line.strip_prefix("version="))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut seen = HashSet::new();
        let mut config = Self::default();
        let version = Self::version(text);
        if !matches!(version, Some("1" | "2" | "3" | "4" | "5")) {
            return Err("不支持的配置版本。".into());
        }
        let mut saw_v2_launcher = false;
        for line in text.lines().filter(|line| !line.is_empty()) {
            let (key, value) = line.split_once('=').ok_or("配置行缺少等号。")?;
            if !seen.insert(key) || line.chars().any(char::is_control) {
                return Err(format!("配置项重复或含有控制字符：{key}"));
            }
            let shortcut = || {
                if matches!(version, Some("2" | "3" | "4" | "5")) && value == "none" {
                    Ok(None)
                } else {
                    Shortcut::parse(value).map(Some).ok_or("无效的快捷键。")
                }
            };
            let flag = || {
                value
                    .parse::<bool>()
                    .map_err(|_| format!("无效的布尔选项：{key}"))
            };
            match key {
                "version" => {}
                "run_as_admin" if version == Some("5") => config.run_as_admin = flag()?,
                "launch_everything" if version == Some("5") => config.launch_everything = flag()?,
                "translate_mode" if version == Some("5") => {
                    config.translate.mode = match value {
                        "online_free" => TranslateMode::OnlineFree,
                        "online_custom" => TranslateMode::OnlineCustom,
                        "offline_local" => TranslateMode::OfflineLocal,
                        _ => return Err("无效的翻译模式。".into()),
                    };
                }
                "translate_base_url" if version == Some("5") => config.translate.base_url = value.into(),
                "translate_api_key" if version == Some("5") => config.translate.api_key = value.into(),
                "translate_model" if version == Some("5") => config.translate.model = value.into(),
                "translate_package_url" if version == Some("5") => config.translate.package_url = value.into(),
                _ if version == Some("5") && key.starts_with("paste_rule.") => {
                    let name = process_name(&key["paste_rule.".len()..])?;
                    if config.paste_rules.insert(name, PasteKey::parse(value)?).is_some() {
                        return Err(format!("粘贴规则重复：{key}"));
                    }
                }
                "shortcut" => config.shortcut = shortcut()?,
                "keep_display_on" => config.display = flag()?,
                _ if version == Some("1") => return Err(format!("无效的配置项：{key}")),
                "search_shortcut" if matches!(version, Some("3" | "4" | "5")) => {
                    config.search_shortcut = shortcut()?
                }
                "search_shortcut" => return Err(format!("无效的配置项：{key}")),
                "record_shortcut" if matches!(version, Some("4" | "5")) => config.record_shortcut = shortcut()?,
                "quick_clip_shortcut" if version == Some("5") => config.quick_clip_shortcut = shortcut()?,
                "record_dir" if matches!(version, Some("4" | "5")) => config.record_dir = record_path(value)?,
                "record_format" if matches!(version, Some("4" | "5")) => {
                    config.record_format = RecordFormat::parse(value)?
                }
                "record_fps" if matches!(version, Some("4" | "5")) => {
                    config.record_fps = value
                        .parse()
                        .ok()
                        .filter(|v| RECORD_FPS_ALL.contains(v))
                        .ok_or("无效的录屏帧率。")?
                }
                "record_quality" if matches!(version, Some("4" | "5")) => {
                    config.record_quality = RecordQuality::parse(value)?
                }
                "record_audio" if matches!(version, Some("4" | "5")) => {
                    config.record_audio = RecordAudio::parse(value)?
                }
                "record_countdown" if matches!(version, Some("4" | "5")) => {
                    config.record_countdown = value
                        .parse()
                        .ok()
                        .filter(|v| RECORD_COUNTDOWNS.contains(v))
                        .ok_or("无效的录屏倒计时。")?
                }
                "record_auto_copy" if matches!(version, Some("4" | "5")) => config.record_auto_copy = flag()?,
                "record_cursor_ripple" if matches!(version, Some("4" | "5")) => {
                    config.record_cursor_ripple = flag()?
                }
                "record_shortcut"
                | "record_dir"
                | "record_format"
                | "record_fps"
                | "record_quality"
                | "record_audio"
                | "record_countdown"
                | "record_auto_copy"
                | "record_cursor_ripple" => return Err(format!("无效的配置项：{key}")),
                "launcher_shortcut" => {
                    config.launcher_shortcut = shortcut()?;
                    saw_v2_launcher = true;
                }
                "direct_mods" => config.direct_mods = DirectMods::parse(value)?,
                "tray_tab_mode" => {
                    config.tray_tab_mode = if value == "remember" {
                        None
                    } else {
                        Some(Tab::parse(value)?)
                    }
                }
                "tray_last_tab" => config.tray_last_tab = Tab::parse(value)?,
                "clipboard_dir" => config.clipboard_dir = clipboard_path(value)?,
                "clipboard_limit_mb" => config.clipboard_limit_mb = capacity(value)?,
                "clipboard_skip_starred" => config.clipboard_skip_starred = flag()?,
                "awake_default_minutes" => {
                    config.awake_default_minutes = value
                        .parse()
                        .ok()
                        .filter(|value| AWAKE_MINUTES.contains(value))
                        .ok_or("无效的默认唤醒时长。")?
                }
                _ => {
                    let (kind, code) = key.split_once('.').ok_or("无效的配置项。")?;
                    let code = binding_key(code).ok_or("无效的键位。")?;
                    match kind {
                        "bind" => {
                            config.bindings.insert(code, Binding::parse(value)?);
                        }
                        "label" => {
                            config.labels.insert(code, value.into());
                        }
                        _ => return Err(format!("无效的配置项：{key}")),
                    }
                }
            }
        }
        match version {
            Some("1") => {
                if !seen.contains("shortcut") || !seen.contains("keep_display_on") {
                    return Err("缺少 M1 配置项。".into());
                }
                config.launcher_shortcut = None;
                config.search_shortcut =
                    (!conflict(config.shortcut, Some(SEARCH_DEFAULT))).then_some(SEARCH_DEFAULT);
            }
            Some("2") => {
                // v2 缺省 launcher_shortcut 为 Alt+Space；迁移到 v3 时平滑移交给搜索框热键
                let old_launcher = if saw_v2_launcher {
                    config.launcher_shortcut
                } else {
                    Some(SEARCH_DEFAULT)
                };
                if conflict(config.shortcut, old_launcher) {
                    return Err("截图与键盘面板热键必须不同。".into());
                }
                config.launcher_shortcut =
                    (old_launcher != Some(SEARCH_DEFAULT)).then_some(old_launcher).flatten();
                config.search_shortcut =
                    (!conflict(config.shortcut, Some(SEARCH_DEFAULT))).then_some(SEARCH_DEFAULT);
            }
            _ => {}
        }
        if !seen.contains("record_shortcut") {
            config.record_shortcut = config.default_record_shortcut();
        }
        if !seen.contains("quick_clip_shortcut") {
            config.quick_clip_shortcut = config.default_quick_clip_shortcut();
        }
        if any_conflict(&[
            config.shortcut,
            config.search_shortcut,
            config.launcher_shortcut,
            config.record_shortcut,
            config.quick_clip_shortcut,
        ]) {
            return Err("搜索框、截图、录屏、快速剪辑与键盘面板热键必须两两不同。".into());
        }
        config.translate.validate()?;
        Ok(config)
    }

    #[cfg(windows)]
    pub fn load() -> Result<Self> {
        Self::load_from(directory()?.parent().unwrap())
    }

    fn load_from(base: &Path) -> Result<Self> {
        let path = base.join("KeyMint/config.ini");
        match fs::read_to_string(&path) {
            Ok(text) => {
                let config = Self::parse(&text)
                    .map_err(|err| format!("{}：{err}", path.display()))?;
                if Self::version(&text) != Some("5") {
                    config.save_to(&path)?;
                }
                Ok(config)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let legacy = base.join("LumaSnap/shortcut.txt");
                let mut config = Self::default();
                match fs::read_to_string(&legacy) {
                    Ok(text) => {
                        config.shortcut = Some(
                            Shortcut::parse(&text)
                                .ok_or_else(|| format!("旧快捷键配置无效：{}", legacy.display()))?,
                        )
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(format!("{}：{err}", legacy.display())),
                }
                if conflict(config.shortcut, config.search_shortcut) {
                    config.search_shortcut = None;
                }
                if conflict(config.shortcut, config.launcher_shortcut) {
                    config.launcher_shortcut = None;
                }
                config.record_shortcut = config.default_record_shortcut();
                config.quick_clip_shortcut = config.default_quick_clip_shortcut();
                config.save_to(&path)?;
                Ok(config)
            }
            Err(err) => Err(format!("{}：{err}", path.display())),
        }
    }

    #[cfg(windows)]
    pub fn save(&self) -> Result<()> {
        self.save_to(&directory()?.join("config.ini"))
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        let shortcut = |value: Option<Shortcut>| {
            value.map_or("none".into(), |value| {
                format!("{} {}", value.mods, value.key)
            })
        };
        let mut text = format!(
            "version=5\nrun_as_admin={}\nlaunch_everything={}\nshortcut={}\nsearch_shortcut={}\nlauncher_shortcut={}\nrecord_shortcut={}\nquick_clip_shortcut={}\ndirect_mods={}\nkeep_display_on={}\ntray_tab_mode={}\ntray_last_tab={}\nclipboard_dir={}\nclipboard_limit_mb={}\nclipboard_skip_starred={}\nawake_default_minutes={}\nrecord_dir={}\nrecord_format={}\nrecord_fps={}\nrecord_quality={}\nrecord_audio={}\nrecord_countdown={}\nrecord_auto_copy={}\nrecord_cursor_ripple={}\n",
            self.run_as_admin,
            self.launch_everything,
            shortcut(self.shortcut),
            shortcut(self.search_shortcut),
            shortcut(self.launcher_shortcut),
            shortcut(self.record_shortcut),
            shortcut(self.quick_clip_shortcut),
            self.direct_mods.name(),
            self.display,
            self.tray_tab_mode.map_or("remember", Tab::name),
            self.tray_last_tab.name(),
            self.clipboard_dir,
            self.clipboard_limit_mb,
            self.clipboard_skip_starred,
            self.awake_default_minutes,
            self.record_dir,
            self.record_format.name(),
            self.record_fps,
            self.record_quality.name(),
            self.record_audio.name(),
            self.record_countdown,
            self.record_auto_copy,
            self.record_cursor_ripple,
        );
        for (key, binding) in &self.bindings {
            text.push_str(&format!("bind.{key}={}\n", binding.serialize()));
        }
        if self.translate != TranslateConfig::default() {
            text.push_str(&format!("translate_mode={}\n", self.translate.mode.name()));
            for (key, value) in [
                ("translate_base_url", &self.translate.base_url),
                ("translate_api_key", &self.translate.api_key),
                ("translate_model", &self.translate.model),
                ("translate_package_url", &self.translate.package_url),
            ] {
                if !value.is_empty() {
                    text.push_str(&format!("{key}={value}\n"));
                }
            }
        }
        for (key, label) in &self.labels {
            text.push_str(&format!("label.{key}={label}\n"));
        }
        for (name, key) in &self.paste_rules {
            text.push_str(&format!("paste_rule.{name}={}\n", key.name()));
        }
        if Self::parse(&text)? != *self {
            return Err("配置含有无法保存的字符。".into());
        }
        let write = || -> io::Result<()> {
            let dir = path.parent().unwrap();
            fs::create_dir_all(dir)?;
            match fs::read_to_string(path) {
                Ok(old) => {
                    if let Some(version @ ("1" | "2" | "3" | "4")) = Self::version(&old) {
                        // Keep earlier recovery filenames as well as the v5 migration backup.
                        let names = if version == "4" { vec!["config.v4.bak".into()] }
                            else { vec![format!("config.v{version}.bak"), "config.v4.bak".into()] };
                        for name in names {
                            let mut backup = tempfile::NamedTempFile::new_in(dir)?;
                            backup.write_all(old.as_bytes())?;
                            backup.as_file().sync_all()?;
                            match backup.persist_noclobber(dir.join(name)) {
                                Ok(_) => {}
                                Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {}
                                Err(err) => return Err(err.error),
                            }
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            let mut temp = tempfile::NamedTempFile::new_in(dir)?;
            temp.write_all(text.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist(path)?;
            Ok(())
        };
        write().map_err(|err| format!("{}：{err}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_defaults_and_persists_optional_settings() {
        let default = Config::parse("version=5\n").unwrap();
        assert_eq!(default.translate.mode, TranslateMode::OnlineFree);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint/config.ini");
        let mut config = default;
        config.translate = TranslateConfig {
            mode: TranslateMode::OnlineCustom,
            base_url: "https://api.example.com/v1".into(),
            api_key: "example==".into(),
            model: "test-model".into(),
            package_url: "https://downloads.example.com/en-zh.zip?build=1".into(),
        };
        config.save_to(&path).unwrap();
        let loaded = Config::load_from(dir.path()).unwrap();
        assert!(loaded.translate == config.translate);
        config.translate.mode = TranslateMode::OfflineLocal;
        config.save_to(&path).unwrap();
        assert_eq!(Config::load_from(dir.path()).unwrap().translate.mode, TranslateMode::OfflineLocal);
    }

    #[test]
    fn translation_rejects_incomplete_duplicate_and_unsafe_settings() {
        for value in [
            "translate_mode=auto\n",
            "translate_mode=online_custom\ntranslate_model=model\n",
            "translate_base_url=http://example.com/v1\n",
            "translate_base_url=https://user:pass@example.com/v1\n",
            "translate_base_url=https://example.com/v1?key=secret\n",
            "translate_api_key=two words\n",
            "translate_package_url=http://localhost/pkg.zip\n",
            "translate_mode=offline_local\ntranslate_mode=online_free\n",
        ] {
            assert!(Config::parse(&format!("version=5\n{value}")).is_err(), "{value}");
        }
        assert!(Config::parse("version=5\ntranslate_mode=online_custom\ntranslate_base_url=http://127.0.0.1:1234/v1\ntranslate_model=m\n").is_ok());
    }
    #[test]
    fn paste_rules_allow_explicit_override_and_normalize_names() {
        let mut config = Config::default();
        for (raw, name) in [(" XShell ", "xshell.exe"), ("FinalShell.EXE", "finalshell.exe")] {
            assert_eq!(process_name(raw).unwrap(), name);
            assert_eq!(config.paste_key(name), PasteKey::ShiftInsert);
            config.paste_rules.insert(name.into(), PasteKey::CtrlV);
            assert_eq!(config.paste_key(name), PasteKey::CtrlV);
        }
        for name in ["powershell.exe", "cmd.exe", "windowsterminal.exe"] {
            assert_eq!(config.paste_key(name), PasteKey::CtrlV);
        }
        assert!(process_name(r"C:\Windows\cmd.exe").is_err());
    }

    #[test]
    fn migrates_v4_immediately_and_round_trips_explicit_paste_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint/config.ini");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let old = "version=4\r\nrecord_shortcut=none\r\n";
        fs::write(&path, old).unwrap();
        let mut config = Config::load_from(dir.path()).unwrap();
        assert!(!config.run_as_admin);
        assert!(config.launch_everything);
        assert!(config.paste_rules.is_empty());
        assert!(fs::read_to_string(&path).unwrap().starts_with("version=5\n"));
        config.paste_rules.insert(process_name(" XShell ").unwrap(), PasteKey::CtrlV);
        config.paste_rules.insert("app.exe".into(), PasteKey::CtrlShiftV);
        config.save_to(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("paste_rule.xshell.exe=ctrl_v"));
        assert!(!saved.contains("finalshell.exe"));
        assert!(Config::load_from(dir.path()).unwrap() == config);
        assert_eq!(fs::read_to_string(path.with_file_name("config.v4.bak")).unwrap(), old);
    }

    #[test]
    fn migrates_and_preserves_backup_and_explicit_unbinding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint/config.ini");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let old = "version=1\r\nshortcut=2 66\r\nkeep_display_on=true\r\n";
        fs::write(&path, old).unwrap();
        let mut config = Config::load_from(dir.path()).unwrap();
        assert_eq!(config.shortcut.unwrap().key, 66);
        assert!(config.display);
        assert_eq!(config.search_shortcut, Some(SEARCH_DEFAULT));
        assert_eq!(config.launcher_shortcut, None);
        assert_eq!(config.record_shortcut, Some(RECORD_DEFAULT));
        assert_eq!(config.direct_mods, DirectMods::Alt);
        config.direct_mods = DirectMods::CtrlAlt;
        config.bindings.insert('A', Binding::None);
        config.labels.insert('B', "项目 B = 甲:乙".into());
        config.save_to(&path).unwrap();
        config.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(path.with_file_name("config.v1.bak")).unwrap(),
            old
        );
        let config = Config::load_from(dir.path()).unwrap();
        assert_eq!(config.direct_mods, DirectMods::CtrlAlt);
        assert_eq!(config.binding('A'), Binding::None);
        assert_eq!(config.labels[&'B'], "项目 B = 甲:乙");
    }

    #[test]
    fn direct_mods_parse_defaults_and_rejects_invalid() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};

        assert_eq!(Config::default().direct_mods, DirectMods::Alt);
        // 缺省 direct_mods 的老 v2 配置应无缝默认为 Alt
        assert_eq!(Config::parse("version=2").unwrap().direct_mods, DirectMods::Alt);

        for (raw, expected, mask) in [
            ("none", DirectMods::None, 0),
            ("alt", DirectMods::Alt, MOD_ALT),
            ("alt_shift", DirectMods::AltShift, MOD_ALT | MOD_SHIFT),
            ("ctrl_alt", DirectMods::CtrlAlt, MOD_CONTROL | MOD_ALT),
        ] {
            let parsed = DirectMods::parse(raw).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.name(), raw);
            assert_eq!(parsed.mask(), mask);

            let config = Config {
                direct_mods: expected,
                ..Config::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.ini");
            config.save_to(&path).unwrap();
            let saved = fs::read_to_string(&path).unwrap();
            assert!(saved.contains(&format!("direct_mods={raw}\n")));
            assert_eq!(Config::parse(&saved).unwrap().direct_mods, expected);
        }

        for bad in [
            "version=2\ndirect_mods=win",
            "version=2\ndirect_mods=",
            "version=1\nshortcut=2 66\nkeep_display_on=true\ndirect_mods=alt",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn migrates_v2_to_v3_with_backup_and_conflict_rules() {
        // 1. 默认 Alt+Space 迁给搜索框，键盘面板热键置 None，保留 config.v2.bak 且不覆盖
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint/config.ini");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let v2 = "version=2\nshortcut=6 65\nlauncher_shortcut=1 32\ndirect_mods=alt_shift\nkeep_display_on=false\ntray_tab_mode=remember\ntray_last_tab=tools\nclipboard_dir=%LOCALAPPDATA%\\KeyMint\\clipboard\nclipboard_limit_mb=512\nclipboard_skip_starred=true\nawake_default_minutes=30\nbind.Q=url:https://example.org\nlabel.Q=示例\n";
        fs::write(&path, v2).unwrap();
        let mut config = Config::load_from(dir.path()).unwrap();
        assert_eq!(config.search_shortcut, Some(SEARCH_DEFAULT));
        assert_eq!(config.launcher_shortcut, None);
        assert_eq!(config.record_shortcut, Some(RECORD_DEFAULT));
        assert_eq!(config.direct_mods, DirectMods::AltShift);
        assert_eq!(config.clipboard_limit_mb, 512);
        assert_eq!(config.labels.get(&'Q').map(String::as_str), Some("示例"));
        config.save_to(&path).unwrap();
        // 二次保存不覆盖已有 v2 备份
        config.clipboard_limit_mb = 1024;
        config.save_to(&path).unwrap();
        assert_eq!(fs::read_to_string(path.with_file_name("config.v2.bak")).unwrap(), v2);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with("version=5\n"));

        // 2. 用户自定义过的键盘面板热键或显式 none 均保留，搜索框设为默认 Alt+Space
        let custom = Config::parse("version=2\nshortcut=6 65\nlauncher_shortcut=2 81\n").unwrap();
        assert_eq!(custom.search_shortcut, Some(SEARCH_DEFAULT));
        assert_eq!(custom.launcher_shortcut, Some(Shortcut { mods: 2, key: 81 }));

        let cleared = Config::parse("version=2\nshortcut=6 65\nlauncher_shortcut=none\n").unwrap();
        assert_eq!(cleared.search_shortcut, Some(SEARCH_DEFAULT));
        assert_eq!(cleared.launcher_shortcut, None);

        // 3. 若截图热键已占用 Alt+Space，保留截图热键，搜索框置 None
        let taken = Config::parse("version=2\nshortcut=1 32\nlauncher_shortcut=none\n").unwrap();
        assert_eq!(taken.shortcut, Some(SEARCH_DEFAULT));
        assert_eq!(taken.search_shortcut, None);

        // 4. v3 严格校验三主热键两两互斥
        for bad in [
            "version=3\nshortcut=6 65\nsearch_shortcut=6 65\nlauncher_shortcut=none",
            "version=3\nshortcut=6 65\nsearch_shortcut=1 32\nlauncher_shortcut=6 65",
            "version=3\nshortcut=6 65\nsearch_shortcut=1 32\nlauncher_shortcut=1 32",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_invalid_config_and_capacity() {
        for text in [
            "version=2\nbind.A=none\nbind.A=none",
            "version=2\nlabel.B=a\tb",
            "version=2\nshortcut=1 32",
            "version=1\nshortcut=2 999\nkeep_display_on=true",
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
        for text in ["63", "102401", "1.0", "-64", ""] {
            assert!(capacity(text).is_err());
        }
        assert_eq!(capacity("64"), Ok(64));
        assert_eq!(capacity("102400"), Ok(102400));
    }

    #[test]
    fn migrates_v3_to_v4_with_backup_and_validates_record_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint/config.ini");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let v3 = "version=3\nshortcut=6 65\nsearch_shortcut=1 32\nlauncher_shortcut=none\ndirect_mods=alt\nkeep_display_on=false\ntray_tab_mode=remember\ntray_last_tab=tools\nclipboard_dir=%LOCALAPPDATA%\\KeyMint\\clipboard\nclipboard_limit_mb=1024\nclipboard_skip_starred=true\nawake_default_minutes=60\n";
        fs::write(&path, v3).unwrap();

        let mut config = Config::load_from(dir.path()).unwrap();
        assert_eq!(config.record_shortcut, Some(RECORD_DEFAULT));
        assert_eq!(config.record_format, RecordFormat::Mp4);
        assert_eq!(config.record_fps, 30);
        assert_eq!(config.record_quality, RecordQuality::Hd);
        assert_eq!(config.record_audio, RecordAudio::System);
        assert_eq!(config.record_countdown, 3);
        assert!(config.record_auto_copy);
        assert!(config.record_cursor_ripple);

        config.record_shortcut = Some(Shortcut { mods: 1, key: 82 });
        config.record_format = RecordFormat::Gif;
        config.record_fps = 15;
        config.record_quality = RecordQuality::Original;
        config.record_audio = RecordAudio::Both;
        config.record_countdown = 5;
        config.record_auto_copy = false;
        config.record_cursor_ripple = false;
        config.save_to(&path).unwrap();
        config.record_fps = 20;
        config.save_to(&path).unwrap();
        assert_eq!(fs::read_to_string(path.with_file_name("config.v3.bak")).unwrap(), v3);

        let reloaded = Config::load_from(dir.path()).unwrap();
        assert_eq!(reloaded.record_shortcut, Some(Shortcut { mods: 1, key: 82 }));
        assert_eq!(reloaded.record_format, RecordFormat::Gif);
        assert_eq!(reloaded.record_fps, 20);
        assert_eq!(reloaded.record_quality, RecordQuality::Original);
        assert_eq!(reloaded.record_audio, RecordAudio::Both);
        assert_eq!(reloaded.record_countdown, 5);
        assert!(!reloaded.record_auto_copy);
        assert!(!reloaded.record_cursor_ripple);

        assert!(Config::parse("version=3\nrecord_format=gif").is_err());
        assert!(Config::parse("version=4\nrecord_fps=99").is_err());
        assert!(Config::parse("version=4\nshortcut=6 65\nrecord_shortcut=6 65").is_err());
        assert_eq!(effective_record_fps(RecordFormat::Gif, 60), 20);
        assert_eq!(effective_record_fps(RecordFormat::Mp4, 15), 30);
        assert_eq!(RecordFormat::Mp4.label(), "MP4");
        assert_eq!(RecordQuality::Hd.label(), "HD");
        assert_eq!(
            resolve_record_dir(r"C:\Videos\KeyMint").unwrap(),
            PathBuf::from(r"C:\Videos\KeyMint")
        );
    }

    #[test]
    fn implicit_record_shortcut_yields_to_existing_hotkeys() {
        for text in [
            "version=1\nshortcut=1 83\nkeep_display_on=false",
            "version=2\nlauncher_shortcut=1 83",
            "version=3\nshortcut=1 83",
            "version=3\nsearch_shortcut=1 83",
            "version=3\nlauncher_shortcut=1 83",
            "version=4\nlauncher_shortcut=1 83",
        ] {
            let config = Config::parse(text).unwrap();
            assert_eq!(config.record_shortcut, None, "{text}");
            assert!(
                [config.shortcut, config.search_shortcut, config.launcher_shortcut]
                    .contains(&Some(RECORD_DEFAULT)),
                "{text}"
            );
        }
    }

    #[test]
    fn v4_keeps_explicitly_disabled_record_shortcut() {
        let config = Config::parse("version=4\nrecord_shortcut=none").unwrap();
        assert_eq!(config.record_shortcut, None);
    }

    #[test]
    fn legacy_screenshot_shortcut_takes_priority_over_record_default() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("LumaSnap/shortcut.txt");
        fs::create_dir(legacy.parent().unwrap()).unwrap();
        fs::write(legacy, "1 83").unwrap();

        for _ in 0..2 {
            let config = Config::load_from(dir.path()).unwrap();
            assert_eq!(config.shortcut, Some(RECORD_DEFAULT));
            assert_eq!(config.record_shortcut, None);
        }
    }

    #[test]
    fn rule_helpers_preserve_v5_protocol_and_custom_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint/config.ini");
        fs::create_dir(path.parent().unwrap()).unwrap();

        let mut config = Config::default();
        assert_eq!(config.paste_key("finalshell.exe"), PasteKey::ShiftInsert);
        assert_eq!(config.paste_key("xshell.exe"), PasteKey::ShiftInsert);
        assert_eq!(config.paste_key("other.exe"), PasteKey::CtrlV);

        config.set_paste_rule("finalshell.exe", PasteKey::CtrlV);
        config.set_paste_rule("xshell.exe", PasteKey::CtrlShiftV);
        config.set_paste_rule("custom.exe", PasteKey::CtrlV);
        assert_eq!(config.paste_rules.get("finalshell.exe"), Some(&PasteKey::CtrlV));
        assert_eq!(config.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlShiftV));
        assert_eq!(config.paste_rules.get("custom.exe"), Some(&PasteKey::CtrlV));
        config.save_to(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("paste_rule.finalshell.exe=ctrl_v\n"));
        assert!(saved.contains("paste_rule.custom.exe=ctrl_v\n"));
        assert!(saved.contains("quick_clip_shortcut="));
        assert!(Config::load_from(dir.path()).unwrap() == config);

        // 选回内置默认键移除显式覆盖；旧协议里显式同默认仍可读取并原样保留。
        config.set_paste_rule("finalshell.exe", PasteKey::ShiftInsert);
        assert!(!config.paste_rules.contains_key("finalshell.exe"));
        let explicit_default = Config::parse(
            "version=5\npaste_rule.xshell.exe=shift_insert\npaste_rule.old.exe=ctrl_v\n",
        )
        .unwrap();
        assert_eq!(explicit_default.paste_rules.get("xshell.exe"), Some(&PasteKey::ShiftInsert));
        assert_eq!(explicit_default.paste_key("xshell.exe"), PasteKey::ShiftInsert);
        assert_eq!(explicit_default.paste_key("old.exe"), PasteKey::CtrlV);
        let legacy_hash = Config::parse("version=5\npaste_rule.old#tool.exe=ctrl_v\n").unwrap();
        assert_eq!(legacy_hash.paste_key("old#tool.exe"), PasteKey::CtrlV);

        // 普通规则删除直接移除；内置规则删除落 ctrl_v。
        config.delete_paste_rule("custom.exe");
        assert!(!config.paste_rules.contains_key("custom.exe"));
        config.delete_paste_rule("xshell.exe");
        assert_eq!(config.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlV));
        assert_eq!(config.paste_key("xshell.exe"), PasteKey::CtrlV);
        config.save_to(&path).unwrap();
        let reloaded = Config::load_from(dir.path()).unwrap();
        assert_eq!(reloaded.paste_rules.get("xshell.exe"), Some(&PasteKey::CtrlV));
        assert!(reloaded == config);

        // 单恢复与恢复内置保留普通规则。
        config.restore_paste_rule("xshell.exe");
        assert!(!config.paste_rules.contains_key("xshell.exe"));
        assert_eq!(config.paste_key("xshell.exe"), PasteKey::ShiftInsert);
        config.set_paste_rule("finalshell.exe", PasteKey::CtrlV);
        config.set_paste_rule("xshell.exe", PasteKey::CtrlShiftV);
        config.set_paste_rule("keep.exe", PasteKey::CtrlShiftV);
        config.restore_builtin_paste_rules();
        assert!(!config.paste_rules.contains_key("finalshell.exe"));
        assert!(!config.paste_rules.contains_key("xshell.exe"));
        assert_eq!(config.paste_rules.get("keep.exe"), Some(&PasteKey::CtrlShiftV));

        // 恢复默认只清规则，不改动其他配置字段（含快速剪辑 Alt+J）。
        config.clipboard_limit_mb = 512;
        config.launch_everything = false;
        config.direct_mods = DirectMods::CtrlAlt;
        let qc = config.quick_clip_shortcut;
        config.clear_paste_rules();
        assert!(config.paste_rules.is_empty());
        assert_eq!(config.clipboard_limit_mb, 512);
        assert!(!config.launch_everything);
        assert_eq!(config.direct_mods, DirectMods::CtrlAlt);
        assert_eq!(config.quick_clip_shortcut, qc);

        // 非法键值与规范化后的重名都拒绝。
        for bad in [
            "version=5\npaste_rule.app.exe=alt_tab\n",
            "version=5\npaste_rule.app.exe=\n",
            "version=5\npaste_rule.app.exe=ctrl_v\npaste_rule.APP=ctrl_v\n",
            "version=5\npaste_rule.XShell=ctrl_v\npaste_rule.xshell.exe=ctrl_shift_v\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }
}
