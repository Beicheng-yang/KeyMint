//! 灵键快速剪辑 Windows 最小实机端到端实测（ignored 测试 `qc_windows_e2e`）。
//! 作者：yangyang
//!
//! 口径：
//! - 只复用正式模块（timeline/assets/render/export/mov/reader）与录屏
//!   `record::mp4::win_mp4::Mp4Writer`，不另造产品实现，不修改录屏与 reader/mf 源码。
//! - 测试在独占输出目录内用正式写入器生成两目录同名、异色异频的 A/B 与无声 C，
//!   校验 MF 解码顺解/乱序 seek、PCM 分块逐位一致、同名 SourceId 路由与 10× 大窗；
//!   各取中间 1 秒按 A 0.1×、C 1×、B 10× 拼接，导出 MP4/MOV 30/60 四组独立报告，
//!   回读核对 11.1s、333/666 帧、532800 样本、闪白帧、蜂鸣频率与首尾误差。
//! - MOV 不传 `with_trusted_audio_priming`，绝不猜测 priming；另用真实 MP4 去除 edts 的
//!   副本验证缺少可信 priming 时 `mov::remux_with_options` 真实报错并保留诊断。
//! - 可选环境变量：`QC_OUT` 指定输出根目录；`QC_CASES`（`vfr` / `longgop` / `all` 或
//!   `名称=路径`）补真实 VFR 与长 GOP 外部素材的顺解/乱序 seek 验证；对应素材用
//!   `QC_VFR_MEDIA` / `QC_LONGGOP_MEDIA` 指定。未提供素材时仅记录跳过，不伪造素材。

use std::{
    fs::{self, File, OpenOptions},
    io::{Cursor, Write as _},
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::{core::config::RecordQuality, tools::record::mp4::win_mp4::Mp4Writer};

use super::{
    assets::{AssetSession, AssetTable},
    audio::PcmSource,
    effects::Canvas,
    export::{
        start_export, CancelToken, ExportError, ExportFormat, ExportProgress, ExportReport,
        ExportRequest, ExportSettings, ExportStage,
    },
    mov::{self, MovError, RemuxOptions, TrackKind},
    reader::{BgraFrame, MediaError, MediaInfo, MediaReader, PcmStatus},
    render::RenderPlan,
    timeline::{FrameRate, Rational, Source, SourceId, Timeline, SAMPLE_RATE},
};

const SOURCE_WIDTH: u32 = 320;
const SOURCE_HEIGHT: u32 = 240;
const SOURCE_FPS: u32 = 30;
const SOURCE_SECONDS: u64 = 2;
const TRIM_START_NUM: i128 = 1;
const TRIM_START_DEN: i128 = 2;
const TRIM_END_NUM: i128 = 3;
const TRIM_END_DEN: i128 = 2;
const SOURCE_FRAMES: u64 = SOURCE_SECONDS * SOURCE_FPS as u64;
const SOURCE_SAMPLES: u64 = SOURCE_SECONDS * SAMPLE_RATE as u64;
const FLASH_FIRST_FRAME: u64 = 24; // 2s 源中心 1.0s 附近 0.8s..1.2s 闪白
const FLASH_LAST_FRAME: u64 = 35;
const BEEP_START_SAMPLE: u64 = 36_000; // 源 0.75s..1.25s 蜂鸣
const BEEP_END_SAMPLE: u64 = 60_000;
const TONE_AMPLITUDE: f64 = 0.5;
const TONE_A_HZ: f64 = 440.0;
const TONE_B_HZ: f64 = 220.0;
const EXPECTED_DURATION_US: u64 = 11_100_000;
const EXPECTED_DURATION_100NS: i64 = 111_000_000;
const EXPECTED_SAMPLES: u64 = 532_800;
const EXPECTED_FRAMES_30: u64 = 333;
const EXPECTED_FRAMES_60: u64 = 666;
const MAX_PCM_READ_FRAMES: usize = 480_000;
const EVENT_A_CENTER_US: f64 = 5_000_000.0;
const EVENT_C_CENTER_US: f64 = 10_500_000.0;
const EVENT_B_CENTER_US: f64 = 11_050_000.0;
const A_BEEP_START_SAMPLE: u64 = 120_000;
const A_BEEP_END_SAMPLE: u64 = 360_000;
const B_BEEP_START_SAMPLE: u64 = 529_200;
const B_BEEP_END_SAMPLE: u64 = 531_600;
const ALIGN_MAX_LAG_SAMPLES: i64 = 2_400;
const ALIGN_AMPLITUDE_MIN: f64 = 0.08;
const SILENCE_RMS_MAX: f64 = 0.01;

const COLOR_RED: [u8; 4] = [0, 0, 255, 255];
const COLOR_GREEN: [u8; 4] = [0, 255, 0, 255];
const COLOR_BLUE: [u8; 4] = [255, 0, 0, 255];
const COLOR_WHITE: [u8; 4] = [255, 255, 255, 255];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceKind {
    A,
    B,
    C,
}

impl SourceKind {
    fn all() -> [Self; 3] {
        [Self::A, Self::B, Self::C]
    }

    fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
        }
    }

    fn dir_name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
        }
    }

    fn base_color(self) -> [u8; 4] {
        match self {
            Self::A => COLOR_RED,
            Self::B => COLOR_GREEN,
            Self::C => COLOR_BLUE,
        }
    }

    fn tone_hz(self) -> Option<f64> {
        match self {
            Self::A => Some(TONE_A_HZ),
            Self::B => Some(TONE_B_HZ),
            Self::C => None,
        }
    }

    fn with_audio(self) -> bool {
        self.tone_hz().is_some()
    }
}

struct GeneratedSource {
    kind: SourceKind,
    path: PathBuf,
    size_bytes: u64,
    fnv64: u64,
}

struct MainFixture {
    timeline: Timeline,
    assets: Arc<AssetTable>,
    source_a_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Swatch {
    White,
    Red,
    Green,
    Blue,
    Other,
}

struct Report {
    title: String,
    lines: String,
    failures: Vec<String>,
    skipped: bool,
}

impl Report {
    fn new(title: impl Into<String>) -> Self {
        let title = title.into();
        let mut report = Self {
            title: title.clone(),
            lines: String::new(),
            failures: Vec::new(),
            skipped: false,
        };
        report.info(format!("===== {title} ====="));
        report
    }

    fn mark_skipped(&mut self) {
        self.skipped = true;
    }

    fn info(&mut self, text: impl AsRef<str>) {
        for line in text.as_ref().lines() {
            self.lines.push_str(line);
            self.lines.push('\n');
        }
        println!("{}", text.as_ref());
    }

    fn pass(&mut self, name: &str, detail: impl AsRef<str>) {
        self.info(format!("[PASS] {name}: {}", detail.as_ref()));
    }

    fn fail(&mut self, name: &str, detail: impl AsRef<str>) {
        let message = format!("{name}: {}", detail.as_ref());
        self.info(format!("[FAIL] {message}"));
        self.failures.push(message);
    }

    fn check(&mut self, condition: bool, name: &str, detail: impl AsRef<str>) {
        if condition {
            self.pass(name, detail);
        } else {
            self.fail(name, detail);
        }
    }

    fn finish(&mut self, path: &Path) -> Result<(), String> {
        if !self.failures.is_empty() {
            self.info(format!("RESULT: FAIL ({})", self.title));
            let failures = self.failures.clone();
            for failure in failures {
                self.info(format!("  - {failure}"));
            }
        } else if self.skipped {
            self.info(format!("RESULT: SKIP ({})", self.title));
        } else {
            self.info(format!("RESULT: PASS ({})", self.title));
        }
        write_new_file(path, self.lines.as_bytes())?;
        println!("报告已保存：{}", path.display());
        Ok(())
    }
}

fn write_new_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("独占创建文件「{}」失败：{error}", path.display()))?;
    file.write_all(content)
        .map_err(|error| format!("写入文件「{}」失败：{error}", path.display()))?;
    file.flush()
        .map_err(|error| format!("刷新文件「{}」失败：{error}", path.display()))?;
    Ok(())
}

#[derive(Clone, Copy)]
struct CaseSpec {
    id: &'static str,
    format: ExportFormat,
    fps: FrameRate,
    expected_frames: u64,
}

impl CaseSpec {
    fn ext(self) -> &'static str {
        match self.format {
            ExportFormat::Mp4 => "mp4",
            ExportFormat::Mov => "mov",
        }
    }
}

#[derive(Default)]
struct ProgressSummary {
    stages: Vec<ExportStage>,
    last_video_done: u64,
    last_audio_done: u64,
    video_total: u64,
    audio_total: u64,
}

struct ProbeSource<S> {
    inner: S,
    max_requested_frames: usize,
}

impl<S: PcmSource> PcmSource for ProbeSource<S> {
    fn read_samples(
        &mut self,
        source_id: SourceId,
        start_frame: u64,
        out: &mut [[f32; 2]],
    ) -> Result<(), super::audio::AudioError> {
        self.max_requested_frames = self.max_requested_frames.max(out.len());
        self.inner.read_samples(source_id, start_frame, out)
    }
}

#[test]
#[ignore]
fn qc_windows_e2e() {
    let started = Instant::now();
    let run_token = current_run_token();
    let (base_dir, run_dir) = match prepare_run_dir() {
        Ok(paths) => paths,
        Err(error) => {
            emit_fail_marker(&run_token, &format!("创建独占输出目录失败：{error}"));
            panic!("创建独占输出目录失败：{error}");
        }
    };
    println!("QC_OUT_BASE={}", base_dir.display());
    println!("QC_RUN_DIR={}", run_dir.display());
    let run_info = collect_run_info(&base_dir, &run_dir);
    println!("{run_info}");
    if let Err(error) = write_new_file(
        &run_dir.join("reports").join("run_info.txt"),
        run_info.as_bytes(),
    ) {
        emit_fail_marker(&run_token, &error);
        panic!("写入运行信息失败：{error}");
    }

    let sources = match generate_all_sources(&run_dir) {
        Ok(sources) => sources,
        Err(error) => {
            let message = format!("前置素材生成失败：{error}");
            write_all_case_failure_reports(&run_dir, &message);
            emit_fail_marker(&run_token, &message);
            panic!("{message}");
        }
    };
    let fixture = match build_main_fixture(&sources) {
        Ok(fixture) => fixture,
        Err(error) => {
            let message = format!("时间轴/素材表构建失败：{error}");
            write_all_case_failure_reports(&run_dir, &message);
            emit_fail_marker(&run_token, &message);
            panic!("{message}");
        }
    };

    let mut overall_failures = Vec::new();
    match run_alignment_self_tests(&run_dir) {
        Ok(()) => {}
        Err(error) => overall_failures.push(format!("对齐自测：{error}")),
    }

    let mut reader_report = Report::new("reader_checks");
    verify_sources_and_reader(&mut reader_report, &run_dir, &sources);
    verify_main_fixture(&mut reader_report, &fixture);
    if let Err(error) = reader_report.finish(&run_dir.join("reports").join("reader_checks.txt")) {
        overall_failures.push(error);
    }
    overall_failures.extend(reader_report.failures.iter().cloned());

    let cases = [
        CaseSpec {
            id: "mp4_30",
            format: ExportFormat::Mp4,
            fps: FrameRate::Fps30,
            expected_frames: EXPECTED_FRAMES_30,
        },
        CaseSpec {
            id: "mp4_60",
            format: ExportFormat::Mp4,
            fps: FrameRate::Fps60,
            expected_frames: EXPECTED_FRAMES_60,
        },
        CaseSpec {
            id: "mov_30",
            format: ExportFormat::Mov,
            fps: FrameRate::Fps30,
            expected_frames: EXPECTED_FRAMES_30,
        },
        CaseSpec {
            id: "mov_60",
            format: ExportFormat::Mov,
            fps: FrameRate::Fps60,
            expected_frames: EXPECTED_FRAMES_60,
        },
    ];
    let mut case_results: Vec<(&'static str, &'static str)> =
        cases.iter().map(|case| (case.id, "NOT RUN")).collect();
    for (index, case) in cases.into_iter().enumerate() {
        match run_case(&run_dir, &fixture, case) {
            Ok(()) => case_results[index].1 = "PASS",
            Err(error) => {
                case_results[index].1 = "FAIL";
                overall_failures.push(format!("用例 {}：{error}", case.id));
            }
        }
    }

    let mut optional_results: Vec<(String, &'static str)> = Vec::new();
    match optional_cases() {
        Ok(optional) => {
            for case in optional {
                match run_optional_case(&run_dir, &case) {
                    Ok(status) => optional_results.push((case.name, status)),
                    Err(error) => {
                        overall_failures.push(format!("可选用例 {}：{error}", case.name));
                        optional_results.push((case.name, "FAIL"));
                    }
                }
            }
        }
        Err(error) => overall_failures.push(format!("QC_CASES 解析失败：{error}")),
    }

    let elapsed = started.elapsed();
    let groups_line = format!(
        "四组结果：{}",
        case_results
            .iter()
            .map(|(name, status)| format!("{name}={status}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let optional_line = if optional_results.is_empty() {
        "可选用例：未请求".to_string()
    } else {
        format!(
            "可选用例：{}",
            optional_results
                .iter()
                .map(|(name, status)| format!("{name}={status}"))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    let summary = if overall_failures.is_empty() {
        format!(
            "{groups_line}\n{optional_line}\nQC 实测通过：四组独立报告均 PASS，耗时 {:.2?}；输出目录 {}",
            elapsed,
            run_dir.display()
        )
    } else {
        format!(
            "{groups_line}\n{optional_line}\nQC 实测失败（{} 项），耗时 {:.2?}；输出目录 {}\n{}",
            overall_failures.len(),
            elapsed,
            run_dir.display(),
            overall_failures.join("\n")
        )
    };
    println!("{summary}");
    let summary_content = format!("{run_info}\n{summary}\n");
    if let Err(error) = write_new_file(
        &run_dir.join("reports").join("summary.txt"),
        summary_content.as_bytes(),
    ) {
        overall_failures.push(format!("写入汇总报告失败：{error}"));
        let failed = format!(
            "{groups_line}\n{optional_line}\nQC 实测失败（{} 项）：写入汇总报告失败：{error}",
            overall_failures.len()
        );
        println!("{failed}");
        emit_fail_marker(&run_token, "写入汇总报告失败");
        assert!(false, "写入汇总报告失败：{error}");
    }
    if overall_failures.is_empty() {
        println!("QC_WINDOWS_E2E_PASS run={run_token}");
    } else {
        emit_fail_marker(&run_token, "存在失败项");
        assert!(
            false,
            "QC 实测存在失败项：\n{}",
            overall_failures.join("\n")
        );
    }
}

fn current_run_token() -> String {
    env_nonempty("QC_RUN_TOKEN")
        .map(|value| {
            value
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "manual".to_string())
}

fn emit_fail_marker(run_token: &str, reason: &str) {
    let clean = reason.replace(['\r', '\n'], " ");
    println!("QC_WINDOWS_E2E_FAIL run={run_token} reason={clean}");
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "未知 panic".to_string()
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().trim_matches('"').to_string())
        .filter(|value| !value.is_empty())
}

fn prepare_run_dir() -> Result<(PathBuf, PathBuf), String> {
    let base = match env_nonempty("QC_OUT") {
        Some(path) => PathBuf::from(path),
        None => {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .unwrap_or_else(std::env::temp_dir);
            exe_dir.join("qc_out")
        }
    };
    fs::create_dir_all(&base)
        .map_err(|error| format!("无法创建输出根目录「{}」：{error}", base.display()))?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    for attempt in 0..1024u32 {
        let candidate = base.join(format!("run_{pid}_{nanos:x}_{attempt}"));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                for sub in ["sources", "outputs", "reports", "negative"] {
                    fs::create_dir(candidate.join(sub))
                        .map_err(|error| format!("创建子目录「{sub}」失败：{error}"))?;
                }
                return Ok((base, candidate));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "无法创建独占输出目录「{}」：{error}",
                    candidate.display()
                ))
            }
        }
    }
    Err(format!("无法在「{}」下创建唯一输出目录", base.display()))
}

fn collect_run_info(base: &Path, run: &Path) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "time_utc={:?} pid={} os={} arch={}",
        SystemTime::now(),
        std::process::id(),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    lines.push(format!("qc_out_base={}", base.display()));
    lines.push(format!("qc_run_dir={}", run.display()));
    for key in ["QC_CASES", "QC_OUT", "QC_VFR_MEDIA", "QC_LONGGOP_MEDIA"] {
        lines.push(format!("{key}={}", env_nonempty(key).unwrap_or_default()));
    }
    match Command::new("cmd").args(["/C", "ver"]).output() {
        Ok(output) => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            lines.push(format!("windows_ver={version}"));
        }
        Err(error) => lines.push(format!("windows_ver=unknown ({error})")),
    }
    lines.join("\n")
}

fn generate_all_sources(run_dir: &Path) -> Result<Vec<GeneratedSource>, String> {
    let mut sources = Vec::new();
    for kind in SourceKind::all() {
        sources.push(generate_source(run_dir, kind)?);
    }
    Ok(sources)
}

