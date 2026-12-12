# Test Suite Overview

## Summary

The Rust backend test suite contains **256 tests** (**249** inline unit tests across 10 source modules + **7** integration tests in `src-tauri/tests/integration_tests.rs`). The frontend does not currently have a unit test framework and is validated via TypeScript/Svelte static analysis (`npm run check`).

### Key Architecture Milestones

- **`commands.rs` `*_logic` extraction (complete):** All Tauri command business logic is separated into testable `*_logic` functions (`open_video_logic`, `save_clip_logic`, `delete_clip_logic`, `get_clips_logic`, `get_settings_logic`, `save_settings_logic`, etc.) tested independently of the Tauri event loop.
- **Real FFmpeg tests (active):** `clipper.rs`, `converter.rs`, and `commands.rs` generate synthetic test videos with `ffmpeg` and exercise real stream-copy, transcode fallback, duration probing, and clipping paths.
- **CI integration (active):** `.github/workflows/ci.yml` runs `npm run check`, `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` on Linux, macOS, and Windows. `.github/workflows/release.yml` runs a preflight `verify` job before building release installers.

## Test Inventory by File

| File | Tests | Scope |
|---|---|---|
| `src-tauri/src/converter.rs` | 44 | Format compatibility, output paths, progress parsing, FFmpeg conversion & `ffprobe` duration |
| `src-tauri/src/commands.rs` | 34 | `*_logic` command handlers (`open_video`, `save_clip`, `delete_clip`, settings, clips, state transitions) |
| `src-tauri/src/clipper.rs` | 30 | Time/buffer calculations, clip numbering, FFmpeg stream-copy & transcode fallback |
| `src-tauri/src/util.rs` | 25 | Binary resolution (sidecar, PATH, macOS Homebrew), sidecar naming, config dir resolution |
| `src-tauri/src/controller.rs` | 23 | Orchestration, settings validation, stale clip pruning |
| `src-tauri/src/settings.rs` | 21 | Settings defaults, JSON serialization/deserialization, persistence roundtrips, theme handling |
| `src-tauri/src/storage.rs` | 21 | SQLite CRUD operations, datetime parsing, ordering, concurrent access |
| `src-tauri/src/video_server.rs` | 21 | Local HTTP streaming server, byte range requests, `HEAD`, MIME types, error responses |
| `src-tauri/src/error.rs` | 16 | `AppError` variants, display formatting, `From` conversions |
| `src-tauri/src/cleanup.rs` | 14 | Cache pruning by age, filename filtering, directory scanning |
| `src-tauri/tests/integration_tests.rs` | 7 | Multi-component controller, storage, settings, and video server workflow tests |
| `src-tauri/src/lib.rs` / `src-tauri/src/main.rs` | 0 | Module exports and Tauri runtime bootstrap |
| **Total** | **256** | **249 unit + 7 integration** |

## What Remains Outside Unit Tests

1. **Thin `#[tauri::command]` wrappers & `main.rs` bootstrap:** Launching a Tauri event loop / WebView requires a GUI session and main-thread event loop. Business logic is tested via the `*_logic` functions instead.
2. **Frontend runtime / UI tests:** Svelte components (`VideoPlayer.svelte`, `SettingsDialog.svelte`, `+page.svelte`) are currently verified with `svelte-check` (`npm run check`) rather than a browser/DOM test runner (e.g., Vitest / Playwright).

## Running Tests & Checks

```bash
# Run all Rust unit + integration tests (requires ffmpeg and ffprobe on PATH)
cd src-tauri && cargo test

# Run integration tests only
cd src-tauri && cargo test --test integration_tests

# Run tests for a specific module
cd src-tauri && cargo test controller
cd src-tauri && cargo test commands
cd src-tauri && cargo test converter
cd src-tauri && cargo test video_server

# Formatting & Clippy lints (including test targets)
cd src-tauri && cargo fmt -- --check
cd src-tauri && cargo clippy --all-targets -- -D warnings

# Frontend type & template check
npm run check
```

### Measuring Line Coverage Locally

Line coverage is not hard-coded in this file so it cannot drift out of date. Measure it directly on demand with `cargo-llvm-cov` or `cargo-tarpaulin`:

```bash
# Using cargo-llvm-cov (cross-platform: macOS, Linux, Windows)
cd src-tauri && cargo llvm-cov --summary-only

# Using cargo-tarpaulin (Linux)
cd src-tauri && cargo tarpaulin --out Stdout
```
