//! 动态加载 Windows Media Foundation 的 MP4 (NV12 H.264 + AAC) 编码器。
//! 严禁任何 mfplat.dll / mfreadwrite.dll 静态或延迟导入，兼容 Win10 1809/22H2 及无 MF 的 N 版系统。
//! 作者：yangyang

use crate::core::config::RecordQuality;

/// 根据分辨率、帧率与画质档位计算目标 H.264 平均码率（bps）。
pub fn mp4_bitrate(width: i32, height: i32, fps: u32, quality: RecordQuality) -> u32 {
    let pixels = f64::from(width.max(2)) * f64::from(height.max(2));
    let scale_1080p = (pixels / (1920.0 * 1080.0)).clamp(0.25, 2.5);
    let fps_scale = (f64::from(fps.max(15)) / 30.0).clamp(0.7, 1.6);
    let base_1080p30 = match quality {
        RecordQuality::Standard => 3_500_000.0,
        RecordQuality::Hd => 7_000_000.0,
        RecordQuality::Original => 14_000_000.0,
    };
    (base_1080p30 * scale_1080p * fps_scale).round().clamp(1_500_000.0, 24_000_000.0) as u32
}

/// 将 top-down BGRA 图像转换为 top-down NV12（BT.709 Studio Range: Y 16..235, UV 16..240）。
/// 调用方须保证 `width` 与 `height` 均为偶数。
pub fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, nv12: &mut [u8]) {
    debug_assert!(width % 2 == 0 && height % 2 == 0);
    let y_plane_len = width * height;
    debug_assert!(bgra.len() >= y_plane_len * 4);
    debug_assert!(nv12.len() >= y_plane_len * 3 / 2);

    let (y_plane, uv_plane) = nv12.split_at_mut(y_plane_len);
    let row_bytes = width * 4;

    for by in 0..(height / 2) {
        let y0 = by * 2;
        let y1 = y0 + 1;
        let src_row0 = &bgra[y0 * row_bytes..(y0 + 1) * row_bytes];
        let src_row1 = &bgra[y1 * row_bytes..(y1 + 1) * row_bytes];
        let (dst_y0, dst_y1) = y_plane[y0 * width..(y1 + 1) * width].split_at_mut(width);
        let dst_uv = &mut uv_plane[by * width..(by + 1) * width];

        for bx in 0..(width / 2) {
            let x0 = bx * 2;
            let x1 = x0 + 1;

            let p00 = x0 * 4;
            let p10 = x1 * 4;

            let b00 = i32::from(src_row0[p00]);
            let g00 = i32::from(src_row0[p00 + 1]);
            let r00 = i32::from(src_row0[p00 + 2]);

            let b10 = i32::from(src_row0[p10]);
            let g10 = i32::from(src_row0[p10 + 1]);
            let r10 = i32::from(src_row0[p10 + 2]);

            let b01 = i32::from(src_row1[p00]);
            let g01 = i32::from(src_row1[p00 + 1]);
            let r01 = i32::from(src_row1[p00 + 2]);

            let b11 = i32::from(src_row1[p10]);
            let g11 = i32::from(src_row1[p10 + 1]);
            let r11 = i32::from(src_row1[p10 + 2]);

            dst_y0[x0] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
            dst_y0[x1] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
            dst_y1[x0] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
            dst_y1[x1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

            let ar = (r00 + r10 + r01 + r11 + 2) >> 2;
            let ag = (g00 + g10 + g01 + g11 + 2) >> 2;
            let ab = (b00 + b10 + b01 + b11 + 2) >> 2;

            let u = (((-26 * ar - 86 * ag + 112 * ab + 128) >> 8) + 128).clamp(16, 240) as u8;
            let v = (((112 * ar - 102 * ag - 10 * ab + 128) >> 8) + 128).clamp(16, 240) as u8;

            dst_uv[x0] = u;
            dst_uv[x1] = v;
        }
    }
}

#[cfg(windows)]
pub mod win_mp4 {
    use super::*;
    use crate::core::win::*;
    use std::{ffi::c_void, mem::transmute_copy, path::PathBuf};
    use windows::core::GUID;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED,
    };

    const MF_VERSION: u32 = 0x0002_0070;
    const MFSTARTUP_NOSOCKET: u32 = 1;
    const LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG: u32 = 0x0000_0800;

    // Media Foundation GUID 常量（与 Windows SDK 严格一致）
    const MF_MT_MAJOR_TYPE: GUID = GUID::from_u128(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
    const MF_MT_SUBTYPE: GUID = GUID::from_u128(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
    const MF_MT_AVG_BITRATE: GUID = GUID::from_u128(0x20332624_fb0d_4d9e_bd0d_cbf6786c102e);
    const MF_MT_INTERLACE_MODE: GUID = GUID::from_u128(0xe2724bb8_e676_4806_b4b2_a8d6efb44ccd);
    const MF_MT_FRAME_SIZE: GUID = GUID::from_u128(0x1652c33d_d6b2_4012_b834_72030849a37d);
    const MF_MT_FRAME_RATE: GUID = GUID::from_u128(0xc459a2e8_3d2c_4e44_b132_fee5156c7bb0);
    const MF_MT_PIXEL_ASPECT_RATIO: GUID = GUID::from_u128(0xc6376a1e_8d0a_4027_be45_6d9a0ad39bb6);
    const MF_MT_DEFAULT_STRIDE: GUID = GUID::from_u128(0x644b4e48_1e02_4516_b0eb_c01ca9d49ac6);
    const MF_MT_YUV_MATRIX: GUID = GUID::from_u128(0x3e23d450_2c75_4d25_a00e_b91670d12327);
    const MF_MT_VIDEO_NOMINAL_RANGE: GUID = GUID::from_u128(0xc21b8ee5_b956_4071_8daf_325edf5cab11);
    const MF_MT_MPEG2_PROFILE: GUID = GUID::from_u128(0xad76a80b_2d5c_4e0b_b375_64e520137036);
    const MF_MT_AUDIO_NUM_CHANNELS: GUID = GUID::from_u128(0x37e48bf5_645e_4c5b_89de_ada9e29b696a);
    const MF_MT_AUDIO_SAMPLES_PER_SECOND: GUID = GUID::from_u128(0x5faeeae7_0290_4c31_9e8a_c534f68d9dba);
    const MF_MT_AUDIO_AVG_BYTES_PER_SECOND: GUID = GUID::from_u128(0x1aab75c8_cfef_451c_ab95_ac034b8e1731);
    const MF_MT_AUDIO_BLOCK_ALIGNMENT: GUID = GUID::from_u128(0x322de230_9eeb_43bd_ab7a_ff412251541d);
    const MF_MT_AUDIO_BITS_PER_SAMPLE: GUID = GUID::from_u128(0xf2deb57f_40fa_4764_aa33_ed4f2d1ff669);
    const MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION: GUID =
        GUID::from_u128(0x7632f0e6_9538_4d61_acda_ea29c8c14456);
    const MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS: GUID =
        GUID::from_u128(0xa634a91c_822b_41b9_a494_4de4643612b0);
    const MF_SINK_WRITER_DISABLE_THROTTLING: GUID =
        GUID::from_u128(0x08b845d8_2b74_4afe_9d53_be16d2d5ae4f);

    const MF_MEDIA_TYPE_VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
    const MF_MEDIA_TYPE_AUDIO: GUID = GUID::from_u128(0x73647561_0000_0010_8000_00aa00389b71);
    const MF_VIDEO_FORMAT_H264: GUID = GUID::from_u128(0x34363248_0000_0010_8000_00aa00389b71);
    const MF_VIDEO_FORMAT_NV12: GUID = GUID::from_u128(0x3231564e_0000_0010_8000_00aa00389b71);
    const MF_AUDIO_FORMAT_AAC: GUID = GUID::from_u128(0x00001610_0000_0010_8000_00aa00389b71);
    const MF_AUDIO_FORMAT_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

    // 窄 COM Vtable 定义（与 Windows SDK mfobjects.h / mfreadwrite.h 严格对齐）
    #[repr(C)]
    struct IUnknownVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IMFAttributesVtbl {
        base: IUnknownVtbl,
        _slots_3_to_20: [usize; 18],
        set_uint32: unsafe extern "system" fn(*mut c_void, *const GUID, u32) -> i32,
        set_uint64: unsafe extern "system" fn(*mut c_void, *const GUID, u64) -> i32,
        _set_double: usize,
        set_guid: unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID) -> i32,
    }

    #[repr(C)]
    struct IMFMediaBufferVtbl {
        base: IUnknownVtbl,
        lock: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32,
        unlock: unsafe extern "system" fn(*mut c_void) -> i32,
        _get_current_length: usize,
        set_current_length: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    }

    #[repr(C)]
    struct IMFSampleVtbl {
        attributes: IMFAttributesVtbl,
        _slots_25_to_34: [usize; 10], // IMFAttributes 共 30 个槽(3..32)，上面已覆盖 3..24，此处补齐 25..34 (含 GetSampleFlags/SetSampleFlags)
        _get_sample_time: usize,
        set_sample_time: unsafe extern "system" fn(*mut c_void, i64) -> i32,
        _get_sample_duration: usize,
        set_sample_duration: unsafe extern "system" fn(*mut c_void, i64) -> i32,
        _get_buffer_count: usize,
        _get_buffer_by_index: usize,
        _convert_to_contiguous: usize,
        add_buffer: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IMFSinkWriterVtbl {
        base: IUnknownVtbl,
        add_stream: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> i32,
        set_input_media_type:
            unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> i32,
        begin_writing: unsafe extern "system" fn(*mut c_void) -> i32,
        write_sample: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32,
        _send_stream_tick: usize,
        _place_marker: usize,
        _notify_end_of_segment: usize,
        _flush: usize,
        finalize: unsafe extern "system" fn(*mut c_void) -> i32,
    }

    struct ComObj(*mut c_void);

    impl ComObj {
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

    type FnMFStartup = unsafe extern "system" fn(u32, u32) -> i32;
    type FnMFShutdown = unsafe extern "system" fn() -> i32;
    type FnMFCreateMediaType = unsafe extern "system" fn(*mut *mut c_void) -> i32;
    type FnMFCreateSample = unsafe extern "system" fn(*mut *mut c_void) -> i32;
    type FnMFCreateMemoryBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;
    type FnMFCreateAttributes = unsafe extern "system" fn(*mut *mut c_void, u32) -> i32;
    type FnMFCreateSinkWriterFromURL =
        unsafe extern "system" fn(*const u16, *mut c_void, *mut c_void, *mut *mut c_void) -> i32;

    struct MfDlls {
        mfplat: HMODULE,
        mfreadwrite: HMODULE,
        startup: FnMFStartup,
        shutdown: FnMFShutdown,
        create_media_type: FnMFCreateMediaType,
        create_sample: FnMFCreateSample,
        create_memory_buffer: FnMFCreateMemoryBuffer,
        create_attributes: FnMFCreateAttributes,
        create_sink_writer_from_url: FnMFCreateSinkWriterFromURL,
    }

    impl MfDlls {
        unsafe fn load() -> Result<Self> {
            let mfplat = LoadLibraryExW(
                wide("mfplat.dll").as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG,
            );
            if mfplat.is_null() {
                return Err("当前系统缺少 Windows Media Foundation 组件（可切换 GIF 格式录屏）。".into());
            }
            let mfreadwrite = LoadLibraryExW(
                wide("mfreadwrite.dll").as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32_FLAG,
            );
            if mfreadwrite.is_null() {
                FreeLibrary(mfplat);
                return Err("当前系统缺少 Media Foundation SinkWriter 组件（可切换 GIF 格式录屏）。".into());
            }
            unsafe fn sym<T: Copy>(module: HMODULE, name: &[u8]) -> Result<T> {
                let proc = GetProcAddress(module, name.as_ptr());
                if let Some(p) = proc {
                    debug_assert_eq!(size_of::<T>(), size_of::<usize>());
                    let raw = p as usize;
                    Ok(transmute_copy(&raw))
                } else {
                    Err("当前系统 Media Foundation 接口版本不完整（可切换 GIF 格式录屏）。".into())
                }
            }
            let load_all = (|| -> Result<Self> {
                Ok(Self {
                    mfplat,
                    mfreadwrite,
                    startup: sym(mfplat, b"MFStartup\0")?,
                    shutdown: sym(mfplat, b"MFShutdown\0")?,
                    create_media_type: sym(mfplat, b"MFCreateMediaType\0")?,
                    create_sample: sym(mfplat, b"MFCreateSample\0")?,
                    create_memory_buffer: sym(mfplat, b"MFCreateMemoryBuffer\0")?,
                    create_attributes: sym(mfplat, b"MFCreateAttributes\0")?,
                    create_sink_writer_from_url: sym(
                        mfreadwrite,
                        b"MFCreateSinkWriterFromURL\0",
                    )?,
                })
            })();
            if load_all.is_err() {
                FreeLibrary(mfreadwrite);
                FreeLibrary(mfplat);
            }
            load_all
        }
    }

    impl Drop for MfDlls {
        fn drop(&mut self) {
            unsafe {
                FreeLibrary(self.mfreadwrite);
                FreeLibrary(self.mfplat);
            }
        }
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

    fn hr(code: i32, ctx: &str) -> Result<()> {
        if code >= 0 {
            Ok(())
        } else {
            Err(format!("{ctx}（HRESULT 0x{:08X}）", code as u32))
        }
    }

    fn pack_u32(hi: u32, lo: u32) -> u64 {
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// 线程独占的 Media Foundation MP4 写入器（严格 Drop 顺序：释放 COM 对象 → MFShutdown → CoUninitialize → FreeLibrary）。
    pub struct Mp4Writer {
        writer: Option<ComObj>,
        video_stream: u32,
        audio_stream: Option<u32>,
        width: usize,
        height: usize,
        fps: u32,
        nv12_buf: Vec<u8>,
        last_video_pts: Option<i64>,
        last_audio_pts: Option<i64>,
        temp_path: PathBuf,
        final_path: PathBuf,
        _mf: MfGuard,
        _com: ComGuard,
        dlls: MfDlls,
    }

    impl Mp4Writer {
        pub unsafe fn open(
            temp_path: PathBuf,
            final_path: PathBuf,
            width: i32,
            height: i32,
            fps: u32,
            quality: RecordQuality,
            with_audio: bool,
        ) -> Result<Self> {
            let dlls = MfDlls::load()?;
            let co_hr = CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32);
            // S_OK (0) 或 S_FALSE (1) 均表示需配对 CoUninitialize；RPC_E_CHANGED_MODE (0x80010106) 则不应调用
            let com = ComGuard(co_hr >= 0);
            if co_hr < 0 && co_hr != 0x8001_0106_u32 as i32 {
                return Err(format!("无法初始化编码线程 COM（0x{:08X}）。", co_hr as u32));
            }
            hr((dlls.startup)(MF_VERSION, MFSTARTUP_NOSOCKET), "无法启动 Media Foundation")?;
            let mf = MfGuard(Some(dlls.shutdown));

            let bitrate = mp4_bitrate(width, height, fps, quality);
            let setup = match Self::init_writer(
                &dlls,
                &temp_path,
                width as u32,
                height as u32,
                fps,
                bitrate,
                with_audio,
                true,
            ) {
                Ok(v) => v,
                Err(_) => {
                    let _ = std::fs::remove_file(&temp_path);
                    Self::init_writer(
                        &dlls,
                        &temp_path,
                        width as u32,
                        height as u32,
                        fps,
                        bitrate,
                        with_audio,
                        false,
                    )
                    .map_err(|err| {
                        let _ = std::fs::remove_file(&temp_path);
                        format!("无法初始化 MP4 H.264 编码器（可切换 GIF 录屏）：{err}")
                    })?
                }
            };

            let yuv_len = (width as usize) * (height as usize) * 3 / 2;
            Ok(Self {
                writer: Some(setup.0),
                video_stream: setup.1,
                audio_stream: setup.2,
                width: width as usize,
                height: height as usize,
                fps: fps.max(1),
                nv12_buf: vec![0u8; yuv_len],
                last_video_pts: None,
                last_audio_pts: None,
                temp_path,
                final_path,
                _mf: mf,
                _com: com,
                dlls,
            })
        }

        unsafe fn init_writer(
            dlls: &MfDlls,
            temp_path: &PathBuf,
            w: u32,
            h: u32,
            fps: u32,
            bitrate: u32,
            with_audio: bool,
            enable_hw: bool,
        ) -> Result<(ComObj, u32, Option<u32>)> {
            let mut attrs_raw = null_mut();
            hr((dlls.create_attributes)(&mut attrs_raw, 2), "创建编码属性失败")?;
            let attrs = ComObj(attrs_raw);
            hr(
                (attrs.attrs().set_uint32)(
                    attrs.0,
                    &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                    u32::from(enable_hw),
                ),
                "设置硬件加速属性失败",
            )?;
            hr(
                (attrs.attrs().set_uint32)(attrs.0, &MF_SINK_WRITER_DISABLE_THROTTLING, 1),
                "设置写入节流属性失败",
            )?;

            let url = wide(&temp_path.display().to_string());
            let mut writer_raw = null_mut();
            hr(
                (dlls.create_sink_writer_from_url)(
                    url.as_ptr(),
                    null_mut(),
                    attrs.0,
                    &mut writer_raw,
                ),
                "创建 MP4 SinkWriter 失败",
            )?;
            let writer = ComObj(writer_raw);
            let w_vtbl = writer.vtbl::<IMFSinkWriterVtbl>();

            // 视频输出轨 (H.264)
            let v_out = Self::new_media_type(dlls)?;
            let va = v_out.attrs();
            hr((va.set_guid)(v_out.0, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO), "v_out major")?;
            hr((va.set_guid)(v_out.0, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_H264), "v_out subtype")?;
            hr((va.set_uint32)(v_out.0, &MF_MT_AVG_BITRATE, bitrate), "v_out bitrate")?;
            hr((va.set_uint32)(v_out.0, &MF_MT_INTERLACE_MODE, 2), "v_out interlace")?;
            hr((va.set_uint32)(v_out.0, &MF_MT_MPEG2_PROFILE, 77), "v_out h264 profile")?;
            hr((va.set_uint64)(v_out.0, &MF_MT_FRAME_SIZE, pack_u32(w, h)), "v_out size")?;
            hr((va.set_uint64)(v_out.0, &MF_MT_FRAME_RATE, pack_u32(fps, 1)), "v_out fps")?;
            hr(
                (va.set_uint64)(v_out.0, &MF_MT_PIXEL_ASPECT_RATIO, pack_u32(1, 1)),
                "v_out par",
            )?;

            let mut video_stream = 0u32;
            hr(
                (w_vtbl.add_stream)(writer.0, v_out.0, &mut video_stream),
                "添加 H.264 视频轨失败",
            )?;

            // 视频输入轨 (top-down NV12)
            let v_in = Self::new_media_type(dlls)?;
            let via = v_in.attrs();
            hr((via.set_guid)(v_in.0, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO), "v_in major")?;
            hr((via.set_guid)(v_in.0, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_NV12), "v_in subtype")?;
            hr((via.set_uint32)(v_in.0, &MF_MT_DEFAULT_STRIDE, w), "v_in stride")?;
            hr((via.set_uint32)(v_in.0, &MF_MT_INTERLACE_MODE, 2), "v_in interlace")?;
            hr((via.set_uint32)(v_in.0, &MF_MT_YUV_MATRIX, 1), "v_in bt709")?;
            hr((via.set_uint32)(v_in.0, &MF_MT_VIDEO_NOMINAL_RANGE, 2), "v_in studio range")?;
            hr((via.set_uint64)(v_in.0, &MF_MT_FRAME_SIZE, pack_u32(w, h)), "v_in size")?;
            hr((via.set_uint64)(v_in.0, &MF_MT_FRAME_RATE, pack_u32(fps, 1)), "v_in fps")?;
            hr(
                (via.set_uint64)(v_in.0, &MF_MT_PIXEL_ASPECT_RATIO, pack_u32(1, 1)),
                "v_in par",
            )?;
            hr(
                (w_vtbl.set_input_media_type)(writer.0, video_stream, v_in.0, null_mut()),
                "设置 NV12 输入格式失败",
            )?;

            let audio_stream = if with_audio {
                let a_out = Self::new_media_type(dlls)?;
                let aa = a_out.attrs();
                hr((aa.set_guid)(a_out.0, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO), "a_out major")?;
                hr((aa.set_guid)(a_out.0, &MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_AAC), "a_out subtype")?;
                hr((aa.set_uint32)(a_out.0, &MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000), "a_out rate")?;
                hr((aa.set_uint32)(a_out.0, &MF_MT_AUDIO_NUM_CHANNELS, 2), "a_out ch")?;
                hr((aa.set_uint32)(a_out.0, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16), "a_out bits")?;
                hr((aa.set_uint32)(a_out.0, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000), "a_out bps")?;
                hr(
                    (aa.set_uint32)(a_out.0, &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29),
                    "a_out level",
                )?;

                let mut stream_idx = 0u32;
                hr(
                    (w_vtbl.add_stream)(writer.0, a_out.0, &mut stream_idx),
                    "添加 AAC 音轨失败",
                )?;

                let a_in = Self::new_media_type(dlls)?;
                let aia = a_in.attrs();
                hr((aia.set_guid)(a_in.0, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO), "a_in major")?;
                hr((aia.set_guid)(a_in.0, &MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_PCM), "a_in subtype")?;
                hr((aia.set_uint32)(a_in.0, &MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000), "a_in rate")?;
                hr((aia.set_uint32)(a_in.0, &MF_MT_AUDIO_NUM_CHANNELS, 2), "a_in ch")?;
                hr((aia.set_uint32)(a_in.0, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16), "a_in bits")?;
                hr((aia.set_uint32)(a_in.0, &MF_MT_AUDIO_BLOCK_ALIGNMENT, 4), "a_in align")?;
                hr(
                    (aia.set_uint32)(a_in.0, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 192_000),
                    "a_in bps",
                )?;
                hr(
                    (w_vtbl.set_input_media_type)(writer.0, stream_idx, a_in.0, null_mut()),
                    "设置 PCM 音频输入格式失败",
                )?;
                Some(stream_idx)
            } else {
                None
            };

            hr((w_vtbl.begin_writing)(writer.0), "开始写入 MP4 失败")?;
            Ok((writer, video_stream, audio_stream))
        }

        unsafe fn new_media_type(dlls: &MfDlls) -> Result<ComObj> {
            let mut raw = null_mut();
            hr((dlls.create_media_type)(&mut raw), "创建 MFMediaType 失败")?;
            Ok(ComObj(raw))
        }

        pub unsafe fn write_video_bgra(&mut self, bgra: &[u8], pts_100ns: i64) -> Result<()> {
            let Some(writer) = self.writer.as_ref() else {
                return Err("MP4 写入器已关闭。".into());
            };
            let pts = match self.last_video_pts {
                Some(prev) if pts_100ns <= prev => prev + 10_000,
                _ => pts_100ns.max(0),
            };
            self.last_video_pts = Some(pts);
            let dur = (10_000_000i64 / i64::from(self.fps)).max(10_000);

            bgra_to_nv12(bgra, self.width, self.height, &mut self.nv12_buf);
            self.write_bytes(writer.0, self.video_stream, &self.nv12_buf, pts, dur)
        }

        pub unsafe fn write_audio_pcm16(
            &mut self,
            pcm16: &[i16],
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<()> {
            let Some(stream) = self.audio_stream else {
                return Ok(());
            };
            let Some(writer) = self.writer.as_ref() else {
                return Err("MP4 写入器已关闭。".into());
            };
            let pts = match self.last_audio_pts {
                Some(prev) if pts_100ns < prev => prev,
                _ => pts_100ns.max(0),
            };
            self.last_audio_pts = Some(pts + duration_100ns.max(0));
            let bytes = std::slice::from_raw_parts(
                pcm16.as_ptr().cast::<u8>(),
                pcm16.len() * size_of::<i16>(),
            );
            self.write_bytes(writer.0, stream, bytes, pts, duration_100ns.max(1))
        }

        unsafe fn write_bytes(
            &self,
            writer_raw: *mut c_void,
            stream: u32,
            data: &[u8],
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<()> {
            let mut buf_raw = null_mut();
            hr(
                (self.dlls.create_memory_buffer)(data.len() as u32, &mut buf_raw),
                "创建 MFMemoryBuffer 失败",
            )?;
            let buf = ComObj(buf_raw);
            let b_vtbl = buf.vtbl::<IMFMediaBufferVtbl>();

            let mut locked = null_mut();
            hr((b_vtbl.lock)(buf.0, &mut locked, null_mut(), null_mut()), "锁定样本缓冲失败")?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), locked, data.len());
            let unlock_res = (b_vtbl.unlock)(buf.0);
            hr(unlock_res, "解锁样本缓冲失败")?;
            hr((b_vtbl.set_current_length)(buf.0, data.len() as u32), "设置缓冲长度失败")?;

            let mut sample_raw = null_mut();
            hr((self.dlls.create_sample)(&mut sample_raw), "创建 MFSample 失败")?;
            let sample = ComObj(sample_raw);
            let s_vtbl = sample.vtbl::<IMFSampleVtbl>();
            hr((s_vtbl.add_buffer)(sample.0, buf.0), "附加缓冲到样本失败")?;
            hr((s_vtbl.set_sample_time)(sample.0, pts_100ns), "设置样本时间戳失败")?;
            hr((s_vtbl.set_sample_duration)(sample.0, duration_100ns), "设置样本时长失败")?;

            let w_vtbl = &*(*(writer_raw as *const *const IMFSinkWriterVtbl));
            hr((w_vtbl.write_sample)(writer_raw, stream, sample.0), "写入 MP4 样本失败")?;
            Ok(())
        }

        pub unsafe fn finish(mut self) -> Result<(PathBuf, u64, u64)> {
            let writer = self.writer.take().ok_or("MP4 写入器已关闭。")?;
            let w_vtbl = writer.vtbl::<IMFSinkWriterVtbl>();
            let fin_hr = (w_vtbl.finalize)(writer.0);
            drop(writer);
            hr(fin_hr, "完成 MP4 封装失败")?;

            if let Some(parent) = self.final_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建录屏目录：{}（{e}）", parent.display()))?;
            }
            std::fs::rename(&self.temp_path, &self.final_path).map_err(|e| {
                format!(
                    "无法保存 MP4 文件「{}」：{e}",
                    self.final_path.display()
                )
            })?;
            let bytes = std::fs::metadata(&self.final_path)
                .map(|m| m.len())
                .unwrap_or(0);
            let duration_secs = self
                .last_video_pts
                .map_or(1, |pts| ((pts.max(0) + 5_000_000) / 10_000_000).max(1) as u64);
            Ok((self.final_path.clone(), bytes, duration_secs))
        }

        pub unsafe fn abort(mut self) {
            self.writer.take();
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }

    impl Drop for Mp4Writer {
        fn drop(&mut self) {
            self.writer.take();
            if self.temp_path.exists() {
                let _ = std::fs::remove_file(&self.temp_path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_converts_black_white_and_primary_colors_cleanly() {
        // 2x2 纯黑 (0,0,0) -> Y=16, U=128, V=128
        let black = vec![0u8; 2 * 2 * 4];
        let mut nv12 = vec![0u8; 2 * 2 * 3 / 2];
        bgra_to_nv12(&black, 2, 2, &mut nv12);
        assert_eq!(&nv12[0..4], &[16, 16, 16, 16]);
        assert_eq!(&nv12[4..6], &[128, 128]);

        // 2x2 纯白 (255,255,255) -> Y=235, U=128, V=128
        let white = vec![255u8; 2 * 2 * 4];
        bgra_to_nv12(&white, 2, 2, &mut nv12);
        assert_eq!(&nv12[0..4], &[235, 235, 235, 235]);
        assert_eq!(&nv12[4..6], &[128, 128]);

        // 2x2 纯红 (BGRA: 0, 0, 255, 255) -> V 应明显高于 128，U 低于 128
        let red = [0u8, 0, 255, 255].repeat(4);
        bgra_to_nv12(&red, 2, 2, &mut nv12);
        assert!(nv12[4] < 110);
        assert!(nv12[5] > 220);

        // 2x2 纯蓝 (BGRA: 255, 0, 0, 255) -> U 明显高于 128，V 低于 128
        let blue = [255u8, 0, 0, 255].repeat(4);
        bgra_to_nv12(&blue, 2, 2, &mut nv12);
        assert!(nv12[4] > 220);
        assert!(nv12[5] < 125);
    }

    #[test]
    fn mp4_bitrate_scales_within_safe_bounds() {
        let low = mp4_bitrate(640, 480, 24, RecordQuality::Standard);
        let hd = mp4_bitrate(1920, 1080, 30, RecordQuality::Hd);
        let high = mp4_bitrate(3840, 2160, 60, RecordQuality::Original);
        assert!(low >= 1_500_000);
        assert!(hd > low);
        assert!(high <= 24_000_000 && high > hd);
    }
}
