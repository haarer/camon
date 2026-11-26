# camon

A small desktop app that shows the live video from the ONVIF / RTSP cameras on
your local network. One video area, one button per camera: left-click to switch,
right-click to configure. Written in Rust with an immediate-mode GUI.

```
+----------------+------------------------------------------------------+
| Gate       ●   |                                                      |
| Yard           |                                                      |
|                  (live video of the selected camera)                  |
| ⟳ Discover cameras                                                   |
| + Add camera                                                       |
+----------------+------------------------------------------------------+
```

---

## User guide

### Getting a camera in

Two ways:

- **⟳ Discover cameras** — sends a WS-Discovery probe out **every** network
  interface (multi-NIC/VPN/bridge hosts included) to the multicast group
  `239.255.255.250:3702` for ~4 s and opens a dialog, centered in the window,
  listing every ONVIF device that answered. Devices that are already in your
  list (matched by IP + port) are greyed out and marked **already added** —
  they can't be added twice. The header always tells you what happened:
  `N ONVIF device(s) answered`, `… all already in your list (nothing new to
  add)` when discovery works but finds nothing new, or
  `No ONVIF devices answered the probe.` with what to check. Tick the ones you
  want and press **Add selected**; new cameras come in without credentials, so
  set them per camera (right-click → Configure). Close the dialog with Close,
  ✕, Esc, or a click anywhere outside it — it stays closed. This only finds
  ONVIF cameras and cannot guess credentials.
- **+ Add camera** — creates an entry you fill in by hand (name, IP, port,
  username, password).

Clicking a camera in the sidebar switches the video area to it (the dot shows
status: green playing, yellow connecting, red error). Right-click a camera — or
left-click the one that's already selected — to open its config.

### Proving discovery works

Without the GUI, run the probe tool from a terminal on the machine you'll use
camon on:

```
cargo run --release --bin discover
```

It prints every device that answered (`ip:port  Name — Model`), exits `0`.
If nothing answers it prints a checklist (same subnet, firewall for inbound UDP
from port 3702, camera is actually ONVIF) and exits `1`. If the GUI's
**Discover** finds nothing but this tool does, it's a GUI bug; if this tool
finds nothing, it's the network — not camon.

### Configuring a camera

The editor has:

| Field | Meaning |
|---|---|
| **Name** | label shown in the sidebar |
| **IP / host** | address of the camera |
| **ONVIF port** | HTTP port for ONVIF (usually `80`) |
| **Username / Password** | camera login (also used for RTSP auth) |
| **Fetch profiles** | connects to the camera, lists its media profiles, and confirms the login works |
| **Stream** | which media profile to use (main/sub); default is the main stream |
| **Manual RTSP URL** | skip ONVIF entirely and stream a URL you paste in |

### Cameras without ONVIF (old RTSP-only cameras)

Many older cameras speak RTSP but not ONVIF. camon will report
`no ONVIF answer` for these. That's fine — right-click the camera, tick
**Manual RTSP URL**, and paste the RTSP URL that your other tool uses, e.g.:

```
rtsp://192.168.1.42:554/axis-media/media.amp
rtsp://192.168.1.42:554/media/video1
rtsp://user:pass@192.168.1.42:554/cam/realmonitor?channel=1&subtype=0
```

camon then streams that URL directly and handles reconnection the same way.

### Transport: TCP and UDP

camon tries **RTSP over TCP first** (it survives flaky Wi-Fi and NAT better) and
automatically **falls back to UDP** if the camera refuses TCP-interleaved
delivery — some old cameras answer `SETUP` with `461 Unsupported Transport` and
only ever stream over UDP. This happens on its own; nothing to configure.

### Reconnection

If a stream drops, camon shows the error in the video area and retries with
exponential backoff: 1 s, 2 s, 4 s … capped at 30 s. It stops the moment the
camera comes back.

### Config file

Settings live in:

```
~/.config/camon/config.json        (Linux)
~/Library/Preferences/camon/config.json   (macOS)
%APPDATA%\camon\config.json        (Windows)
```

It is plain JSON, written back on every change, with the file mode set to `0600`
(owner read/write only) because **passwords are stored in plaintext** — protect
that file accordingly. The fields are `name`, `ip`, `port`, `username`,
`password`, and optional `profile_token` / `rtsp_url`.

---

## Development

### Prerequisites

- **Rust** 1.85+ (edition 2024). Install from <https://rustup.rs>.
- **FFmpeg development libraries** — `ffmpeg-next` links against the system
  FFmpeg (libavformat, libavcodec, libavutil, libswscale, …). Version 6 or 7.

  ```sh
  # Debian / Ubuntu
  sudo apt install pkg-config ffmpeg libavformat-dev libavcodec-dev \
                   libavutil-dev libswscale-dev libswresample-dev
  # Fedora
  sudo dnf install ffmpeg-devel pkgconf-pkg-config
  # Arch
  sudo pacman -S ffmpeg pkgconf
  # macOS
  brew install ffmpeg pkg-config
  ```

- **System libraries for the GUI** (X11/Wayland + input):

  ```sh
  # Debian / Ubuntu (X11)
  sudo apt install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
                   libxkbcommon-dev libssl-dev
  ```

### Build & run

```sh
cargo run                 # debug
cargo build --release     # optimized, target/release/camon
```

### Checks

```sh
cargo test                # unit tests (WS-Security digest, XML parsers, SOAP envelope)
cargo clippy --all-targets
```

### Dependencies

