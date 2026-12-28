//! JS values and their conversions, as they are used in comparisons of the data grid.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::rows::write_js_number;

/// The request has to be processed by the JS implementation. It is used for everything uncertain, including broken files:
/// JS then returns the right error.
#[derive(Debug)]
pub struct Unsupported;

impl From<std::io::Error> for Unsupported {
    fn from(_: std::io::Error) -> Self {
        Unsupported
    }
}

pub type Res<T> = Result<T, Unsupported>;

/// Deeper values are not checked
const MAX_DEPTH: usize = 500;

/// Properties found in every object, when the object doesn't have them itself
const PROTOTYPE_PROPERTIES: &[&str] = &[
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
    "__proto__",
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
];

#[derive(Debug, Clone)]
pub enum Js<'a> {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Cow<'a, str>),
    /// JSON text of the object
    Obj(Cow<'a, str>),
    Arr(Cow<'a, str>),
}

struct Scanner<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Scanner { text, position: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.position).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    fn token(&mut self, token: u8) -> Res<()> {
        if self.peek() != Some(token) {
            return Err(Unsupported);
        }
        self.position += 1;
        Ok(())
    }

    fn string(&mut self) -> Res<&'a str> {
        let start = self.position;
        self.token(b'"')?;
        let bytes = self.text.as_bytes();
        loop {
            let length = bytes[self.position..]
                .iter()
                .position(|x| matches!(x, b'"' | b'\\' | 0..=0x1f))
                .ok_or(Unsupported)?;
            self.position += length + 1;
            match bytes[self.position - 1] {
                b'"' => return Ok(&self.text[start..self.position]),
                b'\\' => {}
                _ => return Err(Unsupported),
            }
            self.position += match bytes.get(self.position).ok_or(Unsupported)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => 1,
                b'u' => bytes
                    .get(self.position + 1..self.position + 5)
                    .filter(|x| x.iter().all(u8::is_ascii_hexdigit))
                    .map(|_| 5)
                    .ok_or(Unsupported)?,
                _ => return Err(Unsupported),
            };
        }
    }

    fn digits(&mut self) -> Res<usize> {
        let start = self.position;
        while self.peek().is_some_and(|x| x.is_ascii_digit()) {
            self.position += 1;
        }
        let count = self.position - start;
        (count > 0).then_some(count).ok_or(Unsupported)
    }

    fn number(&mut self) -> Res<()> {
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        let first_digit = self.peek();
        if self.digits()? > 1 && first_digit == Some(b'0') {
            return Err(Unsupported);
        }
        if self.peek() == Some(b'.') {
            self.position += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.peek(), Some(b'-' | b'+')) {
                self.position += 1;
            }
            self.digits()?;
        }
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Res<&'a str> {
        let start = self.position;
        let rest = &self.text.as_bytes()[start..];
        match rest.first().ok_or(Unsupported)? {
            b'"' => return self.string(),
            b'{' if depth < MAX_DEPTH => self.object(depth, |_, _| {})?,
            b'[' if depth < MAX_DEPTH => self.array(depth, |_| {})?,
            b'n' if rest.starts_with(b"null") => self.position += 4,
            b't' if rest.starts_with(b"true") => self.position += 4,
            b'f' if rest.starts_with(b"false") => self.position += 5,
            _ => self.number()?,
        }
        Ok(&self.text[start..self.position])
    }

    fn items(&mut self, end: u8, mut item: impl FnMut(&mut Self) -> Res<()>) -> Res<()> {
        self.position += 1;
        self.skip_whitespace();
        if self.peek() == Some(end) {
            self.position += 1;
            return Ok(());
        }
        loop {
            self.skip_whitespace();
            item(self)?;
            self.skip_whitespace();
            if self.peek() != Some(b',') {
                return self.token(end);
            }
            self.position += 1;
        }
    }

    fn object(&mut self, depth: usize, mut field: impl FnMut(&'a str, &'a str)) -> Res<()> {
        self.items(b'}', |scanner| {
            let key = scanner.string()?;
            scanner.skip_whitespace();
            scanner.token(b':')?;
            scanner.skip_whitespace();
            field(key, scanner.value(depth + 1)?);
            Ok(())
        })
    }

    fn array(&mut self, depth: usize, mut item: impl FnMut(&'a str)) -> Res<()> {
        self.items(b']', |scanner| {
            item(scanner.value(depth + 1)?);
            Ok(())
        })
    }

    fn end(&mut self) -> Res<()> {
        self.skip_whitespace();
        (self.position == self.text.len())
            .then_some(())
            .ok_or(Unsupported)
    }
}

