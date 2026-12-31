use super::*;
use arrow::array::{ListBuilder, StringBuilder};
use arrow::datatypes::{Field, Schema};

// Advance one Unicode scalar after an empty match. A nonempty match can
// be followed by a distinct empty match at the same end offset.
fn visit(
    input: &str,
    pattern: &str,
    mut f: impl FnMut(regex::Captures<'_>) -> Result<()>,
) -> Result<()> {
    let re =
        compiled_regex(pattern).map_err(|e| KaveonError::InvalidFunctionArgument(e.to_string()))?;
    let mut offset = 0;
    while let Some(caps) = re.captures_at(input, offset) {
        let hit = caps.get(0).unwrap();
        f(caps)?;
        offset = hit.end();
        if hit.is_empty() {
            let Some(next) = input[offset..].chars().next() else {
                break;
            };
            offset += next.len_utf8();
        }
    }
    Ok(())
}

pub(super) fn evaluate_replace(
    source: &Expr,
    pattern: &Expr,
    params: &[Expr],
    batch: &RecordBatch,
) -> Result<ArrayRef> {
    let [Expr::Literal(ScalarValue::Utf8(param)), body] = params else {
        return Err(KaveonError::InvalidParameterUsage(
            "regexp_replace lambda requires one parameter".into(),
        ));
    };
    let sources = decode_dictionary(&evaluate(source, batch)?)?;
    let patterns = decode_dictionary(&evaluate(pattern, batch)?)?;
    let schema = batch.schema();
    let mut refs = Vec::new();
    column_references(body, &mut refs);
    let mut outer: Vec<_> = refs
        .iter()
        .filter(|r| !r.eq_ignore_ascii_case(param))
        .filter_map(|r| resolve_column_index(&schema, r).ok())
        .collect();
    outer.sort_unstable();
    outer.dedup();
    let inputs =
        |row| -> Result<_> { Ok(text_value(&sources, row)?.zip(text_value(&patterns, row)?)) };
    // Charge repeated captures and correlated values before materializing them.
    let mut bytes = 0u64;
    let mut count = 0usize;
    let mut output_bytes = 0u64;
    for row in 0..batch.num_rows() {
        let Some((s, p)) = inputs(row)? else { continue };
        output_bytes = output_bytes.saturating_add(s.len() as u64);
        let mut per_match = 48u64;
        for &i in &outer {
            let value = batch.column(i).slice(row, 1);
            per_match = per_match.saturating_add(
                value
                    .to_data()
                    .get_slice_memory_size()
                    .unwrap_or_else(|_| value.get_buffer_memory_size()) as u64,
            );
        }
        visit(s, p, |caps| {
            count += 1;
            bytes = bytes.saturating_add(per_match);
            for group in caps.iter().skip(1) {
                bytes = bytes.saturating_add(8 + group.map_or(0, |m| m.len() as u64));
            }
            if bytes > 64 * 1024 * 1024 {
                return reserve_expansion("regexp captures", bytes, count);
            }
            Ok(())
        })?;
    }
    reserve_expansion("regexp captures", bytes, count)?;
    let mut spans = Vec::with_capacity(count);
    let mut groups = ListBuilder::new(StringBuilder::new());
    for row in 0..batch.num_rows() {
        let Some((s, p)) = inputs(row)? else { continue };
        visit(s, p, |caps| {
            let hit = caps.get(0).unwrap();
            spans.push((row, hit.start(), hit.end()));
            for group in caps.iter().skip(1) {
                groups.values().append_option(group.map(|m| m.as_str()));
            }
            groups.append(true);
            Ok(())
        })?;
    }
    let list = groups.finish();
    let mut fields = vec![Field::new(param, list.data_type().clone(), false)];
    let mut columns: Vec<ArrayRef> = vec![Arc::new(list)];
    if !outer.is_empty() {
        let indices = UInt64Array::from_iter_values(spans.iter().map(|v| v.0 as u64));
        for i in outer {
            fields.push(schema.field(i).clone());
            columns.push(compute::take(batch.column(i), &indices, None)?);
        }
    }
    let matches = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)?;
    let mapped = decode_dictionary(&evaluate(body, &matches)?)?;
    if !matches!(
        mapped.data_type(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        return Err(KaveonError::FunctionNotFound(
            "regexp_replace lambda must return varchar".into(),
        ));
    }
    for i in 0..count {
        if let Some(v) = text_value(&mapped, i)? {
            output_bytes = output_bytes.saturating_add(v.len() as u64);
        }
    }
    reserve_expansion("regexp replacement", output_bytes, batch.num_rows())?;
    let mut out = StringBuilder::new();
    let mut i = 0;
    for row in 0..batch.num_rows() {
        let Some((s, _)) = inputs(row)? else {
            out.append_null();
            continue;
        };
        let mut result = String::new();
        let mut valid = true;
        let mut last = 0;
        while i < count && spans[i].0 == row {
            let (_, start, end) = spans[i];
            result.push_str(&s[last..start]);
            if let Some(v) = text_value(&mapped, i)? {
                result.push_str(v);
            } else {
                valid = false;
            }
            last = end;
            i += 1;
        }
        result.push_str(&s[last..]);
        out.append_option(valid.then_some(result));
    }
    Ok(Arc::new(out.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_matches_follow_character_boundaries() -> Result<()> {
        let mut offsets = Vec::new();
        visit("é🙂", "é?", |c| {
            offsets.push(c.get(0).unwrap().range());
            Ok(())
        })?;
        assert_eq!(offsets, [0..2, 2..2, 6..6]);
        Ok(())
    }

    #[test]
    fn replacements_use_outer_rows_and_literal_dollars() -> Result<()> {
        let batch = RecordBatch::try_from_iter([
            (
                "s",
                Arc::new(StringArray::from(vec![Some("aa"), Some("ab"), None])) as ArrayRef,
            ),
            (
                "prefix",
                Arc::new(StringArray::from(vec!["$1", "x", "y"])) as ArrayRef,
            ),
        ])?;
        let out = evaluate_replace(
            &Expr::Column("s".into()),
            &Expr::Literal(ScalarValue::Utf8("a".into())),
            &[
                Expr::Literal(ScalarValue::Utf8("g".into())),
                Expr::Column("prefix".into()),
            ],
            &batch,
        )?;
        assert_eq!(text_value(&out, 0)?, Some("$1$1"));
        assert_eq!(text_value(&out, 1)?, Some("xb"));
        assert_eq!(text_value(&out, 2)?, None);
        Ok(())
    }
}
