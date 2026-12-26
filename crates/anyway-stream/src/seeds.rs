// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

/// The seeds of a random test: `runs` from `first` on; or those given,
/// `ANYWAY_TEST_RUNS` from `ANYWAY_TEST_SEED` on (each night's are new ones; a
/// failure names its seed).
pub fn seeds(first: u64, runs: u64) -> std::ops::Range<u64> {
    let given = |name| Some(std::env::var(name).ok()?.parse::<u64>().expect("a number"));
    let first = given("ANYWAY_TEST_SEED").unwrap_or(first);
    first..first + given("ANYWAY_TEST_RUNS").unwrap_or(runs)
}
