//! Translate the supported date patterns without letting input literals
//! escape into the formatter's own directive syntax.
use super::*;
use chrono::NaiveDate;

pub(super) fn normalize_sql(pattern: &str) -> String {
    if pattern.contains('%') || pattern.contains("HH:mm") {
        return pattern.to_owned();
    }
    pattern.to_ascii_uppercase()
}

fn bad() -> KaveonError {
    KaveonError::InvalidFunctionArgument("invalid date or unsupported date format".into())
}

fn pattern(name: &str, input: &str) -> Result<String> {
    let mut out = String::new();
    if name == "DATE_PARSE" {
        let mut chars = input.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            let token = chars.next().ok_or_else(bad)?;
            match token {
                'i' => out.push_str("%M"),
                's' | 'S' => out.push_str("%S"),
                'f' => {
                    if !out.ends_with('.') {
                        return Err(bad());
                    }
                    out.pop();
                    out.push_str("%.f")
                }
                'M' => out.push_str("%B"),
                'W' => out.push_str("%A"),
                'h' => out.push_str("%I"),
                'Y' | 'y' | 'm' | 'd' | 'H' | 'T' | 'b' | 'a' | 'j' | 'p' | 'I' | '%' => {
                    out.push('%');
                    out.push(token)
                }
                _ => return Err(bad()),
            }
        }
        return Ok(out);
    }
    let sql = name != "FORMAT_DATETIME";
    let normalized = if sql {
        input.to_ascii_uppercase()
    } else {
        input.to_owned()
    };
    let mut rest = normalized.as_str();
    let mut quoted = false;
    while let Some(c) = rest.chars().next() {
        if c == '\'' {
            rest = &rest[1..];
            if let Some(tail) = rest.strip_prefix('\'') {
                out.push('\'');
                rest = tail
            } else {
                quoted = !quoted
            }
            continue;
        }
        if quoted || !c.is_ascii_alphabetic() {
            if c == '%' {
                out.push('%')
            }
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let tokens: &[(&str, &str)] = if sql {
            &[
                ("YYYY", "%Y"),
                ("YY", "%y"),
                ("MM", "%m"),
                ("DD", "%d"),
                ("HH24", "%H"),
                ("MI", "%M"),
                ("SS", "%S"),
            ]
        } else {
            &[
                ("yyyy", "%Y"),
                ("yy", "%y"),
                ("MMMM", "%B"),
                ("MMM", "%b"),
                ("MM", "%m"),
                ("dd", "%d"),
                ("HH", "%H"),
                ("mm", "%M"),
                ("ss", "%S"),
                ("SSSSSS", "%6f"),
                ("SSS", "%3f"),
                ("ZZ", "%:z"),
                ("Z", "%z"),
            ]
        };
        let (token, replacement) = tokens
            .iter()
            .find(|(token, _)| rest.starts_with(token))
            .ok_or_else(bad)?;
        out.push_str(replacement);
        rest = &rest[token.len()..];
    }
    if quoted {
        return Err(bad());
    }
    Ok(out)
}
pub(super) fn evaluate(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    check_arity(name, args, 2)?;
    if args.iter().any(|a| a.data_type() == &DataType::Null) {
        return Ok(arrow::array::new_null_array(
            &match name {
                "FORMAT_DATETIME" => DataType::Utf8,
                "TO_DATE" => DataType::Date32,
                _ => DataType::Timestamp(TimeUnit::Millisecond, None),
            },
            rows,
        ));
    }
    if name == "FORMAT_DATETIME" {
        let zone = match args[0].data_type() {
            DataType::Timestamp(_, zone) => zone.as_deref(),
            _ => None,
        };
        let mut result = StringBuilder::with_capacity(rows, 0);
        for row in 0..rows {
            let (Some(us), Some(fmt)) = (
                timestamp_value_micros(&args[0], row)?,
                text_value(&args[1], row)?,
            ) else {
                result.append_null();
                continue;
            };
            let wall = wall_clock_micros(us, zone)?;
            let offset =
                chrono::FixedOffset::east_opt(((wall - us) / 1_000_000) as i32).ok_or_else(bad)?;
            let utc = chrono::DateTime::from_timestamp_micros(us).ok_or_else(bad)?;
            result.append_value(
                utc.with_timezone(&offset)
                    .format(&pattern(name, fmt)?)
                    .to_string(),
            );
        }
        return Ok(Arc::new(result.finish()));
    }
    let values = (0..rows)
        .map(|row| {
            let (Some(input), Some(fmt)) = (text_value(&args[0], row)?, text_value(&args[1], row)?)
            else {
                return Ok(None);
            };
            let fmt = pattern(name, fmt)?;
            let parsed = NaiveDateTime::parse_from_str(input, &fmt)
                .or_else(|_| {
                    NaiveDate::parse_from_str(input, &fmt)
                        .map(|d| d.and_time(chrono::NaiveTime::MIN))
                })
                .map_err(|_| bad())?;
            Ok(Some(parsed.and_utc().timestamp_millis()))
        })
        .collect::<Result<Vec<_>>>()?;
    if name == "TO_DATE" {
        let days = values
            .into_iter()
            .map(|v| v.map(|ms| ms.div_euclid(86_400_000) as i32))
            .collect::<Vec<_>>();
        return Ok(Arc::new(Date32Array::from(days)));
    }
    Ok(Arc::new(TimestampMillisecondArray::from(values)))
}
