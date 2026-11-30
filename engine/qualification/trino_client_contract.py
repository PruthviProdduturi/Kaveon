"""Compare the frozen read-only SQL corpus through the stock Trino Python client."""
import argparse
import base64
from contextlib import closing
from datetime import date, datetime, time, timedelta, timezone
from decimal import Decimal
import hashlib
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import uuid
from urllib.parse import urlsplit

import requests
import trino
from trino.auth import JWTAuthentication
from trino.dbapi import connect
from trino.exceptions import (
    HttpError,
    TrinoAuthError,
    TrinoConnectionError,
    TrinoDataError,
    TrinoQueryError,
)

try:
    from .artifact_identity import image_id
except ImportError:
    from artifact_identity import image_id


FIXTURE = Path(__file__).parent / "fixtures" / "trino-client-contract.json"


def endpoint(value):
    url = urlsplit(value)
    if url.scheme not in {"http", "https"} or not url.hostname or url.path not in {"", "/"}:
        raise argparse.ArgumentTypeError("Use the HTTP(S) origin of a local coordinator.")
    if url.username or url.password or url.query or url.fragment:
        raise argparse.ArgumentTypeError("The origin must contain only a host and optional port.")
    host = url.hostname.lower()
    if host != "localhost":
        try:
            if not ipaddress.ip_address(host).is_loopback:
                raise argparse.ArgumentTypeError("Only loopback endpoints are allowed; remote hosts are rejected.")
        except ValueError as error:
            raise argparse.ArgumentTypeError("Only localhost or a loopback IP address is allowed.") from error
    return url


def address(origin):
    port = origin.port or (443 if origin.scheme == "https" else 80)
    return origin.scheme, origin.hostname, port


def verify_reference_version(origin, expected_version="483"):
    """Fail closed unless the loopback reference matches the requested Trino version."""
    response = requests.get(origin.geturl().rstrip("/") + "/v1/info", timeout=10)
    response.raise_for_status()
    reference = str(response.json()["nodeVersion"]["version"])
    if reference != expected_version:
        raise ValueError(f"Expected reference version {expected_version}, found {reference}.")
    return reference


def hash_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def git_value(*args):
    """Return a local harness revision fact without making Git a runtime dependency."""
    try:
        return subprocess.run(
            ["git", *args], cwd=Path(__file__).resolve().parents[2],
            check=True, capture_output=True, text=True,
        ).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def verify_kaveon_ready(origin):
    """Record the live local endpoint identity and fail if it is not ready."""
    base = origin.geturl().rstrip("/")
    health_response = requests.get(base + "/health", timeout=10)
    health_response.raise_for_status()
    ready_response = requests.get(base + "/ready", timeout=10)
    ready_response.raise_for_status()
    health = health_response.json()
    ready = ready_response.json()
    if health.get("status") != "ok" or ready.get("ready") is not True:
        raise ValueError(f"Kaveon endpoint is not ready: health={health}, ready={ready}")
    return {"health": health, "ready": ready}


def run(origin, sql, *, kaveon, token=None):
    scheme, host, port = address(origin)
    options = dict(
        host=host, port=port, http_scheme=scheme, user="qualification",
        source="trino-client-contract", request_timeout=30,
        session_properties={"result_cache": "false"} if kaveon else {},
    )
    if kaveon and token:
        options["auth"] = JWTAuthentication(token)
    connection = connect(**options)
    with closing(connection) as conn:
        with closing(conn.cursor()) as cursor:
            try:
                cursor.execute(sql)
                rows = cursor.fetchall()
            except TrinoQueryError as exc:
                error = {"name": exc.error_name, "code": exc.error_code, "type": exc.error_type}
                if exc.error_name == "DIVISION_BY_ZERO":
                    # Engines phrase this consistently classified failure
                    # differently (e.g. "Division by zero" vs Arrow's
                    # "arrow: Divide by zero error"). Keep the contract
                    # exact while normalizing only that known wording.
                    error["message_normalized"] = normalize_error_message(exc.message)
                return {"error": error}
            except TrinoDataError as exc:
                # Keep protocol-value decoding failures in the report instead
                # of aborting before the remaining compatibility cases run.
                return {"client_decode_error": {"name": type(exc).__name__, "message": str(exc)}}
            except HttpError as exc:
                # A server-side HTTP failure is a case failure, not a reason to
                # discard observations already collected for the rest of the
                # corpus. Keep only the exception class and HTTP status; the
                # response body may contain SQL, values, or infrastructure data.
                match = re.search(r"\berror\s+(\d{3})\b", str(exc))
                return {"client_error": {
                    "type": type(exc).__name__,
                    "status": int(match.group(1)) if match else None,
                }}
            except (TrinoAuthError, TrinoConnectionError) as exc:
                # Authentication or transport failure after a query starts is
                # not a SQL result/error match. Record a scrubbed case failure
                # so a transient failure does not abort the remaining corpus.
                return {"client_error": {
                    "type": type(exc).__name__,
                    "status": None,
                }}
            # DB-API description omits the protocol's structured type arguments.
            # Read the same response the pinned client used to decode the rows.
            columns = cursor._query.columns
            return {"rows": rows, "columns": [
                {key: col[key] for key in ("name", "type", "typeSignature")} for col in columns
            ]}


