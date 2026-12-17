use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use slack_mcp::{
    auth::{self, Credentials},
    config::Config,
    server::SlackServer,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};
use uuid::Uuid;

fn temp_creds_path() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slack-mcp-schema-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("credentials.env")
}

fn test_creds() -> Credentials {
    Credentials {
        xoxc: "xoxc-test-token-1234567890".into(),
        xoxd: "xoxd-test-cookie-1234567890".into(),
    }
}

type CapturedForms = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

async fn start_capture_mock() -> (String, CapturedForms) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: CapturedForms = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = captured.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let captured = captured_bg.clone();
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
                let path = head
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default();
                let method = path.trim_start_matches("/api/").to_string();
                let body_bytes = &raw[end..end + content_length.min(raw.len() - end)];
                let form: HashMap<String, String> = url::form_urlencoded::parse(body_bytes)
                    .into_owned()
                    .collect();
                captured
                    .lock()
                    .unwrap()
                    .push((method.clone(), form.clone()));

                let reply = match method.as_str() {
                    "auth.test" => json!({
                        "ok": true,
                        "url": "https://acme.slack.com/"
                    }),
                    "chat.postMessage" => json!({
                        "ok": true,
                        "channel": form.get("channel").cloned().unwrap_or_default(),
                        "ts": "1795000010.000300"
                    }),
                    "drafts.create" => json!({
                        "ok": true,
                        "draft": {
                            "id": "Dr00000001",
                            "destinations": [{ "channel_id": "C0123456789" }],
                            "blocks": serde_json::from_str::<Value>(
                                form.get("blocks").map(String::as_str).unwrap_or("[]")
                            ).unwrap(),
                            "last_updated_ts": "1795000000.000100"
                        }
                    }),
                    _ => json!({ "ok": true }),
                };
                let body = serde_json::to_vec(&reply).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });

    (format!("http://{addr}"), captured)
}

#[tokio::test]
async fn unknown_fields_and_invalid_args_fail_locally_before_auth_or_network() {
    let missing_creds = temp_creds_path();
    let server = SlackServer::new(
        Config::for_test(missing_creds.clone(), "http://127.0.0.1:1".into()).unwrap(),
    );

    // additionalProperties: false enforcement across tools.
    for (tool, args) in [
        (
            "slack_send_message",
            json!({ "channel": "C0123456789", "text": "reply", "thread_ts": "1795000000.000100" }),
        ),
        ("slack_list_channels", json!({ "bogus": 1 })),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "hi", "date_scheduled": 1795100000 }),
        ),
    ] {
        let err = server.execute(tool, args).await.unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT", "tool={tool} got {err:?}");
    }

    // Argument validation must happen before resolve_channel / find_existing_draft / auth.
    for (tool, args) in [
        ("slack_send_message", json!({ "channel": "U0123456789" })),
        (
            "slack_send_message",
            json!({ "channel": "C0123456789", "text": "hi", "unfurlLinks": "false" }),
        ),
        (
            "slack_send_message",
            json!({ "channel": "C0123456789", "text": "hi", "replyBroadcast": 123 }),
        ),
        (
            "slack_add_reaction",
            json!({ "channel": "U0123456789", "ts": "1795000010.000300", "emoji": ":::" }),
        ),
        (
            "slack_add_reaction",
            json!({ "channel": "U0123456789", "ts": "1795000010.000300", "emoji": ":   :" }),
        ),
        (
            "slack_remove_reaction",
            json!({ "channel": "U0123456789", "ts": "1795000010.000300", "emoji": ":   :" }),
        ),
        ("slack_create_draft", json!({ "channel": "U0123456789" })),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "hi", "dateScheduled": -5 }),
        ),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "hi", "dateScheduled": "1795000000" }),
        ),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "hi", "dateScheduled": 1795000000.5 }),
        ),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "hi", "dateScheduled": true }),
        ),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "blocks": [{ "type": "rich_text" }], "text": 123 }),
        ),
        (
            "slack_update_draft",
            json!({ "draftId": "Dr01", "text": "hi", "lastUpdatedTs": 123 }),
        ),
        (
            "slack_update_draft",
            json!({ "draftId": "Dr01", "text": "hi", "lastUpdatedTs": "not-a-ts" }),
        ),
        (
            "slack_update_draft",
            json!({ "draftId": "Dr01", "text": "hi", "lastUpdatedTs": "1795000000.1380270" }),
        ),
        (
            "slack_delete_draft",
            json!({ "draftId": "Dr01", "lastUpdatedTs": "1795000000.1380270" }),
        ),
        (
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "hi", "replaceExisting": "yes" }),
        ),
        ("slack_list_drafts", json!({ "includeBlocks": "yes" })),
        (
            "slack_update_draft",
            json!({ "draftId": "Dr01", "text": "hi", "threadTs": 123, "broadcast": "yes" }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "sort": "bogus" }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "sort": "" }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "sort": " score " }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "sortDir": "up" }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "channel": "#" }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "from": "@" }),
        ),
        (
            "slack_search_messages",
            json!({ "query": "deploy", "after": "2026-13-45" }),
        ),
        (
            "slack_open_dm",
            json!({ "users": ["U0123456789,U0987654321"] }),
        ),
        ("slack_open_dm", json!({ "users": ["not-a-user-id"] })),
        (
            "slack_get_history",
            json!({ "channel": "U0123456789", "limit": 999 }),
        ),
        ("slack_get_message", json!({ "channel": "U0123456789" })),
        ("slack_get_thread", json!({ "channel": "U0123456789" })),
        ("slack_delete_message", json!({ "channel": "U0123456789" })),
        ("slack_mark_read", json!({ "channel": "U0123456789" })),
        ("slack_get_reactions", json!({ "channel": "U0123456789" })),
        (
            "slack_list_channel_members",
            json!({ "channel": "U0123456789", "limit": 0 }),
        ),
    ] {
        let err = server.execute(tool, args.clone()).await.unwrap_err();
        assert_eq!(
            err.code, "INVALID_INPUT",
            "tool={tool} args={args} expected INVALID_INPUT got {err:?}"
        );
    }

    let _ = fs::remove_dir_all(missing_creds.parent().unwrap());
}

