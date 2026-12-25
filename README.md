# library-organizer

Lightweight Windows daemon written in Rust (~2-4 MB RAM, 0% CPU at rest) that pulls lossless music deliveries from a local server (The Beast / The Courier) over Tailscale/LAN, verifies every file via streaming SHA-256 against `_ready.json`, and organizes the library atomically on disk.

This v2 daemon replaces the legacy Python/CustomTkinter GUI script (`script.py`) with a single self-contained native binary, zero async runtime overhead, SQLite idempotency, and hardened path/metadata handling.

## Architecture

- **Synchronous, zero-runtime footprint**: Uses `ureq` (with `rustls`) for outbound HTTPS/HTTP calls, `tiny_http` for the local `/wake` and `/health` listener, `lofty` for native ALAC/M4A, FLAC, MP3, and WAV metadata parsing, `sha2` for streaming integrity checks, and bundled `rusqlite` for idempotent job state.
- **Event-driven with fallback polling**: Performs a sync immediately at startup, sleeps on a `Condvar` (0% CPU) until woken instantaneously by `POST /wake`, and falls back to `poll_interval_secs` (default 300s).
- **Security & integrity**:
  - Constant-time Bearer token validation on `POST /wake`.
  - Strict `rel_path` and `job_id` validation blocking path traversal (`..`), drive letters, absolute roots, NUL bytes, symlinks, and Windows reserved device names.
  - Streaming SHA-256 and exact byte-size verification in `staging_dir/<job_id>` before organizing; `POST /ack` is never sent if any check fails.
  - Refuses wildcard bind addresses (`0.0.0.0` / `::`) for `wake_bind_addr`.

## Organization Rules

Destination layout:

```text
<organized_dir>/<Year>/<Artist>/<ReleaseType>/<Album>/<filename>
```

- **Supported audio extensions**: `.m4a`, `.flac`, `.mp3`, `.wav` (case-insensitive, single recursive pass).
- **Metadata precedence**: Uses `album_artist` (`aART` / `ALBUMARTIST` / `TPE2`) if present, falling back to `artist`. Tracks missing both artist and album are routed to `untagged_dir`.
- **Release type classification**:
  - `Singles`: `track_total == 1` (from MP4 `trkn`, Vorbis `TRACKTOTAL`/`TOTALTRACKS`, or ID3 `N/M`) or album name contains `"- single"` (case-insensitive).
  - `EPs`: album name matches the strict boundary regex `(?i)(?:^|[\s\-\(\[])ep(?:$|[\s\.\)\]])` (prevents false positives on words such as "Episode", "Epoch", or "Step.").
  - `Álbumes`: default fallback (configurable via `albums_dir_name` in `config.toml`).
- **Windows-safe directory names**: Replaces `<>:"/\|?*` and control characters with `_`, trims trailing dots/spaces, and prefixes reserved Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`).
- **Full-folder companion extras**: Processes all audio tracks inside an album subfolder first, computes the majority organized album directory, and only then moves companion files (`cover.jpg`, `booklet.pdf`, etc.) to that folder.
- **Atomic & idempotent moves**: Uses `rename` on the same volume (with copy + SHA-256 verify + atomic temp rename + remove fallback across volumes). Identical SHA-256 collisions delete the staged copy without creating duplicates; differing content uses deterministic `_v2`, `_v3` suffixes with a warning log.

## HTTP Contract (The Courier)

Local daemon endpoints (bound to `wake_bind_addr`):

- `GET /health` -> `200 OK` JSON `{"status":"ok"}`
- `POST /wake` (requires `Authorization: Bearer <lan_token>`) -> `202 Accepted` JSON `{"status":"accepted"}` (or `401 Unauthorized`), waking the worker thread immediately without blocking the HTTP response.

Outbound endpoints consumed at `beast_base_url` (all with `Authorization: Bearer <lan_token>`):

- `GET /handoff/pending` -> `{"jobs": ["<job_id>", ...]}`
- `GET /handoff/jobs/<job_id>/manifest` -> `_ready.json` (`schema_version: 1`)
- `GET /handoff/jobs/<job_id>/files/<rel_path>` -> binary file stream
- `POST /handoff/jobs/<job_id>/ack` -> `{"job_id": "...", "organized_count": N, "untagged_count": M, "status": "delivered"}`

## Configuration

Copy `config.example.toml` to `config.toml` (gitignored) and adjust values for your machine:

```toml
beast_base_url = "http://100.64.0.10:8787"
lan_token = "replace-with-a-long-random-shared-secret"
wake_bind_addr = "100.64.0.20:8788"
staging_dir = "E:\\Media\\Music\\_Staging"
organized_dir = "E:\\Media\\Music\\Organizada"
untagged_dir = "E:\\Media\\Music\\Sin tags"
state_db_path = "E:\\Media\\Music\\_State\\state.db"
poll_interval_secs = 300
http_timeout_secs = 60
```

Keep `staging_dir` and `organized_dir` on the same filesystem volume so moves complete atomically via `rename`.

## Build (Release)

Prerequisites: Rust stable toolchain (`rustup`, MSVC build tools on Windows).

```powershell
cargo test
cargo build --release
```

The release binary is generated at:

```text
target\release\library-organizer.exe
```

## CLI Usage

```powershell
# Resident daemon mode
.\library-organizer.exe daemon --config "C:\Path\To\config.toml"

