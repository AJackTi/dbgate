//! Port of Analyser from dbgate-plugin-sqlite.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Value};

use super::client::Client;
use super::driver::{query, ENGINE};
use crate::db::DbError;
use crate::ipc;
use crate::sqltree::{is_truthy, js_to_string, Dialect::Sqlite};
use crate::structure::{
    add_engine_field, find_modifications, merge_result, object, requested_ids, Modification,
};

macro_rules! sql_template {
    ($name:literal) => {
        &crate::structure::sql_template!("dbgate-plugin-sqlite", $name)
    };
}

/// Columns of indexes by the table name
type IndexColumns = HashMap<String, Vec<Value>>;

pub fn query_rows(client: &Client, sql: &str) -> Result<Vec<Value>, DbError> {
    let res = query(client, sql)?;
    serde_json::from_slice(&res.rows).map_err(|e| DbError::from_text(&e.to_string()))
}

/// Returns None if nothing was changed since `previous`.
pub fn analyse(client: &Client, previous: Option<&Value>) -> Result<Option<Value>, DbError> {
    let mut structure = match previous {
        None => run_analysis(client, None)?,
        Some(previous) => {
            let modifications = load_modifications(client, previous)?;
            if modifications.is_empty() {
                return Ok(None);
            }
            let analysed = run_analysis(client, Some(&modifications))?;
            merge_result(previous, &modifications, analysed)
        }
    };
    add_engine_field(&mut structure, ENGINE);
    Ok(Some(structure))
}

fn load_index_columns(client: &Client) -> Result<IndexColumns, DbError> {
    let mut res = IndexColumns::new();
    for row in query_rows(client, sql_template!("indexcols"))? {
        res.entry(js_to_string(&row["tableName"]))
            .or_default()
            .push(row);
    }
    Ok(res)
}

fn load_modifications(client: &Client, previous: &Value) -> Result<Vec<Modification>, DbError> {
    let objects = query_rows(client, sql_template!("objects"))?;
    let index_columns = load_index_columns(client)?;
    let mut res = vec![];
    for (field, object_type) in [("tables", "table"), ("views", "view")] {
        let items = objects
            .iter()
            .filter(|x| x["type"] == object_type)
            .map(|x| {
                let name = js_to_string(&x["name"]);
                let mut hash = x["sql"].as_str().map(str::to_string);
                if object_type == "table" {
                    // ends with indexes, so it is always different from the hash in the structure, when the table has
                    // any index. Such tables are loaded again in each refresh, the same as in JS.
                    for column in index_columns.get(&name).into_iter().flatten() {
                        let text = format!(
                            ";\n-- {}: {}",
                            js_to_string(&column["constraintName"]),
                            column["columnName"].as_str().unwrap_or("null")
                        );
                        hash.get_or_insert_default().push_str(&text);
                    }
                }
                (name, hash)
            });
        find_modifications(&mut res, previous, field, items);
    }
    Ok(res)
}

fn run_analysis(client: &Client, modifications: Option<&[Modification]>) -> Result<Value, DbError> {
    let objects = match requested_ids(modifications, &["tables", "views"]) {
        Some(ids) if ids.is_empty() => vec![],
        ids => {
            let condition = match ids {
                Some(ids) => {
                    let ids: Vec<String> = ids.iter().map(|x| Sqlite.quote_string(x)).collect();
                    format!(" in ({})", ids.join(","))
                }
                None => " is not null".to_string(),
            };
            let sql =
                sql_template!("objectsConditioned").replace("=OBJECT_ID_CONDITION", &condition);
            query_rows(client, &sql)?
        }
    };
    let index_columns = load_index_columns(client)?;
    let mut tables = vec![];
    let mut views = vec![];
    for item in &objects {
        let name = js_to_string(&item["name"]);
        if item["type"] == "table" {
            let index_columns = index_columns.get(&name).map_or(&[][..], Vec::as_slice);
            tables.push(load_table(client, item, &name, index_columns)?);
        } else {
            views.push(load_view(client, item, &name));
        }
    }
    let triggers = query_rows(client, sql_template!("triggers"))?;
    Ok(json!({ "tables": tables, "views": views, "triggers": triggers }))
}

