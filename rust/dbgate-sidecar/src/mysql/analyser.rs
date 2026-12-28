//! Port of Analyser from dbgate-plugin-mysql.

use std::collections::{HashMap, HashSet};

use regex_lite::Regex;
use serde_json::{json, Map, Value};

use super::client::Client;
use super::driver::{query_rows, MARIADB_ENGINE};
use crate::db::{DbError, Feedback};
use crate::ipc;
use crate::sqltree::{is_truthy, js_to_string, Dialect::Mysql};
use crate::structure::{
    add_engine_field, find_modifications, merge_result, object, objects, requested_ids,
    Modification,
};

macro_rules! sql_template {
    ($name:literal) => {
        &crate::structure::sql_template!("dbgate-plugin-mysql", $name)
    };
}

const TABLE_TYPES: [&str; 3] = ["BASE TABLE", "SYSTEM VIEW", "SYSTEM VERSIONED"];

/// Types where DATA_TYPE + length/precision is not enough to reproduce the column type
const TYPES_WITH_FULL_COLUMN_TYPE: [&str; 9] = [
    "decimal",
    "numeric",
    "float",
    "double",
    "real",
    "bit",
    "datetime",
    "timestamp",
    "time",
];

pub struct Analyser<'a> {
    client: &'a mut Client,
    engine: &'static str,
    database: &'a str,
    version: &'a Value,
    modifications: Option<Vec<Modification>>,
    feedback: Feedback<'a>,
}

