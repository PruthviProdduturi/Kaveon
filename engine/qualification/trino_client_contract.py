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
from trino.auth import BasicAuthentication, JWTAuthentication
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
    from .trino_result_contract import equivalent, expected_error_matches, normalize_error_message, results_match
except ImportError:
    from artifact_identity import image_id
    from trino_result_contract import equivalent, expected_error_matches, normalize_error_message, results_match


FIXTURE = Path(__file__).parent / "fixtures" / "trino-client-contract.json"


def endpoint(value, *, allow_remote=False):
    url = urlsplit(value)
    if url.scheme not in {"http", "https"} or not url.hostname or url.path not in {"", "/"}:
        raise argparse.ArgumentTypeError("Use an HTTP(S) origin without a path.")
    if url.username or url.password or url.query or url.fragment:
        raise argparse.ArgumentTypeError("The origin must contain only a host and optional port.")
    host = url.hostname.lower()
    loopback = host == "localhost"
    if not loopback:
        try:
            loopback = ipaddress.ip_address(host).is_loopback
        except ValueError:
            loopback = False
    if not loopback and not allow_remote:
        raise argparse.ArgumentTypeError("Only loopback endpoints are allowed unless --allow-remote-endpoints is set.")
    if not loopback and url.scheme != "https":
        raise argparse.ArgumentTypeError("Remote endpoints must use HTTPS with certificate verification.")
    return url


def address(origin):
    port = origin.port or (443 if origin.scheme == "https" else 80)
    return origin.scheme, origin.hostname, port


def read_kaveon_token(path):
    """Read a raw bearer token or the first configured token from security.json."""
    value = Path(path).read_text(encoding="utf-8").strip()
    if not value:
        raise ValueError("Kaveon token file is empty.")
    try:
        document = json.loads(value)
    except json.JSONDecodeError:
        return value
    if not isinstance(document, dict):
        raise ValueError("Kaveon token JSON must be a security object.")
    principals = document.get("principals")
    token = principals[0].get("token") if isinstance(principals, list) and principals and isinstance(principals[0], dict) else None
    if not isinstance(token, str) or not token.strip():
        raise ValueError("Kaveon security JSON has no principal bearer token.")
    return token.strip()


def verify_reference_version(origin, expected_version="483", *, verify=True, auth=None):
    """Fail closed unless the reference matches the requested Trino version."""
    response = requests.get(origin.geturl().rstrip("/") + "/v1/info", timeout=10, verify=verify, auth=auth)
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
        source = Path(__file__).resolve()
        # Packaged qualification runners install this module directly under
        # /qualification rather than preserving the repository's
        # engine/qualification directory hierarchy. In that image there is no
        # repository root to inspect, so provenance is supplied by the outer
        # AKS report instead.
        if len(source.parents) < 3:
            return None
        return subprocess.run(
            ["git", *args], cwd=source.parents[2],
            check=True, capture_output=True, text=True,
        ).stdout.strip()
    except (IndexError, OSError, subprocess.CalledProcessError):
        return None


def verify_kaveon_ready(origin, *, verify=True):
    """Record the live endpoint identity and fail if it is not ready."""
    base = origin.geturl().rstrip("/")
    health_response = requests.get(base + "/health", timeout=10, verify=verify)
    health_response.raise_for_status()
    ready_response = requests.get(base + "/ready", timeout=10, verify=verify)
    ready_response.raise_for_status()
    health = health_response.json()
    ready = ready_response.json()
    if health.get("status") != "ok" or ready.get("ready") is not True:
        raise ValueError(f"Kaveon endpoint is not ready: health={health}, ready={ready}")
    return {"health": health, "ready": ready}


