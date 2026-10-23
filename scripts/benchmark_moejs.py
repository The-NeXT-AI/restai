#!/usr/bin/env python3
"""Prepare/replay moejs's original 269-case plugin benchmark on restai.

Third-party AGPL test plugins stay under ignored target/, never vendored.
The Go-only build copies the original benchmark/adapter verbatim, except for
engine enumeration and JSONBoundary (only moejs is built, no cgo baselines).
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[1]
UPSTREAM = ROOT / "target/moejs-benchmark-upstream"
DATA = ROOT / "target/moejs-benchmark-data"
GO = ROOT / "target/moejs-benchmark-go"
KEYS = ["alibaba", "doubao", "google", "hailuo", "jimeng", "kling", "sora", "sunoapi", "vertex-ai", "vidu"]

def verify_plugin_blob(source, expected, key):
    header = b"blob " + str(len(source)).encode() + b"\0"
    actual = hashlib.sha1(header + source).hexdigest()
    if actual != expected:
        raise ValueError(f"{key}: plugin Git blob mismatch: {actual} != {expected}")


def prepare():
    DATA.mkdir(parents=True, exist_ok=True)
    GO.mkdir(parents=True, exist_ok=True)
    (GO / "engines").mkdir(exist_ok=True)
    bench = UPSTREAM / "bench"
    for name in ("fixtures.go", "cases.go", "bench_test.go"):
        text = (bench / name).read_text()
        if name == "cases.go":
            old = '''func JSONBoundary(e engines.Engine) bool {
\tif _, ok := e.(*engines.ModerncQuickJSEngine); ok {
\t\treturn true
\t}
\treturn engines.Cgo(e)
}'''
            assert old in text
            text = text.replace(old, "func JSONBoundary(e engines.Engine) bool { return false }")
        (GO / name).write_text(text)
    for name in ("engine.go", "hostutils.go", "moejs.go"):
        shutil.copyfile(bench / "engines" / name, GO / "engines" / name)
    (GO / "engines/all.go").write_text('''package engines
func All() []Engine { return []Engine{NewMoejsEngine()} }
func Cgo(e Engine) bool { return false }
''')
    (GO / "go.mod").write_text(f'''module github.com/Calcium-Ion/moejs/bench

go 1.26.6

require github.com/Calcium-Ion/moejs v0.0.0-00010101000000-000000000000
replace github.com/Calcium-Ion/moejs => {UPSTREAM}
''')
    (GO / "cold_test.go").write_text("""package bench
