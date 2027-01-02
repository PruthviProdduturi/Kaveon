//! Geometry-to-BingTile covering sets.
use super::{Point, is_geometry, planar, read_shape, shapes::Shape};
use crate::bing_tile::{self, Tile};
use arrow::{
    array::{Array, ArrayRef, Int64Array, ListArray},
    buffer::{NullBuffer, OffsetBuffer, ScalarBuffer},
    compute,
    datatypes::{DataType, Field},
};
use kaveon_core::{KaveonError, Result};
use std::sync::Arc;

const MAX_TILES: i64 = 1_000_000;
const MAX_TILE_VERTEX_CHECKS: i64 = 25_000_000;
const MAX_LATITUDE: f64 = 85.05112878;
const MIN_LATITUDE: f64 = -85.05112878;

#[derive(Clone, Copy)]
struct Envelope {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

fn envelope(shape: &Shape) -> Option<Envelope> {
    let mut points = shape.vertices();
    let first = *points.next()?;
    let mut result = Envelope {
        min_x: first.x,
        min_y: first.y,
        max_x: first.x,
        max_y: first.y,
    };
    for point in points {
        result.min_x = result.min_x.min(point.x);
        result.min_y = result.min_y.min(point.y);
        result.max_x = result.max_x.max(point.x);
        result.max_y = result.max_y.max(point.y);
    }
    Some(result)
}

fn point_or_rectangle(shape: &Shape, envelope: Envelope) -> bool {
    if matches!(shape, Shape::Point(point) if !point.empty) {
        return true;
    }
    let Shape::Polygon(rings, _) = shape else {
        return false;
    };
    if rings.len() != 1 || rings[0].len() != 5 {
        return false;
    }
    let mut corners = [false; 4];
    for point in &rings[0][..4] {
        let corner = match (
            point.x == envelope.min_x,
            point.x == envelope.max_x,
            point.y == envelope.min_y,
            point.y == envelope.max_y,
        ) {
            (true, false, true, false) => 0,
            (true, false, false, true) => 1,
            (false, true, true, false) => 2,
            (false, true, false, true) => 3,
            _ => return false,
        };
        if std::mem::replace(&mut corners[corner], true) {
            return false;
        }
    }
    corners.into_iter().all(|present| present)
}

fn lower_right_tile(envelope: Envelope, zoom: i32) -> Tile {
    let mut tile = bing_tile::point_tile(envelope.min_y, envelope.max_x, zoom);
    let (upper_left_x, upper_left_y) = bing_tile::corner(tile.x, tile.y, zoom);
    if upper_left_x == envelope.max_x {
        tile.x -= 1;
    }
    if upper_left_y == envelope.min_y {
        tile.y -= 1;
    }
    tile
}

fn covers(shape: &Shape, rect: Envelope) -> bool {
    let in_rect = |point: &Point| {
        !point.empty
            && (rect.min_x..=rect.max_x).contains(&point.x)
            && (rect.min_y..=rect.max_y).contains(&point.y)
    };
    if shape.vertices().any(in_rect) {
        return true;
    }

    let corners = [
        Point {
            x: rect.min_x,
            y: rect.min_y,
            ..Point::default()
        },
        Point {
            x: rect.min_x,
            y: rect.max_y,
            ..Point::default()
        },
        Point {
            x: rect.max_x,
            y: rect.min_y,
            ..Point::default()
        },
        Point {
            x: rect.max_x,
            y: rect.max_y,
            ..Point::default()
        },
    ];
    if corners
        .iter()
        .any(|&corner| planar::intersects_point(shape, corner))
    {
        return true;
    }

    let edges = [
        (corners[0], corners[1]),
        (corners[1], corners[3]),
        (corners[3], corners[2]),
        (corners[2], corners[0]),
    ];
    let crosses_edge = |points: &[Point]| {
        points.windows(2).any(|segment| {
            edges
                .iter()
                .any(|&(a, b)| planar::segments_intersect(segment[0], segment[1], a, b))
        })
    };
    match shape {
        Shape::Point(_) | Shape::MultiPoint(_, _) => false,
        Shape::Line(points, _) => crosses_edge(points),
        Shape::Polygon(rings, _) => rings.iter().any(|ring| crosses_edge(ring)),
    }
}

fn tile_cover(shape: &Shape, zoom: i32) -> Result<Vec<Tile>> {
    let Some(envelope) = envelope(shape) else {
        return Ok(Vec::new());
    };
    if envelope.min_y < MIN_LATITUDE || envelope.max_y > MAX_LATITUDE {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Latitude span for the geometry must be in [{MIN_LATITUDE:.2}, {MAX_LATITUDE:.2}] range"
        )));
    }
    if envelope.min_x < -180.0 || envelope.max_x > 180.0 {
        return Err(KaveonError::InvalidFunctionArgument(
            "Longitude span for the geometry must be in [-180.00, 180.00] range".into(),
        ));
    }

    let top_left = bing_tile::point_tile(envelope.max_y, envelope.min_x, zoom);
    let bottom_right = lower_right_tile(envelope, zoom);
    let width = i64::from(bottom_right.x) - i64::from(top_left.x) + 1;
    let height = i64::from(bottom_right.y) - i64::from(top_left.y) + 1;
    let tile_count = width.checked_mul(height).ok_or_else(|| {
        KaveonError::InvalidFunctionArgument(
            "The zoom level is too high or the geometry is too complex to compute a set of covering Bing tiles.".into(),
        )
    })?;
    if tile_count <= 0 {
        return Ok(Vec::new());
    }

    let simple_rectangle = point_or_rectangle(shape, envelope);
    let vertex_count = i64::try_from(shape.vertices().count()).unwrap_or(i64::MAX);
    if simple_rectangle && tile_count > MAX_TILES {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "The number of tiles covering input rectangle exceeds the limit of 1M. Number of tiles: {tile_count}. Rectangle: xMin={:.2}, yMin={:.2}, xMax={:.2}, yMax={:.2}. Zoom level: {zoom}.",
            envelope.min_x, envelope.min_y, envelope.max_x, envelope.max_y
        )));
    }
    if !simple_rectangle
        && tile_count
            .checked_mul(vertex_count)
            .is_none_or(|checks| checks > MAX_TILE_VERTEX_CHECKS)
    {
        return Err(KaveonError::InvalidFunctionArgument(
            "The zoom level is too high or the geometry is too complex to compute a set of covering Bing tiles. Please use a lower zoom level or convert the geometry to its bounding box using the ST_Envelope function.".into(),
        ));
    }

    let capacity = usize::try_from(tile_count).map_err(|_| {
        KaveonError::InvalidFunctionArgument(
            "The zoom level is too high to compute a set of covering Bing tiles.".into(),
        )
    })?;
    let mut result = Vec::with_capacity(capacity);
    for x in top_left.x..=bottom_right.x {
        for y in top_left.y..=bottom_right.y {
            let tile = Tile { x, y, zoom };
            if simple_rectangle {
                result.push(tile);
                continue;
            }
            let (left, top) = bing_tile::corner(x, y, zoom);
            let (right, bottom) = bing_tile::corner(x + 1, y + 1, zoom);
            if covers(
                shape,
                Envelope {
                    min_x: left,
                    min_y: bottom,
                    max_x: right,
                    max_y: top,
                },
            ) {
                result.push(tile);
            }
        }
    }
    Ok(result)
}

