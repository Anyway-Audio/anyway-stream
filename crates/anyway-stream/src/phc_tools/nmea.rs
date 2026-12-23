// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The time of day from a GNSS receiver's NMEA 0183 sentences: RMC
//! (recommended minimum data, which carries the time, a validity flag and
//! the date) and ZDA (time and date). Only what labels a second is read.
//!
//! A sentence is `$` (or `!`), a two-letter talker (`GP`, `GN`, `GL`,
//! `GA`, `BD`, ...), the three-letter type, comma-separated fields, and
//! `*` with two hexadecimal digits: the exclusive-or of every byte between
//! `$` and `*`. A sentence without that checksum is refused: a second
//! label that cannot be checked is not used.
//!
//! * RMC: `hhmmss.ss,A|V,lat,N|S,lon,E|W,speed,course,ddmmyy,...`. `A` is a
//!   valid fix, `V` a warning (no fix: the receiver's time is not
//!   traceable). The year has two digits, taken as 20yy.
//! * ZDA: `hhmmss.ss,dd,mm,yyyy,zone hours,zone minutes`. No validity flag.
//!
//! A second 60 (`235960`) is a leap second being inserted, and is kept as
//! such ([`NmeaTime::leap`]), so that the caller can tell it from the
//! next day's 00:00:00.

/// The UTC time a sentence states, to the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NmeaTime {
    /// Seconds since 1970-01-01 00:00:00 UTC, without leap seconds (as
    /// Unix time counts). A second 60 counts as the next day's first
    /// second, with [`NmeaTime::leap`] set.
    pub unix_seconds: i64,
    /// The sentence named second 60: a leap second inserted at the end of
    /// this UTC day.
    pub leap: bool,
    /// Whether the time is on a whole second (the fraction is zero). A
    /// receiver that sends more than once a second sends fractions; only a
    /// whole second labels a pulse.
    pub whole: bool,
    /// The receiver says its fix is valid (RMC `A`); `None` for a sentence
    /// with no such flag (ZDA).
    pub valid: Option<bool>,
    /// Which sentence it came from.
    pub kind: SentenceKind,
}

/// The sentences read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentenceKind {
    /// RMC.
    Rmc,
    /// ZDA.
    Zda,
}

/// Why a line gave no time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NmeaError {
    /// Not a sentence: no `$` or `!` start, or too short.
    NotASentence,
    /// No `*hh` checksum.
    NoChecksum,
    /// The checksum does not match.
    BadChecksum,
    /// A sentence of another type (GGA, GSV, ...): not an error, nothing
    /// to read.
    Other,
    /// An RMC or ZDA whose time or date fields are empty or malformed
    /// (a receiver without a fix sends empty fields).
    BadField,
}

/// The checksum of the bytes between `$` and `*`.
pub fn checksum(body: &[u8]) -> u8 {
    body.iter().fold(0, |sum, b| sum ^ b)
}

/// Reads one line (with or without its CR LF).
pub fn parse(line: &str) -> Result<NmeaTime, NmeaError> {
    let line = line.trim_end_matches(['\r', '\n']).trim_start();
    let rest = line
        .strip_prefix('$')
        .or_else(|| line.strip_prefix('!'))
        .ok_or(NmeaError::NotASentence)?;
    let (body, sum) = rest.rsplit_once('*').ok_or(NmeaError::NoChecksum)?;
    let given = u8::from_str_radix(sum.get(..2).ok_or(NmeaError::NoChecksum)?, 16)
        .map_err(|_| NmeaError::NoChecksum)?;
    if checksum(body.as_bytes()) != given {
        return Err(NmeaError::BadChecksum);
    }
    let mut fields = body.split(',');
    let address = fields.next().ok_or(NmeaError::NotASentence)?;
    if address.len() != 5 || !address.is_ascii() {
        return Err(NmeaError::NotASentence);
    }
    match &address[2..] {
        "RMC" => rmc(fields),
        "ZDA" => zda(fields),
        _ => Err(NmeaError::Other),
    }
}

