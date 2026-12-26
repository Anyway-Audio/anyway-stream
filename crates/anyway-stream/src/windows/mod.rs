// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What Windows does where other systems use their own calls (Windows
//! support is in flight: #25), one file per concern, so that the modules
//! that use them change by a line. UNTESTED ON A REAL MACHINE: built,
//! linted and unit-tested on CI's Windows runner only.

pub(crate) mod clock;
pub(crate) mod link;
pub(crate) mod machine;
pub(crate) mod mmcss;
pub(crate) mod ping;
pub(crate) mod socket;
pub(crate) mod timer;
