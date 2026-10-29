#!/usr/bin/env python3
"""Reproducible offline protocol audit; no API keys or paid inference.

Default: focused kernel and localhost HTTP contracts. --full additionally runs
all workspace tests, Rust lint/format, nine kernel feature selections, release
protocol regressions, and existing Python tests. --wasm adds actual baseline and
SIMD WASM builds/Node tests. Logs and report.json are kept
under target/protocol-conformance/<UTC run id>/; never overwrite source fixtures.
"""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]


def commands(full, wasm=False):
    cargo = ["cargo"]
    test = cargo + ["test", "--offline", "--locked"]
    result = [("fixture-integrity", [sys.executable, "scripts/check_protocol_fixtures.py"])]
    if full:
        result.extend([
            ("format", cargo + ["fmt", "--all", "--", "--check"]),
            ("clippy", cargo + ["clippy", "--offline", "--locked", "--workspace", "--all-features", "--all-targets", "--", "-D", "warnings"]),
            ("workspace", test + ["--workspace", "--all-features", "--all-targets", "--", "--test-threads=1"]),
            ("core-no-default", test + ["--no-default-features", "--all-targets", "--", "--test-threads=1"]),
        ])
    else:
        result.extend([
            ("kernel-contracts", test + ["-p", "restai-kernel", "--all-features", "--test", "conformance", "--test", "operation_conformance"]),
            ("http-contracts", test + ["-p", "restai-embed", "--all-features", "--test", "conformance"]),
        ])
    result.append(("typesafe-native", test + ["-p", "restai-kernel", "-p", "restai-embed", "-p", "restai", "--no-default-features", "--features", "protocol-typesafe", "--test", "typesafe"]))
    if full:
        for features in ["", "protocol-openai", "protocol-anthropic", "protocol-gemini", "protocol-typesafe", "protocol-openai,protocol-anthropic", "protocol-openai,protocol-gemini", "protocol-anthropic,protocol-gemini", "protocols"]:
            name = features.replace("protocol-", "").replace(",", "-") or "none"
            flags = ["-p", "restai-kernel", "--no-default-features", "--features", features]
            result.append((f"features-{name}", test + flags + ["--test", "conformance", "--test", "operation_conformance"]))
            result.append((f"lint-features-{name}", cargo + ["clippy", "--offline", "--locked"] + flags + ["--all-targets", "--", "-D", "warnings"]))
        release = ["-p", "restai-kernel", "--all-features", "--release"]
        for suite in ["conformance", "operation_conformance", "protocols", "interactions", "multimodal", "operations", "json", "metering", "session"]:
            release.extend(["--test", suite])
        result.extend([
            ("release-protocols", test + release + ["--", "--test-threads=1"]),
            ("python", [sys.executable, "-B", "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py"]),
            ("shared-boundaries", [sys.executable, "-B", "scripts/check_shared_boundaries.py"]),
        ])
    if wasm:
        result.extend([
            ("wasm-check", cargo + ["check", "--offline", "--locked", "-p", "restai-kernel", "-p", "restai-client-embed", "--all-features", "--target", "wasm32-unknown-unknown"]),
            ("wasm-no-default", cargo + ["check", "--offline", "--locked", "-p", "restai-kernel", "-p", "restai-client-embed", "--no-default-features", "--features", "wasm", "--target", "wasm32-unknown-unknown"]),
            ("wasm-build", ["bash", "src/client_embed/scripts/build.sh"]),
            ("wasm-node", ["node", "--test", "--test-reporter=tap", "src/client_embed/tests/js.test.mjs", "src/client_embed/tests/conformance.test.mjs"]),
            ("wasm-simd-build", ["bash", "src/client_embed/scripts/build.sh"]),
            ("wasm-simd-node", ["node", "--test", "--test-reporter=tap", "src/client_embed/tests/js.test.mjs", "src/client_embed/tests/conformance.test.mjs"]),
        ])
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--full", action="store_true")
    parser.add_argument("--wasm", action="store_true", help="also build/check baseline and SIMD WASM, run actual Node/fetch/XHR contracts")
    args = parser.parse_args()
    run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    directory = ROOT / "target" / "protocol-conformance" / run_id
    directory.mkdir(parents=True)
    report = {"started_at": run_id, "platform": platform.platform(), "python": platform.python_version(), "full": args.full, "wasm": args.wasm, "paid_api_calls": False, "results": []}
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    report_path = directory / "report.json"
    failed = False
    stages = commands(args.full, args.wasm)
    report.update(status="running", success=False, expected_stages=len(stages))
    report_path.write_text(json.dumps(report, indent=2) + "\n")
    for name, command in stages:
        print(f"[{name}] {' '.join(command)}", flush=True)
        started = time.monotonic()
        path = directory / f"{name}.log"
        command_env = dict(env)
        if name.startswith("wasm-"):
            command_env["CARGO_NET_OFFLINE"] = "true"
        if name == "wasm-build":
            command_env.update(CLIENT_EMBED_PROFILE="debug", CLIENT_EMBED_SIMD="0")
        if name == "wasm-node":
            command_env.pop("RESTAI_WASM_ARTIFACT", None)
        if name == "wasm-simd-build":
            command_env.update(CLIENT_EMBED_PROFILE="release", CLIENT_EMBED_SIMD="1")
        if name == "wasm-simd-node":
            command_env["RESTAI_WASM_ARTIFACT"] = str(ROOT / "target/client_embed/release/simd")
        with path.open("w") as log:
            try:
                completed = subprocess.run(command, cwd=ROOT, env=command_env, stdout=log, stderr=subprocess.STDOUT, check=False)
            except OSError as error:
                log.write(f"Could not start command: {error}\n")
                completed = subprocess.CompletedProcess(command, 127)
        output = path.read_text(errors="replace")
        totals = [tuple(map(int, match)) for match in re.findall(r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored", output)]
        record = {"name": name, "command": command, "returncode": completed.returncode, "seconds": round(time.monotonic() - started, 3), "log": str(path), "tests_passed": sum(n[0] for n in totals), "tests_failed": sum(n[1] for n in totals), "tests_ignored": sum(n[2] for n in totals)}
        # Node uses TAP on redirected output; Python unittest writes a separate
        # summary. Keep those counts distinct from Rust's repeated feature runs.
        record["node_tests_passed"] = sum(map(int, re.findall(r"(?:#|ℹ) pass (\d+)", output)))
        record["node_tests_failed"] = sum(map(int, re.findall(r"(?:#|ℹ) fail (\d+)", output)))
        record["python_tests_run"] = sum(map(int, re.findall(r"Ran (\d+) tests? in", output)))
        report["results"].append(record)
        failed |= completed.returncode != 0
        finished = failed or len(report["results"]) == len(stages)
        report["status"] = ("failed" if failed else "complete") if finished else "running"
        report["success"] = finished and not failed
        report_path.write_text(json.dumps(report, indent=2) + "\n")
        print(f"  {'PASS' if completed.returncode == 0 else 'FAIL'} in {record['seconds']}s; Rust tests={record['tests_passed']}; log={path}", flush=True)
        if completed.returncode:
            print("\n".join(output.splitlines()[-100:]), flush=True)
            # A broken build makes later Rust stages redundant. Leave the exact
            # failing command and output on disk; resume by rerunning the audit.
            break
    print(f"Report: {report_path}", flush=True)
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
