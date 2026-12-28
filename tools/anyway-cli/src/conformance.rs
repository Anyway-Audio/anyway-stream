// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `--conformance`: the setting from the flags, resolved for Stream, and
//! what it asks of the PTP service and the commands
//! (Anyway Base's docs/design/conformance.md).

use std::fmt;

use anyway_stream::conformance::{
    id, resolve, DepartureSet, Level, Product, Resolved, Setting, Source, Spec, Standard,
};
use anyway_stream::ptp_service::{Election, PtpProfile};

/// What `--aes67-defaults` stands for, now deprecated: the three rows of
/// AES67's Annex A defaults, and the foreign-leader window, off.
pub(crate) const AES67_DEFAULTS_SPEC: &str = "anyway,aes67.priority1=off,\
    aes67.announce-interval=off,aes67.announce-timeout=off,ptp.foreign-window-floor=off";

/// The three rows Stream switches together: off, the AES67 profile runs
/// with its Annex A defaults (`PtpProfile::Aes67Defaults`). All three are
/// AES67's, so a setting by standard never mixes them.
const ANNEX_A: [&str; 3] = [
    "aes67.priority1",
    "aes67.announce-interval",
    "aes67.announce-timeout",
];

/// Every row on by default that Stream turns off when the setting says so.
/// The registry is a crate of its own, taken by a caret requirement, so a
/// newer one can hold a row this program knows nothing of: such a row is
/// said to be residual, never passed over as carried out.
const CARRIED_OUT: [&str; 17] = [
    ANNEX_A[0],
    ANNEX_A[1],
    ANNEX_A[2],
    "ptp.foreign-window-floor",
    "ptp.follow-then-take-over",
    "ptp.serve-hold",
    "ptp.two-worse-announces",
    "ptp.sync-required",
    "ptp.records-kept",
    "ptp.stated-interval",
    "ptp.listen-floor",
    "ptp.first-delay-req",
    "aes67.sync-fallback",
    "aes67.late-burst",
    "aes67.unicast-keepalive",
    "st2110-10.tsmode",
    "st2110-10.fragments",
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
    /// `ptp --lead-on`: a port that leads another network.
    pub lead_on: bool,
    /// `send --keep-alive watch` or `off`.
    pub never_stops: bool,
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
    /// The AES67 profile with its Annex A defaults (the three rows off).
    pub annex_a: bool,
    /// The election (`ptp.follow-then-take-over`, `ptp.serve-hold`,
    /// `ptp.two-worse-announces`), and `ptp.foreign-window-floor`.
    pub election: Election,
    /// `send` writes TSMODE and TSDELAY (`st2110-10.tsmode` off).
    pub timestamp_mode: bool,
    /// What the setting turns off and this command cannot: residual, with
    /// those of `resolved`.
    pub stays: DepartureSet,
    /// A sender woken late sends all that fell due (`aes67.late-burst`):
    /// off, it skips what is later than AES67-2023 7.5's limit.
    pub late_burst: bool,
    /// A unicast send whose receiver was never heard goes on
    /// (`aes67.unicast-keepalive`): off, it stops as AES67-2023 6.3 says.
    pub unheard_goes_on: bool,
    /// A send whose packets are larger than its interface takes goes, in
    /// fragments (`st2110-10.fragments`): off, it is refused.
    pub fragments: bool,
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
        // A standard is not said to be strict where one it builds on
        // departs, without saying so.
        let but: String = self
            .undercut()
            .iter()
            .map(|u| format!(" ({})", u.words()))
            .collect();
        format!(
            "Conformance: {}{but} · active: {} · residual: {residual}",
            self.resolved.spec(),
            self.resolved.active(),
        )
    }

    /// The standards set to `anyway` under strict ones that build on them,
    /// where that leaves a departure on.
    pub(crate) fn undercut(&self) -> Vec<Undercut> {
        let mut out: Vec<Undercut> = Vec::new();
        for under in Standard::ALL {
            let departs = self
                .resolved
                .active()
                .iter()
                .any(|id| id.departure().standards().any(|s| s == under));
            if self.resolved.level(under) == Level::Strict || !departs {
                continue;
            }
            let strict: Vec<Standard> = Standard::ALL
                .into_iter()
                .filter(|&s| self.resolved.level(s) == Level::Strict && builds_on(s, under))
                .collect();
            if !strict.is_empty() {
                out.push(Undercut { strict, under });
            }
        }
        out
    }

    /// What to say at the start, beside the status line, for a command that
    /// runs PTP under `profile` (`None`: one that runs none): a strict
    /// standard whose PTP departs, and strict for ST 2059-2, or for a
    /// standard that builds on it, as ST 2110's do, without its PTP profile
    /// (which `card` cannot take).
    pub(crate) fn warnings(&self, profile: Option<PtpProfile>, card: bool) -> Vec<String> {
        let mut out: Vec<String> = self
            .undercut()
            .iter()
            .map(|u| {
                format!(
                    "Conformance: warning: {}: {} is set, so what it asks is not kept",
                    u.words(),
                    self.departing_overrides(u).join(" and "),
                )
            })
            .collect();
        let needing: Vec<&str> = Standard::ALL
            .into_iter()
            .filter(|&s| s == Standard::St2059_2 || builds_on(s, Standard::St2059_2))
            .filter(|&s| self.resolved.level(s) == Level::Strict)
            .map(Standard::key)
            .collect();
        let Some(profile) = profile.filter(|&p| p != PtpProfile::St2059_2) else {
            return out;
        };
        if needing.is_empty() {
            return out;
        }
        let values = if self.annex_a && profile == PtpProfile::Aes67Defaults {
            "with AES67 Annex A's values, not that profile's"
        } else {
            "with values that are not that profile's"
        };
        let way = if card {
            "`card` takes no other, so this is not strict for them"
        } else {
            "give --ptp-profile st2059-2 for them"
        };
        out.push(format!(
            "Conformance: warning: strict for {} needs the PTP profile of SMPTE ST 2059-2, and \
             PTP runs under the {} profile here, {values}: {way}",
            needing.join(", "),
            profile.name(),
        ));
        out
    }

    /// The overrides to `anyway`, as they are given, that leave what `u`
    /// names departing: of that standard, or of one between it and the
    /// strict one.
    fn departing_overrides(&self, u: &Undercut) -> Vec<String> {
        Standard::ALL
            .into_iter()
            .filter(|&s| self.resolved.spec().standard(s) == Some(Level::Anyway))
            .filter(|&s| s == u.under || builds_on(s, u.under))
            .filter(|&s| u.strict.iter().any(|&strict| builds_on(strict, s)))
            .map(|s| format!("{}=anyway", s.key()))
            .collect()
    }
}

