//! Bulk load of rows into a table. Port of createTediousBulkInsertStream.js and of the used parts of tedious,
//! which converts and checks the values.

use std::collections::HashMap;

use super::charset::{Charset, Collation};
use super::client::{encode_ucs2, Client, QueryHandler};
use super::js_values::*;
use super::rows::{js_power_of_10, js_round};
use super::types::*;
use crate::copy::json::{
    get_property, parse_iso_date, string_token, unescape, value_text, Fields, UNDEFINED,
};
use crate::copy::sql::binary_value;
use crate::db::DbError;
use crate::rows::DATE_MARK;

const MS_PER_DAY: i64 = 86_400_000;

/// Answers of the parent process, which is asked for conversions depending on the JS engine
#[derive(Default)]
pub struct JsConversions {
    /// Results of Date.parse, None for an invalid date
    pub times: HashMap<Vec<u8>, Option<i64>>,
    /// Results of Date.toString
    pub texts: HashMap<Vec<u8>, String>,
    /// Local time of dates, used only if this process has a different time zone
    pub locals: HashMap<i64, LocalInfo>,
    /// Has this process the same time zone as the JS engine? It can miss the database of time zones, eg. in Docker.
    pub has_same_zone: Option<bool>,
    pub needs_zone: bool,
}

impl JsConversions {
    pub fn is_empty(&self) -> bool {
        self.len() == 0 && !self.needs_zone
    }

    pub fn len(&self) -> usize {
        self.times.len() + self.texts.len() + self.locals.len()
    }
}

/// Error with the message shown to the user
type ValueResult<T> = Result<T, String>;

enum Kind {
    Bit,
    /// Size in bytes
    Int(u8),
    BigInt,
    Real,
    Float,
    Money,
    SmallMoney,
    Decimal,
    Guid,
    Date,
    Time,
    DateTime,
    SmallDateTime,
    DateTime2,
    DateTimeOffset,
    Char {
        is_unicode: bool,
        /// Sent in chunks
        is_max: bool,
    },
    Text {
        is_unicode: bool,
    },
    Binary {
        is_max: bool,
    },
    Image,
    Unsupported,
}

struct BulkColumn {
    token: Vec<u8>,
    name: String,
    kind: Kind,
    column: Column,
}

pub struct BulkTable {
    pub insert_sql: String,
    /// Description of columns sent before rows
    pub metadata: Vec<u8>,
    /// Sent after the last row
    pub done: [u8; 13],
    /// Error found after the INSERT BULK command was accepted
    pub metadata_error: Option<String>,
    columns: Vec<BulkColumn>,
    charset: Charset,
}

impl BulkTable {
    pub fn load(client: &mut Client, table: &str, names: &[&str]) -> Result<BulkTable, DbError> {
        #[derive(Default)]
        struct ColumnsHandler(Vec<Column>);
        impl QueryHandler for ColumnsHandler {
            fn columns(&mut self, columns: &[Column]) {
                self.0 = columns.to_vec();
            }
        }
        let mut handler = ColumnsHandler::default();
        let sql = format!("SELECT * FROM {table} WHERE 1=0");
        client.query(&sql, None, &mut handler)?;
        let columns = names.iter().map(|name| {
            let column = handler.0.iter().find(|x| x.name == *name).cloned();
            let column = column.ok_or_else(|| {
                DbError::from_text(&format!("DBGM-00000 Column {name} not found in {table}"))
            })?;
            Ok(BulkColumn {
                token: string_token(name),
                name: name.to_string(),
                kind: Kind::new(&column),
                column,
            })
        });
        let columns = columns.collect::<Result<Vec<_>, DbError>>()?;
        BulkTable::new(table, columns, client.collation())
    }

