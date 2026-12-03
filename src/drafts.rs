use std::borrow::Cow;

use serde_json::{Value, json};

/// Converts plain text (with optional fenced code blocks) into Slack's
/// `rich_text` Block Kit representation expected by `drafts.create` / `drafts.update`.
pub fn text_to_rich_text_blocks(text: &str) -> Value {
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
            push_section(&mut elements, before);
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
            // Unclosed fence: treat remainder as plain text.
            push_section(&mut elements, remaining);
            remaining = "";
            break;
        }
    }

    push_section(&mut elements, remaining);
    if elements.is_empty() {
        elements.push(json!({
            "type": "rich_text_section",
            "elements": [{ "type": "text", "text": normalized.as_ref() }]
        }));
    }

    json!([{
        "type": "rich_text",
        "elements": elements
    }])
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
            let len = i - start;
            if len >= min_len {
                return Some((start, len));
            }
        } else {
            i += 1;
        }
    }
    None
}

fn is_fence_info_tag(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut bytes = trimmed.bytes();
    let Some(first) = bytes.next() else {
        return true;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'#' | b'.'))
}

fn push_section(elements: &mut Vec<Value>, chunk: &str) {
    let trimmed = chunk.trim_matches('\n');
    if trimmed.is_empty() {
        return;
    }
    elements.push(json!({
        "type": "rich_text_section",
        "elements": [{ "type": "text", "text": trimmed }]
    }));
}

/// Builds the `destinations` JSON array expected by `drafts.create` / `drafts.update`.
pub fn build_destinations(channel_id: &str, thread_ts: Option<&str>, broadcast: bool) -> Value {
    let mut dest = serde_json::Map::new();
    dest.insert("channel_id".into(), json!(channel_id));
    if let Some(ts) = thread_ts.map(str::trim).filter(|s| !s.is_empty()) {
        dest.insert("thread_ts".into(), json!(ts));
        if broadcast {
            dest.insert("broadcast".into(), json!(true));
        }
    }
    Value::Array(vec![Value::Object(dest)])
}

/// Extracts readable plain text from a Slack draft's `blocks` array.
pub fn extract_blocks_text(blocks: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(list) = blocks.as_array() {
        for block in list {
            collect_block_text(block, &mut parts);
        }
    }
    parts.join("\n").trim().to_string()
}

fn collect_block_text(node: &Value, parts: &mut Vec<String>) {
    let block_type = node["type"].as_str().unwrap_or_default();
    match block_type {
        "rich_text" => {
            if let Some(children) = node["elements"].as_array() {
                for child in children {
                    collect_rich_text_element(child, parts);
                }
            }
        }
        "header" => {
            if let Some(text) = node["text"]["text"].as_str().filter(|s| !s.is_empty()) {
                parts.push(text.to_string());
            }
        }
        "section" => {
            if let Some(text) = node["text"]["text"].as_str().filter(|s| !s.is_empty()) {
                parts.push(text.to_string());
            }
            if let Some(fields) = node["fields"].as_array() {
                for field in fields {
                    if let Some(text) = field["text"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(text.to_string());
                    }
                }
            }
        }
        "context" => {
            if let Some(elements) = node["elements"].as_array() {
                for el in elements {
                    if let Some(text) = el["text"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(text.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_rich_text_element(node: &Value, parts: &mut Vec<String>) {
    match node["type"].as_str().unwrap_or_default() {
        "rich_text_section" | "rich_text_quote" => {
            let line = collect_inline_text(&node["elements"]);
            if !line.is_empty() {
                parts.push(line);
            }
        }
        "rich_text_preformatted" => {
            let code = collect_inline_text(&node["elements"]);
            if !code.is_empty() {
                parts.push(format!("```\n{code}\n```"));
            }
        }
        "rich_text_list" => {
            if let Some(items) = node["elements"].as_array() {
                for item in items {
                    let text = collect_inline_text(&item["elements"]);
                    if !text.is_empty() {
                        parts.push(format!("- {text}"));
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_inline_text(elements: &Value) -> String {
    let mut out = String::new();
    let Some(items) = elements.as_array() else {
        return out;
    };
    for item in items {
        match item["type"].as_str().unwrap_or_default() {
            "text" => {
                if let Some(text) = item["text"].as_str() {
                    out.push_str(text);
                }
            }
            "link" => {
                if let Some(label) = item["text"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| item["url"].as_str().filter(|s| !s.is_empty()))
                {
                    out.push_str(label);
                }
            }
            "user" => {
                if let Some(id) = item["user_id"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(&format!("<@{id}>"));
                }
            }
            "usergroup" => {
                if let Some(id) = item["usergroup_id"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(&format!("<!subteam^{id}>"));
                }
            }
            "channel" => {
                if let Some(id) = item["channel_id"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(&format!("<#{id}>"));
                }
            }
            "emoji" => {
                if let Some(name) = item["name"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(&format!(":{name}:"));
                }
            }
            "broadcast" => {
                if let Some(range) = item["range"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(&format!("<!{range}>"));
                }
            }
            "date" => {
                if let Some(fallback) = item["fallback"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(fallback);
                } else if let Some(ts) = item["timestamp"].as_i64() {
                    let fmt = item["format"].as_str().unwrap_or("{date_short}");
                    out.push_str(&format!("<!date^{ts}^{fmt}|{ts}>"));
                }
            }
            "color" => {
                if let Some(val) = item["value"].as_str().filter(|s| !s.is_empty()) {
                    out.push_str(val);
                }
            }
            _ => {}
        }
    }
    out
}
