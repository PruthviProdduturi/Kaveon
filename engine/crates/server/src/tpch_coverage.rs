//! TPC-H coverage as a gate: the twenty-two statements of
//! `engine/qualification/fixtures/tpch/trino-queries.sql`, run against a tiny
//! deterministic TPC-H (every table, Trino's column names and types) through
//! the node-local planner and, separately, through the distributed stage
//! planner's fragments executed in this process as two workers would run
//! them. The test prints a coverage table and holds the recorded truth:
//! every statement outside `KNOWN_UNSUPPORTED` must parse, plan and execute,
//! and every statement inside it must still fail, so the list cannot go
//! stale in either direction. `docs/qualification/tpch/coverage.md` is the
//! human record of the same table.
use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use arrow::array::{
    Array, ArrayRef, Date32Array, Float64Array, Int32Array, Int64Array, StringArray,
};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use kaveon_core::{
    AccessPattern, BatchOperator, CatalogManager, CatalogProvider, DataFormat, MemoryCatalog,
    QueryMemoryPool, StorageType, TableMeta,
};
use kaveon_sql::logical_plan::LogicalPlan;
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;

const QUERIES: &str = include_str!("../../../qualification/fixtures/tpch/trino-queries.sql");

/// Statements that do not run today, with the reason. A statement listed
/// here must still fail at some stage; one that starts working must be
/// removed from the list.
const KNOWN_UNSUPPORTED: &[(&str, &str)] = &[];

/// Statements whose fragments do not plan or execute today, with the reason.
const KNOWN_NO_DISTRIBUTED_PLAN: &[(&str, &str)] = &[];

const REGIONS: [&str; 5] = ["AFRICA", "AMERICA", "ASIA", "EUROPE", "MIDDLE EAST"];
const NATIONS: [(&str, i64); 25] = [
    ("ALGERIA", 0),
    ("ARGENTINA", 1),
    ("BRAZIL", 1),
    ("CANADA", 1),
    ("EGYPT", 4),
    ("ETHIOPIA", 0),
    ("FRANCE", 3),
    ("GERMANY", 3),
    ("INDIA", 2),
    ("INDONESIA", 2),
    ("IRAN", 4),
    ("IRAQ", 4),
    ("JAPAN", 2),
    ("JORDAN", 4),
    ("KENYA", 0),
    ("MOROCCO", 0),
    ("MOZAMBIQUE", 0),
    ("PERU", 1),
    ("CHINA", 2),
    ("ROMANIA", 3),
    ("SAUDI ARABIA", 4),
    ("VIETNAM", 2),
    ("RUSSIA", 3),
    ("UNITED KINGDOM", 3),
    ("UNITED STATES", 1),
];
const SEGMENTS: [&str; 5] = [
    "AUTOMOBILE",
    "BUILDING",
    "FURNITURE",
    "MACHINERY",
    "HOUSEHOLD",
];
const PRIORITIES: [&str; 5] = ["1-URGENT", "2-HIGH", "3-MEDIUM", "4-NOT SPECIFIED", "5-LOW"];
const TYPE_SYLLABLE_1: [&str; 6] = ["STANDARD", "SMALL", "MEDIUM", "LARGE", "ECONOMY", "PROMO"];
const TYPE_SYLLABLE_2: [&str; 5] = ["ANODIZED", "BURNISHED", "PLATED", "POLISHED", "BRUSHED"];
const TYPE_SYLLABLE_3: [&str; 5] = ["TIN", "NICKEL", "BRASS", "STEEL", "COPPER"];
const CONTAINER_1: [&str; 5] = ["SM", "LG", "MED", "JUMBO", "WRAP"];
const CONTAINER_2: [&str; 8] = ["CASE", "BOX", "BAG", "JAR", "PKG", "PACK", "CAN", "DRUM"];
const COLORS: [&str; 8] = [
    "forest",
    "green",
    "almond",
    "antique",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
];
const SHIP_INSTRUCTIONS: [&str; 4] = [
    "DELIVER IN PERSON",
    "COLLECT COD",
    "NONE",
    "TAKE BACK RETURN",
];
const SHIP_MODES: [&str; 7] = ["REG AIR", "AIR", "RAIL", "SHIP", "TRUCK", "MAIL", "FOB"];

const SUPPLIERS: i64 = 10;
/// The supplier in SAUDI ARABIA (nation 20, the third of
/// `NAMED_SUPPLIER_NATIONS`), who keeps every fifth order waiting (Q21).
const WAITING_SUPPLIER: i64 = 3;
const PARTS: i64 = 40;
const CUSTOMERS: i64 = 30;
const ORDERS: i64 = 150;

/// A deterministic mixer: the same rows on every run and machine.
fn mix(seed: u64) -> u64 {
    let mut value = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value ^= value >> 29;
    value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value ^ (value >> 32)
}

fn pick(seed: u64, salt: u64, modulo: usize) -> usize {
    (mix(seed.wrapping_mul(131).wrapping_add(salt)) % modulo as u64) as usize
}

fn days(date: &str) -> i32 {
    kaveon_core::predicate::date_literal_days(date).unwrap() as i32
}

enum Column {
    Int64(Vec<i64>),
    Int32(Vec<i32>),
    Float64(Vec<f64>),
    Utf8(Vec<String>),
    Date32(Vec<i32>),
}

struct Table {
    name: &'static str,
    columns: Vec<(&'static str, Column)>,
}

/// The number of suppliers of a part is four, as in the specification; the
/// four keys are distinct within a part.
fn part_supplier(partkey: i64, ordinal: i64) -> i64 {
    (partkey - 1 + ordinal * 3) % SUPPLIERS + 1
}

fn phone(nationkey: i64, seed: u64) -> String {
    format!(
        "{}-{:03}-{:03}-{:04}",
        10 + nationkey,
        pick(seed, 1, 900) + 100,
        pick(seed, 2, 900) + 100,
        pick(seed, 3, 9000) + 1000
    )
}

fn region() -> Table {
    Table {
        name: "region",
        columns: vec![
            ("r_regionkey", Column::Int64((0..5).collect())),
            (
                "r_name",
                Column::Utf8(REGIONS.iter().map(|name| (*name).to_owned()).collect()),
            ),
            (
                "r_comment",
                Column::Utf8(
                    REGIONS
                        .iter()
                        .map(|name| format!("{} region", name.to_lowercase()))
                        .collect(),
                ),
            ),
        ],
    }
}

fn nation() -> Table {
    Table {
        name: "nation",
        columns: vec![
            ("n_nationkey", Column::Int64((0..25).collect())),
            (
                "n_name",
                Column::Utf8(NATIONS.iter().map(|(name, _)| (*name).to_owned()).collect()),
            ),
            (
                "n_regionkey",
                Column::Int64(NATIONS.iter().map(|(_, region)| *region).collect()),
            ),
            (
                "n_comment",
                Column::Utf8(
                    NATIONS
                        .iter()
                        .map(|(name, _)| format!("{} nation", name.to_lowercase()))
                        .collect(),
                ),
            ),
        ],
    }
}

/// Nation keys: FRANCE 6, GERMANY 7, BRAZIL 2, CANADA 3, SAUDI ARABIA 20.
const NAMED_SUPPLIER_NATIONS: [i64; 5] = [6, 7, 20, 3, 2];
const NAMED_CUSTOMER_NATIONS: [i64; 6] = [7, 6, 2, 2, 24, 6];

fn supplier() -> Table {
    let keys: Vec<i64> = (1..=SUPPLIERS).collect();
    // The first suppliers sit in the nations the queries name, so every
    // query finds rows; the rest spread over the map.
    let nationkey = |key: i64| {
        NAMED_SUPPLIER_NATIONS
            .get((key - 1) as usize)
            .copied()
            .unwrap_or_else(|| pick(key as u64, 11, NATIONS.len()) as i64)
    };
    Table {
        name: "supplier",
        columns: vec![
            ("s_suppkey", Column::Int64(keys.clone())),
            (
                "s_name",
                Column::Utf8(keys.iter().map(|k| format!("Supplier#{k:09}")).collect()),
            ),
            (
                "s_address",
                Column::Utf8(
                    keys.iter()
                        .map(|k| format!("{} Supplier Street", pick(*k as u64, 12, 900) + 1))
                        .collect(),
                ),
            ),
            (
                "s_nationkey",
                Column::Int64(keys.iter().map(|k| nationkey(*k)).collect()),
            ),
            (
                "s_phone",
                Column::Utf8(
                    keys.iter()
                        .map(|k| phone(nationkey(*k), *k as u64 + 700))
                        .collect(),
                ),
            ),
            (
                "s_acctbal",
                Column::Float64(
                    keys.iter()
                        .map(|k| (pick(*k as u64, 13, 1_099_999) as f64 - 99_999.0) / 100.0)
                        .collect(),
                ),
            ),
            (
                "s_comment",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            if pick(*k as u64, 14, 5) == 0 {
                                "final Customer accounts sleep Complaints".to_owned()
                            } else {
                                "quickly regular packages".to_owned()
                            }
                        })
                        .collect(),
                ),
            ),
        ],
    }
}

