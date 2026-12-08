use crate::{Result, ScalarValue, StoragePredicate};
use arrow::record_batch::RecordBatch;

pub trait BatchSource {
    fn schema(&self) -> &arrow::datatypes::SchemaRef;

    /// Return the next batch in a pull-based stream.
    ///
    /// Sources may keep the returned batch's memory reservation until the
    /// next call to `next_batch`. Callers must therefore consume and drop a
    /// batch before requesting another one. A caller that retains batches
    /// across calls (for example, collecting a complete result) must account
    /// for that retained memory independently before advancing the source.
    fn next_batch(&mut self) -> Result<Option<RecordBatch>>;

    /// Give a source an exact build-side key filter before it starts reading.
    /// Storage implementations may use this to prune files or row groups;
    /// the default keeps non-storage sources correct by declining the push.
    fn apply_runtime_filter(&mut self, _column: &str, _values: &[ScalarValue]) -> Result<bool> {
        Ok(false)
    }

    /// Apply a safe conjunction of exact single-column `IN` predicates. A
    /// source may accept every child and prune before decoding; unsupported
    /// predicate shapes decline so the executor keeps its exact row filter.
    fn apply_runtime_predicate(&mut self, predicate: &StoragePredicate) -> Result<bool> {
        match predicate {
            StoragePredicate::In { column, values } => self.apply_runtime_filter(column, values),
            StoragePredicate::And(children) if !children.is_empty() => {
                let mut accepted = true;
                for child in children {
                    accepted &= self.apply_runtime_predicate(child)?;
                }
                Ok(accepted)
            }
            StoragePredicate::Or(children) if !children.is_empty() => {
                let mut column = None;
                let mut values = Vec::new();
                for child in children {
                    let StoragePredicate::In {
                        column: child_column,
                        values: child_values,
                    } = child
                    else {
                        return Ok(false);
                    };
                    if column.is_some_and(|current| current != child_column) {
                        return Ok(false);
                    }
                    column = Some(child_column.as_str());
                    for value in child_values {
                        if !values.contains(value) {
                            values.push(value.clone());
                        }
                    }
                }
                self.apply_runtime_filter(column.expect("non-empty OR"), &values)
            }
            _ => Ok(false),
        }
    }
}

pub trait BatchOperator {
    fn schema(&self) -> &arrow::datatypes::SchemaRef;

    /// Return the next batch in a pull-based operator stream.
    ///
    /// Operators may retain an input or output batch's memory reservation
    /// until the next call. Callers must consume and drop the returned batch
    /// before advancing the operator. Batches intentionally retained across
    /// calls must be charged by the retaining operator or result collector.
    fn next_batch(&mut self) -> Result<Option<RecordBatch>>;

    /// Forward an exact build-side filter to a not-yet-started scan when the
    /// operator owns one. Operators that cannot push it keep the existing
    /// batch-level runtime-filter path.
    fn apply_runtime_filter(&mut self, _column: &str, _values: &[ScalarValue]) -> Result<bool> {
        Ok(false)
    }

    fn apply_runtime_predicate(&mut self, predicate: &StoragePredicate) -> Result<bool> {
        match predicate {
            StoragePredicate::In { column, values } => self.apply_runtime_filter(column, values),
            StoragePredicate::And(children) if !children.is_empty() => {
                let mut accepted = true;
                for child in children {
                    accepted &= self.apply_runtime_predicate(child)?;
                }
                Ok(accepted)
            }
            StoragePredicate::Or(children) if !children.is_empty() => {
                let mut column = None;
                let mut values = Vec::new();
                for child in children {
                    let StoragePredicate::In {
                        column: child_column,
                        values: child_values,
                    } = child
                    else {
                        return Ok(false);
                    };
                    if column.is_some_and(|current| current != child_column) {
                        return Ok(false);
                    }
                    column = Some(child_column.as_str());
                    for value in child_values {
                        if !values.contains(value) {
                            values.push(value.clone());
                        }
                    }
                }
                self.apply_runtime_filter(column.expect("non-empty OR"), &values)
            }
            _ => Ok(false),
        }
    }
}

pub fn collect_batches(source: &mut dyn BatchOperator) -> Result<Vec<RecordBatch>> {
    let mut out = Vec::new();
    while let Some(batch) = source.next_batch()? {
        out.push(batch);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingSource {
        accepted: usize,
    }

    impl BatchSource for RecordingSource {
        fn schema(&self) -> &arrow::datatypes::SchemaRef {
            unreachable!("schema is not used by this contract test")
        }

        fn next_batch(&mut self) -> Result<Option<arrow::record_batch::RecordBatch>> {
            Ok(None)
        }

        fn apply_runtime_filter(&mut self, _column: &str, _values: &[ScalarValue]) -> Result<bool> {
            self.accepted += 1;
            Ok(true)
        }
    }

    #[test]
    fn applies_every_child_of_an_and_runtime_predicate() {
        let mut source = RecordingSource { accepted: 0 };
        let predicate = StoragePredicate::And(vec![
            StoragePredicate::In {
                column: "a".into(),
                values: vec![ScalarValue::Int64(1)],
            },
            StoragePredicate::In {
                column: "b".into(),
                values: vec![ScalarValue::Utf8("x".into())],
            },
        ]);
        assert!(source.apply_runtime_predicate(&predicate).unwrap());
        assert_eq!(source.accepted, 2);
    }

    #[test]
    fn folds_same_column_or_runtime_predicates_into_one_filter() {
        let mut source = RecordingSource { accepted: 0 };
        let predicate = StoragePredicate::Or(vec![
            StoragePredicate::In {
                column: "a".into(),
                values: vec![ScalarValue::Int64(1), ScalarValue::Int64(2)],
            },
            StoragePredicate::In {
                column: "a".into(),
                values: vec![ScalarValue::Int64(2), ScalarValue::Int64(3)],
            },
        ]);
        assert!(source.apply_runtime_predicate(&predicate).unwrap());
        assert_eq!(source.accepted, 1);
    }

    #[test]
    fn declines_cross_column_or_runtime_predicates() {
        let mut source = RecordingSource { accepted: 0 };
        let predicate = StoragePredicate::Or(vec![
            StoragePredicate::In {
                column: "a".into(),
                values: vec![ScalarValue::Int64(1)],
            },
            StoragePredicate::In {
                column: "b".into(),
                values: vec![ScalarValue::Int64(2)],
            },
        ]);
        assert!(!source.apply_runtime_predicate(&predicate).unwrap());
        assert_eq!(source.accepted, 0);
    }
}
