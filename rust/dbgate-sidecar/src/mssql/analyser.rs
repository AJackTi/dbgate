//! Port of MsSqlAnalyser from dbgate-plugin-mssql.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::client::Client;
use super::driver::{query_rows, ENGINE};
use crate::db::{DbError, Feedback};
use crate::ipc;
use crate::sqltree::{is_truthy, js_to_string, Dialect::Mssql};
use crate::structure::{
    add_engine_field, find_modifications, merge_result, merge_row_counts, object, object_id,
    requested_ids, split_composite_name, Modification,
};

macro_rules! sql_template {
    ($name:literal) => {
        &crate::structure::sql_template!("dbgate-plugin-mssql", $name)
    };
}

const FIELDS: [&str; 5] = ["tables", "views", "procedures", "functions", "triggers"];

fn object_type_to_field(object_type: &str) -> Option<&'static str> {
    Some(match object_type.trim() {
        "U" => "tables",
        "V" => "views",
        "P" => "procedures",
        "IF" | "FN" | "TF" => "functions",
        "TR" => "triggers",
        _ => return None,
    })
}

pub struct Analyser<'a> {
    client: &'a mut Client,
    /// Database name, it can contain also a schema
    database: &'a str,
    modifications: Option<Vec<Modification>>,
    feedback: Feedback<'a>,
}

