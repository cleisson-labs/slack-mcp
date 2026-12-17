use std::collections::HashMap;

use serde_json::{Map, Value, json};
use url::Url;

use crate::{drafts, error::Failure};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackLink {
    pub channel_id: String,
    pub ts: String,
    pub thread_ts: Option<String>,
}

/// Parses `https://<workspace>.slack.com/archives/<CHANNEL>/p<16-digits>[?thread_ts=...]`
pub fn parse_slack_link(raw: &str) -> Result<SlackLink, Failure> {
    let url = Url::parse(raw.trim())
        .map_err(|_| Failure::new("INVALID_INPUT", "Link must be a valid Slack message URL."))?;
    if !crate::config::is_valid_slack_https_origin(&url) {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Link must use https://*.slack.com.",
        ));
    }
    let mut segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    if segments.len() != 3 || segments[0] != "archives" {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Slack message URL must match /archives/<channel_id>/p<timestamp>.",
        ));
    }
    let channel_id = segments[1];
    if !crate::client::is_channel_id(channel_id) {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Slack message URL must contain a valid channel ID.",
        ));
    }
    let p_part = segments[2]
        .strip_prefix('p')
        .ok_or_else(|| Failure::new("INVALID_INPUT", "Invalid Slack message timestamp segment."))?;
    if !(16..=17).contains(&p_part.len()) || !p_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Invalid Slack message timestamp segment.",
        ));
    }
    let split = p_part.len() - 6;
    let ts = format!("{}.{}", &p_part[..split], &p_part[split..]);
    let mut thread_ts = None;
    for (k, v) in url.query_pairs() {
        if k == "thread_ts" {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                if !is_valid_slack_ts(trimmed) {
                    return Err(Failure::new(
                        "INVALID_INPUT",
                        "Invalid Slack thread_ts query parameter.",
                    ));
                }
                thread_ts = Some(trimmed.to_string());
            }
        }
    }
    Ok(SlackLink {
        channel_id: channel_id.to_string(),
        ts,
        thread_ts,
    })
}

/// Parses a Slack file permalink (`https://<workspace>.slack.com/files/<user>/<file_id>[/<slug>]`)
/// or private file URL (`https://files.slack.com/files-pri/<team>-<file_id>/...`) into its file ID.
pub fn parse_slack_file_link(raw: &str) -> Result<String, Failure> {
    let url = Url::parse(raw.trim())
        .map_err(|_| Failure::new("INVALID_INPUT", "URL must be a valid Slack file URL."))?;
    if !crate::config::is_valid_slack_https_origin(&url) {
        return Err(Failure::new(
            "INVALID_INPUT",
            "File URL must use https://*.slack.com.",
        ));
    }
    let mut segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let extracted = match segments.as_slice() {
        ["files", file_id] if crate::client::is_file_id(file_id) => Some(*file_id),
        ["files", user, file_id] | ["files", user, file_id, _]
            if !user.is_empty() && crate::client::is_file_id(file_id) =>
        {
            Some(*file_id)
        }
        ["files-pri", team_and_file, ..] => team_and_file
            .split_once('-')
            .map(|(_, id)| id)
            .filter(|id| crate::client::is_file_id(id)),
        _ => None,
    };
    extracted.map(ToString::to_string).ok_or_else(|| {
        Failure::new(
            "INVALID_INPUT",
            "File URL must be a valid Slack file permalink (https://<workspace>.slack.com/files/<user>/<file_id>/...).",
        )
    })
}

pub(crate) fn is_valid_slack_ts(value: &str) -> bool {
    let Some((secs, frac)) = value.split_once('.') else {
        return false;
    };
    (9..=11).contains(&secs.len())
        && (1..=6).contains(&frac.len())
        && secs.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

pub fn format_permalink(workspace_url: Option<&str>, channel_id: &str, ts: &str) -> Option<String> {
    let base = workspace_url?.trim().trim_end_matches('/');
    if base.is_empty() || channel_id.trim().is_empty() {
        return None;
    }
    let (secs, frac) = ts.split_once('.')?;
    if !(9..=11).contains(&secs.len())
        || !(1..=6).contains(&frac.len())
        || !secs.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("{base}/archives/{channel_id}/p{secs}{frac:0<6}"))
}

pub(crate) fn format_message_permalink(
    workspace_url: Option<&str>,
    channel_id: &str,
    ts: &str,
    thread_ts: Option<&str>,
) -> Option<String> {
    let mut url = format_permalink(workspace_url, channel_id, ts)?;
    if let Some(root) = thread_ts
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ts)
    {
        url.push_str(&format!("?thread_ts={root}&cid={channel_id}"));
    }
    Some(url)
}

