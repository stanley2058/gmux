//! Kitty desktop notifications (OSC 99), which libghostty-vt ignores.
//!
//! Only the title and body are used. See
//! <https://sw.kovidgoyal.net/kitty/desktop-notifications/>.

use base64::Engine;

const MAX_TEXT_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum KittyNotification {
    Show {
        title: String,
        body: String,
    },
    /// The program asked what is supported.
    Reply(Vec<u8>),
}

/// Collects a notification a program sends in pieces.
#[derive(Debug, Default)]
pub(super) struct KittyNotificationParser {
    id: Vec<u8>,
    title: Vec<u8>,
    body: Vec<u8>,
}

impl KittyNotificationParser {
    /// Handles the body of an OSC, which may be of another kind.
    pub(super) fn osc(&mut self, osc: &[u8]) -> Option<KittyNotification> {
        let rest = osc.strip_prefix(b"99;")?;
        let split = rest.iter().position(|byte| *byte == b';')?;
        let (metadata, payload) = (&rest[..split], &rest[split + 1..]);

        let (mut id, mut kind): (&[u8], &[u8]) = (b"", b"title");
        let (mut done, mut encoded) = (true, false);
        for pair in metadata.split(|byte| *byte == b':') {
            match pair.split_first_chunk::<2>() {
                Some((b"i=", value)) => id = value,
                Some((b"p=", value)) => kind = value,
                Some((b"d=", value)) => done = value != b"0",
                Some((b"e=", value)) => encoded = value == b"1",
                _ => {}
            }
        }
        let valid_id = id.len() <= MAX_ID_BYTES
            && id
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_+.".contains(byte));
        if !valid_id {
            return None;
        }

        if kind == b"?" {
            let mut reply = b"\x1b]99;".to_vec();
            if !id.is_empty() {
                reply.extend_from_slice(b"i=");
                reply.extend_from_slice(id);
                reply.push(b':');
            }
            reply.extend_from_slice(b"p=?;p=title,body\x1b\\");
            return Some(KittyNotification::Reply(reply));
        }

        if id != self.id {
            *self = Self::default();
            self.id = id.to_vec();
        }
        let text = match kind {
            b"title" => &mut self.title,
            b"body" => &mut self.body,
            // Anything else only changes how it looks or closes it.
            b"icon" | b"buttons" => return self.finish(done),
            _ => return None,
        };
        let decoded;
        let payload = if encoded {
            decoded = base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(without_padding(payload))
                .ok()?;
            &decoded
        } else {
            payload
        };
        let room = MAX_TEXT_BYTES.saturating_sub(text.len());
        text.extend_from_slice(&payload[..payload.len().min(room)]);
        self.finish(done)
    }

    fn finish(&mut self, done: bool) -> Option<KittyNotification> {
        if !done {
            return None;
        }
        let Self { title, body, .. } = std::mem::take(self);
        (!title.is_empty() || !body.is_empty()).then(|| KittyNotification::Show {
            title: String::from_utf8_lossy(&title).into_owned(),
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

fn without_padding(encoded: &[u8]) -> &[u8] {
    let kept = encoded.iter().rposition(|byte| *byte != b'=');
    &encoded[..kept.map_or(0, |last| last + 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(title: &str, body: &str) -> Option<KittyNotification> {
        Some(KittyNotification::Show {
            title: title.into(),
            body: body.into(),
        })
    }

    #[test]
    fn notifications_in_one_or_more_pieces_are_shown_once() {
        let mut parser = KittyNotificationParser::default();
        assert_eq!(parser.osc(b"99;;done"), show("done", ""));
        assert_eq!(parser.osc(b"99;i=1:d=0;Build "), None);
        assert_eq!(parser.osc(b"99;i=1:d=0;finished"), None);
        assert_eq!(
            parser.osc(b"99;i=1:d=1:p=body;in 3s; no warnings"),
            show("Build finished", "in 3s; no warnings")
        );
        // An abandoned notification does not leak into the next one.
        assert_eq!(parser.osc(b"99;i=2:d=0;left over"), None);
        assert_eq!(parser.osc(b"99;i=3;new"), show("new", ""));
    }

    #[test]
    fn payloads_may_be_base64_with_or_without_padding() {
        let mut parser = KittyNotificationParser::default();
        assert_eq!(parser.osc(b"99;e=1;aGVsbG8="), show("hello", ""));
        assert_eq!(parser.osc(b"99;e=1;aGVsbG8"), show("hello", ""));
        assert_eq!(parser.osc(b"99;e=1;***"), None);
    }

    #[test]
    fn support_queries_are_answered() {
        let mut parser = KittyNotificationParser::default();
        assert_eq!(
            parser.osc(b"99;i=abc:p=?;"),
            Some(KittyNotification::Reply(
                b"\x1b]99;i=abc:p=?;p=title,body\x1b\\".to_vec()
            ))
        );
        assert_eq!(parser.osc(b"99;i=a\x1bb:p=?;"), None);
    }

    #[test]
    fn other_sequences_and_requests_show_nothing() {
        let mut parser = KittyNotificationParser::default();
        for osc in [
            "9;hello",
            "99",
            "99;i=1",
            "99;i=1:p=close;",
            "99;;",
            "0;99;;x",
        ] {
            assert_eq!(parser.osc(osc.as_bytes()), None, "{osc}");
        }
        let long = [b"99;i=1:d=0;".as_slice(), &[b'x'; 1000]].concat();
        for _ in 0..100 {
            assert_eq!(parser.osc(&long), None);
        }
        assert_eq!(parser.title.len(), MAX_TEXT_BYTES);
    }
}
