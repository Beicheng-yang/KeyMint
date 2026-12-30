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
pub(crate) mod window;
#[cfg(windows)]
pub(crate) use package::{download, import, remove, status};
#[cfg(windows)]
pub(crate) use window::{busy, close_all, handle_message, open_image, open_pending_ocr, open_state, InitialState};

type Result<T> = std::result::Result<T, String>;

#[cfg(windows)]
pub(crate) struct Output {
    pub lines: Vec<String>,
    pub engine: String,
}

#[cfg(windows)]
pub(crate) struct PendingTranslation {
    pub cancel: Cancel,
    pub rx: std::sync::mpsc::Receiver<Result<Output>>,
    pub engine: String,
}

pub(crate) fn engine_label(mode: TranslateMode, provider: Option<FreeProvider>) -> String {
    match mode {
        TranslateMode::OnlineFree => match provider {
            Some(provider) => format!("在线 · {}", provider.name()),
            None => "在线 · 免配翻译".into(),
        },
        TranslateMode::OnlineCustom => "在线 · 自定义 API".into(),
        TranslateMode::OfflineLocal => "离线英翻中".into(),
    }
}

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
) -> Result<Output> {
    cancel.check()?;
    if lines.is_empty() {
        return Err("未识别到可翻译的文字。".into());
    }
    if lines.len() > 2048 || lines.iter().map(String::len).sum::<usize>() > 256 * 1024 {
        return Err("选区文字过多，请分区翻译。".into());
    }
    route(
        config.mode,
        || {
            let (translated, provider) = http::free(lines, cancel)?;
            Ok(Output {
                lines: translated,
                engine: engine_label(config.mode, Some(provider)),
            })
        },
        || {
            let translated = http::custom(config, lines, cancel)?;
            Ok(Output {
                lines: translated,
                engine: engine_label(config.mode, None),
            })
        },
        || {
            let translated = helper::translate(lines, cancel)?;
            Ok(Output {
                lines: translated,
                engine: engine_label(config.mode, None),
            })
        },
    )
}

pub(super) fn should_fallback_proxy(code: Option<i32>) -> bool {
    matches!(code, Some(87 | 12009))
}

pub(super) fn network_error_hint(code: Option<i32>) -> &'static str {
    match code {
        Some(12002) => "连接或请求超时，请检查网络或系统代理后重试",
        Some(12007) => "域名解析失败，请检查网络、DNS 或系统代理",
        Some(12029) => "无法连接到服务器，请检查网络或系统代理",
        Some(12030) => "与服务器的连接被意外中断，请检查网络、代理或改用本地导入",
        Some(12031) => "与服务器的连接被重置，请检查网络或系统代理",
        Some(12175) => "TLS 安全连接或证书验证失败，请检查系统时间或代理设置",
        _ => "WinHTTP 网络请求失败",
    }
}

pub(super) fn format_network_error(step: &str, code: Option<i32>, detail: &str) -> String {
    format!("{step}失败：{}（{detail}）", network_error_hint(code))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FreeProvider {
    Volcengine,
    MyMemory,
    Google,
}

impl FreeProvider {
    pub(super) const ORDER: [Self; 3] = [Self::Volcengine, Self::MyMemory, Self::Google];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Volcengine => "火山翻译",
            Self::MyMemory => "MyMemory",
            Self::Google => "Google 翻译",
        }
    }
}

pub(super) fn format_free_error(failures: &[(String, String)]) -> String {
    if failures.is_empty() {
        return "免配在线翻译失败：没有可用的翻译通道。".into();
    }
    let summary = failures
        .iter()
        .map(|(provider, err)| format!("{provider}：{err}"))
        .collect::<Vec<_>>()
        .join("；");
    format!(
        "免配在线翻译均失败（{summary}）。请检查网络或系统代理，也可在设置中改用自定义 API 或离线翻译包。"
    )
}

pub(super) fn translate_free_with(
    lines: &[String],
    cancel: &Cancel,
    providers: &[FreeProvider],
    mut call: impl FnMut(FreeProvider, &[String], &Cancel) -> Result<Vec<String>>,
) -> Result<(Vec<String>, FreeProvider)> {
    let mut failures = Vec::new();
    for &provider in providers {
        cancel.check()?;
        match call(provider, lines, cancel) {
            Ok(translated) => return Ok((translated, provider)),
            Err(err) => {
                cancel.check()?;
                failures.push((provider.name().to_owned(), err));
            }
        }
    }
    Err(format_free_error(&failures))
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

    #[test]
    fn network_error_formatting_translates_common_winhttp_codes() {
        assert!(should_fallback_proxy(Some(87)));
        assert!(should_fallback_proxy(Some(12009)));
        assert!(!should_fallback_proxy(Some(12002)));
        assert!(!should_fallback_proxy(None));

        let timeout = format_network_error("接收响应", Some(12002), "os error 12002");
        assert!(timeout.contains("超时") && timeout.contains("12002"));
        let dns = format_network_error("连接服务", Some(12007), "os error 12007");
        assert!(dns.contains("域名解析") && dns.contains("12007"));
        let dropped = format_network_error("接收响应", Some(12030), "os error 12030");
        assert!(dropped.contains("意外中断") && dropped.contains("本地导入"));
    }

    #[test]
    fn free_translation_tries_domestic_providers_before_google_and_stops_on_cancel() {
        assert_eq!(
            FreeProvider::ORDER,
            [
                FreeProvider::Volcengine,
                FreeProvider::MyMemory,
                FreeProvider::Google
            ]
        );
        let input = vec!["Hello".into()];
        let mut seen = Vec::new();
        let (translated, provider) =
            translate_free_with(&input, &Cancel::default(), &FreeProvider::ORDER, |p, _, _| {
                seen.push(p);
                if p == FreeProvider::MyMemory {
                    Ok(vec!["你好".into()])
                } else {
                    Err("超时".into())
                }
            })
            .unwrap();
        assert_eq!(translated, ["你好"]);
        assert_eq!(provider, FreeProvider::MyMemory);
        assert_eq!(
            engine_label(TranslateMode::OnlineFree, Some(provider)),
            "在线 · MyMemory"
        );
        assert_eq!(
            engine_label(TranslateMode::OnlineFree, Some(FreeProvider::Volcengine)),
            "在线 · 火山翻译"
        );
        assert_eq!(
            engine_label(TranslateMode::OnlineCustom, None),
            "在线 · 自定义 API"
        );
        assert_eq!(engine_label(TranslateMode::OfflineLocal, None), "离线英翻中");
        assert_eq!(seen, [FreeProvider::Volcengine, FreeProvider::MyMemory]);

        let cancel = Cancel::default();
        let mut calls = 0;
        let err = translate_free_with(&input, &cancel, &FreeProvider::ORDER, |_, _, c| {
            calls += 1;
            c.cancel();
            Err("已取消".into())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(err.contains("已取消"));

        let all_fail =
            translate_free_with(&input, &Cancel::default(), &FreeProvider::ORDER, |_, _, _| {
                Err("连接超时".into())
            })
            .unwrap_err();
        assert!(all_fail.contains("火山翻译"));
        assert!(all_fail.contains("MyMemory"));
        assert!(all_fail.contains("Google 翻译"));
        assert!(all_fail.contains("离线翻译包"));
    }
}
