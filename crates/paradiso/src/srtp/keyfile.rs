// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The pre-shared key of authenticated audio, and the file that holds it.
//!
//! A key is 32 bytes from the system's random source and a name the user
//! chooses. The name travels in each MIKEY message (RFC 3830 section 6.7,
//! the initiator's ID) so a receiver holding several keys can pick the one
//! meant; the key never leaves the file except as derived keys. The file is
//! text, three lines:
//!
//! ```text
//! paradiso-key 1
//! name: studio-a
//! key: <64 hexadecimal digits>
//! ```
//!
//! It is created with mode 0600 and never overwritten. On Unix a file that
//! any other user may read or write (any group or other permission bit) is
//! refused when read, with the reason and the remedy said, as are a
//! symbolic link, anything but a regular file (opened without blocking,
//! so a FIFO cannot hang the reader), and a file another user owns. A key is never
//! printed, never in `Debug` output, never taken from a command line (a
//! path is), and wiped from memory when dropped, as is every buffer that
//! held its text.
//!
//! For operators: the file must be owned by the user that runs the
//! program. Even root cannot read a service user's key file this way;
//! run the program as the file's owner, or give it a copy it owns.

#![cfg_attr(not(test), allow(dead_code))]

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use zeroize::Zeroize;

/// The key's length in bytes.
pub(crate) const PSK_LEN: usize = 32;
/// The longest key name, in bytes.
pub(crate) const MAX_NAME_LEN: usize = 64;
/// The largest key file read: the three lines with the longest name are
/// well under this.
pub(crate) const MAX_FILE_LEN: usize = 512;

const MAGIC: &str = "paradiso-key 1";

/// A pre-shared key and its name. The key is wiped when dropped and never
/// printed: `Debug` shows the name only.
pub(crate) struct Psk {
    name: String,
    key: [u8; PSK_LEN],
}

/// Why a key file could not be written or read. No variant holds key
/// material.
#[derive(Debug)]
pub(crate) enum KeyFileError {
    /// The file exists; a key file is never overwritten.
    Exists,
    /// Other users may read or write the file (its Unix mode is given).
    Exposed { mode: u32 },
    /// The path is a symbolic link: a key file is read only where it is.
    Link,
    /// Owned by another user (its uid is given) than the one reading it.
    NotOwner { uid: u32 },
    /// Not a regular file.
    NotAFile,
    /// Longer than [`MAX_FILE_LEN`].
    TooLarge,
    /// Not in the format; says which part.
    Format(&'static str),
    /// A name that is empty, too long, or has a character other than
    /// ASCII letters, digits, `.`, `_` and `-`.
    BadName,
    /// The system's random source failed.
    Random,
    /// Reading or writing failed.
    Io(io::Error),
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyFileError::Exists => write!(f, "the file exists; a key file is never overwritten"),
            KeyFileError::Link => {
                write!(f, "refused: a symbolic link; give the key file's own path")
            }
            KeyFileError::NotOwner { uid } => write!(
                f,
                "refused: the key file is owned by user {uid}, not by the user reading it"
            ),
            KeyFileError::Exposed { mode } => write!(
                f,
                "refused: other users may read or write this key file (mode {:04o}); \
                 make it readable by its owner only (chmod 600)",
                mode & 0o7777
            ),
            KeyFileError::NotAFile => write!(f, "not a regular file"),
            KeyFileError::TooLarge => write!(f, "longer than {MAX_FILE_LEN} bytes: not a key file"),
            KeyFileError::Format(what) => write!(f, "not a Paradiso key file: {what}"),
            KeyFileError::BadName => write!(
                f,
                "a key name is 1 to {MAX_NAME_LEN} ASCII letters, digits, '.', '_' or '-'"
            ),
            KeyFileError::Random => write!(f, "the system's random source failed"),
            KeyFileError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for KeyFileError {
    fn from(e: io::Error) -> Self {
        KeyFileError::Io(e)
    }
}

/// Whether `name` may name a key.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Psk {
    /// A new key named `name`, from the system's random source.
    pub(crate) fn generate(name: &str) -> Result<Self, KeyFileError> {
        let mut key = [0u8; PSK_LEN];
        let made = getrandom::fill(&mut key).map_err(|_| KeyFileError::Random);
        let psk = made.and_then(|()| Self::from_bytes(name, &key));
        key.zeroize();
        psk
    }

    /// A key from its bytes (for tests, and later for keys given over a
    /// control protocol).
    pub(crate) fn from_bytes(name: &str, key: &[u8; PSK_LEN]) -> Result<Self, KeyFileError> {
        if !valid_name(name) {
            return Err(KeyFileError::BadName);
        }
        Ok(Self {
            name: name.to_owned(),
            key: *key,
        })
    }

    /// The key's name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The key's bytes, for key derivation only.
    pub(crate) fn key(&self) -> &[u8; PSK_LEN] {
        &self.key
    }
}

impl Drop for Psk {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl fmt::Debug for Psk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Psk")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Writes `psk` to a new file at `path`, mode 0600 on Unix. Refuses
/// ([`KeyFileError::Exists`]) if anything is at `path`.
pub(crate) fn write_new(path: &Path, psk: &Psk) -> Result<(), KeyFileError> {
    let mut text = [0u8; MAX_FILE_LEN];
    let n = render(psk, &mut text);
    let mut options = std::fs::OpenOptions::new();
    // create_new: fails if anything, a link included, is at the path.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            text.zeroize();
            return Err(KeyFileError::Exists);
        }
        Err(e) => {
            text.zeroize();
            return Err(e.into());
        }
    };
    let written = file.write_all(&text[..n]).and_then(|()| file.sync_all());
    text.zeroize();
    if let Err(e) = written {
        // Not left half written (a later run would refuse to overwrite
        // it), but only if what is at the path is still the file made.
        remove_if_same(path, &file);
        return Err(e.into());
    }
    Ok(())
}

