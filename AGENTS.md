# gmux

Terminal multiplexer and session manager. Rust + ratatui.

## Principles

- **State is separated from runtime.** `AppState` is pure data, testable without PTYs or async. `PaneState` is separate from `PaneRuntime`. Workspace logic should not need real terminals.
- **Render is pure.** `compute_view()` handles geometry and mutations. `render()` takes `&AppState` and only draws. Never mutate state during render.
- **No god objects.** If a module is doing too many things, split it. `app/` is already split into state, actions, and input. Keep it that way.
- **Platform code is isolated.** OS-specific behavior lives in `src/platform/`. Core modules should not grow scattered `#[cfg(target_os)]` branches.
- **Detection is evidence-based.** When changing screen detection, first capture representative pane output with `gmux pane read <pane_id> --source recent --format text` and, when styling or alternate screen behavior matters, `--format ansi`. Match stable visible controls, not incidental whole-pane text.
- **UI patterns should be reused.** Gmux is a mouse-first TUI. New dialogs, onboarding, settings, and overlays should follow the existing UI language and interaction patterns.
- **Input latency is sacred.** Keyboard and mouse input must not be blocked by rendering, serialization, mirror clients, or slow client writers. Active-client input should flush immediately.
- **Active clients win.** In multi-client rendering, the active client must behave like a single client as much as possible. Background clients may receive deferred, dropped, or slightly delayed updates rather than increasing active-client frame time.
- **Performance changes need evidence.** Rendering pipeline changes should preserve or improve active-client `input->frame`, frame interval, server render/build/prepare/serialize/send timing, and queue-depth metrics. If adding work to the hot path, instrument it or justify why it is negligible.

## Development

Use `just` recipes by default:

```bash
just test-fast
just test
just check
```

Use `just test-fast` for the normal edit/agent feedback loop; it runs in-source Rust tests plus maintenance tests without spawning the full process/PTY/socket integration suite. Use `just test-integration` for the parallel integration tier, `just test-integration-serial` when debugging order-sensitive integration failures, and `just test` for the full test suite.

Run `just check` before committing unless a narrower validation is explicitly acceptable. Do not bypass failing checks; fix the failure or explain exactly why the narrower check is enough.

Benchmarks are ignored tests that run in release mode:

- `just bench-render-pipeline`: pane parsing and rendering of a dense scene
- `just bench-input-latency`: a held key through a real server and client socket
- `just bench-input-latency-synthetic`, `just bench-cursor-latency-synthetic`: the same path in one process
- `just bench-host-scroll-latency`, `just bench-copy-scrollback-latency`: movement through long scrollback
- `just bench-all`: all of the above. CI runs it to prove that they still work, not for its timings.

Compare against the parent commit on an idle machine and repeat runs, because single runs differ by 10% or more. `GMUX_RENDER_PROF=1` gives the same stages for a live server.

Seeded property tests cover input parsing, wire decoding, and the VT parser. Set `GMUX_FUZZ_CASES` to run more cases and `GMUX_FUZZ_SEED` to repeat a reported seed. `just stress-vt` runs the VT parser test for longer.

Unit tests live next to the code (`#[cfg(test)] mod tests`). New `AppState` or `Workspace` behavior should be testable with `AppState::test_new()` and `Workspace::test_new()` without PTYs.

The vendored `libghostty-vt` build requires the exact Zig version in `vendor/zig-version`. If `vendor/zig-<version>/zig` is absent and `zig` on `PATH` is another version, run `just bootstrap-zig` before `just check`. The downloaded Zig tree is intentionally gitignored; `build.rs` uses it automatically when `ZIG` is unset. To change the version, update `vendor/zig-version` and the hashes in `vendor/zig-checksums.txt`; nothing else names it.

## Vendored libghostty-vt

`vendor/libghostty-vt` is an unpacked upstream release and `vendor/libghostty-vt-deps` holds the Zig packages it needs, so builds work offline. `vendor/libghostty-vt.vendor.json` records the release, its commit and the archive hashes. Do not edit either tree by hand.

To update to a release, for example 1.1.0:

1. Run `python3 scripts/vendor_libghostty_vt.py 1.1.0`. It downloads, verifies and unpacks both archives, then applies the local patches.
2. Update `vendor/zig-version` if the release needs another Zig.
3. Run `scripts/generate_ghostty_bindings.sh` and adapt `src/ghostty/`. Option values are `void*`, so the compiler cannot see a changed value type: read the header diff for every option gmux sets or reads.
4. Run `just check`. `src/ghostty/abi_tests.rs` compares the bindings with the linked library's own type metadata.

Local patches on top of the vendored source must be tracked in `vendor/libghostty-vt.patches.md` and stored as patch files under `vendor/patches/libghostty-vt/`. Each entry should say why the patch exists, the touched files, verification, and the exact removal condition.

When updating libghostty-vt, check every active patch in `vendor/libghostty-vt.patches.md`. If the new upstream commit contains the fix, remove the local patch and index entry, then rerun the listed verification. If not, reapply the patch on top of the new vendored source.

`just check` runs maintenance tests that verify local libghostty-vt patch files are listed in the index and reverse-apply cleanly against the vendored tree. Do not leave a patch file untracked or an indexed patch unapplied.

## Code Conventions

- Rust: no `unwrap()` in production code. Use `tracing` for logging. Use `#[allow]` only with a comment explaining why.
- Do not add dependencies without a reason. Check whether existing dependencies cover the need first.
- When changing the server/client wire protocol, update `src/protocol/wire.rs::PROTOCOL_VERSION` only if the current source protocol is not already greater than the latest compatible protocol. Update hardcoded protocol expectations and manual protocol fixtures in tests.
- Keep documentation local and source-oriented. Prefer instructions that match the workflows maintained in this repository.

## Commit Style

Use lowercase conventional commits, no emojis, and no AI co-author lines.
