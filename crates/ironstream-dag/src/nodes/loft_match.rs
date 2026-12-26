//! Closed loft sections, sampled alike.
//!
//! A loft joins point j of one section to point j of the next, so matching
//! points have to sit at the same index. Curves are sampled where they bend
//! (`spline_span_steps`, `MeshParams::segs_for`), and one section seldom bends
//! exactly like the next: left alone, the k-th point of one airfoil lies on
//! another span than the k-th point of its neighbour and the skin shears
//! between them. Here every section keeps its own curves, but each pair of
//! matching pieces (an edge, or one span of a spline) gets the same number of
//! segments: the most any section asks for.

use std::f64::consts::PI;

use ironstream::prelude::*;

use super::geom_helpers::{bezier2, discretize_arc, CurveKind, LoopCurve};
use crate::state::{Curve2, State, P2};

/// One piece of a section outline.
#[derive(Clone, Copy, Debug)]
enum Shape {
    Line(P2, P2),
    /// From, to, sagitta (see `Curve2::Arc`).
    Arc(P2, P2, f64),
    /// Cubic Bezier span of a spline.
    Span([P2; 4]),
    /// A whole ellipse (or circle): centre and the two half axes.
    Ellipse(P2, f64, f64),
}

#[derive(Clone, Copy, Debug)]
struct Piece {
    shape: Shape,
    /// Segments it gets on its own.
    steps: usize,
    reversed: bool,
    /// The curve of the outline it is part of (a spline has many spans).
    curve: u32,
}

impl Piece {
    fn new(shape: Shape, steps: usize) -> Self {
        Piece {
            shape,
            steps: steps.max(1),
            reversed: false,
            curve: 0,
        }
    }

    fn of(self, curve: usize) -> Self {
        Piece {
            curve: curve as u32,
            ..self
        }
    }

    fn loop_curve(&self) -> LoopCurve {
        let kind = match self.shape {
            Shape::Line(..) => CurveKind::Line,
            Shape::Arc(..) => CurveKind::Arc,
            Shape::Span(_) | Shape::Ellipse(..) => CurveKind::Free,
        };
        LoopCurve { id: self.curve, kind }
    }

    fn at(&self, t: f64) -> P2 {
        let t = if self.reversed { 1.0 - t } else { t };
        match self.shape {
            Shape::Line(a, b) => P2 {
                x: a.x + (b.x - a.x) * t,
                y: a.y + (b.y - a.y) * t,
            },
            Shape::Arc(a, b, h) => arc_point(a, b, h, t),
            Shape::Span([c0, c1, c2, c3]) => bezier2(c0, c1, c2, c3, t),
            Shape::Ellipse(c, a, b) => {
                let w = 2.0 * PI * t;
                P2 {
                    x: c.x + a * w.cos(),
                    y: c.y + b * w.sin(),
                }
            }
        }
    }
}

/// The point `t` of the way along the arc a -> b with sagitta `h`, positive to
/// the left of the chord.
fn arc_point(a: P2, b: P2, h: f64, t: f64) -> P2 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let c = dx.hypot(dy);
    let r = (c * c / 4.0 + h * h) / (2.0 * h);
    let (px, py) = (-dy / c, dx / c);
    let (cx, cy) = (
        (a.x + b.x) / 2.0 + px * (h - r),
        (a.y + b.y) / 2.0 + py * (h - r),
    );
    let (sn, cs) = (-4.0 * (2.0 * h / c).atan() * t).sin_cos();
    let (ux, uy) = (a.x - cx, a.y - cy);
    P2 {
        x: cx + ux * cs - uy * sn,
        y: cy + ux * sn + uy * cs,
    }
}

/// The outline of a closed shape, piece by piece; `None` for a shape that is
/// only known as points.
fn pieces(state: &State, shape_id: &str) -> Option<Vec<Piece>> {
    let point = |id: &String| state.points2d.get(id).copied();
    let number = |id: &Option<String>| id.as_ref().and_then(|i| state.numbers.get(i).copied());
    let centre = |id: &Option<String>| id.as_ref().and_then(point).unwrap_or(P2 { x: 0.0, y: 0.0 });
    if let Some(profile) = state.profiles.get(shape_id) {
        if let Some(ids) = &profile.explicit_points {
            let p: Vec<P2> = ids.iter().filter_map(point).collect();
            return Some(
                (0..p.len())
                    .map(|i| Piece::new(Shape::Line(p[i], p[(i + 1) % p.len()]), 1).of(i))
                    .collect(),
            );
        }
        let mut out = Vec::new();
        for (k, c) in profile.curves.iter().enumerate() {
            match c {
                Curve2::Line { p1, p2 } => {
                    out.push(Piece::new(Shape::Line(point(p1)?, point(p2)?), 1).of(k))
                }
                Curve2::Arc { p1, p2, bulge } => {
                    let (a, b) = (point(p1)?, point(p2)?);
                    out.push(if bulge.abs() > 1e-9 {
                        let inner = discretize_arc(a, b, *bulge, &state.mesh_params).len();
                        Piece::new(Shape::Arc(a, b, *bulge), inner + 1).of(k)
                    } else {
                        Piece::new(Shape::Line(a, b), 1).of(k)
                    });
                }
                Curve2::Poly { spans, .. } => {
                    if spans.is_empty() {
                        return None;
                    }
                    out.extend(
                        spans
                            .iter()
                            .map(|s| Piece::new(Shape::Span(s.ctrl), s.steps).of(k)),
                    );
                }
            }
        }
        return Some(out);
    }
    let (c, a, b) = if let Some((c, r)) = state.circles.get(shape_id) {
        (centre(c), number(r)?, number(r)?)
    } else {
        let (c, a, b) = state.ellipses.get(shape_id)?;
        (centre(c), number(a)?, number(b)?)
    };
    (a > 0.0 && b > 0.0).then(|| {
        vec![Piece::new(
            Shape::Ellipse(c, a, b),
            state.mesh_params.segs_for(a.max(b)),
        )]
    })
}

