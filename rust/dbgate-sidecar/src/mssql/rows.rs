//! Conversion of values from the TDS format to JSON text.
//!
//! The result has to be the same as what the JS driver produces: value-parser.js of tedious, `modifyRow` and then
//! JSON.stringify.

use serde_json::Value;

use super::charset::{Charset, Collation};
use super::client::RowData;
use super::types::*;
use crate::db::Row;
use crate::rows::{
    json_keys, make_unique_names, write_binary, write_date_mark, write_js_number, write_json_string,
};

const MS_PER_DAY: i64 = 86_400_000;
/// 1900-01-01
const DAYS_1900: i64 = -25567;
/// 0001-01-01
const DAYS_YEAR_ONE: i64 = -719_162;

fn array<const N: usize>(raw: &[u8]) -> [u8; N] {
    raw.first_chunk::<N>().copied().unwrap_or([0; N])
}

fn int(raw: &[u8]) -> i64 {
    match raw.len() {
        1 => raw[0].into(),
        2 => i16::from_le_bytes(array(raw)).into(),
        4 => i32::from_le_bytes(array(raw)).into(),
        _ => i64::from_le_bytes(array(raw)),
    }
}

/// Math.pow(10, exponent)
pub fn js_power_of_10(exponent: u8) -> f64 {
    match exponent {
        // it is not exact in V8
        23 => 1.0000000000000001e23,
        _ => format!("1e{exponent}").parse().unwrap_or(f64::NAN),
    }
}

/// Math.round
pub fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

fn write_numeric(out: &mut Vec<u8>, raw: &[u8], scale: u8) {
    let Some((sign, digits)) = raw.split_first() else {
        return out.extend_from_slice(b"null");
    };
    let mut value = 0.0;
    let mut weight = 1.0;
    for word in digits.as_chunks::<4>().0 {
        value += f64::from(u32::from_le_bytes(*word)) * weight;
        weight *= 4_294_967_296.0;
    }
    let sign = if *sign == 1 { 1.0 } else { -1.0 };
    write_js_number(out, value * sign / js_power_of_10(scale));
}

/// Time of the day in milliseconds
fn time(raw: &[u8], scale: u8) -> i64 {
    let mut bytes = [0; 8];
    let length = raw.len().min(5);
    bytes[..length].copy_from_slice(&raw[..length]);
    let mut value = i64::from_le_bytes(bytes);
    for _ in scale..7 {
        value *= 10;
    }
    value / 10_000
}

fn days(raw: &[u8]) -> i64 {
    match raw {
        [a, b, c, ..] => i64::from(u32::from_le_bytes([*a, *b, *c, 0])),
        _ => 0,
    }
}

/// Date.toISOString
fn write_date(out: &mut Vec<u8>, milliseconds: i64) {
    let days = milliseconds.div_euclid(MS_PER_DAY);
    let time = milliseconds.rem_euclid(MS_PER_DAY);
    // civil date from days, years start in March
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    let mut text = *b"\"0000-00-00T00:00:00.000Z\"";
    let mut put = |start: usize, length: usize, mut value: i64| {
        for index in (start..start + length).rev() {
            text[index] = b'0' + (value % 10) as u8;
            value /= 10;
        }
    };
    put(1, 4, year);
    put(6, 2, month);
    put(9, 2, day);
    put(12, 2, time / 3_600_000);
    put(15, 2, time / 60_000 % 60);
    put(18, 2, time / 1000 % 60);
    put(21, 3, time % 1000);
    write_date_mark(out);
    out.extend_from_slice(&text);
}

