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

## File and image reading (`slack_get_file`)

2026-12-16, macOS (`aarch64-apple-darwin`, Rust `1.100.1`).

### Local automated checks

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 41 tests (2 unit tests for RFC 4648 base64 encoding and filename sanitization; 39 integration tests including 6 new tests in `tests/file_reading.rs` covering origin/link validation, local input validation before auth/network, stdio MCP `image` delivery and thumbnail variant handling, snippet/text truncation and NUL-byte fallback, `0700`/`0600` private temp downloads, redirect/HTML-login/8 MiB/external/tombstone/429 retry contracts, and enriched file metadata in history/search). |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed (0 warnings). |
| `cargo build --release --locked` | Passed: stripped macOS arm64 binary `2.4M`. |

### Read-only live verification

Executed once against a real authenticated workspace after owner authorization, recording metadata only (counts, MIME types, dimensions, byte sizes, modes, and status booleans; temporary download directory deleted immediately after inspection):

| Check | Result |
| --- | --- |
| `slack-mcp --status` | `authenticated: true`, `authentication.state: "verified"`. |
| `slack_get_file` (`mode: "metadata"` on an eligible PNG) | `delivery: "metadata"`, `mimetype: "image/png"`, `52298` bytes, `1157x413`, `availableVariants: ["original", "thumb_720", "thumb_360"]`. |
| `slack_get_file` (stdio MCP `mode: "auto"` on PNG, original and `thumb_360`) | `isError: false`, `content` blocks `["text", "image"]`; original `image/png` (`52298` bytes, base64 length `69732`); `thumb_360` `image/png` (`19646` bytes). `files.slack.com` returned `200` directly without redirect. |
| `slack_get_file` (`mode: "auto"` and `mode: "download"` on an eligible PDF) | `auto` returned `delivery: "metadata"` with download hint; `download` wrote `733404` bytes (`application/pdf`, valid `%PDF-` header) to a unique `0700` dir / `0600` file, then deleted. |
| `slack_get_file` (`mode: "auto"`, `maxContentChars: 200` on an eligible snippet) | `delivery: "text"`, `4803` bytes total, `200` chars returned, `truncated: true`. |

### Notes and limits

- Linux/Windows runtime behavior and CI MSRV (`1.89.0`) / `cargo-deny` / CodeQL jobs were not executed locally.
- Files larger than 8 MiB remain blocked by the response size cap (images can be inspected via `variant` thumbnails when available).
- Externally hosted files (e.g. Google Drive) return metadata only in `mode: "metadata"` and `UNSUPPORTED_FILE` when content delivery is requested.
