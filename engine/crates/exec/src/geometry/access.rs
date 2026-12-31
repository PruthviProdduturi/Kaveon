//! Planar measurements and geometry accessors.
use super::*;
use arrow::{array::ListArray, buffer::OffsetBuffer};

fn wrong_shape(name: &str, shape: &Shape) -> KaveonError {
    let actual = match shape {
        Shape::Point(_) => "POINT",
        Shape::Line(..) => "LINE_STRING",
        Shape::Polygon(..) => "POLYGON",
    };
    let (function, expected) = match name {
        "ST_ISCLOSED" => ("ST_IsClosed", "LINE_STRING or MULTI_LINE_STRING"),
        "ST_LENGTH" => ("ST_Length", "LINE_STRING or MULTI_LINE_STRING"),
        "ST_ISRING" => ("ST_IsRing", "LINE_STRING"),
        "ST_STARTPOINT" => ("ST_StartPoint", "LINE_STRING"),
        "ST_ENDPOINT" => ("ST_EndPoint", "LINE_STRING"),
        "ST_POINTN" => ("ST_PointN", "LINE_STRING"),
        "ST_INTERIORRINGS" => ("ST_InteriorRings", "POLYGON"),
        "ST_INTERIORRINGN" => ("ST_InteriorRingN", "POLYGON"),
        "ST_EXTERIORRING" => ("ST_ExteriorRing", "POLYGON"),
        "ST_NUMINTERIORRING" => ("ST_NumInteriorRing", "POLYGON"),
        _ => unreachable!(),
    };
    KaveonError::InvalidFunctionArgument(format!(
        "{function} only applies to {expected}. Input type is: {actual}"
    ))
}

