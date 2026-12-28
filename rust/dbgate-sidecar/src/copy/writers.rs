//! Targets of copied rows.

use std::fs::File;
use std::io::{BufWriter, Write};

use serde_json::{json, Map, Value};

use super::json::{
    get_property, parse_iso_date, string_token, template_text, unescape, Fields, UNDEFINED,
};
use super::sql::{write_value, OutputDialect};
use super::{is_stream_header, CopyError, Parent};
use crate::db::{DbError, Driver};
use crate::mssql::bulk::{BulkTable, JsConversions};
use crate::rows::{json_keys, DATE_MARK, OBJECT_MARK};
use crate::sqltree::{is_truthy, Dialect};

pub type WriteResult = Result<(), CopyError>;

const FILE_BUFFER_SIZE: usize = 256 * 1024;
/// Rows used for finding columns, when they are not in the header
const INFER_STRUCTURE_ROWS: usize = 100;
/// Rows inserted at once by the JS implementation
pub const ROWS_PER_INSERT: usize = 101;
/// Limits of a bigger statement, which is used if it has the same result. When it fails, it is split to the same
/// statements as in the JS implementation.
const MAX_ROWS_PER_INSERT: usize = 20 * ROWS_PER_INSERT;
const MAX_INSERT_SIZE: usize = 900_000;

pub trait Writer {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult;
    fn row(&mut self, row: &[u8]) -> WriteResult;
    fn finish(&mut self) -> WriteResult;
    /// Only for tables
    fn written_rows(&self) -> u64 {
        0
    }
    /// Values missing in the source are omitted.
    fn omits_undefined(&self) -> bool {
        false
    }
    /// Stream always starts with a header containing columns.
    fn requires_columns(&self) -> bool {
        false
    }
    /// Sent to the parent process after finishing.
    fn result(&self) -> Option<Value> {
        None
    }
}

pub fn open_file(name: &str) -> Result<BufWriter<File>, CopyError> {
    Ok(BufWriter::with_capacity(
        FILE_BUFFER_SIZE,
        File::create(name)?,
    ))
}

pub struct JsonLinesWriter {
    pub file: BufWriter<File>,
    pub has_header: bool,
    pub is_first: bool,
}

impl Writer for JsonLinesWriter {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        let flag = |name: &str| header.get(name).is_some_and(is_truthy);
        let is_first = std::mem::take(&mut self.is_first);
        let is_dynamic = flag("__isDynamicStructure") && !flag("__keepDynamicStreamHeader");
        if is_first && (!self.has_header || is_dynamic) {
            return Ok(());
        }
        // numbers are written in the JS format
        let mut line = vec![];
        super::json::normalize(&mut line, json!(header).to_string().as_bytes())
            .map_err(|_| CopyError::text("DBGM-00000 Unexpected format of a header"))?;
        self.row(&line)
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        self.is_first = false;
        self.file.write_all(row)?;
        self.file.write_all(b"\n")?;
        Ok(())
    }

    fn finish(&mut self) -> WriteResult {
        Ok(self.file.flush()?)
    }

    fn omits_undefined(&self) -> bool {
        true
    }
}

pub struct JsonWriter {
    file: BufWriter<File>,
    is_object: bool,
    key_field: String,
    /// Property containing the whole result
    root: Option<String>,
    has_rows: bool,
    fields: Fields,
}

impl JsonWriter {
    pub fn new(file: BufWriter<File>, options: &Value) -> JsonWriter {
        let text = |name: &str| options[name].as_str().filter(|x| !x.is_empty());
        JsonWriter {
            file,
            is_object: options["jsonStyle"] == "object",
            key_field: text("keyField").unwrap_or("_key").to_string(),
            root: text("rootField").map(str::to_string),
            has_rows: false,
            fields: Fields::default(),
        }
    }

