//! Geometries encoded as a tagged Arrow struct. The fields survive
//! projection and IPC without converting coordinates to display strings.
mod access;
mod construct;
mod envelope;
mod linear;
mod operations;
mod planar;
mod polyline;
mod shapes;
use operations::{read_shape, shape_column};
use shapes::Shape;
mod codec;
mod geojson;
mod measure;
mod sphere;

use arrow::{
    array::{
        Array, ArrayRef, AsArray, BinaryArray, BooleanArray, Float64Array, Int8Array, Int32Array,
        Int64Array, StringArray, StructArray,
    },
    buffer::NullBuffer,
    compute,
    datatypes::{DataType, Field, Float64Type, Int32Type},
};
use kaveon_core::{KaveonError, Result};
use std::sync::{Arc, LazyLock};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Point {
    x: f64,
    y: f64,
    z: Option<f64>,
    srid: i32,
    empty: bool,
}

static POINT: LazyLock<DataType> = LazyLock::new(|| point_type("geometry.v2"));
static SPHERE: LazyLock<DataType> = LazyLock::new(|| point_type("geography.v2"));

fn point_type(tag: &str) -> DataType {
    let fields = vec![
        Field::new("x", DataType::Float64, false)
            .with_metadata([("kaveon.logical_type".into(), tag.into())].into()),
        Field::new("y", DataType::Float64, false),
        Field::new("z", DataType::Float64, true),
        Field::new("srid", DataType::Int32, false),
        Field::new("empty", DataType::Boolean, false),
        Field::new("ewkb", DataType::Binary, true),
    ];
    DataType::Struct(fields.into())
}

pub fn is_geography(ty: &DataType) -> bool {
    ty == &*SPHERE
}

pub fn is_geometry(ty: &DataType) -> bool {
    ty == &*POINT
}

fn column(points: Vec<Option<Point>>) -> Result<ArrayRef> {
    column_as(points, false)
}
fn column_as(points: Vec<Option<Point>>, spherical: bool) -> Result<ArrayRef> {
    let payload = BinaryArray::new_null(points.len());
    encode(points, payload, spherical)
}
fn encode(points: Vec<Option<Point>>, payload: BinaryArray, spherical: bool) -> Result<ArrayRef> {
    let ty = if spherical { &*SPHERE } else { &*POINT };
    let DataType::Struct(fields) = ty else {
        unreachable!()
    };
    let valid = NullBuffer::from_iter(points.iter().map(Option::is_some));
    let mut x = Vec::with_capacity(points.len());
    let mut y = Vec::with_capacity(points.len());
    let mut z = Vec::with_capacity(points.len());
    let mut ids = Vec::with_capacity(points.len());
    let mut empty = Vec::with_capacity(points.len());
    for point in points {
        let p = point.unwrap_or_default();
        x.push(p.x);
        y.push(p.y);
        z.push(p.z);
        ids.push(p.srid);
        empty.push(p.empty);
    }
    let arrays: Vec<ArrayRef> = vec![
        Arc::new(Float64Array::from(x)),
        Arc::new(Float64Array::from(y)),
        Arc::new(Float64Array::from(z)),
        Arc::new(Int32Array::from(ids)),
        Arc::new(BooleanArray::from(empty)),
        Arc::new(payload),
    ];
    Ok(Arc::new(StructArray::try_new(
        fields.clone(),
        arrays,
        Some(valid),
    )?))
}

fn get(a: &ArrayRef, i: usize) -> Point {
    let a = a.as_struct();
    let z = a.column(2).as_primitive::<Float64Type>();
    Point {
        x: a.column(0).as_primitive::<Float64Type>().value(i),
        y: a.column(1).as_primitive::<Float64Type>().value(i),
        z: z.is_valid(i).then(|| z.value(i)),
        srid: a.column(3).as_primitive::<Int32Type>().value(i),
        empty: a.column(4).as_boolean().value(i),
    }
}

/// The SQL client's Geometry representation uses planar WKT. ST_AsEWKT
/// explicitly requests the vertical coordinate and spatial reference.
pub fn text(array: &ArrayRef, row: usize) -> String {
    if array.as_struct().column(5).is_valid(row) {
        let Ok(mut shape) = read_shape(array, row) else {
            return "Invalid geometry".into();
        };
        shape.transform(|p| p.z = None);
        return shapes::as_text(&shape, false);
    }
    codec::as_text(
        Point {
            z: None,
            ..get(array, row)
        },
        false,
    )
}

