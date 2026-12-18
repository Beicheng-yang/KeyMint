//! 搜索条目模型、内置功能、键盘已绑项与本地应用混合检索。
//! 作者：yangyang

use super::{
    apps::{AppEntry, AppLaunch},
    pinyin,
    rank::{score_entry, FrecencyStore},
};
use crate::{
    core::{
        binding::{Action, Binding},
        config::Config,
    },
    panel_layout::KEYS,
};
use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ItemKind {
    Builtin(Action),
    Exe(String),
    Dir(String),
    Url(String),
    App {
        launch: AppLaunch,
        icon_key: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub badge: &'static str,
    pub keycap: Option<char>,
    pub kind: ItemKind,
    pub score: i32,
}

struct BuiltinDef {
    action: Action,
    title: &'static str,
    subtitle: &'static str,
    keywords: &'static [&'static str],
}

const BUILTINS: &[BuiltinDef] = &[
    BuiltinDef {
        action: Action::Awake,
        title: "保持唤醒",
        subtitle: "防止系统休眠 / 保持屏幕常亮",
        keywords: &[
            "保持唤醒",
            "唤醒",
            "防休眠",
            "不休眠",
            "屏幕常亮",
            "常亮",
            "baochihuanxing",
            "huanxing",
            "fangxiumian",
            "bchx",
            "hx",
            "fxm",
            "awake",
            "keepawake",
            "keep awake",
        ],
    },
    BuiltinDef {
        action: Action::Capture,
        title: "区域截图",
        subtitle: "框选屏幕区域并标注、复制或保存",
        keywords: &[
            "区域截图",
            "截图",
            "截屏",
            "quyujietu",
            "jietu",
            "jieping",
            "qyjt",
            "jt",
            "capture",
            "screenshot",
            "snap",
        ],
    },
    BuiltinDef {
        action: Action::Record,
        title: "屏幕录制",
        subtitle: "框选区域或全屏录制 MP4 视频或 GIF 动图",
        keywords: &[
            "屏幕录制",
            "录屏",
            "录像",
            "录制",
            "pingmuluzhi",
            "luping",
            "luxiang",
            "luzhi",
            "pmlz",
            "lp",
            "lx",
            "record",
            "screen record",
            "gif",
            "mp4",
        ],
    },
    BuiltinDef {
        action: Action::Ocr,
        title: "直接识字",
        subtitle: "框选屏幕区域进行离线 OCR 文字识别",
        keywords: &[
            "直接识字",
            "识字",
            "文字识别",
            "zhijieshizi",
            "shizi",
            "zjsz",
            "sz",
            "ocr",
            "text",
        ],
    },
    BuiltinDef {
        action: Action::Color,
        title: "屏幕取色",
        subtitle: "吸取屏幕像素颜色并复制色值",
        keywords: &[
            "屏幕取色",
            "取色",
            "颜色",
            "吸管",
            "pingmuquse",
            "quse",
            "pmqs",
            "qs",
            "color",
            "picker",
        ],
    },
    BuiltinDef {
        action: Action::Clipboard,
        title: "剪贴板历史",
        subtitle: "搜索、预览并回填粘贴近期剪贴板记录",
        keywords: &[
            "剪贴板历史",
            "剪贴板",
            "粘贴",
            "复制历史",
            "jiantiebanlishi",
            "jiantieban",
            "jtbls",
            "jtb",
            "clip",
            "clipboard",
            "paste",
            "history",
        ],
    },
    BuiltinDef {
        action: Action::Launcher,
        title: "灵键键盘",
        subtitle: "打开 36 键位快捷面板",
        keywords: &[
            "灵键键盘",
            "键盘",
            "键盘面板",
            "键位",
            "lingjianjianpan",
            "jianpan",
            "ljjp",
            "jp",
            "key",
            "keyboard",
            "launcher",
            "panel",
        ],
    },
    BuiltinDef {
        action: Action::Lock,
        title: "锁屏",
        subtitle: "立即锁定当前 Windows 会话",
        keywords: &["锁屏", "锁定", "suoping", "sp", "lock"],
    },
    BuiltinDef {
        action: Action::Desktop,
        title: "显示桌面",
        subtitle: "最小化或恢复所有桌面窗口",
        keywords: &["显示桌面", "桌面", "xianshizhuomian", "zhuomian", "xszm", "zm", "desktop"],
    },
    BuiltinDef {
        action: Action::Settings,
        title: "设置",
        subtitle: "打开灵键 KeyMint 设置中心",
        keywords: &["设置", "设置中心", "首选项", "shezhi", "set", "settings", "config"],
    },
    BuiltinDef {
        action: Action::ClipboardSettings,
        title: "剪贴板设置",
        subtitle: "配置剪贴板存储目录与空间上限",
        keywords: &[
            "剪贴板设置",
            "剪贴板存储",
            "jiantiebanshezhi",
            "jtbsz",
            "clipset",
        ],
    },
];

