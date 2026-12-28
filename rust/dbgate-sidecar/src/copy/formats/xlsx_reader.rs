//! Rows of a sheet in XLSX file. The `xlsx` library used in JS parses files by regular expressions and it accepts nearly
//! everything, so only the usual structure is supported here and anything else is left to the JS implementation. Rows
//! are sent after the whole sheet is read, so nothing is written yet when it is refused.

use std::fs::File;
use std::io::Read;

use regex_lite::Regex;
use serde_json::{json, Value};

use super::zip::ZipFile;
use super::{js_trim, limit_rows, unsupported, FormatReader, CHUNK_SIZE};
use crate::copy::json::{normalize, property_order, string_token, unescape, UNDEFINED};
use crate::copy::readers::{stream_header, Output, OutputResult};
use crate::copy::CopyError;
use crate::rows::write_json_string;

const MAX_COLUMNS: usize = 16384;
/// Length of text after `<dimension`, in which the range is searched
const DIMENSION_LENGTH: usize = 50;

pub struct XlsxReader {
    file: File,
    sheet_name: String,
    skip_rows: usize,
    limit_rows: Option<u64>,
    /// Missing values are omitted from rows
    omits_undefined: bool,
}

type XlsxResult<T> = Result<T, CopyError>;

fn unexpected() -> CopyError {
    unsupported("unexpected content of XLSX file")
}

#[derive(Default)]
struct Tag<'a> {
    name: &'a str,
    attributes: Vec<(&'a str, &'a str)>,
    is_closed: bool,
}

impl<'a> Tag<'a> {
    /// `text` is without < and >
    fn parse(text: &'a [u8]) -> XlsxResult<Tag<'a>> {
        let text = std::str::from_utf8(text).map_err(|_| unexpected())?;
        let is_space = |x: char| matches!(x, ' ' | '\r' | '\n');
        let (text, is_closed) = match text.strip_suffix('/') {
            Some(text) => (text, true),
            None => (text, false),
        };
        let (name, mut rest) = text.split_once(is_space).unwrap_or((text, ""));
        let is_name = |x: &str| {
            let is_valid = |x: u8| x.is_ascii_alphanumeric() || matches!(x, b':' | b'_' | b'-');
            !x.is_empty() && x.bytes().all(is_valid)
        };
        if !is_name(name.strip_prefix('/').unwrap_or(name)) {
            return Err(unexpected());
        }
        let mut attributes: Vec<(&str, &str)> = vec![];
        loop {
            rest = rest.trim_start_matches(is_space);
            if rest.is_empty() {
                break;
            }
            let (name, value) = rest.split_once("=\"").ok_or_else(unexpected)?;
            let (value, next) = value.split_once('"').ok_or_else(unexpected)?;
            let is_next_valid = next.is_empty() || next.starts_with(is_space);
            if !is_name(name) || value.contains(['<', '>']) || !is_next_valid {
                return Err(unexpected());
            }
            attributes.push((name, value));
            rest = next;
        }
        Ok(Tag {
            name,
            attributes,
            is_closed,
        })
    }

    fn get(&self, name: &str) -> Option<&'a str> {
        self.attributes.iter().find(|x| x.0 == name).map(|x| x.1)
    }

    /// The same attributes with namespaces would replace each other in JS.
    fn has_unique_attributes(&self) -> bool {
        let local = |x: &(&'a str, &'a str)| x.0.rsplit(':').next().map(str::to_lowercase);
        let names: Vec<_> = self.attributes.iter().map(local).collect();
        (1..names.len()).all(|x| !names[..x].contains(&names[x]))
    }
}

/// XML document read by parts
struct XmlInput {
    reader: Box<dyn Read>,
    buffer: Vec<u8>,
    position: usize,
}

impl XmlInput {
    fn new(reader: Box<dyn Read>) -> XlsxResult<XmlInput> {
        let mut res = XmlInput {
            reader,
            buffer: vec![],
            position: 0,
        };
        while res.buffer.len() < 3 && res.fill(0)? {}
        if res.buffer.starts_with(b"\xef\xbb\xbf") {
            res.position = 3;
        }
        Ok(res)
    }