impl<'a> Analyser<'a> {
    pub fn new(client: &'a mut Client, database: &'a str, feedback: Feedback<'a>) -> Analyser<'a> {
        Analyser {
            client,
            database,
            modifications: None,
            feedback,
        }
    }

    pub fn analyse_full(mut self) -> Result<Value, DbError> {
        let mut res = self.run_analysis()?;
        add_engine_field(&mut res, ENGINE);
        Ok(res)
    }

    /// Returns None if nothing was changed.
    pub fn analyse_incremental(mut self, structure: &Value) -> Result<Option<Value>, DbError> {
        let objects = self.load(sql_template!("modifications"), &[])?;
        let base_columns = self.load(sql_template!("baseColumns"), &["tables"])?;
        let sizes = self.load(sql_template!("tableSizes"), &[])?;
        let with_row_counts = merge_row_counts(structure, &row_counts(&sizes));

        let comments = ColumnComments::new(&base_columns);
        let mut modifications = vec![];
        for field in FIELDS {
            let items = objects
                .iter()
                .filter(|x| x["type"].as_str().and_then(object_type_to_field) == Some(field))
                .filter_map(|x| {
                    let id = object_id(x)?;
                    // the same ID as from run_analysis
                    let id = if field == "triggers" {
                        format!("triggers:{id}")
                    } else {
                        id
                    };
                    Some((id, comments.content_hash(field, x)))
                });
            find_modifications(&mut modifications, structure, field, items);
        }
        if modifications.is_empty() {
            return Ok(with_row_counts.map(|mut res| {
                add_engine_field(&mut res, ENGINE);
                res
            }));
        }
        self.modifications = Some(modifications);
        let analysed = self.run_analysis()?;
        let mut res = merge_result(
            with_row_counts.as_ref().unwrap_or(structure),
            self.modifications.as_deref().unwrap_or_default(),
            analysed,
        );
        add_engine_field(&mut res, ENGINE);
        Ok(Some(res))
    }

    /// Analysis continues without rows of a failed query, as in the JS implementation.
    fn load(&mut self, template: &str, type_fields: &[&str]) -> Result<Vec<Value>, DbError> {
        let id_condition = match requested_ids(self.modifications.as_deref(), type_fields) {
            Some(ids) if ids.is_empty() => return Ok(vec![]),
            Some(ids) => {
                let ids: Vec<String> = ids.iter().map(|x| Mssql.quote_string(x)).collect();
                format!(" in ({})", ids.join(","))
            }
            None => " is not null".to_string(),
        };
        let schema_condition = match split_composite_name(self.database).1 {
            Some(schema) => format!("= {} ", Mssql.quote_string(schema)),
            None => " is not null ".to_string(),
        };
        let sql = template
            .replace("=OBJECT_ID_CONDITION", &id_condition)
            .replace("=SCHEMA_NAME_CONDITION", &schema_condition);
        match query_rows(self.client, &sql) {
            Err(DbError::Db(err)) => {
                ipc::log(
                    "error",
                    &format!("DBGM-00000 Error running analyser query: {}", err.message()),
                );
                Ok(vec![])
            }
            other => other,
        }
    }

    fn message(&mut self, text: &str) {
        (self.feedback)(json!({ "analysingMessage": text }));
    }

    fn run_analysis(&mut self) -> Result<Value, DbError> {
        const CODE: [&str; 3] = ["views", "procedures", "functions"];
        self.message("DBGM-00205 Loading tables");
        let tables = self.load(sql_template!("tables"), &["tables"])?;
        self.message("DBGM-00206 Loading columns");
        let columns = self.load(sql_template!("columns"), &["tables"])?;
        let base_columns = self.load(sql_template!("baseColumns"), &["tables"])?;
        self.message("DBGM-00207 Loading primary keys");
        let primary_keys = self.load(sql_template!("primaryKeys"), &["tables"])?;
        self.message("DBGM-00208 Loading foreign keys");
        let foreign_keys = self.load(sql_template!("foreignKeys"), &["tables"])?;
        self.message("DBGM-00209 Loading indexes");
        let indexes = self.load(sql_template!("indexes"), &["tables"])?;
        self.message("DBGM-00210 Loading index columns");
        let index_columns = self.load(sql_template!("indexcols"), &["tables"])?;
        self.message("DBGM-00211 Loading table sizes");
        let sizes = self.load(sql_template!("tableSizes"), &[])?;
        self.message("DBGM-00212 Loading SQL code");
        let sql_codes = self.load(sql_template!("loadSqlCode"), &CODE)?;
        self.message("DBGM-00213 Loading views");
        let views = self.load(sql_template!("views"), &["views"])?;
        self.message("DBGM-00214 Loading procedures & functions");
        let programmables =
            self.load(sql_template!("programmables"), &["procedures", "functions"])?;
        let procedure_parameters = self.load(sql_template!("proceduresParameters"), &[])?;
        let function_parameters = self.load(sql_template!("functionParameters"), &[])?;
        self.message("DBGM-00215 Loading triggers");
        let triggers = self.load(sql_template!("triggers"), &[])?;
        self.message("DBGM-00216 Loading view columns");
        let view_columns = self.load(sql_template!("viewColumns"), &["views"])?;
        self.message("DBGM-00217 Finalizing DB structure");

        let by_id = |rows| group_by(rows, &["objectId"]);
        let by_name = |rows| group_by(rows, &["schemaName", "pureName"]);
        let columns = by_id(&columns);
        let view_columns = by_id(&view_columns);
        let primary_keys = by_name(&primary_keys);
        let foreign_keys = by_name(&foreign_keys);
        let indexes = group_by(&indexes, &["object_id"]);
        let index_columns = group_by(&index_columns, &["object_id", "index_id"]);
        let sizes = row_counts(&sizes);
        let comments = ColumnComments::new(&base_columns);
        let sql_codes = by_name(&sql_codes);
        let create_sql = |row: &Value| {
            let parts = rows_of(&sql_codes, row, &["schemaName", "pureName"]);
            let parts = parts.iter().map(|x| js_to_string(&x["codeText"]));
            json!(parts.collect::<String>())
        };
        let column_infos = |columns: &RowGroups, row: &Value| -> Value {
            let columns = rows_of(columns, row, &["objectId"]);
            columns.iter().map(|x| column_info(x)).collect()
        };

        let mut res = Map::new();
        let table_items = tables.iter().map(|table| {
            let columns_of = |index: &Value, keys: &[&str]| {
                let rows = rows_of(&index_columns, index, &["object_id", "index_id"]);
                pick_all(rows, keys)
            };
            let (uniques, indexes): (Vec<&Value>, Vec<&Value>) = indexes
                .get(&vec![js_to_string(&table["objectId"])])
                .into_iter()
                .flatten()
                .partition(|x| is_truthy(&x["is_unique_constraint"]));

            let mut item = table.clone();
            item["contentHash"] = json!(comments.content_hash("tables", table));
            item["columns"] = column_infos(&columns, table);
            let name = ["schemaName", "pureName"];
            if let Some(primary_key) = primary_key_info(rows_of(&primary_keys, table, &name)) {
                item["primaryKey"] = primary_key;
            }
            item["foreignKeys"] = foreign_key_infos(rows_of(&foreign_keys, table, &name));
            item["indexes"] = indexes
                .iter()
                .map(|x| {
                    json!({
                        "constraintName": x["constraintName"],
                        "indexType": x["indexType"],
                        "isUnique": x["isUnique"],
                        "filterDefinition": x["filterDefinition"],
                        "columns": columns_of(x, &["columnName", "isDescending", "isIncludedColumn"]),
                    })
                })
                .collect();
            item["uniques"] = uniques
                .iter()
                .map(|x| {
                    json!({
                        "constraintName": x["constraintName"],
                        "columns": columns_of(x, &["columnName"]),
                    })
                })
                .collect();
            if let Some(count) = sizes.get(&js_to_string(&table["objectId"])) {
                item["tableRowCount"] = (*count).clone();
            }
            item
        });
        res.insert("tables".into(), table_items.collect());

        let view_items = views.iter().map(|view| {
            let mut item = view.clone();
            item["contentHash"] = json!(comments.content_hash("views", view));
            item["createSql"] = create_sql(view);
            item["columns"] = column_infos(&view_columns, view);
            item
        });
        res.insert("views".into(), view_items.collect());

        for (field, parameters) in [
            ("procedures", &procedure_parameters),
            ("functions", &function_parameters),
        ] {
            let parameters: Vec<Value> = parameters
                .iter()
                .map(|x| {
                    let mut res = x.clone();
                    res["dataType"] = full_data_type(x);
                    res
                })
                .collect();
            let parameters = group_by(&parameters, &["parentObjectId"]);
            let is_field = |x: &&Value| {
                x["sqlObjectType"].as_str().and_then(object_type_to_field) == Some(field)
            };
            let items = programmables.iter().filter(is_field).map(|x| {
                let mut item = x.clone();
                item["contentHash"] = json!(comments.content_hash(field, x));
                item["createSql"] = create_sql(x);
                let parameters = rows_of(&parameters, x, &["objectId"]);
                if !parameters.is_empty() {
                    item["parameters"] = json!(parameters);
                }
                item
            });
            res.insert(field.into(), items.collect());
        }

        let trigger_items = triggers.iter().map(|x| {
            json!({
                "objectId": format!("triggers:{}", js_to_string(&x["objectId"])),
                "contentHash": x["modifyDate"],
                "createSql": x["definition"],
                "triggerTiming": x["triggerTiming"],
                "eventType": x["eventType"],
                "schemaName": x["schemaName"],
                "tableName": x["tableName"],
                "pureName": x["triggerName"],
            })
        });
        res.insert("triggers".into(), trigger_items.collect());

        (self.feedback)(json!({ "analysingMessage": null }));
        Ok(Value::Object(res))
    }
}

fn row_counts(sizes: &[Value]) -> HashMap<String, &Value> {
    sizes
        .iter()
        .filter_map(|x| Some((object_id(x)?, &x["tableRowCount"])))
        .collect()
}

type RowGroups<'a> = HashMap<Vec<String>, Vec<&'a Value>>;

fn group_key(row: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter().map(|x| js_to_string(&row[*x])).collect()
}

fn group_by<'a>(rows: &'a [Value], keys: &[&str]) -> RowGroups<'a> {
    let mut res = RowGroups::new();
    for row in rows {
        res.entry(group_key(row, keys)).or_default().push(row);
    }
    res
}