/// Surrogates without a pair are escaped, like in JSON.stringify.
fn write_ucs2(out: &mut Vec<u8>, raw: &[u8]) {
    out.push(b'"');
    let (units, _) = raw.as_chunks::<2>();
    for character in char::decode_utf16(units.iter().map(|x| u16::from_le_bytes(*x))) {
        match character {
            Ok(x @ (' '..='~' | '\u{7f}')) if x != '"' && x != '\\' => out.push(x as u8),
            Ok(x) if x >= '\u{80}' => {
                out.extend_from_slice(x.encode_utf8(&mut [0; 4]).as_bytes());
            }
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

fn write_chars(out: &mut Vec<u8>, raw: &[u8], charset: Charset) {
    match std::str::from_utf8(raw) {
        Ok(text) if text.is_ascii() => write_json_string(out, text),
        _ => write_json_string(out, &charset.decode(raw)),
    }
}

fn write_guid(out: &mut Vec<u8>, raw: &[u8]) {
    const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    const DIGITS: &[u8] = b"0123456789ABCDEF";
    let bytes: [u8; 16] = array(raw);
    out.push(b'"');
    for (index, position) in ORDER.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push(b'-');
        }
        out.push(DIGITS[usize::from(bytes[*position] >> 4)]);
        out.push(DIGITS[usize::from(bytes[*position] & 15)]);
    }
    out.push(b'"');
}

/// Properties of the type are before the value.
fn write_variant(out: &mut Vec<u8>, raw: &[u8]) {
    let Some(([type_id, property_length], rest)) = raw.split_first_chunk::<2>() else {
        return out.extend_from_slice(b"null");
    };
    let Some((properties, value)) = rest.split_at_checked(usize::from(*property_length)) else {
        return out.extend_from_slice(b"null");
    };
    let (scale, charset) = match (*type_id, properties) {
        (TIME | DATETIME2 | DATETIME_OFFSET, [scale, ..]) => (*scale, Charset::Utf8),
        (DECIMAL_N | NUMERIC_N, [_, scale, ..]) => (*scale, Charset::Utf8),
        (VAR_CHAR | CHAR, [_, _, collation @ ..]) => {
            let collation = Collation::try_from(collation).unwrap_or_default();
            (0, Charset::from_collation(&collation))
        }
        _ => (0, Charset::Utf8),
    };
    write_typed_value(out, *type_id, scale, charset, value);
}

fn write_typed_value(out: &mut Vec<u8>, type_id: u8, scale: u8, charset: Charset, raw: &[u8]) {
    match type_id {
        INT_N | TINY_INT | SMALL_INT | INT | BIG_INT => {
            let value = int(raw).to_string();
            // bigint is a string in JS
            let quote: &[u8] = if raw.len() == 8 { b"\"" } else { b"" };
            out.extend_from_slice(quote);
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(quote);
        }
        BIT | BIT_N => out.extend_from_slice(match raw {
            [0] => b"false",
            _ => b"true",
        }),
        REAL | FLOAT | FLOAT_N => write_js_number(
            out,
            match raw.len() {
                4 => f32::from_le_bytes(array(raw)).into(),
                _ => f64::from_le_bytes(array(raw)),
            },
        ),
        MONEY | SMALL_MONEY | MONEY_N => {
            let value = match raw.split_first_chunk::<4>() {
                Some((high, low @ [_, ..])) => {
                    f64::from(u32::from_le_bytes(array(low)))
                        + 4_294_967_296.0 * f64::from(i32::from_le_bytes(*high))
                }
                _ => int(raw) as f64,
            };
            write_js_number(out, value / 10_000.0);
        }
        DECIMAL_N | NUMERIC_N => write_numeric(out, raw, scale),
        SMALL_DATETIME | DATETIME | DATETIME_N => {
            let (days, time) = match raw {
                [a, b, c, d] => (
                    i64::from(u16::from_le_bytes([*a, *b])),
                    i64::from(u16::from_le_bytes([*c, *d])) * 60_000,
                ),
                _ => {
                    let ticks = i32::from_le_bytes(array(raw.get(4..).unwrap_or_default()));
                    let time = js_round(f64::from(ticks) * (3.0 + 1.0 / 3.0));
                    (i32::from_le_bytes(array(raw)).into(), time as i64)
                }
            };
            write_date(out, (days + DAYS_1900) * MS_PER_DAY + time);
        }
        DATE => write_date(out, (days(raw) + DAYS_YEAR_ONE) * MS_PER_DAY),
        TIME => write_date(out, time(raw, scale)),
        DATETIME2 | DATETIME_OFFSET => {
            // the offset is ignored, the value is in UTC
            let date_length = if type_id == DATETIME2 { 3 } else { 5 };
            let (time_part, date) = raw.split_at(raw.len().saturating_sub(date_length));
            let date = (days(date) + DAYS_YEAR_ONE) * MS_PER_DAY;
            write_date(out, date + time(time_part, scale));
        }
        GUID => write_guid(out, raw),
        VAR_CHAR | CHAR | TEXT => write_chars(out, raw, charset),
        NVAR_CHAR | NCHAR | NTEXT | XML => write_ucs2(out, raw),
        VAR_BINARY | BINARY | IMAGE | UDT => write_binary(out, raw),
        VARIANT => write_variant(out, raw),
        _ => out.extend_from_slice(b"null"),
    }
}

/// Keys of rows are serialized only once.
pub struct RowWriter {
    pub columns: Value,
    keys: Vec<Vec<u8>>,
}

impl RowWriter {
    pub fn new(columns: &[Column]) -> RowWriter {
        let names: Vec<(&str, &str)> = columns.iter().map(|x| (x.name.as_str(), "")).collect();
        let names = make_unique_names(&names);
        RowWriter {
            columns: columns
                .iter()
                .zip(&names)
                .map(|x| x.0.to_json(x.1))
                .collect(),
            keys: json_keys(&names),
        }
    }

    pub fn write(&self, out: &mut Vec<u8>, columns: &[Column], row: &RowData) {
        out.push(b'{');
        for ((column, key), value) in columns.iter().zip(&self.keys).zip(row.values()) {
            out.extend_from_slice(key);
            match value {
                Some(raw) => {
                    write_typed_value(out, column.type_id, column.scale, column.charset, raw)
                }
                None => out.extend_from_slice(b"null"),
            }
        }
        out.push(b'}');
    }
}

pub struct MssqlRow<'a> {
    pub writer: &'a RowWriter,
    pub columns: &'a [Column],
    pub row: &'a RowData<'a>,
}

