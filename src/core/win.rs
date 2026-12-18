#![allow(unused_imports)]
pub(crate) use std::{
    ffi::OsString,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr::{null, null_mut},
    slice,
};
pub(crate) use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{DataExchange::*, LibraryLoader::*, Memory::*},
    UI::{Controls::Dialogs::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub(crate) type Result<T> = std::result::Result<T, String>;
pub(crate) const TITLE: &str = "灵键（KeyMint）";

pub(crate) unsafe fn show_error(hwnd: HWND, error: &str) {
    MessageBoxW(
        hwnd,
        wide(error).as_ptr(),
        wide(TITLE).as_ptr(),
        MB_ICONERROR,
    );
}

pub(crate) fn copy_text(text: &[u16]) -> Result<crate::tools::clipboard::monitor::CopyReply> {
    crate::tools::clipboard::monitor::write_text(text)
}
