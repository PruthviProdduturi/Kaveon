"""Compare the frozen read-only SQL corpus through the stock Trino Python client."""
import argparse
import ast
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
import time as _time
import uuid
from urllib.parse import urlsplit

import requests
import trino
from trino.auth import BasicAuthentication, JWTAuthentication
from trino.dbapi import connect
from trino.mapper import RowMapperFactory
from trino.exceptions import (
    HttpError,
    TrinoAuthError,
    TrinoConnectionError,
    TrinoDataError,
    TrinoQueryError,
)

_original_row_mapper_create = RowMapperFactory.create


def _row_mapper_create_with_schema_diagnostic(self, columns, legacy_primitive_types):
    try:
        return _original_row_mapper_create(self, columns, legacy_primitive_types)
    except KeyError as error:
        if error.args == ("typeSignature",):
            # Keep the stock client's strict decoding behavior and record only
            # the response schema that caused the protocol failure.
            print(
                "TRINO_CLIENT_SCHEMA_MISSING_TYPE_SIGNATURE="
                + json.dumps(columns, ensure_ascii=False, separators=(",", ":")),
                flush=True,
            )
        raise


RowMapperFactory.create = _row_mapper_create_with_schema_diagnostic

try:
    from .artifact_identity import image_id
except ImportError:
    from artifact_identity import image_id


FIXTURE = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
_CLUSTER_SERVICE_HOST = re.compile(
    r"[a-z0-9](?:[-a-z0-9]*[a-z0-9])?\.[a-z0-9](?:[-a-z0-9]*[a-z0-9])?\.svc\.cluster\.local"
)


def _scrubbed_http_error(exc):
    """Keep safe protocol error identifiers without copying response text."""
    message = str(exc)
    status = re.search(r"\berror\s+(\d{3})\b", message)
    result = {
        "type": type(exc).__name__,
        "status": int(status.group(1)) if status else None,
    }
    if status is None:
        return result

    body_match = re.search(r"\berror\s+\d{3}:\s*(.*)$", message, flags=re.DOTALL)
    if body_match is None:
        return result
    body_text = body_match.group(1).strip()
    try:
        is_bytes_literal = body_text.startswith("b'") or body_text.startswith('b"')
        body_value = ast.literal_eval(body_text) if is_bytes_literal else body_text
        if isinstance(body_value, bytes):
            body_text = body_value.decode("utf-8", errors="strict")
        payload = json.loads(body_text)
    except (SyntaxError, ValueError, UnicodeDecodeError, json.JSONDecodeError):
        return result
    if not isinstance(payload, dict):
        return result

    error = payload.get("error")
    if not isinstance(error, dict):
        error = {}
    error_name = error.get("errorName") or error.get("name") or payload.get("errorName")
    error_code = error.get("errorCode") or error.get("code") or payload.get("errorCode")
    code = payload.get("code")
    # These fields are protocol identifiers only. Never include message, SQL,
    # input values, headers, or an unparsed response body in the report.
    identifier = re.compile(r"[A-Za-z0-9_.-]{1,64}")
    if isinstance(error_name, str) and identifier.fullmatch(error_name):
        result["error_name"] = error_name
    if isinstance(error_code, int) and not isinstance(error_code, bool):
        result["error_code"] = error_code
    elif isinstance(error_code, str) and identifier.fullmatch(error_code):
        result["error_code"] = error_code
    if isinstance(code, int) and not isinstance(code, bool):
        result["code"] = code
    elif isinstance(code, str) and identifier.fullmatch(code):
        result["code"] = code
    return result


def is_cluster_service_host(host):
    return _CLUSTER_SERVICE_HOST.fullmatch(host.lower()) is not None


def endpoint(value, allow_cluster_services=False):
    url = urlsplit(value)
    if url.scheme not in {"http", "https"} or not url.hostname or url.path not in {"", "/"}:
        raise argparse.ArgumentTypeError("Use the HTTP(S) origin of a local coordinator.")
    if url.username or url.password or url.query or url.fragment:
        raise argparse.ArgumentTypeError("The origin must contain only a host and optional port.")
    host = url.hostname.lower()
    if host != "localhost":
        try:
            if not ipaddress.ip_address(host).is_loopback:
                if not (allow_cluster_services and url.scheme == "https"
                        and is_cluster_service_host(host)):
                    raise argparse.ArgumentTypeError(
                        "Only loopback endpoints are allowed unless HTTPS Kubernetes service DNS is explicitly enabled."
                    )
        except ValueError as error:
            if not (allow_cluster_services and url.scheme == "https"
                    and is_cluster_service_host(host)):
                raise argparse.ArgumentTypeError(
                    "Only localhost, loopback IPs, or explicitly allowed HTTPS Kubernetes service DNS are supported."
                ) from error
    return url


