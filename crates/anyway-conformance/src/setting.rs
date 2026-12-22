// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The setting from every source, merged (design 1.5, "Sources").
//!
//! The setting keeps one spec a source, its layer; a source applied
//! again replaces its own layer, so a change at run time reads back as
//! given and a key it set is gone once a later change leaves it out.
//! Each key (the global, each standard, each departure) takes the value
//! of the highest layer that gives it. Specificity is the resolver's
//! business, not this one's: a departure override from the product's
//! file still beats a global `strict` from the command line, because a
//! departure override beats any standard level and any global.

use core::fmt;

use crate::registry::Id;
use crate::spec::Spec;
use crate::standard::{Level, Standard};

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

const SOURCES: [Source; 5] = [
    Source::Builtin,
    Source::File,
    Source::OldFlags,
    Source::CommandLine,
    Source::Runtime,
];

/// The merged setting: one layer a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Setting {
    layers: [Option<Spec>; 5],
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
            layers: [Some(Spec::new(Some(Level::Anyway))), None, None, None, None],
        }
    }

    /// The built-in default with one spec over it.
    pub fn from_spec(source: Source, spec: &Spec) -> Setting {
        let mut s = Setting::new();
        // Only Runtime can be refused, and nothing has pinned a new setting.
        let _ = s.apply(source, spec);
        s
    }

    /// Makes `spec` the layer of `source`, in place of the one it gave
    /// before. The result is the same whatever order the sources come
    /// in, with one exception, which is the pin: a spec from the command
    /// line pins the setting, so a run-time change is then refused and
    /// nothing is changed, and a run-time layer laid before it is dropped.
    pub fn apply(&mut self, source: Source, spec: &Spec) -> Result<(), Pinned> {
        if source == Source::Runtime && self.is_pinned() {
            return Err(Pinned);
        }
        if source == Source::CommandLine {
            self.layers[Source::Runtime as usize] = None;
        }
        self.layers[source as usize] = Some(*spec);
        Ok(())
    }

    /// The layer `source` gave, if it gave one.
    pub const fn layer(&self, source: Source) -> Option<&Spec> {
        self.layers[source as usize].as_ref()
    }

    /// The global level and where it came from.
    pub fn global(&self) -> (Level, Source) {
        self.highest(|spec| spec.global())
            .unwrap_or((Level::Anyway, Source::Builtin))
    }

    /// A standard's override and its source, if any source gave one.
    pub fn standard(&self, s: Standard) -> Option<(Level, Source)> {
        self.highest(|spec| spec.standard(s))
    }

    /// A departure's override and its source, if any source gave one.
    pub fn departure(&self, id: Id) -> Option<(bool, Source)> {
        self.highest(|spec| spec.departure(id))
    }

    fn highest<T>(&self, get: impl Fn(&Spec) -> Option<T>) -> Option<(T, Source)> {
        SOURCES
            .iter()
            .rev()
            .find_map(|&source| self.layer(source).and_then(&get).map(|v| (v, source)))
    }

    /// Whether `--conformance` was given on the command line.
    pub const fn is_pinned(&self) -> bool {
        self.layers[Source::CommandLine as usize].is_some()
    }

    /// The merged setting as one spec (what a status screen prints).
    pub fn spec(&self) -> Spec {
        let mut spec = Spec::new(Some(self.global().0));
        for s in Standard::ALL {
            if let Some((level, _)) = self.standard(s) {
                // Each value came through a Spec, so it is allowed.
                let _ = spec.set_standard(s, Some(level));
            }
        }
        for id in Id::all() {
            if let Some((on, _)) = self.departure(id) {
                let _ = spec.set_departure(id, Some(on));
            }
        }
        spec
    }
}
