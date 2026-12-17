use serde_json::{Map, Value, json};

use crate::client;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
}

impl InlineStyle {
    fn has(self, delim: char) -> bool {
        match delim {
            '*' => self.bold,
            '_' => self.italic,
            '~' => self.strike,
            _ => false,
        }
    }

    fn with(mut self, delim: char) -> Self {
        match delim {
            '*' => self.bold = true,
            '_' => self.italic = true,
            '~' => self.strike = true,
            _ => {}
        }
        self
    }

    fn with_code(mut self) -> Self {
        self.code = true;
        self
    }

    fn without_code(mut self) -> Self {
        self.code = false;
        self
    }

    fn to_value(self) -> Option<Value> {
        if !(self.bold || self.italic || self.strike || self.code) {
            return None;
        }
        let mut map = Map::new();
        for (flag, key) in [
            (self.bold, "bold"),
            (self.italic, "italic"),
            (self.strike, "strike"),
            (self.code, "code"),
        ] {
            if flag {
                map.insert(key.into(), json!(true));
            }
        }
        Some(Value::Object(map))
    }
}

pub(crate) fn parse_inline(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    parse_inline_rec(text, InlineStyle::default(), &mut out);
    out
}

fn parse_inline_rec(text: &str, style: InlineStyle, out: &mut Vec<Value>) {
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let prev = text[..i].chars().next_back();
        let ch = rest.chars().next().expect("non-empty slice");

        if ch == '`' {
            if let Some((code, len)) = match_inline_code(rest) {
                push_styled_text(out, code, style.with_code());
                i += len;
            } else {
                // Consume the whole unclosed run so e.g. "`` `x" cannot pair the second backtick.
                let run = rest.bytes().take_while(|&b| b == b'`').count();
                push_styled_text(out, &rest[..run], style);
                i += run;
            }
            continue;
        }
        if let Some((node, len)) = match_inline_token(rest, ch, prev, style) {
            out.push(node);
            i += len;
            continue;
        }
        if matches!(ch, '*' | '_' | '~') && !style.has(ch) {
            let after_open = &rest[1..];
            if can_open_emphasis(prev, after_open.chars().next(), ch)
                && let Some(close_rel) = find_closing_emphasis(after_open, ch)
            {
                parse_inline_rec(&after_open[..close_rel], style.with(ch), out);
                i += 1 + close_rel + 1;
                continue;
            }
        }

        let char_len = ch.len_utf8();
        push_styled_text(out, &rest[..char_len], style);
        i += char_len;
    }
}

fn match_inline_token(
    rest: &str,
    ch: char,
    prev: Option<char>,
    style: InlineStyle,
) -> Option<(Value, usize)> {
    match ch {
        '<' => match_angle_token(rest, style),
        'h' => match_bare_url(rest, prev, style),
        ':' => match_emoji(rest, prev),
        _ => None,
    }
}

fn push_styled_text(out: &mut Vec<Value>, s: &str, style: InlineStyle) {
    if s.is_empty() {
        return;
    }
    let style_val = style.to_value();
    if let Some(last) = out.last_mut()
        && last["type"].as_str() == Some("text")
        && last.get("style") == style_val.as_ref()
        && let Some(Value::String(existing)) = last.get_mut("text")
    {
        existing.push_str(s);
        return;
    }
    let mut node = Map::new();
    node.insert("type".into(), json!("text"));
    node.insert("text".into(), json!(s));
    if let Some(sv) = style_val {
        node.insert("style".into(), sv);
    }
    out.push(Value::Object(node));
}

fn match_inline_code(rest: &str) -> Option<(&str, usize)> {
    let bytes = rest.as_bytes();
    let run = bytes.iter().take_while(|&&b| b == b'`').count();
    if run == 0 || run > 2 {
        return None;
    }
    let mut j = run;
    while j < bytes.len() {
        if bytes[j] == b'\n' {
            return None;
        }
        if bytes[j] == b'`' {
            let start = j;
            while j < bytes.len() && bytes[j] == b'`' {
                j += 1;
            }
            if j - start == run {
                let mut content = &rest[run..start];
                if run == 2
                    && content.len() >= 2
                    && content.starts_with(' ')
                    && content.ends_with(' ')
                    && content.bytes().any(|b| b != b' ')
                {
                    content = &content[1..content.len() - 1];
                }
                return (!content.is_empty()).then_some((content, j));
            }
        } else {
            j += 1;
        }
    }
    None
}

