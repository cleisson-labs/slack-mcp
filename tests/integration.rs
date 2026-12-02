use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use slack_mcp::{
    auth::{self, Credentials},
    config::{Config, validate_api_base},
    drafts,
    normalize::parse_slack_link,
    server::SlackServer,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};
use uuid::Uuid;

struct MockReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Value,
}

impl MockReply {
    fn ok(body: Value) -> Self {
        Self {
            status: 200,
            headers: vec![],
            body,
        }
    }
}

#[derive(Clone)]
struct CapturedRequest {
    method: String,
    auth_header: String,
    cookie_header: String,
    form: HashMap<String, String>,
}

type Handler = Box<dyn Fn(&str, &HashMap<String, String>, usize) -> MockReply + Send + Sync>;

async fn start_mock_slack(handler: Handler) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<CapturedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = captured.clone();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        let mut call_index = 0usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            let captured = captured_bg.clone();
            let handler = handler.clone();
            let current_index = call_index;
            call_index += 1;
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
                let request_line = lines.next().unwrap_or_default();
                let path = request_line.split_whitespace().nth(1).unwrap_or_default();
                let method = path.trim_start_matches("/api/").to_string();
                let mut auth_header = String::new();
                let mut cookie_header = String::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("authorization") {
                            auth_header = v.trim().to_string();
                        } else if k.eq_ignore_ascii_case("cookie") {
                            cookie_header = v.trim().to_string();
                        }
                    }
                }
                let body_bytes = &raw[end..end + content_length.min(raw.len() - end)];
                let form: HashMap<String, String> = url::form_urlencoded::parse(body_bytes)
                    .into_owned()
                    .collect();

                captured.lock().unwrap().push(CapturedRequest {
                    method: method.clone(),
                    auth_header,
                    cookie_header,
                    form: form.clone(),
                });

                let reply = handler(&method, &form, current_index);
                let json_bytes = serde_json::to_vec(&reply.body).unwrap();
                let mut response = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    json_bytes.len()
                );
                for (k, v) in reply.headers {
                    response.push_str(&format!("{k}: {v}\r\n"));
                }
                response.push_str("\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(&json_bytes).await;
            });
        }
    });

    (format!("http://{addr}"), captured)
}

fn temp_creds_path() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slack-mcp-test-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("credentials.env")
}

fn test_creds() -> Credentials {
    Credentials {
        xoxc: "xoxc-test-token-1234567890".into(),
        xoxd: "xoxd-test-cookie-1234567890%3D%3D".into(),
    }
}

#[test]
fn credentials_redact_debug_and_validate_formats() {
    let creds = test_creds();
    let dbg = format!("{creds:?}");
    assert!(!dbg.contains("1234567890"));
    assert!(dbg.contains("<redacted>"));

    let parsed = auth::parse_env_credentials(
        "# comment\n\nSLACK_MCP_XOXC_TOKEN=\"xoxc-test-token-1234567890\"\nSLACK_MCP_XOXD_TOKEN='xoxd-test-cookie-1234567890=foo'\n",
        false,
    )
    .unwrap();
    assert_eq!(parsed.xoxc, "xoxc-test-token-1234567890");
    assert_eq!(parsed.xoxd, "xoxd-test-cookie-1234567890=foo");

    assert!(
        auth::parse_env_credentials("SLACK_MCP_XOXC_TOKEN=xoxc-only-one-token-123", false).is_err()
    );
    assert!(auth::parse_env_credentials("UNRELATED=1", false).is_err());
    assert!(
        auth::validate_credentials("xoxp-wrong-prefix-123456", "xoxd-valid-cookie-123456").is_err()
    );
    assert!(
        auth::validate_credentials("xoxc-valid-token-123456", "xoxd-has;semicolon-123456").is_err()
    );
}

