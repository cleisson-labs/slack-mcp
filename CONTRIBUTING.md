# Contributing

1. Keep all repository content, commits, code, comments, and documentation in English.
2. Follow Red → Green → Refactor → Prove using offline mock tests in `tests/`.
3. Run all verification checks before opening a pull request:
   ```sh
   cargo fmt --check
   cargo test --locked
   cargo clippy --locked --all-targets -- -D warnings
   cargo build --release --locked
   ```
4. Never commit credentials, `.env` files, real workspace URLs, or private Slack content.
