#!/usr/bin/env python3
"""Paired synthetic PUBLIC Filter tests of large JSON input/output ownership.

Not the moejs corpus, not HTTP, and no Go comparator. Build both versions of
javascript_shared_bench from the SAME example first. Includes input clone,
map compaction, scheduling, JS execution and output construction in both.
"""
import argparse
import datetime
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess

from benchmark_moejs import ROOT
from benchmark_javascript_lazy import order_for_round

CASES = {"unread", "read_model", "read_one", "echo", "edit_model", "wrap_subtree"}


def parse(stdout, engine, round_number):
    rows = [json.loads(line) for line in stdout.splitlines() if line.strip()]
    if len(rows) != len(CASES) or {r.get("case") for r in rows} != CASES:
        raise ValueError("Missing/duplicate synthetic public Filter cases")
    for row in rows:
        if (row.get("workload") != "synthetic_shared_public_filter"
                or row.get("execution") != engine.split("-")[1]
                or row.get("ops", 0) <= 0 or not math.isfinite(row.get("mean_us", 0)) or row.get("mean_us", 0) <= 0
                or row.get("elapsed_seconds", 0) <= 0):
            raise ValueError("Invalid public Filter sample")
        row.update(engine=engine, round=round_number)
    return rows


def summarize(rows):
    groups = {}
    for row in rows:
        groups.setdefault((row["case"], row["engine"]), []).append(row)
    return [dict(case=case, engine=engine, rounds=len(samples),
                 mean_us=statistics.median(r["mean_us"] for r in samples),
                 min_mean_us=min(r["mean_us"] for r in samples),
                 max_mean_us=max(r["mean_us"] for r in samples),
                 calls=sum(r["ops"] for r in samples))
            for (case, engine), samples in sorted(groups.items())]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--before", type=Path, required=True)
    p.add_argument("--after", type=Path, default=ROOT/"target/aarch64-apple-darwin/release/examples/javascript_shared_bench")
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--seconds", type=float, default=0.5)
    p.add_argument("--rounds", type=int, default=3)
    args = p.parse_args()
    if not math.isfinite(args.seconds) or args.seconds <= 0 or args.rounds <= 0 or args.output.exists():
        p.error("Use positive seconds/rounds and a NEW output directory")
    binaries = {"before": args.before.resolve(), "after": args.after.resolve()}
    for binary in binaries.values():
        if not binary.is_file():
            p.error(f"Build binary first: {binary}")
    args.output.mkdir(parents=True)
    sha = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()
    evidence = dict(started=datetime.datetime.now().astimezone().isoformat(), platform=platform.platform(),
                    workload="synthetic large JSON public Filter, NOT original moejs corpus", seconds=args.seconds, rounds=args.rounds,
                    binary_sha256={k: sha(v) for k, v in binaries.items()}, driver_sha256=sha(Path(__file__)),
                    harness_sha256=sha(ROOT/"src/core/examples/javascript_shared_bench.rs"))
    (args.output/"provenance.json").write_text(json.dumps(evidence, indent=2))
    rows = []
    for i in range(args.rounds):
        for engine in order_for_round(i):
            build, mode = engine.split("-")
            command = [str(binaries[build]), mode, str(args.seconds)]
            env = dict(os.environ, RESTAI_SHARED_BENCH_DIR=str((args.output/"scratch"/engine).resolve()))
            before = os.getloadavg()
            result = subprocess.run(command, cwd=ROOT, env=env, text=True, capture_output=True)
            (args.output/f"r{i+1}-{engine}.txt").write_text(result.stdout+result.stderr)
            result.check_returncode()
            for row in parse(result.stdout, engine, i+1):
                row.update(command=command, load_before=before, load_after=os.getloadavg())
                rows.append(row)
                print(f"public_filter r{i+1} {engine} {row['case']}: {row['mean_us']:.3f} us", flush=True)
            (args.output/"results.json").write_text(json.dumps(rows, indent=2))
    (args.output/"summary.json").write_text(json.dumps(summarize(rows), indent=2))
    for name, binary in binaries.items():
        if sha(binary) != evidence["binary_sha256"][name]:
            raise RuntimeError(f"Binary changed during measurement: {binary}")


if __name__ == "__main__":
    main()
