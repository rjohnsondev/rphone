//! Plain-text logs written to `$XDG_STATE_HOME/rphone` (default
//! `~/.local/state/rphone`): `rphone-sip.log` (every SIP message) and
//! `rphone-events.log` (UI events).

use std::fs::{File, OpenOptions};
use std::io::{LineWriter, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::sip::SipMessage;

pub const SIP_LOG: &str = "rphone-sip.log";
pub const EVENTS_LOG: &str = "rphone-events.log";

/// `$XDG_STATE_HOME/rphone`, falling back to `~/.local/state/rphone`.
pub fn log_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            PathBuf::from(home).join(".local").join("state")
        }
    };
    Ok(base.join("rphone"))
}

pub struct LogFiles {
    sip: Option<LineWriter<File>>,
    events: Option<LineWriter<File>>,
}

impl LogFiles {
    pub fn disabled() -> Self {
        Self { sip: None, events: None }
    }

    /// Open both logs in append mode in [`log_dir`], creating it if needed.
    /// Returns the logs plus any open errors.
    pub fn open() -> (Self, Vec<String>) {
        let mut errors = Vec::new();
        let dir = match log_dir().and_then(|d| {
            std::fs::create_dir_all(&d).with_context(|| format!("cannot create {}", d.display()))?;
            Ok(d)
        }) {
            Ok(d) => d,
            Err(e) => return (Self::disabled(), vec![format!("logs disabled: {e:#}")]),
        };
        let mut open = |name: &str| -> Option<LineWriter<File>> {
            let path = dir.join(name);
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => Some(LineWriter::new(f)),
                Err(e) => {
                    errors.push(format!("cannot open {}: {e}", path.display()));
                    None
                }
            }
        };
        let mut logs = Self { sip: open(SIP_LOG), events: open(EVENTS_LOG) };
        let banner = format!(
            "\n######## rphone {} session started {} ########\n",
            env!("CARGO_PKG_VERSION"),
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %z")
        );
        for w in [logs.sip.as_mut(), logs.events.as_mut()].into_iter().flatten() {
            let _ = w.write_all(banner.as_bytes());
        }
        (logs, errors)
    }

    pub fn event(&mut self, error: bool, text: &str) {
        if let Some(w) = self.events.as_mut() {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
            let level = if error { "ERROR" } else { "INFO " };
            let _ = writeln!(w, "{now} {level} {text}");
        }
    }

    pub fn sip(&mut self, msg: &SipMessage) {
        let Some(w) = self.sip.as_mut() else { return };
        let time = chrono::DateTime::from_timestamp_millis(msg.timestamp_millis as i64)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S%.3f").to_string())
            .unwrap_or_default();
        let (dir, from, to) = if msg.outbound {
            ("TX", &msg.local, &msg.remote)
        } else {
            ("RX", &msg.remote, &msg.local)
        };
        // SIP uses CRLF; normalise so the file reads cleanly.
        let body = msg.text.replace("\r\n", "\n");
        let _ = writeln!(w, "===== {time} {dir} {} {from} -> {to} =====\n{}\n", msg.transport, body.trim_end());
    }
}

impl Drop for LogFiles {
    fn drop(&mut self) {
        for w in [self.sip.as_mut(), self.events.as_mut()].into_iter().flatten() {
            let _ = w.flush();
        }
    }
}
