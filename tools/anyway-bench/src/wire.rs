// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The control channel's messages: one per line, parsed strictly.
//!
//! A line is a verb in capitals, then `key=value` fields, each after one
//! space, then a newline. Keys are lower case letters, digits and `_`;
//! values are printable ASCII with no space and no `=`. Text that may hold
//! anything else (a reason, an OS name) is percent-encoded ([`encode_text`]).
//! A line is at most [`MAX_LINE`] bytes with its newline. Every verb has a
//! fixed set of keys: a key it does not have, a key given twice, a missing
//! one, a number out of its range or a malformed address is an error, and
//! an error ends the session. Numbers are plain decimal digits (a `-` in
//! front only where negative values exist); no `+`, no spaces, no hex
//! except the seed, which is exactly 16 hex digits.
//!
//! The runner asks, the listener answers each request with one reply.
//! What the listener can be asked is fixed and bounded: see [`Request`].

use std::fmt;
use std::net::Ipv4Addr;

use crate::figures::{EventFigures, PtpFigures, RecvFigures, SendFigures};

/// The version of these messages. A peer with another is refused.
pub const PROTOCOL_VERSION: u32 = 5;
/// The longest line, newline included.
pub const MAX_LINE: usize = 4096;
/// The most fields a line may have.
pub const MAX_FIELDS: usize = 96;
/// The longest a text value may be once decoded.
pub const MAX_TEXT: usize = 400;
/// The longest a shared token may be.
pub const MAX_TOKEN: usize = 64;
/// The longest stream the listener takes part in: 24 hours, and only
/// when it has a token; without one, [`OPEN_STREAM_SECONDS`].
pub const MAX_STREAM_SECONDS: u32 = 86_400;
/// The longest stream a listener without a token takes part in: 15 min.
pub const OPEN_STREAM_SECONDS: u32 = 900;
/// The longest session of a listener without a token, and the most its
/// `--max-session` may be: 60 min.
pub const OPEN_SESSION_MINUTES: u32 = 60;
/// A listener's longest session with a token, unless `--max-session`
/// says otherwise: 25 h.
pub const TOKEN_SESSION_MINUTES: u32 = 1_500;
/// The most `--max-session` may be, with a token: 50 h, a 24 h soak each
/// way and the rest of the plan.
pub const MAX_SESSION_MINUTES: u32 = 3_000;
/// The most groups a peer may say it heard, in a session.
pub const MAX_HEARD: usize = 256;
/// The most groups one HEARD line carries.
pub const HEARD_PER_LINE: usize = 32;
/// The most channels a stream has: what a 1 ms L24 packet interoperates
/// with (as the library's `send_session::check_channels`).
pub const MAX_CHANNELS: u16 = 8;
/// Streams are numbered 1 to this in a session.
pub const MAX_STREAM_ID: u32 = 64;
/// The most report lines a runner may hand the listener.
pub const MAX_REPORT_LINES: usize = 1000;

/// Why a line was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    TooLong,
    NotUtf8,
    /// A byte that is not printable ASCII, or spaces in the wrong place.
    Syntax(String),
    UnknownVerb(String),
    UnknownKey(String),
    DuplicateKey(String),
    MissingKey(String),
    /// A value that is malformed or out of its range.
    BadValue {
        key: String,
        why: String,
    },
    /// A HELLO or WELCOME of another protocol version.
    Version(u32),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::TooLong => write!(f, "a line longer than {MAX_LINE} bytes"),
            WireError::NotUtf8 => f.write_str("a line that is not text"),
            WireError::Syntax(why) => write!(f, "a malformed line: {why}"),
            WireError::UnknownVerb(verb) => write!(f, "an unknown message {verb}"),
            WireError::UnknownKey(key) => write!(f, "an unknown field {key}"),
            WireError::DuplicateKey(key) => write!(f, "the field {key} twice"),
            WireError::MissingKey(key) => write!(f, "no field {key}"),
            WireError::BadValue { key, why } => write!(f, "field {key}: {why}"),
            WireError::Version(version) => write!(
                f,
                "the peer speaks protocol version {version} and this one {PROTOCOL_VERSION}: \
                 run the same version of anyway-bench on both machines"
            ),
        }
    }
}

impl std::error::Error for WireError {}

type Result<T> = std::result::Result<T, WireError>;

fn bad(key: &str, why: impl Into<String>) -> WireError {
    WireError::BadValue {
        key: key.to_string(),
        why: why.into(),
    }
}

/// A line split into its verb and fields, before their meaning is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub verb: String,
    pub fields: Vec<(String, String)>,
}

fn is_value_byte(b: u8) -> bool {
    (0x21..=0x7e).contains(&b) && b != b'='
}

/// Splits one line, without its newline, into verb and fields.
pub fn split(bytes: &[u8]) -> Result<Line> {
    if bytes.len() >= MAX_LINE {
        return Err(WireError::TooLong);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| WireError::NotUtf8)?;
    if let Some(b) = text.bytes().find(|b| !(0x20..=0x7e).contains(b)) {
        return Err(WireError::Syntax(format!("byte 0x{b:02x}")));
    }
    let mut words = text.split(' ');
    let verb = words.next().unwrap_or_default();
    if verb.is_empty()
        || verb.len() > 16
        || !verb.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
    {
        return Err(WireError::Syntax("no verb in capitals at the start".into()));
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    for word in words {
        if fields.len() == MAX_FIELDS {
            return Err(WireError::Syntax("too many fields".into()));
        }
        let Some((key, value)) = word.split_once('=') else {
            return Err(WireError::Syntax(
                "a field without =, or a stray space".into(),
            ));
        };
        if key.is_empty()
            || key.len() > 24
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(WireError::Syntax(format!("a malformed key {key:?}")));
        }
        if value.is_empty() || !value.bytes().all(is_value_byte) {
            return Err(WireError::Syntax(format!("a malformed value for {key}")));
        }
        if fields.iter().any(|(k, _)| k == key) {
            return Err(WireError::DuplicateKey(key.to_string()));
        }
        fields.push((key.to_string(), value.to_string()));
    }
    Ok(Line {
        verb: verb.to_string(),
        fields,
    })
}

