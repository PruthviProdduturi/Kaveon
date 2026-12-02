"""Validation helpers for immutable Engine artifact identifiers in reports."""

from __future__ import annotations

import argparse
import re


_IMAGE_ID = re.compile(r"sha256:[0-9a-f]{64}")


def image_id(value: str) -> str:
    """Accept only a full Docker image content ID, never a mutable tag."""
    if not _IMAGE_ID.fullmatch(value.strip()):
        raise argparse.ArgumentTypeError(
            "Use the full immutable Docker image ID (sha256 followed by 64 lowercase hex digits)."
        )
    return value.strip()
