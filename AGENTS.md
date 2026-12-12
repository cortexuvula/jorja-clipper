# AGENTS.md

## Project

Jorja Clipper — cross-platform desktop app (Tauri 2 + Svelte 5 + TypeScript). Instant sports highlight extraction via hotkey, using FFmpeg stream-copy with configurable pre/post buffers.

## Commands

```bash
npm install                                      # install all deps
./setup-ffmpeg.sh --clean                        # download static FFmpeg sidecar binaries for current platform
./setup-ffmpeg.sh --clean --macos-universal      # download both native arm64 & x86_64 macOS binaries
npm run tauri dev                                # run app in dev mode (or `cargo tauri dev` if installed globally)
npm run tauri build                              # release bundle (run setup-ffmpeg.sh first)

# Rust
cd src-tauri && cargo test                                              # all Rust unit + integration tests
cd src-tauri && cargo test -- test_get_clips_logic_empty                # single test
cd src-tauri && cargo fmt -- --check                                    # formatting check
cd src-tauri && cargo clippy --all-targets -- -D warnings               # clippy lint (treat warnings as errors)

# Frontend
npm run check                                    # runs `svelte-kit sync && svelte-check --tsconfig ./tsconfig.json`
```

## Architecture

```
src-tauri/
  src/
    main.rs          — entry point, Tauri Builder, command registration, tokio::sync::Mutex
    lib.rs           — library crate exports (enables integration tests)
    controller.rs    — Controller struct + update_settings/validation, get_clips (stale-file cleanup)
    commands.rs      — #[tauri::command] + *_logic functions separated for testability
    clipper.rs       — FFmpeg clip extraction via tokio::process
    converter.rs     — non-web-format → MP4 conversion + ffprobe duration
    settings.rs      — JSON config (<config_dir>/config.json via dirs::config_dir())
    storage.rs       — SQLite via rusqlite (bundled feature), Clip + ClipStore
    video_server.rs  — local HTTP server on 127.0.0.1 for range-request video streaming (all platforms)
    cleanup.rs       — background task to prune stale converted MP4 files
    util.rs          — binary path resolution + sidecar init + app_config_dir()
    error.rs         — AppError enum (thiserror)
  tests/
    integration_tests.rs — end-to-end Rust workflow integration tests

src/
  app.html              — Tauri / SvelteKit entry HTML
  app.d.ts              — SvelteKit global App namespace type declarations
  routes/+page.svelte   — main UI page
  lib/
    api.ts              — invoke() wrappers matching commands.rs
    types.ts            — shared TypeScript types
    components/         — Svelte 5 components
    stores/             — Svelte 5 stores
```

**Data flow:** Frontend calls `invoke('command_name', args)` → Tauri routes to `commands.rs` → `Controller` (shared via `Arc<tokio::sync::Mutex<Controller>>`) delegates to `Clipper`, `Converter`, `Storage`.

**Lock discipline (critical):** Both commands `open_video` and `save_clip` use 3-phase patterns:
1. Acquire lock briefly, compute what's needed, drop lock
2. Do slow work (FFmpeg conversion/clipping) without any lock held
3. Re-acquire lock, update state

## Tests

- Unit tests live inline as `#[cfg(test)] mod tests` in `src-tauri/src/*.rs`, and integration tests live in `src-tauri/tests/integration_tests.rs`.
- Many tests create real video files using FFmpeg (`Command::new("ffmpeg")`). If FFmpeg isn't available on `PATH`, those tests will fail.
- Frontend has no unit test framework — `npm run check` runs `svelte-kit sync && svelte-check` for TypeScript/Svelte validation.
- CI (`.github/workflows/ci.yml`) runs `npm run check`, `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and release compilation across Linux, macOS, and Windows.

## Video playback

- All platforms stream video into the HTML5 `<video>` element via the local HTTP server (`VideoServer` on `127.0.0.1`) for consistent HTTP range-request seeking; Tauri's `asset://` protocol is disabled.
- Web-compatible formats (MP4, WebM, Ogg, OGV, M4V) stream directly without conversion.
- Non-web formats (MKV, AVI, TS, MOV) are converted to MP4 via FFmpeg before playback, cached in `<config_dir>/clips/`, and cleaned up after 7 days.

## Configuration

The base `<config_dir>` is resolved via `dirs::config_dir()/jorja-clipper`:
- **macOS:** `~/Library/Application Support/jorja-clipper/`
- **Linux:** `~/.config/jorja-clipper/` (or `$XDG_CONFIG_HOME/jorja-clipper/`)
- **Windows:** `%APPDATA%\jorja-clipper\`

| Path | Purpose |
|---|---|
| `<config_dir>/config.json` | Settings (buffers, clip key, output_dir, theme) |
| `<config_dir>/clips.db` | SQLite clip history |
| `<config_dir>/clips/` | Converted MP4 cache (auto-cleaned after 7 days) |

## FFmpeg sidecar

Binaries live in `src-tauri/binaries/` with target-triple suffixes (e.g. `ffmpeg-aarch64-apple-darwin`) and are bundled via `"resources": ["binaries/*"]` in `src-tauri/tauri.conf.json`. Resolution order: sidecar → system PATH → macOS Homebrew fallback (`/opt/homebrew/bin`, `/usr/local/bin`).

`setup-ffmpeg.sh` downloads static binaries by default (never symlinking host binaries unless `--dev-symlink` is explicitly passed) and supports `--clean`, `--macos-universal` (both native `arm64` and `x86_64`), `--all`, `--force`, and `--require-checksums`.

## Settings validation

- `buffer_before` / `buffer_after`: 0.0–60.0 seconds
- `clip_key`: must be exactly one character
- `output_dir`: must exist and be writable if specified; empty string normalizes to `None`
