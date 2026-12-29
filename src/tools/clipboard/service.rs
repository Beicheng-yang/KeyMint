use super::{
    codec::{pixels, Entry, Kind},
    store::{Result, Row, Store},
};
use crate::core::config::Config;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
};

#[derive(Default)]
pub struct Snapshot {
    pub store_id: u64,
    pub generation: u64,
    pub used_bytes: u64,
    pub limit_bytes: u64,
    pub skip_starred: bool,
    pub note: String,
    pub recent: Vec<(Row, Option<Arc<pixels::Image>>)>,
    pub total: usize,
}

pub enum Preview {
    Image(pixels::Image),
    Text(String),
    Color,
}

pub type EntryKey = (u64, u64);
pub type StoreReply<T> = mpsc::Receiver<Result<StoreData<T>>>;

pub struct StoreData<T> {
    pub store_id: u64,
    pub value: T,
}

impl<T> StoreData<T> {
    pub fn into_current(self, store_id: u64) -> Result<T> {
        require_store(store_id, self.store_id)?;
        Ok(self.value)
    }
}

fn require_store(current: u64, requested: u64) -> Result<()> {
    if current != requested {
        return Err("剪贴板历史库已切换。".into());
    }
    Ok(())
}

pub fn space(used: u64, limit: u64) -> String {
    fn bytes(n: u64) -> String {
        match n {
            1_073_741_824.. => format!("{:.1} GB", n as f64 / 1_073_741_824.),
            1_048_576.. => format!("{} MB", n / 1_048_576),
            1024.. => format!("{} KB", n / 1024),
            _ => format!("{n} B"),
        }
    }
    format!("{} / {}", bytes(used), bytes(limit))
}

#[derive(Clone)]
pub struct Library {
    tx: mpsc::Sender<Job>,
    snapshot: Arc<Mutex<Arc<Snapshot>>>,
}
type Job = Box<dyn FnOnce(&mut Worker) + Send>;

struct Worker {
    store: Store,
    store_id: u64,
    base: PathBuf,
    capacity: Arc<AtomicU64>,
    snapshot: Arc<Mutex<Arc<Snapshot>>>,
    generation: u64,
}

fn base(config: &Config) -> Result<PathBuf> {
    let path = &config.clipboard_dir;
    if path == r"%LOCALAPPDATA%\KeyMint\clipboard" {
        let local = std::env::var_os("LOCALAPPDATA").ok_or("无法定位本地应用数据目录。")?;
        Ok(PathBuf::from(local).join("KeyMint").join("clipboard"))
    } else {
        Ok(PathBuf::from(path))
    }
}

const RECENT_LIMIT: usize = 5;

fn recency(row: &Row) -> std::cmp::Reverse<(u64, u64)> {
    std::cmp::Reverse((row.last_copied_ms, row.id))
}

// 托盘只展示前五条，扫描时仅保留行引用，避免复制、排序整个历史库。
fn recent_rows(rows: &[Row]) -> Vec<&Row> {
    let mut recent: Vec<&Row> = Vec::with_capacity(RECENT_LIMIT);
    for row in rows {
        let pos = recent.partition_point(|other| recency(other) < recency(row));
        if pos < RECENT_LIMIT {
            recent.truncate(RECENT_LIMIT - 1);
            recent.insert(pos, row);
        }
    }
    recent
}

impl Worker {
    fn replace_store(&mut self, store: Store, base: PathBuf) {
        self.store = store;
        self.base = base;
        self.store_id += 1;
    }

    fn publish(&mut self) {
        self.generation += 1;
        let store = &self.store;
        let rows = store.rows();
        let used_bytes = store.used();
        let mut recent = Vec::with_capacity(RECENT_LIMIT);
        for row in recent_rows(rows) {
            let thumb = match store.detail(row, true) {
                Ok(data) => data.and_then(|b| pixels::decode_png(&b)).map(Arc::new),
                Err(error) => {
                    eprintln!("无法读取近期剪贴板缩略图：{error}");
                    None
                }
            };
            recent.push((row.clone(), thumb));
        }
        let snapshot = Arc::new(Snapshot {
            store_id: self.store_id,
            generation: self.generation,
            used_bytes,
            limit_bytes: store.limit,
            skip_starred: store.skip_starred,
            note: if used_bytes > store.limit && store.note.is_empty() {
                "剪贴板空间超出上限。".into()
            } else {
                store.note.clone()
            },
            recent,
            total: rows.len(),
        });
        *self.snapshot.lock().unwrap() = snapshot;
    }
}