    /// Keeps text from the position `start`, which is then at the beginning of the buffer.
    fn fill(&mut self, start: usize) -> XlsxResult<bool> {
        self.buffer.drain(..start);
        self.position -= start;
        let input = (&mut self.reader).take(CHUNK_SIZE as u64);
        let count = { input }.read_to_end(&mut self.buffer);
        Ok(count.map_err(|_| unexpected())? > 0)
    }

    /// Text before `end`, which is skipped
    fn read_until(&mut self, end: u8) -> XlsxResult<&[u8]> {
        let mut searched = self.position;
        loop {
            let found = self.buffer[searched..].iter().position(|x| *x == end);
            if let Some(length) = found {
                let start = self.position;
                self.position = searched + length + 1;
                return Ok(&self.buffer[start..searched + length]);
            }
            searched = self.buffer.len() - self.position;
            if !self.fill(self.position)? {
                return Err(unexpected());
            }
        }
    }

    /// Next tag, there can be only white space before it.
    fn tag(&mut self) -> XlsxResult<Tag<'_>> {
        let text = self.read_until(b'<')?;
        if !text.iter().all(u8::is_ascii_whitespace) {
            return Err(unexpected());
        }
        self.tag_content()
    }

    /// Rest of the tag after <
    fn tag_content(&mut self) -> XlsxResult<Tag<'_>> {
        Tag::parse(self.read_until(b'>')?)
    }

    fn skip_declaration(&mut self) -> XlsxResult<()> {
        while self.buffer.len() < self.position + 5 {
            if !self.fill(self.position)? {
                return Err(unexpected());
            }
        }
        if self.buffer[self.position..].starts_with(b"<?xml") {
            self.read_until(b'>')?;
        }
        Ok(())
    }
}

/// Calls `callback` for all tags.
fn for_each_tag(text: &str, mut callback: impl FnMut(Tag) -> XlsxResult<()>) -> XlsxResult<()> {
    let mut rest = text;
    while let Some((_, next)) = rest.split_once('<') {
        let (tag, next) = next.split_once('>').ok_or_else(unexpected)?;
        rest = next;
        if !tag.starts_with('?') {
            callback(Tag::parse(tag.as_bytes())?)?;
        }
    }
    Ok(())
}

/// Port of `unescapexml`. Characters are bytes at this moment in JS, when `is_binary` is set.
fn unescape_xml(text: &str, is_binary: bool) -> XlsxResult<String> {
    let character = |digits: &str, radix: u32| {
        u32::from_str_radix(digits, radix)
            .ok()
            .filter(|x| *x < if is_binary { 0x80 } else { 0x10000 })
            .and_then(char::from_u32)
            .ok_or_else(unexpected)
    };
    let mut decoded = String::new();
    let mut rest = text;
    while let Some((start, next)) = rest.split_once('&') {
        let (entity, next) = next.split_once(';').ok_or_else(unexpected)?;
        decoded.push_str(start);
        decoded.push(match (entity, entity.strip_prefix('#')) {
            ("quot", _) => '"',
            ("apos", _) => '\'',
            ("gt", _) => '>',
            ("lt", _) => '<',
            ("amp", _) => '&',
            (_, Some(code)) => match code.strip_prefix('x') {
                Some(code) => character(code, 16)?,
                None => character(code, 10)?,
            },
            _ => return Err(unexpected()),
        });
        rest = next;
    }
    decoded.push_str(rest);

    // _x0041_
    let mut res = String::new();
    let mut rest = decoded.as_str();
    while let Some(index) = rest.find('_') {
        let code = match rest[index..].as_bytes() {
            [b'_', b'x' | b'X', digits @ ..] if digits.get(4) == Some(&b'_') => {
                std::str::from_utf8(&digits[..4])
                    .ok()
                    .filter(|x| x.bytes().all(|x| x.is_ascii_hexdigit()))
            }
            _ => None,
        };
        let length = match code {
            Some(code) => {
                res.push_str(&rest[..index]);
                res.push(character(code, 16)?);
                index + 7
            }
            None => {
                res.push_str(&rest[..index + 1]);
                index + 1
            }
        };
        rest = &rest[length..];
    }
    res.push_str(rest);
    Ok(res)
}

fn text_token(text: &[u8], is_binary: bool) -> XlsxResult<Vec<u8>> {
    let text = std::str::from_utf8(text).map_err(|_| unexpected())?;
    let mut token = Vec::with_capacity(text.len() + 2);
    if text.contains(['&', '_']) {
        write_json_string(&mut token, &unescape_xml(text, is_binary)?);
    } else {
        write_json_string(&mut token, text);
    }
    Ok(token)
}

