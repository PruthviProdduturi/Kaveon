use arrow::array::TimestampMicrosecondArray;
use kaveon_core::BatchSource;
use kaveon_storage::DeltaTableReader;

/// Run with cargo test -p kaveon-storage --test independent_ntz_probe -- --ignored
#[test]
#[ignore = "requires Python with deltalake and pyarrow"]
fn independent_delta_rs_table() {
    let root = std::env::temp_dir().join(format!(
        "kv-ntz-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let status = std::process::Command::new("python")
        .arg("-c")
        .arg(
            r#"
import sys
from pathlib import Path
import deltalake as dl
import pyarrow as pa
table = pa.table({"recorded": pa.array([-1, None, 1234567], type=pa.timestamp("us"))})
for name in ("commits", "checkpoint"):
    path = Path(sys.argv[1]) / name
    dl.write_deltalake(path, table)
    dl.write_deltalake(path, table, mode="append")
    if name == "checkpoint":
        dl.DeltaTable(path).create_checkpoint()
        for commit in (path / "_delta_log").glob("[0-9]*.json"):
            commit.unlink()
"#,
        )
        .arg(&root)
        .status()
        .unwrap();
    assert!(status.success());
    for name in ["commits", "checkpoint"] {
        let reader = DeltaTableReader::new(root.join(name));
        assert_eq!(reader.snapshot().unwrap().version, 1);
        let mut scan = reader.read().unwrap();
        let mut values = vec![];
        while let Some(batch) = scan.next_batch().unwrap() {
            let column = batch
                .column(0)
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .unwrap();
            assert!(column.timezone().is_none());
            values.extend(column.iter());
        }
        values.sort();
        assert_eq!(
            values,
            vec![None, None, Some(-1), Some(-1), Some(1234567), Some(1234567)]
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}
