//! Port of dbgate-plugin-xml and of the parser from `node-xml-stream-parser` used there. Entities are not decoded and
//! nested elements are not supported, in the same way as in JS.

use std::fs::File;
use std::io::{BufWriter, Write};

use serde_json::{json, Map, Value};

use super::{is_js_space, js_trim, FormatReader, TextInput};
use crate::copy::json::{get_property, property_order, unescape, value_text, Fields, UNDEFINED};
use crate::copy::readers::{stream_header, Output, OutputResult};
use crate::copy::writers::{WriteResult, Writer};
use crate::copy::{is_stream_header, CopyError, Parent};
use crate::mssql::bulk::JsConversions;
use crate::rows::{write_json_string, DATE_MARK};

/// Maximum number of UTF-16 units in one text, tag or comment
const MAX_BUFFER_LENGTH: usize = 1024 * 1024;
/// Repeated properties are removed when there are more of them.
const MAX_PROPERTIES: usize = 1000;

/// Names and values as JSON tokens in the order of assigning
#[derive(Default)]
struct Properties {
    items: Vec<(Vec<u8>, Vec<u8>)>,
    max_length: usize,
}

impl Properties {
    fn set(&mut self, name: &str, value: Vec<u8>) {
        // assigning of the prototype is ignored, because the value is not an object
        if name == "__proto__" {
            return;
        }
        // names don't contain characters which have to be escaped
        let token = [b"\"", name.as_bytes(), b"\""].concat();
        if let Some(last) = self.items.last_mut().filter(|x| x.0 == token) {
            last.1 = value;
            return;
        }
        self.items.push((token, value));
        if self.items.len() > self.max_length.max(MAX_PROPERTIES) {
            let order = property_order(self.items.iter().map(|x| x.0.as_slice()));
            let mut items = std::mem::take(&mut self.items);
            let ordered = order.into_iter().map(|x| std::mem::take(&mut items[x]));
            self.items = ordered.collect();
            self.max_length = 2 * self.items.len();
        }
    }
}

struct Element {
    name: String,
    attributes: Properties,
    nodes: Properties,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Text,
    Tag,
    Instruction,
    Comment,
    CData,
}

#[derive(Clone, Copy, PartialEq)]
enum TagType {
    Opening,
    Closing,
    SelfClosing,
}

pub struct XmlReader {
    input: TextInput,
    parser: Parser,
}

/// Creates rows from elements
struct Parser {
    /// Name of the element with a row, the first element inside of the root when it is not set
    element: Option<String>,
    stack: Vec<Element>,
}

impl XmlReader {
    pub fn new(file: File, options: &Value) -> XmlReader {
        let element = options["itemElementName"].as_str();
        XmlReader {
            input: TextInput::new(file),
            parser: Parser {
                element: element.filter(|x| !x.is_empty()).map(str::to_string),
                stack: vec![],
            },
        }
    }
}

fn is_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            ':' | '_' | '-' | '.' | 'ä' | 'ö' | 'ü' | 'ß' | 'Ä' | 'Ö' | 'Ü'
        )
}

/// Name and the rest of the tag
fn parse_name(tag: &str) -> Option<(&str, &str)> {
    let length = tag.find(is_js_space).unwrap_or(tag.len());
    let (name, rest) = tag.split_at(length);
    let is_valid = !name.is_empty() && name.chars().all(|x| x == '/' || is_name_character(x));
    is_valid.then(|| (name.strip_suffix('/').unwrap_or(name), rest))
}

/// Port of the regular expression /\s([a-zäöüßÄÖÜA-Z0-9:_\-.]+)="([^"]*)"/g
fn parse_attributes(text: &str) -> Properties {
    let mut res = Properties::default();
    let mut rest = text;
    while let Some(start) = rest.find(is_js_space) {
        rest = rest[start..].trim_start_matches(is_js_space);
        let length = rest
            .find(|x| !is_name_character(x))
            .filter(|x| *x > 0 && rest[*x..].starts_with("=\""));
        let Some(length) = length else { continue };
        let value = &rest[length + 2..];
        let Some(end) = value.find('"') else { break };
        res.set(&rest[..length], string(&value[..end]));
        rest = &value[end + 1..];
    }
    res
}

fn string(text: &str) -> Vec<u8> {
    let mut token = Vec::with_capacity(text.len() + 2);
    write_json_string(&mut token, text);
    token
}