/// Content of `si` or `is` up to the closing tag, the opening one was already read.
fn rich_text(input: &mut XmlInput, end: &str) -> XlsxResult<Vec<u8>> {
    let mut text: Vec<u8> = vec![];
    let mut is_plain = None;
    let mut is_in_run = false;
    // properties of a run
    let mut ignored_depth = 0;
    loop {
        let tag = input.tag()?;
        let (name, is_closed) = (tag.name, tag.is_closed);
        if ignored_depth > 0 {
            match name.starts_with('/') {
                true => ignored_depth -= 1,
                false => ignored_depth += usize::from(!is_closed),
            }
            continue;
        }
        if name == end {
            return match is_plain {
                Some(_) => text_token(&text, false),
                None => Err(unexpected()),
            };
        }
        match (name, is_plain) {
            // the first plain text is the whole value, eg. phonetic text can follow
            ("t", _) if !is_closed => {
                let is_ignored = is_plain == Some(true);
                if !is_in_run && is_plain == Some(false) {
                    return Err(unexpected());
                }
                is_plain.get_or_insert(true);
                let content = input.read_until(b'<')?;
                if !is_ignored {
                    text.extend_from_slice(content);
                }
                if input.tag_content()?.name != "/t" {
                    return Err(unexpected());
                }
            }
            ("r", None | Some(false)) if !is_closed && !is_in_run => {
                is_plain = Some(false);
                is_in_run = true;
            }
            ("/r", Some(false)) => is_in_run = false,
            ("rPr", Some(false)) if is_in_run => ignored_depth += usize::from(!is_closed),
            ("phoneticPr", _) if is_closed => {}
            ("rPh" | "/rPh", Some(true)) => {}
            _ => return Err(unexpected()),
        }
    }
}

/// JSON tokens of shared strings
#[derive(Default)]
struct SharedStrings {
    data: Vec<u8>,
    ends: Vec<usize>,
}

impl SharedStrings {
    fn read(input: &mut XmlInput) -> XlsxResult<SharedStrings> {
        let mut res = SharedStrings::default();
        input.skip_declaration()?;
        let tag = input.tag()?;
        if tag.name != "sst" {
            return Err(unexpected());
        }
        if tag.is_closed {
            return Ok(res);
        }
        loop {
            let tag = input.tag()?;
            match tag.name {
                "si" if !tag.is_closed && tag.attributes.is_empty() => {}
                "/sst" => return Ok(res),
                _ => return Err(unexpected()),
            }
            res.data.extend_from_slice(&rich_text(input, "/si")?);
            res.ends.push(res.data.len());
        }
    }

    fn get(&self, index: usize) -> Option<&[u8]> {
        let end = *self.ends.get(index)?;
        let start = index.checked_sub(1).map_or(0, |x| self.ends[x]);
        Some(&self.data[start..end])
    }
}

/// Zero based positions, both ends are included
#[derive(Clone, Copy, Debug, PartialEq)]
struct SheetRange {
    start: (usize, usize),
    end: (usize, usize),
}

/// Row and column
fn parse_cell(text: &str) -> Option<(usize, usize)> {
    let length = text.bytes().take_while(u8::is_ascii_uppercase).count();
    let (letters, digits) = text.split_at(length);
    let is_valid = (1..=3).contains(&length)
        && (1..=7).contains(&digits.len())
        && !digits.starts_with('0')
        && digits.bytes().all(|x| x.is_ascii_digit());
    let column = letters
        .bytes()
        .fold(0, |x, y| 26 * x + usize::from(y - b'A') + 1);
    is_valid.then(|| (digits.parse().unwrap_or(1) - 1, column - 1))
}

fn parse_range(text: &str) -> Option<SheetRange> {
    let (start, end) = text.split_once(':')?;
    Some(SheetRange {
        start: parse_cell(start)?,
        end: parse_cell(end)?,
    })
}

/// Values of one row
#[derive(Default)]
struct Cells {
    data: Vec<u8>,
    /// Positions of JSON tokens by column
    ranges: Vec<Option<(usize, usize)>>,
}

impl Cells {
    fn clear(&mut self) {
        self.data.clear();
        self.ranges.clear();
    }

