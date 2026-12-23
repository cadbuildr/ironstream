//! Construction geometry and sketch previews for a viewer: the frames and
//! planes of the DAG (world placement, name, display flag) and, when the DAG's
//! root is a `Sketch`, a 2D SVG preview of each of its shapes.
//!
//! This is what the replicad viewer adapter emits next to the meshes
//! (`constructionElementsStore` and the `svg` store entries), produced from
//! the same walk state, so nothing is rebuilt. Read-only: it never changes a
//! compile's geometry.

use crate::dag::{dep_id, dep_ids, CompilerInputDag};
use crate::state::{Curve2, State, P2};
use ironstream::gp::Trsf;

/// A `Frame` node: its world placement (part frames chain through
/// `top_frame`, as in replicad's `TFManager`).
#[derive(Clone, Debug)]
pub struct FrameInfo {
    pub id: String,
    /// The `name` string parameter (None when the node has none).
    pub name: Option<String>,
    /// The `top_frame` dependency, when it resolved to a frame.
    pub parent_id: Option<String>,
    /// Local -> world.
    pub transform: Trsf,
    pub display: bool,
}

/// A `Plane` node: the frame it lies in, and that frame's world placement.
#[derive(Clone, Debug)]
pub struct PlaneInfo {
    pub id: String,
    pub name: Option<String>,
    pub frame_id: Option<String>,
    /// The plane's frame, local -> world.
    pub transform: Trsf,
    pub display: bool,
}

/// One sketch element (a closed or open shape) as SVG.
#[derive(Clone, Debug)]
pub struct SketchElementPreview {
    /// The element's node id and type name.
    pub id: String,
    pub type_name: String,
    /// SVG path data in replicad's convention: sketch-local coordinates with
    /// Y mirrored (`-y`), one `d` string per loop.
    pub paths: Vec<String>,
    /// Sketch-local bounds `[xmin, ymin, xmax, ymax]` (not mirrored).
    pub bounds: [f64; 4],
    /// replicad's `toSVGViewBox()`: the mirrored bounds plus a 1 unit margin.
    pub viewbox: String,
}

/// A sketch's shapes, in its `elements` order (points and lone lines/arcs
/// are construction helpers and draw nothing, as in replicad).
#[derive(Clone, Debug)]
pub struct SketchPreview {
    pub id: String,
    /// The sketch plane, local -> world.
    pub plane: Trsf,
    pub elements: Vec<SketchElementPreview>,
}

/// Everything a viewer draws besides the part meshes.
#[derive(Clone, Debug, Default)]
pub struct Construction {
    /// In walk order (a parent before its children).
    pub frames: Vec<FrameInfo>,
    pub planes: Vec<PlaneInfo>,
    /// The root sketch, when the DAG's root is a `Sketch`.
    pub sketches: Vec<SketchPreview>,
}

/// Collects the construction geometry of a finished walk.
pub fn collect(input: &CompilerInputDag, state: &State) -> Construction {
    let names = input.type_names();
    let mut out = Construction::default();
    let string_of = |deps: &serde_json::Value, key: &str| {
        dep_id(deps, key).and_then(|s| state.strings.get(&s).cloned())
    };
    let bool_of = |deps: &serde_json::Value, key: &str| {
        dep_id(deps, key)
            .and_then(|b| state.bools.get(&b).copied())
            .unwrap_or(false)
    };
    for id in input.topo_order() {
        let Some(node) = input.node(id) else {
            continue;
        };
        match input.type_name(node, &names).as_ref() {
            "Frame" => {
                let Some(t) = state.frames.get(id) else {
                    continue;
                };
                out.frames.push(FrameInfo {
                    id: id.to_string(),
                    name: string_of(&node.deps, "name"),
                    parent_id: dep_id(&node.deps, "top_frame")
                        .filter(|p| state.frames.contains_key(p)),
                    transform: *t,
                    display: bool_of(&node.deps, "display"),
                });
            }
            "Plane" => {
                let Some(t) = state.planes.get(id) else {
                    continue;
                };
                out.planes.push(PlaneInfo {
                    id: id.to_string(),
                    name: string_of(&node.deps, "name"),
                    frame_id: dep_id(&node.deps, "frame"),
                    transform: *t,
                    display: bool_of(&node.deps, "display"),
                });
            }
            _ => {}
        }
    }
    let root = &input.root_node_id;
    if let Some(node) = input.node(root) {
        if input.type_name_of(node, &names) == "Sketch" {
            if let Some(p) = sketch_preview(input, state, root) {
                out.sketches.push(p);
            }
        }
    }
    out
}

