//! Linear referencing uses two-dimensional distance, interpolating Z only
//! when the segment has elevations at both ends.
use super::*;
use arrow::{array::ListArray, buffer::OffsetBuffer};

const MAX_POINTS: usize = 1_000_000;

// Match Java Math.hypot's compensated sum of squares. The high parts
// have only 21 significant bits, so their products are exact. Leave
// subnormal, nonfinite and very large magnitudes to the scaled intrinsic.
pub(super) fn hypot(x: f64, y: f64) -> f64 {
    let (mut a, mut b) = (x.abs(), y.abs());
    if a < b {
        std::mem::swap(&mut a, &mut b);
    }
    if !(1e-140..=1e140).contains(&a) || !(1e-140..=1e140).contains(&b) {
        return a.hypot(b);
    }
    let high = |v: f64| f64::from_bits(v.to_bits() & 0xffff_ffff_0000_0000);
    let diff = a - b;
    if diff > b {
        let h = high(a);
        (h * h + (b * b + (a - h) * (a + h))).sqrt()
    } else {
        // When the operands are close, use (a-b)^2 + 2ab.
        let twice = 2.0 * a;
        let (h, k) = (high(twice), high(b));
        (h * k + (diff * diff + (h * (b - k) + (twice - h) * b))).sqrt()
    }
}

fn span(pair: &[Point]) -> f64 {
    hypot(pair[1].x - pair[0].x, pair[1].y - pair[0].y)
}

fn kind(shape: &Shape) -> &'static str {
    match shape {
        Shape::Line(..) => "LineString",
        Shape::Point(_) => "Point",
        Shape::MultiPoint(..) => "MultiPoint",
        Shape::Polygon(..) => "Polygon",
    }
}

fn locate(line: &Shape, point: &Shape) -> Result<Option<f64>> {
    let Shape::Line(vertices, srid) = line else {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "First argument to line_locate_point must be a LineString or a MultiLineString. Got: {}",
            kind(line)
        )));
    };
    let Shape::Point(p) = point else {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Second argument to line_locate_point must be a Point. Got: {}",
            kind(point)
        )));
    };
    if *srid != 0 && p.srid != 0 && *srid != p.srid {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "SRID mismatch: {srid} vs {}",
            p.srid
        )));
    }
    if vertices.is_empty() || p.empty {
        return Ok(None);
    }
    let mut length = 0.0;
    let mut nearest = f64::INFINITY;
    let mut index = -1.0;
    for pair in vertices.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let (px, py) = (p.x - a.x, p.y - a.y);
        let span = hypot(dx, dy);
        let squared = dx * dx + dy * dy;
        let t = (px * dx + py * dy) / squared;
        let (distance, along) = if span == 0.0 || t <= 0.0 {
            (hypot(px, py), 0.0)
        } else if t >= 1.0 {
            (hypot(p.x - b.x, p.y - b.y), span)
        } else {
            (((px * dy - py * dx) / squared).abs() * span, t * span)
        };
        // Equal distances select the earliest occurrence on the line.
        if distance < nearest {
            nearest = distance;
            index = length + along;
        }
        length += span;
    }
    // A nonempty line that collapses to a point has no defined fraction.
    Ok(Some(if length == 0.0 {
        f64::NAN
    } else {
        index / length
    }))
}

