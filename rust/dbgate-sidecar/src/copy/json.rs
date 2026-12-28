//! JSON text of rows. Rows are never parsed into a tree, only checked and rewritten to the same text as
//! JSON.stringify would create, so values can be then compared and copied as slices of the text.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use serde_json::value::RawValue;

use crate::rows::{write_js_number, write_json_string, DATE_MARK, OBJECT_MARK};

/// Deeper values would overflow the stack, threads have `STACK_SIZE`.
const MAX_DEPTH: usize = 20_000;
pub const STACK_SIZE: usize = 64 * 1024 * 1024;

/// Value of a column which is not in the source row. JSON.stringify omits it, other writers don't.
pub const UNDEFINED: &[u8] = b"undefined";

#[derive(Debug, PartialEq)]
pub struct InvalidJson;

/// Appends `input` in the format of `JSON.stringify(JSON.parse(input))`.
///
/// Infinite numbers, NaN, marked objects and dates are valid only as values of a row, they are written by database drivers
/// (see `rows::keep_js_values`).
pub fn normalize(out: &mut Vec<u8>, input: &[u8]) -> Result<(), InvalidJson> {
    let mut normalizer = Normalizer {
        out,
        input,
        position: 0,
    };
    normalizer.skip_whitespace();
    normalizer.value(0)?;
    normalizer.skip_whitespace();
    if normalizer.position < input.len() {
        return Err(InvalidJson);
    }
    Ok(())
}

struct Normalizer<'a> {
    out: &'a mut Vec<u8>,
    input: &'a [u8],
    position: usize,
}

struct Entry {
    key: Range<usize>,
    /// Including the key
    end: usize,
}

