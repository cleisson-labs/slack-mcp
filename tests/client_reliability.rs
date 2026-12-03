use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use slack_mcp::{
    auth::{self, Credentials},
    config::Config,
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
    delay: Duration,
    stall_body: bool,
}

impl MockReply {
    fn ok(body: Value) -> Self {
        Self {
            status: 200,
            headers: vec![],
            body,
            delay: Duration::ZERO,
            stall_body: false,
        }
    }
}

#[derive(Clone)]
struct CapturedReq {
    method: String,
    auth: String,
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
                let mut lines = head.lines();
                let path = lines
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default();
                let method = path.trim_start_matches("/api/").to_string();
                let mut auth = String::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("authorization")
                    {
                        auth = v.trim().to_string();
                    }
                }
                let body_bytes = &raw[end..end + content_length.min(raw.len() - end)];
                let form: HashMap<String, String> = url::form_urlencoded::parse(body_bytes)
                    .into_owned()
                    .collect();
                let req = CapturedReq { method, auth, form };
                captured.lock().unwrap().push(req.clone());

                let reply = handler(&req);
                if !reply.delay.is_zero() {
                    tokio::time::sleep(reply.delay).await;
                }
                if reply.stall_body {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ok\":true";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    return;
                }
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
    let dir = std::env::temp_dir().join(format!("slack-mcp-client-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("credentials.env")
}

fn creds_a() -> Credentials {
    Credentials {
        xoxc: "xoxc-workspace-a-1234567890".into(),
        xoxd: "xoxd-workspace-a-1234567890".into(),
    }
}

fn creds_b() -> Credentials {
    Credentials {
        xoxc: "xoxc-workspace-b-9876543210".into(),
        xoxd: "xoxd-workspace-b-9876543210".into(),
    }
}

#[tokio::test]
async fn cache_invalidates_on_logout_workspace_switch_and_open_dm() {
    let dm_opened = Arc::new(AtomicUsize::new(0));
    let dm_opened_bg = dm_opened.clone();

    let (base, _) = start_mock(Box::new(move |req| {
        let is_b = req.auth.contains("workspace-b");
        match req.method.as_str() {
            "auth.test" => MockReply::ok(json!({
                "ok": true,
                "url": if is_b { "https://ws-b.slack.com/" } else { "https://ws-a.slack.com/" }
            })),
            "users.list" => MockReply::ok(json!({
                "ok": true,
                "members": if is_b {
                    vec![json!({"id":"UB00000001","name":"bob","profile":{"display_name":"Bob"}})]
                } else {
                    vec![json!({"id":"UA00000001","name":"alice","profile":{"display_name":"Alice"}})]
                },
                "response_metadata": { "next_cursor": "" }
            })),
            "users.conversations" => {
                let mut channels = if is_b {
                    vec![json!({"id":"CB00000001","name":"ws-b-chan"})]
                } else {
                    vec![json!({"id":"CA00000001","name":"ws-a-chan"})]
                };
                if is_b && dm_opened_bg.load(Ordering::SeqCst) > 0 {
                    channels.push(json!({"id":"DB00000099","is_im":true,"user":"UB00000001"}));
                }
                MockReply::ok(json!({
                    "ok": true,
                    "channels": channels,
                    "response_metadata": { "next_cursor": "" }
                }))
            }
            "conversations.open" => {
                dm_opened_bg.fetch_add(1, Ordering::SeqCst);
                MockReply::ok(json!({
                    "ok": true,
                    "channel": { "id": "DB00000099" }
                }))
            }
            "conversations.history" => MockReply::ok(json!({
                "ok": true,
                "has_more": false,
                "messages": [{ "ts": "1795000005.000100", "user": if is_b { "UB00000001" } else { "UA00000001" }, "text": "hello" }]
            })),
            other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
        }
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &creds_a()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // Populate WS-A caches.
    let a_users = server
        .execute("slack_search_users", json!({ "query": "alice" }))
        .await
        .unwrap();
    assert_eq!(a_users["count"], 1);
    let a_chans = server
        .execute("slack_find_channel", json!({ "query": "ws-a" }))
        .await
        .unwrap();
    assert_eq!(a_chans["count"], 1);
    let a_hist = server
        .execute("slack_get_history", json!({ "channel": "CA00000001" }))
        .await
        .unwrap();
    assert!(
        a_hist["messages"][0]["permalink"]
            .as_str()
            .unwrap()
            .starts_with("https://ws-a.slack.com/")
    );

    // After logout, cached tools must immediately fail with AUTH_REQUIRED.
    auth::clear_credentials(&path).unwrap();
    assert_eq!(
        server
            .execute("slack_search_users", json!({ "query": "alice" }))
            .await
            .unwrap_err()
            .code,
        "AUTH_REQUIRED"
    );
    assert_eq!(
        server
            .execute("slack_find_channel", json!({ "query": "ws-a" }))
            .await
            .unwrap_err()
            .code,
        "AUTH_REQUIRED"
    );

    // Switch credentials to Workspace B: caches and workspace_url must invalidate immediately.
    auth::save_credentials(&path, &creds_b()).unwrap();
    let b_users = server
        .execute("slack_search_users", json!({ "query": "bob" }))
        .await
        .unwrap();
    assert_eq!(b_users["count"], 1);
    assert_eq!(
        server
            .execute("slack_search_users", json!({ "query": "alice" }))
            .await
            .unwrap()["count"],
        0
    );
    let b_hist = server
        .execute("slack_get_history", json!({ "channel": "CB00000001" }))
        .await
        .unwrap();
    assert!(
        b_hist["messages"][0]["permalink"]
            .as_str()
            .unwrap()
            .starts_with("https://ws-b.slack.com/"),
        "stale workspace_url leaked: {}",
        b_hist["messages"][0]["permalink"]
    );

    // Prime WS-B channels cache, then open a new DM and ensure find_channel sees it immediately.
    assert_eq!(
        server
            .execute("slack_find_channel", json!({ "query": "bob" }))
            .await
            .unwrap()["count"],
        0
    );
    server
        .execute("slack_open_dm", json!({ "users": ["UB00000001"] }))
        .await
        .unwrap();
    let found_dm = server
        .execute("slack_find_channel", json!({ "query": "bob" }))
        .await
        .unwrap();
    assert_eq!(found_dm["count"], 1);
    assert_eq!(found_dm["channels"][0]["id"], "DB00000099");

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn concurrent_cold_cache_reads_coalesce_via_singleflight() {
    let users_calls = Arc::new(AtomicUsize::new(0));
    let users_calls_bg = users_calls.clone();

    let (base, _) = start_mock(Box::new(move |req| match req.method.as_str() {
        "users.list" => {
            users_calls_bg.fetch_add(1, Ordering::SeqCst);
            let mut reply = MockReply::ok(json!({
                "ok": true,
                "members": [{ "id": "U0123456789", "name": "alice", "profile": { "display_name": "Alice" } }],
                "response_metadata": { "next_cursor": "" }
            }));
            reply.delay = Duration::from_millis(80);
            reply
        }
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &creds_a()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    let (r1, r2, r3, r4, r5) = tokio::join!(
        server.execute("slack_search_users", json!({ "query": "alice" })),
        server.execute("slack_search_users", json!({ "query": "alice" })),
        server.execute("slack_search_users", json!({ "query": "alice" })),
        server.execute("slack_search_users", json!({ "query": "alice" })),
        server.execute("slack_search_users", json!({ "query": "alice" })),
    );
    for res in [r1, r2, r3, r4, r5] {
        assert_eq!(res.unwrap()["count"], 1);
    }
    assert_eq!(
        users_calls.load(Ordering::SeqCst),
        1,
        "expected singleflight to issue 1 users.list call"
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn resolve_channel_handles_empty_deactivated_existing_im_unicode_and_pagination() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "users.list" => MockReply::ok(json!({
            "ok": true,
            "members": [
                { "id": "U0000000001", "name": "no_display", "deleted": false, "profile": { "display_name": "" } },
                { "id": "U0000000002", "name": "alex_old", "deleted": true, "profile": { "display_name": "alex" } },
                { "id": "U0000000003", "name": "alex", "deleted": false, "profile": { "display_name": "alex" } },
                { "id": "U0000000004", "name": "sam1", "deleted": false, "profile": { "display_name": "Sam" } },
                { "id": "U0000000005", "name": "sam2", "deleted": false, "profile": { "display_name": "Sam" } },
                { "id": "U0000000006", "name": "jose", "deleted": false, "profile": { "display_name": "JOSÉ" } }
            ],
            "response_metadata": { "next_cursor": "" }
        })),
        "users.conversations" => MockReply::ok(json!({
            "ok": true,
            "channels": [
                { "id": "D0000000003", "is_im": true, "user": "U0000000003" },
                { "id": "D0000000006", "is_im": true, "user": "U0000000006" }
            ],
            "response_metadata": { "next_cursor": "" }
        })),
        "conversations.list" => {
            if req.form.get("cursor").map(String::as_str) == Some("p2") {
                MockReply::ok(json!({
                    "ok": true,
                    "channels": [{ "id": "C0ARCHIVE02", "name": "old-ops", "is_archived": true }],
                    "response_metadata": { "next_cursor": "" }
                }))
            } else {
                MockReply::ok(json!({
                    "ok": true,
                    "channels": [{ "id": "C0000000001", "name": "general" }],
                    "response_metadata": { "next_cursor": "p2" }
                }))
            }
        }
        "conversations.info" => MockReply::ok(json!({
            "ok": true,
            "channel": { "id": req.form.get("channel").cloned().unwrap_or_default(), "name": "resolved" }
        })),
        "conversations.open" => MockReply::ok(json!({
            "ok": true,
            "channel": { "id": "" }
        })),
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &creds_a()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // "@" / "#" must fail with INVALID_INPUT without calling Slack.
    for bad in ["@", "@   ", "#", "#   "] {
        let err = server
            .execute("slack_get_channel_info", json!({ "channel": bad }))
            .await
            .unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT", "channel={bad} got {err:?}");
    }
    assert!(captured.lock().unwrap().is_empty());

    // "@alex" prefers active U0000000003 and reuses existing IM D0000000003 without calling conversations.open.
    let alex = server
        .execute("slack_get_channel_info", json!({ "channel": "@alex" }))
        .await
        .unwrap();
    assert_eq!(alex["channel"]["id"], "D0000000003");
    assert!(
        !captured
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "conversations.open"),
        "should reuse existing IM without calling conversations.open"
    );

    // Ambiguous "@sam" must fail with INVALID_INPUT.
    let amb = server
        .execute("slack_get_channel_info", json!({ "channel": "@sam" }))
        .await
        .unwrap_err();
    assert_eq!(amb.code, "INVALID_INPUT");

    // Unicode case-insensitive "@josé" matches "JOSÉ".
    let jose = server
        .execute("slack_get_channel_info", json!({ "channel": "@josé" }))
        .await
        .unwrap();
    assert_eq!(jose["channel"]["id"], "D0000000006");

    // Unjoined archived channel on page 2 of conversations.list resolves cleanly.
    let archived = server
        .execute("slack_get_channel_info", json!({ "channel": "# old-ops" }))
        .await
        .unwrap();
    assert_eq!(archived["channel"]["id"], "C0ARCHIVE02");
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "conversations.list"
                && r.form.get("exclude_archived").map(String::as_str) == Some("false"))
    );

    // Empty channel.id from conversations.open returns INVALID_RESPONSE.
    let open_err = server
        .execute("slack_open_dm", json!({ "users": ["U0000000001"] }))
        .await
        .unwrap_err();
    assert_eq!(open_err.code, "INVALID_RESPONSE");

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn rate_limit_respects_retry_after_skips_write_retries_and_maps_errors() {
    let retry_zero_calls = Arc::new(AtomicUsize::new(0));
    let retry_zero_bg = retry_zero_calls.clone();

    let (base, captured) = start_mock(Box::new(move |req| match req.method.as_str() {
        "users.info" => match req.form.get("user").map(String::as_str) {
            Some("U_RETRY60") => MockReply {
                status: 429,
                headers: vec![("Retry-After".into(), "60".into())],
                body: json!({ "ok": false, "error": "ratelimited" }),
                delay: Duration::ZERO,
                stall_body: false,
            },
            Some("U_JSON30") => MockReply {
                status: 200,
                headers: vec![("Retry-After".into(), "30".into())],
                body: json!({ "ok": false, "error": "ratelimited" }),
                delay: Duration::ZERO,
                stall_body: false,
            },
            Some("U_RETRY0") => {
                if retry_zero_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                    MockReply {
                        status: 429,
                        headers: vec![("Retry-After".into(), "0".into())],
                        body: json!({ "ok": false, "error": "ratelimited" }),
                        delay: Duration::ZERO,
                        stall_body: false,
                    }
                } else {
                    MockReply::ok(json!({ "ok": true, "user": { "id": "U_RETRY0", "name": "ok" } }))
                }
            }
            _ => MockReply::ok(json!({ "ok": false, "error": "invalid_cursor" })),
        },
        "conversations.replies" => {
            MockReply::ok(json!({ "ok": false, "error": "thread_not_found" }))
        }
        "chat.postMessage" => MockReply {
            status: 429,
            headers: vec![("Retry-After".into(), "0".into())],
            body: json!({ "ok": false, "error": "ratelimited" }),
            delay: Duration::ZERO,
            stall_body: false,
        },
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &creds_a()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // 429 with Retry-After: 60 fails fast (1 attempt, < 1s) and reports 60s.
    let started = Instant::now();
    let err60 = server
        .execute("slack_get_user", json!({ "userId": "U_RETRY60" }))
        .await
        .unwrap_err();
    assert_eq!(err60.code, "RATE_LIMITED");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "slept prematurely: {:?}",
        started.elapsed()
    );
    assert!(
        err60.message.contains("60"),
        "missing retry-after in: {}",
        err60.message
    );

    // JSON error="ratelimited" with Retry-After: 30 header fails fast (1 attempt).
    let started = Instant::now();
    let err30 = server
        .execute("slack_get_user", json!({ "userId": "U_JSON30" }))
        .await
        .unwrap_err();
    assert_eq!(err30.code, "RATE_LIMITED");
    assert!(started.elapsed() < Duration::from_secs(1));

    // 429 with Retry-After: 0 retries immediately without forcing a 1s sleep.
    let started = Instant::now();
    let ok0 = server
        .execute("slack_get_user", json!({ "userId": "U_RETRY0" }))
        .await
        .unwrap();
    assert_eq!(ok0["user"]["id"], "U_RETRY0");
    assert!(started.elapsed() < Duration::from_millis(500));

    // Non-idempotent write (chat.postMessage) must NEVER auto-retry on 429.
    let write_err = server
        .execute(
            "slack_send_message",
            json!({ "channel": "C0123456789", "text": "hello" }),
        )
        .await
        .unwrap_err();
    assert_eq!(write_err.code, "RATE_LIMITED");
    let post_attempts = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "chat.postMessage")
        .count();
    assert_eq!(
        post_attempts, 1,
        "chat.postMessage must not be auto-retried"
    );

    // thread_not_found -> NOT_FOUND; invalid_cursor -> INVALID_INPUT.
    assert_eq!(
        server
            .execute(
                "slack_get_thread",
                json!({ "channel": "C0123456789", "threadTs": "1795000000.000100" })
            )
            .await
            .unwrap_err()
            .code,
        "NOT_FOUND"
    );
    assert_eq!(
        server
            .execute("slack_get_user", json!({ "userId": "U_OTHER" }))
            .await
            .unwrap_err()
            .code,
        "INVALID_INPUT"
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn enrichment_timeouts_body_timeouts_and_negative_cache_behave_safely() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "chat.postMessage" => MockReply::ok(json!({
            "ok": true,
            "channel": "C0123456789",
            "ts": "1795000010.000300"
        })),
        "auth.test" => {
            let mut reply = MockReply::ok(json!({ "ok": true, "url": "https://acme.slack.com/" }));
            reply.delay = Duration::from_secs(4);
            reply
        }
        "users.list" => MockReply::ok(json!({ "ok": false, "error": "missing_scope" })),
        "conversations.history" => {
            if req.form.get("channel").map(String::as_str) == Some("C_STALL_BODY") {
                MockReply {
                    status: 200,
                    headers: vec![],
                    body: json!({}),
                    delay: Duration::ZERO,
                    stall_body: true,
                }
            } else {
                MockReply::ok(json!({
                    "ok": true,
                    "has_more": false,
                    "messages": [{ "ts": "1795000001.000100", "text": "hi" }]
                }))
            }
        }
        other => MockReply::ok(json!({ "ok": false, "error": format!("unexpected_{other}") })),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &creds_a()).unwrap();
    let mut cfg = Config::for_test(path.clone(), base.clone()).unwrap();
    cfg.request_timeout = Duration::from_secs(2);
    let server = SlackServer::new(cfg);

    // 1. Slow auth.test after chat.postMessage must not abort send_message with TIMEOUT.
    let sent = server
        .execute(
            "slack_send_message",
            json!({ "channel": "C0123456789", "text": "posted!" }),
        )
        .await
        .expect("send_message must succeed even if post-commit workspace_url stalls");
    assert_eq!(sent["ts"], "1795000010.000300");

    // 2. Failing users.list is negative-cached for best-effort lookups across consecutive reads.
    server
        .execute("slack_get_history", json!({ "channel": "C0123456789" }))
        .await
        .unwrap();
    server
        .execute("slack_get_history", json!({ "channel": "C0123456789" }))
        .await
        .unwrap();
    let users_list_calls = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "users.list")
        .count();
    assert_eq!(
        users_list_calls, 1,
        "expected negative cache cooldown on users.list"
    );

    // 3. Stalled response body in SlackClient maps to TIMEOUT (not NETWORK_ERROR).
    let mut short_cfg = Config::for_test(path.clone(), base).unwrap();
    short_cfg.request_timeout = Duration::from_millis(250);
    let client = slack_mcp::client::SlackClient::new(short_cfg).unwrap();
    let err = client
        .call_form(
            "conversations.history",
            &[("channel", "C_STALL_BODY".into())],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "TIMEOUT");

    let _ = fs::remove_dir_all(path.parent().unwrap());
}
