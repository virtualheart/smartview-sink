//! smartview-sink — a minimal Samsung Smart View / Miracast sink.
//!
//! Milestone 1: advertise as a Wi-Fi Display primary sink through the running
//! wpa_supplicant, accept an incoming Wi-Fi Direct GO negotiation from the
//! phone, form the P2P group, and bring up IP + DHCP on the group interface.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static DEBUG_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();
static LOG_START: OnceLock<Instant> = OnceLock::new();

pub fn init_debug_file(path: &Path) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| format!("cannot open debug file {}: {e}", path.display()))?;
    let _ = LOG_START.set(Instant::now());
    let _ = DEBUG_FILE.set(Mutex::new(Some(file)));
    Ok(())
}

pub fn debug_enabled() -> bool {
    DEBUG_FILE.get().is_some()
}

pub fn write_debug(args: std::fmt::Arguments<'_>) {
    if let Some(cell) = DEBUG_FILE.get() {
        if let Ok(mut guard) = cell.lock() {
            if let Some(file) = guard.as_mut() {
                let elapsed = LOG_START
                    .get()
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0);
                let _ = writeln!(file, "[{elapsed:9.3}] {args}");
                let _ = file.flush();
            }
        }
    }
}

macro_rules! logln {
    ($($arg:tt)*) => {{
        // Never panic if the terminal is gone: cleanup must still run.
        {
            use std::io::Write as _;
            let _ = writeln!(std::io::stdout(), $($arg)*);
        }
        $crate::write_debug(format_args!($($arg)*));
    }};
}

macro_rules! elogln {
    ($($arg:tt)*) => {{
        {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), $($arg)*);
        }
        $crate::write_debug(format_args!($($arg)*));
    }};
}

mod lan;
mod net;
mod rtsp;
mod wpa;

use std::collections::HashMap;
use std::env;
use std::net::{IpAddr, Ipv4Addr};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use net::GroupNet;
use rtsp::{Decoder, Quality, RtspSink, Tuning};
use wpa::{arg_value, parse_event, split_args, WpaCtrl};

const WFD_SUBELEM: &str = "000600111c4400c8";
const DEVICE_TYPE: &str = "7-0050F204-1";

static STOP: AtomicBool = AtomicBool::new(false);

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGQUIT: i32 = 3;
const SIGTERM: i32 = 15;

extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
    fn geteuid() -> u32;
}

pub(crate) fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_signal(_sig: i32) {
    request_stop();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    P2p,
    Lan,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RolePref {
    Auto,
    Go,
    Client,
}

impl RolePref {
    fn label(self) -> &'static str {
        match self {
            RolePref::Auto => "auto (be GO unless the phone insists on GO)",
            RolePref::Go => "GO (force PC as group owner)",
            RolePref::Client => "client (phone is group owner)",
        }
    }
}

struct Config {
    mode: Mode,
    iface: String,
    name: String,
    role: RolePref,
    subnet: String,
    no_dhcp: bool,
    debug: Option<PathBuf>,
    channel: Option<u32>,
    bind_ip: IpAddr,
    mice_port: u16,
    rtp_port: u16,
    peer: Option<String>,
    tuning: Tuning,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::P2p,
            iface: "p2p-dev-wlan0".to_string(),
            name: "Kali SmartView".to_string(),
            role: RolePref::Auto,
            subnet: "192.168.173".to_string(),
            no_dhcp: false,
            debug: None,
            channel: None,
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            mice_port: lan::DEFAULT_MICE_PORT,
            rtp_port: lan::DEFAULT_RTP_PORT,
            peer: None,
            tuning: Tuning {
                latency_ms: 50,
                sync: false,
                quality: Quality::P720,
                decoder: Decoder::Auto,
            },
        }
    }
}

fn usage() -> &'static str {
    "smartview-sink — Wi-Fi Direct / Miracast sink (Smart View receiver)

USAGE:
    sudo smartview-sink [OPTIONS]           # Wi-Fi Direct mode (Samsung Smart View)
    smartview-sink --mode lan [OPTIONS]     # Normal Wi-Fi LAN mode (MS-MICE)

OPTIONS:
    --mode <mode>        p2p | lan (default: p2p)
                           p2p = Wi-Fi Direct (required for Samsung Smart View)
                           lan = Normal Wi-Fi LAN via MS-MICE (no root needed;
                                 for Windows Win+K / GNOME Network Displays)
    --name <name>        Device name shown on the sender (default: Kali SmartView)
    --iface <iface>      wpa_supplicant P2P device interface (default: p2p-dev-wlan0)
    --role <mode>        auto | go | client (default: auto, p2p mode)
                           auto   = become GO unless the phone uses GO intent 15
                           go     = always try to be the group owner (DHCP server)
                           client = let the phone be group owner (DHCP client)
    --subnet <a.b.c>     /24 subnet for GO mode (default: 192.168.173)
    --no-dhcp            Only form the Wi-Fi Direct group (no IP/DHCP setup)
    --bind <ip>          Bind IP for LAN mode (default: 0.0.0.0)
    --mice-port <port>   MS-MICE TCP port for LAN mode (default: 7250)
    --rtp-port <port>    RTP/UDP receive port for LAN mode (default: 7236)
    --peer <ip>          Connect directly to a WFD RTSP source on LAN (skips mDNS)
    --debug <file>       Write detailed logs (and a .pcap packet capture) to <file>
    --quality <q>        720p | 1080p | max (default: 720p)
    --decoder <mode>     auto | hw | sw (default: auto; VA-API hardware decode
                           when available, with automatic software fallback)
    --latency <ms>       Jitter buffer, 20-2000 (default: 50)
    --sync               Sync video/audio to the pipeline clock (adds latency)
    --no-sync            Show frames on arrival, without audio/video sync (default)
    --channel <n>        2.4 GHz channel 1-13 (default: follow wlan0, else 6)
    -h, --help           Show this help

NOTES:
    Run as root (sudo) in p2p mode for IP address and DHCP setup.
    LAN mode (--mode lan) does not require root.
"
}

