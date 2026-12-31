use super::*;

fn quantize(value: f64) -> i64 {
    // Java Math.round chooses the higher integer on ties, including negatives.
    let scaled = value * 100_000.0;
    let floor = scaled.floor();
    if scaled - floor >= 0.5 {
        (floor + 1.0) as i64
    } else {
        floor as i64
    }
}

fn write_delta(out: &mut String, delta: i64) {
    let mut code = (delta << 1) ^ (delta >> 63);
    while code >= 32 {
        out.push(char::from(95 + (code & 31) as u8));
        code >>= 5;
    }
    // The final group is a Java char, even for overflowed extreme coordinates.
    let unit = (code + 63) as u16;
    out.push(char::from_u32(u32::from(unit)).unwrap_or('?'));
}

fn encode_line(line: &[Point]) -> String {
    let mut out = String::new();
    let (mut lat, mut lon) = (0_i64, 0_i64);
    for p in line.iter().filter(|p| !p.empty) {
        let (y, x) = (quantize(p.y), quantize(p.x));
        write_delta(&mut out, y.wrapping_sub(lat));
        write_delta(&mut out, x.wrapping_sub(lon));
        (lat, lon) = (y, x);
    }
    out
}

fn read_delta(units: &mut impl Iterator<Item = u16>) -> Result<i32> {
    // Trino's decoder accumulates signed Java ints, including for unusually
    // long groups. Each iteration consumes one input unit or returns an error.
    let mut result = 1_i32;
    let mut shift = 0_u32;
    loop {
        let unit = units.next().ok_or_else(|| {
            KaveonError::InvalidFunctionArgument("Truncated encoded polyline coordinate".into())
        })?;
        let group = i32::from(unit) - 64;
        result = result.wrapping_add(group.wrapping_shl(shift));
        if group < 31 {
            return Ok((result >> 1) ^ -(result & 1));
        }
        shift = (shift + 5) & 31;
    }
}

fn decode_line(text: &str) -> Result<Shape> {
    let mut units = text.encode_utf16().peekable();
    let (mut lat, mut lon) = (0_i32, 0_i32);
    let mut points = Vec::new();
    while units.peek().is_some() {
        lat = lat.wrapping_add(read_delta(&mut units)?);
        lon = lon.wrapping_add(read_delta(&mut units)?);
        points.push(Point {
            x: f64::from(lon) * 1e-5,
            y: f64::from(lat) * 1e-5,
            ..Point::default()
        });
    }
    if points.len() == 1 {
        points.clear();
    }
    Ok(Shape::Line(points, 0))
}

pub(super) fn evaluate(name: &str, args: &[ArrayRef], n: usize) -> Result<ArrayRef> {
    let invalid = || KaveonError::FunctionNotFound(format!("No matching overload for {name}"));
    let [input] = args else {
        return Err(invalid());
    };
    let ty = input.data_type();
    match name {
        "TO_ENCODED_POLYLINE" if is_geometry(ty) || ty == &DataType::Null => {
            let mut output = arrow::array::StringBuilder::with_capacity(n, 0);
            for row in 0..n {
                if ty == &DataType::Null || input.is_null(row) {
                    output.append_null();
                    continue;
                }
                match read_shape(input, row)? {
                    Shape::MultiPoint(points, _) | Shape::Line(points, _) => {
                        output.append_value(encode_line(&points))
                    }
                    other => {
                        let kind = if matches!(other, Shape::Point(_)) {
                            "POINT"
                        } else {
                            "POLYGON"
                        };
                        return Err(KaveonError::InvalidFunctionArgument(format!(
                            "encode_polyline only applies to MULTI_POINT or LINE_STRING. Input type is: {kind}"
                        )));
                    }
                }
            }
            Ok(Arc::new(output.finish()))
        }
        "FROM_ENCODED_POLYLINE"
            if matches!(
                ty,
                DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 | DataType::Null
            ) =>
        {
            let strings = compute::cast(input, &DataType::Utf8)?;
            let shapes = strings
                .as_string::<i32>()
                .iter()
                .map(|s| s.map(decode_line).transpose())
                .collect::<Result<Vec<_>>>()?;
            shape_column(shapes)
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polyline_orders_latitude_before_longitude_and_round_trips() {
        let sample = "_p~iF~ps|U_ulLnnqC_mqNvxq`@";
        let input = Arc::new(StringArray::from(vec![Some(sample), Some(""), None])) as ArrayRef;
        let lines = evaluate("FROM_ENCODED_POLYLINE", &[input], 3).unwrap();
        let line = read_shape(&lines, 0).unwrap();
        assert_eq!(
            shapes::as_text(&line, false),
            "LINESTRING (-120.2 38.5, -120.95 40.7, -126.45300000000002 43.252)"
        );
        let encoded = evaluate("TO_ENCODED_POLYLINE", &[lines], 3).unwrap();
        assert_eq!(
            encoded.as_string::<i32>().iter().collect::<Vec<_>>(),
            vec![Some(sample), Some(""), None]
        );
    }

    #[test]
    fn polyline_uses_xy_only_and_rounds_negative_ties_up() {
        for (wkt, expected) in [
            (
                "LINESTRING (0.000005 -0.000005, -0.000015 0.000015)",
                "?ACB",
            ),
            ("LINESTRING Z (0 0 1, 2 3 4)", "??_}hQ_seK"),
            ("LINESTRING (0 0, 0 0)", "????"),
            ("SRID=4326;LINESTRING (1 2,3 4)", "_seK_ibE_seK_seK"),
        ] {
            let Shape::Line(line, _) = shapes::parse_text(wkt, true).unwrap() else {
                panic!()
            };
            assert_eq!(encode_line(&line), expected);
        }
        let point = shape_column(vec![Some(Shape::Point(Point::default()))]).unwrap();
        assert!(matches!(
            evaluate("TO_ENCODED_POLYLINE", &[point], 1),
            Err(KaveonError::InvalidFunctionArgument(_))
        ));
    }

    #[test]
    fn polyline_truncated_groups_are_errors_and_singletons_are_empty() {
        for text in ["", "??", "_ibE_ibE"] {
            assert_eq!(decode_line(text).unwrap(), Shape::Line(Vec::new(), 0));
        }
        for text in ["?", "???", "_?", "~~~~~~", &"_".repeat(4096)] {
            assert!(matches!(
                decode_line(text),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
        let line = decode_line("~~~~~~~????").unwrap();
        assert_eq!(
            shapes::as_text(&line, false),
            "LINESTRING (0 0.00004, 0 0.00004)"
        );
    }
}
