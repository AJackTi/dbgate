//! Conversion of imported rows to BSON, with the result of `EJSON.deserialize`.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use super::bson::{finish_document, kind};
use crate::copy::json::unescape;

/// The row has to be converted by the JS library: rare types, unusual formats of common types and invalid values.
#[derive(Debug, PartialEq)]
pub struct NeedsLibrary;

type Res = Result<(), NeedsLibrary>;

/// Appends a document created from normalized JSON. `new_id` is used when the row has no ID.
pub fn write_document(out: &mut Vec<u8>, row: &[u8], new_id: impl FnOnce() -> [u8; 12]) -> Res {
    let mut converter = Converter {
        out,
        input: row,
        position: 0,
    };
    converter.document(new_id)
}

struct Converter<'a> {
    out: &'a mut Vec<u8>,
    input: &'a [u8],
    position: usize,
}

/// Names changing the meaning of an object, see `deserializeValue` in the BSON library
fn is_type_name(name: &[u8]) -> bool {
    const NAMES: [&str; 18] = [
        "$undefined",
        "$oid",
        "$binary",
        "$uuid",
        "$symbol",
        "$numberInt",
        "$numberDecimal",
        "$numberDouble",
        "$numberLong",
        "$minKey",
        "$maxKey",
        "$regex",
        "$regularExpression",
        "$timestamp",
        "$date",
        "$code",
        "$ref",
        "$dbPointer",
    ];
    // escaped names are compared by the library
    name.starts_with(b"$") && (name.contains(&b'\\') || NAMES.iter().any(|x| x.as_bytes() == name))
}

impl<'a> Converter<'a> {
    fn peek(&self) -> u8 {
        self.input.get(self.position).copied().unwrap_or(0)
    }

    /// Input was already checked, it is never invalid.
    fn expect(&mut self, text: &[u8]) -> Res {
        if !self.input[self.position..].starts_with(text) {
            return Err(NeedsLibrary);
        }
        self.position += text.len();
        Ok(())
    }