fn rows_of<'a>(groups: &'a RowGroups<'a>, row: &Value, keys: &[&str]) -> &'a [&'a Value] {
    groups.get(&group_key(row, keys)).map_or(&[], Vec::as_slice)
}

fn pick_all(rows: &[&Value], keys: &[&str]) -> Value {
    rows.iter()
        .map(|row| {
            keys.iter()
                .map(|key| (key.to_string(), row[*key].clone()))
                .collect::<Value>()
        })
        .collect()
}

fn primary_key_info(rows: &[&Value]) -> Option<Value> {
    let first = rows.first()?;
    Some(json!({
        "constraintName": first["constraintName"],
        "schemaName": first["schemaName"],
        "pureName": first["pureName"],
        "constraintType": "primaryKey",
        "columns": pick_all(rows, &["columnName"]),
    }))
}

/// Keys are in the order of their first columns.
fn foreign_key_infos(rows: &[&Value]) -> Value {
    let mut names: Vec<&Value> = vec![];
    for row in rows {
        if !names.contains(&&row["constraintName"]) {
            names.push(&row["constraintName"]);
        }
    }
    let info = |name: &Value| {
        let rows: Vec<&Value> = rows
            .iter()
            .copied()
            .filter(|x| x["constraintName"] == *name)
            .collect();
        let first = rows[0];
        json!({
            "constraintName": name,
            "constraintType": "foreignKey",
            "schemaName": first["schemaName"],
            "pureName": first["pureName"],
            "refSchemaName": first["refSchemaName"],
            "refTableName": first["refTableName"],
            "updateAction": first["updateAction"],
            "deleteAction": first["deleteAction"],
            "columns": pick_all(&rows, &["columnName", "refColumnName"]),
        })
    };
    names.into_iter().map(info).collect()
}

/// Comments of columns are a part of content hashes, because they don't change the date of modification.
struct ColumnComments<'a> {
    is_empty: bool,
    by_object: RowGroups<'a>,
}

