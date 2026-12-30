"""Run three persistent loopback gateways sequentially in balanced order on macOS."""
import hashlib
import itertools
import json
import os
import subprocess
import sys
import tempfile
from contextlib import ExitStack
from pathlib import Path

import benchmark_gateways as bench


def main():
    tool, october, before, after, output = map(Path.resolve, map(Path, sys.argv[1:]))
    binaries = dict(october=october, restai_before=before, restai=after)
    case = next(c for c in bench.CASES if c.name == "json_small_convert")
    usage = bench.DarwinUsage()
    records = []
    report = dict(records=records, sha256={k: hashlib.sha256(p.read_bytes()).hexdigest()
                                          for k, p in dict(binaries, bench=tool).items()})
    with tempfile.TemporaryDirectory() as temp, ExitStack() as stack:
        root = Path(temp)
        env = bench.clean_env(root / "client", 2)
        env["GOMAXPROCS"] = "2"

        def start(name, port, command, extra):
            directory = root / name
            directory.mkdir()
            (directory / ".env").write_text("")
            log = directory / "server.log"
            log_file = stack.enter_context(log.open("w"))
            proc = subprocess.Popen(command, env=dict(bench.clean_env(directory / "home", 2), **extra),
                                    cwd=directory, stdout=log_file, stderr=log_file)
            stack.callback(bench.stop, proc)
            bench.wait_ready(proc, port, log)
            return proc

        port = bench.free_port()
        upstream = f"http://127.0.0.1:{port}"
        start("mock", port, [tool, "-mode=mock", f"-addr=127.0.0.1:{port}"], {"GOMAXPROCS": "4"})
        targets = {}
        for name, binary in binaries.items():
            port = bench.free_port()
            config = root / (name + ".toml")
            config.write_text(bench.gateway_config("restai", case, upstream, port, 2))
            proc = start(name, port, [binary, "--config", config], {})
            url, model = bench.target("restai", case, upstream, port)
            bench.get_json(upstream + "/capture-start")
            bench.semantic_check(url, model, case, root / (name + ".body"))
            bench.validate_upstream(bench.get_json(upstream + "/capture-stop"), case)
            targets[name] = proc, [tool, "-url=" + url, "-model=" + model, "-stream=false",
                                   "-tokens=32", "-content=256", "-concurrency=32"]

        def load(command, duration):
            return json.loads(subprocess.check_output(command + [f"-duration={duration}s"],
                                                      env=env, timeout=60))

        for _, command in targets.values():
            assert not load(command, 0.5)["errors"]
        for index, order in enumerate(list(itertools.permutations(targets)) * 4):
            for name in order:
                proc, command = targets[name]
                old = bench.stats(upstream)
                cpu = usage.read(proc.pid)["cpu_s"]
                row = load(command, 0.8)
                elapsed = usage.read(proc.pid)["cpu_s"] - cpu
                delta = bench.stats_delta(old, bench.stats(upstream))
                assert not row["errors"] and row["requests"] > 0
                assert sum(v["json"] for v in delta.values()) == row["requests"]
                assert not any(v["sse"] for v in delta.values())
                row.update(kind=name, round=index, loadavg=os.getloadavg(),
                           gateway_cpu_ms_per_request=elapsed * 1000 / row["requests"])
                records.append(row)
            output.write_text(json.dumps(report, indent=2))
            print(index + 1, flush=True)


if __name__ == "__main__":
    main()
