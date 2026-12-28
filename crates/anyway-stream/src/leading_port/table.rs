// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The table of states: what a leading port does in each of its seven states
//! about each of the 41 things that can happen. Home is the network whose
//! time is given, the other network the one it is given to.
//!
//! [`super::Lead`] finds out what happens and looks here for what follows.

use super::LeadState;

/// What can happen. The numbers are those of the design's table: `h` at home,
/// `b` heard in the other network, `c` its cable, `m` this computer and the
/// person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Event {
    /// Home's clock is locked, and the other network's time is within 1 ms.
    H1,
    /// Locked, and the other network's time is further away than that.
    H2,
    /// Not locked for less than 4 s, its leader still heard.
    H3,
    /// The leader is lost, or the clock was not locked for 4 s.
    H4,
    /// Slewing, or stepped by up to 1 ms.
    H5,
    /// Stepped by more, under the same grandmaster.
    H6,
    /// A step that the step guard holds back.
    H7,
    /// That step, accepted by a person.
    H8,
    /// Another grandmaster with the same time, within 1 ms.
    H9,
    /// Another grandmaster with another time.
    H10,
    /// The grandmaster says something else of its time than before.
    H11,
    /// This computer's own clock leads home.
    H12,
    /// Home is not recognised.
    H13,
    /// The time runs in a circle.
    H14,
    /// The time from home is spread by more than 1 ms, or 10 ms.
    H15,
    /// No clock there.
    B1,
    /// A worse clock, with its own time.
    B2,
    /// One that has not given way for 10 s.
    B3,
    /// The same grandmaster by another way.
    B4,
    /// The same grandmaster, nearer to it than this port is.
    B5,
    /// A better clock that gives time.
    B6,
    /// A better Announce, and no Syncs.
    B7,
    /// Home's grandmaster's name, with another time.
    B8,
    /// The clock this port was quiet for is gone.
    B9,
    /// This computer's other port is heard: both cables are in one network.
    B10,
    /// This port's own name, used by somebody else.
    B11,
    /// This port's own time, coming back.
    B12,
    /// A worse clock that itself passes time on.
    B13,
    /// Clocks in other PTP domains only.
    B14,
    /// The cable is out.
    C1,
    /// It is in again after a few seconds,
    C2,
    /// after a minute,
    C3,
    /// after ten.
    C4,
    /// The other network is not recognised.
    C5,
    /// The port is in another subnet now.
    C6,
    /// The computer slept.
    M1,
    /// The program starts, with a join made before.
    M2,
    /// A person ends the join.
    M3,
    /// A person says yes.
    M4,
    /// A person says "not now".
    M5,
    /// The port is on Wi-Fi now.
    M6,
}

/// What follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cell {
    /// Nothing changes: a port that gives goes on giving, with what is new.
    Stay,
    /// Cannot happen.
    Never,
    /// This state, now.
    To(LeadState),
    /// Giving, once home's lock has stood for 16 s, if it is the first
    /// (note a).
    Proven,
    /// The other network's time would jump: giving once the lock has stood for
    /// 16 s, or first a question, as the join says (note c).
    Jump,
    /// As [`Cell::Jump`], but the person has answered already.
    Accepted,
    /// Holding, and a question after a minute (h13).
    HoldAndAsk,
    /// The question itself, after a minute (h13, c5).
    AskLater,
    /// The first time a question, after that quiet (note r).
    AskOrQuiet,
    /// Quiet, if the other one is nearer: Figure 35 (note q).
    IfNearer,
    /// The question stays, with its figure as it is now, if it is about a jump
    /// that still needs a person: else compared anew, as home's clock is right
    /// again, say. Any other question stays.
    AskStill,
    /// Compared anew: the first that fits of the rows of home (notes o, u).
    Anew,
    /// A look at the network first, however short the break was (note z).
    Look,
}

use Cell::{
    Accepted, Anew, AskLater, AskOrQuiet, AskStill, HoldAndAsk, IfNearer, Jump, Look, Never,
    Proven, Stay, To,
};
use Event::*;

const O: Cell = To(LeadState::Off);
const L: Cell = To(LeadState::Looking);
const W: Cell = To(LeadState::Waiting);
const G: Cell = To(LeadState::Giving);
const H: Cell = To(LeadState::Holding);
const Q: Cell = To(LeadState::Quiet);
const A: Cell = To(LeadState::Asking);

