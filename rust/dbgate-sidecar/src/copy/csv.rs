//! Port of the `csv-parse` library for options used by the CSV plugin: values can be quoted, spaces before
//! values are ignored and an invalid file is an error.

use std::io::{self, Read};

const QUOTE: u8 = b'"';
const BOM: &[u8] = &[0xef, 0xbb, 0xbf];
const CHUNK_SIZE: usize = 256 * 1024;
/// Bytes needed after the current one, all compared sequences are shorter
const LOOK_AHEAD: usize = 4;

/// ECMAScript white space without ASCII characters
const UNICODE_SPACES: [char; 19] = [
    '\u{a0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}',
    '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200a}', '\u{2028}', '\u{2029}', '\u{202f}',
    '\u{205f}', '\u{3000}', '\u{feff}',
];

#[derive(Debug)]
pub enum CsvError {
    Io(io::Error),
    Invalid { code: &'static str, message: String },
}

impl From<io::Error> for CsvError {
    fn from(err: io::Error) -> Self {
        CsvError::Io(err)
    }
}

/// Values of one record
#[derive(Default)]
pub struct Record {
    data: Vec<u8>,
    ends: Vec<usize>,
}

impl Record {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn get(&self, index: usize) -> &[u8] {
        let start = if index > 0 { self.ends[index - 1] } else { 0 };
        &self.data[start..self.ends[index]]
    }

    fn field_start(&self) -> usize {
        self.ends.last().copied().unwrap_or(0)
    }

    fn is_field_empty(&self) -> bool {
        self.data.len() == self.field_start()
    }

    fn clear(&mut self) {
        self.data.clear();
        self.ends.clear();
    }
}

pub struct CsvParser<R> {
    input: R,
    is_input_finished: bool,
    buffer: Vec<u8>,
    position: usize,
    delimiter: u8,
    /// Detected from the first line
    record_delimiter: Option<&'static [u8]>,
    max_line: Option<u64>,
    line: u64,
    was_row_delimiter: bool,
    is_quoting: bool,
    was_quoting: bool,
    record_length: Option<usize>,
    is_finished: bool,
}

fn space_length(text: &[u8]) -> usize {
    match text[0] {
        b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => 1,
        0xc2 | 0xe1 | 0xe2 | 0xe3 | 0xef => UNICODE_SPACES
            .iter()
            .find(|x| text.starts_with(x.encode_utf8(&mut [0; 4]).as_bytes()))
            .map_or(0, |x| x.len_utf8()),
        _ => 0,
    }
}

impl<R: Read> CsvParser<R> {
    pub fn new(input: R, delimiter: u8, max_line: Option<u64>) -> CsvParser<R> {
        CsvParser {
            input,
            is_input_finished: false,
            buffer: vec![],
            position: 0,
            delimiter,
            record_delimiter: None,
            max_line,
            line: 1,
            was_row_delimiter: false,
            is_quoting: false,
            was_quoting: false,
            record_length: None,
            is_finished: false,
        }
    }

    /// Reads until there are at least `length` bytes after the current position or the input is finished.
    fn fill(&mut self, length: usize) -> io::Result<()> {
        while !self.is_input_finished && self.buffer.len() < self.position + length {
            self.buffer.drain(..self.position);
            self.position = 0;
            let count = (&mut self.input)
                .take(CHUNK_SIZE as u64)
                .read_to_end(&mut self.buffer)?;
            self.is_input_finished = count == 0;
        }
        Ok(())
    }

    fn record_delimiter_length(&mut self, position: usize) -> usize {
        let text = &self.buffer[position..];
        if self.record_delimiter.is_none() {
            self.record_delimiter = [&b"\r\n"[..], b"\n", b"\r"]
                .into_iter()
                .find(|x| text.starts_with(x));
        }
        self.record_delimiter
            .filter(|x| text.starts_with(x))
            .map_or(0, <[u8]>::len)
    }

