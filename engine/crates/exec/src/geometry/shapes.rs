use super::{Point, codec};
use codec::{coordinate, invalid_wkb, ordinate, read, strip_tag};
use kaveon_core::{KaveonError, Result};
use std::fmt::Write;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Shape {
    Point(Point),
    Line(Vec<Point>, i32),
    Polygon(Vec<Vec<Point>>, i32),
}

const SRID: u32 = 0x2000_0000;
const Z: u32 = 0x8000_0000;

fn closed(points: &[Point]) -> bool {
    match (points.first(), points.last()) {
        (Some(a), Some(b)) => a.x == b.x && a.y == b.y,
        _ => true,
    }
}

fn polygon(mut rings: Vec<Vec<Point>>, srid: i32) -> Result<Shape> {
    if rings.first().is_some_and(Vec::is_empty) {
        if rings.iter().any(|ring| !ring.is_empty()) {
            return Err(KaveonError::Execution(
                "shell is empty but holes are not".into(),
            ));
        }
        rings.clear();
    }
    Ok(Shape::Polygon(rings, srid))
}

fn text_points<'a>(input: &'a str, srid: i32, z: bool, wkt: &str) -> Result<(Vec<Point>, &'a str)> {
    let invalid = || KaveonError::InvalidFunctionArgument(format!("Invalid WKT: {wkt}"));
    if let Some(rest) = strip_tag(input, "EMPTY") {
        return Ok((Vec::new(), rest));
    }
    let (body, rest) = input
        .strip_prefix('(')
        .and_then(|s| s.split_once(')'))
        .ok_or_else(invalid)?;
    let mut points = Vec::new();
    for item in body.split(',') {
        let mut parts = item.split_whitespace();
        let x = parts.next().and_then(coordinate).ok_or_else(invalid)?;
        let y = parts.next().and_then(coordinate).ok_or_else(invalid)?;
        let height = match parts.next() {
            Some(raw) => Some(coordinate(raw).ok_or_else(invalid)?),
            None if z => return Err(invalid()),
            None => None,
        };
        if parts.next().is_some() {
            return Err(invalid());
        }
        points.push(Point {
            x,
            y,
            z: height.filter(|v| !v.is_nan()),
            srid,
            empty: false,
        });
    }
    if points.len() == 1 {
        return Err(KaveonError::Execution(
            "Invalid number of points in LineString (found 1 - must be 0 or >= 2)".into(),
        ));
    }
    Ok((points, rest))
}

pub(super) fn parse_text(input: &str, extended: bool) -> Result<Shape> {
    let (srid, wkt) = if extended && let Some(rest) = strip_tag(input, "SRID=") {
        let invalid = || KaveonError::InvalidFunctionArgument(format!("Invalid EWKT: {input}"));
        let (id, wkt) = rest.split_once(';').ok_or_else(invalid)?;
        (id.parse::<i32>().map_err(|_| invalid())?, wkt)
    } else {
        (0, input)
    };
    let invalid = || KaveonError::InvalidFunctionArgument(format!("Invalid WKT: {wkt}"));
    let (line, rest) = if let Some(rest) = strip_tag(wkt.trim_start(), "LINESTRING") {
        (true, rest)
    } else if let Some(rest) = strip_tag(wkt.trim_start(), "POLYGON") {
        (false, rest)
    } else {
        return codec::parse_text(input, extended).map(Shape::Point);
    };
    let after_z = strip_tag(rest.trim_start(), "Z");
    let rest = after_z.unwrap_or(rest);
    if rest.starts_with(char::is_whitespace)
        && rest
            .split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("EMPTY"))
    {
        return Ok(if line {
            Shape::Line(Vec::new(), srid)
        } else {
            Shape::Polygon(Vec::new(), srid)
        });
    }
    let body = rest.trim_start();
    if !body.starts_with('(') {
        return Err(invalid());
    }
    if line {
        let (points, _) = text_points(body, srid, after_z.is_some(), wkt)?;
        return Ok(Shape::Line(points, srid));
    }
    let mut rings = Vec::new();
    let mut rest = &body[1..];
    loop {
        let (ring, tail) = text_points(rest.trim_start(), srid, after_z.is_some(), wkt)?;
        if !closed(&ring) {
            return Err(KaveonError::Execution(
                "Points of LinearRing do not form a closed linestring".into(),
            ));
        }
        if ring.len() == 2 {
            return Err(KaveonError::Execution(
                "Invalid number of points in LinearRing (found 2 - must be 0 or >= 3)".into(),
            ));
        }
        rings.push(ring);
        let tail = tail.trim_start();
        if tail.starts_with(')') {
            break;
        }
        rest = tail.strip_prefix(',').ok_or_else(invalid)?;
    }
    polygon(rings, srid)
}

