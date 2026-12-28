//! Reading of JSONL files for the data grid: paging, filters, sorting and saving of changes. One process is used for all
//! files, see packages/api/src/utility/rustJsl.js.

mod condition;
mod lines;
mod modify;
mod sort;
mod timsort;
mod value;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::ipc;
use crate::sqltree::js_to_string;
use condition::Condition;
use lines::{lines_of, process_blocks, Change, LineReader, Positions, Snapshot};
use sort::{read_records, Record, SortColumn};
use value::{check_json, js_trim, Fields, Js, Res, Unsupported};

/// Bigger responses would not fit into a string in JS
const MAX_RESPONSE_SIZE: usize = 256 * 1024 * 1024;
const MAX_CACHED_FILTERS: usize = 4;
const MAX_CACHED_SORTS: usize = 8;
const MAX_FIELD_VALUES: usize = 100;
const RECORDS_BLOCK: u64 = 4096;

/// Known positions of rows, which pass a filter
struct Scan {
    positions: Positions,
    scanned_to: u64,
    /// There is a line after `scanned_to` which has to be processed in JS
    is_blocked: bool,
}

impl Scan {
    fn new(start: u64) -> Scan {
        Scan {
            positions: Positions::new(),
            scanned_to: start,
            is_blocked: false,
        }
    }

    fn scan(
        &mut self,
        file: &File,
        snapshot: &Snapshot,
        filter: Option<&Condition>,
        wanted: u64,
    ) -> Res<()> {
        if self.positions.count >= wanted || self.is_blocked {
            return Ok(());
        }
        let work = |block: &[u8], start: u64| {
            let lines = lines_of(block, start);
            let Some(filter) = filter else {
                return (lines.map(|x| x.0).collect(), false);
            };
            let mut positions: Vec<u64> = vec![];
            let mut fields = Fields::default();
            for (position, line) in lines {
                match passes(filter, &mut fields, line) {
                    Ok(true) => positions.push(position),
                    Ok(false) => {}
                    Err(Unsupported) => return (positions, true),
                }
            }
            (positions, false)
        };
        process_blocks(file, self.scanned_to, snapshot.end, work, |result, end| {
            for position in result.0 {
                self.positions.push(position);
            }
            self.is_blocked = result.1;
            self.scanned_to = end;
            Ok(!self.is_blocked && self.positions.count < wanted)
        })
    }
}

fn passes<'a>(filter: &Condition, fields: &mut Fields<'a>, line: &'a [u8]) -> Res<bool> {
    fields.read_line(line)?;
    filter.evaluate(fields)
}

/// Rows of the response, separated by commas
struct Output {
    data: Vec<u8>,
    count: u64,
    offset: u64,
    limit: u64,
}

impl Output {
    fn is_full(&self) -> bool {
        self.count >= self.limit
    }

    fn end(&self) -> u64 {
        self.offset.saturating_add(self.limit)
    }

    fn add(&mut self, line: &[u8]) -> Res<()> {
        // null is the end of the file in JS
        if check_json(line)?.trim() == "null" {
            return Err(Unsupported);
        }
        if self.count > 0 {
            self.data.push(b',');
        }
        self.data.extend_from_slice(line);
        self.count += 1;
        if self.data.len() > MAX_RESPONSE_SIZE {
            return Err(Unsupported);
        }
        Ok(())
    }
}

/// Values cached by a text, only the recently used are kept
struct Cache<T> {
    items: Vec<(String, T)>,
    capacity: usize,
}

impl<T> Cache<T> {
    fn new(capacity: usize) -> Self {
        Cache {
            items: vec![],
            capacity,
        }
    }

    fn get(&mut self, key: &str, create: impl FnOnce() -> Res<T>) -> Res<&mut T> {
        let item = match self.items.iter().position(|x| x.0 == key) {
            Some(index) => self.items.remove(index),
            None => (key.to_string(), create()?),
        };
        if self.items.len() >= self.capacity {
            self.items.remove(0);
        }
        self.items.push(item);
        Ok(&mut self.items.last_mut().expect("added").1)
    }
}

