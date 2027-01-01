"""Opt-in, fail-closed Compose worker-loss qualification using live task placement.

This tool submits only explicit read-only SELECT/WITH queries to a local
coordinator. It does not touch a worker until the Engine confirms the selected
worker owns a currently RUNNING task for the submitted query. The worker is
always started again after a stop attempt.

Run from the repository root, using SQL and expected rows prepared for the
local qualification data:

    python engine/qualification/docker_worker_loss.py \
      --compose-file engine/qualification/worker-loss-isolated.compose.yml \
      --compose-project kaveon-worker-loss \
      --target-worker worker-1 \
      --expected-image-id sha256:<64-hex-image-id> \
      --sql "SELECT ..." --expected-rows '[[...]]' --expected-columns '[{"name":"...","type":"..."}]' \
      --probe-sql "SELECT ..." --probe-expected-rows '[[...]]' --probe-expected-columns '[{"name":"...","type":"..."}]' \
      --confirm-worker-loss

The script records hashes of SQL and expected rows, never their contents or
the bearer token. It refuses non-loopback endpoints and Compose containers
whose labels do not bind them to one of the repository's explicit Engine
Compose layouts. The isolated profile also requires dedicated per-node
exchange/spill mounts, refuses non-empty runtime roots, and reports sampled
spill observation separately from final retained-file cleanup.
"""

from __future__ import annotations

import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import threading
import time
from typing import Any, Callable
from urllib.error import HTTPError, URLError
from urllib.parse import urljoin, urlsplit
from urllib.request import Request, urlopen


ROOT = Path(__file__).resolve().parents[2]
ENGINE_DIR = ROOT / "engine"
COMPOSE_FILE = ENGINE_DIR / "docker-compose.yml"
ROOT_COMPOSE_FILE = ROOT / "docker-compose.yml"
ISOLATED_COMPOSE_FILE = ENGINE_DIR / "qualification" / "worker-loss-isolated.compose.yml"
ISOLATED_COMPOSE_PROJECT = "kaveon-worker-loss"
ISOLATED_ROOT_PARENT = ROOT / "tmp" / "worker-loss-isolated"


def isolated_root() -> Path:
    """Resolve the isolated lake/runtime root shared with Compose.

    Relative values are interpreted from the Compose file's directory, the
    same way Compose resolves bind-mount paths. The resolved root must remain
    below this checkout's worker-loss qualification directory.
    """
    configured = os.environ.get("KAVEON_WORKER_LOSS_ROOT")
    if not configured:
        return ISOLATED_ROOT_PARENT
    value = Path(configured)
    root = value if value.is_absolute() else ISOLATED_COMPOSE_FILE.parent / value
    resolved = Path(os.path.abspath(root))
    if resolved == ISOLATED_ROOT_PARENT or ISOLATED_ROOT_PARENT not in resolved.parents:
        raise ValueError("KAVEON_WORKER_LOSS_ROOT must be a unique subdirectory under tmp/worker-loss-isolated")
    cursor = resolved
    while cursor != ROOT:
        if cursor.exists() and cursor.is_symlink():
            raise ValueError("KAVEON_WORKER_LOSS_ROOT must not traverse a symlink")
        if cursor.parent == cursor:
            break
        cursor = cursor.parent
    return resolved
TOPOLOGY_LAYOUTS = (
    {
        "name": "engine-compose",
        "compose_file": COMPOSE_FILE,
        "working_dir": ENGINE_DIR,
        "services": {
            "coordinator": "coordinator",
            "worker-1": "worker-1",
            "worker-2": "worker-2",
        },
        "expected_services": frozenset({"coordinator", "worker-1", "worker-2"}),
    },
    {
        "name": "root-compose",
        "compose_file": ROOT_COMPOSE_FILE,
        "working_dir": ROOT,
        "services": {
            "coordinator": "engine-coordinator",
            "worker-1": "engine-worker-1",
            "worker-2": "engine-worker-2",
        },
        "expected_services": frozenset({
            "engine-coordinator",
            "engine-worker-1",
            "engine-worker-2",
            "api",
            "studio",
        }),
    },
)
REQUIRED_LIVE_TASK_FIELDS = {"query_id", "task_id", "worker_node", "state"}
DEFAULT_TIMEOUT_SECONDS = 240.0
DEFAULT_TASK_WAIT_SECONDS = 60.0
DEFAULT_RESTART_WAIT_SECONDS = 90.0
DEFAULT_MAX_RESULT_ROWS = 100_000
DEFAULT_WORKER_LOSS_PORT = 18087
DEFAULT_RUNTIME_ROOT = isolated_root() / "runtime"
RUNTIME_ROLES = ("coordinator", "worker-1", "worker-2")
RUNTIME_KINDS = ("exchange", "spill")


class GateRefused(RuntimeError):
    """A qualification precondition or required evidence was not met."""


def _engine_failure(page: dict[str, Any]) -> str:
    """Describe a terminal Engine response without dropping its status/error."""
    stats = page.get("stats")
    stats = stats if isinstance(stats, dict) else {}
    state = page.get("state") or stats.get("state") or "unknown state"
    error = page.get("error")
    if isinstance(error, dict):
        message = error.get("message") or error.get("error") or "unspecified Engine error"
        details = ", ".join(
            f"{label}={value}"
            for label, value in (
                ("code", page.get("code")),
                ("name", error.get("errorName")),
                ("errorCode", error.get("errorCode")),
                ("type", error.get("errorType")),
            )
            if value is not None
        )
        suffix = f" ({details})" if details else ""
        return f"Engine query ended with state {state}{suffix}: {str(message)[:4096]}"
    if isinstance(error, str) and error:
        return f"Engine query ended with state {state}: {error[:4096]}"
    code = page.get("code")
    suffix = f" ({code})" if code is not None else ""
    return f"Engine query ended with state {state}{suffix}; no error detail was returned"


def _engine_failure_details(page: dict[str, Any]) -> dict[str, Any]:
    stats = page.get("stats")
    stats = stats if isinstance(stats, dict) else {}
    error = page.get("error")
    error = error if isinstance(error, dict) else {}
    message = error.get("message") or error.get("error")
    return {
        "status": page.get("state") or stats.get("state"),
        "code": page.get("code"),
        "error_name": error.get("errorName"),
        "error_code": error.get("errorCode"),
        "error_type": error.get("errorType"),
        "message": str(message)[:4096] if message is not None else None,
    }


class EngineQueryFailure(GateRefused):
    """A terminal Engine response, retained as structured qualification evidence."""

    def __init__(self, page: dict[str, Any]):
        self.details = _engine_failure_details(page)
        super().__init__(_engine_failure(page))


