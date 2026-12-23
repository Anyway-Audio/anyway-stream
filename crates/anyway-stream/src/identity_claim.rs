// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A PTP clock's lasting identity, shared out between the programs on one
//! machine.
//!
//! A clock that may serve takes its identity from the network card's
//! hardware address and its PTP domain, so that other devices see the same
//! clock at every start: the local-plan identity of
//! [`anyway_conformance::identity`], an ELI on the Administrator CID
//! 3A-A3-F8 (IEEE 802-2024) with 40 bits hashed from the address, the
//! domain and the slot (IEEE 1588-2019 7.5.2.2.1: the first three octets
//! are a CID). It replaces the 2008 form, the card's address with FF-FE in
//! the middle, whose first three octets are the card maker's OUI, not
//! this program's. The hash is keyed with the machine's ID
//! ([`IdentityKey`]), so every account and service on a machine gets the
//! same identity for a card, and the card's address cannot be read off
//! it. Two programs on one machine and
//! one card (`anyway card` and an Anyway Route engine, or two engines)
//! must not both announce that identity: the network would see one clock
//! with two minds. So the first takes the card's own identity and holds a
//! lock on a small file for as long as it runs; the next finds the lock
//! held and takes the identity of the next slot, which is also lasting
//! (the same each time, given the same order of starting), and so on.
//! The lock is the system's own (`flock` on Unix, a file opened with no
//! sharing on Windows), so a program that dies, however it dies, frees
//! its slot.
//!
//! Limits: the lock files live in the system's temporary directory, so
//! programs with different temporary directories (two users on Windows
//! or macOS, a service with a private `/tmp`, a container) do not see
//! each other and may share an identity: give `--clock-id` there. On
//! Linux with `fs.protected_regular` set (Fedora, systemd), a file made
//! by another user cannot be opened, so that slot reads as held: safe,
//! but the second user's identity is then not the same each run. A lock
//! file removed while its program runs (a cleaner of `/tmp`, after days
//! of age) frees its slot for the next program, which would then share
//! the identity: not guarded against. A slot that cannot be checked is
//! skipped; when none can be, the clock falls back to an
//! identity unique to its run, and says so.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use anyway_conformance::identity::LocalIdentity;
use anyway_stream_proto::ptp::ClockIdentity;

/// How many programs on one card get a lasting identity; the 17th and
/// later get one unique to their run.
const SLOTS: u8 = 16;

/// A slot held for as long as this value lives (and, should the program
/// die, for as long as the system keeps its file open).
#[derive(Debug)]
pub(crate) struct Claim {
    _file: File,
}

/// The identity of slot `slot` on the card with hardware address `mac`
/// in PTP domain `domain`: the local-plan identity with the slot as its
/// salt, so slot 0 is the one the duplicate rule starts from.
/// `key` is the secret [`install_key`] gives, or `None` for the built-in
/// public key.
pub(crate) fn identity_in_slot(
    mac: [u8; 6],
    domain: u8,
    slot: u8,
    key: Option<[u8; 16]>,
) -> ClockIdentity {
    let mut local = LocalIdentity::new(mac, domain).with_slot(u32::from(slot));
    if let Some(key) = key {
        local = local.with_key(key);
    }
    ClockIdentity(local.identity().0)
}

/// Which secret keys the hash a lasting identity is made with
/// ([`crate::ptp_service::PtpService::identity_key`]). Without a secret,
/// anyone who guesses the card's address can check the guess against the
/// identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdentityKey {
    /// The system's own machine ID, the same for every account, service
    /// and program on the machine: `/etc/machine-id` on Linux, the
    /// hardware UUID on macOS, `MachineGuid` on Windows. It is read, never
    /// written, and never sent: only used as the key.
    Machine,
    /// A secret kept in this account's state directory, where the system
    /// has no machine ID: another account gets another identity, and so
    /// does a container whose files do not last.
    Account,
    /// The key built into the program, the same everywhere: neither of the
    /// others could be had.
    Public,
}

impl std::fmt::Display for IdentityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            IdentityKey::Machine => "this machine's ID",
            IdentityKey::Account => "a secret kept for this account (clock-identity.key)",
            IdentityKey::Public => "the built-in public key (no secret could be had)",
        })
    }
}

/// The name of the secret's file in the state directory.
const KEY_FILE: &str = "clock-identity.key";