/// Definition of a view or a virtual table can be invalid, then only its columns are missing. The JS implementation
/// ends the whole process.
fn load_columns(client: &Client, name: &str) -> Vec<Value> {
    let sql = format!("pragma table_info({})", Sqlite.quote_string(name));
    query_rows(client, &sql).unwrap_or_else(|err| {
        ipc::log(
            "warn",
            &format!("DBGM-00000 Error loading columns of {name}: {err}"),
        );
        vec![]
    })
}

fn load_view(client: &Client, item: &Value, name: &str) -> Value {
    let columns: Vec<Value> = load_columns(client, name)
        .iter()
        .map(|x| {
            json!({
                "columnName": x["name"],
                "dataType": x["type"],
                "notNull": is_truthy(&x["notnull"]),
            })
        })
        .collect();
    json!({
        "pureName": name,
        "objectId": name,
        "contentHash": item["sql"],
        "createSql": item["sql"],
        "columns": columns,
    })
}

fn load_table(
    client: &Client,
    item: &Value,
    name: &str,
    index_columns: &[Value],
) -> Result<Value, DbError> {
    let info = load_columns(client, name);
    let has_auto_increment = js_to_string(&item["sql"])
        .to_lowercase()
        .contains("autoincrement");
    let columns = info.iter().map(|x| {
        object([
            ("columnName", Some(x["name"].clone())),
            ("dataType", Some(x["type"].clone())),
            ("notNull", Some(json!(is_truthy(&x["notnull"])))),
            (
                "defaultValue",
                Some(x["dflt_value"].clone()).filter(|x| !x.is_null()),
            ),
            (
                "autoIncrement",
                Some(json!(has_auto_increment && is_truthy(&x["pk"]))),
            ),
        ])
    });
    let primary_key: Vec<Value> = info
        .iter()
        .filter(|x| is_truthy(&x["pk"]))
        .map(|x| json!({ "columnName": x["name"] }))
        .collect();

    let mut indexes = vec![];
    let mut uniques = vec![];
    for rows in group_by_constraint(index_columns) {
        let columns: Vec<Value> = rows
            .iter()
            .map(|x| json!({ "columnName": x["columnName"] }))
            .collect();
        let constraint_name = &rows[0]["constraintName"];
        if rows[0]["origin"] == "c" {
            indexes.push(json!({
                "constraintName": constraint_name,
                "isUnique": is_truthy(&rows[0]["isUnique"]),
                "columns": columns,
            }));
        } else if rows[0]["origin"] == "u" {
            uniques.push(json!({ "constraintName": constraint_name, "columns": columns }));
        }
    }

    let sql = format!("pragma foreign_key_list({})", Sqlite.quote_string(name));
    let mut foreign_keys: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for row in query_rows(client, &sql)? {
        foreign_keys
            .entry(row["id"].as_i64().unwrap_or_default())
            .or_default()
            .push(row);
    }
    let foreign_keys = foreign_keys.iter().map(|(id, rows)| {
        let columns: Vec<Value> = rows
            .iter()
            .map(|x| json!({ "columnName": x["from"], "refColumnName": x["to"] }))
            .collect();
        json!({
            "pureName": name,
            "refTableName": rows[0]["table"],
            "columns": columns,
            "updateAction": rows[0]["on_update"],
            "deleteAction": rows[0]["on_delete"],
            "constraintName": format!("FK_{name}_{id}"),
            "constraintType": "foreignKey",
        })
    });

    Ok(object([
        ("pureName", Some(json!(name))),
        ("objectId", Some(json!(name))),
        ("contentHash", Some(item["sql"].clone())),
        ("columns", Some(columns.collect())),
        ("indexes", Some(json!(indexes))),
        ("uniques", Some(json!(uniques))),
        (
            "primaryKey",
            (!primary_key.is_empty()).then(|| json!({ "columns": primary_key })),
        ),
        ("foreignKeys", Some(foreign_keys.collect())),
    ]))
}

/// Groups are ordered by their first row.
fn group_by_constraint(rows: &[Value]) -> Vec<Vec<&Value>> {
    let mut res: Vec<Vec<&Value>> = vec![];
    let mut positions = HashMap::new();
    for row in rows {
        let position = *positions
            .entry(js_to_string(&row["constraintName"]))
            .or_insert(res.len());
        if position == res.len() {
            res.push(vec![]);
        }
        res[position].push(row);
    }
    res
}
