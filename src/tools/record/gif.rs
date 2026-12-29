//! 纯 Rust 流式有界 GIF 编码器（量化加速、累计误差延时补偿、80 MB / 180s 上限安全收尾）。
//! 作者：yangyang

use crate::record_output::RecordingOutput;
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
};

pub const MAX_GIF_LONG_EDGE: i32 = 1920;
pub const MAX_GIF_BYTES: u64 = 80 * 1024 * 1024;
pub const MAX_GIF_DURATION_100NS: i64 = 180 * 10_000_000;
pub const MAX_GIF_FRAMES: usize = 3600;

/// 计算 GIF 安全有界输出尺寸（最大长边 1920，偶数对齐，最小 2×2）。
pub fn bounded_gif_size(w: i32, h: i32) -> (i32, i32) {
    let w = (w & !1).max(2);
    let h = (h & !1).max(2);
    let long = w.max(h);
    if long <= MAX_GIF_LONG_EDGE {
        return (w, h);
    }
    let scale = MAX_GIF_LONG_EDGE as f64 / long as f64;
    let ow = (((w as f64 * scale).round() as i32) & !1).clamp(2, MAX_GIF_LONG_EDGE);
    let oh = (((h as f64 * scale).round() as i32) & !1).clamp(2, MAX_GIF_LONG_EDGE);
    (ow, oh)
}

/// 累计误差补偿延时计算器（输出单位：1/100 秒）。
/// 无论 10/15/20 fps 还是发生丢帧，累计导出总时长始终忠实还原真实录制时长。
#[derive(Debug, Default)]
pub struct GifDelayAccumulator {
    emitted_cs: i64,
}

impl GifDelayAccumulator {
    pub fn next_delay_cs(&mut self, next_pts_100ns: i64) -> u16 {
        let target_cs = ((next_pts_100ns.max(0) + 50_000) / 100_000).max(self.emitted_cs + 2);
        let delay = (target_cs - self.emitted_cs).clamp(2, u16::MAX as i64) as u16;
        self.emitted_cs += delay as i64;
        delay
    }

    pub fn total_cs(&self) -> i64 {
        self.emitted_cs
    }
}

struct CountingWriter<W> {
    inner: W,
    bytes: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub struct GifStream {
    encoder: Option<gif::Encoder<CountingWriter<BufWriter<File>>>>,
    output: RecordingOutput,
    width: u16,
    height: u16,
    pending: Option<(Vec<u8>, i64)>,
    delays: GifDelayAccumulator,
    frames_written: usize,
    limit_reason: Option<String>,
}

pub struct GifOutcome {
    pub path: PathBuf,
    pub bytes: u64,
    pub duration_secs: u64,
    pub limit_reason: Option<String>,
}

impl GifStream {
    pub fn create(temp_path: PathBuf, final_path: PathBuf, width: u16, height: u16) -> Result<Self, String> {
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| format!("无法创建 GIF 临时文件：{}（{e}）", temp_path.display()))?;
        let output = RecordingOutput::new(temp_path, final_path);
        let writer = CountingWriter {
            inner: BufWriter::with_capacity(64 * 1024, file),
            bytes: 0,
        };
        let mut encoder = gif::Encoder::new(writer, width, height, &[])
            .map_err(|e| format!("无法初始化 GIF 编码器：{e}"))?;
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .map_err(|e| format!("无法写入 GIF 循环头：{e}"))?;
        Ok(Self {
            encoder: Some(encoder),
            output,
            width,
            height,
            pending: None,
            delays: GifDelayAccumulator::default(),
            frames_written: 0,
            limit_reason: None,
        })
    }

    /// 推送新采集的 BGRA 帧；为获取精确延时，上一帧在下一帧到达时编码写出，并返回旧帧缓冲以便复用。
    pub fn push_frame(
        &mut self,
        bgra: Vec<u8>,
        pts_100ns: i64,
    ) -> Result<(bool, Option<Vec<u8>>), String> {
        if self.limit_reason.is_some() {
            return Ok((false, Some(bgra)));
        }
        let recycled = if let Some((mut prev_bgra, _)) = self.pending.replace((bgra, pts_100ns))
        {
            let delay = self.delays.next_delay_cs(pts_100ns);
            self.write_bgra_frame(&mut prev_bgra, delay)?;
            self.check_limits(pts_100ns);
            Some(prev_bgra)
        } else {
            None
        };
        Ok((self.limit_reason.is_none(), recycled))
    }

