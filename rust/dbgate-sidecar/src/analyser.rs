//! Port of the postgres Analyser and of the used parts of DatabaseAnalyser from dbgate-tools.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::ipc;
use crate::pg::client::{Client, PgError};
use crate::pg::rows::{query_text, TextRow, TextRows};
use crate::sqltree::{is_truthy, quote_identifier, quote_string};

pub const ENGINE: &str = "postgres@dbgate-plugin-postgres";

const STRUCTURE_FIELDS: [&str; 8] = [
    "tables",
    "collections",
    "views",
    "matviews",
    "functions",
    "procedures",
    "triggers",
    "schedulerEvents",
];

/// Catalog queries are shared with the JS driver, so that both implementations cannot diverge.
macro_rules! sql_template {
    ($name:literal) => {
        extract_template(include_str!(concat!(
            "../../../plugins/dbgate-plugin-postgres/src/backend/sql/",
            $name,
            ".js"
        )))
    };
}

/// JS files with queries contain only `module.exports = ` and a template string without expressions.
fn extract_template(source: &'static str) -> &'static str {
    let start = source.find('`').map_or(0, |x| x + 1);
    let end = source.rfind('`').unwrap_or(source.len());
    &source[start..end]
}

/// Database name can contain a schema, when separate schemas are used: `database::schema`.
pub fn split_composite_name(name: &str) -> (&str, Option<&str>) {
    match name.split_once("::") {
        Some((database, schema)) => (database, Some(schema)),
        None => (name, None),
    }
}

struct Modification {
    field: &'static str,
    action: &'static str,
    object_id: String,
}

pub struct Analyser<'a> {
    client: &'a mut Client,
    database: &'a str,
    is_fips: bool,
    modifications: Option<Vec<Modification>>,
    feedback: &'a mut dyn FnMut(Value),
}

