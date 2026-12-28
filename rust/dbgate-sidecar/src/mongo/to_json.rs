//! Conversion of BSON to the same JSON as is created by the JS driver.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::Write;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use super::bson::{
    elements, kind, read_i32, split_cstring, split_string, take_document, Element, InvalidBson,
};
use crate::copy::json::property_order;
use crate::rows::{
    write_date_mark, write_js_number, write_json_string, write_non_finite, write_object_mark,
    MAX_SAFE_INTEGER,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    /// Result of `serializeMongoData`: relaxed extended JSON, integers which are not safe in JS are `$bigint`
    Extended,
    /// JSON.stringify of a document from the JS driver, used by `readJsonQuery`
    Stringify,
    /// The same for rows copied to another format, objects are marked (see `rows::keep_js_values`)
    Row,
}

impl From<InvalidBson> for String {
    fn from(_: InvalidBson) -> Self {
        "corrupt bson message".to_string()
    }
}

type Res = Result<(), String>;

/// Appends `document` as one JSON object.
pub fn write_document(out: &mut Vec<u8>, document: &[u8], format: Format) -> Res {
    write_object(out, document, format, 0)
}

fn text(bytes: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(bytes).map_err(|_| "Invalid UTF-8 string in BSON document".to_string())
}

/// Written property
struct Property<'a> {
    name: &'a [u8],
    key: std::ops::Range<usize>,
    /// Including the key
    end: usize,
}

fn write_object(out: &mut Vec<u8>, document: &[u8], format: Format, depth: usize) -> Res {
    if let Some(reference) = DbRef::parse(document)? {
        if format == Format::Row && depth == 1 {
            write_object_mark(out);
        }
        return reference.write(out, format, depth);
    }
    out.push(b'{');
    write_properties(out, elements(document), format, depth)?;
    out.push(b'}');
    Ok(())
}

fn write_properties<'a>(
    out: &mut Vec<u8>,
    items: impl Iterator<Item = Result<Element<'a>, InvalidBson>>,
    format: Format,
    depth: usize,
) -> Res {
    let start = out.len();
    let mut properties: Vec<Property> = vec![];
    // keys which are numbers are the first ones in JS objects
    let mut has_index = false;
    for element in items {
        let element = element?;
        if element.name == b"_bsontype" && format == Format::Extended {
            check_bson_type(&element)?;
        }
        if element.kind == kind::UNDEFINED && format != Format::Extended {
            continue;
        }
        if !properties.is_empty() {
            out.push(b',');
        }
        let key_start = out.len();
        write_json_string(out, &String::from_utf8_lossy(element.name));
        let key = key_start..out.len();
        out.push(b':');
        write_value(out, &element, format, depth + 1)?;
        has_index |= element.name.first().is_some_and(u8::is_ascii_digit);
        properties.push(Property {
            name: element.name,
            key,
            end: out.len(),
        });
    }
    if has_index || has_duplicates(&properties) {
        let written = out.split_off(start);
        let key = |x: &Property| x.key.start - start..x.key.end - start;
        let order = property_order(properties.iter().map(|x| &written[key(x)]));
        for (position, index) in order.into_iter().enumerate() {
            if position > 0 {
                out.push(b',');
            }
            let property = &properties[index];
            out.extend_from_slice(&written[property.key.start - start..property.end - start]);
        }
    }
    Ok(())
}

fn has_duplicates(properties: &[Property]) -> bool {
    if properties.len() > 50 {
        let mut used = std::collections::HashSet::with_capacity(properties.len());
        return !properties.iter().all(|x| used.insert(x.name));
    }
    properties
        .iter()
        .enumerate()
        .any(|(index, x)| properties[..index].iter().any(|y| y.name == x.name))
}

