use super::{Point, codec};
use codec::{coordinate, invalid_wkb, ordinate, read, strip_tag};
use kaveon_core::{KaveonError, Result};
use std::fmt::Write;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Shape {
    Point(Point),
    MultiPoint(Vec<Point>, i32),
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

fn text_vertex(item: &str, srid: i32, z: bool) -> Option<Point> {
    let mut parts = item.split_whitespace();
    let x = coordinate(parts.next()?)?;
    let y = coordinate(parts.next()?)?;
    let height = match parts.next() {
        Some(raw) => Some(coordinate(raw)?),
        None if z => return None,
        None => None,
    };
    parts.next().is_none().then_some(Point {
        x,
        y,
        z: height.filter(|v| !v.is_nan()),
        srid,
        empty: false,
    })
}

fn text_multipoint(body: &str, srid: i32, z: bool, wkt: &str) -> Result<Shape> {
    let invalid = || KaveonError::InvalidFunctionArgument(format!("Invalid WKT: {wkt}"));
    let mut rest = body.trim_start();
    // The legacy unparenthesized form accepts coordinates directly. The
    // standard form uses a pair of parentheses or EMPTY for each member.
    let wrapped = rest.starts_with('(') || strip_tag(rest, "EMPTY").is_some();
    let mut points = Vec::new();
    loop {
        rest = rest.trim_start();
        if let Some(tail) = rest.strip_prefix('(') {
            let (item, tail) = tail.split_once(')').ok_or_else(invalid)?;
            points.push(text_vertex(item, srid, z).ok_or_else(invalid)?);
            rest = tail.trim_start();
        } else if wrapped {
            rest = strip_tag(rest, "EMPTY").ok_or_else(invalid)?.trim_start();
            points.push(Point {
                x: f64::NAN,
                y: f64::NAN,
                z: None,
                srid,
                empty: true,
            });
        } else {
            let end = rest.find([',', ')']).ok_or_else(invalid)?;
            points.push(text_vertex(&rest[..end], srid, z).ok_or_else(invalid)?);
            rest = &rest[end..];
        }
        if rest.starts_with(')') {
            break;
        }
        rest = rest.strip_prefix(',').ok_or_else(invalid)?;
    }
    Ok(Shape::MultiPoint(points, srid))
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
        points.push(text_vertex(item, srid, z).ok_or_else(invalid)?);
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
    let Some((tag, rest)) = ["LINESTRING", "POLYGON", "MULTIPOINT"]
        .into_iter()
        .find_map(|tag| strip_tag(wkt.trim_start(), tag).map(|rest| (tag, rest)))
    else {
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
        return Ok(match tag {
            "LINESTRING" => Shape::Line(Vec::new(), srid),
            "MULTIPOINT" => Shape::MultiPoint(Vec::new(), srid),
            _ => Shape::Polygon(Vec::new(), srid),
        });
    }
    let body = rest.trim_start();
    if !body.starts_with('(') {
        return Err(invalid());
    }
    if tag == "MULTIPOINT" {
        return text_multipoint(&body[1..], srid, after_z.is_some(), wkt);
    }
    if tag == "LINESTRING" {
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
    if !matches!(base, 2..=4 | 1002..=1004) {
        return codec::parse_binary(input).map(Shape::Point);
    }
    let z = kind & Z != 0 || base >= 1000;
    let srid = if kind & SRID != 0 {
        i32::from_be_bytes(read(&mut data, little)?)
    } else {
        0
    };
    if matches!(base, 4 | 1004) {
        // Every member has a complete point header with its own byte order.
        // Restrict children to points, without recursing on untrusted types.
        let n = count(&mut data, little, 21)?;
        let mut points = Vec::new();
        points.try_reserve_exact(n).map_err(|_| invalid_wkb())?;
        for _ in 0..n {
            let (&order, mut child) = data.split_first().ok_or_else(invalid_wkb)?;
            let kind = u32::from_be_bytes(read(&mut child, order == 1)?);
            let child_base = kind & !(SRID | Z);
            if !matches!(child_base, 1 | 1001) {
                return Err(invalid_wkb());
            }
            let has_z = kind & Z != 0 || child_base == 1001;
            let len = 21 + 4 * usize::from(kind & SRID != 0) + 8 * usize::from(has_z);
            let (member, remaining) = data.split_at_checked(len).ok_or_else(invalid_wkb)?;
            let mut point = codec::parse_binary(member)?;
            point.srid = srid;
            points.push(point);
            data = remaining;
        }
        return Ok(Shape::MultiPoint(points, srid));
    }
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
        Shape::MultiPoint(points, srid) => ("MULTIPOINT", *srid, has_z(points)),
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
        Shape::MultiPoint(points, _) if points.is_empty() => out.push_str("EMPTY"),
        Shape::MultiPoint(points, _) => {
            out.push('(');
            for (i, point) in points.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if point.empty {
                    out.push_str("EMPTY");
                } else {
                    write_points(&mut out, std::slice::from_ref(point), z);
                }
            }
            out.push(')');
        }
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

fn write_vertex(out: &mut Vec<u8>, point: &Point, z: bool) {
    for value in [point.x, point.y]
        .into_iter()
        .chain(z.then_some(point.z.unwrap_or(f64::NAN)))
    {
        let value = if point.empty || value.is_nan() {
            f64::NAN
        } else {
            value
        };
        out.extend_from_slice(&value.to_be_bytes());
    }
}

fn write_binary_points(out: &mut Vec<u8>, points: &[Point], z: bool) {
    out.extend_from_slice(&(points.len() as u32).to_be_bytes());
    for point in points {
        write_vertex(out, point, z);
    }
}

pub(super) fn as_binary(shape: &Shape, extended: bool) -> Vec<u8> {
    let (base, srid, z) = match shape {
        Shape::Point(p) => return codec::as_binary(*p, extended),
        Shape::MultiPoint(points, srid) => (4, *srid, has_z(points)),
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
        Shape::MultiPoint(points, _) => {
            out.extend_from_slice(&(points.len() as u32).to_be_bytes());
            let tag = if !z {
                1
            } else if extended {
                Z | 1
            } else {
                1001
            };
            for point in points {
                out.push(0);
                out.extend_from_slice(&tag.to_be_bytes());
                write_vertex(&mut out, point, z);
            }
        }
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
            "MULTIPOINT EMPTY",
            "MULTIPOINT ((1 2))",
            "MULTIPOINT ((1 2), (3 4))",
            "MULTIPOINT Z ((1 2 3), (4 5 6))",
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
    fn multipoint_normalizes_text_and_emits_nested_point_headers() {
        let shape = parse_text("srid=4326;multipoint(1 2,3 4 5)", true).unwrap();
        assert_eq!(
            as_text(&shape, true),
            "SRID=4326;MULTIPOINT Z ((1 2 NaN), (3 4 5))"
        );
        let ewkb = as_binary(&shape, true);
        assert_eq!(
            &ewkb[..18],
            &[0, 160, 0, 0, 4, 0, 0, 16, 230, 0, 0, 0, 2, 0, 128, 0, 0, 1]
        );
        assert_eq!(parse_binary(&ewkb).unwrap(), shape);
        let wkb = as_binary(&shape, false);
        assert_eq!(&wkb[..14], &[0, 0, 0, 3, 236, 0, 0, 0, 2, 0, 0, 0, 3, 233]);
    }

    #[test]
    fn multipoint_keeps_empty_members_and_handles_mixed_endianness() {
        let text = "MULTIPOINT Z (EMPTY, (1 2 3), EMPTY)";
        let shape = parse_text(text, false).unwrap();
        for extended in [true, false] {
            let bytes = as_binary(&shape, extended);
            assert_eq!(as_text(&parse_binary(&bytes).unwrap(), false), text);
        }
        let mut bytes = vec![0, 0, 0, 0, 4, 0, 0, 0, 1, 1, 1, 0, 0, 0];
        bytes.extend_from_slice(&1.0f64.to_le_bytes());
        bytes.extend_from_slice(&2.0f64.to_le_bytes());
        assert_eq!(
            as_text(&parse_binary(&bytes).unwrap(), false),
            "MULTIPOINT ((1 2))"
        );
        bytes[10] = 4;
        assert!(parse_binary(&bytes).is_err());
        for text in [
            "MULTIPOINT ()",
            "MULTIPOINT ((1 2),3 4)",
            "MULTIPOINT Z (1 2)",
            "MULTIPOINT (1 2,EMPTY)",
            "MULTIPOINT ((1 2)",
        ] {
            assert!(parse_text(text, false).is_err(), "{text}");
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
        for kind in [2, 3, 4] {
            assert!(parse_binary(&[0, 0, 0, 0, kind, 255, 255, 255, 255]).is_err());
        }
        assert!(parse_binary(&[0, 0, 0, 0, 3, 0, 0, 0, 1, 255, 255, 255, 255]).is_err());
    }
}
