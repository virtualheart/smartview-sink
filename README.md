# smartview-sink

Low-memory Rust Miracast / Wi-Fi Direct sink for Android Smart View.

- `src/` — current Rust implementation (std only, no external crates)
- `org_src/` — original reference source (kept locally, ignored by git)
- `scripts/` — NetworkManager/P2P helper scripts and `gst-smart-player.py` playback window helper
- `gui/` — Tkinter desktop front-end (`gui/smartview-sink-gui`)

## Dependencies

There are **no Rust crate dependencies** (`Cargo.toml` uses `std` only). System packages are listed in `requirements.txt`.

Update package lists first:

```bash
sudo apt update
```

**Core runtime — Wi-Fi Direct, DHCP and RTSP:**

```bash
sudo apt install -y wpasupplicant iw iproute2 dnsmasq-base dhcpcd-base sudo
```

**GStreamer playback (H.264 video + AAC audio) and smart window helper:**

```bash
sudo apt install -y gstreamer1.0-tools gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-x python3 python3-gi
```

What each GStreamer package provides in this pipeline:
- `gstreamer1.0-tools` — `gst-launch-1.0`
- `gstreamer1.0-plugins-base` — `videoconvert`, `videocrop`, `audioconvert`, `audioresample`
- `gstreamer1.0-plugins-good` — `udpsrc`, `rtpjitterbuffer`, `rtpmp2tdepay`, `aacparse`, `autoaudiosink`, `pulsesink`
- `gstreamer1.0-plugins-bad` — `tsdemux`, `h264parse`
- `gstreamer1.0-libav` — `avdec_h264`, `avdec_aac`
- `gstreamer1.0-x` — `ximagesink` (video output; scales correctly on window resize, preserves aspect ratio)
- `python3` + `python3-gi` — `scripts/gst-smart-player.py` helper used by the core to crop black letterbox/pillarbox borders, fit the window once at startup, and scale/letterbox the picture inside the user-sized window (manual resizes and content orientation changes do not resize the window)

**Optional debug capture (`--debug`, writes `.pcap`):**

```bash
sudo apt install -y tcpdump
```

**GUI (`gui/smartview-sink-gui`):**

```bash
sudo apt install -y python3-tk
```

**Build from source:**

```bash
sudo apt install -y cargo rustc
```

Or install everything from `requirements.txt` at once:

```bash
grep -vE '^\s*(#|$)' requirements.txt | xargs sudo apt install -y
```

## Connection Modes & Protocol Compatibility

`smartview-sink` supports two connection modes:

1. **Wi-Fi Direct (`--mode p2p`, default)** — standard Miracast / Wi-Fi Display R1 over Wi-Fi Direct P2P. **Use this mode for built-in Samsung Smart View (Android) without installing an APK.**
2. **Normal Wi-Fi LAN (`--mode lan`)** — Miracast over Infrastructure (**MS-MICE**: mDNS `_display._tcp.local`, TCP port `7250`) handing off directly to the existing WFD RTSP (`7236/tcp`) + RTP/MPEG-TS (`7236/udp`) + VA-API/GStreamer playback pipeline. **No `sudo` required.**

### Protocol Findings: Samsung Smart View over Normal Wi-Fi (LAN)

Before implementing LAN mode, the protocols used by Samsung Smart View for router-connected casting were verified:

| Protocol | Discovery | Streaming / Auth | Samsung Smart View (Android, no APK) |
|---|---|---|---|
| **Miracast R1 (WFD P2P)** | Wi-Fi Direct Probe/Listen + WFD IE | WFD RTSP `7236/tcp` + RTP/MPEG-TS `7236/udp` | **Yes** (`--mode p2p`) |
| **MS-MICE (Miracast over Infrastructure)** | mDNS `_display._tcp.local` (`7250/tcp`) | `SOURCE_READY` on `7250/tcp` → same WFD RTSP/RTP | **No** — Android/Smart View does not implement MS-MICE as a source. Works with Windows 10/11 (`Win + K`) and GNOME Network Displays. |
| **Google Cast (Chromecast)** | mDNS `_googlecast._tcp.local` (`8009/tcp`) | TLS + mandatory Google-issued device certificate (`AuthChallenge` / `AuthResponse`) | **Blocked for open-source sinks** — Google does not issue production Cast certificates to third-party Linux receivers, and One UI 6+ rejects self-signed certificates. |
| **Samsung UPnP `ScreenSharing:1`** | SSDP `1900/udp` + XML | Proprietary TV handshake that still establishes Wi-Fi Direct P2P for mirroring | Not router-routed Miracast |
| **DLNA / UPnP MediaRenderer** | SSDP `1900/udp` | HTTP media playback | Photos/videos only, **not** live screen mirroring |

Because of these protocol restrictions, **LAN mode never fakes Google Cast or Samsung Smart View discovery**. It implements real MS-MICE receiver support (`--mode lan`) and direct WFD RTSP connection (`--peer <ip>`).

## Optional LAN Discovery Dependencies

For mDNS advertisement (`_display._tcp.local`) in `--mode lan`:

```bash
sudo apt install -y avahi-daemon avahi-utils
sudo systemctl enable --now avahi-daemon
```

If using a firewall (e.g. `ufw`), allow LAN casting ports:

```bash
sudo ufw allow 5353/udp comment 'mDNS discovery'
sudo ufw allow 7250/tcp comment 'MS-MICE signaling'
sudo ufw allow 7236/udp comment 'Miracast RTP/MPEG-TS'
```

## Build

```bash
cargo build --release
```

## Run

**Wi-Fi Direct mode (Samsung Smart View, requires `sudo`):**

```bash
sudo ./target/release/smartview-sink --role client --debug out.txt
```

**Normal Wi-Fi LAN mode (MS-MICE — Windows `Win + K` / GNOME Network Displays, no `sudo`):**

```bash
./target/release/smartview-sink --mode lan --name "Linux SmartView"
```

**Direct LAN connection to a WFD RTSP source IP (skips mDNS/MS-MICE):**

```bash
./target/release/smartview-sink --mode lan --peer 192.168.1.50
```

**Hardware video decoding (default `--decoder auto`):**

Uses VA-API (`vah264dec` + `vapostproc`) when `/dev/dri/renderD128` and the GStreamer `va` plugin are available, with automatic fallback to software (`avdec_h264`). Override with `--decoder hw` or `--decoder sw`.

**GUI (as normal user):**

```bash
./gui/smartview-sink-gui
```

Use **Connection mode** to switch between **Wi-Fi Direct (Samsung Smart View)** (prompts for `sudo`) and **Normal Wi-Fi LAN (MS-MICE)** (runs without `sudo`).

Closing the video playback window disconnects only the current cast session;
the sink process stays running and advertises again for the next connection.
Press `Ctrl+C` (or stop it from the GUI) to stop the sink itself.

## git history

1. Original source imported as `src/`
2. Current updated source (low-latency pipeline, client role, IDR refresh)
3. GUI added under `gui/`
