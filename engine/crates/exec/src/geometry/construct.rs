use super::*;

fn merge_srid(current: &mut i32, other: i32) -> Result<()> {
    if *current == 0 {
        *current = other;
    } else if other != 0 && *current != other {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "SRID mismatch: {current} vs {other}"
        )));
    }
    Ok(())
}

fn null_at(array: &ArrayRef, row: usize) -> bool {
    array.data_type() == &DataType::Null || array.is_null(row)
}

fn list_at(array: &ArrayRef, row: usize) -> ArrayRef {
    match array.data_type() {
        DataType::List(_) => array.as_list::<i32>().value(row),
        DataType::LargeList(_) => array.as_list::<i64>().value(row),
        _ => unreachable!("geometry list type checked before row evaluation"),
    }
}

fn multipoint(input: &ArrayRef) -> Result<Option<Shape>> {
    if input.is_empty() {
        return Ok(None);
    }
    let mut srid = 0;
    let mut points = Vec::with_capacity(input.len());
    for row in 0..input.len() {
        let invalid = |reason: &str| {
            KaveonError::InvalidFunctionArgument(format!(
                "Invalid input to ST_MultiPoint: {reason} at index {}",
                row + 1
            ))
        };
        if null_at(input, row) {
            return Err(invalid("null"));
        }
        let p = match read_shape(input, row)? {
            Shape::Point(p) if !p.empty => p,
            Shape::Point(_) => return Err(invalid("empty point")),
            Shape::MultiPoint(..) => return Err(invalid("geometry is not a point: MultiPoint")),
            Shape::Line(..) => return Err(invalid("geometry is not a point: LineString")),
            Shape::Polygon(..) => return Err(invalid("geometry is not a point: Polygon")),
        };
        merge_srid(&mut srid, p.srid)?;
        points.push(p);
    }
    for point in &mut points {
        point.srid = srid;
    }
    Ok(Some(Shape::MultiPoint(points, srid)))
}

fn line(input: &ArrayRef, strict: bool) -> Result<Shape> {
    let mut srid = 0;
    let mut points = Vec::<Point>::new();
    for row in 0..input.len() {
        let index = row + 1;
        if null_at(input, row) {
            let reason = if strict {
                "ST_LineString: null point"
            } else {
                "ST_MakeLine: null"
            };
            return Err(KaveonError::InvalidFunctionArgument(format!(
                "Invalid input to {reason} at index {index}"
            )));
        }
        let mut push = |p: Point| -> Result<()> {
            if points
                .last()
                .is_some_and(|q| q.x == p.x && q.y == p.y && q.z == p.z)
            {
                if strict {
                    return Err(KaveonError::InvalidFunctionArgument(format!(
                        "Invalid input to ST_LineString: consecutive duplicate points at index {index}"
                    )));
                }
            } else {
                points.push(p);
            }
            Ok(())
        };
        match read_shape(input, row)? {
            Shape::Point(p) => {
                merge_srid(&mut srid, p.srid)?;
                if !p.empty {
                    push(p)?;
                } else if strict {
                    return Err(KaveonError::InvalidFunctionArgument(format!(
                        "Invalid input to ST_LineString: empty point at index {index}"
                    )));
                }
            }
            Shape::Line(vertices, id) if !strict => {
                merge_srid(&mut srid, id)?;
                for point in vertices {
                    push(point)?;
                }
            }
            other if strict => {
                let kind = match other {
                    Shape::Line(..) => "LineString",
                    Shape::MultiPoint(..) => "MultiPoint",
                    _ => "Polygon",
                };
                return Err(KaveonError::InvalidFunctionArgument(format!(
                    "ST_LineString takes only an array of valid points, {kind} was passed"
                )));
            }
            other => {
                let kind = if matches!(other, Shape::MultiPoint(..)) {
                    "MULTI_POINT"
                } else {
                    "POLYGON"
                };
                return Err(KaveonError::InvalidFunctionArgument(format!(
                    "ST_MakeLine only applies to POINT or LINE_STRING inputs. Input type at index {index} is: {kind}"
                )));
            }
        }
    }
    if points.len() < 2 {
        points.clear();
    }
    for point in &mut points {
        point.srid = srid;
    }
    Ok(Shape::Line(points, srid))
}

fn ring(shape: Shape, srid: &mut i32, label: &str) -> Result<Vec<Point>> {
    let Shape::Line(vertices, id) = shape else {
        let kind = match shape {
            Shape::Point(_) => "POINT",
            Shape::MultiPoint(..) => "MULTI_POINT",
            _ => "POLYGON",
        };
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "ST_MakePolygon only applies to LINE_STRING. Input type is: {kind}"
        )));
    };
    merge_srid(srid, id)?;
    if let (Some(a), Some(b)) = (vertices.first(), vertices.last()) {
        if a.x != b.x || a.y != b.y {
            return Err(KaveonError::InvalidFunctionArgument(format!(
                "ST_MakePolygon {label} must be closed"
            )));
        }
        if vertices.len() < 4 {
            return Err(KaveonError::InvalidFunctionArgument(format!(
                "ST_MakePolygon {label} must have at least four points"
            )));
        }
    }
    Ok(vertices)
}

