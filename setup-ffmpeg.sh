#!/usr/bin/env bash
# Setup script to download static FFmpeg/FFprobe binaries for sidecar bundling.
# Run this before building release packages.
#
# Usage:
#   ./setup-ffmpeg.sh                     # Download static binaries for current platform
#   ./setup-ffmpeg.sh --clean             # Remove existing target binaries first
#   ./setup-ffmpeg.sh --macos-universal   # Download BOTH native arm64 & x86_64 macOS builds
#   ./setup-ffmpeg.sh --all               # Download static binaries for all supported platforms
#   ./setup-ffmpeg.sh --force             # Re-download even if static binaries already exist
#   ./setup-ffmpeg.sh --dev-symlink       # Opt-in: symlink system ffmpeg/ffprobe (local dev ONLY)
#   ./setup-ffmpeg.sh --require-checksums # Fail unless SHA-256 checksums are pinned/provided
#   ./setup-ffmpeg.sh --help              # Show this help message

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARIES_DIR="$SCRIPT_DIR/src-tauri/binaries"
TEMP_DIR=""

trap 'if [ -n "${TEMP_DIR:-}" ]; then rm -rf "${TEMP_DIR:-}"; fi' EXIT

# ---------------------------------------------------------------------------
# Pinned release URLs & SHA-256 checksum manifest
# ---------------------------------------------------------------------------
# To pin an exact upstream FFmpeg release and enforce integrity verification:
#   1. Update FFMPEG_VERSION_PIN and the versioned archive URLs below.
#   2. Download once (or compute with `shasum -a 256 <archive>` / `sha256sum <archive>`).
#   3. Populate the corresponding FFMPEG_SHA256_* variables below (or pass them via env).
#   4. Pass --require-checksums in CI/release builds to fail on missing hashes.
#
# Note: When a FFMPEG_SHA256_* value is set, verification is always strictly enforced.
FFMPEG_VERSION_PIN="${FFMPEG_VERSION_PIN:-9.1}"

FFMPEG_MACOS_ARM64_URL="${FFMPEG_MACOS_ARM64_URL:-https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffmpeg.zip}"
FFPROBE_MACOS_ARM64_URL="${FFPROBE_MACOS_ARM64_URL:-https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffprobe.zip}"
FFMPEG_MACOS_X86_64_URL="${FFMPEG_MACOS_X86_64_URL:-https://ffmpeg.martin-riedl.de/download/macos/amd64/1795212433_9.1/ffmpeg.zip}"
FFPROBE_MACOS_X86_64_URL="${FFPROBE_MACOS_X86_64_URL:-https://ffmpeg.martin-riedl.de/download/macos/amd64/1795212433_9.1/ffprobe.zip}"
FFMPEG_LINUX_X86_64_URL="${FFMPEG_LINUX_X86_64_URL:-https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-linux64-gpl-9.1.tar.xz}"
FFMPEG_LINUX_ARM64_URL="${FFMPEG_LINUX_ARM64_URL:-https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-linuxarm64-gpl-9.1.tar.xz}"
FFMPEG_WINDOWS_X86_64_URL="${FFMPEG_WINDOWS_X86_64_URL:-https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-win64-gpl-9.1.zip}"

# Pinned SHA-256 digests (64 lowercase hex chars). Override via env if changing URLs.
FFMPEG_SHA256_MACOS_ARM64_FFMPEG="${FFMPEG_SHA256_MACOS_ARM64_FFMPEG:-1f66e9a690a7f1c9e60b012379f8869c11818d1797f45b21dbb2f2564ba61ae1}"
FFMPEG_SHA256_MACOS_ARM64_FFPROBE="${FFMPEG_SHA256_MACOS_ARM64_FFPROBE:-6ef2df5f575042923a28537ab37adf936f28bf3e7b85de23a1447ed447ec1dbd}"
FFMPEG_SHA256_MACOS_X86_64_FFMPEG="${FFMPEG_SHA256_MACOS_X86_64_FFMPEG:-35b3d82cccc2c1d644d49d15f5e57eb913a08ef68f798042c90eecec62c51f1e}"
FFMPEG_SHA256_MACOS_X86_64_FFPROBE="${FFMPEG_SHA256_MACOS_X86_64_FFPROBE:-41ca7b7cba7992e33f1da3f1bf54db8ec103a4d387b1bfac3162062e8b1074ad}"
FFMPEG_SHA256_LINUX_X86_64="${FFMPEG_SHA256_LINUX_X86_64:-1baa4ab43583a6c9882e7c7e61ed3bf16f8f09254c9a4265d616c30fe1fdf173}"
FFMPEG_SHA256_LINUX_ARM64="${FFMPEG_SHA256_LINUX_ARM64:-4d1269102e02fc809d6564c8c914b955e8210c7cda4a0ae6abaa8601a6388c0f}"
FFMPEG_SHA256_WINDOWS_X86_64="${FFMPEG_SHA256_WINDOWS_X86_64:-9eed0a1d7afe36f2ecb44c03104a545c62ef87cc017f7d862ea18bffe0204a14}"