fn rmc<'a>(mut f: impl Iterator<Item = &'a str>) -> Result<NmeaTime, NmeaError> {
    let time = f.next().ok_or(NmeaError::BadField)?;
    let status = f.next().ok_or(NmeaError::BadField)?;
    // Latitude, N/S, longitude, E/W, speed, course.
    let date = f.nth(6).ok_or(NmeaError::BadField)?;
    let (h, m, s, whole) = hms(time)?;
    // ASCII before slicing: six bytes may hold a longer character, and
    // a slice inside one panics.
    if date.len() != 6 || !date.is_ascii() {
        return Err(NmeaError::BadField);
    }
    let day = digits(&date[0..2])?;
    let month = digits(&date[2..4])?;
    let year = 2000 + digits(&date[4..6])?;
    let valid = match status {
        "A" => true,
        "V" => false,
        _ => return Err(NmeaError::BadField),
    };
    build(
        year,
        month,
        day,
        h,
        m,
        s,
        whole,
        Some(valid),
        SentenceKind::Rmc,
    )
}

fn zda<'a>(mut f: impl Iterator<Item = &'a str>) -> Result<NmeaTime, NmeaError> {
    let time = f.next().ok_or(NmeaError::BadField)?;
    let day = digits(f.next().ok_or(NmeaError::BadField)?)?;
    let month = digits(f.next().ok_or(NmeaError::BadField)?)?;
    let year = f.next().ok_or(NmeaError::BadField)?;
    if year.len() != 4 {
        return Err(NmeaError::BadField);
    }
    let year = digits(year)?;
    let (h, m, s, whole) = hms(time)?;
    build(year, month, day, h, m, s, whole, None, SentenceKind::Zda)
}

#[allow(clippy::too_many_arguments)]
fn build(
    year: i64,
    month: i64,
    day: i64,
    h: i64,
    m: i64,
    s: i64,
    whole: bool,
    valid: Option<bool>,
    kind: SentenceKind,
) -> Result<NmeaTime, NmeaError> {
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || h > 23
        || m > 59
        || s > 60
    {
        return Err(NmeaError::BadField);
    }
    // A leap second is only ever the last second of a UTC day.
    let leap = s == 60;
    if leap && (h != 23 || m != 59) {
        return Err(NmeaError::BadField);
    }
    let unix_seconds = days_from_civil(year, month, day) * 86_400 + h * 3600 + m * 60 + s;
    Ok(NmeaTime {
        unix_seconds,
        leap,
        whole,
        valid,
        kind,
    })
}

/// `hhmmss` with an optional fraction: (hours, minutes, seconds, whether
/// the fraction is zero).
fn hms(field: &str) -> Result<(i64, i64, i64, bool), NmeaError> {
    let (int, frac) = field.split_once('.').unwrap_or((field, ""));
    if int.len() != 6 || !int.is_ascii() {
        return Err(NmeaError::BadField);
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NmeaError::BadField);
    }
    let whole = frac.bytes().all(|b| b == b'0');
    Ok((
        digits(&int[0..2])?,
        digits(&int[2..4])?,
        digits(&int[4..6])?,
        whole,
    ))
}

