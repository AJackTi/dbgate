//! Sorting of rows. The result is only a file with positions of rows, so the data isn't copied. Memory is limited, sorted
//! runs which don't fit are stored in a temporary file.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use super::lines::{lines_of, process_blocks, read_exact_at, Snapshot};
use super::timsort;
use super::value::{check_json, compare_text, text_to_number, Fields, Js, Res, Unsupported};

/// The same number of rows is sorted at once in externalSort.js
const RUN_ROWS: usize = 50_000;
const MEMORY_LIMIT: usize = 256 * 1024 * 1024;
/// Limits text of keys in one run
const MAX_RUN_TEXT: usize = 1024 * 1024 * 1024;
const RECORD_SIZE: usize = 16;

pub struct SortColumn {
    pub name: String,
    pub is_ascending: bool,
}

#[derive(Debug)]
enum Key {
    /// NaN for undefined
    Number(f64),
    Text(Box<str>),
}

impl Key {
    fn new(value: Js) -> Res<Key> {
        Ok(match value.into_primitive()? {
            Js::Str(text) => {
                // number of a text is needed only for a comparison with other types, it must not fail then
                text_to_number(&text)?;
                Key::Text(text.into())
            }
            value => Key::Number(value.number()?),
        })
    }

    /// Values which cannot be compared are equal
    fn compare(&self, other: &Key) -> Ordering {
        let number = |x: &Key| match x {
            Key::Number(x) => *x,
            Key::Text(x) => text_to_number(x).unwrap_or(f64::NAN),
        };
        match (self, other) {
            (Key::Text(a), Key::Text(b)) => compare_text(a, b),
            _ => number(self)
                .partial_cmp(&number(other))
                .unwrap_or(Ordering::Equal),
        }
    }
}

fn compare_keys(a: &[Key], b: &[Key], columns: &[SortColumn]) -> Ordering {
    for ((a, b), column) in a.iter().zip(b).zip(columns) {
        let order = a.compare(b);
        if order.is_ne() {
            return if column.is_ascending {
                order
            } else {
                order.reverse()
            };
        }
    }
    Ordering::Equal
}

/// Position of a row in the source file and its index
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Record {
    pub position: u64,
    pub index: u64,
}

impl Record {
    fn to_bytes(self) -> [u8; RECORD_SIZE] {
        let mut res = [0; RECORD_SIZE];
        res[..8].copy_from_slice(&self.position.to_le_bytes());
        res[8..].copy_from_slice(&self.index.to_le_bytes());
        res
    }

    fn from_bytes(bytes: &[u8]) -> Record {
        let number = |x: &[u8]| u64::from_le_bytes(x.try_into().expect("8 bytes"));
        Record {
            position: number(&bytes[..8]),
            index: number(&bytes[8..16]),
        }
    }
}

/// Reads part of the sorted file
pub fn read_records(file: &File, start: u64, count: usize) -> io::Result<Vec<Record>> {
    let mut data = vec![0; count * RECORD_SIZE];
    read_exact_at(file, &mut data, start * RECORD_SIZE as u64)?;
    Ok(data.chunks(RECORD_SIZE).map(Record::from_bytes).collect())
}

#[derive(Default)]
struct Rows {
    positions: Vec<u64>,
    /// Keys of all rows, with the same number of keys for each of them
    keys: Vec<Key>,
    text_size: usize,
}

impl Rows {
    fn add<'a>(
        &mut self,
        fields: &mut Fields<'a>,
        line: &'a [u8],
        position: u64,
        columns: &[SortColumn],
    ) -> Res<()> {
        fields.read_line(line)?;
        for column in columns {
            let key = Key::new(fields.get(&column.name)?)?;
            if let Key::Text(text) = &key {
                self.text_size += text.len();
            }
            self.keys.push(key);
        }
        self.positions.push(position);
        Ok(())
    }

    fn memory(&self) -> usize {
        self.text_size
            + self.keys.len() * size_of::<Key>()
            + self.positions.len() * (size_of::<u64>() + size_of::<u32>())
    }
}

/// Sorted rows in memory
struct Run {
    rows: Rows,
    first_index: u64,
    order: Vec<u32>,
}

