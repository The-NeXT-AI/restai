#!/usr/bin/env python3
"""Same-machine, closed-loop Rust AI gateway benchmark (no real model APIs).

Requires a Go-built scripts/gateway_bench.go and native gateway binaries.
Every run keeps configs, logs, semantic checks, metadata, and raw measurements.
No network downloads are performed by this script; all upstreams are loopback.
"""
import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import platform
import socket
import statistics
import subprocess
import threading
import time
import urllib.request
import urllib.error
from dataclasses import dataclass

ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Case:
    name: str
    group: str
    convert: bool = False
    stream: bool = False
    content: int = 256
    tokens: int = 32

    @property
    def protocol(self):
        return 'anthropic' if self.convert else 'openai'

    @property
    def endpoint(self):
        return 'messages' if self.convert else 'chat/completions'


CASES = [
    Case('json_small_raw', 'json'),
    Case('json_small_convert', 'json', True),
    Case('json_large_raw', 'largejson', content=262144),
    Case('json_large_convert', 'largejson', True, content=262144),
    Case('sse_small_raw', 'small', stream=True),
    Case('sse_small_convert', 'small', True, True),
    Case('sse_burst_raw', 'burst', stream=True, tokens=20000),
    Case('sse_burst_convert', 'burst', True, True, tokens=20000),
    Case('sse_paced_raw', 'paced', stream=True),
    Case('sse_paced_convert', 'paced', True, True),
]


def free_port():
    with socket.socket() as connection:
        connection.bind(('127.0.0.1', 0))
        return connection.getsockname()[1]


def wait_ready(process, port, log):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f'process exited {process.returncode}: {log.read_text()[-5000:]}')
        try:
            with socket.create_connection(('127.0.0.1', port), .1):
                return
        except OSError:
            time.sleep(.05)
    raise RuntimeError(f'not listening: {log.read_text()[-5000:]}')


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def clean_env(home, workers):
    home.mkdir(parents=True, exist_ok=True)
    # Deliberately allowlist; never expose real provider credentials to contenders.
    result = {k: os.environ[k] for k in ('PATH', 'TMPDIR', 'SYSTEMROOT', 'WINDIR') if k in os.environ}
    result.update(HOME=str(home), USERPROFILE=str(home), XDG_CONFIG_HOME=str(home/'config'),
                  XDG_CACHE_HOME=str(home/'cache'), XDG_DATA_HOME=str(home/'data'),
                  RUST_LOG='off', TOKIO_WORKER_THREADS=str(workers), WORKER_THREADS=str(workers),
                  GOMAXPROCS='2', DO_NOT_TRACK='1', TENSORZERO_DISABLE_PSEUDONYMOUS_USAGE_ANALYTICS='1',
                  OPENAI_API_KEY='mock-only', ANTHROPIC_API_KEY='mock-only',
                  AWS_EC2_METADATA_DISABLED='true')
    return result


class DarwinUsage:
    """macOS proc_pid_rusage v2: CPU values are Mach absolute-time ticks."""
    class Usage(ctypes.Structure):
        _fields_ = [('uuid', ctypes.c_uint8 * 16)] + [(k, ctypes.c_uint64) for k in (
            'user', 'system', 'idle_wake', 'interrupt_wake', 'pageins', 'wired', 'rss',
            'footprint', 'start', 'exit', 'child_user', 'child_system', 'child_idle',
            'child_interrupt', 'child_pageins', 'child_elapsed', 'disk_read', 'disk_write')]

    class Timebase(ctypes.Structure):
        _fields_ = [('numer', ctypes.c_uint32), ('denom', ctypes.c_uint32)]

    def __init__(self):
        self.library = ctypes.CDLL('/usr/lib/libproc.dylib')
        timebase = self.Timebase()
        ctypes.CDLL('/usr/lib/libSystem.B.dylib').mach_timebase_info(ctypes.byref(timebase))
        self.scale = timebase.numer / timebase.denom / 1e9

    def read(self, pid):
        result = self.Usage()
        if self.library.proc_pid_rusage(pid, 2, ctypes.byref(result)):
            return None
        return {'cpu_s': (result.user + result.system) * self.scale,
                'rss_mib': result.rss / 2**20}


