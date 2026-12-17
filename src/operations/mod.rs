mod drafts;
mod file_media;
mod files;
mod read;
mod write;

use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use rmcp::model::{ContentBlock, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::{client::SlackClient, error::Failure};

pub struct ToolOutput {
    pub data: Value,
    pub extra_content: Vec<ContentBlock>,
}

impl ToolOutput {
    pub fn json(data: Value) -> Self {
        Self {
            data,
            extra_content: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    ReadOnly,
    WriteAdditive,
    WriteIdempotent,
    WriteOverwrite,
    DestructiveIdempotent,
}

struct ToolSpec {
    name: &'static str,
    description: &'static str,
    mode: Mode,
    schema: fn() -> Value,
}

const SPECS: &[ToolSpec] = &[
    ToolSpec {
        name: "slack_list_channels",
        description: "List Slack channels and DMs (public_channel, private_channel, im, mpim). Defaults to joined conversations; set joinedOnly=false to list workspace channels.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "types": { "type": "string", "description": "Comma-separated types: public_channel,private_channel,im,mpim" },
                    "joinedOnly": { "type": "boolean", "description": "List only joined conversations (default: true)" },
                    "excludeArchived": { "type": "boolean", "description": "Exclude archived channels (default: true)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "cursor": { "type": "string" }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_find_channel",
        description: "Find Slack channels by partial name, topic, or purpose.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }),
                &["query"],
            )
        },
    },
    ToolSpec {
        name: "slack_get_channel_info",
        description: "Get metadata for a Slack channel or DM (accepts ID, #channel-name, @user, or U... ID).",
        mode: Mode::ReadOnly,
        schema: || obj(json!({ "channel": { "type": "string" } }), &["channel"]),
    },
    ToolSpec {
        name: "slack_list_channel_members",
        description: "List members of a Slack channel with resolved names when available.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "cursor": { "type": "string" }
                }),
                &["channel"],
            )
        },
    },
    ToolSpec {
        name: "slack_get_history",
        description: "Read recent messages from a Slack channel or DM (ID, #channel-name, @user, or U... ID) without marking them read.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "cursor": { "type": "string" },
                    "oldest": { "type": "string", "description": "Only messages after this Slack ts" },
                    "latest": { "type": "string", "description": "Only messages before this Slack ts" },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 40000 }
                }),
                &["channel"],
            )
        },
    },
    ToolSpec {
        name: "slack_get_thread",
        description: "Read a Slack thread (root message and replies) by channel and threadTs.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "threadTs": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "cursor": { "type": "string" },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 40000 }
                }),
                &["channel", "threadTs"],
            )
        },
    },
    ToolSpec {
        name: "slack_get_message",
        description: "Read one specific Slack message by channel and message ts.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 40000 }
                }),
                &["channel", "ts"],
            )
        },
    },
    ToolSpec {
        name: "slack_open_link",
        description: "Open a Slack message URL (https://<workspace>.slack.com/archives/<channel>/p<digits>) and return the referenced message (plus thread replies when includeThread=true).",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "url": { "type": "string" },
                    "includeThread": { "type": "boolean" },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 40000 }
                }),
                &["url"],
            )
        },
    },
    ToolSpec {
        name: "slack_search_messages",
        description: "Search Slack messages across channels and DMs. Supports native Slack operators plus optional channel, from, after, and before filters.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string" },
                    "channel": { "type": "string", "description": "Optional channel name or ID filter" },
                    "from": { "type": "string", "description": "Optional sender username or user ID" },
                    "after": { "type": "string", "description": "Optional YYYY-MM-DD lower bound" },
                    "before": { "type": "string", "description": "Optional YYYY-MM-DD upper bound" },
                    "sort": { "type": "string", "enum": ["score", "timestamp"] },
                    "sortDir": { "type": "string", "enum": ["asc", "desc"] },
                    "count": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "page": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 40000 }
                }),
                &["query"],
            )
        },
    },
    ToolSpec {
        name: "slack_search_files",
        description: "Search files shared across the Slack workspace.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string" },
                    "count": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "page": { "type": "integer", "minimum": 1, "maximum": 100 }
                }),
                &["query"],
            )
        },
    },
    ToolSpec {
        name: "slack_get_file",
        description: "Inspect or read a Slack file or image by fileId or Slack file permalink. In 'auto' mode (default), returns MCP image content for png/jpeg/gif/webp, inline UTF-8 text for text/code/snippets, and metadata for other binaries. Use mode='metadata' to skip downloading bytes, or mode='download' to save up to 8 MiB into a private temporary directory (0700/0600) and return localPath.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "fileId": { "type": "string", "description": "Slack file ID (e.g. F0123456789). Provide either fileId or url." },
                    "url": { "type": "string", "description": "Slack file permalink (https://<workspace>.slack.com/files/<user>/<file_id>/...). Provide either fileId or url." },
                    "mode": { "type": "string", "enum": ["auto", "metadata", "download"], "description": "Delivery mode (default: auto)" },
                    "variant": { "type": "string", "enum": ["original", "thumb_1024", "thumb_720", "thumb_360"], "description": "Image variant to fetch (default: original)" },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 200000, "description": "Maximum UTF-8 characters returned for inline text files (default: 40000)" }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_get_unread",
        description: "List unread counts and mentions across Slack channels, DMs, MPIMs, and threads. Set includeMessages=true to fetch recent unread messages for top unread conversations.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "includeMessages": { "type": "boolean" },
                    "maxConversations": { "type": "integer", "minimum": 1, "maximum": 20 },
                    "messageLimit": { "type": "integer", "minimum": 1, "maximum": 50 },
                    "maxContentChars": { "type": "integer", "minimum": 50, "maximum": 40000 }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_search_users",
        description: "Search Slack users by display name, real name, username, or email.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "query": { "type": "string" },
                    "includeDeactivated": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }),
                &["query"],
            )
        },
    },
    ToolSpec {
        name: "slack_get_user",
        description: "Get profile details for a Slack user by user ID.",
        mode: Mode::ReadOnly,
        schema: || obj(json!({ "userId": { "type": "string" } }), &["userId"]),
    },
    ToolSpec {
        name: "slack_list_usergroups",
        description: "List Slack user groups (@team handles).",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "includeUsers": { "type": "boolean" },
                    "includeDisabled": { "type": "boolean" }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_get_reactions",
        description: "Get emoji reactions on a Slack message.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" }
                }),
                &["channel", "ts"],
            )
        },
    },
    ToolSpec {
        name: "slack_list_saved",
        description: "List saved / Later items in Slack.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "cursor": { "type": "string" }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_list_drafts",
        description: "List unsent native message drafts in Slack's Drafts & Sent view.",
        mode: Mode::ReadOnly,
        schema: || {
            obj(
                json!({
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "includeSent": { "type": "boolean" },
                    "includeBlocks": { "type": "boolean", "description": "Include the raw Slack Block Kit blocks array for each draft (default: false)" }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_create_draft",
        description: "Create a native Slack message draft in a channel, DM, or thread so the user can review and send it from Slack's composer or Drafts & Sent. When dateScheduled is set, Slack creates a detached scheduled draft and automatically sends it at that time unless edited or deleted. Otherwise fails with DRAFT_CONFLICT if an active draft already exists for the destination unless replaceExisting is true.",
        mode: Mode::WriteAdditive,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string", "description": "Target channel ID, #channel-name, @user, or U... ID" },
                    "text": { "type": "string", "description": "Draft text in Slack mrkdwn (*bold*, _italic_, ~strike~, `code`, ```code```, > quote, - / 1. lists, <url|label>, <@U...>, <#C...>, :emoji:); automatically converted to native rich_text blocks unless blocks is also provided" },
                    "blocks": { "type": "array", "description": "Optional explicit Slack Block Kit blocks array (overrides text conversion)" },
                    "threadTs": { "type": "string", "description": "Optional parent message ts to create a thread reply draft" },
                    "broadcast": { "type": "boolean", "description": "Also send thread reply to channel" },
                    "dateScheduled": { "type": "integer", "minimum": 1, "description": "Optional future Unix timestamp in seconds. Creates a detached scheduled draft that Slack will automatically send at that time unless edited or deleted (does not replace an attached composer draft)." },
                    "replaceExisting": { "type": "boolean", "description": "If true and an active draft already exists for the same channel and thread, update it instead of failing (default: false)" }
                }),
                &["channel"],
            )
        },
    },
    ToolSpec {
        name: "slack_update_draft",
        description: "Update an existing native Slack draft by draftId. Automatically fetches current lastUpdatedTs and destination if omitted (sanitizing read-only destination fields).",
        mode: Mode::WriteOverwrite,
        schema: || {
            obj(
                json!({
                    "draftId": { "type": "string" },
                    "text": { "type": "string", "description": "Replacement text in Slack mrkdwn (*bold*, _italic_, ~strike~, `code`, ```code```, > quote, - / 1. lists, <url|label>, <@U...>, <#C...>, :emoji:); converted to native rich_text blocks unless blocks is provided" },
                    "blocks": { "type": "array", "description": "Optional explicit Slack Block Kit blocks array (overrides text conversion)" },
                    "channel": { "type": "string", "description": "Optional replacement channel ID, #name, or @user (replaces the full destination, so pass threadTs again to keep a thread reply)" },
                    "threadTs": { "type": "string" },
                    "broadcast": { "type": "boolean" },
                    "lastUpdatedTs": { "type": "string", "description": "Optional concurrency timestamp from slack_list_drafts / slack_create_draft / slack_update_draft (6-decimal Slack ts; incremented internally by 1 microsecond)" }
                }),
                &["draftId"],
            )
        },
    },
    ToolSpec {
        name: "slack_delete_draft",
        description: "Delete an existing native Slack draft by draftId. Automatically fetches current lastUpdatedTs if omitted.",
        mode: Mode::DestructiveIdempotent,
        schema: || {
            obj(
                json!({
                    "draftId": { "type": "string" },
                    "lastUpdatedTs": { "type": "string", "description": "Optional concurrency timestamp from slack_list_drafts (6-decimal Slack ts; incremented internally by 1 microsecond)" }
                }),
                &["draftId"],
            )
        },
    },
    ToolSpec {
        name: "slack_send_message",
        description: "Send a message to a Slack channel, DM, or thread immediately.",
        mode: Mode::WriteAdditive,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "text": { "type": "string", "description": "Message text in Slack mrkdwn (*bold*, _italic_, ~strike~, `code`, ```code```, > quote, <url|label>, <@U...>, <#C...>)" },
                    "blocks": { "type": "array" },
                    "threadTs": { "type": "string" },
                    "replyBroadcast": { "type": "boolean" },
                    "unfurlLinks": { "type": "boolean" }
                }),
                &["channel", "text"],
            )
        },
    },
    ToolSpec {
        name: "slack_update_message",
        description: "Edit an existing Slack message by channel and ts.",
        mode: Mode::DestructiveIdempotent,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" },
                    "text": { "type": "string", "description": "Replacement message text in Slack mrkdwn (*bold*, _italic_, ~strike~, `code`, ```code```, > quote, <url|label>, <@U...>, <#C...>)" },
                    "blocks": { "type": "array" }
                }),
                &["channel", "ts", "text"],
            )
        },
    },
    ToolSpec {
        name: "slack_delete_message",
        description: "Delete a Slack message by channel and ts.",
        mode: Mode::DestructiveIdempotent,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" }
                }),
                &["channel", "ts"],
            )
        },
    },
    ToolSpec {
        name: "slack_add_reaction",
        description: "Add an emoji reaction to a Slack message (emoji name with or without colons).",
        mode: Mode::WriteIdempotent,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" },
                    "emoji": { "type": "string" }
                }),
                &["channel", "ts", "emoji"],
            )
        },
    },
    ToolSpec {
        name: "slack_remove_reaction",
        description: "Remove an emoji reaction from a Slack message.",
        mode: Mode::DestructiveIdempotent,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" },
                    "emoji": { "type": "string" }
                }),
                &["channel", "ts", "emoji"],
            )
        },
    },
    ToolSpec {
        name: "slack_mark_read",
        description: "Mark a Slack channel or DM as read up to the specified message ts.",
        mode: Mode::WriteIdempotent,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" }
                }),
                &["channel", "ts"],
            )
        },
    },
    ToolSpec {
        name: "slack_open_dm",
        description: "Open or resolve a direct message (or group DM) channel ID for one or more user IDs.",
        mode: Mode::WriteIdempotent,
        schema: || {
            obj(
                json!({
                    "users": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 8
                    }
                }),
                &["users"],
            )
        },
    },
];

