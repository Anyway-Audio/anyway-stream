// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Reading a stream's description again, from where it came from: its
//! SAP announcements, or its device over RTSP. A description given once
//! (a file) cannot be read again.
//!
//! The receiving session reads on a thread of its own, so that the thread
//! receiving the stream never waits for the network: it asks, and takes
//! what came without waiting. [`DescriptionSource`] says where to read.

use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyway_stream_proto::sap::{self, SapPacket};
use anyway_stream_proto::sdp::{Limit, Sdp, StreamInfo};

use crate::anchor::SourceKind;
use crate::link::Membership;
use crate::media_clock::MediaClockKind;
use crate::net;
use crate::ravenna;
use crate::receive_session::{leg_section, section_sources, source_filter_addresses, MAX_SOURCES};

/// How long a request to a device over RTSP may take.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Where a stream's description came from, and so where it can be read
/// again.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DescriptionSource {
    /// Announced over SAP by `origin` (the announcing host), as the
    /// session `session_id` of its description's origin line: read again
    /// from its next announcement.
    Sap {
        /// The address of the announcing host.
        origin: IpAddr,
        /// The session id of the description's origin (`o=`) line.
        session_id: u64,
    },
    /// Fetched by RTSP DESCRIBE from this URL (a session a RAVENNA device
    /// lists, or one named by hand): fetched again.
    Rtsp {
        /// The `rtsp://` URL.
        url: String,
    },
    /// Given once, from a file or by the caller: it cannot be read again.
    Fixed,
}

impl DescriptionSource {
    /// Which kind it is.
    pub fn kind(&self) -> SourceKind {
        match self {
            DescriptionSource::Sap { .. } => SourceKind::Sap,
            DescriptionSource::Rtsp { .. } => SourceKind::Rtsp,
            DescriptionSource::Fixed => SourceKind::Fixed,
        }
    }
}

/// The stream of `stream`'s name in a description, else its only stream,
/// else the one at its address and port.
fn pick(streams: Vec<StreamInfo>, stream: &StreamInfo) -> Result<StreamInfo, String> {
    let at = |s: &StreamInfo| (s.destination, s.port) == (stream.destination, stream.port);
    if let Some(found) = streams.iter().find(|s| s.name == stream.name) {
        return Ok(found.clone());
    }
    if streams.len() == 1 {
        return Ok(streams[0].clone());
    }
    streams
        .into_iter()
        .find(at)
        .ok_or_else(|| "the stream is no longer in its session's description".to_string())
}

/// Why a description read again gave no stream to go on with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unreadable {
    /// The stream is now protected (SRTP): what to say of it. The audio is
    /// noise from here, so the session ends.
    Protected(String),
    /// It could not be read, or no longer holds the stream.
    Failed(String),
}

/// The stream in a description read again, or why there is none: told
/// protected when the description now offers it only as a protected
/// stream (by name or port).
fn read(sdp: &Sdp, stream: &StreamInfo) -> Result<StreamInfo, Unreadable> {
    pick(sdp.streams(), stream).map_err(|error| {
        match sdp.left_out().into_iter().find(|l| {
            l.limit == Limit::Protected && (l.name == stream.name || l.port == stream.port)
        }) {
            Some(left_out) => Unreadable::Protected(left_out.to_string()),
            None => Unreadable::Failed(error),
        }
    })
}

/// The sources a description read again names, and the address it was
/// announced from.
type Offered = (Option<IpAddr>, Vec<Ipv4Addr>);

/// Offers sources to the session without waiting and without keeping
/// more than one: a session that does not take them (it was not joined
/// for sources) never makes the queue grow, and one that does takes them
/// every 50 ms. A later one is dropped while one waits; announcements
/// repeat, and the one waiting is acted on first.
fn offer_sources(
    to: &mpsc::SyncSender<Offered>,
    from: Option<IpAddr>,
    sources: Vec<Ipv4Addr>,
) -> bool {
    to.try_send((from, sources)).is_ok()
}

/// Announcements from addresses other than the stream's own sender that
/// may wait for the session at once, one from each address (the newest
/// it sent). One from yet another address while these wait is dropped and
/// counted; it is offered again at its next repeat.
pub(crate) const OTHER_SENDERS: usize = 4;

/// Descriptions read again waiting for the session: the newest from the
/// stream's own sender (the address its packets come from, as the session
/// says with [`DescriptionWatch::vouch`]) or fetched from the device, in a
/// slot of its own, and the newest from each of at most
/// [`OTHER_SENDERS`] other addresses. Other addresses can never push the
/// sender's own out, however many announce; a newer description from an
/// address replaces the one waiting from it (the older counted dropped).
/// The session takes at most `1 + OTHER_SENDERS` a pass.
#[derive(Default)]
struct Mailbox {
    /// The address the stream's packets come from, once the session says.
    vouched: Option<IpAddr>,
    own: Option<Described>,
    others: [Option<Described>; OTHER_SENDERS],
}

