#!/usr/bin/env python3
"""Offline CLI integration: real worker snapshots, API key rotation and durable escrow.

Creates only synthetic, temporary accounts. No paid API/network service is called.
Run after `cargo build --locked --bins`: python3 scripts/access_smoke.py
"""
import argparse
import http.client
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import tempfile
import threading
import time
from perf_gateway import mock_handler

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--gateway', type=Path, default=ROOT / 'target/debug' /
                        ('restai.exe' if os.name == 'nt' else 'restai'))
    args = parser.parse_args()
    server = ThreadingHTTPServer(('127.0.0.1', 0), mock_handler(2))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix='restai-access-smoke-') as directory:
            base = Path(directory)
            with socket.socket() as sock:
                sock.bind(('127.0.0.1', 0))
                port = sock.getsockname()[1]
            config = base / 'gateway.toml'
            source = (ROOT / 'src/core/examples/access.toml').read_text()
            source = source.replace('127.0.0.1:8080', f'127.0.0.1:{port}')
            source = source.replace('127.0.0.1:9090', f'127.0.0.1:{server.server_port}')
            config.write_text(source)
            old, new = secrets.token_hex(32), secrets.token_hex(32)
            env = dict(os.environ, RESTAI_ACCESS_PEPPER=secrets.token_hex(32),
                       RESTAI_CLIENT_SECRET=old, RESTAI_ROTATED_SECRET=new, RUST_LOG='error')
            # Check must not resolve secrets, start writers, or create ledger files.
            check_env = {k: v for k, v in os.environ.items()
                         if k not in ('RESTAI_ACCESS_PEPPER', 'RESTAI_CLIENT_SECRET')}
            subprocess.run([str(args.gateway.resolve()), '-c', str(config), '--check'],
                           env=check_env, check=True, capture_output=True)
            assert not (base / 'access-ledger.jsonl').exists()
            flags = subprocess.CREATE_NEW_PROCESS_GROUP if os.name == 'nt' else 0
            with (base / 'gateway.log').open('w+') as log:
                process = subprocess.Popen([str(args.gateway.resolve()), '-c', str(config)],
                                           env=env, stdout=log, stderr=log, creationflags=flags)
                def post(key, streaming=False):
                    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
                    body = json.dumps(dict(model='local-alias', messages=[dict(role='user', content='hi')],
                                           max_tokens=32, stream=streaming,
                                           stream_options=dict(include_usage=True)))
                    connection.request('POST', '/v1/chat/completions', body,
                                       {'Authorization': f'Bearer 7.{key}', 'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    payload = response.read()
                    status = response.status
                    connection.close()
                    return status, payload
                try:
                    deadline = time.monotonic() + 10
                    while True:
                        try:
                            with socket.create_connection(('127.0.0.1', port), .1):
                                break
                        except OSError:
                            if process.poll() is not None or time.monotonic() > deadline:
                                log.seek(0)
                                raise RuntimeError(log.read())
                            time.sleep(.02)
                    assert post('bad')[0] == 401
                    status, payload = post(old)
                    assert status == 200 and json.loads(payload)['choices'][0]['message']['content'] == 'hello world'
                    status, payload = post(old, True)
                    assert status == 200 and payload.endswith(b'data: [DONE]\n\n')
                    config.write_text(source.replace('secret_ref = "RESTAI_CLIENT_SECRET"',
                                                     'secret_ref = "RESTAI_ROTATED_SECRET"'))
                    subprocess.run([str(args.gateway.resolve()), '-c', str(config), '-s', 'reload'],
                                   check=True, capture_output=True)
                    assert post(old)[0] == 401
                    assert post(new)[0] == 200
                finally:
                    if process.poll() is None:
                        if os.name == 'nt':
                            process.send_signal(signal.CTRL_BREAK_EVENT)
                        else:
                            process.terminate()
                        try:
                            process.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(timeout=5)
                            raise
                assert process.returncode == 0, process.returncode
            events = [json.loads(line) for line in (base / 'access-ledger.jsonl').read_text().splitlines()]
            records = [record for event in events if event['event'] == 'Batch' for record in event['records']]
            assert len(records) == 3, records
            assert all(record['outcome'] == 'final' and record['charge_peta'] == '13000000000' for record in records)
            assert len({(tuple(record['boot']), record['sequence']) for record in records}) == 3
            assert not (base / 'access-ledger.accounting.lock').exists()
            assert not Path(str(config) + '.control.json').exists()
            print('PASS: CLI --check, two workers, JSON/SSE, atomic key reload, exact funded charges and journal shutdown')
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == '__main__':
    main()
