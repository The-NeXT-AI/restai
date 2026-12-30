"""Run release binaries on loopback. Python 3.10+, macOS (fractional ps time)."""
import argparse
import contextlib
import csv
import json
import http.client
import shutil
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[3]
BIN = ROOT / "target/release/restai"
HELP = BIN.with_name("examples") / "federation_bench"
ENV = dict(os.environ, RUST_LOG=os.getenv("BENCH_LOG", "off"), CLIENT="client", FED="federation", TUNNEL="tunnel")
CASES = [("small", 1), ("small", 16), ("big", 8), ("sse", 16), ("ws", 12)]
MODES = ["cli-tls", "cli-wss", "inline-tls", "inline-wss"]
ORDERS = [(0, 1, 3, 2), (1, 2, 0, 3), (2, 3, 1, 0), (3, 0, 2, 1)]
HOST = "127.0.0.1"


def ports():
    with contextlib.ExitStack() as stack:
        sockets = [stack.enter_context(socket.socket()) for _ in range(5)]
        for s in sockets:
            s.bind((HOST, 0))
        return [str(s.getsockname()[1]) for s in sockets]


def config(work, mode, api, edge, ingress, http, ws):
    tls = mode.endswith("-tls")
    pem = f'''
[federation.tls]
listen = "{HOST}:{ingress}"
cert_file = "cert.pem"
key_file = "key.pem"
''' if tls else ""
    target = (f"tls://{HOST}:{ingress}" if tls else
              f"wss://{HOST}:{ingress}/_restai/federation/v1/tunnel")
    common = """
workers = 2
gateway_api_key_env = "CLIENT"
max_buffered_body_bytes = 268435456
"""
    responses = """
[[routes]]
path = "/v1/responses"
client_protocol = "openai-responses-ws"
upstream_protocol = "openai-responses-ws"
upstream_model = "bench"
"""
    (work / "center.toml").write_text(f'''listen = "{HOST}:{api}"
{common}
[federation]
node_id = "center"
catalog_poll_secs = 60
{pem}
[[federation.peers]]
id = "edge"
import = true
import_model_alias_prefix = "edge/"
dial_token_env = "FED"
[federation.peers.reverse]
token_env = "TUNNEL"
data_connections = 2
streams_per_connection = 16
{responses}
upstream_url = "peer:edge"
''')
    (work / "edge.toml").write_text(f'''listen = "{HOST}:{edge}"
upstream_ca_file = "cert.pem"
{common}
[federation]
node_id = "edge"
[federation.reverse]
center_url = "{target}"
token_env = "TUNNEL"
data_connections = 2
[[federation.peers]]
id = "center"
share = true
accept_token_env = "FED"
share_models = ["bench"]
share_responses_ws_model = "bench"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "openai"
upstream_url = "http://{HOST}:{http}/v1/chat/completions"
upstream_model = "bench"
{responses}
upstream_url = "ws://{HOST}:{ws}/v1/responses"
''')


@contextlib.contextmanager
def process(work, *args, pipe=False):
    p = subprocess.Popen(args, cwd=work, env=ENV, text=True,
                         stdin=subprocess.PIPE if pipe else subprocess.DEVNULL,
                         stdout=subprocess.PIPE if pipe else (sys.stderr if "BENCH_LOG" in os.environ else subprocess.DEVNULL))
    try:
        yield p
    finally:
        if p.poll() is None:
            p.kill()
        p.wait()


def ready(api, processes):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    req = urllib.request.Request(f"http://{HOST}:{api}/v1/chat/completions",
        b'{"model":"edge/bench","messages":[],"stream":false}',
        {"content-type": "application/json", "authorization": "Bearer client"})
    for _ in range(100):
        for p in processes.values():
            if p.poll() is not None:
                raise RuntimeError(f"server exited: {p.args}")
        try:
            with opener.open(req, timeout=1) as r:
                if r.status == 200 and json.load(r)["choices"]:
                    time.sleep(.55)  # Allow the second data slot to finish its initial retry.
                    return
        except OSError:
            time.sleep(.05)
    raise RuntimeError("reverse chat not ready")


def sample(group):
    data = subprocess.check_output(["ps", "-p", ",".join(str(p.pid) for p in group.values()),
                                    "-o", "pid=,time="], text=True)
    cpu = {}
    for line in data.splitlines():
        pid, duration = line.split()
        mins, secs = duration.split(":")
        cpu[int(pid)] = int(mins) * 60 + float(secs)
    return {name: cpu[p.pid] for name, p in group.items()}