#[tokio::test]
async fn blocks_null_indentation_and_emoji_whitespace_are_handled_consistently() {
    let (base, captured) = start_capture_mock().await;
    let creds_path = temp_creds_path();
    auth::save_credentials(&creds_path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(creds_path.clone(), base).unwrap());

    // Explicit null blocks should be treated as omitted consistently with other optional fields.
    server
        .execute(
            "slack_create_draft",
            json!({ "channel": "C0123456789", "text": "Hello", "blocks": null }),
        )
        .await
        .unwrap();

    // Leading indentation in message text must be preserved.
    let indented = "    line 1\n    line 2";
    server
        .execute(
            "slack_send_message",
            json!({ "channel": "C0123456789", "text": indented, "blocks": null }),
        )
        .await
        .unwrap();

    // Emoji with spaces inside colons should normalize cleanly.
    let react = server
        .execute(
            "slack_add_reaction",
            json!({ "channel": "C0123456789", "ts": "1795000010.000300", "emoji": ": rocket :" }),
        )
        .await
        .unwrap();
    assert_eq!(react["emoji"], "rocket");

    let reqs = captured.lock().unwrap();
    let post = reqs.iter().find(|(m, _)| m == "chat.postMessage").unwrap();
    assert_eq!(post.1.get("text").map(String::as_str), Some(indented));
    assert!(!post.1.contains_key("blocks"));
    let react_req = reqs.iter().find(|(m, _)| m == "reactions.add").unwrap();
    assert_eq!(react_req.1.get("name").map(String::as_str), Some("rocket"));

    let _ = fs::remove_dir_all(creds_path.parent().unwrap());
}

#[tokio::test]
async fn mcp_stdio_returns_invalid_params_for_unknown_tool_and_bad_cursor_and_sets_annotations() {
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
    let _ = reader.next_line().await.unwrap().unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();

    // 1. tools/list with invalid cursor must return JSON-RPC -32602.
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{\"cursor\":\"bogus\"}}\n",
        )
        .await
        .unwrap();
    let bad_cursor: Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(bad_cursor["error"]["code"], -32602, "got {bad_cursor}");

    // 2. tools/call with unknown tool must return JSON-RPC -32602 with UNKNOWN_TOOL data.
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"nonexistent_tool\",\"arguments\":{}}}\n",
        )
        .await
        .unwrap();
    let unknown_tool: Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(unknown_tool["error"]["code"], -32602, "got {unknown_tool}");
    assert_eq!(unknown_tool["error"]["data"]["code"], "UNKNOWN_TOOL");

    // 3. Verify ToolAnnotations accuracy.
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/list\",\"params\":{}}\n")
        .await
        .unwrap();
    let list_resp: Value =
        serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    let tools_by_name: HashMap<&str, &Value> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| Some((t["name"].as_str()?, t)))
        .collect();

    for (name, read_only, destructive, idempotent) in [
        ("slack_open_dm", false, false, true),
        ("slack_mark_read", false, false, true),
        ("slack_add_reaction", false, false, true),
        ("slack_remove_reaction", false, true, true),
        ("slack_update_message", false, true, true),
        ("slack_update_draft", false, true, false),
        ("slack_delete_message", false, true, true),
        ("slack_delete_draft", false, true, true),
        ("slack_send_message", false, false, false),
        ("slack_create_draft", false, false, false),
    ] {
        let ann = &tools_by_name[name]["annotations"];
        assert_eq!(
            (
                ann["readOnlyHint"].as_bool(),
                ann["destructiveHint"].as_bool(),
                ann["idempotentHint"].as_bool(),
            ),
            (Some(read_only), Some(destructive), Some(idempotent)),
            "wrong annotations for {name}: {ann}"
        );
    }

    drop(stdin);
    let _ = child.wait().await;
    let _ = fs::remove_dir_all(missing_creds.parent().unwrap());
}
