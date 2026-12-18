//! Everything IPC v2（纯 Rust WM_COPYDATA，零外部 SDK DLL）后台联动客户端。
//! 作者：yangyang

#[cfg(windows)]
use crate::core::win::*;
#[cfg(windows)]
use std::{
    cell::RefCell,
    sync::mpsc,
    time::{Duration, Instant},
};

#[cfg_attr(not(windows), allow(dead_code))]
pub const COPYDATA_QUERY2W: usize = 18;
#[cfg(windows)]
const EVERYTHING_WM_IPC: u32 = WM_USER;
#[cfg(windows)]
const IPC_IS_DB_LOADED: usize = 401;
#[cfg(windows)]
const IPC_IS_DB_BUSY: usize = 402;

#[cfg(windows)]
pub(crate) use startup::{start as start_installed, status as startup_status};

pub const REQUEST_NAME: u32 = 0x0000_0001;
pub const REQUEST_PATH: u32 = 0x0000_0002;
pub const REQUEST_FULL_PATH_AND_FILE_NAME: u32 = 0x0000_0004;
pub const SORT_NAME_ASCENDING: u32 = 1;
pub const FLAG_FOLDER: u32 = 0x0000_0001;
pub const FLAG_DRIVE: u32 = 0x0000_0004;

#[cfg_attr(not(windows), allow(dead_code))]
const MAX_RESULTS: u32 = 30;
const MAX_REPLY_BYTES: u32 = 6 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EverythingItem {
    pub name: String,
    pub parent: String,
    pub full_path: String,
    pub is_dir: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EverythingStatus {
    Idle,
    NotRunning,
    ElevationMismatch,
    Indexing,
    TimeoutOrUnaccepted,
    Empty,
    Results(Vec<EverythingItem>),
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EverythingReply {
    pub gen_id: u64,
    pub status: EverythingStatus,
}

/// 编码 Everything IPC v2 `EVERYTHING_IPC_QUERY2` 请求载荷（7 x u32 + UTF-16 NUL 查询串）。
pub fn encode_query2w(
    reply_hwnd: u32,
    reply_msg: u32,
    query: &str,
    max_results: u32,
    request_flags: u32,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(28 + (query.len() + 1) * 2);
    for field in [
        reply_hwnd,
        reply_msg,
        0u32, // search_flags: 保持 Everything 原生查询语法
        0u32, // offset
        max_results,
        request_flags,
        SORT_NAME_ASCENDING,
    ] {
        buf.extend_from_slice(&field.to_le_bytes());
    }
    for unit in query.encode_utf16().chain([0u16]) {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_len_utf16(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let char_len = read_u32(bytes, *pos)? as usize;
    let byte_len = char_len.checked_mul(2)?;
    let start = pos.checked_add(4)?;
    let end = start.checked_add(byte_len)?;
    let nul_end = end.checked_add(2)?;
    let str_bytes = bytes.get(start..end)?;
    if bytes.get(end..nul_end)? != [0, 0] {
        return None;
    }
    let units: Vec<u16> = str_bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if units.contains(&0) {
        return None;
    }
    *pos = nul_end;
    String::from_utf16(&units).ok()
}

/// 解析 `EVERYTHING_IPC_LIST2` 回包并严格校验计数、偏移与 UTF-16 边界。
pub fn decode_list2(bytes: &[u8]) -> Option<Vec<EverythingItem>> {
    if !(20..=MAX_REPLY_BYTES as usize).contains(&bytes.len()) || bytes.len() % 2 != 0 {
        return None;
    }
    let totitems = read_u32(bytes, 0)?;
    let numitems = read_u32(bytes, 4)? as usize;
    let offset = read_u32(bytes, 8)? as usize;
    let request_flags = read_u32(bytes, 12)?;
    let _sort_type = read_u32(bytes, 16)?;

    if numitems > MAX_RESULTS as usize
        || offset.checked_add(numitems)? > totitems as usize
        || request_flags & !(REQUEST_NAME | REQUEST_PATH | REQUEST_FULL_PATH_AND_FILE_NAME) != 0
    {
        return None;
    }
    let table_end = 20usize.checked_add(numitems.checked_mul(8)?)?;
    if table_end > bytes.len() {
        return None;
    }

    let mut items = Vec::with_capacity(numitems);
    let mut spans = Vec::with_capacity(numitems);
    for idx in 0..numitems {
        let entry_off = 20 + idx * 8;
        let flags = read_u32(bytes, entry_off)?;
        let data_offset = read_u32(bytes, entry_off + 4)? as usize;
        if data_offset < table_end || data_offset >= bytes.len() || data_offset % 2 != 0 {
            return None;
        }
        let mut pos = data_offset;
        let mut name = if request_flags & REQUEST_NAME != 0 {
            Some(read_len_utf16(bytes, &mut pos)?)
        } else {
            None
        };
        let mut parent = if request_flags & REQUEST_PATH != 0 {
            Some(read_len_utf16(bytes, &mut pos)?)
        } else {
            None
        };
        let full_path = if request_flags & REQUEST_FULL_PATH_AND_FILE_NAME != 0 {
            read_len_utf16(bytes, &mut pos)?
        } else {
            let n = name.as_deref()?;
            let p = parent.as_deref()?;
            if p.is_empty() {
                n.to_string()
            } else {
                format!("{}\\{}", p.trim_end_matches(['\\', '/']), n)
            }
        };

        let (split_parent, split_name) = match full_path.rsplit_once(['\\', '/']) {
            Some((p, n)) if !n.is_empty() => (p, n),
            _ => ("", full_path.as_str()),
        };
        let name = name.take().unwrap_or_else(|| split_name.to_string());
        let parent = parent.take().unwrap_or_else(|| split_parent.to_string());
        let is_dir = (flags & (FLAG_FOLDER | FLAG_DRIVE)) != 0;
        spans.push(data_offset..pos);
        items.push(EverythingItem {
            name,
            parent,
            full_path,
            is_dir,
        });
    }
    spans.sort_unstable_by_key(|span| span.start);
    if spans.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return None;
    }
    Some(items)
}

#[cfg(windows)]
const WORKER_CLASS: &str = "KeyMint.EverythingIPC";
#[cfg(windows)]
const WM_APP_WAKE: u32 = WM_APP + 1;

#[cfg(windows)]
struct WorkerState {
    active: bool,
    expected: Option<(u32, Instant)>,
    received: Option<Vec<EverythingItem>>,
}

#[cfg(windows)]
struct Query<'a>(&'a RefCell<WorkerState>);

#[cfg(windows)]
impl Drop for Query<'_> {
    fn drop(&mut self) {
        self.0.replace(WorkerState { active: false, expected: None, received: None });
    }
}

#[cfg(windows)]
unsafe extern "system" fn worker_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WM_COPYDATA {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WorkerState>;
        let (Some(cell), Some(cds)) = (ptr.as_ref(), (l as *const COPYDATASTRUCT).as_ref()) else {
            return 0;
        };
        let Ok(mut state) = cell.try_borrow_mut() else {
            return 0;
        };
        if !state.expected.is_some_and(|(id, deadline)| cds.dwData == id as usize && Instant::now() < deadline)
            || cds.lpData.is_null()
            || !(20..=MAX_REPLY_BYTES).contains(&cds.cbData)
        {
            return 0;
        }
        state.expected = None;
        let bytes = std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cds.cbData as usize);
        state.received = decode_list2(bytes);
        return isize::from(state.received.is_some());
    }
    DefWindowProcW(hwnd, msg, w, l)
}

