//! DXF export of sheet-metal flat patterns.
//!
//! A byte-for-byte port of the OCCT adapter's writer (kernel-replicad
//! `nodes/sheetmetal/dxfExport.ts`): an AutoCAD R12 ASCII file, units mm
//! (`$INSUNITS` 4), three layers:
//!
//! - `OUTLINE` (colour 7): one closed `LWPOLYLINE` per outline of the
//!   [`FlatPattern`] (each flange, each bend-allowance strip, each cut-out);
//! - `BEND_UP` (colour 1) / `BEND_DOWN` (colour 5): one `LINE` per bend line,
//!   by the sign of its angle.
//!
//! Coordinates are in the fixed flange's local 2D frame, as replicad's.

use crate::nodes::sheet_metal::FlatPattern;

/// JavaScript's `String(number)` for the values a flat pattern holds:
/// shortest round-trip digits, `-0` written as `0`.
fn num(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if !v.is_finite() {
        return if v.is_nan() {
            "NaN".into()
        } else if v > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let a = v.abs();
    if (1e-7..1e21).contains(&a) {
        format!("{v}")
    } else {
        // JS switches to exponent form outside [1e-7, 1e21): "1e-8", "1.5e+21".
        let s = format!("{v:e}");
        match s.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
            _ => s,
        }
    }
}

/// The DXF text of a flat pattern (see the module docs).
pub fn write_dxf(pattern: &FlatPattern) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut out = |code: i32, value: String| {
        lines.push(code.to_string());
        lines.push(value);
    };
    // HEADER
    out(0, "SECTION".into());
    out(2, "HEADER".into());
    out(9, "$ACADVER".into());
    out(1, "AC1009".into());
    out(9, "$INSUNITS".into());
    out(70, "4".into());
    out(0, "ENDSEC".into());
    // TABLES (layers only)
    out(0, "SECTION".into());
    out(2, "TABLES".into());
    out(0, "TABLE".into());
    out(2, "LAYER".into());
    out(70, "3".into());
    for (name, colour) in [("OUTLINE", 7), ("BEND_UP", 1), ("BEND_DOWN", 5)] {
        out(0, "LAYER".into());
        out(2, name.into());
        out(70, "0".into());
        out(62, colour.to_string());
        out(6, "CONTINUOUS".into());
    }
    out(0, "ENDTAB".into());
    out(0, "ENDSEC".into());
    // ENTITIES
    out(0, "SECTION".into());
    out(2, "ENTITIES".into());
    for o in &pattern.outlines {
        if o.polyline.len() < 2 {
            continue;
        }
        out(0, "LWPOLYLINE".into());
        out(8, "OUTLINE".into());
        out(90, o.polyline.len().to_string());
        out(70, "1".into());
        for p in &o.polyline {
            out(10, num(p[0]));
            out(20, num(p[1]));
        }
    }
    for b in &pattern.bend_lines {
        let layer = if b.angle >= 0.0 {
            "BEND_UP"
        } else {
            "BEND_DOWN"
        };
        out(0, "LINE".into());
        out(8, layer.into());
        out(10, num(b.start[0]));
        out(20, num(b.start[1]));
        out(30, "0".into());
        out(11, num(b.end[0]));
        out(21, num(b.end[1]));
        out(31, "0".into());
    }
    out(0, "ENDSEC".into());
    out(0, "EOF".into());
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodes::sheet_metal::{FlatBendLine, FlatOutline};

    #[test]
    fn numbers_print_like_javascript() {
        assert_eq!(num(-30.0), "-30");
        assert_eq!(num(-0.0), "0");
        assert_eq!(num(-22.953097094374407), "-22.953097094374407");
        assert_eq!(num(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(num(1e-8), "1e-8");
        assert_eq!(num(2e21), "2e+21");
    }

    #[test]
    fn writes_replicads_layout() {
        let p = FlatPattern {
            outlines: vec![FlatOutline {
                id: "f".into(),
                polyline: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 5.0]],
            }],
            bend_lines: vec![FlatBendLine {
                id: "b".into(),
                angle: -1.0,
                start: [0.0, 5.0],
                end: [10.0, 5.0],
            }],
        };
        let d = write_dxf(&p);
        assert!(d.starts_with("0\nSECTION\n2\nHEADER\n9\n$ACADVER\n1\nAC1009\n"));
        assert!(d.contains("0\nLWPOLYLINE\n8\nOUTLINE\n90\n3\n70\n1\n10\n0\n20\n0\n10\n10\n"));
        assert!(d.contains("0\nLINE\n8\nBEND_DOWN\n10\n0\n20\n5\n30\n0\n11\n10\n21\n5\n31\n0\n"));
        assert!(d.ends_with("0\nENDSEC\n0\nEOF\n"));
    }
}
