//! Port of the used parts of DatabaseAnalyser from dbgate-tools, shared by analysers of all databases.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::sqltree::is_truthy;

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

/// Catalog queries are shared with JS drivers, so that both implementations cannot diverge.
macro_rules! sql_template {
    ($plugin:literal, $name:literal) => {
        $crate::structure::extract_template(include_str!(concat!(
            "../../../../plugins/",
            $plugin,
            "/src/backend/sql/",
            $name,
            ".js"
        )))
    };
}
pub(crate) use sql_template;

/// JS files with queries contain only `module.exports = ` and a template string without expressions.
pub fn extract_template(source: &'static str) -> Cow<'static, str> {
    let start = source.find('`').map_or(0, |x| x + 1);
    let end = source.rfind('`').unwrap_or(source.len());
    let template = &source[start..end];
    if template.contains("\\`") {
        return Cow::Owned(template.replace("\\`", "`"));
    }
    Cow::Borrowed(template)
}

/// Database name can contain a schema, when separate schemas are used: `database::schema`.
pub fn split_composite_name(name: &str) -> (&str, Option<&str>) {
    match name.split_once("::") {
        Some((database, schema)) => (database, Some(schema)),
        None => (name, None),
    }
}

pub struct Modification {
    pub field: &'static str,
    pub action: &'static str,
    pub object_id: String,
}

/// IDs of objects which should be loaded, None when objects are not filtered.
pub fn requested_ids<'a>(
    modifications: Option<&'a [Modification]>,
    type_fields: &[&str],
) -> Option<Vec<&'a str>> {
    if type_fields.is_empty() {
        return None;
    }
    let ids = modifications?
        .iter()
        .filter(|x| type_fields.contains(&x.field) && x.action != "remove")
        .map(|x| x.object_id.as_str())
        .collect();
    Some(ids)
}

/// Compares current objects (ID and content hash) with the known structure.
pub fn find_modifications(
    res: &mut Vec<Modification>,
    structure: &Value,
    field: &'static str,
    items: impl IntoIterator<Item = (String, Option<String>)>,
) {
    let originals = objects_by_id(structure, field);
    let mut existing_ids = HashSet::new();
    for (object_id, hash) in items {
        let original = originals.get(object_id.as_str());
        existing_ids.insert(object_id.clone());
        let is_same_hash = hash
            .as_deref()
            .is_some_and(|x| !x.is_empty() && original.is_some_and(|y| y["contentHash"] == x));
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
            .filter(|x| !existing_ids.contains(*x))
            .map(|x| Modification {
                field,
                action: "remove",
                object_id: x.to_string(),
            }),
    );
}

/// Row counts are changed without a change of the content hash. Returns None if they are the same.
pub fn merge_row_counts(structure: &Value, counts: &HashMap<String, &Value>) -> Option<Value> {
    let new_count = |table: &Value| {
        let count = *counts.get(&object_id(table)?)?;
        (table["tableRowCount"] != *count).then(|| count.clone())
    };
    let has_changed = |x: &Value| new_count(x).is_some();
    if !objects(structure, "tables").iter().any(has_changed) {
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

/// Port of mergeAnalyseResult
pub fn merge_result(
    structure: &Value,
    modifications: &[Modification],
    mut analysed: Value,
) -> Value {
    let mut res = Map::new();
    for field in STRUCTURE_FIELDS {
        let new_items = match analysed[field].take() {
            Value::Array(items) => items,
            _ => vec![],
        };
        let new_ids: Vec<String> = new_items.iter().filter_map(object_id).collect();
        let replaced: HashSet<&str> = modifications
            .iter()
            .filter(|x| x.field == field && x.action == "remove")
            .map(|x| x.object_id.as_str())
            .chain(new_ids.iter().map(String::as_str))
            .collect();
        let originals = objects_by_id(structure, field);
        let kept = objects(structure, field)
            .iter()
            .filter(|x| !object_id(x).is_some_and(|id| replaced.contains(id.as_str())))
            .cloned();

        let mut items: Vec<Value> = kept.chain(new_items.iter().cloned()).collect();
        items.sort_by(|a, b| a["pureName"].as_str().cmp(&b["pureName"].as_str()));

        // merge missing data from the old structure
        for item in &mut items {
            let original = object_id(item).and_then(|id| originals.get(&id));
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

pub fn objects<'a>(structure: &'a Value, field: &str) -> &'a [Value] {
    structure[field].as_array().map_or(&[], Vec::as_slice)
}

/// ID is a number in some databases.
pub fn object_id(item: &Value) -> Option<String> {
    match &item["objectId"] {
        Value::String(x) => Some(x.clone()),
        Value::Number(x) => Some(x.to_string()),
        _ => None,
    }
}

fn objects_by_id<'a>(structure: &'a Value, field: &str) -> HashMap<String, &'a Value> {
    objects(structure, field)
        .iter()
        // the first object is used when IDs are not unique
        .rev()
        .filter_map(|x| Some((object_id(x)?, x)))
        .collect()
}

/// Creates JSON object, None is the same as undefined in JS.
pub fn object<const N: usize>(items: [(&str, Option<Value>); N]) -> Value {
    Value::Object(
        items
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_string(), value?)))
            .collect(),
    )
}

pub fn add_engine_field(structure: &mut Value, engine: &str) {
    for field in STRUCTURE_FIELDS {
        if let Some(Value::Array(items)) = structure.get_mut(field) {
            for item in items {
                item["engine"] = json!(engine);
            }
        }
    }
    structure["engine"] = json!(engine);
}
