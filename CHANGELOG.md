# Changelog

## Unreleased

### Changed

- Converted this repository into a source-built personal fork.
- Updated documentation and metadata to point at `https://github.com/stanley2058/gmux`.
- Frames are sent as changes instead of whole screens, idle servers use almost no CPU, and heavy output in one pane slows typing in another far less.
- Ctrl+V in a local session goes straight to the program.
- Unknown commands and options print an error and exit with status 2.
- `kill-tab` without arguments closes the focused tab.
- Bells from background panes reach the terminal. Set `host = false` under `[ui.bell]` to turn this off.
- On Linux, the server and each pane run in their own systemd scope where the user manager allows it. Set `systemd_scopes = false` under `[advanced]` to turn this off.
- Panes report `gmux` as their terminal program instead of the outer terminal.
- Updated libghostty-vt to 1.1.0.

### Added

- Paste buffers, layouts, synchronized panes and `break-pane`, also in the socket API and in shell completions.
- `attach --read-only` and `attach --detach-others`.
- A server that recovers from an internal error keeps its shells and a copy of the saved session.

### Fixed

- `gmux server live-handoff` keeps scrollback, pane ids and open popups. The scrollback of all panes together is limited to 256 MiB, shared between them. A server of version 0.1.5 passes on only the last 8 KB of scrollback of each pane, can change pane ids, and fails to hand off popups or more than 64 panes.
- `gmux --remote <host> --session <name>` checks, stops and upgrades the server of that session instead of the default one.
- A program that never reads terminal replies no longer grows the server's memory.

### Removed

- Removed agent integration commands and runtime notifications from the TUI/server runtime.
- Remote use now requires an existing compatible remote binary, a same-platform local binary, or `GMUX_REMOTE_BINARY`.
