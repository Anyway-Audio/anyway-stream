// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The set of streams currently announced over SAP.

use std::net::IpAddr;

use anyway_stream_proto::sap::SapPacket;
use anyway_stream_proto::sdp::{LeftOut, Sdp, StreamInfo};

/// Announcements repeat about every 30 seconds (Anyway Stream's sends and
/// the AES67 devices seen); a session not heard for this long, or for ten of
/// its own intervals if those are longer ([`Session::expiry_ns`]), is taken
/// to have gone.
pub const EXPIRY_NS: i64 = 300_000_000_000;

/// The longest a session is held unheard: RFC 2974 section 3.2's hour. A
/// sender that announces as RFC 2974 section 3.1 says (every 300 s or more,
/// varied by a third either way) is held for ten of its intervals up to this,
/// so it is not dropped between two announcements.
pub const MAX_EXPIRY_NS: i64 = 3_600_000_000_000;

/// How many sessions that went unheard are remembered, so that the interval
/// of one heard again is known ([`Directory::expire`]).
const GONE_REMEMBERED: usize = 256;

/// One SAP-announced session held in a [`Directory`].
///
/// Its `Debug` output shows the description with the keys of any
/// `a=crypto` line (RFC 4568 `inline:` key and salt) left out.
#[derive(Clone)]
#[non_exhaustive]
pub struct Session {
    /// The address of the host that announced it (the SAP origin).
    pub origin: IpAddr,
    /// The announcement's 16-bit message id hash (RFC 2974), which with `origin`
    /// identifies it.
    pub id_hash: u16,
    /// The description, as announced.
    pub sdp: String,
    /// The streams it offers.
    pub streams: Vec<StreamInfo>,
    /// Its streams over a limit ([`Sdp::left_out`]): not offered, but said.
    /// A session whose every stream is over one is held all the same, so
    /// that it is said once, not at each repeat.
    pub left_out: Vec<LeftOut>,
    /// When it was last heard, in nanoseconds of the local clock
    /// ([`crate::net::local_now_ns`]).
    pub last_seen_ns: i64,
    /// The longest time heard between two of its announcements (0 until a
    /// repeat is heard), carried to a new version of it.
    pub interval_ns: i64,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("origin", &self.origin)
            .field("id_hash", &self.id_hash)
            .field("sdp", &sdp_without_inline_keys(&self.sdp))
            .field("streams", &self.streams)
            .field("left_out", &self.left_out)
            .field("last_seen_ns", &self.last_seen_ns)
            .field("interval_ns", &self.interval_ns)
            .finish()
    }
}

/// `sdp` with each `inline:` key and salt of its `a=crypto` lines (RFC
/// 4568 6.1, up to its `|` lifetime, `;` or the next blank) replaced by
/// `<redacted>`: for `Debug` output, which must not give keys away.
pub(crate) fn sdp_without_inline_keys(sdp: &str) -> String {
    const INLINE: &[u8] = b"inline:";
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        let crypto = line
            .get(..9)
            .is_some_and(|start| start.eq_ignore_ascii_case("a=crypto:"));
        if !crypto {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest
            .as_bytes()
            .windows(INLINE.len())
            .position(|w| w.eq_ignore_ascii_case(INLINE))
        {
            out.push_str(&rest[..at + INLINE.len()]);
            rest = &rest[at + INLINE.len()..];
            let end = rest
                .find(|c: char| c == '|' || c == ';' || c.is_whitespace())
                .unwrap_or(rest.len());
            out.push_str("<redacted>");
            rest = &rest[end..];
        }
        out.push_str(rest);
    }
    out
}

impl Session {
    /// How long it is held unheard: [`EXPIRY_NS`], or ten of its
    /// [`Session::interval_ns`] when that is longer, at most
    /// [`MAX_EXPIRY_NS`] (RFC 2974 section 3.2: ten times the announcement
    /// interval or an hour, whichever is greater, here bounded by the hour so
    /// that a stream that went without a deletion is not offered for longer).
    pub fn expiry_ns(&self) -> i64 {
        self.interval_ns
            .saturating_mul(10)
            .clamp(EXPIRY_NS, MAX_EXPIRY_NS)
    }

