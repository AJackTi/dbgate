//! Conversion of values from the format of the server to JSON text.
//!
//! The result has to be the same as what the JS driver produces: node-oracledb, `modifyRow` and then JSON.stringify.

use std::borrow::Cow;
use std::collections::HashSet;

use base64::Engine;
use chrono::{
    Datelike, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike,
};
use serde_json::{json, Value};

use super::client::Batch;
use super::json::{write_json_value, write_vector};
use super::types::*;
use crate::db::Row;
use crate::rows::{
    json_keys, make_unique_names, write_binary, write_js_number, write_json_string,
    write_object_mark,
};

/// Decimal numbers with this number of digits are the same after conversion to f64 and back.
const MAX_EXACT_DIGITS: usize = 15;
/// Intervals are stored as unsigned numbers with this offset.
const INTERVAL_OFFSET: i64 = 0x8000_0000;
const INTERVAL_BYTE_OFFSET: i64 = 60;

pub fn invalid_value() -> String {
    "DBGM-00000 Invalid value received from Oracle Database".to_string()
}

pub struct RowWriter {
    keys: Vec<Vec<u8>>,
    pub columns: Value,
    /// Minutes
    time_zone: i32,
}

/// node-oracledb renames duplicate columns before the plugin.
fn unique_driver_names(columns: &[Column]) -> Vec<String> {
    let mut used: HashSet<String> = columns.iter().map(|x| x.name.clone()).collect();
    let mut seen = HashSet::new();
    let mut names = vec![];
    for column in columns {
        let mut name = column.name.clone();
        if !seen.insert(name.clone()) {
            let mut suffix = 1;
            while used.contains(&name) {
                name = format!("{}_{suffix}", column.name);
                suffix += 1;
            }
            used.insert(name.clone());
        }
        names.push(name);
    }
    names
}

impl RowWriter {
    pub fn new(columns: &[Column], time_zone: i32) -> RowWriter {
        let names = unique_driver_names(columns);
        let pairs: Vec<(&str, &str)> = names.iter().map(|x| (x.as_str(), "")).collect();
        let names = make_unique_names(&pairs);
        RowWriter {
            keys: json_keys(&names),
            columns: names.iter().map(|x| json!({ "columnName": x })).collect(),
            time_zone,
        }
    }

    pub fn write(
        &self,
        out: &mut Vec<u8>,
        columns: &[Column],
        batch: &Batch,
        row: usize,
    ) -> Result<(), String> {
        out.push(b'{');
        let values = batch.values(row);
        for ((key, column), value) in self.keys.iter().zip(columns).zip(values) {
            out.extend_from_slice(key);
            match value {
                Some(value) => self.write_value(out, column, value)?,
                None => out.extend_from_slice(b"null"),
            }
        }
        out.push(b'}');
        Ok(())
    }

    fn write_value(&self, out: &mut Vec<u8>, column: &Column, raw: &[u8]) -> Result<(), String> {
        match column.type_id {
            VARCHAR | CHAR | LONG | CLOB => {
                if column.charset_form == FORM_NCHAR {
                    write_utf16(out, raw);
                } else {
                    write_text(out, raw);
                }
            }
            NUMBER => write_number(out, raw)?,
            BINARY_INTEGER => {
                let value = raw.iter().fold(0i64, |x, byte| x << 8 | i64::from(*byte));
                let shift = 64 - 8 * raw.len().clamp(1, 8);
                write_js_number(out, ((value << shift) >> shift) as f64);
            }
            BINARY_FLOAT => write_js_number(out, binary_float(raw)?.into()),
            BINARY_DOUBLE => write_js_number(out, binary_double(raw)?),
            DATE | TIMESTAMP => write_local_time(out, date_time(raw, true)?),
            TIMESTAMP_TZ => write_local_time(out, to_local(date_time(raw, false)?)),
            TIMESTAMP_LTZ => {
                let offset = Duration::minutes(self.time_zone.into());
                write_local_time(out, to_local(date_time(raw, false)? - offset));
            }
            RAW | LONG_RAW | BLOB => write_binary(out, raw),
            INTERVAL_YM => {
                write_object_mark(out);
                write_interval_ym(out, raw)?;
            }
            INTERVAL_DS => {
                write_object_mark(out);
                write_interval_ds(out, raw)?;
            }
            ROWID => write_rowid(out, raw)?,
            UROWID => match raw.split_first() {
                Some((1, id)) => write_rowid(out, id)?,
                Some((_, id)) => {
                    let id = base64::engine::general_purpose::STANDARD_NO_PAD.encode(id);
                    write_json_string(out, &format!("*{id}"));
                }
                None => return Err(invalid_value()),
            },
            BOOLEAN => {
                let is_true = raw.first() == Some(&1);
                out.extend_from_slice(if is_true { b"true" } else { b"false" });
            }
            JSON => write_json_value(out, raw)?,
            VECTOR => {
                write_object_mark(out);
                write_vector(out, raw)?;
            }
            OBJECT if column.is_xml => write_text(out, xml_text(raw)?),
            other => return Err(format!("DBGM-00000 Unsupported data type {other}")),
        }
        Ok(())
    }
}

