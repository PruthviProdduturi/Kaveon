//! Spherical lengths in metres and polygon areas in square metres.
use super::*;
use std::f64::consts::{PI, TAU};

const EARTH_RADIUS_M: f64 = 6_371_010.;

fn unsupported(shape: &Shape, function: &str, types: &str) -> KaveonError {
    let actual = match shape {
        Shape::Point(_) => "POINT",
        Shape::MultiPoint(..) => "MULTI_POINT",
        Shape::Line(..) => "LINE_STRING",
        Shape::Polygon(..) => "POLYGON",
    };
    KaveonError::InvalidFunctionArgument(format!(
        "When applied to SphericalGeography inputs, {function} only supports {types}. Input type is: {actual}"
    ))
}

pub(super) fn length(s: &Shape) -> Result<Option<f64>> {
    if s.vertices().next().is_none() {
        return Ok(None);
    }
    let Shape::Line(points, _) = s else {
        return Err(unsupported(
            s,
            "ST_Length",
            "LINE_STRING or MULTI_LINE_STRING",
        ));
    };
    let mut km = 0.;
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        km += sphere::distance_km(a.y, a.x, b.y, b.x)?;
    }
    Ok(Some(km * 1000.))
}

fn turn(from: f64, to: f64) -> f64 {
    let d = to - from;
    if d > PI {
        d - TAU
    } else if d <= -PI {
        // Use (-π, π] so both exact reversals of a collinear loop count
        // in the same direction instead of looking like a polar enclosure.
        d + TAU
    } else {
        d
    }
}

fn half_latitude_tangent(lat: f64) -> f64 {
    // Half-latitudes stay in [-π/4, π/4]. The cosine is bounded away from
    // zero, so use the distance kernel's deterministic sine and cosine.
    let (s, c) = sphere::sin_cos_radians(lat * 0.5);
    s / c
}

// Integrate spherical excess along each great-circle arc. Start with the
// closing edge so cancellation between nearby terms follows Trino's order.
fn excess(ring: &[Point]) -> Result<f64> {
    if ring.is_empty() {
        return Ok(0.);
    }
    if ring.len() < 4 {
        return Err(KaveonError::InvalidFunctionArgument(
            "Polygon is not valid: a loop must have at least 3 vertices".into(),
        ));
    }
    let vertices = &ring[..ring.len() - 1];
    let mut a = vertices[vertices.len() - 1];
    let mut lat = a.y.to_radians();
    let mut lon = a.x.to_radians();
    let mut half = half_latitude_tangent(lat);
    let (mut sin_lat, mut cos_lat) = sphere::sin_cos_radians(lat);
    let (mut sum, mut turns) = (0., 0.);
    let (mut first, mut last) = (0., 0.);
    for (index, &b) in vertices.iter().enumerate() {
        if a.x == b.x && a.y == b.y {
            return Err(KaveonError::InvalidFunctionArgument(
                "Polygon is not valid: it has two identical consecutive vertices".into(),
            ));
        }
        let next_lon = b.x.to_radians();
        let delta = next_lon - lon;
        lat = b.y.to_radians();
        let next_half = half_latitude_tangent(lat);
        sum +=
            2. * libm::atan(libm::tan(delta * 0.5) * (half + next_half) / (1. + half * next_half));

        // Include both changes of bearing along each arc and the turns at
        // its endpoints. A loop enclosing a pole has zero net bearing turn.
        let (s, c) = sphere::sin_cos_radians(lat);
        let (sd, cd) = sphere::sin_cos_radians(delta);
        let start = libm::atan2(c * sd, cos_lat * s - sin_lat * c * cd);
        let end = libm::atan2(cos_lat * sd, cos_lat * s * cd - sin_lat * c);
        if index == 0 {
            first = start;
        } else {
            turns += turn(last, start);
        }
        turns += turn(start, end);
        last = end;
        (a, lon, half, sin_lat, cos_lat) = (b, next_lon, next_half, s, c);
    }
    turns += turn(last, first);
    if turns.abs() < PI {
        Ok((TAU - sum.abs()).abs())
    } else {
        Ok(sum.abs())
    }
}

pub(super) fn area(s: &Shape) -> Result<Option<f64>> {
    if s.vertices().next().is_none() {
        return Ok(None);
    }
    let Shape::Polygon(rings, _) = s else {
        return Err(unsupported(s, "ST_Area", "POLYGON or MULTI_POLYGON"));
    };
    let mut sum = excess(&rings[0])?;
    for hole in &rings[1..] {
        sum -= excess(hole)?;
    }
    Ok(Some(sum.abs() * EARTH_RADIUS_M * EARTH_RADIUS_M))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(wkt: &str) -> Shape {
        shapes::parse_text(wkt, false).unwrap()
    }

    #[test]
    fn spherical_lengths_and_empty_inputs() {
        for wkt in [
            "POINT EMPTY",
            "MULTIPOINT EMPTY",
            "LINESTRING EMPTY",
            "POLYGON EMPTY",
        ] {
            assert_eq!(area(&shape(wkt)).unwrap(), None);
            assert_eq!(length(&shape(wkt)).unwrap(), None);
        }
        let point = shape("POINT (0 0)");
        assert!(length(&point).is_err());
        assert!(area(&point).is_err());
        let multi = shape("MULTIPOINT ((1 2), (3 4))");
        assert!(length(&multi).is_err());
        assert!(area(&multi).is_err());
        let line = shape("LINESTRING (1 2, 3 4, 5 6)");
        assert_eq!(length(&line).unwrap(), Some(628184.980351043));
        assert!(area(&line).is_err());
    }

    #[test]
    fn reversals_and_southern_antimeridian() {
        assert_eq!(
            area(&shape("POLYGON ((0 0,1 0,2 0,0 0))")).unwrap(),
            Some(0.)
        );
        assert_eq!(
            area(&shape(
                "POLYGON ((179 -10,-179 -10,-179 -8,179 -8,179 -10))"
            ))
            .unwrap(),
            Some(48850614226.45298)
        );
    }

    #[test]
    fn spherical_excess_matches_trino_483() {
        for (wkt, expected) in [
            ("POLYGON ((0 0,1 0,1 1,0 1,0 0))", 12364036567.076416),
            ("POLYGON ((0 0,0 1,1 1,1 0,0 0))", 12364036567.076416),
            (
                "POLYGON ((179 0,-179 0,-179 1,179 1,179 0))",
                24729955949.886307,
            ),
            (
                "POLYGON ((-120 80,0 80,120 80,-120 80))",
                1620544278133.0164,
            ),
            (
                "POLYGON ((0 0,6 0,6 6,0 6,0 0),(1 1,3 1,3 3,1 3,1 1))",
                395275784396.00116,
            ),
        ] {
            let polygon = shape(wkt);
            let actual = area(&polygon).unwrap().unwrap();
            assert!(
                (actual - expected).abs() <= expected * 1e-14,
                "{wkt}: {actual}"
            );
            assert!(length(&polygon).is_err());
        }
        assert!(area(&shape("POLYGON ((0 0,1 0,1 0,1 1,0 0))")).is_err());
    }
}
