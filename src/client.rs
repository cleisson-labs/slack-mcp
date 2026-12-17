use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::redirect::Policy;
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};

use crate::{auth, config::Config, error::Failure};

pub(crate) const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(300);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_RATE_LIMIT_RETRIES: usize = 2;
const MAX_RETRY_AFTER_SECS: u64 = 5;
const MAX_DIRECTORY_PAGES: usize = 20;
const DIRECTORY_PAGE_LIMIT: &str = "1000";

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
    "files.info",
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct CredFingerprint {
    hash: u64,
    xoxc_len: usize,
    xoxd_len: usize,
}

impl CredFingerprint {
    fn from_creds(creds: &auth::Credentials) -> Self {
        let mut hasher = DefaultHasher::new();
        creds.xoxc.hash(&mut hasher);
        0u8.hash(&mut hasher);
        creds.xoxd.hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            xoxc_len: creds.xoxc.len(),
            xoxd_len: creds.xoxd.len(),
        }
    }
}

#[derive(Default)]
struct DirectoryCache {
    cred_fingerprint: Option<CredFingerprint>,
    workspace_url: Option<String>,
    workspace_url_fetched_at: Option<Instant>,
    users_fetched_at: Option<Instant>,
    users_failed_at: Option<Instant>,
    users_truncated: bool,
    users: Vec<Value>,
    user_names: HashMap<String, String>,
    channels_fetched_at: Option<Instant>,
    channels_truncated: bool,
    channels: Vec<Value>,
}

