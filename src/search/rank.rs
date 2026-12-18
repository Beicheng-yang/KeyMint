//! 匹配分档打分与 Frecency（频率×近度）持久化排序。
//! 作者：yangyang

use super::pinyin::{self, PinyinKeys};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(windows)]
use std::path::PathBuf;

const MAX_RECORDS: usize = 512;

/// 严格分档：高档位永远高于低档位，Frecency 仅在同档位内微调排序。
pub const TIER_EXACT: i32 = 50_000;
pub const TIER_PREFIX: i32 = 40_000;
pub const TIER_INITIALS: i32 = 30_000;
pub const TIER_SUBSTR: i32 = 20_000;
pub const TIER_FUZZY: i32 = 10_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Record {
    pub count: u32,
    pub last_used: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FrecencyStore {
    records: HashMap<String, Record>,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(windows)]
fn default_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(|base| PathBuf::from(base).join("KeyMint").join("search-frecency.dat"))
}

impl FrecencyStore {
    #[cfg(windows)]
    pub fn load() -> Self {
        default_path().map_or_else(Self::default, |p| Self::load_from(&p))
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    fn parse(text: &str) -> Self {
        let mut records = HashMap::new();
        for line in text.lines() {
            let mut parts = line.split('\t');
            let (Some(id), Some(count), Some(last_used), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if id.is_empty() || id.chars().any(char::is_control) {
                continue;
            }
            if let (Ok(count), Ok(last_used)) = (count.parse::<u32>(), last_used.parse::<u64>()) {
                records.insert(id.into(), Record { count, last_used });
            }
        }
        Self { records }
    }

    #[cfg(windows)]
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = default_path() else {
            return Err("找不到本地应用数据目录。".into());
        };
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().ok_or("无效的 Frecency 路径。")?;
        fs::create_dir_all(dir).map_err(|e| format!("无法创建 Frecency 目录：{e}"))?;
        let mut items: Vec<_> = self.records.iter().collect();
        items.sort_by(|a, b| {
            b.1.last_used
                .cmp(&a.1.last_used)
                .then_with(|| b.1.count.cmp(&a.1.count))
        });
        items.truncate(MAX_RECORDS);
        let mut text = String::new();
        for (id, rec) in items {
            if !id.is_empty() && !id.chars().any(|c| c == '\t' || c.is_control()) {
                text.push_str(&format!("{id}\t{}\t{}\n", rec.count, rec.last_used));
            }
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(dir).map_err(|e| format!("无法创建临时文件：{e}"))?;
        temp.write_all(text.as_bytes())
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|e| format!("无法写入 Frecency：{e}"))?;
        temp.persist(path)
            .map_err(|e| format!("无法保存 Frecency：{e}"))?;
        Ok(())
    }

    pub fn record_at(&mut self, id: &str, now: u64) {
        if id.is_empty() || id.chars().any(|c| c == '\t' || c.is_control()) {
            return;
        }
        let entry = self.records.entry(id.into()).or_insert(Record {
            count: 0,
            last_used: now,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last_used = entry.last_used.max(now);
    }

    #[cfg(windows)]
    pub fn record_and_save(&mut self, id: &str) {
        self.record_at(id, now_secs());
        if let Err(err) = self.save() {
            let _ = err;
        }
    }

    /// 返回严格落在 `0..=400` 区间内的 Frecency 微调分，保证不跨匹配档位。
    pub fn bonus(&self, id: &str, now: u64) -> i32 {
        let Some(rec) = self.records.get(id) else {
            return 0;
        };
        let age = now.saturating_sub(rec.last_used);
        let recency = if age < 3600 {
            160
        } else if age < 86_400 {
            120
        } else if age < 7 * 86_400 {
            80
        } else if age < 30 * 86_400 {
            40
        } else {
            15
        };
        let freq = ((rec.count as f32).ln_1p() * 52.0).round() as i32;
        (recency + freq).clamp(0, 400)
    }
}

pub fn subseq_match(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars().peekable();
    for ch in haystack.chars() {
        if chars.peek() == Some(&ch) {
            chars.next();
            if chars.peek().is_none() {
                return true;
            }
        }
    }
    chars.peek().is_none()
}

/// 根据标题、预生成拼音与别名进行分档打分（未命中返回 None）。
pub fn score_entry(
    query: &str,
    title: &str,
    pinyin_keys: &PinyinKeys,
    aliases: &[&str],
) -> Option<i32> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    let title_lower = title.to_lowercase();
    let mut best: Option<i32> = None;
    let mut consider = |score: i32| {
        best = Some(best.map_or(score, |prev| prev.max(score)));
    };

    // 1. 标题与全拼精确 / 前缀命中
    if title_lower == q {
        consider(TIER_EXACT + 900);
    } else if !pinyin_keys.full.is_empty() && pinyin_keys.full == q {
        consider(TIER_EXACT + 700);
    } else if title_lower.starts_with(&q) {
        consider(TIER_PREFIX + 850);
    } else if !pinyin_keys.full.is_empty() && pinyin_keys.full.starts_with(&q) {
        consider(TIER_PREFIX + 700);
    }

    // 2. 首字母 / 词首命中
    if !pinyin_keys.initials.is_empty() {
        if pinyin_keys.initials == q {
            consider(TIER_INITIALS + 800);
        } else if pinyin_keys.initials.starts_with(&q) {
            consider(TIER_INITIALS + 650);
        } else if pinyin_keys.initials.contains(&q) {
            consider(TIER_SUBSTR + 550);
        }
    }
    if !pinyin_keys.spaced.is_empty()
        && pinyin_keys
            .spaced
            .split(' ')
            .any(|word| word.starts_with(&q))
    {
        consider(TIER_INITIALS + 600);
    }

    // 3. 别名（内置关键词、App Paths 命令名等）
    for (idx, raw) in aliases.iter().enumerate() {
        let cand = raw.to_lowercase();
        let bonus = (32i32 - idx as i32).max(0) * 5;
        if cand == q {
            consider(TIER_EXACT + 750 + bonus);
        } else if cand.starts_with(&q) {
            consider(TIER_PREFIX + 650 + bonus);
        } else if cand.contains(&q) {
            consider(TIER_SUBSTR + 450 + bonus);
        } else if subseq_match(&q, &cand) {
            consider(TIER_FUZZY + 300 + bonus);
        }
        if raw.chars().any(|c| !c.is_ascii()) {
            let pk = pinyin::encode(raw);
            if pk.full == q {
                consider(TIER_EXACT + 680 + bonus);
            } else if pk.full.starts_with(&q) {
                consider(TIER_PREFIX + 580 + bonus);
            } else if pk.initials == q {
                consider(TIER_INITIALS + 620 + bonus);
            } else if pk.initials.starts_with(&q) {
                consider(TIER_INITIALS + 520 + bonus);
            } else if pk.full.contains(&q) {
                consider(TIER_SUBSTR + 400 + bonus);
            }
        }
    }

    // 4. 标题与全拼子串 / 模糊子序列命中
    if title_lower.contains(&q) {
        consider(TIER_SUBSTR + 700);
    } else if !pinyin_keys.full.is_empty() && pinyin_keys.full.contains(&q) {
        consider(TIER_SUBSTR + 500);
    } else if subseq_match(&q, &title_lower) {
        consider(TIER_FUZZY + 400);
    } else if !pinyin_keys.full.is_empty() && subseq_match(&q, &pinyin_keys.full) {
        consider(TIER_FUZZY + 250);
    }

    best.map(|s| s - (title.chars().count().min(60) as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_exact_prefix_initials_substring_and_frecency_within_tier() {
        let mut frecency = FrecencyStore::default();
        let now = 1_700_000_000;
        // 给低匹配档位条目注入极高 Frecency，仍不得越级超过高档位条目
        for _ in 0..50 {
            frecency.record_at("sub:qiyeweixin", now);
        }
        let exact_pk = pinyin::encode("微信");
        let sub_pk = pinyin::encode("企业微信");

        let s_exact = score_entry("wx", "微信", &exact_pk, &[]).unwrap()
            + frecency.bonus("app:weixin", now);
        let s_sub = score_entry("wx", "企业微信", &sub_pk, &[]).unwrap()
            + frecency.bonus("sub:qiyeweixin", now);
        assert!(s_exact > s_sub, "exact_init={s_exact} sub_init={s_sub}");

        // 同档位内，Frecency 高者排在前面
        let pk_a = pinyin::encode("无线设置");
        let pk_b = pinyin::encode("文档中心");
        let a_base = score_entry("w", "无线设置", &pk_a, &[]).unwrap();
        let b_base = score_entry("w", "文档中心", &pk_b, &[]).unwrap();
        frecency.record_at("b", now);
        assert!(b_base + frecency.bonus("b", now) > a_base + frecency.bonus("a", now));
    }

    #[test]
    fn frecency_round_trips_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("KeyMint").join("search-frecency.dat");
        let mut store = FrecencyStore::default();
        store.record_at("builtin:awake", 1000);
        store.record_at("builtin:awake", 2000);
        store.record_at("app:calc", 1500);
        store.save_to(&path).unwrap();

        let loaded = FrecencyStore::load_from(&path);
        assert_eq!(loaded, store);
        assert!(loaded.bonus("builtin:awake", 2060) > loaded.bonus("app:calc", 2060));
    }
}
