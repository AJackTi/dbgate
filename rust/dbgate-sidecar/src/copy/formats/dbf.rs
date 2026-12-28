//! Records of a DBF file. Its header is parsed by the `dbffile` library in the parent process, which also checks that the
//! file has all records and that there are no memo fields.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta};
use serde_json::{Map, Value};

use super::{is_js_space, limit_rows, unsupported, FormatReader, CHUNK_SIZE};
use crate::copy::json::{property_order, string_token};
use crate::copy::readers::{Output, OutputResult};
use crate::copy::CopyError;
use crate::rows::{json_keys, write_date_mark, write_js_number, write_json_string};

struct Field {
    kind: u8,
    start: usize,
    end: usize,
}

pub struct DbfReader {
    file: File,
    header: Map<String, Value>,
    fields: Vec<Field>,
    /// Names with separators and indexes of fields, in the order of properties
    keys: Vec<(Vec<u8>, usize)>,
    header_length: u64,
    record_length: usize,
    record_count: u64,
    include_deleted: bool,
    limit_rows: Option<u64>,
    /// Characters for bytes in an one-byte encoding, UTF-8 is used without them.
    charset: Option<Vec<String>>,
}

impl DbfReader {
    pub fn new(file: File, options: &Value) -> Result<DbfReader, CopyError> {
        let number = |value: &Value| {
            value
                .as_u64()
                .ok_or_else(|| unsupported("invalid DBF header"))
        };
        let items = options["fields"].as_array().map_or(&[][..], Vec::as_slice);
        let mut fields = vec![];
        // the first byte is a flag of deleted records
        let mut position = 1;
        for item in items {
            let size = number(&item["size"])? as usize;
            let kind = item["type"]
                .as_str()
                .and_then(|x| x.bytes().next())
                .unwrap_or(0);
            let read_size = match kind {
                b'C' | b'N' | b'F' => size,
                b'L' => 1,
                b'I' => 4,
                b'Y' | b'B' | b'D' | b'T' => 8,
                _ => return Err(unsupported("type of a DBF field")),
            };
            if size != read_size {
                return Err(unsupported("size of a DBF field"));
            }
            fields.push(Field {
                kind,
                start: position,
                end: position + size,
            });
            position += size;
        }
        let record_length = number(&options["recordLength"])? as usize;
        if position != record_length {
            return Err(unsupported("length of DBF records"));
        }
        let names: Vec<&str> = items.iter().filter_map(|x| x["name"].as_str()).collect();
        let tokens: Vec<Vec<u8>> = names.iter().map(|x| string_token(x)).collect();
        let order = property_order(tokens.iter().map(Vec::as_slice));
        let ordered: Vec<String> = order.iter().map(|x| names[*x].to_string()).collect();
        Ok(DbfReader {
            file,
            header: options["header"].as_object().cloned().unwrap_or_default(),
            fields,
            keys: json_keys(&ordered).into_iter().zip(order).collect(),
            header_length: number(&options["headerLength"])?,
            record_length,
            record_count: number(&options["recordCount"])?,
            include_deleted: options["includeDeletedRecords"] == true,
            limit_rows: limit_rows(options),
            charset: options["charset"]
                .as_str()
                .map(|x| x.chars().map(String::from).collect()),
        })
    }

    fn decode(&self, bytes: &[u8]) -> String {
        match &self.charset {
            Some(charset) => bytes
                .iter()
                .map(|x| charset[usize::from(*x)].as_str())
                .collect(),
            // iconv-lite removes BOM
            None => {
                let text = String::from_utf8_lossy(bytes);
                text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
            }
        }
    }

    fn for_each(
        &mut self,
        mut callback: impl FnMut(&DbfReader, &[u8]) -> OutputResult,
    ) -> OutputResult {
        self.file.seek(SeekFrom::Start(self.header_length))?;
        let mut input = BufReader::with_capacity(CHUNK_SIZE, self.file.try_clone()?);
        let mut record = vec![0; self.record_length];
        let mut count = 0;
        for _ in 0..self.record_count {
            if self.limit_rows.is_some_and(|x| count >= x) {
                break;
            }
            input.read_exact(&mut record)?;
            if record[0] == b'*' && !self.include_deleted {
                continue;
            }
            count += 1;
            callback(self, &record)?;
        }
        Ok(())
    }
}

fn little_endian<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut res = [0; N];
    res.copy_from_slice(&bytes[..N]);
    res
}

