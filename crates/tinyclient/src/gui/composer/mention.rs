//! Mentions in the field. What the user reads is `@Mara Okafor` and `#platform`; each completed
//! one is a token, a range of the text with the id it names. At send the tokens become what the
//! network takes. All of it is plain functions over text, so it is tested without a window.

use protocol::{MentionFormat, MentionKind, Message, Style};
use std::ops::Range;

/// The longest run after `@` or `#` that is still looked up.
const QUERY: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Person,
    Channel,
    Role,
    /// A network's own emoji, `:name:`; its id is the network's, `a:` first when animated.
    Emoji,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub range: Range<usize>,
    /// What the range read when it was completed, sigil included.
    pub label: String,
    pub kind: Kind,
    pub id: String,
}

/// The token id a custom emoji's catalog id stands for. Discord's catalog names an emoji's
/// file `emoji:<snowflake>`; the wire form wants the bare snowflake, with `a:` when animated.
pub fn emoji_token_id(catalog_id: &str, animated: bool) -> String {
    let id = catalog_id.strip_prefix("emoji:").unwrap_or(catalog_id);
    if animated { format!("a:{id}") } else { id.to_owned() }
}

/// The text as the network takes it: every token that still reads as its label is replaced by
/// the format reported in `Capabilities::mention_format`. A token whose text was edited is ordinary text.
pub fn wire(text: &str, tokens: &[Token], format: MentionFormat) -> String {
    let mut live: Vec<&Token> = tokens.iter().filter(|token| text.get(token.range.clone()) == Some(token.label.as_str())).collect();
    live.sort_by_key(|token| token.range.start);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for token in live {
        if token.range.start < at {
            continue;
        }
        out.push_str(&text[at..token.range.start]);
        match (format, token.kind) {
            (MentionFormat::Discord, Kind::Person) => out.push_str(&format!("<@{}>", token.id)),
            (MentionFormat::Discord, Kind::Role) => out.push_str(&format!("<@&{}>", token.id)),
            (MentionFormat::Discord, Kind::Channel) => out.push_str(&format!("<#{}>", token.id)),
            (MentionFormat::Slack, Kind::Person) => out.push_str(&format!("<@{}>", token.id)),
            (MentionFormat::Slack, Kind::Role) => out.push_str(&format!("<!subteam^{}>", token.id)),
            (MentionFormat::Slack, Kind::Channel) => out.push_str(&format!("<#{}>", token.id)),
            (MentionFormat::Discord, Kind::Emoji) => {
                let name = token.label.trim_matches(':');
                match token.id.strip_prefix("a:") {
                    Some(id) => out.push_str(&format!("<a:{name}:{id}>")),
                    None => out.push_str(&format!("<:{name}:{}>", token.id)),
                }
            }
            // Slack takes the name as typed.
            (MentionFormat::Slack, Kind::Emoji) => out.push_str(&token.label),
            // Teams takes id and display name so the adapter can emit the mention span and properties.mentions.
            (MentionFormat::Teams, Kind::Person) => {
                let label = token.label.trim_start_matches(['@', '#']);
                out.push_str(&format!("<@{}|{label}>", token.id));
            }
            (MentionFormat::Teams, Kind::Role) => {
                let label = token.label.trim_start_matches(['@', '#']);
                out.push_str(&format!("<@&{}|{label}>", token.id));
            }
            (MentionFormat::Teams, Kind::Channel) => {
                let label = token.label.trim_start_matches(['@', '#']);
                out.push_str(&format!("<#{}|{label}>", token.id));
            }
            (MentionFormat::Teams, Kind::Emoji) => out.push_str(&token.label),
            (MentionFormat::Signal, Kind::Person) => out.push_str(&format!("<@{}>", token.id)),
            (MentionFormat::Signal, _) => out.push_str(&token.label),
            (MentionFormat::Plain, _) => out.push_str(&token.label),
        }
        at = token.range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// Structured mention spans for accounts with `Capabilities::mention_spans` (carrying mentions
/// out-of-band rather than inline markup).
pub fn spans(text: &str, tokens: &[Token], structured: bool) -> Vec<protocol::Span> {
    if !structured {
        return Vec::new();
    }
    let mut live: Vec<&Token> = tokens
        .iter()
        .filter(|token| text.get(token.range.clone()) == Some(token.label.as_str()))
        .collect();
    live.sort_by_key(|token| token.range.start);
    let mut out = Vec::new();
    let mut at = 0;
    for token in live {
        if token.range.start < at {
            continue;
        }
        let style = match token.kind {
            Kind::Person if !token.id.is_empty() => Style::Mention { kind: MentionKind::User, id: token.id.clone() },
            Kind::Channel if !token.id.is_empty() => Style::Mention { kind: MentionKind::Channel, id: token.id.clone() },
            Kind::Role if token.id == "everyone" => Style::Mention { kind: MentionKind::Everyone, id: String::new() },
            Kind::Role if !token.id.is_empty() => Style::Mention { kind: MentionKind::Role, id: token.id.clone() },
            Kind::Emoji if !token.id.is_empty() => Style::Emoji { file: protocol::MediaFile::new(token.id.clone(), protocol::MediaKind::Image) },
            _ => continue,
        };
        out.push(protocol::Span {
            start: token.range.start as u32,
            end: token.range.end as u32,
            style,
        });
        at = token.range.end;
    }
    out
}

/// Moves the tokens to where they are after an edit turned `old` into `new`. A token the edit
/// touched is dropped: it is text again.
pub fn shift(tokens: &mut Vec<Token>, old: &str, new: &str) {
    if tokens.is_empty() {
        return;
    }
    let mut prefix = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(prefix) || !new.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let most = old.len().min(new.len()) - prefix;
    let mut suffix = old.bytes().rev().zip(new.bytes().rev()).take(most).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix) {
        suffix -= 1;
    }
    let changed_end = old.len() - suffix;
    tokens.retain_mut(|token| {
        if token.range.start >= changed_end && token.range.start >= prefix {
            let start = token.range.start + new.len() - old.len();
            token.range = start..start + token.label.len();
        } else if token.range.end > prefix {
            return false;
        }
        new.get(token.range.clone()) == Some(token.label.as_str())
    });
}

/// A completion being typed: the sigil at `start`, and what follows it up to the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub kind: Kind,
    pub start: usize,
    pub query: String,
}

