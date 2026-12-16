use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::{Value, json};
use slack_mcp::{
    auth::{self, Credentials},
    config::{Config, validate_file_download_url},
    normalize::parse_slack_file_link,
    server::SlackServer,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};
use uuid::Uuid;

fn temp_creds_path() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slack-mcp-files-test-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("credentials.env")
}

fn test_creds() -> Credentials {
    Credentials {
        xoxc: "xoxc-test-token-1234567890".into(),
        xoxd: "xoxd-test-cookie-1234567890".into(),
    }
}

struct MockReply {
    status: u16,
    content_type: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockReply {
    fn json(value: Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json".into(),
            headers: Vec::new(),
            body: serde_json::to_vec(&value).unwrap(),
        }
    }

    fn bytes(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            content_type: content_type.into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn redirect(location: &str) -> Self {
        Self {
            status: 302,
            content_type: "text/plain".into(),
            headers: vec![("Location".into(), location.into())],
            body: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    form: HashMap<String, String>,
}

type Handler = Box<dyn Fn(&CapturedRequest, usize) -> MockReply + Send + Sync>;

async fn start_mock_server(handler: Handler) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let captured = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::new(AtomicUsize::new(0));
    let captured_bg = captured.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handler = handler.clone();
            let captured = captured_bg.clone();
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers_str = String::from_utf8_lossy(&raw[..pos]);
                        for line in headers_str.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_length
                    {
                        break;
                    }
                }
                let Some(end) = header_end else {
                    return;
                };
                let head = String::from_utf8_lossy(&raw[..end - 4]);
                let mut lines = head.lines();
                let first = lines.next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let body_bytes = &raw[end..end + content_length.min(raw.len() - end)];
                let form = if method == "POST" {
                    url::form_urlencoded::parse(body_bytes)
                        .into_owned()
                        .collect()
                } else {
                    HashMap::new()
                };
                let req = CapturedRequest {
                    method,
                    path,
                    headers,
                    form,
                };
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                captured.lock().unwrap().push(req.clone());

                let reply = handler(&req, idx);
                let mut resp = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.content_type,
                    reply.body.len()
                );
                for (k, v) in &reply.headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&reply.body).await;
            });
        }
    });

    (format!("http://{addr}"), captured)
}

#[test]
fn file_download_origin_and_link_validation_enforce_slack_boundaries() {
    let prod = "https://slack.com";
    for ok in [
        "https://files.slack.com/files-pri/T0123456789-F0123456789/download/a.png",
        "https://files-origin.slack.com/files-tmb/T0123456789-F0123456789/a_360.jpg",
        "https://acme.slack.com/files-pri/T0123456789-F0123456789/a.txt",
        "https://files.slack.com:443/files-pri/T0123456789-F0123456789/a.png",
    ] {
        assert!(
            validate_file_download_url(ok, prod).is_ok(),
            "expected ok for {ok}"
        );
    }

    for bad in [
        "https://evil.example.com/a.png",
        "https://files.slack.com.evil.example.com/a.png",
        "http://files.slack.com/a.png",
        "http://127.0.0.1:8080/secret",
        "http://localhost:8080/secret",
        "http://169.254.169.254/latest/meta-data/",
        "https://user:pass@files.slack.com/a.png",
        "https://files.slack.com:8443/a.png",
        "https://files.slack.com/a.png#frag",
        "not-a-url",
    ] {
        let err = validate_file_download_url(bad, prod).unwrap_err();
        assert!(
            matches!(err.code.as_str(), "UNTRUSTED_ORIGIN" | "INVALID_RESPONSE"),
            "unexpected error for {bad}: {err:?}"
        );
    }

    let loopback = "http://127.0.0.1:41234";
    assert!(validate_file_download_url("http://127.0.0.1:41234/files-pri/a.png", loopback).is_ok());
    assert_eq!(
        validate_file_download_url("http://127.0.0.1:49999/files-pri/a.png", loopback)
            .unwrap_err()
            .code,
        "UNTRUSTED_ORIGIN"
    );
    assert_eq!(
        validate_file_download_url("https://evil.example.com/a.png", loopback)
            .unwrap_err()
            .code,
        "UNTRUSTED_ORIGIN"
    );
    assert_eq!(
        validate_file_download_url("http://user:pass@127.0.0.1:41234/a.png", loopback)
            .unwrap_err()
            .code,
        "UNTRUSTED_ORIGIN"
    );

    assert_eq!(
        parse_slack_file_link("https://acme.slack.com/files/U0123456789/F0123456789/shot.png")
            .unwrap(),
        "F0123456789"
    );
    assert_eq!(
        parse_slack_file_link("https://acme.slack.com/files/U0123456789/F0123456789/").unwrap(),
        "F0123456789"
    );
    assert_eq!(
        parse_slack_file_link(
            "https://files.slack.com/files-pri/T0123456789-F0123456789/download/shot.png"
        )
        .unwrap(),
        "F0123456789"
    );
    for bad_link in [
        "https://evil.example.com/files/U0123456789/F0123456789/shot.png",
        "http://acme.slack.com/files/U0123456789/F0123456789/shot.png",
        "https://user:pass@acme.slack.com/files/U0123456789/F0123456789/shot.png",
        "https://acme.slack.com:8443/files/U0123456789/F0123456789/shot.png",
        "https://acme.slack.com/files/U0123456789/C0123456789/shot.png",
        "https://acme.slack.com/files/U0123456789/F123/shot.png",
        "https://acme.slack.com/archives/C0123456789/p1794925250791819",
    ] {
        assert_eq!(
            parse_slack_file_link(bad_link).unwrap_err().code,
            "INVALID_INPUT",
            "expected INVALID_INPUT for {bad_link}"
        );
    }
}

