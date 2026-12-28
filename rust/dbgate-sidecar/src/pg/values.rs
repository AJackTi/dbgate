//! Converts values from the PostgreSQL text format to JSON text.
//!
//! The result has to be the same as what the JS driver produces: pg-types parsers, overrides in
//! plugins/dbgate-plugin-postgres/src/backend/drivers.js and then JSON.stringify.

use base64::Engine;
use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use serde_json::{json, Map, Value};

const MAX_SAFE_INTEGER: u64 = 9007199254740991;

pub fn write_json_string(out: &mut Vec<u8>, text: &str) {
    serde_json::to_writer(out, text).expect("writing to memory");
}

pub fn write_value(out: &mut Vec<u8>, type_oid: u32, raw: &[u8]) {
    let lossy = String::from_utf8_lossy(raw);
    let text: &str = &lossy;
    match type_oid {
        16 => out.extend_from_slice(if text == "t" { b"true" } else { b"false" }),
        // smallint, int, oid - PostgreSQL output is a valid JSON number
        21 | 23 | 26 => out.extend_from_slice(raw),
        20 => write_bigint(out, text),
        700 | 701 => write_float(out, text),
        1700 => {
            out.extend_from_slice(b"{\"$decimal\":");
            write_json_string(out, text);
            out.push(b'}');
        }
        17 => {
            out.extend_from_slice(b"{\"$binary\":{\"base64\":\"");
            let encoded = base64::engine::general_purpose::STANDARD.encode(parse_bytea(text));
            out.extend_from_slice(encoded.as_bytes());
            out.extend_from_slice(b"\"}}");
        }
        114 | 3802 => write_raw_json(out, raw),
        600 => write_json(out, &parse_point(text)),
        718 => write_json(out, &parse_circle(text)),
        1186 => write_json(out, &parse_interval(text)),
        199 | 651 | 791 | 1000 | 1001 | 1005 | 1007 | 1008 | 1009 | 1014 | 1015 | 1016 | 1017
        | 1021 | 1022 | 1028 | 1040 | 1041 | 1115 | 1182 | 1183 | 1185 | 1187 | 1231 | 1270
        | 2951 | 3807 | 3907 => write_array(out, type_oid, &parse_array(text)),
        _ => write_json_string(out, text),
    }
}

fn write_json(out: &mut Vec<u8>, value: &Value) {
    serde_json::to_writer(out, value).expect("writing to memory");
}

/// Messages and JSONL files are line based. Line breaks in valid JSON are only insignificant whitespace.
fn write_raw_json(out: &mut Vec<u8>, raw: &[u8]) {
    out.extend(
        raw.iter()
            .map(|c| if matches!(c, b'\n' | b'\r') { b' ' } else { *c }),
    );
}

fn write_bigint(out: &mut Vec<u8>, text: &str) {
    match text.parse::<i64>() {
        Ok(value) if value.unsigned_abs() <= MAX_SAFE_INTEGER => {
            out.extend_from_slice(text.as_bytes())
        }
        _ => {
            out.extend_from_slice(b"{\"$bigint\":");
            write_json_string(out, text);
            out.push(b'}');
        }
    }
}

fn write_float(out: &mut Vec<u8>, text: &str) {
    match text {
        // JSON.stringify converts these to null
        "NaN" | "Infinity" | "-Infinity" => out.extend_from_slice(b"null"),
        "-0" => out.push(b'0'),
        _ => out.extend_from_slice(text.as_bytes()),
    }
}

fn float_value(text: &str) -> Value {
    match text.trim().parse::<f64>() {
        Ok(value) if value.is_finite() => js_number(value),
        _ => Value::Null,
    }
}

fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn parse_bytea(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    if let Some(hex) = bytes.strip_prefix(b"\\x") {
        let digit = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
        return hex
            .chunks(2)
            .map(|x| digit(x[0]) << 4 | digit(*x.get(1).unwrap_or(&b'0')))
            .collect();
    }
    // bytea_output = escape
    let mut res = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            res.push(bytes[i]);
            i += 1;
        } else if i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|c| (b'0'..=b'7').contains(c))
        {
            let value = bytes[i + 1..i + 4]
                .iter()
                .fold(0u32, |acc, c| acc * 8 + (c - b'0') as u32);
            res.push(value as u8);
            i += 4;
        } else {
            res.push(b'\\');
            i += 2;
        }
    }
    res
}

fn parse_point(text: &str) -> Value {
    let Some(inner) = text.strip_prefix('(').and_then(|x| x.strip_suffix(')')) else {
        return Value::Null;
    };
    let (x, y) = inner.split_once(',').unwrap_or((inner, ""));
    json!({ "x": float_value(x), "y": float_value(y) })
}

