use std::{
    env, fmt,
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    time::Duration,
};
use url::{Host, Url};

use crate::error::Failure;

pub const DEFAULT_API_BASE: &str = "https://slack.com";
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MIN_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 600;

#[derive(Clone)]
pub struct Config {
    pub credentials_file: PathBuf,
    pub env_xoxc: Option<String>,
    pub env_xoxd: Option<String>,
    pub api_base: String,
    pub request_timeout: Duration,
    pub log: bool,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("credentials_file", &self.credentials_file)
            .field("env_xoxc", &self.env_xoxc.as_ref().map(|_| "<redacted>"))
            .field("env_xoxd", &self.env_xoxd.as_ref().map(|_| "<redacted>"))
            .field("api_base", &self.api_base)
            .field("request_timeout", &self.request_timeout)
            .field("log", &self.log)
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Result<Self, Failure> {
        Self::from_env_with_credentials_file(None)
    }

    pub fn from_env_with_credentials_file(
        credentials_file_override: Option<PathBuf>,
    ) -> Result<Self, Failure> {
        let env_xoxc = env_non_empty("SLACK_MCP_XOXC_TOKEN");
        let env_xoxd = env_non_empty("SLACK_MCP_XOXD_TOKEN");
        let credentials_file = match credentials_file_override {
            Some(path) => path,
            None => match env_non_empty("SLACK_MCP_CREDENTIALS_FILE") {
                Some(path) => PathBuf::from(path),
                None => match default_credentials_file() {
                    Ok(path) => path,
                    Err(_) if env_xoxc.is_some() && env_xoxd.is_some() => PathBuf::new(),
                    Err(err) => return Err(err),
                },
            },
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
            env_xoxc,
            env_xoxd,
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
    if !cfg!(target_os = "macos")
        && let Some(xdg) = env_non_empty("XDG_CONFIG_HOME")
        && Path::new(&xdg).is_absolute()
    {
        return Ok(PathBuf::from(xdg).join("slack-mcp").join("credentials.env"));
    }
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
    } else {
        PathBuf::from(home).join(".config/slack-mcp")
    };
    Ok(base.join("credentials.env"))
}

pub(crate) fn is_valid_slack_https_origin(parsed: &Url) -> bool {
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return false;
    }
    let Some(Host::Domain(raw_host)) = parsed.host() else {
        return false;
    };
    let host = raw_host.to_ascii_lowercase();
    if host == "slack.com" {
        return true;
    }
    if host.len() > 253 {
        return false;
    }
    let Some(prefix) = host.strip_suffix(".slack.com") else {
        return false;
    };
    !prefix.is_empty() && prefix.split('.').all(is_valid_dns_label)
}

fn is_valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn is_loopback_http(parsed: &Url) -> bool {
    parsed.scheme() == "http"
        && match parsed.host() {
            Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
            Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
            Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        }
}

pub fn validate_file_download_url(raw: &str, api_base: &str) -> Result<Url, Failure> {
    let parsed = Url::parse(raw.trim()).map_err(|_| {
        Failure::new(
            "INVALID_RESPONSE",
            "Slack returned an invalid file download URL.",
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(Failure::new(
            "UNTRUSTED_ORIGIN",
            "Slack file download URL must not include embedded credentials or a fragment.",
        ));
    }
    let base = Url::parse(api_base.trim()).map_err(|_| {
        Failure::new(
            "CONFIG_ERROR",
            "SLACK_MCP_API_BASE must be a valid Slack HTTPS URL or loopback test URL.",
        )
    })?;
    let allowed = if is_loopback_http(&base) {
        parsed.scheme() == "http" && parsed.origin() == base.origin()
    } else {
        is_valid_slack_https_origin(&parsed)
    };
    if !allowed {
        return Err(Failure::new(
            "UNTRUSTED_ORIGIN",
            "Slack file download URL points outside allowed Slack HTTPS origins.",
        ));
    }
    Ok(parsed)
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
    let allowed = is_valid_slack_https_origin(&parsed) || is_loopback_http(&parsed);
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
