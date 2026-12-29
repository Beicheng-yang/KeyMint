mod lens;
mod live_text;
mod marks;
mod overlay;
mod picker;
pub(crate) mod pin;
mod save_name;
mod scroll;
mod selection;
mod shortcuts;
mod targets;
mod text;
mod toolbar;
use crate::{
    app::tray::FIT_EDITOR,
    core::{gfx::*, win::*},
    tools::ocr,
    ui::theme::{self as mica, rgb, INK, PANEL, TEAL, WHITE},
};
use marks::{Stroke, Tool};
pub(crate) use overlay::{monitor_at, run_with, CaptureOutcome, Mode};
pub(crate) use selection::Handle;
pub(crate) use targets::snapshot;
use toolbar::Button;
