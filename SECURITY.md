# Security Policy

## Credential Boundary

- `slack-mcp` stores `SLACK_MCP_XOXC_TOKEN` and `SLACK_MCP_XOXD_TOKEN` only in a
  user-private `0600` file inside a `0700` directory (`credentials.env`), or reads
  them from process environment variables.
- Tokens and cookies are redacted in Rust `Debug` output and never written to
  stdout, stderr, error messages, or MCP tool results.
- Outgoing requests disable HTTP redirects and only permit `https://slack.com`
  or `https://*.slack.com` (plus loopback `http://` strictly for local test
  fixtures), preventing token/cookie exfiltration to third-party hosts.
- Responses and downloaded files are bounded to 8 MiB. File downloads via `slack_get_file` enforce the same `https://*.slack.com` origin and no-redirect checks (never allowing loopback `http://` when configured for production Slack origins), reject unexpected `text/html` login responses, and refuse externally hosted files.
- `slack_get_file` with `mode="download"` never accepts arbitrary destination paths and never overwrites existing files: it creates a unique `0700` directory inside the OS temp directory and writes a sanitized `0600` file with `create_new`.

## Reporting a Vulnerability

Please report security issues privately through GitHub's private vulnerability
reporting feature on `cleisson-labs/slack-mcp` rather than opening a public
issue. Never include real `xoxc`/`xoxd` tokens or private workspace messages in
bug reports.
