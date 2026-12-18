use std::f32::consts::TAU;

#[derive(Clone, Copy)]
pub(crate) enum Stroke {
    Line((f32, f32), (f32, f32)),
    Circle((f32, f32), f32),
    // Angles increase clockwise in screen coordinates. The sweep may cross ±π.
    Arc((f32, f32), f32, f32, f32),
}

impl Stroke {
    /// Distance to the stroke's centerline, before applying the stroke width.
    pub(crate) fn distance(self, (x, y): (f32, f32)) -> f32 {
        match self {
            Self::Line((ax, ay), (bx, by)) => {
                let (dx, dy) = (bx - ax, by - ay);
                let (px, py) = (x - ax, y - ay);
                let length_squared = dx * dx + dy * dy;
                let t = if length_squared == 0. {
                    0.
                } else {
                    ((px * dx + py * dy) / length_squared).clamp(0., 1.)
                };
                (px - t * dx).hypot(py - t * dy)
            }
            Self::Circle((cx, cy), radius) => ((x - cx).hypot(y - cy) - radius).abs(),
            Self::Arc((cx, cy), radius, start, end) => {
                let (px, py) = (x - cx, y - cy);
                let sweep = end - start;
                let angle = (py.atan2(px) - start).rem_euclid(TAU);
                if sweep.abs() >= TAU || angle <= sweep.rem_euclid(TAU) {
                    return (px.hypot(py) - radius).abs();
                }
                let endpoint_distance = |theta: f32| {
                    let (sin, cos) = theta.sin_cos();
                    (px - radius * cos).hypot(py - radius * sin)
                };
                endpoint_distance(start).min(endpoint_distance(end))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::{FRAC_PI_2, PI};
    use Stroke::*;

    fn assert_distance(stroke: Stroke, point: (f32, f32), expected: f32) {
        let actual = stroke.distance(point);
        assert!((actual - expected).abs() < 1e-5, "{actual} != {expected}");
    }

    #[test]
    fn line_distance_clamps_to_round_caps() {
        let line = Line((1., 2.), (5., 2.));
        assert_distance(line, (3., 5.), 3.);
        assert_distance(line, (8., 6.), 5.);
        assert_distance(Line((1., 2.), (1., 2.)), (4., 6.), 5.);
    }

    #[test]
    fn circle_distance_is_radial_inside_and_outside() {
        let circle = Circle((2., -3.), 5.);
        assert_distance(circle, (5., 1.), 0.);
        assert_distance(circle, (2., -2.), 4.);
        assert_distance(circle, (8., 5.), 5.);
    }

    #[test]
    fn arc_uses_radial_distance_in_sweep_and_round_caps_outside() {
        let arc = Arc((2., 3.), 5., 0., FRAC_PI_2);
        assert_distance(arc, (5., 7.), 0.);
        assert_distance(arc, (3.5, 5.), 2.5);
        assert_distance(arc, (8., 11.), 5.);
        assert_distance(arc, (7., 3.), 0.);
        assert_distance(arc, (2., 8.), 0.);
        assert_distance(arc, (7., 0.), 3.);
        assert_distance(arc, (-2., 8.), 4.);
    }

    #[test]
    fn arc_crosses_the_pi_boundary() {
        let start = 3. * PI / 4.;
        let end = -start;
        for arc in [
            Arc((0., 0.), 4., start, end),
            Arc((0., 0.), 4., start, end + TAU),
        ] {
            for angle in [start, 7. * PI / 8., PI, -7. * PI / 8., end] {
                assert_distance(arc, (4. * angle.cos(), 4. * angle.sin()), 0.);
            }
            assert_distance(arc, (4., 0.), (32. + 16. * 2_f32.sqrt()).sqrt());
        }
    }
}
