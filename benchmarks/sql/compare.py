"""Run a small, pinned Trino/Kaveon SQL semantics differential on loopback only."""

import argparse
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, nullcontext
from datetime import date, datetime, time, timedelta, timezone
from decimal import Decimal
import hashlib
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import threading
from urllib.parse import urlsplit
from uuid import UUID

import requests
from dateutil.relativedelta import relativedelta
import trino
from trino.auth import JWTAuthentication
from trino.dbapi import connect
from trino.exceptions import HttpError, TrinoDataError, TrinoQueryError

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from engine.qualification.artifact_identity import image_id


FIXTURE = Path(__file__).parent / "fixtures" / "trino-sql-parity.json"
RELATIONAL_FIXTURE = Path(__file__).parent / "fixtures" / "trino-relational-parity.json"
DEFAULT_FIXTURES = (FIXTURE, RELATIONAL_FIXTURE)
KNOWN_GAPS_FIXTURE = Path(__file__).parent / "fixtures" / "trino-sql-known-gaps.json"
PINNED_TRINO_VERSION = "483"


def local_endpoint(value):
    """Parse a loopback-only coordinator origin; never resolve arbitrary hosts."""
    parsed = urlsplit(value)
    if parsed.scheme not in {"http", "https"} or not parsed.hostname:
        raise argparse.ArgumentTypeError("Use a local HTTP(S) coordinator origin.")
    if parsed.path not in {"", "/"} or parsed.username or parsed.password or parsed.query or parsed.fragment:
        raise argparse.ArgumentTypeError("The origin may contain only a local host and optional port.")
    host = parsed.hostname.lower()
    if host != "localhost":
        try:
            if not ipaddress.ip_address(host).is_loopback:
                raise argparse.ArgumentTypeError("Only loopback endpoints are allowed; cloud hosts are rejected.")
        except ValueError as error:
            raise argparse.ArgumentTypeError("Only localhost or a loopback IP address is allowed.") from error
    return parsed


