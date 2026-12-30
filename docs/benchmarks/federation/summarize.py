"""Report successful batches and compare pairs only if both ran every trial."""
import argparse
import csv
import statistics
from collections import defaultdict
from pathlib import Path

from run import CASES, MODES

parser = argparse.ArgumentParser()
parser.add_argument("csv", type=Path)
parser.add_argument("--rounds", type=int, default=4, help="Number of attempted trials per mode")
parser.add_argument("--cycles", type=int, default=1, help="Cycles per trial for --mixed-cycles runs")
args = parser.parse_args()
trials = {(str(t + 1), str(c + 1)) for t in range(args.rounds) for c in range(args.cycles)}
rows = defaultdict(dict)
with args.csv.open() as f:
    for row in csv.DictReader(f):
        key = row["mode"], row["case"], int(row["concurrency"])
        trial = row["trial"], row.get("cycle", "1")
        if trial not in trials:
            parser.error("Unexpected trial or cycle. Specify --rounds and --cycles.")
        assert trial not in rows[key]
        rows[key][trial] = row


def median(group, field):
    return statistics.median(float(r[field]) for r in group.values())


def change(a, b):
    return f"{100 * (a / b - 1):+.1f}%"


labels = {
    ("small", 1): "1 KiB · 1",
    ("small", 16): "1 KiB · 16",
    ("big", 8): "128 KiB · 8",
    ("sse", 16): "SSE · 16",
    ("ws", 12): "WS · 12",
}
for pair, title in [(MODES[:2], "CLI 部署"), (MODES[2:], "同进程 TLS 终止对照")]:
    cases = [(k, c) for k, c in CASES if any((m, k, c) in rows for m in pair)]
    if not cases:
        continue
    print("### " + title + "\n")
    print("| 场景 · 并发 | 组网 | 成功批次 | 次/秒 | 整轮 p50 | p95 | p99 | 首包 p95 | CPU µs/次 |")
    print("|---|---|---:|---:|---:|---:|---:|---:|---:|")
    for case, c in cases:
        for mode in pair:
            group = rows[mode, case, c]
            label = "WSS" if mode.endswith("wss") else "TLS"
            prefix = f"| {labels[case, c]} | {label} | {len(group)}/{len(trials)} |"
            if not group:
                print(prefix, "— | — | — | — | — | — |")
                continue
            fields = ("p50_ms", "p95_ms", "p99_ms", "first95_ms")
            lat = " | ".join(f"{median(group, f):.3f}" for f in fields)
            print(f"{prefix} {median(group, 'rate'):,.1f} | {lat} | {median(group, 'cpu_us'):,.0f} |")
    print()
    print("| TLS 相对 WSS | 吞吐 | p95 | CPU/次 | 同轮吞吐更高次数 |")
    print("|---|---:|---:|---:|---:|")
    for case, c in cases:
        a, b = (rows[mode, case, c] for mode in pair)
        if a.keys() != trials or b.keys() != trials:
            print(f"| {labels[case, c]} | 有失败批次 | — | — | — |")
            continue
        diffs = " | ".join(change(median(a, f), median(b, f)) for f in ("rate", "p95_ms", "cpu_us"))
        wins = sum(float(a[t]["rate"]) > float(b[t]["rate"]) for t in trials)
        print(f"| {labels[case, c]} | {diffs} | {wins}/{len(b)} |")
    print()
