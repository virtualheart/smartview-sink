//! Group-interface network setup for the Wi-Fi Direct link.
//!
//! When the PC is P2P GO we assign a gateway address and run a tiny dnsmasq
//! DHCP server.  When the phone is GO we run dhcpcd as a client without
//! touching the default route, DNS or hostname.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGTERM: i32 = 15;
const PR_SET_PDEATHSIG: i32 = 1;
const UDP_RMEM: u64 = 4 * 1024 * 1024;
const RMEM_PATH: &str = "/proc/sys/net/core/rmem_max";

/// Have the kernel stop a helper process if we die without cleaning up.
pub fn die_with_parent(cmd: &mut Command) {
    extern "C" {
        fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
    }
    unsafe {
        cmd.pre_exec(|| {
            prctl(PR_SET_PDEATHSIG, SIGTERM as u64, 0, 0, 0);
            Ok(())
        });
    }
}

/// dnsmasq drops privileges (which clears the death signal), so stop any
/// instance left behind by an earlier run.
pub fn kill_stale_dnsmasq() {
    let Ok(entries) = fs::read_dir("/proc") else { return };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(raw) = fs::read(entry.path().join("cmdline")) else { continue };
        if raw.starts_with(b"dnsmasq\0")
            && contains_bytes(&raw, b"--interface=p2p-")
            && contains_bytes(&raw, b"smartview-dnsmasq-")
        {
            logln!("[net] stopping leftover DHCP server (pid {pid})");
            unsafe {
                kill(pid, SIGTERM);
            }
        }
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Turn Wi-Fi power saving off (it causes latency spikes).  Returns true if it
/// was on, so the caller can restore it.
pub fn disable_power_save(ifname: &str) -> bool {
    let Ok(out) = Command::new("iw").args(["dev", ifname, "get", "power_save"]).output() else {
        logln!("[net] 'iw' not available; leaving power saving unchanged");
        return false;
    };
    let was_on = String::from_utf8_lossy(&out.stdout).contains("Power save: on");
    if was_on {
        set_power_save(ifname, "off");
    }
    was_on
}

pub fn set_power_save(ifname: &str, mode: &str) {
    match Command::new("iw").args(["dev", ifname, "set", "power_save", mode]).status() {
        Ok(s) if s.success() => logln!("[net] {ifname}: power_save {mode}"),
        _ => logln!("[net] {ifname}: could not set power_save {mode}"),
    }
}

/// Enlarge the UDP receive limit so packet bursts are not dropped.  Returns
/// the previous value if it was changed.
pub fn raise_rmem_max() -> Option<String> {
    let old = fs::read_to_string(RMEM_PATH).ok()?.trim().to_string();
    if old.parse::<u64>().ok()? >= UDP_RMEM {
        return None;
    }
    fs::write(RMEM_PATH, UDP_RMEM.to_string()).ok()?;
    Some(old)
}

pub fn restore_rmem_max(old: &str) {
    let _ = fs::write(RMEM_PATH, old);
}

pub enum GroupNet {
    /// PC is group owner: interface has the gateway IP and we serve DHCP.
    Go { ifname: String, child: Child },
    /// Phone is group owner: we obtain a lease from the phone's DHCP server.
    Client { ifname: String, child: Child },
}

impl GroupNet {
    pub fn start_go(ifname: &str, subnet: &str) -> Result<Self, String> {
        let gateway = format!("{subnet}.1");
        let cidr = format!("{gateway}/24");
        let range = format!("{subnet}.10,{subnet}.50,255.255.255.0,12h");
        let leasefile = runtime_path(&format!("smartview-lease-{ifname}"));
        let pidfile = runtime_path(&format!("smartview-dnsmasq-{ifname}.pid"));

        run_ip(&["link", "set", "dev", ifname, "up"])?;
        // Replace any stale address left over from an earlier run.
        run_ip(&["addr", "replace", &cidr, "dev", ifname])?;

        // dnsmasq drops privileges, so make the lease file writable for it.
        let _ = fs::remove_file(&leasefile);
        if let Ok(file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&leasefile)
        {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o666));
        }

        let args = vec![
            "--no-daemon".to_string(),
            "--bind-interfaces".to_string(),
            format!("--interface={ifname}"),
            "--except-interface=lo".to_string(),
            "--port=0".to_string(),
            "--no-resolv".to_string(),
            "--no-hosts".to_string(),
            format!("--dhcp-range={range}"),
            format!("--dhcp-option=option:router,{gateway}"),
            format!("--dhcp-leasefile={}", leasefile.display()),
            format!("--pid-file={}", pidfile.display()),
            "--dhcp-authoritative".to_string(),
            "--log-facility=-".to_string(),
        ];

        let child = spawn_logged("dnsmasq", &args, "dhcp")?;
        logln!("[net] {ifname}: {cidr}, DHCP {range} (dnsmasq pid {})", child.id());
        Ok(Self::Go {
            ifname: ifname.to_string(),
            child,
        })
    }

    pub fn start_client(ifname: &str) -> Result<Self, String> {
        run_ip(&["link", "set", "dev", ifname, "up"])?;

        let args = vec![
            "-B".to_string(),            // stay in foreground (we supervise it)
            "-4".to_string(),            // IPv4 only
            "-L".to_string(),            // no IPv4 link-local fallback
            "-w".to_string(),            // wait until a lease is obtained
            "-t".to_string(),
            "30".to_string(),
            "-f".to_string(),
            "/dev/null".to_string(),     // ignore /etc/dhcpcd.conf
            "--noipv6".to_string(),
            "--noipv6rs".to_string(),
            "--nogateway".to_string(),   // keep the user's normal default route
            "--nohook".to_string(),
            "resolv.conf".to_string(),
            "--nohook".to_string(),
            "hostname".to_string(),
            "--nohook".to_string(),
            "ntp".to_string(),
            "--nohook".to_string(),
            "wpa_supplicant".to_string(),
            ifname.to_string(),
        ];

        let child = spawn_logged("dhcpcd", &args, "dhcpcd")?;
        logln!("[net] {ifname}: requesting a DHCP lease from the phone (dhcpcd pid {})", child.id());
        Ok(Self::Client {
            ifname: ifname.to_string(),
            child,
        })
    }

    pub fn stop(mut self) {
        match &mut self {
            GroupNet::Go { ifname, child } => {
                logln!("[net] stopping DHCP server on {ifname}");
                terminate(child);
            }
            GroupNet::Client { ifname, child } => {
                logln!("[net] stopping DHCP client on {ifname}");
                terminate(child);
                // Best-effort cleanup of any dhcpcd state/addresses.
                let _ = Command::new("dhcpcd")
                    .args(["-x", ifname])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let ifname = match &self {
            GroupNet::Go { ifname, .. } | GroupNet::Client { ifname, .. } => ifname.clone(),
        };
        // The group interface normally disappears when the P2P group is
        // removed; flushing here keeps things tidy if it lingers.
        let _ = run_ip(&["addr", "flush", "dev", &ifname]);
    }
}

/// IPv4 address of the peer on the P2P group interface, learned from the
/// dnsmasq lease file (PC is GO) or from the kernel neighbor table.
pub fn peer_ip(ifname: &str, is_go: bool) -> Option<String> {
    if is_go {
        let lease = runtime_path(&format!("smartview-lease-{ifname}"));
        if let Ok(text) = fs::read_to_string(&lease) {
            for line in text.lines() {
                let mut fields = line.split_whitespace();
                let _expiry = fields.next();
                let _mac = fields.next();
                if let Some(ip) = fields.next() {
                    if ip.parse::<std::net::Ipv4Addr>().is_ok() {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    // Fast path: read /proc/net/arp directly without spawning `ip`.
    if let Ok(arp) = fs::read_to_string("/proc/net/arp") {
        if let Some(ip) = parse_arp_table(&arp, ifname) {
            return Some(ip);
        }
    }
    let output = Command::new("ip")
        .args(["-4", "neigh", "show", "dev", ifname])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if line.contains("FAILED") || line.contains("INCOMPLETE") {
            continue;
        }
        if let Some(ip) = line.split_whitespace().next() {
            if ip.parse::<std::net::Ipv4Addr>().is_ok() {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn parse_arp_table(arp: &str, ifname: &str) -> Option<String> {
    for line in arp.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let ip = fields.next()?;
        let _hw_type = fields.next();
        let flags = fields.next().unwrap_or("");
        let _hw_addr = fields.next();
        let _mask = fields.next();
        let dev = fields.next().unwrap_or("");
        if dev == ifname && flags != "0x0" && !flags.is_empty() && ip != "0.0.0.0" {
            if ip.parse::<std::net::Ipv4Addr>().is_ok() {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn runtime_path(name: &str) -> std::path::PathBuf {
    let base = std::path::Path::new("/tmp/opencode");
    if base.is_dir() {
        base.join(name)
    } else {
        std::env::temp_dir().join(name)
    }
}

fn run_ip(args: &[&str]) -> Result<String, String> {
    let output = Command::new("ip")
        .args(args)
        .output()
        .map_err(|e| format!("failed to run ip: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "ip {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn spawn_logged(program: &str, args: &[String], tag: &'static str) -> Result<Child, String> {
    let mut command = Command::new(program);
    die_with_parent(&mut command);
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to start {program}: {e}"))?;

    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let line = line.trim_end();
                if !line.is_empty() {
                    logln!("[{tag}] {line}");
                }
            }
        });
    }
    Ok(child)
}

fn terminate(child: &mut Child) {
    let pid = child.id() as i32;
    unsafe {
        kill(pid, SIGTERM);
    }

    let start = Instant::now();
    let deadline = start + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                // Poll briskly right after SIGTERM for fast teardown/reconnect.
                let delay = if start.elapsed() < Duration::from_millis(300) {
                    Duration::from_millis(15)
                } else {
                    Duration::from_millis(50)
                };
                thread::sleep(delay);
            }
            _ => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    // Drain any remaining stderr so the logging thread can finish.
    if let Some(mut stderr) = child.stderr.take() {
        let mut sink = Vec::new();
        let _ = stderr.read_to_end(&mut sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arp_table_entry() {
        let sample = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.1      0x1         0x2         11:22:33:44:55:66     *        wlan0
192.168.49.1     0x1         0x0         00:00:00:00:00:00     *        p2p-wlan0-0
192.168.49.1     0x1         0x2         aa:bb:cc:dd:ee:ff     *        p2p-wlan0-0
";
        assert_eq!(parse_arp_table(sample, "p2p-wlan0-0").as_deref(), Some("192.168.49.1"));
        assert_eq!(parse_arp_table(sample, "p2p-wlan0-9"), None);
    }

    #[test]
    fn detects_byte_subslice() {
        assert!(contains_bytes(b"dnsmasq\0--interface=p2p-wlan0-0\0", b"--interface=p2p-"));
        assert!(!contains_bytes(b"dnsmasq\0--interface=wlan0\0", b"--interface=p2p-"));
    }
}
