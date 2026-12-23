//! 灵键快速剪辑：动态加载 Windows Media Foundation 的 Source Reader 底层封装。
//! 作者：yangyang
//!
//! 约束：
//! - 只从 System32 动态加载 `mfplat.dll` / `mfreadwrite.dll`，不产生任何静态导入；
//! - 所有 COM 接口均按 Windows SDK 头文件窄化声明，只暴露读取媒体所需的最小方法；
//! - COM 对象、`MFShutdown`、`CoUninitialize`、`FreeLibrary` 的释放顺序由宿主线程结构体字段顺序保证。
//! - 手写 `PROPVARIANT` 与 vtable 布局带 x64 尺寸静态断言（当前目标 Win10 x64）；i686 需改用 SDK 目标类型。

#![cfg(windows)]

use super::reader::{classify_mf_hresult, MediaError};
use std::ffi::c_void;
use std::mem::{size_of, transmute_copy};
use std::path::Path;
use windows_sys::core::GUID;
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    System::{
        Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
        LibraryLoader::{GetProcAddress, LoadLibraryExW},
    },
};

const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_NOSOCKET: u32 = 1;
const LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG: u32 = 0x0000_0800;
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;
const MAX_READ_SAMPLE_ATTEMPTS: u32 = 1024;

const MF_SOURCE_READERF_ERROR: u32 = 0x1;
const MF_SOURCE_READERF_ENDOFSTREAM: u32 = 0x2;
const MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED: u32 = 0x10;
const MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED: u32 = 0x20;
const MF_SOURCE_READERF_STREAMTICK: u32 = 0x100;

const MF_E_PLATFORM_NOT_INITIALIZED: u32 = 0xC00D_36B0;
const MF_E_INVALIDSTREAMNUMBER: u32 = 0xC00D_36B3;
const MF_E_INVALIDMEDIATYPE: u32 = 0xC00D_36B4;
const MF_E_NO_MORE_TYPES: u32 = 0xC00D_36B9;
const MF_E_INVALID_FILE_FORMAT: u32 = 0xC00D_36BE;
const MF_E_UNSUPPORTED_SCHEME: u32 = 0xC00D_36C3;
const MF_E_UNSUPPORTED_BYTESTREAM_TYPE: u32 = 0xC00D_36C4;
const MF_E_NO_SAMPLE_TIMESTAMP: u32 = 0xC00D_36C8;
const MF_E_INVALID_STREAM_DATA: u32 = 0xC00D_36CB;
const MF_E_NOT_FOUND: u32 = 0xC00D_36D5;
const MF_E_INVALID_POSITION: u32 = 0xC00D_36E5;
const MF_E_CANNOT_PARSE_BYTESTREAM: u32 = 0xC00D_36F0;
const MF_E_END_OF_STREAM: u32 = 0xC00D_3E84;
const MF_E_TOPO_CODEC_NOT_FOUND: u32 = 0xC00D_5212;
const HR_FILE_NOT_FOUND: u32 = 0x8007_0002;
const HR_PATH_NOT_FOUND: u32 = 0x8007_0003;
const HR_ACCESS_DENIED: u32 = 0x8007_0005;
const HR_MOD_NOT_FOUND: u32 = 0x8007_007E;