/// Text as a field value: letters, digits, `.` and `_` as they are, every
/// other byte as `%XX`, and the empty text as `-`.
pub fn encode_text(text: &str) -> String {
    if text.is_empty() {
        return "-".to_string();
    }
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The text a field value encodes: printable ASCII only, at most
/// [`MAX_TEXT`] bytes. `-` alone is the empty text.
pub fn decode_text(key: &str, value: &str) -> Result<String> {
    if value == "-" {
        return Ok(String::new());
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let hex = value
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                .ok_or_else(|| bad(key, "a malformed %-escape"))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| bad(key, "a bad escape"))?);
            i += 3;
        } else if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_') {
            out.push(b);
            i += 1;
        } else {
            return Err(bad(key, "a character text must escape"));
        }
    }
    if out.len() > MAX_TEXT {
        return Err(bad(key, "text too long"));
    }
    if !out.iter().all(|b| (0x20..=0x7e).contains(b)) {
        return Err(bad(key, "text that is not printable"));
    }
    Ok(String::from_utf8(out).expect("printable ASCII"))
}

/// Strict decimal: digits only, no sign, no leading zeros but for 0
/// itself, at most 20 digits.
fn digits(key: &str, value: &str) -> Result<u64> {
    let ok = !value.is_empty()
        && value.len() <= 20
        && value.bytes().all(|b| b.is_ascii_digit())
        && !(value.len() > 1 && value.starts_with('0'));
    if !ok {
        return Err(bad(key, "not a plain decimal number"));
    }
    value.parse().map_err(|_| bad(key, "too large"))
}

/// The fields of one line, taken by name; any left over is an error.
pub struct Fields {
    verb: String,
    items: Vec<(String, String)>,
    used: Vec<bool>,
}

impl Fields {
    pub fn new(line: Line) -> Fields {
        let used = vec![false; line.fields.len()];
        Fields {
            verb: line.verb,
            items: line.fields,
            used,
        }
    }

    pub fn verb(&self) -> &str {
        &self.verb
    }

    /// The raw value of `key`, if given.
    pub fn raw(&mut self, key: &str) -> Option<String> {
        let at = self.items.iter().position(|(k, _)| k == key)?;
        self.used[at] = true;
        Some(self.items[at].1.clone())
    }

    fn required(&mut self, key: &str) -> Result<String> {
        self.raw(key)
            .ok_or_else(|| WireError::MissingKey(key.to_string()))
    }

    pub fn u64(&mut self, key: &str) -> Result<u64> {
        let value = self.required(key)?;
        digits(key, &value)
    }

    pub fn ranged(&mut self, key: &str, low: u64, high: u64) -> Result<u64> {
        let value = self.u64(key)?;
        if value < low || value > high {
            return Err(bad(key, format!("{value} is outside {low} to {high}")));
        }
        Ok(value)
    }

    pub fn u32(&mut self, key: &str) -> Result<u32> {
        Ok(self.ranged(key, 0, u32::MAX as u64)? as u32)
    }

    pub fn i64(&mut self, key: &str) -> Result<i64> {
        let value = self.required(key)?;
        parse_i64(key, &value)
    }

    /// `-` for none, else an i64.
    pub fn opt_i64(&mut self, key: &str) -> Result<Option<i64>> {
        match self.required(key)?.as_str() {
            "-" => Ok(None),
            value => parse_i64(key, value).map(Some),
        }
    }

    /// `-` for none, else a u64.
    pub fn opt_u64(&mut self, key: &str) -> Result<Option<u64>> {
        match self.required(key)?.as_str() {
            "-" => Ok(None),
            value => digits(key, value).map(Some),
        }
    }

    /// `-` for none, else a u32.
    pub fn opt_u32(&mut self, key: &str) -> Result<Option<u32>> {
        match self.opt_u64(key)? {
            Some(v) if v > u32::MAX as u64 => Err(bad(key, "too large")),
            v => Ok(v.map(|v| v as u32)),
        }
    }

    /// `new` when a value came under it, else `old`: for a key renamed.
    pub fn either<'a>(&self, new: &'a str, old: &'a str) -> &'a str {
        if self.items.iter().any(|(key, _)| key == new) {
            new
        } else {
            old
        }
    }

    pub fn flag(&mut self, key: &str) -> Result<bool> {
        match self.required(key)?.as_str() {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err(bad(key, "not 0 or 1")),
        }
    }

    pub fn text(&mut self, key: &str) -> Result<String> {
        let value = self.required(key)?;
        decode_text(key, &value)
    }

    pub fn opt_text(&mut self, key: &str) -> Result<Option<String>> {
        match self.raw(key) {
            None => Ok(None),
            Some(value) => decode_text(key, &value).map(Some),
        }
    }

    /// A lower-case word from `allowed`.
    pub fn word(&mut self, key: &str, allowed: &[&str]) -> Result<String> {
        let value = self.required(key)?;
        if allowed.contains(&value.as_str()) {
            Ok(value)
        } else {
            Err(bad(key, format!("not one of {}", allowed.join(", "))))
        }
    }

