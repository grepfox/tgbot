# AGENTS.md

Guidance for AI agents working on this repository: a personal Telegram bot written in
Rust (teloxide 0.17, tokio) that runs in Docker on the owner's home server. See
`README.md` for user-facing setup.

## Layout

| Path | What it is |
| --- | --- |
| `src/main.rs` | Startup: config, Bot API choice (local vs cloud), command list, dispatcher, SIGTERM shutdown |
| `src/config.rs` | `Config`: `credentials.json` values, falling back to env vars; detects the local Bot API at `localhost:8081` |
| `src/state.rs` | `AppState` (config, mirror task map, queue, shared `reqwest` client) and `MirrorTask` |
| `src/utils.rs` | Shared helpers: `escape_html`, `fmt_bytes`/`fmt_speed`/`fmt_eta`, `parse_command`/`command_sender`, `no_preview`, `safe_edit_message`/`send_edit`, `attachment`/`download_telegram_file`, `zip_path`, `InTopic` |
| `src/handlers/mod.rs` | Routes `/commands` and callback queries (by data prefix) to handlers |
| `src/handlers/*.rs` | One file per feature (table below) |
| `Dockerfile`, `docker-compose.yml` | The only way the bot is built and run in production |
| `setup_local_bot_api.sh` | Starts the local Telegram Bot API server (2 GB uploads instead of 50 MB) |

| Command / trigger | Handler | Notes |
| --- | --- | --- |
| `/start`, `/help` | `help.rs` | Keep the help text in sync when adding or changing commands |
| `/status` | `status.rs` | |
| `/paste` | `paste.rs` | Posts to `paste.grepfox.online` |
| `/source_tracker` | `tracker.rs` | GitHub commit search for LineageOS and YAAP; callbacks `track_*` |
| `/mirror` | `mirror.rs` | URL, Google Drive or Telegram file → Google Drive via aria2c and rclone; callbacks `cancel_*` |
| `/oos` | `oos.rs` | OnePlus/OPPO/realme OTA lookup and link resolving; callbacks `oos:*` |
| `/tdl` | `tdl.rs` | Per-user to-do list stored in `tdl_data.json` |
| `/nowplaying` | `nowplaying.rs` | Owner only (`OWNER_USERNAME`); Last.fm |
| `/neofetch` | `neofetch.rs` | Runs the host's `fastfetch` through `chroot /host` |
| X/Twitter, Instagram, YouTube links | `social.rs` | Auto-download; vxtwitter/fxtwitter, cobalt, `yt-dlp` |

New commands need three edits: a `match` arm in `handlers/mod.rs`, a `BotCommand` in
`main.rs`, and a line in `help.rs`. New callback buttons need a unique data prefix
routed in `handle_callback_query`. A menu sent as a reply to its command (see `/oos`)
can only be pressed by the person who sent the command: the router checks this with
`utils::command_sender` before any callback handler runs.

## Conventions

- **Replies in forum topics:** chain `.in_topic(msg)` (trait `utils::InTopic`) on every
  `send_message`/`send_*` that answers a message, or the reply lands in the wrong topic.
- **Formatting:** use `ParseMode::Html` and pass every dynamic string through
  `escape_html`. Disable link previews with `.link_preview_options(utils::no_preview())`
  when a message contains download links.
- **Editing status messages:** use `utils::safe_edit_message`, which ignores Telegram's
  "message is not modified" error. For edits that need other options (link previews),
  build the request and pass it to `utils::send_edit`, which does the same. Editing text without `reply_markup` removes the
  inline keyboard, so pass the keyboard again to keep buttons.
- **Callback data** is limited to 64 bytes; Telegram rejects the whole keyboard if any
  button exceeds it. Use short prefixes and IDs, not long names.
- **HTTP:** reuse `state.http_client` (browser user agent, 300 s timeout) and set a
  per-request `.timeout(...)` for anything a user waits on.