    fn new(
        table: &str,
        columns: Vec<BulkColumn>,
        collation: Collation,
    ) -> Result<BulkTable, DbError> {
        let mut declarations = vec![];
        let mut metadata = vec![0x81];
        metadata.extend_from_slice(&(columns.len() as u16).to_le_bytes());
        let mut metadata_error = None;
        for column in &columns {
            let declaration = column
                .declaration()
                .ok_or_else(|| DbError::from_text("not implemented"))?;
            declarations.push(format!("[{}] {declaration}", column.name));
            if metadata_error.is_none() && matches!(column.kind, Kind::Unsupported) {
                metadata_error = Some(serialization_error(&column.name));
            }
            column.write_metadata(&mut metadata, table, &collation);
        }
        let mut done = [0; 13];
        done[0] = 0xfd;
        Ok(BulkTable {
            insert_sql: format!(
                "insert bulk {table}({}) WITH (KEEP_NULLS)",
                declarations.join(", ")
            ),
            metadata,
            done,
            metadata_error,
            columns,
            charset: Charset::from_collation(&collation),
        })
    }

    /// Conversions which are not in `known` are added to `missing`, the row is not usable then.
    pub fn write_row(
        &self,
        out: &mut Vec<u8>,
        row: &[u8],
        fields: &mut Fields,
        known: &JsConversions,
        missing: &mut JsConversions,
    ) -> ValueResult<()> {
        fields.read(row);
        out.push(0xd1);
        for (index, column) in self.columns.iter().enumerate() {
            let token = fields.get(row, &column.token, index).unwrap_or(UNDEFINED);
            let mut writer = ValueWriter {
                out,
                column,
                charset: self.charset,
                known,
                missing,
            };
            writer.write(token)?;
        }
        Ok(())
    }
}

fn serialization_error(column: &str) -> String {
    format!("Column '{column}' could not be serialized")
}

impl Kind {
    /// Port of getConcreteType
    fn new(column: &Column) -> Kind {
        let length = column.length.unwrap_or(0);
        match column.type_id {
            BIT | BIT_N => Kind::Bit,
            TINY_INT => Kind::Int(1),
            SMALL_INT => Kind::Int(2),
            INT => Kind::Int(4),
            BIG_INT => Kind::BigInt,
            INT_N => match length {
                8 => Kind::BigInt,
                4 => Kind::Int(4),
                2 => Kind::Int(2),
                _ => Kind::Int(1),
            },
            REAL => Kind::Real,
            FLOAT => Kind::Float,
            FLOAT_N if length == 8 => Kind::Float,
            FLOAT_N => Kind::Real,
            MONEY => Kind::Money,
            SMALL_MONEY => Kind::SmallMoney,
            MONEY_N if length == 8 => Kind::Money,
            MONEY_N => Kind::SmallMoney,
            DECIMAL_N | NUMERIC_N => Kind::Decimal,
            GUID => Kind::Guid,
            DATE => Kind::Date,
            TIME => Kind::Time,
            DATETIME => Kind::DateTime,
            SMALL_DATETIME => Kind::SmallDateTime,
            DATETIME_N if length == 8 => Kind::DateTime,
            DATETIME_N => Kind::SmallDateTime,
            DATETIME2 => Kind::DateTime2,
            DATETIME_OFFSET => Kind::DateTimeOffset,
            CHAR => Kind::Char {
                is_unicode: false,
                is_max: false,
            },
            NCHAR => Kind::Char {
                is_unicode: true,
                is_max: false,
            },
            VAR_CHAR => Kind::Char {
                is_unicode: false,
                is_max: length > 8000,
            },
            // the length is in bytes, but it is used as count of characters
            NVAR_CHAR => Kind::Char {
                is_unicode: true,
                is_max: length > 4000,
            },
            TEXT => Kind::Text { is_unicode: false },
            NTEXT => Kind::Text { is_unicode: true },
            BINARY => Kind::Binary { is_max: false },
            VAR_BINARY => Kind::Binary {
                is_max: length > 8000,
            },
            IMAGE => Kind::Image,
            _ => Kind::Unsupported,
        }
    }
}

