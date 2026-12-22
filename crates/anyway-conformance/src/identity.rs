// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! clockIdentity under the IEEE 802 local address plan (design 2.3).
//!
//! The construction: an ELI-48 made from an Administrator CID, plus two
//! octets, under IEEE 1588-2019 7.5.2.2.2.2.
//!
//! * Octets 0-2: an Administrator CID (IEEE 802-2024 8.4.4.1, Table 4).
//!   The local administrator is an implicitly authorised assignee of
//!   these CIDs and may create ELIs from them. Each has the ELI bits of
//!   Table 2 (M=0, X=1, Y=0, Z=1). 3A-A3-F8 is the default; a setting
//!   picks another for a network where another protocol already uses it.
//! * Octets 3-7: 40 bits of SipHash-2-4 over a domain-separation tag, the
//!   interface's EUI-48, the PTP domain and a salt that starts at 0.
//!   Stable across restarts with no stored state; the MAC is not in it.
//! * With no MAC: 40 random bits ([`from_random`]), stored where the
//!   platform can store them, otherwise new at each start and declared.
//!
//! The first three octets are a CID, as 1588-2019 7.5.2.2.1 asks; it is
//! our reading that an Administrator CID meets that clause (the IEEE RA
//! has not confirmed it). The identity is a valid ELI per 802-2024
//! Table 2.
//!
//! **Uniqueness** (1588-2019 7.5.2.2.1: unique within the PTP network;
//! 802-2024 8.4.1: the administrator keeps the chance of a duplicate
//! small). Among n clocks the chance of a duplicate is about n²/2^41:
//! 4.5e-9 for 100 clocks, 4.5e-7 for 1,000, 4.5e-5 for 10,000.
//!
//! **The duplicate rule.** When a product sees another clock using its
//! identity, it calls [`LocalIdentity::on_duplicate`]: the salt goes up
//! by one, and the PTP instance is re-initialised with the new identity
//! (1588-2019 7.5.2.2.1 Note 2 describes re-initialising on a new
//! identity). The salt is not stored: after a restart the first identity
//! is tried again, and the rule runs again if the other clock is still
//! there.
//!
//! **What the hash hides.** The built-in key is public, so the MAC cannot
//! be read from the identity, but a guess can be checked: someone who
//! knows the network card's OUI can search its 2^24 device parts. A
//! platform with a secret of its own (a machine ID, a key in storage)
//! passes it with [`LocalIdentity::with_key`]; the identity is then stable
//! for as long as the secret is.

use core::fmt;

use crate::siphash::siphash24;

/// One of the four Administrator CIDs (IEEE 802-2024 8.4.4.1, Table 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AdministratorCid {
    /// 3A-A3-F8, the default.
    A3a3f8,
    /// CA-30-BF.
    Ca30bf,
    /// 4A-07-D6.
    A407d6,
    /// FA-94-F1.
    Fa94F1,
}

/// The four Administrator CIDs, in Table 4's order.
pub const ADMINISTRATOR_CIDS: [AdministratorCid; 4] = [
    AdministratorCid::A3a3f8,
    AdministratorCid::Ca30bf,
    AdministratorCid::A407d6,
    AdministratorCid::Fa94F1,
];

impl AdministratorCid {
    /// Its three octets.
    pub const fn octets(self) -> [u8; 3] {
        match self {
            AdministratorCid::A3a3f8 => [0x3a, 0xa3, 0xf8],
            AdministratorCid::Ca30bf => [0xca, 0x30, 0xbf],
            AdministratorCid::A407d6 => [0x4a, 0x07, 0xd6],
            AdministratorCid::Fa94F1 => [0xfa, 0x94, 0xf1],
        }
    }

    /// The Administrator CID with these octets, if it is one.
    pub fn from_octets(o: [u8; 3]) -> Option<AdministratorCid> {
        ADMINISTRATOR_CIDS.into_iter().find(|c| c.octets() == o)
    }
}

/// A PTP clockIdentity: eight octets, octet 0 first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockIdentity(pub [u8; 8]);

impl fmt::Display for ClockIdentity {
    /// As Anyway Stream prints one: upper-case hex, separated by `-`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("-")?;
            }
            write!(f, "{b:02X}")?;
        }
        Ok(())
    }
}

/// The domain-separation tag hashed before the inputs. Never changed:
/// a change would give every clock in the field a new identity.
const TAG: &[u8] = b"anyway-conformance clockIdentity v1";

/// The built-in key: public (see the module's documentation).
const BUILTIN_KEY: [u8; 16] = *b"anyway.audio/cid";

/// The inputs of the local-plan clockIdentity for one PTP instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LocalIdentity {
    cid: AdministratorCid,
    interface: [u8; 6],
    domain: u8,
    salt: u32,
    key: [u8; 16],
}

impl LocalIdentity {
    /// For the interface with this EUI-48 and this PTP domain: the
    /// default CID (3A-A3-F8), salt 0, the built-in key.
    pub const fn new(interface: [u8; 6], domain: u8) -> LocalIdentity {
        LocalIdentity {
            cid: AdministratorCid::A3a3f8,
            interface,
            domain,
            salt: 0,
            key: BUILTIN_KEY,
        }
    }