    fn start(&mut self) -> WriteResult {
        if let Some(root) = &self.root {
            write!(self.file, "{{\"{root}\": ")?;
        }
        self.file
            .write_all(if self.is_object { b"{" } else { b"[" })?;
        Ok(())
    }
}

impl Writer for JsonWriter {
    fn header(&mut self, _header: &Map<String, Value>) -> WriteResult {
        Ok(())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        if self.has_rows {
            self.file.write_all(b",\n")?;
        } else {
            self.start()?;
            self.file.write_all(b"\n")?;
            self.has_rows = true;
        }
        if !self.is_object {
            return Ok(self.file.write_all(row)?);
        }
        self.fields.read(row);
        let key_name = string_token(&self.key_field);
        let key = self.fields.get(row, &key_name, 0);
        let first = || self.fields.iter(row).next().map(|x| x.1);
        let key = key.filter(|x| *x != b"null").or_else(first);
        write!(self.file, "\"{}\": {{", template_text(key))?;
        let mut is_first = true;
        for (name, value) in self.fields.iter(row).filter(|x| x.0 != key_name) {
            if !std::mem::take(&mut is_first) {
                self.file.write_all(b",")?;
            }
            self.file.write_all(name)?;
            self.file.write_all(b":")?;
            self.file.write_all(match value[0] {
                b'N' | b'I' => b"null",
                b'-' if value.ends_with(b"y") => b"null",
                OBJECT_MARK | DATE_MARK => &value[1..],
                _ => value,
            })?;
        }
        Ok(self.file.write_all(b"}")?)
    }

    fn finish(&mut self) -> WriteResult {
        if self.has_rows {
            self.file.write_all(b"\n")?;
        } else {
            self.start()?;
        }
        self.file
            .write_all(if self.is_object { b"}" } else { b"]" })?;
        if self.root.is_some() {
            self.file.write_all(b"}")?;
        }
        self.file.write_all(b"\n")?;
        Ok(self.file.flush()?)
    }

    fn omits_undefined(&self) -> bool {
        true
    }
}

/// Script with INSERT commands
pub struct SqlWriter<'a> {
    pub file: BufWriter<File>,
    pub parent: &'a mut Parent,
    pub header: Value,
    pub target: Option<SqlTarget>,
    pub fields: Fields,
    pub line: Vec<u8>,
}

pub struct SqlTarget {
    dialect: OutputDialect,
    table: String,
}

fn quote_identifier(dialect: OutputDialect, name: &str) -> String {
    dialect.map_or_else(|| name.to_string(), |x| x.quote_identifier(name))
}

impl Writer for SqlWriter<'_> {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        let mut header = header.clone();
        header.shift_remove("columns");
        self.header = Value::Object(header);
        Ok(())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        if self.target.is_none() {
            // table name and driver depend on the header
            let reply = self.parent.prepare(&self.header)?;
            self.target = Some(SqlTarget {
                dialect: match reply["dialect"].as_str().unwrap_or_default() {
                    "postgres" => Some(Dialect::Postgres),
                    "mysql" => Some(Dialect::Mysql),
                    "sqlite" => Some(Dialect::Sqlite),
                    "mssql" => Some(Dialect::Mssql),
                    "oracle" => Some(Dialect::Oracle),
                    "clickhouse" => Some(Dialect::Clickhouse),
                    _ => None,
                },
                table: reply["table"].as_str().unwrap_or_default().to_string(),
            });
        }
        let Some(SqlTarget { dialect, table }) = &self.target else {
            return Ok(());
        };
        self.fields.read(row);
        self.line.clear();
        write!(self.line, "INSERT INTO {table} (")?;
        for (index, (key, _)) in self.fields.iter(row).enumerate() {
            if index > 0 {
                self.line.extend_from_slice(b", ");
            }
            let name = quote_identifier(*dialect, &unescape(key));
            self.line.extend_from_slice(name.as_bytes());
        }
        self.line.extend_from_slice(b") VALUES (");
        for (index, (_, value)) in self.fields.iter(row).enumerate() {
            if index > 0 {
                self.line.extend_from_slice(b", ");
            }
            write_value(&mut self.line, *dialect, value, false).map_err(|x| CopyError::text(&x))?;
        }
        self.line.extend_from_slice(b");\n");
        Ok(self.file.write_all(&self.line)?)
    }

    fn finish(&mut self) -> WriteResult {
        Ok(self.file.flush()?)
    }
}

