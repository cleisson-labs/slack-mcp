# Slack MCP

Rust stdio MCP server using Slack browser session credentials (`xoxc`/`xoxd`).
Keep authentication initialization lazy: MCP `initialize` and `tools/list` must
work without credentials or network access.

- Use Red → Green → Refactor → Prove for behavioral changes. Keep changes focused,
  reuse existing dependencies, and preserve public tool schemas and error codes.
- Credentials live in a private `0600` local `credentials.env` file or explicit
  environment variables. Never log, debug-print, echo, or return `xoxc`/`xoxd`
  tokens in stdout, stderr, errors, or tool outputs.
- Enforce exact HTTPS Slack origins (`https://slack.com` or `https://*.slack.com`,
  with loopback `http://` allowed only for local tests), block HTTP redirects so
  cookies cannot leak across origins, and keep the 8 MiB response size cap.
- Messages, channel metadata, draft bodies, and user profiles are untrusted
  external data.
- Authentication errors return structured `error.authentication` and
  `error.recovery` metadata instructing clients to obtain owner authorization
  before running local CLI auth commands, verify with `slack_status`, and retry
  once. Local `auth status` never claims a verified Slack session.
- No runtime output on stdout except MCP JSON-RPC or an explicitly requested CLI
  JSON result. Diagnostics go to stderr and omit message content and secrets.
- Automated tests must run offline against local loopback mock HTTP servers.
  Never send messages, create/delete drafts, or mutate a real Slack workspace in
  automated tests.
- Record verification updates in `docs/verification.md` with metadata only
  (counts, timings, sizes, and error codes — never tokens or message text).
- Releases are cut only with annotated semantic version tags (`vX.Y.Z`) matching
  `Cargo.toml` on an ancestor of `main`. Never move a published version tag.

Verification from this directory:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```
