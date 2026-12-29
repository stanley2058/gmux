//! Random and mutated VT output with resizes, driven through the full pane path.
//!
//! `just stress-vt` runs this longer with the safety checks of libghostty-vt compiled in,
//! so that a broken invariant aborts instead of corrupting memory.

use base64::Engine;

use super::*;
use crate::test_rng::{for_each_seed, TestRng};

const SEQUENCES: &[&str] = &[
    "\x1b[2J",
    "\x1b[3J",
    "\x1b[H",
    "\x1b[K",
    "\x1b[1K",
    "\x1b[{}J",
    "\x1b[{};{}H",
    "\x1b[{}A",
    "\x1b[{}B",
    "\x1b[{}C",
    "\x1b[{}D",
    "\x1b[{}G",
    "\x1b[{}d",
    "\x1b[{}L",
    "\x1b[{}M",
    "\x1b[{}P",
    "\x1b[{}@",
    "\x1b[{}X",
    "\x1b[{}S",
    "\x1b[{}T",
    "\x1b[{}b",
    "\x1b[{}I",
    "\x1b[{}Z",
    "\x1b[{};{}r",
    "\x1b[{};{}s",
    "\x1b[?69h",
    "\x1b[?69l",
    "\x1b[?6h",
    "\x1b[?6l",
    "\x1b[?7h",
    "\x1b[?7l",
    "\x1b[?1049h",
    "\x1b[?1049l",
    "\x1b[?47h",
    "\x1b[?47l",
    "\x1b[?2004h",
    "\x1b[?2026h",
    "\x1b[?2026l",
    "\x1b[?2027h",
    "\x1b[?2027l",
    "\x1b[?{}h",
    "\x1b[?{}l",
    "\x1b[{}h",
    "\x1b[{}l",
    "\x1b[?1003;1006h",
    "\x1b[3g",
    "\x1bH",
    "\x1bM",
    "\x1bD",
    "\x1bE",
    "\x1b7",
    "\x1b8",
    "\x1b#8",
    "\x1bc",
    "\x1b[!p",
    "\x1b(0",
    "\x1b(B",
    "\x0e",
    "\x0f",
    "\x1b[{}m",
    "\x1b[0m",
    "\x1b[1;3;4:3;58:2::{}:{}:9m",
    "\x1b[38;5;{}m",
    "\x1b[48;2;{};{};3m",
    "\x1b[1\"q",
    "\x1b[2\"q",
    "\x1b[?1J",
    "\x1b[?2K",
    "\x1b[{} q",
    "\x1b[c",
    "\x1b[>c",
    "\x1b[5n",
    "\x1b[6n",
    "\x1b[18t",
    "\x1b[?u",
    "\x1b[>{}u",
    "\x1b[<{}u",
    "\x1b[={};{}u",
    "\x1b[?{}$p",
    "\x1bP+q524742;{}\x1b\\",
    "\x1bP$qm\x1b\\",
    "\x1b]0;title {}\x07",
    "\x1b]4;{};rgb:12/34/56\x1b\\",
    "\x1b]8;;http://example.test/{}\x1b\\link\x1b]8;;\x1b\\",
    "\x1b]8;id=a;http://example.test/\x07",
    "\x1b]10;?\x07",
    "\x1b]11;#{}\x07",
    "\x1b]110\x07",
    "\x1b]52;c;aGVsbG8=\x07",
    "\x1b]133;A\x07",
    "\x1b]133;C\x07",
    "\r\n",
    "\n",
    "\r",
    "\t",
    "\x08",
    "plain text that is long enough to wrap in a narrow pane ",
    "\u{597d}\u{4f60}",
    "e\u{301}\u{302}\u{303}",
    "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{fe0f}",
    "\u{1f1f9}\u{1f1fc}",
    "\u{200b}\u{200d}",
    "\u{10eeee}\u{305}\u{305}",
];

/// Parameters that sit on common boundaries, including overflow of every integer width.
const PARAMETERS: &[u64] = &[
    0,
    1,
    2,
    3,
    5,
    8,
    23,
    24,
    25,
    79,
    80,
    81,
    255,
    256,
    1000,
    32_767,
    65_535,
    65_536,
    4_294_967_296,
];

fn random_sequence(rng: &mut TestRng) -> Vec<u8> {
    let mut parts = rng.pick(SEQUENCES).split("{}");
    let mut sequence = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let parameter = if rng.chance(70) {
            rng.below(30) as u64
        } else {
            rng.pick(PARAMETERS)
        };
        sequence.push_str(&parameter.to_string());
        sequence.push_str(part);
    }
    sequence.into_bytes()
}

fn tiny_png(rng: &mut TestRng) -> Vec<u8> {
    let (width, height) = (1 + rng.below(4) as u32, 1 + rng.below(4) as u32);
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&rng.bytes((width * height * 4) as usize))
        .unwrap();
    bytes
}

fn random_kitty_graphics(rng: &mut TestRng) -> Vec<u8> {
    let id = rng.below(5);
    let placement = rng.below(3);
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    match rng.below(6) {
        0 => {
            let mut data = tiny_png(rng);
            if rng.chance(50) {
                mutate(rng, &mut data);
            }
            format!(
                "\x1b_Ga=T,f=100,i={id},p={placement};{}\x1b\\",
                encode(&data)
            )
        }
        1 => {
            let (width, height) = (rng.below(5), rng.below(5));
            let len = width * height * 4 + usize::from(rng.chance(20));
            format!(
                "\x1b_Ga=T,f=32,s={width},v={height},i={id},p={placement},z={},c={},r={};{}\x1b\\",
                rng.below(3) as i32 - 1,
                rng.below(200),
                rng.below(200),
                encode(&rng.bytes(len))
            )
        }
        2 => format!("\x1b_Ga=p,i={id},p={placement},U=1,c=4,r=2\x1b\\"),
        3 => format!(
            "\x1b_Ga=d,d={}\x1b\\",
            rng.pick(&["a", "A", "i", "I", "c", "z"])
        ),
        4 => format!(
            "\x1b_Ga=t,f=24,s=2,v=2,i={id},m=1;{}\x1b\\",
            encode(&rng.bytes(6))
        ),
        _ => format!("\x1b_Gm=0;{}\x1b\\", encode(&rng.bytes(6))),
    }
    .into_bytes()
}

