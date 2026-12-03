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
    drafts, normalize,
    server::SlackServer,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use uuid::Uuid;

#[derive(Clone)]
struct CapturedReq {
    method: String,
    form: HashMap<String, String>,
}

type Handler = Box<dyn Fn(&CapturedReq) -> Value + Send + Sync>;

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

                let json_bytes = serde_json::to_vec(&handler(&req)).unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    json_bytes.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(&json_bytes).await;
            });
        }
    });

    (format!("http://{addr}"), captured)
}

fn temp_creds_path() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slack-mcp-write-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir.join("credentials.env")
}

fn test_creds() -> Credentials {
    Credentials {
        xoxc: "xoxc-test-token-1234567890".into(),
        xoxd: "xoxd-test-cookie-1234567890".into(),
    }
}

#[test]
fn rich_text_blocks_preserves_untagged_code_lines_crlf_and_four_backtick_fences() {
    // 1. Multi-line code block without a language tag must not drop line 1.
    let untagged = drafts::text_to_rich_text_blocks("```let x = 1;\nlet y = 2;```");
    assert_eq!(
        untagged[0]["elements"][0]["elements"][0]["text"],
        "let x = 1;\nlet y = 2;"
    );

    let json_block = drafts::text_to_rich_text_blocks("```{\n  \"ok\": true\n}```");
    assert_eq!(
        json_block[0]["elements"][0]["elements"][0]["text"],
        "{\n  \"ok\": true\n}"
    );

    let inline_fence = drafts::text_to_rich_text_blocks("Run ```echo 1\necho 2```");
    assert_eq!(
        inline_fence[0]["elements"][1]["type"],
        "rich_text_preformatted"
    );
    assert_eq!(
        inline_fence[0]["elements"][1]["elements"][0]["text"],
        "echo 1\necho 2"
    );

    // 2. CRLF input must not emit stray '\r' characters or '\r'-only sections.
    let crlf = drafts::text_to_rich_text_blocks("\r\n```rust\r\nfn main() {}\r\n```\r\n");
    let elems = crlf[0]["elements"].as_array().unwrap();
    assert_eq!(elems.len(), 1, "unexpected extra elements: {elems:?}");
    assert_eq!(elems[0]["type"], "rich_text_preformatted");
    assert_eq!(elems[0]["elements"][0]["text"], "fn main() {}");

    // 3. 4-backtick fence wrapping triple backticks stays intact.
    let nested = drafts::text_to_rich_text_blocks("````markdown\n```rust\nfn main() {}\n```\n````");
    let nested_elems = nested[0]["elements"].as_array().unwrap();
    assert_eq!(
        nested_elems.len(),
        1,
        "mangled 4-backtick fence: {nested_elems:?}"
    );
    assert_eq!(nested_elems[0]["type"], "rich_text_preformatted");
    assert_eq!(
        nested_elems[0]["elements"][0]["text"],
        "```rust\nfn main() {}\n```"
    );
}

#[test]
fn build_destinations_extract_blocks_text_and_normalize_draft_edge_cases() {
    // Empty/whitespace thread_ts must be omitted from destinations.
    assert_eq!(
        drafts::build_destinations("C0123456789", Some(""), true),
        json!([{ "channel_id": "C0123456789" }])
    );

    // extract_blocks_text covers empty-text link, usergroup, date, color, header, section.fields, context.
    let blocks = json!([
        { "type": "header", "text": { "type": "plain_text", "text": "Release Summary" } },
        { "type": "section", "fields": [{ "type": "mrkdwn", "text": "*Env:* prod" }] },
        {
            "type": "rich_text",
            "elements": [{
                "type": "rich_text_section",
                "elements": [
                    { "type": "link", "url": "https://example.com", "text": "" },
                    { "type": "text", "text": " " },
                    { "type": "usergroup", "usergroup_id": "S01234567" },
                    { "type": "text", "text": " " },
                    { "type": "date", "timestamp": 1795000000, "format": "{date_long}", "fallback": "Nov 18" },
                    { "type": "text", "text": " " },
                    { "type": "color", "value": "#22c55e" }
                ]
            }]
        },
        { "type": "context", "elements": [{ "type": "mrkdwn", "text": "footer note" }] }
    ]);
    let extracted = drafts::extract_blocks_text(&blocks);
    for needle in [
        "Release Summary",
        "*Env:* prod",
        "https://example.com",
        "<!subteam^S01234567>",
        "Nov 18",
        "#22c55e",
        "footer note",
    ] {
        assert!(
            extracted.contains(needle),
            "missing '{needle}' in extracted: {extracted:?}"
        );
    }

    // normalize_draft must omit empty optional strings.
    let norm = normalize::normalize_draft(&json!({
        "id": "Dr01",
        "client_msg_id": "",
        "destinations": [{ "channel_id": "", "thread_ts": "" }],
        "blocks": [],
        "last_updated_ts": ""
    }));
    assert!(norm.get("clientMsgId").is_none());
    assert!(norm.get("channelId").is_none());
    assert!(norm.get("threadTs").is_none());
    assert!(norm.get("lastUpdatedTs").is_none());
}

