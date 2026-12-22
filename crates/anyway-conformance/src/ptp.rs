// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! PTP parameter constraints (design 1.6): each strict standard's default
//! and range for each value, with the clause; and what one PTP instance
//! gets when one or two of them apply.
//!
//! Values are the standards' numbers; the clause text is not quoted.
//! `DelayMechanism` is 1 for delay request-response (E2E) and 2 for peer
//! delay (P2P), the `portDS.delayMechanism` values.
//!
//! Limits, known:
//! * Not modelled: logMinPdelayReqInterval and priority2, although
//!   AES67-2023 A.2.2, IEEE 1588-2019 I.4.2 and ST 2059-2:2021 6.5.2
//!   constrain them. A product holds them to those ranges itself.
//! * A profile's table replaces the default profiles': an instance on a
//!   default profile ([`Profile::DelayRequest`], [`Profile::Peer`]) that
//!   is also claimed against strict AES67 or ST 2059-2 runs that
//!   profile's values, delay mechanism included (Peer with ST 2059-2
//!   gets E2E). Claim only what the instance runs.
//! * Under a strict ST 2110 part the values are ST 2059-2's, and AES67's
//!   table is dropped; ST 2110-10 7.2's recommendation (a should) to stay
//!   inside AES67's limits as well is not applied.

use core::fmt;

use crate::registry::{Clause, Strength};
use crate::resolve::Resolved;
use crate::standard::{Level, STANDARD_COUNT, Standard};

/// A PTP value a strict standard constrains.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PtpParam {
    /// defaultDS.domainNumber.
    Domain,
    /// portDS.logSyncInterval. Before the delay request interval, whose
    /// range may follow it.
    LogSyncInterval,
    /// portDS.logAnnounceInterval.
    LogAnnounceInterval,
    /// portDS.logMinDelayReqInterval.
    LogMinDelayReqInterval,
    /// portDS.announceReceiptTimeout.
    AnnounceReceiptTimeout,
    /// defaultDS.priority1.
    Priority1,
    /// portDS.delayMechanism: 1 E2E, 2 P2P.
    DelayMechanism,
}

const PARAMS: usize = 7;

impl PtpParam {
    /// Every value, in the order they are worked out.
    pub const ALL: [PtpParam; PARAMS] = [
        PtpParam::Domain,
        PtpParam::LogSyncInterval,
        PtpParam::LogAnnounceInterval,
        PtpParam::LogMinDelayReqInterval,
        PtpParam::AnnounceReceiptTimeout,
        PtpParam::Priority1,
        PtpParam::DelayMechanism,
    ];

    /// The data set member's name.
    pub const fn name(self) -> &'static str {
        match self {
            PtpParam::Domain => "domainNumber",
            PtpParam::LogSyncInterval => "logSyncInterval",
            PtpParam::LogAnnounceInterval => "logAnnounceInterval",
            PtpParam::LogMinDelayReqInterval => "logMinDelayReqInterval",
            PtpParam::AnnounceReceiptTimeout => "announceReceiptTimeout",
            PtpParam::Priority1 => "priority1",
            PtpParam::DelayMechanism => "delayMechanism",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

impl fmt::Display for PtpParam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A set of [`PtpParam`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ParamSet(u8);

impl ParamSet {
    /// Whether it holds `p`.
    pub const fn contains(self, p: PtpParam) -> bool {
        self.0 & (1 << p as u8) != 0
    }

    /// Whether it is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn insert(&mut self, p: PtpParam) {
        self.0 |= 1 << p as u8;
    }

    /// The values it holds.
    pub fn iter(self) -> impl Iterator<Item = PtpParam> {
        PtpParam::ALL.into_iter().filter(move |&p| self.contains(p))
    }
}

/// The values an operator set for one instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct PtpValues([Option<i16>; PARAMS]);

impl PtpValues {
    /// None set.
    pub const NONE: PtpValues = PtpValues([None; PARAMS]);

    /// With one more value set.
    pub const fn with(mut self, p: PtpParam, value: i16) -> PtpValues {
        self.0[p.index()] = Some(value);
        self
    }

    /// The value set for `p`, if any.
    pub const fn get(&self, p: PtpParam) -> Option<i16> {
        self.0[p.index()]
    }
}

/// The PTP profile an instance runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    /// The AES67 media profile (AES67-2023 Annex A).
    Aes67Media,
    /// SMPTE ST 2059-2:2021.
    St2059_2,
    /// The delay request-response default profile (1588-2019 I.3).
    DelayRequest,
    /// The peer-to-peer default profile (1588-2019 I.4).
    Peer,
}

impl Profile {
    const fn standard(self) -> Standard {
        match self {
            Profile::Aes67Media => Standard::Aes67,
            Profile::St2059_2 => Standard::St2059_2,
            Profile::DelayRequest | Profile::Peer => Standard::Ptp,
        }
    }
}

/// One PTP instance: its profile, the other standards it is claimed
/// against (for example ST 2110-30 for the streams it times), and the
/// values the operator set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instance<'a> {
    /// The profile it runs.
    pub profile: Profile,
    /// Other standards it is claimed against (the first eight are read).
    pub also: &'a [Standard],
    /// The values the operator set.
    pub operator: PtpValues,
}