/// JSON token of the text in `CDATA[text]]`
fn cdata_text(section: &str) -> Vec<u8> {
    let start = section.find('[').map_or(0, |x| x + 1);
    let Some(end) = section.rfind("]>") else {
        // the end is always present
        let end = section.len() - 2;
        return string(section.get(start..end).unwrap_or_default());
    };
    // the character before the last ]> is lost
    let text = section.get(start..end).unwrap_or_default();
    let mut characters = text.chars();
    let last = characters.next_back();
    let mut token = string(characters.as_str());
    if let Some(last) = last.filter(|x| x.len_utf16() == 2) {
        token.pop();
        let unit = last.encode_utf16(&mut [0; 2])[0];
        token.extend_from_slice(format!("\\u{unit:04x}\"").as_bytes());
    }
    token
}

impl Parser {
    fn text(&mut self, token: Vec<u8>) {
        if let [.., parent, current] = self.stack.as_mut_slice() {
            parent.nodes.set(&current.name, token.clone());
        }
        if let Some(current) = self.stack.last_mut() {
            current.nodes.set("$text", token);
        }
    }

    fn open(&mut self, name: &str, attributes: Properties) {
        if self.element.is_none() && self.stack.len() == 1 && !name.is_empty() {
            self.element = Some(name.to_string());
        }
        self.stack.push(Element {
            name: name.to_string(),
            attributes,
            nodes: Properties::default(),
        });
    }

    fn close(&mut self, name: &str, output: &mut Output) -> OutputResult {
        let element = self.stack.pop();
        if self.element.as_deref() != Some(name) {
            return Ok(());
        }
        let Some(element) = element else {
            return Err(CopyError::text(
                "Cannot read properties of undefined (reading 'attrs')",
            ));
        };
        let mut items = element.attributes.items;
        items.extend(element.nodes.items);
        if items.is_empty() {
            return Ok(());
        }
        let data = &mut output.batch.data;
        for (index, item) in ordered_properties(&items).into_iter().enumerate() {
            data.push(if index == 0 { b'{' } else { b',' });
            data.extend_from_slice(&items[item].0);
            data.push(b':');
            data.extend_from_slice(&items[item].1);
        }
        data.push(b'}');
        output.finish_row()
    }

    fn tag(&mut self, tag: &str, tag_type: TagType, output: &mut Output) -> OutputResult {
        let Some((name, rest)) = parse_name(tag) else {
            return Err(CopyError::text(&format!(
                "Failed to parse name for tag{tag}"
            )));
        };
        if tag_type == TagType::Closing {
            return self.close(name, output);
        }
        let mut attributes = parse_attributes(rest);
        if tag_type == TagType::Opening {
            self.open(name, attributes);
            return Ok(());
        }
        if attributes.items.is_empty() {
            attributes.set("___selfClosing___", b"true".to_vec());
        }
        self.open(name, attributes);
        self.close(name, output)
    }
}

/// Positions of properties in the resulting object
fn ordered_properties(items: &[(Vec<u8>, Vec<u8>)]) -> Vec<usize> {
    let is_simple = items.len() <= 50
        && items.iter().enumerate().all(|(index, x)| {
            !x.0[1].is_ascii_digit() && items[..index].iter().all(|y| y.0 != x.0)
        });
    if is_simple {
        return (0..items.len()).collect();
    }
    property_order(items.iter().map(|x| x.0.as_slice()))
}

/// Number of UTF-16 units
fn length_utf16(text: &[u8]) -> usize {
    text.iter().map(|x| byte_length_utf16(*x)).sum()
}

fn byte_length_utf16(byte: u8) -> usize {
    usize::from(byte & 0xc0 != 0x80) + usize::from(byte >= 0xf0)
}

fn check_length(length: usize) -> OutputResult {
    if length > MAX_BUFFER_LENGTH {
        return Err(CopyError::text(&format!(
            "Max buffer length of {MAX_BUFFER_LENGTH} exceeded"
        )));
    }
    Ok(())
}

