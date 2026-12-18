use std::time::{Duration, Instant};

pub(super) type Point = (i32, i32);
pub(super) const DWELL: Duration = Duration::from_millis(280);

#[derive(Default)]
pub(super) struct Hover {
    anchor: Option<Point>,
    previous: Option<Point>,
    keyboard: Option<Point>,
    pending: Option<(usize, Instant)>,
}

impl Hover {
    pub(super) fn reset_rows(&mut self) {
        *self = Self { keyboard: self.keyboard, ..Self::default() };
    }

    pub(super) fn keyboard(&mut self, point: Point) {
        *self = Self {
            keyboard: Some(point),
            ..Self::default()
        };
    }

    pub(super) fn update(
        &mut self,
        point: Point,
        row: Option<usize>,
        current: Option<usize>,
        edge: [Point; 2],
        now: Instant,
    ) -> Option<usize> {
        if let Some((x, y)) = self.keyboard {
            let dx = i64::from(point.0) - i64::from(x);
            let dy = i64::from(point.1) - i64::from(y);
            if dx.abs() <= 3 && dy.abs() <= 3 && dx * dx + dy * dy <= 9 {
                return None;
            }
            self.keyboard = None;
        }
        let previous = self.previous.replace(point);
        let Some(row) = row else {
            self.pending = None;
            self.anchor = None;
            return None;
        };
        if Some(row) == current {
            self.anchor = Some(point);
            self.pending = None;
            return None;
        }
        if previous.is_some_and(|prev| point.0 >= prev.0)
            && self
                .anchor
                .is_some_and(|anchor| in_cone(anchor, edge, point))
        {
            if !self.pending.is_some_and(|(held, _)| held == row) {
                self.pending = Some((row, now + DWELL));
            }
            return None;
        }
        self.anchor = Some(point);
        self.pending = None;
        Some(row)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, time)| time)
    }

    pub(super) fn confirm(&mut self, now: Instant) -> Option<usize> {
        let (row, deadline) = self.pending?;
        if now < deadline {
            return None;
        }
        self.pending = None;
        self.anchor = self.previous;
        Some(row)
    }
}

fn in_cone(a: Point, [t, b]: [Point; 2], p: Point) -> bool {
    fn cross(a: Point, b: Point, p: Point) -> i64 {
        let diff = |lhs, rhs| i64::from(lhs) - i64::from(rhs);
        diff(b.0, a.0) * diff(p.1, a.1) - diff(b.1, a.1) * diff(p.0, a.0)
    }
    a.0 < t.0 && cross(a, t, p) >= 0 && cross(t, b, p) >= 0 && cross(b, a, p) >= 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: [Point; 2] = [(336, 80), (336, 456)];

    #[test]
    fn holds_diagonal_until_dwell_deadline() {
        let now = Instant::now();
        let mut hover = Hover::default();
        hover.update((100, 150), Some(1), Some(1), EDGE, now);
        assert_eq!(hover.update((190, 195), Some(2), Some(1), EDGE, now), None);
        assert_eq!(hover.deadline(), Some(now + DWELL));
        assert_eq!(hover.confirm(now + Duration::from_millis(279)), None);
        assert_eq!(hover.confirm(now + DWELL), Some(2));
        assert_eq!(hover.deadline(), None);
    }

    #[test]
    fn changes_immediately_when_moving_vertically() {
        let now = Instant::now();
        let mut hover = Hover::default();
        hover.update((100, 150), Some(1), Some(1), EDGE, now);
        assert_eq!(
            hover.update((100, 195), Some(2), Some(1), EDGE, now),
            Some(2)
        );
    }

    #[test]
    fn keyboard_retains_selection_until_pointer_moves_past_three_pixels() {
        let now = Instant::now();
        let mut hover = Hover::default();
        hover.keyboard((100, 150));
        hover.reset_rows();
        assert_eq!(hover.update((103, 150), Some(1), Some(2), EDGE, now), None);
        assert_eq!(
            hover.update((104, 150), Some(1), Some(2), EDGE, now),
            Some(1)
        );
    }
}
