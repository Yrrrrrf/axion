use crate::contract::LogicalType;
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Timelike};
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, sync::LazyLock};

fn without_numeric_underscores(s: &str) -> Option<Cow<'_, str>> {
    if !s.contains('_') {
        return Some(Cow::Borrowed(s));
    }
    let bytes = s.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'_'
            && (index == 0
                || index == bytes.len() - 1
                || !bytes[index - 1].is_ascii_digit()
                || !bytes[index + 1].is_ascii_digit())
        {
            return None;
        }
    }
    Some(Cow::Owned(s.replace('_', "")))
}

pub(super) fn integer_text(value: &str) -> Option<String> {
    let cleaned = without_numeric_underscores(value.trim())?;
    let (sign, rest) = if let Some(rest) = cleaned.strip_prefix('-') {
        ("-", rest)
    } else {
        ("", cleaned.strip_prefix('+').unwrap_or(&cleaned))
    };
    let rest = if let Some((whole, fraction)) = rest.split_once('.') {
        if fraction.is_empty() || !fraction.bytes().all(|b| b == b'0') {
            return None;
        }
        whole
    } else {
        rest
    };
    if rest.is_empty() || rest.len() > 4300 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = rest.trim_start_matches('0');
    Some(if digits.is_empty() {
        "0".into()
    } else {
        format!("{sign}{digits}")
    })
}

pub(super) fn float_text(value: &str) -> Option<f64> {
    without_numeric_underscores(value.trim())?.parse().ok()
}

/// Separate coefficient and exponent retain submitted decimal scale.
struct Decimal {
    negative: bool,
    coefficient: String,
    exponent: i64,
}

impl Decimal {
    fn parse(raw: &str) -> Option<Self> {
        static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^([+-]?)(?:([0-9]+)(?:\.([0-9]*))?|\.([0-9]+))(?:[eE]([+-]?[0-9]+))?$")
                .unwrap()
        });
        let digits: String = raw
            .trim()
            .chars()
            .filter(|&c| c != '_')
            .map(decimal_digit)
            .collect();
        let cap = PATTERN.captures(&digits)?;
        let whole = cap.get(2).map_or("", |m| m.as_str());
        let fract = cap.get(3).or_else(|| cap.get(4)).map_or("", |m| m.as_str());
        let parsed_exponent = cap
            .get(5)
            .map_or(Some(0_i64), |m| m.as_str().parse().ok())?;
        let exponent = parsed_exponent.checked_sub(i64::try_from(fract.len()).ok()?)?;
        if !(-1_000_000_000_000_000_000..1_000_000_000_000_000_000).contains(&exponent) {
            return None;
        }
        let raw_coefficient = format!("{whole}{fract}");
        let coefficient = raw_coefficient.trim_start_matches('0');
        Some(Self {
            negative: &cap[1] == "-",
            coefficient: if coefficient.is_empty() {
                "0".into()
            } else {
                coefficient.into()
            },
            exponent,
        })
    }

    fn format(&self) -> String {
        let sign = if self.negative { "-" } else { "" };
        let point = self.coefficient.len() as i64 + self.exponent;
        let adjusted = point - 1;
        if self.exponent > 0 || adjusted < -6 {
            let (head, rest) = self.coefficient.split_at(1);
            if rest.is_empty() {
                return format!("{sign}{head}E{adjusted:+}");
            }
            return format!("{sign}{head}.{rest}E{adjusted:+}");
        }
        if self.exponent == 0 {
            return format!("{sign}{}", self.coefficient);
        }
        if point <= 0 {
            return format!(
                "{sign}0.{}{}",
                "0".repeat((-point) as usize),
                self.coefficient
            );
        }
        let (head, fract) = self.coefficient.split_at(point as usize);
        format!("{sign}{head}.{fract}")
    }

    fn constraints_satisfied(&self, ty: &LogicalType) -> bool {
        let portable = ty
            .scale
            .is_none_or(|scale| scale >= 0 && ty.precision.is_none_or(|p| scale <= p));
        if !portable {
            return true;
        }
        let satisfies = |size: i64, exponent: i64| {
            let fraction = (-exponent).max(0);
            let digits = size.max(fraction) + exponent.max(0);
            let whole = digits - fraction;
            ty.precision.is_none_or(|p| digits <= i64::from(p))
                && ty.scale.is_none_or(|s| fraction <= i64::from(s))
                && ty
                    .precision
                    .zip(ty.scale)
                    .is_none_or(|(p, s)| whole <= i64::from(p) - i64::from(s))
        };
        let trailing = self
            .coefficient
            .bytes()
            .rev()
            .take_while(|&b| b == b'0')
            .count() as i64;
        let width = self.coefficient.len() as i64;
        satisfies(width, self.exponent)
            || if self.coefficient == "0" {
                satisfies(1, 0)
            } else {
                satisfies(width - trailing, self.exponent + trailing)
            }
    }
}

