"""Mock-only tests for the opt-in Docker worker-loss qualification gate."""

from __future__ import annotations

import tempfile
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from engine.qualification import docker_worker_loss as gate


EXPECTED_IMAGE_ID = "sha256:" + "a" * 64


class ReadOnlySqlTests(unittest.TestCase):
    def test_accepts_explicit_select_and_with(self):
        self.assertEqual(gate.validate_read_only_sql(" SELECT 1; "), "SELECT 1")
        self.assertEqual(gate.validate_read_only_sql("WITH x AS (SELECT 1) SELECT * FROM x"),
                         "WITH x AS (SELECT 1) SELECT * FROM x")

    def test_rejects_mutations_comments_and_multiple_statements(self):
        for sql in ("DELETE FROM t", "SELECT 1; DROP TABLE t", "-- comment\nSELECT 1", "CALL f()"):
            with self.subTest(sql=sql), self.assertRaises(gate.GateRefused):
                gate.validate_read_only_sql(sql)


class EndpointAndTaskTests(unittest.TestCase):
    def test_submit_discovery_preserves_terminal_engine_error(self):
        terminal = {
            "id": "q-failed",
            "state": "FAILED",
            "code": "DISTRIBUTED_EXECUTION_ERROR",
            "error": {
                "errorCode": 65536,
                "errorName": "GENERIC_INTERNAL_ERROR",
                "errorType": "INTERNAL_ERROR",
                "message": "worker exchange upload returned HTTP 507",
            },
        }

        class InlineThread:
            def __init__(self, target, name):
                self.target = target

            def start(self):
                self.target()

            def join(self, timeout=None):
                return None

            def is_alive(self):
                return False

        with (
            mock.patch.object(gate.threading, "Thread", InlineThread),
            mock.patch.object(gate, "_submit_query", return_value=terminal) as submit,
            mock.patch.object(
                gate, "_discover_submitted_query",
                side_effect=gate.GateRefused("No fresh active query-history record appeared"),
            ),
            self.assertRaisesRegex(
                gate.GateRefused,
                r"state FAILED \(code=DISTRIBUTED_EXECUTION_ERROR, name=GENERIC_INTERNAL_ERROR, "
                r"errorCode=65536, type=INTERNAL_ERROR\): worker exchange upload returned HTTP 507",
            ),
        ):
            gate._submit_query_with_live_discovery(
                "http://127.0.0.1:8080", "SELECT 1", None,
                user="test", catalog=None, schema=None,
                discovery_timeout_seconds=0.1, statement_timeout_seconds=900.0,
                poll_interval_seconds=0.01,
            )
        self.assertEqual(submit.call_args.kwargs["timeout_seconds"], 900.0)

    @mock.patch.object(gate, "_request_json")
    def test_discovery_requires_fresh_sql_owner_and_active_state(self, request):
        request.side_effect = [
            {"queries": [
                {"id": "old", "sql": "SELECT 1", "submitted_at_ms": 9_999,
                 "state": "RUNNING", "context": {"user": "test"}},
                {"id": "wrong-user", "sql": "SELECT 1", "submitted_at_ms": 20_001,
                 "state": "RUNNING", "context": {"user": "other"}},
                {"id": "finished", "sql": "SELECT 1", "submitted_at_ms": 20_002,
                 "state": "FINISHED", "context": {"user": "test"}},
            ]},
            {"queries": [{"id": "live", "sql": "SELECT 1", "submitted_at_ms": 20_003,
                           "state": "RUNNING", "context": {"user": "test"}}]},
        ]
        result = gate._discover_submitted_query(
            "http://127.0.0.1:8080", "SELECT 1", "test", None,
            submitted_after_ms=20_000, timeout_seconds=1,
            poll_interval_seconds=0.001,
        )
        self.assertEqual(result, "live")

    def test_finish_background_submission_joins_and_rejects_mismatched_response(self):
        thread = mock.Mock()
        thread.is_alive.return_value = False
        accepted = {
            "id": "discovered",
            "_submit_thread": thread,
            "_submit_result": {"response": {"id": "different"}},
            "_submit_error": [],
        }
        with self.assertRaisesRegex(gate.GateRefused, "did not match"):
            gate._finish_background_submission(accepted)
        thread.join.assert_called_once_with(timeout=5.0)

    def test_next_uri_must_remain_on_same_origin_and_query_route(self):
        with self.assertRaises(gate.GateRefused):
            gate._safe_next_url("http://127.0.0.1:8080", "http://example.com/steal", "q1")
        with self.assertRaises(gate.GateRefused):
            gate._safe_next_url("http://127.0.0.1:8080", "/v1/query/q1/tasks", "q1")
        self.assertEqual(
            gate._safe_next_url("http://127.0.0.1:8080", "/v1/trino/query/q1/results/1", "q1"),
            "http://127.0.0.1:8080/v1/trino/query/q1/results/1",
        )

    @mock.patch.object(gate, "_request_json")
    def test_live_tasks_reject_wrong_query_and_incomplete_contract(self, request):
        request.return_value = {"query_id": "other", "tasks": []}
        with self.assertRaises(gate.GateRefused):
            gate._live_tasks("http://127.0.0.1:8080", "q1", None)
        request.return_value = {
            "query_id": "q1",
            "tasks": [{"query_id": "q1", "task_id": "t1", "state": "RUNNING"}],
        }
        with self.assertRaises(gate.GateRefused):
            gate._live_tasks("http://127.0.0.1:8080", "q1", None)

    @mock.patch.object(gate, "_live_tasks")
    @mock.patch.object(gate, "_query_state")
    def test_target_task_is_rechecked_on_exact_worker_before_return(self, status, tasks):
        status.return_value = {"state": "RUNNING"}
        placement = {"query_id": "q1", "task_id": "task-7", "worker_node": "worker-2", "state": "RUNNING"}
        tasks.side_effect = [[placement], [placement]]
        result = gate.wait_for_target_task(
            "http://127.0.0.1:8080", "q1", "worker-2", None,
            timeout_seconds=1, poll_interval_seconds=0.1, sleep=lambda _: None,
            monotonic=iter([0.0, 0.0]).__next__,
        )
        self.assertEqual(result["task_id"], "task-7")
        self.assertEqual(tasks.call_count, 2)

    @mock.patch.object(gate, "_live_tasks")
    @mock.patch.object(gate, "_query_state")
    def test_target_task_refuses_if_query_finishes_before_confirmation(self, status, tasks):
        status.side_effect = [{"state": "RUNNING"}, {"state": "FINISHED"}]
        tasks.return_value = [{
            "query_id": "q1", "task_id": "task-7", "worker_node": "worker-2", "state": "RUNNING",
        }]
        with self.assertRaises(gate.GateRefused):
            gate.wait_for_target_task(
                "http://127.0.0.1:8080", "q1", "worker-2", None,
                timeout_seconds=1, poll_interval_seconds=0.1, sleep=lambda _: None,
                monotonic=iter([0.0, 0.0]).__next__,
            )

    @mock.patch.object(gate, "_live_tasks")
    @mock.patch.object(gate, "_query_state")
    def test_queued_query_is_not_a_valid_fault_injection_window(self, status, tasks):
        status.return_value = {"state": "QUEUED"}
        tasks.return_value = [{
            "query_id": "q1", "task_id": "task-7", "worker_node": "worker-2", "state": "RUNNING",
        }]
        with self.assertRaises(gate.GateRefused):
            gate.wait_for_target_task(
                "http://127.0.0.1:8080", "q1", "worker-2", None,
                timeout_seconds=1, poll_interval_seconds=0.1, sleep=lambda _: None,
                monotonic=iter([0.0, 2.0]).__next__,
            )
        tasks.assert_not_called()


