//! SVGShape: an SVG image as sketch profiles, ported from kernel-replicad's
//! `replicad-decorate/parseSVG.ts` (+ `svgShapes.ts`, `textProcessor.ts`)
//! and `nodes/SVGShape.ts`.
//!
//! Every `<path>`, `<polygon>`, `<rect>`, `<circle>`, `<ellipse>` and
//! `<text>` becomes closed loops (curves sampled), in SVG coordinates. As in
//! replicad, the loops are mirrored to y up (`mirror([1, 0], [0, 0],
//! "plane")`), scaled about the drawing's bounding-box centre, moved so that
//! centre is the origin, rotated by `angle` and shifted by (xshift, yshift).
//! The loops land in `state.multi_loops`, which Extrusion nests by
//! containment (outer / hole / island), like replicad's `organiseBlueprints`.
//!
//! `<text>` glyphs come from opentype.js in replicad, with the font fetched
//! from fontsource by family name; Poppins (the family the documentation
//! uses) is bundled here, every other family falls back to the default Text
//! font (Roboto), as replicad does when a fetch fails.
//!
//! Not ported: replicad fuses blueprints whose curves cross
//! (`fuseIntersectingBlueprints`); crossing loops here nest by containment.

use crate::dag::{dep_id, DagNode};
use crate::state::{State, P2};
use std::f64::consts::TAU;

static POPPINS: &[u8] = include_bytes!("../../assets/Poppins-Regular-latin.ttf");
static ROBOTO: &[u8] = include_bytes!("../../assets/Roboto-Regular.ttf");

/// Segments per cubic Bézier.
const CUBIC_SEGS: usize = 16;
/// Facets per full turn of an elliptical arc.
const ARC_SEGS: f64 = 96.0;

#[derive(Clone, Copy, Default)]
struct V {
    x: f64,
    y: f64,
}

fn v(x: f64, y: f64) -> V {
    V { x, y }
}

/// One closed contour: sampled points plus the points OCCT's bounding box
/// of the curves sees (Bézier poles, arc samples).
#[derive(Default)]
struct Contour {
    pts: Vec<V>,
    bbox_pts: Vec<V>,
}

