use serde_json::{Map, Value, json};

use crate::{
    client::SlackClient,
    error::Failure,
    normalize::{self, parse_slack_link},
    operations::{opt_bool, opt_date_ymd, opt_enum, opt_max_chars, opt_str, opt_u64, req_str},
};

pub async fn list_channels(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let types = opt_str(map, "types")?.unwrap_or("public_channel,private_channel,im,mpim");
    let joined_only = opt_bool(map, "joinedOnly", true)?;
    let exclude_archived = opt_bool(map, "excludeArchived", true)?;
    let limit = opt_u64(map, "limit", 100, 1, 200)?;
    let mut params = vec![
        ("types", types.to_string()),
        ("exclude_archived", exclude_archived.to_string()),
        ("limit", limit.to_string()),
    ];
    if let Some(cursor) = opt_str(map, "cursor")? {
        params.push(("cursor", cursor.to_string()));
    }
    let method = if joined_only {
        "users.conversations"
    } else {
        "conversations.list"
    };
    let resp = client.call_form(method, &params).await?;
    let users = client.user_names_best_effort().await;
    let channels: Vec<Value> = resp["channels"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|c| normalize::normalize_channel(c, &users))
                .collect()
        })
        .unwrap_or_default();
    let next_cursor = resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty());
    Ok(json!({
        "count": channels.len(),
        "channels": channels,
        "nextCursor": next_cursor,
    }))
}

pub async fn find_channel(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let needle = req_str(map, "query")?.to_ascii_lowercase();
    let limit = opt_u64(map, "limit", 25, 1, 100)? as usize;
    let channels = client.joined_channels_cached().await?;
    let users = client.user_names_best_effort().await;
    let matches: Vec<Value> = channels
        .iter()
        .filter(|ch| {
            let name = ch["name"].as_str().unwrap_or_default().to_ascii_lowercase();
            let topic = ch["topic"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let purpose = ch["purpose"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let dm_user = ch["user"]
                .as_str()
                .and_then(|id| users.get(id))
                .map(|u| u.to_ascii_lowercase())
                .unwrap_or_default();
            name.contains(&needle)
                || topic.contains(&needle)
                || purpose.contains(&needle)
                || dm_user.contains(&needle)
        })
        .take(limit)
        .map(|c| normalize::normalize_channel(c, &users))
        .collect();
    Ok(json!({ "count": matches.len(), "channels": matches }))
}

pub async fn get_channel_info(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel_id = client.resolve_channel(req_str(map, "channel")?).await?;
    let resp = client
        .call_form(
            "conversations.info",
            &[
                ("channel", channel_id),
                ("include_num_members", "true".into()),
            ],
        )
        .await?;
    let users = client.user_names_best_effort().await;
    Ok(json!({ "channel": normalize::normalize_channel(&resp["channel"], &users) }))
}

pub async fn list_channel_members(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let limit = opt_u64(map, "limit", 100, 1, 200)?;
    let cursor = opt_str(map, "cursor")?;
    let channel_id = client.resolve_channel(channel).await?;
    let mut params = vec![
        ("channel", channel_id.clone()),
        ("limit", limit.to_string()),
    ];
    if let Some(cursor) = cursor {
        params.push(("cursor", cursor.to_string()));
    }
    let resp = client.call_form("conversations.members", &params).await?;
    let users = client.user_names_best_effort().await;
    let members: Vec<Value> = resp["members"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(|id| match users.get(id) {
                    Some(name) => json!({ "userId": id, "userName": name }),
                    None => json!({ "userId": id }),
                })
                .collect()
        })
        .unwrap_or_default();
    let next_cursor = resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty());
    Ok(json!({
        "channelId": channel_id,
        "count": members.len(),
        "members": members,
        "nextCursor": next_cursor,
    }))
}