#[tokio::test]
async fn update_draft_preserves_schedule_updates_thread_without_channel_and_rejects_empty_destinations()
 {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "drafts.list" => json!({
            "ok": true,
            "has_more": false,
            "drafts": [
                {
                    "id": "Dr_SCHED",
                    "destinations": [{ "channel_id": "C0123456789" }],
                    "blocks": [],
                    "file_ids": ["F001"],
                    "last_updated_ts": "1795000000.000100",
                    "date_scheduled": 1795100000,
                    "is_from_composer": true,
                    "is_sent": false,
                    "is_deleted": false
                },
                {
                    "id": "Dr_THREAD",
                    "destinations": [{ "channel_id": "C0123456789", "thread_ts": "1794999999.000001" }],
                    "blocks": [],
                    "file_ids": [],
                    "last_updated_ts": "1795000000.000200",
                    "is_sent": false,
                    "is_deleted": false
                },
                {
                    "id": "Dr_EMPTY_DEST",
                    "destinations": [],
                    "blocks": [],
                    "file_ids": [],
                    "last_updated_ts": "1795000000.000300",
                    "is_sent": false,
                    "is_deleted": false
                }
            ]
        }),
        "drafts.update" => json!({
            "ok": true,
            "draft": {
                "id": req.form.get("draft_id").cloned().unwrap_or_default(),
                "destinations": serde_json::from_str::<Value>(req.form.get("destinations").map(String::as_str).unwrap_or("[]")).unwrap(),
                "blocks": serde_json::from_str::<Value>(req.form.get("blocks").map(String::as_str).unwrap_or("[]")).unwrap(),
                "last_updated_ts": "1795000001.000100"
            }
        }),
        other => json!({ "ok": false, "error": format!("unexpected_{other}") }),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // 1. Updating Dr_SCHED with threadTs & broadcast (omitting channel) preserves date_scheduled,
    //    is_from_composer, file_ids, existing channel_id, and applies threadTs + broadcast.
    server
        .execute(
            "slack_update_draft",
            json!({
                "draftId": "Dr_SCHED",
                "text": "Updated scheduled reply",
                "threadTs": "1794888888.000001",
                "broadcast": true
            }),
        )
        .await
        .unwrap();

    // 2. Updating Dr_THREAD with only broadcast=true preserves channel_id and thread_ts.
    server
        .execute(
            "slack_update_draft",
            json!({
                "draftId": "Dr_THREAD",
                "text": "Broadcast this reply",
                "broadcast": true
            }),
        )
        .await
        .unwrap();

    // 3. Updating Dr_EMPTY_DEST without channel must fail with INVALID_INPUT.
    let err = server
        .execute(
            "slack_update_draft",
            json!({ "draftId": "Dr_EMPTY_DEST", "text": "No target" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "INVALID_INPUT");

    let updates: Vec<HashMap<String, String>> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "drafts.update")
        .map(|r| r.form.clone())
        .collect();
    assert_eq!(updates.len(), 2);

    assert_eq!(
        updates[0].get("date_scheduled").map(String::as_str),
        Some("1795100000")
    );
    assert_eq!(
        updates[0].get("is_from_composer").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        serde_json::from_str::<Value>(updates[0].get("destinations").unwrap()).unwrap(),
        json!([{
            "channel_id": "C0123456789",
            "thread_ts": "1794888888.000001",
            "broadcast": true
        }])
    );

    assert_eq!(
        serde_json::from_str::<Value>(updates[1].get("destinations").unwrap()).unwrap(),
        json!([{
            "channel_id": "C0123456789",
            "thread_ts": "1794999999.000001",
            "broadcast": true
        }])
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn drafts_list_and_lookup_paginate_and_skip_deleted_or_sent_drafts() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "drafts.list" => {
            if req.form.get("cursor").map(String::as_str) == Some("p2") {
                json!({
                    "ok": true,
                    "has_more": false,
                    "drafts": [{
                        "id": "Dr_PAGE2",
                        "destinations": [{ "channel_id": "C0123456789" }],
                        "blocks": [{ "type": "rich_text", "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "Page 2 draft" }] }] }],
                        "file_ids": ["F123"],
                        "last_updated_ts": "1795000002.000100",
                        "is_sent": false,
                        "is_deleted": false
                    }]
                })
            } else {
                json!({
                    "ok": true,
                    "has_more": true,
                    "response_metadata": { "next_cursor": "p2" },
                    "drafts": [
                        {
                            "id": "Dr_DEL",
                            "destinations": [{ "channel_id": "C0123456789" }],
                            "blocks": [],
                            "last_updated_ts": "1795000000.000100",
                            "is_sent": false,
                            "is_deleted": true
                        },
                        {
                            "id": "Dr_SENT",
                            "destinations": [{ "channel_id": "C0123456789" }],
                            "blocks": [],
                            "last_updated_ts": "1795000000.000200",
                            "is_sent": true,
                            "is_deleted": false
                        }
                    ]
                })
            }
        }
        "drafts.update" => json!({
            "ok": true,
            "draft": {
                "id": "Dr_PAGE2",
                "destinations": [{ "channel_id": "C0123456789" }],
                "blocks": [],
                "last_updated_ts": "1795000003.000100"
            }
        }),
        "drafts.delete" => json!({ "ok": true }),
        other => json!({ "ok": false, "error": format!("unexpected_{other}") }),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    // 1. list_drafts paginates past sent/deleted page 1 to return active draft on page 2.
    let listed = server
        .execute("slack_list_drafts", json!({ "limit": 1 }))
        .await
        .unwrap();
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["drafts"][0]["draftId"], "Dr_PAGE2");
    assert_eq!(listed["hasMore"], false);

    // 2. Deleted draft must not be matched by delete_draft.
    let del_err = server
        .execute("slack_delete_draft", json!({ "draftId": "Dr_DEL" }))
        .await
        .unwrap_err();
    assert_eq!(del_err.code, "NOT_FOUND");

    // 3. update_draft finds Dr_PAGE2 on page 2 and preserves file_ids=["F123"].
    server
        .execute(
            "slack_update_draft",
            json!({ "draftId": "Dr_PAGE2", "text": "Edited page 2" }),
        )
        .await
        .unwrap();
    let update_req = captured
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.method == "drafts.update")
        .unwrap()
        .clone();
    assert_eq!(
        update_req.form.get("file_ids").map(String::as_str),
        Some("[\"F123\"]")
    );

    // 4. delete_draft finds Dr_PAGE2 on page 2 and deletes it.
    let deleted = server
        .execute("slack_delete_draft", json!({ "draftId": "Dr_PAGE2" }))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);

    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn send_message_permalink_uses_response_channel_and_includes_thread_ts() {
    let (base, _) = start_mock(Box::new(|req| match req.method.as_str() {
        "auth.test" => json!({ "ok": true, "url": "https://acme.slack.com/" }),
        "chat.postMessage" => json!({
            "ok": true,
            "channel": "C9999999999",
            "ts": "1795000010.000300"
        }),
        other => json!({ "ok": false, "error": format!("unexpected_{other}") }),
    }))
    .await;

    let path = temp_creds_path();
    auth::save_credentials(&path, &test_creds()).unwrap();
    let server = SlackServer::new(Config::for_test(path.clone(), base).unwrap());

    let sent = server
        .execute(
            "slack_send_message",
            json!({
                "channel": "D0123456789",
                "text": "Thread reply",
                "threadTs": "1794999999.000001"
            }),
        )
        .await
        .unwrap();
    assert_eq!(sent["channelId"], "C9999999999");
    assert_eq!(
        sent["permalink"],
        "https://acme.slack.com/archives/C9999999999/p1795000010000300?thread_ts=1794999999.000001&cid=C9999999999"
    );

    let _ = fs::remove_dir_all(path.parent().unwrap());
}
