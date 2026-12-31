use std::sync::Arc;
use std::time::Duration;

use arrow::array::{
    Array, ArrayRef, AsArray, DictionaryArray, Float64Array, Int32Array, Int64Array, StringArray,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::datatypes::{Int32Type, Int64Type};
use arrow::record_batch::RecordBatch;
use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use kaveon_core::{BatchOperator, BinaryOp, Expr, QueryMemoryPool, Result, ScalarValue};
use kaveon_exec::aggregate::{AggExpr, AggFunc, AggregateState, HashAggregate};
use kaveon_exec::columnar_aggregate::ColumnarGroups;
use kaveon_exec::filter::FilterOperator;
use kaveon_exec::partitioned::PartitionedHashAggregate;
use kaveon_exec::project::ProjectOperator;
use kaveon_exec::spill::SpillManager;

const DEFAULT_ROW_COUNT: usize = 1_000_000;
const BATCH_SIZE: usize = 8_192;
const LOW_CARDINALITY: usize = 16;
const MEDIUM_CARDINALITY: usize = 1_024;
const HIGH_CARDINALITY: usize = 65_536;
const SAMPLE_SIZE: usize = 20;
const MEASUREMENT_SECONDS: u64 = 5;

#[derive(Clone)]
struct MemorySource {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
    next: usize,
}

impl MemorySource {
    fn new(batches: Vec<RecordBatch>) -> Self {
        let schema = batches
            .first()
            .expect("benchmark data must not be empty")
            .schema();
        Self {
            schema,
            batches,
            next: 0,
        }
    }
}

impl BatchOperator for MemorySource {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        let batch = self.batches.get(self.next).cloned();
        self.next += usize::from(batch.is_some());
        Ok(batch)
    }
}

fn benchmark_row_count() -> usize {
    std::env::var("KAVEON_BENCH_ROWS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_ROW_COUNT)
}

fn make_batches(row_count: usize, cardinality: usize) -> Vec<RecordBatch> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("row_id", DataType::Int64, false),
        Field::new("group_id", DataType::Int64, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("revenue", DataType::Float64, false),
        Field::new("quantity", DataType::Int64, false),
    ]));

    (0..row_count)
        .step_by(BATCH_SIZE)
        .map(|start| {
            let end = (start + BATCH_SIZE).min(row_count);
            let rows = start..end;
            let row_ids = rows.clone().map(|row| row as i64).collect::<Vec<_>>();
            let group_ids = rows
                .clone()
                .map(|row| (row % cardinality) as i64)
                .collect::<Vec<_>>();
            let regions = rows
                .clone()
                .map(|row| format!("region_{:02}", row % LOW_CARDINALITY))
                .collect::<Vec<_>>();
            let revenue = rows
                .clone()
                .map(|row| ((row * 37) % 100_000) as f64 / 100.0)
                .collect::<Vec<_>>();
            let quantity = rows
                .map(|row| ((row * 17) % 100) as i64 + 1)
                .collect::<Vec<_>>();
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(row_ids)) as ArrayRef,
                    Arc::new(Int64Array::from(group_ids)) as ArrayRef,
                    Arc::new(StringArray::from(regions)) as ArrayRef,
                    Arc::new(Float64Array::from(revenue)) as ArrayRef,
                    Arc::new(Int64Array::from(quantity)) as ArrayRef,
                ],
            )
            .expect("benchmark batch must be valid")
        })
        .collect()
}

fn consume(operator: &mut dyn BatchOperator) -> usize {
    let mut rows = 0;
    while let Some(batch) = operator
        .next_batch()
        .expect("benchmark operator must execute")
    {
        rows += batch.num_rows();
        black_box(batch);
    }
    rows
}

fn aggregate_operator(source: MemorySource) -> HashAggregate {
    HashAggregate::new(
        Box::new(source),
        vec!["group_id".to_owned()],
        vec![
            AggExpr::new(AggFunc::Count, "*"),
            AggExpr::new(AggFunc::Sum, "revenue"),
            AggExpr::new(AggFunc::Avg, "quantity"),
            AggExpr::new(AggFunc::Min, "revenue"),
            AggExpr::new(AggFunc::Max, "revenue"),
        ],
    )
    .expect("benchmark aggregate must initialize")
}

fn benchmark_hash_aggregate(c: &mut Criterion) {
    let row_count = benchmark_row_count();
    let mut group = c.benchmark_group("hash_aggregate");
    group.throughput(Throughput::Elements(row_count as u64));
    group.sample_size(SAMPLE_SIZE);
    group.measurement_time(Duration::from_secs(MEASUREMENT_SECONDS));
    for cardinality in [LOW_CARDINALITY, MEDIUM_CARDINALITY, HIGH_CARDINALITY] {
        let source = MemorySource::new(make_batches(row_count, cardinality.min(row_count)));
        group.bench_with_input(
            BenchmarkId::new("group_by_count_sum_avg_min_max", cardinality),
            &source,
            |b, source| {
                b.iter(|| {
                    let mut operator = aggregate_operator(source.clone());
                    black_box(consume(&mut operator));
                });
            },
        );
    }
    group.finish();
}

