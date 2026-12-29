use super::*;
use crate::test_rng::{for_each_seed, TestRng};
use crossterm::event::KeyCode;

const FRAGMENTS: &[&[u8]] = &[
    b"\x1b",
    b"\x1b[",
    b"\x1bO",
    b"\x1b]",
    b"\x1bP",
    b"\x1b\\",
    b"\x07",
    b"[<",
    b"<",
    b"35;",
    b"58;30M",
    b"\x1b[<35;58;30M",
    b"\x1b[<0;1;1m",
    b"\x1b[<0;",
    b"\x1b[A",
    b"\x1bOP",
    b"\x1b\x1b[D",
    b"\x1b[1;5C",
    b"\x1b[97;5u",
    b"\x1b[49:33;2:1u",
    b"\x1b[27;2;13~",
    b"\x1b[15~",
    b"\x1b[I",
    b"\x1b[O",
    b"\x1bb",
    b"\x1b\x7f",
    b"\x1b]11;rgb:2828/2a2a/3636\x07",
    b"\x1b]10;#123456\x1b\\",
    b"\x1b]52;c;",
    b"\x1bPabc\x1b\\",
    b"\x1b[200~",
    b"\x1b[201~",
    b"\x1b[200~pasted \x1b[A text\n\x1b[201~",
    b"a",
    b"M",
    b"\r",
    b"\n",
    b"\0",
    b"\xc0",
    b"\xff",
    b"\xe4\xb8",
    b"\xf0\x9f\x99",
    "\u{e9}".as_bytes(),
    "\u{597d}".as_bytes(),
    "\u{1f642}".as_bytes(),
];

fn random_input(rng: &mut TestRng) -> Vec<u8> {
    let mut input = Vec::new();
    for _ in 0..1 + rng.below(12) {
        if rng.chance(15) {
            let len = 1 + rng.below(6);
            input.extend(rng.bytes(len));
        } else {
            input.extend_from_slice(rng.pick(FRAGMENTS));
        }
        if rng.chance(10) {
            input.truncate(rng.below(input.len() + 1));
        }
    }
    input
}

fn random_pieces<'a>(rng: &mut TestRng, mut input: &'a [u8]) -> Vec<&'a [u8]> {
    let mut pieces = Vec::new();
    while !input.is_empty() {
        let (piece, rest) = input.split_at(1 + rng.below(input.len().min(7)));
        pieces.push(piece);
        input = rest;
    }
    pieces
}

fn describe(events: &[RawInputEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|event| !matches!(event, RawInputEvent::Unsupported))
        .map(|event| format!("{event:?}"))
        .collect()
}

type NewFramer = fn() -> RawInputFramer;

fn framers() -> [(&'static str, NewFramer); 2] {
    [
        ("server", RawInputFramer::default),
        ("host", RawInputFramer::for_host_input),
    ]
}

#[test]
fn split_points_do_not_change_events() {
    for_each_seed(20_000, |seed, rng| {
        let input = random_input(rng);
        for (name, framer) in framers() {
            let mut whole = framer();
            let mut expected = whole.push(&input);
            expected.extend(whole.flush_timeout());

            let mut split = framer();
            let mut actual = Vec::new();
            let pieces = random_pieces(rng, &input);
            for piece in &pieces {
                actual.extend(split.push(piece));
            }
            actual.extend(split.flush_timeout());

            assert_eq!(
                describe(&actual),
                describe(&expected),
                "seed {seed}, {name} framer, pieces {pieces:?}"
            );
        }
    });
}

#[test]
fn server_sees_the_events_the_client_framed() {
    for_each_seed(20_000, |seed, rng| {
        let input = random_input(rng);
        let mut local = RawInputFramer::for_host_input();
        let mut client = RawInputByteFramer::for_host_input();
        let mut server = RawInputFramer::default();
        let mut expected = Vec::new();
        let mut actual = Vec::new();

        for piece in random_pieces(rng, &input) {
            expected.extend(local.push(piece));
            let mut chunks = client.push(piece);
            if rng.chance(20) {
                expected.extend(local.flush_timeout());
                chunks.extend(client.flush_timeout());
            }
            for chunk in chunks {
                actual.extend(server.push_client_chunk(&chunk));
            }
        }

        assert_eq!(
            describe(&actual),
            describe(&expected),
            "seed {seed}, input {input:?}"
        );
        assert!(
            server.byte_framer.buffer.is_empty(),
            "seed {seed}, input {input:?} left {:?} in the server framer",
            server.byte_framer.buffer
        );
    });
}

#[test]
fn framer_accepts_keys_after_arbitrary_input() {
    for_each_seed(20_000, |seed, rng| {
        let input = random_input(rng);
        for (name, framer) in framers() {
            let mut framer = framer();
            for piece in random_pieces(rng, &input) {
                framer.push(piece);
                if rng.chance(30) {
                    framer.flush_timeout();
                }
            }

            // Ends an open paste, OSC or DCS, which may legitimately span idle gaps.
            framer.push(b"\x1b[201~\x07\x1b\\");
            framer.flush_timeout();
            let events = framer.push(b"x");
            assert!(
                matches!(
                    events.last(),
                    Some(RawInputEvent::Key(key)) if key.code == KeyCode::Char('x')
                ),
                "seed {seed}, {name} framer lost a key after {input:?}: {events:?}"
            );
        }
    });
}
