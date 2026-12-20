// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The part of RTSP (RFC 2326) that fetches a session description: the
//! DESCRIBE request and its response.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use core::fmt;

/// Why an RTSP response could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtspError {
    /// Not an RTSP response.
    Malformed,
}

impl fmt::Display for RtspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not an RTSP response")
    }
}

impl core::error::Error for RtspError {}

/// The URL of a session a RAVENNA device offers under a name:
/// `rtsp://host:port/by-name/<name>`, with the name escaped as URLs need.
pub fn session_url(host: &str, port: u16, session_name: &str) -> String {
    let mut url = format!("rtsp://{host}:{port}/by-name/");
    for byte in session_name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            url.push(byte as char);
        } else {
            url += &format!("%{byte:02X}");
        }
    }
    url
}

/// A request for the description of the session at `url`, as SDP.
pub fn describe_request(url: &str, sequence: u32) -> String {
    format!("DESCRIBE {url} RTSP/1.0\r\nCSeq: {sequence}\r\nAccept: application/sdp\r\n\r\n")
}

/// An RTSP response.
///
/// Its `Debug` output shows a UTF-8 body as text, with the keys of any
/// `a=crypto` line (RFC 4568 `inline:` key and salt) left out, and any
/// other body as its length only.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Response {
    /// 200 for success.
    pub status: u16,
    /// The reason phrase of the status line.
    pub reason: String,
    /// Header names and values, in order.
    pub headers: Vec<(String, String)>,
    /// The message body.
    pub body: Vec<u8>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        /// The body as `Debug` shows it.
        enum Body {
            Text(String),
            Bytes(usize),
        }
        impl fmt::Debug for Body {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    Body::Text(text) => fmt::Debug::fmt(text, f),
                    Body::Bytes(n) => write!(f, "<{n} bytes>"),
                }
            }
        }
        let body = match core::str::from_utf8(&self.body) {
            Ok(text) => Body::Text(crate::sdp::text_without_inline_keys(text)),
            Err(_) => Body::Bytes(self.body.len()),
        };
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("reason", &self.reason)
            .field("headers", &self.headers)
            .field("body", &body)
            .finish()
    }
}

impl Response {
    /// Reads a response from the start of `buf`. Returns it with the
    /// number of bytes it took, or `None` if more bytes are needed.
    pub fn parse(buf: &[u8]) -> Result<Option<(Response, usize)>, RtspError> {
        let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            // A response always starts this way; say so early if it does not.
            let start = &buf[..buf.len().min(5)];
            return if b"RTSP/".starts_with(start) {
                Ok(None)
            } else {
                Err(RtspError::Malformed)
            };
        };
        let head = core::str::from_utf8(&buf[..head_end]).map_err(|_| RtspError::Malformed)?;
        let mut lines = head.split("\r\n");
        let mut status_line = lines.next().unwrap_or("").splitn(3, ' ');
        let version = status_line.next().unwrap_or("");
        let status = status_line.next().and_then(|code| code.parse().ok());
        let (true, Some(status)) = (version.starts_with("RTSP/"), status) else {
            return Err(RtspError::Malformed);
        };
        let reason = status_line.next().unwrap_or("").to_string();

        let mut headers = Vec::new();
        for line in lines {
            let (name, value) = line.split_once(':').ok_or(RtspError::Malformed)?;
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
        let response = Response {
            status,
            reason,
            headers,
            body: Vec::new(),
        };
        let length = match response.header("Content-Length") {
            Some(text) => text.parse::<usize>().map_err(|_| RtspError::Malformed)?,
            None => 0,
        };
        let body_start = head_end + 4;
        // A length no buffer could hold is not waited for.
        let body_end = body_start.checked_add(length).ok_or(RtspError::Malformed)?;
        let Some(body) = buf.get(body_start..body_end) else {
            return Ok(None);
        };
        Ok(Some((
            Response {
                body: body.to_vec(),
                ..response
            },
            body_end,
        )))
    }

    /// The value of a header, whatever case its name was sent in.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn debug_output_leaves_out_inline_keys() {
        let key = "d0RmdmcmVCspeEc3QGZiNWpVLFJhQX1cfHAwJSoj";
        let body = format!(
            "v=0\r\no=- 9 1 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\n\
             m=audio 5004 RTP/SAVP 97\r\n\
             a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}\r\n"
        );
        let text = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (response, _) = super::Response::parse(text.as_bytes()).unwrap().unwrap();
        assert_eq!(response.body, body.as_bytes());
        for shown in [format!("{response:?}"), format!("{response:#?}")] {
            assert!(!shown.contains(key), "{shown}");
            assert!(shown.contains("inline:<redacted>"), "{shown}");
        }
        // A body that is not text is shown by its length only.
        let mut binary = response.clone();
        binary.body = vec![0xff, 0xfe, 0x00];
        assert!(format!("{binary:?}").contains("body: <3 bytes>"));
    }

    use super::*;

    #[test]
    fn a_session_url_escapes_the_name() {
        assert_eq!(
            session_url("192.0.2.20", 8554, "Stage Left/Mix 1 ü"),
            "rtsp://192.0.2.20:8554/by-name/Stage%20Left%2FMix%201%20%C3%BC"
        );
        assert_eq!(
            describe_request("rtsp://h:554/by-name/a", 3),
            "DESCRIBE rtsp://h:554/by-name/a RTSP/1.0\r\nCSeq: 3\r\nAccept: application/sdp\r\n\r\n"
        );
    }

    #[test]
    fn reads_a_response_however_it_is_cut_up() {
        let whole = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\ncontent-type: application/sdp\r\n\
            Content-Length: 9\r\n\r\nv=0\r\ns=x\nRTSP/1.0 404 Not Found\r\nCSeq: 4\r\n\r\n";
        let first = whole.len() - b"RTSP/1.0 404 Not Found\r\nCSeq: 4\r\n\r\n".len();
        for cut in 0..first {
            assert_eq!(Response::parse(&whole[..cut]), Ok(None), "cut at {cut}");
        }
        let (response, used) = Response::parse(whole).unwrap().unwrap();
        assert_eq!(used, first);
        assert_eq!((response.status, response.reason.as_str()), (200, "OK"));
        assert_eq!(response.header("Content-Type"), Some("application/sdp"));
        assert_eq!(response.body, b"v=0\r\ns=x\n");

        // The next response follows directly and has no body.
        let (next, used) = Response::parse(&whole[first..]).unwrap().unwrap();
        assert_eq!((next.status, next.reason.as_str()), (404, "Not Found"));
        assert!(next.body.is_empty());
        assert_eq!(first + used, whole.len());
    }

    #[test]
    fn refuses_what_is_not_rtsp() {
        assert_eq!(
            Response::parse(b"HTTP/1.1 200 OK\r\n\r\n"),
            Err(RtspError::Malformed)
        );
        assert_eq!(Response::parse(b"GET / "), Err(RtspError::Malformed));
        assert_eq!(
            Response::parse(b"RTSP/1.0 abc OK\r\n\r\n"),
            Err(RtspError::Malformed)
        );
        assert_eq!(
            Response::parse(b"RTSP/1.0 200 OK\r\nContent-Length: x\r\n\r\n"),
            Err(RtspError::Malformed)
        );
        assert_eq!(Response::parse(b"RT"), Ok(None));
    }
}