fn polygon(shell: Shape, holes: Option<ArrayRef>) -> Result<Shape> {
    let mut srid = 0;
    let shell = ring(shell, &mut srid, "shell")?;
    if shell.is_empty() {
        return Ok(Shape::Polygon(Vec::new(), srid));
    }
    let mut rings = vec![shell];
    if let Some(holes) = holes {
        for row in 0..holes.len() {
            let label = format!("hole at index {}", row + 1);
            if null_at(&holes, row) {
                return Err(KaveonError::InvalidFunctionArgument(format!(
                    "Invalid input to ST_MakePolygon: null {label}"
                )));
            }
            let hole = ring(read_shape(&holes, row)?, &mut srid, &label)?;
            if !hole.is_empty() {
                rings.push(hole);
            }
        }
    }
    for point in rings.iter_mut().flatten() {
        point.srid = srid;
    }
    Ok(Shape::Polygon(rings, srid))
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let geometry = |ty: &DataType| is_geometry(ty) || ty == &DataType::Null;
    let list = |arg: &ArrayRef| match arg.data_type() {
        DataType::List(field) | DataType::LargeList(field) => geometry(field.data_type()),
        DataType::Null => true,
        _ => false,
    };
    let valid = match (name, args) {
        ("ST_LINESTRING" | "ST_MAKELINE" | "ST_MULTIPOINT", [input]) => list(input),
        ("ST_MAKEPOLYGON", [shell]) => geometry(shell.data_type()),
        ("ST_MAKEPOLYGON", [shell, holes]) => geometry(shell.data_type()) && list(holes),
        _ => false,
    };
    if !valid {
        return Err(KaveonError::FunctionNotFound(name.to_owned()));
    }
    let mut values = Vec::with_capacity(n);
    for row in 0..n {
        if args.iter().any(|arg| null_at(arg, row)) {
            values.push(None);
            continue;
        }
        if name == "ST_MULTIPOINT" {
            values.push(multipoint(&list_at(&args[0], row))?);
            continue;
        }
        let shape = if name == "ST_MAKEPOLYGON" {
            polygon(
                read_shape(&args[0], row)?,
                args.get(1).map(|holes| list_at(holes, row)),
            )?
        } else {
            line(&list_at(&args[0], row), name == "ST_LINESTRING")?
        };
        values.push(Some(shape));
    }
    shape_column(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipoint_accepts_duplicates_and_rejects_invalid_members() {
        let a = Some(shapes::parse_text("POINT (1 2)", false).unwrap());
        let b = Some(shapes::parse_text("SRID=4326;POINT (3 4)", true).unwrap());
        let input = shape_column(vec![a.clone(), a.clone(), b]).unwrap();
        let Some(Shape::MultiPoint(points, 4326)) = multipoint(&input).unwrap() else {
            panic!("expected multipoint");
        };
        assert_eq!(points.len(), 3);
        assert_eq!(points[0], points[1]);
        assert!(points.iter().all(|p| p.srid == 4326));
        assert_eq!(multipoint(&shape_column(vec![]).unwrap()).unwrap(), None);
        for bad in [
            None,
            Some(shapes::parse_text("POINT EMPTY", false).unwrap()),
        ] {
            assert!(multipoint(&shape_column(vec![a.clone(), bad]).unwrap()).is_err());
        }
    }

    #[test]
    fn line_constructors_distinguish_duplicates_and_empty_points() {
        let a = Some(shapes::parse_text("POINT (1 2)", false).unwrap());
        let b = Some(shapes::parse_text("SRID=4326;POINT (3 4)", true).unwrap());
        let empty = Some(shapes::parse_text("POINT EMPTY", false).unwrap());
        let input = shape_column(vec![a.clone(), a.clone(), empty, b, a]).unwrap();
        assert!(line(&input, true).is_err());
        assert_eq!(
            shapes::as_text(&line(&input, false).unwrap(), true),
            "SRID=4326;LINESTRING (1 2, 3 4, 1 2)"
        );
    }

    #[test]
    fn polygon_checks_rings_and_ignores_empty_holes() {
        let shell = shapes::parse_text("LINESTRING (0 0, 4 0, 4 4, 0 0)", false).unwrap();
        let empty = shapes::parse_text("LINESTRING EMPTY", false).unwrap();
        let hole = shapes::parse_text("LINESTRING (1 1, 2 1, 2 2, 1 1)", false).unwrap();
        let holes = shape_column(vec![Some(empty), Some(hole)]).unwrap();
        let poly = polygon(shell, Some(holes)).unwrap();
        assert_eq!(
            shapes::as_text(&poly, false),
            "POLYGON ((0 0, 4 0, 4 4, 0 0), (1 1, 2 1, 2 2, 1 1))"
        );
        for bad in [
            "POINT (0 0)",
            "LINESTRING (0 0, 1 1)",
            "LINESTRING (0 0, 1 1, 0 0)",
        ] {
            assert!(polygon(shapes::parse_text(bad, false).unwrap(), None).is_err());
        }
    }
}