fn read_entry(store: &Store, id: u64) -> Result<Entry> {
    let row = store
        .rows()
        .iter()
        .find(|row| row.id == id)
        .ok_or("记录已移除。")?;
    let main = store
        .detail(row, false)
        .map_err(|e| e.to_string())?
        .ok_or("历史资产缺失。")?;
    Ok(Entry {
        kind: row.kind,
        main,
        thumb: Vec::new(),
        color: row.color,
    })
}

impl Library {
    pub fn start(config: &Config, capacity: Arc<AtomicU64>) -> Result<Self> {
        let directory = base(config);
        let skip_starred = config.clipboard_skip_starred;
        let (tx, rx) = mpsc::channel::<Job>();
        let (ready, wait) = mpsc::sync_channel(0);
        let snapshot = Arc::new(Mutex::new(Arc::new(Snapshot::default())));
        let output = snapshot.clone();
        thread::Builder::new()
            .name("keymint-clipboard-store".into())
            .spawn(move || {
                let startup = directory.and_then(|base| {
                    let limit = capacity.load(Ordering::Relaxed);
                    let mut store = Store::open(&base, limit, skip_starred)
                        .map_err(|e| e.to_string())?;
                    store
                        .resize(limit, skip_starred)
                        .map_err(|e| e.to_string())?;
                    Ok(Worker {
                        store,
                        store_id: 1,
                        base,
                        capacity,
                        snapshot: output,
                        generation: 0,
                    })
                });
                let mut worker = match startup {
                    Ok(worker) => worker,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                worker.publish();
                if ready.send(Ok(())).is_ok() {
                    for job in rx {
                        job(&mut worker);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        wait.recv().map_err(|_| "剪贴板存储线程未启动。")??;
        Ok(Self { tx, snapshot })
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshot.lock().unwrap().clone()
    }

    fn job(&self, job: impl FnOnce(&mut Worker) + Send + 'static) -> Result<()> {
        self.tx
            .send(Box::new(job))
            .map_err(|_| "剪贴板存储线程已停止。".into())
    }

    fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Worker) -> Result<T> + Send + 'static,
    ) -> Result<mpsc::Receiver<Result<T>>> {
        let (send, recv) = mpsc::channel();
        self.job(move |worker| {
            let _ = send.send(job(worker));
        })?;
        Ok(recv)
    }

    pub fn ingest(&self, entry: Entry, source: String) {
        if let Err(error) = self.job(move |worker| {
            if let Err(error) = worker.store.insert(entry, source) {
                worker.store.note = format!("无法保存剪贴板历史：{error}");
            }
            worker.publish();
        }) {
            eprintln!("{error}");
        }
    }

    pub fn query(
        &self,
        filter: Option<Kind>,
        starred: bool,
        search: String,
    ) -> Result<StoreReply<Vec<Row>>> {
        self.call(move |worker| {
            let query = search.trim().to_lowercase();
            let mut result = Vec::new();
            for row in worker.store.rows() {
                if (starred && !row.starred) || filter.is_some_and(|k| k != row.kind) {
                    continue;
                }
                if query.is_empty()
                    || row.source_app.to_lowercase().contains(&query)
                    || row.summary.to_lowercase().contains(&query)
                    || (row.kind != Kind::Image
                        && worker
                            .store
                            .detail(row, false)
                            .map_err(|e| e.to_string())?
                            .is_some_and(|mut data| {
                                if data.is_ascii() {
                                    data.make_ascii_lowercase();
                                    String::from_utf8_lossy(&data).contains(&query)
                                } else {
                                    String::from_utf8_lossy(&data).to_lowercase().contains(&query)
                                }
                            }))
                {
                    result.push(row.clone());
                }
            }
            result.sort_unstable_by_key(recency);
            Ok(StoreData {
                store_id: worker.store_id,
                value: result,
            })
        })
    }

    fn read<T: Send + 'static>(
        &self,
        (store_id, id): EntryKey,
        read: impl FnOnce(&Store, u64) -> Result<T> + Send + 'static,
    ) -> Result<StoreReply<T>> {
        self.call(move |worker| {
            require_store(worker.store_id, store_id)?;
            Ok(StoreData {
                store_id,
                value: read(&worker.store, id)?,
            })
        })
    }

    pub fn detail(&self, key: EntryKey) -> Result<StoreReply<Entry>> {
        self.read(key, read_entry)
    }

    pub fn preview(&self, key: EntryKey) -> Result<StoreReply<Preview>> {
        self.read(key, |store, id| {
            let entry = read_entry(store, id)?;
            let preview = match entry.kind {
                Kind::Image => {
                    let image = pixels::decode_png(&entry.main).ok_or("无法解码历史图片。")?;
                    Preview::Image(pixels::resized(&image, 800))
                }
                Kind::Color => Preview::Color,
                kind => {
                    let text = String::from_utf8(entry.main).map_err(|_| "历史正文损坏。")?;
                    Preview::Text(if kind == Kind::Files {
                        text.lines()
                            .map(|path| path.rsplit(['\\', '/']).next().unwrap_or(path))
                            .collect::<Vec<_>>()
                            .join("\r\n")
                    } else {
                        text.replace("\r\n", "\n").replace('\n', "\r\n")
                    })
                }
            };
            Ok(preview)
        })
    }

    pub fn thumbnail(&self, key: EntryKey) -> Result<StoreReply<Option<pixels::Image>>> {
        self.read(key, |store, id| {
            let Some(row) = store.rows().iter().find(|row| row.id == id) else {
                return Ok(None);
            };
            Ok(store
                .detail(row, true)
                .map_err(|e| e.to_string())?
                .and_then(|bytes| pixels::decode_png(&bytes)))
        })
    }

    #[cfg(windows)]
    pub fn replay(&self, entry: StoreData<Entry>) -> Result<mpsc::Receiver<Result<u32>>> {
        let (send, recv) = mpsc::channel();
        self.job(move |worker| {
            let done = send.clone();
            let result = entry.into_current(worker.store_id).and_then(|entry| {
                super::monitor::write_entry(entry, move |result| {
                    let _ = done.send(result);
                })
            });
            if let Err(error) = result {
                let _ = send.send(Err(error));
            }
        })?;
        Ok(recv)
    }

    fn mutate(
        &self,
        store_id: u64,
        operation: impl FnOnce(&mut Store) -> std::io::Result<()> + Send + 'static,
    ) -> Result<()> {
        self.job(move |worker| {
            if let Err(error) = require_store(worker.store_id, store_id) {
                eprintln!("{error}");
                return;
            }
            if let Err(error) = operation(&mut worker.store) {
                worker.store.note = format!("无法更新剪贴板历史：{error}");
            }
            worker.publish();
        })
    }

    pub fn star(&self, (store_id, id): EntryKey) -> Result<()> {
        self.mutate(store_id, move |s| s.star(id))
    }

    pub(crate) fn drain(&self, timeout: std::time::Duration) -> Result<()> {
        self.call(|_| Ok(()))?.recv_timeout(timeout)
            .map_err(|_| "等待剪贴板历史保存超时。")?
    }
    pub fn delete(&self, (store_id, id): EntryKey) -> Result<()> {
        self.mutate(store_id, move |s| s.delete([id].into()))
    }
    pub fn clear(&self, store_id: u64) -> Result<()> {
        self.mutate(store_id, Store::clear)
    }

    #[cfg(windows)]
    pub fn configure(&self, config: Config) -> Result<()> {
        self.call(move |worker| {
            let base = base(&config)?;
            let limit = config.clipboard_limit_mb as u64 * 1024 * 1024;
            let skip = config.clipboard_skip_starred;
            let changed_directory = base != worker.base;
            let replacement = if changed_directory {
                // All replays submitted by this worker must finish before replacing its store.
                super::monitor::drain(std::time::Duration::from_secs(2))?;
                Some(Store::open(&base, limit, skip).map_err(|e| e.to_string())?)
            } else {
                None
            };
            config.save()?;
            if let Some(store) = replacement {
                worker.replace_store(store, base);
            }
            worker.capacity.store(limit, Ordering::Release);
            if let Err(error) = worker.store.resize(limit, skip) {
                worker.store.note = format!("设置已保存，无法完成历史淘汰：{error}");
            }
            worker.publish();
            Ok(())
        })?
        .recv()
        .map_err(|_| "剪贴板存储线程已停止。")?
    }
}

#[cfg(test)]
mod tests {
    use super::super::codec::classify;
    use super::*;
    use std::{collections::HashMap, time::Duration};

    #[test]
    fn recent_rows_match_full_sort_including_timestamp_ties() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().canonicalize().unwrap(), 1024, false).unwrap();
        for i in 0..12 {
            store.insert(classify(format!("row {i}")), String::new()).unwrap();
        }
        let mut rows = store.rows().to_vec();
        for row in &mut rows {
            row.last_copied_ms = row.id % 3;
        }
        for len in 0..=rows.len() {
            let mut expected = rows[..len].to_vec();
            expected.sort_unstable_by_key(recency);
            let actual = recent_rows(&rows[..len]);
            assert!(actual.iter().map(|r| r.id).eq(expected.iter().take(5).map(|r| r.id)));
        }
    }

