use rmcp::model::ContentBlock;
use serde_json::{Map, Value, json};

use crate::{
    client::{self, DownloadedFile, MAX_RESPONSE_BYTES, SlackClient},
    error::Failure,
    normalize::{self, parse_slack_file_link, truncate_text},
    operations::{
        ToolOutput,
        file_media::{
            FileKind, ImageVariant, available_variants, check_original_size, classify_file,
            encode_base64, guard_not_html_login, normalize_supported_image_mime, sanitize_filename,
            save_private_temp_file, select_download_target,
        },
        opt_enum, opt_str, opt_u64,
    },
};

const DEFAULT_MAX_TEXT_CHARS: u64 = 40_000;
const MAX_TEXT_CHARS: u64 = 200_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileMode {
    Auto,
    Metadata,
    Download,
}

struct FileRequest {
    file_id: String,
    mode: FileMode,
    variant: ImageVariant,
    max_chars: usize,
}

pub async fn get_file(
    client: &SlackClient,
    map: &Map<String, Value>,
) -> Result<ToolOutput, Failure> {
    let req = parse_request(map)?;
    let resp = client
        .call_form("files.info", &[("file", req.file_id.clone())])
        .await?;
    let file = resp
        .get("file")
        .filter(|v| v.is_object())
        .ok_or_else(|| Failure::new("INVALID_RESPONSE", "Slack did not return file metadata."))?;
    check_file_accessibility(file, req.mode)?;

    let variants = available_variants(file);
    let normalized = normalize::normalize_file(file, &variants);
    let inline_content = resp["content"]
        .as_str()
        .filter(|_| resp["is_truncated"].as_bool() != Some(true));

    match req.mode {
        FileMode::Metadata => Ok(ToolOutput::json(json!({
            "delivery": "metadata",
            "file": normalized,
        }))),
        FileMode::Download => {
            deliver_download(client, &req, file, normalized, inline_content).await
        }
        FileMode::Auto => match classify_file(file, inline_content, req.variant) {
            FileKind::Image => deliver_image(client, &req, file, normalized).await,
            FileKind::Text => deliver_text(client, &req, file, normalized, inline_content).await,
            FileKind::Binary => Ok(ToolOutput::json(binary_metadata_payload(
                normalized, file, &variants,
            ))),
        },
    }
}

fn parse_request(map: &Map<String, Value>) -> Result<FileRequest, Failure> {
    let file_id = match (opt_str(map, "fileId")?, opt_str(map, "url")?) {
        (Some(_), Some(_)) => {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Provide either 'fileId' or 'url', not both.",
            ));
        }
        (None, None) => {
            return Err(Failure::new(
                "INVALID_INPUT",
                "Provide either 'fileId' or 'url'.",
            ));
        }
        (Some(id), None) => {
            if !client::is_file_id(id) {
                return Err(Failure::new(
                    "INVALID_INPUT",
                    "Field 'fileId' must be a valid Slack file ID (e.g. F0123456789).",
                ));
            }
            id.to_string()
        }
        (None, Some(url)) => parse_slack_file_link(url)?,
    };
    let mode = match opt_enum(map, "mode", &["auto", "metadata", "download"], "auto")? {
        "metadata" => FileMode::Metadata,
        "download" => FileMode::Download,
        _ => FileMode::Auto,
    };
    let variant = match opt_enum(
        map,
        "variant",
        &["original", "thumb_1024", "thumb_720", "thumb_360"],
        "original",
    )? {
        "thumb_1024" => ImageVariant::Thumb1024,
        "thumb_720" => ImageVariant::Thumb720,
        "thumb_360" => ImageVariant::Thumb360,
        _ => ImageVariant::Original,
    };
    let max_chars = opt_u64(
        map,
        "maxContentChars",
        DEFAULT_MAX_TEXT_CHARS,
        50,
        MAX_TEXT_CHARS,
    )? as usize;
    Ok(FileRequest {
        file_id,
        mode,
        variant,
        max_chars,
    })
}

