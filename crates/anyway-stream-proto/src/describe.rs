// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The describe server's requests and answers, with no I/O: bytes in,
//! bytes out.
//!
//! Only `core` and `alloc` are used, so it builds for a target with no
//! standard library (BACKLOG F42). It was written in `anyway-stream`'s
//! `describe_server` and moved here; that module still re-exports it as
//! `describe_server::protocol`, the same items.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

/// The most bytes a request head may take, its final empty line included.
pub const MAX_HEAD: usize = 4096;
/// The most header lines a request may have.
pub const MAX_HEADERS: usize = 32;

/// The protocol of a request, from the end of its request line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Protocol {
    /// `HTTP/1.0`.
    Http10,
    /// `HTTP/1.1`.
    Http11,
    /// `RTSP/1.0` (RFC 2326).
    Rtsp10,
}

impl Protocol {
    fn is_rtsp(self) -> bool {
        self == Protocol::Rtsp10
    }
}

/// A request head as read.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Request<'a> {
    /// The method, such as `GET` or `DESCRIBE`, as sent (case kept).
    pub method: &'a str,
    /// The request target: a path for HTTP, a URL or a path for RTSP.
    pub target: &'a str,
    /// The protocol and its version.
    pub protocol: Protocol,
    /// The header lines, names and values trimmed, in order.
    pub headers: Vec<(&'a str, &'a str)>,
}

impl Request<'_> {
    /// The value of the first header of this name, whatever its case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| *value)
    }
}

/// Why a request could not be read. Each has an answer
/// ([`refusal`]); the connection is closed after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BadRequest {
    /// Not a request line this server reads (so not known to be RTSP:
    /// answered as HTTP).
    Malformed,
    /// The head is longer than [`MAX_HEAD`] (answered as HTTP: the
    /// request line may not have come whole).
    TooLarge,
    /// A request line that parsed, then a header line that did not (a
    /// folded line, no colon, a bad name or `Content-Length`): 400.
    BadHeader {
        /// Whether the request was RTSP.
        rtsp: bool,
    },
    /// More than [`MAX_HEADERS`] header lines: 431.
    TooManyHeaders {
        /// Whether the request was RTSP.
        rtsp: bool,
    },
    /// A protocol of a family this server speaks, at a version it does not
    /// (`HTTP/2.0`, `RTSP/2.0`): answered with 505 in that family.
    Version {
        /// Whether the request was RTSP.
        rtsp: bool,
    },
    /// The request has a body (a `Content-Length` other than 0, or a
    /// `Transfer-Encoding`): no method this server answers takes one.
    Body {
        /// Whether the request was RTSP.
        rtsp: bool,
    },
}

