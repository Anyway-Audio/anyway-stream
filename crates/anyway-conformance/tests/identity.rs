// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! clockIdentity under the IEEE 802-2024 8.4 local address plan
//! (design 2.3). Interface addresses here are synthetic.

use anyway_conformance::identity::{
    ADMINISTRATOR_CIDS, AdministratorCid, ClockIdentity, DuplicateBackoff, GivenIdentity,
    IdentityRefusal, LocalIdentity, check_given, from_random,
};

const NIC_A: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const NIC_B: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];

fn eli_bits(octet0: u8) -> (u8, u8, u8, u8) {
    (
        octet0 & 1,
        (octet0 >> 1) & 1,
        (octet0 >> 2) & 1,
        (octet0 >> 3) & 1,
    )
}

#[test]
fn the_administrator_cids_have_eli_bits() {
    // 802-2024 Table 4; Table 2: quadrant 01 is M=0, X=1, Y=0, Z=1.
    assert_eq!(
        ADMINISTRATOR_CIDS.map(|c| c.octets()),
        [
            [0x3a, 0xa3, 0xf8],
            [0xca, 0x30, 0xbf],
            [0x4a, 0x07, 0xd6],
            [0xfa, 0x94, 0xf1]
        ]
    );
    for c in ADMINISTRATOR_CIDS {
        assert_eq!(eli_bits(c.octets()[0]), (0, 1, 0, 1), "{c:?}");
    }
}

#[test]
fn octets_0_to_2_are_the_cid() {
    let id = LocalIdentity::new(NIC_A, 0).identity();
    assert_eq!(&id.0[..3], &[0x3a, 0xa3, 0xf8], "3A-A3-F8 by default");
    let id = LocalIdentity::new(NIC_A, 0)
        .with_cid(AdministratorCid::CidFa94f1)
        .identity();
    assert_eq!(&id.0[..3], &[0xfa, 0x94, 0xf1]);
}

#[test]
fn it_is_stable_and_needs_no_state() {
    let a = LocalIdentity::new(NIC_A, 0).identity();
    let b = LocalIdentity::new(NIC_A, 0).identity();
    assert_eq!(a, b);
    // A golden value, so that a change to the construction is seen: it
    // would change every clock's identity in the field. Checked against
    // the standard library's SipHasher (SipHash-2-4) with the same key.
    assert_eq!(a.0, [0x3a, 0xa3, 0xf8, 0x8f, 0x11, 0xbe, 0xf6, 0x2c], "{a}");
}

#[test]
fn it_differs_by_interface_domain_slot_and_key() {
    let base = LocalIdentity::new(NIC_A, 0);
    let id = base.identity();
    assert_ne!(id, LocalIdentity::new(NIC_B, 0).identity());
    assert_ne!(id, LocalIdentity::new(NIC_A, 1).identity());
    assert_ne!(id, base.with_slot(1).identity());
    assert_ne!(id, base.with_key([7; 16]).identity());
}

/// Review finding 2, the true limit: with the built-in key, anyone who
/// knows a card's MAC computes its identity in every domain and at every
/// slot (and could search all assigned OUIs for an unknown one). This
/// pins that limit so the documentation cannot drift from it.
#[test]
fn with_the_public_key_the_identity_follows_from_the_mac() {
    let nic = [0x02, 0x00, 0x00, 0xa7, 0x5c, 0x91];
    let seen = LocalIdentity::new(nic, 5).with_slot(2).identity();
    let guessed = (0..=127u8)
        .flat_map(|d| (0..4u32).map(move |s| LocalIdentity::new(nic, d).with_slot(s)))
        .find(|li| li.identity() == seen);
    assert_eq!(guessed, Some(LocalIdentity::new(nic, 5).with_slot(2)));
}

/// With a per-install secret no identity of the card matches one the
/// public key gives, in any domain or at any slot: a guess of the MAC
/// checks nothing without the secret.
#[test]
fn an_install_secret_breaks_the_guess() {
    let nic = [0x02, 0x00, 0x00, 0xa7, 0x5c, 0x91];
    let secret = [0x5a; 16];
    let public: Vec<ClockIdentity> = (0..=127u8)
        .flat_map(|d| (0..4u32).map(move |s| LocalIdentity::new(nic, d).with_slot(s).identity()))
        .collect();
    for d in 0..=127u8 {
        for slot in 0..4u32 {
            let id = LocalIdentity::new(nic, d)
                .with_slot(slot)
                .with_key(secret)
                .identity();
            assert!(!public.contains(&id), "{id}");
        }
    }
    // Stable for as long as the secret is.
    assert_eq!(
        LocalIdentity::new(nic, 0).with_key(secret).identity(),
        LocalIdentity::new(nic, 0).with_key(secret).identity()
    );
}

