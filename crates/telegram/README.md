# mdm-telegram

Telegram downloads for Mister Download Manager, kept in their own crate so the app hooks stay
small and upstream merges remain simple.

## What it does

- 8 independent `grammers` 0.12 sender pools (one TCP connection each), all sharing the bot's
  authorization key; 512 KiB `upload.getFile` chunks with one in-flight request per connection.
- Resume from `<output>.mdm.json` + `<output>.mdm.part`: chunks are marked complete only after
  their bytes are written; the state is saved atomically every 500 ms and on pause/failure/end.
  A state whose manifest fingerprint, size, SHA-256 or part length does not match is ignored.
- SHA-256 of the assembled file is verified before the `.part` is renamed to the final name;
  the state file is removed after success. A hash mismatch removes the part and state.
- Telegram `FLOOD_WAIT` (RPC 420 / FLOOD*) pauses every connection until the wait expires;
  ordinary RPC/transport errors retry with exponential backoff; permanent document/auth errors
  fail the task immediately.
- Credentials are held in memory only. `StoredCredential`/`AuthKey` Debug output is always
  redacted; the app stores them with its keychain (`sealed`) settings mechanism.
- `proxy` is an optional feature (`grammers-client/proxy` + `critical-section/std`) adding
  `socks5://host:port` support; the default build has no proxy dependencies.

## Manifest (`*.tgmanifest.json`)

No credentials. `version` is 1.

```json
{
  "version": 1,
  "name": "file.bin",
  "size": 268435456,
  "sha256": "…64 hex…",
  "parts": [
    {
      "dc_id": 5,
      "document_id": 0,
      "access_hash": 0,
      "file_reference_hex": "…",
      "file_size": 1900000000,
      "start": 0,
      "length": 67108864,
      "source": "tg://channel/…/message/…"
    }
  ]
}
```

`start` must be 4096-aligned, `start + length <= file_size`, part lengths must add up to
`size`, and `name` must be a plain file name without path separators or control characters.
`Manifest::fingerprint()` hashes the size, SHA-256 and part ranges so a stale resume state is
never applied to changed parts.

## Credential JSON (app settings secret, never in a manifest or log)

```json
{"api_id": 12345, "auth_key": "512 hex digits", "dc_id": 5, "ip": "149.154.167.50", "port": 443}
```

`auth_key_hex` is accepted as an alias of `auth_key`. An existing bot session is reused; no
phone/code login is performed.

## App entry points

- `tgdl://download?manifest=<base64url JSON>`
- `tgdl://download?path=<percent-encoded local manifest path>`
- `tgdl://manifest/<base64url JSON>`
- a local `*.tgmanifest.json` / `*.tgmanifest` / `*.tgdl.json` path passed as a command-line/OS
  open argument, or `tgdl://…` in the same position.

The app keeps the parsed manifest in `Item.telegram` (saved in `downloads.json`), maps the
crate's `Stats` to the normal `Snapshot` (same task list, queue, progress, Pause/Resume/Delete),
and uses `mdm_engine::naming::part_path` / `state::state_path` so existing deletion cleanup works.
The Settings secret is stored under keychain key `telegram/<id>` like a debrid account. Only a
manual SOCKS5 proxy (`proxy_mode == Socks5`) is passed to the crate; other app proxy modes are
not translated yet.

## Acceptance runner

```sh
cargo run -p mdm-telegram --features proxy --example tgdl_fetch -- \
  --credential bot.json --manifest file.tgmanifest.json --output out.bin \
  --connections 8 --proxy socks5://127.0.0.1:17890 [--pause-after-secs 8]
```

Run once with `--pause-after-secs` to stop cleanly (Paused), then again with the same
arguments to resume; the final SHA-256 must match the manifest's `sha256`.
