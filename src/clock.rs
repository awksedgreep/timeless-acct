//! Wall-clock times, as people write them and as the store keeps them.

use anyhow::{anyhow, bail, Result};

/// A moment, in epoch seconds, from what was typed:
///
/// - `now`
/// - a distance back from now: `-90s`, `-15m`, `-2h`, `-1d`
/// - a local time of day: `14:30`, `14:30:05`; the last one there was, so
///   `23:00` just after midnight is yesterday's
/// - a local date and time: `2026-09-29 14:30`, `2026-09-29T14:30:05`
/// - a date and time elsewhere: `2026-09-29T14:30Z`, `2026-09-29 14:30+02:00`
/// - a local date, meaning its first moment: `2026-09-29`
/// - epoch seconds: `1790000000`
pub fn parse(text: &str, now: f64) -> Result<f64> {
    let text = text.trim();
    read(text, now).map_err(|error| {
        anyhow!(
            "{text:?} is not a time: {error}. Expected now, -15m, 14:30, \
             2026-09-29 14:30, 2026-09-29T14:30Z, or epoch seconds"
        )
    })
}

/// Epoch seconds before this are not taken as epoch seconds: `1430` is a
/// time of day written without its colon, and not a moment in 1970.
const EPOCH_FROM: f64 = 1e9;

fn read(text: &str, now: f64) -> Result<f64> {
    if text.eq_ignore_ascii_case("now") {
        return Ok(now);
    }
    if let Some(back) = text.strip_prefix('-') {
        return Ok(now - parse_span(back)?);
    }
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
        let epoch: f64 = text.parse()?;
        if !epoch.is_finite() {
            bail!("out of range");
        }
        if epoch < EPOCH_FROM {
            bail!("too early to be epoch seconds; a time of day has a colon");
        }
        return Ok(epoch);
    }

    let (date, time) = match text.split_once([' ', 'T']) {
        Some((date, time)) => (Some(date), Some(time)),
        None if text.contains(':') => (None, Some(text)),
        None => (Some(text), None),
    };
    // An offset from UTC after the time: `Z`, `+02:00`, `-0500`.
    let (time, offset) = match time {
        Some(time) => {
            let (time, offset) = split_offset(time)?;
            (Some(time), offset)
        }
        None => (None, None),
    };
    if offset.is_some() && date.is_none() {
        bail!("a time with an offset needs its date");
    }

    let mut tm = local(now);
    if let Some(date) = date {
        let parts: Vec<&str> = date.split('-').collect();
        let [year, month, day] = parts[..] else {
            bail!("a date is YYYY-MM-DD");
        };
        let number = |part: &str| {
            part.parse::<i32>()
                .map_err(|_| anyhow!("a date is YYYY-MM-DD"))
        };
        let (year, month, day) = (number(year)?, number(month)?, number(day)?);
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            bail!("no such date");
        }
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
    }
    let (mut hour, mut minute, mut second) = (0, 0, 0);
    if let Some(time) = time {
        let parts: Vec<&str> = time.split(':').collect();
        let number = |part: &str| {
            part.parse::<i32>()
                .map_err(|_| anyhow!("a time is HH:MM or HH:MM:SS"))
        };
        match parts[..] {
            [h, m] => (hour, minute) = (number(h)?, number(m)?),
            [h, m, s] => (hour, minute, second) = (number(h)?, number(m)?, number(s)?),
            _ => bail!("a time is HH:MM or HH:MM:SS"),
        }
    }
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..61).contains(&second) {
        bail!("no such time of day");
    }
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_sec = second;

    let epoch = match offset {
        Some(offset) => {
            // SAFETY: timegm reads and normalizes the struct it is given.
            let utc = unsafe { libc::timegm(&mut tm) };
            if utc == -1 {
                bail!("not one this system can represent");
            }
            utc as f64 - offset
        }
        None => {
            // Let the C library work out whether daylight saving applies
            // then.
            tm.tm_isdst = -1;
            // SAFETY: mktime reads and normalizes the struct it is given.
            let epoch = unsafe { libc::mktime(&mut tm) };
            if epoch == -1 {
                bail!("not one this system can represent");
            }
            epoch as f64
        }
    };
    // A time of day alone is the last one there was.
    if date.is_none() && epoch > now {
        let mut tm = local(epoch);
        tm.tm_mday -= 1;
        tm.tm_isdst = -1;
        // SAFETY: as above.
        let yesterday = unsafe { libc::mktime(&mut tm) };
        return Ok(yesterday as f64);
    }
    Ok(epoch)
}

/// A time, and the seconds east of UTC its offset says, if it has one.
fn split_offset(time: &str) -> Result<(&str, Option<f64>)> {
    if let Some(time) = time.strip_suffix(['Z', 'z']) {
        return Ok((time, Some(0.0)));
    }
    let Some(at) = time.rfind(['+', '-']) else {
        return Ok((time, None));
    };
    let (time, offset) = time.split_at(at);
    let sign = if offset.starts_with('-') { -1.0 } else { 1.0 };
    let digits: String = offset[1..].chars().filter(|c| *c != ':').collect();
    let (hours, minutes) = match digits.len() {
        2 => (&digits[..], "0"),
        4 => (&digits[..2], &digits[2..]),
        _ => bail!("an offset is +HH:MM, +HHMM, or Z"),
    };
    let (hours, minutes): (f64, f64) = match (hours.parse(), minutes.parse()) {
        (Ok(h), Ok(m)) if h <= 14.0 && m < 60.0 => (h, m),
        _ => bail!("an offset is +HH:MM, +HHMM, or Z"),
    };
    Ok((time, Some(sign * (hours * 3600.0 + minutes * 60.0))))
}

