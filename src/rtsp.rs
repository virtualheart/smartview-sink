//! Minimal Wi-Fi Display (Miracast) RTSP sink plus GStreamer RTP/MPEG-TS player.
//!
//! The phone (WFD source) opens TCP port 7236 and drives the WFD RTSP
//! handshake.  WFD is bidirectional on that single TCP connection: after the
//! source's SET_PARAMETER(trigger SETUP), the sink sends SETUP and PLAY back to
//! the source over the same connection, telling the source where to send RTP.
//! We use UDP port 7236 for the RTP/MPEG-TS stream and hand it to
//! `gst-launch-1.0`.

use std::collections::HashMap;
#[cfg(unix)]
use std::env;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::net::{SocketAddr, ToSocketAddrs};
use std::net::{TcpStream, UdpSocket};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
const SOL_SOCKET: i32 = 1;
#[cfg(unix)]
const SO_RCVBUF: i32 = 8;
#[cfg(unix)]
const SIGTERM: i32 = 15;
const UDP_SNIFF_RCVBUF: i32 = 4 * 1024 * 1024;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn setsockopt(
        socket: i32,
        level: i32,
        name: i32,
        value: *const core::ffi::c_void,
        option_len: u32,
    ) -> i32;
}

#[cfg(unix)]
fn set_udp_rcvbuf(sock: &UdpSocket, bytes: i32) {
    unsafe {
        let _ = setsockopt(
            sock.as_raw_fd(),
            SOL_SOCKET,
            SO_RCVBUF,
            (&bytes as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(not(unix))]
fn set_udp_rcvbuf(_sock: &UdpSocket, _bytes: i32) {
    // Windows uses an OS-selected UDP receive buffer for the first milestone.
}

fn interruptible_sleep(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

/// Video decoder preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoder {
    Auto,
    Hw,
    Sw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoBackend {
    /// Modern GStreamer VA-API plugin (`vah264dec` + `vapostproc`).
    Va,
    /// Legacy GStreamer VA-API plugin (`vaapih264dec`).
    VaLegacy,
    /// Software H.264 decoding (`avdec_h264`).
    Sw,
}

impl VideoBackend {
    fn label(self) -> &'static str {
        match self {
            VideoBackend::Va => "VA-API hardware (vah264dec + vapostproc)",
            VideoBackend::VaLegacy => "VA-API legacy hardware (vaapih264dec)",
            VideoBackend::Sw => "software (avdec_h264)",
        }
    }

    fn is_hw(self) -> bool {
        !matches!(self, VideoBackend::Sw)
    }
}

fn has_gst_element(name: &str) -> bool {
    Command::new("gst-inspect-1.0")
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn detected_hw_backend() -> VideoBackend {
    static DETECTED: OnceLock<VideoBackend> = OnceLock::new();
    *DETECTED.get_or_init(|| {
        // Avoid probing VA-API when no DRM render node is present.
        if Path::new("/dev/dri/renderD128").exists() {
            if has_gst_element("vah264dec") && has_gst_element("vapostproc") {
                return VideoBackend::Va;
            }
            if has_gst_element("vaapih264dec") {
                return VideoBackend::VaLegacy;
            }
        }
        VideoBackend::Sw
    })
}

fn resolve_backend(pref: Decoder) -> VideoBackend {
    match pref {
        Decoder::Sw => VideoBackend::Sw,
        Decoder::Auto | Decoder::Hw => detected_hw_backend(),
    }
}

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
    pub decoder: Decoder,
    /// Play the AAC audio stream only; skip video decoding and the video window.
    pub audio_only: bool,
}
const WFD_AUDIO_CODECS: &str = "AAC 00000007 00";

/// Set by the player thread when the user closes the video window.  The App
/// consumes this and tears down only the current cast session, leaving the
/// sink running and advertising for the next phone connection.
static SESSION_DISCONNECT: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_disconnect_request() -> bool {
    SESSION_DISCONNECT.swap(false, Ordering::SeqCst)
}

#[cfg(unix)]
pub struct RtspSink {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(unix)]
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

#[cfg(unix)]
impl Drop for RtspSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
fn connect_loop(addr: SocketAddr, stop: Arc<AtomicBool>, port: u16, tuning: Tuning) {
    let mut failures: u32 = 0;
    let mut last_log: Option<std::time::Instant> = None;
    let mut retry_ms: u64 = 100;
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
                retry_ms = 100;
                last_log = None;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_nodelay(true);
                serve_connection(stream, &stop, port, tuning);
                logln!("[rtsp] connection closed");
                if !stop.load(Ordering::SeqCst) {
                    interruptible_sleep(&stop, Duration::from_millis(500));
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
                interruptible_sleep(&stop, Duration::from_millis(retry_ms));
                retry_ms = (retry_ms * 2).min(300);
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
    let mut i = 0usize;
    let len = buf.len();
    while i + 1 < len {
        if buf[i] == b'\r' && i + 3 < len && buf[i + 1] == b'\n' && buf[i + 2] == b'\r' && buf[i + 3] == b'\n' {
            return Some((i, 4));
        }
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, 2));
        }
        i += 1;
    }
    None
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

pub(crate) fn serve_connection(mut stream: TcpStream, stop: &AtomicBool, port: u16, tuning: Tuning) {
    let mut state = ConnState::new(port, tuning);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    // Ask for a fresh keyframe periodically: on a busy radio some RTP packets
    // are lost in bursts, and a new IDR clears the resulting visual artifacts.
    let mut last_idr: Option<Instant> = None;
    let mut steady_timeout = false;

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
        if state.player.is_some() && !state.tuning.audio_only {
            // With loss low again, refresh every 5 s instead of every 2 s so
            // keyframe bursts do not add load to the shared radio.
            let refresh_due = last_idr.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            let player_asked = state
                .player
                .as_ref()
                .is_some_and(|p| p.need_idr.swap(false, Ordering::SeqCst));
            if player_asked || refresh_due {
                match send_idr_request(&mut stream, &mut state) {
                    Ok(()) => {
                        last_idr = Some(Instant::now());
                        if !steady_timeout {
                            steady_timeout = true;
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                        }
                    }
                    Err(e) => {
                        elogln!("[rtsp] keyframe request failed: {e}");
                        if matches!(
                            e.kind(),
                            io::ErrorKind::BrokenPipe
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::NotConnected
                        ) {
                            state.closing = true;
                            break;
                        }
                    }
                }
            }
        } else {
            last_idr = None;
            if steady_timeout {
                steady_timeout = false;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            }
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
    use std::fmt::Write as _;
    let mut out = String::with_capacity(256 + body.len());
    let _ = write!(out, "RTSP/1.0 {code} {reason}\r\nCSeq: {cseq}\r\n");
    for (k, v) in headers {
        let _ = write!(out, "{k}: {v}\r\n");
    }
    if let Some((k, v)) = ctype {
        let _ = write!(out, "{k}: {v}\r\n");
    }
    let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len());
    stream.write_all(out.as_bytes())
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

/// On Windows the stock `gst-launch-1.0` player creates its own top-level
/// video window but does not report a window-close event to us.  Watch the
/// child's visible window so closing it still disconnects only this session.
#[cfg(windows)]
fn child_has_video_window(pid: u32) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Search {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = &mut *(lparam.0 as *mut Search);
        let mut window_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut window_pid));
            if window_pid == search.pid && IsWindowVisible(hwnd).as_bool() {
                let mut rect = RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_ok()
                    && rect.right - rect.left > 40
                    && rect.bottom - rect.top > 40
                {
                    search.found = true;
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }

    let mut search = Search { pid, found: false };
    unsafe {
        let _ = EnumWindows(
            Some(callback),
            LPARAM((&mut search as *mut Search) as isize),
        );
    }
    search.found
}

#[cfg(windows)]
fn player_window_closed(pid: u32, seen: bool) -> bool {
    seen && !child_has_video_window(pid)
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
fn rtp_payload_offset(packet: &[u8]) -> usize {
    if packet.len() < 12 || (packet[0] >> 6) != 2 {
        return 0;
    }
    let mut hdr = 12 + 4 * usize::from(packet[0] & 0x0f);
    // Handle optional RTP header extension (X bit).
    if (packet[0] & 0x10) != 0 {
        if hdr + 4 > packet.len() {
            return packet.len();
        }
        let ext_words = (usize::from(packet[hdr + 2]) << 8) | usize::from(packet[hdr + 3]);
        hdr += 4 + 4 * ext_words;
    }
    hdr
}

fn sniff_program_pids(
    port: u16,
    stop: &AtomicBool,
    audio_only: bool,
) -> (Option<u16>, Option<u16>) {
    let sock = match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(s) => s,
        Err(e) => {
            elogln!("[gst] PID sniffer could not bind UDP port {port}: {e}");
            return (None, None);
        }
    };
    set_udp_rcvbuf(&sock, UDP_SNIFF_RCVBUF);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut first_seen: Option<Instant> = None;
    let mut pmt_pid: Option<u16> = None;
    let mut video: Option<u16> = None;
    let mut audio: Option<u16> = None;
    let mut pmt_parsed = false;
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::SeqCst) {
        let have_needed_pids = if audio_only {
            audio.is_some()
        } else {
            video.is_some() && (audio.is_some() || pmt_parsed)
        };
        if have_needed_pids {
            break;
        }
        // The phone may complete RTSP PLAY without sending any RTP until the
        // user actually starts a video (e.g. casting from Samsung Gallery).
        // Keep waiting for the first packet for as long as the session is
        // alive; once packets flow, give PAT/PMT a short while to expose both
        // stream PIDs.
        if let Some(t0) = first_seen {
            let max_wait = if audio.is_some() {
                Duration::from_millis(1000)
            } else {
                Duration::from_millis(1500)
            };
            if t0.elapsed() > max_wait {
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
        // Strip the RTP header (12 bytes + 4 per CSRC + optional extension).
        // Raw TS over UDP has no header and starts directly with 0x47.
        let rtp_hdr = rtp_payload_offset(packet);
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
                pmt_parsed = true;
            }
        }
    }
    (video, audio)
}

#[cfg(windows)]
fn player_helper_path() -> Option<std::path::PathBuf> {
    None
}

#[cfg(unix)]
fn player_helper_path() -> Option<std::path::PathBuf> {
    if let Some(path) = env::var_os("SMARTVIEW_PLAYER_HELPER") {
        let path = std::path::PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    // Release archive layout: <dir>/smartview-sink + <dir>/scripts/...,
    // FHS layout: <prefix>/bin/smartview-sink + <prefix>/scripts/...,
    // source-tree layout: target/release/smartview-sink + repo/scripts/...
    [
        exe_dir.join("scripts").join("gst-smart-player.py"),
        exe_dir.join("gst-smart-player.py"),
        exe_dir.join("..").join("scripts").join("gst-smart-player.py"),
        exe_dir.join("..").join("..").join("scripts").join("gst-smart-player.py"),
    ]
    .into_iter()
    .find(|helper| helper.is_file())
}

#[cfg(unix)]
fn warn_missing_helper_once() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "smartview-sink: warning: scripts/gst-smart-player.py not found; \
             falling back to plain gst-launch-1.0 (no smart crop, auto-fit, or resize letterboxing)"
        );
    });
}