/// Reads a request head from the start of `buf`. Returns it with the
/// number of bytes it took, or `None` if more bytes are needed. A head
/// longer than [`MAX_HEAD`] is refused as soon as that many bytes have
/// come without its end. Empty lines before the request line are passed
/// over (RFC 9112 2.2), counted in [`MAX_HEAD`] too.
pub fn parse_head(buf: &[u8]) -> Result<Option<(Request<'_>, usize)>, BadRequest> {
    let window = &buf[..buf.len().min(MAX_HEAD)];
    let mut skip = 0;
    while window[skip..].starts_with(b"\r\n") {
        skip += 2;
    }
    let found = window[skip..].windows(4).position(|w| w == b"\r\n\r\n");
    let Some(head_end) = found.map(|at| at + skip) else {
        return if buf.len() >= MAX_HEAD {
            Err(BadRequest::TooLarge)
        } else {
            Ok(None)
        };
    };
    let head = core::str::from_utf8(&buf[skip..head_end]).map_err(|_| BadRequest::Malformed)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(BadRequest::Malformed);
    };
    let token = |c: char| c.is_ascii_alphabetic() || c == '-' || c == '_';
    if method.is_empty() || !method.chars().all(token) || target.is_empty() {
        return Err(BadRequest::Malformed);
    }
    if !target.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(BadRequest::Malformed);
    }
    let protocol = match version {
        "HTTP/1.1" => Protocol::Http11,
        "HTTP/1.0" => Protocol::Http10,
        "RTSP/1.0" => Protocol::Rtsp10,
        other => {
            let family = |prefix: &str| {
                other.strip_prefix(prefix).is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                })
            };
            return Err(if family("HTTP/") {
                BadRequest::Version { rtsp: false }
            } else if family("RTSP/") {
                BadRequest::Version { rtsp: true }
            } else {
                BadRequest::Malformed
            });
        }
    };
    let rtsp = protocol.is_rtsp();
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() == MAX_HEADERS {
            return Err(BadRequest::TooManyHeaders { rtsp });
        }
        // No folded lines (obsolete in HTTP, RFC 9112 5.2), no empty names.
        if line.starts_with([' ', '\t']) {
            return Err(BadRequest::BadHeader { rtsp });
        }
        let (name, value) = line.split_once(':').ok_or(BadRequest::BadHeader { rtsp })?;
        if name.is_empty() || name.contains([' ', '\t']) {
            return Err(BadRequest::BadHeader { rtsp });
        }
        headers.push((name, value.trim_matches([' ', '\t'])));
    }
    let request = Request {
        method,
        target,
        protocol,
        headers,
    };
    if request.header("Transfer-Encoding").is_some() {
        return Err(BadRequest::Body { rtsp });
    }
    let lengths = request
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("Content-Length"));
    for (_, value) in lengths {
        match value.parse::<u64>() {
            Ok(0) => {}
            Ok(_) => return Err(BadRequest::Body { rtsp }),
            Err(_) => return Err(BadRequest::BadHeader { rtsp }),
        }
    }
    Ok(Some((request, head_end + 4)))
}

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Wanted<'a> {
    /// `/sdp/<session id>.sdp`: the session id of the description's `o=`
    /// line, in decimal.
    Id(u64),
    /// `/by-name/<session name>`, the name with its `%XX` escapes
    /// undone (borrowed as sent: see [`Lookup::by_name`]).
    Name(&'a str),
}

/// Where the descriptions come from.
pub trait Lookup {
    /// The description of the session with this id, if one is served.
    fn by_id(&self, id: u64) -> Option<Vec<u8>>;
    /// The description of the session with this name (`escaped`, with
    /// `%XX` escapes still in it: see [`unescape`]), if one is served.
    fn by_name(&self, escaped: &str) -> Option<Vec<u8>>;
}

/// The path a request target names: an RTSP URL loses its scheme and
/// authority (`rtsp://host:port`), and any target its query. `None` if
/// it is neither a path nor an `rtsp://` URL.
fn path_of(target: &str, rtsp: bool) -> Option<&str> {
    let target = target.split(['?', '#']).next().unwrap_or("");
    if target.starts_with('/') {
        return Some(target);
    }
    if !rtsp {
        return None;
    }
    let scheme = target.get(..7)?;
    if !scheme.eq_ignore_ascii_case("rtsp://") {
        return None;
    }
    let rest = &target[7..];
    Some(rest.find('/').map_or("/", |at| &rest[at..]))
}

/// What the path asks for, if it is one this server knows.
pub fn wanted(target: &str, rtsp: bool) -> Option<Wanted<'_>> {
    let path = path_of(target, rtsp)?;
    if let Some(file) = path.strip_prefix("/sdp/") {
        let id = file.strip_suffix(".sdp")?;
        if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return id.parse().ok().map(Wanted::Id);
    }
    let escaped = path.strip_prefix("/by-name/")?;
    // One trailing slash, which some clients add, is not part of the name
    // (a slash in a name is sent as %2F).
    let escaped = escaped.strip_suffix('/').unwrap_or(escaped);
    if escaped.is_empty() || escaped.contains('/') {
        return None;
    }
    unescape(escaped).map(|_| Wanted::Name(escaped))
}

