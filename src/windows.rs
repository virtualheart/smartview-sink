//! Windows backend for smartview-sink.
//!
//! Windows owns the Wi-Fi Direct radio through WinRT, so this backend does not
//! use wpa_supplicant or DHCP helpers.  It advertises a Miracast sink through
//! `WiFiDirectAdvertisementPublisher` + the Windows WFD provider, accepts the
//! phone's Wi-Fi Direct connection request, and runs the same WFD RTSP/RTP
//! protocol and GStreamer playback path used by the Linux core.

use std::env;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use windows::core::{s, w, BOOL, GUID};
use windows::Devices::WiFiDirect::{
    WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
    WiFiDirectAdvertisementPublisherStatus, WiFiDirectConnectionListener,
    WiFiDirectConnectionParameters, WiFiDirectConnectionRequest,
    WiFiDirectDevice,
};
use windows::Foundation::TypedEventHandler;
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows_future::AsyncStatus;

use crate::rtsp::{self, Decoder, Quality, Tuning};

const WFD_PORT: u16 = 7236;
const WFD_PROVIDER_COMMAND_GUID: GUID =
    GUID::from_u128(0xb7d94b4d_5db1_4e70_b5c3_dd003eeebe66);

static STOP: AtomicBool = AtomicBool::new(false);

pub(crate) fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

extern "system" fn ctrl_handler(_ctrl_type: u32) -> BOOL {
    request_stop();
    BOOL(1)
}

struct Config {
    debug: Option<PathBuf>,
    tuning: Tuning,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            debug: None,
            tuning: Tuning {
                latency_ms: 50,
                sync: false,
                quality: Quality::P720,
                decoder: Decoder::Auto,
                audio_only: false,
            },
        }
    }
}

fn usage() -> &'static str {
    "smartview-sink — Windows Wi-Fi Direct / Miracast sink (Smart View receiver)

USAGE:
    smartview-sink [OPTIONS]

OPTIONS:
    --debug <file>       Write detailed logs to <file>
    --quality <q>        720p | 1080p | max (default: 720p)
    --decoder <mode>     auto | hw | sw (default: sw on Windows for now)
    --latency <ms>       Jitter buffer, 20-2000 (default: 50)
    --sync               Sync video/audio to the pipeline clock
    --no-sync            Show frames on arrival (default)
    --audio-only         Play AAC audio only; skip video decoding and the video window
    -h, --help           Show this help

Linux-only options (--name, --iface, --role, --subnet, --no-dhcp, --channel)
are accepted for compatibility and ignored on Windows; Windows manages
Wi-Fi Direct itself and shows this PC's name to the phone.

NOTES:
    Requires Windows 10 1903+ x64 with Wi-Fi Direct support and GStreamer
    (gst-launch-1.0 with autovideosink, tsdemux, avdec_h264 and avdec_aac)
    installed on PATH.
    Close the video window to disconnect only the current cast session
    (unless --audio-only is used; then stop casting on the phone).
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
            "--name" => {
                let _ = args.next().ok_or("--name requires a value")?;
                logln!("[warn] --name is Linux-only and ignored on Windows (the phone shows this PC's name)");
            }
            "--debug" => {
                cfg.debug = Some(PathBuf::from(
                    args.next().ok_or("--debug requires a file name")?,
                ));
            }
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
            "--sync" => cfg.tuning.sync = true,
            "--no-sync" => cfg.tuning.sync = false,
            "--audio-only" => cfg.tuning.audio_only = true,
            "--no-dhcp" => {}
            "--iface" | "--role" | "--subnet" | "--channel" => {
                let option = arg.clone();
                let value = args
                    .next()
                    .ok_or_else(|| format!("{option} requires a value"))?;
                logln!("[warn] {option} {value} is Linux-only and ignored on Windows");
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Some(cfg))
}

type WfdOpen = unsafe extern "system" fn(u32, *mut u32, *mut isize) -> u32;
type WfdClose = unsafe extern "system" fn(isize) -> u32;
type WfdNotify = unsafe extern "system" fn(GUID, u32, *const u8) -> u32;