usage() {
    cat <<'EOF'
Usage: ./setup-ffmpeg.sh [OPTIONS]

Downloads static FFmpeg and FFprobe sidecar binaries into src-tauri/binaries/.
Never symlinks system binaries unless --dev-symlink is explicitly passed.

Options:
  --clean              Remove existing ffmpeg-*/ffprobe-* binaries before downloading
  --macos-universal    Download BOTH native aarch64-apple-darwin and x86_64-apple-darwin builds
  --all                Download static binaries for all supported platforms
  --force              Re-download even if static binaries already exist
  --dev-symlink        Opt-in local dev mode: symlink system ffmpeg/ffprobe (never for releases)
  --require-checksums  Fail if any downloaded archive has no pinned FFMPEG_SHA256_* digest
  -h, --help           Show this help message and exit
EOF
}

DOWNLOAD_ALL=false
MACOS_UNIVERSAL=false
FORCE_DOWNLOAD=false
CLEAN_BINARIES=false
DEV_SYMLINK=false
REQUIRE_CHECKSUMS=false

for arg in "$@"; do
    case "$arg" in
        --all)
            DOWNLOAD_ALL=true
            ;;
        --macos-universal)
            MACOS_UNIVERSAL=true
            ;;
        --force)
            FORCE_DOWNLOAD=true
            ;;
        --clean)
            CLEAN_BINARIES=true
            ;;
        --dev-symlink)
            DEV_SYMLINK=true
            ;;
        --require-checksums)
            REQUIRE_CHECKSUMS=true
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: Unknown option: $arg" >&2
            echo "" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [ "$DEV_SYMLINK" = true ] && { [ "$DOWNLOAD_ALL" = true ] || [ "$MACOS_UNIVERSAL" = true ]; }; then
    echo "Error: --dev-symlink cannot be combined with --all or --macos-universal" >&2
    exit 1
fi

if [ "$DOWNLOAD_ALL" = true ] && [ "$MACOS_UNIVERSAL" = true ]; then
    echo "Error: --all already includes both macOS architectures; omit --macos-universal" >&2
    exit 1
fi

mkdir -p "$BINARIES_DIR"

clean_binaries() {
    echo "Cleaning existing binaries in $BINARIES_DIR..."
    find "$BINARIES_DIR" -maxdepth 1 \( -name 'ffmpeg-*' -o -name 'ffprobe-*' \) -delete
}

download_file() {
    local url="$1"
    local dest="$2"
    curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 30 --retry 3 --retry-delay 5 --retry-all-errors "$url" -o "$dest"
}

compute_sha256() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print tolower($1)}'
    else
        echo "Error: neither sha256sum nor shasum is available for SHA-256 verification" >&2
        return 1
    fi
}

