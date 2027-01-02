//! Trino-compatible Bing tile scalar functions.
//!
//! BingTile is represented as a tagged Arrow struct (`x`, `y`, `zoom`) rather
//! than exposing Trino's private packed-long representation. The tag keeps the
//! SQL type distinct from an ordinary row through Arrow IPC and nested arrays.
use arrow::{
    array::{Array, ArrayRef, AsArray, Int8Array, Int32Array, ListArray, StringArray, StructArray},
    buffer::{NullBuffer, OffsetBuffer, ScalarBuffer},
    compute,
    datatypes::{DataType, Field},
};
use kaveon_core::{KaveonError, Result};
use std::sync::{Arc, LazyLock};

const MAX_ZOOM: i32 = 23;
const MAX_LATITUDE: f64 = 85.05112878;
const MIN_LATITUDE: f64 = -85.05112878;
const EARTH_RADIUS_KM: f64 = 6371.01;
static BING_TILE_TYPE: LazyLock<DataType> = LazyLock::new(|| {
    DataType::Struct(
        vec![
            Field::new("x", DataType::Int32, false)
                .with_metadata([("kaveon.logical_type".into(), "bing_tile.v1".into())].into()),
            Field::new("y", DataType::Int32, false),
            Field::new("zoom", DataType::Int32, false),
        ]
        .into(),
    )
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Tile {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) zoom: i32,
}

pub fn is_bing_tile(data_type: &DataType) -> bool {
    data_type == &*BING_TILE_TYPE
}

fn invalid(name: &str) -> KaveonError {
    KaveonError::FunctionNotFound(format!("No matching overload for {name}"))
}

pub(crate) fn tile_type() -> DataType {
    BING_TILE_TYPE.clone()
}

pub(crate) fn tile_array(values: &[Option<Tile>]) -> Result<ArrayRef> {
    let fields = match &*BING_TILE_TYPE {
        DataType::Struct(fields) => fields.clone(),
        _ => unreachable!(),
    };
    let valid = NullBuffer::from_iter(values.iter().map(Option::is_some));
    let x = values
        .iter()
        .map(|t| t.map_or(0, |t| t.x))
        .collect::<Vec<_>>();
    let y = values
        .iter()
        .map(|t| t.map_or(0, |t| t.y))
        .collect::<Vec<_>>();
    let zoom = values
        .iter()
        .map(|t| t.map_or(0, |t| t.zoom))
        .collect::<Vec<_>>();
    Ok(Arc::new(StructArray::try_new(
        fields,
        vec![
            Arc::new(Int32Array::from(x)),
            Arc::new(Int32Array::from(y)),
            Arc::new(Int32Array::from(zoom)),
        ],
        Some(valid),
    )?))
}

fn read_tiles(array: &ArrayRef) -> Result<Vec<Option<Tile>>> {
    if !is_bing_tile(array.data_type()) {
        return Err(invalid("BING_TILE"));
    }
    let values = array
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| invalid("BING_TILE"))?;
    let x = values
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| invalid("BING_TILE"))?;
    let y = values
        .column(1)
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| invalid("BING_TILE"))?;
    let zoom = values
        .column(2)
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| invalid("BING_TILE"))?;
    Ok((0..array.len())
        .map(|i| {
            values.is_valid(i).then(|| Tile {
                x: x.value(i),
                y: y.value(i),
                zoom: zoom.value(i),
            })
        })
        .collect())
}

fn integer_values(array: &ArrayRef, name: &str) -> Result<Vec<Option<i64>>> {
    if array.data_type() == &DataType::Null {
        return Ok(vec![None; array.len()]);
    }
    if !matches!(
        array.data_type(),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64
    ) {
        return Err(invalid(name));
    }
    let values = compute::cast(array, &DataType::Int64)?;
    let values = values
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .ok_or_else(|| invalid(name))?;
    Ok((0..array.len())
        .map(|i| values.is_valid(i).then(|| values.value(i)))
        .collect())
}

fn double_values(array: &ArrayRef, name: &str) -> Result<Vec<Option<f64>>> {
    if array.data_type() == &DataType::Null {
        return Ok(vec![None; array.len()]);
    }
    if !matches!(
        array.data_type(),
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal128(_, _)
    ) {
        return Err(invalid(name));
    }
    let values = compute::cast(array, &DataType::Float64)?;
    let values = values
        .as_any()
        .downcast_ref::<arrow::array::Float64Array>()
        .ok_or_else(|| invalid(name))?;
    Ok((0..array.len())
        .map(|i| values.is_valid(i).then(|| values.value(i)))
        .collect())
}

