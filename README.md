# smartview-sink

Low-memory Rust Miracast / Wi-Fi Direct sink for Android Smart View.

- `src/` — current Rust implementation (std only, no external crates)
- `org_src/` — original reference source (kept locally, ignored by git)
- `scripts/` — NetworkManager/P2P helper scripts
- `gui/` — Tkinter desktop front-end (`gui/smartview-sink-gui`)

## Dependencies

System packages (no Rust crates) are listed in `requirements.txt`:

```bash
grep -vE '^\s*(#|$)' requirements.txt | xargs sudo apt install -y
```

Core runtime: `wpasupplicant`, `iw`, `iproute2`, `dnsmasq-base`, `dhcpcd-base`, `sudo`, `gstreamer1.0-tools`, `gstreamer1.0-plugins-base`, `gstreamer1.0-plugins-good`, `gstreamer1.0-plugins-bad`, `gstreamer1.0-libav`, `gstreamer1.0-x`. Optional debug capture: `tcpdump`. GUI: `python3`, `python3-tk`.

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

## git history

1. Original source imported as `src/`
2. Current updated source (low-latency pipeline, client role, IDR refresh)
3. GUI added under `gui/`
