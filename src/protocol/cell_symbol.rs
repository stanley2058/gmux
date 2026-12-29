//! Inline storage for the grapheme shown in one cell.

use std::fmt;
use std::ops::Deref;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const INLINE_BYTES: usize = 14;

/// A cell's grapheme cluster. Almost every grapheme fits inline, so building,
/// cloning, and comparing frames does not touch the allocator per cell.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CellSymbol(Repr);

#[derive(Clone, PartialEq, Eq, Hash)]
enum Repr {
    // Unused bytes stay zero so the derived equality compares only text.
    Inline { len: u8, bytes: [u8; INLINE_BYTES] },
    // Double boxing keeps the type at 16 bytes.
    Heap(Box<Box<str>>),
}

impl CellSymbol {
    pub const SPACE: Self = {
        let mut bytes = [0; INLINE_BYTES];
        bytes[0] = b' ';
        Self(Repr::Inline { len: 1, bytes })
    };

    pub fn new(text: &str) -> Self {
        if text.len() <= INLINE_BYTES {
            let mut bytes = [0; INLINE_BYTES];
            bytes[..text.len()].copy_from_slice(text.as_bytes());
            Self(Repr::Inline {
                len: text.len() as u8,
                bytes,
            })
        } else {
            Self(Repr::Heap(Box::new(text.into())))
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Repr::Heap(text) => text.as_bytes(),
        }
    }

    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Inline { .. } => std::str::from_utf8(self.as_bytes()).unwrap_or_default(),
            Repr::Heap(text) => text,
        }
    }
}

impl Default for CellSymbol {
    fn default() -> Self {
        Self::new("")
    }
}

impl Deref for CellSymbol {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for CellSymbol {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for CellSymbol {
    fn from(text: String) -> Self {
        Self::new(&text)
    }
}

impl PartialEq<str> for CellSymbol {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for CellSymbol {
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl fmt::Debug for CellSymbol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl Serialize for CellSymbol {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CellSymbol {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = CellSymbol;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a cell grapheme")
            }

            fn visit_str<E>(self, text: &str) -> Result<CellSymbol, E> {
                Ok(CellSymbol::new(text))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_roundtrip_inline_and_on_the_heap() {
        assert_eq!(std::mem::size_of::<CellSymbol>(), 16);
        for text in [
            "",
            " ",
            "a",
            "漢",
            "12345678901234",
            "123456789012345",
            "👨‍👩‍👧‍👦",
        ] {
            let symbol = CellSymbol::new(text);
            assert_eq!(symbol.as_str(), text);
            assert_eq!(symbol, CellSymbol::from(text.to_owned()));
            let encoded =
                bincode::serde::encode_to_vec(&symbol, bincode::config::standard()).unwrap();
            assert_eq!(
                encoded,
                bincode::serde::encode_to_vec(text, bincode::config::standard()).unwrap()
            );
            let (decoded, _): (CellSymbol, _) =
                bincode::serde::decode_from_slice(&encoded, bincode::config::standard()).unwrap();
            assert_eq!(decoded, symbol);
        }
        assert_eq!(CellSymbol::SPACE, CellSymbol::new(" "));
        assert_ne!(CellSymbol::new("a"), CellSymbol::new("b"));
    }
}