impl Instance<'static> {
    /// An instance of this profile, claimed against nothing else, with no
    /// value set.
    pub const fn new(profile: Profile) -> Instance<'static> {
        Instance {
            profile,
            also: &[],
            operator: PtpValues::NONE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    Value(i16),
    /// Equal to logSyncInterval plus this.
    SyncPlus(i16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Constraint {
    default: Start,
    lo: i16,
    hi: i16,
    /// A range relative to logSyncInterval as well, if the clause gives one.
    rel: Option<(i16, i16)>,
    clause: Clause,
}

/// One standard's constraints, as a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    /// The standard whose level decides whether the table applies.
    pub standard: Standard,
    entries: [Option<Constraint>; PARAMS],
}

const fn c(std: Standard, doc: &'static str, clause: &'static str) -> Clause {
    Clause {
        standard: std,
        document: doc,
        clause,
        row: None,
        strength: Strength::Shall,
    }
}

const fn v(default: i16, lo: i16, hi: i16, clause: Clause) -> Option<Constraint> {
    Some(Constraint {
        default: Start::Value(default),
        lo,
        hi,
        rel: None,
        clause,
    })
}

const AES67_A22: Clause = c(Standard::Aes67, "AES67-2023", "A.2.2");
const AES67_A23: Clause = c(Standard::Aes67, "AES67-2023", "A.2.3");
const ST2059_652: Clause = c(Standard::St2059_2, "ST 2059-2:2021", "6.5.2");
// 6.5.3's default is a should.
const ST2059_653: Clause = Clause {
    strength: Strength::Should,
    ..c(Standard::St2059_2, "ST 2059-2:2021", "6.5.3")
};
const ST2059_64: Clause = c(Standard::St2059_2, "ST 2059-2:2021", "6.4");
const PTP_I32: Clause = c(Standard::Ptp, "IEEE 1588-2019", "I.3.2");
const PTP_I33: Clause = c(Standard::Ptp, "IEEE 1588-2019", "I.3.3");
const PTP_I42: Clause = c(Standard::Ptp, "IEEE 1588-2019", "I.4.2");
const PTP_I43: Clause = c(Standard::Ptp, "IEEE 1588-2019", "I.4.3");
// Ranges a profile leaves to the base standard. The domain's default is
// I.3.2's and I.4.2's (cited on the rows); its range, 0 to 127, is 7.1.4's.
const PTP_PRIORITY1: Clause = c(Standard::Ptp, "IEEE 1588-2019", "7.6.2.3");

/// AES67-2023 Annex A, Table A.1 and A.2.3. priority1's range is the
/// base standard's (1588-2019 7.6.2.3), as A.2.2 gives only a default.
pub const AES67_MEDIA: Table = Table {
    standard: Standard::Aes67,
    entries: [
        v(0, 0, 127, AES67_A22),
        v(-3, -4, 1, AES67_A22),
        v(1, 0, 4, AES67_A22),
        Some(Constraint {
            default: Start::Value(0),
            lo: -3,
            hi: 5,
            rel: Some((0, 5)),
            clause: AES67_A22,
        }),
        v(3, 2, 10, AES67_A22),
        v(128, 0, 255, AES67_A22),
        v(1, 1, 2, AES67_A23),
    ],
};

/// SMPTE ST 2059-2:2021 6.4, 6.5.2 and 6.5.3.
pub const ST2059_2: Table = Table {
    standard: Standard::St2059_2,
    entries: [
        v(127, 0, 127, ST2059_652),
        v(-3, -7, -1, ST2059_652),
        v(0, -3, 1, ST2059_652),
        Some(Constraint {
            default: Start::SyncPlus(0),
            lo: i16::MIN,
            hi: i16::MAX,
            rel: Some((0, 5)),
            clause: ST2059_653,
        }),
        v(3, 2, 10, ST2059_652),
        v(128, 0, 255, ST2059_652),
        v(1, 1, 2, ST2059_64),
    ],
};

/// IEEE 1588-2019 I.3, the delay request-response default profile.
pub const DELAY_REQUEST: Table = Table {
    standard: Standard::Ptp,
    entries: [
        v(0, 0, 127, PTP_I32),
        v(0, -1, 1, PTP_I32),
        v(1, 0, 4, PTP_I32),
        v(0, 0, 5, PTP_I32),
        v(3, 2, 10, PTP_I32),
        v(128, 0, 255, PTP_PRIORITY1),
        v(1, 1, 2, PTP_I33),
    ],
};

/// IEEE 1588-2019 I.4, the peer-to-peer default profile (no
/// logMinDelayReqInterval: it uses peer delay).
pub const PEER: Table = Table {
    standard: Standard::Ptp,
    entries: [
        v(0, 0, 127, PTP_I42),
        v(0, -1, 1, PTP_I42),
        v(1, 0, 4, PTP_I42),
        None,
        v(3, 2, 10, PTP_I42),
        v(128, 0, 255, PTP_PRIORITY1),
        v(2, 1, 2, PTP_I43),
    ],
};

/// A value in force on an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InForce {
    /// The value.
    pub value: i16,
    /// The lowest value allowed.
    pub lo: i16,
    /// The highest value allowed.
    pub hi: i16,
    /// Whether the operator set it (inside the range: configuration, not
    /// a departure; status lists it as operator-set).
    pub operator_set: bool,
    /// The clause of the (first) standard that sets it.
    pub clause: Clause,
}

