use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    client::{self, SlackClient},
    drafts,
    error::Failure,
    normalize,
    operations::{
        opt_blocks, opt_bool, opt_bool_explicit, opt_str, opt_text, opt_u64, opt_u64_positive,
        req_str, req_text,
    },
};

const MAX_DRAFTS_PAGES: usize = 10;

pub async fn list_drafts(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let limit = opt_u64(map, "limit", 50, 1, 100)? as usize;
    let include_sent = opt_bool(map, "includeSent", false)?;
    let mut collected = Vec::new();
    let mut cursor = String::new();
    let mut has_more = false;

    for page in 0..MAX_DRAFTS_PAGES {
        let mut params = vec![("limit", "100".to_string())];
        if !cursor.is_empty() {
            params.push(("cursor", cursor.clone()));
        }
        let resp = client.call_form("drafts.list", &params).await?;
        if let Some(list) = resp["drafts"].as_array() {
            for draft in list {
                if draft["is_deleted"].as_bool() == Some(true) {
                    continue;
                }
                if !include_sent && draft["is_sent"].as_bool() == Some(true) {
                    continue;
                }
                if collected.len() == limit {
                    has_more = true;
                    break;
                }
                collected.push(normalize::normalize_draft(draft));
            }
        }
        if has_more {
            break;
        }
        let next = extract_drafts_next_cursor(&resp);
        let page_has_more = resp["has_more"].as_bool().unwrap_or(false) || next.is_some();
        match next {
            Some(next_cursor) if next_cursor != cursor => {
                if collected.len() >= limit || page + 1 == MAX_DRAFTS_PAGES {
                    has_more = true;
                    break;
                }
                cursor = next_cursor.to_string();
            }
            _ => {
                has_more = page_has_more && next.is_none();
                break;
            }
        }
    }

    Ok(json!({
        "count": collected.len(),
        "hasMore": has_more,
        "drafts": collected,
    }))
}

pub async fn create_draft(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let thread_ts = opt_str(map, "threadTs")?;
    let broadcast = opt_bool(map, "broadcast", false)?;
    let blocks = resolve_draft_blocks(map)?;
    let scheduled = opt_u64_positive(map, "dateScheduled")?;
    let channel_id = client.resolve_channel(channel).await?;
    let destinations = drafts::build_destinations(&channel_id, thread_ts, broadcast);
    let client_msg_id = Uuid::new_v4().to_string();

    let mut params = vec![
        ("client_msg_id", client_msg_id),
        ("destinations", destinations.to_string()),
        ("blocks", blocks.to_string()),
        ("file_ids", "[]".to_string()),
        ("is_from_composer", "false".to_string()),
    ];
    if let Some(scheduled) = scheduled {
        params.push(("date_scheduled", scheduled.to_string()));
    }

    let resp = client.call_form("drafts.create", &params).await?;
    let draft = if resp["draft"].is_object() {
        normalize::normalize_draft(&resp["draft"])
    } else {
        json!({
            "draftId": resp["draft_id"].as_str().unwrap_or_default(),
            "channelId": channel_id,
            "threadTs": thread_ts,
        })
    };
    Ok(json!({ "draft": draft }))
}