pub fn truncate_text(text: &str, max_chars: Option<usize>) -> (String, bool) {
    let Some(limit) = max_chars else {
        return (text.to_string(), false);
    };
    let count = text.chars().count();
    if count <= limit {
        return (text.to_string(), false);
    }
    let truncated: String = text.chars().take(limit).collect();
    (truncated, true)
}

pub fn normalize_message(
    msg: &Value,
    channel_id: Option<&str>,
    users: &HashMap<String, String>,
    workspace_url: Option<&str>,
    max_chars: Option<usize>,
) -> Value {
    let mut out = Map::new();
    let ts = msg["ts"].as_str().unwrap_or_default();
    if !ts.is_empty() {
        out.insert("ts".into(), json!(ts));
    }
    let explicit_permalink = msg["permalink"].as_str().filter(|s| !s.is_empty());
    let thread_ts = msg["thread_ts"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            explicit_permalink
                .and_then(|url| parse_slack_link(url).ok())
                .and_then(|link| link.thread_ts)
        });

    let resolved_channel = channel_id
        .filter(|s| !s.is_empty())
        .or_else(|| msg["channel"]["id"].as_str().filter(|s| !s.is_empty()));
    if let Some(ch) = resolved_channel {
        out.insert("channelId".into(), json!(ch));
        if let Some(name) = msg["channel"]["name"].as_str().filter(|s| !s.is_empty()) {
            out.insert("channelName".into(), json!(name));
        }
        if let Some(link) = explicit_permalink
            .map(ToString::to_string)
            .or_else(|| format_message_permalink(workspace_url, ch, ts, thread_ts.as_deref()))
        {
            out.insert("permalink".into(), json!(link));
        }
    } else if let Some(link) = explicit_permalink {
        out.insert("permalink".into(), json!(link));
    }

    if let Some(user_id) = msg["user"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| msg["bot_id"].as_str().filter(|s| !s.is_empty()))
    {
        out.insert("userId".into(), json!(user_id));
        if let Some(name) = users
            .get(user_id)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| msg["username"].as_str().filter(|s| !s.is_empty()))
            .or_else(|| {
                msg["bot_profile"]["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
            })
        {
            out.insert("userName".into(), json!(name));
        }
    } else if let Some(username) =
        msg["username"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                msg["bot_profile"]["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
            })
    {
        out.insert("userName".into(), json!(username));
    }

    let combined_text = extract_message_text(msg);
    let (text, truncated) = truncate_text(&combined_text, max_chars);
    out.insert("text".into(), json!(text));
    if truncated {
        out.insert("truncated".into(), json!(true));
    }

    if let Some(thread_ts) = thread_ts {
        out.insert("threadTs".into(), json!(thread_ts));
    }
    if let Some(reply_count) = msg["reply_count"].as_u64()
        && reply_count > 0
    {
        out.insert("replyCount".into(), json!(reply_count));
    }
    if let Some(subtype) = msg["subtype"].as_str() {
        out.insert("subtype".into(), json!(subtype));
    }
    if let Some(reactions) = msg["reactions"].as_array()
        && !reactions.is_empty()
    {
        let compact: Vec<Value> = reactions
            .iter()
            .map(|r| {
                json!({
                    "name": r["name"].as_str().unwrap_or_default(),
                    "count": r["count"].as_u64().unwrap_or(0),
                })
            })
            .collect();
        out.insert("reactions".into(), Value::Array(compact));
    }
    if let Some(files) = msg["files"].as_array()
        && !files.is_empty()
    {
        let compact: Vec<Value> = files.iter().map(normalize_file_summary).collect();
        out.insert("files".into(), Value::Array(compact));
    }
    Value::Object(out)
}

pub fn normalize_file_summary(f: &Value) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(f["id"].as_str().unwrap_or_default()));
    out.insert("name".into(), json!(f["name"].as_str().unwrap_or_default()));
    out.insert(
        "mimetype".into(),
        json!(f["mimetype"].as_str().unwrap_or_default()),
    );
    out.insert(
        "permalink".into(),
        json!(f["permalink"].as_str().unwrap_or_default()),
    );
    if let Some(title) = f["title"].as_str().filter(|s| !s.is_empty()) {
        out.insert("title".into(), json!(title));
    }
    insert_optional_file_meta(&mut out, f);
    Value::Object(out)
}

