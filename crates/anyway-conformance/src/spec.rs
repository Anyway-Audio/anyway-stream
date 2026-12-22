// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The spec: the setting's text (design 1.1).
//!
//! ```text
//! spec      = global ("," override)*
//! global    = "anyway" | "strict"
//! override  = standard "=" level          ; aes67=strict
//!           | departure "=" ("on" | "off") ; ptp.serve-hold=on
//! level     = "anyway" | "strict"
//! ```
//!
//! Lower case only. Spaces around an item are allowed and not printed.
//! Within one text, a later item for the same key wins. Printing is
//! canonical: the global, then the standards in [`Standard::ALL`] order,
//! then the departures in registry order, so `parse(print(s)) == s`.

use core::fmt;

use crate::registry::{DEPARTURE_COUNT, DEPARTURES, DepartureSet, Id, Kind, Status};
use crate::standard::{Level, STANDARD_COUNT, Standard};

/// A parsed spec. Every key is either given (`Some`) or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Spec {
    global: Option<Level>,
    standards: [Option<Level>; STANDARD_COUNT],
    departures: [Option<bool>; DEPARTURE_COUNT],
}

impl Default for Spec {
    /// `anyway`, the built-in default.
    fn default() -> Spec {
        Spec::new(Some(Level::Anyway))
    }
}

impl Spec {
    /// A spec with this global and no override.
    pub const fn new(global: Option<Level>) -> Spec {
        Spec {
            global,
            standards: [None; STANDARD_COUNT],
            departures: [None; DEPARTURE_COUNT],
        }
    }

    /// Parses a whole spec: a global first, then overrides.
    pub fn parse(text: &str) -> Result<Spec, ParseError<'_>> {
        parse(text, true)
    }

    /// Parses overrides only, with no global: what an old flag expands to
    /// (design 3.2). An empty text is an empty spec.
    pub fn parse_overrides(text: &str) -> Result<Spec, ParseError<'_>> {
        parse(text, false)
    }

    /// The global level, if given.
    pub const fn global(&self) -> Option<Level> {
        self.global
    }

    /// A standard's override, if given.
    pub const fn standard(&self, s: Standard) -> Option<Level> {
        self.standards[s.index()]
    }

    /// A departure's override (`true` for `on`), if given.
    pub const fn departure(&self, id: Id) -> Option<bool> {
        self.departures[id.index()]
    }

    /// Sets or clears the global.
    pub fn set_global(&mut self, level: Option<Level>) {
        self.global = level;
    }

    /// Sets or clears a standard's override. `strict` on an older
    /// edition is refused, as when parsed.
    pub fn set_standard(
        &mut self,
        s: Standard,
        level: Option<Level>,
    ) -> Result<(), ParseErrorKind> {
        if level == Some(Level::Strict) && !s.strict_offered() {
            return Err(ParseErrorKind::StrictNotOffered);
        }
        self.standards[s.index()] = level;
        Ok(())
    }

    /// Sets or clears a departure's override. A choice (S row) is
    /// refused, as when parsed.
    pub fn set_departure(&mut self, id: Id, on: Option<bool>) -> Result<(), ParseErrorKind> {
        if on.is_some() && id.departure().kind == Kind::S {
            return Err(ParseErrorKind::AChoice);
        }
        self.departures[id.index()] = on;
        Ok(())
    }

    /// The retired IDs the spec names: allowed, and to be warned about.
    pub fn retired(&self) -> DepartureSet {
        let mut set = DepartureSet::EMPTY;
        for id in Id::all() {
            if self.departure(id).is_some()
                && matches!(id.departure().status, Status::Retired { .. })
            {
                set.insert(id);
            }
        }
        set
    }

    /// Whether the spec has no global and no override.
    pub fn is_empty(&self) -> bool {
        self.global.is_none()
            && self.standards.iter().all(Option::is_none)
            && self.departures.iter().all(Option::is_none)
    }
}

impl fmt::Display for Spec {
    /// The canonical text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        let mut sep = |f: &mut fmt::Formatter<'_>| {
            if first {
                first = false;
                Ok(())
            } else {
                f.write_str(",")
            }
        };
        if let Some(g) = self.global {
            sep(f)?;
            f.write_str(g.key())?;
        }
        for s in Standard::ALL {
            if let Some(level) = self.standards[s.index()] {
                sep(f)?;
                write!(f, "{}={}", s.key(), level.key())?;
            }
        }
        for id in Id::all() {
            if let Some(on) = self.departures[id.index()] {
                sep(f)?;
                write!(f, "{}={}", id.name(), if on { "on" } else { "off" })?;
            }
        }
        Ok(())
    }
}

/// What was wrong with a spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParseErrorKind {
    /// The text is empty.
    Empty,
    /// An item between two commas is empty.
    EmptyItem,
    /// The first item is not `anyway` or `strict`.
    NoGlobal,
    /// A second global.
    GlobalTwice,
    /// A global where only overrides are read (an old flag's expansion).
    GlobalNotAllowed,
    /// An override with no `=`.
    NoValue,
    /// No standard has this key.
    UnknownStandard,
    /// No departure has this ID.
    UnknownDeparture,
    /// A standard's value is not `anyway` or `strict`.
    NotALevel,
    /// A departure's value is not `on` or `off`.
    NotOnOff,
    /// `strict` on an older edition, which has no strict mode yet.
    StrictNotOffered,
    /// An override on a choice (S row), which is not a departure.
    AChoice,
}