#[tokio::test]
async fn get_file_validates_inputs_locally_before_auth_or_network() {
    let missing = temp_creds_path();
    let server =
        SlackServer::new(Config::for_test(missing.clone(), "http://127.0.0.1:1".into()).unwrap());

    for args in [
        json!({}),
        json!({
            "fileId": "F0123456789",
            "url": "https://acme.slack.com/files/U0123456789/F0123456789/a.png"
        }),
        json!({ "fileId": "not-a-file-id" }),
        json!({ "fileId": "C0123456789" }),
        json!({ "url": "https://evil.example.com/files/U0123456789/F0123456789/a.png" }),
        json!({ "fileId": "F0123456789", "mode": "stream" }),
        json!({ "fileId": "F0123456789", "variant": "thumb_999" }),
        json!({ "fileId": "F0123456789", "maxContentChars": 10 }),
        json!({ "fileId": "F0123456789", "extra": true }),
    ] {
        let err = server
            .execute("slack_get_file", args.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT", "args={args} got {err:?}");
    }

    let _ = fs::remove_dir_all(missing.parent().unwrap());
}

#[tokio::test]
async fn stdio_mcp_returns_native_image_block_and_thumbnail_variant() {
    let png_bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    let jpg_bytes: Vec<u8> = b"\xff\xd8\xff\xe0\x00\x10JFIF".to_vec();
    let png_for_mock = png_bytes.clone();
    let jpg_for_mock = jpg_bytes.clone();

    let base_holder = Arc::new(Mutex::new(String::new()));
    let base_for_handler = base_holder.clone();

    let (base, captured) = start_mock_server(Box::new(move |req, _| {
        let base_url = base_for_handler.lock().unwrap().clone();
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/files.info") => match req.form.get("file").map(String::as_str) {
                Some("F0123456789") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "F0123456789",
                        "name": "shot.png",
                        "title": "Screenshot",
                        "mimetype": "image/png",
                        "filetype": "png",
                        "pretty_type": "PNG",
                        "size": png_for_mock.len(),
                        "mode": "hosted",
                        "original_w": 800,
                        "original_h": 600,
                        "permalink": "https://acme.slack.com/files/U0123456789/F0123456789/shot.png",
                        "url_private_download": format!("{base_url}/files-pri/T1-F1/download/shot.png"),
                        "thumb_360": format!("{base_url}/files-tmb/T1-F1/shot_360.jpg")
                    }
                })),
                Some("F0987654321") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "F0987654321",
                        "name": "photo.heic",
                        "mimetype": "image/heic",
                        "filetype": "heic",
                        "size": 12_000_000,
                        "mode": "hosted",
                        "permalink": "https://acme.slack.com/files/U0123456789/F0987654321/photo.heic",
                        "url_private_download": format!("{base_url}/files-pri/T1-F2/photo.heic"),
                        "thumb_360": format!("{base_url}/files-tmb/T1-F2/photo_360.jpg")
                    }
                })),
                _ => MockReply::json(json!({ "ok": false, "error": "file_not_found" })),
            },
            ("GET", "/files-pri/T1-F1/download/shot.png") => {
                MockReply::bytes("image/png", png_for_mock.clone())
            }
            ("GET", "/files-tmb/T1-F2/photo_360.jpg") => {
                MockReply::bytes("image/jpeg; charset=binary", jpg_for_mock.clone())
            }
            _ => MockReply::json(json!({ "ok": false, "error": "unexpected" })),
        }
    }))
    .await;
    *base_holder.lock().unwrap() = base.clone();

    let creds_path = temp_creds_path();
    auth::save_credentials(&creds_path, &test_creds()).unwrap();

    let bin = env!("CARGO_BIN_EXE_slack-mcp");
    let mut child = Command::new(bin)
        .env("SLACK_MCP_CREDENTIALS_FILE", &creds_path)
        .env("SLACK_MCP_API_BASE", &base)
        .env_remove("SLACK_MCP_XOXC_TOKEN")
        .env_remove("SLACK_MCP_XOXD_TOKEN")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0" }
        }
    });
    stdin
        .write_all(format!("{init}\n").as_bytes())
        .await
        .unwrap();
    let _ = reader.next_line().await.unwrap().unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();

    // tools/list advertises slack_get_file as read-only.
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n")
        .await
        .unwrap();
    let list_resp: Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    let file_tool = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "slack_get_file")
        .expect("slack_get_file must be exposed");
    assert_eq!(file_tool["annotations"]["readOnlyHint"], true);

    // Original PNG via file permalink URL.
    let call_png = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "slack_get_file",
            "arguments": {
                "url": "https://acme.slack.com/files/U0123456789/F0123456789/shot.png"
            }
        }
    });
    stdin
        .write_all(format!("{call_png}\n").as_bytes())
        .await
        .unwrap();
    let png_resp: Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    let content = png_resp["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "expected text + image blocks: {png_resp}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(content[1]["data"], "iVBORw0KGgoAAAANSUhEUg==");
    let structured = &png_resp["result"]["structuredContent"];
    assert_eq!(structured["success"], true);
    assert_eq!(structured["delivery"], "image");
    assert_eq!(structured["variant"], "original");
    assert_eq!(structured["mimeType"], "image/png");
    assert_eq!(structured["bytes"], png_bytes.len());
    assert!(
        !structured.to_string().contains("iVBORw0KGgo"),
        "structuredContent should not duplicate base64 image payload"
    );

    // Oversized HEIC requested via thumb_360 bypasses original size pre-check and returns JPEG image block.
    let call_thumb = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "slack_get_file",
            "arguments": {
                "fileId": "F0987654321",
                "variant": "thumb_360"
            }
        }
    });
    stdin
        .write_all(format!("{call_thumb}\n").as_bytes())
        .await
        .unwrap();
    let thumb_resp: Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    let thumb_content = thumb_resp["result"]["content"].as_array().unwrap();
    assert_eq!(thumb_content.len(), 2, "got {thumb_resp}");
    assert_eq!(thumb_content[1]["type"], "image");
    assert_eq!(thumb_content[1]["mimeType"], "image/jpeg");
    assert_eq!(thumb_content[1]["data"], "/9j/4AAQSkZJRg==");
    assert_eq!(
        thumb_resp["result"]["structuredContent"]["variant"],
        "thumb_360"
    );

    // Verify auth headers were sent on the download GET.
    {
        let reqs = captured.lock().unwrap();
        let get_png = reqs
            .iter()
            .find(|r| r.method == "GET" && r.path == "/files-pri/T1-F1/download/shot.png")
            .unwrap();
        assert_eq!(
            get_png.headers.get("authorization").map(String::as_str),
            Some("Bearer xoxc-test-token-1234567890")
        );
        assert_eq!(
            get_png.headers.get("cookie").map(String::as_str),
            Some("d=xoxd-test-cookie-1234567890")
        );
    }

    drop(stdin);
    let _ = child.wait().await;
    let _ = fs::remove_dir_all(creds_path.parent().unwrap());
}