def _schemas_match(
    actual: list[dict[str, Any]], expected: list[dict[str, Any]],
) -> bool:
    """Compare names and displayed types; compare signatures when specified.

    Fixture manifests intentionally use the stable shorthand ``{name, type}``.
    Trino pages additionally carry ``typeSignature``. Shorthand expectations
    compare the Engine's displayed type exactly (case-insensitively); callers
    that need parameter-level strictness can include a full expected signature.
    """
    if len(actual) != len(expected):
        return False
    for actual_column, expected_column in zip(actual, expected, strict=True):
        for field in ("name", "type"):
            actual_value = actual_column.get(field)
            expected_value = expected_column.get(field)
            if not isinstance(actual_value, str) or not isinstance(expected_value, str):
                return False
            if actual_value.casefold() != expected_value.casefold():
                return False
        if "typeSignature" in expected_column:
            if actual_column.get("typeSignature") != expected_column["typeSignature"]:
                return False
    return True


def _valid_expected_schema(columns: Any) -> bool:
    return isinstance(columns, list) and all(
        isinstance(column, dict)
        and isinstance(column.get("name"), str)
        and isinstance(column.get("type"), str)
        and ("typeSignature" not in column or isinstance(column["typeSignature"], dict))
        for column in columns
    )


def runtime_roots(runtime_root: Path = DEFAULT_RUNTIME_ROOT) -> dict[str, dict[str, Path]]:
    """Return only the six dedicated, repo-local worker-loss runtime roots."""
    allowed_parent = Path(os.path.abspath(ISOLATED_ROOT_PARENT))
    root = Path(os.path.abspath(runtime_root))
    if root == allowed_parent or allowed_parent not in root.parents:
        raise GateRefused("Runtime evidence root must be inside tmp/worker-loss-isolated")
    cursor = root
    while cursor != ROOT:
        if cursor.exists() and cursor.is_symlink():
            raise GateRefused("Runtime evidence paths must not traverse a symlink")
        if cursor.parent == cursor:
            break
        cursor = cursor.parent
    return {
        role: {kind: root / role / kind for kind in RUNTIME_KINDS}
        for role in RUNTIME_ROLES
    }


def _runtime_snapshot(runtime_root: Path = DEFAULT_RUNTIME_ROOT) -> dict[str, Any]:
    """Count regular files and directories separately, rejecting links/special entries."""
    roots = runtime_roots(runtime_root)
    by_root: dict[str, dict[str, Any]] = {}
    retained_files = 0
    retained_bytes = 0
    entries = 0
    directory_entries = 0
    for role, kinds in roots.items():
        for kind, path in kinds.items():
            key = f"{role}.{kind}"
            if path.is_symlink():
                raise GateRefused(f"Runtime root {key} must not be a symlink")
            path.mkdir(parents=True, exist_ok=True)
            files = 0
            byte_count = 0
            entry_count = 0
            directory_count = 0
            for child in path.rglob("*"):
                # Runtime cleanup can unlink an exchange/spill file between
                # rglob's enumeration and our stat. Treat that vanished entry
                # as absent from this snapshot; any surviving symlink or
                # special entry remains a hard refusal.
                try:
                    info = child.lstat()
                except FileNotFoundError:
                    continue
                if stat.S_ISLNK(info.st_mode):
                    raise GateRefused(f"Runtime root {key} contains a symlink")
                entry_count += 1
                mode = info.st_mode
                if stat.S_ISREG(mode):
                    files += 1
                    byte_count += info.st_size
                elif stat.S_ISDIR(mode):
                    directory_count += 1
                else:
                    raise GateRefused(f"Runtime root {key} contains a special filesystem entry")
            by_root[key] = {
                "files": files,
                "bytes": byte_count,
                "directory_entries": directory_count,
                "entries": entry_count,
            }
            retained_files += files
            retained_bytes += byte_count
            entries += entry_count
            directory_entries += directory_count
    return {
        "roots": by_root,
        "retained_files": retained_files,
        "retained_bytes": retained_bytes,
        "directory_entries": directory_entries,
        "entries": entries,
    }


def assert_runtime_roots_clean(runtime_root: Path = DEFAULT_RUNTIME_ROOT) -> dict[str, Any]:
    """Create expected roots and refuse previous files, bytes, links, or special entries."""
    snapshot = _runtime_snapshot(runtime_root)
    if snapshot["retained_files"] or snapshot["retained_bytes"]:
        raise GateRefused(
            "Worker-loss runtime roots are not clean; archive or inspect the previous run before retrying"
        )
    return snapshot


class RuntimeEvidenceSampler:
    """Observe temporary exchange/spill files during a worker-loss query."""

    def __init__(self, runtime_root: Path, interval_seconds: float = 0.05) -> None:
        self.runtime_root = runtime_root
        self.interval_seconds = interval_seconds
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self.spill_observed = False
        self.exchange_observed = False
        self.peak_files = {"exchange": 0, "spill": 0}
        self.peak_directory_entries = 0
        self._error: str | None = None

    def start(self) -> None:
        self._thread = threading.Thread(target=self._sample, daemon=True)
        self._thread.start()

    def _sample(self) -> None:
        while not self._stop.is_set():
            try:
                snapshot = _runtime_snapshot(self.runtime_root)
                self.peak_directory_entries = max(
                    self.peak_directory_entries, snapshot["directory_entries"],
                )
                for kind in RUNTIME_KINDS:
                    count = sum(
                        value["files"]
                        for key, value in snapshot["roots"].items()
                        if key.endswith(f".{kind}")
                    )
                    self.peak_files[kind] = max(self.peak_files[kind], count)
                    if count:
                        if kind == "spill":
                            self.spill_observed = True
                        else:
                            self.exchange_observed = True
            except (GateRefused, OSError) as error:
                self._error = type(error).__name__
                self._stop.set()
                return
            self._stop.wait(self.interval_seconds)

    def stop(self) -> dict[str, Any]:
        self._stop.set()
        if self._thread:
            self._thread.join(timeout=2)
        if self._thread and self._thread.is_alive():
            self._error = self._error or "sampler_did_not_stop"
        snapshot = _runtime_snapshot(self.runtime_root)
        return {
            **snapshot,
            "spill_observed": self.spill_observed,
            "exchange_observed": self.exchange_observed,
            "peak_files": self.peak_files,
            "peak_directory_entries": self.peak_directory_entries,
            "sampling_error": self._error,
        }


def worker_loss_default_url() -> str:
    """Return the configurable origin used by the isolated topology."""
    configured = os.environ.get("KAVEON_WORKER_LOSS_URL")
    if configured:
        return configured
    raw_port = os.environ.get("KAVEON_WORKER_LOSS_PORT", str(DEFAULT_WORKER_LOSS_PORT))
    try:
        port = int(raw_port)
    except ValueError as error:
        raise GateRefused("KAVEON_WORKER_LOSS_PORT must be an integer") from error
    if not 1 <= port <= 65535:
        raise GateRefused("KAVEON_WORKER_LOSS_PORT must be between 1 and 65535")
    return f"http://127.0.0.1:{port}"


def ensure_loopback_port_available(port: int, host: str = "127.0.0.1") -> None:
    """Fail before setup/Docker commands if the chosen host port is occupied."""
    if host != "127.0.0.1" or not 1 <= port <= 65535:
        raise GateRefused("Isolated worker-loss setup requires a valid loopback port")
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        try:
            listener.bind((host, port))
        except OSError as error:
            raise GateRefused(
                f"Coordinator host port {port} is already occupied; choose another KAVEON_WORKER_LOSS_PORT"
            ) from error


