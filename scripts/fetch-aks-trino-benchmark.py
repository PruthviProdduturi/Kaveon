"""Fetch a completed AKS benchmark report from the runner's logs."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def run(command, *, description, text=True):
    completed = subprocess.run(command, capture_output=True, text=text, check=False)
    if completed.returncode != 0:
        detail = completed.stderr if text else completed.stderr.decode("utf-8", errors="replace")
        raise SystemExit(f"{description} failed: {detail[-2000:]}")
    return completed.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--subscription", required=True)
    parser.add_argument("--resource-group", required=True)
    parser.add_argument("--cluster", required=True)
    parser.add_argument("--namespace", default="kaveon")
    parser.add_argument("--job", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    azure = "az.cmd" if os.name == "nt" else "az"
    with tempfile.TemporaryDirectory(prefix="kaveon-aks-report-") as temporary:
        kubeconfig = Path(temporary) / "kubeconfig"
        run([azure, "aks", "get-credentials", "--subscription", args.subscription,
             "--resource-group", args.resource_group, "--name", args.cluster,
             "--file", str(kubeconfig), "--overwrite-existing"],
            description="Creating a temporary kubeconfig")

        def kubectl(*parts, text=True):
            return run(["kubectl", "--kubeconfig", str(kubeconfig), *parts],
                       description="kubectl " + " ".join(parts), text=text)

        job = json.loads(kubectl("get", "job", args.job, "-n", args.namespace, "-o", "json"))
        if (job.get("status") or {}).get("succeeded", 0) < 1:
            raise SystemExit(f"Benchmark Job {args.job} has not completed successfully.")
        containers = job["spec"]["template"]["spec"]["containers"]
        if not any(item.get("name") == "runner" for item in containers):
            raise SystemExit(f"Benchmark Job {args.job} has no runner container.")
        logs = kubectl("logs", "-n", args.namespace, f"job/{args.job}", "-c", "runner")
        lines = [line[len("REPORT_JSON "):] for line in logs.splitlines()
                 if line.startswith("REPORT_JSON ")]
        if len(lines) != 1:
            raise SystemExit(f"Expected one complete REPORT_JSON marker, found {len(lines)}")
        report = json.loads(lines[0])
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    restoration_errors = (report.get("restoration") or {}).get("errors") or []
    performance_target = (report.get("performance_target") or {}).get("target_met")
    target_label = "unknown" if performance_target is None else str(performance_target).lower()
    print(
        f"Fetched {len(json.dumps(report))} bytes for {args.job}; "
        f"harness_passed={str(report.get('passed') is True).lower()}; "
        f"performance_target_met={target_label}; restoration_errors={len(restoration_errors)}"
    )
    return 0 if report.get("passed") is True and not restoration_errors else 2


if __name__ == "__main__":
    raise SystemExit(main())