/// A row for each event. The columns: off, looking (when the look ends),
/// waiting, giving, holding, quiet, asking.
#[rustfmt::skip]
pub(crate) const TABLE: [(Event, [Cell; 7]); 41] = [
    //     O      L           W         G         H         Q      A
    (H1,  [Stay,  Stay,       Proven,   Stay,     G,        Stay,  AskStill]),
    (H2,  [Stay,  Stay,       Jump,     H,        Jump,     Stay,  AskStill]),
    (H3,  [Stay,  Stay,       Stay,     Stay,     Stay,     Stay,  Stay]),
    (H4,  [Stay,  Stay,       Stay,     H,        Stay,     Stay,  Stay]),
    (H5,  [Stay,  Stay,       Stay,     Stay,     Stay,     Stay,  Stay]),
    (H6,  [Stay,  Stay,       Stay,     H,        Stay,     Stay,  Stay]),
    (H7,  [Stay,  Stay,       Stay,     H,        Stay,     Stay,  Stay]),
    (H8,  [Stay,  Stay,       Stay,     Never,    Accepted, Stay,  Stay]),
    (H9,  [Stay,  Stay,       Stay,     Stay,     G,        Stay,  Stay]),
    (H10, [Stay,  Stay,       Stay,     H,        Stay,     Stay,  Stay]),
    (H11, [Stay,  Stay,       Stay,     Stay,     Stay,     Stay,  Stay]),
    (H12, [Stay,  Stay,       G,        Stay,     G,        Stay,  AskStill]),
    (H13, [Stay,  Stay,       AskLater, HoldAndAsk, HoldAndAsk, Stay, Stay]),
    (H14, [Stay,  Stay,       Stay,     H,        Stay,     Stay,  Stay]),
    (H15, [Stay,  Stay,       Stay,     Stay,     Never,    Stay,  Stay]),

    (B1,  [Stay,  W,          Stay,     Stay,     Stay,     Anew,  Stay]),
    (B2,  [Stay,  W,          Stay,     Stay,     Stay,     Anew,  Stay]),
    (B3,  [Stay,  Never,      Never,    Stay,     Stay,     Never, Stay]),
    (B4,  [Stay,  Q,          Q,        IfNearer, Q,        Stay,  Q]),
    (B5,  [Stay,  Q,          Q,        Q,        Q,        Stay,  Q]),
    (B6,  [Stay,  AskOrQuiet, Q,        Q,        Q,        Stay,  Stay]),
    (B7,  [Stay,  W,          Stay,     Stay,     Stay,     Stay,  Stay]),
    (B8,  [Stay,  Q,          Q,        Q,        Q,        Stay,  Stay]),
    (B9,  [Never, Never,      Never,    Never,    Never,    Anew,  Stay]),
    (B10, [Stay,  O,          O,        O,        O,        O,     O]),
    (B11, [Stay,  A,          A,        A,        A,        A,     Stay]),
    (B12, [Stay,  Stay,       Stay,     Stay,     Stay,     Stay,  Stay]),
    (B13, [Stay,  A,          Stay,     Stay,     Stay,     Stay,  Stay]),
    (B14, [Stay,  O,          Stay,     Stay,     Stay,     Stay,  Stay]),

    (C1,  [Stay,  L,          L,        L,        L,        L,     L]),
    (C2,  [Stay,  Look,       Look,     Look,     Look,     Look,  Look]),
    (C3,  [Stay,  Look,       Look,     Look,     Look,     Look,  Look]),
    (C4,  [Stay,  Look,       Look,     Look,     Look,     Look,  Look]),
    (C5,  [Stay,  AskLater,   Never,    Never,    Never,    Never, Stay]),
    (C6,  [Stay,  O,          O,        O,        O,        O,     O]),

    (M1,  [Stay,  L,          L,        L,        L,        L,     L]),
    (M2,  [L,     Never,      Never,    Never,    Never,    Never, Never]),
    (M3,  [Stay,  O,          O,        O,        O,        O,     O]),
    (M4,  [L,     Stay,       Stay,     Accepted, Accepted, Stay,  L]),
    (M5,  [Stay,  O,          Stay,     Stay,     Stay,     Stay,  O]),
    (M6,  [Stay,  O,          O,        O,        O,        O,     O]),
];

/// What a port in `state` does about `event`.
pub(crate) fn cell(event: Event, state: LeadState) -> Cell {
    #[cfg(test)]
    if let Some((changed, at, to)) = CHANGED.get() {
        if (changed, at) == (event, state) {
            REACHED.set(true);
            return to;
        }
    }
    let (row, cells) = &TABLE[event as usize];
    debug_assert_eq!(*row, event);
    cells[state as usize]
}

#[cfg(test)]
thread_local! {
    /// One cell with something else in it, for the test of the tests.
    pub(super) static CHANGED: std::cell::Cell<Option<(Event, LeadState, Cell)>> =
        const { std::cell::Cell::new(None) };
    /// Whether that cell was looked at.
    pub(super) static REACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
