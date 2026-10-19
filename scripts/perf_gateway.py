#!/usr/bin/env python3
"""Loopback-only HTTP framing and synthetic SSE burst comparison.

Build with cargo build --release --bins. --baseline accepts an independently
preserved old executable; it is never overwritten. Wall times include the Python
mock/client, are not production RPS/p99, and do not measure TLS or slow readers.
"""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import statistics
import subprocess
import tempfile
import threading
import time
try:
    import resource
except ImportError:  # Windows has no getrusage; framing/wall tests still work.
    resource = None

ROOT = Path(__file__).resolve().parents[1]


def encoded_event(value):
    return ("event: " + value["type"] + "\ndata: " +
            json.dumps(value, separators=(",", ":")) + "\n\n").encode()


def fixtures(tokens):
    values = [
        {"type": "message_start", "message": {
            "id": "msg_audit", "type": "message", "role": "assistant",
            "model": "mock-model", "content": [], "stop_reason": None,
            "usage": {"input_tokens": 5, "output_tokens": 0}}},
        {"type": "content_block_start", "index": 0,
         "content_block": {"type": "text", "text": ""}},
        {"type": "content_block_delta", "index": 0,
         "delta": {"type": "text_delta", "text": "hello "}},
        {"type": "content_block_delta", "index": 0,
         "delta": {"type": "text_delta", "text": "world"}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {
            "stop_reason": "end_turn", "stop_sequence": None},
         "usage": {"output_tokens": 2}},
        {"type": "message_stop"},
    ]
    small = b"".join(map(encoded_event, values))
    burst = (encoded_event(values[0]) + encoded_event(values[1]) +
             encoded_event(values[2]) * tokens +
             b"".join(map(encoded_event, values[4:])))
    reply = json.dumps({
        "id": "msg_audit", "type": "message", "role": "assistant",
        "model": "mock-model", "content": [{"type": "text", "text": "hello world"}],
        "stop_reason": "end_turn", "stop_sequence": None,
        "usage": {"input_tokens": 5, "output_tokens": 2},
    }).encode()
    return small, burst, reply