#[derive(Debug, Clone)]
pub struct DownloadedFile {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

#[derive(Clone)]
pub struct SlackClient {
    config: Config,
    http: reqwest::Client,
    cache: Arc<RwLock<DirectoryCache>>,
    users_refresh: Arc<Mutex<()>>,
    channels_refresh: Arc<Mutex<()>>,
    workspace_refresh: Arc<Mutex<()>>,
}

impl SlackClient {
    pub fn new(mut config: Config) -> Result<Self, Failure> {
        config.api_base = crate::config::validate_api_base(&config.api_base)?;
        let connect_timeout = Duration::from_secs(10).min(config.request_timeout);
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(connect_timeout)
            .timeout(config.request_timeout)
            .user_agent(format!("slack-mcp/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| Failure::new("HTTP_INIT", "Failed to initialize Slack HTTP client."))?;
        Ok(Self {
            config,
            http,
            cache: Arc::new(RwLock::new(DirectoryCache::default())),
            users_refresh: Arc::new(Mutex::new(())),
            channels_refresh: Arc::new(Mutex::new(())),
            workspace_refresh: Arc::new(Mutex::new(())),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn enrichment_timeout(&self) -> Duration {
        let quarter = self.config.request_timeout / 4;
        Duration::from_secs(5)
            .min(quarter)
            .max(Duration::from_millis(250))
            .min(self.config.request_timeout)
    }

    async fn invalidate_cache(&self) {
        let mut guard = self.cache.write().await;
        *guard = DirectoryCache::default();
    }

    async fn ensure_cache_creds(&self) -> Result<(auth::Credentials, CredFingerprint), Failure> {
        let (creds, _) = match auth::load_credentials(&self.config) {
            Ok(loaded) => loaded,
            Err(err) => {
                self.invalidate_cache().await;
                return Err(err);
            }
        };
        let fp = CredFingerprint::from_creds(&creds);
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp) {
                return Ok((creds, fp));
            }
        }
        let mut guard = self.cache.write().await;
        if guard.cred_fingerprint != Some(fp) {
            *guard = DirectoryCache {
                cred_fingerprint: Some(fp),
                ..DirectoryCache::default()
            };
        }
        Ok((creds, fp))
    }

    pub async fn workspace_url(&self) -> Option<String> {
        let Ok((_, fp)) = self.ensure_cache_creds().await else {
            return None;
        };
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp)
                && guard
                    .workspace_url_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return guard.workspace_url.clone();
            }
        }
        let _refresh = self.workspace_refresh.lock().await;
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp)
                && guard
                    .workspace_url_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return guard.workspace_url.clone();
            }
        }
        if let Ok(Ok(auth_resp)) =
            tokio::time::timeout(self.enrichment_timeout(), self.call_form("auth.test", &[])).await
        {
            return auth_resp["url"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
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
        let (creds, fp) = self.ensure_cache_creds().await?;
        let endpoint = format!("{}/api/{method}", self.config.api_base);
        let encoded_form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())))
            .finish();
        let retryable = is_retryable_method(method);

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
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);

            if status.is_redirection() {
                return Err(Failure::new(
                    "HTTP_REDIRECT_BLOCKED",
                    "Slack API returned a redirect; redirects are blocked to protect credentials.",
                ));
            }

            if status.as_u16() == 429 {
                if let Some(wait) = should_retry_rate_limit(retryable, attempt, retry_after) {
                    if wait > 0 {
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                    continue;
                }
                return Err(rate_limited_failure(method, retry_after));
            }

            if !status.is_success() {
                return Err(Failure::new(
                    "HTTP_ERROR",
                    &format!("Slack API returned HTTP {}.", status.as_u16()),
                ));
            }

            let body = read_bounded_body(response).await?;
            let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
                Failure::new("INVALID_RESPONSE", "Slack API returned non-JSON output.")
            })?;

            if parsed["ok"].as_bool() == Some(true) {
                if method == "auth.test"
                    && let Some(url) = parsed["url"].as_str().filter(|s| !s.is_empty())
                {
                    let mut guard = self.cache.write().await;
                    if guard.cred_fingerprint == Some(fp) {
                        guard.workspace_url = Some(url.to_string());
                        guard.workspace_url_fetched_at = Some(Instant::now());
                    }
                }
                return Ok(parsed);
            }

            let err_code = parsed["error"].as_str().unwrap_or("unknown_error");
            if err_code == "ratelimited" {
                if let Some(wait) = should_retry_rate_limit(retryable, attempt, retry_after) {
                    if wait > 0 {
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                    continue;
                }
                return Err(rate_limited_failure(method, retry_after));
            }
            let failure = map_slack_error(method, err_code, &parsed);
            if failure.code == "AUTH_REQUIRED" {
                self.invalidate_cache().await;
            }
            return Err(failure);
        }

        Err(Failure::new(
            "RATE_LIMITED",
            "Slack API rate limit exceeded after retries.",
        ))
    }

    pub async fn download_file(&self, url: &str) -> Result<DownloadedFile, Failure> {
        let validated = crate::config::validate_file_download_url(url, &self.config.api_base)?;
        let (creds, _) = self.ensure_cache_creds().await?;

        for attempt in 0..=MAX_RATE_LIMIT_RETRIES {
            let response = self
                .http
                .get(validated.as_str())
                .header("Authorization", format!("Bearer {}", creds.xoxc))
                .header("Cookie", format!("d={}", creds.xoxd))
                .send()
                .await
                .map_err(|err| {
                    if err.is_timeout() {
                        Failure::new("TIMEOUT", "Slack file download timed out.")
                    } else {
                        Failure::new("NETWORK_ERROR", "Could not download the Slack file.")
                    }
                })?;

            let status = response.status();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);

            if status.is_redirection() {
                return Err(Failure::new(
                    "HTTP_REDIRECT_BLOCKED",
                    "Slack file download returned a redirect; redirects are blocked to protect credentials.",
                ));
            }
            if status.as_u16() == 429 {
                if let Some(wait) = should_retry_rate_limit(true, attempt, retry_after) {
                    if wait > 0 {
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                    continue;
                }
                return Err(rate_limited_failure("files.download", retry_after));
            }
            if status.as_u16() == 401 {
                self.invalidate_cache().await;
                return Err(Failure::new(
                    "AUTH_REQUIRED",
                    "Slack rejected the session credentials while downloading the file (HTTP 401). Refresh xoxc/xoxd tokens locally.",
                ));
            }
            if status.as_u16() == 403 {
                return Err(Failure::new(
                    "PERMISSION_DENIED",
                    "Slack denied access to the requested file (HTTP 403).",
                ));
            }
            if status.as_u16() == 404 {
                return Err(Failure::new(
                    "NOT_FOUND",
                    "Requested Slack file could not be downloaded (HTTP 404).",
                ));
            }
            if !status.is_success() {
                return Err(Failure::new(
                    "HTTP_ERROR",
                    &format!("Slack file download returned HTTP {}.", status.as_u16()),
                ));
            }
            if response
                .content_length()
                .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
            {
                return Err(Failure::new(
                    "RESPONSE_TOO_LARGE",
                    "Slack file exceeded the 8 MiB safety limit.",
                ));
            }
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .and_then(|raw| raw.split(';').next())
                .map(|ct| ct.trim().to_ascii_lowercase())
                .filter(|ct| !ct.is_empty());
            let bytes = read_bounded_body(response).await?;
            return Ok(DownloadedFile {
                bytes,
                content_type,
            });
        }

        Err(Failure::new(
            "RATE_LIMITED",
            "Slack file download rate limit exceeded after retries.",
        ))
    }

    pub async fn users_directory(&self) -> Result<(Vec<Value>, HashMap<String, String>), Failure> {
        let (users, names, _) = self.users_directory_with_meta().await?;
        Ok((users, names))
    }

    pub(crate) async fn users_directory_with_meta(
        &self,
    ) -> Result<(Vec<Value>, HashMap<String, String>, bool), Failure> {
        let (_, fp) = self.ensure_cache_creds().await?;
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp)
                && guard
                    .users_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return Ok((
                    guard.users.clone(),
                    guard.user_names.clone(),
                    guard.users_truncated,
                ));
            }
        }
        let _refresh = self.users_refresh.lock().await;
        let (_, fp) = self.ensure_cache_creds().await?;
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp)
                && guard
                    .users_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return Ok((
                    guard.users.clone(),
                    guard.user_names.clone(),
                    guard.users_truncated,
                ));
            }
        }
        let mut users = Vec::new();
        let mut cursor = String::new();
        let mut truncated = false;
        for page in 0..MAX_DIRECTORY_PAGES {
            let mut params = vec![("limit", DIRECTORY_PAGE_LIMIT.to_string())];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let resp = match self.call_form("users.list", &params).await {
                Ok(resp) => resp,
                Err(err) => {
                    let mut guard = self.cache.write().await;
                    if guard.cred_fingerprint == Some(fp) {
                        guard.users_failed_at = Some(Instant::now());
                    }
                    return Err(err);
                }
            };
            if let Some(members) = resp["members"].as_array() {
                users.extend(members.iter().cloned());
            }
            let next = resp["response_metadata"]["next_cursor"]
                .as_str()
                .unwrap_or_default();
            if next.is_empty() || next == cursor {
                break;
            }
            if page + 1 == MAX_DIRECTORY_PAGES {
                truncated = true;
                break;
            }
            cursor = next.to_string();
        }
        let mut names = HashMap::new();
        for user in &users {
            if let Some(id) = user["id"].as_str().filter(|s| !s.is_empty()) {
                let label = user["profile"]["display_name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        user["profile"]["real_name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| user["real_name"].as_str().filter(|s| !s.is_empty()))
                    .or_else(|| user["name"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or(id);
                names.insert(id.to_string(), label.to_string());
            }
        }
        let mut guard = self.cache.write().await;
        if guard.cred_fingerprint == Some(fp) {
            guard.users = users.clone();
            guard.user_names = names.clone();
            guard.users_truncated = truncated;
            guard.users_fetched_at = Some(Instant::now());
            guard.users_failed_at = None;
        }
        Ok((users, names, truncated))
    }

    pub async fn user_names_best_effort(&self) -> HashMap<String, String> {
        let Ok((_, fp)) = self.ensure_cache_creds().await else {
            return HashMap::new();
        };
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp) {
                if guard
                    .users_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
                {
                    return guard.user_names.clone();
                }
                if guard
                    .users_failed_at
                    .is_some_and(|at| at.elapsed() < NEGATIVE_CACHE_TTL)
                {
                    return HashMap::new();
                }
            }
        }
        match tokio::time::timeout(self.enrichment_timeout(), self.users_directory()).await {
            Ok(Ok((_, names))) => names,
            Ok(Err(_)) => HashMap::new(),
            Err(_) => {
                let mut guard = self.cache.write().await;
                if guard.cred_fingerprint == Some(fp) {
                    guard.users_failed_at = Some(Instant::now());
                }
                HashMap::new()
            }
        }
    }

    pub async fn joined_channels_cached(&self) -> Result<Vec<Value>, Failure> {
        let (channels, _) = self.joined_channels_with_meta().await?;
        Ok(channels)
    }

    pub(crate) async fn joined_channels_with_meta(&self) -> Result<(Vec<Value>, bool), Failure> {
        let (_, fp) = self.ensure_cache_creds().await?;
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp)
                && guard
                    .channels_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return Ok((guard.channels.clone(), guard.channels_truncated));
            }
        }
        let _refresh = self.channels_refresh.lock().await;
        let (_, fp) = self.ensure_cache_creds().await?;
        {
            let guard = self.cache.read().await;
            if guard.cred_fingerprint == Some(fp)
                && guard
                    .channels_fetched_at
                    .is_some_and(|at| at.elapsed() < CACHE_TTL)
            {
                return Ok((guard.channels.clone(), guard.channels_truncated));
            }
        }
        let mut channels = Vec::new();
        let mut cursor = String::new();
        let mut truncated = false;
        for page in 0..MAX_DIRECTORY_PAGES {
            let mut params = vec![
                (
                    "types",
                    "public_channel,private_channel,im,mpim".to_string(),
                ),
                ("exclude_archived", "true".to_string()),
                ("limit", DIRECTORY_PAGE_LIMIT.to_string()),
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
            if next.is_empty() || next == cursor {
                break;
            }
            if page + 1 == MAX_DIRECTORY_PAGES {
                truncated = true;
                break;
            }
            cursor = next.to_string();
        }
        let mut guard = self.cache.write().await;
        if guard.cred_fingerprint == Some(fp) {
            guard.channels = channels.clone();
            guard.channels_truncated = truncated;
            guard.channels_fetched_at = Some(Instant::now());
        }
        Ok((channels, truncated))
    }

    async fn resolve_dm_for_user(&self, user_id: &str) -> Result<String, Failure> {
        if let Ok(channels) = self.joined_channels_cached().await
            && let Some(id) = channels.iter().find_map(|ch| {
                if ch["is_im"].as_bool() == Some(true) && ch["user"].as_str() == Some(user_id) {
                    ch["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                } else {
                    None
                }
            })
        {
            return Ok(id);
        }
        self.open_dm_channel(&[user_id.to_string()]).await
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
            return self.resolve_dm_for_user(target).await;
        }
        if let Some(handle) = target.strip_prefix('@') {
            let trimmed = handle.trim();
            if trimmed.is_empty() {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "User handle cannot be empty.",
                ));
            }
            let needle = trimmed.to_lowercase();
            let (users, _) = self.users_directory().await?;
            let user_id = resolve_user_id_by_handle(&users, &needle, trimmed)?;
            return self.resolve_dm_for_user(&user_id).await;
        }
        let name = target
            .strip_prefix('#')
            .unwrap_or(target)
            .trim()
            .to_lowercase();
        if name.is_empty() {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Channel name cannot be empty.",
            ));
        }
        let channels = self.joined_channels_cached().await?;
        if let Some(id) = find_channel_by_name(&channels, &name) {
            return Ok(id);
        }
        // Fallback: paginate workspace channels (including archived for read operations).
        let mut cursor = String::new();
        for _ in 0..MAX_DIRECTORY_PAGES {
            let mut params = vec![
                ("types", "public_channel,private_channel".into()),
                ("exclude_archived", "false".into()),
                ("limit", DIRECTORY_PAGE_LIMIT.to_string()),
            ];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let resp = self.call_form("conversations.list", &params).await?;
            if let Some(items) = resp["channels"].as_array()
                && let Some(id) = find_channel_by_name(items, &name)
            {
                return Ok(id);
            }
            let next = resp["response_metadata"]["next_cursor"]
                .as_str()
                .unwrap_or_default();
            if next.is_empty() || next == cursor {
                break;
            }
            cursor = next.to_string();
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
        let channel_id = resp["channel"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| {
                Failure::new("INVALID_RESPONSE", "Slack did not return a DM channel ID.")
            })?;
        if resp["already_open"].as_bool() != Some(true) {
            let mut guard = self.cache.write().await;
            guard.channels_fetched_at = None;
        }
        Ok(channel_id)
    }
}