/// The key of the identity's hash, and where it is from: the machine's
/// ID, else the account's file (`$XDG_STATE_HOME/anyway` or
/// `~/.local/state/anyway` on Linux and other Unix, `~/Library/Application
/// Support/anyway` on macOS, `%LOCALAPPDATA%\anyway` on Windows), else
/// `None`, the built-in public key. Read once a run.
pub(crate) fn install_key() -> (Option<[u8; 16]>, IdentityKey) {
    // Unit tests neither read this machine's ID nor write to the
    // account's state directory.
    if cfg!(test) {
        return (Some([0x11; 16]), IdentityKey::Machine);
    }
    static KEY: std::sync::OnceLock<(Option<[u8; 16]>, IdentityKey)> = std::sync::OnceLock::new();
    *KEY.get_or_init(|| choose_key(machine_id(), || install_key_in(&state_dir()?)))
}

fn choose_key(
    machine: Option<[u8; 16]>,
    account: impl FnOnce() -> Option<[u8; 16]>,
) -> (Option<[u8; 16]>, IdentityKey) {
    if machine.is_some() {
        return (machine, IdentityKey::Machine);
    }
    match account() {
        Some(key) => (Some(key), IdentityKey::Account),
        None => (None, IdentityKey::Public),
    }
}

/// The system's machine ID, if it has one.
fn machine_id() -> Option<[u8; 16]> {
    #[cfg(target_os = "linux")]
    return ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .iter()
        .find_map(|path| parse_machine_id(&std::fs::read_to_string(path).ok()?));
    #[cfg(target_os = "macos")]
    return crate::net::machine_uuid().filter(|id| *id != [0; 16]);
    #[cfg(windows)]
    return parse_machine_id(&crate::windows::machine::machine_guid()?);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    None
}

/// 32 hexadecimal digits, with or without a GUID's dashes and braces.
/// Nothing else is an ID: a machine not set up yet has an empty file or
/// the word `uninitialized`. All zeros is none either.
#[cfg(any(target_os = "linux", windows, test))]
fn parse_machine_id(text: &str) -> Option<[u8; 16]> {
    let digits: Vec<u8> = text
        .trim()
        .chars()
        .filter(|c| !matches!(c, '-' | '{' | '}'))
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    let id: [u8; 16] = digits
        .chunks(2)
        .map(|pair| pair[0] << 4 | pair.get(1).copied().unwrap_or(0))
        .collect::<Vec<u8>>()
        .try_into()
        .ok()?;
    (digits.len() == 32 && id != [0; 16]).then_some(id)
}

fn state_dir() -> Option<std::path::PathBuf> {
    let env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    #[cfg(target_os = "macos")]
    let base = env("HOME").map(|h| Path::new(&h).join("Library/Application Support"));
    #[cfg(windows)]
    let base = env("LOCALAPPDATA").map(std::path::PathBuf::from);
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = env("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(".local/state")));
    base.map(|b| b.join("anyway"))
}

/// The secret in `dir`: read if a whole one is there, else made from the
/// system's random source and kept, readable by this account only. It is
/// written under a name of its own and then given its place, so no
/// program ever reads half of one; a file that does not hold one (cut
/// short by a full disk or a crash, or something else's) is replaced.
/// `None` when it can be neither read nor kept.
pub(crate) fn install_key_in(dir: &Path) -> Option<[u8; 16]> {
    use std::io::Write;
    let path = dir.join(KEY_FILE);
    let read = || -> Option<[u8; 16]> { std::fs::read(&path).ok()?.try_into().ok() };
    if let Some(key) = read() {
        return Some(key);
    }
    std::fs::create_dir_all(dir).ok()?;
    let key: [u8; 16] = system_random()?;
    let own: [u8; 8] = system_random()?;
    let new = dir.join(format!("{KEY_FILE}.{:016x}", u64::from_be_bytes(own)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&new)
        .and_then(|mut file| file.write_all(&key).and_then(|()| file.sync_all()));
    // A link fails where a file is, so of two programs starting at once
    // the first one's secret stays and both read it. A rename replaces
    // what is no secret, or serves where there are no hard links.
    if written.is_ok() && (std::fs::hard_link(&new, &path).is_err() && read().is_none()) {
        let _ = std::fs::rename(&new, &path);
    }
    let _ = std::fs::remove_file(&new);
    read()
}

/// Bytes from the system's random source; `None` when it gives none.
pub(crate) fn system_random<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes)
}