impl<'a> Analyser<'a> {
    pub fn new(
        client: &'a mut Client,
        engine: &'static str,
        database: &'a str,
        version: &'a Value,
        feedback: Feedback<'a>,
    ) -> Analyser<'a> {
        Analyser {
            client,
            engine,
            database,
            version,
            modifications: None,
            feedback,
        }
    }

    pub fn analyse_full(mut self) -> Result<Value, DbError> {
        let mut res = self.run_analysis()?;
        add_engine_field(&mut res, self.engine);
        Ok(res)
    }

    /// Returns None if nothing was changed.
    pub fn analyse_incremental(mut self, structure: &Value) -> Result<Option<Value>, DbError> {
        let snapshot = self.load_snapshot()?;
        let with_row_counts = merge_row_counts(structure, &snapshot[0].1);
        let modifications = snapshot_modifications(structure, &snapshot);
        if modifications.is_empty() {
            return Ok(with_row_counts.map(|mut res| {
                add_engine_field(&mut res, self.engine);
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
        add_engine_field(&mut res, self.engine);
        Ok(Some(res))
    }

    /// Returns None when the query failed, analysis continues without its rows as in the JS implementation.
    fn try_load(
        &mut self,
        template: &str,
        type_fields: &[&str],
    ) -> Result<Option<Vec<Value>>, DbError> {
        let id_condition = match requested_ids(self.modifications.as_deref(), type_fields) {
            Some(ids) if ids.is_empty() => return Ok(Some(vec![])),
            Some(ids) => {
                let ids: Vec<String> = ids.iter().map(|x| Mysql.quote_string(x)).collect();
                format!(" in ({})", ids.join(","))
            }
            None => " is not null".to_string(),
        };
        // the name is the last one, it can contain text of the other placeholder
        let sql = template
            .replace("=OBJECT_ID_CONDITION", &id_condition)
            .replace("'#DATABASE#'", &Mysql.quote_string(self.database));
        match query_rows(self.client, &sql) {
            Err(DbError::Db(err)) => {
                ipc::log(
                    "error",
                    &format!("DBGM-00000 Error running analyser query: {}", err.message()),
                );
                Ok(None)
            }
            other => other.map(Some),
        }
    }

    fn load(&mut self, template: &str, type_fields: &[&str]) -> Result<Vec<Value>, DbError> {
        Ok(self.try_load(template, type_fields)?.unwrap_or_default())
    }

    /// The first item contains tables.
    fn load_snapshot(&mut self) -> Result<Vec<Snapshot>, DbError> {
        let tables = self.load(sql_template!("tableModifications"), &[])?;
        let procedures = self.load(sql_template!("procedureModifications"), &[])?;
        let functions = self.load(sql_template!("functionModifications"), &[])?;
        let events = self.load(sql_template!("schedulerEventsModifications"), &[])?;
        let triggers = self.load(sql_template!("triggersModifications"), &[])?;

        let (views, tables): (Vec<Value>, Vec<Value>) =
            tables.into_iter().partition(|x| x["objectType"] == "VIEW");
        let tables = tables
            .into_iter()
            .filter(|x| TABLE_TYPES.iter().any(|y| x["objectType"] == *y));

        let items = |rows: &[Value], name: &str, hash: &str| -> Vec<SnapshotItem> {
            rows.iter()
                .map(|x| SnapshotItem {
                    object_id: js_to_string(&x[name]),
                    content_hash: x[hash].as_str().map(str::to_string),
                    row_count: x["tableRowCount"].clone(),
                })
                .collect()
        };
        let tables: Vec<Value> = tables.collect();
        let mut trigger_items = items(&triggers, "triggerName", "modifyDate");
        for item in &mut trigger_items {
            item.object_id = format!("triggers:{}", item.object_id);
        }
        Ok(vec![
            ("tables", items(&tables, "pureName", "modifyDate")),
            ("views", items(&views, "pureName", "modifyDate")),
            ("procedures", items(&procedures, "Name", "Modified")),
            ("functions", items(&functions, "Name", "Modified")),
            (
                "schedulerEvents",
                items(&events, "EVENT_NAME", "LAST_ALTERED"),
            ),
            ("triggers", trigger_items),
        ])
    }

    fn message(&mut self, text: &str) {
        (self.feedback)(json!({ "analysingMessage": text }));
    }

    fn run_analysis(&mut self) -> Result<Value, DbError> {
        const ROUTINES: [&str; 2] = ["procedures", "functions"];
        self.message("DBGM-00218 Loading tables");
        let tables = self.load(sql_template!("tables"), &["tables"])?;
        self.message("DBGM-00219 Loading columns");
        let columns = match self.try_load(sql_template!("columns"), &["tables", "views"])? {
            Some(rows) => rows,
            // older servers without GENERATION_EXPRESSION column
            None => self.load(sql_template!("columnsLegacy"), &["tables", "views"])?,
        };
        let srids = match supports_srid(self.version) {
            true => self.load(sql_template!("columnSrids"), &["tables"])?,
            false => vec![],
        };
        self.message("DBGM-00220 Loading primary keys");
        let primary_keys = self.load(sql_template!("primaryKeys"), &["tables"])?;
        self.message("DBGM-00221 Loading foreign keys");
        let foreign_keys = self.load(sql_template!("foreignKeys"), &["tables"])?;
        self.message("DBGM-00222 Loading views");
        let views = self.load(sql_template!("views"), &["views"])?;
        self.message("DBGM-00223 Loading programmables");
        let routines = self.load(sql_template!("programmables"), &ROUTINES)?;
        let parameters = self.load(sql_template!("parameters"), &ROUTINES)?;
        self.message("DBGM-00224 Loading view texts");
        let view_texts = self.load(sql_template!("viewTexts"), &["views"])?;
        self.message("DBGM-00225 Loading indexes");
        let indexes = self.load(sql_template!("indexes"), &["tables"])?;
        self.message("DBGM-00226 Loading uniques");
        self.message("DBGM-00227 Loading triggers");
        let triggers = self.load(sql_template!("triggers"), &[])?;
        self.message("DBGM-00228 Loading scheduler events");
        let events = self.load(sql_template!("schedulerEvents"), &[])?;
        let unique_names = self.load(sql_template!("uniqueNames"), &["tables"])?;
        self.message("DBGM-00229 Finalizing DB structure");

        let srids: HashMap<_, _> = srids
            .iter()
            .map(|x| {
                (
                    (x["pureName"].as_str(), x["columnName"].as_str()),
                    &x["srid"],
                )
            })
            .collect();
        let columns = group_by(&columns, "pureName");
        let primary_keys = group_by(&primary_keys, "pureName");
        let foreign_keys = group_by(&foreign_keys, "pureName");
        let indexes = group_by(&indexes, "tableName");
        let unique_names: HashSet<_> = unique_names
            .iter()
            .map(|x| x["constraintName"].as_str())
            .collect();
        let converter = ColumnConverter::new(self.engine != MARIADB_ENGINE);

        let mut res = Map::new();
        let table_items = tables.iter().map(|table| {
            let name = &table["pureName"];
            let columns: Vec<Value> = rows_of(&columns, name)
                .iter()
                .map(|x| {
                    let srid = srids.get(&(name.as_str(), x["columnName"].as_str()));
                    converter.convert(x, table["tableCollation"].as_str(), srid.copied())
                })
                .collect();
            let indexes = distinct_groups(rows_of(&indexes, name), "constraintName");
            let (uniques, indexes): (Vec<_>, Vec<_>) = indexes
                .into_iter()
                .partition(|x| unique_names.contains(&x[0]["constraintName"].as_str()));

            let mut item = table.clone();
            remove(&mut item, "tableCollation");
            if !item["objectComment"].is_string() {
                remove(&mut item, "objectComment");
            }
            item["objectId"] = name.clone();
            item["contentHash"] = table["modifyDate"].clone();
            item["columns"] = json!(columns);
            if let Some(primary_key) = primary_key_info(rows_of(&primary_keys, name)) {
                item["primaryKey"] = primary_key;
            }
            item["foreignKeys"] = distinct_groups(rows_of(&foreign_keys, name), "constraintName")
                .iter()
                .map(|x| foreign_key_info(x))
                .collect();
            item["indexes"] = indexes
                .iter()
                .map(|x| {
                    json!({
                        "constraintName": x[0]["constraintName"],
                        "indexType": x[0]["indexType"],
                        "isUnique": !is_truthy(&x[0]["nonUnique"]),
                        "columns": pick_all(x, &["columnName", "isDescending"]),
                    })
                })
                .collect();
            item["uniques"] = uniques
                .iter()
                .map(|x| {
                    json!({
                        "constraintName": x[0]["constraintName"],
                        "columns": pick_all(x, &["columnName"]),
                    })
                })
                .collect();
            item
        });
        res.insert("tables".into(), table_items.collect());

        let view_texts: HashMap<_, _> = view_texts
            .iter()
            .map(|x| (x["pureName"].as_str(), &x["viewDefinition"]))
            .collect();
        let view_items = views.iter().map(|view| {
            let name = &view["pureName"];
            let columns: Vec<Value> = rows_of(&columns, name)
                .iter()
                .map(|x| converter.convert(x, None, None))
                .collect();
            let mut item = view.clone();
            item["objectId"] = name.clone();
            item["contentHash"] = view["modifyDate"].clone();
            item["columns"] = json!(columns);
            if let Some(definition) = view_texts.get(&name.as_str()) {
                item["createSql"] = json!(format!(
                    "CREATE VIEW {} AS {}",
                    quote_name(name),
                    js_to_string(definition)
                ));
            }
            item["requiresFormat"] = json!(true);
            item
        });
        res.insert("views".into(), view_items.collect());

        for (field, routine_type) in [("procedures", "PROCEDURE"), ("functions", "FUNCTION")] {
            let parameters: Vec<Value> = parameters
                .iter()
                .filter(|x| x["routineType"] == routine_type)
                .cloned()
                .map(|mut x| {
                    if converter
                        .integer_with_length
                        .is_match(&js_to_string(&x["dataType"]))
                    {
                        x["dataType"] = json!("int");
                    }
                    x
                })
                .collect();
            let parameters = group_by(&parameters, "pureName");
            let items = routines
                .iter()
                .filter(|x| x["objectType"] == routine_type)
                .map(|x| routine_info(x, routine_type, rows_of(&parameters, &x["pureName"])));
            res.insert(field.into(), items.collect());
        }

        let trigger_items = triggers.iter().map(|x| {
            let part = |key: &str| js_to_string(&x[key]);
            json!({
                "objectId": format!("triggers:{}", part("triggerName")),
                "contentHash": x["modifyDate"],
                "pureName": x["triggerName"],
                "eventType": x["eventType"],
                "triggerTiming": x["triggerTiming"],
                "tableName": x["tableName"],
                "createSql": format!(
                    "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW {}",
                    part("triggerName"),
                    part("triggerTiming"),
                    part("eventType"),
                    part("tableName"),
                    part("definition"),
                ),
            })
        });
        res.insert("triggers".into(), trigger_items.collect());

        let event_items = events.iter().map(|x| {
            json!({
                "contentHash": x["LAST_ALTERED"],
                "pureName": x["EVENT_NAME"],
                "createSql": x["CREATE_SQL"],
                "objectId": x["EVENT_NAME"],
                "intervalValue": x["INTERVAL_VALUE"],
                "intervalField": x["INTERVAL_FIELD"],
                "starts": x["STARTS"],
                "status": x["STATUS"],
                "executeAt": x["EXECUTE_AT"],
                "lastExecuted": x["LAST_EXECUTED"],
                "eventType": x["EVENT_TYPE"],
                "definer": x["DEFINER"],
                "objectTypeField": "schedulerEvents",
            })
        });
        res.insert("schedulerEvents".into(), event_items.collect());

        (self.feedback)(json!({ "analysingMessage": null }));
        Ok(Value::Object(res))
    }
}

struct SnapshotItem {
    object_id: String,
    content_hash: Option<String>,
    row_count: Value,
}

type Snapshot = (&'static str, Vec<SnapshotItem>);

fn snapshot_modifications(structure: &Value, snapshot: &[Snapshot]) -> Vec<Modification> {
    let mut res = vec![];
    for (field, items) in snapshot {
        let items = items
            .iter()
            .map(|x| (x.object_id.clone(), x.content_hash.clone()));
        find_modifications(&mut res, structure, field, items);
    }
    res
}

/// Row counts are changed without a change of the content hash. Returns None if they are the same.
fn merge_row_counts(structure: &Value, tables: &[SnapshotItem]) -> Option<Value> {
    let counts: HashMap<&str, &Value> = tables
        .iter()
        .filter(|x| !x.row_count.is_null())
        .map(|x| (x.object_id.as_str(), &x.row_count))
        .collect();
    let new_count = |table: &Value| {
        let count = *counts.get(table["objectId"].as_str()?)?;
        (table["tableRowCount"] != *count).then(|| count.clone())
    };
    if !objects(structure, "tables")
        .iter()
        .any(|x| new_count(x).is_some())
    {
        return None;
    }
    let mut res = structure.clone();
    for table in res["tables"].as_array_mut()? {
        if let Some(count) = new_count(table) {
            table["tableRowCount"] = count;
        }
    }
    Some(res)
}

type RowGroups<'a> = HashMap<&'a str, Vec<&'a Value>>;

fn group_by<'a>(rows: &'a [Value], key: &str) -> RowGroups<'a> {
    let mut res = RowGroups::new();
    for row in rows {
        res.entry(row[key].as_str().unwrap_or_default())
            .or_default()
            .push(row);
    }
    res
}

fn rows_of<'a>(groups: &'a RowGroups<'a>, name: &Value) -> &'a [&'a Value] {
    groups
        .get(name.as_str().unwrap_or_default())
        .map_or(&[], Vec::as_slice)
}

/// Groups are in the order of their first rows.
fn distinct_groups<'a>(rows: &[&'a Value], key: &str) -> Vec<Vec<&'a Value>> {
    let mut positions = HashMap::new();
    let mut res: Vec<Vec<&Value>> = vec![];
    for row in rows {
        let position = *positions.entry(row[key].as_str()).or_insert(res.len());
        if position == res.len() {
            res.push(vec![]);
        }
        res[position].push(row);
    }
    res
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