def mock_handler(tokens):
    small, burst, reply = fixtures(tokens)

    class Mock(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_POST(self):
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            streaming = data.get("stream")
            payload = (burst if self.path == "/burst" else small) if streaming else reply
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream" if streaming else "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                pass  # A converter may release upstream at its terminal marker.

    return Mock


def cpu_seconds():
    if resource is None:
        return None
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def transact(port, path, stream):
    body = json.dumps({"model": "audit-model", "messages": [
        {"role": "user", "content": "hello"}], "max_tokens": 32, "stream": stream}).encode()
    with socket.create_connection(("127.0.0.1", port), timeout=5) as connection:
        connection.settimeout(10)
        connection.sendall((
            f"POST {path} HTTP/1.1\r\nHost: localhost\r\n"
            "Content-Type: application/json\r\n"
            f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n"
        ).encode() + body)
        parts = []
        while True:
            part = connection.recv(262144)
            if not part:
                break
            parts.append(part)
    headers, wire = b"".join(parts).split(b"\r\n\r\n", 1)
    if not headers.startswith(b"HTTP/1.1 200 "):
        raise RuntimeError(f"Gateway returned {headers!r}")
    return headers.decode(), wire


def decode_wire(headers, wire):
    if "transfer-encoding: chunked" not in headers.lower():
        return [wire]
    chunks, offset = [], 0
    while True:
        end = wire.index(b"\r\n", offset)
        count = int(wire[offset:end].split(b";")[0], 16)
        offset = end + 2
        if not count:
            break
        chunks.append(wire[offset:offset + count])
        offset += count
        if wire[offset:offset + 2] != b"\r\n":
            raise RuntimeError("Malformed HTTP chunk")
        offset += 2
    if wire[offset:] != b"\r\n":
        raise RuntimeError("Unexpected HTTP trailers")
    return chunks


def run(binary, upstream, workload, tokens, requests, route=None):
    with tempfile.TemporaryDirectory(prefix="restai-perf-") as temp:
        with socket.socket() as available:
            available.bind(("127.0.0.1", 0))
            port = available.getsockname()[1]
        config = Path(temp) / "audit.toml"
        config.write_text(f'''listen = "127.0.0.1:{port}"
workers = 2
[[routes]]
path = "/raw"
client_protocol = "anthropic"
upstream_protocol = "anthropic"
upstream_url = "http://127.0.0.1:{upstream}/{workload}"
[[routes]]
path = "/converted"
client_protocol = "openai"
upstream_protocol = "anthropic"
upstream_url = "http://127.0.0.1:{upstream}/{workload}"
''')
        env = dict(os.environ, RUST_LOG="off")
        before = cpu_seconds()
        process = subprocess.Popen([str(binary), "--config", str(config)], env=env,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        rows = []
        try:
            deadline = time.monotonic() + 5
            while True:
                if process.poll() is not None:
                    raise RuntimeError(f"Gateway exited: {process.returncode}")
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=.2):
                        break
                except OSError:
                    if time.monotonic() > deadline:
                        raise
                    time.sleep(.01)
            if workload == "small":
                for path, streaming in [("/raw", True), ("/converted", True), ("/converted", False)]:
                    headers, wire = transact(port, path, streaming)
                    chunks = decode_wire(headers, wire)
                    payload = b"".join(chunks)
                    if path == "/raw" and payload != fixtures(tokens)[0]:
                        raise RuntimeError("Raw SSE bytes changed")
                    if streaming and path == "/converted" and not payload.endswith(b"data: [DONE]\n\n"):
                        raise RuntimeError("Missing terminal marker")
                    if not streaming and json.loads(payload)["choices"][0]["message"]["content"] != "hello world":
                        raise RuntimeError("Incorrect JSON conversion")
                    rows.append(dict(binary=str(binary), kind="wire", path=path, stream=streaming,
                        chunks=len(chunks) if "transfer-encoding: chunked" in headers.lower() else 0,
                        payload_bytes=len(payload), body_wire_bytes=len(wire),
                        sse_events=sum(b"data:" in e for e in payload.split(b"\n\n")) if streaming else None,
                        content_length=next((line for line in headers.lower().splitlines()
                                             if line.startswith("content-length:")), None)))
            else:
                elapsed, wire_bytes = [], 0
                for i in range(requests + 1):
                    start = time.perf_counter()
                    headers, wire = transact(port, route, True)
                    duration = time.perf_counter() - start
                    payload = b"".join(decode_wire(headers, wire))
                    if route == "/converted" and not payload.endswith(b"data: [DONE]\n\n"):
                        raise RuntimeError("Burst did not finish successfully")
                    if i:  # One warmup request is excluded from wall medians.
                        elapsed.append(duration)
                        wire_bytes += len(wire)
                rows.append(dict(binary=str(binary), kind="burst", route=route,
                    tokens_per_request=tokens, requests=requests,
                    median_wall_ms=round(statistics.median(elapsed) * 1000, 3),
                    received_wire_bytes=wire_bytes))
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
        if workload == "burst":
            after = cpu_seconds()
            rows[0]["process_cpu_ms_including_startup_and_warmup"] = (
                round((after - before) * 1000, 3) if before is not None else None)
        return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway", type=Path, default=ROOT / "target/release" /
                        ("restai.exe" if os.name == "nt" else "restai"))
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--tokens", type=int, default=20000)
    parser.add_argument("--requests", type=int, default=6)
    parser.add_argument("--rounds", type=int, default=2)
    args = parser.parse_args()
    binaries = [args.baseline.resolve(), args.gateway.resolve()] if args.baseline else [args.gateway.resolve()]
    if min(args.tokens, args.requests, args.rounds) < 1:
        parser.error("tokens, requests, and rounds must be positive")
    if any(not binary.is_file() for binary in binaries):
        parser.error("Build the gateway first and supply existing executable paths")
    server = ThreadingHTTPServer(("127.0.0.1", 0), mock_handler(args.tokens))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        upstream = server.server_address[1]
        for binary in binaries:
            for row in run(binary, upstream, "small", args.tokens, args.requests):
                print(json.dumps(row), flush=True)
        for route in ["/raw", "/converted"]:
            for iteration in range(args.rounds):
                for binary in (binaries if iteration % 2 == 0 else binaries[::-1]):
                    for row in run(binary, upstream, "burst", args.tokens, args.requests, route):
                        print(json.dumps(row), flush=True)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    main()
