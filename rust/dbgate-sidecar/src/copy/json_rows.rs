//! Import into ClickHouse: rows are inserted as JSON lines, port of its createBulkInsertStream.

use serde_json::{json, Map, Value};

use super::json::{get_property, unescape, Fields, UNDEFINED};
use super::writers::{WriteResult, Writer, ROWS_PER_INSERT};
use super::Parent;
use crate::db::{DbError, Driver};

/// Limits of a bigger command. When its data are refused, it is split to the same commands as in the JS implementation.
const MAX_ROWS: usize = 500 * ROWS_PER_INSERT;
const MAX_SIZE: usize = 8 * 1024 * 1024;

/// Errors in data, they are found before anything is written: values which cannot be parsed or converted, NULL in
/// a column which is not nullable, violated constraint and too many partitions.
const DATA_ERRORS: &[&str] = &[
    "6", "26", "27", "32", "38", "41", "53", "69", "70", "72", "117", "130", "131", "252", "349",
    "376", "407", "441", "469", "675", "676", "691",
];

pub struct JsonRowsWriter<'a> {
    driver: Box<dyn Driver>,
    parent: &'a mut Parent,
    sql: String,
    /// JSON lines which were not inserted yet
    rows: Vec<u8>,
    row_ends: Vec<usize>,
    written_rows: u64,
    fields: Fields,
}

impl<'a> JsonRowsWriter<'a> {
    pub fn new(driver: Box<dyn Driver>, parent: &'a mut Parent) -> JsonRowsWriter<'a> {
        JsonRowsWriter {
            driver,
            parent,
            sql: String::new(),
            rows: vec![],
            row_ends: vec![],
            written_rows: 0,
            fields: Fields::default(),
        }
    }

    fn send(&mut self) -> WriteResult {
        if self.row_ends.is_empty() {
            return Ok(());
        }
        match self.driver.bulk_load(&self.sql, &self.rows) {
            Ok(()) => self.written_rows += self.row_ends.len() as u64,
            Err(err) if self.row_ends.len() > ROWS_PER_INSERT && is_data_error(&err) => {
                let mut start = 0;
                for ends in self.row_ends.chunks(ROWS_PER_INSERT) {
                    let end = ends[ends.len() - 1];
                    self.driver.bulk_load(&self.sql, &self.rows[start..end])?;
                    self.written_rows += ends.len() as u64;
                    start = end;
                }
            }
            Err(err) => return Err(err.into()),
        }
        self.rows.clear();
        self.row_ends.clear();
        Ok(())
    }
}

fn is_data_error(err: &DbError) -> bool {
    match err {
        DbError::Db(message) => message
            .get("code")
            .is_some_and(|x| DATA_ERRORS.contains(&x)),
        DbError::Connection(_) => false,
    }
}

/// Numbers from other databases, which are not exact in JS
fn number_text(value: &[u8]) -> Option<String> {
    if value.first() != Some(&b'{') {
        return None;
    }
    let token = get_property(value, "$bigint").or_else(|| get_property(value, "$decimal"))?;
    let text = (token[0] == b'"').then(|| unescape(token))?;
    let is_number = text.bytes().any(|x| x.is_ascii_digit())
        && text
            .bytes()
            .all(|x| x.is_ascii_digit() || matches!(x, b'-' | b'.'));
    is_number.then(|| text.into_owned())
}

impl Writer for JsonRowsWriter<'_> {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        let reply = self.parent.prepare(&json!(header))?;
        let table = reply["table"].as_str().unwrap_or_default();
        self.sql = format!("INSERT INTO {table} FORMAT JSONEachRow");
        Ok(())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        let is_copied = |x: &[u8]| memchr::memmem::find(row, x).is_none();
        if is_copied(b"{\"$") && is_copied(b":undefined") {
            self.rows.extend_from_slice(row);
        } else {
            self.fields.read(row);
            self.rows.push(b'{');
            let start = self.rows.len();
            // names of missing values are only in the header
            for (key, value) in self.fields.iter(row).filter(|x| x.1 != UNDEFINED) {
                if self.rows.len() > start {
                    self.rows.push(b',');
                }
                self.rows.extend_from_slice(key);
                self.rows.push(b':');
                match number_text(value) {
                    // the server accepts numbers in strings, but not for all types
                    Some(number) => self.rows.extend_from_slice(number.as_bytes()),
                    None => self.rows.extend_from_slice(value),
                }
            }
            self.rows.push(b'}');
        }
        self.rows.push(b'\n');
        self.row_ends.push(self.rows.len());
        let count = self.row_ends.len();
        if count.is_multiple_of(ROWS_PER_INSERT)
            && (count >= MAX_ROWS || self.rows.len() >= MAX_SIZE)
        {
            self.send()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> WriteResult {
        self.send()
    }

    fn written_rows(&self) -> u64 {
        self.written_rows
    }

    fn requires_columns(&self) -> bool {
        true
    }
}