    fn set(&mut self, column: usize, token: &[u8]) {
        if self.ranges.len() <= column {
            self.ranges.resize(column + 1, None);
        }
        let start = self.data.len();
        self.data.extend_from_slice(token);
        self.ranges[column] = Some((start, self.data.len()));
    }

    fn get(&self, column: usize) -> Option<&[u8]> {
        let (start, end) = (*self.ranges.get(column)?)?;
        Some(&self.data[start..end])
    }
}

/// Position of the used cells, when it is not in the file
struct GuessedRange {
    range: SheetRange,
    is_empty: bool,
}

impl GuessedRange {
    fn add(&mut self, row: usize, column: usize) {
        let SheetRange { start, end } = self.range;
        self.range = SheetRange {
            start: (start.0.min(row), start.1.min(column)),
            end: (end.0.max(row), end.1.max(column)),
        };
        self.is_empty = false;
    }
}

fn cell_value(
    tag_type: Option<&str>,
    text: Option<&[u8]>,
    strings: &SharedStrings,
) -> XlsxResult<Option<Vec<u8>>> {
    let text = text.filter(|x| !x.is_empty());
    let is_number = |x: &[u8]| x.iter().all(u8::is_ascii_digit);
    Ok(Some(match (tag_type.unwrap_or("n"), text) {
        ("str", None) => b"\"\"".to_vec(),
        ("str", Some(text)) => text_token(text, true)?,
        ("n" | "s", None) => return Ok(None),
        ("n", Some(text)) => {
            let mut token = vec![];
            // the first characters exclude other JSON values
            let is_valid = text
                .iter()
                .all(|x| x.is_ascii_digit() || matches!(x, b'-' | b'+' | b'.' | b'e' | b'E'));
            if !is_valid || normalize(&mut token, text).is_err() || token == b"null" {
                return Err(unexpected());
            }
            token
        }
        ("s", Some(text)) if is_number(text) => {
            let index = std::str::from_utf8(text).ok().and_then(|x| x.parse().ok());
            let token = index.and_then(|x| strings.get(x));
            token.ok_or_else(unexpected)?.to_vec()
        }
        ("b", Some(b"1" | b"true")) => b"true".to_vec(),
        ("b", Some(b"0" | b"false")) => b"false".to_vec(),
        // it is the only error with a value in JS
        ("e", Some(b"#NULL!")) => b"null".to_vec(),
        ("e", Some(text)) if !text.contains(&b'&') => return Ok(None),
        _ => return Err(unexpected()),
    }))
}

struct Sheet<'a> {
    input: XmlInput,
    strings: &'a SharedStrings,
    range: Option<SheetRange>,
    guess: GuessedRange,
}