impl<'a> Analyser<'a> {
    pub fn new(
        client: &'a mut Client,
        database: &'a str,
        version: &Value,
        feedback: &'a mut dyn FnMut(Value),
    ) -> Analyser<'a> {
        Analyser {
            client,
            database,
            is_fips: version["isFipsComplianceOn"] == json!(true),
            modifications: None,
            feedback,
        }
    }

    pub fn analyse_full(mut self) -> Result<Value, PgError> {
        let mut res = self.run_analysis()?;
        add_engine_field(&mut res);
        Ok(res)
    }

    /// Returns None if nothing was changed.
    pub fn analyse_incremental(mut self, structure: &Value) -> Result<Option<Value>, PgError> {
        let modifications = self.load_modifications(structure)?;
        if modifications.is_empty() {
            return Ok(None);
        }
        self.modifications = Some(modifications);
        let analysed = self.run_analysis()?;
        let mut res = self.merge_result(structure, analysed);
        add_engine_field(&mut res);
        Ok(Some(res))
    }

    /// Returns None, when no object of given types should be loaded.
    fn create_query(&self, template: &str, type_fields: &[&str]) -> Option<String> {
        let id_condition = match &self.modifications {
            Some(modifications) if !type_fields.is_empty() => {
                let ids: Vec<String> = modifications
                    .iter()
                    .filter(|x| type_fields.contains(&x.field) && x.action != "remove")
                    .map(|x| quote_string(&x.object_id))
                    .collect();
                if ids.is_empty() {
                    return None;
                }
                format!(" in ({})", ids.join(","))
            }
            _ => " is not null".to_string(),
        };
        let schema_condition = match split_composite_name(self.database).1 {
            Some(schema) => format!("= {} ", quote_string(schema)),
            None => " not in ('pg_catalog', 'pg_toast', 'information_schema') ".to_string(),
        };
        Some(
            template
                .replace("$typeAggFunc", "string_agg")
                .replace("$typeAggParam", ", '|'")
                .replace("$hashColumnAggTail", ", ',' ORDER BY a.attnum")
                .replace("$hashConstraintAggTail", ", ',' ORDER BY con.conname")
                .replace("$md5Function", if self.is_fips { "LENGTH" } else { "MD5" })
                .replace("=OBJECT_ID_CONDITION", &id_condition)
                .replace("=SCHEMA_NAME_CONDITION", &schema_condition),
        )
    }

    /// Failure of a single query doesn't stop analysis, as in the JS implementation.
    fn load(&mut self, template: &str, type_fields: &[&str]) -> Result<TextRows, PgError> {
        let Some(sql) = self.create_query(template, type_fields) else {
            return Ok(TextRows::default());
        };
        match query_text(self.client, &sql) {
            Err(PgError::Db(err)) => {
                ipc::log(
                    "error",
                    &format!("DBGM-00000 Error running analyser query: {}", err.message()),
                );
                Ok(TextRows::default())
            }
            other => other,
        }
    }

    fn load_modifications(&mut self, structure: &Value) -> Result<Vec<Modification>, PgError> {
        let mut res = vec![];
        let tables = self.load(sql_template!("tableModifications"), &[])?;
        let views = self.load(sql_template!("viewModifications"), &[])?;
        let matviews = self.load(sql_template!("matviewModifications"), &[])?;
        let routines = self.load(sql_template!("routineModifications"), &[])?;

        let mut compare = |field: &'static str, items: Vec<(TextRow, Option<String>)>| {
            let originals: HashMap<&str, &Value> = objects(structure, field)
                .iter()
                .filter_map(|x| Some((x["objectId"].as_str()?, x)))
                .collect();
            let mut existing_ids = HashSet::new();
            for (row, hash) in items {
                let object_id = object_id(field, row);
                let original = originals.get(object_id.as_str());
                existing_ids.insert(object_id.clone());
                let is_same_hash = hash.as_deref().is_some_and(|x| {
                    !x.is_empty() && original.is_some_and(|y| y["contentHash"] == x)
                });
                if !is_same_hash {
                    res.push(Modification {
                        field,
                        action: if original.is_some() { "change" } else { "add" },
                        object_id,
                    });
                }
            }
            res.extend(
                originals
                    .keys()
                    .filter(|x| !existing_ids.contains(**x))
                    .map(|x| Modification {
                        field,
                        action: "remove",
                        object_id: x.to_string(),
                    }),
            );
        };

        let table_hash = |x: TextRow| {
            Some(format!(
                "{}-{}",
                x.js_text("hash_code_columns"),
                x.js_text("hash_code_constraints")
            ))
        };
        let hash = |x: TextRow| x.text("hash_code").map(str::to_string);
        compare(
            "tables",
            tables.iter().map(|x| (x, table_hash(x))).collect(),
        );
        compare("views", views.iter().map(|x| (x, hash(x))).collect());
        compare("matviews", matviews.iter().map(|x| (x, hash(x))).collect());
        for (field, object_type) in [("procedures", "PROCEDURE"), ("functions", "FUNCTION")] {
            let rows = routines.iter().filter(|x| x.is("object_type", object_type));
            compare(field, rows.map(|x| (x, hash(x))).collect());
        }
        Ok(res)
    }

    fn merge_result(&self, structure: &Value, mut analysed: Value) -> Value {
        let mut res = Map::new();
        for field in STRUCTURE_FIELDS {
            let new_items = match analysed[field].take() {
                Value::Array(items) => items,
                _ => vec![],
            };
            let modifications = self.modifications.as_deref().unwrap_or_default();
            let replaced: HashSet<&str> = modifications
                .iter()
                .filter(|x| x.field == field && x.action == "remove")
                .map(|x| x.object_id.as_str())
                .chain(new_items.iter().filter_map(|x| x["objectId"].as_str()))
                .collect();
            let originals: HashMap<&str, &Value> = objects(structure, field)
                .iter()
                .filter_map(|x| Some((x["objectId"].as_str()?, x)))
                .collect();
            let kept = objects(structure, field)
                .iter()
                .filter(|x| {
                    !x["objectId"]
                        .as_str()
                        .is_some_and(|id| replaced.contains(id))
                })
                .cloned();

            let mut items: Vec<Value> = kept.chain(new_items.iter().cloned()).collect();
            items.sort_by(|a, b| a["pureName"].as_str().cmp(&b["pureName"].as_str()));

            // merge missing data from the old structure
            for item in &mut items {
                let original = item["objectId"].as_str().and_then(|id| originals.get(id));
                if let (Some(Value::Object(original)), Value::Object(item)) = (original, item) {
                    for (key, value) in original {
                        if !item.get(key).is_some_and(is_truthy) {
                            item.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            res.insert(field.to_string(), Value::Array(items));
        }
        Value::Object(res)
    }

    fn run_analysis(&mut self) -> Result<Value, PgError> {
        (self.feedback)(json!({ "analysingMessage": "DBGM-00241 Loading database structure" }));

        let tables = self.load(sql_template!("tableList"), &["tables"])?;
        let views = self.load(sql_template!("views"), &["views"])?;
        let columns = self.load(sql_template!("columns"), &["tables", "views"])?;
        let primary_keys = self.load(sql_template!("primaryKeys"), &["tables"])?;
        let foreign_keys = self.load(sql_template!("foreignKeys"), &["tables"])?;
        let unique_names = self.load(sql_template!("uniqueNames"), &["tables"])?;
        let routines = self.load(sql_template!("routines"), &["procedures", "functions"])?;
        let parameters = self.load(sql_template!("proceduresParameters"), &[])?;
        let indexes = self.load(sql_template!("indexes"), &["tables"])?;
        let index_columns = self.load(sql_template!("indexcols"), &["tables"])?;
        let matviews = self.load(sql_template!("matviews"), &["matviews"])?;
        let matview_columns = self.load(sql_template!("matviewColumns"), &["matviews"])?;
        let triggers = self.load(sql_template!("triggers"), &[])?;

        let has_view = |name: &str| {
            views
                .iter()
                .any(|x| x.is("pure_name", name) && x.is("schema_name", "public"))
        };
        let (has_geometry, has_geography) =
            (has_view("geometry_columns"), has_view("geography_columns"));
        let geometry_columns = match has_geometry {
            true => self.load(sql_template!("geometryColumns"), &["tables"])?,
            false => TextRows::default(),
        };
        let geography_columns = match has_geography {
            true => self.load(sql_template!("geographyColumns"), &["tables"])?,
            false => TextRows::default(),
        };

        (self.feedback)(json!({ "analysingMessage": "DBGM-00258 Finalizing DB structure" }));

        let columns_by_table = group_rows(&columns, "schema_name", "pure_name");
        let matview_columns = group_rows(&matview_columns, "schema_name", "pure_name");
        let primary_keys = group_rows(&primary_keys, "schema_name", "pure_name");
        let foreign_keys = group_rows(&foreign_keys, "table_schema", "table_name");
        let indexes = group_rows(&indexes, "schema_name", "table_name");
        let unique_names: HashSet<_> = unique_names
            .iter()
            .map(|x| x.text("constraint_name"))
            .collect();
        let index_columns: HashMap<_, _> = index_columns
            .iter()
            .map(|x| ((x.js_text("oid"), x.js_text("attnum")), x))
            .collect();
        let spatial: HashMap<_, _> = geometry_columns
            .iter()
            .map(|x| (x, "geometry"))
            .chain(geography_columns.iter().map(|x| (x, "geography")))
            .map(|(x, name)| {
                (
                    (
                        x.js_text("schema_name"),
                        x.js_text("pure_name"),
                        x.js_text("column_name"),
                    ),
                    name,
                )
            })
            .collect();

        let mut res = Map::new();

        let table_items = tables.iter().map(|table| {
            let key = (table.js_text("schema_name"), table.js_text("pure_name"));
            let table_columns: Vec<Value> = rows_of(&columns_by_table, key)
                .iter()
                .map(|x| {
                    column_info(
                        *x,
                        spatial
                            .get(&(key.0, key.1, x.js_text("column_name")))
                            .copied(),
                    )
                })
                .collect();
            let (uniques, plain_indexes): (Vec<TextRow>, Vec<TextRow>) = rows_of(&indexes, key)
                .iter()
                .partition(|x| unique_names.contains(&x.text("index_name")));
            let content_hash = match table.text("hash_code_columns") {
                None | Some("") => Value::Null,
                Some(hash) => json!(format!("{hash}-{}", table.js_text("hash_code_constraints"))),
            };
            let mut item = object([
                ("pureName", table.value("pure_name")),
                ("schemaName", table.value("schema_name")),
                ("sizeBytes", table.value("size_bytes")),
                ("objectId", Some(json!(object_id("tables", table)))),
                ("contentHash", Some(content_hash)),
                ("columns", Some(json!(table_columns))),
                (
                    "foreignKeys",
                    Some(foreign_key_infos(rows_of(&foreign_keys, key))),
                ),
                (
                    "indexes",
                    Some(
                        plain_indexes
                            .iter()
                            .map(|x| index_info(*x, &index_columns))
                            .collect(),
                    ),
                ),
                (
                    "uniques",
                    Some(
                        uniques
                            .iter()
                            .map(|x| unique_info(*x, &index_columns))
                            .collect(),
                    ),
                ),
            ]);
            if let Some(first) = rows_of(&primary_keys, key).first() {
                item["primaryKey"] = json!({
                    "constraintName": first.value("constraint_name"),
                    "schemaName": first.value("schema_name"),
                    "pureName": first.value("pure_name"),
                    "constraintType": "primaryKey",
                    "columns": rows_of(&primary_keys, key)
                        .iter()
                        .map(|x| json!({ "columnName": x.value("column_name") }))
                        .collect::<Vec<_>>(),
                });
            }
            item
        });
        res.insert("tables".into(), table_items.collect());

        let view_item = |view: TextRow, field: &str, create_sql: String, columns: &RowGroups| {
            let key = (view.js_text("schema_name"), view.js_text("pure_name"));
            let columns: Vec<Value> = rows_of(columns, key)
                .iter()
                .map(|x| column_info(*x, None))
                .collect();
            object([
                ("objectId", Some(json!(object_id(field, view)))),
                ("pureName", view.value("pure_name")),
                ("schemaName", view.value("schema_name")),
                ("contentHash", view.value("hash_code")),
                ("createSql", Some(json!(create_sql))),
                ("columns", Some(json!(columns))),
            ])
        };
        let view_items = views.iter().map(|view| {
            let create_sql = format!(
                "CREATE VIEW {}.{}\nAS\n{}",
                quote_identifier(view.js_text("schema_name")),
                quote_identifier(view.js_text("pure_name")),
                view.js_text("create_sql")
            );
            view_item(view, "views", create_sql, &columns_by_table)
        });
        res.insert("views".into(), view_items.collect());

        let matview_items = matviews.iter().map(|view| {
            let create_sql = format!(
                "CREATE MATERIALIZED VIEW \"{}\".\"{}\"\nAS\n{}",
                view.js_text("schema_name"),
                view.js_text("pure_name"),
                view.js_text("definition")
            );
            view_item(view, "matviews", create_sql, &matview_columns)
        });
        res.insert("matviews".into(), matview_items.collect());

        for (field, object_type) in [("procedures", "PROCEDURE"), ("functions", "FUNCTION")] {
            let parameters = group_rows_filtered(&parameters, "schema_name", "pure_name", |x| {
                x.is("routine_type", object_type)
            });
            let items = routines
                .iter()
                .filter(|x| x.is("object_type", object_type))
                .map(|routine| {
                    let key = (routine.js_text("schema_name"), routine.js_text("pure_name"));
                    routine_info(field, object_type, routine, parameters.get(&key))
                });
            res.insert(field.into(), items.collect());
        }

        let trigger_items = triggers.iter().map(|row| {
            let id = format!("triggers:{}", row.js_text("trigger_id"));
            object([
                ("pureName", row.value("trigger_name")),
                ("trigerName", row.value("trigger_name")),
                ("functionName", row.value("function_name")),
                ("triggerTiming", row.value("trigger_timing")),
                ("triggerLevel", row.value("trigger_level")),
                ("eventType", row.value("event_type")),
                ("schemaName", row.value("schema_name")),
                ("tableName", row.value("table_name")),
                ("createSql", row.value("definition")),
                ("contentHash", Some(json!(id))),
                ("objectId", Some(json!(id))),
            ])
        });
        res.insert("triggers".into(), trigger_items.collect());

        (self.feedback)(json!({ "analysingMessage": null }));
        Ok(Value::Object(res))
    }
}

type RowGroups<'a> = HashMap<(&'a str, &'a str), Vec<TextRow<'a>>>;

fn group_rows<'a>(rows: &'a TextRows, schema: &str, name: &str) -> RowGroups<'a> {
    group_rows_filtered(rows, schema, name, |_| true)
}

fn group_rows_filtered<'a>(
    rows: &'a TextRows,
    schema: &str,
    name: &str,
    filter: impl Fn(&TextRow) -> bool,
) -> RowGroups<'a> {
    let mut res = RowGroups::new();
    for row in rows.iter().filter(filter) {
        res.entry((row.js_text(schema), row.js_text(name)))
            .or_default()
            .push(row);
    }
    res
}