fn parse_config() -> Result<Option<Config>, String> {
    let mut cfg = Config::default();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return Ok(None);
            }
            "--mode" => {
                let value = args.next().ok_or("--mode requires a value")?;
                cfg.mode = match value.as_str() {
                    "p2p" | "wifi-direct" => Mode::P2p,
                    "lan" | "wifi" => Mode::Lan,
                    other => return Err(format!("unknown mode '{other}' (expected p2p or lan)")),
                };
            }
            "--bind" => {
                let value = args.next().ok_or("--bind requires an IP address")?;
                cfg.bind_ip = value
                    .parse::<IpAddr>()
                    .map_err(|_| format!("invalid --bind IP '{value}'"))?;
            }
            "--mice-port" => {
                cfg.mice_port = args
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|&p| p > 0)
                    .ok_or("--mice-port must be 1-65535")?;
            }
            "--rtp-port" => {
                cfg.rtp_port = args
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|&p| p > 0)
                    .ok_or("--rtp-port must be 1-65535")?;
            }
            "--peer" => {
                let value = args.next().ok_or("--peer requires an IP address")?;
                let value = value.trim().to_string();
                if value.is_empty() {
                    return Err("--peer must not be empty".to_string());
                }
                cfg.peer = Some(value);
            }
            "--name" => {
                let value = args.next().ok_or("--name requires a value")?;
                let value = value.trim();
                if value.is_empty() {
                    return Err("--name must not be empty".to_string());
                }
                if value.len() > 32 {
                    return Err("--name must be at most 32 bytes (WPS limit)".to_string());
                }
                if value.chars().any(|c| c.is_control()) {
                    return Err("--name must not contain control characters".to_string());
                }
                cfg.name = value.to_string();
            }
            "--iface" => {
                let value = args.next().ok_or("--iface requires a value")?;
                if value.is_empty() || value.contains('/') {
                    return Err("invalid --iface value".to_string());
                }
                cfg.iface = value;
            }
            "--role" => {
                let value = args.next().ok_or("--role requires a value")?;
                cfg.role = match value.as_str() {
                    "auto" => RolePref::Auto,
                    "go" => RolePref::Go,
                    "client" => RolePref::Client,
                    other => return Err(format!("unknown role '{other}' (expected auto, go or client)")),
                };
            }
            "--subnet" => {
                let value = args.next().ok_or("--subnet requires a value")?;
                validate_subnet(&value)?;
                cfg.subnet = value;
            }
            "--no-dhcp" => cfg.no_dhcp = true,
            "--sync" => cfg.tuning.sync = true,
            "--no-sync" => cfg.tuning.sync = false,
            "--quality" => {
                cfg.tuning.quality = match args.next().as_deref() {
                    Some("720p") => Quality::P720,
                    Some("1080p") => Quality::P1080,
                    Some("max") => Quality::Max,
                    _ => return Err("--quality must be 720p, 1080p or max".to_string()),
                };
            }
            "--decoder" => {
                cfg.tuning.decoder = match args.next().as_deref() {
                    Some("auto") => Decoder::Auto,
                    Some("hw") => Decoder::Hw,
                    Some("sw") => Decoder::Sw,
                    _ => return Err("--decoder must be auto, hw or sw".to_string()),
                };
            }
            "--latency" => {
                cfg.tuning.latency_ms = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|v| (20..=2000).contains(v))
                    .ok_or("--latency must be 20-2000")?;
            }
            "--channel" => {
                let value = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|v| (1..=13).contains(v))
                    .ok_or("--channel must be 1-13")?;
                cfg.channel = Some(value);
            }
            "--debug" => {
                let value = args.next().ok_or("--debug requires a file name")?;
                cfg.debug = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Some(cfg))
}

fn validate_subnet(subnet: &str) -> Result<(), String> {
    let parts: Vec<&str> = subnet.split('.').collect();
    if parts.len() != 3 {
        return Err(format!("invalid --subnet '{subnet}' (expected three octets, e.g. 192.168.173)"));
    }
    for part in parts {
        let octet: u16 = part
            .parse()
            .map_err(|_| format!("invalid --subnet '{subnet}' (not a number: '{part}')"))?;
        if octet > 255 {
            return Err(format!("invalid --subnet '{subnet}' (octet out of range)"));
        }
    }
    Ok(())
}

#[derive(Default)]
#[derive(Debug)]
struct Prev {
    device_name: Option<String>,
    config_methods: Option<String>,
    go_intent: Option<String>,
    wifi_display: Option<String>,
    wfd_ie: Option<String>,
    persistent_reconnect: Option<String>,
    oper_channel: Option<String>,
    oper_reg_class: Option<String>,
    listen_channel: Option<String>,
    listen_reg_class: Option<String>,
}

fn get_var(cmd: &WpaCtrl, name: &str) -> Option<String> {
    match cmd.command(&format!("GET {name}")) {
        Ok(reply) => {
            let value = reply.trim();
            if value.is_empty() || value == "FAIL" {
                None
            } else {
                Some(value.to_string())
            }
        }
        Err(_) => None,
    }
}

fn capture_prev(cmd: &WpaCtrl) -> Prev {
    let wfd_ie = match cmd.command("WFD_SUBELEM_GET 0") {
        Ok(reply) => {
            let value = reply.trim();
            if value.is_empty() || value == "FAIL" {
                None
            } else {
                Some(value.to_string())
            }
        }
        Err(_) => None,
    };
    Prev {
        device_name: get_var(cmd, "device_name"),
        config_methods: get_var(cmd, "config_methods"),
        go_intent: get_var(cmd, "p2p_go_intent"),
        wifi_display: get_var(cmd, "wifi_display"),
        wfd_ie,
        persistent_reconnect: get_var(cmd, "persistent_reconnect"),
        oper_channel: get_var(cmd, "p2p_oper_channel"),
        oper_reg_class: get_var(cmd, "p2p_oper_reg_class"),
        listen_channel: get_var(cmd, "p2p_listen_channel"),
        listen_reg_class: get_var(cmd, "p2p_listen_reg_class"),
    }
}

fn restore_settings(cmd: &WpaCtrl, prev: &Prev) {
    let set = |name: &str, value: &Option<String>| {
        // Sending an empty value (`SET name `) fails in wpa_supplicant and
        // leaves the previous value active; only restore known values.
        let Some(value) = value.as_deref() else {
            return;
        };
        if value.is_empty() {
            return;
        }
        match cmd.command(&format!("SET {name} {value}")) {
            Ok(v) => logln!("[wpa] restore SET {name} {value} -> {}", v.trim()),
            Err(e) => logln!("[wpa] restore SET {name} {value} error: {e}"),
        }
    };
    set("wifi_display", &prev.wifi_display);
    set("device_name", &prev.device_name);
    set("config_methods", &prev.config_methods);
    set("p2p_go_intent", &prev.go_intent);
    set("persistent_reconnect", &prev.persistent_reconnect);
    // Restore the operating channel pair together so the change handler does
    // not see a half-updated configuration.
    set("p2p_oper_reg_class", &prev.oper_reg_class);
    set("p2p_oper_channel", &prev.oper_channel);
    set("p2p_listen_reg_class", &prev.listen_reg_class);
    set("p2p_listen_channel", &prev.listen_channel);

    match prev.wfd_ie.as_deref() {
        Some(wfd) if !wfd.is_empty() => {
            let _ = cmd.command(&format!("WFD_SUBELEM_SET 0 {wfd}"));
        }
        _ => {
            let _ = cmd.command("WFD_SUBELEM_SET 0 ");
        }
    }
}

fn reply_ok(reply: &str) -> bool {
    reply.lines().any(|line| line.trim() == "OK")
}

fn must_ok(cmd: &WpaCtrl, command: &str) -> Result<(), String> {
    let reply = cmd
        .command(command)
        .map_err(|e| format!("{command}: {e}"))?;
    if reply_ok(&reply) {
        Ok(())
    } else {
        Err(format!("{command} -> {}", reply.trim()))
    }
}

fn dump_wpa_state(cmd: &WpaCtrl, tag: &str) {
    if !debug_enabled() {
        return;
    }
    let status = cmd.command("STATUS").unwrap_or_default();
    let summary: Vec<&str> = status
        .lines()
        .filter(|l| {
            let l = l.trim();
            l.starts_with("p2p_")
                || l.starts_with("wpa_state")
                || l.starts_with("wifi_display")
                || l.starts_with("address=")
                || l.starts_with("freq=")
                || l.starts_with("ssid=")
                || l.starts_with("mode=")
        })
        .collect();
    logln!("[wpa] state[{tag}]: {}", summary.join(" | "));
    for name in [
        "wifi_display",
        "device_name",
        "device_type",
        "config_methods",
        "p2p_go_intent",
        "persistent_reconnect",
        "p2p_state",
    ] {
        match cmd.command(&format!("GET {name}")) {
            Ok(v) => logln!("[wpa]   GET {name} -> {}", v.trim()),
            Err(e) => logln!("[wpa]   GET {name} error: {e}"),
        }
    }
    match cmd.command("WFD_SUBELEM_GET 0") {
        Ok(v) => logln!("[wpa]   WFD_SUBELEM_GET 0 -> {}", v.trim()),
        Err(e) => logln!("[wpa]   WFD_SUBELEM_GET 0 error: {e}"),
    }
}