impl<'a> Sheet<'a> {
    fn new(mut input: XmlInput, strings: &'a SharedStrings) -> XlsxResult<Sheet<'a>> {
        input.skip_declaration()?;
        if input.tag()?.name != "worksheet" {
            return Err(unexpected());
        }
        Ok(Sheet {
            input,
            strings,
            range: None,
            guess: GuessedRange {
                range: SheetRange {
                    start: (usize::MAX, usize::MAX),
                    end: (0, 0),
                },
                is_empty: true,
            },
        })
    }

    /// Finds the start of rows. Returns false when there are no rows.
    fn read_start(&mut self) -> XlsxResult<bool> {
        let pattern = Regex::new(r#""(\w*:\w*)""#).expect("valid expression");
        loop {
            let tag = self.input.tag()?;
            match tag.name {
                "sheetData" => return Ok(!tag.is_closed),
                "/worksheet" => return Err(unexpected()),
                "dimension" => {
                    let is_valid = tag.is_closed && tag.attributes.len() == 1;
                    let reference = tag.get("ref").filter(|_| is_valid);
                    let reference = reference.ok_or_else(unexpected)?.to_string();
                    if reference.contains(':') {
                        let range = parse_range(&reference).ok_or_else(unexpected)?;
                        if range.start.0 <= range.end.0 && range.start.1 <= range.end.1 {
                            self.range = Some(range);
                        }
                        continue;
                    }
                    // the text after the tag is searched too
                    let position = self.input.position;
                    while self.input.buffer.len() < self.input.position + DIMENSION_LENGTH
                        && self.input.fill(0)?
                    {}
                    let text = &self.input.buffer[position..];
                    let text = &text[..text.len().min(DIMENSION_LENGTH)];
                    if pattern.is_match(&String::from_utf8_lossy(text)) {
                        return Err(unexpected());
                    }
                }
                _ => {}
            }
        }
    }

    fn read_cell(&mut self, row: usize, cells: &mut Cells) -> XlsxResult<bool> {
        let tag = self.input.tag()?;
        if tag.name == "/row" {
            return Ok(false);
        }
        let is_known =
            |x: &(&str, &str)| matches!(x.0, "r" | "s" | "t" | "cm" | "vm" | "ph" | "xml:space");
        if tag.name != "c" || !tag.attributes.iter().all(is_known) || !tag.has_unique_attributes() {
            return Err(unexpected());
        }
        let position = tag.get("r").and_then(parse_cell);
        let position = position.filter(|x| x.0 == row && x.1 < MAX_COLUMNS);
        let (_, column) = position.ok_or_else(unexpected)?;
        let tag_type = tag.get("t").map(str::to_string);
        let mut token = None;
        let mut has_value = false;
        let mut is_closed = tag.is_closed;
        while !is_closed {
            let tag = self.input.tag()?;
            match tag.name {
                "/c" => is_closed = true,
                "f" if !has_value => {
                    if tag.get("t") == Some("array") && tag.get("ref").is_none() {
                        return Err(unexpected());
                    }
                    if !tag.is_closed {
                        self.input.read_until(b'<')?;
                        if self.input.tag_content()?.name != "/f" {
                            return Err(unexpected());
                        }
                    }
                }
                "v" if !has_value && !tag.is_closed && tag_type.as_deref() != Some("inlineStr") => {
                    has_value = true;
                    let text = self.input.read_until(b'<')?;
                    if tag_type.is_some() || !text.is_empty() {
                        token = Some(cell_value(tag_type.as_deref(), Some(text), self.strings)?);
                    }
                    if self.input.tag_content()?.name != "/v" {
                        return Err(unexpected());
                    }
                }
                "is" if !has_value
                    && !tag.is_closed
                    && tag_type.as_deref() == Some("inlineStr") =>
                {
                    has_value = true;
                    token = Some(Some(rich_text(&mut self.input, "/is")?));
                }
                _ => return Err(unexpected()),
            }
        }
        if token.is_none() && tag_type.is_some() {
            token = Some(cell_value(tag_type.as_deref(), None, self.strings)?);
        }
        if let Some(token) = token {
            self.guess.add(row, column);
            if let Some(token) = token {
                cells.set(column, &token);
            }
        }
        Ok(true)
    }

    /// Calls `callback` with all rows until it returns false.
    fn for_each_row(
        &mut self,
        mut callback: impl FnMut(usize, &Cells) -> Result<bool, CopyError>,
    ) -> XlsxResult<()> {
        let mut next_row = 0;
        let mut cells = Cells::default();
        loop {
            let tag = self.input.tag()?;
            match tag.name {
                "/sheetData" => return Ok(()),
                "row" if tag.has_unique_attributes() => {}
                _ => return Err(unexpected()),
            }
            let row = match tag.get("r") {
                Some(text) => parse_cell(&format!("A{text}")).ok_or_else(unexpected)?.0,
                None => next_row,
            };
            if row < next_row {
                return Err(unexpected());
            }
            if tag.is_closed {
                continue;
            }
            next_row = row + 1;
            cells.clear();
            while self.read_cell(row, &mut cells)? {}
            if !callback(row, &cells)? {
                return Ok(());
            }
        }
    }
}

struct Workbook {
    zip: ZipFile,
    sheet_path: String,
    strings: SharedStrings,
}

impl Workbook {
    fn open(file: File, sheet_name: &str) -> XlsxResult<Workbook> {
        let zip = ZipFile::open(file)?;
        // other formats recognized by the library
        let others = [
            "meta-inf/manifest.xml",
            "objectdata.xml",
            "index/document.iwa",
        ];
        if others.iter().any(|x| zip.contains(x)) {
            return Err(unexpected());
        }
        let (mut workbooks, mut strings_paths) = (vec![], vec![]);
        for_each_tag(&zip.read_text("[Content_Types].xml")?, |tag| {
            if tag.name.contains(':') {
                return Err(unexpected());
            }
            let content_type = tag.get("ContentType").unwrap_or_default();
            let part = tag.get("PartName").unwrap_or_default().to_string();
            if tag.name == "Override" {
                if content_type.ends_with(".main+xml") || content_type.ends_with(".main") {
                    workbooks.push(part);
                } else if content_type.ends_with("sharedStrings+xml") {
                    strings_paths.push(part);
                }
            }
            Ok(())
        })?;
        if workbooks != ["/xl/workbook.xml"] || strings_paths.len() > 1 {
            return Err(unexpected());
        }
        let strings = match strings_paths.first() {
            Some(path) => {
                let reader = zip.reader(path.trim_start_matches('/'))?;
                SharedStrings::read(&mut XmlInput::new(reader)?)?
            }
            None => SharedStrings::default(),
        };

        let mut sheets = vec![];
        for_each_tag(&zip.read_text("xl/workbook.xml")?, |tag| {
            if tag.name.ends_with("sheet") && !tag.name.starts_with('/') {
                let id = tag.attributes.iter().find(|x| x.0.ends_with(":id"));
                let name = tag.get("name").ok_or_else(unexpected)?;
                let name = unescape_xml(name, false)?;
                sheets.push((name, id.ok_or_else(unexpected)?.1.to_string()));
            }
            Ok(())
        })?;
        let mut selected = sheets.iter().filter(|x| x.0 == sheet_name);
        let (Some((_, id)), None) = (selected.next(), selected.next()) else {
            return Err(unexpected());
        };

        let mut targets = vec![];
        for_each_tag(&zip.read_text("xl/_rels/workbook.xml.rels")?, |tag| {
            if tag.name == "Relationship" && tag.get("Id") == Some(id) {
                let is_sheet = tag.get("Type").is_some_and(|x| x.ends_with("/worksheet"));
                let target = tag.get("Target").filter(|_| is_sheet);
                targets.push(target.ok_or_else(unexpected)?.to_string());
            }
            Ok(())
        })?;
        let [target] = targets.as_slice() else {
            return Err(unexpected());
        };
        let target = target.strip_prefix("/xl/").unwrap_or(target);
        let name = target.strip_prefix("worksheets/").ok_or_else(unexpected)?;
        // comments change the range of the sheet
        let relations = format!("xl/worksheets/_rels/{name}.rels");
        if zip.contains(&relations.to_lowercase())
            && zip
                .read_text(&relations)?
                .to_lowercase()
                .contains("comment")
        {
            return Err(unexpected());
        }
        Ok(Workbook {
            sheet_path: format!("xl/{target}"),
            zip,
            strings,
        })
    }

    fn sheet(&self) -> XlsxResult<Sheet<'_>> {
        let input = XmlInput::new(self.zip.reader(&self.sheet_path)?)?;
        Sheet::new(input, &self.strings)
    }
}

/// Names of columns from the first row
struct Columns {
    /// JSON tokens with column indexes in the order of properties
    keys: Vec<(Vec<u8>, usize)>,
    first_column: usize,
}

impl XlsxReader {
    pub fn new(file: File, options: &Value) -> XlsxReader {
        let sheet_name = options["sheetName"].as_str().unwrap_or_default();
        XlsxReader {
            file,
            sheet_name: sheet_name.to_string(),
            skip_rows: options["skipHeaderRows"].as_u64().unwrap_or(0) as usize,
            limit_rows: limit_rows(options),
            omits_undefined: options["omitUndefined"] == true,
        }
    }

