// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Says why a stream is silent when another host sends to its group:
//! packets from an address that the description's source filter does not
//! name are not played, and mostly not even given to the session (the
//! system leaves them out), so nothing would tell of them.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_stream::net;

/// Where a stream, or one leg of it, is received, and from whom.
#[derive(Clone, Debug)]
pub struct Path {
    pub interface: Ipv4Addr,
    pub group: Ipv4Addr,
    pub port: u16,
    pub sources: Vec<Ipv4Addr>,
}

/// Seconds without a packet before it is looked who else sends, and between
/// two looks that found nobody.
const FIRST_LOOK_S: u32 = 2;
const LOOK_AGAIN_S: u32 = 10;
/// How long a look listens to each path.
const LISTEN: Duration = Duration::from_millis(500);

/// Looks who sends to a silent stream's groups, on a thread of its own, and
/// only while nothing comes from the addresses it names: a look joins the
/// group for any source for a moment.
#[derive(Default)]
pub struct Strangers {
    paths: Vec<Path>,
    quiet_s: u32,
    looking: Option<JoinHandle<Option<String>>>,
    told: bool,
}

impl Strangers {
    /// For the paths with a source filter; the others take any sender.
    /// Multicast only: a second socket on a unicast port could be given the
    /// stream's packets in place of the first. Not on Windows, where a
    /// socket hears every group joined on its port, not its own alone.
    pub fn new(paths: impl IntoIterator<Item = Path>) -> Strangers {
        let filtered = |path: &Path| !path.sources.is_empty() && path.group.is_multicast();
        Strangers {
            paths: match cfg!(windows) {
                true => Vec::new(),
                false => paths.into_iter().filter(filtered).collect(),
            },
            ..Strangers::default()
        }
    }

    /// The description names other sources now (a stream on one path).
    pub fn followed(&mut self, sources: &[Ipv4Addr]) {
        if let [path] = &mut self.paths[..] {
            path.sources = sources.to_vec();
        }
    }

    /// Takes the number of the stream's packets in the last second, and
    /// gives, once for each silence, who sends in its place.
    pub fn second(&mut self, packets: u64) -> Option<String> {
        let found = self
            .looking
            .take_if(|look| look.is_finished())
            .and_then(|look| look.join().ok().flatten());
        if packets > 0 {
            (self.quiet_s, self.told) = (0, false);
            return None;
        }
        if found.is_some() && !self.told {
            self.told = true;
            return found;
        }
        self.quiet_s = self.quiet_s.saturating_add(1);
        let due = self
            .quiet_s
            .checked_sub(FIRST_LOOK_S)
            .is_some_and(|since| since.is_multiple_of(LOOK_AGAIN_S));
        if due && !self.told && self.looking.is_none() && !self.paths.is_empty() {
            let paths = self.paths.clone();
            self.looking = std::thread::Builder::new()
                .name("who-sends".to_string())
                .spawn(move || paths.iter().find_map(look))
                .ok();
        }
        None
    }

    /// Whether the silence now was said to be another sender's doing.
    pub fn told(&self) -> bool {
        self.told
    }
}

/// Listens to `path` for any sender: the words for one that is not named.
/// None if one that is named is heard: the stream is coming.
fn look(path: &Path) -> Option<String> {
    let socket = net::open_receiver(path.group, path.port, path.interface, true).ok()?;
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .ok()?;
    let until = Instant::now() + LISTEN;
    let mut packet = [0; 64];
    let mut other = None;
    while Instant::now() < until {
        // Longer packets are cut, which Linux and macOS give as they are.
        let Ok((length, SocketAddr::V4(from))) = socket.recv_from(&mut packet) else {
            continue;
        };
        let rtp = length >= 12 && packet[0] >> 6 == 2;
        match path.sources.contains(from.ip()) {
            true if rtp => return None,
            false if rtp => other = other.or(Some(*from.ip())),
            _ => {}
        }
    }
    other.map(|from| words(path, from.into()))
}

fn words(path: &Path, from: IpAddr) -> String {
    let named: Vec<String> = path.sources.iter().map(Ipv4Addr::to_string).collect();
    format!(
        "Packets come to {}:{} from {from}, but the stream's description names {} as its \
         sender: they are not played.",
        path.group,
        path.port,
        named.join(" or ")
    )
}
