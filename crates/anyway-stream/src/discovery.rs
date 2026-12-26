// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The set of streams currently announced over SAP.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::net::IpAddr;

use anyway_stream_proto::sap::SapPacket;
use anyway_stream_proto::sdp::{LeftOut, Sdp, StreamInfo};

/// Announcements repeat about every 30 seconds (Anyway Stream's sends and
/// the AES67 devices seen); a session not heard for this long, or for ten of
/// its own intervals if those are longer ([`Session::expiry_ns`]), is taken
/// to have gone.
pub const EXPIRY_NS: i64 = 300_000_000_000;

/// The longest a session is held unheard: an hour. A sender that announces
/// as RFC 2974 section 3.1 says (every 300 s or more, varied by a third either
/// way) is held for ten of its intervals up to this, so it is not dropped
/// between two announcements.
///
/// A ceiling, and so a deliberate departure from RFC 2974 section 3.2, which
/// makes the hour a floor (a session is deleted after ten intervals or an
/// hour, whichever is greater): with an hour's floor, an AES67 stream whose
/// sender went without a deletion (unplugged, say) would stay on offer for an
/// hour, where at a 30 s interval it goes in 300 s.
pub const MAX_EXPIRY_NS: i64 = 3_600_000_000_000;

/// How many sessions that went unheard are remembered, so that the interval
/// of one heard again is known ([`Directory::expire`]).
const GONE_REMEMBERED: usize = 256;

/// How many of a session's latest gaps between announcements its interval is
/// judged from ([`Session::interval_ns`]).
const GAPS: usize = 8;

/// Gaps shorter than this (the shortest of a send's burst, 1 s) are not
/// counted: they are one announcement heard twice, as a stream sent on two
/// legs (SMPTE ST 2022-7) announces on both, and would pull the interval to
/// nothing.
const MIN_GAP_NS: i64 = 1_000_000_000;

/// A session's latest gaps between announcements, at most [`GAPS`], and the
/// interval judged from them: the lower median, so that a few long gaps (lost
/// announcements, an outage) do not lengthen it, and it comes back down as
/// soon as the sender is heard at its own pace again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Gaps {
    latest: [i64; GAPS],
    len: usize,
    next: usize,
}

impl Gaps {
    fn push(&mut self, gap_ns: i64) {
        if gap_ns < MIN_GAP_NS {
            return;
        }
        self.latest[self.next] = gap_ns;
        self.next = (self.next + 1) % GAPS;
        self.len = (self.len + 1).min(GAPS);
    }

    /// The lower median of the gaps held; 0 with none.
    fn interval_ns(&self) -> i64 {
        if self.len == 0 {
            return 0;
        }
        let mut sorted = self.latest;
        let held = &mut sorted[..self.len];
        held.sort_unstable();
        held[(self.len - 1) / 2]
    }
}

/// One SAP-announced session held in a [`Directory`].
///
/// Its `Debug` output shows the description with the keys of any
/// `a=crypto` line (RFC 4568 `inline:` key and salt) left out.
#[derive(Clone)]
#[non_exhaustive]
pub struct Session {
    /// The host it is announced for, as the packet claims (the SAP origin).
    /// Anybody can write any address there: see [`Session::sender`].
    pub origin: IpAddr,
    /// The address its packets came from, if the directory was told
    /// ([`Directory::handle_packet_from`]). Not `origin` when a host
    /// announces for another, or in another's name:
    /// [`crate::browse::SessionKey::SapBy`] says what to do with it.
    pub sender: Option<IpAddr>,
    /// The announcement's 16-bit message id hash (RFC 2974). It should tell
    /// the announcements of an origin apart, but two may have the same one:
    /// what identifies the session is `origin` with [`Session::session_id`].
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
    /// The time between its announcements, as judged from the latest
    /// (at most 8) gaps heard: their lower median, so that lost
    /// announcements or an outage do not lengthen it for long. 0 until a
    /// repeat is heard. Carried to a new version of it, and kept for an hour
    /// after it went unheard ([`MAX_EXPIRY_NS`]).
    pub interval_ns: i64,
    gaps: Gaps,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("origin", &self.origin)
            .field("sender", &self.sender)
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
    /// The address its packets came from, when that is not the origin they
    /// claim; `None` when it is, or when the directory was not told.
    pub fn announced_by_another(&self) -> Option<IpAddr> {
        self.sender
            .filter(|_| self.heard_from() != self.origin.to_canonical())
    }

    /// The address its packets came from; the origin they claim when the
    /// directory was not told.
    fn heard_from(&self) -> IpAddr {
        self.sender.unwrap_or(self.origin).to_canonical()
    }

    /// How long it is held unheard: [`EXPIRY_NS`], or ten of its
    /// [`Session::interval_ns`] when that is longer, at most
    /// [`MAX_EXPIRY_NS`]. RFC 2974 section 3.2 says ten intervals or an hour,
    /// whichever is greater; the hour is a ceiling here instead, so that a
    /// stream that went without a deletion is not offered for an hour (see
    /// [`MAX_EXPIRY_NS`]).
    pub fn expiry_ns(&self) -> i64 {
        self.interval_ns
            .saturating_mul(10)
            .clamp(EXPIRY_NS, MAX_EXPIRY_NS)
    }

