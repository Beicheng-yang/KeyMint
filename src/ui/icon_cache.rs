//! 公共 8 MiB LRU 图标像素缓存与后台 STA 图标提取器。
//! 作者：yangyang

#[cfg(windows)]
use crate::core::{
    gfx::{Area, Surface},
    win::*,
};
#[cfg(windows)]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
#[cfg(windows)]
use std::sync::mpsc::{self, Receiver, Sender};
#[cfg(windows)]
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
    System::Com::CoTaskMemFree,
    UI::Shell::*,
};

#[cfg_attr(not(windows), allow(dead_code))]
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;
#[cfg(windows)]
const MAX_IN_FLIGHT: usize = 64;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Key(pub String, pub i32, pub u32);

#[cfg(windows)]
pub enum IconSource<'a> {
    Path(&'a str),
    Aumid(&'a str),
    Extension(&'a str),
    Directory,
}

#[cfg(windows)]
impl Key {
    pub fn from_source(source: IconSource<'_>, side: i32, dpi: u32) -> Self {
        let id = match source {
            IconSource::Path(path) => path.to_string(),
            IconSource::Aumid(aumid) => format!("aumid:{aumid}"),
            IconSource::Extension(ext) => format!("ext:{}", ext.to_ascii_lowercase()),
            IconSource::Directory => "dir:".into(),
        };
        Self(id, side, dpi)
    }
}

/// 纯内存有界 LRU 存储，按 8 MiB 字节上限淘汰最久未用图标。
pub(crate) struct LruStore {
    entries: HashMap<Key, Option<Vec<u8>>>,
    order: VecDeque<Key>,
    bytes: usize,
    limit: usize,
}

impl LruStore {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            limit,
        }
    }

    fn entry_bytes(key: &Key, val: &Option<Vec<u8>>) -> usize {
        key.0.len() + 64 + val.as_ref().map_or(0, Vec::len)
    }

    fn touch(&mut self, key: &Key) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    pub fn contains(&self, key: &Key) -> bool {
        self.entries.contains_key(key)
    }

    pub fn get(&mut self, key: &Key) -> Option<&[u8]> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.touch(key);
        self.entries.get(key).and_then(|v| v.as_deref())
    }

    pub fn insert(&mut self, key: Key, value: Option<Vec<u8>>) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(Self::entry_bytes(&key, &old));
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        let added = Self::entry_bytes(&key, &value);
        if added <= self.limit {
            self.bytes += added;
            self.order.push_back(key.clone());
            self.entries.insert(key, value);
            while self.bytes > self.limit {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                if let Some(removed) = self.entries.remove(&oldest) {
                    self.bytes = self
                        .bytes
                        .saturating_sub(Self::entry_bytes(&oldest, &removed));
                }
            }
        }
    }
}

#[cfg(windows)]
pub struct IconCache {
    store: LruStore,
    in_flight: HashSet<Key>,
    requests: Sender<Key>,
    responses: Receiver<(Key, Option<Vec<u8>>)>,
}