fn remove(item: &mut Value, key: &str) {
    if let Some(item) = item.as_object_mut() {
        item.shift_remove(key);
    }
}

fn quote_name(name: &Value) -> String {
    Mysql.quote_identifier(&js_to_string(name))
}

fn primary_key_info(rows: &[&Value]) -> Option<Value> {
    let first = rows.first()?;
    Some(json!({
        "constraintName": first["constraintName"],
        "pureName": first["pureName"],
        "constraintType": "primaryKey",
        "columns": pick_all(rows, &["columnName"]),
    }))
}

fn foreign_key_info(rows: &[&Value]) -> Value {
    let first = rows[0];
    json!({
        "constraintName": first["constraintName"],
        "constraintType": "foreignKey",
        "pureName": first["pureName"],
        "refTableName": first["refTableName"],
        "updateAction": first["updateAction"],
        "deleteAction": first["deleteAction"],
        "columns": pick_all(rows, &["columnName", "refColumnName"]),
    })
}

fn routine_info(routine: &Value, routine_type: &str, parameters: &[&Value]) -> Value {
    let is_function = routine_type == "FUNCTION";
    let parameter_list: Vec<String> = parameters
        .iter()
        .filter(|x| !is_function || x["parameterMode"] != "RETURN")
        .map(|x| {
            let mut res = String::new();
            if is_truthy(&x["parameterMode"]) {
                res += &js_to_string(&x["parameterMode"]);
                res += " ";
            }
            res += &js_to_string(&x["parameterName"]);
            if is_truthy(&x["dataType"]) {
                res += " ";
                res += &js_to_string(&x["dataType"]).to_uppercase();
            }
            res
        })
        .collect();
    let parameter_list = parameter_list.join(", ");
    let name = quote_name(&routine["pureName"]);
    let definition = js_to_string(&routine["routineDefinition"]);
    let create_sql = if is_function {
        let return_type = js_to_string(&routine["returnDataType"]);
        let deterministic = match routine["isDeterministic"] == "YES" {
            true => "DETERMINISTIC",
            false => "NOT DETERMINISTIC",
        };
        format!("CREATE FUNCTION {name}({parameter_list})\nRETURNS {return_type} {deterministic}\n{definition}")
    } else {
        format!("DELIMITER //\n\nCREATE PROCEDURE {name}({parameter_list})\n{definition}\n\nDELIMITER ;\n")
    };

    let mut res = routine.clone();
    remove(&mut res, "objectType");
    res["createSql"] = json!(create_sql);
    res["objectId"] = routine["pureName"].clone();
    res["contentHash"] = routine["modifyDate"].clone();
    if !parameters.is_empty() {
        res["parameters"] = json!(parameters);
    }
    res
}

