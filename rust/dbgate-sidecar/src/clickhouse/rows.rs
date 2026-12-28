//! Rows received as JSON arrays are converted to objects without parsing them into values.

use serde_json::{json, Value};

use super::client::LineHandler;
use crate::copy::json::{normalize, property_order, string_token, InvalidJson};
use crate::db::{DbError, ResultHandler, Row};
use crate::rows::{json_keys, write_js_number, write_json_string, MAX_SAFE_INTEGER};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Integer,
    Decimal,
    Other,
}

/// Numbers which can lose precision in JS
fn kind(mut data_type: &str) -> Kind {
    for prefix in ["LowCardinality(", "Nullable("] {
        data_type = data_type.strip_prefix(prefix).unwrap_or(data_type);
    }
    let integers = ["Int64", "Int128", "Int256"];
    if data_type.starts_with("Decimal") {
        Kind::Decimal
    } else if integers
        .iter()
        .any(|x| data_type.trim_start_matches('U').starts_with(x))
    {
        Kind::Integer
    } else {
        Kind::Other
    }
}

struct Column {
    /// Position in the received array
    index: usize,
    /// Including the separator
    key: Vec<u8>,
    kind: Kind,
}

/// Port of `_.zipObject`
struct RowFormat {
    columns: Vec<Column>,
    columns_json: Value,
    /// Number of received values
    value_count: usize,
    /// The only column cannot contain a text of an exception
    detects_exceptions: bool,
}

impl RowFormat {
    fn new(names: &[String], types: &[String]) -> RowFormat {
        let tokens: Vec<Vec<u8>> = names.iter().map(|x| string_token(x)).collect();
        let order = property_order(tokens.iter().map(Vec::as_slice));
        let ordered: Vec<String> = order.iter().map(|x| names[*x].clone()).collect();
        let columns = json_keys(&ordered)
            .into_iter()
            .zip(order)
            .map(|(key, index)| Column {
                index,
                key,
                kind: types.get(index).map_or(Kind::Other, |x| kind(x)),
            });
        let columns_json = names
            .iter()
            .zip(types)
            .map(|(name, data_type)| json!({ "columnName": name, "dataType": data_type }));
        const TEXT_TYPES: [&str; 6] = ["String", "Enum", "JSON", "Object", "Dynamic", "Variant"];
        let detects_exceptions = matches!(types, [x] if !TEXT_TYPES.iter().any(|y| x.contains(y)));
        RowFormat {
            value_count: names.len(),
            detects_exceptions,
            columns: columns.collect(),
            columns_json: columns_json.collect(),
        }
    }

    /// Fails when some value is not valid.
    fn write(&self, row: &ArrayRow, out: &mut Vec<u8>) -> Result<(), InvalidJson> {
        out.push(b'{');
        for column in &self.columns {
            out.extend_from_slice(&column.key);
            let value = row.value(column.index);
            if column.kind == Kind::Other || !write_exact_number(out, value, column.kind) {
                normalize(out, value)?;
            }
        }
        out.push(b'}');
        Ok(())
    }
}

/// Writes a number which would be changed by `JSON.parse`. The format is the same as for other databases.
fn write_exact_number(out: &mut Vec<u8>, token: &[u8], kind: Kind) -> bool {
    if token.len() <= 15 || token[0] == b'"' {
        return false;
    }
    let Some(text) = std::str::from_utf8(token).ok() else {
        return false;
    };
    let name = match kind {
        Kind::Integer => {
            let value = text.trim_start_matches('-').parse::<u64>();
            if value.is_ok_and(|x| x <= MAX_SAFE_INTEGER) {
                return false;
            }
            "$bigint"
        }
        _ => {
            let digits = text.bytes().filter(u8::is_ascii_digit);
            if digits.skip_while(|x| *x == b'0').count() <= 15 {
                return false;
            }
            let mut converted = vec![];
            write_js_number(&mut converted, text.parse().unwrap_or(f64::NAN));
            if converted == token {
                return false;
            }
            "$decimal"
        }
    };
    if !matches!(token[0], b'-' | b'0'..=b'9') {
        return false;
    }
    out.extend_from_slice(b"{\"");
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b"\":");
    write_json_string(out, text);
    out.push(b'}');
    true
}

/// Positions of items in a JSON array
#[derive(Default)]
struct ArrayRow {
    text: Vec<u8>,
    items: Vec<(usize, usize)>,
}

impl ArrayRow {
    /// Returns false when it is not a valid array.
    fn read(&mut self, line: &[u8]) -> bool {
        self.text.clear();
        // the same replacements as in JS
        match std::str::from_utf8(line) {
            Ok(_) => self.text.extend_from_slice(line),
            Err(_) => self
                .text
                .extend_from_slice(String::from_utf8_lossy(line).as_bytes()),
        }
        self.items.clear();
        self.split().is_some()
    }

