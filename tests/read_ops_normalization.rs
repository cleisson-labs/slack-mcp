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
    normalize::{self, format_permalink, parse_slack_link},
    server::SlackServer,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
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
struct CapturedReq {
    method: String,
    form: HashMap<String, String>,
}

type Handler = Box<dyn Fn(&CapturedReq) -> MockReply + Send + Sync>;

async fn start_mock(handler: Handler) -> (String, Arc<Mutex<Vec<CapturedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<CapturedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = captured.clone();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let captured = captured_bg.clone();
            let handler = handler.clone();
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
                let req = CapturedReq { method, form };
                captured.lock().unwrap().push(req.clone());

                let reply = handler(&req);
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
    let dir = std::env::temp_dir().join(format!("slack-mcp-read-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("credentials.env")
}

fn test_creds() -> Credentials {
    Credentials {
        xoxc: "xoxc-test-token-1234567890".into(),
        xoxd: "xoxd-test-cookie-1234567890".into(),
    }
}

#[tokio::test]
async fn get_message_and_open_link_exact_match_thread_replies_and_pagination() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "auth.test" => MockReply::ok(json!({ "ok": true, "url": "https://acme.slack.com/" })),
        "users.list" => MockReply::ok(json!({
            "ok": true,
            "members": [{ "id": "U0123456789", "name": "alice", "profile": { "display_name": "Alice" } }],
            "response_metadata": { "next_cursor": "" }
        })),
        "conversations.history" => match req.form.get("oldest").map(String::as_str) {
            Some("1795000005.000100") => MockReply::ok(json!({
                "ok": true,
                "messages": [{ "ts": "1795000004.999999", "user": "U0123456789", "text": "Wrong message" }]
            })),
            Some("1795000020.000200") => MockReply::ok(json!({ "ok": true, "messages": [] })),
            Some("1795000030.000300") => MockReply::ok(json!({
                "ok": true,
                "messages": [{ "ts": "1795000030.000300", "user": "U0123456789", "text": "Root fallback" }]
            })),
            Some("1795000099.000999") => MockReply::ok(json!({ "ok": false, "error": "invalid_auth" })),
            _ => MockReply::ok(json!({ "ok": true, "messages": [] })),
        },
        "conversations.replies" => match req.form.get("ts").map(String::as_str) {
            Some("1795000020.000200") => MockReply::ok(json!({
                "ok": true,
                "messages": [{ "ts": "1795000020.000200", "thread_ts": "1795000000.000100", "user": "U0123456789", "text": "Non-broadcast reply" }]
            })),
            Some("1795000011.000000") => MockReply::ok(json!({ "ok": false, "error": "thread_not_found" })),
            Some("1795000030.000300") => MockReply::ok(json!({
                "ok": true,
                "has_more": true,
                "response_metadata": { "next_cursor": "next50" },
                "messages": [
                    { "ts": "1795000030.000300", "user": "U0123456789", "text": "Root fallback" },
                    { "ts": "1795000031.000301", "thread_ts": "1795000030.000300", "user": "U0123456789", "text": "Reply 1" }
                ]
            })),
            _ => MockReply::ok(json!({ "ok": false, "error": "thread_not_found" })),
        },
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // 1. Expired session fails fast on primary fetch before enrichment (no users.list/auth.test first).
    let auth_err = server
        .execute(
            "slack_get_message",
            json!({ "channel": "C0123456789", "ts": "1795000099.000999" }),
        )
        .await
        .unwrap_err();
    assert_eq!(auth_err.code, "AUTH_REQUIRED");
    assert_eq!(
        captured
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        vec!["conversations.history"]
    );

    // 2. Non-matching ts in conversations.history must return NOT_FOUND (never list.first()).
    let miss = server
        .execute(
            "slack_get_message",
            json!({ "channel": "C0123456789", "ts": "1795000005.000100" }),
        )
        .await
        .unwrap_err();
    assert_eq!(miss.code, "NOT_FOUND");

    // 3. Non-broadcast thread reply resolves via conversations.replies fallback.
    let reply = server
        .execute(
            "slack_get_message",
            json!({ "channel": "C0123456789", "ts": "1795000020.000200" }),
        )
        .await
        .unwrap();
    assert_eq!(reply["message"]["ts"], "1795000020.000200");
    assert_eq!(reply["message"]["threadTs"], "1795000000.000100");
    assert_eq!(reply["message"]["text"], "Non-broadcast reply");

    // 4. open_link with stale ?thread_ts=... (thread_not_found) falls through to conversations.history,
    //    and includeThread=true surfaces threadHasMore/threadNextCursor.
    let opened = server
        .execute(
            "slack_open_link",
            json!({
                "url": "https://acme.slack.com/archives/C0123456789/p1795000030000300?thread_ts=1795000011.000000",
                "includeThread": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(opened["message"]["text"], "Root fallback");
    assert_eq!(opened["threadHasMore"], true);
    assert_eq!(opened["threadNextCursor"], "next50");

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn search_messages_formats_ids_names_and_dm_channels_properly() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "auth.test" => MockReply::ok(json!({ "ok": true, "url": "https://acme.slack.com/" })),
        "users.list" => MockReply::ok(json!({
            "ok": true,
            "members": [],
            "response_metadata": { "next_cursor": "" }
        })),
        "users.conversations" => MockReply::ok(json!({
            "ok": true,
            "channels": [{ "id": "D0123456789", "is_im": true, "user": "U0987654321" }],
            "response_metadata": { "next_cursor": "" }
        })),
        "search.messages" => MockReply::ok(json!({
            "ok": true,
            "messages": { "total": 0, "matches": [] }
        })),
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    server
        .execute(
            "slack_search_messages",
            json!({ "query": "deploy", "channel": "C0123456789", "from": "U0123456789" }),
        )
        .await
        .unwrap();
    server
        .execute(
            "slack_search_messages",
            json!({ "query": "deploy", "channel": "#engineering", "from": "@alice" }),
        )
        .await
        .unwrap();
    server
        .execute(
            "slack_search_messages",
            json!({ "query": "deploy", "channel": "D0123456789", "from": "<@U0123456789>" }),
        )
        .await
        .unwrap();
    server
        .execute(
            "slack_search_messages",
            json!({ "query": "deploy", "channel": "U0123456789" }),
        )
        .await
        .unwrap();

    let queries: Vec<String> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "search.messages")
        .filter_map(|r| r.form.get("query").cloned())
        .collect();

    assert_eq!(
        queries,
        vec![
            "deploy in:<#C0123456789> from:<@U0123456789>",
            "deploy in:#engineering from:@alice",
            "deploy in:<@U0987654321> from:<@U0123456789>",
            "deploy in:<@U0123456789>",
        ]
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn get_unread_supports_dm_count_skips_unused_enrichment_propagates_auth_and_stops_on_rate_limit()
 {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "auth.test" => MockReply::ok(json!({ "ok": true, "url": "https://acme.slack.com/" })),
        "users.list" => MockReply::ok(json!({
            "ok": true,
            "members": [{ "id": "U0123456789", "name": "alice", "profile": { "display_name": "Alice" } }],
            "response_metadata": { "next_cursor": "" }
        })),
        "client.counts" => MockReply::ok(json!({
            "ok": true,
            "ims": [
                { "id": "D0123456789", "last_read": "1795000000.000000", "latest": "1795000005.000000", "dm_count": 3 }
            ],
            "mpims": [],
            "channels": [
                { "id": "C_RATE_LIMIT", "has_unreads": true, "mention_count": 0, "last_read": "1795000000.000000", "latest": "1795000006.000000" },
                { "id": "C_NEVER_HIT", "has_unreads": true, "mention_count": 0, "last_read": "1795000000.000000", "latest": "1795000007.000000" }
            ],
            "threads": { "has_unreads": false, "mention_count": 0 }
        })),
        "conversations.history" => match req.form.get("channel").map(String::as_str) {
            Some("D0123456789") => MockReply::ok(json!({
                "ok": true,
                "has_more": true,
                "response_metadata": { "next_cursor": "cur2" },
                "messages": [{ "ts": "1795000005.000000", "user": "U0123456789", "text": "Ping" }]
            })),
            Some("C_RATE_LIMIT") => MockReply {
                status: 429,
                headers: vec![("Retry-After".into(), "60".into())],
                body: json!({ "ok": false, "error": "ratelimited" }),
            },
            _ => MockReply::ok(json!({ "ok": true, "messages": [] })),
        },
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // 1. includeMessages=false includes dm_count DM and skips users.list / auth.test.
    let counts = server.execute("slack_get_unread", json!({})).await.unwrap();
    assert_eq!(counts["unreadCount"], 3);
    assert_eq!(counts["conversations"][0]["channelId"], "D0123456789");
    assert_eq!(counts["conversations"][0]["hasUnreads"], true);
    assert_eq!(counts["conversations"][0]["mentionCount"], 3);
    assert_eq!(
        captured
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        vec!["client.counts"]
    );

    // 2. includeMessages=true preserves hasMore/nextCursor and stops loop on RATE_LIMITED.
    let with_msgs = server
        .execute("slack_get_unread", json!({ "includeMessages": true }))
        .await
        .unwrap();
    assert_eq!(with_msgs["conversations"][0]["hasMore"], true);
    assert_eq!(with_msgs["conversations"][0]["nextCursor"], "cur2");
    assert_eq!(with_msgs["partial"], true);
    assert!(
        !captured
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "conversations.history"
                && r.form.get("channel").map(String::as_str) == Some("C_NEVER_HIT")),
        "should stop fetching remaining conversations after RATE_LIMITED"
    );

    // 3. AUTH_REQUIRED during conversations.history must propagate instead of being swallowed.
    let (auth_base, _) = start_mock(Box::new(|req| match req.method.as_str() {
        "client.counts" => MockReply::ok(json!({
            "ok": true,
            "ims": [{ "id": "D0123456789", "dm_count": 1, "last_read": "1795000000.000000" }],
            "mpims": [],
            "channels": [],
            "threads": { "has_unreads": false, "mention_count": 0 }
        })),
        "conversations.history" => MockReply::ok(json!({ "ok": false, "error": "invalid_auth" })),
        _ => MockReply::ok(json!({ "ok": false, "error": "invalid_auth" })),
    }))
    .await;
    let auth_server = SlackServer::new(Config::for_test(path.clone(), auth_base).unwrap());
    let err = auth_server
        .execute("slack_get_unread", json!({ "includeMessages": true }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "AUTH_REQUIRED");

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn find_channel_and_search_users_handle_prefixes_and_unicode() {
    let (base, _) = start_mock(Box::new(|req| match req.method.as_str() {
        "users.list" => MockReply::ok(json!({
            "ok": true,
            "members": [
                { "id": "U0123456789", "name": "alice", "profile": { "display_name": "Alice" } },
                { "id": "U0987654321", "name": "jose", "real_name": "José Álvarez", "profile": { "display_name": "JOSÉ", "real_name": "José Álvarez" } }
            ],
            "response_metadata": { "next_cursor": "" }
        })),
        "users.conversations" => MockReply::ok(json!({
            "ok": true,
            "channels": [
                { "id": "C0123456789", "name": "engineering", "topic": { "value": "SÃO PAULO" } },
                { "id": "D0123456789", "is_im": true, "user": "U0123456789" }
            ],
            "response_metadata": { "next_cursor": "" }
        })),
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    assert_eq!(
        server
            .execute("slack_find_channel", json!({ "query": "@Alice" }))
            .await
            .unwrap()["channels"][0]["id"],
        "D0123456789"
    );
    assert_eq!(
        server
            .execute("slack_find_channel", json!({ "query": "#engineering" }))
            .await
            .unwrap()["channels"][0]["id"],
        "C0123456789"
    );
    assert_eq!(
        server
            .execute("slack_find_channel", json!({ "query": "são" }))
            .await
            .unwrap()["channels"][0]["id"],
        "C0123456789"
    );
    assert_eq!(
        server
            .execute("slack_search_users", json!({ "query": "álvarez" }))
            .await
            .unwrap()["users"][0]["id"],
        "U0987654321"
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn normalize_message_user_and_permalinks_handle_attachments_blocks_threads_and_empty_strings() {
    let users = HashMap::new();

    // Bot message with empty user, bot_profile.name, empty text, and attachments.
    let bot_msg = json!({
        "ts": "1795000001.000100",
        "user": "",
        "bot_id": "B0123456789",
        "bot_profile": { "name": "DeployBot" },
        "permalink": "",
        "text": "",
        "attachments": [{ "title": "Build #42 failed", "text": "exit status 1" }]
    });
    let norm_bot = normalize::normalize_message(
        &bot_msg,
        Some("C0123456789"),
        &users,
        Some("https://acme.slack.com/"),
        None,
    );
    assert_eq!(norm_bot["userId"], "B0123456789");
    assert_eq!(norm_bot["userName"], "DeployBot");
    assert!(
        norm_bot["text"]
            .as_str()
            .unwrap()
            .contains("Build #42 failed")
    );
    assert!(norm_bot["text"].as_str().unwrap().contains("exit status 1"));
    assert_eq!(
        norm_bot["permalink"],
        "https://acme.slack.com/archives/C0123456789/p1795000001000100"
    );

    // Block Kit-only message with empty text.
    let block_msg = json!({
        "ts": "1795000002.000200",
        "text": "",
        "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": "Deploy complete" } }]
    });
    let norm_block =
        normalize::normalize_message(&block_msg, Some("C0123456789"), &users, None, None);
    assert_eq!(norm_block["text"], "Deploy complete");

    // search.messages thread reply omitting top-level thread_ts (only in permalink).
    let search_hit = json!({
        "ts": "1795000020.000200",
        "user": "U0123456789",
        "text": "Fixed",
        "channel": { "id": "C0123456789", "name": "ops" },
        "permalink": "https://acme.slack.com/archives/C0123456789/p1795000020000200?thread_ts=1795000000.000100&cid=C0123456789"
    });
    let norm_hit = normalize::normalize_message(&search_hit, None, &users, None, None);
    assert_eq!(norm_hit["threadTs"], "1795000000.000100");

    // Synthesized permalink for thread reply includes ?thread_ts=...&cid=...
    let reply_msg = json!({
        "ts": "1794925250.791819",
        "thread_ts": "1794925200.111111",
        "text": "Reply"
    });
    let norm_reply = normalize::normalize_message(
        &reply_msg,
        Some("C0123456789"),
        &users,
        Some("https://acme.slack.com/"),
        None,
    );
    assert_eq!(
        norm_reply["permalink"],
        "https://acme.slack.com/archives/C0123456789/p1794925250791819?thread_ts=1794925200.111111&cid=C0123456789"
    );

    // format_permalink zero-pads fractional part to 6 digits and rejects multi-dot / empty inputs.
    let padded = format_permalink(
        Some("https://acme.slack.com/"),
        "C0123456789",
        "1795000005.0",
    )
    .unwrap();
    assert_eq!(
        padded,
        "https://acme.slack.com/archives/C0123456789/p1795000005000000"
    );
    assert_eq!(parse_slack_link(&padded).unwrap().ts, "1795000005.000000");
    assert_eq!(
        format_permalink(Some("https://acme.slack.com/"), "C0123456789", "1795.1.2"),
        None
    );
    assert_eq!(
        format_permalink(Some(""), "C0123456789", "1795000005.000000"),
        None
    );

    // normalize_user falls back past empty profile.real_name to user.real_name.
    let user = json!({
        "id": "U0123456789",
        "name": "alice",
        "real_name": "Alice Doe",
        "profile": { "real_name": "" }
    });
    let norm_user = normalize::normalize_user(&user);
    assert_eq!(norm_user["realName"], "Alice Doe");
}
