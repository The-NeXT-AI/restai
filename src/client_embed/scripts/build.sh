#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../../.."
python3 .github/ci/check_shared_boundaries.py
# PROFILE=release is optional; default remains compatible with native Go/Swift smoke.
profile="${CLIENT_EMBED_PROFILE:-debug}"
simd="${CLIENT_EMBED_SIMD:-0}"
cargo_args=(--profile dev)
case "$profile" in
  debug) ;;
  release) cargo_args=(--release) ;;
  *) echo 'CLIENT_EMBED_PROFILE must be debug or release' >&2; exit 2 ;;
esac
case "$simd" in 0|1) ;; *) echo 'CLIENT_EMBED_SIMD must be 0 or 1' >&2; exit 2 ;; esac
out=target/client_embed
if [[ "$profile" == release ]]; then out="$out/release"; fi
if [[ "$simd" == 1 ]]; then out="$out/simd"; fi
cargo build --locked -p restai-client-embed-ffi "${cargo_args[@]}"
# Keep host builds unaffected by WASM-specific CPU flags. SIMD is opt-in: ship a
# baseline fallback if the host cannot run simd128, and choose in the host loader.
if [[ "$simd" == 1 ]]; then
  RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+simd128" \
    cargo build --locked -p restai-client-embed --features wasm --target wasm32-unknown-unknown "${cargo_args[@]}"
else
  cargo build --locked -p restai-client-embed --features wasm --target wasm32-unknown-unknown "${cargo_args[@]}"
fi
wasm-bindgen "target/wasm32-unknown-unknown/$profile/restai_client_embed.wasm" --out-dir "$out/node" --target nodejs
wasm-bindgen "target/wasm32-unknown-unknown/$profile/restai_client_embed.wasm" --out-dir "$out/web" --target web
printf 'Generated %s (profile=%s simd=%s)\n' "$out" "$profile" "$simd"