pub struct CsvWriter {
    file: BufWriter<File>,
    has_header: bool,
    delimiter: u8,
    record_delimiter: Option<String>,
    is_quoted: bool,
    booleans: [&'static [u8]; 2],
    /// JSON tokens of column names
    columns: Option<Vec<Vec<u8>>>,
    /// Rows waiting until columns are known
    cached_rows: Vec<Vec<u8>>,
    fields: Fields,
    line: Vec<u8>,
}

impl CsvWriter {
    pub fn new(mut file: BufWriter<File>, options: &Value) -> Result<CsvWriter, CopyError> {
        file.write_all(options["prefix"].as_str().unwrap_or_default().as_bytes())?;
        let text = |name: &str| options[name].as_str().filter(|x| !x.is_empty());
        Ok(CsvWriter {
            file,
            has_header: options["header"] == json!(true),
            delimiter: text("delimiter").map_or(b',', |x| x.as_bytes()[0]),
            record_delimiter: text("recordDelimiter").map(str::to_string),
            is_quoted: options["quoted"] == json!(true),
            booleans: match text("booleanFormat") {
                Some("1_0") => [b"0", b"1"],
                Some("true_false_upper") => [b"FALSE", b"TRUE"],
                _ => [b"false", b"true"],
            },
            columns: None,
            cached_rows: vec![],
            fields: Fields::default(),
            line: vec![],
        })
    }

    fn set_columns(&mut self, columns: Vec<Vec<u8>>) -> WriteResult {
        if self.has_header {
            self.line.clear();
            for (index, column) in columns.iter().enumerate() {
                if index > 0 {
                    self.line.push(self.delimiter);
                }
                self.write_text(unescape(column).as_bytes());
            }
            self.finish_line()?;
        }
        self.columns = Some(columns);
        Ok(())
    }

    fn infer_columns(&mut self) -> WriteResult {
        let rows = std::mem::take(&mut self.cached_rows);
        let mut names: Vec<&[u8]> = vec![];
        for row in &rows {
            self.fields.read(row);
            names.extend(self.fields.iter(row).map(|x| x.0));
        }
        // position of a repeated name is the first one
        let mut unique = std::collections::HashSet::new();
        names.retain(|x| unique.insert(*x));
        let order = super::json::property_order(names.iter().copied());
        self.set_columns(order.iter().map(|x| names[*x].to_vec()).collect())?;
        rows.iter().try_for_each(|x| self.row(x))
    }

    fn finish_line(&mut self) -> WriteResult {
        self.line
            .extend_from_slice(self.record_delimiter.as_deref().unwrap_or("\n").as_bytes());
        Ok(self.file.write_all(&self.line)?)
    }

    /// All line breaks are quoted only when the delimiter of records is not set.
    fn needs_quotes(&self, text: &[u8]) -> bool {
        let contains_record_delimiter = match &self.record_delimiter {
            Some(x) => text.windows(x.len()).any(|y| y == x.as_bytes()),
            None => text.iter().any(|x| matches!(*x, b'\n' | b'\r')),
        };
        contains_record_delimiter || text.iter().any(|x| *x == b'"' || *x == self.delimiter)
    }

    fn write_text(&mut self, text: &[u8]) {
        if text.is_empty() {
            return;
        }
        let delimiter = self.delimiter;
        let is_special = |x: &u8| matches!(*x, b'"' | b'\n' | b'\r') || *x == delimiter;
        let has_special = text.iter().any(is_special);
        if !self.is_quoted && !(has_special && self.needs_quotes(text)) {
            self.line.extend_from_slice(text);
            return;
        }
        self.line.push(b'"');
        for &byte in text {
            if byte == b'"' {
                self.line.push(b'"');
            }
            self.line.push(byte);
        }
        self.line.push(b'"');
    }

