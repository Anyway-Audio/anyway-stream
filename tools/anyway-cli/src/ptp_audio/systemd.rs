// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the service tells systemd (sd_notify(3)): that it runs, what it
//! does, and that it is alive.

use std::ffi::OsStr;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};

/// systemd's socket, when it started this program.
#[derive(Debug)]
pub(super) struct Systemd(Option<(UnixDatagram, SocketAddr)>);

impl Systemd {
    /// By `$NOTIFY_SOCKET`.
    pub(super) fn from_env() -> Systemd {
        Systemd::at(std::env::var_os("NOTIFY_SOCKET").as_deref())
    }

    pub(super) fn at(name: Option<&OsStr>) -> Systemd {
        Systemd(name.and_then(|name| {
            let address = match name.as_bytes().strip_prefix(b"@") {
                Some(name) => SocketAddr::from_abstract_name(name),
                None => SocketAddr::from_pathname(name),
            };
            let socket = UnixDatagram::unbound().ok()?;
            socket.set_nonblocking(true).ok()?;
            Some((socket, address.ok()?))
        }))
    }

    fn tell(&self, what: &str) {
        if let Some((socket, address)) = &self.0 {
            // Not taken: systemd looks after us, not we after it.
            let _ = socket.send_to_addr(what.as_bytes(), address);
        }
    }

    /// It runs and answers.
    pub(super) fn ready(&self) {
        self.tell("READY=1");
    }

    /// It is alive (the unit's `WatchdogSec=`).
    pub(super) fn alive(&self) {
        self.tell("WATCHDOG=1");
    }

    /// What it does, in a line for `systemctl status`.
    pub(super) fn does(&self, line: &str) {
        let line = line.lines().next().unwrap_or("");
        self.tell(&format!("STATUS={line}"));
    }

    /// It ends.
    pub(super) fn ends(&self) {
        self.tell("STOPPING=1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_is_told_by_a_path_or_an_abstract_name() {
        let name = format!("anyway-test-systemd-{}", std::process::id());
        let path = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_file(&path);
        let by_name = SocketAddr::from_abstract_name(&name).unwrap();
        for (theirs, given) in [
            (
                UnixDatagram::bind_addr(&by_name).unwrap(),
                format!("@{name}"),
            ),
            (
                UnixDatagram::bind(&path).unwrap(),
                path.to_str().unwrap().to_string(),
            ),
        ] {
            let systemd = Systemd::at(Some(OsStr::new(&given)));
            systemd.ready();
            systemd.does("one\ntwo");
            let mut buf = [0; 64];
            for expected in ["READY=1", "STATUS=one"] {
                let n = theirs.recv(&mut buf).unwrap();
                assert_eq!(&buf[..n], expected.as_bytes());
            }
        }
        std::fs::remove_file(path).unwrap();
        Systemd::at(None).alive();
    }
}