    /// A group a sender of this tool picks ([`is_send_group`]), the only
    /// groups it sends to or joins.
    pub fn group(&mut self, key: &str) -> Result<Ipv4Addr> {
        let value = self.required(key)?;
        let address = parse_address(key, &value)?;
        if !is_send_group(address) {
            return Err(bad(
                key,
                format!("{address} is not in 239.69.192.1 to 239.69.254.254"),
            ));
        }
        Ok(address)
    }

    /// Groups a side heard announced: up to [`HEARD_PER_LINE`], each in
    /// 239.0.0.0/8.
    pub fn heard(&mut self, key: &str) -> Result<Vec<Ipv4Addr>> {
        let groups = self.list(key, HEARD_PER_LINE, |item| parse_address(key, item).ok())?;
        if let Some(bad_group) = groups.iter().find(|g| !crate::heard::is_heard_group(**g)) {
            return Err(bad(key, format!("{bad_group} is not in 239.0.0.0/8")));
        }
        Ok(groups)
    }

    pub fn seed(&mut self, key: &str) -> Result<u64> {
        let value = self.required(key)?;
        if value.len() != 16 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad(key, "not 16 hex digits"));
        }
        u64::from_str_radix(&value, 16).map_err(|_| bad(key, "not hex"))
    }

    /// A list of up to `most` items, comma separated, each parsed by
    /// `item`; `-` is the empty list.
    pub fn list<T>(
        &mut self,
        key: &str,
        most: usize,
        item: impl Fn(&str) -> Option<T>,
    ) -> Result<Vec<T>> {
        let value = self.required(key)?;
        if value == "-" {
            return Ok(Vec::new());
        }
        let parts: Vec<&str> = value.split(',').collect();
        if parts.len() > most {
            return Err(bad(key, format!("more than {most} items")));
        }
        parts
            .into_iter()
            .map(|part| item(part).ok_or_else(|| bad(key, "a malformed item")))
            .collect()
    }

    /// Every field has been read: one that was not is unknown.
    pub fn done(self) -> Result<()> {
        match self.used.iter().position(|used| !used) {
            Some(at) => Err(WireError::UnknownKey(self.items[at].0.clone())),
            None => Ok(()),
        }
    }
}

fn parse_i64(key: &str, value: &str) -> Result<i64> {
    let (negative, magnitude) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let magnitude = digits(key, magnitude)?;
    if negative && magnitude == 0 {
        return Err(bad(key, "-0"));
    }
    let limit = if negative {
        i64::MAX as u64 + 1
    } else {
        i64::MAX as u64
    };
    if magnitude > limit {
        return Err(bad(key, "out of range"));
    }
    Ok(if negative {
        (magnitude as i64).wrapping_neg()
    } else {
        magnitude as i64
    })
}

/// A dotted quad, strictly: four decimal numbers 0 to 255.
fn parse_address(key: &str, value: &str) -> Result<Ipv4Addr> {
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 4 {
        return Err(bad(key, "not an IPv4 address"));
    }
    let mut octets = [0u8; 4];
    for (octet, part) in octets.iter_mut().zip(parts) {
        let n = digits(key, part).map_err(|_| bad(key, "not an IPv4 address"))?;
        *octet = u8::try_from(n).map_err(|_| bad(key, "not an IPv4 address"))?;
    }
    Ok(Ipv4Addr::from(octets))
}

/// Whether `address` is a group this tool's senders pick: 239.69.X.Y,
/// X from 192 to 254, Y from 1 to 254.
pub fn is_send_group(address: Ipv4Addr) -> bool {
    let [a, b, c, d] = address.octets();
    a == 239 && b == 69 && (192..=254).contains(&c) && (1..=254).contains(&d)
}

/// Writes a line: the verb and the fields, which must already be valid
/// values (numbers, words, or [`encode_text`]'s output).
pub fn line(verb: &str, fields: &[(&str, String)]) -> String {
    let mut out = verb.to_string();
    for (key, value) in fields {
        debug_assert!(
            !value.is_empty() && value.bytes().all(is_value_byte),
            "{key}={value}"
        );
        out.push(' ');
        out.push_str(key);
        out.push('=');
        out.push_str(value);
    }
    out
}

/// `-` for none.
pub fn opt<T: fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_string(), |v| v.to_string())
}

/// A comma-separated list, `-` when empty.
pub fn list<T>(items: &[T], each: impl Fn(&T) -> String) -> String {
    if items.is_empty() {
        return "-".to_string();
    }
    items.iter().map(each).collect::<Vec<_>>().join(",")
}

/// The kind of link of the interface, as [`anyway_stream::net::LinkKind`] says.
pub const LINK_WORDS: [&str; 4] = ["wired", "wireless", "absent", "unknown"];

/// What one side says of itself in HELLO and WELCOME.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    pub os: String,
    pub crate_version: String,
    /// One of [`LINK_WORDS`].
    pub link: String,
    /// Whether it was started with `--allow-serve`.
    pub serve: bool,
}

impl Side {
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("os", encode_text(&self.os)),
            ("crate", encode_text(&self.crate_version)),
            ("link", self.link.clone()),
            ("serve", (self.serve as u8).to_string()),
        ]
    }

    fn read(fields: &mut Fields) -> Result<Side> {
        Ok(Side {
            os: fields.text("os")?,
            crate_version: fields.text("crate")?,
            link: fields.word("link", &LINK_WORDS)?,
            serve: fields.flag("serve")?,
        })
    }
}

/// What a listener allows a session, as it says in WELCOME: set on its
/// own command line, never by the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The longest stream, in seconds.
    pub stream_s: u32,
    /// The longest session, from its connection, in seconds.
    pub session_s: u64,
}