    fn write_bgra_frame(&mut self, bgra: &mut [u8], delay_cs: u16) -> Result<(), String> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(());
        };
        // 编码后只回收缓冲区，下一次抓帧会覆盖全部像素。
        for pixel in bgra.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        let mut frame = gif::Frame::from_rgba_speed(self.width, self.height, bgra, 10);
        frame.delay = delay_cs;
        frame.dispose = gif::DisposalMethod::Keep;
        encoder
            .write_frame(&frame)
            .map_err(|e| format!("写入 GIF 帧失败：{e}"))?;
        self.frames_written += 1;
        Ok(())
    }

    fn check_limits(&mut self, pts_100ns: i64) {
        let written_bytes = self
            .encoder
            .as_ref()
            .map_or(0, |enc| enc.get_ref().bytes);
        if written_bytes >= MAX_GIF_BYTES {
            self.limit_reason = Some("GIF 文件达到 80 MB 上限，已自动安全保存".into());
        } else if pts_100ns >= MAX_GIF_DURATION_100NS {
            self.limit_reason = Some("GIF 录制达到 180 秒时长上限，已自动安全保存".into());
        } else if self.frames_written >= MAX_GIF_FRAMES {
            self.limit_reason = Some("GIF 帧数达到上限，已自动安全保存".into());
        }
    }

    pub fn finish(mut self, end_pts_100ns: i64) -> Result<GifOutcome, String> {
        if let Some((mut last_bgra, last_pts)) = self.pending.take() {
            let final_pts = end_pts_100ns.max(last_pts + 500_000);
            let delay = self.delays.next_delay_cs(final_pts);
            self.write_bgra_frame(&mut last_bgra, delay)?;
        }
        let enc = self.encoder.take().ok_or("GIF 编码器状态异常。")?;
        let writer = enc
            .into_inner()
            .map_err(|e| format!("完成 GIF 尾部写入失败：{e}"))?;
        let mut inner = writer.inner;
        inner
            .flush()
            .map_err(|e| format!("刷新 GIF 文件缓存失败：{e}"))?;
        drop(inner);

        let path = self.output.publish("GIF")?;
        let bytes = std::fs::metadata(&path)
            .map(|m| m.len())
            .unwrap_or(writer.bytes);
        let duration_secs = ((self.delays.total_cs() + 50) / 100).max(1) as u64;
        Ok(GifOutcome {
            path,
            bytes,
            duration_secs,
            limit_reason: self.limit_reason.take(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_accumulator_compensates_15fps_and_dropped_frames() {
        // 15 fps = 66.666... ms/帧 -> 累计延时应交替 7 / 7 / 6，保证总时长准确
        let mut acc = GifDelayAccumulator::default();
        let step = 10_000_000i64 / 15;
        let mut delays = Vec::new();
        for i in 1..=15 {
            delays.push(acc.next_delay_cs(i * step));
        }
        assert_eq!(acc.total_cs(), 100);
        assert!(delays.iter().all(|&d| d == 6 || d == 7));

        // 模拟中间丢 2 帧后真实时间戳跳到 2.0s
        let mut drop_acc = GifDelayAccumulator::default();
        let d1 = drop_acc.next_delay_cs(1_000_000); // 10cs
        let d2 = drop_acc.next_delay_cs(20_000_000); // 200cs total
        assert_eq!(d1 + d2, 200);
    }

    #[test]
    fn gif_stream_writes_valid_playable_file_and_cleans_temp_on_abort() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".keymint-tmp.gif");
        let out = dir.path().join("KeyMint_test.gif");
        let mut stream = GifStream::create(tmp.clone(), out.clone(), 4, 4).unwrap();

        let frame1 = vec![0xFFu8, 0x00, 0x00, 0x00].repeat(16); // BGRA blue
        let frame2 = vec![0x00u8, 0xFF, 0x00, 0x00].repeat(16); // BGRA green
        assert!(stream.push_frame(frame1, 0).unwrap().0);
        assert!(stream.push_frame(frame2, 1_000_000).unwrap().0);
        let outcome = stream.finish(2_000_000).unwrap();
        assert!(!tmp.exists());
        assert!(out.exists());
        assert_eq!(outcome.duration_secs, 1);
        assert!(outcome.bytes > 0);
        assert!(outcome.limit_reason.is_none());
        let data = std::fs::read(&outcome.path).unwrap();
        assert!(data.starts_with(b"GIF89a"));
        assert_eq!(data.last(), Some(&0x3B));

        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let mut decoder = options.read_info(data.as_slice()).unwrap();
        for pixel in [[0, 0, 255, 255], [0, 255, 0, 255]] {
            let frame = decoder.read_next_frame().unwrap().unwrap();
            assert_eq!(frame.delay, 10);
            assert_eq!(&*frame.buffer, pixel.repeat(16));
        }
        assert!(decoder.read_next_frame().unwrap().is_none());

        let tmp2 = dir.path().join(".keymint-abort.gif");
        let out2 = dir.path().join("never.gif");
        let mut aborted = GifStream::create(tmp2.clone(), out2.clone(), 4, 4).unwrap();
        aborted.push_frame(vec![0u8; 64], 0).unwrap();
        drop(aborted);
        assert!(!tmp2.exists());
        assert!(!out2.exists());
    }

    #[test]
    fn gif_rename_failure_keeps_complete_playable_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let temp_path = dir.path().join(".recording.gif");
        let final_path = dir.path().join("blocked.gif");
        std::fs::create_dir(&final_path).unwrap();
        let mut stream = GifStream::create(temp_path.clone(), final_path, 4, 4).unwrap();
        stream.push_frame(vec![0; 64], 0).unwrap();
        let error = stream.finish(1_000_000).err().unwrap();
        assert!(error.contains(&temp_path.display().to_string()));
        let data = std::fs::read(temp_path).unwrap();
        assert_eq!(data.last(), Some(&0x3B));
        let mut decoder = gif::DecodeOptions::new().read_info(data.as_slice()).unwrap();
        let frame = decoder.read_next_frame().unwrap().unwrap();
        assert_eq!((frame.width, frame.height), (4, 4));
        assert!(decoder.read_next_frame().unwrap().is_none());
    }

    #[test]
    fn bounded_gif_size_caps_large_frames_with_even_alignment() {
        assert_eq!(bounded_gif_size(3840, 2160), (1920, 1080));
        assert_eq!(bounded_gif_size(1281, 721), (1280, 720));
    }
}
