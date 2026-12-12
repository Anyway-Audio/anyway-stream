//! Finds the streams RAVENNA devices offer.
//!
//! RAVENNA devices do not have to announce streams over SAP. They list
//! each session with DNS-SD, as an RTSP service that carries the
//! "ravenna_session" sub-type, and hand out its description over RTSP at
//! `/by-name/<session name>` (RAVENNA Operating Principles, 3.5).
//!
//! [`Browser`] is the DNS-SD side as a state machine with no I/O: pass in
//! what arrives on the multicast DNS group and send what it asks for.
//! [`describe`] fetches one description. [`RavennaBrowser`] runs both on a
//! thread and reports the streams found.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use paradiso_proto::dns::{self, Message, Name, RecordData};
use paradiso_proto::rtsp;
use paradiso_proto::sdp::{Sdp, StreamInfo};
use socket2::SockRef;

use crate::net::{self, local_now_ns};

const SECOND_NS: i64 = 1_000_000_000;
/// The browse question is asked again at doubling intervals up to this,
/// which also keeps what has been found from expiring.
const BROWSE_MAX_NS: i64 = 60 * SECOND_NS;
/// Questions about one session start this far apart and double up to
/// [`RESOLVE_MAX_NS`].
const RESOLVE_FIRST_NS: i64 = SECOND_NS / 2;
const RESOLVE_MAX_NS: i64 = 8 * SECOND_NS;

/// A session a device lists, and where its description can be fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundSession {
    pub name: String,
    /// The RTSP server's address and port.
    pub address: Ipv4Addr,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowseEvent {
    /// A session, once it is known where to reach it; again if that changes.
    Found(FoundSession),
    /// A session that was found has been withdrawn or has expired.
    Lost(String),
}

struct Entry {
    instance: Name,
    expires_ns: i64,
    /// The host and port from the service record.
    target: Option<(Name, u16)>,
    /// What was last reported as found.
    reported: Option<(Ipv4Addr, u16)>,
    next_ask_ns: i64,
    ask_interval_ns: i64,
}

impl Entry {
    fn name(&self) -> String {
        self.instance.0[0].clone()
    }
}

/// Browses for RAVENNA sessions over multicast DNS.
pub struct Browser {
    sessions: Name,
    rtsp: Name,
    entries: Vec<Entry>,
    hosts: Vec<(Name, Ipv4Addr)>,
    next_browse_ns: i64,
    browse_interval_ns: i64,
}

impl Default for Browser {
    fn default() -> Self {
        Self::new()
    }
}

impl Browser {
    pub fn new() -> Self {
        Browser {
            sessions: Name::new("_ravenna_session._sub._rtsp._tcp.local"),
            rtsp: Name::new("_rtsp._tcp.local"),
            entries: Vec::new(),
            hosts: Vec::new(),
            next_browse_ns: i64::MIN,
            browse_interval_ns: SECOND_NS,
        }
    }

    /// The questions due now, each a message to send to the multicast DNS
    /// group. Call a few times a second.
    pub fn poll(&mut self, now_ns: i64) -> Vec<Vec<u8>> {
        let mut questions: Vec<(&Name, u16)> = Vec::new();
        if now_ns >= self.next_browse_ns {
            self.next_browse_ns = now_ns + self.browse_interval_ns;
            self.browse_interval_ns = (self.browse_interval_ns * 2).min(BROWSE_MAX_NS);
            questions.push((&self.sessions, dns::TYPE_PTR));
        }
        // A responder usually sends everything with its first answer.
        // What it left out is asked for here.
        for entry in &mut self.entries {
            let known = entry
                .target
                .as_ref()
                .map(|(host, _)| self.hosts.iter().any(|(name, _)| name == host));
            if known == Some(true) || now_ns < entry.next_ask_ns {
                continue;
            }
            entry.next_ask_ns = now_ns + entry.ask_interval_ns;
            entry.ask_interval_ns = (entry.ask_interval_ns * 2).min(RESOLVE_MAX_NS);
            match &entry.target {
                None => questions.push((&entry.instance, dns::TYPE_SRV)),
                Some((host, _)) => questions.push((host, dns::TYPE_A)),
            }
        }
        questions
            .chunks(8)
            .filter_map(|group| Message::query(group).write())
            .collect()
    }

