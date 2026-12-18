//! Proleptic Gregorian civil dates: parsing, formatting, arithmetic.
//!
//! Org timestamps carry no timezone, so this module deliberately avoids
//! chrono/jiff: everything is a calendar date plus an optional `HH:MM`
//! time, and all arithmetic is exact integer math.

/// A calendar date (`YYYY-MM-DD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    pub fn short(self) -> &'static str {
        match self {
            Weekday::Mon => "Mon",
            Weekday::Tue => "Tue",
            Weekday::Wed => "Wed",
            Weekday::Thu => "Thu",
            Weekday::Fri => "Fri",
            Weekday::Sat => "Sat",
            Weekday::Sun => "Sun",
        }
    }

    pub fn long(self) -> &'static str {
        match self {
            Weekday::Mon => "Monday",
            Weekday::Tue => "Tuesday",
            Weekday::Wed => "Wednesday",
            Weekday::Thu => "Thursday",
            Weekday::Fri => "Friday",
            Weekday::Sat => "Saturday",
            Weekday::Sun => "Sunday",
        }
    }

    pub fn from_short(s: &str) -> Option<Weekday> {
        match s {
            "Mon" => Some(Weekday::Mon),
            "Tue" => Some(Weekday::Tue),
            "Wed" => Some(Weekday::Wed),
            "Thu" => Some(Weekday::Thu),
            "Fri" => Some(Weekday::Fri),
            "Sat" => Some(Weekday::Sat),
            "Sun" => Some(Weekday::Sun),
            _ => None,
        }
    }
}

/// Short month name (`Jan`..`Dec`) for a 1-based month; empty if out of range.
pub fn month_short(m: u8) -> &'static str {
    [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .get(m.saturating_sub(1) as usize)
    .copied()
    .unwrap_or("")
}

/// Days in a month (proleptic Gregorian leap years).
pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Howard Hinnant's days_from_civil: days since 1970-01-01.
pub fn days_from_civil(y: i32, m: u8, d: u8) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let m = m as i64;
    let d = d as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Inverse of [`days_from_civil`] (Hinnant's civil_from_days).
pub fn civil_from_days(z: i64) -> Date {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as i64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = if m <= 2 { y + 1 } else { y };
    Date {
        year: year as i32,
        month: m,
        day: d,
    }
}

impl Date {
    pub fn new(year: i32, month: u8, day: u8) -> Option<Date> {
        if !(1..=12).contains(&month) {
            return None;
        }
        if day == 0 || day > days_in_month(year, month) {
            return None;
        }
        Some(Date { year, month, day })
    }

    /// Parse `YYYY-MM-DD` (also lenient about 1-digit month/day).
    pub fn parse(s: &str) -> Option<Date> {
        let mut it = s.trim().splitn(3, '-');
        let y: i32 = it.next()?.trim().parse().ok()?;
        let m: u8 = it.next()?.trim().parse().ok()?;
        let d: u8 = it.next()?.trim().parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Date::new(y, m, d)
    }

    pub fn format(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Days since 1970-01-01.
    pub fn to_days(self) -> i64 {
        days_from_civil(self.year, self.month, self.day)
    }

    pub fn from_days(days: i64) -> Date {
        civil_from_days(days)
    }

    pub fn weekday(self) -> Weekday {
        // 1970-01-01 was a Thursday.
        let w = (self.to_days() + 4).rem_euclid(7);
        match w {
            0 => Weekday::Sun,
            1 => Weekday::Mon,
            2 => Weekday::Tue,
            3 => Weekday::Wed,
            4 => Weekday::Thu,
            5 => Weekday::Fri,
            _ => Weekday::Sat,
        }
    }

    pub fn add_days(self, n: i64) -> Date {
        Date::from_days(self.to_days() + n)
    }

    /// Add months, clamping the day to the target month's length
    /// (2020-01-31 + 1m = 2020-02-29), as Org's `org-time-add` does.
    pub fn add_months(self, n: i64) -> Date {
        let total = self.year as i64 * 12 + (self.month as i64 - 1) + n;
        let year = total.div_euclid(12) as i32;
        let month = total.rem_euclid(12) as u8 + 1;
        let day = self.day.min(days_in_month(year, month));
        Date { year, month, day }
    }

    pub fn add_years(self, n: i64) -> Date {
        self.add_months(n * 12)
    }

    /// Signed difference `self - other` in days.
    pub fn diff_days(self, other: Date) -> i64 {
        self.to_days() - other.to_days()
    }
}

/// A date with an optional time of day and the current moment helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DateTime {
    pub date: Date,
    /// `HH:MM`, when present.
    pub time: Option<(u8, u8)>,
}

impl DateTime {
    pub fn new(date: Date, time: Option<(u8, u8)>) -> DateTime {
        DateTime { date, time }
    }

    pub fn format_date(self) -> String {
        self.date.format()
    }

    /// `[2026-12-15 Tue 10:09]` (inactive) or with brackets per `active`.
    pub fn format_stamp(self, active: bool) -> String {
        let wd = self.date.weekday().short();
        let (open, close) = if active { ('<', '>') } else { ('[', ']') };
        match self.time {
            Some((h, m)) => format!(
                "{}{} {} {:02}:{:02}{}",
                open,
                self.date.format(),
                wd,
                h,
                m,
                close
            ),
            None => format!("{}{} {}{}", open, self.date.format(), wd, close),
        }
    }

    /// `2026-12-15 Tue 12:38` — the ARCHIVE_TIME form (no brackets).
    pub fn format_plain(self) -> String {
        let wd = self.date.weekday().short();
        match self.time {
            Some((h, m)) => format!("{} {} {:02}:{:02}", self.date.format(), wd, h, m),
            None => format!("{} {}", self.date.format(), wd),
        }
    }
}

/// Repeat/delay interval units, as written in Org timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Unit {
    Hour,
    Day,
    Week,
    Month,
    Year,
}

