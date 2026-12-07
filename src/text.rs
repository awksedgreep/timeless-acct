//! Text a process chose, made safe to show.
//!
//! A command line, a process's name, and the name of a control group it
//! made are all whatever their owner wanted them to be, and the readers
//! show them to whoever reads the store: on the host's store, an
//! administrator. A terminal acts on the control characters in what it is
//! sent (moving the cursor, erasing lines, setting its title, writing to
//! the clipboard), so they are written out instead, as escapes that say
//! what was there. So are the characters that reverse the direction text
//! is drawn in, which make a line read as something it is not.

use std::borrow::Cow;
use std::fmt::Write;

/// `text`, with what a terminal would act on written out: `\n`, `\t`,
/// `\r`, `\xNN` for the rest of the control characters below 256, and
/// `\u{NNNN}` above.
pub fn printable(text: &str) -> Cow<'_, str> {
    if !text.chars().any(acted_on) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if !acted_on(c) {
            out.push(c);
            continue;
        }
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x100 => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => {
                let _ = write!(out, "\\u{{{:04x}}}", c as u32);
            }
        }
    }
    Cow::Owned(out)
}

/// Whether `text` has anything a terminal would act on.
#[cfg_attr(not(feature = "watch"), allow(dead_code))]
pub fn has_acted_on(text: &str) -> bool {
    text.chars().any(acted_on)
}

/// A character a terminal acts on rather than draws: the C0 and C1
/// controls and DEL, and the bidirectional embeddings, overrides and
/// isolates.
fn acted_on(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_left_as_it_is() {
        assert!(matches!(
            printable("/usr/bin/pasta --config-net → ünïcode 名前"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn what_a_terminal_acts_on_is_written_out() {
        assert_eq!(
            printable("sleep \x1b]0;owned\x07 1"),
            "sleep \\x1b]0;owned\\x07 1"
        );
        assert_eq!(printable("a\nb\tc\rd\x7f"), "a\\nb\\tc\\rd\\x7f");
        // C1: the single-character CSI.
        assert_eq!(printable("x\u{9b}2J"), "x\\x9b2J");
        // A right-to-left override.
        assert_eq!(printable("evil\u{202e}txt.sh"), "evil\\u{202e}txt.sh");
    }

    #[test]
    fn what_is_written_out_has_nothing_left_to_act_on() {
        let all: String = (0u32..0x2070).filter_map(char::from_u32).collect();
        assert!(!printable(&all).chars().any(acted_on));
    }
}
