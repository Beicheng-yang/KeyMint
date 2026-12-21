#[cfg(any(windows, feature = "bundled-ocr", test))]
use std::{fs, path::Path};
use std::{io, thread, time::Duration};

pub(crate) const MODELS: [&str; 4] = [
    "ch_PP-OCRv4_det_infer.onnx",
    "ch_PP-OCRv4_rec_infer.onnx",
    "ch_ppocr_mobile_v2.0_cls_infer.onnx",
    "ppocr_keys_v1.txt",
];
pub(crate) const CAPTURE_OUTPUTS: [&str; 2] = ["capture.png-result.jpg", "capture.png-result.txt"];

#[cfg(any(windows, feature = "bundled-ocr", test))]
pub(crate) fn regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(info) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

                if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Ok(false);
                }
            }
            Ok(info.is_file())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(any(feature = "bundled-ocr", test))]
pub(crate) fn complete(path: &Path) -> io::Result<bool> {
    if !regular_file(&path.join("RapidOcrOnnx.exe"))? {
        return Ok(false);
    }
    let models = path.join("models");
    for name in MODELS {
        if !regular_file(&models.join(name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn retry<T>(
    delays_ms: &[u64],
    mut operation: impl FnMut(bool) -> io::Result<T>,
) -> io::Result<T> {
    let mut result = operation(false);
    for &delay in delays_ms {
        match &result {
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32)) => {
                thread::sleep(Duration::from_millis(delay));
                result = operation(true);
            }
            _ => break,
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_engine_and_all_four_assets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let models = path.join("models");
        fs::create_dir(&models).unwrap();
        fs::write(path.join("RapidOcrOnnx.exe"), []).unwrap();
        for name in MODELS {
            assert!(!complete(path).unwrap());
            fs::write(models.join(name), []).unwrap();
        }
        assert!(complete(path).unwrap());
    }

    #[test]
    fn retries_access_and_sharing_errors_only() {
        let mut attempts = 0;
        let value = retry(&[0, 0], |retried| {
            assert_eq!(retried, attempts != 0);
            attempts += 1;
            match attempts {
                1 => Err(io::Error::from_raw_os_error(5)),
                2 => Err(io::Error::from_raw_os_error(32)),
                _ => Ok(42),
            }
        });
        assert_eq!(value.unwrap(), 42);

        let error = retry(&[0, 0], |retried| {
            assert!(!retried);
            Err::<(), _>(io::Error::from_raw_os_error(3))
        });
        assert_eq!(error.unwrap_err().raw_os_error(), Some(3));
    }

    #[test]
    fn stops_after_the_retry_budget() {
        let mut attempts = 0;
        let error = retry(&[0, 0], |_| {
            attempts += 1;
            Err::<(), _>(io::Error::from_raw_os_error(32))
        });
        assert_eq!(attempts, 3);
        assert_eq!(error.unwrap_err().raw_os_error(), Some(32));
    }
}
