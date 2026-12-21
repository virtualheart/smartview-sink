#!/bin/sh
# Work around NetworkManager tearing down externally-created Wi-Fi Direct groups.
#
# When wpa_supplicant creates a P2P group interface (p2p-wlan0-0), it emits the
# D-Bus "GroupStarted" signal.  NetworkManager 1.58 creates an internal
# NMSupplicantInterface object for that new interface, sees that it is not
# activating a P2P connection itself, drops the object, and its dispose path
# sends D-Bus RemoveInterface to wpa_supplicant.  That removes the group
# interface right after WPS succeeds, before the phone can get an IP address.
#
# Blocking just that one D-Bus method from root (NetworkManager runs as root)
# leaves NetworkManager's normal wlan0 management untouched.
#
# Usage:
#   sudo /home/smk/smartview-sink/scripts/fix-nm-p2p-teardown.sh
#   sudo /home/smk/smartview-sink/scripts/fix-nm-p2p-teardown.sh --revert

set -eu

CONF=/usr/share/dbus-1/system.d/wpa_supplicant.conf
BACKUP="$CONF.smartview-orig"
DENY='                <deny send_destination="fi.w1.wpa_supplicant1" send_interface="fi.w1.wpa_supplicant1" send_member="RemoveInterface"/>'

reload_dbus() {
    if command -v systemctl >/dev/null 2>&1 && systemctl reload dbus >/dev/null 2>&1; then
        return 0
    fi
    if command -v busctl >/dev/null 2>&1 && busctl --system reload >/dev/null 2>&1; then
        return 0
    fi
    echo "Could not reload the system D-Bus configuration." >&2
    echo "Reboot, or run: sudo systemctl reload dbus" >&2
    return 1
}

if [ "$(id -u)" != "0" ]; then
    echo "Run this script with sudo." >&2
    exit 1
fi

if [ "${1:-}" = "--revert" ]; then
    if [ -f "$BACKUP" ]; then
        cp -p "$BACKUP" "$CONF"
        rm -f "$BACKUP"
        reload_dbus || true
        echo "Reverted $CONF and reloaded D-Bus."
    else
        echo "No backup found at $BACKUP; nothing to revert."
    fi
    exit 0
fi

if grep -q 'send_member="RemoveInterface"' "$CONF"; then
    echo "D-Bus RemoveInterface block is already present in $CONF."
    exit 0
fi

if ! grep -q 'send_destination="fi.w1.wpa_supplicant1"' "$CONF"; then
    echo "Expected allow rule not found in $CONF; not modifying it." >&2
    exit 1
fi

if [ ! -f "$BACKUP" ]; then
    cp -p "$CONF" "$BACKUP"
fi

python3 - "$CONF" "$DENY" <<'PY'
import sys
path, deny = sys.argv[1:3]
with open(path, 'r', encoding='utf-8') as f:
    text = f.read()
start = text.index('<policy user="root">')
end = text.index('</policy>', start)
block = text[start:end]
if 'send_destination="fi.w1.wpa_supplicant1"' not in block:
    raise SystemExit('root allow rule not found')
# D-Bus evaluates allow/deny rules in order and the last match wins, so the
# deny must come after every allow in the root policy block.
text = text[:end] + deny + '\n        ' + text[end:]
with open(path, 'w', encoding='utf-8') as f:
    f.write(text)
PY

reload_dbus
echo "Installed D-Bus block on RemoveInterface and reloaded D-Bus."
echo "NetworkManager can still manage wlan0, but can no longer remove a P2P group interface."
echo "Start smartview-sink again and retry the phone connection."
