// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The card's one attachment slot: who holds the claim on the card, as a
//! state machine the driver steps under its card lock (control.c).
//!
//! ```text
//!            claim (file open)     keep (file still open)
//!   Free ------------> Claiming ---------------------------> Attached
//!    ^                  |   |                                    |
//!    |   abandon, or    |   | file closed: keep refuses          | detach, cancel
//!    +------------------+   | (Closed), slot Free                v
//!    |                                                       Draining
//!    +------------------------- drained -------------------------+
//! ```
//!
//! An ATTACH claims the card, writes the region's header with no lock
//! held, then keeps its request. The handle it came through can be closed
//! at any point of that: before the request reaches the driver (while the
//! I/O manager locks the buffer), between the claim and the keep, or
//! after the keep (stage-3 review items N-1 and C-1). Whether the file
//! object's cleanup has run is a flag the driver keeps per file object
//! (its WDF context), set by the cleanup under the card lock; the driver
//! passes it to `claim` and `keep`, which refuse a closed file
//! (`PK_SLOT_CLOSED`). So a request is never kept on a file whose
//! cleanup has run: either the cleanup came first and the ATTACH is
//! refused, or the keep came first and the cleanup ends the attachment.
//!
//! `file` is the WDFFILEOBJECT handle the ATTACH came through, compared
//! only. The functions take no lock: the caller holds the card lock.
//! Branches only (no `match` over the state), so no jump table: the core
//! must hold no indirect jump (`check-panic-free.sh`).

/// No claim, no attachment.
pub const PK_SLOT_FREE: u32 = 0;
/// An ATTACH has claimed the card and is writing the header.
pub const PK_SLOT_CLAIMING: u32 = 1;
/// The ATTACH request is kept: the owner is attached.
pub const PK_SLOT_ATTACHED: u32 = 2;
/// The attachment ended; its request waits to be completed.
pub const PK_SLOT_DRAINING: u32 = 3;

/// Done.
pub const PK_SLOT_OK: u32 = 0;
/// Claim refused: the slot is not free.
pub const PK_SLOT_BUSY: u32 = 1;
/// Claim or keep refused: the file was closed (its cleanup has run).
pub const PK_SLOT_CLOSED: u32 = 2;
/// Keep refused: there is no claim to keep.
pub const PK_SLOT_NOT_CLAIMING: u32 = 3;

/// The slot, as `layout.h`'s `PK_SLOT`. All zero is `Free`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// One of `PK_SLOT_FREE` .. `PK_SLOT_DRAINING`.
    pub state: u32,
    /// Zero; keeps `file` at offset 8 on every target.
    pub reserved: u32,
    /// The file object of the claim or attachment; 0 when `Free` or
    /// `Draining`.
    pub file: usize,
}

impl Slot {
    /// A free slot.
    pub const fn new() -> Slot {
        Slot {
            state: PK_SLOT_FREE,
            reserved: 0,
            file: 0,
        }
    }

    fn clear(&mut self, state: u32) {
        self.state = state;
        self.reserved = 0;
        self.file = 0;
    }

    /// An ATTACH through `file` claims the card. `closed`: that file's
    /// cleanup has run. Returns `PK_SLOT_OK` (now `Claiming`),
    /// `PK_SLOT_CLOSED` or `PK_SLOT_BUSY` (claimed, attached or draining);
    /// a refusal changes nothing.
    pub fn claim(&mut self, file: usize, closed: bool) -> u32 {
        if closed {
            return PK_SLOT_CLOSED;
        }
        if self.state != PK_SLOT_FREE {
            return PK_SLOT_BUSY;
        }
        self.state = PK_SLOT_CLAIMING;
        self.file = file;
        PK_SLOT_OK
    }

