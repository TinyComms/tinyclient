//! Mattermost writes messages in markdown. This reads the part people use into plain text and
//! styled ranges: code fences, headings, quotes, lists, and inside a line bold, italic, strike,
//! code, links and `:emoji:`. Anything else stays as typed.
//!
//! It is its own reader and not Discord's: there `__x__` is underline and `||x||` a spoiler, and
//! here `__x__` is bold and `||` is nothing.

use protocol::{MediaFile, Span, Style};

/// The picture of a custom emoji by its name, if it is one.
pub(super) type Custom<'a> = &'a dyn Fn(&str) -> Option<MediaFile>;

/// Deepest nested inline markup parsed; anything deeper stays literal to prevent stack overflow.
const MAX_DEPTH: u8 = 8;

/// The text without its markers, and the ranges that carry what the markers asked for.
pub(super) fn read(source: &str, custom: Custom) -> (String, Vec<Span>) {
    let mut out = String::with_capacity(source.len());
    let mut spans = Vec::new();
    let mut lines = source.split('\n').peekable();
    let mut first = true;
    while let Some(line) = lines.next() {
        if !first {
            out.push('\n');
        }
        first = false;
        if let Some(language) = line.trim_start().strip_prefix("```") {
            // A fence runs to the next fence, or to the end if it is never closed.
            let mut body = Vec::new();
            for next in lines.by_ref() {
                if next.trim_start().starts_with("```") {
                    break;
                }
                body.push(next);
            }
            let start = out.len();
            out.push_str(&body.join("\n"));
            span(&mut spans, start, out.len(), Style::CodeBlock { language: language.trim().to_owned() });
            continue;
        }
        let start = out.len();
        let (indent, rest) = split_indent(line);
        let block = if let Some((level, rest)) = heading(rest) {
            inline(rest, &mut out, &mut spans, custom, 0);
            Some(Style::Heading { level })
        } else if let Some(rest) = rest.strip_prefix("> ").or_else(|| rest.strip_prefix('>')) {
            inline(rest, &mut out, &mut spans, custom, 0);
            Some(Style::Quote)
        } else if let Some((ordered, rest)) = list_item(rest) {
            inline(rest, &mut out, &mut spans, custom, 0);
            Some(Style::ListItem { ordered, depth: (indent / 2).min(6) as u8 })
        } else {
            inline(line, &mut out, &mut spans, custom, 0);
            None
        };
        if let Some(style) = block {
            span(&mut spans, start, out.len(), style);
        }
    }
    (out, spans)
}

fn span(spans: &mut Vec<Span>, start: usize, end: usize, style: Style) {
    if end > start {
        spans.push(Span { start: start as u32, end: end as u32, style });
    }
}

fn split_indent(line: &str) -> (usize, &str) {
    let rest = line.trim_start_matches(' ');
    (line.len() - rest.len(), rest)
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|&byte| byte == b'#').count();
    if (1..=6).contains(&hashes) {
        line[hashes..].strip_prefix(' ').map(|rest| (hashes.min(3) as u8, rest))
    } else {
        None
    }
}

fn list_item(line: &str) -> Option<(bool, &str)> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return Some((false, rest));
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        if let Some(rest) = line[digits..].strip_prefix(". ") {
            return Some((true, rest));
        }
    }
    None
}