    /// Heard at `now_ns`: the gap since it was last heard is one more.
    fn heard(&mut self, now_ns: i64) {
        self.gaps.push(now_ns.saturating_sub(self.last_seen_ns));
        self.interval_ns = self.gaps.interval_ns();
        self.last_seen_ns = now_ns;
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
    /// A host that did not announce the session asked for its deletion
    /// ([`Directory::handle_packet_from`] only). It is still held, and goes
    /// when its own sender deletes it or stops announcing it, or by
    /// [`Directory::forget`].
    DeletionByAnother {
        /// The session named, as held.
        session: Session,
        /// The address the deletion came from.
        sender: IpAddr,
    },
}

/// The most sessions a directory holds. A new session beyond it is dropped
/// (sessions already held still refresh), so a flood of announcements
/// from ever-changing origins cannot grow it without end. A quarter more is
/// kept for senders with few sessions while another sender has over a
/// sixteenth of the list, so that one host with a thousand of them keeps no
/// new device out: a sender may have as many in all as places are left
/// there, so none takes them all. Nothing that is held gives way.
pub const MAX_SESSIONS: usize = 1024;

/// The most sessions a directory can hold in all, with the quarter kept for
/// senders with few ([`MAX_SESSIONS`]): what a program's own list of what is
/// announced has room for, or it leaves out streams that are never told
/// again.
pub const MOST_SESSIONS: usize = MAX_SESSIONS + MAX_SESSIONS / 4;

/// The most bytes of descriptions a directory holds: each session's
/// description plus its streams' copies of the session name
/// ([`Session::held_bytes`]). A new session that would take it past this
/// is dropped and counted, as one beyond [`MAX_SESSIONS`] is (with the same
/// quarter more for senders with little); a new
/// version of a session held that would is taken all the same while it is
/// small (2 KiB, or a session's share of the bytes where that is less), and
/// otherwise dropped and counted too, and
/// the old version is removed ([`Event::Removed`]): its sender has
/// replaced it, and holding nothing is safer than offering it stale. Descriptions
/// devices send are under 2 KiB, so 1024 of them fit in a quarter of it;
/// it is there for descriptions as long as a datagram (64 KiB, with
/// [`anyway_stream_proto::sdp::MAX_MEDIA`] streams each copying a name of up to
/// [`anyway_stream_proto::sdp::MAX_NAME_LEN`] bytes), which would otherwise let
/// 1024 sessions hold 80 MiB.
pub const MAX_DIRECTORY_BYTES: usize = 4 << 20;

/// How much a [`Directory`] holds. By default [`MAX_SESSIONS`] and
/// [`MAX_DIRECTORY_BYTES`]; less for a program with little memory. One set
/// higher counts as the default. A quarter more of each is held for senders
/// with few sessions while another has many, and small new versions of what is
/// held are always taken: [`DirectoryLimits::most_sessions`] and
/// [`DirectoryLimits::most_bytes`] are the most there can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirectoryLimits {
    /// Sessions, over all origins.
    pub max_sessions: usize,
    /// The bytes of their descriptions, as read and as announced.
    pub max_bytes: usize,
}

impl DirectoryLimits {
    /// The most sessions held under these limits.
    pub fn most_sessions(&self) -> usize {
        self.max_sessions.saturating_add(self.max_sessions / 4)
    }

    /// The most bytes held under these limits.
    pub fn most_bytes(&self) -> usize {
        self.max_bytes
            .saturating_add(self.max_bytes / 4)
            .saturating_add(self.most_sessions().saturating_mul(self.small()))
    }

    /// The bytes up to which a new version of a session held is always
    /// taken: real descriptions are shorter than 2 KiB.
    fn small(&self) -> usize {
        (self.max_bytes / self.max_sessions.max(1)).min(2048)
    }
}

impl Default for DirectoryLimits {
    fn default() -> Self {
        DirectoryLimits {
            max_sessions: MAX_SESSIONS,
            max_bytes: MAX_DIRECTORY_BYTES,
        }
    }
}

#[derive(Default)]
/// The sessions currently announced over SAP, with limits on how much it
/// holds ([`DirectoryLimits`]). Time is passed in
/// (`now_ns`, nanoseconds of the local clock), so it needs no clock of its own.
pub struct Directory {
    limits: DirectoryLimits,
    sessions: Vec<Session>,
    /// Sessions that went unheard: origin, sender, session id, when last
    /// heard and their gaps, for at most [`MAX_EXPIRY_NS`] and [`GONE_REMEMBERED`] of
    /// them. Kept by session id, so a session heard again under a new
    /// version is found too. Heard again, it is added again at once, with the
    /// time it was unheard as one more gap: for a sender slower than
    /// [`EXPIRY_NS`] (heard once, then not for 400 s, say) that is its
    /// interval, so it is dropped once, not at every announcement; for one
    /// whose gaps are known, an outage is one long gap among them, which the
    /// lower median leaves out.
    gone: Vec<(IpAddr, IpAddr, u64, i64, Gaps)>,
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