    /// With another Administrator CID.
    pub const fn with_cid(mut self, cid: AdministratorCid) -> LocalIdentity {
        self.cid = cid;
        self
    }

    /// With a salt (normally reached through [`LocalIdentity::on_duplicate`]).
    pub const fn with_salt(mut self, salt: u32) -> LocalIdentity {
        self.salt = salt;
        self
    }

    /// With a platform's own secret as the key, so that the identity
    /// cannot be checked against a guessed MAC.
    pub const fn with_key(mut self, key: [u8; 16]) -> LocalIdentity {
        self.key = key;
        self
    }

    /// The salt in use.
    pub const fn salt(&self) -> u32 {
        self.salt
    }

    /// The identity.
    pub fn identity(&self) -> ClockIdentity {
        let mut msg = [0u8; TAG.len() + 6 + 1 + 4];
        let (tag, rest) = msg.split_at_mut(TAG.len());
        tag.copy_from_slice(TAG);
        rest[..6].copy_from_slice(&self.interface);
        rest[6] = self.domain;
        rest[7..].copy_from_slice(&self.salt.to_be_bytes());
        let h = siphash24(&self.key, &msg).to_be_bytes();
        let c = self.cid.octets();
        ClockIdentity([c[0], c[1], c[2], h[0], h[1], h[2], h[3], h[4]])
    }

    /// The duplicate rule: another clock uses this identity, so the salt
    /// goes up by one (wrapping) and the new identity is returned. The
    /// caller re-initialises its PTP instance with it.
    pub fn on_duplicate(&mut self) -> ClockIdentity {
        self.salt = self.salt.wrapping_add(1);
        self.identity()
    }
}

/// The identity for an interface with no MAC: the CID and 40 random bits
/// the platform supplies (this crate has no source of randomness).
pub const fn from_random(cid: AdministratorCid, bits: [u8; 5]) -> ClockIdentity {
    let c = cid.octets();
    ClockIdentity([
        c[0], c[1], c[2], bits[0], bits[1], bits[2], bits[3], bits[4],
    ])
}

/// What an identity the operator gave (`--clock-id`) is, when strict
/// checks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GivenIdentity {
    /// An ELI on an Administrator CID.
    AdministratorEli(AdministratorCid),
    /// An ELI on another CID: the operator's claim to hold that CID.
    /// Recorded as operator-set.
    OtherCid([u8; 3]),
    /// A universal form (U/L 0): the operator's claim to own the OUI.
    /// Recorded as operator-set.
    Universal,
}

/// Why strict refuses a given identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdentityRefusal {
    /// All ones: it designates every PTP instance (1588-2019 7.5.2.2.3).
    AllOnes,
    /// The M (I/G) bit is set: no OUI or CID has it.
    Group,
    /// A local address outside the ELI quadrant (SLAP quadrant given as
    /// the Y and Z bits, `0bYZ`): its first three octets are no CID
    /// (1588-2019 7.5.2.2.1).
    NotACid {
        /// The quadrant, as `0bYZ`.
        quadrant: u8,
    },
}

impl fmt::Display for IdentityRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityRefusal::AllOnes => f.write_str(
                "the all-ones clockIdentity designates every PTP instance (IEEE 1588-2019 \
                 7.5.2.2.3)",
            ),
            IdentityRefusal::Group => f.write_str(
                "the first octet has the group bit set, so octets 0-2 are not an OUI or a CID \
                 (IEEE 1588-2019 7.5.2.2.1)",
            ),
            IdentityRefusal::NotACid { quadrant } => write!(
                f,
                "a local identifier in SLAP quadrant {:02b}, not an ELI, so octets 0-2 are \
                 not a CID (IEEE 1588-2019 7.5.2.2.1; IEEE 802-2024 8.4.3, Table 2)",
                quadrant
            ),
        }
    }
}

/// Checks an identity the operator gave, as strict does (design 2.3).
/// The bits of octet 0, least significant first: M (I/G), X (U/L), Y, Z.
pub fn check_given(id: ClockIdentity) -> Result<GivenIdentity, IdentityRefusal> {
    if id.0 == [0xff; 8] {
        return Err(IdentityRefusal::AllOnes);
    }
    let o = id.0[0];
    if o & 1 != 0 {
        return Err(IdentityRefusal::Group);
    }
    if o & 0b10 == 0 {
        return Ok(GivenIdentity::Universal);
    }
    let y = (o >> 2) & 1;
    let z = (o >> 3) & 1;
    if (y, z) != (0, 1) {
        return Err(IdentityRefusal::NotACid {
            quadrant: (y << 1) | z,
        });
    }
    let cid = [id.0[0], id.0[1], id.0[2]];
    Ok(match AdministratorCid::from_octets(cid) {
        Some(a) => GivenIdentity::AdministratorEli(a),
        None => GivenIdentity::OtherCid(cid),
    })
}
