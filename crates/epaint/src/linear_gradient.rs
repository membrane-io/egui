//! A linear color ramp along a line in 2D.

use ecolor::Color32;
use emath::{Pos2, Rect, Vec2, vec2};

/// A linear gradient: colors along the line from [`Self::start`] to [`Self::end`].
///
/// `start` and `end` use the same coordinate space as the path points (egui logical points in the
/// paint / layer space). They are the geometric ends of the ramp (`t = 0` and `t = 1`), not extra
/// color stops. Any angle works: set `start` and `end`, or build the line with
/// [`Self::across_rect`].
///
/// Sampling at the mesh vertices is exact for two stops. For three or more stops, the tessellator
/// clips the fill into one polygon per stop band and paints each band with a two-stop ramp, so a
/// triangle never crosses a stop.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct LinearGradient {
    /// Position of `t = 0`, in the same space as the path points.
    pub start: Pos2,
    /// Position of `t = 1`, in the same space as the path points.
    pub end: Pos2,
    /// Color stops. Each `t` is in `0..=1`. The list must be sorted by `t` and must hold at least
    /// two stops.
    pub stops: Vec<(f32, Color32)>,
}

impl LinearGradient {
    /// Builds a gradient with the given endpoints and stops.
    ///
    /// `# Panics`
    /// Panics when `stops` has fewer than two entries.
    #[inline]
    pub fn new(start: Pos2, end: Pos2, stops: impl Into<Vec<(f32, Color32)>>) -> Self {
        let stops = stops.into();
        assert!(
            stops.len() >= 2,
            "A linear gradient needs at least two color stops"
        );
        Self { start, end, stops }
    }

    /// Two-stop gradient from `start` to `end`.
    #[inline]
    pub fn from_to(start: Pos2, end: Pos2, from: Color32, to: Color32) -> Self {
        Self::new(start, end, vec![(0.0, from), (1.0, to)])
    }

    /// Gradient line that covers `rect`, in the CSS angle convention.
    ///
    /// `angle_radians` uses CSS degrees converted to radians: `0` points up, and a positive angle
    /// turns clockwise. The first stop sits on the side opposite the angle.
    pub fn across_rect(rect: Rect, angle_radians: f32, stops: impl Into<Vec<(f32, Color32)>>) -> Self {
        let dir = vec2(angle_radians.sin(), -angle_radians.cos());
        let center = rect.center();
        let mut extent = 0.0_f32;
        for corner in [
            rect.left_top(),
            rect.right_top(),
            rect.left_bottom(),
            rect.right_bottom(),
        ] {
            extent = extent.max((corner - center).dot(dir).abs());
        }
        // A zero-size rect still needs a non-zero line so `sample` does not divide by zero.
        let extent = extent.max(1e-6);
        Self::new(center - dir * extent, center + dir * extent, stops)
    }

    /// Color at `pos`. Positions past the ends use the nearest stop (pad).
    pub fn sample(&self, pos: Pos2) -> Color32 {
        let delta: Vec2 = self.end - self.start;
        let len_sq = delta.length_sq();
        let t = if len_sq <= 1e-12 {
            0.0
        } else {
            ((pos - self.start).dot(delta) / len_sq).clamp(0.0, 1.0)
        };
        sample_stops(&self.stops, t)
    }

    /// Whether the tessellator must clip the fill into stop bands.
    #[inline]
    pub fn needs_band_fill(&self) -> bool {
        self.stops.len() > 2
    }