    /// What the session counts against [`MAX_DIRECTORY_BYTES`]: its
    /// description and its streams' names.
    pub fn held_bytes(&self) -> usize {
        self.sdp.len()
            + self.streams.iter().map(|s| s.name.len()).sum::<usize>()
            + self.left_out.iter().map(|s| s.name.len()).sum::<usize>()
    }

    /// The session's name: that of its first stream, or of its first stream left
    /// out, or empty.
    pub fn name(&self) -> &str {
        self.streams
            .first()
            .map(|s| s.name.as_str())
            .or_else(|| self.left_out.first().map(|s| s.name.as_str()))
            .unwrap_or("")
    }

    /// The session id of its description's origin.
    pub fn session_id(&self) -> u64 {
        self.streams
            .first()
            .map(|s| s.session_id)
            .or_else(|| self.left_out.first().map(|s| s.session_id))
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone)]
/// A change [`Directory::handle_packet`] made to the directory.
#[non_exhaustive]
pub enum Event {
    /// A session not seen before, or a new version of one.
    Added(Session),
    /// A session its sender announced as deleted, or replaced by a new version
    /// too big to hold (see [`MAX_DIRECTORY_BYTES`]). A session that merely stops
    /// announcing is not reported here: [`Directory::expire`] returns it.
    Removed(Session),
}

/// The most sessions a directory holds. A new session beyond it is dropped
/// (sessions already held still refresh), so a flood of announcements
/// from ever-changing origins cannot grow it without end.
pub const MAX_SESSIONS: usize = 1024;

/// The most bytes of descriptions a directory holds: each session's
/// description plus its streams' copies of the session name
/// ([`Session::held_bytes`]). A new session that would take it past this
/// is dropped and counted, as one beyond [`MAX_SESSIONS`] is; a new
/// version of a session held that would is dropped and counted too, and
/// the old version is removed ([`Event::Removed`]): its sender has
/// replaced it, and holding nothing is safer than offering it stale. Descriptions
/// devices send are under 2 KiB, so 1024 of them fit in a quarter of it;
/// it is there for descriptions as long as a datagram (64 KiB, with
/// [`anyway_stream_proto::sdp::MAX_MEDIA`] streams each copying a name of up to
/// [`anyway_stream_proto::sdp::MAX_NAME_LEN`] bytes), which would otherwise let
/// 1024 sessions hold 80 MiB.
pub const MAX_DIRECTORY_BYTES: usize = 4 << 20;

#[derive(Default)]
/// The sessions currently announced over SAP, with limits on how much it
/// holds ([`MAX_SESSIONS`], [`MAX_DIRECTORY_BYTES`]). Time is passed in
/// (`now_ns`, nanoseconds of the local clock), so it needs no clock of its own.
pub struct Directory {
    sessions: Vec<Session>,
    /// Sessions that went unheard: origin, hash, when last heard and their
    /// interval, for at most [`MAX_EXPIRY_NS`] and [`GONE_REMEMBERED`] of
    /// them. One heard again is added again at once, and the time it was
    /// unheard is taken as its interval, so a sender slower than
    /// [`EXPIRY_NS`] is dropped once, not at every announcement.
    gone: Vec<(IpAddr, u16, i64, i64)>,
    /// New sessions dropped because the directory was full.
    dropped: u64,
    /// The sum of the sessions' [`Session::held_bytes`].
    held_bytes: usize,
    /// Streams left out for being over a limit, in the sessions (and
    /// versions) taken.
    left_out: u64,
}

impl Directory {
    /// An empty directory.
    pub fn new() -> Self {
        Self::default()
    }

    /// The sessions held, oldest version first.
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// The bytes held, counted against [`MAX_DIRECTORY_BYTES`].
    pub fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    /// How many new sessions have been dropped because [`MAX_SESSIONS`]
    /// were held, or [`MAX_DIRECTORY_BYTES`] would have been passed.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// How many streams, in the sessions and versions taken, were left out
    /// for being over a limit ([`Session::left_out`]).
    pub fn left_out(&self) -> u64 {
        self.left_out
    }