/// Value of a D or T field. None is an error, `Some(None)` is an empty value.
fn date_value(kind: u8, bytes: &[u8]) -> Option<Option<NaiveDateTime>> {
    if bytes[0] == b' ' {
        return Some(None);
    }
    let date = if kind == b'D' {
        if !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let number = bytes.iter().fold(0u32, |x, y| 10 * x + u32::from(y - b'0'));
        let year = (number / 10000) as i32;
        NaiveDate::from_ymd_opt(year, number / 100 % 100, number % 100)?
            .and_time(Default::default())
    } else {
        let days = i32::from_le_bytes(little_endian(bytes));
        let milliseconds = i32::from_le_bytes(little_endian(&bytes[4..]));
        let seconds = (i64::from(milliseconds) + 1).div_euclid(1000);
        // Julian day of 1970-01-01
        let days = TimeDelta::days(i64::from(days) - 2_440_588);
        let time = days.checked_add(&TimeDelta::seconds(seconds))?;
        chrono::DateTime::UNIX_EPOCH
            .checked_add_signed(time)?
            .naive_utc()
    };
    // JS has a special behavior for years up to 99
    (100..=9999).contains(&date.year()).then_some(Some(date))
}

/// Port of parseFloat
fn parse_float(text: &str) -> f64 {
    let text = text.trim_start_matches(is_js_space);
    let bytes = text.as_bytes();
    let mut end = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    if bytes[end..].starts_with(b"Infinity") {
        return if bytes[0] == b'-' {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let digits = |start: usize| {
        let count = bytes[start..].iter().take_while(|x| x.is_ascii_digit());
        start + count.count()
    };
    let start = end;
    end = digits(end);
    let mut has_digits = end > start;
    if bytes.get(end) == Some(&b'.') {
        let fraction_end = digits(end + 1);
        has_digits |= fraction_end > end + 1;
        if has_digits {
            end = fraction_end;
        }
    }
    if !has_digits {
        return f64::NAN;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent_end = digits(end + 1 + sign);
        if exponent_end > end + 1 + sign {
            end = exponent_end;
        }
    }
    text[..end].parse().unwrap_or(f64::NAN)
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let length = bytes.iter().rposition(|x| *x != b' ').map_or(0, |x| x + 1);
    &bytes[..length]
}

impl DbfReader {
    fn write_value(&self, out: &mut Vec<u8>, kind: u8, bytes: &[u8]) {
        match kind {
            b'C' => write_json_string(out, &self.decode(trim_end(bytes))),
            b'N' | b'F' => {
                let start = bytes.iter().position(|x| *x != b' ');
                match start {
                    Some(start) => write_js_number(out, parse_float(&self.decode(&bytes[start..]))),
                    None => out.extend_from_slice(b"null"),
                }
            }
            b'Y' => {
                let value = i64::from_le_bytes(little_endian(bytes));
                write_js_number(out, value as f64 / 10000.0);
            }
            b'B' => write_js_number(out, f64::from_le_bytes(little_endian(bytes))),
            b'I' => write_js_number(out, i32::from_le_bytes(little_endian(bytes)).into()),
            b'L' => out.extend_from_slice(match bytes[0] {
                b'T' | b't' | b'Y' | b'y' => b"true",
                b'F' | b'f' | b'N' | b'n' => b"false",
                _ => b"null",
            }),
            _ => match date_value(kind, bytes).flatten() {
                Some(date) => {
                    write_date_mark(out);
                    let text = date.format("\"%Y-%m-%dT%H:%M:%S.000Z\"").to_string();
                    out.extend_from_slice(text.as_bytes());
                }
                None => out.extend_from_slice(b"null"),
            },
        }
    }
}

impl FormatReader for DbfReader {
    fn read(mut self: Box<Self>, output: &mut Output) -> OutputResult {
        let is_date = |x: &&Field| matches!(x.kind, b'D' | b'T');
        if self.fields.iter().any(|x| is_date(&x)) {
            self.for_each(|reader, record| {
                let mut dates = reader.fields.iter().filter(is_date);
                match dates.all(|x| date_value(x.kind, &record[x.start..x.end]).is_some()) {
                    true => Ok(()),
                    false => Err(unsupported("invalid date in DBF file")),
                }
            })?;
        }
        output.header(std::mem::take(&mut self.header))?;
        self.for_each(|reader, record| {
            let data = &mut output.batch.data;
            data.push(b'{');
            for (key, index) in &reader.keys {
                data.extend_from_slice(key);
                let field = &reader.fields[*index];
                reader.write_value(data, field.kind, &record[field.start..field.end]);
            }
            data.push(b'}');
            output.finish_row()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats() {
        for (text, value) in [
            ("12.50", 12.5),
            ("-.5x", -0.5),
            ("+1.", 1.0),
            ("1,5", 1.0),
            ("1e5 ", 1e5),
            ("1e+", 1.0),
            ("\t7", 7.0),
            ("-Infinityx", f64::NEG_INFINITY),
        ] {
            assert_eq!(parse_float(text), value, "{text}");
        }
        for text in ["", "*****", "-", ".", "-.e1", "\0"] {
            assert!(parse_float(text).is_nan(), "{text}");
        }
    }
}
