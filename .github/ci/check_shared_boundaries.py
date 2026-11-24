#!/usr/bin/env python3
"""Guard single implementation owners, role-based layout and portable dependencies."""
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
FORBIDDEN = {
    "restai", "restai-embed", "restai-gateway-runtime", "tokio", "tokio-util",
    "hyper", "hyper-util", "reqwest", "socket2", "rquickjs", "rquickjs-core",
    "opentelemetry", "opentelemetry_sdk", "opentelemetry-proto",
    "getrandom", "tracing", "toml", "ring", "object_store", "aws-sdk-s3", "tokenizers", "minijinja", "minijinja-contrib",
}


# These are implementation owners, not duplicated public-API facade trees.
SOURCE_LAYOUT = (
    "src/gateway_runtime/src/lib.rs",
    "src/gateway_runtime/src/config/mod.rs",
    "src/gateway_runtime/src/config/websocket.rs",
    "src/gateway_runtime/src/config/speech_bridge.rs",
    "src/gateway_runtime/src/gateway/engine/websocket/mod.rs",
    "src/gateway_runtime/src/gateway/engine/websocket/meter.rs",
    "src/gateway_runtime/src/governance/access/realtime.rs",
    "src/gateway_runtime/src/governance/access/speech.rs",
    "src/kernel/src/billing/realtime.rs",
    "src/kernel/src/billing/speech.rs",
    "src/kernel/src/protocol/realtime/mod.rs",
    "src/kernel/src/protocol/realtime/usage.rs",
    "src/gateway_runtime/src/config/policy.rs",
    "src/gateway_runtime/src/config/secrets.rs",
    "src/gateway_runtime/src/config/byok.rs",
    "src/gateway_runtime/src/config/simplified.rs",
    "src/gateway_runtime/src/gateway/engine/mod.rs",
    "src/gateway_runtime/src/gateway/engine/catalog.rs",
    "src/gateway_runtime/src/gateway/engine/counting.rs",
    "src/gateway_runtime/src/token_counting/mod.rs",
    "src/gateway_runtime/src/token_counting/config.rs",
    "src/gateway_runtime/src/token_counting/local.rs",
    "src/gateway_runtime/src/gateway/engine/operations.rs",
    "src/gateway_runtime/src/gateway/engine/speech_bridge.rs",
    "src/gateway_runtime/src/gateway/engine/speech_websocket.rs",
    "src/gateway_runtime/src/gateway/engine/media.rs",
    "src/gateway_runtime/src/storage/mod.rs",
    "src/gateway_runtime/src/storage/config.rs",
    "src/gateway_runtime/src/storage/signing.rs",
    "src/gateway_runtime/src/storage/reference.rs",
    "src/gateway_runtime/src/storage/transfer.rs",
    "src/gateway_runtime/src/gateway/body.rs",
    "src/gateway_runtime/src/gateway/state.rs",
    "src/gateway_runtime/src/governance/access/mod.rs",
    "src/gateway_runtime/src/governance/portal/mod.rs",
    "src/gateway_runtime/src/governance/portal/config.rs",
    "src/gateway_runtime/src/governance/portal/journal.rs",
    "src/gateway_runtime/src/gateway/engine/admission.rs",
    "src/gateway_runtime/src/governance/routing/mod.rs",
    "src/gateway_runtime/src/governance/routing/config.rs",
    "src/gateway_runtime/src/governance/routing/execution.rs",
    "src/gateway_runtime/src/governance/routing/selector.rs",
    "src/gateway_runtime/src/extensions/plugin.rs",
    "src/gateway_runtime/src/extensions/javascript/mod.rs",
    "src/gateway_runtime/src/observability/mod.rs",
    "src/gateway_runtime/src/observability/config.rs",
    "src/gateway_runtime/src/observability/metrics.rs",
    "src/gateway_runtime/src/observability/reports.rs",
    "src/gateway_runtime/src/observability/trace.rs",
    "src/gateway_runtime/src/observability/file.rs",
    "src/gateway_runtime/src/integrations/control.rs",
    "src/gateway_runtime/src/integrations/native.rs",
    "src/gateway_runtime/src/integrations/tower.rs",
    "src/kernel/src/lib.rs",
    "src/kernel/src/codec/mod.rs",
    "src/kernel/src/codec/events.rs",
    "src/kernel/src/protocol/mod.rs",
    "src/kernel/src/protocol/adapter.rs",
    "src/kernel/src/protocol/counting.rs",
    "src/kernel/src/protocol/builtin.rs",
    "src/kernel/src/protocol/model/mod.rs",
    "src/kernel/src/protocol/model/media.rs",
    "src/kernel/src/protocol/interactions/mod.rs",
    "src/kernel/src/protocol/interactions/request.rs",
    "src/kernel/src/protocol/interactions/response.rs",
    "src/kernel/src/protocol/interactions/stream.rs",
    "src/kernel/src/protocol/responses/mod.rs",
    "src/kernel/src/protocol/responses/request.rs",
    "src/kernel/src/protocol/responses/response.rs",
    "src/kernel/src/protocol/responses/stream.rs",
    "src/kernel/src/protocol/operations/mod.rs",
    "src/kernel/src/protocol/operations/convert.rs",
    "src/kernel/src/protocol/operations/multipart.rs",
    "src/kernel/src/protocol/operations/speech_ws.rs",
    "src/kernel/src/protocol/operations/speech_ws/streaming.rs",
    "src/kernel/src/protocol/metering.rs",
    "src/kernel/src/protocol/transcode.rs",
    "src/kernel/src/billing/mod.rs",
    "src/kernel/src/billing/usage.rs",
    "src/kernel/src/billing/pricing.rs",
    "src/kernel/src/billing/ledger.rs",
    "src/kernel/src/client/mod.rs",
    "src/kernel/src/client/config.rs",
    "src/kernel/src/client/types.rs",
    "src/kernel/src/client/session.rs",
    "src/kernel/src/support/clock.rs",
    "src/kernel/src/support/error.rs",
)
LEGACY_OWNERS = (
    "src/gateway_runtime/src/access", "src/gateway_runtime/src/engine",
    "src/gateway_runtime/src/javascript", "src/gateway_runtime/src/routing",
    "src/gateway_runtime/src/telemetry", "src/kernel/src/codec/protocol",
)


