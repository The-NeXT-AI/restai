#!/usr/bin/env python3
"""Frozen-source HTTPS A/B and agentgateway control; no retries or best-of filtering.

Reuses benchmark_https_gateways.run_sample, trust/semantic checks, the Go binary,
certificate and exact existing scenarios. Pool controls alone differ for the
adaptive contender; the default after binary is also a regression control.
"""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import urllib.error

import benchmark_https_gateways as cross

ROOT = Path(__file__).resolve().parents[1]


def contenders(before, after, agent, max_shards=16, target=100):
    result = [cross.Contender('before', 'restai', before, 1),
              cross.Contender('before4', 'restai', before, 4),
              cross.Contender('after', 'restai', after, 1),
              cross.Contender('adaptive', 'restai', after, 1, max_shards, target)]
    if agent:
        result.append(cross.Contender('agentgateway', 'agentgateway', agent))
    return result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ('bench', 'before', 'after', 'certs', 'output'):
        p.add_argument('--'+name, type=Path, required=True)
    p.add_argument('--agentgateway', type=Path)
    p.add_argument('--cases', default=','.join(s.name for s in cross.https.SCENARIOS if not s.name.startswith('h2_long')))
    p.add_argument('--kinds', default='before,before4,after,adaptive,agentgateway')
    p.add_argument('--rounds', type=int, default=3)
    p.add_argument('--duration', type=float, default=4)
    p.add_argument('--pool-max-shards', type=int, default=16)
    p.add_argument('--pool-target', type=int, default=100)
    p.add_argument('--downstream-preconnect', action='store_true')
    a = p.parse_args()
    if not __debug__ or a.rounds < 1 or a.duration <= 0 or not 1 <= a.pool_max_shards <= 16 or not 1 <= a.pool_target <= 65536:
        p.error('assertions, positive rounds/duration, max shards 1..16 and target 1..65536 required')
    names = a.cases.split(',')
    scenarios = [s for s in cross.https.SCENARIOS if s.name in names]
    if len(names) != len(scenarios) or (a.downstream_preconnect and any(not s.wave for s in scenarios)):
        p.error('unknown/duplicate case or preconnect on a non-wave case')
    all_contenders = contenders(a.before.resolve(), a.after.resolve(), a.agentgateway.resolve() if a.agentgateway else None, a.pool_max_shards, a.pool_target)
    selected = a.kinds.split(',')
    if len(set(selected)) != len(selected) or set(selected)-{c.name for c in all_contenders}:
        p.error('unknown/duplicate contender or missing agent binary')
    chosen = [c for c in all_contenders if c.name in selected]
    bench, certs, output = a.bench.resolve(), a.certs.resolve(), a.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    artifact = output.parent/(output.stem+'-artifacts')
    artifact.mkdir(exist_ok=False)
    sources = ['benchmark_adaptive_https.py','benchmark_https_gateways.py','benchmark_https.py','benchmark_gateways.py','https_bench.go']
    meta = dict(date=datetime.datetime.now().astimezone().isoformat(), platform=platform.platform(),
                duration_s=a.duration, rounds=a.rounds, workers=2, mock_workers=2, loadgen_workers=2,
                scenarios=[s.__dict__ for s in scenarios], contenders=[dict(c.__dict__, binary=str(c.binary)) for c in chosen],
                binary_sha256={c.name:hashlib.sha256(c.binary.read_bytes()).hexdigest() for c in chosen},
                bench_sha256=hashlib.sha256(bench.read_bytes()).hexdigest(),
                ca_sha256=hashlib.sha256((certs/'ca.pem').read_bytes()).hexdigest(),
                harness_sha256={n:hashlib.sha256((ROOT/'scripts'/n).read_bytes()).hexdigest() for n in sources},
                downstream_preconnect=a.downstream_preconnect, fd_limit_children=8192, load_start=os.getloadavg(),
                ranking_policy='All rounds complete and zero measured errors; no sample retries. Warmup errors separately retained.',
                adaptive_budget='Per-origin per-worker independent Client pools; NOT a hard physical socket cap or discovered peer SETTINGS.',
                load_model='Same 1s warmup and 4s default closed-loop window, in-flight drain included; waves no warmup; preconnect setup excluded.')
    records, checks, attempts = [], [], []
    def save():
        output.write_text(json.dumps(dict(metadata=meta, checks=checks, attempts=attempts, records=records,
                                          summary=cross.summarize(records,a.rounds)),indent=2)+'\n')
    save()
    for c in chosen:
        ok, rows = cross.verify_trust(c, bench, certs, artifact/'trust'/c.name)
        checks.extend(rows); save()
        if not ok:
            raise RuntimeError(f'{c.name} rejected: cannot pass TLS positive/negative checks')
    usage = cross.common.DarwinUsage() if platform.system() == 'Darwin' else None
    for case_index, scenario in enumerate(scenarios):
        for iteration in range(a.rounds):
            offset = (case_index+iteration) % len(chosen)
            order = chosen[offset:]+chosen[:offset]
            if iteration % 2: order.reverse()
            for c in order:
                row = dict(kind=c.name,scenario=scenario.name,round=iteration)
                try:
                    measured = cross.run_sample(c,scenario,iteration,bench,certs,
                                                artifact/f'{scenario.name}-{iteration}-{c.name}',a.duration,usage,row,a.downstream_preconnect)
                except (AssertionError,urllib.error.URLError,TimeoutError,RuntimeError,ValueError,subprocess.TimeoutExpired) as error:
                    row.update(result='rejected',reason=str(error)); checks.append(row)
                    attempts.append(dict(row)); save()
                    print(f'{iteration} {c.name} {scenario.name} REJECTED {error}',flush=True)
                    continue
                checks.append(row); records.append(measured)
                attempts.append(dict(kind=c.name,scenario=scenario.name,round=iteration,
                                     result='pass' if measured['valid_for_comparison'] else 'invalid-measured'))
                save()
                print(f'{iteration} {c.name:12s} {scenario.name:24s} RPS={measured["rps"]:9.1f} '
                      f'p99={measured["latency_p99_ms"]:9.2f} RSS={measured.get("rss_peak_mib",0):6.1f} '
                      f'conn={measured["upstream_live_connections"]:3d} errors={measured["errors"]} '
                      f'warm_errors={measured["warmup_errors"]} valid={measured["valid_for_comparison"]}',flush=True)
    meta.update(completed=True,load_end=os.getloadavg()); save()


if __name__ == '__main__':
    main()
