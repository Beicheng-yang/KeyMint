use super::codec::{Entry, Kind};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MARKER: &[u8] = b"KeyMint Clipboard Library v1\n";
const MANAGED: &str = "KeyMintClipboard";
const INDEX: &str = "index.bin";
const TXN: &str = "transaction.bin";
const MAX_INDEX: u64 = 128 * 1024 * 1024;
const FULL: &str = "收藏已占满空间，请增大上限或取消部分收藏。";
const RECLAIM: &str = "部分历史资产回收失败，仍计入已用空间。";
#[cfg(any(windows, test))]
pub type Result<T> = std::result::Result<T, String>;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "剪贴板索引或事务损坏。")
}

#[derive(Clone, Debug)]
pub struct Row {
    pub id: u64,
    pub kind: Kind,
    pub first_seq: u64,
    pub last_copied_ms: u64,
    pub starred: bool,
    pub source_app: String,
    pub summary: String,
    pub color: Option<[u8; 3]>,
    pub bytes: u64,
    thumb: bool,
}

fn files(row: &Row) -> impl Iterator<Item = String> {
    let id = row.id;
    let main = if row.kind == Kind::Image {
        format!("img_{id}.png")
    } else {
        format!("txt_{id}.txt")
    };
    [Some(main), row.thumb.then(|| format!("thumb_{id}.png"))]
        .into_iter()
        .flatten()
}

#[derive(Clone, Default)]
struct Index {
    generation: u64,
    next_id: u64,
    copied: u64,
    live: Vec<Row>,
    pending: Vec<Row>,
}

fn kind_byte(kind: Kind) -> u8 {
    match kind {
        Kind::Text => 0,
        Kind::Image => 1,
        Kind::Link => 2,
        Kind::Color => 3,
        Kind::Files => 4,
    }
}

fn crc(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn seal(mut data: Vec<u8>) -> Vec<u8> {
    data.extend(crc(&data).to_le_bytes());
    data
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn open(data: &'a [u8], magic: &[u8; 4]) -> io::Result<Self> {
        let (body, checksum) = data
            .split_at_checked(data.len().saturating_sub(4))
            .ok_or_else(invalid)?;
        if body.get(..4) != Some(magic) || crc(body).to_le_bytes() != checksum {
            return Err(invalid());
        }
        Ok(Self(&body[4..]))
    }
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let (head, tail) = self.0.split_at_checked(N).ok_or_else(invalid)?;
        self.0 = tail;
        Ok(head.try_into().unwrap())
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take::<1>()?[0])
    }
    fn text(&mut self) -> io::Result<String> {
        let len = u16::from_le_bytes(self.take()?) as usize;
        let (head, tail) = self.0.split_at_checked(len).ok_or_else(invalid)?;
        self.0 = tail;
        String::from_utf8(head.to_vec()).map_err(|_| invalid())
    }
    fn rows(&mut self) -> io::Result<Vec<Row>> {
        let len = self.u64()?;
        if len > self.0.len() as u64 / 41 {
            return Err(invalid());
        }
        (0..len).map(|_| self.row()).collect()
    }
    fn row(&mut self) -> io::Result<Row> {
        let id = self.u64()?;
        let first_seq = self.u64()?;
        let last_copied_ms = self.u64()?;
        let bytes = self.u64()?;
        let kind = match self.byte()? {
            0 => Kind::Text,
            1 => Kind::Image,
            2 => Kind::Link,
            3 => Kind::Color,
            4 => Kind::Files,
            _ => return Err(invalid()),
        };
        let flags = self.byte()?;
        if flags & !3 != 0
            || (flags & 2 != 0) != (kind == Kind::Image)
            || id == 0
            || first_seq != id
            || bytes == 0
            || bytes > 50 * 1024 * 1024
        {
            return Err(invalid());
        }
        let rgb = self.take()?;
        Ok(Row {
            id,
            kind,
            first_seq,
            last_copied_ms,
            bytes,
            starred: flags & 1 != 0,
            thumb: flags & 2 != 0,
            color: (kind == Kind::Color).then_some(rgb),
            source_app: self.text()?,
            summary: self.text()?,
        })
    }
}

