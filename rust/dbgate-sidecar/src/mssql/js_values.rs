//! Conversions of JS values, which are done by tedious before a value is written to a column.
//! Values are normalized JSON tokens, see `copy::json`.

use std::borrow::Cow;

use chrono::{DateTime, Datelike, Local, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone};

use crate::copy::json::{parse_iso_date, template_text, unescape};
use crate::rows::DATE_MARK;

/// JS truthiness
pub fn is_truthy(token: &[u8]) -> bool {
    !matches!(
        token,
        b"null" | b"undefined" | b"false" | b"0" | b"NaN" | b"\"\""
    )
}

pub fn is_null(token: &[u8]) -> bool {
    matches!(token, b"null" | b"undefined")
}

fn is_js_space(character: char) -> bool {
    character.is_whitespace() && character != '\u{85}' || character == '\u{feff}'
}

fn radix_digits(text: &str) -> Option<(u32, &str)> {
    let (prefix, digits) = (text.get(..2)?, text.get(2..)?);
    let radix = match prefix {
        "0x" | "0X" => 16,
        "0b" | "0B" => 2,
        "0o" | "0O" => 8,
        _ => return None,
    };
    let is_valid = !digits.is_empty() && digits.chars().all(|x| x.is_digit(radix));
    is_valid.then_some((radix, digits))
}

/// Length of the longest prefix which is a decimal number
fn decimal_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    let digits = |start: usize| {
        let rest = bytes.get(start..).unwrap_or_default();
        rest.iter().take_while(|x| x.is_ascii_digit()).count()
    };
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let integer = digits(sign);
    let mut end = sign + integer;
    let mut fraction = 0;
    if bytes.get(end) == Some(&b'.') {
        fraction = digits(end + 1);
        if integer + fraction > 0 {
            end += 1 + fraction;
        }
    }
    if integer + fraction == 0 {
        return 0;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    end
}

fn parse_decimal(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

fn infinity(text: &str) -> Option<f64> {
    let (sign, rest) = match text.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, text.strip_prefix('+').unwrap_or(text)),
    };
    rest.starts_with("Infinity").then_some(sign * f64::INFINITY)
}

/// Number(text)
fn text_to_number(text: &str) -> f64 {
    let text = text.trim_matches(is_js_space);
    if text.is_empty() {
        return 0.0;
    }
    if let Some((radix, digits)) = radix_digits(text) {
        return digits.chars().fold(0.0, |res, x| {
            res * f64::from(radix) + f64::from(x.to_digit(radix).unwrap_or(0))
        });
    }
    if matches!(text, "Infinity" | "+Infinity" | "-Infinity") {
        return infinity(text).unwrap_or(f64::NAN);
    }
    if decimal_length(text) == text.len() {
        return parse_decimal(text);
    }
    f64::NAN
}

/// Text of the token, dates are not supported.
fn to_text(token: &[u8]) -> Cow<'_, str> {
    match token[0] {
        b'"' => unescape(token),
        _ => Cow::Owned(template_text(Some(token))),
    }
}

/// Date.getTime() of a token with `DATE_MARK`
pub fn date_number(token: &[u8]) -> Option<f64> {
    let token = token.strip_prefix(&[DATE_MARK])?;
    Some(parse_iso_date(&unescape(token))? as f64)
}

/// Number(value)
pub fn to_number(token: &[u8]) -> f64 {
    match token[0] {
        b't' => 1.0,
        b'f' => 0.0,
        DATE_MARK => date_number(token).unwrap_or(f64::NAN),
        _ => text_to_number(&to_text(token)),
    }
}

/// parseFloat(value)
pub fn parse_float(token: &[u8]) -> f64 {
    // text of a date starts with a name of the day
    if token[0] == DATE_MARK {
        return f64::NAN;
    }
    let text = to_text(token);
    let text = text.trim_start_matches(is_js_space);
    if let Some(value) = infinity(text) {
        return value;
    }
    match decimal_length(text) {
        0 => f64::NAN,
        length => parse_decimal(&text[..length]),
    }
}

fn is_number(token: &[u8]) -> bool {
    matches!(token[0], b'0'..=b'9' | b'-' | b'N' | b'I')
}

