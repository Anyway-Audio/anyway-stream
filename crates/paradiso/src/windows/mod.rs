// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What Windows does where other systems use their own calls (Windows
//! support is in flight: #25), one file per concern, so that the modules
//! that use them change by a line. UNTESTED ON A REAL MACHINE: built,
//! linted and unit-tested on CI's Windows runner only.

pub(crate) mod clock;
pub(crate) mod mmcss;
pub(crate) mod socket;
pub(crate) mod timer;