fn part() -> Table {
    let keys: Vec<i64> = (1..=PARTS).collect();
    Table {
        name: "part",
        columns: vec![
            ("p_partkey", Column::Int64(keys.clone())),
            (
                "p_name",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            let seed = *k as u64;
                            // Parts 16-20 start with "forest" (Q20).
                            let first = if (16..=20).contains(k) {
                                "forest"
                            } else {
                                COLORS[pick(seed, 21, COLORS.len())]
                            };
                            format!(
                                "{} {} {}",
                                first,
                                COLORS[pick(seed, 22, COLORS.len())],
                                COLORS[pick(seed, 23, COLORS.len())]
                            )
                        })
                        .collect(),
                ),
            ),
            (
                "p_mfgr",
                Column::Utf8(
                    keys.iter()
                        .map(|k| format!("Manufacturer#{}", pick(*k as u64, 24, 5) + 1))
                        .collect(),
                ),
            ),
            (
                "p_brand",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            // Parts 6-10 are Brand#23 (Q17), 11-15 Brand#12
                            // (Q19), 21-25 Brand#34 (Q19).
                            match k {
                                6..=10 => "Brand#23".to_owned(),
                                11..=15 => "Brand#12".to_owned(),
                                21..=25 => "Brand#34".to_owned(),
                                _ => format!(
                                    "Brand#{}{}",
                                    pick(*k as u64, 25, 5) + 1,
                                    pick(*k as u64, 26, 5) + 1
                                ),
                            }
                        })
                        .collect(),
                ),
            ),
            (
                "p_type",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            let seed = *k as u64;
                            // Parts 1-5 are ECONOMY ANODIZED STEEL (Q8);
                            // parts 11-15 end in BRASS (Q2).
                            match k {
                                1..=5 => "ECONOMY ANODIZED STEEL".to_owned(),
                                11..=15 => format!(
                                    "{} {} BRASS",
                                    TYPE_SYLLABLE_1[pick(seed, 27, TYPE_SYLLABLE_1.len())],
                                    TYPE_SYLLABLE_2[pick(seed, 28, TYPE_SYLLABLE_2.len())]
                                ),
                                _ => format!(
                                    "{} {} {}",
                                    TYPE_SYLLABLE_1[pick(seed, 27, TYPE_SYLLABLE_1.len())],
                                    TYPE_SYLLABLE_2[pick(seed, 28, TYPE_SYLLABLE_2.len())],
                                    TYPE_SYLLABLE_3[pick(seed, 29, TYPE_SYLLABLE_3.len())]
                                ),
                            }
                        })
                        .collect(),
                ),
            ),
            (
                "p_size",
                Column::Int32(
                    keys.iter()
                        .map(|k| match k {
                            // Size 15 for the BRASS parts (Q2); small sizes
                            // for the branded parts (Q19).
                            11..=15 => 15,
                            6..=10 | 21..=25 => pick(*k as u64, 30, 5) as i32 + 1,
                            _ => pick(*k as u64, 30, 50) as i32 + 1,
                        })
                        .collect(),
                ),
            ),
            (
                "p_container",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            let seed = *k as u64;
                            match k {
                                6..=10 => "MED BOX".to_owned(),
                                11..=15 => "SM BOX".to_owned(),
                                21..=25 => "LG PACK".to_owned(),
                                _ => format!(
                                    "{} {}",
                                    CONTAINER_1[pick(seed, 31, CONTAINER_1.len())],
                                    CONTAINER_2[pick(seed, 32, CONTAINER_2.len())]
                                ),
                            }
                        })
                        .collect(),
                ),
            ),
            (
                "p_retailprice",
                Column::Float64(
                    keys.iter()
                        .map(|k| 900.0 + (*k % 10) as f64 * 100.0 + (*k % 100) as f64 / 100.0)
                        .collect(),
                ),
            ),
            (
                "p_comment",
                Column::Utf8(keys.iter().map(|_| "regular deposits".to_owned()).collect()),
            ),
        ],
    }
}

fn partsupp() -> Table {
    let mut partkey = Vec::new();
    let mut suppkey = Vec::new();
    let mut availqty = Vec::new();
    let mut supplycost = Vec::new();
    for part in 1..=PARTS {
        for ordinal in 0..4 {
            let seed = (part * 4 + ordinal) as u64;
            partkey.push(part);
            suppkey.push(part_supplier(part, ordinal));
            availqty.push(pick(seed, 41, 9_999) as i32 + 1);
            supplycost.push((pick(seed, 42, 99_900) as f64 + 100.0) / 100.0);
        }
    }
    let rows = partkey.len();
    Table {
        name: "partsupp",
        columns: vec![
            ("ps_partkey", Column::Int64(partkey)),
            ("ps_suppkey", Column::Int64(suppkey)),
            ("ps_availqty", Column::Int32(availqty)),
            ("ps_supplycost", Column::Float64(supplycost)),
            (
                "ps_comment",
                Column::Utf8(vec!["carefully ironic accounts".to_owned(); rows]),
            ),
        ],
    }
}

fn customer() -> Table {
    let keys: Vec<i64> = (1..=CUSTOMERS).collect();
    let nationkey = |key: i64| {
        NAMED_CUSTOMER_NATIONS
            .get((key - 1) as usize)
            .copied()
            .unwrap_or_else(|| pick(key as u64, 51, NATIONS.len()) as i64)
    };
    Table {
        name: "customer",
        columns: vec![
            ("c_custkey", Column::Int64(keys.clone())),
            (
                "c_name",
                Column::Utf8(keys.iter().map(|k| format!("Customer#{k:09}")).collect()),
            ),
            (
                "c_address",
                Column::Utf8(
                    keys.iter()
                        .map(|k| format!("{} Customer Avenue", pick(*k as u64, 52, 900) + 1))
                        .collect(),
                ),
            ),
            (
                "c_nationkey",
                Column::Int64(keys.iter().map(|k| nationkey(*k)).collect()),
            ),
            (
                "c_phone",
                Column::Utf8(
                    keys.iter()
                        .map(|k| phone(nationkey(*k), *k as u64 + 900))
                        .collect(),
                ),
            ),
            (
                "c_acctbal",
                Column::Float64(
                    keys.iter()
                        .map(|k| (pick(*k as u64, 53, 1_099_999) as f64 - 99_999.0) / 100.0)
                        .collect(),
                ),
            ),
            (
                "c_mktsegment",
                Column::Utf8(
                    keys.iter()
                        .map(|k| SEGMENTS[pick(*k as u64, 54, SEGMENTS.len())].to_owned())
                        .collect(),
                ),
            ),
            (
                "c_comment",
                Column::Utf8(keys.iter().map(|_| "even requests".to_owned()).collect()),
            ),
        ],
    }
}

struct OrderRows {
    keys: Vec<i64>,
    custkeys: Vec<i64>,
    dates: Vec<i32>,
}