| Crate | Why |
|---|---|
| `eframe` / `egui` | immediate-mode GUI (window, sidebar, video texture, dialogs). Renderer: `glow` |
| `ffmpeg-next` | RTSP demux, decode, pixel-format conversion (wraps the system FFmpeg) |
| `reqwest` (blocking, rustls) | HTTPS/HTTP POST for ONVIF SOAP requests, no OpenSSL |
| `quick-xml` | streaming parser for SOAP / WS-Discovery responses |
| `serde` + `serde_json` | config file |
| `base64`, `sha1`, `rand`, `chrono` | WS-Security `PasswordDigest` |
| `dirs` | per-platform config directory |

ONVIF itself has **no dedicated crate**: the SOAP envelopes, WS-Discovery probe,
and WS-Security header are built by hand (see below).

### Architecture

Four modules under `src/`:

| Module | Responsibility |
|---|---|
| `lib.rs` / `main.rs` | library target + thin eframe entry point (window/viewport setup) |
| `bin/discover.rs` | CLI WS-Discovery probe (`cargo run --bin discover`), no GUI |
| `config.rs` | `Camera` / `Config` types, JSON load/save, `0600` perms |
| `onvif.rs` | WS-Discovery, SOAP calls (`GetProfiles`, `GetStreamUri`), WS-Security, XML parsing |
| `video.rs` | the RTSP capture thread: open → demux → decode → scale → RGBA frames |
| `app.rs` | `CamonApp`: UI, camera switching, session lifecycle, retries |

**One camera streams at a time.** The UI keeps at most one `VideoReader`;
switching cameras drops the old reader (whose `Drop` clears a stop flag) and
spawns a new one. This keeps a single camera's connection and decoder alive and
avoids decoding streams you aren't looking at.

#### Threading & data flow

egui redraws the whole UI every frame, so nothing may block the UI thread. The
app is built around an `mpsc` channel that carries two kinds of work off the UI
thread:

```
UI thread                         worker thread(s)
────────                          ────────────────
button click
  └─ start_session()  ──thread──► resolve_and_start()   (ONVIF GetStreamUri)
                                    VideoReader::start()
                                       └─ decode thread ──┐
                                                           │  Result<Frame,String>
drain_session()  ◄───────────────────────────────────────  ┘
  ├─ Ok(frame)  → upload to egui texture
  └─ Err(e)     → schedule_retry(e)   (backoff timer)
```

- The **decode thread** (`video.rs`) owns FFmpeg: it opens the RTSP URL, demuxes
  packets, decodes, and converts every frame to a fixed `RGBA` layout in a
  `Vec<u8>` (`Frame`), which it sends over a channel. A shared
  `AtomicBool("running")` is the stop signal.
- The UI never blocks: `drain_session` uses `try_recv`, so a slow camera simply
  means "no new frame this redraw".
- The decode thread is **detached, not joined.** `VideoReader::Drop` only flips
  the stop flag; the thread notices on its next send (a closed channel) or its
  next packet read and exits within at most one socket timeout (5 s). Joining on
  the UI thread could stall the interface for the full FFmpeg timeout, so we
  don't.
- ONVIF resolution and profile discovery also run on worker threads and report
  back through the same channel (`SessionEvent`).

#### Error wins over stale frames

When the stream dies, both an error and the last frames of the dead session can
be sitting in the channel in the same drain. The UI processes the error *first*
and then discards any frames from that dead session — otherwise the stale frame
would repaint, flip the status back to "Playing", and silently cancel the
reconnect timer (the frozen-image bug). The error overlay always wins.

#### ONVIF without a crate

`onvif.rs` implements the ONVIF plumbing directly:

- **WS-Discovery** — a SOAP `Probe` sent to the multicast `239.255.255.250:3702`
  over UDP; matches are parsed for name/model and their service host/port.
- **SOAP + WS-Security** — every request is a hand-built SOAP 1.2 envelope. When
  a username/password is present, a `wsse:Security` header carries a
  `PasswordDigest` = `Base64(SHA-1(nonce ‖ Created ‖ password))` with a fresh
  16-byte nonce and a UTC timestamp. The unit tests pin this against a known
  answer.
- **Media service** — `GetProfiles` (on `/onvif/media`, with a `/onvif/Media`
  fallback for firmware that capitalizes it) lists streams; `GetStreamUri`
  returns the RTSP URL. Endpoints are `http://IP:PORT/...`.
- **XML** — parsed with `quick-xml`. Because quick-xml splits text at entity
  references, the profile parser handles `Text`, `CData`, and `GeneralRef`
  events so names like `Sub & Stream` aren't truncated (see the parser tests).

#### Design decisions

- **`rtsp_url` override** — ONVIF can't reach plain-RTSP cameras, so an explicit
  URL is a first-class field, not a debug hack.
- **TCP with UDP fallback** — TCP is more robust on real networks, but a
  UDP-only camera is common and must "just work" (matching what VLC does).
  Opening is tried TCP-then-UDP per attempt.
- **Plaintext config, `0600`** — reversible obfuscation would give a false sense
  of security on a single-user desktop; keeping it readable makes the config easy
  to edit/version by hand, so the file is locked to the owner instead.
- **Manual `Discover`** — no background multicast chatter unless asked.
- **Selected-camera-only streaming** — one connection, one decoder; the rest are
  just config.
- **Backoff capped at 30 s** — reconnect fast enough to be unnoticeable, slow
  enough not to hammer a rebooting camera.
- **Immediate-mode GUI (`glow` renderer)** — no retained widget tree to keep in
  sync with camera state; state lives entirely in `CamonApp`.

### Testing notes

The tricky interop corners (WS-Security digest, WS-Discovery match parsing, the
SOAP profile parser with entities/CDATA/self-closing tags) have unit tests in
`onvif.rs` with canned XML and a known-answer vector for the digest — no network
needed. The video/transport behaviour is exercised against local mock RTSP
servers (one that only speaks UDP) rather than in CI.