/// Bytes of the time with this scale
fn time_length(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

fn decimal_length(precision: u8) -> usize {
    match precision {
        0..=9 => 4,
        10..=19 => 8,
        20..=28 => 12,
        _ => 16,
    }
}

impl BulkColumn {
    /// Type in the INSERT BULK command, None when it is not supported by tedious
    fn declaration(&self) -> Option<String> {
        let length = self.column.length.unwrap_or(0);
        let (precision, scale) = (self.column.precision, self.column.scale);
        Some(match &self.kind {
            Kind::Bit => "bit".to_string(),
            Kind::Int(1) => "tinyint".to_string(),
            Kind::Int(2) => "smallint".to_string(),
            Kind::Int(_) => "int".to_string(),
            Kind::BigInt => "bigint".to_string(),
            Kind::Real => "real".to_string(),
            Kind::Float => "float".to_string(),
            Kind::Money => "money".to_string(),
            Kind::SmallMoney => "smallmoney".to_string(),
            Kind::Decimal if self.column.type_id == NUMERIC_N => {
                format!("numeric({precision}, {scale})")
            }
            Kind::Decimal => format!("decimal({precision}, {scale})"),
            Kind::Guid => "uniqueidentifier".to_string(),
            Kind::Date => "date".to_string(),
            Kind::Time => format!("time({scale})"),
            Kind::DateTime => "datetime".to_string(),
            Kind::SmallDateTime => "smalldatetime".to_string(),
            Kind::DateTime2 => format!("datetime2({scale})"),
            Kind::DateTimeOffset => format!("datetimeoffset({scale})"),
            Kind::Char { is_unicode, is_max } => match (self.column.type_id, is_max) {
                (CHAR, _) => format!("char({})", length.min(8000)),
                (NCHAR, _) => format!("nchar({})", length.min(4000)),
                (_, true) if *is_unicode => "nvarchar(max)".to_string(),
                (_, true) => "varchar(max)".to_string(),
                (_, false) if *is_unicode => format!("nvarchar({length})"),
                (_, false) => format!("varchar({length})"),
            },
            Kind::Text { is_unicode: true } => "ntext".to_string(),
            Kind::Text { is_unicode: false } => "text".to_string(),
            Kind::Binary { is_max: true } => "varbinary(max)".to_string(),
            Kind::Binary { .. } if self.column.type_id == BINARY => format!("binary({length})"),
            Kind::Binary { .. } => format!("varbinary({length})"),
            Kind::Image => "image".to_string(),
            Kind::Unsupported if self.column.type_id == VARIANT => "sql_variant".to_string(),
            Kind::Unsupported => return None,
        })
    }

    fn write_metadata(&self, out: &mut Vec<u8>, table: &str, collation: &Collation) {
        const UPDATEABLE: u16 = 0x08;
        let flags = UPDATEABLE | u16::from(self.column.is_nullable());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&flags.to_le_bytes());
        let length = self.column.length.unwrap_or(0);
        let (precision, scale) = (self.column.precision, self.column.scale);
        match &self.kind {
            Kind::Bit => out.extend_from_slice(&[BIT_N, 1]),
            Kind::Int(size) => out.extend_from_slice(&[INT_N, *size]),
            Kind::BigInt => out.extend_from_slice(&[INT_N, 8]),
            Kind::Real => out.extend_from_slice(&[FLOAT_N, 4]),
            Kind::Float => out.extend_from_slice(&[FLOAT_N, 8]),
            Kind::Money => out.extend_from_slice(&[MONEY_N, 8]),
            Kind::SmallMoney => out.extend_from_slice(&[MONEY_N, 4]),
            Kind::Decimal => {
                let length = decimal_length(precision) as u8 + 1;
                out.extend_from_slice(&[self.column.type_id, length, precision, scale]);
            }
            Kind::Guid => out.extend_from_slice(&[GUID, 16]),
            Kind::Date => out.push(DATE),
            Kind::Time | Kind::DateTime2 | Kind::DateTimeOffset => {
                out.extend_from_slice(&[self.column.type_id, scale]);
            }
            Kind::DateTime => out.extend_from_slice(&[DATETIME_N, 8]),
            Kind::SmallDateTime => out.extend_from_slice(&[DATETIME_N, 4]),
            Kind::Char { is_unicode, is_max } => {
                out.push(self.column.type_id);
                let length = match (is_max, is_unicode) {
                    (true, _) => MAX_LENGTH,
                    (false, true) => length * 2,
                    (false, false) => length,
                };
                out.extend_from_slice(&(length as u16).to_le_bytes());
                out.extend_from_slice(collation);
            }
            Kind::Text { .. } | Kind::Image => {
                out.push(self.column.type_id);
                out.extend_from_slice(&length.to_le_bytes());
                if self.column.type_id != IMAGE {
                    out.extend_from_slice(collation);
                }
                out.extend_from_slice(&(table.encode_utf16().count() as u16).to_le_bytes());
                encode_ucs2(out, table);
            }
            Kind::Binary { is_max } => {
                out.push(self.column.type_id);
                let length = if *is_max { MAX_LENGTH } else { length };
                out.extend_from_slice(&(length as u16).to_le_bytes());
            }
            Kind::Unsupported => {}
        }
        out.push(self.name.encode_utf16().count() as u8);
        encode_ucs2(out, &self.name);
    }
}