fn rows_of<'a, 'b>(groups: &'b RowGroups<'a>, key: (&'b str, &'b str)) -> &'b [TextRow<'a>] {
    groups.get(&key).map_or(&[], Vec::as_slice)
}

fn objects<'a>(structure: &'a Value, field: &str) -> &'a [Value] {
    structure[field].as_array().map_or(&[], Vec::as_slice)
}

fn object_id(field: &str, row: TextRow) -> String {
    format!(
        "{field}:{}.{}",
        row.js_text("schema_name"),
        row.js_text("pure_name")
    )
}

/// Creates JSON object, None is the same as undefined in JS.
fn object<const N: usize>(items: [(&str, Option<Value>); N]) -> Value {
    Value::Object(
        items
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_string(), value?)))
            .collect(),
    )
}

fn add_engine_field(structure: &mut Value) {
    for field in STRUCTURE_FIELDS {
        if let Some(Value::Array(items)) = structure.get_mut(field) {
            for item in items {
                item["engine"] = json!(ENGINE);
            }
        }
    }
    structure["engine"] = json!(ENGINE);
}

fn normalize_type_name(data_type: &str) -> &str {
    match data_type {
        "character varying" => "varchar",
        "timestamp without time zone" => "timestamp",
        other => other,
    }
}

fn column_info(row: TextRow, spatial_type: Option<&str>) -> Value {
    let non_zero = |name: &str| row.text(name).filter(|x| !x.is_empty() && *x != "0");
    let base_type = normalize_type_name(row.js_text("data_type"));
    let lower_type = base_type.to_lowercase();

    let mut data_type = base_type.to_string();
    if let Some(length) = non_zero("char_max_length") {
        if lower_type.contains("char") || lower_type.contains("binary") {
            data_type = format!("{base_type}({length})");
        }
    }
    if let (Some(precision), Some(scale)) =
        (non_zero("numeric_precision"), non_zero("numeric_scale"))
    {
        if lower_type.contains("numeric") || lower_type.contains("decimal") {
            data_type = format!("{base_type}({precision},{scale})");
        }
    }
    if let Some(spatial_type) = spatial_type {
        data_type = spatial_type.to_string();
    }

    let auto_increment = row
        .text("default_value")
        .is_some_and(|x| x.starts_with("nextval("));
    let not_null = matches!(row.text("is_nullable"), None | Some("" | "NO" | "no"));
    object([
        ("columnName", row.value("column_name")),
        ("dataType", Some(json!(data_type))),
        ("notNull", Some(json!(not_null))),
        (
            "defaultValue",
            if auto_increment {
                None
            } else {
                row.value("default_value")
            },
        ),
        ("autoIncrement", Some(json!(auto_increment))),
        ("postgresTableId", row.value("postgres_table_id")),
        ("postgresColumnId", row.value("postgres_column_id")),
    ])
}