- **External processes:** use `tokio::process::Command`. Read every stream you set to
  `Stdio::piped()`, or set it to `Stdio::null()` (see the rclone pitfall below).
- Commit messages are short and lower-case, prefixed with the area when there is one:
  `mirror: ...`, `oos: ...`, `docker: ...`.

## Mirror pipeline (`mirror.rs`)

`/mirror` creates a `MirrorTask` in `state.tasks` and queues its ID. Four workers
(`MAX_WORKERS`) run `process_mirror`, which downloads into `downloads/<task_id>/` with
aria2c (or rclone for Drive sources), then hands the result to `upload_and_finish`:
optional zip, upload with `run_rclone` to `drive:tgbot/` (`DRIVE_DIR`, `DRIVE_FLAGS`),
then `generate_link_and_finish` edits the status message with Drive links
(`drive_link_keyboard`, also used by `social.rs`). The worker deletes the task folder
when `process_mirror` returns, whatever the outcome. aria2c and rclone both run
through `run_with_progress`, which edits the progress message at most every ~4 s and
stores the PID in `task.pid` so Cancel can kill it.

Pitfalls learned the hard way:

- rclone with `--use-json-log` writes its logs and `--stats` lines to **stderr**.
  Progress must be read from stderr; an unread piped stderr fills up (about 64 KB) and
  rclone blocks on its next log write, stalling the upload forever.
- Debian's packaged rclone is too old (bookworm has 1.60) and kept restarting a 31 GB
  Drive upload from scratch. The Dockerfile installs the current upstream build; don't
  switch back to the apt package.
- rclone saves refreshed OAuth tokens by renaming files in its config folder, so
  Compose mounts all of `~/.config/rclone`, not `rclone.conf` alone.
- Tasks are in memory only. Restarting the bot loses running and queued mirrors and
  leaves their `downloads/<task_id>/` folders behind.

## `/oos` (`oos.rs`)

Builds come from Daniel Springer's public catalog
(`https://roms.danielspringer.at/api/ota.php`, override with `OTA_CATALOG_URL`), cached
for 5 minutes as the API asks. Only OnePlus ("OP …" in the catalog), OPPO and realme
are kept. Catalog links are OPLUS `downloadCheck` URLs: they return a 302 to a signed
CDN link only when requested with the header `userId: oplus-ota|16002018`. Signed links
carry `x-oss-expires` (about 30 minutes after resolving), shown as the link's validity.
`/mirror` resolves these links itself via `oos::needs_resolving`/`resolve_ota_url`.

## Configuration and secrets

`credentials.json` (`TG_TOKEN`, `OWNER_USERNAME`, `LASTFM_API_KEY`, `LASTFM_USERNAME`),
`cookies.txt`, `ytmusic_headers.json` and `tdl_data.json` are gitignored and hold
secrets or user data: never print, commit or send them anywhere. Optional env vars:
`OTA_CATALOG_URL`, `HOST_HOME`, `HOST_ROOT` (host filesystem mount for `/neofetch`, default `/host`). The repo folder is mounted into the container at
`/app`, so these files and `downloads/` are shared with the running bot.

## Build, run and verify

- The host has no Rust or C toolchain. Build through Docker, which compiles the code in
  the `rust:bookworm` stage: `docker compose build`. A clean build is the compile check;
  there is no test suite.
- `docker compose up -d` deploys the new image. **This restarts the bot**: check that
  no mirror is running first (`ps` for `aria2c`/`rclone`, or ask), since restarts kill
  them. Shutdown is graceful on SIGTERM (Compose allows 30 s) so Telegram doesn't
  redeliver handled messages.
- Logs: `docker logs tgbot`. The bot uses the local Bot API server at
  `http://localhost:8081` when it is reachable at startup.
- Test changes by using the bot in Telegram: run the command and check replies, button
  flows and edits. For `/mirror`, try a small URL and confirm the status message goes
  through download, upload and the final Drive link.
