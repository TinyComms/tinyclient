//! Discord draft formatting. The markers stay in the text, so the caret's byte offsets do not
//! move when the field paints them. Shortcuts and the selection bar share [`apply`]; a pasted
//! http(s) address over a selection becomes a masked link ([`mask_link`]).
//!
//! What is bold, code, or a spoiler follows the same delimiter rules as the Discord adapter's
//! inline reader. Markers are recorded beside the words they wrap, and a later pass flattens
//! the overlaps into the ranges the field paints.

use protocol::Network;
use std::ops::Range;

/// One formatting action. Italic inserts `*`. A typed `_word_` still counts as italic when the
/// caret is inside it, so the same shortcut can take it off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::gui) enum Kind {
    Bold,
    Italic,
    Underline,
    Strike,
    Link,
    BulletList,
    OrderedList,
    Quote,
    Code,
    CodeBlock,
    Spoiler,
}

/// Which formatting actions are active at the current caret or selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::gui) struct Active {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub link: bool,
    pub bullet_list: bool,
    pub ordered_list: bool,
    pub quote: bool,
    pub code: bool,
    pub code_block: bool,
    pub spoiler: bool,
}

impl Active {
    pub(in crate::gui) fn is_on(&self, kind: Kind) -> bool {
        match kind {
            Kind::Bold => self.bold,
            Kind::Italic => self.italic,
            Kind::Underline => self.underline,
            Kind::Strike => self.strike,
            Kind::Link => self.link,
            Kind::BulletList => self.bullet_list,
            Kind::OrderedList => self.ordered_list,
            Kind::Quote => self.quote,
            Kind::Code => self.code,
            Kind::CodeBlock => self.code_block,
            Kind::Spoiler => self.spoiler,
        }
    }
}

/// Whether `network` supports formatting `kind` in its outgoing messages.
pub(in crate::gui) fn supports(network: Network, kind: Kind) -> bool {
    match network {
        Network::Messages => false,
        Network::Discord | Network::Fluxer | Network::Tiny => true,
        Network::Slack => !matches!(kind, Kind::Spoiler),
        Network::Telegram => !matches!(kind, Kind::BulletList | Kind::OrderedList),
        Network::Teams => !matches!(kind, Kind::Underline | Kind::Spoiler),
        // Mattermost writes markdown, and in its dialect `__x__` is bold and `||` is nothing,
        // so underline and spoiler have no markers to bind to.
        Network::Mattermost => !matches!(kind, Kind::Underline | Kind::Spoiler),
        Network::Signal => matches!(
            kind,
            Kind::Bold | Kind::Italic | Kind::Strike | Kind::Code | Kind::Spoiler
        ),
    }
}

/// Whether `network` supports any composer formatting at all.
pub(in crate::gui) fn supports_any(network: Network) -> bool {
    !matches!(network, Network::Messages)
}

/// Toolbar button metadata for one formatting action.
#[derive(Clone, Copy, Debug)]
pub(in crate::gui) struct ButtonSpec {
    pub kind: Kind,
    pub id: &'static str,
    pub icon: &'static str,
    pub name: &'static str,
    pub shortcut: &'static str,
}

/// Visual groups of formatting buttons, separated by subtle vertical dividers.
pub(in crate::gui) const TOOLBAR_GROUPS: &[&[ButtonSpec]] = &[
    &[
        ButtonSpec { kind: Kind::Bold, id: "format-bold", icon: "icons/bold.svg", name: "Bold", shortcut: "⌘B" },
        ButtonSpec { kind: Kind::Italic, id: "format-italic", icon: "icons/italic.svg", name: "Italic", shortcut: "⌘I" },
        ButtonSpec { kind: Kind::Underline, id: "format-underline", icon: "icons/underline.svg", name: "Underline", shortcut: "⌘U" },
        ButtonSpec { kind: Kind::Strike, id: "format-strike", icon: "icons/strikethrough.svg", name: "Strikethrough", shortcut: "⌘⇧X" },
    ],
    &[
        ButtonSpec { kind: Kind::Link, id: "format-link", icon: "icons/link.svg", name: "Link", shortcut: "⌘⇧U" },
    ],
    &[
        ButtonSpec { kind: Kind::BulletList, id: "format-bullet-list", icon: "icons/list.svg", name: "Bulleted list", shortcut: "⌘⇧8" },
        ButtonSpec { kind: Kind::OrderedList, id: "format-ordered-list", icon: "icons/list-ordered.svg", name: "Numbered list", shortcut: "⌘⇧7" },
        ButtonSpec { kind: Kind::Quote, id: "format-quote", icon: "icons/text-quote.svg", name: "Quote", shortcut: "⌘⇧Q" },
    ],
    &[
        ButtonSpec { kind: Kind::Code, id: "format-code", icon: "icons/code.svg", name: "Inline code", shortcut: "⌘⇧E" },
        ButtonSpec { kind: Kind::CodeBlock, id: "format-code-block", icon: "icons/square-code.svg", name: "Code block", shortcut: "⌥⌘C" },
    ],
    &[
        ButtonSpec { kind: Kind::Spoiler, id: "format-spoiler", icon: "icons/eye-off.svg", name: "Spoiler", shortcut: "⌘⇧P" },
    ],
];

/// Non-empty button groups supported by `network`.
pub(in crate::gui) fn toolbar_groups(network: Network) -> Vec<Vec<ButtonSpec>> {
    TOOLBAR_GROUPS
        .iter()
        .map(|group| {
            group
                .iter()
                .copied()
                .filter(|spec| supports(network, spec.kind))
                .collect::<Vec<_>>()
        })
        .filter(|group| !group.is_empty())
        .collect()
}

/// How a slice of the draft is drawn. A marker slice is only dimmed. The other flags stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::gui) struct Look {
    pub range: Range<usize>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    pub spoiler: bool,
    pub link: bool,
    pub quote: bool,
    pub marker: bool,
}

impl Look {
    fn plain(range: Range<usize>) -> Look {
        Look {
            range,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            code: false,
            spoiler: false,
            link: false,
            quote: false,
            marker: false,
        }
    }

    fn styled(&self) -> bool {
        self.bold
            || self.italic
            || self.underline
            || self.strike
            || self.code
            || self.spoiler
            || self.link
            || self.quote
            || self.marker
    }
}

/// The marker each shortcut inserts. Kept next to the mention rebuilder, which only knows the
/// four styles a received message can hand back.
pub(in crate::gui) fn discord_markers() -> &'static [(&'static str, &'static str)] {
    &[
        ("bold", "**"),
        ("italic", "*"),
        ("underline", "__"),
        ("strike", "~~"),
        ("code", "`"),
        ("spoiler", "||"),
        ("quote", "> "),
    ]
}