#[tokio::test]
async fn get_file_handles_text_snippets_nul_bytes_and_binary_downloads() {
    let base_holder = Arc::new(Mutex::new(String::new()));
    let base_for_handler = base_holder.clone();
    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n".to_vec();
    let pdf_for_mock = pdf_bytes.clone();

    let (base, captured) = start_mock_server(Box::new(move |req, _| {
        let base_url = base_for_handler.lock().unwrap().clone();
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/files.info") => match req.form.get("file").map(String::as_str) {
                Some("FSNIPPET001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FSNIPPET001",
                        "name": "hello.rs",
                        "mimetype": "text/plain",
                        "filetype": "rust",
                        "mode": "snippet",
                        "size": 12,
                        "url_private_download": format!("{base_url}/files-pri/snippet.rs")
                    },
                    "content": "fn main() {}",
                    "is_truncated": false
                })),
                Some("FTEXT000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FTEXT000001",
                        "name": "icon.svg",
                        "mimetype": "image/svg+xml",
                        "filetype": "svg",
                        "mode": "hosted",
                        "size": 100,
                        "url_private_download": format!("{base_url}/files-pri/icon.svg")
                    }
                })),
                Some("FNUL0000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FNUL0000001",
                        "name": "weird.txt",
                        "mimetype": "text/plain",
                        "filetype": "text",
                        "mode": "hosted",
                        "size": 6,
                        "url_private_download": format!("{base_url}/files-pri/weird.txt")
                    }
                })),
                Some("FPDF0000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FPDF0000001",
                        "name": "../../escape report (final).pdf",
                        "mimetype": "application/pdf",
                        "filetype": "pdf",
                        "pretty_type": "PDF",
                        "mode": "hosted",
                        "size": pdf_for_mock.len(),
                        "url_private_download": format!("{base_url}/files-pri/report.pdf")
                    }
                })),
                _ => MockReply::json(json!({ "ok": false, "error": "file_not_found" })),
            },
            ("GET", "/files-pri/icon.svg") => {
                MockReply::bytes("image/svg+xml", format!("<svg>{}</svg>", "a".repeat(120)))
            }
            ("GET", "/files-pri/weird.txt") => MockReply::bytes("text/plain", b"ab\x00cd".to_vec()),
            ("GET", "/files-pri/report.pdf") => {
                MockReply::bytes("application/pdf", pdf_for_mock.clone())
            }
            _ => MockReply::json(json!({ "ok": false, "error": "unexpected" })),
        }
    }))
    .await;
    *base_holder.lock().unwrap() = base.clone();

    let creds_path = temp_creds_path();
    auth::save_credentials(&creds_path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(creds_path.clone(), base).unwrap());

    // Non-truncated snippet uses files.info content without extra GET.
    let snippet = server
        .execute("slack_get_file", json!({ "fileId": "FSNIPPET001" }))
        .await
        .unwrap();
    assert_eq!(snippet["delivery"], "text");
    assert_eq!(snippet["content"], "fn main() {}");
    assert!(
        !captured
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.path == "/files-pri/snippet.rs")
    );

    // SVG is returned as inline text and respects maxContentChars.
    let svg = server
        .execute(
            "slack_get_file",
            json!({ "fileId": "FTEXT000001", "maxContentChars": 60 }),
        )
        .await
        .unwrap();
    assert_eq!(svg["delivery"], "text");
    assert_eq!(svg["truncated"], true);
    assert_eq!(svg["content"].as_str().unwrap().chars().count(), 60);

    // Text-labeled file with NUL bytes falls back to metadata delivery.
    let nul = server
        .execute("slack_get_file", json!({ "fileId": "FNUL0000001" }))
        .await
        .unwrap();
    assert_eq!(nul["delivery"], "metadata");
    assert!(nul.get("content").is_none());

    // PDF in auto mode returns metadata only without downloading.
    let pdf_auto = server
        .execute("slack_get_file", json!({ "fileId": "FPDF0000001" }))
        .await
        .unwrap();
    assert_eq!(pdf_auto["delivery"], "metadata");
    assert!(pdf_auto["hint"].as_str().unwrap().contains("download"));
    assert!(
        !captured
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.path == "/files-pri/report.pdf")
    );

    // PDF in download mode writes sanitized filename in private 0700/0600 temp dir.
    let pdf_dl = server
        .execute(
            "slack_get_file",
            json!({ "fileId": "FPDF0000001", "mode": "download" }),
        )
        .await
        .unwrap();
    assert_eq!(pdf_dl["delivery"], "file");
    assert_eq!(pdf_dl["bytesWritten"], pdf_bytes.len());
    assert_eq!(pdf_dl["contentType"], "application/pdf");
    let local_path = Path::new(pdf_dl["localPath"].as_str().unwrap());
    assert!(local_path.starts_with(std::env::temp_dir()));
    let file_name = local_path.file_name().unwrap().to_str().unwrap();
    assert!(file_name.starts_with("FPDF0000001-"));
    assert!(file_name.ends_with(".pdf"));
    assert!(!file_name.contains(".."));
    assert_eq!(fs::read(local_path).unwrap(), pdf_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = fs::metadata(local_path).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(local_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    let _ = fs::remove_dir_all(local_path.parent().unwrap());
    let _ = fs::remove_dir_all(creds_path.parent().unwrap());
}

#[tokio::test]
async fn get_file_enforces_security_and_error_contracts() {
    let base_holder = Arc::new(Mutex::new(String::new()));
    let base_for_handler = base_holder.clone();
    let retry_hits = Arc::new(AtomicUsize::new(0));
    let retry_hits_bg = retry_hits.clone();

    let (base, captured) = start_mock_server(Box::new(move |req, _| {
        let base_url = base_for_handler.lock().unwrap().clone();
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/files.info") => match req.form.get("file").map(String::as_str) {
                Some("FEVIL000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FEVIL000001",
                        "name": "a.png",
                        "mimetype": "image/png",
                        "mode": "hosted",
                        "size": 10,
                        "url_private_download": "https://evil.example.com/steal.png"
                    }
                })),
                Some("FREDIR00001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FREDIR00001",
                        "name": "a.png",
                        "mimetype": "image/png",
                        "mode": "hosted",
                        "size": 10,
                        "url_private_download": format!("{base_url}/files-pri/redir")
                    }
                })),
                Some("FHTML000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FHTML000001",
                        "name": "a.png",
                        "mimetype": "image/png",
                        "mode": "hosted",
                        "size": 10,
                        "url_private_download": format!("{base_url}/files-pri/login")
                    }
                })),
                Some("FBIG0000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FBIG0000001",
                        "name": "huge.png",
                        "mimetype": "image/png",
                        "mode": "hosted",
                        "size": 10_000_000,
                        "url_private_download": format!("{base_url}/files-pri/huge.png")
                    }
                })),
                Some("FSTREAMBIG1") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FSTREAMBIG1",
                        "name": "lied.bin",
                        "mimetype": "application/octet-stream",
                        "mode": "hosted",
                        "size": 10,
                        "url_private_download": format!("{base_url}/files-pri/lied.bin")
                    }
                })),
                Some("FEXT0000001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FEXT0000001",
                        "name": "Spec Doc",
                        "mimetype": "application/vnd.google-apps.document",
                        "mode": "external",
                        "is_external": true,
                        "external_type": "gdrive",
                        "external_url": "https://docs.google.com/document/d/123",
                        "permalink": "https://acme.slack.com/files/U1/FEXT0000001/spec"
                    }
                })),
                Some("FTOMB000001") => MockReply::json(json!({
                    "ok": true,
                    "file": { "id": "FTOMB000001", "mode": "tombstone" }
                })),
                Some("FDENIED0001") => MockReply::json(json!({
                    "ok": true,
                    "file": { "id": "FDENIED0001", "file_access": "access_denied" }
                })),
                Some("FDELETED001") => {
                    MockReply::json(json!({ "ok": false, "error": "file_deleted" }))
                }
                Some("FRETRY00001") => MockReply::json(json!({
                    "ok": true,
                    "file": {
                        "id": "FRETRY00001",
                        "name": "note.txt",
                        "mimetype": "text/plain",
                        "mode": "hosted",
                        "size": 2,
                        "url_private_download": format!("{base_url}/files-pri/retry.txt")
                    }
                })),
                _ => MockReply::json(json!({ "ok": false, "error": "file_not_found" })),
            },
            ("GET", "/files-pri/redir") => MockReply::redirect("https://evil.example.com/leak"),
            ("GET", "/files-pri/login") => {
                MockReply::bytes("text/html; charset=utf-8", "<html>Sign in to Slack</html>")
            }
            ("GET", "/files-pri/lied.bin") => {
                MockReply::bytes("application/octet-stream", vec![b'x'; 8 * 1024 * 1024 + 1])
            }
            ("GET", "/files-pri/retry.txt") => {
                if retry_hits_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                    MockReply {
                        status: 429,
                        content_type: "text/plain".into(),
                        headers: vec![("Retry-After".into(), "0".into())],
                        body: Vec::new(),
                    }
                } else {
                    MockReply::bytes("text/plain", "ok")
                }
            }
            _ => MockReply::json(json!({ "ok": false, "error": "unexpected" })),
        }
    }))
    .await;
    *base_holder.lock().unwrap() = base.clone();

    let creds_path = temp_creds_path();
    auth::save_credentials(&creds_path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(creds_path.clone(), base).unwrap());

    assert_eq!(
        server
            .execute("slack_get_file", json!({ "fileId": "FEVIL000001" }))
            .await
            .unwrap_err()
            .code,
        "UNTRUSTED_ORIGIN"
    );
    assert_eq!(
        server
            .execute("slack_get_file", json!({ "fileId": "FREDIR00001" }))
            .await
            .unwrap_err()
            .code,
        "HTTP_REDIRECT_BLOCKED"
    );

    let html_err = server
        .execute("slack_get_file", json!({ "fileId": "FHTML000001" }))
        .await
        .unwrap_err();
    assert_eq!(html_err.code, "AUTH_REQUIRED");
    assert!(html_err.recovery.is_some());

    let big_err = server
        .execute("slack_get_file", json!({ "fileId": "FBIG0000001" }))
        .await
        .unwrap_err();
    assert_eq!(big_err.code, "RESPONSE_TOO_LARGE");
    assert!(big_err.message.contains("thumb_1024"));
    assert!(
        !captured
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.path == "/files-pri/huge.png")
    );

    assert_eq!(
        server
            .execute(
                "slack_get_file",
                json!({ "fileId": "FSTREAMBIG1", "mode": "download" })
            )
            .await
            .unwrap_err()
            .code,
        "RESPONSE_TOO_LARGE"
    );

    assert_eq!(
        server
            .execute("slack_get_file", json!({ "fileId": "FEXT0000001" }))
            .await
            .unwrap_err()
            .code,
        "UNSUPPORTED_FILE"
    );
    let ext_meta = server
        .execute(
            "slack_get_file",
            json!({ "fileId": "FEXT0000001", "mode": "metadata" }),
        )
        .await
        .unwrap();
    assert_eq!(ext_meta["delivery"], "metadata");
    assert_eq!(ext_meta["file"]["isExternal"], true);
    assert_eq!(ext_meta["file"]["externalType"], "gdrive");

    assert_eq!(
        server
            .execute("slack_get_file", json!({ "fileId": "FTOMB000001" }))
            .await
            .unwrap_err()
            .code,
        "NOT_FOUND"
    );
    assert_eq!(
        server
            .execute("slack_get_file", json!({ "fileId": "FDELETED001" }))
            .await
            .unwrap_err()
            .code,
        "NOT_FOUND"
    );
    assert_eq!(
        server
            .execute("slack_get_file", json!({ "fileId": "FDENIED0001" }))
            .await
            .unwrap_err()
            .code,
        "PERMISSION_DENIED"
    );

    let retried = server
        .execute("slack_get_file", json!({ "fileId": "FRETRY00001" }))
        .await
        .unwrap();
    assert_eq!(retried["content"], "ok");
    assert_eq!(retry_hits.load(Ordering::SeqCst), 2);

    let _ = fs::remove_dir_all(creds_path.parent().unwrap());
}

