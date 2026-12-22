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

## Build

```bash
cargo build --release
```

## Run

```bash
sudo ./target/release/smartview-sink --role client --debug out.txt
```

or launch the GUI as normal user:

```bash
./gui/smartview-sink-gui
```

Closing the video playback window disconnects only the current cast session;
the sink process stays running and advertises again for the next phone
connection. Press `Ctrl+C` (or stop it from the GUI) to stop the sink itself.

## git history

1. Original source imported as `src/`
2. Current updated source (low-latency pipeline, client role, IDR refresh)
3. GUI added under `gui/`