pub fn normalize_file_search_item(f: &Value) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(f["id"].as_str().unwrap_or_default()));
    out.insert("name".into(), json!(f["name"].as_str().unwrap_or_default()));
    out.insert(
        "title".into(),
        json!(f["title"].as_str().unwrap_or_default()),
    );
    out.insert(
        "mimetype".into(),
        json!(f["mimetype"].as_str().unwrap_or_default()),
    );
    out.insert(
        "userId".into(),
        json!(f["user"].as_str().unwrap_or_default()),
    );
    out.insert("created".into(), json!(f["created"].as_u64().unwrap_or(0)));
    out.insert(
        "permalink".into(),
        json!(f["permalink"].as_str().unwrap_or_default()),
    );
    insert_optional_file_meta(&mut out, f);
    Value::Object(out)
}

pub fn normalize_file(f: &Value, available_variants: &[&str]) -> Value {
    let mut out = match normalize_file_search_item(f) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Some(ts) = f["timestamp"].as_u64() {
        out.insert("timestamp".into(), json!(ts));
    }
    if let Some(lines) = f["lines"].as_u64() {
        out.insert("lines".into(), json!(lines));
    }
    if let Some(access) = f["file_access"].as_str().filter(|s| !s.is_empty()) {
        out.insert("fileAccess".into(), json!(access));
    }
    for (src, dst) in [
        ("channels", "channels"),
        ("groups", "groups"),
        ("ims", "ims"),
    ] {
        if let Some(arr) = f[src].as_array().filter(|a| !a.is_empty()) {
            out.insert(dst.into(), Value::Array(arr.clone()));
        }
    }
    if f["is_external"].as_bool() == Some(true) {
        if let Some(kind) = f["external_type"].as_str().filter(|s| !s.is_empty()) {
            out.insert("externalType".into(), json!(kind));
        }
        if let Some(url) = f["external_url"].as_str().filter(|s| !s.is_empty()) {
            out.insert("externalUrl".into(), json!(url));
        }
    }
    if !available_variants.is_empty() {
        out.insert("availableVariants".into(), json!(available_variants));
    }
    Value::Object(out)
}

fn insert_optional_file_meta(out: &mut Map<String, Value>, f: &Value) {
    if let Some(filetype) = f["filetype"].as_str().filter(|s| !s.is_empty()) {
        out.insert("filetype".into(), json!(filetype));
    }
    if let Some(pretty) = f["pretty_type"].as_str().filter(|s| !s.is_empty()) {
        out.insert("prettyType".into(), json!(pretty));
    }
    if let Some(size) = f["size"].as_u64() {
        out.insert("size".into(), json!(size));
    }
    if let Some(mode) = f["mode"].as_str().filter(|s| !s.is_empty()) {
        out.insert("mode".into(), json!(mode));
    }
    if let Some(width) = f["original_w"].as_u64() {
        out.insert("width".into(), json!(width));
    }
    if let Some(height) = f["original_h"].as_u64() {
        out.insert("height".into(), json!(height));
    }
    if f["is_external"].as_bool() == Some(true) {
        out.insert("isExternal".into(), json!(true));
    }
}

pub fn normalize_channel(ch: &Value, users: &HashMap<String, String>) -> Value {
    let mut out = Map::new();
    let id = ch["id"].as_str().unwrap_or_default();
    out.insert("id".into(), json!(id));

    let kind = if ch["is_im"].as_bool() == Some(true) {
        "im"
    } else if ch["is_mpim"].as_bool() == Some(true) {
        "mpim"
    } else if ch["is_private"].as_bool() == Some(true) {
        "private_channel"
    } else {
        "public_channel"
    };
    out.insert("type".into(), json!(kind));

    if let Some(name) = ch["name"].as_str()
        && !name.is_empty()
    {
        out.insert("name".into(), json!(name));
    } else if let Some(user_id) = ch["user"].as_str() {
        out.insert("userId".into(), json!(user_id));
        if let Some(name) = users.get(user_id) {
            out.insert("name".into(), json!(format!("@{name}")));
        }
    }
    if let Some(topic) = ch["topic"]["value"].as_str()
        && !topic.is_empty()
    {
        out.insert("topic".into(), json!(topic));
    }
    if let Some(purpose) = ch["purpose"]["value"].as_str()
        && !purpose.is_empty()
    {
        out.insert("purpose".into(), json!(purpose));
    }
    if let Some(count) = ch["num_members"].as_u64() {
        out.insert("memberCount".into(), json!(count));
    }
    if ch["is_archived"].as_bool() == Some(true) {
        out.insert("archived".into(), json!(true));
    }
    Value::Object(out)
}

