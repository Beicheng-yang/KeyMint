//! 录屏临时文件的清理与发布。
//! 作者：yangyang

use crate::ocr_prepare::retry;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) fn available_paths(dir: &Path, stamp: &str, ext: &str) -> io::Result<(PathBuf, PathBuf)> {
    let pid = std::process::id();
    let mut index = 0;
    loop {
        let name = if index == 0 {
            format!("KeyMint_{stamp}.{ext}")
        } else {
            format!("KeyMint_{stamp}_{index}.{ext}")
        };
        let final_path = dir.join(name);
        let temp_path = dir.join(format!(".keymint-tmp-{stamp}-{pid}-{index}.{ext}"));
        if !final_path.try_exists()? && !temp_path.try_exists()? {
            return Ok((final_path, temp_path));
        }
        index += 1;
    }
}

pub(crate) struct RecordingOutput {
    temp_path: PathBuf,
    final_path: PathBuf,
    keep_temp: bool,
}

impl RecordingOutput {
    pub(crate) fn new(temp_path: PathBuf, final_path: PathBuf) -> Self {
        Self {
            temp_path,
            final_path,
            keep_temp: false,
        }
    }

    #[cfg(windows)]
    pub(crate) fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    pub(crate) fn publish(&mut self, format: &str) -> Result<PathBuf, String> {
        self.publish_with_rename(format, &[100, 200, 300, 450, 550], |from, to| {
            fs::rename(from, to)
        })
    }

    fn publish_with_rename(
        &mut self,
        format: &str,
        delays_ms: &[u64],
        mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
    ) -> Result<PathBuf, String> {
        self.keep_temp = true;
        let result = (|| {
            if let Some(parent) = self.final_path.parent() {
                fs::create_dir_all(parent)?;
            }
            retry(delays_ms, |_| rename(&self.temp_path, &self.final_path))
        })();
        result.map_err(|error| {
            format!(
                "无法保存 {format} 文件「{}」：{error}。录屏成品已保留，可从「{}」恢复。",
                self.final_path.display(),
                self.temp_path.display(),
            )
        })?;
        Ok(self.final_path.clone())
    }
}

impl Drop for RecordingOutput {
    fn drop(&mut self) {
        if !self.keep_temp {
            if let Err(error) = fs::remove_file(&self.temp_path) {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("无法清理录屏临时文件「{}」：{error}", self.temp_path.display());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_recording_retries_transient_rename_errors() {
        let dir = tempfile::tempdir().unwrap();
        let temp_path = dir.path().join(".recording.mp4");
        let final_path = dir.path().join("recording.mp4");
        fs::write(&temp_path, b"complete recording").unwrap();
        let mut output = RecordingOutput::new(temp_path.clone(), final_path.clone());
        let mut attempts = 0;
        let path = output
            .publish_with_rename("MP4", &[0, 0], |from, to| {
                attempts += 1;
                match attempts {
                    1 => Err(io::Error::from_raw_os_error(5)),
                    2 => Err(io::Error::from_raw_os_error(32)),
                    _ => fs::rename(from, to),
                }
            })
            .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(path, final_path);
        drop(output);
        assert!(!temp_path.exists());
        assert_eq!(fs::read(path).unwrap(), b"complete recording");
    }

    #[test]
    fn completed_recording_survives_persistent_rename_errors() {
        let dir = tempfile::tempdir().unwrap();
        let temp_path = dir.path().join(".recording.mp4");
        let final_path = dir.path().join("recording.mp4");
        fs::write(&temp_path, b"complete recording").unwrap();
        let mut output = RecordingOutput::new(temp_path.clone(), final_path.clone());
        let mut attempts = 0;
        let error = output
            .publish_with_rename("MP4", &[0, 0], |_, _| {
                attempts += 1;
                Err(io::Error::from_raw_os_error(32))
            })
            .unwrap_err();
        assert_eq!(attempts, 3);
        assert!(error.contains(&temp_path.display().to_string()));
        drop(output);
        assert!(!final_path.exists());
        assert_eq!(fs::read(temp_path).unwrap(), b"complete recording");
    }

    #[test]
    fn subsequent_recording_skips_preserved_temp_and_existing_final_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (first_final, first_temp) = available_paths(dir.path(), "stamp", "mp4").unwrap();
        fs::write(&first_temp, b"preserved").unwrap();
        let (second_final, second_temp) = available_paths(dir.path(), "stamp", "mp4").unwrap();
        assert_ne!(second_final, first_final);
        assert_ne!(second_temp, first_temp);
        fs::write(&second_final, b"published").unwrap();
        let (third_final, _) = available_paths(dir.path(), "stamp", "mp4").unwrap();
        assert_ne!(third_final, first_final);
        assert_ne!(third_final, second_final);
        assert_eq!(fs::read(first_temp).unwrap(), b"preserved");
    }
}
