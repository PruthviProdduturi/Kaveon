use super::{Point, Shape};
use kaveon_core::{KaveonError, Result};
use serde_json::Value;

fn invalid(reason: &str) -> KaveonError {
    KaveonError::InvalidFunctionArgument(format!("Invalid GeoJSON: {reason}"))
}

fn srid(root: &Value) -> Result<i32> {
    match root.get("crs") {
        None | Some(Value::Null) => Ok(4326),
        Some(crs) => crs
            .pointer("/properties/name")
            .and_then(Value::as_str)
            .and_then(|name| name.split(':').nth(1))
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| invalid("Could not parse SRID from Geojson 'crs' object.")),
    }
}

pub(super) fn parse_shape(input: &str) -> Result<Option<Shape>> {
    let root: Value = serde_json::from_str(input).map_err(|err| invalid(&err.to_string()))?;
    if root.is_null() {
        return Err(KaveonError::Execution("GeoJSON geometry is null".into()));
    }
    if !root.is_object() {
        return Err(invalid("Could not parse Geometry from Json string."));
    }
    let srid = srid(&root)?;
    let geometry = if root.get("type").and_then(Value::as_str) == Some("Feature") {
        root.get("geometry")
            .filter(|value| value.is_object())
            .ok_or_else(|| invalid("Could not parse Feature from GeoJson string."))?
    } else {
        &root
    };
    match geometry.get("type").and_then(Value::as_str) {
        Some("Point") => {}
        Some("MultiPoint") | Some("LineString") | Some("Polygon") => {
            let bad = || invalid("Expected coordinate arrays");
            let coords = match geometry.get("coordinates") {
                None | Some(Value::Null) => &[][..],
                Some(Value::Array(values)) => values.as_slice(),
                _ => return Err(bad()),
            };
            let line = |values: &[Value]| -> Result<Vec<Point>> {
                if values.len() == 1 && geometry["type"] != "MultiPoint" {
                    return Err(invalid("Line needs two vertices"));
                }
                values
                    .iter()
                    .map(|v| {
                        let values = v.as_array().ok_or_else(bad)?;
                        let coord = |v: &Value| v.as_f64().ok_or_else(bad);
                        Ok(Point {
                            x: coord(values.first().ok_or_else(bad)?)?,
                            y: values.get(1).map(coord).transpose()?.unwrap_or(0.),
                            z: values.get(2).map(coord).transpose()?,
                            srid,
                            empty: false,
                        })
                    })
                    .collect()
            };
            if geometry["type"] == "MultiPoint" {
                return Ok(Some(Shape::MultiPoint(line(coords)?, srid)));
            }
            if geometry["type"] == "LineString" {
                return Ok(Some(Shape::Line(line(coords)?, srid)));
            }
            let mut rings = Vec::with_capacity(coords.len());
            for v in coords {
                let ring = line(v.as_array().ok_or_else(bad)?)?;
                if ring.is_empty() && coords.len() == 1 {
                    break;
                }
                if ring.len() < 3
                    || ring[0].x != ring[ring.len() - 1].x
                    || ring[0].y != ring[ring.len() - 1].y
                {
                    return Err(invalid("Expected closed ring"));
                }
                rings.push(ring);
            }
            return Ok(Some(Shape::Polygon(rings, srid)));
        }
        Some(kind) => {
            return Err(invalid(&format!(
                "Could not parse Geometry from GeoJson string.  Unsupported 'type':{kind}"
            )));
        }
        None => {
            return Err(invalid(
                "Could not parse Geometry from Json string.  No 'type' property found.",
            ));
        }
    }
    let bad_point = || invalid("Could not parse Point from GeoJson string.");
    let coordinates = match geometry.get("coordinates") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(values)) => values.as_slice(),
        _ => return Err(bad_point()),
    };
    if coordinates.is_empty() {
        return Ok(Some(Shape::Point(Point {
            x: f64::NAN,
            y: f64::NAN,
            z: None,
            srid,
            empty: true,
        })));
    }
    let number = |value: &Value| value.as_f64().ok_or_else(bad_point);
    Ok(Some(Shape::Point(Point {
        x: number(&coordinates[0])?,
        y: coordinates.get(1).map(number).transpose()?.unwrap_or(0.0),
        z: coordinates.get(2).map(number).transpose()?,
        srid,
        empty: false,
    })))
}

