//! Import to a collection, port of createBulkInsertStream.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Map, Value};

use super::bson::{take_document, Document};
use super::driver::MongoDriver;
use super::from_json::{write_document, NeedsLibrary};
use crate::copy::writers::Writer;
use crate::copy::{is_stream_header, CopyError, Parent};

/// Documents inserted at once by the JS implementation
const DOCUMENTS_PER_INSERT: usize = 101;
/// Limits of a bigger command. The server inserts documents one after another until the first error, so the result is
/// the same.
const MAX_DOCUMENTS: usize = 100 * DOCUMENTS_PER_INSERT;
const MAX_INSERT_SIZE: usize = 8 * 1024 * 1024;
/// Limit of the server without a reserve for the command
const MAX_MESSAGE_SIZE: usize = 47_000_000;

struct ObjectIds {
    process: [u8; 5],
    counter: u32,
}

impl ObjectIds {
    fn new() -> ObjectIds {
        let random = uuid::Uuid::new_v4();
        // some bits of other bytes are not random
        let [a, b, c, d, e, _, _, _, _, x, y, z, ..] = *random.as_bytes();
        ObjectIds {
            process: [a, b, c, d, e],
            counter: u32::from_be_bytes([0, x, y, z]),
        }
    }

    fn next(&mut self) -> [u8; 12] {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |x| x.as_secs() as u32);
        self.counter = self.counter.wrapping_add(1);
        let mut res = [0; 12];
        res[..4].copy_from_slice(&time.to_be_bytes());
        res[4..9].copy_from_slice(&self.process);
        res[9..].copy_from_slice(&self.counter.to_be_bytes()[1..]);
        res
    }
}

pub struct CollectionWriter<'a> {
    driver: MongoDriver,
    parent: &'a mut Parent,
    collection: String,
    creates_string_id: bool,
    ids: ObjectIds,
    is_first: bool,
    /// The collection has to be dropped or truncated before the first row
    needs_prepare: bool,
    /// Documents, which were not inserted yet
    documents: Vec<u8>,
    ends: Vec<usize>,
    /// Rows which have to be converted by the parent process, with positions between documents
    unconverted: Vec<(usize, String)>,
    /// The last command was only sent
    is_inserting: bool,
}

