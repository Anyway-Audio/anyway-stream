// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The resolver (design 1.5): pure and deterministic.

use core::fmt;

use crate::ptp::{self, Instance, PtpParameters, PtpRefusal};
use crate::registry::{DEPARTURE_COUNT, DepartureSet, Id, Kind};
use crate::setting::{Setting, Source};
use crate::spec::Spec;
use crate::standard::{Level, Product, STANDARD_COUNT, Standard};

/// Why a standard has its level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// Its own override, from this source.
    Own(Source),
    /// A standard that references it is strict.
    Referenced(Standard),
    /// The global setting, from this source.
    Global(Source),
}

/// A standard's level in force, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Effective {
    /// The level.
    pub level: Level,
    /// Why.
    pub origin: Origin,
}

/// The result of resolving a setting for one product.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolved {
    product: Product,
    spec: Spec,
    effective: [Effective; STANDARD_COUNT],
    active: DepartureSet,
    residual: DepartureSet,
    shortfalls: DepartureSet,
    // Where each departure override came from, for refusal messages.
    sources: [Source; DEPARTURE_COUNT],
}

impl Resolved {
    /// The product it was resolved for.
    pub const fn product(&self) -> Product {
        self.product
    }

    /// The merged setting it came from.
    pub const fn spec(&self) -> &Spec {
        &self.spec
    }

    /// A standard's level in force, and why.
    pub const fn effective(&self, s: Standard) -> Effective {
        self.effective[s.index()]
    }

    /// A standard's level in force.
    pub const fn level(&self, s: Standard) -> Level {
        self.effective[s.index()].level
    }

    /// The deliberate departures (D, O, X) that are on.
    pub const fn active(&self) -> DepartureSet {
        self.active
    }

    /// The rows the setting turns off but that cannot be turned off yet:
    /// shortfalls, and D rows with no switch (owner, Q2: strict still
    /// starts, and lists them).
    pub const fn residual(&self) -> DepartureSet {
        self.residual
    }

    /// The shortfalls (G rows) where the setting does not ask for them to
    /// be off: declared, not departures by choice.
    pub const fn shortfalls(&self) -> DepartureSet {
        self.shortfalls
    }

    /// Whether the row is in effect, by choice or not: active, residual
    /// or a shortfall.
    pub const fn is_on(&self, id: Id) -> bool {
        self.active.contains(id) || self.residual.contains(id) || self.shortfalls.contains(id)
    }

    /// The PTP values in force on one instance, or the conflict between
    /// two strict standards on it (design 1.6).
    pub fn ptp(&self, instance: &Instance<'_>) -> Result<PtpParameters, PtpRefusal> {
        ptp::parameters(self, instance)
    }

    /// The line for status screens (design 3.4):
    /// `Conformance: <spec> · active: <ids> · residual: <ids>`.
    pub fn status_line(&self) -> impl fmt::Display + '_ {
        StatusLine(self)
    }
}

struct StatusLine<'a>(&'a Resolved);

impl fmt::Display for StatusLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Conformance: {} · active: {} · residual: {}",
            self.0.spec, self.0.active, self.0.residual
        )
    }
}

/// Flags that the setting refuses: one [`Refusal`] per ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    ids: DepartureSet,
    flagged: DepartureSet,
    resolved: Resolved,
}

impl Refused {
    /// The refused IDs.
    pub const fn ids(&self) -> DepartureSet {
        self.ids
    }

    /// One refusal per ID, in registry order.
    pub fn refusals(&self) -> impl Iterator<Item = Refusal<'_>> + '_ {
        self.ids.iter().map(move |id| Refusal {
            id,
            by_flag: self.flagged.contains(id),
            resolved: &self.resolved,
        })
    }
}

impl fmt::Display for Refused {
    /// Each refusal, one after the other.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, r) in self.refusals().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            write!(f, "{r}")?;
        }
        Ok(())
    }
}

/// One refused flag or mode, in the message shape of design 3.3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal<'a> {
    /// The departure.
    pub id: Id,
    by_flag: bool,
    resolved: &'a Resolved,
}

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = self.id.departure();
        let r = self.resolved;
        if self.by_flag {
            f.write_str("error: ")?;
            f.write_str(d.switch.unwrap_or(d.id))?;
        } else {
            write!(f, "error: {} always runs {}, which", r.product, d.ours)?;
        }
        f.write_str(" departs from ")?;
        for (i, c) in d.clauses.iter().enumerate() {
            if i > 0 {
                f.write_str(if i + 1 == d.clauses.len() {
                    " and "
                } else {
                    ", "
                })?;
            }
            write!(f, "{c}")?;
        }
        write!(f, "\n  (departure {}).\n  ", d.id)?;
        match r.spec.departure(self.id) {
            Some(false) => {
                write!(f, "{} is off here", d.id)?;
                if let Some((_, src)) = setting_source(r, self.id) {
                    write!(f, " (from {src})")?;
                }
                f.write_str(".")?;
            }
            _ => {
                let strict = d.standards().find(|&s| r.level(s) == Level::Strict);
                if let Some(s) = strict {
                    write!(f, "{s} is strict here (")?;
                    match r.effective(s).origin {
                        Origin::Own(src) => write!(f, "from {}: {}=strict", src, s.key())?,
                        Origin::Global(Source::CommandLine) => {
                            f.write_str("from --conformance strict")?
                        }
                        Origin::Global(src) => write!(f, "from {src}: strict")?,
                        Origin::Referenced(by) => write!(f, "{by} is strict and references it")?,
                    }
                    f.write_str(").")?;
                }
            }
        }
        let mut allow = r.spec;
        // A refused row is never a choice, so this cannot fail.
        let _ = allow.set_departure(self.id, Some(true));
        write!(f, "\n  To allow it: --conformance {allow}")
    }
}