impl Normalizer<'_> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.position).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    fn literal(&mut self, text: &[u8], output: &[u8]) -> Result<(), InvalidJson> {
        if !self.input[self.position..].starts_with(text) {
            return Err(InvalidJson);
        }
        self.position += text.len();
        self.out.extend_from_slice(output);
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<(), InvalidJson> {
        if depth > MAX_DEPTH {
            return Err(InvalidJson);
        }
        // not finite numbers inside of nested values are converted to null
        let non_finite = |text: &'static [u8]| if depth == 1 { text } else { b"null" };
        match self.peek().ok_or(InvalidJson)? {
            b'"' => self.string(),
            b'{' => self.object(depth),
            OBJECT_MARK if depth == 1 => {
                self.literal(&[OBJECT_MARK], &[OBJECT_MARK])?;
                // text is created by the function toJSON of some objects
                match self.peek() {
                    Some(b'"') => self.string(),
                    _ => self.object(depth),
                }
            }
            DATE_MARK if depth == 1 && self.input.get(self.position + 1) == Some(&b'"') => {
                self.literal(&[DATE_MARK], &[DATE_MARK])?;
                self.string()
            }
            b'[' => self.array(depth),
            b'n' => self.literal(b"null", b"null"),
            b't' => self.literal(b"true", b"true"),
            b'f' => self.literal(b"false", b"false"),
            b'N' => self.literal(b"NaN", non_finite(b"NaN")),
            b'I' => self.literal(b"Infinity", non_finite(b"Infinity")),
            b'-' if self.input[self.position + 1..].starts_with(b"I") => {
                self.literal(b"-Infinity", non_finite(b"-Infinity"))
            }
            _ => self.number(),
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.position;
        while self.peek().is_some_and(|x| x.is_ascii_digit()) {
            self.position += 1;
        }
        self.position - start
    }

    fn number(&mut self) -> Result<(), InvalidJson> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        let first_digit = self.peek();
        let integer_digits = self.digits();
        if integer_digits == 0 || (integer_digits > 1 && first_digit == Some(b'0')) {
            return Err(InvalidJson);
        }
        let mut is_integer = true;
        if self.peek() == Some(b'.') {
            self.position += 1;
            is_integer = false;
            if self.digits() == 0 {
                return Err(InvalidJson);
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            is_integer = false;
            if matches!(self.peek(), Some(b'-' | b'+')) {
                self.position += 1;
            }
            if self.digits() == 0 {
                return Err(InvalidJson);
            }
        }
        let text = &self.input[start..self.position];
        if is_integer && integer_digits <= 15 && text != b"-0" {
            self.out.extend_from_slice(text);
        } else {
            let text = std::str::from_utf8(text).map_err(|_| InvalidJson)?;
            write_js_number(self.out, text.parse().map_err(|_| InvalidJson)?);
        }
        Ok(())
    }

    fn string(&mut self) -> Result<(), InvalidJson> {
        self.position += 1;
        self.out.push(b'"');
        loop {
            let rest = &self.input[self.position..];
            let length = rest
                .iter()
                .position(|x| matches!(x, b'"' | b'\\' | 0..=0x1f))
                .ok_or(InvalidJson)?;
            self.out.extend_from_slice(&rest[..length]);
            self.position += length + 1;
            match rest[length] {
                b'"' => break,
                b'\\' => self.escape()?,
                _ => return Err(InvalidJson),
            }
        }
        self.out.push(b'"');
        Ok(())
    }

    /// Escape sequence after the backslash
    fn escape(&mut self) -> Result<(), InvalidJson> {
        let code = self.peek().ok_or(InvalidJson)?;
        self.position += 1;
        let character = match code {
            b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => {
                self.out.extend_from_slice(&[b'\\', code]);
                return Ok(());
            }
            b'/' => '/',
            b'u' => {
                let unit = self.hex()?;
                let mut res = char::from_u32(unit);
                if (0xd800..0xdc00).contains(&unit)
                    && self.input[self.position..].starts_with(b"\\u")
                {
                    let position = self.position;
                    self.position += 2;
                    let low = self.hex()?;
                    if (0xdc00..0xe000).contains(&low) {
                        res = char::from_u32(0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00));
                    } else {
                        self.position = position;
                    }
                }
                match res {
                    Some(character) => character,
                    None => {
                        self.out
                            .extend_from_slice(format!("\\u{unit:04x}").as_bytes());
                        return Ok(());
                    }
                }
            }
            _ => return Err(InvalidJson),
        };
        let start = self.out.len();
        write_json_string(self.out, character.encode_utf8(&mut [0; 4]));
        // without quotes
        self.out.pop();
        self.out.remove(start);
        Ok(())
    }

    fn hex(&mut self) -> Result<u32, InvalidJson> {
        let digits = self
            .input
            .get(self.position..self.position + 4)
            .filter(|x| x.iter().all(u8::is_ascii_hexdigit))
            .ok_or(InvalidJson)?;
        self.position += 4;
        let text = std::str::from_utf8(digits).map_err(|_| InvalidJson)?;
        u32::from_str_radix(text, 16).map_err(|_| InvalidJson)
    }

    fn array(&mut self, depth: usize) -> Result<(), InvalidJson> {
        self.position += 1;
        self.out.push(b'[');
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            return self.literal(b"]", b"]");
        }
        loop {
            self.skip_whitespace();
            // direct items are not values of a row
            self.value(depth.max(1) + 1)?;
            self.skip_whitespace();
            if self.peek() != Some(b',') {
                return self.literal(b"]", b"]");
            }
            self.literal(b",", b",")?;
        }
    }

    fn object(&mut self, depth: usize) -> Result<(), InvalidJson> {
        self.position += 1;
        self.out.push(b'{');
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            return self.literal(b"}", b"}");
        }
        let start = self.out.len();
        let mut entries: Vec<Entry> = vec![];
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(InvalidJson);
            }
            let key_start = self.out.len();
            self.string()?;
            let key = key_start..self.out.len();
            self.skip_whitespace();
            self.literal(b":", b":")?;
            self.skip_whitespace();
            self.value(depth + 1)?;
            let end = self.out.len();
            entries.push(Entry { key, end });
            self.skip_whitespace();
            if self.peek() != Some(b',') {
                break;
            }
            self.literal(b",", b",")?;
        }
        if let Some(order) = self.changed_order(&entries) {
            let mut ordered = vec![];
            for index in order {
                let entry = &entries[index];
                if !ordered.is_empty() {
                    ordered.push(b',');
                }
                ordered.extend_from_slice(&self.out[entry.key.start..entry.end]);
            }
            self.out.truncate(start);
            self.out.extend_from_slice(&ordered);
        }
        self.literal(b"}", b"}")
    }

    fn changed_order(&self, entries: &[Entry]) -> Option<Vec<usize>> {
        let key = |x: &Entry| &self.out[x.key.clone()];
        let has_index = entries.iter().any(|x| array_index(key(x)).is_some());
        if !has_index && !has_duplicates(entries, key) {
            return None;
        }
        Some(property_order(entries.iter().map(key)))
    }
}

