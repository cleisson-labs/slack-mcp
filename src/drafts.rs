use serde_json::{Value, json};

/// Converts Slack `mrkdwn` text (with fenced code blocks, quotes, lists, inline
/// code, emphasis, mentions, links, and emoji) into Slack's `rich_text` Block Kit
/// representation expected by `drafts.create` / `drafts.update`.
pub fn text_to_rich_text_blocks(text: &str) -> Value {
    crate::rich_text::text_to_rich_text_blocks(text)
}

/// Returns `last_updated_ts` incremented by 1 microsecond in Slack's canonical
/// 6-decimal format (`SSSSSSSSSS.UUUUUU`).
///
/// Slack's `drafts.update` and `drafts.delete` enforce `client_last_updated_ts >
/// last_updated_ts` (strictly greater) and parse fractional digits as 6-digit
/// microseconds, so rejecting >6 fractional digits avoids a 10x shift while
/// keeping optimistic concurrency independent of local clock skew.
pub fn next_client_last_updated_ts(last_updated_ts: &str) -> Option<String> {
    let trimmed = last_updated_ts.trim();
    let (secs_str, frac_str) = match trimmed.split_once('.') {
        Some((s, f)) => (s, f),
        None => (trimmed, ""),
    };
    if secs_str.is_empty()
        || !secs_str.bytes().all(|b| b.is_ascii_digit())
        || frac_str.len() > 6
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
        || (trimmed.contains('.') && frac_str.is_empty())
    {
        return None;
    }
    let secs: u128 = secs_str.parse().ok()?;
    let mut micros: u128 = 0;
    for b in frac_str.bytes() {
        micros = micros * 10 + u128::from(b - b'0');
    }
    for _ in frac_str.len()..6 {
        micros *= 10;
    }
    let total = secs
        .checked_mul(1_000_000)?
        .checked_add(micros)?
        .checked_add(1)?;
    Some(format!("{}.{:06}", total / 1_000_000, total % 1_000_000))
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

/// Strips read-only and mutually exclusive fields from `drafts.list` destination
/// objects before passing them back to `drafts.update`.
///
/// Slack's `drafts.list` returns both `channel_id` and `user_ids` (even on
/// channel drafts), while `drafts.update` rejects both together with
/// `both_user_ids_and_channel_id_provided_in_destination`.
pub fn sanitize_destinations(destinations: &Value) -> Vec<Value> {
    let Some(list) = destinations.as_array() else {
        return Vec::new();
    };
    list.iter().filter_map(sanitize_destination).collect()
}

fn sanitize_destination(entry: &Value) -> Option<Value> {
    let mut out = serde_json::Map::new();
    if let Some(ch) = entry["channel_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("channel_id".into(), json!(ch));
    } else {
        let users: Vec<Value> = entry["user_ids"]
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(|id| json!(id))
            .collect();
        if users.is_empty() {
            return None;
        }
        out.insert("user_ids".into(), Value::Array(users));
    }
    if let Some(ts) = entry["thread_ts"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("thread_ts".into(), json!(ts));
        if entry["broadcast"].as_bool() == Some(true) {
            out.insert("broadcast".into(), json!(true));
        }
    }
    Some(Value::Object(out))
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
