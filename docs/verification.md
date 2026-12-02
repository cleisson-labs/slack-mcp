# Verification record

## Initial release (`v0.1.0`)

2026-12-02, macOS (`aarch64-apple-darwin`, Rust 1.100.1) and GitHub Actions (`ubuntu-24.04`, `macos-latest`, `macos-15-intel`, `windows-latest`, MSRV `1.89.0`).

### Local automated checks

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 8 integration tests (credential redaction/validation, `0600`/`0700` private permissions, origin enforcement, redirect blocking, rich-text draft roundtrip and Slack permalink parsing, mock Slack drafts CRUD and write payload verification, lazy stdio MCP handshake without credentials, and CLI `auth import`/`status`/`logout` lifecycle preserving existing credentials on failed verification). |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed (0 warnings). |
| `cargo build --release --locked` | Passed: stripped macOS arm64 binary ~2.2 MiB. |

### Read-only live verification

All live checks against a real workspace were strictly read-only and recorded metadata only (booleans, counts, and status codes; no tokens, channel names, or message text):

| Check | Result |
| --- | --- |
| `slack-mcp auth import <env-file>` | Verified `auth.test` before saving, wrote `credentials.env` with mode `0600` in a `0700` directory, stripped extra non-credential variables. |
| `slack-mcp auth status` | Reported `configured: true`, `authSource: "credentials-file"`, `sessionVerified: false` without network requests. |
| `slack-mcp --status` | Verified live session (`authenticated: true`, `authentication.state: "verified"`). |
| `slack-mcp --call slack_list_drafts '{}'` | Returned active draft count from Slack's `drafts.list` endpoint. |
| `slack-mcp --call slack_get_unread '{}'` | Returned unread conversation count from Slack's `client.counts` endpoint. |
| `slack-mcp --call slack_list_channels '{"limit": 5}'` | Returned 5 joined conversations. |
| MCP client registration (`claude mcp get slack`, `codex mcp list`, `agy mcp list`) | Connected over stdio (`Status: Connected` in Claude Code, `startup warning MCP: 0` in Codex strict doctor, enabled in Antigravity CLI). |

### Known limits and untested paths

- Write and draft-mutation tools (`slack_create_draft`, `slack_update_draft`, `slack_delete_draft`, `slack_send_message`, `slack_update_message`, `slack_delete_message`, reactions, mark-read) were verified against local mock HTTP servers using argument contracts validated against Slack's API responses, and were intentionally **not** executed against a live workspace during automated verification.
- Linux and Windows runtime authentication behavior against a live workspace was not tested directly; Linux (`x86_64-unknown-linux-gnu`), Intel macOS (`x86_64-apple-darwin`), and Windows (`windows-latest` check/clippy) are verified in CI.
- `drafts.*` and `client.counts` are undocumented Slack client endpoints and may change without notice.
