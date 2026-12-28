//! Rows from a JSON file with an array or an object, port of jsonReader. Only one row is kept in memory.

use std::fs::File;
use std::ops::Range;

use serde_json::{json, Value};

use super::{limit_rows, unsupported, FormatReader, TextInput};
use crate::copy::json::{normalize, string_token, unescape, Fields};
use crate::copy::readers::{stream_header, Output, OutputResult};
use crate::copy::CopyError;

/// Longer parts of the document are not returned in errors.
const MAX_ERROR_LENGTH: usize = 1024 * 1024;

pub struct JsonReader {
    input: TextInput,
    buffer: Vec<u8>,
    position: usize,
    /// Start of the current item or end of the last one, text before it is not needed
    item_start: usize,
    /// Text which can be used for errors instead of the text before `item_start`
    prefix: &'static str,

    is_object: bool,
    /// JSON token with the name of the property for keys of the object
    key_field: Vec<u8>,
    /// Path to the array or object with rows
    root_field: Option<String>,
    limit_rows: Option<u64>,
    has_header: bool,
    row_count: u64,
    fields: Fields,
}

/// Reading was finished or it has failed.
enum Stop {
    Limit,
    Error(CopyError),
}

impl From<CopyError> for Stop {
    fn from(err: CopyError) -> Self {
        Stop::Error(err)
    }
}

impl From<std::io::Error> for Stop {
    fn from(err: std::io::Error) -> Self {
        Stop::Error(err.into())
    }
}

type StepResult<T> = Result<T, Stop>;

impl JsonReader {
    pub fn new(file: File, options: &Value) -> JsonReader {
        let text = |name: &str| options[name].as_str().filter(|x| !x.is_empty());
        JsonReader {
            input: TextInput::new(file),
            buffer: vec![],
            position: 0,
            item_start: 0,
            prefix: "",
            is_object: options["jsonStyle"] == "object",
            key_field: string_token(text("keyField").unwrap_or("_key")),
            root_field: text("rootField").map(str::to_string),
            limit_rows: limit_rows(options),
            has_header: false,
            row_count: 0,
            fields: Fields::default(),
        }
    }

    fn fill(&mut self) -> StepResult<bool> {
        self.buffer.drain(..self.item_start);
        self.position -= self.item_start;
        self.item_start = 0;
        Ok(self.input.read(&mut self.buffer)?)
    }