fn ordinate(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        }
        .into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .into();
    }
    // Trino's GeoJSON writer uses eight decimal places for ordinary
    // coordinates and Java double formatting for scientific notation.
    let rounded = if value.abs() >= 1e-3 && value < 1e7 {
        let scaled = (value * 1e8 + 0.5).floor() / 1e8;
        if scaled.is_finite() { scaled } else { value }
    } else {
        value
    };
    if value < 1e7 && rounded >= i64::MIN as f64 && rounded.fract() == 0.0 {
        return (rounded as i64).to_string();
    }
    if value.abs() < 1e-3 || rounded.abs() >= 1e7 {
        let scientific = format!("{rounded:E}");
        if let Some((mantissa, exponent)) = scientific.split_once('E')
            && !mantissa.contains('.')
        {
            return format!("{mantissa}.0E{exponent}");
        }
        return scientific;
    }
    rounded.to_string()
}

pub(super) fn render_shape(s: &Shape) -> Result<Option<String>> {
    fn line(points: &[Point]) -> String {
        let mut out = String::from("[");
        for (i, p) in points.iter().enumerate() {
            if i > 0 {
                out.push(',')
            }
            if p.empty {
                out.push_str("[]");
                continue;
            }
            out.push('[');
            out.push_str(&ordinate(p.x));
            out.push(',');
            out.push_str(&ordinate(p.y));
            if let Some(z) = p.z.filter(|z| !z.is_nan()) {
                out.push(',');
                out.push_str(&ordinate(z))
            }
            out.push(']');
        }
        out.push(']');
        out
    }
    let (kind, coords) = match s {
        Shape::Point(p) => return render(*p),
        Shape::MultiPoint(v, _) => ("MultiPoint", line(v)),
        Shape::Line(v, _) => ("LineString", line(v)),
        Shape::Polygon(rings, _) => (
            "Polygon",
            format!(
                "[{}]",
                rings.iter().map(|r| line(r)).collect::<Vec<_>>().join(",")
            ),
        ),
    };
    Ok(Some(format!(
        r#"{{"type":"{kind}","coordinates":{coords}}}"#
    )))
}

fn render(p: Point) -> Result<Option<String>> {
    let mut text = String::from(r#"{"type":"Point","coordinates":["#);
    if !p.empty {
        text.push_str(&ordinate(p.x));
        text.push(',');
        text.push_str(&ordinate(p.y));
        if let Some(z) = p.z.filter(|z| !z.is_nan()) {
            text.push(',');
            text.push_str(&ordinate(z));
        }
    }
    text.push_str("]}");
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(input: &str) -> Result<Option<Point>> {
        match parse_shape(input)? {
            Some(Shape::Point(p)) => Ok(Some(p)),
            _ => Err(invalid("Expected point")),
        }
    }

    #[test]
    fn point_coordinates_and_feature_crs_are_preserved() {
        let point = parse(r#"{"type":"Feature","crs":{"properties":{"name":"EPSG:3857"}},"geometry":{"type":"Point","coordinates":[190,95,3,4]}}"#)
            .unwrap().unwrap();
        assert_eq!(point.srid, 3857);
        assert_eq!(point.z, Some(3.0));
        assert_eq!(
            render(point).unwrap().unwrap(),
            r#"{"type":"Point","coordinates":[190,95,3]}"#
        );
        let single = parse(r#"{"type":"Point","coordinates":[1]}"#)
            .unwrap()
            .unwrap();
        assert_eq!(single.srid, 4326);
        assert_eq!(single.y, 0.0);
    }

    #[test]
    fn missing_null_and_empty_coordinates_are_empty_points() {
        for input in [
            r#"{"type":"Point"}"#,
            r#"{"type":"Point","coordinates":null}"#,
            r#"{"type":"Point","coordinates":[]}"#,
        ] {
            let point = parse(input).unwrap().unwrap();
            assert!(point.empty);
            assert_eq!(
                render(point).unwrap().unwrap(),
                r#"{"type":"Point","coordinates":[]}"#
            );
        }
    }

    #[test]
    fn output_uses_geojson_precision_and_signed_zero() {
        for (value, expected) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.234567891, "1.23456789"),
            (1e-4, "1.0E-4"),
            (1e7, "1.0E7"),
            (-1e7, "-10000000"),
            (1.125000005, "1.12500001"),
            (-1.125000005, "-1.125"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(ordinate(value), expected);
        }
    }

    #[test]
    fn invalid_geojson_and_coordinates_are_rejected() {
        for input in [
            "not JSON",
            "[]",
            "{}",
            r#"{"type":"point"}"#,
            r#"{"type":"Point","coordinates":[1,null]}"#,
            r#"{"type":"Point","coordinates":["1",2]}"#,
            r#"{"type":"Point","crs":{}}"#,
            r#"{"type":"Feature","geometry":null}"#,
        ] {
            assert!(matches!(
                parse(input),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
    }
}