    /// Returns false when there are no more records.
    pub fn read(&mut self, record: &mut Record) -> Result<bool, CsvError> {
        record.clear();
        if self.is_finished {
            return Ok(false);
        }
        if self.line == 1 && self.position == 0 && self.buffer.is_empty() {
            self.fill(BOM.len())?;
            if self.buffer.starts_with(BOM) {
                self.position = BOM.len();
            }
        }
        loop {
            self.fill(LOOK_AHEAD + 1)?;
            let Some(&byte) = self.buffer.get(self.position) else {
                break;
            };
            if self.was_row_delimiter {
                self.line += 1;
                self.was_row_delimiter = false;
            }
            if self.max_line.is_some_and(|x| self.line > x) {
                self.is_finished = true;
                return Ok(false);
            }
            if matches!(byte, b'\r' | b'\n') {
                self.was_row_delimiter = true;
            }

            if byte == QUOTE {
                self.quote(record)?;
                continue;
            }
            if !self.is_quoting {
                let length = self.record_delimiter_length(self.position);
                if length > 0 {
                    self.position += length;
                    self.finish_field(record);
                    self.check_length(record)?;
                    return Ok(true);
                }
                if byte == self.delimiter {
                    self.position += 1;
                    self.finish_field(record);
                    continue;
                }
                if record.is_field_empty() {
                    let length = space_length(&self.buffer[self.position..]);
                    if length > 0 {
                        self.position += length;
                        continue;
                    }
                }
            }
            // the rest of simple characters is copied at once
            let rest = &self.buffer[self.position..];
            let delimiter = self.delimiter;
            let length = 1 + rest[1..]
                .iter()
                .position(|x| matches!(*x, QUOTE | b'\r' | b'\n') || *x == delimiter)
                .unwrap_or(rest.len() - 1);
            // lines are counted at the start of the next step
            let length = if self.was_row_delimiter { 1 } else { length };
            record.data.extend_from_slice(&rest[..length]);
            self.position += length;
        }

        self.is_finished = true;
        if self.is_quoting {
            return Err(self.error(
                "CSV_QUOTE_NOT_CLOSED",
                "Quote Not Closed: the parsing is finished with an opening quote at line",
                "",
            ));
        }
        if !self.was_quoting && record.len() == 0 && record.is_field_empty() {
            return Ok(false);
        }
        self.finish_field(record);
        self.check_length(record)?;
        Ok(true)
    }

    fn quote(&mut self, record: &mut Record) -> Result<(), CsvError> {
        self.position += 1;
        if !self.is_quoting {
            if !record.is_field_empty() {
                let value = String::from_utf8_lossy(&record.data[record.field_start()..]);
                return Err(self.error(
                    "INVALID_OPENING_QUOTE",
                    &format!(
                        "Invalid Opening Quote: a quote is found on field {} at line",
                        record.len()
                    ),
                    &format!(", value is {}", serde_json::Value::from(value)),
                ));
            }
            self.is_quoting = true;
            return Ok(());
        }
        let next = self.buffer.get(self.position).copied();
        if next == Some(QUOTE) {
            record.data.push(QUOTE);
            self.position += 1;
            return Ok(());
        }
        let is_end = matches!(next, None | Some(0))
            || next == Some(self.delimiter)
            || self.record_delimiter_length(self.position) > 0;
        if !is_end {
            return Err(self.error(
                "CSV_INVALID_CLOSING_QUOTE",
                &format!(
                    "Invalid Closing Quote: got \"{}\" at line",
                    char::from(next.unwrap_or_default())
                ),
                " instead of delimiter, record delimiter, trimable character (if activated) or comment",
            ));
        }
        self.is_quoting = false;
        self.was_quoting = true;
        Ok(())
    }

    fn finish_field(&mut self, record: &mut Record) {
        record.ends.push(record.data.len());
        self.was_quoting = false;
    }

    fn check_length(&mut self, record: &Record) -> Result<(), CsvError> {
        let expected = *self.record_length.get_or_insert(record.len());
        if expected == record.len() {
            return Ok(());
        }
        Err(self.error(
            "CSV_RECORD_INCONSISTENT_FIELDS_LENGTH",
            &format!(
                "Invalid Record Length: expect {expected}, got {} on line",
                record.len()
            ),
            "",
        ))
    }

    fn error(&self, code: &'static str, start: &str, end: &str) -> CsvError {
        CsvError::Invalid {
            code,
            message: format!("{start} {}{end}", self.line),
        }
    }
}