/// The `@` or `#` the caret is completing: the nearest one on the caret's line that begins a
/// word and is not already a token.
pub fn trigger(text: &str, caret: usize, tokens: &[Token]) -> Option<Trigger> {
    let before = text.get(..caret)?;
    let line = before.rfind('\n').map_or(0, |ix| ix + 1);
    let (start, sigil) = before[line..]
        .char_indices()
        .rev()
        .map(|(ix, ch)| (line + ix, ch))
        .find(|(ix, ch)| matches!(ch, '@' | '#') && before[..*ix].chars().next_back().is_none_or(char::is_whitespace))?;
    let query = &before[start + 1..];
    let taken = tokens.iter().any(|token| token.range.start <= start && start < token.range.end);
    if taken || query.starts_with(char::is_whitespace) || query.chars().count() > QUERY {
        return None;
    }
    let kind = if sigil == '@' { Kind::Person } else { Kind::Channel };
    Some(Trigger { kind, start, query: query.to_owned() })
}

/// How well a name answers what was typed, best first: the name starts with it, the handle
/// does, a later word does, it is somewhere inside. `None`: no match.
pub fn rank(name: &str, handle: &str, query: &str) -> Option<u8> {
    let (name, handle, query) = (name.to_lowercase(), handle.trim_start_matches('@').to_lowercase(), query.to_lowercase());
    if name.starts_with(&query) {
        Some(0)
    } else if handle.starts_with(&query) {
        Some(1)
    } else if name.split_whitespace().any(|word| word.starts_with(&query)) {
        Some(2)
    } else if name.contains(&query) || handle.contains(&query) {
        Some(3)
    } else {
        None
    }
}

