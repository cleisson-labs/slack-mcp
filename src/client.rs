use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::redirect::Policy;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::{auth, config::Config, error::Failure};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_RATE_LIMIT_RETRIES: usize = 2;
const MAX_RETRY_AFTER_SECS: u64 = 5;

const ALLOWED_METHODS: &[&str] = &[
    "auth.test",
    "chat.delete",
    "chat.postMessage",
    "chat.update",
    "client.counts",
    "conversations.history",
    "conversations.info",
    "conversations.list",
    "conversations.mark",
    "conversations.members",
    "conversations.open",
    "conversations.replies",
    "drafts.create",
    "drafts.delete",
    "drafts.list",
    "drafts.update",
    "reactions.add",
    "reactions.get",
    "reactions.remove",
    "saved.list",
    "search.files",
    "search.messages",
    "usergroups.list",
    "users.conversations",
    "users.info",
    "users.list",
];

#[derive(Default)]
struct DirectoryCache {
    workspace_url: Option<String>,
    users_fetched_at: Option<Instant>,
    users: Vec<Value>,
    user_names: HashMap<String, String>,
    channels_fetched_at: Option<Instant>,
    channels: Vec<Value>,
}

#[derive(Clone)]
pub struct SlackClient {
    config: Config,
    http: reqwest::Client,
    cache: Arc<RwLock<DirectoryCache>>,
}

impl SlackClient {
    pub fn new(mut config: Config) -> Result<Self, Failure> {
        config.api_base = crate::config::validate_api_base(&config.api_base)?;
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(config.request_timeout)
            .user_agent(format!("slack-mcp/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| Failure::new("HTTP_INIT", "Failed to initialize Slack HTTP client."))?;
        Ok(Self {
            config,
            http,
            cache: Arc::new(RwLock::new(DirectoryCache::default())),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub async fn workspace_url(&self) -> Option<String> {
        {
            let guard = self.cache.read().await;
            if guard.workspace_url.is_some() {
                return guard.workspace_url.clone();
            }
        }
        if let Ok(auth_resp) = self.call_form("auth.test", &[]).await
            && let Some(url) = auth_resp["url"].as_str()
        {
            let mut guard = self.cache.write().await;
            guard.workspace_url = Some(url.to_string());
            return guard.workspace_url.clone();
        }
        None
    }

    pub async fn call_form(
        &self,
        method: &str,
        params: &[(&str, String)],
    ) -> Result<Value, Failure> {
        if !ALLOWED_METHODS.contains(&method) {
            return Err(Failure::new(
                "DISALLOWED_METHOD",
                "Requested Slack API method is not in the allowlist.",
            ));
        }
        let (creds, _) = auth::load_credentials(&self.config)?;
        let endpoint = format!("{}/api/{method}", self.config.api_base);
        let encoded_form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())))
            .finish();

        for attempt in 0..=MAX_RATE_LIMIT_RETRIES {
            let response = self
                .http
                .post(&endpoint)
                .header("Authorization", format!("Bearer {}", creds.xoxc))
                .header("Cookie", format!("d={}", creds.xoxd))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encoded_form.clone())
                .send()
                .await
                .map_err(|err| {
                    if err.is_timeout() {
                        Failure::new("TIMEOUT", "Slack API request timed out.")
                    } else {
                        Failure::new("NETWORK_ERROR", "Could not reach the Slack API.")
                    }
                })?;

            let status = response.status();
            if status.as_u16() == 429 && attempt < MAX_RATE_LIMIT_RETRIES {
                let wait = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(1)
                    .min(MAX_RETRY_AFTER_SECS);
                tokio::time::sleep(Duration::from_secs(wait.max(1))).await;
                continue;
            }

            if status.is_redirection() {
                return Err(Failure::new(
                    "HTTP_REDIRECT_BLOCKED",
                    "Slack API returned a redirect; redirects are blocked to protect credentials.",
                ));
            }

            let body = read_bounded_body(response).await?;
            if status.as_u16() == 429 {
                return Err(Failure::new(
                    "RATE_LIMITED",
                    "Slack API rate limit exceeded. Wait briefly and retry.",
                ));
            }
            if !status.is_success() {
                return Err(Failure::new(
                    "HTTP_ERROR",
                    &format!("Slack API returned HTTP {}.", status.as_u16()),
                ));
            }

            let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
                Failure::new("INVALID_RESPONSE", "Slack API returned non-JSON output.")
            })?;

            if parsed["ok"].as_bool() == Some(true) {
                if method == "auth.test"
                    && let Some(url) = parsed["url"].as_str()
                {
                    let mut guard = self.cache.write().await;
                    guard.workspace_url = Some(url.to_string());
                }
                return Ok(parsed);
            }

            let err_code = parsed["error"].as_str().unwrap_or("unknown_error");
            if err_code == "ratelimited" && attempt < MAX_RATE_LIMIT_RETRIES {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            return Err(map_slack_error(method, err_code, &parsed));
        }

        Err(Failure::new(
            "RATE_LIMITED",
            "Slack API rate limit exceeded after retries.",
        ))
    }

