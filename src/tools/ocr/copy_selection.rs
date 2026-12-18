use std::time::{Duration, Instant};

pub(super) fn extract_copy_text(full: &[u16], start: usize, end: usize) -> Vec<u16> {
    let full = full.strip_suffix(&[0]).unwrap_or(full);
    let (start, end) = (start.min(full.len()), end.min(full.len()));
    let selection = if start < end { &full[start..end] } else { full };
    selection.iter().copied().chain(Some(0)).collect()
}

#[derive(Default)]
pub(super) enum CopyState<R> {
    #[default]
    Idle,
    Writing(R),
    Feedback(Instant),
}

impl<R> CopyState<R> {
    pub(super) fn writing(&self) -> Option<&R> {
        match self {
            Self::Writing(receipt) => Some(receipt),
            _ => None,
        }
    }

    pub(super) fn feedback(&self) -> Option<Instant> {
        match self {
            Self::Feedback(at) => Some(*at),
            _ => None,
        }
    }

    pub(super) fn complete(&mut self, now: Instant) {
        *self = Self::Feedback(now);
    }

    pub(super) fn expire(&mut self, now: Instant) -> bool {
        if self
            .feedback()
            .is_some_and(|at| now.duration_since(at) >= Duration::from_millis(1500))
        {
            *self = Self::Idle;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_utf16_offsets_including_crlf_and_surrogates() {
        let text = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let full = text("A甲\r\n🙂B");
        assert_eq!(extract_copy_text(&full, 1, 6), text("甲\r\n🙂"));
        assert_eq!(extract_copy_text(&full, 6, 100), text("B"));
        assert_eq!(extract_copy_text(&full, 1, 1), full);
        assert_eq!(extract_copy_text(&full, 100, 102), full);
        assert_eq!(extract_copy_text(&[], 0, 0), vec![0]);
    }

    #[test]
    fn a_second_copy_can_replace_feedback_and_restart_the_clock() {
        let at = Instant::now();
        let mut copy = CopyState::Writing(1);
        assert_eq!(copy.writing(), Some(&1));
        copy.complete(at);
        assert_eq!(copy.writing(), None);
        copy = CopyState::Writing(2);
        assert!(!copy.expire(at + Duration::from_secs(2)));
        copy.complete(at + Duration::from_secs(1));
        assert!(!copy.expire(at + Duration::from_secs(2)));
        assert!(copy.expire(at + Duration::from_millis(2500)));
    }
}
