"""Integrity checks for qualification manifests passed into cloud runners."""
from __future__ import annotations

import hashlib
import hmac
import json
from typing import Any


def manifest_payload_sha256(manifest: dict[str, Any]) -> str:
    """Hash the manifest payload using the generator's stable indented JSON form."""
    if not isinstance(manifest, dict):
        raise ValueError("qualification manifest must be a JSON object")
    payload = dict(manifest)
    payload.pop("manifest_payload_sha256", None)
    encoded = json.dumps(payload, indent=2).encode("utf-8") + b"\n"
    return hashlib.sha256(encoded).hexdigest()


def validate_manifest_payload(manifest: dict[str, Any]) -> str:
    """Fail closed unless the declared digest matches the current manifest."""
    actual = manifest_payload_sha256(manifest)
    declared = manifest.get("manifest_payload_sha256")
    if not isinstance(declared, str) or not hmac.compare_digest(declared, actual):
        raise ValueError("qualification manifest payload SHA-256 does not match its contents")
    return actual