fn dump_wlan_station(wlan: &str, tag: &str) {
    if let Ok(c) = WpaCtrl::open(wlan) {
        if let Ok(status) = c.command("STATUS") {
            let summary: Vec<&str> = status
                .lines()
                .filter(|l| {
                    let l = l.trim();
                    l.starts_with("wpa_state=")
                        || l.starts_with("ssid=")
                        || l.starts_with("freq=")
                        || l.starts_with("key_mgmt=")
                })
                .collect();
            logln!("[wpa] station[{tag}] {wlan}: {}", summary.join(" | "));
        }
    }
}

fn radio_work_show(cmd_p2p: &WpaCtrl, p2p_iface: &str, tag: &str) -> bool {
    let wlan_if = p2p_iface.strip_prefix("p2p-dev-").unwrap_or(p2p_iface);
    let mut stuck = false;
    for iface in [p2p_iface, wlan_if] {
        let reply = if iface == p2p_iface {
            cmd_p2p.command("RADIO_WORK show")
        } else {
            match WpaCtrl::open(iface) {
                Ok(c) => c.command("RADIO_WORK show"),
                Err(e) => {
                    logln!("[wpa] RADIO_WORK[{tag}] {iface}: open failed: {e}");
                    continue;
                }
            }
        };
        match reply {
            Ok(text) => {
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                logln!(
                    "[wpa] RADIO_WORK[{tag}] {iface}: {} item(s)",
                    lines.len()
                );
                for line in lines.iter().take(25) {
                    logln!("[wpa]   {line}");
                    let parts: Vec<&str> = line.rsplitn(4, ':').collect();
                    if parts.len() == 4 {
                        let started = parts[1];
                        let age: f64 = parts[0].parse().unwrap_or(0.0);
                        if started == "1" && age > 5.0 {
                            stuck = true;
                            elogln!(
                                "[wpa] stuck radio work on {iface}: {line} (started, age {age:.1}s)"
                            );
                        }
                    }
                }
                if lines.len() > 25 {
                    logln!("[wpa]   ... {} more item(s)", lines.len() - 25);
                }
            }
            Err(e) => logln!("[wpa] RADIO_WORK[{tag}] {iface}: error: {e}"),
        }
    }
    stuck
}

fn station_iface(p2p_iface: &str) -> &str {
    p2p_iface.strip_prefix("p2p-dev-").unwrap_or(p2p_iface)
}

/// (listen channel, group channel).  Sharing the channel of the normal Wi-Fi
/// connection avoids the single radio hopping between two channels.
fn pick_channels(requested: Option<u32>, station_freq: Option<u32>) -> (u32, u32) {
    let station = station_freq
        .filter(|f| (2412..=2472).contains(f))
        .map(|f| (f - 2407) / 5);
    let oper = requested.or(station).unwrap_or(6);
    let listen = if matches!(oper, 1 | 6 | 11) { oper } else { 6 };
    (listen, oper)
}

fn wlan_station_freq(wlan_if: &str) -> Option<u32> {
    let c = WpaCtrl::open(wlan_if).ok()?;
    let status = c.command("STATUS").ok()?;
    for line in status.lines() {
        if let Some(v) = line.trim().strip_prefix("freq=") {
            return v.trim().parse().ok();
        }
    }
    None
}

fn configure_sink(cmd: &WpaCtrl, cfg: &Config, listen: u32, oper: u32) -> Result<(), String> {
    // Start from a clean P2P state on the existing interface.  This does not
    // touch the normal station connection on wlan0.
    for c in ["P2P_CANCEL", "P2P_STOP_FIND", "P2P_FLUSH"] {
        match cmd.command(c) {
            Ok(v) => logln!("[wpa] {c} -> {}", v.trim()),
            Err(e) => logln!("[wpa] {c} error: {e}"),
        }
    }
    dump_wpa_state(cmd, "before-configure");

    // Force a clean WFD state transition in case a previous run left
    // wifi_display enabled and wpa_supplicant skips re-attaching the WFD IE.
    let _ = cmd.command("SET wifi_display 0");
    must_ok(cmd, "SET wifi_display 1")?;
    must_ok(cmd, &format!("SET device_name {}", cfg.name))?;
    // 7-0050F204-1 = Display category (looks like a TV / projector to Smart View)
    must_ok(cmd, &format!("SET device_type {DEVICE_TYPE}"))?;
    must_ok(cmd, "SET config_methods pbc")?;
    let intent = match cfg.role {
        RolePref::Client => 0,
        RolePref::Auto | RolePref::Go => 15,
    };
    must_ok(cmd, &format!("SET p2p_go_intent {intent}"))?;

    // Android phones remember the last GO they connected to as a persistent
    // group and first try to re-invite it.  With persistent_reconnect=0 the
    // supplicant answers P2P_SC_FAIL_INFO_CURRENTLY_UNAVAILABLE, which makes
    // Android abort instead of falling back to a fresh GO negotiation.  With
    // it enabled, the phone gets P2P_SC_FAIL_UNKNOWN_GROUP, drops us from its
    // stale persistent group, and immediately starts GO negotiation.
    must_ok(cmd, "SET persistent_reconnect 1")?;

    // The QCA9377's regulatory rules mark all 5 GHz channels passive-scan
    // only, so wpa_supplicant rejects a P2P GO / GO negotiation on 5 GHz
    // (FAIL-CHANNEL-UNSUPPORTED).  Stay on 2.4 GHz; see pick_channels().
    must_ok(cmd, "SET p2p_oper_reg_class 81")?;
    must_ok(cmd, &format!("SET p2p_oper_channel {oper}"))?;
    must_ok(cmd, "SET p2p_listen_reg_class 81")?;
    must_ok(cmd, &format!("SET p2p_listen_channel {listen}"))?;

    // WFD Device Information subelement:
    //   0006             subelement id 0, length 6
    //   0011             primary sink + WFD session available
    //   1c44             RTSP control port 7236
    //   00c8             max throughput 200 Mbps
    must_ok(cmd, &format!("WFD_SUBELEM_SET 0 {WFD_SUBELEM}"))?;
    Ok(())
}

struct DebugCapture {
    child: std::process::Child,
    path: PathBuf,
    log_path: PathBuf,
    tool: String,
    reported_exit: bool,
}