fn generate_source(run_dir: &Path, kind: SourceKind) -> Result<GeneratedSource, String> {
    let dir = run_dir.join("sources").join(kind.dir_name());
    fs::create_dir_all(&dir)
        .map_err(|error| format!("创建 {} 素材目录失败：{error}", kind.label()))?;
    let final_path = dir.join("clip.mp4");
    let temp_path = dir.join(".clip.tmp.mp4");
    if final_path.exists() || temp_path.exists() {
        return Err(format!(
            "独占目录中已存在同名素材：{}",
            final_path.display()
        ));
    }
    let mut writer = unsafe {
        Mp4Writer::open(
            temp_path,
            final_path.clone(),
            SOURCE_WIDTH as i32,
            SOURCE_HEIGHT as i32,
            SOURCE_FPS,
            RecordQuality::Hd,
            kind.with_audio(),
        )
    }
    .map_err(|error| format!("打开 {} 正式 MP4 写入器失败：{error}", kind.label()))?;

    for frame in 0..SOURCE_FRAMES {
        let color = if (FLASH_FIRST_FRAME..=FLASH_LAST_FRAME).contains(&frame) {
            COLOR_WHITE
        } else {
            kind.base_color()
        };
        let mut bgra = Vec::with_capacity((SOURCE_WIDTH * SOURCE_HEIGHT * 4) as usize);
        for _ in 0..(SOURCE_WIDTH * SOURCE_HEIGHT) {
            bgra.extend_from_slice(&color);
        }
        let pts = endpoint_100ns(frame, SOURCE_FPS)?;
        unsafe { writer.write_video_bgra(&bgra, pts) }
            .map_err(|error| format!("写入 {} 视频帧 {frame} 失败：{error}", kind.label()))?;
    }

    if let Some(freq) = kind.tone_hz() {
        let mut pcm16 = Vec::with_capacity((SOURCE_SAMPLES * 2) as usize);
        for sample in 0..SOURCE_SAMPLES {
            let value = if (BEEP_START_SAMPLE..BEEP_END_SAMPLE).contains(&sample) {
                let phase = std::f64::consts::TAU * freq * (sample as f64) / f64::from(SAMPLE_RATE);
                (phase.sin() * TONE_AMPLITUDE * 32767.0)
                    .round()
                    .clamp(-32768.0, 32767.0) as i16
            } else {
                0
            };
            pcm16.push(value);
            pcm16.push(value);
        }
        let mut cursor = 0u64;
        while cursor < SOURCE_SAMPLES {
            let frames = (SOURCE_SAMPLES - cursor).min(1024) as usize;
            let start = (cursor as usize) * 2;
            let end = start + frames * 2;
            let start_pts = endpoint_100ns(cursor, SAMPLE_RATE)?;
            let next = cursor + frames as u64;
            let end_pts = endpoint_100ns(next, SAMPLE_RATE)?;
            unsafe { writer.write_audio_pcm16(&pcm16[start..end], start_pts, end_pts - start_pts) }
                .map_err(|error| format!("写入 {} 音频块 {cursor} 失败：{error}", kind.label()))?;
            cursor = next;
        }
    }

    let (path, bytes, _rounded_secs) = unsafe { writer.finish() }
        .map_err(|error| format!("封装 {} 源 MP4 失败：{error}", kind.label()))?;
    if path != final_path {
        return Err(format!(
            "{} 源 MP4 发布路径异常：期望「{}」，实际「{}」",
            kind.label(),
            final_path.display(),
            path.display()
        ));
    }
    let meta = fs::metadata(&path)
        .map_err(|error| format!("读取 {} 源 MP4 元数据失败：{error}", kind.label()))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() != bytes {
        return Err(format!(
            "{} 源 MP4 文件大小异常：metadata={} finish={bytes}",
            kind.label(),
            meta.len()
        ));
    }
    let fnv64 = fnv1a_file(&path)?;
    println!(
        "已生成 {} 源：{}（{} 字节，FNV1a64={fnv64:016x}）",
        kind.label(),
        path.display(),
        bytes
    );
    Ok(GeneratedSource {
        kind,
        path,
        size_bytes: bytes,
        fnv64,
    })
}

fn build_main_fixture(sources: &[GeneratedSource]) -> Result<MainFixture, String> {
    let mut table = AssetTable::new();
    let mut timeline = Timeline::new();
    let two_seconds = Rational::new(SOURCE_SECONDS as i128, 1).map_err(|e| e.to_string())?;
    let source_rate = Rational::new(SOURCE_FPS as i128, 1).map_err(|e| e.to_string())?;
    let src_in = Rational::new(TRIM_START_NUM, TRIM_START_DEN).map_err(|e| e.to_string())?;
    let src_out = Rational::new(TRIM_END_NUM, TRIM_END_DEN).map_err(|e| e.to_string())?;
    let entries = [
        (
            SourceKind::A,
            Rational::new(1, 10).map_err(|e| e.to_string())?,
        ),
        (
            SourceKind::C,
            Rational::new(1, 1).map_err(|e| e.to_string())?,
        ),
        (
            SourceKind::B,
            Rational::new(10, 1).map_err(|e| e.to_string())?,
        ),
    ];
    for (kind, speed) in entries {
        let source = find_source(sources, kind)?;
        let media_source = Source::cfr("clip.mp4", two_seconds.clone(), source_rate.clone())
            .map_err(|error| format!("创建源 {} 失败：{error}", kind.label()))?;
        let source_id = media_source.id();
        table
            .register(source_id, "clip.mp4", source.path.clone())
            .map_err(|error| format!("注册源 {} 失败：{error}", kind.label()))?;
        timeline
            .append(media_source, src_in.clone(), src_out.clone(), speed)
            .map_err(|error| format!("拼接源 {} 失败：{error}", kind.label()))?;
    }
    let total = timeline.total();
    let expected_total = Rational::new(111, 10).map_err(|e| e.to_string())?;
    if total != expected_total {
        return Err(format!("拼接总时长异常：期望 111/10，实际 {total}"));
    }
    let source_a_path = find_source(sources, SourceKind::A)?.path.clone();
    Ok(MainFixture {
        timeline,
        assets: Arc::new(table),
        source_a_path,
    })
}

fn find_source<'a>(
    sources: &'a [GeneratedSource],
    kind: SourceKind,
) -> Result<&'a GeneratedSource, String> {
    sources
        .iter()
        .find(|source| source.kind == kind)
        .ok_or_else(|| format!("缺少源 {}", kind.label()))
}

fn verify_sources_and_reader(report: &mut Report, run_dir: &Path, sources: &[GeneratedSource]) {
    for source in sources {
        let label = source.kind.label();
        report.info(format!(
            "源 {}：path={} bytes={} fnv1a64={:016x}",
            label,
            source.path.display(),
            source.size_bytes,
            source.fnv64
        ));
        let reader = match MediaReader::open(&source.path) {
            Ok(reader) => reader,
            Err(error) => {
                report.fail(&format!("源 {label} 打开"), format!("{error} ({error:?})"));
                continue;
            }
        };
        let info = reader.probe();
        report.info(format!("源 {label} probe={info:?}"));
        report.check(
            info.has_video(),
            &format!("源 {label} 视频轨"),
            "Media Foundation 探测到视频流",
        );
        match info.video.as_ref() {
            Some(video) => {
                report.check(
                    video.display_width == SOURCE_WIDTH && video.display_height == SOURCE_HEIGHT,
                    &format!("源 {label} 视频尺寸"),
                    format!(
                        "{}x{}（{}）",
                        video.display_width, video.display_height, video.codec
                    ),
                );
                report.check(
                    video.rotation_degrees == 0 && video.pixel_aspect_num == video.pixel_aspect_den,
                    &format!("源 {label} 旋转/像素比"),
                    format!(
                        "rotation={} pasp={}/{}",
                        video.rotation_degrees, video.pixel_aspect_num, video.pixel_aspect_den
                    ),
                );
            }
            None => report.fail(&format!("源 {label} 视频信息"), "缺少 VideoInfo"),
        }
        let duration_delta = (info.duration_us as i64 - (SOURCE_SECONDS * 1_000_000) as i64).abs();
        report.check(
            duration_delta <= 100_000,
            &format!("源 {label} 时长"),
            format!(
                "duration_us={}（目标 {}，误差 {}us）",
                info.duration_us,
                SOURCE_SECONDS * 1_000_000,
                info.duration_us as i64 - (SOURCE_SECONDS * 1_000_000) as i64
            ),
        );
        if source.kind.with_audio() {
            match info.audio.as_ref() {
                Some(audio) => {
                    report.check(
                        audio.source_sample_rate == SAMPLE_RATE
                            && audio.source_channels == 2
                            && audio.decoded_sample_rate == SAMPLE_RATE
                            && audio.decoded_channels == 2,
                        &format!("源 {label} 音频格式"),
                        format!(
                            "codec={} source={}Hz/{}ch decoded={}Hz/{}ch",
                            audio.codec,
                            audio.source_sample_rate,
                            audio.source_channels,
                            audio.decoded_sample_rate,
                            audio.decoded_channels
                        ),
                    );
                }
                None => report.fail(&format!("源 {label} 音频轨"), "缺少 AudioInfo"),
            }
            report.check(
                info.first_audio_pts_us.is_some(),
                &format!("源 {label} 音频首 PTS"),
                format!("first_audio_pts_us={:?}", info.first_audio_pts_us),
            );
        } else {
            report.check(
                info.audio.is_none() && info.first_audio_pts_us.is_none(),
                &format!("源 {label} 无声"),
                format!(
                    "audio={:?} first_audio_pts_us={:?}",
                    info.audio.is_none(),
                    info.first_audio_pts_us
                ),
            );
        }

        verify_source_video_seek(report, &source.path, &info, label);
        verify_source_pcm(report, &source.path, &info, source.kind);
    }
    verify_corrupt_file(report, run_dir);
    verify_same_name_routing(report, sources);
}

fn target_times_us(info: &MediaInfo) -> Vec<i64> {
    let start = info.first_video_pts_us.unwrap_or(0).max(0);
    let end = (info.duration_us as i64 - 1).max(start);
    let mut times = vec![start, end];
    for step in 1..8 {
        let span = end - start;
        times.push(start + span * step / 8);
    }
    times.sort_unstable();
    times.dedup();
    times
}