pub fn tools() -> Vec<Tool> {
    SPECS
        .iter()
        .map(|spec| {
            let schema = (spec.schema)().as_object().cloned().unwrap_or_default();
            let annotations = match spec.mode {
                Mode::ReadOnly => ToolAnnotations::new()
                    .read_only(true)
                    .destructive(false)
                    .idempotent(true)
                    .open_world(true),
                Mode::WriteAdditive => ToolAnnotations::new()
                    .read_only(false)
                    .destructive(false)
                    .idempotent(false)
                    .open_world(true),
                Mode::WriteIdempotent => ToolAnnotations::new()
                    .read_only(false)
                    .destructive(false)
                    .idempotent(true)
                    .open_world(true),
                Mode::WriteOverwrite => ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .idempotent(false)
                    .open_world(true),
                Mode::DestructiveIdempotent => ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .idempotent(true)
                    .open_world(true),
            };
            Tool::new(spec.name, spec.description, schema).with_annotations(annotations)
        })
        .collect()
}

fn allowed_fields() -> &'static HashMap<&'static str, HashSet<String>> {
    static FIELDS: OnceLock<HashMap<&'static str, HashSet<String>>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        SPECS
            .iter()
            .map(|spec| {
                let keys = (spec.schema)()["properties"]
                    .as_object()
                    .map(|obj| obj.keys().cloned().collect())
                    .unwrap_or_default();
                (spec.name, keys)
            })
            .collect()
    })
}