/// Windows' built-in Miracast advertisement provider.  WinRT exposes the
/// Wi-Fi Direct publisher but not the WFD IE/sink role; the provider entry
/// points in wlanapi.dll are used the same way Windows' own receiver does.
struct Advertise {
    publisher: WiFiDirectAdvertisementPublisher,
    listener: WiFiDirectConnectionListener,
    module: HMODULE,
    close: WfdClose,
    notify: WfdNotify,
    handle: isize,
    enabled: bool,
    sink: bool,
}

impl Advertise {
    fn new() -> Result<Self, String> {
        unsafe {
            let publisher = WiFiDirectAdvertisementPublisher::new().map_err(werr)?;
            let listener = WiFiDirectConnectionListener::new().map_err(werr)?;
            let ad = publisher.Advertisement().map_err(werr)?;
            ad.SetIsAutonomousGroupOwnerEnabled(false).map_err(werr)?;
            ad.SetListenStateDiscoverability(WiFiDirectAdvertisementListenStateDiscoverability::Normal)
                .map_err(werr)?;

            let module = LoadLibraryW(w!("wlanapi.dll")).map_err(werr)?;
            let symbols = (|| -> Result<(WfdOpen, WfdClose, WfdNotify), String> {
                let open = GetProcAddress(module, s!("WFDOpenHandle"))
                    .ok_or("Windows does not expose WFDOpenHandle")?;
                let close = GetProcAddress(module, s!("WFDCloseHandle"))
                    .ok_or("Windows does not expose WFDCloseHandle")?;
                let notify = GetProcAddress(module, s!("WlanNotifyVsIeProviderInt"))
                    .ok_or("This Windows version does not expose the Miracast advertisement provider")?;
                Ok((
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, WfdOpen>(open),
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, WfdClose>(close),
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, WfdNotify>(notify),
                ))
            })();
            let (open_fn, close, notify) = match symbols {
                Ok(v) => v,
                Err(e) => {
                    let _ = FreeLibrary(module);
                    return Err(e);
                }
            };
            let mut handle = 0isize;
            let mut version = 0u32;
            let result = open_fn(1, &mut version, &mut handle);
            if result != 0 {
                let _ = FreeLibrary(module);
                return Err(format!("Windows could not open Miracast (error {result})"));
            }
            Ok(Self {
                publisher,
                listener,
                module,
                close,
                notify,
                handle,
                enabled: false,
                sink: false,
            })
        }
    }

    fn start(&mut self) -> Result<(), String> {
        self.publisher.Start().map_err(werr)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if STOP.load(Ordering::SeqCst) {
                return Err("stopped while starting Wi-Fi Direct".to_string());
            }
            match self.publisher.Status().map_err(werr)? {
                WiFiDirectAdvertisementPublisherStatus::Started => break,
                WiFiDirectAdvertisementPublisherStatus::Aborted => {
                    return Err(
                        "Wi-Fi Direct could not start; check Wi-Fi is on and close other wireless-display receivers"
                            .to_string(),
                    );
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err("Wi-Fi Direct did not start within 8s; check Wi-Fi is on".to_string());
            }
            thread::sleep(Duration::from_millis(40));
        }
        self.command(0, 0, WFD_PORT as u32)?;
        self.enabled = true;
        self.command(3, 1, 0)?;
        self.sink = true;
        Ok(())
    }

    fn command(&self, command: u32, role: u32, port: u32) -> Result<(), String> {
        let mut message = [0u8; 20];
        message[..4].copy_from_slice(&command.to_le_bytes());
        message[4..8].copy_from_slice(&role.to_le_bytes());
        message[16..].copy_from_slice(&port.to_le_bytes());
        let result = unsafe {
            (self.notify)(
                WFD_PROVIDER_COMMAND_GUID,
                message.len() as u32,
                message.as_ptr(),
            )
        };
        if result != 0 {
            Err(format!("Windows Miracast provider command {command} failed ({result})"))
        } else {
            Ok(())
        }
    }
}

impl Drop for Advertise {
    fn drop(&mut self) {
        if self.sink {
            let _ = self.command(3, 0, 0);
        }
        if self.enabled {
            let _ = self.command(1, 0, 0);
        }
        let _ = self.publisher.Stop();
        unsafe {
            let _ = (self.close)(self.handle);
            let _ = FreeLibrary(self.module);
        }
    }
}

fn werr(error: windows::core::Error) -> String {
    format!("{error}")
}