fn check_file_accessibility(file: &Value, mode: FileMode) -> Result<(), Failure> {
    let file_mode = file["mode"].as_str().unwrap_or_default();
    let access = file["file_access"].as_str().unwrap_or_default();
    if file_mode == "tombstone" || matches!(access, "file_not_found" | "file_deleted") {
        return Err(Failure::new(
            "NOT_FOUND",
            "Requested Slack file was deleted or is no longer available.",
        ));
    }
    if access == "access_denied" || file_mode == "hidden_by_limit" {
        return Err(Failure::new(
            "PERMISSION_DENIED",
            "Slack denied access to the requested file.",
        ));
    }
    if mode != FileMode::Metadata
        && (file["is_external"].as_bool() == Some(true) || file_mode == "external")
    {
        return Err(Failure::new(
            "UNSUPPORTED_FILE",
            "Externally hosted files cannot be downloaded with Slack session credentials. Use mode=\"metadata\" to inspect externalUrl and permalink.",
        ));
    }
    Ok(())
}

async fn download_guarded(
    client: &SlackClient,
    url: &str,
    file: &Value,
) -> Result<DownloadedFile, Failure> {
    let downloaded = client.download_file(url).await?;
    guard_not_html_login(
        downloaded.content_type.as_deref(),
        file["mimetype"].as_str().unwrap_or_default(),
        file["filetype"].as_str().unwrap_or_default(),
    )?;
    Ok(downloaded)
}

async fn deliver_image(
    client: &SlackClient,
    req: &FileRequest,
    file: &Value,
    normalized: Value,
) -> Result<ToolOutput, Failure> {
    let (url, resolved_variant) = select_download_target(file, req.variant)?;
    check_original_size(file, resolved_variant, true)?;
    let downloaded = download_guarded(client, &url, file).await?;

    let mime_type = downloaded
        .content_type
        .as_deref()
        .and_then(normalize_supported_image_mime)
        .or_else(|| {
            file["mimetype"]
                .as_str()
                .and_then(normalize_supported_image_mime)
        });
    let Some(mime_type) = mime_type else {
        let variants = available_variants(file);
        return Ok(ToolOutput::json(binary_metadata_payload(
            normalized, file, &variants,
        )));
    };
    let encoded = encode_base64(&downloaded.bytes);
    Ok(ToolOutput {
        data: json!({
            "delivery": "image",
            "variant": resolved_variant,
            "mimeType": mime_type,
            "bytes": downloaded.bytes.len(),
            "file": normalized,
        }),
        extra_content: vec![ContentBlock::image(encoded, mime_type)],
    })
}

