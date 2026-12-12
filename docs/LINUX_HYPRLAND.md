# Omarchy and Hyprland

Jorja Clipper follows the window size assigned by the compositor. Narrow tiles
stack the clip history below the player, controls wrap, and short windows allow
scrolling. Settings and confirmation dialogs fit within the available viewport
and scroll when their contents are taller than the window.

The initial window uses Tauri's `preventOverflow` setting to fit the available
work area when GTK supplies primary-monitor information. This only applies when
creating the window; subsequent sizes remain under the window manager's control.
There is no fixed minimum window size or application override for display
scaling. See [Tauri's window options](https://v2.tauri.app/reference/javascript/api/namespacewindow/#windowoptions).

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

AppImage packaging alone does not determine the active display backend. Keep the
session's backend and scaling choices unless diagnosing a specific issue; the
app does not force `GDK_BACKEND` or `GDK_SCALE`.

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
5. Open a video through the native file chooser and return to the main window.
   O and the configured clip hotkey (C by default) should work when Jorja has
   keyboard focus; they are not system-wide hotkeys.

Browser viewport tests cover responsive layout and focus behavior. A native
Linux run is still needed to verify the compositor, display backend, file
chooser, and GPU behavior. Source changes require a newly built AppImage; they
do not update an already downloaded executable.