/// The order rows for a fixture of `orders` orders (the gate's `ORDERS`,
/// or another scale of the same shape). A third of the customers place
/// no orders, as in the specification.
fn order_rows_for(orders: i64) -> OrderRows {
    let keys: Vec<i64> = (1..=orders).collect();
    let custkeys = keys
        .iter()
        .map(|k| {
            let mut custkey = pick(*k as u64, 61, CUSTOMERS as usize) as i64 + 1;
            if custkey % 3 == 0 {
                custkey -= 1;
            }
            custkey
        })
        .collect();
    let epoch = days("1992-01-01");
    let dates = keys
        .iter()
        .map(|k| epoch + pick(*k as u64, 62, 2_405) as i32)
        .collect();
    OrderRows {
        keys,
        custkeys,
        dates,
    }
}

fn orders(rows: &OrderRows, totals: &[f64]) -> Table {
    let keys = &rows.keys;
    Table {
        name: "orders",
        columns: vec![
            ("o_orderkey", Column::Int64(keys.clone())),
            ("o_custkey", Column::Int64(rows.custkeys.clone())),
            (
                "o_orderstatus",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            // Every fifth order was kept waiting and has
                            // finished (Q21).
                            if k % 5 == 0 {
                                "F".to_owned()
                            } else {
                                ["F", "O", "P"][pick(*k as u64, 63, 3)].to_owned()
                            }
                        })
                        .collect(),
                ),
            ),
            ("o_totalprice", Column::Float64(totals.to_vec())),
            ("o_orderdate", Column::Date32(rows.dates.clone())),
            (
                "o_orderpriority",
                Column::Utf8(
                    keys.iter()
                        .map(|k| PRIORITIES[pick(*k as u64, 64, PRIORITIES.len())].to_owned())
                        .collect(),
                ),
            ),
            (
                "o_clerk",
                Column::Utf8(
                    keys.iter()
                        .map(|k| format!("Clerk#{:09}", pick(*k as u64, 65, 20) + 1))
                        .collect(),
                ),
            ),
            ("o_shippriority", Column::Int32(vec![0; keys.len()])),
            (
                "o_comment",
                Column::Utf8(
                    keys.iter()
                        .map(|k| {
                            if pick(*k as u64, 66, 6) == 0 {
                                "blithely special packages requests".to_owned()
                            } else {
                                "furiously final deposits".to_owned()
                            }
                        })
                        .collect(),
                ),
            ),
        ],
    }
}

/// Line items and each order's total price (the sum of its extended prices).
fn lineitem(rows: &OrderRows, retail: &[f64]) -> (Table, Vec<f64>) {
    let mut orderkey = Vec::new();
    let mut partkey = Vec::new();
    let mut suppkey = Vec::new();
    let mut linenumber = Vec::new();
    let mut quantity = Vec::new();
    let mut extendedprice = Vec::new();
    let mut discount = Vec::new();
    let mut tax = Vec::new();
    let mut returnflag = Vec::new();
    let mut linestatus = Vec::new();
    let mut shipdate = Vec::new();
    let mut commitdate = Vec::new();
    let mut receiptdate = Vec::new();
    let mut shipinstruct = Vec::new();
    let mut shipmode = Vec::new();
    let mut totals = Vec::new();
    for (order, (key, orderdate)) in rows.keys.iter().zip(&rows.dates).enumerate() {
        // Every twenty-fifth order is a large one (seven full lines, Q18).
        let large = key % 25 == 0;
        // Every fifth order is one the SAUDI ARABIA supplier kept waiting
        // (Q21): its first line is supplier 3's, received after its
        // commit date, and its other lines (at least one, from other
        // suppliers) are received on time. Its status is F (orders()).
        let waiting = key % 5 == 0;
        let lines = if large {
            7
        } else if waiting {
            pick(*key as u64, 71, 6) + 2
        } else {
            pick(*key as u64, 71, 7) + 1
        };
        let mut total = 0.0;
        for line in 1..=lines {
            let seed = (order * 8 + line) as u64;
            let kept_waiting = waiting && line == 1;
            // Supplier 3 supplies parts 3, 13, 23 and 33 (part_supplier
            // with ordinal 0).
            let part = if kept_waiting {
                3 + 10 * pick(seed, 84, 4) as i64
            } else {
                pick(seed, 72, PARTS as usize) as i64 + 1
            };
            let supplier = if kept_waiting {
                WAITING_SUPPLIER
            } else if waiting {
                let ordinal = pick(seed, 75, 4) as i64;
                let candidate = part_supplier(part, ordinal);
                if candidate == WAITING_SUPPLIER {
                    part_supplier(part, (ordinal + 1) % 4)
                } else {
                    candidate
                }
            } else {
                part_supplier(part, pick(seed, 75, 4) as i64)
            };
            let qty = if large {
                50.0
            } else {
                pick(seed, 73, 50) as f64 + 1.0
            };
            let price = qty * retail[(part - 1) as usize];
            let ship = orderdate + pick(seed, 74, 121) as i32 + 1;
            let commit = orderdate + pick(seed, 79, 61) as i32 + 30;
            let receipt = if kept_waiting {
                commit + pick(seed, 80, 30) as i32 + 1
            } else if waiting {
                commit - pick(seed, 80, 30) as i32
            } else {
                ship + pick(seed, 80, 30) as i32 + 1
            };
            orderkey.push(*key);
            partkey.push(part);
            suppkey.push(supplier);
            linenumber.push(line as i32);
            quantity.push(qty);
            extendedprice.push(price);
            discount.push(pick(seed, 76, 11) as f64 / 100.0);
            tax.push(pick(seed, 77, 9) as f64 / 100.0);
            returnflag.push(["R", "A", "N"][pick(seed, 78, 3)].to_owned());
            linestatus.push(if ship > days("1995-06-17") { "O" } else { "F" }.to_owned());
            shipdate.push(ship);
            commitdate.push(commit);
            receiptdate.push(receipt);
            // Branded parts (Q19) ship by air, in person, half the time.
            let branded = matches!(part, 6..=15 | 21..=25) && pick(seed, 83, 2) == 0;
            shipinstruct.push(if branded {
                "DELIVER IN PERSON".to_owned()
            } else {
                SHIP_INSTRUCTIONS[pick(seed, 81, SHIP_INSTRUCTIONS.len())].to_owned()
            });
            shipmode.push(if branded {
                "AIR".to_owned()
            } else {
                SHIP_MODES[pick(seed, 82, SHIP_MODES.len())].to_owned()
            });
            total += price;
        }
        totals.push(total);
    }
    let count = orderkey.len();
    let table = Table {
        name: "lineitem",
        columns: vec![
            ("l_orderkey", Column::Int64(orderkey)),
            ("l_partkey", Column::Int64(partkey)),
            ("l_suppkey", Column::Int64(suppkey)),
            ("l_linenumber", Column::Int32(linenumber)),
            ("l_quantity", Column::Float64(quantity)),
            ("l_extendedprice", Column::Float64(extendedprice)),
            ("l_discount", Column::Float64(discount)),
            ("l_tax", Column::Float64(tax)),
            ("l_returnflag", Column::Utf8(returnflag)),
            ("l_linestatus", Column::Utf8(linestatus)),
            ("l_shipdate", Column::Date32(shipdate)),
            ("l_commitdate", Column::Date32(commitdate)),
            ("l_receiptdate", Column::Date32(receiptdate)),
            ("l_shipinstruct", Column::Utf8(shipinstruct)),
            ("l_shipmode", Column::Utf8(shipmode)),
            (
                "l_comment",
                Column::Utf8(vec!["pending packages".to_owned(); count]),
            ),
        ],
    };
    (table, totals)
}

fn tables() -> Vec<Table> {
    tables_for(ORDERS)
}

/// Every table, with `orders` orders and their lineitems.
fn tables_for(order_count: i64) -> Vec<Table> {
    let part = part();
    let retail: Vec<f64> = match &part.columns[7].1 {
        Column::Float64(values) => values.clone(),
        _ => unreachable!("p_retailprice is the eighth column"),
    };
    let rows = order_rows_for(order_count);
    let (lineitem, totals) = lineitem(&rows, &retail);
    vec![
        region(),
        nation(),
        supplier(),
        part,
        partsupp(),
        customer(),
        orders(&rows, &totals),
        lineitem,
    ]
}