def validate_expected_image_id(value: str) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"sha256:[0-9a-f]{64}", value):
        raise GateRefused("Expected Engine image ID must be sha256: followed by 64 lowercase hex digits")
    return value


def _expected_image_id_argument(value: str) -> str:
    try:
        return validate_expected_image_id(value)
    except GateRefused as error:
        raise argparse.ArgumentTypeError(str(error)) from error


def _origin(
    url: str,
    *,
    loopback_only: bool = False,
    allow_path: bool = False,
) -> tuple[str, str, int]:
    parsed = urlsplit(url)
    if (
        parsed.scheme not in {"http", "https"}
        or not parsed.hostname
        or parsed.username
        or parsed.password
        or (not allow_path and parsed.path not in {"", "/"})
        or (not allow_path and parsed.query)
        or (not allow_path and parsed.fragment)
    ):
        raise GateRefused("Coordinator URL must be an HTTP(S) origin without credentials or a path")
    hostname = parsed.hostname.casefold()
    try:
        is_loopback = ipaddress.ip_address(hostname).is_loopback
    except ValueError:
        is_loopback = hostname == "localhost"
    if loopback_only and not is_loopback:
        raise GateRefused("Worker-loss qualification is restricted to a loopback coordinator")
    return parsed.scheme, hostname, parsed.port or (443 if parsed.scheme == "https" else 80)


def validate_read_only_sql(sql: str) -> str:
    """Accept one explicit SELECT/WITH statement, rejecting likely mutations."""
    statement = sql.strip()
    if not statement:
        raise GateRefused("SQL must not be empty")
    # Avoid executing multiple statements or a leading comment that could hide
    # a command from the conservative read-only gate.
    if ";" in statement[:-1]:
        raise GateRefused("Provide exactly one read-only SQL statement")
    if statement.endswith(";"):
        statement = statement[:-1].rstrip()
    if not re.match(r"(?is)^(SELECT|WITH)\b", statement):
        raise GateRefused("Only a SELECT or WITH query may be submitted")
    if re.search(
        r"(?is)\b(INSERT|UPDATE|DELETE|MERGE|CREATE|DROP|ALTER|TRUNCATE|CALL|GRANT|REVOKE)\b",
        statement,
    ):
        raise GateRefused("SQL contains a disallowed mutation or procedure keyword")
    return statement


def _safe_next_url(base_url: str, raw: str, query_id: str) -> str:
    target = urljoin(base_url.rstrip("/") + "/", raw)
    if _origin(target, allow_path=True) != _origin(base_url):
        # Isolated Compose advertises the coordinator's service DNS name in
        # nextUri (for example http://coordinator:8080/...), while the gate
        # connects through the validated loopback publication.  Normalize
        # that one trusted Compose service to the already-validated origin;
        # every other cross-origin target remains refused.
        raw_parsed = urlsplit(raw)
        if raw_parsed.hostname != "coordinator" or raw_parsed.username or raw_parsed.password:
            raise GateRefused("Trino nextUri changed origin; refusing to forward credentials")
        base_parts = urlsplit(base_url)
        target = f"{base_parts.scheme}://{base_parts.netloc}{raw_parsed.path}"
        if raw_parsed.query:
            target += "?" + raw_parsed.query
    parsed = urlsplit(target)
    expected_prefix = f"/v1/trino/query/{query_id}/results/"
    if not parsed.path.startswith(expected_prefix) or parsed.username or parsed.password:
        raise GateRefused("Trino nextUri is outside the result-page route")
    return target


def _request_json(
    url: str,
    token: str | None,
    *,
    method: str = "GET",
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 8.0,
) -> Any:
    request_headers = {"Accept": "application/json"}
    if token:
        request_headers["Authorization"] = f"Bearer {token}"
    if headers:
        request_headers.update(headers)
    request = Request(url, data=body, headers=request_headers, method=method)
    try:
        with urlopen(request, timeout=timeout) as response:
            raw = response.read()
            if not raw:
                return None
            return json.loads(raw)
    except HTTPError as error:
        # Do not include response bodies or URLs in the exception: either may
        # contain query text, identity details, or other sensitive values.
        raise GateRefused(f"HTTP {error.code} during local Engine qualification") from error
    except (URLError, TimeoutError, json.JSONDecodeError) as error:
        raise GateRefused(f"Local Engine request failed: {type(error).__name__}") from error


def docker_compose(compose_file: Path, *args: str, project_name: str | None = None) -> str:
    command = ["docker", "compose"]
    if project_name:
        command.extend(["--project-name", project_name])
    command.extend(["-f", str(compose_file), *args])
    try:
        result = subprocess.run(command, check=True, capture_output=True, text=True, timeout=15)
    except (OSError, subprocess.SubprocessError) as error:
        raise GateRefused(f"Docker Compose preflight failed: {type(error).__name__}") from error
    return result.stdout.strip()


def docker_container_action(action: str, container_id: str) -> None:
    if action not in {"stop", "start"}:
        raise ValueError("container action must be stop or start")
    command = ["docker", action, "--time", "0", container_id] if action == "stop" else ["docker", action, container_id]
    try:
        subprocess.run(command, check=True, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.SubprocessError) as error:
        raise GateRefused(f"Docker {action} failed for the validated worker container") from error


def inspect_container(container_id: str) -> dict[str, Any]:
    try:
        raw = subprocess.run(
            ["docker", "inspect", container_id], check=True, capture_output=True,
            text=True, timeout=10,
        ).stdout
    except (OSError, subprocess.SubprocessError) as error:
        raise GateRefused(f"Docker inspect failed: {type(error).__name__}") from error
    records = json.loads(raw)
    if len(records) != 1:
        raise GateRefused(f"Expected exactly one container for {container_id}")
    return records[0]


def _canonical_path(value: str) -> str:
    return str(Path(value).resolve()).replace("/", "\\").casefold().rstrip("\\")


def _validate_runtime_mounts(
    container: dict[str, Any], role: str, runtime_root: Path,
) -> dict[str, str]:
    """Require each service's private host spool roots at the expected paths."""
    mounts = container.get("Mounts") or []
    if not isinstance(mounts, list):
        raise GateRefused(f"Container {role} has malformed runtime mount metadata")
    observed = {
        str(mount.get("Destination")): str(mount.get("Source"))
        for mount in mounts if isinstance(mount, dict)
    }
    expected: dict[str, str] = {}
    for kind, destination in (
        ("exchange", "/var/lib/kaveon/exchange"),
        ("spill", "/var/lib/kaveon/spill"),
    ):
        source = runtime_roots(runtime_root)[role][kind].resolve()
        if _canonical_path(observed.get(destination, "")) != _canonical_path(str(source)):
            raise GateRefused(
                f"Container {role} {kind} runtime mount does not use its dedicated qualification root"
            )
        expected[kind] = str(source)
    return expected