fn put_rows(out: &mut Vec<u8>, rows: &[Row]) {
    out.extend((rows.len() as u64).to_le_bytes());
    for row in rows {
        put_row(out, row);
    }
}

fn put_row(out: &mut Vec<u8>, row: &Row) {
    for n in [row.id, row.first_seq, row.last_copied_ms, row.bytes] {
        out.extend(n.to_le_bytes());
    }
    out.push(kind_byte(row.kind));
    out.push(row.starred as u8 | ((row.thumb as u8) << 1));
    out.extend(row.color.unwrap_or_default());
    for text in [&row.source_app, &row.summary] {
        out.extend((text.len() as u16).to_le_bytes());
        out.extend(text.as_bytes());
    }
}

impl Index {
    fn encode(&self) -> Vec<u8> {
        let mut out = b"KMI1".to_vec();
        for n in [self.generation, self.next_id, self.copied] {
            out.extend(n.to_le_bytes());
        }
        put_rows(&mut out, &self.live);
        put_rows(&mut out, &self.pending);
        seal(out)
    }
    fn decode(data: &[u8]) -> io::Result<Self> {
        let mut r = Reader::open(data, b"KMI1")?;
        let index = Self {
            generation: r.u64()?,
            next_id: r.u64()?,
            copied: r.u64()?,
            live: r.rows()?,
            pending: r.rows()?,
        };
        let mut ids = BTreeSet::new();
        let mut bytes = 0u64;
        if !r.0.is_empty()
            || index.live.iter().chain(&index.pending).any(|row| {
                let Some(total) = bytes.checked_add(row.bytes) else {
                    return true;
                };
                bytes = total;
                row.id > index.next_id || row.last_copied_ms > index.copied || !ids.insert(row.id)
            })
        {
            return Err(invalid());
        }
        Ok(index)
    }
}

#[derive(Default)]
struct Transaction {
    generation: u64,
    added: Vec<Row>,
    removed: Vec<Row>,
}
impl Transaction {
    fn encode(&self) -> Vec<u8> {
        let mut out = b"KMT1".to_vec();
        out.extend(self.generation.to_le_bytes());
        put_rows(&mut out, &self.added);
        put_rows(&mut out, &self.removed);
        seal(out)
    }
    fn decode(data: &[u8]) -> io::Result<Self> {
        let mut r = Reader::open(data, b"KMT1")?;
        let txn = Self {
            generation: r.u64()?,
            added: r.rows()?,
            removed: r.rows()?,
        };
        let mut ids = BTreeSet::new();
        if !r.0.is_empty()
            || txn.added.len() > 1
            || txn
                .added
                .iter()
                .chain(&txn.removed)
                .any(|row| !ids.insert(row.id))
        {
            return Err(invalid());
        }
        Ok(txn)
    }
}

#[cfg(windows)]
type Directory = crate::core::fs_safe::Directory;
#[cfg(not(windows))]
struct Directory;
#[cfg(not(windows))]
impl Directory {
    fn open(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => Ok(Some(Self)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
            _ => Err(io::Error::other("目录无效或为链接。")),
        }
    }
}

fn directories(path: &Path) -> io::Result<Vec<Directory>> {
    if !path.is_absolute() {
        return Err(io::Error::other("请选择绝对路径。"));
    }
    let mut guards = Vec::new();
    let mut current = PathBuf::new();
    for part in path.components() {
        if matches!(part, Component::ParentDir | Component::CurDir) {
            return Err(io::Error::other("剪贴板目录不可包含相对路径段。"));
        }
        current.push(part);
        if matches!(part, Component::Prefix(_)) {
            continue;
        }
        let dir = match Directory::open(&current)? {
            Some(dir) => dir,
            None => {
                fs::create_dir(&current)?;
                Directory::open(&current)?.ok_or_else(|| io::Error::other("剪贴板目录已移除。"))?
            }
        };
        guards.push(dir);
    }
    Ok(guards)
}