fn batch(table: &Table) -> RecordBatch {
    let mut fields = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();
    for (name, column) in &table.columns {
        let (data_type, array): (DataType, ArrayRef) = match column {
            Column::Int64(values) => (DataType::Int64, Arc::new(Int64Array::from(values.clone()))),
            Column::Int32(values) => (DataType::Int32, Arc::new(Int32Array::from(values.clone()))),
            Column::Float64(values) => (
                DataType::Float64,
                Arc::new(Float64Array::from(values.clone())),
            ),
            Column::Utf8(values) => (
                DataType::Utf8,
                Arc::new(StringArray::from_iter_values(values.iter())),
            ),
            Column::Date32(values) => (
                DataType::Date32,
                Arc::new(Date32Array::from(values.clone())),
            ),
        };
        fields.push(Field::new(*name, data_type, true));
        arrays.push(array);
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).unwrap()
}

fn write(directory: &std::path::Path, table: &Table) -> TableMeta {
    let file = format!("{}.parquet", table.name);
    let batch = batch(table);
    let properties = WriterProperties::builder()
        .set_max_row_group_size(256)
        .build();
    let mut writer = ArrowWriter::try_new(
        File::create(directory.join(&file)).unwrap(),
        batch.schema(),
        Some(properties),
    )
    .unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    TableMeta {
        name: table.name.to_owned(),
        arrow_schema: batch.schema(),
        location: file,
        access: AccessPattern::Shortcut,
        format: DataFormat::Parquet,
    }
}

/// The twenty-two statements in file order, `(id, sql)`.
fn statements() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut lines = QUERIES.lines();
    while let Some(line) = lines.next() {
        if let Some(number) = line.strip_prefix("-- Q")
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
        {
            let sql = lines
                .next()
                .expect("a statement follows its label")
                .trim()
                .trim_end_matches(';')
                .to_owned();
            out.push((format!("q{number}"), sql));
        }
    }
    assert_eq!(
        out.len(),
        22,
        "the TPC-H file carries twenty-two statements"
    );
    out
}

/// Rows as text, one string per row.
fn rows(operator: &mut dyn BatchOperator) -> kaveon_core::Result<Vec<String>> {
    let mut batches = Vec::new();
    while let Some(batch) = operator.next_batch()? {
        batches.push(batch);
    }
    batch_rows(&batches)
}

fn batch_rows(batches: &[RecordBatch]) -> kaveon_core::Result<Vec<String>> {
    let mut rows = Vec::new();
    for batch in batches {
        let columns = batch
            .columns()
            .iter()
            .map(|column| cast(column, &DataType::Utf8))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for row in 0..batch.num_rows() {
            let cells = columns
                .iter()
                .map(|column| {
                    let column = column.as_any().downcast_ref::<StringArray>().unwrap();
                    if column.is_null(row) {
                        "NULL".to_owned()
                    } else {
                        column.value(row).to_owned()
                    }
                })
                .collect::<Vec<_>>();
            rows.push(cells.join(" | "));
        }
    }
    Ok(rows)
}

#[derive(Debug, Default)]
struct Coverage {
    id: String,
    parsed: Option<String>,
    planned: Option<String>,
    executed: Option<String>,
    row_count: usize,
    first_row: String,
    distributed: Option<String>,
}

impl Coverage {
    fn local_ok(&self) -> bool {
        self.parsed.is_none() && self.planned.is_none() && self.executed.is_none()
    }

    fn failure(&self) -> Option<String> {
        self.parsed
            .as_ref()
            .map(|error| format!("parse: {error}"))
            .or_else(|| self.planned.as_ref().map(|error| format!("plan: {error}")))
            .or_else(|| {
                self.executed
                    .as_ref()
                    .map(|error| format!("execute: {error}"))
            })
    }
}

pub(crate) struct Fixture {
    directory: PathBuf,
    pub(crate) manager: CatalogManager,
}

impl Fixture {
    pub(crate) fn new(label: &str) -> Self {
        Self::scaled(label, ORDERS)
    }

    /// The gate's tables with `orders` orders: the same generator at
    /// another scale, for a test that needs a build side of a size.
    pub(crate) fn scaled(label: &str, orders: i64) -> Self {
        let directory =
            std::env::temp_dir().join(format!("kaveon-tpch-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut catalog = MemoryCatalog::new(
            "tpch",
            StorageType::Local {
                base_path: directory.clone(),
            },
        )
        .with_schema("tiny");
        for table in tables_for(orders) {
            let meta = write(&directory, &table);
            catalog.register_table("tiny", meta).unwrap();
        }
        let mut manager = CatalogManager::new("tpch", "tiny");
        manager.register_catalog(Box::new(catalog));
        Self { directory, manager }
    }
}

impl Fixture {
    /// One statement as the API pipelines take it: lowered for the
    /// binder, qualified, bound, filters and projections pushed down.
    fn optimized(&self, statement: &str) -> kaveon_core::Result<LogicalPlan> {
        let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(statement)?;
        crate::planner::qualify_tables(&mut plan, "tpch", "tiny");
        let plan = kaveon_optim::binder::bind(plan, &self.manager)?;
        let plan = kaveon_optim::rules::push_filter_down(plan);
        let plan = kaveon_optim::rules::push_projection_down(plan);
        Ok(plan)
    }

    /// Execute one statement through the node-local planner and through
    /// its distributed fragments run in this process as two workers; the
    /// rows of each come back as text.
    fn run(&self, statement: &str) -> kaveon_core::Result<Answers> {
        let plan = self.optimized(statement)?;
        let pool = QueryMemoryPool::new("tpch", 256 * 1024 * 1024)?;
        let mut planned = crate::planner::plan_query_with_memory(&plan, &self.manager, &pool)?;
        let local = rows(planned.operator.as_mut())?;
        drop(planned);
        assert_eq!(pool.snapshot().current_bytes, 0, "leaked reservations");
        let pool = QueryMemoryPool::new("tpch-distributed", 256 * 1024 * 1024)?;
        let distributed = batch_rows(&crate::differential_tests::execute_distributed(
            "tpch",
            &plan,
            &self.manager,
            2,
            &pool,
        )?)?;
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "leaked distributed reservations"
        );
        Ok(Answers { local, distributed })
    }
}

/// One statement's rows as text from the node-local planner and from the
/// distributed fragments; doubles may differ in their last digits between
/// the two (the partial sums fold in another order), so each is checked
/// against the expected answer to the tolerance rather than against the
/// other.
struct Answers {
    local: Vec<String>,
    distributed: Vec<String>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// The generated rows, by table and column, for computing answers
/// independently of the Engine.
struct Dataset {
    tables: Vec<Table>,
}

impl Dataset {
    fn column(&self, table: &str, column: &str) -> &Column {
        &self
            .tables
            .iter()
            .find(|candidate| candidate.name == table)
            .unwrap_or_else(|| panic!("table {table}"))
            .columns
            .iter()
            .find(|(name, _)| *name == column)
            .unwrap_or_else(|| panic!("column {table}.{column}"))
            .1
    }

    fn ints(&self, table: &str, column: &str) -> Vec<i64> {
        match self.column(table, column) {
            Column::Int64(values) => values.clone(),
            Column::Int32(values) => values.iter().map(|value| i64::from(*value)).collect(),
            Column::Date32(values) => values.iter().map(|value| i64::from(*value)).collect(),
            _ => panic!("{table}.{column} is not integral"),
        }
    }

    fn floats(&self, table: &str, column: &str) -> Vec<f64> {
        match self.column(table, column) {
            Column::Float64(values) => values.clone(),
            _ => panic!("{table}.{column} is not a double"),
        }
    }

