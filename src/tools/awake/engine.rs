use crate::core::win::Result;
use std::time::{Duration, Instant, SystemTime};
use windows_sys::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Choice {
    Minutes(u64),
    Forever,
    Until(SystemTime),
}

enum State {
    Off,
    Fixed(Instant),
    Forever,
    Until(SystemTime),
}

impl State {
    fn remaining(&self, now: Instant, wall: SystemTime) -> Option<Duration> {
        match self {
            Self::Fixed(end) => Some(end.saturating_duration_since(now)),
            Self::Until(end) => Some(end.duration_since(wall).unwrap_or_default()),
            _ => None,
        }
    }
}

pub(crate) struct Awake {
    state: State,
    pub last: Choice,
    expired: bool,
}

impl Default for Awake {
    fn default() -> Self {
        Self {
            state: State::Off,
            last: Choice::Forever,
            expired: false,
        }
    }
}

impl Awake {
    pub fn active(&self) -> bool {
        !matches!(self.state, State::Off)
    }

    pub fn select(&mut self, choice: Option<Choice>, display: bool) -> Result<()> {
        let state = match choice {
            None => State::Off,
            Some(Choice::Forever) => State::Forever,
            Some(Choice::Minutes(n)) => State::Fixed(Instant::now() + Duration::from_secs(n * 60)),
            Some(Choice::Until(end)) if end > SystemTime::now() => State::Until(end),
            Some(Choice::Until(_)) => return Err("请选择未来的时刻。".into()),
        };
        Self::execution(choice.is_some(), display)?;
        self.state = state;
        self.expired = false;
        if let Some(choice) = choice {
            self.last = choice;
        }
        Ok(())
    }

    fn execution(active: bool, display: bool) -> Result<()> {
        let flags = ES_CONTINUOUS
            | if active { ES_SYSTEM_REQUIRED } else { 0 }
            | if active && display {
                ES_DISPLAY_REQUIRED
            } else {
                0
            };
        if unsafe { SetThreadExecutionState(flags) } == 0 {
            return Err(format!(
                "无法更新系统唤醒状态：{}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub fn display(&self, display: bool) -> Result<()> {
        if self.active() {
            Self::execution(true, display)?;
        }
        Ok(())
    }

    pub fn tick(&mut self) -> Result<()> {
        if self
            .state
            .remaining(Instant::now(), SystemTime::now())
            .is_some_and(|left| left.is_zero())
        {
            self.select(None, false)?;
            self.expired = true;
        }
        Ok(())
    }

    pub fn expired(&self) -> bool {
        self.expired
    }

    pub fn countdown(&self) -> Option<String> {
        let left = self.state.remaining(Instant::now(), SystemTime::now())?;
        let secs = left.as_secs() + u64::from(left.subsec_nanos() != 0);
        Some(format!(
            "{:02}:{:02}:{:02}",
            secs / 3600,
            (secs / 60) % 60,
            secs % 60
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_and_absolute_deadlines_use_independent_clocks() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let minute = Duration::from_secs(60);
        let fixed = State::Fixed(now + minute);
        let until = State::Until(wall + minute);
        assert_eq!(fixed.remaining(now, wall + minute), Some(minute));
        assert_eq!(until.remaining(now, wall + minute), Some(Duration::ZERO));
        assert_eq!(fixed.remaining(now + minute, wall), Some(Duration::ZERO));
        assert_eq!(until.remaining(now + minute, wall), Some(minute));
    }
}