fn decimal_digit(c: char) -> char {
    // Starts of the non-ASCII decimal digit blocks.
    const ZEROES: &[u32] = &[
        0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66, 0xde6,
        0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
        0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
        0xff10, 0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0,
        0x11650, 0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x11f50, 0x16a60,
        0x16ac0, 0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0,
        0x1e950, 0x1fbf0,
    ];
    let cpoint = c as u32;
    let i = ZEROES.partition_point(|&zero| zero <= cpoint);
    if i > 0 && cpoint - ZEROES[i - 1] < 10 {
        (b'0' + (cpoint - ZEROES[i - 1]) as u8) as char
    } else {
        c
    }
}

pub(super) fn decimal(ty: &LogicalType, value: &Value) -> Option<String> {
    let decimal = match value {
        Value::String(text) => Decimal::parse(text)?,
        Value::Number(number) => {
            let raw = number.to_string();
            if super::is_integer_text(&raw) {
                Decimal::parse(&raw)?
            } else {
                // Python parses JSON floats before it applies Decimal(str(float)).
                Decimal::parse(&format!("{:?}", number.as_f64()?))?
            }
        }
        _ => return None,
    };
    decimal.constraints_satisfied(ty).then(|| decimal.format())
}

struct ParsedTime {
    hour: u32,
    minute: u32,
    second: u32,
    micros: u32,
    offset_minutes: Option<i32>,
}

impl ParsedTime {
    fn parse(text: &str) -> Option<Self> {
        static TIME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
            r"^([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:[.,]([0-9]+))?)?([zZ]|[+-][0-9]{2}:?[0-9]{2})?$"
        ).unwrap()
        });
        let caps = TIME.captures(text)?;
        let hour = caps[1].parse().ok()?;
        let minute = caps[2].parse().ok()?;
        let second = caps.get(3).map_or(Some(0), |m| m.as_str().parse().ok())?;
        let micros = caps.get(4).map_or(0, |m| {
            let bytes = m.as_str().as_bytes();
            (0..6).fold(0, |a, i| {
                a * 10 + u32::from(bytes.get(i).copied().unwrap_or(b'0') - b'0')
            })
        });
        NaiveTime::from_hms_micro_opt(hour, minute, second, micros)?;
        let offset_minutes = match caps.get(5).map(|m| m.as_str()) {
            Some("z" | "Z") => Some(0),
            Some(raw) => {
                let (head, tail) = raw.split_at(3);
                let h: i32 = head[1..].parse().ok()?;
                let m: i32 = tail.trim_start_matches(':').parse().ok()?;
                if h >= 24 || m >= 60 {
                    return None;
                }
                Some(if raw.starts_with('-') {
                    -60 * h - m
                } else {
                    60 * h + m
                })
            }
            None => None,
        };
        Some(Self {
            hour,
            minute,
            second,
            micros,
            offset_minutes,
        })
    }

    fn from_naive(time: NaiveTime, offset_minutes: Option<i32>) -> Self {
        Self {
            hour: time.hour(),
            minute: time.minute(),
            second: time.second(),
            micros: time.nanosecond() / 1000,
            offset_minutes,
        }
    }

    fn format(&self) -> String {
        let mut value = format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second);
        if self.micros != 0 {
            value.push_str(&format!(".{:06}", self.micros));
        }
        match self.offset_minutes {
            None => {}
            Some(0) => value.push('Z'),
            Some(offset) => {
                let sign = if offset < 0 { '-' } else { '+' };
                let offset = offset.unsigned_abs();
                value.push_str(&format!("{sign}{:02}:{:02}", offset / 60, offset % 60));
            }
        }
        value
    }

    fn midnight(&self) -> bool {
        self.hour == 0 && self.minute == 0 && self.second == 0 && self.micros == 0
    }
}

