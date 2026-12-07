//! A small STEP (ISO 10303-21) B-rep reader for `ImportStep`: the analytic
//! subset an exported mechanical part usually holds — `MANIFOLD_SOLID_BREP`s
//! (and `BREP_WITH_VOIDS`) of `ADVANCED_FACE`s on `PLANE`,
//! `CYLINDRICAL_SURFACE`, `CONICAL_SURFACE` and `SPHERICAL_SURFACE`, bounded
//! by `LINE` / `CIRCLE` / polyline edges — tessellated straight into a mesh.
//! Lengths are converted from the file's length unit to millimetres, as
//! OCCT's `STEPControl_Reader` does.
//!
//! Faces are tessellated in their own parameter space: each boundary loop is
//! sampled (shared edges sample identically, so neighbouring faces meet), a
//! planar face is triangulated in its plane, and a curved face in (u, v) with
//! the triangulation refined until no triangle spans more than one angular
//! step. T-junctions left between faces are closed by `conformed`.

use crate::features::refine_x;
use ironstream::prelude::*;
use std::collections::HashMap;
use std::f64::consts::PI;

#[derive(Clone, Debug)]
enum Arg {
    Ref(usize),
    Num(f64),
    Str(String),
    Enum(String),
    List(Vec<Arg>),
    /// a typed value, `LENGTH_MEASURE(1.0)`: its arguments
    Typed(Vec<Arg>),
    Unset,
}

impl Arg {
    fn r(&self) -> Option<usize> {
        match self {
            Arg::Ref(r) => Some(*r),
            _ => None,
        }
    }
    fn num(&self) -> Option<f64> {
        match self {
            Arg::Num(v) => Some(*v),
            Arg::Typed(a) => a.first().and_then(|x| x.num()),
            _ => None,
        }
    }
    fn list(&self) -> &[Arg] {
        match self {
            Arg::List(l) => l,
            _ => &[],
        }
    }
    fn truth(&self) -> bool {
        !matches!(self, Arg::Enum(e) if e == "F")
    }
}

/// One record: a simple entity (one part) or a complex one (several).
#[derive(Clone, Debug)]
struct Entity {
    parts: Vec<(String, Vec<Arg>)>,
}