pub async fn get_history(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let limit = opt_u64(map, "limit", 25, 1, 200)?;
    let max_chars = opt_max_chars(map)?;
    let cursor = opt_str(map, "cursor")?;
    let oldest = opt_str(map, "oldest")?;
    let latest = opt_str(map, "latest")?;
    let channel_id = client.resolve_channel(channel).await?;
    let mut params = vec![
        ("channel", channel_id.clone()),
        ("limit", limit.to_string()),
    ];
    for (api, val) in [("cursor", cursor), ("oldest", oldest), ("latest", latest)] {
        if let Some(val) = val {
            params.push((api, val.to_string()));
        }
    }
    let resp = client.call_form("conversations.history", &params).await?;
    let users = client.user_names_best_effort().await;
    let workspace = client.workspace_url().await;
    let messages: Vec<Value> = resp["messages"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|m| {
                    normalize::normalize_message(
                        m,
                        Some(&channel_id),
                        &users,
                        workspace.as_deref(),
                        max_chars,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let next_cursor = resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty());
    Ok(json!({
        "channelId": channel_id,
        "count": messages.len(),
        "hasMore": resp["has_more"].as_bool().unwrap_or(false),
        "nextCursor": next_cursor,
        "messages": messages,
    }))
}

pub async fn get_thread(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let thread_ts = req_str(map, "threadTs")?;
    let limit = opt_u64(map, "limit", 50, 1, 200)?;
    let max_chars = opt_max_chars(map)?;
    let cursor = opt_str(map, "cursor")?;
    let channel_id = client.resolve_channel(channel).await?;
    let mut params = vec![
        ("channel", channel_id.clone()),
        ("ts", thread_ts.to_string()),
        ("limit", limit.to_string()),
    ];
    if let Some(cursor) = cursor {
        params.push(("cursor", cursor.to_string()));
    }
    let resp = client.call_form("conversations.replies", &params).await?;
    let users = client.user_names_best_effort().await;
    let workspace = client.workspace_url().await;
    let messages: Vec<Value> = resp["messages"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|m| {
                    normalize::normalize_message(
                        m,
                        Some(&channel_id),
                        &users,
                        workspace.as_deref(),
                        max_chars,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let next_cursor = resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty());
    Ok(json!({
        "channelId": channel_id,
        "threadTs": thread_ts,
        "count": messages.len(),
        "hasMore": resp["has_more"].as_bool().unwrap_or(false),
        "nextCursor": next_cursor,
        "messages": messages,
    }))
}

pub async fn get_message(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let max_chars = opt_max_chars(map)?;
    let channel_id = client.resolve_channel(channel).await?;
    fetch_single_message(client, &channel_id, ts, None, max_chars).await
}

pub async fn open_link(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let link = parse_slack_link(req_str(map, "url")?)?;
    let include_thread = opt_bool(map, "includeThread", false)?;
    let max_chars = opt_max_chars(map)?;
    let mut result = fetch_single_message(
        client,
        &link.channel_id,
        &link.ts,
        link.thread_ts.as_deref(),
        max_chars,
    )
    .await?;
    if include_thread {
        let root_ts = link
            .thread_ts
            .as_deref()
            .or_else(|| result["message"]["threadTs"].as_str())
            .unwrap_or(&link.ts);
        let thread = get_thread(
            client,
            json!({
                "channel": link.channel_id,
                "threadTs": root_ts,
                "maxContentChars": max_chars,
            })
            .as_object()
            .unwrap(),
        )
        .await?;
        result["thread"] = thread["messages"].clone();
    }
    Ok(result)
}

async fn fetch_single_message(
    client: &SlackClient,
    channel_id: &str,
    ts: &str,
    thread_ts: Option<&str>,
    max_chars: Option<usize>,
) -> Result<Value, Failure> {
    let users = client.user_names_best_effort().await;
    let workspace = client.workspace_url().await;
    if let Some(root) = thread_ts {
        let resp = client
            .call_form(
                "conversations.replies",
                &[
                    ("channel", channel_id.to_string()),
                    ("ts", root.to_string()),
                    ("oldest", ts.to_string()),
                    ("latest", ts.to_string()),
                    ("inclusive", "true".into()),
                    ("limit", "10".into()),
                ],
            )
            .await?;
        if let Some(msg) = resp["messages"]
            .as_array()
            .and_then(|list| list.iter().find(|m| m["ts"].as_str() == Some(ts)))
        {
            return Ok(json!({
                "message": normalize::normalize_message(msg, Some(channel_id), &users, workspace.as_deref(), max_chars)
            }));
        }
    }
    let resp = client
        .call_form(
            "conversations.history",
            &[
                ("channel", channel_id.to_string()),
                ("oldest", ts.to_string()),
                ("latest", ts.to_string()),
                ("inclusive", "true".into()),
                ("limit", "5".into()),
            ],
        )
        .await?;
    let msg = resp["messages"]
        .as_array()
        .and_then(|list| {
            list.iter()
                .find(|m| m["ts"].as_str() == Some(ts))
                .or_else(|| list.first())
        })
        .ok_or_else(|| Failure::new("NOT_FOUND", "Referenced Slack message was not found."))?;
    Ok(json!({
        "message": normalize::normalize_message(msg, Some(channel_id), &users, workspace.as_deref(), max_chars)
    }))
}

pub async fn search_messages(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let mut query = req_str(map, "query")?.to_string();
    let channel = opt_str(map, "channel")?;
    let from = opt_str(map, "from")?;
    let after = opt_date_ymd(map, "after")?;
    let before = opt_date_ymd(map, "before")?;
    let sort = opt_enum(map, "sort", &["score", "timestamp"], "timestamp")?;
    let sort_dir = opt_enum(map, "sortDir", &["asc", "desc"], "desc")?;
    let count = opt_u64(map, "count", 20, 1, 100)?;
    let page = opt_u64(map, "page", 1, 1, 100)?;
    let max_chars = opt_max_chars(map)?;
    if let Some(channel) = channel {
        let cleaned = channel.trim_start_matches('#').trim();
        if cleaned.is_empty() || cleaned.chars().any(char::is_whitespace) {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Field 'channel' must be a non-empty channel name or ID without whitespace.",
            ));
        }
        query.push_str(&format!(" in:{cleaned}"));
    }
    if let Some(from) = from {
        let cleaned = from.trim_start_matches('@').trim();
        if cleaned.is_empty() || cleaned.chars().any(char::is_whitespace) {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Field 'from' must be a non-empty username or user ID without whitespace.",
            ));
        }
        query.push_str(&format!(" from:{cleaned}"));
    }
    if let Some(after) = after {
        query.push_str(&format!(" after:{after}"));
    }
    if let Some(before) = before {
        query.push_str(&format!(" before:{before}"));
    }
    let resp = client
        .call_form(
            "search.messages",
            &[
                ("query", query.clone()),
                ("sort", sort.to_string()),
                ("sort_dir", sort_dir.to_string()),
                ("count", count.to_string()),
                ("page", page.to_string()),
            ],
        )
        .await?;
    let users = client.user_names_best_effort().await;
    let workspace = client.workspace_url().await;
    let matches: Vec<Value> = resp["messages"]["matches"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|m| {
                    normalize::normalize_message(m, None, &users, workspace.as_deref(), max_chars)
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "query": query,
        "total": resp["messages"]["total"].as_u64().unwrap_or(matches.len() as u64),
        "page": page,
        "count": matches.len(),
        "messages": matches,
    }))
}