struct ValueWriter<'a> {
    out: &'a mut Vec<u8>,
    column: &'a BulkColumn,
    charset: Charset,
    known: &'a JsConversions,
    missing: &'a mut JsConversions,
}

/// Text of a string token. Surrogates without a pair are kept.
fn write_token_ucs2(out: &mut Vec<u8>, token: &[u8]) {
    let inner = &token[1..token.len() - 1];
    let mut start = 0;
    let put_text = |out: &mut Vec<u8>, part: &[u8]| {
        if part.is_ascii() {
            out.extend(part.iter().flat_map(|x| [*x, 0]));
        } else {
            encode_ucs2(out, &String::from_utf8_lossy(part));
        }
    };
    while let Some(length) = inner[start..].iter().position(|x| *x == b'\\') {
        put_text(out, &inner[start..start + length]);
        let escape = start + length + 1;
        start = escape + 1;
        let unit = match inner[escape] {
            b'b' => 8,
            b'f' => 12,
            b'n' => 10,
            b'r' => 13,
            b't' => 9,
            b'u' => {
                start += 4;
                std::str::from_utf8(&inner[escape + 1..start])
                    .ok()
                    .and_then(|x| u16::from_str_radix(x, 16).ok())
                    .unwrap_or(0xfffd)
            }
            other => other.into(),
        };
        out.extend_from_slice(&unit.to_le_bytes());
    }
    put_text(out, &inner[start..]);
}