    /// Feeds one message heard on the multicast DNS group, sent from
    /// `source`.
    pub fn handle_packet(&mut self, buf: &[u8], source: Ipv4Addr, now_ns: i64) -> Vec<BrowseEvent> {
        let mut events = Vec::new();
        let Ok(message) = Message::parse(buf) else {
            return events;
        };
        if !message.response {
            return events;
        }

        // A message may give a session's records in any order, so take
        // the list of sessions first, then where each is, then addresses.
        for record in &message.records {
            let RecordData::Ptr(instance) = &record.data else {
                continue;
            };
            if record.name != self.sessions || !instance.is_instance_of(&self.rtsp) {
                continue;
            }
            if record.ttl == 0 {
                self.remove(instance, &mut events);
                continue;
            }
            let expires_ns = now_ns + record.ttl as i64 * SECOND_NS;
            match self.entries.iter_mut().find(|e| e.instance == *instance) {
                Some(entry) => entry.expires_ns = expires_ns,
                None => self.entries.push(Entry {
                    instance: instance.clone(),
                    expires_ns,
                    target: None,
                    reported: None,
                    next_ask_ns: now_ns + RESOLVE_FIRST_NS,
                    ask_interval_ns: RESOLVE_FIRST_NS,
                }),
            }
        }
        for record in &message.records {
            let RecordData::Srv { port, target, .. } = &record.data else {
                continue;
            };
            if record.ttl == 0 {
                self.remove(&record.name, &mut events);
            } else if let Some(entry) = self.entries.iter_mut().find(|e| e.instance == record.name)
            {
                entry.target = Some((target.clone(), *port));
            }
        }
        for record in &message.records {
            let RecordData::A(address) = record.data else {
                continue;
            };
            if record.ttl == 0 {
                continue;
            }
            match self.hosts.iter_mut().find(|(name, _)| *name == record.name) {
                // A host with several addresses: the one it spoke from is
                // the one on this network.
                Some((_, held)) => {
                    if address == source {
                        *held = address;
                    }
                }
                None => self.hosts.push((record.name.clone(), address)),
            }
        }

        for entry in &mut self.entries {
            let Some((host, port)) = &entry.target else {
                continue;
            };
            let Some((_, address)) = self.hosts.iter().find(|(name, _)| name == host) else {
                continue;
            };
            if entry.reported != Some((*address, *port)) {
                entry.reported = Some((*address, *port));
                events.push(BrowseEvent::Found(FoundSession {
                    name: entry.name(),
                    address: *address,
                    port: *port,
                }));
            }
        }
        events
    }

    /// Drops sessions whose records have run out without being renewed.
    pub fn expire(&mut self, now_ns: i64) -> Vec<BrowseEvent> {
        let mut events = Vec::new();
        let gone: Vec<Name> = self
            .entries
            .iter()
            .filter(|entry| entry.expires_ns <= now_ns)
            .map(|entry| entry.instance.clone())
            .collect();
        for instance in gone {
            self.remove(&instance, &mut events);
        }
        events
    }

    fn remove(&mut self, instance: &Name, events: &mut Vec<BrowseEvent>) {
        if let Some(index) = self.entries.iter().position(|e| e.instance == *instance) {
            let entry = self.entries.remove(index);
            if entry.reported.is_some() {
                events.push(BrowseEvent::Lost(entry.name()));
            }
        }
    }
}

/// The largest description accepted.
const MAX_RESPONSE: usize = 64 * 1024;