fn digits(s: &str) -> Result<i64, NmeaError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NmeaError::BadField);
    }
    s.parse().map_err(|_| NmeaError::BadField)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if is_leap_year(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to the given proleptic Gregorian date (the
/// well-known civil-from-days arithmetic, eras of 400 years).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Whether the UTC second `unix_seconds` is the last second of June or
/// December (where leap seconds are scheduled first; IERS may use the
/// end of any month, so this is a hint, not a rule).
pub fn ends_june_or_december(unix_seconds: i64) -> bool {
    let next = unix_seconds + 1;
    if next.rem_euclid(86_400) != 0 {
        return false;
    }
    let (_, m, d) = civil_from_days(next.div_euclid(86_400));
    d == 1 && (m == 1 || m == 7)
}

/// Whether the UTC day that `unix_seconds` is in is 30 June or 31 December:
/// the only days a leap second is believed for, whoever says so. Every one
/// so far was on one of them.
pub fn day_may_leap(unix_seconds: i64) -> bool {
    ends_june_or_december(unix_seconds.div_euclid(86_400) * 86_400 + 86_399)
}

/// The date (year, month, day) of day `z` since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Collects bytes from a serial port or a socket into lines, dropping a
/// line longer than NMEA's 82 characters (with some room) as noise.
#[derive(Debug, Default)]
pub struct LineReader {
    line: Vec<u8>,
    overlong: bool,
}

impl LineReader {
    /// Longest line kept, bytes. NMEA 0183 allows 82; gpsd's JSON lines
    /// are longer, so a source of JSON sets its own limit.
    pub const MAX: usize = 4096;

    /// Adds bytes; calls `line` for each complete line, without its end.
    pub fn push(&mut self, bytes: &[u8], mut line: impl FnMut(&str)) {
        for &b in bytes {
            match b {
                b'\n' => {
                    if !self.overlong {
                        if let Ok(text) = std::str::from_utf8(&self.line) {
                            line(text.trim_end_matches('\r'));
                        }
                    }
                    self.line.clear();
                    self.overlong = false;
                }
                _ if self.line.len() >= Self::MAX => self.overlong = true,
                _ => self.line.push(b),
            }
        }
    }
}

/// The `leapseconds` figure of a gpsd JSON report (TPV), when there is
/// one: the receiver's count of leap seconds, which is the GPS-to-UTC
/// offset (TAI − UTC is 19 more). Read without a JSON parser: the
/// key and an integer.
pub fn gpsd_leap_seconds(json: &str) -> Option<i32> {
    let at = json.find("\"leapseconds\":")?;
    let rest = json[at + "\"leapseconds\":".len()..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sentence with its checksum computed.
    pub(crate) fn sentence(body: &str) -> String {
        format!("${body}*{:02X}", checksum(body.as_bytes()))
    }

    /// A time or date field of the right length in bytes that holds a
    /// character of more than one byte (serial noise that happens to be
    /// UTF-8, or a gpsd host's text) is a bad field, not a panic at a
    /// slice inside a character: the checksum is right, so it gets
    /// that far.
    #[test]
    fn a_multi_byte_character_in_a_time_or_date_field_is_a_bad_field() {
        for body in [
            // The time: six bytes before the point, one character short.
            "GPRMC,1\u{e9}234.00,A,4807.038,N,01131.000,E,022.4,084.4,230326,003.1,W",
            "GPRMC,\u{20ac}\u{20ac}.00,A,4807.038,N,01131.000,E,022.4,084.4,230326,003.1,W",
            // The date: six bytes.
            "GPRMC,123519.00,A,4807.038,N,01131.000,E,022.4,084.4,2\u{e9}326,003.1,W",
            "GPRMC,123519.00,A,4807.038,N,01131.000,E,022.4,084.4,230\u{e9}6,003.1,W",
            "GPZDA,1\u{e9}234.00,23,03,2026,00,00",
            "GPZDA,123519.00,\u{e9},03,2026,00,00",
            "GPZDA,123519.00,23,03,2\u{e9}6,00,00",
            // The address: five bytes.
            "G\u{e9}MC,123519.00,A,4807.038,N,01131.000,E,022.4,084.4,230326,003.1,W",
        ] {
            let got = parse(&sentence(body));
            assert!(
                matches!(got, Err(NmeaError::BadField | NmeaError::NotASentence)),
                "{body}: {got:?}"
            );
        }
        // The checksum's two digits too.
        assert!(parse("$GPRMC,1*\u{e9}").is_err());
        assert!(parse("$GPRMC,1*4\u{e9}").is_err());
    }

    #[test]
    fn rmc_with_a_fix() {
        let t = parse(&sentence(
            "GPRMC,123519.00,A,4807.038,N,01131.000,E,022.4,084.4,230326,003.1,W",
        ))
        .unwrap();
        // 2026-03-23 12:35:19 UTC.
        assert_eq!(
            t.unix_seconds,
            days_from_civil(2026, 3, 23) * 86_400 + 12 * 3600 + 35 * 60 + 19
        );
        assert_eq!(t.valid, Some(true));
        assert!(t.whole);
        assert!(!t.leap);
        assert_eq!(t.kind, SentenceKind::Rmc);
    }

    #[test]
    fn rmc_year_is_20yy() {
        let t = parse(&sentence("GNRMC,000000,A,,,,,,,201226,,,A")).unwrap();
        assert_eq!(t.unix_seconds, days_from_civil(2026, 12, 20) * 86_400);
    }

    #[test]
    fn rmc_without_a_fix_says_so() {
        let t = parse(&sentence("GPRMC,101010.00,V,,,,,,,201226,,,N")).unwrap();
        assert_eq!(t.valid, Some(false));
        // Empty time from a receiver that has never had a fix.
        assert_eq!(
            parse(&sentence("GPRMC,,V,,,,,,,,,,N")),
            Err(NmeaError::BadField)
        );
    }

    #[test]
    fn zda() {
        let t = parse(&sentence("GPZDA,235959.00,31,12,2026,00,00")).unwrap();
        assert_eq!(t.unix_seconds, days_from_civil(2027, 1, 1) * 86_400 - 1);
        assert_eq!(t.valid, None);
        assert_eq!(t.kind, SentenceKind::Zda);
    }

    #[test]
    fn a_leap_second_is_kept_apart() {
        let t = parse(&sentence("GPZDA,235960.00,30,06,2027,00,00")).unwrap();
        assert!(t.leap);
        assert_eq!(t.unix_seconds, days_from_civil(2027, 7, 1) * 86_400);
        assert!(ends_june_or_december(t.unix_seconds - 1));
        // Only at 23:59.
        assert_eq!(
            parse(&sentence("GPZDA,125960.00,30,06,2027,00,00")),
            Err(NmeaError::BadField)
        );
    }

    #[test]
    fn checksums_are_required_and_checked() {
        assert_eq!(
            parse("$GPZDA,235959.00,31,12,2026,00,00"),
            Err(NmeaError::NoChecksum)
        );
        let mut s = sentence("GPZDA,235959.00,31,12,2026,00,00");
        s.replace_range(7..8, "4"); // 235959 -> 245959 (hour 24) with the old sum
        assert_eq!(parse(&s), Err(NmeaError::BadChecksum));
        assert_eq!(parse("hello"), Err(NmeaError::NotASentence));
        assert_eq!(
            parse(&sentence("GPGGA,123519,4807.038,N")),
            Err(NmeaError::Other)
        );
    }

    #[test]
    fn fractions_and_impossible_dates() {
        let t = parse(&sentence("GPZDA,120000.50,01,01,2026,00,00")).unwrap();
        assert!(!t.whole);
        assert_eq!(
            parse(&sentence("GPZDA,120000.00,30,02,2026,00,00")),
            Err(NmeaError::BadField)
        );
        assert_eq!(
            parse(&sentence("GPZDA,240000.00,01,01,2026,00,00")),
            Err(NmeaError::BadField)
        );
    }

    #[test]
    fn calendar_round_trip() {
        for z in [-1, 0, 1, 10_957, 20_807, 2_932_896] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }

    #[test]
    fn lines_are_split_and_noise_dropped() {
        let mut r = LineReader::default();
        let mut got = Vec::new();
        r.push(b"$GPZ", |l| got.push(l.to_string()));
        r.push(b"DA\r\n\r\nxy", |l| got.push(l.to_string()));
        assert_eq!(got, ["$GPZDA", ""]);
        r.push(&vec![b'a'; LineReader::MAX + 10], |l| {
            got.push(l.to_string())
        });
        r.push(b"\nok\n", |l| got.push(l.to_string()));
        assert_eq!(got, ["$GPZDA", "", "ok"]);
    }

    #[test]
    fn gpsd_leap_seconds_are_read() {
        assert_eq!(
            gpsd_leap_seconds(r#"{"class":"TPV","mode":3,"leapseconds":18,"lat":1}"#),
            Some(18)
        );
        assert_eq!(gpsd_leap_seconds(r#"{"class":"TPV"}"#), None);
    }
}