fn is_header(line: &[u8]) -> Res<bool> {
    let text = check_json(line)?.trim();
    // JS fails for null
    if text == "null" {
        return Err(Unsupported);
    }
    if !text.starts_with('{') {
        return Ok(false);
    }
    let mut fields = Fields::default();
    fields.read(text)?;
    Ok(fields.get("__isStreamHeader")?.is_truthy())
}

/// State of an unsorted file
struct Source {
    snapshot: Snapshot,
    /// Increased with each change of the file
    version: u64,
    is_header_known: bool,
    lines: Scan,
    filters: Cache<Scan>,
}

impl Source {
    fn new() -> Source {
        Source {
            snapshot: Snapshot::empty(),
            version: 0,
            is_header_known: false,
            lines: Scan::new(0),
            filters: Cache::new(MAX_CACHED_FILTERS),
        }
    }

    fn update(&mut self, file: &File, can_append: bool) -> Res<()> {
        match self.snapshot.update(file, can_append)? {
            Change::None => return Ok(()),
            Change::Appended => {}
            Change::Replaced => self.is_header_known = false,
        }
        self.version += 1;
        if !self.is_header_known {
            if let Err(err) = self.read_header(file) {
                self.snapshot = Snapshot::empty();
                return Err(err);
            }
            self.lines = Scan::new(self.snapshot.start);
            self.filters.items.clear();
        }
        Ok(())
    }

    fn read_header(&mut self, file: &File) -> Res<()> {
        let snapshot = &mut self.snapshot;
        let mut reader = LineReader::new(file, 0, snapshot.end);
        if let Some((position, line)) = reader.next_line()? {
            if is_header(line)? {
                snapshot.start = position + line.len() as u64 + 1;
            }
            self.is_header_known = true;
        } else if !snapshot.tail.is_empty() && is_header(&snapshot.tail)? {
            snapshot.tail.clear();
        }
        Ok(())
    }

    fn read_rows(&mut self, file: &File, filter: Option<&str>, output: &mut Output) -> Res<()> {
        let condition = filter.map(Condition::compile).transpose()?;
        let condition = condition.as_ref();
        let snapshot = &self.snapshot;
        let scan = match filter {
            None => &mut self.lines,
            Some(text) => self.filters.get(text, || Ok(Scan::new(snapshot.start)))?,
        };
        if output.is_full() {
            return Ok(());
        }
        scan.scan(file, snapshot, condition, output.end())?;
        let positions = &scan.positions;
        let mut fields_line;
        if output.offset < positions.count {
            let (mut index, position) = positions.before(output.offset).ok_or(Unsupported)?;
            let mut reader = LineReader::new(file, position, snapshot.end);
            while !output.is_full() && index < positions.count {
                let known_position = positions.get(index);
                if let Some(position) = known_position {
                    reader.seek(position);
                }
                let (_, line) = reader.next_line()?.ok_or(Unsupported)?;
                if let (Some(filter), None) = (condition, known_position) {
                    fields_line = Fields::default();
                    if !passes(filter, &mut fields_line, line)? {
                        continue;
                    }
                }
                if index >= output.offset {
                    output.add(line)?;
                }
                index += 1;
            }
        }
        if output.is_full() {
            return Ok(());
        }
        if scan.is_blocked {
            return Err(Unsupported);
        }
        let tail = &snapshot.tail;
        if !tail.is_empty() {
            let is_row = match condition {
                Some(filter) => passes(filter, &mut Fields::default(), tail)?,
                None => true,
            };
            if is_row && positions.count >= output.offset {
                output.add(tail)?;
            }
        }
        Ok(())
    }
}

/// Rows of a sorted file, which pass a filter
struct SortedFilter {
    /// Bit for each row in the original order
    bitmap: Vec<u64>,
    /// Positions in the sorted file
    positions: Positions,
    scanned_to: u64,
}

