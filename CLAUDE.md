# CLAUDE.md

This file provides guidance to Claude Code when working with this repository.

## Project

Jorja Clipper is a cross-platform desktop app built with **Tauri 2** (Rust backend) and **Svelte 5** (TypeScript frontend). It provides instant sports highlight extraction: press a hotkey during video playback to save a lossless clip using FFmpeg stream-copy, with configurable pre/post buffers.

## Commands

```bash
# Install dependencies
npm install

# Setup static FFmpeg sidecar binaries (required before building releases)
./setup-ffmpeg.sh --clean

# Run the app in development mode (or `cargo tauri dev` if installed globally)
npm run tauri dev

# Build a release bundle (run setup-ffmpeg.sh first)
npm run tauri build

# Run Rust checks and tests
cd src-tauri && cargo fmt -- --check
cd src-tauri && cargo clippy --all-targets -- -D warnings
cd src-tauri && cargo test

# Run frontend type checks (automatically runs `svelte-kit sync` first)
npm run check
```

## Architecture

```
src-tauri/
  ├── src/
  │   ├── main.rs          — entry point, Tauri Builder, command registration
  │   ├── lib.rs           — library crate module exports
  │   ├── controller.rs    — Controller: orchestrates Clipper, Converter, Settings, Storage
  │   ├── clipper.rs       — Clipper: runs ffmpeg -c copy via tokio::process
  │   ├── converter.rs     — Converter: converts non-web video formats to MP4 with progress tracking
  │   ├── commands.rs      — #[tauri::command] handlers + testable *_logic functions
  │   ├── settings.rs      — Settings: JSON config (<config_dir>/config.json via dirs::config_dir())
  │   ├── storage.rs       — Storage: SQLite via rusqlite (bundled) for clip history
  │   ├── video_server.rs  — Local HTTP server (127.0.0.1) for range-request video streaming
  │   ├── cleanup.rs       — Background cleanup task for stale converted MP4 cache files
  │   ├── util.rs          — Binary path resolution (sidecar + system PATH + macOS Homebrew fallback)
  │   └── error.rs         — AppError enum with thiserror
  └── tests/
      └── integration_tests.rs — Rust workflow integration tests

src/
  ├── app.html             — Tauri / SvelteKit entry HTML
  ├── app.d.ts             — SvelteKit global App namespace type declarations
  ├── routes/+page.svelte  — main UI page
  └── lib/
      ├── api.ts           — invoke() wrappers for Tauri commands
      ├── stores/          — Svelte stores for app state
      ├── components/      — Svelte components
      └── types.ts         — shared TypeScript types
```

**Data flow:** Frontend calls `invoke('command_name', args)` → Tauri routes to `commands.rs` → `Controller` (shared state via `Arc<tokio::sync::Mutex<Controller>>`) delegates to `Clipper`, `Converter`, or `Storage`.

**Video playback:** Uses the HTML5 `<video>` element backed by the local HTTP server (`VideoServer` on `127.0.0.1`) across all platforms for reliable range-request seeking; Tauri's `asset://` protocol is disabled. Web-compatible formats (MP4, WebM, Ogg, OGV, M4V) stream directly. Non-web formats (MKV, AVI, TS, MOV) are converted to MP4 using FFmpeg with real-time progress tracking, cached in `<config_dir>/clips/`, and cleaned up after 7 days.

**FFmpeg sidecar:** FFmpeg and ffprobe static binaries are placed in `src-tauri/binaries/` and bundled via `"resources": ["binaries/*"]` in `src-tauri/tauri.conf.json` (see `setup-ffmpeg.sh` and `docs/FFMPEG_SIDECAR.md`). The `util` module resolves binary paths: sidecar first, then system PATH with macOS Homebrew fallback.

## Configuration

The base `<config_dir>` is resolved via `dirs::config_dir()/jorja-clipper`:
- **macOS:** `~/Library/Application Support/jorja-clipper/`
- **Linux:** `~/.config/jorja-clipper/` (or `$XDG_CONFIG_HOME/jorja-clipper/`)
- **Windows:** `%APPDATA%\jorja-clipper\`

Files inside `<config_dir>`:
- **Settings:** `config.json`
- **Clip database:** `clips.db`
- **Converted video cache:** `clips/` (auto-cleaned after 7 days)

## Platform Notes

**FFmpeg is bundled as a sidecar binary** — users don't need to install it separately. Run `./setup-ffmpeg.sh --clean` (or `--clean --macos-universal` for macOS Universal bundles) before building release packages.

**Development requirements:**
- **Rust:** 1.74+ (current stable recommended)
- **Node.js:** 20+
- **FFmpeg:** Required on `PATH` for development mode and running Rust tests
- **Linux:** Requires Tauri system deps for building (`libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libsoup-3.0-dev`, `libjavascriptcoregtk-4.1-dev`, `libayatana-appindicator3-dev`)

**Runtime behavior:**
- App uses bundled FFmpeg sidecar if available
- Falls back to system PATH if sidecar not found (useful during development)
- On macOS, also checks Homebrew paths (`/opt/homebrew/bin`, `/usr/local/bin`)

## Testing & CI

- **Rust tests:** `cd src-tauri && cargo test` — unit tests in `src-tauri/src/*.rs` and integration tests in `src-tauri/tests/integration_tests.rs` (includes real FFmpeg tests).
- **Rust lints:** `cd src-tauri && cargo fmt -- --check` and `cd src-tauri && cargo clippy --all-targets -- -D warnings`.
- **Frontend check:** `npm run check` runs `svelte-kit sync && svelte-check --tsconfig ./tsconfig.json`.
- **CI/CD:** GitHub Actions runs frontend checks, Rust formatting, Clippy (`--all-targets`), `cargo test`, and release builds across Linux, macOS, and Windows (`.github/workflows/ci.yml`), plus tag-gated preflight verification and multi-platform release builds (`.github/workflows/release.yml`).
