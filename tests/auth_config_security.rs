use std::{fs, path::PathBuf, time::Duration};

use serde_json::{Value, json};
use slack_mcp::{
    auth::{self, Credentials},
    client::SlackClient,
    config::{Config, validate_api_base},
    normalize::parse_slack_link,
    server::SlackServer,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
};
use uuid::Uuid;

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slack-mcp-sec-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_creds() -> Credentials {
    Credentials {
        xoxc: "xoxc-test-token-1234567890".into(),
        xoxd: "xoxd-test-cookie-1234567890%3D%3D".into(),
    }
}

async fn start_auth_test_mock() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = serde_json::to_vec(&json!({
                    "ok": true,
                    "user": "alice",
                    "user_id": "U0123456789",
                    "team": "Acme",
                    "team_id": "T0123456789",
                    "url": "https://acme.slack.com/"
                }))
                .unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn config_debug_redacts_env_tokens() {
    let mut cfg =
        Config::for_test(PathBuf::from("/tmp/creds.env"), "https://slack.com".into()).unwrap();
    cfg.env_xoxc = Some("xoxc-super-secret-999999".into());
    cfg.env_xoxd = Some("xoxd-super-secret-888888".into());

    let dbg = format!("{cfg:?}");
    assert!(
        !dbg.contains("xoxc-super-secret-999999"),
        "leaked xoxc: {dbg}"
    );
    assert!(
        !dbg.contains("xoxd-super-secret-888888"),
        "leaked xoxd: {dbg}"
    );
    assert!(
        dbg.contains("<redacted>"),
        "missing redaction marker: {dbg}"
    );
}

#[test]
fn slack_client_enforces_api_base_origin_at_sink() {
    let mut cfg =
        Config::for_test(PathBuf::from("/tmp/creds.env"), "https://slack.com".into()).unwrap();
    cfg.api_base = "https://evil.example.com".into();
    let err = SlackClient::new(cfg)
        .err()
        .expect("mutated api_base must fail");
    assert_eq!(err.code, "CONFIG_ERROR");
}

#[test]
fn origin_and_slack_link_validation_rejects_malformed_inputs() {
    for bad_origin in [
        "https://.slack.com",
        "https://foo..slack.com",
        "https://a_b!c.slack.com",
        "https://-bad.slack.com",
        "https://bad-.slack.com",
        "https://slack.com:8443",
        "https://acme.slack.com:8443",
    ] {
        assert!(
            validate_api_base(bad_origin).is_err(),
            "expected error for api_base={bad_origin}"
        );
    }
    assert_eq!(
        validate_api_base("https://slack.com:443").unwrap(),
        "https://slack.com"
    );
    assert_eq!(
        validate_api_base("https://my-team.slack.com/").unwrap(),
        "https://my-team.slack.com"
    );

    for bad_link in [
        "https://.slack.com/archives/C0123456789/p1794925250791819",
        "https://foo..slack.com/archives/C0123456789/p1794925250791819",
        "https://user:pass@acme.slack.com/archives/C0123456789/p1794925250791819",
        "https://acme.slack.com:8443/archives/C0123456789/p1794925250791819",
        "https://acme.slack.com/archives/U0123456789/p1794925250791819",
        "https://acme.slack.com/archives/@alice/p1794925250791819",
        "https://acme.slack.com/archives/..%2F..%2Fadmin/p1794925250791819",
        "https://acme.slack.com/archives///C0123456789///p1794925250791819",
        "https://acme.slack.com/archives/C0123456789/p1794925250791819/extra",
        "https://acme.slack.com/archives/C0123456789/p1794925250",
        "https://acme.slack.com/archives/C0123456789/p1794925250791819?thread_ts=../../bad",
    ] {
        assert!(
            parse_slack_link(bad_link).is_err(),
            "expected error for link={bad_link}"
        );
    }

    let blank_thread = parse_slack_link(
        "https://acme.slack.com/archives/C0123456789/p1794925250791819?thread_ts=%20",
    )
    .unwrap();
    assert_eq!(blank_thread.thread_ts, None);

    let trailing_slash =
        parse_slack_link("https://acme.slack.com/archives/C0123456789/p1794925250791819/").unwrap();
    assert_eq!(trailing_slash.channel_id, "C0123456789");
    assert_eq!(trailing_slash.ts, "1794925250.791819");
}