impl SortedFilter {
    fn new(file: &File, snapshot: &Snapshot, filter: &Condition, row_count: u64) -> Res<Self> {
        let mut bitmap = vec![0u64; row_count.div_ceil(64) as usize];
        let mut index = 0;
        let work = |block: &[u8], start: u64| -> Res<Vec<bool>> {
            let mut fields = Fields::default();
            lines_of(block, start)
                .map(|(_, line)| passes(filter, &mut fields, line))
                .collect()
        };
        let mut add = |passed: bool| {
            if passed {
                bitmap[(index / 64) as usize] |= 1 << (index % 64);
            }
            index += 1;
        };
        process_blocks(file, snapshot.start, snapshot.end, work, |result, _| {
            result?.into_iter().for_each(&mut add);
            Ok(true)
        })?;
        if index < row_count {
            let passed = passes(filter, &mut Fields::default(), &snapshot.tail)?;
            bitmap[(index / 64) as usize] |= u64::from(passed) << (index % 64);
        }
        Ok(SortedFilter {
            bitmap,
            positions: Positions::new(),
            scanned_to: 0,
        })
    }

    fn has(&self, record: &Record) -> bool {
        self.bitmap[(record.index / 64) as usize] >> (record.index % 64) & 1 == 1
    }
}

struct Sorted {
    version: u64,
    snapshot: Snapshot,
    path: PathBuf,
    row_count: u64,
    filters: Cache<SortedFilter>,
}

impl Sorted {
    fn read_rows(&mut self, file: &File, filter: Option<&str>, output: &mut Output) -> Res<()> {
        let sorted_file = File::open(&self.path)?;
        let count = self.row_count;
        let read_block = |start: u64| {
            read_records(
                &sorted_file,
                start,
                RECORDS_BLOCK.min(count - start) as usize,
            )
        };
        let mut records = vec![];
        match filter {
            None => {
                let end = output.end().min(count);
                if output.offset < end {
                    let size = (end - output.offset) as usize;
                    records = read_records(&sorted_file, output.offset, size)?;
                }
            }
            Some(text) => {
                let snapshot = &self.snapshot;
                let filter = self.filters.get(text, || {
                    SortedFilter::new(file, snapshot, &Condition::compile(text)?, count)
                })?;
                while filter.positions.count < output.end() && filter.scanned_to < count {
                    for record in read_block(filter.scanned_to)? {
                        if filter.has(&record) {
                            filter.positions.push(filter.scanned_to);
                        }
                        filter.scanned_to += 1;
                    }
                }
                if let Some((mut index, mut position)) = filter
                    .positions
                    .before(output.offset)
                    .filter(|_| output.offset < filter.positions.count)
                {
                    let end = output.end().min(filter.positions.count);
                    let mut block: Vec<Record> = vec![];
                    let mut block_start = position;
                    while index < end {
                        if let Some(known) = filter.positions.get(index) {
                            position = known;
                        }
                        if !(block_start..block_start + block.len() as u64).contains(&position) {
                            block_start = position;
                            block = read_block(position)?;
                        }
                        let record = block[(position - block_start) as usize];
                        position += 1;
                        if filter.has(&record) {
                            if index >= output.offset {
                                records.push(record);
                            }
                            index += 1;
                        }
                    }
                }
            }
        }
        let end = self.snapshot.end;
        let mut reader = LineReader::new(file, 0, end);
        for record in records {
            if record.position == end {
                output.add(&self.snapshot.tail)?;
                continue;
            }
            reader.seek(record.position);
            output.add(reader.next_line()?.ok_or(Unsupported)?.1)?;
        }
        Ok(())
    }
}

type SortSlot = Arc<Mutex<Option<Sorted>>>;

struct Datastore {
    source: Mutex<Source>,
    /// Sorting doesn't block reading of unsorted rows
    sorts: Mutex<Cache<SortSlot>>,
}

fn text<'a>(message: &'a Value, name: &str) -> Res<&'a str> {
    message[name].as_str().ok_or(Unsupported)
}

impl Datastore {
    fn new() -> Datastore {
        Datastore {
            source: Mutex::new(Source::new()),
            sorts: Mutex::new(Cache::new(MAX_CACHED_SORTS)),
        }
    }