/// The lasting identity for the card with hardware address `mac` in
/// `domain`: the first slot nobody holds, with the claim on it. `dir`
/// holds the lock files, one set a card whatever the domain. `None` when
/// the slots are all held, or none can be checked.
pub(crate) fn claim_in(
    dir: &Path,
    mac: [u8; 6],
    domain: u8,
    key: Option<[u8; 16]>,
) -> Option<(ClockIdentity, Claim)> {
    for slot in 0..SLOTS {
        let name = format!(
            "anyway-ptp-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}-{slot}.lock",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
        match try_lock(&dir.join(name)) {
            Ok(Some(file)) => {
                return Some((
                    identity_in_slot(mac, domain, slot, key),
                    Claim { _file: file },
                ));
            }
            // Held, or a slot that cannot be used (a link or a directory
            // left in its place, a full disk): the next one, so that one
            // odd file does not take every lasting identity away.
            Ok(None) | Err(_) => continue,
        }
    }
    None
}

/// Opens `path` (made if need be) and locks it: `Ok(None)` when another
/// holds it, or it belongs to another user who does not let this one
/// open it.
#[cfg(unix)]
fn try_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;

    let file = match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o666)
        // Never follow a link someone left in a shared directory.
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
        Err(error) => return Err(error),
    };
    // So that another user's program can lock it too (the umask took
    // bits off at creation); best effort, only the owner may change it.
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o666));
    // SAFETY: flock on a descriptor `file` keeps open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(windows)]