fn count(data: &mut &[u8], little: bool, stride: usize) -> Result<usize> {
    let size = u32::from_be_bytes(read(data, little)?) as usize;
    if size > data.len() / stride {
        return Err(invalid_wkb());
    }
    Ok(size)
}

fn binary_points(
    data: &mut &[u8],
    little: bool,
    srid: i32,
    z: bool,
    ring: bool,
) -> Result<Vec<Point>> {
    let n = count(data, little, if z { 24 } else { 16 })?;
    let mut points = Vec::new();
    points.try_reserve_exact(n).map_err(|_| invalid_wkb())?;
    for _ in 0..n {
        let mut next = || read(data, little).map(f64::from_be_bytes);
        let x = next()?;
        let y = next()?;
        let z = z.then(next).transpose()?.filter(|v| !v.is_nan());
        points.push(Point {
            x,
            y,
            z,
            srid,
            empty: false,
        });
    }
    // Unlike WKT, Trino's binary reader repairs short lines and open rings.
    if let Some(&first) = points.first() {
        if ring && (n < 4 || !closed(&points)) {
            points.resize(4.max(n + 1), first);
        } else if n == 1 {
            points.push(first);
        }
    }
    Ok(points)
}

pub(super) fn parse_binary(input: &[u8]) -> Result<Shape> {
    decode_binary(input, true)
}

// Preserve valid three-vertex WKT rings in internal Arrow payloads. Repair
// short rings only on external WKB import, where that behavior is expected.
pub(super) fn decode_binary(input: &[u8], repair_rings: bool) -> Result<Shape> {
    let Some((&order, mut data)) = input.split_first() else {
        return codec::parse_binary(input).map(Shape::Point);
    };
    let little = order == 1;
    let kind = u32::from_be_bytes(read(&mut data, little)?);
    let base = kind & !(SRID | Z);
    if !matches!(base, 2 | 3 | 1002 | 1003) {
        return codec::parse_binary(input).map(Shape::Point);
    }
    let z = kind & Z != 0 || base >= 1000;
    let srid = if kind & SRID != 0 {
        i32::from_be_bytes(read(&mut data, little)?)
    } else {
        0
    };
    if matches!(base, 2 | 1002) {
        return Ok(Shape::Line(
            binary_points(&mut data, little, srid, z, false)?,
            srid,
        ));
    }
    let n = count(&mut data, little, 4)?;
    let mut rings = Vec::new();
    for _ in 0..n {
        rings.push(binary_points(&mut data, little, srid, z, repair_rings)?);
    }
    polygon(rings, srid)
}

fn has_z(points: &[Point]) -> bool {
    points.iter().any(|p| p.z.is_some_and(|v| !v.is_nan()))
}

fn write_points(out: &mut String, points: &[Point], z: bool) {
    if points.is_empty() {
        out.push_str("EMPTY");
        return;
    }
    out.push('(');
    for (i, point) in points.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&ordinate(point.x));
        out.push(' ');
        out.push_str(&ordinate(point.y));
        if z {
            out.push(' ');
            out.push_str(&ordinate(point.z.unwrap_or(f64::NAN)));
        }
    }
    out.push(')');
}

pub(super) fn as_text(shape: &Shape, extended: bool) -> String {
    let (tag, srid, z) = match shape {
        Shape::Point(p) => return codec::as_text(*p, extended),
        Shape::Line(points, srid) => ("LINESTRING", *srid, has_z(points)),
        Shape::Polygon(rings, srid) => ("POLYGON", *srid, rings.iter().any(|ring| has_z(ring))),
    };
    let mut out = String::new();
    if extended && srid != 0 {
        let _ = write!(out, "SRID={srid};");
    }
    out.push_str(tag);
    out.push_str(if z { " Z " } else { " " });
    match shape {
        Shape::Line(points, _) => write_points(&mut out, points, z),
        Shape::Polygon(rings, _) if rings.is_empty() => out.push_str("EMPTY"),
        Shape::Polygon(rings, _) => {
            out.push('(');
            for (i, ring) in rings.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_points(&mut out, ring, z);
            }
            out.push(')');
        }
        Shape::Point(_) => unreachable!(),
    }
    out
}

fn write_binary_points(out: &mut Vec<u8>, points: &[Point], z: bool) {
    out.extend_from_slice(&(points.len() as u32).to_be_bytes());
    for point in points {
        for value in [point.x, point.y]
            .into_iter()
            .chain(z.then_some(point.z.unwrap_or(f64::NAN)))
        {
            let value = if value.is_nan() { f64::NAN } else { value };
            out.extend_from_slice(&value.to_be_bytes());
        }
    }
}

