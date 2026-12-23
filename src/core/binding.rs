use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Capture,
    Record,
    QuickClip,
    Ocr,
    Color,
    Search,
    Launcher,
    Awake,
    Clipboard,
    ClipboardSettings,
    Desktop,
    Lock,
    Settings,
    Quit,
}

impl Action {
    pub const ALL: [(Self, &'static str, &'static str); 14] = [
        (Self::Capture, "capture", "区域截图"),
        (Self::Record, "record", "屏幕录制"),
        (Self::QuickClip, "quick-clip", "快速剪辑"),
        (Self::Ocr, "ocr", "直接识字"),
        (Self::Color, "color", "屏幕取色"),
        (Self::Search, "search", "灵键搜索"),
        (Self::Launcher, "launcher", "灵键键盘"),
        (Self::Awake, "awake", "保持唤醒"),
        (Self::Clipboard, "clipboard", "剪贴板历史"),
        (Self::Desktop, "desktop", "显示桌面"),
        (Self::Lock, "lock", "锁屏"),
        (Self::Settings, "settings", "设置"),
        (Self::Quit, "quit", "退出"),
        (Self::ClipboardSettings, "clipboard-settings", "剪贴板设置"),
    ];

    #[cfg(windows)]
    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|entry| entry.0 == self).unwrap().2
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|entry| entry.0 == self).unwrap()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Binding {
    None,
    Builtin(Action),
    Exe(String),
    Dir(String),
    Url(String),
}

pub fn local_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    matches!(bytes, [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
        || (!cfg!(windows) && Path::new(value).is_absolute())
}

fn web_url(value: &str) -> bool {
    let Some(authority) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    else {
        return false;
    };
    !authority.is_empty()
        && !authority.starts_with(['/', '?', '#'])
        && !authority.contains('\\')
        && !value.chars().any(char::is_whitespace)
        && url::Url::parse(value).is_ok_and(|url| url.has_host())
}

impl Binding {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text == "none" {
            return Ok(Self::None);
        }
        let (kind, value) = text.split_once(':').ok_or("无效的绑定。")?;
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err("绑定内容为空或含有控制字符。".into());
        }
        match kind {
            "builtin" => Action::ALL
                .iter()
                .find(|entry| entry.1 == value)
                .map(|entry| Self::Builtin(entry.0))
                .ok_or("未知的内置功能。".into()),
            "exe"
                if local_absolute(value)
                    && Path::new(value)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) =>
            {
                Ok(Self::Exe(value.into()))
            }
            "dir" if local_absolute(value) => Ok(Self::Dir(value.into())),
            "url" if web_url(value) => Ok(Self::Url(value.into())),
            _ => Err("请选择本地绝对路径、普通 EXE 或带主机的 HTTP(S) 网址。".into()),
        }
    }

    pub fn serialize(&self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Builtin(action) => format!("builtin:{}", Action::ALL[action.index()].1),
            Self::Exe(value) => format!("exe:{value}"),
            Self::Dir(value) => format!("dir:{value}"),
            Self::Url(value) => format!("url:{value}"),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        Self::parse(&self.serialize())?;
        match self {
            Self::Exe(value) => {
                let meta = std::fs::symlink_metadata(value)
                    .map_err(|err| format!("无法读取本地程序：{err}"))?;
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        return Err("本地程序必须是普通 EXE 文件。".into());
                    }
                }
                if !meta.is_file() {
                    return Err("本地程序必须是普通 EXE 文件。".into());
                }
                Ok(())
            }
            Self::Dir(value) if !Path::new(value).is_dir() => Err("找不到本地目录。".into()),
            _ => Ok(()),
        }
    }
}

pub fn default_binding(key: char) -> Binding {
    Binding::Builtin(match key {
        'A' => Action::Capture,
        'S' => Action::Record,
        'T' => Action::Ocr,
        'C' => Action::Color,
        'W' => Action::Awake,
        'X' => Action::Clipboard,
        'D' => Action::Desktop,
        'L' => Action::Lock,
        _ => return Binding::None,
    })
}

pub fn binding_key(value: &str) -> Option<char> {
    match value.as_bytes() {
        [byte @ (b'0'..=b'9' | b'A'..=b'Z')] => Some(*byte as char),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s_opens_screen_recording_by_default() {
        assert_eq!(default_binding('S'), Binding::Builtin(Action::Record));
    }

    #[test]
    fn validates_existing_paths_and_rejects_missing_or_wrong_file_type() {
        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("程序 = 1.exe");
        let exe = Binding::Exe(program.to_string_lossy().into());
        assert!(exe.validate().is_err());
        std::fs::write(&program, []).unwrap();
        exe.validate().unwrap();
        assert!(Binding::Dir(program.to_string_lossy().into())
            .validate()
            .is_err());
        Binding::Dir(temp.path().to_string_lossy().into())
            .validate()
            .unwrap();
    }

    #[test]
    fn validates_target_syntax_and_preserves_text() {
        for text in [
            r"exe:C:\工具\A B=1.exe",
            "url:https://example.org:8443/?a=b:c",
            "none",
        ] {
            assert_eq!(Binding::parse(text).unwrap().serialize(), text);
        }
        for text in [
            "exe:relative.exe",
            "url:file:///test",
            "url:https://",
            "url:https:///missing-authority",
            "url:https://example.org\t",
            "dir:relative",
        ] {
            assert!(Binding::parse(text).is_err(), "{text}");
        }
    }
}