/// A sent message as it would have been typed, for editing it: the inline markup put back
/// around what it styles, and each mention a token again, so saving does not turn a mention
/// into its name.
// CONTRACT: a message's text has no markup left and no request returns what was typed. Bold,
// italic, strike and code are rebuilt here; code blocks, quotes, lists, links with a label
// and custom emoji come back as their plain text, so saving an edit of those flattens them.
pub fn source(message: &Message) -> (String, Vec<Token>) {
    let text = &message.text;
    let on_char = |at: u32| text.is_char_boundary(at as usize).then_some(at as usize);
    // (offset, closes, order, marker): at one offset, what closes goes before what opens, and
    // line prefixes (`# `, `-# `) go before inline openers (`**`).
    let mut marks: Vec<(usize, bool, u8, &str)> = Vec::new();
    let mut times: Vec<(usize, usize, String)> = Vec::new();
    let mut mentions = Vec::new();
    for span in &message.spans {
        let (Some(start), Some(end)) = (on_char(span.start), on_char(span.end)) else {
            continue;
        };
        if start >= end || end > text.len() {
            continue;
        }
        let marker = match &span.style {
            Style::Heading { level } => {
                let prefix = match *level {
                    1 => "# ",
                    2 => "## ",
                    _ => "### ",
                };
                marks.push((start, false, 0, prefix));
                continue;
            }
            Style::Small => {
                marks.push((start, false, 0, "-# "));
                continue;
            }
            Style::Bold => "**",
            Style::Italic => "_",
            Style::Underline => "__",
            Style::Strike => "~~",
            Style::Code => "`",
            Style::Time { unix, form } => {
                times.push((start, end, format!("<t:{unix}:{form}>")));
                continue;
            }
            Style::Spoiler => "||",
            Style::Mention { kind, id } => {
                // Skip message-link chips that also carry a Style::Link on the same range.
                if message.spans.iter().any(|other| {
                    other.start == span.start && other.end == span.end && matches!(other.style, Style::Link { .. })
                }) {
                    continue;
                }
                let (kind, id) = match kind {
                    MentionKind::User => (Kind::Person, id.clone()),
                    MentionKind::Channel => (Kind::Channel, id.clone()),
                    MentionKind::Role => (Kind::Role, id.clone()),
                    MentionKind::Everyone => (Kind::Role, "everyone".to_owned()),
                    MentionKind::Command => continue,
                };
                mentions.push((start..end, kind, id));
                continue;
            }
            _ => continue,
        };
        marks.push((start, false, 1, marker));
        marks.push((end, true, 1, marker));
    }
    times.sort_by_key(|(start, _, _)| *start);
    let mut kept_times: Vec<(usize, usize, String)> = Vec::with_capacity(times.len());
    for time in times {
        if kept_times.last().is_none_or(|(_, prev_end, _)| time.0 >= *prev_end) {
            kept_times.push(time);
        }
    }
    marks.retain(|(offset, _, _, _)| !kept_times.iter().any(|(s, e, _)| *offset > *s && *offset < *e));
    marks.sort_by_key(|(offset, closes, order, _)| (*offset, !*closes, *order));
    let mut out = String::with_capacity(text.len() + marks.len() * 2);
    let mut at = 0;
    let mut mark_ix = 0;
    let mut time_ix = 0;
    while mark_ix < marks.len() || time_ix < kept_times.len() {
        let pos = match (marks.get(mark_ix).map(|m| m.0), kept_times.get(time_ix).map(|t| t.0)) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        if pos > at {
            out.push_str(&text[at..pos]);
            at = pos;
        }
        while let Some(&(off, _, _, marker)) = marks.get(mark_ix) {
            if off != pos {
                break;
            }
            out.push_str(marker);
            mark_ix += 1;
        }
        if let Some((_, t_end, rep)) = kept_times.get(time_ix).filter(|t| t.0 == pos) {
            out.push_str(rep);
            at = *t_end;
            time_ix += 1;
        }
    }
    out.push_str(&text[at..]);
    let moved = |offset: usize| -> isize {
        let mark_add: usize = marks.iter().filter(|(at, ..)| *at <= offset).map(|(.., marker)| marker.len()).sum();
        let time_delta: isize = kept_times
            .iter()
            .filter(|(_, end, _)| *end <= offset)
            .map(|(s, e, rep)| rep.len() as isize - (*e - *s) as isize)
            .sum();
        mark_add as isize + time_delta
    };
    let tokens = mentions
        .into_iter()
        .map(|(range, kind, id)| {
            let start = (range.start as isize + moved(range.start)).max(0) as usize;
            Token { range: start..start + range.len(), label: text[range].to_owned(), kind, id }
        })
        .filter(|token| out.get(token.range.clone()) == Some(token.label.as_str()))
        .collect();
    (out, tokens)
}

