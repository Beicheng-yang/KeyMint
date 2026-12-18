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

fn sorted(mut rows: Vec<Row>) -> Vec<Row> {
    rows.sort_unstable_by_key(|row| std::cmp::Reverse((row.last_copied_ms, row.id)));
    rows
}

impl Worker {
    fn publish(&mut self) {
        self.generation += 1;
        let store = &self.store;
        let rows = store.rows();
        let mut recent = Vec::with_capacity(5);
        for row in sorted(rows.to_vec()).into_iter().take(5) {
            let thumb = match store.detail(&row, true) {
                Ok(data) => data.and_then(|b| pixels::decode_png(&b)).map(Arc::new),
                Err(error) => {
                    eprintln!("无法读取近期剪贴板缩略图：{error}");
                    None
                }
            };
            recent.push((row, thumb));
        }
        *self.snapshot.lock().unwrap() = Arc::new(Snapshot {
            generation: self.generation,
            used_bytes: store.used(),
            limit_bytes: store.limit,
            skip_starred: store.skip_starred,
            note: if store.used() > store.limit && store.note.is_empty() {
                "剪贴板空间超出上限。".into()
            } else {
                store.note.clone()
            },
            recent,
            total: rows.len(),
        });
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
        let config = config.clone();
        let (tx, rx) = mpsc::channel::<Job>();
        let (ready, wait) = mpsc::sync_channel(0);
        let snapshot = Arc::new(Mutex::new(Arc::new(Snapshot::default())));
        let output = snapshot.clone();
        thread::Builder::new()
            .name("keymint-clipboard-store".into())
            .spawn(move || {
                let startup = base(&config).and_then(|base| {
                    let limit = capacity.load(Ordering::Relaxed);
                    let mut store = Store::open(&base, limit, config.clipboard_skip_starred)
                        .map_err(|e| e.to_string())?;
                    store
                        .resize(limit, config.clipboard_skip_starred)
                        .map_err(|e| e.to_string())?;
                    Ok(Worker {
                        store,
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
    ) -> Result<mpsc::Receiver<Result<Vec<Row>>>> {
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
                            .is_some_and(|data| {
                                String::from_utf8_lossy(&data)
                                    .to_lowercase()
                                    .contains(&query)
                            }))
                {
                    result.push(row.clone());
                }
            }
            Ok(sorted(result))
        })
    }

    pub fn detail(&self, id: u64) -> Result<mpsc::Receiver<Result<Entry>>> {
        self.call(move |worker| read_entry(&worker.store, id))
    }

    pub fn preview(&self, id: u64) -> Result<mpsc::Receiver<Result<Preview>>> {
        self.call(move |worker| {
            let entry = read_entry(&worker.store, id)?;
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

    pub fn thumbnail(&self, id: u64) -> Result<mpsc::Receiver<Result<Option<pixels::Image>>>> {
        self.call(move |worker| {
            let store = &worker.store;
            let Some(row) = store.rows().iter().find(|row| row.id == id) else {
                return Ok(None);
            };
            Ok(store
                .detail(row, true)
                .map_err(|e| e.to_string())?
                .and_then(|bytes| pixels::decode_png(&bytes)))
        })
    }

    fn mutate(
        &self,
        operation: impl FnOnce(&mut Store) -> std::io::Result<()> + Send + 'static,
    ) -> Result<()> {
        self.job(move |worker| {
            if let Err(error) = operation(&mut worker.store) {
                worker.store.note = format!("无法更新剪贴板历史：{error}");
            }
            worker.publish();
        })
    }

    pub fn star(&self, id: u64) -> Result<()> {
        self.mutate(move |s| s.star(id))
    }

    pub(crate) fn drain(&self, timeout: std::time::Duration) -> Result<()> {
        self.call(|_| Ok(()))?.recv_timeout(timeout)
            .map_err(|_| "等待剪贴板历史保存超时。")?
    }
    pub fn delete(&self, id: u64) -> Result<()> {
        self.mutate(move |s| s.delete([id].into()))
    }
    pub fn clear(&self) -> Result<()> {
        self.mutate(Store::clear)
    }

    pub fn configure(&self, config: Config) -> Result<()> {
        self.call(move |worker| {
            let base = base(&config)?;
            let limit = config.clipboard_limit_mb as u64 * 1024 * 1024;
            let skip = config.clipboard_skip_starred;
            let changed_directory = base != worker.base;
            let replacement = if changed_directory {
                Some(Store::open(&base, limit, skip).map_err(|e| e.to_string())?)
            } else {
                None
            };
            config.save()?;
            if let Some(store) = replacement {
                worker.store = store;
                worker.base = base;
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