impl FormatReader for XmlReader {
    fn read(mut self: Box<Self>, output: &mut Output) -> OutputResult {
        let mut header: Map<String, Value> = stream_header();
        header.insert("__isDynamicStructure".into(), json!(true));
        output.header(header)?;

        let mut state = State::Text;
        let mut tag_type = TagType::Opening;
        // the last bytes, they are compared only with ASCII characters
        let mut previous = [0, 0];
        let mut buffer: Vec<u8> = vec![];
        // start of the current text or tag, its length in JS also contains the character before it
        let mut start = 0;
        let mut length = 0;
        let mut index = 0;
        loop {
            buffer.drain(..start);
            index -= start;
            start = 0;
            if !self.input.read(&mut buffer)? {
                return Ok(());
            }
            while index < buffer.len() {
                if state == State::Text {
                    let rest = &buffer[index..];
                    let Some(end) = rest.iter().position(|x| *x == b'<') else {
                        length += length_utf16(rest);
                        check_length(length)?;
                        index = buffer.len();
                        break;
                    };
                    length += length_utf16(&rest[..end + 1]);
                    check_length(length)?;
                    if !self.parser.stack.is_empty() {
                        let text = String::from_utf8_lossy(&buffer[start..index + end]);
                        let text = js_trim(&text);
                        if !text.is_empty() {
                            self.parser.text(string(text));
                        }
                    }
                    index += end + 1;
                    start = index;
                    length = 1;
                    previous = [0, b'<'];
                    state = State::Tag;
                    tag_type = TagType::Opening;
                    continue;
                }

                let byte = buffer[index];
                length += byte_length_utf16(byte);
                check_length(length)?;
                index += 1;
                // text recorded before the current character
                let record = |end: usize| String::from_utf8_lossy(&buffer[start..end.max(start)]);
                let next_state = match (state, previous, byte) {
                    (State::Tag, [_, b'<'], b'?') => State::Instruction,
                    (State::Tag, [_, b'<'], b'/') => {
                        tag_type = TagType::Closing;
                        State::Tag
                    }
                    (State::Tag, [b'<', b'!'], b'[') => State::CData,
                    (State::Tag, [b'<', b'!'], b'-') => {
                        previous = [b'!', byte];
                        state = State::Comment;
                        continue;
                    }
                    (State::Tag, [_, last], b'>') => {
                        if last == b'/' {
                            tag_type = TagType::SelfClosing;
                        }
                        self.parser.tag(&record(index - 1), tag_type, output)?;
                        State::Text
                    }
                    (State::Instruction, [_, b'?'], b'>') => {
                        let instruction = record(index - 2);
                        if parse_name(&instruction).is_none() {
                            let message = format!("Failed to parse name for inst{instruction}");
                            return Err(CopyError::text(&message));
                        }
                        State::Text
                    }
                    (State::CData, [b']', b']'], b'>') => {
                        self.parser.text(cdata_text(&record(index - 1)));
                        State::Text
                    }
                    (State::Comment, [b'-', b'-'], b'>') => State::Text,
                    _ => {
                        previous = [previous[1], byte];
                        continue;
                    }
                };
                previous = [previous[1], byte];
                state = next_state;
                start = index;
                length = 1;
            }
        }
    }
}

/// Rows with dates wait for their conversion by the parent process.
const MAX_WAITING_SIZE: usize = 1024 * 1024;
const MAX_CACHED_CONVERSIONS: usize = 100_000;

pub struct XmlWriter<'a> {
    file: BufWriter<File>,
    parent: &'a mut Parent,
    item_element: String,
    root_element: String,
    fields: Fields,
    waiting_rows: Vec<u8>,
    waiting_ends: Vec<usize>,
    conversions: JsConversions,
}

impl<'a> XmlWriter<'a> {
    pub fn new(
        mut file: BufWriter<File>,
        options: &Value,
        parent: &'a mut Parent,
    ) -> Result<XmlWriter<'a>, CopyError> {
        let text = |name: &str, default: &str| {
            let value = options[name].as_str().filter(|x| !x.is_empty());
            value.unwrap_or(default).to_string()
        };
        let root_element = text("rootElementName", "root");
        writeln!(file, "<{root_element}>")?;
        Ok(XmlWriter {
            file,
            parent,
            item_element: text("itemElementName", "row"),
            root_element,
            fields: Fields::default(),
            waiting_rows: vec![],
            waiting_ends: vec![],
            conversions: JsConversions::default(),
        })
    }

    /// `fields` must be already read.
    fn write_row(&mut self, row: &[u8]) -> WriteResult {
        writeln!(self.file, "<{}>", self.item_element)?;
        for (key, value) in self.fields.iter(row) {
            let key = unescape(key);
            write!(self.file, "<{key}>")?;
            match value[0] {
                b'"' => write_escaped(&mut self.file, unescape(value).as_bytes())?,
                b'{' => match binary_value(value)? {
                    Some(bytes) => {
                        self.file.write_all(b"0x")?;
                        for byte in bytes {
                            write!(self.file, "{byte:02X}")?;
                        }
                    }
                    None => {
                        let number = ["$decimal", "$bigint"]
                            .iter()
                            .find_map(|x| get_property(value, x).filter(|x| *x != b"null"));
                        let text = value_text(number.unwrap_or(value));
                        write_escaped(&mut self.file, text.as_bytes())?;
                    }
                },
                DATE_MARK => {
                    let text = self.conversions.texts.get(value);
                    self.file
                        .write_all(text.map_or(&b"Invalid Date"[..], |x| x.as_bytes()))?;
                }
                _ => write_escaped(&mut self.file, value_text(value).as_bytes())?,
            }
            writeln!(self.file, "</{key}>")?;
        }
        writeln!(self.file, "</{}>", self.item_element)?;
        Ok(())
    }

    fn write_waiting(&mut self) -> WriteResult {
        if self.waiting_ends.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.waiting_rows);
        let ends = std::mem::take(&mut self.waiting_ends);
        if self.conversions.len() > MAX_CACHED_CONVERSIONS {
            self.conversions = JsConversions::default();
        }
        let mut missing = JsConversions::default();
        let mut start = 0;
        for end in &ends {
            let row = &rows[start..*end];
            self.fields.read(row);
            for (_, value) in self.fields.iter(row).filter(|x| x.1[0] == DATE_MARK) {
                if !self.conversions.texts.contains_key(value) {
                    missing.texts.insert(value.to_vec(), String::new());
                }
            }
            start = *end;
        }
        if !missing.is_empty() {
            let texts = self.parent.convert_dates(missing)?.texts;
            self.conversions.texts.extend(texts);
        }
        start = 0;
        for end in ends {
            let row = &rows[start..end];
            self.fields.read(row);
            self.write_row(row)?;
            start = end;
        }
        Ok(())
    }
}