/// Removes `path` if it is still the file `made` (same device and inode),
/// returning whether it did. Elsewhere than Unix, where that cannot be
/// told, it is left (and the error that led here is reported).
fn remove_if_same(path: &Path, made: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(ours), Ok(there)) = (made.metadata(), std::fs::symlink_metadata(path)) else {
            return false;
        };
        if ours.dev() == there.dev() && ours.ino() == there.ino() {
            return std::fs::remove_file(path).is_ok();
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = (path, made);
        false
    }
}

/// Whether a file owned by `uid` may be read as a key by the effective
/// user `euid`: only its own.
fn owned_by(uid: u32, euid: u32) -> bool {
    uid == euid
}

/// The file's text for `psk` into `out`; returns its length.
fn render(psk: &Psk, out: &mut [u8; MAX_FILE_LEN]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut n = 0;
    let mut put = |bytes: &[u8]| {
        out[n..n + bytes.len()].copy_from_slice(bytes);
        n += bytes.len();
    };
    put(MAGIC.as_bytes());
    put(b"\nname: ");
    put(psk.name.as_bytes());
    put(b"\nkey: ");
    for &b in &psk.key {
        put(&[HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]]);
    }
    put(b"\n");
    n
}

/// Reads the key file at `path`.
pub(crate) fn read(path: &Path) -> Result<Psk, KeyFileError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Not through a symbolic link, and without waiting on a FIFO or a
    // device; on a regular file O_NONBLOCK changes nothing (POSIX), so it
    // is left set.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = match options.open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(KeyFileError::Link),
        Err(e) => return Err(e.into()),
    };
    // Judged on the file opened, not on the path again.
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(KeyFileError::NotAFile);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if !owned_by(meta.uid(), euid) {
            return Err(KeyFileError::NotOwner { uid: meta.uid() });
        }
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(KeyFileError::Exposed { mode });
        }
    }
    if meta.len() > MAX_FILE_LEN as u64 {
        return Err(KeyFileError::TooLarge);
    }
    let mut text = [0u8; MAX_FILE_LEN + 1];
    let mut n = 0;
    let mut limited = file.take(MAX_FILE_LEN as u64 + 1);
    let result = loop {
        match limited.read(&mut text[n..]) {
            Ok(0) => break Ok(()),
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
        if n == text.len() {
            break Ok(());
        }
    };
    let psk = match result {
        Err(e) => Err(e.into()),
        // Grown since it was looked at.
        Ok(()) if n > MAX_FILE_LEN => Err(KeyFileError::TooLarge),
        Ok(()) => parse(&text[..n]),
    };
    text.zeroize();
    psk
}