#[cfg(windows)]
pub struct EverythingClient {
    tx: mpsc::Sender<(u64, String)>,
    rx: mpsc::Receiver<EverythingReply>,
    worker_hwnd: HWND,
}

#[cfg(windows)]
impl EverythingClient {
    pub fn start(notify_hwnd: HWND, notify_msg: u32) -> Result<Self> {
        let (tx, req_rx) = mpsc::channel::<(u64, String)>();
        let (resp_tx, rx) = mpsc::channel::<EverythingReply>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize>>(0);

        let notify_raw = notify_hwnd as isize;
        std::thread::Builder::new()
            .name("keymint-everything".into())
            .spawn(move || unsafe {
                let notify_hwnd = notify_raw as HWND;
                if let Err(err) = crate::ui::shell::register(WORKER_CLASS, Some(worker_proc)) {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
                let worker_hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    wide(WORKER_CLASS).as_ptr(),
                    wide("").as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    GetModuleHandleW(null()),
                    null(),
                );
                if worker_hwnd.is_null() {
                    let _ = ready_tx.send(Err("无法创建 Everything IPC 接收窗口。".into()));
                    return;
                }
                if ChangeWindowMessageFilterEx(worker_hwnd, WM_COPYDATA, MSGFLT_ALLOW, null_mut()) == 0 {
                    let err = std::io::Error::last_os_error();
                    DestroyWindow(worker_hwnd);
                    let _ = ready_tx.send(Err(format!("无法接收 Everything 搜索回包：{err}")));
                    return;
                }
                let state = Box::new(RefCell::new(WorkerState { active: false, expected: None, received: None }));
                SetWindowLongPtrW(worker_hwnd, GWLP_USERDATA, (&*state as *const RefCell<WorkerState>) as isize);
                if ready_tx.send(Ok(worker_hwnd as isize)).is_err() {
                    DestroyWindow(worker_hwnd);
                    return;
                }

                let mut seq: u32 = 1;
                loop {
                    let mut latest = match req_rx.recv() {
                        Ok(item) => item,
                        Err(_) => break,
                    };
                    while let Ok(newer) = req_rx.try_recv() {
                        latest = newer;
                    }
                    let (gen_id, query) = latest;
                    let status = if query.trim().is_empty() {
                        EverythingStatus::Idle
                    } else {
                        seq = seq.wrapping_add(1).max(1);
                        query_once(worker_hwnd, &state, seq, &query)
                    };
                    let _ = resp_tx.send(EverythingReply { gen_id, status });
                    PostMessageW(notify_hwnd, notify_msg, 0, 0);
                }

                SetWindowLongPtrW(worker_hwnd, GWLP_USERDATA, 0);
                DestroyWindow(worker_hwnd);
            })
            .map_err(|e| format!("无法启动 Everything 后台线程：{e}"))?;

        let raw_hwnd = ready_rx.recv().map_err(|_| "Everything 线程启动失败。")??;
        Ok(Self {
            tx,
            rx,
            worker_hwnd: raw_hwnd as HWND,
        })
    }