fn write_escaped(out: &mut impl Write, text: &[u8]) -> std::io::Result<()> {
    let mut start = 0;
    for (index, byte) in text.iter().enumerate() {
        let entity: &[u8] = match byte {
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'&' => b"&amp;",
            b'\'' => b"&apos;",
            b'"' => b"&quot;",
            _ => continue,
        };
        out.write_all(&text[start..index])?;
        out.write_all(entity)?;
        start = index + 1;
    }
    out.write_all(&text[start..])
}

/// Bytes of `{ $binary: { base64 } }`
fn binary_value(token: &[u8]) -> Result<Option<Vec<u8>>, CopyError> {
    let encoded = get_property(token, "$binary").and_then(|x| get_property(x, "base64"));
    match encoded.unwrap_or(UNDEFINED) {
        b"undefined" | b"null" | b"false" | b"0" => Ok(None),
        text if text[0] == b'"' => Ok(Some(decode_base64(unescape(text).as_bytes()))),
        _ => Err(CopyError::text("DBGM-00000 Invalid binary value")),
    }
}

/// The same as `Buffer.from(text, 'base64')`, unknown characters are ignored.
fn decode_base64(text: &[u8]) -> Vec<u8> {
    let mut res = Vec::with_capacity(text.len() / 4 * 3 + 3);
    let mut bits = 0u32;
    let mut count = 0;
    for &byte in text.iter().take_while(|x| **x != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            res.push((bits >> count) as u8);
        }
    }
    res
}

impl Writer for XmlWriter<'_> {
    fn header(&mut self, _header: &Map<String, Value>) -> WriteResult {
        Ok(())
    }

    fn row(&mut self, row: &[u8]) -> WriteResult {
        if is_stream_header(row) {
            return Ok(());
        }
        self.fields.read(row);
        let has_dates = self.fields.iter(row).any(|x| x.1[0] == DATE_MARK);
        if !has_dates && self.waiting_ends.is_empty() {
            return self.write_row(row);
        }
        self.waiting_rows.extend_from_slice(row);
        self.waiting_ends.push(self.waiting_rows.len());
        if self.waiting_rows.len() >= MAX_WAITING_SIZE {
            return self.write_waiting();
        }
        Ok(())
    }

    fn finish(&mut self) -> WriteResult {
        self.write_waiting()?;
        writeln!(self.file, "</{}>", self.root_element)?;
        Ok(self.file.flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes() {
        let text = |x: &str| {
            let items = parse_attributes(x).items;
            let text = |x: &[u8]| String::from_utf8_lossy(x).into_owned();
            let items = items.iter().map(|x| text(&x.0) + &text(&x.1));
            items.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(text(r#" a="1" b='2' c = "3" é="x""#), r#""a""1""#);
        assert_eq!(text(r#" a="1"b="2" c="" x"#), r#""a""1" "c""""#);
        assert_eq!(text(r#"x a b="1" y="2"#), r#""b""1""#);
    }

    #[test]
    fn cdata() {
        assert_eq!(cdata_text("CDATA[a]b]]"), b"\"a]b\"");
        assert_eq!(cdata_text("CDATA[]]"), b"\"\"");
        assert_eq!(cdata_text("CDATA[ab]>c]]"), b"\"a\"");
    }

    #[test]
    fn base64() {
        assert_eq!(decode_base64(b"AAH/"), [0, 1, 255]);
        assert_eq!(decode_base64(b"_-8 !=AAAA"), [255, 239]);
    }
}
