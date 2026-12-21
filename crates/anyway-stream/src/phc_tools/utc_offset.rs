// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! TAI − UTC, the seconds between the PTP timescale a card's clock keeps
//! (IEEE 1588-2019 7.2.1: TAI, as PTP's epoch is) and the UTC the system
//! clock and NMEA keep, with where the figure came from, so that a status
//! can say why it believes it.
//!
//! Sources, from the most to the least direct:
//!
//! * given on the command line;
//! * a leap-second file in the IETF/NIST `leap-seconds.list` format
//!   (tzdata installs one at `/usr/share/zoneinfo/leap-seconds.list`),
//!   while it has not expired;
//! * a GNSS receiver's count through gpsd (`leapseconds`, GPS − UTC);
//! * the kernel's TAI offset (`adjtimex`'s `tai`), when something has set
//!   it (0 means unset);
//! * the figure built in here: 37 s, in force since 2017-01-01.

/// TAI − UTC in force since 2017-01-01 00:00:00 UTC (IERS Bulletin C).
pub const BUILT_IN_SECONDS: i32 = 37;
/// GPS time − UTC is TAI − UTC less this (GPS time is TAI − 19 s).
pub const GPS_TAI_SECONDS: i32 = 19;
/// The least GPS − UTC a receiver may state: 18 s since 2017-01-01. A
/// smaller figure (a receiver that has not decoded it yet may report 0) is
/// not taken.
pub const MIN_GPS_UTC_SECONDS: i32 = 18;
/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
pub const NTP_UNIX_SECONDS: i64 = 2_208_988_800;
/// Where tzdata puts the leap-second file.
pub const DEFAULT_LEAP_FILE: &str = "/usr/share/zoneinfo/leap-seconds.list";

/// Where a TAI − UTC figure came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffsetSource {
    /// Given by the person running it.
    Given,
    /// A leap-second file: its path and its expiry (Unix seconds).
    LeapFile {
        /// The file.
        path: String,
        /// When the file says it expires.
        expires_unix: i64,
    },
    /// The GNSS receiver, through gpsd.
    Receiver,
    /// The kernel's TAI offset.
    Kernel,
    /// [`BUILT_IN_SECONDS`].
    BuiltIn,
    /// The figure in use was moved by one at a leap second the NMEA
    /// sentences showed, from this source.
    LeapSeen(Box<OffsetSource>),
}

impl OffsetSource {
    /// A short name for a status line.
    pub fn name(&self) -> String {
        match self {
            OffsetSource::Given => "given".into(),
            OffsetSource::LeapFile { .. } => "leap-file".into(),
            OffsetSource::Receiver => "receiver".into(),
            OffsetSource::Kernel => "kernel".into(),
            OffsetSource::BuiltIn => "built-in".into(),
            OffsetSource::LeapSeen(from) => format!("leap-seen({})", from.name()),
        }
    }
}

/// TAI − UTC, seconds, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UtcOffset {
    /// TAI − UTC, seconds.
    pub seconds: i32,
    /// Its source.
    pub source: OffsetSource,
}

impl UtcOffset {
    /// The built-in figure.
    pub fn built_in() -> Self {
        UtcOffset {
            seconds: BUILT_IN_SECONDS,
            source: OffsetSource::BuiltIn,
        }
    }

    /// A figure given by hand.
    pub fn given(seconds: i32) -> Self {
        UtcOffset {
            seconds,
            source: OffsetSource::Given,
        }
    }

    /// The figure a leap second moves it to: `by` is +1 for an inserted
    /// second, −1 for a removed one.
    pub fn after_leap(&self, by: i32) -> Self {
        let source = match &self.source {
            OffsetSource::LeapSeen(_) => self.source.clone(),
            other => OffsetSource::LeapSeen(Box::new(other.clone())),
        };
        UtcOffset {
            seconds: self.seconds + by,
            source,
        }
    }

    /// TAI − UTC in nanoseconds.
    pub fn ns(&self) -> i64 {
        i64::from(self.seconds) * 1_000_000_000
    }