def normalize_value(value):
    """Convert Trino DB-API values to deterministic JSON-compatible values."""
    if value is None or isinstance(value, (str, bool, int)):
        return value
    if isinstance(value, UUID):
        return {"uuid": str(value)}
    if isinstance(value, Decimal):
        return {"decimal": str(value)}
    if isinstance(value, timedelta):
        return {"interval_microseconds": value // timedelta(microseconds=1)}
    if isinstance(value, relativedelta):
        months = value.years * 12 + value.months
        if value != relativedelta(months=months):
            raise TypeError("Expected a year-to-month interval")
        return {"interval_months": months}
    if isinstance(value, datetime):
        if value.tzinfo is not None and value.utcoffset() is not None:
            value = value.astimezone(timezone.utc)
            return {"timestamp_tz_utc": value.isoformat()}
        return {"timestamp": value.isoformat()}
    if isinstance(value, date):
        return {"date": value.isoformat()}
    if isinstance(value, time):
        return {"time": value.isoformat()}
    if isinstance(value, float):
        if math.isnan(value):
            return {"float": "NaN"}
        if math.isinf(value):
            return {"float": "Infinity" if value > 0 else "-Infinity"}
        return value
    if isinstance(value, dict):
        entries = [(normalize_value(key), normalize_value(item)) for key, item in value.items()]
        entries.sort(key=lambda pair: canonical_json(pair[0]))
        return {"map_entries": entries}
    if isinstance(value, (list, tuple)):
        return [normalize_value(item) for item in value]
    if isinstance(value, bytes):
        return {"binary_hex": value.hex()}
    raise TypeError(f"Unsupported Trino client result value: {type(value).__name__}")


def canonical_json(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def normalize_columns(columns):
    return [
        {
            "name": column.get("name"),
            "type": column.get("type"),
            "typeSignature": normalize_value(column.get("typeSignature")),
        }
        for column in columns
    ]


def normalize_success(rows, columns, *, ordered=True):
    normalized_rows = [[normalize_value(value) for value in row] for row in rows]
    if not ordered:
        normalized_rows.sort(key=canonical_json)
    return {"columns": normalize_columns(columns), "rows": normalized_rows}


def normalize_error(error):
    """Keep stable server error identity; omit free-form text and query IDs."""
    return {
        "error": {
            "name": getattr(error, "error_name", type(error).__name__),
            "type": getattr(error, "error_type", None),
            "code": getattr(error, "error_code", None),
        }
    }


def compare_outcomes(reference, candidate):
    """Exact comparison of normalized success schemas/values or error identity."""
    if "error" in reference:
        if reference["error"].get("type") != "USER_ERROR":
            return False
    elif not {"columns", "rows"} <= reference.keys():
        return False
    return canonical_json(reference) == canonical_json(candidate)


def stable_reference_result(previous, current):
    """Check repeatability separately from whether an error counts as parity."""
    return canonical_json(previous) == canonical_json(current)


def matches_expected_extension(case, reference, candidate):
    """Recognize a declared Kaveon-only overload without calling it parity."""
    reference_error = case.get("expected_reference_error")
    if reference_error is None or canonical_json(reference) != canonical_json({"error": reference_error}):
        return False
    expected_type = case.get("expected_kaveon_type")
    if expected_type is None or "error" in candidate:
        return False
    columns = candidate.get("columns", [])
    rows = candidate.get("rows", [])
    return (
        len(columns) == 1
        and columns[0].get("name") == "probe"
        and columns[0].get("type") == expected_type
        and rows == [[case.get("expected")]]
    )


def run_batch(origin, cases, clients, **options):
    """Reuse one HTTP transport per thread while isolating SQL sessions."""
    local = threading.local()
    transports = []
    lock = threading.Lock()

    def execute(case):
        try:
            if not hasattr(local, "transport"):
                local.transport = requests.Session()
                with lock:
                    transports.append(local.transport)
            local.transport.cookies.clear()
            return run_query(origin, case["sql"], ordered=case.get("ordered", True),
                             transport=local.transport, **options)
        except Exception as error:
            # Keep the other cases running without logging URLs or auth details.
            return {"client_failure": {"name": type(error).__name__}}

    try:
        with ThreadPoolExecutor(max_workers=clients) as pool:
            return list(pool.map(execute, cases))
    finally:
        for transport in transports:
            transport.close()


def origin_address(origin):
    return origin.scheme, origin.hostname, origin.port or (443 if origin.scheme == "https" else 80)


def run_query(origin, sql, *, kaveon, token=None, ordered=True, catalog=None, schema=None,
              transport=None):
    scheme, host, port = origin_address(origin)
    options = {
        "host": host,
        "port": port,
        "http_scheme": scheme,
        "user": "local-trino-parity",
        "source": "kaveon-local-trino-parity",
        "request_timeout": 60,
    }
    if kaveon:
        options["session_properties"] = {"result_cache": "false"}
        # Some deployments intentionally have no default catalog. Supplying
        # one here lets the same inline-only differential run against those
        # installations without weakening the loopback endpoint guard.
        if catalog:
            options["catalog"] = catalog
        if schema:
            options["schema"] = schema
        if token:
            if scheme == "https":
                options["auth"] = JWTAuthentication(token)
            else:
                # JWTAuthentication refuses HTTP even for the harness's
                # loopback-only development endpoint. Send the same bearer
                # credential through the pinned local transport. Enforce the
                # loopback boundary here too for direct run_query() callers.
                try:
                    loopback = host.lower() == "localhost" or ipaddress.ip_address(host).is_loopback
                except ValueError:
                    loopback = False
                if not loopback:
                    raise ValueError("Bearer credentials over HTTP are limited to loopback endpoints")
                local_transport = transport if transport is not None else requests.Session()
                local_transport.headers["Authorization"] = f"Bearer {token}"
                options["http_session"] = local_transport
    # Connection.close closes its underlying requests.Session. Batch transports
    # belong to run_batch and must survive individual autocommit statements.
    if transport is not None:
        options["http_session"] = transport
    lifetime = closing if transport is None else nullcontext
    with lifetime(connect(**options)) as connection:
        cursor = connection.cursor()
        try:
            cursor.execute(sql)
            rows = cursor.fetchall()
            columns = cursor._query.columns
            return normalize_success(rows, columns, ordered=ordered)
        except TrinoQueryError as error:
            return normalize_error(error)
        except HttpError as error:
            # Preserve the case as a sanitized failure so one server-side HTTP
            # response cannot abort the remaining differential corpus.
            match = re.search(r"\berror\s+(\d{3})\b", str(error))
            return {"client_http_error": {
                "name": type(error).__name__,
                "status": int(match.group(1)) if match else None,
            }}
        except (TrinoDataError, AttributeError, KeyError, TypeError, ValueError) as error:
            # A malformed Trino wire schema/result is a compatibility failure
            # for this case, not a reason to abandon the remaining corpus.
            return {"client_protocol_error": {"name": type(error).__name__, "message": str(error)}}
        finally:
            # Closing a cursor after malformed metadata may attempt to cancel
            # through the same invalid nextUri that caused the decode failure.
            # Preserve the original per-case result and let the next case run.
            try:
                cursor.close()
            except Exception:
                pass


def verify_trino_version(origin):
    return verify_reference_version(origin, PINNED_TRINO_VERSION)


def verify_kaveon_result_origin(origin, token=None):
    """Fail before a replay if Kaveon's Trino protocol advertises another origin."""
    headers = {
        "X-Trino-User": "kaveon-local-parity-preflight",
        "X-Trino-Source": "kaveon-local-parity-preflight",
    }
    if token:
        if origin.scheme != "https" and not (
            origin.hostname == "localhost" or ipaddress.ip_address(origin.hostname).is_loopback
        ):
            raise ValueError("Bearer credentials over HTTP are limited to loopback endpoints.")
        headers["Authorization"] = f"Bearer {token}"
    try:
        response = requests.post(
            origin.geturl().rstrip("/") + "/v1/statement",
            data="SELECT 1",
            headers=headers,
            timeout=15,
        )
    except requests.RequestException as error:
        raise ValueError("Kaveon origin preflight could not reach the configured coordinator.") from error
    if response.status_code != 200:
        raise ValueError(f"Kaveon origin preflight returned HTTP {response.status_code}.")
    try:
        payload = response.json()
    except (ValueError, requests.exceptions.JSONDecodeError) as error:
        raise ValueError("Kaveon origin preflight returned invalid Trino protocol JSON.") from error
    if not isinstance(payload, dict):
        raise ValueError("Kaveon origin preflight returned an invalid Trino protocol object.")
    for field in ("infoUri", "nextUri", "partialCancelUri"):
        value = payload.get(field)
        if value is None:
            continue
        try:
            advertised = urlsplit(value)
            matches = origin_address(advertised) == origin_address(origin)
        except (TypeError, ValueError):
            matches = False
        if not matches:
            raise ValueError(
                f"Kaveon {field} does not match --kaveon; set KAVEON_TRINO_PUBLIC_ORIGIN "
                "to the configured coordinator origin before running the comparison."
            )


def verify_reference_version(origin, expected_version=PINNED_TRINO_VERSION):
    """Fail closed unless the loopback reference matches the requested Trino version."""
    response = requests.get(origin.geturl().rstrip("/") + "/v1/info", timeout=10)
    response.raise_for_status()
    version = str(response.json()["nodeVersion"]["version"])
    if version != expected_version:
        raise ValueError(f"Expected local Trino {expected_version}, found {version}.")
    return version


def sha256_file(path):
    """Fingerprint a local Engine executable without loading it all at once."""
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def load_cases(path=FIXTURE):
    cases = json.loads(Path(path).read_text(encoding="utf-8"))
    names = [case["name"] for case in cases]
    if len(names) != len(set(names)):
        raise ValueError("The SQL parity fixture contains duplicate case names.")
    return cases


def load_fixture_set(paths):
    """Load fixtures as one corpus and reject ambiguous case names."""
    cases = []
    manifest = []
    names = set()
    for path in paths:
        path = Path(path)
        fixture_cases = load_cases(path)
        duplicate_names = names.intersection(case["name"] for case in fixture_cases)
        if duplicate_names:
            duplicate = sorted(duplicate_names)[0]
            raise ValueError(f"Duplicate SQL parity case name across fixtures: {duplicate!r}.")
        names.update(case["name"] for case in fixture_cases)
        manifest.append({
            "name": path.name,
            "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            "cases": len(fixture_cases),
        })
        cases.extend(fixture_cases)
    if not cases:
        raise ValueError("At least one SQL parity fixture must contain cases.")
    return cases, manifest


def signature_coverage(rows, results, rounds, contracted_signatures=None):
    """Count one checked-in example per distinct SHOW FUNCTIONS signature."""
    catalog = {}
    for name, result, arguments, kind, *_ in rows:
        label = f"{name}({arguments}) -> {result}"
        catalog.setdefault(label, set()).add(kind)
    if not catalog:
        raise ValueError("Empty reference function catalog")
    probes = {case["name"]: case for path in FIXTURE.parent.glob("*-signatures.json")
              for case in load_cases(path)}
    observed = {}
    for item in results:
        name = item["name"]
        if name in probes and probes[name]["sql"] == item["sql"]:
            observed.setdefault(name, []).append(item)
    contracted = dict(contracted_signatures or {})
    for probe_name, probe in probes.items():
        for signature in probe.get("covers_signatures", []):
            runs = observed.get(probe_name, [])
            qualifies = (
                sorted(item["round"] for item in runs) == list(range(1, rounds + 1))
                and all(item["outcome"] == "exact" and item["reference_stable"]
                        and item["reference"].get("rows")
                        and compare_outcomes(item["reference"], item["kaveon"]) for item in runs)
            )
            contracted[signature] = contracted.get(signature, False) or qualifies
    groups = {"exact": [], "contracted": [], "failed": [], "unprobed": []}
    for name, kinds in sorted(catalog.items()):
        runs = observed.get(name, [])
        # Ambiguous labels cannot establish which function kind was called.
        exact = (sorted(item["round"] for item in runs) == list(range(1, rounds + 1))
                 and all(item["outcome"] == "exact" and item["reference_stable"]
                         and item["reference"].get("rows")
                         and compare_outcomes(item["reference"], item["kaveon"]) for item in runs))
        status = ("unprobed" if not runs and not contracted.get(name) else
                  "exact" if exact else "contracted" if contracted.get(name) else "failed")
        if len(kinds) != 1:
            status = "unprobed"
        groups[status].extend(f"{kind} {name}" for kind in sorted(kinds))
    return {"counts": {key: len(values) for key, values in groups.items()}, **groups}


def print_case(exact, name):
    line = f"{'PASS' if exact else 'FAIL'}  {name}"
    try:
        print(line)
    except UnicodeEncodeError:
        # Redirected Windows consoles may use a legacy encoding. Keep the
        # original name in the UTF-8 report and escape only the progress line.
        print(line.encode("ascii", "backslashreplace").decode("ascii"))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, type=local_endpoint, help="Loopback Kaveon coordinator origin.")
    parser.add_argument("--trino", required=True, type=local_endpoint, help="Loopback Trino coordinator origin.")
    parser.add_argument(
        "--expected-reference-version", "--reference-version",
        dest="expected_reference_version", default=PINNED_TRINO_VERSION,
        help=f"Require this Trino reference version (default: {PINNED_TRINO_VERSION}).",
    )
    parser.add_argument(
        "--fixture", type=Path, action="append", dest="fixtures",
        help="Local JSON fixture to run. Repeat to combine suites; defaults to the checked-in SQL corpus.",
    )
    parser.add_argument("--clients", type=int, choices=(1, 2, 4, 8, 16), default=1)
    parser.add_argument("--rounds", type=int, default=1, help="Repeat the full read-only suite and check stability.")
    parser.add_argument("--kaveon-token-env", default="KAVEON_TRINO_CLIENT_TOKEN")
    parser.add_argument("--kaveon-catalog", help="Optional catalog for Kaveon endpoints with no default catalog.")
    parser.add_argument("--kaveon-schema", help="Optional schema paired with --kaveon-catalog.")
    artifact = parser.add_mutually_exclusive_group()
    artifact.add_argument(
        "--kaveon-binary",
        type=Path,
        help="Optional local Engine executable; its SHA-256 is recorded in the report.",
    )
    artifact.add_argument(
        "--kaveon-image-id",
        type=image_id,
        help="Full immutable Docker image ID serving --kaveon, as returned by docker image inspect.",
    )
    parser.add_argument("--output", type=Path, help="Optional local JSON report path.")
    parser.add_argument("--signature-coverage", action="store_true",
                        help="Run checked-in probes and invariant contracts; report SHOW FUNCTIONS gaps.")
    args = parser.parse_args(argv)
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    if origin_address(args.kaveon) == origin_address(args.trino):
        parser.error("Two distinct loopback coordinators are required.")

    try:
        reference_version = verify_reference_version(args.trino, args.expected_reference_version)
    except (requests.RequestException, KeyError, ValueError) as error:
        parser.error(str(error))

    fixture_paths = args.fixtures or DEFAULT_FIXTURES
    if args.signature_coverage:
        catalog = run_query(args.trino, "SHOW FUNCTIONS", kaveon=False)
        if not catalog.get("rows"):
            parser.error("Could not read reference function catalog")
        fixture_paths = list(dict.fromkeys(path.resolve() for path in
                            [*fixture_paths, *sorted(FIXTURE.parent.glob("*-signatures.json"))]))
    try:
        cases, fixture_manifest = load_fixture_set(fixture_paths)
    except (OSError, json.JSONDecodeError, KeyError, TypeError, ValueError) as error:
        parser.error(f"Invalid SQL parity fixture set: {error}")

    token = os.environ.get(args.kaveon_token_env)
    try:
        verify_kaveon_result_origin(args.kaveon, token=token)
    except ValueError as error:
        parser.error(str(error))
    fixture_digest = (
        fixture_manifest[0]["sha256"] if len(fixture_manifest) == 1
        else hashlib.sha256(canonical_json(fixture_manifest).encode("utf-8")).hexdigest()
    )
    report = {
        "schema_version": 1,
        "qualification": "local Trino SQL/function differential; not a full-parity claim",
        "reference": {"engine": "Trino", "version": reference_version},
        "client_version": trino.__version__,
        "endpoints": {"kaveon": args.kaveon.geturl(), "trino": args.trino.geturl()},
        "fixture_sha256": fixture_digest,
        "fixtures": fixture_manifest,
        "kaveon_binary_sha256": sha256_file(args.kaveon_binary) if args.kaveon_binary else None,
        "kaveon_image_id": args.kaveon_image_id,
        "cases": [],
    }
    report.update(clients=args.clients, rounds=args.rounds)
    # Pinned examples store raw wire signatures. Normalize them exactly once,
    # just as for live client columns (including nested array signatures).
    baseline = {
        case["name"]: {**case["expected_trino"], "columns": normalize_columns(case["expected_trino"]["columns"])}
        for case in cases if "expected_trino" in case
    }
    for iteration in range(1, args.rounds + 1):
        references = run_batch(args.trino, cases, args.clients, kaveon=False)
        candidates = run_batch(args.kaveon, cases, args.clients, kaveon=True, token=token,
                               catalog=args.kaveon_catalog, schema=args.kaveon_schema)
        for case, reference, candidate in zip(cases, references, candidates, strict=True):
            expected = baseline.setdefault(case["name"], reference)
            stable = stable_reference_result(expected, reference)
            exact = stable and compare_outcomes(reference, candidate)
            extension = stable and matches_expected_extension(case, reference, candidate)
            outcome = "exact" if exact else "extension" if extension else "mismatch"
            recorded_case = {
                "name": case["name"],
                "sql": case["sql"],
                "round": iteration,
                "reference_stable": stable,
                "outcome": outcome,
                "reference": reference,
                "kaveon": candidate,
            }
            if "expected_reference_error" in case:
                recorded_case["extension_expectation"] = {
                    key: case[key] for key in (
                        "expected_reference_error", "expected_kaveon_type", "expected",
                    ) if key in case
                }
            report["cases"].append(recorded_case)
            if extension:
                print(f"EXTENSION  {case['name']}")
            else:
                print_case(exact, case["name"])

    passed = sum(case["outcome"] == "exact" for case in report["cases"])
    extensions = sum(case["outcome"] == "extension" for case in report["cases"])
    if args.signature_coverage:
        if __package__:
            from . import random_contract
        else:
            import random_contract
        random_report = random_contract.run_contracts(
            args.kaveon, args.trino, token=token, reference_version=reference_version,
            catalog_rows=catalog["rows"],
        )
        report["random_contracts"] = random_report
        coverage = signature_coverage(
            catalog["rows"], report["cases"], args.rounds,
            contracted_signatures=random_report["invariants"],
        )
        report["signature_coverage"] = coverage
        print("Signature examples:", coverage["counts"])
    report["passed"] = passed
    report["extensions"] = extensions
    report["total"] = len(report["cases"])
    mismatches = len(report["cases"]) - passed - extensions
    print(f"{passed} exact, {extensions} declared Kaveon extensions, {mismatches} mismatches "
          f"against local Trino {reference_version}")
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return 0 if mismatches == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
