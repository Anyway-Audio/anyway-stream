// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A number that shows its maker knows another number, without saying it:
//! SipHash-2-4 (Aumasson and Bernstein, 2012), a keyed hash for short
//! messages. A path check uses it for a link's session number, which must
//! not be told to an address that has not shown it knows it.

/// SipHash-2-4 of two words under a key of two words, all little-endian as
/// the algorithm has them.
fn siphash(key: [u64; 2], words: [u64; 2]) -> u64 {
    let mut v = [
        key[0] ^ 0x736f_6d65_7073_6575,
        key[1] ^ 0x646f_7261_6e64_6f6d,
        key[0] ^ 0x6c79_6765_6e65_7261,
        key[1] ^ 0x7465_6462_7974_6573,
    ];
    fn round(v: &mut [u64; 4]) {
        v[0] = v[0].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[2] = v[2].rotate_left(32);
    }
    // The last block holds the length, 16 bytes, in its top byte.
    for word in [words[0], words[1], 16 << 56] {
        v[3] ^= word;
        round(&mut v);
        round(&mut v);
        v[0] ^= word;
    }
    v[2] ^= 0xff;
    for _ in 0..4 {
        round(&mut v);
    }
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

/// Which message a proof is for, so that one is never taken for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub(crate) enum Use {
    Check = 1,
    Answer = 2,
}

/// Shows that its maker knows `session`, for this `probe` and this use only.
pub(crate) fn prove(session: u64, probe: u64, what: Use) -> u64 {
    siphash([session, !session], [probe, what as u64])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The authors' test vector for a message of 16 bytes: key 00 to 0f,
    /// message 00 to 0f.
    #[test]
    fn the_authors_vector() {
        let word = |from: u8| u64::from_le_bytes(core::array::from_fn(|i| from + i as u8));
        let hash = siphash([word(0), word(8)], [word(0), word(8)]);
        assert_eq!(
            hash.to_le_bytes(),
            [0xdb, 0x9b, 0xc2, 0x57, 0x7f, 0xcc, 0x2a, 0x3f]
        );
    }

    #[test]
    fn a_proof_is_of_one_session_one_probe_and_one_use() {
        let proof = prove(1, 2, Use::Check);
        assert_ne!(proof, prove(3, 2, Use::Check));
        assert_ne!(proof, prove(1, 3, Use::Check));
        assert_ne!(proof, prove(1, 2, Use::Answer));
    }
}
