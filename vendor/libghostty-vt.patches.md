# libghostty-vt local patches

This file tracks intentional local changes applied on top of the vendored
`libghostty-vt` source. Remove a patch only when the vendored source commit
contains the upstream fix and the listed verification still passes.

## 0001 no threadlocal signal stack

status: active

patch: `vendor/patches/libghostty-vt/0001-no-threadlocal-signal-stack.patch`

vendored base: `vt-1.1.0`

local files:

- `vendor/libghostty-vt/src/lib_vt.zig`

reason: Zig's standard library reserves a 256 KiB threadlocal signal stack in
safe builds. In a static library it lands in the thread-local storage of every
thread of the host program. The gmux server runs about 40 threads, so this cost
about 10 MB of resident memory.

remove when: upstream sets `signal_stack_size = null` for lib-vt, or gmux stops
building the library with `-Doptimize=safe`.

verification: `readelf -lW target/release/gmux | grep TLS` shows a memory size
below `0x1000`.

## 0002 untouched pool does not fill pages

status: active

patch: `vendor/patches/libghostty-vt/0002-untouched-pool-does-not-fill-pages.patch`

vendored base: `vt-1.1.0`

local files:

- `vendor/libghostty-vt/src/datastruct/untouched_pool.zig`

reason: each screen preallocates four scrollback pages that should cost only
address space until they are used. In safe builds the allocator interface fills
them with `0xAA`, which makes about 1.5 MB per screen resident. The patch asks
the allocator for raw memory. `PageList` already zeroes a page before use in
safe builds.

remove when: upstream's `UntouchedPool` no longer writes to preallocated items
in safe builds, or gmux stops building the library with `-Doptimize=safe`.

verification:

```sh
zig build test-lib-vt -Demit-lib-vt -Dtest-filter="UntouchedPool"
```