/// Checks that the line can be read by JSON.parse
pub fn check_json(line: &[u8]) -> Res<&str> {
    let text = std::str::from_utf8(line).map_err(|_| Unsupported)?;
    let mut scanner = Scanner::new(text);
    scanner.skip_whitespace();
    scanner.value(0)?;
    scanner.end()?;
    Ok(text)
}

pub fn unescape(token: &str) -> Res<Cow<'_, str>> {
    if !token.contains('\\') {
        return Ok(Cow::Borrowed(&token[1..token.len() - 1]));
    }
    // surrogates without a pair are refused
    serde_json::from_str(token)
        .map(Cow::Owned)
        .map_err(|_| Unsupported)
}

/// Fields of a JSON object, reused for more rows
#[derive(Default)]
pub struct Fields<'a> {
    fields: Vec<(&'a str, &'a str)>,
    has_escaped_key: bool,
}

impl<'a> Fields<'a> {
    pub fn read(&mut self, text: &'a str) -> Res<()> {
        self.fields.clear();
        self.has_escaped_key = false;
        let mut scanner = Scanner::new(text);
        scanner.skip_whitespace();
        if scanner.peek() != Some(b'{') {
            return Err(Unsupported);
        }
        scanner.object(0, |key, value| {
            self.has_escaped_key |= key.contains('\\');
            self.fields.push((key, value));
        })?;
        scanner.end()
    }

    pub fn read_line(&mut self, line: &'a [u8]) -> Res<()> {
        self.read(std::str::from_utf8(line).map_err(|_| Unsupported)?)
    }

    fn position(&self, name: &str) -> Res<Option<usize>> {
        if !self.has_escaped_key {
            let is_name = |key: &str| key.len() == name.len() + 2 && &key[1..key.len() - 1] == name;
            // the last one of duplicate keys is used
            return Ok(self.fields.iter().rposition(|(key, _)| is_name(key)));
        }
        for (index, (key, _)) in self.fields.iter().enumerate().rev() {
            if unescape(key)? == name {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    /// Text of the value `row[name]`
    pub fn token(&self, name: &str) -> Res<Option<&'a str>> {
        let position = self.position(name)?;
        if position.is_none() && PROTOTYPE_PROPERTIES.contains(&name) {
            return Err(Unsupported);
        }
        Ok(position.map(|x| self.fields[x].1))
    }

    /// `row[name]`
    pub fn get(&self, name: &str) -> Res<Js<'a>> {
        self.token(name)?.map_or(Ok(Js::Undefined), Js::parse)
    }

    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Value at the position, None when the key is repeated later
    pub fn value_at(&self, position: usize) -> Res<Option<Js<'a>>> {
        let (key, value) = self.fields[position];
        if self.position(&unescape(key)?)? != Some(position) {
            return Ok(None);
        }
        Js::parse(value).map(Some)
    }

    pub fn token_at(&self, position: usize) -> &'a str {
        self.fields[position].1
    }
}

fn is_js_space(ch: char) -> bool {
    ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}')
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