pub fn normalize_user(user: &Value) -> Value {
    let profile = &user["profile"];
    let mut out = Map::new();
    out.insert("id".into(), json!(user["id"].as_str().unwrap_or_default()));
    if let Some(name) = user["name"].as_str().filter(|s| !s.is_empty()) {
        out.insert("username".into(), json!(name));
    }
    if let Some(display) = profile["display_name"].as_str().filter(|s| !s.is_empty()) {
        out.insert("displayName".into(), json!(display));
    }
    if let Some(real) = profile["real_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| user["real_name"].as_str().filter(|s| !s.is_empty()))
    {
        out.insert("realName".into(), json!(real));
    }
    if let Some(email) = profile["email"].as_str()
        && !email.is_empty()
    {
        out.insert("email".into(), json!(email));
    }
    if let Some(title) = profile["title"].as_str()
        && !title.is_empty()
    {
        out.insert("title".into(), json!(title));
    }
    if let Some(status) = profile["status_text"].as_str()
        && !status.is_empty()
    {
        out.insert("statusText".into(), json!(status));
    }
    if user["is_bot"].as_bool() == Some(true) {
        out.insert("isBot".into(), json!(true));
    }
    if user["deleted"].as_bool() == Some(true) {
        out.insert("deleted".into(), json!(true));
    }
    Value::Object(out)
}

pub fn normalize_draft(draft: &Value) -> Value {
    normalize_draft_with_blocks(draft, false)
}

pub fn normalize_draft_with_blocks(draft: &Value, include_blocks: bool) -> Value {
    let mut out = Map::new();
    out.insert(
        "draftId".into(),
        json!(draft["id"].as_str().unwrap_or_default()),
    );
    if let Some(msg_id) = draft["client_msg_id"].as_str().filter(|s| !s.is_empty()) {
        out.insert("clientMsgId".into(), json!(msg_id));
    }
    if let Some(dests) = draft["destinations"].as_array() {
        out.insert("destinations".into(), Value::Array(dests.clone()));
        if let Some(first) = dests.first() {
            if let Some(ch) = first["channel_id"].as_str().filter(|s| !s.is_empty()) {
                out.insert("channelId".into(), json!(ch));
            }
            if let Some(thread) = first["thread_ts"].as_str().filter(|s| !s.is_empty()) {
                out.insert("threadTs".into(), json!(thread));
            }
        }
    }
    let text = drafts::extract_blocks_text(&draft["blocks"]);
    out.insert("text".into(), json!(text));
    if let Some(ts) = draft["last_updated_ts"].as_str().filter(|s| !s.is_empty()) {
        out.insert("lastUpdatedTs".into(), json!(ts));
    }
    if let Some(created) = draft["date_created"].as_u64() {
        out.insert("dateCreated".into(), json!(created));
    }
    if let Some(scheduled) = draft["date_scheduled"].as_u64()
        && scheduled > 0
    {
        out.insert("dateScheduled".into(), json!(scheduled));
    }
    if draft["is_sent"].as_bool() == Some(true) {
        out.insert("isSent".into(), json!(true));
    }
    if draft["is_deleted"].as_bool() == Some(true) {
        out.insert("isDeleted".into(), json!(true));
    }
    if include_blocks && let Some(blocks) = draft["blocks"].as_array() {
        out.insert("blocks".into(), Value::Array(blocks.clone()));
    }
    Value::Object(out)
}

fn extract_message_text(msg: &Value) -> String {
    let raw = msg["text"].as_str().unwrap_or_default();
    let mut base = if !raw.trim().is_empty() {
        raw.to_string()
    } else {
        drafts::extract_blocks_text(&msg["blocks"])
    };
    let att_text = extract_attachments_text(&msg["attachments"]);
    if !att_text.is_empty() {
        if base.trim().is_empty() {
            base = att_text;
        } else if !base.contains(&att_text) {
            base.push('\n');
            base.push_str(&att_text);
        }
    }
    base
}

fn extract_attachments_text(attachments: &Value) -> String {
    let Some(list) = attachments.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for att in list {
        let mut att_parts = Vec::new();
        for key in ["pretext", "title", "text"] {
            if let Some(s) = att[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                att_parts.push(s.to_string());
            }
        }
        if let Some(fields) = att["fields"].as_array() {
            for field in fields {
                let title = field["title"].as_str().map(str::trim).unwrap_or_default();
                let value = field["value"].as_str().map(str::trim).unwrap_or_default();
                match (title.is_empty(), value.is_empty()) {
                    (false, false) => att_parts.push(format!("{title}: {value}")),
                    (false, true) => att_parts.push(title.to_string()),
                    (true, false) => att_parts.push(value.to_string()),
                    (true, true) => {}
                }
            }
        }
        if att_parts.is_empty()
            && let Some(fallback) = att["fallback"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            att_parts.push(fallback.to_string());
        }
        if !att_parts.is_empty() {
            parts.push(att_parts.join("\n"));
        }
    }
    parts.join("\n")
}
