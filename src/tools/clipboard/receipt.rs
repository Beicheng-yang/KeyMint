use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const CHANGED: &str = "剪贴板已被其他应用更新。";

pub(super) fn confirm(
    self_sequence: &AtomicU64,
    locked: u32,
    after: u32,
    token: [u8; 8],
    verify: impl FnOnce() -> Option<(u32, [u8; 8])>,
) -> Result<u32, String> {
    let confirmed = if locked == after {
        after
    } else {
        let (sequence, actual_token) = verify().ok_or(CHANGED)?;
        if actual_token != token {
            return Err(CHANGED.into());
        }
        sequence
    };
    self_sequence.store(u64::from(confirmed), Ordering::Release);
    Ok(confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: [u8; 8] = 42_u64.to_le_bytes();

    #[test]
    fn unchanged_sequence_needs_no_reopen() {
        let own = AtomicU64::new(12);
        assert_eq!(
            confirm(&own, 15, 15, TOKEN, || panic!("unexpected reopen")),
            Ok(15)
        );
        assert_eq!(own.load(Ordering::Acquire), 15);
    }

    #[test]
    fn close_can_advance_the_sequence_of_the_verified_write() {
        let own = AtomicU64::new(12);
        assert_eq!(confirm(&own, 15, 16, TOKEN, || Some((16, TOKEN))), Ok(16));
        assert_eq!(own.load(Ordering::Acquire), 16);
    }

    #[test]
    fn a_replaced_write_does_not_claim_the_external_sequence() {
        let own = AtomicU64::new(12);
        assert_eq!(
            confirm(&own, 15, 17, TOKEN, || Some((17, 43_u64.to_le_bytes()))),
            Err(CHANGED.into())
        );
        assert_eq!(confirm(&own, 15, 17, TOKEN, || None), Err(CHANGED.into()));
        assert_eq!(own.load(Ordering::Acquire), 12);
    }
}
