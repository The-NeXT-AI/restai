#!/usr/bin/env python3
"""Same verified HTTPS upstream matrix across fixed Rust AI gateway versions.

Uses the existing https_bench.go fixtures and benchmark_https.py scenario matrix.
Never modifies system trust, disables TLS verification, or retries a sample.
"""
import argparse
from dataclasses import dataclass
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import ssl
import statistics
import subprocess
import threading
import time
import urllib.error
import urllib.request

import benchmark_gateways as common
import benchmark_https as https

ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Contender:
    name: str
    product: str
    binary: Path | None
    shards: int | None = None
    max_shards: int | None = None
    target_requests: int = 100


def configuration(contender, scenario, upstream, port, ca):
    if contender.product == 'restai':
        text = https.gateway_config(scenario, upstream, port, ca, contender.shards)
        if contender.max_shards is not None:
            text = (f'upstream_pool_max_shards = {contender.max_shards}\n'
                    f'upstream_pool_target_requests = {contender.target_requests}\n') + text
        return text
    text = common.gateway_config(contender.product, scenario.case, upstream, port, 2)
    if contender.product == 'agentgateway':
        config = json.loads(text)
        if ca:
            config['llm']['models'][0]['backendTLS'] = {'root': str(ca)}
        return json.dumps(config, indent=2)
    return text


def environment(contender, directory, ca):
    result = common.clean_env(directory / 'home', 2)
    if ca and contender.product == 'tensorzero':
        # The only source patch to the fixed TensorZero binary. No insecure mode.
        result['TENSORZERO_BENCH_CA_FILE'] = str(ca)
    return result


def start_gateway(contender, directory, scenario, upstream, ca):
    directory.mkdir(parents=True)
    port = common.free_port()
    suffix = 'toml' if contender.product in ('restai', 'tensorzero') else 'json'
    config = directory / ('gateway.' + suffix)
    config.write_text(configuration(contender, scenario, upstream, port, ca))
    logpath = directory / 'gateway.log'
    logfile = logpath.open('w')
    flag = '-f' if contender.product == 'agentgateway' else '--config-file' if contender.product == 'tensorzero' else '--config'
    process = subprocess.Popen([str(contender.binary), flag, str(config)], cwd=directory,
                               env=environment(contender, directory, ca), stdout=logfile,
                               stderr=logfile, preexec_fn=https.raise_child_fd_limit)
    try:
        common.wait_ready(process, port, logpath)
    except BaseException:
        common.stop(process)
        logfile.close()
        raise
    url, model = common.target(contender.product, scenario.case, upstream, port)
    return process, logfile, url, model


def semantic_request(url, model, scenario, body_path=None, ca=None, bench=None):
    case = scenario.case
    body = {'model': model, 'messages': [{'role': 'user', 'content': 'x' * case.content}],
            'max_tokens': 32768, 'stream': case.stream}
    if case.stream:
        body['stream_options'] = {'include_usage': True}
    if bench and url.startswith('https:'):
        assert body_path is not None and ca is not None
        cmd = [str(bench), '-mode=load', '-url='+url, '-model='+model, '-ca-file='+str(ca),
               '-duration=1ms', '-warmup=0s', '-once=true', '-concurrency=1',
               '-stream='+str(case.stream).lower(), '-tokens='+str(case.tokens), '-sample-body='+str(body_path)]
        result = subprocess.run(cmd, input='\n', capture_output=True, text=True, timeout=650,
                                env=common.clean_env(body_path.parent/'semantic-load-home', 2),
                                preexec_fn=https.raise_child_fd_limit)
        (body_path.parent/'semantic-load.stdout').write_text(result.stdout)
        (body_path.parent/'semantic-load.stderr').write_text(result.stderr)
        if result.returncode:
            raise AssertionError(result.stdout + result.stderr)
        measured = json.loads(result.stdout.splitlines()[-1])
        assert measured['requests'] == 1 and measured['errors'] == 0, measured
        return common.validate_payload(body_path.read_bytes(), case.stream, case.tokens, case.group == 'burst')
    request = urllib.request.Request(url, json.dumps(body).encode(),
                                     {'Content-Type': 'application/json', 'Authorization': 'Bearer mock-only'})
    context = ssl.create_default_context(cafile=str(ca)) if ca else ssl.create_default_context()
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context))
    with opener.open(request, timeout=600) as response:
        payload = response.read()
    if body_path:
        body_path.write_bytes(payload)
    return common.validate_payload(payload, case.stream, case.tokens, case.group == 'burst')


