//! Timestamps in the one shape the index stores: `YYYY-MM-DDTHH:MM:SS.sssZ`
//! in UTC. Status logic and the views compare them as strings, so a provider
//! that writes another shape is converted on the way in.

/// Converts an RFC 3339 timestamp, or SQLite's `YYYY-MM-DD HH:MM:SS` (UTC),
/// into the stored shape. None when it does not parse.
pub fn iso(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() == 24 && b[10] == b'T' && b[19] == b'.' && b[23] == b'Z' {
        return Some(s.to_string());
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(r)?;
        part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse().ok())?
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b' ') || b[13] != b':' || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut rest = &s[19..];
    let mut millis = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let padded = format!("{:0<3}", &frac[..digits.min(3)]);
        millis = padded.parse::<i64>().ok()?;
        rest = &frac[digits..];
    }
    let offset_min = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let hm = rest[1..].replace(':', "");
            if hm.len() != 4 || !hm.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            sign * (hm[..2].parse::<i64>().ok()? * 60 + hm[2..].parse::<i64>().ok()?)
        }
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    Some(from_millis(secs * 1000 + millis))
}

/// Milliseconds since the Unix epoch, in the stored shape.
pub fn from_millis(ms: i64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

// Howard Hinnant's algorithms for the proleptic Gregorian calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_to_utc_milliseconds() {
        assert_eq!(iso("2026-11-30T10:00:00.123Z").unwrap(), "2026-11-30T10:00:00.123Z");
        assert_eq!(iso("2026-11-30T10:00:00Z").unwrap(), "2026-11-30T10:00:00.000Z");
        assert_eq!(iso("2026-11-30 10:00:00").unwrap(), "2026-11-30T10:00:00.000Z");
        assert_eq!(iso("2026-11-30T10:00:00.123456+01:00").unwrap(), "2026-11-30T09:00:00.123Z");
        assert_eq!(iso("2026-03-01T00:30:00-0100").unwrap(), "2026-03-01T01:30:00.000Z");
        assert_eq!(iso("2024-03-01T00:00:00.5+02:00").unwrap(), "2024-02-29T22:00:00.500Z");
        assert_eq!(iso("not a date"), None);
        assert_eq!(from_millis(1_791_539_057_787), "2026-10-09T09:44:17.787Z");
        assert_eq!(from_millis(0), "1970-01-01T00:00:00.000Z");
    }
}
