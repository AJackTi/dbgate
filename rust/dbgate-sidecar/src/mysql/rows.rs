//! Conversion of values from the MySQL text format to JSON text.
//!
//! The result has to be the same as what the JS driver produces: text parser of mysql2 with options from
//! plugins/dbgate-plugin-mysql/src/backend/drivers.js, `modifyRow` and then JSON.stringify.

use serde::de::IgnoredAny;
use serde_json::{json, Map, Value};

use super::charset::Charset;
use super::client::{Client, Field, QueryHandler, Reader};
use crate::db::{DbError, JsonResult, Row};
use crate::rows::{
    json_keys, make_unique_names, write_binary, write_js_number, write_json, write_json_string,
    write_raw_json, MAX_SAFE_INTEGER,
};

const PRIMARY_KEY_FLAG: u16 = 2;

fn write_value(out: &mut Vec<u8>, field: &Field, raw: &[u8]) {
    if field.is_mariadb_json {
        return write_json_document(out, raw);
    }
    match field.type_id {
        // tinyint, smallint, int, mediumint, year
        1 | 2 | 3 | 9 | 13 => match ascii(raw).parse::<i64>() {
            // text can contain leading zeros
            Ok(value) => write_js_number(out, value as f64),
            Err(_) => write_json_string(out, ascii(raw)),
        },
        // float, double
        4 | 5 => write_js_number(out, parse_float(ascii(raw))),
        // decimal, timestamp, bigint, date, time, datetime, newdecimal
        0 | 7 | 8 | 10 | 11 | 12 | 246 => write_json_string(out, ascii(raw)),
        242 => write_vector(out, raw),
        245 => write_json_document(out, raw),
        255 => match raw.get(4..) {
            Some(wkb) => write_json(out, &GeometryParser { data: wkb }.parse()),
            None => out.extend_from_slice(b"null"),
        },
        _ if field.charset == Charset::Binary => write_binary(out, raw),
        _ => write_json_string(out, &field.charset.decode(raw)),
    }
}

fn ascii(raw: &[u8]) -> &str {
    std::str::from_utf8(raw).unwrap_or_default()
}

/// mysql2 calculates short numbers in this way, the result can differ from a correctly rounded value.
fn parse_float(text: &str) -> f64 {
    if text.len() > 17 || text.contains(['e', 'E']) {
        return text.parse().unwrap_or(f64::NAN);
    }
    let mut result = 0.0;
    let mut factor = if text.starts_with('-') { -1.0 } else { 1.0 };
    let mut past_dot = false;
    for c in text.trim_start_matches(['-', '+']).bytes() {
        if c == b'.' {
            past_dot = true;
            continue;
        }
        result = result * 10.0 + (c as f64 - 48.0);
        if past_dot {
            factor *= 10.0;
        }
    }
    result / factor
}

fn write_vector(out: &mut Vec<u8>, raw: &[u8]) {
    out.push(b'[');
    for (index, bytes) in raw.as_chunks::<4>().0.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        let value = f32::from_le_bytes(*bytes);
        write_js_number(out, value as f64);
    }
    out.push(b']');
}