    /// The next character which is not a white space
    fn peek(&mut self) -> StepResult<Option<u8>> {
        loop {
            while let Some(byte) = self.buffer.get(self.position) {
                if !matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                    return Ok(Some(*byte));
                }
                self.position += 1;
            }
            if !self.fill()? {
                return Ok(None);
            }
        }
    }

    /// Error is somewhere between `item_start` and the end of the buffer.
    fn invalid(&self) -> Stop {
        let text = &self.buffer[self.item_start..];
        if text.len() > MAX_ERROR_LENGTH {
            return CopyError::text("DBGM-00000 Invalid JSON").into();
        }
        let text = String::from_utf8_lossy(text);
        CopyError::InvalidJsonDocument(format!("{}{text}", self.prefix)).into()
    }

    /// Position of the next value, which is not checked
    fn value(&mut self) -> StepResult<Range<usize>> {
        let first = self.peek()?.ok_or_else(|| self.invalid())?;
        // the buffer can be moved
        let start = self.position - self.item_start;
        let mut depth = 0usize;
        let mut is_string = false;
        let is_simple = !matches!(first, b'"' | b'[' | b'{');
        loop {
            while let Some(byte) = self.buffer.get(self.position) {
                self.position += 1;
                if is_string {
                    match byte {
                        b'\\' => self.position += 1,
                        b'"' => is_string = false,
                        _ => continue,
                    }
                } else {
                    match byte {
                        b'"' if !is_simple => is_string = true,
                        b'[' | b'{' if !is_simple => depth += 1,
                        b']' | b'}' if !is_simple => depth = depth.saturating_sub(1),
                        b',' | b']' | b'}' | b' ' | b'\t' | b'\n' | b'\r' if is_simple => {
                            self.position -= 1;
                            return Ok(self.item_start + start..self.position);
                        }
                        _ => continue,
                    }
                }
                if depth == 0 && !is_string {
                    return Ok(self.item_start + start..self.position);
                }
            }
            if !self.fill()? {
                if is_simple {
                    return Ok(self.item_start + start..self.buffer.len());
                }
                self.position = self.position.min(self.buffer.len());
                return Err(self.invalid());
            }
        }
    }

    /// Calls `item` with the name and position of each value. The current character is a start of an object or an array.
    fn container(
        &mut self,
        mut item: impl FnMut(&mut Self, &str) -> StepResult<()>,
    ) -> StepResult<()> {
        let is_object = self.buffer[self.position] == b'{';
        let (start, start_with_item, end) = match is_object {
            true => ("{", "{\"\":\"\"", b'}'),
            false => ("[", "[\"\"", b']'),
        };
        self.position += 1;
        self.item_start = self.position;
        self.prefix = start;
        let mut index = 0u64;
        let mut is_finished = self.peek()? == Some(end);
        while !is_finished {
            let first = self.peek()?;
            if first.is_none() || first == Some(end) {
                return Err(self.invalid());
            }
            self.item_start = self.position;
            self.prefix = start;
            let mut name = index.to_string();
            index += 1;
            if is_object {
                if first != Some(b'"') {
                    return Err(self.invalid());
                }
                let key = self.value()?;
                let mut token = vec![];
                normalize(&mut token, &self.buffer[key]).map_err(|_| self.invalid())?;
                name = String::from_utf8_lossy(&token).into_owned();
                if self.peek()? != Some(b':') {
                    return Err(self.invalid());
                }
                self.position += 1;
            }
            item(self, &name)?;
            self.item_start = self.position;
            self.prefix = start_with_item;
            match self.peek()? {
                Some(b',') => self.position += 1,
                Some(x) if x == end => is_finished = true,
                _ => return Err(self.invalid()),
            }
        }
        self.position += 1;
        Ok(())
    }

    fn row(&mut self, name: &str, output: &mut Output) -> StepResult<()> {
        let range = self.value()?;
        if !std::mem::replace(&mut self.has_header, true) {
            let mut header = stream_header();
            header.insert("__isDynamicStructure".into(), json!(true));
            output.header(header)?;
        }
        let data = &mut output.batch.data;
        let start = data.len();
        if normalize(data, &self.buffer[range]).is_err() {
            data.truncate(start);
            return Err(self.invalid());
        }
        if self.is_object {
            spread(data, start);
            self.set_key(data, start, name)?;
        } else if data[start] != b'{' {
            data.truncate(start);
            // other rows were already written, eg. to a table
            return Err(match output.can_be_refused() {
                true => unsupported("row in JSON file is not an object"),
                false => CopyError::text("DBGM-00000 Row in JSON file is not an object"),
            }
            .into());
        }
        output.finish_row()?;
        self.row_count += 1;
        if self.limit_rows == Some(self.row_count) {
            return Err(Stop::Limit);
        }
        Ok(())
    }

    /// Adds the key of the row, or replaces the property with the same name.
    fn set_key(&mut self, data: &mut Vec<u8>, start: usize, name: &str) -> StepResult<()> {
        self.fields.read(&data[start..]);
        let has_index = self.key_field[1].is_ascii_digit();
        let is_changed = has_index
            || self
                .fields
                .get(&data[start..], &self.key_field, 0)
                .is_some();
        data.pop();
        if data.len() > start + 1 {
            data.push(b',');
        }
        data.extend_from_slice(&self.key_field);
        data.push(b':');
        data.extend_from_slice(name.as_bytes());
        data.push(b'}');
        if is_changed {
            let row = data.split_off(start);
            normalize(data, &row)
                .map_err(|_| CopyError::text("DBGM-00000 Unexpected format of a row"))?;
        }
        Ok(())
    }

    fn rows(&mut self, output: &mut Output) -> StepResult<()> {
        self.container(|reader, name| reader.row(name, output))
    }

    /// Finds rows in properties selected in the same way as by `pick` from the stream-json library.
    fn find_rows(&mut self, path: &str, filter: &str, output: &mut Output) -> StepResult<()> {
        let is_object = self.buffer[self.position] == b'{';
        self.container(|reader, name| {
            let name = match is_object {
                true => unescape(name.as_bytes()),
                false => name.into(),
            };
            let path = format!("{path}{name}");
            let nested_path = format!("{path}.");
            let first = reader.peek()?.unwrap_or_default();
            if path == filter || path.starts_with(&format!("{filter}.")) {
                if first == if reader.is_object { b'{' } else { b'[' } {
                    return reader.rows(output);
                }
                return Err(match output.can_be_refused() {
                    true => unsupported("unexpected type of the root field"),
                    false => CopyError::text("DBGM-00000 Unexpected type of the root field"),
                }
                .into());
            }
            if matches!(first, b'{' | b'[') && filter.starts_with(&nested_path) {
                return reader.find_rows(&nested_path, filter, output);
            }
            let range = reader.value()?;
            let mut ignored = vec![];
            normalize(&mut ignored, &reader.buffer[range]).map_err(|_| reader.invalid())?;
            Ok(())
        })
    }

    fn document(&mut self, output: &mut Output) -> StepResult<()> {
        let first = self.peek()?;
        match (self.root_field.take(), first) {
            (Some(filter), Some(b'{' | b'[')) => self.find_rows("", &filter, output)?,
            (None, Some(b'{')) if self.is_object => self.rows(output)?,
            (None, Some(b'[')) if !self.is_object => self.rows(output)?,
            _ => return Err(unsupported("unexpected type of the JSON document").into()),
        }
        self.item_start = self.position;
        self.prefix = "[]";
        if self.peek()?.is_some() {
            return Err(self.invalid());
        }
        Ok(())
    }
}