def run(origin, sql, *, kaveon, token=None, trino_user="qualification", trino_password=None,
        kaveon_catalog=None, kaveon_schema=None, verify=True):
    scheme, host, port = address(origin)
    options = dict(
        host=host, port=port, http_scheme=scheme, user=trino_user,
        source="trino-client-contract", request_timeout=30,
        session_properties={"result_cache": "false"} if kaveon else {}, verify=verify,
    )
    if kaveon and token:
        options["auth"] = JWTAuthentication(token)
    if kaveon and kaveon_catalog is not None:
        options["catalog"] = kaveon_catalog
        options["schema"] = kaveon_schema
    elif not kaveon and trino_password:
        options["auth"] = BasicAuthentication(trino_user, trino_password)
    connection = connect(**options)
    with closing(connection) as conn:
        with closing(conn.cursor()) as cursor:
            try:
                cursor.execute(sql)
                rows = cursor.fetchall()
            except TrinoQueryError as exc:
                error = {
                    "name": exc.error_name,
                    "code": exc.error_code,
                    "type": exc.error_type,
                    # Error identity alone is insufficient for the stated
                    # client contract: retain the user-visible diagnostic so
                    # incompatible errors cannot be counted as exact. The
                    # normalizer is deliberately narrow and does not erase
                    # function names, values, or failure context.
                    "message_normalized": normalize_error_message(exc.message),
                }
                return {"error": error}
            except TrinoDataError as exc:
                # Keep protocol-value decoding failures in the report instead
                # of aborting before the remaining compatibility cases run.
                return {"client_decode_error": {"name": type(exc).__name__, "message": str(exc)}}
            except (TypeError, ValueError, OverflowError) as exc:
                # Some stock-client mappers raise built-in exceptions for a
                # malformed nested value instead of TrinoDataError. Preserve
                # the case as a hard mismatch and continue the corpus.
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
                # so transient failures do not abort the remaining corpus.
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
        # Trino MAP keys are not restricted to strings. A normal JSON object
        # would stringify numeric keys (or reject Decimal, UUID, and ROW keys),
        # losing the type information this contract is meant to preserve.
        # Keep the familiar object form for ROW-shaped/string-keyed values and
        # use explicit entries for maps with typed keys.
        if all(type(key) is str for key in value):
            return {key: json_safe(item) for key, item in value.items()}
        return {"map_entries": [[json_safe(key), json_safe(item)] for key, item in value.items()]}
    if isinstance(value, (list, tuple)):
        return [json_safe(item) for item in value]
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, help="Coordinator origin; remote hosts require the explicit HTTPS option below.")
    parser.add_argument("--trino", required=True, help="Coordinator origin; remote hosts require the explicit HTTPS option below.")
    parser.add_argument("--allow-remote-endpoints", action="store_true",
                        help="Allow non-loopback HTTPS endpoints with verified certificates and explicit credentials.")
    parser.add_argument(
        "--expected-reference-version", "--reference-version",
        dest="expected_reference_version", default="483",
        help="Require this Trino reference version (default: 483).",
    )
    parser.add_argument("--kaveon-token-env", default="KAVEON_TRINO_CLIENT_TOKEN",
                        help="Environment variable holding an optional Kaveon bearer token.")
    parser.add_argument("--kaveon-token-file", type=Path,
                        help="Read a bearer token or security.json principals token from a mounted file.")
    parser.add_argument("--kaveon-ca", type=Path, help="Optional CA bundle for the Kaveon HTTPS endpoint.")
    parser.add_argument("--trino-ca", type=Path, help="Optional CA bundle for the Trino HTTPS endpoint.")
    parser.add_argument("--trino-user", default="qualification")
    parser.add_argument("--trino-password-file", type=Path,
                        help="Read Trino Basic-auth password from a mounted file.")
    parser.add_argument("--kaveon-catalog", help="Default Kaveon catalog for the DB-API connection.")
    parser.add_argument("--kaveon-schema", help="Default Kaveon schema for the DB-API connection.")
    artifact = parser.add_mutually_exclusive_group()
    artifact.add_argument("--kaveon-binary", type=Path,
                        help="Path to the exact local Kaveon server binary serving --kaveon; its SHA-256 is recorded.")
    artifact.add_argument("--kaveon-image-id", "--kaveon-image-digest", dest="kaveon_image_id", type=image_id,
                        help="Full immutable image ID or digest serving the Kaveon endpoint.")
    parser.add_argument("--output", type=Path, help="Write the observations to this local file.")
    args = parser.parse_args()
    if bool(args.kaveon_catalog) != bool(args.kaveon_schema):
        parser.error("--kaveon-catalog and --kaveon-schema must be supplied together.")
    try:
        kaveon_origin = endpoint(args.kaveon, allow_remote=args.allow_remote_endpoints)
        trino_origin = endpoint(args.trino, allow_remote=args.allow_remote_endpoints)
    except argparse.ArgumentTypeError as error:
        parser.error(str(error))
    if address(kaveon_origin) == address(trino_origin):
        parser.error("Two distinct coordinators are required.")
    for label, path in (("Kaveon CA", args.kaveon_ca), ("Trino CA", args.trino_ca),
                        ("Kaveon token", args.kaveon_token_file), ("Trino password", args.trino_password_file)):
        if path is not None and not path.is_file():
            parser.error(f"{label} file does not exist: {path}")
    kaveon_verify = str(args.kaveon_ca) if args.kaveon_ca else True
    trino_verify = str(args.trino_ca) if args.trino_ca else True
    kaveon_token = os.environ.get(args.kaveon_token_env)
    if args.kaveon_token_file:
        try:
            kaveon_token = read_kaveon_token(args.kaveon_token_file)
        except (OSError, ValueError) as error:
            parser.error(str(error))
    trino_password = args.trino_password_file.read_text(encoding="utf-8").strip() if args.trino_password_file else None
    if args.allow_remote_endpoints:
        if not kaveon_token:
            parser.error("Remote Kaveon comparison requires a bearer token from the configured environment variable or token file.")
        if not trino_password:
            parser.error("Remote Trino comparison requires --trino-password-file.")
    if args.trino_password_file and not trino_password:
        parser.error("Trino password file is empty.")
    try:
        reference = verify_reference_version(
            trino_origin, args.expected_reference_version, verify=trino_verify,
            auth=(args.trino_user, trino_password) if trino_password else None,
        )
        kaveon_ready = verify_kaveon_ready(kaveon_origin, verify=kaveon_verify)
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
    fixture_bytes = FIXTURE.read_bytes()
    report = {
        "scope": "Trino DB-API client result contract; exact decoded rows and complete column signatures. Not a broad SQL-parity or performance claim.",
        # Remote HTTPS alone does not prove that the endpoints were reached
        # from AKS. The in-cluster comparison orchestrator adds the AKS
        # execution attestation after running and validating this report.
        "endpoint_scope": "remote-https" if args.allow_remote_endpoints else "loopback",
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "kaveon_origin": kaveon_origin.geturl().rstrip("/"),
        "kaveon_health_readiness": kaveon_ready,
        "kaveon_binary_name": binary_name,
        "kaveon_binary_sha256": binary_sha256,
        "kaveon_image_id": args.kaveon_image_id,
        "harness_git_revision": git_value("rev-parse", "HEAD"),
        "harness_worktree_dirty": None,
        "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
        "python_version": sys.version.split()[0],
        "reference_origin": trino_origin.geturl().rstrip("/"),
        "reference_version": reference,
        "client_version": trino.__version__,
        "cases": {},
    }
    for case in cases:
        ref = run(trino_origin, case["sql"], kaveon=False, trino_user=args.trino_user,
                  trino_password=trino_password, verify=trino_verify)
        actual = run(kaveon_origin, case["sql"], kaveon=True, token=kaveon_token,
                     kaveon_catalog=args.kaveon_catalog, kaveon_schema=args.kaveon_schema,
                     verify=kaveon_verify)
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
