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
#[cfg(windows)]
pub mod service;
pub mod store;
#[cfg(windows)]
pub mod window;
