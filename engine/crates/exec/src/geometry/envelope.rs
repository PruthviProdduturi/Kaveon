//! Axis-aligned envelopes in the geometry's coordinate system.
use super::*;
use arrow::{array::ListArray, buffer::OffsetBuffer};

fn corners(shape: &Shape) -> Option<[Point; 2]> {
    // Only the exterior ring defines a polygon's envelope.
    let points = match shape {
        Shape::Point(p) => std::slice::from_ref(p),
        Shape::MultiPoint(points, _) | Shape::Line(points, _) => points.as_slice(),
        Shape::Polygon(rings, _) => rings.first()?.as_slice(),
    };
    let mut vertices = points.iter().filter(|p| !p.empty);
    let first = vertices.next()?;
    let mut lo = Point {
        x: first.x,
        y: first.y,
        srid: shape.srid(),
        ..Point::default()
    };
    let mut hi = lo;
    for p in vertices {
        lo.x = lo.x.min(p.x);
        lo.y = lo.y.min(p.y);
        hi.x = hi.x.max(p.x);
        hi.y = hi.y.max(p.y);
    }
    Some([lo, hi])
}

fn envelope(shape: &Shape) -> Shape {
    let Some([lo, hi]) = corners(shape) else {
        return Shape::Polygon(Vec::new(), shape.srid());
    };
    if lo.x == hi.x && lo.y == hi.y {
        Shape::Point(lo)
    } else if lo.x == hi.x || lo.y == hi.y {
        Shape::Line(vec![lo, hi], lo.srid)
    } else {
        // Clockwise from the lower-left corner, including the closing point.
        Shape::Polygon(
            vec![vec![
                lo,
                Point { y: hi.y, ..lo },
                hi,
                Point { x: hi.x, ..lo },
                lo,
            ]],
            lo.srid,
        )
    }
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    let [input] = args else {
        return Err(invalid());
    };
    if !is_geometry(input.data_type()) && input.data_type() != &DataType::Null {
        return Err(invalid());
    }
    if input.len() != n {
        return Err(KaveonError::Execution(
            "Geometry argument length mismatch".into(),
        ));
    }
    let shapes = (0..n).map(|i| {
        (input.data_type() != &DataType::Null && input.is_valid(i))
            .then(|| read_shape(input, i))
            .transpose()
    });
    match name {
        "ST_NORMALIZE" => shape_column(
            shapes
                .map(|row| Ok(row?.map(planar::normalize)))
                .collect::<Result<_>>()?,
        ),
        "ST_CONVEXHULL" => shape_column(
            shapes
                .map(|row| Ok(row?.map(planar::convex_hull)))
                .collect::<Result<_>>()?,
        ),
        "ST_ENVELOPE" => shape_column(
            shapes
                .map(|row| Ok(row?.as_ref().map(envelope)))
                .collect::<Result<_>>()?,
        ),
        "ST_ENVELOPEASPTS" => {
            let mut values = Vec::new();
            let mut validity = Vec::with_capacity(n);
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0i32);
            for row in shapes {
                let pair = row?.as_ref().and_then(corners);
                validity.push(pair.is_some());
                if let Some(points) = pair {
                    values.extend(points.into_iter().map(|p| Some(Shape::Point(p))));
                }
                offsets.push(i32::try_from(values.len()).map_err(|_| {
                    KaveonError::Execution("Geometry array exceeds Arrow list capacity".into())
                })?);
            }
            let points = shape_column(values)?;
            Ok(Arc::new(ListArray::try_new(
                Arc::new(Field::new("item", points.data_type().clone(), true)),
                OffsetBuffer::new(offsets.into()),
                points,
                Some(NullBuffer::from(validity)),
            )?))
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_uses_xy_and_retains_the_spatial_reference() {
        for (input, expected) in [
            ("POINT Z (1 2 3)", "POINT (1 2)"),
            ("LINESTRING (3 4, 3 4)", "POINT (3 4)"),
            ("LINESTRING (3 4, 1 4)", "LINESTRING (1 4, 3 4)"),
            ("LINESTRING (3 4, 3 2)", "LINESTRING (3 2, 3 4)"),
            (
                "MULTIPOINT ((3 2), (1 4))",
                "POLYGON ((1 2, 1 4, 3 4, 3 2, 1 2))",
            ),
            ("POLYGON EMPTY", "POLYGON EMPTY"),
        ] {
            let shape = shapes::parse_text(&format!("SRID=4326;{input}"), true).unwrap();
            assert_eq!(
                shapes::as_text(&envelope(&shape), true),
                format!("SRID=4326;{expected}")
            );
        }
    }

    #[test]
    fn normalization_keeps_duplicates_elevation_and_srid_and_is_idempotent() {
        let mut rows = vec![None];
        let cases = [
            ("POINT EMPTY", "POINT EMPTY"),
            ("POLYGON ((0 0,1 1,2 2,0 0))", "POLYGON ((0 0,1 1,2 2,0 0))"),
            (
                "MULTIPOINT ((2 4),(1 8),(1 3),(1 3))",
                "MULTIPOINT ((1 3),(1 3),(1 8),(2 4))",
            ),
            ("LINESTRING Z (2 3 4,1 2 3)", "LINESTRING Z (1 2 3,2 3 4)"),
            (
                "LINESTRING (3 3,2 2,1 1,3 3)",
                "LINESTRING (3 3,1 1,2 2,3 3)",
            ),
            (
                "POLYGON ((0 0,0 8,8 8,8 0,0 0),(2 2,2 3,3 3,2 2),(1 1,1 2,2 2,1 1))",
                "POLYGON ((0 0,0 8,8 8,8 0,0 0),(1 1,2 2,1 2,1 1),(2 2,3 3,2 3,2 2))",
            ),
            (
                "POLYGON ((3 0,3 1,2 1,1 1,0 1,0 0,3 0))",
                "POLYGON ((0 0,0 1,1 1,2 1,3 1,3 0,0 0))",
            ),
        ];
        let parse = |s: &str| shapes::parse_text(&format!("SRID=4326;{s}"), true).unwrap();
        rows.extend(cases.iter().map(|(input, _)| Some(parse(input))));
        let mut batch = shape_column(rows).unwrap();
        for _ in 0..2 {
            batch = evaluate("ST_NORMALIZE", &[batch], cases.len() + 1).unwrap();
            assert!(batch.is_null(0));
            for (i, (_, expected)) in cases.iter().enumerate() {
                // Empty points store NaN coordinates, which never compare equal.
                assert_eq!(
                    shapes::as_text(&read_shape(&batch, i + 1).unwrap(), true),
                    shapes::as_text(&parse(expected), true)
                );
            }
        }
    }

    #[test]
    fn empty_and_null_rows_do_not_shift_the_following_pair() {
        let input = shape_column(vec![
            None,
            Some(Shape::Polygon(vec![], 0)),
            Some(shapes::parse_text("POINT (1 2)", false).unwrap()),
        ])
        .unwrap();
        let out = evaluate("ST_ENVELOPE", std::slice::from_ref(&input), 3).unwrap();
        assert!(out.is_null(0));
        assert_eq!(read_shape(&out, 1).unwrap(), Shape::Polygon(vec![], 0));
        let pairs = evaluate("ST_ENVELOPEASPTS", &[input], 3).unwrap();
        assert!(pairs.is_null(0) && pairs.is_null(1));
        let points = pairs.as_list::<i32>().value(2);
        assert_eq!(points.len(), 2);
        assert_eq!(
            read_shape(&points, 0).unwrap(),
            read_shape(&points, 1).unwrap()
        );
    }
}