/// The serializer considers such documents to be values created by another version of the library.
fn check_bson_type(element: &Element) -> Res {
    let type_name = match element.kind {
        kind::UNDEFINED => return Ok(()),
        kind::STRING | kind::SYMBOL => {
            return Err("Unsupported BSON version, bson types must be from bson 6.x.x".to_string());
        }
        kind::DOUBLE | kind::INT32 | kind::INT64 => "number",
        kind::BOOLEAN => "boolean",
        _ => "object",
    };
    Err(format!("_bsontype must be a string, but was: {type_name}"))
}

fn write_value(out: &mut Vec<u8>, element: &Element, format: Format, depth: usize) -> Res {
    let is_extended = format == Format::Extended;
    let value = element.value;
    let is_column = format == Format::Row && depth == 1;
    if is_column && is_js_object(element)? {
        write_object_mark(out);
    }
    match element.kind {
        kind::DOUBLE => {
            let value = f64::from_le_bytes(array(value)?);
            if is_column && !value.is_finite() {
                write_non_finite(out, non_finite_text(value));
            } else {
                write_double(out, value, format);
            }
        }
        kind::STRING | kind::SYMBOL => write_json_string(out, text(split_string(value)?.0)?),
        kind::DOCUMENT => write_object(out, value, format, depth)?,
        kind::ARRAY => write_array(out, value, format, depth)?,
        kind::BINARY => write_binary(out, value, format)?,
        kind::OBJECT_ID => write_object_id(out, value, format),
        kind::BOOLEAN => out.extend_from_slice(if value[0] != 0 { b"true" } else { b"false" }),
        kind::DATE => {
            let time = i64::from_le_bytes(array(value)?);
            if is_column && time.unsigned_abs() <= MAX_DATE {
                write_date_mark(out);
            }
            write_date(out, time, format);
        }
        kind::UNDEFINED | kind::NULL => out.extend_from_slice(b"null"),
        kind::REGEX => write_regex(out, value, format)?,
        kind::DB_POINTER => {
            let (namespace, id) = split_string(value)?;
            let id = Element {
                kind: kind::OBJECT_ID,
                name: b"$id",
                value: id,
            };
            DbRef::new(text(namespace)?, id, None, vec![]).write(out, format, depth)?;
        }
        kind::CODE => {
            out.extend_from_slice(if is_extended {
                b"{\"$code\":"
            } else {
                b"{\"code\":"
            });
            write_json_string(out, text(split_string(value)?.0)?);
            out.push(b'}');
        }
        kind::CODE_WITH_SCOPE => {
            let (code, rest) = split_string(value.get(4..).ok_or(InvalidBson)?)?;
            out.extend_from_slice(if is_extended {
                b"{\"$code\":"
            } else {
                b"{\"code\":"
            });
            write_json_string(out, text(code)?);
            let scope_key: &[u8] = if is_extended {
                b",\"$scope\":"
            } else {
                b",\"scope\":"
            };
            out.extend_from_slice(scope_key);
            write_object(out, take_document(rest)?, format, depth + 1)?;
            out.push(b'}');
        }
        kind::INT32 => write!(out, "{}", read_i32(value)?).expect("writing to memory"),
        kind::INT64 => write_long(out, i64::from_le_bytes(array(value)?), format),
        kind::TIMESTAMP => {
            let value = u64::from_le_bytes(array(value)?);
            let res = if !is_extended {
                write!(out, "{{\"$timestamp\":\"{value}\"}}")
            } else if value <= MAX_SAFE_INTEGER {
                // it is an instance of Long
                write!(out, "{value}")
            } else {
                write!(out, "{{\"$bigint\":\"{value}\"}}")
            };
            res.expect("writing to memory");
        }
        kind::DECIMAL128 => {
            let text = decimal_to_string(u128::from_le_bytes(array(value)?));
            write!(out, "{{\"$numberDecimal\":\"{text}\"}}").expect("writing to memory");
        }
        kind::MIN_KEY | kind::MAX_KEY if !is_extended => out.extend_from_slice(b"{}"),
        kind::MIN_KEY => out.extend_from_slice(b"{\"$minKey\":1}"),
        kind::MAX_KEY => out.extend_from_slice(b"{\"$maxKey\":1}"),
        _ => return Err(InvalidBson.into()),
    }
    Ok(())
}

