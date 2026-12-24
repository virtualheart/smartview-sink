//! Normal Wi-Fi (LAN) receiver mode using Miracast over Infrastructure
//! ([MS-MICE]).
//!
//! Protocol notes (verified before implementation):
//! - Samsung Smart View (Android) does NOT implement MS-MICE as a source; its
//!   native screen mirroring uses Wi-Fi Direct (Miracast R1), and its One UI 6+
//!   LAN mirroring uses Google Cast, which requires a Google-signed hardware
//!   device authentication certificate unavailable to open-source receivers.
//! - MS-MICE (`_display._tcp.local`, TCP port 7250) IS supported by standard
//!   Miracast-over-Infrastructure sources (e.g. Windows 10/11 `Win + K` and
//!   GNOME Network Displays) and hands off directly to the exact same WFD RTSP
//!   (TCP 7236) + RTP/MPEG-TS (UDP 7236) pipeline used by Wi-Fi Direct mode.
//! - Direct `--peer <ip>` mode connects straight to a WFD RTSP source on the
//!   LAN without waiting for MS-MICE signaling.

use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use crate::rtsp::{self, RtspSink, Tuning};
use crate::STOP;

pub const DEFAULT_MICE_PORT: u16 = 7250;
pub const DEFAULT_RTP_PORT: u16 = 7236;
const DEFAULT_RTSP_PORT: u16 = 7236;

// [MS-MICE] message command IDs (header byte 3)
const MICE_VERSION: u8 = 0x01;
const CMD_SOURCE_READY: u8 = 0x01;
const CMD_STOP_PROJECTION: u8 = 0x02;

// [MS-MICE] TLV types
const TLV_FRIENDLY_NAME: u8 = 0x00;
const TLV_RTSP_PORT: u8 = 0x02;
const TLV_SOURCE_ID: u8 = 0x03;

const MAX_MICE_FRAME: usize = 4096;

pub struct LanConfig {
    pub name: String,
    pub bind_ip: IpAddr,
    pub mice_port: u16,
    pub rtp_port: u16,
    pub peer: Option<String>,
    pub tuning: Tuning,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MiceMessage {
    SourceReady {
        friendly_name: Option<String>,
        rtsp_port: u16,
        source_id: Option<[u8; 16]>,
    },
    StopProjection {
        source_id: Option<[u8; 16]>,
    },
    Unknown {
        command: u8,
    },
}

/// Parse one [MS-MICE] frame from raw bytes:
///   [size: u16 BE][version: u8][command: u8][TLVs...]
/// Each TLV is:
///   [type: u8][length: u16 BE][value: length bytes]
pub fn parse_mice_frame(frame: &[u8]) -> Result<MiceMessage, String> {
    if frame.len() < 4 {
        return Err(format!("frame too short ({} bytes)", frame.len()));
    }
    let declared = u16::from_be_bytes([frame[0], frame[1]]) as usize;
    if declared < 4 || declared > frame.len() {
        return Err(format!(
            "invalid declared length {declared} (buffer {} bytes)",
            frame.len()
        ));
    }
    let version = frame[2];
    if version != MICE_VERSION {
        return Err(format!("unsupported MS-MICE version 0x{version:02x}"));
    }
    let command = frame[3];
    let mut off = 4usize;
    let mut friendly_name: Option<String> = None;
    let mut rtsp_port: u16 = DEFAULT_RTSP_PORT;
    let mut source_id: Option<[u8; 16]> = None;

    while off < declared {
        if off + 3 > declared {
            return Err("truncated TLV header".to_string());
        }
        let tlv_type = frame[off];
        let tlv_len = u16::from_be_bytes([frame[off + 1], frame[off + 2]]) as usize;
        off += 3;
        if off + tlv_len > declared {
            return Err(format!("truncated TLV value for type 0x{tlv_type:02x}"));
        }
        let val = &frame[off..off + tlv_len];
        off += tlv_len;

        match tlv_type {
            TLV_FRIENDLY_NAME => {
                friendly_name = decode_friendly_name(val);
            }
            TLV_RTSP_PORT => {
                if val.len() == 2 {
                    let port = u16::from_be_bytes([val[0], val[1]]);
                    if port != 0 {
                        rtsp_port = port;
                    }
                }
            }
            TLV_SOURCE_ID => {
                if val.len() == 16 {
                    let mut id = [0u8; 16];
                    id.copy_from_slice(val);
                    source_id = Some(id);
                }
            }
            _ => {
                // Ignore unknown TLVs (e.g. security/DTLS options) cleanly.
            }
        }
    }

    match command {
        CMD_SOURCE_READY => Ok(MiceMessage::SourceReady {
            friendly_name,
            rtsp_port,
            source_id,
        }),
        CMD_STOP_PROJECTION => Ok(MiceMessage::StopProjection { source_id }),
        other => Ok(MiceMessage::Unknown { command: other }),
    }
}

/// Decode MS-MICE Friendly Name TLV (UTF-16LE/BE or ASCII fallback).
fn decode_friendly_name(val: &[u8]) -> Option<String> {
    if val.is_empty() {
        return None;
    }
    let decoded = if val.len() >= 2 && val.len() % 2 == 0 {
        // Detect UTF-16LE vs UTF-16BE by checking where zero high-bytes fall
        // for ASCII-range names; default to UTF-16BE per [MS-MICE] network order.
        let zeros_odd = val.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        let zeros_even = val.iter().step_by(2).filter(|&&b| b == 0).count();
        let units: Vec<u16> = if zeros_odd > zeros_even {
            val.chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect()
        } else {
            val.chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect()
        };
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(val).into_owned()
    };
    let clean = decoded.trim_matches('\0').trim().to_string();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn read_mice_frame(stream: &mut TcpStream) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 2];
    match stream.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let total = u16::from_be_bytes(len_buf) as usize;
    if total < 4 || total > MAX_MICE_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid MS-MICE frame size: {total}"),
        ));
    }
    let mut buf = vec![0u8; total];
    buf[0] = len_buf[0];
    buf[1] = len_buf[1];
    stream.read_exact(&mut buf[2..])?;
    Ok(Some(buf))
}