fn has_duplicates<'a>(entries: &'a [Entry], key: impl Fn(&'a Entry) -> &'a [u8]) -> bool {
    if entries.len() > 50 {
        let mut used = HashSet::with_capacity(entries.len());
        return !entries.iter().all(|x| used.insert(key(x)));
    }
    entries
        .iter()
        .enumerate()
        .any(|(index, x)| entries[..index].iter().any(|y| key(y) == key(x)))
}

/// Keys which are ordered as numbers in JS objects
fn array_index(token: &[u8]) -> Option<u32> {
    let digits = &token[1..token.len() - 1];
    if digits.is_empty() || digits.len() > 10 || (digits[0] == b'0' && digits.len() > 1) {
        return None;
    }
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value: u32 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    (value < u32::MAX).then_some(value)
}

/// Order of properties in an object created by assigning of `keys` (JSON tokens) one after another.
/// Result contains positions of the last assigned values.
pub fn property_order<'a>(keys: impl Iterator<Item = &'a [u8]>) -> Vec<usize> {
    let mut positions: std::collections::HashMap<&[u8], usize> = Default::default();
    let mut unique: Vec<(&[u8], usize)> = vec![];
    for (index, key) in keys.enumerate() {
        match positions.get(key) {
            Some(position) => unique[*position].1 = index,
            None => {
                positions.insert(key, unique.len());
                unique.push((key, index));
            }
        }
    }
    unique.sort_by_key(|(key, _)| array_index(key).map_or((1, 0), |x| (0, x)));
    unique.into_iter().map(|x| x.1).collect()
}

fn string_end(text: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    loop {
        match text[index] {
            b'"' => return index + 1,
            b'\\' => index += 2,
            _ => index += 1,
        }
    }
}

fn value_end(text: &[u8], start: usize) -> usize {
    let mut index = start;
    if matches!(text[index], OBJECT_MARK | DATE_MARK) {
        index += 1;
    }
    match text[index] {
        b'"' => return string_end(text, index),
        b'{' | b'[' => {}
        _ => {
            while index < text.len() && !matches!(text[index], b',' | b'}' | b']') {
                index += 1;
            }
            return index;
        }
    }
    let mut depth = 0;
    loop {
        match text[index] {
            b'"' => {
                index = string_end(text, index);
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        index += 1;
        if depth == 0 {
            return index;
        }
    }
}

/// Positions of keys and values in an object, reused for more rows.
#[derive(Default)]
pub struct Fields {
    ranges: Vec<(Range<usize>, Range<usize>)>,
}

impl Fields {
    /// `object` must be a normalized object.
    pub fn read(&mut self, object: &[u8]) {
        self.ranges.clear();
        let mut index = 1;
        while object[index] == b'"' {
            let key_end = string_end(object, index);
            let end = value_end(object, key_end + 1);
            self.ranges.push((index..key_end, key_end + 1..end));
            index = end + 1;
            if object[end] == b'}' {
                break;
            }
        }
    }

    pub fn iter<'a, 'b>(
        &'b self,
        object: &'a [u8],
    ) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + use<'a, 'b> {
        self.ranges
            .iter()
            .map(|(key, value)| (&object[key.clone()], &object[value.clone()]))
    }

    /// Value of `key`, which is a JSON token. It is usually at the position `hint`.
    pub fn get<'a>(&self, object: &'a [u8], key: &[u8], hint: usize) -> Option<&'a [u8]> {
        let is_key = |x: &&(Range<usize>, Range<usize>)| &object[x.0.clone()] == key;
        self.ranges
            .get(hint)
            .filter(is_key)
            .or_else(|| self.ranges.iter().find(is_key))
            .map(|x| &object[x.1.clone()])
    }
}