impl Run {
    fn new(rows: Rows, first_index: u64, columns: &[SortColumn]) -> Run {
        let count = columns.len();
        let keys = |x: u32| &rows.keys[x as usize * count..][..count];
        let mut order: Vec<u32> = (0..rows.positions.len() as u32).collect();
        timsort::sort_by(&mut order, |a, b| compare_keys(keys(a), keys(b), columns));
        Run {
            rows,
            first_index,
            order,
        }
    }

    fn record(&self, position: usize) -> Record {
        let row = self.order[position];
        Record {
            position: self.rows.positions[row as usize],
            index: self.first_index + u64::from(row),
        }
    }

    fn keys(&self, position: usize) -> &[Key] {
        let count = self.rows.keys.len() / self.order.len();
        &self.rows.keys[self.order[position] as usize * count..][..count]
    }

    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        for position in 0..self.order.len() {
            out.write_all(&self.record(position).to_bytes())?;
            for key in self.keys(position) {
                match key {
                    Key::Number(x) => {
                        out.write_all(&[0])?;
                        out.write_all(&x.to_le_bytes())?;
                    }
                    Key::Text(x) => {
                        out.write_all(&[1])?;
                        out.write_all(&(x.len() as u64).to_le_bytes())?;
                        out.write_all(x.as_bytes())?;
                    }
                }
            }
        }
        Ok(())
    }
}

struct FileRange<'a> {
    file: &'a File,
    position: u64,
    end: u64,
}

impl Read for FileRange<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let size = (self.end - self.position).min(buffer.len() as u64) as usize;
        read_exact_at(self.file, &mut buffer[..size], self.position)?;
        self.position += size as u64;
        Ok(size)
    }
}

/// Reads a run which was stored to the temporary file
struct StoredRun<'a> {
    input: BufReader<FileRange<'a>>,
    remaining: usize,
    record: Record,
    keys: Vec<Key>,
}

impl StoredRun<'_> {
    fn advance(&mut self) -> Res<bool> {
        if self.remaining == 0 {
            return Ok(false);
        }
        self.remaining -= 1;
        let mut record = [0; RECORD_SIZE];
        self.input.read_exact(&mut record)?;
        self.record = Record::from_bytes(&record);
        for key in &mut self.keys {
            let mut header = [0; 9];
            self.input.read_exact(&mut header)?;
            let value: [u8; 8] = header[1..].try_into().expect("8 bytes");
            *key = if header[0] == 0 {
                Key::Number(f64::from_le_bytes(value))
            } else {
                let mut text = vec![0; u64::from_le_bytes(value) as usize];
                self.input.read_exact(&mut text)?;
                Key::Text(String::from_utf8(text).map_err(|_| Unsupported)?.into())
            };
        }
        Ok(true)
    }
}

enum Source<'a> {
    Memory(Run, usize),
    Stored(StoredRun<'a>),
}

impl Source<'_> {
    fn record(&self) -> Record {
        match self {
            Source::Memory(run, position) => run.record(*position),
            Source::Stored(run) => run.record,
        }
    }

    fn keys(&self) -> &[Key] {
        match self {
            Source::Memory(run, position) => run.keys(*position),
            Source::Stored(run) => &run.keys,
        }
    }

    fn advance(&mut self) -> Res<bool> {
        match self {
            Source::Memory(run, position) => {
                *position += 1;
                Ok(*position < run.order.len())
            }
            Source::Stored(run) => run.advance(),
        }
    }
}

struct StoredRuns {
    file: BufWriter<File>,
    /// Range in the file and number of rows
    ranges: Vec<(u64, u64, usize)>,
    end: u64,
}

struct Sorter<'a> {
    columns: &'a [SortColumn],
    temp_path: &'a Path,
    memory_limit: usize,
    row_count: u64,
    rows: Rows,
    /// Rows which are not sorted yet with index of the first row
    pending: Vec<(Rows, u64)>,
    runs: Vec<Run>,
    stored: Option<StoredRuns>,
    memory: usize,
}