/// Row being written, conversion errors are reported after the query.
pub struct OracleRow<'a> {
    pub json: &'a [u8],
}

impl Row for OracleRow<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.json);
    }
}

pub fn array<const N: usize>(raw: &[u8], position: usize) -> Result<[u8; N], String> {
    raw.get(position..)
        .and_then(|x| x.first_chunk())
        .copied()
        .ok_or_else(invalid_value)
}

pub fn write_text(out: &mut Vec<u8>, raw: &[u8]) {
    let text: Cow<str> = String::from_utf8_lossy(raw);
    write_json_string(out, &text);
}

/// Surrogates without a pair are escaped, like in JSON.stringify.
fn write_utf16(out: &mut Vec<u8>, raw: &[u8]) {
    let (units, _) = raw.as_chunks::<2>();
    let units = units.iter().map(|x| u16::from_be_bytes(*x));
    if let Ok(text) = char::decode_utf16(units.clone()).collect::<Result<String, _>>() {
        return write_json_string(out, &text);
    }
    out.push(b'"');
    for character in char::decode_utf16(units) {
        match character {
            Ok(x) => {
                let start = out.len();
                write_json_string(out, x.encode_utf8(&mut [0; 4]));
                // without quotes
                out.pop();
                out.remove(start);
            }
            Err(err) => {
                let unit = err.unpaired_surrogate();
                out.extend_from_slice(format!("\\u{unit:04x}").as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// Numbers are stored in digits with base 100, digits of negative numbers are complements.
pub fn write_number(out: &mut Vec<u8>, raw: &[u8]) -> Result<(), String> {
    let (&first, digits) = raw.split_first().ok_or_else(invalid_value)?;
    let is_positive = first & 0x80 != 0;
    if digits.is_empty() {
        // only negative infinity doesn't have digits
        out.extend_from_slice(if is_positive { b"0" } else { b"-1e+126" });
        return Ok(());
    }
    let exponent = i32::from(if is_positive { first } else { !first }) - 193;
    let digits = match digits {
        [rest @ .., 102] if !is_positive => rest,
        all => all,
    };
    // decimal digits without a sign
    let mut text = [b'0'; 2 * 21];
    if digits.len() * 2 > text.len() {
        return Err(invalid_value());
    }
    let mut is_valid = true;
    for (index, digit) in digits.iter().enumerate() {
        let value = if is_positive {
            digit.wrapping_sub(1)
        } else {
            101u8.wrapping_sub(*digit)
        };
        is_valid &= value < 100;
        text[2 * index] = b'0' + value / 10 % 10;
        text[2 * index + 1] = b'0' + value % 10;
    }
    let text = &text[..2 * digits.len()];
    let start = text.iter().position(|x| *x != b'0').unwrap_or(text.len());
    let end = text
        .iter()
        .rposition(|x| *x != b'0')
        .map_or(start, |x| x + 1);
    let significant = &text[start..end];
    // position of the decimal point relative to the first significant digit
    let point = exponent * 2 + 2 - start as i32;
    if is_valid && !significant.is_empty() && significant.len() <= MAX_EXACT_DIGITS {
        if !is_positive && (-5..=21).contains(&point) {
            out.push(b'-');
        }
        // numbers outside of this range are written with an exponent in JS
        if (1..=21).contains(&point) {
            let point = point as usize;
            if significant.len() <= point {
                out.extend_from_slice(significant);
                out.resize(out.len() + point - significant.len(), b'0');
            } else {
                out.extend_from_slice(&significant[..point]);
                out.push(b'.');
                out.extend_from_slice(&significant[point..]);
            }
            return Ok(());
        }
        if (-5..=0).contains(&point) {
            out.extend_from_slice(b"0.");
            out.resize(out.len() + point.unsigned_abs() as usize, b'0');
            out.extend_from_slice(significant);
            return Ok(());
        }
    }
    let value: f64 = if is_valid {
        let significant = std::str::from_utf8(text).map_err(|_| invalid_value())?;
        format!("0.{significant}e{}", exponent * 2 + 2)
            .parse()
            .map_err(|_| invalid_value())?
    } else {
        // positive infinity
        1e126
    };
    write_js_number(out, if is_positive { value } else { -value });
    Ok(())
}

pub fn binary_float(raw: &[u8]) -> Result<f32, String> {
    let bytes: [u8; 4] = array(raw, 0)?;
    let bits = u32::from_be_bytes(bytes);
    Ok(f32::from_bits(if bits >> 31 == 1 {
        bits & !(1 << 31)
    } else {
        !bits
    }))
}

pub fn binary_double(raw: &[u8]) -> Result<f64, String> {
    let bytes: [u8; 8] = array(raw, 0)?;
    let bits = u64::from_be_bytes(bytes);
    Ok(f64::from_bits(if bits >> 63 == 1 {
        bits & !(1 << 63)
    } else {
        !bits
    }))
}

/// `is_js_date`: years 0-99 are in the 20th century, like in the constructor of Date.
pub fn date_time(raw: &[u8], is_js_date: bool) -> Result<NaiveDateTime, String> {
    let fields: [u8; 7] = array(raw, 0)?;
    let nanoseconds = match raw.len() {
        ..11 => 0,
        _ => u32::from_be_bytes(array(raw, 7)?),
    };
    let [century, year, month, day, hour, minute, second] = fields.map(i64::from);
    let mut year = (century - 100) * 100 + year - 100;
    if is_js_date && (0..100).contains(&year) {
        year += 1900;
    }
    // days which exist only in the Julian calendar are moved
    let first_day = NaiveDate::from_ymd_opt(year as i32, month as u32, 1);
    first_day
        .and_then(|x| x.and_hms_milli_opt(0, 0, 0, nanoseconds / 1_000_000))
        .map(|x| {
            x + Duration::seconds(
                (day - 1) * 86400 + (hour - 1) * 3600 + (minute - 1) * 60 + second - 1,
            )
        })
        .ok_or_else(invalid_value)
}

pub fn to_local(time: NaiveDateTime) -> NaiveDateTime {
    Local.from_utc_datetime(&time).naive_local()
}

/// Time which was skipped by a change of the offset is moved, like in the constructor of Date.
pub fn local_to_utc(time: NaiveDateTime) -> NaiveDateTime {
    match Local.from_local_datetime(&time) {
        LocalResult::Single(x) | LocalResult::Ambiguous(x, _) => x.naive_utc(),
        LocalResult::None => {
            let day_before = Local.from_local_datetime(&(time - Duration::days(1)));
            match day_before.earliest() {
                Some(x) => x.naive_utc() + Duration::days(1),
                None => time,
            }
        }
    }
}

/// The same format as nativeDateToIsoString
pub fn write_local_time(out: &mut Vec<u8>, time: NaiveDateTime) {
    let time = match Local.from_local_datetime(&time) {
        LocalResult::None => to_local(local_to_utc(time)),
        _ => time,
    };
    out.push(b'"');
    let year = time.year();
    if (1000..10000).contains(&year) {
        let digits = [year / 1000, year / 100 % 10, year / 10 % 10, year % 10];
        out.extend_from_slice(&digits.map(|x| b'0' + x as u8));
    } else {
        out.extend_from_slice(year.to_string().as_bytes());
    }
    let mut two = |separator: u8, value: u32| {
        let digits = [b'0' + (value / 10) as u8, b'0' + (value % 10) as u8];
        out.extend_from_slice(&[separator, digits[0], digits[1]]);
    };
    two(b'-', time.month());
    two(b'-', time.day());
    two(b'T', time.hour());
    two(b':', time.minute());
    two(b':', time.second());
    out.push(b'"');
}

fn interval_number(raw: &[u8], position: usize) -> Result<i64, String> {
    Ok(i64::from(u32::from_be_bytes(array(raw, position)?)) - INTERVAL_OFFSET)
}

pub fn write_interval_ym(out: &mut Vec<u8>, raw: &[u8]) -> Result<(), String> {
    let years = interval_number(raw, 0)?;
    let [months] = array(raw, 4)?;
    let months = i64::from(months) - INTERVAL_BYTE_OFFSET + years * 12;
    let text = format!("{{\"months\":{},\"years\":{}}}", months % 12, months / 12);
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

pub fn write_interval_ds(out: &mut Vec<u8>, raw: &[u8]) -> Result<(), String> {
    let days = interval_number(raw, 0)?;
    let fraction = interval_number(raw, 7)?;
    let time: [u8; 3] = array(raw, 4)?;
    let [hours, minutes, seconds] = time.map(|x| i64::from(x) - INTERVAL_BYTE_OFFSET);
    let text = format!(
        "{{\"fseconds\":{fraction},\"seconds\":{seconds},\"minutes\":{minutes},\"hours\":{hours},\"days\":{days}}}"
    );
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

/// Object, file, block and row, every part is encoded separately by 6 bits.
fn write_rowid(out: &mut Vec<u8>, raw: &[u8]) -> Result<(), String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let object = u32::from_be_bytes(array(raw, 0)?);
    let file = u16::from_be_bytes(array(raw, 4)?);
    let block = u32::from_be_bytes(array(raw, 6)?);
    let slot = u16::from_be_bytes(array(raw, 10)?);
    out.push(b'"');
    for (value, length) in [(object, 6), (file.into(), 3), (block, 6), (slot.into(), 3)] {
        for index in (0..length).rev() {
            out.push(ALPHABET[(u64::from(value) >> (6 * index) & 63) as usize]);
        }
    }
    out.push(b'"');
    Ok(())
}

/// Text of XMLTYPE, long documents are sent in the same way when they are stored in the binary format.
fn xml_text(raw: &[u8]) -> Result<&[u8], String> {
    const FLAG_NO_PREFIX: u8 = 0x04;
    const XML_TYPE_LOB: u32 = 1;
    const XML_TYPE_STRING: u32 = 4;
    const XML_TYPE_SKIP_NEXT: u32 = 0x10_0000;
    let length_at = |position: usize| -> Result<(usize, usize), String> {
        match array(raw, position)? {
            [254] => {
                let length = u32::from_be_bytes(array(raw, position + 1)?);
                Ok((length as usize, position + 5))
            }
            [length] => Ok((length.into(), position + 1)),
        }
    };
    let [flags, _version] = array(raw, 0)?;
    let (_, mut position) = length_at(2)?;
    if flags & FLAG_NO_PREFIX == 0 {
        let (length, start) = length_at(position)?;
        position = start.checked_add(length).ok_or_else(invalid_value)?;
    }
    position += 1;
    let xml_flags = u32::from_be_bytes(array(raw, position)?);
    position += 4;
    if xml_flags & XML_TYPE_SKIP_NEXT != 0 {
        position += 4;
    }
    let text = raw.get(position..).ok_or_else(invalid_value)?;
    if xml_flags & XML_TYPE_STRING != 0 {
        Ok(text)
    } else if xml_flags & XML_TYPE_LOB != 0 {
        Err("DBGM-00000 XMLTYPE stored in a LOB is not supported by the Rust sidecar".to_string())
    } else {
        Err(invalid_value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(raw: &[u8]) -> String {
        let mut out = vec![];
        write_number(&mut out, raw).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn numbers() {
        assert_eq!(number(&[128]), "0");
        assert_eq!(number(&[193, 2]), "1");
        assert_eq!(number(&[62, 100, 102]), "-1");
        assert_eq!(number(&[194, 2]), "100");
        assert_eq!(number(&[193, 13, 35]), "12.34");
        assert_eq!(number(&[192, 6]), "0.05");
        assert_eq!(number(&[192, 51]), "0.5");
        assert_eq!(number(&[191, 51]), "0.005");
        assert_eq!(number(&[190, 2]), "0.000001");
        assert_eq!(number(&[190, 51]), "0.00005");
        assert_eq!(number(&[189, 51]), "5e-7");
        assert_eq!(number(&[203, 2]), "100000000000000000000");
        assert_eq!(number(&[204, 2]), "1e+22");
        assert_eq!(number(&[255, 101]), "1e+126");
        assert_eq!(number(&[0]), "-1e+126");
        assert_eq!(
            number(&[193, 4, 15, 16, 93, 66, 36, 90, 80, 33, 39, 47, 27]),
            "3.141592653589793"
        );
    }

    #[test]
    fn dates() {
        let text = |raw: &[u8]| date_time(raw, true).unwrap().to_string();
        assert_eq!(text(&[120, 124, 2, 29, 1, 1, 1]), "2024-02-29 00:00:00");
        assert_eq!(text(&[115, 100, 2, 29, 1, 1, 1]), "1500-03-01 00:00:00");
        assert_eq!(text(&[100, 150, 1, 1, 1, 1, 1]), "1950-01-01 00:00:00");
        assert_eq!(
            text(&[120, 124, 1, 1, 13, 31, 46, 0x1d, 0xcd, 0x65, 0]),
            "2024-01-01 12:30:45.500"
        );
        let mut out = vec![];
        write_local_time(
            &mut out,
            date_time(&[120, 124, 7, 1, 13, 1, 2], true).unwrap(),
        );
        assert_eq!(out, b"\"2024-07-01T12:00:01\"");
    }

    #[test]
    fn row_ids() {
        let mut out = vec![];
        write_rowid(&mut out, &[0, 0, 0, 149, 0, 1, 0, 0, 0, 2, 0, 3]).unwrap();
        assert_eq!(out, b"\"AAAACVAABAAAAACAAD\"");
    }
}
