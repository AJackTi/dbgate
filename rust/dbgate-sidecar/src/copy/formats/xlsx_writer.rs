//! Rows of a sheet in XLSX file. The rest of the file is created by the `xlsx` library in the parent process, after all
//! sheets are finished. The target is a temporary file, so copying can be refused at any time.

use std::collections::hash_map::{Entry, HashMap};
use std::fs::File;
use std::io::{BufWriter, Write};

use crc32fast::Hasher;
use serde_json::{json, Map, Value};

use super::{is_js_space, unsupported};
use crate::copy::json::{
    get_property, string_token, template_text, unescape, value_text, Fields, UNDEFINED,
};
use crate::copy::writers::{WriteResult, Writer};
use crate::copy::{CopyError, Parent};
use crate::mssql::js_values::date_number;
use crate::rows::{write_js_number, DATE_MARK, OBJECT_MARK};

const MAX_ROWS: u64 = 1_048_576;
const MAX_COLUMNS: usize = 16_384;
/// Number of UTF-16 units
const MAX_TEXT_LENGTH: usize = 32767;
/// ZIP file has 32-bit sizes.
const MAX_SIZE: u64 = 0xe000_0000;
/// Bigger numbers would lose digits in Excel.
const MAX_SAFE_BIGINT: u64 = 999_999_999_999_999;

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
/// Length of intervals and their count in one request. The offset is looked up in shorter intervals, when it is changed
/// inside of the longer one.
const OFFSET_LEVELS: [(i64, i64); 2] = [(DAY, 400), (15 * MINUTE, 96)];

/// Converts dates to numbers in the same way as the `xlsx` library, it depends on the time zone of the JS engine. This
/// process can have other data about time zones, eg. on Windows.
#[derive(Default)]
struct DateConverter {
    epoch: Option<i64>,
    /// Offsets in minutes at the bounds of intervals, by the level and the index of the request
    offsets: HashMap<(usize, i64), Vec<i64>>,
}

impl DateConverter {
    fn offset(&mut self, parent: &mut Parent, time: i64) -> Result<i64, CopyError> {
        let mut request = |times: &[i64]| -> Result<Vec<i64>, CopyError> {
            let locals = parent.convert_locals(times)?;
            Ok(locals.iter().map(|x| x.offset_minutes.into()).collect())
        };
        for (level, (length, count)) in OFFSET_LEVELS.into_iter().enumerate() {
            let interval = time.div_euclid(length);
            let block = interval.div_euclid(count);
            let offsets = match self.offsets.entry((level, block)) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let bounds = (0..=count).map(|x| (block * count + x) * length);
                    entry.insert(request(&bounds.collect::<Vec<i64>>())?)
                }
            };
            let index = interval.rem_euclid(count) as usize;
            if offsets[index] == offsets[index + 1] {
                return Ok(offsets[index]);
            }
        }
        Ok(request(&[time])?[0])
    }

    /// Port of `datenum`
    fn convert(&mut self, parent: &mut Parent, token: &[u8]) -> Result<Cell, CopyError> {
        let time =
            date_number(token).ok_or_else(|| unsupported("invalid date in XLSX cell"))? as i64;
        let epoch = match self.epoch {
            Some(epoch) => epoch,
            None => *self.epoch.insert(parent.excel_epoch()?),
        };
        let offset = self.offset(parent, time)?;
        let mut text = vec![];
        write_js_number(
            &mut text,
            (time + offset * MINUTE - epoch) as f64 / DAY as f64,
        );
        Ok(Cell::Date(text))
    }
}

pub struct XlsxWriter<'a> {
    file: BufWriter<File>,
    parent: &'a mut Parent,
    /// JSON tokens of column names with column references, eg. AB
    columns: Vec<(Vec<u8>, String)>,
    fields: Fields,
    row_count: u64,
    /// Number of rows up to the last one with a value
    used_rows: u64,
    size: u64,
    hasher: Hasher,
    cells: Vec<u8>,
    line: Vec<u8>,
    checksum: u32,
    dates: DateConverter,
}

fn column_reference(index: usize) -> String {
    let mut rest = index + 1;
    let mut res = vec![];
    while rest > 0 {
        rest -= 1;
        res.insert(0, b'A' + (rest % 26) as u8);
        rest /= 26;
    }
    String::from_utf8_lossy(&res).into_owned()
}