fn ipv4_pair(device: &WiFiDirectDevice) -> Result<(Ipv4Addr, Ipv4Addr), String> {
    let endpoints = device.GetConnectionEndpointPairs().map_err(werr)?;
    for endpoint in &endpoints {
        let local = endpoint
            .LocalHostName()
            .map_err(werr)?
            .CanonicalName()
            .map_err(werr)?
            .to_string()
            .parse::<IpAddr>();
        let remote = endpoint
            .RemoteHostName()
            .map_err(werr)?
            .CanonicalName()
            .map_err(werr)?
            .to_string()
            .parse::<IpAddr>();
        if let (Ok(IpAddr::V4(local)), Ok(IpAddr::V4(remote))) = (local, remote) {
            return Ok((local, remote));
        }
    }
    Err("Windows did not provide IPv4 Wi-Fi Direct endpoints".to_string())
}

fn connect_device(request: &WiFiDirectConnectionRequest) -> Result<WiFiDirectDevice, String> {
    let info = request.DeviceInformation().map_err(werr)?;
    let name = info.Name().map_err(werr)?.to_string();
    logln!("[win] Wi-Fi Direct request from '{name}'; connecting...");
    let parameters = WiFiDirectConnectionParameters::new().map_err(werr)?;
    let operation = WiFiDirectDevice::FromIdAsync2(&info.Id().map_err(werr)?, &parameters)
        .map_err(werr)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while operation.Status().map_err(werr)? == AsyncStatus::Started {
        if STOP.load(Ordering::SeqCst) || Instant::now() >= deadline {
            let _ = operation.Cancel();
            return Err("Wi-Fi Direct connection was cancelled or timed out".to_string());
        }
        thread::sleep(Duration::from_millis(30));
    }
    operation.GetResults().map_err(|_| {
        format!(
            "Windows could not connect to the phone (status {}, error 0x{:08X})",
            operation.Status().map(|s| s.0).unwrap_or(-1),
            operation.ErrorCode().map(|c| c.0).unwrap_or(-1)
        )
    })
}

fn connect_rtsp_from(local: Ipv4Addr, remote: Ipv4Addr) -> std::io::Result<TcpStream> {
    // Bind the socket to the Wi-Fi Direct P2P address explicitly. A Windows
    // machine often has Wi-Fi/Ethernet/VPN routes at the same time, and an
    // unbound connect can leave through the wrong interface.
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.bind(&SocketAddr::from((local, 0)).into())?;
    socket.connect_timeout(
        &SocketAddr::from((remote, WFD_PORT)).into(),
        Duration::from_secs(5),
    )?;
    Ok(socket.into())
}

/// Accept an RTSP connection either dialed by the sink (as on Linux) or
/// dialed inward by the phone, using the local/remote P2P addresses.
fn open_rtsp(
    guard: &TcpListener,
    local: Ipv4Addr,
    remote: Ipv4Addr,
) -> Result<TcpStream, String> {
    match connect_rtsp_from(local, remote) {
        Ok(stream) => {
            logln!("[win] connected RTSP to phone {remote}:{WFD_PORT} from local {local}");
            return Ok(stream);
        }
        Err(e) => {
            logln!("[win] phone RTSP dial failed ({e}); waiting for an inbound session");
        }
    }
    // The phone may instead open the RTSP control connection to the sink.
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if STOP.load(Ordering::SeqCst) {
            return Err("stopped while waiting for RTSP".to_string());
        }
        match guard.accept() {
            Ok((stream, address)) if address.ip() == IpAddr::V4(remote) => {
                logln!("[win] accepted RTSP from phone {address} on local {local}");
                return Ok(stream);
            }
            Ok((_stream, address)) => {
                logln!("[win] rejected RTSP connection from unexpected peer {address}");
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(format!("RTSP accept failed: {e}")),
        }
    }
    Err("the phone did not start a Miracast RTSP session".to_string())
}

fn configure_stream(stream: &TcpStream) -> Result<(), String> {
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(120)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    Ok(())
}

struct Apartment;
impl Apartment {
    fn new() -> Result<Self, String> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED).map_err(werr)? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

pub(crate) fn main() {
    let cfg = match parse_config() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return,
        Err(e) => {
            elogln!("smartview-sink: {e}\n\n{}", usage());
            process::exit(2);
        }
    };
    if let Some(path) = &cfg.debug {
        if let Err(e) = crate::init_debug_file(path) {
            elogln!("smartview-sink: {e}");
            process::exit(1);
        }
        logln!("[debug] logging to {}", path.display());
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }
    if let Err(e) = run(cfg) {
        elogln!("[smartview] error: {e}");
        process::exit(1);
    }
}

