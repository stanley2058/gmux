use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Cursor;

use serde::{Deserialize, Serialize};

use super::*;
use crate::test_rng::{for_each_seed, TestRng};

thread_local! {
    static LARGEST_ALLOCATION: Cell<usize> = const { Cell::new(0) };
}

/// Records the largest single allocation of the current thread, so a test can prove that
/// a corrupt length prefix never reaches the allocator.
struct TrackingAllocator;

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

fn record(size: usize) {
    let _ = LARGEST_ALLOCATION.try_with(|largest| largest.set(largest.get().max(size)));
}

// SAFETY: every call is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn largest_allocation_during(run: impl FnOnce()) -> usize {
    LARGEST_ALLOCATION.with(|largest| largest.set(0));
    run();
    LARGEST_ALLOCATION.with(Cell::get)
}

fn random_text(rng: &mut TestRng, max: usize) -> String {
    let len = rng.below(max + 1);
    String::from_utf8_lossy(&rng.bytes(len)).into_owned()
}

fn random_bytes(rng: &mut TestRng, max: usize) -> Vec<u8> {
    let len = rng.below(max + 1);
    rng.bytes(len)
}

fn random_client_message(rng: &mut TestRng) -> ClientMessage {
    match rng.below(7) {
        0 => ClientMessage::Hello {
            version: rng.next_u64() as u32,
            cols: rng.next_u64() as u16,
            rows: rng.next_u64() as u16,
            cell_width_px: rng.next_u64() as u32,
            cell_height_px: rng.next_u64() as u32,
            requested_encoding: RenderEncoding::TerminalAnsi,
            keybindings: ClientKeybindings::Local {
                keys_toml: random_text(rng, 40),
            },
            launch_mode: match rng.below(3) {
                0 => ClientLaunchMode::App,
                1 => ClientLaunchMode::TerminalAttach,
                _ => ClientLaunchMode::AppWith(AttachOptions {
                    read_only: rng.below(2) == 0,
                    detach_others: rng.below(2) == 0,
                }),
            },
        },
        1 => ClientMessage::Input {
            data: random_bytes(rng, 300),
        },
        2 => ClientMessage::ClipboardImage {
            extension: "png".to_owned(),
            data: random_bytes(rng, 300),
        },
        3 => ClientMessage::Resize {
            cols: rng.next_u64() as u16,
            rows: rng.next_u64() as u16,
            cell_width_px: 8,
            cell_height_px: 16,
        },
        4 => ClientMessage::Detach,
        5 => ClientMessage::AttachTerminal {
            terminal_id: random_text(rng, 20),
            takeover: rng.chance(50),
        },
        _ => ClientMessage::AttachScroll {
            source: AttachScrollSource::PageKey {
                input: random_bytes(rng, 8),
            },
            direction: AttachScrollDirection::Down,
            lines: 3,
            column: Some(rng.next_u64() as u16),
            row: None,
            modifiers: 4,
        },
    }
}

fn random_server_message(rng: &mut TestRng) -> ServerMessage {
    match rng.below(5) {
        0 => ServerMessage::Welcome {
            version: rng.next_u64() as u32,
            encoding: RenderEncoding::SemanticFrame,
            error: Some(random_text(rng, 40)),
        },
        1 => {
            let (width, height) = (1 + rng.below(8) as u16, 1 + rng.below(4) as u16);
            ServerMessage::Frame(FrameData {
                cells: (0..width * height)
                    .map(|_| CellData {
                        symbol: random_text(rng, 4),
                        fg: rng.next_u64() as u32,
                        bg: rng.next_u64() as u32,
                        modifier: rng.next_u64() as u16,
                        underline_color: 0,
                        underline_style: UNDERLINE_CURLY,
                        overline: rng.chance(50),
                        skip: rng.chance(50),
                        hyperlink: rng.chance(50).then_some(0),
                    })
                    .collect(),
                width,
                height,
                cursor: None,
                hyperlinks: vec![random_text(rng, 30)],
                graphics: random_bytes(rng, 60),
                debug_timing: None,
            })
        }
        2 => ServerMessage::Terminal(TerminalFrame {
            seq: rng.next_u64(),
            width: 80,
            height: 24,
            full: rng.chance(50),
            bytes: random_bytes(rng, 300),
            debug_timing: None,
        }),
        3 => ServerMessage::Notify {
            kind: NotifyKind::SystemToast,
            message: random_text(rng, 60),
        },
        _ => ServerMessage::SwitchSession {
            name: random_text(rng, 20),
        },
    }
}