impl ValueWriter<'_> {
    fn write(&mut self, token: &[u8]) -> ValueResult<()> {
        // numbers from other databases, which are not exact in JS
        let number = ["$bigint", "$decimal"]
            .iter()
            .find_map(|x| get_property(token, x).filter(|x| token[0] == b'{' && !is_null(x)));
        let token = number.unwrap_or(token);
        match &self.column.kind {
            Kind::Char { is_unicode, is_max } => {
                if is_null(token) {
                    self.put_null_length(*is_max);
                    return Ok(());
                }
                self.write_chars(token, *is_unicode, *is_max)
            }
            Kind::Text { is_unicode } => {
                if is_null(token) {
                    self.out.push(0);
                    return Ok(());
                }
                let Some(text) = self.text_of(token) else {
                    return Ok(());
                };
                self.put_text_pointer();
                let start = self.out.len();
                self.out.extend_from_slice(&[0; 4]);
                self.put_text(token, text.as_deref(), *is_unicode);
                let length = (self.out.len() - start - 4) as u32;
                self.out[start..start + 4].copy_from_slice(&length.to_le_bytes());
                Ok(())
            }
            Kind::Binary { is_max } => {
                if is_null(token) {
                    self.put_null_length(*is_max);
                    return Ok(());
                }
                let mut bytes = binary_value(token).ok_or("Invalid buffer.")?;
                if *is_max {
                    write_chunked(self.out, &bytes);
                    return Ok(());
                }
                if self.column.column.type_id == BINARY {
                    // the server requires values with the length of the column
                    let length = self.column.column.length.unwrap_or(0) as usize;
                    if bytes.len() < length {
                        bytes.resize(length, 0);
                    }
                }
                let length = u16::try_from(bytes.len())
                    .map_err(|_| serialization_error(&self.column.name))?;
                self.out.extend_from_slice(&length.to_le_bytes());
                self.out.extend_from_slice(&bytes);
                Ok(())
            }
            Kind::Image => {
                if is_null(token) {
                    self.out.push(0);
                    return Ok(());
                }
                let bytes = binary_value(token).ok_or("Invalid buffer.")?;
                self.put_text_pointer();
                self.out
                    .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                self.out.extend_from_slice(&bytes);
                Ok(())
            }
            Kind::Unsupported => Err("not implemented".to_string()),
            _ if is_null(token) => {
                self.out.push(0);
                Ok(())
            }
            Kind::Date
            | Kind::Time
            | Kind::DateTime
            | Kind::SmallDateTime
            | Kind::DateTime2
            | Kind::DateTimeOffset => self.write_date(token),
            _ => self.write_scalar(token),
        }
    }

    fn put_null_length(&mut self, is_max: bool) {
        let length = if is_max { 8 } else { 2 };
        self.out.extend_from_slice(&[0xff; 8][..length]);
    }

    /// Pointer and timestamp, their content is not used.
    fn put_text_pointer(&mut self) {
        self.out.push(16);
        self.out.extend_from_slice(&[0; 24]);
    }

    /// Text of a value which is not a string, None when the parent process has to be asked for it
    #[allow(clippy::option_option)]
    fn text_of(&mut self, token: &[u8]) -> Option<Option<String>> {
        match token[0] {
            b'"' => Some(None),
            DATE_MARK => {
                let text = self.known.texts.get(token).cloned();
                if text.is_none() {
                    self.missing.texts.insert(token.to_vec(), String::new());
                }
                text.map(Some)
            }
            _ => Some(Some(value_text(token).into_owned())),
        }
    }

    /// `text` is set when `token` is not a string.
    fn put_text(&mut self, token: &[u8], text: Option<&str>, is_unicode: bool) {
        match (text, is_unicode) {
            (Some(text), true) => encode_ucs2(self.out, text),
            (None, true) => write_token_ucs2(self.out, token),
            (Some(text), false) => {
                let bytes = self.charset.encode(text);
                self.out.extend_from_slice(&bytes);
            }
            (None, false) => {
                let bytes = self.charset.encode(&unescape(token));
                self.out.extend_from_slice(&bytes);
            }
        }
    }

    fn write_chars(&mut self, token: &[u8], is_unicode: bool, is_max: bool) -> ValueResult<()> {
        let Some(text) = self.text_of(token) else {
            return Ok(());
        };
        // the length is written when it is known
        let start = self.out.len();
        self.out
            .extend_from_slice(if is_max { &[0; 12] } else { &[0; 2] });
        let data_start = self.out.len();
        self.put_text(token, text.as_deref(), is_unicode);
        let length = self.out.len() - data_start;
        if is_max {
            self.out[start..start + 8].copy_from_slice(&(-2i64).to_le_bytes());
            self.out[start + 8..data_start].copy_from_slice(&(length as u32).to_le_bytes());
            // empty chunk is the last one
            if length > 0 {
                self.out.extend_from_slice(&[0; 4]);
            }
        } else {
            let length =
                u16::try_from(length).map_err(|_| serialization_error(&self.column.name))?;
            self.out[start..data_start].copy_from_slice(&length.to_le_bytes());
        }
        Ok(())
    }

    fn put(&mut self, bytes: &[u8]) {
        self.out.push(bytes.len() as u8);
        self.out.extend_from_slice(bytes);
    }

    fn write_scalar(&mut self, token: &[u8]) -> ValueResult<()> {
        let float = || {
            let value = parse_float(token);
            if value.is_nan() {
                return Err("Invalid number.".to_string());
            }
            Ok(value)
        };
        match self.column.kind {
            Kind::Bit => self.put(&[u8::from(is_truthy(token))]),
            Kind::Int(size) => {
                let (min, max) = match size {
                    1 => (0, 255),
                    2 => (i16::MIN.into(), i16::MAX.into()),
                    _ => (i32::MIN, i32::MAX),
                };
                let value = to_number(token);
                if value.is_nan() {
                    return Err("Invalid number.".to_string());
                }
                if value < min.into() || value > max.into() {
                    return Err(format!("Value must be between {min} and {max}, inclusive."));
                }
                self.put(&(value as i32).to_le_bytes()[..size.into()]);
            }
            Kind::BigInt => {
                let value = i64::try_from(to_bigint(token)?).map_err(|_| {
                    format!(
                        "Value must be between {} and {}, inclusive.",
                        i64::MIN,
                        i64::MAX
                    )
                })?;
                self.put(&value.to_le_bytes());
            }
            Kind::Real => self.put(&(float()? as f32).to_le_bytes()),
            Kind::Float => self.put(&float()?.to_le_bytes()),
            Kind::Money => {
                const LIMIT: f64 = 922_337_203_685_477.6;
                let value = float()?;
                if !(-LIMIT..=LIMIT).contains(&value) {
                    return Err(
                        "Value must be between -922337203685477.5808 and 922337203685477.5807, inclusive."
                            .to_string(),
                    );
                }
                let scaled = value * 10_000.0;
                let high = (scaled / 4_294_967_296.0).floor();
                if high < i32::MIN.into() || high > i32::MAX.into() {
                    return Err(serialization_error(&self.column.name));
                }
                let mut bytes = [0; 8];
                bytes[..4].copy_from_slice(&(high as i32).to_le_bytes());
                bytes[4..].copy_from_slice(&(scaled as i128 as u32).to_le_bytes());
                self.put(&bytes);
            }
            Kind::SmallMoney => {
                const RANGE: std::ops::RangeInclusive<f64> =
                    i32::MIN as f64 / 10_000.0..=i32::MAX as f64 / 10_000.0;
                let value = float()?;
                if !RANGE.contains(&value) {
                    return Err("Value must be between -214748.3648 and 214748.3647.".to_string());
                }
                let scaled = value * 10_000.0;
                if scaled > i32::MAX.into() || scaled < i32::MIN.into() {
                    return Err(serialization_error(&self.column.name));
                }
                self.put(&(scaled as i32).to_le_bytes());
            }
            Kind::Decimal => {
                let value = float()?;
                let length = decimal_length(self.column.column.precision);
                let scale = js_power_of_10(self.column.column.scale);
                let magnitude = js_round((value * scale).abs());
                if magnitude >= 2f64.powi(8 * length as i32) {
                    return Err(serialization_error(&self.column.name));
                }
                let bytes = (magnitude as u128).to_le_bytes();
                self.out.push(length as u8 + 1);
                self.out.push(u8::from(value >= 0.0));
                self.out.extend_from_slice(&bytes[..length]);
            }
            Kind::Guid => {
                if token[0] != b'"' {
                    return Err("Invalid string.".to_string());
                }
                let bytes = parse_guid(&token[1..token.len() - 1]).ok_or("Invalid GUID.")?;
                self.put(&bytes);
            }
            _ => {}
        }
        Ok(())
    }

    /// new Date(Date.parse(value)), None when the answer of the parent process is needed
    fn date_value(&mut self, token: &[u8]) -> Option<Option<i64>> {
        if let Some(iso) = token.strip_prefix(&[DATE_MARK]) {
            return Some(parse_iso_date(&unescape(iso)));
        }
        if token[0] == b'"' {
            match (parse_date(&unescape(token)), self.known.has_same_zone) {
                (Some(ParsedDate::Time(time)), _) => return Some(Some(time)),
                (Some(ParsedDate::Local(_)), None) => {
                    self.missing.needs_zone = true;
                    return None;
                }
                (Some(ParsedDate::Local(time)), Some(true)) => {
                    if let Some(time) = from_local_time(&time) {
                        return Some(Some(time));
                    }
                }
                _ => {}
            }
        }
        if let Some(time) = self.known.times.get(token) {
            return Some(*time);
        }
        self.missing.times.insert(token.to_vec(), None);
        None
    }

    /// None when the answer of the parent process is needed
    fn local_info(&mut self, time: i64) -> Option<LocalInfo> {
        match self.known.has_same_zone {
            Some(true) => Some(LocalInfo::new(time)),
            Some(false) => {
                let res = self.known.locals.get(&time).copied();
                if res.is_none() {
                    self.missing.locals.insert(time, LocalInfo::default());
                }
                res
            }
            None => {
                self.missing.needs_zone = true;
                None
            }
        }
    }

    fn write_date(&mut self, token: &[u8]) -> ValueResult<()> {
        /// 1900-01-01, 1753-01-01, 2079-06-07, 0001-01-01 and 10000-01-01
        const DAY_1900: i64 = -25_567;
        const DAY_1753: i64 = -79_257;
        const DAY_2079: i64 = 39_969;
        const DAY_YEAR_ONE: i64 = -719_162;
        const DAY_10000: i64 = 2_932_897;

        let Some(value) = self.date_value(token) else {
            return Ok(());
        };
        let kind = &self.column.kind;
        let is_time = matches!(kind, Kind::Time);
        let value = value.ok_or(if is_time {
            "Invalid time."
        } else {
            "Invalid date."
        })?;
        let day = value.div_euclid(MS_PER_DAY);
        let time = value.rem_euclid(MS_PER_DAY);
        let (days, years) = match kind {
            Kind::DateTime => (DAY_1753..DAY_10000, 1753..=9999),
            Kind::SmallDateTime => (DAY_1900..DAY_2079, 1900..=2079),
            _ => (DAY_YEAR_ONE..DAY_10000, 1..=9999),
        };
        // tedious checks the local year, but it writes UTC
        let is_limit = !(days.start + 1..days.end - 1).contains(&day);
        let mut offset = 0;
        if matches!(kind, Kind::DateTimeOffset) || (is_limit && !is_time) {
            let Some(local) = self.local_info(value) else {
                return Ok(());
            };
            let after_limit = matches!(self.column.kind, Kind::SmallDateTime)
                && local.year == 2079
                && value + i64::from(local.offset_minutes) * 60_000 >= DAY_2079 * MS_PER_DAY;
            if !years.contains(&local.year) || after_limit {
                return Err("Out of range.".to_string());
            }
            offset = local.offset_minutes;
        }
        let kind = &self.column.kind;
        // other dates out of range are refused by the server
        if matches!(kind, Kind::SmallDateTime) && u16::try_from(day - DAY_1900).is_err() {
            return Err(serialization_error(&self.column.name));
        }

        let scale = self.column.column.scale;
        let time_length = time_length(scale);
        let scaled_time = match scale {
            0..=2 => js_round(time as f64 * [0.001, 0.01, 0.1][usize::from(scale)]),
            _ => time as f64 * js_power_of_10(scale - 3),
        };
        let time_bytes = (scaled_time as u64).to_le_bytes();
        let time_bytes = &time_bytes[..time_length];
        let day_bytes = ((day - DAY_YEAR_ONE) as u32).to_le_bytes();
        let day_bytes = &day_bytes[..3];
        match kind {
            Kind::Date => self.put(day_bytes),
            Kind::Time => self.put(time_bytes),
            Kind::DateTime2 => self.put(&[time_bytes, day_bytes].concat()),
            Kind::DateTimeOffset => {
                let offset = offset.to_le_bytes();
                self.put(&[time_bytes, day_bytes, &offset].concat());
            }
            Kind::SmallDateTime => {
                let days = ((day - DAY_1900) as u16).to_le_bytes();
                let minutes = ((time / 60_000) as u16).to_le_bytes();
                self.put(&[days, minutes].concat());
            }
            _ => {
                const TICKS_PER_DAY: u32 = 25_920_000;
                let mut days = (day - DAY_1900) as i32;
                let mut ticks = js_round(time as f64 / (3.0 + 1.0 / 3.0)) as u32;
                if ticks == TICKS_PER_DAY {
                    days += 1;
                    ticks = 0;
                }
                self.put(&[days.to_le_bytes(), ticks.to_le_bytes()].concat());
            }
        }
        Ok(())
    }
}

