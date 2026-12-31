use super::*;

const ISO_MS: &str = r"^(?<date>[^Tt]+)(?:[Tt](?:(?<h>[0-9]{1,2})(?::(?<m>[0-9]{1,2})(?::(?<s>[0-9]{1,2}))?)?(?:[.,](?<frac>[0-9]{1,9}))?)?(?<zone>[Zz]|[+-][0-9]{2}(?::?[0-9]{2})?)?)?$";
const ISO_NS: &str = r"^(?<date>[0-9]{4}-[0-9]{2}-[0-9]{2})[Tt](?<h>[0-9]{2}):(?<m>[0-9]{2})(?::(?<s>[0-9]{2})(?:\.(?<frac>[0-9]{0,9}))?)?(?<zone>[Zz]|[+-][0-9]{2}:[0-9]{2})?$";

fn joda_pattern(format: &str) -> Result<regex::Regex> {
    let unsupported = || {
        KaveonError::InvalidFunctionArgument(format!(
            "Unsupported PARSE_DATETIME pattern: {format:?}"
        ))
    };
    let mut tail = format.strip_prefix("yyyy-MM-dd").ok_or_else(unsupported)?;
    let mut pattern = String::from(r"^(?<date>[+-]?[0-9]{1,9}-[0-9]{1,2}-[0-9]{1,2})");
    if let Some(rest) = tail
        .strip_prefix(" HH:mm")
        .or_else(|| tail.strip_prefix("'T'HH:mm"))
    {
        pattern.push_str(if tail.starts_with(' ') { " " } else { "[Tt]" });
        pattern.push_str(r"(?<h>[0-9]{1,2}):(?<m>[0-9]{1,2})");
        tail = rest;
        if let Some(rest) = tail.strip_prefix(":ss") {
            pattern.push_str(r":(?<s>[0-9]{1,2})");
            tail = rest;
            if let Some(rest) = tail.strip_prefix('.') {
                tail = rest.trim_start_matches('S');
                let width = rest.len() - tail.len();
                if !(1..=9).contains(&width) {
                    return Err(unsupported());
                }
                pattern.push_str(&format!(r"\.(?<frac>[0-9]{{1,{width}}})"));
            }
        }
    }
    if !tail.is_empty() {
        if let Some(rest) = tail.strip_prefix(' ') {
            pattern.push(' ');
            tail = rest;
        }
        pattern.push_str(match tail {
            "Z" | "ZZ" => r"(?<zone>[Zz]|[+-][0-9]{2}(?::?[0-9]{2})?)",
            "ZZZ" => r"(?<zone>[A-Za-z][A-Za-z0-9_/+.-]+)",
            _ => return Err(unsupported()),
        });
    }
    pattern.push('$');
    compiled_regex_for("PARSE_DATETIME", &pattern)
}

fn local_timestamp(fields: &regex::Captures<'_>, iso: bool) -> Option<NaiveDateTime> {
    let days = calendar::parse_date(&fields["date"], iso)?;
    let date = chrono::DateTime::from_timestamp(i64::from(days) * 86_400, 0)?.date_naive();
    let part = |key: &str| {
        fields
            .name(key)
            .map_or(Some(0), |m| m.as_str().parse::<u32>().ok())
    };
    let local = date.and_hms_opt(part("h")?, part("m")?, part("s")?)?;
    let Some(frac) = fields.name("frac").filter(|s| !s.is_empty()) else {
        return Some(local);
    };
    // ISO fractions apply to the least significant time component present.
    let seconds = if fields.name("s").is_some() {
        1
    } else if fields.name("m").is_some() {
        60
    } else {
        3600
    };
    let nanos = frac.as_str().parse::<i64>().ok()? * 10i64.pow(9 - frac.len() as u32) * seconds;
    local.checked_add_signed(ChronoDuration::nanoseconds(nanos))
}

fn zone_matches(input: &str, zone: Option<Tz>, offset: i64) -> bool {
    let expanded;
    let normalized = if matches!(input.as_bytes()[0], b'+' | b'-') && input.len() == 3 {
        expanded = format!("{input}:00");
        &expanded
    } else if matches!(input.as_bytes()[0], b'+' | b'-') && input.len() == 5 {
        expanded = format!("{}:{}", &input[..3], &input[3..]);
        &expanded
    } else if input == "GMT" {
        "UTC"
    } else {
        input
    };
    timezone_identity(normalized).is_ok_and(|(_, region, shift)| region == zone && shift == offset)
}