/// Values represented by instances of classes. References and dates are marked separately.
fn is_js_object(element: &Element) -> Result<bool, InvalidBson> {
    Ok(match element.kind {
        kind::BINARY
        | kind::OBJECT_ID
        | kind::REGEX
        | kind::DB_POINTER
        | kind::CODE
        | kind::CODE_WITH_SCOPE
        | kind::TIMESTAMP
        | kind::DECIMAL128
        | kind::MIN_KEY
        | kind::MAX_KEY => true,
        kind::INT64 => !is_js_number(i64::from_le_bytes(array(element.value)?)),
        _ => false,
    })
}

/// The driver doesn't convert bigger values to a number.
fn is_js_number(value: i64) -> bool {
    value.unsigned_abs() <= MAX_SAFE_INTEGER + 1
}

fn non_finite_text(value: f64) -> &'static str {
    match value {
        f64::INFINITY => "Infinity",
        f64::NEG_INFINITY => "-Infinity",
        _ => "NaN",
    }
}

fn array<const N: usize>(value: &[u8]) -> Result<[u8; N], InvalidBson> {
    value.try_into().map_err(|_| InvalidBson)
}

fn write_array(out: &mut Vec<u8>, document: &[u8], format: Format, depth: usize) -> Res {
    out.push(b'[');
    for (index, element) in elements(document).enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_value(out, &element?, format, depth + 1)?;
    }
    out.push(b']');
    Ok(())
}

fn write_double(out: &mut Vec<u8>, value: f64, format: Format) {
    if value.is_finite() {
        write_js_number(out, value);
    } else if format != Format::Extended {
        out.extend_from_slice(b"null");
    } else {
        let text = non_finite_text(value);
        write!(out, "{{\"$numberDouble\":\"{text}\"}}").expect("writing to memory");
    }
}

fn write_long(out: &mut Vec<u8>, value: i64, format: Format) {
    let res = if is_js_number(value) {
        write!(out, "{value}")
    } else if format == Format::Extended {
        write!(out, "{{\"$bigint\":\"{value}\"}}")
    } else {
        let (low, high) = (value as i32, (value >> 32) as i32);
        write!(out, "{{\"low\":{low},\"high\":{high},\"unsigned\":false}}")
    };
    res.expect("writing to memory");
}

fn write_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)]);
        out.push(DIGITS[usize::from(byte & 15)]);
    }
}

fn write_object_id(out: &mut Vec<u8>, id: &[u8], format: Format) {
    if format == Format::Extended {
        out.extend_from_slice(b"{\"$oid\":\"");
    } else {
        out.push(b'"');
    }
    write_hex(out, id);
    out.push(b'"');
    if format == Format::Extended {
        out.push(b'}');
    }
}

fn write_base64(out: &mut Vec<u8>, bytes: &[u8]) {
    let start = out.len();
    out.resize(start + bytes.len().div_ceil(3) * 4, 0);
    STANDARD
        .encode_slice(bytes, &mut out[start..])
        .expect("size was computed");
}

fn write_binary(out: &mut Vec<u8>, value: &[u8], format: Format) -> Res {
    const OLD_BINARY: u8 = 2;
    const UUID: u8 = 4;
    let sub_type = value[4];
    let mut bytes = &value[5..];
    if sub_type == OLD_BINARY {
        // contains the length once more
        let length = read_i32(bytes)?;
        bytes = &bytes[4..];
        if length as usize != bytes.len() {
            return Err(InvalidBson.into());
        }
    }
    if format == Format::Extended {
        out.extend_from_slice(b"{\"$binary\":{\"base64\":\"");
        write_base64(out, bytes);
        write!(out, "\",\"subType\":\"{sub_type:02x}\"}}}}").expect("writing to memory");
        return Ok(());
    }
    out.push(b'"');
    if sub_type == UUID && bytes.len() == 16 {
        for (index, part) in [0..4, 4..6, 6..8, 8..10, 10..16].into_iter().enumerate() {
            if index > 0 {
                out.push(b'-');
            }
            write_hex(out, &bytes[part]);
        }
    } else {
        write_base64(out, bytes);
    }
    out.push(b'"');
    Ok(())
}