fn fingerprint(frame: &BgraFrame) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in [
        frame.width.to_le_bytes().as_slice(),
        frame.height.to_le_bytes().as_slice(),
        frame.stride.to_le_bytes().as_slice(),
        frame.pts_us.to_le_bytes().as_slice(),
        frame.duration_us.to_le_bytes().as_slice(),
    ] {
        for value in byte {
            hash ^= u64::from(*value);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    for value in &frame.bgra {
        hash ^= u64::from(*value);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn verify_source_video_seek(report: &mut Report, path: &Path, info: &MediaInfo, label: &str) {
    let times = target_times_us(info);
    let first = info.first_video_pts_us.unwrap_or(0);
    let mut sequential = Vec::with_capacity(times.len());
    let mut seq_reader = match MediaReader::open(path) {
        Ok(reader) => reader,
        Err(error) => {
            report.fail(&format!("源 {label} 顺解读取打开"), error.to_string());
            return;
        }
    };
    let mut frame = BgraFrame::default();
    for &target_us in &times {
        match seq_reader.frame_at(target_us, &mut frame) {
            Ok(()) => sequential.push((target_us, fingerprint(&frame))),
            Err(error) => {
                report.fail(
                    &format!("源 {label} 顺解 {target_us}us"),
                    format!("{error} ({error:?})"),
                );
                return;
            }
        }
    }
    report.pass(
        &format!("源 {label} 顺解"),
        format!("{} 个目标时刻逐帧读取成功", times.len()),
    );

    let mut order: Vec<usize> = (0..times.len()).collect();
    let mut lcg = 0x9e37_79b9_7f4a_7c15u64 ^ times.len() as u64;
    let mut next_rand = || {
        lcg ^= lcg << 13;
        lcg ^= lcg >> 7;
        lcg ^= lcg << 17;
        lcg
    };
    for index in (1..order.len()).rev() {
        let swap = (next_rand() as usize) % (index + 1);
        order.swap(index, swap);
    }
    let mut random_reader = match MediaReader::open(path) {
        Ok(reader) => reader,
        Err(error) => {
            report.fail(&format!("源 {label} 乱序读取打开"), error.to_string());
            return;
        }
    };
    let mut mismatches = Vec::new();
    for index in order {
        let (target_us, expected) = sequential[index];
        if let Err(error) = random_reader.seek(target_us) {
            mismatches.push(format!("seek {target_us}us 失败：{error}"));
            continue;
        }
        match random_reader.frame_at(target_us, &mut frame) {
            Ok(()) => {
                let got = fingerprint(&frame);
                if got != expected {
                    mismatches.push(format!(
                        "时刻 {target_us}us 指纹不一致：顺解 {expected:016x} 乱序 {got:016x}"
                    ));
                }
            }
            Err(error) => mismatches.push(format!("乱序读取 {target_us}us 失败：{error}")),
        }
    }
    report.check(
        mismatches.is_empty(),
        &format!("源 {label} 乱序 seek 对照顺解"),
        if mismatches.is_empty() {
            format!("{} 个目标逐像素一致", times.len())
        } else {
            mismatches.join("; ")
        },
    );
    match random_reader.frame_at(info.duration_us as i64, &mut frame) {
        Err(MediaError::Eof) => {
            report.pass(&format!("源 {label} 视频 EOF"), "duration_us 处返回 Eof")
        }
        other => report.fail(
            &format!("源 {label} 视频 EOF"),
            format!("期望 Eof，实际 {:?}", other.err()),
        ),
    }
    if first > 0 {
        match random_reader.frame_at(first - 1, &mut frame) {
            Err(MediaError::BeforeStart { .. }) => report.pass(
                &format!("源 {label} 首帧前"),
                format!("{}us 返回 BeforeStart", first - 1),
            ),
            other => report.fail(
                &format!("源 {label} 首帧前"),
                format!("期望 BeforeStart，实际 {:?}", other.err()),
            ),
        }
    }
}

fn verify_source_pcm(report: &mut Report, path: &Path, info: &MediaInfo, kind: SourceKind) {
    let label = kind.label();
    let total = info.total_samples_48k;
    let mut reader = match MediaReader::open(path) {
        Ok(reader) => reader,
        Err(error) => {
            report.fail(&format!("源 {label} PCM 打开"), error.to_string());
            return;
        }
    };
    let mut out = Vec::new();
    if !kind.with_audio() {
        match reader.pcm_at(0, 4800, &mut out) {
            Ok(chunk) => {
                let zeros = chunk.frames == 4800
                    && out.len() == chunk.frames * 2
                    && out.iter().all(|sample| *sample == 0.0);
                report.check(
                    chunk.status == PcmStatus::Silent && zeros,
                    &format!("源 {label} 无声 PCM"),
                    format!(
                        "start={} frames={} status={:?} all_zero={zeros}",
                        chunk.start_sample, chunk.frames, chunk.status
                    ),
                );
            }
            Err(error) => report.fail(&format!("源 {label} 无声 PCM"), error.to_string()),
        }
        match reader.pcm_at(total, 1, &mut out) {
            Ok(chunk) => report.check(
                chunk.status == PcmStatus::Eof && chunk.frames == 0,
                &format!("源 {label} PCM EOF"),
                format!("{} 处返回 {:?}", total, chunk.status),
            ),
            Err(error) => report.fail(&format!("源 {label} PCM EOF"), error.to_string()),
        }
        return;
    }

    let start = (total / 4).max(1);
    let len = 12_000usize.min(total.saturating_sub(start) as usize);
    if len == 0 {
        report.fail(&format!("源 {label} PCM 分块"), "源可读样本不足");
        return;
    }
    let mut whole = Vec::new();
    match reader.pcm_at(start, len, &mut whole) {
        Ok(chunk) => {
            report.check(
                chunk.status == PcmStatus::Data
                    && chunk.start_sample == start
                    && chunk.frames == len
                    && whole.len() == len * 2
                    && whole
                        .iter()
                        .all(|sample| sample.is_finite() && sample.abs() <= 1.0),
                &format!("源 {label} PCM 整窗"),
                format!(
                    "start={start} frames={} status={:?}",
                    chunk.frames, chunk.status
                ),
            );
        }
        Err(error) => {
            report.fail(&format!("源 {label} PCM 整窗"), error.to_string());
            return;
        }
    }
    let mut pieces = Vec::new();
    let mut cursor = start;
    let remaining_chunks = [333usize, 1024, 4096];
    let mut index = 0usize;
    while (cursor - start) < len as u64 {
        let done = (cursor - start) as usize;
        let want = remaining_chunks
            .get(index)
            .copied()
            .unwrap_or(len - done)
            .min(len - done);
        let mut part = Vec::new();
        match reader.pcm_at(cursor, want, &mut part) {
            Ok(chunk) => {
                if chunk.start_sample != cursor
                    || chunk.frames != want
                    || part.len() != want * 2
                    || chunk.status != PcmStatus::Data
                {
                    report.fail(
                        &format!("源 {label} PCM 分块"),
                        format!(
                            "cursor={cursor} want={want} 返回 start={} frames={} status={:?} len={}",
                            chunk.start_sample,
                            chunk.frames,
                            chunk.status,
                            part.len()
                        ),
                    );
                    return;
                }
                pieces.extend_from_slice(&part);
                cursor += want as u64;
            }
            Err(error) => {
                report.fail(&format!("源 {label} PCM 分块"), error.to_string());
                return;
            }
        }
        index += 1;
    }
    report.check(
        pieces == whole,
        &format!("源 {label} PCM 随机分块逐位一致"),
        format!("整窗 {} 样本 vs 分块 {} 样本", whole.len(), pieces.len()),
    );
    // 乱序读取另一段后再读原窗，验证确定性缓存/定位不串数据。
    let other_start = (total / 2).max(1);
    let other_len = 4096usize.min(total.saturating_sub(other_start) as usize);
    let mut other = Vec::new();
    if let Err(error) = reader.pcm_at(other_start, other_len, &mut other) {
        report.fail(&format!("源 {label} PCM 乱序区间"), error.to_string());
        return;
    }
    let mut again = Vec::new();
    match reader.pcm_at(start, len, &mut again) {
        Ok(chunk) => report.check(
            chunk.start_sample == start && again == whole,
            &format!("源 {label} PCM 乱序后原窗一致"),
            format!("frames={} status={:?}", chunk.frames, chunk.status),
        ),
        Err(error) => report.fail(&format!("源 {label} PCM 乱序后原窗一致"), error.to_string()),
    }
    match reader.pcm_at(total, 1, &mut out) {
        Ok(chunk) => report.check(
            chunk.status == PcmStatus::Eof && chunk.frames == 0,
            &format!("源 {label} PCM EOF"),
            format!(
                "{} 处返回 {:?} frames={}",
                total, chunk.status, chunk.frames
            ),
        ),
        Err(error) => report.fail(&format!("源 {label} PCM EOF"), error.to_string()),
    }
    let tail_start = total.saturating_sub(10);
    if tail_start > 0 {
        let expected_tail = (total - tail_start) as usize;
        match reader.pcm_at(tail_start, 100, &mut out) {
            Ok(chunk) => report.check(
                chunk.status == PcmStatus::Eof && chunk.frames == expected_tail,
                &format!("源 {label} PCM 尾短读精确帧数"),
                format!(
                    "start={tail_start} 请求 100 期望 frames={expected_tail} 实际 frames={} status={:?}",
                    chunk.frames, chunk.status
                ),
            ),
            Err(error) => report.fail(&format!("源 {label} PCM 尾短读精确帧数"), error.to_string()),
        }
    }
}

fn verify_corrupt_file(report: &mut Report, run_dir: &Path) {
    let path = run_dir.join("sources").join("corrupt.mp4");
    if let Err(error) = write_new_file(&path, b"not a valid media container for keymint qc smoke") {
        report.fail("损坏文件构造", error);
        return;
    }
    match MediaReader::open(&path) {
        Err(MediaError::Corrupt(_))
        | Err(MediaError::Unsupported(_))
        | Err(MediaError::MissingComponent(_)) => report.pass(
            "损坏文件分类",
            "损坏文件返回 Corrupt/Unsupported/MissingComponent",
        ),
        Err(error) => report.fail("损坏文件分类", format!("错误分类不符：{error:?}")),
        Ok(_) => report.fail("损坏文件分类", "损坏文件不应打开成功"),
    }
}

fn verify_same_name_routing(report: &mut Report, sources: &[GeneratedSource]) {
    let mut table = AssetTable::new();
    let duration = Rational::new(SOURCE_SECONDS as i128, 1).expect("2s");
    let rate = Rational::new(SOURCE_FPS as i128, 1).expect("30fps");
    let mut ids = Vec::with_capacity(3);
    for kind in [SourceKind::A, SourceKind::B, SourceKind::C] {
        let source = find_source(sources, kind).expect("源存在");
        let media = Source::cfr("clip.mp4", duration.clone(), rate.clone()).expect("源创建");
        ids.push(media.id());
        if let Err(error) = table.register(media.id(), "clip.mp4", source.path.clone()) {
            report.fail("同名路由注册", format!("{}：{error}", kind.label()));
            return;
        }
    }
    let assets = Arc::new(table);
    let mut session = match AssetSession::with_limit(Arc::clone(&assets), 2) {
        Ok(session) => session,
        Err(error) => {
            report.fail("同名路由会话", error.to_string());
            return;
        }
    };
    let base_time = Rational::new(1, 5).expect("0.2s");
    let flash_time = Rational::new(1, 1).expect("1s");
    let tail_time = Rational::new(9, 5).expect("1.8s");
    let expected = [
        (SourceKind::A, Swatch::Red),
        (SourceKind::B, Swatch::Green),
        (SourceKind::C, Swatch::Blue),
    ];
    let mut mismatches = Vec::new();
    for (time, time_label, want_flash) in [
        (&base_time, "0.2s", false),
        (&flash_time, "1.0s", true),
        (&tail_time, "1.8s", false),
    ] {
        for (index, (kind, base_swatch)) in expected.iter().enumerate() {
            let mut frame = BgraFrame::default();
            match session.frame_at(ids[index], time, &mut frame) {
                Ok(_) => {
                    let expected_swatch = if want_flash {
                        Swatch::White
                    } else {
                        *base_swatch
                    };
                    match classify_swatch(&frame) {
                        Ok(got) if got == expected_swatch => {}
                        Ok(got) => mismatches.push(format!(
                            "{}@{time_label} 期望 {expected_swatch:?} 实际 {got:?}",
                            kind.label()
                        )),
                        Err(error) => {
                            mismatches.push(format!("{}@{time_label} {error}", kind.label()))
                        }
                    }
                }
                Err(error) => {
                    mismatches.push(format!("{}@{time_label} 读取失败：{error}", kind.label()))
                }
            }
        }
    }
    report.check(
        mismatches.is_empty(),
        "同名异色异频路由",
        if mismatches.is_empty() {
            format!(
                "三目录同名 clip.mp4 经 SourceId 交错读取颜色正确，活跃解码器={}（<=2）",
                session.active_decoders()
            )
        } else {
            mismatches.join("; ")
        },
    );
    report.check(
        session.active_decoders() <= 2,
        "同名路由解码器上限",
        format!("active_decoders={}", session.active_decoders()),
    );

    let mut pcm = vec![[0.0f32; 2]; 2048];
    let start_sample = 48_000u64; // 源 1.0s，蜂鸣区间内
    let mut tone_failures = Vec::new();
    for (index, kind) in [SourceKind::A, SourceKind::B, SourceKind::C]
        .into_iter()
        .enumerate()
    {
        if let Err(error) = session.read_samples(ids[index], start_sample, &mut pcm) {
            tone_failures.push(format!("{} PcmSource 失败：{error}", kind.label()));
            continue;
        }
        let flat: Vec<f32> = pcm.iter().flat_map(|frame| [frame[0], frame[1]]).collect();
        let rms = rms(&flat, pcm.len());
        match kind {
            SourceKind::A | SourceKind::B => {
                let expected = kind.tone_hz().expect("蜂鸣频率");
                let own = tone_amplitude(&flat, pcm.len(), expected);
                let other = tone_amplitude(
                    &flat,
                    pcm.len(),
                    if kind == SourceKind::A {
                        TONE_B_HZ
                    } else {
                        TONE_A_HZ
                    },
                );
                if rms < 0.1 || own < 0.15 || own < other * 1.5 {
                    tone_failures.push(format!(
                        "{} 1.0s 蜂鸣异常 rms={rms:.4} own={own:.4} other={other:.4}",
                        kind.label()
                    ));
                }
            }
            SourceKind::C => {
                if rms > 1e-4 || pcm.iter().any(|frame| frame != &[0.0, 0.0]) {
                    tone_failures.push(format!("C 1.0s 应为全零 rms={rms:.6}"));
                }
            }
        }
    }
    report.check(
        tone_failures.is_empty(),
        "同名 PcmSource 路由与源蜂鸣",
        if tone_failures.is_empty() {
            format!("A={TONE_A_HZ}Hz B={TONE_B_HZ}Hz C=静音（2048 帧）")
        } else {
            tone_failures.join("; ")
        },
    );
}

fn verify_main_fixture(report: &mut Report, fixture: &MainFixture) {
    let expected_frames_30 = EXPECTED_FRAMES_30;
    let expected_frames_60 = EXPECTED_FRAMES_60;
    report.check(
        fixture.timeline.frame_count(FrameRate::Fps30).ok() == Some(expected_frames_30)
            && fixture.timeline.frame_count(FrameRate::Fps60).ok() == Some(expected_frames_60)
            && fixture.timeline.sample_count().ok() == Some(EXPECTED_SAMPLES),
        "主时间轴计数",
        format!(
            "A 0.1x + C 1x + B 10x：total={} frames30={:?} frames60={:?} samples={:?}",
            fixture.timeline.total(),
            fixture.timeline.frame_count(FrameRate::Fps30).ok(),
            fixture.timeline.frame_count(FrameRate::Fps60).ok(),
            fixture.timeline.sample_count().ok()
        ),
    );
    let plan = match RenderPlan::new(&fixture.timeline) {
        Ok(plan) => plan,
        Err(error) => {
            report.fail("主渲染计划", error.to_string());
            return;
        }
    };
    report.check(
        plan.total() == Rational::new(111, 10).expect("11.1s")
            && plan.frame_count(FrameRate::Fps30).ok() == Some(EXPECTED_FRAMES_30)
            && plan.frame_count(FrameRate::Fps60).ok() == Some(EXPECTED_FRAMES_60)
            && plan.sample_count() == EXPECTED_SAMPLES,
        "主渲染计划冻结计数",
        format!(
            "total={} frames30={:?} frames60={:?} samples={}",
            plan.total(),
            plan.frame_count(FrameRate::Fps30).ok(),
            plan.frame_count(FrameRate::Fps60).ok(),
            plan.sample_count()
        ),
    );

    // 10× 段首个 1024 帧输出块（输出样本 528000 起）会向源读取超过 10,000 帧。
    let session = match AssetSession::with_limit(Arc::clone(&fixture.assets), 2) {
        Ok(session) => session,
        Err(error) => {
            report.fail("10× 大窗会话", error.to_string());
            return;
        }
    };
    let mut probe = ProbeSource {
        inner: session,
        max_requested_frames: 0,
    };
    let mut block = Vec::new();
    match plan.render_audio_block(&mut probe, 528_000, &mut block) {
        Ok(frames) => {
            report.check(
                frames == 1024
                    && block.len() == frames * 2
                    && block.iter().all(|sample| sample.is_finite())
                    && probe.max_requested_frames > 10_000,
                "10× 1024 帧输出块源读取大窗",
                format!(
                    "返回 {frames} 帧，声明输入窗口 {} 帧（要求 >10000），输出样本 {}",
                    probe.max_requested_frames,
                    block.len()
                ),
            );
        }
        Err(error) => report.fail("10× 1024 帧输出块源读取大窗", error.to_string()),
    }

    // 切分/重排后仍保持原 SourceId，且撤销恢复。
    if let Err(error) = verify_timeline_edit_ids(report) {
        report.fail("时间轴切分/重排保持 SourceId", error);
    }
}

fn verify_timeline_edit_ids(report: &mut Report) -> Result<(), String> {
    let mut timeline = Timeline::new();
    let two_seconds = Rational::new(SOURCE_SECONDS as i128, 1).map_err(|e| e.to_string())?;
    let rate = Rational::new(SOURCE_FPS as i128, 1).map_err(|e| e.to_string())?;
    let src_in = Rational::new(TRIM_START_NUM, TRIM_START_DEN).map_err(|e| e.to_string())?;
    let src_out = Rational::new(TRIM_END_NUM, TRIM_END_DEN).map_err(|e| e.to_string())?;
    let mut ids = Vec::with_capacity(3);
    let mut segment_ids = Vec::with_capacity(3);
    for speed in [
        Rational::new(1, 10).map_err(|e| e.to_string())?,
        Rational::new(1, 1).map_err(|e| e.to_string())?,
        Rational::new(10, 1).map_err(|e| e.to_string())?,
    ] {
        let source = Source::cfr("clip.mp4", two_seconds.clone(), rate.clone())
            .map_err(|error| format!("编辑测试创建源失败：{error}"))?;
        ids.push(source.id());
        segment_ids.push(
            timeline
                .append(source, src_in.clone(), src_out.clone(), speed)
                .map_err(|error| format!("编辑测试拼接失败：{error}"))?,
        );
    }
    let c_segment_id = segment_ids[2];
    timeline
        .reorder_segment(c_segment_id, 1)
        .map_err(|error| format!("重排 C 片段失败：{error}"))?;
    let ids_after: Vec<SourceId> = timeline
        .segments()
        .iter()
        .map(|segment| segment.source.id())
        .collect();
    let expected_after = [ids[0], ids[2], ids[1]];
    if ids_after != expected_after {
        return Err(format!(
            "重排后 SourceId 顺序异常：期望 {:?} 实际 {:?}",
            expected_after, ids_after
        ));
    }
    timeline
        .select(c_segment_id)
        .map_err(|error| format!("选择 C 片段失败：{error}"))?;
    timeline.seek(Rational::new(21, 2).map_err(|e| e.to_string())?);
    let right_id = timeline
        .split()
        .map_err(|error| format!("切分 C 片段失败：{error}"))?;
    let split_ok = timeline.segments().len() == 4
        && timeline
            .segment(c_segment_id)
            .is_some_and(|segment| segment.source.id() == ids[2])
        && timeline
            .segment(right_id)
            .is_some_and(|segment| segment.source.id() == ids[2]);
    if !split_ok {
        return Err("切分后片段未沿用原 SourceId 或片段数异常".to_string());
    }
    if !timeline
        .undo()
        .map_err(|error| format!("撤销失败：{error}"))?
    {
        return Err("切分后撤销未生效".to_string());
    }
    let restored: Vec<SourceId> = timeline
        .segments()
        .iter()
        .map(|segment| segment.source.id())
        .collect();
    if restored != expected_after {
        return Err(format!(
            "撤销后 SourceId 顺序异常：期望 {:?} 实际 {:?}",
            expected_after, restored
        ));
    }
    report.pass(
        "时间轴切分/重排保持 SourceId",
        format!(
            "初始顺序 {:?}，重排为 {:?}，C 切分后两端沿用 C 的 SourceId，撤销恢复 3 段",
            ids, expected_after
        ),
    );
    Ok(())
}

fn run_case(run_dir: &Path, fixture: &MainFixture, spec: CaseSpec) -> Result<(), String> {
    let started = Instant::now();
    let report_path = run_dir.join("reports").join(format!("{}.txt", spec.id));
    let mut report = Report::new(format!("case {}", spec.id));
    let result = match catch_unwind(AssertUnwindSafe(|| {
        execute_case(&mut report, run_dir, fixture, spec)
    })) {
        Ok(result) => result,
        Err(payload) => {
            report.fail("用例 panic", panic_message(payload.as_ref()));
            Ok(())
        }
    };
    if let Err(error) = &result {
        report.fail("用例异常中止", error);
    }
    if let Err(error) = report.finish(&report_path) {
        return Err(format!("{}；{}", error, report.failures.join("; ")));
    }
    println!(
        "用例 {} 结束，耗时 {:.2?}，失败项 {}",
        spec.id,
        started.elapsed(),
        report.failures.len()
    );
    if report.failures.is_empty() && result.is_ok() {
        Ok(())
    } else {
        Err(report.failures.join("; "))
    }
}

fn execute_case(
    report: &mut Report,
    run_dir: &Path,
    fixture: &MainFixture,
    spec: CaseSpec,
) -> Result<(), String> {
    report.info(format!(
        "case={} format={:?} fps={} expected_frames={} expected_samples={} expected_duration_us={}",
        spec.id,
        spec.format,
        spec.fps.fps(),
        spec.expected_frames,
        EXPECTED_SAMPLES,
        EXPECTED_DURATION_US
    ));
    let canvas = Canvas::export(SOURCE_WIDTH, SOURCE_HEIGHT).map_err(|e| e.to_string())?;
    let settings = ExportSettings {
        format: spec.format,
        fps: spec.fps,
        canvas,
    };
    let output = run_dir
        .join("outputs")
        .join(format!("qc_{}.{}", spec.id, spec.ext()));
    if output.exists() {
        return Err(format!("输出路径已存在：{}", output.display()));
    }
    let request = ExportRequest::new(
        &fixture.timeline,
        Arc::clone(&fixture.assets),
        output.clone(),
        settings,
    )
    .map_err(|error| {
        let detail = format!("{error:?}\n{error}");
        let _ = write_new_file(
            &run_dir
                .join("reports")
                .join(format!("{}_error.txt", spec.id)),
            detail.as_bytes(),
        );
        format!("创建导出请求失败：{error}")
    })?.with_test_audio();
    report.info(format!(
        "导出请求：output={} canvas={}x{} format={:?} fps={}（不传可信 priming）",
        output.display(),
        canvas.width,
        canvas.height,
        spec.format,
        spec.fps.fps()
    ));
    let progress = Arc::new(Mutex::new(ProgressSummary::default()));
    let progress_callback = Arc::clone(&progress);
    let handle = start_export(
        request,
        CancelToken::new(),
        move |update: ExportProgress| {
            if let Ok(mut state) = progress_callback.lock() {
                if state.stages.last().copied() != Some(update.stage) {
                    state.stages.push(update.stage);
                }
                state.last_video_done = update.video_frames_done;
                state.last_audio_done = update.audio_samples_done;
                state.video_total = update.video_frames_total;
                state.audio_total = update.audio_samples_total;
            }
        },
    )
    .map_err(|error| {
        let detail = format!("{error:?}\n{error}");
        let _ = write_new_file(
            &run_dir
                .join("reports")
                .join(format!("{}_error.txt", spec.id)),
            detail.as_bytes(),
        );
        format!("启动导出失败：{error}")
    })?;
    let export_result = handle.join();
    if let Ok(state) = progress.lock() {
        report.info(format!(
            "导出进度：stages={:?} video_done={} video_total={} audio_done={} audio_total={}",
            state.stages,
            state.last_video_done,
            state.video_total,
            state.last_audio_done,
            state.audio_total
        ));
        let stages_ok = state.stages.first() == Some(&ExportStage::Preparing)
            && state.stages.last() == Some(&ExportStage::Done)
            && state.video_total == spec.expected_frames
            && state.audio_total == EXPECTED_SAMPLES;
        report.check(
            stages_ok,
            "导出进度阶段与总量",
            format!("stages={:?}", state.stages),
        );
    }

    let mut export_report: Option<ExportReport> = None;
    match export_result {
        Ok(report_ok) => {
            report.pass(
                "正式导出完成",
                format!(
                    "path={} bytes={} video_frames={} audio_valid={} audio_submitted={} video_duration_100ns={} audio_duration_100ns={} mov={}",
                    report_ok.path.display(),
                    report_ok.file_bytes,
                    report_ok.video_frames,
                    report_ok.audio_valid_samples,
                    report_ok.audio_submitted_samples,
                    report_ok.video_duration_100ns,
                    report_ok.audio_duration_100ns,
                    report_ok.mov.is_some()
                ),
            );
            let meta = fs::metadata(&output).map_err(|error| {
                format!("导出报告路径读取失败「{}」：{error}", output.display())
            })?;
            report.check(
                report_ok.path == output
                    && meta.is_file()
                    && meta.len() > 0
                    && meta.len() == report_ok.file_bytes,
                "导出发布无覆盖与文件大小",
                format!(
                    "path={} metadata_len={} report_bytes={}",
                    report_ok.path.display(),
                    meta.len(),
                    report_ok.file_bytes
                ),
            );
            report.check(
                report_ok.format == spec.format
                    && report_ok.fps == spec.fps
                    && report_ok.video_frames == spec.expected_frames
                    && report_ok.audio_valid_samples == EXPECTED_SAMPLES
                    && report_ok.audio_submitted_samples == EXPECTED_SAMPLES
                    && report_ok.video_duration_100ns == EXPECTED_DURATION_100NS
                    && report_ok.audio_duration_100ns == EXPECTED_DURATION_100NS
                    && report_ok.mov.is_some() == (spec.format == ExportFormat::Mov),
                "导出报告精确计数与时序",
                format!(
                    "frames={} samples={}/{} video_dur_100ns={} audio_dur_100ns={}",
                    report_ok.video_frames,
                    report_ok.audio_valid_samples,
                    report_ok.audio_submitted_samples,
                    report_ok.video_duration_100ns,
                    report_ok.audio_duration_100ns
                ),
            );
            export_report = Some(report_ok);
        }
        Err(error) => {
            let detail = format!("{error:?}\n{error}");
            if let Err(write_error) = write_new_file(
                &run_dir
                    .join("reports")
                    .join(format!("{}_error.txt", spec.id)),
                detail.as_bytes(),
            ) {
                report.fail("导出错误诊断保存", write_error);
            }
            report.fail("正式导出", format!("{}（诊断已保存）", error));
            if matches!(error, ExportError::MissingTrustedAudioTiming(_)) {
                report.info("缺可信 priming 真实报错：拒绝猜测 1024/2112 等固定延迟，已保留诊断。");
            }
            report.check(
                !output.exists(),
                "失败后未发布目标文件",
                format!("{} 不存在", output.display()),
            );
            let mut scan_failure = None;
            let mut leftovers = Vec::new();
            match fs::read_dir(run_dir.join("outputs")) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => {
                                if let Some(name) = entry.file_name().to_str() {
                                    if name.starts_with(".keymint-quickclip") {
                                        leftovers.push(name.to_string());
                                    }
                                }
                            }
                            Err(scan_error) => {
                                scan_failure = Some(scan_error.to_string());
                                break;
                            }
                        }
                    }
                }
                Err(scan_error) => scan_failure = Some(scan_error.to_string()),
            }
            match scan_failure {
                Some(error) => report.fail("失败后临时文件扫描", error),
                None => report.check(
                    leftovers.is_empty(),
                    "失败后临时文件清理",
                    format!("遗留临时文件 {:?}", leftovers),
                ),
            }
        }
    }

    if spec.format == ExportFormat::Mov {
        verify_missing_priming(report, run_dir, &fixture.source_a_path, spec.id);
    }
    if let Some(report_ok) = export_report.as_ref() {
        let fnv = fnv1a_file(&output)?;
        report.info(format!(
            "输出文件：{} bytes={} fnv1a64={fnv:016x}",
            output.display(),
            report_ok.file_bytes
        ));
        verify_readback(report, &output, spec);
        verify_container_structure(report, &output, spec, Some(report_ok));
    } else {
        report.info("导出未产生可回读文件，跳过 MF 回读与容器独立解析。");
    }
    Ok(())
}

