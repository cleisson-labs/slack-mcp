use std::{env, path::PathBuf, time::Duration};
use url::Url;

use crate::error::Failure;

pub const DEFAULT_API_BASE: &str = "https://slack.com";
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MIN_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 600;

#[derive(Clone, Debug)]
pub struct Config {
    pub credentials_file: PathBuf,
    pub env_xoxc: Option<String>,
    pub env_xoxd: Option<String>,
    pub api_base: String,
    pub request_timeout: Duration,
    pub log: bool,
}

impl Config {
    pub fn from_env() -> Result<Self, Failure> {
        let credentials_file = match env_non_empty("SLACK_MCP_CREDENTIALS_FILE") {
            Some(path) => PathBuf::from(path),
            None => default_credentials_file()?,
        };
        let api_base = match env_non_empty("SLACK_MCP_API_BASE") {
            Some(raw) => validate_api_base(&raw)?,
            None => DEFAULT_API_BASE.to_string(),
        };
        let timeout_secs = match env_non_empty("SLACK_MCP_REQUEST_TIMEOUT_SECS") {
            Some(raw) => parse_timeout(&raw)?,
            None => DEFAULT_TIMEOUT_SECS,
        };
        Ok(Self {
            credentials_file,
            env_xoxc: env_non_empty("SLACK_MCP_XOXC_TOKEN"),
            env_xoxd: env_non_empty("SLACK_MCP_XOXD_TOKEN"),
            api_base,
            request_timeout: Duration::from_secs(timeout_secs),
            log: env_flag("SLACK_MCP_LOG"),
        })
    }

    pub fn for_test(credentials_file: PathBuf, api_base: String) -> Result<Self, Failure> {
        Ok(Self {
            credentials_file,
            env_xoxc: None,
            env_xoxd: None,
            api_base: validate_api_base(&api_base)?,
            request_timeout: Duration::from_secs(15),
            log: false,
        })
    }
}

pub fn default_credentials_file() -> Result<PathBuf, Failure> {
    let home = env_non_empty("HOME")
        .or_else(|| env_non_empty("USERPROFILE"))
        .ok_or_else(|| {
            Failure::new(
                "CONFIG_ERROR",
                "Could not determine home directory for Slack credentials storage.",
            )
        })?;
    let base = if cfg!(target_os = "macos") {
        PathBuf::from(home).join("Library/Application Support/slack-mcp")
    } else if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        PathBuf::from(xdg).join("slack-mcp")
    } else {
        PathBuf::from(home).join(".config/slack-mcp")
    };
    Ok(base.join("credentials.env"))
}

pub fn validate_api_base(raw: &str) -> Result<String, Failure> {
    let parsed = Url::parse(raw.trim()).map_err(|_| {
        Failure::new(
            "CONFIG_ERROR",
            "SLACK_MCP_API_BASE must be a valid Slack HTTPS URL or loopback test URL.",
        )
    })?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
    {
        return Err(Failure::new(
            "CONFIG_ERROR",
            "SLACK_MCP_API_BASE must be a bare origin without path, query, or credentials.",
        ));
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let allowed = match parsed.scheme() {
        "https" => host == "slack.com" || host.ends_with(".slack.com"),
        "http" => matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1"),
        _ => false,
    };
    if !allowed {
        return Err(Failure::new(
            "CONFIG_ERROR",
            "SLACK_MCP_API_BASE only permits https://*.slack.com or loopback http:// for local tests.",
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

fn parse_timeout(raw: &str) -> Result<u64, Failure> {
    let value: u64 = raw.parse().map_err(|_| {
        Failure::new(
            "CONFIG_ERROR",
            "SLACK_MCP_REQUEST_TIMEOUT_SECS must be an integer between 5 and 600.",
        )
    })?;
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&value) {
        return Err(Failure::new(
            "CONFIG_ERROR",
            "SLACK_MCP_REQUEST_TIMEOUT_SECS must be between 5 and 600.",
        ));
    }
    Ok(value)
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> bool {
    matches!(
        env_non_empty(name).as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}