// Media Foundation GUID 常量（与 Windows SDK 严格一致）
pub(super) const MF_MT_MAJOR_TYPE: GUID = GUID::from_u128(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
pub(super) const MF_MT_SUBTYPE: GUID = GUID::from_u128(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
pub(super) const MF_MT_FRAME_SIZE: GUID = GUID::from_u128(0x1652c33d_d6b2_4012_b834_72030849a37d);
pub(super) const MF_MT_FRAME_RATE: GUID = GUID::from_u128(0xc459a2e8_3d2c_4e44_b132_fee5156c7bb0);
pub(super) const MF_MT_PIXEL_ASPECT_RATIO: GUID =
    GUID::from_u128(0xc6376a1e_8d0a_4027_be45_6d9a0ad39bb6);
pub(super) const MF_MT_DEFAULT_STRIDE: GUID = GUID::from_u128(0x644b4e48_1e02_4516_b0eb_c01ca9d49ac6);
pub(super) const MF_MT_YUV_MATRIX: GUID = GUID::from_u128(0x3e23d450_2c75_4d25_a00e_b91670d12327);
pub(super) const MF_MT_VIDEO_NOMINAL_RANGE: GUID =
    GUID::from_u128(0xc21b8ee5_b956_4071_8daf_325edf5cab11);
pub(super) const MF_MT_VIDEO_ROTATION: GUID =
    GUID::from_u128(0xc380465d_2271_428c_9b83_ecea3b4a85c1);
pub(super) const MF_MT_MINIMUM_DISPLAY_APERTURE: GUID =
    GUID::from_u128(0xd7388766_18fe_48c6_a177_ee894867c8c4);
pub(super) const MF_MT_GEOMETRIC_APERTURE: GUID =
    GUID::from_u128(0x66758743_7e5f_400d_980a_aa8596c85696);
pub(super) const MF_MT_AUDIO_NUM_CHANNELS: GUID =
    GUID::from_u128(0x37e48bf5_645e_4c5b_89de_ada9e29b696a);
pub(super) const MF_MT_AUDIO_SAMPLES_PER_SECOND: GUID =
    GUID::from_u128(0x5faeeae7_0290_4c31_9e8a_c534f68d9dba);
pub(super) const MF_MT_AUDIO_BITS_PER_SAMPLE: GUID =
    GUID::from_u128(0xf2deb57f_40fa_4764_aa33_ed4f2d1ff669);
pub(super) const MF_MT_AUDIO_BLOCK_ALIGNMENT: GUID =
    GUID::from_u128(0x322de230_9eeb_43bd_ab7a_ff412251541d);
pub(super) const MF_MT_AUDIO_AVG_BYTES_PER_SECOND: GUID =
    GUID::from_u128(0x1aab75c8_cfef_451c_ab95_ac034b8e1731);
pub(super) const MF_PD_DURATION: GUID = GUID::from_u128(0x6c990d33_bb8e_477a_8598_0d5d96fcd88a);
pub(super) const MF_SOURCE_READER_DISABLE_DXVA: GUID =
    GUID::from_u128(0xaa456cfd_3943_4a1e_a77d_1838c0ea2e35);
pub(super) const MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING: GUID =
    GUID::from_u128(0xfb394f3d_ccf1_42ee_bbb3_f9b845d5681d);

pub(super) const MFMEDIA_TYPE_VIDEO: GUID =
    GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
pub(super) const MFMEDIA_TYPE_AUDIO: GUID =
    GUID::from_u128(0x73647561_0000_0010_8000_00aa00389b71);
pub(super) const MFVIDEO_FORMAT_NV12: GUID =
    GUID::from_u128(0x3231564e_0000_0010_8000_00aa00389b71);
pub(super) const MFVIDEO_FORMAT_H264: GUID =
    GUID::from_u128(0x34363248_0000_0010_8000_00aa00389b71);
pub(super) const MFVIDEO_FORMAT_HEVC: GUID =
    GUID::from_u128(0x43564548_0000_0010_8000_00aa00389b71);
pub(super) const MFVIDEO_FORMAT_RGB32: GUID =
    GUID::from_u128(0x00000016_0000_0010_8000_00aa00389b71);
pub(super) const MFAUDIO_FORMAT_PCM: GUID =
    GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
pub(super) const MFAUDIO_FORMAT_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
pub(super) const MFAUDIO_FORMAT_AAC: GUID =
    GUID::from_u128(0x00001610_0000_0010_8000_00aa00389b71);

pub(super) const MF_SOURCE_READER_MEDIASOURCE: u32 = 0xFFFF_FFFF;

const GUID_NULL: GUID = GUID::from_u128(0);
const VT_I8: u16 = 20;
const VT_UI8: u16 = 21;
const VT_I4: u16 = 3;
const VT_UI4: u16 = 19;

pub(super) fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

pub(super) fn video_codec_name(subtype: &GUID) -> String {
    if guid_eq(subtype, &MFVIDEO_FORMAT_H264) {
        return "H264".to_string();
    }
    if guid_eq(subtype, &MFVIDEO_FORMAT_HEVC) {
        return "HEVC".to_string();
    }
    if guid_eq(subtype, &MFVIDEO_FORMAT_RGB32) {
        return "RGB32".to_string();
    }
    let bytes = subtype.data1.to_le_bytes();
    if bytes.iter().all(|byte| byte.is_ascii_graphic()) {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{:08X}", subtype.data1)
    }
}

pub(super) fn audio_codec_name(subtype: &GUID) -> String {
    if guid_eq(subtype, &MFAUDIO_FORMAT_AAC) {
        "AAC".to_string()
    } else if guid_eq(subtype, &MFAUDIO_FORMAT_PCM) {
        "PCM".to_string()
    } else if guid_eq(subtype, &MFAUDIO_FORMAT_FLOAT) {
        "F32".to_string()
    } else {
        format!("0x{:08X}", subtype.data1)
    }
}

fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn detail(context: &str, hr: i32) -> String {
    format!("{context}（HRESULT 0x{:08X}）", hr as u32)
}

fn check_hr(hr: i32, context: &str) -> Result<(), MediaError> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(MediaError::Corrupt(detail(context, hr)))
    }
}

// ── COM 窄化声明 ────────────────────────────────────────────────────────────