/// A hard line that itself opens a quote. `>>> ` quotes the rest of the draft too;
/// [`line_quoted`] is that wider check.
pub(in crate::gui) fn quote_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("> ") || trimmed.starts_with(">>> ")
}

/// Whether the hard line that begins at `at` is quoted, including the lines under a `>>> `.
pub(in crate::gui) fn line_quoted(text: &str, at: usize) -> bool {
    let mut quoting = false;
    let mut start = 0usize;
    for line in text.split('\n') {
        if at == start {
            return quoting || quote_line(line);
        }
        if !quoting && line.trim_start().starts_with(">>> ") {
            quoting = true;
        }
        start += line.len() + 1;
        if start > text.len() {
            break;
        }
    }
    false
}

/// Wraps `selection`, or takes the same wrapping off. The returned range is what should stay
/// selected: the inside of a new pair, or the words after a pair comes off.
pub(in crate::gui) fn apply(
    text: &str,
    selection: Range<usize>,
    kind: Kind,
) -> (String, Range<usize>) {
    let sel = snap(text, selection);
    match kind {
        Kind::Quote => return apply_quote(text, sel),
        Kind::BulletList => return apply_bullet_list(text, sel),
        Kind::OrderedList => return apply_ordered_list(text, sel),
        Kind::CodeBlock => return apply_code_block(text, sel),
        Kind::Link => return apply_link(text, sel),
        _ => {}
    }
    let pairs = pairs_in(text);
    if let Some(pair) = covering(&pairs, kind, &sel) {
        return unwrap(text, &pair, &sel);
    }
    if kind == Kind::Code && inside_fence(&pairs, &sel) {
        return (text.to_owned(), sel);
    }
    // An empty `**|**` is bold, not a place to drop a single star. The same for `__|__`.
    if sel.is_empty()
        && pairs
            .iter()
            .any(|pair| pair.kind != kind && pair.inner.is_empty() && pair.open.end == sel.start)
    {
        return (text.to_owned(), sel);
    }
    wrap(text, &sel, kind)
}

/// Which formatting actions are active at `selection` (or caret when empty).
pub(in crate::gui) fn active(text: &str, selection: Range<usize>) -> Active {
    let sel = snap(text, selection);
    let (_, pairs) = analyze(text);
    let encloses = |pair: &Pair| -> bool {
        if sel.is_empty() {
            pair.open.start < sel.start && sel.start < pair.close.end
        } else {
            pair.open.start <= sel.start && sel.end <= pair.close.end
        }
    };
    let mut out = Active::default();
    for pair in &pairs {
        if !encloses(pair) {
            continue;
        }
        if pair.fence {
            out.code_block = true;
            continue;
        }
        match pair.kind {
            Kind::Bold => out.bold = true,
            Kind::Italic => out.italic = true,
            Kind::Underline => out.underline = true,
            Kind::Strike => out.strike = true,
            Kind::Link => out.link = true,
            Kind::Code => out.code = true,
            Kind::Spoiler => out.spoiler = true,
            Kind::Quote | Kind::BulletList | Kind::OrderedList | Kind::CodeBlock => {}
        }
    }
    if !out.code_block && !text.is_empty() {
        let (span_start, span_end) = line_span(text, &sel);
        let mut all_quote = true;
        let mut all_bullet = true;
        let mut all_ordered = true;
        let mut any_line = false;
        let mut at = span_start;
        for line in text[span_start..span_end].split('\n') {
            any_line = true;
            if !line_quoted(text, at) {
                all_quote = false;
            }
            if bullet_prefix_len(line) == 0 {
                all_bullet = false;
            }
            if ordered_prefix(line).is_none() {
                all_ordered = false;
            }
            at += line.len() + 1;
        }
        if any_line {
            out.quote = all_quote;
            out.bullet_list = all_bullet;
            out.ordered_list = all_ordered;
        }
    }
    out
}

/// `[label](url)` when `url` is an http(s) address and the selection is not empty.
pub(in crate::gui) fn mask_link(
    text: &str,
    selection: Range<usize>,
    url: &str,
) -> Option<(String, Range<usize>)> {
    let sel = snap(text, selection);
    if sel.is_empty() {
        return None;
    }
    let url = url.trim();
    if url.is_empty() || url.contains(char::is_whitespace) || url.contains(')') {
        return None;
    }
    let https = url.starts_with("https://") && url.len() > "https://".len();
    let http = url.starts_with("http://") && url.len() > "http://".len();
    if !https && !http {
        return None;
    }
    let label = &text[sel.clone()];
    let wrapped = format!("[{label}]({url})");
    let mut next = String::with_capacity(text.len() - label.len() + wrapped.len());
    next.push_str(&text[..sel.start]);
    next.push_str(&wrapped);
    next.push_str(&text[sel.end..]);
    let start = sel.start + 1;
    Some((next, start..start + label.len()))
}

/// Non-overlapping styled slices of `text`. Plain words are left out.
pub(in crate::gui) fn paint(text: &str) -> Vec<Look> {
    let (hits, _) = analyze(text);
    flatten(&hits, text.len())
}

/// The lab driver. A build without these checks never reaches it, so the window stays open
/// and the scenario fails.
pub(in crate::gui) fn prove() -> Result<(), &'static str> {
    let markers = discord_markers();
    if markers
        .iter()
        .find(|(name, _)| *name == "bold")
        .map(|(_, mark)| *mark)
        != Some("**")
    {
        return Err("bold is not wrapped in **");
    }
    if markers
        .iter()
        .find(|(name, _)| *name == "spoiler")
        .map(|(_, mark)| *mark)
        != Some("||")
    {
        return Err("a spoiler is not wrapped in ||");
    }
    let (bold, inner) = apply("hi", 0..2, Kind::Bold);
    if bold != "**hi**" || inner != (2..4) {
        return Err("bold did not wrap the selection");
    }
    let (back, _) = apply(&bold, inner, Kind::Bold);
    if back != "hi" {
        return Err("bold did not come back off");
    }
    let (fenced, code) = apply("alpha\nbeta", 0..10, Kind::Code);
    if fenced != "```\nalpha\nbeta\n```" || code != (4..14) {
        return Err("a newline did not become a code fence");
    }
    if apply(&fenced, code, Kind::Code).0 != "alpha\nbeta" {
        return Err("the fence did not come back off");
    }
    let looks = paint("**hi** `x` ||s||");
    if !looks.iter().any(|look| look.bold && !look.marker) {
        return Err("bold words are not bold");
    }
    if !looks.iter().any(|look| look.code && !look.marker) {
        return Err("inline code is not code");
    }
    if !looks.iter().any(|look| look.spoiler && !look.marker) {
        return Err("a spoiler is not marked");
    }
    if !looks.iter().any(|look| look.marker) {
        return Err("the markers are not kept to be dimmed");
    }
    match mask_link("hello", 0..5, "https://example.com") {
        Some((linked, _)) if linked == "[hello](https://example.com)" => {}
        _ => return Err("a url pasted over a selection did not become [text](url)"),
    }
    if mask_link("hello", 0..0, "https://example.com").is_some() {
        return Err("an empty selection became a link");
    }
    Ok(())
}

