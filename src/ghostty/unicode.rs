//! Display widths as the terminal measures them.

use super::ffi;

/// Width in cells of one codepoint, ignoring its neighbours.
pub fn codepoint_width(codepoint: char) -> u8 {
    // SAFETY: the function is pure and accepts any value.
    unsafe { ffi::ghostty_unicode_codepoint_width(u32::from(codepoint)) }
}

/// Width in cells of `text` when grapheme clustering (mode 2027) is on.
pub fn text_width(text: &str) -> usize {
    let codepoints: Vec<u32> = text.chars().map(u32::from).collect();
    let mut rest = codepoints.as_slice();
    let mut total = 0usize;
    while !rest.is_empty() {
        let mut width = 0u8;
        // SAFETY: rest is a live slice and width a valid out pointer.
        let consumed =
            unsafe { ffi::ghostty_unicode_grapheme_width(rest.as_ptr(), rest.len(), &mut width) };
        total += usize::from(width);
        rest = &rest[consumed.clamp(1, rest.len())..];
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_clusters_not_codepoints() {
        assert_eq!(codepoint_width('a'), 1);
        assert_eq!(codepoint_width('漢'), 2);
        assert_eq!(codepoint_width('\u{301}'), 0);
        assert_eq!(text_width(""), 0);
        assert_eq!(text_width("e\u{301}漢a"), 4);
        assert_eq!(text_width("👩\u{200d}👩\u{200d}👧"), 2);
        assert_eq!(text_width("❤\u{fe0f}"), 2);
    }
}
