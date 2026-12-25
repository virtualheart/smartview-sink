# SmartView Sink GUI

Tkinter desktop front-end for the Rust `smartview-sink` core in the parent directory.

## Run (no sudo needed)

```bash
/home/smk/smartview-sink/gui/smartview-sink-gui
```

Or click **SmartView Sink** in the applications menu / desktop icon.

The GUI runs as your normal desktop user (`smk`). Pressing **Start Casting** asks for your sudo password in a masked dialog and uses it only to start `smartview-sink` as root. **Stop** sends SIGINT through sudo so the sink cleans up the P2P group and restores Wi-Fi settings. Password is kept in memory only and never saved.

## Features

- Device name, Wi-Fi Direct role (`client` recommended on QCA9377, `auto`, `go`)
- Quality (`720p`, `1080p`, `max`), channel (`Auto` or 1–13), jitter-buffer latency slider (20–300 ms)
- Optional A/V sync, audio-only playback (no video window), and debug capture (`smartview-sink/temp/gui-debug.txt` + `.pcap`)
- Live color-coded log, status indicator, save/clear log
- **Settings → Reset Settings to Defaults**
- **Help → About SmartView Sink**
- Remembers last settings in `~/.config/smartview-sink-gui/settings.json` (password not stored)
- Refuses to start a second sink while one is already running

## Requirements

- Python 3 + Tkinter (`python3-tk`, already installed)
- `sudo` allowed for user `smk`
- Built sink at `/home/smk/smartview-sink/target/release/smartview-sink`
  (override with `SMARTVIEW_SINK_BIN=/path/to/smartview-sink`)

## Files

- `smartview-sink-gui` — executable Python/Tkinter app
- `smartview-sink-gui.desktop` — launcher (installed to `~/.local/share/applications/` and `~/Desktop/`)
- `smartview-sink-gui.svg` — icon
