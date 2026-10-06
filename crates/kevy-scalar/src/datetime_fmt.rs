//! Parsing and text rendering for the date/time variants, plus the
//! `to_char` template subset. Forms are PG's text output exactly —
//! funcgate compares these strings byte for byte against the probe
//! expectations ("1 year 2 mons", "02:00:00", trailing `.000000`
//! suppressed).

use crate::datetime::{MICROS_PER_DAY, MICROS_PER_SEC};
use crate::{Scalar, ScalarError};

/// Parse `YYYY-MM-DD[ HH:MM:SS[.ffffff]]` (a `T` separator is accepted
/// too) into epoch microseconds. `None` on anything malformed — the
/// sql face refuses by name, this module never guesses.
#[must_use]
/// # Examples
///
/// ```
/// use kevy_scalar::{parse_timestamp, render_timestamp};
/// // Microseconds since the epoch, and a round trip through the render.
/// let us = parse_timestamp("2024-02-29 12:00:00").unwrap();
/// assert_eq!(render_timestamp(us), "2024-02-29 12:00:00");
/// // Not a timestamp is None, never a guess.
/// assert_eq!(parse_timestamp("yesterday"), None);
/// ```
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = match s.split_once([' ', 'T']) {
        None => (s, None),
        Some((d, t)) => (d, Some(t)),
    };
    let days = parse_date(date)?;
    let mut us = days * MICROS_PER_DAY;
    if let Some(t) = time {
        let (hms, frac) = match t.split_once('.') {
            None => (t, 0i64),
            Some((h, f)) => {
                if f.is_empty() || f.len() > 6 || f.bytes().any(|b| !b.is_ascii_digit()) {
                    return None;
                }
                // Right-pad to microseconds: ".5" is 500000.
                let scale = 10i64.pow(6 - f.len() as u32);
                (h, f.parse::<i64>().ok()? * scale)
            }
        };
        // digits only: PG reads a signed part such as `-5:00:00` as a
        // time zone offset, which this parser does not take
        let part = |p: &str| {
            p.bytes().all(|b| b.is_ascii_digit()).then(|| p.parse::<i64>().ok()).flatten()
        };
        let mut it = hms.split(':');
        let h = part(it.next()?)?;
        let m = part(it.next()?)?;
        let sec = part(it.next().unwrap_or("0"))?;
        if it.next().is_some() || h > 23 || m > 59 || sec > 59 {
            return None;
        }
        // the last representable day ends before its midnight overflows
        us = us.checked_add((h * 3600 + m * 60 + sec) * MICROS_PER_SEC + frac)?;
    }
    Some(us)
}

/// Parse `YYYY-MM-DD` into days since the epoch.
#[must_use]
/// # Examples
///
/// ```
/// use kevy_scalar::{parse_date, render_date};
/// // DAYS since the epoch — a different unit from parse_timestamp's
/// // microseconds, which is the mistake this pair exists to prevent.
/// assert_eq!(parse_date("1970-01-01"), Some(0));
/// let d = parse_date("2024-02-29").unwrap();
/// assert_eq!(render_date(d), "2024-02-29");
/// assert_eq!(parse_date("2024-02-30"), None, "not a real day");
/// ```
pub fn parse_date(s: &str) -> Option<i64> {
    let mut it = s.trim().split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    // `from_date` refuses Feb 30 and friends, and any year whose midnight
    // an i64 epoch cannot hold
    let days = kevy_time::Civil::from_date(y, m, d)?.to_epoch() / 86_400;
    // A date whose microseconds do not fit is not representable, whatever
    // the calendar says: `parse_timestamp` and four comparison and
    // formatting sites all multiply a `Date` by MICROS_PER_DAY. Deriving
    // the bound from that multiplication beats declaring a year, and puts
    // the ceiling where PG's timestamp range puts it (about 292,277 AD).
    days.checked_mul(MICROS_PER_DAY).map(|_| days)
}