pub async fn search_files(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let query = req_str(map, "query")?;
    let count = opt_u64(map, "count", 20, 1, 100)?;
    let page = opt_u64(map, "page", 1, 1, 100)?;
    let resp = client
        .call_form(
            "search.files",
            &[
                ("query", query.to_string()),
                ("count", count.to_string()),
                ("page", page.to_string()),
            ],
        )
        .await?;
    let files: Vec<Value> = resp["files"]["matches"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|f| {
                    json!({
                        "id": f["id"].as_str().unwrap_or_default(),
                        "name": f["name"].as_str().unwrap_or_default(),
                        "title": f["title"].as_str().unwrap_or_default(),
                        "mimetype": f["mimetype"].as_str().unwrap_or_default(),
                        "userId": f["user"].as_str().unwrap_or_default(),
                        "created": f["created"].as_u64().unwrap_or(0),
                        "permalink": f["permalink"].as_str().unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "query": query,
        "total": resp["files"]["total"].as_u64().unwrap_or(files.len() as u64),
        "page": page,
        "count": files.len(),
        "files": files,
    }))
}

pub async fn get_unread(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let include_messages = opt_bool(map, "includeMessages", false)?;
    let max_conversations = opt_u64(map, "maxConversations", 10, 1, 20)? as usize;
    let message_limit = opt_u64(map, "messageLimit", 10, 1, 50)?;
    let max_chars = opt_max_chars(map)?;

    let counts = client.call_form("client.counts", &[]).await?;
    let users = client.user_names_best_effort().await;
    let workspace = client.workspace_url().await;
    let mut unread = Vec::new();
    for (bucket, kind) in [("ims", "im"), ("mpims", "mpim"), ("channels", "channel")] {
        if let Some(items) = counts[bucket].as_array() {
            for item in items {
                let has_unreads = item["has_unreads"].as_bool().unwrap_or(false);
                let mentions = item["mention_count"].as_u64().unwrap_or(0);
                if has_unreads || mentions > 0 {
                    unread.push(json!({
                        "channelId": item["id"].as_str().unwrap_or_default(),
                        "type": kind,
                        "hasUnreads": has_unreads,
                        "mentionCount": mentions,
                        "lastRead": item["last_read"].as_str().unwrap_or_default(),
                        "latest": item["latest"].as_str().unwrap_or_default(),
                    }));
                }
            }
        }
    }

    if include_messages {
        for entry in unread.iter_mut().take(max_conversations) {
            let channel_id = entry["channelId"].as_str().unwrap_or_default().to_string();
            let last_read = entry["lastRead"].as_str().unwrap_or_default().to_string();
            let mut params = vec![
                ("channel", channel_id.clone()),
                ("limit", message_limit.to_string()),
            ];
            if !last_read.is_empty() {
                params.push(("oldest", last_read));
            }
            if let Ok(hist) = client.call_form("conversations.history", &params).await {
                let msgs: Vec<Value> = hist["messages"]
                    .as_array()
                    .map(|list| {
                        list.iter()
                            .map(|m| {
                                normalize::normalize_message(
                                    m,
                                    Some(&channel_id),
                                    &users,
                                    workspace.as_deref(),
                                    max_chars,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                entry["unreadMessageCount"] = json!(msgs.len());
                entry["messages"] = Value::Array(msgs);
            }
        }
    }

    Ok(json!({
        "unreadCount": unread.len(),
        "threadsHasUnreads": counts["threads"]["has_unreads"].as_bool().unwrap_or(false),
        "threadsMentionCount": counts["threads"]["mention_count"].as_u64().unwrap_or(0),
        "conversations": unread,
    }))
}

pub async fn search_users(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let needle = req_str(map, "query")?.to_ascii_lowercase();
    let include_deactivated = opt_bool(map, "includeDeactivated", false)?;
    let limit = opt_u64(map, "limit", 20, 1, 100)? as usize;
    let (users, _) = client.users_directory().await?;
    let matches: Vec<Value> = users
        .iter()
        .filter(|u| include_deactivated || u["deleted"].as_bool() != Some(true))
        .filter(|u| {
            let profile = &u["profile"];
            [
                u["id"].as_str(),
                u["name"].as_str(),
                u["real_name"].as_str(),
                profile["display_name"].as_str(),
                profile["real_name"].as_str(),
                profile["email"].as_str(),
                profile["title"].as_str(),
            ]
            .into_iter()
            .flatten()
            .any(|field| field.to_ascii_lowercase().contains(&needle))
        })
        .take(limit)
        .map(normalize::normalize_user)
        .collect();
    Ok(json!({ "count": matches.len(), "users": matches }))
}

pub async fn get_user(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let user_id = req_str(map, "userId")?;
    let resp = client
        .call_form("users.info", &[("user", user_id.to_string())])
        .await?;
    Ok(json!({ "user": normalize::normalize_user(&resp["user"]) }))
}

pub async fn list_usergroups(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let include_users = opt_bool(map, "includeUsers", false)?;
    let include_disabled = opt_bool(map, "includeDisabled", false)?;
    let resp = client
        .call_form(
            "usergroups.list",
            &[
                ("include_count", "true".into()),
                ("include_users", include_users.to_string()),
                ("include_disabled", include_disabled.to_string()),
            ],
        )
        .await?;
    let groups: Vec<Value> = resp["usergroups"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|g| {
                    let mut out = json!({
                        "id": g["id"].as_str().unwrap_or_default(),
                        "name": g["name"].as_str().unwrap_or_default(),
                        "handle": g["handle"].as_str().unwrap_or_default(),
                        "description": g["description"].as_str().unwrap_or_default(),
                        "userCount": g["user_count"].as_u64().unwrap_or(0),
                    });
                    if include_users && g["users"].is_array() {
                        out["users"] = g["users"].clone();
                    }
                    out
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "count": groups.len(), "usergroups": groups }))
}

pub async fn get_reactions(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let channel = req_str(map, "channel")?;
    let ts = req_str(map, "ts")?;
    let channel_id = client.resolve_channel(channel).await?;
    let resp = client
        .call_form(
            "reactions.get",
            &[
                ("channel", channel_id.clone()),
                ("timestamp", ts.to_string()),
                ("full", "true".into()),
            ],
        )
        .await?;
    let reactions = resp["message"]["reactions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "channelId": channel_id,
        "ts": ts,
        "reactions": reactions,
    }))
}

pub async fn list_saved(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let limit = opt_u64(map, "limit", 25, 1, 100)?;
    let mut params = vec![("limit", limit.to_string())];
    if let Some(cursor) = opt_str(map, "cursor")? {
        params.push(("cursor", cursor.to_string()));
    }
    let resp = client.call_form("saved.list", &params).await?;
    let items = resp["saved_items"].as_array().cloned().unwrap_or_default();
    let next_cursor = resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty());
    Ok(json!({
        "count": items.len(),
        "savedItems": items,
        "nextCursor": next_cursor,
    }))
}
