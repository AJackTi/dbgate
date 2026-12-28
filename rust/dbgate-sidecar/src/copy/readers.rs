//! Sources of copied rows, they run in their own thread.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::sync::mpsc::SyncSender;

use serde_json::{json, Map, Value};

use super::csv::{CsvError, CsvParser, Record};
use super::json::{normalize, property_order, string_token};
use super::CopyError;
use crate::db::{Driver, ResultHandler, Row};
use crate::rows::{json_keys, write_json, write_json_string};

/// Rows are passed to the writer in batches of this size
const BATCH_SIZE: usize = 128 * 1024;
const FILE_BUFFER_SIZE: usize = 256 * 1024;
/// Longer lines are not returned in errors
const MAX_ERROR_LINE: usize = 1024 * 1024;

pub enum Message {
    Header(Map<String, Value>),
    Rows(Batch),
    End,
    Error(CopyError),
}

/// Rows as normalized JSON objects
#[derive(Default)]
pub struct Batch {
    pub data: Vec<u8>,
    pub ends: Vec<usize>,
}

impl Batch {
    pub fn rows(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |end| {
            let row = &self.data[start..*end];
            start = *end;
            row
        })
    }
}

/// Error means that the writer has failed.
pub struct Output {
    sender: SyncSender<Message>,
    pub batch: Batch,
    has_sent_rows: bool,
    /// Messages waiting until the whole source is read, when it can be still refused
    held: Option<Vec<Message>>,
}

pub type OutputResult = Result<(), CopyError>;

impl Output {
    fn send(&mut self, message: Message) -> OutputResult {
        if let Some(held) = &mut self.held {
            held.push(message);
            return Ok(());
        }
        self.has_sent_rows |= matches!(message, Message::Rows(_));
        self.sender.send(message).map_err(|_| CopyError::Stopped)
    }

    pub fn header(&mut self, header: Map<String, Value>) -> OutputResult {
        self.send(Message::Header(header))
    }

    /// Source can be left to the JS implementation. A header with columns must not be sent before.
    pub fn can_be_refused(&self) -> bool {
        !self.has_sent_rows
    }

    /// Nothing is sent until `release`.
    pub fn hold(&mut self) {
        self.held = Some(vec![]);
    }

    pub fn release(&mut self) -> OutputResult {
        let held = self.held.take().unwrap_or_default();
        held.into_iter().try_for_each(|x| self.send(x))
    }

    /// Row was appended to the batch data.
    pub fn finish_row(&mut self) -> OutputResult {
        self.batch.ends.push(self.batch.data.len());
        if self.batch.data.len() >= BATCH_SIZE {
            return self.flush();
        }
        Ok(())
    }

    pub fn flush(&mut self) -> OutputResult {
        if self.batch.ends.is_empty() {
            return Ok(());
        }
        let next = Batch {
            data: Vec::with_capacity(BATCH_SIZE + BATCH_SIZE / 4),
            ends: vec![],
        };
        let batch = std::mem::replace(&mut self.batch, next);
        self.send(Message::Rows(batch))
    }
}

pub fn stream_header() -> Map<String, Value> {
    let mut header = Map::new();
    header.insert("__isStreamHeader".into(), json!(true));
    header
}

pub enum Reader {
    Query {
        driver: Box<dyn Driver>,
        sql: String,
        structure: Value,
    },
    JsonLines {
        file: File,
        limit_rows: Option<u64>,
    },
    Csv {
        file: File,
        delimiter: u8,
        has_header: bool,
        limit_rows: Option<u64>,
    },
    Format(Box<dyn FormatReader>),
}

/// Reader of a file format from `formats`
pub trait FormatReader: Send {
    fn read(self: Box<Self>, output: &mut Output) -> OutputResult;
}

impl Reader {
    pub fn run(self, sender: SyncSender<Message>) {
        let mut output = Output {
            sender,
            batch: Batch::default(),
            has_sent_rows: false,
            held: None,
        };
        let res = match self {
            Reader::Query {
                driver,
                sql,
                structure,
            } => read_query(driver, &sql, structure, &mut output),
            Reader::JsonLines { file, limit_rows } => {
                read_json_lines(file, limit_rows, &mut output)
            }
            Reader::Csv {
                file,
                delimiter,
                has_header,
                limit_rows,
            } => {
                let max_line = limit_rows.map(|x| x + 1);
                read_csv(
                    CsvParser::new(file, delimiter, max_line),
                    has_header,
                    &mut output,
                )
            }
            Reader::Format(reader) => reader.read(&mut output),
        };
        if matches!(res, Err(CopyError::Unsupported(_))) {
            output.batch = Batch::default();
            output.held = None;
        }
        // rows read before the error are written
        let _ = output.flush().and_then(|()| {
            output.send(match res {
                Ok(()) => Message::End,
                Err(err) => Message::Error(err),
            })
        });
    }
}

struct QueryHandler<'a> {
    output: &'a mut Output,
    engine: &'static str,
    structure: Value,
    /// Header not sent yet
    header: Option<Map<String, Value>>,
    has_recordset: bool,
    row: Vec<u8>,
    result: OutputResult,
}

impl QueryHandler<'_> {
    fn write_header(&mut self) -> OutputResult {
        match self.header.take() {
            Some(header) => self.output.header(header),
            None => Ok(()),
        }
    }

    fn write(&mut self, row: &dyn Row) -> OutputResult {
        self.write_header()?;
        self.row.clear();
        row.write_json(&mut self.row);
        self.finish_row()
    }

    fn finish_row(&mut self) -> OutputResult {
        normalize(&mut self.output.batch.data, &self.row)
            .map_err(|_| CopyError::text("DBGM-00000 Unexpected format of a row"))?;
        self.output.finish_row()
    }
}