fn verify_missing_priming(
    report: &mut Report,
    run_dir: &Path,
    source_a_path: &Path,
    case_id: &str,
) {
    let neg_dir = run_dir.join("negative");
    if let Err(error) = fs::create_dir_all(&neg_dir) {
        report.fail("缺可信 priming 负向素材目录", error.to_string());
        return;
    }
    let stripped = neg_dir.join(format!("{case_id}_no_elst_clip.mp4"));
    match strip_edts_to_free(source_a_path, &stripped) {
        Ok(changed) => report.info(format!(
            "缺可信 priming 负向素材：{}（edts->free 修改={changed}）",
            stripped.display()
        )),
        Err(error) => {
            report.fail("缺可信 priming 负向素材准备", error);
            return;
        }
    }
    let mut input = match File::open(&stripped) {
        Ok(file) => file,
        Err(error) => {
            report.fail("缺可信 priming 负向素材打开", error.to_string());
            return;
        }
    };
    let mut output = Cursor::new(Vec::new());
    match mov::remux_with_options(&mut input, &mut output, &RemuxOptions::default()) {
        Err(MovError::AudioTiming(message)) => {
            let diagnostic = format!("MovError::AudioTiming: {message}");
            report.pass("缺可信 priming 真实报错", &diagnostic);
            let path = run_dir
                .join("reports")
                .join(format!("{case_id}_priming_error.txt"));
            match write_new_file(&path, format!("{diagnostic}\n").as_bytes()) {
                Ok(()) => report.info(format!("缺可信 priming 诊断已保留：{}", path.display())),
                Err(error) => report.fail("缺可信 priming 诊断保存", error),
            }
            report.check(
                output.get_ref().is_empty(),
                "缺可信 priming 不产生 MOV 输出",
                format!("输出缓冲 {} 字节", output.get_ref().len()),
            );
        }
        Err(error) => report.fail(
            "缺可信 priming 真实报错",
            format!("期望 AudioTiming，实际 {error:?}：{error}"),
        ),
        Ok(_) => report.fail(
            "缺可信 priming 真实报错",
            "缺少 edts/elst 且未提供 AudioEditSpec 却重封装成功，疑似猜测 priming",
        ),
    }
}

fn verify_readback(report: &mut Report, path: &Path, spec: CaseSpec) {
    let mut reader = match MediaReader::open(path) {
        Ok(reader) => reader,
        Err(error) => {
            report.fail("MF 回读打开", format!("{error} ({error:?})"));
            return;
        }
    };
    let info = reader.probe();
    report.info(format!(
        "MF probe: duration_us={} total_samples_48k={} first_video_pts_us={:?} first_audio_pts_us={:?} av_offset_us={:?}",
        info.duration_us,
        info.total_samples_48k,
        info.first_video_pts_us,
        info.first_audio_pts_us,
        info.av_start_offset_us()
    ));
    report.info(format!(
        "MF probe video={:?} audio={:?}",
        info.video, info.audio
    ));
    let frame_us = f64::from(1_000_000) / f64::from(spec.fps.fps());
    let duration_tolerance_us = (frame_us + 5_000.0).ceil() as i64;
    let duration_error = info.duration_us as i64 - EXPECTED_DURATION_US as i64;
    report.check(
        duration_error.abs() <= duration_tolerance_us,
        "回读总时长 11.1s",
        format!(
            "duration_us={}（误差 {duration_error}us，容差 ±{duration_tolerance_us}us）",
            info.duration_us
        ),
    );
    report.check(
        info.total_samples_48k == EXPECTED_SAMPLES,
        "回读容器 48k 样本数 532800",
        format!("total_samples_48k={}", info.total_samples_48k),
    );
    report.check(
        info.has_video() && info.has_audio(),
        "回读音视频轨",
        format!("video={} audio={}", info.has_video(), info.has_audio()),
    );
    match info.video.as_ref() {
        Some(video) => {
            report.check(
                video.display_width == SOURCE_WIDTH
                    && video.display_height == SOURCE_HEIGHT
                    && video.rotation_degrees == 0,
                "回读视频尺寸/旋转",
                format!(
                    "{}x{} rotation={} codec={}",
                    video.display_width, video.display_height, video.rotation_degrees, video.codec
                ),
            );
            let fps_ratio = if video.frame_rate_den == 0 {
                0.0
            } else {
                f64::from(video.frame_rate_num) / f64::from(video.frame_rate_den)
            };
            report.info(format!(
                "回读标称帧率 {}/{} = {fps_ratio:.3}（输出目标 {}）",
                video.frame_rate_num,
                video.frame_rate_den,
                spec.fps.fps()
            ));
        }
        None => report.fail("回读视频信息", "缺少 VideoInfo"),
    }

    let video_events = verify_readback_video(report, &mut reader, spec, info.duration_us);
    let audio_alignment = verify_readback_audio(report, &mut reader, &info, spec);
    verify_event_alignment(report, spec, &video_events, audio_alignment.as_ref());

    let first_video_error = info.first_video_pts_us.unwrap_or(i64::MAX);
    report.check(
        first_video_error.abs() <= duration_tolerance_us,
        "回读视频首 PTS 误差",
        format!(
            "first_video_pts_us={:?}（误差 {first_video_error}us，容差 ±{duration_tolerance_us}us）",
            info.first_video_pts_us
        ),
    );
    match info.av_start_offset_us() {
        Some(offset) => report.check(
            offset.abs() <= duration_tolerance_us,
            "回读音画首帧偏差 ≤ 一输出帧",
            format!(
                "av_start_offset_us={offset}（一输出帧 {frame_us:.1}us，容差 ±{duration_tolerance_us}us）"
            ),
        ),
        None => report.fail("回读音画首帧偏差", "缺少首 PTS，无法计算音画偏差"),
    }
    match info.first_audio_pts_us {
        Some(value) => report.check(
            value.abs() <= duration_tolerance_us,
            "回读音频首 PTS 误差",
            format!("first_audio_pts_us={value}（容差 ±{duration_tolerance_us}us）"),
        ),
        None => report.fail("回读音频首 PTS 误差", "缺少音频首 PTS"),
    }
}

fn verify_event_alignment(
    report: &mut Report,
    spec: CaseSpec,
    video: &VideoEvents,
    audio: Option<&AudioAlignment>,
) {
    let fps = spec.fps.fps();
    let frame_us = 1_000_000.0 / f64::from(fps);
    report.info(format!(
        "事件对齐阈值：fps={fps}，一输出帧={frame_us:.2}us（容差与期望中心误差均按 ≤ 一输出帧判定）"
    ));
    for (name, center, expected) in [
        ("A", video.a_flash_center_us, EVENT_A_CENTER_US),
        ("C", video.c_flash_center_us, EVENT_C_CENTER_US),
        ("B", video.b_flash_center_us, EVENT_B_CENTER_US),
    ] {
        match center {
            Some(value) => report.check(
                (value - expected).abs() <= frame_us,
                &format!("闪白帧 {name} 中心误差 ≤ 一输出帧"),
                format!(
                    "实测中心 {value:.1}us，基准 {expected:.1}us，误差 {:.1}us，阈值 {frame_us:.1}us",
                    value - expected
                ),
            ),
            None => report.fail(
                &format!("闪白帧 {name} 中心误差 ≤ 一输出帧"),
                "未检测到该段白色帧",
            ),
        }
    }
    match audio {
        Some(alignment) => {
            for (name, center, expected) in [
                ("A", alignment.a_center_us, EVENT_A_CENTER_US),
                ("B", alignment.b_center_us, EVENT_B_CENTER_US),
            ] {
                report.check(
                    (center - expected).abs() <= frame_us,
                    &format!("蜂鸣 {name} 中心对基准误差 ≤ 一输出帧"),
                    format!(
                        "实测中心 {center:.1}us（lag={:+.1}us），基准 {expected:.1}us，误差 {:.1}us，阈值 {frame_us:.1}us",
                        if name == "A" { alignment.a_lag_us } else { alignment.b_lag_us },
                        center - expected
                    ),
                );
            }
            match (video.a_flash_center_us, alignment.a_center_us) {
                (Some(video_center), audio_center) => report.check(
                    (audio_center - video_center).abs() <= frame_us,
                    "A 段闪白与蜂鸣对齐 ≤ 一输出帧",
                    format!(
                        "闪白中心 {video_center:.1}us，蜂鸣中心 {audio_center:.1}us，差 {:+.1}us，阈值 {frame_us:.1}us",
                        audio_center - video_center
                    ),
                ),
                (None, _) => report.fail("A 段闪白与蜂鸣对齐 ≤ 一输出帧", "缺少闪白中心"),
            }
            match (video.b_flash_center_us, alignment.b_center_us) {
                (Some(video_center), audio_center) => report.check(
                    (audio_center - video_center).abs() <= frame_us,
                    "B 段闪白与蜂鸣对齐 ≤ 一输出帧",
                    format!(
                        "闪白中心 {video_center:.1}us，蜂鸣中心 {audio_center:.1}us，差 {:+.1}us，阈值 {frame_us:.1}us",
                        audio_center - video_center
                    ),
                ),
                (None, _) => report.fail("B 段闪白与蜂鸣对齐 ≤ 一输出帧", "缺少闪白中心"),
            }
        }
        None => report.fail("蜂鸣与闪白对齐", "缺少独立 PCM 对齐结果"),
    }
    report.info(format!(
        "对齐报告：fps={} 阈值={frame_us:.2}us A lag={:.1}us B lag={:.1}us A刷白={:?} C刷白={:?} B刷白={:?}",
        fps,
        audio.map_or(f64::NAN, |value| value.a_lag_us),
        audio.map_or(f64::NAN, |value| value.b_lag_us),
        video.a_flash_center_us,
        video.c_flash_center_us,
        video.b_flash_center_us
    ));
}

fn frame_mid_100ns(frame: u64, fps: u32) -> i64 {
    ((u128::from(frame) * 2 + 1) * 10_000_000 / (u128::from(fps) * 2)) as i64
}

fn expected_frame_pts_100ns(frame: u64, fps: u32) -> i64 {
    (u128::from(frame) * 10_000_000 / u128::from(fps)) as i64
}

fn color_expectations(rate: FrameRate) -> Vec<(u64, Swatch, &'static str)> {
    match rate {
        FrameRate::Fps30 => vec![
            (0, Swatch::Red, "A 起点红"),
            (89, Swatch::Red, "A 闪前红"),
            (90, Swatch::White, "A 闪白起点"),
            (150, Swatch::White, "A 事件 5s 白"),
            (209, Swatch::White, "A 闪白末帧"),
            (210, Swatch::Red, "A 闪后红"),
            (299, Swatch::Red, "A 末帧红"),
            (300, Swatch::Blue, "C 起点蓝"),
            (308, Swatch::Blue, "C 闪前蓝"),
            (309, Swatch::White, "C 闪白起点"),
            (315, Swatch::White, "C 事件 10.5s 白"),
            (320, Swatch::White, "C 闪白末帧"),
            (321, Swatch::Blue, "C 闪后蓝"),
            (329, Swatch::Blue, "C 末帧蓝"),
            (330, Swatch::Green, "B 起点绿"),
            (331, Swatch::White, "B 事件 11.05s 白 1"),
            (332, Swatch::White, "B 闪白 2"),
        ],
        FrameRate::Fps60 => vec![
            (0, Swatch::Red, "A 起点红"),
            (179, Swatch::Red, "A 闪前红"),
            (180, Swatch::White, "A 闪白起点"),
            (300, Swatch::White, "A 事件 5s 白"),
            (419, Swatch::White, "A 闪白末帧"),
            (420, Swatch::Red, "A 闪后红"),
            (599, Swatch::Red, "A 末帧红"),
            (600, Swatch::Blue, "C 起点蓝"),
            (617, Swatch::Blue, "C 闪前蓝"),
            (618, Swatch::White, "C 闪白起点"),
            (630, Swatch::White, "C 事件 10.5s 白"),
            (641, Swatch::White, "C 闪白末帧"),
            (642, Swatch::Blue, "C 闪后蓝"),
            (659, Swatch::Blue, "C 末帧蓝"),
            (660, Swatch::Green, "B 起点绿"),
            (661, Swatch::Green, "B 闪前绿"),
            (662, Swatch::White, "B 闪白 1"),
            (663, Swatch::White, "B 事件 11.05s 白"),
            (664, Swatch::White, "B 闪白末帧"),
            (665, Swatch::Green, "B 末帧绿"),
        ],
    }
}