/// The lab's composer-format-toolbar driver. Verifies the always-visible grouped formatting
/// toolbar's full markdown action set, empty-caret editing, active-state detection, and
/// per-network capability filtering.
pub(in crate::gui) fn prove_toolbar() -> Result<(), &'static str> {
    let discord: Vec<Kind> = toolbar_groups(Network::Discord)
        .into_iter()
        .flatten()
        .map(|b| b.kind)
        .collect();
    if discord.len() != 11 {
        return Err("Discord toolbar does not expose all 11 formatting controls");
    }
    if !toolbar_groups(Network::Messages).is_empty() {
        return Err("Messages unexpectedly exposed formatting controls");
    }
    if supports(Network::Slack, Kind::Spoiler) || !supports(Network::Slack, Kind::BulletList) {
        return Err("Slack toolbar did not filter to supported styles");
    }
    if supports(Network::Telegram, Kind::BulletList) || !supports(Network::Telegram, Kind::Spoiler) {
        return Err("Telegram toolbar did not filter to supported styles");
    }
    if supports(Network::Teams, Kind::Underline) || supports(Network::Teams, Kind::Spoiler) {
        return Err("Teams toolbar did not filter out unsupported styles");
    }
    if supports(Network::Mattermost, Kind::Underline) || supports(Network::Mattermost, Kind::Spoiler) {
        return Err("Mattermost toolbar did not filter out unsupported styles");
    }
    let mattermost_count: usize = toolbar_groups(Network::Mattermost).iter().map(Vec::len).sum();
    if mattermost_count != 9 {
        return Err("Mattermost toolbar did not filter to its 9 supported styles");
    }
    let signal_count: usize = toolbar_groups(Network::Signal).iter().map(Vec::len).sum();
    if signal_count != 5 {
        return Err("Signal toolbar did not filter to its 5 supported styles");
    }
    let (block, sel) = apply("", 0..0, Kind::CodeBlock);
    if block != "```\n\n```" || !active(&block, sel.clone()).code_block {
        return Err("code block did not insert at an empty caret or report active");
    }
    let (link, sel) = apply("", 0..0, Kind::Link);
    if link != "[text](https://)" || !active(&link, sel).link {
        return Err("link did not insert at an empty caret or report active");
    }
    let (list, sel) = apply("one\ntwo", 0..7, Kind::BulletList);
    if list != "- one\n- two" || !active(&list, sel.clone()).bullet_list {
        return Err("bullet list did not toggle or report active");
    }
    let (ordered, sel) = apply(&list, sel, Kind::OrderedList);
    if ordered != "1. one\n2. two" || !active(&ordered, sel).ordered_list {
        return Err("ordered list did not convert bullet list or report active");
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Pair {
    kind: Kind,
    fence: bool,
    open: Range<usize>,
    close: Range<usize>,
    inner: Range<usize>,
}

#[derive(Clone, Copy, Debug)]
enum Style {
    Bold,
    Italic,
    Underline,
    Strike,
    Code,
    Spoiler,
    Link,
    Quote,
    Marker,
}

struct Hit {
    range: Range<usize>,
    style: Style,
}

fn snap(text: &str, range: Range<usize>) -> Range<usize> {
    let end = boundary(text, range.end);
    let start = boundary(text, range.start.min(end));
    start..end
}

fn boundary(text: &str, mut at: usize) -> usize {
    if at > text.len() {
        at = text.len();
    }
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn wrap_marker(kind: Kind) -> &'static str {
    match kind {
        Kind::Bold => "**",
        Kind::Italic => "*",
        Kind::Underline => "__",
        Kind::Strike => "~~",
        Kind::Code => "`",
        Kind::Spoiler => "||",
        Kind::Quote => "> ",
        Kind::BulletList => "- ",
        Kind::OrderedList => "1. ",
        Kind::CodeBlock => "```",
        Kind::Link => "",
    }
}

fn wrap(text: &str, sel: &Range<usize>, kind: Kind) -> (String, Range<usize>) {
    let (open, close) = if kind == Kind::Code && text[sel.clone()].contains('\n') {
        ("```\n", "\n```")
    } else {
        let mark = wrap_marker(kind);
        (mark, mark)
    };
    let inner = &text[sel.clone()];
    let mut next = String::with_capacity(text.len() + open.len() + close.len());
    next.push_str(&text[..sel.start]);
    next.push_str(open);
    next.push_str(inner);
    next.push_str(close);
    next.push_str(&text[sel.end..]);
    let start = sel.start + open.len();
    (next, start..start + inner.len())
}

fn unwrap(text: &str, pair: &Pair, sel: &Range<usize>) -> (String, Range<usize>) {
    let mut next = String::with_capacity(text.len());
    next.push_str(&text[..pair.open.start]);
    next.push_str(&text[pair.open.end..pair.close.start]);
    next.push_str(&text[pair.close.end..]);
    let map = |point: usize| -> usize {
        let open_len = pair.open.end - pair.open.start;
        let close_len = pair.close.end - pair.close.start;
        if point >= pair.close.end {
            point - open_len - close_len
        } else if point >= pair.close.start {
            pair.open.start + (pair.close.start - pair.open.end)
        } else if point >= pair.open.end {
            pair.open.start + (point - pair.open.end)
        } else if point > pair.open.start {
            pair.open.start
        } else {
            point
        }
    };
    let start = map(sel.start);
    let end = map(sel.end);
    (next, start.min(end)..start.max(end))
}

fn covering(pairs: &[Pair], kind: Kind, sel: &Range<usize>) -> Option<Pair> {
    let mut best: Option<Pair> = None;
    for pair in pairs.iter().filter(|pair| pair.kind == kind) {
        let hit = if sel.is_empty() {
            pair.open.start < sel.start && sel.start < pair.close.end
        } else {
            pair.inner == *sel || (pair.open.start..pair.close.end) == *sel
        };
        if !hit {
            continue;
        }
        let span = pair.close.end - pair.open.start;
        let tighter = best
            .as_ref()
            .is_none_or(|kept| span < kept.close.end - kept.open.start);
        if tighter {
            best = Some(pair.clone());
        }
    }
    best
}

fn inside_fence(pairs: &[Pair], sel: &Range<usize>) -> bool {
    pairs
        .iter()
        .any(|pair| pair.fence && sel.start >= pair.open.start && sel.end <= pair.close.end)
}

fn pairs_in(text: &str) -> Vec<Pair> {
    analyze(text).1
}

fn line_span(text: &str, sel: &Range<usize>) -> (usize, usize) {
    let span_start = text[..sel.start].rfind('\n').map_or(0, |at| at + 1);
    let probe = if sel.is_empty() {
        sel.start
    } else {
        sel.end.saturating_sub(1).max(sel.start)
    };
    let span_end = if probe >= text.len() {
        text.len()
    } else {
        text[probe..].find('\n').map_or(text.len(), |at| probe + at)
    };
    (span_start, span_end)
}

fn bullet_prefix_len(line: &str) -> usize {
    if line.starts_with("- ") || line.starts_with("* ") {
        2
    } else {
        0
    }
}

fn ordered_prefix(line: &str) -> Option<(usize, u32)> {
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || !line[digits..].starts_with(". ") {
        return None;
    }
    let number = line[..digits].parse::<u32>().ok()?;
    Some((digits + 2, number))
}

/// Applies per-line prefix transformations (`drop` bytes removed, `add` string prepended)
/// to the hard lines covered by `sel`, mapping `sel` cleanly into the new text.
fn rewrite_lines(
    text: &str,
    sel: Range<usize>,
    mut transform: impl FnMut(usize, &str) -> (usize, String),
) -> (String, Range<usize>) {
    let (span_start, span_end) = line_span(text, &sel);
    let block = &text[span_start..span_end];
    let lines: Vec<&str> = if block.is_empty() && span_start == span_end {
        vec![""]
    } else {
        block.split('\n').collect()
    };
    let mut next_block = String::new();
    let mut at_new = vec![0usize; block.len() + 1];
    let mut old_i = 0usize;
    let mut inserted_at: Vec<(usize, usize)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let (drop, add) = transform(index, line);
        if !add.is_empty() {
            next_block.push_str(&add);
            inserted_at.push((old_i, add.len()));
        }
        let new_start = next_block.len();
        for byte in 0..line.len() {
            at_new[old_i + byte] = if byte < drop {
                new_start
            } else {
                new_start + byte - drop
            };
        }
        next_block.push_str(&line[drop..]);
        at_new[old_i + line.len()] = next_block.len();
        old_i += line.len();
        if index + 1 < lines.len() {
            at_new[old_i] = next_block.len();
            next_block.push('\n');
            old_i += 1;
        }
    }
    if at_new.len() == block.len() + 1 && old_i == block.len() {
        at_new[block.len()] = next_block.len();
    }
    let delta = next_block.len() as isize - block.len() as isize;
    let map = |point: usize| -> usize {
        if point < span_start {
            return point;
        }
        if point > span_end {
            return (point as isize + delta) as usize;
        }
        let rel = point - span_start;
        let mut mapped = span_start + at_new.get(rel).copied().unwrap_or(next_block.len());
        let column = rel == 0 || block.as_bytes().get(rel.wrapping_sub(1)) == Some(&b'\n');
        if point == sel.start && !sel.is_empty() && column {
            if let Some((_, added)) = inserted_at.iter().find(|(at, _)| *at == rel) {
                if mapped >= span_start + *added {
                    mapped -= *added;
                }
            }
        }
        mapped
    };
    let mut next = String::with_capacity(text.len() + 16);
    next.push_str(&text[..span_start]);
    next.push_str(&next_block);
    next.push_str(&text[span_end..]);
    let start = map(sel.start).min(next.len());
    let end = map(sel.end).min(next.len());
    (next, start..end)
}