def encode(value):
    if isinstance(value, Decimal):
        return {"decimal": str(value)}
    if isinstance(value, (datetime, date, time)):
        return {"temporal": value.isoformat()}
    if isinstance(value, timedelta):
        return {"interval_microseconds": round(value.total_seconds() * 1_000_000)}
    if type(value).__name__ == "relativedelta":
        return {"interval_years": value.years, "interval_months": value.months}
    if isinstance(value, uuid.UUID):
        return {"uuid": str(value)}
    if isinstance(value, (bytes, bytearray, memoryview)):
        return {"varbinary_base64": base64.b64encode(bytes(value)).decode("ascii")}
    if isinstance(value, float) and not math.isfinite(value):
        if math.isnan(value):
            label = "NaN"
        else:
            label = "Infinity" if value > 0 else "-Infinity"
        return {"float": label}
    raise TypeError(type(value).__name__)


def json_safe(value):
    """Make protocol result values safe for strict JSON report storage."""
    if (isinstance(value, (Decimal, datetime, date, time, timedelta, bytes, bytearray, memoryview, uuid.UUID))
            or type(value).__name__ == "relativedelta"):
        return encode(value)
    if isinstance(value, float) and not math.isfinite(value):
        return encode(value)
    if isinstance(value, dict):
        return {key: json_safe(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [json_safe(item) for item in value]
    return value


def equivalent(left, right):
    """Compare decoded Trino protocol values, including IEEE NaN values.

    Normal Python equality rejects NaN == NaN, so an otherwise identical
    REAL/DOUBLE row would be reported as a contract mismatch. Keep container
    and scalar Python types strict so bool/int and list/tuple cannot compare
    equal accidentally.
    """
    if type(left) is not type(right):
        return False
    if isinstance(left, float):
        if math.isnan(left):
            return math.isnan(right)
        return left == right
    if isinstance(left, dict):
        if len(left) != len(right):
            return False
        unmatched = list(right.items())
        for key, value in left.items():
            index = next((i for i, (candidate, _) in enumerate(unmatched)
                          if type(candidate) is type(key) and candidate == key), None)
            if index is None:
                return False
            _, other_value = unmatched.pop(index)
            if not equivalent(value, other_value):
                return False
        return True
    if isinstance(left, (list, tuple)):
        return len(left) == len(right) and all(equivalent(a, b) for a, b in zip(left, right))
    return left == right


def normalize_error_message(message):
    """Normalize known division-by-zero wording without hiding other detail."""
    normalized = " ".join(str(message).strip().casefold().split())
    normalized = re.sub(r"^arrow:\s*", "", normalized)
    normalized = re.sub(r"\s+error[.!]?$", "", normalized)
    normalized = re.sub(r"[.!]+$", "", normalized)
    if normalized in {"divide by zero", "division by zero"}:
        return "division by zero"
    return normalized


def expected_error_matches(actual, expected):
    """Require every declared expected error field; permit extra diagnostics."""
    if not isinstance(actual, dict) or not isinstance(expected, dict):
        return False
    return all(key in actual and equivalent(actual[key], value) for key, value in expected.items())


def results_match(left, right):
    """Require exact errors, schema semantics, and decoded row values.

    Trino has changed the display casing of interval type names between
    releases. SQL type names are case-insensitive, so compare that display
    label case-insensitively while keeping column names, complete type
    signatures (including arguments), and values strict.
    """
    if "client_error" in left or "client_error" in right:
        return False
    if not equivalent(left.get("error"), right.get("error")):
        return False
    if "error" in left or "error" in right:
        return "error" in left and "error" in right
    return (columns_equivalent(left.get("columns"), right.get("columns"))
            and equivalent(left.get("rows"), right.get("rows"))
            and "client_decode_error" not in left
            and "client_decode_error" not in right)


def columns_equivalent(left, right):
    if not isinstance(left, list) or not isinstance(right, list) or len(left) != len(right):
        return False
    for first, second in zip(left, right):
        if not isinstance(first, dict) or not isinstance(second, dict):
            return False
        if first.keys() != second.keys():
            return False
        if first.get("name") != second.get("name"):
            return False
        first_type = first.get("type")
        second_type = second.get("type")
        if not isinstance(first_type, str) or not isinstance(second_type, str):
            return False
        if first_type.casefold() != second_type.casefold():
            return False
        first_signature = {key: value for key, value in first.items() if key != "type"}
        second_signature = {key: value for key, value in second.items() if key != "type"}
        if not equivalent(first_signature, second_signature):
            return False
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, type=endpoint)
    parser.add_argument("--trino", required=True, type=endpoint)
    parser.add_argument(
        "--expected-reference-version", "--reference-version",
        dest="expected_reference_version", default="483",
        help="Require this Trino reference version (default: 483).",
    )
    parser.add_argument("--kaveon-token-env", default="KAVEON_TRINO_CLIENT_TOKEN",
                        help="Environment variable holding an optional Kaveon bearer token.")
    artifact = parser.add_mutually_exclusive_group()
    artifact.add_argument("--kaveon-binary", type=Path,
                        help="Path to the exact local Kaveon server binary serving --kaveon; its SHA-256 is recorded.")
    artifact.add_argument("--kaveon-image-id", type=image_id,
                        help="Full immutable Docker image ID serving --kaveon, as returned by docker image inspect.")
    parser.add_argument("--output", type=Path, help="Write the observations to this local file.")
    args = parser.parse_args()
    if address(args.kaveon) == address(args.trino):
        parser.error("Two distinct coordinators are required.")
    try:
        reference = verify_reference_version(args.trino, args.expected_reference_version)
        kaveon_ready = verify_kaveon_ready(args.kaveon)
    except (requests.RequestException, KeyError, ValueError) as error:
        parser.error(str(error))
    binary_sha256 = None
    binary_name = None
    if args.kaveon_binary:
        if not args.kaveon_binary.is_file():
            parser.error(f"Kaveon binary does not exist: {args.kaveon_binary}")
        binary_sha256 = hash_file(args.kaveon_binary)
        binary_name = args.kaveon_binary.name
    cases = json.loads(FIXTURE.read_text(encoding="utf-8"))
    kaveon_token = os.environ.get(args.kaveon_token_env)
    fixture_bytes = FIXTURE.read_bytes()
    report = {
        "scope": "Local Trino DB-API client result contract; exact decoded rows and complete column signatures. Not a broad SQL-parity or performance claim.",
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "kaveon_origin": args.kaveon.geturl().rstrip("/"),
        "kaveon_health_readiness": kaveon_ready,
        "kaveon_binary_name": binary_name,
        "kaveon_binary_sha256": binary_sha256,
        "kaveon_image_id": args.kaveon_image_id,
        "harness_git_revision": git_value("rev-parse", "HEAD"),
        "harness_worktree_dirty": None,
        "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
        "python_version": sys.version.split()[0],
        "reference_version": reference,
        "client_version": trino.__version__,
        "cases": {},
    }
    for case in cases:
        ref = run(args.trino, case["sql"], kaveon=False)
        actual = run(args.kaveon, case["sql"], kaveon=True, token=kaveon_token)
        expected_error = case.get("expected_error")
        valid = (expected_error_matches(ref.get("error"), expected_error)
                 if expected_error is not None else "error" not in ref)
        exact = valid and results_match(actual, ref)
        report["cases"][case["name"]] = {"sql": case["sql"], "reference": ref, "kaveon": actual, "exact": exact}
        print(f"{'PASS' if exact else 'FAIL'}  {case['name']}")
    dirty_status = git_value("status", "--porcelain")
    report["harness_worktree_dirty"] = None if dirty_status is None else bool(dirty_status)
    passed = sum(row["exact"] for row in report["cases"].values())
    report["summary"] = {"passed": passed, "total": len(cases), "failed": len(cases) - passed}
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(json_safe(report), indent=2, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")
    print(f"{passed}/{len(cases)} exact against Trino {reference}")
    return 0 if passed == len(cases) else 1


if __name__ == "__main__":
    raise SystemExit(main())
