//! Port of Analyser from dbgate-plugin-clickhouse.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::client::Client;
use super::driver::{query, ENGINE};
use crate::db::{DbError, Feedback};
use crate::ipc;
use crate::sqltree::{is_truthy, js_to_string, Dialect::Clickhouse};
use crate::structure::{
    add_engine_field, find_modifications, merge_result, object_id, requested_ids, Modification,
};

macro_rules! sql_template {
    ($name:literal) => {
        &crate::structure::sql_template!("dbgate-plugin-clickhouse", $name)
    };
}

pub fn query_rows(client: &mut Client, sql: &str) -> Result<Vec<Value>, DbError> {
    let res = query(client, sql)?;
    serde_json::from_slice(&res.rows).map_err(|e| DbError::from_text(&e.to_string()))
}

struct Analyser<'a> {
    client: &'a mut Client,
    /// Escaped name
    database: String,
    modifications: Option<Vec<Modification>>,
}

/// Returns None if nothing was changed since `previous`.
pub fn analyse(
    client: &mut Client,
    database: &str,
    previous: Option<&Value>,
    feedback: Feedback,
) -> Option<Value> {
    let quoted = Clickhouse.quote_string(database);
    let mut analyser = Analyser {
        client,
        database: quoted[1..quoted.len() - 1].to_string(),
        modifications: None,
    };
    let mut structure = match previous {
        None => analyser.run(feedback),
        Some(previous) => {
            let modifications = analyser.load_modifications(previous);
            if modifications.is_empty() {
                return None;
            }
            analyser.modifications = Some(modifications);
            let analysed = analyser.run(feedback);
            let modifications = analyser.modifications.unwrap_or_default();
            merge_result(previous, &modifications, analysed)
        }
    };
    add_engine_field(&mut structure, ENGINE);
    Some(structure)
}

fn columns_by_table(columns: Vec<Value>) -> HashMap<String, Vec<Value>> {
    let mut res: HashMap<String, Vec<Value>> = HashMap::new();
    for mut column in columns {
        let data_type = js_to_string(&column["dataType"]);
        if !data_type.is_empty() {
            let inner = data_type.strip_prefix("Nullable(");
            column["notNull"] = json!(inner.is_none());
            if let Some(inner) = inner {
                let mut displayed = inner.to_string();
                displayed.pop();
                column["displayedDataType"] = json!(displayed);
            }
        }
        res.entry(js_to_string(&column["pureName"]))
            .or_default()
            .push(column);
    }
    res
}

/// `names` are separated by commas.
fn key_info(names: Option<Value>) -> Value {
    let names = names.as_ref().and_then(Value::as_str).unwrap_or_default();
    if names.is_empty() {
        return Value::Null;
    }
    let columns: Value = names
        .split(',')
        .map(|x| json!({ "columnName": x.trim() }))
        .collect();
    json!({ "columns": columns })
}

impl Analyser<'_> {
    /// Objects are missing in the structure when the query fails.
    fn try_rows(&mut self, template: &str, type_fields: &[&str]) -> Result<Vec<Value>, DbError> {
        let condition = match requested_ids(self.modifications.as_deref(), type_fields) {
            Some(ids) if ids.is_empty() => return Ok(vec![]),
            Some(ids) => {
                let ids: Vec<String> = ids.iter().map(|x| Clickhouse.quote_string(x)).collect();
                format!(" in ({})", ids.join(","))
            }
            None => " is not null".to_string(),
        };
        let sql = template
            .replace("#DATABASE#", &self.database)
            .replace("=OBJECT_ID_CONDITION", &condition);
        query_rows(self.client, &sql).inspect_err(|err| {
            ipc::log(
                "error",
                &format!("DBGM-00000 Error running analyser query: {err}"),
            );
        })
    }

    fn rows(&mut self, template: &str, type_fields: &[&str]) -> Vec<Value> {
        self.try_rows(template, type_fields).unwrap_or_default()
    }

    fn load_modifications(&mut self, previous: &Value) -> Vec<Modification> {
        let rows = self.rows(sql_template!("tableModifications"), &[]);
        let mut res = vec![];
        for field in ["tables", "views"] {
            let items = rows
                .iter()
                .filter(|x| match field {
                    "views" => x["tableEngine"]
                        .as_str()
                        .is_some_and(|x| x.ends_with("View")),
                    // materialized views are in both lists
                    _ => x["tableEngine"] != "View",
                })
                .filter_map(|x| {
                    let hash = x["contentHash"].as_str().map(str::to_string);
                    Some((object_id(x)?, hash))
                });
            find_modifications(&mut res, previous, field, items);
        }
        res
    }

    fn run(&mut self, feedback: Feedback) -> Value {
        feedback(json!({ "analysingMessage": "DBGM-00181 Loading tables" }));
        let mut tables = self.rows(sql_template!("tables"), &["tables"]);
        feedback(json!({ "analysingMessage": "DBGM-00182 Loading columns" }));
        let columns = self.rows(sql_template!("columns"), &["tables", "views"]);
        feedback(json!({ "analysingMessage": "DBGM-00183 Loading views" }));
        let mut views = self
            .try_rows(sql_template!("views"), &["views"])
            .unwrap_or_else(|_| self.rows(sql_template!("viewsNoDefinition"), &["views"]));

        let columns = columns_by_table(columns);
        let columns_of = |x: &Value| {
            let name = js_to_string(&x["pureName"]);
            columns.get(&name).cloned().unwrap_or_default()
        };
        for table in &mut tables {
            let mut table_columns = columns_of(table);
            for column in &mut table_columns {
                if let Value::Object(column) = column {
                    if !column.get("defaultValue").is_some_and(is_truthy) {
                        column.shift_remove("defaultValue");
                    }
                }
            }
            if let Value::Object(table) = table {
                let primary_key = key_info(table.shift_remove("primaryKeyColumns"));
                let sorting_key = key_info(table.shift_remove("sortingKeyColumns"));
                table.insert("columns".into(), Value::Array(table_columns));
                table.insert("primaryKey".into(), primary_key);
                table.insert("sortingKey".into(), sorting_key);
                table.insert("foreignKeys".into(), json!([]));
            }
        }
        for view in &mut views {
            let definition = js_to_string(&view["viewDefinition"]);
            view["columns"] = Value::Array(columns_of(view));
            view["createSql"] = json!(match definition.as_str() {
                "" => String::new(),
                definition => {
                    let name = Clickhouse.quote_identifier(&js_to_string(&view["pureName"]));
                    format!("CREATE VIEW {name}\nAS\n{definition}")
                }
            });
        }
        feedback(json!({ "analysingMessage": null }));
        json!({ "tables": tables, "views": views })
    }
}
