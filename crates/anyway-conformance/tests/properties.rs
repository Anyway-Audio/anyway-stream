// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The resolver's properties (design 6.1), over random specs from a
//! seeded generator (the crate takes no dependencies, so no proptest:
//! each property runs over `CASES` specs, the same ones on every run), and
//! over every row and product where that is few enough to try them all.

use anyway_conformance::ptp::{Instance, Profile, PtpParam, PtpValues};
use anyway_conformance::{
    DepartureSet, Id, Kind, Level, Product, Resolved, Setting, Source, Spec, Standard, id, resolve,
};

const CASES: usize = 4_000;

/// xorshift64*, seeded: deterministic.
struct Gen(u64);

impl Gen {
    fn new(seed: u64) -> Gen {
        Gen(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
    fn level(&mut self) -> Level {
        if self.chance(2) {
            Level::Strict
        } else {
            Level::Anyway
        }
    }
    fn product(&mut self) -> Product {
        Product::ALL[self.below(Product::ALL.len())]
    }

    /// A random spec: a global, some standard levels, some departure
    /// switches (none on a choice, no strict on an older edition).
    fn spec(&mut self) -> Spec {
        let mut s = Spec::new(Some(self.level()));
        for st in Standard::ALL {
            if self.chance(4) {
                let l = self.level();
                let l = if st.strict_offered() {
                    l
                } else {
                    Level::Anyway
                };
                s.set_standard(st, Some(l)).unwrap();
            }
        }
        for i in Id::all() {
            if i.departure().kind != Kind::S && self.chance(8) {
                let on = self.chance(2);
                s.set_departure(i, Some(on)).unwrap();
            }
        }
        s
    }

    /// Some of the O and X rows' flags.
    fn flags(&mut self) -> DepartureSet {
        let mut f = DepartureSet::EMPTY;
        for i in Id::all() {
            if matches!(i.departure().kind, Kind::O | Kind::X) && self.chance(3) {
                f.insert(i);
            }
        }
        f
    }
}

fn run(spec: &Spec, product: Product, flags: DepartureSet) -> Option<Resolved> {
    resolve(
        &Setting::from_spec(Source::CommandLine, spec),
        product,
        flags,
    )
    .ok()
}

fn ids(names: &[&str]) -> DepartureSet {
    DepartureSet::of(&names.iter().map(|n| id(n)).collect::<Vec<_>>())
}

/// What strict cannot turn off yet, per product: a reviewed snapshot that
/// shrinks as the design's section 4 lands.
fn residual_snapshot(p: Product) -> DepartureSet {
    match p {
        Product::Stream => ids(&[
            "ptp.follow-then-take-over",
            "ptp.serve-hold",
            "ptp.two-worse-announces",
            "ptp.manufacturer-identity",
            "ptp.profile-identifier",
            "aes67.domain-mismatch",
            "aes67.rtcp",
            "aes67.unicast-keepalive",
            "st2110-10.ipv4-only",
            "sap.interval",
            "sap.hold-cap",
            "sap.ttl",
            "mdns.conflict-hold",
            "aes67.master-ranges",
            "ptp.port-states",
            "ptp.time-source",
            "aes67.gmid-eui64",
            "stream.card-profile",
        ]),
        Product::Clock => ids(&[
            "st2110-10.ipv4-only",
            "aes67.p2p-profile",
            "aes67.gmid-eui64",
        ]),
        Product::Control => ids(&[
            "st2110-10.ipv4-only",
            "mdns.conflict-hold",
            "aes70.exception-events",
            "aes70.no-listener",
            "aes70.client-version",
        ]),
        // Route runs Stream's PTP service (review finding 7).
        Product::Route => ids(&[
            "ptp.follow-then-take-over",
            "ptp.serve-hold",
            "ptp.two-worse-announces",
            "ptp.manufacturer-identity",
            "ptp.profile-identifier",
            "st2110-10.ipv4-only",
            "mdns.conflict-hold",
            "nmos.bcp-003-01",
            "nmos.is-10",
        ]),
        Product::Phone => ids(&[
            "st2110-10.ipv4-only",
            "mdns.conflict-hold",
            "aes70.client-version",
        ]),
    }
}

#[test]
fn strict_with_no_overrides_leaves_only_the_residuals() {
    let strict = Spec::parse("strict").unwrap();
    for p in Product::ALL {
        if p == Product::Phone {
            continue; // never runs PTP: below
        }
        let r = run(&strict, p, DepartureSet::EMPTY).unwrap();
        assert!(r.active().is_empty(), "{p}: active {}", r.active());
        assert_eq!(
            r.residual(),
            residual_snapshot(p),
            "{p}: residual {}",
            r.residual()
        );
        assert!(r.shortfalls().is_empty(), "{p}");
    }
    // The phone: strict AES67 is refused (AES67-2023 4.0); with AES67 left
    // as it is, the rest is strict.
    let s = Setting::from_spec(Source::CommandLine, &strict);
    let e = resolve(&s, Product::Phone, DepartureSet::EMPTY).unwrap_err();
    assert_eq!(e.ids(), ids(&["aes67.no-ptp"]));
    let r = run(
        &Spec::parse("strict,aes67=anyway").unwrap(),
        Product::Phone,
        DepartureSet::EMPTY,
    )
    .unwrap();
    assert_eq!(r.active(), ids(&["aes67.no-ptp"]));
    assert_eq!(r.residual(), residual_snapshot(Product::Phone));
}

/// What each product departs in today, written out against the design's
/// tables (2.2, the Product column), not recomputed from the registry by
/// the resolver's own rule: a wrong kind or product on a row shows here.
fn today_snapshot(p: Product) -> DepartureSet {
    const PTP_STREAM: [&str; 11] = [
        "aes67.priority1",
        "aes67.announce-interval",
        "aes67.announce-timeout",
        "ptp.foreign-window-floor",
        "ptp.follow-then-take-over",
        "ptp.serve-hold",
        "ptp.two-worse-announces",
        "ptp.clock-identity",
        "ptp.manufacturer-identity",
        "ptp.profile-identifier",
        "aes67.sync-fallback",
    ];
    let mut names: Vec<&str> = Vec::new();
    match p {
        Product::Stream => {
            names.extend(PTP_STREAM);
            names.extend([
                "aes67.domain-mismatch",
                "aes67.rtcp",
                "aes67.unicast-keepalive",
                "st2110-10.tsmode",
                "st2110-10.ipv4-only",
                "sap.interval",
                "sap.hold-cap",
                "sap.ttl",
                "mdns.conflict-hold",
            ]);
        }
        Product::Clock => names.extend([
            "aes67.priority1",
            "aes67.announce-interval",
            "aes67.delay-req-interval",
            "ptp.clock-identity",
            "st2110-10.ipv4-only",
            "st2059-2.sm-tlv-off",
            "ptp.management-filtered",
        ]),
        Product::Control => names.extend([
            "st2110-10.ipv4-only",
            "mdns.conflict-hold",
            "aes70.lock-managers",
        ]),
        Product::Route => {
            // Stream's PTP service, and Control's AES70 server.
            names.extend(PTP_STREAM);
            names.extend([
                "st2110-10.ipv4-only",
                "mdns.conflict-hold",
                "aes70.lock-managers",
                "aes70.private-listener",
            ]);
        }
        Product::Phone => {
            names.extend(["st2110-10.ipv4-only", "mdns.conflict-hold", "aes67.no-ptp"])
        }
    }
    ids(&names)
}

#[test]
fn anyway_with_no_flags_is_today() {
    let anyway = Spec::parse("anyway").unwrap();
    for p in Product::ALL {
        let r = run(&anyway, p, DepartureSet::EMPTY).unwrap();
        assert_eq!(r.active(), today_snapshot(p), "{p}: active {}", r.active());
        assert!(r.residual().is_empty(), "{p}");
    }
}

#[test]
fn monotone() {
    let mut g = Gen::new(1);
    let mut tried = 0;
    for _ in 0..CASES {
        let spec = g.spec();
        let p = g.product();
        let flags = g.flags();
        let Some(base) = run(&spec, p, flags) else {
            continue;
        };
        tried += 1;
        // Adding id=off never adds an active departure.
        let i = Id::from_index(g.below(anyway_conformance::DEPARTURE_COUNT)).unwrap();
        if i.departure().kind != Kind::S {
            let mut more = spec;
            more.set_departure(i, Some(false)).unwrap();
            if let Some(r) = run(&more, p, flags) {
                assert!(r.active().is_subset(base.active()), "{more} on {p}");
            }
        }
        // Adding std=strict never adds one.
        let st = Standard::ALL[g.below(Standard::ALL.len())];
        if st.strict_offered() {
            let mut more = spec;
            more.set_standard(st, Some(Level::Strict)).unwrap();
            if let Some(r) = run(&more, p, flags) {
                assert!(r.active().is_subset(base.active()), "{more} on {p}");
            }
        }
        // The active set under strict is a subset of the one under anyway.
        let (mut st_spec, mut an_spec) = (spec, spec);
        st_spec.set_global(Some(Level::Strict));
        an_spec.set_global(Some(Level::Anyway));
        if let (Some(a), Some(b)) = (run(&st_spec, p, flags), run(&an_spec, p, flags)) {
            assert!(a.active().is_subset(b.active()), "{spec} on {p}");
        }
    }
    assert!(tried >= FLOOR, "only {tried} of {CASES} cases resolved");
}

/// The fewest of `CASES` random cases a skipping property must try (the
/// rest are refused and skipped); about 60% resolve today.
const FLOOR: usize = CASES * 2 / 5;

#[test]
fn a_departure_override_beats_every_level() {
    let mut g = Gen::new(2);
    let mut tried = 0;
    for _ in 0..CASES {
        let spec = g.spec();
        let p = g.product();
        let flags = g.flags();
        let Some(r) = run(&spec, p, flags) else {
            continue;
        };
        tried += 1;
        for i in Id::all() {
            let d = i.departure();
            let Some(on) = spec.departure(i) else {
                continue;
            };
            if !d.applies_to(p) {
                assert!(!r.is_on(i));
                continue;
            }
            let in_use = flags.contains(i) || d.default_on.contains(p);
            match (d.kind, on) {
                (Kind::D, true) => assert!(r.active().contains(i), "{spec}: {i}"),
                (Kind::D, false) => assert!(!r.active().contains(i), "{spec}: {i}"),
                (Kind::G, true) => assert!(r.shortfalls().contains(i), "{spec}: {i}"),
                (Kind::G, false) => assert!(r.residual().contains(i), "{spec}: {i}"),
                (Kind::O | Kind::X, true) => {
                    assert_eq!(r.active().contains(i), in_use, "{spec}: {i}")
                }
                (Kind::O | Kind::X, false) => assert!(!r.active().contains(i), "{spec}: {i}"),
                (Kind::E | Kind::S, _) => assert!(!r.is_on(i)),
            }
        }
    }
    assert!(tried >= FLOOR, "only {tried} of {CASES} cases resolved");
}

#[test]
fn a_standard_level_beats_the_global_and_references_reach() {
    let mut g = Gen::new(3);
    let mut tried = 0;
    for _ in 0..CASES {
        let spec = g.spec();
        let Some(r) = run(&spec, Product::Stream, DepartureSet::EMPTY) else {
            continue;
        };
        tried += 1;
        for st in Standard::ALL {
            match spec.standard(st) {
                Some(l) => assert_eq!(r.level(st), l, "{spec}: {st}"),
                None => {
                    let referenced = Standard::ALL
                        .iter()
                        .any(|by| by.references().contains(&st) && r.level(*by) == Level::Strict);
                    let want = if referenced {
                        Level::Strict
                    } else {
                        spec.global().unwrap()
                    };
                    assert_eq!(r.level(st), want, "{spec}: {st}");
                }
            }
        }
    }
    // With no flags fewer are refused than in the properties above.
    assert!(tried >= FLOOR, "only {tried} of {CASES} cases resolved");
    // st2110-30=strict reaches st2110-10, aes67, st2059-2 and ptp under
    // either global.
    for global in ["anyway", "strict"] {
        let spec = Spec::parse(&format!("{global},st2110-30=strict")).unwrap();
        let r = run(&spec, Product::Stream, DepartureSet::EMPTY).unwrap();
        for st in [
            Standard::St2110_10,
            Standard::Aes67,
            Standard::St2059_2,
            Standard::Ptp,
        ] {
            assert_eq!(r.level(st), Level::Strict, "{spec}: {st}");
        }
    }
}

#[test]
fn later_sources_win_within_one_specificity() {
    let sources = [
        Source::Builtin,
        Source::File,
        Source::OldFlags,
        Source::CommandLine,
        Source::Runtime,
    ];
    let mut g = Gen::new(4);
    let mut tried = 0;
    for _ in 0..CASES / 4 {
        let a = g.spec();
        let b = g.spec();
        let (i, j) = (g.below(4), 1 + g.below(4));
        let (lo, hi) = if i < j {
            (sources[i], sources[j])
        } else {
            continue;
        };
        if hi == Source::Runtime && lo == Source::CommandLine {
            continue; // pinned: refused
        }
        tried += 1;
        let mut s = Setting::new();
        s.apply(lo, &a).unwrap();
        s.apply(hi, &b).unwrap();
        let merged = s.spec();
        assert_eq!(merged.global(), b.global().or(a.global()));
        for st in Standard::ALL {
            assert_eq!(merged.standard(st), b.standard(st).or(a.standard(st)));
        }
        for d in Id::all() {
            assert_eq!(merged.departure(d), b.departure(d).or(a.departure(d)));
        }
    }
    // About 3 in 8 pairs are in order and not pinned.
    assert!(tried >= CASES / 4 / 4, "only {tried} pairs tried");
}

/// Review finding 3: the setting is the same whatever order the sources
/// come in, a run-time layer included (refused after the command line,
/// dropped by it when given before), and applying a source again
/// replaces its layer.
#[test]
fn the_order_of_the_sources_does_not_matter() {
    let sources = [
        Source::Builtin,
        Source::File,
        Source::OldFlags,
        Source::CommandLine,
        Source::Runtime,
    ];
    let mut g = Gen::new(6);
    for _ in 0..CASES / 4 {
        let mut layers: Vec<(Source, Spec)> = Vec::new();
        for &s in &sources {
            if g.chance(2) {
                layers.push((s, g.spec()));
            }
        }
        let mut order = layers.clone();
        for i in (1..order.len()).rev() {
            order.swap(i, g.below(i + 1));
        }
        let mut sorted = Setting::new();
        let mut shuffled = Setting::new();
        for (s, spec) in &layers {
            let _ = sorted.apply(*s, spec);
        }
        for (s, spec) in &order {
            let _ = shuffled.apply(*s, spec);
        }
        assert_eq!(sorted, shuffled, "{layers:?}");
        // A source applied again replaces what it gave.
        if let Some(&(s, _)) = layers.iter().find(|(s, _)| *s != Source::Runtime) {
            let again = g.spec();
            let mut twice = sorted;
            twice.apply(s, &g.spec()).unwrap();
            twice.apply(s, &again).unwrap();
            let mut once = sorted;
            once.apply(s, &again).unwrap();
            assert_eq!(twice, once);
        }
    }
}

/// No string makes the parser panic, and what it takes prints back to
/// itself. Strings of the spec's own alphabet (names, `=`, `,`, spaces)
/// and of arbitrary characters, from the seeded generator.
#[test]
fn the_parser_takes_any_string_without_panicking() {
    const WORDS: &[&str] = &[
        "strict",
        "anyway",
        "on",
        "off",
        "ptp",
        "aes67",
        "st2110-30",
        "aes67-2018",
        "sap",
        "ptp.serve-hold",
        "aes70.authority",
        "aes67.no-ptp",
        "=",
        "==",
        ",",
        ",,",
        " ",
        ".",
        "-",
        "x",
        "",
    ];
    let mut g = Gen::new(7);
    let mut taken = 0;
    for case in 0..CASES * 5 {
        let mut text = String::new();
        let n = g.below(9);
        for _ in 0..n {
            if case % 2 == 0 {
                text.push_str(WORDS[g.below(WORDS.len())]);
            } else {
                let c = char::from_u32((g.next() % 0x11_0000) as u32).unwrap_or('\u{fffd}');
                text.push(if g.chance(3) {
                    c
                } else {
                    b"ab=,. -"[g.below(7)] as char
                });
            }
        }
        if let Ok(spec) = Spec::parse(&text) {
            taken += 1;
            let printed = spec.to_string();
            assert_eq!(
                Spec::parse(&printed).ok(),
                Some(spec),
                "{text:?} -> {printed:?}"
            );
        }
    }
    assert!(taken > 0, "no string parsed");
}

#[test]
fn parse_then_print_round_trips() {
    let mut g = Gen::new(5);
    for _ in 0..CASES {
        let spec = g.spec();
        let text = spec.to_string();
        let back = Spec::parse(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(back, spec, "{text}");
        assert_eq!(back.to_string(), text);
        // Overrides alone round-trip too.
        let mut over = spec;
        over.set_global(None);
        let text = over.to_string();
        assert_eq!(Spec::parse_overrides(&text).unwrap(), over, "{text}");
    }
}

#[test]
fn a_misspelt_name_is_refused_with_a_near_one() {
    let mut g = Gen::new(6);
    for i in Id::all() {
        if i.departure().kind == Kind::S {
            continue;
        }
        // Drop one letter of the short name.
        let name = i.name();
        let dot = name.find('.').unwrap();
        let at = dot + 1 + g.below(name.len() - dot - 1);
        let bad: String = name[..at].to_string() + &name[at + 1..];
        if anyway_conformance::Id::from_name(&bad).is_some() {
            continue;
        }
        let text = format!("strict,{bad}=on");
        let e = Spec::parse(&text).unwrap_err();
        assert_eq!(
            e.kind,
            anyway_conformance::ParseErrorKind::UnknownDeparture,
            "{text}"
        );
        assert!(e.nearest.is_some(), "{text}");
    }
    for st in Standard::ALL {
        let bad = format!("{}x", st.key());
        let text = format!("{bad}=strict");
        let e = Spec::parse_overrides(&text).unwrap_err();
        assert_eq!(e.nearest, Some(st.key()), "{bad}");
    }
}

#[test]
fn every_flag_strict_refuses_names_its_id_and_clauses() {
    for i in Id::all() {
        let d = i.departure();
        if !matches!(d.kind, Kind::O | Kind::X) {
            continue;
        }
        for p in Product::ALL {
            if !d.applies_to(p) {
                continue;
            }
            let f = DepartureSet::of(&[i]);
            // Anyway plus the flag: active.
            let r = run(&Spec::parse("anyway").unwrap(), p, f).unwrap();
            assert!(r.active().contains(i), "{i} on {p}");
            // Strict plus the flag: refused, naming the ID and every
            // clause; or, for a list the standard permits, allowed.
            let s = Setting::from_spec(Source::CommandLine, &Spec::parse("strict").unwrap());
            match resolve(&s, p, f) {
                Ok(r) => {
                    assert!(d.strict_ok, "{i} on {p} was not refused");
                    assert!(r.active().contains(i));
                }
                Err(e) => {
                    assert!(!d.strict_ok, "{i}");
                    assert!(e.ids().contains(i), "{i} on {p}");
                    let text = e.to_string();
                    assert!(text.contains(&format!("(departure {i})")), "{text}");
                    for c in d.clauses {
                        assert!(text.contains(&c.to_string()), "{text} lacks {c}");
                    }
                    assert!(text.contains(&format!("{i}=on")), "{text}");
                    // And its own advice works.
                    let allow = Spec::parse(&format!("strict,{i}=on")).unwrap();
                    let r = run(&allow, p, f).unwrap();
                    assert!(r.active().contains(i));
                }
            }
        }
    }
}

#[test]
fn operator_values_inside_both_ranges_clear_a_conflict() {
    let r = run(
        &Spec::parse("strict").unwrap(),
        Product::Stream,
        DepartureSet::EMPTY,
    )
    .unwrap();
    let mut g = Gen::new(7);
    for _ in 0..CASES / 4 {
        // Inside AES67 A.2.2 and ST 2059-2 6.5.2/6.5.3 both.
        let sync = -4 + g.below(4) as i16; // -4..=-1
        // AES67: -3 to 5 and sync to sync+5, whichever is tighter.
        let delay = (sync + g.below(6) as i16).max(-3); // max(-3, sync)..=sync+5
        let values = PtpValues::NONE
            .with(PtpParam::Domain, g.below(128) as i16)
            .with(PtpParam::LogSyncInterval, sync)
            .with(PtpParam::LogAnnounceInterval, g.below(2) as i16)
            .with(PtpParam::LogMinDelayReqInterval, delay);
        let inst = Instance {
            also: &[Standard::St2059_2],
            operator: values,
            ..Instance::new(Profile::Aes67Media)
        };
        let p = r.ptp(&inst).unwrap_or_else(|e| panic!("{values:?}: {e}"));
        assert_eq!(
            p.get(PtpParam::LogMinDelayReqInterval).unwrap().value,
            delay
        );
    }
}