/// Reads a key file's text.
pub(crate) fn parse(text: &[u8]) -> Result<Psk, KeyFileError> {
    if text.len() > MAX_FILE_LEN {
        return Err(KeyFileError::TooLarge);
    }
    let text = std::str::from_utf8(text).map_err(|_| KeyFileError::Format("not text"))?;
    // One final line end may follow the last line; nothing else.
    let text = text
        .strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(text);
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    if lines.next() != Some(MAGIC) {
        return Err(KeyFileError::Format(
            "the first line is not `paradiso-key 1`",
        ));
    }
    let name = lines
        .next()
        .and_then(|l| l.strip_prefix("name: "))
        .ok_or(KeyFileError::Format("the second line is not `name: NAME`"))?;
    if !valid_name(name) {
        return Err(KeyFileError::BadName);
    }
    let digits = lines
        .next()
        .and_then(|l| l.strip_prefix("key: "))
        .ok_or(KeyFileError::Format(
            "the third line is not `key: ` and 64 hexadecimal digits",
        ))?;
    if lines.next().is_some() {
        return Err(KeyFileError::Format("more than three lines"));
    }
    let digits = digits.as_bytes();
    if digits.len() != 2 * PSK_LEN {
        return Err(KeyFileError::Format("the key is not 64 hexadecimal digits"));
    }
    let mut key = [0u8; PSK_LEN];
    let mut ok = true;
    for (k, pair) in key.iter_mut().zip(digits.chunks(2)) {
        let (hi, lo) = (hex_value(pair[0]), hex_value(pair[1]));
        ok &= hi < 16 && lo < 16;
        *k = hi << 4 | (lo & 15);
    }
    let psk = if ok {
        Psk::from_bytes(name, &key)
    } else {
        Err(KeyFileError::Format("the key is not 64 hexadecimal digits"))
    };
    key.zeroize();
    psk
}