fn verify_readback_video(
    report: &mut Report,
    reader: &mut MediaReader,
    spec: CaseSpec,
    duration_us: u64,
) -> VideoEvents {
    let fps = spec.fps.fps();
    let expectations = color_expectations(spec.fps);
    let mut wanted: std::collections::BTreeMap<u64, (&'static str, Swatch)> =
        std::collections::BTreeMap::new();
    for (frame, swatch, label) in expectations {
        wanted.insert(frame, (label, swatch));
    }
    let mut frame = BgraFrame::default();
    let mut read_frames = 0u64;
    let mut distinct_pts: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    let mut last_pts: Option<i64> = None;
    let mut max_pts_error = 0i64;
    let mut color_failures = Vec::new();
    let mut pts_failures = Vec::new();
    let a_end = 10 * u64::from(fps);
    let c_end = 11 * u64::from(fps);
    let mut white_sums = [0.0f64; 3];
    let mut white_counts = [0usize; 3];
    for index in 0..spec.expected_frames {
        let target = frame_mid_100ns(index, fps);
        match reader.frame_at_100ns(target, &mut frame) {
            Ok(timing) => {
                read_frames += 1;
                let pts = timing.pts_100ns;
                let expected_pts = expected_frame_pts_100ns(index, fps);
                let error = (pts - expected_pts).abs();
                max_pts_error = max_pts_error.max(error);
                if error > 20_000 {
                    pts_failures.push(format!(
                        "帧 {index} PTS={pts} 期望≈{expected_pts} 误差={error}ticks"
                    ));
                }
                if let Some(previous) = last_pts {
                    if pts <= previous {
                        pts_failures.push(format!(
                            "帧 {index} PTS 未严格递增：上一 {previous} 当前 {pts}"
                        ));
                    }
                }
                last_pts = Some(pts);
                distinct_pts.insert(pts);
                let swatch = classify_swatch(&frame);
                if matches!(swatch, Ok(Swatch::White)) {
                    let segment = if index < a_end {
                        0
                    } else if index < c_end {
                        1
                    } else {
                        2
                    };
                    white_sums[segment] += pts as f64 / 10.0;
                    white_counts[segment] += 1;
                }
                if let Some((label, expected)) = wanted.get(&index) {
                    match swatch {
                        Ok(got) if got == *expected => {}
                        Ok(got) => color_failures.push(format!(
                            "帧 {index}（{label}）期望 {expected:?} 实际 {got:?}"
                        )),
                        Err(error) => color_failures.push(format!("帧 {index}（{label}）{error}")),
                    }
                }
            }
            Err(error) => {
                pts_failures.push(format!(
                    "帧 {index} 读取失败（target={target}ticks）：{error} ({error:?})"
                ));
                break;
            }
        }
    }
    report.check(
        read_frames == spec.expected_frames && distinct_pts.len() as u64 == spec.expected_frames,
        "回读视频帧数 333/666",
        format!(
            "读取帧 {read_frames}，不同 PTS {}（目标 {}）",
            distinct_pts.len(),
            spec.expected_frames
        ),
    );
    report.check(
        pts_failures.is_empty() && max_pts_error <= 20_000,
        "回读视频 PTS 单调与误差",
        if pts_failures.is_empty() {
            format!(
                "{} 帧 PTS 严格递增，最大误差 {max_pts_error} ticks（2ms 容差）",
                read_frames
            )
        } else {
            pts_failures
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        },
    );
    match reader.frame_at(duration_us as i64, &mut frame) {
        Err(MediaError::Eof) => report.pass("回读视频 EOF", "11.1s 端点返回 Eof"),
        other => report.fail(
            "回读视频 EOF",
            format!("duration_us={duration_us} 期望 Eof，实际 {:?}", other.err()),
        ),
    }
    report.check(
        color_failures.is_empty(),
        "回读闪白帧与色块切换",
        if color_failures.is_empty() {
            format!(
                "{} 个关键帧颜色与预期一致（A红/C蓝/B绿，事件闪白）",
                wanted.len()
            )
        } else {
            color_failures.join("; ")
        },
    );
    let mean = |sum: f64, count: usize| -> Option<f64> {
        if count == 0 {
            None
        } else {
            Some(sum / count as f64)
        }
    };
    let events = VideoEvents {
        a_flash_center_us: mean(white_sums[0], white_counts[0]),
        c_flash_center_us: mean(white_sums[1], white_counts[1]),
        b_flash_center_us: mean(white_sums[2], white_counts[2]),
    };
    report.info(format!(
        "闪白帧中心实测：A frames={} center={:?}，C frames={} center={:?}，B frames={} center={:?}",
        white_counts[0],
        events.a_flash_center_us,
        white_counts[1],
        events.c_flash_center_us,
        white_counts[2],
        events.b_flash_center_us
    ));
    events
}

fn verify_readback_audio(
    report: &mut Report,
    reader: &mut MediaReader,
    info: &MediaInfo,
    spec: CaseSpec,
) -> Option<AudioAlignment> {
    let total = info.total_samples_48k;
    // 使用原 reader 顺序流式读取全部 PCM 并计数，同时保留实际解码 PCM 供独立对齐核验。
    let mut cursor = 0u64;
    let mut counted = 0u64;
    let mut pcm_buf = Vec::new();
    let mut decoded = Vec::with_capacity(total as usize * 2);
    let mut stream_failure: Option<String> = None;
    while cursor < total {
        let want = (total - cursor).min(8192) as usize;
        match reader.pcm_at(cursor, want, &mut pcm_buf) {
            Ok(chunk) => {
                if chunk.start_sample != cursor
                    || chunk.frames == 0
                    || chunk.frames > want
                    || pcm_buf.len() != chunk.frames * 2
                    || pcm_buf.iter().any(|sample| !sample.is_finite())
                {
                    stream_failure = Some(format!(
                        "cursor={cursor} want={want} 返回 start={} frames={} len={} status={:?}",
                        chunk.start_sample,
                        chunk.frames,
                        pcm_buf.len(),
                        chunk.status
                    ));
                    break;
                }
                decoded.extend_from_slice(&pcm_buf);
                counted += chunk.frames as u64;
                cursor += chunk.frames as u64;
            }
            Err(error) => {
                stream_failure = Some(format!("cursor={cursor} 读取失败：{error} ({error:?})"));
                break;
            }
        }
    }
    report.check(
        stream_failure.is_none() && counted == EXPECTED_SAMPLES,
        "回读流式 PCM 样本数 532800",
        match &stream_failure {
            Some(error) => error.clone(),
            None => format!("按 8192 帧分块累计 {counted} 帧"),
        },
    );
    match reader.pcm_at(total, 1, &mut pcm_buf) {
        Ok(chunk) => report.check(
            chunk.status == PcmStatus::Eof && chunk.frames == 0,
            "回读 PCM EOF",
            format!(
                "sample={total} 返回 {:?} frames={}",
                chunk.status, chunk.frames
            ),
        ),
        Err(error) => report.fail("回读 PCM EOF", error.to_string()),
    }
    let tail_start = total.saturating_sub(10);
    let expected_tail_frames = (total - tail_start) as usize;
    match reader.pcm_at(tail_start, 100, &mut pcm_buf) {
        Ok(chunk) => report.check(
            chunk.status == PcmStatus::Eof && chunk.frames == expected_tail_frames,
            "回读 PCM 尾短读精确帧数",
            format!(
                "start={tail_start} 请求 100 期望 frames={expected_tail_frames} 实际 frames={} status={:?}",
                chunk.frames, chunk.status
            ),
        ),
        Err(error) => report.fail("回读 PCM 尾短读精确帧数", error.to_string()),
    }

    let fps = spec.fps.fps();
    let beep_a_hz = TONE_A_HZ * 0.1;
    let beep_b_hz = TONE_B_HZ * 10.0;
    match read_pcm_range(reader, 120_000, 240_000) {
        Ok(samples) => {
            let amp_a = tone_amplitude(&samples, 240_000, beep_a_hz);
            let amp_other = tone_amplitude(&samples, 240_000, beep_b_hz);
            report.check(
                amp_a >= 0.08 && amp_a > amp_other * 2.0,
                "回读 A 段蜂鸣 44Hz",
                format!("{beep_a_hz}Hz 幅度={amp_a:.4}，{beep_b_hz}Hz 幅度={amp_other:.4}"),
            );
        }
        Err(error) => report.fail("回读 A 段蜂鸣 44Hz", error),
    }
    match read_pcm_range(reader, 529_200, 2_400) {
        Ok(samples) => {
            let amp_b = tone_amplitude(&samples, 2_400, beep_b_hz);
            let amp_other = tone_amplitude(&samples, 2_400, beep_a_hz);
            report.check(
                amp_b >= 0.08 && amp_b > amp_other * 2.0,
                "回读 B 段蜂鸣 2200Hz",
                format!("{beep_b_hz}Hz 幅度={amp_b:.4}，{beep_a_hz}Hz 幅度={amp_other:.4}"),
            );
        }
        Err(error) => report.fail("回读 B 段蜂鸣 2200Hz", error),
    }
    match read_pcm_range(reader, 484_800, 38_400) {
        Ok(samples) => {
            let level = rms(&samples, 38_400);
            report.check(
                level <= 0.01,
                "回读 C 段接缝静音",
                format!("[10.1s,10.9s) RMS={level:.6}（容差 0.01）"),
            );
        }
        Err(error) => report.fail("回读 C 段接缝静音", error),
    }
    match read_pcm_range(reader, 470_400, 19_200) {
        Ok(samples) => {
            let level = rms(&samples, 19_200);
            report.check(
                level <= 0.01,
                "回读接缝 10s 附近静音",
                format!("[9.8s,10.2s) RMS={level:.6}（容差 0.01）"),
            );
        }
        Err(error) => report.fail("回读接缝 10s 附近静音", error),
    }
    let frame_us = f64::from(1_000_000) / f64::from(fps);
    report.info(format!(
        "音画参考：A 段 0.1x 44Hz 蜂鸣位于 2.5s..7.5s；C 段 1x 仅闪白；B 段 10x 2200Hz 蜂鸣位于 11.025s..11.075s（一输出帧 {frame_us:.2}us）"
    ));
    if stream_failure.is_none()
        && counted == EXPECTED_SAMPLES
        && decoded.len() == EXPECTED_SAMPLES as usize * 2
    {
        match evaluate_audio_alignment(&decoded, total as usize, fps) {
            Ok(alignment) => {
                report.pass(
                    "独立 PCM 有效首尾与蜂鸣对齐 ≤ 一输出帧",
                    format!(
                        "A lag={:+.1}us center={:.1}us amp={:.4}；B lag={:+.1}us center={:.1}us amp={:.4}；C RMS={:.6} 接缝 RMS={:.6} 头 RMS={:.6} 尾 RMS={:.6}",
                        alignment.a_lag_us,
                        alignment.a_center_us,
                        alignment.a_amp,
                        alignment.b_lag_us,
                        alignment.b_center_us,
                        alignment.b_amp,
                        alignment.c_rms,
                        alignment.seam_rms,
                        alignment.head_rms,
                        alignment.tail_rms
                    ),
                );
                Some(alignment)
            }
            Err(error) => {
                report.fail("独立 PCM 有效首尾与蜂鸣对齐 ≤ 一输出帧", error);
                None
            }
        }
    } else {
        report.fail(
            "独立 PCM 有效首尾与蜂鸣对齐 ≤ 一输出帧",
            format!(
                "实际解码 PCM 不足：counted={counted} decoded_samples={} stream_failure={:?}",
                decoded.len(),
                stream_failure
            ),
        );
        None
    }
}

fn read_pcm_range(reader: &mut MediaReader, start: u64, frames: usize) -> Result<Vec<f32>, String> {
    if frames > MAX_PCM_READ_FRAMES {
        return Err(format!("请求 {frames} 帧超过上限 {MAX_PCM_READ_FRAMES}"));
    }
    let mut out = Vec::new();
    let chunk = reader
        .pcm_at(start, frames, &mut out)
        .map_err(|error| format!("读取 PCM [{start}+{frames}) 失败：{error}"))?;
    if chunk.start_sample != start || chunk.frames != frames || out.len() != frames * 2 {
        return Err(format!(
            "PCM 区间返回异常：start={} frames={} len={} status={:?}",
            chunk.start_sample,
            chunk.frames,
            out.len(),
            chunk.status
        ));
    }
    if out.iter().any(|sample| !sample.is_finite()) {
        return Err("PCM 区间含非有限样本".to_string());
    }
    Ok(out)
}

fn verify_container_structure(
    report: &mut Report,
    path: &Path,
    spec: CaseSpec,
    export_report: Option<&ExportReport>,
) {
    let expect_mov = spec.format == ExportFormat::Mov;
    let inspection = match inspect_container(path) {
        Ok(inspection) => inspection,
        Err(error) => {
            report.fail("独立容器解析", error);
            return;
        }
    };
    report.info(format!(
        "独立容器解析：brand={} top_boxes={:?} movie_timescale={} movie_duration={}",
        inspection.brand,
        inspection.top_boxes,
        inspection.movie_timescale,
        inspection.movie_duration
    ));
    if expect_mov {
        report.check(
            inspection.brand == "qt  ",
            "MOV ftyp 品牌 qt  ",
            format!("brand={:?}", inspection.brand),
        );
        let expected_order = ["ftyp", "moov", "mdat"];
        report.check(
            inspection.top_boxes.len() >= 3
                && inspection.top_boxes[..3]
                    .iter()
                    .map(String::as_str)
                    .eq(expected_order),
            "MOV 快速起播顶层布局",
            format!("top_boxes={:?}", inspection.top_boxes),
        );
    } else {
        report.check(
            inspection.brand != "qt  ",
            "MP4 ftyp 非伪 MOV 品牌",
            format!("brand={:?}", inspection.brand),
        );
    }
    report.check(
        inspection.tracks.len() == 2
            && inspection
                .tracks
                .iter()
                .any(|track| track.kind == TrackKind::Video)
            && inspection
                .tracks
                .iter()
                .any(|track| track.kind == TrackKind::Audio),
        "独立解析音视频双轨",
        format!("tracks={}", inspection.tracks.len()),
    );
    for track in &inspection.tracks {
        report.info(format!(
            "独立轨 {:?}: timescale={} mdhd_duration={} stts_duration={} samples={} stts_entries={} ctts_entries={:?} keyframes={:?} max_keyframe_gap_us={:?} dts_monotonic={} pts_monotonic={} pts_unique={} pts_min={} pts_max={} delta=[{},{}] edits={:?}",
            track.kind,
            track.timescale,
            track.mdhd_duration,
            track.stts_duration,
            track.sample_count,
            track.stts_entries,
            track.ctts_entries,
            track.keyframe_count,
            track.max_keyframe_gap_us,
            track.dts_monotonic,
            track.pts_monotonic,
            track.pts_unique,
            track.pts_min,
            track.pts_max,
            track.delta_min,
            track.delta_max,
            track.edits
        ));
        report.check(
            track.dts_monotonic && track.pts_unique == track.sample_count as usize,
            &format!("独立轨 {:?} DTS/PTS", track.kind),
            format!(
                "dts_monotonic={} pts_monotonic={} unique={}/{}",
                track.dts_monotonic, track.pts_monotonic, track.pts_unique, track.sample_count
            ),
        );
    }
    let video = inspection
        .tracks
        .iter()
        .find(|track| track.kind == TrackKind::Video);
    match video {
        Some(track) => {
            report.check(
                u64::from(track.sample_count) == spec.expected_frames,
                "独立解析视频样本数 333/666",
                format!(
                    "video samples={}（目标 {}）",
                    track.sample_count, spec.expected_frames
                ),
            );
            let elapsed_us = if track.timescale == 0 {
                None
            } else {
                Some(
                    (u128::from(track.stts_duration) * 1_000_000 / u128::from(track.timescale))
                        as u64,
                )
            };
            match elapsed_us {
                Some(elapsed) => {
                    let error = elapsed as i64 - EXPECTED_DURATION_US as i64;
                    report.check(
                        error.abs() <= 50_000,
                        "独立解析视频时长 11.1s",
                        format!("stts 时长 {elapsed}us（误差 {error}us，容差 ±50000us）"),
                    );
                }
                None => report.fail("独立解析视频时长 11.1s", "video timescale 为 0"),
            }
        }
        None => report.fail("独立解析视频样本数 333/666", "缺少 video 轨"),
    }
    let audio = inspection
        .tracks
        .iter()
        .find(|track| track.kind == TrackKind::Audio);
    match audio {
        Some(track) => {
            verify_audio_track_table(
                report,
                track,
                inspection.movie_timescale,
                expect_mov,
                export_report,
            );
        }
        None => report.fail("独立解析音频轨", "缺少 audio 轨"),
    }
}

fn verify_audio_track_table(
    report: &mut Report,
    track: &TrackInspection,
    movie_timescale: u32,
    expect_mov: bool,
    export_report: Option<&ExportReport>,
) {
    let container = if expect_mov { "MOV" } else { "MP4" };
    report.check(
        track.timescale == SAMPLE_RATE && track.ctts_entries.is_none(),
        &format!("{container} 音频时基 48k 且无 ctts"),
        format!(
            "timescale={} mdhd_duration={} stts_duration={} ctts={:?}",
            track.timescale, track.mdhd_duration, track.stts_duration, track.ctts_entries
        ),
    );
    report.check(
        track.mdhd_duration == track.stts_duration,
        &format!("{container} 音频 mdhd 与 stts 总时长一致"),
        format!(
            "mdhd_duration={} stts_duration={}",
            track.mdhd_duration, track.stts_duration
        ),
    );
    if track.timescale != SAMPLE_RATE || movie_timescale == 0 {
        report.fail(
            &format!("{container} 独立音频有效区间 532800"),
            format!(
                "时基异常：audio_timescale={} movie_timescale={movie_timescale}",
                track.timescale
            ),
        );
        return;
    }
    let raw_pcm_frames = track.stts_duration;
    let aac_packets = track.sample_count;
    report.info(format!(
        "{container} 独立音轨样本表：raw_decoded_frames={raw_pcm_frames} aac_packets={aac_packets} stts_delta=[{},{}] edits={:?}",
        track.delta_min, track.delta_max, track.edits
    ));
    if track.ctts_entries.is_some() {
        report.fail(
            &format!("{container} 音频无 ctts"),
            format!("ctts_entries={:?}", track.ctts_entries),
        );
    }
    let media_edits: Vec<&EditEntry> = track
        .edits
        .iter()
        .filter(|edit| edit.media_time >= 0)
        .collect();
    let empty_edits: Vec<&EditEntry> = track
        .edits
        .iter()
        .filter(|edit| edit.media_time < 0)
        .collect();
    if media_edits.len() != 1 {
        let conclusion = if media_edits.is_empty() {
            format!(
                "{container} 无可信 edts/elst 结论：无媒体编辑（edits={:?}），原始解码 {raw_pcm_frames} 帧/{aac_packets} 包不能独立证明有效 PCM 首尾恰为 532800；测试不猜测 priming 或尾填充。",
                track.edits
            )
        } else {
            format!(
                "{container} 编辑列表异常：媒体编辑 {} 条（edits={:?}），无法独立证明有效区间",
                media_edits.len(),
                track.edits
            )
        };
        report.fail(&format!("{container} 独立音频有效区间 532800"), conclusion);
        return;
    }
    let edit = *media_edits[0];
    let presented_exact = u128::from(edit.segment_duration) * u128::from(SAMPLE_RATE)
        == u128::from(EXPECTED_SAMPLES) * u128::from(movie_timescale);
    if expect_mov {
        report.check(
            track.edits.len() == 1 && presented_exact,
            "MOV 音频 elst 有效帧 532800",
            format!(
                "entries={} segment_duration={} movie_timescale={} media_time={}",
                track.edits.len(),
                edit.segment_duration,
                movie_timescale,
                edit.media_time
            ),
        );
    } else {
        report.check(
            presented_exact && empty_edits.is_empty(),
            "MP4 可信编辑有效帧 532800",
            format!(
                "media_edits=1 empty_edits={} segment_duration={} movie_timescale={} media_time={}",
                empty_edits.len(),
                edit.segment_duration,
                movie_timescale,
                edit.media_time
            ),
        );
    }
    let priming = edit.media_time as u64;
    let has_room = raw_pcm_frames >= priming + EXPECTED_SAMPLES;
    let tail_padding = raw_pcm_frames.saturating_sub(priming + EXPECTED_SAMPLES);
    report.check(
        has_room && tail_padding <= 4096,
        &format!("{container} 独立 AAC priming 与尾填充"),
        format!(
            "priming_frames={priming} raw_frames={raw_pcm_frames} valid={EXPECTED_SAMPLES} tail_padding={tail_padding} 验证 raw=priming+valid+tail={}（尾填充上限 4096 帧）",
            priming + EXPECTED_SAMPLES + tail_padding
        ),
    );
    report.info(format!(
        "{container} 有可信 edts/elst 结论：有效 PCM 区间 [{priming}, {}) 共 {EXPECTED_SAMPLES} 帧，原始媒体时长 {raw_pcm_frames} 帧，尾填充 {tail_padding} 帧。",
        priming + EXPECTED_SAMPLES
    ));
    if expect_mov {
        if let Some(export_report) = export_report {
            if let Some(mov) = export_report.mov.as_ref() {
                let audio_report = mov.tracks.iter().find(|item| item.kind == TrackKind::Audio);
                let report_ok = audio_report.is_some_and(|item| {
                    u64::from(item.sample_count) == u64::from(track.sample_count)
                        && item.media_duration == track.stts_duration
                        && item.presentation_duration_movie == edit.segment_duration
                        && item.edit_start_media_ticks == Some(priming)
                        && item
                            .audio_tail_padding_frames
                            .is_none_or(|value| value == tail_padding)
                });
                report.check(
                    report_ok,
                    "MOV 独立解析与 RemuxReport 交叉一致",
                    format!(
                        "report_timescale={} report_duration={} report_audio={:?}",
                        mov.movie_timescale, mov.movie_duration, audio_report
                    ),
                );
            }
        }
    }
}

fn classify_swatch(frame: &BgraFrame) -> Result<Swatch, String> {
    if frame.width < 8
        || frame.height < 8
        || frame.stride != frame.width * 4
        || frame.bgra.len() < (frame.width * frame.height * 4) as usize
    {
        return Err(format!(
            "帧缓冲非法：{}x{} stride={} len={}",
            frame.width,
            frame.height,
            frame.stride,
            frame.bgra.len()
        ));
    }
    let x0 = frame.width / 4;
    let x1 = frame.width * 3 / 4;
    let y0 = frame.height / 4;
    let y1 = frame.height * 3 / 4;
    let mut sum_b = 0u64;
    let mut sum_g = 0u64;
    let mut sum_r = 0u64;
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let offset = ((y * frame.stride + x * 4) as usize).min(frame.bgra.len() - 4);
            sum_b += u64::from(frame.bgra[offset]);
            sum_g += u64::from(frame.bgra[offset + 1]);
            sum_r += u64::from(frame.bgra[offset + 2]);
            count += 1;
        }
    }
    if count == 0 {
        return Err("帧中心采样为空".to_string());
    }
    let b = sum_b / count;
    let g = sum_g / count;
    let r = sum_r / count;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    Ok(if min >= 140 && max - min <= 60 {
        Swatch::White
    } else if r >= 110 && r >= g + 50 && r >= b + 50 {
        Swatch::Red
    } else if g >= 100 && g >= r + 50 && g >= b + 50 {
        Swatch::Green
    } else if b >= 110 && b >= r + 50 && b >= g + 50 {
        Swatch::Blue
    } else {
        Swatch::Other
    })
}