    fn get_rows(&self, message: &Value) -> Res<Vec<u8>> {
        let mut output = Output {
            data: b"{\"rows\":[".to_vec(),
            count: 0,
            offset: message["offset"].as_u64().ok_or(Unsupported)?,
            limit: message["limit"].as_u64().ok_or(Unsupported)?,
        };
        let filter = message["filter"].as_str();
        let file = File::open(text(message, "file")?)?;
        let can_append = message["canAppend"] == true;
        let mut source = self.source.lock().unwrap();
        source.update(&file, can_append)?;
        if message["sort"].is_null() {
            source.read_rows(&file, filter, &mut output)?;
        } else {
            let snapshot = source.snapshot.clone();
            let version = source.version;
            drop(source);
            let path = text(message, "sortFile")?;
            let slot = self
                .sorts
                .lock()
                .unwrap()
                .get(path, || Ok(SortSlot::default()))?
                .clone();
            let mut slot = slot.lock().unwrap();
            // a concurrent request could already use a newer version
            if slot.as_ref().is_none_or(|x| x.version < version) {
                let columns = sort_columns(&message["sort"])?;
                *slot = None;
                let row_count = sort::sort(&file, &snapshot, &columns, path.as_ref())?;
                *slot = Some(Sorted {
                    version,
                    snapshot,
                    path: path.into(),
                    row_count,
                    filters: Cache::new(MAX_CACHED_FILTERS),
                });
            }
            let sorted = slot.as_mut().expect("sorted");
            sorted.read_rows(&file, filter, &mut output)?;
        }
        output.data.extend_from_slice(b"]");
        Ok(output.data)
    }

    /// Port of loadFieldValues from the controller jsldata.js
    fn load_field_values(&self, message: &Value) -> Res<Vec<u8>> {
        let field = text(message, "field")?;
        let search = NameFilter::new(message["search"].as_str().unwrap_or_default())?;
        let file = File::open(text(message, "file")?)?;
        let snapshot = {
            let mut source = self.source.lock().unwrap();
            source.update(&file, message["canAppend"] == true)?;
            source.snapshot.clone()
        };
        let work = |block: &[u8], start: u64| {
            let mut values = Values::default();
            let mut lines = lines_of(block, start);
            let is_blocked = lines
                .any(|(_, line)| values.add_row(line, field, &search).is_err() || values.is_full())
                && !values.is_full();
            (values, is_blocked)
        };
        let mut values = Values::default();
        process_blocks(&file, snapshot.start, snapshot.end, work, |result, _| {
            for (key, token) in result.0.items {
                values.add(key, token);
            }
            if values.is_full() {
                return Ok(false);
            }
            if result.1 {
                return Err(Unsupported);
            }
            Ok(true)
        })?;
        if !values.is_full() && !snapshot.tail.is_empty() {
            values.add_row(&snapshot.tail, field, &search)?;
        }
        let mut data = b"{\"rows\":[".to_vec();
        for (index, (_, token)) in values.items.iter().enumerate() {
            if index > 0 {
                data.push(b',');
            }
            match token {
                Some(token) => write!(data, "{{\"value\":{token}}}")?,
                None => data.extend_from_slice(b"{}"),
            }
        }
        data.push(b']');
        Ok(data)
    }
}

fn sort_columns(sort: &Value) -> Res<Vec<SortColumn>> {
    let column = |x: &Value| {
        Ok(SortColumn {
            name: text(x, "uniqueName")?.to_string(),
            is_ascending: x["order"] == "ASC",
        })
    };
    let items = sort.as_array().filter(|x| !x.is_empty());
    items.ok_or(Unsupported)?.iter().map(column).collect()
}

/// Port of filterName
struct NameFilter {
    factors: Vec<Vec<String>>,
}

impl NameFilter {
    fn new(filter: &str) -> Res<NameFilter> {
        let mut factors = vec![];
        for factor in filter.split(',').map(js_trim).filter(|x| !x.is_empty()) {
            let tokens = factor.split(' ').map(js_trim).filter(|x| !x.is_empty());
            let tokens: Vec<&str> = tokens.collect();
            // only capitals of the text are compared
            if tokens
                .iter()
                .any(|x| x.bytes().all(|x| x.is_ascii_uppercase()))
            {
                return Err(Unsupported);
            }
            factors.push(tokens.into_iter().map(str::to_uppercase).collect());
        }
        Ok(NameFilter { factors })
    }