pub(crate) fn check_zoom(zoom: i64) -> Result<i32> {
    if zoom < 1 {
        return Err(KaveonError::InvalidFunctionArgument(
            "Zoom level must be > 0".into(),
        ));
    }
    if zoom > i64::from(MAX_ZOOM) {
        return Err(KaveonError::InvalidFunctionArgument(
            "Zoom level must be <= 23".into(),
        ));
    }
    Ok(zoom as i32)
}

fn coordinate(value: i64, zoom: i32) -> Result<i32> {
    let edge = 1i64 << zoom;
    if value < 0 || value >= edge {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "XY coordinates for a Bing tile at zoom level {zoom} must be within [0, {edge}) range"
        )));
    }
    Ok(value as i32)
}

fn from_quadkey(key: &str) -> Result<Tile> {
    if key.is_empty() {
        return Err(KaveonError::InvalidFunctionArgument(
            "QuadKey must not be empty string".into(),
        ));
    }
    if key.len() > MAX_ZOOM as usize {
        return Err(KaveonError::InvalidFunctionArgument(
            "QuadKey must be 23 characters or less".into(),
        ));
    }
    let mut x = 0i32;
    let mut y = 0i32;
    for (index, digit) in key.bytes().enumerate() {
        let mask = 1i32 << (key.len() - index - 1);
        match digit {
            b'0' => {}
            b'1' => x |= mask,
            b'2' => y |= mask,
            b'3' => {
                x |= mask;
                y |= mask;
            }
            _ => {
                return Err(KaveonError::InvalidFunctionArgument(format!(
                    "Invalid QuadKey digit sequence: {key}"
                )));
            }
        }
    }
    Ok(Tile {
        x,
        y,
        zoom: key.len() as i32,
    })
}

fn quadkey(tile: Tile) -> String {
    let mut out = String::with_capacity(tile.zoom as usize);
    for level in (0..tile.zoom).rev() {
        let digit = u8::from(tile.x & (1 << level) != 0) + 2 * u8::from(tile.y & (1 << level) != 0);
        out.push(char::from(b'0' + digit));
    }
    out
}

fn check_lat_lon(latitude: f64, longitude: f64) -> Result<()> {
    if !(MIN_LATITUDE..=MAX_LATITUDE).contains(&latitude) {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Latitude must be between {MIN_LATITUDE} and {MAX_LATITUDE}"
        )));
    }
    if !(-180.0..=180.0).contains(&longitude) {
        return Err(KaveonError::InvalidFunctionArgument(
            "Longitude must be between -180.0 and 180.0".into(),
        ));
    }
    Ok(())
}

pub(crate) fn point_tile(latitude: f64, longitude: f64, zoom: i32) -> Tile {
    let edge = (1u64 << zoom) as f64;
    let x = (((longitude + 180.0) / 360.0 * edge).floor() as i64).clamp(0, edge as i64 - 1);
    let sin_latitude = latitude.to_radians().sin();
    let y_axis =
        0.5 - ((1.0 + sin_latitude) / (1.0 - sin_latitude)).ln() / (4.0 * std::f64::consts::PI);
    let y = (y_axis * edge).floor() as i64;
    Tile {
        x: x as i32,
        y: y.clamp(0, edge as i64 - 1) as i32,
        zoom,
    }
}

pub(crate) fn corner(x: i32, y: i32, zoom: i32) -> (f64, f64) {
    let map_size = 256.0 * (1u64 << zoom) as f64;
    let px = ((f64::from(x) * 256.0).clamp(0.0, map_size) / map_size) - 0.5;
    let py = 0.5 - ((f64::from(y) * 256.0).clamp(0.0, map_size) / map_size);
    let latitude =
        90.0 - 360.0 * (-py * 2.0 * std::f64::consts::PI).exp().atan() / std::f64::consts::PI;
    (360.0 * px, latitude)
}

