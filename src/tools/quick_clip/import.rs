//! 灵键快速剪辑：后台扫描本地视频并生成时间轴素材与路径绑定。
//!
//! 所有时刻保留 Media Foundation 的共同呈现原点。只有从 0 起、完整覆盖源时长的
//! 精确等间距时间戳才压缩为 CFR；其他素材保留逐帧 PTS。探测结果中的旋转、像素比和
//! 显示尺寸由读取器统一解释。实际取帧已完成旋转和像素比换算，调用方无需再次应用。

#![cfg(windows)]

use super::assets::{AssetEntry, AssetError, AssetTable};
#[cfg(test)]
use super::reader::MediaInfo;
use super::reader::{scan_video, MediaError, VideoScan};
use super::timeline::{Rational, Source, TimelineError};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

const TICKS_PER_SECOND: i128 = 10_000_000;
const MAX_IMPORT_FRAMES: usize = 500_000;

#[derive(Debug)]
pub enum ImportError {
    Cancelled,
    Media(MediaError),
    Timeline(TimelineError),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "素材导入已取消。"),
            Self::Media(error) => error.fmt(f),
            Self::Timeline(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ImportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Media(error) => Some(error),
            Self::Timeline(error) => Some(error),
        }
    }
}

impl From<MediaError> for ImportError {
    fn from(error: MediaError) -> Self {
        Self::Media(error)
    }
}

impl From<TimelineError> for ImportError {
    fn from(error: TimelineError) -> Self {
        Self::Timeline(error)
    }
}

#[derive(Debug)]
pub struct ImportedMedia {
    source: Source,
    asset: AssetEntry,
    #[cfg(test)]
    pub info: MediaInfo,
    #[cfg(test)]
    pub duration_100ns: u64,
    pub first_video_pts_100ns: i64,
}

impl ImportedMedia {
    pub fn source(&self) -> &Source {
        &self.source
    }

    #[cfg(test)]
    pub fn asset(&self) -> &AssetEntry {
        &self.asset
    }

    /// 将原始绑定写入待发布的素材表。时间轴使用 `source().clone()` 保留同一 ID。
    pub fn register(&self, table: &mut AssetTable) -> Result<(), AssetError> {
        table.register(
            self.asset.source_id,
            self.asset.display_name.clone(),
            self.asset.path.clone(),
        )
    }
}

pub struct ImportJob {
    cancelled: Arc<AtomicBool>,
    result: Option<Receiver<Result<ImportedMedia, ImportError>>>,
}

impl ImportJob {
    /// 路径转成绝对文件系统路径，显示名默认取调用方路径的文件名。后台线程独占解码器。
    pub fn start(
        path: impl AsRef<Path>,
        display_name: Option<String>,
    ) -> Result<Self, ImportError> {
        let path = path.as_ref();
        let path = std::path::absolute(path).map_err(|error| {
            MediaError::Io(format!("无法解析媒体文件路径 {}：{error}", path.display()))
        })?;
        let display_name = display_name.unwrap_or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        });
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("keymint-quick-clip-import".to_string())
            .spawn(move || {
                let result = import_file(path, display_name, &worker_cancelled);
                let _ = tx.send(result);
            })
            .map_err(|error| MediaError::Io(format!("无法启动媒体导入后台线程：{error}")))?;
        Ok(Self {
            cancelled,
            result: Some(rx),
        })
    }

    /// 协作取消。正在执行的同步 Media Foundation 调用返回后，后台线程释放解码器。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// 非阻塞取结果，终态只返回一次。已取消的任务不会发布尚未取走的结果。
    pub fn try_result(&mut self) -> Option<Result<ImportedMedia, ImportError>> {
        let receiver = self.result.as_ref()?;
        let result = if self.cancelled.load(Ordering::Relaxed) {
            Err(ImportError::Cancelled)
        } else {
            match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err(MediaError::WorkerStopped.into()),
            }
        };
        self.result = None;
        Some(result)
    }
}

impl Drop for ImportJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn import_file(
    path: PathBuf,
    display_name: String,
    cancelled: &AtomicBool,
) -> Result<ImportedMedia, ImportError> {
    let is_cancelled = || cancelled.load(Ordering::Relaxed);
    let scan = scan_video(&path, MAX_IMPORT_FRAMES, is_cancelled)?.ok_or(ImportError::Cancelled)?;
    build_import(path, display_name, scan, is_cancelled)
}

