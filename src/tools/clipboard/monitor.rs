use super::codec::{self, pixels, Entry, Kind};
use super::receipt;
use crate::core::win::*;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};

const TEXT: u32 = 13;
const DIB: u32 = 8;
const DIB_V5: u32 = 17;
const DROP: u32 = 15;
const RAW_DIB_MAX: usize = 68 * 1024 * 1024;
const RETRIES: [u64; 4] = [15, 30, 60, 120];

struct Notice {
    sequence: u32,
    foreground: String,
}
enum Command {
    Barrier(mpsc::Sender<()>),
    Read,
    WriteEntry(Entry, Box<dyn FnOnce(Result<u32>) + Send>),
    Write(u32, Vec<u8>, Box<dyn FnOnce(Result<u32>) + Send>),
}
struct Client {
    tx: mpsc::Sender<Command>,
    latest: Arc<Mutex<Option<Notice>>>,
}
static CLIENT: OnceLock<Client> = OnceLock::new();
static SELF_SEQUENCE: AtomicU64 = AtomicU64::new(u64::MAX);
static WRITE_TOKEN: AtomicU64 = AtomicU64::new(0);

struct Formats {
    own: u32,
    exclude: u32,
    ignore: u32,
    history: u32,
    png: u32,
}
impl Formats {
    unsafe fn register() -> Result<Self> {
        let register = |name| {
            let id = RegisterClipboardFormatW(wide(name).as_ptr());
            (id != 0)
                .then_some(id)
                .ok_or_else(|| "无法注册剪贴板格式。".to_string())
        };
        Ok(Self {
            own: register("KeyMint.SelfWrite")?,
            exclude: register("ExcludeClipboardContentFromMonitorProcessing")?,
            ignore: register("Clipboard Viewer Ignore")?,
            history: register("CanIncludeInClipboardHistory")?,
            png: register("PNG")?,
        })
    }
}

