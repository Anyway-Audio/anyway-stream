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

    /// The leap file's figure at TAI second `tai` (see
    /// [`LeapTable::at_tai`]), unless it has expired by then.
    pub fn from_table_at_tai(path: &str, table: &LeapTable, tai: i64) -> Option<Self> {
        let seconds = table.at_tai(tai)?;
        (tai - i64::from(seconds) < table.expires_unix).then(|| UtcOffset {
            seconds,
            source: OffsetSource::LeapFile {
                path: path.to_string(),
                expires_unix: table.expires_unix,
            },
        })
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

/// Seconds of margin at each end of the time a leap second is armed in
/// the kernel ([`LeapTable::due`]): room for the PHC and the system clock
/// to disagree by up to this much at the start, before the first reading
/// steps the system clock to the PHC.
pub const LEAP_ARM_MARGIN_S: i64 = 10;

/// A leap second for the kernel to make at the end of the UTC day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leap {
    /// None due.
    None,
    /// Insert 23:59:60 (`STA_INS`).
    Insert,
    /// Delete 23:59:59 (`STA_DEL`).
    Delete,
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

    /// Each entry with the figure before it (its own for the first).
    fn changes(&self) -> impl Iterator<Item = (i64, i32, i32)> + '_ {
        let mut before = None;
        self.entries.iter().map(move |&(from, offset)| {
            let prev = before.replace(offset).unwrap_or(offset);
            (from, prev, offset)
        })
    }

    /// TAI − UTC at TAI second `tai` (on the Unix epoch: Unix time plus
    /// TAI − UTC), if the table reaches back that far. Unlike
    /// [`LeapTable::at`] this is one-to-one through a leap second: an
    /// inserted second (23:59:60, which Unix time shows as 23:59:59 again)
    /// already has the new figure, and a removed one never comes.
    pub fn at_tai(&self, tai: i64) -> Option<i32> {
        self.changes()
            .take_while(|&(from, prev, offset)| tai >= from + i64::from(prev.min(offset)))
            .last()
            .map(|(_, _, offset)| offset)
    }

    /// The leap second to have armed in the kernel at Unix time `unix`
    /// (`STA_INS` or `STA_DEL`, which act at the next UTC midnight): from
    /// [`LEAP_ARM_MARGIN_S`] into the last UTC day before it until
    /// [`LEAP_ARM_MARGIN_S`] after the midnight it falls at; `None` at any
    /// other time, or when the table has expired.
    ///
    /// The margins are for a `unix` read from another clock than the one
    /// the kernel keeps (the PHC's, while the system clock is still being
    /// pulled in): armed at the PHC's first seconds of the last day while
    /// the system clock is still on the day before, the kernel would make
    /// the leap a day early; disarmed at the PHC's first seconds after the
    /// leap while the system clock has not reached midnight yet, the
    /// kernel would never make it. Armed after the kernel made the leap,
    /// it does nothing: the kernel makes one leap per arming and waits for
    /// the bit to be cleared.
    pub fn due(&self, unix: i64) -> Leap {
        if unix >= self.expires_unix {
            return Leap::None;
        }
        for (from, prev, offset) in self.changes() {
            if (from - 86_400 + LEAP_ARM_MARGIN_S..from + LEAP_ARM_MARGIN_S).contains(&unix) {
                return match offset.cmp(&prev) {
                    std::cmp::Ordering::Greater => Leap::Insert,
                    std::cmp::Ordering::Less => Leap::Delete,
                    std::cmp::Ordering::Equal => Leap::None,
                };
            }
        }
        Leap::None
    }

    /// Whether Unix time `unix` is in the [`LEAP_ARM_MARGIN_S`] after
    /// the midnight a leap second fell at, where [`LeapTable::due`] still
    /// gives the leap: then a leap already armed is kept (the system
    /// clock may not have reached midnight), but none is to be armed
    /// afresh, as the kernel would make it at the next midnight, a day
    /// late.
    pub fn just_after_leap(&self, unix: i64) -> bool {
        self.changes()
            .filter(|&(_, prev, offset)| prev != offset)
            .any(|(from, _, _)| (from..from + LEAP_ARM_MARGIN_S).contains(&unix))
    }

    /// Whether TAI second `tai` is within `margin` seconds of a leap
    /// second's edge, where a reading of two clocks may straddle it.
    pub fn near_leap(&self, tai: i64, margin: i64) -> bool {
        self.changes()
            .filter(|&(_, prev, offset)| prev != offset)
            .any(|(from, prev, offset)| {
                (tai - (from + i64::from(prev.min(offset)))).abs() <= margin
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

    /// 2017-01-01 00:00:00 UTC, when TAI − UTC became 37.
    const L2017: i64 = 1_483_228_800;

    #[test]
    fn the_figure_by_tai_runs_through_the_leap_second() {
        let t = LeapTable::parse(LIST).unwrap();
        // 23:59:59 (TAI L + 35): 36.
        assert_eq!(t.at_tai(L2017 - 1 + 36), Some(36));
        // 23:59:60 (TAI L + 36), which Unix time shows as 23:59:59 again:
        // 37 already, so TAI − 37 is that repeated second.
        assert_eq!(t.at_tai(L2017 + 36), Some(37));
        assert_eq!(L2017 + 36 - 37, L2017 - 1);
        // 00:00:00 (TAI L + 37): 37.
        assert_eq!(t.at_tai(L2017 + 37), Some(37));
        // A removed second: 23:59:58 is the last of the old figure.
        let del = LeapTable {
            entries: vec![(0, 37), (1_000_000, 36)],
            expires_unix: i64::MAX,
        };
        assert_eq!(del.at_tai(1_000_000 - 2 + 37), Some(37));
        assert_eq!(del.at_tai(1_000_000 + 36), Some(36));
        assert_eq!(t.at_tai(0), None);
        // Through the table, not past its expiry.
        let o = UtcOffset::from_table_at_tai("f", &t, L2017 + 36).unwrap();
        assert_eq!((o.seconds, o.source.name().as_str()), (37, "leap-file"));
        assert_eq!(
            UtcOffset::from_table_at_tai("f", &t, t.expires_unix + 37),
            None
        );
    }

    #[test]
    fn a_leap_second_is_due_only_on_its_last_day() {
        let t = LeapTable::parse(LIST).unwrap();
        let m = LEAP_ARM_MARGIN_S;
        assert_eq!(m, 10);
        // Not in the first seconds of the last day: a system clock still
        // on the day before would make the leap a day early.
        assert_eq!(t.due(L2017 - 86_400), Leap::None);
        assert_eq!(t.due(L2017 - 86_400 + m - 1), Leap::None);
        assert_eq!(t.due(L2017 - 86_400 + m), Leap::Insert);
        assert_eq!(t.due(L2017 - 1), Leap::Insert);
        // Still in the first seconds after midnight: a system clock not
        // yet there would lose the leap.
        assert_eq!(t.due(L2017), Leap::Insert);
        assert_eq!(t.due(L2017 + m - 1), Leap::Insert);
        assert_eq!(t.due(L2017 + m), Leap::None);
        // Those seconds after midnight are known, so that nothing is
        // armed afresh in them.
        assert!(!t.just_after_leap(L2017 - 1));
        assert!(t.just_after_leap(L2017));
        assert!(t.just_after_leap(L2017 + m - 1));
        assert!(!t.just_after_leap(L2017 + m));
        // 1972-01-01, the first entry, has no figure before it: no leap.
        assert_eq!(t.due(63_072_000 - 10), Leap::None);
        let del = LeapTable {
            entries: vec![(0, 37), (1_000_000, 36)],
            expires_unix: 2_000_000,
        };
        assert_eq!(del.due(999_999), Leap::Delete);
        assert_eq!(del.due(1_000_000 - 86_400 + 9), Leap::None);
        assert_eq!(del.due(1_000_009), Leap::Delete);
        assert_eq!(del.due(1_000_010), Leap::None);
        let expired = LeapTable {
            expires_unix: 999_000,
            ..del.clone()
        };
        assert_eq!(expired.due(999_999), Leap::None);
        assert!(t.near_leap(L2017 + 36, 2));
        assert!(t.near_leap(L2017 + 38, 2));
        assert!(!t.near_leap(L2017 + 40, 2));
    }

    #[test]
    fn a_receiver_figure_under_18_is_not_taken() {
        let now = 1_800_000_000;
        assert_eq!(
            UtcOffset::choose(None, None, Some(17), None, now),
            UtcOffset::built_in()
        );
        assert_eq!(
            UtcOffset::choose(None, None, Some(0), None, now),
            UtcOffset::built_in()
        );
        let o = UtcOffset::choose(None, None, Some(18), None, now);
        assert_eq!((o.seconds, o.source), (37, OffsetSource::Receiver));
    }

    #[test]
    fn a_leap_seen_is_named() {
        let o = UtcOffset::built_in().after_leap(1);
        assert_eq!(o.seconds, 38);
        assert_eq!(o.source.name(), "leap-seen(built-in)");
        assert_eq!(o.after_leap(1).source.name(), "leap-seen(built-in)");
    }
}
