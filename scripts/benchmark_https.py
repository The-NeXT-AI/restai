#!/usr/bin/env python3
"""Verified local HTTPS upstream A/B benchmark. No paid APIs or system CA changes.

The downstream/load generator remains HTTP/1.1; only the upstream is TLS/H1 or
TLS/H2. Client pools stay warm within each sample. Server counters prove the
actual negotiated protocol, successful connection count and request parity.
"""
import argparse
from dataclasses import dataclass
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import threading
import time
import urllib.error

try:
    import resource
except ImportError:  # Windows can still test pure configuration/statistics helpers.
    resource = None

import benchmark_gateways as common

ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Scenario:
    name: str
    protocol: str
    concurrency: int
    group: str = 'json'
    convert: bool = False
    stream: bool = False
    max_streams: int = 256
    cold: bool = False
    delay_ms: int = 0
    pace_ms: int = 10
    wave: bool = False

    @property
    def case(self):
        return common.Case(self.name, self.group, self.convert, self.stream,
                           tokens=20000 if self.group == 'burst' else 32)


SCENARIOS = [
    Scenario('h1_json_hot_32', 'h1', 32),
    Scenario('h1_json_hot_256', 'h1', 256),
    Scenario('h1_json_cold_32', 'h1', 32, cold=True, wave=True),
    Scenario('h2_json_hot_32', 'h2', 32),
    Scenario('h2_json_hot_256', 'h2', 256),
    Scenario('h2_json_hot_1024', 'h2', 1024),
    Scenario('h2_json_limited_256', 'h2', 256, max_streams=32, delay_ms=20),
    Scenario('h1_sse_paced_256', 'h1', 256, 'paced', stream=True),
    Scenario('h2_sse_convert_32', 'h2', 32, 'small', convert=True, stream=True),
    Scenario('h2_sse_convert_256', 'h2', 256, 'small', convert=True, stream=True),
    Scenario('h2_sse_paced_256', 'h2', 256, 'paced', convert=True, stream=True, max_streams=32),
    Scenario('h2_sse_paced_1024', 'h2', 1024, 'paced', convert=True, stream=True, max_streams=32),
    Scenario('h2_sse_burst_1', 'h2', 1, 'burst', convert=True, stream=True),
    Scenario('h2_long_wave_1024', 'h2', 1024, 'long', convert=True, stream=True, pace_ms=1000, wave=True, max_streams=128),
]


def raise_child_fd_limit():
    if resource is None:
        raise RuntimeError('HTTPS benchmark execution requires Unix resource limits')
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    limit = 8192 if hard == resource.RLIM_INFINITY else min(8192, hard)
    resource.setrlimit(resource.RLIMIT_NOFILE, (limit, hard))


def gateway_config(scenario, upstream, port, ca, shards=None):
    text = common.gateway_config('restai', scenario.case, upstream, port, 2)
    # Same CA, request quotas and worker counts for all contenders.
    prefix = f'upstream_ca_file = {json.dumps(str(ca))}\n' if ca else ''
    if shards is not None:
        prefix += f'upstream_pool_shards = {shards}\n'
    return prefix + text.replace('shutdown_timeout_secs = 2',
                               'shutdown_timeout_secs = 2\nupstream_header_timeout_secs = ' + ('600' if scenario.wave else '120'))


def start_gateway(binary, directory, scenario, upstream, ca, shards):
    directory.mkdir(parents=True)
    port = common.free_port()
    config = directory / 'gateway.toml'
    config.write_text(gateway_config(scenario, upstream, port, ca, shards))
    logpath = directory / 'gateway.log'
    logfile = logpath.open('w')
    process = subprocess.Popen([str(binary), '--config', str(config)],
                               env=common.clean_env(directory / 'home', 2),
                               stdout=logfile, stderr=logfile, preexec_fn=raise_child_fd_limit)
    try:
        common.wait_ready(process, port, logpath)
    except BaseException:
        common.stop(process)
        logfile.close()
        raise
    return process, logfile, f'http://127.0.0.1:{port}/v1/chat/completions'