#[repr(C)]
struct IUnknownVtbl {
    _query_interface: usize,
    _add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

// IMFAttributes / IMFMediaType 前 33 槽完全一致（MediaType 追加的 GetMajorType 等本模块不使用）。
#[repr(C)]
struct IMFAttributesVtbl {
    base: IUnknownVtbl,                               // 0..=2
    _slot_3_get_item: usize,                          // 3
    _slot_4_get_item_type: usize,                     // 4
    _slot_5_compare_item: usize,                      // 5
    _slot_6_compare: usize,                           // 6
    get_uint32: unsafe extern "system" fn(*mut c_void, *const GUID, *mut u32) -> i32, // 7
    get_uint64: unsafe extern "system" fn(*mut c_void, *const GUID, *mut u64) -> i32, // 8
    _slot_9_get_double: usize,                        // 9
    get_guid: unsafe extern "system" fn(*mut c_void, *const GUID, *mut GUID) -> i32, // 10
    _slots_11_to_13: [usize; 3],                      // 11..=13
    get_blob_size: unsafe extern "system" fn(*mut c_void, *const GUID, *mut u32) -> i32, // 14
    get_blob:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut u8, u32, *mut u32) -> i32, // 15
    _slots_16_to_20: [usize; 5],                      // 16..=20
    set_uint32: unsafe extern "system" fn(*mut c_void, *const GUID, u32) -> i32, // 21
    set_uint64: unsafe extern "system" fn(*mut c_void, *const GUID, u64) -> i32, // 22
    _slot_23_set_double: usize,                       // 23
    set_guid: unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID) -> i32, // 24
    _slots_25_to_32: [usize; 8],                      // 25..=32
}

#[repr(C)]
struct IMFSampleVtbl {
    attributes: IMFAttributesVtbl,                    // 0..=32
    _slot_33_get_sample_flags: usize,
    _slot_34_set_sample_flags: usize,
    get_sample_time: unsafe extern "system" fn(*mut c_void, *mut i64) -> i32, // 35
    _slot_36_set_sample_time: usize,
    get_sample_duration: unsafe extern "system" fn(*mut c_void, *mut i64) -> i32, // 37
    _slot_38_set_sample_duration: usize,
    get_buffer_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32, // 39
    get_buffer_by_index:
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32, // 40
    convert_to_contiguous_buffer: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32, // 41
    _slots_42_to_44: [usize; 3],
    get_total_length: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32, // 45
}

#[repr(C)]
struct IMFMediaBufferVtbl {
    base: IUnknownVtbl,                               // 0..=2
    lock: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32, // 3
    unlock: unsafe extern "system" fn(*mut c_void) -> i32, // 4
    get_current_length: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32, // 5
    _slot_6_set_current_length: usize,
    get_max_length: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32, // 7
}

#[repr(C)]
struct IMFSourceReaderVtbl {
    base: IUnknownVtbl,                               // 0..=2
    _slot_3_get_stream_selection: usize,
    set_stream_selection: unsafe extern "system" fn(*mut c_void, u32, i32) -> i32, // 4
    get_native_media_type:
        unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32, // 5
    get_current_media_type:
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32, // 6
    set_current_media_type:
        unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut c_void) -> i32, // 7
    set_current_position:
        unsafe extern "system" fn(*mut c_void, *const GUID, *const PropVariant) -> i32, // 8
    read_sample: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        *mut u32,
        *mut u32,
        *mut i64,
        *mut *mut c_void,
    ) -> i32,                                         // 9
    _slot_10_flush: usize,
    _slot_11_get_service_for_stream: usize,
    get_presentation_attribute:
        unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut PropVariant) -> i32, // 12
}

const _: () = {
    assert!(size_of::<IUnknownVtbl>() == 3 * size_of::<usize>());
    assert!(size_of::<IMFAttributesVtbl>() == 33 * size_of::<usize>());
    assert!(size_of::<IMFSampleVtbl>() == 46 * size_of::<usize>());
    assert!(size_of::<IMFMediaBufferVtbl>() == 8 * size_of::<usize>());
    assert!(size_of::<IMFSourceReaderVtbl>() == 13 * size_of::<usize>());
    assert!(size_of::<PropVariant>() == 24);
};

#[repr(C)]
struct PropVariant {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    data: [u64; 2],
}

impl PropVariant {
    fn empty() -> Self {
        Self {
            vt: 0,
            w_reserved1: 0,
            w_reserved2: 0,
            w_reserved3: 0,
            data: [0; 2],
        }
    }

    fn from_i64(value: i64) -> Self {
        let mut variant = Self::empty();
        variant.vt = VT_I8;
        variant.data[0] = value as u64;
        variant
    }

    fn as_i64(&self) -> Option<i64> {
        match self.vt {
            VT_I8 | VT_UI8 => Some(self.data[0] as i64),
            VT_I4 => Some(self.data[0] as u32 as i32 as i64),
            VT_UI4 => Some(self.data[0] as u32 as i64),
            _ => None,
        }
    }
}

struct PropVariantGuard {
    inner: PropVariant,
    clear: FnPropVariantClear,
}

