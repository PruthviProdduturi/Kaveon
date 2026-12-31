use super::*;

impl Shape {
    pub(super) fn srid(&self) -> i32 {
        match self {
            Self::Point(p) => p.srid,
            Self::MultiPoint(_, id) | Self::Line(_, id) | Self::Polygon(_, id) => *id,
        }
    }
    pub(super) fn vertices(&self) -> impl Iterator<Item = &Point> {
        let (points, rings): (&[Point], &[Vec<Point>]) = match self {
            Self::Point(p) if p.empty => (&[], &[]),
            Self::Point(p) => (std::slice::from_ref(p), &[]),
            Self::MultiPoint(v, _) | Self::Line(v, _) => (v, &[]),
            Self::Polygon(v, _) => (&[], v),
        };
        points
            .iter()
            .filter(|p| !p.empty)
            .chain(rings.iter().flatten())
    }
    pub(super) fn transform(&mut self, mut f: impl FnMut(&mut Point)) {
        match self {
            Self::Point(p) => f(p),
            Self::MultiPoint(v, _) | Self::Line(v, _) => v.iter_mut().for_each(f),
            Self::Polygon(v, _) => v.iter_mut().flatten().for_each(f),
        }
    }
}

// The payload is absent for points, keeping their coordinates directly accessible.
pub(super) fn shape_column(values: Vec<Option<Shape>>) -> Result<ArrayRef> {
    shape_column_as(values, false)
}
pub(super) fn shape_column_as(values: Vec<Option<Shape>>, spherical: bool) -> Result<ArrayRef> {
    let payload = BinaryArray::from_iter(values.iter().map(|v| match v {
        None | Some(Shape::Point(_)) => None,
        Some(s) => Some(shapes::as_binary(s, true)),
    }));
    let points = values
        .into_iter()
        .map(|v| {
            v.map(|s| match s {
                Shape::Point(p) => p,
                _ => Point {
                    srid: s.srid(),
                    empty: s.vertices().next().is_none(),
                    ..Default::default()
                },
            })
        })
        .collect();
    encode(points, payload, spherical)
}
pub(super) fn read_shape(a: &ArrayRef, i: usize) -> Result<Shape> {
    let payload = a.as_struct().column(5).as_binary::<i32>();
    if payload.is_null(i) {
        Ok(Shape::Point(get(a, i)))
    } else {
        shapes::decode_binary(payload.value(i), false)
    }
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid =
        || KaveonError::FunctionNotFound(format!("Unsupported geometry overload for {name}"));
    let predicate = matches!(
        name,
        "ST_INTERSECTS" | "ST_CONTAINS" | "ST_WITHIN" | "ST_DISJOINT"
    );
    let binary = predicate || name == "ST_SETSRID" || (name == "ST_FORCE3D" && args.len() == 2);
    if args.len() != 1 + usize::from(binary)
        || args[..1 + usize::from(predicate)]
            .iter()
            .any(|a| !is_geometry(a.data_type()) && a.data_type() != &DataType::Null)
    {
        return Err(invalid());
    }
    let valid = |i| {
        args.iter()
            .all(|a| a.data_type() != &DataType::Null && a.is_valid(i))
    };
    let rows = (0..n)
        .map(|i| valid(i).then(|| read_shape(&args[0], i)).transpose())
        .collect::<Result<Vec<_>>>()?;
    if predicate {
        let mut out = Vec::with_capacity(n);
        for (i, a) in rows.iter().enumerate() {
            let Some(a) = a else {
                out.push(None);
                continue;
            };
            let b = read_shape(&args[1], i)?;
            if a.srid() != 0 && b.srid() != 0 && a.srid() != b.srid() {
                return Err(KaveonError::InvalidFunctionArgument(
                    "Geometry SRIDs do not match".into(),
                ));
            }
            let (a, b) = if name == "ST_WITHIN" {
                (&b, a)
            } else {
                (a, &b)
            };
            let hit = match (a, b) {
                (shape, Shape::Point(p)) if matches!(name, "ST_WITHIN" | "ST_CONTAINS") => {
                    planar::contains_point(shape, *p)
                }
                (Shape::Point(_), _) if matches!(name, "ST_WITHIN" | "ST_CONTAINS") => false,
                (shape, Shape::Point(p)) | (Shape::Point(p), shape) => {
                    planar::intersects_point(shape, *p)
                }
                _ => return Err(invalid()),
            };
            out.push(Some(hit != (name == "ST_DISJOINT")));
        }
        return Ok(Arc::new(BooleanArray::from(out)));
    }
    let iter = rows.iter().map(Option::as_ref);
    match name {
        "ST_ASTEXT" | "ST_ASEWKT" => {
            Ok(Arc::new(StringArray::from_iter(iter.map(|s| {
                s.map(|s| shapes::as_text(s, name == "ST_ASEWKT"))
            }))))
        }
        "ST_ASBINARY" | "ST_ASEWKB" => {
            Ok(Arc::new(BinaryArray::from_iter(iter.map(|s| {
                s.map(|s| shapes::as_binary(s, name == "ST_ASEWKB"))
            }))))
        }
        "ST_GEOMETRYTYPE" => Ok(Arc::new(StringArray::from_iter(iter.map(|s| {
            s.map(|s| match s {
                Shape::Point(_) => "ST_Point",
                Shape::MultiPoint(..) => "ST_MultiPoint",
                Shape::Line(..) => "ST_LineString",
                Shape::Polygon(..) => "ST_Polygon",
            })
        })))),
        "ST_NUMPOINTS" => Ok(Arc::new(Int64Array::from_iter(
            iter.map(|s| s.map(|s| s.vertices().count() as i64)),
        ))),
        "ST_ISSIMPLE" | "ST_ISVALID" => {
            let mut results = Vec::with_capacity(n);
            for row in rows.iter() {
                let Some(s) = row else {
                    results.push(None);
                    continue;
                };
                let simple = match s {
                    Shape::Point(_) | Shape::MultiPoint(..) if name == "ST_ISVALID" => {
                        s.vertices().all(|p| p.x.is_finite() && p.y.is_finite())
                    }
                    Shape::Point(_) => true,
                    Shape::MultiPoint(..) => {
                        let key = |v: f64| if v == 0.0 { 0 } else { v.to_bits() };
                        let mut seen = std::collections::HashSet::new();
                        s.vertices().all(|p| seen.insert((key(p.x), key(p.y))))
                    }
                    Shape::Line(line, _) if name == "ST_ISSIMPLE" => planar::is_simple(line),
                    _ => return Err(invalid()),
                };
                results.push(Some(simple))
            }
            Ok(Arc::new(BooleanArray::from(results)))
        }
        "ST_ISEMPTY" => Ok(Arc::new(BooleanArray::from_iter(
            iter.map(|s| s.map(|s| s.vertices().next().is_none())),
        ))),
        "ST_SRID" | "ST_NUMGEOMETRIES" => Ok(Arc::new(Int32Array::from_iter(iter.map(|s| {
            s.map(|s| {
                if name == "ST_SRID" {
                    s.srid()
                } else if let Shape::MultiPoint(points, _) = s {
                    if s.vertices().next().is_some() {
                        points.len() as i32
                    } else {
                        0
                    }
                } else {
                    i32::from(s.vertices().next().is_some())
                }
            })
        })))),
        "ST_DIMENSION" | "ST_COORDDIM" => Ok(Arc::new(Int8Array::from_iter(iter.map(|s| {
            s.map(|s| {
                if name == "ST_DIMENSION" {
                    match s {
                        Shape::Point(_) | Shape::MultiPoint(..) => 0,
                        Shape::Line(..) => 1,
                        Shape::Polygon(..) => 2,
                    }
                } else {
                    2 + i8::from(s.vertices().any(|p| p.z.is_some()))
                }
            })
        })))),
        "ST_XMIN" | "ST_XMAX" | "ST_YMIN" | "ST_YMAX" => {
            Ok(Arc::new(Float64Array::from_iter(iter.map(|s| {
                s.and_then(|s| {
                    s.vertices()
                        .map(|p| if name.starts_with("ST_X") { p.x } else { p.y })
                        .reduce(if name.ends_with("MIN") {
                            f64::min
                        } else {
                            f64::max
                        })
                })
            }))))
        }
        "ST_SETSRID" | "ST_FORCE2D" | "ST_FORCE3D" => {
            let param = match (name, args.get(1)) {
                ("ST_SETSRID", Some(v)) if srid_type(v.data_type()) => {
                    Some(compute::cast(v, &DataType::Int32)?)
                }
                ("ST_SETSRID", _) => return Err(invalid()),
                (_, Some(v)) => Some(numeric(v)?),
                _ => None,
            };
            let mut rows = rows;
            for (i, s) in rows.iter_mut().enumerate() {
                let Some(s) = s else { continue };
                if name == "ST_SETSRID" {
                    let id = param.as_ref().unwrap().as_primitive::<Int32Type>().value(i);
                    if let Shape::MultiPoint(_, v) | Shape::Line(_, v) | Shape::Polygon(_, v) = s {
                        *v = id
                    }
                    s.transform(|p| p.srid = id);
                } else if name == "ST_FORCE2D" {
                    s.transform(|p| p.z = None)
                } else {
                    let z = elevation(
                        param
                            .as_ref()
                            .map_or(0., |v| v.as_primitive::<Float64Type>().value(i)),
                    )?;
                    s.transform(|p| {
                        if !p.empty && p.z.is_none() {
                            p.z = Some(z)
                        }
                    });
                }
            }
            shape_column(rows)
        }
        "ST_X" | "ST_Y" | "ST_Z" => Err(KaveonError::InvalidFunctionArgument(
            "Expected a point".into(),
        )),
        _ => Err(invalid()),
    }
}