def start_mock(bench, certs, directory, scenario, wrong_host=False):
    directory.mkdir(parents=True)
    port, admin = common.free_port(), common.free_port()
    logpath = directory / 'mock.log'
    logfile = logpath.open('w')
    name = 'wrong-host' if wrong_host else 'server'
    command = [str(bench), '-mode=mock', f'-addr=127.0.0.1:{port}', f'-admin=127.0.0.1:{admin}',
               f'-cert={certs / (name + ".pem")}', f'-key={certs / (name + "-key.pem")}',
               f'-protocol={scenario.protocol}', f'-max-streams={scenario.max_streams}',
               f'-close={str(scenario.cold).lower()}', f'-pace={scenario.pace_ms}ms',
               f'-header-delay={scenario.delay_ms}ms']
    environment = common.clean_env(directory / 'home', 2)
    environment['GOMAXPROCS'] = '2'
    process = subprocess.Popen(command, env=environment, stdout=logfile, stderr=logfile,
                               preexec_fn=raise_child_fd_limit)
    try:
        common.wait_ready(process, admin, logpath)
    except BaseException:
        common.stop(process)
        logfile.close()
        raise
    return process, logfile, f'https://127.0.0.1:{port}', f'http://127.0.0.1:{admin}'


def verify_negative_tls(bench, binary, certs, directory, shards=None):
    """Both trust failure and hostname mismatch must fail before any POST arrives."""
    results = []
    scenario = SCENARIOS[0]
    for name, wrong_host, trust in [('untrusted-ca', False, False), ('wrong-hostname', True, True)]:
        run = directory / name
        mock, ml, upstream, admin = start_mock(bench, certs, run / 'mock', scenario, wrong_host)
        gateway = logfile = None
        try:
            gateway, logfile, url = start_gateway(binary, run / 'gateway', scenario, upstream,
                                                   certs / 'ca.pem' if trust else None, shards)
            try:
                common.semantic_check(url, 'mock-model', scenario.case)
                raise AssertionError(f'{name}: invalid certificate unexpectedly accepted')
            except urllib.error.HTTPError as error:
                assert error.code == 502, (name, error.code)
            observed = common.get_json(admin + '/stats')
            assert observed['requests'] == 0, observed
            results.append({'test': name, 'result': 'pass', 'downstream_status': 502,
                            'upstream_posts': observed['requests']})
        finally:
            common.stop(gateway)
            if logfile:
                logfile.close()
            common.stop(mock)
            ml.close()
    return results