impl DebugCapture {
    fn candidates(ifname: &str) -> Vec<(&'static str, Vec<String>)> {
        // Include DHCP, ARP, ICMP and RTSP/RTP on every interface so we can
        // see whether the phone even reaches the IP layer and which local
        // address/port it tries to reach.
        let filter = "(tcp port 7236) or (udp port 7236) or (port 67) or (port 68) or arp or icmp";
        let is_root = unsafe { geteuid() } == 0;
        let mut list: Vec<(&'static str, Vec<String>)> = Vec::new();
        if is_root {
            list.push((
                "tcpdump",
                vec![
                    "-i".into(),
                    "any".into(),
                    "-n".into(),
                    "-s".into(),
                    "0".into(),
                    "-U".into(),
                    filter.into(),
                ],
            ));
        }
        list.push((
            "dumpcap",
            vec![
                "-i".into(),
                ifname.into(),
                "-f".into(),
                filter.into(),
                "-a".into(),
                "duration:900".into(),
            ],
        ));
        list.push((
            "dumpcap",
            vec![
                "-i".into(),
                "any".into(),
                "-f".into(),
                filter.into(),
                "-a".into(),
                "duration:900".into(),
            ],
        ));
        list
    }

    fn start(ifname: &str, debug_file: &Path) -> Option<Self> {
        if !debug_enabled() {
            return None;
        }
        let path = debug_file.with_extension("pcap");
        let log_path = debug_file.with_extension("capture.log");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&log_path);

        for (tool, args) in Self::candidates(ifname) {
            let _ = std::fs::remove_file(&path);
            let log_file = match std::fs::File::create(&log_path) {
                Ok(f) => f,
                Err(e) => {
                    elogln!("[debug] cannot create {}: {e}", log_path.display());
                    return None;
                }
            };
            let log_err = match log_file.try_clone() {
                Ok(f) => f,
                Err(_) => continue,
            };
            let mut cmd = std::process::Command::new(tool);
            cmd.args(&args)
                .arg("-w")
                .arg(&path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(log_file))
                .stderr(std::process::Stdio::from(log_err));
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    elogln!("[debug] could not start {tool}: {e}");
                    continue;
                }
            };
            std::thread::sleep(std::time::Duration::from_millis(400));
            match child.try_wait() {
                Ok(None) => {
                    logln!(
                        "[debug] packet capture via {tool} -i {} -> {} (stderr: {})",
                        { args.get(1).map(String::as_str).unwrap_or("?") },
                        path.display(),
                        log_path.display()
                    );
                    return Some(Self {
                        child,
                        path,
                        log_path,
                        tool: tool.to_string(),
                        reported_exit: false,
                    });
                }
                Ok(Some(status)) => {
                    let detail = std::fs::read_to_string(&log_path)
                        .unwrap_or_default()
                        .trim()
                        .replace('\n', " | ");
                    elogln!(
                        "[debug] {tool} exited immediately ({status}): {}",
                        if detail.is_empty() { "<no output>" } else { &detail }
                    );
                }
                Err(e) => {
                    elogln!("[debug] could not poll {tool}: {e}");
                }
            }
        }
        elogln!("[debug] packet capture could not be started; continuing without .pcap");
        // Still try to make sure a stale log is readable.
        let _ = std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o644));
        None
    }

    fn note_permissions(&self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::set_permissions(&self.log_path, std::fs::Permissions::from_mode(0o644));
    }

    /// Detect a capture process that died mid-run and report why.
    fn check_health(&mut self) {
        if self.reported_exit {
            return;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reported_exit = true;
                let detail = std::fs::read_to_string(&self.log_path)
                    .unwrap_or_default()
                    .trim()
                    .lines()
                    .rev()
                    .take(3)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ");
                elogln!(
                    "[debug] packet capture ({}) exited: {status}; log: {}",
                    self.tool,
                    if detail.is_empty() { "<empty>" } else { &detail }
                );
                self.note_permissions();
            }
            Ok(None) => {}
            Err(e) => {
                self.reported_exit = true;
                elogln!("[debug] capture wait failed: {e}");
            }
        }
    }

    fn stop(mut self) {
        // Ask tcpdump/dumpcap to exit cleanly so it flushes its capture
        // buffer; fall back to SIGKILL only if it does not exit promptly.
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGTERM: i32 = 15;
        unsafe {
            kill(self.child.id() as i32, SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(30)),
            }
        }
        self.note_permissions();
        match std::fs::metadata(&self.path) {
            Ok(m) if m.len() > 0 => logln!(
                "[debug] packet capture saved: {} ({} bytes)",
                self.path.display(),
                m.len()
            ),
            _ => {
                let detail = std::fs::read_to_string(&self.log_path)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                elogln!(
                    "[debug] packet capture file {} missing/empty; capture log: {}",
                    self.path.display(),
                    if detail.is_empty() { "<empty>" } else { &detail }
                );
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Negotiating,
    Active,
}

fn station_stats(ifname: &str) -> String {
    let read = |name: &str| {
        std::fs::read_to_string(format!("/sys/class/net/{ifname}/statistics/{name}"))
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|_| "?".to_string())
    };
    format!("rx_packets={} tx_packets={}", read("rx_packets"), read("tx_packets"))
}

struct App {
    cfg: Config,
    cmd: WpaCtrl,
    mon: WpaCtrl,
    prev: Prev,
    phase: Phase,
    group_if: Option<String>,
    group_if_sys_path: Option<PathBuf>,
    group_role: Option<String>,
    net: Option<GroupNet>,
    rtsp: Option<RtspSink>,
    capture: Option<DebugCapture>,
    group_started_at: Option<Instant>,
    station_connected_at: Option<Instant>,
    any_peer_seen: bool,
    radio_recovery_tried: bool,
    last_radio_check: Option<Instant>,
    pending_peer: Option<(String, Instant)>,
    last_go_neg: Option<(String, Instant)>,
    last_find: Option<Instant>,
    active_scan: bool,
    find_started: Option<Instant>,
    seen_peers: HashMap<String, Instant>,
    nudge_target: Option<(String, Instant)>,
    last_nudge: Option<Instant>,
    go_freq: u32,
    probe_soon: bool,
    nudges_left: u8,
    relisten_at: Option<Instant>,
    wlan_power_save: bool,
    old_rmem: Option<String>,
    quit: bool,
}

impl App {
    fn start_find(&mut self, announce: bool) {
        // Spend most of the idle time in Listen state: that makes us easy
        // for the phone's Smart View scan to find and answer.  P2P_FIND is
        // used periodically (see start_active_scan) because phones that have
        // just finished a Miracast session often stop probing and only listen
        // on their own channel -- we have to probe them to be seen again.
        // `P2P_LISTEN 0` stays in Listen state (wpa_supplicant maps 0 to one
        // hour).  Fall back to P2P_FIND only if the supplicant refuses.
        if announce {
            self.probe_soon = true;
        }
        let mut result = self.cmd.command("P2P_LISTEN 0");
        let mut mode = "P2P_LISTEN";
        if !matches!(&result, Ok(reply) if reply_ok(reply)) {
            result = self.cmd.command("P2P_FIND 0 type=social");
            mode = "P2P_FIND";
        }
        self.last_find = Some(Instant::now());
        self.active_scan = mode == "P2P_FIND";
        self.find_started = if self.active_scan { Some(Instant::now()) } else { None };
        match result {
            Ok(reply) if reply_ok(&reply) => {
                if announce {
                    logln!(
                        "[p2p] advertising as WFD sink ({mode}); waiting for phone to pick '{}' in Smart View...",
                        self.cfg.name
                    );
                }
            }
            Ok(reply) => {
                if announce {
                    logln!("[p2p] {mode} reply: {}", reply.trim());
                }
            }
            Err(e) => {
                if announce {
                    elogln!("[p2p] {mode} error: {e}");
                }
            }
        }
    }