impl Entity {
    fn name(&self) -> &str {
        self.parts.first().map(|p| p.0.as_str()).unwrap_or("")
    }
    fn args(&self) -> &[Arg] {
        self.parts.first().map(|p| p.1.as_slice()).unwrap_or(&[])
    }
    fn part(&self, name: &str) -> Option<&[Arg]> {
        self.parts
            .iter()
            .find(|p| p.0 == name)
            .map(|p| p.1.as_slice())
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() {
            let c = self.s[self.i];
            if c.is_ascii_whitespace() {
                self.i += 1;
            } else if c == b'/' && self.s.get(self.i + 1) == Some(&b'*') {
                self.i += 2;
                while self.i + 1 < self.s.len()
                    && !(self.s[self.i] == b'*' && self.s[self.i + 1] == b'/')
                {
                    self.i += 1;
                }
                self.i += 2;
            } else {
                break;
            }
        }
    }
    fn peek(&mut self) -> u8 {
        self.ws();
        *self.s.get(self.i).unwrap_or(&0)
    }
    fn ident(&mut self) -> String {
        self.ws();
        let st = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
        {
            self.i += 1;
        }
        String::from_utf8_lossy(&self.s[st..self.i]).to_ascii_uppercase()
    }
    fn args(&mut self) -> Vec<Arg> {
        let mut out = Vec::new();
        if self.peek() != b'(' {
            return out;
        }
        self.i += 1;
        loop {
            match self.peek() {
                b')' => {
                    self.i += 1;
                    break;
                }
                b',' => {
                    self.i += 1;
                }
                0 => break,
                _ => out.push(self.arg()),
            }
        }
        out
    }
    fn arg(&mut self) -> Arg {
        let c = self.peek();
        match c {
            b'#' => {
                self.i += 1;
                let st = self.i;
                while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                Arg::Ref(
                    std::str::from_utf8(&self.s[st..self.i])
                        .ok()
                        .and_then(|x| x.parse().ok())
                        .unwrap_or(0),
                )
            }
            b'\'' => {
                self.i += 1;
                let mut v = Vec::new();
                while self.i < self.s.len() {
                    if self.s[self.i] == b'\'' {
                        if self.s.get(self.i + 1) == Some(&b'\'') {
                            v.push(b'\'');
                            self.i += 2;
                            continue;
                        }
                        self.i += 1;
                        break;
                    }
                    v.push(self.s[self.i]);
                    self.i += 1;
                }
                Arg::Str(String::from_utf8_lossy(&v).into_owned())
            }
            b'.' => {
                self.i += 1;
                let st = self.i;
                while self.i < self.s.len() && self.s[self.i] != b'.' {
                    self.i += 1;
                }
                let e = String::from_utf8_lossy(&self.s[st..self.i]).to_ascii_uppercase();
                self.i += 1;
                Arg::Enum(e)
            }
            b'(' => Arg::List(self.args()),
            b'$' | b'*' => {
                self.i += 1;
                Arg::Unset
            }
            c if c == b'-' || c == b'+' || c.is_ascii_digit() => {
                let st = self.i;
                self.i += 1;
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_digit()
                        || matches!(self.s[self.i], b'.' | b'E' | b'e' | b'-' | b'+'))
                {
                    self.i += 1;
                }
                Arg::Num(
                    std::str::from_utf8(&self.s[st..self.i])
                        .ok()
                        .and_then(|x| x.parse().ok())
                        .unwrap_or(0.0),
                )
            }
            c if c.is_ascii_alphabetic() => {
                self.ident();
                Arg::Typed(self.args())
            }
            _ => {
                self.i += 1;
                Arg::Unset
            }
        }
    }
    /// `#n = BODY ;` records of the DATA section.
    fn entities(&mut self) -> HashMap<usize, Entity> {
        let mut out = HashMap::new();
        while self.i < self.s.len() {
            if self.peek() != b'#' {
                // skip to the next record
                while self.i < self.s.len() && self.s[self.i] != b';' {
                    if self.s[self.i] == b'\'' {
                        self.arg();
                        continue;
                    }
                    self.i += 1;
                }
                self.i += 1;
                continue;
            }
            let Arg::Ref(id) = self.arg() else { continue };
            if self.peek() != b'=' {
                continue;
            }
            self.i += 1;
            let mut parts = Vec::new();
            if self.peek() == b'(' {
                self.i += 1;
                while !matches!(self.peek(), b')' | 0) {
                    let name = self.ident();
                    if name.is_empty() {
                        self.i += 1;
                        continue;
                    }
                    parts.push((name, self.args()));
                }
                self.i += 1;
            } else {
                let name = self.ident();
                parts.push((name, self.args()));
            }
            while self.i < self.s.len() && self.peek() != b';' {
                self.i += 1;
            }
            self.i += 1;
            out.insert(id, Entity { parts });
        }
        out
    }
}

/// A right-handed placement: origin, axis (z), reference direction (x).
#[derive(Clone, Copy, Debug)]
struct Place {
    o: Pnt,
    z: Pnt,
    x: Pnt,
    y: Pnt,
}

impl Place {
    fn local(&self, p: Pnt) -> Pnt {
        let d = p - self.o;
        Pnt::new(d.dot(self.x), d.dot(self.y), d.dot(self.z))
    }
}

#[derive(Clone, Copy, Debug)]
enum Surf {
    Plane(Place),
    Cylinder(Place, f64),
    /// placement, radius at the placement, semi-angle
    Cone(Place, f64, f64),
    Sphere(Place, f64),
}

struct Model {
    ents: HashMap<usize, Entity>,
    scale: f64,
    step: f64,
    edge_cache: HashMap<usize, Vec<Pnt>>,
}

fn unit(v: Pnt) -> Pnt {
    let n = v.norm();
    if n > 0.0 {
        v * (1.0 / n)
    } else {
        v
    }
}

