# NVR cloud fingerprint browser (PoC)

![Wikipedia rendered by nvr-replay from a recorded stream](replay-wikipedia.png)

Runs Camoufox (with a Windows fingerprint) headless on a
server and shows it in a native client. The browser does not stream video
pixels. It streams WebRender transactions: display lists, fonts, images, and
pre-rasterized blob tiles. The client renders them locally with WebRender +
SWGL (CPU), so text stays sharp at any scale. Input goes back as JSON events
that are injected as trusted widget events.

```
 nvr-client (Win/Linux)          nvr-server (Linux)                 camoufox-bin --headless
 ┌────────────────────┐  TCP     ┌───────────────────────┐  FIFO    ┌──────────────────────┐
 │ WebRender + SWGL   │◀─zstd────│ record log (replayed  │◀─────────│ webrender::nvr       │
 │ winit + softbuffer │          │ to late joiners)      │          │ (RenderApi::send_txn)│
 │ popup overlay      │──input──▶│ token check           │──TCP────▶│ camoufox.cfg JS:     │
 └────────────────────┘  JSON    └───────────────────────┘ loopback │ input, title, popups │
                                                                    └──────────────────────┘
```

## Status

Proof of concept, tested on Ubuntu 24.04 against Camoufox 159.0-beta.35
(Firefox 159). Tested: Linux client under Xvfb, Windows client under Wine.
**Release binaries only work with a browser built from the same Camoufox
tree with `gecko/nvr-gecko.patch` applied.** The patched browser is not
distributed here.

## Layout

| Path | What |
|---|---|
| `gecko/nvr-gecko.patch` | Gecko patch on top of Camoufox (`webrender/src/nvr.rs` recorder, hook in `render_api.rs`, external-image reader in `SharedSurfacesParent.cpp` + `bindings.rs`, workspace members). |
| `gecko/nvr-input.cfg.js` | Autoconfig block for input injection, title and popup reporting. It is active only when `MOZ_NVR_INPUT_PORT` is set, so normal launches are unaffected. |
| `gecko/install-cfg.sh` | Appends or replaces that block in `dist/bin/camoufox.cfg`. |
| `nvr-server/` | Server. Copy it to `gfx/wr/nvr-server`. |
| `nvr-client/` | Client library + `nvr-client` (GUI) + `nvr-replay` (dump → PNG). Copy it to `gfx/wr/nvr-client`. |
| `build-tools.sh` | Builds the Linux server and client plus the static Windows client into `/build/nvr-dist`. |

## Build

On a Linux build host that has a prepared Camoufox tree (`make dir` done):

```sh
cd camoufox-159.0-beta.35
git apply /path/to/nvr-poc/gecko/nvr-gecko.patch
cp -r /path/to/nvr-poc/nvr-client /path/to/nvr-poc/nvr-server gfx/wr/
./mach build                                  # browser with the recorder
/path/to/nvr-poc/gecko/install-cfg.sh obj-*/dist/bin
```

The recorder needs WebRender's `serde` feature. Gecko enables it through the
`capture` feature, which Firefox builds with by default.

Tools (Windows cross-build needs `rustup target add x86_64-pc-windows-gnu` and
`apt install gcc-mingw-w64-x86-64 g++-mingw-w64-x86-64`):

```sh
SRC=$PWD nvr-poc/build-tools.sh
# -> /build/nvr-dist/linux/{nvr-server,nvr-client,nvr-replay}
#    /build/nvr-dist/windows/{nvr-client.exe,nvr-replay.exe}   (~16 MB, no extra DLLs)
```

**The browser and nvr-server/nvr-client must be built from the same tree.** The
record format is bincode of WebRender's internal types. A version mismatch is
detected through the magic number (`WRNVR\0\0\x02`), but any change to
WebRender's types needs a rebuild of both sides.

## Run

Server (Linux, no display needed):

```sh
nvr-server --browser /path/dist/bin/camoufox-bin \
           --env-json env.json \            # fingerprint env (CAMOU_CONFIG_*, FONTCONFIG_FILE, TZ, …)
           --listen 0.0.0.0:7878 --token SECRET \
           https://example.com
```

- `--env-json` takes a JSON object of env vars, or `{ "env": {…} }` as written by
  a fingerprint generator. The headless screen size comes from the
  fingerprint's `screen.width/height`; override it with `--width/--height`.
