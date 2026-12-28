//! Port of Analyser from dbgate-plugin-oracle. Changes are not detected, the whole structure is always loaded.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::client::Client;
use super::driver::{query_rows, ENGINE};
use crate::db::{DbError, Feedback};
use crate::ipc;
use crate::sqltree::{is_truthy, js_to_string, Dialect};
use crate::structure::{add_engine_field, object};

macro_rules! sql_template {
    ($name:literal) => {
        &crate::structure::sql_template!("dbgate-plugin-oracle", $name)
    };
}

const SEQUENCE_SUFFIX: &str = ".nextval";

pub struct Analyser<'a> {
    client: &'a mut Client,
    database: &'a str,
    feedback: Feedback<'a>,
}

impl<'a> Analyser<'a> {
    pub fn new(client: &'a mut Client, database: &'a str, feedback: Feedback<'a>) -> Analyser<'a> {
        Analyser {
            client,
            database,
            feedback,
        }
    }

    /// Failed queries are only logged, like in JS.
    fn rows(&mut self, template: &str) -> Result<Vec<Value>, DbError> {
        let sql = template
            .replace("$owner", &self.database.replace('\'', "''"))
            .replace("=OBJECT_ID_CONDITION", " is not null");
        match query_rows(self.client, sql.trim_end().trim_end_matches(';')) {
            Err(err @ DbError::Db(_)) => {
                ipc::log(
                    "error",
                    &format!("DBGM-00130 Error running analyser query: {err}"),
                );
                Ok(vec![])
            }
            res => res,
        }
    }

    fn feedback(&mut self, message: &str) {
        (self.feedback)(json!({ "analysingMessage": message }));
    }

    pub fn analyse(mut self) -> Result<Value, DbError> {
        self.feedback("DBGM-00230 Loading tables");
        let tables = self.rows(sql_template!("tableList"))?;
        self.feedback("DBGM-00231 Loading columns");
        let columns = self.rows(sql_template!("columns"))?;
        self.feedback("DBGM-00232 Loading primary keys");
        let primary_keys = self.rows(sql_template!("primaryKeys"))?;
        self.feedback("DBGM-00233 Loading foreign keys");
        let foreign_keys = self.rows(sql_template!("foreignKeys"))?;
        self.feedback("DBGM-00234 Loading views");
        let views = self.rows(sql_template!("views"))?;
        // they are never loaded by the JS driver
        self.feedback("DBGM-00235 Loading materialized views");
        self.feedback("DBGM-00236 Loading routines");
        let routines = self.rows(sql_template!("routines"))?;
        let parameters = self.rows(sql_template!("parameters"))?;
        self.feedback("DBGM-00237 Loading indexes");
        let indexes = self.rows(sql_template!("indexes"))?;
        self.feedback("DBGM-00238 Loading unique names");
        let triggers = self.rows(sql_template!("triggers"))?;
        self.feedback("DBGM-00239 Loading triggers");
        let unique_names = self.rows(sql_template!("uniqueNames"))?;
        self.feedback("DBGM-00240 Finalizing DB structure");

        let columns = group_by(&columns, "pure_name");
        let primary_keys = group_by(&primary_keys, "pure_name");
        let foreign_keys = group_by(&foreign_keys, "pure_name");
        let parameters = group_by(&parameters, "PURE_NAME");
        let indexes = group_by(&indexes, "tableName");
        let unique_names: HashSet<&str> = unique_names
            .iter()
            .filter_map(|x| x["constraintName"].as_str())
            .collect();

        let table_items = tables.iter().map(|table| {
            let name = &table["pure_name"];
            let columns = rows_of(&columns, name);
            let (uniques, indexes): (Vec<IndexInfo>, Vec<IndexInfo>) =
                index_infos(rows_of(&indexes, name))
                    .into_iter()
                    .partition(|x| unique_names.contains(x.name));
            let mut item = json!({
                "pureName": name,
                "objectId": object_id("tables", name),
                "contentHash": null,
                "sizeBytes": table["size_bytes"],
                "tableRowCount": table["table_row_count"],
                "columns": columns.iter().map(|x| column_info(x)).collect::<Value>(),
                "foreignKeys": foreign_key_infos(rows_of(&foreign_keys, name)),
                "indexes": indexes
                    .iter()
                    .filter(|x| !x.name.starts_with("SYS_C"))
                    .map(IndexInfo::index)
                    .collect::<Value>(),
                "uniques": uniques.iter().map(IndexInfo::unique).collect::<Value>(),
            });
            if let Some(primary_key) = primary_key_info(rows_of(&primary_keys, name)) {
                item["primaryKey"] = primary_key;
            }
            let sequence = columns
                .iter()
                .filter_map(|x| x["default_value"].as_str())
                .find(|x| x.ends_with(SEQUENCE_SUFFIX));
            if let Some(sequence) = sequence.and_then(sequence_name) {
                item["identitySequenceName"] = json!(sequence);
            }
            item
        });
        let table_items: Value = table_items.collect();

        let view_items = views.iter().map(|view| {
            let name = &view["pure_name"];
            let columns = rows_of(&columns, name);
            json!({
                "objectId": object_id("views", name),
                "pureName": name,
                "createSql": format!("CREATE VIEW {}\nAS\n{}", quote(name), template_text(&view["create_sql"])),
                "columns": columns.iter().map(|x| column_info(x)).collect::<Value>(),
            })
        });
        let view_items: Value = view_items.collect();

        let routine_items = |field: &str, object_type: &str| -> Value {
            let items = routines.iter().filter(|x| x["object_type"] == object_type);
            let items = items.map(|x| {
                let name = &x["pure_name"];
                let parameters = parameters.get(&js_to_string(name));
                object([
                    ("objectId", Some(object_id(field, name))),
                    ("pureName", Some(name.clone())),
                    ("createSql", Some(json!(routine_sql(&x["source_code"])))),
                    ("contentHash", Some(x["hash_code"].clone())),
                    ("parameters", parameters.map(|x| parameter_infos(x))),
                ])
            });
            items.collect()
        };

        let mut res = json!({
            "tables": table_items,
            "views": view_items,
            "procedures": routine_items("procedures", "PROCEDURE"),
            "functions": routine_items("functions", "FUNCTION"),
            "triggers": triggers.iter().map(trigger_info).collect::<Value>(),
        });
        (self.feedback)(json!({ "analysingMessage": null }));
        add_engine_field(&mut res, ENGINE);
        Ok(res)
    }
}

type RowGroups<'a> = HashMap<String, Vec<&'a Value>>;

fn group_by<'a>(rows: &'a [Value], key: &str) -> RowGroups<'a> {
    let mut res = RowGroups::new();
    for row in rows {
        res.entry(js_to_string(&row[key])).or_default().push(row);
    }
    res
}

