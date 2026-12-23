//! 灵键快速剪辑 P3：把自家受控 H.264/AAC MP4 流式重封装为真实 QuickTime MOV。
//! 作者：yangyang
//!
//! 支持矩阵（其余结构一律拒绝，不做静默降级）：
//! - 输入：非分片 ISO BMFF MP4；单视频轨 `avc1`（`avcC` 4 字节 NAL 长度前缀、至少 1 组 SPS/PPS，
//!   校验并保留 High 档次扩展尾部；允许省略 `stss`，格式语义为全部样本同步，输出仍省略；
//!   定点支持 `fiel`/`chrm` 样本子盒与 `stbl` 内 `sdtp`），可选单音频轨 `mp4a`（`esds`，
//!   AAC-LC 16 bit ASC，单/双声道，采样率 8–48 kHz 且 `mdhd` 时基等于采样率；支持显式关闭
//!   SBR 的合法 ASC 同步扩展并保留原 ASC 字节；接受 Apple `streamType=0x14` 并规范输出为 `0x15`）；
//!   可选 `edts/elst`（仅 1 条媒体编辑，或 1 条空编辑加 1 条媒体编辑，倍率 1.0）；`ctts` 版本 0/1。
//! - 音频时序：优先采用可信 `elst`；输入音频无 `elst` 时必须由调用方通过 `remux_with_options`
//!   提供 `AudioEditSpec`（priming、前置对齐补零、有效 PCM 帧数、影片起点、实际提交帧数，均按每声道
//!   PCM 帧），缺失或自相矛盾时明确失败；禁止按 1024、包数或最长轨推断裁切。
//! - 低精度电影时基：媒体编辑末端超出可用媒体范围但不超过半个电影 tick 量化容差时，裁剪到媒体上界，
//!   并切换到可精确表示 PCM 有效区间的共同时基；超出容差或无法精确表示时拒绝，不对新编辑做越界舍入。
//! - 允许并忽略的已知附加盒：顶层与容器内的 `free`/`skip`、`moov`/`trak` 内的 `udta`、
//!   样本描述内的 `pasp`/`btrt`、`stbl` 内的既有 `sgpd`/`sbgp`（输出统一重建）。
//! - 输出：`ftyp(qt  ) + moov + mdat` 快速起播布局；重建 QuickTime `tkhd/mdhd/hdlr/minf/stbl`、
//!   样本描述（`avc1/avcC/pasp/fiel/chrm`、`mp4a` v1 + `wave/frma/mp4a/esds` + `chan`）、
//!   `stts/ctts/stss/stsc/stsz/stco|co64/sdtp`、`elst`、`sgpd/sbgp` roll 恢复组；载荷按固定
//!   64 KiB 缓冲流式搬运，不整体读入 `mdat`。
//! - 不支持：分片（`moof`/`mvex`）、多样本描述、加密、非 `avc1`/`mp4a` 编码、AAC 非 LC/SBR/PS/多声道、
//!   变速编辑、未知子盒与一切越界/不一致表格。
//!
//! 独立编译测试：`rustc --edition=2021 --test src/tools/quick_clip/mov.rs -o <临时目录>/mov_test`

use std::cmp::min;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};

const COPY_BUFFER_SIZE: usize = 64 * 1024;
const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FTYP_BYTES: u64 = 4096;
const AAC_FRAME_SAMPLES: u64 = 1024;
const AAC_LC_OBJECT_TYPE: u8 = 2;
const RANDOM_ACCESS_FREQ: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

// ── 公开错误与报告 ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum MovError {
    Io(io::Error),
    Malformed(String),
    Unsupported(String),
    AudioTiming(String),
}

impl MovError {
    fn malformed(message: impl Into<String>) -> Self {
        Self::Malformed(message.into())
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }

    fn audio_timing(message: impl Into<String>) -> Self {
        Self::AudioTiming(message.into())
    }
}

impl fmt::Display for MovError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "读写失败：{error}"),
            Self::Malformed(message) => write!(f, "MP4 结构非法：{message}"),
            Self::Unsupported(message) => write!(f, "不支持的 MP4 结构：{message}"),
            Self::AudioTiming(message) => write!(f, "音频时序信息缺失或无效：{message}"),
        }
    }
}

impl std::error::Error for MovError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for MovError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackReport {
    pub kind: TrackKind,
    pub track_id: u32,
    pub media_timescale: u32,
    pub media_duration: u64,
    pub presentation_duration_movie: u64,
    pub sample_count: u32,
    pub keyframe_count: Option<u32>,
    pub edit_start_media_ticks: Option<u64>,
    pub audio_tail_padding_frames: Option<u64>,
    pub audio_submitted_pcm_frames: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemuxReport {
    pub movie_timescale: u32,
    pub movie_duration: u64,
    pub payload_bytes: u64,
    pub file_bytes: u64,
    pub tracks: Vec<TrackReport>,
}

/// 无 `elst` 音频轨的上游显式时序契约；所有帧数均为每声道 PCM 帧。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioEditSpec {
    /// 编码器已针对实际编码路径验证的前置延迟（priming），从解码媒体第 0 帧起算。
    pub priming_frames: u64,
    /// 有效内容之前额外提交给编码器的对齐补零帧数；无则为 0。
    /// 输出媒体编辑的 `media_time` = `priming_frames + leading_padding_frames`。
    pub leading_padding_frames: u64,
    /// 目标有效内容 PCM 帧数，不含 priming、前置/尾对齐补零与编码尾填充。
    pub valid_pcm_frames: u64,
    /// 有效内容首帧在影片时间轴上的起点（按音轨采样率折算的每声道 PCM 帧数）；0 表示影片 0 时刻。
    pub presentation_start_frames: u64,
    /// 上游实际提交给编码器的 PCM 帧数（每声道，含所有对齐补零），仅作契约审计，不用于推断裁切。
    pub submitted_pcm_frames: u64,
}

/// `remux_with_options` 的显式选项；缺失 `elst` 的音频轨必须提供 `audio_edit`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RemuxOptions {
    pub audio_edit: Option<AudioEditSpec>,
}

// ── 内部模型 ────────────────────────────────────────────────────────────────

struct AvcConfig {
    profile: u8,
    compatibility: u8,
    level: u8,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    extension: Vec<u8>,
}

struct AacConfig {
    es_id: u16,
    buffer_size_db: u32,
    max_bitrate: u32,
    avg_bitrate: u32,
    sample_rate: u32,
    channel_configuration: u8,
    asc: Vec<u8>,
}

enum MediaConfig {
    Video {
        width: u16,
        height: u16,
        avc: AvcConfig,
        pasp: Option<(u32, u32)>,
        fiel: Option<[u8; 2]>,
        chrm: Option<[u8; 2]>,
    },
    Audio {
        aac: AacConfig,
    },
}

enum SampleSizes {
    Constant(u32),
    Table(Vec<u32>),
}

#[derive(Clone, Copy)]
struct InputChunk {
    offset: u64,
    size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EditEntry {
    segment_duration: u64,
    media_time: i64,
}

struct StblParsed {
    media: MediaConfig,
    stts: Vec<(u32, u32)>,
    ctts: Option<Vec<(u32, i64)>>,
    stss: Option<Vec<u32>>,
    sdtp: Option<Vec<u8>>,
    stsc: Vec<(u32, u32)>,
    sample_sizes: SampleSizes,
    sample_count: u32,
    media_duration: u64,
    presentation_end: u64,
    chunks: Vec<InputChunk>,
}

struct ParsedTrack {
    track_id: u32,
    kind: TrackKind,
    media_timescale: u32,
    media: MediaConfig,
    stts: Vec<(u32, u32)>,
    ctts: Option<Vec<(u32, i64)>>,
    stss: Option<Vec<u32>>,
    sdtp: Option<Vec<u8>>,
    stsc: Vec<(u32, u32)>,
    sample_sizes: SampleSizes,
    sample_count: u32,
    media_duration: u64,
    presentation_end: u64,
    chunks: Vec<InputChunk>,
    input_edits: Option<Vec<EditEntry>>,
    output_edits: Vec<EditEntry>,
    movie_duration: u64,
    edit_start_media_ticks: Option<u64>,
    audio_tail_padding_frames: Option<u64>,
    audio_submitted_pcm_frames: Option<u64>,
    output_chunk_offsets: Vec<u64>,
}

struct ParsedMovie {
    movie_timescale: u32,
    movie_duration: u64,
    tracks: Vec<ParsedTrack>,
}

#[derive(Clone, Copy)]
struct CopyChunk {
    input_offset: u64,
    size: u64,
    track_index: usize,
    chunk_index: usize,
}

// ── 公开入口 ────────────────────────────────────────────────────────────────

/// 将受控 H.264/AAC MP4 流式重封装为 QuickTime MOV，返回实际输出摘要。
#[cfg(test)]
pub fn remux<R: Read + Seek, W: Write + Seek>(
    input: R,
    output: W,
) -> Result<RemuxReport, MovError> {
    remux_with_options(input, output, &RemuxOptions::default())
}

/// 带显式上游音频时序选项的重封装；输入音频已有可信 `elst` 时忽略 `audio_edit`。
pub fn remux_with_options<R: Read + Seek, W: Write + Seek>(
    input: R,
    output: W,
    options: &RemuxOptions,
) -> Result<RemuxReport, MovError> {
    remux_container(input, output, options, OutputFormat::QuickTime, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    QuickTime,
    Mp4,
}

/// 快速剪辑缺少音频编辑时复用同一份 AAC 载荷和精确编辑计算。
pub(crate) fn remux_container<R: Read + Seek, W: Write + Seek>(
    mut input: R,
    mut output: W,
    options: &RemuxOptions,
    format: OutputFormat,
    validated_video_edit_start: Option<u64>,
) -> Result<RemuxReport, MovError> {
    let scanned = scan_top_level(&mut input)?;
    let mut movie = parse_moov(
        &scanned.moov,
        scanned.mdat_start,
        scanned.mdat_end,
        options,
        validated_video_edit_start,
    )?;
    let (chunks, payload_bytes) = plan_payload(&mut movie)?;

    let mdat_header_len = if payload_bytes
        .checked_add(8)
        .is_some_and(|size| size <= u64::from(u32::MAX))
    {
        8u64
    } else {
        16u64
    };

    let ftyp = build_ftyp(format);
    let ftyp_size = ftyp.len() as u64;
    let placeholder = placeholder_offsets(&movie);
    let relative_offsets = movie
        .tracks
        .iter()
        .map(|track| track.output_chunk_offsets.clone())
        .collect::<Vec<_>>();
    let mut use_stco = true;
    let mut moov_len = build_moov(&movie, &placeholder, true, format).len() as u64;
    let payload_start = ftyp_size + moov_len + mdat_header_len;
    let max_offset = relative_offsets
        .iter()
        .flatten()
        .max()
        .copied()
        .unwrap_or(0)
        .checked_add(payload_start)
        .ok_or_else(|| MovError::malformed("输出块偏移溢出"))?;
    if max_offset > u64::from(u32::MAX) {
        use_stco = false;
        moov_len = build_moov(&movie, &placeholder, false, format).len() as u64;
    }
    let payload_start = ftyp_size + moov_len + mdat_header_len;
    let mut file_offsets = Vec::with_capacity(relative_offsets.len());
    for offsets in &relative_offsets {
        let mut absolute = Vec::with_capacity(offsets.len());
        for &offset in offsets {
            absolute.push(
                payload_start
                    .checked_add(offset)
                    .ok_or_else(|| MovError::malformed("输出块偏移溢出"))?,
            );
        }
        file_offsets.push(absolute);
    }

    let moov = build_moov(&movie, &file_offsets, use_stco, format);
    if moov.len() as u64 != moov_len {
        return Err(MovError::malformed("MOOV 长度计算不一致"));
    }

    output.seek(SeekFrom::Start(0))?;
    output.write_all(&ftyp)?;
    output.write_all(&moov)?;
    write_mdat_header(&mut output, payload_bytes, mdat_header_len)?;

    let mut copy_buffer = vec![0u8; COPY_BUFFER_SIZE];
    for chunk in &chunks {
        input.seek(SeekFrom::Start(chunk.input_offset))?;
        copy_exact(&mut input, &mut output, chunk.size, &mut copy_buffer)?;
    }
    output.flush()?;

    let file_bytes = ftyp_size
        .checked_add(moov.len() as u64)
        .and_then(|value| value.checked_add(mdat_header_len))
        .and_then(|value| value.checked_add(payload_bytes))
        .ok_or_else(|| MovError::malformed("输出文件大小溢出"))?;

    let tracks = movie
        .tracks
        .iter()
        .map(|track| TrackReport {
            kind: track.kind,
            track_id: track.track_id,
            media_timescale: track.media_timescale,
            media_duration: track.media_duration,
            presentation_duration_movie: track.movie_duration,
            sample_count: track.sample_count,
            keyframe_count: match track.kind {
                TrackKind::Video => Some(
                    track
                        .stss
                        .as_ref()
                        .map_or(track.sample_count, |values| values.len() as u32),
                ),
                TrackKind::Audio => None,
            },
            edit_start_media_ticks: track.edit_start_media_ticks,
            audio_tail_padding_frames: track.audio_tail_padding_frames,
            audio_submitted_pcm_frames: track.audio_submitted_pcm_frames,
        })
        .collect();

    Ok(RemuxReport {
        movie_timescale: movie.movie_timescale,
        movie_duration: movie.movie_duration,
        payload_bytes,
        file_bytes,
        tracks,
    })
}

// ── 顶层扫描与字节读取 ──────────────────────────────────────────────────────

struct TopLevel {
    moov: Vec<u8>,
    mdat_start: u64,
    mdat_end: u64,
}

fn read_array<const N: usize, R: Read>(input: &mut R) -> Result<[u8; N], MovError> {
    let mut buffer = [0u8; N];
    input.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn box_name(typ: &[u8; 4]) -> String {
    let mut name = String::new();
    for &byte in typ {
        if (0x20..=0x7e).contains(&byte) {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("\\x{byte:02x}"));
        }
    }
    name
}

fn parse_ftyp(payload: &[u8]) -> Result<(), MovError> {
    if payload.len() < 8 || (payload.len() - 8) % 4 != 0 {
        return Err(MovError::malformed("ftyp 长度非法"));
    }
    let major = [payload[0], payload[1], payload[2], payload[3]];
    let supported = |brand: &[u8; 4]| {
        matches!(
            brand,
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1"
        )
    };
    if major == *b"qt  " {
        return Err(MovError::unsupported("输入已是 QuickTime MOV，而非受控 MP4"));
    }
    if major == *b"dash" || major == *b"msdh" || major == *b"msix" {
        return Err(MovError::unsupported(format!(
            "不支持分片/流式品牌 `{}`",
            box_name(&major)
        )));
    }
    if !supported(&major) {
        return Err(MovError::unsupported(format!(
            "不支持的 MP4 品牌 `{}`",
            box_name(&major)
        )));
    }
    for chunk in payload[8..].chunks_exact(4) {
        let brand = [chunk[0], chunk[1], chunk[2], chunk[3]];
        if brand == *b"dash" || brand == *b"msdh" || brand == *b"msix" {
            return Err(MovError::unsupported(format!(
                "不支持分片/流式品牌 `{}`",
                box_name(&brand)
            )));
        }
    }
    Ok(())
}

fn scan_top_level<R: Read + Seek>(input: &mut R) -> Result<TopLevel, MovError> {
    let file_len = input.seek(SeekFrom::End(0))?;
    if file_len < 8 {
        return Err(MovError::malformed("输入文件不足 8 字节"));
    }
    input.seek(SeekFrom::Start(0))?;
    let mut offset = 0u64;
    let mut has_ftyp = false;
    let mut moov = None;
    let mut mdat = None;
    while offset < file_len {
        if file_len - offset < 8 {
            return Err(MovError::malformed(format!(
                "顶层 box 尾部残留 {} 字节",
                file_len - offset
            )));
        }
        input.seek(SeekFrom::Start(offset))?;
        let header = read_array::<8, _>(input)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let typ = [header[4], header[5], header[6], header[7]];
        let (size, header_len) = match size32 {
            0 => {
                return Err(MovError::unsupported(format!(
                    "不支持大小字段为 0 的顶层 box `{}`",
                    box_name(&typ)
                )));
            }
            1 => {
                if file_len - offset < 16 {
                    return Err(MovError::malformed(format!(
                        "顶层 box `{}` 的 64 位大小头越界",
                        box_name(&typ)
                    )));
                }
                let large = read_array::<8, _>(input)?;
                let large_size = u64::from_be_bytes(large);
                if large_size < 16 {
                    return Err(MovError::malformed(format!(
                        "顶层 box `{}` 的 64 位大小非法",
                        box_name(&typ)
                    )));
                }
                (large_size, 16u64)
            }
            value => {
                let small_size = u64::from(value);
                if small_size < 8 {
                    return Err(MovError::malformed(format!(
                        "顶层 box `{}` 大小 {small_size} 小于 8",
                        box_name(&typ)
                    )));
                }
                (small_size, 8u64)
            }
        };
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= file_len)
            .ok_or_else(|| {
                MovError::malformed(format!("顶层 box `{}` 超出文件末尾", box_name(&typ)))
            })?;
        let payload_len = size - header_len;
        match &typ {
            b"ftyp" => {
                if has_ftyp {
                    return Err(MovError::malformed("重复的顶层 ftyp box"));
                }
                if payload_len > MAX_FTYP_BYTES {
                    return Err(MovError::unsupported("ftyp 过大"));
                }
                let mut payload = vec![0u8; payload_len as usize];
                input.read_exact(&mut payload)?;
                parse_ftyp(&payload)?;
                has_ftyp = true;
            }
            b"moov" => {
                if moov.is_some() {
                    return Err(MovError::malformed("重复的顶层 moov box"));
                }
                if payload_len > MAX_MOOV_BYTES {
                    return Err(MovError::unsupported(format!(
                        "moov 大小 {payload_len} 超过 {MAX_MOOV_BYTES} 字节内存上限"
                    )));
                }
                let mut payload = vec![0u8; payload_len as usize];
                input.read_exact(&mut payload)?;
                moov = Some(payload);
            }
            b"mdat" => {
                if mdat.is_some() {
                    return Err(MovError::malformed("重复的顶层 mdat box"));
                }
                if payload_len == 0 {
                    return Err(MovError::malformed("mdat 载荷为空"));
                }
                mdat = Some((offset + header_len, end));
            }
            b"free" | b"skip" => {}
            b"uuid" => {
                if payload_len < 16 {
                    return Err(MovError::malformed("顶层 uuid box 缺少 16 字节 usertype"));
                }
                let _usertype = read_array::<16, _>(input)?;
            }
            b"moof" | b"mfra" | b"styp" | b"sidx" => {
                return Err(MovError::unsupported(format!(
                    "不支持分片/流式 MP4 box `{}`",
                    box_name(&typ)
                )));
            }
            _ => {
                return Err(MovError::unsupported(format!(
                    "不支持的顶层 box `{}`",
                    box_name(&typ)
                )));
            }
        }
        offset = end;
    }
    if !has_ftyp {
        return Err(MovError::malformed("缺少 ftyp box"));
    }
    let moov = moov.ok_or_else(|| MovError::malformed("缺少 moov box"))?;
    let (mdat_start, mdat_end) =
        mdat.ok_or_else(|| MovError::malformed("缺少 mdat box"))?;
    Ok(TopLevel {
        moov,
        mdat_start,
        mdat_end,
    })
}

#[derive(Clone, Copy)]
struct BoxSlice<'a> {
    typ: [u8; 4],
    payload: &'a [u8],
}

fn child_boxes<'a>(data: &'a [u8], context: &str) -> Result<Vec<BoxSlice<'a>>, MovError> {
    let mut boxes = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        if data.len() - offset < 8 {
            return Err(MovError::malformed(format!(
                "{context} 尾部残留 {} 字节",
                data.len() - offset
            )));
        }
        let size32 = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let typ = [
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ];
        let (size, header_len) = match size32 {
            0 => {
                return Err(MovError::unsupported(format!(
                    "{context} 内不支持延伸到末尾的 box `{}`",
                    box_name(&typ)
                )));
            }
            1 => {
                if data.len() - offset < 16 {
                    return Err(MovError::malformed(format!(
                        "{context} 内 64 位 box `{}` 头部越界",
                        box_name(&typ)
                    )));
                }
                let large = u64::from_be_bytes([
                    data[offset + 8],
                    data[offset + 9],
                    data[offset + 10],
                    data[offset + 11],
                    data[offset + 12],
                    data[offset + 13],
                    data[offset + 14],
                    data[offset + 15],
                ]);
                let usize_size = usize::try_from(large).map_err(|_| {
                    MovError::malformed(format!("{context} 内 box `{}` 大小溢出", box_name(&typ)))
                })?;
                (usize_size, 16usize)
            }
            value => (value as usize, 8usize),
        };
        if size < header_len {
            return Err(MovError::malformed(format!(
                "{context} 内 box `{}` 大小 {size} 小于头部 {header_len}",
                box_name(&typ)
            )));
        }
        if size > data.len() - offset {
            return Err(MovError::malformed(format!(
                "{context} 内 box `{}` 超出容器边界",
                box_name(&typ)
            )));
        }
        boxes.push(BoxSlice {
            typ,
            payload: &data[offset + header_len..offset + size],
        });
        offset += size;
    }
    Ok(boxes)
}

struct SliceReader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> SliceReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }

    fn take(&mut self, len: usize, context: &str) -> Result<&'a [u8], MovError> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| MovError::malformed(format!("{context} 长度溢出")))?;
        if end > self.data.len() {
            return Err(MovError::malformed(format!(
                "{context} 越界：需要 {len} 字节，剩余 {}",
                self.data.len() - self.offset
            )));
        }
        let slice = &self.data[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize, context: &str) -> Result<(), MovError> {
        self.take(len, context)?;
        Ok(())
    }

    fn u8(&mut self, context: &str) -> Result<u8, MovError> {
        Ok(self.take(1, context)?[0])
    }

    fn u16(&mut self, context: &str) -> Result<u16, MovError> {
        let bytes = self.take(2, context)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self, context: &str) -> Result<u32, MovError> {
        let bytes = self.take(4, context)?;
        Ok(u32::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))
    }

    fn u64(&mut self, context: &str) -> Result<u64, MovError> {
        let bytes = self.take(8, context)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn i32(&mut self, context: &str) -> Result<i32, MovError> {
        Ok(self.u32(context)? as i32)
    }

    fn i64(&mut self, context: &str) -> Result<i64, MovError> {
        Ok(self.u64(context)? as i64)
    }

    fn fullbox(&mut self, context: &str) -> Result<(u8, u32), MovError> {
        let version = self.u8(context)?;
        let first = self.u8(context)?;
        let second = self.u8(context)?;
        let third = self.u8(context)?;
        let flags = (u32::from(first) << 16) | (u32::from(second) << 8) | u32::from(third);
        Ok((version, flags))
    }

    fn ensure_end(&self, context: &str) -> Result<(), MovError> {
        if self.offset != self.data.len() {
            return Err(MovError::malformed(format!(
                "{context} 存在 {} 字节未解析尾部",
                self.data.len() - self.offset
            )));
        }
        Ok(())
    }
}

fn require_zero_flags(flags: u32, context: &str) -> Result<(), MovError> {
    if flags != 0 {
        return Err(MovError::malformed(format!("{context} flags 非 0")));
    }
    Ok(())
}

// ── moov / trak / mdia 解析 ─────────────────────────────────────────────────

fn parse_mvhd(payload: &[u8]) -> Result<u32, MovError> {
    let context = "mvhd";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    match version {
        0 => {
            reader.skip(8, context)?;
            let timescale = reader.u32(context)?;
            reader.skip(4 + 4 + 2 + 2 + 8 + 36 + 24, context)?;
            let _next_track_id = reader.u32(context)?;
            reader.ensure_end(context)?;
            if timescale == 0 {
                return Err(MovError::malformed("mvhd timescale 为 0"));
            }
            Ok(timescale)
        }
        1 => {
            reader.skip(16, context)?;
            let timescale = reader.u32(context)?;
            reader.skip(8 + 4 + 2 + 2 + 8 + 36 + 24, context)?;
            let _next_track_id = reader.u32(context)?;
            reader.ensure_end(context)?;
            if timescale == 0 {
                return Err(MovError::malformed("mvhd timescale 为 0"));
            }
            Ok(timescale)
        }
        _ => Err(MovError::unsupported(format!(
            "mvhd 版本 {version} 不支持"
        ))),
    }
}

fn parse_tkhd(payload: &[u8]) -> Result<u32, MovError> {
    let context = "tkhd";
    let mut reader = SliceReader::new(payload);
    let (version, _flags) = reader.fullbox(context)?;
    let track_id = match version {
        0 => {
            reader.skip(8, context)?;
            let track_id = reader.u32(context)?;
            reader.skip(4 + 4 + 8 + 2 + 2 + 2 + 2 + 36 + 8, context)?;
            reader.ensure_end(context)?;
            track_id
        }
        1 => {
            reader.skip(16, context)?;
            let track_id = reader.u32(context)?;
            reader.skip(4 + 8 + 8 + 2 + 2 + 2 + 2 + 36 + 8, context)?;
            reader.ensure_end(context)?;
            track_id
        }
        _ => {
            return Err(MovError::unsupported(format!(
                "tkhd 版本 {version} 不支持"
            )));
        }
    };
    if track_id == 0 {
        return Err(MovError::malformed("tkhd track_id 为 0"));
    }
    Ok(track_id)
}

fn parse_mdhd(payload: &[u8]) -> Result<(u32, u64), MovError> {
    let context = "mdhd";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    let (timescale, duration) = match version {
        0 => {
            reader.skip(8, context)?;
            let timescale = reader.u32(context)?;
            let duration = u64::from(reader.u32(context)?);
            reader.skip(4, context)?;
            reader.ensure_end(context)?;
            (timescale, duration)
        }
        1 => {
            reader.skip(16, context)?;
            let timescale = reader.u32(context)?;
            let duration = reader.u64(context)?;
            reader.skip(4, context)?;
            reader.ensure_end(context)?;
            (timescale, duration)
        }
        _ => {
            return Err(MovError::unsupported(format!(
                "mdhd 版本 {version} 不支持"
            )));
        }
    };
    if timescale == 0 {
        return Err(MovError::malformed("mdhd timescale 为 0"));
    }
    Ok((timescale, duration))
}

fn parse_mdia_handler(payload: &[u8]) -> Result<TrackKind, MovError> {
    let context = "mdia hdlr";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported(format!(
            "mdia hdlr 版本 {version} 不支持"
        )));
    }
    let component_type = reader.take(4, context)?;
    if component_type != [0, 0, 0, 0] && component_type != b"mhlr" {
        return Err(MovError::unsupported(format!(
            "mdia hdlr component_type `{}` 不支持",
            box_name(&[component_type[0], component_type[1], component_type[2], component_type[3]])
        )));
    }
    let subtype = reader.take(4, context)?;
    if reader.remaining() < 12 {
        return Err(MovError::malformed("mdia hdlr 长度不足"));
    }
    reader.skip(reader.remaining(), context)?;
    match subtype {
        b"vide" => Ok(TrackKind::Video),
        b"soun" => Ok(TrackKind::Audio),
        _ => Err(MovError::unsupported(format!(
            "不支持的轨道处理器 `{}`",
            box_name(&[subtype[0], subtype[1], subtype[2], subtype[3]])
        ))),
    }
}

fn parse_minf_handler(payload: &[u8]) -> Result<(), MovError> {
    let context = "minf hdlr";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported(format!(
            "minf hdlr 版本 {version} 不支持"
        )));
    }
    if payload.len() < 24 {
        return Err(MovError::malformed("minf hdlr 长度不足"));
    }
    let component_type = reader.take(4, context)?;
    if component_type != [0, 0, 0, 0]
        && component_type != b"mhlr"
        && component_type != b"dhlr"
    {
        return Err(MovError::unsupported("minf hdlr component_type 不支持"));
    }
    let subtype = reader.take(4, context)?;
    if subtype != b"url " && subtype != b"alis" {
        return Err(MovError::unsupported("minf hdlr 数据处理器不支持"));
    }
    reader.skip(reader.remaining(), context)?;
    Ok(())
}