/// The SVG preview of one sketch (any sketch of the walk, not only the root).
pub fn sketch_preview(
    input: &CompilerInputDag,
    state: &State,
    sketch_id: &str,
) -> Option<SketchPreview> {
    let node = input.node(sketch_id)?;
    let plane = dep_id(&node.deps, "plane")
        .and_then(|p| state.planes.get(&p).copied())
        .unwrap_or_else(Trsf::identity);
    let elements = dep_ids(&node.deps, "elements")
        .iter()
        .filter_map(|e| element_preview(state, e))
        .collect();
    Some(SketchPreview {
        id: sketch_id.to_string(),
        plane,
        elements,
    })
}

// ===================================================================
// SVG paths
// ===================================================================

/// replicad rounds path coordinates to 5 decimals (`round5`).
fn r5(v: f64) -> String {
    let r = (v * 1e5).round() / 1e5;
    // `-0` prints as "0", as JS does.
    let r = if r == 0.0 { 0.0 } else { r };
    format!("{r}")
}

/// A point in SVG coordinates (Y mirrored).
fn pt(p: P2) -> String {
    format!("{} {}", r5(p.x), r5(-p.y))
}

struct PathBuilder {
    d: String,
    bounds: [f64; 4],
}

impl PathBuilder {
    fn new() -> Self {
        Self {
            d: String::new(),
            bounds: [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ],
        }
    }
    fn grow(&mut self, p: P2) {
        self.bounds[0] = self.bounds[0].min(p.x);
        self.bounds[1] = self.bounds[1].min(p.y);
        self.bounds[2] = self.bounds[2].max(p.x);
        self.bounds[3] = self.bounds[3].max(p.y);
    }
    fn push(&mut self, s: &str) {
        if !self.d.is_empty() {
            self.d.push(' ');
        }
        self.d.push_str(s);
    }
    fn move_to(&mut self, p: P2) {
        self.grow(p);
        self.push(&format!("M {}", pt(p)));
    }
    fn line_to(&mut self, p: P2) {
        self.grow(p);
        self.push(&format!("L {}", pt(p)));
    }
    /// Circular arc to `b` about `c`, sweeping `sweep` radians (positive =
    /// counter-clockwise in sketch coordinates).
    fn arc_to(&mut self, a: P2, b: P2, c: P2, r: f64, sweep: f64) {
        self.grow(b);
        // Extremes of the circle the arc passes through.
        let a0 = (a.y - c.y).atan2(a.x - c.x);
        for k in 0..4 {
            let q = k as f64 * std::f64::consts::FRAC_PI_2;
            let mut d = q - a0;
            if sweep >= 0.0 {
                d = d.rem_euclid(std::f64::consts::TAU);
                if d > sweep {
                    continue;
                }
            } else {
                d = -(-d).rem_euclid(std::f64::consts::TAU);
                if d < sweep {
                    continue;
                }
            }
            self.grow(P2 {
                x: c.x + r * q.cos(),
                y: c.y + r * q.sin(),
            });
        }
        // Mirroring Y negates angles: a clockwise sketch arc runs in SVG's
        // positive-angle direction (sweep-flag 1).
        let large = u8::from(sweep.abs() > std::f64::consts::PI);
        let flag = u8::from(sweep < 0.0);
        self.push(&format!("A {r} {r} 0 {large} {flag} {}", pt(b)));
    }
    fn ellipse_to(&mut self, b: P2, rx: f64, ry: f64) {
        self.push(&format!("A {} {} 0 0 1 {}", r5(rx), r5(ry), pt(b)));
    }
    fn close(&mut self) {
        self.push("Z");
    }
}

/// Centre, radius and signed sweep of the arc `a -> b` whose midpoint sits
/// `bulge` to the left of the chord (see `Curve2::Arc`).
fn arc_geometry(a: P2, b: P2, bulge: f64) -> Option<(P2, f64, f64)> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let c = dx.hypot(dy);
    if c < 1e-12 || bulge.abs() < 1e-12 {
        return None;
    }
    let s = bulge.abs();
    let r = (c * c / 4.0 + s * s) / (2.0 * s);
    // Left normal of the chord; the centre sits on the bulge side when the
    // arc is major (s > r), on the other side when it is minor.
    let (nx, ny) = (-dy / c, dx / c);
    let side = bulge.signum();
    let off = (s - r) * side;
    let mid = P2 {
        x: (a.x + b.x) / 2.0,
        y: (a.y + b.y) / 2.0,
    };
    let centre = P2 {
        x: mid.x + nx * off,
        y: mid.y + ny * off,
    };
    // A bulge on the left of a -> b turns clockwise.
    let half = (c / (2.0 * r)).clamp(-1.0, 1.0).asin();
    let mut sweep = if s > r {
        std::f64::consts::TAU - 2.0 * half
    } else {
        2.0 * half
    };
    if bulge > 0.0 {
        sweep = -sweep;
    }
    Some((centre, r, sweep))
}