    fn texts(&self, table: &str, column: &str) -> Vec<String> {
        match self.column(table, column) {
            Column::Utf8(values) => values.clone(),
            _ => panic!("{table}.{column} is not text"),
        }
    }
}

/// A cell of an expected row.
#[derive(Debug, Clone)]
enum Cell {
    Int(i64),
    Float(f64),
    Text(String),
    Date(i64),
}

/// `YYYY-MM-DD` for a day number, as the Engine renders a date.
fn date_text(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

/// The Engine's rows, from both paths, against the expected ones:
/// integers and text exactly, doubles to a relative tolerance, dates by
/// their text.
fn assert_answers(query: &str, answers: &Answers, expected: &[Vec<Cell>]) {
    assert_rows(query, &answers.local, expected);
    assert_rows(
        &format!("{query} (distributed)"),
        &answers.distributed,
        expected,
    );
}

fn assert_rows(query: &str, actual: &[String], expected: &[Vec<Cell>]) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{query}: {} rows, expected {}:\n{}",
        actual.len(),
        expected.len(),
        actual.join("\n")
    );
    for (row, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        let cells = actual.split(" | ").collect::<Vec<_>>();
        assert_eq!(cells.len(), expected.len(), "{query} row {row}: {actual}");
        for (cell, expected) in cells.iter().zip(expected) {
            let matches = match expected {
                Cell::Int(value) => cell.parse::<i64>().ok() == Some(*value),
                Cell::Float(value) => cell
                    .parse::<f64>()
                    .is_ok_and(|actual| (actual - value).abs() <= 1e-9 * value.abs().max(1.0)),
                Cell::Text(value) => cell == value,
                Cell::Date(days) => *cell == date_text(*days),
            };
            assert!(matches, "{query} row {row}: {actual} versus {expected:?}");
        }
    }
}

fn like_special_requests(comment: &str) -> bool {
    comment
        .find("special")
        .is_some_and(|start| comment[start + "special".len()..].contains("requests"))
}

#[test]
fn q17_correlated_scalar_avg_survives_reversed_comma_join_key() {
    let fixture = Fixture::new("q17-join-orientation");
    let sql = statements()
        .into_iter()
        .find(|(id, _)| id == "q17")
        .map(|(_, sql)| sql)
        .expect("TPC-H Q17 fixture query");

    let answers = fixture.run(&sql).expect("Q17 executes in both modes");
    assert_eq!(answers.local.len(), 1);
    assert_eq!(answers.distributed.len(), 1);
    let local = answers.local[0]
        .parse::<f64>()
        .expect("local Q17 result is numeric");
    let distributed = answers.distributed[0]
        .parse::<f64>()
        .expect("distributed Q17 result is numeric");
    let tolerance = 1e-12 * local.abs().max(distributed.abs()).max(1.0);
    assert!(
        (local - distributed).abs() <= tolerance,
        "local Q17 result {local} differs from distributed result {distributed} by more than {tolerance}"
    );
}