class ResultPageTests(unittest.TestCase):
    def test_engine_schema_signature_is_accepted_for_manifest_shorthand(self):
        actual = [{
            "name": "rows",
            "type": "bigint",
            "typeSignature": {"arguments": [], "rawType": "bigint"},
        }]
        expected = [{"name": "rows", "type": "BIGINT"}]
        self.assertTrue(gate._schemas_match(actual, expected))
        self.assertTrue(gate._valid_expected_schema(expected))
        self.assertFalse(gate._valid_expected_schema([{"name": "rows"}]))
        self.assertFalse(gate._valid_expected_schema([{"name": "rows", "type": "bigint", "typeSignature": None}]))

    def test_explicit_type_signature_is_compared_strictly(self):
        actual = [{
            "name": "amount",
            "type": "decimal(12, 2)",
            "typeSignature": {
                "arguments": [
                    {"kind": "LONG", "value": 12},
                    {"kind": "LONG", "value": 2},
                ],
                "rawType": "decimal",
            },
        }]
        expected = [{
            "name": "amount",
            "type": "DECIMAL(12, 2)",
            "typeSignature": {
                "arguments": [
                    {"kind": "LONG", "value": 12},
                    {"kind": "LONG", "value": 2},
                ],
                "rawType": "decimal",
            },
        }]
        self.assertTrue(gate._schemas_match(actual, expected))
        expected[0]["typeSignature"]["arguments"][0]["value"] = 13
        self.assertFalse(gate._schemas_match(actual, expected))

    def test_engine_error_status_code_and_message_are_not_hidden_by_missing_schema(self):
        page = {
            "state": "FAILED",
            "code": "DISTRIBUTED_EXECUTION_ERROR",
            "error": {
                "errorCode": 65536,
                "errorName": "GENERIC_INTERNAL_ERROR",
                "errorType": "INTERNAL_ERROR",
                "message": "worker exchange upload returned HTTP 507",
            },
        }
        with self.assertRaisesRegex(
            gate.EngineQueryFailure,
            r"state FAILED \(code=DISTRIBUTED_EXECUTION_ERROR, name=GENERIC_INTERNAL_ERROR, "
            r"errorCode=65536, type=INTERNAL_ERROR\): worker exchange upload returned HTTP 507",
        ) as raised:
            gate._collect_result_pages(
                "http://127.0.0.1:8080", "q1", page, None,
                timeout_seconds=1, max_rows=10, poll_interval_seconds=0.01,
            )
        self.assertEqual(raised.exception.details["status"], "FAILED")
        self.assertEqual(raised.exception.details["code"], "DISTRIBUTED_EXECUTION_ERROR")
        self.assertEqual(raised.exception.details["error_code"], 65536)
        self.assertEqual(raised.exception.details["message"], "worker exchange upload returned HTTP 507")

    @mock.patch.object(gate, "_request_json")
    def test_terminal_page_must_be_successful_and_finished(self, request):
        for page in (
            {"stats": {"state": "FAILED"}, "error": {"message": "secret details"}},
            {"stats": {"state": "CANCELED"}},
            {"stats": {"state": "RUNNING"}},
        ):
            with self.subTest(page=page), self.assertRaises(gate.GateRefused):
                gate._collect_result_pages(
                    "http://127.0.0.1:8080", "q1", page, None,
                    timeout_seconds=1, max_rows=10, poll_interval_seconds=0.01,
                )
        request.return_value = {"stats": {"state": "FINISHED"}, "columns": [{"name": "x", "type": "bigint"}], "data": [[1]]}
        rows, _, columns = gate._collect_result_pages(
            "http://127.0.0.1:8080", "q1",
            {"stats": {"state": "RUNNING"}, "columns": [{"name": "x", "type": "bigint"}], "nextUri": "/v1/trino/query/q1/results/1"}, None,
            timeout_seconds=1, max_rows=10, poll_interval_seconds=0.01,
        )
        self.assertEqual(rows, [[1]])
        self.assertEqual(columns, [{"name": "x", "type": "bigint"}])

    @mock.patch.object(gate, "_request_json")
    def test_result_schema_is_mandatory(self, request):
        with self.assertRaisesRegex(gate.GateRefused, "valid result schema"):
            gate._collect_result_pages(
                "http://127.0.0.1:8080", "q1", {"stats": {"state": "FINISHED"}, "data": [[1]]}, None,
                timeout_seconds=1, max_rows=10, poll_interval_seconds=0.01,
            )


