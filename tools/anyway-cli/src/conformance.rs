// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `--conformance`: the setting from the flags, resolved for Stream, and
//! what it asks of the PTP service and the commands
//! (Anyway Base's docs/design/conformance.md).

use std::fmt;

use anyway_stream::conformance::{
    id, resolve, DepartureSet, Id, Level, Product, Resolved, Setting, Source, Spec, Standard,
};
use anyway_stream::ptp_service::Election;

/// What `--aes67-defaults` stands for, now deprecated: the four rows of
/// the AES67 media profile's Annex A defaults, off.
pub(crate) const AES67_DEFAULTS_SPEC: &str = "anyway,aes67.priority1=off,\
    aes67.announce-interval=off,aes67.announce-timeout=off,ptp.foreign-window-floor=off";

/// The four rows Stream switches together: off, the AES67 profile runs
/// with its Annex A defaults (`PtpProfile::Aes67Defaults`).
const ANNEX_A: [&str; 4] = [
    "aes67.priority1",
    "aes67.announce-interval",
    "aes67.announce-timeout",
    "ptp.foreign-window-floor",
];

/// The row of [`sync_needed`].
const SYNC_REQUIRED: &str = "ptp.sync-required";

/// Every row on by default that Stream turns off when the setting says so.
/// The registry is a crate of its own, taken by a caret requirement, so a
/// newer one can hold a row this program knows nothing of: such a row is
/// said to be residual, never passed over as carried out.
const CARRIED_OUT: [&str; 9] = [
    ANNEX_A[0],
    ANNEX_A[1],
    ANNEX_A[2],
    ANNEX_A[3],
    "ptp.follow-then-take-over",
    "ptp.serve-hold",
    "ptp.two-worse-announces",
    "aes67.sync-fallback",
    "st2110-10.tsmode",
];

/// The rows on by default that `resolved` turns off and that are not in
/// `carried_out`: they stay on whatever it says.
fn not_carried_out(resolved: &Resolved, carried_out: &[&str]) -> DepartureSet {
    let mut stays = DepartureSet::EMPTY;
    let Ok(default) = resolve(&Setting::new(), Product::Stream, DepartureSet::EMPTY) else {
        return stays;
    };
    for id in default.active().iter() {
        if !resolved.is_on(id)
            && !resolved.residual().contains(id)
            && !carried_out.contains(&id.name())
        {
            stays.insert(id);
        }
    }
    stays
}

/// A command line the setting refuses: said, and the program exits with
/// status 2.
#[derive(Debug)]
pub(crate) struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The flags that switch a departure on, as the command line gave them.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Flags {
    /// `--ptp-management off`.
    pub management_off: bool,
    /// `--ptp-max-step`.
    pub step_guard: bool,
    /// `send --name-grandmaster`.
    pub name_grandmaster: bool,
    /// `--ptp-delay-mechanism p2p`.
    pub p2p: bool,
    /// `receive --stream-clock` or `send --free-run`.
    pub no_ptp: bool,
    /// `anyway ptp sys`.
    pub ptp_sys: bool,
    /// `anyway ptp sys --ptp-allowed-grandmaster`.
    pub allow_list: bool,
    /// `receive --sync-failure retime`, given.
    pub sync_failure_retime: bool,
}

impl Flags {
    fn departures(self) -> DepartureSet {
        let mut set = DepartureSet::EMPTY;
        for (on, name) in [
            (self.management_off, "ptp.management-off"),
            (self.step_guard, "ptp.step-guard"),
            (self.name_grandmaster, "st2110-10.no-traceable"),
            (self.p2p, "aes67.delay-mechanism-p2p"),
            (self.no_ptp, "aes67.no-ptp"),
            (self.ptp_sys, "ptp.sys-no-management"),
            (self.allow_list, "ptp.leader-allow-list"),
        ] {
            if on {
                set.insert(id(name));
            }
        }
        set
    }
}

/// What the setting asks of Stream.
#[derive(Debug, Clone)]
pub(crate) struct Choice {
    /// The resolved setting, for the status line.
    pub resolved: Resolved,
    /// The AES67 profile with its Annex A defaults (the four rows off).
    pub annex_a: bool,
    /// The election (`ptp.follow-then-take-over`, `ptp.serve-hold`,
    /// `ptp.two-worse-announces`).
    pub election: Election,
    /// `send` writes TSMODE and TSDELAY (`st2110-10.tsmode` off).
    pub timestamp_mode: bool,
    /// What the setting turns off and this command cannot: residual, with
    /// those of `resolved`.
    pub stays: DepartureSet,
    /// `receive` only reports a sync failure (`aes67.sync-fallback` off).
    pub sync_failure_report: bool,
    /// Whether a setting was given at all (`--conformance` or the old
    /// flag): the status line is said only then.
    pub given: bool,
}