verify_sha256() {
    local file="$1"
    local expected="$2"
    local label="$3"
    local env_var="$4"

    local actual
    actual="$(compute_sha256 "$file")"

    if [ -n "$expected" ]; then
        local expected_lower
        expected_lower="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"
        if [ "$actual" != "$expected_lower" ]; then
            echo "✗ SHA-256 mismatch for $label!" >&2
            echo "  Expected: $expected_lower" >&2
            echo "  Actual:   $actual" >&2
            return 1
        fi
        echo "✓ SHA-256 verified for $label ($actual)"
    elif [ "$REQUIRE_CHECKSUMS" = true ]; then
        echo "✗ Error: --require-checksums set, but $env_var is not configured for $label." >&2
        echo "  Computed SHA-256: $actual" >&2
        echo "  Pin $env_var in setup-ffmpeg.sh or pass it via the environment." >&2
        return 1
    else
        echo "[warn] No pinned SHA-256 configured for $label ($env_var is empty)."
        echo "       Actual SHA-256: $actual"
    fi
}

verify_macos_arch() {
    local binary_path="$1"
    local expected_arch="$2"

    if ! command -v file >/dev/null 2>&1; then
        echo "[warn] 'file' command unavailable; skipping Mach-O architecture check for $binary_path"
        return 0
    fi

    local file_info
    file_info="$(file -b "$binary_path")"
    case "$expected_arch" in
        arm64)
            if [[ "$file_info" != *"Mach-O"* ]] || [[ "$file_info" != *"arm64"* ]]; then
                echo "✗ Error: Expected native macOS arm64 Mach-O binary at $binary_path, got: $file_info" >&2
                rm -f "$binary_path"
                return 1
            fi
            ;;
        x86_64)
            if [[ "$file_info" != *"Mach-O"* ]] || [[ "$file_info" != *"x86_64"* ]]; then
                echo "✗ Error: Expected macOS x86_64 Mach-O binary at $binary_path, got: $file_info" >&2
                rm -f "$binary_path"
                return 1
            fi
            ;;
        *)
            echo "✗ Error: Unsupported expected macOS architecture: $expected_arch" >&2
            return 1
            ;;
    esac
    echo "✓ Verified Mach-O architecture ($expected_arch): $binary_path"
}

extract_zip() {
    local archive="$1"
    local dest="$2"
    if command -v unzip >/dev/null 2>&1; then
        unzip -q "$archive" -d "$dest"
    elif command -v 7z >/dev/null 2>&1; then
        7z x -y -o"$dest" "$archive" >/dev/null
    elif command -v powershell.exe >/dev/null 2>&1; then
        local win_archive="$archive" win_dest="$dest"
        if command -v cygpath >/dev/null 2>&1; then
            win_archive="$(cygpath -w "$archive")"
            win_dest="$(cygpath -w "$dest")"
        fi
        powershell.exe -NoProfile -Command "Expand-Archive -LiteralPath '$win_archive' -DestinationPath '$win_dest' -Force"
    elif command -v python3 >/dev/null 2>&1; then
        python3 -m zipfile -e "$archive" "$dest"
    else
        echo "✗ Error: No zip extraction tool found (need unzip, 7z, powershell.exe, or python3)" >&2
        return 1
    fi
}

find_extracted_binary() {
    local search_dir="$1"
    local binary_name="$2"
    local found
    found="$(find "$search_dir" -type f -name "$binary_name" | head -n 1)"
    if [ -z "$found" ] || [ ! -f "$found" ]; then
        echo "✗ Error: Could not locate extracted binary '$binary_name' in $search_dir" >&2
        return 1
    fi
    printf '%s\n' "$found"
}

is_static_pair_present() {
    local ffmpeg_bin="$1"
    local ffprobe_bin="$2"
    [ -f "$ffmpeg_bin" ] && [ ! -L "$ffmpeg_bin" ] && [ -f "$ffprobe_bin" ] && [ ! -L "$ffprobe_bin" ]
}