    /// Picks the most direct source there is, at Unix time `now`: a figure
    /// given, else the leap file (if it has one for `now` and has not
    /// expired), else the receiver's (gpsd's count, GPS − UTC), else the
    /// kernel's (when not 0), else the built-in one.
    pub fn choose(
        given: Option<i32>,
        leap_file: Option<(&str, &LeapTable)>,
        receiver_gps_utc: Option<i32>,
        kernel_tai: Option<i32>,
        now_unix: i64,
    ) -> Self {
        if let Some(seconds) = given {
            return UtcOffset::given(seconds);
        }
        if let Some((path, table)) = leap_file {
            if now_unix < table.expires_unix {
                if let Some(seconds) = table.at(now_unix) {
                    return UtcOffset {
                        seconds,
                        source: OffsetSource::LeapFile {
                            path: path.to_string(),
                            expires_unix: table.expires_unix,
                        },
                    };
                }
            }
        }
        if let Some(gps) = receiver_gps_utc.filter(|s| (MIN_GPS_UTC_SECONDS..100).contains(s)) {
            return UtcOffset {
                seconds: gps + GPS_TAI_SECONDS,
                source: OffsetSource::Receiver,
            };
        }
        if let Some(tai) = kernel_tai.filter(|s| (1..100).contains(s)) {
            return UtcOffset {
                seconds: tai,
                source: OffsetSource::Kernel,
            };
        }
        UtcOffset::built_in()
    }
}

/// A leap-second table: from each Unix time on, TAI − UTC, and when the
/// table expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeapTable {
    /// (from Unix seconds, TAI − UTC), in order.
    pub entries: Vec<(i64, i32)>,
    /// Unix seconds after which the table is not to be trusted.
    pub expires_unix: i64,
}

impl LeapTable {
    /// Reads the `leap-seconds.list` format: lines of `NTP-seconds
    /// TAI-UTC`, comments after `#`, and the expiry on a line `#@
    /// NTP-seconds`. `None` without entries or an expiry.
    pub fn parse(text: &str) -> Option<LeapTable> {
        let mut entries = Vec::new();
        let mut expires = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("#@") {
                expires = rest.trim().parse::<i64>().ok();
                continue;
            }
            let data = line.split('#').next().unwrap_or("");
            let mut words = data.split_whitespace();
            let (Some(at), Some(offset)) = (words.next(), words.next()) else {
                continue;
            };
            let (Ok(at), Ok(offset)) = (at.parse::<i64>(), offset.parse::<i32>()) else {
                continue;
            };
            entries.push((at - NTP_UNIX_SECONDS, offset));
        }
        entries.sort_unstable();
        if entries.is_empty() {
            return None;
        }
        Some(LeapTable {
            entries,
            expires_unix: expires? - NTP_UNIX_SECONDS,
        })
    }

    /// TAI − UTC at Unix time `unix`, if the table reaches back that far.
    pub fn at(&self, unix: i64) -> Option<i32> {
        self.entries
            .iter()
            .take_while(|(from, _)| *from <= unix)
            .last()
            .map(|(_, offset)| *offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "#\tleap-seconds.list
#@\t4023129600
#$\t3992312697
2272060800\t10\t# 1 Jan 1972
3644697600\t36\t# 1 Jul 2015
3692217600\t37\t# 1 Jan 2017
";

    #[test]
    fn the_leap_file_is_read() {
        let t = LeapTable::parse(LIST).unwrap();
        assert_eq!(t.expires_unix, 4_023_129_600 - NTP_UNIX_SECONDS);
        assert_eq!(t.at(1_483_228_800), Some(37)); // 2017-01-01
        assert_eq!(t.at(1_483_228_799), Some(36));
        assert_eq!(t.at(0), None);
        assert_eq!(LeapTable::parse("# nothing"), None);
    }

    #[test]
    fn the_most_direct_source_wins() {
        let t = LeapTable::parse(LIST).unwrap();
        let now = 1_800_000_000; // 2027-01-15, before the expiry
        assert_eq!(
            UtcOffset::choose(Some(36), Some(("f", &t)), Some(18), Some(37), now),
            UtcOffset::given(36)
        );
        let o = UtcOffset::choose(None, Some(("f", &t)), Some(18), Some(37), now);
        assert_eq!(o.seconds, 37);
        assert_eq!(o.source.name(), "leap-file");
        // An expired file is passed over.
        let o = UtcOffset::choose(None, Some(("f", &t)), Some(18), None, t.expires_unix);
        assert_eq!((o.seconds, o.source), (37, OffsetSource::Receiver));
        let o = UtcOffset::choose(None, None, None, Some(37), now);
        assert_eq!(o.source, OffsetSource::Kernel);
        // The kernel's 0 is "not set".
        assert_eq!(
            UtcOffset::choose(None, None, None, Some(0), now),
            UtcOffset::built_in()
        );
    }

    #[test]
    fn a_leap_seen_is_named() {
        let o = UtcOffset::built_in().after_leap(1);
        assert_eq!(o.seconds, 38);
        assert_eq!(o.source.name(), "leap-seen(built-in)");
        assert_eq!(o.after_leap(1).source.name(), "leap-seen(built-in)");
    }
}
