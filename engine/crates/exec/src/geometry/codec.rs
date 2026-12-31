use super::Point;
use kaveon_core::{KaveonError, Result};

const SRID: u32 = 0x2000_0000;
const Z: u32 = 0x8000_0000;

fn empty(srid: i32) -> Point {
    Point {
        x: f64::NAN,
        y: f64::NAN,
        z: None,
        srid,
        empty: true,
    }
}

pub(super) fn strip_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (head, rest) = text.split_at_checked(tag.len())?;
    head.eq_ignore_ascii_case(tag).then_some(rest)
}

pub(super) fn coordinate(text: &str) -> Option<f64> {
    if text.eq_ignore_ascii_case("NaN") {
        return Some(f64::NAN);
    }
    // The text reader accepts Infinity, while the writer abbreviates it.
    if !matches!(text, "Infinity" | "+Infinity" | "-Infinity")
        && !text
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E'))
    {
        return None;
    }
    text.parse().ok()
}

pub(super) fn parse_text(input: &str, extended: bool) -> Result<Point> {
    let (srid, wkt) = if extended && let Some(rest) = strip_tag(input, "SRID=") {
        let invalid = || KaveonError::InvalidFunctionArgument(format!("Invalid EWKT: {input}"));
        let (id, wkt) = rest.split_once(';').ok_or_else(invalid)?;
        (id.parse::<i32>().map_err(|_| invalid())?, wkt)
    } else {
        (0, input)
    };
    let invalid = || KaveonError::InvalidFunctionArgument(format!("Invalid WKT: {wkt}"));
    let after_point = strip_tag(wkt.trim_start(), "POINT").ok_or_else(invalid)?;
    let after_z = strip_tag(after_point.trim_start(), "Z");
    let rest = after_z.unwrap_or(after_point);
    if rest.starts_with(char::is_whitespace)
        && rest
            .split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("EMPTY"))
    {
        return Ok(empty(srid));
    }
    // As in Trino, consume the first complete geometry.
    let (body, _) = rest
        .trim_start()
        .strip_prefix('(')
        .and_then(|s| s.split_once(')'))
        .ok_or_else(invalid)?;
    let mut parts = body.split_whitespace();
    let x = parts.next().and_then(coordinate).ok_or_else(invalid)?;
    let y = parts.next().and_then(coordinate).ok_or_else(invalid)?;
    let z = match parts.next() {
        Some(raw) => Some(coordinate(raw).ok_or_else(invalid)?),
        None if after_z.is_some() => return Err(invalid()),
        None => None,
    };
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(Point {
        x,
        y,
        z: z.filter(|z| !z.is_nan()),
        srid,
        empty: false,
    })
}

pub(super) fn invalid_wkb() -> KaveonError {
    KaveonError::InvalidFunctionArgument("Invalid WKB".into())
}

pub(super) fn read<const N: usize>(input: &mut &[u8], little: bool) -> Result<[u8; N]> {
    let (head, tail) = input.split_first_chunk::<N>().ok_or_else(invalid_wkb)?;
    *input = tail;
    let mut bytes = *head;
    if little {
        bytes.reverse();
    }
    Ok(bytes)
}

pub(super) fn parse_binary(input: &[u8]) -> Result<Point> {
    let Some((&order, mut data)) = input.split_first() else {
        return Err(KaveonError::Execution("shape is empty".into()));
    };
    let little = order == 1;
    let kind = u32::from_be_bytes(read(&mut data, little)?);
    let has_z = match kind & !(SRID | Z) {
        1 => kind & Z != 0,
        1001 => true,
        _ => return Err(invalid_wkb()),
    };
    let srid = if kind & SRID != 0 {
        i32::from_be_bytes(read(&mut data, little)?)
    } else {
        0
    };
    let mut next = || read(&mut data, little).map(f64::from_be_bytes);
    let x = next()?;
    let y = next()?;
    let z = has_z.then(next).transpose()?.filter(|v| !v.is_nan());
    if x.is_nan() || y.is_nan() {
        return Ok(empty(srid));
    }
    Ok(Point {
        x,
        y,
        z,
        srid,
        empty: false,
    })
}