fn rows_of<'a>(groups: &'a RowGroups<'a>, name: &Value) -> &'a [&'a Value] {
    groups.get(&js_to_string(name)).map_or(&[], Vec::as_slice)
}

fn object_id(field: &str, name: &Value) -> Value {
    json!(format!("{field}:{}", js_to_string(name)))
}

fn quote(name: &Value) -> String {
    Dialect::Oracle.quote_identifier(&js_to_string(name))
}

/// Value in a template string
fn template_text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        other => js_to_string(other),
    }
}

fn routine_sql(source: &Value) -> String {
    format!(
        "SET SQLTERMINATOR \"/\"\nCREATE {}\n/\n",
        template_text(source)
    )
}

fn column_info(row: &Value) -> Value {
    let data_type = row["data_type"].as_str().unwrap_or_default();
    let data_type = match data_type {
        "character varying" => "varchar",
        "timestamp without time zone" => "timestamp",
        other => other,
    };
    let lower_type = data_type.to_lowercase();
    let length = &row["char_max_length"];
    let is_string = lower_type.contains("char") || lower_type.contains("binary");
    let full_type = if is_string && is_truthy(length) {
        json!(format!("{data_type}({})", js_to_string(length)))
    } else if row["data_type"].is_string() {
        json!(data_type)
    } else {
        Value::Null
    };
    let default_value = row["default_value"].as_str();
    let is_sequence = default_value.is_some_and(|x| x.ends_with(SEQUENCE_SUFFIX));
    object([
        ("columnName", Some(row["column_name"].clone())),
        ("dataType", Some(full_type)),
        ("notNull", Some(json!(row["is_nullable"] == "N"))),
        (
            "defaultValue",
            default_value
                .filter(|_| !is_sequence)
                .map(|x| json!(x.trim())),
        ),
        ("autoIncrement", Some(json!(is_sequence))),
    ])
}

/// JS: /\"([^"]+)\"\.nextval/
fn sequence_name(default_value: &str) -> Option<&str> {
    let mut parts = default_value.match_indices("\".nextval");
    parts.find_map(|(end, _)| {
        let start = default_value[..end].rfind('"')? + 1;
        (start < end).then(|| &default_value[start..end])
    })
}

fn primary_key_info(rows: &[&Value]) -> Option<Value> {
    let first = rows.first()?;
    Some(json!({
        "constraintName": first["constraint_name"],
        "pureName": first["pure_name"],
        "constraintType": "primaryKey",
        "columns": rows
            .iter()
            .map(|x| json!({ "columnName": x["column_name"] }))
            .collect::<Value>(),
    }))
}