class TopologySafetyTests(unittest.TestCase):
    @mock.patch.object(gate, "_request_json")
    @mock.patch.object(gate, "inspect_container")
    @mock.patch.object(gate, "docker_compose")
    def test_wrong_compose_checkout_label_refuses_before_api_or_container_actions(
        self, compose, inspect, request,
    ):
        compose.side_effect = ["coordinator\nworker-1\nworker-2", "c1", "w1", "w2"]
        inspect.return_value = {
            "Config": {"Labels": {
                "com.docker.compose.project.working_dir": "D:/other/repo/engine",
                "com.docker.compose.service": "coordinator",
            }},
            "State": {"Running": True},
        }
        with self.assertRaises(gate.GateRefused):
            gate.preflight_topology("http://127.0.0.1:8080", "worker-1", None, EXPECTED_IMAGE_ID)
        request.assert_not_called()
        self.assertEqual(compose.call_count, 4)


    @mock.patch.object(gate, "_request_json")
    @mock.patch.object(gate, "inspect_container")
    @mock.patch.object(gate, "docker_compose")
    def test_root_compose_layout_is_accepted_only_with_root_bound_engine_services(
        self, compose, inspect, request,
    ):
        compose.side_effect = [
            "coordinator\nworker-1\nworker-2", "",
            "api\nengine-coordinator\nengine-worker-1\nengine-worker-2\nstudio",
            "c0", "w1", "w2",
        ]

        def container(service):
            return {
                "Config": {"Labels": {
                    "com.docker.compose.project.working_dir": str(gate.ROOT),
                    "com.docker.compose.service": service,
                }},
                "Image": EXPECTED_IMAGE_ID,
                "State": {"Running": True},
            }

        inspect.side_effect = [
            container("engine-coordinator"),
            container("engine-worker-1"),
            container("engine-worker-2"),
        ]
        request.side_effect = [
            {"status": "ok"},
            {
                "active_workers": 2,
                "compatible_workers": 2,
                "workers": [
                    {"node_id": "worker-1"},
                    {"node_id": "worker-2"},
                ],
            },
        ]

        result = gate.preflight_topology(
            "http://127.0.0.1:8081", "worker-1", None, EXPECTED_IMAGE_ID,
        )

        self.assertEqual(result["layout"], "root-compose")
        self.assertEqual(result["compose_file"], str(gate.ROOT_COMPOSE_FILE))
        self.assertEqual(result["engine_image_id"], EXPECTED_IMAGE_ID)
        self.assertFalse(result["resource_limits_enforced"])
        self.assertEqual(result["resource_limits"]["worker-1"]["memory_bytes"], 0)
        self.assertEqual(result["containers"], {
            "coordinator": "c0", "worker-1": "w1", "worker-2": "w2",
        })
        self.assertEqual(inspect.call_count, 3)
        self.assertEqual(request.call_count, 2)

    @mock.patch.object(gate, "_request_json")
    @mock.patch.object(gate, "inspect_container")
    @mock.patch.object(gate, "docker_compose")
    def test_unrelated_compose_service_sets_refuse_before_inspection_or_api(
        self, compose, inspect, request,
    ):
        compose.side_effect = [
            "coordinator\nworker-1\nworker-2\nextra",
            "api\nengine-coordinator\nengine-worker-1\nengine-worker-2\nstudio\nextra",
        ]

        with self.assertRaises(gate.GateRefused):
            gate.preflight_topology("http://127.0.0.1:8081", "worker-1", None, EXPECTED_IMAGE_ID)

        inspect.assert_not_called()
        request.assert_not_called()
        self.assertEqual(compose.call_count, 2)

    @mock.patch.object(gate, "_request_json")
    @mock.patch.object(gate, "inspect_container")
    @mock.patch.object(gate, "docker_compose")
    def test_root_compose_services_with_unrelated_checkout_label_are_refused(
        self, compose, inspect, request,
    ):
        compose.side_effect = [
            "coordinator\nworker-1\nworker-2", "",
            "api\nengine-coordinator\nengine-worker-1\nengine-worker-2\nstudio",
            "c0", "w1", "w2",
        ]
        inspect.return_value = {
            "Config": {"Labels": {
                "com.docker.compose.project.working_dir": "D:/unrelated/Kaveon",
                "com.docker.compose.service": "engine-coordinator",
            }},
            "Image": EXPECTED_IMAGE_ID,
            "State": {"Running": True},
        }

        with self.assertRaises(gate.GateRefused):
            gate.preflight_topology("http://127.0.0.1:8081", "worker-1", None, EXPECTED_IMAGE_ID)

        request.assert_not_called()
        self.assertEqual(inspect.call_count, 1)

    @mock.patch.object(gate, "_request_json")
    @mock.patch.object(gate, "inspect_container")
    @mock.patch.object(gate, "docker_compose")
    def test_engine_image_id_mismatch_refuses_before_health_or_query(
        self, compose, inspect, request,
    ):
        compose.side_effect = [
            "coordinator\nworker-1\nworker-2", "",
            "api\nengine-coordinator\nengine-worker-1\nengine-worker-2\nstudio",
            "c0", "w1", "w2",
        ]

        def container(service, image_id):
            return {
                "Config": {"Labels": {
                    "com.docker.compose.project.working_dir": str(gate.ROOT),
                    "com.docker.compose.service": service,
                }},
                "Image": image_id,
                "State": {"Running": True},
            }

        inspect.side_effect = [
            container("engine-coordinator", EXPECTED_IMAGE_ID),
            container("engine-worker-1", "sha256:" + "b" * 64),
            container("engine-worker-2", EXPECTED_IMAGE_ID),
        ]

        with self.assertRaisesRegex(gate.GateRefused, "image ID does not match"):
            gate.preflight_topology("http://127.0.0.1:8081", "worker-1", None, EXPECTED_IMAGE_ID)

        self.assertEqual(inspect.call_count, 2)
        request.assert_not_called()

    @mock.patch.object(gate, "_request_json")
    @mock.patch.object(gate, "inspect_container")
    @mock.patch.object(gate, "docker_compose")
    def test_missing_engine_image_id_refuses_before_health_or_query(
        self, compose, inspect, request,
    ):
        compose.side_effect = [
            "coordinator\nworker-1\nworker-2", "",
            "api\nengine-coordinator\nengine-worker-1\nengine-worker-2\nstudio",
            "c0", "w1", "w2",
        ]
        inspect.return_value = {
            "Config": {"Labels": {
                "com.docker.compose.project.working_dir": str(gate.ROOT),
                "com.docker.compose.service": "engine-coordinator",
            }},
            "State": {"Running": True},
        }

        with self.assertRaisesRegex(gate.GateRefused, "image ID does not match"):
            gate.preflight_topology("http://127.0.0.1:8081", "worker-1", None, EXPECTED_IMAGE_ID)

        inspect.assert_called_once()
        request.assert_not_called()

    @mock.patch.object(gate, "docker_compose")
    def test_malformed_expected_image_id_refuses_before_compose(self, compose):
        with self.assertRaises(gate.GateRefused):
            gate.preflight_topology("http://127.0.0.1:8081", "worker-1", None, "latest")
        compose.assert_not_called()


