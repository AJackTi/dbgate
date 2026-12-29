//! Import and export: copies rows between databases and files without passing them through the parent process.
//! Started by packages/api/src/utility/rustCopy.js.

mod csv;
mod formats;
pub mod json;
mod json_rows;
mod readers;
pub mod sql;
pub mod writers;

use std::fs::File;
use std::io;
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::db::{self, ConnectFailure, DbError, Driver};
use crate::mongo::writer::CollectionWriter;
use crate::mssql::js_values::{time_zone_samples, LocalInfo};
use crate::mssql::{self, bulk::JsConversions};
use crate::sqltree::Dialect;
use crate::{clickhouse, ipc, rows};
use json::Fields;
use json_rows::JsonRowsWriter;
use readers::{Message, Reader};
use writers::{
    BulkTableWriter, ColumnMap, CsvWriter, JsonLinesWriter, JsonWriter, SqlWriter, TableWriter,
    Writer,
};

pub use json::STACK_SIZE;

/// Batches waiting for the writer
const QUEUE_LENGTH: usize = 8;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub enum CopyError {
    /// Properties of the error, at least `message`
    Message(Map<String, Value>),
    /// Message is created by the parent process from the line, so it is the same as from JSON.parse
    InvalidJson(Option<String>),
    /// The same for a part of a JSON document, the message is from the library used by jsonReader
    InvalidJsonDocument(String),
    /// Copying has to be done by the JS implementation, nothing was written yet
    Unsupported(String),
    /// Caused by an error in the other thread
    Stopped,
}

impl CopyError {
    pub fn text(message: &str) -> CopyError {
        let mut fields = Map::new();
        fields.insert("message".into(), json!(message));
        CopyError::Message(fields)
    }
}

impl From<io::Error> for CopyError {
    fn from(err: io::Error) -> Self {
        CopyError::text(&err.to_string())
    }
}

impl From<DbError> for CopyError {
    fn from(err: DbError) -> Self {
        if let Some(reason) = err.unsupported_reason() {
            return CopyError::Unsupported(reason.to_string());
        }
        match err {
            DbError::Db(message) if message.fields.contains_key("message") => {
                CopyError::Message(message.fields)
            }
            err => CopyError::text(&err.to_string()),
        }
    }
}

impl From<ConnectFailure> for CopyError {
    fn from(err: ConnectFailure) -> Self {
        match err {
            ConnectFailure::Error(err) => err.into(),
            ConnectFailure::Unsupported(reason) => CopyError::Unsupported(reason),
        }
    }
}

/// Parent process prepares the target, when the header is known.
pub struct Parent {
    messages: Receiver<Value>,
}

impl Parent {
    pub fn request(&mut self, message: Value) -> Result<Value, CopyError> {
        ipc::send(message);
        // main thread exits the process when the parent dies
        self.messages.recv().map_err(|_| CopyError::Stopped)
    }

    /// Results of functions which depend on the JS engine, keys of `values` are JSON tokens.
    fn convert_dates(&mut self, mut values: JsConversions) -> Result<JsConversions, CopyError> {
        if values.needs_zone {
            let samples: Vec<i64> = time_zone_samples().collect();
            let locals = self.convert_locals(&samples)?;
            let mut pairs = samples.iter().zip(locals);
            values.has_same_zone = Some(pairs.all(|x| LocalInfo::new(*x.0) == x.1));
        }
        let times: Vec<_> = values.times.iter_mut().collect();
        let texts: Vec<_> = values.texts.iter_mut().collect();
        let input = |token: &[u8]| -> Value {
            // tokens which are not in JSON cannot be parsed as a date
            serde_json::from_slice(token).unwrap_or_else(|_| json!("NaN"))
        };
        let reply = self.request(json!({
            "msgtype": "copyConvertDates",
            "times": times.iter().map(|x| input(x.0)).collect::<Value>(),
            // without the mark
            "texts": texts.iter().map(|x| input(&x.0[1..])).collect::<Value>(),
        }))?;
        for (index, (_, value)) in times.into_iter().enumerate() {
            *value = reply["times"][index].as_f64().map(|x| x as i64);
        }
        for (index, (_, value)) in texts.into_iter().enumerate() {
            *value = reply["texts"][index]
                .as_str()
                .unwrap_or_default()
                .to_string();
        }
        if !values.locals.is_empty() {
            let keys: Vec<i64> = values.locals.keys().copied().collect();
            let locals = self.convert_locals(&keys)?;
            values.locals = keys.into_iter().zip(locals).collect();
        }
        Ok(values)
    }

    pub fn convert_locals(&mut self, times: &[i64]) -> Result<Vec<LocalInfo>, CopyError> {
        let reply = self.request(json!({ "msgtype": "copyConvertDates", "locals": times }))?;
        let locals = reply["locals"].as_array().map_or(&[][..], Vec::as_slice);
        if locals.len() != times.len() {
            return Err(CopyError::text("DBGM-00000 Invalid conversion of dates"));
        }
        let parse = |x: &Value| LocalInfo {
            offset_minutes: x[0].as_f64().unwrap_or(0.0) as i16,
            year: x[1].as_i64().unwrap_or(0) as i32,
        };
        Ok(locals.iter().map(parse).collect())
    }