pub fn start(limit: Arc<AtomicU64>, ingest: impl Fn(Entry, String) + Send + 'static) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let (ready, wait) = mpsc::sync_channel(0);
    let latest = Arc::new(Mutex::new(None::<Notice>));
    let notices = latest.clone();
    thread::Builder::new()
        .name("keymint-clipboard".into())
        .spawn(move || unsafe {
            let state = Formats::register().and_then(|formats| {
                let owner = CreateWindowExW(
                    0,
                    wide("STATIC").as_ptr(),
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    GetModuleHandleW(null()),
                    null(),
                );
                if owner.is_null() {
                    Err("无法创建后台剪贴板窗口。".into())
                } else {
                    Ok((owner, formats))
                }
            });
            let (owner, formats) = match state {
                Ok(state) => state,
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            if ready.send(Ok(())).is_err() {
                DestroyWindow(owner);
                return;
            }
            let app = std::env::current_exe()
                .ok()
                .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let max_bytes = || (limit.load(Ordering::Relaxed) / 5).min(50 * 1024 * 1024) as usize;
            let complete =
                |origin, format: u32, data: Vec<u8>, done: Box<dyn FnOnce(Result<u32>) + Send>| {
                    let result = write(owner, formats.own, format, &data);
                    let ok = result.is_ok();
                    done(result);
                    if ok {
                        let entry = match format {
                            DIB | DIB_V5 => codec::prepare_write_entry(
                                origin,
                                codec::Format::Dib,
                                &data,
                                max_bytes(),
                            ),
                            TEXT => codec::prepare_write_entry(
                                origin,
                                codec::Format::Text,
                                &data,
                                max_bytes(),
                            ),
                            DROP if origin == codec::WriteOrigin::NewCopy => drop_paths(&data)
                                .map(String::into_bytes)
                                .filter(|main| main.len() <= max_bytes())
                                .map(|main| Entry {
                                    kind: Kind::Files,
                                    main,
                                    thumb: Vec::new(),
                                    color: None,
                                }),
                            _ => None,
                        };
                        if let Some(entry) = entry {
                            ingest(entry, app.clone());
                        }
                    }
                };
            loop {
                let mut msg = zeroed();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                match rx.recv_timeout(Duration::from_millis(30)) {
                    Ok(Command::Barrier(ready)) => {
                        let _ = ready.send(());
                    }
                    Ok(Command::Read) => {
                        let notice = notices.lock().unwrap().take();
                        if let Some(notice) = notice {
                            if let Some((entry, source)) = read(owner, &formats, notice, max_bytes())
                            {
                                ingest(entry, source);
                            }
                        }
                    }
                    Ok(Command::WriteEntry(entry, done)) => match entry_data(entry) {
                        Ok((format, bytes)) => {
                            complete(codec::WriteOrigin::Replay, format, bytes, done)
                        }
                        Err(error) => done(Err(error)),
                    },
                    Ok(Command::Write(format, data, done)) => {
                        complete(codec::WriteOrigin::NewCopy, format, data, done)
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            DestroyWindow(owner);
        })
        .map_err(|e| e.to_string())?;
    wait.recv().map_err(|_| "剪贴板线程未启动。")??;
    CLIENT
        .set(Client { tx, latest })
        .map_err(|_| "剪贴板线程已启动。".into())
}

pub(crate) fn drain(timeout: Duration) -> Result<()> {
    let client = CLIENT.get().ok_or("剪贴板后台线程未启动。")?;
    let (ready, wait) = mpsc::channel();
    client.tx.send(Command::Barrier(ready)).map_err(|_| "剪贴板后台线程已停止。")?;
    wait.recv_timeout(timeout).map_err(|_| "等待剪贴板写入完成超时。".into())
}

unsafe fn process_name(hwnd: HWND) -> Option<String> {
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return None;
    }
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len);
    CloseHandle(process);
    if ok == 0 {
        return None;
    }
    String::from_utf16_lossy(&path[..len as usize])
        .rsplit(['\\', '/'])
        .next()
        .map(str::to_owned)
}

pub unsafe fn notify() {
    if let Some(client) = CLIENT.get() {
        let sequence = GetClipboardSequenceNumber();
        if SELF_SEQUENCE.load(Ordering::Acquire) == sequence as u64 {
            return;
        }
        let foreground = process_name(GetForegroundWindow()).unwrap_or_default();
        let mut pending = client.latest.lock().unwrap();
        if pending
            .replace(Notice {
                sequence,
                foreground,
            })
            .is_none()
            && client.tx.send(Command::Read).is_err()
        {
            eprintln!("剪贴板线程已停止。");
        }
    }
}

struct Open(bool);
impl Open {
    unsafe fn close(mut self) -> Result<()> {
        if CloseClipboard() == 0 {
            return Err("无法关闭剪贴板。".into());
        }
        self.0 = false;
        Ok(())
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        if self.0 && unsafe { CloseClipboard() } == 0 {
            eprintln!("无法关闭剪贴板。");
        }
    }
}

unsafe fn open(owner: HWND, sequence: Option<u32>) -> Result<Open> {
    for delay in RETRIES.into_iter().map(Some).chain([None]) {
        if sequence.is_some_and(|seq| GetClipboardSequenceNumber() != seq) {
            return Err("剪贴板已更新。".into());
        }
        if OpenClipboard(owner) != 0 {
            let guard = Open(true);
            if sequence.is_some_and(|seq| GetClipboardSequenceNumber() != seq) {
                return Err("剪贴板已更新。".into());
            }
            return Ok(guard);
        }
        let error = GetLastError();
        if !matches!(error, 0 | ERROR_ACCESS_DENIED | ERROR_BUSY) {
            return Err(format!("无法打开剪贴板（{error}）。"));
        }
        if let Some(ms) = delay {
            thread::sleep(Duration::from_millis(ms));
        }
    }
    Err("剪贴板正忙，请重试。".into())
}

unsafe fn data<T>(format: u32, max: usize, read: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    let handle = GetClipboardData(format);
    if handle.is_null() {
        return None;
    }
    let size = GlobalSize(handle);
    if size == 0 || size > max {
        return None;
    }
    let pointer = GlobalLock(handle).cast::<u8>();
    if pointer.is_null() {
        return None;
    }
    let value = read(slice::from_raw_parts(pointer, size));
    GlobalUnlock(handle);
    value
}

unsafe fn drop_paths(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP};
    let offset = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    if offset < 20 {
        return None;
    }
    let list = bytes.get(offset..)?;
    if bytes.get(16..20)? != [0; 4] {
        return codec::wide_paths(list).and_then(codec::join_paths);
    }
    if !list.windows(2).any(|ending| ending == [0, 0]) {
        return None;
    }
    let mut paths = Vec::new();
    for raw in list.split(|b| *b == 0) {
        if raw.is_empty() {
            return codec::join_paths(paths);
        }
        let mut dest = vec![0; raw.len()];
        let n = MultiByteToWideChar(
            CP_ACP,
            0,
            raw.as_ptr(),
            raw.len() as i32,
            dest.as_mut_ptr(),
            dest.len() as i32,
        );
        if n == 0 {
            return None;
        }
        paths.push(String::from_utf16(&dest[..n as usize]).ok()?);
    }
    None
}

unsafe fn read(owner: HWND, fmt: &Formats, notice: Notice, max: usize) -> Option<(Entry, String)> {
    let guard = open(owner, Some(notice.sequence)).ok()?;
    let source = GetClipboardOwner();
    if codec::excluded(
        source == owner,
        IsClipboardFormatAvailable(fmt.exclude) != 0 || IsClipboardFormatAvailable(fmt.ignore) != 0,
        (IsClipboardFormatAvailable(fmt.history) != 0).then(|| {
            data(fmt.history, 4096, |b| {
                Some(u32::from_le_bytes(b.get(..4)?.try_into().ok()?))
            })
        }),
    ) {
        return None;
    }
    let formats = if IsClipboardFormatAvailable(DROP) != 0 {
        &[DROP][..]
    } else {
        &[fmt.png, DIB_V5, DIB, TEXT][..]
    };
    let mut copies = Vec::new();
    for &format in formats {
        if IsClipboardFormatAvailable(format) == 0 {
            continue;
        }
        let cap = if matches!(format, DIB | DIB_V5) {
            max.max(RAW_DIB_MAX)
        } else {
            max
        };
        if let Some(bytes) = data(format, cap, |b| {
            let valid = if format == fmt.png {
                pixels::valid_png(b)
            } else if matches!(format, DIB | DIB_V5) {
                pixels::valid_dib(b)
            } else {
                true
            };
            valid.then(|| b.to_vec())
        }) {
            copies.push((format, bytes));
            if format != fmt.png {
                break;
            }
        }
    }
    guard.close().ok()?;
    let entry = if copies.first().is_some_and(|(format, _)| *format == DROP) {
        let (_, bytes) = &copies[0];
        let entry = Entry {
            kind: Kind::Files,
            main: drop_paths(bytes)?.into_bytes(),
            thumb: Vec::new(),
            color: None,
        };
        (entry.main.len() <= max).then_some(entry)?
    } else {
        codec::pick_entry(
            copies.iter().filter_map(|(format, bytes)| {
                let kind = if *format == fmt.png {
                    codec::Format::Png
                } else if matches!(*format, DIB | DIB_V5) {
                    codec::Format::Dib
                } else if *format == TEXT {
                    codec::Format::Text
                } else {
                    return None;
                };
                Some((kind, bytes.as_slice()))
            }),
            max,
        )?
    };
    Some((entry, process_name(source).unwrap_or(notice.foreground)))
}

struct Global(HGLOBAL);
impl Global {
    unsafe fn new(data: &[u8]) -> Result<Self> {
        let mem = GlobalAlloc(GMEM_MOVEABLE, data.len());
        if mem.is_null() {
            return Err("剪贴板内存不足。".into());
        }
        let global = Self(mem);
        let p = GlobalLock(mem).cast::<u8>();
        if p.is_null() {
            return Err("无法准备剪贴板数据。".into());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        GlobalUnlock(mem);
        Ok(global)
    }

    unsafe fn transfer(mut self, format: u32) -> Result<()> {
        if SetClipboardData(format, self.0).is_null() {
            return Err("无法写入剪贴板。".into());
        }
        self.0 = null_mut();
        Ok(())
    }
}
impl Drop for Global {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                GlobalFree(self.0);
            }
        }
    }
}

