//! Collectors of query results.

use std::collections::HashSet;

use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::DataRowBody;
use serde_json::{json, Map, Value};

use super::client::{Client, Field, PgError, QueryHandler};
use super::values::{write_json_string, write_value};

/// Types which get `dataTypeName`, their OIDs differ between databases (geography is an extension type).
pub type TypeNames = std::collections::HashMap<u32, String>;

/// Port of makeUniqueColumnNames (without pureName, which is not filled by the postgres driver).
fn make_unique_names(fields: &[Field]) -> Vec<String> {
    let mut used = HashSet::new();
    fields
        .iter()
        .map(|field| {
            let mut name = field.name.clone();
            if used.contains(&name) {
                let mut suffix = 2;
                while used.contains(&format!("{}{suffix}", field.name)) {
                    suffix += 1;
                }
                name = format!("{}{suffix}", field.name);
            }
            used.insert(name.clone());
            name
        })
        .collect()
}

/// Writes rows as JSON objects, keys are serialized only once.
pub struct RowWriter {
    pub columns: Value,
    keys: Vec<Vec<u8>>,
    type_oids: Vec<u32>,
}

impl RowWriter {
    pub fn new(fields: &[Field], type_names: &TypeNames) -> RowWriter {
        let names = make_unique_names(fields);
        let columns = fields
            .iter()
            .zip(&names)
            .map(|(field, name)| {
                let mut column = Map::new();
                column.insert("columnName".into(), json!(name));
                column.insert("dataTypeId".into(), json!(field.type_oid));
                if let Some(type_name) = type_names.get(&field.type_oid) {
                    column.insert("dataTypeName".into(), json!(type_name));
                }
                column.insert("tableId".into(), json!(field.table_oid));
                column.insert("columnId".into(), json!(field.column_id));
                Value::Object(column)
            })
            .collect();
        let keys = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let mut key = if index > 0 { b",".to_vec() } else { vec![] };
                write_json_string(&mut key, name);
                key.push(b':');
                key
            })
            .collect();
        RowWriter {
            columns: Value::Array(columns),
            keys,
            type_oids: fields.iter().map(|x| x.type_oid).collect(),
        }
    }

    pub fn write(&self, out: &mut Vec<u8>, row: &DataRowBody) {
        out.push(b'{');
        let buffer = row.buffer();
        let mut ranges = row.ranges();
        let mut index = 0;
        while let Ok(Some(range)) = ranges.next() {
            let Some(key) = self.keys.get(index) else {
                break;
            };
            out.extend_from_slice(key);
            match range {
                Some(range) => write_value(out, self.type_oids[index], &buffer[range]),
                None => out.extend_from_slice(b"null"),
            }
            index += 1;
        }
        out.push(b'}');
    }
}

/// Result of a query as JSON text. Rows can be big, they are never parsed in this process.
pub struct JsonResult {
    pub rows: Vec<u8>,
    pub columns: Value,
}

struct JsonCollector<'a> {
    type_names: &'a TypeNames,
    writer: Option<RowWriter>,
    rows: Vec<u8>,
    completed_commands: usize,
}

impl QueryHandler for JsonCollector<'_> {
    fn row_description(&mut self, fields: Vec<Field>) {
        self.writer = Some(RowWriter::new(&fields, self.type_names));
    }
    fn row(&mut self, row: &DataRowBody) {
        if let Some(writer) = &self.writer {
            if self.rows.len() > 1 {
                self.rows.push(b',');
            }
            writer.write(&mut self.rows, row);
        }
    }
    fn command_complete(&mut self, _tag: &str) {
        self.completed_commands += 1;
    }
}

pub fn query_json(
    client: &mut Client,
    sql: &str,
    type_names: &TypeNames,
) -> Result<JsonResult, PgError> {
    let mut collector = JsonCollector {
        type_names,
        writer: None,
        rows: vec![b'['],
        completed_commands: 0,
    };
    client.simple_query(sql, &mut collector)?;
    let mut res = JsonResult {
        rows: collector.rows,
        columns: collector.writer.map_or(json!([]), |x| x.columns),
    };
    if collector.completed_commands > 1 {
        // pg returns array of results for multiple statements, which the JS driver handles as an empty result
        res = JsonResult {
            rows: vec![b'['],
            columns: json!([]),
        };
    }
    res.rows.push(b']');
    Ok(res)
}

/// Small results processed in this process (catalog queries).
#[derive(Default)]
pub struct TextRows {
    fields: Vec<Field>,
    rows: Vec<Vec<Option<String>>>,
}

impl QueryHandler for TextRows {
    fn row_description(&mut self, fields: Vec<Field>) {
        self.fields = fields;
    }
    fn row(&mut self, row: &DataRowBody) {
        let buffer = row.buffer();
        let values = row
            .ranges()
            .map(|range| Ok(range.map(|x| String::from_utf8_lossy(&buffer[x]).into_owned())))
            .collect()
            .unwrap_or_default();
        self.rows.push(values);
    }
}

#[derive(Clone, Copy)]
pub struct TextRow<'a> {
    fields: &'a [Field],
    values: &'a [Option<String>],
}

impl<'a> TextRow<'a> {
    fn index(&self, column: &str) -> Option<usize> {
        self.fields.iter().position(|x| x.name == column)
    }

    pub fn text(&self, column: &str) -> Option<&'a str> {
        self.values.get(self.index(column)?)?.as_deref()
    }

    /// Value used in a JS template string.
    pub fn js_text(&self, column: &str) -> &'a str {
        self.text(column).unwrap_or("null")
    }

    pub fn is(&self, column: &str, value: &str) -> bool {
        self.text(column) == Some(value)
    }

    /// The same value as in the row returned from the JS driver. None (undefined) if there is no such column.
    pub fn value(&self, column: &str) -> Option<Value> {
        let index = self.index(column)?;
        Some(match self.values.get(index)? {
            None => Value::Null,
            Some(text) => {
                let mut out = vec![];
                write_value(&mut out, self.fields[index].type_oid, text.as_bytes());
                serde_json::from_slice(&out).unwrap_or(Value::Null)
            }
        })
    }
}

impl TextRows {
    pub fn iter(&self) -> impl Iterator<Item = TextRow<'_>> {
        self.rows.iter().map(|values| TextRow {
            fields: &self.fields,
            values,
        })
    }
}

pub fn query_text(client: &mut Client, sql: &str) -> Result<TextRows, PgError> {
    let mut res = TextRows::default();
    client.simple_query(sql, &mut res)?;
    Ok(res)
}