fn parse_dinf(payload: &[u8]) -> Result<(), MovError> {
    let children = child_boxes(payload, "dinf")?;
    let mut has_dref = false;
    for child in children {
        match &child.typ {
            b"dref" => {
                if has_dref {
                    return Err(MovError::malformed("重复的 dref box"));
                }
                parse_dref(child.payload)?;
                has_dref = true;
            }
            b"free" | b"skip" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "dinf 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    if !has_dref {
        return Err(MovError::malformed("dinf 缺少 dref"));
    }
    Ok(())
}

fn parse_dref(payload: &[u8]) -> Result<(), MovError> {
    let context = "dref";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported(format!(
            "dref 版本 {version} 不支持"
        )));
    }
    let count = reader.u32(context)?;
    if count != 1 {
        return Err(MovError::unsupported(format!(
            "仅支持单条 dref 数据引用，实际 {count}"
        )));
    }
    let rest = &reader.data[reader.offset..];
    reader.skip(reader.remaining(), context)?;
    let entries = child_boxes(rest, context)?;
    if entries.len() != 1 {
        return Err(MovError::malformed("dref 条目数量与 count 不一致"));
    }
    let entry = entries[0];
    let mut entry_reader = SliceReader::new(entry.payload);
    let (entry_version, entry_flags) = entry_reader.fullbox("dref entry")?;
    if entry_version != 0 {
        return Err(MovError::unsupported("dref 条目版本不支持"));
    }
    match &entry.typ {
        b"url " => {
            if entry_flags != 1 || entry_reader.remaining() != 0 {
                return Err(MovError::unsupported(
                    "仅支持自包含且无路径的 url 数据引用",
                ));
            }
        }
        b"alis" => {
            if entry_flags != 1 {
                return Err(MovError::unsupported(
                    "仅支持自包含的 alis 数据引用",
                ));
            }
            let tail = entry_reader.take(entry_reader.remaining(), "dref alis")?;
            if tail.iter().any(|&byte| byte != 0) {
                return Err(MovError::unsupported("alis 数据引用携带外部路径"));
            }
        }
        _ => {
            return Err(MovError::unsupported(format!(
                "不支持的数据引用类型 `{}`",
                box_name(&entry.typ)
            )));
        }
    }
    Ok(())
}