    pub async fn users_directory(&self) -> Result<(Vec<Value>, HashMap<String, String>), Failure> {
        {
            let guard = self.cache.read().await;
            if guard
                .users_fetched_at
                .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return Ok((guard.users.clone(), guard.user_names.clone()));
            }
        }
        let mut users = Vec::new();
        let mut cursor = String::new();
        for _ in 0..10 {
            let mut params = vec![("limit", "200".to_string())];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let resp = self.call_form("users.list", &params).await?;
            if let Some(members) = resp["members"].as_array() {
                users.extend(members.iter().cloned());
            }
            let next = resp["response_metadata"]["next_cursor"]
                .as_str()
                .unwrap_or_default();
            if next.is_empty() {
                break;
            }
            cursor = next.to_string();
        }
        let mut names = HashMap::new();
        for user in &users {
            if let Some(id) = user["id"].as_str() {
                let label = user["profile"]["display_name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        user["profile"]["real_name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| user["name"].as_str())
                    .unwrap_or(id);
                names.insert(id.to_string(), label.to_string());
            }
        }
        let mut guard = self.cache.write().await;
        guard.users = users.clone();
        guard.user_names = names.clone();
        guard.users_fetched_at = Some(Instant::now());
        Ok((users, names))
    }

    pub async fn user_names_best_effort(&self) -> HashMap<String, String> {
        self.users_directory()
            .await
            .map(|(_, names)| names)
            .unwrap_or_default()
    }

    pub async fn joined_channels_cached(&self) -> Result<Vec<Value>, Failure> {
        {
            let guard = self.cache.read().await;
            if guard
                .channels_fetched_at
                .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return Ok(guard.channels.clone());
            }
        }
        let mut channels = Vec::new();
        let mut cursor = String::new();
        for _ in 0..10 {
            let mut params = vec![
                (
                    "types",
                    "public_channel,private_channel,im,mpim".to_string(),
                ),
                ("exclude_archived", "true".to_string()),
                ("limit", "200".to_string()),
            ];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let resp = self.call_form("users.conversations", &params).await?;
            if let Some(items) = resp["channels"].as_array() {
                channels.extend(items.iter().cloned());
            }
            let next = resp["response_metadata"]["next_cursor"]
                .as_str()
                .unwrap_or_default();
            if next.is_empty() {
                break;
            }
            cursor = next.to_string();
        }
        let mut guard = self.cache.write().await;
        guard.channels = channels.clone();
        guard.channels_fetched_at = Some(Instant::now());
        Ok(channels)
    }

    /// Resolves a channel ID (`C...`/`G...`/`D...`), `#channel-name`, `@username`, or `U...` user ID to a channel ID.
    pub async fn resolve_channel(&self, raw: &str) -> Result<String, Failure> {
        let target = raw.trim();
        if target.is_empty() {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Channel identifier cannot be empty.",
            ));
        }
        if is_channel_id(target) {
            return Ok(target.to_string());
        }
        if is_user_id(target) {
            return self.open_dm_channel(&[target.to_string()]).await;
        }
        if let Some(handle) = target.strip_prefix('@') {
            let needle = handle.trim().to_ascii_lowercase();
            let (users, _) = self.users_directory().await?;
            let matched = users.iter().find(|u| user_matches_exact(u, &needle));
            let user_id = matched.and_then(|u| u["id"].as_str()).ok_or_else(|| {
                Failure::new(
                    "NOT_FOUND",
                    &format!("Could not find Slack user @{handle}."),
                )
            })?;
            return self.open_dm_channel(&[user_id.to_string()]).await;
        }
        let name = target
            .strip_prefix('#')
            .unwrap_or(target)
            .to_ascii_lowercase();
        let channels = self.joined_channels_cached().await?;
        if let Some(id) = find_channel_by_name(&channels, &name) {
            return Ok(id);
        }
        // Fallback: check public workspace channels.
        let resp = self
            .call_form(
                "conversations.list",
                &[
                    ("types", "public_channel,private_channel".into()),
                    ("exclude_archived", "true".into()),
                    ("limit", "200".into()),
                ],
            )
            .await?;
        if let Some(items) = resp["channels"].as_array()
            && let Some(id) = find_channel_by_name(items, &name)
        {
            return Ok(id);
        }
        Err(Failure::new(
            "NOT_FOUND",
            &format!("Could not resolve Slack channel '{target}'."),
        ))
    }

    pub async fn open_dm_channel(&self, user_ids: &[String]) -> Result<String, Failure> {
        let joined = user_ids.join(",");
        let resp = self
            .call_form("conversations.open", &[("users", joined)])
            .await?;
        resp["channel"]["id"]
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| {
                Failure::new("INVALID_RESPONSE", "Slack did not return a DM channel ID.")
            })
    }
}