/// Detect the primary LAN IPv4 address via kernel routing table (no packets sent).
pub fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Build a stable GUID-shaped `container_id` for the `_display._tcp` TXT record.
fn container_guid(name: &str) -> String {
    let machine_id = std::fs::read_to_string("/etc/machine-id")
        .unwrap_or_default();
    let seed = format!("{}:{name}", machine_id.trim());
    // Simple deterministic FNV-1a 128-bit digest (zero external crates).
    let mut h: u128 = 0x6c62272e07bb0142_62b821756295c58d;
    for b in seed.bytes() {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000000001000000_000000000000013b);
    }
    let bytes = h.to_be_bytes();
    format!(
        "{{{bytes0:02x}{bytes1:02x}{bytes2:02x}{bytes3:02x}-{bytes4:02x}{bytes5:02x}-{bytes6:02x}{bytes7:02x}-{bytes8:02x}{bytes9:02x}-{bytes10:02x}{bytes11:02x}{bytes12:02x}{bytes13:02x}{bytes14:02x}{bytes15:02x}}}",
        bytes0 = bytes[0],
        bytes1 = bytes[1],
        bytes2 = bytes[2],
        bytes3 = bytes[3],
        bytes4 = bytes[4],
        bytes5 = bytes[5],
        bytes6 = (bytes[6] & 0x0f) | 0x40,
        bytes7 = bytes[7],
        bytes8 = (bytes[8] & 0x3f) | 0x80,
        bytes9 = bytes[9],
        bytes10 = bytes[10],
        bytes11 = bytes[11],
        bytes12 = bytes[12],
        bytes13 = bytes[13],
        bytes14 = bytes[14],
        bytes15 = bytes[15],
    )
}

struct MdnsPublisher {
    child: Child,
}

