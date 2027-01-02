use kaveon_core::{
    AggregateFunction, AggregateMode, AggregateSpec, BatchOperator, BatchSource, CatalogManager,
    DataFormat, EXECUTABLE_FRAGMENT_VERSION, ExchangeDescriptor, ExchangeId, ExchangeInput,
    ExchangeOutput, ExecutableFragment, Expr, FragmentNode, FragmentNodeId, FragmentOperator,
    JoinSpec, JoinType as FragmentJoinType, KaveonError, ListingDigest, NamedExpr, Partitioning,
    QueryMemoryPool, Result, ScalarValue, ScanAssignment, ScanFile, ScanListing, ScanSpec,
    ScanTable, SortSpec, StageFragment, StageGraph, StageId, StoragePredicate, StorageType,
    TableReference, expression_contains_column,
};
use kaveon_exec::aggregate::{AggExpr, AggFunc};
use kaveon_exec::filter::FilterOperator;
use kaveon_exec::join::JoinType as PhysicalJoinType;
use kaveon_exec::limit::LimitOperator;
use kaveon_exec::offset::OffsetOperator;
use kaveon_exec::project::ProjectOperator;
use kaveon_exec::scan::ScanOperator;
use kaveon_exec::setop::{SetOpMode, SetOpOperator};
use kaveon_exec::sort::SortExpr;
use kaveon_exec::union::UnionOperator;
use kaveon_exec::window::WindowOperator;
use kaveon_optim::rules::{to_exact_storage_predicate, to_storage_predicate};
use kaveon_sql::logical_plan::{AggregateExpr, JoinDistribution, JoinType, LogicalPlan, OrderKey};
const AGGREGATE_FUNCTIONS: &[&str] = kaveon_core::AGGREGATE_FUNCTION_NAMES;
use kaveon_storage::{
    AdlsParquetReader, DeltaTableReader, DirectoryListing, ObjectDeltaReader,
    ObjectDirectoryReader, ObjectParquetReader, ParquetReader, ScanMetrics, ScanPartition,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

/// What planning pinned for one query, keyed by resolved source URI: the
/// Delta version each scan reads, and the listing each directory Parquet
/// table was analyzed at. A scan of a pinned source reads exactly what the
/// statistics that shaped the plan were taken from, whatever lands in the
/// table meanwhile. The Delta version and the directory listing both
/// travel to the workers in the fragment: the pinned listing, pruned and
/// skipped, is what the fragment builder assigns to the scan partitions
/// and serialises (`ScanSpec::listing`), so every task reads the files
/// the coordinator read.
#[derive(Clone, Debug, Default)]
pub struct SourcePins {
    /// The source identity observed during planning. This covers every
    /// format, including single-file and directory Parquet sources, so
    /// result-cache entries cannot survive a replacement outside Delta.
    pub source_versions: BTreeMap<String, String>,
    pub delta_versions: BTreeMap<String, u64>,
    /// Exact row-group totals from table statistics matching the source
    /// identity pinned for this query, keyed by its qualified scan name.
    /// These guide task fan-out only; absence means use the worker count.
    /// Exact scan work units in the source-version snapshot: row groups when
    /// footers were inspected, otherwise active files from the table format.
    pub scan_work_units: BTreeMap<String, u64>,
    /// Exact per-column distinct counts from table statistics that match the
    /// pinned source version. These are optimizer inputs only; missing or
    /// stale counts are never inferred as zero.
    pub scan_distinct_counts: BTreeMap<String, BTreeMap<String, u64>>,
    /// Exact stored bytes for each pinned source, when the format exposes
    /// them. Planning uses this only for bounded local-vs-distributed choice;
    /// an absent byte count must never be treated as an empty source.
    pub scan_bytes: BTreeMap<String, u64>,
    /// Files proven empty by current table statistics for this pinned scan.
    /// A filtered scan that prunes files stays at the worker floor; a
    /// predicate that prunes nothing must not be mistaken for a small scan.
    pub scan_files_skipped: BTreeMap<String, u64>,
    pub parquet_directories: BTreeMap<String, Arc<DirectoryListing>>,
    /// The whole directory each pinned listing was taken from — its
    /// digest and file count before pruning and skipping — for a task
    /// that must list the location itself to check it against. Absent
    /// when the pinned listing is the whole directory.
    pub parquet_directory_sources: BTreeMap<String, ListingDigest>,
    /// Files of a pinned directory listing the table's statistics proved
    /// empty of matches, already left out of the listing: reported on the
    /// coordinator-local scan as skipped (considered, never opened).
    pub files_skipped: BTreeMap<String, u64>,
}

/// Default of `KAVEON_FRAGMENT_LISTING_MAX_FILES`.
pub const DEFAULT_FRAGMENT_LISTING_MAX_FILES: usize = 10_000;

/// What shapes the executable fragments beyond the plan.
#[derive(Clone, Debug)]
pub struct FragmentBuildOptions {
    /// A directory listing of more files than this travels to the tasks
    /// as its digest alone: each task lists the location itself and holds
    /// its listing to the digest (`KAVEON_FRAGMENT_LISTING_MAX_FILES`,
    /// default 10,000).
    pub listing_max_files: usize,
}

impl FragmentBuildOptions {
    pub fn from_environment() -> Self {
        Self {
            listing_max_files: std::env::var("KAVEON_FRAGMENT_LISTING_MAX_FILES")
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_FRAGMENT_LISTING_MAX_FILES),
        }
    }
}

impl Default for FragmentBuildOptions {
    fn default() -> Self {
        Self::from_environment()
    }
}

const GROUPED_AGGREGATE_STATE_KEY_COLUMN: &str = "group_keys";

pub struct PlannedQuery {
    pub operator: Box<dyn BatchOperator>,
    pub scan_metrics: Vec<kaveon_storage::ScanMetrics>,
}

/// The SQL-visible result names for a root projection. Intermediate
/// projections retain their bound relation qualifiers so operators above
/// them can still resolve expressions such as `ORDER BY t.key`; the final
/// query result follows Trino's contract and exposes the column name without
/// that qualifier.
struct OutputSchemaOperator {
    source: Box<dyn BatchOperator>,
    schema: arrow::datatypes::SchemaRef,
}

impl BatchOperator for OutputSchemaOperator {
    fn schema(&self) -> &arrow::datatypes::SchemaRef {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<arrow::record_batch::RecordBatch>> {
        let Some(batch) = self.source.next_batch()? else {
            return Ok(None);
        };
        Ok(Some(arrow::record_batch::RecordBatch::try_new(
            Arc::clone(&self.schema),
            batch.columns().to_vec(),
        )?))
    }

    fn apply_runtime_filter(&mut self, column: &str, values: &[ScalarValue]) -> Result<bool> {
        self.source.apply_runtime_filter(column, values)
    }

    fn apply_runtime_predicate(
        &mut self,
        predicate: &kaveon_core::StoragePredicate,
    ) -> Result<bool> {
        self.source.apply_runtime_predicate(predicate)
    }
}

fn root_projection(plan: &LogicalPlan) -> Option<&[Expr]> {
    match plan {
        LogicalPlan::Project { columns, .. } => Some(columns),
        LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Distinct { input } => root_projection(input),
        _ => None,
    }
}

fn normalize_root_projection_output_names(
    plan: &LogicalPlan,
    operator: Box<dyn BatchOperator>,
) -> Result<Box<dyn BatchOperator>> {
    let Some(expressions) = root_projection(plan) else {
        return Ok(operator);
    };
    let source_schema = operator.schema();
    if source_schema.fields().len() != expressions.len() {
        return Ok(operator);
    }

    let fields = source_schema
        .fields()
        .iter()
        .zip(expressions)
        .map(|(field, expression)| {
            let name = match expression {
                Expr::Alias { name, .. } => name.as_str(),
                Expr::Column(name) => name.rsplit('.').next().unwrap_or(name),
                _ => field.name().as_str(),
            };
            if field.name() == name {
                Arc::clone(field)
            } else {
                Arc::new(field.as_ref().clone().with_name(name))
            }
        })
        .collect::<Vec<_>>();
    if fields
        .iter()
        .zip(source_schema.fields())
        .all(|(field, source)| field.name() == source.name())
    {
        return Ok(operator);
    }

    let schema = Arc::new(arrow::datatypes::Schema::new_with_metadata(
        fields,
        source_schema.metadata().clone(),
    ));
    Ok(Box::new(OutputSchemaOperator {
        source: operator,
        schema,
    }))
}

pub fn plan_to_operator(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
) -> Result<Box<dyn BatchOperator>> {
    Ok(plan_query(plan, catalog)?.operator)
}

pub fn plan_query(plan: &LogicalPlan, catalog: &CatalogManager) -> Result<PlannedQuery> {
    normalize_planned_output(
        plan,
        plan_query_inner(plan, catalog, None, None, &SourcePins::default())?,
    )
}

pub fn plan_query_with_memory(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    memory: &QueryMemoryPool,
) -> Result<PlannedQuery> {
    normalize_planned_output(
        plan,
        plan_query_inner(plan, catalog, None, Some(memory), &SourcePins::default())?,
    )
}

/// The coordinator-local plan of a query whose sources planning pinned.
pub fn plan_query_with_pins(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    memory: &QueryMemoryPool,
    pins: &SourcePins,
) -> Result<PlannedQuery> {
    normalize_planned_output(
        plan,
        plan_query_inner(plan, catalog, None, Some(memory), pins)?,
    )
}

fn normalize_planned_output(plan: &LogicalPlan, mut planned: PlannedQuery) -> Result<PlannedQuery> {
    planned.operator = normalize_root_projection_output_names(plan, planned.operator)?;
    Ok(planned)
}

pub fn plan_partitioned_query(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    partition: ScanPartition,
) -> Result<PlannedQuery> {
    plan_query_inner(plan, catalog, Some(partition), None, &SourcePins::default())
}

pub fn plan_partitioned_query_with_memory(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    partition: ScanPartition,
    memory: &QueryMemoryPool,
) -> Result<PlannedQuery> {
    plan_query_inner(
        plan,
        catalog,
        Some(partition),
        Some(memory),
        &SourcePins::default(),
    )
}

pub fn qualify_tables(plan: &mut LogicalPlan, catalog: &str, schema: &str) {
    match plan {
        LogicalPlan::Scan { table, .. } => {
            *table = match TableReference::parse(table) {
                TableReference::Bare { table } => format!("{catalog}.{schema}.{table}"),
                TableReference::Partial { schema, table } => {
                    format!("{catalog}.{schema}.{table}")
                }
                TableReference::Full {
                    catalog,
                    schema,
                    table,
                } => format!("{catalog}.{schema}.{table}"),
            };
        }
        LogicalPlan::Join { left, right, .. } => {
            qualify_tables(left, catalog, schema);
            qualify_tables(right, catalog, schema);
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Distinct { input, .. }
        | LogicalPlan::Window { input, .. } => qualify_tables(input, catalog, schema),
        LogicalPlan::Union { inputs, .. } => {
            for input in inputs.iter_mut() {
                qualify_tables(input, catalog, schema);
            }
        }
        LogicalPlan::Intersect { left, right, .. }
        | LogicalPlan::Except { left, right, .. }
        | LogicalPlan::SemiJoin { left, right, .. }
        | LogicalPlan::AntiJoin { left, right, .. } => {
            qualify_tables(left, catalog, schema);
            qualify_tables(right, catalog, schema);
        }
        LogicalPlan::Unnest { .. } => {}
    }
}

/// The qualified names of every table the plan scans, in plan order.
pub fn scan_tables(plan: &LogicalPlan) -> Vec<String> {
    fn collect(plan: &LogicalPlan, out: &mut Vec<String>) {
        match plan {
            LogicalPlan::Scan { table, .. } => out.push(table.clone()),
            LogicalPlan::Join { left, right, .. }
            | LogicalPlan::Intersect { left, right, .. }
            | LogicalPlan::Except { left, right, .. }
            | LogicalPlan::SemiJoin { left, right, .. }
            | LogicalPlan::AntiJoin { left, right, .. } => {
                collect(left, out);
                collect(right, out);
            }
            LogicalPlan::Filter { input, .. }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Aggregate { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. }
            | LogicalPlan::Distinct { input, .. }
            | LogicalPlan::Window { input, .. } => collect(input, out),
            LogicalPlan::Union { inputs, .. } => {
                for input in inputs {
                    collect(input, out);
                }
            }
            LogicalPlan::Unnest { .. } => {}
        }
    }
    let mut out = Vec::new();
    collect(plan, &mut out);
    out
}

pub fn logical_plan_tree(plan: &LogicalPlan) -> kaveon_core::PlanNode {
    let mut next_id = 0;
    build_plan_tree(plan, &mut next_id, kaveon_core::PlanPhase::Logical)
}

pub fn optimized_plan_tree(plan: &LogicalPlan) -> kaveon_core::PlanNode {
    let mut next_id = 0;
    build_plan_tree(plan, &mut next_id, kaveon_core::PlanPhase::OptimizedLogical)
}

pub fn physical_plan_tree(plan: &LogicalPlan) -> kaveon_core::PlanNode {
    let mut next_id = 0;
    build_plan_tree(plan, &mut next_id, kaveon_core::PlanPhase::Physical)
}

pub fn build_stage_graph(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    worker_count: usize,
) -> Result<StageGraph> {
    build_stage_graph_with_scan_task_counts(query_id, plan, worker_count, &BTreeMap::new())
}

/// Build a stage graph with relation-specific scan parallelism. The default
/// planner remains unchanged when no per-table counts are supplied; callers
/// with pinned source work can avoid scheduling empty tasks for small inputs.
pub fn build_stage_graph_with_scan_task_counts(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    worker_count: usize,
    scan_task_counts: &BTreeMap<String, usize>,
) -> Result<StageGraph> {
    if worker_count == 0 {
        return Err(KaveonError::Execution(
            "stage planning requires at least one worker".into(),
        ));
    }
    let query_id = query_id.into();
    let mut builder = StageGraphBuilder {
        worker_count,
        exchange_partition_count: exchange_partition_count(worker_count),
        scan_task_counts: scan_task_counts.clone(),
        stages: Vec::new(),
        exchanges: Vec::new(),
    };
    let root_stage = builder.build(plan)?;
    let graph = StageGraph {
        query_id,
        root_stage,
        stages: builder.stages,
        exchanges: builder.exchanges,
    };
    graph.validate()?;
    Ok(graph)
}

/// Number of destination partitions for distributed aggregates. Scan stages
/// may deliberately have more tasks than the merge stage: this keeps Parquet
/// decode and partial aggregation parallel without multiplying the amount of
/// grouped state copied through the exchange. The default remains the worker
/// count so ordinary deployments preserve the original graph shape.
fn exchange_partition_count(worker_count: usize) -> usize {
    std::env::var("KAVEON_EXCHANGE_PARTITIONS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| (1..=64).contains(value))
        .unwrap_or(worker_count)
}

pub fn build_executable_fragments(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    worker_count: usize,
) -> Result<BTreeMap<StageId, ExecutableFragment>> {
    build_executable_fragments_with_delta_versions(
        query_id,
        plan,
        catalog,
        worker_count,
        &BTreeMap::new(),
    )
}

pub fn build_executable_fragments_with_delta_versions(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    worker_count: usize,
    analyzed_delta_versions: &BTreeMap<String, u64>,
) -> Result<BTreeMap<StageId, ExecutableFragment>> {
    build_executable_fragments_with_pins(
        query_id,
        plan,
        catalog,
        worker_count,
        &SourcePins {
            delta_versions: analyzed_delta_versions.clone(),
            ..SourcePins::default()
        },
    )
}

pub fn build_executable_fragments_with_pins(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    worker_count: usize,
    pins: &SourcePins,
) -> Result<BTreeMap<StageId, ExecutableFragment>> {
    build_executable_fragments_with_options(
        query_id,
        plan,
        catalog,
        worker_count,
        pins,
        &FragmentBuildOptions::default(),
    )
}

pub fn build_executable_fragments_with_options(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    worker_count: usize,
    pins: &SourcePins,
    options: &FragmentBuildOptions,
) -> Result<BTreeMap<StageId, ExecutableFragment>> {
    build_executable_fragments_with_scan_task_counts_and_options(
        query_id,
        plan,
        catalog,
        worker_count,
        pins,
        &BTreeMap::new(),
        options,
    )
}

/// Build executable fragments against the same relation-specific scan
/// parallelism used by the coordinator's stage graph. Keeping both graphs in
/// sync is required because scan assignments encode each stage's task count.
pub fn build_executable_fragments_with_scan_task_counts_and_options(
    query_id: impl Into<String>,
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    worker_count: usize,
    pins: &SourcePins,
    scan_task_counts: &BTreeMap<String, usize>,
    options: &FragmentBuildOptions,
) -> Result<BTreeMap<StageId, ExecutableFragment>> {
    let graph =
        build_stage_graph_with_scan_task_counts(query_id, plan, worker_count, scan_task_counts)?;
    let mut builder = ExecutableFragmentBuilder {
        graph: &graph,
        catalog,
        fragments: BTreeMap::new(),
        next_stage: 0,
        // Keys are resolved source URIs from the same pinned catalog used by
        // this builder. A catalog replacement therefore cannot redirect a pin.
        delta_versions: pins.delta_versions.clone(),
        iceberg_snapshots: BTreeMap::new(),
        parquet_directories: pins.parquet_directories.clone(),
        parquet_directory_sources: pins.parquet_directory_sources.clone(),
        files_skipped: pins.files_skipped.clone(),
        listing_max_files: options.listing_max_files,
    };
    let root = builder.build(plan)?;
    if root != graph.root_stage || builder.fragments.len() != graph.stages.len() {
        return Err(KaveonError::Execution(
            "executable fragments diverged from the stage graph".into(),
        ));
    }
    for fragment in builder.fragments.values() {
        fragment.validate()?;
    }
    Ok(builder.fragments)
}

/// Remove a filter only when complete statistics from the query's pinned
/// local Delta snapshot prove every row satisfies it. Re-run projection
/// pushdown after removing the predicate so distributed workers do not read a
/// column that no longer contributes to the result.
pub fn elide_proven_local_delta_filters(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    pins: &SourcePins,
) -> Result<LogicalPlan> {
    fn visit(plan: &mut LogicalPlan, catalog: &CatalogManager, pins: &SourcePins) -> Result<bool> {
        let changed = match plan {
            LogicalPlan::Scan { .. } | LogicalPlan::Unnest { .. } => false,
            LogicalPlan::Filter { input, predicate } => {
                let mut changed = visit(input, catalog, pins)?;
                let proven = matches!(input.as_ref(), LogicalPlan::Scan { .. })
                    && delta_filter_is_proven_true(input, predicate, catalog, pins)?;
                if proven {
                    let replacement = input.as_ref().clone();
                    *plan = replacement;
                    changed = true;
                }
                changed
            }
            LogicalPlan::Project { input, .. }
            | LogicalPlan::Aggregate { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. }
            | LogicalPlan::Distinct { input }
            | LogicalPlan::Window { input, .. } => visit(input, catalog, pins)?,
            LogicalPlan::Join { left, right, .. }
            | LogicalPlan::Intersect { left, right, .. }
            | LogicalPlan::Except { left, right, .. }
            | LogicalPlan::SemiJoin { left, right, .. }
            | LogicalPlan::AntiJoin { left, right, .. } => {
                visit(left, catalog, pins)? | visit(right, catalog, pins)?
            }
            LogicalPlan::Union { inputs, .. } => {
                let mut any_changed = false;
                for input in inputs {
                    any_changed |= visit(input, catalog, pins)?;
                }
                any_changed
            }
        };
        Ok(changed)
    }

    let mut optimized = plan.clone();
    let changed = visit(&mut optimized, catalog, pins)?;
    if changed {
        optimized = kaveon_optim::rules::push_projection_down(optimized);
    }
    Ok(optimized)
}

struct FragmentDraft {
    nodes: Vec<FragmentNode>,
    root: FragmentNodeId,
}

impl FragmentDraft {
    fn leaf(operator: FragmentOperator) -> Self {
        Self {
            nodes: vec![FragmentNode {
                id: FragmentNodeId(0),
                inputs: Vec::new(),
                operator,
            }],
            root: FragmentNodeId(0),
        }
    }

    fn push(&mut self, operator: FragmentOperator, inputs: Vec<FragmentNodeId>) {
        let id = FragmentNodeId(self.nodes.len() as u32);
        self.nodes.push(FragmentNode {
            id,
            inputs,
            operator,
        });
        self.root = id;
    }
}

struct ExecutableFragmentBuilder<'a> {
    graph: &'a StageGraph,
    catalog: &'a CatalogManager,
    fragments: BTreeMap<StageId, ExecutableFragment>,
    next_stage: u32,
    delta_versions: BTreeMap<String, u64>,
    iceberg_snapshots: BTreeMap<String, i64>,
    /// The listing each directory Parquet table is read at: planning's
    /// pin, or the directory listed here once, the way a Delta version
    /// not pinned is resolved here once.
    parquet_directories: BTreeMap<String, Arc<DirectoryListing>>,
    parquet_directory_sources: BTreeMap<String, ListingDigest>,
    files_skipped: BTreeMap<String, u64>,
    listing_max_files: usize,
}

impl ExecutableFragmentBuilder<'_> {
    /// The listing a directory Parquet table's tasks read, assigned to the
    /// scan partitions of the stage about to be added: `None` when the
    /// location is one file or one object.
    fn scan_listing(
        &mut self,
        source_uri: &str,
        catalog_schema: &arrow::datatypes::SchemaRef,
    ) -> Result<Option<ScanListing>> {
        let listing = match self.parquet_directories.get(source_uri) {
            Some(listing) => Arc::clone(listing),
            None => match kaveon_storage::parquet_listing_at(source_uri)? {
                Some(listing) => {
                    self.parquet_directories
                        .insert(source_uri.to_owned(), Arc::clone(&listing));
                    listing
                }
                None => return Ok(None),
            },
        };
        let source = self
            .parquet_directory_sources
            .get(source_uri)
            .cloned()
            .unwrap_or_else(|| listing.digest());
        let partition_columns =
            kaveon_storage::PartitionLayout::of(&listing, Some(catalog_schema))?.columns;
        let files_skipped = self.files_skipped.get(source_uri).copied().unwrap_or(0);
        let files_pruned_by_partition = source
            .files
            .saturating_sub(files_skipped)
            .saturating_sub(listing.files.len() as u64);
        let task_count = self
            .graph
            .stages
            .iter()
            .find(|stage| stage.id == StageId(self.next_stage))
            .map_or(1, |stage| stage.task_count.max(1));
        let assignment = if listing.files.is_empty() || listing.files.len() > self.listing_max_files
        {
            None
        } else {
            let sizes = listing.sizes();
            let assignments = kaveon_storage::assign_files_to_partitions(&sizes, task_count);
            // The split files are the same for every partition; their
            // footers are read once for the row-group count each task's
            // share is cut from.
            let split = assignments
                .first()
                .map(|assignment| assignment.split.clone())
                .unwrap_or_default();
            let counts = kaveon_storage::directory_row_group_counts(source_uri, &listing, &split)?;
            let row_group_counts = split
                .iter()
                .copied()
                .zip(counts)
                .collect::<BTreeMap<_, _>>();
            let scan_file = |index: usize, row_groups: Option<Vec<usize>>| {
                let file = &listing.files[index];
                ScanFile {
                    path: file.path.to_string(),
                    size: file.size,
                    partition_values: file.partition_values.clone(),
                    row_groups,
                }
            };
            let partitions = assignments
                .iter()
                .enumerate()
                .map(|(partition, assignment)| {
                    assignment
                        .files()
                        .into_iter()
                        .filter_map(|(index, split)| {
                            if !split {
                                return Some(scan_file(index, None));
                            }
                            let groups = (0..row_group_counts.get(&index).copied().unwrap_or(0))
                                .filter(|group| group % task_count == partition)
                                .collect::<Vec<_>>();
                            (!groups.is_empty()).then(|| scan_file(index, Some(groups)))
                        })
                        .collect()
                })
                .collect();
            Some(ScanAssignment {
                first: scan_file(0, None),
                partitions,
            })
        };
        Ok(Some(ScanListing {
            source,
            partition_columns,
            files_pruned_by_partition,
            files_skipped,
            assignment,
        }))
    }

    fn build(&mut self, plan: &LogicalPlan) -> Result<StageId> {
        match plan {
            LogicalPlan::Unnest {
                expressions,
                columns,
                with_ordinality,
                ordinality_column,
                ordinality_start,
            } => Ok(
                self.add_fragment(FragmentDraft::leaf(FragmentOperator::Unnest {
                    expressions: expressions.clone(),
                    columns: columns.clone(),
                    with_ordinality: *with_ordinality,
                    ordinality_column: ordinality_column.clone(),
                    ordinality_start: *ordinality_start,
                })),
            ),
            LogicalPlan::Scan { table, columns, .. } => {
                let reference = TableReference::parse(table);
                let resolved = self.catalog.resolve_table(&reference)?;
                let source_uri = resolved.full_path();
                let listing = if resolved.table.format == DataFormat::Parquet {
                    self.scan_listing(&source_uri, &resolved.table.arrow_schema)?
                } else {
                    None
                };
                let delta_version = if resolved.table.format == DataFormat::Delta {
                    if let Some(version) = self.delta_versions.get(&source_uri) {
                        Some(*version)
                    } else {
                        let version = if source_uri.starts_with("s3://")
                            || source_uri.starts_with("abfss://")
                        {
                            kaveon_storage::ObjectDeltaReader::from_uri(&source_uri)?
                                .snapshot()?
                                .version
                        } else {
                            kaveon_storage::DeltaTableReader::new(
                                source_uri.strip_prefix("file://").unwrap_or(&source_uri),
                            )
                            .snapshot_version()?
                        };
                        self.delta_versions.insert(source_uri.clone(), version);
                        Some(version)
                    }
                } else {
                    None
                };
                let scan = ScanSpec {
                    iceberg_snapshot_id: if resolved.table.format == DataFormat::Iceberg {
                        Some(if let Some(id) = self.iceberg_snapshots.get(&source_uri) {
                            *id
                        } else {
                            let id = kaveon_storage::IcebergReader::new(&source_uri)
                                .snapshot()?
                                .snapshot_id
                                .unwrap_or(-1);
                            self.iceberg_snapshots.insert(source_uri.clone(), id);
                            id
                        })
                    } else {
                        None
                    },
                    source_uri,
                    format: resolved.table.format,
                    delta_version,
                    table: ScanTable {
                        catalog: resolved.catalog,
                        schema: resolved.schema,
                        table: resolved.table.name.clone(),
                    },
                    projection: columns.clone().unwrap_or_default(),
                    predicate: None,
                    listing,
                    assigned_splits: Vec::new(),
                    batch_size_rows: None,
                };
                Ok(self.add_fragment(FragmentDraft::leaf(FragmentOperator::Scan(scan))))
            }
            LogicalPlan::Filter { input, predicate } => {
                let stage = self.build(input)?;
                // HAVING: the filter sits on the aggregate's output, where
                // SUM(x) is a column, and nothing about it reaches the scan.
                let over_aggregate = matches!(input.as_ref(), LogicalPlan::Aggregate { .. });
                let predicate = if over_aggregate {
                    bind_aggregate_references(predicate.clone())
                } else {
                    predicate.clone()
                };
                // A direct Filter over a Scan need not become a second
                // vector operator when the scan reader can evaluate the
                // entire expression exactly. Keep partial pushdown plus the
                // Filter for every unsupported or only-implied predicate.
                let exact_scan_predicate = if !over_aggregate {
                    if let LogicalPlan::Scan { table, .. } = input.as_ref() {
                        match to_exact_storage_predicate(&predicate) {
                            Some(storage_predicate) => {
                                let resolved =
                                    self.catalog.resolve_table(&TableReference::parse(table))?;
                                kaveon_storage::scan_predicate::can_evaluate_exactly(
                                    &storage_predicate,
                                    &resolved.table.arrow_schema,
                                )
                                .then_some(storage_predicate)
                            }
                            None => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut draft = self.draft_mut(stage)?;
                let mut filter_applied_by_scan = false;
                if !over_aggregate
                    && let Some(FragmentNode {
                        operator: FragmentOperator::Scan(scan),
                        ..
                    }) = draft.nodes.first_mut()
                {
                    if let Some(storage_predicate) = exact_scan_predicate {
                        scan.predicate = Some(storage_predicate);
                        filter_applied_by_scan = true;
                    } else if matches!(input.as_ref(), LogicalPlan::Scan { .. })
                        && let Some(storage_predicate) = to_storage_predicate(&predicate)
                    {
                        scan.predicate = Some(storage_predicate);
                    }
                }
                if !filter_applied_by_scan {
                    draft.push(FragmentOperator::Filter { predicate }, vec![draft.root]);
                }
                Ok(stage)
            }
            LogicalPlan::Project { input, columns } => {
                let stage = self.build(input)?;
                let expressions = fragment_project_expressions(columns);
                let mut draft = self.draft_mut(stage)?;
                draft.push(FragmentOperator::Project { expressions }, vec![draft.root]);
                Ok(stage)
            }
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                let source = self.build(input)?;
                let groups = named_expressions(group_by);
                let aggregates = aggregate_specs(aggregates);
                let target = StageId(self.next_stage);
                let exchange = self.exchange(source, target)?.clone();
                let mut source_draft = self.draft_mut(source)?;
                source_draft.push(
                    FragmentOperator::Aggregate {
                        mode: AggregateMode::Partial,
                        group_by: groups.clone(),
                        aggregates: aggregates.clone(),
                    },
                    vec![source_draft.root],
                );
                source_draft.push(
                    FragmentOperator::ExchangeOutput(ExchangeOutput {
                        exchange_id: exchange.id.clone(),
                        partitioning: match exchange.partitioning {
                            Partitioning::Hash {
                                partition_count, ..
                            } => Partitioning::Hash {
                                columns: vec![GROUPED_AGGREGATE_STATE_KEY_COLUMN.to_owned()],
                                partition_count,
                            },
                            partitioning => partitioning,
                        },
                    }),
                    vec![source_draft.root],
                );
                let mut target_draft =
                    FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: exchange.id,
                    }));
                target_draft.push(
                    FragmentOperator::Aggregate {
                        mode: AggregateMode::Final,
                        group_by: groups,
                        aggregates,
                    },
                    vec![target_draft.root],
                );
                Ok(self.add_fragment(target_draft))
            }
            LogicalPlan::Limit { .. } if plan.top_n().is_some() => {
                // Every source partition keeps the rows the window can
                // reach — the skipped ones included — and the target
                // merges those and drops the skipped rows once.
                let top_n = plan.top_n().expect("matched above");
                let source = self.build(top_n.input)?;
                let keys = sort_specs(top_n.order_by);
                let limit = top_n.retained();
                let target = StageId(self.next_stage);
                let exchange = self.exchange(source, target)?.clone();
                let mut draft = self.draft_mut(source)?;
                draft.push(
                    FragmentOperator::TopN {
                        keys: keys.clone(),
                        limit,
                    },
                    vec![draft.root],
                );
                draft.push(
                    FragmentOperator::ExchangeOutput(ExchangeOutput {
                        exchange_id: exchange.id.clone(),
                        partitioning: exchange.partitioning,
                    }),
                    vec![draft.root],
                );
                let mut target_draft =
                    FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: exchange.id,
                    }));
                target_draft.push(
                    FragmentOperator::TopN { keys, limit },
                    vec![target_draft.root],
                );
                if top_n.skip > 0 {
                    target_draft.push(
                        FragmentOperator::Offset { offset: top_n.skip },
                        vec![target_draft.root],
                    );
                }
                Ok(self.add_fragment(target_draft))
            }
            LogicalPlan::Sort { input, order_by } => self.build_single_exchange(
                input,
                FragmentOperator::Sort {
                    keys: sort_specs(order_by),
                },
                None,
            ),
            LogicalPlan::Limit { input, count } => self.build_single_exchange(
                input,
                FragmentOperator::Limit { limit: *count },
                // Each worker stops at `count` and ships `count`, but only
                // when nothing under the limit orders its rows.
                //
                // The hazard this used to decline for is real: an outer
                // projection can carry a hidden ORDER BY key, and taking n
                // rows per partition before an ordering gives the wrong n.
                // It needs an ordering to exist. Where the subtree has none,
                // any n rows satisfy the limit, so the partial is exact
                // rather than an approximation -- the final limit after the
                // exchange still cuts the union of the partials to n.
                //
                // Declining it cost the whole table: every worker scanned its
                // partition and uploaded every row, so a billion-row
                // `SELECT * ... LIMIT 1` moved a billion rows through the
                // exchange to return one. That is the exchange buffer's 507
                // and the result quota's 256 MiB, from one cause.
                if orders_rows(input) {
                    None
                } else {
                    Some(FragmentOperator::Limit { limit: *count })
                },
            ),
            LogicalPlan::Offset { input, count } => {
                self.build_single_exchange(input, FragmentOperator::Offset { offset: *count }, None)
            }
            LogicalPlan::Distinct { input } => {
                // Each worker deduplicates its own partition before the
                // exchange; DISTINCT over a low-cardinality column then ships
                // a handful of rows instead of the whole column.
                self.build_single_exchange(
                    input,
                    FragmentOperator::Distinct,
                    Some(FragmentOperator::Distinct),
                )
            }
            LogicalPlan::Union { inputs, all } => {
                let mut stages = Vec::new();
                for input in inputs {
                    stages.push(self.build(input)?);
                }
                let target = StageId(self.next_stage);
                let mut exchange_inputs = Vec::new();
                for stage in stages.iter() {
                    let exchange = self.exchange(*stage, target)?.clone();
                    let mut draft = self.draft_mut(*stage)?;
                    draft.push(
                        FragmentOperator::ExchangeOutput(ExchangeOutput {
                            exchange_id: exchange.id.clone(),
                            partitioning: exchange.partitioning,
                        }),
                        vec![draft.root],
                    );
                    exchange_inputs.push(exchange.id);
                }
                let mut target_draft =
                    FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: exchange_inputs[0].clone(),
                    }));
                let mut union_inputs = vec![target_draft.root];
                for exchange_id in &exchange_inputs[1..] {
                    let id = FragmentNodeId(target_draft.nodes.len() as u32);
                    target_draft.nodes.push(FragmentNode {
                        id,
                        inputs: Vec::new(),
                        operator: FragmentOperator::ExchangeInput(ExchangeInput {
                            exchange_id: exchange_id.clone(),
                        }),
                    });
                    union_inputs.push(id);
                }
                target_draft.push(FragmentOperator::Union, union_inputs);
                if !all {
                    target_draft.push(FragmentOperator::Distinct, vec![target_draft.root]);
                }
                Ok(self.add_fragment(target_draft))
            }
            LogicalPlan::Window {
                input,
                window_exprs,
            } => self.build_single_exchange(
                input,
                FragmentOperator::Window {
                    window_exprs: window_exprs.clone(),
                },
                None,
            ),
            LogicalPlan::Intersect { left, right, all } => {
                let left_stage = self.build(left)?;
                let right_stage = self.build(right)?;
                let target = StageId(self.next_stage);
                let left_exchange = self.exchange(left_stage, target)?.clone();
                let right_exchange = self.exchange(right_stage, target)?.clone();
                for (stage, exchange) in [
                    (left_stage, left_exchange.clone()),
                    (right_stage, right_exchange.clone()),
                ] {
                    let mut draft = self.draft_mut(stage)?;
                    if !all {
                        draft.push(FragmentOperator::Distinct, vec![draft.root]);
                    }
                    draft.push(
                        FragmentOperator::ExchangeOutput(ExchangeOutput {
                            exchange_id: exchange.id,
                            partitioning: exchange.partitioning,
                        }),
                        vec![draft.root],
                    );
                }
                let mut target_draft =
                    FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: left_exchange.id,
                    }));
                target_draft.nodes.push(FragmentNode {
                    id: FragmentNodeId(1),
                    inputs: Vec::new(),
                    operator: FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: right_exchange.id,
                    }),
                });
                target_draft.push(
                    if *all {
                        FragmentOperator::IntersectAll
                    } else {
                        FragmentOperator::Intersect
                    },
                    vec![FragmentNodeId(0), FragmentNodeId(1)],
                );
                Ok(self.add_fragment(target_draft))
            }
            LogicalPlan::Except { left, right, all } => {
                let left_stage = self.build(left)?;
                let right_stage = self.build(right)?;
                let target = StageId(self.next_stage);
                let left_exchange = self.exchange(left_stage, target)?.clone();
                let right_exchange = self.exchange(right_stage, target)?.clone();
                for (stage, exchange) in [
                    (left_stage, left_exchange.clone()),
                    (right_stage, right_exchange.clone()),
                ] {
                    let mut draft = self.draft_mut(stage)?;
                    if !all {
                        draft.push(FragmentOperator::Distinct, vec![draft.root]);
                    }
                    draft.push(
                        FragmentOperator::ExchangeOutput(ExchangeOutput {
                            exchange_id: exchange.id,
                            partitioning: exchange.partitioning,
                        }),
                        vec![draft.root],
                    );
                }
                let mut target_draft =
                    FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: left_exchange.id,
                    }));
                target_draft.nodes.push(FragmentNode {
                    id: FragmentNodeId(1),
                    inputs: Vec::new(),
                    operator: FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: right_exchange.id,
                    }),
                });
                target_draft.push(
                    if *all {
                        FragmentOperator::ExceptAll
                    } else {
                        FragmentOperator::Except
                    },
                    vec![FragmentNodeId(0), FragmentNodeId(1)],
                );
                Ok(self.add_fragment(target_draft))
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                condition,
                distribution,
                assert_single_match,
                ..
            } => self.build_join(
                left,
                right,
                *join_type,
                condition.as_ref(),
                *distribution,
                *assert_single_match,
            ),
            LogicalPlan::SemiJoin {
                left,
                right,
                left_key,
                right_key,
                residual,
            }
            | LogicalPlan::AntiJoin {
                left,
                right,
                left_key,
                right_key,
                residual,
                ..
            } => {
                let left_stage = self.build(left)?;
                let right_stage = self.build(right)?;
                let null_aware = matches!(
                    plan,
                    LogicalPlan::AntiJoin {
                        null_aware: true,
                        ..
                    }
                );
                let join_type = if matches!(plan, LogicalPlan::SemiJoin { .. }) {
                    FragmentJoinType::Semi
                } else {
                    FragmentJoinType::Anti
                };
                if null_aware {
                    return self.attach_broadcast_join(
                        left_stage,
                        right_stage,
                        JoinSpec {
                            join_type,
                            left_qualifier: None,
                            right_qualifier: None,
                            left_keys: vec![left_key.clone()],
                            right_keys: vec![right_key.clone()],
                            residual: residual.clone(),
                            broadcast: true,
                            null_aware,
                            assert_single_match: false,
                        },
                    );
                }
                let (Some(left_column), Some(right_column)) = (
                    semijoin_key_column(left, left_key),
                    semijoin_key_column(right, right_key),
                ) else {
                    return self.attach_broadcast_join(
                        left_stage,
                        right_stage,
                        JoinSpec {
                            join_type,
                            left_qualifier: None,
                            right_qualifier: None,
                            left_keys: vec![left_key.clone()],
                            right_keys: vec![right_key.clone()],
                            residual: residual.clone(),
                            broadcast: true,
                            null_aware,
                            assert_single_match: false,
                        },
                    );
                };
                let target = StageId(self.next_stage);
                let left_exchange = self.exchange(left_stage, target)?.clone();
                let right_exchange = self.exchange(right_stage, target)?.clone();
                for (stage, exchange) in [
                    (left_stage, left_exchange.clone()),
                    (right_stage, right_exchange.clone()),
                ] {
                    let mut draft = self.draft_mut(stage)?;
                    draft.push(
                        FragmentOperator::ExchangeOutput(ExchangeOutput {
                            exchange_id: exchange.id,
                            partitioning: exchange.partitioning,
                        }),
                        vec![draft.root],
                    );
                }
                let mut target_draft =
                    FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: left_exchange.id,
                    }));
                let right_input = FragmentNodeId(1);
                target_draft.nodes.push(FragmentNode {
                    id: right_input,
                    inputs: Vec::new(),
                    operator: FragmentOperator::ExchangeInput(ExchangeInput {
                        exchange_id: right_exchange.id,
                    }),
                });
                target_draft.push(
                    FragmentOperator::HashJoin(JoinSpec {
                        join_type,
                        left_qualifier: None,
                        right_qualifier: None,
                        left_keys: vec![Expr::Column(left_column)],
                        right_keys: vec![Expr::Column(right_column)],
                        residual: residual.clone(),
                        broadcast: false,
                        null_aware,
                        assert_single_match: false,
                    }),
                    vec![FragmentNodeId(0), right_input],
                );
                Ok(self.add_fragment(target_draft))
            }
        }
    }

    /// Route `right_stage` into `left_stage` as a broadcast exchange and
    /// finish the left stage with `spec` joining its root to that input.
    fn attach_broadcast_join(
        &mut self,
        left_stage: StageId,
        right_stage: StageId,
        spec: JoinSpec,
    ) -> Result<StageId> {
        let right_exchange = self.exchange(right_stage, left_stage)?.clone();
        let right_root = self.draft_mut(right_stage)?.root;
        self.draft_mut(right_stage)?.push(
            FragmentOperator::ExchangeOutput(ExchangeOutput {
                exchange_id: right_exchange.id.clone(),
                partitioning: Partitioning::Broadcast,
            }),
            vec![right_root],
        );
        let mut draft = self.draft_mut(left_stage)?;
        let right_input = FragmentNodeId(draft.nodes.len() as u32);
        draft.nodes.push(FragmentNode {
            id: right_input,
            inputs: Vec::new(),
            operator: FragmentOperator::ExchangeInput(ExchangeInput {
                exchange_id: right_exchange.id,
            }),
        });
        draft.push(
            FragmentOperator::HashJoin(spec),
            vec![draft.root, right_input],
        );
        Ok(left_stage)
    }

    fn build_single_exchange(
        &mut self,
        input: &LogicalPlan,
        operator: FragmentOperator,
        partial_operator: Option<FragmentOperator>,
    ) -> Result<StageId> {
        let source = self.build(input)?;
        let scan_batch_size_hint = match &partial_operator {
            Some(FragmentOperator::Limit { limit })
                if *limit > 0 && *limit <= 8_192 && is_scan_projection(input) =>
            {
                Some(*limit)
            }
            _ => None,
        };
        let target = StageId(self.next_stage);
        let exchange = self.exchange(source, target)?.clone();
        let mut source_draft = self.draft_mut(source)?;
        if let Some(batch_size_rows) = scan_batch_size_hint {
            for node in &mut source_draft.nodes {
                if let FragmentOperator::Scan(scan) = &mut node.operator {
                    scan.batch_size_rows = Some(
                        scan.batch_size_rows
                            .map_or(batch_size_rows, |existing| existing.min(batch_size_rows)),
                    );
                }
            }
        }
        if let Some(partial_operator) = partial_operator {
            source_draft.push(partial_operator, vec![source_draft.root]);
        }
        source_draft.push(
            FragmentOperator::ExchangeOutput(ExchangeOutput {
                exchange_id: exchange.id.clone(),
                partitioning: exchange.partitioning,
            }),
            vec![source_draft.root],
        );
        let mut target_draft =
            FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                exchange_id: exchange.id,
            }));
        target_draft.push(operator, vec![target_draft.root]);
        Ok(self.add_fragment(target_draft))
    }

    fn build_join(
        &mut self,
        left: &LogicalPlan,
        right: &LogicalPlan,
        join_type: JoinType,
        condition: Option<&Expr>,
        distribution: JoinDistribution,
        assert_single_match: bool,
    ) -> Result<StageId> {
        // A correlated UNNEST on the right of a CROSS JOIN, or a LEFT JOIN
        // whose ON predicate is the required TRUE literal, must execute
        // against each input batch. Routing it through the ordinary join
        // would evaluate the array once as a zero-input leaf. LEFT JOIN
        // preserves one NULL-extended row for an empty input array.
        let lateral_left = join_type == JoinType::Left
            && matches!(condition, Some(Expr::Literal(ScalarValue::Bool(true))));
        if ((join_type == JoinType::Cross && condition.is_none()) || lateral_left)
            && let LogicalPlan::Unnest {
                expressions,
                columns,
                with_ordinality,
                ordinality_column,
                ordinality_start,
            } = right
            && expressions.iter().any(expression_contains_column)
        {
            let stage = self.build(left)?;
            let mut draft = self.draft_mut(stage)?;
            draft.push(
                FragmentOperator::LateralUnnest {
                    expressions: expressions.clone(),
                    columns: columns.clone(),
                    with_ordinality: *with_ordinality,
                    ordinality_column: ordinality_column.clone(),
                    ordinality_start: *ordinality_start,
                    preserve_empty: lateral_left,
                },
                vec![draft.root],
            );
            return Ok(stage);
        }
        let left_stage = self.build(left)?;
        let right_stage = self.build(right)?;
        let (keys, residual) = join_keys_and_residual(condition)?;
        if join_type != JoinType::Cross && keys.is_empty() && residual.is_none() {
            return Err(KaveonError::Execution(
                "non-cross joins require an equality key or a residual predicate".into(),
            ));
        }
        if distribution == JoinDistribution::BroadcastRight
            || (keys.is_empty() && residual.is_some())
        {
            let (left_keys, right_keys): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
            return self.attach_broadcast_join(
                left_stage,
                right_stage,
                JoinSpec {
                    join_type: fragment_join_type(join_type),
                    left_qualifier: relation_qualifier(left),
                    right_qualifier: relation_qualifier(right),
                    left_keys: left_keys.into_iter().map(Expr::Column).collect(),
                    right_keys: right_keys.into_iter().map(Expr::Column).collect(),
                    residual,
                    broadcast: true,
                    null_aware: false,
                    assert_single_match,
                },
            );
        }
        let target = StageId(self.next_stage);
        let left_exchange = self.exchange(left_stage, target)?.clone();
        let right_exchange = self.exchange(right_stage, target)?.clone();
        for (stage, exchange) in [
            (left_stage, left_exchange.clone()),
            (right_stage, right_exchange.clone()),
        ] {
            let mut draft = self.draft_mut(stage)?;
            draft.push(
                FragmentOperator::ExchangeOutput(ExchangeOutput {
                    exchange_id: exchange.id,
                    partitioning: exchange.partitioning,
                }),
                vec![draft.root],
            );
        }
        let mut target_draft =
            FragmentDraft::leaf(FragmentOperator::ExchangeInput(ExchangeInput {
                exchange_id: left_exchange.id,
            }));
        let right_input = FragmentNodeId(1);
        target_draft.nodes.push(FragmentNode {
            id: right_input,
            inputs: Vec::new(),
            operator: FragmentOperator::ExchangeInput(ExchangeInput {
                exchange_id: right_exchange.id,
            }),
        });
        let (left_keys, right_keys): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
        target_draft.push(
            FragmentOperator::HashJoin(JoinSpec {
                join_type: fragment_join_type(join_type),
                left_qualifier: relation_qualifier(left),
                right_qualifier: relation_qualifier(right),
                left_keys: left_keys.into_iter().map(Expr::Column).collect(),
                right_keys: right_keys.into_iter().map(Expr::Column).collect(),
                residual,
                broadcast: join_type == JoinType::Cross,
                null_aware: false,
                assert_single_match,
            }),
            vec![FragmentNodeId(0), right_input],
        );
        Ok(self.add_fragment(target_draft))
    }

    fn add_fragment(&mut self, draft: FragmentDraft) -> StageId {
        let stage_id = StageId(self.next_stage);
        self.next_stage += 1;
        self.fragments.insert(
            stage_id,
            ExecutableFragment {
                version: EXECUTABLE_FRAGMENT_VERSION,
                stage_id,
                root: draft.root,
                nodes: draft.nodes,
            },
        );
        stage_id
    }

    fn draft_mut(&mut self, stage: StageId) -> Result<FragmentDraftGuard<'_>> {
        let fragment = self.fragments.get_mut(&stage).ok_or_else(|| {
            KaveonError::Execution(format!("missing executable fragment for stage {}", stage.0))
        })?;
        Ok(FragmentDraftGuard { fragment })
    }

    fn exchange(&self, source: StageId, target: StageId) -> Result<&ExchangeDescriptor> {
        self.graph
            .exchanges
            .iter()
            .find(|exchange| exchange.source_stage == source && exchange.target_stage == target)
            .ok_or_else(|| {
                KaveonError::Execution(format!(
                    "stage graph has no exchange from {} to {}",
                    source.0, target.0
                ))
            })
    }
}