async fn read_bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Failure::new("NETWORK_ERROR", "Failed while reading Slack API response."))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Failure::new(
                "RESPONSE_TOO_LARGE",
                "Slack API response exceeded the 8 MiB safety limit.",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn map_slack_error(method: &str, err_code: &str, payload: &Value) -> Failure {
    match err_code {
        "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive"
        | "invalid_cookie" | "ekm_access_denied" => Failure::new(
            "AUTH_REQUIRED",
            &format!(
                "Slack rejected the session credentials ({err_code}). Refresh xoxc/xoxd tokens locally."
            ),
        ),
        "channel_not_found" | "message_not_found" | "user_not_found" | "draft_not_found" => {
            Failure::new("NOT_FOUND", &format!("Slack {method} failed: {err_code}."))
        }
        "draft_has_conflict" => Failure::new(
            "DRAFT_CONFLICT",
            "Draft was modified in Slack; fetch its latest lastUpdatedTs via slack_list_drafts and retry.",
        ),
        "not_in_channel"
        | "cant_update_message"
        | "cant_delete_message"
        | "restricted_action"
        | "missing_scope"
        | "not_allowed_token_type" => Failure::new(
            "PERMISSION_DENIED",
            &format!("Slack denied {method}: {err_code}."),
        ),
        "ratelimited" => Failure::new(
            "RATE_LIMITED",
            &format!("Slack rate-limited {method}. Retry shortly."),
        ),
        "invalid_arguments" | "no_text" | "msg_too_long" => {
            let detail = payload["response_metadata"]["messages"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str);
            let msg = match detail {
                Some(d) => format!("Slack {method} rejected arguments ({err_code}): {d}"),
                None => format!("Slack {method} rejected arguments: {err_code}."),
            };
            Failure::new("INVALID_INPUT", &msg)
        }
        _ => Failure::new(
            "SLACK_API_ERROR",
            &format!("Slack {method} failed: {err_code}."),
        ),
    }
}

pub(crate) fn is_channel_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 9
        && matches!(bytes[0], b'C' | b'G' | b'D')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub(crate) fn is_user_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 9
        && matches!(bytes[0], b'U' | b'W')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn find_channel_by_name(channels: &[Value], lower_name: &str) -> Option<String> {
    channels.iter().find_map(|ch| {
        let name = ch["name"].as_str()?;
        if name.eq_ignore_ascii_case(lower_name) {
            ch["id"].as_str().map(ToString::to_string)
        } else {
            None
        }
    })
}

fn user_matches_exact(user: &Value, needle: &str) -> bool {
    let profile = &user["profile"];
    [
        user["name"].as_str(),
        profile["display_name"].as_str(),
        profile["display_name_normalized"].as_str(),
        profile["real_name"].as_str(),
        profile["email"].as_str(),
    ]
    .into_iter()
    .flatten()
    .any(|candidate| candidate.eq_ignore_ascii_case(needle))
}
