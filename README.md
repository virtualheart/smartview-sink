# smartview-sink

Low-memory Rust Miracast / Wi-Fi Direct sink for Android Smart View.

- `src/` — current Rust implementation (`src/linux.rs` is the Linux backend; the `windows` branch adds `src/windows.rs`)
- `org_src/` — original reference source (kept locally, ignored by git)
- `scripts/` — NetworkManager/P2P helper scripts and `gst-smart-player.py` playback window helper
- `gui/` — Tkinter desktop front-end (`gui/smartview-sink-gui`)

## Dependencies

The Linux build has **no Rust crate dependencies** (`Cargo.toml` uses `std` only on Linux). System packages are listed in `requirements.txt`. The Windows target uses a small set of target-specific crates (`windows`, `windows-future`, `socket2`) declared under `[target.'cfg(windows)'.dependencies]`.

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

Prebuilt binaries for Linux and Windows are attached to
[GitHub Releases](https://github.com/virtualheart/smartview-sink/releases).
Extract the whole Linux archive: it contains `smartview-sink` plus
`scripts/gst-smart-player.py`, which provides smart crop, window auto-fit and
resize letterboxing. Without that helper the binary falls back to plain
`gst-launch-1.0` with `autovideosink` (the resize "side blocks" behavior).
The Windows build currently uses plain `gst-launch-1.0` + `autovideosink`
only and has no smart-crop/letterbox helper yet.
Pushing a `v*` tag (for example `git tag v0.1.0 && git push origin v0.1.0`)
runs `.github/workflows/release.yml`, which builds both targets and publishes
the release automatically.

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

### Audio-only mode

Use `--audio-only` to play only the AAC audio and skip video decoding and the
video window:

```bash
sudo ./target/release/smartview-sink --role client --audio-only
```

The sink still advertises the normal Miracast video formats so phones list it,
and the phone still sends its normal MPEG-TS stream; the video pad is discarded
and neither `avdec_h264` nor the smart-window helper is started. No video window
appears, so closing-window disconnect does not apply in this mode: stop casting
on the phone to end the session, or press `Ctrl+C` (Stop in the GUI) to stop the
sink. `--decoder` is ignored; keeping the default `--quality 720p` keeps the
phone's video bitrate low. Audio-only mode works on Linux, on Windows, and via
the **Audio only (no video window)** checkbox in the GUI.

## Screenshots

![SmartView Sink GUI advertising as a Wi-Fi Direct sink](screenshot/1.png)

*GUI while advertising as a Wi-Fi Direct sink.*

![Android screen mirrored to the Linux desktop](screenshot/2.png)

*Android screen mirrored to the Linux desktop.*

![VA-API playback window and sink log](screenshot/3.png)

*Playback window using the VA-API smart player, with the sink log behind it.*

<table>
  <tr>
    <td width="50%"><img src="screenshot/4.png" alt="Android Smart View device picker showing Kali SmartView" width="320"></td>
    <td width="50%"><img src="screenshot/6.png" alt="Android notification shade showing Connected to Kali SmartView" width="320"></td>
  </tr>
  <tr>
    <td>Android Smart View device picker.</td>
    <td>Phone connected to the sink.</td>
  </tr>
</table>

Sensitive identifiers in the screenshots (P2P MAC address, Wi-Fi SSID, local
username and unrelated terminal history) have been redacted.

## Windows (experimental port)

The `windows` branch adds a native Windows backend. It advertises as a Miracast
sink through Windows Wi-Fi Direct (`WiFiDirectAdvertisementPublisher` plus the
Windows Miracast WFD provider entry points in `wlanapi.dll`), connects to the
phone without wpa_supplicant, DHCP scripts or root, and reuses the RTSP/RTP
core with GStreamer (`gst-launch-1.0`) playback. The phone shows the Windows
computer name, so `--name` and the other Linux-only options are ignored with a
warning.

**Status:** compile-checked for `x86_64-pc-windows-gnu`; not yet verified on a
real Windows PC/phone. The Tkinter GUI under `gui/` is Linux-only for now.

Requirements:
- Windows 10 1903+ x64 with Wi-Fi enabled and a Wi-Fi Direct-capable adapter/driver.
- GStreamer 64-bit runtime installed, with `gst-launch-1.0.exe` and `gst-inspect-1.0.exe` on `PATH`, including the base/good/bad/libav plugins (`udpsrc`, `rtpjitterbuffer`, `rtpmp2tdepay`, `tsdemux`, `h264parse`, `avdec_h264`, `avdec_aac`, `audioconvert`, `autoaudiosink`, `autovideosink`).
- Close Windows Wireless Display and any other Miracast receiver before starting.
- Allow `smartview-sink.exe` through Windows Defender Firewall when prompted (TCP 7236 for RTSP, UDP 7236 for RTP/MPEG-TS).

Build and run on Windows (PowerShell):

```powershell
cargo build --release
.\target\release\smartview-sink.exe --debug out.txt
```

Cross-check the Windows target from Linux without hardware:

```bash
cargo check --target x86_64-pc-windows-gnu
```

Current Windows limitations: decoding uses the software `avdec_h264` path
(`--decoder` is accepted but the VA-API probe is Linux-only); the Linux
smart-crop/window-fit helper is not available, so playback uses
`autovideosink` directly; `--debug` writes a detailed log but not a `.pcap` yet;
closing the GStreamer video window is detected in Rust and disconnects only the
current cast session; `--audio-only` skips video decoding and the video window,
so stop casting from the phone to end an audio-only session.

## git history

1. Original source imported as `src/`
2. Current updated source (low-latency pipeline, client role, IDR refresh)
3. GUI added under `gui/`
