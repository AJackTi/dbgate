//! Types of columns and their description in the TDS protocol.

use serde_json::{json, Map, Value};

use super::charset::{Charset, Collation};
use super::client::Reader;
use crate::db::DbError;

pub const IMAGE: u8 = 0x22;
pub const TEXT: u8 = 0x23;
pub const GUID: u8 = 0x24;
pub const INT_N: u8 = 0x26;
pub const DATE: u8 = 0x28;
pub const TIME: u8 = 0x29;
pub const DATETIME2: u8 = 0x2a;
pub const DATETIME_OFFSET: u8 = 0x2b;
pub const TINY_INT: u8 = 0x30;
pub const BIT: u8 = 0x32;
pub const SMALL_INT: u8 = 0x34;
pub const INT: u8 = 0x38;
pub const SMALL_DATETIME: u8 = 0x3a;
pub const REAL: u8 = 0x3b;
pub const MONEY: u8 = 0x3c;
pub const DATETIME: u8 = 0x3d;
pub const FLOAT: u8 = 0x3e;
pub const VARIANT: u8 = 0x62;
pub const NTEXT: u8 = 0x63;
pub const BIT_N: u8 = 0x68;
pub const DECIMAL_N: u8 = 0x6a;
pub const NUMERIC_N: u8 = 0x6c;
pub const FLOAT_N: u8 = 0x6d;
pub const MONEY_N: u8 = 0x6e;
pub const DATETIME_N: u8 = 0x6f;
pub const SMALL_MONEY: u8 = 0x7a;
pub const BIG_INT: u8 = 0x7f;
pub const VAR_BINARY: u8 = 0xa5;
pub const VAR_CHAR: u8 = 0xa7;
pub const BINARY: u8 = 0xad;
pub const CHAR: u8 = 0xaf;
pub const NVAR_CHAR: u8 = 0xe7;
pub const NCHAR: u8 = 0xef;
pub const UDT: u8 = 0xf0;
pub const XML: u8 = 0xf1;

/// Length of types `(max)`
pub const MAX_LENGTH: u32 = 0xffff;

const NULLABLE_FLAG: u16 = 0x01;
const IDENTITY_FLAG: u16 = 0x10;

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub type_id: u8,
    pub flags: u16,
    /// Not known for some types
    pub length: Option<u32>,
    pub precision: u8,
    pub scale: u8,
    pub charset: Charset,
    /// Known only for text, ntext and image
    pub table_name: Vec<String>,
}

/// How the length of a value is sent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Layout {
    Fixed(usize),
    ByteLength,
    ShortLength,
    /// Value is after a text pointer.
    TextPointer,
    IntLength,
    /// Partially length-prefixed, value is sent in chunks.
    Chunked,
}

pub fn fixed_length(type_id: u8) -> Option<usize> {
    Some(match type_id {
        0x1f => 0,
        TINY_INT | BIT => 1,
        SMALL_INT => 2,
        INT | SMALL_DATETIME | REAL | SMALL_MONEY => 4,
        MONEY | DATETIME | FLOAT | BIG_INT => 8,
        _ => return None,
    })
}

impl Column {
    /// Port of readMetadata
    pub fn read(reader: &mut Reader) -> Result<Column, DbError> {
        let _user_type = reader.u32()?;
        let flags = reader.u16()?;
        let type_id = reader.u8()?;
        let mut column = Column {
            name: String::new(),
            type_id,
            flags,
            length: None,
            precision: 0,
            scale: 0,
            charset: Charset::Utf8,
            table_name: vec![],
        };
        if fixed_length(type_id).is_some() {
            return Ok(column);
        }
        match type_id {
            DATE => {}
            TIME | DATETIME2 | DATETIME_OFFSET => column.scale = reader.u8()?,
            GUID | INT_N | BIT_N | FLOAT_N | MONEY_N | DATETIME_N => {
                column.length = Some(reader.u8()?.into());
            }
            DECIMAL_N | NUMERIC_N => {
                column.length = Some(reader.u8()?.into());
                column.precision = reader.u8()?;
                column.scale = reader.u8()?;
            }
            VAR_BINARY | BINARY => column.length = Some(reader.u16()?.into()),
            VAR_CHAR | CHAR | NVAR_CHAR | NCHAR => {
                column.length = Some(reader.u16()?.into());
                column.charset = read_charset(reader)?;
            }
            IMAGE | VARIANT => column.length = Some(reader.u32()?),
            TEXT | NTEXT => {
                column.length = Some(reader.u32()?);
                column.charset = read_charset(reader)?;
            }
            XML => {
                if reader.u8()? != 0 {
                    reader.byte_text()?;
                    reader.byte_text()?;
                    reader.short_text()?;
                }
            }
            UDT => {
                let _max_size = reader.u16()?;
                for _ in 0..3 {
                    reader.byte_text()?;
                }
                reader.short_text()?;
            }
            _ => {
                return Err(DbError::Connection(format!(
                    "DBGM-00000 Unrecognised type 0x{type_id:02X}"
                )))
            }
        }
        Ok(column)
    }