fn benchmark_vector_pipeline(c: &mut Criterion) {
    let row_count = benchmark_row_count();
    let source = MemorySource::new(make_batches(row_count, MEDIUM_CARDINALITY));
    let mut group = c.benchmark_group("vector_pipeline");
    group.throughput(Throughput::Elements(row_count as u64));
    group.sample_size(SAMPLE_SIZE);
    group.measurement_time(Duration::from_secs(MEASUREMENT_SECONDS));

    group.bench_function("filter_selectivity_50_percent", |b| {
        b.iter(|| {
            let predicate = Expr::BinaryOp {
                left: Box::new(Expr::Column("quantity".to_owned())),
                op: BinaryOp::Gt,
                right: Box::new(Expr::Literal(ScalarValue::Int64(50))),
            };
            let mut operator = FilterOperator::new(Box::new(source.clone()), predicate);
            black_box(consume(&mut operator));
        })
    });

    group.bench_function("filter_project_arithmetic", |b| {
        b.iter(|| {
            let predicate = Expr::BinaryOp {
                left: Box::new(Expr::Column("quantity".to_owned())),
                op: BinaryOp::Gt,
                right: Box::new(Expr::Literal(ScalarValue::Int64(50))),
            };
            let filtered = FilterOperator::new(Box::new(source.clone()), predicate);
            let arithmetic = Expr::BinaryOp {
                left: Box::new(Expr::Column("revenue".to_owned())),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Float64(1.07))),
            };
            let mut operator = ProjectOperator::new(
                Box::new(filtered),
                vec![Expr::Column("group_id".to_owned()), arithmetic],
            )
            .expect("benchmark projection must initialize");
            black_box(consume(&mut operator));
        })
    });
    group.finish();
}

fn benchmark_exact_distinct(c: &mut Criterion) {
    let row_count = benchmark_row_count();
    let source = MemorySource::new(make_batches(row_count, HIGH_CARDINALITY.max(row_count)));
    let mut group = c.benchmark_group("exact_distinct");
    group.throughput(Throughput::Elements(row_count as u64));
    group.sample_size(SAMPLE_SIZE);
    group.measurement_time(Duration::from_secs(MEASUREMENT_SECONDS));
    group.bench_function("count_distinct_group_id", |b| {
        b.iter(|| {
            let mut operator = HashAggregate::new(
                Box::new(source.clone()),
                vec![],
                vec![AggExpr::new(AggFunc::Count, "group_id").distinct()],
            )
            .expect("distinct aggregate must initialize");
            black_box(consume(&mut operator));
        });
    });
    group.finish();
}

fn benchmark_global_integer_sum(c: &mut Criterion) {
    let row_count = benchmark_row_count();
    let source = MemorySource::new(make_batches(row_count, MEDIUM_CARDINALITY));
    let expected_sum = (0..row_count)
        .map(|row| ((row * 17) % 100) as i64 + 1)
        .sum::<i64>();
    let mut verification = HashAggregate::new(
        Box::new(source.clone()),
        Vec::new(),
        vec![AggExpr::new(AggFunc::Sum, "quantity")],
    )
    .expect("global SUM must initialize");
    let result = verification
        .next_batch()
        .expect("global SUM must execute")
        .expect("global SUM must return one row");
    assert_eq!(
        result.column(0).as_primitive::<Int64Type>().value(0),
        expected_sum
    );

    let mut group = c.benchmark_group("global_integer_sum");
    group.throughput(Throughput::Elements(row_count as u64));
    group.sample_size(SAMPLE_SIZE);
    group.measurement_time(Duration::from_secs(MEASUREMENT_SECONDS));
    group.bench_function("sum_int64", |b| {
        b.iter(|| {
            let mut operator = HashAggregate::new(
                Box::new(source.clone()),
                Vec::new(),
                vec![AggExpr::new(AggFunc::Sum, "quantity")],
            )
            .expect("global SUM must initialize");
            black_box(consume(&mut operator));
        });
    });
    group.finish();
}

fn make_text_sum_batches(row_count: usize, dictionary_encoded: bool) -> Vec<(ArrayRef, ArrayRef)> {
    let dictionary_values: ArrayRef = Arc::new(StringArray::from(
        (0..LOW_CARDINALITY)
            .map(|key| format!("region_{key:02}"))
            .collect::<Vec<_>>(),
    ));

    (0..row_count)
        .step_by(BATCH_SIZE)
        .map(|start| {
            let end = (start + BATCH_SIZE).min(row_count);
            let codes = Int32Array::from_iter_values(
                (start..end).map(|row| (row % LOW_CARDINALITY) as i32),
            );
            let keys: ArrayRef = if dictionary_encoded {
                Arc::new(
                    DictionaryArray::<Int32Type>::try_new(codes, Arc::clone(&dictionary_values))
                        .expect("dictionary keys must be valid"),
                )
            } else {
                Arc::new(StringArray::from_iter_values(
                    (start..end).map(|row| format!("region_{:02}", row % LOW_CARDINALITY)),
                ))
            };
            let sums: ArrayRef = Arc::new(Int64Array::from_iter_values(
                (start..end).map(|row| ((row * 17) % 100) as i64 + 1),
            ));
            (keys, sums)
        })
        .collect()
}

