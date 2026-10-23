#!/usr/bin/env python3
"""Pair before/after restai binaries on moejs's unchanged recorded fixtures.

Build binaries before running. No build runs during measurement. Keeps every
round and rejects output-directory reuse; this does not replace the original
moejs benchmark data. Go uses the original reduced harness from benchmark_moejs.
"""
import argparse
import csv
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess

from benchmark_moejs import DATA, GO, ROOT, UPSTREAM, parse_go_result


def order_for_round(index):
    engines = ["before-isolated", "after-isolated", "before-inline", "after-inline", "moejs"]
    shift = index % len(engines)
    engines = engines[shift:] + engines[:shift]
    return engines[::-1] if index % 2 else engines


def run_restai(stdout, label, kind, workers, round_number):
    rows = [json.loads(line) for line in stdout.splitlines() if line.strip()]
    if len(rows) != 2 or rows[0].get("validation_cases") != 269 or rows[0].get("expected_throws") != 46:
        raise ValueError(f"Incomplete corpus validation: {stdout}")
    row = rows[1]
    if row.get("ops", 0) <= 0 or row.get("kind") != kind or row.get("workers") != workers:
        raise ValueError(f"Unexpected restai result: {stdout}")
    row.update(engine=label, round=round_number)
    return row


def summarize(rows):
    groups = {}
    for row in rows:
        groups.setdefault((row["kind"], row["workers"], row["engine"]), []).append(row)
    summary = []
    for (kind, workers, engine), samples in groups.items():
        rate = [s["hooks_per_second"] for s in samples]
        summary.append(dict(kind=kind, workers=workers, engine=engine, rounds=len(samples),
                            hooks_per_second=statistics.median(rate), min_hooks_per_second=min(rate),
                            max_hooks_per_second=max(rate), mean_us=statistics.median(s["ns_per_op"] for s in samples)/1000,
                            p50_us=statistics.median(s["p50_ns"] for s in samples)/1000 if samples[0].get("p50_ns") is not None else None,
                            p99_us=statistics.median(s["p99_ns"] for s in samples)/1000 if samples[0].get("p99_ns") is not None else None,
                            calls=sum(s["ops"] for s in samples)))
    return summary


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--before", type=Path, required=True)
    p.add_argument("--after", type=Path, default=ROOT/"target/aarch64-apple-darwin/release/examples/moejs_bench")
    p.add_argument("--go-binary", type=Path, default=ROOT/"target/moejs-benchmark-go.test")
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--seconds", type=float, default=2)
    p.add_argument("--rounds", type=int, default=5)
    args = p.parse_args()
    if args.seconds <= 0 or args.rounds <= 0:
        p.error("--seconds and --rounds must be positive")
    if args.output.exists():
        p.error(f"Refusing to reuse output directory: {args.output}")
    binaries = {"before": args.before.resolve(), "after": args.after.resolve(), "moejs": args.go_binary.resolve()}
    for path in binaries.values():
        if not path.is_file():
            p.error(f"Build the binary first: {path}")
    if not (DATA/"cases.json").is_file():
        p.error("Prepare fixed fixtures with benchmark_moejs.py --prepare")
    args.output.mkdir(parents=True)
    sha = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()
    provenance = dict(started=datetime.datetime.now().astimezone().isoformat(), platform=platform.platform(),
                      binary_sha256={name: sha(path) for name, path in binaries.items()},
                      source_sha256={str(path.relative_to(ROOT)): sha(path) for path in sorted((ROOT/"src/gateway_runtime/src/extensions/javascript").rglob("*")) if path.is_file()},
                      harness_sha256={str(path.relative_to(ROOT)): sha(path) for path in [Path(__file__).resolve(), ROOT/"scripts/benchmark_moejs.py", ROOT/"src/core/examples/moejs_bench.rs"]},
                      fixture_sha256=sha(DATA/"cases.json"), seconds=args.seconds, rounds=args.rounds,
                      note="Same existing harness/fixtures; cloned before/after builds; default executor limits unchanged; Go PGO off.")
    (args.output/"provenance.json").write_text(json.dumps(provenance, indent=2))
    env = dict(os.environ, MOEJS_BENCH_TESTDATA=str(UPSTREAM/"bench/testdata"), BENCH_ENGINES="moejs")
    results = []
    for kind, workers in [("suite", 1), ("parallel", 8), ("parallel", 32), ("cold", 1)]:
        for round_index in range(args.rounds):
            for engine in order_for_round(round_index):
                stem = f"{kind}-w{workers}-r{round_index+1}-{engine}"
                if engine == "moejs":
                    pattern = {"suite": "^BenchmarkHookSuite$/^moejs$", "parallel": "^BenchmarkHookSuiteParallel$/^moejs$/^gogc=default$", "cold": "^BenchmarkColdPluginCall$/^moejs$"}[kind]
                    cmd = [str(binaries[engine]), "-test.run=^$", f"-test.bench={pattern}", f"-test.benchtime={args.seconds}s", "-test.count=1", f"-test.cpu={workers if kind=='parallel' else 8}", "-test.benchmem"]
                    cwd = GO
                else:
                    build, mode = engine.split("-")
                    cmd = [str(binaries[build]), str(DATA), mode, str(workers), str(args.seconds), "1", kind]
                    cwd = ROOT
                load_before = os.getloadavg()
                completed = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
                (args.output/f"{stem}.txt").write_text(completed.stdout+completed.stderr)
                completed.check_returncode()
                row = parse_go_result(completed.stdout, kind, workers, round_index+1) if engine=="moejs" else run_restai(completed.stdout, engine, kind, workers, round_index+1)
                row.update(load_before=load_before, load_after=os.getloadavg(), command=cmd)
                results.append(row)
                (args.output/"results.json").write_text(json.dumps(results, indent=2))
                print(f"{stem}: {row['hooks_per_second']:,.1f} calls/s; {row['ns_per_op']/1000:.3f} us/op", flush=True)
    summary = summarize(results)
    (args.output/"summary.json").write_text(json.dumps(summary, indent=2))
    with (args.output/"summary.csv").open("w") as file:
        writer = csv.DictWriter(file, fieldnames=list(summary[0]))
        writer.writeheader()
        writer.writerows(summary)
    for rel, digest in provenance["source_sha256"].items():
        if sha(ROOT/rel) != digest:
            raise RuntimeError(f"Source changed during measurement: {rel}")
    print(f"Saved {len(results)} validated measurements to {args.output}")


if __name__ == "__main__":
    main()