- The fingerprint's font pack must sit in **the same browser's** `dist/bin/fonts`
  and `FONTCONFIG_FILE` must point there. Web content processes are sandboxed
  and can only read fonts there; otherwise every page renders as hex boxes
  while the browser UI looks fine.
- Without `--token` (or `$NVR_TOKEN`), a random token is generated and printed.
- `NVR_SERVER_DUMP=file.bin` also writes the stream to a file. Render it with
  `nvr-replay file.bin outdir [--every N] [--list]`.
- The server exits when the browser exits.

Client:

```sh
nvr-client server:7878 --token SECRET        # or NVR_TOKEN=SECRET nvr-client server:7878
```

Or, for double-click use (Windows), put `nvr-client.ini` next to the exe:

```ini
server = server:7878
token = SECRET
# optional:
fullscreen = no    # yes: start in borderless fullscreen
cleartype = yes    # no: grayscale text (default yes on Windows only)
```

- The client starts **maximized**, and the remote browser window follows the
  client window's size (resizing settles for 150 ms first), so the browser is
  always shown 1:1, as sharp as a local browser. The size is kept inside the
  fingerprint's screen (and at least 400×300); a client window larger than
  that shows a border around the browser. **F11** toggles borderless
  fullscreen. This matches the fingerprint: `screen` stays the identity's,
  and `window.outer/innerWidth` are real sizes, as on a desktop where the
  user resizes the window. `--width/--height` start with that window size
  instead of maximized.
- Text: the browser is Linux and marks its text grayscale. On Windows the
  client renders it with subpixel AA (ClearType, via DirectWrite) like a
  Windows browser; WebRender still uses grayscale where the background is not
  opaque. Glyphs are rasterized on the client, so pages cannot see this.
  Wine's DirectWrite has no real ClearType, so judge this on real Windows.
- Mouse (click, double-click, right-click → context menu), wheel, keyboard and
  IME text (Chinese etc.) are forwarded. Menus, `<select>` dropdowns and panels
  are separate WebRender documents and are drawn over the page at the
  position the browser reports.
- Keys: the client tracks which keys the browser has seen go down. When the
  window loses focus (Alt+Tab, Win key, a dialog) it releases them; modifiers
  are released without key events, so Alt+Tab does not toggle the browser's
  menu bar. Releases of keys the browser never saw go down are dropped. The
  server also releases all modifiers when a client disconnects or crashes.
- Several clients can connect at the same time. A late joiner replays the log
  and gets the same picture.
- Progress, font checks, focus/modifier-key events (not typed text) and
  errors are written to `nvr-client.log` next to the executable. On Windows,
  fatal errors and crashes also pop up a message box.
  `NVR_DEBUG=1` adds popup/document tracing on stderr.
- Font instances come from a Linux browser. On other platforms the client
  drops the FreeType-only flags (they share bits with the Windows/macOS
  flags), and on Windows it logs fonts that DirectWrite rejects (WebRender
  would silently fall back to Arial, which shows the server's glyph ids as
  boxes).

## Security

- The TCP stream is **not encrypted**. Use it over SSH (`ssh -L 7878:127.0.0.1:7878`),
  WireGuard or similar, and let the server listen on `127.0.0.1`.
- The token stops strangers from connecting and driving the browser. It is
  compared in constant time.
- The browser's input socket is loopback-only and uses its own per-run token.

## Known limits

- The server keeps the whole record log in memory, so late joiners can rebuild
  the scene. Very long sessions grow it (Wikipedia: ~10 MB per page load). A
  periodic "keyframe" (server-side scene snapshot) would bound this.
- Video/canvas/WebGL content arrives as external images, read on the
  browser side. High-frame-rate video is bandwidth-heavy (raw BGRA + zstd).
- Only the most recent browser window is driven; a second browser window
  is not shown separately.
- Clipboard and file upload/download are not forwarded yet.
- Headless mode has no desktop theme, and Gecko's stand-ins for the system
  colors it has no entry for are white: toolbars (`-moz-headerbar*`), the
  sidebar (`-moz-sidebar*`) and tree column headers (`-moz-colheader*`) were
  white on white. `nvr-input.cfg.js` sets Firefox's light Windows colors for
  all of them (chrome-only, not visible to pages).
- Headless Gecko only composites when something changes, so an idle page
  sends nothing. That is expected, not a stall.

## License

MPL-2.0 (see `LICENSE`), the same as WebRender and Gecko, which this code patches and links.