/// V8 returns only the beginning of long values in error messages.
fn shorten_for_error(text: &str) -> Cow<'_, str> {
    const MAX_LENGTH: usize = 1000;
    if text.len() <= MAX_LENGTH || text.encode_utf16().count() <= MAX_LENGTH {
        return Cow::Borrowed(text);
    }
    let units: Vec<u16> = text.encode_utf16().take(MAX_LENGTH).collect();
    Cow::Owned(String::from_utf16_lossy(&units) + "…")
}

/// BigInt(value), big values are limited to the range of i128. Error is the same as in V8.
pub fn to_bigint(token: &[u8]) -> Result<i128, String> {
    let limited = |digits: &str, radix: u32| {
        digits.chars().fold(0i128, |res, x| {
            let digit = x.to_digit(radix).unwrap_or(0);
            res.saturating_mul(radix.into())
                .saturating_add(digit.into())
        })
    };
    if token[0] == DATE_MARK || is_number(token) {
        let value = to_number(token);
        if value.fract() != 0.0 || !value.is_finite() {
            return Err(format!(
                "The number {} cannot be converted to a BigInt because it is not an integer",
                String::from_utf8_lossy(token)
            ));
        }
        return Ok(value as i128);
    }
    if matches!(token, b"true" | b"false") {
        return Ok(i128::from(token == b"true"));
    }
    let original = to_text(token);
    let text = original.trim_matches(is_js_space);
    if text.is_empty() {
        return Ok(0);
    }
    if let Some((radix, digits)) = radix_digits(text) {
        return Ok(limited(digits, radix));
    }
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|x| x.is_ascii_digit()) {
        return Err(format!(
            "Cannot convert {} to a BigInt",
            shorten_for_error(&original)
        ));
    }
    let value = limited(digits, 10);
    Ok(if text.starts_with('-') { -value } else { value })
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ParsedDate {
    /// Milliseconds since 1970
    Time(i64),
    /// Without a time zone
    Local(NaiveDateTime),
}

/// Date.parse(text) of the common formats, None when it has to be done by the parent process.
pub fn parse_date(text: &str) -> Option<ParsedDate> {
    let bytes = text.as_bytes();
    let number = |start: usize, length: usize| -> Option<u32> {
        let digits = bytes.get(start..start + length)?;
        digits.iter().try_fold(0, |res, x| {
            x.is_ascii_digit().then(|| res * 10 + u32::from(x - b'0'))
        })
    };
    let has_separators = |items: &[(usize, u8)]| items.iter().all(|x| bytes.get(x.0) == Some(&x.1));
    // older years have a different meaning in some formats
    let year = number(0, 4).filter(|x| *x >= 1000)?;
    if !has_separators(&[(4, b'-'), (7, b'-')]) {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year as i32, number(5, 2)?, number(8, 2)?)?;
    if bytes.len() == 10 {
        let time = date.and_hms_opt(0, 0, 0)?.and_utc();
        return Some(ParsedDate::Time(time.timestamp_millis()));
    }
    if !matches!(bytes[10], b'T' | b' ') || !has_separators(&[(13, b':')]) {
        return None;
    }
    let mut position = 16;
    let mut seconds = 0;
    let mut milliseconds = 0;
    if bytes.get(position) == Some(&b':') {
        seconds = number(position + 1, 2)?;
        position += 3;
        if bytes.get(position) == Some(&b'.') {
            position += 1;
            let rest = &bytes[position..];
            let count = rest.iter().take_while(|x| x.is_ascii_digit()).count();
            if count == 0 {
                return None;
            }
            for index in 0..3 {
                let digit = rest[..count].get(index).map_or(0, |x| u32::from(x - b'0'));
                milliseconds = milliseconds * 10 + digit;
            }
            position += count;
        }
    }
    let time = date.and_hms_milli_opt(number(11, 2)?, number(14, 2)?, seconds, milliseconds)?;
    let utc = time.and_utc().timestamp_millis();
    match &bytes[position..] {
        b"" => Some(ParsedDate::Local(time)),
        b"Z" => Some(ParsedDate::Time(utc)),
        zone @ ([sign @ (b'+' | b'-'), _, _] | [sign @ (b'+' | b'-'), _, _, b':', _, _]) => {
            let hours = number(position + 1, 2).filter(|x| *x < 24)?;
            let minutes = match zone.len() {
                3 => 0,
                _ => number(position + 4, 2).filter(|x| *x < 60)?,
            };
            let offset = i64::from(hours * 60 + minutes) * 60_000;
            Some(ParsedDate::Time(if *sign == b'+' {
                utc - offset
            } else {
                utc + offset
            }))
        }
        _ => None,
    }
}

