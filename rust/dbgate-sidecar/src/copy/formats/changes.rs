//! JSON lines with changed rows, port of modifyJsonLinesReader.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;

use serde_json::{Map, Value};

use super::{limit_rows, FormatReader, CHUNK_SIZE};
use crate::copy::json::{get_property, normalize, Fields};
use crate::copy::readers::{read_line, Output, OutputResult};
use crate::copy::{is_stream_header, CopyError};

enum Change {
    Delete,
    Replace(Vec<u8>),
    /// Changed properties
    Merge(Vec<u8>),
}

pub struct ChangesReader {
    file: File,
    limit_rows: Option<u64>,
    /// Header used instead of the header from the file
    header: Option<Map<String, Value>>,
    /// By index of the row
    changes: HashMap<u64, Change>,
    /// Rows added to the end
    inserts: Vec<Vec<u8>>,
}

fn normalized(text: &[u8]) -> Result<Vec<u8>, CopyError> {
    let mut res = vec![];
    normalize(&mut res, text).map_err(|_| CopyError::text("DBGM-00000 Invalid changes of rows"))?;
    Ok(res)
}

fn object(value: &Value) -> Result<Vec<u8>, CopyError> {
    match value {
        Value::Null => Ok(b"{}".to_vec()),
        value => normalized(value.to_string().as_bytes()),
    }
}

/// `{ ...first, ...second }`
fn merge(first: &[u8], second: &[u8]) -> Result<Vec<u8>, CopyError> {
    let mut res = first[..first.len() - 1].to_vec();
    if first.len() > 2 && second.len() > 2 {
        res.push(b',');
    }
    res.extend_from_slice(&second[1..]);
    normalized(&res)
}

impl ChangesReader {
    pub fn new(file: File, options: &Value) -> Result<ChangesReader, CopyError> {
        let items = |name: &str| options[name].as_array().cloned().unwrap_or_default();
        let index = |x: &Value| x["existingRowIndex"].as_u64().unwrap_or(u64::MAX);
        let mut changes = HashMap::new();
        for update in items("updates") {
            let change = match &update["document"] {
                Value::Null => Change::Merge(object(&update["fields"])?),
                document => Change::Replace(object(document)?),
            };
            // the first update is used
            changes.entry(index(&update)).or_insert(change);
        }
        for delete in items("deletes") {
            let change = match changes.remove(&index(&delete)) {
                // deleted row is updated
                Some(Change::Merge(fields)) => Change::Replace(without_removed(&fields)),
                Some(change) => change,
                None => Change::Delete,
            };
            changes.insert(index(&delete), change);
        }
        let inserts = items("inserts")
            .iter()
            .map(|x| merge(&object(&x["document"])?, &object(&x["fields"])?))
            .collect::<Result<_, _>>()?;
        Ok(ChangesReader {
            file,
            limit_rows: limit_rows(options),
            header: options["header"].as_object().cloned(),
            changes,
            inserts,
        })
    }
}

/// Is it `{ $$undefined$$: true }`?
fn is_removed(value: &[u8]) -> bool {
    get_property(value, "$$undefined$$")
        .is_some_and(|x| !matches!(x, b"false" | b"null" | b"0" | b"\"\""))
}

/// Port of `_.omitBy`, which also ignores names related to prototypes.
fn without_removed(row: &[u8]) -> Vec<u8> {
    let mut fields = Fields::default();
    fields.read(row);
    let mut data = b"{".to_vec();
    let mut is_first = true;
    let is_ignored = |key: &[u8]| {
        matches!(
            key,
            b"\"__proto__\"" | b"\"constructor\"" | b"\"prototype\""
        )
    };
    for (key, value) in fields.iter(row) {
        if is_ignored(key) || is_removed(value) {
            continue;
        }
        if !std::mem::take(&mut is_first) {
            data.push(b',');
        }
        data.extend_from_slice(key);
        data.push(b':');
        data.extend_from_slice(value);
    }
    data.push(b'}');
    data
}

impl FormatReader for ChangesReader {
    fn read(self: Box<Self>, output: &mut Output) -> OutputResult {
        let mut input = BufReader::with_capacity(CHUNK_SIZE, self.file);
        let mut line = vec![];
        let mut row = vec![];
        let mut skip_line_feed = false;
        let mut is_first = true;
        let mut index = 0;
        while read_line(&mut input, &mut line, &mut skip_line_feed)? {
            if line.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            row.clear();
            if normalize(&mut row, text.as_bytes()).is_err() {
                return Err(CopyError::InvalidJson(Some(text.into_owned())));
            }
            if row[0] != b'{' {
                let message = "DBGM-00000 Row in JSON lines file is not an object";
                return Err(CopyError::text(message));
            }
            let is_first = std::mem::take(&mut is_first);
            if is_stream_header(&row) {
                let header = match &self.header {
                    Some(header) => header.clone(),
                    None => {
                        serde_json::from_slice(&row).map_err(|x| CopyError::text(&x.to_string()))?
                    }
                };
                if is_first {
                    output.header(header)?;
                } else {
                    // it is written as a row in JS
                    let text = Value::Object(header).to_string();
                    output
                        .batch
                        .data
                        .extend_from_slice(&normalized(text.as_bytes())?);
                    output.finish_row()?;
                }
                continue;
            }
            if let Some(header) = self.header.as_ref().filter(|_| is_first) {
                output.header(header.clone())?;
            }
            // the rest of the file is only checked
            if self.limit_rows.is_some_and(|x| index >= x) {
                continue;
            }
            match self.changes.get(&index) {
                None => output.batch.data.extend_from_slice(&row),
                Some(Change::Replace(document)) => output.batch.data.extend_from_slice(document),
                Some(Change::Merge(fields)) => {
                    let row = without_removed(&merge(&row, fields)?);
                    output.batch.data.extend_from_slice(&row);
                }
                Some(Change::Delete) => {
                    index += 1;
                    continue;
                }
            }
            index += 1;
            output.finish_row()?;
        }
        for row in &self.inserts {
            output.batch.data.extend_from_slice(row);
            output.finish_row()?;
        }
        Ok(())
    }
}