impl ColumnComments<'_> {
    fn new(columns: &[Value]) -> ColumnComments<'_> {
        ColumnComments {
            is_empty: columns.is_empty(),
            by_object: group_by(columns, &["objectId"]),
        }
    }

    /// Port of createObjectContentHash
    fn content_hash(&self, field: &str, item: &Value) -> Option<String> {
        let modify_date = item["modifyDate"].as_str();
        if !(field == "views" || field == "tables" && !self.is_empty) {
            return modify_date.map(str::to_string);
        }
        let comments: Vec<String> = rows_of(&self.by_object, item, &["objectId"])
            .iter()
            .filter(|x| is_truthy(&x["columnComment"]))
            .map(|x| {
                let [id, comment] =
                    ["columnId", "columnComment"].map(|name| js_to_string(&x[name]));
                format!("{id}/{comment}")
            })
            .collect();
        let text = format!(
            "{}:{}:{}",
            modify_date.unwrap_or_default(),
            comments.join("||"),
            js_to_string(&item["objectComment"])
        );
        let hash = Sha256::digest(text.as_bytes());
        Some(hash.iter().map(|x| format!("{x:02x}")).collect())
    }
}

/// Port of getFullDataTypeName
fn full_data_type(row: &Value) -> Value {
    let Some(data_type) = row["dataType"].as_str() else {
        return row["dataType"].clone();
    };
    let lower_type = data_type.to_lowercase();
    let is_type = |parts: [&str; 2]| parts.iter().any(|x| lower_type.contains(x));
    let (length, precision, scale) = (
        &row["charMaxLength"],
        &row["numericPrecision"],
        &row["numericScale"],
    );
    if is_truthy(precision) && is_truthy(scale) && is_type(["numeric", "decimal"]) {
        return json!(format!(
            "{data_type}({},{})",
            js_to_string(precision),
            js_to_string(scale)
        ));
    }
    if is_truthy(length) && is_type(["char", "binary"]) {
        let length = match length.as_i64() {
            Some(..0) => "MAX".to_string(),
            _ => js_to_string(length),
        };
        return json!(format!("{data_type}({length})"));
    }
    json!(data_type)
}

fn strip_parentheses(text: &str) -> Option<&str> {
    // a text with one character can match both conditions in JS, the result is empty then
    text.strip_prefix('(')?.strip_suffix(')')
}

/// Port of getColumnInfo
fn column_info(row: &Value) -> Value {
    let default_value = row.get("defaultValue").map(|x| match x.as_str() {
        Some(text) => {
            let mut text = text.trim();
            while let Some(inner) = strip_parentheses(text) {
                text = inner.trim();
            }
            json!(text)
        }
        None => x.clone(),
    });
    let computed_expression = row.get("computedExpression").map(|x| match x.as_str() {
        Some(mut text) => {
            while let Some(inner) = strip_parentheses(text) {
                text = inner;
            }
            json!(text)
        }
        None => x.clone(),
    });
    let has_auto_value = matches!(row["dataType"].as_str(), Some("timestamp" | "rowversion"))
        || is_truthy(&row["computedExpression"]);
    object([
        ("objectId", row.get("objectId").cloned()),
        ("columnName", row.get("columnName").cloned()),
        ("dataType", row.get("dataType").map(|_| full_data_type(row))),
        ("notNull", Some(json!(!is_truthy(&row["isNullable"])))),
        ("autoIncrement", Some(json!(is_truthy(&row["isIdentity"])))),
        ("defaultValue", default_value),
        ("defaultConstraint", row.get("defaultConstraint").cloned()),
        ("computedExpression", computed_expression),
        ("hasAutoValue", Some(json!(has_auto_value))),
        ("columnComment", row.get("columnComment").cloned()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns() {
        let info = column_info(&json!({
            "columnName": "a",
            "dataType": "nvarchar",
            "charMaxLength": -1,
            "isNullable": false,
            "defaultValue": " ((N'x (y)')) ",
            "computedExpression": null,
        }));
        assert_eq!(
            info,
            json!({
                "columnName": "a",
                "dataType": "nvarchar(MAX)",
                "notNull": true,
                "autoIncrement": false,
                "defaultValue": "N'x (y)'",
                "computedExpression": null,
                "hasAutoValue": false,
            })
        );
        let data_type = |precision: i32, scale: i32| {
            full_data_type(&json!({
                "dataType": "decimal", "numericPrecision": precision, "numericScale": scale
            }))
        };
        assert_eq!(data_type(10, 2), "decimal(10,2)");
        assert_eq!(data_type(10, 0), "decimal");
    }

    #[test]
    fn content_hashes() {
        let table = json!({ "objectId": 1, "modifyDate": "2024" });
        let empty = ColumnComments::new(&[]);
        assert_eq!(empty.content_hash("tables", &table).unwrap(), "2024");
        assert_eq!(empty.content_hash("views", &table).unwrap().len(), 64);
        let columns = [json!({ "objectId": 1, "columnId": 2, "columnComment": "x" })];
        let comments = ColumnComments::new(&columns);
        assert_eq!(
            comments.content_hash("tables", &table).unwrap(),
            Sha256::digest(b"2024:2/x:")
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect::<String>()
        );
        assert_eq!(comments.content_hash("procedures", &table).unwrap(), "2024");
    }
}
