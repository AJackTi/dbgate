//! Saving of an edited file. Changed rows are prepared by JS, all others are only copied.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};

use serde_json::Value;

use super::lines::{lines_of, process_blocks, LineReader};
use super::value::{check_json, Fields, Res, Unsupported};
use super::{text, Datastore, Output};
use crate::copy::json::normalize;

struct Rows {
    data: Vec<u8>,
    /// Ends of rows in `data`
    ends: Vec<usize>,
}

fn read_rows(block: &[u8], start: u64) -> Res<Rows> {
    let mut rows = Rows {
        data: Vec::with_capacity(block.len()),
        ends: vec![],
    };
    let mut fields = Fields::default();
    for (_, line) in lines_of(block, start) {
        fields.read_line(line)?;
        // header can be only on the first line
        if fields.get("__isStreamHeader")?.is_truthy() {
            return Err(Unsupported);
        }
        normalize(&mut rows.data, line).map_err(|_| Unsupported)?;
        rows.data.push(b'\n');
        rows.ends.push(rows.data.len());
    }
    Ok(rows)
}

/// Writes rows, some of them can be replaced or omitted
struct Writer {
    out: BufWriter<File>,
    /// New texts of rows, null for deleted ones
    changes: HashMap<u64, Value>,
    index: u64,
}

impl Writer {
    fn write_line(&mut self, line: &str) -> Res<()> {
        self.out.write_all(line.as_bytes())?;
        self.out.write_all(b"\n")?;
        Ok(())
    }

    fn write(&mut self, rows: &Rows) -> Res<()> {
        let mut written = 0;
        let mut start = 0;
        for &end in &rows.ends {
            if let Some(change) = self.changes.remove(&self.index) {
                self.out.write_all(&rows.data[written..start])?;
                written = end;
                if let Some(line) = change.as_str() {
                    self.write_line(line)?;
                }
            }
            start = end;
            self.index += 1;
        }
        self.out.write_all(&rows.data[written..])?;
        Ok(())
    }
}

impl Datastore {
    /// Reads rows which are going to be changed. Missing rows are returned as null.
    pub fn get_rows_at(&self, message: &Value) -> Res<Vec<u8>> {
        let file = File::open(text(message, "file")?)?;
        let indexes = message["indexes"].as_array().ok_or(Unsupported)?;
        let indexes: Option<Vec<u64>> = indexes.iter().map(Value::as_u64).collect();
        let mut source = self.source.lock().unwrap();
        source.update(&file, false)?;
        let mut data = b"{\"rows\":[".to_vec();
        for (position, offset) in indexes.ok_or(Unsupported)?.into_iter().enumerate() {
            if position > 0 {
                data.push(b',');
            }
            let mut output = Output {
                data,
                count: 0,
                offset,
                limit: 1,
            };
            source.read_rows(&file, None, &mut output)?;
            data = output.data;
            if output.count == 0 {
                data.extend_from_slice(b"null");
            }
        }
        write!(data, "],\"version\":{}", source.version)?;
        Ok(data)
    }

    /// Creates the file `target` with a changed copy
    pub fn modify_file(&self, message: &Value) -> Res<Vec<u8>> {
        let file = File::open(text(message, "file")?)?;
        let snapshot = {
            let mut source = self.source.lock().unwrap();
            source.update(&file, false)?;
            // rows prepared by JS could be changed
            if message["version"] != source.version {
                return Err(Unsupported);
            }
            source.snapshot.clone()
        };
        let mut changes = HashMap::new();
        for change in message["changes"].as_array().ok_or(Unsupported)? {
            changes.insert(change[0].as_u64().ok_or(Unsupported)?, change[1].clone());
        }
        let mut header = vec![];
        if let Some(line) = LineReader::new(&file, 0, snapshot.start).next_line()? {
            header = line.1.to_vec();
        } else if snapshot.end == 0 && snapshot.size() > 0 && snapshot.tail.is_empty() {
            // header without a line break
            return Err(Unsupported);
        }
        let mut writer = Writer {
            out: BufWriter::with_capacity(256 * 1024, File::create(text(message, "target")?)?),
            changes,
            index: 0,
        };
        let has_rows = snapshot.end > snapshot.start || !snapshot.tail.is_empty();
        if let Some(line) = message["header"].as_str() {
            // the new structure isn't used in an empty file
            if !header.is_empty() || has_rows {
                writer.write_line(line)?;
            }
        } else if !header.is_empty() {
            let mut fields = Fields::default();
            fields.read(check_json(&header)?)?;
            // the same condition as in jsonLinesWriter
            if !fields.get("__isDynamicStructure")?.is_truthy()
                || fields.get("__keepDynamicStreamHeader")?.is_truthy()
            {
                let mut line = vec![];
                normalize(&mut line, &header).map_err(|_| Unsupported)?;
                line.push(b'\n');
                writer.out.write_all(&line)?;
            }
        }
        process_blocks(&file, snapshot.start, snapshot.end, read_rows, |rows, _| {
            writer.write(&rows?)?;
            Ok(true)
        })?;
        if !snapshot.tail.is_empty() {
            let mut line = snapshot.tail.clone();
            line.push(b'\n');
            writer.write(&read_rows(&line, snapshot.end)?)?;
        }
        for line in message["inserts"].as_array().ok_or(Unsupported)? {
            writer.write_line(line.as_str().ok_or(Unsupported)?)?;
        }
        writer.out.flush()?;
        Ok(b"{\"isDone\":true".to_vec())
    }
}