def summarize(records):
    result = []
    for key in sorted({(r['scenario'], r['kind']) for r in records}):
        rows = [r for r in records if (r['scenario'], r['kind']) == key]
        item = {'scenario': key[0], 'kind': key[1], 'rounds': len(rows),
                'requests': sum(r['requests'] for r in rows), 'errors': sum(r['errors'] for r in rows),
                'warmup_requests': sum(r.get('warmup_requests', 0) for r in rows),
                'warmup_errors': sum(r.get('warmup_errors', 0) for r in rows),
                'valid_for_comparison': all(r.get('valid_for_comparison', r['errors'] == 0) for r in rows)}
        for field in ('rps', 'latency_p50_ms', 'latency_p95_ms', 'latency_p99_ms',
                      'text_ttft_p50_ms', 'text_ttft_p99_ms', 'gateway_cpu_ms_per_request',
                      'rss_peak_mib', 'mock_cpu_cores', 'loadgen_cpu_cores', 'connections_per_1000_requests',
                      'resumed_fraction_of_new_connections', 'upstream_live_connections'):
            values = [r[field] for r in rows if field in r]
            if values:
                item[field] = statistics.median(values)
        item['rps_min'], item['rps_max'] = min(r['rps'] for r in rows), max(r['rps'] for r in rows)
        result.append(item)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bench', type=Path, required=True)
    parser.add_argument('--baseline', type=Path, required=True)
    parser.add_argument('--after', type=Path)
    parser.add_argument('--after-shards', type=int, default=4)
    parser.add_argument('--certs', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--cases', default=','.join(s.name for s in SCENARIOS))
    parser.add_argument('--duration', type=float, default=4)
    parser.add_argument('--rounds', type=int, default=3)
    parser.add_argument('--skip-negative', action='store_true')
    parser.add_argument('--record-failures', action='store_true', help='retain failed samples and complete the matrix; never rank failed cases')
    args = parser.parse_args()
    if not __debug__:
        parser.error('assertions must remain enabled')
    if not 1 <= args.after_shards <= 16:
        parser.error('after-shards must be 1..=16')
    if args.rounds < 1 or args.duration <= 0:
        parser.error('rounds/duration must be positive')
    names = args.cases.split(',')
    scenarios = [s for s in SCENARIOS if s.name in names]
    if len(scenarios) != len(names):
        parser.error('unknown/duplicate scenario')
    binaries = {'before': args.baseline.resolve()}
    if args.after:
        binaries['after'] = args.after.resolve()
    bench, certs, output = args.bench.resolve(), args.certs.resolve(), args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    run = output.parent / (output.stem + '-artifacts')
    run.mkdir(exist_ok=False)
    usage = common.DarwinUsage() if platform.system() == 'Darwin' else None
    metadata = {'date': datetime.datetime.now().astimezone().isoformat(), 'platform': platform.platform(),
                'duration_s': args.duration, 'rounds': args.rounds, 'workers': 2, 'mock_workers': 2,
                'loadgen_workers': 2, 'fd_limit_children': 8192, 'load_start': os.getloadavg(),
                'tls_verification': 'private CA explicitly trusted; hostname verification enabled; system trust unchanged',
                'upstream_protocol_enforced_by_server': True, 'downstream': 'HTTP/1.1 loopback',
                'record_failures': args.record_failures,
                'pool_shards': {'before': 1, 'after': args.after_shards if args.after else None},
                'cold_definition': 'one synchronized wave of 32 H1 requests on a fresh gateway; no warmup; upstream closes each connection; not a sustained connection-churn throughput test',
                'warmup_policy': 'one same-client warmup, drained; all errors recorded separately, no retries or successful-run selection; steady-state errors invalidate ranking; record-failures retains the full matrix',
                'wave_definition': 'one synchronized request per worker, no warmup, includes connection establishment and complete stream',
                'handshake_counter_definition': 'successful TLS connections observed carrying at least one POST',
                'binary_sha256': {k: hashlib.sha256(p.read_bytes()).hexdigest() for k, p in {**binaries, 'bench': bench}.items()},
                'harness_sha256': {name: hashlib.sha256((ROOT / 'scripts' / name).read_bytes()).hexdigest()
                                   for name in ('benchmark_https.py', 'https_bench.go', 'benchmark_gateways.py')},
                'ca_sha256': hashlib.sha256((certs / 'ca.pem').read_bytes()).hexdigest(),
                'scenarios': [s.__dict__ for s in scenarios]}
    records, checks = [], []
    def save():
        output.write_text(json.dumps({'metadata': metadata, 'checks': checks, 'records': records,
                                      'summary': summarize(records)}, indent=2))
    save()
    if not args.skip_negative:
        checks.extend(verify_negative_tls(bench, binaries['before'], certs, run / 'negative-before'))
        if args.after:
            checks.extend(verify_negative_tls(bench, binaries['after'], certs, run / 'negative-after', args.after_shards))
        save()
    for index, scenario in enumerate(scenarios):
        for iteration in range(args.rounds):
            order = list(binaries)
            if (index + iteration) % 2:
                order.reverse()
            for kind in order:
                directory = run / f'{scenario.name}-{iteration}-{kind}'
                mock, ml, upstream, admin = start_mock(bench, certs, directory / 'mock', scenario)
                gateway = logfile = load = None
                try:
                    gateway, logfile, url = start_gateway(binaries[kind], directory / 'gateway', scenario, upstream,
                                                          certs / 'ca.pem', args.after_shards if kind == 'after' else None)
                    if scenario.wave:
                        common.get_json(admin + '/capture-start')
                    if not scenario.wave:
                        common.get_json(admin + '/capture-start')
                        semantics = common.semantic_check(url, 'mock-model', scenario.case,
                                                            directory / 'semantic-response.body')
                        captured = common.get_json(admin + '/capture-stop')
                        semantics.update(common.validate_upstream(captured, scenario.case))
                        assert captured[0]['http_version'] == ('HTTP/2.0' if scenario.protocol == 'h2' else 'HTTP/1.1')
                        (directory / 'semantic-upstream.json').write_text(json.dumps(captured, indent=2))
                        checks.append(dict(scenario=scenario.name, kind=kind, round=iteration, result='pass', **semantics))
                    # Warmup is performed using the same load-client/pool, before CPU and stats snapshots.
                    command = [str(bench), '-mode=load', '-url=' + url, f'-duration={args.duration}s',
                               f'-warmup={0 if scenario.cold or scenario.wave else 1}s',
                               f'-concurrency={scenario.concurrency}', f'-stream={str(scenario.stream).lower()}',
                               f'-tokens={scenario.case.tokens}', f'-once={str(scenario.wave).lower()}',
                               '-sample-body=' + str(directory / 'measured-sample.body')]
                    env = common.clean_env(directory / 'load-home', 2)
                    load = subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                            stderr=subprocess.PIPE, text=True, preexec_fn=raise_child_fd_limit)
                    warmed = json.loads(load.stdout.readline())
                    if not warmed.get('warmed'):
                        (directory / 'warmup-failure.json').write_text(json.dumps(warmed, indent=2))
                        raise AssertionError(warmed)
                    (directory / 'warmup.json').write_text(json.dumps(warmed, indent=2))
                    warmup = warmed.get('warmup') or {}
                    before_stats = common.get_json(admin + '/stats')
                    gateway_before = usage.read(gateway.pid) if usage else None
                    mock_before = usage.read(mock.pid) if usage else None
                    samples, stop = [], threading.Event()
                    def sample():
                        while not stop.is_set():
                            if usage:
                                value = usage.read(gateway.pid)
                                if value:
                                    samples.append(value)
                            stop.wait(.05)
                    sampler = threading.Thread(target=sample)
                    sampler.start()
                    try:
                        load.stdin.write('\n')
                        load.stdin.flush()
                        stdout, stderr = load.communicate(timeout=args.duration + (600 if scenario.wave else 180))
                    finally:
                        stop.set()
                        sampler.join()
                    gateway_after = usage.read(gateway.pid) if usage else None
                    mock_after = usage.read(mock.pid) if usage else None
                    measured = json.loads(stdout)
                    sample_semantics = common.validate_payload((directory / 'measured-sample.body').read_bytes(),
                                                               scenario.stream, scenario.case.tokens, scenario.group == 'burst')
                    if scenario.wave:
                        captured = common.get_json(admin + '/capture-stop')
                        assert len(captured) == measured['requests'], (len(captured), measured)
                        for captured_request in captured:
                            common.validate_upstream([captured_request], scenario.case)
                        (directory / 'semantic-upstream.json').write_text(json.dumps(captured, indent=2))
                        checks.append(dict(scenario=scenario.name, kind=kind, round=iteration,
                                           result='pass', phase='complete measured sample after timing', **sample_semantics))
                    after_stats = common.get_json(admin + '/stats')
                    delta = {k: after_stats[k] - before_stats[k] for k in ('requests', 'json', 'sse', 'h1', 'h2', 'tls13', 'handshakes', 'resumed', 'accepted')}
                    expected = 'h2' if scenario.protocol == 'h2' else 'h1'
                    measured.update(kind=kind, scenario=scenario.name, round=iteration, upstream_delta=delta,
                                    warmup_requests=warmup.get('requests', 0), warmup_errors=warmup.get('errors', 0),
                                    warmup_error_examples=warmup.get('error_examples', []),
                                    upstream_live_connections=after_stats['live'], upstream_peak_active=after_stats['peak'],
                                    upstream_per_connection_peak=after_stats['per_connection_peak'],
                                    one_upstream_per_request=delta['requests'] == measured['requests'] + measured['errors'],
                                    correct_http_version=delta[expected] == delta['requests'],
                                    connections_per_1000_requests=delta['handshakes'] * 1000 / max(1, measured['requests']),
                                    resumed_fraction_of_new_connections=delta['resumed'] / max(1, delta['handshakes']),
                                    loadgen_cpu_cores=measured['loadgen_cpu_s'] / measured['elapsed_s'], loadavg=os.getloadavg())
                    if usage:
                        measured.update(gateway_cpu_ms_per_request=(gateway_after['cpu_s'] - gateway_before['cpu_s']) * 1000 / max(1, measured['requests']),
                                        mock_cpu_cores=(mock_after['cpu_s'] - mock_before['cpu_s']) / measured['elapsed_s'],
                                        rss_peak_mib=max(s['rss_mib'] for s in samples))
                    measured['valid_for_comparison'] = measured['errors'] == 0 and measured['one_upstream_per_request'] and measured['correct_http_version']
                    records.append(measured)
                    save()
                    print(f'{iteration} {kind:6s} {scenario.name:26s} RPS={measured["rps"]:9.1f} '
                          f'p99={measured["latency_p99_ms"]:9.2f} CPU={measured.get("gateway_cpu_ms_per_request", 0):7.3f} '
                          f'RSS={measured.get("rss_peak_mib", 0):7.1f} conn={after_stats["live"]:4d} errors={measured["errors"]} warmup_errors={measured["warmup_errors"]}', flush=True)
                    assert measured['correct_http_version'] and delta['tls13'] == delta['requests'], measured
                    assert delta['requests'] <= measured['requests'] + measured['errors'], measured
                    if not measured['errors'] or not args.record_failures:
                        assert load.returncode == 0 and measured['errors'] == 0 and measured['one_upstream_per_request'], (measured, stderr)
                    else:
                        print('  INVALID FOR PERFORMANCE RANKING: failed requests retained', flush=True)
                    assert delta['json' if scenario.stream else 'sse'] == 0, measured
                    if scenario.protocol == 'h2':
                        assert after_stats['per_connection_peak'] <= scenario.max_streams, after_stats
                finally:
                    common.stop(load)
                    common.stop(gateway)
                    if logfile:
                        logfile.close()
                    common.stop(mock)
                    ml.close()
    metadata.update(completed=True, load_end=os.getloadavg())
    save()


if __name__ == '__main__':
    main()