pub(crate) fn evaluate(args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    if args.len() != 2 {
        return Err(KaveonError::FunctionNotFound(
            "Unsupported geometry_to_bing_tiles overload".into(),
        ));
    }
    if args.iter().any(|argument| argument.len() != n) {
        return Err(KaveonError::Execution(
            "geometry_to_bing_tiles argument length mismatch".into(),
        ));
    }
    if !is_geometry(args[0].data_type()) && args[0].data_type() != &DataType::Null {
        return Err(KaveonError::FunctionNotFound(
            "geometry_to_bing_tiles requires a geometry argument".into(),
        ));
    }
    if !matches!(
        args[1].data_type(),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 | DataType::Null
    ) {
        return Err(KaveonError::FunctionNotFound(
            "geometry_to_bing_tiles requires an integer zoom level".into(),
        ));
    }
    let zooms = if args[1].data_type() == &DataType::Null {
        None
    } else {
        Some(compute::cast(&args[1], &DataType::Int64)?)
    };
    let zooms = zooms
        .as_ref()
        .map(|array| {
            array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(|| KaveonError::Execution("Invalid Bing tile zoom array".into()))
        })
        .transpose()?;

    let mut offsets = Vec::with_capacity(n + 1);
    let mut validity = Vec::with_capacity(n);
    let mut values = Vec::new();
    offsets.push(0_i32);
    for row in 0..n {
        if args[0].data_type() == &DataType::Null
            || !args[0].is_valid(row)
            || zooms.is_none_or(|array| array.is_null(row))
        {
            validity.push(false);
        } else {
            let zoom = bing_tile::check_zoom(zooms.expect("non-null zoom array").value(row))?;
            let shape = read_shape(&args[0], row)?;
            values.extend(tile_cover(&shape, zoom)?.into_iter().map(Some));
            validity.push(true);
        }
        offsets.push(i32::try_from(values.len()).map_err(|_| {
            KaveonError::Execution("Bing tile array exceeds Arrow list capacity".into())
        })?);
    }
    let tile_values = bing_tile::tile_array(&values)?;
    Ok(Arc::new(ListArray::try_new(
        Arc::new(Field::new("item", bing_tile::tile_type(), true)),
        OffsetBuffer::new(ScalarBuffer::from(offsets)),
        tile_values,
        Some(NullBuffer::from(validity)),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{AsArray, Int32Array, StringArray, StructArray};

    fn geometry(values: &[Option<&str>]) -> ArrayRef {
        let text = Arc::new(StringArray::from(values.to_vec()));
        super::super::evaluate("ST_GEOMETRYFROMTEXT", &[text], values.len()).unwrap()
    }

    fn tile_rows(array: &ArrayRef, row: usize) -> Option<Vec<(i32, i32, i32)>> {
        let values = array.as_list::<i32>();
        if values.is_null(row) {
            return None;
        }
        let tiles = values.value(row);
        let tiles = tiles.as_any().downcast_ref::<StructArray>().unwrap();
        let x = tiles
            .column(0)
            .as_primitive::<arrow::datatypes::Int32Type>();
        let y = tiles
            .column(1)
            .as_primitive::<arrow::datatypes::Int32Type>();
        let zoom = tiles
            .column(2)
            .as_primitive::<arrow::datatypes::Int32Type>();
        Some(
            (0..tiles.len())
                .map(|i| (x.value(i), y.value(i), zoom.value(i)))
                .collect(),
        )
    }

    #[test]
    fn tile_cover_matches_trino_483_point_line_polygon_and_boundary_vectors() {
        let shapes = geometry(&[
            Some("POINT (1 1)"),
            Some("LINESTRING (1 1, 3 3)"),
            Some("MULTIPOINT ((1 1), (60 60))"),
            Some("POLYGON ((-10 -10, -10 10, 10 10, 10 -10, -10 -10))"),
            Some("POINT (0 0)"),
            Some(
                "POLYGON ((-10 -10, -10 10, 10 10, 10 -10, -10 -10), (-2 -2, 2 -2, 2 2, -2 2, -2 -2))",
            ),
            Some("POLYGON EMPTY"),
            None,
        ]);
        let zooms: ArrayRef = Arc::new(Int32Array::from(vec![3, 3, 3, 3, 3, 3, 3, 3]));
        let result = evaluate(&[shapes, zooms], 8).unwrap();
        assert_eq!(tile_rows(&result, 0), Some(vec![(4, 3, 3)]));
        assert_eq!(tile_rows(&result, 1), Some(vec![(4, 3, 3)]));
        assert_eq!(tile_rows(&result, 2), Some(vec![(4, 3, 3), (5, 2, 3)]));
        assert_eq!(
            tile_rows(&result, 3),
            Some(vec![(3, 3, 3), (3, 4, 3), (4, 3, 3), (4, 4, 3)])
        );
        // Trino 483's lower-right boundary adjustment produces an empty range
        // when a point lies exactly at a tile corner.
        assert_eq!(tile_rows(&result, 4), Some(vec![]));
        assert_eq!(
            tile_rows(&result, 5),
            Some(vec![(3, 3, 3), (3, 4, 3), (4, 3, 3), (4, 4, 3)])
        );
        assert_eq!(tile_rows(&result, 6), Some(vec![]));
        assert_eq!(tile_rows(&result, 7), None);
    }

    #[test]
    fn tile_cover_rejects_out_of_range_geometry_and_zoom() {
        let shapes = geometry(&[Some("POINT (0 90)")]);
        let zooms: ArrayRef = Arc::new(Int32Array::from(vec![3]));
        assert!(matches!(
            evaluate(&[shapes, zooms], 1),
            Err(KaveonError::InvalidFunctionArgument(_))
        ));

        let shapes = geometry(&[Some("POINT (1 1)")]);
        let zooms: ArrayRef = Arc::new(Int32Array::from(vec![24]));
        assert!(matches!(
            evaluate(&[shapes, zooms], 1),
            Err(KaveonError::InvalidFunctionArgument(_))
        ));
    }
}
