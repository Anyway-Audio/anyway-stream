// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Who may open the card's memory, and under what name.
//!
//! The plug-in runs as `_coreaudiod` and the program that owns the card
//! runs as the user at the Mac's screen, so the memory has to be openable
//! by another uid (mode 0666). The name is what keeps it private: each
//! time the plug-in makes the memory it picks a new name with
//! [`ACCESS_RANDOM_BITS`] random bits, creates it exclusively, and gives
//! the name only through a device property that answers the console
//! user's programs alone (see `docs/design/card-access.md`).
//!
//! [`AccessName`] holds such a name. Its `Debug` and `Display` withhold
//! the random part, so neither a log line, a panic message nor a crash
//! report can carry it; only [`AccessName::as_str`] gives it, for
//! `shm_open`.

/// What every name the plug-in makes starts with.
pub const ACCESS_PREFIX: &str = "/anyway-card.";
/// Random bytes in a name.
pub const ACCESS_RANDOM_BYTES: usize = 12;
/// Random bits in a name.
pub const ACCESS_RANDOM_BITS: u32 = ACCESS_RANDOM_BYTES as u32 * 8;
/// Characters in a whole name: the prefix, then 6 bits a character.
pub const ACCESS_NAME_LEN: usize = ACCESS_PREFIX.len() + ACCESS_RANDOM_BYTES * 4 / 3;
/// The longest POSIX shared memory name macOS takes (`PSHMNAMLEN` in
/// <sys/posix_shm.h>).
pub const SHM_NAME_MAX: usize = 31;
/// The one fixed name earlier plug-ins (layout 2 and before) used. A
/// plug-in of this layout never shares memory under it.
pub const LEGACY_SHM_NAME: &str = "/anyway-card";

/// Bytes of the one-time pad an engine sends with each `pdAc` request
/// (the property's qualifier): the plug-in answers with the name padded by
/// it, so the answer is worth nothing to anyone without this request's pad.
pub const NONCE_BYTES: usize = 32;

const _: () = assert!(ACCESS_NAME_LEN <= SHM_NAME_MAX);
const _: () = assert!(SHM_NAME_MAX <= NONCE_BYTES);
const _: () = assert!(ACCESS_RANDOM_BYTES.is_multiple_of(3));

/// The URL-safe base64 alphabet: nothing a shared memory name refuses.
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// A name of the card's memory. A secret: see the module notes.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessName(String);

impl AccessName {
    /// The name for these random bytes (from `arc4random_buf` in the plug-in).
    pub fn from_random(random: [u8; ACCESS_RANDOM_BYTES]) -> AccessName {
        AccessName::with_prefix(ACCESS_PREFIX, random)
    }

    /// As `from_random` with another prefix: for tests only.
    #[doc(hidden)]
    pub fn with_prefix(prefix: &str, random: [u8; ACCESS_RANDOM_BYTES]) -> AccessName {
        let mut s = String::with_capacity(prefix.len() + ACCESS_RANDOM_BYTES * 4 / 3);
        s.push_str(prefix);
        for chunk in random.as_chunks::<3>().0 {
            let n = u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8 | u32::from(chunk[2]);
            for shift in [18, 12, 6, 0] {
                s.push(ALPHABET[(n >> shift) as usize & 63] as char);
            }
        }
        AccessName(s)
    }

    /// The name if `text` is one the plug-in makes: the prefix, then
    /// exactly the right number of characters of the alphabet.
    pub fn parse(text: &str) -> Option<AccessName> {
        let tail = text.strip_prefix(ACCESS_PREFIX)?;
        let right = text.len() == ACCESS_NAME_LEN && tail.bytes().all(|c| ALPHABET.contains(&c));
        right.then(|| AccessName(text.to_string()))
    }

    /// The whole name, secret part included: only for `shm_open` and
    /// `shm_unlink`. Never log or show it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `name` padded with `nonce`: each byte XOR the nonce's byte at the same
/// place. None for a name longer than the nonce. With a nonce used once,
/// this is a one-time pad: the result alone says nothing of the name.
pub fn wrap_name(name: &[u8], nonce: &[u8; NONCE_BYTES]) -> Option<Vec<u8>> {
    (name.len() <= NONCE_BYTES).then(|| name.iter().zip(nonce).map(|(a, b)| a ^ b).collect())
}

/// The card name that `wrapped` holds under `nonce`: None unless it is
/// exactly a name's length and unpads to a name `AccessName::parse` takes
/// (an answer padded with another request's nonce gives garbage).
pub fn unwrap_name(wrapped: &[u8], nonce: &[u8; NONCE_BYTES]) -> Option<AccessName> {
    if wrapped.len() != ACCESS_NAME_LEN {
        return None;
    }
    let plain: Vec<u8> = wrapped.iter().zip(nonce).map(|(a, b)| a ^ b).collect();
    AccessName::parse(std::str::from_utf8(&plain).ok()?)
}

/// What `Debug` and `Display` show in place of a name.
const WITHHELD: &str = "the card's memory name (withheld)";

impl std::fmt::Debug for AccessName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AccessName({WITHHELD})")
    }
}