impl Contour {
    fn start(p: V) -> Self {
        Contour {
            pts: vec![p],
            bbox_pts: vec![p],
        }
    }
    fn last(&self) -> V {
        *self.pts.last().unwrap()
    }
    fn line(&mut self, p: V) {
        self.pts.push(p);
        self.bbox_pts.push(p);
    }
    fn cubic(&mut self, c1: V, c2: V, e: V) {
        let p0 = self.last();
        for k in 1..=CUBIC_SEGS {
            let t = k as f64 / CUBIC_SEGS as f64;
            let u = 1.0 - t;
            let (w0, w1, w2, w3) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            self.pts.push(v(
                w0 * p0.x + w1 * c1.x + w2 * c2.x + w3 * e.x,
                w0 * p0.y + w1 * c1.y + w2 * c2.y + w3 * e.y,
            ));
        }
        self.bbox_pts.extend([c1, c2, e]);
    }
    /// SVG elliptical arc (endpoint parametrisation, F.6.5), as replicad's
    /// `convertSvgEllipseParams`.
    fn arc(&mut self, rx: f64, ry: f64, rot_deg: f64, large: bool, sweep: bool, e: V) {
        let s = self.last();
        let (mut rx, mut ry) = (rx.abs(), ry.abs());
        if rx == 0.0 || ry == 0.0 || (s.x == e.x && s.y == e.y) {
            self.line(e);
            return;
        }
        let phi = rot_deg.to_radians();
        let (sp, cp) = phi.sin_cos();
        let (hdx, hdy) = ((s.x - e.x) / 2.0, (s.y - e.y) / 2.0);
        let (hsx, hsy) = ((s.x + e.x) / 2.0, (s.y + e.y) / 2.0);
        let x1 = cp * hdx + sp * hdy;
        let y1 = cp * hdy - sp * hdx;
        let lambda = x1 * x1 / (rx * rx) + y1 * y1 / (ry * ry);
        if lambda > 1.0 {
            rx *= lambda.sqrt();
            ry *= lambda.sqrt();
        }
        let rxry = rx * ry;
        let (rxy1, ryx1) = (rx * y1, ry * x1);
        let sum = rxy1 * rxy1 + ryx1 * ryx1;
        let mut coe = ((rxry * rxry - sum) / sum).abs().sqrt();
        if large == sweep {
            coe = -coe;
        }
        let cx_ = coe * rxy1 / ry;
        let cy_ = -coe * ryx1 / rx;
        let cx = cp * cx_ - sp * cy_ + hsx;
        let cy = sp * cx_ + cp * cy_ + hsy;
        let ang = |ux: f64, uy: f64, vx: f64, vy: f64| {
            let a = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
            a
        };
        let (xc1, yc1) = ((x1 - cx_) / rx, (y1 - cy_) / ry);
        let (xc2, yc2) = ((x1 + cx_) / rx, (y1 + cy_) / ry);
        let start = ang(1.0, 0.0, xc1, yc1);
        let mut delta = ang(xc1, yc1, -xc2, -yc2).rem_euclid(TAU);
        if !sweep {
            delta -= TAU;
        }
        let n = ((delta.abs() / (TAU / ARC_SEGS)).ceil() as usize).max(2);
        for k in 1..=n {
            let p = if k == n {
                e
            } else {
                let t = start + delta * k as f64 / n as f64;
                let (ex, ey) = (rx * t.cos(), ry * t.sin());
                v(cx + cp * ex - sp * ey, cy + sp * ex + cp * ey)
            };
            self.pts.push(p);
            self.bbox_pts.push(p);
        }
    }
    fn finish(mut self) -> Option<Self> {
        let mut out: Vec<V> = Vec::with_capacity(self.pts.len());
        for p in self.pts {
            if out
                .last()
                .is_none_or(|q: &V| (q.x - p.x).hypot(q.y - p.y) > 1e-9)
            {
                out.push(p);
            }
        }
        while out.len() > 1 {
            let (a, b) = (out[0], out[out.len() - 1]);
            if (a.x - b.x).hypot(a.y - b.y) <= 1e-9 {
                out.pop();
            } else {
                break;
            }
        }
        // replicad's isRenderableBlueprint: drop collapsed contours
        let (lo, hi) = bbox(&self.bbox_pts);
        if out.len() < 3 || (hi.x - lo.x).max(hi.y - lo.y) <= 1e-6 {
            return None;
        }
        self.pts = out;
        Some(self)
    }
}

fn bbox(pts: &[V]) -> (V, V) {
    let mut lo = v(f64::INFINITY, f64::INFINITY);
    let mut hi = v(f64::NEG_INFINITY, f64::NEG_INFINITY);
    for p in pts {
        lo.x = lo.x.min(p.x);
        lo.y = lo.y.min(p.y);
        hi.x = hi.x.max(p.x);
        hi.y = hi.y.max(p.y);
    }
    (lo, hi)
}

// -------------------------------------------------------------------
// Path data
// -------------------------------------------------------------------

struct Tok<'a> {
    s: &'a [u8],
    i: usize,
}

