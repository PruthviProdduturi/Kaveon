"""Unit tests for deterministic, pre-Docker worker-loss fixture setup."""

from __future__ import annotations

import json
from pathlib import Path
import socket
import tempfile
import unittest
from unittest import mock

from engine.qualification import docker_worker_loss as gate
from engine.qualification import worker_loss_fixture as fixture


class WorkerLossFixtureTests(unittest.TestCase):
    def test_occupied_port_is_rejected_before_fixture_or_docker_action(self):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
            with tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "lake"
                with (
                    mock.patch.object(fixture, "materialize") as materialize,
                    mock.patch.object(gate, "docker_compose") as docker_compose,
                ):
                    self.assertEqual(
                        fixture.main(["--port", str(port), "--output", str(output)]),
                        2,
                    )
                materialize.assert_not_called()
                docker_compose.assert_not_called()
                self.assertFalse(output.exists())

    def test_fixture_manifest_is_deterministic_and_matches_parquet_files(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "lake"
            first = fixture.materialize(output)
            encoded = (output / "manifest.json").read_text(encoding="utf-8")
            second = fixture.materialize(output)
            self.assertEqual(first, second)
            self.assertEqual(json.loads(encoded), first)
            self.assertEqual(first["table"]["rows"], 16_384)
            self.assertEqual(len(first["table"]["files"]), 4)
            self.assertEqual(
                [item["rows"] for item in first["table"]["files"]],
                [4_096] * 4,
            )
            self.assertEqual(
                first["table"]["location"],
                "worker-loss-fixture/worker-loss/events",
            )
            self.assertEqual(
                first["query"]["rows"],
                [[sum((row % 97) + 1 for row in range(16_384)) ** 2]],
            )
            self.assertEqual(first["probe"]["rows"], [[16_384]])

    def test_existing_unrelated_fixture_file_is_not_overwritten(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "lake"
            output.mkdir()
            marker = output / "keep.txt"
            marker.write_text("preserve", encoding="utf-8")
            with self.assertRaisesRegex(gate.GateRefused, "differs"):
                fixture.materialize(output)
            self.assertEqual(marker.read_text(encoding="utf-8"), "preserve")


if __name__ == "__main__":
    unittest.main()
