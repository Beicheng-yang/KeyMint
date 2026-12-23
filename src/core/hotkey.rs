use super::{binding::Binding, config::Config};
#[cfg(windows)]
use super::win::*;
use crate::panel_layout::KEYS;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

pub(crate) const DIRECT_BASE: i32 = 100;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shortcut {
    pub mods: u32,
    pub key: u32,
}

pub(crate) const MODS: [(u32, i32, &str); 4] = [
    (MOD_CONTROL, VK_CONTROL as i32, "Ctrl"),
    (MOD_SHIFT, VK_SHIFT as i32, "Shift"),
    (MOD_WIN, VK_LWIN as i32, "Win"),
    (MOD_ALT, VK_MENU as i32, "Alt"),
];
pub(crate) const DEFAULT: Shortcut = Shortcut {
    mods: MOD_CONTROL | MOD_SHIFT,
    key: 65,
};

pub(crate) const SEARCH_DEFAULT: Shortcut = Shortcut {
    mods: MOD_ALT,
    key: VK_SPACE as u32,
};

pub(crate) const RECORD_DEFAULT: Shortcut = Shortcut {
    mods: MOD_ALT,
    key: b'S' as u32,
};

pub(crate) const QUICK_CLIP_DEFAULT: Shortcut = Shortcut {
    mods: MOD_ALT,
    key: b'J' as u32,
};

pub fn conflict(first: Option<Shortcut>, second: Option<Shortcut>) -> bool {
    first.is_some() && first == second
}

pub(crate) fn any_conflict(shortcuts: &[Option<Shortcut>]) -> bool {
    for (i, &first) in shortcuts.iter().enumerate() {
        if shortcuts[i + 1..].iter().any(|&second| conflict(first, second)) {
            return true;
        }
    }
    false
}

pub(crate) fn key_name(key: u32) -> Option<String> {
    match key {
        48..=57 | 65..=90 => return char::from_u32(key).map(|c| c.to_string()),
        112..=123 => return Some(format!("F{}", key - 111)),
        96..=105 => return Some(format!("Num {}", key - 96)),
        _ => {}
    }
    Some(
        match key as u16 {
            VK_SNAPSHOT => "PrintScreen",
            VK_INSERT => "Insert",
            VK_DELETE => "Delete",
            VK_HOME => "Home",
            VK_END => "End",
            VK_PRIOR => "PageUp",
            VK_NEXT => "PageDown",
            VK_LEFT => "Left",
            VK_RIGHT => "Right",
            VK_UP => "Up",
            VK_DOWN => "Down",
            VK_SPACE => "Space",
            VK_TAB => "Tab",
            VK_RETURN => "Enter",
            VK_OEM_1 => ";",
            VK_OEM_PLUS => "=",
            VK_OEM_COMMA => ",",
            VK_OEM_MINUS => "-",
            VK_OEM_PERIOD => ".",
            VK_OEM_2 => "/",
            VK_OEM_3 => "`",
            VK_OEM_4 => "[",
            VK_OEM_5 => "\\",
            VK_OEM_6 => "]",
            VK_OEM_7 => "'",
            VK_OEM_102 => "OEM 102",
            VK_ADD => "Num +",
            VK_SUBTRACT => "Num -",
            VK_MULTIPLY => "Num *",
            VK_DIVIDE => "Num /",
            VK_DECIMAL => "Num .",
            VK_PAUSE => "Pause",
            _ => return None,
        }
        .into(),
    )
}