/// Range of the Date object
const MAX_DATE: u64 = 8_640_000_000_000_000;

fn write_date(out: &mut Vec<u8>, time: i64, format: Format) {
    let is_valid = time.unsigned_abs() <= MAX_DATE;
    let res = if format != Format::Extended {
        if !is_valid {
            return out.extend_from_slice(b"null");
        }
        out.push(b'"');
        write_iso_date(out, time, true);
        out.push(b'"');
        return;
    } else if !is_valid {
        write!(out, "{{\"$date\":{{\"$numberLong\":\"NaN\"}}}}")
    } else if !(0..253_402_318_800_000).contains(&time) {
        write!(out, "{{\"$date\":{{\"$numberLong\":\"{time}\"}}}}")
    } else {
        out.extend_from_slice(b"{\"$date\":\"");
        write_iso_date(out, time, time % 1000 != 0);
        out.write_all(b"\"}")
    };
    res.expect("writing to memory");
}

fn write_iso_date(out: &mut Vec<u8>, time: i64, has_milliseconds: bool) {
    let days = time.div_euclid(86_400_000);
    let rest = time.rem_euclid(86_400_000);
    // days since 0000-03-01, eras have 400 years
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let res = match year {
        0..=9999 => write!(out, "{year:04}"),
        10_000.. => write!(out, "+{year:06}"),
        _ => write!(out, "-{:06}", -year),
    };
    res.expect("writing to memory");
    let seconds = rest / 1000;
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    write!(
        out,
        "-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
    )
    .expect("writing to memory");
    if has_milliseconds {
        write!(out, ".{:03}", rest % 1000).expect("writing to memory");
    }
    out.push(b'Z');
}

fn write_regex(out: &mut Vec<u8>, value: &[u8], format: Format) -> Res {
    if format != Format::Extended {
        out.extend_from_slice(b"{}");
        return Ok(());
    }
    let (pattern, rest) = split_cstring(value)?;
    let (options, _) = split_cstring(rest)?;
    out.extend_from_slice(b"{\"$regularExpression\":{\"pattern\":");
    write_json_string(out, &regex_source(&String::from_utf8_lossy(pattern)));
    out.extend_from_slice(b",\"options\":\"");
    // RegExp has no other options with the same meaning
    out.extend(b"ims".iter().filter(|x| options.contains(x)));
    out.extend_from_slice(b"\"}}");
    Ok(())
}

/// Property `source` of the JS object
fn regex_source(pattern: &str) -> Cow<'_, str> {
    if pattern.is_empty() {
        return "(?:)".into();
    }
    if !pattern.contains(['/', '\n', '\r', '\u{2028}', '\u{2029}']) {
        return pattern.into();
    }
    let mut res = String::with_capacity(pattern.len() + 8);
    let mut is_escaped = false;
    let mut is_in_class = false;
    for character in pattern.chars() {
        let line_break = match character {
            '\n' => "n",
            '\r' => "r",
            '\u{2028}' => "u2028",
            '\u{2029}' => "u2029",
            _ => "",
        };
        if !line_break.is_empty() {
            if !is_escaped {
                res.push('\\');
            }
            res.push_str(line_break);
            is_escaped = false;
            continue;
        }
        if !is_escaped {
            match character {
                '/' if !is_in_class => res.push('\\'),
                '[' => is_in_class = true,
                ']' => is_in_class = false,
                _ => {}
            }
        }
        res.push(character);
        is_escaped = !is_escaped && character == '\\';
    }
    res.into()
}

/// Document with `$ref` and `$id` is changed to an object by the driver, which has a different order of properties.
struct DbRef<'a> {
    collection: String,
    id: Element<'a>,
    database: Option<String>,
    fields: Vec<Element<'a>>,
}