    /// Clips `polygon` to each stop band and builds a two-stop gradient for that band.
    ///
    /// Each band is the part of the polygon where the gradient parameter lies between two
    /// consecutive stops. A triangle inside one band only lerps those two stop colors.
    pub fn fill_bands(&self, polygon: &[Pos2]) -> Vec<(Vec<Pos2>, LinearGradient)> {
        if polygon.len() < 3 || self.stops.len() < 2 {
            return Vec::new();
        }
        if self.stops.len() == 2 {
            return vec![(polygon.to_vec(), self.clone())];
        }

        let delta = self.end - self.start;
        let len_sq = delta.length_sq().max(1e-12);
        let mut bands = Vec::with_capacity(self.stops.len() - 1);
        for pair in self.stops.windows(2) {
            let (t0, c0) = pair[0];
            let (t1, c1) = pair[1];
            if (t1 - t0).abs() <= 1e-12 {
                continue;
            }
            let clipped = clip_polygon_to_t_range(polygon, self.start, delta, len_sq, t0, t1);
            if clipped.len() < 3 {
                continue;
            }
            let band_start = self.start + delta * t0;
            let band_end = self.start + delta * t1;
            bands.push((clipped, Self::from_to(band_start, band_end, c0, c1)));
        }
        bands
    }
}

fn sample_stops(stops: &[(f32, Color32)], t: f32) -> Color32 {
    if t <= stops[0].0 {
        return stops[0].1;
    }
    let last = stops.len() - 1;
    if t >= stops[last].0 {
        return stops[last].1;
    }
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let span = t1 - t0;
            let u = if span <= 1e-12 {
                0.0
            } else {
                (t - t0) / span
            };
            return lerp_color(c0, c1, u);
        }
    }
    stops[last].1
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let s = 1.0 - t;
    Color32::from_rgba_premultiplied(
        (a.r() as f32 * s + b.r() as f32 * t).round() as u8,
        (a.g() as f32 * s + b.g() as f32 * t).round() as u8,
        (a.b() as f32 * s + b.b() as f32 * t).round() as u8,
        (a.a() as f32 * s + b.a() as f32 * t).round() as u8,
    )
}

fn gradient_t(pos: Pos2, start: Pos2, delta: Vec2, len_sq: f32) -> f32 {
    (pos - start).dot(delta) / len_sq
}

/// Sutherland–Hodgman clip: keeps the side where `t >= t_min`.
fn clip_polygon_t_ge(polygon: &[Pos2], start: Pos2, delta: Vec2, len_sq: f32, t_min: f32) -> Vec<Pos2> {
    clip_polygon(polygon, |p| gradient_t(p, start, delta, len_sq) >= t_min - 1e-6, |a, b| {
        let ta = gradient_t(a, start, delta, len_sq);
        let tb = gradient_t(b, start, delta, len_sq);
        let u = (t_min - ta) / (tb - ta);
        a + (b - a) * u
    })
}

/// Sutherland–Hodgman clip: keeps the side where `t <= t_max`.
fn clip_polygon_t_le(polygon: &[Pos2], start: Pos2, delta: Vec2, len_sq: f32, t_max: f32) -> Vec<Pos2> {
    clip_polygon(polygon, |p| gradient_t(p, start, delta, len_sq) <= t_max + 1e-6, |a, b| {
        let ta = gradient_t(a, start, delta, len_sq);
        let tb = gradient_t(b, start, delta, len_sq);
        let u = (t_max - ta) / (tb - ta);
        a + (b - a) * u
    })
}

fn clip_polygon_to_t_range(
    polygon: &[Pos2],
    start: Pos2,
    delta: Vec2,
    len_sq: f32,
    t_min: f32,
    t_max: f32,
) -> Vec<Pos2> {
    let clipped = clip_polygon_t_ge(polygon, start, delta, len_sq, t_min);
    clip_polygon_t_le(&clipped, start, delta, len_sq, t_max)
}