    /// Holds at most `limits` from now on, and what
    /// [`DirectoryLimits::most_sessions`] and
    /// [`DirectoryLimits::most_bytes`] say beyond that. What is held already stays until
    /// it stops being announced; new sessions are dropped, and counted,
    /// while there is more. A new version of a session held replaces it
    /// even then if it takes no more bytes than the old one; a longer one
    /// is dropped, and the old one with it, as when the directory is full.
    pub fn set_limits(&mut self, limits: DirectoryLimits) {
        self.limits = DirectoryLimits {
            max_sessions: limits.max_sessions.min(MAX_SESSIONS),
            max_bytes: limits.max_bytes.min(MAX_DIRECTORY_BYTES),
        };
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

    /// Feeds one SAP packet whose sender is not known: the origin it claims
    /// is taken for it, so any host can replace or delete the session of
    /// any other. With a socket, use [`Directory::handle_packet_from`].
    /// Repeats of a known announcement return `None`.
    pub fn handle_packet(&mut self, buf: &[u8], now_ns: i64) -> Option<Event> {
        self.handle(buf, None, now_ns)
    }

    /// Feeds one SAP packet that came from `sender`, the address
    /// `recv_from` gave. Repeats of a known announcement return `None`.
    ///
    /// Each sender's sessions are its own: one that announces a session of
    /// an origin and session id already held from another address is held
    /// beside it ([`Session::sender`] tells them apart), and its deletion
    /// of one it did not announce removes nothing and is
    /// [`Event::DeletionByAnother`] (of several senders' sessions, it names
    /// the one the origin itself announced, if held).
    pub fn handle_packet_from(&mut self, buf: &[u8], sender: IpAddr, now_ns: i64) -> Option<Event> {
        self.handle(buf, Some(sender), now_ns)
    }

    /// Lets go of a session held, for a program that has decided it is gone
    /// or is not to be believed. Announced again, it is added again. `None`
    /// if it is not held.
    pub fn forget(
        &mut self,
        origin: IpAddr,
        session_id: u64,
        sender: Option<IpAddr>,
    ) -> Option<Session> {
        let sender = sender.unwrap_or(origin).to_canonical();
        let index = self.sessions.iter().position(|s| {
            s.origin == origin && s.session_id() == session_id && s.heard_from() == sender
        })?;
        let session = self.sessions.remove(index);
        self.held_bytes -= session.held_bytes();
        Some(session)
    }

    fn handle(&mut self, buf: &[u8], sender: Option<IpAddr>, now_ns: i64) -> Option<Event> {
        let packet = SapPacket::parse(buf).ok()?;
        if packet
            .payload_type
            .is_some_and(|mime| !mime.eq_ignore_ascii_case("application/sdp"))
        {
            return None;
        }
        let heard_from = sender.unwrap_or(packet.origin).to_canonical();

        if packet.deletion {
            // The hash is to name one version of one session of this origin
            // (RFC 2974 section 6), but two of its sessions may have one:
            // 16 bits of a hash, or a device that writes 0. Which of them it
            // is, the packet's `o=` line says; without one, it has to be the
            // only one. One of an older version than is held (it is sent
            // when a session changes, under the same hash by such a device)
            // is not of the session as it is now.
            let named = origin_line(packet.payload);
            let same = |s: &&Session| {
                s.origin == packet.origin
                    && s.id_hash == packet.id_hash
                    && named.is_none_or(|(id, version)| {
                        s.session_id() == id
                            && origin_line(&s.sdp).is_none_or(|(_, held)| version >= held)
                    })
            };
            let mut known = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| same(s) && s.heard_from() == heard_from)
                .map(|(index, _)| index);
            if let Some(index) = known.next() {
                if known.next().is_some() {
                    return None;
                }
                let session = self.sessions.remove(index);
                self.held_bytes -= session.held_bytes();
                return Some(Event::Removed(session));
            }
            let named = self
                .sessions
                .iter()
                .filter(same)
                .min_by_key(|s| s.announced_by_another().is_some())?;
            return Some(Event::DeletionByAnother {
                session: named.clone(),
                sender: heard_from,
            });
        }
        // The same description again, whatever its hash; or the same version
        // of the same session under the same hash, whatever the text (a
        // device may change it each time and not say so). The hash alone
        // does not say so: see above. An older version under the hash of
        // the one held is not taken, nor for a repeat: it is another stream
        // of a device that gives all of them one id, which would take turns
        // with this one for ever, or a session begun again, which is found
        // once this one has gone unheard.
        let said = origin_line(packet.payload);
        for session in &mut self.sessions {
            if session.origin != packet.origin || session.heard_from() != heard_from {
                continue;
            }
            let same_text = session.sdp == packet.payload;
            // The held o= line is read only for one that has the same hash
            // and is not the same text: with many sessions from one host
            // it would otherwise be read for each of them.
            let version = if same_text || session.id_hash != packet.id_hash {
                None
            } else {
                match (said, origin_line(&session.sdp)) {
                    (Some((id, new)), Some((held_id, held))) if id == held_id => {
                        Some(new.cmp(&held))
                    }
                    _ => None,
                }
            };
            match version {
                _ if same_text => {}
                Some(Ordering::Equal) => {}
                Some(Ordering::Less) => return None,
                _ => continue,
            }
            session.id_hash = packet.id_hash;
            session.heard(now_ns);
            return None;
        }

        let sdp = Sdp::parse(packet.payload).ok()?;
        let streams = sdp.streams();
        let left_out = sdp.left_out();
        if streams.is_empty() && left_out.is_empty() {
            return None;
        }
        let mut session = Session {
            origin: packet.origin,
            sender,
            id_hash: packet.id_hash,
            sdp: packet.payload.to_string(),
            streams,
            left_out,
            last_seen_ns: now_ns,
            interval_ns: 0,
            gaps: Gaps::default(),
        };
        // A changed description, normally under a new hash, replaces the
        // old version of the same session rather than sitting beside it,
        // and keeps its gaps (the sender's own), with the one since the old
        // version was last heard.
        let session_id = session.session_id();
        let replaced = self.sessions.iter().position(|s| {
            s.origin == packet.origin
                && s.session_id() == session_id
                && s.heard_from() == heard_from
        });
        let before = match replaced {
            Some(index) => Some((self.sessions[index].last_seen_ns, self.sessions[index].gaps)),
            // Heard again after it went unheard, under any version.
            None => self
                .gone
                .iter()
                .position(|g| (g.0, g.1, g.2) == (packet.origin, heard_from, session_id))
                .map(|index| {
                    let (_, _, _, last_seen_ns, gaps) = self.gone.swap_remove(index);
                    (last_seen_ns, gaps)
                }),
        };
        if let Some((last_seen_ns, gaps)) = before {
            session.gaps = gaps;
            session.last_seen_ns = last_seen_ns;
            session.heard(now_ns);
        }
        let freed = replaced.map_or(0, |index| self.sessions[index].held_bytes());
        let full = replaced.is_none() && self.sessions.len() >= self.limits.max_sessions;
        // A version no longer than the one it replaces takes no room, also
        // where the limit was set below what is held.
        let longer = session.held_bytes() > freed;
        let past = self.held_bytes - freed + session.held_bytes() > self.limits.max_bytes;
        let small = replaced.is_some() && session.held_bytes() <= self.limits.small();
        if (full || (longer && past && !small))
            && !self.has_spare(heard_from, session.held_bytes(), replaced)
        {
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

    /// Whether one of `bytes` bytes from `sender` is taken although the
    /// directory is full, in place of the one at `replaced` if that is
    /// given: see [`MAX_SESSIONS`].
    fn has_spare(&self, sender: IpAddr, bytes: usize, replaced: Option<usize>) -> bool {
        let limits = self.limits;
        let kept = |index: &usize| Some(*index) != replaced;
        let mut own = (0, 0);
        let mut held = 0;
        for session in (0..self.sessions.len())
            .filter(kept)
            .map(|i| &self.sessions[i])
        {
            held += session.held_bytes();
            if session.heard_from() == sender {
                own = (own.0 + 1, own.1 + session.held_bytes());
            }
        }
        let places = limits.most_sessions();
        let left = places.saturating_sub(self.sessions.len() - usize::from(replaced.is_some()));
        let room = limits
            .max_bytes
            .saturating_add(limits.max_bytes / 4)
            .saturating_sub(held);
        if own.0 >= left || own.1 + bytes > room {
            return false;
        }
        // Another sender has much: over a sixteenth, and more than one.
        let mut others: HashMap<IpAddr, (usize, usize)> = HashMap::new();
        for session in &self.sessions {
            if session.heard_from() != sender {
                let has = others.entry(session.heard_from()).or_default();
                *has = (has.0 + 1, has.1 + session.held_bytes());
            }
        }
        others.values().any(|has| {
            has.0 > 1 && (has.0 > limits.max_sessions / 16 || has.1 > limits.max_bytes / 16)
        })
    }

    /// Drops sessions that have stopped announcing (unheard for longer than
    /// [`Session::expiry_ns`]), returning them.
    pub fn expire(&mut self, now_ns: i64) -> Vec<Session> {
        self.gone
            .retain(|g| now_ns.saturating_sub(g.3) <= MAX_EXPIRY_NS);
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
                if let Some(oldest) = (0..self.gone.len()).min_by_key(|&i| self.gone[i].3) {
                    self.gone.swap_remove(oldest);
                }
            }
            self.gone.push((
                s.origin,
                s.heard_from(),
                s.session_id(),
                s.last_seen_ns,
                s.gaps,
            ));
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

/// The session id and version of the first `o=` line of a description, or of
/// a deletion, which may carry that line alone (RFC 2974 section 6).
fn origin_line(text: &str) -> Option<(u64, u64)> {
    let origin = text.lines().find_map(|line| line.strip_prefix("o="))?;
    let mut words = origin.split_whitespace().skip(1);
    Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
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

    /// A device that writes 0 for the hash may not say much else that is
    /// right: a description whose text changes each time, or the same session
    /// id for all its streams. Neither is found again and again.
    #[test]
    fn an_old_device_is_not_found_at_every_announcement() {
        let host = Ipv4Addr::new(192, 0, 2, 7);
        let sdp = |version: u64, name: &str, more: &str| {
            format!(
                "v=0\r\no=- 0 {version} IN IP4 192.0.2.7\r\ns={name}\r\n\
                 c=IN IP4 239.69.0.1/32\r\nt=0 0\r\n{more}m=audio 5004 RTP/AVP 97\r\n\
                 a=rtpmap:97 L24/48000/2\r\n"
            )
        };
        let hear = |directory: &mut Directory, at_s: i64, text: &str| {
            let packet = sap::write(false, 0, host, text);
            let now = at_s * 1_000_000_000;
            assert!(directory.expire(now).is_empty(), "at {at_s} s");
            directory.handle_packet_from(&packet, host.into(), now)
        };

        // The text changes, the session and its version do not.
        let mut directory = Directory::new();
        let found = (0..100)
            .filter(|n| {
                let text = sdp(1, "Mic", &format!("a=x-uptime:{n}\r\n"));
                hear(&mut directory, n * 30, &text).is_some()
            })
            .count();
        assert_eq!(found, 1);

        // Two streams of one session id, of one version and of two.
        for (one, two) in [(1, 1), (1, 2), (2, 1)] {
            let mut directory = Directory::new();
            let found = (0..100)
                .map(|n| {
                    let first = hear(&mut directory, n * 30, &sdp(one, "Mic", ""));
                    let second = hear(&mut directory, n * 30 + 1, &sdp(two, "Line", ""));
                    u32::from(first.is_some()) + u32::from(second.is_some())
                })
                .sum::<u32>();
            assert!(found <= 2, "versions {one} and {two}: {found}");
        }

        // One that starts again from a lower version is found once the old
        // one has gone unheard.
        let mut directory = Directory::new();
        assert!(hear(&mut directory, 0, &sdp(9, "Mic", "")).is_some());
        assert!(hear(&mut directory, 30, &sdp(1, "Mic", "")).is_none());
        let later = 400 * 1_000_000_000;
        assert_eq!(directory.expire(later).len(), 1);
        assert!(hear(&mut directory, 400, &sdp(1, "Mic", "")).is_some());
    }

    /// Two streams of one host whose announcements have one hash (a 16-bit
    /// hash of the text meets another now and then; an old device writes 0
    /// in all) are two sessions, each with its own changes and withdrawal.
    #[test]
    fn sessions_with_one_hash_are_told_apart_by_their_origin_line() {
        for hash in [0, 7] {
            let host = Ipv4Addr::new(192, 0, 2, 7);
            let sdp = |id: u64, version: u64, group: u8| {
                format!(
                    "v=0\r\no=- {id} {version} IN IP4 192.0.2.7\r\ns=Mic {id}\r\n\
                     c=IN IP4 239.69.0.{group}/32\r\nt=0 0\r\nm=audio 5004 RTP/AVP 97\r\n\
                     a=rtpmap:97 L24/48000/2\r\n"
                )
            };
            let mut directory = Directory::new();
            let mut at = 0;
            let mut hear = |directory: &mut Directory, deletion: bool, text: &str| {
                at += 2_000_000_000;
                let packet = sap::write(deletion, hash, host, text);
                directory.handle_packet_from(&packet, host.into(), at)
            };
            let names = |directory: &Directory| {
                let held = directory.sessions().iter();
                let mut held: Vec<_> = held.map(|s| s.name().to_string()).collect();
                held.sort();
                held
            };
            assert!(matches!(
                hear(&mut directory, false, &sdp(1, 1, 1)),
                Some(Event::Added(_))
            ));
            assert!(matches!(
                hear(&mut directory, false, &sdp(2, 1, 2)),
                Some(Event::Added(_))
            ));
            assert_eq!(names(&directory), ["Mic 1", "Mic 2"]);
            // Repeats change nothing.
            assert!(hear(&mut directory, false, &sdp(1, 1, 1)).is_none());
            assert!(hear(&mut directory, false, &sdp(2, 1, 2)).is_none());

            // The first moves to another group.
            match hear(&mut directory, false, &sdp(1, 2, 9)) {
                Some(Event::Added(session)) => {
                    assert_eq!(session.streams[0].destination, Ipv4Addr::new(239, 69, 0, 9));
                }
                other => panic!("the change is not seen: {other:?}"),
            }
            assert_eq!(names(&directory), ["Mic 1", "Mic 2"]);

            // A deletion that says no session, of two: neither goes.
            assert!(hear(&mut directory, true, "").is_none());
            // One of a session not held: nothing goes.
            assert!(hear(&mut directory, true, &sdp(3, 1, 3)).is_none());
            // The first's old version is withdrawn: it stays as it is now.
            assert!(hear(&mut directory, true, &sdp(1, 1, 1)).is_none());
            // The second is withdrawn, by its origin line alone.
            match hear(&mut directory, true, "o=- 2 1 IN IP4 192.0.2.7\r\n") {
                Some(Event::Removed(session)) => assert_eq!(session.name(), "Mic 2"),
                other => panic!("the wrong session goes: {other:?}"),
            }
            assert_eq!(names(&directory), ["Mic 1"]);
            // One left: a deletion that says no more than the hash is its.
            assert!(matches!(
                hear(&mut directory, true, ""),
                Some(Event::Removed(_))
            ));
            assert_eq!(directory.held_bytes(), 0);
        }
    }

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
            sender: None,
            id_hash: 1,
            sdp,
            streams: Vec::new(),
            left_out: Vec::new(),
            last_seen_ns: 0,
            interval_ns: 0,
            gaps: Gaps::default(),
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

    /// Announces `text` at each of `at` (seconds).
    fn heard_at(directory: &mut Directory, text: &str, at: impl IntoIterator<Item = i64>) {
        for t in at {
            directory.handle_packet(&announce(text), t * S);
        }
    }

    #[test]
    fn a_session_announced_every_30_s_is_held_300_s_unheard() {
        let mut directory = Directory::new();
        let text = sdp("Stage", 1);
        // The burst (1, 2, 4, 8, 16 s), then every 30 s.
        heard_at(&mut directory, &text, [0, 1, 3, 7, 15, 31]);
        heard_at(&mut directory, &text, (1..=8).map(|n| 31 + 30 * n));
        let last = 31 + 30 * 8;
        assert_eq!(directory.sessions()[0].interval_ns, 30 * S);
        assert_eq!(directory.sessions()[0].expiry_ns(), EXPIRY_NS);
        assert!(directory.expire(last * S + EXPIRY_NS).is_empty());
        assert_eq!(directory.expire(last * S + EXPIRY_NS + 1).len(), 1);
    }

    /// RFC 2974 section 3.1: an announcer with few sessions waits at least
    /// 300 s, varied by up to a third. Such a sender is dropped at most once,
    /// before its interval is known, and then held for ten intervals.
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
        for gap in [200, 400, 333, 400, 250, 300, 400, 200] {
            assert!(directory.expire(at + gap * S - 1).is_empty(), "at {at}");
            at += gap * S;
            assert!(directory.handle_packet(&announce(&text), at).is_none());
        }
        let session = &directory.sessions()[0];
        assert!(session.interval_ns >= 250 * S, "{session:?}");
        assert_eq!(
            session.expiry_ns(),
            (10 * session.interval_ns).min(MAX_EXPIRY_NS)
        );
        // Gone for good: dropped once its hold is over.
        let hold = session.expiry_ns();
        assert!(directory.expire(at + hold).is_empty());
        assert_eq!(directory.expire(at + hold + 1).len(), 1);
    }

    /// A 30 s sender away for 10 minutes (a cable out, say) is dropped after
    /// 300 s and found again when it is back, and held for 300 s again, not
    /// for the hour that ten outages would make.
    #[test]
    fn an_outage_is_not_taken_for_the_interval() {
        let mut directory = Directory::new();
        let text = sdp("Stage", 1);
        heard_at(&mut directory, &text, (0..10).map(|n| 30 * n));
        assert_eq!(directory.expire(270 * S + EXPIRY_NS + 1).len(), 1);
        let back = 270 + 600;
        match directory.handle_packet(&announce(&text), back * S) {
            Some(Event::Added(session)) => {
                assert_eq!(session.interval_ns, 30 * S);
                assert_eq!(session.expiry_ns(), EXPIRY_NS);
            }
            other => panic!("not added again: {other:?}"),
        }
        // Lost announcements while held: a few long gaps do not lengthen it.
        heard_at(
            &mut directory,
            &text,
            [back + 30, back + 150, back + 180, back + 300],
        );
        assert_eq!(directory.sessions()[0].interval_ns, 30 * S);
    }

    /// A slow sender's interval comes back down when it speeds up: judged
    /// from its latest gaps, not the longest ever heard.
    #[test]
    fn the_interval_follows_the_latest_gaps() {
        let mut directory = Directory::new();
        let text = sdp("Stage", 1);
        heard_at(&mut directory, &text, (0..6).map(|n| 250 * n));
        assert_eq!(directory.sessions()[0].interval_ns, 250 * S);
        heard_at(&mut directory, &text, (1..=8).map(|n| 1250 + 30 * n));
        assert_eq!(directory.sessions()[0].interval_ns, 30 * S);
        assert_eq!(directory.sessions()[0].expiry_ns(), EXPIRY_NS);
    }

    /// A stream sent on two legs (SMPTE ST 2022-7) announces on both: each
    /// announcement is heard twice, a millisecond apart. Those repeats are no
    /// gaps: a 400 s sender keeps a 400 s interval, not 1 ms.
    #[test]
    fn an_announcement_heard_twice_at_once_is_no_gap() {
        let mut directory = Directory::new();
        let text = sdp("Two legs", 1);
        let ms = 1_000_000;
        for n in 0..6 {
            directory.handle_packet(&announce(&text), n * 400 * S);
            directory.handle_packet(&announce(&text), n * 400 * S + ms);
        }
        let session = &directory.sessions()[0];
        assert!(
            (400 * S - ms..=400 * S).contains(&session.interval_ns),
            "{session:?}"
        );
        assert_eq!(session.expiry_ns(), MAX_EXPIRY_NS);
    }

    #[test]
    fn a_new_version_keeps_the_gaps_and_the_one_since_the_old() {
        let mut directory = Directory::new();
        let first = sdp("Stage", 1);
        heard_at(&mut directory, &first, (0..5).map(|n| 300 * n));
        match directory.handle_packet(&announce(&sdp("Stage", 2)), 1_500 * S) {
            Some(Event::Added(session)) => {
                assert_eq!(session.interval_ns, 300 * S);
                assert_eq!(session.gaps.len, 5);
                assert_eq!(session.last_seen_ns, 1_500 * S);
            }
            other => panic!("not added: {other:?}"),
        }
        assert!(directory.expire(1_500 * S + 3_000 * S).is_empty());
    }

    /// A session that went unheard and comes back under a new version (its
    /// sender restarted and redescribed it) is known by its session id: its
    /// gaps are kept.
    #[test]
    fn a_session_back_under_a_new_version_keeps_its_gaps() {
        let mut directory = Directory::new();
        heard_at(&mut directory, &sdp("Stage", 1), (0..10).map(|n| 30 * n));
        assert_eq!(directory.expire(270 * S + EXPIRY_NS + 1).len(), 1);
        match directory.handle_packet(&announce(&sdp("Stage", 2)), 1_000 * S) {
            Some(Event::Added(session)) => assert_eq!(session.interval_ns, 30 * S),
            other => panic!("not added again: {other:?}"),
        }
        assert!(directory.gone.is_empty());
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

    /// A program may set `usize::MAX` for "no limit": the sums saturate.
    #[test]
    fn the_most_a_directory_holds_saturates_for_limits_without_end() {
        for (max_sessions, max_bytes) in [
            (usize::MAX, usize::MAX),
            (usize::MAX, 0),
            (0, usize::MAX),
            (usize::MAX - 1, usize::MAX - 1),
        ] {
            let limits = DirectoryLimits {
                max_sessions,
                max_bytes,
            };
            assert!(limits.most_sessions() >= max_sessions);
            assert!(limits.most_bytes() >= max_bytes);
        }
        let limits = DirectoryLimits {
            max_sessions: usize::MAX,
            max_bytes: usize::MAX,
        };
        assert_eq!(
            (limits.most_sessions(), limits.most_bytes()),
            (usize::MAX, usize::MAX)
        );
        // As before where nothing overflows.
        let limits = DirectoryLimits::default();
        assert_eq!(limits.most_sessions(), MOST_SESSIONS);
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

    /// `n`'s session, padded by `padding` bytes.
    fn numbered(n: u32, version: u32, padding: usize) -> Vec<u8> {
        let text = format!(
            "v=0\r\no=- {n} {version} IN IP4 192.0.2.5\r\ns=S{n}\r\nc=IN IP4 239.69.0.5/32\r\n\
             t=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=x:{}\r\n",
            "p".repeat(padding)
        );
        sap::write(false, sap::id_hash(&text), ORIGIN, &text)
    }

    fn held_by(directory: &Directory, sender: IpAddr) -> usize {
        let sessions = directory.sessions().iter();
        sessions.filter(|s| s.heard_from() == sender).count()
    }

    /// One host that fills the directory, by number or by bytes, keeps out no device that comes
    /// after it, and nothing that is held goes for that.
    #[test]
    fn one_sender_of_many_sessions_keeps_no_device_out() {
        let flood = IpAddr::from([198, 51, 100, 9]);
        let device = |n: u32| IpAddr::from([192, 0, 2, n as u8]);
        for padding in [0, 50_000] {
            let mut directory = Directory::new();
            for n in 0..2_000 {
                directory.handle_packet_from(&numbered(n, 1, padding), flood, 0);
            }
            let before = held_by(&directory, flood);
            assert!(before > 50, "{before}");
            for n in 0..40 {
                // A new version that needs more room, too.
                for version in 1..=2 {
                    let packet = numbered(5_000 + n, version, 2_000 * version as usize);
                    let event = directory.handle_packet_from(&packet, device(n), 1);
                    assert!(matches!(event, Some(Event::Added(_))), "{n}: {event:?}");
                }
                // The flood goes on, and gets no more.
                directory.handle_packet_from(&numbered(9_000 + n, 1, padding), flood, 1);
            }
            assert!((0..40).all(|n| held_by(&directory, device(n)) == 1));
            assert_eq!(held_by(&directory, flood), before);
            assert!(directory.expire(2).is_empty());
            let held: usize = directory.sessions().iter().map(Session::held_bytes).sum();
            assert_eq!(directory.held_bytes(), held);
            assert!(held <= MAX_DIRECTORY_BYTES / 4 * 5);
        }
    }

    /// What is listed stays, whoever announces how much; the places kept for senders with few
    /// are not taken by one of them, and end.
    #[test]
    fn a_gateway_that_is_listed_stays_whole_under_any_flood() {
        let gateway = IpAddr::from([192, 0, 2, 5]);
        let address = |n: u32| IpAddr::from([198, 51, (n >> 8) as u8, n as u8]);
        for (streams, addresses, each, padding) in [
            (64, 1, 1_000, 0),
            (64, 32, 32, 0),
            (64, 1_023, 1, 0),
            (600, 2, 1_000, 0),
            (900, 80, 1, 60_000),
        ] {
            let what = format!("{streams} streams, {addresses} x {each} of {padding}");
            let mut directory = Directory::new();
            for n in 0..streams {
                directory.handle_packet_from(&numbered(n, 1, 200), gateway, 0);
            }
            for n in 0..addresses * each {
                let packet = numbered(100_000 + n, 1, padding);
                directory.handle_packet_from(&packet, address(n % addresses), 1);
            }
            assert_eq!(held_by(&directory, gateway), streams as usize, "{what}");
            assert!(directory.expire(2).is_empty(), "{what}");
            assert!(directory.sessions().len() <= MAX_SESSIONS / 4 * 5, "{what}");
            assert!(
                directory.held_bytes() <= MAX_DIRECTORY_BYTES / 4 * 5,
                "{what}"
            );
        }
        // A second host with a thousand takes half of the places kept, a third half of the rest.
        let mut directory = Directory::new();
        for host in 0..3 {
            for n in 0..2_000 {
                let packet = numbered(host * 10_000 + n, 1, 0);
                directory.handle_packet_from(&packet, address(host), 0);
            }
        }
        let has = [0, 1, 2].map(|host| held_by(&directory, address(host)));
        assert_eq!(has, [1_024, 128, 64]);
    }

    /// A stream that is listed changes its description while a flood holds the bytes: the new
    /// version, longer by a byte, takes its place, for however many sessions its sender has.
    #[test]
    fn a_listed_session_is_not_pushed_out_by_its_own_new_version() {
        let gateway = IpAddr::from([192, 0, 2, 5]);
        for streams in [1, 200, 1_000] {
            for addresses in [1, 5, 14] {
                let what = format!("{streams} streams, {addresses} addresses");
                let mut directory = Directory::new();
                for n in 0..streams {
                    directory.handle_packet_from(&numbered(n, 9, 200), gateway, 0);
                }
                for n in 0..3_000 {
                    let sender = IpAddr::from([198, 51, 100, (n % addresses) as u8]);
                    let padding = if n < 1_000 { 60_000 } else { 500 };
                    directory.handle_packet_from(&numbered(100_000 + n, 1, padding), sender, 1);
                }
                for version in [10, 100, 1_000] {
                    let packet = numbered(0, version, 200);
                    let event = directory.handle_packet_from(&packet, gateway, 2);
                    assert!(matches!(event, Some(Event::Added(_))), "{what}: {event:?}");
                }
                assert_eq!(held_by(&directory, gateway), streams as usize, "{what}");
                let limits = DirectoryLimits::default();
                assert!(directory.sessions().len() <= limits.most_sessions());
                assert!(directory.held_bytes() <= limits.most_bytes());
            }
        }
    }

    /// Whatever comes, no more is held than the limits say of themselves.
    #[test]
    fn no_more_is_held_than_the_limits_say() {
        assert_eq!(DirectoryLimits::default().most_sessions(), MOST_SESSIONS);
        let mut seed = 1u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below) as usize
        };
        for _ in 0..300 {
            let limits = DirectoryLimits {
                max_sessions: 1 + random(40),
                max_bytes: 300 + random(40_000),
            };
            let mut directory = Directory::new();
            directory.set_limits(limits);
            for version in 0..400 {
                let n = random(80) as u32;
                let sender = IpAddr::from([192, 0, 2, 1 + (n % 7) as u8]);
                let packet = numbered(n, version, random(1_500));
                directory.handle_packet_from(&packet, sender, 0);
                assert!(directory.sessions().len() <= limits.most_sessions());
                assert!(directory.held_bytes() <= limits.most_bytes(), "{limits:?}");
            }
        }
    }

    /// A program with little memory holds less, never more than the
    /// default; what it holds already stays, and refreshes.
    #[test]
    fn a_directory_with_lower_limits_holds_less() {
        let packet = |n: u32| {
            let text = format!(
                "v=0\r\no=- {n} 1 IN IP4 192.0.2.{n}\r\ns=S{n}\r\nc=IN IP4 239.69.0.5/32\r\n\
                 t=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n"
            );
            sap::write(
                false,
                sap::id_hash(&text),
                Ipv4Addr::new(192, 0, 2, n as u8),
                &text,
            )
        };
        let taken = |directory: &mut Directory, of: std::ops::Range<u32>| {
            of.filter(|n| directory.handle_packet(&packet(*n), 0).is_some())
                .count()
        };
        let mut directory = Directory::new();
        assert_eq!(taken(&mut directory, 0..5), 5);
        let bytes = directory.held_bytes;
        directory.set_limits(DirectoryLimits {
            max_sessions: 8,
            ..DirectoryLimits::default()
        });
        assert_eq!(taken(&mut directory, 5..20), 3);
        assert_eq!((directory.sessions().len(), directory.dropped()), (8, 12));
        let mut directory = Directory::new();
        directory.set_limits(DirectoryLimits {
            max_bytes: bytes,
            ..DirectoryLimits::default()
        });
        assert_eq!(taken(&mut directory, 0..20), 5);
        directory.set_limits(DirectoryLimits {
            max_sessions: 2,
            max_bytes: usize::MAX,
        });
        assert_eq!(directory.limits.max_bytes, MAX_DIRECTORY_BYTES);
        assert_eq!(taken(&mut directory, 20..25), 0);
        directory.handle_packet(&packet(3), EXPIRY_NS);
        assert_eq!(directory.expire(EXPIRY_NS + 1).len(), 4, "the others");
        assert_eq!(directory.sessions()[0].name(), "S3");
    }

    /// The limit in bytes set below what is held: a session held stays when
    /// it announces a new version of itself, if that is no longer.
    #[test]
    fn a_new_version_of_a_session_held_stays_under_a_lowered_limit() {
        let packet = |n: u32, version: &str| {
            let text = format!(
                "v=0\r\no=- {n} {version} IN IP4 192.0.2.5\r\ns=S{n}\r\nc=IN IP4 239.69.0.5/32\r\nt=0 0\r\nm=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\n"
            );
            sap::write(false, sap::id_hash(&text), ORIGIN, &text)
        };
        let mut directory = Directory::new();
        for n in 0..5 {
            assert!(directory.handle_packet(&packet(n, "1"), 0).is_some());
        }
        let held = directory.held_bytes;
        directory.set_limits(DirectoryLimits {
            max_bytes: held / 2,
            ..DirectoryLimits::default()
        });
        let next = directory.handle_packet(&packet(3, "2"), 1);
        assert!(matches!(next, Some(Event::Added(_))), "{next:?}");
        assert_eq!(
            (directory.sessions().len(), directory.held_bytes),
            (5, held)
        );
        assert_eq!(directory.dropped(), 0);
        assert!(directory.handle_packet(&packet(6, "1"), 1).is_none());
        let longer = directory.handle_packet(&packet(3, "1000000"), 2);
        assert!(matches!(longer, Some(Event::Removed(_))), "{longer:?}");
        assert_eq!((directory.sessions().len(), directory.dropped()), (4, 2));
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