    fn read_columns(
        cells: &Cells,
        range: SheetRange,
        output: &mut Output,
    ) -> Result<Columns, CopyError> {
        let first_column = range.start.1;
        let columns = first_column..=range.end.1;
        let last = columns.filter(|x| cells.get(*x).is_some()).last();
        let mut names: Vec<String> = vec![];
        for column in first_column..=last.unwrap_or(first_column) {
            let token = cells.get(column).filter(|x| x[0] == b'"');
            let name = unescape(token.ok_or_else(unexpected)?).into_owned();
            if name == "__proto__" {
                return Err(unexpected());
            }
            names.push(name);
        }
        let mut header = stream_header();
        let items = names.iter().map(|x| json!({ "columnName": x })).collect();
        header.insert("columns".into(), items);
        output.header(header)?;
        let tokens: Vec<Vec<u8>> = names.iter().map(|x| string_token(x)).collect();
        let order = property_order(tokens.iter().map(Vec::as_slice));
        Ok(Columns {
            keys: order.iter().map(|x| (tokens[*x].clone(), *x)).collect(),
            first_column,
        })
    }

    fn write_row(&self, columns: &Columns, cells: &Cells, output: &mut Output) -> OutputResult {
        let value = |index: usize| cells.get(columns.first_column + index);
        let is_blank = |token: &[u8]| {
            token == b"null" || (token[0] == b'"' && js_trim(&unescape(token)).is_empty())
        };
        let values = columns.keys.iter().filter_map(|x| value(x.1));
        if { values }.all(is_blank) {
            return Ok(());
        }
        let data = &mut output.batch.data;
        data.push(b'{');
        let mut is_first = true;
        for (key, index) in &columns.keys {
            let value = value(*index);
            if value.is_none() && self.omits_undefined {
                continue;
            }
            if !std::mem::take(&mut is_first) {
                data.push(b',');
            }
            data.extend_from_slice(key);
            data.push(b':');
            data.extend_from_slice(value.unwrap_or(UNDEFINED));
        }
        data.push(b'}');
        output.finish_row()
    }
}

impl FormatReader for XlsxReader {
    fn read(self: Box<Self>, output: &mut Output) -> OutputResult {
        output.hold();
        let workbook = Workbook::open(self.file.try_clone()?, &self.sheet_name)?;
        let mut sheet = workbook.sheet()?;
        let mut has_rows = sheet.read_start()?;
        let mut range = sheet.range;
        if range.is_none() && has_rows {
            sheet.for_each_row(|_, _| Ok(true))?;
            range = Some(sheet.guess.range).filter(|_| !sheet.guess.is_empty);
            sheet = workbook.sheet()?;
            has_rows = sheet.read_start()?;
        }
        let mut range = range.filter(|_| has_rows).ok_or_else(unexpected)?;
        if self.skip_rows > 0 {
            range.start.0 = self.skip_rows;
        }

        let mut columns = None;
        let mut count = 0;
        sheet.for_each_row(|row, cells| {
            if row < range.start.0 || row > range.end.0 {
                return Ok(true);
            }
            let mut tokens = (range.start.1..=range.end.1).filter_map(|x| cells.get(x));
            if tokens.all(|x| x == b"null") {
                return Ok(true);
            }
            let Some(columns) = &columns else {
                columns = Some(Self::read_columns(cells, range, output)?);
                return Ok(true);
            };
            count += 1;
            if self.limit_rows.is_some_and(|x| count > x) {
                return Ok(false);
            }
            self.write_row(columns, cells, output)?;
            Ok(true)
        })?;
        if columns.is_none() {
            return Err(unexpected());
        }
        output.flush()?;
        output.release()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes() {
        let text = |x: &str| unescape_xml(x, false).ok();
        for (input, output) in [
            ("a &lt;&amp;&#65;&#x42; b", "a <&AB b"),
            (
                "_x005F_x000D_ _x000D_ _x00_ __x0041__",
                "_x000D_ \r _x00_ _A_",
            ),
            ("&#95;x0041_", "A"),
        ] {
            assert_eq!(text(input).as_deref(), Some(output));
        }
        for input in ["&", "&nbsp;", "&QUOT;", "&#xD83D;", "_xDE00_", "&#1f;"] {
            assert_eq!(text(input), None, "{input}");
        }
        assert!(unescape_xml("&#233;", true).is_err());
    }

    #[test]
    fn ranges() {
        let range = parse_range("B2:AA10").unwrap();
        assert_eq!((range.start, range.end), ((1, 1), (9, 26)));
        for text in ["A1", "A:B", "$A$1:B2", "1:2", "a1:b2"] {
            assert_eq!(parse_range(text), None);
        }
    }

    #[test]
    fn tags() {
        let tag = Tag::parse(b"c r=\"A1\" t=\"s\"/").ok().unwrap();
        assert_eq!(
            (tag.name, tag.get("t"), tag.is_closed),
            ("c", Some("s"), true)
        );
        for text in ["c r='A1'", "!--", "c r=\"A1\"t=\"s\"", "c r", ""] {
            assert!(Tag::parse(text.as_bytes()).is_err(), "{text}");
        }
    }
}
