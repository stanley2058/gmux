# gmux

**A terminal multiplexer with persistent sessions, tabs, panes, and a scriptable local socket.**

This is a modified fork of [herdr](https://github.com/ogulcancelik/herdr). Fork modifications began on 2026-06-05 with commit `935d4ce4`; this fork removes agent integrations and focuses on becoming a tmux replacement.

## Install

Install the latest release:

```bash
curl -fsSL https://raw.githubusercontent.com/stanley2058/gmux/main/install.sh | bash
```

Install a specific version:

```bash
curl -fsSL https://raw.githubusercontent.com/stanley2058/gmux/main/install.sh | GMUX_VERSION=v0.1.0 bash
```

By default, the installer writes to `~/.local/bin`. Set `GMUX_INSTALL_DIR` to use another directory.
Shell completions are installed for bash, zsh, and fish by default. Set `GMUX_INSTALL_COMPLETIONS=0` to skip them.

The installer checks the archive against the published `SHA256SUMS`. Releases after v0.1.5 also carry a build attestation, which proves that this repository's release workflow built the archive. To check a downloaded archive with the GitHub CLI:

```bash
gh attestation verify gmux-linux-x86_64.tar.gz --repo stanley2058/gmux
```

## Build

Requirements:

- Rust through `rustup`, which reads the version from `rust-toolchain.toml`
- Zig, in the exact version named in `vendor/zig-version`. `just bootstrap-zig` downloads it into `vendor/` and checks its SHA-256
- `just` for the local task recipes
- Python 3 for the test recipes

Build a release binary:

```bash
just bootstrap-zig
cargo build --release --locked
./target/release/gmux
```

Run checks:

```bash
just test
just check
```

Install locally if desired:

```bash
just install
```

Print shell completions manually:

```bash
gmux completions bash
gmux completions zsh
gmux completions fish
```

## Quick Start

Start or attach the default session:

```bash
gmux
```

Use the first pane like a normal shell. Press `ctrl+b`, then `%` to split left/right, `ctrl+b`, then `"` to split top/bottom, and `ctrl+b`, then `c` to create a tab.

Detach with `ctrl+b d`. The client exits, but the session server and pane processes keep running. Reattach later with:

```bash
gmux
```

Named sessions are separate server namespaces:

```bash
gmux new -s work
gmux attach -t work
gmux ls
gmux session rename work api
gmux kill-session -t api
```

## Concepts

**Server and client.** A gmux session is owned by a background server. Clients attach to that server, render its panes, and forward input. Detaching closes only the client. `gmux kill-session` stops the server and exits its panes.

**Sessions, tabs, panes.** A session contains tabs, and a tab contains panes. Panes are real PTYs running shells or commands.

**Copy mode.** Press `ctrl+b [` for keyboard copy mode. Move with `h/j/k/l`, `w/b/e`, and `{`/`}`. With shell integration (OSC 133), `[` and `]` jump to the previous and next prompt. Start selection with `v` or Space, copy with `y` or Enter, open a frozen scrollback snapshot with `o`/`O` for pager/editor, and exit with `q` or Esc. Mouse selection inside panes is supported too. Search with `/` or, towards older output, `?`. `n` repeats a search in its direction and `N` reverses it. Set `copy_search_smart_case = true` under `[ui]` to ignore case in searches without an uppercase letter.

**Paste buffers.** Text copied in gmux, by a pane program, or with `gmux set-buffer` goes to a list in the server's memory. Press `ctrl+b =` to pick an entry to paste, or use the pane's right-click menu. The list holds up to 50 entries of at most 1 MiB each and 8 MiB in total, is never written to disk, and is lost when the server restarts or upgrades.

**Synchronized input.** `gmux synchronize-panes on` sends what you type or paste, also from the paste buffer list, to every pane of the tab except popups. The tab bar marks a synchronized tab. While a pane is zoomed or a popup has focus, only that pane gets the input. The commands `send-text`, `send-keys` and `paste-buffer` always go to one pane. It turns off when the server restarts or upgrades.

**Remote attach.** gmux can run on a remote host over SSH while preserving the local terminal experience:

```bash
gmux --remote workbox
gmux --remote ssh://you@server:2222
```

Remote auto-downloads are disabled in this fork. Install a matching `gmux` binary on the remote host manually, use a same-platform local binary, or set `GMUX_REMOTE_BINARY` to a target-compatible binary.

## CLI

Sessions:

```bash
gmux
gmux new -s <name>
gmux attach -t <name> [-r|--read-only] [-d|--detach-others]
gmux ls
gmux kill-session -t <name>
gmux session rename <old> <new>
gmux detach
```

`gmux session rename` and `gmux session delete` only support stopped sessions. For the default session, they move or remove only session-owned state/socket files and leave config and logs in place.

A read-only client shows the session but cannot type, resize panes, or change the theme. It accepts only the detach keys. `--detach-others` disconnects every other client.

Tabs:

```bash
gmux new-tab [-n name] [-c cwd]
gmux list-tabs
gmux select-tab -t <index|id>
gmux rename-tab -t <index|id> <name>
gmux kill-tab -t <index|id>
gmux last-tab
gmux move-tab [-s tab] -t <number>
gmux select-layout [-t tab] <even-horizontal|even-vertical|main-vertical|tiled>
gmux synchronize-panes [-t tab] [on|off]
```

`last-tab` returns to the tab used before this one. A tab id such as `t_2` is the tab's position, so it changes when tabs move or close.

Panes:

```bash
gmux split-pane [-h|-v] [-c cwd] [command ...]
gmux select-pane [-L|-R|-U|-D|-t pane]
gmux last-pane
gmux resize-pane [-L|-R|-U|-D [N]]
gmux resize-pane -Z [-t pane]
gmux swap-pane [-s pane] [-t pane] [-U|-D]
gmux join-pane -s <pane> [-t pane] [-h|-v] [-d]
gmux break-pane [-s pane] [-n name] [-d]
gmux kill-pane -t <pane>
gmux send-keys [-t pane] <key> [key ...]
gmux send-text [-t pane] <text>
gmux capture-pane [-t pane] [-S lines|-] [-e]
gmux pane popup <pane_id> [--width N|N%] [--height N|N%] [--x N|N%|C] [--y N|N%|C] [--cwd PATH] [command ...]
```

`resize-pane -Z` toggles zoom. `capture-pane -S -` prints the whole scrollback. A pane keeps its id, such as `p_3`, until it closes, also after a server restart or upgrade.

Paste buffers:

```bash
gmux list-buffers
gmux show-buffer [-b buffer]
gmux set-buffer [-b buffer] <text>|-
gmux delete-buffer [-b buffer]
gmux paste-buffer [-b buffer] [-t pane]
```

Without `-b`, `set-buffer` adds a new buffer and the other commands use the newest one. `set-buffer -` reads the text from stdin. Use `--` before a text that starts with a dash: `gmux set-buffer -- -v`.

Scriptable namespaces remain available for lower-level automation:

```bash
gmux session <list|attach|stop|rename|delete>
gmux tab <list|create|get|focus|rename|close|last|move|layout|synchronize>
gmux pane <list|get|read|rename|split|popup|close|send-text|send-keys|run|last|zoom|swap|join|break>
gmux buffer <list|show|set|delete|paste>
gmux wait output <pane_id> --match <text> [--timeout MS]
gmux terminal attach <terminal_id> [--takeover]
gmux config reset-keys
gmux server <stop|live-handoff|reload-config>
```

Every public command and subcommand supports `--help`. Errors go to stderr. Wrong usage, such as an unknown option, exits with 2. Shell completions are available with `gmux completions <bash|zsh|fish>`.

## Keybindings

The default prefix is `ctrl+b`.

| key                     | action              |
| ----------------------- | ------------------- |
| `prefix+c`              | new tab             |
| `prefix+n` / `prefix+p` | next / previous tab |
| `prefix+1..9`           | switch tab          |
| `prefix+g`              | session navigator   |
| `prefix+h/j/k/l`        | focus pane          |
| `prefix+%` / `prefix+"` | split pane          |
| `prefix+x`              | close pane          |
| `prefix+z`              | zoom pane           |
| `prefix+r`              | resize mode         |
| `prefix+[`              | copy mode           |
| `prefix+=`              | paste buffers       |
| `prefix+o` / `prefix+O` | page / edit scrollback |
| `prefix+d`              | detach              |

Mouse is supported for pane focus, pane resizing, tab selection, and scrollback. Resize mode uses `h/j/k/l` and Esc exits.

`break_pane` and `synchronize_panes` have no default key. Set them under `[keys]`.

## Configuration

Config file:

```text
~/.config/gmux/config.toml
```

Print the full default config:

```bash
gmux --default-config
```

gmux supports theme, terminal, remote, mouse, toast, and keybinding settings. Logs are written under `~/.config/gmux/`; in persistent session mode, `gmux-client.log` and `gmux-server.log` are usually the useful files.

When clients of different sizes share a session, `window_size` under `[ui]` picks the size: `latest` follows the client used last and is the default, `largest` and `smallest` use the largest or smallest width and height of all clients. Read-only clients and clients of `gmux terminal attach` do not count. With `largest`, a smaller client shows the top left part.

Custom keybindings can run shell commands. For example, bind `prefix+alt+g` to open `lazygit` in a popup over the active pane:

```toml
[[keys.command]]
key = "prefix+alt+g"
type = "shell"
description = "Open lazygit in a popup"
command = "${GMUX_BIN_PATH:-gmux} pane popup $GMUX_ACTIVE_PANE_ID --width 80% --height 80% -- lazygit"
```

On Linux, gmux asks the systemd user manager to run the server and each pane in their own scope, so that a program that runs out of memory in one pane is less likely to take the others down. A process that cannot be moved stays in the scope it was started in, for example over SSH for a user who does not linger. Set `systemd_scopes = false` under `[advanced]` to turn this off from the next server start.

Panes describe gmux, not the terminal it runs in: `TERM_PROGRAM` is `gmux`, and variables that identify the outer terminal are removed.

### Upgrading a running server

After you install a new version, move the running panes to it without stopping them:

```bash
gmux server live-handoff                     # the session you are in, or else the default one
gmux --session default server live-handoff   # one session by name
gmux server live-handoff --all-sessions
```

The new server runs the `gmux` that you call, or the one given with `--import-exe`. If the handoff fails, the old server keeps the panes.

Attached clients restart with the command they were started with, and reattach. If that command still runs the old version, start the new `gmux` yourself. Clients of `gmux terminal attach` exit.

`gmux --remote workbox --handoff` does the same for the server on a remote host before it attaches. If the handoff fails there, gmux asks whether to stop the remote server instead, which ends its panes. When the two versions cannot talk to each other, Enter means yes.

- Panes keep their processes, ids, and scrollback, and popups stay open.
- The scrollback of all panes together may take 256 MiB, which is shared between them. A pane over its share loses its oldest lines, and a full-screen program over its share is blank until it redraws. `gmux-server.log` names the affected panes.
- If the scrollback cannot be written to a temporary file, each pane keeps at most its last 8 KB, and a pane that shows a full-screen program keeps no scrollback.
- After a handoff, gmux cannot see the exit status of programs that were already running on macOS, or on Linux before 6.15.
- A 0.1.5 server passes on only the last 8 KB of scrollback of each pane, and none for a pane that shows a full-screen program. Pane ids can change, so list them again after the upgrade. Close popups before you upgrade it, and have at most 64 panes open, or the handoff fails.

### Recovering a session

gmux saves the layout of each session in `session.json` in its data directory: `~/.config/gmux`, or `~/.config/gmux/sessions/<name>` for a named session. If `XDG_CONFIG_HOME` is set, it takes the place of `~/.config`. The `session-backups` directory next to it holds earlier copies:

- `last-good.json` is the newest layout that a later save replaced and that gmux could read.
- `<time>-session-before-panic.json` was saved when the server recovered from an internal error.
- Other files with `-session-` in the name could not be read or restored completely.
- Files with `-history-` in the name hold pane contents that could not be read. They are not layouts.

To go back to a layout, stop the server, copy the file over `session.json`, and start gmux again.

## Socket API

The local Unix socket lets scripts create tabs, split panes, send input, read pane output, wait for events, and control sessions without driving the terminal UI.

Useful command mappings:

```bash
gmux capture-pane   # read pane output
gmux send-keys      # send key names
gmux send-text      # send literal text
gmux split-pane     # create another pane
gmux pane popup     # create a floating pane
gmux new-tab        # create another tab
```

A request is one line of JSON, such as `{"id":"1","method":"tab.list","params":{}}`. Methods that rearrange a session or use paste buffers:

- `tab.focus_last`, `tab.move`, `tab.layout`, `tab.synchronize`
- `pane.focus_last`, `pane.zoom`, `pane.swap`, `pane.join`, `pane.break`
- `buffer.list`, `buffer.show`, `buffer.set`, `buffer.delete`, `buffer.paste`

The server answers `server_busy` while 256 connections are open.

## Development

Read [`AGENTS.md`](./AGENTS.md) before larger changes.

```bash
just test
just check
```

Set these variables when starting a server or client to diagnose it:

| variable | effect |
| -------- | ------ |
| `GMUX_LOG` | Log filter in [`tracing` syntax](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html), for example `gmux=debug`. The default is `gmux=info`. |
| `GMUX_RENDER_PROF=1` | Logs render counters and timings about once a second while rendering. |
| `GMUX_CLIENT_DEBUG_OVERLAY=1` | Draws frame and input latency over the client. |

## License

gmux is licensed under the GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`).

See [`NOTICE`](./NOTICE) for upstream provenance and third-party notice information.