/// Integers which cannot be represented by a JS number are converted to strings.
fn write_json_document(out: &mut Vec<u8>, raw: &[u8]) {
    // MariaDB can return any text from a column without a JSON_VALID check
    if serde_json::from_slice::<IgnoredAny>(raw).is_err() {
        return write_json_string(out, &String::from_utf8_lossy(raw));
    }
    let mut copied = 0;
    let mut index = 0;
    let mut is_string = false;
    while index < raw.len() {
        match raw[index] {
            b'\\' if is_string => index += 1,
            b'"' => is_string = !is_string,
            b'-' | b'0'..=b'9' if !is_string => {
                let is_number =
                    |c: &u8| matches!(c, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9');
                let length = raw[index..].iter().take_while(|x| is_number(x)).count();
                let number = &raw[index..index + length];
                if !is_safe_number(number) {
                    write_raw_json(out, &raw[copied..index]);
                    out.push(b'"');
                    out.extend_from_slice(number);
                    out.push(b'"');
                    copied = index + length;
                }
                index += length;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    write_raw_json(out, &raw[copied..]);
}

fn is_safe_number(text: &[u8]) -> bool {
    let digits = text.strip_prefix(b"-").unwrap_or(text);
    // numbers with a fraction or an exponent are not changed
    digits.len() < 16
        || !digits.iter().all(u8::is_ascii_digit)
        || ascii(digits)
            .parse::<u64>()
            .is_ok_and(|x| x <= MAX_SAFE_INTEGER)
}

/// Port of parseGeometryValue
struct GeometryParser<'a> {
    data: &'a [u8],
}

impl GeometryParser<'_> {
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (bytes, rest) = self.data.split_first_chunk::<N>()?;
        self.data = rest;
        Some(*bytes)
    }

    fn int(&mut self, is_little: bool) -> Option<usize> {
        let bytes = self.bytes()?;
        Some(if is_little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        } as usize)
    }

    fn float(&mut self, is_little: bool) -> Option<Value> {
        let bytes = self.bytes()?;
        let value = if is_little {
            f64::from_le_bytes(bytes)
        } else {
            f64::from_be_bytes(bytes)
        };
        let mut text = vec![];
        write_js_number(&mut text, value);
        serde_json::from_slice(&text).ok()
    }

    fn point(&mut self, is_little: bool) -> Option<Value> {
        let x = self.float(is_little)?;
        let y = self.float(is_little)?;
        Some(json!({ "x": x, "y": y }))
    }

    fn list(
        &mut self,
        is_little: bool,
        item_size: usize,
        mut item: impl FnMut(&mut Self) -> Option<Value>,
    ) -> Option<Value> {
        let count = self.int(is_little)?;
        if count > self.data.len() / item_size {
            return None;
        }
        let mut res = vec![];
        for _ in 0..count {
            res.push(item(self)?);
        }
        Some(Value::Array(res))
    }

    fn geometry(&mut self) -> Option<Value> {
        let is_little = self.bytes::<1>()?[0] != 0;
        match self.int(is_little)? {
            1 => self.point(is_little),
            2 => self.list(is_little, 16, |x| x.point(is_little)),
            3 => self.list(is_little, 4, |x| {
                x.list(is_little, 16, |x| x.point(is_little))
            }),
            4..=7 => self.list(is_little, 9, |x| Some(x.parse())),
            _ => None,
        }
    }

    fn parse(&mut self) -> Value {
        self.geometry().unwrap_or(Value::Null)
    }
}

/// Port of extractColumns, keys of rows are serialized only once.
pub struct RowWriter {
    pub columns: Value,
    keys: Vec<Vec<u8>>,
}

impl RowWriter {
    pub fn new(fields: &[Field]) -> RowWriter {
        let names: Vec<(&str, &str)> = fields
            .iter()
            .map(|x| (x.name.as_str(), x.org_table.as_str()))
            .collect();
        let names = make_unique_names(&names);
        let columns = fields
            .iter()
            .zip(&names)
            .map(|(field, name)| {
                let mut column = Map::new();
                column.insert("columnName".into(), json!(name));
                column.insert("pureName".into(), json!(field.org_table));
                for (key, value) in [
                    ("tableName", &field.org_table),
                    ("tableSchema", &field.schema),
                    ("sourceColumnName", &field.org_name),
                ] {
                    if !value.is_empty() {
                        column.insert(key.into(), json!(value));
                    }
                }
                let is_primary_key = field.flags & PRIMARY_KEY_FLAG != 0;
                column.insert("isPrimaryKey".into(), json!(is_primary_key));
                Value::Object(column)
            })
            .collect();
        RowWriter {
            columns: Value::Array(columns),
            keys: json_keys(&names),
        }
    }

