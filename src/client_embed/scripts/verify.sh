#!/usr/bin/env bash
# Run from any directory. No calls to actual LLM APIs.
set -euo pipefail
cd "$(dirname "$0")/../../.."
packages=(-p restai-kernel -p restai-client-embed -p restai-client-embed-ffi)
python3 .github/ci/check_shared_boundaries.py
cargo fmt "${packages[@]}" -- --check
cargo clippy --locked "${packages[@]}" --all-features --all-targets -- -D warnings
cargo clippy --locked "${packages[@]}" --no-default-features --all-targets -- -D warnings
cargo test --locked "${packages[@]}" --all-features
cargo test --locked "${packages[@]}" --no-default-features
for protocol in openai anthropic gemini; do
  cargo test --locked "${packages[@]}" --no-default-features --features "protocol-$protocol"
done
RUSTDOCFLAGS='-D warnings' cargo doc --locked "${packages[@]}" --all-features --no-deps
bash src/client_embed/scripts/build.sh
node --test src/client_embed/tests/js.test.mjs
node src/client_embed/examples/node.mjs
if command -v go >/dev/null; then
  go -C src/client_embed/bindings/go test -race -count=1 ./...
else
  echo 'SKIP: Go not installed'
fi
if [[ "$(uname -s)" == Darwin ]] && command -v swiftc >/dev/null; then
  swiftc -I src/client_embed/bindings/swift -L target/debug \
    -lrestai_client_embed_ffi -Xlinker -rpath -Xlinker "$PWD/target/debug" \
    src/client_embed/bindings/swift/RestaiClient.swift src/client_embed/tests/swift_smoke.swift \
    -o target/client_embed/swift-smoke
  target/client_embed/swift-smoke
else
  echo 'SKIP: macOS Swift smoke unavailable'
fi
if [[ "${VERIFY_CROSS:-0}" == 1 ]]; then
  for target in aarch64-apple-ios x86_64-pc-windows-msvc; do
    cargo check --locked "${packages[@]}" --target "$target"
  done
fi
echo 'client_embed verification completed; Android/.NET and real browser/device tests are separate.'