pub fn get_property<'a>(object: &'a [u8], name: &str) -> Option<&'a [u8]> {
    if object.first() != Some(&b'{') {
        return None;
    }
    let mut fields = Fields::default();
    fields.read(object);
    fields.get(object, string_token(name).as_slice(), 0)
}

pub fn string_token(text: &str) -> Vec<u8> {
    let mut res = vec![];
    write_json_string(&mut res, text);
    res
}

/// Text of a normalized string token. Surrogates without a pair are replaced in the same way as when writing to a file.
pub fn unescape(token: &[u8]) -> Cow<'_, str> {
    let inner = &token[1..token.len() - 1];
    if !inner.contains(&b'\\') {
        return String::from_utf8_lossy(inner);
    }
    let mut res = Vec::with_capacity(inner.len());
    let mut index = 0;
    while index < inner.len() {
        if inner[index] != b'\\' {
            res.push(inner[index]);
            index += 1;
            continue;
        }
        index += 2;
        match inner[index - 1] {
            b'b' => res.push(8),
            b'f' => res.push(12),
            b'n' => res.push(b'\n'),
            b'r' => res.push(b'\r'),
            b't' => res.push(b'\t'),
            b'u' => {
                let code = std::str::from_utf8(&inner[index..index + 4])
                    .ok()
                    .and_then(|x| u32::from_str_radix(x, 16).ok())
                    .and_then(char::from_u32)
                    .unwrap_or(char::REPLACEMENT_CHARACTER);
                res.extend_from_slice(code.encode_utf8(&mut [0; 4]).as_bytes());
                index += 4;
            }
            other => res.push(other),
        }
    }
    Cow::Owned(String::from_utf8_lossy(&res).into_owned())
}

/// Text of a value in files and text columns, arrays and objects are in JSON. Port of getObjectJson.
pub fn value_text(token: &[u8]) -> Cow<'_, str> {
    let token = token.strip_prefix(&[OBJECT_MARK]).unwrap_or(token);
    match token[0] {
        b'"' => unescape(token),
        _ => String::from_utf8_lossy(token),
    }
}

/// `${value}`
pub fn template_text(token: Option<&[u8]>) -> String {
    let token = token.unwrap_or(UNDEFINED);
    match token[0] {
        b'"' => unescape(token).into_owned(),
        b'{' | OBJECT_MARK => "[object Object]".to_string(),
        b'[' => {
            // items are joined, nulls are empty
            let items: Vec<Box<RawValue>> = serde_json::from_slice(token).unwrap_or_default();
            let items = items.iter().map(|x| match x.get() {
                "null" => String::new(),
                item => template_text(Some(item.as_bytes())),
            });
            items.collect::<Vec<_>>().join(",")
        }
        _ => String::from_utf8_lossy(token).into_owned(),
    }
}