    fn start_active_scan(&mut self) {
        // Actively probe the social channels (including the phone's listen
        // channel) for a few seconds.  A phone sitting in Listen state or
        // trying to rejoin a remembered group will answer and see our WFD
        // sink in Smart View, even if it never sends Probe Requests itself.
        // Social channels only: a full scan takes seconds, during which we
        // cannot be discovered and the normal Wi-Fi connection stalls.
        self.probe_soon = false;
        match self.cmd.command("P2P_FIND 3 type=social") {
            Ok(reply) if reply_ok(&reply) => {
                logln!("[p2p] active discovery scan (P2P_FIND) to probe phones that are only listening...");
                self.active_scan = true;
                self.find_started = Some(Instant::now());
                self.last_find = Some(Instant::now());
            }
            Ok(reply) => {
                logln!("[p2p] P2P_FIND refused: {}", reply.trim());
                self.last_find = Some(Instant::now());
            }
            Err(e) => {
                logln!("[p2p] P2P_FIND error: {e}");
                self.last_find = Some(Instant::now());
            }
        }
    }

    fn handle_raw(&mut self, raw: &str) {
        for line in raw.lines() {
            let Some((name, args)) = parse_event(line) else {
                continue;
            };
            if debug_enabled() {
                logln!("[wpa-event] {name} {args}");
            }
            self.handle_event(name, args);
        }
    }

    fn handle_event(&mut self, name: &str, args: &str) {
        match name {
            "P2P-GO-NEG-REQUEST" => self.on_go_neg_request(args),
            "P2P-GO-NEG-SUCCESS" => {
                logln!("[p2p] GO negotiation succeeded: {args}");
                self.phase = Phase::Negotiating;
            }
            "P2P-GO-NEG-FAILURE" => self.on_failure(name, args),
            "P2P-GROUP-FORMATION-FAILURE" => self.on_failure(name, args),
            "P2P-GROUP-STARTED" => self.on_group_started(args),
            "P2P-GROUP-REMOVED" => self.on_group_removed(args),
            "P2P-DEVICE-FOUND" => self.on_device_found(args),
            "P2P-PROV-DISC-PBC-REQ" => {
                let mac = args.split_whitespace().next().unwrap_or("?");
                logln!("[p2p] provision discovery (PBC) from {mac}");
                if self.phase == Phase::Active && self.group_if.is_some() {
                    // Android sends extra Provision Discovery (PBC) requests
                    // while the WFD/RTSP session is being set up.  Never tear
                    // down a live group because of a repeated provision
                    // discovery request -- that kills the RTSP connection.
                    logln!("[p2p] ignoring repeated provisioning request while group is active");
                }
            }
            "P2P-INVITATION-RECEIVED" => self.on_invitation(args),
            "P2P-INVITATION-RESULT" => {
                logln!("[p2p] invitation result: {args}");
            }
            "P2P-FIND-STOPPED" => {
                // The periodic active scan finished: go back to Listen state
                // so the phone's Smart View probes are received.  Any other
                // stop while idle is handled by tick() re-issuing Listen.
                if self.phase == Phase::Idle && self.group_if.is_none() {
                    if self.active_scan {
                        self.active_scan = false;
                        self.find_started = None;
                        self.start_find(false);
                    } else {
                        self.last_find = None;
                    }
                }
            }
            "AP-STA-CONNECTED" => {
                logln!("[p2p] station connected: {args}");
                self.station_connected_at = Some(Instant::now());
            }
            "AP-STA-DISCONNECTED" => {
                logln!("[p2p] station disconnected: {args}");
                if self.phase == Phase::Active && self.group_if.is_some() {
                    // The phone left the group (for example after the Miracast
                    // RTSP setup timed out).  Drop the now-useless GO interface
                    // and advertise again immediately, otherwise the phone can
                    // never discover/reconnect while the stale group exists.
                    logln!("[p2p] phone left the group; removing stale group and re-advertising");
                    self.teardown_group();
                    self.start_find(true);
                }
            }
            "CTRL-EVENT-TERMINATING" => {
                logln!("[wpa] wpa_supplicant is terminating");
                self.quit = true;
            }
            _ => {}
        }
    }

    fn on_device_found(&mut self, args: &str) {
        let Some(mac) = args.split_whitespace().next() else {
            return;
        };
        // Only announce devices that advertise Wi-Fi Display.
        if !args.contains("wfd_dev_info=") {
            return;
        }
        let now = Instant::now();
        // Remember the peer so tick() can nudge it with a Provision Discovery
        // Request: a phone that finished a Miracast session often stops
        // sending Probe Requests and only sits in Listen state.  Its supplicant
        // answers our probes but does not report us to Android's Smart View UI
        // for probe-request-only frames; a PD Request makes it call
        // p2p_add_device() -> P2P-DEVICE-FOUND, so the phone lists us again.
        if self.nudge_target.as_ref().map_or(true, |(m, _)| m != mac) {
            self.nudges_left = 3;
        }
        self.nudge_target = Some((mac.to_string(), now));
        if let Some(previous) = self.seen_peers.get(mac) {
            if now.duration_since(*previous) < Duration::from_secs(20) {
                return;
            }
        }
        self.seen_peers.insert(mac.to_string(), now);
        self.any_peer_seen = true;
        let friendly = arg_value(args, "name").unwrap_or("(unknown)");
        let wfd = arg_value(args, "wfd_dev_info").unwrap_or("?");
        logln!("[p2p] saw WFD device '{friendly}' ({mac}) wfd_dev_info={wfd}");
    }

    fn on_invitation(&mut self, args: &str) {
        let Some(sa) = arg_value(args, "sa").map(|s| s.to_string()).or_else(|| {
            args.split_whitespace().next().map(|s| s.to_string())
        }) else {
            return;
        };
        logln!("[p2p] invitation received: {args}");
        if self.group_if.is_some() {
            logln!("[p2p] invitation from {sa} while a group is active; tearing down old group");
            self.teardown_group();
        }
        let now = Instant::now();
        if let Some((last_mac, at)) = &self.last_go_neg {
            if *last_mac == sa && now.duration_since(*at) < Duration::from_secs(4) {
                return;
            }
        }
        // The phone is already running a GO and invited us to join its group
        // (typically with WPS PBC).  Join as a client.
        let bssid = arg_value(args, "bssid").unwrap_or(&sa).to_string();
        logln!("[p2p] accepting invitation from {sa} (GO bssid={bssid}); joining as client...");
        if let Err(e) = must_ok(&self.cmd, "SET p2p_go_intent 0") {
            elogln!("[p2p] could not set GO intent: {e}");
        }
        self.last_go_neg = Some((sa.clone(), now));
        // The join needs the GO's interface address (bssid=...), not the P2P
        // device address: wpa_supplicant looks up the target BSS by this MAC.
        let mut result = self.cmd.command(&format!("P2P_CONNECT {bssid} pbc join"));
        if !matches!(&result, Ok(reply) if reply_ok(reply)) {
            result = self.cmd.command(&format!("P2P_CONNECT {sa} pbc join"));
        }
        match result {
            Ok(reply) if reply_ok(&reply) => {
                self.phase = Phase::Negotiating;
                self.pending_peer = Some((sa, now));
                logln!("[p2p] P2P_CONNECT join sent; waiting for group formation...");
            }
            Ok(reply) => {
                elogln!("[p2p] P2P_CONNECT join failed: {}", reply.trim());
                self.last_go_neg = None;
                self.phase = Phase::Idle;
                self.pending_peer = None;
            }
            Err(e) => {
                elogln!("[p2p] P2P_CONNECT join error: {e}");
                self.last_go_neg = None;
                self.phase = Phase::Idle;
                self.pending_peer = None;
            }
        }
    }