impl<'a> CollectionWriter<'a> {
    pub fn new(options: &Value, parent: &'a mut Parent) -> Result<CollectionWriter<'a>, CopyError> {
        Ok(CollectionWriter {
            driver: MongoDriver::open(&options["connection"])?,
            parent,
            collection: options["pureName"].as_str().unwrap_or_default().to_string(),
            creates_string_id: options["createStringId"] == json!(true),
            ids: ObjectIds::new(),
            is_first: true,
            needs_prepare: options["prepares"] == json!(true),
            documents: vec![],
            ends: vec![],
            unconverted: vec![],
            is_inserting: false,
        })
    }

    fn prepare(&mut self) -> Result<(), CopyError> {
        if std::mem::take(&mut self.needs_prepare) {
            self.parent.prepare(&Value::Null)?;
        }
        Ok(())
    }

    /// Returns an error, if some row cannot be converted. Documents after it are removed.
    fn convert_rows(&mut self) -> Result<Option<String>, CopyError> {
        let unconverted = std::mem::take(&mut self.unconverted);
        if unconverted.is_empty() {
            return Ok(None);
        }
        let rows: Vec<&String> = unconverted.iter().map(|x| &x.1).collect();
        let request = json!({ "msgtype": "copyConvertDocuments", "rows": rows });
        let reply = self.parent.request(request)?;
        let converted = reply["documents"].as_array().map_or(&[][..], Vec::as_slice);

        let mut error = None;
        let mut documents = Vec::with_capacity(self.documents.len());
        let mut ends = Vec::with_capacity(self.ends.len());
        let mut converted = unconverted.iter().map(|x| x.0).zip(converted).peekable();
        let mut start = 0;
        for (index, end) in self.ends.iter().enumerate() {
            match converted.next_if(|x| x.0 == index) {
                Some((_, document)) => {
                    let data = STANDARD.decode(document.as_str().unwrap_or_default());
                    match data.ok().filter(|x| take_document(x).is_ok()) {
                        Some(data) => documents.extend_from_slice(&data),
                        None => {
                            let message = document["error"].as_str();
                            let default = "DBGM-00000 Row cannot be converted to BSON";
                            error = Some(message.unwrap_or(default).to_string());
                            break;
                        }
                    }
                }
                None => documents.extend_from_slice(&self.documents[start..*end]),
            }
            ends.push(documents.len());
            start = *end;
        }
        self.documents = documents;
        self.ends = ends;
        Ok(error)
    }

    /// The same check is done by the JS driver.
    fn find_too_big(&self) -> Option<usize> {
        let limit = self.driver.max_document_size();
        let mut start = 0;
        self.ends.iter().position(|end| {
            let size = end - start;
            start = *end;
            size >= limit
        })
    }

    fn send(&mut self) -> Result<(), CopyError> {
        let mut error = self.convert_rows()?;
        if let Some(index) = self.find_too_big() {
            let limit = self.driver.max_document_size();
            error = Some(format!("Document is larger than the maximum size {limit}"));
            self.ends.truncate(index);
        }
        if error.is_some() {
            // the whole part with an invalid document is refused
            let count = self.ends.len() / DOCUMENTS_PER_INSERT * DOCUMENTS_PER_INSERT;
            self.ends.truncate(count);
        }
        let mut index = 0;
        while index < self.ends.len() {
            let start = if index == 0 { 0 } else { self.ends[index - 1] };
            let count = self.ends[index..]
                .iter()
                .take_while(|x| **x - start <= MAX_MESSAGE_SIZE)
                .count()
                .max(1);
            index += count;
            self.insert(start, self.ends[index - 1])?;
        }
        self.documents.clear();
        self.ends.clear();
        match error {
            Some(error) => {
                self.finish_insert()?;
                Err(CopyError::text(&error))
            }
            None => Ok(()),
        }
    }

    /// The next part is prepared while the server is working.
    fn insert(&mut self, start: usize, end: usize) -> Result<(), CopyError> {
        self.finish_insert()?;
        let command = Document::new()
            .string("insert", &self.collection)
            .bool("ordered", true);
        let documents = &self.documents[start..end];
        self.driver.run(|client, database| {
            client.send_with_documents(database, command, Some(("documents", documents)))
        })?;
        self.is_inserting = true;
        Ok(())
    }

    fn finish_insert(&mut self) -> Result<(), CopyError> {
        if std::mem::take(&mut self.is_inserting) {
            self.driver.run(|client, _| client.receive())?;
        }
        Ok(())
    }
}

impl Writer for CollectionWriter<'_> {
    fn header(&mut self, header: &Map<String, Value>) -> Result<(), CopyError> {
        if std::mem::take(&mut self.is_first) {
            return Ok(());
        }
        self.row(json!(header).to_string().as_bytes())
    }

    fn row(&mut self, row: &[u8]) -> Result<(), CopyError> {
        self.prepare()?;
        if std::mem::take(&mut self.is_first) && is_stream_header(row) {
            return Ok(());
        }
        let with_id;
        let mut row = row;
        if self.creates_string_id && crate::copy::json::get_property(row, "_id").is_none() {
            let id = self.ids.next().map(|x| format!("{x:02x}")).concat();
            let separator = if row == b"{}" { "" } else { "," };
            with_id = [
                format!("{{\"_id\":\"{id}\"{separator}").as_bytes(),
                &row[1..],
            ]
            .concat();
            row = &with_id;
        }
        let start = self.documents.len();
        if let Err(NeedsLibrary) = write_document(&mut self.documents, row, || self.ids.next()) {
            self.documents.truncate(start);
            let row = String::from_utf8_lossy(row).into_owned();
            self.unconverted.push((self.ends.len(), row));
        }
        self.ends.push(self.documents.len());
        let count = self.ends.len();
        if count >= MAX_DOCUMENTS
            || (count.is_multiple_of(DOCUMENTS_PER_INSERT)
                && self.documents.len() >= MAX_INSERT_SIZE)
        {
            self.send()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), CopyError> {
        self.prepare()?;
        self.send()?;
        self.finish_insert()
    }

    fn omits_undefined(&self) -> bool {
        true
    }
}