/// None for times skipped by daylight saving
pub fn from_local_time(time: &NaiveDateTime) -> Option<i64> {
    match Local.from_local_datetime(time) {
        LocalResult::Single(x) => Some(x.timestamp_millis()),
        // chrono doesn't return them ordered by time
        LocalResult::Ambiguous(x, y) => Some(x.min(y).timestamp_millis()),
        LocalResult::None => None,
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct LocalInfo {
    /// -Date.getTimezoneOffset()
    pub offset_minutes: i16,
    /// Date.getFullYear()
    pub year: i32,
}

impl LocalInfo {
    pub fn new(milliseconds: i64) -> LocalInfo {
        let time = DateTime::from_timestamp_millis(milliseconds).unwrap_or_default();
        let offset = Local.offset_from_utc_datetime(&time.naive_utc()).fix();
        LocalInfo {
            offset_minutes: (offset.local_minus_utc() / 60) as i16,
            year: time.with_timezone(&offset).year(),
        }
    }
}

/// Times used for finding out, whether this process has the same time zone as the JS engine
pub fn time_zone_samples() -> impl Iterator<Item = i64> {
    const DAY: i64 = 86_400_000;
    // years 1850-2060 and also 1000 and 2500
    (-43_800..32_900)
        .step_by(10)
        .chain([-354_285, 193_535])
        .map(|x| x * DAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        let number = |x: &str| to_number(x.as_bytes());
        assert_eq!(number(r#"" 0x1F ""#), 31.0);
        assert_eq!(number(r#""""#), 0.0);
        assert_eq!(number(r#"".5e1""#), 5.0);
        assert_eq!(number("true"), 1.0);
        assert_eq!(number("[7]"), 7.0);
        assert!(number(r#""1x""#).is_nan());
        assert!(number("{}").is_nan());
        assert_eq!(number(r#"D"1970-01-01T00:00:01.000Z""#), 1000.0);
        let float = |x: &str| parse_float(x.as_bytes());
        assert_eq!(float(r#"" -1.5e+x""#), -1.5);
        assert_eq!(float(r#""1.""#), 1.0);
        assert_eq!(float(r#""-Infinityx""#), f64::NEG_INFINITY);
        assert!(float(r#""x1""#).is_nan());
        assert!(float("true").is_nan());
        assert!(float(r#"D"1970-01-01T00:00:01.000Z""#).is_nan());
    }

    #[test]
    fn big_integers() {
        let bigint = |x: &str| to_bigint(x.as_bytes());
        assert_eq!(bigint(r#""-9223372036854775808""#), Ok(i64::MIN.into()));
        assert_eq!(bigint(r#""""#), Ok(0));
        assert_eq!(bigint("1e+21"), Ok(1_000_000_000_000_000_000_000));
        assert_eq!(bigint(r#""0x10""#), Ok(16));
        assert_eq!(bigint("true"), Ok(1));
        assert_eq!(
            bigint(r#""1.5""#).unwrap_err(),
            "Cannot convert 1.5 to a BigInt"
        );
        assert!(bigint("1.5").unwrap_err().ends_with("not an integer"));
    }

    #[test]
    fn dates() {
        let day = 1_704_153_600_000;
        let parse_date = |text: &str| match super::parse_date(text)? {
            ParsedDate::Time(time) => Some(time),
            ParsedDate::Local(time) => Some(-time.and_utc().timestamp_millis()),
        };
        assert_eq!(parse_date("2024-01-02"), Some(day));
        assert_eq!(parse_date("2024-01-02 00:00"), Some(-day));
        assert_eq!(parse_date("2024-01-02T01:00Z"), Some(day + 3_600_000));
        assert_eq!(
            parse_date("2024-01-02 01:00:00.1239+01:00"),
            Some(day + 123)
        );
        assert_eq!(parse_date("2024-01-02 00:00:00-00"), Some(day));
        for text in [
            "",
            "2024-02-30",
            "0099-01-01",
            "2024-01-02T24:00:00Z",
            "1.2.2024",
            "2024-01-02 03:04:05.",
            "2024-01-02 é",
        ] {
            assert_eq!(parse_date(text), None, "{text}");
        }
    }
}