def gateway_config(kind, case, upstream, port, workers):
    base = f'{upstream}/{case.group}/{case.protocol}/v1/'
    if kind in ('restai_features', 'restai_observed'):
        base = gateway_config('restai', case, upstream, port, workers)
        return base + f'''
[observability]
enabled = true
trace_context = true
usage = {str(kind == 'restai_observed').lower()}
[[routing.deployments]]
id = "mock"
protocol = "{case.protocol}"
url = "{upstream}/{case.group}/{case.protocol}/v1/{case.endpoint}"
model = "mock-model"
max_inflight = 4096
[[routing.models]]
path = "/v1/chat/completions"
model = "mock-model"
deployments = ["mock"]
'''
    if kind in ('restai', 'restai_before'):

        return f'''listen = "127.0.0.1:{port}"
workers = {workers}
max_connections = 4096
max_inflight = 4096
max_reading = 4096
max_route_inflight = 4096
max_upstream_inflight = 4096
max_buffered_body_bytes = 1073741824
shutdown_timeout_secs = 2
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "{case.protocol}"
upstream_url = "{base}{case.endpoint}"
upstream_model = "mock-model"
'''
    if kind == 'respan':
        # Anthropic's SDK base excludes /v1; OpenAI's includes it.
        respan_base = f'{upstream}/{case.group}/{case.protocol}' + ('' if case.convert else '/v1')
        upstream_format = 'anthropic-messages' if case.convert else 'openai-chat'
        return f'''listen = "127.0.0.1:{port}"
log = "off"
ui = false
formats = ["openai-chat"]
shutdown_grace = "2s"
[network]
proxy = false
[providers.mock]
formats = ["{upstream_format}"]
base_url = "{respan_base}"
key = "mock-only"
[plugins.routing]
default = "mock"
listings = false
[plugins.responses]
enabled = false
'''
    if kind == 'agentgateway':
        return json.dumps({
            'config': {'workerThreads': workers, 'adminAddr': 'off', 'statsAddr': 'off',
                       'readinessAddr': 'off', 'logging': {'level': 'off'}},
            'gateways': {'default': {'port': port, 'bindAddress': '127.0.0.1'}},
            'llm': {'models': [{'name': 'mock-model', 'provider': 'anthropic' if case.convert else 'openAI',
                               'params': {'model': 'mock-model', 'apiKey': 'mock-only', 'baseUrl': base}}]},
        }, indent=2)
    if kind == 'helicone':
        # Helicone appends /v1 itself; preserve the workload prefix in base-url.
        return json.dumps({
            'server': {'address': '127.0.0.1', 'port': port, 'shutdown-timeout': '2s'},
            'telemetry': {'level': 'off', 'exporter': 'stdout'},
            'helicone': {'features': 'none'},
            'providers': {p: {'base-url': f'{upstream}/{case.group}/{p}/', 'models': ['mock-model']}
                          for p in ('openai', 'anthropic')},
        }, indent=2)
    if kind == 'tensorzero':
        return f'''[gateway]
bind_address = "127.0.0.1:{port}"
observability.enabled = false
[models."mock-model"]
routing = ["mock"]
[models."mock-model".providers.mock]
type = "{case.protocol}"
model_name = "mock-model"
api_base = "{base}"
api_key_location = "{'env::ANTHROPIC_API_KEY' if case.convert else 'none'}"
'''
    raise ValueError(kind)


def target(kind, case, upstream, port):
    if kind == 'direct':
        # Client-facing baseline is OpenAI, even for conversion scenarios.
        return f'{upstream}/{case.group}/openai/v1/chat/completions', 'mock-model'
    path = '/ai/chat/completions' if kind == 'helicone' else (
        '/openai/v1/chat/completions' if kind == 'tensorzero' else '/v1/chat/completions')
    model = f'{case.protocol}/mock-model' if kind == 'helicone' else (
        'tensorzero::model_name::mock-model' if kind == 'tensorzero' else 'mock-model')
    return f'http://127.0.0.1:{port}{path}', model


def validate_payload(payload, streaming, tokens, burst=False):
    if not streaming:
        response = json.loads(payload)
        assert response['choices'][0]['message']['content'] == 'hello world', response
        usage = response['usage']
        assert usage['prompt_tokens'] == 5 and usage['completion_tokens'] == 2, usage
        return {'usage': usage, 'text_bytes': 11, 'events': 0}
    chunks, usage, done, finish, events = [], {}, False, False, 0
    for event in payload.decode().replace('\r\n', '\n').split('\n\n'):
        data = '\n'.join(line[5:].lstrip(' ') for line in event.splitlines() if line.startswith('data:'))
        if not data:
            continue
        if data == '[DONE]':
            done = True
            continue
        value = json.loads(data)
        assert 'error' not in value, value
        events += 1
        usage = value.get('usage') or usage
        for choice in value.get('choices', []):
            chunks.append(choice.get('delta', {}).get('content') or '')
            finish |= choice.get('finish_reason') == 'stop'
    text = ''.join(chunks)
    expected = ''.join(f'hello {i:05d}. ' for i in range(tokens)) if burst else 'hello ' * tokens
    assert text == expected, ('text mismatch', len(text), len(expected))
    assert done and finish, ('terminal state', {'done': done, 'finish': finish, 'usage': usage})
    assert usage.get('prompt_tokens') == 5 and usage.get('completion_tokens') == tokens, usage
    return {'usage': usage, 'text_bytes': len(text.encode()), 'events': events}


