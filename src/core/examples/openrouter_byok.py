#!/usr/bin/env python3
"""Call OpenRouter through restai with request-scoped BYOK (Python stdlib only).

Start restai with the adjacent openrouter-byok.toml, then set client environment:
RESTAI_GATEWAY_KEY, OPENROUTER_API_KEY, OPENROUTER_MODEL.
RESTAI_BASE_URL defaults to http://127.0.0.1:8080/v1; it is the GATEWAY URL.
This text-chat example uses JSON (stream=false), does not retry, and never prints keys.
"""
import argparse
from http.client import HTTPException
import ipaddress
import json
import math
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

MAX_RESPONSE_BYTES = 8 * 1024 * 1024


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Never resend either credential to a redirect target."""
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def credential(name, value):
    if (not value or len(value) > 4096
            or any(not 33 <= ord(char) <= 126 or char == "," for char in value)):
        raise ValueError(f"Set {name} to a raw key without a Bearer prefix or whitespace")
    return value


def endpoint(base_url):
    if any(ord(char) < 33 for char in base_url):
        raise ValueError("RESTAI_BASE_URL must not contain whitespace")
    parsed = urllib.parse.urlsplit(base_url)
    if (parsed.scheme not in ("http", "https") or not parsed.hostname
            or parsed.username is not None or parsed.password is not None
            or parsed.query or parsed.fragment):
        raise ValueError("RESTAI_BASE_URL must be a gateway HTTP(S) base URL without credentials/query/fragment")
    if parsed.scheme == "http":
        try:
            loopback = ipaddress.ip_address(parsed.hostname).is_loopback
        except ValueError:
            loopback = parsed.hostname == "localhost"
        if not loopback:
            raise ValueError("Use HTTPS for a remote gateway; plaintext HTTP is loopback-only")
    return base_url.rstrip("/") + "/chat/completions"


def build_request(base_url, model, prompt, provider_key, gateway_key, max_tokens=128):
    if not model or not model.strip() or any(char.isspace() for char in model):
        raise ValueError("Set OPENROUTER_MODEL or --model to an available OpenRouter model ID")
    if max_tokens < 1:
        raise ValueError("--max-tokens must be positive")
    provider_key = credential("OPENROUTER_API_KEY", provider_key)
    gateway_key = credential("RESTAI_GATEWAY_KEY", gateway_key)
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "stream": False,
    }
    return urllib.request.Request(
        endpoint(base_url),
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json",
            "Authorization": f"Bearer {gateway_key}",
            "X-Restai-Upstream-Key": provider_key,
        },
        method="POST",
    )


def error_detail(response):
    """Display only a bounded structured message, never an arbitrary provider body."""
    try:
        data = response.read(16 * 1024 + 1)
        if len(data) > 16 * 1024:
            return None
        value = json.loads(data)
        error = value.get("error", {}) if isinstance(value, dict) else {}
        message = error.get("message") if isinstance(error, dict) else None
        if not isinstance(message, str):
            return None
        for name in ("OPENROUTER_API_KEY", "RESTAI_GATEWAY_KEY"):
            secret = os.environ.get(name)
            if secret:
                message = message.replace(secret, "[REDACTED]")
        message = re.sub(r"(?i)\bBearer\s+[^\s\"',;]+", "Bearer [REDACTED]", message)
        message = re.sub(r"\b(?:sk-|AIza)[A-Za-z0-9_.*-]+", "[REDACTED]", message)
        return " ".join(message.split())[:2048]
    except (OSError, ValueError, HTTPException):
        return None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default=os.environ.get(
        "RESTAI_BASE_URL", "http://127.0.0.1:8080/v1"),
        help="restai gateway base URL including /v1 (not the OpenRouter URL)")
    parser.add_argument("--model", default=os.environ.get("OPENROUTER_MODEL"))
    parser.add_argument("--prompt", default="请用一句话介绍你自己。")
    parser.add_argument("--max-tokens", type=int, default=128)
    parser.add_argument("--timeout", type=float, default=60)
    args = parser.parse_args(argv)
    try:
        if not math.isfinite(args.timeout) or args.timeout <= 0:
            raise ValueError("--timeout must be a positive finite number")
        request = build_request(
            args.base_url, args.model, args.prompt,
            os.environ.get("OPENROUTER_API_KEY"),
            os.environ.get("RESTAI_GATEWAY_KEY"), args.max_tokens)
    except ValueError as error:
        parser.error(str(error))
    # Avoid inherited environment proxies and fail closed on redirects.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    try:
        with opener.open(request, timeout=args.timeout) as response:
            data = response.read(MAX_RESPONSE_BYTES + 1)
        if len(data) > MAX_RESPONSE_BYTES:
            raise ValueError("response too large")
        result = json.loads(data)
        if not isinstance(result, dict) or "error" in result:
            raise ValueError("invalid or error response")
    except urllib.error.HTTPError as error:
        status = error.code
        detail = error_detail(error)
        error.close()
        if detail:
            print(f"HTTP {status}: {detail}", file=sys.stderr)
        else:
            print(f"HTTP {status}: request failed; check gateway authentication, OpenRouter key/model access and quota. "
                  "Redirects and automatic retries are disabled.", file=sys.stderr)
        return 1
    except (urllib.error.URLError, OSError, ValueError, HTTPException):
        # Do not echo exceptions or upstream error bodies that could contain credentials.
        print("Request failed or returned invalid JSON; check the gateway URL, TLS and gateway reports.",
              file=sys.stderr)
        return 1
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