impl Tok<'_> {
    fn skip_ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i].is_ascii_whitespace() || self.s[self.i] == b',')
        {
            self.i += 1;
        }
    }
    /// The next command letter, if one comes next.
    fn command(&mut self) -> Option<u8> {
        self.skip_ws();
        let c = *self.s.get(self.i)?;
        if c.is_ascii_alphabetic() && c != b'e' && c != b'E' {
            self.i += 1;
            Some(c)
        } else {
            None
        }
    }
    fn at_end(&mut self) -> bool {
        self.skip_ws();
        self.i >= self.s.len()
    }
    fn number_next(&mut self) -> bool {
        self.skip_ws();
        self.s
            .get(self.i)
            .is_some_and(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.'))
    }
    fn num(&mut self) -> Option<f64> {
        self.skip_ws();
        let st = self.i;
        let s = self.s;
        let mut i = self.i;
        if i < s.len() && (s[i] == b'-' || s[i] == b'+') {
            i += 1;
        }
        let mut digits = false;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
            digits = true;
        }
        if i < s.len() && s[i] == b'.' {
            i += 1;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
                digits = true;
            }
        }
        if !digits {
            return None;
        }
        if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
            let mut j = i + 1;
            if j < s.len() && (s[j] == b'-' || s[j] == b'+') {
                j += 1;
            }
            if j < s.len() && s[j].is_ascii_digit() {
                while j < s.len() && s[j].is_ascii_digit() {
                    j += 1;
                }
                i = j;
            }
        }
        self.i = i;
        std::str::from_utf8(&s[st..i]).ok()?.parse().ok()
    }
    /// An arc flag: a single 0 / 1 (flags may be packed: `00-18.9`).
    fn flag(&mut self) -> Option<bool> {
        self.skip_ws();
        let c = *self.s.get(self.i)?;
        self.i += 1;
        match c {
            b'0' => Some(false),
            b'1' => Some(true),
            _ => None,
        }
    }
}