def semantic_check(url, model, case, payload_path=None):
    body = {'model': model, 'messages': [{'role': 'user', 'content': 'x' * case.content}],
            'max_tokens': 32768, 'stream': case.stream}
    if case.stream:
        body['stream_options'] = {'include_usage': True}
    request = urllib.request.Request(url, json.dumps(body).encode(),
                                     {'Content-Type': 'application/json', 'Authorization': 'Bearer mock-only'})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=30) as response:
        payload = response.read()
    if payload_path is not None:
        payload_path.write_bytes(payload)
    return validate_payload(payload, case.stream, case.tokens, case.group == 'burst')


def get_json(url):
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=5) as response:
        return json.load(response)


def stats(upstream):
    return get_json(upstream+'/stats')


def validate_upstream(requests, case, direct=False):
    assert requests is not None and len(requests) == 1, ('upstream request count', requests)
    request = requests[0]
    protocol = 'openai' if direct else case.protocol
    endpoint = 'chat/completions' if protocol == 'openai' else 'messages'
    assert request['path'] == f'/{case.group}/{protocol}/v1/{endpoint}', request['path']
    body = request['body']
    assert body['model'] == 'mock-model', body['model']
    assert bool(body.get('stream', False)) == case.stream, body.get('stream')
    assert body.get('max_tokens', body.get('max_completion_tokens')) == 32768, 'token limit changed'
    messages = body['messages']
    assert len(messages) == 1 and messages[0]['role'] == 'user', 'messages changed'
    content = messages[0]['content']
    text = content if isinstance(content, str) else ''.join(block['text'] for block in content)
    assert text == 'x' * case.content, ('upstream content changed', len(text))
    return {'upstream_protocol': protocol, 'upstream_content_bytes': len(text.encode()),
            'upstream_path': request['path'], 'upstream_stream': bool(body.get('stream', False))}


def stats_delta(before, after):
    return {key: {field: value - before[key][field] for field, value in values.items()}
            for key, values in after.items()
            if any(value != before[key][field] for field, value in values.items())}


