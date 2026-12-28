//! File formats, whose JS implementations are in libraries used by jsonReader and by plugins.

mod changes;
mod dbf;
mod json_document;
mod xlsx_reader;
mod xlsx_writer;
mod xml;
mod zip;

use std::fs::File;
use std::io::{self, Read};

use encoding_rs::{Decoder, UTF_8};
use serde_json::Value;

use super::readers::FormatReader;
use super::writers::{open_file, Writer};
use super::{CopyError, Parent};

const CHUNK_SIZE: usize = 256 * 1024;

fn unsupported(reason: &str) -> CopyError {
    CopyError::Unsupported(reason.to_string())
}

pub fn open_reader(name: &str, options: &Value) -> Result<Box<dyn FormatReader>, CopyError> {
    let file = File::open(options["fileName"].as_str().unwrap_or_default())?;
    Ok(match name {
        "xml" => Box::new(xml::XmlReader::new(file, options)),
        "json" => Box::new(json_document::JsonReader::new(file, options)),
        "dbf" => Box::new(dbf::DbfReader::new(file, options)?),
        "xlsx" => Box::new(xlsx_reader::XlsxReader::new(file, options)),
        "changes" => Box::new(changes::ChangesReader::new(file, options)?),
        other => return Err(unsupported(&format!("reader {other}"))),
    })
}

pub fn open_writer<'a>(
    name: &str,
    options: &Value,
    parent: &'a mut Parent,
) -> Result<Box<dyn Writer + 'a>, CopyError> {
    let file = open_file(options["fileName"].as_str().unwrap_or_default())?;
    Ok(match name {
        "xml" => Box::new(xml::XmlWriter::new(file, options, parent)?),
        "xlsx" => Box::new(xlsx_writer::XlsxWriter::new(file, parent)),
        other => return Err(unsupported(&format!("writer {other}"))),
    })
}

/// Rows can have the property `__isStreamHeader`.
pub fn can_contain_headers(options: &Value) -> bool {
    matches!(options["type"].as_str(), Some("xml" | "json" | "changes"))
}

fn limit_rows(options: &Value) -> Option<u64> {
    options["limitRows"].as_u64().filter(|x| *x > 0)
}

/// Text file read by parts, invalid characters are replaced in the same way as in JS.
struct TextInput {
    file: File,
    decoder: Decoder,
    raw: Vec<u8>,
    is_finished: bool,
}

impl TextInput {
    fn new(file: File) -> TextInput {
        TextInput {
            file,
            decoder: UTF_8.new_decoder_without_bom_handling(),
            raw: vec![0; CHUNK_SIZE],
            is_finished: false,
        }
    }

    /// Appends the next part, returns false at the end of the file.
    fn read(&mut self, buffer: &mut Vec<u8>) -> io::Result<bool> {
        if self.is_finished {
            return Ok(false);
        }
        let length = self.file.read(&mut self.raw)?;
        self.is_finished = length == 0;
        let start = buffer.len();
        let max_length = self.decoder.max_utf8_buffer_length(length).unwrap_or(0);
        buffer.resize(start + max_length, 0);
        let input = &self.raw[..length];
        let (_, _, written, _) =
            self.decoder
                .decode_to_utf8(input, &mut buffer[start..], self.is_finished);
        buffer.truncate(start + written);
        Ok(true)
    }
}

/// White space in JS, for which String.trim and \s are used
fn is_js_space(character: char) -> bool {
    match character {
        '\u{feff}' => true,
        '\u{85}' => false,
        _ => character.is_whitespace(),
    }
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_like_js() {
        assert_eq!(js_trim("\u{feff} \u{a0}\u{2003}a b\u{3000}\n"), "a b");
        assert_eq!(js_trim("\u{85}a\u{200b}"), "\u{85}a\u{200b}");
    }
}
