//! 灵键悬浮搜索模块。
//! 作者：yangyang

#[cfg(windows)]
mod actions;
pub mod apps;
pub mod calc;
pub mod everything;
pub mod items;
pub mod pinyin;
pub mod rank;
#[cfg(windows)]
mod window;

#[cfg(windows)]
pub use window::Window;