    /// Feeds one SAP packet. Repeats of a known announcement return `None`.
    pub fn handle_packet(&mut self, buf: &[u8], now_ns: i64) -> Option<Event> {
        let packet = SapPacket::parse(buf).ok()?;
        if packet
            .payload_type
            .is_some_and(|mime| !mime.eq_ignore_ascii_case("application/sdp"))
        {
            return None;
        }
        let known = self
            .sessions
            .iter()
            .position(|s| s.origin == packet.origin && s.id_hash == packet.id_hash);

        if packet.deletion {
            return known.map(|index| {
                let session = self.sessions.remove(index);
                self.held_bytes -= session.held_bytes();
                Event::Removed(session)
            });
        }
        if let Some(index) = known {
            let session = &mut self.sessions[index];
            session.interval_ns = session
                .interval_ns
                .max(now_ns.saturating_sub(session.last_seen_ns));
            session.last_seen_ns = now_ns;
            return None;
        }

        let sdp = Sdp::parse(packet.payload).ok()?;
        let streams = sdp.streams();
        let left_out = sdp.left_out();
        if streams.is_empty() && left_out.is_empty() {
            return None;
        }
        // Heard again after it went unheard: the time between is its interval.
        let came_back = self
            .gone
            .iter()
            .position(|g| g.0 == packet.origin && g.1 == packet.id_hash)
            .map(|index| {
                let (_, _, last_seen_ns, interval_ns) = self.gone.swap_remove(index);
                interval_ns.max(now_ns.saturating_sub(last_seen_ns))
            });
        let mut session = Session {
            origin: packet.origin,
            id_hash: packet.id_hash,
            sdp: packet.payload.to_string(),
            streams,
            left_out,
            last_seen_ns: now_ns,
            interval_ns: came_back.unwrap_or(0),
        };
        // A changed description arrives under a new hash; it replaces the
        // old version of the same session rather than sitting beside it,
        // and keeps its interval (the sender's own).
        let session_id = session.session_id();
        let replaced = self
            .sessions
            .iter()
            .position(|s| s.origin == packet.origin && s.session_id() == session_id);
        if let Some(index) = replaced {
            session.interval_ns = session.interval_ns.max(self.sessions[index].interval_ns);
        }
        let freed = replaced.map_or(0, |index| self.sessions[index].held_bytes());
        let full = replaced.is_none() && self.sessions.len() >= MAX_SESSIONS;
        if full || self.held_bytes - freed + session.held_bytes() > MAX_DIRECTORY_BYTES {
            self.dropped += 1;
            // A new version too big to hold: the old one goes too, as its
            // sender has replaced it. Nothing is safer than a stale
            // description.
            return replaced.map(|index| {
                let old = self.sessions.remove(index);
                self.held_bytes -= freed;
                Event::Removed(old)
            });
        }
        if let Some(index) = replaced {
            self.sessions.remove(index);
        }
        self.held_bytes = self.held_bytes - freed + session.held_bytes();
        self.left_out += session.left_out.len() as u64;
        self.sessions.push(session.clone());
        Some(Event::Added(session))
    }

    /// Drops sessions that have stopped announcing (unheard for longer than
    /// [`Session::expiry_ns`]), returning them.
    pub fn expire(&mut self, now_ns: i64) -> Vec<Session> {
        self.gone
            .retain(|g| now_ns.saturating_sub(g.2) <= MAX_EXPIRY_NS);
        if !self
            .sessions
            .iter()
            .any(|s| now_ns.saturating_sub(s.last_seen_ns) > s.expiry_ns())
        {
            return Vec::new();
        }
        let (alive, gone): (Vec<Session>, Vec<Session>) = self
            .sessions
            .drain(..)
            .partition(|s| now_ns.saturating_sub(s.last_seen_ns) <= s.expiry_ns());
        self.sessions = alive;
        self.held_bytes = self.sessions.iter().map(Session::held_bytes).sum();
        for s in &gone {
            if self.gone.len() >= GONE_REMEMBERED {
                // The one heard longest ago makes room.
                if let Some(oldest) = (0..self.gone.len()).min_by_key(|&i| self.gone[i].2) {
                    self.gone.swap_remove(oldest);
                }
            }
            self.gone
                .push((s.origin, s.id_hash, s.last_seen_ns, s.interval_ns));
        }
        gone
    }