fn run(cfg: Config) -> Result<(), String> {
    let audio_only = cfg.tuning.audio_only;
    let _apartment = Apartment::new()?;
    let guard = TcpListener::bind(("0.0.0.0", WFD_PORT)).map_err(|e| {
        format!(
            "cannot listen on RTSP TCP {WFD_PORT}: {e}; close Windows Wireless Display or other Miracast receivers"
        )
    })?;
    guard
        .set_nonblocking(true)
        .map_err(|e| format!("cannot set RTSP listener nonblocking: {e}"))?;
    let mut advertise = Advertise::new()?;
    let (request_tx, request_rx): (SyncSender<WiFiDirectConnectionRequest>, _) = mpsc::sync_channel(1);
    let pending = Arc::new(AtomicBool::new(false));
    let callback_pending = Arc::clone(&pending);
    let token = advertise
        .listener
        .ConnectionRequested(&TypedEventHandler::new(
            move |_sender: windows::core::Ref<'_, WiFiDirectConnectionListener>,
                  args: windows::core::Ref<'_, windows::Devices::WiFiDirect::WiFiDirectConnectionRequestedEventArgs>| {
                let Ok(args) = args.ok() else {
                    return Ok(());
                };
                if STOP.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if callback_pending.swap(true, Ordering::AcqRel) {
                    logln!("[win] ignoring another connection request while one is being handled");
                    return Ok(());
                }
                match args.GetConnectionRequest() {
                    Ok(request) => {
                        if request_tx.try_send(request).is_err() {
                            callback_pending.store(false, Ordering::Release);
                        }
                    }
                    Err(e) => {
                        callback_pending.store(false, Ordering::Release);
                        elogln!("[win] connection request error: {e}");
                    }
                }
                Ok(())
            },
        ))
        .map_err(werr)?;

    let result = (|| -> Result<(), String> {
        advertise.start()?;
        logln!("[win] Windows-native Miracast advertisement is active");
        if audio_only {
            logln!(
                "[smartview] sink ready on Windows (phone sees this PC's name; audio-only mode, stop casting on the phone = disconnect; Ctrl+C = stop)"
            );
        } else {
            logln!(
                "[smartview] sink ready on Windows (phone sees this PC's name; close video window = disconnect session; Ctrl+C = stop)"
            );
        }
        while !STOP.load(Ordering::SeqCst) {
            let request = match request_rx.recv_timeout(Duration::from_millis(150)) {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let result = handle_phone(&guard, &request, cfg.tuning);
            pending.store(false, Ordering::Release);
            if let Err(e) = result {
                if !STOP.load(Ordering::SeqCst) {
                    elogln!("[win] session ended: {e}");
                }
            }
        }
        Ok(())
    })();
    let _ = advertise.listener.RemoveConnectionRequested(token);
    result
}

fn handle_phone(
    guard: &TcpListener,
    request: &WiFiDirectConnectionRequest,
    tuning: Tuning,
) -> Result<(), String> {
    let device = connect_device(request)?;
    let result = (|| -> Result<(), String> {
        let (local, remote) = ipv4_pair(&device)?;
        logln!("[win] Wi-Fi Direct connected: {local} <-> {remote}");
        let stream = open_rtsp(guard, local, remote)?;
        configure_stream(&stream)?;
        let session_stop = Arc::new(AtomicBool::new(false));
        let session_stop_thread = Arc::clone(&session_stop);
        let handle = thread::spawn(move || {
            rtsp::serve_connection(stream, &session_stop_thread, WFD_PORT, tuning);
            logln!("[rtsp] connection closed");
        });
        while !handle.is_finished() {
            if STOP.load(Ordering::SeqCst) {
                session_stop.store(true, Ordering::SeqCst);
                break;
            }
            if rtsp::take_disconnect_request() {
                logln!(
                    "[smartview] video window closed; disconnecting cast session and waiting for next connection"
                );
                session_stop.store(true, Ordering::SeqCst);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = handle.join();
        Ok(())
    })();
    if let Err(e) = device.Close() {
        logln!("[win] could not close Wi-Fi Direct device: {e}");
    }
    result
}