struct CountingWriter<'a, W> {
    inner: &'a mut W,
    count: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let size = self.inner.write(data)?;
        self.count += size as u64;
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Sorter<'_> {
    fn add(&mut self, rows: Rows) -> Res<()> {
        let key_count = self.columns.len();
        let mut keys = rows.keys.into_iter();
        let mut positions = &rows.positions[..];
        while !positions.is_empty() {
            let space = RUN_ROWS - self.rows.positions.len();
            let (added, rest) = positions.split_at(space.min(positions.len()));
            positions = rest;
            self.rows.positions.extend_from_slice(added);
            for key in keys.by_ref().take(added.len() * key_count) {
                if let Key::Text(text) = &key {
                    self.rows.text_size += text.len();
                }
                self.rows.keys.push(key);
            }
            if self.rows.text_size > MAX_RUN_TEXT {
                return Err(Unsupported);
            }
            if self.rows.positions.len() == RUN_ROWS {
                self.finish_rows()?;
            }
        }
        Ok(())
    }

    fn finish_rows(&mut self) -> Res<()> {
        let rows = std::mem::take(&mut self.rows);
        let first_index = self.row_count;
        self.row_count += rows.positions.len() as u64;
        if !rows.positions.is_empty() {
            self.memory += rows.memory();
            self.pending.push((rows, first_index));
        }
        if self.pending.len() >= super::lines::thread_count() || self.memory > self.memory_limit {
            self.sort_pending()?;
        }
        Ok(())
    }

    fn sort_pending(&mut self) -> Res<()> {
        let columns = self.columns;
        let pending = std::mem::take(&mut self.pending);
        let runs: Vec<Run> = std::thread::scope(|scope| {
            let threads: Vec<_> = pending
                .into_iter()
                .map(|(rows, index)| scope.spawn(move || Run::new(rows, index, columns)))
                .collect();
            let runs = threads.into_iter().map(|x| x.join().expect("thread"));
            runs.collect()
        });
        self.runs.extend(runs);
        if self.memory > self.memory_limit {
            self.store_runs()?;
        }
        Ok(())
    }

    fn store_runs(&mut self) -> Res<()> {
        if self.stored.is_none() {
            let mut options = File::options();
            let options = options.read(true).write(true).create(true).truncate(true);
            self.stored = Some(StoredRuns {
                file: BufWriter::with_capacity(256 * 1024, options.open(self.temp_path)?),
                ranges: vec![],
                end: 0,
            });
        }
        let stored = self.stored.as_mut().expect("created");
        for run in self.runs.drain(..) {
            let mut writer = CountingWriter {
                inner: &mut stored.file,
                count: 0,
            };
            run.write(&mut writer)?;
            let start = stored.end;
            stored.end += writer.count;
            stored.ranges.push((start, stored.end, run.order.len()));
        }
        self.memory = 0;
        Ok(())
    }

    fn merge(mut self, out: &mut impl Write) -> Res<()> {
        self.finish_rows()?;
        self.sort_pending()?;
        let mut stored_file = None;
        let mut ranges = vec![];
        if let Some(stored) = self.stored {
            stored_file = Some(stored.file.into_inner().map_err(|_| Unsupported)?);
            ranges = stored.ranges;
        }
        let mut sources: Vec<Source> = vec![];
        let buffer_size = (self.memory_limit / ranges.len().max(1)).clamp(4096, 256 * 1024);
        for (position, end, remaining) in ranges {
            let range = FileRange {
                file: stored_file.as_ref().expect("stored runs"),
                position,
                end,
            };
            let mut run = StoredRun {
                input: BufReader::with_capacity(buffer_size, range),
                remaining,
                record: Record {
                    position: 0,
                    index: 0,
                },
                keys: self.columns.iter().map(|_| Key::Number(0.0)).collect(),
            };
            run.advance()?;
            sources.push(Source::Stored(run));
        }
        sources.extend(self.runs.into_iter().map(|x| Source::Memory(x, 0)));
        merge_sources(sources, self.columns, out)
    }
}

/// Equal rows stay in the original order. In JS it is random, when they are in different runs.
fn merge_sources(
    mut sources: Vec<Source>,
    columns: &[SortColumn],
    out: &mut impl Write,
) -> Res<()> {
    fn sift_down(heap: &mut [usize], mut index: usize, is_less: impl Fn(usize, usize) -> bool) {
        loop {
            let mut min = index;
            for child in [2 * index + 1, 2 * index + 2] {
                if child < heap.len() && is_less(heap[child], heap[min]) {
                    min = child;
                }
            }
            if min == index {
                return;
            }
            heap.swap(index, min);
            index = min;
        }
    }
    let is_less = |sources: &[Source], a: usize, b: usize| {
        compare_keys(sources[a].keys(), sources[b].keys(), columns)
            .then(a.cmp(&b))
            .is_lt()
    };
    let mut heap: Vec<usize> = (0..sources.len()).collect();
    for index in (0..heap.len() / 2).rev() {
        sift_down(&mut heap, index, |a, b| is_less(&sources, a, b));
    }
    while let Some(&source) = heap.first() {
        out.write_all(&sources[source].record().to_bytes())?;
        if !sources[source].advance()? {
            heap.swap_remove(0);
        }
        sift_down(&mut heap, 0, |a, b| is_less(&sources, a, b));
    }
    Ok(())
}