    /// The one stream named like `text`, ignoring case: exactly, else
    /// containing it; `None` if none, or more than one session's stream
    /// is (as `Browser::choose` judges, which says which).
    pub fn find(&self, text: &str) -> Option<&StreamInfo> {
        let text = text.to_lowercase();
        let mut named: Vec<&StreamInfo> = self
            .sessions
            .iter()
            .filter_map(|s| s.streams.iter().find(|s| named_like(&s.name, &text)))
            .collect();
        if named.iter().any(|s| named_exactly(&s.name, &text)) {
            named.retain(|s| named_exactly(&s.name, &text));
        }
        match named.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }
}

/// Whether `name` is `wanted` (already lower case), ignoring case: as it
/// came, or as it is shown ([`anyway_stream_proto::text::shown`]).
pub(crate) fn named_exactly(name: &str, wanted: &str) -> bool {
    name.to_lowercase() == wanted
        || anyway_stream_proto::text::shown(name)
            .to_string()
            .to_lowercase()
            == wanted
}

/// Whether `name` contains `wanted` (already lower case), ignoring case:
/// as it came, or as it is shown ([`anyway_stream_proto::text::shown`]), so that
/// a name holding escapes or bidirectional overrides is found by its plain
/// part, by the raw text, or by the escaped form printed for it.
pub(crate) fn named_like(name: &str, wanted: &str) -> bool {
    name.to_lowercase().contains(wanted)
        || (name
            .chars()
            .any(|c| c == '\\' || anyway_stream_proto::text::is_hidden(c))
            && anyway_stream_proto::text::shown(name)
                .to_string()
                .to_lowercase()
                .contains(wanted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::sap;
    use std::net::Ipv4Addr;

    #[test]
    fn debug_output_leaves_out_inline_keys() {
        let key = "d0RmdmcmVCspeEc3QGZiNWpVLFJhQX1cfHAwJSoj";
        let sdp = format!(
            "v=0\r\no=- 9 1 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\n\
             m=audio 5004 RTP/SAVP 97\r\n\
             a=Crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}|2^20;inline:{key}\r\n\
             a=fmtp:97 inline:kept\r\n"
        );
        let redacted = sdp_without_inline_keys(&sdp);
        assert!(!redacted.contains(key), "{redacted}");
        assert!(
            redacted.contains(
                "a=Crypto:1 AES_CM_128_HMAC_SHA1_80 inline:<redacted>|2^20;inline:<redacted>\r\n"
            ),
            "{redacted}"
        );
        assert!(redacted.contains("a=fmtp:97 inline:kept\r\n"), "{redacted}");
        assert_eq!(
            sdp_without_inline_keys("a=crypto:1 x inline:"),
            "a=crypto:1 x inline:<redacted>"
        );
        let session = Session {
            origin: IpAddr::from([192, 0, 2, 1]),
            id_hash: 1,
            sdp,
            streams: Vec::new(),
            left_out: Vec::new(),
            last_seen_ns: 0,
            interval_ns: 0,
        };
        for shown in [format!("{session:?}"), format!("{session:#?}")] {
            assert!(!shown.contains(key), "{shown}");
            assert!(shown.contains("inline:<redacted>"), "{shown}");
        }
    }

    const ORIGIN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 5);

    fn sdp(name: &str, version: u32) -> String {
        format!(
            "v=0\r\no=- 77 {version} IN IP4 192.0.2.5\r\ns={name}\r\nc=IN IP4 239.69.0.5/32\r\n\
             t=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
        )
    }

    fn announce(text: &str) -> Vec<u8> {
        sap::write(false, sap::id_hash(text), ORIGIN, text)
    }

    const S: i64 = 1_000_000_000;

    #[test]
    fn a_session_announced_every_30_s_is_held_300_s_unheard() {
        let mut directory = Directory::new();
        let text = sdp("Stage", 1);
        assert!(directory.handle_packet(&announce(&text), 0).is_some());
        for at in [1, 3, 7, 15, 31, 61, 91] {
            assert!(directory.handle_packet(&announce(&text), at * S).is_none());
        }
        assert_eq!(directory.sessions()[0].interval_ns, 30 * S);
        assert_eq!(directory.sessions()[0].expiry_ns(), EXPIRY_NS);
        assert!(directory.expire(91 * S + EXPIRY_NS).is_empty());
        assert_eq!(directory.expire(91 * S + EXPIRY_NS + 1).len(), 1);
    }

    /// RFC 2974 section 3.1: an announcer with few sessions waits at least
    /// 300 s, varied by up to a third. Section 3.2: a session is deleted
    /// after ten intervals or an hour unheard. Such a sender is dropped at
    /// most once, before its interval is known, and then held.
    #[test]
    fn a_session_announced_as_rfc_2974_says_is_not_dropped_between_announcements() {
        let mut directory = Directory::new();
        let text = sdp("Slow", 1);
        assert!(directory.handle_packet(&announce(&text), 0).is_some());
        // 400 s on (300 s and a third): dropped once, its interval not known yet.
        assert_eq!(directory.expire(EXPIRY_NS + 1).len(), 1);
        match directory.handle_packet(&announce(&text), 400 * S) {
            Some(Event::Added(session)) => assert_eq!(session.interval_ns, 400 * S),
            other => panic!("not added again: {other:?}"),
        }
        // Held from then on, through repeats 200 to 400 s apart.
        let mut at = 400 * S;
        for gap in [200, 400, 333, 400, 250] {
            assert!(directory.expire(at + gap * S - 1).is_empty(), "at {at}");
            at += gap * S;
            assert!(directory.handle_packet(&announce(&text), at).is_none());
        }
        assert_eq!(directory.sessions()[0].expiry_ns(), MAX_EXPIRY_NS);
        // Gone for good: dropped after the hour.
        assert!(directory.expire(at + MAX_EXPIRY_NS).is_empty());
        assert_eq!(directory.expire(at + MAX_EXPIRY_NS + 1).len(), 1);
    }

    #[test]
    fn a_new_version_keeps_the_interval_heard() {
        let mut directory = Directory::new();
        let first = sdp("Stage", 1);
        directory.handle_packet(&announce(&first), 0);
        directory.handle_packet(&announce(&first), 600 * S);
        match directory.handle_packet(&announce(&sdp("Stage", 2)), 601 * S) {
            Some(Event::Added(session)) => assert_eq!(session.interval_ns, 600 * S),
            other => panic!("not added: {other:?}"),
        }
        assert!(directory.expire(601 * S + EXPIRY_NS + 1).is_empty());
    }

    #[test]
    fn sessions_remembered_unheard_are_bounded() {
        let mut directory = Directory::new();
        for n in 0..(GONE_REMEMBERED + 10) {
            let text = sdp(&format!("S{n}"), 1).replace("o=- 77 ", &format!("o=- {} ", 1000 + n));
            directory.handle_packet(&announce(&text), 0);
        }
        directory.expire(EXPIRY_NS + 1);
        assert!(directory.sessions().is_empty());
        assert_eq!(directory.gone.len(), GONE_REMEMBERED);
        directory.expire(MAX_EXPIRY_NS + 1);
        assert!(directory.gone.is_empty());
    }

    #[test]
    fn tracks_announcements_updates_and_deletions() {
        let mut directory = Directory::new();
        let first = sdp("Stage Left", 1);

        assert!(matches!(
            directory.handle_packet(&announce(&first), 0),
            Some(Event::Added(_))
        ));
        assert!(
            directory.handle_packet(&announce(&first), 1).is_none(),
            "a repeat"
        );
        assert_eq!(directory.sessions().len(), 1);
        assert_eq!(directory.find("stage").unwrap().name, "Stage Left");
        assert!(directory.find("monitor").is_none());

        // A new version of the same session replaces the old one.
        let second = sdp("Stage Right", 2);
        assert!(matches!(
            directory.handle_packet(&announce(&second), 2),
            Some(Event::Added(_))
        ));
        assert_eq!(directory.sessions().len(), 1);
        assert_eq!(directory.sessions()[0].name(), "Stage Right");

        let deletion = sap::write(
            true,
            sap::id_hash(&second),
            ORIGIN,
            "o=- 77 2 IN IP4 192.0.2.5\r\n",
        );
        assert!(matches!(
            directory.handle_packet(&deletion, 3),
            Some(Event::Removed(_))
        ));
        assert!(directory.sessions().is_empty());
        assert!(directory.handle_packet(&deletion, 4).is_none());
    }

    #[test]
    fn the_directory_holds_at_most_max_sessions_and_known_ones_still_refresh() {
        let mut directory = Directory::new();
        let from = |n: u32| Ipv4Addr::from(0x0A00_0000 | n);
        let packet = |n: u32| {
            let text = format!(
                "v=0\r\no=- {n} 1 IN IP4 {}\r\ns=S{n}\r\nc=IN IP4 239.69.0.5/32\r\n\
                 t=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n",
                from(n)
            );
            sap::write(false, sap::id_hash(&text), from(n), &text)
        };
        for n in 0..MAX_SESSIONS as u32 {
            assert!(directory.handle_packet(&packet(n), 0).is_some());
        }
        // One more is dropped: no event, nothing held.
        assert!(directory.handle_packet(&packet(5_000), 0).is_none());
        assert_eq!(directory.sessions().len(), MAX_SESSIONS);
        assert_eq!(directory.dropped(), 1);
        // A session already held still refreshes, so it does not expire.
        assert!(directory.handle_packet(&packet(7), EXPIRY_NS).is_none());
        let gone = directory.expire(EXPIRY_NS + 1);
        assert_eq!(gone.len(), MAX_SESSIONS - 1);
        assert_eq!(directory.sessions()[0].name(), "S7");
        // With room again, a new one is taken.
        assert!(directory
            .handle_packet(&packet(5_000), EXPIRY_NS + 1)
            .is_some());
    }

    #[test]
    fn the_directory_holds_at_most_max_directory_bytes() {
        use anyway_stream_proto::sdp::{MAX_MEDIA, MAX_NAME_LEN};
        let mut directory = Directory::new();
        // As long as a datagram, with the most streams, each copying the
        // longest name.
        let packet = |n: u32| {
            let mut text = format!(
                "v=0\r\no=- {n} 1 IN IP4 192.0.2.5\r\ns={}\r\nc=IN IP4 239.69.0.5/32\r\n",
                "n".repeat(MAX_NAME_LEN)
            );
            for _ in 0..MAX_MEDIA {
                text += "m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n";
            }
            text += "a=x-padding:";
            text += &"p".repeat(60_000 - text.len());
            text += "\r\n";
            sap::write(false, sap::id_hash(&text), ORIGIN, &text)
        };
        let mut taken = 0;
        for n in 0..200 {
            if directory.handle_packet(&packet(n), 0).is_some() {
                taken += 1;
            }
            assert!(directory.held_bytes() <= MAX_DIRECTORY_BYTES);
        }
        let each = directory.sessions()[0].held_bytes();
        assert!(each > 60_000 + MAX_MEDIA * MAX_NAME_LEN - 100, "{each}");
        assert_eq!(taken, MAX_DIRECTORY_BYTES / each);
        assert_eq!(directory.dropped(), 200 - taken as u64);
        // A session already held may be replaced by its next version.
        let first = directory.sessions()[0].streams[0].session_id as u32;
        let next = {
            let text = sdp("Small", 2).replace("o=- 77 2", &format!("o=- {first} 2"));
            sap::write(false, sap::id_hash(&text), ORIGIN, &text)
        };
        assert!(matches!(
            directory.handle_packet(&next, 1),
            Some(Event::Added(_))
        ));
        assert_eq!(directory.sessions().len(), taken);
        // Small ones fit in what that freed; the count is kept exact.
        let held: usize = directory.sessions().iter().map(Session::held_bytes).sum();
        assert_eq!(directory.held_bytes(), held);
        assert!(directory
            .handle_packet(&announce(&sdp("Tiny", 1)), 1)
            .is_some());
        // The big ones, last heard at 0, expire; the two heard at 1 stay.
        directory.expire(EXPIRY_NS + 1);
        let names: Vec<&str> = directory.sessions().iter().map(Session::name).collect();
        assert_eq!(names, ["Small", "Tiny"]);
        let held: usize = directory.sessions().iter().map(Session::held_bytes).sum();
        assert_eq!(directory.held_bytes(), held);
        assert!(held < 1000);
    }

    #[test]
    fn a_version_too_big_to_hold_removes_the_old_one() {
        // Dropping the old version and holding nothing is safer than
        // offering a description its sender has replaced.
        let mut directory = Directory::new();
        assert!(directory
            .handle_packet(&announce(&sdp("Stage", 1)), 0)
            .is_some());
        let big = {
            let mut text = sdp("Stage", 2);
            text += "a=x-padding:";
            text += &"p".repeat(60_000);
            text += "\r\n";
            text
        };
        // Fill the directory with others until the big version cannot fit.
        let mut n = 1000;
        while directory.held_bytes() + 60_000 <= MAX_DIRECTORY_BYTES {
            let mut text = sdp("Filler", 1).replace("o=- 77", &format!("o=- {n}"));
            text += "a=x-padding:";
            text += &"p".repeat(50_000);
            text += "\r\n";
            assert!(directory.handle_packet(&announce(&text), 0).is_some());
            n += 1;
        }
        let dropped = directory.dropped();
        match directory.handle_packet(&announce(&big), 1) {
            Some(Event::Removed(old)) => assert_eq!(old.sdp, sdp("Stage", 1)),
            other => panic!("{other:?}"),
        }
        assert_eq!(directory.dropped(), dropped + 1);
        assert!(directory.find("stage").is_none());
        let held: usize = directory.sessions().iter().map(Session::held_bytes).sum();
        assert_eq!(directory.held_bytes(), held);
    }

    #[test]
    fn streams_over_a_limit_are_held_as_left_out_and_counted() {
        let mut directory = Directory::new();
        let only_big = sdp("Big", 1).replace("L24/48000/2", "L24/48000/1024");
        let added = directory.handle_packet(&announce(&only_big), 0);
        let Some(Event::Added(session)) = added else {
            panic!("{added:?}")
        };
        assert!(session.streams.is_empty());
        assert_eq!(session.left_out.len(), 1);
        assert_eq!(session.name(), "Big");
        assert_eq!(directory.left_out(), 1);
        // A repeat says nothing and counts nothing again.
        assert!(directory.handle_packet(&announce(&only_big), 1).is_none());
        assert_eq!(directory.left_out(), 1);
        assert!(directory.find("big").is_none());
        // Its next version, with one stream taken, replaces it.
        let mixed = sdp("Big", 2) + "m=audio 5006 RTP/AVP 97\r\na=rtpmap:97 L24/768000/2\r\n";
        let added = directory.handle_packet(&announce(&mixed), 2);
        let Some(Event::Added(session)) = added else {
            panic!("{added:?}")
        };
        assert_eq!((session.streams.len(), session.left_out.len()), (1, 1));
        assert_eq!(directory.sessions().len(), 1);
        assert_eq!(directory.left_out(), 2);
    }

    #[test]
    fn silent_sessions_expire() {
        let mut directory = Directory::new();
        directory.handle_packet(&announce(&sdp("A", 1)), 0);
        assert!(directory.expire(EXPIRY_NS).is_empty());
        assert_eq!(directory.expire(EXPIRY_NS + 1).len(), 1);
        assert!(directory.sessions().is_empty());
    }

    #[test]
    fn ignores_what_it_cannot_use() {
        let mut directory = Directory::new();
        assert!(directory.handle_packet(b"junk", 0).is_none());
        let video = "v=0\r\no=- 1 1 IN IP4 192.0.2.5\r\ns=V\r\nc=IN IP4 239.1.1.1/32\r\n\
                     m=video 6000 RTP/AVP 100\r\na=rtpmap:100 raw/90000\r\n";
        assert!(directory.handle_packet(&announce(video), 0).is_none());
    }
}