impl ResultHandler for QueryHandler<'_> {
    fn recordset(&mut self, columns: &Value, include_engine: bool) {
        let mut header = stream_header();
        if include_engine {
            header.insert("engine".into(), json!(self.engine));
        }
        match &self.structure {
            Value::Object(structure) => header.extend(structure.clone()),
            _ => drop(header.insert("columns".into(), columns.clone())),
        }
        if !std::mem::replace(&mut self.has_recordset, true) {
            self.header = Some(header);
            return;
        }
        // only SQL Server driver reads more results, their headers are rows like in JS
        if self.result.is_ok() {
            self.row.clear();
            write_json(&mut self.row, &Value::Object(header));
            self.result = self.write_header().and_then(|()| self.finish_row());
        }
    }

    fn row(&mut self, row: &dyn Row) {
        // query cannot be cancelled, process is finished by the writer
        if self.result.is_ok() {
            self.result = self.write(row);
        }
    }
}

fn read_query(
    mut driver: Box<dyn Driver>,
    sql: &str,
    structure: Value,
    output: &mut Output,
) -> OutputResult {
    let engine = driver.engine();
    let mut handler = QueryHandler {
        output,
        engine,
        structure,
        header: None,
        has_recordset: false,
        row: vec![],
        result: Ok(()),
    };
    let res = driver.read(sql, &mut handler);
    handler.result?;
    res?;
    if let Some(mut header) = handler.header.take() {
        // the same difference is in the JS driver
        if engine == crate::pg::driver::ENGINE && !handler.structure.is_object() {
            header.shift_remove("engine");
        }
        output.header(header)?;
    }
    Ok(())
}

/// Lines separated by any of \r\n, \n, \r. Returns false at the end of the file.
pub fn read_line(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
    skip_line_feed: &mut bool,
) -> io::Result<bool> {
    line.clear();
    loop {
        let mut buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok(!line.is_empty());
        }
        if std::mem::take(skip_line_feed) && buffer[0] == b'\n' {
            input.consume(1);
            buffer = input.fill_buf()?;
            if buffer.is_empty() {
                continue;
            }
        }
        let end = buffer.iter().position(|x| matches!(x, b'\n' | b'\r'));
        let length = end.unwrap_or(buffer.len());
        line.extend_from_slice(&buffer[..length]);
        if end.is_some() {
            *skip_line_feed = buffer[length] == b'\r';
            input.consume(length + 1);
            return Ok(true);
        }
        input.consume(length);
    }
}

fn read_json_lines(file: File, limit_rows: Option<u64>, output: &mut Output) -> OutputResult {
    let mut input = BufReader::with_capacity(FILE_BUFFER_SIZE, file);
    let mut line = vec![];
    let mut skip_line_feed = false;
    let mut is_first = true;
    let mut count = 0;
    while limit_rows.is_none_or(|x| count < x)
        && read_line(&mut input, &mut line, &mut skip_line_feed)?
    {
        if line.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let start = output.batch.data.len();
        if normalize(&mut output.batch.data, text.as_bytes()).is_err() {
            output.batch.data.truncate(start);
            return Err(CopyError::InvalidJson(
                (text.len() <= MAX_ERROR_LINE).then(|| text.into_owned()),
            ));
        }
        if output.batch.data[start] != b'{' {
            output.batch.data.truncate(start);
            return Err(CopyError::text(
                "DBGM-00000 Row in JSON lines file is not an object",
            ));
        }
        count += 1;
        if std::mem::take(&mut is_first) {
            let is_header = super::is_stream_header(&output.batch.data[start..]);
            if is_header {
                let header = serde_json::from_slice(&output.batch.data[start..])
                    .map_err(|x| CopyError::text(&x.to_string()))?;
                output.batch.data.truncate(start);
                output.header(header)?;
                continue;
            }
            let mut header = stream_header();
            header.insert("__isDynamicStructure".into(), json!(true));
            output.header(header)?;
        }
        output.finish_row()?;
    }
    Ok(())
}

impl From<CsvError> for CopyError {
    fn from(err: CsvError) -> Self {
        match err {
            CsvError::Io(err) => err.into(),
            CsvError::Invalid { code, message } => {
                let mut fields = Map::new();
                fields.insert("message".into(), json!(message));
                fields.insert("code".into(), json!(code));
                CopyError::Message(fields)
            }
        }
    }
}

fn read_csv(
    mut parser: CsvParser<impl Read>,
    has_header: bool,
    output: &mut Output,
) -> OutputResult {
    let mut record = Record::default();
    if !parser.read(&mut record)? {
        return Ok(());
    }
    let names: Vec<String> = (0..record.len())
        .map(|index| match has_header {
            true => String::from_utf8_lossy(record.get(index)).into_owned(),
            false => format!("col{}", index + 1),
        })
        .collect();
    let mut header = stream_header();
    let columns = names.iter().map(|x| json!({ "columnName": x })).collect();
    header.insert("columns".into(), columns);
    output.header(header)?;

    let tokens: Vec<Vec<u8>> = names.iter().map(|x| string_token(x)).collect();
    let order = property_order(tokens.iter().map(Vec::as_slice));
    let ordered_names: Vec<String> = order.iter().map(|x| names[*x].clone()).collect();
    let keys = json_keys(&ordered_names);
    let mut has_record = !has_header || parser.read(&mut record)?;
    while has_record {
        let data = &mut output.batch.data;
        data.push(b'{');
        for (key, index) in keys.iter().zip(&order) {
            data.extend_from_slice(key);
            write_json_string(data, &String::from_utf8_lossy(record.get(*index)));
        }
        data.push(b'}');
        output.finish_row()?;
        has_record = parser.read(&mut record)?;
    }
    Ok(())
}