/// Port of `escapexml`
fn escape(text: &str) -> Vec<u8> {
    let mut res = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'&' => res.extend_from_slice(b"&amp;"),
            b'<' => res.extend_from_slice(b"&lt;"),
            b'>' => res.extend_from_slice(b"&gt;"),
            b'\'' => res.extend_from_slice(b"&apos;"),
            b'"' => res.extend_from_slice(b"&quot;"),
            b'\t' | b'\n' => res.push(byte),
            0..=0x1f => res.extend_from_slice(format!("_x{byte:04x}_").as_bytes()),
            _ => res.push(byte),
        }
    }
    res
}

/// Values in `t` attribute
#[derive(Debug, PartialEq)]
enum Cell {
    /// The cell doesn't exist and it doesn't extend the range
    Missing,
    Null,
    Number(String),
    Date(Vec<u8>),
    Boolean(bool),
    Text(String),
}

fn cell(token: &[u8]) -> Result<Cell, CopyError> {
    let text = || template_text(Some(token));
    Ok(match token[0] {
        b'"' => Cell::Text(text()),
        b'n' => Cell::Null,
        b't' => Cell::Boolean(true),
        b'f' => Cell::Boolean(false),
        b'{' => return object_cell(token),
        b'[' | OBJECT_MARK => Cell::Text(value_text(token).into_owned()),
        _ if token == UNDEFINED => Cell::Missing,
        _ => Cell::Number(text()),
    })
}

fn object_cell(token: &[u8]) -> Result<Cell, CopyError> {
    if let Some(value) = get_property(token, "$decimal") {
        return scalar_cell(value);
    }
    if let Some(value) = get_property(token, "$bigint") {
        let digits = Some(value).filter(|x| x[0] == b'"').map(unescape);
        let digits = digits.filter(|x| {
            let digits = x.strip_prefix('-').unwrap_or(x);
            !digits.is_empty() && digits.bytes().all(|x| x.is_ascii_digit())
        });
        let Some(digits) = digits else {
            return Err(unsupported("unexpected $bigint"));
        };
        return Ok(match digits.parse::<i64>() {
            Ok(number) if number.unsigned_abs() <= MAX_SAFE_BIGINT => {
                Cell::Number(number.to_string())
            }
            _ => Cell::Text(digits.into_owned()),
        });
    }
    let encoded = get_property(token, "$binary").filter(|x| x[0] == b'{');
    if let Some(value) = encoded.and_then(|x| get_property(x, "base64")) {
        return scalar_cell(value);
    }
    Ok(Cell::Text(value_text(token).into_owned()))
}

/// Value from `$decimal` or `$binary`, which is always a string from databases
fn scalar_cell(token: &[u8]) -> Result<Cell, CopyError> {
    match token[0] {
        b'"' => cell(token),
        _ => Err(unsupported("unexpected value of an object")),
    }
}