fn parse_circle(text: &str) -> Value {
    let Some((point, radius)) = text
        .strip_prefix('<')
        .and_then(|x| x.strip_suffix('>'))
        .and_then(|x| x.rsplit_once(','))
    else {
        return Value::Null;
    };
    let mut res = parse_point(point);
    if let Value::Object(map) = &mut res {
        map.insert("radius".into(), float_value(radius));
    }
    res
}

/// Port of postgres-interval, supports the default interval style only (as the original does).
fn parse_interval(text: &str) -> Value {
    let mut res = Map::new();
    let mut put = |name: &str, value: f64| {
        if value != 0.0 {
            res.insert(name.into(), js_number(value));
        }
    };
    let mut tokens = text.split_whitespace().peekable();
    while let Some(token) = tokens.next() {
        if token.contains(':') {
            let sign = if token.starts_with('-') { -1.0 } else { 1.0 };
            let parts: Vec<&str> = token.trim_start_matches(['-', '+']).split(':').collect();
            let (seconds, fraction) = parts
                .get(2)
                .map_or(("0", ""), |x| x.split_once('.').unwrap_or((x, "")));
            let number = |x: &str| x.parse::<f64>().unwrap_or(0.0) * sign;
            put("hours", number(parts[0]));
            put("minutes", number(parts[1]));
            put("seconds", number(seconds));
            put("milliseconds", number(&format!("{fraction:0<6}")) / 1000.0);
        } else if let (Ok(number), Some(unit)) = (token.parse::<f64>(), tokens.peek()) {
            let name = match unit.trim_end_matches('s') {
                "year" => "years",
                "mon" => "months",
                "day" => "days",
                _ => continue,
            };
            put(name, number);
            tokens.next();
        }
    }
    Value::Object(res)
}

#[derive(Debug, PartialEq)]
enum ArrayItem {
    Null,
    Text(String),
    List(Vec<ArrayItem>),
}

fn parse_array(text: &str) -> Vec<ArrayItem> {
    // optional dimensions, eg. [0:2]={1,2,3}
    let body = if text.starts_with('[') {
        text.split_once('=').map_or(text, |x| x.1)
    } else {
        text
    };
    let mut chars = body.chars().peekable();
    if chars.next() != Some('{') {
        return vec![];
    }
    parse_array_items(&mut chars)
}

fn parse_array_items(chars: &mut std::iter::Peekable<std::str::Chars>) -> Vec<ArrayItem> {
    let mut items = vec![];
    let mut current = String::new();
    let mut quoted = false;
    let mut has_item = false;
    fn finish(
        items: &mut Vec<ArrayItem>,
        current: &mut String,
        quoted: &mut bool,
        has_item: &mut bool,
    ) {
        if *has_item {
            let text = std::mem::take(current);
            items.push(if !*quoted && text == "NULL" {
                ArrayItem::Null
            } else {
                ArrayItem::Text(text)
            });
        }
        *quoted = false;
        *has_item = false;
    }
    while let Some(c) = chars.next() {
        match c {
            '{' => items.push(ArrayItem::List(parse_array_items(chars))),
            '}' => {
                finish(&mut items, &mut current, &mut quoted, &mut has_item);
                return items;
            }
            ',' => finish(&mut items, &mut current, &mut quoted, &mut has_item),
            '"' => {
                quoted = true;
                has_item = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => current.extend(chars.next()),
                        _ => current.push(c),
                    }
                }
            }
            '\\' => {
                has_item = true;
                current.extend(chars.next());
            }
            _ => {
                has_item = true;
                current.push(c);
            }
        }
    }
    items
}

fn write_array(out: &mut Vec<u8>, array_oid: u32, items: &[ArrayItem]) {
    out.push(b'[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        match item {
            ArrayItem::Null => out.extend_from_slice(b"null"),
            ArrayItem::List(nested) => write_array(out, array_oid, nested),
            ArrayItem::Text(text) => write_array_item(out, array_oid, text),
        }
    }
    out.push(b']');
}

fn write_array_item(out: &mut Vec<u8>, array_oid: u32, text: &str) {
    match array_oid {
        1000 => write_value(out, 16, text.as_bytes()),
        1005 | 1007 | 1028 => out.extend_from_slice(text.as_bytes()),
        1021 | 1022 | 1231 => write_float(out, text),
        1017 => write_json(out, &parse_point(text)),
        1187 => write_json(out, &parse_interval(text)),
        199 | 3807 => write_raw_json(out, text.as_bytes()),
        // Buffer inside of an array is not converted to $binary
        1001 => write_json(out, &json!({ "type": "Buffer", "data": parse_bytea(text) })),
        1115 | 1182 | 1185 => match parse_js_date(text) {
            Some(iso) => write_json_string(out, &iso),
            None => out.extend_from_slice(b"null"),
        },
        // including bigint, which is a string in arrays
        _ => write_json_string(out, text),
    }
}

