//! Port of `SqlDumper.putValue` for values of copied rows, which are normalized JSON tokens.

use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;

use super::json::{get_property, unescape};
use crate::rows::{DATE_MARK, OBJECT_MARK};
use crate::sqltree::{is_national, strip_time_zone, Dialect};

/// The same as `atob`
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Dialect of `driverBase` is used when the engine is not known.
pub type OutputDialect = Option<Dialect>;

pub fn write_string(out: &mut Vec<u8>, dialect: OutputDialect, text: &str) {
    if dialect == Some(Dialect::Mssql) && is_national(text) {
        out.push(b'N');
    }
    out.push(b'\'');
    for &byte in text.as_bytes() {
        match (byte, dialect) {
            (b'\'' | b'\\', Some(Dialect::Mysql | Dialect::Clickhouse)) => {
                out.extend_from_slice(&[b'\\', byte])
            }
            (b'\'', _) => out.extend_from_slice(b"''"),
            _ => out.push(byte),
        }
    }
    out.push(b'\'');
}

fn write_bytes(out: &mut Vec<u8>, dialect: OutputDialect, bytes: impl Iterator<Item = u8>) {
    let (start, end): (&[u8], &[u8]) = match dialect {
        Some(Dialect::Postgres) => (b"e'\\\\x", b"'"),
        Some(Dialect::Mysql) => (b"unhex('", b"')"),
        Some(Dialect::Sqlite) => (b"x'", b"'"),
        Some(Dialect::Mssql) => (b"0x", b""),
        Some(Dialect::Oracle) => (b"HEXTORAW('", b"')"),
        Some(Dialect::Clickhouse) | None => return out.extend_from_slice(b"NULL"),
    };
    out.extend_from_slice(start);
    for byte in bytes {
        const DIGITS: &[u8] = b"0123456789ABCDEF";
        out.push(DIGITS[usize::from(byte >> 4)]);
        out.push(DIGITS[usize::from(byte & 15)]);
    }
    out.extend_from_slice(end);
}

fn is_truthy(token: &[u8]) -> bool {
    !matches!(token, b"null" | b"false" | b"0" | b"\"\"")
}

/// Value written without quotes
fn write_raw(out: &mut Vec<u8>, token: &[u8]) {
    if token[0] == b'"' {
        out.extend_from_slice(unescape(token).as_bytes());
    } else {
        out.extend_from_slice(token);
    }
}

/// `is_date` is set for columns with a date type.
pub fn write_value(
    out: &mut Vec<u8>,
    dialect: OutputDialect,
    token: &[u8],
    is_date: bool,
) -> Result<(), String> {
    match token[0] {
        b'"' => {
            let text = unescape(token);
            if is_date && dialect == Some(Dialect::Mysql) {
                write_string(out, dialect, strip_time_zone(&text));
            } else {
                write_string(out, dialect, &text);
            }
        }
        DATE_MARK => write_string(out, dialect, &unescape(&token[1..])),
        // also undefined, instances of classes are not supported by SqlDumper
        b'n' | b'u' | OBJECT_MARK => out.extend_from_slice(b"NULL"),
        b't' | b'f' if dialect == Some(Dialect::Postgres) => out.extend_from_slice(token),
        b't' => out.push(b'1'),
        b'f' => out.push(b'0'),
        b'{' => write_object(out, dialect, token)?,
        b'[' => write_string(out, dialect, &String::from_utf8_lossy(token)),
        _ => out.extend_from_slice(token),
    }
    Ok(())
}

fn buffer_data(token: &[u8]) -> Option<impl Iterator<Item = u8>> {
    get_property(token, "type").filter(|x| *x == b"\"Buffer\"")?;
    let data = get_property(token, "data").filter(|x| x[0] == b'[')?;
    let bytes: Vec<serde_json::Value> = serde_json::from_slice(data).unwrap_or_default();
    Some(bytes.into_iter().map(|x| x.as_u64().unwrap_or(0) as u8))
}

fn decode_base64(token: &[u8]) -> Result<Vec<u8>, base64::DecodeError> {
    let mut encoded = Vec::from(token);
    encoded.retain(|x| !x.is_ascii_whitespace() && *x != b'"');
    BASE64.decode(encoded)
}

/// Content of a binary value
pub fn binary_value(token: &[u8]) -> Option<Vec<u8>> {
    if let Some(bytes) = buffer_data(token) {
        return Some(bytes.collect());
    }
    let encoded = get_property(get_property(token, "$binary")?, "base64")?;
    decode_base64(encoded).ok().filter(|_| encoded[0] == b'"')
}

fn write_object(out: &mut Vec<u8>, dialect: OutputDialect, token: &[u8]) -> Result<(), String> {
    if let Some(bytes) = buffer_data(token) {
        write_bytes(out, dialect, bytes);
        return Ok(());
    }
    let base64 = get_property(token, "$binary").and_then(|x| get_property(x, "base64"));
    if let Some(encoded) = base64.filter(|x| is_truthy(x)) {
        let bytes = decode_base64(encoded)
            .map_err(|_| "The string to be decoded is not correctly encoded.")?;
        write_bytes(out, dialect, bytes.into_iter());
        return Ok(());
    }
    for name in ["$bigint", "$decimal"] {
        if let Some(value) = get_property(token, name).filter(|x| is_truthy(x)) {
            write_raw(out, value);
            return Ok(());
        }
    }
    write_string(out, dialect, &String::from_utf8_lossy(token));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dialect: OutputDialect, token: &str) -> String {
        let mut out = vec![];
        write_value(&mut out, dialect, token.as_bytes(), true).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn values() {
        let binary = r#"{"$binary":{"base64":"AP8="}}"#;
        assert_eq!(write(Some(Dialect::Postgres), binary), r"e'\\x00FF'");
        assert_eq!(write(Some(Dialect::Mysql), binary), "unhex('00FF')");
        assert_eq!(write(None, binary), "NULL");
        let buffer = r#"{"type":"Buffer","data":[1,255]}"#;
        assert_eq!(write(Some(Dialect::Sqlite), buffer), "x'01FF'");
        assert_eq!(write(None, r#"{"$decimal":"1.50"}"#), "1.50");
        assert_eq!(write(None, r#"{"$bigint":""}"#), r#"'{"$bigint":""}'"#);
        assert_eq!(write(Some(Dialect::Mysql), r#""a'\\b""#), r"'a\'\\b'");
        assert_eq!(write(Some(Dialect::Postgres), r#""a'\\b""#), r"'a''\b'");
        let time = r#""2024-01-02T03:04:05Z""#;
        assert_eq!(write(Some(Dialect::Mysql), time), "'2024-01-02T03:04:05'");
        assert_eq!(write(Some(Dialect::Postgres), "true"), "true");
        assert_eq!(write(None, "true"), "1");
        assert_eq!(write(None, "undefined"), "NULL");
    }
}