pub(super) fn as_binary(shape: &Shape, extended: bool) -> Vec<u8> {
    let (base, srid, z) = match shape {
        Shape::Point(p) => return codec::as_binary(*p, extended),
        Shape::Line(points, srid) => (2, *srid, has_z(points)),
        Shape::Polygon(rings, srid) => (3, *srid, rings.iter().any(|ring| has_z(ring))),
    };
    let kind = if extended {
        base | SRID | if z { Z } else { 0 }
    } else {
        base + if z { 1000 } else { 0 }
    };
    let mut out = vec![0];
    out.extend_from_slice(&kind.to_be_bytes());
    if extended {
        out.extend_from_slice(&srid.to_be_bytes());
    }
    match shape {
        Shape::Line(points, _) => write_binary_points(&mut out, points, z),
        Shape::Polygon(rings, _) => {
            out.extend_from_slice(&(rings.len() as u32).to_be_bytes());
            for ring in rings {
                write_binary_points(&mut out, ring, z);
            }
        }
        Shape::Point(_) => unreachable!(),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_shapes_and_reject_truncated_wkb() {
        for text in [
            "POINT (1 2)",
            "LINESTRING EMPTY",
            "POLYGON EMPTY",
            "LINESTRING (1 2, 3 4)",
            "LINESTRING Z (1 2 3, 4 5 6)",
            "POLYGON ((0 0, 5 0, 5 5, 0 0), (1 1, 2 1, 2 2, 1 1))",
            "POLYGON Z ((0 0 1, 1 1 2, 2 0 3, 0 0 4))",
        ] {
            for extended in [false, true] {
                let input = if extended {
                    format!("SRID=4326;{text}")
                } else {
                    text.to_owned()
                };
                let shape = parse_text(&input, extended).unwrap();
                assert_eq!(as_text(&shape, false), text);
                assert_eq!(as_text(&shape, extended), input);
                let bytes = as_binary(&shape, extended);
                assert_eq!(parse_binary(&bytes).unwrap(), shape);
                for end in 0..bytes.len() {
                    assert!(
                        parse_binary(&bytes[..end]).is_err(),
                        "{input} truncated at {end}"
                    );
                }
            }
        }
    }

    #[test]
    fn mixed_dimensions_fill_missing_z_and_use_iso_or_ewkb_tags() {
        let line = parse_text("linestring (1 2,3 4 5)", false).unwrap();
        assert_eq!(as_text(&line, false), "LINESTRING Z (1 2 NaN, 3 4 5)");
        assert_eq!(&as_binary(&line, false)[..5], &[0, 0, 0, 3, 234]);
        assert_eq!(&as_binary(&line, true)[..9], &[0, 160, 0, 0, 2, 0, 0, 0, 0]);
        assert_eq!(parse_binary(&as_binary(&line, true)).unwrap(), line);
        assert_eq!(
            as_text(&parse_text("POLYGON Z EMPTY", false).unwrap(), true),
            "POLYGON EMPTY"
        );
    }

    #[test]
    fn binary_reader_repairs_short_lines_and_open_rings() {
        let mut line = vec![1, 2, 0, 0, 0, 1, 0, 0, 0];
        line.extend_from_slice(&1.0f64.to_le_bytes());
        line.extend_from_slice(&2.0f64.to_le_bytes());
        assert_eq!(
            as_text(&parse_binary(&line).unwrap(), false),
            "LINESTRING (1 2, 1 2)"
        );
        let mut ring = vec![1, 3, 0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0];
        for value in [0.0f64, 0.0, 1.0, 2.0, 3.0, 4.0] {
            ring.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            as_text(&parse_binary(&ring).unwrap(), false),
            "POLYGON ((0 0, 1 2, 3 4, 0 0))"
        );
    }

    #[test]
    fn rejects_invalid_wkt_and_oversized_binary_counts() {
        for bad in [
            "LINESTRING ()",
            "LINESTRING(1 2)",
            "LINESTRING Z(1 2, 2 3)",
            "POLYGON()",
            "POLYGON((0 0, 1 1, 2 2))",
            "POLYGON((0 0,0 0))",
            "POLYGON ((0 0, 1 1, 0 0)",
            "POLYGON (EMPTY,(0 0,1 1,0 0))",
        ] {
            assert!(parse_text(bad, false).is_err(), "{bad}");
        }
        for kind in [2, 3] {
            assert!(parse_binary(&[0, 0, 0, 0, kind, 255, 255, 255, 255]).is_err());
        }
        assert!(parse_binary(&[0, 0, 0, 0, 3, 0, 0, 0, 1, 255, 255, 255, 255]).is_err());
    }
}
