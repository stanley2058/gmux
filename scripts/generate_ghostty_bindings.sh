#!/usr/bin/env bash
# Regenerate src/ghostty/bindings.rs from the vendored libghostty-vt headers.
set -euo pipefail

bindgen_version="0.72.1"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
include_dir="$repo_root/vendor/libghostty-vt/include"
bindgen="${BINDGEN:-bindgen}"

if [ "$("$bindgen" --version 2>/dev/null)" != "bindgen $bindgen_version" ]; then
    printf 'bindgen %s is required: cargo install --locked bindgen-cli@%s\n' "$bindgen_version" "$bindgen_version" >&2
    exit 1
fi

"$bindgen" "$include_dir/ghostty/vt.h" \
    --no-doc-comments \
    --with-derive-default \
    --allowlist-item '(Ghostty|ghostty_|GHOSTTY_).*' \
    --output "$repo_root/src/ghostty/bindings.rs" \
    -- -I"$include_dir"