fn interpolate(
    shape: &Shape,
    fraction: f64,
    repeated: bool,
    out: &mut Vec<Option<Shape>>,
) -> Result<bool> {
    if !shape.vertices().any(|p| !p.empty) {
        return Ok(false);
    }
    let Shape::Line(vertices, srid) = shape else {
        let actual = match shape {
            Shape::Point(_) => "POINT",
            Shape::MultiPoint(..) => "MULTI_POINT",
            Shape::Polygon(..) => "POLYGON",
            Shape::Line(..) => unreachable!(),
        };
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "line_interpolate_point only applies to LINE_STRING. Input type is: {actual}"
        )));
    };
    // Trino permits NaN, producing the endpoint or an empty array.
    if !fraction.is_nan() && !(0.0..=1.0).contains(&fraction) {
        return Err(KaveonError::InvalidFunctionArgument(
            "fraction must be between 0 and 1".into(),
        ));
    }
    let count = if repeated && fraction != 0.0 {
        (1.0 / fraction) as usize
    } else {
        1
    };
    if count > MAX_POINTS.saturating_sub(out.len()) {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Line interpolation exceeds {MAX_POINTS} points per batch"
        )));
    }
    let length = vertices.windows(2).fold(0.0, |sum, pair| sum + span(pair));
    let mut position = fraction;
    let mut start = 0.0;
    let mut segments = vertices
        .windows(2)
        .map(|pair| (pair, span(pair)))
        .peekable();
    for _ in 0..count {
        let target = position * length;
        let mut result = vertices[vertices.len() - 1];
        if target == 0.0 && fraction != 1.0 {
            result = vertices[0];
        } else if target < length {
            // Targets never decrease. Consume each segment at most once,
            // advancing over repeated vertices at a segment boundary.
            while let Some(&(pair, span)) = segments.peek() {
                if start + span > target {
                    let (a, b) = (pair[0], pair[1]);
                    let t = (target - start) / span;
                    if t == 0.0 {
                        result = a;
                    } else {
                        let lerp = |x: f64, y: f64| x + (y - x) * t;
                        result.x = lerp(a.x, b.x);
                        result.y = lerp(a.y, b.y);
                        result.z = a.z.zip(b.z).map(|(x, y)| lerp(x, y));
                    }
                    break;
                }
                start += span;
                segments.next();
            }
        }
        result.srid = *srid;
        out.push(Some(Shape::Point(result)));
        position += fraction;
    }
    Ok(true)
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    let [source, arg] = args else {
        return Err(invalid());
    };
    let geometry = |a: &ArrayRef| is_geometry(a.data_type()) || a.data_type() == &DataType::Null;
    if !geometry(source) || args.iter().any(|a| a.len() != n) {
        return Err(invalid());
    }
    let valid = |i| {
        args.iter()
            .all(|a| a.data_type() != &DataType::Null && a.is_valid(i))
    };
    if name == "LINE_LOCATE_POINT" {
        if !geometry(arg) {
            return Err(invalid());
        }
        let mut out = Float64Array::builder(n);
        for i in 0..n {
            if valid(i) {
                out.append_option(locate(&read_shape(source, i)?, &read_shape(arg, i)?)?);
            } else {
                out.append_null();
            }
        }
        return Ok(Arc::new(out.finish()));
    }
    let repeated = match name {
        "LINE_INTERPOLATE_POINT" => false,
        "LINE_INTERPOLATE_POINTS" => true,
        _ => return Err(invalid()),
    };
    let fractions = numeric(arg)?;
    let fractions = fractions.as_primitive::<Float64Type>();
    let mut out = Vec::new();
    let mut offsets = vec![0_i32];
    let mut present = Vec::new();
    for i in 0..n {
        let exists = valid(i)
            && interpolate(
                &read_shape(source, i)?,
                fractions.value(i),
                repeated,
                &mut out,
            )?;
        if repeated {
            offsets.push(out.len() as i32);
            present.push(exists);
        } else if !exists {
            out.push(None);
        }
    }
    let points = shape_column(out)?;
    if !repeated {
        return Ok(points);
    }
    Ok(Arc::new(ListArray::try_new(
        Arc::new(Field::new("item", points.data_type().clone(), true)),
        OffsetBuffer::new(offsets.into()),
        points,
        Some(NullBuffer::from(present)),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(text: &str) -> Shape {
        shapes::parse_text(text, true).unwrap()
    }

    #[test]
    fn interpolation_keeps_elevation_srid_and_fraction_accumulation() {
        let line = shape("SRID=4326;LINESTRING Z (0 0 2, 3 4 4, 6 4 9)");
        let mut out = vec![];
        interpolate(&line, 0.3, true, &mut out).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(
            shapes::as_text(out[0].as_ref().unwrap(), true),
            "SRID=4326;POINT Z (1.44 1.92 2.96)"
        );
        assert_eq!(
            shapes::as_text(out[2].as_ref().unwrap(), true),
            "SRID=4326;POINT Z (5.199999999999999 4 7.666666666666665)"
        );
        assert!(interpolate(&line, 1e-300, true, &mut out).is_err());
        assert!(interpolate(&line, -0.1, false, &mut out).is_err());
    }

    #[test]
    fn nonintegral_segment_lengths_preserve_projection_precision() {
        let line = shape("LINESTRING (91.9 47.1,6.7 -26.1,50.3 -6.8)");
        let point = shape("POINT (49.2 -93.6)");
        assert_eq!(locate(&line, &point).unwrap(), Some(0.7741328973387304));
        let mut out = Vec::new();
        interpolate(&line, 0.34, false, &mut out).unwrap();
        let Some(Shape::Point(p)) = &out[0] else {
            panic!()
        };
        assert_eq!(p.x, 50.63558973101053);
    }

    #[test]
    fn locate_uses_first_nearest_projection_and_handles_zero_length() {
        let point = shape("POINT (4 1)");
        assert_eq!(
            locate(&shape("LINESTRING (0 0,10 0,0 0)"), &point).unwrap(),
            Some(0.2)
        );
        assert!(
            locate(&shape("LINESTRING (0 0,0 0)"), &point)
                .unwrap()
                .unwrap()
                .is_nan()
        );
        assert_eq!(locate(&shape("LINESTRING EMPTY"), &point).unwrap(), None);
        assert!(
            locate(
                &shape("SRID=1;LINESTRING (0 0,1 1)"),
                &shape("SRID=2;POINT (1 1)")
            )
            .is_err()
        );
    }

    #[test]
    fn interpolation_lists_distinguish_empty_arrays_nulls_and_collapsed_lines() {
        let line = Some(shape("LINESTRING Z (1 2 3,1 2 4)"));
        let source = shape_column(vec![
            line.clone(),
            line.clone(),
            line.clone(),
            line,
            None,
            Some(shape("LINESTRING EMPTY")),
        ])
        .unwrap();
        let fractions =
            Arc::new(Float64Array::from(vec![0., 1., 0.5, f64::NAN, 0.5, 0.5])) as ArrayRef;
        let result = evaluate("LINE_INTERPOLATE_POINTS", &[source, fractions], 6).unwrap();
        let list = result.as_list::<i32>();
        assert_eq!(list.value_offsets(), &[0, 1, 2, 4, 4, 4, 4]);
        assert!(list.is_valid(3) && list.is_null(4) && list.is_null(5));
        assert_eq!(
            read_shape(list.values(), 1).unwrap(),
            shape("POINT Z (1 2 4)")
        );
        assert_eq!(
            read_shape(list.values(), 3).unwrap(),
            shape("POINT Z (1 2 3)")
        );
    }
}