class EntrypointSafetyTests(unittest.TestCase):
    @mock.patch.object(gate, "preflight_topology")
    def test_entrypoint_refuses_non_isolated_compose_before_any_docker_preflight(self, preflight):
        args = [
            "--compose-file", str(gate.ROOT_COMPOSE_FILE),
            "--compose-project", gate.ISOLATED_COMPOSE_PROJECT,
            "--target-worker", "worker-1",
            "--expected-image-id", EXPECTED_IMAGE_ID,
            "--sql", "SELECT 1",
            "--expected-rows", "[[1]]",
            "--expected-columns", '[{"name":"x","type":"bigint"}]',
            "--probe-sql", "SELECT 1",
            "--probe-expected-rows", "[[1]]",
            "--probe-expected-columns", '[{"name":"x","type":"bigint"}]',
            "--confirm-worker-loss",
        ]
        with mock.patch("sys.stderr"):
            self.assertEqual(gate.main(args), 2)
        preflight.assert_not_called()


class IsolatedRootTests(unittest.TestCase):
    def test_default_root_is_shared_worker_loss_parent(self):
        with mock.patch.dict(gate.os.environ, {}, clear=False):
            gate.os.environ.pop("KAVEON_WORKER_LOSS_ROOT", None)
            self.assertEqual(gate.isolated_root(), gate.ISOLATED_ROOT_PARENT)

    def test_relative_root_matches_compose_file_path_resolution(self):
        relative = "../../tmp/worker-loss-isolated/run-current-test"
        expected = gate.ISOLATED_ROOT_PARENT / "run-current-test"
        with mock.patch.dict(gate.os.environ, {"KAVEON_WORKER_LOSS_ROOT": relative}):
            self.assertEqual(gate.isolated_root(), expected)

    def test_absolute_child_root_is_accepted_and_outside_root_is_rejected(self):
        child = gate.ISOLATED_ROOT_PARENT / "run-current-test"
        with mock.patch.dict(gate.os.environ, {"KAVEON_WORKER_LOSS_ROOT": str(child)}):
            self.assertEqual(gate.isolated_root(), child)
        outside = gate.ROOT / "tmp" / "another-qualification"
        with mock.patch.dict(gate.os.environ, {"KAVEON_WORKER_LOSS_ROOT": str(outside)}):
            with self.assertRaisesRegex(ValueError, "unique subdirectory"):
                gate.isolated_root()


