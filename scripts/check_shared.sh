#!/usr/bin/env bash
# Shared architecture, native entry parity, performance invariants and WASM.
set -euo pipefail
cd "$(dirname "$0")/.."
python3 scripts/check_shared_boundaries.py
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
cargo clippy --locked --workspace --no-default-features --all-targets -- -D warnings
cargo test --locked --workspace --all-features --all-targets
cargo test --locked --workspace --no-default-features --all-targets
# A sibling entry may enable a kernel codec without enabling wrapper-local flags.
cargo test --locked --workspace --no-default-features \
  --features restai-client-embed/protocol-openai --all-targets
for protocol in openai anthropic gemini; do
  cargo clippy --locked -p restai -p restai-embed -p restai-gateway-runtime \
    --no-default-features --features "protocol-$protocol" --all-targets -- -D warnings
  cargo test --locked -p restai -p restai-embed -p restai-gateway-runtime \
    --no-default-features --features "protocol-$protocol" --all-targets
done
cargo test --locked --release -p restai-kernel --test json --test metering --test protocols --test multimodal --test operations
RUSTDOCFLAGS='-D warnings' cargo doc --locked --workspace --all-features --no-deps
cargo check --locked -p restai-kernel -p restai-client-embed --all-features --target wasm32-unknown-unknown
cargo check --locked -p restai-kernel -p restai-client-embed --no-default-features \
  --features wasm --target wasm32-unknown-unknown
for protocol in openai anthropic gemini; do
  cargo check --locked -p restai-kernel -p restai-client-embed --no-default-features \
    --features "wasm,protocol-$protocol" --target wasm32-unknown-unknown
done
bash src/client_embed/scripts/verify.sh
python3 -m unittest discover -s scripts -p 'test_*.py'
echo 'Shared kernel / three-entry verification passed (real browser/device certification is separate).'
