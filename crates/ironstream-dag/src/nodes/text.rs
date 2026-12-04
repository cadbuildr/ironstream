//! Text and TextOnPath: glyph outlines of the OCCT kernel's bundled font
//! (Roboto Regular), laid out like replicad's `drawText` (baseline at
//! (xshift, yshift), y up) and its TextOnPath (each glyph centred on the path,
//! baseline tangent, up to the left of travel).

use super::geom_helpers::curve_points;
use crate::dag::{dep_id, DagNode};
use crate::state::{State, P2};

static FONT: &[u8] = include_bytes!("../../assets/Roboto-Regular.ttf");

struct Outline {
    loops: Vec<Vec<P2>>,
    cur: Vec<P2>,
}

impl ttf_parser::OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.cur.len() >= 3 {
            self.loops.push(std::mem::take(&mut self.cur));
        }
        self.cur.clear();
        self.cur.push(P2 {
            x: x as f64,
            y: y as f64,
        });
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.cur.push(P2 {
            x: x as f64,
            y: y as f64,
        });
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let p0 = *self.cur.last().unwrap();
        let (c, e) = ((x1 as f64, y1 as f64), (x as f64, y as f64));
        for k in 1..=8 {
            let t = k as f64 / 8.0;
            let u = 1.0 - t;
            self.cur.push(P2 {
                x: u * u * p0.x + 2.0 * u * t * c.0 + t * t * e.0,
                y: u * u * p0.y + 2.0 * u * t * c.1 + t * t * e.1,
            });
        }
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let p0 = *self.cur.last().unwrap();
        let (a, b, e) = (
            (x1 as f64, y1 as f64),
            (x2 as f64, y2 as f64),
            (x as f64, y as f64),
        );
        for k in 1..=10 {
            let t = k as f64 / 10.0;
            let u = 1.0 - t;
            let (w0, w1, w2, w3) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            self.cur.push(P2 {
                x: w0 * p0.x + w1 * a.0 + w2 * b.0 + w3 * e.0,
                y: w0 * p0.y + w1 * a.1 + w2 * b.1 + w3 * e.1,
            });
        }
    }
    fn close(&mut self) {
        // drop a repeated closing point
        if self.cur.len() >= 2 {
            let (a, b) = (self.cur[0], *self.cur.last().unwrap());
            if (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9 {
                self.cur.pop();
            }
        }
        if self.cur.len() >= 3 {
            self.loops.push(std::mem::take(&mut self.cur));
        }
        self.cur.clear();
    }
}

/// One glyph's outline loops in font units, and its advance.
fn glyph(face: &ttf_parser::Face, ch: char) -> (Vec<Vec<P2>>, f64, Option<ttf_parser::GlyphId>) {
    let Some(g) = face.glyph_index(ch) else {
        return (Vec::new(), face.units_per_em() as f64 * 0.5, None);
    };
    let mut o = Outline {
        loops: Vec::new(),
        cur: Vec::new(),
    };
    face.outline_glyph(g, &mut o);
    let adv = face.glyph_hor_advance(g).unwrap_or(0) as f64;
    (o.loops, adv, Some(g))
}

fn kerning(face: &ttf_parser::Face, a: ttf_parser::GlyphId, b: ttf_parser::GlyphId) -> f64 {
    face.tables()
        .kern
        .and_then(|k| {
            k.subtables
                .into_iter()
                .find(|s| s.horizontal && !s.variable)
        })
        .and_then(|s| s.glyphs_kerning(a, b))
        .unwrap_or(0) as f64
}

/// Glyph loops of `text` at `size`, baseline from (x0, y0), y up.
pub fn text_loops(text: &str, size: f64, x0: f64, y0: f64) -> Vec<Vec<P2>> {
    let Ok(face) = ttf_parser::Face::parse(FONT, 0) else {
        return Vec::new();
    };
    let s = size / face.units_per_em() as f64;
    let mut pen = 0.0;
    let mut out = Vec::new();
    let mut prev = None;
    for ch in text.chars() {
        let (loops, adv, g) = glyph(&face, ch);
        if let (Some(a), Some(b)) = (prev, g) {
            pen += kerning(&face, a, b) * s;
        }
        for l in loops {
            out.push(
                l.iter()
                    .map(|p| P2 {
                        x: x0 + pen + p.x * s,
                        y: y0 + p.y * s,
                    })
                    .collect(),
            );
        }
        pen += adv * s;
        prev = g;
    }
    out
}

fn num(state: &State, node: &DagNode, k: &str) -> Option<f64> {
    dep_id(&node.deps, k).and_then(|i| state.numbers.get(&i).copied())
}

fn text_of(state: &State, node: &DagNode) -> String {
    dep_id(&node.deps, "text")
        .and_then(|i| state.strings.get(&i).cloned())
        .unwrap_or_default()
}