class RuntimeEvidenceTests(unittest.TestCase):
    def _runtime_root(self):
        base = gate.ROOT / "tmp" / "worker-loss-isolated"
        base.mkdir(parents=True, exist_ok=True)
        return tempfile.TemporaryDirectory(dir=base, prefix="worker-loss-runtime-test-")

    def test_runtime_roots_must_be_clean_before_injection(self):
        with self._runtime_root() as temporary:
            root = Path(temporary)
            baseline = gate.assert_runtime_roots_clean(root)
            self.assertEqual(baseline["entries"], 0)
            self.assertEqual(baseline["directory_entries"], 0)
            spill = gate.runtime_roots(root)["worker-1"]["spill"]
            (spill / "leftover.arrow").write_bytes(b"old run")
            with self.assertRaisesRegex(gate.GateRefused, "not clean"):
                gate.assert_runtime_roots_clean(root)

    def test_clean_preflight_accepts_nested_empty_directories_and_reports_them(self):
        with self._runtime_root() as temporary:
            root = Path(temporary)
            exchange = gate.runtime_roots(root)["worker-1"]["exchange"]
            (exchange / "query-123" / "partition-0").mkdir(parents=True)

            baseline = gate.assert_runtime_roots_clean(root)

            self.assertEqual(baseline["retained_files"], 0)
            self.assertEqual(baseline["retained_bytes"], 0)
            self.assertEqual(baseline["directory_entries"], 2)
            self.assertEqual(baseline["roots"]["worker-1.exchange"]["directory_entries"], 2)

    def test_runtime_snapshot_refuses_special_entries(self):
        with self._runtime_root() as temporary:
            root = Path(temporary)
            spill = gate.runtime_roots(root)["worker-1"]["spill"]
            spill.mkdir(parents=True)
            special = spill / "special-entry"
            special.write_bytes(b"placeholder")
            original_lstat = type(special).lstat
            fifo_mode = 0o010000

            def lstat_with_fifo(path):
                if path == special:
                    return SimpleNamespace(st_mode=fifo_mode | 0o600)
                return original_lstat(path)

            with mock.patch.object(type(special), "lstat", autospec=True, side_effect=lstat_with_fifo):
                with self.assertRaisesRegex(gate.GateRefused, "special filesystem entry"):
                    gate.assert_runtime_roots_clean(root)

    def test_runtime_snapshot_ignores_entry_removed_during_enumeration(self):
        with self._runtime_root() as temporary:
            root = Path(temporary)
            exchange = gate.runtime_roots(root)["worker-1"]["exchange"]
            exchange.mkdir(parents=True)
            vanishing = exchange / "removed-by-concurrent-cleanup.chunk"
            vanishing.write_bytes(b"temporary")
            original_lstat = type(vanishing).lstat

            def lstat_after_unlink(path):
                if path == vanishing:
                    raise FileNotFoundError(path)
                return original_lstat(path)

            with mock.patch.object(type(vanishing), "lstat", autospec=True, side_effect=lstat_after_unlink):
                snapshot = gate._runtime_snapshot(root)

            self.assertEqual(snapshot["retained_files"], 0)
            self.assertEqual(snapshot["retained_bytes"], 0)
            self.assertEqual(snapshot["entries"], 0)

    def test_sampler_records_observed_spill_and_zero_retained_files(self):
        with self._runtime_root() as temporary:
            root = Path(temporary)
            gate.assert_runtime_roots_clean(root)
            exchange = gate.runtime_roots(root)["coordinator"]["exchange"]
            spill = gate.runtime_roots(root)["worker-2"]["spill"]
            exchange_run = exchange / "query-123"
            spill_run = spill / "query-456"
            exchange_run.mkdir()
            spill_run.mkdir()
            sampler = gate.RuntimeEvidenceSampler(root, interval_seconds=0.01)
            sampler.start()
            (exchange_run / "chunk.arrow").write_bytes(b"exchange")
            (spill_run / "run.arrow").write_bytes(b"spill")
            time.sleep(0.08)
            (exchange_run / "chunk.arrow").unlink()
            (spill_run / "run.arrow").unlink()
            evidence = sampler.stop()
            self.assertTrue(evidence["exchange_observed"])
            self.assertTrue(evidence["spill_observed"])
            self.assertEqual(evidence["retained_files"], 0)
            self.assertEqual(evidence["retained_bytes"], 0)
            self.assertEqual(evidence["directory_entries"], 2)
            self.assertGreaterEqual(evidence["peak_directory_entries"], 2)
            self.assertIsNone(evidence["sampling_error"])

    def test_mount_validation_binds_each_node_to_its_own_roots(self):
        with self._runtime_root() as temporary:
            root = Path(temporary)
            expected = gate.runtime_roots(root)["worker-1"]
            mounts = [
                {"Destination": "/var/lib/kaveon/exchange", "Source": str(expected["exchange"])},
                {"Destination": "/var/lib/kaveon/spill", "Source": str(expected["spill"])},
            ]
            result = gate._validate_runtime_mounts({"Mounts": mounts}, "worker-1", root)
            self.assertEqual(result["exchange"], str(expected["exchange"].resolve()))
            mounts[0]["Source"] = str(gate.runtime_roots(root)["worker-2"]["exchange"])
            with self.assertRaisesRegex(gate.GateRefused, "dedicated qualification root"):
                gate._validate_runtime_mounts({"Mounts": mounts}, "worker-1", root)

    @mock.patch.object(gate, "_request_json")
    def test_restarted_worker_evidence_records_exact_live_worker_count(self, request):
        request.return_value = {
            "active_workers": 2,
            "compatible_workers": 2,
            "workers": [{"node_id": "worker-1"}, {"node_id": "worker-2"}],
        }
        evidence = gate._wait_worker_healthy(
            "http://127.0.0.1:8080", "worker-1", None,
            timeout_seconds=1, poll_interval_seconds=0.01,
        )
        self.assertEqual(evidence["active_workers"], 2)
        self.assertEqual(evidence["compatible_workers"], 2)
        self.assertEqual(evidence["worker_ids"], ["worker-1", "worker-2"])