fn rms(samples: &[f32], frames: usize) -> f64 {
    if frames == 0 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for index in 0..frames.min(samples.len() / 2) {
        let left = f64::from(samples[index * 2]);
        let right = f64::from(samples[index * 2 + 1]);
        sum += (left * left + right * right) * 0.5;
    }
    (sum / frames as f64).sqrt()
}

fn tone_amplitude(samples: &[f32], frames: usize, freq: f64) -> f64 {
    if frames == 0 || freq <= 0.0 {
        return 0.0;
    }
    let available = frames.min(samples.len() / 2);
    if available == 0 {
        return 0.0;
    }
    let mut real = 0.0f64;
    let mut imag = 0.0f64;
    let omega = std::f64::consts::TAU * freq / f64::from(SAMPLE_RATE);
    for index in 0..available {
        let sample = 0.5 * (f64::from(samples[index * 2]) + f64::from(samples[index * 2 + 1]));
        let phase = omega * index as f64;
        real += sample * phase.cos();
        imag -= sample * phase.sin();
    }
    2.0 * (real * real + imag * imag).sqrt() / available as f64
}

fn matched_tone_lag_us(
    samples: &[f32],
    frames: usize,
    template_start: u64,
    template_end: u64,
    freq_hz: f64,
) -> Result<f64, String> {
    if frames == 0 || samples.len() < frames * 2 {
        return Err("PCM 缓冲区长度不足".to_string());
    }
    if template_start >= template_end
        || template_end > frames as u64
        || freq_hz <= 0.0
        || !freq_hz.is_finite()
    {
        return Err(format!(
            "匹配滤波参数非法：frames={frames} template=[{template_start},{template_end}) freq={freq_hz}"
        ));
    }
    let low = (template_start as i64 - ALIGN_MAX_LAG_SAMPLES).max(0) as usize;
    let high = (template_end as i64 + ALIGN_MAX_LAG_SAMPLES).min(frames as i64) as usize;
    if low >= high {
        return Err("匹配滤波窗口为空".to_string());
    }
    let omega = std::f64::consts::TAU * freq_hz / f64::from(SAMPLE_RATE);
    let mut prefix_re = Vec::with_capacity(high - low + 1);
    let mut prefix_im = Vec::with_capacity(high - low + 1);
    prefix_re.push(0.0f64);
    prefix_im.push(0.0f64);
    for index in low..high {
        let mono = 0.5 * (f64::from(samples[index * 2]) + f64::from(samples[index * 2 + 1]));
        let (sin, cos) = (omega * index as f64).sin_cos();
        let last_re = *prefix_re.last().expect("前缀非空");
        let last_im = *prefix_im.last().expect("前缀非空");
        prefix_re.push(last_re + mono * cos);
        prefix_im.push(last_im - mono * sin);
    }
    let mut best_lag = 0i64;
    let mut best_power = -1.0f64;
    for lag in -ALIGN_MAX_LAG_SAMPLES..=ALIGN_MAX_LAG_SAMPLES {
        let window_start = (template_start as i64 + lag).max(0);
        let window_end = (template_end as i64 + lag).min(frames as i64);
        if window_end <= window_start {
            continue;
        }
        let start_index = (window_start as usize - low) as usize;
        let end_index = (window_end as usize - low) as usize;
        let re = prefix_re[end_index] - prefix_re[start_index];
        let im = prefix_im[end_index] - prefix_im[start_index];
        let power = re * re + im * im;
        // 截断尾部的 40ms 偏移负例会让多个 lag 覆盖同一段剩余蜂鸣（功率完全相等）；
        // 仅在窗口被 PCM 边界截断且功率严格相等时取绝对值更大的 lag，
        // 避免把 40ms 截断误判为 25ms，同时不扰动未截断的基准对齐。
        let clipped =
            (template_start as i64 + lag) < 0 || (template_end as i64 + lag) > frames as i64;
        let equal_clip_tie = clipped && best_power >= 0.0 && power == best_power;
        if power > best_power || (equal_clip_tie && lag.abs() > best_lag.abs()) {
            best_power = power;
            best_lag = lag;
        }
    }
    if best_power <= 0.0 || !best_power.is_finite() {
        return Err(format!(
            "匹配滤波未获得有效能量：template=[{template_start},{template_end}) freq={freq_hz}Hz"
        ));
    }
    Ok(best_lag as f64 * 1_000_000.0 / f64::from(SAMPLE_RATE))
}

#[derive(Clone, Debug)]
struct AudioAlignment {
    a_lag_us: f64,
    b_lag_us: f64,
    a_center_us: f64,
    b_center_us: f64,
    a_amp: f64,
    b_amp: f64,
    c_rms: f64,
    seam_rms: f64,
    head_rms: f64,
    tail_rms: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct VideoEvents {
    a_flash_center_us: Option<f64>,
    c_flash_center_us: Option<f64>,
    b_flash_center_us: Option<f64>,
}

fn evaluate_audio_alignment(
    samples: &[f32],
    frames: usize,
    fps: u32,
) -> Result<AudioAlignment, String> {
    if frames != EXPECTED_SAMPLES as usize {
        return Err(format!(
            "有效 PCM 帧数 {frames} 不等于期望 {EXPECTED_SAMPLES}，拒绝按容器时长猜测"
        ));
    }
    if samples.len() < frames * 2 {
        return Err(format!(
            "PCM 样本数 {} 小于有效帧 {frames}×2",
            samples.len()
        ));
    }
    let data = &samples[..frames * 2];
    if data.iter().any(|sample| !sample.is_finite()) {
        return Err("PCM 含非有限样本".to_string());
    }
    let a_slice = &data[(A_BEEP_START_SAMPLE as usize * 2)..(A_BEEP_END_SAMPLE as usize * 2)];
    let b_slice = &data[(B_BEEP_START_SAMPLE as usize * 2)..(B_BEEP_END_SAMPLE as usize * 2)];
    let beep_a_hz = TONE_A_HZ * 0.1;
    let beep_b_hz = TONE_B_HZ * 10.0;
    let a_amp = tone_amplitude(a_slice, a_slice.len() / 2, beep_a_hz);
    let a_other_amp = tone_amplitude(a_slice, a_slice.len() / 2, beep_b_hz);
    let b_amp = tone_amplitude(b_slice, b_slice.len() / 2, beep_b_hz);
    let b_other_amp = tone_amplitude(b_slice, b_slice.len() / 2, beep_a_hz);
    if a_amp < ALIGN_AMPLITUDE_MIN || a_amp <= a_other_amp * 2.0 {
        return Err(format!(
            "A 段蜂鸣 {beep_a_hz}Hz 幅度不足或频率不符：own={a_amp:.4} other={a_other_amp:.4}（阈值 {ALIGN_AMPLITUDE_MIN}）"
        ));
    }
    if b_amp < ALIGN_AMPLITUDE_MIN || b_amp <= b_other_amp * 2.0 {
        return Err(format!(
            "B 段蜂鸣 {beep_b_hz}Hz 幅度不足或频率不符：own={b_amp:.4} other={b_other_amp:.4}（阈值 {ALIGN_AMPLITUDE_MIN}）"
        ));
    }
    let c_slice = &data[(484_800usize * 2)..(523_200usize * 2)];
    let seam_slice = &data[(470_400usize * 2)..(489_600usize * 2)];
    let head_slice = &data[..(115_200usize * 2)];
    let tail_slice = &data[(531_840usize * 2)..(532_800usize * 2)];
    let c_rms = rms(c_slice, c_slice.len() / 2);
    let seam_rms = rms(seam_slice, seam_slice.len() / 2);
    let head_rms = rms(head_slice, head_slice.len() / 2);
    let tail_rms = rms(tail_slice, tail_slice.len() / 2);
    if c_rms > SILENCE_RMS_MAX {
        return Err(format!(
            "C 段 [10.1s,10.9s) 非静音：RMS={c_rms:.6} > {SILENCE_RMS_MAX}"
        ));
    }
    if seam_rms > SILENCE_RMS_MAX {
        return Err(format!(
            "接缝 [9.8s,10.2s) 非静音：RMS={seam_rms:.6} > {SILENCE_RMS_MAX}"
        ));
    }
    let a_lag_us = matched_tone_lag_us(
        data,
        frames,
        A_BEEP_START_SAMPLE,
        A_BEEP_END_SAMPLE,
        beep_a_hz,
    )?;
    let b_lag_us = matched_tone_lag_us(
        data,
        frames,
        B_BEEP_START_SAMPLE,
        B_BEEP_END_SAMPLE,
        beep_b_hz,
    )?;
    let frame_us = 1_000_000.0 / f64::from(fps);
    if a_lag_us.abs() > frame_us {
        return Err(format!(
            "A 蜂鸣对齐偏差 {a_lag_us:.1}us 超过一输出帧 {frame_us:.1}us（fps={fps}，基准中心 {:.1}us）",
            EVENT_A_CENTER_US
        ));
    }
    if b_lag_us.abs() > frame_us {
        return Err(format!(
            "B 蜂鸣对齐偏差 {b_lag_us:.1}us 超过一输出帧 {frame_us:.1}us（fps={fps}，基准中心 {:.1}us）",
            EVENT_B_CENTER_US
        ));
    }
    if head_rms > SILENCE_RMS_MAX {
        return Err(format!(
            "有效 PCM 头部 [0,2.4s) 非静音：RMS={head_rms:.6} > {SILENCE_RMS_MAX}"
        ));
    }
    if tail_rms > 0.2 {
        return Err(format!(
            "有效 PCM 尾部 [11.08s,11.1s) 非静音：RMS={tail_rms:.6} > 0.2（疑似蜂鸣后移或尾填充异常）"
        ));
    }
    Ok(AudioAlignment {
        a_lag_us,
        b_lag_us,
        a_center_us: EVENT_A_CENTER_US + a_lag_us,
        b_center_us: EVENT_B_CENTER_US + b_lag_us,
        a_amp,
        b_amp,
        c_rms,
        seam_rms,
        head_rms,
        tail_rms,
    })
}

fn build_synthetic_pcm(shift_samples: i64) -> Vec<f32> {
    let mut pcm = vec![0.0f32; EXPECTED_SAMPLES as usize * 2];
    let mut write_tone = |start: u64, end: u64, freq_hz: f64| {
        for sample in start..end {
            let target = sample as i64 + shift_samples;
            if target < 0 || target >= EXPECTED_SAMPLES as i64 {
                continue;
            }
            let phase = std::f64::consts::TAU * freq_hz * (sample as f64) / f64::from(SAMPLE_RATE);
            let value = (phase.sin() * TONE_AMPLITUDE) as f32;
            let index = target as usize * 2;
            pcm[index] = value;
            pcm[index + 1] = value;
        }
    };
    write_tone(A_BEEP_START_SAMPLE, A_BEEP_END_SAMPLE, TONE_A_HZ * 0.1);
    write_tone(B_BEEP_START_SAMPLE, B_BEEP_END_SAMPLE, TONE_B_HZ * 10.0);
    pcm
}

fn run_alignment_self_tests(run_dir: &Path) -> Result<(), String> {
    let mut report = Report::new("alignment_self_tests");
    let base = build_synthetic_pcm(0);
    for fps in [30u32, 60] {
        match evaluate_audio_alignment(&base, EXPECTED_SAMPLES as usize, fps) {
            Ok(result) => report.check(
                result.a_lag_us.abs() <= 1.0 && result.b_lag_us.abs() <= 1.0,
                &format!("合成基准 PCM fps={fps}"),
                format!(
                    "A lag={:.1}us center={:.1}us B lag={:.1}us center={:.1}us",
                    result.a_lag_us, result.a_center_us, result.b_lag_us, result.b_center_us
                ),
            ),
            Err(error) => report.fail(&format!("合成基准 PCM fps={fps}"), error),
        }
    }
    let mut padded_tail = base.clone();
    padded_tail.extend(std::iter::repeat(0.0f32).take(1920 * 2));
    match evaluate_audio_alignment(&padded_tail, EXPECTED_SAMPLES as usize, 30) {
        Ok(_) => report.pass(
            "尾部补零不改变有效 PCM 对齐",
            "有效帧外追加 1920 帧零填充仍通过（严格按 532800 有效帧判定）",
        ),
        Err(error) => report.fail("尾部补零不改变有效 PCM 对齐", error),
    }
    let all_zero = vec![0.0f32; EXPECTED_SAMPLES as usize * 2];
    for fps in [30u32, 60] {
        match evaluate_audio_alignment(&all_zero, EXPECTED_SAMPLES as usize, fps) {
            Err(error) if error.contains("蜂鸣") => {
                report.pass(&format!("全零补零负例 fps={fps} 被拒绝"), error)
            }
            Err(error) => report.fail(
                &format!("全零补零负例 fps={fps} 被拒绝"),
                format!("错误原因不符：{error}"),
            ),
            Ok(result) => report.fail(
                &format!("全零补零负例 fps={fps} 被拒绝"),
                format!("全零 PCM 意外通过：{result:?}"),
            ),
        }
    }
    let shifted = build_synthetic_pcm(1920);
    for track in [
        (A_BEEP_START_SAMPLE, A_BEEP_END_SAMPLE, TONE_A_HZ * 0.1, "A"),
        (
            B_BEEP_START_SAMPLE,
            B_BEEP_END_SAMPLE,
            TONE_B_HZ * 10.0,
            "B",
        ),
    ] {
        match matched_tone_lag_us(
            &shifted,
            EXPECTED_SAMPLES as usize,
            track.0,
            track.1,
            track.2,
        ) {
            Ok(lag_us) if (lag_us - 40_000.0).abs() <= 1_000.0 => report.pass(
                &format!("偏移 40ms 负例 {} 实际测得延迟", track.3),
                format!("matched lag={lag_us:.1}us（约 40000us）"),
            ),
            Ok(lag_us) => report.fail(
                &format!("偏移 40ms 负例 {} 实际测得延迟", track.3),
                format!("期望约 40000us，实际 {lag_us:.1}us"),
            ),
            Err(error) => report.fail(&format!("偏移 40ms 负例 {} 实际测得延迟", track.3), error),
        }
    }
    for fps in [30u32, 60] {
        match evaluate_audio_alignment(&shifted, EXPECTED_SAMPLES as usize, fps) {
            Err(error) if error.contains("超过一输出帧") => {
                report.pass(&format!("偏移 40ms 负例 fps={fps} 被拒绝"), error)
            }
            Err(error) => report.fail(
                &format!("偏移 40ms 负例 fps={fps} 被拒绝"),
                format!("错误原因不符：{error}"),
            ),
            Ok(result) => report.fail(
                &format!("偏移 40ms 负例 fps={fps} 被拒绝"),
                format!("40ms 偏移意外通过：{result:?}"),
            ),
        }
    }
    let mut leading_zero_pad = vec![0.0f32; 1920 * 2];
    leading_zero_pad.extend_from_slice(&base[..(EXPECTED_SAMPLES as usize - 1920) * 2]);
    match evaluate_audio_alignment(&leading_zero_pad, EXPECTED_SAMPLES as usize, 60) {
        Err(error) if error.contains("超过一输出帧") => {
            report.pass("头部补零 40ms 负例 fps=60 被拒绝", error)
        }
        Err(error) => report.fail(
            "头部补零 40ms 负例 fps=60 被拒绝",
            format!("错误原因不符：{error}"),
        ),
        Ok(result) => report.fail(
            "头部补零 40ms 负例 fps=60 被拒绝",
            format!("头部补零意外通过：{result:?}"),
        ),
    }
    let path = run_dir.join("reports").join("alignment_self_tests.txt");
    report.finish(&path)?;
    if report.failures.is_empty() {
        Ok(())
    } else {
        Err(report.failures.join("; "))
    }
}

fn endpoint_100ns(units: u64, rate: u32) -> Result<i64, String> {
    if rate == 0 {
        return Err("时间戳换算速率为 0".to_string());
    }
    let ticks = u128::from(units)
        .checked_mul(10_000_000)
        .ok_or_else(|| "时间戳换算溢出".to_string())?
        / u128::from(rate);
    i64::try_from(ticks).map_err(|_| "时间戳超出 i64".to_string())
}

fn fnv1a_file(path: &Path) -> Result<u64, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("计算哈希读取「{}」失败：{error}", path.display()))?;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(hash)
}