fn parse_guid(text: &[u8]) -> Option<[u8; 16]> {
    const POSITIONS: [usize; 16] = [6, 4, 2, 0, 11, 9, 16, 14, 19, 21, 24, 26, 28, 30, 32, 34];
    if text.len() != 36 {
        return None;
    }
    let is_valid = text.iter().enumerate().all(|(index, x)| match index {
        8 | 13 | 18 | 23 => *x == b'-',
        _ => x.is_ascii_hexdigit(),
    });
    let digit = |index: usize| char::from(text[index]).to_digit(16).unwrap_or(0) as u8;
    is_valid.then(|| POSITIONS.map(|x| digit(x) * 16 + digit(x + 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(type_id: u8, length: u32, precision: u8, scale: u8) -> BulkColumn {
        let column = Column {
            name: "c".to_string(),
            type_id,
            flags: 1,
            length: Some(length),
            precision,
            scale,
            charset: Charset::Utf8,
            table_name: vec![],
        };
        BulkColumn {
            token: b"\"c\"".to_vec(),
            name: "c".to_string(),
            kind: Kind::new(&column),
            column,
        }
    }

    fn write(column: BulkColumn, token: &str) -> Result<Vec<u8>, String> {
        let mut out = vec![];
        let mut missing = JsConversions::default();
        ValueWriter {
            out: &mut out,
            column: &column,
            charset: Charset::Utf8,
            known: &JsConversions {
                has_same_zone: Some(true),
                ..JsConversions::default()
            },
            missing: &mut missing,
        }
        .write(token.as_bytes())?;
        assert!(missing.is_empty());
        Ok(out)
    }

    #[test]
    fn declarations() {
        let text = |x: BulkColumn| x.declaration().unwrap_or_default();
        assert_eq!(text(column(NVAR_CHAR, 100, 0, 0)), "nvarchar(100)");
        assert_eq!(text(column(NVAR_CHAR, 4002, 0, 0)), "nvarchar(max)");
        assert_eq!(text(column(VAR_CHAR, 8000, 0, 0)), "varchar(8000)");
        assert_eq!(text(column(NCHAR, 8000, 0, 0)), "nchar(4000)");
        assert_eq!(text(column(NUMERIC_N, 5, 9, 2)), "numeric(9, 2)");
        assert_eq!(text(column(DATETIME_OFFSET, 0, 0, 3)), "datetimeoffset(3)");
        assert_eq!(text(column(XML, 0, 0, 0)), "");
    }

    #[test]
    fn values() {
        assert_eq!(
            write(column(INT_N, 4, 0, 0), "\"-2\"").unwrap(),
            [4, 254, 255, 255, 255]
        );
        assert_eq!(
            write(column(INT_N, 1, 0, 0), "256").unwrap_err(),
            "Value must be between 0 and 255, inclusive."
        );
        assert_eq!(write(column(BIT_N, 1, 0, 0), "\"0\"").unwrap(), [1, 1]);
        assert_eq!(
            write(column(NVAR_CHAR, 20, 0, 0), "0").unwrap(),
            [2, 0, 48, 0]
        );
        assert_eq!(
            write(column(INT_N, 4, 0, 0), r#"{"$bigint":"5"}"#).unwrap(),
            [4, 5, 0, 0, 0]
        );
        assert_eq!(
            write(column(NVAR_CHAR, 20, 0, 0), r#""\ud800\n""#).unwrap(),
            [4, 0, 0, 0xd8, 10, 0]
        );
        assert_eq!(
            write(column(DECIMAL_N, 5, 9, 2), "-1.005").unwrap(),
            [5, 0, 100, 0, 0, 0]
        );
        assert_eq!(
            write(column(DATETIME_N, 8, 0, 0), "D\"1900-01-01T23:59:59.999Z\"").unwrap(),
            [8, 1, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            write(column(DATETIME2, 0, 0, 0), "D\"0001-01-02T00:00:01.500Z\"").unwrap(),
            [6, 2, 0, 0, 1, 0, 0]
        );
        for (type_id, length, token) in [
            (DATETIME_N, 8, "D\"1752-12-31T00:00:00.000Z\""),
            (DATETIME_N, 4, "D\"2079-06-07T00:00:00.000Z\""),
            (DATETIME_N, 4, "D\"1899-12-31T00:00:00.000Z\""),
        ] {
            let res = write(column(type_id, length, 0, 0), token);
            assert_eq!(res.unwrap_err(), "Out of range.");
        }
        assert_eq!(
            write(column(MONEY_N, 8, 0, 0), "-1.5").unwrap(),
            [8, 255, 255, 255, 255, 0x68, 0xc5, 255, 255]
        );
        assert_eq!(
            write(
                column(GUID, 16, 0, 0),
                "\"03020100-0504-0706-0809-0a0B0c0D0e0F\""
            )
            .unwrap()[1..],
            (0..16).collect::<Vec<u8>>()
        );
        assert_eq!(
            write(column(GUID, 16, 0, 0), "\"x\"").unwrap_err(),
            "Invalid GUID."
        );
    }
}