impl Choice {
    /// The status line: [`Resolved::status_line`], with what this command
    /// cannot turn off among the residual ones.
    pub(crate) fn status_line(&self) -> String {
        let mut residual = self.resolved.residual();
        for id in self.stays.iter() {
            residual.insert(id);
        }
        format!(
            "Conformance: {} · active: {} · residual: {residual}",
            self.resolved.spec(),
            self.resolved.active(),
        )
    }
}

/// The setting from `--conformance` (pins it) and the deprecated
/// `--aes67-defaults`, with the warning that flag gives.
pub(crate) fn setting(conformance: Option<&str>, aes67_defaults: bool) -> Result<Setting, Refused> {
    let mut setting = Setting::new();
    if aes67_defaults {
        let spec = Spec::parse(AES67_DEFAULTS_SPEC).expect("the alias parses");
        let _ = setting.apply(Source::OldFlags, &spec);
    }
    if let Some(text) = conformance {
        let spec = Spec::parse(text).map_err(|e| Refused(format!("--conformance: {e}")))?;
        let _ = setting.apply(Source::CommandLine, &spec);
    }
    Ok(setting)
}

/// The warning `--aes67-defaults` gives, with the setting it stands for.
pub(crate) fn aes67_defaults_warning() -> String {
    format!(
        "warning: --aes67-defaults is deprecated; it is --conformance {}",
        Spec::parse(AES67_DEFAULTS_SPEC).expect("the alias parses")
    )
}

/// Whether a better master must send Syncs to be followed
/// ([`Election::needs_sync`]): by its row `ptp.sync-required`, once the
/// registry has one that can be switched; until then not while PTP is held
/// to `strict`, by itself or by a standard that builds on it, whatever else
/// is set beside it.
fn sync_needed(resolved: &Resolved) -> bool {
    let by_level = resolved.level(Standard::Ptp) != Level::Strict;
    Id::from_name(SYNC_REQUIRED).map_or(by_level, |id| by_level && resolved.is_on(id))
}

