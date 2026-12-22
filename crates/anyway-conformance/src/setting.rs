// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The setting from every source, merged (design 1.5, "Sources").
//!
//! Each key (the global, each standard, each departure) keeps the value
//! of the latest source that gave it. Specificity is the resolver's
//! business, not this one's: a departure override from the product's
//! file still beats a global `strict` from the command line, because a
//! departure override beats any standard level and any global.

use core::fmt;

use crate::registry::{DEPARTURE_COUNT, Id};
use crate::spec::Spec;
use crate::standard::{Level, STANDARD_COUNT, Standard};

/// Where an item came from, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    /// The built-in default: `anyway`.
    Builtin,
    /// The product's file: `clock.toml`, or Route's patch file.
    File,
    /// Old flags, expanded to spec items (design 3.2).
    OldFlags,
    /// `--conformance` on the command line. Pins the setting.
    CommandLine,
    /// A change made at run time over AES70 or the page.
    Runtime,
}

impl Source {
    /// In words, for messages.
    pub const fn words(self) -> &'static str {
        match self {
            Source::Builtin => "the built-in default",
            Source::File => "the product's file",
            Source::OldFlags => "a deprecated flag",
            Source::CommandLine => "--conformance",
            Source::Runtime => "a change at run time",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.words())
    }
}

/// A change at run time, refused because the command line pinned the
/// setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pinned;

impl fmt::Display for Pinned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the conformance setting was given with --conformance on the command line, \
             so it cannot be changed at run time",
        )
    }
}

/// The merged setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Setting {
    global: (Level, Source),
    standards: [Option<(Level, Source)>; STANDARD_COUNT],
    departures: [Option<(bool, Source)>; DEPARTURE_COUNT],
    pinned: bool,
}

impl Default for Setting {
    fn default() -> Setting {
        Setting::new()
    }
}

impl Setting {
    /// The built-in default alone: `anyway`.
    pub const fn new() -> Setting {
        Setting {
            global: (Level::Anyway, Source::Builtin),
            standards: [None; STANDARD_COUNT],
            departures: [None; DEPARTURE_COUNT],
            pinned: false,
        }
    }

    /// The built-in default with one spec over it.
    pub fn from_spec(source: Source, spec: &Spec) -> Setting {
        let mut s = Setting::new();
        // Only Runtime can be refused, and nothing has pinned a new setting.
        let _ = s.apply(source, spec);
        s
    }

    /// Lays a spec from `source` over the setting. For each key the spec
    /// gives, the value is taken unless a later source already gave it
    /// (so the order of calls does not matter). A spec from the command
    /// line pins the setting: a run-time change is then refused, and
    /// nothing is changed.
    pub fn apply(&mut self, source: Source, spec: &Spec) -> Result<(), Pinned> {
        if source == Source::Runtime && self.pinned {
            return Err(Pinned);
        }
        if source == Source::CommandLine {
            self.pinned = true;
        }
        if let Some(g) = spec.global()
            && source >= self.global.1
        {
            self.global = (g, source);
        }
        for s in Standard::ALL {
            if let Some(level) = spec.standard(s) {
                let slot = &mut self.standards[s.index()];
                if slot.is_none_or(|(_, have)| source >= have) {
                    *slot = Some((level, source));
                }
            }
        }
        for id in Id::all() {
            if let Some(on) = spec.departure(id) {
                let slot = &mut self.departures[id.index()];
                if slot.is_none_or(|(_, have)| source >= have) {
                    *slot = Some((on, source));
                }
            }
        }
        Ok(())
    }

    /// The global level and where it came from.
    pub const fn global(&self) -> (Level, Source) {
        self.global
    }

    /// A standard's override and its source, if any source gave one.
    pub const fn standard(&self, s: Standard) -> Option<(Level, Source)> {
        self.standards[s.index()]
    }

    /// A departure's override and its source, if any source gave one.
    pub const fn departure(&self, id: Id) -> Option<(bool, Source)> {
        self.departures[id.index()]
    }

    /// Whether `--conformance` was given on the command line.
    pub const fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// The merged setting as one spec (what a status screen prints).
    pub fn spec(&self) -> Spec {
        let mut spec = Spec::new(Some(self.global.0));
        for s in Standard::ALL {
            if let Some((level, _)) = self.standards[s.index()] {
                // Each value came through a Spec, so it is allowed.
                let _ = spec.set_standard(s, Some(level));
            }
        }
        for id in Id::all() {
            if let Some((on, _)) = self.departures[id.index()] {
                let _ = spec.set_departure(id, Some(on));
            }
        }
        spec
    }
}