    /// Whether the claim may be kept now (`closed`: the claiming file's
    /// cleanup has run), without changing anything: `PK_SLOT_OK`,
    /// `PK_SLOT_CLOSED` or `PK_SLOT_NOT_CLAIMING`.
    pub fn keep_check(&self, closed: bool) -> u32 {
        if self.state != PK_SLOT_CLAIMING {
            PK_SLOT_NOT_CLAIMING
        } else if closed {
            PK_SLOT_CLOSED
        } else {
            PK_SLOT_OK
        }
    }

    /// Keeps the claim (`Attached`) if `keep_check` allows it, and returns
    /// what `keep_check` returned. A claim whose file was closed is
    /// dropped (`Free`).
    pub fn keep(&mut self, closed: bool) -> u32 {
        let r = self.keep_check(closed);
        if r == PK_SLOT_OK {
            self.state = PK_SLOT_ATTACHED;
        } else if r == PK_SLOT_CLOSED {
            self.clear(PK_SLOT_FREE);
        }
        r
    }

    /// The ATTACH was refused after claiming (or its keep was): `Claiming`
    /// becomes `Free`; any other state is left alone.
    pub fn abandon(&mut self) {
        if self.state == PK_SLOT_CLAIMING {
            self.clear(PK_SLOT_FREE);
        }
    }

    /// Ends the attachment, if there is one and it was made through `file`
    /// (or `file` is 0: any). Returns true if it ended one (now
    /// `Draining`).
    pub fn detach(&mut self, file: usize) -> bool {
        if self.state != PK_SLOT_ATTACHED || (file != 0 && file != self.file) {
            return false;
        }
        self.clear(PK_SLOT_DRAINING);
        true
    }

    /// The kept request was cancelled and goes to be completed: `Draining`
    /// (from `Attached`, or staying so after a detach). A claim in progress
    /// is left alone (no path reaches it; the driver asserts so).
    pub fn cancelled(&mut self) {
        if self.state != PK_SLOT_CLAIMING {
            self.clear(PK_SLOT_DRAINING);
        }
    }

    /// The ended attachment's request was completed: `Draining` becomes
    /// `Free`.
    pub fn drained(&mut self) {
        if self.state == PK_SLOT_DRAINING {
            self.clear(PK_SLOT_FREE);
        }
    }
}

impl Default for Slot {
    fn default() -> Slot {
        Slot::new()
    }
}

// The C surface: each takes the slot pointer and does nothing for null.
// `closed` is a C BOOLEAN: any non-zero value is true.

/// `Slot::claim`; `PK_SLOT_BUSY` for null.
///
/// # Safety
/// `slot` is null or points to a `PK_SLOT`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_claim(slot: *mut Slot, file: usize, closed: u8) -> u32 {
    slot.as_mut()
        .map_or(PK_SLOT_BUSY, |s| s.claim(file, closed != 0))
}

/// `Slot::keep_check`; `PK_SLOT_NOT_CLAIMING` for null.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_keep_check(slot: *const Slot, closed: u8) -> u32 {
    slot.as_ref()
        .map_or(PK_SLOT_NOT_CLAIMING, |s| s.keep_check(closed != 0))
}

/// `Slot::keep`; `PK_SLOT_NOT_CLAIMING` for null.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_keep(slot: *mut Slot, closed: u8) -> u32 {
    slot.as_mut()
        .map_or(PK_SLOT_NOT_CLAIMING, |s| s.keep(closed != 0))
}

/// `Slot::abandon`.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_abandon(slot: *mut Slot) {
    if let Some(s) = slot.as_mut() {
        s.abandon();
    }
}

/// `Slot::detach`: 1 if it ended an attachment, else 0.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_detach(slot: *mut Slot, file: usize) -> u32 {
    slot.as_mut().map_or(0, |s| s.detach(file) as u32)
}

/// `Slot::cancelled`.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_cancelled(slot: *mut Slot) {
    if let Some(s) = slot.as_mut() {
        s.cancelled();
    }
}

/// `Slot::drained`.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_drained(slot: *mut Slot) {
    if let Some(s) = slot.as_mut() {
        s.drained();
    }
}