download_macos() {
    local arch="$1"
    local suffix expected_arch ffmpeg_url ffprobe_url ffmpeg_sha ffprobe_sha ffmpeg_env ffprobe_env source_label

    case "$arch" in
        arm64|aarch64)
            suffix="aarch64-apple-darwin"
            expected_arch="arm64"
            ffmpeg_url="$FFMPEG_MACOS_ARM64_URL"
            ffprobe_url="$FFPROBE_MACOS_ARM64_URL"
            ffmpeg_sha="$FFMPEG_SHA256_MACOS_ARM64_FFMPEG"
            ffprobe_sha="$FFMPEG_SHA256_MACOS_ARM64_FFPROBE"
            ffmpeg_env="FFMPEG_SHA256_MACOS_ARM64_FFMPEG"
            ffprobe_env="FFMPEG_SHA256_MACOS_ARM64_FFPROBE"
            source_label="ffmpeg.martin-riedl.de (native arm64)"
            ;;
        x86_64|amd64)
            suffix="x86_64-apple-darwin"
            expected_arch="x86_64"
            ffmpeg_url="$FFMPEG_MACOS_X86_64_URL"
            ffprobe_url="$FFPROBE_MACOS_X86_64_URL"
            ffmpeg_sha="$FFMPEG_SHA256_MACOS_X86_64_FFMPEG"
            ffprobe_sha="$FFMPEG_SHA256_MACOS_X86_64_FFPROBE"
            ffmpeg_env="FFMPEG_SHA256_MACOS_X86_64_FFMPEG"
            ffprobe_env="FFMPEG_SHA256_MACOS_X86_64_FFPROBE"
            source_label="ffmpeg.martin-riedl.de (x86_64)"
            ;;
        *)
            echo "✗ Error: Unsupported macOS architecture: $arch" >&2
            return 1
            ;;
    esac

    local dest_ffmpeg="$BINARIES_DIR/ffmpeg-$suffix"
    local dest_ffprobe="$BINARIES_DIR/ffprobe-$suffix"

    if is_static_pair_present "$dest_ffmpeg" "$dest_ffprobe"; then
        if [ "$FORCE_DOWNLOAD" = true ]; then
            echo "Re-downloading macOS $expected_arch binaries (--force)..."
        else
            echo "✓ Static macOS $expected_arch binaries already exist, skipping download"
            return 0
        fi
    else
        echo "Downloading macOS $expected_arch binaries from $source_label (pin: $FFMPEG_VERSION_PIN)..."
    fi

    TEMP_DIR="$(mktemp -d)"
    mkdir -p "$TEMP_DIR/ffmpeg-extract" "$TEMP_DIR/ffprobe-extract"

    download_file "$ffmpeg_url" "$TEMP_DIR/ffmpeg.zip"
    verify_sha256 "$TEMP_DIR/ffmpeg.zip" "$ffmpeg_sha" "macOS $expected_arch ffmpeg" "$ffmpeg_env"
    extract_zip "$TEMP_DIR/ffmpeg.zip" "$TEMP_DIR/ffmpeg-extract"
    local extracted_ffmpeg
    extracted_ffmpeg="$(find_extracted_binary "$TEMP_DIR/ffmpeg-extract" "ffmpeg")"
    rm -f "$dest_ffmpeg"
    mv "$extracted_ffmpeg" "$dest_ffmpeg"
    chmod +x "$dest_ffmpeg"
    verify_macos_arch "$dest_ffmpeg" "$expected_arch"

    download_file "$ffprobe_url" "$TEMP_DIR/ffprobe.zip"
    verify_sha256 "$TEMP_DIR/ffprobe.zip" "$ffprobe_sha" "macOS $expected_arch ffprobe" "$ffprobe_env"
    extract_zip "$TEMP_DIR/ffprobe.zip" "$TEMP_DIR/ffprobe-extract"
    local extracted_ffprobe
    extracted_ffprobe="$(find_extracted_binary "$TEMP_DIR/ffprobe-extract" "ffprobe")"
    rm -f "$dest_ffprobe"
    mv "$extracted_ffprobe" "$dest_ffprobe"
    chmod +x "$dest_ffprobe"
    verify_macos_arch "$dest_ffprobe" "$expected_arch"

    rm -rf "$TEMP_DIR"
    TEMP_DIR=""
    echo "✓ macOS $expected_arch binaries installed"
}