/// One drawable curve with resolved points.
#[derive(Clone)]
enum Seg {
    Line(P2, P2),
    Arc(P2, P2, f64),
    Poly(Vec<P2>),
}

impl Seg {
    fn ends(&self) -> Option<(P2, P2)> {
        match self {
            Seg::Line(a, b) | Seg::Arc(a, b, _) => Some((*a, *b)),
            Seg::Poly(p) => Some((*p.first()?, *p.last()?)),
        }
    }
}

fn resolve_seg(state: &State, c: &Curve2) -> Option<Seg> {
    let p = |id: &String| state.points2d.get(id).copied();
    match c {
        Curve2::Line { p1, p2 } => Some(Seg::Line(p(p1)?, p(p2)?)),
        Curve2::Arc { p1, p2, bulge } => Some(Seg::Arc(p(p1)?, p(p2)?, *bulge)),
        Curve2::Poly { pts, .. } => (pts.len() >= 2).then(|| Seg::Poly(pts.clone())),
    }
}

fn near(a: P2, b: P2) -> bool {
    (a.x - b.x).hypot(a.y - b.y) < 1e-7
}

/// Draws the curves the way replicad's pen does (`draw(first.p1)`, then each
/// curve to its end point, `close()` back to the start). A curve ending where
/// the pen already is makes a zero-length edge, which OpenCascade rejects:
/// replicad then drops the whole shape from the preview, and so does this.
fn seg_path(segs: &[Seg], closed: bool) -> Option<PathBuilder> {
    let first = segs.first()?.ends()?.0;
    let mut pb = PathBuilder::new();
    pb.move_to(first);
    let mut cur = first;
    for s in segs {
        let (a, b) = s.ends()?;
        if near(b, cur) {
            return None;
        }
        match s {
            Seg::Line(_, b) => pb.line_to(*b),
            Seg::Arc(a, b, bulge) => {
                if !near(*a, cur) {
                    pb.line_to(*a);
                }
                match arc_geometry(*a, *b, *bulge) {
                    Some((c, r, sweep)) => pb.arc_to(*a, *b, c, r, sweep),
                    None => pb.line_to(*b),
                }
            }
            Seg::Poly(p) => {
                if !near(a, cur) {
                    pb.line_to(a);
                }
                for q in &p[1..] {
                    pb.line_to(*q);
                }
            }
        }
        cur = b;
    }
    if closed {
        if !near(cur, first) {
            pb.line_to(first);
        }
        pb.close();
    }
    Some(pb)
}

fn loop_path(pts: &[P2]) -> Option<PathBuilder> {
    let first = *pts.first()?;
    let mut pb = PathBuilder::new();
    pb.move_to(first);
    for p in &pts[1..] {
        pb.line_to(*p);
    }
    if !near(*pts.last()?, first) {
        pb.line_to(first);
    }
    pb.close();
    Some(pb)
}

const OPEN_TYPES: &[&str] = &["CustomOpenShape", "Spline", "Bezier", "BSpline", "Trace"];
/// Sketch elements replicad draws nothing for.
const HELPER_TYPES: &[&str] = &["Point", "Line", "Arc", "EllipseArc", "Axis", "SketchOrigin"];