    fn teardown_group(&mut self) {
        if let Some(capture) = self.capture.take() {
            capture.stop();
        }
        if let Some(rtsp) = self.rtsp.take() {
            drop(rtsp);
        }
        if let Some(net) = self.net.take() {
            net.stop();
        }
        if let Some(ifname) = self.group_if.take() {
            let _ = self.cmd.command(&format!("P2P_GROUP_REMOVE {ifname}"));
        }
        self.group_if_sys_path = None;
        self.group_role = None;
        self.phase = Phase::Idle;
        self.pending_peer = None;
        self.last_go_neg = None;
        self.last_find = None;
        self.active_scan = false;
        self.find_started = None;
        self.group_started_at = None;
        self.station_connected_at = None;
    }

    fn on_go_neg_request(&mut self, args: &str) {
        let Some(mac) = args.split_whitespace().next() else {
            return;
        };
        if self.group_if.is_some() {
            // The phone only sends a fresh GO negotiation request when it has
            // abandoned the previous session (e.g. after the Miracast RTSP
            // timeout).  Keeping the old group makes every reconnect attempt
            // bounce off "group already active", so drop it and start over.
            logln!("[p2p] new GO negotiation request from {mac} while a group is active; tearing down old group");
            self.teardown_group();
        }

        let now = Instant::now();
        if let Some((last_mac, at)) = &self.last_go_neg {
            if last_mac == mac && now.duration_since(*at) < Duration::from_secs(4) {
                return; // duplicate request while we are already answering
            }
        }

        let peer_intent: u8 = arg_value(args, "go_intent")
            .and_then(|v| v.parse().ok())
            .unwrap_or(7);

        let own_intent: u8 = match self.cfg.role {
            RolePref::Auto => {
                if peer_intent >= 15 {
                    0 // phone insists on being GO; let it win
                } else {
                    15 // otherwise make the PC the GO so it serves DHCP
                }
            }
            RolePref::Go => 15,
            RolePref::Client => 0,
        };

        let likely_role = if own_intent > peer_intent { "GO" } else { "client" };
        logln!(
            "[p2p] GO negotiation request from {mac} (peer go_intent={peer_intent}) -> accepting as {likely_role} (our go_intent={own_intent})"
        );

        if let Err(e) = must_ok(&self.cmd, &format!("SET p2p_go_intent {own_intent}")) {
            elogln!("[p2p] could not set GO intent: {e}");
        }

        self.last_go_neg = Some((mac.to_string(), now));
        // Force our chosen channel: an auto-selected social channel (1/6/11)
        // lands on a channel the phone's Wi-Fi radio is not on, and the phone
        // then only visits the group channel sporadically (ARP/TCP timeouts).
        match self
            .cmd
            .command(&format!(
                "P2P_CONNECT {mac} pbc go_intent={own_intent} freq={}",
                self.go_freq
            ))
        {
            Ok(reply) if reply_ok(&reply) => {
                self.phase = Phase::Negotiating;
                self.pending_peer = Some((mac.to_string(), now));
                logln!("[p2p] P2P_CONNECT sent; waiting for group formation...");
            }
            Ok(reply) => {
                elogln!("[p2p] P2P_CONNECT failed: {}", reply.trim());
                self.last_go_neg = None;
                self.phase = Phase::Idle;
                self.pending_peer = None;
            }
            Err(e) => {
                elogln!("[p2p] P2P_CONNECT error: {e}");
                self.last_go_neg = None;
                self.phase = Phase::Idle;
                self.pending_peer = None;
            }
        }
    }

    fn on_failure(&mut self, name: &str, args: &str) {
        logln!("[p2p] {name}: {args}");
        // A stale P2P-GROUP-FORMATION-FAILURE is sometimes emitted right
        // after P2P-GROUP-STARTED (e.g. after the supplicant's group-formation
        // timer fires late).  If we already have an active group interface,
        // do not tear it down on this event alone; P2P-GROUP-REMOVED or the
        // interface disappearing (handled in tick()) is authoritative.
        if name == "P2P-GROUP-FORMATION-FAILURE"
            && self.phase == Phase::Active
            && self.group_if.is_some()
        {
            logln!("[p2p] ignoring {name}: group is already active");
            return;
        }
        // Group formation failed (or the group tore down): clean up any
        // half-formed group so we go back to advertising instead of getting
        // stuck with a stale group_if.
        if let Some(capture) = self.capture.take() {
            capture.stop();
        }
        if let Some(rtsp) = self.rtsp.take() {
            drop(rtsp);
        }
        if let Some(net) = self.net.take() {
            net.stop();
        }
        if let Some(ifname) = self.group_if.take() {
            let _ = self.cmd.command(&format!("P2P_GROUP_REMOVE {ifname}"));
        }
        self.group_if_sys_path = None;
        self.group_role = None;
        self.phase = Phase::Idle;
        self.pending_peer = None;
        self.last_go_neg = None;
        self.last_find = None; // tick() restarts advertising
    }

    fn on_group_started(&mut self, args: &str) {
        self.group_started_at = Some(Instant::now());
        let parts = split_args(args);
        if parts.len() < 2 {
            elogln!("[p2p] malformed P2P-GROUP-STARTED: {args}");
            return;
        }
        let ifname = parts[0].clone();
        let role = parts[1].clone();
        if self.group_if.as_deref() == Some(ifname.as_str()) && self.phase == Phase::Active {
            return;
        }

        if let Some(net) = self.net.take() {
            net.stop();
        }

        let ssid = parts
            .iter()
            .find_map(|p| p.strip_prefix("ssid="))
            .unwrap_or("?");
        let freq = parts
            .iter()
            .find_map(|p| p.strip_prefix("freq="))
            .unwrap_or("?");
        logln!("[p2p] GROUP STARTED: interface={ifname} role={role} ssid={ssid} freq={freq}");

        self.group_if_sys_path = Some(PathBuf::from(format!("/sys/class/net/{ifname}")));
        self.group_if = Some(ifname.clone());
        self.group_role = Some(role.clone());
        self.phase = Phase::Active;
        self.pending_peer = None;
        self.active_scan = false;
        self.find_started = None;
        self.nudge_target = None;

        if unsafe { geteuid() } == 0 {
            net::disable_power_save(&ifname);
        }

        if self.cfg.no_dhcp {
            logln!("[net] IP/DHCP setup skipped (--no-dhcp)");
        } else {
            let result = if role == "GO" {
                GroupNet::start_go(&ifname, &self.cfg.subnet)
            } else {
                GroupNet::start_client(&ifname)
            };
            match result {
                Ok(net) => self.net = Some(net),
                Err(e) => elogln!("[net] setup failed: {e}"),
            }
        }

        if let Some(debug_file) = self.cfg.debug.clone() {
            self.capture = DebugCapture::start(&ifname, &debug_file);
        }

        logln!(
            "[smartview] Wi-Fi Direct link is up; waiting for phone DHCP lease to connect to its Miracast RTSP port 7236. Keep this running."
        );
    }

