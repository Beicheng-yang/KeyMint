#![cfg(any(windows, test))]
#![windows_subsystem = "windows"]
#[cfg(windows)]
mod app;
#[path = "app/tray_timer.rs"]
mod tray_timer;
#[cfg(any(windows, test))]
#[path = "app/scheduler_xml.rs"]
mod scheduler_xml;
#[cfg(all(test, not(windows)))]
#[path = "tools/clipboard/mod.rs"]
mod clipboard;
mod core;
#[path = "tools/ocr/prepare.rs"]
mod ocr_prepare;
#[cfg(windows)]
mod panel;
mod panel_layout;
mod search;
#[cfg(windows)]
mod settings;
#[cfg(all(test, not(windows)))]
#[path = "tools/capture/save_name.rs"]
mod capture_save_name;
#[cfg(all(test, not(windows)))]
#[path = "tools/capture/scroll/stitch.rs"]
mod scroll_stitch_test;
#[cfg(all(test, not(windows)))]
#[path = "settings/rules.rs"]
mod rules_test;
#[cfg(all(test, not(windows)))]
#[path = "tools/capture/lens.rs"]
mod capture_lens;
#[cfg(all(test, not(windows)))]
#[path = "tools/capture/live_text.rs"]
mod capture_live_text;
#[cfg(all(test, not(windows)))]
#[path = "tools/capture/shortcuts.rs"]
mod capture_shortcuts;
#[cfg(all(test, not(windows)))]
#[path = "tools/capture/toolbar.rs"]
mod capture_toolbar;
#[cfg(all(test, not(windows)))]
#[path = "tools/ocr/copy_selection.rs"]
mod ocr_copy_selection;
#[cfg(all(test, not(windows)))]
#[path = "tools/ocr/output.rs"]
mod ocr_output;
#[cfg(windows)]
mod tools;
#[cfg(all(test, not(windows)))]
#[path = "tools/translate/mod.rs"]
mod translate_test;
#[cfg(windows)]
mod ui;
#[path = "ui/shape.rs"]
mod shape;
#[path = "ui/stroke.rs"]
mod stroke;
#[cfg(all(test, not(windows)))]
#[path = "ui/icon_cache.rs"]
mod icon_cache_test;
#[cfg(all(test, not(windows)))]
#[path = "tools/record/session.rs"]
mod record_session_test;
#[cfg(all(test, not(windows)))]
#[path = "tools/record/capture.rs"]
mod record_capture_test;
#[cfg(all(test, not(windows)))]
#[path = "tools/record/gif.rs"]
mod record_gif_test;
#[cfg(all(test, not(windows)))]
#[path = "tools/record/mp4.rs"]
mod record_mp4_test;
#[path = "tools/record/output.rs"]
mod record_output;
#[cfg(all(test, not(windows)))]
#[path = "tools/record/audio.rs"]
mod record_audio_test;
#[cfg(all(test, not(windows)))]
#[path = "tools/record/prepare_damage.rs"]
mod record_prepare_damage_test;

#[cfg(windows)]
fn main() {
    use core::win::*;
    unsafe {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        if args.first().is_some_and(|arg| arg == app::scheduler::REMOVE_ARG) {
            let request = match args.as_slice() {
                [_, pid, action] => pid.to_str().and_then(|pid| pid.parse().ok())
                    .zip(action.to_str().and_then(app::scheduler::Disable::parse)),
                _ => None,
            };
            let result = request
                .ok_or_else(|| "无效的管理员自启清理参数。".into())
                .and_then(|(parent, action)| app::scheduler::cleanup_child(parent, action));
            if let Err(error) = result {
                show_error(null_mut(), &error);
                std::process::exit(1);
            }
            return;
        }
        let result = match args.as_slice() {
            [arg] if arg == app::scheduler::RESIDENT_ARG => app::tray::scheduled_resident(),
            [arg] if arg == app::scheduler::ARG => app::scheduler::launch_scheduled(),
            [arg, pid, nonce] if arg == app::handoff::ARG => {
                pid.to_str().and_then(|value| value.parse().ok()).zip(nonce.to_str())
                    .ok_or_else(|| "无效的管理员交接参数。".into())
                    .and_then(|(parent, nonce)| app::handoff::Arrival::connect(parent, nonce))
                    .and_then(|arrival| app::tray::resident(Some(arrival), false))
            }
            [arg] if arg == settings::startup::NORMAL_ARG => app::tray::resident(None, true),
            _ => app::tray::resident(None, false),
        };
        if let Err(e) = result {
            MessageBoxW(
                null_mut(),
                wide(&e).as_ptr(),
                wide(TITLE).as_ptr(),
                MB_ICONERROR,
            );
        }
    }
}
