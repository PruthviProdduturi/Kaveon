//! Spherical coordinates use longitude as X and latitude as Y.
//! The SQL scalar great_circle_distance takes latitude first.
use super::{
    POINT, Point, SPHERE, Shape, geojson, get, is_geography, is_geometry, measure, numeric,
    read_shape,
};
use arrow::array::StructArray;
use arrow::{
    array::{Array, ArrayRef, AsArray, Float64Array, StringArray},
    compute,
    datatypes::{DataType, Float64Type},
};
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

fn validate(lon: f64, lat: f64) -> Result<()> {
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(KaveonError::InvalidFunctionArgument(
            "Expected longitude in [-180,180] and latitude in [-90,90]".into(),
        ));
    }
    Ok(())
}

// The inputs are bounded to [-2π, 2π]. Reduce before evaluating the
// series and carry the low-order terms through the final rounding.
// This avoids differences between platform sine and cosine intrinsics.
pub(super) fn sin_cos_radians(angle: f64) -> (f64, f64) {
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};
    const HALF_PI_TAIL: f64 = 6.123233995736766e-17;
    // GeoJSON may contain unbounded coordinates. Use full range reduction
    // outside the domain of the short compensated polynomial below.
    if angle.abs() > std::f64::consts::TAU || !angle.is_finite() {
        return (libm::sin(angle), libm::cos(angle));
    }
    let quadrants = (angle / FRAC_PI_2).round();
    let hi = (-quadrants).mul_add(FRAC_PI_2, angle);
    let tail = -quadrants * HALF_PI_TAIL;
    debug_assert!(hi.abs() <= FRAC_PI_4 + f64::EPSILON);
    let x = hi + tail;
    let dx = (hi - x) + tail;
    let square = x * x;
    let dsquare = x.mul_add(x, -square) + 2.0 * x * dx;
    // Reciprocal factorials split into high and residual terms. All
    // denominators through 20! are exactly representable in binary64.
    const COEFF: [(f64, f64); 21] = {
        let mut out = [(0., 0.); 21];
        let mut i = 0;
        let mut fact = 1.;
        while i <= 20 {
            if i > 0 {
                fact *= i as f64;
            }
            let sign = if i % 4 < 2 { 1. } else { -1. };
            let c = sign / fact;
            out[i] = (c, (-c).mul_add(fact, sign) / fact);
            i += 1;
        }
        out
    };
    let poly = |first: usize| {
        let (mut a, mut b) = COEFF[first];
        let mut j = first;
        while j >= 2 {
            j -= 2;
            let (c, d) = COEFF[j];
            let product = a * square;
            let residual = a.mul_add(square, -product) + a * dsquare + b * square;
            let sum = c + product;
            let error = (c - sum) + product + d + residual;
            a = sum + error;
            b = (sum - a) + error;
        }
        (a, b)
    };
    let (s, ds) = poly(19);
    let (c, dc) = poly(20);
    let product = s * x;
    let sin = product + (s.mul_add(x, -product) + s * dx + x * ds);
    let cos = c + dc;
    match (quadrants as i32).rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