fn is_retryable_method(method: &str) -> bool {
    matches!(
        method,
        "auth.test"
            | "client.counts"
            | "conversations.history"
            | "conversations.info"
            | "conversations.list"
            | "conversations.members"
            | "conversations.replies"
            | "drafts.list"
            | "files.info"
            | "reactions.get"
            | "saved.list"
            | "search.files"
            | "search.messages"
            | "usergroups.list"
            | "users.conversations"
            | "users.info"
            | "users.list"
    )
}

fn should_retry_rate_limit(
    retryable: bool,
    attempt: usize,
    retry_after: Option<u64>,
) -> Option<u64> {
    if !retryable || attempt >= MAX_RATE_LIMIT_RETRIES {
        return None;
    }
    match retry_after {
        Some(wait) if wait <= MAX_RETRY_AFTER_SECS => Some(wait),
        Some(_) => None,
        None => Some(1),
    }
}

fn rate_limited_failure(method: &str, retry_after: Option<u64>) -> Failure {
    let msg = match retry_after {
        Some(secs) => format!("Slack rate-limited {method}. Retry after {secs}s."),
        None => format!("Slack rate-limited {method}. Wait briefly and retry."),
    };
    Failure::new("RATE_LIMITED", &msg)
}

fn parse_retry_after(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    parse_imf_fixdate_delta_secs(trimmed)
}