    fn on_group_removed(&mut self, args: &str) {
        let ifname = args.split_whitespace().next().unwrap_or("");
        logln!("[p2p] GROUP REMOVED: {args}");
        let matches = self.group_if.as_deref().map_or(true, |g| g == ifname);
        if matches {
            if let Some(capture) = self.capture.take() {
                capture.stop();
            }
            if let Some(rtsp) = self.rtsp.take() {
                drop(rtsp);
            }
            if let Some(net) = self.net.take() {
                net.stop();
            }
            self.group_if = None;
            self.group_if_sys_path = None;
            self.group_role = None;
            self.phase = Phase::Idle;
            self.pending_peer = None;
            self.last_go_neg = None;
            self.last_find = None; // tick() re-advertises immediately
            self.active_scan = false;
            self.find_started = None;
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();

        // Closing the video window disconnects only the current cast session.
        // Keep the process, wpa_supplicant settings and advertising alive so
        // the next phone connection works without restarting the sink.
        if rtsp::take_disconnect_request() {
            if self.phase == Phase::Active && self.group_if.is_some() {
                logln!(
                    "[smartview] video window closed; disconnecting cast session and waiting for next connection"
                );
                self.teardown_group();
                self.start_find(true);
            }
        }

        if let Some(capture) = self.capture.as_mut() {
            capture.check_health();
        }

        // While idle, if the phone never shows up, check the wpa_supplicant
        // radio-work queue for the known stuck-scan / roc wedge and try a
        // non-disruptive P2P-device flush on the p2p device interface.
        if self.phase == Phase::Idle
            && self.group_if.is_none()
            && !self.any_peer_seen
            && self
                .last_find
                .map_or(false, |t| now.duration_since(t) >= Duration::from_secs(6))
            && self
                .last_radio_check
                .map_or(true, |t| now.duration_since(t) >= Duration::from_secs(20))
        {
            self.last_radio_check = Some(now);
            let iface = &self.cfg.iface;
            logln!("[wpa] no WFD peer seen yet; inspecting radio work on {iface}");
            let _ = radio_work_show(&self.cmd, iface, "idle");
            let wlan = station_iface(iface);
            dump_wlan_station(wlan, "idle");
            if let Some(freq) = wlan_station_freq(wlan) {
                if freq < 2500 && freq != self.go_freq && !self.radio_recovery_tried {
                    self.radio_recovery_tried = true;
                    elogln!(
                        "[warn] {wlan} is on {freq} MHz but Wi-Fi Direct is on {} MHz; restart without --channel if the phone cannot see the sink.", self.go_freq
                    );
                }
            }
        }

        // If the phone associated but never obtained/used an IP (no DHCP
        // lease seen), the group is half-dead on the phone side. Tear it down
        // and let the phone reconnect instead of sitting stuck forever.
        if self.phase == Phase::Active
            && self.group_if.is_some()
            && self.rtsp.is_none()
            && self
                .station_connected_at
                .map_or(false, |t| now.duration_since(t) >= Duration::from_secs(20))
        {
            if let Some(ifname) = self.group_if.as_deref() {
                let detail = station_stats(ifname);
                logln!(
                    "[p2p] phone associated for 20s but no DHCP lease/RTSP attempt ({detail}); resetting group and re-advertising"
                );
            }
            self.teardown_group();
            // on_group_removed (or the next tick) will start listening again.
        }

        // The WFD source (phone) listens on TCP 7236; the sink must connect to
        // it once the group interface has an IP for the phone.
        if self.phase == Phase::Active && self.rtsp.is_none() && self.net.is_some() {
            if let Some(ifname) = self.group_if.as_deref() {
                let is_go = self.group_role.as_deref() == Some("GO");
                if let Some(peer_ip) = net::peer_ip(ifname, is_go) {
                    match RtspSink::start(&peer_ip, 7236, self.cfg.tuning) {
                        Ok(rtsp) => {
                            logln!("[rtsp] phone address on {ifname}: {peer_ip}");
                            self.rtsp = Some(rtsp);
                        }
                        Err(e) => elogln!("[rtsp] setup failed: {e}"),
                    }
                }
            }
        }

        // If the group interface vanished without a P2P-GROUP-REMOVED event,
        // recover rather than waiting forever.
        if let Some(sys_path) = self.group_if_sys_path.as_deref() {
            if !sys_path.exists() {
                if let Some(ifname) = self.group_if.take() {
                    logln!("[p2p] group interface {ifname} disappeared; re-advertising");
                }
                self.group_if_sys_path = None;
                if let Some(capture) = self.capture.take() {
                    capture.stop();
                }
                if let Some(rtsp) = self.rtsp.take() {
                    drop(rtsp);
                }
                if let Some(net) = self.net.take() {
                    net.stop();
                }
                self.group_role = None;
                self.phase = Phase::Idle;
                self.pending_peer = None;
                self.last_go_neg = None;
                self.last_find = None;
            }
        }

        if self.phase == Phase::Idle && self.group_if.is_none() {
            // Forget a phone that has not been seen for a while.
            if self.nudge_target.as_ref().is_some_and(|(_, t)| now.duration_since(*t) > Duration::from_secs(30)) {
                self.nudge_target = None;
            }
            // A provision discovery takes the radio off the listen channel.
            if self.relisten_at.is_some_and(|t| now >= t) {
                self.relisten_at = None;
                self.start_find(false);
            }
            if let Some((mac, t)) = self.nudge_target.as_ref() {
                let due = now.duration_since(*t) >= Duration::from_secs(2);
                let allowed = self
                    .last_nudge
                    .map_or(true, |n| now.duration_since(n) >= Duration::from_secs(9));
                if due && allowed {
                    let mac = mac.clone();
                    self.last_nudge = Some(now);
                    self.relisten_at = Some(now + Duration::from_millis(1500));
                    self.nudges_left = self.nudges_left.saturating_sub(1);
                    if self.nudges_left == 0 {
                        self.nudge_target = None;
                    }
                    let c = format!("P2P_PROV_DISC {mac} pbc");
                    match self.cmd.command(&c) {
                        Ok(v) if reply_ok(&v) => logln!(
                            "[p2p] provision discovery nudge sent to {mac} so the phone's Smart View lists the sink"
                        ),
                        Ok(v) => logln!("[p2p] provision discovery nudge to {mac}: {}", v.trim()),
                        Err(e) => logln!("[p2p] provision discovery nudge error: {e}"),
                    }
                }
            }
            match self.last_find {
                None => self.start_find(true),
                Some(t) if !self.active_scan
                    && self.relisten_at.is_none()
                    && now.duration_since(t)
                        >= Duration::from_secs(if self.probe_soon { 2 } else { 10 }) =>
                {
                    // Alternate short active scans with long Listen windows so
                    // discovery works in both directions: phones that probe
                    // are heard while we Listen, and phones that stopped
                    // probing (e.g. after a finished session) are probed by us.
                    self.start_active_scan();
                }
                Some(_) if self.active_scan
                    && self
                        .find_started
                        .map_or(true, |t| now.duration_since(t) >= Duration::from_secs(5)) =>
                {
                    // Safety net if P2P-FIND-STOPPED never arrived.
                    self.active_scan = false;
                    self.find_started = None;
                    self.start_find(false);
                }
                Some(t) if now.duration_since(t) >= Duration::from_secs(50 * 60) => {
                    // `P2P_LISTEN 0` runs for an hour; refresh well before.
                    self.start_find(true);
                }
                _ => {}
            }
        }

        if self.phase == Phase::Negotiating {
            if let Some((_, at)) = &self.pending_peer {
                if now.duration_since(*at) >= Duration::from_secs(20) {
                    logln!("[p2p] group formation timed out; cancelling and searching again");
                    let _ = self.cmd.command("P2P_CANCEL");
                    self.phase = Phase::Idle;
                    self.pending_peer = None;
                    self.last_go_neg = None;
                    self.last_find = None;
                }
            }
        }
    }

    fn cleanup(&mut self) {
        if let Some(capture) = self.capture.take() {
            capture.stop();
        }
        if let Some(rtsp) = self.rtsp.take() {
            drop(rtsp);
        }
        if let Some(net) = self.net.take() {
            net.stop();
        }
        if let Some(ifname) = self.group_if.take() {
            match self.cmd.command(&format!("P2P_GROUP_REMOVE {ifname}")) {
                Ok(v) => logln!("[wpa] P2P_GROUP_REMOVE {ifname} -> {}", v.trim()),
                Err(e) => logln!("[wpa] P2P_GROUP_REMOVE {ifname} error: {e}"),
            }
            // Wait for wpa_supplicant to finish tearing down the group
            // interface so a quick restart is not hit by a late
            // P2P-GROUP-REMOVED cancelling the new listen window.
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if !Path::new(&format!("/sys/class/net/{ifname}")).exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            logln!("[wpa] group interface {ifname} removed on cleanup");
        }
        let _ = self.cmd.command("P2P_CANCEL");
        let _ = self.cmd.command("P2P_STOP_FIND");
        dump_wpa_state(&self.cmd, "before-restore");
        restore_settings(&self.cmd, &self.prev);
        dump_wpa_state(&self.cmd, "after-restore");
        if self.wlan_power_save {
            net::set_power_save(station_iface(&self.cfg.iface), "on");
        }
        if let Some(old) = &self.old_rmem {
            net::restore_rmem_max(old);
        }
        self.mon.detach();
        if let Some(path) = &self.cfg.debug {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
        }
        logln!("[smartview] stopped; wpa_supplicant runtime settings restored");
    }
}

fn run(cfg: Config) -> Result<(), String> {
    if let Some(path) = &cfg.debug {
        init_debug_file(path)?;
        logln!("[debug] logging to {}", path.display());
        logln!("[debug] uid={} iface={} name={:?}", unsafe { geteuid() }, cfg.iface, cfg.name);
    }
    if cfg.mode == Mode::Lan {
        return lan::run_lan(lan::LanConfig {
            name: cfg.name,
            bind_ip: cfg.bind_ip,
            mice_port: cfg.mice_port,
            rtp_port: cfg.rtp_port,
            peer: cfg.peer,
            tuning: cfg.tuning,
        });
    }
    let mon = WpaCtrl::open(&cfg.iface).map_err(|e| e.to_string())?;
    let cmd = WpaCtrl::open(&cfg.iface).map_err(|e| e.to_string())?;

    let is_root = unsafe { geteuid() } == 0;
    let mut cfg = cfg;
    if !is_root && !cfg.no_dhcp {
        logln!("[warn] running without root: IP/DHCP setup is disabled.");
        logln!("[warn] re-run with sudo for the full group network setup.");
        cfg.no_dhcp = true;
    }

    if let Ok(status) = cmd.command("STATUS") {
        if let Some(mac) = status
            .lines()
            .find_map(|line| line.strip_prefix("p2p_device_address="))
        {
            logln!("[smartview] P2P device address: {mac}");
        }
    }

    let prev = capture_prev(&cmd);
    // Remove anything an earlier run left behind.
    let wlan = station_iface(&cfg.iface).to_string();
    if is_root {
        net::kill_stale_dnsmasq();
    }
    let group_prefix = format!("p2p-{wlan}-");
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for name in entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()) {
            if name.starts_with(&group_prefix) {
                logln!("[p2p] removing leftover group {name}");
                let _ = cmd.command(&format!("P2P_GROUP_REMOVE {name}"));
            }
        }
    }

    let (listen, oper) = pick_channels(cfg.channel, wlan_station_freq(&wlan));
    if let Err(e) = configure_sink(&cmd, &cfg, listen, oper) {
        restore_settings(&cmd, &prev);
        return Err(format!("failed to configure sink: {e}"));
    }
    if let Err(e) = mon.attach() {
        restore_settings(&cmd, &prev);
        return Err(format!("failed to attach event monitor: {e}"));
    }
    dump_wpa_state(&cmd, "after-configure");
    if debug_enabled() {
        logln!("[wpa] previous settings: {:?}", prev);
    }

    let wlan_power_save = is_root && net::disable_power_save(&wlan);
    let old_rmem = if is_root { net::raise_rmem_max() } else { None };

    logln!(
        "[smartview] sink '{}' ready on {} (role: {}; DHCP: {})",
        cfg.name,
        cfg.iface,
        cfg.role.label(),
        if cfg.no_dhcp { "off" } else { "on" }
    );
    logln!("[smartview] on the phone: open Smart View / Wireless display and select '{}'", cfg.name);
    logln!("[smartview] press Ctrl+C to stop");

    let mut app = App {
        cfg,
        cmd,
        mon,
        prev,
        phase: Phase::Idle,
        group_if: None,
        group_if_sys_path: None,
        group_role: None,
        net: None,
        rtsp: None,
        capture: None,
        group_started_at: None,
        station_connected_at: None,
        any_peer_seen: false,
        radio_recovery_tried: false,
        last_radio_check: None,
        pending_peer: None,
        last_go_neg: None,
        last_find: None,
        active_scan: false,
        find_started: None,
        seen_peers: HashMap::new(),
        nudge_target: None,
        last_nudge: None,
        go_freq: 2407 + 5 * oper,
        probe_soon: true,
        nudges_left: 0,
        relisten_at: None,
        wlan_power_save,
        old_rmem,
        quit: false,
    };
    logln!(
        "[smartview] Wi-Fi Direct: listen channel {listen}, group channel {oper} ({} MHz)",
        app.go_freq
    );

    while !STOP.load(Ordering::SeqCst) && !app.quit {
        // Poll briskly right after group formation so DHCP lease pickup starts
        // RTSP immediately; relax while streaming to minimize idle wakeups.
        let poll_timeout = match app.phase {
            Phase::Active if app.rtsp.is_none() => Duration::from_millis(100),
            Phase::Active => Duration::from_millis(400),
            Phase::Idle | Phase::Negotiating => Duration::from_millis(250),
        };
        match app.mon.recv_event(poll_timeout) {
            Ok(Some(raw)) => app.handle_raw(&raw),
            Ok(None) => {}
            Err(e) => {
                elogln!("[wpa] event socket error: {e}");
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        app.tick();
    }

    app.cleanup();
    Ok(())
}

fn main() {
    let cfg = match parse_config() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return,
        Err(e) => {
            elogln!("smartview-sink: {e}\n\n{}", usage());
            process::exit(2);
        }
    };

    unsafe {
        // SIGHUP: the terminal window was closed.
        signal(SIGHUP, on_signal as *const () as usize);
        signal(SIGQUIT, on_signal as *const () as usize);
        signal(SIGINT, on_signal as *const () as usize);
        signal(SIGTERM, on_signal as *const () as usize);
    }

    if let Err(e) = run(cfg) {
        elogln!("[smartview] error: {e}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_follows_2ghz_station() {
        assert_eq!(pick_channels(None, Some(2412)), (1, 1));
        assert_eq!(pick_channels(None, Some(2422)), (6, 3));
        assert_eq!(pick_channels(None, Some(5180)), (6, 6));
        assert_eq!(pick_channels(None, None), (6, 6));
        assert_eq!(pick_channels(Some(11), Some(2412)), (11, 11));
    }
}