fn srid_type(t: &DataType) -> bool {
    matches!(
        t,
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Null
    )
}
fn numeric(a: &ArrayRef) -> Result<ArrayRef> {
    if !a.data_type().is_numeric() && a.data_type() != &DataType::Null {
        return Err(KaveonError::FunctionNotFound(
            "Expected a numeric coordinate".into(),
        ));
    }
    Ok(compute::cast(a, &DataType::Float64)?)
}
fn elevation(z: f64) -> Result<f64> {
    if !z.is_finite() {
        return Err(KaveonError::InvalidFunctionArgument(
            "Elevation must be finite".into(),
        ));
    }
    Ok(z)
}

pub(crate) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    if args.iter().any(|a| a.len() != n) {
        return Err(KaveonError::Execution(
            "Geometry argument length mismatch".into(),
        ));
    }
    if name == "SIMPLIFY_GEOMETRY" {
        return operations::evaluate(name, args, n);
    }
    match name {
        "ST_NORMALIZE" | "ST_CONVEXHULL" | "ST_ENVELOPE" | "ST_ENVELOPEASPTS" => {
            return envelope::evaluate(name, args, n);
        }
        "LINE_INTERPOLATE_POINT" | "LINE_INTERPOLATE_POINTS" | "LINE_LOCATE_POINT" => {
            return linear::evaluate(name, args, n);
        }
        "TO_ENCODED_POLYLINE" | "FROM_ENCODED_POLYLINE" => {
            return polyline::evaluate(name, args, n);
        }
        "ST_MULTIPOINT" | "ST_LINESTRING" | "ST_MAKELINE" | "ST_MAKEPOLYGON" => {
            return construct::evaluate(name, args, n);
        }
        "ST_GEOMETRIES" | "ST_GEOMETRYN" | "ST_POINTS" | "ST_INTERIORRINGS" | "ST_STARTPOINT"
        | "ST_ENDPOINT" | "ST_POINTN" | "ST_EXTERIORRING" | "ST_INTERIORRINGN"
        | "ST_NUMINTERIORRING" | "ST_ISCLOSED" | "ST_ISRING" | "ST_CENTROID"
        | "ST_POINTONSURFACE" => {
            return access::evaluate(name, args, n);
        }
        "ST_AREA" | "ST_LENGTH" if args.first().is_some_and(|a| is_geometry(a.data_type())) => {
            return access::evaluate(name, args, n);
        }
        _ => {}
    }
    if matches!(
        name,
        "TO_SPHERICAL_GEOGRAPHY"
            | "TO_GEOMETRY"
            | "GREAT_CIRCLE_DISTANCE"
            | "FROM_GEOJSON_GEOMETRY"
            | "TO_GEOJSON_GEOMETRY"
            | "ST_AREA"
            | "ST_LENGTH"
    ) || (name == "ST_DISTANCE" && args.iter().any(|a| is_geography(a.data_type())))
    {
        return sphere::evaluate(name, args, n);
    }
    if args
        .iter()
        .any(|a| is_geometry(a.data_type()) && a.as_struct().column(5).null_count() != n)
    {
        return operations::evaluate(name, args, n);
    }
    let valid = |i| {
        args.iter()
            .all(|a| a.data_type() != &DataType::Null && a.is_valid(i))
    };
    if name == "ST_POINT" {
        if !(2..=4).contains(&args.len()) {
            return Err(invalid());
        }
        let has_id = args.len() == 4 || (args.len() == 3 && srid_type(args[2].data_type()));
        let count = args.len() - usize::from(has_id);
        let coords = args[..count]
            .iter()
            .map(numeric)
            .collect::<Result<Vec<_>>>()?;
        let ids = if has_id {
            if !srid_type(args[count].data_type()) {
                return Err(invalid());
            }
            Some(compute::cast(&args[count], &DataType::Int32)?)
        } else {
            None
        };
        let mut points = Vec::with_capacity(n);
        for i in 0..n {
            if !valid(i) {
                points.push(None);
                continue;
            }
            let coord = |j: usize| coords[j].as_primitive::<Float64Type>().value(i);
            points.push(Some(Point {
                x: coord(0),
                y: coord(1),
                z: if count == 3 {
                    Some(elevation(coord(2))?)
                } else {
                    None
                },
                srid: ids
                    .as_ref()
                    .map_or(0, |a| a.as_primitive::<Int32Type>().value(i)),
                empty: false,
            }));
        }
        return column(points);
    }
    let Some(a) = args.first() else {
        return Err(invalid());
    };
    let binary = matches!(
        name,
        "ST_DISTANCE" | "ST_EQUALS" | "ST_CONTAINS" | "ST_WITHIN" | "ST_INTERSECTS" | "ST_DISJOINT"
    );
    let arity = if binary || name == "ST_SETSRID" || (name == "ST_FORCE3D" && args.len() == 2) {
        2
    } else {
        1
    };
    if args.len() != arity {
        return Err(invalid());
    }
    if matches!(
        name,
        "ST_LINEFROMTEXT"
            | "ST_POLYGON"
            | "ST_GEOMETRYFROMTEXT"
            | "ST_GEOMFROMEWKT"
            | "ST_GEOMFROMBINARY"
    ) {
        let bin = name == "ST_GEOMFROMBINARY";
        if !matches!(
            (bin, a.data_type()),
            (_, DataType::Null)
                | (
                    true,
                    DataType::Binary | DataType::LargeBinary | DataType::BinaryView
                )
                | (
                    false,
                    DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8
                )
        ) {
            return Err(invalid());
        }
        let values = compute::cast(
            a,
            if bin {
                &DataType::Binary
            } else {
                &DataType::Utf8
            },
        )?;
        return shape_column(
            (0..n)
                .map(|i| {
                    if !valid(i) {
                        Ok(None)
                    } else if bin {
                        shapes::parse_binary(values.as_binary::<i32>().value(i)).map(Some)
                    } else {
                        shapes::parse_text(
                            values.as_string::<i32>().value(i),
                            name == "ST_GEOMFROMEWKT",
                        )
                        .and_then(|shape| match (name, &shape) {
                            ("ST_POLYGON", Shape::Polygon(..))
                            | ("ST_LINEFROMTEXT", Shape::Line(..)) => Ok(Some(shape)),
                            ("ST_POLYGON" | "ST_LINEFROMTEXT", _) => {
                                Err(KaveonError::InvalidFunctionArgument(format!(
                                    "Unexpected geometry for {name}"
                                )))
                            }
                            _ => Ok(Some(shape)),
                        })
                    }
                })
                .collect::<Result<_>>()?,
        );
    }
    if args[..if binary { 2 } else { 1 }]
        .iter()
        .any(|a| !is_geometry(a.data_type()) && a.data_type() != &DataType::Null)
    {
        return Err(invalid());
    }
    if binary {
        let mut distances = Vec::new();
        let mut tests = Vec::new();
        for i in 0..n {
            let pair = valid(i).then(|| (get(a, i), get(&args[1], i)));
            if let Some((p, q)) = pair
                && p.srid != 0
                && q.srid != 0
                && p.srid != q.srid
            {
                return Err(KaveonError::InvalidFunctionArgument(
                    "Geometry SRIDs do not match".into(),
                ));
            }
            let pair = pair.filter(|(p, q)| !p.empty && !q.empty);
            if name == "ST_DISTANCE" {
                distances.push(pair.map(|(p, q)| {
                    let dx = p.x - q.x;
                    let dy = p.y - q.y;
                    (dx * dx + dy * dy).sqrt()
                }));
            } else {
                let equal = pair.is_some_and(|(p, q)| p.x == q.x && p.y == q.y);
                tests.push(valid(i).then_some(equal != (name == "ST_DISJOINT")));
            }
        }
        return if name == "ST_DISTANCE" {
            Ok(Arc::new(Float64Array::from(distances)))
        } else {
            Ok(Arc::new(BooleanArray::from(tests)))
        };
    }
    let points = (0..n).map(|i| valid(i).then(|| get(a, i)));
    match name {
        "ST_SETSRID" | "ST_FORCE2D" | "ST_FORCE3D" => {
            let other = match (name, args.get(1)) {
                ("ST_SETSRID", Some(id)) if srid_type(id.data_type()) => {
                    Some(compute::cast(id, &DataType::Int32)?)
                }
                ("ST_SETSRID", _) => return Err(invalid()),
                ("ST_FORCE3D", Some(z)) => Some(numeric(z)?),
                _ => None,
            };
            column(
                points
                    .enumerate()
                    .map(|(i, p)| {
                        p.map(|mut p| {
                            if name == "ST_SETSRID" {
                                p.srid =
                                    other.as_ref().unwrap().as_primitive::<Int32Type>().value(i);
                            } else if name == "ST_FORCE2D" {
                                p.z = None;
                            } else if !p.empty && p.z.is_none() {
                                p.z =
                                    Some(elevation(other.as_ref().map_or(0., |v| {
                                        v.as_primitive::<Float64Type>().value(i)
                                    }))?);
                            }
                            Ok(p)
                        })
                        .transpose()
                    })
                    .collect::<Result<_>>()?,
            )
        }
        "ST_ASBINARY" | "ST_ASEWKB" => {
            Ok(Arc::new(BinaryArray::from_iter(points.map(|p| {
                p.map(|p| codec::as_binary(p, name == "ST_ASEWKB"))
            }))))
        }
        "ST_ASTEXT" | "ST_ASEWKT" => {
            Ok(Arc::new(StringArray::from_iter(points.map(|p| {
                p.map(|p| codec::as_text(p, name == "ST_ASEWKT"))
            }))))
        }
        "ST_GEOMETRYTYPE" => Ok(Arc::new(StringArray::from_iter(
            points.map(|p| p.map(|_| "ST_Point")),
        ))),
        "ST_ISVALID" | "ST_ISEMPTY" | "ST_ISSIMPLE" => {
            Ok(Arc::new(BooleanArray::from_iter(points.map(|p| {
                p.map(|p| match name {
                    "ST_ISVALID" => p.empty || (p.x.is_finite() && p.y.is_finite()),
                    "ST_ISEMPTY" => p.empty,
                    _ => true,
                })
            }))))
        }
        "ST_X" | "ST_XMAX" | "ST_XMIN" | "ST_Y" | "ST_YMAX" | "ST_YMIN" | "ST_Z" => {
            Ok(Arc::new(Float64Array::from_iter(points.map(|p| {
                p.filter(|p| !p.empty).and_then(|p| match name {
                    "ST_X" | "ST_XMAX" | "ST_XMIN" => Some(p.x),
                    "ST_Z" => p.z,
                    _ => Some(p.y),
                })
            }))))
        }
        "ST_SRID" | "ST_NUMGEOMETRIES" => Ok(Arc::new(Int32Array::from_iter(points.map(|p| {
            p.map(|p| {
                if name == "ST_SRID" {
                    p.srid
                } else {
                    i32::from(!p.empty)
                }
            })
        })))),
        "ST_NUMPOINTS" => Ok(Arc::new(Int64Array::from_iter(
            points.map(|p| p.map(|p| i64::from(!p.empty))),
        ))),
        "ST_DIMENSION" | "ST_COORDDIM" => Ok(Arc::new(Int8Array::from_iter(points.map(|p| {
            p.map(|p| {
                if name == "ST_DIMENSION" {
                    0
                } else {
                    2 + i8::from(p.z.is_some())
                }
            })
        })))),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::record_batch::RecordBatch;

    #[test]
    fn point_state_survives_arrow_ipc_and_slicing() {
        let point = Point {
            x: -1.25,
            y: 2.0,
            z: Some(3.5),
            srid: 4326,
            empty: false,
        };
        let empty = Point {
            empty: true,
            ..Default::default()
        };
        let line = shapes::parse_text("SRID=4326;LINESTRING (1 2, 3 4)", true).unwrap();
        let polygon = shapes::parse_text("POLYGON ((0 0, 1 0, 1 1, 0 0))", false).unwrap();
        let values = shape_column(vec![
            None,
            Some(Shape::Point(point)),
            None,
            Some(Shape::Point(empty)),
            Some(line.clone()),
            Some(polygon.clone()),
        ])
        .unwrap();
        let batch = RecordBatch::try_from_iter([("point", values.slice(1, 5))]).unwrap();
        let mut data = Vec::new();
        {
            let mut writer =
                arrow::ipc::writer::StreamWriter::try_new(&mut data, &batch.schema()).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }
        let batch = arrow::ipc::reader::StreamReader::try_new(data.as_slice(), None)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let array = batch.column(0);
        assert!(is_geometry(array.data_type()));
        assert_eq!(get(array, 0), point);
        assert_eq!(text(array, 0), "POINT (-1.25 2)");
        assert!(array.is_null(1));
        assert!(get(array, 2).empty);
        assert_eq!(read_shape(array, 3).unwrap(), line);
        assert_eq!(read_shape(array, 4).unwrap(), polygon);
        let counts = evaluate("ST_NUMPOINTS", std::slice::from_ref(array), 5).unwrap();
        assert_eq!(
            counts
                .as_primitive::<arrow::datatypes::Int64Type>()
                .iter()
                .collect::<Vec<_>>(),
            vec![Some(1), None, Some(0), Some(2), Some(4)]
        );
    }

    #[test]
    fn untyped_null_does_not_become_coordinate_zero() {
        let null = Arc::new(arrow::array::NullArray::new(2)) as ArrayRef;
        let y = Arc::new(Int32Array::from(vec![1, 2])) as ArrayRef;
        let points = evaluate("ST_POINT", &[null.clone(), y], 2).unwrap();
        assert_eq!(points.null_count(), 2);
        assert_eq!(evaluate("ST_X", &[null], 2).unwrap().null_count(), 2);
    }
}
