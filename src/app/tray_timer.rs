#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Timer {
    Awake = 10,
    Blur,
    Paste,
    Record,
    Admin,
}

pub(crate) const AWAKE_TIMER: usize = Timer::Awake as usize;
pub(crate) const BLUR_TIMER: usize = Timer::Blur as usize;
pub(crate) const PASTE_TIMER: usize = Timer::Paste as usize;
pub(crate) const RECORD_TIMER: usize = Timer::Record as usize;
pub(crate) const ADMIN_TIMER: usize = Timer::Admin as usize;

impl Timer {
    pub(crate) fn from_id(id: usize) -> Option<Self> {
        match id {
            AWAKE_TIMER => Some(Self::Awake),
            BLUR_TIMER => Some(Self::Blur),
            PASTE_TIMER => Some(Self::Paste),
            RECORD_TIMER => Some(Self::Record),
            ADMIN_TIMER => Some(Self::Admin),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_timers_route_to_distinct_handlers() {
        let routes = [
            (AWAKE_TIMER, Timer::Awake),
            (BLUR_TIMER, Timer::Blur),
            (PASTE_TIMER, Timer::Paste),
            (RECORD_TIMER, Timer::Record),
            (ADMIN_TIMER, Timer::Admin),
        ];
        for (id, timer) in routes {
            assert_eq!(Timer::from_id(id), Some(timer));
        }
        assert_eq!(Timer::from_id(0), None);
    }
}