/// Milliseconds since 1970, `text` was created by Date.toISOString.
pub fn parse_iso_date(text: &str) -> Option<i64> {
    if text.starts_with(['+', '-']) {
        // years with 6 digits, chrono doesn't support all of them. The calendar repeats every 400 years.
        let year: i64 = text.get(..7)?.parse().ok()?;
        let same = format!("{:04}{}", year.rem_euclid(400) + 2000, text.get(7..)?);
        let periods = year.div_euclid(400) - 5;
        return Some(parse_iso_date(&same)? + periods * 146_097 * 86_400_000);
    }
    let date = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    Some(date.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(input: &str) -> Result<String, InvalidJson> {
        let mut out = vec![];
        normalize(&mut out, input.as_bytes()).map(|()| String::from_utf8(out).unwrap())
    }

    #[test]
    fn dates() {
        assert_eq!(parse_iso_date("1970-01-01T00:00:00.005Z"), Some(5));
        let last = 8_640_000_000_000_000;
        assert_eq!(parse_iso_date("+275760-09-13T00:00:00.000Z"), Some(last));
        assert_eq!(parse_iso_date("-271821-04-20T00:00:00.000Z"), Some(-last));
        assert_eq!(parse_iso_date("x"), None);
    }

    #[test]
    fn normalizes() {
        for (input, output) in [
            (
                r#" { "a" : [ 1 , 2.50, -0, 1E3 ] } "#,
                r#"{"a":[1,2.5,0,1000]}"#,
            ),
            (
                r#"{"b":1,"2":2,"a":3,"1":4,"b":5}"#,
                r#"{"1":4,"2":2,"b":5,"a":3}"#,
            ),
            (
                r#"{"x":12345678901234567890}"#,
                r#"{"x":12345678901234567000}"#,
            ),
            (
                r#"["\u0041\/\u001F\u00e9\ud83d\ude00\uD800x"]"#,
                r#"["A/\u001fé😀\ud800x"]"#,
            ),
            (r#"{"x":1e999,"y":NaN}"#, r#"{"x":null,"y":NaN}"#),
            (r#"{"x":P{ },"y":1}"#, r#"{"x":P{},"y":1}"#),
            (r#"{"x":[NaN],"y":{}}"#, r#"{"x":[null],"y":{}}"#),
            (
                r#"{"01":1,"4294967295":2,"0":3}"#,
                r#"{"0":3,"01":1,"4294967295":2}"#,
            ),
        ] {
            assert_eq!(text(input).as_deref(), Ok(output));
        }
    }

    #[test]
    fn rejects_invalid() {
        for input in [
            "",
            "{",
            "[1,]",
            "{\"a\":1,}",
            "01",
            "1.",
            "\"\t\"",
            "1 2",
            "{a:1}",
            "\"\\x\"",
            "-",
            "nul",
            "\"\\u12\"",
        ] {
            assert_eq!(text(input), Err(InvalidJson), "{input}");
        }
    }

    #[test]
    fn deep_values() {
        let run = || {
            let deep = |depth: usize| text(&("[".repeat(depth) + &"]".repeat(depth))).is_ok();
            (deep(MAX_DEPTH), deep(MAX_DEPTH + 10))
        };
        let thread = std::thread::Builder::new().stack_size(STACK_SIZE);
        assert_eq!(thread.spawn(run).unwrap().join().unwrap(), (true, false));
    }

    #[test]
    fn fields() {
        let row = br#"{"a":"x,\"}","b":{"c":[1,"]"]},"d":-1.5,"e":null}"#;
        let mut fields = Fields::default();
        fields.read(row);
        let values: Vec<_> = fields
            .iter(row)
            .map(|x| String::from_utf8_lossy(x.1).into_owned())
            .collect();
        assert_eq!(values, [r#""x,\"}""#, r#"{"c":[1,"]"]}"#, "-1.5", "null"]);
        assert_eq!(fields.get(row, b"\"d\"", 0), Some(&b"-1.5"[..]));
        assert_eq!(fields.get(row, b"\"x\"", 0), None);
        fields.read(b"{}");
        assert_eq!(fields.iter(b"{}").count(), 0);
        assert_eq!(unescape(br#""a\n\"\ud800\u0001""#), "a\n\"\u{fffd}\u{1}");
    }
}