fn binding_title(binding: &Binding) -> String {
    match binding {
        Binding::Builtin(action) => action_title(*action).into(),
        Binding::Exe(path) | Binding::Dir(path) => Path::new(path)
            .file_stem()
            .or_else(|| Path::new(path).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(path)
            .into(),
        Binding::Url(url) => url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .unwrap_or(url)
            .split('/')
            .next()
            .unwrap_or(url)
            .into(),
        Binding::None => String::new(),
    }
}

fn action_title(action: Action) -> &'static str {
    Action::ALL
        .iter()
        .find(|entry| entry.0 == action)
        .map_or("", |entry| entry.2)
}

pub fn search_local(
    query: &str,
    config: &Config,
    apps: &[AppEntry],
    frecency: &FrecencyStore,
    now: u64,
) -> Vec<SearchItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut builtin_keys = Vec::new();

    for key in KEYS.chars() {
        let binding = config.binding(key);
        match &binding {
            Binding::None => {}
            Binding::Builtin(action) => {
                if let Some(custom) = config.labels.get(&key).filter(|l| !l.is_empty()) {
                    let action_name = action_title(*action);
                    let pk = pinyin::encode(custom);
                    if let Some(base) = score_entry(trimmed, custom, &pk, &[action_name]) {
                        let id = format!("bind:{key}");
                        let bonus = frecency.bonus(&id, now);
                        results.push(SearchItem {
                            id,
                            title: custom.clone(),
                            subtitle: format!("键位 [{key}] · {action_name}"),
                            badge: "键位",
                            keycap: Some(key),
                            kind: ItemKind::Builtin(*action),
                            score: base + bonus,
                        });
                    }
                } else {
                    builtin_keys.push((*action, key));
                }
            }
            Binding::Exe(path) | Binding::Dir(path) | Binding::Url(path) => {
                let default_name = binding_title(&binding);
                let title = config
                    .labels
                    .get(&key)
                    .filter(|l| !l.is_empty())
                    .cloned()
                    .unwrap_or_else(|| default_name.clone());
                let file_name = Path::new(path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(path);
                let pk = pinyin::encode(&title);
                if let Some(base) = score_entry(
                    trimmed,
                    &title,
                    &pk,
                    &[default_name.as_str(), file_name, path.as_str()],
                ) {
                    let (badge, kind) = match &binding {
                        Binding::Exe(p) => ("程序", ItemKind::Exe(p.clone())),
                        Binding::Dir(p) => ("目录", ItemKind::Dir(p.clone())),
                        Binding::Url(p) => ("网址", ItemKind::Url(p.clone())),
                        _ => unreachable!(),
                    };
                    let id = format!("bind:{key}");
                    let bonus = frecency.bonus(&id, now);
                    results.push(SearchItem {
                        id,
                        title,
                        subtitle: path.clone(),
                        badge,
                        keycap: Some(key),
                        kind,
                        score: base + bonus,
                    });
                }
            }
        }
    }

    for (idx, def) in BUILTINS.iter().enumerate() {
        let pk = pinyin::encode(def.title);
        if let Some(base) = score_entry(trimmed, def.title, &pk, def.keywords) {
            let keycap = builtin_keys
                .iter()
                .find(|(action, _)| *action == def.action)
                .map(|(_, key)| *key);
            let id = format!("builtin:{}", Action::ALL[def.action.index()].1);
            let bonus = frecency.bonus(&id, now);
            let order_bias = (BUILTINS.len() - idx) as i32;
            results.push(SearchItem {
                id,
                title: def.title.into(),
                subtitle: def.subtitle.into(),
                badge: "功能",
                keycap,
                kind: ItemKind::Builtin(def.action),
                score: base + bonus + order_bias,
            });
        }
    }

    for app in apps {
        let alias_refs: Vec<&str> = app.aliases.iter().map(String::as_str).collect();
        if let Some(base) = score_entry(trimmed, &app.title, &app.pinyin, &alias_refs) {
            let bonus = frecency.bonus(&app.id, now);
            results.push(SearchItem {
                id: app.id.clone(),
                title: app.title.clone(),
                subtitle: app.subtitle.clone(),
                badge: "应用",
                keycap: None,
                kind: ItemKind::App {
                    launch: app.launch.clone(),
                    icon_key: app.icon_key.clone(),
                },
                score: base + bonus,
            });
        }
    }

    results.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    results.truncate(30);
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_keywords_rank_awake_first() {
        let config = Config::default();
        let frecency = FrecencyStore::default();
        for query in ["唤醒", "保持唤醒", "防休眠", "hx", "awake"] {
            let hits = search_local(query, &config, &[], &frecency, 0);
            assert!(!hits.is_empty(), "query={query}");
            assert_eq!(hits[0].kind, ItemKind::Builtin(Action::Awake), "query={query}");
        }
    }

    #[test]
    fn builtin_shortcuts_cover_all_core_tools() {
        let config = Config::default();
        let frecency = FrecencyStore::default();
        for (query, expected) in [
            ("截图", Action::Capture),
            ("jt", Action::Capture),
            ("录屏", Action::Record),
            ("录像", Action::Record),
            ("lp", Action::Record),
            ("record", Action::Record),
            ("gif", Action::Record),
            ("识字", Action::Ocr),
            ("sz", Action::Ocr),
            ("ocr", Action::Ocr),
            ("取色", Action::Color),
            ("qs", Action::Color),
            ("color", Action::Color),
            ("剪贴板", Action::Clipboard),
            ("jtb", Action::Clipboard),
            ("clip", Action::Clipboard),
            ("键盘", Action::Launcher),
            ("jp", Action::Launcher),
            ("key", Action::Launcher),
            ("锁屏", Action::Lock),
            ("sp", Action::Lock),
            ("lock", Action::Lock),
            ("桌面", Action::Desktop),
            ("zm", Action::Desktop),
            ("desktop", Action::Desktop),
            ("设置", Action::Settings),
            ("set", Action::Settings),
        ] {
            let hits = search_local(query, &config, &[], &frecency, 0);
            assert!(!hits.is_empty(), "query={query}");
            assert_eq!(hits[0].kind, ItemKind::Builtin(expected), "query={query}");
        }
    }

    #[test]
    fn searches_custom_panel_bindings_and_local_apps_with_pinyin() {
        let mut config = Config::default();
        config.bindings.insert('Q', Binding::Url("https://example.org/docs".into()));
        config.labels.insert('Q', "公司文档".into());
        let apps = vec![AppEntry {
            id: "app:uwp:wx".into(),
            title: "微信".into(),
            subtitle: "Microsoft Store 应用".into(),
            launch: AppLaunch::Uwp("Tencent.WeChat!App".into()),
            icon_key: "aumid:Tencent.WeChat!App".into(),
            pinyin: pinyin::encode("微信"),
            aliases: vec!["WeChat".into()],
        }];
        let frecency = FrecencyStore::default();

        let doc_hits = search_local("gswd", &config, &apps, &frecency, 0);
        assert_eq!(doc_hits[0].keycap, Some('Q'));

        let wx_hits = search_local("wx", &config, &apps, &frecency, 0);
        assert_eq!(wx_hits[0].title, "微信");
    }
}