fn apply_bullet_list(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let (span_start, span_end) = line_span(text, &sel);
    let block = &text[span_start..span_end];
    let lines: Vec<&str> = if block.is_empty() && span_start == span_end {
        vec![""]
    } else {
        block.split('\n').collect()
    };
    let strip = !lines.is_empty() && lines.iter().all(|line| bullet_prefix_len(line) > 0);
    rewrite_lines(text, sel, |_, line| {
        let have_bullet = bullet_prefix_len(line);
        if strip {
            (have_bullet, String::new())
        } else if have_bullet > 0 {
            (0, String::new())
        } else if let Some((ordered_len, _)) = ordered_prefix(line) {
            (ordered_len, "- ".to_owned())
        } else {
            (0, "- ".to_owned())
        }
    })
}

fn apply_ordered_list(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let (span_start, span_end) = line_span(text, &sel);
    let block = &text[span_start..span_end];
    let lines: Vec<&str> = if block.is_empty() && span_start == span_end {
        vec![""]
    } else {
        block.split('\n').collect()
    };
    let strip = !lines.is_empty() && lines.iter().all(|line| ordered_prefix(line).is_some());
    // When turning a single line directly below an ordered list item into an ordered list,
    // continue the numbering from the preceding item.
    let start_num = if !strip && lines.len() == 1 && span_start > 0 {
        let prev_end = span_start - 1;
        let prev_start = text[..prev_end].rfind('\n').map_or(0, |at| at + 1);
        ordered_prefix(&text[prev_start..prev_end])
            .map(|(_, n)| n.saturating_add(1))
            .unwrap_or(1)
    } else {
        1
    };
    rewrite_lines(text, sel, |index, line| {
        if strip {
            let drop = ordered_prefix(line).map_or(0, |(len, _)| len);
            (drop, String::new())
        } else if let Some((ordered_len, _)) = ordered_prefix(line) {
            (ordered_len, format!("{}. ", start_num + index as u32))
        } else {
            let drop = bullet_prefix_len(line);
            (drop, format!("{}. ", start_num + index as u32))
        }
    })
}

fn apply_code_block(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let pairs = pairs_in(text);
    if let Some(fence) = pairs
        .iter()
        .find(|pair| pair.fence && sel.start >= pair.open.start && sel.end <= pair.close.end)
    {
        return unwrap(text, fence, &sel);
    }
    let need_lead_nl = sel.start > 0 && !text[..sel.start].ends_with('\n');
    let need_trail_nl = sel.end < text.len() && !text[sel.end..].starts_with('\n');
    let open = if need_lead_nl { "\n```\n" } else { "```\n" };
    let close = if need_trail_nl { "\n```\n" } else { "\n```" };
    let inner = &text[sel.clone()];
    let mut next = String::with_capacity(text.len() + open.len() + close.len());
    next.push_str(&text[..sel.start]);
    next.push_str(open);
    next.push_str(inner);
    next.push_str(close);
    next.push_str(&text[sel.end..]);
    let start = sel.start + open.len();
    (next, start..start + inner.len())
}