fn checked_file(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("剪贴板资产是重解析点。"));
        }
    }
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(io::Error::other("剪贴板资产不是普通文件。"));
    }
    Ok(true)
}

fn read_file(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    if !checked_file(path)? {
        return Ok(None);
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
    let file = options.open(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("剪贴板资产是重解析点。"));
        }
    }
    let mut data = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Err(invalid());
    }
    Ok(Some(data))
}

fn create(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

fn atomic(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    if data.len() as u64 > MAX_INDEX {
        return Err(io::Error::other("剪贴板索引已达到大小上限。"));
    }
    let path = dir.join(name);
    checked_file(&path)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    if let Err(error) = fs::File::open(dir).and_then(|dir| dir.sync_all()) {
        eprintln!("无法同步剪贴板目录：{error}");
    }
    Ok(())
}

fn unlink(path: &Path) -> io::Result<()> {
    if checked_file(path)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub struct Store {
    dir: PathBuf,
    _guards: Vec<Directory>,
    index: Index,
    pub limit: u64,
    pub skip_starred: bool,
    pub note: String,
}

impl Store {
    pub fn open(base: &Path, limit: u64, skip_starred: bool) -> io::Result<Self> {
        let dir = base.join(MANAGED);
        let guards = directories(&dir)?;
        let marker = dir.join(".keymint-clipboard");
        match read_file(&marker, MARKER.len() as u64)? {
            Some(existing) if existing == MARKER => {}
            None if fs::read_dir(&dir)?.next().is_none() => create(&marker, MARKER)?,
            _ => {
                return Err(io::Error::other(
                    "剪贴板目录缺少有效的灵键标记，已保留目录内容。",
                ))
            }
        }
        let index = read_file(&dir.join(INDEX), MAX_INDEX)?
            .map(|data| Index::decode(&data))
            .transpose()?
            .unwrap_or_default();
        let mut store = Self {
            dir,
            _guards: guards,
            index,
            limit,
            skip_starred,
            note: String::new(),
        };
        store.recover()?;
        Ok(store)
    }

    fn recover(&mut self) -> io::Result<()> {
        let Some(data) = read_file(&self.dir.join(TXN), MAX_INDEX)? else {
            return self.reclaim();
        };
        let txn = Transaction::decode(&data)?;
        if self.index.generation.checked_add(1) == Some(txn.generation) {
            let matches_old = |r: &Row| {
                self.index
                    .live
                    .iter()
                    .any(|old| old.id == r.id && old.kind == r.kind)
            };
            if txn.removed.iter().any(|row| !matches_old(row)) {
                return Err(invalid());
            }
            for row in txn.added {
                if self.index.next_id.checked_add(1) != Some(row.id) {
                    return Err(invalid());
                }
                if !self.unlink_row(&row) {
                    let mut next = self.index.clone();
                    next.next_id = row.id;
                    next.generation = txn.generation;
                    next.copied = next.copied.max(row.last_copied_ms);
                    next.pending.push(row);
                    atomic(&self.dir, INDEX, &next.encode())?;
                    self.index = next;
                }
            }
        } else if self.index.generation != txn.generation {
            return Err(invalid());
        }
        self.reclaim()?;
        unlink(&self.dir.join(TXN))
    }

    fn unlink_row(&self, row: &Row) -> bool {
        let mut success = true;
        for name in files(row) {
            if unlink(&self.dir.join(name)).is_err() {
                success = false;
            }
        }
        success
    }

    fn reclaim(&mut self) -> io::Result<()> {
        if self.index.pending.is_empty() {
            return Ok(());
        }
        let mut next = self.index.clone();
        next.pending.retain(|row| !self.unlink_row(row));
        if !next.pending.is_empty() {
            self.note = RECLAIM.into();
        }
        if next.pending.len() != self.index.pending.len() {
            atomic(&self.dir, INDEX, &next.encode())?;
            self.index = next;
        }
        Ok(())
    }

    fn commit(
        &mut self,
        mut next: Index,
        addition: Option<(&Row, &Entry)>,
        removed: Vec<Row>,
    ) -> io::Result<()> {
        next.generation = self.index.generation.checked_add(1).ok_or_else(invalid)?;
        if let Some((row, _)) = addition {
            for file in files(row) {
                if checked_file(&self.dir.join(file))? {
                    return Err(invalid());
                }
            }
        }
        let txn = Transaction {
            generation: next.generation,
            added: addition.map(|(row, _)| row.clone()).into_iter().collect(),
            removed,
        };
        atomic(&self.dir, TXN, &txn.encode())?;
        let result = (|| {
            if let Some((row, entry)) = addition {
                for (name, data) in files(row).zip([&entry.main, &entry.thumb]) {
                    create(&self.dir.join(name), data)?;
                }
            }
            atomic(&self.dir, INDEX, &next.encode())
        })();
        if let Err(error) = result {
            self.recover()?;
            return Err(error);
        }
        self.index = next;
        self.recover()
    }

    pub fn used(&self) -> u64 {
        self.index
            .live
            .iter()
            .chain(&self.index.pending)
            .map(|row| row.bytes)
            .sum()
    }
    pub fn rows(&self) -> &[Row] {
        &self.index.live
    }

    pub fn detail(&self, row: &Row, thumb: bool) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = files(row).nth(usize::from(thumb)) else {
            return Ok(None);
        };
        read_file(&self.dir.join(file), row.bytes)
    }

    fn plan(&self, added: u64) -> (BTreeSet<u64>, u64) {
        let mut rows: Vec<_> = self
            .index
            .live
            .iter()
            .filter(|row| !(self.skip_starred && row.starred))
            .collect();
        rows.sort_unstable_by_key(|row| row.first_seq);
        let mut remaining = self.used().saturating_add(added);
        let mut ids = BTreeSet::new();
        for row in rows {
            if remaining <= self.limit {
                break;
            }
            remaining -= row.bytes;
            ids.insert(row.id);
        }
        (ids, remaining)
    }

    fn remove_from(next: &mut Index, ids: &BTreeSet<u64>) -> Vec<Row> {
        let mut removed = Vec::new();
        next.live.retain(|row| {
            if ids.contains(&row.id) {
                removed.push(row.clone());
                false
            } else {
                true
            }
        });
        next.pending.extend(removed.iter().cloned());
        removed
    }

    pub fn insert(&mut self, entry: Entry, source: String) -> io::Result<()> {
        self.note.clear();
        self.recover()?;
        let bytes = (entry.main.len() + entry.thumb.len()) as u64;
        if bytes == 0 || bytes > (self.limit / 5).min(50 * 1024 * 1024) {
            return Ok(());
        }
        let mut next = self.index.clone();
        next.copied = now_ms().max(next.copied.saturating_add(1));
        if matches!(entry.kind, Kind::Text | Kind::Color | Kind::Link) {
            for row in &mut next.live {
                if row.kind == entry.kind
                    && row.bytes == bytes
                    && self.detail(row, false)?.as_deref() == Some(&entry.main)
                {
                    row.last_copied_ms = next.copied;
                    row.source_app = source.chars().take(260).collect();
                    return self.commit(next, None, Vec::new());
                }
            }
        }
        let (ids, remaining) = self.plan(bytes);
        if remaining > self.limit {
            self.note = if self.index.pending.is_empty() {
                FULL
            } else {
                RECLAIM
            }
            .into();
            return Ok(());
        }
        let removed = Self::remove_from(&mut next, &ids);
        next.next_id = next.next_id.checked_add(1).ok_or_else(invalid)?;
        let summary = match entry.kind {
            Kind::Image => "图片".into(),
            Kind::Files => String::from_utf8_lossy(&entry.main)
                .lines()
                .next()
                .unwrap_or_default()
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or_default()
                .chars()
                .take(160)
                .collect(),
            _ => String::from_utf8_lossy(&entry.main)
                .split_whitespace()
                .flat_map(|word| word.chars().chain([' ']))
                .take(160)
                .collect::<String>()
                .trim_end()
                .to_owned(),
        };
        let row = Row {
            id: next.next_id,
            kind: entry.kind,
            first_seq: next.next_id,
            last_copied_ms: next.copied,
            starred: false,
            source_app: source.chars().take(260).collect(),
            summary,
            color: entry.color,
            bytes,
            thumb: !entry.thumb.is_empty(),
        };
        next.live.push(row.clone());
        self.commit(next, Some((&row, &entry)), removed)
    }

    pub fn delete(&mut self, ids: BTreeSet<u64>) -> io::Result<()> {
        self.note.clear();
        self.recover()?;
        self.delete_selected(ids)
    }

    fn delete_selected(&mut self, ids: BTreeSet<u64>) -> io::Result<()> {
        let mut next = self.index.clone();
        let removed = Self::remove_from(&mut next, &ids);
        if removed.is_empty() {
            return Ok(());
        }
        self.commit(next, None, removed)
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.delete(
            self.rows()
                .iter()
                .filter(|row| !row.starred)
                .map(|row| row.id)
                .collect(),
        )
    }

    pub fn star(&mut self, id: u64) -> io::Result<()> {
        self.note.clear();
        self.recover()?;
        let mut next = self.index.clone();
        if let Some(row) = next.live.iter_mut().find(|row| row.id == id) {
            row.starred = !row.starred;
            self.commit(next, None, Vec::new())?;
        }
        Ok(())
    }

    pub fn resize(&mut self, limit: u64, skip_starred: bool) -> io::Result<()> {
        self.limit = limit;
        self.skip_starred = skip_starred;
        self.note.clear();
        self.recover()?;
        self.delete_selected(self.plan(0).0)?;
        if self.used() > limit && self.note.is_empty() {
            self.note = FULL.into();
        }
        Ok(())
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::super::codec::classify;
    use super::*;

    fn insert(store: &mut Store, text: &str) {
        store
            .insert(classify(text.to_owned()), String::new())
            .unwrap();
    }

    #[test]
    fn fifo_and_duplicate_preserve_first_sequence_and_star() {
        let path = tempfile::tempdir().unwrap();
        let mut store = Store::open(&path.path().canonicalize().unwrap(), 15, true).unwrap();
        for text in ["aaa", "bbb", "ccc", "ddd", "eee"] {
            insert(&mut store, text);
        }
        store.star(1).unwrap();
        let seq = store.rows()[0].first_seq;
        insert(&mut store, "aaa");
        assert!(store.rows()[0].starred);
        assert_eq!(store.rows()[0].first_seq, seq);
        assert!(store.rows()[0].last_copied_ms > store.rows()[4].last_copied_ms);
        insert(&mut store, "bbb");
        insert(&mut store, "fff");
        assert_eq!(
            store.rows().iter().map(|r| r.id).collect::<Vec<_>>(),
            [1, 3, 4, 5, 6]
        );
        assert_eq!(store.used(), 15);
    }

    #[test]
    fn infeasible_plan_keeps_old_records() {
        let path = tempfile::tempdir().unwrap();
        let mut store = Store::open(&path.path().canonicalize().unwrap(), 15, true).unwrap();
        for text in ["aaa", "bbb", "ccc", "ddd", "e"] {
            insert(&mut store, text);
        }
        for id in 1..=4 {
            store.star(id).unwrap();
        }
        store.limit = 10;
        insert(&mut store, "ff");
        assert_eq!(store.rows().len(), 5);
        assert_eq!(store.note, FULL);
        store.resize(10, false).unwrap();
        assert!(store.used() <= 10);
    }

    #[test]
    fn reopening_and_corruption_do_not_guess_at_assets() {
        let path = tempfile::tempdir().unwrap();
        let mut store = Store::open(&path.path().canonicalize().unwrap(), 1000, true).unwrap();
        insert(&mut store, "aaa");
        drop(store);
        let store = Store::open(&path.path().canonicalize().unwrap(), 1000, true).unwrap();
        assert_eq!(store.rows()[0].summary, "aaa");
        assert_eq!(
            store.detail(&store.rows()[0], false).unwrap().unwrap(),
            b"aaa"
        );
        let dir = store.dir.clone();
        drop(store);
        fs::write(dir.join(INDEX), b"damaged").unwrap();
        assert!(Store::open(&path.path().canonicalize().unwrap(), 1000, true).is_err());
        assert!(dir.join("txt_1.txt").exists());
    }

    #[test]
    fn transaction_replays_both_sides_of_commit() {
        let path = tempfile::tempdir().unwrap();
        let mut store = Store::open(&path.path().canonicalize().unwrap(), 1000, true).unwrap();
        insert(&mut store, "aaa");
        let mut added = store.rows()[0].clone();
        added.id = 2;
        added.first_seq = 2;
        let removed = store.rows().to_vec();
        let generation = store.index.generation + 1;
        let txn = Transaction {
            generation,
            added: vec![added.clone()],
            removed: removed.clone(),
        };
        atomic(&store.dir, TXN, &txn.encode()).unwrap();
        create(&store.dir.join("txt_2.txt"), b"bbb").unwrap();
        store.recover().unwrap();
        assert!(!store.dir.join("txt_2.txt").exists());
        assert!(store.dir.join("txt_1.txt").exists());
        atomic(&store.dir, TXN, &txn.encode()).unwrap();
        create(&store.dir.join("txt_2.txt"), b"bbb").unwrap();
        store.index.generation = generation;
        store.index.next_id = 2;
        store.index.live = vec![added];
        store.index.pending = removed;
        atomic(&store.dir, INDEX, &store.index.encode()).unwrap();
        drop(store);
        let store = Store::open(&path.path().canonicalize().unwrap(), 1000, true).unwrap();
        assert_eq!(store.rows()[0].id, 2);
        assert!(!store.dir.join("txt_1.txt").exists());
        assert!(store.dir.join("txt_2.txt").exists());
        assert!(!store.dir.join(TXN).exists());
    }

    #[test]
    fn clear_keeps_star_and_accounts_for_failed_reclamation() {
        let path = tempfile::tempdir().unwrap();
        let mut store = Store::open(&path.path().canonicalize().unwrap(), 1000, false).unwrap();
        insert(&mut store, "aaa");
        insert(&mut store, "bbb");
        store.star(1).unwrap();
        let asset = store.dir.join("txt_2.txt");
        fs::remove_file(&asset).unwrap();
        fs::create_dir(&asset).unwrap();
        store.clear().unwrap();
        assert_eq!(store.rows().iter().map(|r| r.id).collect::<Vec<_>>(), [1]);
        assert_eq!(store.used(), 6);
        assert_eq!(store.note, RECLAIM);
        assert!(asset.is_dir());
        fs::remove_dir(&asset).unwrap();
        drop(store);
        let store = Store::open(&path.path().canonicalize().unwrap(), 1000, false).unwrap();
        assert_eq!(store.used(), 3);
    }

    #[test]
    fn unmanaged_and_linked_directories_are_rejected() {
        let path = tempfile::tempdir().unwrap();
        let managed = path.path().join(MANAGED);
        fs::create_dir(&managed).unwrap();
        fs::write(managed.join("txt_1.txt"), b"user file").unwrap();
        assert!(Store::open(&path.path().canonicalize().unwrap(), 1000, true).is_err());
        assert_eq!(fs::read(managed.join("txt_1.txt")).unwrap(), b"user file");
        #[cfg(unix)]
        {
            let link = path.path().canonicalize().unwrap().join("link");
            std::os::unix::fs::symlink(&managed, &link).unwrap();
            assert!(Store::open(&link, 1000, true).is_err());
        }
    }
}