/// Rows are sorted by constraint name.
fn foreign_key_infos(rows: &[TextRow]) -> Value {
    rows.chunk_by(|a, b| a.text("constraint_name") == b.text("constraint_name"))
        .map(|group| {
            let first = group[0];
            json!({
                "constraintName": first.value("constraint_name"),
                "constraintType": "foreignKey",
                "schemaName": first.value("table_schema"),
                "pureName": first.value("table_name"),
                "refSchemaName": first.value("ref_table_schema"),
                "refTableName": first.value("ref_table_name"),
                "updateAction": first.value("update_action"),
                "deleteAction": first.value("delete_action"),
                "columns": group
                    .iter()
                    .map(|x| json!({
                        "columnName": x.value("column_name"),
                        "refColumnName": x.value("ref_column_name"),
                    }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect()
}

type IndexColumns<'a> = HashMap<(&'a str, &'a str), TextRow<'a>>;

/// Expressions in an index have column number 0, they are skipped.
fn resolve_index_columns<'a>(index: TextRow<'a>, columns: &IndexColumns<'a>) -> Vec<TextRow<'a>> {
    index
        .js_text("indkey")
        .split(' ')
        .filter_map(|column| columns.get(&(index.js_text("oid"), column)).copied())
        .collect()
}

fn index_info<'a>(index: TextRow<'a>, columns: &IndexColumns<'a>) -> Value {
    let options: Vec<&str> = index.js_text("indoption").split(' ').collect();
    let columns: Vec<Value> = resolve_index_columns(index, columns)
        .iter()
        .enumerate()
        .map(|(position, column)| {
            let option: i32 = options
                .get(position)
                .and_then(|x| x.parse().ok())
                .unwrap_or(0);
            json!({ "columnName": column.value("column_name"), "isDescending": option > 0 })
        })
        .collect();
    json!({
        "constraintName": index.value("index_name"),
        "isUnique": index.value("is_unique"),
        "columns": columns,
    })
}

fn unique_info<'a>(index: TextRow<'a>, columns: &IndexColumns<'a>) -> Value {
    let columns: Vec<Value> = resolve_index_columns(index, columns)
        .iter()
        .map(|x| json!({ "columnName": x.value("column_name") }))
        .collect();
    json!({ "constraintName": index.value("index_name"), "columns": columns })
}

fn routine_info(
    field: &str,
    object_type: &str,
    routine: TextRow,
    parameters: Option<&Vec<TextRow>>,
) -> Value {
    let parameters_sql: Vec<String> = parameters
        .into_iter()
        .flatten()
        .map(|x| {
            format!(
                "{} {} {}",
                x.js_text("parameter_mode"),
                x.text("parameter_name").unwrap_or_default(),
                normalize_type_name(x.js_text("data_type")).to_uppercase()
            )
        })
        .collect();
    let returns = match object_type {
        "FUNCTION" => format!(" RETURNS {}", routine.js_text("data_type").to_uppercase()),
        _ => String::new(),
    };
    let create_sql = format!(
        "CREATE {object_type} \"{}\".\"{}\"({}){returns} LANGUAGE {}\nAS\n$$\n{}\n$$",
        routine.js_text("schema_name"),
        routine.js_text("pure_name"),
        parameters_sql.join(", "),
        routine.js_text("language"),
        routine.js_text("definition"),
    );
    let parameters = parameters.map(|rows| {
        rows.iter()
            .map(|x| {
                json!({
                    "pureName": x.value("pure_name"),
                    "parameterName": x.value("parameter_name"),
                    "dataType": x.text("data_type").map(normalize_type_name),
                    "parameterMode": x.value("parameter_mode"),
                    "schemaName": x.value("schema_name"),
                })
            })
            .collect()
    });
    object([
        ("objectId", Some(json!(object_id(field, routine)))),
        ("pureName", routine.value("pure_name")),
        ("schemaName", routine.value("schema_name")),
        ("createSql", Some(json!(create_sql))),
        ("contentHash", routine.value("hash_code")),
        ("parameters", parameters),
        (
            "returnType",
            if object_type == "FUNCTION" {
                routine.value("data_type")
            } else {
                None
            },
        ),
    ])
}