fn tiles_around(
    latitude: f64,
    longitude: f64,
    zoom: i32,
    radius: Option<f64>,
) -> Result<Vec<Tile>> {
    check_lat_lon(latitude, longitude)?;
    let center = point_tile(latitude, longitude, zoom);
    let max = (1i32 << zoom) - 1;
    let Some(radius) = radius else {
        let mut result = Vec::with_capacity(9);
        for x in center.x - 1..=center.x + 1 {
            for y in center.y - 1..=center.y + 1 {
                if (0..=max).contains(&x) && (0..=max).contains(&y) {
                    result.push(Tile { x, y, zoom });
                }
            }
        }
        return Ok(result);
    };
    if radius.is_nan() || radius < 0.0 {
        return Err(KaveonError::InvalidFunctionArgument(
            "Radius must be >= 0".into(),
        ));
    }
    if radius > 1_000.0 {
        return Err(KaveonError::InvalidFunctionArgument(
            "Radius must be <= 1,000 km".into(),
        ));
    }
    let add_lat = |bearing: f64| {
        let lat = latitude.to_radians();
        let bearing = bearing.to_radians();
        let ratio = radius / EARTH_RADIUS_KM;
        (lat.sin() * ratio.cos() + lat.cos() * ratio.sin() * bearing.cos())
            .asin()
            .to_degrees()
            .clamp(MIN_LATITUDE, MAX_LATITUDE)
    };
    let add_lon = |bearing: f64| {
        let lat = latitude.to_radians();
        let lon = longitude.to_radians();
        let bearing = bearing.to_radians();
        let ratio = radius / EARTH_RADIUS_KM;
        let next = (lon
            + (bearing.sin() * ratio.sin() * lat.cos()).atan2(ratio.cos() - lat.sin() * lat.sin()))
        .to_degrees();
        if next > 180.0 {
            -180.0 + (next - 180.0)
        } else if next < -180.0 {
            180.0 + (next + 180.0)
        } else {
            next
        }
    };
    let top = point_tile(add_lat(0.0), longitude, zoom).y;
    let bottom = point_tile(add_lat(180.0), longitude, zoom).y;
    let left = point_tile(latitude, add_lon(270.0), zoom).x;
    let right = point_tile(latitude, add_lon(90.0), zoom).x;
    let count_x = if right < left {
        right + max - left + 2
    } else {
        right - left + 1
    };
    let count_y = bottom - top + 1;
    let count = count_x.saturating_mul(count_y);
    if count > 1_000_000 {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "The number of tiles covering input rectangle exceeds the limit of 1M. Number of tiles: {count}. Radius: {radius:.1} km. Zoom level: {zoom}."
        )));
    }
    let mut result = Vec::with_capacity(count as usize);
    for i in 0..count_x {
        result.push(Tile {
            x: (left + i) % (max + 1),
            y: center.y,
            zoom,
        });
    }
    for y in top..=bottom {
        if y != center.y {
            result.push(Tile {
                x: center.x,
                y,
                zoom,
            });
        }
    }
    let sin_lat = latitude.to_radians().sin();
    let cos_lat = latitude.to_radians().cos();
    let lon = longitude.to_radians();
    let within = |lat: f64, lon2: f64| {
        let lat2 = lat.to_radians();
        let delta_lon = lon - lon2.to_radians();
        let sin2 = lat2.sin();
        let cos2 = lat2.cos();
        let t1 = cos2 * delta_lon.sin();
        let t2 = cos_lat * sin2 - sin_lat * cos2 * delta_lon.cos();
        let t3 = sin_lat * sin2 + cos_lat * cos2 * delta_lon.cos();
        t1.hypot(t2).atan2(t3) * EARTH_RADIUS_KM <= radius
    };
    let mut append_corner_tiles = |x: i32, descending: bool, is_right: bool| {
        let range: Vec<i32> = if descending {
            (center.y + 1..=bottom).rev().collect()
        } else {
            (top..center.y).collect()
        };
        let mut include = false;
        for y in range {
            let tile = Tile { x, y, zoom };
            if include {
                result.push(tile);
                continue;
            }
            let (cx, cy) = if is_right {
                if descending {
                    corner(x, y, zoom)
                } else {
                    corner(x, y + 1, zoom)
                }
            } else if descending {
                corner(x + 1, y, zoom)
            } else {
                corner(x + 1, y + 1, zoom)
            };
            if within(cy, cx) {
                include = true;
                result.push(tile);
            }
        }
    };
    let mut x = right;
    while x != center.x {
        append_corner_tiles(x, false, true);
        append_corner_tiles(x, true, true);
        x = if x == 0 { max } else { x - 1 };
    }
    x = left;
    while x != center.x {
        append_corner_tiles(x, false, false);
        append_corner_tiles(x, true, false);
        x = (x + 1) % (max + 1);
    }
    Ok(result)
}