impl Model {
    fn ent(&self, id: usize) -> Option<&Entity> {
        self.ents.get(&id)
    }
    fn point(&self, id: usize) -> Option<Pnt> {
        let e = self.ent(id)?;
        match e.name() {
            "CARTESIAN_POINT" => {
                let c = e.args().get(1)?.list();
                let g = |k: usize| c.get(k).and_then(|a| a.num()).unwrap_or(0.0) * self.scale;
                Some(Pnt::new(g(0), g(1), g(2)))
            }
            "VERTEX_POINT" => self.point(e.args().get(1)?.r()?),
            _ => None,
        }
    }
    fn dir(&self, id: usize) -> Option<Pnt> {
        let e = self.ent(id)?;
        match e.name() {
            "DIRECTION" => {
                let c = e.args().get(1)?.list();
                let g = |k: usize| c.get(k).and_then(|a| a.num()).unwrap_or(0.0);
                Some(unit(Pnt::new(g(0), g(1), g(2))))
            }
            "VECTOR" => self.dir(e.args().get(1)?.r()?),
            _ => None,
        }
    }
    fn place(&self, id: usize) -> Option<Place> {
        let e = self.ent(id)?;
        let a = e.args();
        let o = self.point(a.get(1)?.r()?)?;
        let z = a
            .get(2)
            .and_then(|x| x.r())
            .and_then(|r| self.dir(r))
            .unwrap_or(Pnt::new(0.0, 0.0, 1.0));
        let xr = a
            .get(3)
            .and_then(|x| x.r())
            .and_then(|r| self.dir(r))
            .unwrap_or_else(|| z.any_perpendicular());
        let x = unit(xr - z * xr.dot(z));
        let x = if x.norm() < 0.5 {
            unit(z.any_perpendicular())
        } else {
            x
        };
        Some(Place {
            o,
            z,
            x,
            y: z.cross(x),
        })
    }
    fn surface(&self, id: usize) -> Option<Surf> {
        let e = self.ent(id)?;
        let a = e.args();
        let pl = self.place(a.get(1)?.r()?)?;
        let num = |k: usize| a.get(k).and_then(|x| x.num());
        Some(match e.name() {
            "PLANE" => Surf::Plane(pl),
            "CYLINDRICAL_SURFACE" => Surf::Cylinder(pl, num(2)? * self.scale),
            "CONICAL_SURFACE" => Surf::Cone(pl, num(2)? * self.scale, num(3)?),
            "SPHERICAL_SURFACE" => Surf::Sphere(pl, num(2)? * self.scale),
            _ => return None,
        })
    }

    /// Points of an EDGE_CURVE from its start to its end vertex.
    fn edge(&mut self, id: usize) -> Option<Vec<Pnt>> {
        if let Some(p) = self.edge_cache.get(&id) {
            return Some(p.clone());
        }
        let e = self.ent(id)?.clone();
        let a = e.args();
        let v1 = self.point(a.get(1)?.r()?)?;
        let v2 = self.point(a.get(2)?.r()?)?;
        let cid = a.get(3)?.r()?;
        let same = a.get(4).map(|x| x.truth()).unwrap_or(true);
        let mut curve = self.ent(cid)?.clone();
        // SURFACE_CURVE / SEAM_CURVE wrap the 3D curve
        while matches!(curve.name(), "SURFACE_CURVE" | "SEAM_CURVE") {
            let r = curve.args().get(1)?.r()?;
            curve = self.ent(r)?.clone();
        }
        let pts = match curve.name() {
            "CIRCLE" => {
                let pl = self.place(curve.args().get(1)?.r()?)?;
                let r = curve.args().get(2)?.num()? * self.scale;
                let ang = |p: Pnt| {
                    let l = pl.local(p);
                    l.y.atan2(l.x)
                };
                let (t1, mut t2) = (ang(v1), ang(v2));
                let closed = (v1 - v2).norm() < 1e-7 * r.max(1.0);
                // `same`: v1 -> v2 runs with the circle (counter-clockwise)
                let sgn = if same { 1.0 } else { -1.0 };
                let mut sweep = (t2 - t1) * sgn;
                while sweep <= 1e-12 {
                    sweep += 2.0 * PI;
                }
                if closed {
                    sweep = 2.0 * PI;
                }
                t2 = t1 + sgn * sweep;
                // samples on the global angular grid, plus the end points
                let mut ts = vec![t1];
                let k0 = (t1 / self.step).floor() as i64;
                let k1 = (t2 / self.step).floor() as i64;
                let ks: Vec<i64> = if sgn > 0.0 {
                    (k0 + 1..=k1).collect()
                } else {
                    (k1 + 1..=k0).rev().collect()
                };
                for k in ks {
                    let t = k as f64 * self.step;
                    if (t - t1).abs() > 1e-9 && (t - t2).abs() > 1e-9 {
                        ts.push(t);
                    }
                }
                ts.push(t2);
                let mut out: Vec<Pnt> = ts
                    .iter()
                    .map(|t| pl.o + pl.x * (r * t.cos()) + pl.y * (r * t.sin()))
                    .collect();
                out[0] = v1;
                let n = out.len();
                out[n - 1] = v2;
                out
            }
            "POLYLINE" => {
                let mut out: Vec<Pnt> = curve
                    .args()
                    .get(1)?
                    .list()
                    .iter()
                    .filter_map(|x| x.r().and_then(|r| self.point(r)))
                    .collect();
                if out.len() >= 2 && (out[0] - v1).norm() > (out[out.len() - 1] - v1).norm() {
                    out.reverse();
                }
                out
            }
            // LINE and anything else: a straight edge
            _ => vec![v1, v2],
        };
        self.edge_cache.insert(id, pts.clone());
        Some(pts)
    }