fn corrupt(rng: &mut TestRng, bytes: &mut Vec<u8>) {
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(bytes.len() + 1);
        match rng.below(4) {
            0 => bytes.truncate(at),
            // Bincode length markers, followed by a huge value.
            1 => {
                bytes.splice(
                    at..at,
                    [253, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
                );
            }
            2 => bytes.insert(at, rng.next_u64() as u8),
            _ => {
                if let Some(byte) = bytes.get_mut(at) {
                    *byte = rng.next_u64() as u8;
                }
            }
        }
    }
}

fn frame(payload: &[u8]) -> Vec<u8> {
    [&(payload.len() as u32).to_le_bytes(), payload].concat()
}

/// Decoded values may be larger than their encoding because a cell is a few bytes on the
/// wire and tens of bytes in memory.
const MAX_DECODE_ALLOCATION: usize = 1024 * 1024;

fn assert_decode_is_bounded<M>(seed: u64, stream: &[u8])
where
    M: for<'de> Deserialize<'de>,
{
    let largest = largest_allocation_during(|| {
        let _ = read_message::<_, M>(&mut Cursor::new(stream), MAX_FRAME_SIZE);
    });
    assert!(
        largest <= MAX_DECODE_ALLOCATION,
        "seed {seed}: decoding {} bytes allocated {largest} bytes: {stream:?}",
        stream.len()
    );
}

fn assert_round_trips<M>(seed: u64, message: &M) -> Vec<u8>
where
    M: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
{
    let mut stream = Vec::new();
    write_message(&mut stream, message).expect("encode message");
    let decoded: M =
        read_message(&mut Cursor::new(&stream), MAX_FRAME_SIZE).expect("decode message");
    assert_eq!(&decoded, message, "seed {seed}");
    stream
}

#[test]
fn corrupt_messages_are_rejected_without_large_allocations() {
    for_each_seed(20_000, |seed, rng| {
        let client = assert_round_trips(seed, &random_client_message(rng));
        let server = assert_round_trips(seed, &random_server_message(rng));

        for stream in [client, server] {
            let mut payload = stream[4..].to_vec();
            corrupt(rng, &mut payload);
            assert_decode_is_bounded::<ClientMessage>(seed, &frame(&payload));
            assert_decode_is_bounded::<ServerMessage>(seed, &frame(&payload));
        }
    });
}

#[test]
fn random_bytes_are_rejected_without_large_allocations() {
    for_each_seed(20_000, |seed, rng| {
        let mut payload = random_bytes(rng, 64);
        if let Some(variant) = payload.first_mut() {
            *variant %= 12;
        }
        assert_decode_is_bounded::<ClientMessage>(seed, &frame(&payload));
        assert_decode_is_bounded::<ServerMessage>(seed, &frame(&payload));
    });
}

#[test]
fn allocation_limit_accepts_the_largest_messages() {
    // Empty strings claim the most limit per encoded byte.
    for links in [0xffff, MAX_FRAME_SIZE - 64] {
        assert_round_trips(
            0,
            &ServerMessage::Frame(FrameData {
                cells: Vec::new(),
                width: 0,
                height: 0,
                cursor: None,
                hyperlinks: vec![String::new(); links],
                graphics: Vec::new(),
                debug_timing: None,
            }),
        );
    }
    assert_round_trips(
        0,
        &ClientMessage::Input {
            data: vec![0xff; MAX_FRAME_SIZE - 64],
        },
    );
}

#[test]
fn every_truncation_of_a_stream_is_an_error() {
    for_each_seed(200, |seed, rng| {
        let stream = assert_round_trips(seed, &random_client_message(rng));
        for len in 0..stream.len() {
            assert!(
                read_message::<_, ClientMessage>(&mut Cursor::new(&stream[..len]), MAX_FRAME_SIZE)
                    .is_err(),
                "seed {seed}: accepted {len} of {} bytes",
                stream.len()
            );
        }
    });
}
