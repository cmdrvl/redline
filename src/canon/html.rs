//! HTML and XHTML text extraction that keeps byte positions.
//!
//! This is a scanner, not a tree builder. It finds markup boundaries the way
//! the WHATWG tokenizer does (quoted attribute values, comments, raw-text
//! elements) and hands everything else to the text scanner. A DOM parser
//! would be more forgiving of broken nesting, but it would also discard the
//! byte offsets this tool exists to preserve.

use std::ops::Range;

use super::entities;
use super::text;
use super::{Builder, Edges};

/// Elements whose start or end marks a boundary between blocks of text.
const BLOCK: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "body",
    "br",
    "caption",
    "center",
    "dd",
    "details",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "html",
    "li",
    "main",
    "menu",
    "nav",
    "ol",
    "option",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "ul",
];

/// Elements that may appear inside `<head>`. Any other start tag means the
/// author left `</head>` out and the body has begun.
const HEAD_CONTENT: &[&str] = &[
    "base", "basefont", "bgsound", "head", "link", "meta", "noframes", "noscript", "script",
    "style", "template", "title",
];

struct Tag {
    /// Offset just past the closing `>`, or the input length if unterminated.
    end: usize,
    /// Lowercased element name.
    name: String,
    closing: bool,
    self_closing: bool,
}

