"""Estimate Parquet column-chunk range coalescing from a local Delta snapshot.

This is a read-only metadata diagnostic. It does not issue Engine queries or
observe actual file reads. Its ranges are the extents of selected Parquet
column chunks, so projected coalescing is an upper-level layout estimate, not
a prediction of runtime or actual bytes fetched by a Parquet reader.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import sys
from typing import Any, Iterable


DEFAULT_THRESHOLDS = (0, 4 * 1024, 16 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024, 4 * 1024 * 1024)


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def delta_snapshot(root: Path, version: int | None = None) -> dict[str, Any]:
    """Replay Delta add/remove actions and validate active Parquet files."""
    import pyarrow.parquet as pq

    root = root.resolve(strict=True)
    if not root.is_dir():
        raise ValueError(f"Delta table path is not a directory: {root}")
    versioned: list[tuple[int, Path]] = []
    for path in (root / "_delta_log").glob("*.json"):
        match = re.fullmatch(r"(\d{20})\.json", path.name)
        if match:
            versioned.append((int(match.group(1)), path))
    versioned.sort()
    if not versioned:
        raise ValueError(f"No Delta JSON commit logs under {root}")
    latest = versioned[-1][0]
    chosen = latest if version is None else version
    if chosen < 0 or chosen > latest:
        raise ValueError(f"Requested Delta version {chosen} is outside 0..{latest}")
    available_versions = {item_version for item_version, _ in versioned if item_version <= chosen}
    if available_versions != set(range(chosen + 1)):
        raise ValueError(
            "Delta JSON commit logs are not contiguous from version 0; "
            "checkpoint-based replay is not supported by this diagnostic"
        )

    active: dict[str, dict[str, Any]] = {}
    logs: list[dict[str, Any]] = []
    for log_version, log in versioned:
        if log_version > chosen:
            break
        raw = log.read_bytes()
        logs.append({"version": log_version, "name": log.name, "sha256": _sha256(raw)})
        for line_no, line in enumerate(raw.splitlines(), 1):
            if not line:
                continue
            try:
                action = json.loads(line)
            except json.JSONDecodeError as error:
                raise ValueError(f"Invalid Delta action in {log.name}:{line_no}") from error
            if "add" in action:
                item = action["add"]
                relative = PurePosixPath(item["path"])
                if relative.is_absolute() or ".." in relative.parts or not relative.parts:
                    raise ValueError(f"Unsafe Delta data path: {item.get('path')!r}")
                active[relative.as_posix()] = item
            if "remove" in action:
                active.pop(action["remove"].get("path", ""), None)
    if not active:
        raise ValueError(f"Delta version {chosen} has no active data files")

    files: list[dict[str, Any]] = []
    total_rows = total_bytes = 0
    for relative, action in sorted(active.items()):
        file_path = root.joinpath(*PurePosixPath(relative).parts).resolve(strict=True)
        if not file_path.is_relative_to(root) or not file_path.is_file():
            raise ValueError(f"Delta active file escapes table root or is not a file: {relative}")
        metadata = pq.read_metadata(file_path)
        size = file_path.stat().st_size
        stats = json.loads(action.get("stats") or "{}")
        log_rows = stats.get("numRecords")
        if log_rows is not None and int(log_rows) != metadata.num_rows:
            raise ValueError(f"Delta log/footer row mismatch for {relative}")
        if action.get("size") is not None and int(action["size"]) != size:
            raise ValueError(f"Delta log/footer size mismatch for {relative}")
        files.append({"path": relative, "size_bytes": size, "rows": metadata.num_rows})
        total_rows += metadata.num_rows
        total_bytes += size
    manifest = {"version": chosen, "files": files}
    encoded_logs = json.dumps(logs, sort_keys=True, separators=(",", ":")).encode()
    encoded_manifest = json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()
    return {
        "root": str(root), "version": chosen, "latest_version": latest,
        "log_manifest_sha256": _sha256(encoded_logs),
        "active_file_manifest_sha256": _sha256(encoded_manifest),
        "active_file_count": len(files), "active_rows_from_footers": total_rows,
        "active_bytes": total_bytes, "files": files,
    }


def selected_column_chunk_ranges(path: Path, relative_path: str, columns: set[str]) -> list[tuple[int, int, str]]:
    """Return [start,end) extents from Parquet column-chunk footer metadata."""
    import pyarrow.parquet as pq

    metadata = pq.read_metadata(path)
    present = set(metadata.schema.names)
    missing = columns - present
    if missing:
        raise ValueError(f"{relative_path}: selected columns missing from Parquet schema: {', '.join(sorted(missing))}")
    ranges: list[tuple[int, int, str]] = []
    for row_group_index in range(metadata.num_row_groups):
        row_group = metadata.row_group(row_group_index)
        for column_index in range(row_group.num_columns):
            chunk = row_group.column(column_index)
            name = chunk.path_in_schema
            if name not in columns:
                continue
            offsets = [chunk.data_page_offset]
            dictionary_offset = chunk.dictionary_page_offset
            if dictionary_offset is not None:
                offsets.append(dictionary_offset)
            start = min(int(offset) for offset in offsets if offset is not None)
            size = int(chunk.total_compressed_size)
            if start < 0 or size < 0 or start + size > path.stat().st_size:
                raise ValueError(f"{relative_path}: invalid column-chunk extent for {name}")
            ranges.append((start, start + size, f"rg{row_group_index}:{name}"))
    return ranges


def _normalize_ranges(ranges: Iterable[tuple[int, int, str]]) -> list[tuple[int, int, str]]:
    ordered = sorted(ranges, key=lambda item: (item[0], item[1]))
    normalized: list[tuple[int, int, str]] = []
    for start, end, label in ordered:
        if start < 0 or end < start:
            raise ValueError(f"Invalid byte range: [{start}, {end})")
        if end == start:
            continue
        if normalized and start < normalized[-1][1]:
            # Metadata chunks should not overlap. Fail instead of double-counting.
            raise ValueError(f"Overlapping column-chunk ranges near {label}")
        normalized.append((start, end, label))
    return normalized


def project_coalescing(ranges: Iterable[tuple[int, int, str]], threshold_bytes: int) -> dict[str, int | float]:
    """Project gap reads if consecutive logical extents within threshold merge."""
    if threshold_bytes < 0:
        raise ValueError("coalescing threshold cannot be negative")
    ordered = _normalize_ranges(ranges)
    selected_bytes = sum(end - start for start, end, _ in ordered)
    merged_count = 0
    projected_bytes = 0
    if ordered:
        merged_count = 1
        group_start, group_end, _ = ordered[0]
        for start, end, _ in ordered[1:]:
            gap = start - group_end
            if gap <= threshold_bytes:
                group_end = end
            else:
                projected_bytes += group_end - group_start
                merged_count += 1
                group_start, group_end = start, end
        projected_bytes += group_end - group_start
    extra_bytes = max(0, projected_bytes - selected_bytes)
    total_gap_bytes = max(0, (ordered[-1][1] - ordered[0][0]) - selected_bytes) if ordered else 0
    return {
        "max_gap_bytes_to_merge": threshold_bytes,
        "logical_ranges_after_merge": merged_count,
        "selected_chunk_bytes": selected_bytes,
        "projected_bytes_read": projected_bytes,
        "projected_extra_bytes": extra_bytes,
        "projected_extra_percent_of_selected": (100.0 * extra_bytes / selected_bytes) if selected_bytes else 0.0,
        "all_intervening_gap_bytes": total_gap_bytes,
    }


def analyze_delta_table(root: Path, columns: Iterable[str], thresholds: Iterable[int] = DEFAULT_THRESHOLDS,
                        version: int | None = None) -> dict[str, Any]:
    snapshot = delta_snapshot(root, version)
    selected = set(columns)
    if not selected:
        raise ValueError("Select at least one column")
    per_file: list[dict[str, Any]] = []
    thresholds = sorted(set(int(t) for t in thresholds))
    for file_info in snapshot["files"]:
        path = Path(snapshot["root"]).joinpath(*PurePosixPath(file_info["path"]).parts)
        ranges = selected_column_chunk_ranges(path, file_info["path"], selected)
        normalized = _normalize_ranges(ranges)
        file_bytes = sum(end - start for start, end, _ in normalized)
        gaps = [normalized[i + 1][0] - normalized[i][1] for i in range(len(normalized) - 1)]
        per_file.append({
            "path": file_info["path"], "rows": file_info["rows"],
            "file_bytes": file_info["size_bytes"], "selected_chunk_count": len(normalized),
            "selected_chunk_bytes": file_bytes, "adjacent_gap_count": len(gaps),
            "adjacent_gap_bytes": sum(gaps), "max_adjacent_gap_bytes": max(gaps, default=0),
            "gap_counts_le_threshold": {
                str(limit): sum(gap <= limit for gap in gaps)
                for limit in (4 * 1024, 16 * 1024, 64 * 1024, 256 * 1024, 1024 * 1024)
            },
            "coalescing_projections": [project_coalescing(normalized, t) for t in thresholds],
        })
    gap_count = sum(item["adjacent_gap_count"] for item in per_file)
    gap_bytes = sum(item["adjacent_gap_bytes"] for item in per_file)
    threshold_results = []
    for i, threshold in enumerate(thresholds):
        projections = [item["coalescing_projections"][i] for item in per_file]
        selected_bytes = sum(item["selected_chunk_bytes"] for item in projections)
        projected_bytes = sum(item["projected_bytes_read"] for item in projections)
        extra_bytes = sum(item["projected_extra_bytes"] for item in projections)
        threshold_results.append({
            "max_gap_bytes_to_merge": threshold,
            "logical_ranges_after_merge": sum(item["logical_ranges_after_merge"] for item in projections),
            "selected_chunk_bytes": selected_bytes,
            "projected_bytes_read": projected_bytes,
            "projected_extra_bytes": extra_bytes,
            "projected_extra_percent_of_selected": (100.0 * extra_bytes / selected_bytes) if selected_bytes else 0.0,
            "all_intervening_gap_bytes": sum(item["all_intervening_gap_bytes"] for item in projections),
        })
    max_gap = max((item["max_adjacent_gap_bytes"] for item in per_file), default=0)
    return {
        "schema_version": 1,
        "diagnostic": "Parquet column-chunk extent gap/coalescing projection",
        "observed_runtime_reads": False,
        "limitations": [
            "Uses footer-reported column-chunk extents, not actual page-level reads or Engine read calls.",
            "Requires a contiguous JSON commit log from version 0; Delta checkpoint replay is unsupported.",
            "Does not include file footers, page indexes, filesystem block effects, or remote-store request costs.",
            "Projected extra bytes assume every byte in a merged gap is read; this is not a runtime prediction.",
            "No query behavior or data files are changed.",
        ],
        "snapshot": {key: snapshot[key] for key in (
            "root", "version", "latest_version", "log_manifest_sha256",
            "active_file_manifest_sha256", "active_file_count",
            "active_rows_from_footers", "active_bytes",
        )},
        "selected_columns": sorted(selected),
        "summary": {
            "selected_chunk_count": sum(item["selected_chunk_count"] for item in per_file),
            "selected_chunk_bytes": sum(item["selected_chunk_bytes"] for item in per_file),
            "adjacent_gap_count": gap_count,
            "adjacent_gap_bytes": gap_bytes,
            "max_adjacent_gap_bytes": max_gap,
            "gaps_le_4k": sum(item["gap_counts_le_threshold"][str(4 * 1024)] for item in per_file),
            "gaps_le_16k": sum(item["gap_counts_le_threshold"][str(16 * 1024)] for item in per_file),
            "gaps_le_64k": sum(item["gap_counts_le_threshold"][str(64 * 1024)] for item in per_file),
            "gaps_le_256k": sum(item["gap_counts_le_threshold"][str(256 * 1024)] for item in per_file),
            "gaps_le_1m": sum(item["gap_counts_le_threshold"][str(1024 * 1024)] for item in per_file),
        },
        "coalescing_projections": threshold_results,
        "per_file": per_file,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--delta-table", type=Path, required=True, help="Local Delta table directory")
    parser.add_argument("--columns", nargs="+", required=True, help="Projected query columns, e.g. country actions")
    parser.add_argument("--version", type=int, help="Delta version; defaults to latest")
    parser.add_argument("--thresholds", nargs="+", type=int, default=list(DEFAULT_THRESHOLDS),
                        help="Maximum gap in bytes that a hypothetical reader would bridge")
    parser.add_argument("--output", type=Path, help="Write JSON report; defaults to stdout")
    args = parser.parse_args(argv)
    try:
        report = analyze_delta_table(args.delta_table, args.columns, args.thresholds, args.version)
        encoded = json.dumps(report, indent=2, sort_keys=True) + "\n"
        if args.output:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(encoded, encoding="utf-8", newline="\n")
        else:
            sys.stdout.write(encoded)
        return 0
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.error(str(error))
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