impl std::fmt::Display for AccessName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(WITHHELD)
    }
}

/// Whether a program whose effective uid is `client_uid` may have the
/// card's memory while `console_uid` is the user at the Mac's screen.
/// Only that user: never another account, never root, and nobody while
/// the login window has the screen (uid 0) or the console user is not
/// known. A uid that could not be found (None) is refused.
pub fn may_access(client_uid: Option<u32>, console_uid: Option<u32>) -> bool {
    matches!((client_uid, console_uid), (Some(c), Some(k)) if c == k && k != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn random(seed: u8) -> [u8; ACCESS_RANDOM_BYTES] {
        let mut b = [0u8; ACCESS_RANDOM_BYTES];
        for (i, x) in b.iter_mut().enumerate() {
            *x = seed.wrapping_mul(31).wrapping_add(i as u8 * 17);
        }
        b
    }

    #[test]
    fn a_name_fits_the_system_limit_and_carries_96_random_bits() {
        assert_eq!(ACCESS_RANDOM_BYTES * 8, 96);
        assert_eq!(ACCESS_RANDOM_BITS, 96);
        let n = AccessName::from_random(random(1));
        assert_eq!(n.as_str().len(), ACCESS_NAME_LEN);
        const { assert!(ACCESS_NAME_LEN <= SHM_NAME_MAX) };
        assert!(n.as_str().starts_with(ACCESS_PREFIX));
        // 16 characters of a 64-character alphabet: 6 bits each.
        assert_eq!(ACCESS_NAME_LEN - ACCESS_PREFIX.len(), 16);
    }

    #[test]
    fn a_name_uses_only_letters_digits_dash_and_underscore() {
        for seed in 0..=255u8 {
            let n = AccessName::from_random(random(seed));
            let tail = &n.as_str()[ACCESS_PREFIX.len()..];
            assert!(
                tail.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
                "seed {seed}"
            );
        }
        // Every one of the 64 characters can appear.
        let all: HashSet<u8> = (0..=255u8)
            .flat_map(|s| {
                let n = AccessName::from_random([s; ACCESS_RANDOM_BYTES]);
                n.as_str()[ACCESS_PREFIX.len()..]
                    .bytes()
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(all.len(), 64);
    }

    #[test]
    fn every_random_bit_changes_the_name() {
        let base = AccessName::from_random([0; ACCESS_RANDOM_BYTES]);
        let mut seen = HashSet::new();
        seen.insert(base.as_str().to_string());
        for byte in 0..ACCESS_RANDOM_BYTES {
            for bit in 0..8 {
                let mut r = [0u8; ACCESS_RANDOM_BYTES];
                r[byte] = 1 << bit;
                let n = AccessName::from_random(r);
                assert!(seen.insert(n.as_str().to_string()), "byte {byte} bit {bit}");
            }
        }
        assert_eq!(seen.len(), 97);
    }

    #[test]
    fn a_name_parses_back_and_anything_else_does_not() {
        let n = AccessName::from_random(random(7));
        assert_eq!(AccessName::parse(n.as_str()), Some(n.clone()));
        let tail = &n.as_str()[ACCESS_PREFIX.len()..];
        for bad in [
            String::new(),
            LEGACY_SHM_NAME.to_string(),
            ACCESS_PREFIX.to_string(),
            format!("{ACCESS_PREFIX}{}", &tail[1..]),
            format!("{ACCESS_PREFIX}{tail}A"),
            format!("{ACCESS_PREFIX}{}/", &tail[1..]),
            format!("{ACCESS_PREFIX}{}.", &tail[1..]),
            format!("/anyway-card-{tail}"),
            format!("anyway-card.{tail}A"),
        ] {
            assert_eq!(AccessName::parse(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn debug_and_display_never_show_the_secret() {
        let n = AccessName::from_random(random(9));
        let tail = n.as_str()[ACCESS_PREFIX.len()..].to_string();
        let shown = [
            format!("{n:?}"),
            format!("{n:#?}"),
            format!("{n}"),
            format!("{:?}", Some(&n)),
            format!("{:?}", vec![n.clone()]),
        ];
        for s in &shown {
            assert!(!s.contains(&tail), "{s}");
            // Not even a part of it long enough to narrow a guess.
            for w in tail.as_bytes().windows(4) {
                assert!(!s.contains(std::str::from_utf8(w).unwrap()), "{s}");
            }
            assert!(s.contains("withheld"), "{s}");
        }
    }

    #[test]
    fn a_panic_message_with_the_name_does_not_show_it() {
        let n = AccessName::from_random(random(3));
        let tail = n.as_str()[ACCESS_PREFIX.len()..].to_string();
        let shown = n.clone();
        let caught = std::panic::catch_unwind(move || panic!("cannot map {shown}: {shown:?}"));
        let msg = caught.unwrap_err();
        let text = msg.downcast_ref::<String>().unwrap();
        assert!(!text.contains(&tail), "{text}");
    }

    #[test]
    fn a_wrapped_name_unwraps_only_with_its_own_nonce() {
        let n = AccessName::from_random(random(5));
        let mut pad = [0u8; NONCE_BYTES];
        for (i, x) in pad.iter_mut().enumerate() {
            *x = (i as u8).wrapping_mul(97).wrapping_add(13);
        }
        let w = wrap_name(n.as_str().as_bytes(), &pad).unwrap();
        assert_eq!(w.len(), ACCESS_NAME_LEN);
        assert_ne!(w.as_slice(), n.as_str().as_bytes());
        assert_eq!(unwrap_name(&w, &pad), Some(n.clone()));
        // Any other pad, even one bit away, gives another name or none:
        // none when the prefix or the alphabet breaks.
        for (byte, bit) in [(0, 0), (12, 3), (20, 7), (ACCESS_NAME_LEN - 1, 1)] {
            let mut other = pad;
            other[byte] ^= 1 << bit;
            assert_ne!(
                unwrap_name(&w, &other),
                Some(n.clone()),
                "byte {byte} bit {bit}"
            );
        }
        for byte in 0..ACCESS_PREFIX.len() {
            let mut other = pad;
            other[byte] ^= 0x80;
            assert_eq!(unwrap_name(&w, &other), None, "byte {byte}");
        }
        assert_eq!(unwrap_name(&w, &[0; NONCE_BYTES]), None);
        // Bytes past the name's length do not matter to the pad.
        let mut tail = pad;
        tail[NONCE_BYTES - 1] ^= 0xff;
        assert_eq!(unwrap_name(&w, &tail), Some(n));
    }

    #[test]
    fn the_unwrap_refuses_garbage_and_wrong_lengths() {
        let n = AccessName::from_random(random(6));
        let pad = [0x5a; NONCE_BYTES];
        let w = wrap_name(n.as_str().as_bytes(), &pad).unwrap();
        let mut longer = w.clone();
        longer.push(0x5a ^ b'A');
        for bad in [
            Vec::new(),
            vec![0; ACCESS_NAME_LEN],
            vec![0xff; ACCESS_NAME_LEN],
            vec![0x5a; NONCE_BYTES],
            w[..ACCESS_NAME_LEN - 1].to_vec(),
            longer,
            // The name itself, unpadded.
            n.as_str().as_bytes().to_vec(),
        ] {
            assert_eq!(unwrap_name(&bad, &pad), None, "{bad:?}");
        }
    }

    #[test]
    fn names_up_to_the_nonce_length_wrap() {
        let pad = [3u8; NONCE_BYTES];
        assert_eq!(wrap_name(&[], &pad), Some(Vec::new()));
        assert_eq!(
            wrap_name(&[1; NONCE_BYTES], &pad),
            Some(vec![2; NONCE_BYTES])
        );
        assert_eq!(wrap_name(&[1; NONCE_BYTES + 1], &pad), None);
    }

    #[test]
    fn only_the_console_user_is_let_in() {
        // The console user's own program.
        assert!(may_access(Some(501), Some(501)));
        // A second account.
        assert!(!may_access(Some(502), Some(501)));
        // Root, while someone else is at the console.
        assert!(!may_access(Some(0), Some(501)));
        // No console user: the login window (uid 0) or none known.
        assert!(!may_access(Some(0), Some(0)));
        assert!(!may_access(Some(501), Some(0)));
        assert!(!may_access(Some(501), None));
        // A client whose uid could not be found.
        assert!(!may_access(None, Some(501)));
        assert!(!may_access(None, None));
    }
}
