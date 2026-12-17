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

## Native drafts reliability and Slack `mrkdwn` formatting (`v0.3.0`)

2026-12-17, macOS (`aarch64-apple-darwin`, Rust 1.100.1).

### Local automated checks

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 45 tests (2 unit tests; 43 integration tests including `tests/drafts_v03.rs` covering destination sanitization, `user_ids`-only preservation, `+1 µs` timestamp advancement and carry, stale `DRAFT_CONFLICT` metadata without body leakage, `attached_draft_exists` conflict details, `replaceExisting`, and `includeBlocks`, plus `tests/rich_text.rs` covering Slack `mrkdwn` → `rich_text` conversion and literal boundary cases, and updated `tests/mcp_schema_validation.rs` and `tests/integration.rs`). |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed (0 warnings). |
| `cargo build --release --locked` | Passed: stripped macOS arm64 binary `2.4M`. |

### Live contract probe and smoke test

Executed against an authorized self-DM thread using the release binary on a throwaway scratch draft (deleted at the end of the run), recording metadata only (no tokens, channel names, or message text):

| Check | Result |
| --- | --- |
| Raw `drafts.list` destination shape | Confirmed Slack returns both `channel_id` and `user_ids` alongside read-only fields (`broadcast: false`, `message_ts` on sent drafts) on channel and DM drafts; echoing both into `drafts.update` returns `both_user_ids_and_channel_id_provided_in_destination`. |
| Raw `drafts.list` `is_active` filter | Without `is_active=true`, `limit=20` returned 20 entries (1 active, 8 deleted, 11 sent) with `has_more: true` and no `next_cursor`; with `is_active=true`, it returned only the active draft (`deleted: 0`, `sent: 0`, `has_more: false`). |
| Raw `client_last_updated_ts` semantics | Confirmed Slack's `drafts.update` and `drafts.delete` reject `<= last_updated_ts` with `draft_has_conflict`, accept `last_updated_ts + 1 µs` (6-decimal format), and shift the decimal point 10x when given 7 fractional digits. |
| `slack_create_draft` (Slack `mrkdwn` input) | `rc: 0`, `success: true`; Slack accepted generated `rich_text` elements (`rich_text_section` with `code`/`bold`/`italic`/`strike`/`bold+italic`, `rich_text_quote`, bullet lists at indent `0` and `1`, ordered list with `offset: 2`, `rich_text_preformatted`, `user`, `link`, `emoji`). |
| `slack_list_drafts` (default vs `includeBlocks: true`) | Default omitted `blocks` (`false`); `includeBlocks: true` returned `blocks` (`true`) matching the generated element structure. |
| `slack_update_draft` (auto-resolved destination and ts) | `rc: 0`, `success: true`, omitting `channel`, `threadTs`, and `lastUpdatedTs`. |
| `slack_update_draft` (stale `lastUpdatedTs`) | `rc: 1`, `code: "DRAFT_CONFLICT"`, message included latest server `lastUpdatedTs`. |
| `slack_create_draft` (duplicate, default `replaceExisting: false`) | `rc: 1`, `code: "DRAFT_CONFLICT"`, message included existing `draftId` and `lastUpdatedTs`. |
| `slack_create_draft` (duplicate, `replaceExisting: true`) | `rc: 0`, `success: true`, `replaced: true`, preserved existing `draftId`. |
| `slack_delete_draft` (auto-resolved `lastUpdatedTs`) | `rc: 0`, `success: true`, `deleted: true` (scratch draft removed). |

### Notes and limits

- Linux/Windows runtime behavior and CI MSRV (`1.89.0`) / `cargo-deny` / CodeQL jobs were not executed locally.
- Live `drafts.*` verification remains owner-authorized and manual; automated tests stay offline against local loopback mock HTTP servers.

## Scheduled drafts fix (`v0.3.1`)

2026-12-17, macOS (`aarch64-apple-darwin`, Rust 1.100.1).

### Local automated checks

| Command | Result |
| --- | --- |
| `cargo fmt --check` | Passed. |
| `cargo test --locked` | Passed: 46 tests (2 unit tests; 44 integration tests including scheduled draft `is_from_composer=true`, `time_in_past`/`time_too_far` mapping to `INVALID_INPUT`, and single `is_active=true` lookup without fallback in `tests/drafts_v03.rs`). |
| `cargo clippy --locked --all-targets -- -D warnings` | Passed (0 warnings). |
| `cargo build --release --locked` | Passed (`slack-mcp --version` reports `slack-mcp 0.3.1`). |

### Live smoke test

Executed against an authorized self-DM (both top-level and thread reply, 7 days in the future; both scratch drafts deleted afterward), recording metadata only:

| Check | Result |
| --- | --- |
| `slack_create_draft` (`dateScheduled`, top-level and thread) | `rc: 0`, `success: true` for both; preserved `dateScheduled` and left the existing attached top-level draft untouched. |
| `slack_list_drafts` (default `is_active=true`) | Returned both scheduled drafts alongside the existing attached draft (`hasMore: false`). |
| `slack_update_draft` (scheduled draft, auto-resolved) | `rc: 0`, `success: true`, preserved `dateScheduled`. |
| `slack_create_draft` (past and 2-year-ahead `dateScheduled`) | `rc: 1`, `code: "INVALID_INPUT"`, messages included `time_in_past` and `time_too_far`. |
| `slack_delete_draft` (both scheduled drafts, auto-resolved) | `rc: 0`, `deleted: true` (both removed). |


