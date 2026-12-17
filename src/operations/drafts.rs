use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    client::SlackClient,
    drafts,
    error::Failure,
    normalize,
    operations::{
        opt_blocks, opt_bool, opt_bool_explicit, opt_str, opt_text, opt_u64, opt_u64_positive,
        req_str,
    },
};

const MAX_DRAFTS_PAGES: usize = 10;

struct DraftPayload<'a> {
    destinations: &'a Value,
    blocks: &'a Value,
    scheduled: Option<u64>,
}

pub async fn list_drafts(client: &SlackClient, map: &Map<String, Value>) -> Result<Value, Failure> {
    let limit = opt_u64(map, "limit", 50, 1, 100)? as usize;
    let include_sent = opt_bool(map, "includeSent", false)?;
    let include_blocks = opt_bool(map, "includeBlocks", false)?;
    let mut collected = Vec::new();
    let mut cursor = String::new();
    let mut has_more = false;

    for page in 0..MAX_DRAFTS_PAGES {
        let resp = fetch_drafts_page(client, &cursor, !include_sent).await?;
        if let Some(list) = resp["drafts"].as_array() {
            for draft in list {
                if draft["is_deleted"].as_bool() == Some(true)
                    || (!include_sent && draft["is_sent"].as_bool() == Some(true))
                {
                    continue;
                }
                if collected.len() == limit {
                    has_more = true;
                    break;
                }
                collected.push(normalize::normalize_draft_with_blocks(
                    draft,
                    include_blocks,
                ));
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
    let replace_existing = opt_bool(map, "replaceExisting", false)?;
    let channel_id = client.resolve_channel(channel).await?;
    let destinations = drafts::build_destinations(&channel_id, thread_ts, broadcast);

    let mut params = vec![
        ("client_msg_id", Uuid::new_v4().to_string()),
        ("destinations", destinations.to_string()),
        ("blocks", blocks.to_string()),
        ("file_ids", "[]".to_string()),
        ("is_from_composer", "false".to_string()),
    ];
    if let Some(scheduled) = scheduled {
        params.push(("date_scheduled", scheduled.to_string()));
    }

    match client.call_form("drafts.create", &params).await {
        Ok(resp) => {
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
        Err(err) if is_attached_draft_conflict(&err) => {
            let payload = DraftPayload {
                destinations: &destinations,
                blocks: &blocks,
                scheduled,
            };
            handle_attached_draft_conflict(
                client,
                err,
                &channel_id,
                thread_ts,
                &payload,
                replace_existing,
            )
            .await
        }
        Err(err) => Err(err),
    }
}

pub async fn update_draft(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let draft_id = req_str(map, "draftId")?;
    let blocks = resolve_draft_blocks(map)?;
    let provided_last_updated = opt_str(map, "lastUpdatedTs")?;
    let provided_client_ts = parse_caller_client_ts(provided_last_updated)?;
    let channel = opt_str(map, "channel")?;
    let thread_ts = opt_str(map, "threadTs")?;
    let broadcast = opt_bool_explicit(map, "broadcast")?;
    let existing = find_existing_draft(client, draft_id).await?;

    let client_ts = match provided_client_ts {
        Some(ts) => ts,
        None => resolve_existing_client_ts(existing.as_ref(), draft_id, "resolve lastUpdatedTs")?,
    };
    let destinations =
        resolve_update_destinations(client, existing.as_ref(), channel, thread_ts, broadcast)
            .await?;
    let scheduled = existing
        .as_ref()
        .and_then(|d| d["date_scheduled"].as_u64())
        .filter(|&s| s > 0);

    let payload = DraftPayload {
        destinations: &destinations,
        blocks: &blocks,
        scheduled,
    };
    match perform_draft_update(client, draft_id, client_ts, &payload, existing.as_ref()).await {
        Ok(draft) => Ok(json!({ "draft": draft })),
        Err(err) if err.code == "DRAFT_CONFLICT" => Err(enrich_draft_conflict(
            client,
            err,
            draft_id,
            existing.as_ref(),
            provided_last_updated,
        )
        .await),
        Err(err) => Err(err),
    }
}

pub async fn delete_draft(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<Value, Failure> {
    let draft_id = req_str(map, "draftId")?;
    let provided_last_updated = opt_str(map, "lastUpdatedTs")?;
    let client_ts = match parse_caller_client_ts(provided_last_updated)? {
        Some(ts) => ts,
        None => {
            let existing = find_existing_draft(client, draft_id).await?;
            resolve_existing_client_ts(existing.as_ref(), draft_id, "delete")?
        }
    };
    match client
        .call_form(
            "drafts.delete",
            &[
                ("draft_id", draft_id.to_string()),
                ("client_last_updated_ts", client_ts),
            ],
        )
        .await
    {
        Ok(_) => Ok(json!({ "draftId": draft_id, "deleted": true })),
        Err(err) if err.code == "DRAFT_CONFLICT" => {
            Err(enrich_draft_conflict(client, err, draft_id, None, provided_last_updated).await)
        }
        Err(err) => Err(err),
    }
}

async fn handle_attached_draft_conflict(
    client: &SlackClient,
    err: Failure,
    channel_id: &str,
    thread_ts: Option<&str>,
    payload: &DraftPayload<'_>,
    replace_existing: bool,
) -> Result<Value, Failure> {
    let existing = find_attached_draft(client, channel_id, thread_ts)
        .await
        .ok()
        .flatten();
    if replace_existing {
        let Some(existing) = existing else {
            return Err(Failure::new(
                "DRAFT_CONFLICT",
                "An active draft already exists for this destination (attached_draft_exists), but it could not be located to replace.",
            ));
        };
        let draft_id = existing["id"].as_str().unwrap_or_default().to_string();
        let client_ts = resolve_existing_client_ts(Some(&existing), &draft_id, "replace")?;
        let updated =
            perform_draft_update(client, &draft_id, client_ts, payload, Some(&existing)).await?;
        return Ok(json!({ "draft": updated, "replaced": true }));
    }
    if let Some(existing) = existing
        && let Some(id) = existing["id"].as_str().filter(|s| !s.is_empty())
    {
        let ts_hint = valid_slack_ts(existing["last_updated_ts"].as_str())
            .map(|ts| format!(", lastUpdatedTs: {ts}"))
            .unwrap_or_default();
        return Err(Failure::new(
            "DRAFT_CONFLICT",
            &format!(
                "An active draft already exists for this destination (attached_draft_exists; draftId: {id}{ts_hint}). Call slack_update_draft or set replaceExisting=true to replace it."
            ),
        ));
    }
    Err(err)
}

async fn perform_draft_update(
    client: &SlackClient,
    draft_id: &str,
    client_ts: String,
    payload: &DraftPayload<'_>,
    existing: Option<&Value>,
) -> Result<Value, Failure> {
    let file_ids = existing
        .and_then(|d| d.get("file_ids"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut params = vec![
        ("draft_id", draft_id.to_string()),
        ("client_last_updated_ts", client_ts),
        ("destinations", payload.destinations.to_string()),
        ("blocks", payload.blocks.to_string()),
        ("file_ids", file_ids.to_string()),
    ];
    if let Some(scheduled) = payload.scheduled {
        params.push(("date_scheduled", scheduled.to_string()));
    }
    if let Some(from_composer) = existing.and_then(|d| d["is_from_composer"].as_bool()) {
        params.push(("is_from_composer", from_composer.to_string()));
    }
    let resp = client.call_form("drafts.update", &params).await?;
    Ok(if resp["draft"].is_object() {
        normalize::normalize_draft(&resp["draft"])
    } else {
        json!({ "draftId": draft_id })
    })
}

async fn resolve_update_destinations(
    client: &SlackClient,
    existing: Option<&Value>,
    channel: Option<&str>,
    thread_ts: Option<&str>,
    broadcast: Option<bool>,
) -> Result<Value, Failure> {
    if let Some(channel) = channel {
        let channel_id = client.resolve_channel(channel).await?;
        return Ok(drafts::build_destinations(
            &channel_id,
            thread_ts,
            broadcast.unwrap_or(false),
        ));
    }
    let mut sanitized = existing
        .and_then(|d| d.get("destinations"))
        .map(drafts::sanitize_destinations)
        .unwrap_or_default();
    if sanitized.is_empty() {
        return Err(Failure::new(
            "INVALID_INPUT",
            "Specify 'channel' when updating a draft whose destinations cannot be loaded.",
        ));
    }
    if let Some(first) = sanitized.first_mut().and_then(Value::as_object_mut)
        && (thread_ts.is_some() || broadcast.is_some())
    {
        if let Some(ts) = thread_ts {
            first.insert("thread_ts".into(), json!(ts));
        }
        let has_thread = first
            .get("thread_ts")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let effective_broadcast = broadcast.unwrap_or_else(|| {
            first
                .get("broadcast")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
        if has_thread && effective_broadcast {
            first.insert("broadcast".into(), json!(true));
        } else {
            first.remove("broadcast");
        }
    }
    Ok(Value::Array(sanitized))
}

fn parse_caller_client_ts(provided: Option<&str>) -> Result<Option<String>, Failure> {
    let Some(ts) = provided else {
        return Ok(None);
    };
    drafts::next_client_last_updated_ts(ts)
        .map(Some)
        .ok_or_else(|| {
            Failure::new(
                "INVALID_INPUT",
                "Field 'lastUpdatedTs' must be a Slack timestamp (e.g. 1795000000.000100).",
            )
        })
}

fn resolve_existing_client_ts(
    existing: Option<&Value>,
    draft_id: &str,
    action: &str,
) -> Result<String, Failure> {
    let raw = existing
        .and_then(|d| d["last_updated_ts"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Failure::new(
                "NOT_FOUND",
                &format!("Could not find active draft {draft_id} to {action}."),
            )
        })?;
    drafts::next_client_last_updated_ts(raw).ok_or_else(|| {
        Failure::new(
            "INVALID_RESPONSE",
            "Slack returned an invalid last_updated_ts for the draft.",
        )
    })
}

async fn enrich_draft_conflict(
    client: &SlackClient,
    mut err: Failure,
    draft_id: &str,
    existing: Option<&Value>,
    provided: Option<&str>,
) -> Failure {
    if err.message.contains("latest lastUpdatedTs:") {
        return err;
    }
    let existing_ts = valid_slack_ts(existing.and_then(|d| d["last_updated_ts"].as_str()));
    let latest = match (existing_ts, provided) {
        (Some(ts), Some(p)) if ts != p => Some(ts.to_string()),
        _ => find_existing_draft(client, draft_id)
            .await
            .ok()
            .flatten()
            .and_then(|d| valid_slack_ts(d["last_updated_ts"].as_str()).map(ToString::to_string))
            .or_else(|| existing_ts.map(ToString::to_string)),
    };
    if let Some(ts) = latest {
        err.message
            .push_str(&format!(" (latest lastUpdatedTs: {ts})"));
    }
    err
}

fn valid_slack_ts(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|s| drafts::next_client_last_updated_ts(s).is_some())
}

fn is_attached_draft_conflict(err: &Failure) -> bool {
    err.code == "DRAFT_CONFLICT" && err.message.contains("attached_draft_exists")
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
    if let Some(found) =
        find_active_draft(client, true, |d| d["id"].as_str() == Some(draft_id)).await?
    {
        return Ok(Some(found));
    }
    // Fall back without is_active=true in case Slack excludes a scheduled draft from the active-only filter.
    find_active_draft(client, false, |d| d["id"].as_str() == Some(draft_id)).await
}

async fn find_attached_draft(
    client: &SlackClient,
    channel_id: &str,
    thread_ts: Option<&str>,
) -> Result<Option<Value>, Failure> {
    let target_thread = thread_ts.map(str::trim).filter(|s| !s.is_empty());
    find_active_draft(client, true, |d| {
        if d["date_scheduled"].as_u64().unwrap_or(0) > 0 {
            return false;
        }
        let Some(first) = d["destinations"].as_array().and_then(|a| a.first()) else {
            return false;
        };
        let ch = first["channel_id"].as_str().map(str::trim);
        let th = first["thread_ts"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        ch == Some(channel_id) && th == target_thread
    })
    .await
}

async fn find_active_draft(
    client: &SlackClient,
    active_only: bool,
    predicate: impl Fn(&Value) -> bool,
) -> Result<Option<Value>, Failure> {
    let mut cursor = String::new();
    for _ in 0..MAX_DRAFTS_PAGES {
        let resp = fetch_drafts_page(client, &cursor, active_only).await?;
        if let Some(found) = resp["drafts"].as_array().and_then(|list| {
            list.iter()
                .filter(|d| d["is_deleted"].as_bool() != Some(true))
                .filter(|d| d["is_sent"].as_bool() != Some(true))
                .find(|d| predicate(d))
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

async fn fetch_drafts_page(
    client: &SlackClient,
    cursor: &str,
    active_only: bool,
) -> Result<Value, Failure> {
    let mut params = vec![("limit", "100".to_string())];
    if active_only {
        params.push(("is_active", "true".to_string()));
    }
    if !cursor.is_empty() {
        params.push(("cursor", cursor.to_string()));
    }
    client.call_form("drafts.list", &params).await
}

fn extract_drafts_next_cursor(resp: &Value) -> Option<&str> {
    resp["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| resp["next_cursor"].as_str().filter(|s| !s.is_empty()))
}