/// What the runner may ask of the listener: nothing else exists. Each
/// stream request is bounded (channels 1 to [`MAX_CHANNELS`], seconds 1
/// to [`MAX_STREAM_SECONDS`], and the listener's own lower limits, an id
/// 1 to [`MAX_STREAM_ID`], a group the runner picked in 239.69.192.1 to
/// 239.69.254.254; the port is fixed and not asked).
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Hello {
        version: u32,
        side: Side,
        token: Option<String>,
    },
    /// The listener's PTP state; the first one starts its PTP clock.
    Ptp,
    /// The listener's PTP time now, against the runner's `t1`.
    Time {
        t1: i64,
    },
    /// Receive and check a stream the runner sends.
    Recv {
        id: u32,
        group: Ipv4Addr,
        channels: u16,
        seed: u64,
        seconds: u32,
    },
    /// The frames the runner sent of stream `id`: `first` to one before
    /// `end`, as RTP timestamps.
    RecvEnd {
        id: u32,
        first: u32,
        end: u32,
    },
    /// Get ready to send a stream to a group the listener picks.
    Send {
        id: u32,
        channels: u16,
        seconds: u32,
    },
    /// Start sending the stream got ready.
    Go {
        id: u32,
    },
    Status {
        id: u32,
    },
    Stop {
        id: u32,
    },
    /// One line of the final report, for the listener to print.
    Report {
        line: String,
    },
    ReportEnd,
    Bye {
        reason: String,
    },
    /// Groups the runner heard announced, for the listener never to send
    /// to: up to [`HEARD_PER_LINE`] a line, [`MAX_HEARD`] a session.
    Heard {
        groups: Vec<Ipv4Addr>,
    },
    /// The groups the listener heard, from the `from`th.
    HeardList {
        from: u32,
    },
    /// The PTP events of the listener's clock since last asked.
    Events,
}

/// What the listener answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Welcome {
        version: u32,
        side: Side,
        limits: Limits,
    },
    Refused {
        reason: String,
    },
    PtpState(PtpFigures),
    Time {
        t1: i64,
        t2: Option<i64>,
    },
    Ready {
        id: u32,
    },
    SendReady {
        id: u32,
        group: Ipv4Addr,
        seed: u64,
    },
    Ok,
    RecvStatus {
        id: u32,
        state: JobState,
        figures: Box<RecvFigures>,
    },
    SendStatus {
        id: u32,
        state: JobState,
        figures: SendFigures,
    },
    Error {
        reason: String,
    },
    /// The listener stopped (Ctrl-C, or its session limit) and is ending
    /// the session.
    Abort {
        reason: String,
    },
    Bye,
    /// Groups the listener heard, from where HEARD_LIST asked; `next` is
    /// where the rest begin, if there are more; and how long it has
    /// listened to SAP.
    Heard {
        groups: Vec<Ipv4Addr>,
        next: Option<u32>,
        listening_ms: u64,
    },
    Events(EventFigures),
}

/// Where a stream job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    /// Finished as planned: the figures are final.
    Done,
    /// Ended early (stopped, or no end was told in time): the figures are
    /// what was measured.
    Stopped,
}

impl JobState {
    const WORDS: [&'static str; 3] = ["running", "done", "stopped"];

    fn word(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Stopped => "stopped",
        }
    }

    fn from_word(word: &str) -> JobState {
        match word {
            "done" => JobState::Done,
            "stopped" => JobState::Stopped,
            _ => JobState::Running,
        }
    }
}

fn id(fields: &mut Fields) -> Result<u32> {
    Ok(fields.ranged("id", 1, MAX_STREAM_ID as u64)? as u32)
}

fn channels(fields: &mut Fields) -> Result<u16> {
    Ok(fields.ranged("channels", 1, MAX_CHANNELS as u64)? as u16)
}

fn seconds(fields: &mut Fields) -> Result<u32> {
    Ok(fields.ranged("seconds", 1, MAX_STREAM_SECONDS as u64)? as u32)
}

/// The version a HELLO or WELCOME carries, read before anything else, so
/// that a peer of another version is told so rather than that its fields
/// are unknown.
fn version(fields: &mut Fields) -> Result<u32> {
    let version = fields.u32("version")?;
    if version != PROTOCOL_VERSION {
        return Err(WireError::Version(version));
    }
    Ok(version)
}

impl Request {
    pub fn parse(bytes: &[u8]) -> Result<Request> {
        let mut f = Fields::new(split(bytes)?);
        let request = match f.verb() {
            "HELLO" => {
                let version = version(&mut f)?;
                let side = Side::read(&mut f)?;
                let token = f.opt_text("token")?;
                if token.as_ref().is_some_and(|t| t.len() > MAX_TOKEN) {
                    return Err(bad("token", "too long"));
                }
                Request::Hello {
                    version,
                    side,
                    token,
                }
            }
            "PTP" => Request::Ptp,
            "TIME" => Request::Time { t1: f.i64("t1")? },
            "RECV" => Request::Recv {
                id: id(&mut f)?,
                group: f.group("group")?,
                channels: channels(&mut f)?,
                seed: f.seed("seed")?,
                seconds: seconds(&mut f)?,
            },
            "RECV_END" => Request::RecvEnd {
                id: id(&mut f)?,
                first: f.u32("first")?,
                end: f.u32("end")?,
            },
            "SEND" => Request::Send {
                id: id(&mut f)?,
                channels: channels(&mut f)?,
                seconds: seconds(&mut f)?,
            },
            "GO" => Request::Go { id: id(&mut f)? },
            "STATUS" => Request::Status { id: id(&mut f)? },
            "STOP" => Request::Stop { id: id(&mut f)? },
            "REPORT" => Request::Report {
                line: f.text("line")?,
            },
            "REPORT_END" => Request::ReportEnd,
            "BYE" => Request::Bye {
                reason: f.text("reason")?,
            },
            "HEARD" => Request::Heard {
                groups: f.heard("groups")?,
            },
            "HEARD_LIST" => Request::HeardList {
                from: f.ranged("from", 0, MAX_HEARD as u64)? as u32,
            },
            "EVENTS" => Request::Events,
            other => return Err(WireError::UnknownVerb(other.to_string())),
        };
        f.done()?;
        Ok(request)
    }