pub async fn execute(client: &SlackClient, name: &str, args: Value) -> Result<Value, Failure> {
    execute_with_content(client, name, args)
        .await
        .map(|out| out.data)
}

pub async fn execute_with_content(
    client: &SlackClient,
    name: &str,
    args: Value,
) -> Result<ToolOutput, Failure> {
    let map = args
        .as_object()
        .ok_or_else(|| Failure::new("INVALID_INPUT", "Tool arguments must be a JSON object."))?;
    let Some(allowed) = allowed_fields().get(name) else {
        return Err(Failure::new(
            "UNKNOWN_TOOL",
            &format!("Unknown Slack MCP tool: {name}."),
        ));
    };
    for key in map.keys() {
        if !allowed.contains(key) {
            return Err(Failure::new(
                "INVALID_INPUT",
                &format!("Unknown field '{key}' for tool '{name}'."),
            ));
        }
    }
    if name == "slack_get_file" {
        return files::get_file(client, map).await;
    }
    let data = match name {
        "slack_list_channels" => read::list_channels(client, map).await,
        "slack_find_channel" => read::find_channel(client, map).await,
        "slack_get_channel_info" => read::get_channel_info(client, map).await,
        "slack_list_channel_members" => read::list_channel_members(client, map).await,
        "slack_get_history" => read::get_history(client, map).await,
        "slack_get_thread" => read::get_thread(client, map).await,
        "slack_get_message" => read::get_message(client, map).await,
        "slack_open_link" => read::open_link(client, map).await,
        "slack_search_messages" => read::search_messages(client, map).await,
        "slack_search_files" => read::search_files(client, map).await,
        "slack_get_unread" => read::get_unread(client, map).await,
        "slack_search_users" => read::search_users(client, map).await,
        "slack_get_user" => read::get_user(client, map).await,
        "slack_list_usergroups" => read::list_usergroups(client, map).await,
        "slack_get_reactions" => read::get_reactions(client, map).await,
        "slack_list_saved" => read::list_saved(client, map).await,
        "slack_list_drafts" => drafts::list_drafts(client, map).await,
        "slack_create_draft" => drafts::create_draft(client, map).await,
        "slack_update_draft" => drafts::update_draft(client, map).await,
        "slack_delete_draft" => drafts::delete_draft(client, map).await,
        "slack_send_message" => write::send_message(client, map).await,
        "slack_update_message" => write::update_message(client, map).await,
        "slack_delete_message" => write::delete_message(client, map).await,
        "slack_add_reaction" => write::add_reaction(client, map).await,
        "slack_remove_reaction" => write::remove_reaction(client, map).await,
        "slack_mark_read" => write::mark_read(client, map).await,
        "slack_open_dm" => write::open_dm(client, map).await,
        _ => Err(Failure::new(
            "UNKNOWN_TOOL",
            &format!("Unknown Slack MCP tool: {name}."),
        )),
    }?;
    Ok(ToolOutput::json(data))
}