/// `%XX` escapes undone; `None` for a bad escape or a result that is not
/// UTF-8.
pub fn unescape(escaped: &str) -> Option<String> {
    let bytes = escaped.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = escaped.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Which names a request's `Host` may give (against DNS rebinding).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostRule {
    /// Host names accepted besides IP literals and `localhost`, compared
    /// without case and without a trailing dot, such as `desk.example`.
    /// One that starts `*.` takes every name below that domain: `*.test`
    /// takes `desk.test`, but not `test`.
    pub names: Vec<String>,
}

impl HostRule {
    /// Whether `host` (a `Host` header's value, with or without a port)
    /// is an IP literal, `localhost`, or one of [`HostRule::names`].
    pub fn allows(&self, host: &str) -> bool {
        let name = if let Some(v6) = host.strip_prefix('[') {
            // `[v6]` or `[v6]:port`.
            let Some((literal, after)) = v6.split_once(']') else {
                return false;
            };
            if !(after.is_empty() || port_ok(after.strip_prefix(':'))) {
                return false;
            }
            return is_ipv6_literal(literal);
        } else {
            match host.rsplit_once(':') {
                Some((name, port)) if port_ok(Some(port)) => name,
                Some(_) => return false,
                None => host,
            }
        };
        let name = name.strip_suffix('.').unwrap_or(name);
        if name.is_empty() {
            return false;
        }
        is_ipv4_literal(name)
            || name.eq_ignore_ascii_case("localhost")
            || self.names.iter().any(|allowed| {
                let allowed = allowed.strip_suffix('.').unwrap_or(allowed);
                match allowed.strip_prefix("*.") {
                    // Any name below the domain, not the domain itself.
                    Some(domain) => {
                        name.len() > domain.len() + 1 && {
                            // By bytes: the cut may fall inside a character.
                            let (head, tail) = name.as_bytes().split_at(name.len() - domain.len());
                            head.ends_with(b".") && tail.eq_ignore_ascii_case(domain.as_bytes())
                        }
                    }
                    None => allowed.eq_ignore_ascii_case(name),
                }
            })
    }
}

fn port_ok(port: Option<&str>) -> bool {
    port.is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.parse::<u16>().is_ok())
}

fn is_ipv4_literal(text: &str) -> bool {
    let mut count = 0;
    for part in text.split('.') {
        count += 1;
        if part.is_empty() || part.len() > 3 || part.parse::<u8>().is_err() {
            return false;
        }
    }
    count == 4
}

fn is_ipv6_literal(text: &str) -> bool {
    !text.is_empty()
        && text.contains(':')
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
}

/// An answer to send, and whether to close the connection after it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Answer {
    /// The status code sent.
    pub status: u16,
    /// The whole response, head and body.
    pub bytes: Vec<u8>,
    /// Whether the connection is to be closed once it is sent.
    pub close: bool,
    /// Whether it carries a description (a 200 to `GET`, `HEAD` or
    /// `DESCRIBE`).
    pub served: bool,
}

fn reason(status: u16, rtsp: bool) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Request Entity Too Large",
        431 if !rtsp => "Request Header Fields Too Large",
        431 => "Request Header Too Large",
        505 if rtsp => "RTSP Version Not Supported",
        505 => "HTTP Version Not Supported",
        551 => "Option not supported",
        _ => "Error",
    }
}

