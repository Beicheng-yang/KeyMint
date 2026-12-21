pub mod codec;
#[cfg(any(windows, test))]
mod cone;
#[cfg(any(windows, test))]
mod history_actions;
#[cfg(any(windows, test))]
mod keystroke;
#[cfg(windows)]
pub mod monitor;
#[cfg(windows)]
pub mod paste;
#[cfg(any(windows, test))]
mod receipt;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
pub mod service;
pub mod store;
#[cfg(windows)]
pub mod window;