def preflight_topology(
    base_url: str,
    target_worker: str,
    token: str | None,
    expected_image_id: str,
    *,
    compose_file: Path | None = None,
    project_name: str | None = None,
    runtime_root: Path | None = None,
) -> dict[str, Any]:
    expected_image_id = validate_expected_image_id(expected_image_id)
    _origin(base_url, loopback_only=True)
    if target_worker not in {"worker-1", "worker-2"}:
        raise GateRefused("Target must be exactly worker-1 or worker-2; coordinator is never eligible")

    if (compose_file is None) != (project_name is None):
        raise GateRefused("Custom topology requires both --compose-file and --compose-project")
    if project_name is not None and not re.fullmatch(
        r"[a-z0-9][a-z0-9_-]{0,62}", project_name
    ):
        raise GateRefused(
            "Compose project name must contain only lowercase letters, digits, '_' or '-' and be at most 63 characters"
        )
    if compose_file is not None:
        resolved = compose_file.resolve()
        candidates = ({
            "name": "custom-compose",
            "compose_file": resolved,
            "working_dir": resolved.parent,
            "services": {"coordinator": "coordinator", "worker-1": "worker-1", "worker-2": "worker-2"},
            "expected_services": frozenset({"coordinator", "worker-1", "worker-2"}),
        },)
    else:
        candidates = TOPOLOGY_LAYOUTS

    layout = None
    role_ids: dict[str, str] = {}
    role_resources: dict[str, dict[str, Any]] = {}
    mismatches: list[str] = []
    for candidate in candidates:
        compose_file = candidate["compose_file"]
        if not compose_file.is_file():
            mismatches.append(f"{candidate['name']} file is absent")
            continue
        services = set(
            docker_compose(
                compose_file, "config", "--services", project_name=project_name
            ).splitlines()
        )
        if services != candidate["expected_services"]:
            mismatches.append(
                f"{candidate['name']} services differ from its explicit allowlist"
            )
            continue

        candidate_ids: dict[str, str] = {}
        candidate_resources: dict[str, dict[str, Any]] = {}
        for role, service in candidate["services"].items():
            container_id = docker_compose(
                compose_file, "ps", "-q", service, project_name=project_name
            )
            if not container_id:
                break
            candidate_ids[role] = container_id
        if len(candidate_ids) != len(candidate["services"]):
            mismatches.append(f"{candidate['name']} services are not all running")
            continue

        # Validate each container against both the exact repository path and
        # its role-specific Compose service before considering it eligible.
        for role, service in candidate["services"].items():
            container_id = candidate_ids[role]
            container = inspect_container(container_id)
            labels = container.get("Config", {}).get("Labels") or {}
            actual_workdir = labels.get("com.docker.compose.project.working_dir", "")
            if _canonical_path(actual_workdir) != _canonical_path(str(candidate["working_dir"])):
                raise GateRefused(
                    f"Refusing to touch {service}: Compose labels do not bind it to the allowed checkout"
                )
            if project_name is not None and labels.get("com.docker.compose.project") != project_name:
                raise GateRefused(
                    f"Refusing to touch {service}: Compose project label does not match the requested isolated project"
                )
            if labels.get("com.docker.compose.service") != service:
                raise GateRefused(f"Container label does not identify Compose service {service!r}")
            if not container.get("State", {}).get("Running"):
                raise GateRefused(f"Compose service {service!r} is not running")
            actual_image_id = container.get("Image")
            if actual_image_id != expected_image_id:
                raise GateRefused(
                    f"Compose service {service!r} image ID does not match the required immutable Engine image"
                )
            host_config = container.get("HostConfig") or {}
            candidate_resources[role] = {
                "memory_bytes": host_config.get("Memory") or 0,
                "nano_cpus": host_config.get("NanoCpus") or 0,
                "cpu_quota": host_config.get("CpuQuota") or 0,
                "cpu_period": host_config.get("CpuPeriod") or 0,
                "cpuset_cpus": host_config.get("CpusetCpus") or None,
            }
            if runtime_root is not None:
                _validate_runtime_mounts(container, role, runtime_root)
            candidate_ids[role] = container_id
        layout = candidate
        role_ids = candidate_ids
        role_resources = candidate_resources
        break

    if layout is None:
        raise GateRefused(
            "No running Compose topology matched the explicit repository-bound allowlists: "
            + "; ".join(mismatches)
        )

    health = _request_json(base_url.rstrip("/") + "/health", token)
    if not isinstance(health, dict) or health.get("status") != "ok":
        raise GateRefused("Coordinator health did not report ok")
    cluster = _request_json(base_url.rstrip("/") + "/v1/cluster", token)
    workers = cluster.get("workers") if isinstance(cluster, dict) else None
    if not isinstance(workers, list) or len(workers) != 2 or not all(isinstance(worker, dict) for worker in workers):
        raise GateRefused("Coordinator did not return exactly two worker health records")
    worker_ids = {worker.get("node_id") for worker in workers}
    if cluster.get("active_workers") != 2 or cluster.get("compatible_workers") != 2:
        raise GateRefused(
            "Expected exactly two active, catalog-compatible workers; "
            f"got active={cluster.get('active_workers')} compatible={cluster.get('compatible_workers')}"
        )
    if worker_ids != {"worker-1", "worker-2"}:
        raise GateRefused(f"Cluster worker identities do not match the validated Compose services: {sorted(worker_ids)}")
    return {
        "layout": layout["name"],
        "compose_file": str(layout["compose_file"]),
        "engine_image_id": expected_image_id,
        "health": health,
        "cluster": cluster,
        "containers": role_ids,
        "resource_limits": role_resources,
        "resource_limits_enforced": all(
            limits["memory_bytes"] > 0
            or limits["nano_cpus"] > 0
            or limits["cpu_quota"] > 0
            or limits["cpuset_cpus"] is not None
            for limits in role_resources.values()
        ),
        "runtime_mounts_verified": runtime_root is not None,
        "target_worker": target_worker,
        "compose_project": project_name,
    }


def _query_state(base_url: str, query_id: str, token: str | None) -> dict[str, Any]:
    value = _request_json(base_url.rstrip("/") + f"/v1/query/{query_id}", token)
    if not isinstance(value, dict):
        raise GateRefused("Query status response is malformed")
    return value


def _query_records(base_url: str, token: str | None) -> list[dict[str, Any]]:
    """Return query history records, validating the response shape."""
    value = _request_json(base_url.rstrip("/") + "/v1/query", token)
    records = value.get("queries") if isinstance(value, dict) else value
    if not isinstance(records, list) or not all(isinstance(record, dict) for record in records):
        raise GateRefused("Query history response is malformed")
    return records