/// Writes a response. `extra` are header lines without their line end.
fn response(
    rtsp: bool,
    status: u16,
    cseq: Option<&str>,
    extra: &[(&str, &str)],
    body: Option<&[u8]>,
    send_body: bool,
    close: bool,
) -> Answer {
    let mut head = String::new();
    let version = if rtsp { "RTSP/1.0" } else { "HTTP/1.1" };
    let _ = write!(head, "{version} {status} {}\r\n", reason(status, rtsp));
    if let Some(cseq) = cseq {
        let _ = write!(head, "CSeq: {cseq}\r\n");
    }
    for (name, value) in extra {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    let body = body.unwrap_or(&[]);
    if !body.is_empty() {
        head.push_str("Content-Type: application/sdp\r\n");
        head.push_str("Cache-Control: no-cache\r\n");
    }
    let _ = write!(head, "Content-Length: {}\r\n", body.len());
    if close && !rtsp {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    if send_body {
        bytes.extend_from_slice(body);
    }
    Answer {
        status,
        bytes,
        close,
        served: !body.is_empty(),
    }
}

/// The answer to a request that could not be read. The connection is
/// closed after it.
pub fn refusal(bad: BadRequest) -> Answer {
    let (rtsp, status) = match bad {
        BadRequest::Malformed => (false, 400),
        BadRequest::TooLarge => (false, 431),
        BadRequest::BadHeader { rtsp } => (rtsp, 400),
        BadRequest::TooManyHeaders { rtsp } => (rtsp, 431),
        BadRequest::Version { rtsp } => (rtsp, 505),
        BadRequest::Body { rtsp } => (rtsp, 413),
    };
    response(rtsp, status, None, &[], None, false, true)
}

/// The answer to `request`. HTTP answers close the connection; RTSP
/// answers keep it open unless the request was refused.
///
/// HTTP: `GET` and `HEAD` of `/sdp/<id>.sdp` and `/by-name/<name>`, after
/// the `Host` check (HTTP/1.1 needs a `Host`). RTSP: `OPTIONS`, and
/// `DESCRIBE` of the same paths (as a path or an `rtsp://` URL); every
/// RTSP request needs a `CSeq`, and one with a `Require` is answered 551,
/// as no option is supported (RFC 2326 12.32).
pub fn answer(request: &Request<'_>, hosts: &HostRule, lookup: &dyn Lookup) -> Answer {
    let rtsp = request.protocol.is_rtsp();
    if rtsp {
        let Some(cseq) = request
            .header("CSeq")
            .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()) && c.len() <= 10)
        else {
            return response(true, 400, None, &[], None, false, true);
        };
        let cseq = Some(cseq);
        if let Some(required) = request.header("Require") {
            return response(
                true,
                551,
                cseq,
                &[("Unsupported", required)],
                None,
                false,
                false,
            );
        }
        return match request.method {
            "OPTIONS" => response(
                true,
                200,
                cseq,
                &[("Public", "OPTIONS, DESCRIBE")],
                None,
                false,
                false,
            ),
            "DESCRIBE" => match find(request.target, true, lookup) {
                Some(body) => response(true, 200, cseq, &[], Some(&body), true, false),
                None => response(true, 404, cseq, &[], None, false, false),
            },
            _ => response(
                true,
                405,
                cseq,
                &[("Allow", "OPTIONS, DESCRIBE")],
                None,
                false,
                false,
            ),
        };
    }

    match request.header("Host") {
        Some(host) if hosts.allows(host) => {}
        None if request.protocol == Protocol::Http10 => {}
        None => return response(false, 400, None, &[], None, false, true),
        Some(_) => return response(false, 403, None, &[], None, false, true),
    }
    let send_body = match request.method {
        "GET" => true,
        "HEAD" => false,
        _ => {
            return response(
                false,
                405,
                None,
                &[("Allow", "GET, HEAD")],
                None,
                false,
                true,
            )
        }
    };
    match find(request.target, false, lookup) {
        Some(body) => response(false, 200, None, &[], Some(&body), send_body, true),
        None => response(false, 404, None, &[], None, false, true),
    }
}

