// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway record`, the command itself: streams of `anyway send` on the
//! loopback interface only (groups with a time to live of 0), stopped,
//! killed, and on a disk that fills up. That the samples lie where they
//! belong is tested beside the code (`src/record/tests.rs`).

#![cfg(unix)]

use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the child if a test fails before it has gone.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let name = format!("anyway-record-cli-{}-{name}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().into()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ANYWAY: &str = env!("CARGO_BIN_EXE_anyway");

fn anyway(args: &[&str]) -> Command {
    let mut command = Command::new(ANYWAY);
    command
        .args(["--interface", "127.0.0.1"])
        .args(args)
        .stdin(Stdio::null());
    command
}

fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 198);
    let probe = || -> std::io::Result<bool> {
        let listener = UdpSocket::bind("0.0.0.0:0")?;
        listener.join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)?;
        listener.set_read_timeout(Some(Duration::from_millis(500)))?;
        let sender = UdpSocket::bind("127.0.0.1:0")?;
        sender.set_multicast_ttl_v4(0)?;
        sender.send_to(b"probe", (group, listener.local_addr()?.port()))?;
        Ok(listener.recv(&mut [0; 8]).is_ok())
    };
    let works = probe().unwrap_or(false);
    if !works {
        eprintln!("skipped: no multicast on the loopback interface here");
    }
    works
}

/// A tone to `groups` (two: on two paths), its description in `sdp`.
fn send(name: &str, groups: &[&str], channels: u32, sdp: &str) -> Reap {
    let channels = channels.to_string();
    let mut args = vec!["send", "--free-run", "--name", name, "--dest", groups[0]];
    if let Some(second) = groups.get(1) {
        args.extend(["--secondary-dest", second]);
    }
    args.extend(["--channels", &channels, "--sdp-out", sdp]);
    let child = anyway(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the anyway binary starts");
    let reap = Reap(child);
    let until = Instant::now() + Duration::from_secs(10);
    while !Path::new(sdp).exists() {
        assert!(Instant::now() < until, "no description written");
        std::thread::sleep(Duration::from_millis(50));
    }
    reap
}

fn wavs(dir: &str) -> Vec<PathBuf> {
    let mut wavs: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|dir| dir.map(|entry| entry.unwrap().path()).collect())
        .unwrap_or_default();
    wavs.retain(|path| path.extension().is_some_and(|e| e == "wav"));
    wavs.sort();
    wavs
}

/// The samples a file's header says it has, all of them there; and how many
/// at the end of them are silence.
fn samples(path: &Path) -> (usize, usize) {
    let b = std::fs::read(path).unwrap();
    let number = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!((&b[..4], &b[72..76]), (&b"RIFF"[..], &b"data"[..]));
    assert!(number(4) + 8 <= b.len(), "{}", path.display());
    let data = &b[80..80 + number(76)];
    let silent = data.rchunks(3).take_while(|s| *s == [0; 3]).count();
    (data.len() / 3, silent)
}

#[test]
fn a_recording_ends_whole_with_status_0() {
    if !loopback_multicast() {
        return;
    }
    let scratch = Scratch::new("whole");
    let (one, two) = (scratch.path("one.sdp"), scratch.path("two.sdp"));
    let _one = send("One", &["239.69.250.121"], 2, &one);
    let _two = send("Two", &["239.69.250.122", "239.69.250.123"], 3, &two);
    let show = scratch.path("show");
    let record = |more: &[&str]| {
        let args = ["record", &show, &one, &two, "--seconds", "2"];
        let output = anyway(&[&args[..], more].concat()).output().unwrap();
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(0), "{err}");
        (String::from_utf8_lossy(&output.stdout).into_owned(), err)
    };
    let (out, err) = record(&[]);
    assert!(
        err.contains("Not on a common clock: \"One\", \"Two\""),
        "{err}"
    );
    assert!(
        !err.contains("--stream-clock"),
        "nobody asked for it: {err}"
    );
    assert!(err.contains("ST 2022-7: 2 legs"), "{err}");
    assert!(err.contains("done: 5 track(s) of 0:00:02.000"), "{err}");
    assert!(out.contains("recorded: 5 track(s) of 2 stream(s)"), "{out}");
    let files = wavs(&show);
    let names: Vec<_> = files.iter().map(|f| f.file_name().unwrap()).collect();
    assert_eq!(
        names,
        [
            "One ch01.wav",
            "One ch02.wav",
            "Two ch01.wav",
            "Two ch02.wav",
            "Two ch03.wav"
        ]
    );
    for file in &files {
        assert_eq!(samples(file).0, 96_000);
        assert!(samples(file).1 < 48, "{}", file.display());
    }
    // Again, into the same folder: beside, never over.
    let before = std::fs::read(&files[0]).unwrap();
    record(&["--file-per-stream"]);
    assert_eq!(std::fs::read(&files[0]).unwrap(), before);
    assert_eq!(wavs(&scratch.path("show/take-2")).len(), 2);
}

