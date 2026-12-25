# library-organizer

Lightweight Windows daemon and system tray GUI written in Rust that pulls lossless music deliveries from a local server (The Beast / The Courier) over Tailscale/LAN, verifies every file via streaming SHA-256 against `_ready.json`, and organizes the library atomically on disk.

This project provides two native binaries sharing 100% of the core daemon, verification, and organization engine (`src/lib.rs`):

- **`library-organizer.exe`** — Headless CLI for resident daemon mode, one-shot/local smoke runs, and manual orphan rescue.
- **`library-organizer-tray.exe`** — Native Windows system tray GUI (`tray-icon` + `muda` + `eframe`/`egui`) with zero console window, single-instance guard, on-demand Mythic Signal 02 control panel, live bounded logs, native Windows Toast notifications, and per-user Windows autostart (`HKCU\...\Run`).

## Architecture

- **Synchronous, zero-runtime footprint**: Uses `ureq` (with `rustls`) for outbound HTTPS/HTTP calls, `tiny_http` for the local `/wake` and `/health` listener, `lofty` for native ALAC/M4A, FLAC, MP3, and WAV metadata parsing, `sha2` for streaming integrity checks, and bundled `rusqlite` for idempotent job state.
- **Event-driven with fallback polling**: Performs a sync immediately at startup, sleeps on a `Condvar` (0% CPU) until woken instantaneously by `POST /wake`, and falls back to `poll_interval_secs` (default 300s).
- **Tailscale-tolerant startup**: If binding `wake_bind_addr` fails at Windows log-on because the Tailscale IP is not yet assigned (`WSAEADDRNOTAVAIL` / `os error 10049`), the daemon does not crash—it enters `WaitingForNetwork`, retries every 5 seconds with gentle backoff until the interface comes up, and remains strictly fail-closed (never falls back to `0.0.0.0` or `::`).
- **Security & integrity**:
  - Constant-time Bearer token validation on `POST /wake`.
  - Strict `rel_path` and `job_id` validation blocking path traversal (`..`), drive letters, absolute roots, NUL bytes, symlinks, and Windows reserved device names.
  - Streaming SHA-256 and exact byte-size verification in `staging_dir/<job_id>` before organizing; `POST /ack` is never sent if any check fails.
  - Refuses wildcard bind addresses (`0.0.0.0` / `::`) for `wake_bind_addr`.
  - Never exposes `lan_token` in clear in the GUI or logs.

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
notifications_enabled = true
```

Keep `staging_dir` and `organized_dir` on the same filesystem volume so moves complete atomically via `rename`.

### Automatic `config.toml` resolution (`library-organizer-tray.exe`)

When launched without `--config`, `library-organizer-tray.exe` searches for `config.toml` in order:

1. Explicit `--config <path>` CLI argument (if provided).
2. `config.toml` in the same folder as `library-organizer-tray.exe`.
3. `%APPDATA%\CERBERONI\library-organizer\config.toml`.

## Build (Release)

Prerequisites: Rust stable toolchain (`rustup`, MSVC or MinGW-w64 UCRT build tools on Windows).

```powershell
cargo test
cargo build --release
```

Both release binaries are generated at:

```text
target\release\library-organizer.exe
target\release\library-organizer-tray.exe
```

## Windows Tray GUI Usage (`library-organizer-tray.exe`)

1. Copy `target\release\library-organizer-tray.exe` and your `config.toml` to a stable folder (for example, `C:\Tools\library-organizer\`), or store `config.toml` at `%APPDATA%\CERBERONI\library-organizer\config.toml`.
2. Double-click `library-organizer-tray.exe` (or run `.\library-organizer-tray.exe --config "C:\Path\To\config.toml"`).
   - Starts with no console window and its panel hidden in the Windows system tray.
   - Single-instance guard prevents two processes from competing for port 8788; launching a second time brings the existing panel to the foreground and exits cleanly.

### Tray Icon States

The embedded icon reflects live daemon state (no external `.ico` files required):

- **Amber / Slate**: Waiting for Tailscale/network (`WSAEADDRNOTAVAIL` retry), disconnected from The Beast, or paused.
- **Green**: Active and idle (0% CPU).
- **Cyan**: Synchronizing, downloading, SHA-256 verifying, or organizing a delivery.
- **Red**: Last cycle failed (e.g., SHA-256 mismatch, token rejected 401, or bind error).

### Tray Context Menu & On-Demand Panel

- **Left-click / Double-click** on the tray icon (or **Abrir panel** in the right-click menu) opens the compact Mythic Signal 02 control panel (`640x460`).
- Clicking the window **X** button hides the panel back to the tray without stopping the daemon.
- Right-click menu actions:
  - Read-only status line (`Estado: ...`)
  - **Abrir panel**
  - **Sincronizar ahora** (triggers immediate poll against `/handoff/pending`)
  - **Pausar / Reanudar sincronizacion automatica**
  - **Abrir carpeta Organizada** (opens `organized_dir` in Windows Explorer)
  - **Abrir config.toml** (opens configuration in your default editor)
  - **Iniciar con Windows** (checkbox toggling per-user autostart)
  - **Salir** (orderly daemon shutdown and immediate release of `wake_bind_addr`)
- Inside the panel:
  - **Resumen**: Beast + Wake Server connection badges, active transfer/SHA-256 progress card, and recent delivery history with direct folder links.
  - **Logs**: Bounded in-memory live log viewer (last 300 lines) with **Copiar logs**.
  - **Ajustes**: Active paths, intervals, `lan_token` hidden, **Iniciar con Windows** toggle, and **Recargar config.toml**.

### Native Windows Toast Notifications

- Fires a clean Windows Toast when a delivery finishes SHA-256 verification, organization, and `POST /ack`.
- Fires a deduplicated warning Toast on persistent errors (such as SHA-256 mismatch or HTTP 401) without spamming on every poll.
- Enabled by default; set `notifications_enabled = false` in `config.toml` to silence notifications.

### Automatic Startup on Windows (Per-User, No Admin Required)

Enable **Iniciar con Windows** directly from the tray menu or the **Ajustes** tab. This writes or removes the user-level Registry entry:

```text
HKCU\Software\Microsoft\Windows\CurrentVersion\Run
Value: CERBERONI_LibraryOrganizerTray
```

pointing to the current `library-organizer-tray.exe` path (and preserving `--config <path>` if launched with one). No administrator privileges or Task Scheduler wrapper scripts are needed.

## CLI Usage (`library-organizer.exe`)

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

## Headless Task Scheduler Option (CLI Only)

If you prefer running the headless CLI binary (`library-organizer.exe`) without the tray GUI, register a user-session scheduled task at log-on:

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

Verify the daemon is healthy after starting:

```powershell
Invoke-RestMethod -Uri "http://100.64.0.20:8788/health"
```

Logs rotate daily inside `<state_db_path parent>\logs\library-organizer.log.*` (or the configured `log_dir`).

## License

GNU General Public License v3.0. See [LICENSE](LICENSE).