    pub fn query(&self, gen_id: u64, text: String) {
        let _ = self.tx.send((gen_id, text));
        unsafe {
            PostMessageW(self.worker_hwnd, WM_APP_WAKE, 0, 0);
        }
    }

    pub fn poll(&self) -> Option<EverythingReply> {
        let mut latest = None;
        while let Ok(reply) = self.rx.try_recv() {
            latest = Some(reply);
        }
        latest
    }
}

#[cfg(windows)]
unsafe fn probe_ipc(target: HWND, code: usize) -> Option<usize> {
    let mut out = 0usize;
    SetLastError(0);
    let ok = SendMessageTimeoutW(
        target,
        EVERYTHING_WM_IPC,
        code,
        0,
        SMTO_ABORTIFHUNG,
        250,
        &mut out,
    );
    (ok != 0).then_some(out)
}

#[cfg(windows)]
unsafe fn server_window() -> HWND {
    FindWindowW(wide("EVERYTHING_TASKBAR_NOTIFICATION").as_ptr(), null())
}

#[cfg(windows)]
unsafe fn query_once(
    worker_hwnd: HWND,
    state: &RefCell<WorkerState>,
    msg_id: u32,
    query: &str,
) -> EverythingStatus {
    let et_hwnd = server_window();
    if et_hwnd.is_null() {
        return EverythingStatus::NotRunning;
    }

    let deadline = Instant::now() + Duration::from_millis(1250);
    {
        let Ok(mut state) = state.try_borrow_mut() else {
            return EverythingStatus::TimeoutOrUnaccepted;
        };
        if state.active {
            return EverythingStatus::TimeoutOrUnaccepted;
        }
        state.active = true;
        state.expected = Some((msg_id, deadline));
    }
    let guard = Query(state);

    let mut payload = encode_query2w(
        worker_hwnd as usize as u32,
        msg_id,
        query,
        MAX_RESULTS,
        REQUEST_NAME | REQUEST_PATH | REQUEST_FULL_PATH_AND_FILE_NAME,
    );
    let cds = COPYDATASTRUCT {
        dwData: COPYDATA_QUERY2W,
        cbData: payload.len() as u32,
        lpData: payload.as_mut_ptr().cast(),
    };

    SetLastError(0);
    let mut send_result = 0usize;
    let ok = SendMessageTimeoutW(
        et_hwnd,
        WM_COPYDATA,
        worker_hwnd as usize,
        (&cds as *const COPYDATASTRUCT) as isize,
        SMTO_ABORTIFHUNG,
        250,
        &mut send_result,
    );
    if ok == 0 {
        let err = GetLastError();
        return if err == ERROR_ACCESS_DENIED {
            EverythingStatus::ElevationMismatch
        } else {
            EverythingStatus::TimeoutOrUnaccepted
        };
    }

    if send_result != 0 {
        let mut msg = zeroed();
        while state.borrow().expected.is_some() && Instant::now() < deadline {
            while Instant::now() < deadline && PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if state.borrow().expected.is_none() {
                break;
            }
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(25) as u32;
            MsgWaitForMultipleObjects(0, null(), 0, remaining.max(1), QS_ALLINPUT);
        }
    }

    let received = state.borrow_mut().received.take();
    drop(guard);
    if let Some(items) = received {
        if items.is_empty() {
            EverythingStatus::Empty
        } else {
            EverythingStatus::Results(items)
        }
    } else {
        // 未收到回包时进一步探测数据库是否正在加载或繁忙
        let loaded = probe_ipc(et_hwnd, IPC_IS_DB_LOADED);
        let busy = probe_ipc(et_hwnd, IPC_IS_DB_BUSY);
        if loaded == Some(0) || busy == Some(1) {
            EverythingStatus::Indexing
        } else {
            EverythingStatus::TimeoutOrUnaccepted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_len_utf16(buf: &mut Vec<u8>, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        buf.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }

    fn build_list2(flags_and_items: &[(u32, &str, &str, &str)], request_flags: u32) -> Vec<u8> {
        let num = flags_and_items.len() as u32;
        let mut header = Vec::new();
        header.extend_from_slice(&num.to_le_bytes()); // totitems
        header.extend_from_slice(&num.to_le_bytes()); // numitems
        header.extend_from_slice(&0u32.to_le_bytes()); // offset
        header.extend_from_slice(&request_flags.to_le_bytes());
        header.extend_from_slice(&SORT_NAME_ASCENDING.to_le_bytes());

        let table_start = header.len();
        let data_start = table_start + flags_and_items.len() * 8;
        let mut table = Vec::new();
        let mut data = Vec::new();

        for &(flags, name, path, full) in flags_and_items {
            let offset = (data_start + data.len()) as u32;
            table.extend_from_slice(&flags.to_le_bytes());
            table.extend_from_slice(&offset.to_le_bytes());
            if request_flags & REQUEST_NAME != 0 {
                push_len_utf16(&mut data, name);
            }
            if request_flags & REQUEST_PATH != 0 {
                push_len_utf16(&mut data, path);
            }
            if request_flags & REQUEST_FULL_PATH_AND_FILE_NAME != 0 {
                push_len_utf16(&mut data, full);
            }
        }
        header.extend_from_slice(&table);
        header.extend_from_slice(&data);
        header
    }

    #[test]
    fn encodes_query2w_header_and_utf16_payload() {
        let raw = encode_query2w(
            0x1234,
            99,
            "报告.pdf",
            30,
            REQUEST_NAME | REQUEST_PATH | REQUEST_FULL_PATH_AND_FILE_NAME,
        );
        assert_eq!(read_u32(&raw, 0), Some(0x1234));
        assert_eq!(read_u32(&raw, 4), Some(99));
        assert_eq!(read_u32(&raw, 8), Some(0));
        assert_eq!(read_u32(&raw, 12), Some(0));
        assert_eq!(read_u32(&raw, 16), Some(30));
        assert_eq!(read_u32(&raw, 20), Some(7));
        assert_eq!(read_u32(&raw, 24), Some(1));
        let units: Vec<u16> = raw[28..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(units, "报告.pdf\0".encode_utf16().collect::<Vec<u16>>());
    }

    #[test]
    fn decodes_valid_list2_with_folder_and_file_flags() {
        let buf = build_list2(
            &[
                (FLAG_FOLDER, "项目文档", r"D:\Work", r"D:\Work\项目文档"),
                (0x0002, "预算.xlsx", r"D:\Work\项目文档", r"D:\Work\项目文档\预算.xlsx"),
            ],
            REQUEST_NAME | REQUEST_PATH | REQUEST_FULL_PATH_AND_FILE_NAME,
        );
        let items = decode_list2(&buf).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "项目文档");
        assert_eq!(items[0].parent, r"D:\Work");
        assert!(items[0].is_dir);
        assert_eq!(items[1].full_path, r"D:\Work\项目文档\预算.xlsx");
        assert!(!items[1].is_dir);

        // 也兼容仅请求 FULL_PATH_AND_FILE_NAME 的回包
        let full_only = build_list2(
            &[(0, "", "", r"C:\Temp\note.txt")],
            REQUEST_FULL_PATH_AND_FILE_NAME,
        );
        let parsed = decode_list2(&full_only).unwrap();
        assert_eq!(parsed[0].name, "note.txt");
        assert_eq!(parsed[0].parent, r"C:\Temp");
    }

    #[test]
    fn rejects_truncated_or_out_of_bounds_list2_buffers() {
        assert!(decode_list2(&[0u8; 19]).is_none());

        let valid = build_list2(
            &[(0, "a.txt", r"C:\", r"C:\a.txt")],
            REQUEST_FULL_PATH_AND_FILE_NAME,
        );
        // 截断尾部 UTF-16
        assert!(decode_list2(&valid[..valid.len() - 4]).is_none());

        // data_offset 越界
        let mut bad_offset = valid.clone();
        bad_offset[24..28].copy_from_slice(&(valid.len() as u32 + 100).to_le_bytes());
        assert!(decode_list2(&bad_offset).is_none());

        // numitems 越界
        let mut bad_num = valid.clone();
        bad_num[4..8].copy_from_slice(&999u32.to_le_bytes());
        assert!(decode_list2(&bad_num).is_none());

        // data_offset 指向表头内部
        let mut overlap = valid;
        overlap[24..28].copy_from_slice(&4u32.to_le_bytes());
        assert!(decode_list2(&overlap).is_none());
    }

    #[test]
    fn rejects_invalid_utf16_and_overlapping_item_data() {
        let mut invalid = build_list2(&[(0, "", "", "a")], REQUEST_FULL_PATH_AND_FILE_NAME);
        invalid[32..34].copy_from_slice(&0xd800u16.to_le_bytes());
        assert!(decode_list2(&invalid).is_none());

        let mut overlap = build_list2(
            &[(0, "", "", "a"), (0, "", "", "b")],
            REQUEST_FULL_PATH_AND_FILE_NAME,
        );
        let first = read_u32(&overlap, 24).unwrap();
        overlap[32..36].copy_from_slice(&first.to_le_bytes());
        assert!(decode_list2(&overlap).is_none());
    }
}

#[cfg(windows)]
mod startup {
    use crate::{app::system, core::{binding::local_absolute, win::*}};
    use std::{path::Path, sync::atomic::{AtomicBool, AtomicU8, Ordering}, time::Duration};
    use windows_sys::Win32::System::Registry::*;

    const APP_PATH: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\Everything.exe";
    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    static STATE: AtomicU8 = AtomicU8::new(0);
    static STARTED: AtomicBool = AtomicBool::new(false);

    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0); }
        }
    }

    impl Key {
        unsafe fn open(parent: HKEY, subkey: &str, view: u32) -> Option<Self> {
            let mut handle = null_mut();
            if RegOpenKeyExW(parent, wide(subkey).as_ptr(), 0, KEY_READ | view, &mut handle) != ERROR_SUCCESS {
                return None;
            }
            Some(Self(handle))
        }

        unsafe fn get(&self, name: Option<&str>) -> Option<String> {
            let name = name.map(wide);
            let name = name.as_ref().map_or(null(), |name| name.as_ptr());
            let mut size = 0;
            let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
            if RegGetValueW(self.0, null(), name, flags, null_mut(), null_mut(), &mut size) != ERROR_SUCCESS
                || !(2..=65_536).contains(&size)
            {
                return None;
            }
            let mut value = vec![0u16; (size as usize).div_ceil(2)];
            if RegGetValueW(self.0, null(), name, flags, null_mut(), value.as_mut_ptr().cast(), &mut size) != ERROR_SUCCESS
                || size % 2 != 0
            {
                return None;
            }
            let slice = &value[..size as usize / 2];
            let slice = slice.strip_suffix(&[0])?;
            if slice.contains(&0) {
                return None;
            }
            String::from_utf16(slice).ok()
        }
    }

    fn program(path: &str) -> Option<String> {
        let path = path.trim().trim_matches('"');
        let file = Path::new(path);
        (local_absolute(path)
            && file.file_name().is_some_and(|name| name.eq_ignore_ascii_case("Everything.exe"))
            && file.is_file())
            .then(|| path.to_owned())
    }

    fn display_icon(value: &str) -> &str {
        match value.trim().strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').map_or("", |(path, _)| path),
            None => value.rsplit_once(',').filter(|(_, index)| index.trim().parse::<i32>().is_ok())
                .map_or(value, |(path, _)| path),
        }
    }

    unsafe fn from_uninstall(root: HKEY, view: u32) -> Option<String> {
        let uninstall = Key::open(root, UNINSTALL, view)?;
        for i in 0.. {
            let mut key = [0u16; 256];
            let mut len = key.len() as u32;
            let status = RegEnumKeyExW(uninstall.0, i, key.as_mut_ptr(), &mut len, null_mut(), null_mut(), null_mut(), null_mut());
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if status == ERROR_MORE_DATA {
                continue;
            }
            if status != ERROR_SUCCESS {
                break;
            }
            let name = String::from_utf16_lossy(&key[..len as usize]);
            let Some(item) = Key::open(uninstall.0, &name, view) else { continue };
            let Some(title) = item.get(Some("DisplayName")) else { continue };
            let title = title.trim().to_ascii_lowercase();
            if title != "everything"
                && !title.strip_prefix("everything ").is_some_and(|suffix| suffix.starts_with(|ch: char| ch.is_ascii_digit()))
            {
                continue;
            }
            let location = item.get(Some("InstallLocation")).and_then(|base| {
                let path = Path::new(base.trim_matches('"')).join("Everything.exe");
                path.to_str().and_then(program)
            });
            if let Some(found) = location.or_else(|| item.get(Some("DisplayIcon")).and_then(|icon| program(display_icon(&icon)))) {
                return Some(found);
            }
        }
        None
    }

    unsafe fn installed() -> Option<String> {
        let views = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().flat_map(|root| {
            [KEY_WOW64_64KEY, KEY_WOW64_32KEY].into_iter().map(move |view| (root, view))
        });
        if let Some(found) = views.clone().find_map(|(root, view)| {
            Key::open(root, APP_PATH, view)?.get(None).and_then(|path| program(&path))
        }) {
            return Some(found);
        }
        if let Some(found) = views.clone().find_map(|(root, view)| from_uninstall(root, view)) {
            return Some(found);
        }
        use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86};
        [FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86].iter().find_map(|id| {
            let dir = crate::app::security::known_folder(id).ok()?;
            let exe = dir.join("Everything").join("Everything.exe");
            exe.to_str().and_then(program)
        })
    }

    fn running() -> bool {
        unsafe { !super::server_window().is_null() }
    }

    pub(crate) fn status() -> &'static str {
        if running() {
            return "已检测到 Everything";
        }
        match STATE.load(Ordering::Relaxed) {
            0 => "正在检测 Everything…",
            1 => "未检测到本机 Everything",
            2 => "已检测到 Everything",
            _ => "已检测到 Everything，未能自动启动",
        }
    }

    pub(crate) fn start(launch: bool) {
        if STARTED.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Err(error) = std::thread::Builder::new().name("keymint-everything-startup".into()).spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            if running() {
                STATE.store(2, Ordering::Relaxed);
                return;
            }
            let Some(exe) = (unsafe { installed() }) else {
                STATE.store(1, Ordering::Relaxed);
                return;
            };
            let launched = !launch || running() || unsafe {
                system::launch(null_mut(), &exe, Some("-startup"))
            }.map_err(|error| eprintln!("{error}")).is_ok();
            STATE.store(if launched { 2 } else { 3 }, Ordering::Relaxed);
        }) {
            STATE.store(1, Ordering::Relaxed);
            eprintln!("无法启动 Everything 检测线程：{error}");
        }
    }
}