unsafe fn write(owner: HWND, own: u32, format: u32, bytes: &[u8]) -> Result<u32> {
    let token = WRITE_TOKEN.fetch_add(1, Ordering::Relaxed).to_le_bytes();
    let marker = Global::new(&token)?;
    let asset = Global::new(bytes)?;
    let guard = open(owner, None)?;
    if EmptyClipboard() == 0 {
        return Err("无法清空剪贴板。".into());
    }
    marker.transfer(own)?;
    asset.transfer(format)?;
    let seq_locked = GetClipboardSequenceNumber();
    guard.close()?;
    let seq_after = GetClipboardSequenceNumber();
    receipt::confirm(&SELF_SEQUENCE, seq_locked, seq_after, token, || {
        let guard = open(owner, Some(seq_after)).ok()?;
        if GetClipboardOwner() != owner {
            return None;
        }
        // GlobalAlloc may round the allocation up beyond the eight token bytes.
        let actual = data(own, 4096, |bytes| bytes.get(..token.len())?.try_into().ok())?;
        let verified = GetClipboardSequenceNumber();
        guard.close().ok()?;
        (GetClipboardSequenceNumber() == verified).then_some((verified, actual))
    })
}

fn enqueue(
    format: u32,
    data: Vec<u8>,
    done: impl FnOnce(Result<u32>) + Send + 'static,
) -> Result<()> {
    CLIENT
        .get()
        .ok_or("剪贴板线程未启动。")?
        .tx
        .send(Command::Write(format, data, Box::new(done)))
        .map_err(|_| "剪贴板线程已停止。".into())
}