class WorkerLifecycleTests(unittest.TestCase):
    def _run(self, collect_side_effect=None, actual_columns=None, expected_columns=None,
             runtime_evidence=None):
        expected = [["ok", 1]]
        columns = [{"name": "region", "type": "varchar"}, {"name": "n", "type": "bigint"}]
        actual_columns = columns if actual_columns is None else actual_columns
        expected_columns = columns if expected_columns is None else expected_columns
        patches = [
            mock.patch.object(gate, "_submit_query_with_live_discovery", return_value={"id": "q1", "stats": {"state": "RUNNING"}}),
            mock.patch.object(gate, "wait_for_target_task", return_value={"task_id": "t1"}),
            mock.patch.object(gate, "docker_container_action"),
            mock.patch.object(gate, "_collect_result_pages", return_value=(expected, {"stats": {"state": "FINISHED"}}, actual_columns)),
            mock.patch.object(gate, "_query_state", return_value={
                "state": "FINISHED", "recovery": {"lost_workers": ["worker-1"], "stage_retries": ["stage-2"]},
            }),
            mock.patch.object(gate, "_wait_worker_healthy", return_value=True),
            mock.patch.object(gate, "_run_normal_query", return_value={"query_id": "q2", "exact_rows": True, "exact_schema": True}),
            mock.patch.object(gate, "_cancel_query"),
        ]
        runtime_root = None
        if runtime_evidence is not None:
            runtime_root = gate.ROOT / "tmp" / "worker-loss-runtime-mocked"
            sampler = mock.Mock()
            sampler.stop.return_value = runtime_evidence
            patches.append(mock.patch.object(gate, "RuntimeEvidenceSampler", return_value=sampler))
        entered = [patch.start() for patch in patches]
        try:
            collector = entered[3]
            if collect_side_effect is not None:
                collector.side_effect = collect_side_effect
            result = gate.execute_worker_loss(
                base_url="http://127.0.0.1:8080", sql="SELECT 1", expected_rows=expected,
                expected_columns=expected_columns,
                probe_sql="SELECT 1", probe_expected_rows=expected, target_worker="worker-1",
                probe_expected_columns=expected_columns,
                target_container="validated-id", token=None, user="test", catalog=None, schema=None,
                task_wait_seconds=1, query_timeout_seconds=1, restart_wait_seconds=1,
                poll_interval_seconds=0.01, max_rows=10, runtime_root=runtime_root,
            )
            return result, entered[2]
        finally:
            for patch in reversed(patches):
                patch.stop()

    def test_success_stops_restarts_and_requires_exact_recovery_and_probe(self):
        result, actions = self._run()
        self.assertEqual(result["result"], "passed")
        self.assertEqual([call.args[0] for call in actions.call_args_list], ["stop", "start"])
        self.assertTrue(result["worker_healthy_after_restart"])
        self.assertTrue(result["query"]["recovery_confirmed"])
        self.assertTrue(result["query"]["exact_schema"])
        self.assertTrue(result["cleanup_complete"])

    def test_schema_mismatch_fails_even_when_rows_match(self):
        actual_columns = [{"name": "region", "type": "varchar"}, {"name": "n", "type": "bigint"}]
        expected_columns = [{"name": "region", "type": "varchar(20)"}, {"name": "n", "type": "bigint"}]
        result, _ = self._run(actual_columns=actual_columns, expected_columns=expected_columns)
        self.assertEqual(result["result"], "failed")
        self.assertIn("schema", result["reason"])

    def test_query_failure_after_stop_still_restarts_worker_and_runs_probe(self):
        result, actions = self._run(gate.GateRefused("simulated result failure"))
        self.assertEqual(result["result"], "failed")
        self.assertEqual([call.args[0] for call in actions.call_args_list], ["stop", "start"])
        self.assertTrue(result["worker_restarted"])
        self.assertTrue(result["probe"]["exact_rows"])

    def test_terminal_engine_failure_is_retained_in_structured_evidence(self):
        failure = gate.EngineQueryFailure({
            "state": "FAILED",
            "code": "DISTRIBUTED_EXECUTION_ERROR",
            "error": {
                "errorCode": 65536,
                "errorName": "GENERIC_INTERNAL_ERROR",
                "errorType": "INTERNAL_ERROR",
                "message": "worker exchange upload returned HTTP 507",
            },
        })
        result, _ = self._run(collect_side_effect=failure)
        self.assertEqual(result["result"], "failed")
        self.assertEqual(result["engine_error"]["status"], "FAILED")
        self.assertEqual(result["engine_error"]["code"], "DISTRIBUTED_EXECUTION_ERROR")
        self.assertEqual(result["engine_error"]["error_code"], 65536)
        self.assertEqual(result["engine_error"]["message"], "worker exchange upload returned HTTP 507")

    def test_retained_runtime_files_fail_cleanup_even_when_query_recovers(self):
        evidence = {
            "roots": {}, "retained_files": 1, "retained_bytes": 8, "entries": 1,
            "spill_observed": False, "exchange_observed": True,
            "peak_files": {"exchange": 1, "spill": 0}, "sampling_error": None,
        }
        result, _ = self._run(runtime_evidence=evidence)
        self.assertEqual(result["result"], "failed")
        self.assertFalse(result["cleanup_complete"])
        self.assertFalse(result["runtime_evidence"]["spill_observed"])


if __name__ == "__main__":
    unittest.main()