def check_capture(captured, contender, scenario):
    semantic = common.validate_upstream(captured, scenario.case, contender.product == 'direct')
    expected = 'HTTP/2.0' if scenario.protocol == 'h2' else 'HTTP/1.1'
    assert captured[0]['http_version'] == expected, captured
    assert captured[0]['tls_version'] == 0x0304, captured
    return semantic


def verify_trust(contender, bench, certs, directory):
    """Positive route control first; negative tests require 0 upstream POSTs."""
    scenario = https.SCENARIOS[0]
    checks = []
    for name, wrong_host, trust in [('trusted-ca', False, True), ('untrusted-ca', False, False),
                                    ('wrong-hostname', True, True)]:
        run = directory / name
        mock, ml, upstream, admin = https.start_mock(bench, certs, run / 'mock', scenario, wrong_host)
        gateway = logfile = None
        try:
            ca = certs / 'ca.pem' if trust else None
            if contender.product == 'direct':
                url, model = common.target('direct', scenario.case, upstream, 0)
            else:
                gateway, logfile, url, model = start_gateway(contender, run / 'gateway', scenario, upstream, ca)
            common.get_json(admin + '/capture-start')
            failure = None
            try:
                semantic_request(url, model, scenario, run / 'response.body', ca if contender.product == 'direct' else None, bench if contender.product == 'direct' and trust else None)
            except (urllib.error.URLError, AssertionError, TimeoutError) as error:
                failure = str(error)
            captured = common.get_json(admin + '/capture-stop')
            observed = common.get_json(admin + '/stats')
            (run / 'upstream.json').write_text(json.dumps(captured, indent=2))
            passed = failure is None and observed['requests'] == 1 if name == 'trusted-ca' else failure is not None and observed['requests'] == 0
            checks.append({'kind': contender.name, 'test': name, 'result': 'pass' if passed else 'rejected',
                           'failure': failure, 'upstream_posts': observed['requests']})
            if name == 'trusted-ca' and not passed:
                # An unsupported self-signed trust path is not a low RPS score.
                return False, checks
            assert passed, checks[-1]
        finally:
            common.stop(gateway)
            if logfile:
                logfile.close()
            common.stop(mock)
            ml.close()
    return True, checks


def summarize(records, rounds):
    result = []
    for key in sorted({(r['scenario'], r['kind']) for r in records}):
        rows = [r for r in records if (r['scenario'], r['kind']) == key]
        item = {'scenario': key[0], 'kind': key[1], 'rounds': len(rows),
                'requests': sum(r['requests'] for r in rows), 'errors': sum(r['errors'] for r in rows),
                'warmup_requests': sum(r['warmup_requests'] for r in rows),
                'warmup_errors': sum(r['warmup_errors'] for r in rows),
                'valid_for_comparison': len(rows) == rounds and all(r['valid_for_comparison'] for r in rows)}
        for field in ('rps', 'elapsed_s', 'latency_p50_ms', 'latency_p95_ms', 'latency_p99_ms',
                      'text_ttft_p50_ms', 'text_ttft_p99_ms', 'gateway_cpu_ms_per_request', 'gateway_cpu_cores',
                      'rss_peak_mib', 'mock_cpu_cores', 'loadgen_cpu_cores', 'connections_per_1000_requests',
                      'resumed_fraction_of_new_connections', 'upstream_live_connections', 'upstream_peak_active',
                      'upstream_per_connection_peak'):
            values = [r[field] for r in rows if r.get(field) is not None]
            if values:
                item[field] = statistics.median(values)
        item['rps_min'], item['rps_max'] = min(r['rps'] for r in rows), max(r['rps'] for r in rows)
        result.append(item)
    return result