#[tokio::test]
async fn history_and_search_files_enrich_file_metadata_while_preserving_fields() {
    let (base, _) = start_mock_server(Box::new(|req, _| match req.path.as_str() {
        "/api/conversations.history" => MockReply::json(json!({
            "ok": true,
            "messages": [{
                "ts": "1795000000.000100",
                "user": "U0123456789",
                "text": "See attached",
                "files": [{
                    "id": "F0123456789",
                    "name": "shot.png",
                    "title": "Dashboard",
                    "mimetype": "image/png",
                    "filetype": "png",
                    "pretty_type": "PNG",
                    "size": 4321,
                    "mode": "hosted",
                    "original_w": 1280,
                    "original_h": 720,
                    "permalink": "https://acme.slack.com/files/U0123456789/F0123456789/shot.png"
                }]
            }]
        })),
        "/api/search.files" => MockReply::json(json!({
            "ok": true,
            "files": {
                "total": 1,
                "matches": [{
                    "id": "F0123456789",
                    "name": "shot.png",
                    "title": "Dashboard",
                    "mimetype": "image/png",
                    "filetype": "png",
                    "pretty_type": "PNG",
                    "size": 4321,
                    "mode": "hosted",
                    "original_w": 1280,
                    "original_h": 720,
                    "user": "U0123456789",
                    "created": 1795000000,
                    "permalink": "https://acme.slack.com/files/U0123456789/F0123456789/shot.png"
                }]
            }
        })),
        "/api/users.list" => MockReply::json(json!({ "ok": true, "members": [] })),
        "/api/auth.test" => {
            MockReply::json(json!({ "ok": true, "url": "https://acme.slack.com/" }))
        }
        _ => MockReply::json(json!({ "ok": true })),
    }))
    .await;

    let creds_path = temp_creds_path();
    auth::save_credentials(&creds_path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(creds_path.clone(), base).unwrap());

    let hist = server
        .execute("slack_get_history", json!({ "channel": "C0123456789" }))
        .await
        .unwrap();
    let msg_file = &hist["messages"][0]["files"][0];
    assert_eq!(msg_file["id"], "F0123456789");
    assert_eq!(msg_file["name"], "shot.png");
    assert_eq!(msg_file["title"], "Dashboard");
    assert_eq!(msg_file["mimetype"], "image/png");
    assert_eq!(msg_file["filetype"], "png");
    assert_eq!(msg_file["prettyType"], "PNG");
    assert_eq!(msg_file["size"], 4321);
    assert_eq!(msg_file["mode"], "hosted");
    assert_eq!(msg_file["width"], 1280);
    assert_eq!(msg_file["height"], 720);

    let search = server
        .execute("slack_search_files", json!({ "query": "shot" }))
        .await
        .unwrap();
    let search_file = &search["files"][0];
    assert_eq!(search_file["id"], "F0123456789");
    assert_eq!(search_file["userId"], "U0123456789");
    assert_eq!(search_file["created"], 1795000000);
    assert_eq!(search_file["size"], 4321);
    assert_eq!(search_file["filetype"], "png");
    assert_eq!(search_file["width"], 1280);
    assert_eq!(search_file["height"], 720);

    let _ = fs::remove_dir_all(creds_path.parent().unwrap());
}
