use std::{fs, path::PathBuf};

use serde_json::Value;
use uuid::Uuid;

use crate::{auth, client::MAX_RESPONSE_BYTES, error::Failure};

const MAX_FILENAME_LEN: usize = 120;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ImageVariant {
    Original,
    Thumb1024,
    Thumb720,
    Thumb360,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileKind {
    Image,
    Text,
    Binary,
}

pub(super) fn classify_file(
    file: &Value,
    inline_content: Option<&str>,
    variant: ImageVariant,
) -> FileKind {
    let mime = file["mimetype"].as_str().unwrap_or_default();
    let filetype = file["filetype"].as_str().unwrap_or_default();
    let file_mode = file["mode"].as_str().unwrap_or_default();
    if variant != ImageVariant::Original && !available_thumbs(file).is_empty() {
        return FileKind::Image;
    }
    if normalize_supported_image_mime(mime).is_some() {
        return FileKind::Image;
    }
    if is_text_file(mime, filetype, file_mode, inline_content.is_some()) {
        return FileKind::Text;
    }
    FileKind::Binary
}

pub(super) fn normalize_supported_image_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next()?.trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

pub(super) fn is_text_file(
    mime: &str,
    filetype: &str,
    file_mode: &str,
    has_inline_content: bool,
) -> bool {
    if file_mode == "snippet" || has_inline_content {
        return true;
    }
    let base = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if base.starts_with("text/")
        || base.ends_with("+json")
        || base.ends_with("+xml")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/x-javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/sql"
                | "application/x-sh"
                | "application/x-httpd-php"
                | "application/x-python"
                | "application/csv"
                | "application/ndjson"
                | "application/graphql"
        )
    {
        return true;
    }
    if base.is_empty() || base == "application/octet-stream" {
        return matches!(
            filetype.to_ascii_lowercase().as_str(),
            "text"
                | "txt"
                | "log"
                | "markdown"
                | "md"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "csv"
                | "tsv"
                | "xml"
                | "sql"
                | "shell"
                | "sh"
                | "rust"
                | "python"
                | "javascript"
                | "typescript"
                | "go"
                | "java"
                | "c"
                | "cpp"
                | "diff"
                | "ini"
                | "cfg"
                | "env"
        );
    }
    false
}

pub(super) fn guard_not_html_login(
    downloaded_ct: Option<&str>,
    expected_mime: &str,
    filetype: &str,
) -> Result<(), Failure> {
    if downloaded_ct != Some("text/html") {
        return Ok(());
    }
    let mime = expected_mime.to_ascii_lowercase();
    let ft = filetype.to_ascii_lowercase();
    if matches!(mime.as_str(), "text/html" | "application/xhtml+xml")
        || matches!(ft.as_str(), "html" | "htm")
    {
        return Ok(());
    }
    Err(Failure::new(
        "AUTH_REQUIRED",
        "Slack returned an HTML page instead of the requested file; your session credentials may have expired. Refresh xoxc/xoxd tokens locally.",
    ))
}

pub(super) fn check_original_size(
    file: &Value,
    resolved_variant: &str,
    is_image: bool,
) -> Result<(), Failure> {
    if resolved_variant != "original" {
        return Ok(());
    }
    let Some(size) = file["size"].as_u64() else {
        return Ok(());
    };
    if size <= MAX_RESPONSE_BYTES as u64 {
        return Ok(());
    }
    let msg = if is_image {
        format!(
            "File exceeds the 8 MiB safety limit ({size} bytes). Retry with variant=\"thumb_1024\" (or thumb_720/thumb_360), or mode=\"metadata\"."
        )
    } else {
        format!(
            "File exceeds the 8 MiB safety limit ({size} bytes). Use mode=\"metadata\" to inspect its metadata and permalink."
        )
    };
    Err(Failure::new("RESPONSE_TOO_LARGE", &msg))
}

pub(super) fn available_variants(file: &Value) -> Vec<&'static str> {
    let mut out = Vec::new();
    if original_url(file).is_some() {
        out.push("original");
    }
    out.extend(available_thumbs(file));
    out
}