    pub fn to_line(&self) -> String {
        match self {
            Request::Hello {
                version,
                side,
                token,
            } => {
                let mut fields = vec![("version", version.to_string())];
                fields.extend(side.fields());
                if let Some(token) = token {
                    fields.push(("token", encode_text(token)));
                }
                line("HELLO", &fields)
            }
            Request::Ptp => line("PTP", &[]),
            Request::Time { t1 } => line("TIME", &[("t1", t1.to_string())]),
            Request::Recv {
                id,
                group,
                channels,
                seed,
                seconds,
            } => line(
                "RECV",
                &[
                    ("id", id.to_string()),
                    ("group", group.to_string()),
                    ("channels", channels.to_string()),
                    ("seed", format!("{seed:016x}")),
                    ("seconds", seconds.to_string()),
                ],
            ),
            Request::RecvEnd { id, first, end } => line(
                "RECV_END",
                &[
                    ("id", id.to_string()),
                    ("first", first.to_string()),
                    ("end", end.to_string()),
                ],
            ),
            Request::Send {
                id,
                channels,
                seconds,
            } => line(
                "SEND",
                &[
                    ("id", id.to_string()),
                    ("channels", channels.to_string()),
                    ("seconds", seconds.to_string()),
                ],
            ),
            Request::Go { id } => line("GO", &[("id", id.to_string())]),
            Request::Status { id } => line("STATUS", &[("id", id.to_string())]),
            Request::Stop { id } => line("STOP", &[("id", id.to_string())]),
            Request::Report { line: text } => line("REPORT", &[("line", encode_text(text))]),
            Request::ReportEnd => line("REPORT_END", &[]),
            Request::Bye { reason } => line("BYE", &[("reason", encode_text(reason))]),
            Request::Heard { groups } => {
                line("HEARD", &[("groups", list(groups, |g| g.to_string()))])
            }
            Request::HeardList { from } => line("HEARD_LIST", &[("from", from.to_string())]),
            Request::Events => line("EVENTS", &[]),
        }
    }
}

impl Reply {
    pub fn parse(bytes: &[u8]) -> Result<Reply> {
        let mut f = Fields::new(split(bytes)?);
        let reply = match f.verb() {
            "WELCOME" => Reply::Welcome {
                version: version(&mut f)?,
                side: Side::read(&mut f)?,
                limits: Limits {
                    stream_s: f.ranged("max_stream_s", 1, MAX_STREAM_SECONDS as u64)? as u32,
                    session_s: f.ranged("max_session_s", 60, MAX_SESSION_MINUTES as u64 * 60)?,
                },
            },
            "REFUSED" => Reply::Refused {
                reason: f.text("reason")?,
            },
            "PTP_STATE" => Reply::PtpState(PtpFigures::read(&mut f)?),
            "TIME" => Reply::Time {
                t1: f.i64("t1")?,
                t2: f.opt_i64("t2")?,
            },
            "READY" => Reply::Ready { id: id(&mut f)? },
            "SEND_READY" => Reply::SendReady {
                id: id(&mut f)?,
                group: f.group("group")?,
                seed: f.seed("seed")?,
            },
            "OK" => Reply::Ok,
            "RECV_STATUS" => Reply::RecvStatus {
                id: id(&mut f)?,
                state: JobState::from_word(&f.word("state", &JobState::WORDS)?),
                figures: Box::new(RecvFigures::read(&mut f)?),
            },
            "SEND_STATUS" => Reply::SendStatus {
                id: id(&mut f)?,
                state: JobState::from_word(&f.word("state", &JobState::WORDS)?),
                figures: SendFigures::read(&mut f)?,
            },
            "ERROR" => Reply::Error {
                reason: f.text("reason")?,
            },
            "ABORT" => Reply::Abort {
                reason: f.text("reason")?,
            },
            "BYE" => Reply::Bye,
            "HEARD" => Reply::Heard {
                groups: f.heard("groups")?,
                next: match f.opt_u64("next")? {
                    Some(n) if n > MAX_HEARD as u64 => return Err(bad("next", "too large")),
                    n => n.map(|n| n as u32),
                },
                listening_ms: f.u64("listening_ms")?,
            },
            "EVENTS" => Reply::Events(EventFigures::read(&mut f)?),
            other => return Err(WireError::UnknownVerb(other.to_string())),
        };
        f.done()?;
        Ok(reply)
    }