pub async fn update_draft(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let draft_id = req_str(map, "draftId")?;
    let blocks = resolve_draft_blocks(map)?;
    let provided_last_updated = opt_str(map, "lastUpdatedTs")?;
    let channel = opt_str(map, "channel")?;
    let thread_ts = opt_str(map, "threadTs")?;
    let broadcast = opt_bool_explicit(map, "broadcast")?;
    let existing = find_existing_draft(client, draft_id).await?;

    let last_updated_ts = match provided_last_updated {
        Some(ts) => ts.to_string(),
        None => existing
            .as_ref()
            .and_then(|d| d["last_updated_ts"].as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| {
                Failure::new(
                    "NOT_FOUND",
                    &format!("Could not find active draft {draft_id} to resolve lastUpdatedTs."),
                )
            })?,
    };

    let destinations = if let Some(channel) = channel {
        let channel_id = client.resolve_channel(channel).await?;
        drafts::build_destinations(&channel_id, thread_ts, broadcast.unwrap_or(false))
    } else {
        let existing_dests = existing
            .as_ref()
            .and_then(|d| d.get("destinations"))
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            .ok_or_else(|| {
                Failure::new(
                    "INVALID_INPUT",
                    "Specify 'channel' when updating a draft whose destinations cannot be loaded.",
                )
            })?;
        if thread_ts.is_none() && broadcast.is_none() {
            existing_dests.clone()
        } else {
            let first = &existing_dests[0];
            let channel_id = first["channel_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Failure::new(
                        "INVALID_INPUT",
                        "Specify 'channel' when updating a draft whose destinations cannot be loaded.",
                    )
                })?;
            let effective_thread =
                thread_ts.or_else(|| first["thread_ts"].as_str().filter(|s| !s.is_empty()));
            let effective_broadcast =
                broadcast.unwrap_or_else(|| first["broadcast"].as_bool().unwrap_or(false));
            drafts::build_destinations(channel_id, effective_thread, effective_broadcast)
        }
    };

    let file_ids = existing
        .as_ref()
        .and_then(|d| d.get("file_ids"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));

    let mut params = vec![
        ("draft_id", draft_id.to_string()),
        ("client_last_updated_ts", last_updated_ts),
        ("destinations", destinations.to_string()),
        ("blocks", blocks.to_string()),
        ("file_ids", file_ids.to_string()),
    ];
    if let Some(scheduled) = existing
        .as_ref()
        .and_then(|d| d["date_scheduled"].as_u64())
        .filter(|&s| s > 0)
    {
        params.push(("date_scheduled", scheduled.to_string()));
    }
    if let Some(from_composer) = existing
        .as_ref()
        .and_then(|d| d["is_from_composer"].as_bool())
    {
        params.push(("is_from_composer", from_composer.to_string()));
    }
    let resp = client.call_form("drafts.update", &params).await?;
    let draft = if resp["draft"].is_object() {
        normalize::normalize_draft(&resp["draft"])
    } else {
        json!({ "draftId": draft_id })
    };
    Ok(json!({ "draft": draft }))
}

pub async fn delete_draft(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let draft_id = req_str(map, "draftId")?;
    let provided_last_updated = opt_str(map, "lastUpdatedTs")?;
    let last_updated_ts = match provided_last_updated {
        Some(ts) => ts.to_string(),
        None => find_existing_draft(client, draft_id)
            .await?
            .and_then(|d| {
                d["last_updated_ts"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
            .ok_or_else(|| {
                Failure::new(
                    "NOT_FOUND",
                    &format!("Could not find active draft {draft_id} to delete."),
                )
            })?,
    };
    client
        .call_form(
            "drafts.delete",
            &[
                ("draft_id", draft_id.to_string()),
                ("client_last_updated_ts", last_updated_ts),
            ],
        )
        .await?;
    Ok(json!({ "draftId": draft_id, "deleted": true }))
}

pub async fn send_message(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let text = req_text(map, "text")?;
    let thread_ts = opt_str(map, "threadTs")?;
    let reply_broadcast = opt_bool(map, "replyBroadcast", false)?;
    let unfurl = opt_bool_explicit(map, "unfurlLinks")?;
    let blocks = opt_blocks(map, false)?;
    let channel_id = client.resolve_channel(channel).await?;
    let mut params = vec![("channel", channel_id.clone()), ("text", text.to_string())];
    if let Some(thread_ts) = thread_ts {
        params.push(("thread_ts", thread_ts.to_string()));
        if reply_broadcast {
            params.push(("reply_broadcast", "true".into()));
        }
    }
    if let Some(unfurl) = unfurl {
        params.push(("unfurl_links", unfurl.to_string()));
    }
    if let Some(blocks) = blocks {
        params.push(("blocks", blocks.to_string()));
    }
    let resp = client.call_form("chat.postMessage", &params).await?;
    let actual_channel = resp["channel"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&channel_id);
    let ts = resp["ts"].as_str().unwrap_or_default();
    let workspace = client.workspace_url().await;
    Ok(json!({
        "channelId": actual_channel,
        "ts": ts,
        "permalink": normalize::format_message_permalink(workspace.as_deref(), actual_channel, ts, thread_ts),
    }))
}

pub async fn update_message(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let text = req_text(map, "text")?;
    let blocks = opt_blocks(map, false)?;
    let channel_id = client.resolve_channel(channel).await?;
    let mut params = vec![
        ("channel", channel_id.clone()),
        ("ts", ts.to_string()),
        ("text", text.to_string()),
    ];
    if let Some(blocks) = blocks {
        params.push(("blocks", blocks.to_string()));
    }
    let resp = client.call_form("chat.update", &params).await?;
    Ok(json!({
        "channelId": resp["channel"].as_str().unwrap_or(&channel_id),
        "ts": resp["ts"].as_str().unwrap_or(ts),
        "updated": true,
    }))
}

pub async fn delete_message(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let channel_id = client.resolve_channel(channel).await?;
    client
        .call_form(
            "chat.delete",
            &[("channel", channel_id.clone()), ("ts", ts.to_string())],
        )
        .await?;
    Ok(json!({
        "channelId": channel_id,
        "ts": ts,
        "deleted": true,
    }))
}

pub async fn add_reaction(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let emoji = req_str(map, "emoji")?.trim_matches(|c: char| c == ':' || c.is_whitespace());
    if emoji.is_empty() {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Field 'emoji' must not be empty.",
        ));
    }
    let channel_id = client.resolve_channel(channel).await?;
    client
        .call_form(
            "reactions.add",
            &[
                ("channel", channel_id.clone()),
                ("timestamp", ts.to_string()),
                ("name", emoji.to_string()),
            ],
        )
        .await?;
    Ok(json!({ "channelId": channel_id, "ts": ts, "emoji": emoji, "added": true }))
}

pub async fn remove_reaction(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let emoji = req_str(map, "emoji")?.trim_matches(|c: char| c == ':' || c.is_whitespace());
    if emoji.is_empty() {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Field 'emoji' must not be empty.",
        ));
    }
    let channel_id = client.resolve_channel(channel).await?;
    client
        .call_form(
            "reactions.remove",
            &[
                ("channel", channel_id.clone()),
                ("timestamp", ts.to_string()),
                ("name", emoji.to_string()),
            ],
        )
        .await?;
    Ok(json!({ "channelId": channel_id, "ts": ts, "emoji": emoji, "removed": true }))
}