fn element_preview(state: &State, id: &str) -> Option<SketchElementPreview> {
    let type_name = state.type_of.get(id).cloned().unwrap_or_default();
    if HELPER_TYPES.contains(&type_name.as_str()) {
        return None;
    }
    let open = OPEN_TYPES.contains(&type_name.as_str());
    let mut paths: Vec<PathBuilder> = Vec::new();
    let p2 = |id: &Option<String>| {
        id.as_ref()
            .and_then(|c| state.points2d.get(c).copied())
            .unwrap_or(P2 { x: 0.0, y: 0.0 })
    };
    if let Some((center, radius)) = state.circles.get(id) {
        let c = p2(center);
        let r = state.resolve_num(radius).unwrap_or(0.0);
        if r <= 0.0 {
            return None;
        }
        // replicad: a full circle starts on its -X side, as two half arcs.
        let (a, b) = (P2 { x: c.x - r, y: c.y }, P2 { x: c.x + r, y: c.y });
        let mut pb = PathBuilder::new();
        pb.move_to(a);
        pb.arc_to(a, b, c, r, -std::f64::consts::PI);
        pb.arc_to(b, a, c, r, -std::f64::consts::PI);
        pb.close();
        paths.push(pb);
    } else if let Some((center, a_id, b_id)) = state.ellipses.get(id) {
        let c = p2(center);
        let a = state.resolve_num(a_id).unwrap_or(1.0);
        let b = state.resolve_num(b_id).unwrap_or(1.0);
        if a <= 0.0 || b <= 0.0 {
            return None;
        }
        let (p, q) = (P2 { x: c.x + a, y: c.y }, P2 { x: c.x - a, y: c.y });
        let mut pb = PathBuilder::new();
        pb.move_to(p);
        pb.ellipse_to(q, a, b);
        pb.ellipse_to(p, a, b);
        pb.close();
        pb.grow(P2 { x: c.x, y: c.y + b });
        pb.grow(P2 { x: c.x, y: c.y - b });
        paths.push(pb);
    } else if let Some(loops) = state.multi_loops.get(id) {
        paths.extend(loops.iter().filter_map(|l| loop_path(l)));
    } else if let Some(profile) = state.profiles.get(id) {
        let segs: Vec<Seg> = profile
            .curves
            .iter()
            .filter_map(|c| resolve_seg(state, c))
            .collect();
        if !segs.is_empty() {
            // A shape OpenCascade would reject draws nothing (see `seg_path`).
            paths.push(seg_path(&segs, !open)?);
        } else if let Some(ids) = &profile.explicit_points {
            let pts: Vec<P2> = ids
                .iter()
                .filter_map(|i| state.points2d.get(i).copied())
                .collect();
            if open {
                let segs = vec![Seg::Poly(pts)];
                paths.extend(seg_path(&segs, false));
            } else {
                paths.extend(loop_path(&pts));
            }
        }
    } else if let Some(c) = state.curves.get(id) {
        if let Some(seg) = resolve_seg(state, c) {
            paths.extend(seg_path(&[seg], false));
        }
    }
    if paths.is_empty() {
        // Any other closed shape the walk resolved (e.g. via a `result` dep).
        let l = crate::nodes::shape_loop_local(state, id)?;
        paths.extend(loop_path(&l));
    }
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for p in &paths {
        bounds[0] = bounds[0].min(p.bounds[0]);
        bounds[1] = bounds[1].min(p.bounds[1]);
        bounds[2] = bounds[2].max(p.bounds[2]);
        bounds[3] = bounds[3].max(p.bounds[3]);
    }
    if !bounds.iter().all(|b| b.is_finite()) {
        return None;
    }
    let margin = 1.0;
    let viewbox = format!(
        "{} {} {} {}",
        bounds[0] - margin,
        -bounds[3] - margin,
        bounds[2] - bounds[0] + 2.0 * margin,
        bounds[3] - bounds[1] + 2.0 * margin
    );
    Some(SketchElementPreview {
        id: id.to_string(),
        type_name,
        paths: paths.into_iter().map(|p| p.d).collect(),
        bounds,
        viewbox,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arc_geometry_minor_and_major() {
        let a = P2 { x: 0.0, y: 0.0 };
        let b = P2 { x: 2.0, y: 0.0 };
        // semicircle bulging +Y (left of a -> b): clockwise, radius 1
        let (c, r, s) = arc_geometry(a, b, 1.0).unwrap();
        assert!((c.x - 1.0).abs() < 1e-12 && c.y.abs() < 1e-12);
        assert!((r - 1.0).abs() < 1e-12);
        assert!((s + std::f64::consts::PI).abs() < 1e-9);
        // minor arc bulging -Y: counter-clockwise
        let (_, r, s) = arc_geometry(a, b, -0.5).unwrap();
        assert!((r - 1.25).abs() < 1e-12);
        assert!(s > 0.0 && s < std::f64::consts::PI);
        // major arc
        let (c, _, s) = arc_geometry(a, b, 3.0).unwrap();
        assert!(c.y > 0.0);
        assert!(s < -std::f64::consts::PI);
    }

    #[test]
    fn svg_mirrors_y_and_rounds() {
        let mut pb = PathBuilder::new();
        pb.move_to(P2 { x: 1.0, y: 2.0 });
        pb.line_to(P2 {
            x: 0.123456789,
            y: -3.0,
        });
        assert_eq!(pb.d, "M 1 -2 L 0.12346 3");
    }
}