    /// String including quotes
    fn string_token(&mut self) -> Result<&'a [u8], NeedsLibrary> {
        self.expect(b"\"")?;
        let start = self.position - 1;
        loop {
            let rest = &self.input[self.position..];
            let length = rest
                .iter()
                .position(|x| matches!(x, b'"' | b'\\'))
                .ok_or(NeedsLibrary)?;
            self.position += length + 1;
            if rest[length] == b'"' {
                return Ok(&self.input[start..self.position]);
            }
            self.position += 1;
        }
    }

    /// Header of an element, its kind is set later.
    fn name(&mut self, token: &[u8]) -> Result<usize, NeedsLibrary> {
        let start = self.out.len();
        let name = unescape(token);
        if name.contains('\0') {
            return Err(NeedsLibrary);
        }
        self.out.push(0);
        self.out.extend_from_slice(name.as_bytes());
        self.out.push(0);
        Ok(start)
    }

    fn document(&mut self, new_id: impl FnOnce() -> [u8; 12]) -> Res {
        let start = self.out.len();
        self.out.extend_from_slice(&[0; 4]);
        self.expect(b"{")?;
        let mut has_id = false;
        while self.peek() != b'}' {
            let token = self.string_token()?;
            self.expect(b":")?;
            if is_type_name(&token[1..token.len() - 1]) {
                return Err(NeedsLibrary);
            }
            if token == b"\"_id\"" {
                if self.peek() == b'n' {
                    // replaced by a new one
                    self.expect(b"null")?;
                    self.separator(b'}')?;
                    continue;
                }
                has_id = true;
            }
            self.element(token)?;
            self.separator(b'}')?;
        }
        self.expect(b"}")?;
        if !has_id {
            self.out.push(kind::OBJECT_ID);
            self.out.extend_from_slice(b"_id\0");
            self.out.extend_from_slice(&new_id());
        }
        self.out.push(0);
        finish_document(self.out, start);
        Ok(())
    }

    fn separator(&mut self, end: u8) -> Res {
        if self.peek() == end {
            return Ok(());
        }
        self.expect(b",")
    }

    fn element(&mut self, name_token: &[u8]) -> Res {
        let kind_position = self.name(name_token)?;
        let kind = self.value()?;
        self.out[kind_position] = kind;
        Ok(())
    }

    fn value(&mut self) -> Result<u8, NeedsLibrary> {
        Ok(match self.peek() {
            b'"' => {
                let text = unescape(self.string_token()?);
                self.write_string(&text);
                kind::STRING
            }
            b'{' => self.object()?,
            b'[' => {
                self.array()?;
                kind::ARRAY
            }
            b'n' => {
                self.expect(b"null")?;
                kind::NULL
            }
            b't' => {
                self.expect(b"true")?;
                self.out.push(1);
                kind::BOOLEAN
            }
            b'f' => {
                self.expect(b"false")?;
                self.out.push(0);
                kind::BOOLEAN
            }
            _ => {
                let value = self.number()?;
                if value.fract() == 0.0
                    && value.abs() < 2_147_483_648.0
                    && value.to_bits() != MINUS_ZERO
                {
                    self.out.extend_from_slice(&(value as i32).to_le_bytes());
                    kind::INT32
                } else if value == -2_147_483_648.0 {
                    self.out.extend_from_slice(&i32::MIN.to_le_bytes());
                    kind::INT32
                } else {
                    self.out.extend_from_slice(&value.to_le_bytes());
                    kind::DOUBLE
                }
            }
        })
    }

    fn number(&mut self) -> Result<f64, NeedsLibrary> {
        let rest = &self.input[self.position..];
        let is_part = |x: &u8| x.is_ascii_digit() || matches!(x, b'-' | b'+' | b'.' | b'e');
        let length = rest.iter().position(|x| !is_part(x)).unwrap_or(rest.len());
        let text = std::str::from_utf8(&rest[..length]).map_err(|_| NeedsLibrary)?;
        self.position += length;
        text.parse().map_err(|_| NeedsLibrary)
    }

    fn write_string(&mut self, text: &str) {
        self.out
            .extend_from_slice(&(text.len() as i32 + 1).to_le_bytes());
        self.out.extend_from_slice(text.as_bytes());
        self.out.push(0);
    }

    fn array(&mut self) -> Res {
        self.expect(b"[")?;
        let start = self.out.len();
        self.out.extend_from_slice(&[0; 4]);
        let mut index = 0;
        while self.peek() != b']' {
            self.element(format!("\"{index}\"").as_bytes())?;
            self.separator(b']')?;
            index += 1;
        }
        self.expect(b"]")?;
        self.out.push(0);
        finish_document(self.out, start);
        Ok(())
    }

    fn object(&mut self) -> Result<u8, NeedsLibrary> {
        self.expect(b"{")?;
        let start = self.out.len();
        self.out.extend_from_slice(&[0; 4]);
        let mut is_first = true;
        while self.peek() != b'}' {
            let token = self.string_token()?;
            self.expect(b":")?;
            if is_type_name(&token[1..token.len() - 1]) {
                if !is_first {
                    return Err(NeedsLibrary);
                }
                self.out.truncate(start);
                let kind = self.typed_value(token)?;
                self.expect(b"}")?;
                return Ok(kind);
            }
            is_first = false;
            self.element(token)?;
            self.separator(b'}')?;
        }
        self.expect(b"}")?;
        self.out.push(0);
        finish_document(self.out, start);
        Ok(kind::DOCUMENT)
    }

    /// The usual format of common types, eg. `{"$oid":"..."}`. The object must not have any other properties.
    fn typed_value(&mut self, name: &[u8]) -> Result<u8, NeedsLibrary> {
        match name {
            b"\"$oid\"" => {
                let token = self.string_token()?;
                let digits = &token[1..token.len() - 1];
                if digits.len() != 24 {
                    return Err(NeedsLibrary);
                }
                for pair in digits.chunks(2) {
                    let digit = |x: u8| char::from(x).to_digit(16).ok_or(NeedsLibrary);
                    let byte = digit(pair[0])? << 4 | digit(pair[1])?;
                    self.out.push(byte as u8);
                }
                Ok(kind::OBJECT_ID)
            }
            b"\"$date\"" => {
                let time = if self.peek() == b'"' {
                    let token = self.string_token()?;
                    parse_date(&token[1..token.len() - 1])?
                } else {
                    let value = self.number()?;
                    if value.fract() != 0.0 || value.abs() > 8.64e15 {
                        return Err(NeedsLibrary);
                    }
                    value as i64
                };
                self.out.extend_from_slice(&time.to_le_bytes());
                Ok(kind::DATE)
            }
            b"\"$binary\"" => {
                self.expect(b"{\"base64\":")?;
                let token = self.string_token()?;
                let data = STANDARD
                    .decode(&token[1..token.len() - 1])
                    .map_err(|_| NeedsLibrary)?;
                let mut sub_type = 0;
                if self.peek() == b',' {
                    self.expect(b",\"subType\":")?;
                    let token = self.string_token()?;
                    sub_type = match &token[1..token.len() - 1] {
                        b"00" => 0,
                        b"04" if data.len() == 16 => 4,
                        b"05" => 5,
                        _ => return Err(NeedsLibrary),
                    };
                }
                self.expect(b"}")?;
                self.out
                    .extend_from_slice(&(data.len() as i32).to_le_bytes());
                self.out.push(sub_type);
                self.out.extend_from_slice(&data);
                Ok(kind::BINARY)
            }
            b"\"$numberDecimal\"" => {
                let token = self.string_token()?;
                let value = parse_decimal(&token[1..token.len() - 1])?;
                self.out.extend_from_slice(&value.to_le_bytes());
                Ok(kind::DECIMAL128)
            }
            _ => Err(NeedsLibrary),
        }
    }
}