/// The scanner errs toward showing text. Where a browser would hide
/// something and the markup is too broken to be sure, the text is kept:
/// reporting a change in text nobody sees costs a glance, while hiding a
/// change in text somebody reads is the one failure this tool cannot have.
pub(super) fn scan(source: &str, builder: &mut Builder) {
    let bytes = source.as_bytes();
    let mut pos = text::start_offset(source, builder);
    // Inside the document head: from a `<head>` start tag that comes before
    // any body content, until something ends the head.
    let mut in_head = false;
    // Body content has been seen, so a later `<head>` tag is ignored, as a
    // browser ignores it. A fragment is cut from a body by construction.
    let mut body_started = builder.edges == Edges::Fragment;
    // Where the last search for an end tag landed, one per kind of search.
    let mut ix_header_ends = Lookahead::default();
    let mut title_ends = Lookahead::default();
    let mut head_title_ends = Lookahead::default();

    while pos < bytes.len() {
        let text_end = next_markup(bytes, pos);
        if text_end > pos {
            // Text inside the head implicitly ends it and is rendered.
            if (in_head || !body_started) && has_visible_text(source, pos..text_end) {
                in_head = false;
                body_started = true;
            }
            if !in_head {
                text::scan_range(source, pos..text_end, builder, html_replacement);
            }
            pos = text_end;
            continue;
        }

        // `pos` is at a `<` that opens markup.
        match bytes.get(pos + 1) {
            Some(b'!') => {
                if bytes[pos..].starts_with(b"<!--") {
                    pos = comment_end(bytes, pos);
                } else if bytes[pos..].starts_with(CDATA_OPEN) {
                    // XHTML shows CDATA content; an HTML parser hides it.
                    // Filings are often XHTML, so it is kept as literal text.
                    let content = pos + CDATA_OPEN.len();
                    let close = find_bytes(bytes, content, b"]]>");
                    let content_end = close.unwrap_or(bytes.len());
                    in_head = false;
                    body_started = true;
                    text::scan_range(source, content..content_end, builder, literal_replacement);
                    pos = close.map_or(bytes.len(), |at| at + 3);
                } else if let Some(at) = find_byte(bytes, pos, b'>') {
                    pos = at + 1;
                } else {
                    keep_unclosed(source, pos, builder);
                    pos = bytes.len();
                }
            }
            // A processing instruction, or `</` not followed by a letter:
            // nothing up to the next `>` is rendered (`</>` is simply
            // dropped).
            Some(b'?') => match find_byte(bytes, pos, b'>') {
                Some(at) => pos = at + 1,
                None => {
                    keep_unclosed(source, pos, builder);
                    pos = bytes.len();
                }
            },
            Some(b'/') if !bytes.get(pos + 2).is_some_and(u8::is_ascii_alphabetic) => {
                match find_byte(bytes, pos, b'>') {
                    Some(at) => pos = at + 1,
                    None => {
                        keep_unclosed(source, pos, builder);
                        pos = bytes.len();
                    }
                }
            }
            _ => {
                let tag = read_tag(source, pos);
                let tag_start = pos;
                pos = tag.end;
                let name = tag.name.as_str();

                if in_head {
                    let leaves_head = (tag.closing && name == "head")
                        || (!tag.closing && !HEAD_CONTENT.contains(&name));
                    if leaves_head {
                        in_head = false;
                        body_started = true;
                    }
                } else if !tag.closing && name == "head" && !body_started {
                    in_head = true;
                } else if !tag.closing && name != "html" && !HEAD_CONTENT.contains(&name) {
                    body_started = true;
                }

                if !in_head && BLOCK.contains(&name) {
                    builder.separator(tag_start..tag.end, true);
                }
                if tag.closing {
                    continue;
                }
                if !in_head
                    && !tag.self_closing
                    && BLOCK.contains(&name)
                    && !matches!(name, "html" | "body" | "pre" | "title")
                    && let Some(close) = empty_joiner_block(source, pos, name)
                {
                    pos = close;
                    continue;
                }

                match name {
                    // Code. Never rendered; an unclosed one runs to the end.
                    // `<script src="a.js"/>` is complete in XHTML, which is
                    // what filings are, so a self-closed one hides nothing.
                    // An HTML parser would hide what follows it; showing
                    // that text is the safe side to be wrong on.
                    "script" | "style" if !tag.self_closing => {
                        pos = end_tag(bytes, pos, name).map_or(bytes.len(), |(_, after)| after);
                    }
                    // The hidden Inline XBRL block. Unlike script and style
                    // it is an ordinary element to an HTML parser, so it is
                    // dropped only when its end tag is really there.
                    "ix:header" if !tag.self_closing => {
                        if let Some((_, after)) =
                            ix_header_ends.find(pos, |from| end_tag(bytes, from, name))
                        {
                            pos = after;
                        }
                    }
                    // Content is text with character references; markup in
                    // it is literal. The document title is not rendered on
                    // the page, so a title in the head is dropped.
                    // A title that is self-closed or never closed is treated
                    // as an ordinary tag, so it cannot hide what follows. In
                    // the head, "never closed" includes reaching `</head>` or
                    // `<body>` first: a later `</title>`, such as an inline
                    // SVG's, must not make the body part of the title.
                    "title" if !tag.self_closing => {
                        let end = if in_head {
                            head_title_ends
                                .find(pos, |from| head_title_end(bytes, from))
                                .filter(|&(at, _)| is_end_tag(bytes, at, "title"))
                        } else {
                            title_ends.find(pos, |from| end_tag(bytes, from, name))
                        };
                        if let Some((content_end, after)) = end {
                            if !in_head {
                                let content = pos..content_end;
                                text::scan_range(source, content, builder, html_replacement);
                            }
                            pos = after;
                        }
                    }
                    "textarea" => {
                        let (content_end, after) =
                            end_tag(bytes, pos, name).unwrap_or((bytes.len(), bytes.len()));
                        if !in_head {
                            text::scan_range(source, pos..content_end, builder, html_replacement);
                        }
                        pos = after;
                    }
                    // Content is literal text, references and all.
                    "xmp" => {
                        let (content_end, after) =
                            end_tag(bytes, pos, name).unwrap_or((bytes.len(), bytes.len()));
                        builder.separator(tag_start..tag.end, true);
                        text::scan_range(source, pos..content_end, builder, literal_replacement);
                        if after > content_end {
                            builder.separator(content_end..after, true);
                        }
                        pos = after;
                    }
                    // Everything after `<plaintext>` is literal text.
                    "plaintext" => {
                        builder.separator(tag_start..tag.end, true);
                        text::scan_range(source, pos..bytes.len(), builder, literal_replacement);
                        pos = bytes.len();
                    }
                    _ => {}
                }
            }
        }
    }
}

const CDATA_OPEN: &[u8] = b"<![CDATA[";

fn is_filler(ch: char) -> bool {
    matches!(ch, '\u{200b}' | '\u{2060}' | '\u{feff}')
}

fn is_joiner(ch: char) -> bool {
    matches!(ch, '\u{200c}' | '\u{200d}')
}