fn parse_trak(
    payload: &[u8],
    mdat_start: u64,
    mdat_end: u64,
) -> Result<ParsedTrack, MovError> {
    let children = child_boxes(payload, "trak")?;
    let mut track_id = None;
    let mut edts_payload = None;
    let mut mdia_payload = None;
    for child in children {
        match &child.typ {
            b"tkhd" => {
                if track_id.is_some() {
                    return Err(MovError::malformed("重复的 tkhd box"));
                }
                track_id = Some(parse_tkhd(child.payload)?);
            }
            b"edts" => {
                if edts_payload.is_some() {
                    return Err(MovError::malformed("重复的 edts box"));
                }
                edts_payload = Some(child.payload);
            }
            b"mdia" => {
                if mdia_payload.is_some() {
                    return Err(MovError::malformed("重复的 mdia box"));
                }
                mdia_payload = Some(child.payload);
            }
            b"udta" | b"free" | b"skip" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "trak 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    let track_id = track_id.ok_or_else(|| MovError::malformed("trak 缺少 tkhd"))?;
    let mdia_payload = mdia_payload.ok_or_else(|| MovError::malformed("trak 缺少 mdia"))?;
    let (media_timescale, kind, stbl) = parse_mdia(mdia_payload, mdat_start, mdat_end)?;

    if kind == TrackKind::Audio {
        if let MediaConfig::Audio { aac } = &stbl.media {
            if media_timescale != aac.sample_rate {
                return Err(MovError::unsupported(format!(
                    "AAC 媒体时基 {} 与采样率 {} 不一致",
                    media_timescale, aac.sample_rate
                )));
            }
        }
    }
    if kind == TrackKind::Audio && stbl.ctts.is_some() {
        return Err(MovError::unsupported("音频轨不支持 ctts 合成偏移"));
    }
    if kind == TrackKind::Audio && stbl.stss.is_some() {
        return Err(MovError::unsupported("音频轨不应包含 stss"));
    }

    let input_edits = match edts_payload {
        Some(payload) => Some(parse_edts(payload)?),
        None => None,
    };

    Ok(ParsedTrack {
        track_id,
        kind,
        media_timescale,
        media: stbl.media,
        stts: stbl.stts,
        ctts: stbl.ctts,
        stss: stbl.stss,
        sdtp: stbl.sdtp,
        stsc: stbl.stsc,
        sample_sizes: stbl.sample_sizes,
        sample_count: stbl.sample_count,
        media_duration: stbl.media_duration,
        presentation_end: stbl.presentation_end,
        chunks: stbl.chunks,
        input_edits,
        output_edits: Vec::new(),
        movie_duration: 0,
        edit_start_media_ticks: None,
        audio_tail_padding_frames: None,
        audio_submitted_pcm_frames: None,
        output_chunk_offsets: Vec::new(),
    })
}

fn parse_edts(payload: &[u8]) -> Result<Vec<EditEntry>, MovError> {
    let children = child_boxes(payload, "edts")?;
    let mut entries = None;
    for child in children {
        match &child.typ {
            b"elst" => {
                if entries.is_some() {
                    return Err(MovError::malformed("重复的 elst box"));
                }
                entries = Some(parse_elst(child.payload)?);
            }
            b"free" | b"skip" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "edts 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    entries.ok_or_else(|| MovError::malformed("edts 缺少 elst"))
}

fn parse_elst(payload: &[u8]) -> Result<Vec<EditEntry>, MovError> {
    let context = "elst";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    let count = reader.u32(context)?;
    if !(1..=2).contains(&count) {
        return Err(MovError::unsupported(format!(
            "仅支持 1~2 条 elst 编辑，实际 {count}"
        )));
    }
    let mut entries = Vec::with_capacity(count as usize);
    if version != 0 && version != 1 {
        return Err(MovError::unsupported(format!(
            "elst 版本 {version} 不支持"
        )));
    }
    for _ in 0..count {
        let entry = if version == 0 {
            EditEntry {
                segment_duration: u64::from(reader.u32(context)?),
                media_time: i64::from(reader.i32(context)?),
            }
        } else {
            EditEntry {
                segment_duration: reader.u64(context)?,
                media_time: reader.i64(context)?,
            }
        };
        let rate_integer = reader.u16(context)?;
        let rate_fraction = reader.u16(context)?;
        if rate_integer != 1 || rate_fraction != 0 {
            return Err(MovError::unsupported("不支持非 1.0 倍率的 elst 编辑"));
        }
        if entry.segment_duration == 0 {
            return Err(MovError::malformed("elst 编辑时长为 0"));
        }
        if entry.media_time < -1 {
            return Err(MovError::malformed("elst media_time 小于 -1"));
        }
        entries.push(entry);
    }
    reader.ensure_end(context)?;
    if entries.len() == 1 && entries[0].media_time < 0 {
        return Err(MovError::malformed("单条 elst 不能是空编辑"));
    }
    if entries.len() == 2
        && !(entries[0].media_time == -1 && entries[1].media_time >= 0)
    {
        return Err(MovError::malformed(
            "两条 elst 必须为前空编辑加后媒体编辑",
        ));
    }
    Ok(entries)
}

fn parse_mdia(
    payload: &[u8],
    mdat_start: u64,
    mdat_end: u64,
) -> Result<(u32, TrackKind, StblParsed), MovError> {
    let children = child_boxes(payload, "mdia")?;
    let mut mdhd = None;
    let mut kind = None;
    let mut minf_payload = None;
    for child in children {
        match &child.typ {
            b"mdhd" => {
                if mdhd.is_some() {
                    return Err(MovError::malformed("重复的 mdhd box"));
                }
                mdhd = Some(parse_mdhd(child.payload)?);
            }
            b"hdlr" => {
                if kind.is_some() {
                    return Err(MovError::malformed("重复的 mdia hdlr box"));
                }
                kind = Some(parse_mdia_handler(child.payload)?);
            }
            b"minf" => {
                if minf_payload.is_some() {
                    return Err(MovError::malformed("重复的 minf box"));
                }
                minf_payload = Some(child.payload);
            }
            b"free" | b"skip" | b"udta" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "mdia 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    let (media_timescale, mdhd_duration) =
        mdhd.ok_or_else(|| MovError::malformed("mdia 缺少 mdhd"))?;
    let kind = kind.ok_or_else(|| MovError::malformed("mdia 缺少 hdlr"))?;
    let minf_payload = minf_payload.ok_or_else(|| MovError::malformed("mdia 缺少 minf"))?;
    let stbl = parse_minf(
        kind,
        minf_payload,
        media_timescale,
        mdhd_duration,
        mdat_start,
        mdat_end,
    )?;
    Ok((media_timescale, kind, stbl))
}

fn parse_minf(
    kind: TrackKind,
    payload: &[u8],
    media_timescale: u32,
    mdhd_duration: u64,
    mdat_start: u64,
    mdat_end: u64,
) -> Result<StblParsed, MovError> {
    let children = child_boxes(payload, "minf")?;
    let mut has_media_header = false;
    let mut has_dinf = false;
    let mut stbl_payload = None;
    for child in children {
        match &child.typ {
            b"vmhd" => {
                if kind != TrackKind::Video || has_media_header {
                    return Err(MovError::malformed("vmhd 位置或重复非法"));
                }
                let mut reader = SliceReader::new(child.payload);
                let (version, _flags) = reader.fullbox("vmhd")?;
                if version != 0 {
                    return Err(MovError::unsupported("vmhd 版本不支持"));
                }
                reader.skip(8, "vmhd")?;
                reader.ensure_end("vmhd")?;
                has_media_header = true;
            }
            b"smhd" => {
                if kind != TrackKind::Audio || has_media_header {
                    return Err(MovError::malformed("smhd 位置或重复非法"));
                }
                let mut reader = SliceReader::new(child.payload);
                let (version, _flags) = reader.fullbox("smhd")?;
                if version != 0 {
                    return Err(MovError::unsupported("smhd 版本不支持"));
                }
                reader.skip(4, "smhd")?;
                reader.ensure_end("smhd")?;
                has_media_header = true;
            }
            b"hdlr" => {
                parse_minf_handler(child.payload)?;
            }
            b"dinf" => {
                if has_dinf {
                    return Err(MovError::malformed("重复的 dinf box"));
                }
                parse_dinf(child.payload)?;
                has_dinf = true;
            }
            b"stbl" => {
                if stbl_payload.is_some() {
                    return Err(MovError::malformed("重复的 stbl box"));
                }
                stbl_payload = Some(child.payload);
            }
            b"free" | b"skip" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "minf 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    if !has_media_header {
        return Err(MovError::malformed("minf 缺少媒体头"));
    }
    if !has_dinf {
        return Err(MovError::malformed("minf 缺少 dinf"));
    }
    let stbl_payload = stbl_payload.ok_or_else(|| MovError::malformed("minf 缺少 stbl"))?;
    parse_stbl(
        kind,
        stbl_payload,
        media_timescale,
        mdhd_duration,
        mdat_start,
        mdat_end,
    )
}

// ── stbl / 样本描述解析 ─────────────────────────────────────────────────────

fn parse_stbl(
    kind: TrackKind,
    payload: &[u8],
    media_timescale: u32,
    mdhd_duration: u64,
    mdat_start: u64,
    mdat_end: u64,
) -> Result<StblParsed, MovError> {
    let children = child_boxes(payload, "stbl")?;
    let mut media = None;
    let mut stts = None;
    let mut ctts = None;
    let mut stss = None;
    let mut sdtp = None;
    let mut stsc = None;
    let mut stsz = None;
    let mut chunk_offsets = None;
    for child in children {
        match &child.typ {
            b"stsd" => {
                if media.is_some() {
                    return Err(MovError::malformed("重复的 stsd box"));
                }
                media = Some(parse_stsd(child.payload, kind)?);
            }
            b"stts" => {
                if stts.is_some() {
                    return Err(MovError::malformed("重复的 stts box"));
                }
                stts = Some(parse_stts(child.payload)?);
            }
            b"ctts" => {
                if ctts.is_some() {
                    return Err(MovError::malformed("重复的 ctts box"));
                }
                ctts = Some(parse_ctts(child.payload)?);
            }
            b"stss" => {
                if stss.is_some() {
                    return Err(MovError::malformed("重复的 stss box"));
                }
                stss = Some(parse_stss(child.payload)?);
            }
            b"sdtp" => {
                if sdtp.is_some() {
                    return Err(MovError::malformed("重复的 sdtp box"));
                }
                sdtp = Some(child.payload.to_vec());
            }
            b"stsc" => {
                if stsc.is_some() {
                    return Err(MovError::malformed("重复的 stsc box"));
                }
                stsc = Some(parse_stsc(child.payload)?);
            }
            b"stsz" => {
                if stsz.is_some() {
                    return Err(MovError::malformed("重复的 stsz box"));
                }
                stsz = Some(parse_stsz(child.payload)?);
            }
            b"stco" => {
                if chunk_offsets.is_some() {
                    return Err(MovError::malformed("重复的 stco/co64 box"));
                }
                chunk_offsets = Some(parse_stco(child.payload, false)?);
            }
            b"co64" => {
                if chunk_offsets.is_some() {
                    return Err(MovError::malformed("重复的 stco/co64 box"));
                }
                chunk_offsets = Some(parse_stco(child.payload, true)?);
            }
            b"free" | b"skip" | b"sgpd" | b"sbgp" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "stbl 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    let media = media.ok_or_else(|| MovError::malformed("stbl 缺少 stsd"))?;
    let stts = stts.ok_or_else(|| MovError::malformed("stbl 缺少 stts"))?;
    let stsc = stsc.ok_or_else(|| MovError::malformed("stbl 缺少 stsc"))?;
    let (sample_sizes, sample_count) =
        stsz.ok_or_else(|| MovError::malformed("stbl 缺少 stsz"))?;
    let chunk_offsets = chunk_offsets.ok_or_else(|| MovError::malformed("stbl 缺少 stco/co64"))?;
    if kind == TrackKind::Audio && stss.is_some() {
        return Err(MovError::unsupported("音频轨不应包含 stss"));
    }
    if kind == TrackKind::Audio && sdtp.is_some() {
        return Err(MovError::unsupported("音频轨不支持 sdtp"));
    }

    let mut total_samples = 0u64;
    let mut media_duration = 0u64;
    for &(count, delta) in &stts {
        if count == 0 || delta == 0 {
            return Err(MovError::malformed("stts 存在 0 计数或 0 时长"));
        }
        total_samples = total_samples
            .checked_add(u64::from(count))
            .ok_or_else(|| MovError::malformed("stts 样本数溢出"))?;
        let run_duration = u64::from(count)
            .checked_mul(u64::from(delta))
            .ok_or_else(|| MovError::malformed("stts 时长溢出"))?;
        media_duration = media_duration
            .checked_add(run_duration)
            .ok_or_else(|| MovError::malformed("stts 总时长溢出"))?;
    }
    if total_samples != u64::from(sample_count) {
        return Err(MovError::malformed(format!(
            "stts 样本数 {total_samples} 与 stsz 样本数 {sample_count} 不一致"
        )));
    }
    if mdhd_duration != media_duration {
        // Windows Media Foundation 可能对 duration_100ns -> media_timescale 做截断取整，
        // 产生 1 tick 舍入差（如 91999 vs 92000）。仅放行正时长下的单 tick 差，
        // 后续重封装与输出 mdhd 统一采用样本表实际总时长；>=2 tick 差或零值仍拒绝。
        if mdhd_duration == 0
            || media_duration == 0
            || mdhd_duration.abs_diff(media_duration) > 1
        {
            return Err(MovError::malformed(format!(
                "mdhd 时长 {mdhd_duration} 与 stts 总时长 {media_duration} 不一致"
            )));
        }
    }
    if let Some(entries) = &ctts {
        let total: u64 = entries
            .iter()
            .try_fold(0u64, |sum, &(count, _)| sum.checked_add(u64::from(count)))
            .ok_or_else(|| MovError::malformed("ctts 计数溢出"))?;
        if total != u64::from(sample_count) {
            return Err(MovError::malformed(format!(
                "ctts 样本数 {total} 与 stsz 样本数 {sample_count} 不一致"
            )));
        }
    }
    let presentation_end =
        compute_presentation_end(&stts, ctts.as_deref(), sample_count, media_duration)?;

    if let Some(sync_samples) = &stss {
        for (index, &sample) in sync_samples.iter().enumerate() {
            if sample == 0 || sample > sample_count {
                return Err(MovError::malformed(format!(
                    "stss 关键帧序号 {sample} 越界"
                )));
            }
            if index > 0 && sample <= sync_samples[index - 1] {
                return Err(MovError::malformed("stss 关键帧未严格递增"));
            }
        }
    }
    if let Some(raw) = &sdtp {
        if raw.len() < 4 {
            return Err(MovError::malformed("sdtp 缺少 FullBox 头"));
        }
        if raw[0] != 0 {
            return Err(MovError::unsupported(format!(
                "sdtp 版本 {} 不支持",
                raw[0]
            )));
        }
        if raw[1] != 0 || raw[2] != 0 || raw[3] != 0 {
            return Err(MovError::malformed("sdtp flags 非 0"));
        }
        let sample_count_usize = usize::try_from(sample_count)
            .map_err(|_| MovError::malformed("sdtp 样本数溢出"))?;
        let expected_len = sample_count_usize
            .checked_add(4)
            .ok_or_else(|| MovError::malformed("sdtp 长度溢出"))?;
        if raw.len() != expected_len {
            return Err(MovError::malformed(format!(
                "sdtp 长度 {} 与 4 + 样本数 {sample_count} 不一致",
                raw.len()
            )));
        }
        if kind == TrackKind::Video && stss.is_none() {
            for (index, &flags) in raw[4..].iter().enumerate() {
                let depends_on = (flags >> 4) & 0x03;
                if depends_on != 2 {
                    return Err(MovError::unsupported(format!(
                        "视频轨缺少 stss 且 sdtp 第 {} 个样本声明帧依赖（sample_depends_on={}）",
                        index + 1,
                        depends_on
                    )));
                }
            }
        }
    }

    let mut chunks: Vec<InputChunk> = Vec::with_capacity(chunk_offsets.len());
    let mut stsc_index = 0usize;
    let mut sample_index = 0u64;
    for (chunk_index, &offset) in chunk_offsets.iter().enumerate() {
        let chunk_number = chunk_index as u64 + 1;
        while stsc_index + 1 < stsc.len()
            && u64::from(stsc[stsc_index + 1].0) <= chunk_number
        {
            stsc_index += 1;
        }
        if u64::from(stsc[stsc_index].0) > chunk_number {
            return Err(MovError::malformed("stsc 未覆盖全部数据块"));
        }
        let samples_in_chunk = u64::from(stsc[stsc_index].1);
        let next_sample = sample_index
            .checked_add(samples_in_chunk)
            .filter(|sample| *sample <= u64::from(sample_count))
            .ok_or_else(|| MovError::malformed("stsc 样本数超出 stsz"))?;
        let chunk_bytes = match &sample_sizes {
            SampleSizes::Constant(size) => samples_in_chunk
                .checked_mul(u64::from(*size))
                .ok_or_else(|| MovError::malformed("数据块字节数溢出"))?,
            SampleSizes::Table(sizes) => {
                let start = usize::try_from(sample_index)
                    .map_err(|_| MovError::malformed("样本索引溢出"))?;
                let end =
                    usize::try_from(next_sample).map_err(|_| MovError::malformed("样本索引溢出"))?;
                sizes[start..end]
                    .iter()
                    .try_fold(0u64, |total, &size| total.checked_add(u64::from(size)))
                    .ok_or_else(|| MovError::malformed("数据块字节数溢出"))?
            }
        };
        if chunk_bytes == 0 {
            return Err(MovError::malformed("数据块字节数为 0"));
        }
        let chunk_end = offset
            .checked_add(chunk_bytes)
            .ok_or_else(|| MovError::malformed("数据块偏移溢出"))?;
        if offset < mdat_start || chunk_end > mdat_end {
            return Err(MovError::malformed(format!(
                "stco 数据块 [{offset}, {chunk_end}) 超出 mdat 载荷范围"
            )));
        }
        if let Some(previous) = chunks.last() {
            if offset <= previous.offset {
                return Err(MovError::malformed("stco 数据块偏移未严格递增"));
            }
        }
        chunks.push(InputChunk {
            offset,
            size: chunk_bytes,
        });
        sample_index = next_sample;
    }
    if stsc_index + 1 != stsc.len() {
        return Err(MovError::malformed("stsc 含未被任何数据块使用的条目"));
    }
    if sample_index != u64::from(sample_count) {
        return Err(MovError::malformed(format!(
            "stsc 仅覆盖 {sample_index} 个样本，stsz 为 {sample_count}"
        )));
    }

    if let MediaConfig::Audio { aac } = &media {
        if aac.sample_rate != media_timescale {
            return Err(MovError::unsupported("AAC 媒体时基必须等于采样率"));
        }
    }

    Ok(StblParsed {
        media,
        stts,
        ctts,
        stss,
        sdtp,
        stsc,
        sample_sizes,
        sample_count,
        media_duration,
        presentation_end,
        chunks,
    })
}

fn compute_presentation_end(
    stts: &[(u32, u32)],
    ctts: Option<&[(u32, i64)]>,
    sample_count: u32,
    media_duration: u64,
) -> Result<u64, MovError> {
    let Some(ctts) = ctts else {
        return Ok(media_duration);
    };
    let mut stts_index = 0usize;
    let mut ctts_index = 0usize;
    let mut stts_remaining = stts[0].0;
    let mut ctts_remaining = ctts[0].0;
    let mut dts = 0u64;
    let mut max_end = 0u64;
    let mut processed = 0u64;
    while processed < u64::from(sample_count) {
        if stts_index >= stts.len() || ctts_index >= ctts.len() {
            return Err(MovError::malformed("stts/ctts 分段长度不足"));
        }
        let take = u64::from(stts_remaining.min(ctts_remaining));
        let delta = u64::from(stts[stts_index].1);
        let offset = ctts[ctts_index].1;
        let first_pts = i128::from(dts) + i128::from(offset);
        if first_pts < 0 {
            return Err(MovError::malformed("ctts 组合出的 PTS 为负"));
        }
        let segment_duration = take
            .checked_mul(delta)
            .ok_or_else(|| MovError::malformed("ctts 分段时长溢出"))?;
        let segment_end_dts = dts
            .checked_add(segment_duration)
            .ok_or_else(|| MovError::malformed("ctts 时间戳溢出"))?;
        let last_end = i128::from(segment_end_dts) + i128::from(offset);
        if last_end < 0 || last_end > i128::from(u64::MAX) {
            return Err(MovError::malformed("ctts 组合出的 PTS 超出范围"));
        }
        max_end = max_end.max(last_end as u64);
        dts = segment_end_dts;
        processed += take;
        stts_remaining -= take as u32;
        ctts_remaining -= take as u32;
        if stts_remaining == 0 {
            stts_index += 1;
            if stts_index < stts.len() {
                stts_remaining = stts[stts_index].0;
            }
        }
        if ctts_remaining == 0 {
            ctts_index += 1;
            if ctts_index < ctts.len() {
                ctts_remaining = ctts[ctts_index].0;
            }
        }
    }
    Ok(max_end)
}

fn parse_stsd(payload: &[u8], kind: TrackKind) -> Result<MediaConfig, MovError> {
    let context = "stsd";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported("stsd 版本不支持"));
    }
    let count = reader.u32(context)?;
    if count != 1 {
        return Err(MovError::unsupported(format!(
            "仅支持单样本描述，实际 {count}"
        )));
    }
    let rest = &reader.data[reader.offset..];
    reader.skip(reader.remaining(), context)?;
    let entries = child_boxes(rest, context)?;
    if entries.len() != 1 {
        return Err(MovError::malformed("stsd 条目数与 count 不一致"));
    }
    let entry = entries[0];
    match kind {
        TrackKind::Video => {
            if entry.typ != *b"avc1" {
                return Err(MovError::unsupported(format!(
                    "不支持的视频样本描述 `{}`",
                    box_name(&entry.typ)
                )));
            }
            parse_avc1(entry.payload)
        }
        TrackKind::Audio => {
            if entry.typ != *b"mp4a" {
                return Err(MovError::unsupported(format!(
                    "不支持的音频样本描述 `{}`",
                    box_name(&entry.typ)
                )));
            }
            parse_mp4a(entry.payload)
        }
    }
}

fn parse_avc1(payload: &[u8]) -> Result<MediaConfig, MovError> {
    let context = "avc1";
    if payload.len() < 78 {
        return Err(MovError::malformed("avc1 样本描述短于 78 字节"));
    }
    let mut reader = SliceReader::new(payload);
    reader.skip(6, context)?;
    let data_reference_index = reader.u16(context)?;
    if data_reference_index != 1 {
        return Err(MovError::malformed("avc1 data_reference_index 非 1"));
    }
    reader.skip(16, context)?;
    let width = reader.u16(context)?;
    let height = reader.u16(context)?;
    if width == 0 || height == 0 {
        return Err(MovError::malformed("avc1 宽高为 0"));
    }
    reader.skip(8 + 4, context)?;
    let frame_count = reader.u16(context)?;
    if frame_count != 1 {
        return Err(MovError::unsupported(format!(
            "avc1 frame_count 为 {frame_count}，仅支持 1"
        )));
    }
    reader.skip(32 + 2 + 2, context)?;
    let children = child_boxes(&payload[78..], "avc1")?;
    let mut avc = None;
    let mut pasp = None;
    let mut fiel = None;
    let mut chrm = None;
    for child in children {
        match &child.typ {
            b"avcC" => {
                if avc.is_some() {
                    return Err(MovError::malformed("重复的 avcC box"));
                }
                avc = Some(parse_avcc(child.payload)?);
            }
            b"pasp" => {
                if pasp.is_some() {
                    return Err(MovError::malformed("重复的 pasp box"));
                }
                if child.payload.len() != 8 {
                    return Err(MovError::malformed("pasp 长度非 8 字节"));
                }
                let mut reader = SliceReader::new(child.payload);
                let horizontal = reader.u32("pasp")?;
                let vertical = reader.u32("pasp")?;
                reader.ensure_end("pasp")?;
                if horizontal == 0 || vertical == 0 {
                    return Err(MovError::malformed("pasp 宽高比含 0"));
                }
                pasp = Some((horizontal, vertical));
            }
            b"fiel" => {
                if fiel.is_some() {
                    return Err(MovError::malformed("重复的 fiel box"));
                }
                if child.payload.len() != 2 {
                    return Err(MovError::malformed("fiel 长度非 2 字节"));
                }
                let field_count = child.payload[0];
                let detail = child.payload[1];
                if !(1..=2).contains(&field_count) || detail > 1 {
                    return Err(MovError::malformed(format!(
                        "fiel 字段非法（field_count={field_count}, detail={detail}）"
                    )));
                }
                fiel = Some([field_count, detail]);
            }
            b"chrm" => {
                if chrm.is_some() {
                    return Err(MovError::malformed("重复的 chrm box"));
                }
                if child.payload.len() != 2 {
                    return Err(MovError::malformed("chrm 长度非 2 字节"));
                }
                chrm = Some([child.payload[0], child.payload[1]]);
            }
            b"btrt" | b"free" | b"skip" => {
                if child.typ == *b"btrt" && child.payload.len() != 12 {
                    return Err(MovError::malformed("btrt 长度非 12 字节"));
                }
            }
            _ => {
                return Err(MovError::unsupported(format!(
                    "avc1 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    let avc = avc.ok_or_else(|| MovError::malformed("avc1 缺少 avcC"))?;
    Ok(MediaConfig::Video {
        width,
        height,
        avc,
        pasp,
        fiel,
        chrm,
    })
}

fn parse_avcc(payload: &[u8]) -> Result<AvcConfig, MovError> {
    let context = "avcC";
    let mut reader = SliceReader::new(payload);
    let configuration_version = reader.u8(context)?;
    if configuration_version != 1 {
        return Err(MovError::malformed("avcC configurationVersion 非 1"));
    }
    let profile = reader.u8(context)?;
    let compatibility = reader.u8(context)?;
    let level = reader.u8(context)?;
    let length_byte = reader.u8(context)?;
    if length_byte != 0xFF {
        return Err(MovError::unsupported(
            "avcC 仅支持 4 字节 NAL 长度前缀",
        ));
    }
    let sps_count = reader.u8(context)? & 0x1F;
    if sps_count == 0 {
        return Err(MovError::malformed("avcC 缺少 SPS"));
    }
    let mut sps = Vec::with_capacity(sps_count as usize);
    for _ in 0..sps_count {
        let length = usize::from(reader.u16(context)?);
        if length == 0 {
            return Err(MovError::malformed("avcC 存在空 SPS"));
        }
        sps.push(reader.take(length, context)?.to_vec());
    }
    let pps_count = reader.u8(context)?;
    if pps_count == 0 {
        return Err(MovError::malformed("avcC 缺少 PPS"));
    }
    let mut pps = Vec::with_capacity(pps_count as usize);
    for _ in 0..pps_count {
        let length = usize::from(reader.u16(context)?);
        if length == 0 {
            return Err(MovError::malformed("avcC 存在空 PPS"));
        }
        pps.push(reader.take(length, context)?.to_vec());
    }
    let extension = if matches!(profile, 100 | 110 | 122 | 144) {
        if reader.remaining() < 4 {
            return Err(MovError::malformed("avcC 高档次扩展不足 4 字节"));
        }
        let extension_start = reader.offset;
        let chroma_byte = reader.u8(context)?;
        let luma_byte = reader.u8(context)?;
        let chroma_depth_byte = reader.u8(context)?;
        if chroma_byte & 0xFC != 0xFC
            || luma_byte & 0xF8 != 0xF8
            || chroma_depth_byte & 0xF8 != 0xF8
        {
            return Err(MovError::malformed("avcC 高档次扩展保留位非法"));
        }
        let sps_ext_count = reader.u8(context)?;
        for _ in 0..sps_ext_count {
            let length = usize::from(reader.u16(context)?);
            if length == 0 {
                return Err(MovError::malformed("avcC 存在空扩展 SPS"));
            }
            reader.take(length, context)?;
        }
        reader.ensure_end(context)?;
        payload[extension_start..].to_vec()
    } else {
        if reader.remaining() != 0 {
            return Err(MovError::unsupported(format!(
                "avcC profile {profile} 携带未知尾部扩展"
            )));
        }
        Vec::new()
    };
    Ok(AvcConfig {
        profile,
        compatibility,
        level,
        sps,
        pps,
        extension,
    })
}

fn parse_mp4a(payload: &[u8]) -> Result<MediaConfig, MovError> {
    let context = "mp4a";
    if payload.len() < 28 {
        return Err(MovError::malformed("mp4a 样本描述短于 28 字节"));
    }
    let mut reader = SliceReader::new(payload);
    reader.skip(6, context)?;
    let data_reference_index = reader.u16(context)?;
    if data_reference_index != 1 {
        return Err(MovError::malformed("mp4a data_reference_index 非 1"));
    }
    let version = reader.u16(context)?;
    if version != 0 {
        return Err(MovError::unsupported(format!(
            "输入 mp4a 版本 {version} 不支持，仅支持 version 0"
        )));
    }
    reader.skip(2 + 4, context)?;
    let channel_count = reader.u16(context)?;
    let sample_size = reader.u16(context)?;
    if sample_size != 16 {
        return Err(MovError::unsupported("仅支持 16 bit AAC 样本入口"));
    }
    reader.skip(2 + 2, context)?;
    let sample_rate_fixed = reader.u32(context)?;
    if sample_rate_fixed & 0xFFFF != 0 {
        return Err(MovError::malformed("mp4a 采样率非整数 16.16"));
    }
    let sample_rate = sample_rate_fixed >> 16;
    if sample_rate == 0 {
        return Err(MovError::malformed("mp4a 采样率为 0"));
    }
    let children = child_boxes(&payload[28..], "mp4a")?;
    let mut aac = None;
    for child in children {
        match &child.typ {
            b"esds" => {
                if aac.is_some() {
                    return Err(MovError::malformed("重复的 esds box"));
                }
                aac = Some(parse_esds(child.payload)?);
            }
            b"btrt" => {
                if child.payload.len() != 12 {
                    return Err(MovError::malformed("btrt 长度非 12 字节"));
                }
            }
            b"free" | b"skip" => {}
            _ => {
                return Err(MovError::unsupported(format!(
                    "mp4a 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    let aac = aac.ok_or_else(|| MovError::malformed("mp4a 缺少 esds"))?;
    if aac.sample_rate != sample_rate {
        return Err(MovError::malformed(format!(
            "esds 采样率 {} 与 mp4a 采样率 {sample_rate} 不一致",
            aac.sample_rate
        )));
    }
    if u16::from(aac.channel_configuration) != channel_count {
        return Err(MovError::malformed(format!(
            "esds 声道数 {} 与 mp4a 声道数 {channel_count} 不一致",
            aac.channel_configuration
        )));
    }
    Ok(MediaConfig::Audio { aac })
}

fn read_descriptor<'a>(
    reader: &mut SliceReader<'a>,
    context: &str,
) -> Result<(u8, &'a [u8]), MovError> {
    let tag = reader.u8(context)?;
    let mut length = 0usize;
    let mut complete = false;
    for _ in 0..4 {
        let byte = reader.u8(context)?;
        length = length
            .checked_shl(7)
            .and_then(|value| value.checked_add(usize::from(byte & 0x7F)))
            .ok_or_else(|| MovError::malformed(format!("{context} 描述符长度溢出")))?;
        if byte & 0x80 == 0 {
            complete = true;
            break;
        }
    }
    if !complete {
        return Err(MovError::malformed(format!(
            "{context} 描述符长度超过 4 字节"
        )));
    }
    let body = reader.take(length, context)?;
    Ok((tag, body))
}

fn parse_esds(payload: &[u8]) -> Result<AacConfig, MovError> {
    let context = "esds";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported("esds 版本不支持"));
    }
    let (tag, es_body) = read_descriptor(&mut reader, context)?;
    if tag != 0x03 {
        return Err(MovError::malformed(format!(
            "esds 顶层描述符不是 ES_Descriptor（0x{tag:02x}）"
        )));
    }
    reader.ensure_end(context)?;

    let mut es_reader = SliceReader::new(es_body);
    let es_id = es_reader.u16("ES_Descriptor")?;
    let es_flags = es_reader.u8("ES_Descriptor")?;
    if es_flags != 0 {
        return Err(MovError::unsupported(
            "esds ES_Descriptor 可选字段不支持",
        ));
    }
    let (decoder_tag, decoder_body) = read_descriptor(&mut es_reader, "ES_Descriptor")?;
    if decoder_tag != 0x04 {
        return Err(MovError::malformed(format!(
            "ES_Descriptor 缺少 DecoderConfigDescriptor（0x{decoder_tag:02x}）"
        )));
    }
    let (sl_tag, sl_body) = read_descriptor(&mut es_reader, "ES_Descriptor")?;
    if sl_tag != 0x06 {
        return Err(MovError::malformed(format!(
            "ES_Descriptor 缺少 SLConfigDescriptor（0x{sl_tag:02x}）"
        )));
    }
    if sl_body != [0x02u8] {
        return Err(MovError::unsupported(
            "仅支持预定义值为 2 的 SLConfigDescriptor",
        ));
    }
    es_reader.ensure_end("ES_Descriptor")?;

    let mut decoder_reader = SliceReader::new(decoder_body);
    let object_type = decoder_reader.u8("DecoderConfigDescriptor")?;
    if object_type != 0x40 {
        return Err(MovError::unsupported(format!(
            "不支持的 esds objectTypeIndication 0x{object_type:02x}"
        )));
    }
    let stream_type = decoder_reader.u8("DecoderConfigDescriptor")?;
    if !matches!(stream_type, 0x14 | 0x15) {
        return Err(MovError::unsupported(format!(
            "不支持的 esds streamType 0x{stream_type:02x}"
        )));
    }
    let first = u32::from(decoder_reader.u8("DecoderConfigDescriptor")?);
    let second = u32::from(decoder_reader.u8("DecoderConfigDescriptor")?);
    let third = u32::from(decoder_reader.u8("DecoderConfigDescriptor")?);
    let buffer_size_db = (first << 16) | (second << 8) | third;
    let max_bitrate = decoder_reader.u32("DecoderConfigDescriptor")?;
    let avg_bitrate = decoder_reader.u32("DecoderConfigDescriptor")?;
    let (specific_tag, asc) = read_descriptor(&mut decoder_reader, "DecoderConfigDescriptor")?;
    if specific_tag != 0x05 {
        return Err(MovError::malformed(format!(
            "DecoderConfigDescriptor 缺少 DecoderSpecificInfo（0x{specific_tag:02x}）"
        )));
    }
    decoder_reader.ensure_end("DecoderConfigDescriptor")?;
    let (sample_rate, channel_configuration, asc) = parse_audio_specific_config(asc)?;

    Ok(AacConfig {
        es_id,
        buffer_size_db,
        max_bitrate,
        avg_bitrate,
        sample_rate,
        channel_configuration,
        asc,
    })
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_position: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            bit_position: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() * 8 - self.bit_position
    }

    fn read_bits(&mut self, count: usize, context: &str) -> Result<u32, MovError> {
        if count > 32 || count > self.remaining() {
            return Err(MovError::malformed(format!(
                "{context} 位读取越界（请求 {count} bit，剩余 {}）",
                self.remaining()
            )));
        }
        let mut value = 0u32;
        for _ in 0..count {
            let byte = self.bytes[self.bit_position / 8];
            let shift = 7 - (self.bit_position % 8);
            value = (value << 1) | u32::from((byte >> shift) & 1);
            self.bit_position += 1;
        }
        Ok(value)
    }

    fn remaining_all_zero(&self) -> bool {
        for bit in self.bit_position..self.bytes.len() * 8 {
            if (self.bytes[bit / 8] >> (7 - (bit % 8))) & 1 != 0 {
                return false;
            }
        }
        true
    }
}

fn parse_audio_specific_config(bytes: &[u8]) -> Result<(u32, u8, Vec<u8>), MovError> {
    if bytes.len() < 2 {
        return Err(MovError::malformed("AAC AudioSpecificConfig 短于 2 字节"));
    }
    let mut reader = BitReader::new(bytes);
    let object_type = reader.read_bits(5, "AAC ASC")? as u8;
    if object_type != AAC_LC_OBJECT_TYPE {
        return Err(MovError::unsupported(format!(
            "AAC 对象类型 {object_type} 不支持，仅支持 AAC-LC"
        )));
    }
    let frequency_index = reader.read_bits(4, "AAC ASC")? as u8;
    let index = usize::from(frequency_index);
    if index >= RANDOM_ACCESS_FREQ.len() {
        return Err(MovError::unsupported(format!(
            "AAC 采样率索引 {frequency_index} 不支持"
        )));
    }
    let sample_rate = RANDOM_ACCESS_FREQ[index];
    if sample_rate > 48_000 {
        return Err(MovError::unsupported(format!(
            "AAC 采样率 {sample_rate} Hz 超过 48 kHz 支持上限"
        )));
    }
    let channel_configuration = reader.read_bits(4, "AAC ASC")? as u8;
    if channel_configuration != 1 && channel_configuration != 2 {
        return Err(MovError::unsupported(format!(
            "AAC 声道配置 {channel_configuration} 不支持，仅支持单/双声道"
        )));
    }
    let frame_length_flag = reader.read_bits(1, "AAC ASC")?;
    let depends_on_core_coder = reader.read_bits(1, "AAC ASC")?;
    let extension_flag = reader.read_bits(1, "AAC ASC")?;
    if frame_length_flag != 0 || depends_on_core_coder != 0 || extension_flag != 0 {
        return Err(MovError::unsupported(
            "AAC GASpecificConfig 仅支持 1024 样本帧、无核心编码器依赖与扩展",
        ));
    }
    if reader.remaining() > 0 && !reader.remaining_all_zero() {
        if reader.remaining() < 17 {
            return Err(MovError::unsupported(
                "AAC AudioSpecificConfig 尾部存在未知非零位",
            ));
        }
        let sync_extension = reader.read_bits(11, "AAC ASC")?;
        if sync_extension != 0x2B7 {
            return Err(MovError::unsupported(format!(
                "AAC AudioSpecificConfig 同步扩展类型 0x{sync_extension:03x} 不支持"
            )));
        }
        let extension_object_type = reader.read_bits(5, "AAC ASC")?;
        if extension_object_type != 5 {
            return Err(MovError::unsupported(format!(
                "AAC ASC 扩展对象类型 {extension_object_type} 不支持"
            )));
        }
        let sbr_present = reader.read_bits(1, "AAC ASC")?;
        if sbr_present != 0 {
            return Err(MovError::unsupported(
                "AAC AudioSpecificConfig 含 SBR/HE-AAC 扩展，不支持",
            ));
        }
        if !reader.remaining_all_zero() {
            return Err(MovError::unsupported(
                "AAC AudioSpecificConfig 尾部扩展未支持（含 PS 或未知扩展）",
            ));
        }
    }
    Ok((sample_rate, channel_configuration, bytes.to_vec()))
}

// ── 表项解析 ────────────────────────────────────────────────────────────────

fn parse_stts(payload: &[u8]) -> Result<Vec<(u32, u32)>, MovError> {
    let context = "stts";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported("stts 版本不支持"));
    }
    let count = reader.u32(context)?;
    if count == 0 {
        return Err(MovError::malformed("stts 条目数为 0"));
    }
    let entry_count =
        usize::try_from(count).map_err(|_| MovError::malformed("stts 条目数溢出"))?;
    let expected = entry_count
        .checked_mul(8)
        .and_then(|value| value.checked_add(reader.offset))
        .ok_or_else(|| MovError::malformed("stts 长度溢出"))?;
    if expected != payload.len() {
        return Err(MovError::malformed("stts 长度与条目数不一致"));
    }
    let mut entries: Vec<(u32, u32)> = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let sample_count = reader.u32(context)?;
        let sample_delta = reader.u32(context)?;
        if sample_count == 0 || sample_delta == 0 {
            return Err(MovError::malformed("stts 条目存在 0 计数或 0 时长"));
        }
        entries.push((sample_count, sample_delta));
    }
    Ok(entries)
}

fn parse_ctts(payload: &[u8]) -> Result<Vec<(u32, i64)>, MovError> {
    let context = "ctts";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 && version != 1 {
        return Err(MovError::unsupported(format!(
            "ctts 版本 {version} 不支持"
        )));
    }
    let count = reader.u32(context)?;
    if count == 0 {
        return Err(MovError::malformed("ctts 条目数为 0"));
    }
    let entry_count =
        usize::try_from(count).map_err(|_| MovError::malformed("ctts 条目数溢出"))?;
    let expected = entry_count
        .checked_mul(8)
        .and_then(|value| value.checked_add(reader.offset))
        .ok_or_else(|| MovError::malformed("ctts 长度溢出"))?;
    if expected != payload.len() {
        return Err(MovError::malformed("ctts 长度与条目数不一致"));
    }
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let sample_count = reader.u32(context)?;
        if sample_count == 0 {
            return Err(MovError::malformed("ctts 条目样本数为 0"));
        }
        let offset = if version == 0 {
            i64::from(reader.u32(context)?)
        } else {
            i64::from(reader.i32(context)?)
        };
        entries.push((sample_count, offset));
    }
    Ok(entries)
}

fn parse_stss(payload: &[u8]) -> Result<Vec<u32>, MovError> {
    let context = "stss";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported("stss 版本不支持"));
    }
    let count = reader.u32(context)?;
    if count == 0 {
        return Err(MovError::malformed("stss 条目数为 0"));
    }
    let entry_count =
        usize::try_from(count).map_err(|_| MovError::malformed("stss 条目数溢出"))?;
    let expected = entry_count
        .checked_mul(4)
        .and_then(|value| value.checked_add(reader.offset))
        .ok_or_else(|| MovError::malformed("stss 长度溢出"))?;
    if expected != payload.len() {
        return Err(MovError::malformed("stss 长度与条目数不一致"));
    }
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let sample = reader.u32(context)?;
        if sample == 0 {
            return Err(MovError::malformed("stss 关键帧序号为 0"));
        }
        entries.push(sample);
    }
    Ok(entries)
}

fn parse_stsc(payload: &[u8]) -> Result<Vec<(u32, u32)>, MovError> {
    let context = "stsc";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported("stsc 版本不支持"));
    }
    let count = reader.u32(context)?;
    if count == 0 {
        return Err(MovError::malformed("stsc 条目数为 0"));
    }
    let entry_count =
        usize::try_from(count).map_err(|_| MovError::malformed("stsc 条目数溢出"))?;
    let expected = entry_count
        .checked_mul(12)
        .and_then(|value| value.checked_add(reader.offset))
        .ok_or_else(|| MovError::malformed("stsc 长度溢出"))?;
    if expected != payload.len() {
        return Err(MovError::malformed("stsc 长度与条目数不一致"));
    }
    let mut entries: Vec<(u32, u32)> = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let first_chunk = reader.u32(context)?;
        let samples_per_chunk = reader.u32(context)?;
        let sample_description_index = reader.u32(context)?;
        if first_chunk == 0 || samples_per_chunk == 0 {
            return Err(MovError::malformed("stsc 存在 0 块号或 0 每块样本数"));
        }
        if sample_description_index != 1 {
            return Err(MovError::unsupported("stsc 样本描述索引仅支持 1"));
        }
        if index == 0 && first_chunk != 1 {
            return Err(MovError::malformed("stsc 首个块号必须为 1"));
        }
        if index > 0 && first_chunk <= entries[index - 1].0 {
            return Err(MovError::malformed("stsc 块号未严格递增"));
        }
        entries.push((first_chunk, samples_per_chunk));
    }
    Ok(entries)
}

fn parse_stsz(payload: &[u8]) -> Result<(SampleSizes, u32), MovError> {
    let context = "stsz";
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported("stsz 版本不支持"));
    }
    let sample_size = reader.u32(context)?;
    let sample_count = reader.u32(context)?;
    if sample_count == 0 {
        return Err(MovError::malformed("stsz 样本数为 0"));
    }
    let sizes = if sample_size == 0 {
        let count =
            usize::try_from(sample_count).map_err(|_| MovError::malformed("stsz 样本数溢出"))?;
        let expected = count
            .checked_mul(4)
            .and_then(|value| value.checked_add(reader.offset))
            .ok_or_else(|| MovError::malformed("stsz 长度溢出"))?;
        if expected != payload.len() {
            return Err(MovError::malformed("stsz 长度与样本数不一致"));
        }
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            let size = reader.u32(context)?;
            if size == 0 {
                return Err(MovError::malformed("stsz 存在 0 字节样本"));
            }
            values.push(size);
        }
        SampleSizes::Table(values)
    } else {
        reader.ensure_end(context)?;
        SampleSizes::Constant(sample_size)
    };
    Ok((sizes, sample_count))
}

fn parse_stco(payload: &[u8], wide: bool) -> Result<Vec<u64>, MovError> {
    let context = if wide { "co64" } else { "stco" };
    let mut reader = SliceReader::new(payload);
    let (version, flags) = reader.fullbox(context)?;
    require_zero_flags(flags, context)?;
    if version != 0 {
        return Err(MovError::unsupported(format!("{context} 版本不支持")));
    }
    let count = reader.u32(context)?;
    if count == 0 {
        return Err(MovError::malformed(format!("{context} 条目数为 0")));
    }
    let entry_count =
        usize::try_from(count).map_err(|_| MovError::malformed(format!("{context} 条目数溢出")))?;
    let entry_bytes = if wide { 8usize } else { 4usize };
    let expected = entry_count
        .checked_mul(entry_bytes)
        .and_then(|value| value.checked_add(reader.offset))
        .ok_or_else(|| MovError::malformed(format!("{context} 长度溢出")))?;
    if expected != payload.len() {
        return Err(MovError::malformed(format!(
            "{context} 长度与条目数不一致"
        )));
    }
    let mut offsets = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let offset = if wide {
            reader.u64(context)?
        } else {
            u64::from(reader.u32(context)?)
        };
        offsets.push(offset);
    }
    Ok(offsets)
}

// ── moov 汇总与载荷规划 ─────────────────────────────────────────────────────

fn parse_moov(
    payload: &[u8],
    mdat_start: u64,
    mdat_end: u64,
    options: &RemuxOptions,
    validated_video_edit_start: Option<u64>,
) -> Result<ParsedMovie, MovError> {
    let children = child_boxes(payload, "moov")?;
    let mut movie_timescale = None;
    let mut trak_payloads = Vec::new();
    for child in children {
        match &child.typ {
            b"mvhd" => {
                if movie_timescale.is_some() {
                    return Err(MovError::malformed("重复的 mvhd box"));
                }
                movie_timescale = Some(parse_mvhd(child.payload)?);
            }
            b"trak" => trak_payloads.push(child.payload),
            b"udta" | b"free" | b"skip" => {}
            b"mvex" => {
                return Err(MovError::unsupported("不支持分片 MP4（mvex）"));
            }
            _ => {
                return Err(MovError::unsupported(format!(
                    "moov 内不支持的 box `{}`",
                    box_name(&child.typ)
                )));
            }
        }
    }
    let input_movie_timescale =
        movie_timescale.ok_or_else(|| MovError::malformed("moov 缺少 mvhd"))?;
    if trak_payloads.is_empty() {
        return Err(MovError::malformed("moov 缺少 trak"));
    }
    let mut tracks = Vec::with_capacity(trak_payloads.len());
    for payload in trak_payloads {
        tracks.push(parse_trak(payload, mdat_start, mdat_end)?);
    }
    let mut video_count = 0usize;
    let mut audio_count = 0usize;
    for track in &tracks {
        match track.kind {
            TrackKind::Video => video_count += 1,
            TrackKind::Audio => audio_count += 1,
        }
    }
    if video_count != 1 {
        return Err(MovError::unsupported(format!(
            "仅支持 1 条 H.264 视频轨，实际 {video_count}"
        )));
    }
    if audio_count > 1 {
        return Err(MovError::unsupported(format!(
            "仅支持最多 1 条 AAC 音频轨，实际 {audio_count}"
        )));
    }
    for (index, track) in tracks.iter().enumerate() {
        if tracks[..index]
            .iter()
            .any(|other| other.track_id == track.track_id)
        {
            return Err(MovError::malformed(format!(
                "重复的 track_id {}",
                track.track_id
            )));
        }
    }
    if tracks
        .iter()
        .any(|track| track.track_id == u32::MAX)
    {
        return Err(MovError::malformed("track_id 达到 u32 上限，无法计算 next_track_id"));
    }
    let movie_timescale = finalize_track_timings(
        &mut tracks,
        input_movie_timescale,
        options,
        validated_video_edit_start,
    )?;
    let movie_duration = tracks
        .iter()
        .map(|track| track.movie_duration)
        .max()
        .ok_or_else(|| MovError::malformed("没有可输出轨道"))?;
    if movie_duration == 0 {
        return Err(MovError::malformed("影片时长为 0"));
    }
    Ok(ParsedMovie {
        movie_timescale,
        movie_duration,
        tracks,
    })
}

enum ResolvedEditDuration {
    InputMovieTicks(u64),
    MediaTicks(u64),
    PcmFrames { frames: u64, sample_rate: u32 },
}

struct ResolvedEdit {
    media_time: i64,
    duration: ResolvedEditDuration,
}

struct ResolvedTrackTiming {
    edits: Vec<ResolvedEdit>,
    tail_padding_frames: Option<u64>,
    submitted_pcm_frames: Option<u64>,
}

fn resolve_track_timing(
    track: &ParsedTrack,
    input_movie_timescale: u32,
    options: &RemuxOptions,
    validated_video_edit_start: Option<u64>,
) -> Result<ResolvedTrackTiming, MovError> {
    // 导出入口已校验视频编辑覆盖全部 CFR 样本; 换时基时按媒体区间重新表示，
    // 避免把输入电影时基的取整值带入更细的输出时基。
    if let (TrackKind::Video, Some(start)) = (track.kind, validated_video_edit_start) {
        let media_time = i64::try_from(start)
            .map_err(|_| MovError::malformed("视频编辑起点溢出"))?;
        let duration = track.presentation_end.checked_sub(start)
            .ok_or_else(|| MovError::malformed("视频编辑起点超出媒体区间"))?;
        return Ok(ResolvedTrackTiming {
            edits: vec![ResolvedEdit {
                media_time,
                duration: ResolvedEditDuration::MediaTicks(duration),
            }],
            tail_padding_frames: None,
            submitted_pcm_frames: None,
        });
    }
    if let Some(entries) = &track.input_edits {
        let mut edits = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.media_time < 0 {
                edits.push(ResolvedEdit {
                    media_time: -1,
                    duration: ResolvedEditDuration::InputMovieTicks(entry.segment_duration),
                });
                continue;
            }
            let media_time = entry.media_time as u64;
            if media_time > track.presentation_end {
                return Err(MovError::malformed(format!(
                    "elst media_time {media_time} 超出轨道可用媒体上界 {}",
                    track.presentation_end
                )));
            }
            let available_media = track.presentation_end - media_time;
            let segment_scaled =
                u128::from(entry.segment_duration) * u128::from(track.media_timescale);
            let available_scaled =
                u128::from(available_media) * u128::from(input_movie_timescale);
            if segment_scaled > available_scaled {
                let overshoot_media_scaled = segment_scaled - available_scaled;
                if overshoot_media_scaled * 2 > u128::from(track.media_timescale) {
                    return Err(MovError::malformed(format!(
                        "elst 媒体区间超出轨道可用范围（超出 {} / {} 媒体 tick，超过半个电影 tick 舍入容差）",
                        overshoot_media_scaled,
                        input_movie_timescale
                    )));
                }
                if available_media == 0 {
                    return Err(MovError::malformed("elst 媒体编辑可用媒体时长为 0"));
                }
                edits.push(ResolvedEdit {
                    media_time: entry.media_time,
                    duration: ResolvedEditDuration::MediaTicks(available_media),
                });
            } else {
                edits.push(ResolvedEdit {
                    media_time: entry.media_time,
                    duration: ResolvedEditDuration::InputMovieTicks(entry.segment_duration),
                });
            }
        }
        return Ok(ResolvedTrackTiming {
            edits,
            tail_padding_frames: None,
            submitted_pcm_frames: None,
        });
    }

    match track.kind {
        TrackKind::Video => Ok(ResolvedTrackTiming {
            edits: Vec::new(),
            tail_padding_frames: None,
            submitted_pcm_frames: None,
        }),
        TrackKind::Audio => {
            let MediaConfig::Audio { aac } = &track.media else {
                return Err(MovError::malformed("音频轨缺少 mp4a 描述"));
            };
            let sample_rate = aac.sample_rate;
            let Some(spec) = options.audio_edit else {
                return Err(MovError::audio_timing(format!(
                    "输入音频轨缺少可信 edts/elst，且未提供 AudioEditSpec（priming_frames、valid_pcm_frames、leading_padding_frames、presentation_start_frames、submitted_pcm_frames）；拒绝按 1024 帧、AAC 包数、最长轨或取整秒数猜测裁切（轨道媒体时长 {} 媒体 tick，采样率 {sample_rate} Hz）",
                    track.media_duration
                )));
            };
            if track.media_timescale != sample_rate {
                return Err(MovError::unsupported(format!(
                    "AAC 媒体时基 {} 与采样率 {sample_rate} 不一致，无法按 PCM 帧精确编辑",
                    track.media_timescale
                )));
            }
            if spec.valid_pcm_frames == 0 {
                return Err(MovError::audio_timing(
                    "AudioEditSpec.valid_pcm_frames 必须大于 0",
                ));
            }
            let prefix_frames = spec
                .priming_frames
                .checked_add(spec.leading_padding_frames)
                .ok_or_else(|| MovError::audio_timing("priming_frames + leading_padding_frames 溢出"))?;
            let valid_end_frames = prefix_frames
                .checked_add(spec.valid_pcm_frames)
                .ok_or_else(|| MovError::audio_timing("有效 PCM 区间结束帧溢出"))?;
            let submitted_content = spec
                .leading_padding_frames
                .checked_add(spec.valid_pcm_frames)
                .ok_or_else(|| MovError::audio_timing("submitted_pcm_frames 内容下界溢出"))?;
            if spec.submitted_pcm_frames < submitted_content {
                return Err(MovError::audio_timing(format!(
                    "submitted_pcm_frames {} 小于 leading_padding_frames {} + valid_pcm_frames {}",
                    spec.submitted_pcm_frames,
                    spec.leading_padding_frames,
                    spec.valid_pcm_frames
                )));
            }
            let encoded_pcm_frames = track.media_duration;
            if encoded_pcm_frames < valid_end_frames {
                return Err(MovError::audio_timing(format!(
                    "输入音频解码帧数 {encoded_pcm_frames} 小于 priming_frames {} + leading_padding_frames {} + valid_pcm_frames {}",
                    spec.priming_frames, spec.leading_padding_frames, spec.valid_pcm_frames
                )));
            }
            let tail_padding_frames = encoded_pcm_frames - valid_end_frames;
            let media_time_ticks =
                frames_to_media_ticks_exact(prefix_frames, sample_rate, track.media_timescale)?;
            let media_time = i64::try_from(media_time_ticks)
                .map_err(|_| MovError::audio_timing("priming 超出 elst media_time 表示范围"))?;
            let mut edits = Vec::new();
            if spec.presentation_start_frames > 0 {
                edits.push(ResolvedEdit {
                    media_time: -1,
                    duration: ResolvedEditDuration::PcmFrames {
                        frames: spec.presentation_start_frames,
                        sample_rate,
                    },
                });
            }
            edits.push(ResolvedEdit {
                media_time,
                duration: ResolvedEditDuration::PcmFrames {
                    frames: spec.valid_pcm_frames,
                    sample_rate,
                },
            });
            Ok(ResolvedTrackTiming {
                edits,
                tail_padding_frames: Some(tail_padding_frames),
                submitted_pcm_frames: Some(spec.submitted_pcm_frames),
            })
        }
    }
}

fn frames_to_media_ticks_exact(
    frames: u64,
    sample_rate: u32,
    media_timescale: u32,
) -> Result<u64, MovError> {
    if sample_rate == 0 {
        return Err(MovError::malformed("AAC 采样率为 0"));
    }
    let numerator = u128::from(frames) * u128::from(media_timescale);
    let denominator = u128::from(sample_rate);
    if numerator % denominator != 0 {
        return Err(MovError::audio_timing(format!(
            "PCM 帧边界无法精确表示到媒体时基（frames={frames}, sample_rate={sample_rate}, media_timescale={media_timescale}）"
        )));
    }
    u64::try_from(numerator / denominator)
        .map_err(|_| MovError::audio_timing("PCM 帧换算媒体 tick 溢出"))
}