/// A hexadecimal digit's value, or 16 for anything else.
fn hex_value(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A directory of the test's own (as the crate's other tests make
    /// theirs), made empty, mode 0700; removed when dropped. Only test keys
    /// go in it.
    struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(test: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("paradiso-keyfile-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).unwrap();
        Scratch(dir)
    }

    const KEY: [u8; PSK_LEN] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f, 0xf0, 0xe1, 0xd2, 0xc3, 0xb4, 0xa5, 0x96, 0x87, 0x78, 0x69, 0x5a, 0x4b, 0x3c, 0x2d,
        0x1e, 0x0f,
    ];
    const TEXT: &str = "paradiso-key 1\n\
        name: studio-a\n\
        key: 000102030405060708090a0b0c0d0e0ff0e1d2c3b4a5968778695a4b3c2d1e0f\n";

    #[test]
    fn a_key_file_round_trips() {
        let dir = scratch("round_trip");
        let path = dir.join("studio-a.key");
        let psk = Psk::from_bytes("studio-a", &KEY).unwrap();
        write_new(&path, &psk).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TEXT);
        let back = read(&path).unwrap();
        assert_eq!(back.name(), "studio-a");
        assert_eq!(back.key(), &KEY);
    }

    #[test]
    fn generated_keys_differ_and_round_trip() {
        let dir = scratch("generated");
        let a = Psk::generate("a").unwrap();
        let b = Psk::generate("a").unwrap();
        assert_ne!(a.key(), b.key());
        write_new(&dir.join("a.key"), &a).unwrap();
        assert_eq!(read(&dir.join("a.key")).unwrap().key(), a.key());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_key_file_has_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode");
        let path = dir.join("k");
        write_new(&path, &Psk::from_bytes("k", &KEY).unwrap()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn an_existing_file_is_never_overwritten() {
        let dir = scratch("overwrite");
        let path = dir.join("k");
        std::fs::write(&path, b"precious").unwrap();
        let psk = Psk::from_bytes("k", &KEY).unwrap();
        assert!(matches!(write_new(&path, &psk), Err(KeyFileError::Exists)));
        assert_eq!(std::fs::read(&path).unwrap(), b"precious");
        // Nor a second key over the first.
        let path = dir.join("k2");
        write_new(&path, &psk).unwrap();
        let other = Psk::from_bytes("k", &[7; PSK_LEN]).unwrap();
        assert!(matches!(
            write_new(&path, &other),
            Err(KeyFileError::Exists)
        ));
        assert_eq!(read(&path).unwrap().key(), &KEY);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_may_read_or_write_is_refused_with_the_remedy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("exposed");
        let path = dir.join("k");
        write_new(&path, &Psk::from_bytes("k", &KEY).unwrap()).unwrap();
        for mode in [0o644, 0o640, 0o604, 0o620, 0o602, 0o610, 0o601, 0o666] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let e = read(&path).unwrap_err();
            assert!(matches!(e, KeyFileError::Exposed { .. }), "{mode:o}: {e}");
            let text = e.to_string();
            assert!(text.contains(&format!("{mode:04o}")), "{text}");
            assert!(text.contains("chmod 600"), "{text}");
        }
        for mode in [0o600, 0o400] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(read(&path).is_ok(), "{mode:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let dir = scratch("fifo");
        let path = dir.join("fifo");
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Opened without blocking; refused as not a regular file.
        assert!(matches!(read(&path), Err(KeyFileError::NotAFile)));
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_refused_even_to_a_good_key_file() {
        let dir = scratch("symlink");
        let real = dir.join("real");
        write_new(&real, &Psk::from_bytes("k", &KEY).unwrap()).unwrap();
        assert!(read(&real).is_ok());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let e = read(&link).unwrap_err();
        assert!(matches!(e, KeyFileError::Link), "{e}");
        // And a key is not written through one either.
        let dangling = dir.join("dangling");
        std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).unwrap();
        let psk = Psk::from_bytes("k", &KEY).unwrap();
        assert!(matches!(
            write_new(&dangling, &psk),
            Err(KeyFileError::Exists)
        ));
        assert!(!dir.join("nowhere").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_another_user_owns_is_refused() {
        // Files of another owner cannot be made without privilege here, so
        // the rule is tested on its own, then on a file this user owns.
        assert!(owned_by(1000, 1000));
        assert!(!owned_by(0, 1000));
        assert!(!owned_by(1001, 1000));
        let e = KeyFileError::NotOwner { uid: 0 };
        assert!(e.to_string().contains("owned by user 0"), "{e}");
        let dir = scratch("owner");
        let path = dir.join("k");
        write_new(&path, &Psk::from_bytes("k", &KEY).unwrap()).unwrap();
        assert!(read(&path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_removes_only_the_file_it_made() {
        let dir = scratch("unlink");
        let path = dir.join("k");
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        // Still the file made: removed.
        assert!(remove_if_same(&path, &made));
        assert!(!path.exists());
        // Replaced by another file meanwhile: left alone.
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let other = dir.join("other");
        std::fs::write(&other, b"someone else's").unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert!(!remove_if_same(&path, &made));
        assert_eq!(std::fs::read(&path).unwrap(), b"someone else's");
    }

    #[test]
    fn fuzz_the_key_file_parser_with_any_bytes() {
        // As a fuzz target would drive it: arbitrary bytes, and text made
        // of the format's own pieces in random order and number.
        let pieces: [&[u8]; 9] = [
            b"paradiso-key 1",
            b"name: ",
            b"key: ",
            b"studio-a",
            b"0123456789abcdef",
            b"\n",
            b"\r\n",
            b" ",
            b"\xff",
        ];
        let mut x = 0xf022_4e1f_u64;
        for _ in 0..200_000 {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let mut bytes = Vec::new();
            for k in 0..(r % 12) {
                bytes.extend_from_slice(pieces[((r >> (4 * k)) % 9) as usize]);
            }
            if r & 1 == 1 {
                bytes.extend((0..(r >> 56) as usize).map(|i| (r >> (i % 57)) as u8));
            }
            if let Ok(psk) = parse(&bytes) {
                assert!(valid_name(psk.name()));
            }
        }
    }

    #[test]
    fn a_directory_or_a_long_file_is_not_a_key_file() {
        let dir = scratch("not_a_file");
        assert!(matches!(read(&dir), Err(KeyFileError::NotAFile)));
        let path = dir.join("long");
        std::fs::write(&path, vec![b'a'; MAX_FILE_LEN + 1]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(matches!(read(&path), Err(KeyFileError::TooLarge)));
        assert!(matches!(
            read(&dir.join("missing")),
            Err(KeyFileError::Io(_))
        ));
    }

    #[test]
    fn the_format_is_read_strictly() {
        assert_eq!(parse(TEXT.as_bytes()).unwrap().key(), &KEY);
        // CRLF line ends, upper-case hex, and no final line end are taken.
        let crlf = TEXT
            .replace('\n', "\r\n")
            .to_uppercase()
            .replace("PARADISO-KEY", "paradiso-key")
            .replace("NAME: STUDIO-A", "name: studio-a")
            .replace("KEY: ", "key: ");
        assert_eq!(parse(crlf.as_bytes()).unwrap().key(), &KEY);
        assert_eq!(parse(TEXT.trim_end().as_bytes()).unwrap().key(), &KEY);
        let bad = [
            TEXT.replace("paradiso-key 1", "paradiso-key 2"),
            TEXT.replace("name: ", "name:"),
            TEXT.replace("name: studio-a", "name: studio a"),
            TEXT.replace("name: studio-a", "name: "),
            TEXT.replace(
                "name: studio-a",
                &format!("name: {}", "n".repeat(MAX_NAME_LEN + 1)),
            ),
            TEXT.replace("key: 00", "key: 0"),
            TEXT.replace("key: 00", "key: 0g"),
            TEXT.replace("0f\n", "0f00\n"),
            TEXT.replace("key: ", "key:  "),
            format!("{TEXT}extra\n"),
            format!("{TEXT}\n"),
            TEXT.lines().take(2).collect::<Vec<_>>().join("\n"),
            String::new(),
            "\u{0}".repeat(40),
        ];
        for text in bad {
            assert!(parse(text.as_bytes()).is_err(), "{text:?}");
        }
        // Not UTF-8.
        assert!(parse(&[0xff; 100]).is_err());
    }

    #[test]
    fn names_are_checked() {
        for good in ["a", "studio-a", "Studio_A.2", &"n".repeat(MAX_NAME_LEN)] {
            assert!(Psk::from_bytes(good, &KEY).is_ok(), "{good}");
        }
        for bad in ["", "a b", "a:b", "a\n", "é", &"n".repeat(MAX_NAME_LEN + 1)] {
            assert!(
                matches!(Psk::from_bytes(bad, &KEY), Err(KeyFileError::BadName)),
                "{bad}"
            );
        }
    }

    #[test]
    fn neither_debug_nor_an_error_shows_the_key() {
        let psk = Psk::from_bytes("studio-a", &KEY).unwrap();
        let debug = format!("{psk:?}");
        assert!(debug.contains("studio-a"));
        let hex = "000102030405060708090a0b0c0d0e0f";
        assert!(!debug.to_lowercase().contains(hex), "{debug}");
        assert!(!debug.contains("0, 1, 2, 3"), "{debug}");
        // A key line with one bad digit: the error does not echo the line.
        let e = parse(TEXT.replace("1e0f", "1e0z").as_bytes()).unwrap_err();
        assert!(!e.to_string().contains("0102"), "{e}");
    }

    #[test]
    fn parsing_cuts_and_random_bytes_never_panics() {
        for cut in 0..=TEXT.len() {
            let _ = parse(&TEXT.as_bytes()[..cut]);
        }
        let mut x = 0x5eed_04e1_u64;
        for _ in 0..20_000 {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let mut bytes = TEXT.as_bytes().to_vec();
            let at = (r % bytes.len() as u64) as usize;
            bytes[at] = (r >> 32) as u8;
            if r & 1 == 0 {
                bytes.truncate(((r >> 8) % bytes.len() as u64) as usize);
            }
            let _ = parse(&bytes);
            let random: Vec<u8> = (0..(r % 200) as usize)
                .map(|i| (r >> (i % 56)) as u8)
                .collect();
            let _ = parse(&random);
        }
    }
}