/// Rows with the same value in the order of their first rows
fn groups_in_order<'a>(rows: &[&'a Value], key: &str) -> Vec<Vec<&'a Value>> {
    let mut positions = HashMap::new();
    let mut groups: Vec<Vec<&Value>> = vec![];
    for row in rows {
        let position = *positions
            .entry(js_to_string(&row[key]))
            .or_insert(groups.len());
        match groups.get_mut(position) {
            Some(group) => group.push(row),
            None => groups.push(vec![row]),
        }
    }
    groups
}

fn foreign_key_infos(rows: &[&Value]) -> Value {
    let groups = groups_in_order(rows, "constraint_name");
    let infos = groups.iter().map(|rows| {
        let first = rows[0];
        let columns = rows.iter().map(|x| {
            json!({
                "columnName": x["column_name"],
                "refColumnName": x["ref_column_name"],
            })
        });
        json!({
            "constraintName": first["constraint_name"],
            "constraintType": "foreignKey",
            "pureName": first["pure_name"],
            "refTableName": first["ref_table_name"],
            "updateAction": first["update_action"],
            "deleteAction": first["delete_action"],
            "columns": columns.collect::<Value>(),
        })
    });
    infos.collect()
}

struct IndexInfo<'a> {
    name: &'a str,
    rows: Vec<&'a Value>,
}

fn index_infos<'a>(rows: &[&'a Value]) -> Vec<IndexInfo<'a>> {
    groups_in_order(rows, "constraintName")
        .into_iter()
        .map(|rows| IndexInfo {
            name: rows[0]["constraintName"].as_str().unwrap_or_default(),
            rows,
        })
        .collect()
}

impl IndexInfo<'_> {
    fn index(&self) -> Value {
        let columns = self.rows.iter().map(|x| {
            json!({
                "columnName": x["columnName"],
                "isDescending": x["descending"] == "DESC",
            })
        });
        json!({
            "constraintName": self.name,
            "indexType": self.rows[0]["indexType"],
            "isUnique": self.rows[0]["Unique"] == "UNIQUE",
            "columns": columns.collect::<Value>(),
        })
    }

    fn unique(&self) -> Value {
        let columns = self
            .rows
            .iter()
            .map(|x| json!({ "columnName": x["columnName"] }));
        json!({ "constraintName": self.name, "columns": columns.collect::<Value>() })
    }
}

fn parameter_infos(rows: &[&Value]) -> Value {
    let infos = rows.iter().enumerate().map(|(index, row)| {
        let position = match &row["ORDINAL_POSITION"] {
            Value::Null => json!(index),
            position => position.clone(),
        };
        json!({
            "pureName": row["PURE_NAME"],
            "parameterName": row["PARAMETER_NAME"],
            "dataType": row["DATA_TYPE"],
            "numericPrecision": row["NUMERIC_PRECISION"],
            "numericScale": row["NUMERIC_SCALE"],
            "parameterMode": row["PARAMETER_MODE"],
            "position": position,
        })
    });
    infos.collect()
}

fn trigger_info(row: &Value) -> Value {
    let timing = row["trigger_timing"].as_str().unwrap_or_default();
    let create_sql = format!(
        "SET SQLTERMINATOR \"/\"\nCREATE TRIGGER {} {} {} ON {} FOR EACH ROW {} \n/\n",
        quote(&row["trigger_name"]),
        if timing.contains("BEFORE") {
            "BEFORE"
        } else {
            "AFTER"
        },
        template_text(&row["event_type"]),
        quote(&row["table_name"]),
        template_text(&row["definition"]),
    );
    json!({
        "pureName": row["trigger_name"],
        "createSql": create_sql,
        "tableName": row["table_name"],
        "triggerTiming": row["trigger_timing"],
        "eventType": row["event_type"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns() {
        let info = column_info(&json!({
            "column_name": "ID",
            "data_type": "VARCHAR2",
            "char_max_length": 20,
            "is_nullable": "N",
            "default_value": " 'x' ",
        }));
        assert_eq!(
            info,
            json!({
                "columnName": "ID",
                "dataType": "VARCHAR2(20)",
                "notNull": true,
                "defaultValue": "'x'",
                "autoIncrement": false,
            })
        );
    }

    #[test]
    fn sequences() {
        assert_eq!(
            sequence_name("\"U1\".\"ISEQ$$_1\".nextval"),
            Some("ISEQ$$_1")
        );
        assert_eq!(sequence_name("seq.nextval"), None);
    }
}