/// Parse a PG interval literal: whitespace-separated `<n> <unit>`
/// pairs (`1 year 2 months`, `-3 days`, `90 minutes`) into the
/// three-component `(months, days, micros)`.
#[must_use]
/// # Examples
///
/// ```
/// use kevy_scalar::parse_interval;
/// // (months, days, micros) kept SEPARATE, as PG keeps them: a month is
/// // not a fixed number of days and collapsing them would lie.
/// assert_eq!(parse_interval("1 month"), Some((1, 0, 0)));
/// assert_eq!(parse_interval("2 days"), Some((0, 2, 0)));
/// assert_eq!(parse_interval("not an interval"), None);
/// ```
pub fn parse_interval(s: &str) -> Option<(i64, i64, i64)> {
    let (mut months, mut days, mut micros) = (0i64, 0i64, 0i64);
    let mut it = s.split_whitespace();
    let mut any = false;
    while let Some(tok) = it.next() {
        let n: i64 = tok.parse().ok()?;
        let unit = it.next()?.trim_end_matches('s');
        // a value too large for its field is None, where PG says
        // "interval field value out of range"
        let (field, scale) = match unit {
            "year" | "yr" => (&mut months, 12),
            "month" | "mon" => (&mut months, 1),
            "week" => (&mut days, 7),
            "day" => (&mut days, 1),
            "hour" => (&mut micros, 3600 * MICROS_PER_SEC),
            "minute" | "min" => (&mut micros, 60 * MICROS_PER_SEC),
            "second" | "sec" => (&mut micros, MICROS_PER_SEC),
            _ => return None,
        };
        *field = field.checked_add(n.checked_mul(scale)?)?;
        any = true;
    }
    if any { Some((months, days, micros)) } else { None }
}

/// `YYYY-MM-DD HH:MM:SS[.ffffff]` — fraction only when non-zero.
#[must_use]
/// # Examples
///
/// ```
/// use kevy_scalar::render_timestamp;
/// assert_eq!(render_timestamp(0), "1970-01-01 00:00:00");
/// ```
pub fn render_timestamp(us: i64) -> String {
    let secs = us.div_euclid(MICROS_PER_SEC);
    let frac = us.rem_euclid(MICROS_PER_SEC);
    let c = kevy_time::Civil::from_epoch(secs);
    let mut out = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        c.year(),
        c.month(),
        c.day(),
        c.hour(),
        c.minute(),
        c.second()
    );
    if frac != 0 {
        out.push_str(format!(".{frac:06}").trim_end_matches('0'));
    }
    out
}

/// `YYYY-MM-DD`.
#[must_use]
/// # Examples
///
/// ```
/// use kevy_scalar::render_date;
/// assert_eq!(render_date(0), "1970-01-01");
/// ```
pub fn render_date(days: i64) -> String {
    let c = kevy_time::Civil::from_epoch(days * 86_400);
    format!("{:04}-{:02}-{:02}", c.year(), c.month(), c.day())
}

/// PG's interval output: `N year(s) N mon(s) N day(s) HH:MM:SS`, each
/// piece only when non-zero, `00:00:00` alone when everything is. The
/// components render independently — `1 day -12:00:00` stays exactly
/// that (probe 10).
#[must_use]
/// # Examples
///
/// ```
/// use kevy_scalar::{parse_interval, render_interval};
/// let (m, d, us) = parse_interval("1 month 2 days").unwrap();
/// assert_eq!(render_interval(m, d, us), "1 mon 2 days");
/// ```
pub fn render_interval(months: i64, days: i64, micros: i64) -> String {
    let mut parts: Vec<String> = Vec::new();
    let (y, mon) = (months / 12, months % 12);
    let rem = micros;
    if y != 0 {
        parts.push(format!("{y} year{}", if y.abs() == 1 { "" } else { "s" }));
    }
    if mon != 0 {
        parts.push(format!("{mon} mon{}", if mon.abs() == 1 { "" } else { "s" }));
    }
    if days != 0 {
        parts.push(format!("{days} day{}", if days.abs() == 1 { "" } else { "s" }));
    }
    if rem != 0 || parts.is_empty() {
        let neg = rem < 0;
        let r = rem.abs();
        let (h, m) = (r / (3600 * MICROS_PER_SEC), r / (60 * MICROS_PER_SEC) % 60);
        let s = r / MICROS_PER_SEC % 60;
        let frac = r % MICROS_PER_SEC;
        let mut t = format!("{}{h:02}:{m:02}:{s:02}", if neg { "-" } else { "" });
        if frac != 0 {
            t.push_str(format!(".{frac:06}").trim_end_matches('0'));
        }
        parts.push(t);
    }
    parts.join(" ")
}