impl ParseErrorKind {
    const fn words(self) -> &'static str {
        match self {
            ParseErrorKind::Empty => "the conformance setting is empty",
            ParseErrorKind::EmptyItem => "an empty item",
            ParseErrorKind::NoGlobal => "the setting must start with anyway or strict, not",
            ParseErrorKind::GlobalTwice => "anyway or strict is given twice:",
            ParseErrorKind::GlobalNotAllowed => "only overrides are read here, not",
            ParseErrorKind::NoValue => "an override needs =, as in aes67=strict or ID=on:",
            ParseErrorKind::UnknownStandard => "unknown standard",
            ParseErrorKind::UnknownDeparture => "unknown departure",
            ParseErrorKind::NotALevel => "a standard is set to anyway or strict:",
            ParseErrorKind::NotOnOff => "a departure is set to on or off:",
            ParseErrorKind::StrictNotOffered => "no strict mode yet for this older edition:",
            ParseErrorKind::AChoice => {
                "a choice the standard leaves open, not a departure; nothing to switch:"
            }
        }
    }
}

/// A spec that could not be read, with the item at fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError<'a> {
    /// What was wrong.
    pub kind: ParseErrorKind,
    /// The item at fault (empty for [`ParseErrorKind::Empty`]).
    pub item: &'a str,
    /// For an unknown name: the nearest known one, if one is near.
    pub nearest: Option<&'static str>,
}

impl fmt::Display for ParseError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind.words())?;
        if self.kind != ParseErrorKind::Empty && self.kind != ParseErrorKind::EmptyItem {
            write!(f, " '{}'", self.item)?;
        }
        if let Some(n) = self.nearest {
            write!(f, " (did you mean {n}?)")?;
        }
        Ok(())
    }
}

fn parse(text: &str, want_global: bool) -> Result<Spec, ParseError<'_>> {
    let err = |kind, item| ParseError {
        kind,
        item,
        nearest: None,
    };
    if text.trim().is_empty() {
        return if want_global {
            Err(err(ParseErrorKind::Empty, ""))
        } else {
            Ok(Spec::new(None))
        };
    }
    let mut spec = Spec::new(None);
    for (i, raw) in text.split(',').enumerate() {
        let item = raw.trim();
        if item.is_empty() {
            return Err(err(ParseErrorKind::EmptyItem, item));
        }
        let global = Level::from_key(item);
        if i == 0 && want_global {
            match global {
                Some(g) => {
                    spec.global = Some(g);
                    continue;
                }
                None => return Err(err(ParseErrorKind::NoGlobal, item)),
            }
        }
        if global.is_some() {
            let kind = if want_global {
                ParseErrorKind::GlobalTwice
            } else {
                ParseErrorKind::GlobalNotAllowed
            };
            return Err(err(kind, item));
        }
        let Some((key, value)) = item.split_once('=') else {
            return Err(err(ParseErrorKind::NoValue, item));
        };
        let (key, value) = (key.trim(), value.trim());
        if key.contains('.') {
            let Some(id) = Id::from_name(key) else {
                return Err(ParseError {
                    kind: ParseErrorKind::UnknownDeparture,
                    item: key,
                    nearest: nearest(key, DEPARTURES.iter().map(|d| d.id)),
                });
            };
            let on = match value {
                "on" => true,
                "off" => false,
                _ => return Err(err(ParseErrorKind::NotOnOff, item)),
            };
            spec.set_departure(id, Some(on))
                .map_err(|kind| err(kind, item))?;
        } else {
            let Some(s) = Standard::from_key(key) else {
                return Err(ParseError {
                    kind: ParseErrorKind::UnknownStandard,
                    item: key,
                    nearest: nearest(key, Standard::ALL.iter().map(|s| s.key())),
                });
            };
            let Some(level) = Level::from_key(value) else {
                return Err(err(ParseErrorKind::NotALevel, item));
            };
            spec.set_standard(s, Some(level))
                .map_err(|kind| err(kind, item))?;
        }
    }
    Ok(spec)
}

/// The name nearest to `word` by edit distance, if it is within a third
/// of the word's length (at least 2).
fn nearest<'n>(word: &str, names: impl Iterator<Item = &'n str>) -> Option<&'n str> {
    let limit = (word.len() / 3).max(2);
    let mut best: Option<(usize, &str)> = None;
    for name in names {
        let Some(dist) = distance(word.as_bytes(), name.as_bytes()) else {
            continue;
        };
        if dist <= limit && best.is_none_or(|(b, _)| dist < b) {
            best = Some((dist, name));
        }
    }
    best.map(|(_, n)| n)
}

/// Levenshtein distance, for words of at most 63 bytes (`None` past).
fn distance(a: &[u8], b: &[u8]) -> Option<usize> {
    const MAX: usize = 64;
    if a.len() >= MAX || b.len() >= MAX {
        return None;
    }
    let mut prev = [0usize; MAX];
    let mut cur = [0usize; MAX];
    for (j, p) in prev.iter_mut().enumerate().take(b.len() + 1) {
        *p = j;
    }
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev[..=b.len()].copy_from_slice(&cur[..=b.len()]);
    }
    Some(prev[b.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_counts_edits() {
        assert_eq!(distance(b"kitten", b"sitting"), Some(3));
        assert_eq!(distance(b"", b"abc"), Some(3));
        assert_eq!(distance(b"same", b"same"), Some(0));
        assert_eq!(distance(&[b'a'; 64], b"a"), None);
    }
}