pub(crate) fn req_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, Failure> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Failure::new(
                "INVALID_INPUT",
                &format!("Field '{key}' must be a non-empty string."),
            )
        })
}

pub(crate) fn opt_str<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(_) => Err(Failure::new(
            "INVALID_INPUT",
            &format!("Field '{key}' must be a string."),
        )),
    }
}

pub(crate) fn opt_bool(
    map: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(Failure::new(
            "INVALID_INPUT",
            &format!("Field '{key}' must be a boolean."),
        )),
    }
}

pub(crate) fn opt_u64(
    map: &Map<String, Value>,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let n = value.as_u64().ok_or_else(|| {
                Failure::new(
                    "INVALID_INPUT",
                    &format!("Field '{key}' must be an integer between {min} and {max}."),
                )
            })?;
            if !(min..=max).contains(&n) {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    &format!("Field '{key}' must be between {min} and {max}."),
                ));
            }
            Ok(n)
        }
    }
}

pub(crate) fn req_text<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, Failure> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            Failure::new(
                "INVALID_INPUT",
                &format!("Field '{key}' must be a non-empty string."),
            )
        })
}

pub(crate) fn opt_text<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok((!s.trim().is_empty()).then_some(s.as_str())),
        Some(_) => Err(Failure::new(
            "INVALID_INPUT",
            &format!("Field '{key}' must be a string."),
        )),
    }
}

