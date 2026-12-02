mod read;
mod write;

use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::{client::SlackClient, error::Failure};

#[derive(Clone, Copy)]
enum Mode {
    ReadOnly,
    Write,
    Destructive,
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
                    "includeSent": { "type": "boolean" }
                }),
                &[],
            )
        },
    },
    ToolSpec {
        name: "slack_create_draft",
        description: "Create a native Slack message draft in a channel, DM, or thread so the user can review and send it from Slack's composer or Drafts & Sent.",
        mode: Mode::Write,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string", "description": "Target channel ID, #channel-name, @user, or U... ID" },
                    "text": { "type": "string", "description": "Draft message text (converted to rich_text blocks unless blocks is also provided)" },
                    "blocks": { "type": "array", "description": "Optional explicit Slack Block Kit blocks array" },
                    "threadTs": { "type": "string", "description": "Optional parent message ts to create a thread reply draft" },
                    "broadcast": { "type": "boolean", "description": "Also send thread reply to channel" },
                    "dateScheduled": { "type": "integer", "minimum": 1, "description": "Optional Unix timestamp in seconds to schedule the draft" }
                }),
                &["channel"],
            )
        },
    },
    ToolSpec {
        name: "slack_update_draft",
        description: "Update an existing native Slack draft by draftId. Automatically fetches current lastUpdatedTs and destination if omitted.",
        mode: Mode::Write,
        schema: || {
            obj(
                json!({
                    "draftId": { "type": "string" },
                    "text": { "type": "string" },
                    "blocks": { "type": "array" },
                    "channel": { "type": "string", "description": "Optional replacement channel ID, #name, or @user" },
                    "threadTs": { "type": "string" },
                    "broadcast": { "type": "boolean" },
                    "lastUpdatedTs": { "type": "string", "description": "Optional concurrency timestamp from slack_list_drafts" }
                }),
                &["draftId"],
            )
        },
    },
    ToolSpec {
        name: "slack_delete_draft",
        description: "Delete an existing native Slack draft by draftId. Automatically fetches current lastUpdatedTs if omitted.",
        mode: Mode::Destructive,
        schema: || {
            obj(
                json!({
                    "draftId": { "type": "string" },
                    "lastUpdatedTs": { "type": "string" }
                }),
                &["draftId"],
            )
        },
    },
    ToolSpec {
        name: "slack_send_message",
        description: "Send a message to a Slack channel, DM, or thread immediately.",
        mode: Mode::Write,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "text": { "type": "string" },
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
        mode: Mode::Write,
        schema: || {
            obj(
                json!({
                    "channel": { "type": "string" },
                    "ts": { "type": "string" },
                    "text": { "type": "string" },
                    "blocks": { "type": "array" }
                }),
                &["channel", "ts", "text"],
            )
        },
    },
    ToolSpec {
        name: "slack_delete_message",
        description: "Delete a Slack message by channel and ts.",
        mode: Mode::Destructive,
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
        mode: Mode::Write,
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
        mode: Mode::Write,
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
        mode: Mode::Write,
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
        mode: Mode::Write,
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
                Mode::Write => ToolAnnotations::new()
                    .read_only(false)
                    .destructive(false)
                    .idempotent(false)
                    .open_world(true),
                Mode::Destructive => ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .idempotent(false)
                    .open_world(true),
            };
            Tool::new(spec.name, spec.description, schema).with_annotations(annotations)
        })
        .collect()
}

pub async fn execute(client: &SlackClient, name: &str, args: Value) -> Result<Value, Failure> {
    let map = args
        .as_object()
        .ok_or_else(|| Failure::new("INVALID_INPUT", "Tool arguments must be a JSON object."))?;
    match name {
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
        "slack_list_drafts" => write::list_drafts(client, map).await,
        "slack_create_draft" => write::create_draft(client, map).await,
        "slack_update_draft" => write::update_draft(client, map).await,
        "slack_delete_draft" => write::delete_draft(client, map).await,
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
    }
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