fn write_all_case_failure_reports(run_dir: &Path, message: &str) {
    for case_id in ["mp4_30", "mp4_60", "mov_30", "mov_60"] {
        let mut report = Report::new(format!("case {case_id}"));
        report.fail("前置阶段", message);
        let _ = report.finish(&run_dir.join("reports").join(format!("{case_id}.txt")));
    }
    let summary = format!(
        "四组结果：mp4_30=FAIL mp4_60=FAIL mov_30=FAIL mov_60=FAIL\n可选用例：未执行\n前置阶段失败：{message}\n"
    );
    let _ = write_new_file(
        &run_dir.join("reports").join("summary.txt"),
        summary.as_bytes(),
    );
}

// ── 可选 QC_CASES：真实 VFR / 长 GOP 外部素材 ──────────────────────────────

struct OptionalCase {
    name: String,
    kind: Option<&'static str>,
    path: Option<PathBuf>,
}

fn optional_cases() -> Result<Vec<OptionalCase>, String> {
    let raw = match env_nonempty("QC_CASES") {
        Some(value) => value,
        None => return Ok(Vec::new()),
    };
    let mut cases = Vec::new();
    for token in raw
        .split([';', ','])
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "basic" => {}
            "all" => {
                push_keyword_case(&mut cases, "vfr", "QC_VFR_MEDIA");
                push_keyword_case(&mut cases, "longgop", "QC_LONGGOP_MEDIA");
            }
            "vfr" => push_keyword_case(&mut cases, "vfr", "QC_VFR_MEDIA"),
            "longgop" => push_keyword_case(&mut cases, "longgop", "QC_LONGGOP_MEDIA"),
            _ => {
                if let Some((name, path)) = token.split_once('=') {
                    let name = sanitize_name(name)
                        .ok_or_else(|| format!("QC_CASES 项「{token}」名称非法"))?;
                    let path = PathBuf::from(path.trim().trim_matches('"'));
                    let kind = if name == "vfr" {
                        Some("vfr")
                    } else if name == "longgop" {
                        Some("longgop")
                    } else {
                        None
                    };
                    cases.push(OptionalCase {
                        name,
                        kind,
                        path: Some(path),
                    });
                } else if Path::new(token).is_file() {
                    let name = Path::new(token)
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .and_then(sanitize_name)
                        .unwrap_or_else(|| "external".to_string());
                    let kind = if lower == "vfr" {
                        Some("vfr")
                    } else if lower == "longgop" {
                        Some("longgop")
                    } else {
                        None
                    };
                    cases.push(OptionalCase {
                        name,
                        kind,
                        path: Some(PathBuf::from(token)),
                    });
                } else {
                    return Err(format!(
                        "未知 QC_CASES 项「{token}」；支持 basic、all、vfr、longgop、名称=路径 或已有媒体路径"
                    ));
                }
            }
        }
    }
    Ok(cases)
}

fn push_keyword_case(cases: &mut Vec<OptionalCase>, name: &'static str, env_key: &str) {
    let path = env_nonempty(env_key).map(PathBuf::from);
    if !cases.iter().any(|case| case.name == name) {
        cases.push(OptionalCase {
            name: name.to_string(),
            kind: Some(name),
            path,
        });
    }
}

fn sanitize_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn run_optional_case(run_dir: &Path, case: &OptionalCase) -> Result<&'static str, String> {
    let report_path = run_dir
        .join("reports")
        .join(format!("optional_{}.txt", case.name));
    let mut report = Report::new(format!("optional case {}", case.name));
    let result = (|| -> Result<(), String> {
        let kind = case.kind.unwrap_or("external");
        report.info(format!(
            "可选用例 name={} kind={} path={:?}",
            case.name,
            kind,
            case.path.as_ref().map(|path| path.display().to_string())
        ));
        let Some(path) = case.path.as_ref() else {
            let env_key = if kind == "vfr" {
                "QC_VFR_MEDIA"
            } else if kind == "longgop" {
                "QC_LONGGOP_MEDIA"
            } else {
                "QC_CASES=名称=路径"
            };
            report.info(format!(
                "SKIP: 未提供真实 {} 外部素材（{env_key}），不伪造 VFR/长 GOP 文件。",
                kind
            ));
            report.mark_skipped();
            return Ok(());
        };
        if !path.is_file() {
            return Err(format!("外部素材不存在或不是普通文件：{}", path.display()));
        }
        let reader = MediaReader::open(path).map_err(|error| {
            let detail = format!("{error} ({error:?})");
            report.fail("可选素材打开", &detail);
            detail
        })?;
        let info = reader.probe();
        report.info(format!("可选素材 probe={info:?}"));
        if !info.has_video() {
            report.fail("可选素材视频轨", "缺少视频流");
            return Ok(());
        }
        verify_optional_media(&mut report, path, &info, kind);
        Ok(())
    })();
    if let Err(error) = &result {
        report.fail("可选用例异常中止", error);
    }
    report.finish(&report_path)?;
    if report.failures.is_empty() && result.is_ok() {
        Ok(if report.skipped { "SKIP" } else { "PASS" })
    } else {
        Err(report.failures.join("; "))
    }
}

fn verify_optional_media(report: &mut Report, path: &Path, info: &MediaInfo, kind: &str) {
    let times = target_times_us(info);
    let mut seq_reader = match MediaReader::open(path) {
        Ok(reader) => reader,
        Err(error) => {
            report.fail("可选素材顺解打开", error.to_string());
            return;
        }
    };
    let mut frame = BgraFrame::default();
    let mut sequential = Vec::with_capacity(times.len());
    let mut durations = std::collections::BTreeSet::new();
    let mut raw_pts = Vec::new();
    for &target_us in &times {
        match seq_reader.frame_at(target_us, &mut frame) {
            Ok(()) => {
                sequential.push((target_us, fingerprint(&frame)));
                raw_pts.push(frame.pts_us);
                if frame.duration_us > 0 {
                    durations.insert(frame.duration_us);
                }
            }
            Err(error) => {
                report.fail("可选素材顺解", format!("{target_us}us：{error}"));
                return;
            }
        }
    }
    report.pass(
        "可选素材顺解",
        format!("{} 个目标时刻读取成功，PTS={raw_pts:?}", times.len()),
    );
    if kind == "vfr" {
        report.check(
            durations.len() > 1,
            "VFR 帧时长变化",
            format!("采样帧时长集合={durations:?}（应为真实 VFR 素材）"),
        );
    }
    if kind == "longgop" {
        match inspect_container(path) {
            Ok(inspection) => match inspection
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Video)
            {
                Some(track) => {
                    let gap = track.max_keyframe_gap_us;
                    let partial_sync = track
                        .keyframe_count
                        .is_some_and(|count| count > 0 && count < track.sample_count);
                    report.check(
                        partial_sync && gap.is_some_and(|value| value >= 1_000_000),
                        "长 GOP 同步样本间距",
                        format!(
                            "max_keyframe_gap_us={gap:?} keyframes={:?} samples={}（要求非全关键帧且最大间距 >= 1000000us）",
                            track.keyframe_count, track.sample_count
                        ),
                    );
                }
                None => report.fail("长 GOP 同步样本间距", "容器缺少视频轨"),
            },
            Err(error) => report.fail(
                "长 GOP 同步样本间距",
                format!("无法用独立盒子解析核对关键帧表：{error}"),
            ),
        }
    }
    let mut order: Vec<usize> = (0..times.len()).collect();
    let mut lcg = 0x1234_5678_9abc_def0u64 ^ times.len() as u64;
    let mut next_rand = || {
        lcg ^= lcg << 13;
        lcg ^= lcg >> 7;
        lcg ^= lcg << 17;
        lcg
    };
    for index in (1..order.len()).rev() {
        let swap = (next_rand() as usize) % (index + 1);
        order.swap(index, swap);
    }
    let mut random_reader = match MediaReader::open(path) {
        Ok(reader) => reader,
        Err(error) => {
            report.fail("可选素材乱序打开", error.to_string());
            return;
        }
    };
    let mut mismatches = Vec::new();
    for index in order {
        let (target_us, expected) = sequential[index];
        if let Err(error) = random_reader.seek(target_us) {
            mismatches.push(format!("seek {target_us}us 失败：{error}"));
            continue;
        }
        match random_reader.frame_at(target_us, &mut frame) {
            Ok(()) => {
                let got = fingerprint(&frame);
                if got != expected {
                    mismatches.push(format!("{target_us}us 指纹不一致"));
                }
            }
            Err(error) => mismatches.push(format!("{target_us}us 乱序读取失败：{error}")),
        }
    }
    report.check(
        mismatches.is_empty(),
        &format!("可选素材 {kind} 乱序 seek 对照顺解"),
        if mismatches.is_empty() {
            format!("{} 个目标逐像素一致", times.len())
        } else {
            mismatches.join("; ")
        },
    );
    match random_reader.frame_at(info.duration_us as i64, &mut frame) {
        Err(MediaError::Eof) => report.pass("可选素材 EOF", "duration_us 处返回 Eof"),
        other => report.fail("可选素材 EOF", format!("期望 Eof，实际 {:?}", other.err())),
    }
    if let Some(first_pts) = info.first_video_pts_us {
        if first_pts > 0 {
            match random_reader.frame_at(first_pts - 1, &mut frame) {
                Err(MediaError::BeforeStart { .. }) => {
                    report.pass("可选素材首帧前", "返回 BeforeStart")
                }
                other => report.fail(
                    "可选素材首帧前",
                    format!("期望 BeforeStart，实际 {:?}", other.err()),
                ),
            }
        }
    }
    if info.has_audio() {
        let total = info.total_samples_48k;
        let start = (total / 4).max(1);
        let len = 8_000usize.min(total.saturating_sub(start) as usize);
        if len > 0 {
            let mut whole = Vec::new();
            let mut parts = Vec::new();
            match random_reader.pcm_at(start, len, &mut whole) {
                Ok(chunk) if chunk.frames == len && whole.len() == len * 2 => {
                    let mut cursor = start;
                    let mut chunk_ok = true;
                    for size in [511usize, 1024, 4096] {
                        let done = (cursor - start) as usize;
                        if done >= len {
                            break;
                        }
                        let want = size.min(len - done);
                        let mut part = Vec::new();
                        match random_reader.pcm_at(cursor, want, &mut part) {
                            Ok(chunk) if chunk.frames == want && part.len() == want * 2 => {
                                parts.extend_from_slice(&part);
                                cursor += want as u64;
                            }
                            _ => {
                                chunk_ok = false;
                                break;
                            }
                        }
                    }
                    if chunk_ok && cursor < start + len as u64 {
                        let done = (cursor - start) as usize;
                        let want = len - done;
                        let mut part = Vec::new();
                        match random_reader.pcm_at(cursor, want, &mut part) {
                            Ok(chunk) if chunk.frames == want && part.len() == want * 2 => {
                                parts.extend_from_slice(&part);
                            }
                            _ => chunk_ok = false,
                        }
                    }
                    report.check(
                        chunk_ok && parts == whole,
                        "可选素材 PCM 分块逐位一致",
                        format!("start={start} frames={len} 整窗 {} 样本", whole.len()),
                    );
                }
                Ok(chunk) => report.fail(
                    "可选素材 PCM 分块逐位一致",
                    format!("整窗返回 frames={} len={}", chunk.frames, whole.len()),
                ),
                Err(error) => report.fail("可选素材 PCM 分块逐位一致", error.to_string()),
            }
        }
    }
}

// ── 缺可信 priming 负向素材：把 trak 内 edts 盒原位改名为 free ──────────────

fn strip_edts_to_free(input: &Path, output: &Path) -> Result<bool, String> {
    if output.exists() {
        return Err(format!("负向素材路径已存在：{}", output.display()));
    }
    let mut bytes =
        fs::read(input).map_err(|error| format!("读取「{}」失败：{error}", input.display()))?;
    let mut changed = false;
    let mut offset = 0usize;
    while offset < bytes.len() {
        let (typ, header, size, payload_start, payload_end, next) =
            read_box_header(&bytes, offset, bytes.len())?;
        if &typ == b"moov" {
            patch_moov_edts(&mut bytes, payload_start, payload_end, &mut changed)?;
        }
        let _ = (header, size);
        offset = next;
    }
    write_new_file(output, &bytes)?;
    Ok(changed)
}

fn patch_moov_edts(
    bytes: &mut [u8],
    start: usize,
    end: usize,
    changed: &mut bool,
) -> Result<(), String> {
    let mut offset = start;
    while offset < end {
        let (typ, _header, _size, payload_start, payload_end, next) =
            read_box_header(bytes, offset, end)?;
        if &typ == b"trak" {
            let mut child = payload_start;
            while child < payload_end {
                let (child_typ, _h, _s, _ps, _pe, child_next) =
                    read_box_header(bytes, child, payload_end)?;
                if &child_typ == b"edts" {
                    bytes[child + 4..child + 8].copy_from_slice(b"free");
                    *changed = true;
                }
                child = child_next;
            }
        }
        offset = next;
    }
    Ok(())
}