/// The `to_char(timestamp, template)` subset the corpus exercises:
/// `YYYY MM DD HH24 MI SS` plus literal separators. Any other pattern
/// letter is refused by name — a silently wrong render is worse than
/// a named gap.
pub(crate) fn to_char(args: &[Scalar]) -> Result<Scalar, ScalarError> {
    const FUNC: &str = "to_char";
    let (us, tpl) = match args {
        [Scalar::Null, _] | [_, Scalar::Null] => return Ok(Scalar::Null),
        [Scalar::Timestamp(us), Scalar::Text(t)] => (*us, t.as_str()),
        [Scalar::Date(d), Scalar::Text(t)] => (d * MICROS_PER_DAY, t.as_str()),
        [_, _] => return Err(ScalarError::Type { func: FUNC, arg: 0 }),
        _ => return Err(ScalarError::Arity { func: FUNC, got: args.len() }),
    };
    let c = kevy_time::Civil::from_epoch(us.div_euclid(MICROS_PER_SEC));
    let frac = us.rem_euclid(MICROS_PER_SEC);
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while !rest.is_empty() {
        let (token, len) = match to_char_token(rest, &c, frac) {
            Some(hit) => hit,
            None => {
                let ch = rest.chars().next().expect("non-empty rest");
                if ch.is_ascii_alphanumeric() {
                    // An unrecognized pattern letter — refuse, never guess.
                    return Err(ScalarError::Domain {
                        func: FUNC,
                        what: "unsupported to_char template pattern",
                    });
                }
                (ch.to_string(), ch.len_utf8())
            }
        };
        out.push_str(&token);
        rest = &rest[len..];
    }
    Ok(Scalar::Text(out))
}

/// English month names, PG's spellings (`Month` pads to 9, `Mon` is 3).
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// One `to_char` template token at the head of `rest` — longest pattern
/// first (`Month` before `Mon`, `HH24`/`HH12` before `MI`/`MM`). PG's
/// `AM`/`PM` both render the ACTUAL meridiem; the template letter only
/// picks the style.
fn to_char_token(rest: &str, c: &kevy_time::Civil, frac: i64) -> Option<(String, usize)> {
    let month = MONTHS[c.month() as usize - 1];
    let hit = if rest.starts_with("YYYY") {
        (format!("{:04}", c.year()), 4)
    } else if rest.starts_with("HH24") {
        (format!("{:02}", c.hour()), 4)
    } else if rest.starts_with("HH12") {
        let h12 = match c.hour() % 12 {
            0 => 12,
            h => h,
        };
        (format!("{h12:02}"), 4)
    } else if rest.starts_with("Month") {
        (format!("{month:<9}"), 5)
    } else if rest.starts_with("Mon") {
        (month[..3].to_string(), 3)
    } else if rest.starts_with("MM") {
        (format!("{:02}", c.month()), 2)
    } else if rest.starts_with("DD") {
        (format!("{:02}", c.day()), 2)
    } else if rest.starts_with("MI") {
        (format!("{:02}", c.minute()), 2)
    } else if rest.starts_with("MS") {
        (format!("{:03}", frac / 1_000), 2)
    } else if rest.starts_with("SS") {
        (format!("{:02}", c.second()), 2)
    } else if rest.starts_with("US") {
        (format!("{frac:06}"), 2)
    } else if rest.starts_with("YY") {
        (format!("{:02}", c.year().rem_euclid(100)), 2)
    } else if rest.starts_with("AM") || rest.starts_with("PM") {
        (if c.hour() < 12 { "AM" } else { "PM" }.to_string(), 2)
    } else {
        return None;
    };
    Some(hit)
}