def read(p):
    if not select.select([p.stdout], [], [], 15)[0]:
        raise TimeoutError("load generator stalled")
    line = p.stdout.readline()
    if not line:
        raise RuntimeError(f"load failed: {p.args}")
    return line.strip()


def probe(api, trial, mode):
    conn = http.client.HTTPConnection(HOST, int(api), timeout=4)
    body = json.dumps({"model":"edge/bench","stream":False,"user":"tiny",
                       "messages":[{"role":"user","content":"i"*1024}]})
    status = 0
    size = 0
    for n in range(1, 1501):
        conn.request("POST","/v1/chat/completions",body,{"Authorization":"Bearer client",
                                                         "Content-Type":"application/json"})
        resp = conn.getresponse()
        payload = resp.read()
        if resp.status != 200:
            status = resp.status
            break
        size = len(payload)
        assert len(json.loads(payload)["choices"][0]["message"]["content"]) == 256
    conn.close()
    return dict(trial=trial, mode=mode, bytes=size, completed=n - int(status != 0), error=status)


def run(parent, mode, trial, ms, tiny, cases):
    work = parent / f"{trial}-{mode}"
    work.mkdir()
    for name in ("cert.pem", "key.pem"):
        shutil.copy(parent / name, work / name)
    args = ports()
    api, edge, ingress, http, ws = args
    config(work, mode, *args)
    with contextlib.ExitStack() as stack:
        def start(*cmd):
            return stack.enter_context(process(work, *cmd))
        group = {"mock": start(HELP, "mock", http, ws)}
        if mode.startswith("inline"):
            group["center"] = start(HELP, "inline", ingress, mode.split("-")[1])
        else:
            group["center"] = start(BIN, "-c", "center.toml")
        if mode == "cli-wss":
            group["proxy"] = start(HELP, "proxy", ingress, api)
        time.sleep(.10)
        group["edge"] = start(BIN, "-c", "edge.toml")
        ready(api, group)
        if tiny:
            yield probe(api, trial, mode)
            return
        for case, c in cases:
            try:
                yield measure(work, api, group, case, c, ms, mode, trial)
            except (RuntimeError, TimeoutError) as exc:
                print(f"FAILED trial={trial} mode={mode} case={case} c={c}: {exc}", file=sys.stderr)
                time.sleep(.6)


def measure(work, api, group, case, c, ms, mode, trial):
    with process(work, HELP, "load", api, case, str(c), str(ms), pipe=True) as p:
        if read(p) != "ready":
            raise RuntimeError("invalid warmup")
        sampled = dict(group, client=p)
        before = sample(sampled)
        p.stdin.write("go\n")
        p.stdin.flush()
        row = json.loads(read(p))
        after = sample(sampled)
        p.stdin.close()
        if p.wait(timeout=3) != 0:
            raise RuntimeError("load generator failed")
        for name in ("center", "edge", "proxy", "mock", "client"):
            row[name + "_cpu_s"] = round(after.get(name, 0) - before.get(name, 0), 2)
        server_cpu = sum(row[name + "_cpu_s"] for name in ("center", "edge", "proxy"))
        row["cpu_us"] = server_cpu * 1e6 / row["n"]
        return dict(trial=trial, mode=mode, case=case, concurrency=c, **row)


def main():
    parser = argparse.ArgumentParser()
    workloads = parser.add_mutually_exclusive_group()
    workloads.add_argument("--tiny", action="store_true")
    workloads.add_argument("--cases", nargs="+", choices=sorted({name for name, _ in CASES}),
                           help="Select workloads, always in the standard order")
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--ms", type=int, default=1500)
    parser.add_argument("--modes", nargs="+", choices=MODES, default=MODES)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("CPU sampling requires macOS ps fractional CPU times")
    cases = [(name, c) for name, c in CASES if not args.cases or name in args.cases]
    writer = None
    with tempfile.TemporaryDirectory() as d:
        work = Path(d)
        subprocess.run([HELP, "cert"], cwd=d, check=True)
        for trial in range(args.rounds):
            for i in ORDERS[trial % len(ORDERS)]:
                mode = MODES[i]
                if mode not in args.modes:
                    continue
                for row in run(work, mode, trial + 1, args.ms, args.tiny, cases):
                    if writer is None:
                        writer = csv.DictWriter(sys.stdout, fieldnames=list(row), lineterminator="\n")
                        writer.writeheader()
                    writer.writerow(row)
                    sys.stdout.flush()


if __name__ == "__main__":
    main()
