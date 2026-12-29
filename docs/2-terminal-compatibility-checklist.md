# Terminal Compatibility Checklist

Gmux keeps terminal extension support as a core product requirement. Use
this checklist before larger local updates and after changes to rendering, raw input,
remote attach, pane runtime, or client/server protocol code.

The checked feature matrix lives at:

```text
tests/fixtures/terminal_feature_matrix.tsv
```

`tests/terminal_feature_matrix.rs` verifies that every required feature stays
listed with an automated check and local/remote manual validation notes.

## Required Features

| Feature | Requirement | Terminal Notes |
| --- | --- | --- |
| OSC 52 clipboard | Child pane copy requests for the clipboard or the primary selection reach the host clipboard. Requests to read the clipboard are refused. | Needs host terminal OSC 52 clipboard support or a platform clipboard helper. |
| OSC 8 hyperlinks | Hyperlinks survive pane rendering and ANSI client output. Pieces with the same URI share an `id=`, so a wrapped link highlights as one. | Clickability depends on Ghostty, Kitty, WezTerm, iTerm2, or another OSC 8 aware terminal. |
| Kitty keyboard | Keys reach a pane in the protocol it asked for: legacy bytes, `modifyOtherKeys`, or the Kitty flags. Key releases reach only panes that ask for them and never run a gmux keybinding. | Releases, and characters reported as keys, need a host terminal with the Kitty keyboard protocol. |
| Kitty graphics | Image upload/place/delete state renders or degrades cleanly. | Requires a host terminal with Kitty graphics support and `experimental.kitty_graphics` enabled. |
| Bracketed paste | Multi-line paste reaches pane apps atomically. Apps without bracketed paste get CR line endings. | Required for shells, editors, and remote sessions. |
| Mouse mode | SGR mouse events reach mouse-reporting pane apps while gmux controls still work. | Check click, drag, wheel, right-click passthrough, and split resizing. |
| Focus events | Focus in/out tracking reaches child apps that request it. | Depends on host terminal focus event support. |
| Cursor shape | Cursor visibility and shape survive attach and render paths. The host keeps its own shape until a program picks one. | Host terminal must expose cursor shape changes. |
| Synchronized output | Rapid pane output does not visibly tear or leave stale cells. | Check both semantic frames and ANSI blit output. |
| Wide graphemes | Emoji, flags, combining marks, Devanagari, and CJK text render without disappearing or corrupting adjacent cells. | Terminals disagree about some widths, so the client addresses the cursor again after those cells. |
| Notifications | OSC 9, OSC 99 and OSC 777 raise the notification chosen in the settings, with control characters removed and a rate limit per pane. | The pane being looked at stays silent when the host reports focus. |
| Bell | BEL marks a tab in the background and rings the host terminal. | `[ui.bell]` turns either off. |
| Progress | OSC 9;4 progress of the focused pane shows in the host terminal and is cleared when focus moves or the pane closes. | Ghostty, WezTerm, Windows Terminal, and ConEmu show it. |
| Host colors | OSC 4, 10, 11 and 12 queries are answered with the host's colors. A theme change reaches panes with mode 2031, and `CSI ?996n` is answered. | Following a change needs mode 2031 in the host terminal. |
| Cursor color | OSC 12 of the focused pane applies to the host cursor and is reset afterwards. | Host terminal must support OSC 12 and OSC 112. |
| Color depth | A client in a terminal known to lack 24-bit color gets 256 or 16 colors. Other clients of the same server keep 24-bit color. | `COLORTERM=truecolor` overrides a wrong guess. |
| Terminal identity | Panes get `xterm-ghostty`, or `xterm-256color` when that terminfo entry is missing, and do not inherit variables that identify the host terminal. | An explicit `[terminal] term` setting is kept. |
| Shell integration | OSC 7 gives new panes their directory when the process has none to offer. OSC 133 prompts can be visited with `[` and `]` in copy mode. | Needs shell integration. |

## Smoke Commands

Run the matrix guard:

```bash
cargo test --locked terminal_feature_matrix
```

Run the broader automated suite when you need a full regression pass:

```bash
cargo test --locked
```

For targeted checks, run the relevant filter from the matrix one at a time:

```bash
cargo test --locked clipboard
cargo test --locked keyboard_protocol
cargo test --locked mouse
```

For remote validation, repeat manual checks through:

```bash
gmux --remote <host>
```

Also verify resize, detach/reattach, and clipboard behavior over SSH because the
remote path exercises client-owned desktop features differently from a direct
remote shell running `gmux`.