/// A length of time: `90s`, `15m`, `2h`, `1d`, or bare seconds.
pub fn parse_span(text: &str) -> Result<f64> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().last() {
        Some((index, unit)) if unit.is_ascii_alphabetic() => (&text[..index], unit),
        _ => (text, 's'),
    };
    let number: f64 = match number.parse() {
        Ok(number) => number,
        Err(_) => bail!("{text:?} is not a length of time: expected a number and s, m, h, or d"),
    };
    let seconds = match unit {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        'd' => 86_400.0,
        _ => bail!("{text:?} is not a length of time: the unit is s, m, h, or d"),
    };
    if number < 0.0 || !number.is_finite() {
        bail!("{text:?} is not a length of time");
    }
    Ok(number * seconds)
}

fn local(epoch: f64) -> libc::tm {
    let seconds = epoch as libc::time_t;
    // SAFETY: tm is plain data that localtime_r fills in.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&seconds, &mut tm) };
    tm
}

/// `2026-09-29 14:30:05`, local time.
pub fn format(epoch: f64) -> String {
    let tm = local(epoch);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// `14:30:05`, local time: the clock part of [`format`].
pub fn time(epoch: f64) -> String {
    let tm = local(epoch);
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// `09-29 14:30`, local time: the day and the clock without seconds.
pub fn day_time(epoch: f64) -> String {
    let tm = local(epoch);
    format!(
        "{:02}-{:02} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_790_000_000.0;

    #[test]
    fn distances_back_from_now() {
        assert_eq!(parse("now", NOW).unwrap(), NOW);
        assert_eq!(parse("-90s", NOW).unwrap(), NOW - 90.0);
        assert_eq!(parse("-15m", NOW).unwrap(), NOW - 900.0);
        assert_eq!(parse("-2h", NOW).unwrap(), NOW - 7200.0);
        assert_eq!(parse("-1d", NOW).unwrap(), NOW - 86_400.0);
        assert_eq!(parse("-45", NOW).unwrap(), NOW - 45.0);
    }

    #[test]
    fn epoch_seconds_are_taken_as_they_are() {
        assert_eq!(parse("1753000000", NOW).unwrap(), 1_753_000_000.0);
    }

    #[test]
    fn a_written_time_formats_back_to_itself() {
        // Whatever the zone, writing a local time and reading it back as a
        // local time is the identity.
        for text in [
            "2026-09-29 14:30:05",
            "2026-01-15 00:00:00",
            "2026-06-30 23:59:59",
        ] {
            assert_eq!(format(parse(text, NOW).unwrap()), text);
        }
        assert_eq!(
            format(parse("2026-09-29T14:30", NOW).unwrap()),
            "2026-09-29 14:30:00"
        );
        assert_eq!(
            format(parse("2026-09-29", NOW).unwrap()),
            "2026-09-29 00:00:00"
        );
    }

    #[test]
    fn a_time_of_day_is_the_last_there_was() {
        // A minute ago: today's. A minute from now: yesterday's.
        let earlier = &format(NOW - 60.0);
        let later = &format(NOW + 60.0);
        let back = parse(&earlier[11..16], NOW).unwrap();
        assert_eq!(&format(back)[..16], &earlier[..16]);
        let back = parse(&later[11..16], NOW).unwrap();
        assert!(back < NOW && NOW - back < 86_400.0, "{}", format(back));
        assert_eq!(&format(back)[11..16], &later[11..16]);
    }

    #[test]
    fn a_time_with_an_offset_is_that_time_wherever_this_is() {
        // 2026-09-29 12:00:00 UTC.
        let noon = 1_790_683_200.0;
        assert_eq!(parse("2026-09-29T12:00Z", NOW).unwrap(), noon);
        assert_eq!(parse("2026-09-29 12:00:00z", NOW).unwrap(), noon);
        assert_eq!(parse("2026-09-29T14:00+02:00", NOW).unwrap(), noon);
        assert_eq!(parse("2026-09-29T07:00-0500", NOW).unwrap(), noon);
        assert_eq!(parse("2026-09-29T17:30+05:30", NOW).unwrap(), noon);
    }

    #[test]
    fn a_refusal_says_what_was_typed_and_what_would_do() {
        let error = parse("1430", NOW).unwrap_err().to_string();
        assert!(
            error.contains("\"1430\"") && error.contains("colon"),
            "{error}"
        );
        let error = parse("14:3x", NOW).unwrap_err().to_string();
        assert!(error.contains("HH:MM") && error.contains("-15m"), "{error}");
    }

    #[test]
    fn what_is_not_a_time_is_refused() {
        for text in [
            "",
            "yesterday",
            "-5x",
            "25:00",
            "2026-13",
            "12:00:00:00",
            "-",
        ] {
            assert!(parse(text, NOW).is_err(), "{text:?} was accepted");
        }
    }

    #[test]
    fn spans() {
        assert_eq!(parse_span("30").unwrap(), 30.0);
        assert_eq!(parse_span("1.5h").unwrap(), 5400.0);
        assert!(parse_span("h").is_err());
        assert!(parse_span("").is_err());
    }
}
