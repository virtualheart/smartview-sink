#!/usr/bin/env bash
# Pin the active Wi-Fi connection to the 5 GHz band and reconnect once.
# Needed because the QCA9377/ath10k P2P Listen path stops delivering Probe
# Requests while wlan0 is associated on 2.4 GHz.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "run with sudo: sudo $0" >&2
    exit 1
fi

conn=$(nmcli -t -f NAME,TYPE,DEVICE connection show --active | awk -F: '$2=="802-11-wireless"{print $1; exit}')
if [ -z "${conn}" ]; then
    echo "no active Wi-Fi connection found" >&2
    exit 1
fi
echo "active Wi-Fi connection: ${conn}"
nmcli connection modify "${conn}" 802-11-wireless.band a
nmcli connection modify "${conn}" 802-11-wireless.bssid ""
echo "reconnecting ${conn} on 5 GHz..."
nmcli connection up "${conn}"
sleep 1
nmcli -f IN-USE,SSID,BSSID,CHAN,FREQ,SIGNAL device wifi list --rescan no | grep -E 'IN-USE|\*' || true
iw dev wlan0 link | grep -E 'SSID|freq|Connected to' || true