def _discover_submitted_query(
    base_url: str,
    sql: str,
    user: str,
    token: str | None,
    *,
    submitted_after_ms: int,
    timeout_seconds: float,
    poll_interval_seconds: float,
) -> str:
    """Find the live record while the statement POST is still blocked.

    The Trino-compatible POST returns only after execution has completed on
    this Engine.  Query history is the intentionally read-only handoff for
    obtaining the ID during execution.  Matching SQL, owner and a fresh
    timestamp prevents accidentally faulting an older identical statement.
    """
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        for record in _query_records(base_url, token):
            context = record.get("context") or {}
            owner = context.get("user") or context.get("principal")
            submitted = record.get("submitted_at_ms")
            state = str(record.get("state", "")).upper()
            # In explicit local insecure-development mode the Engine fixes
            # the context owner to `development` even when X-Trino-User is
            # supplied.  Keep the owner check strict for authenticated runs,
            # while allowing only that documented local identity fallback.
            owner_matches = owner == user or (
                owner == "development" and user == "worker-loss-qualification"
            )
            if (
                record.get("sql") == sql
                and owner_matches
                and isinstance(submitted, (int, float))
                and submitted >= submitted_after_ms
                and state in {"RUNNING", "QUEUED", "PLANNING"}
                and isinstance(record.get("id"), str)
            ):
                return record["id"]
        time.sleep(poll_interval_seconds)
    raise GateRefused("No fresh active query-history record appeared before submission timeout")


def _submit_query_with_live_discovery(
    base_url: str,
    sql: str,
    token: str | None,
    *,
    user: str,
    catalog: str | None,
    schema: str | None,
    discovery_timeout_seconds: float,
    statement_timeout_seconds: float,
    poll_interval_seconds: float,
) -> dict[str, Any]:
    """Submit in the background and discover its ID before POST completes."""
    result: dict[str, Any] = {}
    error: list[BaseException] = []
    started_ms = int(time.time() * 1000)

    def submit() -> None:
        try:
            result["response"] = _submit_query(
                base_url, sql, token, user=user, catalog=catalog, schema=schema,
                timeout_seconds=max(statement_timeout_seconds, 8.0),
            )
        except BaseException as exc:  # transfer to the caller after joining
            error.append(exc)

    thread = threading.Thread(target=submit, name="kaveon-worker-loss-submit")
    thread.start()
    try:
        query_id = _discover_submitted_query(
            base_url, sql, user, token, submitted_after_ms=started_ms - 1_000,
            timeout_seconds=discovery_timeout_seconds,
            poll_interval_seconds=poll_interval_seconds,
        )
        return {"id": query_id, "_submit_thread": thread, "_submit_result": result, "_submit_error": error}
    except BaseException:
        # Do not leak a live submit thread on discovery failure.  The caller
        # may still cancel a discovered query, but a failed discovery has no
        # safe query ID to use; joining is therefore mandatory.
        thread.join(timeout=max(discovery_timeout_seconds, 8.0) + 2.0)
        if thread.is_alive():
            raise GateRefused("Statement submission did not return after discovery failed")
        response = result.get("response")
        if isinstance(response, dict) and response.get("error"):
            raise EngineQueryFailure(response)
        if error:
            raise error[0]
        if isinstance(response, dict):
            stats = response.get("stats")
            stats = stats if isinstance(stats, dict) else {}
            state = response.get("state") or stats.get("state")
            if state and str(state).upper() not in {"RUNNING", "QUEUED", "PLANNING", "STARTING"}:
                raise GateRefused(
                    f"Engine query reached state {state} before a live query-history record was discovered"
                )
        raise


def _finish_background_submission(
    accepted: dict[str, Any], *, join_timeout_seconds: float = 5.0
) -> dict[str, Any]:
    # A plain accepted response is also useful to unit-test the lifecycle
    # after discovery without starting a submission thread.
    if "_submit_thread" not in accepted:
        return accepted
    thread = accepted.get("_submit_thread")
    if thread is not None and hasattr(thread, "join") and hasattr(thread, "is_alive"):
        thread.join(timeout=join_timeout_seconds)
        if thread.is_alive():
            raise GateRefused("Statement submission thread did not terminate after query completion")
    error = accepted.get("_submit_error")
    if error:
        raise error[0]
    response = accepted.get("_submit_result", {}).get("response")
    if not isinstance(response, dict) or response.get("id") != accepted.get("id"):
        raise GateRefused("Statement response did not match the query discovered from history")
    return response


def _live_tasks(base_url: str, query_id: str, token: str | None) -> list[dict[str, Any]]:
    value = _request_json(base_url.rstrip("/") + f"/v1/query/{query_id}/tasks", token)
    tasks = value.get("tasks") if isinstance(value, dict) and value.get("query_id") == query_id else None
    if not isinstance(tasks, list):
        raise GateRefused("Live task response is malformed or belongs to another query")
    for task in tasks:
        if not isinstance(task, dict) or not REQUIRED_LIVE_TASK_FIELDS.issubset(task):
            raise GateRefused("Live task response does not satisfy the task-placement contract")
        if task.get("query_id") != query_id:
            raise GateRefused("Live task response contains a placement from a different query")
    return tasks


def _is_running(state: Any) -> bool:
    return isinstance(state, str) and state.replace("-", "_").upper() == "RUNNING"


def wait_for_target_task(
    base_url: str,
    query_id: str,
    target_worker: str,
    token: str | None,
    *,
    timeout_seconds: float,
    poll_interval_seconds: float,
    sleep: Callable[[float], None] = time.sleep,
    monotonic: Callable[[], float] = time.monotonic,
) -> dict[str, Any]:
    deadline = monotonic() + timeout_seconds
    while monotonic() < deadline:
        status = _query_state(base_url, query_id, token)
        if not _is_running(status.get("state")):
            raise GateRefused("Query completed or failed before a live target-worker task appeared")
        tasks = _live_tasks(base_url, query_id, token)
        matches = [
            task for task in tasks
            if task.get("worker_node") == target_worker and str(task.get("state", "")).upper() == "RUNNING"
        ]
        if matches:
            # A second fresh read immediately before the stop narrows the race
            # between observing placement and injecting the fault.
            sleep(min(0.1, poll_interval_seconds))
            status = _query_state(base_url, query_id, token)
            if not _is_running(status.get("state")):
                raise GateRefused("Query stopped before the worker-loss injection point")
            fresh = _live_tasks(base_url, query_id, token)
            fresh_ids = {
                task.get("task_id") for task in fresh
                if task.get("worker_node") == target_worker and str(task.get("state", "")).upper() == "RUNNING"
            }
            selected = next((task for task in matches if task.get("task_id") in fresh_ids), None)
            if selected:
                return selected
        sleep(poll_interval_seconds)
    raise GateRefused("No fresh RUNNING task appeared on the selected worker before the timeout")


def _submit_query(
    base_url: str,
    sql: str,
    token: str | None,
    *,
    user: str,
    catalog: str | None,
    schema: str | None,
    timeout_seconds: float = 30.0,
) -> dict[str, Any]:
    headers = {"Content-Type": "text/plain; charset=utf-8", "X-Trino-User": user}
    if catalog:
        headers["X-Trino-Catalog"] = catalog
    if schema:
        headers["X-Trino-Schema"] = schema
    result = _request_json(
        base_url.rstrip("/") + "/v1/trino/statement", token,
        method="POST", body=sql.encode("utf-8"), headers=headers,
        timeout=timeout_seconds,
    )
    if not isinstance(result, dict) or not isinstance(result.get("id"), str):
        raise GateRefused("Engine did not accept the qualification statement")
    return result