    #[test]
    fn body_search_preserves_unicode_case_folding_and_original_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            clipboard_dir: dir.path().canonicalize().unwrap().to_str().unwrap().into(),
            ..Config::default()
        };
        let library = Library::start(&config, Arc::new(AtomicU64::new(4096))).unwrap();
        for suffix in ["InDEX", "中文 İSTANBUL"] {
            let original = format!("{} {suffix}", "a".repeat(180));
            library.ingest(classify(original.clone()), String::new());
            let query = library.query(None, false, suffix.to_lowercase()).unwrap();
            let found = query.recv().unwrap().unwrap();
            assert_eq!(found.value.len(), 1);
            let key = (found.store_id, found.value[0].id);
            let entry = library.detail(key).unwrap().recv().unwrap().unwrap();
            assert_eq!(entry.value.main, original.as_bytes());
        }
    }

    #[test]
    fn switching_libraries_isolates_equal_row_ids() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let limit = 1024;
        let config = Config {
            clipboard_dir: first
                .path()
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .into(),
            ..Config::default()
        };
        let library = Library::start(&config, Arc::new(AtomicU64::new(limit))).unwrap();
        library.ingest(classify("old text".into()), String::new());
        library.drain(Duration::from_secs(2)).unwrap();
        let first_key = (library.snapshot().store_id, 1);
        let old_entry = library.detail(first_key).unwrap().recv().unwrap().unwrap();
        let old_preview = library.preview(first_key).unwrap().recv().unwrap().unwrap();
        let mut previews = HashMap::from([(first_key, old_preview)]);

        let base = second.path().canonicalize().unwrap();
        library
            .call(move |worker| {
                let store = Store::open(&base, limit, false).map_err(|e| e.to_string())?;
                worker.replace_store(store, base);
                worker.publish();
                Ok(())
            })
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        library.ingest(classify("new text".into()), String::new());
        library.star(first_key).unwrap();
        library.delete(first_key).unwrap();
        assert!(library.detail(first_key).unwrap().recv().unwrap().is_err());
        assert!(library
            .call(move |worker| old_entry.into_current(worker.store_id))
            .unwrap()
            .recv()
            .unwrap()
            .is_err());

        let snapshot = library.snapshot();
        let rows = library
            .query(None, false, String::new())
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(rows.store_id, 2);
        assert_eq!(rows.store_id, snapshot.store_id);
        assert_eq!(rows.value.len(), 1);
        assert!(!rows.value[0].starred);
        let second_key = (rows.store_id, rows.value[0].id);
        assert_eq!(second_key, (2, 1));
        assert!(!previews.contains_key(&second_key));
        assert!(previews
            .remove(&first_key)
            .unwrap()
            .into_current(snapshot.store_id)
            .is_err());
        let preview = library
            .preview(second_key)
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        assert!(
            matches!(preview.into_current(snapshot.store_id), Ok(Preview::Text(text)) if text == "new text")
        );
    }
}