pub fn text_to_number(text: &str) -> Res<f64> {
    let text = js_trim(text);
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return Ok(0.0);
    }
    if bytes.len() > 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 10,
        };
        if radix != 10 {
            if !text[2..].chars().all(|x| x.is_digit(radix)) {
                return Ok(f64::NAN);
            }
            let number = u64::from_str_radix(&text[2..], radix).map_err(|_| Unsupported)?;
            return Ok(number as f64);
        }
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if unsigned == "Infinity" {
        let is_negative = bytes[0] == b'-';
        return Ok(if is_negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    // unlike JS, `parse` accepts also other names
    if !unsigned.starts_with(|x: char| x.is_ascii_digit() || x == '.') {
        return Ok(f64::NAN);
    }
    Ok(text.parse().unwrap_or(f64::NAN))
}

/// The same order as of strings in JS, which are compared by UTF-16 units.
pub fn compare_text(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let length = a.len().min(b.len());
    match (0..length).find(|&x| a[x] != b[x]) {
        None => a.len().cmp(&b.len()),
        Some(index) => {
            // characters above U+FFFF are surrogates, which are before U+E000
            let rank = |x: u8| if matches!(x, 0xee | 0xef) { x + 16 } else { x };
            // the first byte 0xf0-0xf4 is lower than 0xfe
            rank(a[index]).cmp(&rank(b[index]))
        }
    }
}

pub fn number_to_text(value: f64) -> String {
    let mut res = vec![];
    write_js_number(&mut res, value);
    String::from_utf8(res).expect("number")
}

impl<'a> Js<'a> {
    /// `token` is a valid JSON text without surrounding spaces
    pub fn parse(token: &'a str) -> Res<Js<'a>> {
        Ok(match token.as_bytes()[0] {
            b'"' => Js::Str(unescape(token)?),
            b'{' => Js::Obj(Cow::Borrowed(token)),
            b'[' => Js::Arr(Cow::Borrowed(token)),
            b'n' => Js::Null,
            b't' => Js::Bool(true),
            b'f' => Js::Bool(false),
            _ => {
                let value: f64 = token.parse().map_err(|_| Unsupported)?;
                // it would be null in the sorted copy of the file
                if !value.is_finite() {
                    return Err(Unsupported);
                }
                Js::Num(value)
            }
        })
    }

    pub fn into_owned(self) -> Js<'static> {
        let own = |x: Cow<str>| Cow::Owned(x.into_owned());
        match self {
            Js::Undefined => Js::Undefined,
            Js::Null => Js::Null,
            Js::Bool(x) => Js::Bool(x),
            Js::Num(x) => Js::Num(x),
            Js::Str(x) => Js::Str(own(x)),
            Js::Obj(x) => Js::Obj(own(x)),
            Js::Arr(x) => Js::Arr(own(x)),
        }
    }

    pub fn is_nullish(&self) -> bool {
        matches!(self, Js::Undefined | Js::Null)
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Js::Undefined | Js::Null => false,
            Js::Bool(x) => *x,
            Js::Num(x) => *x != 0.0,
            Js::Str(x) => !x.is_empty(),
            Js::Obj(_) | Js::Arr(_) => true,
        }
    }

    /// `value.toString()`
    pub fn text(&self) -> Res<Cow<'_, str>> {
        Ok(match self {
            Js::Undefined | Js::Null => return Err(Unsupported),
            Js::Bool(x) => Cow::Borrowed(if *x { "true" } else { "false" }),
            Js::Num(x) => Cow::Owned(number_to_text(*x)),
            Js::Str(x) => Cow::Borrowed(x),
            Js::Obj(x) => {
                let mut fields = Fields::default();
                fields.read(x)?;
                for name in ["toString", "valueOf"] {
                    if fields.position(name)?.is_some() {
                        return Err(Unsupported);
                    }
                }
                Cow::Borrowed("[object Object]")
            }
            Js::Arr(x) => {
                let mut items = vec![];
                Scanner::new(x).array(0, |item| items.push(item))?;
                let mut res = String::new();
                for (index, item) in items.into_iter().enumerate() {
                    if index > 0 {
                        res.push(',');
                    }
                    let item = Js::parse(item)?;
                    if !item.is_nullish() {
                        res.push_str(&item.text()?);
                    }
                }
                Cow::Owned(res)
            }
        })
    }

    /// Port of extractRawValue in evaluateCondition.ts
    pub fn raw_value(self) -> Res<Js<'a>> {
        let Js::Obj(text) = &self else {
            return Ok(self);
        };
        let mut fields = Fields::default();
        fields.read(text)?;
        for name in ["$bigint", "$oid", "$decimal"] {
            let value = fields.get(name)?;
            if value.is_truthy() {
                return Ok(value.into_owned());
            }
        }
        Ok(self)
    }

    /// Objects are converted to strings
    pub fn into_primitive(self) -> Res<Js<'a>> {
        match self {
            Js::Obj(_) | Js::Arr(_) => Ok(Js::Str(Cow::Owned(self.text()?.into_owned()))),
            _ => Ok(self),
        }
    }

    /// Number for a comparison, the value has to be primitive
    pub fn number(&self) -> Res<f64> {
        match self {
            Js::Undefined => Ok(f64::NAN),
            Js::Null => Ok(0.0),
            Js::Bool(x) => Ok(f64::from(u8::from(*x))),
            Js::Num(x) => Ok(*x),
            Js::Str(x) => text_to_number(x),
            Js::Obj(_) | Js::Arr(_) => Err(Unsupported),
        }
    }
}

