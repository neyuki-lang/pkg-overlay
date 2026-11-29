# @janis/overlay

Animated images (GIF, animated WebP/PNG, PNG, JPEG, BMP) drawn over every
window: click-through, never focused, never tiled. Linux and Windows.

- **Wayland**: a `wlr-layer-shell` surface on the overlay layer, anchored to all edges, exclusive zone -1, empty input region, no keyboard interactivity. Exists only while something is on screen. Works on niri, sway, Hyprland, river, KDE and Wayfire.
- **Windows 10/11**: one `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` popup per image, drawn with `UpdateLayeredWindow` from a premultiplied 32-bit DIB; fades use the window's constant alpha. Per-monitor DPI aware; placed on the primary monitor.
- **X11** (and GNOME through XWayland): one override-redirect window per image with an empty XShape input region. 32-bit ARGB visual when a compositor owns `_NET_WM_CM_Sn`; otherwise a 24-bit window cut to the image's alpha with an XShape bounding mask.

A background thread owns the display connection. `show` only reads the
image's header on the calling thread and returns; a decode thread decodes and
scales the frames, in the order `show` was called, and hands them to the
overlay thread, which only blends and presents. The script (and any UI it
runs) never waits for a decode.

```lua
local overlay = require("@pkg/janis/overlay")
print(overlay.start())   --> wayland-layer-shell | x11 | x11-shaped
overlay.show(fs.readBuffer("bonk.gif"), { x = 0.5, y = 0.5, width = 0.25, duration = 3 })
```

## overlay.start(backend: string?): string
`"auto"` (default), `"wayland"` or `"x11"` (Linux). Returns the backend in use (`wayland-layer-shell`, `x11`, `x11-shaped` or `windows-layered`); raises when none works.

## overlay.show(data: buffer | string, options: table?): number
Options: `x`, `y` (center as screen fractions; random when nil), `width` (fraction of screen width, default 0.3, up to 10: past 1 the sprite is cut at the screen edges), `maxHeight` (fraction of screen height, default 0.9, up to 10), `duration` (seconds, up to a day; default whole loops of about 4 s, stills 5 s), `fade` (default 0.35), `opacity`. Returns an id at once; the image appears when it is decoded. Data that is not an image raises; errors found while decoding are printed to stderr.

## overlay.probe(data): (width, height, frames)
Reads only the headers, so it is cheap.
## overlay.remove(id) / overlay.clear() / overlay.count() / overlay.screen() / overlay.stop()

## Building
`scripts/stage.sh` builds `native/<arch>-<os>/` for this machine (or `TARGET=<triple>`). `.github/workflows/ci.yml` builds x86_64/aarch64 Linux and Windows and publishes on a `v<version>` tag (needs the `NEYUKI_TOKEN` secret). The
Wayland and X11 clients are pure Rust (`wayland-client`, `x11rb`), so nothing
needs to be installed at build or run time.
