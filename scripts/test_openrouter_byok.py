"""OpenRouter client regressions; no external API, credentials or paid requests."""
from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import unittest
from unittest.mock import patch, Mock
import urllib.error
import urllib.request

PATH = Path(__file__).resolve().parents[1] / "src/core/examples/openrouter_byok.py"
SPEC = importlib.util.spec_from_file_location("openrouter_byok", PATH)
client = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(client)
ENV = {
    "OPENROUTER_API_KEY": "sk-or-test-private-provider",
    "RESTAI_GATEWAY_KEY": "test-private-gateway",
    "OPENROUTER_MODEL": "test-provider/test-model",
}


class OpenRouterClientTests(unittest.TestCase):
    def request(self, **overrides):
        args = dict(base_url="http://127.0.0.1:8080/v1", model=ENV["OPENROUTER_MODEL"],
                    prompt="你好", provider_key=ENV["OPENROUTER_API_KEY"],
                    gateway_key=ENV["RESTAI_GATEWAY_KEY"])
        return client.build_request(**dict(args, **overrides))

    def invoke(self, response=None, error=None, argv=(), env=None):
        opener = Mock()
        opener.open.side_effect = error
        opener.open.return_value = io.BytesIO(response if response is not None else b'{"choices":[],"usage":{}}')
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.dict(client.os.environ, ENV if env is None else env, clear=True), \
                patch.object(client.urllib.request, "build_opener", return_value=opener) as factory, \
                redirect_stdout(stdout), redirect_stderr(stderr):
            try:
                status = client.main(list(argv))
            except SystemExit as exited:
                status = exited.code
        return status, stdout.getvalue(), stderr.getvalue(), opener, factory

    def test_separate_headers_and_preserve_the_complete_model_id(self):
        request = self.request()
        headers = {key.lower(): value for key, value in request.header_items()}
        self.assertEqual(request.full_url, "http://127.0.0.1:8080/v1/chat/completions")
        self.assertEqual(request.get_method(), "POST")
        self.assertEqual(headers["authorization"], "Bearer " + ENV["RESTAI_GATEWAY_KEY"])
        self.assertEqual(headers["x-restai-upstream-key"], ENV["OPENROUTER_API_KEY"])
        payload = json.loads(request.data)
        self.assertEqual(payload["model"], ENV["OPENROUTER_MODEL"])
        self.assertEqual(payload["messages"], [{"role": "user", "content": "你好"}])
        self.assertFalse(payload["stream"])
        self.assertEqual(payload["max_tokens"], 128)
        for secret in (ENV["OPENROUTER_API_KEY"], ENV["RESTAI_GATEWAY_KEY"]):
            self.assertNotIn(secret, request.data.decode())

    def test_custom_https_url_and_trailing_slash(self):
        self.assertEqual(self.request(base_url="https://gateway.example/proxy/v1/").full_url,
                         "https://gateway.example/proxy/v1/chat/completions")

    def test_http_is_limited_to_loopback(self):
        for host in ("localhost", "127.0.0.1", "[::1]"):
            with self.subTest(host=host):
                self.assertTrue(self.request(base_url=f"http://{host}:8080/v1").full_url.startswith("http://"))
        for url in ("http://gateway.example/v1", "http://192.168.1.2/v1", "ftp://localhost/v1",
                    "https://user:secret@gateway.example/v1", "https://gateway.example/v1?q=1",
                    "https://gateway.example/v1#fragment", "https://gateway.example/v1\n", ""):
            with self.subTest(url=url), self.assertRaises(ValueError):
                self.request(base_url=url)

    def test_invalid_keys_are_rejected_without_echoing_them(self):
        for key in (None, "", "Bearer private", "private,key", "private\nkey", "privateé", "x" * 4097):
            with self.subTest(key=key), self.assertRaises(ValueError) as raised:
                self.request(provider_key=key)
            self.assertEqual(str(raised.exception),
                             "Set OPENROUTER_API_KEY to a raw key without a Bearer prefix or whitespace")

    def test_invalid_model_or_limit_is_rejected_before_network(self):
        for model in (None, "", " ", "two models"):
            with self.subTest(model=model), self.assertRaises(ValueError):
                self.request(model=model)
        with self.assertRaises(ValueError):
            self.request(max_tokens=0)

    def test_json_result_and_usage_are_printed(self):
        payload = {"choices": [{"message": {"content": "你好"}}],
                   "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}
        status, stdout, stderr, opener, _ = self.invoke(json.dumps(payload).encode())
        self.assertEqual(status, 0)
        self.assertEqual(json.loads(stdout), payload)
        self.assertEqual(stderr, "")
        self.assertEqual(opener.open.call_count, 1)

    def test_optional_model_and_prompt_flags_override_environment(self):
        status, _, _, opener, _ = self.invoke(argv=("--model", "other/model", "--prompt", "hello", "--max-tokens", "9"))
        self.assertEqual(status, 0)
        body = json.loads(opener.open.call_args.args[0].data)
        self.assertEqual(body["model"], "other/model")
        self.assertEqual(body["messages"][0]["content"], "hello")
        self.assertEqual(body["max_tokens"], 9)

    def test_missing_credentials_or_model_do_not_open_a_connection(self):
        for missing in ENV:
            env = dict(ENV)
            env.pop(missing)
            with self.subTest(missing=missing):
                status, stdout, stderr, opener, factory = self.invoke(env=env)
                self.assertEqual(status, 2)
                self.assertEqual(stdout, "")
                self.assertIn(missing, stderr)
                opener.open.assert_not_called()
                factory.assert_not_called()

    def test_timeout_must_be_positive_and_finite(self):
        for value in ("0", "-1", "nan", "inf"):
            with self.subTest(value=value):
                status, _, _, opener, _ = self.invoke(argv=("--timeout", value))
                self.assertEqual(status, 2)
                opener.open.assert_not_called()

    def test_environment_proxies_are_disabled_and_redirects_are_blocked(self):
        status, _, _, _, factory = self.invoke()
        self.assertEqual(status, 0)
        proxy, redirects = factory.call_args.args
        self.assertIsInstance(proxy, urllib.request.ProxyHandler)
        self.assertEqual(proxy.proxies, {})
        self.assertIsInstance(redirects, client.NoRedirect)
        self.assertIsNone(redirects.redirect_request(None, None, 302, "", {}, "https://elsewhere.example"))

    def test_http_errors_and_redirects_are_not_retried_or_dumped(self):
        for code in (302, 401, 429, 502):
            error = urllib.error.HTTPError("https://gateway.example/v1/chat/completions", code, "failed", {},
                                           io.BytesIO(ENV["OPENROUTER_API_KEY"].encode()))
            with self.subTest(code=code):
                status, stdout, stderr, opener, _ = self.invoke(error=error)
                self.assertEqual(status, 1)
                self.assertEqual(stdout, "")
                self.assertIn(f"HTTP {code}", stderr)
                self.assertNotIn(ENV["OPENROUTER_API_KEY"], stderr)
                self.assertEqual(opener.open.call_count, 1)

    def test_structured_upstream_error_is_displayed_with_credentials_redacted(self):
        body = json.dumps({"error": {"message": "No credits for " + ENV["OPENROUTER_API_KEY"],
                                      "metadata": {"raw": "private provider details"}}}).encode()
        error = urllib.error.HTTPError("https://gateway.example/v1/chat/completions", 402, "failed", {},
                                       io.BytesIO(body))
        status, stdout, stderr, opener, _ = self.invoke(error=error)
        self.assertEqual(status, 1)
        self.assertEqual(stdout, "")
        self.assertIn("HTTP 402: No credits for [REDACTED]", stderr)
        self.assertNotIn(ENV["OPENROUTER_API_KEY"], stderr)
        self.assertNotIn("private provider details", stderr)
        self.assertEqual(opener.open.call_count, 1)

    def test_incomplete_http_error_body_falls_back_without_dumping_it(self):
        from http.client import IncompleteRead
        body = Mock()
        body.read.side_effect = IncompleteRead(ENV["OPENROUTER_API_KEY"].encode())
        with patch.dict(client.os.environ, ENV, clear=True):
            self.assertIsNone(client.error_detail(body))

    def test_transport_errors_do_not_echo_exception_secrets(self):
        status, _, stderr, opener, _ = self.invoke(error=urllib.error.URLError(ENV["OPENROUTER_API_KEY"]))
        self.assertEqual(status, 1)
        self.assertNotIn(ENV["OPENROUTER_API_KEY"], stderr)
        self.assertEqual(opener.open.call_count, 1)

    def test_invalid_json_and_error_responses_are_not_dumped(self):
        for body in (b"invalid json", b"[]", json.dumps({"error": {"message": ENV["OPENROUTER_API_KEY"]}}).encode()):
            with self.subTest(body=body):
                status, stdout, stderr, _, _ = self.invoke(body)
                self.assertEqual(status, 1)
                self.assertEqual(stdout, "")
                self.assertNotIn(ENV["OPENROUTER_API_KEY"], stderr)

    def test_oversized_responses_are_rejected(self):
        with patch.object(client, "MAX_RESPONSE_BYTES", 16):
            status, stdout, _, _, _ = self.invoke(b" " * 100)
        self.assertEqual(status, 1)
        self.assertEqual(stdout, "")


if __name__ == "__main__":
    unittest.main()
