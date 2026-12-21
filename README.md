# smartview-sink

Low-memory Rust Miracast / Wi-Fi Direct sink for Android Smart View.

- `src/` — current Rust implementation (std only, no external crates)
- `org_src/` — original reference source (kept locally, ignored by git)
- `scripts/` — NetworkManager/P2P helper scripts
- `gui/` — Tkinter desktop front-end (`gui/smartview-sink-gui`)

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