fn try_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;

    /// ERROR_SHARING_VIOLATION: another handle holds the file open.
    const SHARING_VIOLATION: i32 = 32;
    // A scanner or indexer may hold the file open for a moment: look a
    // few times before taking the slot to be held by another clock.
    for attempt in 0..5 {
        match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            // No sharing: while this handle is open, no other can be.
            .share_mode(0)
            .open(path)
        {
            Ok(file) => return Ok(Some(file)),
            Err(error)
                if error.raw_os_error() == Some(SHARING_VIOLATION)
                    || error.kind() == io::ErrorKind::PermissionDenied =>
            {
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

#[cfg(not(any(unix, windows)))]
fn try_lock(_path: &Path) -> io::Result<Option<File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no file locks on this system",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x00, 0x1b, 0x21, 0xaa, 0xbb, 0xcc];

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("anyway-claim-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_first_program_takes_the_cards_own_identity() {
        let dir = scratch("first");
        let (id, _claim) = claim_in(&dir, MAC, 0, None).unwrap();
        assert_eq!(id.0, LocalIdentity::new(MAC, 0).identity().0);
        // An ELI on the Administrator CID 3A-A3-F8, no FF-FE in it.
        assert_eq!(id.0[..3], [0x3a, 0xa3, 0xf8]);
        assert_ne!((id.0[3], id.0[4]), (0xff, 0xfe));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The golden identity of the design (Anyway Base's docs/design/conformance.md):
    /// a synthetic card, domain 0, slot 0.
    #[test]
    fn the_identity_is_the_local_plans() {
        let synthetic = [0x02, 0, 0, 0, 0, 0x01];
        assert_eq!(
            identity_in_slot(synthetic, 0, 0, None).0,
            [0x3a, 0xa3, 0xf8, 0x8f, 0x11, 0xbe, 0xf6, 0x2c]
        );
        // Another domain is another clock.
        assert_ne!(
            identity_in_slot(synthetic, 0, 0, None),
            identity_in_slot(synthetic, 110, 0, None)
        );
    }

    #[test]
    fn a_second_program_on_the_card_takes_another_lasting_identity() {
        let dir = scratch("second");
        let (first, one) = claim_in(&dir, MAC, 0, None).unwrap();
        let (second, two) = claim_in(&dir, MAC, 0, None).unwrap();
        assert_ne!(first, second);
        // Not the card's, yet made from it: the same card, the same slot.
        assert_eq!(second, identity_in_slot(MAC, 0, 1, None));
        assert_eq!(second.0[..3], [0x3a, 0xa3, 0xf8]);
        // A slot freed is the next one's again, so identities last.
        drop(one);
        let (again, _three) = claim_in(&dir, MAC, 0, None).unwrap();
        assert_eq!(again, first);
        drop(two);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn another_card_has_its_own_slots() {
        let dir = scratch("cards");
        let (_a, _one) = claim_in(&dir, MAC, 0, None).unwrap();
        let other = [0x00, 0x1b, 0x21, 0xaa, 0xbb, 0xcd];
        let (b, _two) = claim_in(&dir, other, 0, None).unwrap();
        assert_eq!(b, identity_in_slot(other, 0, 0, None));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn no_two_slots_share_an_identity_and_none_is_left_over() {
        let ids: std::collections::HashSet<_> = (0..SLOTS)
            .map(|slot| identity_in_slot(MAC, 0, slot, None))
            .collect();
        assert_eq!(ids.len(), usize::from(SLOTS));
        let dir = scratch("full");
        let held: Vec<_> = (0..SLOTS)
            .map(|_| claim_in(&dir, MAC, 0, None).unwrap())
            .collect();
        assert!(claim_in(&dir, MAC, 0, None).is_none());
        drop(held);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_slot_with_a_directory_in_its_place_is_skipped() {
        let dir = scratch("odd");
        let name = format!(
            "anyway-ptp-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}-0.lock",
            MAC[0], MAC[1], MAC[2], MAC[3], MAC[4], MAC[5]
        );
        std::fs::create_dir(dir.join(name)).unwrap();
        let (id, _claim) = claim_in(&dir, MAC, 0, None).unwrap();
        assert_eq!(id, identity_in_slot(MAC, 0, 1, None));
        std::fs::remove_dir_all(dir).ok();
    }

    /// Review #157, finding 2, and #160, B5: this account's secret is made
    /// once, kept owner-only, read back the same, and changes the identity.
    #[test]
    fn the_install_secret_is_made_once_and_kept() {
        let dir = scratch("key");
        let key = install_key_in(&dir).expect("made");
        assert_eq!(install_key_in(&dir), Some(key));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
        assert_ne!(
            identity_in_slot(MAC, 0, 0, Some(key)),
            identity_in_slot(MAC, 0, 0, None)
        );
        // Nothing but the secret is left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Review of #160, B5: a file cut short was read as "no secret" for
    /// good, and the public key taken without a word.
    #[test]
    fn a_secret_cut_short_is_made_again() {
        let dir = scratch("key-short");
        for held in [&b""[..], b"short", &[7; 17]] {
            std::fs::write(dir.join(KEY_FILE), held).unwrap();
            let key = install_key_in(&dir).expect("made again");
            assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), key);
            assert_eq!(install_key_in(&dir), Some(key));
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Programs starting at once end with one secret.
    #[test]
    fn programs_starting_at_once_share_one_secret() {
        for round in 0..20 {
            let dir = scratch(&format!("key-race-{round}"));
            let keys: Vec<_> = std::thread::scope(|s| {
                let all: Vec<_> = (0..8).map(|_| s.spawn(|| install_key_in(&dir))).collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert!(keys[0].is_some());
            assert!(keys.iter().all(|k| *k == keys[0]), "{keys:?}");
            std::fs::remove_dir_all(dir).ok();
        }
    }

    /// Review of #160, B5: one place for the whole machine, before the
    /// account's.
    #[test]
    fn the_machines_id_comes_before_the_accounts_secret() {
        let id = parse_machine_id("0123456789abcdef0123456789abcdef\n").unwrap();
        assert_eq!(id[..4], [0x01, 0x23, 0x45, 0x67]);
        assert_eq!(
            parse_machine_id("{01234567-89AB-CDEF-0123-456789ABCDEF}"),
            Some(id)
        );
        for none in [
            "",
            "uninitialized\n",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "00000000000000000000000000000000",
        ] {
            assert_eq!(parse_machine_id(none), None, "{none:?}");
        }
        assert_eq!(
            choose_key(Some(id), || panic!("not looked at")),
            (Some(id), IdentityKey::Machine)
        );
        let kept = Some([9; 16]);
        assert_eq!(choose_key(None, || kept), (kept, IdentityKey::Account));
        assert_eq!(choose_key(None, || None), (None, IdentityKey::Public));
    }

    #[test]
    fn a_directory_that_cannot_be_used_gives_no_identity() {
        let dir = scratch("missing").join("not-there");
        assert!(claim_in(&dir, MAC, 0, None).is_none());
        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }
}