impl Mailbox {
    /// Leaves `found` for the session. False when it was dropped: from an
    /// address not yet waiting, with every slot for other addresses taken.
    /// Every description dropped or replaced unread is counted in
    /// `dropped`.
    fn put(&mut self, found: Described, dropped: &AtomicU64) -> bool {
        let from = found.0;
        if from.is_none() || from == self.vouched {
            if self.own.replace(found).is_some() {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
            return true;
        }
        let slot = match self
            .others
            .iter()
            .position(|o| o.as_ref().is_some_and(|o| o.0 == from))
        {
            Some(same) => Some(same),
            None => self.others.iter().position(Option::is_none),
        };
        match slot {
            Some(slot) => {
                if self.others[slot].replace(found).is_some() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
                true
            }
            None => {
                dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// The next waiting: the sender's own first.
    fn take(&mut self) -> Option<Described> {
        self.own
            .take()
            .or_else(|| self.others.iter_mut().find_map(Option::take))
    }

    /// The stream's packets come from `sender`: one waiting from it moves
    /// to the sender's own slot (unless a newer one is there).
    fn vouch(&mut self, sender: IpAddr) {
        if self.vouched == Some(sender) {
            return;
        }
        self.vouched = Some(sender);
        if let Some(slot) = self
            .others
            .iter()
            .position(|o| o.as_ref().is_some_and(|o| o.0 == Some(sender)))
        {
            let waiting = self.others[slot].take();
            if self.own.is_none() {
                self.own = waiting;
            }
        }
    }
}

/// The sources the include filter in the description `text` allows for
/// the group of `stream`, if it has one. One naming more than
/// [`MAX_SOURCES`] addresses gives none, counted in `refused`, before
/// they are gathered.
fn include_sources_in(
    text: &str,
    stream: &StreamInfo,
    refused: &AtomicU64,
) -> Option<Vec<Ipv4Addr>> {
    included_sources(&Sdp::parse(text).ok()?, stream.destination, refused)
}

/// [`Sdp::include_sources`], refusing (counted in `refused`) a description
/// whose source filters name more than [`MAX_SOURCES`] addresses, before
/// they are gathered: gathering costs the square of their number.
pub(crate) fn included_sources(
    sdp: &Sdp,
    group: Ipv4Addr,
    refused: &AtomicU64,
) -> Option<Vec<Ipv4Addr>> {
    if source_filter_addresses(sdp) > MAX_SOURCES {
        refused.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    sdp.include_sources(group)
}

/// The sources a description read again offers the session, from its
/// text and what was read of it: those of its include filter, and only
/// when it gave a stream to go on with. A description that offers the
/// stream only as protected, or could not be read, offers none, so it
/// never changes the sources the group is joined for.
pub(crate) fn sources_offered(
    text: &str,
    described: &Result<StreamInfo, Unreadable>,
    refused: &AtomicU64,
) -> Option<Vec<Ipv4Addr>> {
    described
        .as_ref()
        .ok()
        .and_then(|found| include_sources_in(text, found, refused))
}

/// Where a leg of a stream received on two or more (ST 2022-7) is
/// described in a description read again: the media section whose
/// `a=mid` is `mid`, when the leg was read from one; else the only
/// section sent to `group`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegSection {
    pub(crate) mid: Option<String>,
    pub(crate) group: Ipv4Addr,
}

/// The sources a description read again offers one leg of a stream
/// received on two or more: those of the include filter of the leg's own
/// media section (else the session's), not of every section sent to its
/// group (RFC 7104 section 4.1 sends two to one group, each from its own
/// source); and only when the description gave the stream to go on with
/// and the leg's section is found in it. One naming more than
/// [`MAX_SOURCES`] addresses gives none, counted in `refused`.
pub(crate) fn leg_sources_offered(
    sdp: &Sdp,
    described: &Result<StreamInfo, Unreadable>,
    leg: &LegSection,
    refused: &AtomicU64,
) -> Option<Vec<Ipv4Addr>> {
    described.as_ref().ok()?;
    if source_filter_addresses(sdp) > MAX_SOURCES {
        refused.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let media = leg_section(sdp, leg.mid.as_deref(), leg.group)?;
    section_sources(sdp, media, leg.group)
}

/// The media clock the description `text` gives the stream read from it
/// ([`MediaClockKind::of`]); [`MediaClockKind::Unstated`] when none was.
fn media_clock_in(text: &str, described: &Result<StreamInfo, Unreadable>) -> MediaClockKind {
    match (described, Sdp::parse(text)) {
        (Ok(found), Ok(sdp)) => MediaClockKind::of(&sdp, found),
        (Ok(found), Err(_)) => MediaClockKind::from_stream(found),
        _ => MediaClockKind::Unstated,
    }
}

/// What a SAP announcement says of the stream, if it is of its session.
/// `sent` is the announcement last given; a repeat of it is given only
/// when `asked`.
pub(crate) fn from_announcement(
    packet: &[u8],
    origin: IpAddr,
    session_id: u64,
    stream: &StreamInfo,
) -> Option<(String, Result<StreamInfo, Unreadable>)> {
    let packet = SapPacket::parse(packet).ok()?;
    if packet.deletion
        || packet.origin != origin
        || packet
            .payload_type
            .is_some_and(|mime| !mime.eq_ignore_ascii_case("application/sdp"))
    {
        return None;
    }
    let sdp = Sdp::parse(packet.payload).ok()?;
    if sdp.origin.session_id != session_id {
        return None;
    }
    let found = read(&sdp, stream);
    if matches!(found, Err(Unreadable::Failed(_))) && sdp.streams().is_empty() {
        return None;
    }
    Some((packet.payload.to_string(), found))
}

/// A description read again: the address it was announced from (SAP; for
/// RTSP, asked of the device itself, `None`), and it, or why it could not
/// be read, with the media clock it gives the stream ([`MediaClockKind`],
/// which the stream alone cannot say; [`MediaClockKind::Unstated`] when it
/// could not be read).
pub(crate) type Described = (
    Option<IpAddr>,
    Result<StreamInfo, Unreadable>,
    MediaClockKind,
);

/// Reads a stream's description again, on a thread of its own. Stops
/// when dropped; dropping it never waits more than 50 ms (an RTSP request
/// under way is left to finish on its own, its answer unread).
pub(crate) struct DescriptionWatch {
    asked: Option<Sender<()>>,
    wanted: Arc<AtomicBool>,
    found: Arc<Mutex<Mailbox>>,
    /// Descriptions dropped or replaced unread (see [`Mailbox`]).
    dropped: Arc<AtomicU64>,
    /// Descriptions whose source filters named too many addresses.
    refused: Arc<AtomicU64>,
    /// Whether PTP could be trusted when the newest description was read
    /// (see [`DescriptionWatch::start_trusting`]).
    trusted: Arc<AtomicBool>,
    /// The sources an include filter allows, from the descriptions read,
    /// one queue for each leg (see [`DescriptionWatch::take_sources`]).
    sources: Box<[Receiver<Offered>]>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    kind: SourceKind,
}

impl DescriptionWatch {
    /// Starts watching for `stream`'s description from `source`, on
    /// `interface`. For SAP that joins the SAP group there and listens
    /// all along: an announcement that differs from the last one heard is
    /// given whether asked for or not, and a repeat only when asked for.
    /// For RTSP it waits to be asked. A fixed description starts nothing.
    #[cfg(test)]
    pub(crate) fn start(
        interface: Ipv4Addr,
        source: &DescriptionSource,
        stream: &StreamInfo,
    ) -> io::Result<DescriptionWatch> {
        Self::start_trusting(interface, source, stream, None, &[])
    }

    /// [`DescriptionWatch::start`], also asking `trust`, on the watch's
    /// thread, each time a description is read, whether PTP can be trusted
    /// to time the stream by: an answer that may take a lock, so not
    /// asked on the receiving thread, which reads it in
    /// [`DescriptionWatch::ptp_trusted`].
    ///
    /// `legs`: where each leg of a stream received on two or more (ST
    /// 2022-7) is described, its sources offered each in its own queue
    /// from its own section (see [`DescriptionWatch::take_sources`]);
    /// none for a stream on one leg, whose sources are those its stream's
    /// group is given.
    pub(crate) fn start_trusting(
        interface: Ipv4Addr,
        source: &DescriptionSource,
        stream: &StreamInfo,
        trust: Option<Trust>,
        legs: &[LegSection],
    ) -> io::Result<DescriptionWatch> {
        let found = Arc::new(Mutex::new(Mailbox::default()));
        let give = found.clone();
        let refused = Arc::new(AtomicU64::new(0));
        let trusted = Arc::new(AtomicBool::new(false));
        let judge = {
            let trusted = trusted.clone();
            move || {
                if let Some(trust) = &trust {
                    trusted.store(trust(), Ordering::Release);
                }
            }
        };
        let (give_sources, sources): (Vec<_>, Vec<_>) = (0..legs.len().max(1))
            .map(|_| mpsc::sync_channel::<Offered>(1))
            .unzip();
        let legs = legs.to_vec();
        let stop = Arc::new(AtomicBool::new(false));
        let wanted = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let mut watch = DescriptionWatch {
            asked: None,
            wanted: wanted.clone(),
            found,
            dropped: dropped.clone(),
            refused: refused.clone(),
            trusted,
            sources: sources.into_boxed_slice(),
            stop: stop.clone(),
            thread: None,
            kind: source.kind(),
        };
        let stream = stream.clone();
        match source.clone() {
            DescriptionSource::Fixed => {}
            DescriptionSource::Sap { origin, session_id } => {
                let socket = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)?;
                // Joined again when the interface comes back after going
                // away (see `crate::link`).
                let mut membership = Membership::joined(sap::MULTICAST, interface).seldom();
                watch.thread = Some(
                    std::thread::Builder::new()
                        .name("sap-redescribe".into())
                        .spawn(move || {
                            let mut buf = [0u8; 4096];
                            let mut refusing = RefusedOnce::new(refused);
                            // The announcement as heard when the stream
                            // was started is not news.
                            let mut last = Some(stream.to_sdp());
                            // The announcement whose sources were last
                            // taken by the session: apart from `last`, so
                            // one dropped for a full queue is offered
                            // again at its next repeat.
                            // One for each leg.
                            let mut offered = vec![last.clone(); give_sources.len()];
                            while !stop.load(Ordering::Relaxed) {
                                membership.poll(&socket, net::local_now_ns());
                                let (length, from) = match socket.recv_from(&mut buf) {
                                    Ok((length, from)) => {
                                        membership.heard(net::local_now_ns());
                                        (length, from.ip())
                                    }
                                    Err(error)
                                        if net::is_timeout(&error)
                                            || net::is_interrupted(&error)
                                            || net::is_datagram_error(&error) =>
                                    {
                                        continue
                                    }
                                    Err(_) => {
                                        std::thread::sleep(Duration::from_millis(50));
                                        continue;
                                    }
                                };
                                let Some((text, described)) =
                                    from_announcement(&buf[..length], origin, session_id, &stream)
                                else {
                                    continue;
                                };
                                let news = last.as_deref() != Some(text.as_str());
                                let asked = !news && wanted.swap(false, Ordering::Relaxed);
                                let refused_now = AtomicU64::new(0);
                                let mut looked = false;
                                let mut parsed = None;
                                for (leg, give) in give_sources.iter().enumerate() {
                                    if !(news
                                        || asked
                                        || offered[leg].as_deref() != Some(text.as_str()))
                                    {
                                        continue;
                                    }
                                    looked = true;
                                    let offered_now = match legs.get(leg) {
                                        None => sources_offered(&text, &described, &refused_now),
                                        Some(section) => parsed
                                            .get_or_insert_with(|| Sdp::parse(&text).ok())
                                            .as_ref()
                                            .and_then(|sdp| {
                                                leg_sources_offered(
                                                    sdp,
                                                    &described,
                                                    section,
                                                    &refused_now,
                                                )
                                            }),
                                    };
                                    if let Some(sources) = offered_now {
                                        if offer_sources(give, Some(from), sources) {
                                            offered[leg] = Some(text.clone());
                                        }
                                    } else {
                                        offered[leg] = Some(text.clone());
                                    }
                                }
                                if looked {
                                    refusing.note(&text, refused_now.load(Ordering::Relaxed) > 0);
                                }
                                if news || asked {
                                    let kind = media_clock_in(&text, &described);
                                    // One dropped is still news at its
                                    // next repeat.
                                    judge();
                                    if lock(&give).put((Some(from), described, kind), &dropped) {
                                        last = Some(text);
                                    }
                                }
                            }
                        })?,
                );
            }
            DescriptionSource::Rtsp { url } => {
                let (ask, asked) = mpsc::channel::<()>();
                watch.asked = Some(ask);
                // Not joined when the watch is dropped: name resolution
                // and the request can take up to their deadline, and the
                // session's end should not wait for them. It ends by itself
                // once the request is done (or at once if none is under way).
                let _detached = Some(
                    std::thread::Builder::new()
                        .name("rtsp-redescribe".into())
                        .spawn(move || {
                            let mut refusing = RefusedOnce::new(refused);
                            while !stop.load(Ordering::Relaxed) {
                                match asked.recv_timeout(Duration::from_millis(50)) {
                                    Ok(()) => {}
                                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                                }
                                // Requests that piled up meanwhile are one.
                                while asked.try_recv().is_ok() {}
                                let mut kind = MediaClockKind::Unstated;
                                let mut fetched = None;
                                let refused_now = AtomicU64::new(0);
                                let described = ravenna::describe_url(&url, DESCRIBE_TIMEOUT)
                                    .map_err(|e| Unreadable::Failed(format!("{url}: {e}")))
                                    .and_then(|text| {
                                        let sdp = Sdp::parse(&text)
                                            .map_err(|e| Unreadable::Failed(format!("{url}: {e}")));
                                        fetched = Some(text);
                                        sdp
                                    })
                                    .and_then(|sdp| {
                                        let found = read(&sdp, &stream)?;
                                        for (leg, give) in give_sources.iter().enumerate() {
                                            let offered = match legs.get(leg) {
                                                None => included_sources(
                                                    &sdp,
                                                    found.destination,
                                                    &refused_now,
                                                ),
                                                Some(section) => leg_sources_offered(
                                                    &sdp,
                                                    &Ok(found.clone()),
                                                    section,
                                                    &refused_now,
                                                ),
                                            };
                                            if let Some(sources) = offered {
                                                let _ = offer_sources(give, None, sources);
                                            }
                                        }
                                        kind = MediaClockKind::of(&sdp, &found);
                                        Ok(found)
                                    });
                                if let Some(text) = &fetched {
                                    refusing.note(text, refused_now.load(Ordering::Relaxed) > 0);
                                }
                                if stop.load(Ordering::Relaxed) {
                                    return;
                                }
                                judge();
                                lock(&give).put((None, described, kind), &dropped);
                            }
                        })?,
                );
            }
        }
        Ok(watch)
    }

    /// Where it reads from.
    pub(crate) fn kind(&self) -> SourceKind {
        self.kind
    }

    /// Asks for the description as it is now: over RTSP, fetched again;
    /// over SAP, the next announcement heard, even a repeat. Never waits.
    pub(crate) fn request(&self) {
        match &self.asked {
            Some(ask) => {
                let _ = ask.send(());
            }
            None => self.wanted.store(true, Ordering::Relaxed),
        }
    }

    /// The sources the include filter of a description read since the
    /// last call allows for leg `leg`'s group (see
    /// [`Sdp::include_sources`]; leg 0 is the stream's own), with the
    /// address it was announced from (SAP; `None` for RTSP). Nothing for a
    /// description without one, or for a leg the watch was not started
    /// with. Never waits.
    pub(crate) fn take_sources(&self, leg: usize) -> Option<(Option<IpAddr>, Vec<Ipv4Addr>)> {
        self.sources.get(leg)?.try_recv().ok()
    }

    /// Descriptions read again and dropped or replaced unread (see
    /// [`Mailbox`]), since the watch started: a counter shared with its
    /// thread.
    pub(crate) fn dropped(&self) -> Arc<AtomicU64> {
        self.dropped.clone()
    }

    /// Descriptions read again whose source filters named more than
    /// [`MAX_SOURCES`] addresses: their sources not offered.
    pub(crate) fn refused(&self) -> Arc<AtomicU64> {
        self.refused.clone()
    }

    /// The stream's packets come from `sender`: its announcements have a
    /// place of their own from now (see [`Mailbox`]). Never waits: false,
    /// with nothing done, while the watch's thread is leaving a
    /// description; ask again.
    pub(crate) fn try_vouch(&self, sender: IpAddr) -> bool {
        match self.found.try_lock() {
            Ok(mut found) => found.vouch(sender),
            Err(std::sync::TryLockError::Poisoned(found)) => found.into_inner().vouch(sender),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        }
        true
    }

    /// Whether PTP could be trusted to time the stream by when the newest
    /// description was read: false with no way to judge. One load.
    pub(crate) fn ptp_trusted(&self) -> bool {
        self.trusted.load(Ordering::Acquire)
    }

    /// A description read since the last call, if one was (or why reading
    /// one failed): the stream's own sender's first. Never waits: while
    /// the watch's thread is leaving one, nothing, until the next call.
    pub(crate) fn take(&self) -> Option<Described> {
        match self.found.try_lock() {
            Ok(mut found) => found.take(),
            Err(std::sync::TryLockError::Poisoned(found)) => found.into_inner().take(),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

impl Drop for DescriptionWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.asked = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether PTP can be trusted to time a stream by, as a session judges it.
pub(crate) type Trust = Arc<dyn Fn() -> bool + Send + Sync>;

/// Counts descriptions refused for naming too many sources once per
/// distinct text: an announcement repeats unchanged every few seconds.
struct RefusedOnce {
    counter: Arc<AtomicU64>,
    /// A hash of the text last counted.
    last: Option<u64>,
}

impl RefusedOnce {
    fn new(counter: Arc<AtomicU64>) -> Self {
        RefusedOnce {
            counter,
            last: None,
        }
    }

    /// `text` was read, and refused or not.
    fn note(&mut self, text: &str, refused: bool) {
        if !refused {
            return;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(text, &mut hasher);
        let hash = std::hash::Hasher::finish(&hasher);
        if self.last != Some(hash) {
            self.last = Some(hash);
            self.counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `mutex`, locked, whether or not a thread panicked holding it.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream_proto::pcm::Encoding;
    use anyway_stream_proto::sdp::RefClock;

    fn stream(name: &str, port: u16) -> StreamInfo {
        StreamInfo {
            name: name.to_string(),
            origin: Ipv4Addr::new(192, 0, 2, 5),
            session_id: 77,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 1, 1),
            port,
            ttl: 32,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(1000),
            source: None,
        }
    }

    #[test]
    fn only_an_announcement_of_the_session_is_taken() {
        let origin = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 5));
        let ours = stream("Stage", 5004);
        let text = ours.to_sdp();
        let packet = sap::write(
            false,
            sap::id_hash(&text),
            Ipv4Addr::new(192, 0, 2, 5),
            &text,
        );
        let (heard, found) = from_announcement(&packet, origin, 77, &ours).expect("ours");
        assert_eq!(heard, text);
        assert_eq!(found, Ok(ours.clone()));
        // Another session id, another origin, a withdrawal: not ours.
        assert!(from_announcement(&packet, origin, 78, &ours).is_none());
        let elsewhere = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 6));
        assert!(from_announcement(&packet, elsewhere, 77, &ours).is_none());
        let gone = sap::write(
            true,
            sap::id_hash(&text),
            Ipv4Addr::new(192, 0, 2, 5),
            &text,
        );
        assert!(from_announcement(&gone, origin, 77, &ours).is_none());
        assert!(from_announcement(b"junk", origin, 77, &ours).is_none());
    }

    #[test]
    fn a_description_that_turned_protected_is_told_apart_from_one_that_lost_the_stream() {
        let origin = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 5));
        let ours = stream("Stage", 5004);
        let heard = |text: &str| {
            let packet = sap::write(false, sap::id_hash(text), Ipv4Addr::new(192, 0, 2, 5), text);
            from_announcement(&packet, origin, 77, &ours).map(|(_, found)| found)
        };
        let secure = ours.to_sdp().replace("RTP/AVP", "RTP/SAVP");
        let Some(Err(Unreadable::Protected(said))) = heard(&secure) else {
            panic!("{:?}", heard(&secure))
        };
        assert!(said.contains("protected (SRTP)"), "{said}");
        let keyed = ours.to_sdp() + "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:AAAA\r\n";
        assert!(matches!(heard(&keyed), Some(Err(Unreadable::Protected(_)))));
        // Plain still reads as before.
        assert_eq!(heard(&ours.to_sdp()), Some(Ok(ours.clone())));
    }

    #[test]
    fn the_sources_of_a_description_read_again_are_those_of_its_include_filter() {
        let mut described = stream("Stage", 5004);
        let refused = AtomicU64::new(0);
        assert_eq!(
            include_sources_in(&described.to_sdp(), &described, &refused),
            None
        );
        let sender = Ipv4Addr::new(198, 51, 100, 7);
        described.source = Some(sender);
        assert_eq!(
            include_sources_in(&described.to_sdp(), &described, &refused),
            Some(vec![sender])
        );
        assert_eq!(include_sources_in("junk", &described, &refused), None);
    }

    /// A description read again of a stream sent twice to one group from
    /// two sources (RFC 7104 section 4.1): each leg is offered its own
    /// section's source, found by its mid, not both.
    #[test]
    fn each_leg_is_offered_its_own_sections_sources_when_read_again() {
        use crate::receive_session::tests::one_group_two_sources_sdp;
        let (s1, s3) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 3));
        let sdp = Sdp::parse(&one_group_two_sources_sdp([s1, s3])).unwrap();
        let found = Ok(sdp.streams().remove(0));
        let group = Ipv4Addr::new(239, 69, 252, 40);
        let refused = AtomicU64::new(0);
        let leg = |mid: &str| LegSection {
            mid: Some(mid.to_string()),
            group,
        };
        assert_eq!(
            leg_sources_offered(&sdp, &found, &leg("A"), &refused),
            Some(vec![s1])
        );
        assert_eq!(
            leg_sources_offered(&sdp, &found, &leg("B"), &refused),
            Some(vec![s3])
        );
        // A mid the description no longer has, or no stream to go on
        // with: nothing offered.
        assert_eq!(leg_sources_offered(&sdp, &found, &leg("C"), &refused), None);
        let unreadable = Err(Unreadable::Failed("gone".into()));
        assert_eq!(
            leg_sources_offered(&sdp, &unreadable, &leg("A"), &refused),
            None
        );
        assert_eq!(refused.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn sources_offered_to_a_session_that_never_takes_them_are_not_piled_up() {
        let (to, taken) = mpsc::sync_channel(1);
        let first = vec![Ipv4Addr::new(198, 51, 100, 1)];
        for n in 0..1000u32 {
            let sources = if n == 0 {
                first.clone()
            } else {
                vec![Ipv4Addr::from(n)]
            };
            offer_sources(&to, None, sources);
        }
        // A refused offer says so, so that the caller offers it again.
        assert!(!offer_sources(
            &to,
            None,
            vec![Ipv4Addr::new(198, 51, 100, 2)]
        ));
        assert_eq!(taken.try_recv(), Ok((None, first)));
        assert!(taken.try_recv().is_err(), "one at most is kept");
        assert!(offer_sources(
            &to,
            None,
            vec![Ipv4Addr::new(198, 51, 100, 2)]
        ));
    }

    #[test]
    fn a_flood_from_other_addresses_never_keeps_the_sender_s_own_out() {
        let genuine = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let spoofer = |n: u32| IpAddr::V4(Ipv4Addr::from(0xC633_6400 + n));
        let found = |from: IpAddr, port: u16| -> Described {
            (Some(from), Ok(stream("S", port)), MediaClockKind::Unstated)
        };
        let dropped = AtomicU64::new(0);
        let mut mailbox = Mailbox::default();
        // Before the session has seen a packet, nothing is vouched: a
        // flood from many addresses fills the other slots, and the genuine
        // change is dropped (and counted) this once...
        for n in 0..1000 {
            mailbox.put(found(spoofer(n), 1), &dropped);
        }
        assert!(!mailbox.put(found(genuine, 7), &dropped));
        // ...until the session says where its packets come from: then the
        // genuine sender's next repeat is taken first, whatever the flood.
        mailbox.vouch(genuine);
        for n in 0..1000 {
            mailbox.put(found(spoofer(n), 1), &dropped);
        }
        assert!(mailbox.put(found(genuine, 7), &dropped));
        for n in 1000..2000 {
            mailbox.put(found(spoofer(n), 1), &dropped);
        }
        let first = mailbox.take().expect("one waits");
        assert_eq!((first.0, first.1), (Some(genuine), Ok(stream("S", 7))));
        // Bounded: at most the other slots remain, each the newest from
        // its address; the rest counted.
        let mut rest = 0;
        while mailbox.take().is_some() {
            rest += 1;
        }
        assert_eq!(rest, OTHER_SENDERS);
        assert_eq!(dropped.load(Ordering::Relaxed), 3001 - OTHER_SENDERS as u64);
        // The newest from an address replaces the older; one fetched from
        // the device (no address) has the sender's own place too.
        assert!(mailbox.put(found(genuine, 8), &dropped));
        assert!(mailbox.put(found(genuine, 9), &dropped));
        assert_eq!(mailbox.take().map(|f| f.1), Some(Ok(stream("S", 9))));
        let fetched = (None, Ok(stream("S", 3)), MediaClockKind::Unstated);
        for n in 0..10 {
            mailbox.put(found(spoofer(n), 1), &dropped);
        }
        assert!(mailbox.put(fetched, &dropped));
        assert_eq!(mailbox.take().map(|f| f.0), Some(None));
    }

    #[test]
    fn the_receiving_thread_never_waits_to_say_where_packets_come_from() {
        let watch = DescriptionWatch::start(
            Ipv4Addr::LOCALHOST,
            &DescriptionSource::Fixed,
            &stream("S", 5004),
        )
        .unwrap();
        let sender = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let held = watch.found.clone();
        let (locked, is_locked) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            locked.send(()).unwrap();
            let _ = released.recv();
        });
        is_locked.recv().unwrap();
        let began = std::time::Instant::now();
        assert!(!watch.try_vouch(sender), "not while the place is held");
        assert_eq!(watch.take(), None);
        assert!(
            began.elapsed() < Duration::from_millis(5),
            "{:?}",
            began.elapsed()
        );
        release.send(()).unwrap();
        holder.join().unwrap();
        assert!(watch.try_vouch(sender));
        assert_eq!(lock(&watch.found).vouched, Some(sender));
    }

    #[test]
    fn a_refused_announcement_repeated_unchanged_is_counted_once() {
        let counter = Arc::new(AtomicU64::new(0));
        let mut refusing = RefusedOnce::new(counter.clone());
        for _ in 0..10 {
            refusing.note("one", true);
        }
        refusing.note("fine", false);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        refusing.note("two", true);
        refusing.note("two", true);
        refusing.note("one", true);
        assert_eq!(counter.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_source_filter_naming_too_many_addresses_is_refused_before_it_is_read() {
        let mut described = stream("Stage", 5004);
        let refused = AtomicU64::new(0);
        let many: Vec<String> = (0..=MAX_SOURCES as u32)
            .map(|n| Ipv4Addr::from(0xC633_6400 + n).to_string())
            .collect();
        described.source = Some(Ipv4Addr::new(198, 51, 100, 7));
        let text = described
            .to_sdp()
            .replace("198.51.100.7\r\n", &format!("{}\r\n", many.join(" ")));
        assert!(text.contains(&many[MAX_SOURCES]), "{text}");
        assert_eq!(include_sources_in(&text, &described, &refused), None);
        assert_eq!(refused.load(Ordering::Relaxed), 1);
        // At the limit, read as ever.
        let text = described.to_sdp().replace(
            "198.51.100.7\r\n",
            &format!("{}\r\n", many[..MAX_SOURCES].join(" ")),
        );
        assert_eq!(
            include_sources_in(&text, &described, &refused).map(|l| l.len()),
            Some(MAX_SOURCES)
        );
        assert_eq!(refused.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_stream_is_picked_by_name_then_alone_then_by_address() {
        let wanted = stream("Stage", 5004);
        let renamed = stream("Renamed", 5004);
        assert_eq!(pick(vec![renamed.clone()], &wanted), Ok(renamed.clone()));
        let other = stream("Other", 5006);
        assert_eq!(
            pick(vec![other.clone(), renamed.clone()], &wanted),
            Ok(renamed)
        );
        assert_eq!(
            pick(vec![other.clone(), wanted.clone()], &wanted),
            Ok(wanted.clone())
        );
        assert!(pick(vec![other.clone(), stream("More", 5008)], &wanted).is_err());
    }

    #[test]
    fn a_fixed_description_starts_nothing_and_gives_nothing() {
        let watch = DescriptionWatch::start(
            Ipv4Addr::LOCALHOST,
            &DescriptionSource::Fixed,
            &stream("S", 5004),
        )
        .unwrap();
        watch.request();
        assert_eq!(watch.take(), None);
        assert_eq!(watch.kind(), SourceKind::Fixed);
    }

    #[test]
    fn an_rtsp_description_that_cannot_be_fetched_says_why() {
        // A port nothing listens on, on this machine only.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let source = DescriptionSource::Rtsp {
            url: format!("rtsp://127.0.0.1:{port}/by-name/S"),
        };
        let watch =
            DescriptionWatch::start(Ipv4Addr::LOCALHOST, &source, &stream("S", 5004)).unwrap();
        assert_eq!(watch.take(), None, "nothing before it is asked");
        watch.request();
        let began = std::time::Instant::now();
        let found = loop {
            if let Some(found) = watch.take() {
                break found;
            }
            assert!(began.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(found.0, None, "asked of the device, not announced");
        assert!(matches!(found.1, Err(Unreadable::Failed(e)) if e.contains(&port.to_string())));
    }

    /// A device that takes the connection and never answers: the request
    /// runs to its deadline, and dropping the watch does not wait for it.
    #[test]
    fn dropping_the_watch_does_not_wait_for_a_request_under_way() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let source = DescriptionSource::Rtsp {
            url: format!("rtsp://127.0.0.1:{port}/by-name/S"),
        };
        let watch =
            DescriptionWatch::start(Ipv4Addr::LOCALHOST, &source, &stream("S", 5004)).unwrap();
        watch.request();
        let (_held, _) = listener.accept().unwrap();
        let began = std::time::Instant::now();
        drop(watch);
        assert!(
            began.elapsed() < Duration::from_millis(100),
            "{:?}",
            began.elapsed()
        );
    }

    #[test]
    fn a_description_read_again_says_its_media_clock() {
        let ours = stream("Stage", 5004);
        let direct = ours.to_sdp();
        let found = Ok(ours.clone());
        assert_eq!(
            media_clock_in(&direct, &found),
            MediaClockKind::Direct { offset: 1000 }
        );
        let sender = direct.replace("a=mediaclk:direct=1000", "a=mediaclk:sender");
        assert_ne!(sender, direct);
        let mut read_back = ours.clone();
        read_back.media_clock_offset = None;
        assert_eq!(
            media_clock_in(&sender, &Ok(read_back)),
            MediaClockKind::Sender
        );
        assert_eq!(
            media_clock_in(&sender, &Err(Unreadable::Failed("gone".into()))),
            MediaClockKind::Unstated
        );
    }
}