fn convert_duration_exact(
    duration: &ResolvedEditDuration,
    output_movie_timescale: u32,
    input_movie_timescale: u32,
    media_timescale: u32,
) -> Result<Option<u64>, MovError> {
    match *duration {
        ResolvedEditDuration::InputMovieTicks(ticks) => {
            if output_movie_timescale == input_movie_timescale {
                return Ok(Some(ticks));
            }
            if output_movie_timescale % input_movie_timescale != 0 {
                return Ok(None);
            }
            let factor = u64::from(output_movie_timescale / input_movie_timescale);
            let scaled = ticks
                .checked_mul(factor)
                .ok_or_else(|| MovError::malformed("编辑时长换算溢出"))?;
            Ok(Some(scaled))
        }
        ResolvedEditDuration::MediaTicks(ticks) => {
            convert_ticks_exact(ticks, media_timescale, output_movie_timescale)
        }
        ResolvedEditDuration::PcmFrames {
            frames,
            sample_rate,
        } => convert_ticks_exact(frames, sample_rate, output_movie_timescale),
    }
}

fn convert_ticks_exact(
    value: u64,
    from_timescale: u32,
    to_timescale: u32,
) -> Result<Option<u64>, MovError> {
    if from_timescale == 0 || to_timescale == 0 {
        return Err(MovError::malformed("时基换算分母为 0"));
    }
    let numerator = u128::from(value) * u128::from(to_timescale);
    let denominator = u128::from(from_timescale);
    if numerator % denominator != 0 {
        return Ok(None);
    }
    let converted = u64::try_from(numerator / denominator)
        .map_err(|_| MovError::malformed("编辑时长换算溢出"))?;
    Ok(Some(converted))
}

fn gcd_u64(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left
}

fn common_movie_timescale(
    input_movie_timescale: u32,
    tracks: &[ParsedTrack],
) -> Result<u32, MovError> {
    let mut value = u64::from(input_movie_timescale);
    let mut extend = |factor: u64| -> Result<(), MovError> {
        if factor == 0 {
            return Err(MovError::malformed("时基为 0"));
        }
        let gcd = gcd_u64(value, factor);
        let next = (value / gcd)
            .checked_mul(factor)
            .ok_or_else(|| MovError::unsupported("精确共同时基最小公倍数溢出"))?;
        if next > u64::from(u32::MAX) {
            return Err(MovError::unsupported(format!(
                "编辑需要精确共同时基，但最小公倍数 {next} 超过 u32 上限"
            )));
        }
        value = next;
        Ok(())
    };
    for track in tracks {
        extend(u64::from(track.media_timescale))?;
        if let MediaConfig::Audio { aac } = &track.media {
            extend(u64::from(aac.sample_rate))?;
        }
    }
    Ok(value as u32)
}