    fn write_token(&mut self, token: &[u8]) {
        match token[0] {
            b'"' => self.write_text(unescape(token).as_bytes()),
            b'n' | b'u' => {}
            b't' => self.write_text(self.booleans[1]),
            b'f' => self.write_text(self.booleans[0]),
            _ => self.write_text(token),
        }
    }

    fn write_value(&mut self, token: &[u8]) {
        if let Some(object) = token.strip_prefix(&[OBJECT_MARK]) {
            return self.write_text(object);
        }
        if let Some(date) = token.strip_prefix(&[DATE_MARK]) {
            // dates are written as numbers
            let time = parse_iso_date(&unescape(date)).unwrap_or(0);
            return self.write_text(time.to_string().as_bytes());
        }
        if token[0] != b'{' {
            return self.write_token(token);
        }
        let inner = get_property(token, "$decimal")
            .or_else(|| get_property(token, "$bigint"))
            .or_else(|| {
                get_property(token, "$binary")
                    .and_then(|x| get_property(x, "base64"))
                    .filter(|x| *x != b"\"\"" && *x != b"null")
            });
        match inner {
            // boolean is not converted to the selected format
            Some(b"true") => self.write_text(b"1"),
            Some(b"false") => {}
            Some(inner) => self.write_token(inner),
            None => self.write_text(token),
        }
    }
}

impl Writer for CsvWriter {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        let columns = header.get("columns").and_then(Value::as_array);
        let Some(columns) = columns.filter(|x| !x.is_empty()) else {
            return Ok(());
        };
        let name = |x: &Value| string_token(x["columnName"].as_str().unwrap_or_default());
        self.set_columns(columns.iter().map(name).collect())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        let Some(columns) = self.columns.take() else {
            if is_stream_header(row) {
                let header = serde_json::from_slice(row);
                return self.header(&header.map_err(|x| CopyError::text(&x.to_string()))?);
            }
            self.cached_rows.push(row.to_vec());
            if self.cached_rows.len() == INFER_STRUCTURE_ROWS {
                self.infer_columns()?;
            }
            return Ok(());
        };
        self.line.clear();
        let mut fields = std::mem::take(&mut self.fields);
        fields.read(row);
        for (index, column) in columns.iter().enumerate() {
            if index > 0 {
                self.line.push(self.delimiter);
            }
            if let Some(value) = fields.get(row, column, index) {
                self.write_value(value);
            }
        }
        self.fields = fields;
        self.columns = Some(columns);
        self.finish_line()
    }

    fn finish(&mut self) -> WriteResult {
        // columns could be known since then from a header in the middle of the file
        if !self.cached_rows.is_empty() {
            self.infer_columns()?;
        }
        Ok(self.file.flush()?)
    }
}

/// Table is prepared by the parent process, which gets the header.
pub struct TableWriter<'a> {
    driver: Box<dyn Driver>,
    parent: &'a mut Parent,
    /// JSON tokens of column names, flag is set for dates
    columns: Vec<(Vec<u8>, bool)>,
    /// Start of INSERT command
    prefix: Vec<u8>,
    max_rows: usize,
    /// Command with rows, which were not inserted yet
    sql: Vec<u8>,
    row_ends: Vec<usize>,
    written_rows: u64,
    fields: Fields,
}