    /// The closed point loop of an EDGE_LOOP / POLY_LOOP / VERTEX_LOOP.
    fn loop_points(&mut self, id: usize) -> Option<Vec<Pnt>> {
        let e = self.ent(id)?.clone();
        match e.name() {
            "POLY_LOOP" => Some(
                e.args()
                    .get(1)?
                    .list()
                    .iter()
                    .filter_map(|x| x.r().and_then(|r| self.point(r)))
                    .collect(),
            ),
            "EDGE_LOOP" => {
                let mut out: Vec<Pnt> = Vec::new();
                for oe in e.args().get(1)?.list() {
                    let oe = self.ent(oe.r()?)?.clone();
                    let a = oe.args();
                    let ec = a.get(3)?.r()?;
                    let fwd = a.get(4).map(|x| x.truth()).unwrap_or(true);
                    let mut pts = self.edge(ec)?;
                    if !fwd {
                        pts.reverse();
                    }
                    if !out.is_empty() {
                        pts.remove(0);
                    }
                    out.extend(pts);
                }
                if out.len() > 1 && (out[0] - out[out.len() - 1]).norm() < 1e-9 * self.scale {
                    out.pop();
                }
                Some(out)
            }
            _ => None,
        }
    }

    /// Triangles of one face, outward (right-hand about the face normal).
    fn face(&mut self, id: usize, out: &mut TriMesh) -> Option<()> {
        let e = self.ent(id)?.clone();
        let a = e.args();
        let mut loops: Vec<Vec<Pnt>> = Vec::new();
        let mut outer_idx: Option<usize> = None;
        for b in a.get(1)?.list() {
            let be = self.ent(b.r()?)?.clone();
            let ba = be.args();
            let mut lp = self.loop_points(ba.get(1)?.r()?)?;
            if !ba.get(2).map(|x| x.truth()).unwrap_or(true) {
                lp.reverse();
            }
            if be.name() == "FACE_OUTER_BOUND" {
                outer_idx = Some(loops.len());
            }
            loops.push(lp);
        }
        let same = match e.name() {
            "FACE_SURFACE" | "ADVANCED_FACE" => a.get(3).map(|x| x.truth()).unwrap_or(true),
            _ => true,
        };
        let surf = match e.name() {
            "FACE_SURFACE" | "ADVANCED_FACE" => self.surface(a.get(2)?.r()?),
            _ => None,
        };
        let surf = match surf {
            Some(s) => s,
            None => {
                // faceted / unknown surface: a plane through the loop
                let l = loops.first()?;
                let n = newell(l);
                let c =
                    l.iter().fold(Pnt::new(0.0, 0.0, 0.0), |s, p| s + *p) * (1.0 / l.len() as f64);
                let x = unit(n.any_perpendicular());
                Surf::Plane(Place {
                    o: c,
                    z: n,
                    x,
                    y: n.cross(x),
                })
            }
        };
        // (u, v) of a point, and back; `per` = period of u (0: none)
        let (to_uv, from_uv, per): (
            Box<dyn Fn(Pnt) -> [f64; 2]>,
            Box<dyn Fn([f64; 2]) -> Pnt>,
            f64,
        ) = match surf {
            Surf::Plane(pl) => (
                Box::new(move |p| {
                    let l = pl.local(p);
                    [l.x, l.y]
                }),
                Box::new(move |q| pl.o + pl.x * q[0] + pl.y * q[1]),
                0.0,
            ),
            Surf::Cylinder(pl, r) => (
                Box::new(move |p| {
                    let l = pl.local(p);
                    [l.y.atan2(l.x) * r, l.z]
                }),
                Box::new(move |q| {
                    let t = q[0] / r;
                    pl.o + pl.x * (r * t.cos()) + pl.y * (r * t.sin()) + pl.z * q[1]
                }),
                2.0 * PI * r,
            ),
            Surf::Cone(pl, r0, sa) => (
                Box::new(move |p| {
                    let l = pl.local(p);
                    [l.y.atan2(l.x) * r0.max(1.0), l.z]
                }),
                Box::new(move |q| {
                    let t = q[0] / r0.max(1.0);
                    let r = r0 + q[1] * sa.tan();
                    pl.o + pl.x * (r * t.cos()) + pl.y * (r * t.sin()) + pl.z * q[1]
                }),
                2.0 * PI * r0.max(1.0),
            ),
            Surf::Sphere(pl, r) => (
                Box::new(move |p| {
                    let l = pl.local(p);
                    [l.y.atan2(l.x) * r, (l.z / r).clamp(-1.0, 1.0).asin() * r]
                }),
                Box::new(move |q| {
                    let (t, f) = (q[0] / r, q[1] / r);
                    pl.o + pl.x * (r * f.cos() * t.cos())
                        + pl.y * (r * f.cos() * t.sin())
                        + pl.z * (r * f.sin())
                }),
                2.0 * PI * r,
            ),
        };
        // loops in (u, v), u unwrapped along each loop
        let mut uv: Vec<Vec<[f64; 2]>> = loops
            .iter()
            .map(|l| {
                let mut o: Vec<[f64; 2]> = Vec::with_capacity(l.len());
                for p in l {
                    let mut q = to_uv(*p);
                    if per > 0.0 {
                        if let Some(prev) = o.last() {
                            while q[0] - prev[0] > per / 2.0 {
                                q[0] -= per;
                            }
                            while prev[0] - q[0] > per / 2.0 {
                                q[0] += per;
                            }
                        }
                    }
                    o.push(q);
                }
                o
            })
            .collect();
        // Periodic loops (a full circle with no seam edge) close only after
        // one turn: two of them bound a band, joined here by a seam.
        if per > 0.0 {
            let closing = |l: &Vec<[f64; 2]>| {
                // a loop whose points wind once round: the closing step
                // from the last point back to the first jumps by ~per
                let (f, la) = (l[0], l[l.len() - 1]);
                let mut q = f;
                while q[0] - la[0] > per / 2.0 {
                    q[0] -= per;
                }
                while la[0] - q[0] > per / 2.0 {
                    q[0] += per;
                }
                (q[0] - f[0]).abs() > per / 2.0
            };
            let wraps: Vec<usize> = (0..uv.len())
                .filter(|&i| uv[i].len() > 2 && closing(&uv[i]))
                .collect();
            if wraps.len() == 2 {
                let (i, j) = (wraps[0], wraps[1]);
                let mut a = uv[i].clone();
                let mut b = uv[j].clone();
                // close each loop by repeating its first point one period on
                let close = |l: &mut Vec<[f64; 2]>| {
                    let (f, la) = (l[0], l[l.len() - 1]);
                    let s = if la[0] > f[0] { per } else { -per };
                    l.push([f[0] + s, f[1]]);
                };
                close(&mut a);
                close(&mut b);
                // shift b so its start lies at a's start u
                let du = ((a[0][0] - b[0][0]) / per).round() * per;
                for q in b.iter_mut() {
                    q[0] += du;
                }
                // the band: a forward, then b backward when they run the
                // same way (else forward)
                let same_dir = (a[a.len() - 1][0] - a[0][0]) * (b[b.len() - 1][0] - b[0][0]) > 0.0;
                if same_dir {
                    b.reverse();
                }
                // rotate b so that it starts at the u where a ends
                let end_u = a[a.len() - 1][0];
                let k = (0..b.len())
                    .min_by(|&x, &y| {
                        (b[x][0] - end_u)
                            .abs()
                            .partial_cmp(&(b[y][0] - end_u).abs())
                            .unwrap()
                    })
                    .unwrap_or(0);
                let mut band = a;
                band.extend(b[k..].iter().copied());
                band.extend(b[..k].iter().copied());
                let mut rest: Vec<Vec<[f64; 2]>> = uv
                    .iter()
                    .enumerate()
                    .filter(|(x, _)| *x != i && *x != j)
                    .map(|(_, l)| l.clone())
                    .collect();
                rest.insert(0, band);
                uv = rest;
                outer_idx = Some(0);
            } else if wraps.len() == 1 {
                // a cap-like face (cone apex / sphere pole): close the loop
                // through its pole row
                let i = wraps[0];
                let l = uv[i].clone();
                let (f, la) = (l[0], l[l.len() - 1]);
                let s = if la[0] > f[0] { per } else { -per };
                let vmax = l.iter().map(|q| q[1]).fold(f64::NEG_INFINITY, f64::max);
                let vmin = l.iter().map(|q| q[1]).fold(f64::INFINITY, f64::min);
                let pole = match surf {
                    Surf::Sphere(_, r) => {
                        if vmax.abs() < vmin.abs() {
                            -PI / 2.0 * r
                        } else {
                            PI / 2.0 * r
                        }
                    }
                    Surf::Cone(_, r0, sa) => -r0 / sa.tan(),
                    _ => vmax,
                };
                let mut lp = l.clone();
                lp.push([f[0] + s, f[1]]);
                lp.push([f[0] + s, pole]);
                lp.push([f[0], pole]);
                uv[i] = lp;
                outer_idx = Some(i);
            }
        }
        if uv.is_empty() {
            return None;
        }
        let area = |l: &[[f64; 2]]| {
            (0..l.len())
                .map(|k| {
                    let (p, q) = (l[k], l[(k + 1) % l.len()]);
                    p[0] * q[1] - q[0] * p[1]
                })
                .sum::<f64>()
                * 0.5
        };
        let oi = outer_idx.unwrap_or_else(|| {
            (0..uv.len())
                .max_by(|&x, &y| area(&uv[x]).abs().partial_cmp(&area(&uv[y]).abs()).unwrap())
                .unwrap()
        });
        for k in 0..uv.len() {
            let a = area(&uv[k]);
            if (k == oi) == (a < 0.0) {
                uv[k].reverse();
            }
        }
        let p3 = |l: &[[f64; 2]]| {
            make_polygon(
                &l.iter()
                    .map(|q| Pnt::new(q[0], q[1], 0.0))
                    .collect::<Vec<_>>(),
            )
        };
        let holes: Vec<Wire> = (0..uv.len())
            .filter(|&k| k != oi && uv[k].len() >= 3)
            .map(|k| p3(&uv[k]))
            .collect();
        if uv[oi].len() < 3 {
            return None;
        }
        let face = if holes.is_empty() {
            Face::new(p3(&uv[oi]))
        } else {
            Face::with_holes(p3(&uv[oi]), holes)
        };
        let mut tm = TriMesh::new();
        for t in face.triangulate() {
            tm.push_triangle(t[0], t[1], t[2]);
        }
        let tm = tm.welded(1e-9);
        let mut verts: Vec<[f64; 2]> = tm.verts.iter().map(|p| [p.x, p.y]).collect();
        let mut tris: Vec<[usize; 3]> = tm
            .tris
            .iter()
            .map(|t| {
                let (a, b, c) = (verts[t[0]], verts[t[1]], verts[t[2]]);
                let s = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
                if s < 0.0 {
                    [t[0], t[2], t[1]]
                } else {
                    *t
                }
            })
            .collect();
        crate::features::delaunay_flip(&verts, &mut tris);
        if per > 0.0 {
            refine_x(&mut verts, &mut tris, self.step * per / (2.0 * PI) * 1.0001);
            if let Surf::Sphere(_, r) = surf {
                // v runs round the sphere too
                let mut sw: Vec<[f64; 2]> = verts.iter().map(|q| [q[1], q[0]]).collect();
                refine_x(&mut sw, &mut tris, self.step * r * 1.0001);
                verts = sw.iter().map(|q| [q[1], q[0]]).collect();
            }
        }
        // (u, v) counter-clockwise is the surface's own normal for planes,
        // cylinders and spheres as parametrised here; `same` false flips it
        let flip = !same;
        for t in &tris {
            let (a, b, c) = (
                from_uv(verts[t[0]]),
                from_uv(verts[t[1]]),
                from_uv(verts[t[2]]),
            );
            if flip {
                out.push_triangle(a, c, b);
            } else {
                out.push_triangle(a, b, c);
            }
        }
        Some(())
    }
}