fn strict_date(value: &str) -> Option<NaiveDate> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, byte)| i == 4 || i == 7 || byte.is_ascii_digit())
    {
        return None;
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    (date.year() > 0).then_some(date)
}

fn split_datetime(value: &str) -> Option<(NaiveDate, ParsedTime)> {
    let (date, rest) = value.split_at_checked(10)?;
    let date = strict_date(date)?;
    let time = if rest.is_empty() {
        ParsedTime::from_naive(NaiveTime::MIN, None)
    } else {
        let first = rest.as_bytes()[0];
        if !matches!(first, b'T' | b't' | b' ' | b'_') {
            return None;
        }
        ParsedTime::parse(&rest[1..])?
    };
    Some((date, time))
}

fn numeric_datetime(seconds: f64) -> Option<(NaiveDate, ParsedTime)> {
    let seconds = if seconds.abs() > 2e10 {
        seconds / 1000.0
    } else {
        seconds
    };
    if !(-62_135_596_800.0..253_402_300_800.0).contains(&seconds) {
        return None;
    }
    let date_time = DateTime::from_timestamp_micros((seconds * 1e6).round() as i64)?.naive_utc();
    if !(1..=9999).contains(&date_time.year()) {
        return None;
    }
    Some((
        date_time.date(),
        ParsedTime::from_naive(date_time.time(), Some(0)),
    ))
}

pub(super) fn temporal(kind: &str, value: &Value) -> Option<String> {
    if kind == "time" {
        return match value {
            Value::String(text) => ParsedTime::parse(text),
            Value::Number(seconds) => {
                let seconds = seconds.as_f64()?;
                if !(0.0..86_400.0).contains(&seconds) {
                    return None;
                }
                let micros = (seconds * 1e6).round() as u64;
                NaiveTime::from_num_seconds_from_midnight_opt(
                    (micros / 1_000_000) as u32,
                    (micros % 1_000_000) as u32 * 1000,
                )
                .map(|t| ParsedTime::from_naive(t, Some(0)))
            }
            _ => None,
        }
        .map(|time| time.format());
    }
    let (date, time) = match value {
        Value::String(text) => {
            split_datetime(text).or_else(|| numeric_datetime(text.parse().ok()?))
        }
        Value::Number(number) => numeric_datetime(number.as_f64()?),
        _ => None,
    }?;
    if kind == "date" {
        time.midnight().then(|| date.format("%Y-%m-%d").to_string())
    } else {
        Some(format!("{}T{}", date.format("%Y-%m-%d"), time.format()))
    }
}

fn capture_micros(captures: &regex::Captures<'_>, index: usize, unit: i128) -> Option<i128> {
    let Some(value) = captures.get(index) else {
        return Some(0);
    };
    let raw = value.as_str();
    let (whole, fraction) = raw.split_once(['.', ',']).unwrap_or((raw, ""));
    let whole: i128 = whole.parse().ok()?;
    let unit = unit.checked_mul(1_000_000)?;
    let mut fraction_micros = 0;
    for digit in fraction.bytes().rev() {
        fraction_micros = (fraction_micros + i128::from(digit - b'0') * unit) / 10;
    }
    whole.checked_mul(unit)?.checked_add(fraction_micros)
}