impl<'a> TableWriter<'a> {
    pub fn new(driver: Box<dyn Driver>, parent: &'a mut Parent) -> TableWriter<'a> {
        TableWriter {
            driver,
            parent,
            columns: vec![],
            prefix: vec![],
            max_rows: ROWS_PER_INSERT,
            sql: vec![],
            row_ends: vec![],
            written_rows: 0,
            fields: Fields::default(),
        }
    }

    fn execute(driver: &mut dyn Driver, sql: &mut Vec<u8>) -> Result<(), DbError> {
        sql.push(b';');
        let res = match std::str::from_utf8(sql) {
            Ok(text) => driver.execute(text),
            Err(err) => Err(DbError::from_text(&err.to_string())),
        };
        sql.pop();
        res
    }

    /// Big statement is run in a transaction if its failure could leave some rows in the table.
    fn execute_big(&mut self) -> Result<(), DbError> {
        if self.driver.dialect() != Dialect::Sqlite {
            return Self::execute(self.driver.as_mut(), &mut self.sql);
        }
        self.driver.execute("BEGIN")?;
        let res = Self::execute(self.driver.as_mut(), &mut self.sql)
            .and_then(|()| self.driver.execute("COMMIT"));
        if res.is_err() {
            // the transaction could be already rolled back
            let _ = self.driver.execute("ROLLBACK");
        }
        res
    }

    fn send(&mut self) -> WriteResult {
        if self.row_ends.is_empty() {
            return Ok(());
        }
        if self.row_ends.len() <= ROWS_PER_INSERT {
            Self::execute(self.driver.as_mut(), &mut self.sql)?;
            self.written_rows += self.row_ends.len() as u64;
        } else {
            match self.execute_big() {
                Ok(()) => self.written_rows += self.row_ends.len() as u64,
                Err(DbError::Db(_)) => self.send_by_parts()?,
                Err(err) => return Err(err.into()),
            }
        }
        self.row_ends.clear();
        self.sql.clear();
        Ok(())
    }

    /// Leaves the same rows in the table before the error as the JS implementation.
    fn send_by_parts(&mut self) -> WriteResult {
        let mut start = self.prefix.len();
        for ends in self.row_ends.chunks(ROWS_PER_INSERT) {
            let end = ends[ends.len() - 1];
            let mut sql = self.prefix.clone();
            sql.extend_from_slice(&self.sql[start..end]);
            Self::execute(self.driver.as_mut(), &mut sql)?;
            self.written_rows += ends.len() as u64;
            // separator of rows
            start = end + 2;
        }
        Ok(())
    }
}

impl Writer for TableWriter<'_> {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        let reply = self.parent.prepare(&json!(header))?;
        let columns = reply["columns"].as_array().cloned().unwrap_or_default();
        let dialect = self.driver.dialect();
        let names: Vec<&str> = columns.iter().filter_map(|x| x["name"].as_str()).collect();
        let quoted: Vec<String> = names.iter().map(|x| dialect.quote_identifier(x)).collect();
        let table = reply["table"].as_str().unwrap_or_default();
        self.prefix = format!("INSERT INTO {table} ({})\n VALUES\n", quoted.join(",")).into_bytes();
        let is_date = |x: &Value| {
            let data_type = x["dataType"].as_str().unwrap_or_default();
            data_type.to_lowercase().contains("date")
        };
        self.columns = columns
            .iter()
            .map(|x| {
                let name = x["name"].as_str().unwrap_or_default();
                (string_token(name), is_date(x))
            })
            .collect();
        if reply["allowBigInserts"] == json!(true) {
            self.max_rows = MAX_ROWS_PER_INSERT;
        }
        Ok(())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        self.sql.extend_from_slice(if self.row_ends.is_empty() {
            &self.prefix
        } else {
            b",\n"
        });
        self.sql.push(b'(');
        self.fields.read(row);
        let dialect = Some(self.driver.dialect());
        for (index, (column, is_date)) in self.columns.iter().enumerate() {
            if index > 0 {
                self.sql.push(b',');
            }
            let value = self.fields.get(row, column, index).unwrap_or(UNDEFINED);
            write_value(&mut self.sql, dialect, value, *is_date)
                .map_err(|x| CopyError::text(&x))?;
        }
        self.sql.push(b')');
        self.row_ends.push(self.sql.len());
        let count = self.row_ends.len();
        if count >= self.max_rows
            || (count.is_multiple_of(ROWS_PER_INSERT) && self.sql.len() >= MAX_INSERT_SIZE)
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

/// Limits of a bigger bulk load. When it fails, it is split to the same parts as in the JS implementation.
const MAX_ROWS_PER_BULK: usize = 100 * ROWS_PER_INSERT;
const MAX_BULK_SIZE: usize = 8 * 1024 * 1024;
const MAX_CACHED_CONVERSIONS: usize = 100_000;

struct ConvertedRows {
    data: Vec<u8>,
    /// Positions of the ends of rows
    ends: Vec<usize>,
    /// Set when the next row cannot be converted
    error: Option<String>,
}

/// Table of a database with bulk loads, port of createTediousBulkInsertStream
pub struct BulkTableWriter<'a> {
    driver: Box<dyn Driver>,
    parent: &'a mut Parent,
    table: Option<BulkTable>,
    /// Rows as JSON, which were not inserted yet
    rows: Vec<u8>,
    row_ends: Vec<usize>,
    has_sent: bool,
    written_rows: u64,
    conversions: JsConversions,
}