fn build_import(
    path: PathBuf,
    display_name: String,
    scan: VideoScan,
    cancelled: impl Fn() -> bool,
) -> Result<ImportedMedia, ImportError> {
    let check_cancelled = || {
        if cancelled() {
            Err(ImportError::Cancelled)
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let ticks = &scan.video_pts_100ns;
    let (&first, &last) = ticks
        .first()
        .zip(ticks.last())
        .ok_or_else(|| MediaError::Corrupt("视频流没有可导入的呈现时间戳。".to_string()))?;
    let duration = Rational::new(i128::from(scan.duration_100ns), TICKS_PER_SECOND)?;
    let exact_step = match ticks.as_slice() {
        [0, step, ..]
            if i128::from(last) + i128::from(*step) >= i128::from(scan.duration_100ns)
                && ticks.windows(2).all(|pair| pair[1] - pair[0] == *step) =>
        {
            Some(*step)
        }
        _ => None,
    };
    let source = if let Some(step) = exact_step {
        let rate = Rational::new(TICKS_PER_SECOND, i128::from(step))?;
        Source::cfr(display_name.clone(), duration, rate)?
    } else {
        let mut pts = Vec::with_capacity(ticks.len());
        for &tick in ticks {
            check_cancelled()?;
            pts.push(Rational::new(i128::from(tick), TICKS_PER_SECOND)?);
        }
        Source::vfr(display_name.clone(), duration, pts)?
    };
    check_cancelled()?;
    let asset = AssetEntry {
        source_id: source.id(),
        display_name,
        path,
    };
    Ok(ImportedMedia {
        source,
        asset,
        #[cfg(test)]
        info: scan.info,
        #[cfg(test)]
        duration_100ns: scan.duration_100ns,
        first_video_pts_100ns: first,
    })
}

#[cfg(test)]
mod tests {
    use super::super::assets::AssetSession;
    use super::super::reader::BgraFrame;
    use super::super::timeline::Timeline;
    use super::*;
    use std::time::{Duration, Instant};

    fn finish(job: &mut ImportJob) -> Result<ImportedMedia, ImportError> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(result) = job.try_result() {
                return result;
            }
            assert!(Instant::now() < deadline, "导入任务超时");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn import_directory_reports_io_and_cancel_is_terminal() {
        let path = std::env::temp_dir();
        let mut invalid = ImportJob::start(&path, None).unwrap();
        assert!(matches!(
            finish(&mut invalid),
            Err(ImportError::Media(MediaError::Io(_)))
        ));
        assert!(invalid.try_result().is_none());

        let mut cancelled = ImportJob::start(&path, None).unwrap();
        cancelled.cancel();
        assert!(matches!(
            finish(&mut cancelled),
            Err(ImportError::Cancelled)
        ));
        assert!(cancelled.try_result().is_none());
    }

    /// 使用短 MP4/MOV 实测完整导入、精确尾部以及按 ID 保持路径绑定。
    #[test]
    #[ignore]
    fn import_local_media_and_bind_timeline() {
        let path = std::env::var_os("KEYMINT_QUICK_CLIP_VERIFY_IMPORT_MEDIA")
            .expect("请设置 KEYMINT_QUICK_CLIP_VERIFY_IMPORT_MEDIA");
        let path = PathBuf::from(path);
        let mut job = ImportJob::start(&path, Some("导入实测素材".to_string())).unwrap();
        let imported = finish(&mut job).unwrap();
        let source = imported.source();
        assert_eq!(source.name, "导入实测素材");
        assert_eq!(imported.asset().path, std::path::absolute(&path).unwrap());
        let to_time = |ticks| Rational::new(ticks, TICKS_PER_SECOND).unwrap();
        let first = to_time(i128::from(imported.first_video_pts_100ns));
        assert_eq!(source.frame_time(0), Some(first.clone()));
        let end = to_time(i128::from(imported.duration_100ns));
        let tail = to_time(i128::from(imported.duration_100ns) - 1);
        let last = source.frame_index(&tail).unwrap();
        assert_eq!(source.frame_index(&end), None);

        let mut table = AssetTable::new();
        imported.register(&mut table).unwrap();
        let mut timeline = Timeline::new();
        timeline
            .append(source.clone(), first, end, Rational::from_u64(1))
            .unwrap();
        assert!(timeline.undo().unwrap());
        assert!(timeline.redo().unwrap());
        assert_eq!(
            table.get(timeline.segments()[0].source.id()),
            Some(imported.asset())
        );
        let mut assets = AssetSession::new(Arc::new(table));
        let mut frame = BgraFrame::default();
        let timing = assets.frame_at(source.id(), &tail, &mut frame).unwrap();
        assert_eq!(
            source.frame_time(last),
            Some(to_time(i128::from(timing.pts_100ns)))
        );
        let video = imported.info.video.as_ref().unwrap();
        assert_eq!(
            (frame.width, frame.height),
            (video.display_width, video.display_height)
        );
    }
}
