//! 截图翻译模式分发与离线包入口。
//! 作者：yangyang

use crate::core::config::{TranslateConfig, TranslateMode};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[cfg(windows)]
mod helper;
#[cfg(windows)]
mod http;
mod package;
mod protocol;
#[cfg(windows)]
pub(crate) use package::{download, import, remove, status};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Default)]
pub(crate) struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub(crate) fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Relaxed) {
            Err("已取消翻译或离线包操作。".into())
        } else {
            Ok(())
        }
    }
}

fn route<T>(
    mode: TranslateMode,
    free: impl FnOnce() -> Result<T>,
    custom: impl FnOnce() -> Result<T>,
    offline: impl FnOnce() -> Result<T>,
) -> Result<T> {
    match mode {
        TranslateMode::OnlineFree => free(),
        TranslateMode::OnlineCustom => custom(),
        TranslateMode::OfflineLocal => offline(),
    }
}

#[cfg(windows)]
pub(crate) fn lines(
    config: &TranslateConfig,
    lines: &[String],
    cancel: &Cancel,
) -> Result<Vec<String>> {
    cancel.check()?;
    if lines.is_empty() {
        return Err("未识别到可翻译的文字。".into());
    }
    if lines.len() > 2048 || lines.iter().map(String::len).sum::<usize>() > 256 * 1024 {
        return Err("选区文字过多，请分区翻译。".into());
    }
    route(
        config.mode,
        || http::free(lines, cancel),
        || http::custom(config, lines, cancel),
        || helper::translate(lines, cancel),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_failure_never_invokes_either_online_transport() {
        let config = TranslateConfig {
            mode: TranslateMode::OfflineLocal,
            ..Default::default()
        };
        let result = route(
            config.mode,
            || panic!("free network call"),
            || panic!("custom network call"),
            || Err::<(), _>("未安装离线包".into()),
        );
        assert_eq!(result.unwrap_err(), "未安装离线包");
    }
}