/// MySQL's `date_format(ts, '%…')` template subset (probe 62: the
/// WordPress/Laravel display triplet). Unknown `%` letters refuse.
pub(crate) fn date_format(args: &[Scalar]) -> Result<Scalar, ScalarError> {
    const FUNC: &str = "date_format";
    let (us, tpl) = match args {
        [Scalar::Null, _] | [_, Scalar::Null] => return Ok(Scalar::Null),
        [Scalar::Timestamp(us), Scalar::Text(t)] => (*us, t.as_str()),
        [Scalar::Date(d), Scalar::Text(t)] => (d * MICROS_PER_DAY, t.as_str()),
        [_, _] => return Err(ScalarError::Type { func: FUNC, arg: 0 }),
        _ => return Err(ScalarError::Arity { func: FUNC, got: args.len() }),
    };
    let c = kevy_time::Civil::from_epoch(us.div_euclid(MICROS_PER_SEC));
    let frac = us.rem_euclid(MICROS_PER_SEC);
    let month = MONTHS[c.month() as usize - 1];
    let mut out = String::with_capacity(tpl.len());
    let mut it = tpl.chars();
    while let Some(ch) = it.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match it.next() {
            Some('Y') => out.push_str(&format!("{:04}", c.year())),
            Some('m') => out.push_str(&format!("{:02}", c.month())),
            Some('d') => out.push_str(&format!("{:02}", c.day())),
            Some('H') => out.push_str(&format!("{:02}", c.hour())),
            Some('i') => out.push_str(&format!("{:02}", c.minute())),
            Some('s') => out.push_str(&format!("{:02}", c.second())),
            Some('M') => out.push_str(month),
            Some('b') => out.push_str(&month[..3]),
            Some('p') => out.push_str(if c.hour() < 12 { "AM" } else { "PM" }),
            Some('f') => out.push_str(&format!("{frac:06}")),
            Some('%') => out.push('%'),
            _ => {
                return Err(ScalarError::Domain {
                    func: FUNC,
                    what: "unsupported date_format template specifier",
                });
            }
        }
    }
    Ok(Scalar::Text(out))
}

/// The last second MySQL's unix time functions take: 3001-01-18
/// 23:59:59 UTC.
const UNIX_MAX: i64 = 32_536_771_199;

/// MySQL `unix_timestamp(ts|date)` — whole seconds since the epoch, or
/// 0 outside `0..=UNIX_MAX`, as MySQL answers.
pub(crate) fn unix_timestamp(args: &[Scalar]) -> Result<Scalar, ScalarError> {
    const FUNC: &str = "unix_timestamp";
    let in_range =
        |secs: Option<i64>| Scalar::Int(secs.filter(|s| (0..=UNIX_MAX).contains(s)).unwrap_or(0));
    match args {
        [Scalar::Null] => Ok(Scalar::Null),
        [Scalar::Timestamp(us)] => Ok(in_range(Some(us.div_euclid(MICROS_PER_SEC)))),
        [Scalar::Date(d)] => Ok(in_range(d.checked_mul(86_400))),
        [_] => Err(ScalarError::Type { func: FUNC, arg: 0 }),
        _ => Err(ScalarError::Arity { func: FUNC, got: args.len() }),
    }
}

/// MySQL `from_unixtime(secs[, format])` — epoch seconds to a
/// timestamp, optionally rendered through [`date_format`]; NULL outside
/// `0..=UNIX_MAX`, as MySQL answers.
pub(crate) fn from_unixtime(args: &[Scalar]) -> Result<Scalar, ScalarError> {
    const FUNC: &str = "from_unixtime";
    match args {
        [Scalar::Null] | [Scalar::Null, _] => Ok(Scalar::Null),
        [Scalar::Int(secs)] | [Scalar::Int(secs), Scalar::Text(_)]
            if !(0..=UNIX_MAX).contains(secs) =>
        {
            Ok(Scalar::Null)
        }
        [Scalar::Int(secs)] => Ok(Scalar::Timestamp(secs * MICROS_PER_SEC)),
        [Scalar::Int(secs), tpl @ Scalar::Text(_)] => {
            date_format(&[Scalar::Timestamp(secs * MICROS_PER_SEC), tpl.clone()])
        }
        [_, ..] => Err(ScalarError::Type { func: FUNC, arg: 0 }),
        _ => Err(ScalarError::Arity { func: FUNC, got: args.len() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_needs_exactly_three_numeric_parts() {
        for bad in ["", "y-01-01", "2024", "2024-mm-01", "2024-01", "2024-01-dd", "2024-01-01-05"] {
            assert_eq!(parse_date(bad), None, "{bad:?}");
        }
        assert_eq!(parse_date(" 1970-01-02 "), Some(1));
    }
}