impl PropVariantGuard {
    fn new(clear: FnPropVariantClear) -> Self {
        Self {
            inner: PropVariant::empty(),
            clear,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        self.inner.as_i64()
    }
}

impl Drop for PropVariantGuard {
    fn drop(&mut self) {
        unsafe {
            (self.clear)(&mut self.inner as *mut PropVariant as *mut c_void);
        }
    }
}

struct ComObj(*mut c_void);

impl ComObj {
    unsafe fn from_raw(ptr: *mut c_void, context: &str) -> Result<Self, MediaError> {
        if ptr.is_null() {
            Err(MediaError::Corrupt(format!("{context} 未返回 COM 对象")))
        } else {
            Ok(Self(ptr))
        }
    }

    unsafe fn vtbl<T>(&self) -> &T {
        &*(*(self.0 as *const *const T))
    }

    unsafe fn attrs(&self) -> &IMFAttributesVtbl {
        self.vtbl()
    }
}

impl Drop for ComObj {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                (self.vtbl::<IUnknownVtbl>().release)(self.0);
            }
        }
    }
}

// ── 动态加载与生命周期守卫 ──────────────────────────────────────────────────

type FnMFStartup = unsafe extern "system" fn(u32, u32) -> i32;
type FnMFShutdown = unsafe extern "system" fn() -> i32;
type FnMFCreateAttributes = unsafe extern "system" fn(*mut *mut c_void, u32) -> i32;
type FnMFCreateMediaType = unsafe extern "system" fn(*mut *mut c_void) -> i32;
type FnMFCreateSourceReaderFromURL =
    unsafe extern "system" fn(*const u16, *mut c_void, *mut *mut c_void) -> i32;
type FnPropVariantClear = unsafe extern "system" fn(*mut c_void) -> i32;

struct MfDlls {
    mfplat: HMODULE,
    mfreadwrite: HMODULE,
    ole32: HMODULE,
    startup: FnMFStartup,
    shutdown: FnMFShutdown,
    create_attributes: FnMFCreateAttributes,
    create_media_type: FnMFCreateMediaType,
    create_source_reader_from_url: FnMFCreateSourceReaderFromURL,
    clear_propvariant: FnPropVariantClear,
}

impl MfDlls {
    unsafe fn load() -> Result<Self, MediaError> {
        let mfplat = LoadLibraryExW(
            wide_str("mfplat.dll").as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG,
        );
        if mfplat.is_null() {
            return Err(MediaError::MissingComponent(
                "当前系统缺少 Windows Media Foundation（System32\\mfplat.dll），无法读取视频。"
                    .to_string(),
            ));
        }
        let mfreadwrite = LoadLibraryExW(
            wide_str("mfreadwrite.dll").as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG,
        );
        if mfreadwrite.is_null() {
            FreeLibrary(mfplat);
            return Err(MediaError::MissingComponent(
                "当前系统缺少 Media Foundation Source Reader（System32\\mfreadwrite.dll），无法读取视频。"
                    .to_string(),
            ));
        }
        let ole32 = LoadLibraryExW(
            wide_str("ole32.dll").as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG,
        );
        if ole32.is_null() {
            FreeLibrary(mfreadwrite);
            FreeLibrary(mfplat);
            return Err(MediaError::MissingComponent(
                "当前系统缺少 OLE 属性清理组件（System32\\ole32.dll）。".to_string(),
            ));
        }
        let load_all = (|| -> Result<Self, MediaError> {
            Ok(Self {
                mfplat,
                mfreadwrite,
                ole32,
                startup: sym(mfplat, b"MFStartup\0")?,
                shutdown: sym(mfplat, b"MFShutdown\0")?,
                create_attributes: sym(mfplat, b"MFCreateAttributes\0")?,
                create_media_type: sym(mfplat, b"MFCreateMediaType\0")?,
                create_source_reader_from_url: sym(
                    mfreadwrite,
                    b"MFCreateSourceReaderFromURL\0",
                )?,
                clear_propvariant: sym(ole32, b"PropVariantClear\0")?,
            })
        })();
        if load_all.is_err() {
            FreeLibrary(ole32);
            FreeLibrary(mfreadwrite);
            FreeLibrary(mfplat);
        }
        load_all
    }
}

impl Drop for MfDlls {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.ole32);
            FreeLibrary(self.mfreadwrite);
            FreeLibrary(self.mfplat);
        }
    }
}