// atan2 of cross-product magnitude and dot product stays well-conditioned
// for coincident and antipodal points, where acos loses precision.
pub(super) fn distance_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> Result<f64> {
    validate(lon1, lat1)?;
    validate(lon2, lat2)?;
    let (s1, c1) = sin_cos_radians(lat1.to_radians());
    let (s2, c2) = sin_cos_radians(lat2.to_radians());
    let (sd, cd) = sin_cos_radians(lon1.to_radians() - lon2.to_radians());
    let x = c2 * sd;
    let y = c1 * s2 - s1 * c2 * cd;
    let dot = s1 * s2 + c1 * c2 * cd;
    Ok(6371.01 * libm::atan2((x * x + y * y).sqrt(), dot))
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    let valid = |i| {
        args.iter()
            .all(|a| a.data_type() != &DataType::Null && a.is_valid(i))
    };
    if name == "GREAT_CIRCLE_DISTANCE" {
        if args.len() != 4 {
            return Err(invalid());
        }
        let arrays = args.iter().map(numeric).collect::<Result<Vec<_>>>()?;
        let coordinates = arrays
            .iter()
            .map(|a| a.as_primitive::<Float64Type>())
            .collect::<Vec<_>>();
        let mut distances = Vec::with_capacity(n);
        for i in 0..n {
            distances.push(if valid(i) {
                Some(distance_km(
                    coordinates[0].value(i),
                    coordinates[1].value(i),
                    coordinates[2].value(i),
                    coordinates[3].value(i),
                )?)
            } else {
                None
            });
        }
        return Ok(Arc::new(Float64Array::from(distances)));
    }
    if name == "ST_DISTANCE" {
        let [left, right] = args else {
            return Err(invalid());
        };
        if args
            .iter()
            .any(|a| !is_geography(a.data_type()) && a.data_type() != &DataType::Null)
        {
            return Err(invalid());
        }
        let mut distances = Vec::with_capacity(n);
        for i in 0..n {
            if !valid(i) {
                distances.push(None);
                continue;
            }
            if left.as_struct().column(5).is_valid(i) || right.as_struct().column(5).is_valid(i) {
                if get(left, i).empty || get(right, i).empty {
                    distances.push(None);
                    continue;
                }
                return Err(KaveonError::InvalidFunctionArgument(
                    "Spherical distance requires two points".into(),
                ));
            }
            let p = get(left, i);
            let q = get(right, i);
            distances.push(if p.empty || q.empty {
                None
            } else {
                Some(distance_km(p.y, p.x, q.y, q.x)? * 1000.)
            });
        }
        return Ok(Arc::new(Float64Array::from(distances)));
    }
    let [a] = args else { return Err(invalid()) };
    let ty = a.data_type();
    if name == "FROM_GEOJSON_GEOMETRY" {
        if !matches!(
            ty,
            DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 | DataType::Null
        ) {
            return Err(invalid());
        }
        let strings = compute::cast(a, &DataType::Utf8)?;
        return super::operations::shape_column_as(
            strings
                .as_string::<i32>()
                .iter()
                .map(|text| match text {
                    Some(text) => geojson::parse_shape(text),
                    None => Ok(None),
                })
                .collect::<Result<_>>()?,
            true,
        );
    }
    let spherical = is_geography(ty);
    if !is_geometry(ty) && !spherical && ty != &DataType::Null {
        return Err(invalid());
    }
    let rows = (0..n).map(|i| valid(i).then(|| read_shape(a, i)).transpose());
    let retag = |target: &DataType| -> Result<ArrayRef> {
        let DataType::Struct(fields) = target else {
            unreachable!()
        };
        if ty == &DataType::Null {
            return Ok(arrow::array::new_null_array(target, n));
        }
        let source = a.as_struct();
        Ok(Arc::new(StructArray::try_new(
            fields.clone(),
            source.columns().to_vec(),
            source.nulls().cloned(),
        )?))
    };
    match name {
        "TO_SPHERICAL_GEOGRAPHY" if !spherical => {
            // Validate every vertex before sharing the original buffers with the new logical type.
            let mut normalize = false;
            for row in rows {
                let Some(shape) = row? else { continue };
                for p in shape.vertices() {
                    if p.z.is_some() {
                        return Err(KaveonError::InvalidFunctionArgument(
                            "Expected a two-dimensional geometry".into(),
                        ));
                    }
                    if matches!(shape, Shape::Point(_)) && (p.x.is_nan() || p.y.is_nan()) {
                        normalize = true;
                        continue;
                    }
                    validate(p.x, p.y)?;
                }
            }
            if normalize {
                let mut converted = Vec::with_capacity(n);
                for i in 0..n {
                    converted.push(if valid(i) {
                        Some(match read_shape(a, i)? {
                            Shape::Point(p) if p.x.is_nan() || p.y.is_nan() => {
                                Shape::Point(Point {
                                    empty: true,
                                    srid: p.srid,
                                    ..Point::default()
                                })
                            }
                            s => s,
                        })
                    } else {
                        None
                    });
                }
                return super::operations::shape_column_as(converted, true);
            }
            retag(&SPHERE)
        }
        "TO_GEOMETRY" if spherical || ty == &DataType::Null => retag(&POINT),
        "TO_GEOJSON_GEOMETRY" => {
            let strings = rows
                .map(|r| match r? {
                    Some(s) => geojson::render_shape(&s),
                    None => Ok(None),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(StringArray::from(strings)))
        }
        "ST_LENGTH" | "ST_AREA" => {
            let values = rows
                .map(|r| match r? {
                    None => Ok(None),
                    Some(s) if name == "ST_LENGTH" => measure::length(&s),
                    Some(s) => measure::area(&s),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(Float64Array::from(values)))
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distance_respects_limits_and_units() {
        assert_eq!(distance_km(0., 0., 0., 0.).unwrap(), 0.);
        assert_eq!(distance_km(0., 0., 0., 1.).unwrap(), 111.19510117748393);
        assert_eq!(
            distance_km(90., 180., -90., -180.).unwrap(),
            20015.11821194711
        );
        assert!(distance_km(91., 0., 0., 0.).is_err());
        assert!(distance_km(0., 0., 0., f64::NAN).is_err());
    }
    #[test]
    fn spherical_conversion_preserves_mixed_rows_without_copying_payloads() {
        use super::super::{shape_column, shapes};
        let input = shape_column(vec![
            None,
            Some(shapes::parse_text("LINESTRING (0 0, 1 0)", false).unwrap()),
            Some(Shape::Point(Point::default())),
            Some(Shape::Polygon(vec![], 0)),
        ])
        .unwrap();
        let out = evaluate("TO_SPHERICAL_GEOGRAPHY", std::slice::from_ref(&input), 4).unwrap();
        assert!(Arc::ptr_eq(
            input.as_struct().column(5),
            out.as_struct().column(5)
        ));
        assert!(out.is_null(0));
        assert_eq!(super::super::text(&out, 1), "LINESTRING (0 0, 1 0)");
        assert_eq!(super::super::text(&out, 2), "POINT (0 0)");
        assert_eq!(super::super::text(&out, 3), "POLYGON EMPTY");
        let restored = evaluate("TO_GEOMETRY", &[out], 4).unwrap();
        assert_eq!(input.to_data(), restored.to_data());
    }

    #[test]
    fn spherical_and_planar_arrays_cannot_be_mixed() {
        let p = Point {
            x: 1.,
            y: 2.,
            srid: 4326,
            ..Default::default()
        };
        let planar = super::super::column_as(vec![Some(p), None], false).unwrap();
        let sphere = evaluate("TO_SPHERICAL_GEOGRAPHY", std::slice::from_ref(&planar), 2).unwrap();
        assert!(is_geography(sphere.data_type()));
        assert!(!is_geometry(sphere.data_type()));
        assert!(evaluate("ST_DISTANCE", &[planar, sphere.clone()], 2).is_err());
        let restored = evaluate("TO_GEOMETRY", &[sphere], 2).unwrap();
        assert_eq!(get(&restored, 0), p);
        assert!(restored.is_null(1));
    }
}