/// Port of postgres-date followed by Date.toISOString. Values without time zone are in local time.
fn parse_js_date(text: &str) -> Option<String> {
    let (text, is_bc) = match text.strip_suffix(" BC") {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    let (date, time) = match text.split_once(' ') {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut date_parts = date.split('-');
    let mut year: i32 = date_parts.next()?.parse().ok()?;
    if is_bc {
        year = 1 - year;
    }
    let month = date_parts.next()?.parse().ok()?;
    let day = date_parts.next()?.parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;

    let mut offset_seconds = None;
    let mut parsed_time = NaiveTime::MIN;
    if let Some(time) = time {
        let zone_start = time.find(['+', '-', 'Z']).unwrap_or(time.len());
        let (clock, zone) = time.split_at(zone_start);
        let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
        let mut parts = clock.split(':').map(|x| x.parse::<u32>().ok());
        // the same rounding as in JS
        let millis = (1000.0 * format!("0.{fraction}0").parse::<f64>().unwrap_or(0.0)) as u32;
        parsed_time =
            NaiveTime::from_hms_milli_opt(parts.next()??, parts.next()??, parts.next()??, millis)?;
        if !zone.is_empty() {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            offset_seconds = Some(
                zone[1..]
                    .split(':')
                    .zip([3600, 60, 1])
                    .map(|(x, unit)| x.parse::<i64>().unwrap_or(0) * unit)
                    .sum::<i64>()
                    * sign,
            );
        }
    }

    let local = NaiveDateTime::new(date, parsed_time);
    let utc = match offset_seconds {
        Some(offset) => local - chrono::Duration::seconds(offset),
        None => match Local.from_local_datetime(&local).earliest() {
            Some(value) => value.naive_utc(),
            // time skipped by DST change
            None => (Local
                .from_local_datetime(&(local - chrono::Duration::hours(1)))
                .earliest()?
                + chrono::Duration::hours(1))
            .naive_utc(),
        },
    };
    let year = match utc.year() {
        y @ 0..=9999 => format!("{y:04}"),
        y => format!("{}{:06}", if y < 0 { '-' } else { '+' }, y.abs()),
    };
    Some(format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        utc.month(),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        utc.and_utc().timestamp_subsec_millis()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(type_oid: u32, text: &str) -> String {
        let mut out = vec![];
        write_value(&mut out, type_oid, text.as_bytes());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn scalars() {
        assert_eq!(convert(16, "t"), "true");
        assert_eq!(convert(20, "9007199254740991"), "9007199254740991");
        assert_eq!(
            convert(20, "9007199254740992"),
            r#"{"$bigint":"9007199254740992"}"#
        );
        assert_eq!(
            convert(20, "-9223372036854775808"),
            r#"{"$bigint":"-9223372036854775808"}"#
        );
        assert_eq!(convert(701, "NaN"), "null");
        assert_eq!(convert(1700, "1.50"), r#"{"$decimal":"1.50"}"#);
        assert_eq!(convert(17, "\\x0001ff"), r#"{"$binary":{"base64":"AAH/"}}"#);
        assert_eq!(
            convert(17, "a\\000\\\\b"),
            r#"{"$binary":{"base64":"YQBcYg=="}}"#
        );
        assert_eq!(convert(25, "a\"b\n"), r#""a\"b\n""#);
    }

    #[test]
    fn json_never_contains_line_breaks() {
        assert_eq!(convert(114, "{\n\"a\":\r\n1}"), "{ \"a\":  1}");
    }

    #[test]
    fn intervals() {
        assert_eq!(
            convert(1186, "1 year 2 mons -3 days +04:05:06.789"),
            r#"{"years":1,"months":2,"days":-3,"hours":4,"minutes":5,"seconds":6,"milliseconds":789}"#
        );
        assert_eq!(
            convert(1186, "-00:00:01.5"),
            r#"{"seconds":-1,"milliseconds":-500}"#
        );
        assert_eq!(convert(1186, "00:00:00"), "{}");
    }

    #[test]
    fn arrays() {
        assert_eq!(convert(1007, "{1,NULL,3}"), "[1,null,3]");
        assert_eq!(convert(1007, "[0:1]={1,2}"), "[1,2]");
        assert_eq!(
            convert(1009, r#"{a,"NULL","b,\"c\\",""}"#),
            r#"["a","NULL","b,\"c\\",""]"#
        );
        assert_eq!(convert(1007, "{{1,2},{3,4}}"), "[[1,2],[3,4]]");
        assert_eq!(convert(1009, "{}"), "[]");
        assert_eq!(convert(1016, "{1}"), r#"["1"]"#);
        assert_eq!(
            convert(1185, r#"{"2024-01-02 03:04:05.678+02"}"#),
            r#"["2024-01-02T01:04:05.678Z"]"#
        );
    }
}
