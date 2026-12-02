use serde_json::{Value, json};

/// Converts plain text (with optional fenced code blocks) into Slack's
/// `rich_text` Block Kit representation expected by `drafts.create` / `drafts.update`.
pub fn text_to_rich_text_blocks(text: &str) -> Value {
    let mut elements = Vec::new();
    let mut remaining = text;

    while let Some(start) = remaining.find("```") {
        let before = &remaining[..start];
        push_section(&mut elements, before);
        let after_open = &remaining[start + 3..];
        // Skip optional language identifier on the opening fence line.
        let code_body = match after_open.find('\n') {
            Some(nl) if !after_open[..nl].contains('`') => &after_open[nl + 1..],
            _ => after_open,
        };
        if let Some(end) = code_body.find("```") {
            let code = code_body[..end].trim_end_matches('\n');
            if !code.is_empty() {
                elements.push(json!({
                    "type": "rich_text_preformatted",
                    "elements": [{ "type": "text", "text": code }]
                }));
            }
            remaining = &code_body[end + 3..];
            if let Some(stripped) = remaining.strip_prefix('\n') {
                remaining = stripped;
            }
        } else {
            // Unclosed fence: treat remainder as plain text.
            push_section(&mut elements, &remaining[start..]);
            remaining = "";
            break;
        }
    }

    push_section(&mut elements, remaining);
    if elements.is_empty() {
        elements.push(json!({
            "type": "rich_text_section",
            "elements": [{ "type": "text", "text": text }]
        }));
    }

    json!([{
        "type": "rich_text",
        "elements": elements
    }])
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
    if let Some(ts) = thread_ts {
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
        "section" => {
            if let Some(text) = node["text"]["text"].as_str() {
                parts.push(text.to_string());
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
                if let Some(label) = item["text"].as_str().or_else(|| item["url"].as_str()) {
                    out.push_str(label);
                }
            }
            "user" => {
                if let Some(id) = item["user_id"].as_str() {
                    out.push_str(&format!("<@{id}>"));
                }
            }
            "channel" => {
                if let Some(id) = item["channel_id"].as_str() {
                    out.push_str(&format!("<#{id}>"));
                }
            }
            "emoji" => {
                if let Some(name) = item["name"].as_str() {
                    out.push_str(&format!(":{name}:"));
                }
            }
            "broadcast" => {
                if let Some(range) = item["range"].as_str() {
                    out.push_str(&format!("<!{range}>"));
                }
            }
            _ => {}
        }
    }
    out
}