/// One section: its pieces and where its plane is.
struct Section {
    pieces: Vec<Piece>,
    plane: Trsf,
}

impl Section {
    fn at(&self, i: usize, t: f64) -> Pnt {
        let p = self.pieces[i].at(t);
        self.plane.apply_point(Pnt::new(p.x, p.y, 0.0))
    }

    fn sampled(&self, steps: &[usize]) -> Vec<Pnt> {
        (0..self.pieces.len())
            .flat_map(|i| (0..steps[i]).map(move |s| self.at(i, s as f64 / steps[i] as f64)))
            .collect()
    }

    fn own(&self) -> Vec<Pnt> {
        self.sampled(&self.pieces.iter().map(|p| p.steps).collect::<Vec<_>>())
    }

    /// The outline drawn the other way round, from the same first point.
    fn reverse(&mut self) {
        self.pieces.reverse();
        for p in &mut self.pieces {
            p.reversed = !p.reversed;
        }
    }
}

fn centre(pts: &[Pnt]) -> Pnt {
    pts.iter().fold(Pnt::origin(), |a, p| a + *p) * (1.0 / pts.len() as f64)
}

/// The section loops with matching points at the same index, all turning the
/// same way about the loft. `None` when there is nothing to do (every section
/// is already sampled alike) or no piece-to-piece match (sections drawn with
/// different numbers of pieces). With them, the curve each edge of the first
/// loop samples.
pub fn matched_loops(
    state: &State,
    sections: &[(String, Trsf)],
) -> Option<(Vec<Vec<Pnt>>, Vec<LoopCurve>)> {
    let mut secs: Vec<Section> = sections
        .iter()
        .map(|(id, plane)| {
            Some(Section {
                pieces: pieces(state, id)?,
                plane: *plane,
            })
        })
        .collect::<Option<_>>()?;
    let n = secs.first()?.pieces.len();
    if n == 0 || secs.len() < 2 || secs.iter().any(|s| s.pieces.len() != n) {
        return None;
    }

    // turn every section the same way about its local loft direction
    let own: Vec<Vec<Pnt>> = secs.iter().map(Section::own).collect();
    if own.iter().any(|l| l.len() < 3) {
        return None;
    }
    let mid: Vec<Pnt> = own.iter().map(|l| centre(l)).collect();
    for i in 0..secs.len() {
        let (a, b) = if i + 1 < secs.len() {
            (i, i + 1)
        } else {
            (i - 1, i)
        };
        let mut along = mid[b] - mid[a];
        if along.norm() < 1e-12 {
            along = super::newell(&own[0]);
        }
        if super::newell(&own[i]).dot(along) < 0.0 {
            secs[i].reverse();
        }
    }

    // start each section at the piece that best matches the one before; a
    // start that pairs a line with a line and a curve with a curve wins
    for i in 1..secs.len() {
        let starts = |s: &Section| -> Vec<Pnt> { (0..n).map(|j| s.at(j, 0.0)).collect() };
        let (prev, cur) = (starts(&secs[i - 1]), starts(&secs[i]));
        let (cp, cc) = (centre(&prev), centre(&cur));
        let unlike = |sh: usize| {
            (0..n)
                .filter(|&j| {
                    let (a, b) = (&secs[i].pieces[(j + sh) % n], &secs[i - 1].pieces[j]);
                    std::mem::discriminant(&a.shape) != std::mem::discriminant(&b.shape)
                })
                .count()
        };
        let far = |sh: usize| -> f64 {
            (0..n)
                .map(|j| {
                    let v = (cur[(j + sh) % n] - cc) - (prev[j] - cp);
                    v.dot(v)
                })
                .sum()
        };
        let best = (0..n)
            .map(|sh| (unlike(sh), far(sh), sh))
            .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))?;
        secs[i].pieces.rotate_left(best.2);
    }

    let steps: Vec<usize> = (0..n)
        .map(|j| secs.iter().map(|s| s.pieces[j].steps).max().unwrap_or(1))
        .collect();
    let alike = secs
        .iter()
        .all(|s| s.pieces.iter().zip(&steps).all(|(p, m)| p.steps == *m));
    (!alike).then(|| {
        let curves = secs[0].pieces.iter().zip(&steps);
        (
            secs.iter().map(|s| s.sampled(&steps)).collect(),
            curves.flat_map(|(p, m)| std::iter::repeat(p.loop_curve()).take(*m)).collect(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_arc_runs_through_its_ends_and_apex() {
        let (a, b) = (P2 { x: 1.0, y: 2.0 }, P2 { x: 5.0, y: 2.0 });
        // sagitta to the left of a -> b, minor, half and major arcs, both sides
        for h in [0.3, 2.0, 5.0, -0.3, -2.0, -5.0] {
            for (t, x, y) in [(0.0, 1.0, 2.0), (0.5, 3.0, 2.0 + h), (1.0, 5.0, 2.0)] {
                let p = arc_point(a, b, h, t);
                assert!((p.x - x).hypot(p.y - y) < 1e-9, "h {h} t {t}: {p:?}");
            }
        }
    }
}
