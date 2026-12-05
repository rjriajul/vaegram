# tools/botapi

Keeps vaegram's Bot API layer in step with the Bot API. Run both commands from the repository root when Telegram
publishes a new Bot API version.

- `cargo run --manifest-path tools/botapi/Cargo.toml -- scrape [saved.html]` writes `botapi.txt`, the Bot API's
  methods and types by section, from https://core.telegram.org/bots/api or a saved copy of that page.
  `tests/botapi_coverage.rs` checks `methods.txt` against it.
- `cargo run --manifest-path tools/botapi/Cargo.toml -- gen` writes `src/bot_api/raw/types.rs` and
  `src/bot_api/raw/methods.rs` from `spec.json` (vendored, see `LICENSE`). Update `spec.json` to the new version first.