struct FragmentDraftGuard<'a> {
    fragment: &'a mut ExecutableFragment,
}

impl std::ops::Deref for FragmentDraftGuard<'_> {
    type Target = ExecutableFragment;

    fn deref(&self) -> &Self::Target {
        self.fragment
    }
}

impl std::ops::DerefMut for FragmentDraftGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.fragment
    }
}

impl FragmentDraftGuard<'_> {
    fn push(&mut self, operator: FragmentOperator, inputs: Vec<FragmentNodeId>) {
        let id = FragmentNodeId(self.fragment.nodes.len() as u32);
        self.fragment.nodes.push(FragmentNode {
            id,
            inputs,
            operator,
        });
        self.fragment.root = id;
    }
}

fn named_expressions(expressions: &[Expr]) -> Vec<NamedExpr> {
    // Columns from two relations that share a name (`t.country`,
    // `u.country`) keep their qualifiers so both outputs stay addressable.
    let mut bare_names = BTreeMap::<String, usize>::new();
    for expression in expressions {
        if let Expr::Column(column) = expression {
            *bare_names.entry(unqualify(column)).or_default() += 1;
        }
    }
    expressions
        .iter()
        .enumerate()
        .map(|(index, expression)| NamedExpr {
            name: match expression {
                Expr::Alias { name, .. } => name.clone(),
                Expr::Column(column) => {
                    let bare = unqualify(column);
                    if bare_names[&bare] > 1 {
                        column.clone()
                    } else {
                        bare
                    }
                }
                _ => format!("expr_{index}"),
            },
            expression: expression.clone(),
        })
        .collect()
}

fn fragment_project_expressions(expressions: &[Expr]) -> Vec<NamedExpr> {
    named_expressions(expressions)
        .into_iter()
        .map(|mut named| {
            named.expression = bind_aggregate_references(named.expression);
            named
        })
        .collect()
}

/// Above an aggregate, every aggregate call — at the top of an expression,
/// under an alias, or nested in arithmetic, a CASE or a HAVING comparison —
/// is the aggregate's output column, not a function to evaluate. The
/// column is named as the fragment names its aggregate outputs.
fn bind_aggregate_references(expression: Expr) -> Expr {
    bind_aggregate_references_as(expression, fragment_aggregate_output_name)
}

/// `bind_aggregate_references` with the aggregate output naming of the
/// operator the expression sits over: the fragment's (`count_star`) or the
/// node-local `HashAggregate`'s (`count_*`).
fn bind_aggregate_references_as(
    expression: Expr,
    output_name: fn(&str, &[Expr]) -> String,
) -> Expr {
    let bind = |expr: Box<Expr>| Box::new(bind_aggregate_references_as(*expr, output_name));
    match expression {
        Expr::Function { name, args } if AGGREGATE_FUNCTIONS.contains(&name.as_str()) => {
            Expr::Column(output_name(&name, &args))
        }
        Expr::Function { name, args } => Expr::Function {
            name,
            args: args
                .into_iter()
                .map(|arg| bind_aggregate_references_as(arg, output_name))
                .collect(),
        },
        Expr::Alias { expr, name } => Expr::Alias {
            expr: bind(expr),
            name,
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: bind(left),
            op,
            right: bind(right),
        },
        Expr::IsNull(expr) => Expr::IsNull(bind(expr)),
        Expr::IsNotNull(expr) => Expr::IsNotNull(bind(expr)),
        Expr::Not(expr) => Expr::Not(bind(expr)),
        Expr::And(left, right) => Expr::And(bind(left), bind(right)),
        Expr::Or(left, right) => Expr::Or(bind(left), bind(right)),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand.map(bind),
            when_then: when_then
                .into_iter()
                .map(|(when, then)| {
                    (
                        bind_aggregate_references_as(when, output_name),
                        bind_aggregate_references_as(then, output_name),
                    )
                })
                .collect(),
            else_expr: else_expr.map(bind),
        },
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => Expr::Like {
            expr: bind(expr),
            pattern: bind(pattern),
            negated,
            case_insensitive,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: bind(expr),
            low: bind(low),
            high: bind(high),
            negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: bind(expr),
            list: list
                .into_iter()
                .map(|item| bind_aggregate_references_as(item, output_name))
                .collect(),
            negated,
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: bind(expr),
            data_type,
        },
        Expr::Extract { field, expr } => Expr::Extract {
            field,
            expr: bind(expr),
        },
        other => other,
    }
}

/// The output column a fragment names an aggregate by: the function, the
/// first argument's column (`star` for `*`), and — for `APPROX_PERCENTILE`
/// — the fractions as the node-local rule labels them, so two percentiles
/// of one column stay distinct.
fn fragment_aggregate_output_name(function: &str, arguments: &[Expr]) -> String {
    if function.eq_ignore_ascii_case("APPROX_MOST_FREQUENT") {
        return kaveon_core::aggregate_output_name(function, arguments);
    }
    let suffix = arguments.first().map_or("star".to_owned(), |argument| {
        if matches!(argument, Expr::Star) {
            "star".to_owned()
        } else {
            expression_column(argument).unwrap_or_else(|_| "expr".to_owned())
        }
    });
    let mut name = format!("{}_{}", function.to_ascii_lowercase(), suffix);
    if arguments.len() > 1 {
        let rest = kaveon_core::aggregate_output_name("", &arguments[1..]);
        name.push_str(", ");
        name.push_str(rest.trim_start_matches('_'));
    }
    name
}

fn aggregate_specs(aggregates: &[AggregateExpr]) -> Vec<AggregateSpec> {
    aggregates
        .iter()
        .map(|aggregate| {
            let function = match aggregate {
                AggregateExpr::Count { distinct: true, .. } => AggregateFunction::CountDistinct,
                AggregateExpr::Count { .. } => AggregateFunction::Count,
                AggregateExpr::Sum { .. } => AggregateFunction::Sum,
                AggregateExpr::Min(_) => AggregateFunction::Min,
                AggregateExpr::Max(_) => AggregateFunction::Max,
                AggregateExpr::BitwiseAnd(_) => AggregateFunction::BitwiseAnd,
                AggregateExpr::BitwiseOr(_) => AggregateFunction::BitwiseOr,
                AggregateExpr::BitwiseXor(_) => AggregateFunction::BitwiseXor,
                AggregateExpr::Histogram(_) => AggregateFunction::Histogram,
                AggregateExpr::MapAgg(_) => AggregateFunction::MapAgg,
                AggregateExpr::MapUnion(_) => AggregateFunction::MapUnion,
                AggregateExpr::MultimapAgg(_) => AggregateFunction::MultimapAgg,
                AggregateExpr::MinBy(_) => AggregateFunction::MinBy,
                AggregateExpr::MaxBy(_) => AggregateFunction::MaxBy,
                AggregateExpr::Corr(_) => AggregateFunction::Corr,
                AggregateExpr::CovarPop(_) => AggregateFunction::CovarPop,
                AggregateExpr::CovarSamp(_) => AggregateFunction::CovarSamp,
                AggregateExpr::GeometricMean(_) => AggregateFunction::GeometricMean,
                AggregateExpr::Skewness(_) => AggregateFunction::Skewness,
                AggregateExpr::Kurtosis(_) => AggregateFunction::Kurtosis,
                AggregateExpr::RegrSlope(_) => AggregateFunction::RegrSlope,
                AggregateExpr::RegrIntercept(_) => AggregateFunction::RegrIntercept,
                AggregateExpr::BoolAnd(_) | AggregateExpr::Every(_) => AggregateFunction::BoolAnd,
                AggregateExpr::BoolOr(_) => AggregateFunction::BoolOr,
                AggregateExpr::Avg { .. } => AggregateFunction::Avg,
                AggregateExpr::StddevPop { .. } => AggregateFunction::StddevPop,
                AggregateExpr::StddevSamp { .. } => AggregateFunction::StddevSamp,
                AggregateExpr::VariancePop { .. } => AggregateFunction::VariancePop,
                AggregateExpr::VarianceSamp { .. } => AggregateFunction::VarianceSamp,
                AggregateExpr::StringAgg { .. } => AggregateFunction::StringAgg,
                AggregateExpr::ArrayAgg { .. } => AggregateFunction::ArrayAgg,
                AggregateExpr::ApproxDistinct {
                    max_error: Some(error),
                    ..
                } => AggregateFunction::ApproxDistinctPrecision(
                    kaveon_core::HllSketch::precision_for_error(*error),
                ),
                AggregateExpr::ApproxDistinct { .. } => AggregateFunction::ApproxDistinct,
                AggregateExpr::ApproxPercentile { .. } => AggregateFunction::ApproxPercentile,
                AggregateExpr::ApproxMostFrequent { config, .. } => {
                    AggregateFunction::ApproxMostFrequent(*config)
                }
                AggregateExpr::ApproxDistinctState(_) => AggregateFunction::ApproxDistinctState,
                AggregateExpr::ApproxSet(_) => AggregateFunction::ApproxSet,
                AggregateExpr::MergeHll(_) => AggregateFunction::MergeHll,
                AggregateExpr::ColumnStatistics(_) => AggregateFunction::ColumnStatistics,
            };
            let argument = match aggregate.argument() {
                Expr::Star => None,
                expr => Some(expr.clone()),
            };
            let percentiles = match aggregate {
                AggregateExpr::ApproxPercentile { percentiles, .. } => Some(percentiles.clone()),
                _ => None,
            };
            let array_agg_order_by = match aggregate {
                AggregateExpr::ArrayAgg { order_by, .. } => {
                    let keys = order_by
                        .iter()
                        .map(|(expression, ascending, nulls_first)| SortSpec {
                            expression: expression.clone(),
                            ascending: *ascending,
                            nulls_first: *nulls_first,
                        })
                        .collect::<Vec<_>>();
                    (!keys.is_empty()).then_some(keys)
                }
                _ => None,
            };
            let argument = match aggregate {
                AggregateExpr::StringAgg {
                    expr, delimiter, ..
                } => Some(Expr::Function {
                    name: "STRING_AGG".into(),
                    args: vec![expr.clone(), delimiter.clone()],
                }),
                _ => argument,
            };
            let distinct = match aggregate {
                AggregateExpr::Count { distinct, .. }
                | AggregateExpr::Sum { distinct, .. }
                | AggregateExpr::Avg { distinct, .. }
                | AggregateExpr::StddevPop { distinct, .. }
                | AggregateExpr::StddevSamp { distinct, .. }
                | AggregateExpr::VariancePop { distinct, .. }
                | AggregateExpr::VarianceSamp { distinct, .. }
                | AggregateExpr::StringAgg { distinct, .. }
                | AggregateExpr::ArrayAgg { distinct, .. } => *distinct,
                _ => false,
            };
            AggregateSpec {
                function,
                argument,
                distinct,
                output: match aggregate {
                    AggregateExpr::ArrayAgg {
                        output_alias: Some(name),
                        ..
                    } => name.clone(),
                    AggregateExpr::ApproxMostFrequent { .. } => aggregate.output_name(),
                    _ => fragment_aggregate_output_name(
                        aggregate.written_name(),
                        &aggregate.arguments(),
                    ),
                },
                percentiles,
                string_agg_order_desc: match aggregate {
                    AggregateExpr::StringAgg { order_desc, .. } => *order_desc,
                    _ => None,
                },
                array_agg_order_by,
                array_agg_filter: match aggregate {
                    AggregateExpr::ArrayAgg { filter, .. } => filter.clone(),
                    _ => None,
                },
            }
        })
        .collect()
}

/// Whether anything in *plan* decides which rows come back, rather than only
/// how many.
///
/// A per-fragment LIMIT is exact when the answer does not depend on which
/// rows a worker happens to hold, and that is true only when nothing below
/// orders or ranks them. Sort is the obvious case; a window function ranks
/// within a partition and a set operation decides membership across inputs,
/// so each of those keeps the limit after the exchange.
///
/// Deliberately conservative: an unrecognised shape is treated as ordering,
/// because the cost of being wrong here is wrong rows, and the cost of being
/// cautious is the behaviour that was there before.
fn orders_rows(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Sort { .. } | LogicalPlan::Window { .. } => true,
        LogicalPlan::Intersect { .. } | LogicalPlan::Except { .. } => true,
        LogicalPlan::Scan { .. } | LogicalPlan::Unnest { .. } => false,
        other => other.inputs().iter().any(|input| orders_rows(input)),
    }
}

/// Small unordered LIMITs over a scan (with optional projection) can use a
/// matching scan batch size. The hint is deliberately not sent through a
/// filter, join, aggregate, window, or other shape: those may need substantial
/// input before a bounded result exists, and tiny batches can hurt them.
fn is_scan_projection(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Scan { .. } => true,
        LogicalPlan::Project { input, .. } => is_scan_projection(input),
        _ => false,
    }
}

fn sort_specs(order_by: &[OrderKey]) -> Vec<SortSpec> {
    order_by
        .iter()
        .map(|(expression, ascending, nulls_first)| SortSpec {
            // `ORDER BY COUNT(*) DESC` above an aggregate orders by the
            // aggregate's output column.
            expression: bind_aggregate_references(expression.clone()),
            ascending: *ascending,
            nulls_first: *nulls_first,
        })
        .collect()
}

fn fragment_join_type(join_type: JoinType) -> FragmentJoinType {
    match join_type {
        JoinType::Inner => FragmentJoinType::Inner,
        JoinType::Left => FragmentJoinType::Left,
        JoinType::Right => FragmentJoinType::Right,
        JoinType::Full => FragmentJoinType::Full,
        JoinType::Cross => FragmentJoinType::Cross,
    }
}

fn window_partition_columns(window_exprs: &[Expr]) -> Option<Vec<String>> {
    let mut shared = None;
    for expression in window_exprs {
        let Expr::WindowFunction { partition_by, .. } = expression else {
            return None;
        };
        let columns = partition_columns_for_window(partition_by)?;
        if columns.is_empty() {
            return None;
        }
        // Partition-key order does not change a window partition.  Normalize
        // it before comparing windows so `PARTITION BY a, b` and
        // `PARTITION BY b, a` can share one hash exchange.  Keeping a stable
        // order also ensures every worker hashes the same key tuple.
        let mut columns = columns;
        columns.sort();
        columns.dedup();
        if let Some(expected) = &shared {
            if expected != &columns {
                return None;
            }
        } else {
            shared = Some(columns);
        }
    }
    shared
}

/// Resolve window partition keys to the names available at the exchange
/// boundary.  Qualified names are normally safe to unqualify, but two
/// different relation qualifiers with the same leaf name are not: reducing
/// `left.id, right.id` to one `id` would make the hash exchange silently
/// ignore one of the keys.  Keep that shape on the conservative final-window
/// path until the exchange can carry qualified output identities.
fn partition_columns_for_window(partition_by: &[Expr]) -> Option<Vec<String>> {
    let mut qualifiers = HashMap::<String, BTreeSet<String>>::new();
    let mut columns = Vec::with_capacity(partition_by.len());
    for expression in partition_by {
        let original = match expression {
            Expr::Column(column) => column,
            _ => return None,
        };
        let column = expression_column(expression).ok()?;
        if let Some((qualifier, _)) = original.rsplit_once('.') {
            qualifiers
                .entry(column.clone())
                .or_default()
                .insert(qualifier.to_owned());
        }
        columns.push(column);
    }
    if qualifiers.values().any(|sources| sources.len() > 1) {
        return None;
    }
    columns.sort();
    columns.dedup();
    Some(columns)
}

struct StageGraphBuilder {
    worker_count: usize,
    exchange_partition_count: usize,
    scan_task_counts: BTreeMap<String, usize>,
    stages: Vec<StageFragment>,
    exchanges: Vec<ExchangeDescriptor>,
}