impl Row for MssqlRow<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        self.writer.write(out, self.columns, self.row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(type_id: u8, scale: u8, raw: &[u8]) -> String {
        let mut out = vec![];
        write_typed_value(&mut out, type_id, scale, Charset::Utf8, raw);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn numbers() {
        assert_eq!(text(INT_N, 0, &[255]), "255");
        assert_eq!(text(INT_N, 0, &[0xfe, 0xff]), "-2");
        assert_eq!(text(BIG_INT, 0, &[0xff; 8]), "\"-1\"");
        assert_eq!(text(REAL, 0, &0.1f32.to_le_bytes()), "0.10000000149011612");
        assert_eq!(text(MONEY_N, 0, &[0xff; 8]), "-0.0001");
        assert_eq!(text(NUMERIC_N, 2, &[0, 0x39, 0x30, 0, 0]), "-123.45");
        assert_eq!(
            text(DECIMAL_N, 0, &[1, 0, 0, 0, 0, 1, 0, 0, 0]),
            "4294967296"
        );
    }

    #[test]
    fn dates() {
        let time = 863_999_999_999i64.to_le_bytes();
        assert_eq!(text(TIME, 7, &time[..5]), "\"1970-01-01T23:59:59.999Z\"");
        assert_eq!(text(DATE, 0, &[0, 0, 0]), "\"0001-01-01T00:00:00.000Z\"");
        assert_eq!(
            text(DATE, 0, &3_652_058u32.to_le_bytes()[..3]),
            "\"9999-12-31T00:00:00.000Z\""
        );
        assert_eq!(
            text(DATETIME, 0, &[0, 0, 0, 0, 1, 0, 0, 0]),
            "\"1900-01-01T00:00:00.003Z\""
        );
        assert_eq!(
            text(DATE, 0, &730_178u32.to_le_bytes()[..3]),
            "\"2000-02-29T00:00:00.000Z\""
        );
    }

    #[test]
    fn strings() {
        assert_eq!(
            text(
                NVAR_CHAR,
                0,
                &[b'a', 0, 0xe9, 0, 0x3d, 0xd8, 10, 0, b'"', 0]
            ),
            r#""aé\ud83d\n\"""#
        );
        let guid: Vec<u8> = (0..16).collect();
        assert_eq!(
            text(GUID, 0, &guid),
            "\"03020100-0504-0706-0809-0A0B0C0D0E0F\""
        );
    }

    #[test]
    fn variants() {
        assert_eq!(text(VARIANT, 0, &[INT, 0, 5, 0, 0, 0]), "5");
        assert_eq!(
            text(VARIANT, 0, &[NUMERIC_N, 2, 5, 1, 1, 15, 0, 0, 0]),
            "1.5"
        );
        assert_eq!(text(VARIANT, 0, &[VAR_BINARY, 9]), "null");
    }
}
