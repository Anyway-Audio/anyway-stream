// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! PTP constraints per instance and the conflicts between two strict
//! standards (design 1.6; the scorecard's conflict table, 3.3).

use anyway_conformance::ptp::{Instance, Profile, PtpParam, PtpRefusal, PtpValues};
use anyway_conformance::{DepartureSet, Product, Setting, Source, Spec, Standard, resolve};

fn resolved(text: &str) -> anyway_conformance::Resolved {
    let s = Setting::from_spec(Source::CommandLine, &Spec::parse(text).unwrap());
    resolve(&s, Product::Stream, DepartureSet::EMPTY).unwrap()
}

#[test]
fn anyway_leaves_the_products_own_values() {
    let r = resolved("anyway");
    let p = r.ptp(&Instance::new(Profile::Aes67Media)).unwrap();
    assert!(PtpParam::ALL.iter().all(|&k| p.get(k).is_none()));
}

#[test]
fn strict_aes67_gives_annex_a() {
    let r = resolved("strict");
    let p = r.ptp(&Instance::new(Profile::Aes67Media)).unwrap();
    let v = |k| p.get(k).unwrap().value;
    assert_eq!(v(PtpParam::Domain), 0);
    assert_eq!(v(PtpParam::LogAnnounceInterval), 1);
    assert_eq!(v(PtpParam::LogSyncInterval), -3);
    assert_eq!(v(PtpParam::LogMinDelayReqInterval), 0);
    assert_eq!(v(PtpParam::AnnounceReceiptTimeout), 3);
    assert_eq!(v(PtpParam::Priority1), 128);
    assert_eq!(v(PtpParam::DelayMechanism), 1);
    assert_eq!(
        p.get(PtpParam::LogAnnounceInterval).unwrap().clause.clause,
        "A.2.2"
    );
    assert!(p.operator_set().next().is_none());
}

#[test]
fn strict_st2059_2_gives_its_values() {
    let r = resolved("strict");
    let p = r.ptp(&Instance::new(Profile::St2059_2)).unwrap();
    assert_eq!(p.get(PtpParam::Domain).unwrap().value, 127);
    assert_eq!(p.get(PtpParam::LogAnnounceInterval).unwrap().value, 0);
    // The delay request default follows the sync interval (6.5.3).
    assert_eq!(p.get(PtpParam::LogMinDelayReqInterval).unwrap().value, -3);
}

#[test]
fn the_default_profiles() {
    let r = resolved("strict");
    let p = r.ptp(&Instance::new(Profile::DelayRequest)).unwrap();
    assert_eq!(p.get(PtpParam::LogSyncInterval).unwrap().value, 0);
    let p = r.ptp(&Instance::new(Profile::Peer)).unwrap();
    assert_eq!(p.get(PtpParam::DelayMechanism).unwrap().value, 2);
    assert!(p.get(PtpParam::LogMinDelayReqInterval).is_none());
}

#[test]
fn a_value_inside_the_range_is_configuration() {
    // Design 1.4: priority1 250 under strict is allowed: inside 0 to 255.
    let r = resolved("strict");
    let inst = Instance {
        operator: PtpValues::NONE.with(PtpParam::Priority1, 250),
        ..Instance::new(Profile::Aes67Media)
    };
    let p = r.ptp(&inst).unwrap();
    let pr = p.get(PtpParam::Priority1).unwrap();
    assert_eq!((pr.value, pr.operator_set), (250, true));
    assert_eq!(p.operator_set().collect::<Vec<_>>(), [PtpParam::Priority1]);
}

#[test]
fn a_value_outside_the_range_departs() {
    let r = resolved("strict");
    let inst = Instance {
        operator: PtpValues::NONE.with(PtpParam::LogAnnounceInterval, -1),
        ..Instance::new(Profile::Aes67Media)
    };
    let e = r.ptp(&inst).unwrap_err();
    assert!(matches!(
        e,
        PtpRefusal::OutOfRange {
            param: PtpParam::LogAnnounceInterval,
            ..
        }
    ));
    assert_eq!(
        e.to_string(),
        "error: logAnnounceInterval -1 is outside 0 to 4, the range of AES67-2023 A.2.2 \
         under aes67 strict"
    );
    // Delay requests: -3 to 5, and no faster than Sync, whichever is tighter.
    let inst = Instance {
        operator: PtpValues::NONE
            .with(PtpParam::LogSyncInterval, 0)
            .with(PtpParam::LogMinDelayReqInterval, -1),
        ..Instance::new(Profile::Aes67Media)
    };
    assert!(r.ptp(&inst).is_err());
    // Under anyway, no strict range applies.
    assert!(resolved("anyway").ptp(&inst).is_ok());
}

