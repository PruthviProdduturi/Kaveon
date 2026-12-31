//! Spherical coordinates use longitude as X and latitude as Y.
//! The SQL scalar great_circle_distance takes latitude first.
use super::{Point, column_as, geojson, get, is_geography, is_geometry, numeric};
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
fn sin_cos_radians(angle: f64) -> (f64, f64) {
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};
    const HALF_PI_TAIL: f64 = 6.123233995736766e-17;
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
fn distance_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> Result<f64> {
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
        return column_as(
            strings
                .as_string::<i32>()
                .iter()
                .map(|text| match text {
                    Some(text) => geojson::parse(text),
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
    let points = (0..n).map(|i| valid(i).then(|| get(a, i)));
    match name {
        "TO_SPHERICAL_GEOGRAPHY" if !spherical => {
            let mut result = Vec::with_capacity(n);
            for point in points {
                result.push(match point {
                    Some(p) if p.z.is_some() => {
                        return Err(KaveonError::InvalidFunctionArgument(
                            "Expected a two-dimensional geometry".into(),
                        ));
                    }
                    Some(p) if p.empty || p.x.is_nan() || p.y.is_nan() => Some(Point {
                        empty: true,
                        srid: p.srid,
                        ..Point::default()
                    }),
                    Some(p) => {
                        validate(p.x, p.y)?;
                        Some(p)
                    }
                    None => None,
                });
            }
            column_as(result, true)
        }
        "TO_GEOMETRY" if spherical || ty == &DataType::Null => column_as(points.collect(), false),
        "TO_GEOJSON_GEOMETRY" => {
            let strings = points
                .map(|p| match p {
                    Some(p) => geojson::render(p),
                    None => Ok(None),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(StringArray::from(strings)))
        }
        "ST_LENGTH" | "ST_AREA" => {
            let mut output = Vec::with_capacity(n);
            for p in points {
                output.push(match p {
                    None => None,
                    Some(_) if !spherical && name == "ST_AREA" => Some(0.0),
                    Some(p) if spherical && p.empty => None,
                    Some(_) => {
                        return Err(KaveonError::InvalidFunctionArgument(format!(
                            "{name} does not accept this point type"
                        )));
                    }
                });
            }
            Ok(Arc::new(Float64Array::from(output)))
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
    fn spherical_and_planar_arrays_cannot_be_mixed() {
        let p = Point {
            x: 1.,
            y: 2.,
            srid: 4326,
            ..Default::default()
        };
        let planar = column_as(vec![Some(p), None], false).unwrap();
        let sphere = evaluate("TO_SPHERICAL_GEOGRAPHY", std::slice::from_ref(&planar), 2).unwrap();
        assert!(is_geography(sphere.data_type()));
        assert!(!is_geometry(sphere.data_type()));
        assert!(evaluate("ST_DISTANCE", &[planar, sphere.clone()], 2).is_err());
        let restored = evaluate("TO_GEOMETRY", &[sphere], 2).unwrap();
        assert_eq!(get(&restored, 0), p);
        assert!(restored.is_null(1));
    }
}