pub(crate) fn opt_bool_explicit(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(Failure::new(
            "INVALID_INPUT",
            &format!("Field '{key}' must be a boolean."),
        )),
    }
}

pub(crate) fn opt_u64_positive(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().filter(|&n| n >= 1).map(Some).ok_or_else(|| {
            Failure::new(
                "INVALID_INPUT",
                &format!("Field '{key}' must be a positive integer."),
            )
        }),
    }
}

pub(crate) fn opt_enum<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    allowed: &[&str],
    default: &'a str,
) -> Result<&'a str, Failure> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(s.as_str()),
        Some(_) => Err(Failure::new(
            "INVALID_INPUT",
            &format!("Field '{key}' must be one of: {}.", allowed.join(", ")),
        )),
    }
}

pub(crate) fn opt_date_ymd<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, Failure> {
    let Some(raw) = opt_str(map, key)? else {
        return Ok(None);
    };
    if is_valid_ymd(raw) {
        Ok(Some(raw))
    } else {
        Err(Failure::new(
            "INVALID_INPUT",
            &format!("Field '{key}' must be a valid YYYY-MM-DD date."),
        ))
    }
}

fn is_valid_ymd(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let Ok(year) = value[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..10].parse::<u32>() else {
        return false;
    };
    if year < 1970 || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= max_day
}

pub(crate) fn opt_blocks(
    map: &Map<String, Value>,
    require_non_empty: bool,
) -> Result<Option<&Value>, Failure> {
    match map.get("blocks") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let Some(arr) = value.as_array() else {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "Field 'blocks' must be a JSON array.",
                ));
            };
            if require_non_empty && arr.is_empty() {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "Field 'blocks' must be a non-empty JSON array.",
                ));
            }
            Ok(Some(value))
        }
    }
}

pub(crate) fn opt_max_chars(map: &Map<String, Value>) -> Result<Option<usize>, Failure> {
    match map.get("maxContentChars") {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(
            opt_u64(map, "maxContentChars", 4000, 50, 40_000)? as usize
        )),
    }
}

fn obj(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}