/// Converts a Discord raw markdown source string into composer field text and tokens.
/// Preserves code blocks, quotes, lists, masked links, and inline formatting verbatim while
/// turning `<@id>`, `<#id>`, `<@&id>`, `<:name:id>`, and `<a:name:id>` back into editable tokens.
pub fn from_source(raw: &str, message: &Message) -> (String, Vec<Token>) {
    use std::collections::HashMap;
    let mut labels: HashMap<(Kind, String), String> = HashMap::new();
    for span in &message.spans {
        if let Style::Mention { kind, id } = &span.style {
            if message.spans.iter().any(|other| {
                other.start == span.start && other.end == span.end && matches!(other.style, Style::Link { .. })
            }) {
                continue;
            }
            let kind = match kind {
                MentionKind::User => Kind::Person,
                MentionKind::Channel => Kind::Channel,
                MentionKind::Role => Kind::Role,
                MentionKind::Everyone | MentionKind::Command => continue,
            };
            let (start, end) = (span.start as usize, span.end as usize);
            if let Some(label) = message.text.get(start..end) {
                labels.entry((kind, id.clone())).or_insert_with(|| label.to_owned());
            }
        }
    }
    let mut out = String::with_capacity(raw.len());
    let mut tokens = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel_end) = raw[i + 1..].find('>') {
                let inner = &raw[i + 1..i + 1 + rel_end];
                let end = i + 2 + rel_end;
                if let Some((kind, id, label)) = parse_discord_tag(inner, &labels) {
                    let start = out.len();
                    out.push_str(&label);
                    tokens.push(Token { range: start..out.len(), label, kind, id });
                    i = end;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, tokens)
}

