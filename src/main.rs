//! smartview-sink — a minimal Samsung Smart View / Miracast sink.
//!
//! Milestone 1: advertise as a Wi-Fi Display primary sink through the running
//! wpa_supplicant, accept an incoming Wi-Fi Direct GO negotiation from the
//! phone, form the P2P group, and bring up IP + DHCP on the group interface.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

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

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod net;
mod rtsp;
#[cfg(target_os = "linux")]
mod wpa;
#[cfg(target_os = "windows")]
mod windows;

fn main() {
    #[cfg(target_os = "linux")]
    {
        linux::main();
    }
    #[cfg(target_os = "windows")]
    {
        windows::main();
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        elogln!("smartview-sink: unsupported platform (Linux and Windows only)");
        std::process::exit(1);
    }
}