const MINUS_ZERO: u64 = 1 << 63;

/// Only the format of `Date.toISOString`, milliseconds can be missing.
fn parse_date(text: &[u8]) -> Result<i64, NeedsLibrary> {
    let is_valid = matches!(text.len(), 20 | 24)
        && text.iter().enumerate().all(|(index, x)| match index {
            4 | 7 => *x == b'-',
            10 => *x == b'T',
            13 | 16 => *x == b':',
            19 if text.len() == 24 => *x == b'.',
            index if index == text.len() - 1 => *x == b'Z',
            _ => x.is_ascii_digit(),
        });
    if !is_valid {
        return Err(NeedsLibrary);
    }
    let number = |start: usize, end: usize| {
        text[start..end]
            .iter()
            .fold(0, |res, x| res * 10 + u32::from(x - b'0'))
    };
    let milliseconds = if text.len() == 24 { number(20, 23) } else { 0 };
    let date = chrono::NaiveDate::from_ymd_opt(number(0, 4) as i32, number(5, 7), number(8, 10));
    // JS accepts some other values, eg. 24:00 or the 31st day of all months
    date.and_then(|x| {
        x.and_hms_milli_opt(number(11, 13), number(14, 16), number(17, 19), milliseconds)
    })
    .map(|x| x.and_utc().timestamp_millis())
    .ok_or(NeedsLibrary)
}

/// Only numbers without an exponent, which don't have to be rounded.
fn parse_decimal(text: &[u8]) -> Result<u128, NeedsLibrary> {
    let (is_negative, digits) = match text {
        [b'-', rest @ ..] => (true, rest),
        _ => (false, text),
    };
    let (integer, fraction) = match digits.iter().position(|x| *x == b'.') {
        Some(position) => (&digits[..position], &digits[position + 1..]),
        None => (digits, &[][..]),
    };
    let has_point = integer.len() < digits.len();
    let is_number = |x: &[u8]| !x.is_empty() && x.iter().all(u8::is_ascii_digit);
    if !is_number(integer)
        || (has_point && !is_number(fraction))
        || integer.len() + fraction.len() > 34
    {
        return Err(NeedsLibrary);
    }
    let significand = integer
        .iter()
        .chain(fraction)
        .fold(0, |res: u128, x| res * 10 + u128::from(x - b'0'));
    let exponent = 6176 - fraction.len() as u128;
    Ok(u128::from(is_negative) << 127 | exponent << 113 | significand)
}

#[cfg(test)]
mod tests {
    use super::super::to_json::{write_document as to_json, Format};
    use super::*;

    fn round_trip(row: &str) -> Result<String, NeedsLibrary> {
        let mut document = vec![];
        write_document(&mut document, row.as_bytes(), || [1; 12])?;
        let mut out = vec![];
        to_json(&mut out, &document, Format::Extended).unwrap();
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn documents() {
        for row in [
            r#"{"_id":1,"a":-2147483648,"b":2147483648,"c":1.5,"d":"ž\n\"","e":[],"f":{},"g":[1,[true,null]]}"#,
            r#"{"_id":{"$oid":"00112233445566778899aabb"},"b":{"$binary":{"base64":"AAE=","subType":"00"}}}"#,
            r#"{"_id":0,"d":{"$date":"2024-02-29T01:02:03Z"},"e":{"$date":"1970-01-01T00:00:00.001Z"}}"#,
            r#"{"_id":0,"d":{"$numberDecimal":"-12.340"},"e":{"$bigint":"5"},"f":{"$other":{"$decimal":"1"}}}"#,
        ] {
            assert_eq!(round_trip(row).as_deref(), Ok(row));
        }
        let with_id = r#"{"a":1,"_id":{"$oid":"010101010101010101010101"}}"#;
        assert_eq!(round_trip(r#"{"a":1}"#).as_deref(), Ok(with_id));
        assert_eq!(round_trip(r#"{"_id":null,"a":1}"#).as_deref(), Ok(with_id));
    }

    #[test]
    fn values_for_the_library() {
        for row in [
            r#"{"a":{"$oid":"x"}}"#,
            r#"{"a":{"$oid":"00112233445566778899aabb","x":1}}"#,
            r#"{"a":{"x":1,"$oid":"00112233445566778899aabb"}}"#,
            r#"{"a":{"$date":"2024-01-01"}}"#,
            r#"{"a":{"$date":"2024-02-31T00:00:00Z"}}"#,
            r#"{"a":{"$date":{"$numberLong":"1"}}}"#,
            r#"{"a":{"$numberDecimal":"1E5"}}"#,
            r#"{"a":{"$numberLong":"1"}}"#,
            r#"{"a":[{"$ref":"x","$id":1}]}"#,
            r#"{"$date":1}"#,
            r#"{"a\u0000":1}"#,
        ] {
            assert_eq!(round_trip(row), Err(NeedsLibrary), "{row}");
        }
    }
}