pub(super) fn ordinate(value: f64) -> String {
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Inf"
        } else {
            "Inf"
        }
        .into();
    }
    let shortest = value.to_string();
    if shortest
        .split_once('.')
        .is_some_and(|(_, digits)| digits.len() > 16)
    {
        return format!("{value:.16}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned();
    }
    shortest
}

pub(super) fn as_text(p: Point, extended: bool) -> String {
    let prefix = if extended && p.srid != 0 {
        format!("SRID={};", p.srid)
    } else {
        String::new()
    };
    if p.empty {
        return format!("{prefix}POINT EMPTY");
    }
    let x = ordinate(p.x);
    let y = ordinate(p.y);
    match p.z.filter(|v| !v.is_nan()) {
        Some(z) => format!("{prefix}POINT Z ({x} {y} {})", ordinate(z)),
        None => format!("{prefix}POINT ({x} {y})"),
    }
}

pub(super) fn as_binary(p: Point, extended: bool) -> Vec<u8> {
    let z = p.z.filter(|v| !p.empty && !v.is_nan());
    let kind = match (extended, z.is_some()) {
        (false, false) => 1,
        (false, true) => 1001,
        (true, false) => SRID | 1,
        (true, true) => SRID | Z | 1,
    };
    let mut bytes = Vec::with_capacity(33);
    bytes.push(0); // big endian
    bytes.extend_from_slice(&kind.to_be_bytes());
    if extended {
        bytes.extend_from_slice(&p.srid.to_be_bytes());
    }
    for v in [p.x, p.y].into_iter().chain(z) {
        let value = if p.empty || v.is_nan() { f64::NAN } else { v };
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srid_and_z_round_trip_with_both_binary_headers() {
        let point = parse_text("srid=4326;point(1 2 3)", true).unwrap();
        assert_eq!(as_text(point, true), "SRID=4326;POINT Z (1 2 3)");
        assert_eq!(as_text(point, false), "POINT Z (1 2 3)");
        let standard = as_binary(point, false);
        assert_eq!(&standard[..5], &[0, 0, 0, 3, 233]);
        assert_eq!(parse_binary(&standard).unwrap(), Point { srid: 0, ..point });
        let extended = as_binary(point, true);
        assert_eq!(&extended[..9], &[0, 160, 0, 0, 1, 0, 0, 16, 230]);
        assert_eq!(parse_binary(&extended).unwrap(), point);
        for len in 0..extended.len() {
            assert!(parse_binary(&extended[..len]).is_err());
        }
    }

    #[test]
    fn little_endian_xy_and_default_srid() {
        let mut bytes = vec![1, 1, 0, 0, 0];
        bytes.extend_from_slice(&1.0f64.to_le_bytes());
        bytes.extend_from_slice(&(-2.5f64).to_le_bytes());
        let p = parse_binary(&bytes).unwrap();
        assert_eq!(as_text(p, true), "POINT (1 -2.5)");
        assert_eq!(&as_binary(p, true)[..9], &[0, 32, 0, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn empty_points_and_nan_coordinates_differ_only_in_text() {
        let p = parse_text("POINT Z EMPTY", false).unwrap();
        let nan = parse_text("POINT (NaN NaN)", false).unwrap();
        assert_eq!(as_text(p, false), "POINT EMPTY");
        assert_eq!(as_text(nan, false), "POINT (NaN NaN)");
        assert_eq!(as_binary(p, false), as_binary(nan, false));
        assert!(parse_binary(&as_binary(nan, true)).unwrap().empty);
        let p = parse_text("POINT (-0 1e-17)", false).unwrap();
        assert_eq!(as_text(p, false), "POINT (-0 0)");
    }

    #[test]
    fn invalid_coordinates_and_srid_are_rejected() {
        for text in [
            "",
            "POINT(1)",
            "POINT(1,2)",
            "POINT Z(1 2)",
            "POINT (1 2 3 4)",
            "SRID=1;POINT (1 2)",
        ] {
            assert!(matches!(
                parse_text(text, false),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
        assert!(parse_text("SRID=2147483648;POINT (1 2)", true).is_err());
        assert!(parse_binary(&[0; 21]).is_err());
    }
}