def address(origin):
    port = origin.port or (443 if origin.scheme == "https" else 80)
    return origin.scheme, origin.hostname, port


def verify_reference_version(origin, expected_version="483", verify=True, auth=None,
                             readiness_timeout=180):
    """Fail closed unless the configured reference matches the requested Trino version."""
    url = origin.geturl().rstrip("/") + "/v1/info"
    deadline = _time.monotonic() + readiness_timeout
    delay = 2
    while True:
        try:
            response = requests.get(url, timeout=10, verify=verify, auth=auth)
            if response.status_code not in {502, 503, 504}:
                break
            if _time.monotonic() >= deadline:
                response.raise_for_status()
                break
        except requests.RequestException:
            if _time.monotonic() >= deadline:
                raise
        print("Waiting for the Trino coordinator HTTPS endpoint to become ready.",
              file=sys.stderr, flush=True)
        _time.sleep(min(delay, max(0, deadline - _time.monotonic())))
        delay = min(delay * 2, 10)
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


def load_kaveon_token(*, token_file=None, security_file=None, token_env=None, principal=None):
    """Load one explicitly configured Kaveon bearer token without logging it."""
    if token_file is not None:
        token = Path(token_file).read_text(encoding="utf-8").strip()
    elif security_file is not None:
        security = json.loads(Path(security_file).read_text(encoding="utf-8"))
        principals = security.get("principals") if isinstance(security, dict) else None
        token = None
        if isinstance(principals, list):
            candidates = [entry for entry in principals if isinstance(entry, dict)
                          and isinstance(entry.get("token"), str) and entry["token"].strip()]
            # A single-principal test secret is unambiguous. For a shared secret,
            # require an explicit identity instead of silently using an admin.
            if principal is not None:
                matches = [entry for entry in candidates if entry.get("principal") == principal]
            else:
                matches = candidates if len(candidates) == 1 else []
            if len(matches) == 1:
                token = matches[0].get("token")
        if not isinstance(token, str) or not token.strip():
            raise ValueError("Select exactly one Kaveon security principal with a bearer token.")
        token = token.strip()
    else:
        token = token_env
    if token is not None and not str(token).strip():
        raise ValueError("The Kaveon bearer token is empty.")
    return str(token).strip() if token is not None else None


def git_value(*args):
    """Return a local harness revision fact without making Git a runtime dependency."""
    try:
        repository = Path(__file__).resolve().parents[2]
        return subprocess.run(
            ["git", *args], cwd=repository,
            check=True, capture_output=True, text=True,
        ).stdout.strip()
    except (IndexError, OSError, subprocess.CalledProcessError):
        return None


def verify_kaveon_ready(origin, verify=True):
    """Record the live local endpoint identity and fail if it is not ready."""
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


def _run(origin, sql, *, kaveon, token=None, auth=None, verify=True,
         include_error_message=False):
    scheme, host, port = address(origin)
    options = dict(
        host=host, port=port, http_scheme=scheme, user="qualification",
        source="trino-client-contract", request_timeout=30,
        # Pin the session zone so AT TIME ZONE results do not depend on the
        # machine running the harness.
        timezone="UTC",
        session_properties={"result_cache": "false"} if kaveon else {},
        verify=verify,
    )
    if kaveon and token:
        options["auth"] = JWTAuthentication(token)
    elif auth is not None:
        options["auth"] = auth
    connection = connect(**options)
    with closing(connection) as conn:
        with closing(conn.cursor()) as cursor:
            try:
                cursor.execute(sql)
                rows = cursor.fetchall()
            except TrinoQueryError as exc:
                error = {"name": exc.error_name, "code": exc.error_code, "type": exc.error_type}
                if include_error_message:
                    # Only capture a message when the frozen fixture declares
                    # an expected normalized message. This validates that
                    # contract without copying arbitrary server text into the
                    # report.
                    error["message_normalized"] = normalize_error_message(exc.message)
                return {"error": error}
            except TrinoDataError as exc:
                # Keep protocol-value decoding failures in the report instead
                # of aborting before the remaining compatibility cases run.
                return {"client_decode_error": {"name": type(exc).__name__, "message": str(exc)}}
            except HttpError as exc:
                # A server-side HTTP failure is a case failure, not a reason to
                # discard observations from the rest of the corpus. Report only
                # safe protocol identifiers; response text may contain SQL,
                # values, headers, or infrastructure data.
                return {"client_error": _scrubbed_http_error(exc)}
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


