#!/usr/bin/env python3
"""Real CLI + HTTP Portal catalog hot-swap regression; no DB or external services."""
import argparse
import http.client
import copy
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, urlparse
from urllib.request import Request, urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway", type=Path, default=Path(__file__).resolve().parents[1] / "target/debug/restai")
    binary = parser.parse_args().gateway.resolve()
    lock = threading.Lock()
    state = {"revision": 1, "seen": 0, "funding": 0, "models": [], "providers": [], "control": None, "runtime_policy": None, "reports": [], "hits": 0, "peers": [], "allowed_ip": None}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def respond(self, value, status=200):
            body = json.dumps(value).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            assert self.headers.get("Authorization") == "Bearer " + "s" * 40
            with lock:
                revision = state["revision"]
                if urlparse(self.path).path.endswith("/catalog"):
                    state["seen"] = revision
                    value = {"version": f"route{revision:08d}", "models": copy.deepcopy(state["models"]), "providers": copy.deepcopy(state["providers"])}
                    if state["control"] is not None:
                        value["control"] = {**copy.deepcopy(state["control"]), "revision": revision}
                else:
                    after = parse_qs(urlparse(self.path).query).get("after", [""])[0]
                    value = {"cursor": str(revision), "events": [] if after == str(revision) else [{"kind": "CATALOG_CHANGED"}]}
            self.respond(value)

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path.endswith("/status"):
                with lock:
                    state["reports"].append(body)
                self.respond({"accepted": True})
            elif self.path.endswith("/resolve"):
                with lock:
                    state["peers"].append(body.get("client_ip"))
                if state["allowed_ip"] is not None and body.get("client_ip")!=state["allowed_ip"]:
                    self.respond({"error":"source address denied"},403)
                    return
                self.respond({"key_id":"7", "tenant_id":"1", "account_id":"test-account", "currency":"USD", "version":1,
                              "routes":["/v1/chat/completions"], "models":[{"model":"lab/a", "byok":True}], "valid_for_ms":5000, "runtime_policy": copy.deepcopy(state["runtime_policy"]) or {}})
            elif self.path == "/upstream":
                with lock:
                    state["hits"] += 1
                assert self.headers.get("Authorization") == "Bearer caller-upstream-key"
                self.respond({"id":"test", "object":"chat.completion", "model":body["model"],
                              "choices":[{"index":0, "message":{"role":"assistant", "content":body["model"]}, "finish_reason":"stop"}],
                              "usage":{"prompt_tokens":1, "completion_tokens":1, "total_tokens":2}})
            else:
                with lock:
                    state["funding"] += 1
                self.respond({"error":"unexpected funding request"}, 500)

    def server():
        result = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        result.daemon_threads = True
        threading.Thread(target=result.serve_forever, daemon=True).start()
        return result

    portal, upstream = server(), server()
    with socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        port = reserved.getsockname()[1]
    origin = f"http://127.0.0.1:{port}"
    state["providers"] = [{"code":"lab", "protocol":"openai", "base_url":f"http://127.0.0.1:{upstream.server_port}/upstream", "api_key":None, "byok":True}]
    policy = {"strategy":"priority", "sticky":False, "migrate_on":[], "upstreams":[{"model":"lab/b", "weight":3}, {"model":"lab/a", "weight":1}]}
    state["models"] = [{"id":"lab/a", "provider":"lab", "upstream_model":"a", "routing":policy}, {"id":"lab/b", "provider":"lab", "upstream_model":"b"}]

    def request(path, body=None):
        data = None if body is None else json.dumps(body).encode()
        req = Request(origin + path, data=data, headers={"Authorization":"Bearer rk_7.local-test-only-key", "X-Restai-Upstream-Key":"caller-upstream-key", "Content-Type":"application/json"})
        with urlopen(req, timeout=3) as response:
            return json.load(response)

    def actual():
        deadline=time.monotonic()+3
        while True:
            before=state["hits"]
            try:
                body = request("/v1/chat/completions", {"model":"lab/a", "messages":[{"role":"user", "content":"hello"}], "max_tokens":8})
                return body["choices"][0]["message"]["content"]
            except HTTPError as error:
                # Cache-epoch invalidation can reject a cold resolve before dispatch. Never retry a dispatched call.
                if error.code!=503 or state["hits"]!=before or time.monotonic()>=deadline:
                    raise
                time.sleep(0.05)

    def wait(check, description):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise AssertionError(log.read_text())
            try:
                if check():
                    return
            except (HTTPError, URLError, TimeoutError, ConnectionError, KeyError):
                pass
            time.sleep(0.05)
        raise AssertionError(f"timeout: {description}\n{log.read_text()}")

    def publish(routing, expected, valid=True):
        with lock:
            state["revision"] += 1
            revision = state["revision"]
            if routing is None:
                state["models"][0].pop("routing", None)
            else:
                state["models"][0]["routing"] = copy.deepcopy(routing)
        if valid:
            wait(lambda: any(f"route{revision:08d}" in line and "portal catalog applied" in line for line in log.read_text().splitlines()), "catalog generation application")
        else:
            wait(lambda: state["seen"] == revision, "invalid catalog fetched")
            time.sleep(0.15)
        assert actual() == expected

    process = None
    try:
        with tempfile.TemporaryDirectory(prefix="restai-portal-routing-") as directory:
            directory = Path(directory)
            config, log = directory / "restai.toml", directory / "gateway.log"
            config.write_text(f'''listen = "127.0.0.1:{port}"
[portal]
url = "http://127.0.0.1:{portal.server_port}"
node_id = "route-test"
catalog_poll_secs = 1
status_interval_secs = 1
journal = "{directory}/portal.jsonl"
[byok]
header = "x-restai-upstream-key"
[observability]
enabled = true
usage = true
[routing.binding]
path = "{directory}/bindings.sqlite3"
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
portal_models = true
''')
            env = {**os.environ, "RESTAI_PORTAL_TOKEN":"s" * 40, "RUST_LOG":"restai=info", "NO_COLOR":"1"}
            with log.open("wb") as output:
                process = subprocess.Popen([str(binary), "--config", str(config)], env=env, stdout=output, stderr=subprocess.STDOUT)
                try:
                    wait(lambda: actual() == "b", "initial priority route")
                    policy = {"strategy":"priority", "sticky":True, "migrate_on":["deployment_invalid"], "upstreams":[{"model":"lab/a", "weight":1}, {"model":"lab/b", "weight":1}]}
                    publish(policy, "a")
                    policy["upstreams"].reverse()
                    publish(policy, "a")  # Binding survives reordering and generation replacement.
                    subprocess.run([str(binary), "--config", str(config), "-s", "reload"], env=env, check=True, capture_output=True, timeout=15)
                    assert actual() == "a"
                    invalid = copy.deepcopy(policy)
                    invalid["upstreams"][0]["weight"] = 0
                    publish(invalid, "a", valid=False)
                    publish(None, "a")  # Policy removal restores the legacy direct channel.
                    policy["upstreams"] = [{"model":"lab/b", "weight":1}]
                    publish(policy, "b")  # Retired binding migrates only to an allowed candidate.
                    # Versioned control-plane extensions, over the same live CLI/Portal connection.
                    control = {"environment":"default", "node_group":"default", "node_id":"route-test", "limits_scope":"per_node", "providers":[], "models":[], "channels":[], "request_limits":{}}
                    def apply_control(new, runtime=None):
                        with lock:
                            state["revision"] += 1
                            revision = state["revision"]
                            state["control"] = copy.deepcopy(new)
                            state["runtime_policy"] = None if runtime is None else {name:{"revision":revision, "limits":limits} for name,limits in runtime.items()}
                        wait(lambda: any(f"route{revision:08d}" in line and "portal catalog applied" in line for line in log.read_text().splitlines()), "control snapshot application")
                        return revision
                    def rejected(code, body=None):
                        before=state["hits"]
                        try:
                            request("/v1/chat/completions", body or {"model":"lab/a", "messages":[{"role":"user","content":"hello"}], "max_tokens":8})
                        except HTTPError as error:
                            assert error.code in code, (error.code,error.read())
                        else:
                            raise AssertionError("expected request rejection")
                        assert state["hits"]==before, "rejected request must not reach supplier"
                    control["models"]=[{"model":"lab/a","capabilities":{"client_protocols":["openai"],"modalities":["text"],"streaming":False,"tools":False,"max_output_tokens":8}}]
                    revision=apply_control(control)
                    assert actual()=="b"
                    wait(lambda:any(r["applied_revision"]==revision and r["state"]=="applied" for r in state["reports"]),"node applied ACK")
                    rejected([400],{"model":"lab/a","messages":[{"role":"user","content":"hi"}],"max_tokens":8,"stream":True})
                    rejected([400],{"model":"lab/a","messages":[{"role":"user","content":"hi"}],"max_tokens":8,"tools":[{"type":"function","function":{"name":"x","parameters":{"type":"object"}}}]})
                    rejected([400],{"model":"lab/a","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.test/image.png"}}]}],"max_tokens":8})
                    control["providers"]=[{"code":"lab","state":"draining","limits":{}}]
                    apply_control(control)
                    rejected([403,503])
                    control["providers"]=[{"code":"lab","state":"active","limits":{}}]
                    apply_control(control,{"key":{"requests_per_minute":1},"tenant":{}})
                    assert actual()=="b"
                    rejected([429])
                    apply_control(control,{"key":{"requests_per_minute":2},"tenant":{}})
                    assert actual()=="b"
                    rejected([429])  # A release cannot mint a fresh RPM burst.
                    apply_control(control,{"key":{"tokens_per_minute":16,"max_input_tokens":8,"max_output_tokens":8},"tenant":{}})
                    assert actual()=="b"
                    rejected([429])
                    control["models"][0]["capabilities"]["client_protocols"]=[]
                    apply_control(control,{"key":{},"tenant":{}})
                    rejected([400,403,404])
                    control["models"][0]["capabilities"]["client_protocols"]=["openai"]
                    apply_control(control,{"key":{},"tenant":{}})
                    assert actual()=="b"
                    state["allowed_ip"]="127.0.0.1"
                    assert actual()=="b"
                    before_resolve=len(state["peers"])
                    connection=http.client.HTTPConnection("127.0.0.1",port,timeout=3)
                    connection.request("POST","/v1/chat/completions",body=json.dumps({"model":"lab/a","messages":[{"role":"user","content":"hello"}],"max_tokens":8}),headers={"Authorization":"Bearer rk_8.another-local-test-key","X-Restai-Upstream-Key":"caller-upstream-key","Content-Type":"application/json","X-Forwarded-For":"127.0.0.2"})
                    response=connection.getresponse();payload=response.read();assert response.status==200,(response.status,payload);connection.close()
                    assert len(state["peers"])>before_resolve
                    assert state["peers"][-1]=="127.0.0.1", "forwarded headers must not override the trusted transport peer"
                    assert state["funding"] == 0, "BYOK must not request grants/settlement"
                    print("PASS: initial route, live policy edits, sticky reorder, TOML reload, invalid snapshot retention, policy deletion, binding migration, BYOK isolation; control ACK, drain, RPM/TPM debt preservation, model capabilities")
                finally:
                    if process.poll() is None:
                        process.send_signal(signal.SIGTERM)
                        try:
                            process.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait()
    finally:
        portal.shutdown()
        upstream.shutdown()
        portal.server_close()
        upstream.server_close()


if __name__ == "__main__":
    main()