fn finalize_track_timings(
    tracks: &mut [ParsedTrack],
    input_movie_timescale: u32,
    options: &RemuxOptions,
    validated_video_edit_start: Option<u64>,
) -> Result<u32, MovError> {
    let mut resolved = Vec::with_capacity(tracks.len());
    for track in tracks.iter() {
        resolved.push(resolve_track_timing(
            track,
            input_movie_timescale,
            options,
            validated_video_edit_start,
        )?);
    }
    let edits_exact_at = |output_movie_timescale: u32| -> Result<bool, MovError> {
        for (track, timing) in tracks.iter().zip(resolved.iter()) {
            for edit in &timing.edits {
                if convert_duration_exact(
                    &edit.duration,
                    output_movie_timescale,
                    input_movie_timescale,
                    track.media_timescale,
                )?
                .is_none()
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    };
    let mut output_movie_timescale = input_movie_timescale;
    if !edits_exact_at(output_movie_timescale)? {
        output_movie_timescale = common_movie_timescale(input_movie_timescale, tracks)?;
        if !edits_exact_at(output_movie_timescale)? {
            return Err(MovError::unsupported(
                "输出共同时基无法精确表示编辑区间",
            ));
        }
    }
    for (index, track) in tracks.iter_mut().enumerate() {
        let timing = &resolved[index];
        let mut output_edits = Vec::with_capacity(timing.edits.len());
        for edit in &timing.edits {
            let segment_duration = convert_duration_exact(
                &edit.duration,
                output_movie_timescale,
                input_movie_timescale,
                track.media_timescale,
            )?
            .ok_or_else(|| MovError::malformed("编辑区间无法精确换算到输出时基"))?;
            if segment_duration == 0 {
                return Err(MovError::malformed("输出 elst 编辑时长为 0"));
            }
            if edit.media_time >= 0 {
                let lhs = u128::try_from(edit.media_time)
                    .ok()
                    .and_then(|media_time| {
                        media_time.checked_mul(u128::from(output_movie_timescale))
                    })
                    .and_then(|value| {
                        value.checked_add(
                            u128::from(segment_duration)
                                * u128::from(track.media_timescale),
                        )
                    })
                    .ok_or_else(|| MovError::malformed("输出 elst 时基换算溢出"))?;
                let rhs =
                    u128::from(track.presentation_end) * u128::from(output_movie_timescale);
                if lhs > rhs {
                    return Err(MovError::malformed(format!(
                        "输出 elst 媒体区间超出轨道上界（media_time={}, segment_duration={}, media_timescale={}, output_movie_timescale={}）",
                        edit.media_time,
                        segment_duration,
                        track.media_timescale,
                        output_movie_timescale
                    )));
                }
            }
            output_edits.push(EditEntry {
                segment_duration,
                media_time: edit.media_time,
            });
        }
        let movie_duration = if output_edits.is_empty() {
            let duration = rescale_round(
                track.presentation_end,
                track.media_timescale,
                output_movie_timescale,
            )?;
            if duration == 0 {
                return Err(MovError::malformed("轨道呈现时长为 0"));
            }
            duration
        } else {
            output_edits.iter().try_fold(0u64, |total, entry| {
                total
                    .checked_add(entry.segment_duration)
                    .ok_or_else(|| MovError::malformed("elst 总时长溢出"))
            })?
        };
        let edit_start_media_ticks = output_edits
            .iter()
            .rev()
            .find(|entry| entry.media_time >= 0)
            .map(|entry| entry.media_time as u64);
        track.output_edits = output_edits;
        track.movie_duration = movie_duration;
        track.edit_start_media_ticks = edit_start_media_ticks;
        track.audio_tail_padding_frames = timing.tail_padding_frames;
        track.audio_submitted_pcm_frames = timing.submitted_pcm_frames;
    }
    Ok(output_movie_timescale)
}

fn plan_payload(movie: &mut ParsedMovie) -> Result<(Vec<CopyChunk>, u64), MovError> {
    let mut all_chunks = Vec::new();
    for (track_index, track) in movie.tracks.iter().enumerate() {
        for (chunk_index, chunk) in track.chunks.iter().enumerate() {
            all_chunks.push(CopyChunk {
                input_offset: chunk.offset,
                size: chunk.size,
                track_index,
                chunk_index,
            });
        }
    }
    all_chunks.sort_by_key(|chunk| (chunk.input_offset, chunk.track_index, chunk.chunk_index));
    for pair in all_chunks.windows(2) {
        let previous = pair[0];
        let next = pair[1];
        let previous_end = previous
            .input_offset
            .checked_add(previous.size)
            .ok_or_else(|| MovError::malformed("输入块结束偏移溢出"))?;
        if previous_end > next.input_offset {
            return Err(MovError::malformed("mdat 载荷块相互重叠"));
        }
    }
    let (relative_offsets, payload_bytes) =
        assign_relative_offsets(&all_chunks, movie.tracks.len())?;
    for (track_index, offsets) in relative_offsets.iter().enumerate() {
        if offsets.len() != movie.tracks[track_index].chunks.len() {
            return Err(MovError::malformed("输出块表与输入块数量不一致"));
        }
        movie.tracks[track_index].output_chunk_offsets = offsets.clone();
    }
    Ok((all_chunks, payload_bytes))
}

fn assign_relative_offsets(
    chunks: &[CopyChunk],
    track_count: usize,
) -> Result<(Vec<Vec<u64>>, u64), MovError> {
    let mut offsets = vec![Vec::new(); track_count];
    let mut cursor = 0u64;
    for chunk in chunks {
        let track_offsets = &mut offsets[chunk.track_index];
        if track_offsets.len() != chunk.chunk_index {
            return Err(MovError::malformed("输入块顺序与轨道内序号不一致"));
        }
        track_offsets.push(cursor);
        cursor = cursor
            .checked_add(chunk.size)
            .ok_or_else(|| MovError::malformed("输出载荷总字节数溢出"))?;
    }
    Ok((offsets, cursor))
}

fn placeholder_offsets(movie: &ParsedMovie) -> Vec<Vec<u64>> {
    movie
        .tracks
        .iter()
        .map(|track| vec![0u64; track.chunks.len()])
        .collect()
}

fn rescale_round(value: u64, from_timescale: u32, to_timescale: u32) -> Result<u64, MovError> {
    let numerator = u128::from(value) * u128::from(to_timescale);
    let denominator = u128::from(from_timescale);
    let rounded = (numerator + denominator / 2) / denominator;
    u64::try_from(rounded).map_err(|_| MovError::malformed("时基换算结果溢出"))
}

// ── MOV 输出写入 ────────────────────────────────────────────────────────────

struct BoxWriter {
    data: Vec<u8>,
}

impl BoxWriter {
    fn new() -> Self {
        Self { data: Vec::new() }
    }

    fn into_vec(self) -> Vec<u8> {
        self.data
    }

    fn start_box(&mut self, typ: &[u8; 4]) -> usize {
        let start = self.data.len();
        self.data.extend_from_slice(&0u32.to_be_bytes());
        self.data.extend_from_slice(typ);
        start
    }

    fn end_box(&mut self, start: usize) {
        let size = (self.data.len() - start) as u32;
        self.data[start..start + 4].copy_from_slice(&size.to_be_bytes());
    }

    fn u8(&mut self, value: u8) {
        self.data.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.data.extend_from_slice(&value.to_be_bytes());
    }

    fn i16(&mut self, value: i16) {
        self.data.extend_from_slice(&value.to_be_bytes());
    }

    fn u24(&mut self, value: u32) {
        self.data.extend_from_slice(&[
            (value >> 16) as u8,
            (value >> 8) as u8,
            value as u8,
        ]);
    }

    fn u32(&mut self, value: u32) {
        self.data.extend_from_slice(&value.to_be_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.data.extend_from_slice(&value.to_be_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.data.extend_from_slice(&value.to_be_bytes());
    }

    fn i64(&mut self, value: i64) {
        self.data.extend_from_slice(&value.to_be_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.data.extend_from_slice(value);
    }

    fn fullbox(&mut self, version: u8, flags: u32) {
        self.u8(version);
        self.u24(flags);
    }

}

fn build_ftyp(format: OutputFormat) -> Vec<u8> {
    let mut writer = BoxWriter::new();
    let start = writer.start_box(b"ftyp");
    match format {
        OutputFormat::QuickTime => {
            writer.bytes(b"qt  ");
            writer.u32(0x0000_0200);
            writer.bytes(b"qt  ");
        }
        OutputFormat::Mp4 => {
            writer.bytes(b"mp42");
            writer.u32(0);
            writer.bytes(b"mp42isomavc1");
        }
    }
    writer.end_box(start);
    writer.into_vec()
}

fn build_moov(
    movie: &ParsedMovie,
    file_chunk_offsets: &[Vec<u64>],
    use_stco: bool,
    format: OutputFormat,
) -> Vec<u8> {
    let mut writer = BoxWriter::new();
    let start = writer.start_box(b"moov");
    write_mvhd(&mut writer, movie);
    for (index, track) in movie.tracks.iter().enumerate() {
        write_trak(
            &mut writer,
            track,
            &file_chunk_offsets[index],
            use_stco,
            format,
        );
    }
    writer.end_box(start);
    writer.into_vec()
}

fn write_mvhd(writer: &mut BoxWriter, movie: &ParsedMovie) {
    let version = u8::from(movie.movie_duration > u64::from(u32::MAX));
    let start = writer.start_box(b"mvhd");
    writer.fullbox(version, 0);
    if version == 0 {
        writer.u32(0);
        writer.u32(0);
        writer.u32(movie.movie_timescale);
        writer.u32(movie.movie_duration as u32);
    } else {
        writer.u64(0);
        writer.u64(0);
        writer.u32(movie.movie_timescale);
        writer.u64(movie.movie_duration);
    }
    writer.u32(0x0001_0000);
    writer.u16(0x0100);
    writer.u16(0);
    writer.u32(0);
    writer.u32(0);
    write_identity_matrix(writer);
    for _ in 0..6 {
        writer.u32(0);
    }
    let next_track_id = movie
        .tracks
        .iter()
        .map(|track| track.track_id)
        .max()
        .unwrap_or(0)
        + 1;
    writer.u32(next_track_id);
    writer.end_box(start);
}

fn write_identity_matrix(writer: &mut BoxWriter) {
    writer.u32(0x0001_0000);
    writer.u32(0);
    writer.u32(0);
    writer.u32(0);
    writer.u32(0x0001_0000);
    writer.u32(0);
    writer.u32(0);
    writer.u32(0);
    writer.u32(0x4000_0000);
}

fn write_trak(
    writer: &mut BoxWriter,
    track: &ParsedTrack,
    chunk_offsets: &[u64],
    use_stco: bool,
    format: OutputFormat,
) {
    let start = writer.start_box(b"trak");
    write_tkhd(writer, track);
    if !track.output_edits.is_empty() {
        let edts_start = writer.start_box(b"edts");
        write_elst(writer, &track.output_edits);
        writer.end_box(edts_start);
    }
    let mdia_start = writer.start_box(b"mdia");
    write_mdhd(writer, track);
    write_mdia_hdlr(writer, track.kind, format);
    let minf_start = writer.start_box(b"minf");
    write_minf_header_and_dinf(writer, track.kind, format);
    write_stbl(writer, track, chunk_offsets, use_stco, format);
    writer.end_box(minf_start);
    writer.end_box(mdia_start);
    writer.end_box(start);
}

fn write_tkhd(writer: &mut BoxWriter, track: &ParsedTrack) {
    let version = u8::from(track.movie_duration > u64::from(u32::MAX));
    let start = writer.start_box(b"tkhd");
    writer.fullbox(version, 0x0000_0003);
    if version == 0 {
        writer.u32(0);
        writer.u32(0);
        writer.u32(track.track_id);
        writer.u32(0);
        writer.u32(track.movie_duration as u32);
    } else {
        writer.u64(0);
        writer.u64(0);
        writer.u32(track.track_id);
        writer.u32(0);
        writer.u64(track.movie_duration);
    }
    writer.u32(0);
    writer.u32(0);
    writer.i16(0);
    writer.i16(0);
    writer.u16(if track.kind == TrackKind::Audio {
        0x0100
    } else {
        0
    });
    writer.u16(0);
    write_identity_matrix(writer);
    let (width, height) = match &track.media {
        MediaConfig::Video { width, height, .. } => (u32::from(*width) << 16, u32::from(*height) << 16),
        MediaConfig::Audio { .. } => (0, 0),
    };
    writer.u32(width);
    writer.u32(height);
    writer.end_box(start);
}

fn write_elst(writer: &mut BoxWriter, entries: &[EditEntry]) {
    let needs_v1 = entries.iter().any(|entry| {
        entry.segment_duration > u64::from(u32::MAX)
            || entry.media_time < i64::from(i32::MIN)
            || entry.media_time > i64::from(i32::MAX)
    });
    let version = u8::from(needs_v1);
    let start = writer.start_box(b"elst");
    writer.fullbox(version, 0);
    writer.u32(entries.len() as u32);
    for entry in entries {
        if version == 0 {
            writer.u32(entry.segment_duration as u32);
            writer.i32(entry.media_time as i32);
        } else {
            writer.u64(entry.segment_duration);
            writer.i64(entry.media_time);
        }
        writer.i16(1);
        writer.i16(0);
    }
    writer.end_box(start);
}

fn write_mdhd(writer: &mut BoxWriter, track: &ParsedTrack) {
    let version = u8::from(track.media_duration > u64::from(u32::MAX));
    let start = writer.start_box(b"mdhd");
    writer.fullbox(version, 0);
    if version == 0 {
        writer.u32(0);
        writer.u32(0);
        writer.u32(track.media_timescale);
        writer.u32(track.media_duration as u32);
    } else {
        writer.u64(0);
        writer.u64(0);
        writer.u32(track.media_timescale);
        writer.u64(track.media_duration);
    }
    writer.u16(0x7FFF);
    writer.u16(0);
    writer.end_box(start);
}

fn write_pascal_hdlr(writer: &mut BoxWriter, component_type: &[u8; 4], subtype: &[u8; 4], name: &str) {
    let start = writer.start_box(b"hdlr");
    writer.fullbox(0, 0);
    writer.bytes(component_type);
    writer.bytes(subtype);
    writer.u32(0);
    writer.u32(0);
    writer.u32(0);
    writer.u8(name.len() as u8);
    writer.bytes(name.as_bytes());
    writer.end_box(start);
}

fn write_mdia_hdlr(writer: &mut BoxWriter, kind: TrackKind, format: OutputFormat) {
    let (handler, name) = match kind {
        TrackKind::Video => (b"vide", "VideoHandler"),
        TrackKind::Audio => (b"soun", "SoundHandler"),
    };
    if format == OutputFormat::QuickTime {
        write_pascal_hdlr(writer, b"mhlr", handler, name);
    } else {
        let start = writer.start_box(b"hdlr");
        writer.fullbox(0, 0);
        writer.u32(0);
        writer.bytes(handler);
        writer.bytes(&[0; 12]);
        writer.bytes(name.as_bytes());
        writer.u8(0);
        writer.end_box(start);
    }
}

fn write_minf_header_and_dinf(writer: &mut BoxWriter, kind: TrackKind, format: OutputFormat) {
    let media_header_start = writer.start_box(match kind {
        TrackKind::Video => b"vmhd",
        TrackKind::Audio => b"smhd",
    });
    match kind {
        TrackKind::Video => {
            writer.fullbox(0, 1);
            writer.u16(0);
            writer.u16(0);
            writer.u16(0);
            writer.u16(0);
        }
        TrackKind::Audio => {
            writer.fullbox(0, 0);
            writer.i16(0);
            writer.u16(0);
        }
    }
    writer.end_box(media_header_start);
    if format == OutputFormat::QuickTime {
        write_pascal_hdlr(writer, b"dhlr", b"url ", "DataHandler");
    }
    let dinf_start = writer.start_box(b"dinf");
    let dref_start = writer.start_box(b"dref");
    writer.fullbox(0, 0);
    writer.u32(1);
    let url_start = writer.start_box(b"url ");
    writer.fullbox(0, 1);
    writer.end_box(url_start);
    writer.end_box(dref_start);
    writer.end_box(dinf_start);
}

fn write_stbl(
    writer: &mut BoxWriter,
    track: &ParsedTrack,
    chunk_offsets: &[u64],
    use_stco: bool,
    format: OutputFormat,
) {
    let stbl_start = writer.start_box(b"stbl");
    write_stsd(writer, track, format);
    write_stts(writer, &track.stts);
    if let Some(sync_samples) = &track.stss {
        let start = writer.start_box(b"stss");
        writer.fullbox(0, 0);
        writer.u32(sync_samples.len() as u32);
        for &sample in sync_samples {
            writer.u32(sample);
        }
        writer.end_box(start);
    }
    if let Some(sdtp) = &track.sdtp {
        let start = writer.start_box(b"sdtp");
        writer.bytes(sdtp);
        writer.end_box(start);
    }
    if let Some(entries) = &track.ctts {
        let signed = entries.iter().any(|&(_, offset)| offset < 0);
        let start = writer.start_box(b"ctts");
        writer.fullbox(u8::from(signed), 0);
        writer.u32(entries.len() as u32);
        for &(count, offset) in entries {
            writer.u32(count);
            if signed {
                writer.i32(offset as i32);
            } else {
                writer.u32(offset as u32);
            }
        }
        writer.end_box(start);
    }
    write_stsc(writer, &track.stsc);
    write_stsz(writer, track);
    write_chunk_offsets(writer, chunk_offsets, use_stco);
    if track.kind == TrackKind::Audio {
        write_roll_group(writer, track.sample_count);
    }
    writer.end_box(stbl_start);
}

fn write_stsd(writer: &mut BoxWriter, track: &ParsedTrack, format: OutputFormat) {
    let start = writer.start_box(b"stsd");
    writer.fullbox(0, 0);
    writer.u32(1);
    match &track.media {
        MediaConfig::Video {
            width,
            height,
            avc,
            pasp,
            fiel,
            chrm,
        } => {
            let entry_start = writer.start_box(b"avc1");
            writer.bytes(&[0u8; 6]);
            writer.u16(1);
            writer.u16(0);
            writer.u16(0);
            writer.u32(0);
            writer.u32(0x0000_0200);
            writer.u32(0x0000_0200);
            writer.u16(*width);
            writer.u16(*height);
            writer.u32(0x0048_0000);
            writer.u32(0x0048_0000);
            writer.u32(0);
            writer.u16(1);
            writer.bytes(&[0u8; 32]);
            writer.u16(0x0018);
            writer.i16(-1);
            let avcc_start = writer.start_box(b"avcC");
            writer.u8(1);
            writer.u8(avc.profile);
            writer.u8(avc.compatibility);
            writer.u8(avc.level);
            writer.u8(0xFF);
            writer.u8(0xE0 | avc.sps.len() as u8);
            for sps in &avc.sps {
                writer.u16(sps.len() as u16);
                writer.bytes(sps);
            }
            writer.u8(avc.pps.len() as u8);
            for pps in &avc.pps {
                writer.u16(pps.len() as u16);
                writer.bytes(pps);
            }
            writer.bytes(&avc.extension);
            writer.end_box(avcc_start);
            if let Some((horizontal, vertical)) = pasp {
                let pasp_start = writer.start_box(b"pasp");
                writer.u32(*horizontal);
                writer.u32(*vertical);
                writer.end_box(pasp_start);
            }
            if let Some(field_info) = fiel {
                let fiel_start = writer.start_box(b"fiel");
                writer.bytes(field_info);
                writer.end_box(fiel_start);
            }
            if let Some(color_info) = chrm {
                let chrm_start = writer.start_box(b"chrm");
                writer.bytes(color_info);
                writer.end_box(chrm_start);
            }
            writer.end_box(entry_start);
        }
        MediaConfig::Audio { aac } => {
            let entry_start = writer.start_box(b"mp4a");
            writer.bytes(&[0u8; 6]);
            writer.u16(1);
            let quicktime = format == OutputFormat::QuickTime;
            writer.u16(u16::from(quicktime));
            writer.u16(0);
            writer.u32(0);
            writer.u16(u16::from(aac.channel_configuration));
            writer.u16(16);
            writer.u16(if quicktime { 0xFFFE } else { 0 });
            writer.u16(0);
            writer.u32(aac.sample_rate << 16);
            if !quicktime {
                write_esds(writer, aac);
                writer.end_box(entry_start);
                writer.end_box(start);
                return;
            }
            writer.u32(AAC_FRAME_SAMPLES as u32);
            writer.u32(0);
            writer.u32(0);
            writer.u32(2);
            let wave_start = writer.start_box(b"wave");
            let frma_start = writer.start_box(b"frma");
            writer.bytes(b"mp4a");
            writer.end_box(frma_start);
            let null_mp4a_start = writer.start_box(b"mp4a");
            writer.u32(0);
            writer.end_box(null_mp4a_start);
            write_esds(writer, aac);
            writer.end_box(wave_start);
            let chan_start = writer.start_box(b"chan");
            writer.fullbox(0, 0);
            let layout_tag = if aac.channel_configuration == 1 {
                0x0064_0001u32
            } else {
                0x0065_0002u32
            };
            writer.u32(layout_tag);
            writer.u32(0);
            writer.u32(0);
            writer.end_box(chan_start);
            writer.end_box(entry_start);
        }
    }
    writer.end_box(start);
}

fn write_descriptor(writer: &mut BoxWriter, tag: u8, body: &[u8]) {
    writer.u8(tag);
    writer.bytes(&[0x80, 0x80, 0x80, body.len() as u8]);
    writer.bytes(body);
}

fn write_esds(writer: &mut BoxWriter, aac: &AacConfig) {
    let mut specific = BoxWriter::new();
    write_descriptor(&mut specific, 0x05, &aac.asc);
    let specific = specific.into_vec();

    let mut decoder = BoxWriter::new();
    decoder.u8(0x40);
    decoder.u8(0x15);
    decoder.u24(aac.buffer_size_db);
    decoder.u32(aac.max_bitrate);
    decoder.u32(aac.avg_bitrate);
    decoder.bytes(&specific);
    let decoder = decoder.into_vec();

    let mut decoder_descriptor = BoxWriter::new();
    write_descriptor(&mut decoder_descriptor, 0x04, &decoder);
    let decoder_descriptor = decoder_descriptor.into_vec();

    let mut sl = BoxWriter::new();
    sl.u8(0x02);
    let sl = sl.into_vec();
    let mut sl_descriptor = BoxWriter::new();
    write_descriptor(&mut sl_descriptor, 0x06, &sl);
    let sl_descriptor = sl_descriptor.into_vec();

    let mut es = BoxWriter::new();
    es.u16(aac.es_id);
    es.u8(0);
    es.bytes(&decoder_descriptor);
    es.bytes(&sl_descriptor);
    let es = es.into_vec();

    let start = writer.start_box(b"esds");
    writer.fullbox(0, 0);
    write_descriptor(writer, 0x03, &es);
    writer.end_box(start);
}

fn write_stts(writer: &mut BoxWriter, entries: &[(u32, u32)]) {
    let start = writer.start_box(b"stts");
    writer.fullbox(0, 0);
    writer.u32(entries.len() as u32);
    for &(count, delta) in entries {
        writer.u32(count);
        writer.u32(delta);
    }
    writer.end_box(start);
}

fn write_stsc(writer: &mut BoxWriter, entries: &[(u32, u32)]) {
    let start = writer.start_box(b"stsc");
    writer.fullbox(0, 0);
    writer.u32(entries.len() as u32);
    for &(first_chunk, samples_per_chunk) in entries {
        writer.u32(first_chunk);
        writer.u32(samples_per_chunk);
        writer.u32(1);
    }
    writer.end_box(start);
}

fn write_stsz(writer: &mut BoxWriter, track: &ParsedTrack) {
    let start = writer.start_box(b"stsz");
    writer.fullbox(0, 0);
    match &track.sample_sizes {
        SampleSizes::Constant(size) => {
            writer.u32(*size);
            writer.u32(track.sample_count);
        }
        SampleSizes::Table(sizes) => {
            writer.u32(0);
            writer.u32(track.sample_count);
            for &size in sizes {
                writer.u32(size);
            }
        }
    }
    writer.end_box(start);
}

fn write_chunk_offsets(writer: &mut BoxWriter, chunk_offsets: &[u64], use_stco: bool) {
    let start = writer.start_box(if use_stco { b"stco" } else { b"co64" });
    writer.fullbox(0, 0);
    writer.u32(chunk_offsets.len() as u32);
    for &offset in chunk_offsets {
        if use_stco {
            writer.u32(offset as u32);
        } else {
            writer.u64(offset);
        }
    }
    writer.end_box(start);
}

fn write_roll_group(writer: &mut BoxWriter, sample_count: u32) {
    let sgpd_start = writer.start_box(b"sgpd");
    writer.fullbox(1, 0);
    writer.bytes(b"roll");
    writer.u32(2);
    writer.u32(1);
    writer.i16(-1);
    writer.end_box(sgpd_start);

    let sbgp_start = writer.start_box(b"sbgp");
    writer.fullbox(0, 0);
    writer.bytes(b"roll");
    writer.u32(1);
    writer.u32(sample_count);
    writer.u32(1);
    writer.end_box(sbgp_start);
}

fn write_mdat_header<W: Write>(
    output: &mut W,
    payload_bytes: u64,
    header_len: u64,
) -> Result<(), MovError> {
    if header_len == 8 {
        let size = u32::try_from(payload_bytes + 8)
            .map_err(|_| MovError::malformed("mdat 32 位大小溢出"))?;
        output.write_all(&size.to_be_bytes())?;
        output.write_all(b"mdat")?;
    } else {
        let size = payload_bytes
            .checked_add(16)
            .ok_or_else(|| MovError::malformed("mdat 64 位大小溢出"))?;
        output.write_all(&1u32.to_be_bytes())?;
        output.write_all(b"mdat")?;
        output.write_all(&size.to_be_bytes())?;
    }
    Ok(())
}

fn copy_exact<R: Read, W: Write>(
    input: &mut R,
    output: &mut W,
    mut remaining: u64,
    buffer: &mut [u8],
) -> Result<(), MovError> {
    while remaining > 0 {
        let take = min(remaining, buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..take])?;
        output.write_all(&buffer[..take])?;
        remaining -= take as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Cursor, Read, Seek, SeekFrom, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const TEST_SPS: &[u8] = &[
        0x67, 0x4d, 0x40, 0x0a, 0xec, 0xa2, 0x3d, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00, 0x08,
        0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0x91, 0x2c, 0xb0,
    ];
    const TEST_PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x20];
    const LARGE_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFolder {
        path: PathBuf,
        files: Vec<PathBuf>,
    }

    impl TempFolder {
        fn new(tag: &str) -> Self {
            let candidate = std::env::temp_dir().join(format!(
                "keymint_quick_clip_mov_{}_{}_{}",
                std::process::id(),
                tag,
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&candidate).expect("无法创建独占测试临时目录");
            Self {
                path: candidate,
                files: Vec::new(),
            }
        }

        fn write_file(&mut self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path.join(name);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .expect("无法创建测试夹具文件");
            file.write_all(bytes).expect("无法写入测试夹具文件");
            file.flush().expect("无法刷新测试夹具文件");
            self.files.push(path.clone());
            path
        }

        fn write_file_streaming(&mut self, name: &str, write: impl FnOnce(&mut File)) -> PathBuf {
            let path = self.path.join(name);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .expect("无法创建测试夹具文件");
            write(&mut file);
            file.flush().expect("无法刷新测试夹具文件");
            self.files.push(path.clone());
            path
        }

        fn create_file(&mut self, name: &str) -> PathBuf {
            let path = self.path.join(name);
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .expect("无法创建测试输出文件");
            self.files.push(path.clone());
            path
        }
    }

    impl Drop for TempFolder {
        fn drop(&mut self) {
            for path in &self.files {
                if let Err(error) = fs::remove_file(path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        eprintln!("无法清理测试临时文件「{}」：{error}", path.display());
                    }
                }
            }
            if let Err(error) = fs::remove_dir(&self.path) {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("无法清理测试临时目录「{}」：{error}", self.path.display());
                }
            }
        }
    }

    #[derive(Clone)]
    struct TrackSpec {
        kind: TrackKind,
        track_id: u32,
        media_timescale: u32,
        stts: Vec<(u32, u32)>,
        ctts: Option<Vec<(u32, i64)>>,
        stss: Option<Vec<u32>>,
        sdtp: Option<Vec<u8>>,
        sample_sizes: Vec<u32>,
        chunk_samples: Vec<u32>,
        edits: Option<Vec<EditEntry>>,
        width: u16,
        height: u16,
        pasp: Option<(u32, u32)>,
        fiel: Option<[u8; 2]>,
        chrm: Option<[u8; 2]>,
        avc_profile: Option<(u8, u8, u8, Vec<u8>)>,
        asc_override: Option<Vec<u8>>,
        channel_configuration: u8,
        use_co64: bool,
    }

    impl TrackSpec {
        fn video() -> Self {
            Self {
                kind: TrackKind::Video,
                track_id: 1,
                media_timescale: 90_000,
                stts: vec![(30, 3000)],
                ctts: None,
                stss: Some(vec![1, 11, 21]),
                sdtp: None,
                sample_sizes: (0..30).map(|index| 8 + (index % 9) as u32).collect(),
                chunk_samples: vec![8, 10, 12],
                edits: None,
                width: 320,
                height: 180,
                pasp: Some((4, 3)),
                fiel: None,
                chrm: None,
                avc_profile: None,
                asc_override: None,
                channel_configuration: 2,
                use_co64: false,
            }
        }

        fn audio() -> Self {
            Self {
                kind: TrackKind::Audio,
                track_id: 2,
                media_timescale: 48_000,
                stts: vec![(47, 1024), (1, 896)],
                ctts: None,
                stss: None,
                sdtp: None,
                sample_sizes: (0..48).map(|index| 4 + (index % 7) as u32).collect(),
                chunk_samples: vec![10, 12, 14, 12],
                edits: None,
                width: 0,
                height: 0,
                pasp: None,
                fiel: None,
                chrm: None,
                avc_profile: None,
                asc_override: None,
                channel_configuration: 2,
                use_co64: false,
            }
        }

        fn media_duration(&self) -> u64 {
            self.stts
                .iter()
                .map(|&(count, delta)| u64::from(count) * u64::from(delta))
                .sum()
        }
    }

    struct ExpectedTrack {
        samples: Vec<Vec<u8>>,
        chunks: Vec<Vec<u8>>,
        chunk_sample_counts: Vec<u32>,
    }

    struct BuiltFixture {
        bytes: Vec<u8>,
        video: ExpectedTrack,
        audio: Option<ExpectedTrack>,
    }

    fn fixture_rescale(value: u64, from_timescale: u32, to_timescale: u32) -> u64 {
        ((u128::from(value) * u128::from(to_timescale) + u128::from(from_timescale) / 2)
            / u128::from(from_timescale)) as u64
    }

    fn fixture_ftyp() -> Vec<u8> {
        let mut writer = BoxWriter::new();
        let start = writer.start_box(b"ftyp");
        writer.bytes(b"isom");
        writer.u32(0x0000_0200);
        writer.bytes(b"isom");
        writer.end_box(start);
        writer.into_vec()
    }

    fn fixture_descriptor(writer: &mut BoxWriter, tag: u8, body: &[u8]) {
        writer.u8(tag);
        writer.bytes(&[0x80, 0x80, 0x80, body.len() as u8]);
        writer.bytes(body);
    }

    fn fixture_esds(writer: &mut BoxWriter, spec: &TrackSpec) {
        let sample_rate = spec.media_timescale;
        let channel_configuration = spec.channel_configuration;
        let frequency_index = RANDOM_ACCESS_FREQ
            .iter()
            .position(|&rate| rate == sample_rate)
            .expect("测试夹具采样率不在 AAC 表中") as u8;
        let asc_bits = (u16::from(AAC_LC_OBJECT_TYPE) << 11)
            | (u16::from(frequency_index) << 7)
            | (u16::from(channel_configuration) << 3);
        let asc = spec
            .asc_override
            .clone()
            .unwrap_or_else(|| asc_bits.to_be_bytes().to_vec());

        let mut specific = BoxWriter::new();
        fixture_descriptor(&mut specific, 0x05, &asc);
        let specific = specific.into_vec();

        let mut decoder = BoxWriter::new();
        decoder.u8(0x40);
        decoder.u8(0x15);
        decoder.u24(0);
        decoder.u32(128_000);
        decoder.u32(120_000);
        decoder.bytes(&specific);
        let decoder = decoder.into_vec();

        let mut decoder_descriptor = BoxWriter::new();
        fixture_descriptor(&mut decoder_descriptor, 0x04, &decoder);
        let decoder_descriptor = decoder_descriptor.into_vec();

        let mut sl = BoxWriter::new();
        sl.u8(0x02);
        let sl = sl.into_vec();
        let mut sl_descriptor = BoxWriter::new();
        fixture_descriptor(&mut sl_descriptor, 0x06, &sl);
        let sl_descriptor = sl_descriptor.into_vec();

        let mut es = BoxWriter::new();
        es.u16(spec.track_id as u16);
        es.u8(0);
        es.bytes(&decoder_descriptor);
        es.bytes(&sl_descriptor);
        let es = es.into_vec();

        let start = writer.start_box(b"esds");
        writer.fullbox(0, 0);
        fixture_descriptor(writer, 0x03, &es);
        writer.end_box(start);
    }

    fn fixture_sample_entry(writer: &mut BoxWriter, spec: &TrackSpec) {
        match spec.kind {
            TrackKind::Video => {
                let entry = writer.start_box(b"avc1");
                writer.bytes(&[0u8; 6]);
                writer.u16(1);
                writer.bytes(&[0u8; 16]);
                writer.u16(spec.width);
                writer.u16(spec.height);
                writer.u32(0x0048_0000);
                writer.u32(0x0048_0000);
                writer.u32(0);
                writer.u16(1);
                writer.bytes(&[0u8; 32]);
                writer.u16(0x0018);
                writer.i16(-1);
                let avcc = writer.start_box(b"avcC");
                let (profile, compatibility, level, extension) = spec
                    .avc_profile
                    .clone()
                    .unwrap_or_else(|| (0x4d, 0x40, 0x0a, Vec::new()));
                writer.u8(1);
                writer.u8(profile);
                writer.u8(compatibility);
                writer.u8(level);
                writer.u8(0xff);
                writer.u8(0xe1);
                writer.u16(TEST_SPS.len() as u16);
                writer.bytes(TEST_SPS);
                writer.u8(1);
                writer.u16(TEST_PPS.len() as u16);
                writer.bytes(TEST_PPS);
                writer.bytes(&extension);
                writer.end_box(avcc);
                if let Some((horizontal, vertical)) = spec.pasp {
                    let pasp = writer.start_box(b"pasp");
                    writer.u32(horizontal);
                    writer.u32(vertical);
                    writer.end_box(pasp);
                }
                if let Some(fiel) = &spec.fiel {
                    let fiel_box = writer.start_box(b"fiel");
                    writer.bytes(fiel);
                    writer.end_box(fiel_box);
                }
                if let Some(chrm) = &spec.chrm {
                    let chrm_box = writer.start_box(b"chrm");
                    writer.bytes(chrm);
                    writer.end_box(chrm_box);
                }
                let btrt = writer.start_box(b"btrt");
                writer.u32(0);
                writer.u32(2_000_000);
                writer.u32(1_500_000);
                writer.end_box(btrt);
                writer.end_box(entry);
            }
            TrackKind::Audio => {
                let entry = writer.start_box(b"mp4a");
                writer.bytes(&[0u8; 6]);
                writer.u16(1);
                writer.u16(0);
                writer.u16(0);
                writer.u32(0);
                writer.u16(u16::from(spec.channel_configuration));
                writer.u16(16);
                writer.u16(0);
                writer.u16(0);
                writer.u32(spec.media_timescale << 16);
                fixture_esds(writer, spec);
                let btrt = writer.start_box(b"btrt");
                writer.u32(0);
                writer.u32(128_000);
                writer.u32(120_000);
                writer.end_box(btrt);
                writer.end_box(entry);
            }
        }
    }

    fn fixture_stsc_entries(chunk_samples: &[u32]) -> Vec<(u32, u32)> {
        let mut entries: Vec<(u32, u32)> = Vec::new();
        for (index, &samples) in chunk_samples.iter().enumerate() {
            if entries.last().map(|&(_, previous)| previous) != Some(samples) {
                entries.push((index as u32 + 1, samples));
            }
        }
        entries
    }

    fn build_fixture_moov(
        movie_timescale: u32,
        specs: &[TrackSpec],
        chunk_offsets: &[Vec<u64>],
    ) -> Vec<u8> {
        let track_movie_durations: Vec<u64> = specs
            .iter()
            .map(|spec| match &spec.edits {
                Some(entries) => entries.iter().map(|entry| entry.segment_duration).sum(),
                None if spec.kind == TrackKind::Audio => fixture_rescale(
                    spec.media_duration() - AAC_FRAME_SAMPLES,
                    spec.media_timescale,
                    movie_timescale,
                ),
                None => fixture_rescale(
                    spec.media_duration(),
                    spec.media_timescale,
                    movie_timescale,
                ),
            })
            .collect();
        let movie_duration = track_movie_durations.iter().copied().max().unwrap_or(0);

        let mut writer = BoxWriter::new();
        let moov = writer.start_box(b"moov");
        let mvhd = writer.start_box(b"mvhd");
        let mvhd_version = u8::from(movie_duration > u64::from(u32::MAX));
        writer.fullbox(mvhd_version, 0);
        if mvhd_version == 0 {
            writer.u32(0);
            writer.u32(0);
            writer.u32(movie_timescale);
            writer.u32(movie_duration as u32);
        } else {
            writer.u64(0);
            writer.u64(0);
            writer.u32(movie_timescale);
            writer.u64(movie_duration);
        }
        writer.u32(0x0001_0000);
        writer.u16(0x0100);
        writer.u16(0);
        writer.u32(0);
        writer.u32(0);
        write_identity_matrix(&mut writer);
        for _ in 0..6 {
            writer.u32(0);
        }
        writer.u32(specs.len() as u32 + 1);
        writer.end_box(mvhd);

        for (index, spec) in specs.iter().enumerate() {
            let trak = writer.start_box(b"trak");
            let tkhd = writer.start_box(b"tkhd");
            let tkhd_version = u8::from(track_movie_durations[index] > u64::from(u32::MAX));
            writer.fullbox(tkhd_version, 3);
            if tkhd_version == 0 {
                writer.u32(0);
                writer.u32(0);
                writer.u32(spec.track_id);
                writer.u32(0);
                writer.u32(track_movie_durations[index] as u32);
            } else {
                writer.u64(0);
                writer.u64(0);
                writer.u32(spec.track_id);
                writer.u32(0);
                writer.u64(track_movie_durations[index]);
            }
            writer.u32(0);
            writer.u32(0);
            writer.i16(0);
            writer.i16(0);
            writer.u16(if spec.kind == TrackKind::Audio { 0x0100 } else { 0 });
            writer.u16(0);
            write_identity_matrix(&mut writer);
            if spec.kind == TrackKind::Video {
                writer.u32(u32::from(spec.width) << 16);
                writer.u32(u32::from(spec.height) << 16);
            } else {
                writer.u32(0);
                writer.u32(0);
            }
            writer.end_box(tkhd);

            if let Some(entries) = &spec.edits {
                let edts = writer.start_box(b"edts");
                let elst = writer.start_box(b"elst");
                let elst_v1 = entries.iter().any(|entry| {
                    entry.segment_duration > u64::from(u32::MAX)
                        || entry.media_time < i64::from(i32::MIN)
                        || entry.media_time > i64::from(i32::MAX)
                });
                writer.fullbox(u8::from(elst_v1), 0);
                writer.u32(entries.len() as u32);
                for entry in entries {
                    if elst_v1 {
                        writer.u64(entry.segment_duration);
                        writer.i64(entry.media_time);
                    } else {
                        writer.u32(entry.segment_duration as u32);
                        writer.i32(entry.media_time as i32);
                    }
                    writer.i16(1);
                    writer.i16(0);
                }
                writer.end_box(elst);
                writer.end_box(edts);
            }

            let mdia = writer.start_box(b"mdia");
            let media_duration = spec.media_duration();
            let mdhd = writer.start_box(b"mdhd");
            let mdhd_version = u8::from(media_duration > u64::from(u32::MAX));
            writer.fullbox(mdhd_version, 0);
            if mdhd_version == 0 {
                writer.u32(0);
                writer.u32(0);
                writer.u32(spec.media_timescale);
                writer.u32(media_duration as u32);
            } else {
                writer.u64(0);
                writer.u64(0);
                writer.u32(spec.media_timescale);
                writer.u64(media_duration);
            }
            writer.u16(0x7FFF);
            writer.u16(0);
            writer.end_box(mdhd);
            let hdlr = writer.start_box(b"hdlr");
            writer.fullbox(0, 0);
            writer.u32(0);
            writer.bytes(match spec.kind {
                TrackKind::Video => b"vide",
                TrackKind::Audio => b"soun",
            });
            writer.u32(0);
            writer.u32(0);
            writer.u32(0);
            writer.bytes(match spec.kind {
                TrackKind::Video => b"VideoHandler\0",
                TrackKind::Audio => b"SoundHandler\0",
            });
            writer.end_box(hdlr);

            let minf = writer.start_box(b"minf");
            match spec.kind {
                TrackKind::Video => {
                    let vmhd = writer.start_box(b"vmhd");
                    writer.fullbox(0, 1);
                    writer.u16(0);
                    writer.u16(0);
                    writer.u16(0);
                    writer.u16(0);
                    writer.end_box(vmhd);
                }
                TrackKind::Audio => {
                    let smhd = writer.start_box(b"smhd");
                    writer.fullbox(0, 0);
                    writer.i16(0);
                    writer.u16(0);
                    writer.end_box(smhd);
                }
            }
            let dinf = writer.start_box(b"dinf");
            let dref = writer.start_box(b"dref");
            writer.fullbox(0, 0);
            writer.u32(1);
            let url = writer.start_box(b"url ");
            writer.fullbox(0, 1);
            writer.end_box(url);
            writer.end_box(dref);
            writer.end_box(dinf);

            let stbl = writer.start_box(b"stbl");
            let stsd = writer.start_box(b"stsd");
            writer.fullbox(0, 0);
            writer.u32(1);
            fixture_sample_entry(&mut writer, spec);
            writer.end_box(stsd);
            let stts = writer.start_box(b"stts");
            writer.fullbox(0, 0);
            writer.u32(spec.stts.len() as u32);
            for &(count, delta) in &spec.stts {
                writer.u32(count);
                writer.u32(delta);
            }
            writer.end_box(stts);
            if let Some(stss) = &spec.stss {
                let stss_box = writer.start_box(b"stss");
                writer.fullbox(0, 0);
                writer.u32(stss.len() as u32);
                for &sample in stss {
                    writer.u32(sample);
                }
                writer.end_box(stss_box);
            }
            if let Some(sdtp) = &spec.sdtp {
                let sdtp_box = writer.start_box(b"sdtp");
                writer.bytes(sdtp);
                writer.end_box(sdtp_box);
            }
            if let Some(ctts) = &spec.ctts {
                let signed = ctts.iter().any(|&(_, offset)| offset < 0);
                let ctts_box = writer.start_box(b"ctts");
                writer.fullbox(u8::from(signed), 0);
                writer.u32(ctts.len() as u32);
                for &(count, offset) in ctts {
                    writer.u32(count);
                    if signed {
                        writer.i32(offset as i32);
                    } else {
                        writer.u32(offset as u32);
                    }
                }
                writer.end_box(ctts_box);
            }
            let stsc = writer.start_box(b"stsc");
            let stsc_entries = fixture_stsc_entries(&spec.chunk_samples);
            writer.fullbox(0, 0);
            writer.u32(stsc_entries.len() as u32);
            for (first_chunk, samples_per_chunk) in stsc_entries {
                writer.u32(first_chunk);
                writer.u32(samples_per_chunk);
                writer.u32(1);
            }
            writer.end_box(stsc);
            let stsz = writer.start_box(b"stsz");
            writer.fullbox(0, 0);
            writer.u32(0);
            writer.u32(spec.sample_sizes.len() as u32);
            for &size in &spec.sample_sizes {
                writer.u32(size);
            }
            writer.end_box(stsz);
            let chunk_table = writer.start_box(if spec.use_co64 { b"co64" } else { b"stco" });
            writer.fullbox(0, 0);
            writer.u32(chunk_offsets[index].len() as u32);
            for &offset in &chunk_offsets[index] {
                if spec.use_co64 {
                    writer.u64(offset);
                } else {
                    writer.u32(offset as u32);
                }
            }
            writer.end_box(chunk_table);
            if spec.kind == TrackKind::Audio {
                let sgpd = writer.start_box(b"sgpd");
                writer.fullbox(1, 0);
                writer.bytes(b"roll");
                writer.u32(2);
                writer.u32(1);
                writer.i16(-1);
                writer.end_box(sgpd);
                let sbgp = writer.start_box(b"sbgp");
                writer.fullbox(0, 0);
                writer.bytes(b"roll");
                writer.u32(1);
                writer.u32(spec.sample_sizes.len() as u32);
                writer.u32(1);
                writer.end_box(sbgp);
            }
            writer.end_box(stbl);
            writer.end_box(minf);
            writer.end_box(mdia);
            writer.end_box(trak);
        }
        let udta = writer.start_box(b"udta");
        writer.end_box(udta);
        writer.end_box(moov);
        writer.into_vec()
    }

    fn build_fixture(movie_timescale: u32, video: TrackSpec, audio: Option<TrackSpec>) -> BuiltFixture {
        let mut specs = vec![video];
        if let Some(audio) = audio {
            specs.push(audio);
        }
        let mut expected_tracks = Vec::new();
        for spec in &specs {
            assert_eq!(
                spec.chunk_samples.iter().sum::<u32>() as usize,
                spec.sample_sizes.len(),
                "夹具数据块样本数与样本数不一致"
            );
            let seed = match spec.kind {
                TrackKind::Video => 0x1a_u8,
                TrackKind::Audio => 0x7c_u8,
            } ^ spec.track_id as u8;
            let samples: Vec<Vec<u8>> = spec
                .sample_sizes
                .iter()
                .enumerate()
                .map(|(sample_index, &size)| {
                    (0..size as usize)
                        .map(|byte_index| {
                            seed.wrapping_add((sample_index as u8).wrapping_mul(13))
                                .wrapping_add((byte_index as u8).wrapping_mul(7))
                        })
                        .collect()
                })
                .collect();
            let mut chunks = Vec::new();
            let mut sample_index = 0usize;
            for &count in &spec.chunk_samples {
                let end = sample_index + count as usize;
                let mut chunk = Vec::new();
                for sample in &samples[sample_index..end] {
                    chunk.extend_from_slice(sample);
                }
                chunks.push(chunk);
                sample_index = end;
            }
            expected_tracks.push(ExpectedTrack {
                samples,
                chunks,
                chunk_sample_counts: spec.chunk_samples.clone(),
            });
        }

        let ftyp = fixture_ftyp();
        let free = {
            let mut writer = BoxWriter::new();
            let start = writer.start_box(b"free");
            writer.end_box(start);
            writer.into_vec()
        };
        let mdat_header_len = 8usize;
        let payload_start = ftyp.len() + free.len() + mdat_header_len;
        let max_chunks = expected_tracks
            .iter()
            .map(|track| track.chunks.len())
            .max()
            .unwrap_or(0);
        let mut payload = Vec::new();
        let mut chunk_offsets = vec![Vec::new(); specs.len()];
        for chunk_index in 0..max_chunks {
            for (track_index, track) in expected_tracks.iter().enumerate() {
                if let Some(chunk) = track.chunks.get(chunk_index) {
                    chunk_offsets[track_index]
                        .push((payload_start + payload.len()) as u64);
                    payload.extend_from_slice(chunk);
                }
            }
        }
        let moov = build_fixture_moov(movie_timescale, &specs, &chunk_offsets);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ftyp);
        bytes.extend_from_slice(&free);
        bytes.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&moov);
        let mut expected = expected_tracks.into_iter();
        let video_track = expected.next().expect("缺少视频轨夹具");
        let audio_track = expected.next();
        BuiltFixture {
            bytes,
            video: video_track,
            audio: audio_track,
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct BoxSpan {
        start: usize,
        size: usize,
        header: usize,
        typ: [u8; 4],
    }

    impl BoxSpan {
        fn payload_start(self) -> usize {
            self.start + self.header
        }

        fn payload_end(self) -> usize {
            self.start + self.size
        }

        fn payload<'a>(self, data: &'a [u8]) -> &'a [u8] {
            &data[self.payload_start()..self.payload_end()]
        }
    }

    fn parse_spans(data: &[u8], mut position: usize, end: usize) -> Vec<BoxSpan> {
        let mut spans = Vec::new();
        while position < end {
            assert!(end - position >= 8, "测试解析器发现尾部残留字节");
            let size32 = u32::from_be_bytes([
                data[position],
                data[position + 1],
                data[position + 2],
                data[position + 3],
            ]);
            let typ = [
                data[position + 4],
                data[position + 5],
                data[position + 6],
                data[position + 7],
            ];
            let (size, header) = if size32 == 1 {
                assert!(end - position >= 16, "测试解析器发现 64 位头部越界");
                let large = u64::from_be_bytes([
                    data[position + 8],
                    data[position + 9],
                    data[position + 10],
                    data[position + 11],
                    data[position + 12],
                    data[position + 13],
                    data[position + 14],
                    data[position + 15],
                ]);
                (usize::try_from(large).expect("box 大小超出 usize"), 16usize)
            } else {
                assert!(size32 >= 8, "测试解析器发现非法 box 大小");
                (size32 as usize, 8usize)
            };
            assert!(size >= header && position + size <= end, "测试解析器发现 box 越界");
            spans.push(BoxSpan {
                start: position,
                size,
                header,
                typ,
            });
            position += size;
        }
        spans
    }

    fn top_spans(data: &[u8]) -> Vec<BoxSpan> {
        parse_spans(data, 0, data.len())
    }

    fn top_box(data: &[u8], typ: &[u8; 4]) -> BoxSpan {
        let matches: Vec<BoxSpan> = top_spans(data)
            .into_iter()
            .filter(|span| &span.typ == typ)
            .collect();
        assert_eq!(matches.len(), 1, "顶层 box `{}` 数量异常", box_name(typ));
        matches[0]
    }

    fn payload_spans(data: &[u8], parent: BoxSpan) -> Vec<BoxSpan> {
        parse_spans(data, parent.payload_start(), parent.payload_end())
    }

    fn child_spans(data: &[u8], parent: BoxSpan, typ: &[u8; 4]) -> Vec<BoxSpan> {
        payload_spans(data, parent)
            .into_iter()
            .filter(|span| &span.typ == typ)
            .collect()
    }

    fn child(data: &[u8], parent: BoxSpan, typ: &[u8; 4]) -> BoxSpan {
        let matches = child_spans(data, parent, typ);
        assert_eq!(
            matches.len(),
            1,
            "容器内 box `{}` 数量异常",
            box_name(typ)
        );
        matches[0]
    }

    fn path_box(data: &[u8], root: BoxSpan, path: &[&[u8; 4]]) -> BoxSpan {
        let mut current = root;
        for typ in path {
            current = child(data, current, typ);
        }
        current
    }

    fn be_u16(data: &[u8], position: usize) -> u16 {
        u16::from_be_bytes([data[position], data[position + 1]])
    }

    fn be_i16(data: &[u8], position: usize) -> i16 {
        i16::from_be_bytes([data[position], data[position + 1]])
    }

    fn be_u32(data: &[u8], position: usize) -> u32 {
        u32::from_be_bytes([
            data[position],
            data[position + 1],
            data[position + 2],
            data[position + 3],
        ])
    }

    fn be_i32(data: &[u8], position: usize) -> i32 {
        i32::from_be_bytes([
            data[position],
            data[position + 1],
            data[position + 2],
            data[position + 3],
        ])
    }

    fn be_u64(data: &[u8], position: usize) -> u64 {
        u64::from_be_bytes([
            data[position],
            data[position + 1],
            data[position + 2],
            data[position + 3],
            data[position + 4],
            data[position + 5],
            data[position + 6],
            data[position + 7],
        ])
    }

    fn be_i64(data: &[u8], position: usize) -> i64 {
        i64::from_be_bytes([
            data[position],
            data[position + 1],
            data[position + 2],
            data[position + 3],
            data[position + 4],
            data[position + 5],
            data[position + 6],
            data[position + 7],
        ])
    }

    fn fullbox_at(data: &[u8], payload_start: usize) -> (u8, u32) {
        let version = data[payload_start];
        let flags = (u32::from(data[payload_start + 1]) << 16)
            | (u32::from(data[payload_start + 2]) << 8)
            | u32::from(data[payload_start + 3]);
        (version, flags)
    }

    struct OutTrack {
        kind: TrackKind,
        handler_component_type: [u8; 4],
        handler_subtype: [u8; 4],
        handler_name: String,
        tkhd_version: u8,
        tkhd_flags: u32,
        track_id: u32,
        tkhd_duration: u64,
        tkhd_width_fixed: u32,
        tkhd_height_fixed: u32,
        tkhd_volume: u16,
        mdhd_version: u8,
        media_timescale: u32,
        media_duration: u64,
        edits: Vec<EditEntry>,
        elst_version: Option<u8>,
        stts: Vec<(u32, u32)>,
        ctts_version: Option<u8>,
        ctts: Vec<(u32, i64)>,
        stss: Vec<u32>,
        stsc: Vec<(u32, u32)>,
        stsz_sample_size: u32,
        stsz_entries: Vec<u32>,
        sample_count: u32,
        chunk_box_type: [u8; 4],
        chunk_offsets: Vec<u64>,
        sample_entry_type: [u8; 4],
        sample_entry_payload: Vec<u8>,
        sdtp_payload: Vec<u8>,
        sgpd_payload: Vec<u8>,
        sbgp_payload: Vec<u8>,
        minf_hdlr_component: [u8; 4],
        minf_hdlr_subtype: [u8; 4],
        vmhd_or_smhd_type: [u8; 4],
        dref_url_flags: u32,
    }

    struct OutMovie {
        ftyp_major: [u8; 4],
        ftyp_minor: u32,
        ftyp_compatible: Vec<[u8; 4]>,
        mvhd_version: u8,
        movie_timescale: u32,
        movie_duration: u64,
        next_track_id: u32,
        tracks: Vec<OutTrack>,
        mdat_header_len: usize,
        mdat_payload_start: usize,
        mdat_payload_len: usize,
    }

    fn parse_output_movie(data: &[u8]) -> OutMovie {
        let tops = top_spans(data);
        assert_eq!(tops.len(), 3, "输出顶层应只有 ftyp/moov/mdat");
        assert_eq!(&tops[0].typ, b"ftyp");
        assert_eq!(&tops[1].typ, b"moov");
        assert_eq!(&tops[2].typ, b"mdat");
        let ftyp = tops[0];
        let moov = tops[1];
        let mdat = tops[2];
        assert_eq!(ftyp.size, 20);
        let ftyp_payload = ftyp.payload(data);
        let ftyp_major = [
            ftyp_payload[0],
            ftyp_payload[1],
            ftyp_payload[2],
            ftyp_payload[3],
        ];
        let ftyp_minor = be_u32(ftyp_payload, 4);
        let ftyp_compatible = ftyp_payload[8..]
            .chunks_exact(4)
            .map(|chunk| [chunk[0], chunk[1], chunk[2], chunk[3]])
            .collect();
        assert_eq!(mdat.start, moov.payload_end());
        assert_eq!(mdat.payload_end(), data.len());

        let mvhd = child(data, moov, b"mvhd");
        let (mvhd_version, mvhd_flags) = fullbox_at(data, mvhd.payload_start());
        assert_eq!(mvhd_flags, 0);
        let (movie_timescale, movie_duration, next_track_id) = match mvhd_version {
            0 => (
                be_u32(data, mvhd.payload_start() + 12),
                u64::from(be_u32(data, mvhd.payload_start() + 16)),
                be_u32(data, mvhd.payload_start() + 96),
            ),
            1 => (
                be_u32(data, mvhd.payload_start() + 20),
                be_u64(data, mvhd.payload_start() + 24),
                be_u32(data, mvhd.payload_start() + 108),
            ),
            other => panic!("意外 mvhd 版本 {other}"),
        };
        assert_eq!(
            mvhd.size,
            if mvhd_version == 0 { 108 } else { 120 },
            "mvhd 长度异常"
        );

        let mut tracks = Vec::new();
        for trak in child_spans(data, moov, b"trak") {
            let tkhd = child(data, trak, b"tkhd");
            let (tkhd_version, tkhd_flags) = fullbox_at(data, tkhd.payload_start());
            let (track_id, tkhd_duration, tkhd_width_fixed, tkhd_height_fixed, tkhd_volume) =
                match tkhd_version {
                    0 => (
                        be_u32(data, tkhd.payload_start() + 12),
                        u64::from(be_u32(data, tkhd.payload_start() + 20)),
                        be_u32(data, tkhd.payload_start() + 76),
                        be_u32(data, tkhd.payload_start() + 80),
                        be_u16(data, tkhd.payload_start() + 36),
                    ),
                    1 => (
                        be_u32(data, tkhd.payload_start() + 20),
                        be_u64(data, tkhd.payload_start() + 28),
                        be_u32(data, tkhd.payload_start() + 88),
                        be_u32(data, tkhd.payload_start() + 92),
                        be_u16(data, tkhd.payload_start() + 48),
                    ),
                    other => panic!("意外 tkhd 版本 {other}"),
                };
            assert_eq!(
                tkhd.size,
                if tkhd_version == 0 { 92 } else { 104 },
                "tkhd 长度异常"
            );

            let mut edits = Vec::new();
            let mut elst_version = None;
            if let Some(edts) = child_spans(data, trak, b"edts").into_iter().next() {
                let elst = child(data, edts, b"elst");
                let (version, flags) = fullbox_at(data, elst.payload_start());
                assert_eq!(flags, 0);
                elst_version = Some(version);
                let count = be_u32(data, elst.payload_start() + 4);
                assert!((1..=2).contains(&count));
                let mut offset = elst.payload_start() + 8;
                for _ in 0..count {
                    let entry = match version {
                        0 => {
                            let entry = EditEntry {
                                segment_duration: u64::from(be_u32(data, offset)),
                                media_time: i64::from(be_i32(data, offset + 4)),
                            };
                            offset += 12;
                            entry
                        }
                        1 => {
                            let entry = EditEntry {
                                segment_duration: be_u64(data, offset),
                                media_time: be_i64(data, offset + 8),
                            };
                            offset += 20;
                            entry
                        }
                        other => panic!("意外 elst 版本 {other}"),
                    };
                    assert_eq!(be_i16(data, offset - 4), 1);
                    assert_eq!(be_i16(data, offset - 2), 0);
                    edits.push(entry);
                }
                assert_eq!(offset, elst.payload_end());
            }

            let mdia = child(data, trak, b"mdia");
            let mdhd = child(data, mdia, b"mdhd");
            let (mdhd_version, mdhd_flags) = fullbox_at(data, mdhd.payload_start());
            assert_eq!(mdhd_flags, 0);
            let (media_timescale, media_duration) = match mdhd_version {
                0 => (
                    be_u32(data, mdhd.payload_start() + 12),
                    u64::from(be_u32(data, mdhd.payload_start() + 16)),
                ),
                1 => (
                    be_u32(data, mdhd.payload_start() + 20),
                    be_u64(data, mdhd.payload_start() + 24),
                ),
                other => panic!("意外 mdhd 版本 {other}"),
            };
            assert_eq!(
                mdhd.size,
                if mdhd_version == 0 { 32 } else { 44 },
                "mdhd 长度异常"
            );
            let hdlr = child(data, mdia, b"hdlr");
            let (hdlr_version, hdlr_flags) = fullbox_at(data, hdlr.payload_start());
            assert_eq!((hdlr_version, hdlr_flags), (0, 0));
            let handler_component_type = [
                data[hdlr.payload_start() + 4],
                data[hdlr.payload_start() + 5],
                data[hdlr.payload_start() + 6],
                data[hdlr.payload_start() + 7],
            ];
            let handler_subtype = [
                data[hdlr.payload_start() + 8],
                data[hdlr.payload_start() + 9],
                data[hdlr.payload_start() + 10],
                data[hdlr.payload_start() + 11],
            ];
            let name_len = data[hdlr.payload_start() + 24] as usize;
            assert_eq!(
                hdlr.payload_end() - hdlr.payload_start(),
                25 + name_len,
                "hdlr 名称长度异常"
            );
            let handler_name = String::from_utf8(
                data[hdlr.payload_start() + 25..hdlr.payload_start() + 25 + name_len].to_vec(),
            )
            .unwrap();
            let kind = match &handler_subtype {
                b"vide" => TrackKind::Video,
                b"soun" => TrackKind::Audio,
                other => panic!("意外 handler 类型 {:?}", other),
            };

            let minf = child(data, mdia, b"minf");
            let minf_children = payload_spans(data, minf);
            assert!(minf_children.iter().any(|span| &span.typ == b"dinf"));
            let vmhd_or_smhd = minf_children
                .iter()
                .find(|span| &span.typ == b"vmhd" || &span.typ == b"smhd")
                .copied()
                .expect("minf 缺少媒体头");
            let minf_hdlr = child(data, minf, b"hdlr");
            let minf_hdlr_component = [
                data[minf_hdlr.payload_start() + 4],
                data[minf_hdlr.payload_start() + 5],
                data[minf_hdlr.payload_start() + 6],
                data[minf_hdlr.payload_start() + 7],
            ];
            let minf_hdlr_subtype = [
                data[minf_hdlr.payload_start() + 8],
                data[minf_hdlr.payload_start() + 9],
                data[minf_hdlr.payload_start() + 10],
                data[minf_hdlr.payload_start() + 11],
            ];
            let dref = path_box(data, minf, &[b"dinf", b"dref"]);
            let dref_entries = parse_spans(data, dref.payload_start() + 8, dref.payload_end());
            assert_eq!(dref_entries.len(), 1);
            assert_eq!(&dref_entries[0].typ, b"url ");
            let (_, dref_url_flags) = fullbox_at(data, dref_entries[0].payload_start());

            let stbl = child(data, minf, b"stbl");
            let stsd = child(data, stbl, b"stsd");
            let (stsd_version, stsd_flags) = fullbox_at(data, stsd.payload_start());
            assert_eq!((stsd_version, stsd_flags), (0, 0));
            assert_eq!(be_u32(data, stsd.payload_start() + 4), 1);
            let entries = parse_spans(data, stsd.payload_start() + 8, stsd.payload_end());
            assert_eq!(entries.len(), 1);
            let sample_entry_type = entries[0].typ;
            let sample_entry_payload = entries[0].payload(data).to_vec();

            let stts_box = child(data, stbl, b"stts");
            let (stts_version, stts_flags) = fullbox_at(data, stts_box.payload_start());
            assert_eq!((stts_version, stts_flags), (0, 0));
            let stts_count = be_u32(data, stts_box.payload_start() + 4) as usize;
            let mut stts = Vec::with_capacity(stts_count);
            for index in 0..stts_count {
                let base = stts_box.payload_start() + 8 + index * 8;
                stts.push((be_u32(data, base), be_u32(data, base + 4)));
            }
            assert_eq!(stts_box.payload_end(), stts_box.payload_start() + 8 + stts_count * 8);

            let mut stss = Vec::new();
            if let Some(stss_box) = child_spans(data, stbl, b"stss").into_iter().next() {
                let (version, flags) = fullbox_at(data, stss_box.payload_start());
                assert_eq!((version, flags), (0, 0));
                let count = be_u32(data, stss_box.payload_start() + 4) as usize;
                for index in 0..count {
                    stss.push(be_u32(data, stss_box.payload_start() + 8 + index * 4));
                }
                assert_eq!(
                    stss_box.payload_end(),
                    stss_box.payload_start() + 8 + count * 4
                );
            }

            let mut ctts_version = None;
            let mut ctts = Vec::new();
            if let Some(ctts_box) = child_spans(data, stbl, b"ctts").into_iter().next() {
                let (version, flags) = fullbox_at(data, ctts_box.payload_start());
                assert!(version <= 1);
                assert_eq!(flags, 0);
                ctts_version = Some(version);
                let count = be_u32(data, ctts_box.payload_start() + 4) as usize;
                for index in 0..count {
                    let base = ctts_box.payload_start() + 8 + index * 8;
                    let offset = if version == 0 {
                        i64::from(be_u32(data, base + 4))
                    } else {
                        i64::from(be_i32(data, base + 4))
                    };
                    ctts.push((be_u32(data, base), offset));
                }
                assert_eq!(
                    ctts_box.payload_end(),
                    ctts_box.payload_start() + 8 + count * 8
                );
            }

            let stsc_box = child(data, stbl, b"stsc");
            let (stsc_version, stsc_flags) = fullbox_at(data, stsc_box.payload_start());
            assert_eq!((stsc_version, stsc_flags), (0, 0));
            let stsc_count = be_u32(data, stsc_box.payload_start() + 4) as usize;
            let mut stsc = Vec::with_capacity(stsc_count);
            for index in 0..stsc_count {
                let base = stsc_box.payload_start() + 8 + index * 12;
                assert_eq!(be_u32(data, base + 8), 1);
                stsc.push((be_u32(data, base), be_u32(data, base + 4)));
            }
            assert_eq!(
                stsc_box.payload_end(),
                stsc_box.payload_start() + 8 + stsc_count * 12
            );

            let stsz_box = child(data, stbl, b"stsz");
            let (stsz_version, stsz_flags) = fullbox_at(data, stsz_box.payload_start());
            assert_eq!((stsz_version, stsz_flags), (0, 0));
            let stsz_sample_size = be_u32(data, stsz_box.payload_start() + 4);
            let sample_count = be_u32(data, stsz_box.payload_start() + 8);
            let mut stsz_entries = Vec::new();
            if stsz_sample_size == 0 {
                for index in 0..sample_count as usize {
                    stsz_entries.push(be_u32(data, stsz_box.payload_start() + 12 + index * 4));
                }
                assert_eq!(
                    stsz_box.payload_end(),
                    stsz_box.payload_start() + 12 + sample_count as usize * 4
                );
            } else {
                assert_eq!(stsz_box.payload_end(), stsz_box.payload_start() + 12);
            }

            let chunk_box = payload_spans(data, stbl)
                .into_iter()
                .find(|span| &span.typ == b"stco" || &span.typ == b"co64")
                .expect("stbl 缺少 stco/co64");
            let chunk_box_type = chunk_box.typ;
            let (chunk_version, chunk_flags) = fullbox_at(data, chunk_box.payload_start());
            assert_eq!((chunk_version, chunk_flags), (0, 0));
            let chunk_count = be_u32(data, chunk_box.payload_start() + 4) as usize;
            let mut chunk_offsets = Vec::with_capacity(chunk_count);
            for index in 0..chunk_count {
                if &chunk_box_type == b"stco" {
                    chunk_offsets.push(u64::from(be_u32(
                        data,
                        chunk_box.payload_start() + 8 + index * 4,
                    )));
                } else {
                    chunk_offsets.push(be_u64(
                        data,
                        chunk_box.payload_start() + 8 + index * 8,
                    ));
                }
            }

            let sgpd_payload = child_spans(data, stbl, b"sgpd")
                .first()
                .map(|span| span.payload(data).to_vec())
                .unwrap_or_default();
            let sdtp_payload = child_spans(data, stbl, b"sdtp")
                .first()
                .map(|span| span.payload(data).to_vec())
                .unwrap_or_default();
            let sbgp_payload = child_spans(data, stbl, b"sbgp")
                .first()
                .map(|span| span.payload(data).to_vec())
                .unwrap_or_default();

            tracks.push(OutTrack {
                kind,
                handler_component_type,
                handler_subtype,
                handler_name,
                tkhd_version,
                tkhd_flags,
                track_id,
                tkhd_duration,
                tkhd_width_fixed,
                tkhd_height_fixed,
                tkhd_volume,
                mdhd_version,
                media_timescale,
                media_duration,
                edits,
                elst_version,
                stts,
                ctts_version,
                ctts,
                stss,
                stsc,
                stsz_sample_size,
                stsz_entries,
                sample_count,
                chunk_box_type,
                chunk_offsets,
                sample_entry_type,
                sample_entry_payload,
                sdtp_payload,
                sgpd_payload,
                sbgp_payload,
                minf_hdlr_component: minf_hdlr_component,
                minf_hdlr_subtype,
                vmhd_or_smhd_type: vmhd_or_smhd.typ,
                dref_url_flags,
            });
        }

        OutMovie {
            ftyp_major,
            ftyp_minor,
            ftyp_compatible,
            mvhd_version,
            movie_timescale,
            movie_duration,
            next_track_id,
            tracks,
            mdat_header_len: mdat.header,
            mdat_payload_start: mdat.payload_start(),
            mdat_payload_len: mdat.size - mdat.header,
        }
    }

    fn remux_bytes(input: &[u8]) -> (Vec<u8>, RemuxReport) {
        let mut output = Cursor::new(Vec::new());
        let report = remux(Cursor::new(input), &mut output).expect("remux 应成功");
        (output.into_inner(), report)
    }

    fn remux_bytes_with(input: &[u8], options: &RemuxOptions) -> (Vec<u8>, RemuxReport) {
        let mut output = Cursor::new(Vec::new());
        let report =
            remux_with_options(Cursor::new(input), &mut output, options).expect("remux 应成功");
        (output.into_inner(), report)
    }

    fn default_audio_edit() -> AudioEditSpec {
        AudioEditSpec {
            priming_frames: 1024,
            leading_padding_frames: 0,
            valid_pcm_frames: 48_000,
            presentation_start_frames: 0,
            submitted_pcm_frames: 48_000,
        }
    }

    fn audio_options(spec: AudioEditSpec) -> RemuxOptions {
        RemuxOptions {
            audio_edit: Some(spec),
        }
    }

    fn expected_esds_payload(es_id: u16, asc: &[u8], max_bitrate: u32, avg_bitrate: u32) -> Vec<u8> {
        let mut specific = BoxWriter::new();
        fixture_descriptor(&mut specific, 0x05, &asc);
        let specific = specific.into_vec();
        let mut decoder = BoxWriter::new();
        decoder.u8(0x40);
        decoder.u8(0x15);
        decoder.u24(0);
        decoder.u32(max_bitrate);
        decoder.u32(avg_bitrate);
        decoder.bytes(&specific);
        let decoder = decoder.into_vec();
        let mut decoder_descriptor = BoxWriter::new();
        fixture_descriptor(&mut decoder_descriptor, 0x04, &decoder);
        let decoder_descriptor = decoder_descriptor.into_vec();
        let mut sl = BoxWriter::new();
        sl.u8(0x02);
        let sl = sl.into_vec();
        let mut sl_descriptor = BoxWriter::new();
        fixture_descriptor(&mut sl_descriptor, 0x06, &sl);
        let sl_descriptor = sl_descriptor.into_vec();
        let mut es = BoxWriter::new();
        es.u16(es_id);
        es.u8(0);
        es.bytes(&decoder_descriptor);
        es.bytes(&sl_descriptor);
        let es = es.into_vec();
        let mut expected = BoxWriter::new();
        expected.fullbox(0, 0);
        fixture_descriptor(&mut expected, 0x03, &es);
        expected.into_vec()
    }

    fn verify_output_payloads(output: &[u8], movie: &OutMovie, fixture: &BuiltFixture) {
        let mut global_chunks: Vec<(usize, Vec<u8>)> = Vec::new();
        for track in &movie.tracks {
            let expected = match track.kind {
                TrackKind::Video => &fixture.video,
                TrackKind::Audio => fixture.audio.as_ref().expect("输出多出音频轨"),
            };
            assert_eq!(
                track.chunk_offsets.len(),
                expected.chunks.len(),
                "数据块数量与输入不一致"
            );
            let mut sample_sizes: Vec<u32> = Vec::new();
            match track.stsz_sample_size {
                0 => sample_sizes.extend_from_slice(&track.stsz_entries),
                size => sample_sizes.extend(
                    std::iter::repeat(size).take(track.sample_count as usize),
                ),
            }
            assert_eq!(sample_sizes.len(), track.sample_count as usize);
            let mut sample_index = 0usize;
            for (chunk_index, &offset) in track.chunk_offsets.iter().enumerate() {
                let expected_chunk = &expected.chunks[chunk_index];
                let mut chunk_bytes = 0usize;
                for _ in 0..expected.chunk_sample_counts[chunk_index] {
                    chunk_bytes += sample_sizes[sample_index] as usize;
                    sample_index += 1;
                }
                assert_eq!(chunk_bytes, expected_chunk.len(), "stsz 汇总与数据块大小不一致");
                let start = offset as usize;
                let end = start + expected_chunk.len();
                assert!(start >= movie.mdat_payload_start && end <= output.len());
                assert_eq!(
                    &output[start..end],
                    expected_chunk.as_slice(),
                    "输出数据块载荷与输入不一致"
                );
                global_chunks.push((start, expected_chunk.clone()));
            }
            assert_eq!(sample_index, sample_sizes.len());
        }
        global_chunks.sort_by_key(|&(offset, _)| offset);
        let mut cursor = movie.mdat_payload_start;
        for (offset, chunk) in &global_chunks {
            assert_eq!(*offset, cursor, "输出 mdat 载荷块未连续排列");
            cursor += chunk.len();
        }
        assert_eq!(
            cursor,
            movie.mdat_payload_start + movie.mdat_payload_len,
            "输出 mdat 载荷范围不一致"
        );
    }

    #[test]
    fn remuxes_controlled_mp4_into_quicktime_mov_with_rebuilt_tables() {
        let fixture = build_fixture(1000, TrackSpec::video(), Some(TrackSpec::audio()));
        let options = audio_options(default_audio_edit());
        let (output, report) = remux_bytes_with(&fixture.bytes, &options);
        let mut folder = TempFolder::new("files");
        let input_path = folder.write_file("fixture.mp4", &fixture.bytes);
        let output_path = folder.create_file("output.mov");
        let file_report = {
            let mut input_file = File::open(&input_path).unwrap();
            let mut output_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&output_path)
                .unwrap();
            remux_with_options(&mut input_file, &mut output_file, &options).unwrap()
        };
        assert_eq!(file_report, report);
        assert_eq!(fs::read(&output_path).unwrap(), output);
        let expected_payload: u64 = fixture
            .video
            .samples
            .iter()
            .chain(fixture.audio.as_ref().unwrap().samples.iter())
            .map(|sample| sample.len() as u64)
            .sum();
        assert_eq!(report.movie_timescale, 1000);
        assert_eq!(report.movie_duration, 1000);
        assert_eq!(report.payload_bytes, expected_payload);
        assert_eq!(report.file_bytes as usize, output.len());
        assert_eq!(report.tracks.len(), 2);
        let video_report = &report.tracks[0];
        assert_eq!(video_report.kind, TrackKind::Video);
        assert_eq!(video_report.track_id, 1);
        assert_eq!(video_report.media_timescale, 90_000);
        assert_eq!(video_report.media_duration, 90_000);
        assert_eq!(video_report.presentation_duration_movie, 1000);
        assert_eq!(video_report.sample_count, 30);
        assert_eq!(video_report.keyframe_count, Some(3));
        assert_eq!(video_report.edit_start_media_ticks, None);
        let audio_report = &report.tracks[1];
        assert_eq!(audio_report.kind, TrackKind::Audio);
        assert_eq!(audio_report.track_id, 2);
        assert_eq!(audio_report.media_timescale, 48_000);
        assert_eq!(audio_report.media_duration, 49_024);
        assert_eq!(audio_report.presentation_duration_movie, 1000);
        assert_eq!(audio_report.sample_count, 48);
        assert_eq!(audio_report.keyframe_count, None);
        assert_eq!(audio_report.edit_start_media_ticks, Some(1024));
        assert_eq!(audio_report.audio_tail_padding_frames, Some(0));
        assert_eq!(audio_report.audio_submitted_pcm_frames, Some(48_000));

        let movie = parse_output_movie(&output);
        assert_eq!(&movie.ftyp_major, b"qt  ");
        assert_eq!(movie.ftyp_minor, 0x0000_0200);
        assert_eq!(movie.ftyp_compatible, vec![*b"qt  "]);
        assert_eq!(movie.mvhd_version, 0);
        assert_eq!(movie.movie_timescale, 1000);
        assert_eq!(movie.movie_duration, 1000);
        assert_eq!(movie.next_track_id, 3);
        assert_eq!(movie.tracks.len(), 2);
        assert_eq!(movie.mdat_header_len, 8);
        assert_eq!(movie.mdat_payload_len as u64, expected_payload);

        let fixture_mdat = top_box(&fixture.bytes, b"mdat");
        let fixture_payload = fixture_mdat.payload(&fixture.bytes);
        assert_eq!(
            &output[movie.mdat_payload_start..movie.mdat_payload_start + movie.mdat_payload_len],
            fixture_payload,
            "输入 mdat 载荷应按原顺序完整搬入输出 mdat"
        );

        let video = &movie.tracks[0];
        assert_eq!(video.kind, TrackKind::Video);
        assert_eq!(video.handler_component_type, *b"mhlr");
        assert_eq!(video.handler_subtype, *b"vide");
        assert_eq!(video.handler_name, "VideoHandler");
        assert_eq!(video.tkhd_version, 0);
        assert_eq!(video.tkhd_flags, 3);
        assert_eq!(video.track_id, 1);
        assert_eq!(video.tkhd_duration, 1000);
        assert_eq!(video.tkhd_width_fixed, 320 << 16);
        assert_eq!(video.tkhd_height_fixed, 180 << 16);
        assert_eq!(video.tkhd_volume, 0);
        assert_eq!(video.mdhd_version, 0);
        assert_eq!(video.media_timescale, 90_000);
        assert_eq!(video.media_duration, 90_000);
        assert!(video.edits.is_empty());
        assert_eq!(video.elst_version, None);
        assert_eq!(video.stts, vec![(30, 3000)]);
        assert_eq!(video.ctts_version, None);
        assert!(video.stss == vec![1, 11, 21]);
        assert_eq!(video.stsc, vec![(1, 8), (2, 10), (3, 12)]);
        assert_eq!(video.stsz_sample_size, 0);
        assert_eq!(video.stsz_entries, (0..30).map(|index| 8 + (index % 9) as u32).collect::<Vec<_>>());
        assert_eq!(video.sample_count, 30);
        assert_eq!(video.chunk_box_type, *b"stco");
        assert_eq!(video.chunk_offsets.len(), 3);
        assert_eq!(video.sample_entry_type, *b"avc1");
        assert_eq!(video.minf_hdlr_component, *b"dhlr");
        assert_eq!(video.minf_hdlr_subtype, *b"url ");
        assert_eq!(video.vmhd_or_smhd_type, *b"vmhd");
        assert_eq!(video.dref_url_flags, 1);
        assert!(video.sgpd_payload.is_empty());
        assert!(video.sbgp_payload.is_empty());

        let video_entry = &video.sample_entry_payload;
        assert_eq!(video_entry.len(), 78 + 47 + 16);
        assert_eq!(be_u16(video_entry, 6), 1);
        assert_eq!(be_u16(video_entry, 8), 0);
        assert_eq!(be_u16(video_entry, 10), 0);
        assert_eq!(be_u32(video_entry, 12), 0);
        assert_eq!(be_u32(video_entry, 16), 0x0000_0200);
        assert_eq!(be_u32(video_entry, 20), 0x0000_0200);
        assert_eq!(be_u16(video_entry, 24), 320);
        assert_eq!(be_u16(video_entry, 26), 180);
        assert_eq!(be_u32(video_entry, 28), 0x0048_0000);
        assert_eq!(be_u32(video_entry, 32), 0x0048_0000);
        assert_eq!(be_u32(video_entry, 36), 0);
        assert_eq!(be_u16(video_entry, 40), 1);
        assert!(video_entry[42..74].iter().all(|&byte| byte == 0));
        assert_eq!(be_u16(video_entry, 74), 0x0018);
        assert_eq!(be_i16(video_entry, 76), -1);
        let video_children = parse_spans(video_entry, 78, video_entry.len());
        assert_eq!(video_children.len(), 2);
        assert_eq!(&video_children[0].typ, b"avcC");
        assert_eq!(&video_children[1].typ, b"pasp");
        let avcc = video_children[0].payload(video_entry);
        let expected_avcc = {
            let mut expected = vec![1, 0x4d, 0x40, 0x0a, 0xff, 0xe1];
            expected.extend_from_slice(&(TEST_SPS.len() as u16).to_be_bytes());
            expected.extend_from_slice(TEST_SPS);
            expected.push(1);
            expected.extend_from_slice(&(TEST_PPS.len() as u16).to_be_bytes());
            expected.extend_from_slice(TEST_PPS);
            expected
        };
        assert_eq!(avcc, expected_avcc);
        assert_eq!(be_u32(video_entry, video_children[1].payload_start()), 4);
        assert_eq!(be_u32(video_entry, video_children[1].payload_start() + 4), 3);

        let audio = &movie.tracks[1];
        assert_eq!(audio.kind, TrackKind::Audio);
        assert_eq!(audio.handler_component_type, *b"mhlr");
        assert_eq!(audio.handler_subtype, *b"soun");
        assert_eq!(audio.handler_name, "SoundHandler");
        assert_eq!(audio.track_id, 2);
        assert_eq!(audio.tkhd_flags, 3);
        assert_eq!(audio.tkhd_duration, 1000);
        assert_eq!(audio.tkhd_width_fixed, 0);
        assert_eq!(audio.tkhd_height_fixed, 0);
        assert_eq!(audio.tkhd_volume, 0x0100);
        assert_eq!(audio.media_timescale, 48_000);
        assert_eq!(audio.media_duration, 49_024);
        assert_eq!(audio.elst_version, Some(0));
        assert_eq!(
            audio.edits,
            vec![EditEntry {
                segment_duration: 1000,
                media_time: 1024,
            }]
        );
        assert_eq!(audio.stts, vec![(47, 1024), (1, 896)]);
        assert!(audio.stss.is_empty());
        assert_eq!(audio.stsc, vec![(1, 10), (2, 12), (3, 14), (4, 12)]);
        assert_eq!(
            audio.stsz_entries,
            (0..48).map(|index| 4 + (index % 7) as u32).collect::<Vec<_>>()
        );
        assert_eq!(audio.chunk_box_type, *b"stco");
        assert_eq!(audio.chunk_offsets.len(), 4);
        assert_eq!(audio.sample_entry_type, *b"mp4a");
        assert_eq!(audio.minf_hdlr_component, *b"dhlr");
        assert_eq!(audio.minf_hdlr_subtype, *b"url ");
        assert_eq!(audio.vmhd_or_smhd_type, *b"smhd");
        assert_eq!(audio.dref_url_flags, 1);
        assert_eq!(
            audio.sgpd_payload,
            vec![
                1, 0, 0, 0, b'r', b'o', b'l', b'l', 0, 0, 0, 2, 0, 0, 0, 1, 0xff, 0xff
            ]
        );
        assert_eq!(
            audio.sbgp_payload,
            vec![
                0, 0, 0, 0, b'r', b'o', b'l', b'l', 0, 0, 0, 1, 0, 0, 0, 48, 0, 0, 0, 1
            ]
        );

        let audio_entry = &audio.sample_entry_payload;
        assert!(audio_entry.len() > 44);
        assert_eq!(be_u16(audio_entry, 6), 1);
        assert_eq!(be_u16(audio_entry, 8), 1);
        assert_eq!(be_u16(audio_entry, 10), 0);
        assert_eq!(be_u32(audio_entry, 12), 0);
        assert_eq!(be_u16(audio_entry, 16), 2);
        assert_eq!(be_u16(audio_entry, 18), 16);
        assert_eq!(be_u16(audio_entry, 20), 0xFFFE);
        assert_eq!(be_u16(audio_entry, 22), 0);
        assert_eq!(be_u32(audio_entry, 24), 48_000 << 16);
        assert_eq!(be_u32(audio_entry, 28), 1024);
        assert_eq!(be_u32(audio_entry, 32), 0);
        assert_eq!(be_u32(audio_entry, 36), 0);
        assert_eq!(be_u32(audio_entry, 40), 2);
        let audio_children = parse_spans(audio_entry, 44, audio_entry.len());
        assert_eq!(audio_children.len(), 2);
        assert_eq!(&audio_children[0].typ, b"wave");
        assert_eq!(&audio_children[1].typ, b"chan");
        let wave_children = parse_spans(
            audio_entry,
            audio_children[0].payload_start(),
            audio_children[0].payload_end(),
        );
        assert_eq!(wave_children.len(), 3);
        assert_eq!(&wave_children[0].typ, b"frma");
        assert_eq!(wave_children[0].payload(audio_entry), b"mp4a");
        assert_eq!(&wave_children[1].typ, b"mp4a");
        assert_eq!(wave_children[1].payload(audio_entry), [0, 0, 0, 0]);
        assert_eq!(&wave_children[2].typ, b"esds");
        assert_eq!(
            wave_children[2].payload(audio_entry),
            expected_esds_payload(2, &[0x11, 0x90], 128_000, 120_000).as_slice()
        );
        let chan = audio_children[1].payload(audio_entry);
        assert_eq!(be_u32(chan, 0), 0);
        assert_eq!(be_u32(chan, 4), 0x0065_0002);
        assert_eq!(be_u32(chan, 8), 0);
        assert_eq!(be_u32(chan, 12), 0);
        verify_output_payloads(&output, &movie, &fixture);
    }

    #[test]
    fn applies_aac_priming_compensation_and_explicit_edit_lists() {
        let video = TrackSpec {
            kind: TrackKind::Video,
            track_id: 1,
            media_timescale: 1000,
            stts: vec![(1, 500)],
            ctts: None,
            stss: Some(vec![1]),
            sdtp: None,
            sample_sizes: vec![4],
            chunk_samples: vec![1],
            edits: None,
            width: 64,
            height: 48,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let mut audio = TrackSpec {
            kind: TrackKind::Audio,
            track_id: 2,
            media_timescale: 48_000,
            stts: vec![(3, 1024), (1, 768)],
            ctts: None,
            stss: None,
            sdtp: None,
            sample_sizes: vec![3, 4, 5, 6],
            chunk_samples: vec![2, 2],
            edits: None,
            width: 0,
            height: 0,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };

        let fixture = build_fixture(48_000, video.clone(), Some(audio.clone()));
        let options = audio_options(AudioEditSpec {
            priming_frames: 1024,
            leading_padding_frames: 0,
            valid_pcm_frames: 2816,
            presentation_start_frames: 0,
            submitted_pcm_frames: 2816,
        });
        let (output, report) = remux_bytes_with(&fixture.bytes, &options);
        assert_eq!(report.movie_timescale, 48_000);
        assert_eq!(report.movie_duration, 24_000);
        let audio_report = &report.tracks[1];
        assert_eq!(audio_report.media_duration, 3840);
        assert_eq!(audio_report.presentation_duration_movie, 2816);
        assert_eq!(audio_report.edit_start_media_ticks, Some(1024));
        assert_eq!(audio_report.audio_tail_padding_frames, Some(0));
        assert_eq!(audio_report.audio_submitted_pcm_frames, Some(2816));
        let movie = parse_output_movie(&output);
        assert!(movie.tracks[0].edits.is_empty());
        let audio_track = &movie.tracks[1];
        assert_eq!(audio_track.media_duration, 3840);
        assert_eq!(audio_track.stts, vec![(3, 1024), (1, 768)]);
        assert_eq!(audio_track.elst_version, Some(0));
        assert_eq!(
            audio_track.edits,
            vec![EditEntry {
                segment_duration: 2816,
                media_time: 1024,
            }]
        );
        assert_eq!(audio_track.tkhd_duration, 2816);
        assert_eq!(movie.tracks[0].tkhd_duration, 24_000);
        assert_eq!(audio_track.media_duration - 1024, 2816);
        verify_output_payloads(&output, &movie, &fixture);

        audio.edits = Some(vec![
            EditEntry {
                segment_duration: 100,
                media_time: -1,
            },
            EditEntry {
                segment_duration: 2800,
                media_time: 1024,
            },
        ]);
        let fixture = build_fixture(48_000, video, Some(audio));
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.tracks[1].presentation_duration_movie, 2900);
        assert_eq!(report.tracks[1].edit_start_media_ticks, Some(1024));
        assert_eq!(report.tracks[1].audio_tail_padding_frames, None);
        let movie = parse_output_movie(&output);
        let audio_track = &movie.tracks[1];
        assert_eq!(
            audio_track.edits,
            vec![
                EditEntry {
                    segment_duration: 100,
                    media_time: -1,
                },
                EditEntry {
                    segment_duration: 2800,
                    media_time: 1024,
                }
            ]
        );
        assert_eq!(audio_track.tkhd_duration, 2900);
        assert_eq!(audio_track.elst_version, Some(0));
        verify_output_payloads(&output, &movie, &fixture);
    }

    fn expand_timing(
        stts: &[(u32, u32)],
        ctts: &[(u32, i64)],
    ) -> Vec<(u64, u64, u64)> {
        let mut dts = 0u64;
        let mut timing = Vec::new();
        for (count, offset) in ctts {
            for _ in 0..*count {
                let delta = u64::from(stts[0].1);
                timing.push((dts, (dts as i64 + offset) as u64, delta));
                dts += delta;
            }
        }
        timing
    }

    #[test]
    fn preserves_ctts_dts_pts_and_ctts_version() {
        let mut video = TrackSpec {
            kind: TrackKind::Video,
            track_id: 1,
            media_timescale: 15_000,
            stts: vec![(5, 3000)],
            ctts: Some(vec![(1, 0), (1, -3000), (1, 3000), (2, 0)]),
            stss: Some(vec![1, 4]),
            sdtp: None,
            sample_sizes: vec![4, 5, 6, 7, 8],
            chunk_samples: vec![2, 3],
            edits: None,
            width: 64,
            height: 48,
            pasp: Some((1, 1)),
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let fixture = build_fixture(1000, video.clone(), None);
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.movie_timescale, 1000);
        assert_eq!(report.movie_duration, 1000);
        assert_eq!(report.tracks.len(), 1);
        assert_eq!(report.tracks[0].sample_count, 5);
        assert_eq!(report.tracks[0].keyframe_count, Some(2));
        let movie = parse_output_movie(&output);
        assert_eq!(movie.tracks.len(), 1);
        let track = &movie.tracks[0];
        assert_eq!(track.stts, vec![(5, 3000)]);
        assert_eq!(track.ctts_version, Some(1));
        assert_eq!(track.ctts, video.ctts.clone().unwrap());
        assert_eq!(track.stss, vec![1, 4]);
        assert_eq!(track.stsc, vec![(1, 2), (2, 3)]);
        assert_eq!(
            expand_timing(&track.stts, &track.ctts),
            vec![
                (0, 0, 3000),
                (3000, 0, 3000),
                (6000, 9000, 3000),
                (9000, 9000, 3000),
                (12000, 12000, 3000),
            ]
        );
        verify_output_payloads(&output, &movie, &fixture);

        video.ctts = Some(vec![(1, 0), (2, 3000), (2, 0)]);
        let fixture = build_fixture(1000, video, None);
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.movie_duration, 1000);
        let movie = parse_output_movie(&output);
        let track = &movie.tracks[0];
        assert_eq!(track.ctts_version, Some(0));
        assert_eq!(track.ctts, vec![(1, 0), (2, 3000), (2, 0)]);
        assert_eq!(
            expand_timing(&track.stts, &track.ctts),
            vec![
                (0, 0, 3000),
                (3000, 6000, 3000),
                (6000, 9000, 3000),
                (9000, 9000, 3000),
                (12000, 12000, 3000),
            ]
        );
        verify_output_payloads(&output, &movie, &fixture);
    }

    #[test]
    fn supports_video_only_mono_audio_and_co64_input() {
        let fixture = build_fixture(1000, TrackSpec::video(), None);
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.tracks.len(), 1);
        let movie = parse_output_movie(&output);
        assert_eq!(movie.tracks.len(), 1);
        assert!(movie.tracks[0].sgpd_payload.is_empty());
        verify_output_payloads(&output, &movie, &fixture);

        let mut video = TrackSpec::video();
        video.use_co64 = true;
        let mut audio = TrackSpec::audio();
        audio.use_co64 = true;
        audio.channel_configuration = 1;
        let fixture = build_fixture(1000, video, Some(audio));
        let (output, report) =
            remux_bytes_with(&fixture.bytes, &audio_options(default_audio_edit()));
        assert_eq!(report.tracks.len(), 2);
        let movie = parse_output_movie(&output);
        assert_eq!(movie.tracks[0].chunk_box_type, *b"stco");
        assert_eq!(movie.tracks[1].chunk_box_type, *b"stco");
        let audio = &movie.tracks[1];
        assert_eq!(audio.sample_entry_type, *b"mp4a");
        assert_eq!(be_u16(&audio.sample_entry_payload, 16), 1);
        let audio_children = parse_spans(
            &audio.sample_entry_payload,
            44,
            audio.sample_entry_payload.len(),
        );
        let wave_children = parse_spans(
            &audio.sample_entry_payload,
            audio_children[0].payload_start(),
            audio_children[0].payload_end(),
        );
        assert_eq!(
            wave_children[2].payload(&audio.sample_entry_payload),
            expected_esds_payload(2, &[0x11, 0x88], 128_000, 120_000).as_slice()
        );
        let chan = audio_children[1].payload(&audio.sample_entry_payload);
        assert_eq!(be_u32(chan, 4), 0x0064_0001);
        verify_output_payloads(&output, &movie, &fixture);
    }

    #[test]
    fn writes_version1_headers_for_long_timelines() {
        let video = TrackSpec {
            kind: TrackKind::Video,
            track_id: 1,
            media_timescale: 1_000_000,
            stts: vec![(1, 3_000_000_000), (1, 2_000_000_000)],
            ctts: None,
            stss: Some(vec![1]),
            sdtp: None,
            sample_sizes: vec![4, 4],
            chunk_samples: vec![2],
            edits: None,
            width: 64,
            height: 48,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let audio = TrackSpec {
            kind: TrackKind::Audio,
            track_id: 2,
            media_timescale: 48_000,
            stts: vec![(1, 4_000_000_000), (1, 999_999_000)],
            ctts: None,
            stss: None,
            sdtp: None,
            sample_sizes: vec![3, 3],
            chunk_samples: vec![2],
            edits: None,
            width: 0,
            height: 0,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let fixture = build_fixture(1_000_000, video, Some(audio));
        let input_moov = top_box(&fixture.bytes, b"moov");
        let input_mvhd = child(&fixture.bytes, input_moov, b"mvhd");
        assert_eq!(
            fullbox_at(&fixture.bytes, input_mvhd.payload_start()).0,
            1
        );
        let long_valid_frames = 4_999_997_976u64;
        let options = audio_options(AudioEditSpec {
            priming_frames: 1024,
            leading_padding_frames: 0,
            valid_pcm_frames: long_valid_frames,
            presentation_start_frames: 0,
            submitted_pcm_frames: long_valid_frames,
        });
        let (output, report) = remux_bytes_with(&fixture.bytes, &options);
        assert_eq!(report.movie_timescale, 1_000_000);
        assert_eq!(report.movie_duration, 104_166_624_500);
        assert_eq!(report.tracks[0].media_duration, 5_000_000_000);
        assert_eq!(report.tracks[1].media_duration, 4_999_999_000);
        assert_eq!(report.tracks[1].presentation_duration_movie, 104_166_624_500);
        assert_eq!(report.tracks[1].edit_start_media_ticks, Some(1024));
        assert_eq!(report.tracks[1].audio_tail_padding_frames, Some(0));
        assert_eq!(
            report.tracks[1].audio_submitted_pcm_frames,
            Some(long_valid_frames)
        );

        let movie = parse_output_movie(&output);
        assert_eq!(movie.mvhd_version, 1);
        assert_eq!(movie.movie_timescale, 1_000_000);
        assert_eq!(movie.movie_duration, 104_166_624_500);
        assert_eq!(movie.next_track_id, 3);
        let video_track = &movie.tracks[0];
        assert_eq!(video_track.tkhd_version, 1);
        assert_eq!(video_track.tkhd_duration, 5_000_000_000);
        assert_eq!(video_track.mdhd_version, 1);
        assert_eq!(video_track.media_timescale, 1_000_000);
        assert_eq!(video_track.media_duration, 5_000_000_000);
        assert_eq!(
            video_track.stts,
            vec![(1, 3_000_000_000), (1, 2_000_000_000)]
        );
        let audio_track = &movie.tracks[1];
        assert_eq!(audio_track.tkhd_version, 1);
        assert_eq!(audio_track.tkhd_duration, 104_166_624_500);
        assert_eq!(audio_track.mdhd_version, 1);
        assert_eq!(audio_track.media_timescale, 48_000);
        assert_eq!(audio_track.media_duration, 4_999_999_000);
        assert_eq!(audio_track.elst_version, Some(1));
        assert_eq!(
            audio_track.edits,
            vec![EditEntry {
                segment_duration: 104_166_624_500,
                media_time: 1024,
            }]
        );
        verify_output_payloads(&output, &movie, &fixture);
    }

    fn assert_malformed(name: &str, input: &[u8]) {
        let mut output = Cursor::new(Vec::new());
        match remux_with_options(
            Cursor::new(input),
            &mut output,
            &audio_options(default_audio_edit()),
        ) {
            Err(MovError::Malformed(_)) => {
                assert!(output.get_ref().is_empty(), "{name}：失败前写出了部分输出")
            }
            Ok(report) => panic!("{name}：期望 Malformed，实际成功 {report:?}"),
            Err(other) => panic!("{name}：期望 Malformed，实际 {other:?}"),
        }
    }

    fn assert_unsupported(name: &str, input: &[u8]) {
        let mut output = Cursor::new(Vec::new());
        match remux_with_options(
            Cursor::new(input),
            &mut output,
            &audio_options(default_audio_edit()),
        ) {
            Err(MovError::Unsupported(_)) => {
                assert!(output.get_ref().is_empty(), "{name}：失败前写出了部分输出")
            }
            Ok(report) => panic!("{name}：期望 Unsupported，实际成功 {report:?}"),
            Err(other) => panic!("{name}：期望 Unsupported，实际 {other:?}"),
        }
    }

    fn replace_bytes(bytes: &mut [u8], position: usize, replacement: &[u8]) {
        bytes[position..position + replacement.len()].copy_from_slice(replacement);
    }

    #[test]
    fn rejects_corrupt_and_unsupported_structures_fail_fast() {
        let valid = build_fixture(1000, TrackSpec::video(), Some(TrackSpec::audio())).bytes;
        assert_malformed("空文件", &[]);
        {
            let mut bytes = valid.clone();
            bytes.truncate(bytes.len() - 5);
            assert_malformed("截断 moov", &bytes);
        }
        let ftyp = top_box(&valid, b"ftyp");
        let free = top_box(&valid, b"free");
        let mdat = top_box(&valid, b"mdat");
        let moov = top_box(&valid, b"moov");
        let udta = child(&valid, moov, b"udta");
        let traks = child_spans(&valid, moov, b"trak");
        assert_eq!(traks.len(), 2);
        let video_trak = traks[0];
        let audio_trak = traks[1];
        let video_stbl = path_box(&valid, video_trak, &[b"mdia", b"minf", b"stbl"]);
        let audio_stbl = path_box(&valid, audio_trak, &[b"mdia", b"minf", b"stbl"]);
        let video_stts = child(&valid, video_stbl, b"stts");
        let video_stss = child(&valid, video_stbl, b"stss");
        let video_stsc = child(&valid, video_stbl, b"stsc");
        let video_stsz = child(&valid, video_stbl, b"stsz");
        let video_stco = child(&valid, video_stbl, b"stco");
        let audio_stco = child(&valid, audio_stbl, b"stco");
        let video_stsd = child(&valid, video_stbl, b"stsd");
        let audio_stsd = child(&valid, audio_stbl, b"stsd");
        let video_entry =
            parse_spans(&valid, video_stsd.payload_start() + 8, video_stsd.payload_end())[0];
        let audio_entry =
            parse_spans(&valid, audio_stsd.payload_start() + 8, audio_stsd.payload_end())[0];
        let avcc = parse_spans(
            &valid,
            video_entry.payload_start() + 78,
            video_entry.payload_end(),
        )
        .into_iter()
        .find(|span| &span.typ == b"avcC")
        .unwrap();
        let avc1_btrt = parse_spans(
            &valid,
            video_entry.payload_start() + 78,
            video_entry.payload_end(),
        )
        .into_iter()
        .find(|span| &span.typ == b"btrt")
        .unwrap();
        let esds = parse_spans(
            &valid,
            audio_entry.payload_start() + 28,
            audio_entry.payload_end(),
        )
        .into_iter()
        .find(|span| &span.typ == b"esds")
        .unwrap();

        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, ftyp.start, &4u32.to_be_bytes());
            assert_malformed("ftyp 大小小于头", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, free.start, &0u32.to_be_bytes());
            assert_unsupported("大小字段为 0 的顶层 box", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, ftyp.payload_start(), b"qt  ");
            assert_unsupported("已是 QuickTime 品牌", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, ftyp.payload_start(), b"dash");
            assert_unsupported("分片品牌", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, free.start + 4, b"moof");
            assert_unsupported("顶层 moof", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, free.start + 4, b"abcd");
            assert_unsupported("未知顶层 box", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let mdat_bytes = valid[mdat.start..mdat.start + mdat.size].to_vec();
            bytes.extend_from_slice(&mdat_bytes);
            assert_malformed("重复 mdat", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, avc1_btrt.start + 4, b"colr");
            assert_unsupported("avc1 未列入白名单的子盒", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let moov_bytes = valid[moov.start..moov.start + moov.size].to_vec();
            bytes.extend_from_slice(&moov_bytes);
            assert_malformed("重复 moov", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, udta.start + 4, b"zzzz");
            assert_unsupported("moov 未知子 box", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, video_stts.start + 4, b"zzzz");
            assert_unsupported("stbl 未知子 box", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, video_stts.start + 4, b"free");
            assert_malformed("缺少 stts", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, video_entry.start + 4, b"hvc1");
            assert_unsupported("未知视频样本描述", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, audio_entry.start + 4, b"mp3 ");
            assert_unsupported("未知音频样本描述", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, avcc.payload_start() + 4, &[0xfe]);
            assert_unsupported("avcC 长度前缀非法", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let pps_count = avcc.payload_start() + 6 + 2 + TEST_SPS.len();
            replace_bytes(&mut bytes, pps_count, &[0]);
            assert_malformed("avcC 缺少 PPS", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let esds_payload = esds.payload(&valid);
            let relative = esds_payload
                .windows(2)
                .position(|window| window == [0x40, 0x15])
                .unwrap();
            replace_bytes(&mut bytes, esds.payload_start() + relative, &[0x6b]);
            assert_unsupported("esds 非 AAC 对象类型", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let esds_payload = esds.payload(&valid);
            let relative = esds_payload
                .windows(5)
                .position(|window| window == [0x05, 0x80, 0x80, 0x80, 0x02])
                .unwrap();
            replace_bytes(&mut bytes, esds.payload_start() + relative + 5, &[0x2b]);
            assert_unsupported("AAC AudioSpecificConfig 非 LC", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let rate_position = audio_entry.payload_start() + 24;
            replace_bytes(&mut bytes, rate_position, &((44_100u32) << 16).to_be_bytes());
            assert_malformed("mp4a 采样率与 esds 不一致", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(
                &mut bytes,
                video_stco.payload_start() + 8,
                &u32::MAX.to_be_bytes(),
            );
            assert_malformed("stco 偏移越界", &bytes);
        }
        {
            let mut bytes = valid.clone();
            let audio_first_video = valid[video_stco.payload_start() + 8
                ..video_stco.payload_start() + 12]
                .to_vec();
            replace_bytes(&mut bytes, audio_stco.payload_start() + 8, &audio_first_video);
            assert_malformed("轨道载荷块重叠", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(&mut bytes, video_stts.payload_start() + 8, &29u32.to_be_bytes());
            assert_malformed("stts 样本数不一致", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(
                &mut bytes,
                video_stsz.payload_start() + 12,
                &0u32.to_be_bytes(),
            );
            assert_malformed("stsz 存在 0 字节样本", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(
                &mut bytes,
                video_stss.payload_start() + 8,
                &999u32.to_be_bytes(),
            );
            assert_malformed("stss 关键帧越界", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(
                &mut bytes,
                video_stss.payload_start() + 12,
                &1u32.to_be_bytes(),
            );
            assert_malformed("stss 关键帧未递增", &bytes);
        }
        {
            let mut bytes = valid.clone();
            replace_bytes(
                &mut bytes,
                video_stsc.payload_start() + 12,
                &9u32.to_be_bytes(),
            );
            assert_malformed("stsc 样本数超出 stsz", &bytes);
        }

        {
            let mut video = TrackSpec::video();
            video.ctts = Some(vec![(1, -3000), (29, 0)]);
            let fixture = build_fixture(1000, video, None);
            assert_malformed("ctts 组合出负 PTS", &fixture.bytes);
        }
        {
            let mut audio = TrackSpec::audio();
            audio.edits = Some(vec![EditEntry {
                segment_duration: 1000,
                media_time: 1024,
            }]);
            let fixture = build_fixture(1000, TrackSpec::video(), Some(audio));
            let moov = top_box(&fixture.bytes, b"moov");
            let audio_trak = child_spans(&fixture.bytes, moov, b"trak")[1];
            let elst = path_box(&fixture.bytes, audio_trak, &[b"edts", b"elst"]);
            let mut bytes = fixture.bytes.clone();
            replace_bytes(&mut bytes, elst.payload_start() + 16, &2u16.to_be_bytes());
            assert_unsupported("elst 倍率非 1.0", &bytes);
        }
        {
            let mut audio = TrackSpec::audio();
            audio.edits = Some(vec![EditEntry {
                segment_duration: 2000,
                media_time: 1024,
            }]);
            let fixture = build_fixture(1000, TrackSpec::video(), Some(audio));
            assert_malformed("elst 媒体区间超出轨道", &fixture.bytes);
        }
    }

    struct TrackingReader {
        inner: File,
        max_request: usize,
        bytes_read: u64,
    }

    impl Read for TrackingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            assert!(
                buffer.len() <= COPY_BUFFER_SIZE,
                "读取请求 {} 字节超过流式缓冲上限 {}",
                buffer.len(),
                COPY_BUFFER_SIZE
            );
            self.max_request = self.max_request.max(buffer.len());
            let read = self.inner.read(buffer)?;
            self.bytes_read += read as u64;
            Ok(read)
        }
    }

    impl Seek for TrackingReader {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    struct TrackingWriter {
        inner: File,
        max_request: usize,
        bytes_written: u64,
    }

    impl Write for TrackingWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            assert!(
                buffer.len() <= COPY_BUFFER_SIZE,
                "写入请求 {} 字节超过流式缓冲上限 {}",
                buffer.len(),
                COPY_BUFFER_SIZE
            );
            self.max_request = self.max_request.max(buffer.len());
            let written = self.inner.write(buffer)?;
            self.bytes_written += written as u64;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl Seek for TrackingWriter {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    #[test]
    fn large_payload_streams_with_bounded_memory() {
        let mut folder = TempFolder::new("large");
        let mut video = TrackSpec::video();
        video.stts = vec![(1, 90_000)];
        video.stss = Some(vec![1]);
        video.sample_sizes = vec![LARGE_PAYLOAD_BYTES as u32];
        video.chunk_samples = vec![1];
        video.pasp = None;
        let ftyp = fixture_ftyp();
        let free = {
            let mut writer = BoxWriter::new();
            let start = writer.start_box(b"free");
            writer.end_box(start);
            writer.into_vec()
        };
        let payload_start = ftyp.len() + free.len() + 8;
        let moov = build_fixture_moov(1000, &[video], &[vec![payload_start as u64]]);
        let input_path = folder.write_file_streaming("large.mp4", |file| {
            file.write_all(&ftyp).unwrap();
            file.write_all(&free).unwrap();
            file.write_all(&((8 + LARGE_PAYLOAD_BYTES) as u32).to_be_bytes())
                .unwrap();
            file.write_all(b"mdat").unwrap();
            let mut remaining = LARGE_PAYLOAD_BYTES;
            let mut block_index = 0u32;
            let mut block = vec![0u8; COPY_BUFFER_SIZE];
            while remaining > 0 {
                let take = min(remaining, COPY_BUFFER_SIZE);
                block[..take].fill((block_index % 251) as u8);
                file.write_all(&block[..take]).unwrap();
                remaining -= take;
                block_index += 1;
            }
            file.write_all(&moov).unwrap();
        });
        let output_path = folder.create_file("large.mov");
        let mut reader = TrackingReader {
            inner: File::open(&input_path).unwrap(),
            max_request: 0,
            bytes_read: 0,
        };
        let mut writer = TrackingWriter {
            inner: OpenOptions::new()
                .read(true)
                .write(true)
                .open(&output_path)
                .unwrap(),
            max_request: 0,
            bytes_written: 0,
        };
        let report = remux(&mut reader, &mut writer).expect("大文件 remux 应成功");
        assert_eq!(report.payload_bytes, LARGE_PAYLOAD_BYTES as u64);
        assert_eq!(report.movie_timescale, 1000);
        assert_eq!(report.movie_duration, 1000);
        assert_eq!(report.tracks.len(), 1);
        assert_eq!(report.tracks[0].sample_count, 1);
        assert_eq!(reader.max_request, COPY_BUFFER_SIZE);
        assert_eq!(writer.max_request, COPY_BUFFER_SIZE);
        assert!(reader.bytes_read >= LARGE_PAYLOAD_BYTES as u64);
        assert!(writer.bytes_written >= LARGE_PAYLOAD_BYTES as u64);
        assert_eq!(
            fs::metadata(&output_path).unwrap().len(),
            report.file_bytes
        );

        let mut output_file = File::open(&output_path).unwrap();
        let mut ftyp_out = [0u8; 20];
        output_file.read_exact(&mut ftyp_out).unwrap();
        assert_eq!(be_u32(&ftyp_out, 0), 20);
        assert_eq!(&ftyp_out[4..8], b"ftyp");
        assert_eq!(&ftyp_out[8..12], b"qt  ");
        let mut moov_header = [0u8; 8];
        output_file.read_exact(&mut moov_header).unwrap();
        assert_eq!(&moov_header[4..8], b"moov");
        let moov_size = be_u32(&moov_header, 0) as usize;
        assert!(moov_size <= COPY_BUFFER_SIZE);
        let mut moov_bytes = moov_header.to_vec();
        moov_bytes.resize(moov_size, 0);
        output_file.read_exact(&mut moov_bytes[8..]).unwrap();
        let moov_span = parse_spans(&moov_bytes, 0, moov_bytes.len())[0];
        let trak = child(&moov_bytes, moov_span, b"trak");
        let stbl = path_box(&moov_bytes, trak, &[b"mdia", b"minf", b"stbl"]);
        let stco = child(&moov_bytes, stbl, b"stco");
        assert_eq!(
            be_u32(&moov_bytes, stco.payload_start() + 8) as usize,
            20 + moov_size + 8
        );
        let stsz = child(&moov_bytes, stbl, b"stsz");
        assert_eq!(be_u32(&moov_bytes, stsz.payload_start() + 4), 0);
        assert_eq!(be_u32(&moov_bytes, stsz.payload_start() + 8), 1);
        assert_eq!(
            be_u32(&moov_bytes, stsz.payload_start() + 12),
            LARGE_PAYLOAD_BYTES as u32
        );
        let mut mdat_header = [0u8; 8];
        output_file.read_exact(&mut mdat_header).unwrap();
        assert_eq!(&mdat_header[4..8], b"mdat");
        assert_eq!(be_u32(&mdat_header, 0) as usize, 8 + LARGE_PAYLOAD_BYTES);
        let mut first = vec![0u8; 64];
        output_file.read_exact(&mut first).unwrap();
        assert!(first.iter().all(|&byte| byte == 0));
        let last_block = (LARGE_PAYLOAD_BYTES / COPY_BUFFER_SIZE - 1) as u32;
        let expected_last = (last_block % 251) as u8;
        let mut last = vec![0u8; 64];
        output_file.seek(SeekFrom::End(-64)).unwrap();
        output_file.read_exact(&mut last).unwrap();
        assert!(last.iter().all(|&byte| byte == expected_last));
    }

    struct VirtualInput {
        prefix: Vec<u8>,
        moov: Vec<u8>,
        moov_offset: u64,
        total_len: u64,
        position: u64,
        max_request: usize,
    }

    impl Read for VirtualInput {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.max_request = self.max_request.max(buffer.len());
            if self.position >= self.total_len {
                return Ok(0);
            }
            let available = min(self.total_len - self.position, buffer.len() as u64) as usize;
            buffer[..available].fill(0);
            let read_start = self.position;
            let read_end = read_start + available as u64;
            for (start, source) in [
                (0u64, self.prefix.as_slice()),
                (self.moov_offset, self.moov.as_slice()),
            ] {
                let source_end = start + source.len() as u64;
                let overlap_start = read_start.max(start);
                let overlap_end = read_end.min(source_end);
                if overlap_start < overlap_end {
                    let destination = (overlap_start - read_start) as usize;
                    let source_start = (overlap_start - start) as usize;
                    let length = (overlap_end - overlap_start) as usize;
                    buffer[destination..destination + length]
                        .copy_from_slice(&source[source_start..source_start + length]);
                }
            }
            self.position = read_end;
            Ok(available)
        }
    }

    impl Seek for VirtualInput {
        fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
            let next: i128 = match target {
                SeekFrom::Start(offset) => i128::from(offset),
                SeekFrom::End(offset) => i128::from(self.total_len) + i128::from(offset),
                SeekFrom::Current(offset) => i128::from(self.position) + i128::from(offset),
            };
            if next < 0 || next > i128::from(self.total_len) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "虚拟输入定位越界",
                ));
            }
            self.position = next as u64;
            Ok(self.position)
        }
    }

    struct VirtualOutput {
        prefix: Vec<u8>,
        prefix_limit: usize,
        position: u64,
        max_end: u64,
        max_write_request: usize,
    }

    impl Write for VirtualOutput {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            assert!(
                buffer.len() <= COPY_BUFFER_SIZE,
                "虚拟输出写入请求 {} 字节超过流式缓冲上限",
                buffer.len()
            );
            self.max_write_request = self.max_write_request.max(buffer.len());
            if (self.position as usize) < self.prefix_limit {
                let start = self.position as usize;
                let length = min(buffer.len(), self.prefix_limit - start);
                if self.prefix.len() < start + length {
                    self.prefix.resize(start + length, 0);
                }
                self.prefix[start..start + length].copy_from_slice(&buffer[..length]);
            }
            self.position += buffer.len() as u64;
            self.max_end = self.max_end.max(self.position);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for VirtualOutput {
        fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
            let next: i128 = match target {
                SeekFrom::Start(offset) => i128::from(offset),
                SeekFrom::End(_) | SeekFrom::Current(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "虚拟输出仅支持从头定位",
                    ));
                }
            };
            if next < 0 || next > i128::from(u64::MAX) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "虚拟输出定位越界",
                ));
            }
            self.position = next as u64;
            Ok(self.position)
        }
    }

    #[test]
    fn writes_co64_and_64bit_mdat_for_payloads_over_4gib() {
        const CHUNK0: u64 = 4_294_967_000;
        const CHUNK1: u64 = 10_000_000;
        const PAYLOAD: u64 = CHUNK0 + CHUNK1;
        let mut video = TrackSpec::video();
        video.stts = vec![(2, 45_000)];
        video.stss = Some(vec![1]);
        video.sample_sizes = vec![CHUNK0 as u32, CHUNK1 as u32];
        video.chunk_samples = vec![1, 1];
        video.pasp = None;

        let ftyp = fixture_ftyp();
        let free = {
            let mut writer = BoxWriter::new();
            let start = writer.start_box(b"free");
            writer.end_box(start);
            writer.into_vec()
        };
        let mdat_header_len = 16usize;
        let payload_start = ftyp.len() + free.len() + mdat_header_len;
        let chunk0 = payload_start as u64;
        let chunk1 = chunk0 + CHUNK0;
        assert!(chunk1 < u64::from(u32::MAX));
        assert_eq!(chunk1 + CHUNK1, payload_start as u64 + PAYLOAD);
        let moov = build_fixture_moov(1000, &[video], &[vec![chunk0, chunk1]]);
        let moov_offset = payload_start as u64 + PAYLOAD;
        let mut prefix = Vec::new();
        prefix.extend_from_slice(&ftyp);
        prefix.extend_from_slice(&free);
        prefix.extend_from_slice(&1u32.to_be_bytes());
        prefix.extend_from_slice(b"mdat");
        prefix.extend_from_slice(&(mdat_header_len as u64 + PAYLOAD).to_be_bytes());
        assert_eq!(prefix.len(), payload_start);
        let total_len = moov_offset + moov.len() as u64;
        let mut input = VirtualInput {
            prefix,
            moov,
            moov_offset,
            total_len,
            position: 0,
            max_request: 0,
        };
        let mut output = VirtualOutput {
            prefix: Vec::new(),
            prefix_limit: 4096,
            position: 0,
            max_end: 0,
            max_write_request: 0,
        };
        let report = remux(&mut input, &mut output).expect("4GiB 以上虚拟载荷 remux 应成功");
        assert_eq!(report.payload_bytes, PAYLOAD);
        assert_eq!(report.movie_timescale, 1000);
        assert_eq!(report.movie_duration, 1000);
        assert_eq!(report.tracks.len(), 1);
        assert_eq!(report.tracks[0].sample_count, 2);
        assert_eq!(input.max_request, COPY_BUFFER_SIZE);
        assert_eq!(output.max_write_request, COPY_BUFFER_SIZE);
        assert_eq!(output.max_end, report.file_bytes);

        let stored = &output.prefix;
        assert_eq!(&stored[0..4], &20u32.to_be_bytes());
        assert_eq!(&stored[4..8], b"ftyp");
        assert_eq!(&stored[8..12], b"qt  ");
        assert_eq!(&stored[24..28], b"moov");
        let moov_size = be_u32(stored, 20) as usize;
        let moov_box = stored[20..20 + moov_size].to_vec();
        assert!(moov_box.len() >= 8);
        let mdat_header_start = 20 + moov_size;
        assert!(mdat_header_start + 16 <= stored.len());
        let mdat_header = &stored[mdat_header_start..mdat_header_start + 16];
        assert_eq!(be_u32(mdat_header, 0), 1);
        assert_eq!(&mdat_header[4..8], b"mdat");
        assert_eq!(be_u64(mdat_header, 8), PAYLOAD + 16);
        let moov_span = parse_spans(&moov_box, 0, moov_box.len())[0];
        let trak = child(&moov_box, moov_span, b"trak");
        let stbl = path_box(&moov_box, trak, &[b"mdia", b"minf", b"stbl"]);
        let co64 = child(&moov_box, stbl, b"co64");
        assert!(child_spans(&moov_box, stbl, b"stco").is_empty());
        let first_chunk = be_u64(&moov_box, co64.payload_start() + 8);
        let second_chunk = be_u64(&moov_box, co64.payload_start() + 16);
        assert_eq!(first_chunk as usize, mdat_header_start + 16);
        assert_eq!(second_chunk, first_chunk + CHUNK0);
        assert!(second_chunk > u64::from(u32::MAX));
        let stsz = child(&moov_box, stbl, b"stsz");
        assert_eq!(be_u32(&moov_box, stsz.payload_start() + 4), 0);
        assert_eq!(be_u32(&moov_box, stsz.payload_start() + 8), 2);
        assert_eq!(
            be_u32(&moov_box, stsz.payload_start() + 12),
            CHUNK0 as u32
        );
        assert_eq!(
            be_u32(&moov_box, stsz.payload_start() + 16),
            CHUNK1 as u32
        );
    }

    fn audio_esds_payload(track: &OutTrack) -> Vec<u8> {
        let entry = &track.sample_entry_payload;
        let children = parse_spans(entry, 44, entry.len());
        let wave_children = parse_spans(
            entry,
            children[0].payload_start(),
            children[0].payload_end(),
        );
        wave_children
            .iter()
            .find(|span| &span.typ == b"esds")
            .expect("音频缺少 esds")
            .payload(entry)
            .to_vec()
    }

    fn video_avc1_children(track: &OutTrack) -> Vec<String> {
        let entry = &track.sample_entry_payload;
        parse_spans(entry, 78, entry.len())
            .into_iter()
            .map(|span| box_name(&span.typ))
            .collect()
    }

    #[test]
    fn requires_explicit_audio_edit_spec_and_uses_exact_priming_and_tail() {
        let video = TrackSpec {
            kind: TrackKind::Video,
            track_id: 1,
            media_timescale: 48_000,
            stts: vec![(1, 48_000)],
            ctts: None,
            stss: Some(vec![1]),
            sdtp: None,
            sample_sizes: vec![4],
            chunk_samples: vec![1],
            edits: None,
            width: 64,
            height: 48,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let audio = TrackSpec {
            kind: TrackKind::Audio,
            track_id: 2,
            media_timescale: 48_000,
            stts: vec![(36, 1024)],
            ctts: None,
            stss: None,
            sdtp: None,
            sample_sizes: vec![4; 36],
            chunk_samples: vec![36],
            edits: None,
            width: 0,
            height: 0,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let fixture = build_fixture(48_000, video.clone(), Some(audio.clone()));

        let mut output = Cursor::new(Vec::new());
        let error = remux(Cursor::new(&fixture.bytes), &mut output).unwrap_err();
        assert!(matches!(error, MovError::AudioTiming(_)), "{error:?}");
        assert!(output.get_ref().is_empty());
        let message = error.to_string();
        assert!(message.contains("AudioEditSpec"), "{message}");
        assert!(message.contains("拒绝按 1024"), "{message}");

        let options = audio_options(AudioEditSpec {
            priming_frames: 2112,
            leading_padding_frames: 0,
            valid_pcm_frames: 34_567,
            presentation_start_frames: 0,
            submitted_pcm_frames: 34_567,
        });
        let (output, report) = remux_bytes_with(&fixture.bytes, &options);
        assert_eq!(report.movie_timescale, 48_000);
        assert_eq!(report.movie_duration, 48_000);
        let audio_report = &report.tracks[1];
        assert_eq!(audio_report.media_duration, 36_864);
        assert_eq!(audio_report.presentation_duration_movie, 34_567);
        assert_eq!(audio_report.edit_start_media_ticks, Some(2112));
        assert_eq!(audio_report.audio_tail_padding_frames, Some(185));
        assert_eq!(audio_report.audio_submitted_pcm_frames, Some(34_567));
        let movie = parse_output_movie(&output);
        let audio_track = &movie.tracks[1];
        assert_eq!(audio_track.media_duration, 36_864);
        assert_eq!(
            audio_track.edits,
            vec![EditEntry {
                segment_duration: 34_567,
                media_time: 2112,
            }]
        );
        assert_eq!(audio_track.tkhd_duration, 34_567);
        assert_eq!(audio_track.media_duration - 2112 - 34_567, 185);
        verify_output_payloads(&output, &movie, &fixture);

        let invalid = audio_options(AudioEditSpec {
            priming_frames: 2112,
            leading_padding_frames: 0,
            valid_pcm_frames: 35_000,
            presentation_start_frames: 0,
            submitted_pcm_frames: 35_000,
        });
        let mut output = Cursor::new(Vec::new());
        let error = remux_with_options(Cursor::new(&fixture.bytes), &mut output, &invalid)
            .unwrap_err();
        assert!(matches!(error, MovError::AudioTiming(_)), "{error:?}");
        assert!(error.to_string().contains("36864"), "{error}");
        assert!(output.get_ref().is_empty());

        let invalid_submitted = audio_options(AudioEditSpec {
            priming_frames: 2112,
            leading_padding_frames: 0,
            valid_pcm_frames: 34_567,
            presentation_start_frames: 0,
            submitted_pcm_frames: 100,
        });
        let mut output = Cursor::new(Vec::new());
        let error =
            remux_with_options(Cursor::new(&fixture.bytes), &mut output, &invalid_submitted)
                .unwrap_err();
        assert!(matches!(error, MovError::AudioTiming(_)), "{error:?}");
        assert!(output.get_ref().is_empty());

        let offset_options = audio_options(AudioEditSpec {
            priming_frames: 2112,
            leading_padding_frames: 100,
            valid_pcm_frames: 30_000,
            presentation_start_frames: 2400,
            submitted_pcm_frames: 30_100,
        });
        let (output, report) = remux_bytes_with(&fixture.bytes, &offset_options);
        let audio_report = &report.tracks[1];
        assert_eq!(audio_report.presentation_duration_movie, 32_400);
        assert_eq!(audio_report.edit_start_media_ticks, Some(2212));
        assert_eq!(audio_report.audio_tail_padding_frames, Some(4652));
        assert_eq!(audio_report.audio_submitted_pcm_frames, Some(30_100));
        let movie = parse_output_movie(&output);
        let audio_track = &movie.tracks[1];
        assert_eq!(audio_track.tkhd_duration, 32_400);
        assert_eq!(
            audio_track.edits,
            vec![
                EditEntry {
                    segment_duration: 2400,
                    media_time: -1,
                },
                EditEntry {
                    segment_duration: 30_000,
                    media_time: 2212,
                }
            ]
        );
        verify_output_payloads(&output, &movie, &fixture);

        let coarse_video = TrackSpec {
            kind: TrackKind::Video,
            track_id: 1,
            media_timescale: 1000,
            stts: vec![(1, 1000)],
            ctts: None,
            stss: Some(vec![1]),
            sdtp: None,
            sample_sizes: vec![4],
            chunk_samples: vec![1],
            edits: None,
            width: 64,
            height: 48,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let fixture = build_fixture(1000, coarse_video, Some(audio));
        let options = audio_options(AudioEditSpec {
            priming_frames: 2112,
            leading_padding_frames: 0,
            valid_pcm_frames: 34_567,
            presentation_start_frames: 1,
            submitted_pcm_frames: 34_567,
        });
        let (output, report) = remux_bytes_with(&fixture.bytes, &options);
        assert_eq!(report.movie_timescale, 48_000);
        assert_eq!(report.movie_duration, 48_000);
        assert_eq!(report.tracks[1].presentation_duration_movie, 34_568);
        let movie = parse_output_movie(&output);
        assert_eq!(movie.movie_timescale, 48_000);
        let audio_track = &movie.tracks[1];
        assert_eq!(
            audio_track.edits,
            vec![
                EditEntry {
                    segment_duration: 1,
                    media_time: -1,
                },
                EditEntry {
                    segment_duration: 34_567,
                    media_time: 2112,
                }
            ]
        );
        assert_eq!(
            u128::from(audio_track.edits[1].segment_duration) * 48_000
                / u128::from(movie.movie_timescale),
            34_567
        );
        verify_output_payloads(&output, &movie, &fixture);
    }

    #[test]
    fn clamps_coarse_movie_timescale_edit_within_rounding_tolerance() {
        let video = TrackSpec {
            kind: TrackKind::Video,
            track_id: 1,
            media_timescale: 30_000,
            stts: vec![(1, 30_000)],
            ctts: None,
            stss: Some(vec![1]),
            sdtp: None,
            sample_sizes: vec![4],
            chunk_samples: vec![1],
            edits: Some(vec![EditEntry {
                segment_duration: 734,
                media_time: 0,
            }]),
            width: 64,
            height: 48,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let audio = TrackSpec {
            kind: TrackKind::Audio,
            track_id: 2,
            media_timescale: 48_000,
            stts: vec![(36, 1024)],
            ctts: None,
            stss: None,
            sdtp: None,
            sample_sizes: vec![4; 36],
            chunk_samples: vec![36],
            edits: Some(vec![EditEntry {
                segment_duration: 725,
                media_time: 2112,
            }]),
            width: 0,
            height: 0,
            pasp: None,
            fiel: None,
            chrm: None,
            avc_profile: None,
            asc_override: None,
            channel_configuration: 2,
            use_co64: false,
        };
        let fixture = build_fixture(1001, video.clone(), Some(audio.clone()));
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.movie_timescale, 240_240_000);
        assert_eq!(report.tracks[0].presentation_duration_movie, 176_160_000);
        assert_eq!(report.tracks[1].presentation_duration_movie, 173_933_760);
        assert_eq!(report.movie_duration, 176_160_000);
        assert_eq!(report.tracks[1].edit_start_media_ticks, Some(2112));
        let movie = parse_output_movie(&output);
        assert_eq!(movie.movie_timescale, 240_240_000);
        assert_eq!(movie.movie_duration, 176_160_000);
        assert_eq!(movie.tracks[0].edits[0].segment_duration, 176_160_000);
        let audio_edit = movie.tracks[1].edits[0];
        assert_eq!(
            audio_edit,
            EditEntry {
                segment_duration: 173_933_760,
                media_time: 2112,
            }
        );
        assert_eq!(
            u128::from(audio_edit.segment_duration) * 48_000
                / u128::from(movie.movie_timescale),
            34_752
        );
        fetch_exact_edit_end(&movie, &movie.tracks[1]);
        verify_output_payloads(&output, &movie, &fixture);

        let mut bad_audio = audio;
        bad_audio.edits = Some(vec![EditEntry {
            segment_duration: 726,
            media_time: 2112,
        }]);
        let bad = build_fixture(1001, video, Some(bad_audio));
        assert_malformed("粗时基编辑超出半个电影 tick 容差", &bad.bytes);
    }

    fn fetch_exact_edit_end(movie: &OutMovie, track: &OutTrack) {
        let edit = track.edits[0];
        assert!(edit.media_time >= 0);
        let end_media_ticks = u128::from(edit.segment_duration)
            * u128::from(track.media_timescale)
            / u128::from(movie.movie_timescale);
        assert_eq!(end_media_ticks, 34_752);
    }

    #[test]
    fn accepts_omitted_stss_as_all_keyframes_and_validates_sdtp() {
        let mut video = TrackSpec::video();
        video.stss = None;
        let fixture = build_fixture(1000, video.clone(), None);
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.tracks[0].keyframe_count, Some(30));
        let movie = parse_output_movie(&output);
        assert!(movie.tracks[0].stss.is_empty());
        verify_output_payloads(&output, &movie, &fixture);

        let mut all_sync_sdtp = vec![0, 0, 0, 0];
        all_sync_sdtp.extend(std::iter::repeat(0x20u8).take(30));
        video.sdtp = Some(all_sync_sdtp.clone());
        let fixture = build_fixture(1000, video.clone(), None);
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.tracks[0].keyframe_count, Some(30));
        let movie = parse_output_movie(&output);
        assert!(movie.tracks[0].stss.is_empty());
        assert_eq!(movie.tracks[0].sdtp_payload, all_sync_sdtp);
        verify_output_payloads(&output, &movie, &fixture);

        let mut dependent_sdtp = vec![0, 0, 0, 0];
        dependent_sdtp.extend(std::iter::repeat(0x10u8).take(30));
        video.sdtp = Some(dependent_sdtp);
        let fixture = build_fixture(1000, video.clone(), None);
        assert_unsupported("缺少 stss 且 sdtp 声明帧依赖", &fixture.bytes);

        video.stss = Some(vec![1, 11, 21]);
        video.sdtp = Some(vec![0, 0, 0, 0, 0x20]);
        let fixture = build_fixture(1000, video, None);
        assert_malformed("sdtp 长度与样本数不一致", &fixture.bytes);
    }

    #[test]
    fn preserves_legal_asc_extension_and_normalizes_apple_stream_type() {
        let mut audio = TrackSpec::audio();
        let extended_asc = vec![0x11, 0x90, 0x56, 0xE5, 0x00];
        audio.asc_override = Some(extended_asc.clone());
        let fixture = build_fixture(1000, TrackSpec::video(), Some(audio.clone()));
        let (output, _) = remux_bytes_with(&fixture.bytes, &audio_options(default_audio_edit()));
        let movie = parse_output_movie(&output);
        assert_eq!(
            audio_esds_payload(&movie.tracks[1]),
            expected_esds_payload(2, &extended_asc, 128_000, 120_000)
        );

        audio.asc_override = None;
        let fixture = build_fixture(1000, TrackSpec::video(), Some(audio.clone()));
        let moov = top_box(&fixture.bytes, b"moov");
        let audio_trak = child_spans(&fixture.bytes, moov, b"trak")[1];
        let stsd = path_box(&fixture.bytes, audio_trak, &[b"mdia", b"minf", b"stbl", b"stsd"]);
        let entry =
            parse_spans(&fixture.bytes, stsd.payload_start() + 8, stsd.payload_end())[0];
        let esds = parse_spans(
            &fixture.bytes,
            entry.payload_start() + 28,
            entry.payload_end(),
        )
        .into_iter()
        .find(|span| &span.typ == b"esds")
        .unwrap();
        let esds_payload = esds.payload(&fixture.bytes);
        let stream_position = esds_payload
            .windows(2)
            .position(|window| window == [0x40, 0x15])
            .unwrap();
        let mut mutated = fixture.bytes.clone();
        replace_bytes(
            &mut mutated,
            esds.payload_start() + stream_position + 1,
            &[0x14],
        );
        let (output, _) = remux_bytes_with(&mutated, &audio_options(default_audio_edit()));
        let movie = parse_output_movie(&output);
        assert_eq!(
            audio_esds_payload(&movie.tracks[1]),
            expected_esds_payload(2, &[0x11, 0x90], 128_000, 120_000)
        );

        audio.asc_override = Some(vec![0x11, 0x90, 0x56, 0xE5, 0x80]);
        let fixture = build_fixture(1000, TrackSpec::video(), Some(audio));
        assert_unsupported("AAC ASC 声明 SBR", &fixture.bytes);
    }

    #[test]
    fn preserves_high_profile_avcc_extension_and_apple_boxes() {
        let mut video = TrackSpec::video();
        video.avc_profile = Some((0x64, 0x00, 0x0c, vec![0xfd, 0xf8, 0xf8, 0x00]));
        video.pasp = None;
        video.fiel = Some([1, 0]);
        video.chrm = Some([0, 0]);
        let mut sdtp = vec![0, 0, 0, 0, 0x20];
        sdtp.extend(std::iter::repeat(0x10u8).take(29));
        video.sdtp = Some(sdtp.clone());
        let fixture = build_fixture(1000, video.clone(), None);
        let (output, report) = remux_bytes(&fixture.bytes);
        assert_eq!(report.tracks[0].keyframe_count, Some(3));
        let movie = parse_output_movie(&output);
        let track = &movie.tracks[0];
        assert_eq!(track.stss, vec![1, 11, 21]);
        assert_eq!(track.sdtp_payload, sdtp);
        assert_eq!(
            video_avc1_children(track),
            vec!["avcC".to_string(), "fiel".to_string(), "chrm".to_string()]
        );
        let entry = &track.sample_entry_payload;
        let children = parse_spans(entry, 78, entry.len());
        let mut expected_avcc = vec![1, 0x64, 0x00, 0x0c, 0xff, 0xe1];
        expected_avcc.extend_from_slice(&(TEST_SPS.len() as u16).to_be_bytes());
        expected_avcc.extend_from_slice(TEST_SPS);
        expected_avcc.push(1);
        expected_avcc.extend_from_slice(&(TEST_PPS.len() as u16).to_be_bytes());
        expected_avcc.extend_from_slice(TEST_PPS);
        expected_avcc.extend_from_slice(&[0xfd, 0xf8, 0xf8, 0x00]);
        assert_eq!(children[0].payload(entry), expected_avcc.as_slice());
        assert_eq!(children[1].payload(entry), [1, 0]);
        assert_eq!(children[2].payload(entry), [0, 0]);
        verify_output_payloads(&output, &movie, &fixture);

        video.avc_profile = Some((0x64, 0x00, 0x0c, Vec::new()));
        let fixture = build_fixture(1000, video.clone(), None);
        assert_malformed("High avcC 缺少扩展", &fixture.bytes);

        video.avc_profile = Some((
            0x64,
            0x00,
            0x0c,
            vec![0xfd, 0xf8, 0xf8, 0x01, 0x00, 0x04, 0xaa, 0xbb],
        ));
        let fixture = build_fixture(1000, video.clone(), None);
        assert_malformed("High avcC 扩展 SPS 长度与负载不符", &fixture.bytes);

        video.avc_profile = Some((0x4d, 0x40, 0x0a, vec![0xfd, 0xf8, 0xf8, 0x00]));
        let fixture = build_fixture(1000, video, None);
        assert_unsupported("Main avcC 携带未知尾部", &fixture.bytes);
    }

    #[test]
    fn top_level_uuid_box_is_accepted_when_valid_and_rejected_when_malformed() {
        let fixture = build_fixture(1000, TrackSpec::video(), Some(TrackSpec::audio()));
        let mut with_uuid = fixture.bytes.clone();
        // 合法 32 位顶层 uuid box：8 字节头 + 16 字节 usertype + 4 字节载荷
        let usertype = [0x11u8; 16];
        let payload = [0xde, 0xad, 0xbe, 0xef];
        let uuid_size = (8 + usertype.len() + payload.len()) as u32;
        with_uuid.extend_from_slice(&uuid_size.to_be_bytes());
        with_uuid.extend_from_slice(b"uuid");
        with_uuid.extend_from_slice(&usertype);
        with_uuid.extend_from_slice(&payload);
        let mut out = Cursor::new(Vec::new());
        let opts = audio_options(default_audio_edit());
        let report =
            remux_with_options(Cursor::new(&with_uuid), &mut out, &opts).expect("合法 32 位 uuid 应通过");
        assert_eq!(&out.get_ref()[4..8], b"ftyp");
        assert_eq!(&out.get_ref()[8..12], b"qt  ");
        assert_eq!(report.file_bytes as usize, out.get_ref().len());

        // 合法 64 位 largesize 顶层 uuid box
        let mut with_large_uuid = fixture.bytes.clone();
        let large_size = (16 + usertype.len()) as u64;
        with_large_uuid.extend_from_slice(&1u32.to_be_bytes());
        with_large_uuid.extend_from_slice(b"uuid");
        with_large_uuid.extend_from_slice(&large_size.to_be_bytes());
        with_large_uuid.extend_from_slice(&usertype);
        let mut out_large = Cursor::new(Vec::new());
        remux_with_options(Cursor::new(&with_large_uuid), &mut out_large, &opts)
            .expect("合法 64 位 uuid 应通过");
        assert_eq!(&out_large.get_ref()[8..12], b"qt  ");

        // 缺少 16 字节 usertype 的短 uuid box 必须拒绝
        let mut short_uuid = fixture.bytes.clone();
        short_uuid.extend_from_slice(&16u32.to_be_bytes());
        short_uuid.extend_from_slice(b"uuid");
        short_uuid.extend_from_slice(&[0u8; 8]);
        assert_malformed("短 uuid 缺少 usertype", &short_uuid);

        // 截断/越界的 uuid box 必须拒绝
        let mut truncated_uuid = fixture.bytes;
        truncated_uuid.extend_from_slice(&40u32.to_be_bytes());
        truncated_uuid.extend_from_slice(b"uuid");
        truncated_uuid.extend_from_slice(&usertype);
        assert_malformed("截断 uuid 越界", &truncated_uuid);
    }

    #[test]
    fn mdhd_one_tick_rounding_91999_vs_92000_is_accepted_and_larger_diff_rejected() {
        let mut video = TrackSpec::video();
        video.media_timescale = 48_000;
        video.stts = vec![(1, 92_000)];
        video.sample_sizes = vec![16];
        video.chunk_samples = vec![1];
        video.stss = Some(vec![1]);
        video.edits = None;
        let fixture = build_fixture(48_000, video, Some(TrackSpec::audio()));
        // 找到 video mdhd 的 duration 字段（值等于 92_000）并改为 91_999，精确复现 Windows MF 单 tick 舍入差
        let target_bytes = 92_000u32.to_be_bytes();
        let mdhd_dur_pos = fixture
            .bytes
            .windows(4)
            .position(|w| w == target_bytes)
            .expect("fixture 应含 video mdhd/stts 时长 92000");
        // 注意首个命中通常是 mvhd 或 mdhd；直接替换 mdhd（紧随 video timescale 48000 之后）
        let mut mdhd_positions = Vec::new();
        let bytes = &fixture.bytes;
        let mut i = 0;
        while i + 20 <= bytes.len() {
            if &bytes[i..i + 4] == b"mdhd" {
                let ver = bytes[i + 4];
                if ver == 0 {
                    let dur = u32::from_be_bytes([bytes[i + 20], bytes[i + 21], bytes[i + 22], bytes[i + 23]]);
                    if dur == 92_000 {
                        mdhd_positions.push(i + 20);
                    }
                }
            }
            i += 1;
        }
        assert_eq!(mdhd_positions.len(), 1, "found={mdhd_positions:?} first={mdhd_dur_pos}");
        let pos = mdhd_positions[0];

        let opts = audio_options(default_audio_edit());
        // 单 tick 舍入差：91999 vs 92000 -> 允许并输出 stts 实际时长 92000
        let mut one_tick = fixture.bytes.clone();
        replace_bytes(&mut one_tick, pos, &91_999u32.to_be_bytes());
        let mut out = Cursor::new(Vec::new());
        let report =
            remux_with_options(Cursor::new(&one_tick), &mut out, &opts).expect("91999 vs 92000 应通过");
        let vtrack = report.tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap();
        assert_eq!(vtrack.media_duration, 92_000);

        // >=2 tick 截断差：91998 vs 92000 -> 必须拒绝
        let mut two_ticks = fixture.bytes.clone();
        replace_bytes(&mut two_ticks, pos, &91_998u32.to_be_bytes());
        assert_malformed("mdhd 差 2 tick (91998 vs 92000)", &two_ticks);

        // 零时长：0 vs 92000 -> 必须拒绝
        let mut zero_dur = fixture.bytes;
        replace_bytes(&mut zero_dur, pos, &0u32.to_be_bytes());
        assert_malformed("mdhd 为 0", &zero_dur);
    }
}