#[test]
fn credentials_storage_validates_and_handles_symlinks_and_permissions() {
    let dir = temp_dir();

    // save_credentials must validate credentials (reject newline injection).
    let injected = Credentials {
        xoxc: "xoxc-test-token-1234567890\nEXTRA=1".into(),
        xoxd: "xoxd-test-cookie-1234567890".into(),
    };
    let err = auth::save_credentials(&dir.join("injected.env"), &injected).unwrap_err();
    assert_eq!(err.code, "AUTH_INVALID");

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        // Symlinked parent directory must be rejected.
        let real_dir = dir.join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let link_dir = dir.join("link");
        symlink(&real_dir, &link_dir).unwrap();
        assert!(auth::save_credentials(&link_dir.join("credentials.env"), &test_creds()).is_err());

        // load_credentials must reject world/group-readable credentials file (0644).
        let loose_path = dir.join("loose.env");
        auth::save_credentials(&loose_path, &test_creds()).unwrap();
        fs::set_permissions(&loose_path, fs::Permissions::from_mode(0o644)).unwrap();
        let cfg = Config::for_test(loose_path.clone(), "http://127.0.0.1:1".into()).unwrap();
        let err = auth::load_credentials(&cfg).unwrap_err();
        assert_eq!(err.code, "AUTH_INVALID");

        // load_credentials must reject symlinked credentials file.
        let valid_path = dir.join("valid.env");
        auth::save_credentials(&valid_path, &test_creds()).unwrap();
        let symlink_file = dir.join("symlink.env");
        symlink(&valid_path, &symlink_file).unwrap();
        let cfg = Config::for_test(symlink_file.clone(), "http://127.0.0.1:1".into()).unwrap();
        let err = auth::load_credentials(&cfg).unwrap_err();
        assert_eq!(err.code, "AUTH_INVALID");

        // clear_credentials must remove a dangling symlink and return Ok(true).
        let dangling = dir.join("dangling.env");
        symlink(dir.join("does-not-exist"), &dangling).unwrap();
        assert!(auth::clear_credentials(&dangling).unwrap());
        assert!(fs::symlink_metadata(&dangling).is_err());
    }

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cli_handles_bare_relative_credentials_path_minimal_env_and_bad_flags() {
    let bin = env!("CARGO_BIN_EXE_slack-mcp");
    let dir = temp_dir();
    let mock_base = start_auth_test_mock().await;

    // 1. --help and --version succeed without HOME.
    let help = Command::new(bin)
        .env_clear()
        .arg("--help")
        .output()
        .await
        .unwrap();
    assert!(
        help.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&help.stderr)
    );

    let version = Command::new(bin)
        .env_clear()
        .arg("--version")
        .output()
        .await
        .unwrap();
    assert!(version.status.success());

    // 2. --credentials-file works without HOME.
    let custom = dir.join("custom.env");
    let status = Command::new(bin)
        .env_clear()
        .args([
            "--credentials-file",
            custom.to_str().unwrap(),
            "auth",
            "status",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    // 3. Recovery command keeps --credentials-file even when HOME is unset.
    let recovery = Command::new(bin)
        .env_clear()
        .env("SLACK_MCP_CREDENTIALS_FILE", &custom)
        .args(["--call", "slack_status", "{}"])
        .output()
        .await
        .unwrap();
    assert!(!recovery.status.success());
    let recovery_json: Value = serde_json::from_slice(&recovery.stdout).unwrap();
    let cmd = recovery_json["error"]["recovery"]["command"]
        .as_array()
        .unwrap();
    assert!(
        cmd.iter().any(|v| v.as_str() == Some("--credentials-file")),
        "missing --credentials-file in recovery command: {cmd:?}"
    );

    // 4. Bare relative --credentials-file succeeds on auth import.
    let source = dir.join("src.env");
    fs::write(
        &source,
        "SLACK_MCP_XOXC_TOKEN=xoxc-test-token-1234567890\nSLACK_MCP_XOXD_TOKEN=xoxd-test-cookie-1234567890\n",
    )
    .unwrap();
    let imported = Command::new(bin)
        .current_dir(&dir)
        .env("SLACK_MCP_API_BASE", &mock_base)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env_remove("SLACK_MCP_XOXC_TOKEN")
        .env_remove("SLACK_MCP_XOXD_TOKEN")
        .args([
            "--credentials-file",
            "credentials.env",
            "auth",
            "import",
            source.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        imported.status.success(),
        "bare relative save failed: stdout={} stderr={}",
        String::from_utf8_lossy(&imported.stdout),
        String::from_utf8_lossy(&imported.stderr)
    );
    assert!(dir.join("credentials.env").is_file());

    // 5. XDG_CONFIG_HOME without HOME (non-macOS) and ignoring relative XDG_CONFIG_HOME.
    #[cfg(not(target_os = "macos"))]
    {
        use std::path::Path;
        let xdg_abs = dir.join("xdg-cfg");
        let xdg_out = Command::new(bin)
            .env_clear()
            .env("XDG_CONFIG_HOME", &xdg_abs)
            .args(["auth", "status"])
            .output()
            .await
            .unwrap();
        assert!(
            xdg_out.status.success(),
            "XDG without HOME failed: {}",
            String::from_utf8_lossy(&xdg_out.stderr)
        );
        let xdg_json: Value = serde_json::from_slice(&xdg_out.stdout).unwrap();
        assert_eq!(
            Path::new(xdg_json["credentialsFile"].as_str().unwrap()),
            xdg_abs.join("slack-mcp/credentials.env")
        );

        let fake_home = dir.join("fake-home");
        let rel_out = Command::new(bin)
            .env_clear()
            .env("HOME", &fake_home)
            .env("XDG_CONFIG_HOME", "relative/dir")
            .args(["auth", "status"])
            .output()
            .await
            .unwrap();
        assert!(rel_out.status.success());
        let rel_json: Value = serde_json::from_slice(&rel_out.stdout).unwrap();
        assert_eq!(
            Path::new(rel_json["credentialsFile"].as_str().unwrap()),
            fake_home.join(".config/slack-mcp/credentials.env")
        );
    }

    // 6. --credentials-file --status and --pretty alone exit 2 instead of launching stdio server.
    let bad_flag = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new(bin)
            .args(["--credentials-file", "--status"])
            .stdin(std::process::Stdio::piped())
            .output(),
    )
    .await
    .expect("--credentials-file --status must not hang in stdio mode")
    .unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));

    let pretty_only = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new(bin)
            .arg("--pretty")
            .stdin(std::process::Stdio::piped())
            .output(),
    )
    .await
    .expect("--pretty alone must not hang in stdio mode")
    .unwrap();
    assert_eq!(pretty_only.status.code(), Some(2));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn slack_status_reports_environment_storage_when_using_env_tokens() {
    let mock_base = start_auth_test_mock().await;
    let dir = temp_dir();
    let mut cfg = Config::for_test(dir.join("missing.env"), mock_base).unwrap();
    cfg.env_xoxc = Some("xoxc-test-token-1234567890".into());
    cfg.env_xoxd = Some("xoxd-test-cookie-1234567890".into());

    let server = SlackServer::new(cfg);
    let status = server.execute("slack_status", json!({})).await.unwrap();
    assert_eq!(status["authSource"], "environment");
    assert_eq!(status["credentialStorage"], "environment");

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_server_exits_promptly_on_sigint() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let bin = env!("CARGO_BIN_EXE_slack-mcp");
    let dir = temp_dir();
    let missing_creds = dir.join("missing.env");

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

    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    stdin
        .write_all(format!("{initialized}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let pid = child.id().expect("child pid");
    let kill_status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .await
        .unwrap();
    assert!(kill_status.success());

    // Keep stdin open to verify SIGINT exits without waiting for stdin EOF.
    let wait_res = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    drop(stdin);
    let status = match wait_res {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => panic!("wait failed: {e}"),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            panic!("slack-mcp hung indefinitely on SIGINT while stdin remained open");
        }
    };
    assert!(
        status.success(),
        "expected clean exit on SIGINT, got {status:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}