/// Review finding 1: twins (two programs on one card, a cloned VM)
/// share MAC and domain, so any rule computed from them gives both the
/// same next identity. The next identity is drawn from random bits each
/// platform supplies, so the twins part.
#[test]
fn twins_part_on_random_bits() {
    let twin = LocalIdentity::new(NIC_A, 0);
    let a = twin.after_duplicate([1, 2, 3, 4, 5]);
    let b = twin.after_duplicate([9, 8, 7, 6, 5]);
    assert_ne!(a, b);
    assert_ne!(a, twin.identity());
    // On the same CID as before.
    assert_eq!(a.0[..3], twin.identity().0[..3]);
}

/// A forged or reflected Announce must not make a clock cycle its
/// identity: a change is allowed at most once a back-off, which doubles
/// from 1 min to 1 h and starts again at 1 min only after an hour with
/// no duplicate.
#[test]
fn identity_changes_are_rate_limited() {
    const MIN: i64 = 60_000_000_000;
    let mut b = DuplicateBackoff::new();
    assert!(b.may_change(0));
    b.changed(0);
    assert!(!b.may_change(MIN - 1));
    assert!(b.may_change(MIN));
    b.changed(MIN);
    assert!(!b.may_change(3 * MIN - 1));
    assert!(b.may_change(3 * MIN));
    let mut at = 3 * MIN;
    for _ in 0..20 {
        b.changed(at);
        at += b.wait_ns();
    }
    assert_eq!(b.wait_ns(), 60 * MIN, "capped at an hour");
    // Quiet for an hour past the wait: back to a minute.
    b.changed(at);
    b.quiet(at + 120 * MIN);
    assert_eq!(b.wait_ns(), MIN);
    // A clock told of a duplicate every second changes 7 times in its
    // first two hours (at 0, 1, 3, 7, 15, 31 and 63 min), not 7,200.
    let mut b = DuplicateBackoff::new();
    let mut changes = 0;
    for second in 0..7_200i64 {
        let now = second * 1_000_000_000;
        if b.may_change(now) {
            b.changed(now);
            changes += 1;
        }
    }
    assert_eq!(changes, 7);
}

#[test]
fn ten_thousand_interfaces_give_ten_thousand_identities() {
    // n²/2^41 for n = 10,000 is about 4.5e-5; a duplicate here would be a
    // broken hash, not bad luck.
    let mut ids: Vec<ClockIdentity> = (0u32..10_000)
        .map(|i| {
            let b = i.to_be_bytes();
            LocalIdentity::new([0x02, 0, b[0], b[1], b[2], b[3]], 0).identity()
        })
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 10_000);
}

#[test]
fn random_bits_with_no_mac() {
    let id = from_random(AdministratorCid::Cid3aa3f8, [1, 2, 3, 4, 5]);
    assert_eq!(id.0, [0x3a, 0xa3, 0xf8, 1, 2, 3, 4, 5]);
}

#[test]
fn all_zeros_is_refused() {
    assert_eq!(
        check_given(ClockIdentity([0; 8])),
        Err(IdentityRefusal::AllZeros)
    );
}

#[test]
fn a_given_identity_is_checked() {
    let ours = LocalIdentity::new(NIC_A, 0).identity();
    assert_eq!(
        check_given(ours),
        Ok(GivenIdentity::AdministratorEli(AdministratorCid::Cid3aa3f8))
    );
    // U/L 0: the operator's claim to own the OUI, recorded as operator-set.
    assert_eq!(
        check_given(ClockIdentity([0x00, 0x1b, 0x19, 0, 0, 0, 1, 0])),
        Ok(GivenIdentity::Universal)
    );
    // An ELI on a CID that is not an Administrator CID: the operator's
    // claim to hold that CID.
    assert_eq!(
        check_given(ClockIdentity([0x0a, 0x11, 0x22, 0, 0, 0, 1, 0])),
        Ok(GivenIdentity::OtherCid([0x0a, 0x11, 0x22]))
    );
    // Local, but not an ELI: its first octets are no CID (1588-2019
    // 7.5.2.2.1).
    assert_eq!(
        check_given(ClockIdentity([0x02, 0, 0, 0, 0, 0, 1, 0])),
        Err(IdentityRefusal::NotACid { quadrant: 0b00 })
    );
    assert_eq!(
        check_given(ClockIdentity([0x0e, 0, 0, 0, 0, 0, 1, 0])),
        Err(IdentityRefusal::NotACid { quadrant: 0b11 })
    );
    // A group bit is never an OUI or a CID.
    assert_eq!(
        check_given(ClockIdentity([0x3b, 0xa3, 0xf8, 0, 0, 0, 1, 0])),
        Err(IdentityRefusal::Group)
    );
    assert_eq!(
        check_given(ClockIdentity([0xff; 8])),
        Err(IdentityRefusal::AllOnes)
    );
}

#[test]
fn it_prints_as_ptp_does() {
    let id = ClockIdentity([0x3a, 0xa3, 0xf8, 0, 0, 0, 0, 1]);
    assert_eq!(id.to_string(), "3A-A3-F8-00-00-00-00-01");
}
