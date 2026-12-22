// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The link's state in words, the same in every product.

use core::fmt;

use crate::wire::Refusal;

/// How the audio is doing, in one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Health {
    /// Nothing lost in the last ten seconds.
    Good,
    /// Packets were lost, and all of them came back in time.
    Repairing,
    /// Audio was missing in the last ten seconds.
    Dropouts,
}

impl fmt::Display for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Health::Good => "Good",
            Health::Repairing => "Repairing",
            Health::Dropouts => "Dropouts",
        })
    }
}

/// Bits a second as people read them: `2.6 Mbit/s`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate(pub u64);

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = self.0.div_ceil(100_000);
        write!(f, "{}.{} Mbit/s", tenths / 10, tenths % 10)
    }
}

/// What a link is doing, when it is not simply carrying audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Situation {
    /// Listening; nobody has called.
    Waiting,
    /// Calling; no answer yet.
    Calling,
    /// Called for a while with no answer.
    NoAnswer {
        /// The port called.
        port: u16,
    },
    /// The other end said no.
    Refused(Refusal),
    /// Up, and measuring the line before audio starts.
    Measuring,
    /// Up, and carrying what there is to carry.
    Up,
    /// Up, but this end stopped sending: the line carries too little.
    LineTooSlow {
        /// What the stream needs, in bits a second.
        needs: u64,
        /// The share of it that arrived, in percent.
        arrived: u8,
        /// Seconds until it tries again.
        again_s: u32,
    },
    /// Up, but the other end stopped sending for that reason.
    FarLineTooSlow {
        /// What its stream needs, in bits a second.
        needs: u64,
    },
    /// Up, but the other end sends nothing until its PTP gives a time.
    FarHasNoTime,
    /// Up, but nothing was heard for this many seconds.
    Silent {
        /// Seconds.
        seconds: u32,
    },
}

impl fmt::Display for Situation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Situation::Waiting => f.write_str("Waiting for the other end"),
            Situation::Calling => f.write_str("Calling"),
            Situation::NoAnswer { port } => write!(
                f,
                "No answer. Is the other end listening, is UDP {port} open there, and does it \
                 allow this address? If neither end can be reached, put both on a VPN"
            ),
            Situation::Refused(why) => write!(f, "Refused: {why}"),
            Situation::Measuring => f.write_str("Measuring the line"),
            Situation::Up => f.write_str("Up"),
            Situation::LineTooSlow {
                needs,
                arrived,
                again_s,
            } => write!(
                f,
                "Not enough bandwidth. Needs {}; {arrived} % arrived. Trying again in {again_s} s",
                Rate(*needs)
            ),
            Situation::FarLineTooSlow { needs } => write!(
                f,
                "The other end stopped sending: not enough bandwidth from there to here. Needs {}",
                Rate(*needs)
            ),
            Situation::FarHasNoTime => {
                f.write_str("The other end sends nothing until its PTP clock has a time")
            }
            Situation::Silent { seconds } => write!(f, "Nothing heard for {seconds} s"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

    #[test]
    fn the_words() {
        assert_eq!(Rate(2_624_000).to_string(), "2.7 Mbit/s");
        assert_eq!(Rate(2_600_000).to_string(), "2.6 Mbit/s");
        let slow = Situation::LineTooSlow {
            needs: 2_624_000,
            arrived: 52,
            again_s: 30,
        };
        assert_eq!(
            slow.to_string(),
            "Not enough bandwidth. Needs 2.7 Mbit/s; 52 % arrived. Trying again in 30 s"
        );
        assert!(
            Situation::NoAnswer { port: 5010 }
                .to_string()
                .ends_with("put both on a VPN")
        );
    }
}