impl StageGraphBuilder {
    fn build(&mut self, plan: &LogicalPlan) -> Result<StageId> {
        match plan {
            LogicalPlan::Unnest { .. } => {
                let stage = self.add_exchange_stage("Unnest", BTreeMap::new(), 1, 0);
                Ok(stage)
            }
            LogicalPlan::Aggregate {
                input, group_by, ..
            } => {
                let source = self.build(input)?;
                let aggregate = physical_plan_tree(plan);
                self.wrap_stage(source, "PartialAggregate", aggregate.attributes.clone());
                let keys = group_by
                    .iter()
                    .map(expression_column)
                    .collect::<Result<Vec<_>>>()?;
                let partitioning = if keys.is_empty() {
                    Partitioning::Single
                } else {
                    Partitioning::Hash {
                        columns: keys,
                        partition_count: self.exchange_partition_count,
                    }
                };
                let task_count = match &partitioning {
                    Partitioning::Single => 1,
                    _ => self.exchange_partition_count,
                };
                let target =
                    self.add_exchange_stage("FinalAggregate", aggregate.attributes, task_count, 1);
                self.add_exchange(source, target, partitioning);
                Ok(target)
            }
            LogicalPlan::Limit { .. } if plan.top_n().is_some() => {
                let shape = plan.top_n().expect("matched above");
                let source = self.build(shape.input)?;
                let top_n = physical_plan_tree(plan);
                self.wrap_stage(source, "PartialTopN", top_n.attributes.clone());
                let target = self.add_exchange_stage("FinalTopN", top_n.attributes, 1, 1);
                self.add_exchange(source, target, Partitioning::Single);
                Ok(target)
            }
            LogicalPlan::Sort { input, .. } | LogicalPlan::Limit { input, .. } => {
                let source = self.build(input)?;
                if matches!(plan, LogicalPlan::Limit { count, .. } if *count > 0 && *count <= 8_192)
                    && is_scan_projection(input)
                    && let Some(stage) = self.stages.iter_mut().find(|stage| stage.id == source)
                {
                    // For a small unordered preview, any source partition
                    // can supply the required rows. One scan task avoids
                    // reading a first batch from every worker; the limit is
                    // still enforced after exchange.
                    stage.task_count = 1;
                }
                let physical = physical_plan_tree(plan);
                let operator = if matches!(plan, LogicalPlan::Sort { .. }) {
                    "FinalSort"
                } else {
                    "FinalLimit"
                };
                let target = self.add_exchange_stage(operator, physical.attributes, 1, 1);
                self.add_exchange(source, target, Partitioning::Single);
                Ok(target)
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                condition,
                distribution,
                ..
            } => {
                let lateral_left = *join_type == JoinType::Left
                    && matches!(condition, Some(Expr::Literal(ScalarValue::Bool(true))));
                if ((*join_type == JoinType::Cross && condition.is_none()) || lateral_left)
                    && let LogicalPlan::Unnest { expressions, .. } = right.as_ref()
                    && expressions.iter().any(expression_contains_column)
                {
                    let source = self.build(left)?;
                    let physical = physical_plan_tree(plan);
                    self.wrap_stage(source, "LateralUnnest", physical.attributes);
                    return Ok(source);
                }
                let left_stage = self.build(left)?;
                let right_stage = self.build(right)?;
                let join = physical_plan_tree(plan);
                if *distribution == JoinDistribution::BroadcastRight {
                    self.wrap_stage(left_stage, "BroadcastHashJoin", join.attributes.clone());
                    self.add_exchange(right_stage, left_stage, Partitioning::Broadcast);
                    return Ok(left_stage);
                }
                let target;
                if *join_type == JoinType::Cross {
                    target = self.add_exchange_stage(
                        "PartitionedHashJoin",
                        join.attributes.clone(),
                        self.worker_count,
                        2,
                    );
                    self.add_exchange(
                        left_stage,
                        target,
                        Partitioning::RoundRobin {
                            partition_count: self.worker_count,
                        },
                    );
                    self.add_exchange(right_stage, target, Partitioning::Broadcast);
                } else {
                    let (keys, residual) = join_keys_and_residual(condition.as_ref())?;
                    if keys.is_empty() && residual.is_some() {
                        self.wrap_stage(left_stage, "BroadcastHashJoin", join.attributes);
                        self.add_exchange(right_stage, left_stage, Partitioning::Broadcast);
                        return Ok(left_stage);
                    }
                    if keys.is_empty() {
                        return Err(KaveonError::Execution(
                            "distributed non-cross joins require equality keys".into(),
                        ));
                    }
                    let (left_keys, right_keys): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
                    target = self.add_exchange_stage(
                        "PartitionedHashJoin",
                        join.attributes.clone(),
                        self.worker_count,
                        2,
                    );
                    self.add_exchange(
                        left_stage,
                        target,
                        Partitioning::Hash {
                            columns: left_keys,
                            partition_count: self.worker_count,
                        },
                    );
                    self.add_exchange(
                        right_stage,
                        target,
                        Partitioning::Hash {
                            columns: right_keys,
                            partition_count: self.worker_count,
                        },
                    );
                }
                Ok(target)
            }
            LogicalPlan::Offset { input, .. } => {
                let source = self.build(input)?;
                let physical = physical_plan_tree(plan);
                let target = self.add_exchange_stage("FinalOffset", physical.attributes, 1, 1);
                self.add_exchange(source, target, Partitioning::Single);
                Ok(target)
            }
            LogicalPlan::Distinct { input } => {
                let source = self.build(input)?;
                let physical = physical_plan_tree(plan);
                // Equal rows hash alike, so DISTINCT over named columns
                // spreads across the workers; each partition then holds a
                // disjoint share of the distinct rows and never waits on a
                // single final task.
                match distinct_partition_columns(input) {
                    Some(columns) => {
                        let target = self.add_exchange_stage(
                            "PartitionedDistinct",
                            physical.attributes,
                            self.worker_count,
                            1,
                        );
                        self.add_exchange(
                            source,
                            target,
                            Partitioning::Hash {
                                columns,
                                partition_count: self.worker_count,
                            },
                        );
                        Ok(target)
                    }
                    None => {
                        let target =
                            self.add_exchange_stage("FinalDistinct", physical.attributes, 1, 1);
                        self.add_exchange(source, target, Partitioning::Single);
                        Ok(target)
                    }
                }
            }
            LogicalPlan::Union { inputs, all } => {
                let mut stages = Vec::new();
                for input in inputs {
                    stages.push(self.build(input)?);
                }
                let physical = physical_plan_tree(plan);
                let partitioning = if *all {
                    Partitioning::RoundRobin {
                        partition_count: self.worker_count,
                    }
                } else {
                    union_partitioning(inputs, self.exchange_partition_count)
                        .unwrap_or(Partitioning::Single)
                };
                // Hash partitioning can use the independently configured
                // exchange partition count. The target must have one task
                // for every output partition, or uploads for the remaining
                // partitions have no destination.
                let task_count = match &partitioning {
                    Partitioning::Single => 1,
                    Partitioning::RoundRobin { partition_count }
                    | Partitioning::Hash {
                        partition_count, ..
                    } => *partition_count,
                    Partitioning::Broadcast => self.worker_count,
                };
                let target =
                    self.add_exchange_stage("Union", physical.attributes, task_count, stages.len());
                for stage in stages {
                    self.add_exchange(stage, target, partitioning.clone());
                }
                Ok(target)
            }
            LogicalPlan::Window {
                input,
                window_exprs,
            } => {
                let source = self.build(input)?;
                let physical = physical_plan_tree(plan);
                // A window with a shared PARTITION BY can execute one whole
                // partition on one worker. Keep unpartitioned windows and
                // mixed partition specifications gathered, because splitting
                // those would change global ordering or produce incomplete
                // frames.
                if let Some(columns) = window_partition_columns(window_exprs) {
                    let target = self.add_exchange_stage(
                        "PartitionedWindow",
                        physical.attributes,
                        self.worker_count,
                        1,
                    );
                    self.add_exchange(
                        source,
                        target,
                        Partitioning::Hash {
                            columns,
                            partition_count: self.worker_count,
                        },
                    );
                    Ok(target)
                } else {
                    let target = self.add_exchange_stage("FinalWindow", physical.attributes, 1, 1);
                    self.add_exchange(source, target, Partitioning::Single);
                    Ok(target)
                }
            }
            LogicalPlan::Intersect { left, right, .. }
            | LogicalPlan::Except { left, right, .. } => {
                let left_stage = self.build(left)?;
                let right_stage = self.build(right)?;
                let physical = physical_plan_tree(plan);
                let operator = if matches!(plan, LogicalPlan::Intersect { .. }) {
                    "Intersect"
                } else {
                    "Except"
                };
                // Set operations can run independently per partition when
                // both sides expose the same named projected columns.  A
                // shared hash exchange keeps equal rows together, so this
                // preserves DISTINCT and ALL semantics while avoiding a
                // coordinator-only set operation.  Mismatched aliases and
                // SELECT * keep the conservative single-task path because
                // their output identity is not safely known.
                let partitioning =
                    set_operation_partitioning(left, right, self.exchange_partition_count)
                        .unwrap_or(Partitioning::Single);
                let task_count = match partitioning {
                    Partitioning::Single => 1,
                    _ => self.exchange_partition_count,
                };
                let target = self.add_exchange_stage(operator, physical.attributes, task_count, 2);
                self.add_exchange(left_stage, target, partitioning.clone());
                self.add_exchange(right_stage, target, partitioning);
                Ok(target)
            }
            LogicalPlan::Filter { input, .. } | LogicalPlan::Project { input, .. } => {
                let stage = self.build(input)?;
                let physical = physical_plan_tree(plan);
                let operator = physical.operator;
                self.wrap_stage(stage, &operator, physical.attributes);
                Ok(stage)
            }
            LogicalPlan::Scan { table, .. } => {
                let task_count = self
                    .scan_task_counts
                    .get(table)
                    .copied()
                    .filter(|count| *count > 0)
                    .unwrap_or(self.worker_count);
                Ok(self.add_stage(plan, task_count))
            }
            LogicalPlan::SemiJoin {
                left,
                right,
                left_key,
                right_key,
                ..
            }
            | LogicalPlan::AntiJoin {
                left,
                right,
                left_key,
                right_key,
                ..
            } => {
                let left_stage = self.build(left)?;
                let right_stage = self.build(right)?;
                let physical = physical_plan_tree(plan);
                let null_aware = matches!(
                    plan,
                    LogicalPlan::AntiJoin {
                        null_aware: true,
                        ..
                    }
                );
                if null_aware {
                    self.wrap_stage(left_stage, "BroadcastSemiJoin", physical.attributes);
                    self.add_exchange(right_stage, left_stage, Partitioning::Broadcast);
                    return Ok(left_stage);
                }
                let (Some(left_column), Some(right_column)) = (
                    semijoin_key_column(left, left_key),
                    semijoin_key_column(right, right_key),
                ) else {
                    self.wrap_stage(left_stage, "BroadcastSemiJoin", physical.attributes);
                    self.add_exchange(right_stage, left_stage, Partitioning::Broadcast);
                    return Ok(left_stage);
                };
                let operator = if matches!(plan, LogicalPlan::SemiJoin { .. }) {
                    "PartitionedSemiJoin"
                } else {
                    "PartitionedAntiJoin"
                };
                let target = self.add_exchange_stage(
                    operator,
                    physical.attributes,
                    self.exchange_partition_count,
                    2,
                );
                self.add_exchange(
                    left_stage,
                    target,
                    Partitioning::Hash {
                        columns: vec![left_column],
                        partition_count: self.exchange_partition_count,
                    },
                );
                // SQL NOT IN is null-aware: a NULL anywhere in the build
                // input makes every non-matching probe UNKNOWN. Hashing the
                // build side would send that NULL to one task only, allowing
                // other tasks to incorrectly emit non-matches. Broadcast the
                // build for anti joins so every task observes the complete
                // three-valued input. Semi joins retain the distributed hash
                // path.
                let right_partitioning = if matches!(plan, LogicalPlan::AntiJoin { .. }) {
                    Partitioning::Broadcast
                } else {
                    Partitioning::Hash {
                        columns: vec![right_column],
                        partition_count: self.exchange_partition_count,
                    }
                };
                self.add_exchange(right_stage, target, right_partitioning);
                Ok(target)
            }
        }
    }

    fn add_stage(&mut self, plan: &LogicalPlan, task_count: usize) -> StageId {
        let id = StageId(self.stages.len() as u32);
        self.stages.push(StageFragment {
            id,
            task_count,
            plan: physical_plan_tree(plan),
        });
        id
    }

    fn wrap_stage(&mut self, stage: StageId, operator: &str, attributes: BTreeMap<String, String>) {
        if let Some(fragment) = self.stages.iter_mut().find(|fragment| fragment.id == stage) {
            let child = std::mem::replace(
                &mut fragment.plan,
                kaveon_core::PlanNode::new(0, kaveon_core::PlanPhase::Physical, operator),
            );
            fragment.plan.attributes = attributes;
            fragment.plan.children.push(child);
        }
    }

    fn add_exchange_stage(
        &mut self,
        operator: &str,
        attributes: BTreeMap<String, String>,
        task_count: usize,
        input_count: usize,
    ) -> StageId {
        let id = StageId(self.stages.len() as u32);
        let mut plan = kaveon_core::PlanNode::new(0, kaveon_core::PlanPhase::Physical, operator);
        plan.attributes = attributes;
        for input in 0..input_count {
            let mut exchange = kaveon_core::PlanNode::new(
                input as u32 + 1,
                kaveon_core::PlanPhase::Physical,
                "ExchangeInput",
            );
            exchange
                .attributes
                .insert("input".into(), input.to_string());
            plan.children.push(exchange);
        }
        self.stages.push(StageFragment {
            id,
            task_count,
            plan,
        });
        id
    }

    fn add_exchange(&mut self, source: StageId, target: StageId, partitioning: Partitioning) {
        let ordinal = self.exchanges.len();
        self.exchanges.push(ExchangeDescriptor {
            id: ExchangeId(format!("exchange-{}-{}-{ordinal}", source.0, target.0)),
            source_stage: source,
            target_stage: target,
            partitioning,
        });
    }
}

fn expression_column(expression: &Expr) -> Result<String> {
    match expression {
        Expr::Column(column) => Ok(unqualify(column)),
        _ => Err(KaveonError::Execution(
            "distributed partition keys must be column references".into(),
        )),
    }
}