    /// Beginning of dates in Excel, reduced by its offset from UTC rounded to minutes
    pub fn excel_epoch(&mut self) -> Result<i64, CopyError> {
        let reply = self.request(json!({ "msgtype": "copyConvertDates" }))?;
        let epoch = reply["excelEpoch"].as_f64();
        let epoch =
            epoch.ok_or_else(|| CopyError::text("DBGM-00000 Invalid conversion of dates"))?;
        Ok(epoch as i64)
    }

    pub fn prepare(&mut self, header: &Value) -> Result<Value, CopyError> {
        let reply = self.request(json!({ "msgtype": "copyPrepare", "header": header }))?;
        match reply["unsupported"].as_str() {
            Some(reason) => Err(CopyError::Unsupported(reason.to_string())),
            None => Ok(reply),
        }
    }
}

/// Is `__isStreamHeader` set?
pub fn is_stream_header(row: &[u8]) -> bool {
    const NAME: &str = "__isStreamHeader";
    row.windows(NAME.len()).any(|x| x == NAME.as_bytes())
        && json::get_property(row, NAME)
            .is_some_and(|x| !matches!(x, b"false" | b"null" | b"0" | b"\"\""))
}

fn open_connection(connection: &Value) -> Result<Box<dyn Driver>, CopyError> {
    Ok(db::open(connection)?)
}

fn open_reader(options: &Value) -> Result<Reader, CopyError> {
    let file = || File::open(options["fileName"].as_str().unwrap_or_default());
    let limit_rows = options["limitRows"].as_u64().filter(|x| *x > 0);
    Ok(match options["type"].as_str().unwrap_or_default() {
        "query" => Reader::Query {
            driver: open_connection(&options["connection"])?,
            sql: options["sql"].as_str().unwrap_or_default().to_string(),
            structure: options["structure"].clone(),
        },
        "jsonl" => Reader::JsonLines {
            file: file()?,
            limit_rows,
        },
        "csv" => Reader::Csv {
            file: file()?,
            delimiter: options["delimiter"]
                .as_str()
                .and_then(|x| x.bytes().next())
                .unwrap_or(b','),
            has_header: options["header"] == json!(true),
            limit_rows,
        },
        other => Reader::Format(formats::open_reader(other, options)?),
    })
}

fn open_writer<'a>(
    options: &Value,
    parent: &'a mut Parent,
) -> Result<Box<dyn Writer + 'a>, CopyError> {
    let file = || writers::open_file(options["fileName"].as_str().unwrap_or_default());
    Ok(match options["type"].as_str().unwrap_or_default() {
        "jsonl" => Box::new(JsonLinesWriter {
            file: file()?,
            has_header: options["header"] == json!(true),
            is_first: true,
        }),
        "json" => Box::new(JsonWriter::new(file()?, options)),
        "csv" => Box::new(CsvWriter::new(file()?, options)?),
        "sql" => Box::new(SqlWriter {
            file: file()?,
            parent,
            header: Value::Null,
            target: None,
            fields: Fields::default(),
            line: vec![],
        }),
        "table" => {
            let driver = open_connection(&options["connection"])?;
            match driver.dialect() {
                Dialect::Mssql => Box::new(BulkTableWriter::new(driver, parent)),
                Dialect::Clickhouse => Box::new(JsonRowsWriter::new(driver, parent)),
                _ => Box::new(TableWriter::new(driver, parent)),
            }
        }
        "collection" => Box::new(CollectionWriter::new(options, parent)?),
        other => formats::open_writer(other, options, parent)?,
    })
}

struct Progress {
    read_rows: u64,
    last_sent: Instant,
}

impl Progress {
    fn send(&mut self, writer: &dyn Writer) {
        self.last_sent = Instant::now();
        ipc::send(json!({
            "msgtype": "copyProgress",
            "readRows": self.read_rows,
            "writtenRows": writer.written_rows(),
        }));
    }
}

/// Transformations in the same order as in copyStream.js
struct Transform {
    column_map: Option<ColumnMap>,
    needs_header: bool,
    row: Vec<u8>,
    fields: Fields,
}

impl Transform {
    fn header(
        &mut self,
        header: Map<String, Value>,
        writer: &mut dyn Writer,
    ) -> Result<(), CopyError> {
        // header doesn't describe mapped columns
        if self.column_map.is_some() {
            return Ok(());
        }
        if self.needs_header && header.contains_key("__isDynamicStructure") {
            return Ok(());
        }
        self.needs_header = false;
        writer.header(&header)
    }