    /// Column of a result, it is described by its type and names.
    pub fn read_named(reader: &mut Reader) -> Result<Column, DbError> {
        let mut column = Column::read(reader)?;
        if matches!(column.type_id, TEXT | NTEXT | IMAGE) {
            for _ in 0..reader.u8()? {
                column.table_name.push(reader.short_text()?);
            }
        }
        column.name = reader.byte_text()?;
        Ok(column)
    }

    pub fn layout(&self) -> Layout {
        if let Some(length) = fixed_length(self.type_id) {
            return Layout::Fixed(length);
        }
        match self.type_id {
            VAR_BINARY | VAR_CHAR | NVAR_CHAR if self.length == Some(MAX_LENGTH) => Layout::Chunked,
            XML | UDT => Layout::Chunked,
            VAR_BINARY | VAR_CHAR | NVAR_CHAR | BINARY | CHAR | NCHAR => Layout::ShortLength,
            TEXT | NTEXT | IMAGE => Layout::TextPointer,
            VARIANT => Layout::IntLength,
            _ => Layout::ByteLength,
        }
    }

    /// The same format as in extractTediousColumns
    fn data_type(&self) -> String {
        let name = match self.type_id {
            0x1f => "null",
            IMAGE => "image",
            TEXT => "text",
            GUID => "uniqueidentifier",
            INT_N => "intn",
            DATE => "date",
            TIME => "time",
            DATETIME2 => "datetime2",
            DATETIME_OFFSET => "datetimeoffset",
            TINY_INT => "tinyint",
            BIT => "bit",
            SMALL_INT => "smallint",
            INT => "int",
            SMALL_DATETIME => "smalldatetime",
            REAL => "real",
            MONEY => "money",
            DATETIME => "datetime",
            FLOAT => "float",
            VARIANT => "variant",
            NTEXT => "ntext",
            BIT_N => "bitn",
            DECIMAL_N => "decimaln",
            NUMERIC_N => "numericn",
            FLOAT_N => "floatn",
            MONEY_N => "moneyn",
            DATETIME_N => "datetimen",
            SMALL_MONEY => "smallmoney",
            BIG_INT => "bigint",
            VAR_BINARY => "varbinary",
            VAR_CHAR => "varchar",
            BINARY => "binary",
            CHAR => "char",
            NVAR_CHAR => "nvarchar",
            NCHAR => "nchar",
            UDT => "udt",
            _ => "xml",
        };
        match self.length.filter(|x| *x > 0) {
            Some(length) => format!("{name}({length})"),
            None => name.to_string(),
        }
    }

    pub fn is_nullable(&self) -> bool {
        self.flags & NULLABLE_FLAG != 0
    }

    pub fn to_json(&self, name: &str) -> Value {
        let mut res = Map::new();
        res.insert("columnName".into(), json!(name));
        res.insert("dataType".into(), json!(self.data_type()));
        res.insert("notNull".into(), json!(!self.is_nullable()));
        res.insert(
            "autoIncrement".into(),
            json!(self.flags & IDENTITY_FLAG != 0),
        );
        if matches!(self.type_id, TEXT | NTEXT | IMAGE) {
            res.insert("tableName".into(), json!(self.table_name));
        }
        Value::Object(res)
    }
}

fn read_charset(reader: &mut Reader) -> Result<Charset, DbError> {
    let mut collation = Collation::default();
    collation.copy_from_slice(reader.bytes(5)?);
    Ok(Charset::from_collation(&collation))
}

pub fn write_chunked(out: &mut Vec<u8>, bytes: &[u8]) {
    const UNKNOWN_LENGTH: u64 = 0xffff_ffff_ffff_fffe;
    out.extend_from_slice(&UNKNOWN_LENGTH.to_le_bytes());
    if !bytes.is_empty() {
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }
    out.extend_from_slice(&[0; 4]);
}