fn setting_source(r: &Resolved, id: Id) -> Option<(bool, Source)> {
    r.spec.departure(id).map(|on| (on, r.sources[id.index()]))
}

/// Resolves a setting for a product. `flags` are the O and X rows whose
/// flag or mode was asked for (other rows in it are ignored).
///
/// For each row that applies to the product: a departure override wins;
/// else the row is off if any standard it touches is strict (each
/// standard's level comes from its own override, else from a strict
/// standard that references it, else from the global); else it keeps its
/// kind's default. Then:
///
/// * D: on unless off. Off with no switch: residual.
/// * G: off goes to residual; otherwise listed as a shortfall.
/// * O: on only if its flag was given (or the product has it on by
///   default, Route's page). Off with its flag: refused, unless the row
///   is `strict_ok` and only strict made it off. Off by default: off.
/// * X: on when asked for (or always, the phone's no-PTP). Off: refused.
/// * E, S: never active; older editions have no strict mode yet, and a
///   choice is not a departure.
// No allocation (no_std, no alloc), so the refusal is returned whole.
#[allow(clippy::result_large_err)]
pub fn resolve(
    setting: &Setting,
    product: Product,
    flags: DepartureSet,
) -> Result<Resolved, Refused> {
    let spec = setting.spec();
    let effective = levels(setting);
    let mut resolved = Resolved {
        product,
        spec,
        effective,
        active: DepartureSet::EMPTY,
        residual: DepartureSet::EMPTY,
        shortfalls: DepartureSet::EMPTY,
        sources: [Source::Builtin; DEPARTURE_COUNT],
    };
    for id in Id::all() {
        if let Some((_, src)) = setting.departure(id) {
            resolved.sources[id.index()] = src;
        }
    }
    let mut refused = DepartureSet::EMPTY;
    let mut flagged = DepartureSet::EMPTY;
    for id in Id::all() {
        let d = id.departure();
        if !d.applies_to(product) {
            continue;
        }
        let over = spec.departure(id);
        let strict = d
            .standards()
            .any(|s| effective[s.index()].level == Level::Strict);
        let off = match over {
            Some(on) => !on,
            None => strict,
        };
        match d.kind {
            Kind::D => {
                if !off {
                    resolved.active.insert(id);
                } else if d.switch.is_none() {
                    resolved.residual.insert(id);
                }
            }
            Kind::G => {
                if off {
                    resolved.residual.insert(id);
                } else {
                    resolved.shortfalls.insert(id);
                }
            }
            Kind::O | Kind::X => {
                let by_flag = flags.contains(id);
                let by_default = d.default_on.contains(product);
                if !by_flag && !by_default {
                    continue;
                }
                if !off || (over.is_none() && d.strict_ok) {
                    resolved.active.insert(id);
                } else if by_flag || d.kind == Kind::X {
                    refused.insert(id);
                    if by_flag {
                        flagged.insert(id);
                    }
                }
                // Else an O row on by default only, with a switch: off.
            }
            Kind::E | Kind::S => {}
        }
    }
    if refused.is_empty() {
        Ok(resolved)
    } else {
        Err(Refused {
            ids: refused,
            flagged,
            resolved,
        })
    }
}

/// Each standard's level and why: its own override, else strict if a
/// standard that references it is strict, else the global.
fn levels(setting: &Setting) -> [Effective; STANDARD_COUNT] {
    let (global, gsrc) = setting.global();
    let mut out = [Effective {
        level: global,
        origin: Origin::Global(gsrc),
    }; STANDARD_COUNT];
    let mut done = [false; STANDARD_COUNT];
    for s in Standard::ALL {
        level_of(setting, s, &mut out, &mut done);
    }
    out
}

fn level_of(
    setting: &Setting,
    s: Standard,
    out: &mut [Effective; STANDARD_COUNT],
    done: &mut [bool; STANDARD_COUNT],
) -> Effective {
    if done[s.index()] {
        return out[s.index()];
    }
    let e = if let Some((level, src)) = setting.standard(s) {
        Effective {
            level,
            origin: Origin::Own(src),
        }
    } else if setting.global().0 == Level::Strict {
        // Strict already; a reference adds nothing to say.
        Effective {
            level: Level::Strict,
            origin: Origin::Global(setting.global().1),
        }
    } else {
        let mut by = None;
        for r in Standard::ALL {
            if r.references().contains(&s) && level_of(setting, r, out, done).level == Level::Strict
            {
                by = Some(r);
                break;
            }
        }
        match by {
            Some(r) => Effective {
                level: Level::Strict,
                origin: Origin::Referenced(r),
            },
            None => {
                let (g, src) = setting.global();
                Effective {
                    level: g,
                    origin: Origin::Global(src),
                }
            }
        }
    };
    out[s.index()] = e;
    done[s.index()] = true;
    e
}