fn newell(pts: &[Pnt]) -> Pnt {
    let mut n = Pnt::new(0.0, 0.0, 0.0);
    for k in 0..pts.len() {
        let (a, b) = (pts[k], pts[(k + 1) % pts.len()]);
        n = n + Pnt::new(
            (a.y - b.y) * (a.z + b.z),
            (a.z - b.z) * (a.x + b.x),
            (a.x - b.x) * (a.y + b.y),
        );
    }
    unit(n)
}

/// Millimetres per unit of the file's length unit.
fn length_scale(ents: &HashMap<usize, Entity>) -> f64 {
    for e in ents.values() {
        if e.part("LENGTH_UNIT").is_none() {
            continue;
        }
        if let Some(si) = e.part("SI_UNIT") {
            let prefix = match si.first() {
                Some(Arg::Enum(p)) => p.clone(),
                _ => String::new(),
            };
            return match prefix.as_str() {
                "MILLI" => 1.0,
                "CENTI" => 10.0,
                "DECI" => 100.0,
                "KILO" => 1e6,
                "MICRO" => 1e-3,
                "NANO" => 1e-6,
                _ => 1000.0,
            };
        }
        if let Some(cb) = e.part("CONVERSION_BASED_UNIT") {
            let name = match cb.first() {
                Some(Arg::Str(s)) => s.to_ascii_uppercase(),
                _ => String::new(),
            };
            return match name.as_str() {
                "INCH" => 25.4,
                "FOOT" => 304.8,
                "MILLIMETRE" | "MILLIMETER" => 1.0,
                "METRE" | "METER" => 1000.0,
                _ => 1.0,
            };
        }
    }
    1.0
}