fn clip_polygon(
    polygon: &[Pos2],
    inside: impl Fn(Pos2) -> bool,
    intersect: impl Fn(Pos2, Pos2) -> Pos2,
) -> Vec<Pos2> {
    if polygon.len() < 3 {
        return Vec::new();
    }
    let mut output = Vec::with_capacity(polygon.len() + 2);
    let mut prev = polygon[polygon.len() - 1];
    let mut prev_in = inside(prev);
    for &curr in polygon {
        let curr_in = inside(curr);
        if curr_in {
            if !prev_in {
                output.push(intersect(prev, curr));
            }
            output.push(curr);
        } else if prev_in {
            output.push(intersect(prev, curr));
        }
        prev = curr;
        prev_in = curr_in;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use emath::pos2;

    #[test]
    fn a_two_stop_gradient_matches_the_endpoints_and_the_midpoint() {
        let g = LinearGradient::from_to(
            pos2(0.0, 0.0),
            pos2(10.0, 0.0),
            Color32::RED,
            Color32::BLUE,
        );
        assert_eq!(g.sample(pos2(0.0, 0.0)), Color32::RED);
        assert_eq!(g.sample(pos2(10.0, 0.0)), Color32::BLUE);
        let mid = g.sample(pos2(5.0, 0.0));
        assert!(mid.r() > 100 && mid.b() > 100, "midpoint mixes red and blue: {mid:?}");
    }

    #[test]
    fn across_rect_zero_degrees_runs_bottom_to_top() {
        // CSS 0deg: first stop at the bottom, last stop at the top (y decreases upward).
        let rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 20.0));
        let g = LinearGradient::across_rect(
            rect,
            0.0,
            vec![(0.0, Color32::RED), (1.0, Color32::BLUE)],
        );
        assert_eq!(g.sample(pos2(5.0, 20.0)), Color32::RED, "bottom");
        assert_eq!(g.sample(pos2(5.0, 0.0)), Color32::BLUE, "top");
    }

    #[test]
    fn across_rect_accepts_an_arbitrary_angle() {
        let rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 100.0));
        let g = LinearGradient::across_rect(
            rect,
            std::f32::consts::FRAC_PI_4,
            vec![(0.0, Color32::WHITE), (1.0, Color32::BLACK)],
        );
        assert_ne!(g.start, g.end);
        assert!(g.sample(g.start).r() >= 250);
        assert!(g.sample(g.end).r() <= 5);
    }

    #[test]
    fn a_half_plane_clip_keeps_the_right_half_of_a_rect() {
        let poly = vec![
            pos2(0.0, 0.0),
            pos2(10.0, 0.0),
            pos2(10.0, 4.0),
            pos2(0.0, 4.0),
        ];
        let start = pos2(0.0, 2.0);
        let delta = vec2(10.0, 0.0);
        let clipped = clip_polygon_t_ge(&poly, start, delta, 100.0, 0.5);
        assert!(clipped.len() >= 3);
        for p in &clipped {
            assert!(
                gradient_t(*p, start, delta, 100.0) >= 0.5 - 1e-4,
                "point {p:?} left of the clip line"
            );
        }
        let xs: Vec<f32> = clipped.iter().map(|p| p.x).collect();
        assert!(xs.iter().any(|x| (*x - 5.0).abs() < 1e-3), "clip inserts x=5: {xs:?}");
        assert!(xs.iter().any(|x| (*x - 10.0).abs() < 1e-3), "keeps the right edge: {xs:?}");
    }

    #[test]
    fn fill_bands_split_a_rect_into_one_polygon_per_stop_pair() {
        let rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 20.0));
        let poly = vec![
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
        ];
        let g = LinearGradient::across_rect(
            rect,
            90.0_f32.to_radians(),
            vec![
                (0.0, Color32::RED),
                (0.5, Color32::GREEN),
                (1.0, Color32::BLUE),
            ],
        );
        let bands = g.fill_bands(&poly);
        assert_eq!(bands.len(), 2, "two stop pairs → two bands: {}", bands.len());
        for (poly, band) in &bands {
            assert!(poly.len() >= 3);
            assert_eq!(band.stops.len(), 2);
        }
        // Left band stays in x <= ~50; right band in x >= ~50.
        let left_max_x = bands[0]
            .0
            .iter()
            .map(|p| p.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let right_min_x = bands[1]
            .0
            .iter()
            .map(|p| p.x)
            .fold(f32::INFINITY, f32::min);
        assert!(left_max_x <= 50.0 + 1e-2, "left band max x {left_max_x}");
        assert!(right_min_x >= 50.0 - 1e-2, "right band min x {right_min_x}");
    }
}