/// Returns whether the last line without a line break is a row. JS ignores it, when it is not complete.
fn is_tail_row(snapshot: &Snapshot) -> Res<bool> {
    let tail = &snapshot.tail;
    if tail.is_empty() {
        return Ok(false);
    }
    let text = String::from_utf8_lossy(tail);
    if check_json(text.as_bytes()).is_err() {
        // limits of the check are different than in JS
        return if tail.len() > 1024 * 1024 || text.ends_with('}') {
            Err(Unsupported)
        } else {
            Ok(false)
        };
    }
    if matches!(text, std::borrow::Cow::Owned(_)) {
        return Err(Unsupported);
    }
    Ok(true)
}

fn sort_with_limit(
    file: &File,
    snapshot: &Snapshot,
    columns: &[SortColumn],
    path: &Path,
    memory_limit: usize,
) -> Res<u64> {
    let temp_path = path.with_extension("tmp");
    let mut sorter = Sorter {
        columns,
        temp_path: &temp_path,
        memory_limit,
        row_count: 0,
        rows: Rows::default(),
        pending: vec![],
        runs: vec![],
        stored: None,
        memory: 0,
    };
    let work = |block: &[u8], start: u64| -> Res<Rows> {
        let mut rows = Rows::default();
        let mut fields = Fields::default();
        for (position, line) in lines_of(block, start) {
            rows.add(&mut fields, line, position, columns)?;
        }
        Ok(rows)
    };
    let mut row_count = 0;
    let result = (|| {
        process_blocks(file, snapshot.start, snapshot.end, work, |rows, _| {
            let rows = rows?;
            row_count += rows.positions.len() as u64;
            sorter.add(rows)?;
            Ok(true)
        })?;
        if is_tail_row(snapshot)? {
            let mut rows = Rows::default();
            rows.add(
                &mut Fields::default(),
                &snapshot.tail,
                snapshot.end,
                columns,
            )?;
            row_count += 1;
            sorter.add(rows)?;
        }
        let mut out = BufWriter::with_capacity(256 * 1024, File::create(path)?);
        sorter.merge(&mut out)?;
        out.flush()?;
        Ok(row_count)
    })();
    let _ = std::fs::remove_file(&temp_path);
    result
}

/// Writes records of all rows to the file `path` and returns number of rows
pub fn sort(file: &File, snapshot: &Snapshot, columns: &[SortColumn], path: &Path) -> Res<u64> {
    sort_with_limit(file, snapshot, columns, path, MEMORY_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_runs() {
        let directory = std::env::temp_dir().join(format!("sidecar-sort-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("source.jsonl");
        let mut text = String::new();
        let mut expected = vec![];
        for index in 0..230_123u64 {
            let value = index.wrapping_mul(7919) % 1000;
            expected.push((value.to_string(), index));
            text.push_str(&format!("{{\"a\":\"{value}\",\"b\":{index}}}\n"));
        }
        // the last line without a line break
        text.pop();
        std::fs::write(&source, text).unwrap();
        expected.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let columns = [SortColumn {
            name: "a".into(),
            is_ascending: false,
        }];
        let file = File::open(&source).unwrap();
        let mut snapshot = Snapshot::empty();
        snapshot.update(&file, false).unwrap();
        for memory_limit in [MEMORY_LIMIT, 5_000_000, 1000] {
            let path = directory.join("sorted.idx");
            let count = sort_with_limit(&file, &snapshot, &columns, &path, memory_limit).unwrap();
            assert_eq!(count as usize, expected.len());
            let records = read_records(&File::open(&path).unwrap(), 0, expected.len()).unwrap();
            let indexes: Vec<u64> = records.iter().map(|x| x.index).collect();
            assert!(indexes.iter().eq(expected.iter().map(|x| &x.1)));
            assert!(!path.with_extension("tmp").exists());
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