impl Unit {
    pub fn letter(self) -> char {
        match self {
            Unit::Hour => 'h',
            Unit::Day => 'd',
            Unit::Week => 'w',
            Unit::Month => 'm',
            Unit::Year => 'y',
        }
    }

    pub fn from_letter(c: char) -> Option<Unit> {
        match c {
            'h' => Some(Unit::Hour),
            'd' => Some(Unit::Day),
            'w' => Some(Unit::Week),
            'm' => Some(Unit::Month),
            'y' => Some(Unit::Year),
            _ => None,
        }
    }

    /// Whole days this unit contributes per count, Emacs `org-get-wdays`
    /// factors (w = 7, m = 30.4, y = 365.25, h = 1/24), floored.
    pub fn wdays(self, value: u32) -> i64 {
        let v = value as f64;
        let days = match self {
            Unit::Hour => v / 24.0,
            Unit::Day => v,
            Unit::Week => v * 7.0,
            Unit::Month => v * 30.4,
            Unit::Year => v * 365.25,
        };
        days.floor() as i64
    }

    /// Shift a date by `n` units of this size. Hours shift the date only
    /// when they cross midnight within a time-of-day; for date-only
    /// occurrences an hour interval is sub-day and handled by callers via
    /// iteration caps (see agenda).
    pub fn shift(self, date: Date, n: i64) -> Date {
        match self {
            Unit::Hour => date, // sub-day; see agenda occurrence for hours with time
            Unit::Day => date.add_days(n),
            Unit::Week => date.add_days(n * 7),
            Unit::Month => date.add_months(n),
            Unit::Year => date.add_years(n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2026, 12, 15),
            (2000, 2, 29),
            (1900, 3, 1),
            (2100, 12, 31),
        ] {
            let date = Date::new(y, m, d).unwrap();
            assert_eq!(Date::from_days(date.to_days()), date);
        }
        assert_eq!(Date::new(1970, 1, 1).unwrap().weekday(), Weekday::Thu);
        assert_eq!(Date::new(2026, 12, 15).unwrap().weekday(), Weekday::Tue);
    }

    #[test]
    fn month_clamp_and_parse() {
        let jan31 = Date::new(2020, 1, 31).unwrap();
        assert_eq!(jan31.add_months(1), Date::new(2020, 2, 29).unwrap());
        assert_eq!(Date::parse("2026-12-15"), Date::new(2026, 12, 15));
        assert_eq!(Date::parse("2026-2-3"), Date::new(2026, 2, 3));
        assert_eq!(Date::new(2023, 2, 29), None);
        assert_eq!(Unit::Week.wdays(2), 14);
        assert_eq!(Unit::Month.wdays(1), 30);
        assert_eq!(Unit::Hour.wdays(2), 0);
    }
}