/// The PTP values in force on an instance: `None` for a value no strict
/// standard constrains, which the product sets as it does today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtpParameters([Option<InForce>; PARAMS]);

impl PtpParameters {
    /// The value in force for `p`, if a strict standard constrains it.
    pub const fn get(&self, p: PtpParam) -> Option<InForce> {
        self.0[p.index()]
    }

    /// The values the operator set.
    pub fn operator_set(&self) -> impl Iterator<Item = PtpParam> + '_ {
        PtpParam::ALL
            .into_iter()
            .filter(|&p| self.0[p.index()].is_some_and(|f| f.operator_set))
    }
}

/// Why an instance's PTP values cannot be worked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtpRefusal {
    /// Two independent strict standards on one instance: values with no
    /// common value (`hard`), or with different defaults and no value set
    /// by the operator (`defaults`).
    Conflict {
        /// The two tables.
        tables: [&'static Table; 2],
        /// Values the two ranges have none in common.
        hard: ParamSet,
        /// Values whose defaults differ.
        defaults: ParamSet,
        /// The logSyncInterval in force, if one is: a range relative to it
        /// (logMinDelayReqInterval's) is counted from it.
        sync: Option<i16>,
        /// The domain, if the operator set it.
        domain: Option<i16>,
        /// The merged setting, for the suggestion.
        spec: crate::Spec,
    },
    /// A value the operator set outside a strict standard's range.
    OutOfRange {
        /// The value's name.
        param: PtpParam,
        /// The value set.
        value: i16,
        /// The range in force.
        lo: i16,
        /// The range in force.
        hi: i16,
        /// The clause whose range it is outside.
        clause: Clause,
    },
}

impl fmt::Display for PtpRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            PtpRefusal::OutOfRange {
                param,
                value,
                lo,
                hi,
                clause,
            } => write!(
                f,
                "error: {param} {value} is outside {lo} to {hi}, the range of {clause} \
                 under {} strict",
                clause.standard
            ),
            PtpRefusal::Conflict {
                tables,
                hard,
                defaults,
                sync,
                domain,
                spec,
            } => {
                f.write_str("error: conformance conflict on the PTP instance")?;
                if let Some(d) = domain {
                    write!(f, " for domain {d}")?;
                }
                for p in PtpParam::ALL {
                    if !hard.contains(p) && !defaults.contains(p) {
                        continue;
                    }
                    let (Some(a), Some(b)) =
                        (tables[0].entries[p.index()], tables[1].entries[p.index()])
                    else {
                        continue;
                    };
                    write!(
                        f,
                        "\n  {p}: {} strict ({}) and {} strict ({})",
                        tables[0].standard, a.clause, tables[1].standard, b.clause
                    )?;
                    if hard.contains(p) {
                        f.write_str(" have no value in common.")?;
                    } else {
                        write!(f, " have different defaults (")?;
                        write_default(f, a.default)?;
                        f.write_str(" and ")?;
                        write_default(f, b.default)?;
                        let (mut lo, mut hi) = (a.lo.max(b.lo), a.hi.min(b.hi));
                        for c in [a, b] {
                            if let (Some((rlo, rhi)), Some(s)) = (c.rel, sync) {
                                lo = lo.max(s.saturating_add(rlo));
                                hi = hi.min(s.saturating_add(rhi));
                            }
                        }
                        write!(f, "); both allow {lo} to {hi}.")?;
                    }
                }
                let mut fix = spec;
                let _ = fix.set_standard(tables[1].standard, Some(Level::Anyway));
                if hard.is_empty() {
                    f.write_str("\n  Set a value both allow, run them on their own domains,")?;
                } else {
                    f.write_str("\n  Run them on their own domains,")?;
                }
                write!(f, " or set one to anyway: --conformance {fix}")
            }
        }
    }
}

