"""Opt-in real process test. Requires psql and an isolated loopback *_test database."""
import concurrent.futures
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import threading
import time
from urllib.parse import unquote, urlsplit

repo = Path(__file__).resolve().parents[3]
binary = Path(os.environ.get("RESTAI_BINARY", repo / "target/debug/restai")).resolve()
url = os.environ["RESTAI_LEDGER_TEST_URL"]
dsn = urlsplit(url)
if dsn.hostname != "127.0.0.1" or not dsn.path.endswith("_test") or dsn.query not in ("", "sslmode=disable"):
    raise ValueError("expected loopback PostgreSQL *_test database")
gateway_url = os.environ.get("RESTAI_LEDGER_GATEWAY_TEST_URL", url)
gateway_dsn = urlsplit(gateway_url)
if (gateway_dsn.hostname, gateway_dsn.port, gateway_dsn.path, gateway_dsn.query) != (
        dsn.hostname, dsn.port, dsn.path, dsn.query):
    raise ValueError("gateway and test admin must use the same isolated database")
db_env = dict(os.environ, PGHOST=dsn.hostname, PGPORT=str(dsn.port or 5432),
              PGUSER=unquote(dsn.username or "postgres"), PGPASSWORD=unquote(dsn.password or ""),
              PGDATABASE=dsn.path[1:])
root = secrets.token_hex(16)
client_key = secrets.token_hex(32)
calls = []


def sql(query):
    r = subprocess.run(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1"], input=query,
                       text=True, env=db_env, check=True, stdout=subprocess.PIPE)
    return r.stdout.strip()


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["model"] == "demo"
        calls.append(self.path)
        data = json.dumps(dict(id="chat-1", object="chat.completion", model="demo",
                               choices=[dict(index=0, message=dict(role="assistant", content="ok"), finish_reason="stop")],
                               usage=dict(prompt_tokens=16, completion_tokens=8, total_tokens=24))).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def eventually(predicate):
    for _ in range(200):
        if predicate():
            return
        time.sleep(0.05)
    raise AssertionError("gateway or database failed to converge")


def chat(port):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    body = json.dumps(dict(model="demo", messages=[dict(role="user", content="test")], max_tokens=8))
    c.request("POST", "/v1/chat/completions", body,
              {"Content-Type": "application/json", "Authorization": f"Bearer 7.{client_key}"})
    r = c.getresponse()
    data = r.read()
    c.close()
    return r.status, data


def serve(work, name, upstream, processes):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    config = (repo / "src/core/examples/postgres-ledger.toml").read_text()
    for old, new in [("127.0.0.1:8080", f"127.0.0.1:{port}"), (":9090/", f":{upstream}/"),
                     ('"example"', f'"{root}"'), ("node-a.pg-outbox", name + ".pg-outbox"),
                     ("lease_quanta = 240000", "lease_quanta = 24000"),
                     ("lease_tokens = 240", "lease_tokens = 24"),
                     ("initial_quanta = 1000000000", "initial_quanta = 48000"),
                     ("grant_quanta = 10000000", "grant_quanta = 48000")]:
        assert old in config
        config = config.replace(old, new)
    path = work / (name + ".toml")
    path.write_text(config)
    env = dict(os.environ, RESTAI_LEDGER_URL=gateway_url, RESTAI_ACCESS_PEPPER="f" * 32,
               RESTAI_CLIENT_SECRET=client_key)
    for secret in ("RESTAI_PORTAL_TOKEN", "RESTAI_LEDGER_TEST_URL", "PGPASSWORD"):
        env.pop(secret, None)
    p = subprocess.Popen([binary, "--config", path], cwd=work, env=env)
    processes.append(p)

    def ready():
        assert p.poll() is None
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            c.request("GET", "/readyz")
            r = c.getresponse()
            c.close()
            return r.status == 200
        except OSError:
            return False

    eventually(ready)
    return port


def balances():
    return sql(f"""SELECT spent_quanta,held_quanta,available_quanta,
      (SELECT count(*) FROM restai_ledger.receipts WHERE ledger_id='{root}')
      FROM restai_ledger.accounts WHERE ledger_id='{root}' AND account_id=42;""")


def stop(processes):
    for p in processes:
        p.terminate()
        p.wait(timeout=15)
    processes.clear()


if __name__ == "__main__":
    sql((repo / "src/gateway_runtime/sql/postgres-ledger.sql").read_text())
    sql(f"INSERT INTO restai_ledger.roots(ledger_id) VALUES ('{root}');")
    processes = []
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            ports = [serve(Path(tmp), n, server.server_port, processes) for n in ("first", "second")]
            assert balances() == "0|48000|0|0", balances()
            with concurrent.futures.ThreadPoolExecutor(2) as pool:
                results = list(pool.map(chat, ports))
            assert all(status == 200 for status, _ in results), results
            eventually(lambda: balances() == "48000|0|0|2")
            for port in ports:
                assert chat(port)[0] in (402, 429, 503)
            assert len(calls) == 2
            stop(processes)
            port = serve(Path(tmp), "first", server.server_port, processes)
            assert chat(port)[0] in (402, 429, 503)
            assert len(calls) == 2
            credit = f"SELECT restai_ledger.credit('{root}',42,'USD',24000,'payment-1');"
            assert sql(credit) == "t" and sql(credit) == "f"
            eventually(lambda: chat(port)[0] == 200)
            eventually(lambda: balances() == "72000|0|0|3")
            assert len(calls) == 3
            print("two gateways, restart, insufficient funds and idempotent credit passed")
        finally:
            stop(processes)
            server.shutdown()