impl MdnsPublisher {
    fn start(name: &str, mice_port: u16) -> Option<Self> {
        let guid = container_guid(name);
        let txt = format!("container_id={guid}");
        let mut cmd = Command::new("avahi-publish-service");
        crate::net::die_with_parent(&mut cmd);
        let mut child = match cmd
            .args([name, "_display._tcp", &mice_port.to_string(), &txt])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                elogln!(
                    "[lan] could not run avahi-publish-service ({e}); install avahi-utils or use --peer <ip>"
                );
                return None;
            }
        };
        // Briefly check whether Avahi accepted the registration.
        thread::sleep(Duration::from_millis(200));
        match child.try_wait() {
            Ok(None) => {
                logln!(
                    "[lan] advertising '{name}' via mDNS _display._tcp.local (port {mice_port}, {txt})"
                );
                Some(Self { child })
            }
            Ok(Some(status)) => {
                let mut err = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err);
                }
                let err = err.trim();
                elogln!(
                    "[lan] mDNS publish exited ({status}): {} — ensure avahi-daemon is running (sudo systemctl start avahi-daemon)",
                    if err.is_empty() { "unknown error" } else { err }
                );
                None
            }
            Err(e) => {
                elogln!("[lan] could not check avahi-publish-service: {e}");
                None
            }
        }
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn run_lan(cfg: LanConfig) -> Result<(), String> {
    logln!("[lan] ==========================================================");
    logln!("[lan] Normal Wi-Fi (LAN) mode — MS-MICE (Miracast over Infrastructure)");
    if let Some(ip) = detect_lan_ipv4() {
        logln!("[lan] detected LAN IPv4: {ip}");
    } else {
        logln!("[lan] could not auto-detect LAN IPv4; listening on {}", cfg.bind_ip);
    }
    logln!(
        "[lan] NOTE: Built-in Samsung Smart View (Android) does NOT support MS-MICE"
    );
    logln!(
        "[lan]       as a source, and its Google Cast LAN mode requires a Google-issued"
    );
    logln!(
        "[lan]       device certificate unavailable to open-source sinks. Use --mode p2p"
    );
    logln!(
        "[lan]       for Samsung Smart View, or --mode lan for MS-MICE sources"
    );
    logln!(
        "[lan]       (Windows 10/11 Win+K, GNOME Network Displays) or --peer <ip>."
    );
    logln!("[lan] ==========================================================");

    // Direct peer mode: skip MS-MICE signaling and connect straight to the
    // WFD RTSP source on the LAN.
    if let Some(peer) = cfg.peer.as_deref() {
        logln!(
            "[lan] connecting directly to WFD RTSP source {peer}:{DEFAULT_RTSP_PORT} (RTP/UDP {})",
            cfg.rtp_port
        );
        while !STOP.load(Ordering::SeqCst) {
            let rtsp = RtspSink::start_with_ports(
                peer,
                DEFAULT_RTSP_PORT,
                cfg.rtp_port,
                cfg.tuning,
            )?;
            let mut window_closed = false;
            while !STOP.load(Ordering::SeqCst) {
                if rtsp::take_disconnect_request() {
                    logln!("[lan] video window closed; disconnecting direct LAN session");
                    window_closed = true;
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            drop(rtsp);
            if window_closed {
                thread::sleep(Duration::from_millis(300));
            }
        }
        logln!("[lan] stopped");
        return Ok(());
    }

    let bind_addr = SocketAddr::new(cfg.bind_ip, cfg.mice_port);
    let listener = TcpListener::bind(bind_addr)
        .map_err(|e| format!("failed to bind MS-MICE listener on {bind_addr}: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to set listener non-blocking: {e}"))?;

    let mdns = MdnsPublisher::start(&cfg.name, cfg.mice_port);
    logln!(
        "[lan] MS-MICE listener ready on {bind_addr} (RTP/UDP {}); press Ctrl+C to stop",
        cfg.rtp_port
    );

    let mut active_rtsp: Option<RtspSink> = None;
    let mut active_peer: Option<IpAddr> = None;
    let mut active_source_id: Option<[u8; 16]> = None;
    let mut active_ctrl: Option<(TcpStream, SocketAddr)> = None;

    while !STOP.load(Ordering::SeqCst) {
        if rtsp::take_disconnect_request() && active_rtsp.is_some() {
            logln!("[lan] video window closed; disconnecting current LAN session");
            drop(active_rtsp.take());
            drop(active_ctrl.take());
            active_peer = None;
            active_source_id = None;
        }

        // Poll any open MS-MICE control connection for STOP_PROJECTION or EOF.
        let mut drop_ctrl = false;
        if let Some((ctrl, addr)) = active_ctrl.as_mut() {
            match read_mice_frame(ctrl) {
                Ok(Some(raw)) => match parse_mice_frame(&raw) {
                    Ok(MiceMessage::SourceReady {
                        friendly_name,
                        rtsp_port,
                        source_id,
                    }) => {
                        let label = friendly_name.as_deref().unwrap_or("(unnamed source)");
                        logln!(
                            "[lan] MS-MICE SOURCE_READY from '{label}' ({}) rtsp_port={rtsp_port}",
                            addr.ip()
                        );
                        if active_rtsp.is_some() {
                            logln!("[lan] replacing previous LAN session");
                            drop(active_rtsp.take());
                        }
                        let peer_str = addr.ip().to_string();
                        match RtspSink::start_with_ports(
                            &peer_str,
                            rtsp_port,
                            cfg.rtp_port,
                            cfg.tuning,
                        ) {
                            Ok(sink) => {
                                active_rtsp = Some(sink);
                                active_peer = Some(addr.ip());
                                active_source_id = source_id;
                            }
                            Err(e) => elogln!("[lan] failed to start RTSP sink: {e}"),
                        }
                    }
                    Ok(MiceMessage::StopProjection { source_id }) => {
                        let matches = match (source_id, active_source_id) {
                            (Some(a), Some(b)) => a == b,
                            _ => active_peer == Some(addr.ip()),
                        };
                        logln!("[lan] MS-MICE STOP_PROJECTION from {}", addr.ip());
                        if matches {
                            drop(active_rtsp.take());
                            active_peer = None;
                            active_source_id = None;
                        }
                        drop_ctrl = true;
                    }
                    Ok(MiceMessage::Unknown { command }) => {
                        logln!(
                            "[lan] ignoring unsupported MS-MICE command 0x{command:02x} from {addr}"
                        );
                    }
                    Err(e) => {
                        elogln!("[lan] malformed MS-MICE frame from {addr}: {e}");
                        drop_ctrl = true;
                    }
                },
                Ok(None) => {
                    // Peer closed the MS-MICE control socket.
                    drop_ctrl = true;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    elogln!("[lan] MS-MICE read error from {addr}: {e}");
                    drop_ctrl = true;
                }
            }
        }
        if drop_ctrl {
            drop(active_ctrl.take());
        }

        match listener.accept() {
            Ok((stream, addr)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
                logln!("[lan] incoming MS-MICE connection from {addr}");
                active_ctrl = Some((stream, addr));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(80));
            }
            Err(e) => {
                elogln!("[lan] accept error: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }

    drop(active_ctrl);
    drop(active_rtsp);
    if let Some(m) = mdns {
        m.stop();
    }
    logln!("[lan] stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_source_ready(name: &str, rtsp_port: u16, id: [u8; 16]) -> Vec<u8> {
        let mut tlvs = Vec::new();
        // Friendly Name TLV (UTF-16BE)
        let name_utf16: Vec<u8> = name
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        tlvs.push(TLV_FRIENDLY_NAME);
        tlvs.extend_from_slice(&(name_utf16.len() as u16).to_be_bytes());
        tlvs.extend_from_slice(&name_utf16);
        // RTSP Port TLV (big-endian u16)
        tlvs.push(TLV_RTSP_PORT);
        tlvs.extend_from_slice(&2u16.to_be_bytes());
        tlvs.extend_from_slice(&rtsp_port.to_be_bytes());
        // Source ID TLV (16 bytes)
        tlvs.push(TLV_SOURCE_ID);
        tlvs.extend_from_slice(&16u16.to_be_bytes());
        tlvs.extend_from_slice(&id);

        let total = (4 + tlvs.len()) as u16;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.push(MICE_VERSION);
        out.push(CMD_SOURCE_READY);
        out.extend_from_slice(&tlvs);
        out
    }

    #[test]
    fn parses_source_ready_utf16be() {
        let id = [0x11u8; 16];
        let frame = build_source_ready("Laptop", 7236, id);
        let msg = parse_mice_frame(&frame).unwrap();
        assert_eq!(
            msg,
            MiceMessage::SourceReady {
                friendly_name: Some("Laptop".to_string()),
                rtsp_port: 7236,
                source_id: Some(id),
            }
        );
    }

    #[test]
    fn parses_source_ready_utf16le_name() {
        let name_bytes: Vec<u8> = "WinPC"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let mut frame = vec![0u8, 0, MICE_VERSION, CMD_SOURCE_READY];
        frame.push(TLV_FRIENDLY_NAME);
        frame.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
        frame.extend_from_slice(&name_bytes);
        let len = frame.len() as u16;
        frame[0..2].copy_from_slice(&len.to_be_bytes());

        let msg = parse_mice_frame(&frame).unwrap();
        assert_eq!(
            msg,
            MiceMessage::SourceReady {
                friendly_name: Some("WinPC".to_string()),
                rtsp_port: 7236,
                source_id: None,
            }
        );
    }

    #[test]
    fn parses_stop_projection() {
        let id = [0x42u8; 16];
        let mut frame = vec![0u8, 23, MICE_VERSION, CMD_STOP_PROJECTION];
        frame.push(TLV_SOURCE_ID);
        frame.extend_from_slice(&16u16.to_be_bytes());
        frame.extend_from_slice(&id);
        let msg = parse_mice_frame(&frame).unwrap();
        assert_eq!(msg, MiceMessage::StopProjection { source_id: Some(id) });
    }

    #[test]
    fn rejects_bad_version_and_truncated_tlv() {
        assert!(parse_mice_frame(&[0, 4, 0x99, 0x01]).is_err());
        assert!(parse_mice_frame(&[0, 6, 0x01, 0x01, 0x00, 0x00]).is_err());
        assert!(parse_mice_frame(&[0, 2]).is_err());
    }

    #[test]
    fn generates_stable_guid() {
        let a = container_guid("My Sink");
        let b = container_guid("My Sink");
        assert_eq!(a, b);
        assert!(a.starts_with('{') && a.ends_with('}') && a.len() == 38);
    }
}