    pub fn to_line(&self) -> String {
        match self {
            Reply::Welcome {
                version,
                side,
                limits,
            } => {
                let mut fields = vec![("version", version.to_string())];
                fields.extend(side.fields());
                fields.push(("max_stream_s", limits.stream_s.to_string()));
                fields.push(("max_session_s", limits.session_s.to_string()));
                line("WELCOME", &fields)
            }
            Reply::Refused { reason } => line("REFUSED", &[("reason", encode_text(reason))]),
            Reply::PtpState(figures) => line("PTP_STATE", &figures.fields()),
            Reply::Time { t1, t2 } => line("TIME", &[("t1", t1.to_string()), ("t2", opt(*t2))]),
            Reply::Ready { id } => line("READY", &[("id", id.to_string())]),
            Reply::SendReady { id, group, seed } => line(
                "SEND_READY",
                &[
                    ("id", id.to_string()),
                    ("group", group.to_string()),
                    ("seed", format!("{seed:016x}")),
                ],
            ),
            Reply::Ok => line("OK", &[]),
            Reply::RecvStatus { id, state, figures } => {
                let mut fields = vec![("id", id.to_string()), ("state", state.word().into())];
                fields.extend(figures.fields());
                line("RECV_STATUS", &fields)
            }
            Reply::SendStatus { id, state, figures } => {
                let mut fields = vec![("id", id.to_string()), ("state", state.word().into())];
                fields.extend(figures.fields());
                line("SEND_STATUS", &fields)
            }
            Reply::Error { reason } => line("ERROR", &[("reason", encode_text(reason))]),
            Reply::Abort { reason } => line("ABORT", &[("reason", encode_text(reason))]),
            Reply::Bye => line("BYE", &[]),
            Reply::Heard {
                groups,
                next,
                listening_ms,
            } => line(
                "HEARD",
                &[
                    ("groups", list(groups, |g| g.to_string())),
                    ("next", opt(*next)),
                    ("listening_ms", listening_ms.to_string()),
                ],
            ),
            Reply::Events(figures) => line("EVENTS", &figures.fields()),
        }
    }
}