def _cancel_query(base_url: str, query_id: str, token: str | None) -> bool:
    try:
        _request_json(base_url.rstrip("/") + f"/v1/trino/query/{query_id}", token, method="DELETE")
        return True
    except GateRefused:
        # Cancellation is best-effort, but never masks the primary failure.
        return False


def _collect_result_pages(
    base_url: str,
    query_id: str,
    first_page: dict[str, Any],
    token: str | None,
    *,
    timeout_seconds: float,
    max_rows: int,
    poll_interval_seconds: float,
) -> tuple[list[Any], dict[str, Any], list[dict[str, Any]]]:
    rows: list[Any] = []
    page = first_page
    columns: list[dict[str, Any]] | None = None
    deadline = time.monotonic() + timeout_seconds
    while True:
        if not isinstance(page, dict):
            raise GateRefused("Engine result page response is malformed")
        if page.get("error"):
            raise EngineQueryFailure(page)
        stats = page.get("stats")
        if stats is not None and not isinstance(stats, dict):
            raise GateRefused("Engine result page contains malformed query statistics")
        state = str(page.get("state") or (stats or {}).get("state", "")).upper()
        if state in {"FAILED", "CANCELED", "CANCELLED"}:
            raise EngineQueryFailure(page)
        if columns is None:
            raw_columns = page.get("columns")
            if not isinstance(raw_columns, list) or not all(isinstance(column, dict) for column in raw_columns):
                raise GateRefused("Engine result page did not include a valid result schema")
            columns = raw_columns
        data = page.get("data") or []
        if not isinstance(data, list):
            raise GateRefused("Engine result page contains malformed data")
        rows.extend(data)
        if len(rows) > max_rows:
            raise GateRefused(f"Result exceeded the configured {max_rows}-row safety bound")
        next_uri = page.get("nextUri")
        if not next_uri:
            if state != "FINISHED":
                raise GateRefused("Query result stream ended without a FINISHED state")
            return rows, page, columns
        if time.monotonic() >= deadline:
            raise GateRefused("Timed out waiting for query result pages")
        target = _safe_next_url(base_url, str(next_uri), query_id)
        page = _request_json(target, token)
        if not isinstance(page, dict):
            raise GateRefused("Engine result page response is malformed")
        if page.get("nextUri"):
            time.sleep(poll_interval_seconds)


def _query_recovered_from_worker(
    base_url: str,
    query_id: str,
    target_worker: str,
    token: str | None,
) -> tuple[bool, dict[str, Any]]:
    record = _query_state(base_url, query_id, token)
    recovery = record.get("recovery")
    if not isinstance(recovery, dict):
        return False, record
    lost_workers = recovery.get("lost_workers") or []
    retries = recovery.get("stage_retries") or []
    return target_worker in lost_workers and bool(retries), record


def _wait_worker_healthy(
    base_url: str,
    target_worker: str,
    token: str | None,
    *,
    timeout_seconds: float,
    poll_interval_seconds: float,
) -> dict[str, Any] | None:
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        try:
            cluster = _request_json(base_url.rstrip("/") + "/v1/cluster", token)
            workers = cluster.get("workers") if isinstance(cluster, dict) else None
            if (
                isinstance(cluster, dict)
                and isinstance(workers, list)
                and len(workers) == 2
                and all(isinstance(worker, dict) for worker in workers)
                and cluster.get("active_workers") == 2
                and cluster.get("compatible_workers") == 2
                and {
                    worker.get("node_id") for worker in workers
                } == {"worker-1", "worker-2"}
                and target_worker in {
                    worker.get("node_id") for worker in workers
                }
            ):
                return {
                    "active_workers": cluster.get("active_workers"),
                    "compatible_workers": cluster.get("compatible_workers"),
                    "worker_ids": sorted(worker.get("node_id") for worker in workers),
                }
        except GateRefused:
            pass
        time.sleep(poll_interval_seconds)
    return None


def _run_normal_query(
    base_url: str,
    sql: str,
    expected_rows: list[Any],
    expected_columns: list[dict[str, Any]],
    token: str | None,
    *,
    user: str,
    catalog: str | None,
    schema: str | None,
    timeout_seconds: float,
    max_rows: int,
    poll_interval_seconds: float,
) -> dict[str, Any]:
    accepted = _submit_query(
        base_url,
        sql,
        token,
        user=user,
        catalog=catalog,
        schema=schema,
        timeout_seconds=min(max(timeout_seconds, 8.0), 60.0),
    )
    query_id = accepted["id"]
    try:
        rows, _, columns = _collect_result_pages(
            base_url, query_id, accepted, token, timeout_seconds=timeout_seconds,
            max_rows=max_rows, poll_interval_seconds=poll_interval_seconds,
        )
    except Exception:
        _cancel_query(base_url, query_id, token)
        raise
    return {
        "query_id": query_id,
        "state": "FINISHED",
        "exact_rows": rows == expected_rows,
        "exact_schema": _schemas_match(columns, expected_columns),
        "columns": columns,
        "row_count": len(rows),
    }


