//! 灵键快速剪辑正式模块入口（P0–P9 实现复用 + Win32 原生界面）。
//! 作者：yangyang

pub(crate) mod assets;
pub(crate) mod audio;
pub(crate) mod effects;
pub(crate) mod export;
#[cfg(windows)]
pub(crate) mod import;
#[cfg(windows)]
pub(crate) mod mf;
pub(crate) mod mov;
#[cfg(windows)]
pub(crate) mod playback_audio;
#[cfg(windows)]
pub(crate) mod preview;
#[cfg(windows)]
pub(crate) mod reader;
pub(crate) mod render;
pub(crate) mod timeline;
#[cfg(windows)]
pub(crate) mod ui;

#[cfg(all(test, windows))]
mod windows_smoke;