fn parse_discord_tag(inner: &str, labels: &std::collections::HashMap<(Kind, String), String>) -> Option<(Kind, String, String)> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = inner.strip_prefix("@&") {
        if digits(rest) {
            let label = labels.get(&(Kind::Role, rest.to_owned()))?.clone();
            return Some((Kind::Role, rest.to_owned(), label));
        }
    } else if let Some(rest) = inner.strip_prefix("@!").or_else(|| inner.strip_prefix('@')) {
        if digits(rest) {
            let label = labels.get(&(Kind::Person, rest.to_owned()))?.clone();
            return Some((Kind::Person, rest.to_owned(), label));
        }
    } else if let Some(rest) = inner.strip_prefix('#') {
        if digits(rest) {
            let label = labels.get(&(Kind::Channel, rest.to_owned()))?.clone();
            return Some((Kind::Channel, rest.to_owned(), label));
        }
    } else if let Some(rest) = inner.strip_prefix("a:").or_else(|| inner.strip_prefix(':')) {
        let animated = inner.starts_with("a:");
        if let Some((name, id)) = rest.split_once(':') {
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && digits(id) {
                let token_id = if animated { format!("a:{id}") } else { id.to_owned() };
                return Some((Kind::Emoji, token_id, format!(":{name}:")));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Span;

    fn token(text: &str, label: &str, kind: Kind, id: &str) -> Token {
        let start = text.find(label).expect("label in text");
        Token { range: start..start + label.len(), label: label.to_owned(), kind, id: id.to_owned() }
    }

    #[test]
    fn tokens_become_what_each_network_takes() {
        let text = "ask @Mara Okafor in #platform, cc @admins";
        let tokens = [
            token(text, "@Mara Okafor", Kind::Person, "77"),
            token(text, "#platform", Kind::Channel, "5"),
            token(text, "@admins", Kind::Role, "3"),
        ];
        assert_eq!(wire(text, &tokens, MentionFormat::Discord), "ask <@77> in <#5>, cc <@&3>");
        assert_eq!(wire(text, &tokens, MentionFormat::Slack), "ask <@77> in <#5>, cc <!subteam^3>");
        assert_eq!(wire(text, &tokens, MentionFormat::Teams), "ask <@77|Mara Okafor> in <#5|platform>, cc <@&3|admins>");
        assert_eq!(wire(text, &tokens, MentionFormat::Signal), "ask <@77> in #platform, cc @admins");
        assert_eq!(wire(text, &tokens, MentionFormat::Plain), text);
        assert_eq!(wire("no tokens <here>", &[], MentionFormat::Discord), "no tokens <here>");
        let text = "nice :mossparrot: :party:";
        let emoji = [token(text, ":mossparrot:", Kind::Emoji, "11"), token(text, ":party:", Kind::Emoji, "a:12")];
        assert_eq!(wire(text, &emoji, MentionFormat::Discord), "nice <:mossparrot:11> <a:party:12>");
        assert_eq!(wire(text, &emoji, MentionFormat::Slack), text);
    }

    #[test]
    fn custom_emoji_catalog_ids_become_discord_wire_tokens() {
        let still = "nice :lolsob:";
        let tokens = [token(still, ":lolsob:", Kind::Emoji, &emoji_token_id("emoji:833831056565600277", false))];
        assert_eq!(wire(still, &tokens, MentionFormat::Discord), "nice <:lolsob:833831056565600277>");
        let moving = "nice :party:";
        let tokens = [token(moving, ":party:", Kind::Emoji, &emoji_token_id("emoji:833831056565600277", true))];
        assert_eq!(wire(moving, &tokens, MentionFormat::Discord), "nice <a:party:833831056565600277>");
    }

    #[test]
    fn spans_extracts_structured_mentions_when_capability_is_enabled() {
        let text = "hi @Mara Okafor!";
        let tokens = [token(text, "@Mara Okafor", Kind::Person, "u77")];
        let out = spans(text, &tokens, true);
        assert_eq!(
            out,
            vec![Span {
                start: 3,
                end: 15,
                style: Style::Mention { kind: MentionKind::User, id: "u77".into() },
            }],
        );
        assert!(spans(text, &tokens, false).is_empty());
    }

    #[test]
    fn a_token_whose_text_was_edited_is_text_again() {
        let text = "hi @Mara Okafor and @Dev";
        let stale = Token { range: 3..15, label: "@Mara Okafur".into(), kind: Kind::Person, id: "77".into() };
        let past = Token { range: 20..99, label: "@Dev".into(), kind: Kind::Person, id: "8".into() };
        assert_eq!(wire(text, &[stale, past, token(text, "@Dev", Kind::Person, "8")], MentionFormat::Discord), "hi @Mara Okafor and <@8>");
    }

    #[test]
    fn tokens_follow_the_text_around_an_edit() {
        let old = "hi @Mara Okafor, see #platform";
        let mut tokens = vec![token(old, "@Mara Okafor", Kind::Person, "77"), token(old, "#platform", Kind::Channel, "5")];
        // Typing before both moves both.
        let new = "oh hi @Mara Okafor, see #platform";
        shift(&mut tokens, old, new);
        assert_eq!(tokens.iter().map(|t| &new[t.range.clone()]).collect::<Vec<_>>(), ["@Mara Okafor", "#platform"]);
        // Typing right after a token leaves it whole; so does typing right before one.
        let after = "oh hi @Mara Okafor!, see #platform";
        shift(&mut tokens, new, after);
        let before = "oh hi @Mara Okafor!, see é#platform";
        shift(&mut tokens, after, before);
        assert_eq!(tokens.iter().map(|t| &before[t.range.clone()]).collect::<Vec<_>>(), ["@Mara Okafor", "#platform"]);
        // A Backspace inside the first makes it text; the second still moves.
        let cut = "oh hi @Mara Okaor!, see é#platform";
        shift(&mut tokens, before, cut);
        assert_eq!(tokens.len(), 1);
        assert_eq!(&cut[tokens[0].range.clone()], "#platform");
        assert_eq!(wire(cut, &tokens, MentionFormat::Discord), "oh hi @Mara Okaor!, see é<#5>");
        // Selecting everything and typing leaves none.
        shift(&mut tokens, cut, "x");
        assert!(tokens.is_empty());
    }

    #[test]
    fn a_repeated_letter_does_not_hide_an_edit_inside_a_token() {
        let old = "@aaa";
        let mut tokens = vec![token(old, "@aaa", Kind::Person, "1")];
        shift(&mut tokens, old, "@aa");
        assert!(tokens.is_empty());
    }

    #[test]
    fn a_sigil_opens_a_completion_only_at_a_word_start() {
        let at = |text: &str| trigger(text, text.len(), &[]);
        assert_eq!(at("@"), Some(Trigger { kind: Kind::Person, start: 0, query: String::new() }));
        assert_eq!(at("look, @de"), Some(Trigger { kind: Kind::Person, start: 6, query: "de".into() }));
        assert_eq!(at("see #pla"), Some(Trigger { kind: Kind::Channel, start: 4, query: "pla".into() }));
        assert_eq!(at("line one\n@mara ok").map(|found| found.query), Some("mara ok".into()));
        assert_eq!(at("mail mara@example.com"), None);
        assert_eq!(at("issue#12"), None);
        assert_eq!(at("at @ noon"), None);
        assert_eq!(at("@mara\nnext line"), None);
        assert_eq!(at(&format!("@{}", "x".repeat(QUERY + 1))), None);
        // The caret decides, not the end of the text.
        assert_eq!(trigger("@de and more", 3, &[]).map(|found| found.query), Some("de".into()));
        // A completed mention does not open the list again.
        let text = "@Mara Okafor ok";
        assert_eq!(trigger(text, text.len(), &[token(text, "@Mara Okafor", Kind::Person, "77")]), None);
    }

    #[test]
    fn names_rank_by_where_the_typed_letters_fall() {
        assert_eq!(rank("Dev Patel", "devp", "de"), Some(0));
        assert_eq!(rank("Nadia Devlin", "ndevlin", "nd"), Some(1));
        assert_eq!(rank("Nadia Devlin", "nadia", "dev"), Some(2));
        assert_eq!(rank("Ingrid Vandeveer", "iv", "dev"), Some(3));
        assert_eq!(rank("Mara Okafor", "@mara", "dev"), None);
        assert_eq!(rank("Mara Okafor", "", ""), Some(0));
        assert_eq!(rank("Mara Okafor", "", "MARA O"), Some(0));
    }

    #[test]
    fn a_sent_message_is_edited_as_it_would_have_been_typed() {
        let mut message = Message::plain("1", "me", "hold 20 minutes, @Dev owns the switch in #ops", 0, true);
        let span = |part: &str, style: Style| {
            let start = message.text.find(part).expect("part") as u32;
            Span { start, end: start + part.len() as u32, style }
        };
        message.spans = vec![
            span("hold 20 minutes", Style::Bold),
            span("20", Style::Italic),
            span("@Dev", Style::Mention { kind: MentionKind::User, id: "8".into() }),
            span("the switch", Style::Code),
            span("#ops", Style::Mention { kind: MentionKind::Channel, id: "5".into() }),
        ];
        let (text, tokens) = source(&message);
        assert_eq!(text, "**hold _20_ minutes**, @Dev owns `the switch` in #ops");
        assert_eq!(wire(&text, &tokens, MentionFormat::Discord), "**hold _20_ minutes**, <@8> owns `the switch` in <#5>");

        // A mention that is itself bold stays inside the markers.
        let mut bold = Message::plain("2", "me", "cc @Dev", 0, true);
        bold.spans = vec![
            Span { start: 3, end: 7, style: Style::Bold },
            Span { start: 3, end: 7, style: Style::Mention { kind: MentionKind::User, id: "8".into() } },
            // A range off a character boundary or past the end is ignored, not a panic.
            Span { start: 2, end: 99, style: Style::Bold },
        ];
        let (text, tokens) = source(&bold);
        assert_eq!(text, "cc **@Dev**");
        assert_eq!(wire(&text, &tokens, MentionFormat::Discord), "cc **<@8>**");

        // Headings and subtext keep their line prefixes before any inline markup.
        let mut headed = Message::plain("3", "me", "Big title\nSub note\nSmall fine print", 0, true);
        headed.spans = vec![
            Span { start: 0, end: 9, style: Style::Heading { level: 1 } },
            Span { start: 0, end: 3, style: Style::Bold },
            Span { start: 10, end: 18, style: Style::Heading { level: 2 } },
            Span { start: 19, end: 35, style: Style::Small },
        ];
        let (text, _) = source(&headed);
        assert_eq!(text, "# **Big** title\n## Sub note\n-# Small fine print");
    }

    #[test]
    fn from_source_preserves_markdown_and_round_trips_mentions_and_emoji() {
        let raw = "> quoted line\n- item one\n```rust\nlet x = 1;\n```\nsee [docs](https://example.com) with <@8> in <#5> cc <@&3> <:ferris:7001> <a:party:7002>";
        let mut msg = Message::plain("1", "me", "quoted line\nitem one\nlet x = 1;\nsee docs with @Dev in #ops cc @core :ferris: :party:", 0, true);
        let span = |part: &str, style: Style| {
            let start = msg.text.find(part).expect("part") as u32;
            Span { start, end: start + part.len() as u32, style }
        };
        msg.spans = vec![
            span("@Dev", Style::Mention { kind: MentionKind::User, id: "8".into() }),
            span("#ops", Style::Mention { kind: MentionKind::Channel, id: "5".into() }),
            span("@core", Style::Mention { kind: MentionKind::Role, id: "3".into() }),
        ];
        let (field, tokens) = from_source(raw, &msg);
        assert!(field.contains("```rust\nlet x = 1;\n```"));
        assert!(field.contains("> quoted line"));
        assert!(field.contains("- item one"));
        assert!(field.contains("[docs](https://example.com)"));
        assert!(field.contains("@Dev") && field.contains("#ops") && field.contains("@core"));
        assert!(field.contains(":ferris:") && field.contains(":party:"));
        assert_eq!(wire(&field, &tokens, MentionFormat::Discord), raw);
    }

    #[test]
    fn source_writes_time_spans_back_as_discord_tokens_with_mention_offsets() {
        let mut msg = Message::plain("3", "me", "meet 20 April 2021 18:40 with @Dev", 0, true);
        let span = |part: &str, style: Style| {
            let start = msg.text.find(part).expect("part") as u32;
            Span { start, end: start + part.len() as u32, style }
        };
        msg.spans = vec![
            span("20 April 2021 18:40", Style::Bold),
            span("20 April 2021 18:40", Style::Time { unix: 1_618_953_630, form: 'R' }),
            span("@Dev", Style::Mention { kind: MentionKind::User, id: "8".into() }),
        ];
        let (text, tokens) = source(&msg);
        assert_eq!(text, "meet **<t:1618953630:R>** with @Dev");
        assert_eq!(wire(&text, &tokens, MentionFormat::Discord), "meet **<t:1618953630:R>** with <@8>");
    }

    #[test]
    fn caption_formatting_preserves_underline_and_spoiler_in_source() {
        let mut msg = Message::plain("c1", "me", "bold under secret", 0, true);
        msg.spans = vec![
            Span { start: 0, end: 4, style: Style::Bold },
            Span { start: 5, end: 10, style: Style::Underline },
            Span { start: 11, end: 17, style: Style::Spoiler },
        ];
        let (text, _) = source(&msg);
        assert_eq!(text, "**bold** __under__ ||secret||");
    }
}
