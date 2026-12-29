//! Pasted text on its way to a program.

const START: &str = "\x1b[200~";
const END: &str = "\x1b[201~";

/// Marks `text` as pasted. Escape characters are removed, because text that
/// contains the end marker could otherwise go on as typed commands.
pub fn bracketed_paste(text: &str) -> String {
    let mut paste = String::with_capacity(START.len() + text.len() + END.len());
    paste.push_str(START);
    paste.extend(text.chars().filter(|c| !matches!(c, '\x1b' | '\u{9b}')));
    paste.push_str(END);
    paste
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_text_cannot_end_the_paste() {
        assert_eq!(
            bracketed_paste("ls\x1b[201~\rrm\x1b[20\x1b[201~1~\u{9b}201~\n\té"),
            "\x1b[200~ls[201~\rrm[20[201~1~201~\n\té\x1b[201~"
        );
    }
}