fn benchmark_text_key_sum(c: &mut Criterion) {
    let row_count = benchmark_row_count();
    let mut group = c.benchmark_group("text_key_sum_int64");
    group.throughput(Throughput::Elements(row_count as u64));
    group.sample_size(SAMPLE_SIZE);
    group.measurement_time(Duration::from_secs(MEASUREMENT_SECONDS));

    for (name, dictionary_encoded) in [("utf8", false), ("dictionary_utf8_16_values", true)] {
        let batches = make_text_sum_batches(row_count, dictionary_encoded);
        let key_type = batches[0].0.data_type().clone();
        let mut verification = ColumnarGroups::new(
            std::slice::from_ref(&key_type),
            &[AggregateState::IntegerSum { sum: 0, count: 0 }],
        )
        .expect("text key SUM aggregate must initialize");
        let mut expected = [0i64; LOW_CARDINALITY];
        for (keys, sums) in &batches {
            verification
                .push_batch(&[Arc::clone(keys)], &[Some(sums)], keys.len())
                .expect("text key SUM batch must execute");
        }
        for row in 0..row_count {
            expected[row % LOW_CARDINALITY] += ((row * 17) % 100) as i64 + 1;
        }
        let keys = verification.key_arrays();
        let keys = keys[0]
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("finalized text keys must be UTF-8");
        let outputs = verification
            .output_arrays(&[DataType::Int64])
            .expect("text key SUM output must finalize");
        let sums = outputs[0]
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("finalized sums must be Int64");
        assert_eq!(keys.len(), LOW_CARDINALITY);
        assert_eq!(sums.len(), LOW_CARDINALITY);
        for (group_index, expected_sum) in expected.iter().enumerate() {
            assert_eq!(keys.value(group_index), format!("region_{group_index:02}"));
            assert_eq!(sums.value(group_index), *expected_sum);
        }

        group.bench_function(name, |b| {
            b.iter(|| {
                let mut groups = ColumnarGroups::new(
                    std::slice::from_ref(&key_type),
                    &[AggregateState::IntegerSum { sum: 0, count: 0 }],
                )
                .expect("text key SUM aggregate must initialize");
                let mut new_groups = 0usize;
                for (keys, sums) in &batches {
                    let (created, _) = groups
                        .push_batch(&[Arc::clone(keys)], &[Some(sums)], keys.len())
                        .expect("text key SUM batch must execute");
                    new_groups += created;
                }
                let outputs = groups
                    .output_arrays(&[DataType::Int64])
                    .expect("text key SUM output must finalize");
                black_box((groups.len(), new_groups, outputs));
            });
        });
    }
    group.finish();
}

fn benchmark_partitioned_spill(c: &mut Criterion) {
    let row_count = benchmark_row_count();
    let source = MemorySource::new(make_batches(row_count, HIGH_CARDINALITY.max(row_count)));
    let mut group = c.benchmark_group("partitioned_hash_aggregate");
    group.throughput(Throughput::Elements(row_count as u64));
    group.sample_size(SAMPLE_SIZE);
    group.measurement_time(Duration::from_secs(MEASUREMENT_SECONDS));
    group.bench_function("bounded_spill_with_metrics", |b| {
        b.iter(|| {
            let pool = QueryMemoryPool::new("criterion-partitioned", 64 * 1024 * 1024)
                .expect("benchmark memory pool must initialize");
            let spill = SpillManager::new(
                std::env::temp_dir().join(format!("kaveon-criterion-{}", std::process::id())),
                2 * 1024 * 1024 * 1024,
            )
            .expect("benchmark spill manager must initialize");
            let mut operator = PartitionedHashAggregate::new(
                Box::new(source.clone()),
                vec!["group_id".to_owned()],
                vec![AggExpr::new(AggFunc::Count, "*")],
                pool.operator("partitioned").expect("operator account"),
                spill.clone(),
                16,
            )
            .expect("partitioned aggregate must initialize");
            let rows = consume(&mut operator);
            let metrics = spill.snapshot();
            black_box((
                rows,
                metrics.bytes_written,
                metrics.runs_written,
                metrics.peak_bytes,
            ));
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    benchmark_hash_aggregate,
    benchmark_exact_distinct,
    benchmark_global_integer_sum,
    benchmark_text_key_sum,
    benchmark_vector_pipeline,
    benchmark_partitioned_spill
);
criterion_main!(benches);
