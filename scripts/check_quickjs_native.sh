#!/bin/sh
# Standalone C engine stress check. Writes only under target; no cargo changes.
set -eu
cd "$(dirname "$0")/.."
OUT="${QUICKJS_NATIVE_CHECK_DIR:-target/quickjs-native-check}"
mkdir -p "$OUT"
Q=vendor/rquickjs-sys/quickjs
"${CC:-clang}" -std=c11 -D_GNU_SOURCE -g -O1 -fno-omit-frame-pointer \
  -fsanitize=address,undefined -fno-sanitize-recover=all -I "$Q" \
  vendor/rquickjs-sys/tests/host-lazy.c "$Q/quickjs.c" "$Q/libregexp.c" \
  "$Q/libunicode.c" "$Q/dtoa.c" -lm -lpthread -o "$OUT/host-lazy-sanitized"
"$OUT/host-lazy-sanitized"