fn apply_link(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let pairs = pairs_in(text);
    if let Some(pair) = pairs.iter().find(|pair| {
        pair.kind == Kind::Link
            && if sel.is_empty() {
                pair.open.start < sel.start && sel.start < pair.close.end
            } else {
                pair.open.start <= sel.start && sel.end <= pair.close.end
            }
    }) {
        let label = &text[pair.inner.clone()];
        let mut next = String::with_capacity(text.len());
        next.push_str(&text[..pair.open.start]);
        next.push_str(label);
        next.push_str(&text[pair.close.end..]);
        let start = pair.open.start;
        return (next, start..start + label.len());
    }
    if sel.is_empty() {
        let mut next = String::with_capacity(text.len() + 16);
        next.push_str(&text[..sel.start]);
        next.push_str("[text](https://)");
        next.push_str(&text[sel.end..]);
        let start = sel.start + 1;
        return (next, start..start + 4);
    }
    let selected = &text[sel.clone()];
    let trimmed = selected.trim();
    let is_url = !trimmed.contains(char::is_whitespace)
        && !trimmed.contains(')')
        && ((trimmed.starts_with("https://") && trimmed.len() > "https://".len())
            || (trimmed.starts_with("http://") && trimmed.len() > "http://".len()));
    if is_url {
        let wrapped = format!("[]({trimmed})");
        let mut next = String::with_capacity(text.len() + 4);
        next.push_str(&text[..sel.start]);
        next.push_str(&wrapped);
        next.push_str(&text[sel.end..]);
        let caret = sel.start + 1;
        return (next, caret..caret);
    }
    let url_placeholder = "https://";
    let wrapped = format!("[{selected}]({url_placeholder})");
    let mut next = String::with_capacity(text.len() + url_placeholder.len() + 4);
    next.push_str(&text[..sel.start]);
    next.push_str(&wrapped);
    next.push_str(&text[sel.end..]);
    let url_start = sel.start + 1 + selected.len() + 2;
    (next, url_start..url_start + url_placeholder.len())
}

fn apply_quote(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    let span_start = text[..sel.start].rfind('\n').map_or(0, |at| at + 1);
    let probe = if sel.is_empty() {
        sel.start
    } else {
        sel.end.saturating_sub(1).max(sel.start)
    };
    let span_end = if probe >= text.len() {
        text.len()
    } else {
        text[probe..].find('\n').map_or(text.len(), |at| probe + at)
    };
    let block = &text[span_start..span_end];
    let lines: Vec<&str> = if block.is_empty() && span_start == span_end {
        vec![""]
    } else {
        block.split('\n').collect()
    };
    let quoted = |line: &str| line.starts_with("> ") || line.starts_with(">>> ");
    let strip = !lines.is_empty() && lines.iter().all(|line| quoted(line));
    let mut next_block = String::new();
    let mut at_new = vec![0usize; block.len() + 1];
    let mut old_i = 0usize;
    let mut inserted_at = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let have = if line.starts_with(">>> ") {
            4
        } else if line.starts_with("> ") {
            2
        } else {
            0
        };
        let (add, drop) = if strip {
            (0, have)
        } else if have > 0 {
            (0, 0)
        } else {
            (2, 0)
        };
        if add == 2 {
            next_block.push_str("> ");
            inserted_at.push(old_i);
        }
        let new_start = next_block.len();
        for byte in 0..line.len() {
            at_new[old_i + byte] = if byte < drop {
                new_start
            } else {
                new_start + byte - drop
            };
        }
        next_block.push_str(&line[drop..]);
        at_new[old_i + line.len()] = next_block.len();
        old_i += line.len();
        if index + 1 < lines.len() {
            at_new[old_i] = next_block.len();
            next_block.push('\n');
            old_i += 1;
        }
    }
    if at_new.len() == block.len() + 1 && old_i == block.len() {
        at_new[block.len()] = next_block.len();
    }
    let delta = next_block.len() as isize - block.len() as isize;
    let map = |point: usize| -> usize {
        if point < span_start {
            return point;
        }
        if point > span_end {
            return (point as isize + delta) as usize;
        }
        let rel = point - span_start;
        let mut mapped = span_start + at_new.get(rel).copied().unwrap_or(next_block.len());
        let column = rel == 0 || block.as_bytes().get(rel.wrapping_sub(1)) == Some(&b'\n');
        if point == sel.start
            && !sel.is_empty()
            && column
            && inserted_at.contains(&rel)
            && mapped >= span_start + 2
        {
            mapped -= 2;
        }
        mapped
    };
    let mut next = String::with_capacity(text.len() + 8);
    next.push_str(&text[..span_start]);
    next.push_str(&next_block);
    next.push_str(&text[span_end..]);
    let start = map(sel.start).min(next.len());
    let end = map(sel.end).min(next.len());
    (next, start..end)
}