#[test]
fn a_recording_that_is_killed_is_playable_up_to_a_second_before() {
    if !loopback_multicast() {
        return;
    }
    let scratch = Scratch::new("killed");
    let sdp = scratch.path("k.sdp");
    let _sender = send("Killed", &["239.69.250.124"], 8, &sdp);
    let show = scratch.path("show");
    let mut recorder = Reap(
        anyway(&["record", &show, &sdp])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let until = Instant::now() + Duration::from_secs(20);
    while wavs(&show).is_empty() {
        assert!(Instant::now() < until, "nothing is recorded");
        std::thread::sleep(Duration::from_millis(5));
    }
    let began = Instant::now();
    std::thread::sleep(Duration::from_millis(4_700));
    let lasted = began.elapsed().as_secs_f64();
    recorder.0.kill().unwrap(); // SIGKILL
    recorder.0.wait().unwrap();
    let files = wavs(&show);
    assert_eq!(files.len(), 8);
    for file in files {
        let (frames, silent) = samples(&file);
        let seconds = frames as f64 / 48_000.0;
        assert!(
            seconds > lasted - 2.0 && seconds <= lasted + 0.1,
            "{seconds} of {lasted}"
        );
        assert!(silent < 48, "what the header counts is audio");
    }
}

/// On a file system of 3 MB: 8 tracks fill it in under 3 s. The recording
/// goes on to its end, and every file is a whole one, silence where the disk
/// took nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_full_disk_ends_no_recording_and_is_said() {
    if !loopback_multicast() {
        return;
    }
    let scratch = Scratch::new("full");
    let sdp = scratch.path("f.sdp");
    let small = scratch.path("small");
    std::fs::create_dir_all(&small).unwrap();
    std::fs::create_dir_all(scratch.path("copy")).unwrap();
    // A mount of its own in a namespace of its own: no rights needed.
    let script = "mount -t tmpfs -o size=3m tmpfs \"$1\" || exit 77\n\
                  \"$2\" --interface 127.0.0.1 record \"$1/show\" \"$3\" --seconds 6; code=$?\n\
                  cp \"$1\"/show/* \"$4\"; exit $code";
    let _sender = send("Full", &["239.69.250.125"], 8, &sdp);
    let output = Command::new("unshare")
        .args(["-rm", "sh", "-c", script, "sh"])
        .args([&small, ANYWAY, &sdp, &scratch.path("copy")])
        .stdin(Stdio::null())
        .output();
    let Ok(output) = output else {
        eprintln!("skipped: no unshare here");
        return;
    };
    let err = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(77) || err.contains("unshare:") {
        eprintln!("skipped: no small file system can be made here: {err}");
        return;
    }
    assert_eq!(output.status.code(), Some(3), "{err}");
    assert!(err.contains("the disk is nearly full"), "{err}");
    assert!(err.contains("\"Full\" is not being written"), "{err}");
    assert!(err.contains("The disk did not take everything"), "{err}");
    let files = wavs(&scratch.path("copy"));
    assert_eq!(files.len(), 8);
    for file in files {
        let (frames, silent) = samples(&file);
        assert_eq!(frames, 6 * 48_000);
        assert!((2 * 48_000..5 * 48_000).contains(&silent), "{silent}");
    }
}

#[test]
fn what_cannot_be_recorded_is_refused_with_status_1() {
    let scratch = Scratch::new("refused");
    let show = scratch.path("show");
    let output = anyway(&["record", &show, &scratch.path("none.sdp")])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(!Path::new(&show).exists());
    // Neither a stream nor --all.
    let output = anyway(&["record", &show]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}