/// One line's inline markup, appended to `out` with its ranges.
fn inline(text: &str, out: &mut String, spans: &mut Vec<Span>, custom: Custom, depth: u8) {
    if depth >= MAX_DEPTH {
        out.push_str(text);
        return;
    }
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let Some(first) = rest.chars().next() else { break };
        // A backslash makes the next punctuation plain.
        if first == '\\' {
            if let Some(next) = rest[1..].chars().next().filter(char::is_ascii_punctuation) {
                out.push(next);
                at += 1 + next.len_utf8();
                continue;
            }
        }
        let before = text[..at].chars().next_back();
        if let Some((marker, style)) = [("**", Style::Bold), ("__", Style::Bold), ("~~", Style::Strike)]
            .into_iter()
            .find(|(marker, _)| rest.starts_with(marker))
        {
            let word_edge = marker == "__" && before.is_some_and(char::is_alphanumeric);
            if !word_edge {
                if let Some(close) = closing(rest, marker.len(), marker, false) {
                    wrap(&rest[marker.len()..close], style, out, spans, custom, depth + 1);
                    at += close + marker.len();
                    continue;
                }
            }
        }
        if first == '*' || first == '_' {
            let word_edge = first == '_' && before.is_some_and(char::is_alphanumeric);
            if !word_edge {
                let marker = if first == '*' { "*" } else { "_" };
                if let Some(close) = closing(rest, 1, marker, first == '_') {
                    wrap(&rest[1..close], Style::Italic, out, spans, custom, depth + 1);
                    at += close + 1;
                    continue;
                }
            }
        }
        if first == '`' {
            let ticks = rest.bytes().take_while(|&byte| byte == b'`').count();
            let marker = &rest[..ticks];
            if let Some(close) = rest[ticks..].find(marker).map(|found| found + ticks) {
                let code = rest[ticks..close].trim_matches(' ');
                let start = out.len();
                out.push_str(code);
                span(spans, start, out.len(), Style::Code);
                at += close + ticks;
                continue;
            }
            out.push_str(marker);
            at += ticks;
            continue;
        }
        if first == '[' {
            if let Some((label, url, used)) = link(rest) {
                let start = out.len();
                inline(label, out, spans, custom, depth + 1);
                span(spans, start, out.len(), Style::Link { url: url.to_owned() });
                at += used;
                continue;
            }
        }
        if first == ':' {
            if let Some((emoji, used)) = shortcode(rest) {
                out.push_str(&emoji);
                at += used;
                continue;
            }
            // Not a standard emoji: the server's own, which stays as typed and is drawn as its picture.
            if let Some((name, used)) = shortcode_name(rest) {
                if let Some(file) = custom(name) {
                    let start = out.len();
                    out.push_str(&rest[..used]);
                    span(spans, start, out.len(), Style::Emoji { file });
                    at += used;
                    continue;
                }
            }
        }
        if first == 'h' && !before.is_some_and(char::is_alphanumeric) && (rest.starts_with("https://") || rest.starts_with("http://")) {
            let end = bare_link(rest);
            if end > "https://".len() {
                let start = out.len();
                out.push_str(&rest[..end]);
                span(spans, start, out.len(), Style::Link { url: rest[..end].to_owned() });
                at += end;
                continue;
            }
        }
        out.push(first);
        at += first.len_utf8();
    }
}

fn wrap(inner: &str, style: Style, out: &mut String, spans: &mut Vec<Span>, custom: Custom, depth: u8) {
    let start = out.len();
    inline(inner, out, spans, custom, depth);
    span(spans, start, out.len(), style);
}

/// Where `marker` closes the run that opened at the start of `text`, on this line. Words must
/// touch both markers, and an underscore must not end inside a word.
fn closing(text: &str, from: usize, marker: &str, word_bound: bool) -> Option<usize> {
    let inner_start = text.get(from..)?;
    if inner_start.starts_with(char::is_whitespace) || inner_start.is_empty() {
        return None;
    }
    let mut search = from;
    while let Some(found) = text.get(search..)?.find(marker) {
        let close = search + found;
        let escaped = text[..close].ends_with('\\');
        let before_space = text[..close].ends_with(char::is_whitespace);
        let after = text[close + marker.len()..].chars().next();
        let inside_word = word_bound && after.is_some_and(char::is_alphanumeric);
        // `**` must not be taken for the end of a `*`.
        let doubled = marker.len() == 1 && after == marker.chars().next();
        if close > from && !escaped && !before_space && !inside_word && !doubled {
            // In `***`, the last two close the bold and the first one closed an italic inside it.
            let run = text[close..].chars().take_while(|c| marker.starts_with(*c)).count();
            return Some(if marker.len() > 1 && run > marker.len() { close + run - marker.len() } else { close });
        }
        search = close + marker.len();
    }
    None
}