/// Strict standards, and one they build on that departs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Undercut {
    strict: Vec<Standard>,
    under: Standard,
}

impl Undercut {
    /// `aes67 strict, but its PTP departs`.
    fn words(&self) -> String {
        let keys: Vec<&str> = self.strict.iter().map(|s| s.key()).collect();
        let its = if keys.len() == 1 { "its" } else { "their" };
        let under = match self.under {
            Standard::Ptp => "PTP",
            other => other.key(),
        };
        format!("{} strict, but {its} {under} departs", keys.join(", "))
    }
}

/// Whether `standard` references `under`, itself or through another.
fn builds_on(standard: Standard, under: Standard) -> bool {
    standard
        .references()
        .iter()
        .any(|&s| s == under || builds_on(s, under))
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

/// Resolves `setting` for Stream with the flags given, and says what it
/// asks: refused (exit status 2) when a flag departs where the setting
/// has it off, or the three Annex A rows are not alike.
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
        let all = |on: bool| {
            let mut spec = *resolved.spec();
            for name in ANNEX_A {
                let _ = spec.set_departure(id(name), Some(on));
            }
            spec
        };
        return Err(Refused(format!(
            "error: {} switch together in this version (they are AES67 Annex A's \
             default values)\n  (here: {}).\n  \
             To have the standard's values: --conformance {}\n  \
             To have this program's: --conformance {}",
            ANNEX_A.join(", "),
            said.join(", "),
            all(false),
            all(true),
        )));
    }
    if flags.never_stops && !on("aes67.unicast-keepalive") {
        let mut fix = *resolved.spec();
        let _ = fix.set_departure(id("aes67.unicast-keepalive"), Some(true));
        return Err(Refused(format!(
            "error: --keep-alive watch and off depart from AES67-2023 6.3\n  \
             (departure aes67.unicast-keepalive).\n  \
             It is off here (from --conformance).\n  \
             To allow it: --conformance {fix}"
        )));
    }
    if flags.lead_on && !on("ptp.sync-required") {
        let mut fix = *resolved.spec();
        let _ = fix.set_departure(id("ptp.sync-required"), Some(true));
        return Err(Refused(format!(
            "error: --lead-on departs from IEEE 1588-2019 9.3.3 and 9.3.5\n  \
             (as departure ptp.sync-required does).\n  \
             It is off here (from --conformance).\n  \
             To allow it: --conformance {fix}"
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
        .with_foreign_window_floor(match on("ptp.foreign-window-floor") {
            false => Some(false),
            // On where the profile has it off, else as the profile has it.
            true => (!annex[0]).then_some(true),
        })
        .with_sync_needed(on("ptp.sync-required"))
        .with_records_kept(on("ptp.records-kept"))
        .with_stated_interval(on("ptp.stated-interval"))
        .with_listen_floor(on("ptp.listen-floor"))
        .with_early_delay_req(on("ptp.first-delay-req")),
        timestamp_mode: !on("st2110-10.tsmode"),
        stays: not_carried_out(&resolved, &CARRIED_OUT),
        late_burst: on("aes67.late-burst"),
        unheard_goes_on: on("aes67.unicast-keepalive"),
        fragments: on("st2110-10.fragments"),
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
    fn a_receiver_never_heard_is_given_up_with_aes67_strict() {
        for (spec, on) in [
            ("anyway", true),
            ("ptp=strict", true),
            ("strict", false),
            ("aes67=strict", false),
            ("strict,aes67.unicast-keepalive=on", true),
        ] {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            assert_eq!(c.unheard_goes_on, on, "{spec}");
        }
        // A send that never stops contradicts strict, and is refused.
        let never = Flags {
            never_stops: true,
            ..Flags::default()
        };
        assert!(chosen(Some("aes67=strict"), false, never).is_err());
        assert!(chosen(None, false, never).is_ok());
    }

    #[test]
    fn the_late_burst_is_given_up_with_aes67_strict() {
        for (spec, burst) in [
            ("anyway", true),
            ("ptp=strict", true),
            ("strict", false),
            ("aes67=strict", false),
            ("st2110-30=strict", false),
            ("strict,aes67.late-burst=on", true),
            ("aes67.late-burst=off", false),
        ] {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            assert_eq!(c.late_burst, burst, "{spec}");
            let (active, residual) = (c.resolved.active(), c.resolved.residual());
            assert_eq!(active.contains(id("aes67.late-burst")), burst, "{spec}");
            assert!(!residual.contains(id("aes67.late-burst")), "{spec}");
        }
    }

    /// ST 2110-10 6.3 binds what builds on it, and not AES67.
    #[test]
    fn a_send_in_fragments_is_refused_with_st2110_10_strict() {
        for (spec, fragments) in [
            ("anyway", true),
            ("aes67=strict", true),
            ("strict", false),
            ("st2110-10=strict", false),
            ("st2110-31=strict", false),
        ] {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            assert_eq!(c.fragments, fragments, "{spec}");
        }
        assert!(chosen(None, false, Flags::default()).unwrap().fragments);
        let spec = "strict,st2110-10.fragments=on";
        assert!(
            chosen(Some(spec), false, Flags::default())
                .unwrap()
                .fragments
        );
    }

    #[test]
    fn one_departure_back_on_under_strict() {
        let c = chosen(Some("strict,ptp.serve-hold=on"), false, Flags::default()).unwrap();
        let mut expected = Election::STANDARD;
        expected.serve_hold = true;
        assert_eq!(c.election, expected, "strict but for the one row");
        assert!(c.status_line().contains("active: ptp.serve-hold"));
    }

    /// The four rows of IEEE 1588 that strict turns off since the release
    /// after 0.1.0-beta.10, each back on by itself; none is said to stay
    /// under strict.
    #[test]
    fn strict_deletes_records_and_counts_its_own_intervals() {
        let of = |e: Election| {
            [
                ("ptp.records-kept", e.keeps_records),
                ("ptp.stated-interval", e.stated_interval),
                ("ptp.listen-floor", e.listen_floor),
                ("ptp.first-delay-req", e.early_delay_req),
            ]
        };
        for spec in ["strict", "ptp=strict", "st2059-2=strict"] {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            let line = c.status_line();
            for (name, on) in of(c.election) {
                assert!(!on, "{spec}: {name}");
                assert!(!line.contains(name), "{line}");
            }
        }
        for (row, _) in of(Election::ANYWAY) {
            let spec = format!("strict,{row}=on");
            let c = chosen(Some(&spec), false, Flags::default()).unwrap();
            for (name, on) in of(c.election) {
                assert_eq!(on, name == row, "{spec}: {name}");
            }
        }
        let c = chosen(None, false, Flags::default()).unwrap();
        assert!(of(c.election).iter().all(|(_, on)| *on));
    }

    /// PTP is strict too when a standard that builds on it is.
    #[test]
    fn a_better_leader_needs_no_syncs_while_ptp_is_strict() {
        for (text, needed) in [
            ("anyway", true),
            ("strict", false),
            ("strict,ptp.serve-hold=on", false),
            ("strict,ptp.sync-required=on", true),
            ("anyway,ptp.sync-required=off", false),
            ("anyway,ptp=strict", false),
            ("anyway,aes67=strict", false),
            ("anyway,st2059-2=strict", false),
            ("anyway,st2110-30=strict", false),
        ] {
            let c = chosen(Some(text), false, Flags::default()).unwrap();
            assert_eq!(c.election.needs_sync, needed, "{text}");
        }
    }

    #[test]
    fn the_old_flag_is_the_four_annex_a_rows() {
        let c = chosen(None, true, Flags::default()).unwrap();
        assert!(c.annex_a && c.given);
        assert_eq!(
            c.election,
            Election::ANYWAY.with_foreign_window_floor(Some(false)),
            "nothing else changes"
        );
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
        for (mixed, off) in [
            ("strict,aes67.priority1=on", "strict,"),
            ("aes67.priority1=off", "anyway,"),
        ] {
            let e = chosen(Some(mixed), false, Flags::default()).unwrap_err();
            assert!(e.0.contains("switch together"), "{e}");
            // Both settings it gives work.
            let fixes: Vec<&str> =
                e.0.lines()
                    .filter_map(|l| l.split_once("--conformance ").map(|(_, fix)| fix))
                    .collect();
            assert_eq!(fixes.len(), 2, "{e}");
            assert!(fixes.iter().all(|f| f.starts_with(off)), "{e}");
            for (fix, annex_a) in fixes.into_iter().zip([true, false]) {
                let c = chosen(Some(fix), false, Flags::default()).unwrap();
                assert_eq!(c.annex_a, annex_a, "{fix}");
            }
        }
    }

    /// The floor on the foreign-leader window is IEEE 1588's, and goes with
    /// `ptp`, not with AES67's Annex A.
    #[test]
    fn the_foreign_window_floor_switches_by_itself() {
        let floor = |spec: &str| {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            (c.annex_a, c.election.foreign_window_floor)
        };
        assert_eq!(floor("anyway"), (false, None));
        assert_eq!(floor("ptp=strict"), (false, Some(false)));
        assert_eq!(floor("aes67=strict"), (true, Some(false)));
        assert_eq!(floor("aes67=strict,ptp=anyway"), (true, Some(true)));
        assert_eq!(
            floor("strict,ptp.foreign-window-floor=on"),
            (true, Some(true))
        );
    }

    /// Review of e918a36e, 4: a standard named strict whose PTP is set to
    /// depart is not called strict without saying so.
    #[test]
    fn a_strict_standard_whose_ptp_departs_is_said() {
        for (spec, said, given) in [
            (
                "aes67=strict,ptp=anyway",
                "(aes67 strict, but its PTP departs)",
                "ptp=anyway",
            ),
            (
                "st2110-10=strict,st2059-2=anyway",
                "(st2110-10 strict, but its PTP departs)",
                "st2059-2=anyway",
            ),
            (
                "st2110-30=strict,aes67=anyway",
                "(st2110-30 strict, but its aes67 departs)",
                "aes67=anyway",
            ),
        ] {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            let line = c.status_line();
            assert!(line.contains(&format!(" {said} · active: ")), "{line}");
            let warned = c.warnings(None, false).join("\n");
            assert!(warned.contains(&said[1..said.len() - 1]), "{warned}");
            // It names what was given, not what departs by it.
            assert!(warned.contains(&format!(": {given} is set")), "{warned}");
        }
        for spec in [
            "anyway",
            "strict",
            "aes67=strict",
            "ptp=strict",
            "sap=strict",
        ] {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            assert_eq!(c.undercut(), [], "{spec}");
            assert_eq!(c.warnings(None, false), [""; 0], "{spec}");
        }
    }

    /// Review of e918a36e, 2, and of 403a263b, 1: strict for ST 2059-2, by
    /// itself or under a standard of ST 2110, asks for its PTP profile,
    /// which a flag of its own gives; also where AES67 is strict beside it.
    #[test]
    fn strict_for_st_2110_says_that_the_ptp_profile_is_needed() {
        let warned = |spec: &str, given: Option<PtpProfile>, card: bool| {
            let c = chosen(Some(spec), false, Flags::default()).unwrap();
            let own = if c.annex_a {
                PtpProfile::Aes67Defaults
            } else {
                PtpProfile::Aes67Media
            };
            c.warnings(Some(given.unwrap_or(own)), card).join("\n")
        };
        for (spec, names, values) in [
            (
                "st2059-2=strict",
                "for st2059-2 needs",
                "values that are not",
            ),
            ("st2110-10=strict", "st2110-10", "values that are not"),
            ("st2110-31=strict", "st2110-31", "values that are not"),
            ("st2110-30=strict", "st2110-30", "Annex A's values"),
            (
                "st2110-10=strict,aes67=strict",
                "st2110-10",
                "Annex A's values",
            ),
            ("strict", "st2110-30", "Annex A's values"),
        ] {
            let said = warned(spec, None, false);
            assert!(
                said.contains("give --ptp-profile st2059-2"),
                "{spec}: {said}"
            );
            assert!(
                said.contains(names) && said.contains(values),
                "{spec}: {said}"
            );
            let e2e = warned(spec, Some(PtpProfile::Ieee1588E2E), false);
            assert!(e2e.contains("IEEE 1588 default"), "{spec}: {e2e}");
            assert!(!e2e.contains("Annex A"), "{spec}: {e2e}");
            assert!(warned(spec, None, true).contains("`card` takes no other"));
            assert_eq!(
                warned(spec, Some(PtpProfile::St2059_2), false),
                "",
                "{spec}"
            );
        }
        for spec in ["anyway", "aes67=strict", "ptp=strict", "st2022-7=strict"] {
            assert_eq!(warned(spec, None, false), "", "{spec}");
        }
    }

    /// `X=strict` alone is the default with X strict, for every standard
    /// that has a strict mode.
    #[test]
    fn every_standard_can_be_strict_by_itself() {
        use anyway_stream::conformance::{Level, Standard};
        for s in Standard::ALL.into_iter().filter(|s| s.strict_offered()) {
            let short = format!("{}=strict", s.key());
            let long = format!("anyway,{short}");
            let c = chosen(Some(&short), false, Flags::default()).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(c.resolved.level(s), Level::Strict, "{short}");
            let same = chosen(Some(&long), false, Flags::default()).unwrap();
            assert_eq!(c.status_line(), same.status_line(), "{short}");
        }
        let e = chosen(Some("st2059=strict"), false, Flags::default()).unwrap_err();
        assert!(e.0.contains("did you mean st2059-2?"), "{e}");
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
        let leads = Flags {
            lead_on: true,
            ..Flags::default()
        };
        let e = chosen(Some("strict"), false, leads).unwrap_err();
        assert!(e.0.contains("ptp.sync-required=on"), "{e}");
        assert!(chosen(None, false, leads).is_ok());
    }

    #[test]
    fn a_bad_spec_is_refused_with_the_nearest_name() {
        let e = chosen(Some("strict,ptp.serve-hld=on"), false, Flags::default()).unwrap_err();
        assert!(e.0.starts_with("--conformance: "), "{e}");
        assert!(e.0.contains("ptp.serve-hold"), "{e}");
    }
}
