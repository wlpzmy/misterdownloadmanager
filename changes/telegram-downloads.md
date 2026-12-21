### Added

- **Telegram manifest downloads** (`tgdl://` deep links and `*.tgmanifest.json` files): a new
  independent `crates/telegram` crate downloads a listed Telegram document over grammers 0.12
  with eight MTProto sender pools (512 KiB chunks, resumable `.part` + state file, SHA-256
  verification, global FloodWait backoff, no secrets in logs or manifests). The app keeps the
  task in the normal list and queue, with Pause, Resume, Delete and per-task speed limit.
  Credentials are stored as a keychain-backed setting (`telegram_accounts`), never in a
  manifest or the item list. Optional `proxy` feature adds SOCKS5 support; Android deep links
  for the `tgdl` scheme are registered in the manifest.