fn analyze(text: &str) -> (Vec<Hit>, Vec<Pair>) {
    let mut hits = Vec::new();
    let mut pairs = Vec::new();
    let fences = fence_pairs(text);
    for fence in &fences {
        pairs.push(fence.clone());
        hits.push(Hit {
            range: fence.open.clone(),
            style: Style::Marker,
        });
        hits.push(Hit {
            range: fence.close.clone(),
            style: Style::Marker,
        });
        if fence.inner.start < fence.inner.end {
            hits.push(Hit {
                range: fence.inner.clone(),
                style: Style::Code,
            });
        }
    }
    let mut at = 0usize;
    let mut quoting = false;
    while at < text.len() {
        if let Some(fence) = fences
            .iter()
            .find(|fence| at >= fence.open.start && at < fence.close.end)
        {
            at = fence.close.end;
            quoting = false;
            continue;
        }
        let fence_at = fences
            .iter()
            .map(|fence| fence.open.start)
            .filter(|start| *start > at)
            .min();
        let newline = text[at..].find('\n').map(|index| at + index);
        let end = match (newline, fence_at) {
            (Some(line), Some(fence)) => line.min(fence),
            (Some(line), None) => line,
            (None, Some(fence)) => fence,
            (None, None) => text.len(),
        };
        if end == at {
            at += text[at..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let line = &text[at..end];
        let whole =
            newline == Some(end) || (fence_at.is_none() && end == text.len()) || newline.is_none();
        if whole {
            scan_line(text, at, end, quoting, &mut hits, &mut pairs);
            if !quoting && line.trim_start().starts_with(">>> ") {
                quoting = true;
            }
        } else {
            scan_inline(text, at, end, &mut hits, &mut pairs);
        }
        at = if newline == Some(end) { end + 1 } else { end };
    }
    (hits, pairs)
}

fn scan_line(
    text: &str,
    start: usize,
    end: usize,
    quoting: bool,
    hits: &mut Vec<Hit>,
    pairs: &mut Vec<Pair>,
) {
    let line = &text[start..end];
    let indent = line.len() - line.trim_start().len();
    let trimmed = &line[indent..];
    let quote_marker = if !quoting && trimmed.starts_with(">>> ") {
        Some(indent..indent + 4)
    } else if !quoting && trimmed.starts_with("> ") {
        Some(indent..indent + 2)
    } else {
        None
    };
    let marked = quote_marker.map(|range| (start + range.start)..(start + range.end));
    let mut body = marked.as_ref().map_or(start, |range| range.end);
    let quoted = quoting || marked.is_some();
    if let Some(range) = marked {
        hits.push(Hit {
            range,
            style: Style::Marker,
        });
    } else if !quoting {
        let list_len = bullet_prefix_len(trimmed)
            .max(ordered_prefix(trimmed).map_or(0, |(len, _)| len));
        if list_len > 0 {
            let list_start = start + indent;
            let list_end = list_start + list_len;
            hits.push(Hit {
                range: list_start..list_end,
                style: Style::Marker,
            });
            body = list_end;
        }
    }
    if quoted && body < end {
        hits.push(Hit {
            range: body..end,
            style: Style::Quote,
        });
    } else if quoting && body == end {
        // A blank line under `>>> ` is still part of the quote. Nothing to paint.
    }
    scan_inline(text, body, end, hits, pairs);
}

fn scan_inline(text: &str, from: usize, to: usize, hits: &mut Vec<Hit>, pairs: &mut Vec<Pair>) {
    const PAIRS: [(&str, Kind); 5] = [
        ("**", Kind::Bold),
        ("__", Kind::Underline),
        ("~~", Kind::Strike),
        ("||", Kind::Spoiler),
        ("``", Kind::Code),
    ];
    let mut at = from;
    while at < to {
        let rest = &text[at..to];
        let Some(first) = rest.chars().next() else {
            break;
        };
        let after_word = text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if first == '\\' {
            if let Some(escaped) = rest[1..].chars().next().filter(char::is_ascii_punctuation) {
                hits.push(Hit {
                    range: at..at + 1,
                    style: Style::Marker,
                });
                at += 1 + escaped.len_utf8();
                continue;
            }
        }
        let mut matched = false;
        for (delimiter, kind) in PAIRS {
            if !rest.starts_with(delimiter) {
                continue;
            }
            if let Some(close) = closing(text, at + delimiter.len(), to, delimiter) {
                push_pair(text, at, close, delimiter.len(), kind, hits, pairs);
                at = close + delimiter.len();
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if first == '`' {
            if let Some(close) = closing(text, at + 1, to, "`") {
                push_pair(text, at, close, 1, Kind::Code, hits, pairs);
                at = close + 1;
                continue;
            }
        }
        if (first == '*' || first == '_') && !(first == '_' && after_word) {
            let delimiter = if first == '*' { "*" } else { "_" };
            let close = closing(text, at + 1, to, delimiter).filter(|close| {
                let inner = &text[at + 1..*close];
                let follows = text
                    .get(close + 1..to)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(char::is_alphanumeric);
                !inner.starts_with(char::is_whitespace)
                    && !inner.ends_with(char::is_whitespace)
                    && !(first == '_' && follows)
            });
            if let Some(close) = close {
                push_pair(text, at, close, 1, Kind::Italic, hits, pairs);
                at = close + 1;
                continue;
            }
        }
        if first == '[' {
            if let Some((label_end, taken)) = masked(text, at, to) {
                pairs.push(Pair {
                    kind: Kind::Link,
                    fence: false,
                    open: at..at + 1,
                    close: label_end..taken,
                    inner: at + 1..label_end,
                });
                hits.push(Hit {
                    range: at..at + 1,
                    style: Style::Marker,
                });
                hits.push(Hit {
                    range: label_end..taken,
                    style: Style::Marker,
                });
                if at + 1 < label_end {
                    hits.push(Hit {
                        range: at + 1..label_end,
                        style: Style::Link,
                    });
                    scan_inline(text, at + 1, label_end, hits, pairs);
                }
                at = taken;
                continue;
            }
        }
        if first == 'h'
            && !after_word
            && (rest.starts_with("https://") || rest.starts_with("http://"))
        {
            let end = bare_link(rest);
            if end > "https://".len() {
                hits.push(Hit {
                    range: at..at + end,
                    style: Style::Link,
                });
                at += end;
                continue;
            }
        }
        at += first.len_utf8();
    }
}

fn style_for(kind: Kind) -> Style {
    match kind {
        Kind::Bold => Style::Bold,
        Kind::Italic => Style::Italic,
        Kind::Underline => Style::Underline,
        Kind::Strike => Style::Strike,
        Kind::Link => Style::Link,
        Kind::Code | Kind::CodeBlock => Style::Code,
        Kind::Spoiler => Style::Spoiler,
        Kind::Quote | Kind::BulletList | Kind::OrderedList => Style::Quote,
    }
}

fn push_pair(
    text: &str,
    open_at: usize,
    close_at: usize,
    len: usize,
    kind: Kind,
    hits: &mut Vec<Hit>,
    pairs: &mut Vec<Pair>,
) {
    let style = style_for(kind);
    let open = open_at..open_at + len;
    let close = close_at..close_at + len;
    let inner = open.end..close.start;
    pairs.push(Pair {
        kind,
        fence: false,
        open: open.clone(),
        close: close.clone(),
        inner: inner.clone(),
    });
    hits.push(Hit {
        range: open,
        style: Style::Marker,
    });
    hits.push(Hit {
        range: close,
        style: Style::Marker,
    });
    if inner.start < inner.end {
        hits.push(Hit {
            range: inner.clone(),
            style,
        });
        if kind != Kind::Code {
            scan_inline(text, inner.start, inner.end, hits, pairs);
        }
    }
}

fn closing(text: &str, from: usize, end: usize, delimiter: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = from;
    while at < end {
        if bytes.get(at) == Some(&b'\\') {
            at += 1;
            if at >= end {
                break;
            }
            at += text[at..end].chars().next().map_or(0, char::len_utf8);
            continue;
        }
        if text[at..end].starts_with(delimiter) {
            return Some(at);
        }
        at += text[at..end].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn masked(text: &str, at: usize, end: usize) -> Option<(usize, usize)> {
    let label_end = closing(text, at + 1, end, "](")?;
    if label_end <= at + 1 {
        return None;
    }
    let target_from = label_end + 2;
    if target_from > end {
        return None;
    }
    let rel = text[target_from..end].find(')')?;
    let raw = &text[target_from..target_from + rel];
    let url = raw.trim_matches(|ch| ch == '<' || ch == '>');
    let url = url.split_whitespace().next()?;
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    Some((label_end, target_from + rel + 1))
}

fn bare_link(text: &str) -> usize {
    let mut end = text
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '|'))
        .unwrap_or(text.len());
    while let Some(last) = text[..end].chars().next_back() {
        let unmatched = last == ')' && !text[..end].contains('(');
        if matches!(
            last,
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '*' | '_' | '~'
        ) || unmatched
        {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn fence_pairs(text: &str) -> Vec<Pair> {
    let mut pairs = Vec::new();
    let mut from = 0usize;
    while let Some(open_at) = find_token(text, from, "```") {
        let after = open_at + 3;
        let Some(close_at) = find_token(text, after, "```") else {
            break;
        };
        let open_end = match text[after..close_at].find('\n') {
            Some(index) => after + index + 1,
            None => after,
        };
        let close_start =
            if close_at > open_end && text.as_bytes().get(close_at - 1) == Some(&b'\n') {
                close_at - 1
            } else {
                close_at
            };
        if open_end <= close_start {
            pairs.push(Pair {
                kind: Kind::Code,
                fence: true,
                open: open_at..open_end,
                close: close_start..close_at + 3,
                inner: open_end..close_start,
            });
        }
        from = close_at + 3;
    }
    pairs
}

fn find_token(text: &str, from: usize, token: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = from;
    while at + token.len() <= bytes.len() {
        if bytes[at] == b'\\' {
            at += 1;
            at += text[at..].chars().next().map_or(0, char::len_utf8);
            continue;
        }
        if text[at..].starts_with(token) {
            return Some(at);
        }
        at += text[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn flatten(hits: &[Hit], len: usize) -> Vec<Look> {
    let mut cuts = vec![0usize, len];
    for hit in hits {
        if hit.range.start < hit.range.end && hit.range.end <= len {
            cuts.push(hit.range.start);
            cuts.push(hit.range.end);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut looks = Vec::new();
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let mut look = Look::plain(start..end);
        for hit in hits {
            if hit.range.start <= start && end <= hit.range.end {
                match hit.style {
                    Style::Bold => look.bold = true,
                    Style::Italic => look.italic = true,
                    Style::Underline => look.underline = true,
                    Style::Strike => look.strike = true,
                    Style::Code => look.code = true,
                    Style::Spoiler => look.spoiler = true,
                    Style::Link => look.link = true,
                    Style::Quote => look.quote = true,
                    Style::Marker => look.marker = true,
                }
            }
        }
        if look.marker {
            look = Look {
                range: start..end,
                marker: true,
                ..Look::plain(start..end)
            };
        }
        if look.styled() {
            looks.push(look);
        }
    }
    looks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_wraps_and_toggles() {
        let (text, sel) = apply("say hi", 4..6, Kind::Bold);
        assert_eq!(text, "say **hi**");
        assert_eq!(sel, 6..8);
        let (back, sel) = apply(&text, sel, Kind::Bold);
        assert_eq!(back, "say hi");
        assert_eq!(sel, 4..6);
    }

    #[test]
    fn empty_bold_round_trips_at_the_caret() {
        let (text, sel) = apply("hi", 2..2, Kind::Bold);
        assert_eq!((text.as_str(), sel.clone()), ("hi****", 4..4));
        let (back, sel) = apply(&text, sel, Kind::Bold);
        assert_eq!((back.as_str(), sel), ("hi", 2..2));
    }

    #[test]
    fn italic_uses_a_single_star_and_does_not_eat_bold() {
        let (text, sel) = apply("hi", 2..2, Kind::Italic);
        assert_eq!((text.as_str(), sel.clone()), ("hi**", 3..3));
        assert_eq!(apply(&text, sel, Kind::Italic).0, "hi");
        let (bold, sel) = apply("hi", 2..2, Kind::Bold);
        assert_eq!(apply(&bold, sel, Kind::Italic).0, bold);
    }

    #[test]
    fn underline_strike_spoiler_and_inline_code_toggle() {
        for (kind, mark) in [
            (Kind::Underline, "__"),
            (Kind::Strike, "~~"),
            (Kind::Spoiler, "||"),
            (Kind::Code, "`"),
        ] {
            let (text, sel) = apply("hi", 0..2, kind);
            assert_eq!(text, format!("{mark}hi{mark}"));
            assert_eq!(apply(&text, sel, kind).0, "hi");
        }
    }

    #[test]
    fn a_newline_becomes_a_fence_and_toggles_off() {
        let (text, sel) = apply("alpha\nbeta", 0..10, Kind::Code);
        assert_eq!(text, "```\nalpha\nbeta\n```");
        assert_eq!(sel, 4..14);
        let (back, sel) = apply(&text, sel, Kind::Code);
        assert_eq!(back, "alpha\nbeta");
        assert_eq!(sel, 0..10);
    }

    #[test]
    fn code_inside_a_fence_does_not_add_backticks() {
        let fenced = "```\nalpha\n```";
        assert_eq!(apply(fenced, 4..6, Kind::Code).0, fenced);
    }

    #[test]
    fn quote_toggles_and_keeps_a_caret_on_the_same_character() {
        let (text, sel) = apply("hello", 0..5, Kind::Quote);
        assert_eq!(text, "> hello");
        assert_eq!(sel, 0..7);
        assert_eq!(apply(&text, sel, Kind::Quote).0, "hello");
        let (text, sel) = apply("hello", 0..0, Kind::Quote);
        assert_eq!(text, "> hello");
        assert_eq!(sel, 2..2);
        assert_eq!(apply(&text, sel, Kind::Quote), ("hello".to_owned(), 0..0));
    }

    #[test]
    fn quote_shifts_a_middle_selection() {
        let (text, sel) = apply("hello", 1..4, Kind::Quote);
        assert_eq!(text, "> hello");
        assert_eq!(&text[sel], "ell");
    }

    #[test]
    fn mask_link_wraps_http_and_rejects_the_rest() {
        let (text, sel) = mask_link("hello", 0..5, "https://example.com").unwrap();
        assert_eq!(text, "[hello](https://example.com)");
        assert_eq!(&text[sel], "hello");
        assert!(mask_link("hello", 0..0, "https://example.com").is_none());
        assert!(mask_link("hello", 0..5, "https://example.com extra").is_none());
        assert!(mask_link("hello", 0..5, "https://exa)mple.com").is_none());
        assert!(mask_link("hello", 0..5, "note").is_none());
        assert!(mask_link("hello", 0..5, "https://").is_none());
    }

    #[test]
    fn paint_dims_markers_and_styles_the_inside() {
        let looks = paint("**hi** `x` ||s||");
        assert!(looks
            .iter()
            .any(|look| look.range == (2..4) && look.bold && !look.marker));
        assert!(looks.iter().any(|look| look.marker && look.range == (0..2)));
        assert!(looks.iter().any(|look| look.code && !look.marker));
        assert!(looks.iter().any(|look| look.spoiler && !look.marker));
    }

    #[test]
    fn underscore_inside_a_word_is_not_italic() {
        let looks = paint("a_b_c *b*");
        assert!(!looks.iter().any(|look| look.italic && look.range == (2..3)));
        assert!(looks.iter().any(|look| look.italic && !look.marker));
    }

    #[test]
    fn nested_bold_holds_italic() {
        let looks = paint("**a *b* c**");
        assert!(looks
            .iter()
            .any(|look| look.bold && look.italic && !look.marker));
    }

    #[test]
    fn a_fence_is_code_and_not_bold() {
        let looks = paint("```\n**a**\n```");
        assert!(looks
            .iter()
            .any(|look| look.code && !look.marker && look.range.contains(&5)));
        assert!(!looks.iter().any(|look| look.bold));
    }

    #[test]
    fn links_and_quotes_and_escapes() {
        let looks = paint("[hi](https://example.com) and https://example.com");
        assert!(looks
            .iter()
            .any(|look| look.link && !look.marker && look.range == (1..3)));
        assert!(looks.iter().any(|look| look.link && look.range.end > 20));
        let looks = paint("> **hi**");
        assert!(looks.iter().any(|look| look.quote && look.bold));
        assert!(quote_line("> hi") && !quote_line("hi"));
        let text = ">>> stay\nplain";
        assert!(line_quoted(text, 0) && line_quoted(text, text.find("plain").unwrap()));
        let looks = paint(r"\*not italic\*");
        assert!(!looks.iter().any(|look| look.italic));
        assert!(looks.iter().any(|look| look.marker));
    }

    #[test]
    fn markers_table_names_each_kind() {
        let names: Vec<_> = discord_markers().iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "bold",
                "italic",
                "underline",
                "strike",
                "code",
                "spoiler",
                "quote"
            ]
        );
    }

    #[test]
    fn code_block_wraps_empty_single_line_mid_line_and_toggles_off() {
        let (empty, sel) = apply("", 0..0, Kind::CodeBlock);
        assert_eq!(empty, "```\n\n```");
        assert_eq!(sel, 4..4);
        assert!(active(&empty, sel.clone()).code_block);
        let (back, sel) = apply(&empty, sel, Kind::CodeBlock);
        assert_eq!(back, "");
        assert_eq!(sel, 0..0);

        let (single, sel) = apply("let x = 1;", 0..10, Kind::CodeBlock);
        assert_eq!(single, "```\nlet x = 1;\n```");
        assert_eq!(sel, 4..14);
        assert!(active(&single, sel.clone()).code_block);
        assert!(!active(&single, sel.clone()).code);
        let (back, sel) = apply(&single, sel, Kind::CodeBlock);
        assert_eq!(back, "let x = 1;");
        assert_eq!(sel, 0..10);

        let (mid, sel) = apply("see foo bar", 4..7, Kind::CodeBlock);
        assert_eq!(mid, "see \n```\nfoo\n```\n bar");
        assert_eq!(&mid[sel], "foo");
    }

    #[test]
    fn link_inserts_wraps_text_wraps_url_and_unwraps() {
        let (empty, sel) = apply("", 0..0, Kind::Link);
        assert_eq!(empty, "[text](https://)");
        assert_eq!(&empty[sel.clone()], "text");
        assert!(active(&empty, sel.clone()).link);

        let (wrapped, sel) = apply("read docs", 5..9, Kind::Link);
        assert_eq!(wrapped, "read [docs](https://)");
        assert_eq!(&wrapped[sel.clone()], "https://");
        assert!(active(&wrapped, 6..10).link);
        let (unwrapped, sel) = apply(&wrapped, 6..10, Kind::Link);
        assert_eq!(unwrapped, "read docs");
        assert_eq!(&unwrapped[sel], "docs");

        let (from_url, sel) = apply("https://example.com", 0..19, Kind::Link);
        assert_eq!(from_url, "[](https://example.com)");
        assert_eq!(sel, 1..1);
    }

    #[test]
    fn bullet_and_ordered_lists_toggle_and_convert() {
        let (b, sel) = apply("one\ntwo", 0..7, Kind::BulletList);
        assert_eq!(b, "- one\n- two");
        assert!(active(&b, sel.clone()).bullet_list);
        assert!(!active(&b, sel.clone()).ordered_list);

        let (o, sel) = apply(&b, sel, Kind::OrderedList);
        assert_eq!(o, "1. one\n2. two");
        assert!(active(&o, sel.clone()).ordered_list);
        assert!(!active(&o, sel.clone()).bullet_list);

        let (plain, _) = apply(&o, sel, Kind::OrderedList);
        assert_eq!(plain, "one\ntwo");

        // Continuing numbering on a line below an ordered item.
        let (cont, sel) = apply("1. first\nsecond", 9..9, Kind::OrderedList);
        assert_eq!(cont, "1. first\n2. second");
        assert_eq!(sel, 12..12);

        // List markers are dimmed in paint().
        let looks = paint("- item");
        assert!(looks.iter().any(|look| look.marker && look.range == (0..2)));
    }

    #[test]
    fn active_reports_styles_at_caret_and_selection() {
        let text = "**bold** *it* `code` ||sp||";
        assert!(active(text, 3..3).bold);
        assert!(!active(text, 0..0).bold);
        assert!(active(text, 10..10).italic);
        assert!(active(text, 16..16).code);
        assert!(!active(text, 16..16).code_block);
        assert!(active(text, 23..23).spoiler);
        assert!(active("> quoted", 4..4).quote);
    }

    #[test]
    fn network_support_matches_adapter_capabilities() {
        assert!(!supports_any(Network::Messages));
        assert!(toolbar_groups(Network::Messages).is_empty());

        let discord: Vec<Kind> = toolbar_groups(Network::Discord)
            .into_iter()
            .flatten()
            .map(|b| b.kind)
            .collect();
        assert_eq!(discord.len(), 11);
        // Fluxer reads the markdown Discord reads.
        assert_eq!(toolbar_groups(Network::Fluxer).into_iter().flatten().count(), 11);

        assert!(!supports(Network::Slack, Kind::Spoiler));
        assert!(supports(Network::Slack, Kind::BulletList));
        assert!(supports(Network::Slack, Kind::CodeBlock));

        assert!(!supports(Network::Telegram, Kind::BulletList));
        assert!(!supports(Network::Telegram, Kind::OrderedList));
        assert!(supports(Network::Telegram, Kind::Spoiler));

        assert!(!supports(Network::Teams, Kind::Underline));
        assert!(!supports(Network::Teams, Kind::Spoiler));
        assert!(supports(Network::Teams, Kind::BulletList));

        // Mattermost's markdown is the composer's dialect minus underline and spoiler:
        // `__x__` is bold there and `||` is nothing.
        assert!(!supports(Network::Mattermost, Kind::Underline));
        assert!(!supports(Network::Mattermost, Kind::Spoiler));
        assert!(supports(Network::Mattermost, Kind::Bold));
        assert!(supports(Network::Mattermost, Kind::BulletList));
        let mattermost: Vec<Kind> = toolbar_groups(Network::Mattermost)
            .into_iter()
            .flatten()
            .map(|b| b.kind)
            .collect();
        assert_eq!(mattermost.len(), 9);

        let signal: Vec<Kind> = toolbar_groups(Network::Signal)
            .into_iter()
            .flatten()
            .map(|b| b.kind)
            .collect();
        assert_eq!(
            signal,
            vec![Kind::Bold, Kind::Italic, Kind::Strike, Kind::Code, Kind::Spoiler]
        );
    }
}
