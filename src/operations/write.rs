use serde_json::{Map, Value, json};

use crate::{
    client::{self, SlackClient},
    error::Failure,
    normalize,
    operations::{opt_blocks, opt_bool, opt_bool_explicit, opt_str, req_str, req_text},
};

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