fn build_player_command(
    port: u16,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    tuning: Tuning,
    backend: VideoBackend,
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

    if tuning.audio_only {
        // Audio-only mode deliberately skips video decoding, ximagesink, and
        // the smart-window helper.  The phone still sends its normal MPEG-TS
        // stream (with both PIDs); tsdemux simply drops the unlinked video pad.
        let audio_chain = match audio_pid {
            Some(a) => format!(
                "tsdemux name=demux latency={ts_latency} \
                 demux.audio_0_{a:04x} ! {enc_queue} ! aacparse ! avdec_aac ! audioconvert ! audioresample ! {raw_queue} ! autoaudiosink {sync}"
            ),
            None => format!(
                "tsdemux latency={ts_latency} ! aacparse ! avdec_aac ! audioconvert ! audioresample ! {raw_queue} ! autoaudiosink {sync}"
            ),
        };
        let pipeline = format!(
            "udpsrc port={port} buffer-size=4194304 caps={caps} ! rtpjitterbuffer latency={} drop-on-latency=true ! rtpmp2tdepay ! {audio_chain}",
            tuning.latency_ms
        );
        let mut cmd = Command::new("gst-launch-1.0");
        cmd.arg("-q");
        for arg in pipeline.split_whitespace() {
            cmd.arg(arg);
        }
        return configure_player_env(cmd);
    }

    let helper = player_helper_path();
    #[cfg(unix)]
    if helper.is_none() {
        warn_missing_helper_once();
    }
    // ximagesink renders correctly on radeonsi/Xfce, but on its own it does
    // not scale a frame when the window is resized.  When VA-API hardware
    // decoding + post-processing are available, `vapostproc add-borders=true`
    // handles scaling, letterboxing and NV12->BGRx conversion on the GPU
    // (61-81% less CPU than software).  Otherwise fall back to the proven
    // software crop/scale/letterbox chain.
    let video_elements = if helper.is_some() {
        match backend {
            VideoBackend::Va => format!(
                "vah264dec ! {raw_queue} ! video/x-raw,format=NV12 \
                 ! videocrop name=smartcrop left=0 right=0 top=0 bottom=0 \
                 ! vapostproc name=smartpost add-borders=true \
                 ! capsfilter name=boxcaps caps=\"video/x-raw,format=BGRx,width=1280,height=720,pixel-aspect-ratio=1/1\" \
                 ! videoconvert ! ximagesink name=smartsink force-aspect-ratio=false {sync}"
            ),
            VideoBackend::VaLegacy => format!(
                "vaapih264dec ! {raw_queue} ! videoconvert ! video/x-raw,format=I420 \
                 ! videocrop name=smartcrop left=0 right=0 top=0 bottom=0 \
                 ! videoscale name=smartscale \
                 ! capsfilter name=scalecaps caps=\"video/x-raw,format=I420,width=1280,height=720\" \
                 ! videobox name=smartbox fill=black \
                 ! capsfilter name=boxcaps caps=\"video/x-raw,format=I420,width=1280,height=720\" \
                 ! videoconvert ! ximagesink name=smartsink force-aspect-ratio=false {sync}"
            ),
            VideoBackend::Sw => format!(
                "avdec_h264 ! {raw_queue} ! videoconvert ! video/x-raw,format=I420 \
                 ! videocrop name=smartcrop left=0 right=0 top=0 bottom=0 \
                 ! videoscale name=smartscale \
                 ! capsfilter name=scalecaps caps=\"video/x-raw,format=I420,width=1280,height=720\" \
                 ! videobox name=smartbox fill=black \
                 ! capsfilter name=boxcaps caps=\"video/x-raw,format=I420,width=1280,height=720\" \
                 ! videoconvert ! ximagesink name=smartsink force-aspect-ratio=false {sync}"
            ),
        }
    } else {
        match backend {
            VideoBackend::Va => format!(
                "vah264dec ! {raw_queue} ! vapostproc add-borders=true \
                 ! video/x-raw,format=BGRx,pixel-aspect-ratio=1/1 \
                 ! videoconvert ! autovideosink {sync}"
            ),
            VideoBackend::VaLegacy => {
                format!("vaapih264dec ! {raw_queue} ! videoconvert ! autovideosink {sync}")
            }
            VideoBackend::Sw => {
                format!("avdec_h264 ! {raw_queue} ! videoconvert ! autovideosink {sync}")
            }
        }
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

#[cfg(unix)]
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

#[cfg(windows)]
fn configure_player_env(cmd: Command) -> Command {
    // On Windows GStreamer uses the current user's desktop and audio session.
    cmd
}

impl Player {
    fn start(port: u16, tuning: Tuning) -> Result<Self, String> {
        let need_idr = Arc::new(AtomicBool::new(false));
        let need_idr_thread = Arc::clone(&need_idr);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let (video_pid, audio_pid) =
                sniff_program_pids(port, &stop_thread, tuning.audio_only);
            if stop_thread.load(Ordering::SeqCst) {
                return;
            }
            let mut active_backend = if tuning.audio_only {
                VideoBackend::Sw
            } else {
                resolve_backend(tuning.decoder)
            };
            let mut hw_fallback_used = false;
            if tuning.audio_only {
                match audio_pid {
                    Some(a) => logln!(
                        "[gst] audio-only stream PID: audio=0x{a:x}; starting audio-only player"
                    ),
                    None => logln!(
                        "[gst] audio-only mode: no audio PID found in PAT/PMT; trying audio-only player"
                    ),
                }
            } else {
                match (video_pid, audio_pid) {
                    (Some(v), Some(a)) => {
                        logln!(
                            "[gst] stream PIDs: video=0x{v:x} audio=0x{a:x}; starting player ({})",
                            active_backend.label()
                        )
                    }
                    (Some(v), None) => logln!(
                        "[gst] stream PID: video=0x{v:x} (no audio PID found); starting video-only player ({})",
                        active_backend.label()
                    ),
                    _ => logln!(
                        "[gst] could not read PAT/PMT; starting video-only player ({})",
                        active_backend.label()
                    ),
                }
            }
            let mut quick_failures = 0u32;
            loop {
            let mut cmd = build_player_command(port, video_pid, audio_pid, tuning, active_backend);
            #[cfg(unix)]
            crate::net::die_with_parent(&mut cmd);
            let window_closed = Arc::new(AtomicBool::new(false));
            let window_closed_reader = Arc::clone(&window_closed);
            let player_ready = Arc::new(AtomicBool::new(false));
            let player_ready_reader = Arc::clone(&player_ready);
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
            if crate::debug_enabled() {
                logln!("[gst] spawned pid {pid}: {}", proc_info(pid));
            } else if tuning.audio_only {
                logln!("[gst] spawned pid {pid} (audio-only AAC)");
            } else {
                logln!("[gst] spawned pid {pid} ({})", active_backend.label());
            }
            let spawned_at = Instant::now();
            let mut checked = false;
            #[cfg(windows)]
            let mut video_window_seen = false;
            #[cfg(windows)]
            let mut video_window_missing_since: Option<Instant> = None;
            if let Some(stderr) = child.stderr.take() {
                thread::spawn(move || {
                    use std::io::BufRead;
                    let reader = io::BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        let line = line.trim();
                        let low = line.to_lowercase();
                        if low.contains("pipeline playing") {
                            player_ready_reader.store(true, Ordering::SeqCst);
                        }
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
                    // Ask the helper to shut down cleanly so VA-API/DRM/X11
                    // resources are released before falling back to SIGKILL.
                    #[cfg(unix)]
                    unsafe {
                        kill(child.id() as i32, SIGTERM);
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = child.kill();
                    }
                    let deadline = Instant::now() + Duration::from_millis(500);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) => break,
                            Ok(None) if Instant::now() < deadline => {
                                thread::sleep(Duration::from_millis(25));
                            }
                            _ => {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                        }
                    }
                    break;
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        // Exit code 42 is the Linux helper telling us the user
                        // closed the video window.  The stderr marker also
                        // covers a race where it is read after process exit.
                        // On Windows the player window disappearing is the
                        // signal, since gst-launch does not emit exit code 42.
                        #[cfg(windows)]
                        let desktop_window_closed =
                            player_window_closed(pid, video_window_seen);
                        #[cfg(not(windows))]
                        let desktop_window_closed = false;
                        if window_closed.load(Ordering::SeqCst)
                            || status.code() == Some(42)
                            || desktop_window_closed
                        {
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
                        #[cfg(windows)]
                        {
                            let now = Instant::now();
                            if child_has_video_window(pid) {
                                video_window_seen = true;
                                video_window_missing_since = None;
                            } else if video_window_seen {
                                let missing_since =
                                    *video_window_missing_since.get_or_insert(now);
                                // Give the video sink a moment to recreate its
                                // window during a pipeline state change before
                                // treating the window as closed by the user.
                                if now.duration_since(missing_since)
                                    >= Duration::from_millis(750)
                                {
                                    logln!("[gst] video window was closed by user; stopping player");
                                    window_closed.store(true, Ordering::SeqCst);
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                            }
                        }
                        if !tuning.audio_only
                            && !idr_requested
                            && (player_ready.load(Ordering::SeqCst)
                                || spawned_at.elapsed() >= Duration::from_millis(350))
                        {
                            idr_requested = true;
                            need_idr_thread.store(true, Ordering::SeqCst);
                        }
                        if !checked && spawned_at.elapsed() >= Duration::from_secs(2) {
                            checked = true;
                            if crate::debug_enabled() {
                                logln!("[gst] pid {pid} still running after 2s: {}", proc_info(pid));
                            } else {
                                logln!("[gst] pid {pid} still running after 2s");
                            }
                        }
                        let poll = if spawned_at.elapsed() < Duration::from_secs(1) {
                            Duration::from_millis(30)
                        } else {
                            Duration::from_millis(100)
                        };
                        thread::sleep(poll);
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
            // If hardware decoding failed quickly before stabilizing, fall back
            // to software decoding automatically for this session.
            if active_backend.is_hw()
                && !hw_fallback_used
                && spawned_at.elapsed() < Duration::from_secs(5)
            {
                hw_fallback_used = true;
                active_backend = VideoBackend::Sw;
                elogln!(
                    "[gst] hardware decoder failed quickly; falling back to software (avdec_h264)"
                );
                continue;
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
            interruptible_sleep(&stop_thread, Duration::from_millis(500));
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

    #[test]
    fn audio_only_pipeline_skips_video_and_helper() {
        let tuning = Tuning {
            latency_ms: 50,
            sync: false,
            quality: Quality::P720,
            decoder: Decoder::Auto,
            audio_only: true,
        };
        let cmd = build_player_command(
            7236,
            Some(0x1011),
            Some(0x1012),
            tuning,
            VideoBackend::Va,
        );
        assert_eq!(cmd.get_program().to_string_lossy(), "gst-launch-1.0");
        let args = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(args.contains("demux.audio_0_1012"), "{args}");
        assert!(args.contains("avdec_aac"), "{args}");
        assert!(args.contains("autoaudiosink"), "{args}");
        for forbidden in [
            "h264parse",
            "avdec_h264",
            "vah264dec",
            "ximagesink",
            "autovideosink",
            "smartcrop",
        ] {
            assert!(!args.contains(forbidden), "unexpected {forbidden}: {args}");
        }
    }

    #[test]
    fn audio_only_unknown_pid_uses_audio_pad() {
        let tuning = Tuning {
            latency_ms: 50,
            sync: false,
            quality: Quality::P720,
            decoder: Decoder::Auto,
            audio_only: true,
        };
        let cmd = build_player_command(7236, None, None, tuning, VideoBackend::Sw);
        let args = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(args.contains("tsdemux latency=25 ! aacparse"), "{args}");
        assert!(!args.contains("demux.audio"), "{args}");
        assert!(!args.contains("h264parse"), "{args}");
        assert!(!args.contains("avdec_h264"), "{args}");
    }

    #[test]
    fn parses_rtp_header_offsets() {
        // Basic RTP v2 header (12 bytes)
        let basic = [0x80u8; 20];
        assert_eq!(rtp_payload_offset(&basic), 12);
        // RTP v2 with 2 CSRCs (12 + 8 = 20 bytes)
        let mut csrc = [0x82u8; 28];
        csrc[0] = 0x82;
        assert_eq!(rtp_payload_offset(&csrc), 20);
        // RTP v2 with header extension of 1 word (12 + 4 + 4 = 20 bytes)
        let mut ext = [0u8; 32];
        ext[0] = 0x90;
        ext[14] = 0;
        ext[15] = 1;
        assert_eq!(rtp_payload_offset(&ext), 20);
        // Raw MPEG-TS packet (starts with 0x47, not RTP v2)
        let mut raw_ts = [0u8; 188];
        raw_ts[0] = 0x47;
        assert_eq!(rtp_payload_offset(&raw_ts), 0);
    }

    #[test]
    fn finds_header_end_single_pass() {
        assert_eq!(find_header_end(b"A: 1\r\n\r\nbody"), Some((4, 4)));
        assert_eq!(find_header_end(b"A: 1\n\nbody"), Some((4, 2)));
        assert_eq!(find_header_end(b"A: 1\r\n"), None);
    }
}