impl<'a> BulkTableWriter<'a> {
    pub fn new(driver: Box<dyn Driver>, parent: &'a mut Parent) -> BulkTableWriter<'a> {
        BulkTableWriter {
            driver,
            parent,
            table: None,
            rows: vec![],
            row_ends: vec![],
            has_sent: false,
            written_rows: 0,
            conversions: JsConversions::default(),
        }
    }

    /// Converts rows to the format of the server.
    fn convert_rows(&mut self, table: &BulkTable) -> Result<ConvertedRows, CopyError> {
        let mut fields = Fields::default();
        loop {
            let mut data = Vec::with_capacity(self.rows.len());
            let mut ends = Vec::with_capacity(self.row_ends.len());
            let mut missing = JsConversions::default();
            let mut error = None;
            let mut start = 0;
            for end in &self.row_ends {
                let row = &self.rows[start..*end];
                let res =
                    table.write_row(&mut data, row, &mut fields, &self.conversions, &mut missing);
                if let Err(err) = res {
                    error = Some(err);
                    break;
                }
                ends.push(data.len());
                start = *end;
            }
            if missing.is_empty() {
                return Ok(ConvertedRows { data, ends, error });
            }
            let missing = self.parent.convert_dates(missing)?;
            self.conversions.times.extend(missing.times);
            self.conversions.texts.extend(missing.texts);
            self.conversions.locals.extend(missing.locals);
            if missing.has_same_zone.is_some() {
                self.conversions.has_same_zone = missing.has_same_zone;
            }
        }
    }

    fn load(&mut self, table: &BulkTable, rows: &[u8], count: usize) -> Result<(), DbError> {
        if let Some(error) = &table.metadata_error {
            self.driver.execute(&table.insert_sql)?;
            return Err(DbError::from_text(error));
        }
        let payload = [&table.metadata, rows, &table.done].concat();
        self.driver.bulk_load(&table.insert_sql, &payload)?;
        self.written_rows += count as u64;
        self.has_sent = true;
        Ok(())
    }

    fn send(&mut self, table: &BulkTable) -> WriteResult {
        if table.metadata_error.is_some() {
            return Ok(self.load(table, &[], 0)?);
        }
        let ConvertedRows {
            data,
            mut ends,
            error,
        } = self.convert_rows(table)?;
        if error.is_some() {
            // the whole part with the invalid row is refused
            ends.truncate(ends.len() / ROWS_PER_INSERT * ROWS_PER_INSERT);
        }
        let size = ends.last().copied().unwrap_or(0);
        if error.is_none() || !ends.is_empty() {
            match self.load(table, &data[..size], ends.len()) {
                // leaves the same rows in the table before the error as the JS implementation
                Err(DbError::Db(_)) if ends.len() > ROWS_PER_INSERT => {
                    let mut start = 0;
                    for ends in ends.chunks(ROWS_PER_INSERT) {
                        let end = ends[ends.len() - 1];
                        self.load(table, &data[start..end], ends.len())?;
                        start = end;
                    }
                }
                res => res?,
            }
        }
        if let Some(error) = error {
            if !self.has_sent {
                // the table is checked before values
                self.driver.execute(&table.insert_sql)?;
            }
            return Err(CopyError::text(&error));
        }
        self.rows.clear();
        self.row_ends.clear();
        if self.conversions.len() > MAX_CACHED_CONVERSIONS {
            self.conversions = JsConversions {
                has_same_zone: self.conversions.has_same_zone,
                ..JsConversions::default()
            };
        }
        Ok(())
    }

    fn send_rows(&mut self) -> WriteResult {
        let Some(table) = self.table.take() else {
            return Ok(());
        };
        let res = self.send(&table);
        self.table = Some(table);
        res
    }
}

impl Writer for BulkTableWriter<'_> {
    fn header(&mut self, header: &Map<String, Value>) -> WriteResult {
        let reply = self.parent.prepare(&json!(header))?;
        let columns = reply["columns"].as_array().map_or(&[][..], Vec::as_slice);
        let names: Vec<&str> = columns.iter().filter_map(|x| x["name"].as_str()).collect();
        let table = reply["table"].as_str().unwrap_or_default();
        self.table = self.driver.create_bulk_table(table, &names)?;
        Ok(())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        self.rows.extend_from_slice(row);
        self.row_ends.push(self.rows.len());
        let count = self.row_ends.len();
        if count.is_multiple_of(ROWS_PER_INSERT)
            && (count >= MAX_ROWS_PER_BULK || self.rows.len() >= MAX_BULK_SIZE)
        {
            self.send_rows()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> WriteResult {
        // the table is checked also without rows
        if !self.row_ends.is_empty() || !self.has_sent {
            self.send_rows()?;
        }
        Ok(())
    }

    fn written_rows(&self) -> u64 {
        self.written_rows
    }

    fn requires_columns(&self) -> bool {
        true
    }
}

/// Port of `ColumnMapTransformStream`
pub struct ColumnMap {
    /// Key with separator and JSON token of the source name
    columns: Vec<(Vec<u8>, Vec<u8>)>,
    fields: Fields,
}

impl ColumnMap {
    pub fn new(columns: &[Value]) -> ColumnMap {
        let name = |x: &Value, field: &str| crate::sqltree::js_to_string(&x[field]);
        let targets: Vec<String> = columns.iter().map(|x| name(x, "dst")).collect();
        let tokens: Vec<Vec<u8>> = targets.iter().map(|x| string_token(x)).collect();
        let order = super::json::property_order(tokens.iter().map(Vec::as_slice));
        let targets: Vec<String> = order.iter().map(|x| targets[*x].clone()).collect();
        // separators are written only between values which are not omitted
        let keys = targets.iter().map(|x| {
            let mut key = json_keys(std::slice::from_ref(x));
            key.remove(0)
        });
        let sources = order
            .iter()
            .map(|x| string_token(&name(&columns[*x], "src")));
        ColumnMap {
            columns: keys.zip(sources).collect(),
            fields: Fields::default(),
        }
    }

    pub fn apply(&mut self, row: &[u8], out: &mut Vec<u8>, omit_undefined: bool) {
        self.fields.read(row);
        out.clear();
        out.push(b'{');
        for (index, (key, source)) in self.columns.iter().enumerate() {
            let value = self.fields.get(row, source, index);
            if omit_undefined && value.is_none() {
                continue;
            }
            if out.len() > 1 {
                out.push(b',');
            }
            out.extend_from_slice(key);
            out.extend_from_slice(value.unwrap_or(UNDEFINED));
        }
        out.push(b'}');
    }
}