def run(origin, sql, *, kaveon, token=None, auth=None, verify=True,
        include_error_message=False):
    """Run one case and contain unexpected stock-client errors to that case."""
    try:
        return _run(origin, sql, kaveon=kaveon, token=token, auth=auth, verify=verify,
                    include_error_message=include_error_message)
    except Exception as error:
        cause = error
        while cause is not None:
            if isinstance(cause, KeyError) and cause.args == ("typeSignature",):
                return {"client_error": {"type": "KeyError", "detail": "typeSignature"}}
            cause = cause.__context__ or cause.__cause__
        return {"client_error": {"type": type(error).__name__, "status": None}}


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
    for key, value in expected.items():
        if key not in actual:
            return False
        if key == "message_normalized":
            if normalize_error_message(actual[key]) != normalize_error_message(value):
                return False
        elif not equivalent(actual[key], value):
            return False
    return True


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
        if normalize_type_name(first_type) != normalize_type_name(second_type):
            return False
        first_signature = {key: value for key, value in first.items() if key != "type"}
        second_signature = {key: value for key, value in second.items() if key != "type"}
        if not equivalent(first_signature, second_signature):
            return False
    return True


def normalize_type_name(value):
    """Normalize insignificant whitespace in SQL type display names.

    Trino releases and compatible servers can render the same nested type as
    either ``map(varchar(2), integer)`` or ``map(varchar(2),integer)``. The
    structured ``typeSignature`` remains compared strictly below, so this
    only removes presentation whitespace around type punctuation. Quoted ROW
    field names are preserved byte-for-byte.
    """
    output = []
    index = 0
    quoted = False
    while index < len(value):
        char = value[index]
        if char == '"':
            output.append(char)
            if quoted and index + 1 < len(value) and value[index + 1] == '"':
                output.append('"')
                index += 2
                continue
            quoted = not quoted
            index += 1
            continue
        if quoted or not char.isspace():
            output.append(char.casefold() if not quoted else char)
            index += 1
            continue
        # Collapse a run, then drop it only when it borders punctuation whose
        # spacing has no meaning in a SQL type signature.
        end = index + 1
        while end < len(value) and value[end].isspace():
            end += 1
        previous = output[-1] if output else ""
        following = value[end] if end < len(value) else ""
        if previous not in "(," and following not in ",)(":
            output.append(" ")
        index = end
    return "".join(output).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, help="Coordinator origin; loopback unless cluster service mode is enabled.")
    parser.add_argument("--trino", required=True, help="Reference origin; loopback unless cluster service mode is enabled.")
    parser.add_argument("--allow-cluster-service-endpoints", action="store_true",
                        help="Allow only HTTPS *.svc.cluster.local endpoints for an in-cluster AKS Job.")
    parser.add_argument(
        "--expected-reference-version", "--reference-version",
        dest="expected_reference_version", default="483",
        help="Require this Trino reference version (default: 483).",
    )
    parser.add_argument("--kaveon-token-env", default="KAVEON_TRINO_CLIENT_TOKEN",
                        help="Environment variable holding an optional Kaveon bearer token.")
    kaveon_auth = parser.add_mutually_exclusive_group()
    kaveon_auth.add_argument("--kaveon-token-file", type=Path,
                              help="File containing the Kaveon bearer token; useful for a mounted Kubernetes Secret.")
    kaveon_auth.add_argument("--kaveon-security-file", type=Path,
                              help="Mounted Kaveon security.json; accepted when it contains one principal or with --kaveon-principal.")
    parser.add_argument("--kaveon-principal", help="Principal name to select from --kaveon-security-file when it contains multiple principals.")
    parser.add_argument("--kaveon-ca", type=Path, help="CA bundle used for Kaveon HTTPS.")
    parser.add_argument("--trino-ca", type=Path, help="CA bundle used for Trino HTTPS.")
    parser.add_argument("--trino-user", default="qualification")
    parser.add_argument("--trino-password-file", type=Path,
                        help="File containing the Trino Basic Auth password for an AKS client Job.")
    artifact = parser.add_mutually_exclusive_group()
    artifact.add_argument("--kaveon-binary", type=Path,
                        help="Path to the exact local Kaveon server binary serving --kaveon; its SHA-256 is recorded.")
    artifact.add_argument("--kaveon-image-id", type=image_id,
                        help="Full immutable OCI image digest serving --kaveon, as reported by the AKS pod or registry.")
    parser.add_argument("--output", type=Path, help="Write the observations to this local file.")
    parser.add_argument("--report-json-to-stdout", action="store_true",
                        help="Print the complete report between stable markers for archival from Kubernetes Job logs.")
    args = parser.parse_args()
    try:
        args.kaveon = endpoint(args.kaveon, allow_cluster_services=args.allow_cluster_service_endpoints)
        args.trino = endpoint(args.trino, allow_cluster_services=args.allow_cluster_service_endpoints)
    except argparse.ArgumentTypeError as error:
        parser.error(str(error))
    if address(args.kaveon) == address(args.trino):
        parser.error("Two distinct coordinators are required.")
    kaveon_verify = str(args.kaveon_ca) if args.kaveon_ca else True
    trino_verify = str(args.trino_ca) if args.trino_ca else True
    trino_password = None
    if args.allow_cluster_service_endpoints:
        if not args.kaveon_ca or not args.kaveon_ca.is_file():
            parser.error("Cluster service mode requires an existing --kaveon-ca bundle.")
        if not args.trino_ca or not args.trino_ca.is_file():
            parser.error("Cluster service mode requires an existing --trino-ca bundle.")
        if not args.trino_password_file or not args.trino_password_file.is_file():
            parser.error("Cluster service mode requires a mounted --trino-password-file.")
        if not (args.kaveon_token_file or args.kaveon_security_file or os.environ.get(args.kaveon_token_env)):
            parser.error("Cluster service mode requires a mounted Kaveon token or token environment variable.")
    if args.trino_password_file:
        try:
            trino_password = args.trino_password_file.read_text(encoding="utf-8").strip()
        except OSError as error:
            parser.error(f"Unable to read the Trino password file ({type(error).__name__}).")
        if not trino_password:
            parser.error("The Trino password file is empty.")
    try:
        reference = verify_reference_version(
            args.trino,
            args.expected_reference_version,
            verify=trino_verify,
            auth=(args.trino_user, trino_password) if trino_password is not None else None,
        )
        kaveon_ready = verify_kaveon_ready(args.kaveon, verify=kaveon_verify)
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
    try:
        kaveon_token = load_kaveon_token(
            token_file=args.kaveon_token_file,
            security_file=args.kaveon_security_file,
            token_env=os.environ.get(args.kaveon_token_env),
            principal=args.kaveon_principal,
        )
    except (OSError, ValueError, json.JSONDecodeError) as error:
        parser.error(str(error))
    trino_auth = BasicAuthentication(args.trino_user, trino_password) if trino_password is not None else None
    fixture_bytes = FIXTURE.read_bytes()
    report = {
        "scope": ("Trino DB-API client result contract over explicitly allowed in-cluster HTTPS services; exact decoded rows and complete column signatures. Not a broad SQL-parity or performance claim."
                  if args.allow_cluster_service_endpoints else
                  "Loopback Trino DB-API client result contract; exact decoded rows and complete column signatures. Not a broad SQL-parity or performance claim."),
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "kaveon_origin": args.kaveon.geturl().rstrip("/"),
        "kaveon_health_readiness": kaveon_ready,
        "kaveon_binary_name": binary_name,
        "kaveon_binary_sha256": binary_sha256,
        "kaveon_image_id": args.kaveon_image_id,
        "harness_git_revision": (
            os.environ.get("KAVEON_HARNESS_GIT_REVISION")
            or git_value("rev-parse", "HEAD")
        ),
        "harness_worktree_dirty": None,
        "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
        "python_version": sys.version.split()[0],
        "reference_version": reference,
        "client_version": trino.__version__,
        "session_timezone": "UTC",
        "cases": {},
    }
    for case in cases:
        print(f"RUNNING  {case['name']}", flush=True)
        expected_error = case.get("expected_error")
        include_error_message = bool(
            expected_error and "message_normalized" in expected_error
        )
        ref = run(args.trino, case["sql"], kaveon=False, auth=trino_auth,
                  verify=trino_verify, include_error_message=include_error_message)
        actual = run(args.kaveon, case["sql"], kaveon=True, token=kaveon_token,
                     verify=kaveon_verify, include_error_message=include_error_message)
        valid = (expected_error_matches(ref.get("error"), expected_error)
                 if expected_error is not None else "error" not in ref)
        exact = valid and results_match(actual, ref)
        report["cases"][case["name"]] = {"sql": case["sql"], "reference": ref, "kaveon": actual, "exact": exact}
        print(f"{'PASS' if exact else 'FAIL'}  {case['name']}", flush=True)
    dirty_status = git_value("status", "--porcelain")
    report["harness_worktree_dirty"] = None if dirty_status is None else bool(dirty_status)
    passed = sum(row["exact"] for row in report["cases"].values())
    report["summary"] = {"passed": passed, "total": len(cases), "failed": len(cases) - passed}
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(json_safe(report), indent=2, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")
    print(f"{passed}/{len(cases)} exact against Trino {reference}")
    if args.report_json_to_stdout:
        print("KAVEON_CLIENT_CONTRACT_REPORT_BEGIN")
        print(json.dumps(json_safe(report), indent=2, ensure_ascii=False, allow_nan=False))
        print("KAVEON_CLIENT_CONTRACT_REPORT_END")
    return 0 if passed == len(cases) else 1


if __name__ == "__main__":
    raise SystemExit(main())