fn parse_imf_fixdate_delta_secs(raw: &str) -> Option<u64> {
    // IMF-fixdate: "Wed, 21 Oct 2026 07:28:00 GMT"
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month: i64 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<&str> = parts[4].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let minute: i64 = hms[1].parse().ok()?;
    let second: i64 = hms[2].parse().ok()?;
    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let target_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(target_secs.saturating_sub(now_secs).max(0) as u64)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

async fn read_bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if err.is_timeout() {
            Failure::new("TIMEOUT", "Slack API request timed out.")
        } else {
            Failure::new("NETWORK_ERROR", "Failed while reading Slack API response.")
        }
    })? {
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
        "channel_not_found" | "message_not_found" | "thread_not_found" | "user_not_found"
        | "draft_not_found" | "file_not_found" | "file_deleted" => {
            Failure::new("NOT_FOUND", &format!("Slack {method} failed: {err_code}."))
        }
        "draft_has_conflict" => {
            let mut msg = "Draft was modified in Slack; fetch its latest lastUpdatedTs via slack_list_drafts and retry.".to_string();
            let latest_ts = payload["draft"]["last_updated_ts"]
                .as_str()
                .or_else(|| payload["last_updated_ts"].as_str())
                .map(str::trim)
                .filter(|s| crate::drafts::next_client_last_updated_ts(s).is_some());
            if let Some(ts) = latest_ts {
                msg.push_str(&format!(" (latest lastUpdatedTs: {ts})"));
            }
            if let Some(detail) = payload["response_metadata"]["messages"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                msg.push_str(&format!(" Detail: {detail}"));
            }
            Failure::new("DRAFT_CONFLICT", &msg)
        }
        "attached_draft_exists" => Failure::new(
            "DRAFT_CONFLICT",
            "An active draft already exists for this channel or thread (attached_draft_exists). Call slack_update_draft or set replaceExisting=true to replace it.",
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
        "invalid_arguments"
        | "invalid_cursor"
        | "invalid_types"
        | "invalid_ts_oldest"
        | "invalid_ts_latest"
        | "no_text"
        | "msg_too_long"
        | "time_in_past"
        | "time_too_far"
        | "scheduled_draft_cannot_be_attached" => {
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

pub(crate) fn is_file_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 9
        && bytes[0] == b'F'
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn find_channel_by_name(channels: &[Value], lower_name: &str) -> Option<String> {
    if lower_name.is_empty() {
        return None;
    }
    channels.iter().find_map(|ch| {
        let name = ch["name"].as_str().filter(|s| !s.is_empty())?;
        if name.to_lowercase() == lower_name {
            ch["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        } else {
            None
        }
    })
}

fn resolve_user_id_by_handle(
    users: &[Value],
    lower_needle: &str,
    raw_handle: &str,
) -> Result<String, Failure> {
    if lower_needle.is_empty() {
        return Err(Failure::new(
            "INVALID_INPUT",
            "User handle cannot be empty.",
        ));
    }
    let active: Vec<&Value> = users
        .iter()
        .filter(|u| u["deleted"].as_bool() != Some(true))
        .collect();
    if let Some(res) = pick_unique_user(&active, lower_needle, raw_handle) {
        return res;
    }
    let deactivated: Vec<&Value> = users
        .iter()
        .filter(|u| u["deleted"].as_bool() == Some(true))
        .collect();
    if let Some(res) = pick_unique_user(&deactivated, lower_needle, raw_handle) {
        return res;
    }
    Err(Failure::new(
        "NOT_FOUND",
        &format!("Could not find Slack user @{raw_handle}."),
    ))
}

fn pick_unique_user(
    candidates: &[&Value],
    lower_needle: &str,
    raw_handle: &str,
) -> Option<Result<String, Failure>> {
    // Prefer unique username/email matches before display/real name matches.
    for matcher in [user_matches_unique_key, user_matches_profile_name] {
        let ids: Vec<String> = candidates
            .iter()
            .filter(|u| matcher(u, lower_needle))
            .filter_map(|u| {
                u["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
            .collect();
        match ids.len() {
            0 => continue,
            1 => return Some(Ok(ids.into_iter().next().unwrap())),
            _ => {
                return Some(Err(Failure::new(
                    "INVALID_INPUT",
                    &format!(
                        "Ambiguous Slack user @{raw_handle}; specify a user ID or exact username."
                    ),
                )));
            }
        }
    }
    None
}

fn user_matches_unique_key(user: &Value, lower_needle: &str) -> bool {
    let profile = &user["profile"];
    [user["name"].as_str(), profile["email"].as_str()]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .any(|candidate| candidate.to_lowercase() == lower_needle)
}

fn user_matches_profile_name(user: &Value, lower_needle: &str) -> bool {
    let profile = &user["profile"];
    [
        profile["display_name"].as_str(),
        profile["display_name_normalized"].as_str(),
        profile["real_name"].as_str(),
        user["real_name"].as_str(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .any(|candidate| candidate.to_lowercase() == lower_needle)
}