    fn row(&mut self, row: &[u8], writer: &mut dyn Writer) -> Result<(), CopyError> {
        if self.needs_header && self.column_map.is_none() && is_stream_header(row) {
            let header = serde_json::from_slice(row);
            return self.header(header.map_err(|x| CopyError::text(&x.to_string()))?, writer);
        }
        let mut mapped = std::mem::take(&mut self.row);
        let row = match &mut self.column_map {
            Some(_) if is_stream_header(row) => {
                self.row = mapped;
                return Ok(());
            }
            Some(map) => {
                map.apply(row, &mut mapped, writer.omits_undefined());
                &mapped
            }
            None => row,
        };
        if std::mem::take(&mut self.needs_header) {
            self.fields.read(row);
            let columns: Value = self
                .fields
                .iter(row)
                .map(|x| json!({ "columnName": json::unescape(x.0) }))
                .collect();
            let mut header = Map::new();
            header.insert("__isStreamHeader".into(), json!(true));
            header.insert("__isComputedStructure".into(), json!(true));
            header.insert("columns".into(), columns);
            writer.header(&header)?;
        }
        writer.row(row)?;
        self.row = mapped;
        Ok(())
    }
}

/// SQLite database cannot be changed when it is being read, unless it uses the write-ahead log.
fn needs_finished_reader(reader: &Value, writer: &Value) -> Result<bool, CopyError> {
    let file = |x: &Value| {
        let name = x["connection"]["databaseFile"].as_str()?;
        std::fs::canonicalize(name).ok()
    };
    let is_same = file(reader).is_some_and(|x| Some(x) == file(writer));
    if !is_same || writer["connection"]["engine"] != crate::sqlite::driver::ENGINE {
        return Ok(false);
    }
    let mut driver = open_connection(&writer["connection"])?;
    let mode = driver.query("PRAGMA journal_mode", None)?;
    Ok(!mode.rows.windows(5).any(|x| x == b"\"wal\""))
}

fn copy(options: &Value, parent: &mut Parent) -> Result<(), CopyError> {
    let reader_options = &options["reader"];
    let writer_options = &options["writer"];
    let is_json = (matches!(writer_options["type"].as_str(), Some("json" | "jsonl" | "collection"))
        // values are also used as names of properties
        && writer_options["jsonStyle"] != "object")
        || writer_options["connection"]["engine"] == clickhouse::driver::ENGINE;
    rows::keep_js_values(!is_json);

    let mut reader_options = reader_options.clone();
    reader_options["omitUndefined"] = json!(matches!(
        writer_options["type"].as_str(),
        Some("json" | "jsonl")
    ));
    let reader_options = &reader_options;

    let reader = open_reader(reader_options)?;
    let mut writer = open_writer(writer_options, parent)?;
    // rows of other sources can be also headers, eg. when files were concatenated
    let can_contain_headers = reader_options["type"] == "jsonl"
        || formats::can_contain_headers(reader_options)
        || reader_options["connection"]["engine"] == mssql::driver::ENGINE;

    let waits_for_reader = needs_finished_reader(reader_options, writer_options)?;
    let (sender, messages) = sync_channel(QUEUE_LENGTH);
    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || reader.run(sender))?;

    let mut transform = Transform {
        column_map: options["columns"].as_array().map(|x| ColumnMap::new(x)),
        needs_header: writer.requires_columns(),
        row: vec![],
        fields: Fields::default(),
    };
    let mut progress = Progress {
        read_rows: 0,
        last_sent: Instant::now(),
    };
    let mut all_messages = vec![];
    if waits_for_reader {
        all_messages.extend(messages.iter());
    }
    // ends with an error if the reader has crashed
    for message in all_messages.into_iter().chain(messages.iter()) {
        match message {
            Message::Header(header) => transform.header(header, writer.as_mut())?,
            Message::Rows(batch) => {
                for row in batch.rows() {
                    if !can_contain_headers || !is_stream_header(row) {
                        progress.read_rows += 1;
                    }
                    transform.row(row, writer.as_mut())?;
                }
            }
            Message::Error(err) => return Err(err),
            Message::End => {
                writer.finish()?;
                if let Some(result) = writer.result() {
                    ipc::send(json!({ "msgtype": "copyResult", "result": result }));
                }
                progress.send(writer.as_ref());
                return Ok(());
            }
        }
        if progress.last_sent.elapsed() >= PROGRESS_INTERVAL {
            progress.send(writer.as_ref());
        }
    }
    Err(CopyError::Stopped)
}

pub fn run(messages: Receiver<Value>) {
    let Ok(options) = messages.recv() else { return };
    let mut parent = Parent { messages };
    ipc::send(match copy(&options, &mut parent) {
        Ok(()) => json!({ "msgtype": "copyFinished" }),
        Err(CopyError::Message(error)) => json!({ "msgtype": "copyError", "error": error }),
        Err(CopyError::InvalidJson(line)) => json!({ "msgtype": "copyError", "invalidJson": line }),
        Err(CopyError::InvalidJsonDocument(text)) => {
            json!({ "msgtype": "copyError", "invalidJsonDocument": text })
        }
        Err(CopyError::Unsupported(reason)) => {
            json!({ "msgtype": "sidecarUnsupported", "reason": reason })
        }
        Err(CopyError::Stopped) => {
            json!({ "msgtype": "copyError", "error": { "message": "DBGM-00000 Copying was stopped" } })
        }
    });
}
