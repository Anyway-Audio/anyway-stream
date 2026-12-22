// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway analyze` on a capture file written here: the text report, the
//! JSON report, a description given by hand, and the exit statuses.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::{Command, Output};

use anyway_analyzer::FrameBuilder;

const BIN: &str = env!("CARGO_BIN_EXE_anyway");

/// A pcap file of 2 s of a 48 kHz, 1 ms, 2-channel L24 stream with
/// packet 1000 missing, payload type 97, to 239.69.1.1:5004.
fn capture(name: &str) -> PathBuf {
    let frame = FrameBuilder {
        source: Ipv4Addr::new(192, 0, 2, 10).into(),
        destination: Ipv4Addr::new(239, 69, 1, 1).into(),
        source_port: 5004,
        destination_port: 5004,
        dscp: 34,
        ttl: 16,
        vlan: None,
    };
    let mut file = Vec::new();
    file.extend_from_slice(&0xa1b2_3c4du32.to_le_bytes());
    file.extend_from_slice(&[2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 1, 0, 0, 0]);
    for n in 0..2000u32 {
        if n == 1000 {
            continue;
        }
        let mut rtp = vec![0u8; 12 + 288];
        rtp[0] = 0x80;
        rtp[1] = 97;
        rtp[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        rtp[4..8].copy_from_slice(&(n * 48).to_be_bytes());
        rtp[8..12].copy_from_slice(&7u32.to_be_bytes());
        let bytes = frame.ethernet(&rtp);
        file.extend_from_slice(&(1_797_897_600u32 + n / 1000).to_le_bytes());
        file.extend_from_slice(&(n % 1000 * 1_000_000).to_le_bytes());
        file.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        file.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        file.extend_from_slice(&bytes);
    }
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, file).unwrap();
    path
}

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

#[test]
fn the_text_report_names_the_stream_its_loss_and_the_clauses() {
    let path = capture("analyze-text.pcap");
    let out = run(&["analyze", path.to_str().unwrap()]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("stream 192.0.2.10 -> 239.69.1.1:5004"),
        "{text}"
    );
    assert!(text.contains("1 lost of 2000 expected"), "{text}");
    assert!(text.contains("[FAIL] sequence"), "{text}");
    assert!(text.contains("[pass] sender_timing"), "{text}");
    assert!(text.contains("AES67-2023 7.5"), "{text}");
    assert!(text.contains("Worst verdict: FAIL"), "{text}");
}

#[test]
fn the_json_report_is_one_object_and_strict_exits_4_on_a_fail() {
    let path = capture("analyze-json.pcap");
    let out = run(&["analyze", "--json", "--strict", path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(4));
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["schema"], 1);
    assert_eq!(value["worst"], "fail");
    assert_eq!(value["streams"][0]["sequence"]["lost"], 1);
    assert_eq!(value["streams"][0]["sample_rate"], 48_000);
    assert_eq!(value["streams"][0]["sample_rate_from"], "measured");
}

#[test]
fn a_description_given_by_hand_is_held_against_the_wire() {
    let path = capture("analyze-sdp.pcap");
    let sdp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("analyze.sdp");
    std::fs::write(
        &sdp,
        "v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=By hand\r\nc=IN IP4 239.69.1.1/32\r\nt=0 0\r\n\
         m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L24/48000/2\r\na=ptime:1\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:traceable\r\na=mediaclk:direct=0\r\n",
    )
    .unwrap();
    let out = run(&[
        "analyze",
        "--sdp",
        sdp.to_str().unwrap(),
        path.to_str().unwrap(),
    ]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("\"By hand\""), "{text}");
    assert!(
        text.contains("[FAIL] sdp_payload_type: Described payload type 98; on the wire 97."),
        "{text}"
    );
    assert!(text.contains("[pass] sdp_channels"), "{text}");
}