import "testing"
// Same recorded calls, but a new compiled-plugin instance for every call.
func BenchmarkColdPluginCall(b *testing.B) {
    cases := allCases(b)
    for _, e := range benchEngines() {
        b.Run(e.Name(), func(b *testing.B) {
            runner := mustRunner(b, e)
            rts := pluginRuntimes(b, runner)
            suiteWarmup(b, e, rts, cases)
            closeAll(rts)
            b.ReportAllocs()
            b.ResetTimer()
            for i := 0; i < b.N; i++ {
                h := &cases[i % len(cases)]
                rt, err := runner.Runtime(h.Plugin)
                if err != nil {b.Fatal(err)}
                out, err := rt.Call(h.Case.Hook, h.Case.HookPath(), h.Args...)
                rt.Close()
                if msg := h.Check(out, err); msg != "" {b.Fatal(msg)}
            }
        })
    }
}
""")
    shutil.copyfile(UPSTREAM / "LICENSE", GO / "LICENSE")
    cases = []
    blobs = dict(re.findall(r"^([a-z-]+) ([0-9a-f]{40})$", (bench / "testdata/plugins/fetch.sh").read_text(), re.M))
    host = (ROOT / "scripts/moejs_benchmark_host.js").read_text()
    for key in KEYS:
        source_bytes = (bench / "testdata/plugins" / key / "plugin.js").read_bytes()
        verify_plugin_blob(source_bytes, blobs[key], key)
        source = source_bytes.decode()
        names = re.findall(r"^export\s+(?:function|const|let|var)\s+([A-Za-z_$][\w$]*)", source, re.M)
        assert names and "hooks" not in names, (key, names)
        wrapper = '''
const __benchExports = {NAMES};
export const hooks = {on_response(packet) {
    let fn = __benchExports[packet.hook];
    for (const name of packet.path) fn = fn[name];
    try {return {ok:true, value:fn(...packet.args)};}
    catch(e) {return {ok:false, name:String(e?.name ?? ''), message:String(e?.message ?? e)};}
}};
'''.replace("NAMES", ",".join(names))
        (DATA / f"{key}.js").write_text(host + "\n" + source + "\n" + wrapper)
        fixture = json.loads((bench / "testdata/fixtures" / f"{key}.json").read_text())
        assert fixture["unixNow"] == 1700000000
        for case in fixture["cases"]:
            path = [case["member"]] if case.get("member") else case.get("path", [])
            cases.append(dict(plugin=key, name=case["name"], input=dict(hook=case["hook"], path=path, args=case["args"]), expected=case.get("expected"), expected_error=case.get("expectedError", "")))
    assert len(cases) == 269 and sum(bool(c["expected_error"]) for c in cases) == 46
    (DATA / "cases.json").write_text(json.dumps(cases, ensure_ascii=False))
    print(f"Prepared {len(cases)} cases, 46 expected throws, {len(KEYS)} unchanged plugins.")

def engine_order(round_index):
    order = ["moejs", "restai-isolated", "restai-inline"]
    shift = round_index % len(order)
    order = order[shift:] + order[:shift]
    return order[::-1] if round_index % 2 else order


def parse_go_result(stdout, kind, workers, round_number):
    rows = [line for line in stdout.splitlines() if re.match(r"Benchmark\S+\s+\d+\s+", line)]
    if len(rows) != 1 or "PASS" not in stdout or "FAIL" in stdout:
        raise ValueError(f"Expected exactly one passing benchmark, got: {stdout}")
    cols = rows[0].split()
    metrics = {cols[i+1]: float(cols[i]) for i in range(2, len(cols)-1, 2)}
    return dict(engine="moejs", kind=kind, workers=workers, round=round_number,
                ops=int(cols[1]), ns_per_op=metrics["ns/op"],
                hooks_per_second=metrics.get("hooks/s", 1e9/metrics["ns/op"]),
                p50_ns=metrics.get("p50-ns"), p99_ns=metrics.get("p99-ns"), go_metrics=metrics)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prepare", action="store_true")
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--cold", action="store_true", help="measure a fresh VM per call separately")
    parser.add_argument("--output", type=Path, help="use a new output directory; existing measurements are never overwritten")
    parser.add_argument("--restai-binary", type=Path, default=ROOT / "target/aarch64-apple-darwin/release/examples/moejs_bench")
    parser.add_argument("--go-binary", type=Path, default=ROOT / "target/moejs-benchmark-go.test")
    parser.add_argument("--seconds", type=float, default=2)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if args.seconds <= 0 or args.rounds <= 0:
        parser.error("--seconds and --rounds must be positive")
    if args.prepare:
        prepare()
    if not args.run:
        return
    binary = args.restai_binary.resolve()
    go_binary = args.go_binary.resolve()
    for executable in (binary, go_binary):
        if not executable.is_file():
            parser.error(f"Build the benchmark binary first: {executable}")
    out = args.output or ROOT / ("docs/benchmarks/moejs-2026-10-21-cold" if args.cold else "docs/benchmarks/moejs-2026-10-21")
    if (out / "results.json").exists():
        parser.error(f"Refusing to overwrite measurements: {out}; use --output NEW_DIRECTORY")
    out.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, MOEJS_BENCH_TESTDATA=str(UPSTREAM / "bench/testdata"), BENCH_ENGINES="moejs")
    measurements = []
    jobs = [("cold", 1)] if args.cold else [("suite", 1), ("parallel", 1), ("parallel", 8), ("parallel", 32)]
    for kind, workers in jobs:
        for round_index in range(args.rounds):
            for engine in engine_order(round_index):
                stem = f"{kind}-w{workers}-r{round_index+1}-{engine}"
                before = os.getloadavg()
                if engine == "moejs":
                    pattern = {"suite": "^BenchmarkHookSuite$/^moejs$", "cold": "^BenchmarkColdPluginCall$/^moejs$", "parallel": "^BenchmarkHookSuiteParallel$/^moejs$/^gogc=default$"}[kind]
                    cmd = [str(go_binary), "-test.run=^$", f"-test.bench={pattern}", f"-test.benchtime={args.seconds}s", "-test.count=1", f"-test.cpu={workers if kind == 'parallel' else 8}", "-test.benchmem"]
                    result = subprocess.run(cmd, cwd=GO, env=env, capture_output=True, text=True, check=True)
                    data = parse_go_result(result.stdout, kind, workers, round_index + 1)
                else:
                    cmd = [str(binary), str(DATA), engine.removeprefix("restai-"), str(workers), str(args.seconds), "1", kind]
                    result = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True)
                    rows = [json.loads(l) for l in result.stdout.splitlines()]
                    assert rows[0]["validation_cases"] == 269
                    data = rows[-1]
                    data["round"] = round_index + 1
                (out / f"{stem}.log").write_text(result.stdout + result.stderr)
                data.update(load_before=before, load_after=os.getloadavg(), command=cmd)
                measurements.append(data)
                (out / "results.json").write_text(json.dumps(measurements, indent=2))
                print(f"{stem}: {data['hooks_per_second']:.1f} hooks/s, {data['ns_per_op']/1000:.3f} us/op", flush=True)
    print(f"Saved {len(measurements)} measurements to {out}")

if __name__ == "__main__":
    main()