/// SRS_ID column exists since MySQL 8.0.3, it is not in MariaDB
fn supports_srid(version: &Value) -> bool {
    let Some(text) = version["versionText"].as_str().filter(|x| !x.is_empty()) else {
        return true;
    };
    text.strip_prefix("MySQL ")
        .and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|x| x.parse::<u32>().ok())
        .is_some_and(|x| x >= 8)
}

/// JS: !isNaN(value) && !isNaN(parseFloat(value))
fn is_js_number(value: &str) -> bool {
    let value = value.trim();
    for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
        let has_prefix = value
            .get(..2)
            .is_some_and(|x| x.eq_ignore_ascii_case(prefix));
        if has_prefix {
            let digits = &value[2..];
            return !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix));
        }
    }
    let is_infinity = matches!(value, "Infinity" | "+Infinity" | "-Infinity");
    let has_number_chars = value
        .bytes()
        .all(|c| matches!(c, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'));
    is_infinity || has_number_chars && value.parse::<f64>().is_ok()
}

struct ColumnConverter {
    /// MariaDB reports default values as SQL expressions
    quote_default_values: bool,
    integer_with_length: Regex,
    on_update: Regex,
    generated: Regex,
    options: Regex,
    unescaped_quote: Regex,
    escaped_char: Regex,
}

impl ColumnConverter {
    fn new(quote_default_values: bool) -> ColumnConverter {
        let regex = |pattern: &str| Regex::new(pattern).expect("valid pattern");
        ColumnConverter {
            quote_default_values,
            integer_with_length: regex(r"int\([0-9]+\)"),
            on_update: regex(r"(?i)(?:^|\s)on update\s+(.+)$"),
            generated: regex(r"(?i)(?:^|\s)(virtual|stored|persistent) generated(?:\s|$)"),
            options: regex(r"(?i)^(enum|set)\((.+)\)"),
            unescaped_quote: regex(r"(^|[^\\])'"),
            escaped_char: regex(r"\\(['\\])"),
        }
    }

    fn default_value(&self, value: &Value, extra: &str) -> Value {
        let Some(text) = value.as_str().filter(|_| self.quote_default_values) else {
            return value.clone();
        };
        // MySQL reports expression defaults as SQL rather than string literals.
        if has_word(extra, "DEFAULT_GENERATED") {
            return json!(format!("({text})"));
        }
        if is_js_number(text) || text.starts_with("CURRENT_") {
            return value.clone();
        }
        if text.eq_ignore_ascii_case("NULL") {
            return json!("NULL");
        }
        json!(Mysql.quote_string(text))
    }

    /// Port of getGeneratedColumnInfo, returns expression and whether it is stored
    fn generated_info(&self, extra: &str, expression: &Value) -> Option<(String, bool)> {
        let kind = self.generated.captures(extra)?.get(1)?;
        let expression = expression.as_str().filter(|x| !x.trim().is_empty())?;
        // MySQL 8 returns quotes in GENERATION_EXPRESSION escaped (eg. concat(`a`,_utf8mb4\'x\'))
        let is_escaped = expression.contains("\\'") && !self.unescaped_quote.is_match(expression);
        let expression = match is_escaped {
            true => self.escaped_char.replace_all(expression, "$1").into_owned(),
            false => expression.to_string(),
        };
        Some((expression, !kind.as_str().eq_ignore_ascii_case("virtual")))
    }

    /// Port of getColumnInfo
    fn convert(&self, row: &Value, table_collation: Option<&str>, srid: Option<&Value>) -> Value {
        let extra = row["extra"].as_str().unwrap_or_default();
        let column_type = row["columnType"].as_str().unwrap_or_default();
        let data_type = row["dataType"].as_str().unwrap_or_default();
        let data_type_lower = data_type.to_lowercase();
        let type_words = || column_type.split(' ').filter(|x| !x.is_empty());
        let has_type_word = |word: &str| type_words().any(|x| x.trim().eq_ignore_ascii_case(word));
        let is_type = |parts: [&str; 2]| parts.iter().any(|x| data_type_lower.contains(x));
        let (length, precision, scale) = (
            &row["charMaxLength"],
            &row["numericPrecision"],
            &row["numericScale"],
        );

        let mut options = None;
        let mut can_select_multiple = None;
        let full_type = if TYPES_WITH_FULL_COLUMN_TYPE.contains(&data_type_lower.as_str()) {
            // unsigned and zerofill are stored in separate properties
            type_words()
                .filter(|x| !["unsigned", "zerofill"].contains(&x.to_lowercase().as_str()))
                .collect::<Vec<_>>()
                .join(" ")
        } else if is_truthy(length) && is_type(["char", "binary"]) {
            format!("{data_type}({})", js_to_string(length))
        } else if is_truthy(precision) && is_truthy(scale) && is_type(["numeric", "decimal"]) {
            format!(
                "{data_type}({},{})",
                js_to_string(precision),
                js_to_string(scale)
            )
        } else if let Some(parts) = self.options.captures(column_type) {
            options = Some(parts[2].split(',').map(strip_quotes).collect());
            can_select_multiple = Some(json!(&parts[1] == "set"));
            column_type.to_string()
        } else {
            data_type.to_string()
        };

        let collation = row["collation"]
            .as_str()
            .filter(|x| !x.is_empty() && Some(*x) != table_collation);
        let character_set = collation
            .and(row["characterSet"].as_str())
            .filter(|x| !x.is_empty());
        let on_update = self
            .on_update
            .captures(extra)
            .and_then(|x| Some(json!(x.get(1)?.as_str().trim())));
        let generated = self.generated_info(extra, &row["generationExpression"]);

        object([
            (
                "notNull",
                Some(json!(!matches!(
                    row["isNullable"].as_str(),
                    Some(x) if !x.is_empty() && x != "NO" && x != "no"
                ))),
            ),
            (
                "autoIncrement",
                Some(json!(extra.to_lowercase().contains("auto_increment"))),
            ),
            ("columnName", Some(row["columnName"].clone())),
            ("columnComment", Some(row["columnComment"].clone())),
            ("dataType", Some(json!(full_type))),
            (
                "defaultValue",
                Some(self.default_value(&row["defaultValue"], extra)),
            ),
            ("onUpdateExpression", on_update),
            ("isUnsigned", Some(json!(has_type_word("unsigned")))),
            ("isZerofill", Some(json!(has_type_word("zerofill")))),
            ("characterSet", character_set.map(|x| json!(x))),
            ("collation", collation.map(|x| json!(x))),
            (
                "generationExpression",
                generated.as_ref().map(|x| json!(x.0)),
            ),
            ("isStoredGenerated", generated.as_ref().map(|x| json!(x.1))),
            (
                "isInvisible",
                has_word(extra, "invisible").then(|| json!(true)),
            ),
            ("srid", srid.filter(|x| !x.is_null()).cloned()),
            ("options", options),
            ("canSelectMultipleOptions", can_select_multiple),
        ])
    }
}

fn has_word(text: &str, word: &str) -> bool {
    text.split_whitespace()
        .any(|x| x.eq_ignore_ascii_case(word))
}

/// JS: option.substring(1, option.length - 1)
fn strip_quotes(option: &str) -> Value {
    let mut chars = option.chars();
    if chars.next().is_none() || chars.next_back().is_none() {
        return json!(option);
    }
    json!(chars.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_values() {
        let converter = ColumnConverter::new(true);
        let convert = |value: &str, extra: &str| {
            let res = converter.default_value(&json!(value), extra);
            res.as_str().unwrap().to_string()
        };
        assert_eq!(convert("1.50", ""), "1.50");
        assert_eq!(convert("0x1F", ""), "0x1F");
        assert_eq!(convert("", ""), "''");
        assert_eq!(convert("nan", ""), "'nan'");
        assert_eq!(convert("null", ""), "NULL");
        assert_eq!(convert("it's \\", ""), "'it\\'s \\\\'");
        assert_eq!(
            convert("CURRENT_TIMESTAMP", "DEFAULT_GENERATED"),
            "(CURRENT_TIMESTAMP)"
        );
        assert_eq!(converter.default_value(&Value::Null, ""), Value::Null);
    }

    #[test]
    fn srid_support() {
        let supports = |text: &str| supports_srid(&json!({ "versionText": text }));
        assert!(supports("MySQL 8.0.46"));
        assert!(supports("MySQL 10.1"));
        assert!(supports(""));
        assert!(!supports("MySQL 5.7.40"));
        assert!(!supports("MariaDB 10.11.14"));
    }
}
