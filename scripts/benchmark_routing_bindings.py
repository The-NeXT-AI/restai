#!/usr/bin/env python3
"""Loopback A/B: frozen baseline, unchanged routing, API-key/model strict LRU.
Uses the existing Go fixture/load generator and semantic/CPU/RSS helpers.
No provider network access. Each result has exactly one upstream per request.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import threading
import time
import benchmark_gateways as h


def config(case, upstream, port, workers, sticky, database):
    text = h.gateway_config('restai', case, upstream, port, workers)
    # Root authentication is identical in all three arms.
    text = 'gateway_api_key_env = "OPENAI_API_KEY"\n' + text
    for name in ('a', 'b'):
        text += f'''\n[[routing.deployments]]
id = "{name}"
protocol = "{case.protocol}"
url = "{upstream}/{case.group}/{case.protocol}/v1/{case.endpoint}"
model = "mock-model"
max_inflight = 4096
'''
    text += f'''\n[[routing.models]]
path = "/v1/chat/completions"
model = "mock-model"
deployments = ["a", "b"]
strategy = "{'sticky' if sticky else 'weighted'}"
'''
    if sticky:
        text += f'''\n[routing.binding]
path = {json.dumps(str(database))}
capacity = 100000
[[routing.policies]]
name = "sticky"
selector = "weighted"
binding = "api_key_model"
migrate_on = ["circuit_open", "deployment_invalid"]
'''
    return text


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--baseline', type=Path, required=True)
    p.add_argument('--restai', type=Path, required=True)
    p.add_argument('--bench', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    p.add_argument('--rounds', type=int, default=3)
    p.add_argument('--duration', type=float, default=2)
    p.add_argument('--concurrency', default='1,32')
    p.add_argument('--workers', type=int, default=2)
    p.add_argument('--cases', default='json_small_raw,json_small_convert,sse_small_raw,sse_small_convert')
    a = p.parse_args()
    if not __debug__:
        p.error('semantic assertions require normal Python, not -O')
    if min(a.rounds, a.duration, a.workers) <= 0:
        p.error('rounds, duration, workers must be positive')
    counts = list(map(int, a.concurrency.split(',')))
    cases = [c for c in h.CASES if c.name in a.cases.split(',')]
    if not counts or min(counts) <= 0 or len(cases) != len(a.cases.split(',')):
        p.error('invalid cases/concurrency')
    for name in ('baseline', 'restai', 'bench'):
        setattr(a, name, getattr(a, name).resolve())
    a.output = a.output.resolve()
    a.output.parent.mkdir(parents=True, exist_ok=True)
    artifacts = a.output.parent / (a.output.stem + '-artifacts')
    artifacts.mkdir(exist_ok=False)
    rows, checks = [], []
    meta = {'date': time.strftime('%Y-%m-%dT%H:%M:%S%z'), 'platform': platform.platform(),
            'workers': a.workers, 'rounds': a.rounds, 'duration_s': a.duration,
            'load_model': 'closed-loop HTTP/1.1 keepalive, response fully drained',
            'cpu_count': os.cpu_count(),
            'binary_sha256': {k: hashlib.sha256(getattr(a, k).read_bytes()).hexdigest() for k in ('baseline', 'restai', 'bench')},
            'harness_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            'completed': False}
    def save():
        a.output.write_text(json.dumps({'metadata': meta, 'semantic_checks': checks,
                                      'records': rows, 'summary': h.summarize(rows)}, indent=2))
    usage = h.DarwinUsage() if platform.system() == 'Darwin' else None
    upstream_port = h.free_port()
    upstream = f'http://127.0.0.1:{upstream_port}'
    env = h.clean_env(artifacts / 'mock-home', a.workers)
    mock_file = (artifacts / 'mock.log').open('w')
    mock = subprocess.Popen([str(a.bench), '-mode=mock', f'-addr=127.0.0.1:{upstream_port}'],
                            env=env, stdout=mock_file, stderr=mock_file)
    save()
    try:
        h.wait_ready(mock, upstream_port, artifacts / 'mock.log')
        for ci, case in enumerate(cases):
            for round_ in range(a.rounds):
                arms = ['before', 'legacy', 'binding']
                off = (ci + round_) % 3
                arms = arms[off:] + arms[:off]
                if round_ % 2:
                    arms.reverse()
                for arm in arms:
                    directory = artifacts / f'{case.name}-{round_}-{arm}'
                    directory.mkdir()
                    port = h.free_port()
                    f = directory / 'gateway.toml'
                    f.write_text(config(case, upstream, port, a.workers, arm == 'binding', directory / 'bindings.sqlite3'))
                    environment = h.clean_env(directory / 'home', a.workers)
                    log = (directory / 'gateway.log').open('w')
                    proc = subprocess.Popen([str(a.baseline if arm == 'before' else a.restai), '--config', str(f)],
                                            env=environment, cwd=directory, stdout=log, stderr=log)
                    try:
                        h.wait_ready(proc, port, directory / 'gateway.log')
                        url = f'http://127.0.0.1:{port}/v1/chat/completions'
                        h.get_json(upstream + '/capture-start')
                        try:
                            semantic = h.semantic_check(url, 'mock-model', case, directory / 'semantic.body')
                        finally:
                            captured = h.get_json(upstream + '/capture-stop')
                        (directory / 'upstream.json').write_text(json.dumps(captured, indent=2))
                        semantic.update(h.validate_upstream(captured, case))
                        checks.append(dict(kind=arm, case=case.name, round=round_, result='pass', **semantic))
                        for count in counts:
                            def load(duration):
                                return subprocess.run([str(a.bench), '-url=' + url, '-model=mock-model',
                                    '-stream=' + str(case.stream).lower(), '-tokens=' + str(case.tokens),
                                    '-content=' + str(case.content), '-concurrency=' + str(count),
                                    '-duration=' + str(duration) + 's'], env=env, capture_output=True,
                                    text=True, timeout=duration + 30)
                            warm = load(.3)
                            if warm.returncode:
                                raise RuntimeError(warm.stdout + warm.stderr)
                            before = usage.read(proc.pid) if usage else None
                            before_stats = h.stats(upstream)
                            samples, finish = [], threading.Event()
                            def sample():
                                while not finish.is_set():
                                    if usage:
                                        value = usage.read(proc.pid)
                                        if value:
                                            samples.append(value)
                                    finish.wait(.025)
                            sampler = threading.Thread(target=sample)
                            sampler.start()
                            try:
                                measured = load(a.duration)
                            finally:
                                finish.set()
                                sampler.join()
                            after = usage.read(proc.pid) if usage else None
                            (directory / f'load-c{count}.json').write_text(measured.stdout)
                            row = json.loads(measured.stdout)
                            delta = h.stats_delta(before_stats, h.stats(upstream))
                            row.update(kind=arm, case=case.name, round=round_, upstream_requests=delta)
                            row['one_upstream_per_request'] = sum(sum(v.values()) for v in delta.values()) == row['requests'] + row['errors']
                            row['upstream_same_stream_mode'] = all(v['json' if case.stream else 'sse'] == 0 for v in delta.values())
                            if before and after:
                                row['gateway_cpu_ms_per_request'] = (after['cpu_s'] - before['cpu_s']) * 1000 / max(row['requests'], 1)
                            if samples:
                                row['rss_peak_mib'] = max(v['rss_mib'] for v in samples)
                            rows.append(row)
                            save()
                            print(f'{round_} {arm:7} {case.name:19} c={count:2} rps={row["rps"]:.1f} p99={row["latency_p99_ms"]:.3f} errors={row["errors"]}', flush=True)
                            if measured.returncode or not row['one_upstream_per_request'] or not row['upstream_same_stream_mode']:
                                raise RuntimeError(f'load or semantic failure: {row}')
                    finally:
                        h.stop(proc)
                        log.close()
        meta['completed'] = True
        save()
    finally:
        h.stop(mock)
        mock_file.close()

if __name__ == '__main__':
    main()
