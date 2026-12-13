# Jorja Clipper

Cross-platform desktop app for instant sports highlight extraction.

## Features

- **Instant clipping**: Press a hotkey during video playback to save a lossless clip
- **Configurable buffers**: Set pre/post buffers for perfect highlight timing
- **Stream copy**: Uses FFmpeg `-c copy` for instant, lossless clipping
- **Format conversion**: Automatically converts MKV/AVI/TS/MOV to MP4 with progress tracking
- **Bundled FFmpeg**: No need to install FFmpeg separately - it's included in the app
- **Cross-platform**: Works on macOS, Windows, and Linux with identical behavior
- **Native video controls**: HTML5 video player with play/pause, seek, volume, and fullscreen

## Tech Stack

- **Backend**: Rust (Tauri 2.0)
- **Frontend**: Svelte 5 + TypeScript
- **Video**: HTML5 `<video>` element streamed via local HTTP `VideoServer` (`127.0.0.1`)
- **Conversion**: FFmpeg (stream copy with transcode fallback)
- **Clipping**: FFmpeg (subprocess)
- **Storage**: SQLite

## Installation

### For Users

Download the installer for your platform from the [releases page](https://github.com/cortexuvula/jorja-clipper/releases):

- **macOS**: `.dmg` installer (Universal: Apple Silicon & Intel)
- **Windows**: `.msi` or `.exe` installer
- **Linux**: `.AppImage`, `.deb`, or `.rpm` package

FFmpeg is bundled with the app. The Linux AppImage also includes the GStreamer
plugins used by WebKit for audio and video playback.

### For Developers

#### Prerequisites

- Rust (1.74+; current stable recommended)
- Node.js (24; the version used by CI)
- FFmpeg (for development mode and running Rust tests)

**Install FFmpeg (development only):**

- **macOS:** `brew install ffmpeg`
- **Windows:** Download from https://ffmpeg.org/download.html or `choco install ffmpeg`
- **Linux:**
  - Ubuntu/Debian: `sudo apt install ffmpeg`
  - Fedora: `sudo dnf install ffmpeg`
  - Arch: `sudo pacman -S ffmpeg`

#### Linux Dependencies

On Ubuntu/Debian, install the Tauri system dependencies:

```bash
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev libayatana-appindicator3-dev
```

AppImage builds also require the playback plugins that will be bundled with the
application:

```bash
sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-gl \
  gstreamer1.0-pulseaudio gstreamer1.0-alsa gstreamer1.0-tools
```

The FFmpeg sidecars perform clipping and conversion; WebKit uses GStreamer to
play the resulting files. Both are needed in the AppImage. See
[Tauri's multimedia packaging guidance](https://v2.tauri.app/distribute/appimage/#multimedia-support-via-gstreamer).

#### Setup

```bash
npm install
```

#### Run Development Server

```bash
npm run tauri dev
```

#### Build Release

```bash
# Download static FFmpeg sidecar binaries for your platform
./setup-ffmpeg.sh --clean

# For macOS Universal builds (Apple Silicon + Intel), download both architectures:
./setup-ffmpeg.sh --clean --macos-universal

# Build release packages
npm run tauri build
```

Linux releases run [the AppImage media check](scripts/verify-appimage-media.sh)
before uploading installers. It checks the extracted bundle's playback plugins
and decodes an H.264/AAC sample using those plugins.

## Usage

1. Click "Open" or press `O` to load a video
2. Press `Space` to play/pause
3. Press `C` to save a clip at current position
4. Use arrow keys to seek (±5s, or ±1s with Shift)

For tiled windows and display scaling on Omarchy Linux, see the
[Hyprland guide](docs/LINUX_HYPRLAND.md).

## Architecture

The app follows a three-layer architecture:

1. **Rust Backend**: Business logic, FFmpeg integration, video format conversion, local HTTP video streaming
2. **Tauri IPC**: Type-safe command interface
3. **Svelte Frontend**: UI rendering, HTML5 video playback, user input

Video playback uses the HTML5 `<video>` element backed by a local HTTP server (`VideoServer` on `127.0.0.1`) across all platforms for reliable range-request seeking. MP4, M4V, WebM, Ogg, and OGV stream directly when their video and audio codecs are compatible. Files with unsupported codecs, as well as other containers (MKV, AVI, TS, MOV), are automatically converted to MP4 using FFmpeg, with real-time progress tracking. Converted files are cached for faster re-opening and pruned automatically after 7 days.

## FFmpeg Sidecar

FFmpeg and ffprobe are bundled as sidecar executables in release builds, so users don't need to install FFmpeg separately.

**How it works:**
- Run `./setup-ffmpeg.sh --clean` to download static platform-specific FFmpeg binaries (or `--clean --macos-universal` for macOS Universal bundles)
- Binaries are placed in `src-tauri/binaries/` with target-triple suffixes and bundled via `tauri.conf.json` (`"resources": ["binaries/*"]`)
- At runtime, the app uses bundled binaries if available, falling back to system PATH
- On macOS, also checks Homebrew paths (`/opt/homebrew/bin`, `/usr/local/bin`) for development convenience
- See [docs/FFMPEG_SIDECAR.md](docs/FFMPEG_SIDECAR.md) for checksum pinning and troubleshooting details

**Supported platforms:**
- macOS (`aarch64` Apple Silicon and `x86_64` Intel)
- Windows (`x86_64`)
- Linux (`x86_64` and `aarch64`)

## Supported Video Formats

**Direct playback when the codecs are compatible:**
- MP4, M4V
- WebM
- Ogg, OGV

**Automatic conversion to MP4:**
- MKV
- AVI
- TS
- MOV

Files in a direct-playback container also undergo conversion if their codecs are unsupported (for example, MPEG-4 Part 2 video in an MP4 file). Conversion uses stream copy (fast, lossless) when possible, falling back to transcode (slower, high quality) when needed.

## License

MIT
