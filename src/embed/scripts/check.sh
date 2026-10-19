#!/usr/bin/env bash
# Run from any directory. Only formats/checks embed; never rewrites core.
set -euo pipefail
cd "$(dirname "$0")/../../.."
cargo fmt -p restai-embed -- --check
cargo clippy --locked -p restai-embed --all-features --all-targets -- -D warnings
cargo clippy --locked -p restai-embed --no-default-features --all-targets -- -D warnings
cargo test --locked -p restai-embed --all-features --all-targets
cargo test --locked -p restai-embed --no-default-features --all-targets
for features in protocol-openai protocol-anthropic protocol-gemini protocols tower axum javascript; do
  cargo clippy --locked -p restai-embed --no-default-features --features "$features" --all-targets -- -D warnings
  cargo test --locked -p restai-embed --no-default-features --features "$features" --all-targets
done