async fn deliver_text(
    client: &SlackClient,
    req: &FileRequest,
    file: &Value,
    normalized: Value,
    inline_content: Option<&str>,
) -> Result<ToolOutput, Failure> {
    if req.variant == ImageVariant::Original
        && let Some(raw_text) = inline_content
        && !raw_text.as_bytes().contains(&0)
    {
        let mime = file["mimetype"].as_str().unwrap_or("text/plain");
        return Ok(text_output(
            raw_text,
            raw_text.len(),
            mime,
            false,
            req.max_chars,
            normalized,
        ));
    }

    let (url, _) = select_download_target(file, ImageVariant::Original)?;
    check_original_size(file, "original", false)?;
    let downloaded = download_guarded(client, &url, file).await?;
    if downloaded.bytes.contains(&0) {
        let variants = available_variants(file);
        return Ok(ToolOutput::json(binary_metadata_payload(
            normalized, file, &variants,
        )));
    }
    let byte_len = downloaded.bytes.len();
    let (decoded, lossy) = match String::from_utf8(downloaded.bytes) {
        Ok(s) => (s, false),
        Err(err) => (String::from_utf8_lossy(err.as_bytes()).into_owned(), true),
    };
    let mime = downloaded
        .content_type
        .as_deref()
        .or_else(|| file["mimetype"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("text/plain");
    Ok(text_output(
        &decoded,
        byte_len,
        mime,
        lossy,
        req.max_chars,
        normalized,
    ))
}

fn text_output(
    raw: &str,
    byte_len: usize,
    mime: &str,
    lossy: bool,
    max_chars: usize,
    normalized: Value,
) -> ToolOutput {
    let (text, truncated) = truncate_text(raw, Some(max_chars));
    let mut out = json!({
        "delivery": "text",
        "mimeType": mime,
        "bytes": byte_len,
        "content": text,
        "file": normalized,
    });
    if truncated {
        out["truncated"] = json!(true);
    }
    if lossy {
        out["lossyUtf8"] = json!(true);
    }
    ToolOutput::json(out)
}

async fn deliver_download(
    client: &SlackClient,
    req: &FileRequest,
    file: &Value,
    normalized: Value,
    inline_content: Option<&str>,
) -> Result<ToolOutput, Failure> {
    let is_image = file["mimetype"]
        .as_str()
        .is_some_and(|m| m.to_ascii_lowercase().starts_with("image/"));
    let (bytes, content_type, resolved_variant) = match select_download_target(file, req.variant) {
        Ok((url, resolved_variant)) => {
            check_original_size(file, resolved_variant, is_image)?;
            let downloaded = download_guarded(client, &url, file).await?;
            let ct = downloaded
                .content_type
                .or_else(|| {
                    file["mimetype"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| "application/octet-stream".into());
            (downloaded.bytes, ct, resolved_variant)
        }
        Err(_) if req.variant == ImageVariant::Original && inline_content.is_some() => {
            let text = inline_content.unwrap_or_default();
            if text.len() > MAX_RESPONSE_BYTES {
                return Err(Failure::new(
                    "RESPONSE_TOO_LARGE",
                    "File exceeds the 8 MiB safety limit. Use mode=\"metadata\" to inspect its metadata.",
                ));
            }
            let ct = file["mimetype"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("text/plain")
                .to_string();
            (text.as_bytes().to_vec(), ct, "original")
        }
        Err(err) => return Err(err),
    };

    let safe_name = sanitize_filename(
        file["name"].as_str().unwrap_or_default(),
        &req.file_id,
        file["filetype"].as_str(),
    );
    let local_path = save_private_temp_file(&safe_name, &bytes)?;
    Ok(ToolOutput::json(json!({
        "delivery": "file",
        "variant": resolved_variant,
        "localPath": local_path.display().to_string(),
        "bytesWritten": bytes.len(),
        "contentType": content_type,
        "file": normalized,
    })))
}

fn binary_metadata_payload(normalized: Value, file: &Value, variants: &[&str]) -> Value {
    let size = file["size"].as_u64().unwrap_or(0);
    let has_thumb = variants.iter().any(|v| v.starts_with("thumb_"));
    let hint = if size > MAX_RESPONSE_BYTES as u64 {
        if has_thumb {
            "File exceeds the 8 MiB download limit. Retry with variant=\"thumb_1024\" (or another availableVariant) to view a preview image."
        } else {
            "File exceeds the 8 MiB download limit and cannot be downloaded by slack-mcp."
        }
    } else if has_thumb
        && file["mimetype"]
            .as_str()
            .is_some_and(|m| m.to_ascii_lowercase().starts_with("image/"))
    {
        "Image format is not returned inline in original form. Retry with mode=\"download\" to save it locally, or variant=\"thumb_1024\" to view a preview image."
    } else {
        "Binary file was not downloaded in 'auto' mode. Retry with mode=\"download\" to save it to a private local temp file and inspect localPath."
    };
    json!({
        "delivery": "metadata",
        "hint": hint,
        "file": normalized,
    })
}