download_linux() {
    local arch="$1"
    local suffix url sha env_var arch_label

    case "$arch" in
        x86_64|amd64)
            suffix="x86_64-unknown-linux-gnu"
            url="$FFMPEG_LINUX_X86_64_URL"
            sha="$FFMPEG_SHA256_LINUX_X86_64"
            env_var="FFMPEG_SHA256_LINUX_X86_64"
            arch_label="x86_64"
            ;;
        aarch64|arm64)
            suffix="aarch64-unknown-linux-gnu"
            url="$FFMPEG_LINUX_ARM64_URL"
            sha="$FFMPEG_SHA256_LINUX_ARM64"
            env_var="FFMPEG_SHA256_LINUX_ARM64"
            arch_label="aarch64"
            ;;
        *)
            echo "✗ Error: Unsupported Linux architecture: $arch" >&2
            return 1
            ;;
    esac

    local dest_ffmpeg="$BINARIES_DIR/ffmpeg-$suffix"
    local dest_ffprobe="$BINARIES_DIR/ffprobe-$suffix"

    if is_static_pair_present "$dest_ffmpeg" "$dest_ffprobe"; then
        if [ "$FORCE_DOWNLOAD" = true ]; then
            echo "Re-downloading Linux $arch_label binaries (--force)..."
        else
            echo "✓ Static Linux $arch_label binaries already exist, skipping download"
            return 0
        fi
    else
        echo "Downloading Linux $arch_label static binaries from BtbN/FFmpeg-Builds (pin: $FFMPEG_VERSION_PIN)..."
    fi

    TEMP_DIR="$(mktemp -d)"
    mkdir -p "$TEMP_DIR/extract"

    download_file "$url" "$TEMP_DIR/ffmpeg.tar.xz"
    verify_sha256 "$TEMP_DIR/ffmpeg.tar.xz" "$sha" "Linux $arch_label ffmpeg archive" "$env_var"
    tar xf "$TEMP_DIR/ffmpeg.tar.xz" -C "$TEMP_DIR/extract"

    local extracted_ffmpeg extracted_ffprobe
    extracted_ffmpeg="$(find_extracted_binary "$TEMP_DIR/extract" "ffmpeg")"
    extracted_ffprobe="$(find_extracted_binary "$TEMP_DIR/extract" "ffprobe")"

    rm -f "$dest_ffmpeg" "$dest_ffprobe"
    mv "$extracted_ffmpeg" "$dest_ffmpeg"
    mv "$extracted_ffprobe" "$dest_ffprobe"
    chmod +x "$dest_ffmpeg" "$dest_ffprobe"

    rm -rf "$TEMP_DIR"
    TEMP_DIR=""
    echo "✓ Linux $arch_label binaries installed"
}

download_windows() {
    local suffix="x86_64-pc-windows-msvc"
    local dest_ffmpeg="$BINARIES_DIR/ffmpeg-$suffix.exe"
    local dest_ffprobe="$BINARIES_DIR/ffprobe-$suffix.exe"

    if is_static_pair_present "$dest_ffmpeg" "$dest_ffprobe"; then
        if [ "$FORCE_DOWNLOAD" = true ]; then
            echo "Re-downloading Windows x86_64 binaries (--force)..."
        else
            echo "✓ Static Windows x86_64 binaries already exist, skipping download"
            return 0
        fi
    else
        echo "Downloading Windows x86_64 binaries from BtbN/FFmpeg-Builds (pin: $FFMPEG_VERSION_PIN)..."
    fi

    TEMP_DIR="$(mktemp -d)"
    mkdir -p "$TEMP_DIR/extract"

    download_file "$FFMPEG_WINDOWS_X86_64_URL" "$TEMP_DIR/ffmpeg.zip"
    verify_sha256 "$TEMP_DIR/ffmpeg.zip" "$FFMPEG_SHA256_WINDOWS_X86_64" "Windows x86_64 ffmpeg archive" "FFMPEG_SHA256_WINDOWS_X86_64"
    extract_zip "$TEMP_DIR/ffmpeg.zip" "$TEMP_DIR/extract"

    local extracted_ffmpeg extracted_ffprobe
    extracted_ffmpeg="$(find_extracted_binary "$TEMP_DIR/extract" "ffmpeg.exe")"
    extracted_ffprobe="$(find_extracted_binary "$TEMP_DIR/extract" "ffprobe.exe")"

    rm -f "$dest_ffmpeg" "$dest_ffprobe"
    mv "$extracted_ffmpeg" "$dest_ffmpeg"
    mv "$extracted_ffprobe" "$dest_ffprobe"

    rm -rf "$TEMP_DIR"
    TEMP_DIR=""
    echo "✓ Windows x86_64 binaries installed"
}