fn parse_duration(text: &str) -> Option<i128> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"^([+-]?)P(?:([0-9]+(?:[.,][0-9]+)?)Y)?(?:([0-9]+(?:[.,][0-9]+)?)M)?(?:([0-9]+(?:[.,][0-9]+)?)W)?",
        r"(?:([0-9]+(?:[.,][0-9]+)?)D)?(?:T(?:([0-9]+(?:[.,][0-9]+)?)H)?(?:([0-9]+(?:[.,][0-9]+)?)M)?",
        r"(?:([0-9]+(?:[.,][0-9]+)?)S)?)?$"
    )).unwrap()
    });
    if let Some(caps) = ISO.captures(text) {
        let factors = [365 * 86400, 30 * 86400, 7 * 86400, 86400, 3600, 60, 1];
        if !(2..9).any(|i| caps.get(i).is_some()) || text.ends_with('T') {
            return None;
        }
        let mut micros = 0_i128;
        for (i, factor) in factors.into_iter().enumerate() {
            micros = micros.checked_add(capture_micros(&caps, i + 2, factor)?)?;
        }
        return Some(if &caps[1] == "-" { -micros } else { micros });
    }
    static CLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(?:([+-]?[0-9]+)\s*(?:d|day|days)\s*,?\s*)?(?:([+-]?)([0-9]+):([0-9]{2})(?::([0-9]{2}(?:[.,][0-9]+)?))?)?$"
    ).unwrap()
    });
    let caps = CLOCK.captures(text)?;
    if caps.get(1).is_none() && caps.get(3).is_none() {
        return None;
    }
    if caps.get(1).is_some() && caps.get(2).is_some_and(|m| !m.as_str().is_empty()) {
        return None;
    }
    let days = capture_micros(&caps, 1, 86400)?;
    let hours = capture_micros(&caps, 3, 3600)?;
    let mins = capture_micros(&caps, 4, 60)?;
    let seconds = capture_micros(&caps, 5, 1)?;
    if mins >= 3600 * 1_000_000 || seconds >= 60 * 1_000_000 {
        return None;
    }
    let time = hours.checked_add(mins)?.checked_add(seconds)?;
    Some(
        if caps.get(2).is_some_and(|m| m.as_str() == "-") || days < 0 {
            days.checked_sub(time)?
        } else {
            days.checked_add(time)?
        },
    )
}

pub fn duration_to_micros(value: &Value) -> Option<i128> {
    let total = match value {
        Value::String(s) => parse_duration(s)?,
        Value::Number(n) => {
            let micros = (n.as_f64()? * 1e6).round();
            if !micros.is_finite() {
                return None;
            }
            micros as i128
        }
        _ => return None,
    };
    (-86_399_999_913_600_000_000..86_400_000_000_000_000_000)
        .contains(&total)
        .then_some(total)
}

pub(super) fn duration(value: &Value) -> Option<String> {
    duration_to_micros(value).map(duration_wire_from_micros)
}

pub(crate) fn duration_wire_from_micros(total: i128) -> String {
    let abs = total.unsigned_abs();
    let whole_seconds = abs / 1_000_000;
    let micros = abs % 1_000_000;
    let (days, hours, minutes, seconds) = (
        whole_seconds / 86_400,
        whole_seconds / 3600 % 24,
        whole_seconds / 60 % 60,
        whole_seconds % 60,
    );
    let mut value = if total < 0 {
        "-P".to_string()
    } else {
        "P".to_string()
    };
    if days / 365 != 0 {
        value.push_str(&format!("{}Y", days / 365));
    }
    if days % 365 != 0 {
        value.push_str(&format!("{}D", days % 365));
    }
    if hours != 0 || minutes != 0 || seconds != 0 || micros != 0 || days == 0 {
        value.push('T');
        if hours != 0 {
            value.push_str(&format!("{hours}H"));
        }
        if minutes != 0 {
            value.push_str(&format!("{minutes}M"));
        }
        if micros != 0 {
            let suffix = format!("{micros:06}");
            value.push_str(&format!("{seconds}.{}S", suffix.trim_end_matches('0')));
        } else if seconds != 0 || hours == 0 && minutes == 0 {
            value.push_str(&format!("{seconds}S"));
        }
    }
    value
}