impl<'a> DbRef<'a> {
    fn new(
        collection: &str,
        id: Element<'a>,
        database: Option<&str>,
        fields: Vec<Element<'a>>,
    ) -> DbRef<'a> {
        let parts: Vec<&str> = collection.split('.').collect();
        let (collection, database) = match parts[..] {
            [database, collection] => (collection, Some(database)),
            _ => (collection, database),
        };
        DbRef {
            collection: collection.to_string(),
            id,
            database: database.map(str::to_string),
            fields,
        }
    }

    fn parse(document: &'a [u8]) -> Result<Option<DbRef<'a>>, String> {
        // only the last name with a dollar decides
        let mut last_name: &[u8] = b"";
        for element in elements(document) {
            let name = element?.name;
            if name.first() == Some(&b'$') {
                last_name = name;
                if !matches!(name, b"$ref" | b"$id" | b"$db") {
                    return Ok(None);
                }
            }
        }
        if last_name.is_empty() {
            return Ok(None);
        }
        let find = |name: &[u8]| {
            let items = elements(document).map_while(Result::ok);
            items.filter(|x| x.name == name).last()
        };
        let string =
            |x: Element<'a>| matches!(x.kind, kind::STRING | kind::SYMBOL).then_some(x.value);
        let is_null = |x: &Element| matches!(x.kind, kind::NULL | kind::UNDEFINED);
        let (Some(collection), Some(id)) = (
            find(b"$ref").and_then(string),
            find(b"$id").filter(|x| !is_null(x)),
        ) else {
            return Ok(None);
        };
        let database = match find(b"$db") {
            Some(element) => match string(element) {
                Some(value) => Some(text(split_string(value)?.0)?),
                None => return Ok(None),
            },
            None => None,
        };
        let fields = elements(document)
            .map_while(Result::ok)
            .filter(|x| !matches!(x.name, b"$ref" | b"$id" | b"$db"))
            .collect();
        let collection = text(split_string(collection)?.0)?;
        Ok(Some(DbRef::new(collection, id, database, fields)))
    }

    fn write(&self, out: &mut Vec<u8>, format: Format, depth: usize) -> Res {
        let string = |name: &'static str, value: &str| {
            let mut data = (value.len() as i32 + 1).to_le_bytes().to_vec();
            data.extend_from_slice(value.as_bytes());
            data.push(0);
            (name.as_bytes(), data)
        };
        let collection = string("$ref", &self.collection);
        // empty name is omitted in the extended format
        let is_written = |x: &&String| format != Format::Extended || !x.is_empty();
        let database = self.database.as_ref().filter(is_written);
        let database = database.map(|x| string("$db", x));
        let mut items = vec![
            Element {
                kind: kind::STRING,
                name: collection.0,
                value: &collection.1,
            },
            Element {
                name: b"$id",
                ..self.id
            },
        ];
        let database = database.as_ref().map(|x| Element {
            kind: kind::STRING,
            name: x.0,
            value: &x.1,
        });
        if format == Format::Extended {
            items.extend(database);
            items.extend(&self.fields);
        } else {
            items.extend(&self.fields);
            items.extend(database);
        }
        out.push(b'{');
        write_properties(out, items.into_iter().map(Ok), format, depth)?;
        out.push(b'}');
        Ok(())
    }
}