impl<'a> XlsxWriter<'a> {
    pub fn new(file: BufWriter<File>, parent: &'a mut Parent) -> XlsxWriter<'a> {
        XlsxWriter {
            file,
            parent,
            columns: vec![],
            fields: Fields::default(),
            row_count: 0,
            used_rows: 0,
            size: 0,
            hasher: Hasher::new(),
            cells: vec![],
            line: vec![],
            checksum: 0,
            dates: DateConverter::default(),
        }
    }

    /// Adds a cell to `cells`.
    fn write_cell(&mut self, column: usize, value: Cell) -> WriteResult {
        let (content, kind) = match value {
            Cell::Missing | Cell::Null => return Ok(()),
            Cell::Number(text) => (text.into_bytes(), ""),
            // the only format besides the general one
            Cell::Date(text) => (text, " s=\"1\""),
            Cell::Boolean(value) => (vec![b'0' + u8::from(value)], " t=\"b\""),
            Cell::Text(text) => {
                if text.len() > MAX_TEXT_LENGTH && text.encode_utf16().count() > MAX_TEXT_LENGTH {
                    return Err(unsupported("too long text in XLSX cell"));
                }
                (escape(&text), " t=\"str\"")
            }
        };
        let has_line_feed = content.contains(&b'\n');
        let is_preserved = has_line_feed || {
            let text = String::from_utf8_lossy(&content);
            text.starts_with(is_js_space) || text.ends_with(is_js_space)
        };
        const PRESERVE: &str = " xml:space=\"preserve\"";
        write!(
            self.cells,
            "<c r=\"{}{}\"{kind}{}><v{}>",
            self.columns[column].1,
            self.row_count,
            if has_line_feed { PRESERVE } else { "" },
            if is_preserved { PRESERVE } else { "" },
        )?;
        self.cells.extend_from_slice(&content);
        self.cells.extend_from_slice(b"</v></c>");
        Ok(())
    }

    fn write_values(&mut self, values: Vec<Cell>) -> WriteResult {
        self.row_count += 1;
        if self.row_count > MAX_ROWS {
            return Err(unsupported("too many rows for XLSX"));
        }
        if values.iter().any(|x| *x != Cell::Missing) {
            self.used_rows = self.row_count;
        }
        if values
            .iter()
            .all(|x| matches!(x, Cell::Missing | Cell::Null))
        {
            return Ok(());
        }
        self.cells.clear();
        for (index, value) in values.into_iter().enumerate() {
            self.write_cell(index, value)?;
        }
        self.line.clear();
        let preserve = match self.cells.contains(&b'\n') {
            true => " xml:space=\"preserve\"",
            false => "",
        };
        write!(self.line, "<row r=\"{}\"{preserve}>", self.row_count)?;
        self.line.append(&mut self.cells);
        self.line.extend_from_slice(b"</row>");
        self.hasher.update(&self.line);
        self.size += self.line.len() as u64;
        if self.size > MAX_SIZE {
            return Err(unsupported("too much data for XLSX"));
        }
        Ok(self.file.write_all(&self.line)?)
    }
}

impl Writer for XlsxWriter<'_> {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        if !self.columns.is_empty() {
            // it is an ordinary row in JS
            let row = Value::Object(header.clone()).to_string();
            let mut normalized = vec![];
            crate::copy::json::normalize(&mut normalized, row.as_bytes())
                .map_err(|_| unsupported("unexpected header"))?;
            return self.row(&normalized);
        }
        let columns = header.get("columns").and_then(Value::as_array);
        let names: Option<Vec<&str>> =
            columns.and_then(|x| x.iter().map(|x| x["columnName"].as_str()).collect());
        let names = names.filter(|x| (1..=MAX_COLUMNS).contains(&x.len()));
        let names = names.ok_or_else(|| unsupported("columns for XLSX"))?;
        let columns = names.iter().enumerate();
        self.columns = columns
            .map(|(index, name)| (string_token(name), column_reference(index)))
            .collect();
        self.write_values(names.iter().map(|x| Cell::Text(x.to_string())).collect())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        self.fields.read(row);
        let columns = self.columns.iter().enumerate();
        let values = columns.map(|(index, column)| {
            let value = self.fields.get(row, &column.0, index);
            match value.unwrap_or(UNDEFINED) {
                date @ [DATE_MARK, ..] => self.dates.convert(self.parent, date),
                value => cell(value),
            }
        });
        let values = values.collect::<Result<_, _>>()?;
        self.write_values(values)
    }

    fn requires_columns(&self) -> bool {
        true
    }

    fn finish(&mut self) -> WriteResult {
        if self.columns.is_empty() {
            return Err(unsupported("no columns for XLSX"));
        }
        self.file.flush()?;
        let sheet = json!({ "rows": self.used_rows, "columns": self.columns.len() });
        // parts of the XML file before and after rows
        let reply = self.parent.prepare(&sheet)?;
        let mut hasher = Hasher::new();
        hasher.update(reply["head"].as_str().unwrap_or_default().as_bytes());
        hasher.combine(&self.hasher);
        hasher.update(reply["tail"].as_str().unwrap_or_default().as_bytes());
        self.checksum = hasher.finalize();
        Ok(())
    }

    fn result(&self) -> Option<Value> {
        Some(json!({
            "checksum": self.checksum,
            "size": self.size,
            "hasDates": self.dates.epoch.is_some(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references() {
        for (index, text) in [(0, "A"), (25, "Z"), (26, "AA"), (701, "ZZ"), (16383, "XFD")] {
            assert_eq!(column_reference(index), text);
        }
    }

    #[test]
    fn cells() {
        let bigint = |x: &str| cell(format!("{{\"$bigint\":\"{x}\"}}").as_bytes()).ok();
        assert_eq!(
            bigint("-999999999999999"),
            Some(Cell::Number("-999999999999999".into()))
        );
        assert_eq!(
            bigint("1000000000000000"),
            Some(Cell::Text("1000000000000000".into()))
        );
        assert_eq!(bigint(" 1"), None);
        assert!(cell(b"{\"$bigint\":5}").is_err());
        for text in ["{\"a\":1}", "{\"v\":1}", "[1]"] {
            assert_eq!(cell(text.as_bytes()).ok(), Some(Cell::Text(text.into())));
        }
    }

    #[test]
    fn escapes() {
        assert_eq!(
            escape("<\t\n\r\u{b}'é"),
            "&lt;\t\n_x000d__x000b_&apos;é".as_bytes()
        );
    }
}
