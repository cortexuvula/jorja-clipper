#!/usr/bin/env bash
# Validate the media runtime inside the shipped AppImage, without using host plugins.
# An extracted AppDir is also accepted for local inspection.
set -euo pipefail

fail() {
    printf 'AppImage media verification failed: %s\n' "$*" >&2
    exit 1
}

if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
    printf 'Usage: %s APPIMAGE_OR_APPDIR [FFMPEG]\n' "$0"
    exit 0
fi
[[ $# -ge 1 && $# -le 2 ]] || fail "Usage: $0 APPIMAGE_OR_APPDIR [FFMPEG]"

media_input="$1"
media_tmp="$(mktemp -d "${TMPDIR:-/tmp}/jorja-appimage-media.XXXXXX")"
media_tmp="$(cd "$media_tmp" && pwd -P)"
trap 'rm -rf -- "$media_tmp"' EXIT

if [[ -d "$media_input" ]]; then
    media_appdir="$media_input"
elif [[ -f "$media_input" ]]; then
    [[ "$(uname -s)" == Linux ]] || fail "Extract the AppImage on Linux, or pass an extracted AppDir for structural checks."
    [[ -x "$media_input" ]] || fail "AppImage is not executable: $media_input"
    command -v timeout >/dev/null || fail "Install GNU timeout (coreutils)."
    media_input="$(cd "$(dirname "$media_input")" && pwd -P)/$(basename "$media_input")"
    printf 'Extracting %s without FUSE...\n' "$media_input"
    if ! (cd "$media_tmp" && timeout --kill-after=5s 180s "$media_input" --appimage-extract >extract.log 2>&1); then
        cat "$media_tmp/extract.log" >&2
        fail "Could not extract the release AppImage."
    fi
    media_appdir="$media_tmp/squashfs-root"
else
    fail "No AppImage or AppDir found at: $media_input"
fi
[[ -d "$media_appdir" ]] || fail "Extracted AppImage does not contain an AppDir."
media_appdir="$(cd "$media_appdir" && pwd -P)"

# Check structure before tools/platform so an old broken artifact is identifiable
# even when its extracted filesystem is inspected from another operating system.
media_hook="$media_appdir/apprun-hooks/linuxdeploy-plugin-gstreamer.sh"
media_plugins="$media_appdir/usr/lib/gstreamer-1.0"
[[ -f "$media_hook" ]] || fail "Missing GStreamer AppRun hook: $media_hook"
[[ -d "$media_plugins" ]] || fail "Missing bundled GStreamer plugin directory: $media_plugins"
[[ -f "$media_appdir/usr/lib/libgstreamer-1.0.so.0" ]] || fail "Missing bundled GStreamer core library."
[[ -f "$media_appdir/AppRun" ]] || fail "Missing AppRun launcher."
grep -Eq '^[[:space:]]*(source|\.)[[:space:]]+[^#]*apprun-hooks/"?linuxdeploy-plugin-gstreamer\.sh"?[[:space:]]*$' "$media_appdir/AppRun" \
    || fail "AppRun does not source its GStreamer plugin hook."
media_scanner="$(find "$media_appdir/usr/lib" -type f -name gst-plugin-scanner -print -quit)"
[[ -n "$media_scanner" && -x "$media_scanner" ]] || fail "Missing executable bundled gst-plugin-scanner."

# Verify the actual installed hook selects the same bundled runtime we test.
(
    export APPDIR="$media_appdir"
    unset GST_PLUGIN_SYSTEM_PATH_1_0 GST_PLUGIN_PATH_1_0 GST_PLUGIN_SCANNER_1_0
    # shellcheck source=/dev/null
    source "$media_hook"
    [[ "${GST_PLUGIN_SYSTEM_PATH_1_0:-}" == "$media_plugins" ]] || fail "GStreamer hook does not isolate system plugins."
    [[ "${GST_PLUGIN_PATH_1_0:-}" == "$media_plugins" ]] || fail "GStreamer hook does not select bundled plugins."
    [[ "${GST_PLUGIN_SCANNER_1_0:-}" == "$media_scanner" ]] || fail "GStreamer hook does not select the bundled scanner."
)

[[ "$(uname -s)" == Linux ]] || fail "Bundle structure passed; GStreamer runtime verification requires Linux."
for media_tool in gst-inspect-1.0 gst-launch-1.0 timeout realpath ldd; do
    command -v "$media_tool" >/dev/null || fail "Required verification tool is missing: $media_tool"
done
media_inspect="$(command -v gst-inspect-1.0)"
media_launch="$(command -v gst-launch-1.0)"
media_ldd="$(command -v ldd)"
media_ffmpeg="$(command -v "${2:-ffmpeg}")" || fail "FFmpeg is unavailable: ${2:-ffmpeg}"
media_ffmpeg="$(cd "$(dirname "$media_ffmpeg")" && pwd -P)/$(basename "$media_ffmpeg")"
media_libraries="$media_appdir/usr/lib:$media_appdir/usr/lib64:$media_appdir/usr/lib/$(uname -m)-linux-gnu:$media_appdir/lib:$media_appdir/lib64"

run_gst() {
    # Fresh registry, explicit scanner, and both forms of each search variable
    # prevent installed host plugins or a previous registry from hiding omissions.
    timeout --kill-after=5s 60s env -i \
        PATH=/usr/bin:/bin LC_ALL=C \
        LD_LIBRARY_PATH="$media_libraries" \
        GST_PLUGIN_SYSTEM_PATH_1_0="$media_plugins" GST_PLUGIN_SYSTEM_PATH="$media_plugins" \
        GST_PLUGIN_PATH_1_0="$media_plugins" GST_PLUGIN_PATH="$media_plugins" \
        GST_PLUGIN_SCANNER_1_0="$media_scanner" GST_PLUGIN_SCANNER="$media_scanner" \
        GST_REGISTRY_1_0="$media_tmp/registry.bin" GST_REGISTRY="$media_tmp/registry.bin" \
        GST_REGISTRY_REUSE_PLUGIN_SCANNER=no \
        "$@"
}

media_elements=(
    appsink autoaudiosink pulsesink alsasink playbin uridecodebin
    filesrc queue fakesink qtdemux h264parse avdec_h264 aacparse faad
    audioconvert audioresample videoconvert
)
for media_element in "${media_elements[@]}"; do
    if ! run_gst "$media_inspect" "$media_element" >"$media_tmp/inspect.log" 2>&1; then
        cat "$media_tmp/inspect.log" >&2
        fail "Bundled GStreamer element cannot load: $media_element"
    fi
    media_plugin_file="$(awk '/^[[:space:]]*Filename[[:space:]]/ { sub(/^[[:space:]]*Filename[[:space:]]+/, ""); print; exit }' "$media_tmp/inspect.log")"
    [[ -n "$media_plugin_file" ]] || fail "No plugin filename reported for: $media_element"
    media_plugin_file="$(realpath "$media_plugin_file")"
    case "$media_plugin_file" in
        "$media_plugins"/*) ;;
        *) fail "Element $media_element was loaded from outside the bundle: $media_plugin_file" ;;
    esac
    # The runner has codecs installed too. A bundled plugin that silently links
    # host GStreamer/codec/PulseAudio libraries is still an incomplete bundle.
    # Platform libraries (e.g. glibc and linuxdeploy's excluded libasound) may
    # legitimately resolve from the host and are not part of this media check.
    if ! run_gst "$media_ldd" "$media_plugin_file" >"$media_tmp/dependencies.log" 2>&1 \
        || grep -q '=> not found' "$media_tmp/dependencies.log"; then
        cat "$media_tmp/dependencies.log" >&2
        fail "Unresolved dependencies for bundled element: $media_element"
    fi
    while IFS= read -r media_dependency; do
        media_dependency="$(realpath "$media_dependency")"
        case "$media_dependency" in
            "$media_appdir"/*) ;;
            *) fail "Element $media_element uses a host media library: $media_dependency" ;;
        esac
    done < <(awk '
        /^[[:space:]]*lib(gst|avcodec|avformat|avutil|swresample|swscale|faad|pulse)[^[:space:]]*[[:space:]]+=>/ {
            sub(/^[^=]*=>[[:space:]]*/, ""); sub(/[[:space:]]+\(.*$/, ""); print
        }' "$media_tmp/dependencies.log")
    printf 'Verified bundled element: %s\n' "$media_element"
done

media_fixture="$media_tmp/h264-aac.mp4"
if ! timeout --kill-after=5s 30s "$media_ffmpeg" -hide_banner -loglevel error -nostdin \
    -f lavfi -i testsrc2=size=160x90:rate=10 \
    -f lavfi -i sine=frequency=440:sample_rate=48000 \
    -t 1 -c:v libx264 -threads 1 -pix_fmt yuv420p -c:a aac \
    -movflags +faststart -y "$media_fixture" >"$media_tmp/ffmpeg.log" 2>&1; then
    cat "$media_tmp/ffmpeg.log" >&2
    fail "Could not generate the H.264/AAC playback fixture."
fi

# Exercise both decoded streams without requiring a display or audio server.
# Explicit faad matters: WebKit disallows the libav AAC decoder, so avdec_aac
# succeeding here would not prove that the app can play its normal MP4 output.
if ! run_gst "$media_launch" -q -e \
    filesrc "location=$media_fixture" '!' qtdemux name=demux \
    demux.video_0 '!' queue '!' h264parse '!' avdec_h264 '!' videoconvert '!' fakesink sync=false \
    demux.audio_0 '!' queue '!' aacparse '!' faad '!' audioconvert '!' audioresample '!' fakesink sync=false \
    >"$media_tmp/decode.log" 2>&1; then
    cat "$media_tmp/decode.log" >&2
    fail "Bundled GStreamer could not decode the H.264/AAC fixture."
fi

printf 'AppImage media verification passed: bundled audio/video elements and H.264/AAC decode.\n'