/// Confirm an explicit closing tag and only invisible text inside the block.
/// Inline markup may wrap the filler. Another block, raw-text content, or
/// visible text stops the lookahead, so a joiner amid real text stays intact.
fn empty_joiner_block(source: &str, mut pos: usize, name: &str) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut saw_joiner = false;
    while pos < bytes.len() {
        let end = next_markup(bytes, pos);
        while pos < end {
            let ch = source[pos..end].chars().next()?;
            if ch == '&' {
                let (decoded, after) = entities::read_reference(source, pos, end)?;
                if !decoded
                    .chars()
                    .all(|ch| ch.is_whitespace() || is_filler(ch) || is_joiner(ch))
                {
                    return None;
                }
                saw_joiner |= decoded.chars().any(is_joiner);
                pos = after;
            } else if ch.is_whitespace() || is_filler(ch) || is_joiner(ch) {
                saw_joiner |= is_joiner(ch);
                pos += ch.len_utf8();
            } else {
                return None;
            }
        }
        if pos == bytes.len() {
            return None;
        }
        if bytes[pos..].starts_with(b"<!--") {
            pos = comment_end(bytes, pos);
            continue;
        }
        let tag = read_tag(source, pos);
        let inner = tag.name.as_str();
        if tag.closing && inner == name {
            return (saw_joiner && bytes[tag.end.saturating_sub(1)] == b'>').then_some(pos);
        }
        if (BLOCK.contains(&inner) && inner != "br")
            || matches!(
                inner,
                "" | "script" | "style" | "textarea" | "xmp" | "plaintext" | "ix:header"
            )
        {
            return None;
        }
        pos = tag.end;
    }
    None
}

fn literal_replacement(source: &str, pos: usize, limit: usize) -> Option<(String, usize)> {
    let ch = source[pos..limit].chars().next()?;
    is_filler(ch).then(|| (String::new(), pos + ch.len_utf8()))
}

fn html_replacement(source: &str, pos: usize, limit: usize) -> Option<(String, usize)> {
    if source.as_bytes()[pos] == b'&' {
        let (mut decoded, end) = entities::read_reference(source, pos, limit)?;
        decoded.retain(|ch| !is_filler(ch));
        Some((decoded, end))
    } else {
        literal_replacement(source, pos, limit)
    }
}

fn has_visible_text(source: &str, range: Range<usize>) -> bool {
    let mut pos = range.start;
    while let Some(ch) = source[pos..range.end].chars().next() {
        if ch.is_whitespace() {
            pos += ch.len_utf8();
        } else if let Some((decoded, end)) = html_replacement(source, pos, range.end)
            && decoded.is_empty()
        {
            pos = end;
        } else {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::{Mode, canonicalize};

    #[test]
    fn filler_keeps_head_hidden_and_preserves_joiners() {
        let source = "<html>&#8203;<head>\u{2060}<title>hidden</title></head><p>👩&#8205;💻 می\u{200c}روم</p>";
        let doc = canonicalize(source, Mode::HtmlText, super::Edges::Document);
        assert_eq!(doc.text, "👩\u{200d}💻 می\u{200c}روم");
    }

    #[test]
    fn blank_block_discards_joiners_but_real_text_keeps_them_across_inline_tags() {
        let source = "<table><tr><td><span>&#8204;</span>&nbsp;\u{200d}</td></tr></table>\
            <p>می<span>\u{200c}</span>خواهم क्\u{200d}ष 👨<span>&#8205;</span>👩\u{200d}👧\u{200d}👦</p>";
        let doc = canonicalize(source, Mode::HtmlText, super::Edges::Document);
        assert_eq!(
            doc.text,
            "می\u{200c}خواهم क्\u{200d}ष 👨\u{200d}👩\u{200d}👧\u{200d}👦"
        );
    }
}

/// Offset of the next `<` that opens markup, at or after `from`.
///
/// A `<` opens markup only when followed by a letter, `/`, `!` or `?`.
/// Anything else (`a < b`, `<3`) is literal text.
fn next_markup(bytes: &[u8], from: usize) -> usize {
    let mut pos = from;
    while let Some(at) = find_byte(bytes, pos, b'<') {
        let opens = match bytes.get(at + 1) {
            Some(b'!' | b'?') => true,
            Some(b'/') => bytes.get(at + 2).is_some(),
            Some(byte) => byte.is_ascii_alphabetic(),
            None => false,
        };
        if opens {
            return at;
        }
        pos = at + 1;
    }
    bytes.len()
}

fn find_byte(bytes: &[u8], from: usize, needle: u8) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|&byte| byte == needle)
        .map(|offset| from + offset)
}