#[test]
fn api_base_validation_enforces_slack_https_or_loopback() {
    assert_eq!(
        validate_api_base("https://slack.com").unwrap(),
        "https://slack.com"
    );
    assert_eq!(
        validate_api_base("https://acme.slack.com/").unwrap(),
        "https://acme.slack.com"
    );
    assert!(validate_api_base("http://127.0.0.1:9999").is_ok());
    assert!(validate_api_base("https://evil.example.com").is_err());
    assert!(validate_api_base("http://slack.com").is_err());
    assert!(validate_api_base("https://slack.com/api").is_err());
}

#[test]
fn rich_text_draft_roundtrip_and_link_parsing() {
    let blocks = drafts::text_to_rich_text_blocks("Hello team\n```rust\nfn main() {}\n```\nDone");
    assert_eq!(blocks[0]["type"], "rich_text");
    let elements = blocks[0]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 3);
    assert_eq!(elements[0]["type"], "rich_text_section");
    assert_eq!(elements[1]["type"], "rich_text_preformatted");
    assert_eq!(elements[2]["type"], "rich_text_section");
    let extracted = drafts::extract_blocks_text(&blocks);
    assert!(extracted.contains("Hello team"));
    assert!(extracted.contains("fn main() {}"));
    assert!(extracted.contains("Done"));

    let link = parse_slack_link(
        "https://acme.slack.com/archives/C0123456789/p1794925250791819?thread_ts=1794925200.111111",
    )
    .unwrap();
    assert_eq!(link.channel_id, "C0123456789");
    assert_eq!(link.ts, "1794925250.791819");
    assert_eq!(link.thread_ts.as_deref(), Some("1794925200.111111"));
    assert!(
        parse_slack_link("https://evil.example.com/archives/C0123456789/p1794925250791819")
            .is_err()
    );
}

