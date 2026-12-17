use std::borrow::Cow;

use serde_json::{Map, Value, json};

use crate::rich_text_inline::parse_inline;

/// Converts Slack `mrkdwn` text (including fenced code blocks, quotes, lists,
/// inline code, emphasis, mentions, links, and emoji) into Slack's `rich_text`
/// Block Kit representation expected by `drafts.create` and `drafts.update`.
pub(crate) fn text_to_rich_text_blocks(text: &str) -> Value {
    let normalized = normalize_line_endings(text);
    let mut elements = Vec::new();
    let mut remaining = normalized.as_ref();

    while let Some((start, fence_len)) = find_backtick_run(remaining, 3) {
        let before = &remaining[..start];
        let at_line_start = start == 0 || remaining.as_bytes()[start - 1] == b'\n';
        let after_open = &remaining[start + fence_len..];
        let code_body = match after_open.find('\n') {
            Some(nl) if at_line_start && is_fence_info_tag(&after_open[..nl]) => {
                &after_open[nl + 1..]
            }
            _ => after_open,
        };
        if let Some((end, close_len)) = find_backtick_run(code_body, fence_len) {
            push_mrkdwn_blocks(&mut elements, before);
            let code = code_body[..end].trim_end_matches('\n');
            if !code.is_empty() {
                elements.push(json!({
                    "type": "rich_text_preformatted",
                    "elements": [{ "type": "text", "text": code }]
                }));
            }
            remaining = &code_body[end + close_len..];
            if let Some(stripped) = remaining.strip_prefix('\n') {
                remaining = stripped;
            }
        } else {
            // Unclosed fence: treat remainder as normal mrkdwn text.
            push_mrkdwn_blocks(&mut elements, remaining);
            remaining = "";
            break;
        }
    }

    push_mrkdwn_blocks(&mut elements, remaining);
    if elements.is_empty() {
        elements.push(json!({
            "type": "rich_text_section",
            "elements": [{ "type": "text", "text": normalized.as_ref() }]
        }));
    }

    json!([{ "type": "rich_text", "elements": elements }])
}

fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn find_backtick_run(text: &str, min_len: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start >= min_len {
                return Some((start, i - start));
            }
        } else {
            i += 1;
        }
    }
    None
}

fn is_fence_info_tag(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(first) = trimmed.bytes().next() else {
        return true;
    };
    first.is_ascii_alphabetic()
        && trimmed
            .bytes()
            .skip(1)
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'#' | b'.'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListStyle {
    Bullet,
    Ordered,
}

impl ListStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bullet => "bullet",
            Self::Ordered => "ordered",
        }
    }
}

enum LineKind<'a> {
    Quote(&'a str),
    List {
        style: ListStyle,
        indent: usize,
        start: usize,
        body: &'a str,
    },
    Text(&'a str),
}

enum PendingBlock<'a> {
    None,
    Paragraph(Vec<&'a str>),
    Quote(Vec<&'a str>),
    List {
        style: ListStyle,
        indent: usize,
        offset: usize,
        items: Vec<&'a str>,
    },
}

fn push_mrkdwn_blocks(elements: &mut Vec<Value>, chunk: &str) {
    let trimmed = chunk.trim_matches('\n');
    if trimmed.is_empty() {
        return;
    }
    let mut pending = PendingBlock::None;
    for line in trimmed.split('\n') {
        match classify_line(line) {
            LineKind::Quote(body) => match &mut pending {
                PendingBlock::Quote(lines) => lines.push(body),
                _ => {
                    flush_block(elements, pending);
                    pending = PendingBlock::Quote(vec![body]);
                }
            },
            LineKind::List {
                style,
                indent,
                start,
                body,
            } => match &mut pending {
                PendingBlock::List {
                    style: ps,
                    indent: pi,
                    items,
                    ..
                } if *ps == style && *pi == indent => items.push(body),
                _ => {
                    flush_block(elements, pending);
                    pending = PendingBlock::List {
                        style,
                        indent,
                        offset: if style == ListStyle::Ordered {
                            start.saturating_sub(1)
                        } else {
                            0
                        },
                        items: vec![body],
                    };
                }
            },
            LineKind::Text(text) => match &mut pending {
                PendingBlock::Paragraph(lines) => lines.push(text),
                _ => {
                    flush_block(elements, pending);
                    pending = PendingBlock::Paragraph(vec![text]);
                }
            },
        }
    }
    flush_block(elements, pending);
}

fn flush_block(elements: &mut Vec<Value>, pending: PendingBlock<'_>) {
    match pending {
        PendingBlock::None => {}
        PendingBlock::Paragraph(lines) => push_text_block(elements, "rich_text_section", &lines),
        PendingBlock::Quote(lines) => push_text_block(elements, "rich_text_quote", &lines),
        PendingBlock::List {
            style,
            indent,
            offset,
            items,
        } => {
            let sections: Vec<Value> = items
                .into_iter()
                .map(|item| json!({ "type": "rich_text_section", "elements": parse_inline(item) }))
                .collect();
            let mut obj = Map::new();
            obj.insert("type".into(), json!("rich_text_list"));
            obj.insert("style".into(), json!(style.as_str()));
            obj.insert("indent".into(), json!(indent));
            if style == ListStyle::Ordered && offset > 0 {
                obj.insert("offset".into(), json!(offset));
            }
            obj.insert("elements".into(), Value::Array(sections));
            elements.push(Value::Object(obj));
        }
    }
}

fn push_text_block(elements: &mut Vec<Value>, block_type: &str, lines: &[&str]) {
    let joined = lines.join("\n");
    let trimmed = joined.trim_matches('\n');
    if !trimmed.is_empty() {
        elements.push(json!({
            "type": block_type,
            "elements": parse_inline(trimmed)
        }));
    }
}

fn classify_line(line: &str) -> LineKind<'_> {
    if let Some(rest) = line.strip_prefix("> ").or_else(|| line.strip_prefix(">\t")) {
        return LineKind::Quote(rest);
    }
    if line == ">" {
        return LineKind::Quote("");
    }
    let (indent, rest) = strip_indent(line);
    if let Some(body) = strip_bullet_marker(rest)
        && !body.is_empty()
    {
        return LineKind::List {
            style: ListStyle::Bullet,
            indent,
            start: 1,
            body,
        };
    }
    if let Some((start, body)) = strip_ordered_marker(rest)
        && !body.is_empty()
    {
        return LineKind::List {
            style: ListStyle::Ordered,
            indent,
            start,
            body,
        };
    }
    LineKind::Text(line)
}

fn strip_indent(line: &str) -> (usize, &str) {
    let mut spaces = 0usize;
    let mut idx = 0usize;
    for (i, ch) in line.char_indices() {
        match ch {
            ' ' => spaces += 1,
            '\t' => spaces += 2,
            _ => break,
        }
        idx = i + ch.len_utf8();
    }
    (spaces / 2, &line[idx..])
}

fn strip_bullet_marker(rest: &str) -> Option<&str> {
    for prefix in ["- ", "-\t", "* ", "*\t", "• ", "•\t"] {
        if let Some(body) = rest.strip_prefix(prefix) {
            return Some(body);
        }
    }
    None
}

fn strip_ordered_marker(rest: &str) -> Option<(usize, &str)> {
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 || digits_len > 6 {
        return None;
    }
    let after = &rest[digits_len..];
    let body = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(".\t"))?;
    let start = rest[..digits_len].parse::<usize>().ok()?.max(1);
    Some((start, body))
}