pub fn op_text(state: &mut State, id: &str, node: &DagNode) {
    let text = text_of(state, node);
    let size = num(state, node, "size").unwrap_or(10.0);
    let (x, y) = (
        num(state, node, "xshift").unwrap_or(0.0),
        num(state, node, "yshift").unwrap_or(0.0),
    );
    let loops = text_loops(&text, size, x, y);
    if loops.is_empty() {
        state.error(format!("Text#{id}: no glyphs"));
        return;
    }
    state.multi_loops.insert(id.to_string(), loops);
}

/// The path of a TextOnPath as a sketch-local polyline.
fn path_points(state: &State, pid: &str) -> Option<Vec<P2>> {
    if let Some((c, r)) = state.circles.get(pid) {
        let c = c.as_ref().and_then(|c| state.points2d.get(c)).copied()?;
        let r = r.as_ref().and_then(|r| state.numbers.get(r)).copied()?;
        let n = 1024;
        return Some(
            (0..=n)
                .map(|k| {
                    let a = k as f64 / n as f64 * 2.0 * std::f64::consts::PI;
                    P2 {
                        x: c.x + r * a.cos(),
                        y: c.y + r * a.sin(),
                    }
                })
                .collect(),
        );
    }
    let curves = match state.profiles.get(pid) {
        Some(p) => p.curves.clone(),
        None => vec![state.curves.get(pid)?.clone()],
    };
    let mut pts: Vec<P2> = Vec::new();
    for c in &curves {
        let cp = curve_points(state, c);
        let skip = usize::from(!pts.is_empty());
        pts.extend(cp.into_iter().skip(skip));
    }
    (pts.len() >= 2).then_some(pts)
}

pub fn op_text_on_path(state: &mut State, id: &str, node: &DagNode) {
    let text = text_of(state, node);
    let size = num(state, node, "size").unwrap_or(10.0);
    let start = num(state, node, "start").unwrap_or(0.0);
    let base = num(state, node, "baseline_offset").unwrap_or(0.0);
    let align = node
        .params
        .get("align")
        .and_then(|v| v.as_str())
        .unwrap_or("START")
        .to_uppercase();
    let Some(path) = dep_id(&node.deps, "path").and_then(|p| path_points(state, &p)) else {
        state.error(format!("TextOnPath#{id}: path unresolved"));
        return;
    };
    let Ok(face) = ttf_parser::Face::parse(FONT, 0) else {
        return;
    };
    let s = size / face.units_per_em() as f64;
    let mut cum = vec![0.0];
    for w in path.windows(2) {
        cum.push(cum.last().unwrap() + (w[1].x - w[0].x).hypot(w[1].y - w[0].y));
    }
    let length = *cum.last().unwrap();
    let closed =
        (path[0].x - path[path.len() - 1].x).hypot(path[0].y - path[path.len() - 1].y) < 1e-6;
    let point_at = |mut d: f64| -> (P2, (f64, f64)) {
        if closed {
            d = d.rem_euclid(length);
        }
        let i = if d <= 0.0 {
            1
        } else if d >= length {
            path.len() - 1
        } else {
            cum.partition_point(|&c| c < d).max(1)
        };
        let (a, b) = (path[i - 1], path[i]);
        let seg = (cum[i] - cum[i - 1]).max(1e-12);
        let t = ((b.x - a.x) / seg, (b.y - a.y) / seg);
        let u = d - cum[i - 1];
        (
            P2 {
                x: a.x + t.0 * u,
                y: a.y + t.1 * u,
            },
            t,
        )
    };
    let glyphs: Vec<_> = text.chars().map(|c| (c, glyph(&face, c))).collect();
    let mut offsets = Vec::new();
    let mut x = 0.0;
    for (i, (_, (_, adv, g))) in glyphs.iter().enumerate() {
        offsets.push(x);
        x += adv * s;
        if let (Some(a), Some(Some(b))) = (g, glyphs.get(i + 1).map(|n| n.1 .2)) {
            x += kerning(&face, *a, b) * s;
        }
    }
    let s0 = start
        - match align.as_str() {
            "CENTER" => x / 2.0,
            "END" => x,
            _ => 0.0,
        };
    let mut out = Vec::new();
    for (i, (ch, (loops, adv, _))) in glyphs.iter().enumerate() {
        if ch.is_whitespace() {
            continue;
        }
        let a = adv * s;
        let (p, t) = point_at(s0 + offsets[i] + a / 2.0);
        for l in loops {
            out.push(
                l.iter()
                    .map(|q| {
                        let (gx, gy) = (q.x * s - a / 2.0, q.y * s + base);
                        P2 {
                            x: p.x + gx * t.0 - gy * t.1,
                            y: p.y + gx * t.1 + gy * t.0,
                        }
                    })
                    .collect(),
            );
        }
    }
    if out.is_empty() {
        state.error(format!("TextOnPath#{id}: no visible glyph"));
        return;
    }
    state.multi_loops.insert(id.to_string(), out);
}
