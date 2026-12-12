# FFmpeg Sidecar Integration

This document describes how FFmpeg and ffprobe are bundled as sidecar binaries with Jorja Clipper.

## Overview

FFmpeg and ffprobe are bundled as standalone static executables in release builds, eliminating the need for end users to install FFmpeg separately.

## How It Works

### Development Mode

In development, the app falls back to system FFmpeg if sidecar binaries are not present:
- Checks system `PATH`
- On macOS, also checks Homebrew paths (`/opt/homebrew/bin/`, `/usr/local/bin/`)

### Release Mode

In release builds, the app uses bundled sidecar binaries:
- Static binaries are downloaded by `./setup-ffmpeg.sh`
- Placed in `src-tauri/binaries/` with target-triple suffixes
- Bundled by Tauri via `"resources": ["binaries/*"]` in `src-tauri/tauri.conf.json`
- At runtime, `util::init_sidecar_paths()` resolves `<resource_dir>/binaries/<binary>-<target-triple>` and `util::resolve_binary()` returns the sidecar path

> **Why `"resources": ["binaries/*"]` instead of `externalBin`?**
> `src-tauri/src/util.rs` resolves bundled binaries from `app.path().resource_dir()/binaries/`, and keeping `resources` avoids requiring downloaded binaries on disk just to run `cargo test` in local development. Always pass `--clean` to `./setup-ffmpeg.sh` before building a release so binaries from other platforms are not bundled into the installer.

## Setup

### For Developers & Release Builds

```bash
# Download static binaries for your current platform (cleans other targets first)
./setup-ffmpeg.sh --clean

# Download BOTH native arm64 and x86_64 macOS static binaries (for universal .dmg builds)
./setup-ffmpeg.sh --clean --macos-universal

# Download static binaries for all supported platforms
./setup-ffmpeg.sh --all

# Force re-download even if static binaries already exist
./setup-ffmpeg.sh --clean --force

# Enforce pinned SHA-256 verification (fails if any FFMPEG_SHA256_* digest is unset)
./setup-ffmpeg.sh --clean --require-checksums

# Opt-in local dev only: symlink host ffmpeg/ffprobe (NEVER use for release builds)
./setup-ffmpeg.sh --dev-symlink
```

By default, `./setup-ffmpeg.sh` **never** creates symlinks to host Homebrew/apt binaries — it always downloads standalone static builds so release bundles are self-contained and codesign cleanly.

### For Users

No setup required — FFmpeg and ffprobe are bundled with the app.

## Platform Support

| Platform | Binary Names | Source | Arch Verification |
|---|---|---|---|
| macOS (Apple Silicon) | `ffmpeg-aarch64-apple-darwin`, `ffprobe-aarch64-apple-darwin` | `ffmpeg.martin-riedl.de` (native ARM64) | Verified `Mach-O` + `arm64` via `file` |
| macOS (Intel) | `ffmpeg-x86_64-apple-darwin`, `ffprobe-x86_64-apple-darwin` | `evermeet.cx` (x86_64) | Verified `Mach-O` + `x86_64` via `file` |
| Windows (x86_64) | `ffmpeg-x86_64-pc-windows-msvc.exe`, `ffprobe-x86_64-pc-windows-msvc.exe` | `gyan.dev` | — |
| Linux (x86_64) | `ffmpeg-x86_64-unknown-linux-gnu`, `ffprobe-x86_64-unknown-linux-gnu` | `johnvansickle.com` | — |
| Linux (aarch64) | `ffmpeg-aarch64-unknown-linux-gnu`, `ffprobe-aarch64-unknown-linux-gnu` | `johnvansickle.com` | — |

## Implementation Details

### Path Resolution (`src-tauri/src/util.rs`)

```rust
pub fn resolve_binary(name: &str) -> PathBuf {
    // 1. Check bundled sidecar path (initialized at startup from resource_dir/binaries/)
    if let Some(sidecar_path) = get_sidecar_path(name) {
        if sidecar_path.is_file() {
            return sidecar_path;
        }
    }

    // 2. Fallback to system PATH (and macOS Homebrew paths)
    // ...
}
```

### Initialization (`src-tauri/src/main.rs`)

```rust
fn main() {
    tauri::Builder::default()
        .setup(|app| {
            util::init_sidecar_paths(app.handle());
            Ok(())
        })
        // ...
}
```

### Configuration (`src-tauri/tauri.conf.json`)

```json
{
  "bundle": {
    "resources": [
      "binaries/*"
    ]
  }
}
```

## Updating & Pinning FFmpeg Versions / SHA-256 Checksums

`setup-ffmpeg.sh` downloads over HTTPS (`curl -fsSL --proto '=https' --tlsv1.2`) and supports SHA-256 verification via `FFMPEG_SHA256_*` variables (set directly in `setup-ffmpeg.sh` or passed via environment variables):

- `FFMPEG_SHA256_MACOS_ARM64_FFMPEG`
- `FFMPEG_SHA256_MACOS_ARM64_FFPROBE`
- `FFMPEG_SHA256_MACOS_X86_64_FFMPEG`
- `FFMPEG_SHA256_MACOS_X86_64_FFPROBE`
- `FFMPEG_SHA256_LINUX_X86_64`
- `FFMPEG_SHA256_LINUX_ARM64`
- `FFMPEG_SHA256_WINDOWS_X86_64`

To pin an exact release:
1. Update `FFMPEG_VERSION_PIN` and the versioned archive URLs in `setup-ffmpeg.sh`.
2. Run `./setup-ffmpeg.sh --force` (which prints the computed SHA-256 for each downloaded archive) or compute digests with `shasum -a 256` / `sha256sum`.
3. Record those digests in the `FFMPEG_SHA256_*` variables in `setup-ffmpeg.sh`.
4. Run `./setup-ffmpeg.sh --clean --force --require-checksums` to verify.
5. Rebuild release packages with `npm run tauri build`.

## Troubleshooting

### "FFmpeg not found" in Development

Install FFmpeg on your system:
```bash
# macOS
brew install ffmpeg

# Ubuntu/Debian
sudo apt install ffmpeg

# Windows
choco install ffmpeg
```

### Sidecar Not Found in Release Build

1. Run `./setup-ffmpeg.sh --clean` (or `./setup-ffmpeg.sh --clean --macos-universal` on macOS) before building
2. Verify static binaries (not symlinks) exist in `src-tauri/binaries/`
3. Verify `src-tauri/tauri.conf.json` includes `"resources": ["binaries/*"]`
4. Rebuild with `npm run tauri build`

### Permission Denied on macOS/Linux

Ensure binaries are executable:
```bash
chmod +x src-tauri/binaries/ffmpeg-* src-tauri/binaries/ffprobe-*
```