def check_source_layout(root=ROOT):
    missing = [name for name in SOURCE_LAYOUT if not (root / name).is_file()]
    if missing:
        raise SystemExit("Missing implementation owner: " + ", ".join(missing))
    duplicates = [name for name in LEGACY_OWNERS if (root / name).exists()]
    for crate in ("gateway_runtime", "kernel"):
        duplicates.extend(str(path.relative_to(root))
                          for path in (root / "src" / crate / "src").glob("*.rs")
                          if path.name != "lib.rs")
    if duplicates:
        raise SystemExit("Legacy/flat implementation returned: " + ", ".join(duplicates))


def main():
    check_source_layout()
    output = subprocess.check_output([
        "cargo", "tree", "--locked", "--offline", "--edges", "normal", "--prefix", "none",
        "--target", "wasm32-unknown-unknown", "--all-features", "-p", "restai-kernel",
        "-p", "restai-client-embed",
    ], cwd=ROOT, text=True)
    names = {line.split()[0] for line in output.splitlines() if line.strip()}
    unexpected = names & FORBIDDEN
    if unexpected:
        raise SystemExit("Nonportable client/kernel dependencies: " + ", ".join(sorted(unexpected)))
    for old in (
        "src/core/src/codec", "src/core/src/extensions/billing.rs", "src/embed/src/engine",
        "src/embed/src/billing.rs", "src/client_embed/src/codec", "src/client_embed/src/session.rs",
        "src/client_embed/src/billing.rs", "src/client_embed/codec-manifest.json",
        "src/client_embed/scripts/sync-codec.py",
    ):
        if (ROOT / old).exists():
            raise SystemExit("Duplicate shared implementation returned: " + old)
    print("PASS: role-based single implementation owners; WASM graph excludes native runtimes/VMs")

if __name__ == "__main__":
    main()