pub(super) fn parse_iso(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    let (target, iso_pattern, nanos) = if let Some(zone) = name.strip_prefix("__KAVEON_ISO_MS_") {
        (zone, Some(ISO_MS), false)
    } else if let Some(zone) = name.strip_prefix("__KAVEON_ISO_NS_") {
        (zone, Some(ISO_NS), true)
    } else if let Some(zone) = name.strip_prefix("__KAVEON_PARSE_DT_") {
        (zone, None, false)
    } else {
        return Err(KaveonError::InvalidFunctionArgument(format!(
            "Unknown timestamp parser {name}"
        )));
    };
    check_arity(name, args, if iso_pattern.is_some() { 1 } else { 2 })?;
    let (_, zone, offset) = timezone_identity(target)?;
    let mut pattern = iso_pattern
        .map(|p| compiled_regex_for(name, p))
        .transpose()?;
    let mut format = None;
    let mut output = Vec::with_capacity(rows);
    let overflow = || KaveonError::InvalidFunctionArgument("Timestamp out of range".into());
    for row in 0..rows {
        if args
            .iter()
            .any(|arg| arg.is_null(row) || arg.data_type() == &DataType::Null)
        {
            output.push(None);
            continue;
        }
        if iso_pattern.is_none() {
            let current = text_value(&args[1], row)?.ok_or_else(overflow)?;
            if format.is_none() {
                pattern = Some(joda_pattern(current)?);
                format = Some(current);
            } else if format != Some(current) {
                return Err(KaveonError::InvalidFunctionArgument(
                    "PARSE_DATETIME requires a constant pattern".into(),
                ));
            }
        }
        let input = text_value(&args[0], row)?.ok_or_else(overflow)?;
        let invalid =
            || KaveonError::InvalidFunctionArgument(format!("Invalid timestamp: {input:?}"));
        let fields = pattern
            .as_ref()
            .and_then(|p| p.captures(input))
            .ok_or_else(invalid)?;
        if let Some(explicit) = fields.name("zone")
            && !zone_matches(explicit.as_str(), zone, offset)
        {
            return Err(KaveonError::InvalidFunctionArgument(format!(
                "Timestamp zone '{}' does not match column zone '{target}'",
                explicit.as_str()
            )));
        }
        let local = local_timestamp(&fields, iso_pattern.is_some()).ok_or_else(invalid)?;
        let micros = if let Some(region) = zone {
            // Joda rejects gaps. java.time (nanoseconds) shifts forward.
            if !nanos && matches!(region.from_local_datetime(&local), LocalResult::None) {
                return Err(invalid());
            }
            resolve_local_time(&region, local)?
        } else {
            local
                .and_utc()
                .timestamp_micros()
                .checked_sub(offset)
                .ok_or_else(overflow)?
        };
        let value = if nanos {
            let tail = local.and_utc().timestamp_subsec_nanos() % 1000;
            i64::try_from(i128::from(micros) * 1000 + i128::from(tail)).map_err(|_| overflow())?
        } else {
            micros.div_euclid(1000)
        };
        output.push(Some(value));
    }
    if nanos {
        Ok(Arc::new(
            TimestampNanosecondArray::from(output).with_timezone(target),
        ))
    } else {
        Ok(Arc::new(
            TimestampMillisecondArray::from(output).with_timezone(target),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: Vec<Option<&str>>) -> ArrayRef {
        Arc::new(StringArray::from(items))
    }

    #[test]
    fn iso_precision_and_zone_metadata() {
        let values = strings(vec![Some("1970-01-01T05:30:00.123956789+05:30"), None]);
        let result = parse_iso("__KAVEON_ISO_MS_+05:30", &[values], 2).unwrap();
        let expected =
            TimestampMillisecondArray::from(vec![Some(123), None]).with_timezone("+05:30");
        assert_eq!(result.as_primitive::<TimestampMillisecondType>(), &expected);
        let values = strings(vec![
            Some("1969-12-31T23:59:59.999999999Z"),
            Some("1970-01-01T00:00:00.123456789"),
        ]);
        let result = parse_iso("__KAVEON_ISO_NS_UTC", &[values], 2).unwrap();
        assert_eq!(
            result
                .as_primitive::<TimestampNanosecondType>()
                .values()
                .as_ref(),
            &[-1, 123456789]
        );
    }

    #[test]
    fn joda_patterns_resolve_regions_and_offsets() {
        for (zone, input, format) in [
            (
                "America/Los_Angeles",
                "1969-12-31 16:00:00 America/Los_Angeles",
                "yyyy-MM-dd HH:mm:ss ZZZ",
            ),
            (
                "+05:30",
                "1970-01-01T05:30:00.000+0530",
                "yyyy-MM-dd'T'HH:mm:ss.SSSZ",
            ),
            ("-08:00", "1969-12-31 16:00", "yyyy-MM-dd HH:mm"),
        ] {
            let args = [strings(vec![Some(input)]), strings(vec![Some(format)])];
            let result = parse_iso(&format!("__KAVEON_PARSE_DT_{zone}"), &args, 1).unwrap();
            assert_eq!(
                result.as_primitive::<TimestampMillisecondType>().value(0),
                0
            );
        }
    }

    #[test]
    fn iso_rejects_invalid_dates_and_incompatible_offsets() {
        let mixed = strings(vec![
            Some("1970-01-01T00:00Z"),
            Some("1970-01-01T01:00+01:00"),
        ]);
        assert!(parse_iso("__KAVEON_ISO_MS_UTC", &[mixed], 2).is_err());
        let invalid = strings(vec![Some("2023-02-29T12:00Z")]);
        assert!(parse_iso("__KAVEON_ISO_NS_UTC", &[invalid], 1).is_err());
        assert!(joda_pattern("yyyy-MM-dd HH:mm:ss z").is_err());
    }

    #[test]
    fn iso_gap_resolution_depends_on_precision() {
        let gap = strings(vec![Some("2024-03-10T02:30:00")]);
        assert!(
            parse_iso(
                "__KAVEON_ISO_MS_America/New_York",
                std::slice::from_ref(&gap),
                1
            )
            .is_err()
        );
        let shifted = parse_iso("__KAVEON_ISO_NS_America/New_York", &[gap], 1).unwrap();
        let instant = strings(vec![Some("2024-03-10T07:30:00Z")]);
        let utc = parse_iso("__KAVEON_ISO_NS_UTC", &[instant], 1).unwrap();
        assert_eq!(
            shifted.as_primitive::<TimestampNanosecondType>().value(0),
            utc.as_primitive::<TimestampNanosecondType>().value(0)
        );
    }
}