pub(crate) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    if args.iter().any(|a| a.len() != n) {
        return Err(KaveonError::Execution(
            "Bing tile argument length mismatch".into(),
        ));
    }
    match (name, args.len()) {
        ("BING_TILE", 3) => {
            let xs = integer_values(&args[0], name)?;
            let ys = integer_values(&args[1], name)?;
            let zs = integer_values(&args[2], name)?;
            let values = (0..n)
                .map(|i| match (xs[i], ys[i], zs[i]) {
                    (Some(x), Some(y), Some(z)) => {
                        let z = check_zoom(z)?;
                        Ok(Some(Tile {
                            x: coordinate(x, z)?,
                            y: coordinate(y, z)?,
                            zoom: z,
                        }))
                    }
                    _ => Ok(None),
                })
                .collect::<Result<Vec<_>>>()?;
            tile_array(&values)
        }
        ("BING_TILE", 1) => {
            let value = &args[0];
            if !matches!(
                value.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Null
            ) {
                return Err(invalid(name));
            }
            let strings = compute::cast(value, &DataType::Utf8)?;
            let strings = strings.as_string::<i32>();
            tile_array(
                &(0..n)
                    .map(|i| {
                        if strings.is_null(i) {
                            Ok(None)
                        } else {
                            from_quadkey(strings.value(i)).map(Some)
                        }
                    })
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        ("BING_TILE_AT", 3) => {
            let lats = double_values(&args[0], name)?;
            let lons = double_values(&args[1], name)?;
            let zooms = integer_values(&args[2], name)?;
            tile_array(
                &(0..n)
                    .map(|i| match (lats[i], lons[i], zooms[i]) {
                        (Some(lat), Some(lon), Some(z)) => {
                            check_lat_lon(lat, lon)?;
                            Ok(Some(point_tile(lat, lon, check_zoom(z)?)))
                        }
                        _ => Ok(None),
                    })
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        ("BING_TILE_QUADKEY", 1) => {
            let tiles = read_tiles(&args[0])?;
            Ok(Arc::new(StringArray::from_iter(
                tiles.iter().map(|t| t.map(quadkey)),
            )))
        }
        ("BING_TILE_ZOOM_LEVEL", 1) => {
            let tiles = read_tiles(&args[0])?;
            Ok(Arc::new(Int8Array::from_iter(
                tiles.iter().map(|t| t.map(|t| t.zoom as i8)),
            )))
        }
        ("BING_TILE_COORDINATES", 1) => {
            let tiles = read_tiles(&args[0])?;
            let fields = vec![
                Field::new("x", DataType::Int32, false),
                Field::new("y", DataType::Int32, false),
            ]
            .into();
            let x = tiles
                .iter()
                .map(|t| t.map_or(0, |t| t.x))
                .collect::<Vec<_>>();
            let y = tiles
                .iter()
                .map(|t| t.map_or(0, |t| t.y))
                .collect::<Vec<_>>();
            let valid = NullBuffer::from_iter(tiles.iter().map(Option::is_some));
            Ok(Arc::new(StructArray::try_new(
                fields,
                vec![Arc::new(Int32Array::from(x)), Arc::new(Int32Array::from(y))],
                Some(valid),
            )?))
        }
        ("BING_TILE_POLYGON", 1) => {
            let tiles = read_tiles(&args[0])?;
            let wkt = tiles.iter().map(|tile| tile.map(|t| {
                let (min_x, max_y) = corner(t.x, t.y, t.zoom); let (max_x, min_y) = corner(t.x + 1, t.y + 1, t.zoom);
                format!("POLYGON (({min_x} {min_y}, {min_x} {max_y}, {max_x} {max_y}, {max_x} {min_y}, {min_x} {min_y}))")
            })).collect::<Vec<_>>();
            let values = Arc::new(StringArray::from_iter(wkt.iter().map(|w| w.as_deref())));
            crate::geometry::evaluate("ST_GEOMETRYFROMTEXT", &[values], n)
        }
        ("BING_TILES_AROUND", 3 | 4) => {
            let lats = double_values(&args[0], name)?;
            let lons = double_values(&args[1], name)?;
            let zooms = integer_values(&args[2], name)?;
            let radii = if args.len() == 4 {
                Some(double_values(&args[3], name)?)
            } else {
                None
            };
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0i32);
            let mut all = Vec::new();
            let mut validity = Vec::with_capacity(n);
            for i in 0..n {
                if let (Some(lat), Some(lon), Some(z)) = (lats[i], lons[i], zooms[i]) {
                    let radius = radii.as_ref().and_then(|r| r[i]);
                    if args.len() == 4 && radius.is_none() {
                        validity.push(false);
                    } else {
                        let tiles = tiles_around(lat, lon, check_zoom(z)?, radius)?;
                        all.extend(tiles.into_iter().map(Some));
                        validity.push(true);
                    }
                } else {
                    validity.push(false);
                }
                offsets.push(i32::try_from(all.len()).map_err(|_| {
                    KaveonError::Execution("Bing tile array exceeds Arrow list capacity".into())
                })?);
            }
            let values = tile_array(&all)?;
            Ok(Arc::new(ListArray::try_new(
                Arc::new(Field::new("item", tile_type(), true)),
                OffsetBuffer::new(ScalarBuffer::from(offsets)),
                values,
                Some(NullBuffer::from(validity)),
            )?))
        }
        ("GEOMETRY_TO_BING_TILES", 2) => crate::geometry::geometry_to_bing_tiles(args, n),
        _ => Err(invalid(name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn integers(values: &[i32]) -> ArrayRef {
        Arc::new(Int32Array::from(values.to_vec()))
    }

    fn doubles(values: &[f64]) -> ArrayRef {
        Arc::new(arrow::array::Float64Array::from(values.to_vec()))
    }

    fn strings(values: &[&str]) -> ArrayRef {
        Arc::new(StringArray::from(values.to_vec()))
    }

    #[test]
    fn constructors_accessors_and_tile_polygon_match_trino_483_vectors() {
        let xy = evaluate(
            "BING_TILE",
            &[integers(&[3]), integers(&[5]), integers(&[3])],
            1,
        )
        .unwrap();
        let quad = evaluate("BING_TILE", &[strings(&["213"])], 1).unwrap();
        assert_eq!(read_tiles(&xy).unwrap(), read_tiles(&quad).unwrap());
        assert!(is_bing_tile(xy.data_type()));
        assert_eq!(
            evaluate("BING_TILE_QUADKEY", std::slice::from_ref(&xy), 1)
                .unwrap()
                .as_string::<i32>()
                .value(0),
            "213"
        );
        assert_eq!(
            evaluate("BING_TILE_ZOOM_LEVEL", std::slice::from_ref(&xy), 1)
                .unwrap()
                .as_primitive::<arrow::datatypes::Int8Type>()
                .value(0),
            3
        );
        let coordinates = evaluate("BING_TILE_COORDINATES", std::slice::from_ref(&xy), 1).unwrap();
        let coordinates = coordinates.as_struct();
        assert_eq!(
            coordinates
                .column(0)
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(0),
            3
        );
        assert_eq!(
            coordinates
                .column(1)
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(0),
            5
        );
        let polygon = evaluate("BING_TILE_POLYGON", &[xy], 1).unwrap();
        assert_eq!(
            crate::geometry::text(&polygon, 0),
            "POLYGON ((-45 -66.51326044311185, -45 -40.979898069620134, 0 -40.979898069620134, 0 -66.51326044311185, -45 -66.51326044311185))"
        );
    }

    #[test]
    fn coordinate_constructor_and_neighborhood_overloads_match_trino_483_vectors() {
        let tile = evaluate(
            "BING_TILE_AT",
            &[doubles(&[30.12]), doubles(&[60.0]), integers(&[15])],
            1,
        )
        .unwrap();
        let tile = read_tiles(&tile).unwrap()[0].unwrap();
        assert_eq!(
            tile,
            Tile {
                x: 21845,
                y: 13506,
                zoom: 15
            }
        );

        let neighbors = evaluate(
            "BING_TILES_AROUND",
            &[doubles(&[30.12]), doubles(&[60.0]), integers(&[15])],
            1,
        )
        .unwrap();
        let neighbors = neighbors.as_list::<i32>().value(0);
        let neighbors = read_tiles(&neighbors).unwrap();
        assert_eq!(
            neighbors,
            vec![
                Some(Tile {
                    x: 21844,
                    y: 13505,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21844,
                    y: 13506,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21844,
                    y: 13507,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21845,
                    y: 13505,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21845,
                    y: 13506,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21845,
                    y: 13507,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21846,
                    y: 13505,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21846,
                    y: 13506,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21846,
                    y: 13507,
                    zoom: 15
                }),
            ]
        );

        let around = evaluate(
            "BING_TILES_AROUND",
            &[
                doubles(&[30.12]),
                doubles(&[60.0]),
                integers(&[15]),
                doubles(&[0.5]),
            ],
            1,
        )
        .unwrap();
        let around = around.as_list::<i32>().value(0);
        assert_eq!(
            read_tiles(&around).unwrap(),
            vec![
                Some(Tile {
                    x: 21844,
                    y: 13506,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21845,
                    y: 13506,
                    zoom: 15
                }),
                Some(Tile {
                    x: 21845,
                    y: 13507,
                    zoom: 15
                }),
            ]
        );
    }

    #[test]
    fn bing_tile_validates_zoom_coordinates_and_quadkeys() {
        assert!(check_zoom(0).is_err());
        assert!(check_zoom(24).is_err());
        assert!(coordinate(8, 3).is_err());
        assert!(from_quadkey("").is_err());
        assert!(from_quadkey("2x").is_err());
        assert!(from_quadkey("213").is_ok());
    }
}