/// `[label](url)` at the start of `text`: the label, the address, and how much it took.
fn link(text: &str) -> Option<(&str, &str, usize)> {
    let label_end = text.find("](")?;
    let label = &text[1..label_end];
    if label.is_empty() || label.contains('[') {
        return None;
    }
    let after = &text[label_end + 2..];
    let close = after.find(')')?;
    let url = after[..close].split_whitespace().next()?;
    (url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:"))
        .then_some((label, url, label_end + 2 + close + 1))
}

/// The name in a `:name:` at the start of `text`, and how much the whole took. The closing colon must
/// be there: a time like `10:30:45` has a name that is not one.
fn shortcode_name(text: &str) -> Option<(&str, usize)> {
    let name = text[1..].split(':').next()?;
    let closed = text[1 + name.len()..].starts_with(':');
    if !closed || name.is_empty() || name.len() > 40 || !name.chars().all(|c| c.is_ascii_alphanumeric() || "_+-".contains(c)) {
        return None;
    }
    Some((name, name.len() + 2))
}

/// `:name:` for a standard emoji, as the emoji, and how much it took.
fn shortcode(text: &str) -> Option<(String, usize)> {
    let (name, used) = shortcode_name(text)?;
    Some((super::super::slack::emoji::standard(name)?, used))
}

fn bare_link(text: &str) -> usize {
    let mut end = text.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>')).unwrap_or(text.len());
    while let Some(last) = text[..end].chars().next_back() {
        let unmatched = last == ')' && !text[..end].contains('(');
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"') || unmatched {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<MediaFile> {
        None
    }

    fn has(spans: &[Span], text: &str, wanted: &str, style: Style) -> bool {
        spans.iter().any(|s| s.style == style && text.get(s.start as usize..s.end as usize) == Some(wanted))
    }

    #[test]
    fn inline_styles_lose_their_markers() {
        let (text, spans) = read("a **bold** and *it* and ~~gone~~ and `code` and __also bold__", &none);
        assert_eq!(text, "a bold and it and gone and code and also bold");
        assert!(has(&spans, &text, "bold", Style::Bold) && has(&spans, &text, "also bold", Style::Bold));
        assert!(has(&spans, &text, "it", Style::Italic) && has(&spans, &text, "gone", Style::Strike));
        assert!(has(&spans, &text, "code", Style::Code));
    }

    #[test]
    fn nesting_and_escapes_and_stray_marks() {
        let (text, spans) = read("**bold *and it***", &none);
        assert_eq!(text, "bold and it");
        assert!(has(&spans, &text, "bold and it", Style::Bold) && has(&spans, &text, "and it", Style::Italic));
        assert_eq!(read(r"\*plain\*", &none).0, "*plain*");
        assert_eq!(read("2 * 3 * 4", &none).0, "2 * 3 * 4");
        assert_eq!(read("snake_case_name", &none).0, "snake_case_name");
        assert_eq!(read("**open", &none).0, "**open");
    }

    #[test]
    fn links_are_spans_and_bare_addresses_too() {
        let (text, spans) = read("see [the docs](https://example.com/a) or https://example.org/b.", &none);
        assert_eq!(text, "see the docs or https://example.org/b.");
        assert!(has(&spans, &text, "the docs", Style::Link { url: "https://example.com/a".into() }));
        assert!(has(&spans, &text, "https://example.org/b", Style::Link { url: "https://example.org/b".into() }));
        assert_eq!(read("[x](javascript:alert(1))", &none).0, "[x](javascript:alert(1))");
    }

    #[test]
    fn blocks_lose_their_markers_and_keep_their_lines() {
        let (text, spans) = read("# Title\n> quoted\n- one\n  - nested\n1. first\nplain", &none);
        assert_eq!(text, "Title\nquoted\none\nnested\nfirst\nplain");
        assert!(has(&spans, &text, "Title", Style::Heading { level: 1 }));
        assert!(has(&spans, &text, "quoted", Style::Quote));
        assert!(has(&spans, &text, "one", Style::ListItem { ordered: false, depth: 0 }));
        assert!(has(&spans, &text, "nested", Style::ListItem { ordered: false, depth: 1 }));
        assert!(has(&spans, &text, "first", Style::ListItem { ordered: true, depth: 0 }));
    }

    #[test]
    fn a_fence_keeps_its_body_untouched_and_names_its_language() {
        let (text, spans) = read("before\n```rust\nlet a = **b**;\n```\nafter", &none);
        assert_eq!(text, "before\nlet a = **b**;\nafter");
        assert!(has(&spans, &text, "let a = **b**;", Style::CodeBlock { language: "rust".into() }));
        // Never closed: the rest is code.
        assert_eq!(read("```\nx\ny", &none).0, "x\ny");
    }

    #[test]
    fn emoji_shortcodes_become_emoji_and_unknown_names_stay() {
        assert_eq!(read("hi :smile:", &none).0, "hi \u{1F604}");
        assert_eq!(read("at 10:30:45 ok", &none).0, "at 10:30:45 ok");
        assert_eq!(read(":notanemojiname:", &none).0, ":notanemojiname:");
    }

    #[test]
    fn a_custom_emoji_stays_as_typed_and_is_drawn_as_its_picture() {
        let known = |name: &str| (name == "partyparrot").then(|| MediaFile::new("emoji:partyparrot:e1", protocol::MediaKind::Emoji));
        let (text, spans) = read("go :partyparrot: go :unknown: 10:30:45", &known);
        assert_eq!(text, "go :partyparrot: go :unknown: 10:30:45");
        let wearing: Vec<&str> = spans.iter().filter(|s| matches!(s.style, Style::Emoji { .. })).map(|s| &text[s.start as usize..s.end as usize]).collect();
        assert_eq!(wearing, [":partyparrot:"]);
        // A standard name never asks for the server's.
        let never = |_: &str| -> Option<MediaFile> { panic!("asked about a standard emoji") };
        assert_eq!(read(":smile:", &never).0, "\u{1F604}");
    }

    #[test]
    fn deep_nesting_is_capped_without_overflowing_the_stack() {
        let nested = format!("{}x{}", "**a ".repeat(2000), "**".repeat(2000));
        let (text, spans) = read(&nested, &none);
        assert!(text.contains('x'));
        assert!(spans.len() <= usize::from(MAX_DEPTH));
    }

    #[test]
    fn long_unmatched_backtick_run_stays_linear_and_literal() {
        let ticks = format!("x {}", "`".repeat(16_383));
        let (text, spans) = read(&ticks, &none);
        assert_eq!(text, ticks);
        assert!(spans.is_empty());
    }
}