/// Fetches the description (SDP) of the session called `name` from the
/// RTSP server at `address:port`.
pub fn describe(address: Ipv4Addr, port: u16, name: &str, timeout: Duration) -> io::Result<String> {
    let mut stream = TcpStream::connect_timeout(&SocketAddrV4::new(address, port).into(), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let url = rtsp::session_url(&address.to_string(), port, name);
    stream.write_all(rtsp::describe_request(&url, 1).as_bytes())?;

    let mut received = Vec::new();
    let mut chunk = [0u8; 2048];
    let response = loop {
        match rtsp::Response::parse(&received) {
            Ok(Some((response, _))) => break response,
            Ok(None) => {}
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
        }
        let count = stream.read(&mut chunk)?;
        if count == 0 || received.len() + count > MAX_RESPONSE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the RTSP server's answer was cut short or too long",
            ));
        }
        received.extend_from_slice(&chunk[..count]);
    };
    if response.status != 200 {
        return Err(io::Error::other(format!(
            "the RTSP server answered {} {}",
            response.status, response.reason
        )));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// A session found on the network, with its description.
#[derive(Debug, Clone)]
pub struct RavennaSession {
    /// The name the device lists the session under.
    pub name: String,
    /// The device's RTSP server.
    pub address: Ipv4Addr,
    pub port: u16,
    pub sdp: String,
    pub streams: Vec<StreamInfo>,
}

#[derive(Debug, Clone)]
pub enum RavennaEvent {
    Added(RavennaSession),
    /// The session of this name is no longer offered.
    Removed(String),
}

/// How long one attempt to fetch a description may take.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Attempts before a session whose description cannot be fetched is left
/// until it is next announced.
const DESCRIBE_TRIES: u32 = 5;

/// Browses for RAVENNA sessions on one interface, on a background thread,
/// and fetches the description of each. Stops when dropped.
pub struct RavennaBrowser {
    events: mpsc::Receiver<RavennaEvent>,
    stop: Arc<AtomicBool>,
}

impl RavennaBrowser {
    pub fn start(interface: Ipv4Addr) -> io::Result<Self> {
        // Shares the port with the system's own multicast DNS service.
        let socket = net::open_receiver(dns::MULTICAST, dns::PORT, interface, false)?;
        // Multicast DNS stays on the local link, and says so with this TTL.
        net::configure_sending(&SockRef::from(&socket), interface, 255, 0)?;
        let (sender, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();

        std::thread::Builder::new()
            .name("ravenna-browse".into())
            .spawn(move || {
                let group = SocketAddrV4::new(dns::MULTICAST, dns::PORT);
                let mut browser = Browser::new();
                // Sessions whose description is still to be fetched: the
                // session, when to try, and tries so far.
                let mut pending: Vec<(FoundSession, i64, u32)> = Vec::new();
                let mut announced: Vec<String> = Vec::new();
                let mut buf = [0u8; 9000];

                while !stopped.load(Ordering::Relaxed) {
                    let now = local_now_ns();
                    for question in browser.poll(now) {
                        let _ = socket.send_to(&question, group);
                    }
                    let mut events = match socket.recv_from(&mut buf) {
                        Ok((length, SocketAddr::V4(from))) => {
                            browser.handle_packet(&buf[..length], *from.ip(), now)
                        }
                        Ok(_) => Vec::new(),
                        Err(error) if net::is_timeout(&error) => Vec::new(),
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                            Vec::new()
                        }
                    };
                    events.extend(browser.expire(now));

                    for event in events {
                        match event {
                            BrowseEvent::Found(session) => {
                                pending.retain(|(held, ..)| held.name != session.name);
                                pending.push((session, now, 0));
                            }
                            BrowseEvent::Lost(name) => {
                                pending.retain(|(held, ..)| held.name != name);
                                if let Some(index) = announced.iter().position(|n| *n == name) {
                                    announced.remove(index);
                                    let _ = sender.send(RavennaEvent::Removed(name));
                                }
                            }
                        }
                    }

                    let Some(index) = pending.iter().position(|(_, due, _)| *due <= now) else {
                        continue;
                    };
                    let (session, _, tries) = pending.remove(index);
                    let fetched = describe(
                        session.address,
                        session.port,
                        &session.name,
                        DESCRIBE_TIMEOUT,
                    )
                    .ok()
                    .and_then(|sdp| {
                        let streams = Sdp::parse(&sdp).ok()?.streams();
                        (!streams.is_empty()).then_some((sdp, streams))
                    });
                    match fetched {
                        Some((sdp, streams)) => {
                            if !announced.contains(&session.name) {
                                announced.push(session.name.clone());
                            }
                            let _ = sender.send(RavennaEvent::Added(RavennaSession {
                                name: session.name,
                                address: session.address,
                                port: session.port,
                                sdp,
                                streams,
                            }));
                        }
                        None if tries + 1 < DESCRIBE_TRIES => {
                            let wait = SECOND_NS << tries;
                            pending.push((session, local_now_ns() + wait, tries + 1));
                        }
                        None => {}
                    }
                }
            })?;
        Ok(RavennaBrowser { events, stop })
    }

    /// The next thing that happened, if anything has. Never waits.
    pub fn next_event(&self) -> Option<RavennaEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for RavennaBrowser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paradiso_proto::dns::Record;
    use std::net::TcpListener;

    const DEVICE: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

    fn record(name: &Name, ttl: u32, data: RecordData) -> Record {
        Record {
            name: name.clone(),
            ttl,
            cache_flush: false,
            data,
        }
    }

    fn response(records: Vec<Record>) -> Vec<u8> {
        Message {
            response: true,
            records,
            ..Message::default()
        }
        .write()
        .unwrap()
    }

    struct Device {
        sessions: Name,
        instance: Name,
        host: Name,
    }

    impl Device {
        fn new(session: &str) -> Self {
            Device {
                sessions: Name::new("_ravenna_session._sub._rtsp._tcp.local"),
                instance: Name::instance(session, &Name::new("_rtsp._tcp.local")),
                host: Name::new("desk.local"),
            }
        }
        fn pointer(&self, ttl: u32) -> Record {
            record(&self.sessions, ttl, RecordData::Ptr(self.instance.clone()))
        }
        fn service(&self, port: u16) -> Record {
            let target = self.host.clone();
            record(
                &self.instance,
                120,
                RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port,
                    target,
                },
            )
        }
        fn address(&self, address: Ipv4Addr) -> Record {
            record(&self.host, 120, RecordData::A(address))
        }
    }

    fn asked(messages: &[Vec<u8>]) -> Vec<(String, u16)> {
        messages
            .iter()
            .flat_map(|bytes| Message::parse(bytes).unwrap().questions)
            .map(|q| (q.name.to_string(), q.record_type))
            .collect()
    }

    fn found(name: &str, port: u16) -> BrowseEvent {
        BrowseEvent::Found(FoundSession {
            name: name.into(),
            address: DEVICE,
            port,
        })
    }

    #[test]
    fn finds_a_session_announced_in_one_message() {
        let device = Device::new("Stage Left. Mix 1");
        let mut browser = Browser::new();
        assert_eq!(
            asked(&browser.poll(0)),
            [(
                "_ravenna_session._sub._rtsp._tcp.local".to_string(),
                dns::TYPE_PTR
            )]
        );
        // The service record comes before the pointer that makes sense of it.
        let all = response(vec![
            device.service(8554),
            device.address(DEVICE),
            device.pointer(4500),
        ]);
        assert_eq!(
            browser.handle_packet(&all, DEVICE, 1_000),
            [found("Stage Left. Mix 1", 8554)]
        );
        // Heard again, it is not news; nor is there anything left to ask.
        assert_eq!(browser.handle_packet(&all, DEVICE, 2_000), []);
        assert_eq!(asked(&browser.poll(SECOND_NS / 2 + 2_000)), []);
        // A new port is.
        let moved = response(vec![device.service(554)]);
        assert_eq!(
            browser.handle_packet(&moved, DEVICE, 3_000),
            [found("Stage Left. Mix 1", 554)]
        );
    }

    #[test]
    fn asks_for_what_a_device_leaves_out() {
        let device = Device::new("Mix");
        let mut browser = Browser::new();
        browser.poll(0);
        let pointer = response(vec![device.pointer(4500)]);
        assert_eq!(browser.handle_packet(&pointer, DEVICE, 0), []);
        // Not at once: the rest may be right behind.
        assert_eq!(asked(&browser.poll(SECOND_NS / 4)), []);
        assert_eq!(
            asked(&browser.poll(SECOND_NS / 2)),
            [("Mix._rtsp._tcp.local".to_string(), dns::TYPE_SRV)]
        );
        let service = response(vec![device.service(8554)]);
        assert_eq!(browser.handle_packet(&service, DEVICE, SECOND_NS), []);
        let next = browser.poll(SECOND_NS * 3 / 2);
        assert!(asked(&next).contains(&("desk.local".to_string(), dns::TYPE_A)));
        // The host has two addresses; the one it speaks from is used.
        let addresses = response(vec![
            device.address(Ipv4Addr::new(10, 9, 9, 9)),
            device.address(DEVICE),
        ]);
        assert_eq!(
            browser.handle_packet(&addresses, DEVICE, 2 * SECOND_NS),
            [found("Mix", 8554)]
        );
    }

    #[test]
    fn the_browse_question_repeats_ever_more_slowly() {
        let mut browser = Browser::new();
        let mut asked_at = Vec::new();
        for tenth in 0..2_000 {
            let now = tenth * SECOND_NS / 10;
            if !browser.poll(now).is_empty() {
                asked_at.push(now / SECOND_NS);
            }
        }
        assert_eq!(asked_at, [0, 1, 3, 7, 15, 31, 63, 123, 183]);
    }

    #[test]
    fn a_session_goes_when_withdrawn_or_when_it_expires() {
        let (one, two) = (Device::new("One"), Device::new("Two"));
        let mut browser = Browser::new();
        for device in [&one, &two] {
            let all = response(vec![
                device.pointer(120),
                device.service(8554),
                device.address(DEVICE),
            ]);
            assert_eq!(browser.handle_packet(&all, DEVICE, 0).len(), 1);
        }
        // "One" says goodbye.
        let goodbye = response(vec![one.pointer(0)]);
        assert_eq!(
            browser.handle_packet(&goodbye, DEVICE, SECOND_NS),
            [BrowseEvent::Lost("One".into())]
        );
        // "Two" is renewed once, then falls silent.
        let renewal = response(vec![two.pointer(120)]);
        assert_eq!(browser.handle_packet(&renewal, DEVICE, 60 * SECOND_NS), []);
        assert_eq!(browser.expire(179 * SECOND_NS), []);
        assert_eq!(
            browser.expire(180 * SECOND_NS),
            [BrowseEvent::Lost("Two".into())]
        );
        assert_eq!(browser.expire(181 * SECOND_NS), []);
    }

    #[test]
    fn ignores_questions_other_services_and_noise() {
        let device = Device::new("Mix");
        let mut browser = Browser::new();
        // Another browser's question.
        let question = Message::query(&[(&device.sessions, dns::TYPE_PTR)])
            .write()
            .unwrap();
        assert_eq!(browser.handle_packet(&question, DEVICE, 0), []);
        // An RTSP camera: listed under the service, not the sub-type.
        let camera = response(vec![
            record(
                &Name::new("_rtsp._tcp.local"),
                4500,
                RecordData::Ptr(device.instance.clone()),
            ),
            device.service(554),
            device.address(DEVICE),
        ]);
        assert_eq!(browser.handle_packet(&camera, DEVICE, 0), []);
        assert_eq!(browser.handle_packet(&[0xff; 40], DEVICE, 0), []);
        assert_eq!(browser.expire(i64::MAX), []);
    }

    /// An RTSP server that answers one request with `answer` and reports
    /// what it was asked.
    fn serve_once(answer: &'static [u8]) -> (u16, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            // In two pieces, as a network may deliver it.
            let (first, rest) = answer.split_at(answer.len() / 2);
            stream.write_all(first).unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            stream.write_all(rest).unwrap();
            String::from_utf8(request).unwrap()
        });
        (port, server)
    }

    #[test]
    fn fetches_a_description_over_rtsp() {
        let (port, server) = serve_once(
            b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n\
              Content-Length: 21\r\n\r\nv=0\r\ns=Stage Left\r\n\r\n",
        );
        let sdp = describe(
            Ipv4Addr::LOCALHOST,
            port,
            "Stage Left",
            Duration::from_secs(2),
        );
        assert_eq!(sdp.unwrap(), "v=0\r\ns=Stage Left\r\n\r\n");
        let request = server.join().unwrap();
        assert!(
            request.starts_with(&format!(
                "DESCRIBE rtsp://127.0.0.1:{port}/by-name/Stage%20Left RTSP/1.0\r\n"
            )),
            "{request}"
        );
    }

    #[test]
    fn a_refusal_or_a_silent_server_is_an_error() {
        let (port, server) = serve_once(b"RTSP/1.0 404 Not Found\r\nCSeq: 1\r\n\r\n");
        let error = describe(Ipv4Addr::LOCALHOST, port, "x", Duration::from_secs(2)).unwrap_err();
        assert!(error.to_string().contains("404 Not Found"), "{error}");
        server.join().unwrap();

        // Accepts the connection and says nothing.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let error =
            describe(Ipv4Addr::LOCALHOST, port, "x", Duration::from_millis(100)).unwrap_err();
        assert!(net::is_timeout(&error), "{error}");
    }
}