def summarize(records):
    groups = {}
    for row in records:
        key = (row['kind'], row['case'], row['concurrency'])
        groups.setdefault(key, []).append(row)
    result = []
    for (kind, case, concurrency), rows in sorted(groups.items()):
        item = {'kind': kind, 'case': case, 'concurrency': concurrency, 'rounds': len(rows),
                'requests': sum(r['requests'] for r in rows), 'errors': sum(r['errors'] for r in rows)}
        for field in ('rps', 'latency_p50_ms', 'latency_p95_ms', 'latency_p99_ms', 'text_ttft_p50_ms', 'text_ttft_p99_ms',
                      'gateway_cpu_ms_per_request', 'rss_peak_mib', 'mock_cpu_cores',
                      'loadgen_cpu_cores_including_startup'):
            values = [r[field] for r in rows if r.get(field) is not None]
            if values:
                item[field] = statistics.median(values)
        item['rps_min'] = min(r['rps'] for r in rows)
        item['rps_max'] = max(r['rps'] for r in rows)
        result.append(item)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bench', type=Path, required=True)
    parser.add_argument('--baseline', type=Path, help='independently frozen pre-change restai binary')
    for kind in ('restai', 'restai_features', 'restai_observed', 'agentgateway', 'helicone', 'tensorzero', 'respan'):
        parser.add_argument('--'+kind.replace('_','-'), dest=kind, type=Path)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--cases', default=','.join(c.name for c in CASES))
    parser.add_argument('--concurrency', default='1,32,128')
    parser.add_argument('--rounds', type=int, default=3)
    parser.add_argument('--duration', type=float, default=3)
    parser.add_argument('--burst-duration', type=float, default=8)
    parser.add_argument('--workers', type=int, default=2)
    parser.add_argument('--mock-workers', type=int, default=2)
    parser.add_argument('--loadgen-workers', type=int, default=2)
    parser.add_argument('--provenance', type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error('do not use python -O: semantic validation requires assertions')
    if min(args.rounds, args.duration, args.burst_duration, args.workers, args.mock_workers, args.loadgen_workers) <= 0:
        parser.error('rounds, duration and workers must be positive')
    concurrency = list(map(int, args.concurrency.split(',')))
    if not concurrency or min(concurrency) <= 0:
        parser.error('concurrency must be positive')
    selected = args.cases.split(',')
    cases = [case for case in CASES if case.name in selected]
    if len(cases) != len(selected):
        parser.error('unknown or duplicate cases')
    binaries = {kind: getattr(args, kind).resolve() for kind in ('restai', 'restai_features', 'restai_observed', 'agentgateway', 'helicone', 'tensorzero', 'respan')
                if getattr(args, kind) is not None}
    if args.baseline is not None:
        binaries['restai_before'] = args.baseline.resolve()
    for binary in [args.bench, *binaries.values()]:
        if not binary.is_file():
            parser.error(f'binary does not exist: {binary}')
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    run = output.parent/(output.stem+'-artifacts')
    run.mkdir(exist_ok=False)
    usage = DarwinUsage() if platform.system() == 'Darwin' else None
    records, checks = [], []
    metadata = {'date': time.strftime('%Y-%m-%dT%H:%M:%S%z'), 'platform': platform.platform(),
                'workers': args.workers, 'duration_s': args.duration, 'burst_duration_s': args.burst_duration, 'rounds': args.rounds,
                'concurrency': concurrency, 'cpu_count': os.cpu_count(),
                'load_start': os.getloadavg() if hasattr(os, 'getloadavg') else None,
                'binary_sha256': {kind: hashlib.sha256(path.read_bytes()).hexdigest()
                                  for kind, path in dict(binaries, bench=args.bench).items()},
                'usage_timebase_seconds_per_tick': usage.scale if usage else None,
                'mock_gomaxprocs': args.mock_workers, 'loadgen_gomaxprocs': args.loadgen_workers,
                'load_model': 'closed-loop HTTP/1.1 keepalive; completion drain included'}
    metadata['harness_sha256'] = {name: hashlib.sha256((ROOT/'scripts'/name).read_bytes()).hexdigest()
                                    for name in ('benchmark_gateways.py', 'gateway_bench.go')}
    if args.provenance:
        metadata['provenance'] = json.loads(args.provenance.read_text())
    def save():
        output.write_text(json.dumps({'metadata': metadata, 'semantic_checks': checks,
                                      'records': records, 'summary': summarize(records)}, indent=2))
    upstream_port = free_port()
    upstream = f'http://127.0.0.1:{upstream_port}'
    baseenv = clean_env(run/'harness-home', args.workers)
    baseenv['GOMAXPROCS'] = str(args.loadgen_workers)
    mockenv = dict(baseenv, GOMAXPROCS=str(args.mock_workers))
    mock_log = run/'mock.log'
    mock_file = mock_log.open('w')
    mock = subprocess.Popen([str(args.bench.resolve()), '-mode=mock', f'-addr=127.0.0.1:{upstream_port}'],
                            env=mockenv, cwd=run, stdout=mock_file, stderr=mock_file)
    save()
    try:
        wait_ready(mock, upstream_port, mock_log)
        kinds = ['direct', *binaries]
        for case_index, case in enumerate(cases):
            for iteration in range(args.rounds):
                # Rotate and reverse to reduce fixed first/last temperature and background bias.
                offset = (case_index + iteration) % len(kinds)
                order = kinds[offset:] + kinds[:offset]
                if iteration % 2:
                    order.reverse()
                for kind in order:
                    process, logfile = None, None
                    gateway_port = free_port()
                    directory = run/f'{case.name}-{iteration}-{kind}'
                    directory.mkdir()
                    # Stop dotenv discovery before it can read any ancestor credentials.
                    (directory/'.env').write_text('# Benchmark: deliberately no external credentials.\n')
                    environment = clean_env(directory/'home', args.workers)
                    try:
                        if kind != 'direct':
                            config = directory/('gateway.toml' if kind in ('restai', 'restai_before', 'restai_features', 'restai_observed', 'tensorzero', 'respan') else 'gateway.yaml')
                            config.write_text(gateway_config(kind, case, upstream, gateway_port, args.workers))
                            flag = '-f' if kind == 'agentgateway' else '--config-file' if kind == 'tensorzero' else '--config'
                            logpath = directory/'gateway.log'
                            logfile = logpath.open('w')
                            process = subprocess.Popen([str(binaries[kind]), flag, str(config)], env=environment,
                                                       cwd=directory, stdout=logfile, stderr=logfile)
                            wait_ready(process, gateway_port, logpath)
                            time.sleep(.2)
                        url, model = target(kind, case, upstream, gateway_port)
                        try:
                            get_json(upstream+'/capture-start')
                            try:
                                semantics = semantic_check(url, model, case, directory/'semantic-response.body')
                            finally:
                                captured = get_json(upstream+'/capture-stop')
                                (directory/'semantic-upstream.json').write_text(json.dumps(captured, indent=2))
                            semantics.update(validate_upstream(captured, case, kind == 'direct'))
                        except (AssertionError, urllib.error.HTTPError) as error:
                            checks.append(dict(kind=kind, case=case.name, round=iteration,
                                               result='rejected', reason=str(error)))
                            save()
                            print(f'{iteration} {kind:13s} {case.name:22s} REJECTED: {error}', flush=True)
                            if kind in ('direct', 'restai', 'restai_before', 'restai_features', 'restai_observed'):
                                raise
                            continue
                        checks.append(dict(kind=kind, case=case.name, round=iteration, result='pass', **semantics))
                        save()
                        levels = [1] if case.group == 'burst' else [32] if case.group == 'paced' else concurrency
                        for count in levels:
                            def load(duration):
                                command = [str(args.bench.resolve()), '-url='+url, '-model='+model,
                                           '-stream='+str(case.stream).lower(), '-tokens='+str(case.tokens),
                                           '-content='+str(case.content), '-concurrency='+str(count),
                                           '-duration='+str(duration)+'s']
                                return subprocess.run(command, env=baseenv, capture_output=True, text=True, timeout=duration+60)
                            warm = load(.5)
                            if warm.returncode:
                                raise RuntimeError(f'{kind} {case.name} warmup: {warm.stdout} {warm.stderr}')
                            before = usage.read(process.pid) if usage and process else None
                            before_stats = stats(upstream)
                            mock_before = usage.read(mock.pid) if usage else None
                            samples, finish = [], threading.Event()
                            def sample():
                                while not finish.is_set():
                                    if usage and process:
                                        value = usage.read(process.pid)
                                        if value:
                                            samples.append(value)
                                    finish.wait(.05)
                            sampler = threading.Thread(target=sample)
                            sampler.start()
                            try:
                                measured = load(max(args.duration, args.burst_duration) if case.group == 'burst' else args.duration)
                            finally:
                                finish.set()
                                sampler.join()
                            after = usage.read(process.pid) if usage and process else None
                            delta = stats_delta(before_stats, stats(upstream))
                            mock_after = usage.read(mock.pid) if usage else None
                            if not measured.stdout:
                                raise RuntimeError(measured.stderr)
                            row = json.loads(measured.stdout)
                            row.update(kind=kind, case=case.name, round=iteration, upstream_requests=delta,
                                       loadavg=os.getloadavg() if hasattr(os, 'getloadavg') else None)
                            upstream_count = sum(sum(v.values()) for v in delta.values())
                            if mock_before and mock_after:
                                row['mock_cpu_cores'] = (mock_after['cpu_s']-mock_before['cpu_s'])/row['elapsed_s']
                            row['loadgen_cpu_cores_including_startup'] = row['loadgen_cpu_s_including_startup']/row['elapsed_s']
                            row['one_upstream_per_request'] = upstream_count == row['requests'] + row['errors']
                            row['upstream_same_stream_mode'] = all(
                                value['json' if case.stream else 'sse'] == 0 for value in delta.values())
                            if before and after and samples:
                                cpu = after['cpu_s'] - before['cpu_s']
                                row.update(gateway_cpu_ms_per_request=cpu*1000/max(row['requests'], 1),
                                           gateway_cpu_cores=cpu/row['elapsed_s'],
                                           rss_peak_mib=max(v['rss_mib'] for v in samples))
                            records.append(row)
                            save()
                            print(f'{iteration} {kind:13s} {case.name:22s} c={count:3d} '
                                  f'RPS={row["rps"]:9.1f} p99={row["latency_p99_ms"]:9.3f} '
                                  f'CPU={row.get("gateway_cpu_ms_per_request", 0):8.3f} '
                                  f'RSS={row.get("rss_peak_mib", 0):7.1f} errors={row["errors"]}', flush=True)
                            if measured.returncode or not row['one_upstream_per_request'] or not row['upstream_same_stream_mode']:
                                raise RuntimeError(f'load failure or caching/retry detected: {row}')
                    finally:
                        stop(process)
                        if logfile:
                            logfile.close()
        metadata['completed'] = True
        metadata['load_end'] = os.getloadavg() if hasattr(os, 'getloadavg') else None
        save()
    finally:
        stop(mock)
        mock_file.close()


if __name__ == '__main__':
    main()