#[test]
fn the_tpch_answers_match_an_independent_computation() {
    let fixture = Fixture::new("answers");
    let data = Dataset { tables: tables() };
    let statement = |id: &str| {
        statements()
            .into_iter()
            .find(|(candidate, _)| candidate == id)
            .map(|(_, sql)| sql)
            .unwrap()
    };
    let l_orderkey = data.ints("lineitem", "l_orderkey");
    let l_partkey = data.ints("lineitem", "l_partkey");
    let l_suppkey = data.ints("lineitem", "l_suppkey");
    let l_quantity = data.floats("lineitem", "l_quantity");
    let l_extendedprice = data.floats("lineitem", "l_extendedprice");
    let l_discount = data.floats("lineitem", "l_discount");
    let l_tax = data.floats("lineitem", "l_tax");
    let l_returnflag = data.texts("lineitem", "l_returnflag");
    let l_linestatus = data.texts("lineitem", "l_linestatus");
    let l_shipdate = data.ints("lineitem", "l_shipdate");
    let l_commitdate = data.ints("lineitem", "l_commitdate");
    let l_receiptdate = data.ints("lineitem", "l_receiptdate");
    let o_orderkey = data.ints("orders", "o_orderkey");
    let o_custkey = data.ints("orders", "o_custkey");
    let o_orderdate = data.ints("orders", "o_orderdate");
    let o_orderpriority = data.texts("orders", "o_orderpriority");
    let o_totalprice = data.floats("orders", "o_totalprice");
    let o_comment = data.texts("orders", "o_comment");
    let c_custkey = data.ints("customer", "c_custkey");
    let c_name = data.texts("customer", "c_name");
    let c_phone = data.texts("customer", "c_phone");
    let c_acctbal = data.floats("customer", "c_acctbal");
    let p_partkey = data.ints("part", "p_partkey");
    let p_brand = data.texts("part", "p_brand");
    let p_container = data.texts("part", "p_container");
    let p_type = data.texts("part", "p_type");
    let p_size = data.ints("part", "p_size");
    let p_mfgr = data.texts("part", "p_mfgr");
    let p_name = data.texts("part", "p_name");
    let ps_partkey = data.ints("partsupp", "ps_partkey");
    let ps_suppkey = data.ints("partsupp", "ps_suppkey");
    let ps_supplycost = data.floats("partsupp", "ps_supplycost");
    let ps_availqty = data.ints("partsupp", "ps_availqty");
    let s_suppkey = data.ints("supplier", "s_suppkey");
    let s_name = data.texts("supplier", "s_name");
    let s_address = data.texts("supplier", "s_address");
    let s_nationkey = data.ints("supplier", "s_nationkey");
    let s_phone = data.texts("supplier", "s_phone");
    let s_acctbal = data.floats("supplier", "s_acctbal");
    let s_comment = data.texts("supplier", "s_comment");
    let n_regionkey = data.ints("nation", "n_regionkey");
    let n_name = data.texts("nation", "n_name");
    let day = |date: &str| i64::from(days(date));

    // Q1: pricing summary.
    {
        let cutoff = day("1998-12-01") - 90;
        #[derive(Default)]
        struct Summary {
            quantity: f64,
            price: f64,
            discounted: f64,
            charge: f64,
            discount: f64,
            count: i64,
        }
        let mut groups: BTreeMap<(String, String), Summary> = BTreeMap::new();
        for line in 0..l_orderkey.len() {
            if l_shipdate[line] > cutoff {
                continue;
            }
            let group = groups
                .entry((l_returnflag[line].clone(), l_linestatus[line].clone()))
                .or_default();
            let discounted = l_extendedprice[line] * (1.0 - l_discount[line]);
            group.quantity += l_quantity[line];
            group.price += l_extendedprice[line];
            group.discounted += discounted;
            group.charge += discounted * (1.0 + l_tax[line]);
            group.discount += l_discount[line];
            group.count += 1;
        }
        let expected = groups
            .into_iter()
            .map(|((flag, status), summary)| {
                let n = summary.count as f64;
                vec![
                    Cell::Text(flag),
                    Cell::Text(status),
                    Cell::Float(summary.quantity),
                    Cell::Float(summary.price),
                    Cell::Float(summary.discounted),
                    Cell::Float(summary.charge),
                    Cell::Float(summary.quantity / n),
                    Cell::Float(summary.price / n),
                    Cell::Float(summary.discount / n),
                    Cell::Int(summary.count),
                ]
            })
            .collect::<Vec<_>>();
        assert_answers("q1", &fixture.run(&statement("q1")).unwrap(), &expected);
    }

    // Q2: minimum-cost supplier per size-15 BRASS part in EUROPE.
    {
        let europe = |nation: i64| n_regionkey[nation as usize] == 3;
        let supplier_index = |key: i64| s_suppkey.iter().position(|s| *s == key).unwrap();
        let mut minimum: BTreeMap<i64, f64> = BTreeMap::new();
        for row in 0..ps_partkey.len() {
            let supplier = supplier_index(ps_suppkey[row]);
            if europe(s_nationkey[supplier]) {
                let entry = minimum.entry(ps_partkey[row]).or_insert(f64::INFINITY);
                *entry = entry.min(ps_supplycost[row]);
            }
        }
        let mut rows = Vec::new();
        for row in 0..ps_partkey.len() {
            let part = (ps_partkey[row] - 1) as usize;
            let supplier = supplier_index(ps_suppkey[row]);
            if p_size[part] == 15
                && p_type[part].ends_with("BRASS")
                && europe(s_nationkey[supplier])
                && minimum[&ps_partkey[row]] == ps_supplycost[row]
            {
                rows.push((
                    s_acctbal[supplier],
                    s_name[supplier].clone(),
                    n_name[s_nationkey[supplier] as usize].clone(),
                    p_partkey[part],
                    p_mfgr[part].clone(),
                    s_address[supplier].clone(),
                    s_phone[supplier].clone(),
                    s_comment[supplier].clone(),
                ));
            }
        }
        rows.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap()
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.3.cmp(&b.3))
        });
        assert!(!rows.is_empty());
        let expected = rows
            .into_iter()
            .take(100)
            .map(|row| {
                vec![
                    Cell::Float(row.0),
                    Cell::Text(row.1),
                    Cell::Text(row.2),
                    Cell::Int(row.3),
                    Cell::Text(row.4),
                    Cell::Text(row.5),
                    Cell::Text(row.6),
                    Cell::Text(row.7),
                ]
            })
            .collect::<Vec<_>>();
        assert_answers("q2", &fixture.run(&statement("q2")).unwrap(), &expected);
    }

    // Q4: orders with a late line item, by priority.
    {
        let (low, high) = (day("1993-07-01"), day("1993-10-01"));
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for order in 0..o_orderkey.len() {
            if o_orderdate[order] < low || o_orderdate[order] >= high {
                continue;
            }
            let late = (0..l_orderkey.len()).any(|line| {
                l_orderkey[line] == o_orderkey[order] && l_commitdate[line] < l_receiptdate[line]
            });
            if late {
                *counts.entry(o_orderpriority[order].clone()).or_default() += 1;
            }
        }
        assert!(!counts.is_empty());
        let expected = counts
            .into_iter()
            .map(|(priority, count)| vec![Cell::Text(priority), Cell::Int(count)])
            .collect::<Vec<_>>();
        assert_answers("q4", &fixture.run(&statement("q4")).unwrap(), &expected);
    }

    // Q6: forecasting revenue change.
    {
        let (low, high) = (day("1994-01-01"), day("1995-01-01"));
        let revenue: f64 = (0..l_orderkey.len())
            .filter(|line| {
                l_shipdate[*line] >= low
                    && l_shipdate[*line] < high
                    && l_discount[*line] >= 0.05
                    && l_discount[*line] <= 0.07
                    && l_quantity[*line] < 24.0
            })
            .map(|line| l_extendedprice[line] * l_discount[line])
            .sum();
        assert!(revenue > 0.0);
        assert_answers(
            "q6",
            &fixture.run(&statement("q6")).unwrap(),
            &[vec![Cell::Float(revenue)]],
        );
    }

    // Q13: customer distribution.
    {
        let mut per_customer: BTreeMap<i64, i64> = c_custkey.iter().map(|key| (*key, 0)).collect();
        for order in 0..o_orderkey.len() {
            if !like_special_requests(&o_comment[order]) {
                *per_customer.get_mut(&o_custkey[order]).unwrap() += 1;
            }
        }
        let mut distribution: BTreeMap<i64, i64> = BTreeMap::new();
        for count in per_customer.values() {
            *distribution.entry(*count).or_default() += 1;
        }
        let mut rows = distribution.into_iter().collect::<Vec<_>>();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let expected = rows
            .into_iter()
            .map(|(count, customers)| vec![Cell::Int(count), Cell::Int(customers)])
            .collect::<Vec<_>>();
        assert_answers("q13", &fixture.run(&statement("q13")).unwrap(), &expected);
    }

    // Q17: small-quantity-order revenue.
    {
        let mut per_part: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
        for line in 0..l_orderkey.len() {
            let entry = per_part.entry(l_partkey[line]).or_default();
            entry.0 += l_quantity[line];
            entry.1 += 1.0;
        }
        let total: f64 = (0..l_orderkey.len())
            .filter(|line| {
                let part = (l_partkey[*line] - 1) as usize;
                let (sum, count) = per_part[&l_partkey[*line]];
                p_brand[part] == "Brand#23"
                    && p_container[part] == "MED BOX"
                    && l_quantity[*line] < 0.2 * (sum / count)
            })
            .map(|line| l_extendedprice[line])
            .sum();
        assert!(total > 0.0);
        assert_answers(
            "q17",
            &fixture.run(&statement("q17")).unwrap(),
            &[vec![Cell::Float(total / 7.0)]],
        );
    }

    // Q18: large-volume customers.
    {
        let mut quantity: BTreeMap<i64, f64> = BTreeMap::new();
        for line in 0..l_orderkey.len() {
            *quantity.entry(l_orderkey[line]).or_default() += l_quantity[line];
        }
        let mut rows = Vec::new();
        for order in 0..o_orderkey.len() {
            let sum = quantity[&o_orderkey[order]];
            if sum > 300.0 {
                let customer = (o_custkey[order] - 1) as usize;
                rows.push((
                    c_name[customer].clone(),
                    c_custkey[customer],
                    o_orderkey[order],
                    o_orderdate[order],
                    o_totalprice[order],
                    sum,
                ));
            }
        }
        rows.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap().then_with(|| a.3.cmp(&b.3)));
        assert!(!rows.is_empty());
        let expected = rows
            .into_iter()
            .take(100)
            .map(|row| {
                vec![
                    Cell::Text(row.0),
                    Cell::Int(row.1),
                    Cell::Int(row.2),
                    Cell::Date(row.3),
                    Cell::Float(row.4),
                    Cell::Float(row.5),
                ]
            })
            .collect::<Vec<_>>();
        assert_answers("q18", &fixture.run(&statement("q18")).unwrap(), &expected);
    }

    // Q20: potential part promotion.
    {
        let (low, high) = (day("1994-01-01"), day("1995-01-01"));
        let forest: Vec<i64> = (0..p_partkey.len())
            .filter(|part| p_name[*part].starts_with("forest"))
            .map(|part| p_partkey[part])
            .collect();
        let shipped = |part: i64, supplier: i64| -> f64 {
            (0..l_orderkey.len())
                .filter(|line| {
                    l_partkey[*line] == part
                        && l_suppkey[*line] == supplier
                        && l_shipdate[*line] >= low
                        && l_shipdate[*line] < high
                })
                .map(|line| l_quantity[line])
                .sum()
        };
        let mut suppliers = Vec::new();
        for supplier in 0..s_suppkey.len() {
            if n_name[s_nationkey[supplier] as usize] != "CANADA" {
                continue;
            }
            // The correlated sum has no row for a pair with nothing
            // shipped: such a pair does not qualify.
            let qualifies = (0..ps_partkey.len()).any(|row| {
                ps_suppkey[row] == s_suppkey[supplier] && forest.contains(&ps_partkey[row]) && {
                    let lines = (0..l_orderkey.len()).any(|line| {
                        l_partkey[line] == ps_partkey[row]
                            && l_suppkey[line] == ps_suppkey[row]
                            && l_shipdate[line] >= low
                            && l_shipdate[line] < high
                    });
                    lines
                        && ps_availqty[row] as f64 > 0.5 * shipped(ps_partkey[row], ps_suppkey[row])
                }
            });
            if qualifies {
                suppliers.push((s_name[supplier].clone(), s_address[supplier].clone()));
            }
        }
        suppliers.sort();
        assert!(!suppliers.is_empty());
        let expected = suppliers
            .into_iter()
            .map(|(name, address)| vec![Cell::Text(name), Cell::Text(address)])
            .collect::<Vec<_>>();
        assert_answers("q20", &fixture.run(&statement("q20")).unwrap(), &expected);
    }

    // Q22: global sales opportunity.
    {
        let codes = ["13", "31", "23", "29", "30", "18", "17"];
        let code = |customer: usize| c_phone[customer][..2].to_owned();
        let (sum, count) = (0..c_custkey.len())
            .filter(|customer| {
                c_acctbal[*customer] > 0.0 && codes.contains(&code(*customer).as_str())
            })
            .fold((0.0, 0.0), |(sum, count), customer| {
                (sum + c_acctbal[customer], count + 1.0)
            });
        let average = sum / count;
        let mut groups: BTreeMap<String, (i64, f64)> = BTreeMap::new();
        for customer in 0..c_custkey.len() {
            let has_orders = o_custkey.contains(&c_custkey[customer]);
            if codes.contains(&code(customer).as_str())
                && c_acctbal[customer] > average
                && !has_orders
            {
                let group = groups.entry(code(customer)).or_default();
                group.0 += 1;
                group.1 += c_acctbal[customer];
            }
        }
        assert!(!groups.is_empty());
        let expected = groups
            .into_iter()
            .map(|(code, (count, total))| {
                vec![Cell::Text(code), Cell::Int(count), Cell::Float(total)]
            })
            .collect::<Vec<_>>();
        assert_answers("q22", &fixture.run(&statement("q22")).unwrap(), &expected);
    }

    // Q21: suppliers who kept orders waiting — a line of a SAUDI ARABIA
    // supplier received after its commit date, in a finished order that
    // another supplier also shipped, where no other supplier's line in
    // that order was late.
    {
        let o_orderstatus = data.texts("orders", "o_orderstatus");
        let status = |orderkey: i64| {
            o_orderstatus[o_orderkey.iter().position(|key| *key == orderkey).unwrap()].as_str()
        };
        let mut waits: BTreeMap<String, i64> = BTreeMap::new();
        for line in 0..l_orderkey.len() {
            let supplier = (l_suppkey[line] - 1) as usize;
            if n_name[s_nationkey[supplier] as usize] != "SAUDI ARABIA"
                || l_receiptdate[line] <= l_commitdate[line]
                || status(l_orderkey[line]) != "F"
            {
                continue;
            }
            let others = (0..l_orderkey.len())
                .filter(|other| {
                    l_orderkey[*other] == l_orderkey[line] && l_suppkey[*other] != l_suppkey[line]
                })
                .collect::<Vec<_>>();
            let another_supplier = !others.is_empty();
            let another_late = others
                .iter()
                .any(|other| l_receiptdate[*other] > l_commitdate[*other]);
            if another_supplier && !another_late {
                *waits.entry(s_name[supplier].clone()).or_default() += 1;
            }
        }
        let mut rows = waits.into_iter().collect::<Vec<_>>();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert!(!rows.is_empty());
        let expected = rows
            .into_iter()
            .take(100)
            .map(|(name, count)| vec![Cell::Text(name), Cell::Int(count)])
            .collect::<Vec<_>>();
        assert_answers("q21", &fixture.run(&statement("q21")).unwrap(), &expected);
    }
}