/// The binder uses `Column("*")` as a positional marker when a correlated
/// EXISTS subquery projects its join key first. Resolve that marker before
/// choosing a hash exchange; unresolved expressions retain the broadcast
/// fallback rather than producing an invalid exchange key.
fn semijoin_key_column(plan: &LogicalPlan, key: &Expr) -> Option<String> {
    if !matches!(key, Expr::Column(name) if name == "*") {
        return expression_column(key).ok();
    }
    match plan {
        LogicalPlan::Project { input: _, columns } => {
            columns.first().and_then(|column| match column {
                Expr::Column(name) => Some(name.clone()),
                Expr::Alias { expr, .. } => expression_column(expr).ok(),
                _ => None,
            })
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Sort { input, .. } => semijoin_key_column(input, key),
        _ => None,
    }
}

fn semi_join_attributes(
    left_key: &Expr,
    right_key: &Expr,
    residual: Option<&Expr>,
) -> BTreeMap<String, String> {
    let mut attributes = BTreeMap::from([
        ("left_key".to_owned(), format!("{left_key:?}")),
        ("right_key".to_owned(), format!("{right_key:?}")),
    ]);
    if let Some(residual) = residual {
        attributes.insert("residual".to_owned(), format!("{residual:?}"));
    }
    attributes
}

fn build_plan_tree(
    plan: &LogicalPlan,
    next_id: &mut u32,
    phase: kaveon_core::PlanPhase,
) -> kaveon_core::PlanNode {
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    if phase == kaveon_core::PlanPhase::Physical
        && let Some(top_n) = plan.top_n()
    {
        let mut node = kaveon_core::PlanNode::new(id, phase, "TopN");
        node.attributes = BTreeMap::from([
            ("rows".to_owned(), top_n.fetch.to_string()),
            ("order_by".to_owned(), format!("{:?}", top_n.order_by)),
        ]);
        if top_n.skip > 0 {
            node.attributes
                .insert("skip".to_owned(), top_n.skip.to_string());
        }
        node.children
            .push(build_plan_tree(top_n.input, next_id, phase));
        return node;
    }
    let (operator, attributes, input) = match plan {
        LogicalPlan::Scan { table, columns, .. } => {
            let mut attributes = BTreeMap::from([("table".to_owned(), table.clone())]);
            if let Some(columns) = columns {
                attributes.insert("columns".to_owned(), columns.join(", "));
            }
            ("Scan", attributes, None)
        }
        LogicalPlan::Join {
            join_type,
            condition,
            distribution,
            ..
        } => (
            "Join",
            BTreeMap::from([
                ("type".to_owned(), format!("{join_type:?}")),
                ("condition".to_owned(), format!("{condition:?}")),
                // Keep the optimizer's chosen data movement visible in the
                // physical plan. Without this, a distributed regression can
                // look like an unexplained scan even when the join was
                // repartitioned instead of broadcasting its bounded build.
                ("distribution".to_owned(), format!("{distribution:?}")),
            ]),
            None,
        ),
        LogicalPlan::Filter { input, predicate } => (
            "Filter",
            BTreeMap::from([("predicate".to_owned(), format!("{predicate:?}"))]),
            Some(input.as_ref()),
        ),
        LogicalPlan::Project { input, columns } => (
            "Project",
            BTreeMap::from([("expressions".to_owned(), format!("{columns:?}"))]),
            Some(input.as_ref()),
        ),
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => (
            "Aggregate",
            BTreeMap::from([
                ("group_by".to_owned(), format!("{group_by:?}")),
                ("aggregates".to_owned(), format!("{aggregates:?}")),
            ]),
            Some(input.as_ref()),
        ),
        LogicalPlan::Sort { input, order_by } => (
            "Sort",
            BTreeMap::from([("order_by".to_owned(), format!("{order_by:?}"))]),
            Some(input.as_ref()),
        ),
        LogicalPlan::Limit { input, count } => (
            "Limit",
            BTreeMap::from([("rows".to_owned(), count.to_string())]),
            Some(input.as_ref()),
        ),
        LogicalPlan::Offset { input, count } => (
            "Offset",
            BTreeMap::from([("rows".to_owned(), count.to_string())]),
            Some(input.as_ref()),
        ),
        LogicalPlan::Distinct { input } => ("Distinct", BTreeMap::new(), Some(input.as_ref())),
        LogicalPlan::Window { input, .. } => ("Window", BTreeMap::new(), Some(input.as_ref())),
        LogicalPlan::Unnest {
            expressions,
            columns,
            with_ordinality,
            ordinality_column,
            ordinality_start,
        } => (
            "Unnest",
            BTreeMap::from([
                ("expressions".to_owned(), format!("{expressions:?}")),
                ("columns".to_owned(), format!("{columns:?}")),
                ("with_ordinality".to_owned(), with_ordinality.to_string()),
                ("ordinality_column".to_owned(), ordinality_column.clone()),
                ("ordinality_start".to_owned(), ordinality_start.to_string()),
            ]),
            None,
        ),
        LogicalPlan::Union { .. } => ("Union", BTreeMap::new(), None),
        LogicalPlan::Intersect { .. } => ("Intersect", BTreeMap::new(), None),
        LogicalPlan::Except { .. } => ("Except", BTreeMap::new(), None),
        LogicalPlan::SemiJoin {
            left_key,
            right_key,
            residual,
            ..
        } => (
            "SemiJoin",
            semi_join_attributes(left_key, right_key, residual.as_ref()),
            None,
        ),
        LogicalPlan::AntiJoin {
            left_key,
            right_key,
            residual,
            ..
        } => (
            "AntiJoin",
            semi_join_attributes(left_key, right_key, residual.as_ref()),
            None,
        ),
    };
    let mut node = kaveon_core::PlanNode::new(id, phase, operator);
    node.attributes = attributes;
    if let Some(input) = input {
        node.children.push(build_plan_tree(input, next_id, phase));
    } else if let LogicalPlan::Join { left, right, .. }
    | LogicalPlan::Intersect { left, right, .. }
    | LogicalPlan::Except { left, right, .. } = plan
    {
        node.children.push(build_plan_tree(left, next_id, phase));
        node.children.push(build_plan_tree(right, next_id, phase));
    } else if let LogicalPlan::SemiJoin { left, right, .. }
    | LogicalPlan::AntiJoin { left, right, .. } = plan
    {
        node.children.push(build_plan_tree(left, next_id, phase));
        node.children.push(build_plan_tree(right, next_id, phase));
    } else if let LogicalPlan::Union { inputs, .. } = plan {
        for input in inputs {
            node.children.push(build_plan_tree(input, next_id, phase));
        }
    }
    node
}

fn plan_query_inner(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    partition: Option<ScanPartition>,
    memory: Option<&QueryMemoryPool>,
    pins: &SourcePins,
) -> Result<PlannedQuery> {
    plan_query_with_predicate(plan, catalog, None, partition, memory, pins)
}

/// Count the files planning left out of a pinned listing on the strength
/// of the table's statistics: on the whole scan, once, not per partition.
fn report_skipped_files(
    metrics: &kaveon_storage::ScanMetrics,
    pins: &SourcePins,
    path: &str,
    partition: Option<ScanPartition>,
) {
    if partition.is_none()
        && let Some(skipped) = pins.files_skipped.get(path)
    {
        metrics.files_skipped(*skipped);
    }
}

fn plan_query_with_predicate(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    storage_predicate: Option<&kaveon_core::StoragePredicate>,
    partition: Option<ScanPartition>,
    memory: Option<&QueryMemoryPool>,
    pins: &SourcePins,
) -> Result<PlannedQuery> {
    match plan {
        LogicalPlan::Unnest {
            expressions,
            columns,
            with_ordinality,
            ordinality_column,
            ordinality_start,
        } => Ok(PlannedQuery {
            operator: Box::new(kaveon_exec::unnest::UnnestOperator::new(
                expressions,
                columns.clone(),
                *with_ordinality,
                ordinality_column.clone(),
                *ordinality_start,
            )?),
            scan_metrics: Vec::new(),
        }),
        LogicalPlan::Scan { table, columns, .. } => {
            let reference = TableReference::parse(table);
            let resolved = catalog.resolve_table(&reference)?;
            let path = resolved.full_path();

            let (source, scan_metrics): (Box<dyn BatchSource>, _) = match resolved.table.format {
                DataFormat::Parquet => {
                    // The catalog's schema types the partition columns of a
                    // directory table; every Parquet reader takes it.
                    let catalog_schema = Arc::clone(&resolved.table.arrow_schema);
                    if partition.is_none() && matches!(resolved.storage, StorageType::Local { .. })
                    {
                        let readers = local_parquet_scan_readers(
                            columns.as_deref(),
                            &catalog_schema,
                            memory,
                        )?;
                        if readers > 1
                            && let Some(scan_path) = local_single_parquet_scan_path(&path)?
                            && let Some((source, metrics)) = plan_local_parquet_parallel_scan(
                                &scan_path,
                                Arc::clone(&catalog_schema),
                                columns.as_deref(),
                                storage_predicate,
                                readers,
                                memory,
                            )?
                        {
                            return Ok(PlannedQuery {
                                operator: Box::new(ScanOperator::new(source, columns.as_deref())?),
                                scan_metrics: vec![metrics],
                            });
                        }
                    }
                    // A directory table planning already listed is read at
                    // that listing; every other location is probed by the
                    // reader itself (one object, or a directory listed now).
                    if let Some(listing) = pins.parquet_directories.get(&path)
                        && (path.starts_with("s3://") || path.starts_with("abfss://"))
                    {
                        let mut reader = ObjectDirectoryReader::from_uri(&path)?
                            .with_listing(Arc::clone(listing))
                            .with_catalog_schema(catalog_schema);
                        if let Some(cols) = columns {
                            reader = reader.with_columns(cols.clone());
                        }
                        if let Some(predicate) = storage_predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(partition) = partition {
                            reader = reader.with_partition(partition);
                        }
                        let source = reader.read_blocking().map_err(|error| {
                            KaveonError::Execution(format!("failed to open '{path}': {error}"))
                        })?;
                        let metrics = source.metrics();
                        report_skipped_files(&metrics, pins, &path, partition);
                        return Ok(PlannedQuery {
                            operator: Box::new(ScanOperator::new(
                                Box::new(source),
                                columns.as_deref(),
                            )?),
                            scan_metrics: vec![metrics],
                        });
                    }
                    if path.starts_with("s3://") {
                        let mut reader = ObjectParquetReader::from_uri(&path)?
                            .with_catalog_schema(catalog_schema);
                        if let Some(cols) = columns {
                            reader = reader.with_columns(cols.clone());
                        }
                        if let Some(predicate) = storage_predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(partition) = partition {
                            reader = reader.with_partition(partition);
                        }
                        let source = reader.read_blocking()?;
                        let metrics = source.metrics();
                        return Ok(PlannedQuery {
                            operator: Box::new(ScanOperator::new(
                                Box::new(source),
                                columns.as_deref(),
                            )?),
                            scan_metrics: vec![metrics],
                        });
                    }
                    if path.starts_with("abfss://") {
                        let mut reader = AdlsParquetReader::from_abfss_uri(&path)?
                            .with_catalog_schema(catalog_schema);
                        if let Some(cols) = columns {
                            reader = reader.with_columns(cols.clone());
                        }
                        if let Some(predicate) = storage_predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(partition) = partition {
                            reader = reader.with_partition(partition);
                        }
                        let source = reader.read_blocking().map_err(|error| {
                            KaveonError::Execution(format!("failed to open '{path}': {error}"))
                        })?;
                        let metrics = source.metrics();
                        return Ok(PlannedQuery {
                            operator: Box::new(ScanOperator::new(
                                Box::new(source),
                                columns.as_deref(),
                            )?),
                            scan_metrics: vec![metrics],
                        });
                    }
                    let mut reader = ParquetReader::new(&path).with_catalog_schema(catalog_schema);
                    if let Some(listing) = pins.parquet_directories.get(&path) {
                        reader = reader.with_listing(Arc::clone(listing));
                    }
                    if let Some(cols) = columns {
                        reader = reader.with_columns(cols.clone());
                    }
                    if let Some(predicate) = storage_predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if let Some(partition) = partition {
                        reader = reader.with_partition(partition);
                    }
                    let source = reader.read().map_err(|e| {
                        KaveonError::Execution(format!("failed to open '{path}': {e}"))
                    })?;
                    let metrics = source.metrics();
                    report_skipped_files(&metrics, pins, &path, partition);
                    (Box::new(source), vec![metrics])
                }
                DataFormat::Delta => {
                    if path.starts_with("abfss://") || path.starts_with("s3://") {
                        let mut reader = ObjectDeltaReader::from_uri(&path)?;
                        if let Some(predicate) = storage_predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(cols) = columns {
                            reader = reader.with_columns(cols.clone());
                        }
                        if let Some(partition) = partition {
                            reader = reader.with_partition(partition);
                        }
                        let source = reader.read_blocking()?;
                        let metrics = source.metrics();
                        return Ok(PlannedQuery {
                            operator: Box::new(ScanOperator::new(
                                Box::new(source),
                                columns.as_deref(),
                            )?),
                            scan_metrics: vec![metrics],
                        });
                    }
                    if partition.is_none() && matches!(resolved.storage, StorageType::Local { .. })
                    {
                        let readers = local_delta_parallel_readers(memory)?;
                        if readers > 1
                            && let Some((source, metrics)) = plan_local_delta_parallel_scan(
                                &path,
                                Arc::clone(&resolved.table.arrow_schema),
                                columns.as_deref(),
                                storage_predicate,
                                readers,
                                memory,
                                pins.delta_versions.get(&path).copied(),
                            )?
                        {
                            return Ok(PlannedQuery {
                                operator: Box::new(ScanOperator::new(source, columns.as_deref())?),
                                scan_metrics: vec![metrics],
                            });
                        }
                    }
                    let mut reader = DeltaTableReader::new(&path);
                    if let Some(predicate) = storage_predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if let Some(cols) = columns {
                        reader = reader.with_columns(cols.clone());
                    }
                    if let Some(partition) = partition {
                        reader = reader.with_partition(partition);
                    }
                    let source = reader.read().map_err(|e| {
                        KaveonError::Execution(format!("failed to open '{path}': {e}"))
                    })?;
                    let metrics = source.metrics();
                    (Box::new(source), vec![metrics])
                }
                DataFormat::Iceberg => {
                    let mut reader = kaveon_storage::IcebergReader::new(&path);
                    if let Some(columns) = columns {
                        reader = reader.with_columns(columns.clone());
                    }
                    if let Some(predicate) = storage_predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if let Some(partition) = partition {
                        reader = reader.with_partition(partition);
                    }
                    let source = reader.read_blocking()?;
                    let metrics = source.metrics();
                    (Box::new(source), vec![metrics])
                }
            };
            let scan = ScanOperator::new(source, columns.as_deref())?;
            Ok(PlannedQuery {
                operator: Box::new(scan),
                scan_metrics,
            })
        }

        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            assert_single_match,
            ..
        } => {
            let lateral_left = *join_type == JoinType::Left
                && matches!(condition, Some(Expr::Literal(ScalarValue::Bool(true))));
            if ((*join_type == JoinType::Cross && condition.is_none()) || lateral_left)
                && let LogicalPlan::Unnest {
                    expressions,
                    columns,
                    with_ordinality,
                    ordinality_column,
                    ordinality_start,
                } = right.as_ref()
                && expressions
                    .iter()
                    .any(kaveon_core::expression_contains_column)
            {
                let left = plan_query_inner(left, catalog, partition, memory, pins)?;
                let operator = kaveon_exec::lateral_unnest::LateralUnnestOperator::new(
                    left.operator,
                    expressions.clone(),
                    columns.clone(),
                    *with_ordinality,
                    ordinality_column.clone(),
                    *ordinality_start,
                    lateral_left,
                )?;
                return Ok(PlannedQuery {
                    operator: Box::new(operator),
                    scan_metrics: left.scan_metrics,
                });
            }
            let left_qualifier = relation_qualifier(left);
            let right_qualifier = relation_qualifier(right);
            let left = plan_query_inner(left, catalog, partition, memory, pins)?;
            let right = plan_query_inner(right, catalog, partition, memory, pins)?;
            let (keys, residual) = join_keys_and_residual(condition.as_ref())?;
            let mut scan_metrics = left.scan_metrics;
            scan_metrics.extend(right.scan_metrics);
            Ok(PlannedQuery {
                operator:
                    kaveon_exec::partitioned::hash_join_with_residual_and_assert_single_match(
                        left.operator,
                        right.operator,
                        physical_join_type(*join_type),
                        keys,
                        left_qualifier.as_deref(),
                        right_qualifier.as_deref(),
                        residual,
                        memory
                            .map(|memory| memory.operator("hash-join"))
                            .transpose()?,
                        *assert_single_match,
                    )?,
                scan_metrics,
            })
        }

        LogicalPlan::Filter { input, predicate } => {
            // HAVING: the filter sits on the aggregate's output, where
            // SUM(x) is a column named as the node-local aggregate names
            // it (`count_*`, not the fragment's `count_star`), and nothing
            // about it reaches the scan.
            let over_aggregate = matches!(input.as_ref(), LogicalPlan::Aggregate { .. });
            let predicate = if over_aggregate {
                bind_aggregate_references_as(predicate.clone(), agg_output_name)
            } else {
                predicate.clone()
            };
            let pushed = if over_aggregate {
                None
            } else {
                to_storage_predicate(&predicate)
            };
            let planned = plan_query_with_predicate(
                input,
                catalog,
                pushed.as_ref(),
                partition,
                memory,
                pins,
            )?;
            let mut operator = FilterOperator::new(planned.operator, predicate);
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("filter")?);
            }
            Ok(PlannedQuery {
                operator: Box::new(operator),
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Project { input, columns } => {
            let planned = plan_query_inner(input, catalog, partition, memory, pins)?;

            let has_star = columns.iter().any(|e| matches!(e, Expr::Star));
            if has_star {
                return Ok(planned);
            }

            let exprs: Vec<Expr> = columns
                .iter()
                .map(|expression| bind_aggregate_references_as(expression.clone(), agg_output_name))
                .collect();

            let mut operator = ProjectOperator::new(planned.operator, exprs)?;
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("project")?);
            }
            Ok(PlannedQuery {
                operator: Box::new(operator),
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            if group_by.is_empty()
                && !aggregates.is_empty()
                && aggregates.iter().all(|aggregate| {
                    matches!(
                        aggregate,
                        AggregateExpr::Count {
                            expr: Expr::Star,
                            distinct: false
                        }
                    )
                })
                && let LogicalPlan::Scan { table, columns, .. } = input.as_ref()
                && partition.is_none()
                && storage_predicate.is_none()
                && let Some(operator) = kaveon_exec::metadata_count::MetadataCount::try_new(
                    catalog,
                    table,
                    columns.as_deref(),
                    aggregates.len(),
                    memory
                        .map(|pool| pool.operator("metadata-count"))
                        .transpose()?,
                )?
            {
                return Ok(PlannedQuery {
                    operator: Box::new(operator),
                    scan_metrics: Vec::new(),
                });
            }
            let local_delta_readers = local_delta_parallel_readers(memory)?;
            // A WHERE filter directly above a Delta scan normally keeps the
            // aggregate on the generic path. If complete per-file stats prove
            // the filter true for every row in this pinned snapshot, the
            // filter is redundant and the specialized grouped scan remains
            // semantically equivalent.
            let proven_filter_input = if storage_predicate.is_none()
                && partition.is_none()
                && let LogicalPlan::Filter {
                    input: filter_input,
                    predicate,
                } = input.as_ref()
                && matches!(filter_input.as_ref(), LogicalPlan::Scan { .. })
                && delta_filter_is_proven_true(filter_input, predicate, catalog, pins)?
            {
                Some(filter_input.as_ref())
            } else {
                None
            };
            let narrowed_direct_input = proven_filter_input
                .map(|proven_filter_input| {
                    direct_delta_aggregate_scan_projection(
                        proven_filter_input,
                        group_by,
                        aggregates,
                        catalog,
                    )
                })
                .transpose()?
                .flatten();
            let direct_delta_input = narrowed_direct_input
                .as_ref()
                .or(proven_filter_input)
                .unwrap_or(input.as_ref());
            let mut used_parallel_delta_read = false;
            let planned = if storage_predicate.is_none() && partition.is_none() {
                match plan_direct_local_delta_aggregate_scan(
                    direct_delta_input,
                    group_by,
                    aggregates,
                    catalog,
                    pins,
                    memory,
                    local_delta_readers,
                )? {
                    Some((planned, parallel_read)) => {
                        used_parallel_delta_read = parallel_read;
                        planned
                    }
                    None => plan_query_inner(input, catalog, partition, memory, pins)?,
                }
            } else {
                plan_query_inner(input, catalog, partition, memory, pins)?
            };

            let group_cols: Vec<String> = group_by
                .iter()
                .map(|e| match e {
                    Expr::Column(name) => resolve_column_name(planned.operator.schema(), name),
                    _ => Err(KaveonError::Execution(
                        "only column references supported in GROUP BY".into(),
                    )),
                })
                .collect::<Result<_>>()?;

            let agg_exprs: Vec<AggExpr> = aggregates
                .iter()
                .map(|aggregate| logical_agg_to_exec(aggregate, planned.operator.schema()))
                .collect::<Result<_>>()?;

            let parallelism = kaveon_exec::local_parallel::query_parallelism(memory)?;
            // Parallel partials account through the query pool; without one
            // (embedded and test plans) the aggregate runs serially. The
            // direct Delta reader path keeps serial aggregation by default;
            // its separate opt-in enables partial aggregation over the
            // bounded reader output.
            // Completion-order merging reorders batches before lossy compression.
            let histogram = agg_exprs.iter().any(|agg| {
                agg.func == AggFunc::MultimapAgg
                    && planned
                        .operator
                        .schema()
                        .field_with_name(&agg.column)
                        .is_ok_and(|f| kaveon_exec::aggregate::is_histogram_pair(f.data_type()))
            });
            let parallel_delta_aggregate =
                !used_parallel_delta_read || local_delta_parallel_aggregation_enabled()?;
            let operator = if let Some(pool) =
                memory.filter(|_| parallelism > 1 && parallel_delta_aggregate && !histogram)
            {
                parallel_partial_aggregate(
                    planned.operator,
                    group_cols,
                    agg_exprs,
                    pool.clone(),
                    parallelism,
                )?
            } else {
                kaveon_exec::partitioned::hash_aggregate(
                    planned.operator,
                    group_cols,
                    agg_exprs,
                    memory
                        .map(|memory| memory.operator("hash-aggregate"))
                        .transpose()?,
                )?
            };
            Ok(PlannedQuery {
                operator,
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Sort { input, order_by } => {
            let planned = plan_query_inner(input, catalog, partition, memory, pins)?;
            let sort_exprs = order_by
                .iter()
                .map(|(expr, ascending, nulls_first)| {
                    SortExpr::new(expr.clone(), *ascending).with_nulls_first(*nulls_first)
                })
                .collect();
            Ok(PlannedQuery {
                operator: kaveon_exec::partitioned::sort_operator(
                    planned.operator,
                    sort_exprs,
                    memory.map(|memory| memory.operator("sort")).transpose()?,
                )?,
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Limit { input, count } => {
            if let Some(top_n) = plan.top_n() {
                let planned = plan_query_inner(top_n.input, catalog, partition, memory, pins)?;
                let sort_exprs = top_n
                    .order_by
                    .iter()
                    .map(|(expr, ascending, nulls_first)| {
                        SortExpr::new(expr.clone(), *ascending).with_nulls_first(*nulls_first)
                    })
                    .collect();
                let retained = kaveon_exec::partitioned::top_n_operator(
                    planned.operator,
                    sort_exprs,
                    top_n.retained(),
                    memory.map(|memory| memory.operator("topn")).transpose()?,
                )?;
                return Ok(PlannedQuery {
                    operator: if top_n.skip > 0 {
                        Box::new(OffsetOperator::new(retained, top_n.skip))
                    } else {
                        retained
                    },
                    scan_metrics: planned.scan_metrics,
                });
            }
            let planned = plan_query_inner(input, catalog, partition, memory, pins)?;
            Ok(PlannedQuery {
                operator: Box::new(LimitOperator::new(planned.operator, *count)),
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Offset { input, count } => {
            let planned = plan_query_inner(input, catalog, partition, memory, pins)?;
            Ok(PlannedQuery {
                operator: Box::new(OffsetOperator::new(planned.operator, *count)),
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Distinct { input } => {
            let planned = plan_query_inner(input, catalog, partition, memory, pins)?;
            Ok(PlannedQuery {
                operator: crate::fragment_exec::distinct_operator(planned.operator, memory)?,
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Union { inputs, all } => {
            let mut operators: Vec<Box<dyn BatchOperator>> = Vec::new();
            let mut scan_metrics = Vec::new();
            for input in inputs {
                let planned = plan_query_inner(input, catalog, partition, memory, pins)?;
                operators.push(planned.operator);
                scan_metrics.extend(planned.scan_metrics);
            }
            let operator = Box::new(UnionOperator::new(operators));
            let operator = if *all {
                operator
            } else {
                crate::fragment_exec::distinct_operator(operator, memory)?
            };
            Ok(PlannedQuery {
                operator,
                scan_metrics,
            })
        }

        LogicalPlan::Window {
            input,
            window_exprs,
        } => {
            let planned = plan_query_inner(input, catalog, partition, memory, pins)?;
            let mut operator = WindowOperator::new(planned.operator, window_exprs.clone())?;
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("window")?);
            }
            Ok(PlannedQuery {
                operator: Box::new(operator),
                scan_metrics: planned.scan_metrics,
            })
        }

        LogicalPlan::Intersect { left, right, all } => {
            let left_planned = plan_query_inner(left, catalog, partition, memory, pins)?;
            let right_planned = plan_query_inner(right, catalog, partition, memory, pins)?;
            let mut scan_metrics = left_planned.scan_metrics;
            scan_metrics.extend(right_planned.scan_metrics);
            let mut operator = SetOpOperator::new(
                left_planned.operator,
                right_planned.operator,
                if *all {
                    SetOpMode::IntersectAll
                } else {
                    SetOpMode::Intersect
                },
            );
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("set-operation")?);
            }
            Ok(PlannedQuery {
                operator: Box::new(operator),
                scan_metrics,
            })
        }

        LogicalPlan::Except { left, right, all } => {
            let left_planned = plan_query_inner(left, catalog, partition, memory, pins)?;
            let right_planned = plan_query_inner(right, catalog, partition, memory, pins)?;
            let mut scan_metrics = left_planned.scan_metrics;
            scan_metrics.extend(right_planned.scan_metrics);
            let mut operator = SetOpOperator::new(
                left_planned.operator,
                right_planned.operator,
                if *all {
                    SetOpMode::ExceptAll
                } else {
                    SetOpMode::Except
                },
            );
            if let Some(memory) = memory {
                operator = operator.with_memory(memory.operator("set-operation")?);
            }
            Ok(PlannedQuery {
                operator: Box::new(operator),
                scan_metrics,
            })
        }
        LogicalPlan::SemiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        }
        | LogicalPlan::AntiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
            ..
        } => {
            let left_planned = plan_query_inner(left, catalog, partition, memory, pins)?;
            let right_planned = plan_query_inner(right, catalog, partition, memory, pins)?;
            let mut scan_metrics = left_planned.scan_metrics;
            scan_metrics.extend(right_planned.scan_metrics);
            Ok(PlannedQuery {
                operator: kaveon_exec::partitioned::semi_join_with_null_aware(
                    left_planned.operator,
                    right_planned.operator,
                    left_key.clone(),
                    right_key.clone(),
                    matches!(plan, LogicalPlan::AntiJoin { .. }),
                    matches!(
                        plan,
                        LogicalPlan::AntiJoin {
                            null_aware: true,
                            ..
                        }
                    ),
                    residual.clone(),
                    memory
                        .map(|memory| memory.operator("semi-join"))
                        .transpose()?,
                )?,
                scan_metrics,
            })
        }
    }
}

fn parallel_partial_aggregate(
    input: Box<dyn BatchOperator>,
    group_cols: Vec<String>,
    aggregates: Vec<AggExpr>,
    pool: QueryMemoryPool,
    parallelism: usize,
) -> Result<Box<dyn BatchOperator>> {
    let probe = kaveon_exec::aggregate::HashAggregate::new(
        Box::new(kaveon_exec::local_parallel::EmptyInput(
            input.schema().clone(),
        )),
        group_cols.clone(),
        aggregates.clone(),
    )?;
    let schema = probe.schema().clone();
    let partials = kaveon_exec::local_parallel::ParallelPartials::new(
        input,
        group_cols.clone(),
        aggregates.clone(),
        pool.clone(),
        parallelism,
    )?;
    Ok(Box::new(
        kaveon_exec::local_parallel::LazyFinalAggregate::new(
            schema,
            Box::new(partials),
            Box::new(move |input| {
                crate::fragment_exec::compile_final_aggregate(
                    input,
                    group_cols,
                    aggregates,
                    Some(&pool),
                )
            }),
        ),
    ))
}

/// Local Parquet decoder lanes. By default, parallelize wider or variable-width
/// projections while retaining the serial path for narrow fixed-width reads.
/// Multiple lanes require a query memory pool and honor the query's
/// local-parallelism ceiling; an environment override takes precedence.
fn local_parquet_scan_readers(
    columns: Option<&[String]>,
    schema: &arrow::datatypes::Schema,
    memory: Option<&QueryMemoryPool>,
) -> Result<usize> {
    let requested = match std::env::var("KAVEON_LOCAL_PARQUET_SCAN_READERS") {
        Ok(value) => parse_local_parquet_scan_readers(Some(&value))?,
        Err(std::env::VarError::NotPresent) => {
            if local_scan_auto_parallelism_eligible(memory, columns, schema) {
                kaveon_exec::local_parallel::configured_parallelism()?
            } else {
                1
            }
        }
        Err(_) => return Err(local_parquet_scan_readers_error("must contain Unicode")),
    };
    if requested == 1 {
        return Ok(1);
    }
    let Some(memory) = memory else {
        // Embedded callers without a query budget retain the serial reader.
        return Ok(1);
    };
    Ok(
        requested.min(kaveon_exec::local_parallel::query_parallelism(Some(
            memory,
        ))?),
    )
}

const LOCAL_PARQUET_AUTO_PARALLEL_MIN_QUERY_BYTES: u64 = 128 * 1024 * 1024;

fn local_scan_auto_parallelism_eligible(
    memory: Option<&QueryMemoryPool>,
    columns: Option<&[String]>,
    schema: &arrow::datatypes::Schema,
) -> bool {
    memory.is_some_and(|pool| {
        pool.snapshot().limit_bytes >= LOCAL_PARQUET_AUTO_PARALLEL_MIN_QUERY_BYTES
            && local_scan_projection_wants_parallel_readers(columns, schema)
    })
}

/// Parallel local readers help wider scans and variable-width text scans.
/// A single fixed-width projection keeps the serial path, whose columnar
/// decoder is measurably cheaper on narrow aggregates.
fn local_scan_projection_wants_parallel_readers(
    columns: Option<&[String]>,
    schema: &arrow::datatypes::Schema,
) -> bool {
    let is_variable_width_text = |data_type: &arrow::datatypes::DataType| {
        matches!(
            data_type,
            arrow::datatypes::DataType::Utf8
                | arrow::datatypes::DataType::LargeUtf8
                | arrow::datatypes::DataType::Utf8View
        )
    };
    match columns {
        Some(columns) => {
            columns.len() > 1
                || columns.iter().any(|name| {
                    schema
                        .field_with_name(name)
                        .is_ok_and(|field| is_variable_width_text(field.data_type()))
                })
        }
        None => {
            schema.fields().len() > 1
                || schema
                    .fields()
                    .iter()
                    .any(|field| is_variable_width_text(field.data_type()))
        }
    }
}

/// The local row-group reader can split a direct Parquet file. Resolve the
/// common directory-table case only when it contains one top-level Parquet
/// file; multiple files or nested directories retain the directory reader.
fn local_single_parquet_scan_path(path: &str) -> Result<Option<String>> {
    let path = std::path::Path::new(path);
    if path.is_file() {
        return Ok(Some(path.to_string_lossy().into_owned()));
    }
    if !path.is_dir() {
        return Ok(None);
    }

    let entries = std::fs::read_dir(path).map_err(|error| {
        KaveonError::Execution(format!(
            "failed to inspect local Parquet directory '{}': {error}",
            path.display()
        ))
    })?;
    let mut parquet_file = None;
    for entry in entries {
        let entry = entry.map_err(|error| {
            KaveonError::Execution(format!(
                "failed to inspect local Parquet directory '{}': {error}",
                path.display()
            ))
        })?;
        let file_type = entry.file_type().map_err(|error| {
            KaveonError::Execution(format!(
                "failed to inspect local Parquet entry '{}': {error}",
                entry.path().display()
            ))
        })?;
        if file_type.is_dir() || file_type.is_symlink() {
            return Ok(None);
        }
        if !file_type.is_file()
            || !entry
                .path()
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("parquet"))
        {
            continue;
        }
        if parquet_file.replace(entry.path()).is_some() {
            return Ok(None);
        }
    }

    Ok(parquet_file.map(|path| path.to_string_lossy().into_owned()))
}

fn parse_local_parquet_scan_readers(value: Option<&str>) -> Result<usize> {
    let Some(value) = value else {
        return Ok(1);
    };
    let requested = value
        .trim()
        .parse::<usize>()
        .map_err(|_| local_parquet_scan_readers_error("must be an integer from 1 to 4"))?;
    if !(1..=4).contains(&requested) {
        return Err(local_parquet_scan_readers_error("must be from 1 to 4"));
    }
    Ok(requested)
}

fn local_parquet_scan_readers_error(reason: &str) -> KaveonError {
    KaveonError::Execution(format!("KAVEON_LOCAL_PARQUET_SCAN_READERS {reason}"))
}

/// A deliberately narrow local-file path: assign contiguous row-group ranges
/// to bounded readers so the merge preserves the serial file order exactly.
fn plan_local_parquet_parallel_scan(
    path: &str,
    catalog_schema: Arc<arrow::datatypes::Schema>,
    columns: Option<&[String]>,
    predicate: Option<&StoragePredicate>,
    requested_readers: usize,
    memory: Option<&QueryMemoryPool>,
) -> Result<Option<(Box<dyn BatchSource>, ScanMetrics)>> {
    plan_local_parquet_parallel_scan_with_metrics(
        path,
        catalog_schema,
        columns,
        predicate,
        requested_readers,
        memory,
        None,
    )
}

fn plan_local_parquet_parallel_scan_with_metrics(
    path: &str,
    catalog_schema: Arc<arrow::datatypes::Schema>,
    columns: Option<&[String]>,
    predicate: Option<&StoragePredicate>,
    requested_readers: usize,
    memory: Option<&QueryMemoryPool>,
    initial_metrics: Option<ScanMetrics>,
) -> Result<Option<(Box<dyn BatchSource>, ScanMetrics)>> {
    let Some(memory) = memory else {
        return Ok(None);
    };
    if requested_readers <= 1 {
        return Ok(None);
    }
    let base = ParquetReader::new(path).with_catalog_schema(Arc::clone(&catalog_schema));
    let metadata = base.metadata()?;
    let row_group_count = metadata.row_group_count;
    let parallelism = requested_readers.min(row_group_count);
    if parallelism <= 1 {
        return Ok(None);
    }

    let metrics = initial_metrics.unwrap_or_default();
    let groups_per_reader = row_group_count.div_ceil(parallelism);
    let mut sources: Vec<Box<dyn BatchSource + Send>> = Vec::with_capacity(parallelism);
    for lane in 0..parallelism {
        let start = lane * groups_per_reader;
        let end = (start + groups_per_reader).min(row_group_count);
        if start >= end {
            continue;
        }
        let row_groups = (start..end).collect::<Vec<_>>();
        let mut reader = ParquetReader::new(path)
            .with_catalog_schema(Arc::clone(&catalog_schema))
            .with_row_groups(row_groups)
            .with_metrics(metrics.clone());
        if let Some(columns) = columns {
            reader = reader.with_columns(columns.to_vec());
        }
        if let Some(predicate) = predicate {
            reader = reader.with_predicate(predicate.clone());
        }
        sources.push(Box::new(reader.read()?));
    }
    let source = crate::fragment_exec::bounded_ordered_sources(
        sources,
        parallelism,
        memory,
        "local-parquet-row-group",
        Some(metrics.clone()),
    )?;
    Ok(Some((source, metrics)))
}

/// Parallelize a coordinator-local Delta scan over active files. One large
/// file is split into ordered row-group ranges; a multi-file snapshot is
/// consumed in its recorded file order with bounded read-ahead. The serial
/// Delta reader remains authoritative when the physical schema includes
/// partition-only columns or the snapshot has no readable row groups.
fn plan_local_delta_parallel_scan(
    path: &str,
    catalog_schema: Arc<arrow::datatypes::Schema>,
    columns: Option<&[String]>,
    predicate: Option<&StoragePredicate>,
    requested_readers: usize,
    memory: Option<&QueryMemoryPool>,
    version: Option<u64>,
) -> Result<Option<(Box<dyn BatchSource>, ScanMetrics)>> {
    let Some(memory) = memory else {
        return Ok(None);
    };
    if requested_readers <= 1 {
        return Ok(None);
    }

    let snapshot_started = Instant::now();
    let mut delta = DeltaTableReader::new(path);
    if let Some(version) = version {
        delta = delta.with_version(version);
    }
    let snapshot = delta.snapshot()?;
    let snapshot_elapsed = snapshot_started.elapsed();
    if snapshot.files.is_empty() {
        return Ok(None);
    }

    let admitted = match predicate {
        Some(predicate) => snapshot.files_may_match(predicate),
        None => vec![true; snapshot.files.len()],
    };
    let metrics = ScanMetrics::default();
    metrics.snapshot_time(snapshot_elapsed);
    metrics.files_skipped(admitted.iter().filter(|admitted| !**admitted).count() as u64);

    let table_path = std::path::Path::new(path);
    let mut file_specs = Vec::new();
    let mut total_row_groups = 0usize;
    for (file, admitted) in snapshot.files.iter().zip(admitted) {
        if !admitted {
            continue;
        }
        let file_path = table_path.join(file.as_ref());
        let metadata = ParquetReader::new(&file_path).metadata()?;
        let physical_fields = metadata.schema.fields();
        let logical_fields = catalog_schema.fields();
        if physical_fields.len() != logical_fields.len()
            || physical_fields
                .iter()
                .zip(logical_fields)
                .any(|(physical, logical)| {
                    physical.name() != logical.name() || physical.data_type() != logical.data_type()
                })
        {
            return Ok(None);
        }
        if metadata.row_group_count == 0 {
            continue;
        }
        total_row_groups = total_row_groups.saturating_add(metadata.row_group_count);
        file_specs.push((file_path, metadata.row_group_count));
    }
    if total_row_groups <= 1 || file_specs.is_empty() {
        return Ok(None);
    }

    let reader_limit = requested_readers.min(total_row_groups);
    let readers_per_file = if file_specs.len() < reader_limit {
        reader_limit.div_ceil(file_specs.len())
    } else {
        1
    };
    let mut sources: Vec<Box<dyn BatchSource + Send>> = Vec::new();
    for (file_path, row_group_count) in file_specs {
        let lanes = readers_per_file.min(row_group_count);
        let groups_per_lane = row_group_count.div_ceil(lanes);
        for lane in 0..lanes {
            let start = lane * groups_per_lane;
            let end = (start + groups_per_lane).min(row_group_count);
            if start >= end {
                continue;
            }
            let row_groups = (start..end).collect::<Vec<_>>();
            let mut reader = ParquetReader::new(&file_path)
                .with_catalog_schema(Arc::clone(&catalog_schema))
                .with_metrics(metrics.clone());
            if lanes > 1 {
                reader = reader.with_row_groups(row_groups);
            }
            if let Some(columns) = columns {
                reader = reader.with_columns(columns.to_vec());
            }
            if let Some(predicate) = predicate {
                reader = reader.with_predicate(predicate.clone());
            }
            sources.push(Box::new(reader.read()?));
        }
    }
    if sources.len() <= 1 {
        return Ok(None);
    }
    let parallelism = reader_limit.min(sources.len());
    let source = crate::fragment_exec::bounded_ordered_sources(
        sources,
        parallelism,
        memory,
        "kaveon-local-delta-row-group",
        Some(metrics.clone()),
    )?;
    Ok(Some((source, metrics)))
}

fn local_delta_parallel_aggregation_enabled() -> Result<bool> {
    let value = match std::env::var("KAVEON_LOCAL_DELTA_PARALLEL_AGGREGATION") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            return Err(KaveonError::Execution(
                "KAVEON_LOCAL_DELTA_PARALLEL_AGGREGATION must contain Unicode".into(),
            ));
        }
    };
    parse_local_delta_parallel_aggregation(value.as_deref())
}

fn parse_local_delta_parallel_aggregation(value: Option<&str>) -> Result<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" | "" => Ok(false),
        _ => Err(KaveonError::Execution(
            "KAVEON_LOCAL_DELTA_PARALLEL_AGGREGATION must be a boolean".into(),
        )),
    }
}

/// Use Parquet dictionary pages for a direct coordinator-local Delta scan
/// when its only consumer is a grouped aggregate. This is a physical input
/// representation hint; the aggregate still compares logical text values.
/// Keep every more complex plan shape on the ordinary planner path so filters,
/// aliases, joins, and other operators retain their existing semantics.
const MAX_LOCAL_DELTA_PARALLEL_READERS: usize = 4;

fn parse_local_delta_parallel_readers(value: Option<&str>) -> Result<usize> {
    let Some(value) = value else {
        return Ok(1);
    };
    let requested = value.trim().parse::<usize>().map_err(|_| {
        KaveonError::Execution(format!(
            "KAVEON_LOCAL_DELTA_PARALLEL_READERS must be an integer from 1 to {MAX_LOCAL_DELTA_PARALLEL_READERS}"
        ))
    })?;
    if !(1..=MAX_LOCAL_DELTA_PARALLEL_READERS).contains(&requested) {
        return Err(KaveonError::Execution(format!(
            "KAVEON_LOCAL_DELTA_PARALLEL_READERS must be from 1 to {MAX_LOCAL_DELTA_PARALLEL_READERS}"
        )));
    }
    Ok(requested)
}

fn local_delta_parallel_readers(memory: Option<&QueryMemoryPool>) -> Result<usize> {
    let requested = match std::env::var("KAVEON_LOCAL_DELTA_PARALLEL_READERS") {
        Ok(value) => parse_local_delta_parallel_readers(Some(&value))?,
        Err(std::env::VarError::NotPresent) => parse_local_delta_parallel_readers(None)?,
        Err(_) => {
            return Err(KaveonError::Execution(
                "KAVEON_LOCAL_DELTA_PARALLEL_READERS must contain Unicode".into(),
            ));
        }
    };
    if requested == 1 {
        return Ok(1);
    }
    if memory.is_none() {
        // Embedded callers have no query memory budget to reserve bounded
        // read-ahead against, so retain their serial behavior.
        return Ok(1);
    }
    // These are bounded read-ahead threads, not aggregate CPU lanes. A reader
    // can block in local file IO while other readers make progress, so this
    // opt-in cap is independent of local CPU parallelism. Each queued Arrow
    // batch still reserves against the query memory pool.
    Ok(requested)
}

fn plan_direct_local_delta_aggregate_scan(
    input: &LogicalPlan,
    group_by: &[Expr],
    aggregates: &[AggregateExpr],
    catalog: &CatalogManager,
    pins: &SourcePins,
    memory: Option<&QueryMemoryPool>,
    reader_parallelism: usize,
) -> Result<Option<(PlannedQuery, bool)>> {
    let LogicalPlan::Scan {
        table,
        columns,
        alias: None,
        ..
    } = input
    else {
        return Ok(None);
    };
    // This bounded read-ahead path accepts one exact Int64 SUM with up to the
    // columnar aggregate's key limit of direct Utf8 grouping keys. Other key
    // types and aggregate shapes continue through the ordinary planner.
    if reader_parallelism > 1 {
        if group_by.len() > kaveon_exec::columnar_aggregate::MAX_KEYS
            || aggregates.len() != 1
            || !matches!(
                aggregates.first(),
                Some(AggregateExpr::Sum {
                    expr: Expr::Column(_),
                    distinct: false
                })
            )
        {
            return Ok(None);
        }
    } else if group_by.is_empty() {
        return Ok(None);
    }
    let resolved = catalog.resolve_table(&TableReference::parse(table))?;
    if resolved.table.format != DataFormat::Delta
        || !matches!(resolved.storage, StorageType::Local { .. })
    {
        return Ok(None);
    }
    let keys = group_by
        .iter()
        .map(|expression| match expression {
            Expr::Column(name) => resolve_column_name(&resolved.table.arrow_schema, name),
            _ => Err(KaveonError::Execution(
                "grouping input is not a direct column".into(),
            )),
        })
        .collect::<Result<Vec<_>>>();
    let Ok(keys) = keys else {
        return Ok(None);
    };
    if reader_parallelism > 1 {
        for key in &keys {
            if resolved
                .table
                .arrow_schema
                .field_with_name(key)?
                .data_type()
                != &arrow::datatypes::DataType::Utf8
            {
                return Ok(None);
            }
        }
    }
    if reader_parallelism > 1 {
        let AggregateExpr::Sum {
            expr: Expr::Column(sum_column),
            ..
        } = &aggregates[0]
        else {
            return Ok(None);
        };
        let sum_column = resolve_column_name(&resolved.table.arrow_schema, sum_column)?;
        if resolved
            .table
            .arrow_schema
            .field_with_name(&sum_column)?
            .data_type()
            != &arrow::datatypes::DataType::Int64
        {
            return Ok(None);
        }
    }
    if let Some(columns) = columns {
        // Do not broaden a pruned projection. If the grouping key was not
        // retained by the optimizer, use the standard path and let its usual
        // binding error (if any) remain authoritative.
        let projected = columns
            .iter()
            .filter_map(|column| resolve_column_name(&resolved.table.arrow_schema, column).ok())
            .collect::<Vec<_>>();
        let sum_column_projected = if reader_parallelism > 1 {
            let AggregateExpr::Sum {
                expr: Expr::Column(name),
                ..
            } = &aggregates[0]
            else {
                return Ok(None);
            };
            projected.contains(&resolve_column_name(&resolved.table.arrow_schema, name)?)
        } else {
            true
        };
        if keys.iter().any(|key| !projected.contains(key)) || !sum_column_projected {
            return Ok(None);
        }
    }

    let path = resolved.full_path();
    let mut base_reader = DeltaTableReader::new(&path);
    if let Some(version) = pins.delta_versions.get(&path) {
        base_reader = base_reader.with_version(*version);
    }
    let metrics = ScanMetrics::default();
    let snapshot = if reader_parallelism > 1 {
        Some(Arc::new(base_reader.snapshot()?))
    } else {
        None
    };
    let file_count = snapshot.as_ref().map_or(0, |snapshot| snapshot.files.len());
    let parallel_read = reader_parallelism > 1 && (2..=256).contains(&file_count);
    let source: Box<dyn BatchSource> = if parallel_read {
        let snapshot = snapshot.ok_or_else(|| {
            KaveonError::Execution("parallel Delta plan has no pinned snapshot".into())
        })?;
        let mut readers: Vec<Box<dyn BatchSource + Send>> = Vec::with_capacity(file_count);
        for index in 0..file_count {
            let mut reader = DeltaTableReader::new(&path)
                .with_snapshot(Arc::clone(&snapshot))
                .with_partition(ScanPartition::new(index, file_count)?)
                .with_metrics(metrics.clone());
            if let Some(columns) = columns {
                reader = reader.with_columns(columns.clone());
            }
            readers.push(Box::new(reader.read_for_grouping(&keys)?));
        }
        let memory = memory.ok_or_else(|| {
            KaveonError::Execution("parallel Delta reads require a query memory pool".into())
        })?;
        crate::fragment_exec::bounded_ordered_sources(
            readers,
            reader_parallelism,
            memory,
            "kaveon-local-delta-read",
            Some(metrics.clone()),
        )?
    } else {
        let mut reader = base_reader.with_metrics(metrics.clone());
        if let Some(columns) = columns {
            reader = reader.with_columns(columns.clone());
        }
        crate::fragment_exec::observe_reader_calls(
            Box::new(reader.read_for_grouping(&keys)?),
            metrics.clone(),
        )
    };
    let scan = ScanOperator::new(source, columns.as_deref())?;
    Ok(Some((
        PlannedQuery {
            operator: Box::new(scan),
            scan_metrics: vec![metrics],
        },
        parallel_read,
    )))
}

fn delta_filter_is_proven_true(
    input: &LogicalPlan,
    predicate: &Expr,
    catalog: &CatalogManager,
    pins: &SourcePins,
) -> Result<bool> {
    let Some(predicate) = to_storage_predicate(predicate) else {
        return Ok(false);
    };
    let LogicalPlan::Scan { table, .. } = input else {
        return Ok(false);
    };
    let resolved = catalog.resolve_table(&TableReference::parse(table))?;
    if resolved.table.format != DataFormat::Delta
        || !matches!(resolved.storage, StorageType::Local { .. })
    {
        return Ok(false);
    }
    let path = resolved.full_path();
    let mut reader = DeltaTableReader::new(&path);
    if let Some(version) = pins.delta_versions.get(&path) {
        reader = reader.with_version(*version);
    }
    Ok(reader.snapshot()?.all_rows_match(&predicate))
}

fn direct_delta_aggregate_scan_projection(
    input: &LogicalPlan,
    group_by: &[Expr],
    aggregates: &[AggregateExpr],
    catalog: &CatalogManager,
) -> Result<Option<LogicalPlan>> {
    let LogicalPlan::Scan { table, .. } = input else {
        return Ok(None);
    };
    let resolved = catalog.resolve_table(&TableReference::parse(table))?;
    if resolved.table.format != DataFormat::Delta
        || !matches!(resolved.storage, StorageType::Local { .. })
    {
        return Ok(None);
    }
    let mut columns = Vec::with_capacity(group_by.len() + aggregates.len());
    for expression in group_by {
        let Expr::Column(name) = expression else {
            return Ok(None);
        };
        let name = resolve_column_name(&resolved.table.arrow_schema, name)?;
        if !columns.contains(&name) {
            columns.push(name);
        }
    }
    for aggregate in aggregates {
        match aggregate.argument() {
            Expr::Column(name) => {
                let name = resolve_column_name(&resolved.table.arrow_schema, name)?;
                if !columns.contains(&name) {
                    columns.push(name);
                }
            }
            Expr::Star => {}
            // Keep the existing projection for expressions whose input
            // dependencies are not a simple, fully enumerated column list.
            _ => return Ok(None),
        }
    }
    if columns.is_empty() {
        return Ok(None);
    }
    let mut scan = input.clone();
    if let LogicalPlan::Scan {
        columns: projection,
        ..
    } = &mut scan
    {
        *projection = Some(columns);
    }
    Ok(Some(scan))
}

#[cfg(test)]
fn plan_direct_grouped_local_delta_scan(
    input: &LogicalPlan,
    group_by: &[Expr],
    catalog: &CatalogManager,
    pins: &SourcePins,
) -> Result<Option<PlannedQuery>> {
    Ok(
        plan_direct_local_delta_aggregate_scan(input, group_by, &[], catalog, pins, None, 1)?
            .map(|(planned, _)| planned),
    )
}

fn logical_agg_to_exec(
    agg: &AggregateExpr,
    input_schema: &arrow::datatypes::SchemaRef,
) -> Result<AggExpr> {
    let (func, expr, distinct) = match agg {
        AggregateExpr::Count { expr, distinct } => (AggFunc::Count, expr, *distinct),
        AggregateExpr::Sum { expr, distinct } => (AggFunc::Sum, expr, *distinct),
        AggregateExpr::Avg { expr, distinct } => (AggFunc::Avg, expr, *distinct),
        AggregateExpr::StddevPop { expr, distinct } => (AggFunc::StddevPop, expr, *distinct),
        AggregateExpr::StddevSamp { expr, distinct } => (AggFunc::StddevSamp, expr, *distinct),
        AggregateExpr::VariancePop { expr, distinct } => (AggFunc::VariancePop, expr, *distinct),
        AggregateExpr::VarianceSamp { expr, distinct } => (AggFunc::VarianceSamp, expr, *distinct),
        AggregateExpr::StringAgg { expr, distinct, .. } => (AggFunc::StringAgg, expr, *distinct),
        AggregateExpr::ArrayAgg { expr, distinct, .. } => (AggFunc::ArrayAgg, expr, *distinct),
        AggregateExpr::Min(e) => (AggFunc::Min, e, false),
        AggregateExpr::Max(e) => (AggFunc::Max, e, false),
        AggregateExpr::BitwiseAnd(e) => (AggFunc::BitwiseAnd, e, false),
        AggregateExpr::BitwiseOr(e) => (AggFunc::BitwiseOr, e, false),
        AggregateExpr::BitwiseXor(e) => (AggFunc::BitwiseXor, e, false),
        AggregateExpr::Histogram(e) => (AggFunc::Histogram, e, false),
        AggregateExpr::MapAgg(e) => (AggFunc::MapAgg, e, false),
        AggregateExpr::MapUnion(e) => (AggFunc::MapUnion, e, false),
        AggregateExpr::MultimapAgg(e) => (AggFunc::MultimapAgg, e, false),
        AggregateExpr::MinBy(e) => (AggFunc::MinBy, e, false),
        AggregateExpr::MaxBy(e) => (AggFunc::MaxBy, e, false),
        AggregateExpr::Corr(e) => (AggFunc::Corr, e, false),
        AggregateExpr::CovarPop(e) => (AggFunc::CovarPop, e, false),
        AggregateExpr::CovarSamp(e) => (AggFunc::CovarSamp, e, false),
        AggregateExpr::GeometricMean(e) => (AggFunc::GeometricMean, e, false),
        AggregateExpr::Skewness(e) => (AggFunc::Skewness, e, false),
        AggregateExpr::Kurtosis(e) => (AggFunc::Kurtosis, e, false),
        AggregateExpr::RegrSlope(e) => (AggFunc::RegrSlope, e, false),
        AggregateExpr::RegrIntercept(e) => (AggFunc::RegrIntercept, e, false),
        AggregateExpr::BoolAnd(e) | AggregateExpr::Every(e) => (AggFunc::BoolAnd, e, false),
        AggregateExpr::BoolOr(e) => (AggFunc::BoolOr, e, false),
        AggregateExpr::ApproxDistinct { expr, .. } => (AggFunc::ApproxDistinct, expr, false),
        AggregateExpr::ApproxPercentile { expr, .. } => (AggFunc::ApproxPercentile, expr, false),
        AggregateExpr::ApproxMostFrequent { expr, .. } => {
            (AggFunc::ApproxMostFrequent, expr, false)
        }
        AggregateExpr::ApproxDistinctState(e) => (AggFunc::ApproxDistinctState, e, false),
        AggregateExpr::ApproxSet(e) => (AggFunc::ApproxSet, e, false),
        AggregateExpr::MergeHll(e) => (AggFunc::MergeHll, e, false),
        AggregateExpr::ColumnStatistics(e) => (AggFunc::ColumnStatistics, e, false),
    };

    let column = match expr {
        Expr::Column(name) => resolve_column_name(input_schema, name)?,
        Expr::Star => "*".to_owned(),
        _ => {
            return Err(KaveonError::Execution(
                "only column references supported in aggregate functions".into(),
            ));
        }
    };

    let mut expression = AggExpr::new(func, column);
    if let AggregateExpr::StringAgg {
        delimiter,
        order_desc,
        ..
    } = agg
    {
        let Expr::Literal(ScalarValue::Utf8(value)) = delimiter else {
            return Err(KaveonError::Execution(
                "STRING_AGG separator must be a text literal".into(),
            ));
        };
        if value.len() > 64 * 1024 {
            return Err(KaveonError::Execution(
                "STRING_AGG separator exceeds the 64 KiB limit".into(),
            ));
        }
        expression.delimiter = Some(value.clone());
        expression.string_agg_order_desc = *order_desc;
    }
    if let AggregateExpr::ApproxMostFrequent { config, .. } = agg {
        expression.approx_most_frequent = Some(*config);
    }
    if let AggregateExpr::ArrayAgg { order_by, .. } = agg {
        let mut resolved = Vec::with_capacity(order_by.len());
        for (order_expression, ascending, nulls_first) in order_by {
            let column = match order_expression {
                Expr::Column(name) => resolve_column_name(input_schema, name)?,
                _ => {
                    return Err(KaveonError::Execution(
                        "ARRAY_AGG ORDER BY currently requires column references".into(),
                    ));
                }
            };
            resolved.push((column, *ascending, *nulls_first));
        }
        if !resolved.is_empty() {
            expression.array_agg_order_by = Some(resolved);
        }
    }
    if let AggregateExpr::ArrayAgg {
        filter: Some(filter),
        ..
    } = agg
    {
        let Expr::Column(name) = filter else {
            return Err(KaveonError::Execution(
                "ARRAY_AGG FILTER requires a materialized BOOLEAN input column".into(),
            ));
        };
        expression.array_agg_filter = Some(resolve_column_name(input_schema, name)?);
    }
    if let AggregateExpr::ApproxPercentile { percentiles, .. } = agg {
        expression.percentiles = Some(percentiles.clone());
    } else if let AggregateExpr::ApproxDistinct {
        max_error: Some(error),
        ..
    } = agg
    {
        expression.sql_hll = true;
        expression.hll_precision = kaveon_core::HllSketch::precision_for_error(*error);
    }
    // Every planner names the output by the same rule the projection binds
    // by: the function and its arguments as written.
    if expression.output_name() != agg.output_name() {
        expression = expression.with_alias(agg.output_name());
    }
    Ok(if distinct {
        expression.distinct()
    } else {
        expression
    })
}

/// The input field `name` denotes, by its own name: exact, else the one
/// field whose bare name matches (`c_name` reaches a join's
/// `customer.c_name`; `t.x` reaches a scan's `x`).
fn resolve_column_name(schema: &arrow::datatypes::SchemaRef, name: &str) -> Result<String> {
    kaveon_exec::expr_eval::resolve_column_index(schema, name)
        .map(|index| schema.field(index).name().clone())
        .map_err(|error| match error {
            KaveonError::Execution(message) if message.contains("ambiguous") => {
                KaveonError::Execution(format!("column '{name}' is ambiguous in input"))
            }
            _ => KaveonError::Execution(format!("column '{name}' not found in input")),
        })
}

fn physical_join_type(join_type: JoinType) -> PhysicalJoinType {
    match join_type {
        JoinType::Inner => PhysicalJoinType::Inner,
        JoinType::Left => PhysicalJoinType::Left,
        JoinType::Right => PhysicalJoinType::Right,
        JoinType::Full => PhysicalJoinType::Full,
        JoinType::Cross => PhysicalJoinType::Cross,
    }
}

#[allow(clippy::type_complexity)]
fn join_keys_and_residual(
    condition: Option<&Expr>,
) -> Result<(Vec<(String, String)>, Option<Expr>)> {
    let mut terms = Vec::new();
    fn flatten(expr: &Expr, terms: &mut Vec<Expr>) {
        if let Expr::And(left, right) = expr {
            flatten(left, terms);
            flatten(right, terms);
        } else {
            terms.push(expr.clone());
        }
    }
    if let Some(condition) = condition {
        flatten(condition, &mut terms);
    }
    let mut keys = Vec::new();
    let mut residual = Vec::new();
    for term in terms {
        match term {
            Expr::BinaryOp {
                left,
                op: kaveon_core::BinaryOp::Eq,
                right,
            } => match (*left, *right) {
                (Expr::Column(left), Expr::Column(right)) => keys.push((left, right)),
                other => residual.push(Expr::BinaryOp {
                    left: Box::new(other.0),
                    op: kaveon_core::BinaryOp::Eq,
                    right: Box::new(other.1),
                }),
            },
            term => residual.push(term),
        }
    }
    let residual = residual
        .into_iter()
        .reduce(|left, right| Expr::And(Box::new(left), Box::new(right)));
    Ok((keys, residual))
}

/// The output names a DISTINCT can hash-partition on.  A projection evaluates
/// its expressions before the exchange, so an expression is safe to use as a
/// partition key once it has a stable output name (an explicit alias or the
/// deterministic `expr_N` name assigned by `named_expressions`).  `*` is
/// deliberately excluded because its expanded output is not represented by a
/// single expression here.
fn distinct_partition_columns(input: &LogicalPlan) -> Option<Vec<String>> {
    let LogicalPlan::Project { columns, .. } = input else {
        return None;
    };
    if columns.is_empty()
        || columns
            .iter()
            .any(|expression| matches!(expression, Expr::Star))
    {
        return None;
    }
    Some(
        named_expressions(columns)
            .into_iter()
            .map(|named| named.name)
            .collect(),
    )
}

fn set_operation_partitioning(
    left: &LogicalPlan,
    right: &LogicalPlan,
    partition_count: usize,
) -> Option<Partitioning> {
    let left_columns = distinct_partition_columns(left)?;
    let right_columns = distinct_partition_columns(right)?;
    if left_columns.is_empty() || left_columns != right_columns {
        return None;
    }
    Some(Partitioning::Hash {
        columns: left_columns,
        partition_count,
    })
}

/// A UNION DISTINCT can deduplicate independently when every branch exposes
/// the same projected column names. Equal rows then hash to the same worker,
/// so the final DISTINCT never needs a coordinator-only gather. Each branch
/// may contain expressions: those are evaluated by its projection before the
/// shared exchange, and only the resulting names need to agree.
fn union_partitioning(inputs: &[LogicalPlan], partition_count: usize) -> Option<Partitioning> {
    let mut iter = inputs.iter();
    let first = distinct_partition_columns(iter.next()?)?;
    if first.is_empty()
        || !iter.all(|input| distinct_partition_columns(input) == Some(first.clone()))
    {
        return None;
    }
    Some(Partitioning::Hash {
        columns: first,
        partition_count,
    })
}

fn unqualify(column: &str) -> String {
    column.rsplit('.').next().unwrap_or(column).to_owned()
}

fn relation_qualifier(plan: &LogicalPlan) -> Option<String> {
    match plan {
        LogicalPlan::Scan { table, alias, .. } => Some(
            alias
                .clone()
                .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_owned()),
        ),
        // A pushed-down filter keeps its input relation.
        LogicalPlan::Filter { input, .. } => relation_qualifier(input),
        _ => None,
    }
}

pub(crate) fn agg_output_name(func_name: &str, args: &[Expr]) -> String {
    kaveon_core::aggregate_output_name(func_name, args)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::sync::Arc;

    use arrow::array::{Array, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use kaveon_core::predicate::ScalarValue;
    use kaveon_core::{
        AccessPattern, BinaryOp, CatalogProvider, DataFormat, MemoryCatalog, StorageType,
        TableMeta, collect_batches,
    };
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;

    use super::*;

    struct Fixture {
        directory: std::path::PathBuf,
        catalog: CatalogManager,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    struct TestBatches {
        schema: Arc<Schema>,
        batches: std::collections::VecDeque<RecordBatch>,
    }

    impl BatchOperator for TestBatches {
        fn schema(&self) -> &Arc<Schema> {
            &self.schema
        }

        fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
            Ok(self.batches.pop_front())
        }
    }

    #[test]
    fn local_delta_parallel_aggregation_setting_is_opt_in_and_validated() {
        assert!(!parse_local_delta_parallel_aggregation(None).unwrap());
        assert!(!parse_local_delta_parallel_aggregation(Some("false")).unwrap());
        assert!(!parse_local_delta_parallel_aggregation(Some("off")).unwrap());
        assert!(parse_local_delta_parallel_aggregation(Some("true")).unwrap());
        assert!(parse_local_delta_parallel_aggregation(Some("1")).unwrap());
        assert!(parse_local_delta_parallel_aggregation(Some("YES")).unwrap());
        assert!(parse_local_delta_parallel_aggregation(Some("maybe")).is_err());
    }

    #[test]
    fn local_delta_readers_are_independently_bounded_from_cpu_parallelism() {
        assert_eq!(parse_local_delta_parallel_readers(None).unwrap(), 1);
        assert_eq!(parse_local_delta_parallel_readers(Some("1")).unwrap(), 1);
        assert_eq!(parse_local_delta_parallel_readers(Some("4")).unwrap(), 4);
        for invalid in ["0", "5", "many", ""] {
            assert!(parse_local_delta_parallel_readers(Some(invalid)).is_err());
        }
    }

    #[test]
    fn local_parquet_scan_readers_default_to_serial_and_validate_opt_in() {
        assert_eq!(parse_local_parquet_scan_readers(None).unwrap(), 1);
        assert_eq!(parse_local_parquet_scan_readers(Some("1")).unwrap(), 1);
        assert_eq!(parse_local_parquet_scan_readers(Some("4")).unwrap(), 4);
        for invalid in ["0", "5", "many", ""] {
            assert!(parse_local_parquet_scan_readers(Some(invalid)).is_err());
        }
    }

    #[test]
    fn local_parquet_reader_heuristic_keeps_narrow_fixed_width_scans_serial() {
        let schema = Schema::new(vec![
            Field::new("actions", DataType::Int64, true),
            Field::new("region", DataType::Utf8, true),
            Field::new("event_date", DataType::Date32, true),
        ]);

        assert!(!local_scan_projection_wants_parallel_readers(
            Some(&["actions".to_owned()]),
            &schema,
        ));
        assert!(local_scan_projection_wants_parallel_readers(
            Some(&["region".to_owned()]),
            &schema,
        ));
        assert!(local_scan_projection_wants_parallel_readers(
            Some(&["actions".to_owned(), "event_date".to_owned()]),
            &schema,
        ));
        assert!(local_scan_projection_wants_parallel_readers(None, &schema));
    }

    #[test]
    fn local_parquet_auto_readers_respect_small_query_memory_limits() {
        let schema = Schema::new(vec![
            Field::new("actions", DataType::Int64, true),
            Field::new("region", DataType::Utf8, true),
        ]);
        let columns = ["region".to_owned(), "actions".to_owned()];
        let small = QueryMemoryPool::new("parquet-auto-reader-small", 32 << 20).unwrap();
        let eligible = QueryMemoryPool::new("parquet-auto-reader-eligible", 128 << 20).unwrap();

        assert!(!local_scan_auto_parallelism_eligible(
            Some(&small),
            Some(&columns),
            &schema,
        ));
        assert!(local_scan_auto_parallelism_eligible(
            Some(&eligible),
            Some(&columns),
            &schema,
        ));
    }

    #[test]
    fn direct_delta_aggregate_projection_drops_only_unneeded_scan_columns() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("country", DataType::Utf8, true),
            Field::new("event_date", DataType::Date32, false),
            Field::new("sessions", DataType::Int64, true),
        ]));
        let mut provider = MemoryCatalog::new(
            "test",
            StorageType::Local {
                base_path: std::env::temp_dir(),
            },
        )
        .with_schema("default");
        provider
            .register_table(
                "default",
                TableMeta {
                    name: "events".into(),
                    arrow_schema: schema,
                    location: "events".into(),
                    access: AccessPattern::Shortcut,
                    format: DataFormat::Delta,
                },
            )
            .unwrap();
        let mut catalog = CatalogManager::new("test", "default");
        catalog.register_catalog(Box::new(provider));

        let scan = LogicalPlan::Scan {
            table: "events".into(),
            alias: None,
            columns: Some(vec![
                "country".into(),
                "event_date".into(),
                "sessions".into(),
            ]),
        };
        let projected = direct_delta_aggregate_scan_projection(
            &scan,
            &[Expr::Column("country".into())],
            &[AggregateExpr::Sum {
                expr: Expr::Column("sessions".into()),
                distinct: false,
            }],
            &catalog,
        )
        .unwrap()
        .unwrap();

        let LogicalPlan::Scan { columns, .. } = projected else {
            panic!("expected a projected Delta scan");
        };
        assert_eq!(columns, Some(vec!["country".into(), "sessions".into()]));
    }

    #[test]
    fn distributed_delta_filter_elision_requires_a_pinned_snapshot_proof() {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-delta-filter-elision-{}",
            uuid::Uuid::new_v4()
        ));
        let delta = directory.join("events");
        fs::create_dir_all(delta.join("_delta_log")).unwrap();
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_date", DataType::Date32, false),
            Field::new("country", DataType::Utf8, true),
            Field::new("sessions", DataType::Int64, true),
        ]));
        let delta_schema = serde_json::json!({
            "type": "struct",
            "fields": [
                {"name":"event_date","type":"date","nullable":false,"metadata":{}},
                {"name":"country","type":"string","nullable":true,"metadata":{}},
                {"name":"sessions","type":"long","nullable":true,"metadata":{}}
            ]
        });
        let complete_stats = r#"{"numRecords":2,"minValues":{"event_date":"2026-07-04"},"maxValues":{"event_date":"2026-07-31"},"nullCount":{"event_date":0}}"#;
        let actions = [
            serde_json::json!({"protocol":{"minReaderVersion":1,"minWriterVersion":2}}),
            serde_json::json!({"metaData":{
                "id":"filter-elision-test",
                "schemaString":delta_schema.to_string(),
                "partitionColumns":[],
                "configuration":{}
            }}),
            serde_json::json!({"add":{
                "path":"part-00000.parquet",
                "size":1,
                "modificationTime":0,
                "dataChange":true,
                "stats":complete_stats
            }}),
        ];
        fs::write(
            delta.join("_delta_log/00000000000000000000.json"),
            actions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let mut provider = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: directory.clone(),
            },
        )
        .with_schema("usage");
        provider
            .register_table(
                "usage",
                TableMeta {
                    name: "events".into(),
                    arrow_schema: schema,
                    location: "events".into(),
                    access: AccessPattern::Shortcut,
                    format: DataFormat::Delta,
                },
            )
            .unwrap();
        let mut catalog = CatalogManager::new("lake", "usage");
        catalog.register_catalog(Box::new(provider));

        fn optimized_plan(catalog: &CatalogManager, date: &str) -> LogicalPlan {
            let sql = format!(
                "SELECT country, SUM(sessions) AS sessions FROM lake.usage.events WHERE event_date >= DATE '{date}' GROUP BY country"
            );
            let plan = kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(&sql).unwrap();
            let plan = kaveon_optim::binder::bind(plan, catalog).unwrap();
            kaveon_optim::rules::push_projection_down(kaveon_optim::rules::push_filter_down(plan))
        }
        fn contains_filter(plan: &LogicalPlan) -> bool {
            matches!(plan, LogicalPlan::Filter { .. })
                || plan.inputs().into_iter().any(contains_filter)
        }
        fn scan_columns(plan: &LogicalPlan) -> Option<&[String]> {
            match plan {
                LogicalPlan::Scan { columns, .. } => columns.as_deref(),
                _ => plan.inputs().into_iter().find_map(scan_columns),
            }
        }

        let within_snapshot = optimized_plan(&catalog, "2026-01-01");
        let elided =
            elide_proven_local_delta_filters(&within_snapshot, &catalog, &SourcePins::default())
                .unwrap();
        assert!(!contains_filter(&elided));
        let columns = scan_columns(&elided).expect("query retains its table scan");
        assert_eq!(columns, &["country", "sessions"]);

        let outside_snapshot = optimized_plan(&catalog, "2026-08-01");
        let retained =
            elide_proven_local_delta_filters(&outside_snapshot, &catalog, &SourcePins::default())
                .unwrap();
        assert!(contains_filter(&retained));
        assert!(
            scan_columns(&retained)
                .unwrap()
                .iter()
                .any(|column| column == "event_date")
        );

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn local_parquet_row_group_lanes_preserve_order_and_reserve_batches() {
        let fixture = fixture();
        let table_directory = fixture.directory.join("single-file-table");
        fs::create_dir_all(&table_directory).unwrap();
        let path = table_directory.join("ordered-row-groups.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let values = (0_i64..32).collect::<Vec<_>>();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(values.clone()))],
        )
        .unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(4)
            .build();
        let mut writer = ArrowWriter::try_new(
            File::create(&path).unwrap(),
            schema.clone(),
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let memory =
            QueryMemoryPool::new("local-parquet-row-group-order", 16 * 1024 * 1024).unwrap();
        let scan_path = local_single_parquet_scan_path(table_directory.to_str().unwrap())
            .unwrap()
            .unwrap();
        let (mut source, metrics) = plan_local_parquet_parallel_scan(
            &scan_path,
            Arc::clone(&schema),
            Some(&["value".to_owned()]),
            None,
            4,
            Some(&memory),
        )
        .unwrap()
        .unwrap();
        assert_eq!(source.schema().fields(), schema.fields());
        let mut actual = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            assert!(memory.snapshot().current_bytes > 0);
            actual.extend(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .iter()
                    .copied(),
            );
            drop(batch);
        }
        assert_eq!(actual, values);
        assert_eq!(metrics.snapshot().row_groups_considered, 8);
        assert_eq!(metrics.snapshot().row_groups_selected, 8);
        drop(source);
        assert_eq!(memory.snapshot().current_bytes, 0);

        fs::write(table_directory.join("part-00001.parquet"), b"second file").unwrap();
        assert!(
            local_single_parquet_scan_path(table_directory.to_str().unwrap())
                .unwrap()
                .is_none()
        );
        fs::remove_file(table_directory.join("part-00001.parquet")).unwrap();
        fs::create_dir(table_directory.join("nested")).unwrap();
        assert!(
            local_single_parquet_scan_path(table_directory.to_str().unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn local_delta_row_group_lanes_preserve_snapshot_order_and_schema() {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-local-delta-row-groups-{}",
            uuid::Uuid::new_v4()
        ));
        let delta = directory.join("events");
        fs::create_dir_all(delta.join("_delta_log")).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let values = (0_i64..32).collect::<Vec<_>>();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(values.clone()))],
        )
        .unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(4)
            .build();
        let parquet_path = delta.join("part-00000.parquet");
        let mut writer = ArrowWriter::try_new(
            File::create(&parquet_path).unwrap(),
            Arc::clone(&schema),
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let delta_schema = serde_json::json!({
            "type": "struct",
            "fields": [{"name":"value","type":"long","nullable":false,"metadata":{}}]
        });
        let actions = [
            serde_json::json!({"protocol":{"minReaderVersion":1,"minWriterVersion":2}}),
            serde_json::json!({"metaData":{
                "id":"parallel-read-test",
                "schemaString":delta_schema.to_string(),
                "partitionColumns":[],
                "configuration":{}
            }}),
            serde_json::json!({"add":{
                "path":"part-00000.parquet",
                "size":std::fs::metadata(&parquet_path).unwrap().len(),
                "modificationTime":0,
                "dataChange":true
            }}),
        ];
        fs::write(
            delta.join("_delta_log/00000000000000000000.json"),
            actions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let memory = QueryMemoryPool::new("local-delta-row-group-order", 16 * 1024 * 1024).unwrap();
        let (mut source, metrics) = plan_local_delta_parallel_scan(
            delta.to_str().unwrap(),
            Arc::clone(&schema),
            Some(&["value".to_owned()]),
            None,
            4,
            Some(&memory),
            Some(0),
        )
        .unwrap()
        .expect("one multi-row-group Delta file should use parallel readers");
        assert_eq!(source.schema().fields(), schema.fields());
        let mut actual = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            assert!(memory.snapshot().current_bytes > 0);
            actual.extend(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .iter()
                    .copied(),
            );
            drop(batch);
        }
        assert_eq!(actual, values);
        assert_eq!(metrics.snapshot().row_groups_considered, 8);
        assert_eq!(metrics.snapshot().row_groups_selected, 8);
        drop(source);
        assert_eq!(memory.snapshot().current_bytes, 0);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn local_parquet_read_ahead_respects_memory_limit_and_cancellation() {
        let fixture = fixture();
        let path = fixture.directory.join("read-ahead-failures.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from((0_i64..32).collect::<Vec<_>>()))],
        )
        .unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(4)
            .build();
        let mut writer = ArrowWriter::try_new(
            File::create(&path).unwrap(),
            schema.clone(),
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let constrained = QueryMemoryPool::new("local-parquet-row-group-budget", 1).unwrap();
        let (mut source, _) = plan_local_parquet_parallel_scan(
            path.to_str().unwrap(),
            Arc::clone(&schema),
            None,
            None,
            4,
            Some(&constrained),
        )
        .unwrap()
        .unwrap();
        assert!(matches!(
            source.next_batch(),
            Err(KaveonError::MemoryLimit(_))
        ));
        drop(source);
        assert_eq!(constrained.snapshot().current_bytes, 0);

        let canceled =
            QueryMemoryPool::new("local-parquet-row-group-cancel", 16 * 1024 * 1024).unwrap();
        canceled.set_cancellation_probe(|| true).unwrap();
        let (mut source, _) = plan_local_parquet_parallel_scan(
            path.to_str().unwrap(),
            schema,
            None,
            None,
            4,
            Some(&canceled),
        )
        .unwrap()
        .unwrap();
        let error = source.next_batch().unwrap_err().to_string();
        assert!(error.contains("canceled"), "{error}");
        drop(source);
        assert_eq!(canceled.snapshot().current_bytes, 0);
    }

    #[test]
    fn parallel_integer_sum_matches_serial_overflow_after_mixed_sign_partial_merge() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let make_input = |values: &[i64]| {
            let batches = values
                .iter()
                .copied()
                .map(|value| {
                    RecordBatch::try_new(
                        schema.clone(),
                        vec![Arc::new(Int64Array::from(vec![value]))],
                    )
                    .unwrap()
                })
                .collect::<Vec<_>>();
            Box::new(TestBatches {
                schema: schema.clone(),
                batches: batches.clone().into(),
            }) as Box<dyn BatchOperator>
        };
        let aggregates = vec![AggExpr::new(AggFunc::Sum, "value")];

        let mut serial_cancellation = kaveon_exec::partitioned::hash_aggregate(
            make_input(&[i64::MAX, 1, -1]),
            vec![],
            aggregates.clone(),
            None,
        )
        .unwrap();
        let serial_cancellation = collect_batches(&mut *serial_cancellation).unwrap();
        let mut parallel_cancellation = parallel_partial_aggregate(
            make_input(&[i64::MAX, 1, -1]),
            vec![],
            aggregates.clone(),
            QueryMemoryPool::new("parallel-sum-cancellation-test", 16 * 1024 * 1024).unwrap(),
            2,
        )
        .unwrap();
        let parallel_cancellation = collect_batches(&mut *parallel_cancellation).unwrap();
        assert_eq!(
            serial_cancellation[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            i64::MAX
        );
        assert_eq!(
            parallel_cancellation[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            i64::MAX
        );

        let mut serial = kaveon_exec::partitioned::hash_aggregate(
            make_input(&[i64::MAX, 1]),
            vec![],
            aggregates.clone(),
            None,
        )
        .unwrap();
        let serial_error = collect_batches(&mut *serial).unwrap_err().to_string();

        let pool = QueryMemoryPool::new("parallel-sum-overflow-test", 16 * 1024 * 1024).unwrap();
        let mut parallel =
            parallel_partial_aggregate(make_input(&[i64::MAX, 1]), vec![], aggregates, pool, 2)
                .unwrap();
        let parallel_error = collect_batches(&mut *parallel).unwrap_err().to_string();

        assert!(
            serial_error.contains("integer SUM overflow"),
            "{serial_error}"
        );
        assert_eq!(parallel_error, serial_error);
    }

    fn fixture() -> Fixture {
        let directory =
            std::env::temp_dir().join(format!("kaveon-server-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1, 2, 100, 101]))],
        )
        .unwrap();
        let properties = WriterProperties::builder()
            .set_max_row_group_size(2)
            .build();
        let mut writer = ArrowWriter::try_new(
            File::create(directory.join("items.parquet")).unwrap(),
            Arc::clone(&schema),
            Some(properties),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let mut memory = MemoryCatalog::new(
            "test",
            StorageType::Local {
                base_path: directory.clone(),
            },
        )
        .with_schema("default");
        memory
            .register_table(
                "default",
                TableMeta {
                    name: "items".into(),
                    arrow_schema: schema,
                    location: "items.parquet".into(),
                    access: AccessPattern::Shortcut,
                    format: DataFormat::Parquet,
                },
            )
            .unwrap();
        memory
            .register_table(
                "default",
                TableMeta {
                    name: "customers".into(),
                    arrow_schema: Arc::new(Schema::new(vec![Field::new(
                        "id",
                        DataType::Int64,
                        false,
                    )])),
                    location: "items.parquet".into(),
                    access: AccessPattern::Shortcut,
                    format: DataFormat::Parquet,
                },
            )
            .unwrap();
        let mut catalog = CatalogManager::new("test", "default");
        catalog.register_catalog(Box::new(memory));
        Fixture { directory, catalog }
    }

    #[test]
    fn skewed_correlated_four_way_join_reorders_without_changing_exact_rows_or_schema() {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-optimizer-skewed-four-way-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).unwrap();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("k", DataType::Int64, false),
            Field::new("flag", DataType::Int64, false),
            Field::new("segment", DataType::Int64, false),
            Field::new("active", DataType::Int64, false),
        ]));

        fn write_rows(
            path: &std::path::Path,
            schema: Arc<Schema>,
            rows: &[(i64, i64, i64, i64, i64)],
        ) {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from_iter_values(rows.iter().map(|row| row.0))),
                    Arc::new(Int64Array::from_iter_values(rows.iter().map(|row| row.1))),
                    Arc::new(Int64Array::from_iter_values(rows.iter().map(|row| row.2))),
                    Arc::new(Int64Array::from_iter_values(rows.iter().map(|row| row.3))),
                    Arc::new(Int64Array::from_iter_values(rows.iter().map(|row| row.4))),
                ],
            )
            .unwrap();
            let mut writer =
                ArrowWriter::try_new(File::create(path).unwrap(), schema, None).unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }

        // Keys are intentionally skewed: a and b have 90 rows for key 1,
        // while only 10 rows each use key 2. Their written first join creates
        // 8,200 rows; the selective c/d branch reaches key 2 directly.
        let a = (0..100)
            .map(|id| (id, if id < 90 { 1 } else { 2 }, 0, 0, 0))
            .collect::<Vec<_>>();
        let b = (100..200)
            .map(|id| (id, if id < 190 { 1 } else { 2 }, 0, 0, 0))
            .collect::<Vec<_>>();
        // flag and segment are positively correlated: five rows satisfy both,
        // rather than the 25% conjunction an independence assumption suggests.
        let c = (0..11)
            .map(|index| {
                let (key, flag, segment) = match index {
                    0..=4 => (2, 1, 1),
                    5 => (1, 1, 0),
                    _ => (1, 0, 0),
                };
                (200 + index, key, flag, segment, 0)
            })
            .collect::<Vec<_>>();
        let d = (0..11)
            .map(|index| {
                (
                    300 + index,
                    if index == 10 { 2 } else { 1 },
                    0,
                    0,
                    i64::from(index == 10),
                )
            })
            .collect::<Vec<_>>();

        for (name, rows) in [("a", &a), ("b", &b), ("c", &c), ("d", &d)] {
            write_rows(
                &directory.join(format!("{name}.parquet")),
                Arc::clone(&schema),
                rows,
            );
        }
        let mut memory = MemoryCatalog::new(
            "test",
            StorageType::Local {
                base_path: directory.clone(),
            },
        )
        .with_schema("default");
        for name in ["a", "b", "c", "d"] {
            memory
                .register_table(
                    "default",
                    TableMeta {
                        name: name.into(),
                        arrow_schema: Arc::clone(&schema),
                        location: format!("{name}.parquet"),
                        access: AccessPattern::Shortcut,
                        format: DataFormat::Parquet,
                    },
                )
                .unwrap();
        }
        let mut catalog = CatalogManager::new("test", "default");
        catalog.register_catalog(Box::new(memory));

        let sql = "SELECT a.id AS aid, c.id AS cid, d.id AS did \
                   FROM a a JOIN b b ON a.k=b.k \
                   JOIN c c ON b.k=c.k JOIN d d ON c.k=d.k \
                   WHERE c.flag=1 AND c.segment=1 AND d.active=1";
        let mut parsed = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
        qualify_tables(&mut parsed, "test", "default");
        let baseline_plan = kaveon_optim::rules::push_filter_down(parsed.clone());
        let optimized_plan = kaveon_optim::statistics::optimize_with_statistics(
            baseline_plan.clone(),
            &mut |table| {
                let rows = if table.ends_with(".a") || table.ends_with(".b") {
                    100
                } else {
                    11
                };
                Some(
                    kaveon_optim::statistics::RelationStatistics::exact_with_bytes(
                        rows,
                        vec![
                            "id".into(),
                            "k".into(),
                            "flag".into(),
                            "segment".into(),
                            "active".into(),
                        ],
                        rows * 64,
                    ),
                )
            },
        );

        fn leaf_tables(plan: &LogicalPlan, leaves: &mut Vec<String>) {
            match plan {
                LogicalPlan::Scan { table, .. } => leaves.push(table.clone()),
                LogicalPlan::Join { left, right, .. } => {
                    leaf_tables(left, leaves);
                    leaf_tables(right, leaves);
                }
                LogicalPlan::Project { input, .. }
                | LogicalPlan::Filter { input, .. }
                | LogicalPlan::Sort { input, .. }
                | LogicalPlan::Limit { input, .. }
                | LogicalPlan::Distinct { input, .. } => leaf_tables(input, leaves),
                _ => {}
            }
        }
        fn has_selective_pair(plan: &LogicalPlan) -> bool {
            match plan {
                LogicalPlan::Join { left, right, .. } => {
                    let mut left_leaves = Vec::new();
                    let mut right_leaves = Vec::new();
                    leaf_tables(left, &mut left_leaves);
                    leaf_tables(right, &mut right_leaves);
                    let left_is_c = left_leaves.len() == 1 && left_leaves[0].ends_with(".c");
                    let right_is_d = right_leaves.len() == 1 && right_leaves[0].ends_with(".d");
                    let left_is_d = left_leaves.len() == 1 && left_leaves[0].ends_with(".d");
                    let right_is_c = right_leaves.len() == 1 && right_leaves[0].ends_with(".c");
                    (left_is_c && right_is_d)
                        || (left_is_d && right_is_c)
                        || has_selective_pair(left)
                        || has_selective_pair(right)
                }
                LogicalPlan::Project { input, .. }
                | LogicalPlan::Filter { input, .. }
                | LogicalPlan::Sort { input, .. }
                | LogicalPlan::Limit { input, .. }
                | LogicalPlan::Distinct { input, .. } => has_selective_pair(input),
                _ => false,
            }
        }
        assert!(
            has_selective_pair(&optimized_plan),
            "cost-based order should join the 11-row c/d branch before the 100-row a/b pair: {optimized_plan:?}"
        );

        fn run(
            plan: &LogicalPlan,
            catalog: &CatalogManager,
        ) -> (Vec<String>, Vec<(i64, i64, i64)>) {
            let mut planned = plan_query(plan, catalog).unwrap();
            let batches = collect_batches(&mut *planned.operator).unwrap();
            let schema = batches
                .first()
                .expect("fixture query returns rows")
                .schema()
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect::<Vec<_>>();
            let mut rows = batches
                .iter()
                .flat_map(|batch| {
                    let aid = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap();
                    let cid = batch
                        .column(1)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap();
                    let did = batch
                        .column(2)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap();
                    (0..batch.num_rows())
                        .map(|index| (aid.value(index), cid.value(index), did.value(index)))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            rows.sort_unstable();
            (schema, rows)
        }

        let (baseline_schema, baseline_rows) = run(&baseline_plan, &catalog);
        let (optimized_schema, optimized_rows) = run(&optimized_plan, &catalog);
        assert_eq!(optimized_schema, vec!["aid", "cid", "did"]);
        assert_eq!(optimized_schema, baseline_schema);
        assert_eq!(optimized_rows, baseline_rows);
        assert_eq!(optimized_rows.len(), 500);

        // Missing or stale statistics must fail closed to the un-reordered
        // plan; optimization may not invent selectivity to justify a rewrite.
        let no_stats =
            kaveon_optim::statistics::optimize_with_statistics(baseline_plan.clone(), &mut |_| {
                None
            });
        assert_eq!(format!("{no_stats:?}"), format!("{baseline_plan:?}"));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn direct_local_delta_grouping_uses_dictionary_keys_and_preserves_null_groups() {
        fn grouped_input(plan: &LogicalPlan) -> (&LogicalPlan, &[Expr]) {
            let plan = match plan {
                LogicalPlan::Project { input, .. } => input.as_ref(),
                plan => plan,
            };
            let LogicalPlan::Aggregate {
                input, group_by, ..
            } = plan
            else {
                panic!("expected grouped aggregate plan");
            };
            (input, group_by)
        }

        let directory = std::env::temp_dir().join(format!(
            "kaveon-server-delta-grouping-{}",
            uuid::Uuid::new_v4()
        ));
        let delta = directory.join("events");
        fs::create_dir_all(delta.join("_delta_log")).unwrap();
        let schema = Arc::new(Schema::new(vec![
            Field::new("region", DataType::Utf8, true),
            Field::new("channel", DataType::Utf8, true),
            Field::new("value", DataType::Int64, true),
        ]));
        let regions = [
            Some("east"),
            Some("west"),
            None,
            Some("east"),
            Some("east"),
            Some("west"),
            None,
            Some("east"),
        ];
        let channels = [
            Some("web"),
            Some("web"),
            Some("store"),
            None,
            Some("web"),
            Some("web"),
            Some("store"),
            None,
        ];
        let mut region_values = Vec::with_capacity(12_000);
        let mut channel_values = Vec::with_capacity(12_000);
        let mut values = Vec::with_capacity(12_000);
        for row in 0..12_000 {
            region_values.push(regions[row % regions.len()]);
            channel_values.push(channels[row % channels.len()]);
            values.push(match row % 8 {
                0 => Some(i64::MAX),
                1 => Some(1),
                2 => Some(-i64::MAX),
                3 => Some(1),
                4 => Some(-i64::MAX),
                5 => Some(1),
                6 => Some(i64::MAX),
                _ => None,
            });
        }
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(region_values)),
                Arc::new(StringArray::from(channel_values)),
                Arc::new(Int64Array::from(values)),
            ],
        )
        .unwrap();
        for file_index in 0..3 {
            let properties = WriterProperties::builder()
                .set_dictionary_enabled(true)
                .set_max_row_group_size(6_000)
                .build();
            let mut writer = ArrowWriter::try_new(
                File::create(delta.join(format!("part-{file_index:05}.parquet"))).unwrap(),
                schema.clone(),
                Some(properties),
            )
            .unwrap();
            writer
                .write(&batch.slice(file_index * 4_000, 4_000))
                .unwrap();
            writer.close().unwrap();
        }

        let delta_schema = serde_json::json!({
            "type": "struct",
            "fields": [
                {"name":"region","type":"string","nullable":true,"metadata":{}},
                {"name":"channel","type":"string","nullable":true,"metadata":{}},
                {"name":"value","type":"long","nullable":true,"metadata":{}}
            ]
        });
        let metadata = serde_json::json!({
            "metaData": {
                "id": "grouping-test",
                "schemaString": delta_schema.to_string(),
                "partitionColumns": [],
                "configuration": {}
            }
        });
        let protocol = serde_json::json!({"protocol":{"minReaderVersion":1,"minWriterVersion":2}});
        let mut actions = vec![protocol, metadata];
        actions.extend((0..3).map(|file_index| {
            serde_json::json!({"add":{"path":format!("part-{file_index:05}.parquet")}})
        }));
        fs::write(
            delta.join("_delta_log/00000000000000000000.json"),
            actions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let mut memory = MemoryCatalog::new(
            "grouping",
            StorageType::Local {
                base_path: directory.clone(),
            },
        )
        .with_schema("default");
        memory
            .register_table(
                "default",
                TableMeta {
                    name: "events".into(),
                    arrow_schema: schema,
                    location: "events".into(),
                    access: AccessPattern::Shortcut,
                    format: DataFormat::Delta,
                },
            )
            .unwrap();
        let mut catalog = CatalogManager::new("grouping", "default");
        catalog.register_catalog(Box::new(memory));

        let plan_for = |sql: &str| kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
        let grouped = plan_for(
            "SELECT region, SUM(value) AS total FROM grouping.default.events GROUP BY region",
        );
        let (input, group_by) = grouped_input(&grouped);
        let source =
            plan_direct_grouped_local_delta_scan(input, group_by, &catalog, &SourcePins::default())
                .unwrap()
                .expect("direct local Delta scan should use grouped read");
        assert!(matches!(
            source.operator.schema().field(0).data_type(),
            DataType::Dictionary(_, value) if value.as_ref() == &DataType::Utf8
        ));

        let mut planned = plan_query(&grouped, &catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].schema().field(0).name(), "region");
        assert_eq!(batches[0].schema().field(1).name(), "total");
        assert_eq!(batches[0].schema().field(0).data_type(), &DataType::Utf8);
        assert_eq!(batches[0].schema().field(1).data_type(), &DataType::Int64);
        let keys = arrow::compute::cast(batches[0].column(0), &DataType::Utf8).unwrap();
        let keys = keys.as_any().downcast_ref::<StringArray>().unwrap();
        let totals = batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let mut actual = (0..batches[0].num_rows())
            .map(|row| {
                (
                    (!keys.is_null(row)).then(|| keys.value(row).to_owned()),
                    totals.value(row),
                )
            })
            .collect::<Vec<_>>();
        actual.sort();
        assert_eq!(
            actual,
            [
                (None, 0),
                (Some("east".to_owned()), 1_500),
                (Some("west".to_owned()), 3_000),
            ]
        );

        let run_parallel_delta_sum = |logical: &LogicalPlan| {
            let logical = match logical {
                LogicalPlan::Project { input, .. } => input.as_ref(),
                logical => logical,
            };
            let LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } = logical
            else {
                panic!("expected aggregate plan")
            };
            let pool = QueryMemoryPool::new("local-delta-reader-test", 64 * 1024 * 1024).unwrap();
            let (planned, parallel_read) = plan_direct_local_delta_aggregate_scan(
                input,
                group_by,
                aggregates,
                &catalog,
                &SourcePins::default(),
                Some(&pool),
                2,
            )
            .unwrap()
            .expect("supported direct Delta SUM shape should be accepted");
            assert!(parallel_read, "fixture has three active data files");
            let group_columns = group_by
                .iter()
                .map(|expression| match expression {
                    Expr::Column(name) => resolve_column_name(planned.operator.schema(), name),
                    _ => panic!("test uses direct grouping columns"),
                })
                .collect::<Result<Vec<_>>>()
                .unwrap();
            let aggregate_expressions = aggregates
                .iter()
                .map(|aggregate| logical_agg_to_exec(aggregate, planned.operator.schema()))
                .collect::<Result<Vec<_>>>()
                .unwrap();
            let mut aggregate = parallel_partial_aggregate(
                planned.operator,
                group_columns,
                aggregate_expressions,
                pool,
                2,
            )
            .unwrap();
            collect_batches(&mut *aggregate).unwrap()
        };
        let canonical_rows = |batches: &[RecordBatch]| {
            let mut rows = batches
                .iter()
                .flat_map(|batch| {
                    (0..batch.num_rows()).map(move |row| {
                        (0..batch.num_columns())
                            .map(|column| {
                                arrow::util::display::array_value_to_string(
                                    batch.column(column),
                                    row,
                                )
                                .unwrap()
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert_eq!(
            canonical_rows(&run_parallel_delta_sum(&grouped)),
            canonical_rows(&batches)
        );

        let ungrouped = plan_for("SELECT SUM(value) AS total FROM grouping.default.events");
        let mut serial_ungrouped_plan = plan_query(&ungrouped, &catalog).unwrap();
        let serial_ungrouped = collect_batches(&mut *serial_ungrouped_plan.operator).unwrap();
        assert_eq!(
            canonical_rows(&run_parallel_delta_sum(&ungrouped)),
            canonical_rows(&serial_ungrouped)
        );
        assert_eq!(
            arrow::util::display::array_value_to_string(serial_ungrouped[0].column(0), 0).unwrap(),
            "4500"
        );

        let pair = plan_for(
            "SELECT region, channel, SUM(value) AS total FROM grouping.default.events GROUP BY region, channel",
        );
        let (input, group_by) = grouped_input(&pair);
        let source =
            plan_direct_grouped_local_delta_scan(input, group_by, &catalog, &SourcePins::default())
                .unwrap()
                .expect("direct local Delta pair scan should use grouped read");
        assert!(group_by.iter().all(|key| {
            let Expr::Column(name) = key else {
                return false;
            };
            let name = resolve_column_name(source.operator.schema(), name).unwrap();
            matches!(
                source.operator.schema().field_with_name(&name).unwrap().data_type(),
                DataType::Dictionary(_, value) if value.as_ref() == &DataType::Utf8
            )
        }));

        let mut planned = plan_query(&pair, &catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        assert_eq!(
            canonical_rows(&run_parallel_delta_sum(&pair)),
            canonical_rows(&batches)
        );
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].num_rows(), 4);
        assert_eq!(batches[0].schema().field(0).data_type(), &DataType::Utf8);
        assert_eq!(batches[0].schema().field(1).data_type(), &DataType::Utf8);
        let regions = arrow::compute::cast(batches[0].column(0), &DataType::Utf8).unwrap();
        let regions = regions.as_any().downcast_ref::<StringArray>().unwrap();
        let channels = arrow::compute::cast(batches[0].column(1), &DataType::Utf8).unwrap();
        let channels = channels.as_any().downcast_ref::<StringArray>().unwrap();
        let totals = batches[0]
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let mut actual = (0..batches[0].num_rows())
            .map(|row| {
                (
                    (!regions.is_null(row)).then(|| regions.value(row)),
                    (!channels.is_null(row)).then(|| channels.value(row)),
                    (!totals.is_null(row)).then(|| totals.value(row)),
                )
            })
            .collect::<Vec<_>>();
        actual.sort();
        assert_eq!(
            actual,
            [
                (None, Some("store"), Some(0)),
                (Some("east"), None, Some(1_500)),
                (Some("east"), Some("web"), Some(0)),
                (Some("west"), Some("web"), Some(3_000)),
            ]
        );

        let filtered = plan_for(
            "SELECT region, SUM(value) FROM grouping.default.events WHERE value > 0 GROUP BY region",
        );
        let (input, group_by) = grouped_input(&filtered);
        assert!(plan_direct_grouped_local_delta_scan(
            input,
            group_by,
            &catalog,
            &SourcePins::default(),
        )
        .unwrap()
        .is_none());

        let aliased = plan_for(
            "SELECT e.region, SUM(e.value) FROM grouping.default.events AS e GROUP BY e.region",
        );
        let (input, group_by) = grouped_input(&aliased);
        assert!(plan_direct_grouped_local_delta_scan(
            input,
            group_by,
            &catalog,
            &SourcePins::default(),
        )
        .unwrap()
        .is_none());

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn column_names_resolve_to_the_field_they_denote() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("customer.c_name", DataType::Utf8, true),
            Field::new("orders.o_custkey", DataType::Int64, true),
            Field::new("flat", DataType::Int64, true),
        ]));
        // A bare name over a join output is that output's qualified field;
        // a qualified name over a bare field is the bare field.
        assert_eq!(
            resolve_column_name(&schema, "c_name").unwrap(),
            "customer.c_name"
        );
        assert_eq!(
            resolve_column_name(&schema, "orders.o_custkey").unwrap(),
            "orders.o_custkey"
        );
        assert_eq!(resolve_column_name(&schema, "t.flat").unwrap(), "flat");
        assert!(
            resolve_column_name(&schema, "missing")
                .unwrap_err()
                .to_string()
                .contains("not found")
        );
        let twice = Arc::new(Schema::new(vec![
            Field::new("n1.n_name", DataType::Utf8, true),
            Field::new("n2.n_name", DataType::Utf8, true),
        ]));
        assert!(
            resolve_column_name(&twice, "n_name")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
    }
    #[test]
    fn metadata_count_sql_is_exact_snapshot_pinned_and_filter_safe() {
        let mut fixture = fixture();
        let schema = fixture
            .catalog
            .resolve_table(&TableReference::parse("test.default.items"))
            .unwrap()
            .table
            .arrow_schema
            .clone();
        let mut writer = ArrowWriter::try_new(
            File::create(fixture.directory.join("empty.parquet")).unwrap(),
            schema.clone(),
            None,
        )
        .unwrap();
        writer
            .write(&RecordBatch::new_empty(schema.clone()))
            .unwrap();
        writer.close().unwrap();
        let delta = fixture.directory.join("delta");
        fs::create_dir_all(delta.join("_delta_log")).unwrap();
        for name in ["a.parquet", "b.parquet"] {
            fs::copy(fixture.directory.join("items.parquet"), delta.join(name)).unwrap();
        }
        let logical_schema = serde_json::json!({"type":"struct","fields":[{"name":"id","type":"long","nullable":true,"metadata":{}}]});
        let actions = [
            serde_json::json!({"protocol":{"minReaderVersion":1,"minWriterVersion":2}}),
            serde_json::json!({"metaData":{"id":"count-test","schemaString":logical_schema.to_string(),"partitionColumns":[],"configuration":{}}}),
            serde_json::json!({"add":{"path":"a.parquet"}}),
            serde_json::json!({"add":{"path":"b.parquet"}}),
        ];
        fs::write(
            delta.join("_delta_log/00000000000000000000.json"),
            actions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let mut catalog = MemoryCatalog::new(
            "counts",
            StorageType::Local {
                base_path: fixture.directory.clone(),
            },
        )
        .with_schema("default");
        for (name, location, format) in [
            ("empty", "empty.parquet", DataFormat::Parquet),
            ("delta", "delta", DataFormat::Delta),
        ] {
            catalog
                .register_table(
                    "default",
                    TableMeta {
                        name: name.into(),
                        arrow_schema: schema.clone(),
                        location: location.into(),
                        access: AccessPattern::Shortcut,
                        format,
                    },
                )
                .unwrap();
        }
        fixture.catalog.register_catalog(Box::new(catalog));
        let plan_sql = |sql| {
            let plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            plan_query(&plan, &fixture.catalog)
        };
        let count = |mut planned: PlannedQuery| {
            let batches = collect_batches(&mut *planned.operator).unwrap();
            assert_eq!(batches.len(), 1);
            batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .unwrap()
                .value(0)
        };
        let plain = plan_sql("SELECT COUNT(*) AS total FROM test.default.items").unwrap();
        assert!(plain.scan_metrics.is_empty());
        assert_eq!(plain.operator.schema().field(0).name(), "total");
        assert_eq!(count(plain), 4);
        let dashboard =
            plan_sql("SELECT COUNT(*) AS total FROM test.default.items LIMIT 1").unwrap();
        assert!(dashboard.scan_metrics.is_empty());
        assert_eq!(dashboard.operator.schema().field(0).name(), "total");
        assert_eq!(count(dashboard), 4);
        assert_eq!(
            count(plan_sql("SELECT COUNT(*) FROM counts.default.empty").unwrap()),
            0
        );
        for (sql, expected) in [
            ("SELECT COUNT(*) FROM test.default.items WHERE id > 100", 1),
            ("SELECT COUNT(id) FROM test.default.items", 4),
            ("SELECT COUNT(DISTINCT id) FROM test.default.items", 4),
        ] {
            let planned = plan_sql(sql).unwrap();
            assert!(
                !planned.scan_metrics.is_empty(),
                "{sql} must retain scan execution"
            );
            assert_eq!(count(planned), expected);
        }
        let pinned = plan_sql("SELECT COUNT(*) FROM counts.default.delta").unwrap();
        fs::write(
            delta.join("_delta_log/00000000000000000001.json"),
            r#"{"remove":{"path":"b.parquet"}}"#,
        )
        .unwrap();
        assert_eq!(count(pinned), 8);
        assert_eq!(
            count(plan_sql("SELECT COUNT(*) FROM counts.default.delta").unwrap()),
            4
        );
        fs::write(
            delta.join("_delta_log/00000000000000000002.json"),
            r#"{"remove":{"path":"a.parquet"}}"#,
        )
        .unwrap();
        assert_eq!(
            count(plan_sql("SELECT COUNT(*) FROM counts.default.delta").unwrap()),
            0
        );
        fs::write(delta.join("_delta_log/00000000000000000003.json"), r#"{"protocol":{"minReaderVersion":3,"minWriterVersion":7,"readerFeatures":["deletionVectors"]}}"#).unwrap();
        assert!(plan_sql("SELECT COUNT(*) FROM counts.default.delta").is_err());
    }

    #[test]
    fn grouped_statement_honours_the_query_parallelism_ceiling() {
        // The ceiling rides on the pool: the planner asks the pool, not the
        // process, so a statement that lowered its parallelism runs the
        // serial aggregate and produces the same groups.
        let fixture = fixture();
        let sql = "SELECT id, COUNT(*), SUM(id) FROM items GROUP BY id ORDER BY id";
        let mut rows_by_ceiling = Vec::new();
        for ceiling in [None, Some(1)] {
            let pool = QueryMemoryPool::new("parallelism-ceiling", 64 * 1024 * 1024).unwrap();
            if let Some(threads) = ceiling {
                kaveon_exec::local_parallel::set_query_parallelism(&pool, threads).unwrap();
                assert_eq!(
                    kaveon_exec::local_parallel::query_parallelism(Some(&pool)).unwrap(),
                    threads
                );
            }
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            qualify_tables(&mut plan, "test", "default");
            let mut planned = plan_query_with_memory(&plan, &fixture.catalog, &pool).unwrap();
            let batches = collect_batches(&mut *planned.operator).unwrap();
            let rows = batches
                .iter()
                .flat_map(|batch| {
                    (0..batch.num_rows()).map(move |row| {
                        (0..batch.num_columns())
                            .map(|column| {
                                arrow::util::display::array_value_to_string(
                                    batch.column(column),
                                    row,
                                )
                                .unwrap()
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 4, "{ceiling:?}");
            rows_by_ceiling.push(rows);
        }
        assert_eq!(rows_by_ceiling[0], rows_by_ceiling[1]);
    }

    #[test]
    fn parallel_sql_aggregates_preserve_projection_bindings() {
        const CHILD: &str = "KAVEON_PARALLEL_SQL_REGRESSION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "planner::tests::parallel_sql_aggregates_preserve_projection_bindings",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("KAVEON_LOCAL_PARALLELISM", "4")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let fixture = fixture();
        let pool = QueryMemoryPool::new("parallel-sql-regression", 64 * 1024 * 1024).unwrap();
        for sql in [
            "SELECT COUNT(*), SUM(id), MIN(id), MAX(id), AVG(id) FROM items",
            "SELECT COUNT(DISTINCT id), SUM(DISTINCT id) FROM items",
            "SELECT id, COUNT(*), SUM(id) FROM items GROUP BY id ORDER BY id",
            "SELECT COUNT(*) AS total, SUM(id) AS amount FROM items WHERE id > 100",
            "SELECT COUNT(*), SUM(id) FROM items WHERE id > 1000",
            "SELECT COUNT(*), SUM(i.id) FROM items i JOIN customers c ON i.id=c.id",
        ] {
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            qualify_tables(&mut plan, "test", "default");
            let mut planned = plan_query_with_memory(&plan, &fixture.catalog, &pool).unwrap();
            let expected_schema = planned.operator.schema().clone();
            let batches = collect_batches(&mut *planned.operator).unwrap();
            assert!(!batches.is_empty(), "{sql}");
            for batch in &batches {
                assert_eq!(batch.schema(), expected_schema, "{sql}");
            }
            let first = &batches[0];
            if sql.contains("GROUP BY") {
                assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 4);
            } else {
                let count = first
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow::array::Int64Array>()
                    .unwrap()
                    .value(0);
                assert_eq!(
                    count,
                    if sql.contains("> 1000") {
                        0
                    } else if sql.contains("> 100") {
                        1
                    } else {
                        4
                    },
                    "{sql}"
                );
                let sum = first
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap();
                if sql.contains("> 1000") {
                    assert!(arrow::array::Array::is_null(sum, 0));
                } else {
                    assert_eq!(
                        sum.value(0),
                        if sql.contains("> 100") { 101 } else { 204 },
                        "{sql}"
                    );
                }
            }
            drop(planned);
        }
    }

    #[test]
    fn having_count_star_binds_to_the_node_local_aggregate_output() {
        // The node-local HashAggregate names COUNT(*) `count_*`; the
        // fragment names it `count_star`. A HAVING on the local path binds
        // to the former, at the top of the predicate and nested in it.
        let fixture = fixture();
        for (sql, expected_rows) in [
            (
                "SELECT id, COUNT(*) AS n FROM items GROUP BY id HAVING COUNT(*) > 0 ORDER BY id",
                4,
            ),
            (
                "SELECT id, COUNT(*) AS n FROM items GROUP BY id HAVING COUNT(*) > 1",
                0,
            ),
            (
                "SELECT id FROM items GROUP BY id HAVING COUNT(*) * 2 = 2 AND SUM(id) > 50 ORDER BY id",
                2,
            ),
        ] {
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            qualify_tables(&mut plan, "test", "default");
            let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
            let batches = collect_batches(&mut *planned.operator).unwrap();
            assert_eq!(
                batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
                expected_rows,
                "{sql}"
            );
        }
    }

    #[test]
    fn top_n_keys_bind_aggregate_calls_to_their_outputs() {
        let fragments = executable_fragments(
            "SELECT id, COUNT(*) FROM items GROUP BY id ORDER BY COUNT(*) DESC LIMIT 3",
        );
        let top_n = fragments
            .values()
            .flat_map(|fragment| fragment.nodes.iter())
            .find_map(|node| match &node.operator {
                FragmentOperator::TopN { keys, .. } => Some(keys.clone()),
                _ => None,
            })
            .expect("ORDER BY ... LIMIT plans a TopN");
        // The SQL layer binds the repeated select item to its output name.
        assert_eq!(top_n[0].expression, Expr::Column("expr_1".into()));
        assert!(!top_n[0].ascending);
    }

    #[test]
    fn an_unordered_limit_is_applied_on_every_fragment() {
        // Without this each worker scanned its whole partition and uploaded
        // every row, and the limit was applied once after the global
        // exchange -- a billion rows moved to return one.
        let fixture = fixture();
        let mut plan =
            kaveon_sql::logical_plan::sql_to_logical_plan("SELECT id FROM items LIMIT 2").unwrap();
        qualify_tables(&mut plan, "test", "default");
        let fragments = build_executable_fragments("q-test", &plan, &fixture.catalog, 2).unwrap();
        let limits = fragments
            .values()
            .flat_map(|fragment| fragment.nodes.iter())
            .filter(|node| matches!(node.operator, FragmentOperator::Limit { limit: 2 }))
            .count();
        assert!(
            limits >= 2,
            "the limit should bound the scanning fragment as well as the final one, saw {limits}"
        );
        let scan_batch_hints = fragments
            .values()
            .flat_map(|fragment| fragment.nodes.iter())
            .filter_map(|node| match &node.operator {
                FragmentOperator::Scan(scan) => scan.batch_size_rows,
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(scan_batch_hints, vec![2]);
        fn contains_scan(node: &kaveon_core::PlanNode) -> bool {
            node.operator == "Scan" || node.children.iter().any(contains_scan)
        }
        let graph = build_stage_graph("q-test", &plan, 2).unwrap();
        let scan_stage = graph
            .stages
            .iter()
            .find(|stage| stage.id != graph.root_stage && contains_scan(&stage.plan))
            .expect("the source fragment retains the scan");
        assert_eq!(scan_stage.task_count, 1);
    }

    #[test]
    fn an_ordered_limit_keeps_its_limit_after_the_exchange() {
        // The hazard the pushdown is guarded against: taking n rows per
        // partition before an ordering gives the wrong n. One limit only,
        // after the global exchange.
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id FROM (SELECT id FROM items ORDER BY id DESC) t LIMIT 2",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let fragments = build_executable_fragments("q-test", &plan, &fixture.catalog, 2).unwrap();
        let limits = fragments
            .values()
            .flat_map(|fragment| fragment.nodes.iter())
            .filter(|node| matches!(node.operator, FragmentOperator::Limit { .. }))
            .count();
        assert_eq!(
            limits, 1,
            "an ordered limit must not be pushed per fragment"
        );
        assert!(fragments.values().flat_map(|fragment| &fragment.nodes).all(
            |node| !matches!(&node.operator, FragmentOperator::Scan(scan) if scan.batch_size_rows.is_some())
        ));
    }

    #[test]
    fn orders_rows_recognises_what_decides_which_rows_return() {
        let scan = kaveon_sql::logical_plan::sql_to_logical_plan("SELECT id FROM items").unwrap();
        assert!(!super::orders_rows(&scan));

        let filtered =
            kaveon_sql::logical_plan::sql_to_logical_plan("SELECT id FROM items WHERE id > 1")
                .unwrap();
        assert!(!super::orders_rows(&filtered));

        // A sort anywhere beneath counts, however deeply nested.
        let sorted = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id FROM (SELECT id FROM items ORDER BY id) t WHERE id > 0",
        )
        .unwrap();
        assert!(super::orders_rows(&sorted));

        // A window function ranks within a partition, so which rows a worker
        // holds changes the answer.
        let windowed = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT row_number() OVER (ORDER BY id) AS rn FROM items",
        )
        .unwrap();
        assert!(super::orders_rows(&windowed));
    }

    #[test]
    fn plans_order_by_limit_as_top_n() {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id FROM items ORDER BY id DESC LIMIT 2",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        let values = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(values.values(), &[101, 100]);
    }

    #[test]
    fn pushes_filter_to_parquet_and_retains_row_filter() {
        let fixture = fixture();
        let mut plan =
            kaveon_sql::logical_plan::sql_to_logical_plan("SELECT id FROM items WHERE id > 50")
                .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let plan = kaveon_optim::rules::push_filter_down(plan);
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let metrics = planned.scan_metrics[0].clone();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 2);
        assert_eq!(metrics.snapshot().row_groups_pruned(), 1);
    }

    #[test]
    fn qualifies_only_unqualified_table_references() {
        let mut plan = LogicalPlan::Scan {
            table: "items".into(),
            alias: None,
            columns: None,
        };
        qualify_tables(&mut plan, "test", "default");
        assert!(matches!(
            plan,
            LogicalPlan::Scan { ref table, .. } if table == "test.default.items"
        ));
    }

    fn graph(sql: &str) -> StageGraph {
        let plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
        build_stage_graph("query-1", &plan, 4).unwrap()
    }

    fn executable_fragments(sql: &str) -> BTreeMap<StageId, ExecutableFragment> {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
        qualify_tables(&mut plan, "test", "default");
        build_executable_fragments("query-1", &plan, &fixture.catalog, 4).unwrap()
    }

    #[test]
    fn translates_grouped_aggregate_into_partial_and_final_fragments() {
        let fragments = executable_fragments("SELECT id, AVG(id) FROM items GROUP BY id");
        assert_eq!(fragments.len(), 2);
        let partial = &fragments[&StageId(0)];
        assert!(partial.nodes.iter().any(|node| matches!(
            node.operator,
            FragmentOperator::Aggregate {
                mode: AggregateMode::Partial,
                ..
            }
        )));
        let output = partial.nodes.last().unwrap();
        let FragmentOperator::ExchangeOutput(output) = &output.operator else {
            panic!("partial aggregate must terminate in exchange output");
        };
        assert!(matches!(
            &output.partitioning,
            Partitioning::Hash { columns, .. }
                if columns == &[GROUPED_AGGREGATE_STATE_KEY_COLUMN]
        ));
        let final_fragment = &fragments[&StageId(1)];
        assert!(final_fragment.nodes.iter().any(|node| matches!(
            node.operator,
            FragmentOperator::Aggregate {
                mode: AggregateMode::Final,
                ..
            }
        )));
        assert!(matches!(
            &final_fragment.nodes[0].operator,
            FragmentOperator::ExchangeInput(input) if input.exchange_id == output.exchange_id
        ));
        assert!(matches!(
            &final_fragment.nodes.last().unwrap().operator,
            FragmentOperator::Project { expressions }
                if expressions[1].expression == Expr::Column("avg_id".into())
        ));
    }

    #[test]
    fn translates_grouping_sets_into_union_stages() {
        for sql in [
            "SELECT id, COUNT(*) FROM items GROUP BY GROUPING SETS ((id), ())",
            "SELECT id, COUNT(*) FROM items GROUP BY CUBE (id)",
            "SELECT id, COUNT(*) FROM items GROUP BY ROLLUP (id)",
            "SELECT id, GROUPING(id), COUNT(*) FROM items GROUP BY GROUPING SETS ((id), ())",
            "SELECT GROUPING_ID(id), COUNT(*) FROM items GROUP BY CUBE (id)",
        ] {
            let fragments = executable_fragments(sql);
            assert!(
                fragments.values().any(|fragment| fragment
                    .nodes
                    .iter()
                    .any(|node| matches!(node.operator, FragmentOperator::Union))),
                "{sql} should create a physical UNION stage"
            );
        }
    }

    #[test]
    fn executes_grouping_id_with_branch_specific_flags() {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT GROUPING_ID(id), COUNT(*) FROM items GROUP BY CUBE (id)",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let rows = collect_batches(&mut *planned.operator)
            .unwrap()
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(move |row| {
                    (0..batch.num_columns())
                        .map(|column| {
                            arrow::util::display::array_value_to_string(batch.column(column), row)
                                .unwrap()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let mut rows = rows
            .into_iter()
            .map(|row| row.join(":"))
            .collect::<Vec<_>>();
        rows.sort();
        assert_eq!(rows, ["0:1", "0:1", "0:1", "0:1", "1:4"]);
    }

    #[test]
    fn executes_grouping_sets_grand_total() {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT COUNT(*) FROM items GROUP BY GROUPING SETS (())",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
        assert_eq!(
            batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .unwrap()
                .value(0),
            4
        );
    }

    #[test]
    fn having_and_nested_aggregate_references_bind_to_aggregate_outputs() {
        let fragments = executable_fragments(
            "SELECT id, SUM(id) * 2 AS doubled, CASE WHEN COUNT(*) > 1 THEN 'many' ELSE 'one' END AS n              FROM items GROUP BY id HAVING SUM(id) > 100 AND COUNT(*) >= 1",
        );
        let final_fragment = &fragments[&StageId(1)];
        let filter = final_fragment
            .nodes
            .iter()
            .find_map(|node| match &node.operator {
                FragmentOperator::Filter { predicate } => Some(predicate.clone()),
                _ => None,
            })
            .expect("HAVING becomes a filter on the final stage");
        // `SUM(id) * 2` computes with an aggregate, so the SQL layer lowers
        // SUM(id) to a named argument column; COUNT(*) has no argument to
        // lower and binds here to the fragment's own output name.
        assert_eq!(
            filter,
            Expr::And(
                Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("sum___kaveon_arg_0".into())),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(100))),
                }),
                Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("count_star".into())),
                    op: BinaryOp::Ge,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(1))),
                }),
            )
        );
        // The scan never receives a predicate built from aggregate outputs.
        let partial = &fragments[&StageId(0)];
        assert!(partial.nodes.iter().all(|node| match &node.operator {
            FragmentOperator::Scan(scan) => scan.predicate.is_none(),
            _ => true,
        }));
        let FragmentOperator::Project { expressions } =
            &final_fragment.nodes.last().unwrap().operator
        else {
            panic!("final stage ends in the projection");
        };
        assert_eq!(
            expressions[1].expression,
            Expr::Alias {
                expr: Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("sum___kaveon_arg_0".into())),
                    op: BinaryOp::Multiply,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(2))),
                }),
                name: "doubled".into(),
            }
        );
        let Expr::Alias { expr, .. } = &expressions[2].expression else {
            panic!("CASE keeps its alias");
        };
        let Expr::Case { when_then, .. } = expr.as_ref() else {
            panic!("CASE survives binding");
        };
        assert!(matches!(
            &when_then[0].0,
            Expr::BinaryOp { left, .. } if **left == Expr::Column("count_star".into())
        ));
    }

    #[test]
    fn exact_scan_filter_replaces_duplicate_filter_operator() {
        let fragments = executable_fragments("SELECT id FROM items WHERE id > 50");
        let mut saw_scan_predicate = false;
        let mut saw_filter = false;
        for fragment in fragments.values() {
            for node in &fragment.nodes {
                match &node.operator {
                    FragmentOperator::Scan(scan) if scan.predicate.is_some() => {
                        saw_scan_predicate = true;
                    }
                    FragmentOperator::Filter { .. } => saw_filter = true,
                    _ => {}
                }
            }
        }
        assert!(
            saw_scan_predicate,
            "the reader should receive the predicate"
        );
        assert!(
            !saw_filter,
            "the exact scan predicate replaces the Filter operator"
        );
    }

    #[test]
    fn partial_scan_filter_keeps_exact_executor_filter() {
        let fragments = executable_fragments("SELECT id FROM items WHERE id > 50 AND id + 1 < 200");
        let mut saw_scan_predicate = false;
        let mut saw_filter = false;
        for fragment in fragments.values() {
            for node in &fragment.nodes {
                match &node.operator {
                    FragmentOperator::Scan(scan) if scan.predicate.is_some() => {
                        saw_scan_predicate = true;
                    }
                    FragmentOperator::Filter { .. } => saw_filter = true,
                    _ => {}
                }
            }
        }
        assert!(
            saw_scan_predicate,
            "the supported conjunct can still be pushed"
        );
        assert!(
            saw_filter,
            "the unsupported conjunct must remain in the Filter"
        );
    }

    #[test]
    fn translates_top_n_with_matching_single_exchange() {
        let fragments = executable_fragments("SELECT id FROM items ORDER BY id DESC LIMIT 3");
        let partial = &fragments[&StageId(0)];
        assert!(
            partial
                .nodes
                .iter()
                .any(|node| matches!(node.operator, FragmentOperator::TopN { limit: 3, .. }))
        );
        assert!(matches!(
            fragments[&StageId(1)].nodes.last().unwrap().operator,
            FragmentOperator::TopN { limit: 3, .. }
        ));
    }

    #[test]
    fn translates_an_offset_window_into_a_top_n_that_retains_the_skipped_rows() {
        let fragments =
            executable_fragments("SELECT id FROM items ORDER BY id DESC OFFSET 1000 LIMIT 10");
        assert_eq!(fragments.len(), 2);
        assert!(
            fragments[&StageId(0)]
                .nodes
                .iter()
                .any(|node| matches!(node.operator, FragmentOperator::TopN { limit: 1010, .. }))
        );
        assert!(
            fragments[&StageId(1)]
                .nodes
                .iter()
                .all(|node| !matches!(node.operator, FragmentOperator::Sort { .. }))
        );
        let target = &fragments[&StageId(1)].nodes;
        assert!(matches!(
            target[target.len() - 2].operator,
            FragmentOperator::TopN { limit: 1010, .. }
        ));
        assert!(matches!(
            target.last().unwrap().operator,
            FragmentOperator::Offset { offset: 1000 }
        ));
    }

    #[test]
    fn translates_equi_and_cross_joins_with_graph_exchange_ids() {
        for (sql, expected_type, expected_broadcast) in [
            (
                "SELECT * FROM items i JOIN customers c ON i.id = c.id",
                FragmentJoinType::Inner,
                false,
            ),
            (
                "SELECT * FROM items CROSS JOIN customers",
                FragmentJoinType::Cross,
                true,
            ),
        ] {
            let fragments = executable_fragments(sql);
            let join = fragments[&StageId(2)].nodes.last().unwrap();
            assert!(matches!(
                &join.operator,
                FragmentOperator::HashJoin(spec)
                    if spec.join_type == expected_type && spec.broadcast == expected_broadcast
            ));
            assert_eq!(join.inputs, vec![FragmentNodeId(0), FragmentNodeId(1)]);
            for stage in [StageId(0), StageId(1)] {
                assert!(matches!(
                    fragments[&stage].nodes.last().unwrap().operator,
                    FragmentOperator::ExchangeOutput(_)
                ));
            }
        }
    }

    #[test]
    fn translates_outer_equi_join_residual_into_hash_join_spec() {
        let fragments = executable_fragments(
            "SELECT * FROM items i LEFT JOIN customers c ON i.id = c.id AND i.id > c.id",
        );
        let join = fragments[&StageId(2)].nodes.last().unwrap();
        let FragmentOperator::HashJoin(spec) = &join.operator else {
            panic!("expected an executable hash join");
        };
        assert_eq!(spec.join_type, FragmentJoinType::Left);
        assert_eq!(spec.left_keys, vec![Expr::Column("i.id".into())]);
        assert_eq!(spec.right_keys, vec![Expr::Column("c.id".into())]);
        assert!(matches!(
            spec.residual,
            Some(Expr::BinaryOp {
                op: BinaryOp::Gt,
                ..
            })
        ));
    }

    #[test]
    fn routes_residual_only_outer_join_to_broadcast_stage() {
        let graph = graph("SELECT * FROM items i LEFT JOIN customers c ON i.id > c.id");
        assert!(
            graph
                .stages
                .iter()
                .any(|stage| stage.plan.operator == "BroadcastHashJoin")
        );
    }

    #[test]
    fn plans_constant_array_unnest_as_a_leaf_stage() {
        let graph = graph("SELECT * FROM UNNEST(ARRAY[1, 2]) AS t(value)");
        assert!(
            graph
                .stages
                .iter()
                .any(|stage| stage.plan.operator == "Unnest")
        );
    }

    #[test]
    fn plans_correlated_lateral_unnest_as_an_input_operator() {
        let fragments = executable_fragments(
            "SELECT x.id, u.value FROM (VALUES (1)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) AS u(value)",
        );
        assert!(fragments.values().any(|fragment| {
            fragment.nodes.iter().any(|node| {
                matches!(node.operator, FragmentOperator::LateralUnnest { .. })
                    && node.inputs.len() == 1
            })
        }));
    }

    #[test]
    fn executes_correlated_lateral_unnest_per_input_row() {
        let fixture = fixture();
        let plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT x.id, u.value FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) AS u(value) ORDER BY x.id, u.value",
        )
        .unwrap();
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        let rows = batches.iter().map(|batch| batch.num_rows()).sum::<usize>();
        assert_eq!(rows, 4);
        let values = batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(values.values(), &[1, 2, 2, 3]);
    }

    #[test]
    fn executes_trino_correlated_unnest_with_ordinality_without_lateral_keyword() {
        let fixture = fixture();
        let plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT source_id, item, ordinality FROM (VALUES (1, ARRAY[10, 20]), (2, ARRAY[30])) AS source(source_id, items) CROSS JOIN UNNEST(items) WITH ORDINALITY AS expanded(item, ordinality) ORDER BY source_id, ordinality",
        )
        .expect("Trino UNNEST is implicitly lateral in a join");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        let batch = batches.first().expect("three expanded rows");
        assert_eq!(
            batches.iter().map(|batch| batch.num_rows()).sum::<usize>(),
            3
        );
        let source_ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let items = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let ordinality = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(source_ids.values(), &[1, 1, 2]);
        assert_eq!(items.values(), &[10, 20, 30]);
        assert_eq!(ordinality.values(), &[1, 2, 1]);
    }

    #[test]
    fn count_distinct_partitions_the_distinct_rows_across_workers() {
        let sql = "SELECT id, COUNT(DISTINCT id) FROM items GROUP BY id";
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
        qualify_tables(&mut plan, "test", "default");
        let plan = kaveon_optim::rules::push_projection_down(plan);
        let graph = build_stage_graph("query-1", &plan, 4).unwrap();
        fn mentions(node: &kaveon_core::PlanNode, operator: &str) -> bool {
            node.operator == operator || node.children.iter().any(|child| mentions(child, operator))
        }
        let distinct = graph
            .stages
            .iter()
            .find(|stage| mentions(&stage.plan, "PartitionedDistinct"))
            .expect("distinct spreads across the workers");
        assert_eq!(distinct.task_count, 4);
        assert!(graph.exchanges.iter().any(|exchange| {
            exchange.target_stage == distinct.id
                && matches!(
                    &exchange.partitioning,
                    Partitioning::Hash { columns, partition_count: 4 } if columns == &["id".to_owned()]
                )
        }));
        let fixture = fixture();
        let fragments = build_executable_fragments("query-1", &plan, &fixture.catalog, 4).unwrap();
        let scan_stage = &fragments[&StageId(0)];
        assert!(
            scan_stage
                .nodes
                .iter()
                .any(|node| matches!(node.operator, FragmentOperator::Distinct))
        );
        assert!(matches!(
            &scan_stage.nodes.last().unwrap().operator,
            FragmentOperator::ExchangeOutput(output)
                if matches!(output.partitioning, Partitioning::Hash { .. })
        ));
        // DISTINCT over an unprojected input keeps the single final task.
        let mut plan =
            kaveon_sql::logical_plan::sql_to_logical_plan("SELECT DISTINCT * FROM items").unwrap();
        qualify_tables(&mut plan, "test", "default");
        let graph = build_stage_graph("query-2", &plan, 4).unwrap();
        assert!(
            graph
                .stages
                .iter()
                .any(|stage| mentions(&stage.plan, "FinalDistinct"))
        );
    }

    #[test]
    fn expression_distinct_partitions_on_projected_output() {
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT DISTINCT id + 1 AS shifted FROM items",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let graph = build_stage_graph("query-expression-distinct", &plan, 4).unwrap();
        assert!(graph.stages.iter().any(|stage| {
            stage.plan.operator == "PartitionedDistinct" && stage.task_count == 4
        }));
        assert!(graph.exchanges.iter().any(|exchange| {
            matches!(
                &exchange.partitioning,
                Partitioning::Hash { columns, partition_count: 4 }
                    if columns == &["shifted".to_owned()]
            )
        }));
    }

    #[test]
    fn expression_union_distinct_partitions_matching_projected_outputs() {
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id + 1 AS shifted FROM items UNION SELECT id + 1 AS shifted FROM customers",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let graph = build_stage_graph("query-expression-union", &plan, 4).unwrap();
        let union = graph
            .stages
            .iter()
            .find(|stage| stage.plan.operator == "Union")
            .expect("union stage");
        assert_eq!(union.task_count, 4);
        assert!(graph.exchanges.iter().any(|exchange| {
            exchange.target_stage == union.id
                && matches!(
                    &exchange.partitioning,
                    Partitioning::Hash { columns, partition_count: 4 }
                        if columns == &["shifted".to_owned()]
                )
        }));
    }

    #[test]
    fn expression_set_operations_partition_matching_projected_outputs() {
        for (name, sql, operator) in [
            (
                "query-expression-intersect",
                "SELECT id + 1 AS shifted FROM items INTERSECT SELECT id + 1 AS shifted FROM customers",
                "Intersect",
            ),
            (
                "query-expression-except",
                "SELECT id + 1 AS shifted FROM items EXCEPT SELECT id + 1 AS shifted FROM customers",
                "Except",
            ),
            (
                "query-expression-intersect-all",
                "SELECT id + 1 AS shifted FROM items INTERSECT ALL SELECT id + 1 AS shifted FROM customers",
                "Intersect",
            ),
            (
                "query-expression-except-all",
                "SELECT id + 1 AS shifted FROM items EXCEPT ALL SELECT id + 1 AS shifted FROM customers",
                "Except",
            ),
        ] {
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            qualify_tables(&mut plan, "test", "default");
            let graph = build_stage_graph(name, &plan, 4).unwrap();
            let set_op = graph
                .stages
                .iter()
                .find(|stage| stage.plan.operator == operator)
                .expect("set-operation stage");
            assert_eq!(set_op.task_count, 4);
            assert!(graph.exchanges.iter().any(|exchange| {
                exchange.target_stage == set_op.id
                    && matches!(
                        &exchange.partitioning,
                        Partitioning::Hash { columns, partition_count: 4 }
                            if columns == &["shifted".to_owned()]
                    )
            }));
        }
    }

    #[test]
    fn set_operations_consume_every_exchange_input() {
        for (sql, expected) in [
            (
                "SELECT COUNT(*) FROM items WHERE id > 1 UNION ALL SELECT COUNT(*) FROM customers",
                "Union",
            ),
            (
                "SELECT id FROM items INTERSECT SELECT id FROM customers",
                "Intersect",
            ),
            (
                "SELECT id FROM items EXCEPT SELECT id FROM customers",
                "Except",
            ),
            (
                "SELECT id FROM items INTERSECT ALL SELECT id FROM customers",
                "IntersectAll",
            ),
            (
                "SELECT id FROM items EXCEPT ALL SELECT id FROM customers",
                "ExceptAll",
            ),
        ] {
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            qualify_tables(&mut plan, "test", "default");
            let fixture = fixture();
            // Building validates every fragment: an operator that leaves its
            // exchange inputs unreachable fails here.
            let fragments =
                build_executable_fragments("query-1", &plan, &fixture.catalog, 4).unwrap();
            let (_, target) = fragments
                .iter()
                .find(|(_, fragment)| {
                    fragment
                        .nodes
                        .iter()
                        .any(|node| format!("{:?}", node.operator).starts_with(expected))
                })
                .expect("set operation stage");
            let operator = target
                .nodes
                .iter()
                .find(|node| format!("{:?}", node.operator).starts_with(expected))
                .unwrap();
            let exchange_inputs = target
                .nodes
                .iter()
                .filter(|node| matches!(node.operator, FragmentOperator::ExchangeInput(_)))
                .map(|node| node.id)
                .collect::<Vec<_>>();
            assert_eq!(operator.inputs, exchange_inputs, "{sql}");
            assert_eq!(exchange_inputs.len(), 2, "{sql}");
        }
    }

    #[test]
    fn set_operations_hash_partition_matching_projected_keys() {
        for sql in [
            "SELECT id FROM items INTERSECT SELECT id FROM customers",
            "SELECT id FROM items EXCEPT ALL SELECT id FROM customers",
        ] {
            let graph = graph(sql);
            let target = graph
                .stages
                .iter()
                .find(|stage| stage.plan.operator == "Intersect" || stage.plan.operator == "Except")
                .expect("set operation stage");
            assert_eq!(target.task_count, 4, "{sql}");
            let exchanges = graph
                .exchanges
                .iter()
                .filter(|exchange| exchange.target_stage == target.id)
                .collect::<Vec<_>>();
            assert_eq!(exchanges.len(), 2, "{sql}");
            assert!(exchanges.iter().all(|exchange| matches!(
                &exchange.partitioning,
                Partitioning::Hash { columns, partition_count: 4 }
                    if columns == &["id".to_owned()]
            )));
        }
    }

    #[test]
    fn union_all_round_robins_each_input_across_workers() {
        let graph = graph("SELECT id FROM items UNION ALL SELECT id FROM customers");
        let target = graph
            .stages
            .iter()
            .find(|stage| stage.plan.operator == "Union")
            .expect("union stage");
        assert_eq!(target.task_count, 4);
        let exchanges = graph
            .exchanges
            .iter()
            .filter(|exchange| exchange.target_stage == target.id)
            .collect::<Vec<_>>();
        assert_eq!(exchanges.len(), 2);
        assert!(exchanges.iter().all(|exchange| matches!(
            exchange.partitioning,
            Partitioning::RoundRobin { partition_count: 4 }
        )));
    }

    #[test]
    fn union_distinct_hash_partitions_simple_projected_keys() {
        let graph = graph("SELECT id FROM items UNION SELECT id FROM customers");
        let target = graph
            .stages
            .iter()
            .find(|stage| stage.plan.operator == "Union")
            .expect("union stage");
        assert_eq!(target.task_count, 4);
        let exchanges = graph
            .exchanges
            .iter()
            .filter(|exchange| exchange.target_stage == target.id)
            .collect::<Vec<_>>();
        assert_eq!(exchanges.len(), 2);
        assert!(exchanges.iter().all(|exchange| matches!(
            &exchange.partitioning,
            Partitioning::Hash { columns, partition_count: 4 }
                if columns == &vec!["id".to_owned()]
        )));
    }

    #[test]
    fn union_distinct_target_matches_configured_exchange_partition_count() {
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id FROM items UNION SELECT id FROM customers",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let mut builder = StageGraphBuilder {
            worker_count: 2,
            exchange_partition_count: 4,
            scan_task_counts: BTreeMap::new(),
            stages: Vec::new(),
            exchanges: Vec::new(),
        };
        builder.build(&plan).unwrap();
        let union = builder
            .stages
            .iter()
            .find(|stage| stage.plan.operator == "Union")
            .expect("union stage");
        assert_eq!(union.task_count, 4);
        assert!(
            builder
                .exchanges
                .iter()
                .filter(|exchange| exchange.target_stage == union.id)
                .all(|exchange| matches!(
                    exchange.partitioning,
                    Partitioning::Hash {
                        partition_count: 4,
                        ..
                    }
                ))
        );
    }

    #[test]
    fn direct_distinct_union_plan_adds_final_deduplication() {
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id FROM items UNION ALL SELECT id FROM customers",
        )
        .unwrap();
        let LogicalPlan::Union { all, .. } = &mut plan else {
            panic!("expected union plan");
        };
        *all = false;
        qualify_tables(&mut plan, "test", "default");
        let fixture = fixture();
        let fragments = build_executable_fragments("query-1", &plan, &fixture.catalog, 1).unwrap();
        let target = fragments
            .values()
            .find(|fragment| {
                fragment
                    .nodes
                    .iter()
                    .any(|node| matches!(node.operator, FragmentOperator::Union))
            })
            .expect("union fragment");
        assert!(matches!(
            target.nodes.last().map(|node| &node.operator),
            Some(FragmentOperator::Distinct)
        ));
    }

    #[test]
    fn semi_and_anti_joins_partition_or_fallback_for_unhashable_keys() {
        for (sql, expected_type) in [(
            "SELECT id FROM items WHERE id IN (SELECT id FROM customers WHERE id > 1)",
            FragmentJoinType::Semi,
        )] {
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(sql).unwrap();
            qualify_tables(&mut plan, "test", "default");
            let plan = kaveon_optim::rules::push_filter_down(plan);
            let plan = kaveon_optim::rules::push_projection_down(plan);
            let fixture = fixture();
            let graph = build_stage_graph("query-1", &plan, 4).unwrap();
            let target = graph.stages.iter().find(|stage| {
                stage.plan.children.iter().any(|child| {
                    child.operator == "PartitionedSemiJoin"
                        || child.operator == "PartitionedAntiJoin"
                })
            });
            if target.is_none() {
                assert!(graph.exchanges.iter().any(|exchange| {
                    exchange.target_stage == StageId(0)
                        && matches!(exchange.partitioning, Partitioning::Broadcast)
                }));
                let fragments =
                    build_executable_fragments("query-1", &plan, &fixture.catalog, 4).unwrap();
                let probe = &fragments[&StageId(0)];
                let join = probe
                    .nodes
                    .iter()
                    .find(|node| matches!(node.operator, FragmentOperator::HashJoin(_)))
                    .expect("broadcast fallback carries the semijoin");
                let FragmentOperator::HashJoin(spec) = &join.operator else {
                    unreachable!()
                };
                assert!(spec.broadcast);
                continue;
            }
            let target = target.expect("partitioned semijoin target stage");
            assert_eq!(target.task_count, 4);
            assert_eq!(
                graph
                    .exchanges
                    .iter()
                    .filter(|exchange| exchange.target_stage == target.id)
                    .filter(|exchange| matches!(exchange.partitioning, Partitioning::Hash { .. }))
                    .count(),
                2
            );
            let fragments =
                build_executable_fragments("query-1", &plan, &fixture.catalog, 4).unwrap();
            let probe = fragments
                .values()
                .find(|fragment| {
                    fragment
                        .nodes
                        .iter()
                        .any(|node| matches!(node.operator, FragmentOperator::HashJoin(_)))
                })
                .expect("partitioned semijoin fragment");
            let join = probe
                .nodes
                .iter()
                .find(|node| matches!(node.operator, FragmentOperator::HashJoin(_)))
                .expect("target stage carries the semi join");
            let FragmentOperator::HashJoin(spec) = &join.operator else {
                unreachable!()
            };
            assert_eq!(spec.join_type, expected_type);
            assert!(!spec.broadcast);
            assert_eq!(spec.left_keys, vec![Expr::Column("id".into())]);
            assert!(matches!(
                probe.nodes[join.inputs[1].0 as usize].operator,
                FragmentOperator::ExchangeInput(_)
            ));
            assert_eq!(
                join.inputs.len(),
                2,
                "both semijoin inputs arrive through exchanges"
            );
        }
    }

    #[test]
    fn proven_small_build_is_broadcast_into_probe_scan_stage() {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT * FROM items i JOIN customers c ON i.id = c.id",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let plan = kaveon_optim::statistics::optimize_with_statistics(plan, &mut |table| {
            Some(
                kaveon_optim::statistics::RelationStatistics::exact_with_bytes(
                    if table.ends_with("customers") {
                        10
                    } else {
                        10_000
                    },
                    vec!["id".into(), "name".into()],
                    1_000,
                ),
            )
        });

        let plan_tree = physical_plan_tree(&plan);
        assert_eq!(
            plan_tree.attributes.get("distribution").map(String::as_str),
            Some("BroadcastRight"),
            "EXPLAIN must expose the strategy the stage builder consumes"
        );

        let scan_tables = scan_tables(&plan);
        let probe_table = scan_tables
            .iter()
            .find(|table| table.ends_with("items"))
            .unwrap()
            .clone();
        let build_table = scan_tables
            .iter()
            .find(|table| table.ends_with("customers"))
            .unwrap()
            .clone();
        let scan_task_counts = BTreeMap::from([(probe_table, 4), (build_table, 1)]);
        let graph =
            build_stage_graph_with_scan_task_counts("broadcast-query", &plan, 4, &scan_task_counts)
                .unwrap();
        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.root_stage, StageId(0));
        assert_eq!(graph.stages[0].task_count, 4);
        assert_eq!(graph.stages[1].task_count, 1);
        assert_eq!(graph.exchanges.len(), 1);
        assert_eq!(graph.exchanges[0].source_stage, StageId(1));
        assert_eq!(graph.exchanges[0].target_stage, StageId(0));
        assert_eq!(graph.exchanges[0].partitioning, Partitioning::Broadcast);
        assert_eq!(graph.stages[0].plan.operator, "BroadcastHashJoin");

        let fragments = build_executable_fragments_with_scan_task_counts_and_options(
            "broadcast-query",
            &plan,
            &fixture.catalog,
            4,
            &SourcePins::default(),
            &scan_task_counts,
            &FragmentBuildOptions::default(),
        )
        .unwrap();
        assert_eq!(fragments.len(), 2);
        for (stage_id, fragment) in &fragments {
            let expected_tasks = graph
                .stages
                .iter()
                .find(|stage| stage.id == *stage_id)
                .unwrap()
                .task_count;
            for node in &fragment.nodes {
                let FragmentOperator::Scan(scan) = &node.operator else {
                    continue;
                };
                if let Some(assignment) = scan
                    .listing
                    .as_ref()
                    .and_then(|listing| listing.assignment.as_ref())
                {
                    assert_eq!(assignment.partitions.len(), expected_tasks);
                }
            }
        }
        let probe = &fragments[&StageId(0)];
        let join = probe.nodes.last().unwrap();
        assert!(matches!(
            &join.operator,
            FragmentOperator::HashJoin(spec) if spec.broadcast
        ));
        assert!(matches!(
            fragments[&StageId(1)].nodes.last().unwrap().operator,
            FragmentOperator::ExchangeOutput(ExchangeOutput {
                partitioning: Partitioning::Broadcast,
                ..
            })
        ));
    }

    #[test]
    fn proven_small_build_is_broadcast_for_a_left_outer_join() {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT * FROM items i LEFT JOIN customers c ON i.id = c.id",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let plan = kaveon_optim::statistics::optimize_with_statistics(plan, &mut |table| {
            Some(
                kaveon_optim::statistics::RelationStatistics::exact_with_bytes(
                    if table.ends_with("customers") {
                        10
                    } else {
                        10_000
                    },
                    vec!["id".into(), "name".into()],
                    1_000,
                ),
            )
        });

        let graph = build_stage_graph("broadcast-left-outer-query", &plan, 4).unwrap();
        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.exchanges.len(), 1);
        assert_eq!(graph.exchanges[0].partitioning, Partitioning::Broadcast);
        assert_eq!(graph.stages[0].plan.operator, "BroadcastHashJoin");

        let fragments =
            build_executable_fragments("broadcast-left-outer-query", &plan, &fixture.catalog, 4)
                .unwrap();
        let join = fragments[&StageId(0)].nodes.last().unwrap();
        assert!(matches!(
            &join.operator,
            FragmentOperator::HashJoin(spec)
                if spec.broadcast && spec.join_type == FragmentJoinType::Left
        ));
    }

    #[test]
    fn broadcast_join_propagates_safe_probe_scan_predicate_from_build_filter() {
        let fixture = fixture();
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT i.id FROM items i JOIN customers c ON i.id = c.id WHERE c.id = 2",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let plan = kaveon_optim::rules::push_filter_down(plan);
        let plan = kaveon_optim::statistics::optimize_with_statistics(plan, &mut |table| {
            Some(
                kaveon_optim::statistics::RelationStatistics::exact_with_bytes(
                    if table.ends_with("customers") {
                        10
                    } else {
                        10_000
                    },
                    vec!["id".into()],
                    1_000,
                ),
            )
        });
        let fragments =
            build_executable_fragments("dynamic-filter-boundary", &plan, &fixture.catalog, 4)
                .unwrap();

        let probe = &fragments[&StageId(0)];
        let probe_scan = probe
            .nodes
            .iter()
            .find_map(|node| match &node.operator {
                FragmentOperator::Scan(scan) if scan.table.table == "items" => Some(scan),
                _ => None,
            })
            .expect("probe stage contains the items scan");
        let build = &fragments[&StageId(1)];
        let build_scan = build
            .nodes
            .iter()
            .find_map(|node| match &node.operator {
                FragmentOperator::Scan(scan) if scan.table.table == "customers" => Some(scan),
                _ => None,
            })
            .expect("build stage contains the customers scan");

        // The safe literal predicate is propagated to both sides during
        // planning. Build-key runtime filtering is implemented in the
        // partitioned join operator; this test covers only the literal
        // predicate rewrite. Operator-level Parquet pruning is qualified in
        // `partitioned_join_applies_late_runtime_filter_to_running_parquet_directory`;
        // this planner test does not qualify spill-enabled stage execution.
        assert!(build_scan.predicate.is_some());
        assert!(probe_scan.predicate.is_some());
    }

    #[test]
    fn filtered_small_build_uses_broadcast_for_runtime_filter_fixture_shape() {
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(concat!(
            "SELECT COUNT(*), SUM(e.amount) FROM runtime_filter_events e ",
            "JOIN runtime_filter_customers c ON e.customer_id = c.customer_id ",
            "WHERE c.segment = 1"
        ))
        .unwrap();
        qualify_tables(&mut plan, "Kaveon", "default");
        let plan = kaveon_optim::rules::push_filter_down(plan);
        let plan = kaveon_optim::statistics::optimize_with_statistics(plan, &mut |table| {
            Some(
                kaveon_optim::statistics::RelationStatistics::exact_with_bytes(
                    if table.ends_with("runtime_filter_customers") {
                        10_000
                    } else {
                        5_000_000
                    },
                    vec!["customer_id".into(), "segment".into(), "amount".into()],
                    if table.ends_with("runtime_filter_customers") {
                        58_414
                    } else {
                        31_050_754
                    },
                ),
            )
        });

        let tree = physical_plan_tree(&plan);
        let join = &tree.children[0].children[0];
        assert_eq!(join.operator, "Join");
        assert_eq!(
            join.attributes.get("distribution").map(String::as_str),
            Some("BroadcastRight"),
            "a 10k-row / 58 KiB filtered build fits the bounded broadcast rule; plan={tree:?}"
        );
    }

    #[test]
    fn planned_broadcast_join_runtime_filter_prunes_probe_scan_exactly() {
        use std::collections::HashMap;

        use crate::fragment_exec::{
            ExchangeBatches, ExchangeInputProvider, execute_fragment, execute_fragment_with_memory,
        };
        use kaveon_core::{CatalogProvider, ExchangeId, MemoryCatalog, TableMeta};

        struct Exchanges(HashMap<ExchangeId, crate::fragment_exec::ExchangeBatches>);
        impl ExchangeInputProvider for Exchanges {
            fn read(
                &self,
                exchange_id: &ExchangeId,
            ) -> Result<crate::fragment_exec::ExchangeBatches> {
                self.0
                    .get(exchange_id)
                    .map(|input| crate::fragment_exec::ExchangeBatches {
                        schema: Arc::clone(&input.schema),
                        batches: input.batches.clone(),
                    })
                    .ok_or_else(|| KaveonError::Execution("missing test exchange".into()))
            }
        }

        struct NoExchanges;
        impl ExchangeInputProvider for NoExchanges {
            fn read(
                &self,
                _exchange_id: &ExchangeId,
            ) -> Result<crate::fragment_exec::ExchangeBatches> {
                Err(KaveonError::Execution("unexpected test exchange".into()))
            }
        }

        struct TempDirectory(std::path::PathBuf);
        impl Drop for TempDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn write_ids(directory: &std::path::Path, values: &[i64]) {
            fs::create_dir_all(directory).unwrap();
            let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(
                    values.iter().copied().map(Some).collect::<Vec<_>>(),
                ))],
            )
            .unwrap();
            let properties = WriterProperties::builder()
                .set_max_row_group_size(1)
                .build();
            let mut writer = ArrowWriter::try_new(
                File::create(directory.join("part-00000.parquet")).unwrap(),
                schema,
                Some(properties),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        }

        let directory = TempDirectory(std::env::temp_dir().join(format!(
            "kaveon-planned-runtime-filter-{}",
            uuid::Uuid::new_v4()
        )));
        let probe_path = directory.0.join("items");
        let build_path = directory.0.join("customers");
        write_ids(&probe_path, &[1, 2, 100, 101]);
        write_ids(&build_path, &[2]);

        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let mut memory_catalog = MemoryCatalog::new(
            "test",
            StorageType::Local {
                base_path: directory.0.clone(),
            },
        )
        .with_schema("default");
        for (name, location) in [("items", "items"), ("customers", "customers")] {
            memory_catalog
                .register_table(
                    "default",
                    TableMeta {
                        name: name.into(),
                        arrow_schema: Arc::clone(&schema),
                        location: location.into(),
                        access: AccessPattern::Shortcut,
                        format: DataFormat::Parquet,
                    },
                )
                .unwrap();
        }
        let mut catalog = CatalogManager::new("test", "default");
        catalog.register_catalog(Box::new(memory_catalog));

        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT i.id AS id FROM items i JOIN customers c ON i.id = c.id",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        plan =
            kaveon_optim::rules::push_projection_down(kaveon_optim::rules::push_filter_down(plan));
        plan = kaveon_optim::statistics::optimize_with_statistics(plan, &mut |table| {
            let (rows, bytes) = if table.ends_with("customers") {
                (1, 8)
            } else {
                (4, 128)
            };
            Some(
                kaveon_optim::statistics::RelationStatistics::exact_with_bytes(
                    rows,
                    vec!["id".into()],
                    bytes,
                ),
            )
        });
        let fragments =
            build_executable_fragments("broadcast-runtime-filter", &plan, &catalog, 1).unwrap();
        let probe_fragment = fragments
            .values()
            .find(|fragment| {
                fragment.nodes.iter().any(|node| {
                    matches!(&node.operator, FragmentOperator::Scan(scan) if scan.table.table == "items")
                }) && fragment
                    .nodes
                    .iter()
                    .any(|node| matches!(node.operator, FragmentOperator::HashJoin(_)))
            })
            .expect("planned probe stage contains the scan and broadcast join");
        assert!(probe_fragment.nodes.iter().any(|node| {
            matches!(&node.operator, FragmentOperator::HashJoin(join) if join.broadcast)
        }));
        let build_fragment = fragments
            .values()
            .find(|fragment| {
                fragment.nodes.iter().any(|node| {
                    matches!(&node.operator, FragmentOperator::Scan(scan) if scan.table.table == "customers")
                }) && fragment.nodes.iter().any(|node| {
                    matches!(node.operator, FragmentOperator::ExchangeOutput(_))
                })
            })
            .expect("planned build stage scans customers into the broadcast exchange");

        let build = execute_fragment(
            build_fragment,
            &catalog,
            &NoExchanges,
            ScanPartition::new(0, 1).unwrap(),
        )
        .unwrap();
        let (exchange_id, output) = build
            .exchange_outputs
            .iter()
            .next()
            .expect("build stage has one exchange output");
        let build_batches = output
            .partitions
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        let memory =
            QueryMemoryPool::new("planned-broadcast-runtime-filter", 16 * 1024 * 1024).unwrap();
        let spill =
            kaveon_exec::spill::SpillManager::new(directory.0.join("spill"), 64 * 1024 * 1024)
                .unwrap();
        kaveon_exec::partitioned::register_spill(&memory, spill, 4).unwrap();
        let probe = execute_fragment_with_memory(
            probe_fragment,
            &catalog,
            &Exchanges(HashMap::from([(
                exchange_id.clone(),
                ExchangeBatches {
                    schema: output.schema.clone(),
                    batches: build_batches,
                },
            )])),
            ScanPartition::new(0, 1).unwrap(),
            Some(&memory),
        )
        .unwrap();
        let actual = probe
            .result_batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .iter()
                    .copied()
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut baseline = plan_query(&plan, &catalog).unwrap().operator;
        let baseline_rows = collect_batches(&mut *baseline)
            .unwrap()
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .iter()
                    .copied()
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, vec![2]);
        assert_eq!(actual, baseline_rows);
        assert_eq!(probe.scan_metrics.len(), 1);
        let scan = probe.scan_metrics[0].snapshot();
        assert_eq!(scan.runtime_filters_applied, 1);
        assert_eq!(scan.runtime_filter_values, 1);
        assert!(scan.row_groups_pruned() > 0);
    }

    #[test]
    fn analyzed_delta_version_pins_fragments_across_add_remove_commit() {
        let mut fixture = fixture();
        let delta = fixture.directory.join("delta-events");
        fs::create_dir_all(delta.join("_delta_log")).unwrap();
        fs::copy(
            fixture.directory.join("items.parquet"),
            delta.join("old.parquet"),
        )
        .unwrap();
        fs::copy(
            fixture.directory.join("items.parquet"),
            delta.join("new.parquet"),
        )
        .unwrap();
        fs::write(
            delta.join("_delta_log/00000000000000000000.json"),
            r#"{"add":{"path":"old.parquet"}}"#,
        )
        .unwrap();
        let analyzed =
            kaveon_storage::analyze_source(delta.to_str().unwrap(), DataFormat::Delta).unwrap();
        assert_eq!(analyzed.delta_version, Some(0));

        fs::write(
            delta.join("_delta_log/00000000000000000001.json"),
            "{\"remove\":{\"path\":\"old.parquet\"}}\n{\"add\":{\"path\":\"new.parquet\"}}",
        )
        .unwrap();

        let schema = fixture
            .catalog
            .resolve_table(&TableReference::parse("test.default.items"))
            .unwrap()
            .table
            .arrow_schema
            .clone();
        let mut lake = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: fixture.directory.clone(),
            },
        )
        .with_schema("default");
        lake.register_table(
            "default",
            TableMeta {
                name: "events".into(),
                arrow_schema: schema,
                location: "delta-events".into(),
                access: AccessPattern::Shortcut,
                format: DataFormat::Delta,
            },
        )
        .unwrap();
        fixture.catalog.register_catalog(Box::new(lake));
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT * FROM test.default.items i JOIN lake.default.events e ON i.id = e.id",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let source = fixture
            .catalog
            .resolve_table(&TableReference::parse("lake.default.events"))
            .unwrap()
            .full_path();
        let pins = BTreeMap::from([(source.clone(), analyzed.delta_version.unwrap())]);
        let pinned = build_executable_fragments_with_delta_versions(
            "pinned-delta",
            &plan,
            &fixture.catalog,
            2,
            &pins,
        )
        .unwrap();
        let fresh = build_executable_fragments("fresh-delta", &plan, &fixture.catalog, 2).unwrap();
        let version = |fragments: &BTreeMap<StageId, ExecutableFragment>| {
            fragments
                .values()
                .flat_map(|fragment| &fragment.nodes)
                .find_map(|node| match &node.operator {
                    FragmentOperator::Scan(scan) if scan.source_uri == source => scan.delta_version,
                    _ => None,
                })
        };
        assert_eq!(version(&pinned), Some(0));
        assert_eq!(version(&fresh), Some(1));

        let unrelated = BTreeMap::from([("different-source".into(), 0)]);
        let replacement = build_executable_fragments_with_delta_versions(
            "replacement-delta",
            &plan,
            &fixture.catalog,
            2,
            &unrelated,
        )
        .unwrap();
        assert_eq!(version(&replacement), Some(1));
    }

    /// A table whose location is a directory of Parquet files plans like any
    /// other: the coordinator-local partitions cover its rows once, the
    /// fragment names the location unchanged, and a listing pinned at
    /// planning is what the query reads even after another file lands.
    #[test]
    fn a_directory_location_is_a_table_across_partitions_and_pins_its_listing() {
        let mut fixture = fixture();
        let table = fixture.directory.join("parts");
        fs::create_dir_all(&table).unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let write = |name: &str, values: Vec<i64>| {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(values))],
            )
            .unwrap();
            let properties = WriterProperties::builder()
                .set_max_row_group_size(2)
                .build();
            let mut writer = ArrowWriter::try_new(
                File::create(table.join(name)).unwrap(),
                Arc::clone(&schema),
                Some(properties),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        };
        write("part-0.parquet", vec![1, 2]);
        write("part-1.parquet", vec![3, 4]);
        write("part-2.parquet", (5..=20).collect());
        fs::write(table.join("_SUCCESS"), b"").unwrap();
        let mut lake = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: fixture.directory.clone(),
            },
        )
        .with_schema("default");
        lake.register_table(
            "default",
            TableMeta {
                name: "parts".into(),
                arrow_schema: Arc::clone(&schema),
                location: "parts".into(),
                access: AccessPattern::Shortcut,
                format: DataFormat::Parquet,
            },
        )
        .unwrap();
        fixture.catalog.register_catalog(Box::new(lake));
        let source = fixture
            .catalog
            .resolve_table(&TableReference::parse("lake.default.parts"))
            .unwrap()
            .full_path();
        let ids = |planned: &mut PlannedQuery| {
            let mut ids = collect_batches(&mut *planned.operator)
                .unwrap()
                .iter()
                .flat_map(|batch| {
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .to_vec()
                })
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };

        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT id FROM lake.default.parts WHERE id >= 3",
        )
        .unwrap();
        qualify_tables(&mut plan, "test", "default");
        let plan = kaveon_optim::rules::push_filter_down(plan);
        let mut seen = Vec::new();
        let mut files = 0;
        let mut row_groups_pruned = 0;
        for index in 0..2 {
            let mut planned = plan_partitioned_query(
                &plan,
                &fixture.catalog,
                ScanPartition::new(index, 2).unwrap(),
            )
            .unwrap();
            seen.extend(ids(&mut planned));
            assert_eq!(planned.scan_metrics.len(), 1);
            let snapshot = planned.scan_metrics[0].snapshot();
            assert_eq!(snapshot.files_opened, snapshot.files_considered);
            row_groups_pruned += snapshot.row_groups_pruned();
            files += snapshot.files_opened;
        }
        assert!(
            row_groups_pruned >= 1,
            "all partition snapshots: {row_groups_pruned} row groups pruned"
        );
        seen.sort_unstable();
        assert_eq!(seen, (3..=20).collect::<Vec<_>>());
        // The large file is split between the two partitions; the small ones
        // are read whole by one partition each.
        assert_eq!(files, 4);

        // The fragment carries the location, not a listing: the wire format
        // of a Parquet scan is what it was.
        let fragments =
            build_executable_fragments("directory", &plan, &fixture.catalog, 2).unwrap();
        let scan = fragments
            .values()
            .flat_map(|fragment| &fragment.nodes)
            .find_map(|node| match &node.operator {
                FragmentOperator::Scan(scan) if scan.source_uri == source => Some(scan.clone()),
                _ => None,
            })
            .expect("the scan names the directory");
        assert_eq!(scan.format, DataFormat::Parquet);
        assert_eq!(scan.delta_version, None);
        assert!(scan.predicate.is_some());

        // Statistics list the directory once and hand the listing to the
        // query as a pin; the pinned read does not see a later file.
        let analyzed = kaveon_storage::analyze_source(&source, DataFormat::Parquet).unwrap();
        assert_eq!(analyzed.row_count, 20);
        let listing = analyzed
            .parquet_listing
            .clone()
            .expect("a directory is listed");
        assert_eq!(listing.files.len(), 3);
        write("part-3.parquet", vec![21]);
        let pinned = SourcePins {
            parquet_directories: BTreeMap::from([(source.clone(), listing)]),
            ..SourcePins::default()
        };
        let pool = QueryMemoryPool::new("directory", 64 * 1024 * 1024).unwrap();
        let mut at_pin = plan_query_with_pins(&plan, &fixture.catalog, &pool, &pinned).unwrap();
        assert_eq!(ids(&mut at_pin), (3..=20).collect::<Vec<_>>());
        let mut fresh =
            plan_query_with_pins(&plan, &fixture.catalog, &pool, &SourcePins::default()).unwrap();
        assert_eq!(ids(&mut fresh), (3..=21).collect::<Vec<_>>());
        let reanalyzed = kaveon_storage::analyze_source(&source, DataFormat::Parquet).unwrap();
        assert_eq!(reanalyzed.row_count, 21);
        assert_ne!(reanalyzed.identity_sha256, analyzed.identity_sha256);
    }

    /// A Hive-partitioned directory: its keys are columns the catalog
    /// serves, a predicate on them prunes files before any is opened (the
    /// metric says how many), the pruned listing is what a query pins and
    /// what statistics count, and the fragment path agrees.
    #[test]
    fn a_partitioned_directory_prunes_files_by_its_path_values() {
        let mut fixture = fixture();
        let table = fixture.directory.join("sales");
        let file_schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let write = |partition: &str, values: Vec<i64>| {
            let directory = table.join(partition);
            fs::create_dir_all(&directory).unwrap();
            let batch = RecordBatch::try_new(
                Arc::clone(&file_schema),
                vec![Arc::new(Int64Array::from(values))],
            )
            .unwrap();
            let properties = WriterProperties::builder()
                .set_max_row_group_size(2)
                .build();
            let mut writer = ArrowWriter::try_new(
                File::create(directory.join("part-0.parquet")).unwrap(),
                Arc::clone(&file_schema),
                Some(properties),
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
        };
        write("dt=2026-09-01", vec![1, 2]);
        write("dt=2026-09-02", vec![3, 4, 5, 6]);
        write("dt=2026-09-03", (7..=20).collect());
        write("dt=__HIVE_DEFAULT_PARTITION__", vec![21]);
        fs::write(table.join("_SUCCESS"), b"").unwrap();
        let source = table.to_string_lossy().into_owned();
        // Registration reads the table's schema from the directory: the
        // file column and the typed key.
        let analyzed = kaveon_storage::analyze_source(&source, DataFormat::Parquet).unwrap();
        assert_eq!(analyzed.row_count, 21);
        assert_eq!(analyzed.columns, ["id", "dt"]);
        assert_eq!(analyzed.schema.field(1).data_type(), &DataType::Date32);
        let mut lake = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: fixture.directory.clone(),
            },
        )
        .with_schema("default");
        lake.register_table(
            "default",
            TableMeta {
                name: "sales".into(),
                arrow_schema: Arc::clone(&analyzed.schema),
                location: "sales".into(),
                access: AccessPattern::Shortcut,
                format: DataFormat::Parquet,
            },
        )
        .unwrap();
        fixture.catalog.register_catalog(Box::new(lake));
        let optimized = |sql: &str| {
            let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(sql).unwrap();
            qualify_tables(&mut plan, "lake", "default");
            let plan = kaveon_optim::binder::bind(plan, &fixture.catalog).unwrap();
            let plan = kaveon_optim::rules::push_filter_down(plan);
            kaveon_optim::rules::push_projection_down(plan)
        };
        let ids = |planned: &mut PlannedQuery| {
            let mut ids = collect_batches(&mut *planned.operator)
                .unwrap()
                .iter()
                .flat_map(|batch| {
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .to_vec()
                })
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };

        // One partition's files are pruned by the date before any opens.
        let plan = optimized("SELECT id FROM sales WHERE dt = DATE '2026-09-02'");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        assert_eq!(ids(&mut planned), [3, 4, 5, 6]);
        let snapshot = planned.scan_metrics[0].snapshot();
        assert_eq!(snapshot.files_pruned_by_partition, 3);
        assert_eq!(snapshot.files_considered, 1);
        assert_eq!(snapshot.files_opened, 1);

        // A text literal against the date key prunes the same way, and the
        // residual on the file column still prunes row groups inside.
        let plan = optimized("SELECT id FROM sales WHERE dt >= '2026-09-02' AND id > 10");
        let mut seen = Vec::new();
        let mut pruned = 0;
        let mut considered = 0;
        let mut opened = 0;
        for index in 0..2 {
            let mut planned = plan_partitioned_query(
                &plan,
                &fixture.catalog,
                ScanPartition::new(index, 2).unwrap(),
            )
            .unwrap();
            seen.extend(ids(&mut planned));
            let snapshot = planned.scan_metrics[0].snapshot();
            pruned += snapshot.files_pruned_by_partition;
            considered += snapshot.files_considered;
            opened += snapshot.files_opened;
            assert!(snapshot.row_groups_pruned() >= 1, "{snapshot:?}");
        }
        seen.sort_unstable();
        assert_eq!(seen, (11..=20).collect::<Vec<_>>());
        assert_eq!(pruned, 2);
        assert_eq!(considered, opened);

        // The NULL partition answers IS NULL alone.
        let plan = optimized("SELECT id FROM sales WHERE dt IS NULL");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        assert_eq!(ids(&mut planned), [21]);
        assert_eq!(
            planned.scan_metrics[0].snapshot().files_pruned_by_partition,
            3
        );

        // The key groups like any column, NULL included.
        let plan = optimized("SELECT dt, COUNT(*) AS n FROM sales GROUP BY dt ORDER BY dt");
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let batches = collect_batches(&mut *planned.operator).unwrap();
        let rows: usize = batches.iter().map(|batch| batch.num_rows()).sum();
        assert_eq!(rows, 4);
        assert_eq!(batches[0].schema().field(0).data_type(), &DataType::Date32);
        assert_eq!(
            planned.scan_metrics[0].snapshot().files_pruned_by_partition,
            0
        );

        // The listing pinned for a query under a known predicate is the
        // pruned one, and statistics count its rows.
        let listing = analyzed.parquet_listing.clone().unwrap();
        let predicate = kaveon_core::StoragePredicate::Compare {
            column: "dt".into(),
            op: kaveon_core::CompareOp::Eq,
            value: kaveon_core::ScalarValue::Utf8("2026-09-02".into()),
        };
        let pinned = listing
            .pruned_by(Some(&analyzed.schema), &predicate)
            .unwrap();
        assert_eq!(pinned.files.len(), 1);
        assert_eq!(
            kaveon_storage::directory_row_count(
                &source,
                Arc::new(pinned.clone()),
                Some(Arc::clone(&analyzed.schema))
            )
            .unwrap(),
            4
        );
        let plan = optimized("SELECT id FROM sales WHERE dt = '2026-09-02'");
        let pins = SourcePins {
            parquet_directories: BTreeMap::from([(source.clone(), Arc::new(pinned))]),
            ..SourcePins::default()
        };
        let pool = QueryMemoryPool::new("partitioned", 64 * 1024 * 1024).unwrap();
        let mut at_pin = plan_query_with_pins(&plan, &fixture.catalog, &pool, &pins).unwrap();
        assert_eq!(ids(&mut at_pin), [3, 4, 5, 6]);
        let snapshot = at_pin.scan_metrics[0].snapshot();
        assert_eq!(snapshot.files_pruned_by_partition, 0);
        assert_eq!(snapshot.files_considered, 1);

        // The fragment path: every task lists, prunes and assigns from the
        // kept files, and the rows agree with the local path.
        let plan = optimized(
            "SELECT dt, SUM(id) AS s FROM sales WHERE dt <> DATE '2026-09-03' GROUP BY dt ORDER BY dt",
        );
        let distributed = crate::differential_tests::execute_distributed(
            "partitioned",
            &plan,
            &fixture.catalog,
            2,
            &pool,
        )
        .unwrap();
        let mut planned = plan_query(&plan, &fixture.catalog).unwrap();
        let local = collect_batches(&mut *planned.operator).unwrap();
        assert_eq!(
            crate::differential_tests::canonical_rows(&distributed, true),
            crate::differential_tests::canonical_rows(&local, true)
        );
        assert_eq!(
            crate::differential_tests::canonical_rows(&local, true),
            ["2026-09-01\u{1f}3", "2026-09-02\u{1f}18"]
        );
    }

    #[test]
    fn plans_grouped_aggregate_with_hash_exchange() {
        let graph = graph("SELECT region, SUM(total) FROM orders GROUP BY region");

        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.exchanges.len(), 1);
        assert_eq!(graph.stages[0].plan.operator, "PartialAggregate");
        let root = &graph.stages[graph.root_stage.0 as usize];
        assert_eq!(root.plan.operator, "Project");
        assert_eq!(root.plan.children[0].operator, "FinalAggregate");
        assert_eq!(root.task_count, 4);
        assert_eq!(
            graph.exchanges[0].partitioning,
            Partitioning::Hash {
                columns: vec!["region".into()],
                partition_count: 4,
            }
        );
    }

    #[test]
    fn plans_global_aggregate_with_single_exchange() {
        let graph = graph("SELECT COUNT(*) FROM orders");

        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.stages[graph.root_stage.0 as usize].task_count, 1);
        assert_eq!(graph.exchanges[0].partitioning, Partitioning::Single);
    }

    #[test]
    fn plans_sort_and_top_n_as_single_final_stages() {
        for sql in [
            "SELECT id FROM orders ORDER BY id DESC",
            "SELECT id FROM orders ORDER BY id DESC LIMIT 10",
        ] {
            let graph = graph(sql);
            // Input work remains distributed, but exact global ordering is
            // finalized by one merge task. Parallelizing this stage would
            // require a range exchange (and explicit tie/null boundaries).
            assert!(graph.stages.iter().any(|stage| stage.task_count == 4));
            assert_eq!(graph.stages.len(), 2);
            assert_eq!(graph.exchanges.len(), 1);
            assert_eq!(graph.exchanges[0].partitioning, Partitioning::Single);
            assert_eq!(graph.stages[graph.root_stage.0 as usize].task_count, 1);
            assert!(
                graph.stages[graph.root_stage.0 as usize]
                    .plan
                    .operator
                    .starts_with("Final")
            );
        }
    }

    #[test]
    fn plans_unpartitioned_window_as_a_single_final_stage() {
        let graph = graph("SELECT ROW_NUMBER() OVER (ORDER BY id) AS n FROM orders");
        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.exchanges.len(), 1);
        assert_eq!(graph.exchanges[0].partitioning, Partitioning::Single);
        assert_eq!(graph.stages[graph.root_stage.0 as usize].task_count, 1);
        let root = &graph.stages[graph.root_stage.0 as usize].plan;
        assert!(
            root.operator == "FinalWindow"
                || root
                    .children
                    .iter()
                    .any(|child| child.operator == "FinalWindow"),
            "{root:?}"
        );
    }

    #[test]
    fn partitions_windows_when_all_expressions_share_partition_keys() {
        let expr = kaveon_core::Expr::WindowFunction {
            name: "ROW_NUMBER".into(),
            args: vec![],
            partition_by: vec![kaveon_core::Expr::Column("category".into())],
            order_by: vec![],
            frame: None,
        };
        assert_eq!(
            window_partition_columns(&[expr]),
            Some(vec!["category".into()])
        );
    }

    #[test]
    fn partitions_ordered_frames_when_window_expressions_share_keys() {
        let graph = graph(
            "SELECT region, actions, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC) AS rn, SUM(actions) OVER (PARTITION BY region ORDER BY actions DESC ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS rolling FROM orders",
        );
        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.exchanges.len(), 1);
        assert_eq!(
            graph.exchanges[0].partitioning,
            Partitioning::Hash {
                columns: vec!["region".into()],
                partition_count: 4,
            }
        );
        let root = &graph.stages[graph.root_stage.0 as usize];
        assert_eq!(root.task_count, 4);
        assert!(
            root.plan.operator == "PartitionedWindow"
                || root
                    .plan
                    .children
                    .iter()
                    .any(|child| child.operator == "PartitionedWindow"),
            "expected a partitioned window in the final fragment: {:?}",
            root.plan
        );
    }

    #[test]
    fn shares_partition_exchange_when_window_orderings_differ() {
        let graph = graph(
            "SELECT region, actions, country, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC) AS by_actions, SUM(actions) OVER (PARTITION BY region ORDER BY country ASC ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS by_country FROM orders",
        );
        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.exchanges.len(), 1);
        assert_eq!(
            graph.exchanges[0].partitioning,
            Partitioning::Hash {
                columns: vec!["region".into()],
                partition_count: 4,
            }
        );
        let root = &graph.stages[graph.root_stage.0 as usize];
        assert_eq!(root.task_count, 4);
        assert!(
            root.plan.operator == "PartitionedWindow"
                || root
                    .plan
                    .children
                    .iter()
                    .any(|child| child.operator == "PartitionedWindow"),
            "same partition keys should share one distributed exchange: {:?}",
            root.plan
        );
    }

    #[test]
    fn keeps_mixed_window_partitions_on_single_final_stage() {
        let expr = |column: &str| kaveon_core::Expr::WindowFunction {
            name: "ROW_NUMBER".into(),
            args: vec![],
            partition_by: vec![kaveon_core::Expr::Column(column.into())],
            order_by: vec![],
            frame: None,
        };
        assert_eq!(
            window_partition_columns(&[expr("category"), expr("region")]),
            None
        );
    }

    #[test]
    fn mixed_partition_windows_remain_gathered_for_correct_frames() {
        let graph = graph(
            "SELECT ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions) AS by_region, ROW_NUMBER() OVER (PARTITION BY country ORDER BY actions) AS by_country FROM orders",
        );
        assert_eq!(graph.stages.len(), 2);
        assert_eq!(graph.exchanges.len(), 1);
        let root = &graph.stages[graph.root_stage.0 as usize];
        assert_eq!(root.task_count, 1);
        assert!(
            root.plan.operator == "FinalWindow"
                || root
                    .plan
                    .children
                    .iter()
                    .any(|child| child.operator == "FinalWindow"),
            "mixed partition windows must use one final stage: {:?}",
            root.plan
        );
    }

    #[test]
    fn shares_exchange_for_reordered_window_partition_keys() {
        let expr = |columns: &[&str]| kaveon_core::Expr::WindowFunction {
            name: "ROW_NUMBER".into(),
            args: vec![],
            partition_by: columns
                .iter()
                .map(|column| kaveon_core::Expr::Column((*column).into()))
                .collect(),
            order_by: vec![],
            frame: None,
        };

        assert_eq!(
            window_partition_columns(&[
                expr(&["category", "region"]),
                expr(&["region", "category"])
            ]),
            Some(vec!["category".into(), "region".into()])
        );
    }

    #[test]
    fn removes_duplicate_window_partition_keys() {
        let expr = kaveon_core::Expr::WindowFunction {
            name: "ROW_NUMBER".into(),
            args: vec![],
            partition_by: vec![
                kaveon_core::Expr::Column("category".into()),
                kaveon_core::Expr::Column("category".into()),
            ],
            order_by: vec![],
            frame: None,
        };

        assert_eq!(
            window_partition_columns(&[expr]),
            Some(vec!["category".into()])
        );
    }

    #[test]
    fn keeps_qualified_leaf_collisions_on_single_final_stage() {
        let expr = |columns: &[&str]| kaveon_core::Expr::WindowFunction {
            name: "ROW_NUMBER".into(),
            args: vec![],
            partition_by: columns
                .iter()
                .map(|column| kaveon_core::Expr::Column((*column).into()))
                .collect(),
            order_by: vec![],
            frame: None,
        };

        // HashPartitioner receives output column names, so reducing these
        // two distinct join-side keys to one bare `id` would silently drop a
        // partition key and produce incorrect window boundaries.
        assert_eq!(
            window_partition_columns(&[expr(&["left.id", "right.id"])]),
            None
        );
    }

    #[test]
    fn plans_equi_join_with_colocated_hash_exchanges() {
        let graph =
            graph("SELECT * FROM orders o JOIN customers c ON o.customer_id = c.customer_id");

        assert_eq!(graph.stages.len(), 3);
        assert_eq!(graph.exchanges.len(), 2);
        assert_eq!(
            graph.stages[graph.root_stage.0 as usize].plan.operator,
            "PartitionedHashJoin"
        );
        // Each side hashes on its own key, named as the join names it; the
        // partitioner resolves it against the fragment's output by bare
        // name when the fragment is a scan.
        assert_eq!(
            graph.exchanges[0].partitioning,
            Partitioning::Hash {
                columns: vec!["o.customer_id".into()],
                partition_count: 4,
            }
        );
        assert_eq!(
            graph.exchanges[1].partitioning,
            Partitioning::Hash {
                columns: vec!["c.customer_id".into()],
                partition_count: 4,
            }
        );
    }

    #[test]
    fn plans_cross_join_with_broadcast_build_side() {
        let graph = graph("SELECT * FROM orders CROSS JOIN customers");

        assert_eq!(graph.stages.len(), 3);
        assert_eq!(
            graph.exchanges[0].partitioning,
            Partitioning::RoundRobin { partition_count: 4 }
        );
        assert_eq!(graph.exchanges[1].partitioning, Partitioning::Broadcast);
    }

    #[test]
    fn stage_planning_rejects_empty_worker_sets() {
        let plan = kaveon_sql::logical_plan::sql_to_logical_plan("SELECT * FROM orders").unwrap();
        let error = build_stage_graph("query-1", &plan, 0).unwrap_err();
        assert!(error.to_string().contains("at least one worker"));
    }
}