pub type CopyReply = mpsc::Receiver<Result<u32>>;

pub fn poll_copy(reply: &CopyReply) -> Option<Result<u32>> {
    match reply.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err("剪贴板线程已停止。".into())),
    }
}

fn write_existing(format: u32, data: Vec<u8>) -> Result<CopyReply> {
    let (send, recv) = mpsc::channel();
    enqueue(format, data, move |result| {
        let _ = send.send(result);
    })?;
    Ok(recv)
}

pub fn write_text(text: &[u16]) -> Result<CopyReply> {
    write_existing(TEXT, text.iter().flat_map(|c| c.to_le_bytes()).collect())
}

pub fn write_dib(bytes: Vec<u8>) -> Result<CopyReply> {
    write_existing(DIB, bytes)
}

pub fn write_files(paths: &[&str]) -> Result<CopyReply> {
    write_existing(DROP, encode_dropfiles(paths.iter().copied())?)
}

fn encode_dropfiles<'a>(paths: impl Iterator<Item = &'a str>) -> Result<Vec<u8>> {
    let mut bytes = vec![0; 20];
    bytes[0] = 20;
    bytes[16] = 1;
    let mut count = 0usize;
    for path in paths {
        if path.is_empty() || path.contains('\0') {
            return Err("文件路径无效。".into());
        }
        bytes.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        count += 1;
    }
    if count == 0 {
        return Err("文件路径为空。".into());
    }
    bytes.extend([0, 0]);
    Ok(bytes)
}

pub fn write_entry(entry: Entry, done: impl FnOnce(Result<u32>) + Send + 'static) -> Result<()> {
    CLIENT
        .get()
        .ok_or("剪贴板线程未启动。")?
        .tx
        .send(Command::WriteEntry(entry, Box::new(done)))
        .map_err(|_| "剪贴板线程已停止。".into())
}

fn entry_data(entry: Entry) -> Result<(u32, Vec<u8>)> {
    let (format, bytes) = match entry.kind {
        Kind::Image => (
            DIB,
            pixels::dib(&pixels::decode_png(&entry.main).ok_or("图片无法解码。")?),
        ),
        Kind::Files => {
            let paths = std::str::from_utf8(&entry.main).map_err(|_| "文件记录损坏。")?;
            (DROP, encode_dropfiles(paths.split('\n')).map_err(|_| "文件记录损坏。")?)
        }
        _ => {
            let text = std::str::from_utf8(&entry.main).map_err(|_| "文本记录损坏。")?;
            (
                TEXT,
                text.encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            )
        }
    };
    Ok((format, bytes))
}