unsafe fn sym<T: Copy>(module: HMODULE, name: &[u8]) -> Result<T, MediaError> {
    let Some(proc) = GetProcAddress(module, name.as_ptr()) else {
        let label = String::from_utf8_lossy(&name[..name.len().saturating_sub(1)]);
        return Err(MediaError::MissingComponent(format!(
            "当前系统 Media Foundation 接口不完整，缺少符号 {label}。"
        )));
    };
    debug_assert_eq!(size_of::<T>(), size_of::<usize>());
    let raw = proc as usize;
    Ok(transmute_copy(&raw))
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct MfGuard(Option<FnMFShutdown>);

impl Drop for MfGuard {
    fn drop(&mut self) {
        if let Some(shutdown) = self.0.take() {
            unsafe {
                shutdown();
            }
        }
    }
}

/// 持有当前读取线程的 COM / Media Foundation / DLL 生命周期；字段顺序即析构顺序：
/// `_mf`（MFShutdown）→ `_com`（CoUninitialize）→ `dlls`（FreeLibrary）。
/// 调用方必须保证其所有 SourceReader/COM 对象先于本结构体释放。
pub(super) struct MediaFoundation {
    _mf: MfGuard,
    _com: ComGuard,
    dlls: MfDlls,
}

impl MediaFoundation {
    pub(super) fn start() -> Result<Self, MediaError> {
        let dlls = unsafe { MfDlls::load()? };
        let co_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
        let com = ComGuard(co_hr >= 0);
        if co_hr < 0 && co_hr != RPC_E_CHANGED_MODE {
            return Err(MediaError::MissingComponent(format!(
                "无法初始化媒体读取线程 COM（HRESULT 0x{:08X}）。",
                co_hr as u32
            )));
        }
        let startup_hr = unsafe { (dlls.startup)(MF_VERSION, MFSTARTUP_NOSOCKET) };
        if startup_hr < 0 {
            return Err(MediaError::MissingComponent(format!(
                "无法启动 Media Foundation（HRESULT 0x{:08X}）；当前系统可能缺少媒体功能组件。",
                startup_hr as u32
            )));
        }
        let mf = MfGuard(Some(dlls.shutdown));
        Ok(Self {
            _mf: mf,
            _com: com,
            dlls,
        })
    }
}

// ── 媒体类型封装 ────────────────────────────────────────────────────────────

pub(super) struct MediaType {
    obj: ComObj,
}

impl MediaType {
    pub(super) fn new(mf: &MediaFoundation) -> Result<Self, MediaError> {
        let mut raw = std::ptr::null_mut();
        let hr = unsafe { (mf.dlls.create_media_type)(&mut raw) };
        if hr < 0 {
            return Err(MediaError::MissingComponent(format!(
                "创建 MFMediaType 失败（HRESULT 0x{:08X}）。",
                hr as u32
            )));
        }
        Ok(Self {
            obj: unsafe { ComObj::from_raw(raw, "MFCreateMediaType")? },
        })
    }

    pub(super) fn set_guid(&self, key: &GUID, value: &GUID) -> Result<(), MediaError> {
        let hr = unsafe { (self.obj.attrs().set_guid)(self.obj.0, key, value) };
        check_hr(hr, "设置媒体类型 GUID 属性失败")
    }

    pub(super) fn set_u32(&self, key: &GUID, value: u32) -> Result<(), MediaError> {
        let hr = unsafe { (self.obj.attrs().set_uint32)(self.obj.0, key, value) };
        check_hr(hr, "设置媒体类型 UINT32 属性失败")
    }

    pub(super) fn get_guid(&self, key: &GUID) -> Option<GUID> {
        let mut value = GUID::from_u128(0);
        let hr = unsafe { (self.obj.attrs().get_guid)(self.obj.0, key, &mut value) };
        if hr >= 0 {
            Some(value)
        } else {
            None
        }
    }

    pub(super) fn get_u32(&self, key: &GUID) -> Option<u32> {
        let mut value = 0u32;
        let hr = unsafe { (self.obj.attrs().get_uint32)(self.obj.0, key, &mut value) };
        if hr >= 0 {
            Some(value)
        } else {
            None
        }
    }

    pub(super) fn get_u64(&self, key: &GUID) -> Option<u64> {
        let mut value = 0u64;
        let hr = unsafe { (self.obj.attrs().get_uint64)(self.obj.0, key, &mut value) };
        if hr >= 0 {
            Some(value)
        } else {
            None
        }
    }

    pub(super) fn get_blob(&self, key: &GUID, buf: &mut [u8]) -> Option<u32> {
        let mut size = 0u32;
        let hr = unsafe { (self.obj.attrs().get_blob_size)(self.obj.0, key, &mut size) };
        if hr < 0 || size == 0 || size as usize > buf.len() {
            return None;
        }
        let mut written = 0u32;
        let hr = unsafe {
            (self.obj.attrs().get_blob)(
                self.obj.0,
                key,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut written,
            )
        };
        if hr >= 0 {
            Some(written)
        } else {
            None
        }
    }
}

// ── Source Reader 封装 ──────────────────────────────────────────────────────

pub(super) enum SampleRead {
    EndOfStream,
    StreamTick {
        pts_100ns: i64,
    },
    Sample {
        sample: Sample,
        pts_100ns: i64,
        duration_100ns: i64,
    },
}

pub(super) struct Sample {
    obj: ComObj,
}

impl Sample {
    pub(super) fn lock_contiguous(&self, max_bytes: usize) -> Result<LockedBuffer, MediaError> {
        let vtbl = unsafe { self.obj.vtbl::<IMFSampleVtbl>() };
        let mut buffer_count = 0u32;
        let hr = unsafe { (vtbl.get_buffer_count)(self.obj.0, &mut buffer_count) };
        check_hr(hr, "读取样本缓冲数量失败")?;
        if buffer_count == 0 {
            return Err(MediaError::Corrupt(
                "解码样本不包含任何媒体缓冲。".to_string(),
            ));
        }
        let buffer = if buffer_count == 1 {
            let mut raw = std::ptr::null_mut();
            let hr = unsafe { (vtbl.get_buffer_by_index)(self.obj.0, 0, &mut raw) };
            check_hr(hr, "获取样本首个媒体缓冲失败")?;
            unsafe { ComObj::from_raw(raw, "GetBufferByIndex")? }
        } else {
            // 多缓冲需连续化：先按样本总长度设上限，再决定是否允许 MF 复制。
            let mut total_len = 0u32;
            let hr = unsafe { (vtbl.get_total_length)(self.obj.0, &mut total_len) };
            check_hr(hr, "读取样本总字节数失败")?;
            if total_len == 0 {
                return Err(MediaError::Corrupt(
                    "解码样本总字节数为 0。".to_string(),
                ));
            }
            if total_len as usize > max_bytes {
                return Err(MediaError::Corrupt(format!(
                    "解码样本总字节数 {} 超过上限 {max_bytes}。",
                    total_len
                )));
            }
            let mut raw = std::ptr::null_mut();
            let hr = unsafe { (vtbl.convert_to_contiguous_buffer)(self.obj.0, &mut raw) };
            check_hr(hr, "把解码样本转换为连续缓冲失败")?;
            unsafe { ComObj::from_raw(raw, "ConvertToContiguousBuffer")? }
        };
        let buffer_vtbl = unsafe { buffer.vtbl::<IMFMediaBufferVtbl>() };
        let mut current_len = 0u32;
        let hr = unsafe { (buffer_vtbl.get_current_length)(buffer.0, &mut current_len) };
        if hr < 0 {
            return Err(MediaError::Corrupt(detail(
                "读取样本缓冲有效长度失败",
                hr,
            )));
        }
        let mut max_len = 0u32;
        let hr = unsafe { (buffer_vtbl.get_max_length)(buffer.0, &mut max_len) };
        if hr < 0 {
            return Err(MediaError::Corrupt(detail("读取样本缓冲容量失败", hr)));
        }
        if current_len == 0 {
            return Err(MediaError::Corrupt(
                "解码样本缓冲有效长度为 0。".to_string(),
            ));
        }
        if current_len > max_len || max_len == 0 {
            return Err(MediaError::Corrupt(
                "解码样本缓冲有效长度大于容量或容量为 0。".to_string(),
            ));
        }
        if current_len as usize > max_bytes || max_len as usize > max_bytes {
            return Err(MediaError::Corrupt(format!(
                "解码样本缓冲长度（有效 {} / 容量 {}）超过上限 {max_bytes}。",
                current_len, max_len
            )));
        }
        let mut ptr = std::ptr::null_mut();
        let mut locked_max = 0u32;
        let mut locked_current = 0u32;
        let hr = unsafe {
            (buffer_vtbl.lock)(
                buffer.0,
                &mut ptr,
                &mut locked_max,
                &mut locked_current,
            )
        };
        if hr < 0 {
            return Err(MediaError::Corrupt(detail("锁定解码样本缓冲失败", hr)));
        }
        if ptr.is_null()
            || locked_current == 0
            || locked_current > locked_max
            || locked_current > max_len
            || locked_current as usize > max_bytes
        {
            unsafe {
                (buffer_vtbl.unlock)(buffer.0);
            }
            return Err(MediaError::Corrupt(format!(
                "解码样本 Lock 返回非法有效长度 {}（容量 {}）。",
                locked_current, locked_max
            )));
        }
        Ok(LockedBuffer {
            ptr: ptr as *const u8,
            len: locked_current as usize,
            buffer,
        })
    }
}

pub(super) struct LockedBuffer {
    ptr: *const u8,
    len: usize,
    buffer: ComObj,
}

impl LockedBuffer {
    pub(super) fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for LockedBuffer {
    fn drop(&mut self) {
        unsafe {
            (self.buffer.vtbl::<IMFMediaBufferVtbl>().unlock)(self.buffer.0);
        }
    }
}

pub(super) struct SourceReader {
    obj: ComObj,
    clear_propvariant: FnPropVariantClear,
}

pub(super) enum PositionError {
    InvalidPosition(MediaError),
    Other(MediaError),
}

impl From<PositionError> for MediaError {
    fn from(error: PositionError) -> Self {
        match error {
            PositionError::InvalidPosition(error) | PositionError::Other(error) => error,
        }
    }
}

impl SourceReader {
    pub(super) fn open(
        mf: &MediaFoundation,
        path: &Path,
    ) -> Result<Self, MediaError> {
        let mut attrs_raw = std::ptr::null_mut();
        let hr = unsafe { (mf.dlls.create_attributes)(&mut attrs_raw, 2) };
        if hr < 0 {
            return Err(MediaError::MissingComponent(detail(
                "创建 Source Reader 属性失败",
                hr,
            )));
        }
        let attrs = unsafe { ComObj::from_raw(attrs_raw, "MFCreateAttributes")? };
        let hr = unsafe {
            (attrs.attrs().set_uint32)(attrs.0, &MF_SOURCE_READER_DISABLE_DXVA, 1)
        };
        check_hr(hr, "设置禁用 DXVA 属性失败")?;
        let hr = unsafe {
            (attrs.attrs().set_uint32)(
                attrs.0,
                &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
                0,
            )
        };
        check_hr(hr, "设置禁用视频处理属性失败")?;
        let url = wide_path(path);
        let mut reader_raw = std::ptr::null_mut();
        let hr = unsafe {
            (mf.dlls.create_source_reader_from_url)(url.as_ptr(), attrs.0, &mut reader_raw)
        };
        if hr < 0 {
            return Err(classify_open_error(hr, path));
        }
        Ok(Self {
            obj: unsafe { ComObj::from_raw(reader_raw, "MFCreateSourceReaderFromURL")? },
            clear_propvariant: mf.dlls.clear_propvariant,
        })
    }

    fn vtbl(&self) -> &IMFSourceReaderVtbl {
        unsafe { self.obj.vtbl() }
    }

    pub(super) fn native_media_type(
        &self,
        stream: u32,
    ) -> Result<Option<MediaType>, MediaError> {
        let mut raw = std::ptr::null_mut();
        let hr =
            unsafe { (self.vtbl().get_native_media_type)(self.obj.0, stream, 0, &mut raw) };
        if hr as u32 == MF_E_INVALIDSTREAMNUMBER || hr as u32 == MF_E_NO_MORE_TYPES {
            return Ok(None);
        }
        if hr < 0 {
            return Err(classify_mf_hresult(
                &format!("读取流 {stream} 原始媒体类型失败"),
                hr,
            ));
        }
        Ok(Some(MediaType {
            obj: unsafe { ComObj::from_raw(raw, "GetNativeMediaType")? },
        }))
    }

    pub(super) fn current_media_type(&self, stream: u32) -> Result<MediaType, MediaError> {
        let mut raw = std::ptr::null_mut();
        let hr = unsafe { (self.vtbl().get_current_media_type)(self.obj.0, stream, &mut raw) };
        if hr < 0 {
            return Err(classify_mf_hresult(
                &format!("读取流 {stream} 当前媒体类型失败"),
                hr,
            ));
        }
        Ok(MediaType {
            obj: unsafe { ComObj::from_raw(raw, "GetCurrentMediaType")? },
        })
    }

    pub(super) fn set_stream_selection(
        &self,
        stream: u32,
        selected: bool,
    ) -> Result<(), MediaError> {
        let hr = unsafe {
            (self.vtbl().set_stream_selection)(self.obj.0, stream, i32::from(selected))
        };
        check_hr(hr, &format!("设置流 {stream} 选择状态失败"))
    }

    pub(super) fn set_current_media_type(
        &self,
        stream: u32,
        media_type: &MediaType,
    ) -> Result<(), MediaError> {
        let hr = unsafe {
            (self.vtbl().set_current_media_type)(
                self.obj.0,
                stream,
                std::ptr::null_mut(),
                media_type.obj.0,
            )
        };
        if hr >= 0 {
            return Ok(());
        }
        match hr as u32 {
            MF_E_TOPO_CODEC_NOT_FOUND => Err(MediaError::MissingComponent(detail(
                "缺少可用的解码器组件",
                hr,
            ))),
            MF_E_INVALIDMEDIATYPE => Err(MediaError::Unsupported(detail(
                "解码器不接受请求的输出媒体类型",
                hr,
            ))),
            _ => Err(MediaError::Corrupt(detail(
                &format!("配置流 {stream} 输出媒体类型失败"),
                hr,
            ))),
        }
    }

    pub(super) fn presentation_duration(&self, stream: u32) -> Option<u64> {
        let mut variant = PropVariantGuard::new(self.clear_propvariant);
        let hr = unsafe {
            (self.vtbl().get_presentation_attribute)(
                self.obj.0,
                stream,
                &MF_PD_DURATION,
                &mut variant.inner,
            )
        };
        if hr < 0 {
            return None;
        }
        variant.as_i64().filter(|value| *value > 0).map(|v| v as u64)
    }

    pub(super) fn set_position(&self, time_100ns: i64) -> Result<(), PositionError> {
        let variant = PropVariant::from_i64(time_100ns);
        let hr = unsafe {
            (self.vtbl().set_current_position)(self.obj.0, &GUID_NULL, &variant)
        };
        if hr >= 0 {
            return Ok(());
        }
        let error = classify_mf_hresult("定位媒体位置失败", hr);
        if hr as u32 == MF_E_INVALID_POSITION {
            Err(PositionError::InvalidPosition(error))
        } else {
            Err(PositionError::Other(error))
        }
    }

    pub(super) fn read_sample(
        &self,
        stream: u32,
        media_type_changed: &mut bool,
    ) -> Result<SampleRead, MediaError> {
        *media_type_changed = false;
        for _ in 0..MAX_READ_SAMPLE_ATTEMPTS {
            let mut actual = 0u32;
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut raw = std::ptr::null_mut();
            let hr = unsafe {
                (self.vtbl().read_sample)(
                    self.obj.0,
                    stream,
                    0,
                    &mut actual,
                    &mut flags,
                    &mut timestamp,
                    &mut raw,
                )
            };
            // Preserve the notification even if this read fails before yielding an event.
            *media_type_changed |= flags
                & (MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED
                    | MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED)
                != 0;
            if hr < 0 {
                if hr as u32 == MF_E_END_OF_STREAM {
                    return Ok(SampleRead::EndOfStream);
                }
                return Err(classify_mf_hresult(
                    &format!("读取流 {stream} 样本失败"),
                    hr,
                ));
            }
            let sample = if raw.is_null() {
                None
            } else {
                Some(unsafe { ComObj::from_raw(raw, "ReadSample")? })
            };
            if flags & MF_SOURCE_READERF_ERROR != 0 {
                return Err(MediaError::Corrupt(
                    "Source Reader 报告媒体读取或解码错误。".to_string(),
                ));
            }
            let Some(sample) = sample else {
                if flags & MF_SOURCE_READERF_ENDOFSTREAM != 0 {
                    return Ok(SampleRead::EndOfStream);
                }
                if flags & MF_SOURCE_READERF_STREAMTICK != 0 {
                    return Ok(SampleRead::StreamTick {
                        pts_100ns: timestamp,
                    });
                }
                continue;
            };
            if actual != stream {
                return Err(MediaError::Corrupt(format!(
                    "读取流 {stream} 返回了意外的流索引 {actual}。"
                )));
            }
            let mut sample_time = 0i64;
            let hr_time =
                unsafe { (sample.vtbl::<IMFSampleVtbl>().get_sample_time)(sample.0, &mut sample_time) };
            if hr_time < 0 {
                if hr_time as u32 == MF_E_NO_SAMPLE_TIMESTAMP {
                    return Err(MediaError::Corrupt(format!(
                        "流 {stream} 的解码样本缺少源 PTS。"
                    )));
                }
                return Err(classify_mf_hresult(
                    &format!("读取流 {stream} 样本时间戳失败"),
                    hr_time,
                ));
            }
            let mut duration = 0i64;
            let hr_duration = unsafe {
                (sample.vtbl::<IMFSampleVtbl>().get_sample_duration)(sample.0, &mut duration)
            };
            let duration_100ns = if hr_duration >= 0 {
                duration.max(0)
            } else {
                0
            };
            return Ok(SampleRead::Sample {
                sample: Sample { obj: sample },
                pts_100ns: sample_time,
                duration_100ns,
            });
        }
        Err(MediaError::Corrupt(format!(
            "读取流 {stream} 样本长时间没有进展。"
        )))
    }
}

fn classify_open_error(hr: i32, path: &Path) -> MediaError {
    match hr as u32 {
        HR_FILE_NOT_FOUND | HR_PATH_NOT_FOUND => {
            MediaError::Io(format!("找不到媒体文件：{}", path.display()))
        }
        HR_ACCESS_DENIED => MediaError::Io(format!("无权读取媒体文件：{}", path.display())),
        MF_E_UNSUPPORTED_BYTESTREAM_TYPE | MF_E_UNSUPPORTED_SCHEME => {
            MediaError::Unsupported(detail("Media Foundation 不支持该媒体容器格式", hr))
        }
        MF_E_INVALID_FILE_FORMAT | MF_E_CANNOT_PARSE_BYTESTREAM | MF_E_INVALID_STREAM_DATA => {
            MediaError::Corrupt(detail("媒体文件损坏或无法解析", hr))
        }
        MF_E_PLATFORM_NOT_INITIALIZED | MF_E_NOT_FOUND => {
            MediaError::MissingComponent(detail(
                "Media Foundation 媒体源解析组件不可用",
                hr,
            ))
        }
        HR_MOD_NOT_FOUND => MediaError::MissingComponent(detail(
            "缺少 Media Foundation 媒体源或编解码组件",
            hr,
        )),
        _ => MediaError::Corrupt(detail(
            &format!("打开媒体文件 {} 失败", path.display()),
            hr,
        )),
    }
}