impl Shortcut {
    pub(crate) fn valid(self) -> bool {
        self.mods & !(MOD_CONTROL | MOD_SHIFT | MOD_ALT | MOD_WIN) == 0
            && self.key <= 255
            && key_name(self.key).is_some()
            && (self.mods != 0 || (112..=123).contains(&self.key) || self.key == VK_SNAPSHOT as u32)
    }
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let mut fields = s.split_whitespace();
        let value = Self {
            mods: fields.next()?.parse().ok()?,
            key: fields.next()?.parse().ok()?,
        };
        (fields.next().is_none() && value.valid()).then_some(value)
    }
    #[cfg(windows)]
    unsafe fn register(self, owner: HWND, id: i32) -> bool {
        RegisterHotKey(owner, id, self.mods | MOD_NOREPEAT, self.key) != 0
    }

    pub fn label(self) -> String {
        let mut parts: Vec<_> = MODS
            .iter()
            .filter(|(m, _, _)| self.mods & m != 0)
            .map(|(_, _, s)| s.to_string())
            .collect();
        parts.push(key_name(self.key).unwrap());
        parts.join(" + ")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectPlan {
    pub id: i32,
    pub key: char,
    pub shortcut: Shortcut,
}

/// 生成面板已绑键位对应的全局直达注册计划，跳过与三组主热键重复的组合。
pub(crate) fn direct_entries(config: &Config) -> (usize, Vec<DirectPlan>) {
    let mods = config.direct_mods.mask();
    if mods == 0 {
        return (0, Vec::new());
    }
    let mut total = 0;
    let mut entries = Vec::new();
    for (idx, key) in KEYS.char_indices() {
        if config.binding(key) == Binding::None {
            continue;
        }
        total += 1;
        let shortcut = Shortcut {
            mods,
            key: key as u32,
        };
        if conflict(Some(shortcut), config.shortcut)
            || conflict(Some(shortcut), config.search_shortcut)
            || conflict(Some(shortcut), config.launcher_shortcut)
            || conflict(Some(shortcut), config.record_shortcut)
            || conflict(Some(shortcut), config.quick_clip_shortcut)
        {
            continue;
        }
        entries.push(DirectPlan {
            id: DIRECT_BASE + idx as i32,
            key,
            shortcut,
        });
    }
    (total, entries)
}

#[cfg(windows)]
pub struct State {
    /// 对应 [区域截图, 灵键搜索, 灵键键盘, 屏幕录制, 快速剪辑] 五组主热键的注册 ID（0 表示未注册）。
    pub ids: [i32; 5],
    pub direct: Vec<(i32, char)>,
    pub direct_total: usize,
    pub direct_failed: usize,
    pub recording: HWND,
}

#[cfg(windows)]
impl State {
    pub unsafe fn register(owner: HWND, config: &Config) -> Self {
        let mut state = Self {
            ids: [0; 5],
            direct: Vec::new(),
            direct_total: 0,
            direct_failed: 0,
            recording: null_mut(),
        };
        for (index, shortcut) in [
            config.shortcut,
            config.search_shortcut,
            config.launcher_shortcut,
            config.record_shortcut,
            config.quick_clip_shortcut,
        ]
        .into_iter()
        .enumerate()
        {
            let id = 1 + 2 * index as i32;
            if shortcut.is_some_and(|shortcut| shortcut.register(owner, id)) {
                state.ids[index] = id;
            }
        }
        state.sync_direct(owner, config);
        state
    }

    pub fn direct_key(&self, id: i32) -> Option<char> {
        self.direct
            .iter()
            .find_map(|&(registered, key)| (registered == id).then_some(key))
    }

    pub unsafe fn unregister_direct(&mut self, owner: HWND) {
        for (id, _) in self.direct.drain(..) {
            UnregisterHotKey(owner, id);
        }
        self.direct_total = 0;
        self.direct_failed = 0;
    }

    pub unsafe fn unregister(&mut self, owner: HWND) {
        for id in self.ids.into_iter().filter(|id| *id != 0) {
            UnregisterHotKey(owner, id);
        }
        self.ids = [0; 5];
        self.unregister_direct(owner);
    }

    pub unsafe fn sync_direct(&mut self, owner: HWND, config: &Config) {
        self.unregister_direct(owner);
        let (total, entries) = direct_entries(config);
        self.direct_total = total;
        for plan in entries {
            if plan.shortcut.register(owner, plan.id) {
                self.direct.push((plan.id, plan.key));
            } else {
                self.direct_failed += 1;
            }
        }
    }

    pub unsafe fn apply(
        &mut self,
        owner: HWND,
        config: &mut Config,
        index: usize,
        new: Option<Shortcut>,
    ) -> Result<()> {
        let mut next = config.clone();
        match index {
            0 => next.shortcut = new,
            1 => next.search_shortcut = new,
            2 => next.launcher_shortcut = new,
            3 => next.record_shortcut = new,
            4 => next.quick_clip_shortcut = new,
            _ => return Err("无效的热键索引。".into()),
        }
        if any_conflict(&[
            next.shortcut,
            next.search_shortcut,
            next.launcher_shortcut,
            next.record_shortcut,
            next.quick_clip_shortcut,
        ]) {
            return Err("搜索框、截图、录屏、快速剪辑与键盘面板热键必须两两不同。".into());
        }
        let old = self.ids[index];
        if next == *config && (old != 0 || new.is_none()) {
            return Ok(());
        }
        // 新主热键若恰好被自己的直达热键占用，先临时让位，失败时再恢复
        let suspended = new.and_then(|shortcut| {
            let mods = config.direct_mods.mask();
            (mods != 0)
                .then(|| {
                    self.direct
                        .iter()
                        .position(|&(_, key)| Shortcut { mods, key: key as u32 } == shortcut)
                        .map(|pos| {
                            let (direct_id, key) = self.direct.remove(pos);
                            UnregisterHotKey(owner, direct_id);
                            (direct_id, key, shortcut)
                        })
                })
                .flatten()
        });
        let restore = |state: &mut Self| {
            if let Some((direct_id, key, shortcut)) = suspended {
                if shortcut.register(owner, direct_id) {
                    state.direct.push((direct_id, key));
                } else {
                    state.direct_failed += 1;
                }
            }
        };
        let base = 1 + 2 * index as i32;
        let id = match new {
            None => 0,
            Some(shortcut) => {
                let id = if old == base { base + 1 } else { base };
                if !shortcut.register(owner, id) {
                    restore(self);
                    return Err("该快捷键已被占用或由系统保留，请选择其他组合。".into());
                }
                id
            }
        };
        if let Err(err) = next.save() {
            if id != 0 {
                UnregisterHotKey(owner, id);
            }
            restore(self);
            return Err(err);
        }
        if old != 0 {
            UnregisterHotKey(owner, old);
        }
        *config = next;
        self.ids[index] = id;
        self.sync_direct(owner, config);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shortcuts() {
        assert!(conflict(Some(DEFAULT), Some(DEFAULT)));
        assert!(!conflict(Some(DEFAULT), Some(SEARCH_DEFAULT)));
        assert!(!conflict(None, None));
        assert!(any_conflict(&[Some(DEFAULT), Some(SEARCH_DEFAULT), Some(DEFAULT)]));
        assert!(!any_conflict(&[Some(DEFAULT), Some(SEARCH_DEFAULT), None]));
        for (data, label) in [
            ("6 65", "Ctrl + Shift + A"),
            ("1 83", "Alt + S"),
            ("9 83", "Win + Alt + S"),
            ("0 112", "F1"),
            ("0 123", "F12"),
            ("0 44", "PrintScreen"),
            ("2 186", "Ctrl + ;"),
        ] {
            assert_eq!(Shortcut::parse(data).unwrap().label(), label);
        }
        for data in ["0 65", "16 65", "2 321", "2 65 66", "0 124", "2"] {
            assert!(Shortcut::parse(data).is_none());
        }
    }

    #[test]
    fn direct_plan_skips_primary_shortcuts_and_respects_mods() {
        use super::super::config::DirectMods;

        let mut config = Config::default();
        let (total, entries) = direct_entries(&config);
        assert_eq!(total, 8);
        assert_eq!(entries.len(), 7);
        assert_eq!(config.record_shortcut, Some(RECORD_DEFAULT));
        assert!(!entries.iter().any(|plan| plan.key == 'S'));
        assert!(entries.iter().all(|plan| {
            (DIRECT_BASE..DIRECT_BASE + 36).contains(&plan.id)
                && plan.shortcut.mods == MOD_ALT
        }));

        // 主截图热键为 Alt + A 时，跳过重复注册且 total 仍覆盖全部已绑键位
        config.shortcut = Some(Shortcut {
            mods: MOD_ALT,
            key: 'A' as u32,
        });
        let (total, entries) = direct_entries(&config);
        assert_eq!(total, 8);
        assert_eq!(entries.len(), 6);
        assert!(!entries.iter().any(|plan| plan.key == 'A'));

        // 搜索框与面板热键和自定义键位叠加 Ctrl + Alt 时也应跳过三组主热键
        config.direct_mods = DirectMods::CtrlAlt;
        config.shortcut = Some(Shortcut {
            mods: MOD_CONTROL | MOD_ALT,
            key: 'T' as u32,
        });
        config.search_shortcut = Some(Shortcut {
            mods: MOD_CONTROL | MOD_ALT,
            key: 'W' as u32,
        });
        config.launcher_shortcut = Some(Shortcut {
            mods: MOD_CONTROL | MOD_ALT,
            key: 'Q' as u32,
        });
        config.bindings.insert('Q', Binding::Url("https://example.org".into()));
        let (total, entries) = direct_entries(&config);
        assert_eq!(total, 9);
        assert_eq!(entries.len(), 6);
        assert!(!entries.iter().any(|plan| matches!(plan.key, 'T' | 'W' | 'Q')));
        assert!(entries.iter().any(|plan| plan.key == 'S'));
        assert!(entries
            .iter()
            .all(|plan| plan.shortcut.mods == (MOD_CONTROL | MOD_ALT)));

        config.direct_mods = DirectMods::None;
        assert_eq!(direct_entries(&config), (0, Vec::new()));
    }
}