    /// `token` is JSON of the value.
    fn matches(&self, value: &Js, token: Option<&str>) -> Res<bool> {
        if self.factors.is_empty() {
            return Ok(true);
        }
        // port of getSearchedText
        let text = match value {
            Js::Undefined | Js::Null => return Ok(false),
            Js::Obj(_) | Js::Arr(_) => token.unwrap_or_default().to_uppercase(),
            value => value.text()?.to_uppercase(),
        };
        let has_all = |tokens: &Vec<String>| tokens.iter().all(|x| text.contains(x.as_str()));
        Ok(self.factors.iter().any(has_all))
    }
}

/// Distinct values. Objects are always different, as in the JS class Set.
#[derive(Default)]
struct Values {
    /// Text for the comparison and JSON of the value, which is None for undefined
    items: Vec<(Option<String>, Option<String>)>,
}

impl Values {
    fn is_full(&self) -> bool {
        self.items.len() >= MAX_FIELD_VALUES
    }

    fn add(&mut self, key: Option<String>, token: Option<String>) {
        let is_known = key.is_some() && self.items.iter().any(|x| x.0 == key);
        if !is_known && !self.is_full() {
            self.items.push((key, token));
        }
    }

    fn add_row(&mut self, line: &[u8], field: &str, search: &NameFilter) -> Res<()> {
        let mut fields = Fields::default();
        fields.read_line(line)?;
        let token = fields.token(field)?;
        let value = token.map_or(Ok(Js::Undefined), Js::parse)?;
        if !search.matches(&value, token)? {
            return Ok(());
        }
        let key = match &value {
            Js::Undefined => Some("undefined".to_string()),
            Js::Null => Some("null".to_string()),
            Js::Str(text) => Some(format!("\"{text}")),
            Js::Obj(_) | Js::Arr(_) => None,
            value => Some(value.text()?.into_owned()),
        };
        // -0 is stored as 0
        let token = match &value {
            Js::Num(_) => key.clone(),
            _ => token.map(str::to_string),
        };
        self.add(key, token);
        Ok(())
    }
}

type Datastores = Mutex<HashMap<String, Arc<Datastore>>>;

fn process(datastore: &Datastore, message: &Value) -> Res<Vec<u8>> {
    match text(message, "msgtype")? {
        "getRows" => datastore.get_rows(message),
        "loadFieldValues" => datastore.load_field_values(message),
        "getRowsAt" => datastore.get_rows_at(message),
        "modifyFile" => datastore.modify_file(message),
        _ => Err(Unsupported),
    }
}

pub fn run() {
    let datastores = Datastores::default();
    for line in io::stdin().lock().split(b'\n') {
        let Ok(line) = line else { break };
        let message: Value = match serde_json::from_slice(&line) {
            Ok(message) => message,
            Err(err) => {
                ipc::log("error", &format!("DBGM-00000 Invalid message: {err}"));
                continue;
            }
        };
        let id = js_to_string(&message["datastore"]);
        let mut datastores = datastores.lock().unwrap();
        if message["msgtype"] == "close" {
            datastores.remove(&id);
            continue;
        }
        let datastore = datastores
            .entry(id)
            .or_insert_with(|| Arc::new(Datastore::new()))
            .clone();
        std::thread::spawn(move || {
            let msgid = &message["msgid"];
            match process(&datastore, &message) {
                Ok(mut response) => {
                    let end = format!(",\"msgtype\":\"response\",\"msgid\":{msgid}}}");
                    response.extend_from_slice(end.as_bytes());
                    ipc::send_raw(response);
                }
                Err(Unsupported) => {
                    ipc::send(json!({ "msgtype": "unsupported", "msgid": msgid }));
                }
            }
        });
    }
    // parent process closed the pipe or died
    std::process::exit(0);
}