# Process pending jobs once and exit (useful for smoke tests)
.\library-organizer.exe run-once --config "C:\Path\To\config.toml"

# Verify and organize a local folder containing _ready.json
.\library-organizer.exe run-once --config "C:\Path\To\config.toml" --local-dir "E:\Media\Music\_Staging\smoke-job"

# Manual orphan rescue for covers/PDFs (never runs automatically inside the daemon)
.\library-organizer.exe rescue --source "E:\Media\Music\_Orphans" --dest "E:\Media\Music\Organizada" --dry-run
.\library-organizer.exe rescue --source "E:\Media\Music\_Orphans" --dest "E:\Media\Music\Organizada"
```

## Running on Windows (Task Scheduler, At Log On, Hidden)

Register the daemon as a user-session scheduled task instead of a Windows Service in Session 0. Running at user log-on preserves access to user-level drives, Tailscale connectivity, and local permissions while keeping the process completely hidden with no console window.

1. Copy `target\release\library-organizer.exe` and your `config.toml` to a stable folder (for example, `C:\Tools\library-organizer\`).
2. Create a minimal VBScript or use Task Scheduler's **Hidden** flag with `wscript.exe` (or run directly via `Register-ScheduledTask` in a non-interactive user session).

Example PowerShell registration (run in an elevated or user PowerShell terminal, replacing paths with your local installation directory):

```powershell
$ExePath = "C:\Tools\library-organizer\library-organizer.exe"
$ConfigPath = "C:\Tools\library-organizer\config.toml"
$WorkDir = "C:\Tools\library-organizer"

$Action = New-ScheduledTaskAction `
    -Execute $ExePath `
    -Argument "daemon --config `"$ConfigPath`"" `
    -WorkingDirectory $WorkDir

$Trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME

$Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit (New-TimeSpan -Seconds 0) `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -Hidden

$Principal = New-ScheduledTaskPrincipal `
    -UserId $env:USERNAME `
    -LogonType Interactive `
    -RunLevel Limited

Register-ScheduledTask `
    -TaskName "LibraryOrganizerDaemon" `
    -Action $Action `
    -Trigger $Trigger `
    -Settings $Settings `
    -Principal $Principal `
    -Description "Syncs, verifies (SHA-256), and organizes lossless music deliveries"
```

Note on hiding the console window completely on Windows 10/11:
- Setting `-Hidden` hides the task in Task Scheduler UI. To also avoid a visible console window in an interactive logon session, either wrap the launch in a 1-line `launcher.vbs`:
  ```vbscript
  CreateObject("WScript.Shell").Run """C:\Tools\library-organizer\library-organizer.exe"" daemon --config ""C:\Tools\library-organizer\config.toml""", 0, False
  ```
  and set `-Execute "wscript.exe"` with `-Argument "`"C:\Tools\library-organizer\launcher.vbs`""`, or configure the task with **Run whether user is logged on or not** (which runs non-interactively without a console window, still under your user account rather than LocalSystem).

Verify the daemon is healthy after starting the task:

```powershell
Start-ScheduledTask -TaskName "LibraryOrganizerDaemon"
Invoke-RestMethod -Uri "http://100.64.0.20:8788/health"
```

Logs rotate daily inside `<state_db_path parent>\logs\library-organizer.log.*` (or the configured `log_dir`).

## License

GNU General Public License v3.0. See [LICENSE](LICENSE).