#[test]
fn a_file_that_is_not_a_capture_is_refused_with_its_name() {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("analyze-not.pcap");
    std::fs::write(&path, b"hello, not a capture").unwrap();
    let out = run(&["analyze", path.to_str().unwrap()]);
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("analyze-not.pcap") && err.contains("not a pcap or pcapng"),
        "{err}"
    );
    let out = run(&["analyze", "/nonexistent/none.pcap"]);
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains("cannot open"));
}

#[test]
fn a_capture_cut_off_still_gets_its_report_with_a_note() {
    let path = capture("analyze-cut.pcap");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(bytes.len() - 100);
    std::fs::write(&path, bytes).unwrap();
    let out = run(&["analyze", path.to_str().unwrap()]);
    let text = String::from_utf8(out.stdout).unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{said}");
    assert!(
        text.contains("stream 192.0.2.10 -> 239.69.1.1:5004"),
        "{text}"
    );
    assert!(text.contains("breaks off part way"), "{text}");
    assert!(said.contains("breaks off part way"), "{said}");
    let out = run(&["analyze", "--json", path.to_str().unwrap()]);
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["capture"]["cut_short"], true);
}

/// A description of a 1 ms, 48 kHz stream sent to this machine's
/// loopback address (unicast, so nothing is joined and nothing leaves
/// the machine) on a port that is free now, in a file.
fn live_sdp(name: &str) -> (u16, PathBuf) {
    let port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=Live test\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
m=audio {port} RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
a=ts-refclk:ptp=IEEE1588-2008:02-00-00-FF-FE-00-00-01:110\r\na=mediaclk:direct=0\r\n"
    );
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, sdp).unwrap();
    (port, path)
}

/// `anyway analyze --live` with `args`, begun 700 ms before it returns.
fn live_command(args: &[&str], path: &std::path::Path) -> std::process::Child {
    let child = Command::new(BIN)
        .args(["--interface", "127.0.0.1", "analyze", "--live"])
        .args(args)
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    child
}

