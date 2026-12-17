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

fn temp_server(base: String) -> (SlackServer, PathBuf) {
    let dir = std::env::temp_dir().join(format!("slack-mcp-v03-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("credentials.env");
    auth::save_credentials(
        &path,
        &Credentials {
            xoxc: "xoxc-test-token-1234567890".into(),
            xoxd: "xoxd-test-cookie-1234567890".into(),
        },
    )
    .unwrap();
    (SlackServer::new(Config::for_test(path, base).unwrap()), dir)
}

#[tokio::test]
async fn update_and_delete_draft_sanitize_destinations_and_advance_timestamp() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "drafts.list" => json!({
            "ok": true,
            "has_more": false,
            "drafts": [
                {
                    "id": "Dr_BOTH",
                    "destinations": [{
                        "channel_id": "D0123456789",
                        "user_ids": ["U0123456789"],
                        "thread_ts": "1794999999.000001",
                        "broadcast": false,
                        "message_ts": "1794999999.000002"
                    }],
                    "blocks": [{ "type": "rich_text", "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "secret body" }] }] }],
                    "file_ids": [],
                    "last_updated_ts": "1795000000.138027",
                    "is_sent": false,
                    "is_deleted": false
                },
                {
                    "id": "Dr_CARRY",
                    "destinations": [{ "user_ids": ["U0123456789"] }],
                    "blocks": [],
                    "file_ids": [],
                    "last_updated_ts": "1795000000.999999",
                    "is_sent": false,
                    "is_deleted": false
                }
            ]
        }),
        "drafts.update" => {
            let dests: Value = serde_json::from_str(req.form.get("destinations").unwrap()).unwrap();
            for d in dests.as_array().unwrap() {
                if d.get("channel_id").is_some() && d.get("user_ids").is_some() {
                    return json!({ "ok": false, "error": "both_user_ids_and_channel_id_provided_in_destination" });
                }
            }
            let id = req.form.get("draft_id").map(String::as_str).unwrap_or_default();
            let sent_ts = req.form.get("client_last_updated_ts").map(String::as_str).unwrap_or_default();
            let server_ts = if id == "Dr_BOTH" { "1795000000.138027" } else { "1795000000.999999" };
            if sent_ts <= server_ts {
                return json!({
                    "ok": false,
                    "error": "draft_has_conflict",
                    "draft": {
                        "last_updated_ts": server_ts,
                        "blocks": [{ "type": "rich_text", "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "TOP_SECRET_DRAFT_BODY" }] }] }]
                    }
                });
            }
            json!({
                "ok": true,
                "draft": {
                    "id": id,
                    "destinations": dests,
                    "blocks": [],
                    "last_updated_ts": "1795000001.500000"
                }
            })
        }
        "drafts.delete" => {
            let sent_ts = req.form.get("client_last_updated_ts").map(String::as_str).unwrap_or_default();
            if sent_ts <= "1795000000.138027" {
                return json!({ "ok": false, "error": "draft_has_conflict" });
            }
            json!({ "ok": true })
        }
        other => json!({ "ok": false, "error": format!("unexpected_{other}") }),
    }))
    .await;

    let (server, dir) = temp_server(base);

    // 1. Omitting channel/threadTs strips user_ids + read-only keys and sends +1 microsecond.
    server
        .execute(
            "slack_update_draft",
            json!({ "draftId": "Dr_BOTH", "text": "Updated" }),
        )
        .await
        .unwrap();

    // 2. Microsecond carry (.999999 -> +1s .000000) and user_ids-only destination preserved,
    //    including threadTs override and broadcast=true.
    server
        .execute(
            "slack_update_draft",
            json!({
                "draftId": "Dr_CARRY",
                "text": "DM draft",
                "threadTs": "1794888888.000001",
                "broadcast": true
            }),
        )
        .await
        .unwrap();

    // 3. Stale explicit lastUpdatedTs triggers DRAFT_CONFLICT with latest ts, never leaking body.
    let conflict = server
        .execute(
            "slack_update_draft",
            json!({
                "draftId": "Dr_BOTH",
                "text": "Stale",
                "lastUpdatedTs": "1795000000.000001"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.code, "DRAFT_CONFLICT");
    assert!(conflict.message.contains("1795000000.138027"), "{conflict}");
    assert!(!conflict.message.contains("TOP_SECRET_DRAFT_BODY"));
    assert!(!conflict.message.contains("secret body"));

    // 4. Delete advances lastUpdatedTs by +1 microsecond; stale explicit delete also reports latest.
    let del_conflict = server
        .execute(
            "slack_delete_draft",
            json!({ "draftId": "Dr_BOTH", "lastUpdatedTs": "1795000000.000001" }),
        )
        .await
        .unwrap_err();
    assert_eq!(del_conflict.code, "DRAFT_CONFLICT");
    assert!(
        del_conflict.message.contains("1795000000.138027"),
        "{del_conflict}"
    );

    let deleted = server
        .execute("slack_delete_draft", json!({ "draftId": "Dr_BOTH" }))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);

    let reqs = captured.lock().unwrap();
    let updates: Vec<&CapturedReq> = reqs
        .iter()
        .filter(|r| r.method == "drafts.update")
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(updates[0].form.get("destinations").unwrap()).unwrap(),
        json!([{ "channel_id": "D0123456789", "thread_ts": "1794999999.000001" }])
    );
    assert_eq!(
        updates[0]
            .form
            .get("client_last_updated_ts")
            .map(String::as_str),
        Some("1795000000.138028")
    );
    assert_eq!(
        serde_json::from_str::<Value>(updates[1].form.get("destinations").unwrap()).unwrap(),
        json!([{ "user_ids": ["U0123456789"], "thread_ts": "1794888888.000001", "broadcast": true }])
    );
    assert_eq!(
        updates[1]
            .form
            .get("client_last_updated_ts")
            .map(String::as_str),
        Some("1795000001.000000")
    );

    let last_del = reqs
        .iter()
        .rev()
        .find(|r| r.method == "drafts.delete")
        .unwrap();
    assert_eq!(
        last_del
            .form
            .get("client_last_updated_ts")
            .map(String::as_str),
        Some("1795000000.138028")
    );

    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn create_draft_reports_or_replaces_attached_draft_and_list_supports_include_blocks() {
    let raw_blocks = json!([{
        "type": "rich_text",
        "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "Existing" }] }]
    }]);
    let raw_blocks_clone = raw_blocks.clone();
    let (base, captured) = start_mock(Box::new(move |req| match req.method.as_str() {
        "drafts.create" => json!({ "ok": false, "error": "attached_draft_exists" }),
        "drafts.list" => json!({
            "ok": true,
            "has_more": false,
            "drafts": [
                {
                    "id": "Dr_SCHED",
                    "destinations": [{ "channel_id": "D0123456789", "thread_ts": "1794999999.000001" }],
                    "blocks": raw_blocks_clone,
                    "file_ids": [],
                    "last_updated_ts": "1794999900.000001",
                    "date_scheduled": 1799000000,
                    "is_sent": false,
                    "is_deleted": false
                },
                {
                    "id": "Dr_EXISTING",
                    "destinations": [{
                        "channel_id": "D0123456789",
                        "user_ids": ["U0123456789"],
                        "thread_ts": "1794999999.000001"
                    }],
                    "blocks": raw_blocks_clone,
                    "file_ids": ["F999"],
                    "is_from_composer": true,
                    "last_updated_ts": "1795000000.100000",
                    "date_scheduled": 0,
                    "is_sent": false,
                    "is_deleted": false
                }
            ]
        }),
        "drafts.update" => json!({
            "ok": true,
            "draft": {
                "id": req.form.get("draft_id").unwrap(),
                "destinations": [{ "channel_id": "D0123456789", "thread_ts": "1794999999.000001" }],
                "blocks": serde_json::from_str::<Value>(req.form.get("blocks").unwrap()).unwrap(),
                "last_updated_ts": "1795000001.200000"
            }
        }),
        other => json!({ "ok": false, "error": format!("unexpected_{other}") }),
    }))
    .await;

    let (server, dir) = temp_server(base);

    // 1. Default create fails with DRAFT_CONFLICT naming the unscheduled attached draft.
    let err = server
        .execute(
            "slack_create_draft",
            json!({
                "channel": "D0123456789",
                "threadTs": "1794999999.000001",
                "text": "New draft"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "DRAFT_CONFLICT");
    assert!(err.message.contains("Dr_EXISTING"), "{err}");
    assert!(err.message.contains("1795000000.100000"), "{err}");

    // 2. replaceExisting=true updates Dr_EXISTING (skipping scheduled Dr_SCHED), preserving file_ids.
    let replaced = server
        .execute(
            "slack_create_draft",
            json!({
                "channel": "D0123456789",
                "threadTs": "1794999999.000001",
                "text": "Replaced",
                "replaceExisting": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(replaced["replaced"], true);
    assert_eq!(replaced["draft"]["draftId"], "Dr_EXISTING");

    {
        let reqs = captured.lock().unwrap();
        let upd = reqs.iter().find(|r| r.method == "drafts.update").unwrap();
        assert_eq!(
            upd.form.get("draft_id").map(String::as_str),
            Some("Dr_EXISTING")
        );
        assert_eq!(
            upd.form.get("client_last_updated_ts").map(String::as_str),
            Some("1795000000.100001")
        );
        assert_eq!(
            upd.form.get("file_ids").map(String::as_str),
            Some("[\"F999\"]")
        );
        assert_eq!(
            upd.form.get("is_from_composer").map(String::as_str),
            Some("true")
        );
    }

    // 3. slack_list_drafts omits blocks by default and includes them when includeBlocks=true.
    let default_list = server
        .execute("slack_list_drafts", json!({}))
        .await
        .unwrap();
    assert!(default_list["drafts"][0].get("blocks").is_none());

    let with_blocks = server
        .execute(
            "slack_list_drafts",
            json!({ "includeBlocks": true, "includeSent": true }),
        )
        .await
        .unwrap();
    assert_eq!(with_blocks["drafts"][0]["blocks"], raw_blocks);

    // 3b. Default list sends is_active=true; includeSent=true omits is_active.
    {
        let reqs = captured.lock().unwrap();
        let lists: Vec<&CapturedReq> = reqs.iter().filter(|r| r.method == "drafts.list").collect();
        let n = lists.len();
        assert_eq!(
            lists[n - 2].form.get("is_active").map(String::as_str),
            Some("true")
        );
        assert!(!lists[n - 1].form.contains_key("is_active"));
    }

    // 4. replaceExisting=true when no matching attached draft is listed returns DRAFT_CONFLICT.
    let missing = server
        .execute(
            "slack_create_draft",
            json!({
                "channel": "D0123456789",
                "text": "Top-level draft without match",
                "replaceExisting": true
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code, "DRAFT_CONFLICT");

    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn scheduled_draft_sets_from_composer_maps_time_errors_and_skips_list_fallback() {
    let (base, captured) = start_mock(Box::new(|req| match req.method.as_str() {
        "drafts.create" => match req.form.get("date_scheduled").map(String::as_str) {
            Some("1") => json!({ "ok": false, "error": "time_in_past" }),
            Some("9999999999") => json!({ "ok": false, "error": "time_too_far" }),
            Some(_) if req.form.get("is_from_composer").map(String::as_str) != Some("true") => {
                json!({ "ok": false, "error": "scheduled_draft_cannot_be_attached" })
            }
            _ => json!({
                "ok": true,
                "draft": { "id": "Dr_NEW", "destinations": [], "blocks": [], "last_updated_ts": "1795000000.000100" }
            }),
        },
        "drafts.list" => json!({ "ok": true, "has_more": false, "drafts": [] }),
        other => json!({ "ok": false, "error": format!("unexpected_{other}") }),
    }))
    .await;

    let (server, dir) = temp_server(base);

    server
        .execute(
            "slack_create_draft",
            json!({ "channel": "D0123456789", "text": "Plain" }),
        )
        .await
        .unwrap();
    server
        .execute("slack_create_draft", json!({ "channel": "D0123456789", "threadTs": "1794999999.000001", "text": "Later", "dateScheduled": 1795100000 }))
        .await
        .unwrap();

    for (ts, code) in [(1, "time_in_past"), (9_999_999_999u64, "time_too_far")] {
        let err = server
            .execute(
                "slack_create_draft",
                json!({ "channel": "D0123456789", "text": "Bad", "dateScheduled": ts }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT", "{err}");
        assert!(err.message.contains(code), "{err}");
    }

    let missing = server
        .execute("slack_delete_draft", json!({ "draftId": "Dr_MISSING" }))
        .await
        .unwrap_err();
    assert_eq!(missing.code, "NOT_FOUND");

    let reqs = captured.lock().unwrap();
    let creates: Vec<&CapturedReq> = reqs
        .iter()
        .filter(|r| r.method == "drafts.create")
        .collect();
    assert_eq!(
        creates[0].form.get("is_from_composer").map(String::as_str),
        Some("false")
    );
    assert_eq!(
        creates[1].form.get("is_from_composer").map(String::as_str),
        Some("true")
    );
    let lists: Vec<&CapturedReq> = reqs.iter().filter(|r| r.method == "drafts.list").collect();
    assert_eq!(lists.len(), 1);
    assert_eq!(
        lists[0].form.get("is_active").map(String::as_str),
        Some("true")
    );

    let _ = fs::remove_dir_all(dir);
}
