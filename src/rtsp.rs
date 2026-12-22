//! Minimal Wi-Fi Display (Miracast) RTSP sink plus GStreamer RTP/MPEG-TS player.
//!
//! The phone (WFD source) opens TCP port 7236 and drives the WFD RTSP
//! handshake.  WFD is bidirectional on that single TCP connection: after the
//! source's SET_PARAMETER(trigger SETUP), the sink sends SETUP and PLAY back to
//! the source over the same connection, telling the source where to send RTP.
//! We use UDP port 7236 for the RTP/MPEG-TS stream and hand it to
//! `gst-launch-1.0`.

use std::collections::HashMap;
use std::env;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Highest video mode offered to the phone.  Lower modes need less bitrate,
/// which means less lag on a weak or shared Wi-Fi channel.
#[derive(Clone, Copy)]
pub enum Quality {
    P720,
    P1080,
    Max,
}

impl Quality {
    fn video_formats(self) -> &'static str {
        match self {
            Quality::P720 => "00 00 03 10 00008421 00000000 00000000 00 0000 0000 10 none none",
            Quality::P1080 => "00 00 03 10 000194a1 00000000 00000000 00 0000 0000 10 none none",
            Quality::Max => "00 00 03 10 0001ffff 1fffffff 00001fff 00 0000 0000 10 none none",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Tuning {
    pub latency_ms: u32,
    pub sync: bool,
    pub quality: Quality,
}
const WFD_AUDIO_CODECS: &str = "AAC 00000007 00";

/// Set by the player thread when the user closes the video window.  The App
/// consumes this and tears down only the current cast session, leaving the
/// sink running and advertising for the next phone connection.
static SESSION_DISCONNECT: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_disconnect_request() -> bool {
    SESSION_DISCONNECT.swap(false, Ordering::SeqCst)
}

pub struct RtspSink {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RtspSink {
    /// Connect to the WFD source's RTSP server (the source listens on TCP
    /// 7236; the sink is the TCP client) and retry until the phone accepts.
    pub fn start(peer_ip: &str, port: u16, tuning: Tuning) -> Result<Self, String> {
        let addr: SocketAddr = (peer_ip, port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {peer_ip}:{port}: {e}"))?
            .next()
            .ok_or_else(|| format!("no address for {peer_ip}:{port}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        logln!("[rtsp] sink will connect to phone RTSP at {addr} (RTP/UDP {port})");
        let handle = thread::spawn(move || connect_loop(addr, stop_thread, port, tuning));
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for RtspSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn connect_loop(addr: SocketAddr, stop: Arc<AtomicBool>, port: u16, tuning: Tuning) {
    let mut failures: u32 = 0;
    let mut last_log: Option<std::time::Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                if failures > 0 {
                    logln!("[rtsp] connected to {addr} after {failures} failed attempt(s)");
                } else {
                    logln!("[rtsp] connected to {addr}");
                }
                failures = 0;
                last_log = None;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_nodelay(true);
                serve_connection(stream, &stop, port, tuning);
                logln!("[rtsp] connection closed");
                if !stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(500));
                }
            }
            Err(e) => {
                failures += 1;
                let now = std::time::Instant::now();
                let due = last_log.map_or(true, |t| {
                    now.duration_since(t) >= Duration::from_secs(5)
                });
                if due {
                    logln!(
                        "[rtsp] connect to {addr} failed ({e}); retrying ({failures} attempts so far)"
                    );
                    last_log = Some(now);
                }
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

struct RtspMessage {
    start_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl RtspMessage {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn is_response(&self) -> bool {
        self.start_line.starts_with("RTSP/")
    }

    fn cseq(&self) -> Option<u32> {
        self.header("cseq")?.trim().parse().ok()
    }
}

/// Extract one complete RTSP message from the front of `buf`, if available.
fn parse_message(buf: &mut Vec<u8>) -> Option<RtspMessage> {
    let (header_end, sep_len) = find_header_end(buf)?;
    let header_bytes = &buf[..header_end];
    let header_text = String::from_utf8_lossy(header_bytes);
    let mut lines = header_text.split("\r\n").flat_map(|l| l.split('\n'));
    let start_line = lines.next()?.trim().to_string();
    if start_line.is_empty() {
        // Discard leading blank line and retry next call.
        buf.drain(..header_end + sep_len);
        return None;
    }

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let value = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((key, value));
        }
    }

    let total = header_end + sep_len + content_length;
    if buf.len() < total {
        return None;
    }
    let body = String::from_utf8_lossy(&buf[header_end + sep_len..total]).into_owned();
    buf.drain(..total);
    Some(RtspMessage {
        start_line,
        headers,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    buf.windows(2)
        .position(|w| w == b"\n\n")
        .map(|pos| (pos, 2))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Options,
    Setup,
    Play,
}

struct ConnState {
    next_cseq: u32,
    pending: HashMap<u32, Pending>,
    session: Option<String>,
    url: Option<String>,
    rtp_port: u16,
    player: Option<Player>,
    sent_sink_options: bool,
    closing: bool,
    tuning: Tuning,
}

impl ConnState {
    fn new(rtp_port: u16, tuning: Tuning) -> Self {
        Self {
            next_cseq: 1,
            pending: HashMap::new(),
            session: None,
            url: None,
            rtp_port,
            player: None,
            sent_sink_options: false,
            closing: false,
            tuning,
        }
    }

    fn start_player(&mut self) {
        if self.player.is_some() {
            return;
        }
        match Player::start(self.rtp_port, self.tuning) {
            Ok(player) => {
                logln!("[gst] player starting on UDP/RTP port {}", self.rtp_port);
                self.player = Some(player);
            }
            Err(e) => elogln!("[gst] failed to start player: {e}"),
        }
    }

    fn stop_player(&mut self) {
        if let Some(player) = self.player.take() {
            player.stop();
        }
    }
}

fn serve_connection(mut stream: TcpStream, stop: &AtomicBool, port: u16, tuning: Tuning) {
    let mut state = ConnState::new(port, tuning);
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    // Ask for a fresh keyframe periodically: on a busy radio some RTP packets
    // are lost in bursts, and a new IDR clears the resulting visual artifacts.
    let mut last_idr: Option<Instant> = None;

    while !stop.load(Ordering::SeqCst) && !state.closing {
        while let Some(msg) = parse_message(&mut buf) {
            if let Err(e) = handle_message(&mut stream, &mut state, msg) {
                elogln!("[rtsp] handling message failed: {e}");
                state.closing = true;
                break;
            }
        }
        if state.closing {
            break;
        }
        if state.player.is_some() {
            // With loss low again, refresh every 5 s instead of every 2 s so
            // keyframe bursts do not add load to the shared radio.
            let refresh_due = last_idr.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            let player_asked = state
                .player
                .as_ref()
                .is_some_and(|p| p.need_idr.swap(false, Ordering::SeqCst));
            if player_asked || refresh_due {
                match send_idr_request(&mut stream, &mut state) {
                    Ok(()) => last_idr = Some(Instant::now()),
                    Err(e) => elogln!("[rtsp] keyframe request failed: {e}"),
                }
            }
        } else {
            last_idr = None;
        }
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => {
                elogln!("[rtsp] read error: {e}");
                break;
            }
        }
    }
    state.stop_player();
}

fn handle_message(
    stream: &mut TcpStream,
    state: &mut ConnState,
    msg: RtspMessage,
) -> io::Result<()> {
    if msg.is_response() {
        handle_response(stream, state, &msg)
    } else {
        handle_request(stream, state, &msg)
    }
}

fn handle_request(
    stream: &mut TcpStream,
    state: &mut ConnState,
    msg: &RtspMessage,
) -> io::Result<()> {
    let mut parts = msg.start_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let uri = parts.next().unwrap_or("*");
    let cseq = msg.cseq().unwrap_or(0);
    logln!("[rtsp] <- {method} {uri} (CSeq {cseq})");
    if !msg.body.is_empty() {
        for line in msg.body.lines() {
            let line = line.trim();
            if !line.is_empty() {
                logln!("[rtsp]    {line}");
            }
        }
    }

    match method {
        "OPTIONS" => {
            send_reply(
                stream,
                cseq,
                200,
                "OK",
                &[("Public", "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER")],
                None,
                "",
            )?;
            if !state.sent_sink_options {
                state.sent_sink_options = true;
                let our_cseq = state.next_cseq;
                state.next_cseq += 1;
                state.pending.insert(our_cseq, Pending::Options);
                let req = format!(
                    "OPTIONS * RTSP/1.0\r\nCSeq: {our_cseq}\r\nRequire: org.wfa.wfd1.0\r\n\r\n"
                );
                stream.write_all(req.as_bytes())?;
                logln!("[rtsp] -> OPTIONS * (CSeq {our_cseq})");
            }
        }
        "GET_PARAMETER" => {
            let mut body = String::new();
            for line in msg.body.lines() {
                let key = line.split(':').next().unwrap_or("").trim();
                if key.is_empty() {
                    continue;
                }
                if let Some(value) = parameter_value(key, state.rtp_port, state.tuning.quality) {
                    body.push_str(&format!("{key}: {value}\r\n"));
                }
            }
            let extra: &[(&str, &str)] = if body.is_empty() {
                &[]
            } else {
                &[("Content-Type", "text/parameters")]
            };
            send_reply(stream, cseq, 200, "OK", extra, None, &body)?;
        }
        "SET_PARAMETER" => {
            let mut trigger: Option<String> = None;
            for line in msg.body.lines() {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let key_l = key.trim().to_ascii_lowercase();
                let value = value.trim();
                match key_l.as_str() {
                    "wfd_presentation_url" => {
                        if let Some(first) = value.split_whitespace().next() {
                            if !first.is_empty() && first != "none" {
                                state.url = Some(first.to_string());
                            }
                        }
                    }
                    "wfd_trigger_method" => {
                        trigger = Some(value.to_string());
                    }
                    "wfd_client_rtp_ports" => {
                        // RTP/AVP/UDP;unicast <port> 0 mode=play
                        if let Some(port) = value
                            .split_whitespace()
                            .nth(1)
                            .and_then(|p| p.parse::<u16>().ok())
                        {
                            if port != 0 && port != state.rtp_port {
                                logln!("[rtsp] source selected RTP port {port}");
                            }
                        }
                    }
                    _ => {}
                }
            }
            send_reply(stream, cseq, 200, "OK", &[], None, "")?;

            if let Some(trigger) = trigger {
                let trigger_u = trigger.to_ascii_uppercase();
                logln!("[rtsp] trigger method: {trigger_u}");
                match trigger_u.as_str() {
                    "SETUP" => {
                        let url = state.url.clone().unwrap_or_else(|| {
                            "rtsp://localhost/wfd1.0/streamid=0".to_string()
                        });
                        state.start_player();
                        let our_cseq = state.next_cseq;
                        state.next_cseq += 1;
                        state.pending.insert(our_cseq, Pending::Setup);
                        let req = format!(
                            "SETUP {url} RTSP/1.0\r\nCSeq: {our_cseq}\r\nTransport: RTP/AVP/UDP;unicast;client_port={}\r\n\r\n",
                            state.rtp_port
                        );
                        stream.write_all(req.as_bytes())?;
                        logln!("[rtsp] -> SETUP {url} (CSeq {our_cseq}, client_port={})", state.rtp_port);
                    }
                    "TEARDOWN" => {
                        state.stop_player();
                        state.closing = true;
                    }
                    _ => {}
                }
            }
        }
        "SETUP" => {
            // Source-initiated SETUP variant: answer with a session and PLAY.
            let session = state
                .session
                .clone()
                .unwrap_or_else(|| "12345678".to_string());
            state.session = Some(session.clone());
            let transport = msg
                .header("transport")
                .unwrap_or("RTP/AVP/UDP;unicast;client_port=19000");
            state.start_player();
            send_reply(
                stream,
                cseq,
                200,
                "OK",
                &[
                    ("Session", &session),
                    ("Transport", transport),
                ],
                None,
                "",
            )?;
            let url = state
                .url
                .clone()
                .unwrap_or_else(|| uri.to_string());
            send_play(stream, state, &url)?;
        }
        "PLAY" => {
            let session = state.session.clone().unwrap_or_else(|| "12345678".to_string());
            state.session = Some(session.clone());
            state.start_player();
            send_reply(
                stream,
                cseq,
                200,
                "OK",
                &[("Session", &session)],
                None,
                "",
            )?;
        }
        "PAUSE" => {
            send_reply(stream, cseq, 200, "OK", &[], None, "")?;
        }
        "TEARDOWN" => {
            send_reply(stream, cseq, 200, "OK", &[], None, "")?;
            state.stop_player();
            state.closing = true;
        }
        _ => {
            send_reply(
                stream,
                cseq,
                501,
                "Not Implemented",
                &[("Public", "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER")],
                None,
                "",
            )?;
        }
    }
    Ok(())
}

fn handle_response(
    stream: &mut TcpStream,
    state: &mut ConnState,
    msg: &RtspMessage,
) -> io::Result<()> {
    let cseq = msg.cseq().unwrap_or(0);
    let pending = state.pending.remove(&cseq);
    logln!("[rtsp] <- {} (CSeq {cseq})", msg.start_line);
    let ok = msg.start_line.contains(" 200 ");
    if !ok {
        elogln!("[rtsp] source rejected request: {}", msg.start_line);
    }

    match pending {
        Some(Pending::Options) => {}
        Some(Pending::Setup) => {
            if !ok {
                state.stop_player();
                state.closing = true;
                return Ok(());
            }
            let session = msg
                .header("session")
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(session) = session {
                state.session = Some(session);
            }
            if let Some(transport) = msg.header("transport") {
                logln!("[rtsp] source transport: {transport}");
            }
            state.start_player();
            let url = state
                .url
                .clone()
                .unwrap_or_else(|| "rtsp://localhost/wfd1.0/streamid=0".to_string());
            send_play(stream, state, &url)?;
        }
        Some(Pending::Play) => {
            if ok {
                logln!(
                    "[rtsp] PLAY accepted; waiting for RTP/MPEG-TS on UDP port {}",
                    state.rtp_port
                );
            }
        }
        None => {
            // Response to something we did not track (e.g. repeated OPTIONS).
        }
    }
    Ok(())
}

fn send_play(stream: &mut TcpStream, state: &mut ConnState, url: &str) -> io::Result<()> {
    let our_cseq = state.next_cseq;
    state.next_cseq += 1;
    state.pending.insert(our_cseq, Pending::Play);
    let mut req = format!("PLAY {url} RTSP/1.0\r\nCSeq: {our_cseq}\r\n");
    if let Some(session) = &state.session {
        req.push_str(&format!("Session: {session}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    logln!("[rtsp] -> PLAY {url} (CSeq {our_cseq})");
    Ok(())
}

fn send_idr_request(stream: &mut TcpStream, state: &mut ConnState) -> io::Result<()> {
    let cseq = state.next_cseq;
    state.next_cseq += 1;
    let body = "wfd_idr_request\r\n";
    let mut req = format!("SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {cseq}\r\n");
    if let Some(session) = &state.session {
        req.push_str(&format!("Session: {session}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes())?;
    logln!("[rtsp] -> keyframe (IDR) request (CSeq {cseq})");
    Ok(())
}

fn send_reply(
    stream: &mut TcpStream,
    cseq: u32,
    code: u16,
    reason: &str,
    headers: &[(&str, &str)],
    ctype: Option<(&str, &str)>,
    body: &str,
) -> io::Result<()> {
    let mut out = format!("RTSP/1.0 {code} {reason}\r\nCSeq: {cseq}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some((k, v)) = ctype {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    out.push_str(body);
    stream.write_all(out.as_bytes())?;
    stream.flush()
}

fn parameter_value(key: &str, rtp_port: u16, quality: Quality) -> Option<String> {
    let value = match key.to_ascii_lowercase().as_str() {
        "wfd_video_formats" => quality.video_formats().to_string(),
        "wfd_audio_codecs" | "wfd_audio_formats" => WFD_AUDIO_CODECS.to_string(),
        "wfd_client_rtp_ports" => {
            format!("RTP/AVP/UDP;unicast {rtp_port} 0 mode=play")
        }
        "wfd_content_protection" => "none".to_string(),
        "wfd_coupled_sink" => "none".to_string(),
        "wfd_uibc_capability" => "none".to_string(),
        "wfd_i2c" => "none".to_string(),
        "wfd_standby_resume_capability" => "none".to_string(),
        "wfd_display_edid" => "none".to_string(),
        _ => return None,
    };
    Some(value)
}

struct Player {
    need_idr: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Inspect the first RTP/MPEG-TS datagrams on `port` to learn the elementary
/// stream PIDs from PAT/PMT.  Wi-Fi Display carries both H.264 video and AAC
/// audio inside the same MPEG-TS stream, and `tsdemux` only exposes its
/// sometimes-pads under names derived from the PIDs, so we need the PIDs
/// before we can write a gst-launch pipeline that links both branches.
fn sniff_program_pids(port: u16, stop: &AtomicBool) -> (Option<u16>, Option<u16>) {
    let sock = match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(s) => s,
        Err(e) => {
            elogln!("[gst] PID sniffer could not bind UDP port {port}: {e}");
            return (None, None);
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));
    let mut first_seen: Option<Instant> = None;
    let mut pmt_pid: Option<u16> = None;
    let mut video: Option<u16> = None;
    let mut audio: Option<u16> = None;
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::SeqCst) {
        if video.is_some() && audio.is_some() {
            break;
        }
        // The phone may complete RTSP PLAY without sending any RTP until the
        // user actually starts a video (e.g. casting from Samsung Gallery).
        // Keep waiting for the first packet for as long as the session is
        // alive; once packets flow, give PAT/PMT a short while to expose both
        // stream PIDs.
        if let Some(t0) = first_seen {
            if t0.elapsed() > Duration::from_millis(1500) {
                break;
            }
        }
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => continue,
        };
        if first_seen.is_none() {
            first_seen = Some(Instant::now());
        }
        let packet = &buf[..n];
        // Strip the RTP header (12 bytes + 4 per CSRC).  Raw TS over UDP has
        // no header and starts directly with the 0x47 sync byte.
        let rtp_hdr = if packet.len() >= 12 && (packet[0] >> 6) == 2 {
            12 + 4 * usize::from(packet[0] & 0x0f)
        } else {
            0
        };
        if rtp_hdr >= packet.len() {
            continue;
        }
        let payload = &packet[rtp_hdr..];
        // Collect PSI sections from TS packets.
        let mut off = 0usize;
        while off + 188 <= payload.len() {
            let ts = &payload[off..off + 188];
            off += 188;
            if ts[0] != 0x47 {
                continue;
            }
            let pid = (u16::from(ts[1] & 0x1f) << 8) | u16::from(ts[2]);
            let pusi = ts[1] & 0x40 != 0;
            let afc = (ts[3] >> 4) & 0x03;
            let mut p = 4usize;
            if afc & 0x02 != 0 {
                if p >= 188 {
                    continue;
                }
                p += 1 + usize::from(ts[p]);
            }
            if afc & 0x01 == 0 || p >= 188 {
                continue;
            }
            let data = &ts[p..188];
            if pid == 0 && pusi && data.len() > 8 && data[0] == 0 {
                let ptr = usize::from(data[0]);
                let sec = &data[1 + ptr..];
                if sec.len() < 12 || sec[0] != 0x00 {
                    continue;
                }
                let sec_len = (usize::from(sec[1] & 0x0f) << 8) | usize::from(sec[2]);
                let end = (3 + sec_len).saturating_sub(4).min(sec.len());
                let mut i = 8usize;
                while i + 4 <= end {
                    let prog = (u16::from(sec[i]) << 8) | u16::from(sec[i + 1]);
                    let mpid = (u16::from(sec[i + 2] & 0x1f) << 8) | u16::from(sec[i + 3]);
                    if prog != 0 {
                        pmt_pid = Some(mpid);
                        break;
                    }
                    i += 4;
                }
            } else if Some(pid) == pmt_pid && pusi && !data.is_empty() {
                let ptr = usize::from(data[0]);
                let sec = &data[1 + ptr..];
                if sec.len() < 16 || sec[0] != 0x02 {
                    continue;
                }
                let sec_len = (usize::from(sec[1] & 0x0f) << 8) | usize::from(sec[2]);
                let end = (3 + sec_len).saturating_sub(4).min(sec.len());
                let prog_info_len =
                    (usize::from(sec[10] & 0x0f) << 8) | usize::from(sec[11]);
                let mut i = 12 + prog_info_len;
                while i + 5 <= end {
                    let stream_type = sec[i];
                    let epid = (u16::from(sec[i + 1] & 0x1f) << 8) | u16::from(sec[i + 2]);
                    let es_len = (usize::from(sec[i + 3] & 0x0f) << 8) | usize::from(sec[i + 4]);
                    match stream_type {
                        0x1b | 0x24 => video = Some(epid),
                        0x0f | 0x11 => audio = Some(epid),
                        _ => {}
                    }
                    i += 5 + es_len;
                }
            }
        }
    }
    (video, audio)
}

fn player_helper_path() -> Option<std::path::PathBuf> {
    if let Some(path) = env::var_os("SMARTVIEW_PLAYER_HELPER") {
        let path = std::path::PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = env::current_exe().ok()?;
    let repo = exe.parent()?.parent()?.parent()?;
    let helper = repo.join("scripts").join("gst-smart-player.py");
    helper.is_file().then_some(helper)
}

fn build_player_command(
    port: u16,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    tuning: Tuning,
) -> Command {
    let caps = "application/x-rtp,media=(string)video,clock-rate=(int)90000,encoding-name=(string)MP2T,payload=(int)33";
    let sync = if tuning.sync { "sync=true" } else { "sync=false" };
    // Keep only a short amount of data in each queue and drop the oldest data
    // when playback falls behind, so lag cannot build up after a stall.
    // The queue must still be a bit larger than the jitter buffer so synced
    // sinks are not starved.
    let queue_time_ms = u64::from(tuning.latency_ms) + 150;
    let raw_queue = format!(
        "queue leaky=downstream max-size-buffers=0 max-size-bytes=0 max-size-time={}",
        queue_time_ms * 1_000_000
    );
    let enc_queue = raw_queue.clone();

    // tsdemux buffers 700 ms unless told otherwise.  Scale its latency with
    // the jitter buffer instead of adding a fixed 100 ms on top.
    let ts_latency = (tuning.latency_ms / 2).clamp(10, 200);
    let helper = player_helper_path();
    // ximagesink renders correctly on radeonsi/Xfce, but on its own it does
    // not scale a frame when the window is resized.  The helper therefore
    // crops black phone borders, fits the window once at startup (never
    // resizing it behind the user's back afterwards), and drives videoscale +
    // videobox to letterbox the picture into the current window size, both on
    // manual resizes and when the phone content changes orientation/aspect.
    let video_elements = if helper.is_some() {
        format!(
            "avdec_h264 ! {raw_queue} ! videoconvert ! video/x-raw,format=I420 \
             ! videocrop name=smartcrop left=0 right=0 top=0 bottom=0 \
             ! videoscale name=smartscale \
             ! capsfilter name=scalecaps caps=\"video/x-raw,format=I420,width=1280,height=720\" \
             ! videobox name=smartbox fill=black \
             ! capsfilter name=boxcaps caps=\"video/x-raw,format=I420,width=1280,height=720\" \
             ! videoconvert ! ximagesink name=smartsink force-aspect-ratio=false {sync}"
        )
    } else {
        format!("avdec_h264 ! {raw_queue} ! videoconvert ! autovideosink {sync}")
    };
    let chain = match (video_pid, audio_pid) {
        (Some(v), Some(a)) => format!(
            "tsdemux name=demux latency={ts_latency} \
             demux.video_0_{v:04x} ! {enc_queue} ! h264parse ! {video_elements} \
             demux.audio_0_{a:04x} ! {enc_queue} ! aacparse ! avdec_aac ! audioconvert ! audioresample ! {raw_queue} ! autoaudiosink {sync}"
        ),
        _ => format!("tsdemux latency={ts_latency} ! h264parse ! {video_elements}"),
    };
    let pipeline = format!(
        "udpsrc port={port} buffer-size=4194304 caps={caps} ! rtpjitterbuffer latency={} drop-on-latency=true ! rtpmp2tdepay ! {chain}",
        tuning.latency_ms
    );

    if let Some(helper) = helper {
        let mut cmd = Command::new("python3");
        cmd.arg(helper).arg(pipeline);
        return configure_player_env(cmd);
    }

    // Fallback when the helper script/python-gi is unavailable: run the
    // pipeline directly with gst-launch-1.0.
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.arg("-q");
    for arg in pipeline.split_whitespace() {
        cmd.arg(arg);
    }
    configure_player_env(cmd)
}

fn configure_player_env(mut cmd: Command) -> Command {
    // When the sink runs under sudo, make sure GStreamer can open the
    // desktop user's X display so the video window appears automatically.
    let display = env::var("SMARTVIEW_DISPLAY").ok().filter(|v| !v.is_empty());
    match display {
        Some(display) => {
            cmd.env("DISPLAY", display);
        }
        None if env::var("DISPLAY").map_or(true, |v| v.is_empty()) => {
            cmd.env("DISPLAY", ":0.0");
        }
        None => {}
    }
    let xauth = env::var("SMARTVIEW_XAUTHORITY").ok().filter(|v| !v.is_empty());
    match xauth {
        Some(xauth) => {
            cmd.env("XAUTHORITY", xauth);
        }
        None if Path::new("/home/smk/.Xauthority").exists() => {
            cmd.env("XAUTHORITY", "/home/smk/.Xauthority");
        }
        None => {}
    }
    // Same for audio: root does not know the desktop user's PipeWire/Pulse
    // runtime directory.
    let pulse = env::var("SMARTVIEW_PULSE_SERVER").ok().filter(|v| !v.is_empty());
    match pulse {
        Some(server) => {
            cmd.env("PULSE_SERVER", server);
        }
        None if Path::new("/run/user/1000/pulse/native").exists() => {
            cmd.env("PULSE_SERVER", "unix:/run/user/1000/pulse/native");
            cmd.env("XDG_RUNTIME_DIR", "/run/user/1000");
            if Path::new("/home/smk/.config/pulse/cookie").exists() {
                cmd.env("PULSE_COOKIE", "/home/smk/.config/pulse/cookie");
            }
        }
        None => {}
    }
    cmd.env_remove("WAYLAND_DISPLAY");

    // Run GStreamer as the desktop user instead of root.  Under sudo, root's
    // X/PipeWire access is fragile (the audio sink can stall while connecting
    // to the user's session bus, which keeps the whole pipeline from reaching
    // PLAYING so no video window ever appears).  Dropping to the desktop
    // user's uid/gid gives GStreamer exactly the environment it has when run
    // normally from the XFCE session.
    let self_uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
    if self_uid == 0 {
        let target_uid = env::var("SUDO_UID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v != 0)
            .or_else(|| {
                std::fs::metadata("/home/smk")
                    .ok()
                    .map(|m| m.uid())
                    .filter(|&v| v != 0)
            });
        if let Some(uid) = target_uid {
            let meta = std::fs::metadata("/home/smk").ok();
            let gid = env::var("SUDO_GID")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&v| v != 0)
                .or_else(|| meta.as_ref().map(|m| m.gid()))
                .unwrap_or(uid);
            cmd.uid(uid);
            cmd.gid(gid);
            let home = meta
                .as_ref()
                .and_then(|_| Some("/home/smk"))
                .unwrap_or("/tmp");
            cmd.env("HOME", home);
            cmd.env("USER", "smk");
            cmd.env("LOGNAME", "smk");
            cmd.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
            cmd.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path=/run/user/{uid}/bus"),
            );
        }
    }
    cmd
}

impl Player {
    fn start(port: u16, tuning: Tuning) -> Result<Self, String> {
        let need_idr = Arc::new(AtomicBool::new(false));
        let need_idr_thread = Arc::clone(&need_idr);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let (video_pid, audio_pid) = sniff_program_pids(port, &stop_thread);
            if stop_thread.load(Ordering::SeqCst) {
                return;
            }
            match (video_pid, audio_pid) {
                (Some(v), Some(a)) => {
                    logln!("[gst] stream PIDs: video=0x{v:x} audio=0x{a:x}; starting player")
                }
                (Some(v), None) => logln!(
                    "[gst] stream PID: video=0x{v:x} (no audio PID found); starting video-only player"
                ),
                _ => logln!("[gst] could not read PAT/PMT; starting video-only player"),
            }
            let mut quick_failures = 0u32;
            loop {
            let mut cmd = build_player_command(port, video_pid, audio_pid, tuning);
            crate::net::die_with_parent(&mut cmd);
            let window_closed = Arc::new(AtomicBool::new(false));
            let window_closed_reader = Arc::clone(&window_closed);
            let mut user_closed = false;
            let mut idr_requested = false;
            let cmdline = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            logln!("[gst] running: {cmdline}");
            let mut child = match cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    elogln!("[gst] failed to start player: {e}");
                    return;
                }
            };
            let pid = child.id();
            let proc_info = |pid: u32| -> String {
                let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
                    .unwrap_or_default();
                let keep: Vec<&str> = status
                    .lines()
                    .filter(|l| {
                        l.starts_with("State:")
                            || l.starts_with("Uid:")
                            || l.starts_with("Gid:")
                    })
                    .collect();
                keep.join(" | ")
            };
            logln!("[gst] spawned pid {pid}: {}", proc_info(pid));
            let spawned_at = Instant::now();
            let mut checked = false;
            if let Some(stderr) = child.stderr.take() {
                thread::spawn(move || {
                    use std::io::BufRead;
                    let reader = io::BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        let line = line.trim();
                        let low = line.to_lowercase();
                        if low.contains("window was closed")
                            || low.contains("quit requested")
                            || (low.contains("window") && low.contains("closed"))
                        {
                            window_closed_reader.store(true, Ordering::SeqCst);
                        }
                        if !line.is_empty() {
                            logln!("[gst] {line}");
                        }
                    }
                });
            }
            loop {
                if stop_thread.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        // Exit code 42 is the helper telling us the user
                        // closed the video window.  The stderr marker also
                        // covers a race where it is read after process exit.
                        if window_closed.load(Ordering::SeqCst) || status.code() == Some(42) {
                            user_closed = true;
                            logln!("[gst] video window closed by user");
                        } else if !stop_thread.load(Ordering::SeqCst) {
                            elogln!("[gst] player exited unexpectedly: {status}");
                        }
                        break;
                    }
                    Err(e) => {
                        elogln!("[gst] waiting for player failed: {e}");
                        break;
                    }
                    Ok(None) => {
                        if !idr_requested && spawned_at.elapsed() >= Duration::from_millis(500) {
                            idr_requested = true;
                            need_idr_thread.store(true, Ordering::SeqCst);
                        }
                        if !checked && spawned_at.elapsed() >= Duration::from_secs(2) {
                            checked = true;
                            logln!("[gst] pid {pid} still running after 2s: {}", proc_info(pid));
                        }
                        thread::sleep(Duration::from_millis(80));
                    }
                }
            }
            if stop_thread.load(Ordering::SeqCst) {
                break;
            }
            if user_closed || window_closed.load(Ordering::SeqCst) {
                logln!("[gst] video window closed by user; disconnecting current cast session");
                SESSION_DISCONNECT.store(true, Ordering::SeqCst);
                break;
            }
            if spawned_at.elapsed() > Duration::from_secs(10) {
                quick_failures = 0;
            }
            quick_failures += 1;
            if quick_failures > 3 {
                elogln!("[gst] player keeps failing; giving up until the next connection");
                break;
            }
            logln!("[gst] restarting player");
            thread::sleep(Duration::from_millis(500));
            }
        });
        Ok(Self {
            need_idr,
            stop,
            handle: Some(handle),
        })
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_with_body() {
        let raw = b"SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 5\r\nContent-Length: 18\r\n\r\nwfd_trigger_method";
        let mut buf = raw.to_vec();
        let msg = parse_message(&mut buf).unwrap();
        assert!(!msg.is_response());
        assert_eq!(msg.cseq(), Some(5));
        assert_eq!(msg.body, "wfd_trigger_method");
        assert!(buf.is_empty());
    }

    #[test]
    fn parses_two_messages() {
        let raw = b"OPTIONS * RTSP/1.0\r\nCSeq: 0\r\n\r\nRTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 0\r\n\r\n";
        let mut buf = raw.to_vec();
        let a = parse_message(&mut buf).unwrap();
        let b = parse_message(&mut buf).unwrap();
        assert_eq!(a.start_line, "OPTIONS * RTSP/1.0");
        assert!(b.is_response());
        assert_eq!(b.cseq(), Some(1));
    }

    #[test]
    fn reports_sink_capabilities() {
        assert!(parameter_value("wfd_video_formats", 7236, Quality::P720).unwrap().starts_with("00 00"));
        assert_eq!(
            parameter_value("wfd_client_rtp_ports", 7236, Quality::P720).unwrap(),
            "RTP/AVP/UDP;unicast 7236 0 mode=play"
        );
    }
}