/// The solids of a STEP file's text as one closed mesh, in millimetres.
pub fn read_step_mesh(content: &str, segs: usize) -> Result<Solid, String> {
    let data = match content.find("DATA;") {
        Some(i) => &content[i + 5..],
        None => return Err("not an ISO 10303-21 file (no DATA section)".into()),
    };
    let ents = Parser {
        s: data.as_bytes(),
        i: 0,
    }
    .entities();
    let scale = length_scale(&ents);
    let mut m = Model {
        ents,
        scale,
        step: 2.0 * PI / segs.max(8) as f64,
        edge_cache: HashMap::new(),
    };
    let mut shells: Vec<usize> = Vec::new();
    let mut ids: Vec<usize> = m.ents.keys().copied().collect();
    ids.sort();
    for id in &ids {
        let e = &m.ents[id];
        match e.name() {
            "MANIFOLD_SOLID_BREP" | "FACETED_BREP" => {
                if let Some(r) = e.args().get(1).and_then(|a| a.r()) {
                    shells.push(r);
                }
            }
            "BREP_WITH_VOIDS" => {
                if let Some(r) = e.args().get(1).and_then(|a| a.r()) {
                    shells.push(r);
                }
                for v in e.args().get(2).map(|a| a.list()).unwrap_or(&[]) {
                    if let Some(r) = v.r() {
                        shells.push(r);
                    }
                }
            }
            _ => {}
        }
    }
    if shells.is_empty() {
        return Err("the STEP file contains no solid".into());
    }
    let mut solids: Vec<Solid> = Vec::new();
    for sh in shells {
        let faces: Vec<usize> = m
            .ent(sh)
            .map(|e| {
                e.args()
                    .get(1)
                    .map(|a| a.list().iter().filter_map(|x| x.r()).collect())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let mut tm = TriMesh::new();
        for f in faces {
            if m.face(f, &mut tm).is_none() {
                return Err(format!("face #{f} could not be read"));
            }
        }
        let b = tm.bbox();
        let span = (0..3)
            .map(|k| b.max[k] - b.min[k])
            .fold(0.0, f64::max)
            .max(1e-9);
        let mut tm = tm.welded(1e-7 * span).conformed(1e-7 * span);
        if m.ent(sh)
            .map(|e| e.name() == "ORIENTED_CLOSED_SHELL")
            .unwrap_or(false)
        {
            tm.flip();
        }
        solids.push(Solid::from_mesh(tm));
    }
    // outer shells positive, voids negative: the solid is their sum
    let mut mesh = TriMesh::new();
    let mut outer_sign = 0.0;
    for s in &solids {
        let v = s.mesh().signed_volume();
        if outer_sign == 0.0 {
            outer_sign = v.signum();
        }
        mesh.extend(s.mesh());
    }
    if outer_sign < 0.0 {
        mesh.flip();
    }
    if mesh.signed_volume() <= 0.0 {
        return Err("the STEP solid encloses no volume".into());
    }
    Ok(Solid::from_mesh(mesh))
}

#[cfg(test)]
mod tests {
    /// A Ø20 x 30 boss (the `import_step` doc example): one cylindrical face
    /// closed by a seam edge, two planar caps.
    const BOSS: &str = r#"ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('boss: cylinder r=10 h=30'),'2;1');
FILE_NAME('boss.step','',(''),(''),'','','');
FILE_SCHEMA(('AUTOMOTIVE_DESIGN { 1 0 10303 214 1 1 1 1 }'));
ENDSEC;
DATA;
#1=APPLICATION_CONTEXT('automotive design');
#2=PRODUCT_CONTEXT('',#1,'mechanical');
#3=PRODUCT('boss','boss','',(#2));
#4=PRODUCT_DEFINITION_FORMATION('','',#3);
#5=PRODUCT_DEFINITION_CONTEXT('part definition',#1,'design');
#6=PRODUCT_DEFINITION('design','',#4,#5);
#7=PRODUCT_DEFINITION_SHAPE('','',#6);
#8=SHAPE_DEFINITION_REPRESENTATION(#7,#9);
#9=ADVANCED_BREP_SHAPE_REPRESENTATION('',(#10),#60);
#10=MANIFOLD_SOLID_BREP('',#11);
#11=CLOSED_SHELL('',(#12,#13,#14));
#12=ADVANCED_FACE('',(#15),#20,.T.);
#13=ADVANCED_FACE('',(#16),#21,.T.);
#14=ADVANCED_FACE('',(#17),#22,.F.);
#15=FACE_BOUND('',#18,.T.);
#16=FACE_BOUND('',#19,.T.);
#17=FACE_BOUND('',#23,.T.);
#18=EDGE_LOOP('',(#24,#25,#26,#27));
#19=EDGE_LOOP('',(#28));
#23=EDGE_LOOP('',(#29));
#24=ORIENTED_EDGE('',*,*,#46,.F.);
#25=ORIENTED_EDGE('',*,*,#47,.F.);
#26=ORIENTED_EDGE('',*,*,#45,.T.);
#27=ORIENTED_EDGE('',*,*,#47,.T.);
#28=ORIENTED_EDGE('',*,*,#46,.T.);
#29=ORIENTED_EDGE('',*,*,#45,.F.);
#20=CYLINDRICAL_SURFACE('',#34,10.);
#21=PLANE('',#35);
#22=PLANE('',#34);
#30=CARTESIAN_POINT('',(0.,0.,0.));
#31=CARTESIAN_POINT('',(0.,0.,30.));
#32=DIRECTION('',(0.,0.,1.));
#33=DIRECTION('',(1.,0.,0.));
#34=AXIS2_PLACEMENT_3D('',#30,#32,#33);
#35=AXIS2_PLACEMENT_3D('',#31,#32,#33);
#36=CARTESIAN_POINT('',(10.,0.,0.));
#37=CARTESIAN_POINT('',(10.,0.,30.));
#38=VERTEX_POINT('',#36);
#39=VERTEX_POINT('',#37);
#41=CIRCLE('',#34,10.);
#42=CIRCLE('',#35,10.);
#43=LINE('',#36,#44);
#44=VECTOR('',#32,1.);
#45=EDGE_CURVE('',#38,#38,#41,.T.);
#46=EDGE_CURVE('',#39,#39,#42,.T.);
#47=EDGE_CURVE('',#38,#39,#43,.T.);
#60=(GEOMETRIC_REPRESENTATION_CONTEXT(3)
GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT((#64))
GLOBAL_UNIT_ASSIGNED_CONTEXT((#61,#62,#63))
REPRESENTATION_CONTEXT('',''));
#61=(LENGTH_UNIT()NAMED_UNIT(*)SI_UNIT(.MILLI.,.METRE.));
#62=(NAMED_UNIT(*)PLANE_ANGLE_UNIT()SI_UNIT($,.RADIAN.));
#63=(NAMED_UNIT(*)SI_UNIT($,.STERADIAN.)SOLID_ANGLE_UNIT());
#64=UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-07),#61,'distance_accuracy_value','');
ENDSEC;
END-ISO-10303-21;
"#;

    #[test]
    fn reads_a_cylinder_boss() {
        let s = super::read_step_mesh(BOSS, 64).unwrap();
        let v = s.volume();
        let exact = std::f64::consts::PI * 100.0 * 30.0;
        assert!((v - exact).abs() < 0.005 * exact, "volume {v}");
        let b = s.bbox();
        assert!((b.max[2] - 30.0).abs() < 1e-9 && b.min[2].abs() < 1e-9);
        assert!((b.max[0] - 10.0).abs() < 1e-9);
        assert!(s.mesh().tris.len() < 1000);
    }
}
