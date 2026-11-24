#!/usr/bin/env python3
"""Local process smoke test; first run cargo build --bins --examples.
No external API/network or inherited HTTP_PROXY. Always cleans its own children.
Windows uses isolated process groups and CTRL_BREAK_EVENT, never TerminateProcess
as evidence of graceful shutdown. Child logs go to files to avoid pipe deadlocks.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "src" / "core" / "examples"
WINDOWS = sys.platform == "win32"
SHUTDOWN_SIGNAL = "CTRL_BREAK_EVENT" if WINDOWS else "SIGTERM"


def _console_api():
    import ctypes
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    for name in ("GetConsoleCP", "AllocConsole", "FreeConsole"):
        function = getattr(kernel32, name)
        function.argtypes = []
        function.restype = ctypes.c_uint if name == "GetConsoleCP" else ctypes.c_int
    return kernel32


@contextmanager
def console_session():
    # Headless Windows CI can have redirected stdout but no attached console.
    # Allocate one only when necessary, so child groups inherit the same console
    # and targeted CTRL_BREAK_EVENT works without signaling the CI runner.
    if not WINDOWS:
        yield
        return
    kernel32 = _console_api()
    allocated = not kernel32.GetConsoleCP()
    if allocated and not kernel32.AllocConsole():
        raise RuntimeError("AllocConsole failed: Windows smoke needs a console for CTRL_BREAK_EVENT")
    try:
        yield
    finally:
        if allocated:
            kernel32.FreeConsole()


def binary(name, example=False):
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    if not target.is_absolute():
        target = ROOT / target
    directory = target / "debug"
    if example:
        directory /= "examples"
    return str(directory / (name + (".exe" if WINDOWS else "")))


def process_options():
    # GenerateConsoleCtrlEvent requires the child to be a process-group leader.
    # CTRL_C_EVENT cannot be targeted at such a group; use CTRL_BREAK_EVENT.
    return {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if WINDOWS else {}


def request_shutdown(process):
    if WINDOWS:
        process.send_signal(signal.CTRL_BREAK_EVENT)
    else:
        process.terminate()


class Child:
    def __init__(self, args):
        self.log = tempfile.TemporaryFile()
        try:
            self.process = subprocess.Popen(
                args, cwd=ROOT, stdout=self.log, stderr=subprocess.STDOUT,
                env={**os.environ, "RUST_LOG": "restai=info", "NO_COLOR": "1"},
                **process_options())
        except BaseException:
            self.log.close()
            raise

    def output(self):
        # Read only after exit: parent/child share the file offset on some OSes.
        assert self.process.poll() is not None
        self.log.seek(0)
        return self.log.read().decode("utf-8", errors="replace")

    def cleanup(self):
        try:
            if self.process.poll() is None:
                try:
                    request_shutdown(self.process)
                    self.process.wait(timeout=5)
                except (OSError, subprocess.TimeoutExpired):
                    if self.process.poll() is None:
                        self.process.kill()
                    self.process.wait(timeout=5)
        finally:
            self.log.close()


def port(exclude=()):
    for _ in range(100):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            address = sock.getsockname()[1]
        if address not in exclude:
            return address
    raise RuntimeError("could not allocate a distinct local port")


def open_url(request, timeout):
    # Per-call opener: concurrent probes do not share mutable handler state.
    return urllib.request.build_opener(urllib.request.ProxyHandler({})).open(
        request, timeout=timeout)


def ready(child, address):
    for _ in range(200):
        if child.process.poll() is not None:
            raise RuntimeError(child.output())
        try:
            with open_url(f"{address}/healthz", timeout=0.2) as response:
                if response.status == 200:
                    return
        except (urllib.error.URLError, TimeoutError, ConnectionError):
            time.sleep(0.05)
    raise RuntimeError(f"server not ready: {address}")


def request(address, streaming):
    data = json.dumps({"model": "offline", "messages": [{"role": "user", "content": "hello"}],
                       "max_tokens": 32, "stream": streaming,
                       "stream_options": {"include_usage": True}}).encode()
    return urllib.request.Request(f"{address}/v1/chat/completions", data=data,
                                  headers={"Content-Type": "application/json"})


def call(address, streaming):
    with open_url(request(address, streaming), timeout=10) as response:
        return response.read().decode()


def check_reply(body, streaming, uppercase=False):
    if streaming:
        assert "[DONE]" in body, body
        assert ("HELLO " if uppercase else "hello ") in body, body
        assert ("WORLD" if uppercase else "world") in body, body
    else:
        text = json.loads(body)["choices"][0]["message"]["content"]
        assert text == ("HELLO WORLD" if uppercase else "hello world"), body


def check_concurrent(address, uppercase=False):
    def probe(index):
        streaming = bool(index % 2)
        check_reply(call(address, streaming), streaming, uppercase)
    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(probe, range(24)))


def wait_stopped(child):
    child.process.wait(timeout=10)
    output = child.output()
    if child.process.returncode != 0:
        raise RuntimeError(f"exit={child.process.returncode}: {output}")
    return output


def stop_during_sse(child, address, uppercase=False):
    # Stop only after the first text delta. The remaining events and terminal
    # marker must survive shutdown; exit code 0 alone does not prove drain.
    with open_url(request(address, True), timeout=10) as response:
        prefix = bytearray()
        first_text = b"HELLO " if uppercase else b"hello "
        while first_text not in prefix:
            line = response.readline()
            if not line:
                raise AssertionError("SSE ended before first text")
            prefix.extend(line)
        request_shutdown(child.process)
        body = bytes(prefix) + response.read()
        check_reply(body.decode(), True, uppercase)
    return wait_stopped(child)


def run_smoke(javascript=True):
    with ExitStack() as cleanup:
        def start(args):
            child = Child(args)
            cleanup.callback(child.cleanup)
            return child

        upstream_port = port()
        gateway_port = port({upstream_port})
        upstream = f"http://127.0.0.1:{upstream_port}"
        mock = start([binary("mock_upstream", example=True), f"127.0.0.1:{upstream_port}"])
        ready(mock, upstream)
        with tempfile.TemporaryDirectory(prefix="restai-smoke-") as tmp:
            path = Path(tmp) / "smoke.toml"

            def configure(listen, filters=""):
                path.write_text(
                    f'listen = "127.0.0.1:{listen}"\nworkers = 2\n'
                    'shutdown_timeout_secs = 5\n'
                    '[[routes]]\npath = "/v1/chat/completions"\n'
                    'client_protocol = "openai"\nupstream_protocol = "anthropic"\n'
                    f'upstream_url = "{upstream}/v1/messages"\n'
                    f'upstream_model = "mock-model"\n{filters}', encoding="utf-8")

            configure(gateway_port)
            address = f"http://127.0.0.1:{gateway_port}"
            gateway = start([binary("restai"), "--config", str(path)])
            ready(gateway, address)
            check_concurrent(address)
            logs = stop_during_sse(gateway, address)
            assert "workers=2" in logs and SHUTDOWN_SIGNAL in logs, logs
            print(f"PASS: two-worker runtime, concurrent JSON/SSE, active SSE drain, {SHUTDOWN_SIGNAL}")

            # Do not rely on Unix rapid-rebind semantics / Windows TIME_WAIT.
            plugin_port = port({upstream_port, gateway_port})
            configure(plugin_port, 'filters = ["uppercase"]\n')
            address = f"http://127.0.0.1:{plugin_port}"
            plugin = start([binary("custom_plugin", example=True), str(path)])
            ready(plugin, address)
            check_concurrent(address, uppercase=True)
            stop_during_sse(plugin, address, uppercase=True)
            print(f"PASS: plugin executable, concurrent JSON/SSE filters, active SSE drain, {SHUTDOWN_SIGNAL}")

            if javascript:
                js_port = port({upstream_port, gateway_port, plugin_port})
                hook = Path(tmp) / "policy.js"
                hook.write_text(
                    "export const hooks = {async on_request(value) {"
                    f"const response = await fetch('{upstream}/policy');"
                    "if (!(await response.json()).allowed) throw Error('policy denied');"
                    "return value;}, on_response(value,state,ctx) {"
                    "value.billing = ctx.billing; return value;}};", encoding="utf-8")
                custom = json.dumps((EXAMPLES / "custom_protocol.js").as_posix())
                hook_path = json.dumps(hook.as_posix())
                path.write_text(
                    f'listen = "127.0.0.1:{js_port}"\nworkers = 2\nshutdown_timeout_secs = 5\n'
                    f'[[javascript]]\nname = "custom-billing"\npath = {custom}\nprotocol = "custom"\nfilter = true\n'
                    f'[[javascript]]\nname = "policy"\npath = {hook_path}\nfilter = true\n'
                    f'[javascript.network]\nallow_origins = ["{upstream}"]\n'
                    '[[routes]]\npath = "/v1/chat/completions"\nclient_protocol = "openai"\n'
                    f'upstream_protocol = "custom"\nupstream_url = "{upstream}/custom"\n'
                    'filters = ["custom-billing", "policy"]\n', encoding="utf-8")
                address = f"http://127.0.0.1:{js_port}"
                js = start([binary("restai"), "--config", str(path)])
                ready(js, address)
                check_concurrent(address)
                billing = json.loads(call(address, False))["billing"]
                assert billing["input_tokens"] == 5 and billing["output_tokens"] == 2, billing
                assert billing["amount"] == "0.0012" and billing["currency"] == "USD", billing
                stop_during_sse(js, address)
                print(f"PASS: JS custom protocol, async fetch, billing, concurrent JSON/SSE, active SSE drain, {SHUTDOWN_SIGNAL}")

            rust_port = port({upstream_port, gateway_port, plugin_port} | ({js_port} if javascript else set()))
            path.write_text(
                f'listen = "127.0.0.1:{rust_port}"\nworkers = 2\nshutdown_timeout_secs = 5\n'
                '[[routes]]\npath = "/custom"\nclient_protocol = "private_wrapper"\n'
                f'upstream_protocol = "anthropic"\nupstream_url = "{upstream}/v1/messages"\n', encoding="utf-8")
            rust = start([binary("custom_protocol", example=True), str(path)])
            address = f"http://127.0.0.1:{rust_port}"
            ready(rust, address)

            def private_request(streaming):
                payload = {"model": "private", "messages": [{"role": "user", "content": "hello"}],
                           "max_tokens": 32, "stream": streaming}
                return urllib.request.Request(f"{address}/custom", data=json.dumps({"payload": payload}).encode(),
                                              headers={"content-type": "application/json"})

            with open_url(private_request(False), timeout=10) as response:
                body = json.load(response)
                assert body["payload"]["choices"][0]["message"]["content"] == "hello world", body
            with open_url(private_request(True), timeout=10) as response:
                prefix = bytearray()
                while b"hello " not in prefix:
                    line = response.readline()
                    if not line:
                        raise AssertionError("private SSE ended before text")
                    prefix.extend(line)
                request_shutdown(rust.process)
                streamed = bytes(prefix) + response.read()
                assert b"world" in streamed and b'"done":true' in streamed, streamed
            wait_stopped(rust)
            print(f"PASS: user-maintained Rust protocol, JSON/SSE conversion, active SSE drain, {SHUTDOWN_SIGNAL}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--skip-js", action="store_true", help="test a --no-default-features binary")
    args = parser.parse_args()
    with console_session():
        run_smoke(javascript=not args.skip_js)


if __name__ == "__main__":
    main()
