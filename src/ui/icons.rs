use crate::{
    core::binding::Action,
    stroke::{Stroke, Stroke::*},
};
use std::f32::consts::{PI, TAU};

type Icon = &'static [Stroke];

pub const GRID: Icon = &[
    Line((-7., -7.), (7., -7.)),
    Line((7., -7.), (7., 7.)),
    Line((7., 7.), (-7., 7.)),
    Line((-7., 7.), (-7., -7.)),
    Line((-7., 0.), (7., 0.)),
    Line((0., -7.), (0., 7.)),
];
pub const CLOCK: Icon = &[
    Circle((0., 0.), 6.8),
    Line((0., -4.), (0., 0.)),
    Line((0., 0.), (4., 2.)),
];
pub const CLIP: Icon = &[
    Line((-6., -5.), (-6., 7.)),
    Line((-6., 7.), (6., 7.)),
    Line((6., 7.), (6., -5.)),
    Line((6., -5.), (-6., -5.)),
    Line((-3., -7.), (3., -7.)),
    Line((-3., -1.), (3., -1.)),
    Line((-3., 3.), (3., 3.)),
];
pub const EXIT: Icon = &[
    Line((-1., -7.), (-7., -7.)),
    Line((-7., -7.), (-7., 7.)),
    Line((-7., 7.), (-1., 7.)),
    Line((-2., 0.), (7., 0.)),
    Line((3., -4.), (7., 0.)),
    Line((7., 0.), (3., 4.)),
];
pub const PLUS: Icon = &[Line((-5., 0.), (5., 0.)), Line((0., -5.), (0., 5.))];
pub const MONITOR: Icon = &[
    Line((-8., -6.), (8., -6.)),
    Line((8., -6.), (8., 4.)),
    Line((8., 4.), (-8., 4.)),
    Line((-8., 4.), (-8., -6.)),
    Line((0., 4.), (0., 7.)),
    Line((-4., 7.), (4., 7.)),
];
pub const LOCK: Icon = &[
    Line((-6., -1.), (6., -1.)),
    Line((6., -1.), (6., 7.)),
    Line((6., 7.), (-6., 7.)),
    Line((-6., 7.), (-6., -1.)),
    Line((-3., -1.), (-3., -4.)),
    Arc((0., -4.), 3., PI, TAU),
    Line((3., -4.), (3., -1.)),
];
pub const OCR: Icon = &[
    Line((-6., 6.), (0., -6.)),
    Line((0., -6.), (6., 6.)),
    Line((-3., 1.), (3., 1.)),
];
pub const COLOR: Icon = &[
    Line((-6., 6.), (-3., 0.)),
    Line((-3., 0.), (3., -6.)),
    Line((3., -6.), (6., -3.)),
    Line((6., -3.), (0., 3.)),
    Line((0., 3.), (-6., 6.)),
    Line((-4., -1.), (2., 5.)),
];
pub const CAPTURE: Icon = &[
    Line((-7., -2.), (-7., -7.)),
    Line((-7., -7.), (-2., -7.)),
    Line((2., -7.), (7., -7.)),
    Line((7., -7.), (7., -2.)),
    Line((7., 2.), (7., 7.)),
    Line((7., 7.), (2., 7.)),
    Line((-2., 7.), (-7., 7.)),
    Line((-7., 7.), (-7., 2.)),
];
pub const SEARCH: Icon = &[Circle((-1., -1.), 4.5), Line((2.18, 2.18), (6.5, 6.5))];
pub const SETTINGS: Icon = &[
    Line((-7., -5.), (7., -5.)),
    Line((-7., 0.), (7., 0.)),
    Line((-7., 5.), (7., 5.)),
    Line((3., -7.), (3., -3.)),
    Line((-3., -2.), (-3., 2.)),
    Line((2., 3.), (2., 7.)),
];

pub const RECORD: Icon = &[
    Line((-7.5, -4.5), (1.5, -4.5)),
    Line((1.5, -4.5), (1.5, 4.5)),
    Line((1.5, 4.5), (-7.5, 4.5)),
    Line((-7.5, 4.5), (-7.5, -4.5)),
    Line((1.5, -1.5), (7., -4.5)),
    Line((7., -4.5), (7., 4.5)),
    Line((7., 4.5), (1.5, 1.5)),
];

pub const QUICK_CLIP: Icon = &[
    Line((-7., -5.), (7., -5.)),
    Line((7., -5.), (7., 5.)),
    Line((7., 5.), (-7., 5.)),
    Line((-7., 5.), (-7., -5.)),
    Line((-2., -5.), (-2., 5.)),
    Line((2., -5.), (2., 5.)),
];

pub fn action(action: Action) -> Icon {
    match action {
        Action::Capture => CAPTURE,
        Action::Record => RECORD,
        Action::QuickClip => QUICK_CLIP,
        Action::Ocr => OCR,
        Action::Color => COLOR,
        Action::Search => SEARCH,
        Action::Launcher => GRID,
        Action::Awake => CLOCK,
        Action::Clipboard => CLIP,
        Action::Desktop => MONITOR,
        Action::Lock => LOCK,
        Action::Settings | Action::ClipboardSettings => SETTINGS,
        Action::Quit => EXIT,
    }
}