#[test]
fn save_credentials_sets_private_permissions() {
    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let cfg = Config::for_test(path.clone(), "http://127.0.0.1:1".into()).unwrap();
    let (loaded, source) = auth::load_credentials(&cfg).unwrap();
    assert_eq!(source, "credentials-file");
    assert_eq!(loaded, test_creds());
    assert!(auth::clear_credentials(&path).unwrap());
    assert!(!path.exists());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn drafts_crud_and_write_operations_send_expected_payloads() {
    let (base, captured) = start_mock_slack(Box::new(|method, form, _| match method {
        "auth.test" => MockReply::ok(json!({
            "ok": true,
            "user": "alice",
            "user_id": "U0123456789",
            "team": "Acme",
            "team_id": "T0123456789",
            "url": "https://acme.slack.com/"
        })),
        "users.conversations" => MockReply::ok(json!({
            "ok": true,
            "channels": [
                { "id": "C0123456789", "name": "engineering", "is_private": false }
            ],
            "response_metadata": { "next_cursor": "" }
        })),
        "users.list" => MockReply::ok(json!({
            "ok": true,
            "members": [
                { "id": "U0123456789", "name": "alice", "profile": { "display_name": "Alice", "email": "alice@acme.test" } }
            ],
            "response_metadata": { "next_cursor": "" }
        })),
        "drafts.create" => MockReply::ok(json!({
            "ok": true,
            "draft": {
                "id": "Dr00000001",
                "client_msg_id": form.get("client_msg_id").cloned().unwrap_or_default(),
                "destinations": serde_json::from_str::<Value>(form.get("destinations").map(String::as_str).unwrap_or("[]")).unwrap(),
                "blocks": serde_json::from_str::<Value>(form.get("blocks").map(String::as_str).unwrap_or("[]")).unwrap(),
                "file_ids": [],
                "last_updated_ts": "1795000000.000100",
                "is_sent": false,
                "is_deleted": false
            }
        })),
        "drafts.list" => MockReply::ok(json!({
            "ok": true,
            "has_more": false,
            "drafts": [{
                "id": "Dr00000001",
                "destinations": [{ "channel_id": "C0123456789", "thread_ts": "1794999999.000001" }],
                "blocks": [{ "type": "rich_text", "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "Initial draft" }] }] }],
                "file_ids": [],
                "last_updated_ts": "1795000000.000100",
                "is_sent": false,
                "is_deleted": false
            }]
        })),
        "drafts.update" => MockReply::ok(json!({
            "ok": true,
            "draft": {
                "id": form.get("draft_id").cloned().unwrap_or_default(),
                "destinations": serde_json::from_str::<Value>(form.get("destinations").map(String::as_str).unwrap_or("[]")).unwrap(),
                "blocks": serde_json::from_str::<Value>(form.get("blocks").map(String::as_str).unwrap_or("[]")).unwrap(),
                "file_ids": [],
                "last_updated_ts": "1795000001.000200",
                "is_sent": false,
                "is_deleted": false
            }
        })),
        "drafts.delete" => MockReply::ok(json!({ "ok": true })),
        "chat.postMessage" => MockReply::ok(json!({
            "ok": true,
            "channel": form.get("channel").cloned().unwrap_or_default(),
            "ts": "1795000010.000300"
        })),
        "chat.update" => MockReply::ok(json!({
            "ok": true,
            "channel": form.get("channel").cloned().unwrap_or_default(),
            "ts": form.get("ts").cloned().unwrap_or_default()
        })),
        "chat.delete" | "reactions.add" | "reactions.remove" | "conversations.mark" => {
            MockReply::ok(json!({ "ok": true }))
        }
        "client.counts" => MockReply::ok(json!({
            "ok": true,
            "ims": [{ "id": "D0123456789", "has_unreads": true, "mention_count": 1, "last_read": "1795000000.0", "latest": "1795000005.0" }],
            "mpims": [],
            "channels": [],
            "threads": { "has_unreads": false, "mention_count": 0 }
        })),
        "conversations.history" => MockReply::ok(json!({
            "ok": true,
            "has_more": false,
            "messages": [{ "ts": "1795000005.000000", "user": "U0123456789", "text": "Unread ping" }]
        })),
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // Status verifies xoxc/xoxd headers are sent properly.
    let status = server.execute("slack_status", json!({})).await.unwrap();
    assert_eq!(status["authenticated"], true);
    assert_eq!(status["profile"]["team"], "Acme");

    // Create draft by #channel-name with thread reply.
    let created = server
        .execute(
            "slack_create_draft",
            json!({
                "channel": "#engineering",
                "text": "Review ready for deploy",
                "threadTs": "1794999999.000001",
                "broadcast": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["draft"]["draftId"], "Dr00000001");
    assert_eq!(created["draft"]["channelId"], "C0123456789");
    assert_eq!(created["draft"]["text"], "Review ready for deploy");

    // Update draft omitting lastUpdatedTs and channel -> auto-resolves from drafts.list.
    let updated = server
        .execute(
            "slack_update_draft",
            json!({ "draftId": "Dr00000001", "text": "Updated draft text" }),
        )
        .await
        .unwrap();
    assert_eq!(updated["draft"]["text"], "Updated draft text");
    assert_eq!(updated["draft"]["lastUpdatedTs"], "1795000001.000200");

    // Delete draft omitting lastUpdatedTs -> auto-resolves from drafts.list.
    let deleted = server
        .execute("slack_delete_draft", json!({ "draftId": "Dr00000001" }))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);

    // Send, edit, react, mark read, delete message.
    let sent = server
        .execute(
            "slack_send_message",
            json!({ "channel": "#engineering", "text": "Deployed!" }),
        )
        .await
        .unwrap();
    assert_eq!(sent["ts"], "1795000010.000300");
    assert_eq!(
        sent["permalink"],
        "https://acme.slack.com/archives/C0123456789/p1795000010000300"
    );

    let edited = server
        .execute(
            "slack_update_message",
            json!({ "channel": "C0123456789", "ts": "1795000010.000300", "text": "Deployed v2!" }),
        )
        .await
        .unwrap();
    assert_eq!(edited["updated"], true);

    let reacted = server
        .execute(
            "slack_add_reaction",
            json!({ "channel": "C0123456789", "ts": "1795000010.000300", "emoji": ":rocket:" }),
        )
        .await
        .unwrap();
    assert_eq!(reacted["emoji"], "rocket");

    let unread = server
        .execute("slack_get_unread", json!({ "includeMessages": true }))
        .await
        .unwrap();
    assert_eq!(unread["unreadCount"], 1);
    assert_eq!(
        unread["conversations"][0]["messages"][0]["userName"],
        "Alice"
    );

    let reqs = captured.lock().unwrap();
    assert!(reqs.iter().all(|r| {
        r.auth_header == "Bearer xoxc-test-token-1234567890"
            && r.cookie_header == "d=xoxd-test-cookie-1234567890%3D%3D"
    }));
    let create_req = reqs.iter().find(|r| r.method == "drafts.create").unwrap();
    assert_eq!(
        create_req.form.get("is_from_composer").map(String::as_str),
        Some("false")
    );
    assert_eq!(
        create_req.form.get("file_ids").map(String::as_str),
        Some("[]")
    );
    let update_req = reqs.iter().find(|r| r.method == "drafts.update").unwrap();
    assert_eq!(
        update_req
            .form
            .get("client_last_updated_ts")
            .map(String::as_str),
        Some("1795000000.000100")
    );
    let react_req = reqs.iter().find(|r| r.method == "reactions.add").unwrap();
    assert_eq!(
        react_req.form.get("name").map(String::as_str),
        Some("rocket")
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn auth_failure_attaches_structured_recovery_and_blocks_redirects() {
    let (base, _) = start_mock_slack(Box::new(|method, _, _| match method {
        "auth.test" => MockReply::ok(json!({ "ok": false, "error": "invalid_auth" })),
        "drafts.list" => MockReply {
            status: 302,
            headers: vec![("Location".into(), "https://evil.example.com".into())],
            body: json!({}),
        },
        _ => MockReply::ok(json!({ "ok": false, "error": "draft_has_conflict" })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    let auth_err = server.execute("slack_status", json!({})).await.unwrap_err();
    assert_eq!(auth_err.code, "AUTH_REQUIRED");
    assert_eq!(
        auth_err.recovery.as_ref().unwrap().verify_tool,
        "slack_status"
    );
    assert!(!auth_err.authentication.as_ref().unwrap().session_verified);

    let redirect_err = server
        .execute("slack_list_drafts", json!({}))
        .await
        .unwrap_err();
    assert_eq!(redirect_err.code, "HTTP_REDIRECT_BLOCKED");

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn stdio_mcp_initializes_lazily_without_credentials_and_exposes_draft_tools() {
    let bin = env!("CARGO_BIN_EXE_slack-mcp");
    let missing_creds = temp_creds_path();

    let mut child = Command::new(bin)
        .env("SLACK_MCP_CREDENTIALS_FILE", &missing_creds)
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
    let init_line = reader.next_line().await.unwrap().unwrap();
    let init_resp: Value = serde_json::from_str(&init_line).unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "slack-mcp");

    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    stdin
        .write_all(format!("{initialized}\n").as_bytes())
        .await
        .unwrap();

    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} });
    stdin
        .write_all(format!("{list}\n").as_bytes())
        .await
        .unwrap();
    let list_line = reader.next_line().await.unwrap().unwrap();
    let list_resp: Value = serde_json::from_str(&list_line).unwrap();
    let tool_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "slack_status",
        "slack_list_drafts",
        "slack_create_draft",
        "slack_update_draft",
        "slack_delete_draft",
        "slack_send_message",
        "slack_get_history",
        "slack_get_unread",
    ] {
        assert!(tool_names.contains(&expected), "missing tool {expected}");
    }

    // Calling slack_status without credentials returns structured AUTH_REQUIRED error.
    let call = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "slack_status", "arguments": {} }
    });
    stdin
        .write_all(format!("{call}\n").as_bytes())
        .await
        .unwrap();
    let call_line = reader.next_line().await.unwrap().unwrap();
    let call_resp: Value = serde_json::from_str(&call_line).unwrap();
    assert_eq!(call_resp["result"]["isError"], true);
    assert_eq!(
        call_resp["result"]["structuredContent"]["error"]["code"],
        "AUTH_REQUIRED"
    );

    drop(stdin);
    let _ = child.wait().await;
    let _ = fs::remove_dir_all(missing_creds.parent().unwrap());
}

#[tokio::test]
async fn cli_auth_import_preserves_existing_on_failure_and_supports_lifecycle() {
    let (base, _) = start_mock_slack(Box::new(|method, _, call_index| match method {
        "auth.test" if call_index == 0 => MockReply::ok(json!({
            "ok": true,
            "user": "alice",
            "user_id": "U0123456789",
            "team": "Acme",
            "team_id": "T0123456789",
            "url": "https://acme.slack.com/"
        })),
        "auth.test" => MockReply::ok(json!({ "ok": false, "error": "invalid_auth" })),
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let bin = env!("CARGO_BIN_EXE_slack-mcp");
    let dest = temp_creds_path();
    let source = dest.parent().unwrap().join("legacy-slack.env");
    fs::write(
        &source,
        "SLACK_MCP_XOXC_TOKEN=\"xoxc-test-token-1234567890\"\nSLACK_MCP_XOXD_TOKEN=\"xoxd-test-cookie-1234567890%3D\"\nSLACK_MCP_ADD_MESSAGE_TOOL=true\n",
    )
    .unwrap();

    let version = Command::new(bin).arg("--version").output().await.unwrap();
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("slack-mcp "));

    let imported = Command::new(bin)
        .env("SLACK_MCP_API_BASE", &base)
        .env_remove("SLACK_MCP_XOXC_TOKEN")
        .env_remove("SLACK_MCP_XOXD_TOKEN")
        .args([
            "--credentials-file",
            dest.to_str().unwrap(),
            "auth",
            "import",
            source.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(imported.status.success());
    let imported_json: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(imported_json["authenticated"], true);
    assert_eq!(imported_json["authSource"], "credentials-file");
    let saved_before = fs::read_to_string(&dest).unwrap();
    assert!(!saved_before.contains("SLACK_MCP_ADD_MESSAGE_TOOL"));

    // Second import hits invalid_auth on the mock server and must leave saved credentials untouched.
    let bad_source = dest.parent().unwrap().join("bad-slack.env");
    fs::write(
        &bad_source,
        "SLACK_MCP_XOXC_TOKEN=xoxc-different-bad-token-9999\nSLACK_MCP_XOXD_TOKEN=xoxd-different-bad-cookie-9999\n",
    )
    .unwrap();
    let rejected = Command::new(bin)
        .env("SLACK_MCP_API_BASE", &base)
        .env_remove("SLACK_MCP_XOXC_TOKEN")
        .env_remove("SLACK_MCP_XOXD_TOKEN")
        .args([
            "--credentials-file",
            dest.to_str().unwrap(),
            "auth",
            "import",
            bad_source.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(fs::read_to_string(&dest).unwrap(), saved_before);

    let local_status = Command::new(bin)
        .env_remove("SLACK_MCP_XOXC_TOKEN")
        .env_remove("SLACK_MCP_XOXD_TOKEN")
        .args([
            "--credentials-file",
            dest.to_str().unwrap(),
            "auth",
            "status",
        ])
        .output()
        .await
        .unwrap();
    assert!(local_status.status.success());
    let status_json: Value = serde_json::from_slice(&local_status.stdout).unwrap();
    assert_eq!(status_json["configured"], true);
    assert_eq!(status_json["authSource"], "credentials-file");
    assert_eq!(status_json["authentication"]["sessionVerified"], false);

    let logged_out = Command::new(bin)
        .args([
            "--credentials-file",
            dest.to_str().unwrap(),
            "auth",
            "logout",
        ])
        .output()
        .await
        .unwrap();
    assert!(logged_out.status.success());
    assert!(!dest.exists());

    let _ = fs::remove_dir_all(dest.parent().unwrap());
}
