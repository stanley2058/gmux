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
- Updated libghostty-vt to 1.1.0.

### Added

- Paste buffers, layouts, synchronized panes, `break-pane` and shell completions.
- A server that recovers from an internal error keeps its shells and a copy of the saved session.

### Fixed

- `gmux server live-handoff` keeps the complete scrollback, pane ids and shell exit status. A server of version 0.1.5 passes on only the last 8 KB of scrollback of each pane, and refuses to hand off more than 64 panes.
- A program that never reads terminal replies no longer grows the server's memory.

### Removed

- Removed agent integration commands and runtime notifications from the TUI/server runtime.
- Remote use now requires an existing compatible remote binary, a same-platform local binary, or `GMUX_REMOTE_BINARY`.