fn find_bytes(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// Offset just past the end of the comment that starts at `pos`. A comment
/// ends at `-->` or at `--!>`, whichever comes first.
fn comment_end(bytes: &[u8], pos: usize) -> usize {
    let body = pos + 4;
    // `<!-->` and `<!--->` are complete, empty comments.
    if bytes.get(body) == Some(&b'>') {
        return body + 1;
    }
    if bytes.get(body..body + 2) == Some(b"->") {
        return body + 2;
    }
    let mut at = body;
    while let Some(dashes) = find_bytes(bytes, at, b"--") {
        match bytes.get(dashes + 2..) {
            Some([b'>', ..]) => return dashes + 3,
            Some([b'!', b'>', ..]) => return dashes + 4,
            _ => at = dashes + 1,
        }
    }
    bytes.len()
}

/// Read the start or end tag beginning at `source[pos]`.
fn read_tag(source: &str, pos: usize) -> Tag {
    let bytes = source.as_bytes();
    let mut cursor = pos + 1;
    let closing = bytes.get(cursor) == Some(&b'/');
    if closing {
        cursor += 1;
    }
    let name_start = cursor;
    while bytes
        .get(cursor)
        .is_some_and(|byte| !byte.is_ascii_whitespace() && !matches!(byte, b'/' | b'>'))
    {
        cursor += 1;
    }
    let name = source[name_start..cursor].to_ascii_lowercase();

    let mut self_closing = false;
    loop {
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        match bytes.get(cursor) {
            None => break,
            Some(b'>') => {
                cursor += 1;
                break;
            }
            Some(b'/') => {
                self_closing = bytes.get(cursor + 1) == Some(&b'>');
                cursor += 1;
                continue;
            }
            Some(_) => {}
        }
        // Attribute name. A leading `=` belongs to the name, per the standard.
        cursor += 1;
        while bytes
            .get(cursor)
            .is_some_and(|byte| !byte.is_ascii_whitespace() && !matches!(byte, b'/' | b'>' | b'='))
        {
            cursor += 1;
        }
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'=') {
            continue;
        }
        cursor += 1;
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        match bytes.get(cursor) {
            Some(&quote @ (b'"' | b'\'')) => {
                cursor = find_byte(bytes, cursor + 1, quote).map_or(bytes.len(), |at| at + 1);
            }
            _ => {
                while bytes
                    .get(cursor)
                    .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'>')
                {
                    cursor += 1;
                }
            }
        }
    }

    Tag {
        end: cursor,
        name,
        closing,
        self_closing,
    }
}

/// Markup that opens at `pos` and is never closed. A browser hides everything
/// after it. It is broken, so the text is kept and diffed.
fn keep_unclosed(source: &str, pos: usize, builder: &mut Builder) {
    text::scan_range(source, pos..source.len(), builder, html_replacement);
}

/// Remembers where a forward search landed. The scanner only moves forward, so
/// a later search that starts at or before that place must land there too.
/// Without this, a document that repeats an unclosed tag thousands of times
/// searches to the end of the input once per tag.
#[derive(Default)]
struct Lookahead {
    last: Option<Option<(usize, usize)>>,
}

impl Lookahead {
    /// `search(from)` returns the first match at or after `from`.
    fn find(
        &mut self,
        from: usize,
        search: impl FnOnce(usize) -> Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        match self.last {
            Some(None) => None,
            Some(Some((at, after))) if from <= at => Some((at, after)),
            _ => {
                let found = search(from);
                self.last = Some(found);
                found
            }
        }
    }
}

/// True when the `<` at `at` starts the tag `</name`.
fn is_end_tag(bytes: &[u8], at: usize, name: &str) -> bool {
    bytes.get(at + 1) == Some(&b'/') && names_tag(bytes, at + 2, name)
}

/// True when the tag name at `start` is `name`.
fn names_tag(bytes: &[u8], start: usize, name: &str) -> bool {
    bytes
        .get(start..start + name.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(name.as_bytes()))
        && bytes
            .get(start + name.len())
            .is_none_or(|byte| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>'))
}

/// The first tag at or after `from` that matches, as the offset where it
/// starts and the offset just past it.
fn find_tag(bytes: &[u8], from: usize, matches: impl Fn(usize) -> bool) -> Option<(usize, usize)> {
    let mut pos = from;
    while let Some(at) = find_byte(bytes, pos, b'<') {
        if matches(at) {
            let after = find_byte(bytes, at, b'>').map_or(bytes.len(), |end| end + 1);
            return Some((at, after));
        }
        pos = at + 1;
    }
    None
}

/// The end tag that closes the raw-content element `name`, whose content
/// starts at `from`. `None` if the element is never closed.
fn end_tag(bytes: &[u8], from: usize, name: &str) -> Option<(usize, usize)> {
    find_tag(bytes, from, |at| is_end_tag(bytes, at, name))
}

/// What comes first after a title in the head: its end tag, or a sign that
/// the head is over and the title was never closed.
fn head_title_end(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    find_tag(bytes, from, |at| {
        is_end_tag(bytes, at, "title")
            || is_end_tag(bytes, at, "head")
            || names_tag(bytes, at + 1, "body")
    })
}
