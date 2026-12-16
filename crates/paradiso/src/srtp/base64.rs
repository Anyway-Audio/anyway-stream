// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Base64 with the standard alphabet and padding (RFC 4648 section 4),
//! for the MIKEY message of `a=key-mgmt` (RFC 4567 section 3.1) and the
//! description authentication tag. Decoding is strict: whole quanta of
//! four characters, padding only at the end, and the unused bits of the
//! last quantum zero (RFC 4648 section 3.5), so one byte string has one
//! text. It writes into the caller's buffer and never allocates.

#![cfg_attr(not(test), allow(dead_code))]

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The characters that `n` bytes encode to.
pub(crate) const fn encoded_len(n: usize) -> usize {
    n.div_ceil(3) * 4
}

/// Why a text is not base64 that decodes into the buffer given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Base64Error {
    /// Not a whole number of four-character quanta, or empty.
    Length,
    /// A character outside the alphabet, padding before the end, or
    /// unused bits that are not zero.
    Character,
    /// The decoded bytes do not fit the buffer.
    TooLong,
}

/// Encodes `bytes` into `out`, returning the characters written; `None`
/// (nothing written past `out`) when `out` is shorter than
/// [`encoded_len`].
pub(crate) fn encode(bytes: &[u8], out: &mut [u8]) -> Option<usize> {
    let n = encoded_len(bytes.len());
    let out = out.get_mut(..n)?;
    for (chunk, quantum) in bytes.chunks(3).zip(out.chunks_mut(4)) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let v = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for (i, c) in quantum.iter_mut().enumerate() {
            *c = ALPHABET[(v >> (18 - 6 * i) & 63) as usize];
        }
        if chunk.len() < 3 {
            quantum[3] = b'=';
        }
        if chunk.len() < 2 {
            quantum[2] = b'=';
        }
    }
    Some(n)
}

fn value(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    } as u32)
}

/// Decodes `text` into `out`, returning the bytes written. On error what
/// was written to `out` is unspecified.
pub(crate) fn decode(text: &[u8], out: &mut [u8]) -> Result<usize, Base64Error> {
    if text.is_empty() || !text.len().is_multiple_of(4) {
        return Err(Base64Error::Length);
    }
    let quanta = text.len() / 4;
    let pad = text
        .iter()
        .rev()
        .take(2)
        .take_while(|&&c| c == b'=')
        .count();
    let n = quanta * 3 - pad;
    if n > out.len() {
        return Err(Base64Error::TooLong);
    }
    for (q, quantum) in text.chunks(4).enumerate() {
        let last = q + 1 == quanta;
        let mut v = 0u32;
        for (i, &c) in quantum.iter().enumerate() {
            let d = match value(c) {
                Some(d) => d,
                // Padding: only in the last quantum's last `pad` places.
                None if c == b'=' && last && i >= 4 - pad => 0,
                None => return Err(Base64Error::Character),
            };
            v = v << 6 | d;
        }
        let bytes = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
        let take = if last { 3 - pad } else { 3 };
        // RFC 4648 3.5: the bits padding leaves over must be zero.
        if bytes[take..].iter().any(|&b| b != 0) {
            return Err(Base64Error::Character);
        }
        out[q * 3..q * 3 + take].copy_from_slice(&bytes[..take]);
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 4648 section 10, the base64 test vectors.
    const RFC4648: [(&str, &str); 7] = [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ];

    #[test]
    fn rfc4648_section_10_vectors_encode() {
        for (plain, text) in RFC4648 {
            let mut out = [0u8; 16];
            let n = encode(plain.as_bytes(), &mut out).unwrap();
            assert_eq!(&out[..n], text.as_bytes(), "{plain:?}");
        }
    }

    #[test]
    fn rfc4648_section_10_vectors_decode() {
        for (plain, text) in RFC4648.iter().skip(1) {
            let mut out = [0u8; 16];
            let n = decode(text.as_bytes(), &mut out).unwrap();
            assert_eq!(&out[..n], plain.as_bytes(), "{text:?}");
        }
        assert_eq!(decode(b"", &mut [0; 4]), Err(Base64Error::Length));
    }

    #[test]
    fn every_length_round_trips() {
        for len in 0..200usize {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let mut text = [0u8; 300];
            let n = encode(&bytes, &mut text).unwrap();
            assert_eq!(n, encoded_len(len));
            if len == 0 {
                continue;
            }
            let mut back = [0u8; 200];
            let m = decode(&text[..n], &mut back).unwrap();
            assert_eq!(&back[..m], &bytes[..]);
        }
    }

    #[test]
    fn refuses_what_is_not_strict_base64() {
        let mut out = [0u8; 16];
        for bad in [
            &b"Zg="[..],
            b"Zg",
            b"Z===",
            b"=Zg=",
            b"Zg=a",
            b"Zh==",
            b"Zm9=",
            b"Zm 9",
            b"Zm9v\n",
            b"Zg==Zg==",
            b"\xff\xff\xff\xff",
        ] {
            assert!(decode(bad, &mut out).is_err(), "{bad:?}");
        }
        assert_eq!(decode(b"Zm9vYmFy", &mut [0; 5]), Err(Base64Error::TooLong));
        assert_eq!(encode(b"foo", &mut [0; 3]), None);
    }

    #[test]
    fn decoding_any_bytes_does_not_panic() {
        let mut x = 0x5eed_0b64_u64;
        let mut out = [0u8; 32];
        for _ in 0..100_000 {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            let len = (r % 48) as usize;
            let alphabet = b"AZaz09+/=\0\n";
            let text: Vec<u8> = (0..len)
                .map(|i| alphabet[((r >> (i % 60)) as usize + i) % alphabet.len()])
                .collect();
            let _ = decode(&text, &mut out);
        }
    }
}
