#!/usr/bin/env bash
set -eu

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
version="$(cat "$repo_root/vendor/zig-version")"
vendor_dir="$repo_root/vendor/zig-$version"
download_dir="$repo_root/vendor/.zig-downloads"

if [ -x "$vendor_dir/zig" ] && [ "$("$vendor_dir/zig" version)" = "$version" ]; then
    printf 'zig %s already available at %s\n' "$version" "$vendor_dir/zig"
    exit 0
fi

case "$(uname -s)" in
    Linux) os="linux" ;;
    Darwin) os="macos" ;;
    *)
        printf 'unsupported OS for Zig bootstrap: %s\n' "$(uname -s)" >&2
        exit 1
        ;;
esac

case "$(uname -m)" in
    x86_64|amd64) arch="x86_64" ;;
    aarch64|arm64) arch="aarch64" ;;
    *)
        printf 'unsupported architecture for Zig bootstrap: %s\n' "$(uname -m)" >&2
        exit 1
        ;;
esac

target="$arch-$os"
archive="zig-$target-$version.tar.xz"
url="https://ziglang.org/download/$version/$archive"
tmp_archive="$download_dir/$archive"
tmp_dir="$download_dir/extract-$target"

checksum="$(awk -v name="$archive" '$2 == name { print $1 }' "$repo_root/vendor/zig-checksums.txt")"
if [ -z "$checksum" ]; then
    printf 'no pinned checksum for %s in vendor/zig-checksums.txt\n' "$archive" >&2
    exit 1
fi

mkdir -p "$download_dir"
rm -rf "$tmp_dir"

printf 'downloading %s\n' "$url"
curl -fsSL --retry 3 --connect-timeout 10 --max-time 300 -o "$tmp_archive" "$url"

if command -v sha256sum >/dev/null 2>&1; then
    actual_checksum="$(sha256sum "$tmp_archive" | cut -d ' ' -f 1)"
else
    actual_checksum="$(shasum -a 256 "$tmp_archive" | cut -d ' ' -f 1)"
fi
if [ "$actual_checksum" != "$checksum" ]; then
    printf 'checksum mismatch for %s: expected %s, got %s\n' "$archive" "$checksum" "$actual_checksum" >&2
    rm -f "$tmp_archive"
    exit 1
fi

mkdir -p "$tmp_dir"
tar -xJf "$tmp_archive" -C "$tmp_dir" --strip-components=1

rm -rf "$vendor_dir"
mv "$tmp_dir" "$vendor_dir"

actual="$("$vendor_dir/zig" version)"
if [ "$actual" != "$version" ]; then
    printf 'bootstrapped Zig version mismatch: expected %s, got %s\n' "$version" "$actual" >&2
    exit 1
fi

printf 'zig %s available at %s\n' "$version" "$vendor_dir/zig"