setup_dev_symlink() {
    local os arch suffix
    os="$(uname -s)"
    arch="$(uname -m)"

    if ! command -v ffmpeg >/dev/null 2>&1 || ! command -v ffprobe >/dev/null 2>&1; then
        echo "✗ Error: --dev-symlink requires both 'ffmpeg' and 'ffprobe' on PATH" >&2
        return 1
    fi

    case "$os" in
        Darwin)
            case "$arch" in
                arm64|aarch64) suffix="aarch64-apple-darwin" ;;
                x86_64|amd64)  suffix="x86_64-apple-darwin" ;;
                *)
                    echo "✗ Error: Unsupported macOS architecture: $arch" >&2
                    return 1
                    ;;
            esac
            ;;
        Linux)
            case "$arch" in
                x86_64|amd64)  suffix="x86_64-unknown-linux-gnu" ;;
                aarch64|arm64) suffix="aarch64-unknown-linux-gnu" ;;
                *)
                    echo "✗ Error: Unsupported Linux architecture: $arch" >&2
                    return 1
                    ;;
            esac
            ;;
        *)
            echo "✗ Error: --dev-symlink is only supported on macOS and Linux (detected: $os)" >&2
            return 1
            ;;
    esac

    local dest_ffmpeg="$BINARIES_DIR/ffmpeg-$suffix"
    local dest_ffprobe="$BINARIES_DIR/ffprobe-$suffix"

    if [ -e "$dest_ffmpeg" ] && [ -e "$dest_ffprobe" ] && [ "$FORCE_DOWNLOAD" != true ]; then
        echo "✓ Both ffmpeg-$suffix and ffprobe-$suffix already exist, skipping symlink creation"
        return 0
    fi

    local sys_ffmpeg sys_ffprobe
    sys_ffmpeg="$(command -v ffmpeg)"
    sys_ffprobe="$(command -v ffprobe)"

    echo "[warn] Creating development symlinks to host binaries (DO NOT ship in release bundles):"
    echo "       $dest_ffmpeg -> $sys_ffmpeg"
    echo "       $dest_ffprobe -> $sys_ffprobe"
    ln -sf "$sys_ffmpeg" "$dest_ffmpeg"
    ln -sf "$sys_ffprobe" "$dest_ffprobe"
    echo "✓ Development symlinks created"
}

setup_current_platform() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Darwin)
            download_macos "$arch"
            ;;
        Linux)
            download_linux "$arch"
            ;;
        MINGW*|MSYS*|CYGWIN*)
            download_windows
            ;;
        *)
            echo "✗ Error: Unsupported platform: $os" >&2
            exit 1
            ;;
    esac
}

if [ "$CLEAN_BINARIES" = true ]; then
    clean_binaries
fi

if [ "$DEV_SYMLINK" = true ]; then
    echo "Setting up development symlinks for FFmpeg sidecar binaries..."
    setup_dev_symlink
elif [ "$DOWNLOAD_ALL" = true ]; then
    echo "Setting up static FFmpeg sidecar binaries for ALL platforms..."
    download_macos "arm64"
    download_macos "x86_64"
    download_linux "x86_64"
    download_linux "aarch64"
    download_windows
elif [ "$MACOS_UNIVERSAL" = true ]; then
    echo "Setting up static FFmpeg sidecar binaries for macOS Universal (arm64 + x86_64)..."
    download_macos "arm64"
    download_macos "x86_64"
else
    echo "Setting up static FFmpeg sidecar binaries for current platform..."
    setup_current_platform
fi

echo ""
echo "✓ FFmpeg sidecar binaries ready in $BINARIES_DIR:"
ls -lh "$BINARIES_DIR"
echo ""
if [ "$DEV_SYMLINK" = true ]; then
    echo "Ready for local development. Run './setup-ffmpeg.sh --clean --force' before building releases."
elif [ "$DOWNLOAD_ALL" = true ]; then
    echo "Ready for cross-platform builds (use --clean per target before packaging to avoid bundling other OS binaries)."
else
    echo "You can now build release packages with: npm run tauri build"
fi
