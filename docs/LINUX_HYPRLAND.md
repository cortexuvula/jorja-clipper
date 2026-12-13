# Omarchy and Hyprland

Jorja Clipper follows the window size assigned by the compositor. Narrow tiles
stack the clip history below the player, controls wrap, and short windows allow
scrolling. The in-app Settings and discard-confirmation dialogs fit within the
available viewport and scroll when their contents are taller than the window.

The initial window uses Tauri's `preventOverflow` setting to fit the available
work area when GTK supplies primary-monitor information. This only applies when
creating the window; subsequent sizes remain under the window manager's control.
There is no fixed minimum window size or application override for display
scaling. See [Tauri's window options](https://v2.tauri.app/reference/javascript/api/namespacewindow/#windowoptions).

## Open and folder-selection dialogs

The native file picker is a separate window, so the app's responsive layout and
`preventOverflow` setting cannot resize it. On Hyprland, Jorja defaults
`GTK_USE_PORTAL` to `1` before starting GTK. This asks `GtkFileChooserNative` to
use the desktop's configured file-picker service for Open and the output-folder
Browse button. Its sizing and scaling are then managed by the desktop's chooser.
See [GTK's portal selection](https://github.com/GNOME/gtk/blob/gtk-3-24/gtk/gtkprivate.c)
and [Omarchy's portal configuration](https://github.com/omacom/omarchy/blob/quattro/config/xdg-desktop-portal/hyprland-portals.conf).

Existing `GTK_USE_PORTAL` values are respected. Other desktop sessions keep
their existing dialog behavior. Native message dialogs, including the large-file
conversion warning, continue to use GTK and do not need `zenity`.

To try the desktop picker with an older AppImage, close the running app and
launch it from the folder containing the download:

```sh
GTK_USE_PORTAL=1 ./Jorja.Clipper_0.6.5_amd64.AppImage
```

The session must have a working `xdg-desktop-portal` file-picker backend.
If the picker does not appear or stops responding, close Jorja and relaunch with
`GTK_USE_PORTAL=0` to use the GTK chooser while troubleshooting the desktop
portal. This preference selects a chooser; it does not guarantee its dimensions.
If other apps' portal dialogs are also oversized, their shared desktop chooser
or window rules need adjustment.

## Scaling

Use Omarchy's display settings for monitor scaling. Restart the app after
changing GTK scaling settings. If the entire application is oversized, check
those settings separately from layout clipping: GTK/XWayland scaling can affect
the size of the whole window. See the [Omarchy monitor guide](https://learn.omacom.io/books/2/pages/86)
and [Hyprland's XWayland scaling guidance](https://wiki.hypr.land/0.52.0/configuring/xwayland/).

These read-only commands help identify the actual window size, monitor scale,
and whether Jorja is using XWayland:

```sh
hyprctl -j clients
hyprctl -j monitors
printenv GDK_SCALE GDK_DPI_SCALE
```

AppImage launch hooks can also select a display backend. For example, the GTK
hook bundled in v0.6.5 sets `GDK_BACKEND=x11`, so the main window uses XWayland
on Hyprland. The desktop's portal chooser can use a different backend from the
main window. Use the commands above to check the actual session; Jorja does not
set `GDK_SCALE`.

## Native verification

After building a new AppImage on Linux using the [build instructions](../README.md#build-release),
check the following on the target Omarchy/Hyprland session:

1. Tile and resize the window, including narrow and short tiles. Open, Clip,
   Settings, and saved clips must remain reachable, using scrolling where needed.
2. Open Settings in a small tile. Reach all fields and Save/Cancel with both
   keyboard and mouse. Repeat with the discard confirmation visible.
3. Move the window between monitors with different scaling, and test the display
   scales you use. Check that button text and dialog content remain readable.
4. Toggle compositor fullscreen and native video fullscreen, then return to a
   tile. The player and controls should resize to the new area.
5. Open a video through the native file chooser. At each display scale, verify
   that the chooser and its Open/Cancel buttons fit on screen. Repeat with the
   output-folder Browse button in Settings, and test both selecting and canceling.
   O and the configured clip hotkey (C by default) should work after returning
   keyboard focus to Jorja; they are not system-wide hotkeys.
6. Play a video with audio, seek, and adjust volume. The AppImage bundles
   GStreamer's playback plugins as well as the FFmpeg sidecars. WebKit needs
   those plugins to create its audio output and decode the video.

Browser viewport tests cover responsive layout and focus behavior. A native
Linux run is still needed to verify the compositor, display backend, file
chooser, and GPU behavior. Source changes require a newly built AppImage; they
do not update an already downloaded executable.