fn write_default(f: &mut fmt::Formatter<'_>, d: Start) -> fmt::Result {
    match d {
        Start::Value(x) => write!(f, "{x}"),
        Start::SyncPlus(0) => f.write_str("logSyncInterval"),
        Start::SyncPlus(k) => write!(f, "logSyncInterval{k:+}"),
    }
}

/// The table a strict standard brings to an instance, if any.
fn table_of(s: Standard, profile: Profile) -> Option<&'static Table> {
    match s {
        Standard::Aes67 => Some(&AES67_MEDIA),
        // ST 2110-10 takes its PTP from ST 2059-2; -30 and -31 build on -10.
        Standard::St2059_2 | Standard::St2110_10 | Standard::St2110_30 | Standard::St2110_31 => {
            Some(&ST2059_2)
        }
        Standard::Ptp => match profile {
            Profile::DelayRequest => Some(&DELAY_REQUEST),
            Profile::Peer => Some(&PEER),
            // AES67 and ST 2059-2 profile PTP: their table stands for it.
            Profile::Aes67Media | Profile::St2059_2 => None,
        },
        _ => None,
    }
}

pub(crate) fn parameters(
    resolved: &Resolved,
    inst: &Instance<'_>,
) -> Result<PtpParameters, PtpRefusal> {
    // The strict standards claimed for this instance.
    // Each standard once: no list of claims is cut short.
    let mut claimed = [inst.profile.standard(); STANDARD_COUNT];
    let mut n = 1;
    for &s in inst.also {
        if !claimed[..n].contains(&s) {
            claimed[n] = s;
            n += 1;
        }
    }
    let claimed = &claimed[..n];
    let strict = |s: Standard| resolved.level(s) == Level::Strict;
    let any_2110 = claimed.iter().any(|&s| {
        strict(s)
            && matches!(
                s,
                Standard::St2110_10 | Standard::St2110_30 | Standard::St2110_31
            )
    });
    let mut tables: [Option<&'static Table>; 2] = [None, None];
    let mut push = |t: &'static Table| -> bool {
        if tables.iter().flatten().any(|have| core::ptr::eq(*have, t)) {
            return true;
        }
        for slot in tables.iter_mut() {
            if slot.is_none() {
                *slot = Some(t);
                return true;
            }
        }
        false
    };
    let has_profile_table = claimed.iter().any(|&s| {
        strict(s) && matches!(table_of(s, inst.profile), Some(t) if t.standard != Standard::Ptp)
    });
    for &s in claimed {
        if !strict(s) {
            continue;
        }
        let Some(t) = table_of(s, inst.profile) else {
            continue;
        };
        // A referencing standard's rule wins for the rows it profiles:
        // under a strict ST 2110 part the PTP values are ST 2059-2's, not
        // AES67's; under AES67 or ST 2059-2 the default profiles give way.
        if any_2110 && t.standard == Standard::Aes67 {
            continue;
        }
        if has_profile_table && t.standard == Standard::Ptp {
            continue;
        }
        // At most two tables exist after the rules above (one of AES67
        // and ST 2059-2 each, or one default profile).
        let _ = push(t);
    }
    match tables {
        [None, _] => Ok(PtpParameters([None; PARAMS])),
        [Some(a), None] => combine(&[a], &inst.operator, resolved.spec()),
        [Some(a), Some(b)] => combine(&[a, b], &inst.operator, resolved.spec()),
    }
}

