//! Recently copied text, as in tmux's paste buffers. It stays in memory: it
//! may hold secrets, so it is not part of any snapshot.

use std::collections::VecDeque;

const MAX_BUFFERS: usize = 50;
pub(crate) const MAX_BUFFER_BYTES: usize = 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 8 * MAX_BUFFER_BYTES;
const PREVIEW_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PasteBuffer {
    pub(crate) name: String,
    pub(crate) text: String,
}

impl PasteBuffer {
    /// The start of the text on one line.
    pub(crate) fn preview(&self) -> String {
        let mut preview = String::new();
        for word in self
            .text
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
        {
            if !preview.is_empty() {
                preview.push(' ');
            }
            preview.extend(word.chars().take(PREVIEW_CHARS));
            if preview.len() >= PREVIEW_CHARS {
                return preview.chars().take(PREVIEW_CHARS).collect();
            }
        }
        preview
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PasteBufferError {
    Empty,
    TooLarge,
    InvalidName,
}

impl std::fmt::Display for PasteBufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("the text is empty"),
            Self::TooLarge => write!(f, "the text is larger than {MAX_BUFFER_BYTES} bytes"),
            Self::InvalidName => f.write_str("the buffer name is empty or has control characters"),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct PasteBuffers {
    /// Newest first.
    buffers: VecDeque<PasteBuffer>,
    next_number: u64,
}

impl PasteBuffers {
    /// Remember text that was copied. Copying the same text twice in a row
    /// keeps one buffer.
    pub(crate) fn record_copy(&mut self, content: &[u8]) {
        let text = String::from_utf8_lossy(content);
        if self
            .buffers
            .front()
            .is_some_and(|newest| newest.text == text)
        {
            return;
        }
        if let Err(err) = self.set(None, text.into_owned()) {
            tracing::debug!(%err, "copied text was not kept as a paste buffer");
        }
    }

    /// Store text under a name, or under a new one. The buffer becomes the
    /// newest, and the oldest ones make room for it.
    pub(crate) fn set(
        &mut self,
        name: Option<String>,
        text: String,
    ) -> Result<&PasteBuffer, PasteBufferError> {
        if text.is_empty() {
            return Err(PasteBufferError::Empty);
        }
        if text.len() > MAX_BUFFER_BYTES {
            return Err(PasteBufferError::TooLarge);
        }
        let name = match name {
            Some(name) if name.is_empty() || name.contains(char::is_control) => {
                return Err(PasteBufferError::InvalidName)
            }
            Some(name) => {
                self.remove(&name);
                name
            }
            None => self.unused_name(),
        };
        self.buffers.push_front(PasteBuffer { name, text });
        while self.buffers.len() > MAX_BUFFERS
            || self
                .buffers
                .iter()
                .map(|buffer| buffer.text.len())
                .sum::<usize>()
                > MAX_TOTAL_BYTES
        {
            self.buffers.pop_back();
        }
        Ok(&self.buffers[0])
    }

    fn unused_name(&mut self) -> String {
        loop {
            let name = format!("buffer{}", self.next_number);
            self.next_number += 1;
            if self.get(Some(&name)).is_none() {
                return name;
            }
        }
    }

    /// The named buffer, or the newest.
    pub(crate) fn get(&self, name: Option<&str>) -> Option<&PasteBuffer> {
        match name {
            Some(name) => self.buffers.iter().find(|buffer| buffer.name == name),
            None => self.buffers.front(),
        }
    }

    pub(crate) fn remove(&mut self, name: &str) -> bool {
        let count = self.buffers.len();
        self.buffers.retain(|buffer| buffer.name != name);
        self.buffers.len() < count
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &PasteBuffer> {
        self.buffers.iter()
    }

    pub(crate) fn len(&self) -> usize {
        self.buffers.len()
    }

    pub(crate) fn nth(&self, index: usize) -> Option<&PasteBuffer> {
        self.buffers.get(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(buffers: &PasteBuffers) -> Vec<&str> {
        buffers.iter().map(|buffer| buffer.name.as_str()).collect()
    }

    #[test]
    fn copies_are_named_and_the_newest_comes_first() {
        let mut buffers = PasteBuffers::default();
        for text in ["one", "one", "two", ""] {
            buffers.record_copy(text.as_bytes());
        }
        assert_eq!(names(&buffers), ["buffer1", "buffer0"]);
        assert_eq!(buffers.get(None).unwrap().text, "two");
        assert_eq!(buffers.get(Some("buffer0")).unwrap().text, "one");
    }

    #[test]
    fn setting_a_name_again_replaces_its_text() {
        let mut buffers = PasteBuffers::default();
        buffers.set(Some("buffer0".into()), "a".into()).unwrap();
        buffers.record_copy(b"b");
        buffers.set(Some("buffer0".into()), "c".into()).unwrap();
        assert_eq!(names(&buffers), ["buffer0", "buffer1"]);
        assert_eq!(buffers.get(None).unwrap().text, "c");
        assert!(buffers.remove("buffer0"));
        assert!(!buffers.remove("buffer0"));
        assert_eq!(
            buffers.set(Some("a\nb".into()), "x".into()),
            Err(PasteBufferError::InvalidName)
        );
    }

    #[test]
    fn count_and_bytes_are_bounded() {
        let mut buffers = PasteBuffers::default();
        for index in 0..MAX_BUFFERS + 5 {
            buffers.record_copy(index.to_string().as_bytes());
        }
        assert_eq!(buffers.len(), MAX_BUFFERS);
        assert!(buffers.get(Some("buffer4")).is_none());

        for fill in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
            let text = fill.repeat(MAX_BUFFER_BYTES);
            buffers.record_copy(text.as_bytes());
        }
        assert_eq!(buffers.len(), MAX_TOTAL_BYTES / MAX_BUFFER_BYTES);
        assert_eq!(
            buffers.set(None, "x".repeat(MAX_BUFFER_BYTES + 1)),
            Err(PasteBufferError::TooLarge)
        );
    }

    #[test]
    fn preview_is_one_bounded_line() {
        let preview = |text: &str| {
            PasteBuffer {
                name: String::new(),
                text: text.into(),
            }
            .preview()
        };
        assert_eq!(preview("\n  a\tb\r\n\x1b[31mc "), "a b [31mc");
        assert_eq!(preview(&"é".repeat(1000)).chars().count(), PREVIEW_CHARS);
    }
}
