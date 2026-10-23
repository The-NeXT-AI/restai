#!/usr/bin/env python3
"""Separate public-API stress test: add a large UNREAD branch to pinned cases.

Never substitute these inputs for the original moejs benchmark. Plugins, hook
arguments, expected values and expected errors are unchanged. Both binaries run
the existing unmodified public-Filter benchmark (including its input clone).
"""
import argparse
import csv
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess

from benchmark_moejs import DATA, ROOT
from benchmark_javascript_compare import run_restai, summarize


def augment(cases):
    padding = {"rows": [{"role": "user", "content": f"{i}"+"x"*128,
                         "metadata": {"index": i, "enabled": True}} for i in range(512)]}
    result = []
    for case in cases:
        if "__lazy_unread" in case["input"]:
            raise ValueError("Refusing to overwrite an existing input field")
        result.append({**case, "input": {**case["input"], "__lazy_unread": padding}})
    return result


def order_for_round(index):
    order = ["before-inline", "after-inline", "before-isolated", "after-isolated"]
    return order if index % 2 == 0 else list(reversed(order))


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--before", type=Path, required=True)
    p.add_argument("--after", type=Path, default=ROOT/"target/aarch64-apple-darwin/release/examples/moejs_bench")
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--seconds", type=float, default=1)
    p.add_argument("--rounds", type=int, default=3)
    args = p.parse_args()
    if args.seconds <= 0 or args.rounds <= 0 or args.output.exists():
        p.error("Use positive seconds/rounds and a NEW output directory")
    binaries = {"before": args.before.resolve(), "after": args.after.resolve()}
    for binary in binaries.values():
        if not binary.is_file():
            p.error(f"Build binary first: {binary}")
    cases = json.loads((DATA/"cases.json").read_text())
    if len(cases) != 269 or sum(bool(c["expected_error"]) for c in cases) != 46:
        p.error("Prepare the original pinned corpus first")
    args.output.mkdir(parents=True)
    fixture_dir = args.output/"data"
    fixture_dir.mkdir()
    for key in sorted({c["plugin"] for c in cases}):
        shutil.copyfile(DATA/f"{key}.js", fixture_dir/f"{key}.js")
    fixture = fixture_dir/"cases.json"
    fixture.write_text(json.dumps(augment(cases), ensure_ascii=False))
    provenance = dict(started=datetime.datetime.now().astimezone().isoformat(), platform=platform.platform(),
                      workload="synthetic large unread packet branch, NOT original moejs inputs", seconds=args.seconds, rounds=args.rounds,
                      binary_sha256={k: sha(v) for k, v in binaries.items()}, original_cases_sha256=sha(DATA/"cases.json"),
                      augmented_cases_sha256=sha(fixture), driver_sha256=sha(Path(__file__)),
                      plugin_sha256={f.name: sha(f) for f in sorted(fixture_dir.glob("*.js"))})
    (args.output/"provenance.json").write_text(json.dumps(provenance, indent=2))
    rows = []
    for round_index in range(args.rounds):
        for engine in order_for_round(round_index):
            build, mode = engine.split("-")
            command = [str(binaries[build]), str(fixture_dir.resolve()), mode, "1", str(args.seconds), "1", "suite"]
            load = os.getloadavg()
            result = subprocess.run(command, text=True, capture_output=True, cwd=ROOT)
            (args.output/f"round-{round_index+1}-{engine}.log").write_text(result.stdout+result.stderr)
            result.check_returncode()
            row = run_restai(result.stdout, engine, "suite", 1, round_index+1)
            row.update(command=command, load_before=load, load_after=os.getloadavg())
            rows.append(row)
            (args.output/"results.json").write_text(json.dumps(rows, indent=2))
            print(f"synthetic r{round_index+1} {engine}: {row['ns_per_op']/1000:.3f} us", flush=True)
    summary = summarize(rows)
    (args.output/"summary.json").write_text(json.dumps(summary, indent=2))
    with (args.output/"summary.csv").open("w") as file:
        writer = csv.DictWriter(file, fieldnames=list(summary[0]))
        writer.writeheader()
        writer.writerows(summary)
    for name, binary in binaries.items():
        if sha(binary) != provenance["binary_sha256"][name]:
            raise RuntimeError(f"Binary changed during measurement: {binary}")
    print("Saved synthetic stress test; original fixture directory untouched.")


if __name__ == "__main__":
    main()