    fn split(&mut self) -> Option<()> {
        let text = &self.text;
        let is_space = |x: &u8| matches!(x, b' ' | b'\t' | b'\r');
        let skip = |start: usize| start + text[start..].iter().take_while(|x| is_space(x)).count();
        let mut index = skip(0);
        if text.get(index) != Some(&b'[') {
            return None;
        }
        index = skip(index + 1);
        if text.get(index) == Some(&b']') {
            return (skip(index + 1) == text.len()).then_some(());
        }
        loop {
            let start = index;
            let mut depth = 0;
            loop {
                match *text.get(index)? {
                    b'"' => {
                        index += 1;
                        loop {
                            index += memchr::memchr2(b'"', b'\\', text.get(index..)?)?;
                            if text[index] == b'"' {
                                break;
                            }
                            index += 2;
                        }
                    }
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' if depth > 0 => depth -= 1,
                    b',' | b']' if depth == 0 => break,
                    _ => {}
                }
                index += 1;
            }
            self.items.push((start, index));
            if text[index] == b']' {
                return (skip(index + 1) == text.len()).then_some(());
            }
            index = skip(index + 1);
        }
    }

    /// Servers before 25.11 send an exception in the middle of a result as a row.
    fn is_exception(&self) -> bool {
        self.items.len() == 1 && {
            let value = self.value(0);
            value.starts_with(b"\"Code: ") && memchr::memmem::find(value, b"Exception: ").is_some()
        }
    }

    fn value(&self, index: usize) -> &[u8] {
        self.items
            .get(index)
            .map_or(b"null", |x| self.text[x.0..x.1].trim_ascii())
    }

    fn strings(&self) -> Option<Vec<String>> {
        serde_json::from_slice(&self.text).ok()
    }
}

struct FormattedRow<'a>(&'a [u8]);

impl Row for FormattedRow<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.0);
    }
}

/// Passes received lines to a handler of results.
pub struct RowReader<'a> {
    handler: &'a mut dyn ResultHandler,
    names: Option<Vec<String>>,
    format: Option<RowFormat>,
    row: ArrayRow,
    formatted: Vec<u8>,
}

impl<'a> RowReader<'a> {
    pub fn new(handler: &'a mut dyn ResultHandler) -> RowReader<'a> {
        RowReader {
            handler,
            names: None,
            format: None,
            row: ArrayRow::default(),
            formatted: vec![],
        }
    }
}

impl LineHandler for RowReader<'_> {
    fn line(&mut self, line: &[u8]) -> Result<bool, DbError> {
        if !self.row.read(line) {
            return Ok(false);
        }
        let Some(format) = &self.format else {
            let Some(texts) = self.row.strings() else {
                return Ok(false);
            };
            match self.names.take() {
                None => self.names = Some(texts),
                Some(names) => {
                    let format = RowFormat::new(&names, &texts);
                    self.handler.recordset(&format.columns_json, false);
                    self.format = Some(format);
                }
            }
            return Ok(true);
        };
        if self.row.items.len() != format.value_count
            || (format.detects_exceptions && self.row.is_exception())
        {
            return Ok(false);
        }
        self.formatted.clear();
        if format.write(&self.row, &mut self.formatted).is_err() {
            return Ok(false);
        }
        self.handler.row(&FormattedRow(&self.formatted));
        Ok(true)
    }

    fn idle(&mut self) {
        self.handler.idle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(types: &[&str], line: &str) -> Option<String> {
        let strings = |x: &[&str]| x.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let names: Vec<String> = (0..types.len()).map(|x| format!("c{x}")).collect();
        let format = RowFormat::new(&names, &strings(types));
        let mut row = ArrayRow::default();
        let mut out = vec![];
        if !row.read(line.as_bytes()) || row.items.len() != types.len() {
            return None;
        }
        format.write(&row, &mut out).ok()?;
        String::from_utf8(out).ok()
    }

    #[test]
    fn exact_numbers() {
        let number = |data_type: &str, token: &str| {
            let res = write(&[data_type], &format!("[{token}]")).unwrap();
            res["{\"c0\":".len()..res.len() - 1].to_string()
        };
        assert_eq!(number("Int64", "9007199254740991"), "9007199254740991");
        assert_eq!(
            number("Int64", "-9007199254740992"),
            r#"{"$bigint":"-9007199254740992"}"#
        );
        assert_eq!(
            number("LowCardinality(Nullable(UInt256))", "18446744073709551616"),
            r#"{"$bigint":"18446744073709551616"}"#
        );
        assert_eq!(number("Nullable(Int64)", "null"), "null");
        // sent as strings by older servers
        let text = "\"9007199254740993\"";
        assert_eq!(number("Int64", text), text);
        assert_eq!(
            number("Float64", "18446744073709551616"),
            "18446744073709552000"
        );
        assert_eq!(
            number("Decimal(38, 5)", "0.00000123456789"),
            "0.00000123456789"
        );
        assert_eq!(
            number("Decimal(38, 5)", "1234567890.12345"),
            "1234567890.12345"
        );
        assert_eq!(
            number("Decimal(38, 5)", "12345678901234567.8"),
            r#"{"$decimal":"12345678901234567.8"}"#
        );
    }

    #[test]
    fn arrays() {
        let types = ["String", "Array(UInt8)"];
        assert_eq!(
            write(&types, r#"["a,]\"\\", [1, {"b": ["]"]}]]"#).unwrap(),
            r#"{"c0":"a,]\"\\","c1":[1,{"b":["]"]}]}"#
        );
        for line in [
            "", "[1", "[1,2", "[1,2] x", "{}", "[\"a\\", "[1,]", "[1]", "[1,x]", "Code: 1",
        ] {
            assert_eq!(write(&types, line), None, "{line}");
        }
        assert_eq!(write(&[], "[]").unwrap(), "{}");
    }
}