    pub fn write(&self, out: &mut Vec<u8>, fields: &[Field], row: &[u8]) {
        let mut reader = Reader::new(row);
        out.push(b'{');
        for (field, key) in fields.iter().zip(&self.keys) {
            out.extend_from_slice(key);
            match reader.value() {
                Some(raw) => write_value(out, field, raw),
                None => out.extend_from_slice(b"null"),
            }
        }
        out.push(b'}');
    }
}

pub struct MysqlRow<'a> {
    pub writer: &'a RowWriter,
    pub fields: &'a [Field],
    pub row: &'a [u8],
}

impl Row for MysqlRow<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        self.writer.write(out, self.fields, self.row);
    }
}

/// Collects the first result, procedures can return more of them.
#[derive(Default)]
struct JsonCollector {
    writer: Option<RowWriter>,
    rows: Vec<u8>,
    is_finished: bool,
}

impl QueryHandler for JsonCollector {
    fn fields(&mut self, fields: &[Field]) {
        if self.writer.is_some() {
            self.is_finished = true;
            return;
        }
        self.writer = Some(RowWriter::new(fields));
    }

    fn row(&mut self, fields: &[Field], row: &[u8]) {
        let Some(writer) = self.writer.as_ref().filter(|_| !self.is_finished) else {
            return;
        };
        self.rows
            .push(if self.rows.is_empty() { b'[' } else { b',' });
        writer.write(&mut self.rows, fields, row);
    }
}

/// Rows and columns are null when the statement doesn't return any result.
pub fn query_json(
    client: &mut Client,
    sql: &str,
    timeout: Option<std::time::Duration>,
) -> Result<JsonResult, DbError> {
    let mut collector = JsonCollector::default();
    client.query(sql, timeout, &mut collector)?;
    let Some(writer) = collector.writer else {
        return Ok(JsonResult {
            rows: b"null".to_vec(),
            columns: Value::Null,
        });
    };
    let mut rows = collector.rows;
    if rows.is_empty() {
        rows.push(b'[');
    }
    rows.push(b']');
    Ok(JsonResult {
        rows,
        columns: writer.columns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(write: impl Fn(&mut Vec<u8>)) -> String {
        let mut out = vec![];
        write(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn json_documents() {
        let convert = |json: &str| text(|out| write_json_document(out, json.as_bytes()));
        assert_eq!(
            convert(r#"{"a": 9007199254740993, "b": [-12345678901234567890, 1.5]}"#),
            r#"{"a": "9007199254740993", "b": ["-12345678901234567890", 1.5]}"#
        );
        assert_eq!(
            convert(r#"["x\"12345678901234567890", 9007199254740991, 1e30]"#),
            r#"["x\"12345678901234567890", 9007199254740991, 1e30]"#
        );
        assert_eq!(convert("[1,\n2]"), "[1, 2]");
        assert_eq!(convert("not json"), r#""not json""#);
    }

    #[test]
    fn geometry() {
        let parse = |data: &[u8]| GeometryParser { data }.parse();
        let mut point = vec![1, 1, 0, 0, 0];
        point.extend_from_slice(&1.5f64.to_le_bytes());
        point.extend_from_slice(&(-2f64).to_le_bytes());
        assert_eq!(parse(&point).to_string(), r#"{"x":1.5,"y":-2}"#);
        let mut collection = vec![1, 7, 0, 0, 0, 1, 0, 0, 0];
        collection.extend_from_slice(&point);
        assert_eq!(parse(&collection).to_string(), r#"[{"x":1.5,"y":-2}]"#);
        assert_eq!(parse(&point[..10]), Value::Null);
        assert_eq!(parse(&[1, 2, 0, 0, 0, 255, 255, 255, 255]), Value::Null);
    }

    #[test]
    fn floats() {
        assert_eq!(parse_float("-0"), 0.0);
        assert_eq!(parse_float("1.25"), 1.25);
        assert_eq!(parse_float("-1.5e-7"), -1.5e-7);
        assert_eq!(parse_float("1.7976931348623157e308"), f64::MAX);
    }
}
