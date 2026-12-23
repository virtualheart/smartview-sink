//! Tiny wpa_supplicant control-interface client.
//!
//! wpa_supplicant exposes a `SOCK_DGRAM` UNIX socket for each interface, for
//! example `/run/wpa_supplicant/p2p-dev-wlan0`.  Clients bind their own local
//! datagram socket and send plain-text commands.  Replies and (after `ATTACH`)
//! events arrive on the same socket.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

const RECV_BUF_LEN: usize = 65536;

pub struct WpaCtrl {
    sock: UnixDatagram,
    server: PathBuf,
    local: PathBuf,
    recv_buf: RefCell<Box<[u8]>>,
    last_timeout: Cell<Option<Duration>>,
}

impl WpaCtrl {
    pub fn open(iface: &str) -> io::Result<Self> {
        let server = PathBuf::from(format!("/run/wpa_supplicant/{iface}"));
        if !server.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "wpa_supplicant control socket {} not found (is Wi-Fi enabled and is '{}' the P2P device interface?)",
                    server.display(),
                    iface
                ),
            ));
        }

        let base = std::env::var_os("TMPDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let local = base.join(format!("smartview-{}-{}.ctrl", std::process::id(), id));
        let _ = fs::remove_file(&local);

        let sock = UnixDatagram::bind(&local)?;
        let initial_timeout = Duration::from_secs(3);
        sock.set_read_timeout(Some(initial_timeout))?;

        Ok(Self {
            sock,
            server,
            local,
            recv_buf: RefCell::new(vec![0u8; RECV_BUF_LEN].into_boxed_slice()),
            last_timeout: Cell::new(Some(initial_timeout)),
        })
    }

    /// Send one command and return the raw reply (usually `OK\n` or `FAIL\n`).
    pub fn command(&self, cmd: &str) -> io::Result<String> {
        self.sock.send_to(cmd.as_bytes(), &self.server)?;
        let mut buf = self.recv_buf.borrow_mut();
        let n = self.sock.recv(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
    }

    /// Register this socket as an event monitor.  After this, only use the
    /// socket for `recv_event`; use a second `WpaCtrl` for commands.
    pub fn attach(&self) -> io::Result<()> {
        let reply = self.command("ATTACH")?;
        if reply.trim() == "OK" {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "wpa_supplicant refused ATTACH: {}",
                reply.trim()
            )))
        }
    }

    pub fn detach(&self) {
        let _ = self.command("DETACH");
    }

    /// Wait up to `timeout` for one event datagram.
    ///
    /// Returns `Ok(None)` on timeout.  A datagram can contain more than one
    /// line; callers should split on newlines.
    pub fn recv_event(&self, timeout: Duration) -> io::Result<Option<String>> {
        if self.last_timeout.get() != Some(timeout) {
            self.sock.set_read_timeout(Some(timeout))?;
            self.last_timeout.set(Some(timeout));
        }
        let mut buf = self.recv_buf.borrow_mut();
        match self.sock.recv(&mut buf) {
            Ok(n) => Ok(Some(String::from_utf8_lossy(&buf[..n]).into_owned())),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

impl Drop for WpaCtrl {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.local);
    }
}

/// Split a raw event line into `(event_name, arguments)`.
///
/// Example: `<3>P2P-GO-NEG-REQUEST 26:cd:8d:9f:08:c1 go_intent=7` becomes
/// `("P2P-GO-NEG-REQUEST", "26:cd:8d:9f:08:c1 go_intent=7")`.
pub fn parse_event(raw: &str) -> Option<(&str, &str)> {
    let line = raw.trim();
    if line.is_empty() {
        return None;
    }
    let line = if let Some(rest) = line.strip_prefix('<') {
        match rest.find('>') {
            Some(pos) => &rest[pos + 1..],
            None => line,
        }
    } else {
        line
    };
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    Some(match line.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim()),
        None => (line, ""),
    })
}

/// Read `key=value` from an event arguments string.  Values may be quoted.
pub fn arg_value<'a>(args: &'a str, key: &str) -> Option<&'a str> {
    for token in args.split_whitespace() {
        if let Some(value) = token.strip_prefix(key).and_then(|t| t.strip_prefix('=')) {
            return Some(value.trim_matches(|c| c == '"' || c == '\''));
        }
    }
    None
}

/// Split `key="value with spaces"` style arguments, respecting quotes.
pub fn split_args(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in args.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_priority_and_args() {
        let (name, args) = parse_event("<3>P2P-GO-NEG-REQUEST 26:cd:8d:9f:08:c1 go_intent=7").unwrap();
        assert_eq!(name, "P2P-GO-NEG-REQUEST");
        assert_eq!(args, "26:cd:8d:9f:08:c1 go_intent=7");
        assert_eq!(arg_value(args, "go_intent"), Some("7"));
    }

    #[test]
    fn splits_quoted_ssid() {
        let args = r#"p2p-wlan0-0 GO ssid="DIRECT-Ab C" freq=2437 go_dev_addr=aa:bb:cc:dd:ee:ff"#;
        let parts = split_args(args);
        assert_eq!(parts[0], "p2p-wlan0-0");
        assert_eq!(parts[1], "GO");
        assert_eq!(parts[2], "ssid=DIRECT-Ab C");
        assert_eq!(parts[3], "freq=2437");
    }
}