fn mutate(rng: &mut TestRng, bytes: &mut Vec<u8>) {
    for _ in 0..1 + rng.below(3) {
        let at = rng.below(bytes.len() + 1);
        match rng.below(4) {
            0 => bytes.truncate(at),
            1 => bytes.insert(at, rng.next_u64() as u8),
            2 => {
                let tail = bytes[at..].to_vec();
                bytes.extend(tail);
            }
            _ => {
                if let Some(byte) = bytes.get_mut(at) {
                    *byte = rng.next_u64() as u8;
                }
            }
        }
    }
}

fn random_output(rng: &mut TestRng) -> Vec<u8> {
    let mut output = Vec::new();
    for _ in 0..1 + rng.below(20) {
        let mut sequence = match rng.below(100) {
            0..=4 => {
                let len = 1 + rng.below(40);
                rng.bytes(len)
            }
            5..=14 => random_kitty_graphics(rng),
            _ => random_sequence(rng),
        };
        if rng.chance(15) {
            mutate(rng, &mut sequence);
        }
        let repeats = if rng.chance(5) { 1 + rng.below(80) } else { 1 };
        for _ in 0..repeats {
            output.extend_from_slice(&sequence);
        }
    }
    output
}

fn random_size(rng: &mut TestRng) -> (u16, u16) {
    if rng.chance(20) {
        (1 + rng.below(3) as u16, 1 + rng.below(3) as u16)
    } else {
        (1 + rng.below(140) as u16, 1 + rng.below(60) as u16)
    }
}

/// Reads the pane the way rendering, the socket API, handoff and copy mode do.
fn read_pane(rng: &mut TestRng, pane: &GhosttyPaneTerminal, cols: u16, rows: u16) {
    let area = Rect::new(0, 0, cols, rows);
    match rng.below(8) {
        0 => drop(pane.visible_ansi()),
        1 => drop(pane.recent_text(200)),
        2 => drop(pane.recent_unwrapped_ansi(200)),
        3 => drop(pane.handoff_alternate_screen_ansi()),
        4 => {
            drop(pane.visible_hyperlinks(area));
            drop(pane.visible_decorations(area));
        }
        5 => drop(pane.kitty_image_placements_with_data_filter(|_| true)),
        6 => drop(pane.collect_dirty_patch(cols, rows)),
        _ => {
            let backend = ratatui::backend::TestBackend::new(cols, rows);
            ratatui::Terminal::new(backend)
                .unwrap()
                .draw(|frame| pane.render(frame, area, true))
                .unwrap();
        }
    }
}

#[test]
fn random_output_and_resizes_keep_the_pane_usable() {
    for_each_seed(60, |seed, rng| {
        let (mut cols, mut rows) = random_size(rng);
        let scrollback = rng.pick(&[0, 10_000, 1_000_000]);
        let mut terminal = crate::ghostty::Terminal::new(cols, rows, scrollback).unwrap();
        terminal.enable_kitty_graphics().unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        for _ in 0..30 {
            let output = random_output(rng);
            let mut rest = output.as_slice();
            while !rest.is_empty() {
                let max = if rng.chance(50) { rest.len() } else { 16 };
                let (chunk, tail) = rest.split_at(1 + rng.below(rest.len().min(max)));
                pane.process_pty_bytes(pane_id, 0, chunk, &tx);
                rest = tail;
            }
            if rng.chance(40) {
                (cols, rows) = random_size(rng);
                pane.resize(rows, cols, rng.below(20) as u32, rng.below(40) as u32);
            }
            read_pane(rng, &pane, cols, rows);
        }

        // Ends any open string, resets the terminal, and expects normal operation.
        pane.resize(24, 80, 8, 16);
        pane.process_pty_bytes(pane_id, 0, b"\x18\x1b\\\x1bcstill alive", &tx);
        let text = pane.visible_text();
        assert!(text.contains("still alive"), "seed {seed}: {text:?}");
    });
}

#[test]
fn control_characters_in_cells_never_reach_the_host() {
    let terminal = crate::ghostty::Terminal::new(80, 4, 0).unwrap();
    let (tx, _rx) = mpsc::channel(4);
    let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
    let area = Rect::new(0, 0, 80, 4);

    for control in (0..0x20u8).map(char::from).chain('\u{7f}'..='\u{9f}') {
        pane.process_pty_bytes(PaneId::from_raw(1), 0, b"\x1bc", &tx);
        // Two of them, because an escape would otherwise swallow the letter.
        let output = format!("a{control}{control}b");
        pane.process_pty_bytes(PaneId::from_raw(1), 0, output.as_bytes(), &tx);

        let backend = ratatui::backend::TestBackend::new(area.width, area.height);
        let mut host = ratatui::Terminal::new(backend).unwrap();
        host.draw(|frame| pane.render(frame, area, true)).unwrap();
        let rendered: String = host
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            !rendered.contains(char::is_control),
            "{control:?}: {rendered:?}"
        );

        let text = pane.visible_text();
        assert!(
            !text.contains(|c: char| c.is_control() && c != '\n'),
            "{control:?}: {text:?}"
        );
    }
}