pub async fn mark_read(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let channel_id = client.resolve_channel(channel).await?;
    client
        .call_form(
            "conversations.mark",
            &[("channel", channel_id.clone()), ("ts", ts.to_string())],
        )
        .await?;
    Ok(json!({ "channelId": channel_id, "ts": ts, "markedRead": true }))
}

pub async fn open_dm(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let users = map.get("users").and_then(Value::as_array).ok_or_else(|| {
        Failure::new(
            "INVALID_INPUT",
            "Field 'users' must be a non-empty array of user IDs.",
        )
    })?;
    if users.is_empty() || users.len() > 8 {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Field 'users' must contain between 1 and 8 user IDs.",
        ));
    }
    let mut ids = Vec::with_capacity(users.len());
    for entry in users {
        let id = entry
            .as_str()
            .map(str::trim)
            .filter(|s| client::is_user_id(s))
            .ok_or_else(|| {
                Failure::new(
                    "INVALID_INPUT",
                    "Each entry in 'users' must be a valid Slack user ID (U... or W...).",
                )
            })?;
        ids.push(id.to_string());
    }
    let channel_id = client.open_dm_channel(&ids).await?;
    Ok(json!({ "channelId": channel_id, "users": ids }))
}

fn resolve_draft_blocks(map: &Map<String, Value>) -> Result<Value, Failure> {
    let text = opt_text(map, "text")?;
    if let Some(blocks) = opt_blocks(map, true)? {
        return Ok(blocks.clone());
    }
    let text = text.ok_or_else(|| {
        Failure::new(
            "INVALID_INPUT",
            "Provide either 'text' or 'blocks' for a Slack draft.",
        )
    })?;
    Ok(drafts::text_to_rich_text_blocks(text))
}

async fn find_existing_draft(
    client: &SlackClient,
    draft_id: &str,
) -> Result<Option<Value>, Failure> {
    let mut cursor = String::new();
    for _ in 0..MAX_DRAFTS_PAGES {
        let mut params = vec![("limit", "100".to_string())];
        if !cursor.is_empty() {
            params.push(("cursor", cursor.clone()));
        }
        let resp = client.call_form("drafts.list", &params).await?;
        if let Some(found) = resp["drafts"].as_array().and_then(|list| {
            list.iter()
                .filter(|d| d["is_deleted"].as_bool() != Some(true))
                .filter(|d| d["is_sent"].as_bool() != Some(true))
                .find(|d| d["id"].as_str() == Some(draft_id))
                .cloned()
        }) {
            return Ok(Some(found));
        }
        match extract_drafts_next_cursor(&resp) {
            Some(next) if next != cursor => cursor = next.to_string(),
            _ => break,
        }
    }
    Ok(None)
}

fn extract_drafts_next_cursor(resp: &Value) -> Option<&str> {
    resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| resp["next_cursor"].as_str().filter(|s| !s.is_empty()))
}