def execute_worker_loss(
    *,
    base_url: str,
    sql: str,
    expected_rows: list[Any],
    expected_columns: list[dict[str, Any]],
    probe_sql: str,
    probe_expected_rows: list[Any],
    probe_expected_columns: list[dict[str, Any]],
    target_worker: str,
    target_container: str,
    token: str | None,
    user: str,
    catalog: str | None,
    schema: str | None,
    task_wait_seconds: float,
    query_timeout_seconds: float,
    restart_wait_seconds: float,
    poll_interval_seconds: float,
    max_rows: int,
    runtime_root: Path | None = None,
) -> dict[str, Any]:
    accepted: dict[str, Any] | None = None
    stop_attempted = False
    stop_succeeded = False
    restarted = False
    recovery_confirmed = False
    main_query: dict[str, Any] = {"state": "NOT_SUBMITTED", "exact_rows": False}
    probe: dict[str, Any] = {"state": "NOT_RUN", "exact_rows": False}
    selected_task: dict[str, Any] | None = None
    failure: str | None = None
    engine_error: dict[str, Any] | None = None
    worker_healthy_after_restart = False
    post_restart_workers: dict[str, Any] | None = None
    cancellation_requested = False
    cancellation_confirmed = False
    runtime_sampler = RuntimeEvidenceSampler(runtime_root) if runtime_root is not None else None
    runtime_evidence: dict[str, Any] | None = None
    if runtime_sampler:
        runtime_sampler.start()

    try:
        accepted = _submit_query_with_live_discovery(
            base_url,
            sql,
            token,
            user=user,
            catalog=catalog,
            schema=schema,
            discovery_timeout_seconds=min(max(query_timeout_seconds, 8.0), 60.0),
            statement_timeout_seconds=query_timeout_seconds,
            poll_interval_seconds=poll_interval_seconds,
        )
        query_id = accepted["id"]
        # Keep the discovered ID in the report before any later step can
        # fail. In particular, worker loss can make the blocking statement
        # POST time out even though query-history discovery and live task
        # placement already succeeded.
        main_query = {"query_id": query_id, "state": "RUNNING", "exact_rows": False}
        selected_task = wait_for_target_task(
            base_url, query_id, target_worker, token,
            timeout_seconds=task_wait_seconds,
            poll_interval_seconds=poll_interval_seconds,
        )
        # No await/network call occurs between the second live placement read
        # and this action. The container ID came from the label-validated
        # preflight, and only explicit CLI opt-in reaches this function.
        stop_attempted = True
        docker_container_action("stop", target_container)
        stop_succeeded = True
        # The POST may still be blocked while the worker is being stopped;
        # only consume its first-page response after the fault is injected.
        accepted = _finish_background_submission(
            accepted, join_timeout_seconds=max(query_timeout_seconds, 60.0) + 5.0
        )
        rows, final_page, columns = _collect_result_pages(
            base_url, query_id, accepted, token,
            timeout_seconds=query_timeout_seconds,
            max_rows=max_rows,
            poll_interval_seconds=poll_interval_seconds,
        )
        record = _query_state(base_url, query_id, token)
        recovery = record.get("recovery") or {}
        recovery_confirmed = (
            target_worker in (recovery.get("lost_workers") or [])
            and bool(recovery.get("stage_retries") or [])
        )
        main_query = {
            "query_id": query_id,
            "state": (record.get("state") or (final_page.get("stats") or {}).get("state")),
            "exact_rows": rows == expected_rows,
            "exact_schema": _schemas_match(columns, expected_columns),
            "columns": columns,
            "row_count": len(rows),
            "recovery_confirmed": recovery_confirmed,
            "retry_count": len(recovery.get("stage_retries") or []),
            "lost_workers": recovery.get("lost_workers") or [],
            "stage_retries": recovery.get("stage_retries") or [],
        }
        if not main_query["exact_rows"]:
            failure = "Faulted query result did not match the exact expected rows"
        elif not main_query["exact_schema"]:
            failure = "Faulted query result schema did not match the exact expected schema"
        elif not recovery_confirmed:
            failure = "Query finished but the API did not confirm target-worker loss and a stage retry"
        elif str(main_query["state"]).upper() != "FINISHED":
            failure = "Faulted query did not finish successfully"
    except GateRefused as error:
        failure = str(error)
        if isinstance(error, EngineQueryFailure):
            engine_error = error.details
        if accepted:
            cancellation_requested = True
            cancellation_confirmed = _cancel_query(base_url, accepted["id"], token)
    finally:
        # Discovery may fail before `accepted` is assigned.  In the normal
        # path `_finish_background_submission` has already joined it; this is
        # intentionally idempotent and covers every exception path.
        if accepted and accepted.get("_submit_thread"):
            try:
                _finish_background_submission(accepted)
            except GateRefused as error:
                failure = failure or str(error)
        if stop_attempted:
            # Start the exact previously inspected container even if `stop`
            # itself raised: it may have stopped before Docker reported an
            # error. This recovery action is unconditional after an attempt.
            try:
                docker_container_action("start", target_container)
                restarted = True
            except GateRefused as error:
                failure = failure or str(error)
            post_restart_workers = _wait_worker_healthy(
                base_url, target_worker, token,
                timeout_seconds=restart_wait_seconds,
                poll_interval_seconds=poll_interval_seconds,
            )
            worker_healthy_after_restart = post_restart_workers is not None
            if not worker_healthy_after_restart:
                failure = failure or "Selected worker did not return to healthy compatible state"

    # The post-fault probe is deliberately after the restart attempt, even if
    # the long query failed; it checks whether the cluster serves work again.
    try:
        probe = _run_normal_query(
            base_url, probe_sql, probe_expected_rows, probe_expected_columns, token,
            user=user, catalog=catalog, schema=schema,
            timeout_seconds=query_timeout_seconds,
            max_rows=max_rows,
            poll_interval_seconds=poll_interval_seconds,
        )
        if not probe["exact_rows"]:
            failure = failure or "Post-fault probe result did not match the exact expected rows"
        elif not probe["exact_schema"]:
            failure = failure or "Post-fault probe schema did not match the exact expected schema"
    except GateRefused as error:
        failure = failure or f"Post-fault probe failed: {error}"
        if engine_error is None and isinstance(error, EngineQueryFailure):
            engine_error = error.details

    if runtime_sampler:
        try:
            runtime_evidence = runtime_sampler.stop()
            if runtime_evidence["sampling_error"]:
                failure = failure or "Runtime filesystem sampling failed"
            elif runtime_evidence["retained_files"]:
                failure = failure or "Exchange or spill files remained after worker recovery"
        except (GateRefused, OSError) as error:
            failure = failure or f"Runtime cleanup evidence failed: {type(error).__name__}"

    return {
        "result": "passed" if failure is None and stop_succeeded else "failed",
        "reason": failure,
        "engine_error": engine_error,
        "worker_stopped": stop_succeeded,
        "worker_restarted": restarted,
        "worker_healthy_after_restart": worker_healthy_after_restart,
        "post_restart_workers": post_restart_workers,
        "target_worker": target_worker,
        "task_id": selected_task.get("task_id") if selected_task else None,
        "query": main_query,
        "probe": probe,
        "cancellation_requested": cancellation_requested,
        "cancellation_confirmed": cancellation_confirmed,
        "cleanup_complete": (
            (not stop_attempted or (restarted and worker_healthy_after_restart))
            and (runtime_evidence is None or (
                runtime_evidence["retained_files"] == 0
                and runtime_evidence["retained_bytes"] == 0
                and runtime_evidence["sampling_error"] is None
            ))
        ),
        "runtime_evidence": runtime_evidence,
    }


