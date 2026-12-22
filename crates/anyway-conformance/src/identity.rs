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
//!   interface's EUI-48, the PTP domain and a slot that starts at 0.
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
//! small). The whole clockIdentity carries 40 hashed bits: among n clocks
//! the chance of a duplicate is about n²/2^41, 4.5e-9 for 100 clocks,
//! 4.5e-7 for 1,000, 4.5e-5 for 10,000. The ELI-48 part alone (the CID
//! and the first 24 hashed bits, the NUI-48 of 7.5.2.2.2.2) is not
//! unique on a network: it repeats at about n²/2^25, some 3% for 1,000
//! clocks. Nothing here uses it alone.
//!
//! **The duplicate rule.** A slot computed from the card cannot part two
//! clocks on one card or a cloned machine: they share the card and the
//! domain, so every slot gives both the same identity. So when a product
//! sees another clock using its identity it stops serving until that
//! clock falls silent (as Stream does), and if the other is still there
//! once [`DuplicateBackoff::may_change`] allows, it takes
//! [`LocalIdentity::after_duplicate`] with 40 random bits of its
//! platform's and re-initialises its PTP instance (1588-2019 7.5.2.2.1
//! Note 2). The back-off (1 min, doubling to 1 h) bounds what a forged or
//! reflected Announce can do: no more than one new identity a back-off,
//! and none an attacker can predict. The new identity is not stored:
//! after a restart the first is tried again.
//!
//! The slot ([`LocalIdentity::with_slot`]) is for a product's own use,
//! such as programs on one machine taking slots in turn.
//!
//! **What the hash hides, and what it does not.**
//! * With the built-in key, which is public, anyone who knows a card's
//!   MAC computes its identity in every domain and at every slot: a
//!   presence test for a known card. An unknown MAC can be searched for:
//!   every assigned OUI with every device part is about 2^39 SipHash
//!   calls, and the 40-bit output leaves about one false match (hours
//!   on one core, by arithmetic; not measured).
//! * The identity is a stable tracker across networks by nature: the
//!   same card and domain give the same value on every network, for the
//!   hardware's life. No key changes that.
//! * On the same L2 segment the MAC is in every PTP frame's source
//!   address anyway; the hash matters only where the identity travels
//!   alone (an SDP `ts-refclk` line, NMOS, logs).
//! * So a platform that can store something keys the hash with a random
//!   secret of its own, made once at install and kept
//!   ([`LocalIdentity::with_key`]): a MAC guess then checks nothing, and
//!   the identity is stable for as long as the secret is. The built-in
//!   key is the fallback for a platform with no storage.

use core::fmt;

use crate::siphash::siphash24;

/// One of the four Administrator CIDs (IEEE 802-2024 8.4.4.1, Table 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AdministratorCid {
    /// 3A-A3-F8, the default.
    Cid3aa3f8,
    /// CA-30-BF.
    CidCa30bf,
    /// 4A-07-D6.
    Cid4a07d6,
    /// FA-94-F1.
    CidFa94f1,
}

/// The four Administrator CIDs, in Table 4's order.
pub const ADMINISTRATOR_CIDS: [AdministratorCid; 4] = [
    AdministratorCid::Cid3aa3f8,
    AdministratorCid::CidCa30bf,
    AdministratorCid::Cid4a07d6,
    AdministratorCid::CidFa94f1,
];