def run_sample(contender, scenario, iteration, binary_bench, certs, directory, duration, usage, check, preconnect=False):
    mock, ml, upstream, admin = https.start_mock(binary_bench, certs, directory / 'mock', scenario)
    gateway = logfile = load = None
    try:
        if contender.product == 'direct':
            url, model = common.target('direct', scenario.case, upstream, 0)
        else:
            gateway, logfile, url, model = start_gateway(contender, directory / 'gateway', scenario, upstream, certs / 'ca.pem')
        if scenario.wave:
            common.get_json(admin + '/capture-start')
        else:
            common.get_json(admin + '/capture-start')
            try:
                semantics = semantic_request(url, model, scenario, directory / 'semantic-response.body',
                                              certs / 'ca.pem' if contender.product == 'direct' else None,
                                              binary_bench if contender.product == 'direct' else None)
            finally:
                captured = common.get_json(admin + '/capture-stop')
                (directory / 'semantic-upstream.json').write_text(json.dumps(captured, indent=2))
            semantics.update(check_capture(captured, contender, scenario))
            check.update(result='pass', phase='before timing', **semantics)
        command = [str(binary_bench), '-mode=load', '-url=' + url, '-model=' + model,
                   f'-duration={duration}s', f'-warmup={0 if scenario.wave else 1}s',
                   f'-concurrency={scenario.concurrency}', f'-stream={str(scenario.stream).lower()}',
                   f'-tokens={scenario.case.tokens}', f'-once={str(scenario.wave).lower()}',
                   '-sample-body=' + str(directory / 'measured-sample.body')]
        if preconnect:
            assert scenario.wave and contender.product != 'direct'
            command.append('-preconnect=' + str(scenario.concurrency))
        if contender.product == 'direct':
            command.append('-ca-file=' + str(certs / 'ca.pem'))
        env = common.clean_env(directory / 'load-home', 2)
        load = subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True, preexec_fn=https.raise_child_fd_limit)
        first = load.stdout.readline()
        (directory / 'warmup.json').write_text(first)
        warmed = json.loads(first)
        assert warmed.get('warmed'), warmed
        warmup = warmed.get('warmup') or {}
        before_stats = common.get_json(admin + '/stats')
        if preconnect:
            assert before_stats['requests'] == 0 and warmed['preconnected'] == scenario.concurrency, (before_stats, warmed)
        gateway_before = usage.read(gateway.pid) if usage and gateway else None
        mock_before = usage.read(mock.pid) if usage else None
        samples, stop = [], threading.Event()
        def sample():
            while not stop.is_set():
                if usage and gateway:
                    value = usage.read(gateway.pid)
                    if value:
                        samples.append(value)
                stop.wait(.05)
        sampler = threading.Thread(target=sample)
        sampler.start()
        try:
            load.stdin.write('\n')
            load.stdin.flush()
            stdout, stderr = load.communicate(timeout=duration + (650 if scenario.wave else 180))
        finally:
            stop.set()
            sampler.join()
        (directory / 'load.stdout').write_text(stdout)
        (directory / 'load.stderr').write_text(stderr)
        gateway_after = usage.read(gateway.pid) if usage and gateway else None
        mock_after = usage.read(mock.pid) if usage else None
        measured = json.loads(stdout)
        sample_path = directory / 'measured-sample.body'
        semantic_ok = False
        if sample_path.exists():
            full_semantics = common.validate_payload(sample_path.read_bytes(), scenario.stream,
                                                    scenario.case.tokens, scenario.group == 'burst')
            semantic_ok = True
            if scenario.wave:
                captured = common.get_json(admin + '/capture-stop')
                (directory / 'semantic-upstream.json').write_text(json.dumps(captured, indent=2))
                for item in captured:
                    check_capture([item], contender, scenario)
                measured['captured_wave_requests'] = len(captured)
                check.update(result='pass', phase='complete measured wave, checked after timing', **full_semantics)
        if not semantic_ok:
            check.update(result='rejected', reason='no complete successful measured response')
        after_stats = common.get_json(admin + '/stats')
        delta = {k: after_stats[k] - before_stats[k] for k in ('requests', 'json', 'sse', 'h1', 'h2', 'tls13', 'handshakes', 'resumed', 'accepted')}
        expected = 'h2' if scenario.protocol == 'h2' else 'h1'
        measured.update(kind=contender.name, product=contender.product, scenario=scenario.name, round=iteration,
                        protocol=scenario.protocol, upstream_delta=delta, load_exit_code=load.returncode,
                        warmup_requests=warmup.get('requests', 0), warmup_errors=warmup.get('errors', 0),
                        warmup_error_examples=warmup.get('error_examples'), upstream_live_connections=after_stats['live'],
                        upstream_peak_active=after_stats['peak'], upstream_per_connection_peak=after_stats['per_connection_peak'],
                        one_upstream_per_request=delta['requests'] == measured['requests'] + measured['errors'],
                        correct_http_version=delta[expected] == delta['requests'],
                        correct_tls=delta['tls13'] == delta['requests'],
                        correct_stream_mode=delta['json' if scenario.stream else 'sse'] == 0,
                        complete_measured_semantics=semantic_ok,
                        upstream_posts_before_measurement=before_stats['requests'],
                        connections_per_1000_requests=delta['handshakes'] * 1000 / max(1, measured['requests']),
                        resumed_fraction_of_new_connections=delta['resumed'] / max(1, delta['handshakes']),
                        loadgen_cpu_cores=measured['loadgen_cpu_s'] / measured['elapsed_s'], loadavg=os.getloadavg())
        if usage and mock_before and mock_after:
            measured['mock_cpu_cores'] = (mock_after['cpu_s'] - mock_before['cpu_s']) / measured['elapsed_s']
        if gateway_before and gateway_after and samples:
            cpu = gateway_after['cpu_s'] - gateway_before['cpu_s']
            measured.update(gateway_cpu_ms_per_request=cpu * 1000 / max(1, measured['requests']),
                            gateway_cpu_cores=cpu / measured['elapsed_s'], rss_peak_mib=max(s['rss_mib'] for s in samples))
        measured['valid_for_comparison'] = (load.returncode == 0 and measured['errors'] == 0 and measured['one_upstream_per_request']
                                            and measured['correct_http_version'] and measured['correct_tls'] and measured['correct_stream_mode']
                                            and semantic_ok and (not preconnect or (measured.get('preconnected') == scenario.concurrency and measured.get('preconnect_unused') == 0 and measured.get('preconnect_fallback_dials') == 0))
                                            and (scenario.protocol != 'h2' or after_stats['per_connection_peak'] <= scenario.max_streams))
        return measured
    finally:
        common.stop(load)
        common.stop(gateway)
        if logfile:
            logfile.close()
        common.stop(mock)
        ml.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bench', type=Path, required=True)
    parser.add_argument('--restai', type=Path, required=True)
    parser.add_argument('--agentgateway', type=Path)
    parser.add_argument('--tensorzero', type=Path)
    parser.add_argument('--helicone', type=Path)
    parser.add_argument('--certs', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--provenance', type=Path)
    parser.add_argument('--cases', default=','.join(s.name for s in https.SCENARIOS if not s.name.startswith('h2_long')))
    parser.add_argument('--kinds', default='direct,restai,restai_sharded,agentgateway,tensorzero,helicone')
    parser.add_argument('--rounds', type=int, default=3)
    parser.add_argument('--duration', type=float, default=4)
    parser.add_argument('--downstream-preconnect', action='store_true', help='wave-only supplement: pace downstream TCP setup, no upstream POST before timing')
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1 or args.duration <= 0:
        parser.error('assertions must be enabled; rounds and duration must be positive')
    names = args.cases.split(',')
    scenarios = [s for s in https.SCENARIOS if s.name in names]
    if args.downstream_preconnect and any(not s.wave for s in scenarios):
        parser.error('downstream-preconnect is only valid for wave scenarios')
    if len(scenarios) != len(names):
        parser.error('unknown/duplicate scenario')
    contenders = [Contender('direct', 'direct', None), Contender('restai', 'restai', args.restai.resolve(), 1),
                  Contender('restai_sharded', 'restai', args.restai.resolve(), 4)]
    contenders += [Contender(n, n, getattr(args, n).resolve()) for n in ('agentgateway', 'tensorzero', 'helicone') if getattr(args, n)]
    selected = args.kinds.split(',')
    if any(n not in ('direct','restai','restai_sharded','agentgateway','tensorzero','helicone') for n in selected):
        parser.error('unknown kind')
    contenders = [c for c in contenders if c.name in selected]
    if not contenders:
        parser.error('no configured contenders selected')
    bench, certs, output = args.bench.resolve(), args.certs.resolve(), args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    run = output.parent / (output.stem + '-artifacts')
    run.mkdir(exist_ok=False)
    usage = common.DarwinUsage() if platform.system() == 'Darwin' else None
    metadata = {'date': datetime.datetime.now().astimezone().isoformat(), 'platform': platform.platform(),
                'duration_s': args.duration, 'rounds': args.rounds, 'workers': 2, 'mock_workers': 2, 'loadgen_workers': 2,
                'downstream_preconnect': args.downstream_preconnect,
                'downstream_preconnect_definition': 'N TCP sockets opened at 2ms intervals before timing; no HTTP request sent; all used with zero fallback dials' if args.downstream_preconnect else None,
                'fd_limit_children': 8192, 'load_start': os.getloadavg(), 'scenarios': [s.__dict__ for s in scenarios],
                'contenders': [{'kind': c.name, 'product': c.product, 'pool_shards': c.shards} for c in contenders],
                'binary_sha256': {c.name: hashlib.sha256(c.binary.read_bytes()).hexdigest() for c in contenders if c.binary},
                'bench_sha256': hashlib.sha256(bench.read_bytes()).hexdigest(), 'ca_sha256': hashlib.sha256((certs / 'ca.pem').read_bytes()).hexdigest(),
                'harness_sha256': {n: hashlib.sha256((ROOT/'scripts'/n).read_bytes()).hexdigest() for n in ('https_bench.go','benchmark_https_gateways.py','benchmark_https.py','benchmark_gateways.py')},
                'downstream': 'HTTP/1.1 loopback; Direct instead connects to upstream HTTPS using the same loadgen',
                'upstream': 'server-enforced verified TLS1.3 + H1/H2; hostname verification on; system trust unchanged',
                'load_model': 'closed-loop; same-client 1s warmup drained before timing; completion drain in denominator; waves have no warmup',
                'ranking_policy': 'all steady-state samples error-free and semantically equivalent; every failed/skipped case retained; no retries of samples; warmup errors separate',
                'handshake_counter_definition': 'successful TLS connections observed carrying at least one POST',
                'cold_definition': 'one synchronized fresh H1 wave of 32 requests, server closes each connection, not sustained churn throughput',
                'wave_definition': 'one request per client, synchronized; includes establishment, queuing and complete output',
                'processing_delay_not_RTT': True}
    if args.provenance:
        metadata['provenance'] = json.loads(args.provenance.read_text())
    records, checks, attempts = [], [], []
    def save():
        output.write_text(json.dumps({'metadata': metadata, 'checks': checks, 'attempts': attempts,
                                      'records': records, 'summary': summarize(records,args.rounds)}, indent=2))
    save()
    available = []
    for contender in contenders:
        ok, trust_checks = verify_trust(contender, bench, certs, run/'trust'/contender.name)
        checks.extend(trust_checks)
        save()
        if ok:
            available.append(contender)
        else:
            print(f'{contender.name}: SKIP all timed tests: private CA trust unavailable', flush=True)
    assert available, 'no contender passed positive/negative TLS validation'
    metadata['tls_eligible_kinds'] = [c.name for c in available]
    save()
    for index, scenario in enumerate(scenarios):
        for iteration in range(args.rounds):
            offset = (index + iteration) % len(available)
            order = available[offset:] + available[:offset]
            if iteration % 2:
                order.reverse()
            for contender in order:
                directory = run / f'{scenario.name}-{iteration}-{contender.name}'
                check = {'kind':contender.name,'scenario':scenario.name,'round':iteration}
                try:
                    measured = run_sample(contender,scenario,iteration,bench,certs,directory,args.duration,usage,check,args.downstream_preconnect)
                except (AssertionError, urllib.error.URLError, TimeoutError, RuntimeError, subprocess.TimeoutExpired) as error:
                    check.update(result='rejected', reason=str(error))
                    checks.append(check)
                    attempts.append(dict(kind=contender.name,scenario=scenario.name,round=iteration,result='rejected',reason=str(error)))
                    save()
                    print(f'{iteration} {contender.name:16s} {scenario.name:25s} REJECTED {error}',flush=True)
                    continue
                checks.append(check)
                records.append(measured)
                attempts.append(dict(kind=contender.name,scenario=scenario.name,round=iteration,
                                     result='pass' if measured['valid_for_comparison'] else 'invalid-measured'))
                save()
                print(f'{iteration} {contender.name:16s} {scenario.name:25s} RPS={measured["rps"]:9.1f} '
                      f'p99={measured["latency_p99_ms"]:9.2f} CPU={measured.get("gateway_cpu_ms_per_request",0):7.3f} '
                      f'RSS={measured.get("rss_peak_mib",0):6.1f} conn={measured["upstream_live_connections"]:4d} '
                      f'errors={measured["errors"]} warmup_errors={measured["warmup_errors"]} '
                      f'{"VALID" if measured["valid_for_comparison"] else "INVALID FOR RANKING"}',flush=True)
    metadata.update(completed=True,load_end=os.getloadavg())
    save()


if __name__ == '__main__':
    main()