/// Q21's shape: the NOT EXISTS is an anti join over the EXISTS's semi
/// join, each keyed on `l_orderkey` with the supplier inequality as its
/// residual (the lateness test of `l3` references only the subquery and
/// stays its own filter), over the four-way hash join; distributed, both
/// residuals ride in the broadcast join specs of the probe stage.
#[test]
fn q21_is_an_anti_join_over_a_semi_join_each_with_a_residual() {
    let fixture = Fixture::new("q21-shape");
    let statement = statements()
        .into_iter()
        .find(|(id, _)| id == "q21")
        .map(|(_, sql)| sql)
        .unwrap();
    let plan = fixture.optimized(&statement).unwrap();
    fn semi_joins(plan: &LogicalPlan, into: &mut Vec<(bool, String, String, Option<String>)>) {
        match plan {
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
                into.push((
                    matches!(plan, LogicalPlan::AntiJoin { .. }),
                    format!("{left_key:?}"),
                    format!("{right_key:?}"),
                    residual.as_ref().map(|residual| format!("{residual:?}")),
                ));
                semi_joins(left, into);
                semi_joins(right, into);
            }
            LogicalPlan::Join { left, right, .. } => {
                semi_joins(left, into);
                semi_joins(right, into);
            }
            LogicalPlan::Filter { input, .. }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Aggregate { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. }
            | LogicalPlan::Distinct { input }
            | LogicalPlan::Window { input, .. } => semi_joins(input, into),
            _ => {}
        }
    }
    let mut joins = Vec::new();
    semi_joins(&plan, &mut joins);
    let [anti, semi] = joins.as_slice() else {
        panic!("an anti join over a semi join: {joins:?}");
    };
    assert!(anti.0 && !semi.0);
    for (_, left_key, _, residual) in [anti, semi] {
        assert_eq!(left_key, "Column(\"l1.l_orderkey\")");
        let residual = residual.as_deref().expect("a residual");
        assert!(residual.contains("Column(\"l1.l_suppkey\")"), "{residual}");
        assert!(residual.contains("op: Ne"), "{residual}");
    }
    assert_eq!(anti.2, "Column(\"l3.l_orderkey\")");
    assert_eq!(semi.2, "Column(\"l2.l_orderkey\")");
    let fragments =
        crate::planner::build_executable_fragments("q21", &plan, &fixture.manager, 2).unwrap();
    let residuals = fragments
        .values()
        .flat_map(|fragment| fragment.nodes.iter())
        .filter_map(|node| match &node.operator {
            kaveon_core::FragmentOperator::HashJoin(spec)
                if matches!(
                    spec.join_type,
                    kaveon_core::JoinType::Semi | kaveon_core::JoinType::Anti
                ) =>
            {
                assert!(!spec.broadcast);
                Some(
                    spec.residual
                        .clone()
                        .expect("the spec carries the residual"),
                )
            }
            _ => None,
        })
        .count();
    assert_eq!(residuals, 2);
}

/// `orders ⋈ lineitem` on the gate data — Q3, Q4, Q9 and Q21's shape:
/// the join whose build fell over on Trino at SF100 — under a budget
/// that refuses the build, with a spill attached: the join spills (the
/// counters say so), on the node-local path and through the fragments,
/// and answers what the ample budget answers.
#[test]
fn orders_lineitem_spills_under_a_refusing_budget_and_matches() {
    // Six thousand orders, some twenty-four thousand lineitems: a build
    // of the lineitems needs more than half of a 4 MiB budget on every
    // statement below, and an eighth of it fits.
    let fixture = Fixture::scaled("join-spill", 6_000);
    // The lineitem build carries its wide columns (a filter over both
    // sides keeps them on the join), and nothing over the join holds a
    // budget of its own, so the budget is the join's. Rows are compared
    // sorted: the partitions come out in the key hash's order.
    let statements = [
        // Inner, Q3/Q9's shape.
        "SELECT o_orderkey, l_linenumber, l_quantity FROM orders JOIN lineitem ON l_orderkey = o_orderkey WHERE l_comment <> o_clerk AND l_shipinstruct <> o_orderstatus",
        // Left: the orders of one line have no second, and stay.
        "SELECT o_orderkey, l_linenumber FROM orders LEFT JOIN lineitem ON l_orderkey = o_orderkey AND l_linenumber > 1 WHERE l_comment IS NULL OR l_comment <> o_clerk",
        // Semi and anti with a residual, Q21's shape.
        "SELECT o_orderkey, o_orderpriority FROM orders WHERE EXISTS (SELECT * FROM lineitem WHERE l_orderkey = o_orderkey AND l_commitdate < l_receiptdate AND l_comment <> o_clerk)",
        "SELECT o_orderkey FROM orders WHERE NOT EXISTS (SELECT * FROM lineitem WHERE l_orderkey = o_orderkey AND l_receiptdate > l_commitdate AND l_comment <> o_clerk)",
    ];
    let spill_root = fixture.directory.join("spill");
    let run = |statement: &str, budgets: Option<(u64, u64)>| -> (Vec<String>, Vec<String>, u64) {
        let plan = fixture.optimized(statement).unwrap();
        let pool_for = |budget: u64| {
            let pool = QueryMemoryPool::new("tpch-join-spill", budget).unwrap();
            if budgets.is_some() {
                // One thread per operator: the parallel operators' queues
                // are sized for a budget the tiny data does not need.
                kaveon_exec::local_parallel::set_query_parallelism(&pool, 1).unwrap();
                kaveon_exec::partitioned::register_spill(
                    &pool,
                    kaveon_exec::spill::SpillManager::new(&spill_root, 64 << 20).unwrap(),
                    8,
                )
                .unwrap();
            }
            pool
        };
        let (local_budget, distributed_budget) = budgets.unwrap_or((256 << 20, 256 << 20));
        let pool = pool_for(local_budget);
        let mut planned =
            crate::planner::plan_query_with_memory(&plan, &fixture.manager, &pool).unwrap();
        let mut local = rows(planned.operator.as_mut()).unwrap();
        local.sort();
        drop(planned);
        assert_eq!(pool.snapshot().current_bytes, 0, "leaked reservations");
        let mut partitions = kaveon_exec::partitioned::join_spill_metrics(&pool)
            .unwrap()
            .snapshot()
            .partitions;
        let pool = pool_for(distributed_budget);
        let mut distributed = batch_rows(
            &crate::differential_tests::execute_distributed(
                "tpch-join-spill",
                &plan,
                &fixture.manager,
                2,
                &pool,
            )
            .unwrap_or_else(|error| panic!("{statement}: {error}")),
        )
        .unwrap();
        distributed.sort();
        assert_eq!(pool.snapshot().current_bytes, 0, "leaked reservations");
        partitions += kaveon_exec::partitioned::join_spill_metrics(&pool)
            .unwrap()
            .snapshot()
            .partitions;
        (local, distributed, partitions)
    };
    for statement in statements {
        let (local, distributed, partitions) = run(statement, None);
        assert_eq!(partitions, 0);
        assert_eq!(local, distributed, "{statement}");
        assert!(local.len() > 1, "{statement}");
        // The lineitem build needs more than half of these budgets.
        let (spilled_local, spilled_distributed, partitions) =
            run(statement, Some((4 << 20, 4 << 20)));
        assert!(partitions > 0, "{statement}: the build was not spilled");
        assert_eq!(spilled_local, local, "{statement}: spilled local");
        assert_eq!(
            spilled_distributed, local,
            "{statement}: spilled distributed"
        );
    }
}

