// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! clockIdentity under the IEEE 802-2024 8.4 local address plan
//! (design 2.3). Interface addresses here are synthetic.

use anyway_conformance::identity::{
    ADMINISTRATOR_CIDS, AdministratorCid, ClockIdentity, GivenIdentity, IdentityRefusal,
    LocalIdentity, check_given, from_random,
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
        .with_cid(AdministratorCid::Fa94F1)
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
fn it_differs_by_interface_domain_salt_and_key() {
    let base = LocalIdentity::new(NIC_A, 0);
    let id = base.identity();
    assert_ne!(id, LocalIdentity::new(NIC_B, 0).identity());
    assert_ne!(id, LocalIdentity::new(NIC_A, 1).identity());
    assert_ne!(id, base.with_salt(1).identity());
    assert_ne!(id, base.with_key([7; 16]).identity());
}

#[test]
fn it_does_not_carry_the_mac() {
    // No run of the interface's device octets appears in octets 3-7.
    let nic = [0x02, 0x00, 0x00, 0xa7, 0x5c, 0x91];
    for domain in 0..=127 {
        let id = LocalIdentity::new(nic, domain).identity();
        assert!(!id.0[3..].windows(3).any(|w| w == &nic[3..]), "{id}");
    }
}

#[test]
fn a_duplicate_moves_the_salt_on() {
    let mut li = LocalIdentity::new(NIC_A, 0);
    let first = li.identity();
    let next = li.on_duplicate();
    assert_ne!(first, next);
    assert_eq!(li.salt(), 1);
    assert_eq!(next, li.identity());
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
    let id = from_random(AdministratorCid::A3a3f8, [1, 2, 3, 4, 5]);
    assert_eq!(id.0, [0x3a, 0xa3, 0xf8, 1, 2, 3, 4, 5]);
}

#[test]
fn a_given_identity_is_checked() {
    let ours = LocalIdentity::new(NIC_A, 0).identity();
    assert_eq!(
        check_given(ours),
        Ok(GivenIdentity::AdministratorEli(AdministratorCid::A3a3f8))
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