#[test]
fn aes67_and_st2059_2_on_one_instance_conflict_on_their_defaults() {
    // Scorecard 3.3, first row: domains (0 / 127), rates, announce. Their
    // ranges overlap; only the defaults differ.
    let r = resolved("strict");
    let inst = Instance {
        also: &[Standard::St2059_2],
        ..Instance::new(Profile::Aes67Media)
    };
    let e = r.ptp(&inst).unwrap_err();
    let PtpRefusal::Conflict { defaults, hard, .. } = e else {
        panic!("{e}");
    };
    assert!(hard.is_empty());
    assert!(defaults.contains(PtpParam::Domain));
    assert!(defaults.contains(PtpParam::LogAnnounceInterval));
    assert!(defaults.contains(PtpParam::LogMinDelayReqInterval));
    assert!(!defaults.contains(PtpParam::LogSyncInterval), "-3 in both");
    let text = e.to_string();
    assert!(
        text.contains(
            "logAnnounceInterval: aes67 strict (AES67-2023 A.2.2) and st2059-2 strict \
             (ST 2059-2:2021 6.5.2) have different defaults (1 and 0); both allow 0 to 1."
        ),
        "{text}"
    );
    assert!(
        text.contains("--conformance strict,st2059-2=anyway"),
        "{text}"
    );
    // Review: the common range counts logSyncInterval (-3 in force), so
    // it is -3 to 2, not the -3 to 5 of the absolute bounds.
    assert!(
        text.contains("logMinDelayReqInterval: aes67 strict")
            && text.contains("both allow -3 to 2."),
        "{text}"
    );
    assert!(!text.contains("both allow -3 to 5"), "{text}");

    // An explicit value inside both ranges clears it.
    let inst = Instance {
        also: &[Standard::St2059_2],
        operator: PtpValues::NONE
            .with(PtpParam::Domain, 0)
            .with(PtpParam::LogAnnounceInterval, 0)
            .with(PtpParam::LogMinDelayReqInterval, -3),
        ..Instance::new(Profile::Aes67Media)
    };
    let p = r.ptp(&inst).unwrap();
    assert_eq!(p.get(PtpParam::LogAnnounceInterval).unwrap().value, 0);
    // So does setting one of them to anyway.
    let r = resolved("strict,st2059-2=anyway");
    let inst = Instance {
        also: &[Standard::St2059_2],
        ..Instance::new(Profile::Aes67Media)
    };
    assert!(r.ptp(&inst).is_ok());
}

#[test]
fn a_referencing_standard_wins_for_the_rows_it_profiles() {
    // ST 2110-30 references AES67, and ST 2110-10 takes its PTP from
    // ST 2059-2: under strict st2110-30 the PTP values are ST 2059-2's.
    let r = resolved("anyway,st2110-30=strict");
    let inst = Instance {
        also: &[Standard::St2110_30],
        ..Instance::new(Profile::Aes67Media)
    };
    let p = r.ptp(&inst).unwrap();
    assert_eq!(p.get(PtpParam::Domain).unwrap().value, 127);
    assert_eq!(
        p.get(PtpParam::Domain).unwrap().clause.document,
        "ST 2059-2:2021"
    );
}

#[test]
fn a_strict_profile_replaces_the_default_profiles() {
    let r = resolved("strict");
    let inst = Instance {
        also: &[Standard::Aes67],
        ..Instance::new(Profile::DelayRequest)
    };
    let p = r.ptp(&inst).unwrap();
    assert_eq!(p.get(PtpParam::LogSyncInterval).unwrap().value, -3);
}

/// Review finding 4: a default in force is never outside its own range.
/// Under strict AES67 with logSyncInterval 1, A.2.2's default
/// logMinDelayReqInterval of 0 is below the range logSyncInterval to
/// logSyncInterval + 5, so the nearest value in range, 1, is in force.
#[test]
fn a_default_in_force_is_held_to_its_range() {
    let r = resolved("strict");
    for sync in -4..=1 {
        let inst = Instance {
            operator: PtpValues::NONE.with(PtpParam::LogSyncInterval, sync),
            ..Instance::new(Profile::Aes67Media)
        };
        let p = r.ptp(&inst).unwrap();
        for k in PtpParam::ALL {
            if let Some(f) = p.get(k) {
                assert!(
                    f.lo <= f.value && f.value <= f.hi,
                    "sync {sync}: {k:?} {f:?}"
                );
            }
        }
    }
    let inst = Instance {
        operator: PtpValues::NONE.with(PtpParam::LogSyncInterval, 1),
        ..Instance::new(Profile::Aes67Media)
    };
    let d = r
        .ptp(&inst)
        .unwrap()
        .get(PtpParam::LogMinDelayReqInterval)
        .unwrap();
    assert_eq!((d.value, d.lo, d.hi, d.operator_set), (1, 1, 5, false));
}

/// A long list of claims is taken whole (it was cut at eight), each
/// standard once.
#[test]
fn every_claim_counts() {
    let r = resolved("strict");
    let mut also = [Standard::Nmos; 12];
    also[11] = Standard::St2059_2;
    let inst = Instance {
        also: &also,
        ..Instance::new(Profile::Aes67Media)
    };
    assert!(matches!(r.ptp(&inst), Err(PtpRefusal::Conflict { .. })));
}

/// Pinned as documented: a default-profile instance also claimed against
/// ST 2059-2 runs ST 2059-2's values.
#[test]
fn a_profile_table_replaces_the_default_profiles() {
    let r = resolved("strict");
    let inst = Instance {
        also: &[Standard::St2059_2],
        ..Instance::new(Profile::Peer)
    };
    let p = r.ptp(&inst).unwrap();
    assert_eq!(p.get(PtpParam::DelayMechanism).unwrap().value, 1);
}