/// The time one statement may take to plan and execute; a statement over
/// budget is recorded as such rather than hanging the gate.
const STATEMENT_BUDGET: Duration = Duration::from_secs(30);

fn cover(fixture: &Arc<Fixture>, id: &str, statement: &str) -> Coverage {
    let mut coverage = Coverage {
        id: id.to_owned(),
        ..Default::default()
    };
    let mut plan = match kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(statement) {
        Ok(plan) => plan,
        Err(error) => {
            coverage.parsed = Some(error.to_string());
            coverage.distributed = Some("not parsed".to_owned());
            return coverage;
        }
    };
    crate::planner::qualify_tables(&mut plan, "tpch", "tiny");
    let plan = match kaveon_optim::binder::bind(plan, &fixture.manager) {
        Ok(plan) => plan,
        Err(error) => {
            coverage.planned = Some(format!("bind: {error}"));
            coverage.distributed = Some("not bound".to_owned());
            return coverage;
        }
    };
    let plan = kaveon_optim::rules::push_filter_down(plan);
    let plan = kaveon_optim::rules::push_projection_down(plan);

    coverage.distributed = crate::planner::build_stage_graph(id, &plan, 2)
        .and_then(|_| crate::planner::build_executable_fragments(id, &plan, &fixture.manager, 2))
        .err()
        .map(|error| format!("plan: {error}"));
    let planned_distributed = coverage.distributed.is_none();

    // Planning and execution run on their own thread so a statement whose
    // plan is a runaway product is recorded as over budget, not hung. The
    // fragments run after the node-local plan, as two in-process workers.
    let (sender, receiver) = mpsc::channel();
    let fixture = Arc::clone(fixture);
    let query = id.to_owned();
    std::thread::spawn(move || {
        let pool = QueryMemoryPool::new("tpch", 256 * 1024 * 1024).unwrap();
        let outcome = crate::planner::plan_query_with_memory(&plan, &fixture.manager, &pool)
            .map_err(|error| (true, error.to_string()))
            .and_then(|mut planned| {
                let rows =
                    rows(planned.operator.as_mut()).map_err(|error| (false, error.to_string()));
                drop(planned);
                assert_eq!(
                    pool.snapshot().current_bytes,
                    0,
                    "{query} leaked reservations"
                );
                rows
            });
        let distributed = planned_distributed.then(|| {
            let pool = QueryMemoryPool::new("tpch-distributed", 256 * 1024 * 1024).unwrap();
            let rows = crate::differential_tests::execute_distributed(
                &query,
                &plan,
                &fixture.manager,
                2,
                &pool,
            )
            .and_then(|batches| batch_rows(&batches))
            .map_err(|error| error.to_string());
            assert_eq!(
                pool.snapshot().current_bytes,
                0,
                "{query} leaked distributed reservations"
            );
            rows
        });
        let _ = sender.send((outcome, distributed));
    });
    match receiver.recv_timeout(STATEMENT_BUDGET) {
        Ok((Ok(rows), distributed)) => {
            coverage.row_count = rows.len();
            coverage.first_row = rows.first().cloned().unwrap_or_default();
            match distributed {
                Some(Ok(distributed)) if distributed.len() != rows.len() => {
                    coverage.distributed = Some(format!(
                        "execute: {} rows, the node-local plan returned {}",
                        distributed.len(),
                        rows.len()
                    ));
                }
                Some(Ok(_)) | None => {}
                Some(Err(error)) => coverage.distributed = Some(format!("execute: {error}")),
            }
        }
        Ok((Err((planning, error)), _)) => {
            if planning {
                coverage.planned = Some(error);
            } else {
                coverage.executed = Some(error);
            }
        }
        Err(_) => {
            coverage.executed = Some(format!(
                "exceeded the {} s budget",
                STATEMENT_BUDGET.as_secs()
            ));
        }
    }
    coverage
}

#[test]
fn the_tpch_statements_cover_what_the_record_says() {
    let fixture = Arc::new(Fixture::new("coverage"));
    let mut table = Vec::new();
    let mut problems = Vec::new();
    println!(
        "| query | parsed | planned | executed | rows | distributed | detail |\n|---|---|---|---|---|---|---|"
    );
    for (id, statement) in statements() {
        let coverage = cover(&fixture, &id, &statement);
        let mark = |error: &Option<String>| if error.is_none() { "yes" } else { "no" };
        let detail = coverage
            .failure()
            .or_else(|| {
                coverage
                    .distributed
                    .as_ref()
                    .map(|error| format!("distributed: {error}"))
            })
            .unwrap_or_else(|| coverage.first_row.clone());
        println!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            coverage.id,
            mark(&coverage.parsed),
            mark(&coverage.planned),
            mark(&coverage.executed),
            coverage.row_count,
            mark(&coverage.distributed),
            detail
        );
        let expected_unsupported = KNOWN_UNSUPPORTED.iter().any(|(query, _)| *query == id);
        match (coverage.local_ok(), expected_unsupported) {
            (true, true) => problems.push(format!(
                "{id} now runs ({} rows): remove it from KNOWN_UNSUPPORTED",
                coverage.row_count
            )),
            (false, false) => problems.push(format!(
                "{id} stopped working: {}",
                coverage.failure().unwrap_or_default()
            )),
            // The data is shaped so that every statement finds rows; an
            // empty answer is a wrong answer here.
            (true, false) if coverage.row_count == 0 => {
                problems.push(format!("{id} returned no rows"));
            }
            _ => {}
        }
        let expected_no_distributed = KNOWN_NO_DISTRIBUTED_PLAN
            .iter()
            .any(|(query, _)| *query == id);
        match (coverage.distributed.is_none(), expected_no_distributed) {
            (true, true) => problems.push(format!(
                "{id} now plans and executes distributed: remove it from KNOWN_NO_DISTRIBUTED_PLAN"
            )),
            (false, false) if coverage.local_ok() => problems.push(format!(
                "{id} stopped planning or executing distributed: {}",
                coverage.distributed.clone().unwrap_or_default()
            )),
            _ => {}
        }
        table.push(coverage);
    }
    let running = table.iter().filter(|coverage| coverage.local_ok()).count();
    let distributed = table
        .iter()
        .filter(|coverage| coverage.local_ok() && coverage.distributed.is_none())
        .count();
    println!(
        "\n{running} of 22 run locally; {distributed} of those plan and execute as fragments on two in-process workers"
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