/// Resolves `setting` for Stream with the flags given, and says what it
/// asks: refused (exit status 2) when a flag departs where the setting
/// has it off, or the four Annex A rows are not alike.
pub(crate) fn choose(setting: &Setting, flags: Flags, given: bool) -> Result<Choice, Refused> {
    let resolved = resolve(setting, Product::Stream, flags.departures())
        .map_err(|refused| Refused(refused.to_string()))?;
    let on = |name: &str| resolved.is_on(id(name));
    let annex: Vec<bool> = ANNEX_A.iter().map(|n| on(n)).collect();
    if annex.iter().any(|&a| a != annex[0]) {
        let said: Vec<String> = ANNEX_A
            .iter()
            .zip(&annex)
            .map(|(n, a)| format!("{n}={}", if *a { "on" } else { "off" }))
            .collect();
        return Err(Refused(format!(
            "error: {} switch together in this version (they are the AES67 media \
             profile's Annex A defaults): set all four on or all four off \
             (here: {})",
            ANNEX_A.join(", "),
            said.join(", ")
        )));
    }
    if flags.sync_failure_retime && !on("aes67.sync-fallback") {
        let mut fix = *resolved.spec();
        let _ = fix.set_departure(id("aes67.sync-fallback"), Some(true));
        return Err(Refused(format!(
            "error: --sync-failure retime departs from AES67-2023 4.0\n  \
             (departure aes67.sync-fallback).\n  \
             It is off here (from --conformance).\n  \
             To allow it: --conformance {fix}"
        )));
    }
    Ok(Choice {
        annex_a: !annex[0],
        election: Election::new(
            on("ptp.follow-then-take-over"),
            on("ptp.serve-hold"),
            on("ptp.two-worse-announces"),
        )
        .with_sync_needed(sync_needed(&resolved)),
        timestamp_mode: !on("st2110-10.tsmode"),
        stays: not_carried_out(&resolved, &CARRIED_OUT),
        sync_failure_report: !on("aes67.sync-fallback"),
        given,
        resolved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(text: Option<&str>, old: bool, flags: Flags) -> Result<Choice, Refused> {
        choose(&setting(text, old)?, flags, text.is_some() || old)
    }

    #[test]
    fn anyway_is_today() {
        let c = chosen(None, false, Flags::default()).unwrap();
        assert!(!c.annex_a && !c.timestamp_mode && !c.sync_failure_report && !c.given);
        assert_eq!(c.election, Election::ANYWAY);
    }

    #[test]
    fn strict_asks_for_the_standards_values() {
        let c = chosen(Some("strict"), false, Flags::default()).unwrap();
        assert!(c.annex_a && c.timestamp_mode && c.sync_failure_report && c.given);
        assert_eq!(c.election, Election::STANDARD);
        let line = c.status_line();
        assert!(line.starts_with("Conformance: strict · active: "), "{line}");
        assert!(
            line.contains("residual: ") && line.contains("ptp.manufacturer-identity"),
            "{line}"
        );
    }

    /// A row of a newer registry that this program does not carry out is
    /// said to be residual under strict; of today's there is none.
    #[test]
    fn a_row_this_program_does_not_know_is_residual() {
        let c = chosen(Some("strict"), false, Flags::default()).unwrap();
        assert_eq!(c.stays, DepartureSet::EMPTY, "every row is carried out");
        let known: Vec<&str> = CARRIED_OUT
            .into_iter()
            .filter(|n| *n != "ptp.serve-hold")
            .collect();
        let stays = not_carried_out(&c.resolved, &known);
        assert_eq!(stays, DepartureSet::of(&[id("ptp.serve-hold")]));
        // Left on by the setting, it is active and not residual.
        let c = chosen(Some("anyway"), false, Flags::default()).unwrap();
        assert_eq!(not_carried_out(&c.resolved, &[]), DepartureSet::EMPTY);
    }

    #[test]
    fn one_departure_back_on_under_strict() {
        let c = chosen(Some("strict,ptp.serve-hold=on"), false, Flags::default()).unwrap();
        let expected = Election::new(false, true, false).with_sync_needed(false);
        assert_eq!(c.election, expected, "strict but for the one row");
        assert!(c.status_line().contains("active: ptp.serve-hold"));
    }

    /// PTP is strict too when a standard that builds on it is.
    #[test]
    fn a_better_master_needs_no_syncs_while_ptp_is_strict() {
        for (text, needed) in [
            ("anyway", true),
            ("strict", false),
            ("strict,ptp.serve-hold=on", false),
            ("anyway,ptp=strict", false),
            ("anyway,aes67=strict", false),
            ("anyway,st2059-2=strict", false),
            ("anyway,st2110-30=strict", false),
        ] {
            let resolved = resolve(
                &setting(Some(text), false).unwrap(),
                Product::Stream,
                DepartureSet::EMPTY,
            )
            .unwrap();
            assert_eq!(sync_needed(&resolved), needed, "{text}");
        }
    }

    #[test]
    fn the_old_flag_is_the_four_annex_a_rows() {
        let c = chosen(None, true, Flags::default()).unwrap();
        assert!(c.annex_a && c.given);
        assert_eq!(c.election, Election::ANYWAY, "nothing else changes");
        assert!(!c.timestamp_mode);
        assert!(aes67_defaults_warning().contains(
            "--conformance anyway,aes67.priority1=off,aes67.announce-interval=off,\
             aes67.announce-timeout=off,ptp.foreign-window-floor=off"
        ));
        // An override beats a global from any source, so the command
        // line's `anyway` leaves the flag's four off; naming them wins.
        assert!(
            chosen(Some("anyway"), true, Flags::default())
                .unwrap()
                .annex_a
        );
        let on = "anyway,aes67.priority1=on,aes67.announce-interval=on,\
                  aes67.announce-timeout=on,ptp.foreign-window-floor=on";
        assert!(!chosen(Some(on), true, Flags::default()).unwrap().annex_a);
    }

    #[test]
    fn the_annex_a_rows_switch_together() {
        let e = chosen(Some("strict,aes67.priority1=on"), false, Flags::default()).unwrap_err();
        assert!(e.0.contains("switch together"), "{e}");
    }

    #[test]
    fn a_departing_flag_under_strict_is_refused_with_the_crates_words() {
        let flags = Flags {
            management_off: true,
            ..Flags::default()
        };
        let e = chosen(Some("strict"), false, flags).unwrap_err();
        assert!(e.0.contains("departs from"), "{e}");
        assert!(
            e.0.contains("To allow it: --conformance strict,ptp.management-off=on"),
            "{e}"
        );
        assert!(chosen(Some("strict,ptp.management-off=on"), false, flags).is_ok());
        assert!(chosen(None, false, flags).is_ok());
        let retime = Flags {
            sync_failure_retime: true,
            ..Flags::default()
        };
        let e = chosen(Some("strict"), false, retime).unwrap_err();
        assert!(e.0.contains("aes67.sync-fallback=on"), "{e}");
    }

    #[test]
    fn a_bad_spec_is_refused_with_the_nearest_name() {
        let e = chosen(Some("strict,ptp.serve-hld=on"), false, Flags::default()).unwrap_err();
        assert!(e.0.starts_with("--conformance: "), "{e}");
        assert!(e.0.contains("ptp.serve-hold"), "{e}");
    }
}