fn read_box_header(
    bytes: &[u8],
    offset: usize,
    end: usize,
) -> Result<([u8; 4], usize, u64, usize, usize, usize), String> {
    if end.saturating_sub(offset) < 8 {
        return Err(format!("box 头越界：offset={offset} end={end}"));
    }
    let size32 = u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("4 bytes"));
    let mut typ = [0u8; 4];
    typ.copy_from_slice(&bytes[offset + 4..offset + 8]);
    let (header, size) = match size32 {
        0 => (8usize, (end - offset) as u64),
        1 => {
            if end.saturating_sub(offset) < 16 {
                return Err(format!("64 位 box 头越界：offset={offset} end={end}"));
            }
            let large =
                u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().expect("8 bytes"));
            (16usize, large)
        }
        value => (8usize, u64::from(value)),
    };
    if size < header as u64 {
        return Err(format!("box 大小非法：size={size} header={header}"));
    }
    let box_end = (offset as u64)
        .checked_add(size)
        .ok_or_else(|| "box 大小溢出".to_string())?;
    if box_end > end as u64 {
        return Err(format!("box 越界：offset={offset} size={size} end={end}"));
    }
    let payload_start = offset + header;
    let payload_end = box_end as usize;
    Ok((typ, header, size, payload_start, payload_end, payload_end))
}

// ── 独立 MP4/MOV 解析器（只读盒子，交叉核对时序与 elst） ────────────────────

#[derive(Clone, Copy, Debug)]
struct EditEntry {
    segment_duration: u64,
    media_time: i64,
}

#[derive(Debug)]
struct TrackInspection {
    kind: TrackKind,
    timescale: u32,
    mdhd_duration: u64,
    stts_duration: u64,
    sample_count: u32,
    stts_entries: usize,
    ctts_entries: Option<usize>,
    keyframe_count: Option<u32>,
    max_keyframe_gap_us: Option<u64>,
    dts_monotonic: bool,
    pts_monotonic: bool,
    pts_unique: usize,
    pts_min: i64,
    pts_max: i64,
    delta_min: u32,
    delta_max: u32,
    edits: Vec<EditEntry>,
}

struct ContainerInspection {
    brand: String,
    top_boxes: Vec<String>,
    movie_timescale: u32,
    movie_duration: u64,
    tracks: Vec<TrackInspection>,
}

struct BoxSlice<'a> {
    typ: [u8; 4],
    payload: &'a [u8],
}

fn parse_boxes<'a>(data: &'a [u8], context: &str) -> Result<Vec<BoxSlice<'a>>, String> {
    let mut boxes = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        if data.len() - offset < 8 {
            return Err(format!(
                "{context} 剩余 {} 字节不足 box 头",
                data.len() - offset
            ));
        }
        let size32 = be_u32(data, offset)?;
        let mut typ = [0u8; 4];
        typ.copy_from_slice(&data[offset + 4..offset + 8]);
        let (header, size) = match size32 {
            0 => (8usize, (data.len() - offset) as u64),
            1 => {
                if data.len() - offset < 16 {
                    return Err(format!("{context} 64 位 box 头越界"));
                }
                (16usize, be_u64(data, offset + 8)?)
            }
            value => (8usize, u64::from(value)),
        };
        if size < header as u64 {
            return Err(format!("{context} box {} 大小非法：{size}", box_name(&typ)));
        }
        let end = (offset as u64)
            .checked_add(size)
            .ok_or_else(|| format!("{context} box 大小溢出"))?;
        if end > data.len() as u64 {
            return Err(format!(
                "{context} box {} 越界：size={size} 剩余={}",
                box_name(&typ),
                data.len() - offset
            ));
        }
        let payload_start = offset + header;
        let payload_end = end as usize;
        boxes.push(BoxSlice {
            typ,
            payload: &data[payload_start..payload_end],
        });
        offset = payload_end;
    }
    Ok(boxes)
}

fn be_u16(data: &[u8], offset: usize) -> Result<u16, String> {
    data.get(offset..offset + 2)
        .and_then(|slice| slice.try_into().ok())
        .map(u16::from_be_bytes)
        .ok_or_else(|| format!("读取 u16 越界 offset={offset} len={}", data.len()))
}

fn be_u32(data: &[u8], offset: usize) -> Result<u32, String> {
    data.get(offset..offset + 4)
        .and_then(|slice| slice.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| format!("读取 u32 越界 offset={offset} len={}", data.len()))
}

fn be_u64(data: &[u8], offset: usize) -> Result<u64, String> {
    data.get(offset..offset + 8)
        .and_then(|slice| slice.try_into().ok())
        .map(u64::from_be_bytes)
        .ok_or_else(|| format!("读取 u64 越界 offset={offset} len={}", data.len()))
}

fn box_name(typ: &[u8; 4]) -> String {
    String::from_utf8_lossy(typ).into_owned()
}

fn fullbox<'a>(payload: &'a [u8], context: &str) -> Result<(u8, &'a [u8]), String> {
    if payload.len() < 4 {
        return Err(format!("{context} fullbox 不足 4 字节"));
    }
    Ok((payload[0], &payload[4..]))
}

fn inspect_container(path: &Path) -> Result<ContainerInspection, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("独立解析读取「{}」失败：{error}", path.display()))?;
    let top = parse_boxes(&bytes, "top")?;
    let mut brand = String::new();
    let mut top_boxes = Vec::new();
    let mut moov_payload = None;
    for item in top {
        top_boxes.push(box_name(&item.typ));
        if &item.typ == b"ftyp" {
            if item.payload.len() < 4 {
                return Err("ftyp 缺少 major_brand".to_string());
            }
            brand = String::from_utf8_lossy(&item.payload[..4]).into_owned();
        } else if &item.typ == b"moov" {
            if moov_payload.is_some() {
                return Err("重复 moov".to_string());
            }
            moov_payload = Some(item.payload);
        }
    }
    let moov_payload = moov_payload.ok_or_else(|| "缺少 moov".to_string())?;
    let moov_children = parse_boxes(moov_payload, "moov")?;
    let mut movie_timescale = 0u32;
    let mut movie_duration = 0u64;
    let mut tracks = Vec::new();
    for child in moov_children {
        match &child.typ {
            b"mvhd" => {
                let (version, body) = fullbox(child.payload, "mvhd")?;
                match version {
                    0 => {
                        movie_timescale = be_u32(body, 8)?;
                        movie_duration = u64::from(be_u32(body, 12)?);
                    }
                    1 => {
                        movie_timescale = be_u32(body, 16)?;
                        movie_duration = be_u64(body, 20)?;
                    }
                    other => return Err(format!("mvhd 版本 {other} 不支持")),
                }
            }
            b"trak" => tracks.push(inspect_track(child.payload)?),
            _ => {}
        }
    }
    if movie_timescale == 0 {
        return Err("mvhd timescale 为 0".to_string());
    }
    Ok(ContainerInspection {
        brand,
        top_boxes,
        movie_timescale,
        movie_duration,
        tracks,
    })
}

fn inspect_track(trak_payload: &[u8]) -> Result<TrackInspection, String> {
    let children = parse_boxes(trak_payload, "trak")?;
    let mut mdia_payload = None;
    let mut edits = Vec::new();
    let mut elst_seen = false;
    for child in children {
        match &child.typ {
            b"mdia" => mdia_payload = Some(child.payload),
            b"edts" => {
                for edts_child in parse_boxes(child.payload, "edts")? {
                    if &edts_child.typ == b"elst" {
                        if elst_seen {
                            return Err("同一轨重复 elst".to_string());
                        }
                        elst_seen = true;
                        edits = parse_elst_box(edts_child.payload)?;
                    }
                }
            }
            _ => {}
        }
    }
    let mdia_payload = mdia_payload.ok_or_else(|| "trak 缺少 mdia".to_string())?;
    let mdia_children = parse_boxes(mdia_payload, "mdia")?;
    let mut handler = None;
    let mut mdhd = None;
    let mut minf_payload = None;
    for child in mdia_children {
        match &child.typ {
            b"hdlr" => {
                let (_version, body) = fullbox(child.payload, "hdlr")?;
                if body.len() < 8 {
                    return Err("hdlr 过短".to_string());
                }
                let mut code = [0u8; 4];
                code.copy_from_slice(&body[4..8]);
                handler = Some(code);
            }
            b"mdhd" => {
                let (version, body) = fullbox(child.payload, "mdhd")?;
                mdhd = Some(match version {
                    0 => (be_u32(body, 8)?, u64::from(be_u32(body, 12)?)),
                    1 => (be_u32(body, 16)?, be_u64(body, 20)?),
                    other => return Err(format!("mdhd 版本 {other} 不支持")),
                });
            }
            b"minf" => minf_payload = Some(child.payload),
            _ => {}
        }
    }
    let handler = handler.ok_or_else(|| "mdia 缺少 hdlr".to_string())?;
    let kind = match &handler {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        other => {
            return Err(format!(
                "不支持的轨类型 `{}`",
                String::from_utf8_lossy(other)
            ))
        }
    };
    let (timescale, mdhd_duration) = mdhd.ok_or_else(|| "mdia 缺少 mdhd".to_string())?;
    let minf_payload = minf_payload.ok_or_else(|| "mdia 缺少 minf".to_string())?;
    let stbl_payload = parse_boxes(minf_payload, "minf")?
        .into_iter()
        .find(|child| &child.typ == b"stbl")
        .map(|child| child.payload)
        .ok_or_else(|| "minf 缺少 stbl".to_string())?;
    let mut stts_payload = None;
    let mut ctts_payload = None;
    let mut stsz_payload = None;
    let mut stss_payload = None;
    for child in parse_boxes(stbl_payload, "stbl")? {
        match &child.typ {
            b"stts" => stts_payload = Some(child.payload),
            b"ctts" => ctts_payload = Some(child.payload),
            b"stsz" => stsz_payload = Some(child.payload),
            b"stss" => stss_payload = Some(child.payload),
            _ => {}
        }
    }
    let stts_payload = stts_payload.ok_or_else(|| "stbl 缺少 stts".to_string())?;
    let (stts_entries, deltas, stts_duration) = parse_stts_box(stts_payload)?;
    let sample_count = stts_entries.iter().map(|(count, _)| *count).sum::<u32>();
    let stsz_payload = stsz_payload.ok_or_else(|| "stbl 缺少 stsz".to_string())?;
    let (stsz_constant, stsz_count) = parse_stsz_box(stsz_payload)?;
    if stsz_count != sample_count {
        return Err(format!(
            "stsz 样本数 {stsz_count} 与 stts 样本数 {sample_count} 不一致"
        ));
    }
    if stsz_constant == 0 {
        let needed = 12usize
            .checked_add(sample_count as usize * 4)
            .ok_or_else(|| "stsz 表长度溢出".to_string())?;
        if stsz_payload.len() < needed {
            return Err(format!(
                "stsz 变长表长度不足：payload={} 需要 {needed}",
                stsz_payload.len()
            ));
        }
    }
    let ctts_offsets = match ctts_payload {
        Some(payload) => Some(parse_ctts_box(payload, sample_count as usize)?),
        None => None,
    };
    let mut keyframe_samples: Option<Vec<u32>> = None;
    let keyframe_count = match stss_payload {
        Some(payload) => {
            let (_version, body) = fullbox(payload, "stss")?;
            let count = be_u32(body, 0)?;
            let needed = 4usize
                .checked_add(count as usize * 4)
                .ok_or_else(|| "stss 表长度溢出".to_string())?;
            if body.len() < needed {
                return Err(format!(
                    "stss 表长度不足：body={} 需要 {needed}",
                    body.len()
                ));
            }
            let mut positions = Vec::with_capacity(count as usize);
            for index in 0..count as usize {
                let sample_number = be_u32(body, 4 + index * 4)?;
                if sample_number == 0 || sample_number > sample_count {
                    return Err(format!(
                        "stss 同步样本号 {sample_number} 超出 1..={sample_count}"
                    ));
                }
                positions.push(sample_number);
            }
            keyframe_samples = Some(positions);
            Some(count)
        }
        None => None,
    };
    let mut dts = Vec::with_capacity(deltas.len());
    let mut cursor = 0u64;
    for delta in &deltas {
        dts.push(cursor);
        cursor = cursor
            .checked_add(u64::from(*delta))
            .ok_or_else(|| "DTS 累计溢出".to_string())?;
    }
    let dts_monotonic = deltas.iter().all(|delta| *delta > 0);
    let pts: Vec<i64> = match &ctts_offsets {
        Some(offsets) => dts
            .iter()
            .zip(offsets.iter())
            .map(|(dts_value, offset)| *dts_value as i64 + *offset)
            .collect(),
        None => dts.iter().map(|value| *value as i64).collect(),
    };
    let pts_monotonic = pts.windows(2).all(|pair| pair[1] >= pair[0]);
    let mut pts_sorted = pts.clone();
    pts_sorted.sort_unstable();
    pts_sorted.dedup();
    let pts_min = pts.iter().copied().min().unwrap_or(0);
    let pts_max = pts.iter().copied().max().unwrap_or(0);
    let max_keyframe_gap_us = keyframe_samples.as_ref().and_then(|positions| {
        let mut times = Vec::with_capacity(positions.len());
        for sample_number in positions {
            let index = usize::try_from(sample_number.checked_sub(1)?).ok()?;
            times.push(*pts.get(index)?);
        }
        times.sort_unstable();
        let gap_ticks = times
            .windows(2)
            .map(|pair| pair[1].saturating_sub(pair[0]))
            .max()?;
        if timescale == 0 || gap_ticks <= 0 {
            return None;
        }
        Some((u128::from(gap_ticks as u64) * 1_000_000 / u128::from(timescale)) as u64)
    });
    let delta_min = stts_entries
        .iter()
        .map(|(_, delta)| *delta)
        .min()
        .unwrap_or(0);
    let delta_max = stts_entries
        .iter()
        .map(|(_, delta)| *delta)
        .max()
        .unwrap_or(0);
    Ok(TrackInspection {
        kind,
        timescale,
        mdhd_duration,
        stts_duration,
        sample_count,
        stts_entries: stts_entries.len(),
        ctts_entries: ctts_offsets.as_ref().map(Vec::len),
        keyframe_count,
        max_keyframe_gap_us,
        dts_monotonic,
        pts_monotonic,
        pts_unique: pts_sorted.len(),
        pts_min,
        pts_max,
        delta_min,
        delta_max,
        edits,
    })
}

fn parse_elst_box(payload: &[u8]) -> Result<Vec<EditEntry>, String> {
    let (version, body) = fullbox(payload, "elst")?;
    let count = be_u32(body, 0)? as usize;
    let entry_size = match version {
        0 => 12usize,
        1 => 20usize,
        other => return Err(format!("elst 版本 {other} 不支持")),
    };
    if body.len() < 4 + count * entry_size {
        return Err(format!("elst 长度不足：count={count} body={}", body.len()));
    }
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let offset = 4 + index * entry_size;
        let (segment_duration, media_time) = if version == 0 {
            (
                u64::from(be_u32(body, offset)?),
                i64::from(be_u32(body, offset + 4)? as i32),
            )
        } else {
            (be_u64(body, offset)?, be_u64(body, offset + 8)? as i64)
        };
        let _rate_integer = be_u16(body, offset + entry_size - 4)?;
        let _rate_fraction = be_u16(body, offset + entry_size - 2)?;
        entries.push(EditEntry {
            segment_duration,
            media_time,
        });
    }
    Ok(entries)
}

fn parse_stts_box(payload: &[u8]) -> Result<(Vec<(u32, u32)>, Vec<u32>, u64), String> {
    let (_version, body) = fullbox(payload, "stts")?;
    let count = be_u32(body, 0)? as usize;
    let mut entries = Vec::with_capacity(count);
    let mut deltas = Vec::new();
    let mut duration = 0u64;
    let mut offset = 4;
    for _ in 0..count {
        let sample_count = be_u32(body, offset)?;
        let sample_delta = be_u32(body, offset + 4)?;
        offset += 8;
        entries.push((sample_count, sample_delta));
        duration = duration
            .checked_add(u64::from(sample_count) * u64::from(sample_delta))
            .ok_or_else(|| "stts 时长溢出".to_string())?;
        if deltas.len() + sample_count as usize > 100_000 {
            return Err("stts 展开样本数过大".to_string());
        }
        for _ in 0..sample_count {
            deltas.push(sample_delta);
        }
    }
    Ok((entries, deltas, duration))
}

fn parse_ctts_box(payload: &[u8], expected: usize) -> Result<Vec<i64>, String> {
    let (version, body) = fullbox(payload, "ctts")?;
    let count = be_u32(body, 0)? as usize;
    let mut offsets = Vec::new();
    let mut offset = 4;
    for _ in 0..count {
        let sample_count = be_u32(body, offset)?;
        let value = be_u32(body, offset + 4)?;
        offset += 8;
        let signed = match version {
            0 => i64::from(value),
            1 => i64::from(value as i32),
            other => return Err(format!("ctts 版本 {other} 不支持")),
        };
        if offsets.len() + sample_count as usize > expected {
            return Err("ctts 样本数超过 stts 样本数".to_string());
        }
        for _ in 0..sample_count {
            offsets.push(signed);
        }
    }
    if offsets.len() != expected {
        return Err(format!(
            "ctts 样本数 {} 与 stts {expected} 不一致",
            offsets.len()
        ));
    }
    Ok(offsets)
}

fn parse_stsz_box(payload: &[u8]) -> Result<(u32, u32), String> {
    let (_version, body) = fullbox(payload, "stsz")?;
    Ok((be_u32(body, 0)?, be_u32(body, 4)?))
}