/// Port of `Decimal128.toString`
fn decimal_to_string(value: u128) -> String {
    const EXPONENT_BIAS: i32 = 6176;
    let high = (value >> 96) as u32;
    let combination = (high >> 26) & 0x1f;
    let mut res = String::new();
    if high >> 31 == 1 {
        res.push('-');
    }
    let (biased_exponent, first_digit) = match combination {
        30 => return res + "Infinity",
        31 => return "NaN".to_string(),
        24.. => ((high >> 15) & 0x3fff, 8 + ((high >> 14) & 1)),
        _ => ((high >> 17) & 0x3fff, (high >> 14) & 7),
    };
    let exponent = biased_exponent as i32 - EXPONENT_BIAS;
    let significand = (value & ((1 << 110) - 1)) + (u128::from(first_digit) << 110);
    let digits = significand.to_string();
    let count = digits.len() as i32;
    let scientific_exponent = count - 1 + exponent;
    if scientific_exponent >= 34 || scientific_exponent <= -7 || exponent > 0 {
        if count > 34 {
            res.push('0');
            if exponent != 0 {
                write!(res, "E{exponent:+}").expect("writing to memory");
            }
            return res;
        }
        res.push_str(&digits[..1]);
        if count > 1 {
            res.push('.');
            res.push_str(&digits[1..]);
        }
        res.push('E');
        if scientific_exponent > 0 {
            res.push('+');
        }
        write!(res, "{scientific_exponent}").expect("writing to memory");
        return res;
    }
    let point = count + exponent;
    if exponent == 0 {
        res.push_str(&digits);
    } else if point > 0 {
        res.push_str(&digits[..point as usize]);
        res.push('.');
        res.push_str(&digits[point as usize..]);
    } else {
        res.push_str("0.");
        res.extend(std::iter::repeat_n('0', -point as usize));
        res.push_str(&digits);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::super::bson::Document;
    use super::*;

    fn decimal(sign: bool, digits: u128, exponent: i32) -> String {
        let high = (exponent + 6176) as u128;
        decimal_to_string(u128::from(sign) << 127 | high << 113 | digits)
    }

    #[test]
    fn decimals() {
        assert_eq!(decimal(false, 0, 0), "0");
        assert_eq!(decimal(true, 0, -2), "-0.00");
        assert_eq!(decimal(false, 1234, -2), "12.34");
        assert_eq!(decimal(false, 5, -6), "0.000005");
        assert_eq!(decimal(false, 5, -7), "5E-7");
        assert_eq!(decimal(true, 123, 3), "-1.23E+5");
        assert_eq!(
            decimal(false, 10u128.pow(33), 0),
            format!("1{}", "0".repeat(33))
        );
        assert_eq!(decimal_to_string(30 << 122), "Infinity");
        assert_eq!(decimal_to_string(1 << 127 | 31 << 122), "NaN");
    }

    #[test]
    fn dates() {
        let format = |time: i64, ms: bool| {
            let mut out = vec![];
            write_iso_date(&mut out, time, ms);
            String::from_utf8(out).unwrap()
        };
        for time in [
            0,
            951_782_400_123,
            -62_135_596_800_000,
            4_107_542_399_999,
            -1,
        ] {
            let date = chrono::DateTime::from_timestamp_millis(time).unwrap();
            let expected = date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            assert_eq!(format(time, true), expected);
        }
        assert_eq!(
            format(253_402_300_800_000, false),
            "+010000-01-01T00:00:00Z"
        );
        assert_eq!(
            format(-62_198_755_200_000, false),
            "-000001-01-01T00:00:00Z"
        );
    }

    #[test]
    fn regex_sources() {
        assert_eq!(regex_source(""), "(?:)");
        assert_eq!(regex_source(r"a/b[/]\\/c"), r"a\/b[/]\\\/c");
        assert_eq!(regex_source("a\\/\n\\\n"), r"a\/\n\n");
    }

    #[test]
    fn order_of_properties() {
        let document = Document::new()
            .int("b", 1)
            .int("2", 2)
            .int("a", 3)
            .int("1", 4)
            .int("b", 5)
            .finish();
        let mut out = vec![];
        write_document(&mut out, &document, Format::Extended).unwrap();
        assert_eq!(out, br#"{"1":4,"2":2,"b":5,"a":3}"#);
        let reference = Document::new()
            .int("x", 1)
            .string("$id", "i")
            .string("$ref", "d.c")
            .finish();
        out.clear();
        write_document(&mut out, &reference, Format::Extended).unwrap();
        assert_eq!(out, br#"{"$ref":"c","$id":"i","$db":"d","x":1}"#);
    }
}