/// Sends packets `0..packets` to `port`, one a millisecond, but for
/// `missing`: timestamps as a sender on PTP time makes them, the system
/// clock taken as UTC, 37 s behind it.
fn send_stream(port: u16, packets: u32, missing: Option<u32>) {
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let start = Instant::now();
    let start_ptp_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128
        + 37_000_000_000;
    let mut rtp = vec![0u8; 12 + 288];
    for n in 0..packets {
        if let Some(wait) = Duration::from_millis(u64::from(n)).checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
        if missing == Some(n) {
            continue;
        }
        let sampled = start_ptp_ns + i128::from(n) * 1_000_000;
        rtp[0] = 0x80;
        rtp[1] = 97;
        rtp[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        rtp[4..8].copy_from_slice(
            &(((sampled * 48_000 / 1_000_000_000) & 0xffff_ffff) as u32).to_be_bytes(),
        );
        rtp[8..12].copy_from_slice(&7u32.to_be_bytes());
        socket.send_to(&rtp, (Ipv4Addr::LOCALHOST, port)).unwrap();
    }
}

/// `--live`: 3.5 s of 1 ms packets with packet 700 missing.
#[test]
fn live_measures_a_stream_as_it_arrives_and_says_what_it_cannot_see() {
    let (port, path) = live_sdp("analyze-live.sdp");
    let child = live_command(
        &[
            "--json",
            "--window",
            "2",
            "--seconds",
            "4",
            "--capture-clock",
            "utc",
        ],
        &path,
    );
    // It ends itself, 4 s after it began, while the stream still runs.
    send_stream(port, 3500, Some(700));
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{said}");
    let text = String::from_utf8(out.stdout).unwrap();
    // One object a whole window, and the last.
    let last: serde_json::Value =
        serde_json::from_str(text.lines().last().expect("a report")).unwrap();
    assert!(text.lines().count() >= 2, "{text}");
    let totals = &last["totals"];
    assert_eq!(totals["lost"], 1, "{said}");
    assert_eq!(totals["worst"], "fail");
    assert_eq!(totals["windows"], 1);
    assert_eq!(last["last_closed"]["judged"], true);
    assert_eq!(last["legs"][0]["verdict"]["level"], "pass");
    let not_seen = last["not_seen"].to_string();
    assert!(not_seen.contains("PTP") && not_seen.contains("VLAN") && not_seen.contains("DSCP"));
    // What this command does not ask for is not blamed on the system,
    // and that it measures one leg only is said in the report itself.
    assert!(not_seen.contains("does not ask its socket"), "{not_seen}");
    assert!(!not_seen.contains("platform"), "{not_seen}");
    assert!(not_seen.contains("One leg only"), "{not_seen}");
    assert!(
        said.contains(&format!("Measuring 127.0.0.1:{port} on 127.0.0.1")),
        "{said}"
    );
    // The timestamps were made from this machine's clock, said to be
    // UTC: arrival less timestamp is measured, and small.
    let latency = last["last_window"]["streams"][0]["timestamp_latency"]["mean_ns"]
        .as_f64()
        .expect("arrival less timestamp");
    assert!(latency.abs() < 50e6, "{latency}");
}

/// A stream that stops: the windows after say so, none of them says
/// "pass", and `--strict` exits 4.
#[test]
fn live_says_when_the_stream_stops_and_strict_fails() {
    let (port, path) = live_sdp("analyze-live-stops.sdp");
    let child = live_command(&["--window", "2", "--seconds", "8", "--strict"], &path);
    send_stream(port, 700, None);
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(4), "{said}\n{text}");
    // Windows end at about 2, 4 and 6 s after the first packet: the
    // stream stopped at 0.7 s.
    let windows: Vec<&str> = text.lines().filter(|l| l.starts_with("window ")).collect();
    assert!(windows.len() >= 3, "{text}");
    for line in &windows {
        assert!(line.contains("FAIL"), "{text}");
        assert!(line.contains("no packet came"), "{text}");
    }
    assert!(!windows.iter().any(|l| l.contains(": pass")), "{text}");
    assert!(said.contains("No packet for"), "{said}");
    assert!(
        text.contains("No packet has come on this leg for"),
        "{text}"
    );
}

/// A good stream measured for less than a window: nothing was judged,
/// which `--strict` does not take for a pass.
#[test]
fn live_strict_does_not_pass_when_no_window_was_judged() {
    let (port, path) = live_sdp("analyze-live-short.sdp");
    let child = live_command(&["--window", "10", "--seconds", "2", "--strict"], &path);
    send_stream(port, 2000, None);
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(5), "{said}");
    assert!(said.contains("No whole window was judged"), "{said}");
    // Without --strict the same run ends with 0, and says the same.
    let (port, path) = live_sdp("analyze-live-short-2.sdp");
    let child = live_command(&["--window", "10", "--seconds", "2"], &path);
    send_stream(port, 2000, None);
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("No whole window was judged"), "{said}");
}

/// The help says what `--live` does not measure.
#[test]
fn the_help_says_live_measures_one_leg_and_no_dscp() {
    let out = run(&["analyze", "--help"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("one leg only"), "{text}");
    assert!(text.contains("does not ask its socket"), "{text}");
    assert!(text.contains("no whole window"), "{text}");
    // The statuses of --strict, each on a line of one table.
    for line in [
        "0  nothing warned or failed",
        "3  the worst verdict is WARN",
        "4  a verdict is FAIL",
        "5  nothing was judged",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
}

#[test]
fn live_with_no_stream_ends_with_an_error_that_says_so() {
    let port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=Nothing\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
m=audio {port} RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
    );
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("analyze-live-none.sdp");
    std::fs::write(&path, sdp).unwrap();
    let out = run(&[
        "--interface",
        "127.0.0.1",
        "analyze",
        "--live",
        "--seconds",
        "1",
        path.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("no RTP packet arrived"), "{said}");
    // --seconds without --live is refused.
    let out = run(&["analyze", "--seconds", "1", path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
}
