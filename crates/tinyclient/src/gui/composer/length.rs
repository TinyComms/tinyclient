//! How long a draft is once mentions are in the network's form, and the line that says so.
//! A limit of 0 means this account does not count.

use super::mention::{self, Token};
use super::niceties;
use protocol::Capabilities;

/// The text a send would put on the wire: mentions expanded, then emoticons when that setting is on.
pub fn wire_text(field: &str, tokens: &[Token], can: &Capabilities, emoticons: bool) -> String {
    let wire = mention::wire(field, tokens, can.mention_format);
    let wire = wire.trim();
    match emoticons {
        true => niceties::emoticons(wire),
        false => wire.to_owned(),
    }
}

/// The wire text plus structured mention spans adjusted to the trimmed wire text.
pub fn wire_with_spans(
    field: &str,
    tokens: &[Token],
    can: &Capabilities,
    emoticons: bool,
) -> (String, Vec<protocol::Span>) {
    let wired = wire_text(field, tokens, can, emoticons);
    let structured = can.mention_spans || (can.mention_format == protocol::MentionFormat::Plain && can.custom_emoji != protocol::EmojiScope::None);
    if !structured || tokens.is_empty() {
        return (wired, Vec::new());
    }
    let lead = field.len() - field.trim_start().len();
    let mut shifted = Vec::new();
    for token in tokens {
        if field.get(token.range.clone()) != Some(token.label.as_str()) {
            continue;
        }
        if token.range.start < lead {
            continue;
        }
        let start = token.range.start - lead;
        let end = token.range.end - lead;
        if wired.get(start..end) == Some(token.label.as_str()) {
            shifted.push(Token { range: start..end, ..token.clone() });
        }
    }
    let spans = mention::spans(&wired, &shifted, structured);
    (wired, spans)
}

/// Edits may deliberately change indentation or whitespace at either edge.
pub fn edit_with_spans(field: &str, tokens: &[Token], can: &Capabilities) -> (String, Vec<protocol::Span>) {
    let wire = mention::wire(field, tokens, can.mention_format);
    let structured = can.mention_spans || (can.mention_format == protocol::MentionFormat::Plain && can.custom_emoji != protocol::EmojiScope::None);
    let spans = mention::spans(&wire, tokens, structured);
    (wire, spans)
}

/// How long a draft is for this network, the limit it is held to, and what the line under the
/// composer calls it. A network counts characters, or bytes where its capability says so (Signal
/// does, and refuses a longer text); the line then counts what the network counts and says so. A
/// limit of 0 means the network does not count.
pub fn measure(wire: &str, can: &Capabilities) -> (usize, u32, &'static str) {
    if can.text_limit_bytes > 0 {
        (wire.len(), can.text_limit_bytes, " bytes")
    } else {
        (wire.chars().count(), can.text_limit, "")
    }
}

pub fn over(counted: usize, limit: u32) -> bool {
    limit > 0 && counted > limit as usize
}

/// Near the limit, or past it. None while the network does not count, or while more than 100 of
/// what it counts remain. `unit` follows the numbers, and is empty for characters.
pub fn line(counted: usize, limit: u32, unit: &str) -> Option<String> {
    if limit == 0 {
        return None;
    }
    let limit = limit as usize;
    if counted > limit {
        Some(format!(
            "{counted} / {limit}{unit}. Press Return to send this as message.txt."
        ))
    } else if limit.saturating_sub(counted) <= 100 {
        Some(format!("{counted} / {limit}{unit}"))
    } else {
        None
    }
}

/// An edit has no file to fall back on.
pub fn edit_refusal(counted: usize, limit: u32, unit: &str) -> Option<String> {
    over(counted, limit).then(|| format!("{counted} / {limit}{unit}. An edit this long cannot be saved."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::composer::mention::Kind;

    fn person(range: std::ops::Range<usize>, label: &str, id: &str) -> Token {
        Token {
            range,
            label: label.into(),
            kind: Kind::Person,
            id: id.into(),
        }
    }

    #[test]
    fn editing_keeps_indentation_and_mention_offsets() {
        let input = "    @Mara hello  ";
        let caps = Capabilities { mention_spans: true, ..Capabilities::default() };
        let (wire, spans) = edit_with_spans(input, &[person(4..9, "@Mara", "1000")], &caps);
        assert_eq!(wire, input);
        assert_eq!(spans.len(), 1);
        assert_eq!(wire_text(input, &[], &caps, false), "@Mara hello");
    }

    #[test]
    fn the_count_is_the_wire_form_not_what_the_field_shows() {
        let field = "@Mara hello";
        let discord = Capabilities { mention_format: protocol::MentionFormat::Discord, ..Capabilities::default() };
        let wire = wire_text(
            field,
            &[person(0..5, "@Mara", "1000")],
            &discord,
            false,
        );
        assert_eq!(wire, "<@1000> hello");
        assert_ne!(wire.chars().count(), field.chars().count());
    }

    #[test]
    fn emoticons_count_when_the_send_would_convert_them() {
        let discord = Capabilities { mention_format: protocol::MentionFormat::Discord, ..Capabilities::default() };
        assert_eq!(wire_text("hi :)", &[], &discord, false), "hi :)");
        assert_eq!(wire_text("hi :)", &[], &discord, true), "hi 🙂");
    }

    #[test]
    fn the_counter_appears_near_the_limit_and_offers_a_file_past_it() {
        assert_eq!(line(1899, 2000, ""), None);
        assert_eq!(line(1900, 2000, "").as_deref(), Some("1900 / 2000"));
        assert_eq!(line(2000, 2000, "").as_deref(), Some("2000 / 2000"));
        assert_eq!(
            line(2001, 2000, "").as_deref(),
            Some("2001 / 2000. Press Return to send this as message.txt.")
        );
        assert_eq!(line(5000, 0, ""), None);
        assert!(!over(2001, 0));
        assert!(!over(2000, 2000));
        assert!(over(2001, 2000));
        assert_eq!(
            edit_refusal(2001, 2000, "").as_deref(),
            Some("2001 / 2000. An edit this long cannot be saved.")
        );
        assert_eq!(edit_refusal(2000, 2000, ""), None);
        assert_eq!(edit_refusal(2001, 0, ""), None);
    }

    #[test]
    fn a_network_that_counts_bytes_is_counted_in_bytes_and_says_so() {
        // Signal: 64 KiB, and every character of "привет" takes two bytes on the wire.
        let signal = Capabilities { text_limit: 65_536, text_limit_bytes: 65_536, ..Capabilities::default() };
        let (counted, limit, unit) = measure("привет", &signal);
        assert_eq!((counted, limit, unit), (12, 65_536, " bytes"));
        assert_eq!(line(65_536, limit, unit).as_deref(), Some("65536 / 65536 bytes"));
        assert_eq!(
            line(65_537, limit, unit).as_deref(),
            Some("65537 / 65536 bytes. Press Return to send this as message.txt.")
        );
        assert_eq!(
            edit_refusal(65_537, limit, unit).as_deref(),
            Some("65537 / 65536 bytes. An edit this long cannot be saved.")
        );

        // A network that counts characters is counted as before, and an old chatd that sends no
        // byte limit leaves its window counting characters.
        let discord = Capabilities { text_limit: 2000, ..Capabilities::default() };
        assert_eq!(measure("привет", &discord), (6, 2000, ""));
        assert_eq!(measure("", &Capabilities::default()), (0, 0, ""));
    }
}
