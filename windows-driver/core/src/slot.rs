// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The card's one attachment slot: who holds the claim on the card, as a
//! state machine the driver steps under its card lock (control.c).
//!
//! ```text
//!            claim                 keep (handle still open)
//!   Free ------------> Claiming ---------------------------> Attached
//!    ^                  |   |                                    |
//!    |   abandon, or    |   | the claiming handle's cleanup:     | detach, cancel
//!    +------------------+   | keep refuses (Closed), slot Free   v
//!    |                                                       Draining
//!    +------------------------- drained -------------------------+
//! ```
//!
//! An ATTACH claims the card, writes the region's header with no lock
//! held, then keeps its request. The handle it came through can be closed
//! in between (stage-3 review item N-1): its cleanup then finds no
//! attachment to end, and a keep that did not know would leave the card
//! claimed by a request nobody will cancel. So the cleanup marks the claim
//! (`file_closed`) and the keep refuses it, which frees the slot.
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
/// Keep refused: the claiming handle was closed meanwhile.
pub const PK_SLOT_CLOSED: u32 = 2;
/// Keep refused: there is no claim to keep.
pub const PK_SLOT_NOT_CLAIMING: u32 = 3;

/// The slot, as `layout.h`'s `PK_SLOT`. All zero is `Free`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// One of `PK_SLOT_FREE` .. `PK_SLOT_DRAINING`.
    pub state: u32,
    /// `Claiming` only: 1 once the claiming handle's cleanup has run.
    pub file_closed: u32,
    /// The file object of the claim or attachment; 0 when `Free` or
    /// `Draining`.
    pub file: usize,
}

impl Slot {
    /// A free slot.
    pub const fn new() -> Slot {
        Slot {
            state: PK_SLOT_FREE,
            file_closed: 0,
            file: 0,
        }
    }

    fn clear(&mut self, state: u32) {
        self.state = state;
        self.file_closed = 0;
        self.file = 0;
    }

    /// An ATTACH through `file` claims the card: `PK_SLOT_OK` (now
    /// `Claiming`) or `PK_SLOT_BUSY` (claimed, attached or draining).
    pub fn claim(&mut self, file: usize) -> u32 {
        if self.state != PK_SLOT_FREE {
            return PK_SLOT_BUSY;
        }
        self.state = PK_SLOT_CLAIMING;
        self.file_closed = 0;
        self.file = file;
        PK_SLOT_OK
    }

    /// Whether the claim may be kept now, without changing anything:
    /// `PK_SLOT_OK`, `PK_SLOT_CLOSED` or `PK_SLOT_NOT_CLAIMING`.
    pub fn keep_check(&self) -> u32 {
        if self.state != PK_SLOT_CLAIMING {
            PK_SLOT_NOT_CLAIMING
        } else if self.file_closed != 0 {
            PK_SLOT_CLOSED
        } else {
            PK_SLOT_OK
        }
    }

    /// Keeps the claim (`Attached`) if `keep_check` allows it, and returns
    /// what `keep_check` returned. A claim whose handle was closed is
    /// dropped (`Free`).
    pub fn keep(&mut self) -> u32 {
        let r = self.keep_check();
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

    /// The handle `file` was cleaned up (its last user handle closed). A
    /// claim through it is marked so that its keep refuses. Returns true if
    /// an attachment through it is to be ended (the caller detaches).
    pub fn file_closed(&mut self, file: usize) -> bool {
        if self.file != file {
            return false;
        }
        if self.state == PK_SLOT_CLAIMING {
            self.file_closed = 1;
            false
        } else {
            self.state == PK_SLOT_ATTACHED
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
    /// is left alone.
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

/// `Slot::claim`; `PK_SLOT_BUSY` for null.
///
/// # Safety
/// `slot` is null or points to a `PK_SLOT`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_claim(slot: *mut Slot, file: usize) -> u32 {
    slot.as_mut().map_or(PK_SLOT_BUSY, |s| s.claim(file))
}

/// `Slot::keep_check`; `PK_SLOT_NOT_CLAIMING` for null.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_keep_check(slot: *const Slot) -> u32 {
    slot.as_ref()
        .map_or(PK_SLOT_NOT_CLAIMING, |s| s.keep_check())
}

/// `Slot::keep`; `PK_SLOT_NOT_CLAIMING` for null.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_keep(slot: *mut Slot) -> u32 {
    slot.as_mut().map_or(PK_SLOT_NOT_CLAIMING, |s| s.keep())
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

/// `Slot::file_closed`: 1 if the caller is to end an attachment through
/// `file`, else 0.
///
/// # Safety
/// As `pk_slot_claim`.
#[no_mangle]
pub unsafe extern "C" fn pk_slot_file_closed(slot: *mut Slot, file: usize) -> u32 {
    slot.as_mut().map_or(0, |s| s.file_closed(file) as u32)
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