#[cfg(windows)]
impl IconCache {
    pub fn new(thread_name: &str) -> crate::core::win::Result<Self> {
        let (requests, queue) = mpsc::channel::<Key>();
        let (results, responses) = mpsc::channel();
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                // SHGetFileInfoW 与 Shell 解析需要在独立 STA 线程运行
                let _apartment = unsafe { crate::app::system::Apartment::enter() }.ok();
                for key in queue {
                    let result = unsafe { extract(&key) };
                    if results.send((key, result)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|err| format!("无法启动图标读取：{err}"))?;
        Ok(Self {
            store: LruStore::new(MAX_CACHE_BYTES),
            in_flight: HashSet::new(),
            requests,
            responses,
        })
    }

    pub fn fetch(&mut self, key: Key) -> Option<&[u8]> {
        if self.store.contains(&key) {
            return self.store.get(&key);
        }
        if !self.in_flight.contains(&key)
            && self.in_flight.len() < MAX_IN_FLIGHT
            && self.requests.send(key.clone()).is_ok()
        {
            self.in_flight.insert(key);
        }
        None
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok((key, image)) = self.responses.try_recv() {
            self.in_flight.remove(&key);
            self.store.insert(key, image);
            changed = true;
        }
        changed
    }

    pub fn pending(&self) -> usize {
        self.in_flight.len()
    }
}

#[cfg(windows)]
pub unsafe fn extract(key: &Key) -> Option<Vec<u8>> {
    let mut info: SHFILEINFOW = zeroed();
    let ok = if let Some(aumid) = key.0.strip_prefix("aumid:") {
        use windows::{
            core::PCWSTR,
            Win32::UI::Shell::SHParseDisplayName,
        };
        let parsing = wide(&format!("shell:AppsFolder\\{aumid}"));
        let mut pidl = null_mut();
        if SHParseDisplayName(PCWSTR(parsing.as_ptr()), None, &mut pidl, 0, None).is_err()
            || pidl.is_null()
        {
            return None;
        }
        let res = SHGetFileInfoW(
            pidl.cast_const().cast(),
            0,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_PIDL | SHGFI_ICON | SHGFI_LARGEICON,
        );
        CoTaskMemFree(pidl.cast());
        res != 0
    } else if key.0 == "dir:" {
        SHGetFileInfoW(
            wide("folder").as_ptr(),
            FILE_ATTRIBUTE_DIRECTORY,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_USEFILEATTRIBUTES | SHGFI_ICON | SHGFI_LARGEICON,
        ) != 0
    } else if let Some(ext) = key.0.strip_prefix("ext:") {
        let sample = if ext.is_empty() { "file" } else { ext };
        SHGetFileInfoW(
            wide(sample).as_ptr(),
            FILE_ATTRIBUTE_NORMAL,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_USEFILEATTRIBUTES | SHGFI_ICON | SHGFI_LARGEICON,
        ) != 0
    } else {
        SHGetFileInfoW(
            wide(&key.0).as_ptr(),
            0,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        ) != 0
    };
    if !ok || info.hIcon.is_null() {
        return None;
    }
    let result = render(info.hIcon, key.1);
    DestroyIcon(info.hIcon);
    result
}

#[cfg(windows)]
unsafe fn render(icon: HICON, side: i32) -> Option<Vec<u8>> {
    let black = Surface::new(side, side).ok()?;
    let white = Surface::new(side, side).ok()?;
    for (surface, value) in [(&black, 0), (&white, 255)] {
        surface.bits.write_bytes(value, (side * side * 4) as usize);
        if DrawIconEx(surface.dc, 0, 0, icon, side, side, 0, null_mut(), DI_NORMAL) == 0 {
            return None;
        }
    }
    GdiFlush();
    // Coverage comes from the difference between the two backgrounds for alpha and mask icons.
    Some(
        black
            .pixels()
            .chunks_exact(4)
            .zip(white.pixels().chunks_exact(4))
            .flat_map(|(dark, light)| {
                let delta = (0..3)
                    .map(|i| light[i].saturating_sub(dark[i]) as u16)
                    .sum::<u16>();
                let alpha = 255 - (delta / 3) as u8;
                [
                    dark[0].min(alpha),
                    dark[1].min(alpha),
                    dark[2].min(alpha),
                    alpha,
                ]
            })
            .collect(),
    )
}

#[cfg(windows)]
pub unsafe fn paint(surface: &Surface, area: Area, image: &[u8]) {
    GdiFlush();
    let expected_row = (area.w * 4) as usize;
    if expected_row == 0 || image.len() < expected_row * area.h.max(0) as usize {
        return;
    }
    for (row_idx, source) in image.chunks_exact(expected_row).take(area.h.max(0) as usize).enumerate() {
        let dy = area.y + row_idx as i32;
        if dy < 0 || dy >= surface.h {
            continue;
        }
        let start = (dy * surface.w + area.x) as usize * 4;
        let row = slice::from_raw_parts_mut(surface.bits.add(start), source.len());
        for (dst, src) in row.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
            let dx = area.x; // caller bounds within surface
            let _ = dx;
            for i in 0..3 {
                dst[i] = src[i].saturating_add((dst[i] as u16 * (255 - src[3] as u16) / 255) as u8);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_oldest_when_exceeding_byte_budget() {
        let mut store = LruStore::new(500);
        let k1 = Key("a".into(), 24, 96);
        let k2 = Key("b".into(), 24, 96);
        let k3 = Key("c".into(), 24, 96);
        store.insert(k1.clone(), Some(vec![1; 150]));
        store.insert(k2.clone(), Some(vec![2; 150]));
        assert!(store.get(&k1).is_some()); // 刷新 k1 为 MRU，此时 k2 最久未用
        store.insert(k3.clone(), Some(vec![3; 150]));
        assert!(!store.contains(&k2));
        assert!(store.contains(&k1));
        assert!(store.contains(&k3));
    }
}