/// `a == b`
pub fn loose_equals(a: &Js, b: &Js) -> Res<bool> {
    let is_object = |x: &Js| matches!(x, Js::Obj(_) | Js::Arr(_));
    if a.is_nullish() || b.is_nullish() {
        return Ok(a.is_nullish() && b.is_nullish());
    }
    match (a, b) {
        (Js::Str(a), Js::Str(b)) => return Ok(a == b),
        // the same object can be on both sides
        _ if is_object(a) && is_object(b) => return Err(Unsupported),
        _ => {}
    }
    if is_object(a) {
        return loose_equals(&a.clone().into_primitive()?, b);
    }
    if is_object(b) {
        return loose_equals(a, &b.clone().into_primitive()?);
    }
    Ok(a.number()? == b.number()?)
}

/// Result of `a < b`, `a > b`. None when both are false and also `a <= b` is false.
pub fn relational_compare(a: Js, b: Js) -> Res<Option<Ordering>> {
    let (a, b) = (a.into_primitive()?, b.into_primitive()?);
    if let (Js::Str(a), Js::Str(b)) = (&a, &b) {
        return Ok(Some(compare_text(a, b)));
    }
    Ok(a.number()?.partial_cmp(&b.number()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_text() {
        let number = |x: &str| text_to_number(x).unwrap();
        for (text, expected) in [
            ("", 0.0),
            (" \u{feff}12\n", 12.0),
            ("+1.", 1.0),
            (".5e1", 5.0),
            ("0x1F", 31.0),
            ("-Infinity", f64::NEG_INFINITY),
        ] {
            assert_eq!(number(text), expected, "{text}");
        }
        for text in [
            "inf", "nan", "1_0", "-0x1", "1 2", "infinity", ".", "e5", "0x", "+", "\u{85}1",
        ] {
            assert!(number(text).is_nan(), "{text}");
        }
    }

    #[test]
    fn text_order() {
        let mut texts = [
            "\u{ff}",
            "\u{e000}",
            "\u{1f600}",
            "\u{ffff}",
            "\u{d7ff}",
            "a",
            "",
            "ab",
        ];
        texts.sort_by(|a, b| compare_text(a, b));
        let mut expected = texts;
        expected.sort_by_key(|x| x.encode_utf16().collect::<Vec<_>>());
        assert_eq!(texts, expected);
    }

    #[test]
    fn checks_json() {
        for text in [
            " {\"a\": [1, -2.5e+3, null, true]} ",
            "\"\\ud800\"",
            "[]",
            "0",
        ] {
            assert!(check_json(text.as_bytes()).is_ok(), "{text}");
        }
        for text in [
            "",
            "{",
            "{\"a\":1,}",
            "[1,]",
            "01",
            "1.",
            "nul",
            "\"\t\"",
            "{} {}",
            "'a'",
            "\u{feff}1",
            "\"\\x\"",
        ] {
            assert!(check_json(text.as_bytes()).is_err(), "{text}");
        }
    }
}