/// Changes a value to `{...value}`.
fn spread(data: &mut Vec<u8>, start: usize) {
    if data[start] == b'{' {
        return;
    }
    let value = data.split_off(start);
    data.push(b'{');
    let mut index = 0;
    let mut add = |item: &[u8]| {
        if index > 0 {
            data.push(b',');
        }
        data.extend_from_slice(format!("\"{index}\":").as_bytes());
        data.extend_from_slice(item);
        index += 1;
    };
    match value[0] {
        b'[' => {
            let items: Vec<&serde_json::value::RawValue> =
                serde_json::from_slice(&value).unwrap_or_default();
            items.iter().for_each(|x| add(x.get().as_bytes()));
        }
        // items are UTF-16 units
        b'"' => split_units(&value[1..value.len() - 1])
            .iter()
            .for_each(|x| add(format!("\"{x}\"").as_bytes())),
        _ => {}
    }
    data.push(b'}');
}

/// UTF-16 units in the content of a normalized JSON string
fn split_units(text: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(text);
    let mut res = vec![];
    let mut rest = text.as_ref();
    while let Some(character) = rest.chars().next() {
        let length = match rest.as_bytes() {
            [b'\\', b'u', ..] => 6,
            [b'\\', ..] => 2,
            _ => character.len_utf8(),
        };
        if character.len_utf16() == 2 {
            let units = character.encode_utf16(&mut [0; 2]).to_vec();
            res.extend(units.iter().map(|x| format!("\\u{x:04x}")));
        } else {
            res.push(rest[..length].to_string());
        }
        rest = &rest[length..];
    }
    res
}

impl FormatReader for JsonReader {
    fn read(mut self: Box<Self>, output: &mut Output) -> OutputResult {
        match self.document(output) {
            Ok(()) | Err(Stop::Limit) => Ok(()),
            Err(Stop::Error(err)) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spreads_values() {
        let text = |value: &str| {
            let mut data = format!("x{value}").into_bytes();
            spread(&mut data, 1);
            String::from_utf8(data).unwrap()[1..].to_string()
        };
        assert_eq!(text("{\"a\":1}"), "{\"a\":1}");
        assert_eq!(text("[1,\"]\",[2]]"), r#"{"0":1,"1":"]","2":[2]}"#);
        assert_eq!(
            text(r#""a\n\u0001é😀""#),
            r#"{"0":"a","1":"\n","2":"\u0001","3":"é","4":"\ud83d","5":"\ude00"}"#
        );
        assert_eq!(text("12"), "{}");
        assert_eq!(text("null"), "{}");
    }
}
