use super::{check_arity, text_value, url_decode_value};
use arrow::array::{ArrayRef, Int64Builder, StringBuilder};
use arrow::datatypes::DataType;
use kaveon_core::Result;
use std::sync::Arc;

// Preserve raw slices until after splitting. Web URL normalization would
// change case, dot segments, explicit default ports and absent paths.
#[derive(Default)]
struct Parts<'a> {
    scheme: &'a str,
    host: &'a str,
    port: Option<i64>,
    path: &'a str,
    query: &'a str,
    fragment: &'a str,
}

fn authority(raw: &str) -> Option<(&str, Option<i64>)> {
    let address = raw.split_once('@').map_or(raw, |(_, host)| host);
    if let Some(ip) = address.strip_prefix('[') {
        let (v6, rest) = ip.split_once(']')?;
        v6.parse::<std::net::Ipv6Addr>().ok()?;
        let port = if rest.is_empty() {
            ""
        } else {
            rest.strip_prefix(':')?
        };
        return Some((&address[..v6.len() + 2], parse_port(port)?));
    }
    if address.contains(['[', ']']) {
        return None;
    }
    let (host, port) = address.split_once(':').unwrap_or((address, ""));
    let valid = !host.is_empty()
        && host
            .strip_suffix('.')
            .unwrap_or(host)
            .split('.')
            .all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
    if let (true, Some(port)) = (valid, parse_port(port)) {
        Some((host, port))
    } else {
        Some(("", None))
    }
}

fn parse_port(port: &str) -> Option<Option<i64>> {
    if port.is_empty() {
        return Some(None);
    }
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port.parse::<i32>().ok().map(|v| Some(i64::from(v)))
}

fn parse(raw: &str) -> Option<Parts<'_>> {
    if raw.chars().any(|ch| {
        ch.is_whitespace() || ch.is_control() || "<>\"{}|\\^".contains(ch) || ch == char::from(96)
    }) {
        return None;
    }
    for (i, _) in raw.match_indices('%') {
        if !raw
            .as_bytes()
            .get(i + 1..i + 3)?
            .iter()
            .all(u8::is_ascii_hexdigit)
        {
            return None;
        }
    }
    let (mut rest, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    if fragment.contains('#') {
        return None;
    }
    let mut parts = Parts {
        fragment,
        ..Default::default()
    };
    if let Some((scheme, tail)) = rest
        .split_once(':')
        .filter(|(s, _)| !s.contains(['/', '?']))
    {
        if tail.is_empty()
            || !scheme.as_bytes().first()?.is_ascii_alphabetic()
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        {
            return None;
        }
        parts.scheme = scheme;
        if !tail.starts_with('/') {
            return Some(parts);
        }
        rest = tail;
    }
    let (mut path, query) = rest.split_once('?').unwrap_or((rest, ""));
    if let Some(after) = path.strip_prefix("//") {
        if after.is_empty() && query.is_empty() && fragment.is_empty() {
            return None;
        }
        let (server, suffix) = after.split_at(after.find('/').unwrap_or(after.len()));
        (parts.host, parts.port) = authority(server)?;
        path = suffix;
    }
    if path.contains(['[', ']']) {
        return None;
    }
    parts.path = path;
    parts.query = query;
    Some(parts)
}

pub(super) fn extract(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    let parameter = name == "URL_EXTRACT_PARAMETER";
    check_arity(name, args, if parameter { 2 } else { 1 })?;
    let parts_at = |row: usize| -> Result<Option<Parts<'_>>> {
        if args
            .iter()
            .any(|a| a.data_type() == &DataType::Null || a.is_null(row))
        {
            return Ok(None);
        }
        Ok(text_value(&args[0], row)?.and_then(parse))
    };
    if name == "URL_EXTRACT_PORT" {
        let mut ports = Int64Builder::with_capacity(rows);
        for i in 0..rows {
            ports.append_option(parts_at(i)?.and_then(|p| p.port));
        }
        return Ok(Arc::new(ports.finish()));
    }
    let mut result = StringBuilder::new();
    for i in 0..rows {
        let Some(p) = parts_at(i)? else {
            result.append_null();
            continue;
        };
        let raw = match name {
            "URL_EXTRACT_PROTOCOL" => p.scheme,
            "URL_EXTRACT_HOST" => p.host,
            "URL_EXTRACT_PATH" => p.path,
            "URL_EXTRACT_QUERY" => p.query,
            "URL_EXTRACT_FRAGMENT" => p.fragment,
            "URL_EXTRACT_PARAMETER" => {
                let key = text_value(&args[1], i)?;
                let found = p
                    .query
                    .split('&')
                    .filter(|s| !s.is_empty())
                    .find_map(|pair| {
                        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                        (Some(k) == key).then_some(v)
                    });
                result.append_option(found.map(url_decode_value).transpose()?);
                continue;
            }
            _ => unreachable!(),
        };
        if raw.contains('%') {
            result.append_value(url_decode_value(&raw.replace('+', "%2B"))?);
        } else {
            result.append_value(raw);
        }
    }
    Ok(Arc::new(result.finish()))
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn extraction_does_not_normalize_urls() {
        let parts = parse("HTTP://user@Example.org:80/a/../b?q=x%26y#end").unwrap();
        assert_eq!(parts.scheme, "HTTP");
        assert_eq!(parts.host, "Example.org");
        assert_eq!(parts.port, Some(80));
        assert_eq!(parts.path, "/a/../b");
        assert_eq!(parts.query, "q=x%26y");
        assert_eq!(parts.fragment, "end");
        assert_eq!(parse("//[::1]:81/").unwrap().host, "[::1]");
        assert_eq!(parse("relative/path").unwrap().host, "");
    }

    #[test]
    fn malformed_references_are_null() {
        for raw in ["http://[broken", "a b", "?x=%", "?x=%az", "path#one#two"] {
            assert!(parse(raw).is_none(), "{raw}");
        }
    }
}