fn lists(name: &str, input: &ArrayRef, n: usize) -> Result<ArrayRef> {
    let mut items = Vec::new();
    let mut offsets = Vec::with_capacity(n + 1);
    let mut valid = Vec::with_capacity(n);
    offsets.push(0i32);
    for i in 0..n {
        let mut present = false;
        if input.data_type() != &DataType::Null && input.is_valid(i) {
            let shape = read_shape(input, i)?;
            let srid = shape.srid();
            let point = |p: Point| Some(Shape::Point(Point { srid, ..p }));
            match (name, shape) {
                ("ST_POINTS", Shape::Point(p)) => {
                    if !p.empty {
                        items.push(point(p));
                    }
                }
                ("ST_POINTS", Shape::Line(points, _)) => {
                    items.extend(points.into_iter().map(point))
                }
                ("ST_POINTS", Shape::Polygon(rings, _)) => {
                    items.extend(rings.into_iter().flatten().map(point))
                }
                ("ST_INTERIORRINGS", Shape::Polygon(rings, _)) => {
                    // A nonempty shell without holes yields [], not NULL.
                    present = rings.first().is_some_and(|shell| !shell.is_empty());
                    items.extend(
                        rings
                            .into_iter()
                            .skip(1)
                            .map(|ring| Some(Shape::Line(ring, srid))),
                    );
                }
                (_, shape) => return Err(wrong_shape(name, &shape)),
            }
        }
        let end = i32::try_from(items.len()).map_err(|_| {
            KaveonError::Execution("Geometry array exceeds Arrow list capacity".into())
        })?;
        valid.push(present || end != offsets[i]);
        offsets.push(end);
    }
    let values = shape_column(items)?;
    Ok(Arc::new(ListArray::try_new(
        Arc::new(Field::new("item", values.data_type().clone(), true)),
        OffsetBuffer::new(offsets.into()),
        values,
        Some(NullBuffer::from(valid)),
    )?))
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    let indexed = matches!(name, "ST_POINTN" | "ST_INTERIORRINGN");
    if args.len() != 1 + usize::from(indexed)
        || !(is_geometry(args[0].data_type()) || args[0].data_type() == &DataType::Null)
        || (indexed
            && !matches!(
                args[1].data_type(),
                DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Null
            ))
    {
        return Err(invalid());
    }
    if args.iter().any(|arg| arg.len() != n) {
        return Err(KaveonError::Execution(
            "Geometry argument length mismatch".into(),
        ));
    }
    if matches!(name, "ST_POINTS" | "ST_INTERIORRINGS") {
        return lists(name, &args[0], n);
    }
    let indexes = if indexed {
        Some(compute::cast(&args[1], &DataType::Int32)?)
    } else {
        None
    };
    let rows = (0..n).map(|i| {
        if args
            .iter()
            .any(|arg| arg.data_type() == &DataType::Null || arg.is_null(i))
        {
            return Ok(None);
        }
        let index = indexes
            .as_ref()
            .map_or(0, |a| a.as_primitive::<Int32Type>().value(i));
        read_shape(&args[0], i).map(|shape| Some((shape, index)))
    });
    macro_rules! output {
        ($array:ty, $body:expr) => {{
            let values = rows
                .map(|row| row?.map($body).transpose().map(Option::flatten))
                .collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(<$array>::from(values)) as ArrayRef)
        }};
    }
    match name {
        "ST_LENGTH" | "ST_AREA" => output!(Float64Array, |(shape, _)| {
            if name == "ST_AREA" {
                Ok(Some(planar::area(&shape)))
            } else if let Shape::Line(points, _) = shape {
                Ok(Some(planar::length(&points)))
            } else {
                Err(wrong_shape(name, &shape))
            }
        }),
        "ST_NUMINTERIORRING" => output!(Int64Array, |(shape, _)| {
            let Shape::Polygon(rings, _) = shape else {
                return Err(wrong_shape(name, &shape));
            };
            Ok(rings.len().checked_sub(1).map(|n| n as i64))
        }),
        "ST_ISCLOSED" | "ST_ISRING" => output!(BooleanArray, |(shape, _)| {
            let Shape::Line(points, _) = shape else {
                return Err(wrong_shape(name, &shape));
            };
            let closed = points
                .first()
                .zip(points.last())
                .is_some_and(|(a, b)| a.x == b.x && a.y == b.y);
            Ok(Some(
                closed && (name == "ST_ISCLOSED" || planar::is_simple(&points)),
            ))
        }),
        "ST_CENTROID" | "ST_STARTPOINT" | "ST_ENDPOINT" | "ST_POINTN" | "ST_EXTERIORRING"
        | "ST_INTERIORRINGN" => {
            let mut values = Vec::with_capacity(n);
            for row in rows {
                let Some((shape, index)) = row? else {
                    values.push(None);
                    continue;
                };
                let srid = shape.srid();
                let value = match (name, shape) {
                    ("ST_CENTROID", shape) => {
                        Some(Shape::Point(planar::centroid(&shape).unwrap_or(Point {
                            empty: true,
                            srid,
                            ..Point::default()
                        })))
                    }
                    ("ST_STARTPOINT" | "ST_ENDPOINT" | "ST_POINTN", Shape::Line(points, _)) => {
                        let point = match name {
                            "ST_STARTPOINT" => points.first(),
                            "ST_ENDPOINT" => points.last(),
                            _ => usize::try_from(index)
                                .ok()
                                .and_then(|n| n.checked_sub(1))
                                .and_then(|n| points.get(n)),
                        };
                        point.map(|p| Shape::Point(Point { srid, ..*p }))
                    }
                    ("ST_EXTERIORRING" | "ST_INTERIORRINGN", Shape::Polygon(mut rings, _)) => {
                        let pos = if name == "ST_EXTERIORRING" {
                            Some(0)
                        } else {
                            usize::try_from(index).ok().filter(|&n| n > 0)
                        };
                        pos.filter(|&n| n < rings.len())
                            .map(|n| Shape::Line(rings.swap_remove(n), srid))
                    }
                    (_, shape) => return Err(wrong_shape(name, &shape)),
                };
                values.push(value);
            }
            shape_column(values)
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_polygon_and_polygon_without_holes_are_distinct() {
        let polygon = shapes::parse_text("POLYGON ((0 0, 2 0, 2 2, 0 0))", false).unwrap();
        let input =
            shape_column(vec![None, Some(Shape::Polygon(vec![], 0)), Some(polygon)]).unwrap();
        let rings = evaluate("ST_INTERIORRINGS", std::slice::from_ref(&input), 3).unwrap();
        assert!(rings.is_null(0) && rings.is_null(1));
        assert!(rings.is_valid(2));
        assert_eq!(rings.as_list::<i32>().value_length(2), 0);
        let points = evaluate("ST_POINTS", &[input], 3).unwrap();
        assert!(points.is_null(1));
        assert_eq!(points.as_list::<i32>().value_length(2), 4);
    }

    #[test]
    fn point_indexes_are_one_based_and_preserve_srid() {
        let line = shapes::parse_text("SRID=4326;LINESTRING (1 2, 3 4)", true).unwrap();
        let input = shape_column(vec![Some(line); 5]).unwrap();
        let indexes = Arc::new(Int32Array::from(vec![
            Some(-1),
            Some(0),
            Some(2),
            Some(3),
            None,
        ]));
        let points = evaluate("ST_POINTN", &[input, indexes], 5).unwrap();
        assert_eq!(points.null_count(), 4);
        assert_eq!(
            read_shape(&points, 2).unwrap(),
            Shape::Point(Point {
                x: 3.,
                y: 4.,
                srid: 4326,
                ..Point::default()
            })
        );
    }
}