fn match_angle_token(rest: &str, style: InlineStyle) -> Option<(Value, usize)> {
    let close = rest[1..].find('>')? + 1;
    let inner = &rest[1..close];
    if inner.is_empty() || inner.contains('\n') || inner.contains('<') {
        return None;
    }
    let (target, label) = match inner.split_once('|') {
        Some((t, l)) => (t, Some(l)),
        None => (inner, None),
    };
    let node = if let Some(id) = target.strip_prefix('@').filter(|s| client::is_user_id(s)) {
        json!({ "type": "user", "user_id": id })
    } else if let Some(id) = target
        .strip_prefix('#')
        .filter(|s| client::is_channel_id(s))
    {
        json!({ "type": "channel", "channel_id": id })
    } else if let Some(id) = target
        .strip_prefix("!subteam^")
        .filter(|s| is_usergroup_id(s))
    {
        json!({ "type": "usergroup", "usergroup_id": id })
    } else if let Some(range) = target
        .strip_prefix('!')
        .filter(|r| matches!(*r, "here" | "channel" | "everyone"))
    {
        json!({ "type": "broadcast", "range": range })
    } else if is_safe_url(target) {
        build_link_node(target, label, style)
    } else {
        return None;
    };
    Some((node, close + 1))
}

fn match_bare_url(rest: &str, prev: Option<char>, style: InlineStyle) -> Option<(Value, usize)> {
    let scheme_len = if rest.starts_with("https://") {
        "https://".len()
    } else if rest.starts_with("http://") {
        "http://".len()
    } else {
        return None;
    };
    if prev.is_some_and(|p| p.is_alphanumeric() || matches!(p, '<' | '/')) {
        return None;
    }
    let raw_len = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
        .unwrap_or(rest.len());
    let mut url = &rest[..raw_len];
    loop {
        let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        let next = strip_unbalanced_closer(trimmed);
        if next.len() == url.len() {
            break;
        }
        url = next;
    }
    (url.len() > scheme_len).then(|| (build_link_node(url, None, style), url.len()))
}

fn strip_unbalanced_closer(s: &str) -> &str {
    for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
        if let Some(stripped) = s.strip_suffix(close) {
            let opens = s.chars().filter(|&c| c == open).count();
            let closes = s.chars().filter(|&c| c == close).count();
            if closes > opens {
                return stripped;
            }
        }
    }
    s
}

fn build_link_node(url: &str, label: Option<&str>, style: InlineStyle) -> Value {
    let mut node = Map::new();
    node.insert("type".into(), json!("link"));
    node.insert("url".into(), json!(url));
    if let Some(text) = label.filter(|s| !s.trim().is_empty()) {
        node.insert("text".into(), json!(text));
    }
    if let Some(sv) = style.without_code().to_value() {
        node.insert("style".into(), sv);
    }
    Value::Object(node)
}

fn match_emoji(rest: &str, prev: Option<char>) -> Option<(Value, usize)> {
    if prev.is_some_and(|c| c.is_alphanumeric() || c == ':') {
        return None;
    }
    let close = rest[1..].find(':')? + 1;
    let name = &rest[1..close];
    let first = *name.as_bytes().first()?;
    if name.len() > 100
        || !(first.is_ascii_lowercase() || first.is_ascii_digit() || matches!(first, b'+' | b'-'))
        || !name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+' | b'-')
        })
        || rest[close + 1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == ':')
    {
        return None;
    }
    Some((json!({ "type": "emoji", "name": name }), close + 1))
}

fn can_open_emphasis(prev: Option<char>, next: Option<char>, delim: char) -> bool {
    prev.is_none_or(|c| !c.is_alphanumeric() && c != delim)
        && next.is_some_and(|c| !c.is_whitespace() && c != delim)
}

fn find_closing_emphasis(after_open: &str, delim: char) -> Option<usize> {
    let mut j = 0usize;
    while j < after_open.len() {
        let slice = &after_open[j..];
        let ch = slice.chars().next()?;
        if ch == '\n' {
            return None;
        }
        if ch == '`' {
            let step = match_inline_code(slice)
                .map(|(_, len)| len)
                .unwrap_or_else(|| slice.bytes().take_while(|&b| b == b'`').count());
            j += step;
            continue;
        }
        if ch == '<'
            && let Some((_, len)) = match_angle_token(slice, InlineStyle::default())
        {
            j += len;
            continue;
        }
        if ch == 'h' {
            let prev = after_open[..j].chars().next_back();
            if let Some((_, len)) = match_bare_url(slice, prev, InlineStyle::default()) {
                // Leave a trailing matching delimiter so `*see https://example.com*` can close.
                j += if slice[..len].ends_with(delim) {
                    len - 1
                } else {
                    len
                };
                continue;
            }
        }
        if ch == delim && j > 0 {
            let prev = after_open[..j].chars().next_back();
            let after = after_open[j + 1..].chars().next();
            if prev.is_some_and(|c| !c.is_whitespace() && c != delim)
                && after.is_none_or(|c| !c.is_alphanumeric() && c != delim)
            {
                return Some(j);
            }
        }
        j += ch.len_utf8();
    }
    None
}

fn is_usergroup_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 9
        && bytes[0] == b'S'
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn is_safe_url(value: &str) -> bool {
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    {
        !rest.is_empty()
    } else if let Some(rest) = value.strip_prefix("mailto:") {
        rest.contains('@') && rest.len() >= 3
    } else {
        false
    }
}
