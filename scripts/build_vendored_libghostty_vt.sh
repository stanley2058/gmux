#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
VENDORED_DIR=${VENDORED_GHOSTTY_DIR:-"$ROOT_DIR/vendor/libghostty-vt"}
OPTIMIZE=${LIBGHOSTTY_VT_OPTIMIZE:-safe}
LOCAL_ZIG="$ROOT_DIR/vendor/zig-$(cat "$ROOT_DIR/vendor/zig-version")/zig"

if [[ ! -f "$VENDORED_DIR/build.zig" ]]; then
  echo "error: vendored libghostty-vt source not found at $VENDORED_DIR" >&2
  exit 1
fi

if [[ -z "${ZIG:-}" ]]; then
  if [[ -x "$LOCAL_ZIG" ]]; then ZIG=$LOCAL_ZIG; else ZIG=zig; fi
fi

cd "$VENDORED_DIR"
# Matches build.rs, which explains the version and cache settings.
export ZIG_GLOBAL_CACHE_DIR="$VENDORED_DIR/.zig-cache/global"
"$ZIG" build "$@" -Demit-lib-vt -Doptimize="$OPTIMIZE" \
  -Dversion-string="$(cat LIB_VERSION)" \
  --system "${LIBGHOSTTY_VT_ZIG_SYSTEM_DIR:-"$ROOT_DIR/vendor/libghostty-vt-deps"}"

echo
printf 'built libghostty-vt in %s/zig-out\n' "$VENDORED_DIR"