fn find(target: &str, rtsp: bool, lookup: &dyn Lookup) -> Option<Vec<u8>> {
    match wanted(target, rtsp)? {
        Wanted::Id(id) => lookup.by_id(id),
        Wanted::Name(escaped) => lookup.by_name(escaped),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec;

    const SDP: &str = "v=0\r\no=- 77 3 IN IP4 192.0.2.1\r\ns=Stage Left/Mix 1\r\nt=0 0\r\n";

    struct One;
    impl Lookup for One {
        fn by_id(&self, id: u64) -> Option<Vec<u8>> {
            (id == 77).then(|| SDP.as_bytes().to_vec())
        }
        fn by_name(&self, escaped: &str) -> Option<Vec<u8>> {
            (unescape(escaped)? == "Stage Left/Mix 1").then(|| SDP.as_bytes().to_vec())
        }
    }

    fn hosts() -> HostRule {
        HostRule {
            names: vec!["desk.example".to_string()],
        }
    }

    fn ask(text: &str) -> Answer {
        match parse_head(text.as_bytes()) {
            Ok(Some((request, used))) => {
                assert_eq!(used, text.len());
                answer(&request, &hosts(), &One)
            }
            Ok(None) => panic!("incomplete: {text:?}"),
            Err(bad) => refusal(bad),
        }
    }

    fn text(answer: &Answer) -> String {
        String::from_utf8(answer.bytes.clone()).unwrap()
    }

    #[test]
    fn reads_a_head_however_it_is_cut_up() {
        let whole = b"GET /sdp/77.sdp HTTP/1.1\r\nHost: 192.0.2.1:8554\r\nAccept: */*\r\n\r\nextra";
        let end = whole.len() - b"extra".len();
        for cut in 0..end {
            assert_eq!(parse_head(&whole[..cut]), Ok(None), "cut at {cut}");
        }
        let (request, used) = parse_head(whole).unwrap().unwrap();
        assert_eq!(used, end);
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/sdp/77.sdp");
        assert_eq!(request.protocol, Protocol::Http11);
        assert_eq!(request.header("host"), Some("192.0.2.1:8554"));
        assert_eq!(request.headers.len(), 2);
    }

    #[test]
    fn a_head_too_long_or_with_too_many_lines_is_refused() {
        let mut long = b"GET /".to_vec();
        long.resize(MAX_HEAD - 1, b'a');
        assert_eq!(parse_head(&long), Ok(None));
        long.push(b'a');
        assert_eq!(parse_head(&long), Err(BadRequest::TooLarge));
        // Refused however many more bytes come.
        long.extend_from_slice(b" HTTP/1.1\r\n\r\n");
        assert_eq!(parse_head(&long), Err(BadRequest::TooLarge));

        let mut many = String::from("GET / HTTP/1.1\r\n");
        for i in 0..=MAX_HEADERS {
            many += &format!("X-{i}: 1\r\n");
        }
        many += "\r\n";
        assert_eq!(
            parse_head(many.as_bytes()),
            Err(BadRequest::TooManyHeaders { rtsp: false })
        );
        assert_eq!(ask(&many).status, 431);
        // In RTSP's own form once the request line says RTSP.
        let many = many.replace("GET / HTTP/1.1", "DESCRIBE / RTSP/1.0");
        assert!(text(&ask(&many)).starts_with("RTSP/1.0 431 "));
        let folded = "DESCRIBE / RTSP/1.0\r\nCSeq: 1\r\n folded\r\n\r\n";
        assert_eq!(
            parse_head(folded.as_bytes()),
            Err(BadRequest::BadHeader { rtsp: true })
        );
        assert!(text(&ask(folded)).starts_with("RTSP/1.0 400 Bad Request\r\n"));
    }

    #[test]
    fn what_is_not_a_request_is_refused() {
        for bad in [
            "GET /sdp/77.sdp\r\n\r\n",
            "GET  /sdp/77.sdp HTTP/1.1\r\n\r\n",
            "GET /sdp/77.sdp HTTP/1.1 x\r\n\r\n",
            "G(T / HTTP/1.1\r\n\r\n",
            "GET / FTP/1.0\r\n\r\n",
            "GET / HTTP/1.1\r\nno colon\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a\r\n folded\r\n\r\n",
            "GET / HTTP/1.1\r\nBad Name: a\r\n\r\n",
            "GET / HTTP/1.1\r\n: a\r\n\r\n",
            "GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n",
            "GET /\x7f HTTP/1.1\r\n\r\n",
        ] {
            assert!(
                matches!(
                    parse_head(bad.as_bytes()),
                    Err(BadRequest::Malformed | BadRequest::BadHeader { rtsp: false })
                ),
                "{bad:?}"
            );
            let answer = ask(bad);
            assert_eq!(answer.status, 400, "{bad:?}");
            assert!(answer.close);
            assert!(text(&answer).starts_with("HTTP/1.1 400 Bad Request\r\n"));
        }
        assert_eq!(
            parse_head(b"GET / HTTP/1.1\r\n\xff: a\r\n\r\n"),
            Err(BadRequest::Malformed)
        );
        // Empty lines before the request line are passed over.
        let (request, used) = parse_head(b"\r\n\r\nGET / HTTP/1.0\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!((request.method, used), ("GET", 22));
        assert_eq!(parse_head(b"\r\n\r\n"), Ok(None));
        let mut blank = b"\r\n".repeat(MAX_HEAD / 2);
        assert_eq!(parse_head(&blank), Err(BadRequest::TooLarge));
        blank.truncate(MAX_HEAD - 2);
        assert_eq!(parse_head(&blank), Ok(None));
    }

    #[test]
    fn other_versions_get_505_in_their_family() {
        let answer = ask("GET /sdp/77.sdp HTTP/2.0\r\n\r\n");
        assert_eq!(answer.status, 505);
        assert!(text(&answer).starts_with("HTTP/1.1 505 HTTP Version Not Supported\r\n"));
        let answer = ask("DESCRIBE /by-name/x RTSP/2.0\r\nCSeq: 1\r\n\r\n");
        assert!(text(&answer).starts_with("RTSP/1.0 505 RTSP Version Not Supported\r\n"));
        assert!(answer.close);
    }

    #[test]
    fn a_body_is_refused() {
        let answer =
            ask("GET /sdp/77.sdp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\n");
        assert_eq!(answer.status, 413);
        assert!(answer.close);
        let answer =
            ask("DESCRIBE /sdp/77.sdp RTSP/1.0\r\nCSeq: 2\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert!(text(&answer).starts_with("RTSP/1.0 413 "));
        // A length of 0 is no body.
        let answer =
            ask("GET /sdp/77.sdp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(answer.status, 200);
    }

    #[test]
    fn http_get_serves_the_description_by_id_and_by_name() {
        for target in [
            "/sdp/77.sdp",
            "/by-name/Stage%20Left%2FMix%201",
            "/by-name/Stage%20Left%2fMix%201/",
            "/sdp/77.sdp?x=1",
        ] {
            let answer = ask(&format!(
                "GET {target} HTTP/1.1\r\nHost: 192.0.2.1:8554\r\n\r\n"
            ));
            assert_eq!(answer.status, 200, "{target}");
            assert!(answer.close);
            assert_eq!(
                text(&answer),
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/sdp\r\n\
                     Cache-Control: no-cache\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{SDP}",
                    SDP.len()
                )
            );
        }
    }

    #[test]
    fn http_head_sends_the_head_only() {
        let answer = ask("HEAD /sdp/77.sdp HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(answer.status, 200);
        let shown = text(&answer);
        assert!(shown.contains(&format!("Content-Length: {}\r\n", SDP.len())));
        assert!(shown.ends_with("\r\n\r\n"), "{shown}");
        assert!(!shown.contains("v=0"));
    }

    #[test]
    fn what_is_not_served_is_404() {
        for target in [
            "/sdp/78.sdp",
            "/sdp/77",
            "/sdp/.sdp",
            "/sdp/-1.sdp",
            "/sdp/99999999999999999999.sdp",
            "/sdp/123456789012345678901.sdp",
            "/by-name/Other",
            "/by-name/",
            "/by-name/a/b",
            "/by-name/%zz",
            "/by-name/%ff",
            "/",
            "/sdp/",
            "http://192.0.2.1/sdp/77.sdp",
        ] {
            let answer = ask(&format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n"));
            assert_eq!(answer.status, 404, "{target}");
            assert!(answer.close);
            assert!(text(&answer).ends_with("Content-Length: 0\r\nConnection: close\r\n\r\n"));
        }
    }

    #[test]
    fn http_methods_other_than_get_and_head_are_405() {
        for method in ["POST", "PUT", "DELETE", "OPTIONS", "DESCRIBE", "get"] {
            let answer = ask(&format!(
                "{method} /sdp/77.sdp HTTP/1.1\r\nHost: localhost\r\n\r\n"
            ));
            assert_eq!(answer.status, 405, "{method}");
            assert!(text(&answer).contains("Allow: GET, HEAD\r\n"));
            // Nothing that would let another site's page read it.
            assert!(!text(&answer).contains("Access-Control"));
        }
    }

    #[test]
    fn the_host_check_keeps_out_names_it_does_not_know() {
        for host in [
            "192.0.2.1",
            "192.0.2.1:8554",
            "127.0.0.1",
            "localhost",
            "LOCALHOST:80",
            "desk.example",
            "Desk.EXAMPLE.:8554",
            "[::1]",
            "[2001:db8::1]:8554",
        ] {
            let answer = ask(&format!("GET /sdp/77.sdp HTTP/1.1\r\nHost: {host}\r\n\r\n"));
            assert_eq!(answer.status, 200, "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:8554",
            "192.0.2.1.evil.example",
            "192.0.2",
            "192.0.2.256",
            "1.2.3.4:x",
            "1.2.3.4:",
            "[::1",
            "[::1]x",
            "[]",
            "",
            ":80",
        ] {
            let answer = ask(&format!("GET /sdp/77.sdp HTTP/1.1\r\nHost: {host}\r\n\r\n"));
            assert_eq!(answer.status, 403, "{host:?}");
            assert!(answer.close);
        }
        // A wildcard takes the names below its domain.
        let wild = HostRule {
            names: vec!["*.test".to_string()],
        };
        assert!(wild.allows("desk.test"));
        assert!(wild.allows("a.b.TEST.:80"));
        assert!(!wild.allows("test"));
        assert!(!wild.allows(".test"));
        assert!(!wild.allows("eviltest"));
        assert!(!wild.allows("test.evil.example"));
        // Found by the fuzz target: the cut falls inside a character.
        assert!(!wild.allows("ss\u{495}est:8555"));
        assert!(wild.allows("\u{495}.test"));
        // HTTP/1.1 needs a Host; HTTP/1.0 does not.
        assert_eq!(ask("GET /sdp/77.sdp HTTP/1.1\r\n\r\n").status, 400);
        assert_eq!(ask("GET /sdp/77.sdp HTTP/1.0\r\n\r\n").status, 200);
    }

    #[test]
    fn rtsp_describe_serves_the_description_and_keeps_the_connection() {
        for target in [
            "rtsp://192.0.2.1:8554/by-name/Stage%20Left%2FMix%201",
            "RTSP://desk.example/by-name/Stage%20Left%2FMix%201/",
            "/by-name/Stage%20Left%2FMix%201",
            "rtsp://192.0.2.1/sdp/77.sdp",
        ] {
            let answer = ask(&format!(
                "DESCRIBE {target} RTSP/1.0\r\nCSeq: 7\r\nAccept: application/sdp\r\n\r\n"
            ));
            assert_eq!(answer.status, 200, "{target}");
            assert!(!answer.close);
            assert_eq!(
                text(&answer),
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: 7\r\nContent-Type: application/sdp\r\n\
                     Cache-Control: no-cache\r\nContent-Length: {}\r\n\r\n{SDP}",
                    SDP.len()
                )
            );
        }
        let answer = ask("DESCRIBE rtsp://h/by-name/Nobody RTSP/1.0\r\nCSeq: 8\r\n\r\n");
        assert_eq!(
            text(&answer),
            "RTSP/1.0 404 Not Found\r\nCSeq: 8\r\nContent-Length: 0\r\n\r\n"
        );
        assert!(!answer.close);
        // An RTSP URL with no path names nothing.
        assert_eq!(
            ask("DESCRIBE rtsp://h RTSP/1.0\r\nCSeq: 9\r\n\r\n").status,
            404
        );
    }

    #[test]
    fn rtsp_options_lists_the_two_methods() {
        let answer = ask("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        assert_eq!(
            text(&answer),
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nPublic: OPTIONS, DESCRIBE\r\nContent-Length: 0\r\n\r\n"
        );
        assert!(!answer.close);
    }

    #[test]
    fn rtsp_needs_a_cseq_and_refuses_other_methods_and_options() {
        let answer = ask("DESCRIBE rtsp://h/sdp/77.sdp RTSP/1.0\r\n\r\n");
        assert_eq!(answer.status, 400);
        assert!(answer.close);
        assert!(text(&answer).starts_with("RTSP/1.0 400 Bad Request\r\n"));
        assert_eq!(ask("OPTIONS * RTSP/1.0\r\nCSeq: x1\r\n\r\n").status, 400);
        for method in [
            "SETUP",
            "PLAY",
            "ANNOUNCE",
            "GET",
            "TEARDOWN",
            "SET_PARAMETER",
        ] {
            let answer = ask(&format!(
                "{method} rtsp://h/sdp/77.sdp RTSP/1.0\r\nCSeq: 3\r\n\r\n"
            ));
            assert_eq!(answer.status, 405, "{method}");
            assert!(text(&answer).contains("Allow: OPTIONS, DESCRIBE\r\n"));
            assert!(text(&answer).contains("CSeq: 3\r\n"));
        }
        let answer =
            ask("DESCRIBE rtsp://h/sdp/77.sdp RTSP/1.0\r\nCSeq: 4\r\nRequire: funky\r\n\r\n");
        assert_eq!(
            text(&answer),
            "RTSP/1.0 551 Option not supported\r\nCSeq: 4\r\nUnsupported: funky\r\nContent-Length: 0\r\n\r\n"
        );
    }

    #[test]
    fn rtsp_has_no_host_check() {
        // A browser cannot send an RTSP request line, so DNS rebinding does
        // not reach it; RTSP clients send no Host.
        let answer = ask("DESCRIBE rtsp://evil.example/sdp/77.sdp RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        assert_eq!(answer.status, 200);
    }

    #[test]
    fn two_rtsp_requests_follow_each_other() {
        let both = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\nDESCRIBE /sdp/77.sdp RTSP/1.0\r\nCSeq: 2\r\n\r\n";
        let (first, used) = parse_head(both).unwrap().unwrap();
        assert_eq!(first.method, "OPTIONS");
        let (second, rest) = parse_head(&both[used..]).unwrap().unwrap();
        assert_eq!(second.method, "DESCRIBE");
        assert_eq!(used + rest, both.len());
    }

    #[test]
    fn unescape_undoes_escapes_and_refuses_bad_ones() {
        assert_eq!(unescape("a%20b%C3%BC").as_deref(), Some("a bü"));
        assert_eq!(unescape("plain").as_deref(), Some("plain"));
        assert_eq!(unescape("%2"), None);
        assert_eq!(unescape("%+1"), None);
        assert_eq!(unescape("%C3"), None);
        assert_eq!(unescape("%%41"), None);
    }
}