pub(super) fn select_download_target(
    file: &Value,
    variant: ImageVariant,
) -> Result<(String, &'static str), Failure> {
    let picked = match variant {
        ImageVariant::Original => original_url(file).map(|u| (u, "original")),
        ImageVariant::Thumb1024 => {
            first_thumb(file, &["thumb_1024", "thumb_960", "thumb_800", "thumb_720"])
                .or_else(|| original_url(file).map(|u| (u, "original")))
        }
        ImageVariant::Thumb720 => first_thumb(file, &["thumb_720", "thumb_480", "thumb_360"])
            .or_else(|| original_url(file).map(|u| (u, "original"))),
        ImageVariant::Thumb360 => first_thumb(file, &["thumb_360", "thumb_160"])
            .or_else(|| original_url(file).map(|u| (u, "original"))),
    };
    picked
        .map(|(url, label)| (url.to_string(), label))
        .ok_or_else(|| {
            Failure::new(
                "UNSUPPORTED_FILE",
                "Slack did not provide a downloadable URL for this file. Use mode=\"metadata\" to inspect it.",
            )
        })
}

pub(super) fn save_private_temp_file(file_name: &str, bytes: &[u8]) -> Result<PathBuf, Failure> {
    // Unique 0700 directory + O_CREAT|O_EXCL 0600 file prevents symlink/TOCTOU races in shared temp dirs.
    let dir = std::env::temp_dir().join(format!("slack-mcp-file-{}", Uuid::new_v4()));
    auth::create_private_dir_with(
        &dir,
        "IO_ERROR",
        "Could not create a private temporary directory for the Slack file.",
    )?;
    let path = dir.join(file_name);
    if let Err(err) = auth::write_private_file_with(
        &path,
        bytes,
        "IO_ERROR",
        "Could not create the temporary Slack download file.",
        "Could not write the downloaded Slack file.",
    ) {
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }
    Ok(path)
}

pub(super) fn sanitize_filename(raw: &str, file_id: &str, filetype: Option<&str>) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut prev_dot = false;
    for c in cleaned.chars() {
        if c == '.' && prev_dot {
            continue;
        }
        prev_dot = c == '.';
        collapsed.push(c);
    }
    let trimmed = collapsed.trim_start_matches('.').trim_matches('_');
    if trimmed.is_empty() {
        if let Some(ext) = filetype.map(str::trim).filter(|e| {
            !e.is_empty() && e.len() <= 12 && e.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
            return format!("{file_id}.{}", ext.to_ascii_lowercase());
        }
        return file_id.to_string();
    }
    let candidate = format!("{file_id}-{trimmed}");
    if candidate.len() <= MAX_FILENAME_LEN {
        return candidate;
    }
    if let Some((stem, ext)) = trimmed.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() <= 16
    {
        let keep = MAX_FILENAME_LEN.saturating_sub(file_id.len() + 2 + ext.len());
        if keep > 0 {
            return format!("{file_id}-{}.{ext}", &stem[..keep.min(stem.len())]);
        }
    }
    candidate[..MAX_FILENAME_LEN].to_string()
}

pub(super) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn original_url(file: &Value) -> Option<&str> {
    file["url_private_download"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| file["url_private"].as_str().filter(|s| !s.is_empty()))
}

fn first_thumb<'a>(file: &'a Value, keys: &[&'static str]) -> Option<(&'a str, &'static str)> {
    keys.iter().find_map(|key| {
        file[*key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|url| (url, *key))
    })
}

fn available_thumbs(file: &Value) -> Vec<&'static str> {
    ["thumb_1024", "thumb_720", "thumb_360"]
        .into_iter()
        .filter(|key| file[*key].as_str().is_some_and(|s| !s.is_empty()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{encode_base64, sanitize_filename};

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn sanitize_filename_strips_traversal_and_preserves_extension() {
        assert_eq!(
            sanitize_filename("../../secret/my file (1).pdf", "F0123456789", Some("pdf")),
            "F0123456789-my_file__1_.pdf"
        );
        assert_eq!(
            sanitize_filename("...", "F0123456789", Some("PNG")),
            "F0123456789.png"
        );
        assert_eq!(
            sanitize_filename("", "F0123456789", Some("../bad")),
            "F0123456789"
        );
        let long = format!("{}.xlsx", "a".repeat(200));
        let safe = sanitize_filename(&long, "F0123456789", Some("xlsx"));
        assert!(safe.len() <= 120);
        assert!(safe.ends_with(".xlsx"));
    }
}