/// The values in force under one or two tables.
fn combine(
    tables: &[&'static Table],
    operator: &PtpValues,
    spec: &crate::Spec,
) -> Result<PtpParameters, PtpRefusal> {
    let mut out = [None; PARAMS];
    let mut hard = ParamSet::default();
    let mut defaults = ParamSet::default();
    let mut sync: Option<i16> = None;
    for p in PtpParam::ALL {
        let mut lo = i16::MIN;
        let mut hi = i16::MAX;
        let mut first: Option<Constraint> = None;
        let mut default: Option<i16> = None;
        let mut differ = false;
        for t in tables {
            let Some(c) = t.entries[p.index()] else {
                continue;
            };
            first.get_or_insert(c);
            lo = lo.max(c.lo);
            hi = hi.min(c.hi);
            if let (Some((rlo, rhi)), Some(s)) = (c.rel, sync) {
                lo = lo.max(s.saturating_add(rlo));
                hi = hi.min(s.saturating_add(rhi));
            }
            let d = match c.default {
                Start::Value(x) => Some(x),
                Start::SyncPlus(k) => sync.map(|s| s.saturating_add(k)),
            };
            match (default, d) {
                (None, Some(x)) => default = Some(x),
                (Some(a), Some(b)) if a != b => differ = true,
                _ => {}
            }
        }
        let Some(first) = first else {
            continue;
        };
        if lo > hi {
            hard.insert(p);
            continue;
        }
        let value = if let Some(x) = operator.get(p) {
            if x < lo || x > hi {
                // Name the table whose own range excludes it.
                let at = tables
                    .iter()
                    .filter_map(|t| t.entries[p.index()])
                    .find(|c| {
                        let (mut l, mut h) = (c.lo, c.hi);
                        if let (Some((rlo, rhi)), Some(s)) = (c.rel, sync) {
                            l = l.max(s.saturating_add(rlo));
                            h = h.min(s.saturating_add(rhi));
                        }
                        x < l || x > h
                    })
                    .unwrap_or(first);
                return Err(PtpRefusal::OutOfRange {
                    param: p,
                    value: x,
                    lo,
                    hi,
                    clause: at.clause,
                });
            }
            Some((x, true))
        } else if differ {
            defaults.insert(p);
            None
        } else {
            // A default the operator's other values put out of range (a
            // delay request default below a slow logSyncInterval, A.2.2)
            // is held to the nearest value in range.
            default.map(|x| (x.clamp(lo, hi), false))
        };
        if let Some((value, operator_set)) = value {
            if p == PtpParam::LogSyncInterval {
                sync = Some(value);
            }
            out[p.index()] = Some(InForce {
                value,
                lo,
                hi,
                operator_set,
                clause: first.clause,
            });
        }
    }
    if hard.is_empty() && defaults.is_empty() {
        return Ok(PtpParameters(out));
    }
    let [a, b] = [tables[0], tables[tables.len() - 1]];
    Err(PtpRefusal::Conflict {
        tables: [a, b],
        hard,
        defaults,
        sync,
        domain: operator.get(PtpParam::Domain),
        spec: *spec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

    // Two tables with no common value for logAnnounceInterval: no pair of
    // standards in the registry has one today (AES67 and ST 2059-2 overlap
    // at 0 and 1), so the rule is checked on a made-up table.
    const APART: Table = Table {
        standard: Standard::Nmos,
        entries: [
            None,
            None,
            v(-3, -3, -2, c(Standard::Nmos, "TEST-1", "1.1")),
            None,
            None,
            None,
            None,
        ],
    };

    #[test]
    fn ranges_with_no_common_value_are_a_hard_conflict() {
        let spec = crate::Spec::parse("strict").unwrap();
        let e = combine(&[&AES67_MEDIA, &APART], &PtpValues::NONE, &spec).unwrap_err();
        let PtpRefusal::Conflict { hard, .. } = e else {
            panic!()
        };
        assert!(hard.contains(PtpParam::LogAnnounceInterval));
        let text = e.to_string();
        assert!(
            text.contains(
                "logAnnounceInterval: aes67 strict (AES67-2023 A.2.2) and nmos strict \
                 (TEST-1 1.1) have no value in common."
            ),
            "{text}"
        );
        // No operator value clears it.
        let op = PtpValues::NONE.with(PtpParam::LogAnnounceInterval, 0);
        assert!(combine(&[&AES67_MEDIA, &APART], &op, &spec).is_err());
    }

    #[test]
    fn every_table_default_is_inside_its_own_range() {
        for t in [&AES67_MEDIA, &ST2059_2, &DELAY_REQUEST, &PEER] {
            let spec = crate::Spec::parse("strict").unwrap();
            let p = combine(&[t], &PtpValues::NONE, &spec).unwrap();
            for k in PtpParam::ALL {
                if let Some(f) = p.get(k) {
                    assert!(
                        f.lo <= f.value && f.value <= f.hi,
                        "{k} in {:?}",
                        t.standard
                    );
                }
            }
        }
    }
}
