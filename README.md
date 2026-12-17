# Slack MCP — Rust

[![CI](https://github.com/cleisson-labs/slack-mcp/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/cleisson-labs/slack-mcp/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/cleisson-labs/slack-mcp)](LICENSE)
[![Latest release](https://img.shields.io/github/v/release/cleisson-labs/slack-mcp)](https://github.com/cleisson-labs/slack-mcp/releases/latest)
[![Coverage report](https://img.shields.io/badge/coverage-CI_report-blue)](https://github.com/cleisson-labs/slack-mcp/actions/workflows/ci.yml?query=branch%3Amain)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/cleisson-labs/slack-mcp/badge)](https://scorecard.dev/viewer/?uri=github.com/cleisson-labs/slack-mcp)

An unofficial Slack MCP server in Rust for Codex, Claude Code, and Antigravity CLI with full **read**, **write**, and **native Slack draft** support using browser session credentials (`xoxc`/`xoxd`).

Unlike OAuth-only endpoints that require workspace admin app approval or third-party read-only connectors, `slack-mcp` compiles to a single native binary and connects directly to Slack over HTTPS with your local `xoxc`/`xoxd` session credentials — including native **Drafts & Sent** creation, listing, editing, and deletion (`drafts.create`, `drafts.list`, `drafts.update`, `drafts.delete`).

## Build and sign in

Building from source requires Rust 1.89+. Prebuilt macOS and Linux archives with SHA-256 checksums and GitHub build provenance attestations are published on [GitHub Releases](https://github.com/cleisson-labs/slack-mcp/releases).

```sh
cd slack-mcp
cargo install --locked --path .   # or: cargo build --release --locked
slack-mcp auth login
slack-mcp --status
```

To verify a downloaded release archive against its signed provenance attestation:

```sh
gh attestation verify slack-mcp-v0.3.0-aarch64-apple-darwin.tar.gz \
  --repo cleisson-labs/slack-mcp \
  --signer-workflow cleisson-labs/.github/.github/workflows/release.yml \
  --source-ref refs/tags/v0.3.0 \
  --deny-self-hosted-runners
```

To migrate existing `xoxc`/`xoxd` credentials from an env file (such as `~/.codex/mcp-secrets/slack.env`):

```sh
slack-mcp auth import ~/.codex/mcp-secrets/slack.env
slack-mcp --status
```

Saved credentials are stored atomically with mode `0600` at:

- macOS: `~/Library/Application Support/slack-mcp/credentials.env`
- Linux: `$XDG_CONFIG_HOME/slack-mcp/credentials.env` (default `~/.config/slack-mcp/credentials.env`)

Override the path with `SLACK_MCP_CREDENTIALS_FILE` or `--credentials-file PATH`, or supply both `SLACK_MCP_XOXC_TOKEN` and `SLACK_MCP_XOXD_TOKEN` directly in the environment.

### Extracting browser session tokens (`xoxc` / `xoxd`)

1. Open your Slack workspace in Chrome (`https://app.slack.com/client/...`) and open **DevTools**.
2. In the **Console** tab, run:
   ```js
   JSON.parse(localStorage.localConfig_v2).teams[document.location.pathname.match(/^\/client\/([A-Z0-9]+)/)[1]].token
   ```
   Copy the `xoxc-...` value.
3. In **Application → Cookies → `https://app.slack.com`**, copy the value of the cookie named `d` (`xoxd-...`).
4. Run `slack-mcp auth login` locally and paste both values. Never paste tokens into chat or commit them to Git.

`auth status` inspects local configuration only (`sessionVerified: false`). `--status` and the `slack_status` tool verify the live session via `auth.test`.

## Codex, Claude Code, and Antigravity CLI

With no arguments, `slack-mcp` speaks MCP over stdin/stdout. Initialization and `tools/list` are lazy and require no credentials or network access.

Use [examples/codex.toml](examples/codex.toml), [examples/claude.json](examples/claude.json), or [examples/antigravity.json](examples/antigravity.json), replacing `/absolute/path/to/slack-mcp` with the installed binary path.

```sh
codex mcp add slack -- /absolute/path/to/slack-mcp
claude mcp add --scope user slack -- /absolute/path/to/slack-mcp
agy mcp add slack -- /absolute/path/to/slack-mcp
```

## Tools

Channel parameters accept channel/DM IDs (`C...`, `G...`, `D...`), `#channel-name`, `@username`, or `U...` user IDs (which resolve to the 1:1 DM).

| Category | Tool | Purpose |
| --- | --- | --- |
| Session | `slack_status` | Verify live session (`auth.test`) and report workspace/user identity |
| Session | `slack_get_me` | Authenticated Slack user and workspace info |
| Channels | `slack_list_channels` | List joined or workspace channels and DMs |
| Channels | `slack_find_channel` | Find channels by partial name, topic, or purpose |
| Channels | `slack_get_channel_info` | Channel metadata (topic, purpose, member count, archived state) |
| Channels | `slack_list_channel_members` | Paginated channel members with resolved names |
| Channels | `slack_open_dm` | Open or resolve a DM / group DM for user IDs |
| Reading | `slack_get_history` | Read messages from a channel or DM without marking read |
| Reading | `slack_get_thread` | Read a thread root and replies |
| Reading | `slack_get_message` | Fetch one message by channel and `ts` |
| Reading | `slack_open_link` | Parse a Slack message URL and fetch the message (and optional thread) |
| Search | `slack_search_messages` | Search messages with Slack operators plus `channel`/`from`/`after`/`before` |
| Search | `slack_search_files` | Search workspace files (with enriched size, type, and dimension metadata) |
| Files | `slack_get_file` | Read a file or image by `fileId` or Slack file URL (`auto`: MCP `image` for PNG/JPEG/GIF/WebP, inline UTF-8 for text/snippets, metadata for binaries; `metadata`: info only; `download`: save up to 8 MiB to a private `0700`/`0600` temp directory and return `localPath`; supports `variant` thumbnails) |
| Activity | `slack_get_unread` | Unread counts and mentions via `client.counts` (optional unread messages) |
| Activity | `slack_list_saved` | List saved / Later items |
| People | `slack_search_users` | Search users by name, username, or email |
| People | `slack_get_user` | Detailed profile for a user ID |
| People | `slack_list_usergroups` | List `@team` user groups |
| Reactions | `slack_get_reactions` | Get reactions on a message |
| Reactions | `slack_add_reaction` | Add an emoji reaction |
| Reactions | `slack_remove_reaction` | Remove an emoji reaction |
| **Native drafts** | `slack_list_drafts` | List active unsent drafts from Slack's **Drafts & Sent** (optional `includeBlocks`) |
| **Native drafts** | `slack_create_draft` | Create a native Slack draft in a channel, DM, or thread from Slack `mrkdwn` (optional `dateScheduled`, `replaceExisting`, explicit `blocks`) |
| **Native drafts** | `slack_update_draft` | Update an existing Slack draft from Slack `mrkdwn` (auto-resolves `lastUpdatedTs` and sanitizes destinations) |
| **Native drafts** | `slack_delete_draft` | Delete an existing Slack draft (auto-resolves `lastUpdatedTs`) |
| Messaging | `slack_send_message` | Post a message or thread reply immediately |
| Messaging | `slack_update_message` | Edit an existing message |
| Messaging | `slack_delete_message` | Delete a message |
| State | `slack_mark_read` | Mark a channel or DM read up to `ts` |

## Configuration

| Variable | Default | Effect |
| --- | --- | --- |
| `SLACK_MCP_CREDENTIALS_FILE` | OS app-support path | Override saved `credentials.env` path |
| `SLACK_MCP_XOXC_TOKEN` | unset | Direct `xoxc-...` token override (requires `SLACK_MCP_XOXD_TOKEN`) |
| `SLACK_MCP_XOXD_TOKEN` | unset | Direct `xoxd-...` cookie override (requires `SLACK_MCP_XOXC_TOKEN`) |
| `SLACK_MCP_REQUEST_TIMEOUT_SECS` | `60` | Per-request timeout in seconds (`5`–`600`) |
| `SLACK_MCP_LOG` | off | Metadata-only diagnostics (`tool`, `ms`, `result`) on stderr |

## Verification

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```

See [docs/verification.md](docs/verification.md) for the recorded verification results, binary measurements, and known limits.

## Security and disclaimer

See [SECURITY.md](SECURITY.md) for the credential boundary and vulnerability reporting. Contributions are licensed under the [MIT License](LICENSE).

This project is not affiliated with or endorsed by Slack Technologies, Salesforce, OpenAI, Anthropic, or Google. Native draft endpoints (`drafts.*`) and `client.counts` are undocumented Slack client APIs and may change without notice.