/// The closed contours of one path's `d` (svgShapes.ts `SVGPathBlueprint`):
/// every sub-path is a contour, closed or not.
fn path_contours(d: &str) -> Vec<Contour> {
    let mut t = Tok {
        s: d.as_bytes(),
        i: 0,
    };
    let mut out = Vec::new();
    let mut sk: Option<Contour> = None;
    let mut cur = v(0.0, 0.0);
    let mut sub_start = v(0.0, 0.0);
    let mut last_ctrl: Option<V> = None;
    let mut cmd = 0u8;
    loop {
        if let Some(c) = t.command() {
            cmd = c;
        } else if t.at_end() || !t.number_next() || cmd == 0 {
            break;
        } else if cmd == b'M' {
            cmd = b'L';
        } else if cmd == b'm' {
            cmd = b'l';
        } else if cmd == b'Z' || cmd == b'z' {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        let base = if rel { cur } else { v(0.0, 0.0) };
        let pt = |t: &mut Tok| -> Option<V> {
            let x = t.num()?;
            let y = t.num()?;
            Some(v(base.x + x, base.y + y))
        };
        let ok = (|| -> Option<()> {
            match cmd.to_ascii_uppercase() {
                b'M' => {
                    let p = pt(&mut t)?;
                    if let Some(c) = sk.take().and_then(Contour::finish) {
                        out.push(c);
                    }
                    sk = Some(Contour::start(p));
                    cur = p;
                    sub_start = p;
                    last_ctrl = None;
                }
                b'L' => {
                    let p = pt(&mut t)?;
                    sk.as_mut()?.line(p);
                    cur = p;
                    last_ctrl = None;
                }
                b'H' => {
                    let x = t.num()? + if rel { cur.x } else { 0.0 };
                    let p = v(x, cur.y);
                    sk.as_mut()?.line(p);
                    cur = p;
                    last_ctrl = None;
                }
                b'V' => {
                    let y = t.num()? + if rel { cur.y } else { 0.0 };
                    let p = v(cur.x, y);
                    sk.as_mut()?.line(p);
                    cur = p;
                    last_ctrl = None;
                }
                b'C' => {
                    let c1 = pt(&mut t)?;
                    let c2 = pt(&mut t)?;
                    let p = pt(&mut t)?;
                    sk.as_mut()?.cubic(c1, c2, p);
                    cur = p;
                    last_ctrl = Some(c2);
                }
                b'S' => {
                    let c2 = pt(&mut t)?;
                    let p = pt(&mut t)?;
                    let c1 = match last_ctrl {
                        Some(lc) => v(2.0 * cur.x - lc.x, 2.0 * cur.y - lc.y),
                        None => cur,
                    };
                    sk.as_mut()?.cubic(c1, c2, p);
                    cur = p;
                    last_ctrl = Some(c2);
                }
                b'Q' => {
                    let q = pt(&mut t)?;
                    let p = pt(&mut t)?;
                    let c1 = v(cur.x + 2.0 / 3.0 * (q.x - cur.x), cur.y + 2.0 / 3.0 * (q.y - cur.y));
                    let c2 = v(p.x + 2.0 / 3.0 * (q.x - p.x), p.y + 2.0 / 3.0 * (q.y - p.y));
                    if !(p.x == cur.x && p.y == cur.y) {
                        sk.as_mut()?.cubic(c1, c2, p);
                        cur = p;
                        last_ctrl = Some(q);
                    }
                }
                b'T' => {
                    let p = pt(&mut t)?;
                    let q = match last_ctrl {
                        Some(lc) => v(2.0 * cur.x - lc.x, 2.0 * cur.y - lc.y),
                        None => cur,
                    };
                    let c1 = v(cur.x + 2.0 / 3.0 * (q.x - cur.x), cur.y + 2.0 / 3.0 * (q.y - cur.y));
                    let c2 = v(p.x + 2.0 / 3.0 * (q.x - p.x), p.y + 2.0 / 3.0 * (q.y - p.y));
                    sk.as_mut()?.cubic(c1, c2, p);
                    cur = p;
                    last_ctrl = Some(q);
                }
                b'A' => {
                    let rx = t.num()?;
                    let ry = t.num()?;
                    let rot = t.num()?;
                    let large = t.flag()?;
                    let sweep = t.flag()?;
                    let p = pt(&mut t)?;
                    sk.as_mut()?.arc(rx, ry, rot, large, sweep, p);
                    cur = p;
                    last_ctrl = None;
                }
                b'Z' => {
                    if let Some(c) = sk.take().and_then(Contour::finish) {
                        out.push(c);
                    }
                    cur = sub_start;
                    last_ctrl = None;
                }
                _ => return None,
            }
            Some(())
        })();
        if ok.is_none() {
            break;
        }
    }
    if let Some(c) = sk.take().and_then(Contour::finish) {
        out.push(c);
    }
    out
}

// -------------------------------------------------------------------
// Elements
// -------------------------------------------------------------------

struct Element {
    tag: String,
    attrs: Vec<(String, String)>,
    text: String,
}

impl Element {
    fn get(&self, k: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
    fn f(&self, k: &str, d: f64) -> f64 {
        self.get(k)
            .and_then(|s| {
                let s = s.trim();
                // parseFloat: the leading number
                let end = s
                    .char_indices()
                    .find(|(i, c)| {
                        !(c.is_ascii_digit()
                            || *c == '.'
                            || ((*c == '-' || *c == '+') && *i == 0)
                            || *c == 'e'
                            || *c == 'E')
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(s.len());
                s[..end].parse().ok()
            })
            .unwrap_or(d)
    }
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// A minimal XML scan: every start tag with its attributes (and, for
/// `<text>`, its text content).
fn elements(svg: &str) -> Vec<Element> {
    let mut out = Vec::new();
    let b = svg.as_bytes();
    let mut i = 0;
    while let Some(off) = svg[i..].find('<') {
        let st = i + off + 1;
        if st >= b.len() {
            break;
        }
        if matches!(b[st], b'/' | b'!' | b'?') {
            // closing tag, comment, declaration
            let end = if svg[st..].starts_with("!--") {
                svg[st..].find("-->").map(|e| st + e + 3)
            } else {
                svg[st..].find('>').map(|e| st + e + 1)
            };
            i = end.unwrap_or(b.len());
            continue;
        }
        let mut j = st;
        while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' && b[j] != b'/' {
            j += 1;
        }
        let name = &svg[st..j];
        let tag = name.rsplit(':').next().unwrap_or(name).to_string();
        let mut attrs = Vec::new();
        let mut k = j;
        let self_closing;
        loop {
            while k < b.len() && b[k].is_ascii_whitespace() {
                k += 1;
            }
            if k >= b.len() {
                self_closing = true;
                break;
            }
            if b[k] == b'>' {
                self_closing = false;
                k += 1;
                break;
            }
            if b[k] == b'/' {
                self_closing = true;
                k = svg[k..].find('>').map(|e| k + e + 1).unwrap_or(b.len());
                break;
            }
            let ns = k;
            while k < b.len() && b[k] != b'=' && !b[k].is_ascii_whitespace() && b[k] != b'>' {
                k += 1;
            }
            let an = svg[ns..k].to_string();
            while k < b.len() && b[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < b.len() && b[k] == b'=' {
                k += 1;
                while k < b.len() && b[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < b.len() && (b[k] == b'"' || b[k] == b'\'') {
                    let q = b[k];
                    let vs = k + 1;
                    let ve = svg[vs..]
                        .find(q as char)
                        .map(|e| vs + e)
                        .unwrap_or(b.len());
                    attrs.push((an, unescape(&svg[vs..ve])));
                    k = (ve + 1).min(b.len());
                } else {
                    let vs = k;
                    while k < b.len() && !b[k].is_ascii_whitespace() && b[k] != b'>' {
                        k += 1;
                    }
                    attrs.push((an, svg[vs..k].to_string()));
                }
            } else {
                attrs.push((an, String::new()));
            }
        }
        let mut text = String::new();
        if tag == "text" && !self_closing {
            // textContent: all character data up to </text>, tags dropped
            let end = svg[k..].find("</text").map(|e| k + e).unwrap_or(b.len());
            let mut inside = false;
            for ch in svg[k..end].chars() {
                match ch {
                    '<' => inside = true,
                    '>' => inside = false,
                    c if !inside => text.push(c),
                    _ => {}
                }
            }
            text = unescape(&text);
        }
        out.push(Element { tag, attrs, text });
        i = k;
    }
    out
}

fn ellipse_contour(cx: f64, cy: f64, rx: f64, ry: f64) -> Option<Contour> {
    if rx <= 0.0 || ry <= 0.0 {
        return None;
    }
    let mut c = Contour::start(v(cx - rx, cy));
    c.arc(rx, ry, 0.0, false, false, v(cx + rx, cy));
    c.arc(rx, ry, 0.0, false, false, v(cx - rx, cy));
    c.finish()
}

/// svgShapes.ts `roundedRectangleBlueprint`.
fn rect_contour(e: &Element) -> Option<Contour> {
    let (x, y) = (e.f("x", 0.0), e.f("y", 0.0));
    let (w, h) = (e.f("width", 0.0), e.f("height", 0.0));
    let mut rx = e.f("rx", 0.0).min(w / 2.0);
    let mut ry = e.f("ry", 0.0).min(h / 2.0);
    if !(rx > 0.0 && ry > 0.0) {
        rx = 0.0;
        ry = 0.0;
    }
    let mut c = Contour::start(v(x + rx, y));
    let corner = |c: &mut Contour, p: V| {
        if rx > 0.0 {
            c.arc(rx, ry, 0.0, false, true, p);
        } else {
            c.line(p);
        }
    };
    c.line(v(x + w - rx, y));
    corner(&mut c, v(x + w, y + ry));
    c.line(v(x + w, y + h - ry));
    corner(&mut c, v(x + w - rx, y + h));
    c.line(v(x + rx, y + h));
    corner(&mut c, v(x, y + h - ry));
    c.line(v(x, y + ry));
    corner(&mut c, v(x + rx, y));
    c.finish()
}

struct Glyphs {
    contours: Vec<Contour>,
    cur: Option<Contour>,
    /// font units -> SVG: (x0 + gx·s, y0 − gy·s)
    x0: f64,
    y0: f64,
    s: f64,
}

impl Glyphs {
    fn p(&self, x: f32, y: f32) -> V {
        v(self.x0 + x as f64 * self.s, self.y0 - y as f64 * self.s)
    }
}

impl ttf_parser::OutlineBuilder for Glyphs {
    fn move_to(&mut self, x: f32, y: f32) {
        if let Some(c) = self.cur.take().and_then(Contour::finish) {
            self.contours.push(c);
        }
        self.cur = Some(Contour::start(self.p(x, y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.p(x, y);
        if let Some(c) = self.cur.as_mut() {
            c.line(p);
        }
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (q, p) = (self.p(x1, y1), self.p(x, y));
        if let Some(c) = self.cur.as_mut() {
            let s = c.last();
            if p.x == s.x && p.y == s.y {
                return;
            }
            let c1 = v(s.x + 2.0 / 3.0 * (q.x - s.x), s.y + 2.0 / 3.0 * (q.y - s.y));
            let c2 = v(p.x + 2.0 / 3.0 * (q.x - p.x), p.y + 2.0 / 3.0 * (q.y - p.y));
            c.cubic(c1, c2, p);
        }
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (a, b, p) = (self.p(x1, y1), self.p(x2, y2), self.p(x, y));
        if let Some(c) = self.cur.as_mut() {
            c.cubic(a, b, p);
        }
    }
    fn close(&mut self) {
        if let Some(c) = self.cur.take().and_then(Contour::finish) {
            self.contours.push(c);
        }
    }
}

/// textProcessor.ts: opentype.js `font.getPath(text, x, y − ascender·k, size)`.
fn text_contours(e: &Element) -> Vec<Contour> {
    let x = e.f("x", 0.0);
    let y = e.f("y", 0.0);
    let size = e.f("font-size", 16.0);
    let family = e
        .get("font-family")
        .unwrap_or("Arial")
        .trim()
        .to_lowercase()
        .replace(char::is_whitespace, "-");
    let data = if family == "poppins" { POPPINS } else { ROBOTO };
    let Ok(face) = ttf_parser::Face::parse(data, 0) else {
        return Vec::new();
    };
    let upem = face.units_per_em() as f64;
    let k = size / upem;
    let ascender = face.tables().hhea.ascender as f64;
    let baseline = y - ascender * k;
    let mut g = Glyphs {
        contours: Vec::new(),
        cur: None,
        x0: x,
        y0: baseline,
        s: k,
    };
    let mut prev: Option<ttf_parser::GlyphId> = None;
    for ch in e.text.chars() {
        let gid = face.glyph_index(ch);
        if let (Some(a), Some(b)) = (prev, gid) {
            let kern = face
                .tables()
                .kern
                .and_then(|kt| kt.subtables.into_iter().find(|s| s.horizontal && !s.variable))
                .and_then(|s| s.glyphs_kerning(a, b))
                .unwrap_or(0) as f64;
            g.x0 += kern * k;
        }
        let Some(gid) = gid else {
            prev = None;
            continue;
        };
        face.outline_glyph(gid, &mut g);
        if let Some(c) = g.cur.take().and_then(Contour::finish) {
            g.contours.push(c);
        }
        g.x0 += face.glyph_hor_advance(gid).unwrap_or(0) as f64 * k;
        prev = Some(gid);
    }
    g.contours
}

/// parseSVG.ts `drawSVG`: the drawing's contours, SVG coordinates.
fn svg_contours(svg: &str) -> Vec<Contour> {
    let els = elements(svg);
    let mut out = Vec::new();
    // same element order as drawSVG: paths, polygons, rects, circles,
    // ellipses, texts
    for e in els.iter().filter(|e| e.tag == "path") {
        if let Some(d) = e.get("d") {
            out.extend(path_contours(d));
        }
    }
    for e in els.iter().filter(|e| e.tag == "polygon") {
        if let Some(p) = e.get("points") {
            out.extend(path_contours(&format!("M{p}Z")));
        }
    }
    for e in els.iter().filter(|e| e.tag == "rect") {
        out.extend(rect_contour(e));
    }
    for e in els.iter().filter(|e| e.tag == "circle") {
        let r = e.f("r", 0.0);
        out.extend(ellipse_contour(e.f("cx", 0.0), e.f("cy", 0.0), r, r));
    }
    for e in els.iter().filter(|e| e.tag == "ellipse") {
        out.extend(ellipse_contour(
            e.f("cx", 0.0),
            e.f("cy", 0.0),
            e.f("rx", 0.0),
            e.f("ry", 0.0),
        ));
    }
    for e in els.iter().filter(|e| e.tag == "text") {
        out.extend(text_contours(e));
    }
    out
}

/// The SVG's loops placed as replicad's SVGShapeReplicad places them.
pub fn svg_loops(svg: &str, scale: f64, angle: f64, xshift: f64, yshift: f64) -> Vec<Vec<P2>> {
    let contours = svg_contours(svg);
    if contours.is_empty() {
        return Vec::new();
    }
    // mirror to y up
    let all: Vec<V> = contours
        .iter()
        .flat_map(|c| c.bbox_pts.iter().map(|p| v(p.x, -p.y)))
        .collect();
    let (lo, hi) = bbox(&all);
    let c = v((lo.x + hi.x) / 2.0, (lo.y + hi.y) / 2.0);
    let s = if scale != 0.0 { scale } else { 1.0 };
    let (sa, ca) = angle.sin_cos();
    contours
        .iter()
        .map(|ct| {
            ct.pts
                .iter()
                .map(|p| {
                    let (x, y) = ((p.x - c.x) * s, (-p.y - c.y) * s);
                    P2 {
                        x: x * ca - y * sa + xshift,
                        y: x * sa + y * ca + yshift,
                    }
                })
                .collect()
        })
        .collect()
}

pub fn op_svg_shape(state: &mut State, id: &str, node: &DagNode) {
    let num = |k: &str| {
        dep_id(&node.deps, k)
            .and_then(|i| state.numbers.get(&i).copied())
            .unwrap_or(0.0)
    };
    let svg = dep_id(&node.deps, "svg")
        .and_then(|i| state.strings.get(&i).cloned())
        .unwrap_or_default();
    let loops = svg_loops(
        &svg,
        num("scale"),
        num("angle"),
        num("xshift"),
        num("yshift"),
    );
    if loops.is_empty() {
        state.error(format!("SVGShape#{id}: the SVG has no drawable element"));
        return;
    }
    state.multi_loops.insert(id.to_string(), loops);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn packed_arc_flags_and_relative_moves() {
        let c = path_contours("M0 0 a10 10 0 00-20 0z m5 5 l1 0 0 1z");
        assert_eq!(c.len(), 2);
        let (lo, hi) = bbox(&c[0].pts);
        assert!((lo.x + 20.0).abs() < 1e-9 && hi.x.abs() < 1e-9);
        assert!((hi.y - 10.0).abs() < 1e-6 || (lo.y + 10.0).abs() < 1e-6);
        assert!((c[1].pts[0].x - 5.0).abs() < 1e-12);
    }

    #[test]
    fn circle_area() {
        let l = svg_loops(
            r#"<svg><circle cx="5" cy="5" r="10"/></svg>"#,
            1.0,
            0.0,
            0.0,
            0.0,
        );
        let a: f64 = (0..l[0].len())
            .map(|i| {
                let (p, q) = (l[0][i], l[0][(i + 1) % l[0].len()]);
                p.x * q.y - q.x * p.y
            })
            .sum::<f64>()
            / 2.0;
        assert!((a.abs() - PI * 100.0).abs() < 1.0, "{a}");
    }

    #[test]
    fn poppins_text() {
        let l = svg_loops(
            r#"<svg><text x="0" y="40" font-family="poppins" font-size="40">CAD</text></svg>"#,
            1.0,
            0.0,
            0.0,
            0.0,
        );
        assert!(l.len() >= 4);
    }
}