/// Whether two tokens are the same, taking the same time whatever their
/// contents (it depends on the longer one's length only).
pub fn tokens_match(given: &[u8], expected: &[u8]) -> bool {
    let length = given.len().max(expected.len());
    let mut differ = (given.len() != expected.len()) as u8;
    for i in 0..length {
        let a = given.get(i).copied().unwrap_or(0);
        let b = expected.get(i).copied().unwrap_or(0);
        differ |= a ^ b;
    }
    std::hint::black_box(differ) == 0
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn side() -> Side {
        Side {
            os: "linux x86_64".into(),
            crate_version: "0.1.0-alpha.4".into(),
            link: "wired".into(),
            serve: false,
        }
    }

    fn every_request() -> Vec<Request> {
        vec![
            Request::Hello {
                version: PROTOCOL_VERSION,
                side: side(),
                token: Some("s3cret token!".into()),
            },
            Request::Hello {
                version: PROTOCOL_VERSION,
                side: side(),
                token: None,
            },
            Request::Ptp,
            Request::Time {
                t1: 1_797_000_000_000_000_123,
            },
            Request::Time { t1: -5 },
            Request::Recv {
                id: 3,
                group: Ipv4Addr::new(239, 69, 201, 7),
                channels: 8,
                seed: 0x00ab_cdef_0123_4567,
                seconds: 86_400,
            },
            Request::RecvEnd {
                id: 3,
                first: u32::MAX - 47,
                end: 1_000,
            },
            Request::Send {
                id: 64,
                channels: 1,
                seconds: 1,
            },
            Request::Go { id: 4 },
            Request::Status { id: 4 },
            Request::Stop { id: 4 },
            Request::Report {
                line: "stream A->B: PASS (0 wrong, 0 missing) = 100% ".into(),
            },
            Request::Report {
                line: String::new(),
            },
            Request::ReportEnd,
            Request::Bye {
                reason: "interrupted".into(),
            },
            Request::Heard { groups: vec![] },
            Request::Heard {
                groups: (0..HEARD_PER_LINE as u32)
                    .map(|n| Ipv4Addr::from(0xefff_ff00 | n))
                    .collect(),
            },
            Request::HeardList { from: 0 },
            Request::HeardList {
                from: MAX_HEARD as u32,
            },
            Request::Events,
        ]
    }

    /// Every request and reply, changed in one to four places from a
    /// fixed seed (a byte set, dropped, put in or repeated, the line cut),
    /// 2000 times each: read or refused with a reason, never a panic.
    /// (The made ones are in [`hostile_lines`].)
    #[test]
    fn random_changes_to_every_line_are_read_or_refused() {
        let mut seed: u64 = 0x5eed_0b0c;
        let mut next = move || {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            seed.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let lines: Vec<String> = every_request()
            .iter()
            .map(Request::to_line)
            .chain(every_reply().iter().map(Reply::to_line))
            .collect();
        for line in &lines {
            let valid = line.as_bytes();
            for cut in 0..=valid.len() {
                let _ = Request::parse(&valid[..cut]);
                let _ = Reply::parse(&valid[..cut]);
            }
            for _ in 0..2_000 {
                let mut bytes = valid.to_vec();
                for _ in 0..1 + next() % 4 {
                    let at = (next() as usize) % (bytes.len() + 1);
                    match next() % 6 {
                        0 if at < bytes.len() => bytes[at] = next() as u8,
                        1 if at < bytes.len() => {
                            bytes.remove(at);
                        }
                        2 => bytes.insert(at, b" =%-\n0"[(next() % 6) as usize]),
                        3 => bytes.truncate(at),
                        4 if at < bytes.len() => {
                            let stretch = bytes[at..].to_vec();
                            bytes.extend_from_slice(&stretch);
                        }
                        _ => bytes.insert(at, b'9'),
                    }
                }
                if let Ok(request) = Request::parse(&bytes) {
                    assert!(request.to_line().len() < MAX_LINE + bytes.len());
                }
                if let Ok(reply) = Reply::parse(&bytes) {
                    assert!(reply.to_line().len() < MAX_LINE + bytes.len());
                }
            }
        }
    }

    #[test]
    fn every_request_round_trips() {
        for request in every_request() {
            let line = request.to_line();
            assert!(line.len() < MAX_LINE);
            assert_eq!(Request::parse(line.as_bytes()), Ok(request), "{line}");
        }
    }

    fn every_reply() -> Vec<Reply> {
        vec![
            Reply::Welcome {
                version: PROTOCOL_VERSION,
                side: side(),
                limits: Limits {
                    stream_s: 900,
                    session_s: 3_600,
                },
            },
            Reply::Refused {
                reason: "a token is needed".into(),
            },
            Reply::PtpState(PtpFigures::example()),
            Reply::PtpState(PtpFigures {
                role: "listening".into(),
                ..PtpFigures::default()
            }),
            Reply::Time { t1: 7, t2: Some(9) },
            Reply::Time { t1: 7, t2: None },
            Reply::Ready { id: 1 },
            Reply::SendReady {
                id: 2,
                group: Ipv4Addr::new(239, 69, 254, 254),
                seed: u64::MAX,
            },
            Reply::Heard {
                groups: vec![Ipv4Addr::new(239, 69, 1, 1), Ipv4Addr::new(239, 255, 0, 1)],
                next: Some(2),
                listening_ms: 35_000,
            },
            Reply::Heard {
                groups: vec![],
                next: None,
                listening_ms: 0,
            },
            Reply::Events(EventFigures::example()),
            Reply::Events(EventFigures::default()),
            Reply::Ok,
            Reply::RecvStatus {
                id: 1,
                state: JobState::Done,
                figures: Box::new(RecvFigures::example()),
            },
            Reply::RecvStatus {
                id: 1,
                state: JobState::Running,
                figures: Box::default(),
            },
            Reply::SendStatus {
                id: 2,
                state: JobState::Stopped,
                figures: SendFigures::example(),
            },
            Reply::Error {
                reason: "no PTP lock".into(),
            },
            Reply::Abort {
                reason: "interrupted".into(),
            },
            Reply::Bye,
        ]
    }

    #[test]
    fn every_reply_round_trips() {
        for reply in every_reply() {
            let line = reply.to_line();
            assert!(line.len() < MAX_LINE, "{} bytes: {line}", line.len());
            assert_eq!(Reply::parse(line.as_bytes()), Ok(reply), "{line}");
        }
    }

    #[test]
    fn text_round_trips_and_stays_a_value() {
        for text in ["", "a b=c%d", "µs is not ascii", "x\ny", "-", "%41"] {
            let value = encode_text(text);
            assert!(value.bytes().all(is_value_byte), "{value}");
            match decode_text("k", &value) {
                Ok(back) => assert_eq!(back, text),
                // Only text that is not printable ASCII is refused back.
                Err(_) => assert!(!text.bytes().all(|b| (0x20..=0x7e).contains(&b)), "{text}"),
            }
        }
    }

    /// Hostile and malformed lines: each is refused with an error, never
    /// a panic. (The listener ends the session on any of them: see
    /// `listen.rs`, whose own tests run these through a session.)
    pub(crate) fn hostile_lines() -> Vec<Vec<u8>> {
        let mut lines: Vec<Vec<u8>> = vec![
            vec![b'A'; MAX_LINE],
            vec![b'A'; MAX_LINE * 4],
            b"HELLO version=5 os=\xff\xfe crate=x link=wired serve=0".to_vec(),
            "HELLO version=5 os=caf\u{e9} crate=x link=wired serve=0"
                .as_bytes()
                .to_vec(),
            b"".to_vec(),
            b" PTP".to_vec(),
            b"PTP ".to_vec(),
            b"STATUS  id=1".to_vec(),
            b"STATUS id=1\r".to_vec(),
            b"STATUS\tid=1".to_vec(),
            b"STATUS id=1\0".to_vec(),
            b"status id=1".to_vec(),
            b"RUN cmd=/bin/sh".to_vec(),
            b"READ path=/etc/passwd".to_vec(),
            b"STATUS id".to_vec(),
            b"STATUS id=".to_vec(),
            b"STATUS id=1 id=2".to_vec(),
            b"STATUS id=1 extra=2".to_vec(),
            b"STATUS".to_vec(),
            b"STATUS id=0".to_vec(),
            b"STATUS id=65".to_vec(),
            b"STATUS id=+1".to_vec(),
            b"STATUS id=01".to_vec(),
            b"STATUS id=-1".to_vec(),
            b"STATUS id=99999999999999999999999".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdef seconds=0".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdef seconds=86401".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdef seconds=1e3".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=0 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=9 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.70.200.1 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=224.0.1.129 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=192.0.2.10 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.256.1 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.1 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.069.1.1 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=2 seed=12345 seconds=5".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdeg seconds=5".to_vec(),
            b"RECV id=1 group=239.69.200.1 channels=2 seed=0123456789abcdef seconds=5 port=1"
                .to_vec(),
            b"SEND id=1 channels=2 seconds=5 group=239.69.1.1".to_vec(),
            b"SEND id=1 channels=2 seconds=5 dest=192.0.2.1".to_vec(),
            b"HELLO version=6 os=x crate=x link=wired serve=0".to_vec(),
            b"HELLO version=0 os=x crate=x link=wired serve=0".to_vec(),
            b"HELLO os=x crate=x link=wired serve=0".to_vec(),
            b"HELLO version=5 os=x crate=x link=fibre serve=0".to_vec(),
            b"HELLO version=5 os=x crate=x link=wired serve=2".to_vec(),
            b"HELLO version=5 os=x%zz crate=x link=wired serve=0".to_vec(),
            b"HELLO version=5 os=x%0A crate=x link=wired serve=0".to_vec(),
            // Escapes a peer could have the terminal act on: ESC, 8-bit
            // CSI, OSC 52, a carriage return, a bidirectional override.
            // Text on the wire is printable ASCII only.
            b"HELLO version=5 os=x%1B%5B2J crate=x link=wired serve=0".to_vec(),
            b"HELLO version=5 os=x%C2%9B crate=x link=wired serve=0".to_vec(),
            b"BYE reason=x%1B%5D52%3Bc%3BeA%3D%3D%07".to_vec(),
            b"BYE reason=x%0D".to_vec(),
            b"BYE reason=x%E2%80%AE".to_vec(),
            b"BYE reason=x\x1b[2J".to_vec(),
            b"HELLO version=5 os=x crate=x link=wired serve=0 grandmaster=1".to_vec(),
            b"TIME t1=-0".to_vec(),
            b"TIME t1=9223372036854775808".to_vec(),
            b"TIME t1=1.5".to_vec(),
            b"RECV_END id=1 first=4294967296 end=1".to_vec(),
            b"REPORT line=a b".to_vec(),
            b"BYE reason=a=b".to_vec(),
            // Groups outside what a sender picks, 239.69.192.1 to
            // 239.69.254.254.
            b"RECV id=1 group=239.69.1.1 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.191.200 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.255.1 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.200.0 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            b"RECV id=1 group=239.69.200.255 channels=2 seed=0123456789abcdef seconds=5".to_vec(),
            // What a peer says it heard: groups in 239.0.0.0/8 only, at most
            // 32 a line.
            b"HEARD groups=224.0.1.129".to_vec(),
            b"HEARD groups=192.0.2.1".to_vec(),
            b"HEARD groups=239.69.1.1,,239.69.1.2".to_vec(),
            b"HEARD groups=239.69.1".to_vec(),
            b"HEARD".to_vec(),
            b"HEARD_LIST from=257".to_vec(),
            b"HEARD_LIST from=-1".to_vec(),
            b"EVENTS all=1".to_vec(),
        ];
        let too_many = format!(
            "HEARD groups={}",
            (0..=HEARD_PER_LINE)
                .map(|n| format!("239.1.1.{n}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        lines.push(too_many.into_bytes());
        let token = format!(
            "HELLO version=5 os=x crate=x link=wired serve=0 token={}",
            "a".repeat(MAX_TOKEN + 1)
        );
        lines.push(token.into_bytes());
        let long_text = format!("REPORT line={}", "a".repeat(MAX_TEXT + 1));
        lines.push(long_text.into_bytes());
        let many = format!(
            "PTP{}",
            (0..=MAX_FIELDS)
                .map(|n| format!(" k{n}=1"))
                .collect::<String>()
        );
        lines.push(many.into_bytes());
        lines
    }

    #[test]
    fn hostile_lines_are_refused_without_a_panic() {
        let lines = hostile_lines();
        assert!(lines.len() >= 30, "{}", lines.len());
        for bytes in lines {
            let shown = String::from_utf8_lossy(&bytes[..bytes.len().min(80)]).into_owned();
            assert!(Request::parse(&bytes).is_err(), "taken: {shown}");
        }
    }

    #[test]
    fn a_ptp_state_without_the_receiver_figures_is_refused() {
        let line = Reply::PtpState(PtpFigures::example()).to_line();
        assert!(Reply::parse(line.as_bytes()).is_ok(), "{line}");
        let old: Vec<&str> = line
            .split(' ')
            .filter(|field| !field.starts_with("rx") && !field.starts_with("sync_count="))
            .collect();
        let old = old.join(" ");
        assert!(Reply::parse(old.as_bytes()).is_err(), "{old}");
    }

    #[test]
    fn a_peer_of_version_4_is_refused_by_name() {
        let error = Request::parse(b"HELLO version=4 os=x crate=x link=wired serve=0").unwrap_err();
        assert_eq!(error, WireError::Version(4));
    }

    #[test]
    fn another_version_is_named_as_such() {
        let error = Request::parse(b"HELLO version=1 os=x crate=x link=wired serve=0").unwrap_err();
        assert_eq!(error, WireError::Version(1));
        assert!(error.to_string().contains("same version"), "{error}");
        let error = Reply::parse(b"WELCOME version=6").unwrap_err();
        assert_eq!(error, WireError::Version(6));
    }

    #[test]
    fn tokens_are_compared_whole() {
        assert!(tokens_match(b"abc", b"abc"));
        assert!(!tokens_match(b"abd", b"abc"));
        assert!(!tokens_match(b"ab", b"abc"));
        assert!(!tokens_match(b"abc\0", b"abc"));
        assert!(!tokens_match(b"", b"abc"));
        assert!(tokens_match(b"", b""));
    }

    #[test]
    fn only_the_groups_a_sender_picks_are_taken() {
        assert!(is_send_group(Ipv4Addr::new(239, 69, 192, 1)));
        assert!(is_send_group(Ipv4Addr::new(239, 69, 254, 254)));
        assert!(!is_send_group(Ipv4Addr::new(239, 69, 191, 1)));
        assert!(!is_send_group(Ipv4Addr::new(239, 69, 255, 1)));
        assert!(!is_send_group(Ipv4Addr::new(239, 69, 200, 0)));
        assert!(!is_send_group(Ipv4Addr::new(239, 69, 200, 255)));
        assert!(!is_send_group(Ipv4Addr::new(239, 68, 200, 1)));
        assert!(!is_send_group(Ipv4Addr::new(192, 0, 2, 1)));
    }
}
