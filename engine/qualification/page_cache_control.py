"""Evict and measure residency for one isolated Linux Docker data volume.

This helper runs in a short-lived Linux container with only the qualification
volume mounted read-only. It never writes the VM-wide drop_caches control.
"""
from __future__ import annotations

import ctypes
import json
import mmap
import os
from pathlib import Path
import sys


def resident_pages(path: Path, page_size: int) -> int:
    size = path.stat().st_size
    if not size:
        return 0
    mincore = ctypes.CDLL(None, use_errno=True).mincore
    mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_ubyte)]
    mincore.restype = ctypes.c_int
    page_count = (size + page_size - 1) // page_size
    vector = (ctypes.c_ubyte * page_count)()
    with path.open("rb") as file:
        with mmap.mmap(file.fileno(), size, access=mmap.ACCESS_COPY) as mapping:
            address = ctypes.addressof(ctypes.c_char.from_buffer(mapping))
            if mincore(address, size, vector) != 0:
                code = ctypes.get_errno()
                raise OSError(code, os.strerror(code), str(path))
            return sum(1 for value in vector if value & 1)


def inspect(root: Path, *, evict: bool) -> dict[str, object]:
    root = root.resolve(strict=True)
    files = sorted(path for path in root.rglob("*") if path.is_file())
    if not files:
        raise RuntimeError(f"No data files found under {root}")
    page_size = os.sysconf("SC_PAGE_SIZE")
    before_pages = sum(resident_pages(path, page_size) for path in files)
    total_bytes = sum(path.stat().st_size for path in files)
    cacheable_bytes = sum(((path.stat().st_size + page_size - 1) // page_size) * page_size for path in files)
    if evict:
        for path in files:
            with path.open("rb") as file:
                os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    after_pages = sum(resident_pages(path, page_size) for path in files)
    return {
        "root": str(root),
        "files": len(files),
        "bytes": total_bytes,
        "cacheable_bytes": cacheable_bytes,
        "page_size_bytes": page_size,
        "resident_before_bytes": before_pages * page_size,
        "resident_after_bytes": after_pages * page_size,
        "resident_before_fraction": before_pages * page_size / cacheable_bytes if cacheable_bytes else 0.0,
        "resident_after_fraction": after_pages * page_size / cacheable_bytes if cacheable_bytes else 0.0,
        "eviction_requested": evict,
    }


def main() -> int:
    if len(sys.argv) != 3 or sys.argv[1] not in {"inspect", "evict"}:
        raise SystemExit("usage: page_cache_control.py (inspect|evict) ROOT")
    result = inspect(Path(sys.argv[2]), evict=sys.argv[1] == "evict")
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
