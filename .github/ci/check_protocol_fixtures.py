#!/usr/bin/env python3
"""Offline integrity check for independently reviewed protocol fixtures.

Optional --source-dir checks cached source bytes too. It does not fetch mutable
HTML during CI, validate the entire vendor schema, or call an inference API.
"""
import argparse
import hashlib
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "src/kernel/tests/fixtures/protocol-conformance-sources.json"
PROTOCOLS = {"openai", "openai-responses", "anthropic", "gemini", "gemini-interactions"}


def check(source_dir=None):
    manifest = json.loads(MANIFEST.read_text())
    sources = {s["id"]: s for s in manifest["sources"]}
    assert len(sources) == len(manifest["sources"]), "duplicate source id"
    assert {f["protocol"] for f in manifest["fixtures"]} == PROTOCOLS
    for fixture in manifest["fixtures"]:
        path = (ROOT / fixture["path"]).resolve()
        assert path.is_relative_to(ROOT), "fixture outside repository"
        data = path.read_bytes()
        assert hashlib.sha256(data).hexdigest() == fixture["sha256"], f"unreviewed fixture change: {path}"
        value = json.loads(data)
        assert value["protocol"] == fixture["protocol"]
        assert fixture["source_ids"] and set(fixture["source_ids"]) <= sources.keys()
        for key in ["request", "response", "tool_response", "events", "tool_events", "expected"]:
            assert key in value, f"missing {key} in {path}"
        for key in ["events", "tool_events"]:
            assert value[key], f"empty {key} in {path}"
            for event in value[key]:
                assert set(event) == {"event", "data"}, f"invalid fixture event in {path}"
        if source_dir:
            for source_id in fixture["source_ids"]:
                source = sources[source_id]
                cached = Path(source_dir) / source["cache_file"]
                assert hashlib.sha256(cached.read_bytes()).hexdigest() == source["sha256"], f"source drift: {cached}"
    if source_dir:
        for source in sources.values():
            data = (Path(source_dir) / source["cache_file"]).read_bytes()
            assert len(data) == source["bytes"]
            assert hashlib.sha256(data).hexdigest() == source["sha256"], source["id"]
    return len(manifest["fixtures"]), len(sources)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-dir", type=Path)
    args = parser.parse_args()
    fixtures, sources = check(args.source_dir)
    print(f"Verified {fixtures} protocol fixtures; {sources} official source records"
          + (" and cached bytes" if args.source_dir else " (source cache not checked)"))


if __name__ == "__main__":
    main()