def _hash_rows(rows: list[Any]) -> str:
    encoded = json.dumps(rows, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(encoded.encode("utf-8")).hexdigest()


def _write_report(report: dict[str, Any], path: Path | None) -> None:
    encoded = json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False)
    print(encoded)
    if path:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(encoded + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--url",
        default=worker_loss_default_url(),
        help="Loopback coordinator origin (default: KAVEON_WORKER_LOSS_URL or the configured isolated port)",
    )
    parser.add_argument(
        "--compose-file",
        type=Path,
        required=True,
        help="The dedicated worker-loss isolated Compose file",
    )
    parser.add_argument(
        "--compose-project",
        required=True,
        help="Unique Compose project name for an isolated topology; requires --compose-file",
    )
    parser.add_argument("--target-worker", choices=("worker-1", "worker-2"), required=True)
    parser.add_argument(
        "--expected-image-id",
        type=_expected_image_id_argument,
        required=True,
        help="Immutable Engine image ID (sha256: followed by 64 lowercase hex digits); coordinator and both workers must match",
    )
    parser.add_argument("--sql", required=True, help="One read-only long-running SELECT/WITH query")
    parser.add_argument("--expected-rows", required=True, help="JSON array of exact expected result rows")
    parser.add_argument(
        "--expected-columns", required=True,
        help="JSON columns with name/type; optional typeSignature requires an exact signature match",
    )
    parser.add_argument("--probe-sql", required=True, help="One read-only post-fault query")
    parser.add_argument("--probe-expected-rows", required=True, help="JSON array of exact post-fault expected rows")
    parser.add_argument(
        "--probe-expected-columns", required=True,
        help="Post-fault JSON columns with name/type; optional typeSignature requires an exact match",
    )
    parser.add_argument("--user", default="worker-loss-qualification")
    parser.add_argument("--catalog")
    parser.add_argument("--schema")
    parser.add_argument("--task-wait-seconds", type=float, default=DEFAULT_TASK_WAIT_SECONDS)
    parser.add_argument("--query-timeout-seconds", type=float, default=DEFAULT_TIMEOUT_SECONDS)
    parser.add_argument("--restart-wait-seconds", type=float, default=DEFAULT_RESTART_WAIT_SECONDS)
    parser.add_argument("--poll-interval-seconds", type=float, default=0.5)
    parser.add_argument("--max-result-rows", type=int, default=DEFAULT_MAX_RESULT_ROWS)
    parser.add_argument("--confirm-worker-loss", action="store_true", help="Explicit opt-in to stop one validated worker")
    parser.add_argument("--report", type=Path, help="Optional sanitized JSON evidence path")
    args = parser.parse_args(argv)

    if not args.confirm_worker_loss:
        parser.error("no action taken: add --confirm-worker-loss to opt in")
    try:
        if args.compose_file.resolve() != ISOLATED_COMPOSE_FILE.resolve():
            raise GateRefused("Worker-loss gate may use only the dedicated isolated Compose file")
        if args.compose_project != ISOLATED_COMPOSE_PROJECT:
            raise GateRefused(
                f"Worker-loss gate may use only the isolated project {ISOLATED_COMPOSE_PROJECT!r}"
            )
        sql = validate_read_only_sql(args.sql)
        probe_sql = validate_read_only_sql(args.probe_sql)
        expected_rows = json.loads(args.expected_rows)
        expected_columns = json.loads(args.expected_columns)
        probe_expected_rows = json.loads(args.probe_expected_rows)
        probe_expected_columns = json.loads(args.probe_expected_columns)
        if (
            not isinstance(expected_rows, list)
            or not isinstance(probe_expected_rows, list)
            or not _valid_expected_schema(expected_columns)
            or not _valid_expected_schema(probe_expected_columns)
        ):
            raise GateRefused(
                "Expected rows must be arrays and schemas must contain name/type strings; "
                "typeSignature is optional but must be an object when supplied"
            )
        if args.task_wait_seconds <= 0 or args.query_timeout_seconds <= 0 or args.restart_wait_seconds <= 0:
            raise GateRefused("All timeouts must be positive")
        if args.poll_interval_seconds <= 0 or args.max_result_rows <= 0:
            raise GateRefused("Poll interval and maximum result rows must be positive")
        _origin(args.url, loopback_only=True)
        token = os.environ.get("KAVEON_TOKEN")
        topology = preflight_topology(
            args.url,
            args.target_worker,
            token,
            args.expected_image_id,
            compose_file=args.compose_file,
            project_name=args.compose_project,
            runtime_root=DEFAULT_RUNTIME_ROOT,
        )
        runtime_baseline = assert_runtime_roots_clean()
        outcome = execute_worker_loss(
            base_url=args.url,
            sql=sql,
            expected_rows=expected_rows,
            expected_columns=expected_columns,
            probe_sql=probe_sql,
            probe_expected_rows=probe_expected_rows,
            probe_expected_columns=probe_expected_columns,
            target_worker=args.target_worker,
            target_container=topology["containers"][args.target_worker],
            token=token,
            user=args.user,
            catalog=args.catalog,
            schema=args.schema,
            task_wait_seconds=args.task_wait_seconds,
            query_timeout_seconds=args.query_timeout_seconds,
            restart_wait_seconds=args.restart_wait_seconds,
            poll_interval_seconds=args.poll_interval_seconds,
            max_rows=args.max_result_rows,
            runtime_root=DEFAULT_RUNTIME_ROOT,
        )
        report = {
            "schema_version": 3,
            "qualification": "local Docker worker-loss recovery",
            "result": outcome["result"],
            "reason": outcome["reason"],
            "engine_error": outcome["engine_error"],
            "target_worker": outcome["target_worker"],
            "engine_image_id": topology["engine_image_id"],
            "query_id": outcome["query"].get("query_id"),
            "task_id": outcome["task_id"],
            "query_sha256": hashlib.sha256(sql.encode("utf-8")).hexdigest(),
            "expected_rows_sha256": _hash_rows(expected_rows),
            "expected_columns_sha256": _hash_rows(expected_columns),
            "probe_query_sha256": hashlib.sha256(probe_sql.encode("utf-8")).hexdigest(),
            "probe_expected_rows_sha256": _hash_rows(probe_expected_rows),
            "probe_expected_columns_sha256": _hash_rows(probe_expected_columns),
            "worker_stopped": outcome["worker_stopped"],
            "worker_restarted": outcome["worker_restarted"],
            "worker_healthy_after_restart": outcome["worker_healthy_after_restart"],
            "post_restart_workers": outcome["post_restart_workers"],
            "cancellation_requested": outcome["cancellation_requested"],
            "cancellation_confirmed": outcome["cancellation_confirmed"],
            "cleanup_complete": outcome["cleanup_complete"],
            "runtime_baseline": runtime_baseline,
            "runtime_cleanup": outcome["runtime_evidence"],
            "spill_observed": (
                outcome["runtime_evidence"]["spill_observed"]
                if outcome["runtime_evidence"] is not None else False
            ),
            "retained_exchange_files": (
                sum(
                    entry["files"]
                    for key, entry in outcome["runtime_evidence"]["roots"].items()
                    if key.endswith(".exchange")
                )
                if outcome["runtime_evidence"] is not None else None
            ),
            "retained_spill_files": (
                sum(
                    entry["files"]
                    for key, entry in outcome["runtime_evidence"]["roots"].items()
                    if key.endswith(".spill")
                )
                if outcome["runtime_evidence"] is not None else None
            ),
            "resource_limits": topology["resource_limits"],
            "resource_limits_enforced": topology["resource_limits_enforced"],
            "runtime_mounts_verified": topology["runtime_mounts_verified"],
            "query": outcome["query"],
            "probe": outcome["probe"],
        }
        _write_report(report, args.report)
        return 0 if outcome["result"] == "passed" else 1
    except (GateRefused, json.JSONDecodeError, OSError, subprocess.SubprocessError) as error:
        print(f"PREFLIGHT/QUALIFICATION FAILED SAFELY: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