impl AdministratorCid {
    /// Its three octets.
    pub const fn octets(self) -> [u8; 3] {
        match self {
            AdministratorCid::Cid3aa3f8 => [0x3a, 0xa3, 0xf8],
            AdministratorCid::CidCa30bf => [0xca, 0x30, 0xbf],
            AdministratorCid::Cid4a07d6 => [0x4a, 0x07, 0xd6],
            AdministratorCid::CidFa94f1 => [0xfa, 0x94, 0xf1],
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
    slot: u32,
    key: [u8; 16],
}

impl LocalIdentity {
    /// For the interface with this EUI-48 and this PTP domain: the
    /// default CID (3A-A3-F8), slot 0, the built-in key.
    pub const fn new(interface: [u8; 6], domain: u8) -> LocalIdentity {
        LocalIdentity {
            cid: AdministratorCid::Cid3aa3f8,
            interface,
            domain,
            slot: 0,
            key: BUILTIN_KEY,
        }
    }

    /// With another Administrator CID.
    pub const fn with_cid(mut self, cid: AdministratorCid) -> LocalIdentity {
        self.cid = cid;
        self
    }

    /// In a slot: a product's own use, such as several programs on one
    /// machine, each in a slot of its own.
    pub const fn with_slot(mut self, slot: u32) -> LocalIdentity {
        self.slot = slot;
        self
    }

    /// With a platform's own secret as the key, so that the identity
    /// cannot be checked against a guessed MAC.
    pub const fn with_key(mut self, key: [u8; 16]) -> LocalIdentity {
        self.key = key;
        self
    }

    /// The slot in use.
    pub const fn slot(&self) -> u32 {
        self.slot
    }

    /// The identity.
    pub fn identity(&self) -> ClockIdentity {
        let mut msg = [0u8; TAG.len() + 6 + 1 + 4];
        let (tag, rest) = msg.split_at_mut(TAG.len());
        tag.copy_from_slice(TAG);
        rest[..6].copy_from_slice(&self.interface);
        rest[6] = self.domain;
        rest[7..].copy_from_slice(&self.slot.to_be_bytes());
        let h = siphash24(&self.key, &msg).to_be_bytes();
        let c = self.cid.octets();
        ClockIdentity([c[0], c[1], c[2], h[0], h[1], h[2], h[3], h[4]])
    }

    /// The identity to take after a duplicate: on the same CID, with 40
    /// random bits the platform supplies (see the module's documentation;
    /// only when [`DuplicateBackoff::may_change`] allows).
    pub const fn after_duplicate(&self, bits: [u8; 5]) -> ClockIdentity {
        from_random(self.cid, bits)
    }
}

/// How often a clock may take a new identity after a duplicate: at once
/// the first time, then after 1 min, doubling each time to at most 1 h,
/// and back to the start once an hour has gone by past the last wait
/// with no duplicate. Times are a monotonic clock's, in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DuplicateBackoff {
    next_ns: Option<i64>,
    wait_ns: i64,
}

impl Default for DuplicateBackoff {
    fn default() -> DuplicateBackoff {
        DuplicateBackoff::new()
    }
}

impl DuplicateBackoff {
    /// The first wait.
    pub const MIN_NS: i64 = 60_000_000_000;
    /// The longest wait, and the quiet time that starts the back-off
    /// again.
    pub const MAX_NS: i64 = 3_600_000_000_000;

    /// No change yet.
    pub const fn new() -> DuplicateBackoff {
        DuplicateBackoff {
            next_ns: None,
            wait_ns: Self::MIN_NS,
        }
    }

    /// Whether a new identity may be taken at `now_ns`.
    pub const fn may_change(&self, now_ns: i64) -> bool {
        match self.next_ns {
            None => true,
            Some(next) => now_ns >= next,
        }
    }

    /// A new identity was taken at `now_ns`.
    pub fn changed(&mut self, now_ns: i64) {
        if self.next_ns.is_some() {
            self.wait_ns = (self.wait_ns * 2).min(Self::MAX_NS);
        }
        self.next_ns = Some(now_ns.saturating_add(self.wait_ns));
    }

    /// No duplicate heard at `now_ns`: an hour past the last wait starts
    /// the back-off again.
    pub fn quiet(&mut self, now_ns: i64) {
        if let Some(next) = self.next_ns
            && now_ns >= next.saturating_add(Self::MAX_NS)
        {
            *self = DuplicateBackoff::new();
        }
    }

    /// The wait the last change set (the first wait before any).
    pub const fn wait_ns(&self) -> i64 {
        self.wait_ns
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
    /// Recorded as operator-set. The 2008 form (an EUI-48 with FF-FE in
    /// the middle) is one of these.
    Universal,
}

/// Why strict refuses a given identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdentityRefusal {
    /// All ones: it designates every PTP instance (1588-2019 7.5.2.2.3).
    AllOnes,
    /// All zeros: no assignee's identifier, and the value tools read as
    /// "not set".
    AllZeros,
    /// The M (I/G) bit is set: no OUI or CID has it.
    Group,
    /// A local address outside the ELI quadrant (SLAP quadrant given as
    /// the Y and Z bits, `0bYZ`): its first three octets are no CID
    /// (1588-2019 7.5.2.2.1). This refuses the AAI and SAI forms too,
    /// although 7.5.2.2.2.2 lists them: it is our reading that 7.5.2.2.1,
    /// which asks for an OUI or a CID in octets 0-2, governs.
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
            IdentityRefusal::AllZeros => f.write_str(
                "the all-zeros clockIdentity is no assignee's identifier, and tools read it \
                 as not set",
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
    if id.0 == [0; 8] {
        return Err(IdentityRefusal::AllZeros);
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
