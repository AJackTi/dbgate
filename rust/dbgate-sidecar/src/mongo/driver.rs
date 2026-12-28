//! Port of dbgate-plugin-mongo. Commands are created by the parent process with the BSON library of the JS driver,
//! see plugins/dbgate-plugin-mongo/src/backend/sidecarRequests.js

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};

use super::bson::{elements, get, kind, take_document, Document, Element, InvalidBson};
use super::client::{Client, Reply};
use super::to_json::{write_document, Format};
use super::url::Options;
use crate::copy::json::{get_property, normalize, Fields};
use crate::db::{ConnectFailure, DbError, Driver, Feedback, JsonResult, ResultHandler, Row};
use crate::ipc;
use crate::rows::write_json_string;
use crate::sqltree::Dialect;
use crate::structure::{add_engine_field, object};

pub const ENGINE: &str = "mongo@dbgate-plugin-mongo";

/// Commands sent at once when loading statistics of collections, all replies must fit into buffers of the socket
const PIPELINE_SIZE: usize = 20;
/// Statistics of more collections are loaded with more connections
const COLLECTIONS_PER_CONNECTION: usize = 25;
const MAX_CONNECTIONS: usize = 4;

pub struct MongoDriver {
    options: Options,
    /// None after the connection was closed, the next command opens a new one like in the JS driver
    client: Option<Client>,
}

fn not_supported() -> DbError {
    DbError::from_text("DBGM-00000 SQL is not supported by MongoDB")
}

fn invalid_command() -> DbError {
    DbError::from_text("DBGM-00000 Invalid command for the Rust sidecar")
}

fn invalid_document(_: InvalidBson) -> DbError {
    DbError::from_text("corrupt bson message")
}

fn decode(value: &Value) -> Result<Vec<u8>, DbError> {
    let data = STANDARD
        .decode(value.as_str().unwrap_or_default())
        .map_err(|_| invalid_command())?;
    match take_document(&data) {
        Ok(document) if document.len() == data.len() => Ok(data),
        _ => Err(invalid_command()),
    }
}

/// Converted document
struct JsonRow(Vec<u8>);

impl Row for JsonRow {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }
}

/// Values are undefined when they are missing.
#[derive(Default)]
struct CollectionStats {
    count: Option<Value>,
    size: Option<Value>,
}

type DocumentHandler<'a> = &'a mut dyn FnMut(&[u8]) -> Result<(), DbError>;

/// Reads all documents of a cursor. The next batch is requested before the previous one is processed.
fn read_cursor(
    client: &mut Client,
    database: &str,
    command: Document,
    handler: DocumentHandler,
) -> Result<(), DbError> {
    let mut reply = client.command(database, command)?;
    loop {
        let cursor = reply
            .get("cursor")
            .and_then(|x| x.as_document())
            .ok_or_else(invalid_command)?;
        let id = get(cursor, "id").and_then(|x| x.as_i64()).unwrap_or(0);
        let namespace = get(cursor, "ns").and_then(|x| x.as_str()).unwrap_or("");
        let collection = namespace.split_once('.').map_or("", |x| x.1);
        let batch = get(cursor, "firstBatch")
            .or_else(|| get(cursor, "nextBatch"))
            .and_then(|x| x.as_document())
            .ok_or_else(invalid_command)?;
        if id != 0 {
            let command = Document::new().long("getMore", id);
            client.send(database, command.string("collection", collection))?;
        }
        let res = elements(batch).try_for_each(|x| handler(x.map_err(invalid_document)?.value));
        if id == 0 {
            return res;
        }
        let next = client.receive();
        if res.is_err() {
            let ids = Document::new().long("0", id).finish();
            let command = Document::new().string("killCursors", collection);
            client.command(database, command.raw(kind::ARRAY, "cursors", &ids))?;
            return res;
        }
        reply = next?;
    }
}

fn to_json(out: &mut Vec<u8>, document: &[u8], format: Format) -> Result<(), DbError> {
    write_document(out, document, format).map_err(|x| DbError::from_text(&x))
}

fn to_value(document: &[u8]) -> Result<Value, DbError> {
    let mut text = vec![];
    to_json(&mut text, document, Format::Stringify)?;
    serde_json::from_slice(&text).map_err(|x| DbError::from_text(&x.to_string()))
}

/// Columns of a group are in the property `_id`, they are moved to the row.
fn flatten_group(out: &mut Vec<u8>, row: &[u8], fields: &mut Fields) {
    let mut merged = vec![b'{'];
    let mut add = |item: &[&[u8]]| {
        if merged.len() > 1 {
            merged.push(b',');
        }
        item.iter().for_each(|x| merged.extend_from_slice(x));
    };
    fields.read(row);
    let id = fields.get(row, b"\"_id\"", 0);
    if let Some(id @ [b'{', .., b'}']) = id {
        let columns = &id[1..id.len() - 1];
        if !columns.is_empty() {
            add(&[columns]);
        }
    }
    for (key, value) in fields.iter(row).filter(|x| x.0 != b"\"_id\"") {
        add(&[key, b":", value]);
    }
    merged.push(b'}');
    // properties with the same name are replaced
    normalize(out, &merged).expect("it was created from valid JSON");
}

impl MongoDriver {
    pub fn open(connection: &Value) -> Result<MongoDriver, ConnectFailure> {
        let options = Options::new(connection).map_err(ConnectFailure::Unsupported)?;
        let client = Client::connect(&options)?;
        Ok(MongoDriver {
            options,
            client: Some(client),
        })
    }

    pub fn max_document_size(&self) -> usize {
        self.client.as_ref().map_or(0, |x| x.max_document_size)
    }

    /// Connection which has failed is not used any more.
    pub fn run<T>(
        &mut self,
        action: impl FnOnce(&mut Client, &str) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        if self.client.is_none() {
            let client = Client::connect(&self.options).map_err(|err| match err {
                ConnectFailure::Error(err) => err,
                ConnectFailure::Unsupported(reason) => DbError::Connection(reason),
            })?;
            self.client = Some(client);
        }
        let client = self.client.as_mut().expect("it was just opened");
        let res = action(client, &self.options.database);
        if matches!(res, Err(DbError::Connection(_))) {
            self.client = None;
        }
        res
    }

    /// Reads are repeated once with a new connection, like in the JS driver.
    fn read_again<T>(
        &mut self,
        mut action: impl FnMut(&mut Client, &str) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        match self.run(&mut action) {
            Err(DbError::Connection(_)) => self.run(&mut action),
            res => res,
        }
    }

    fn list_collections(&mut self) -> Result<Vec<(String, String)>, DbError> {
        self.read_again(|client, database| {
            let command = Document::new()
                .int("listCollections", 1)
                .document("filter", Document::new())
                .document("cursor", Document::new())
                .bool("nameOnly", false);
            let mut items = vec![];
            read_cursor(client, database, command, &mut |document| {
                let text = |name: &str| {
                    let element = get(document, name);
                    element
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                items.push((text("type"), text("name")));
                Ok(())
            })?;
            Ok(items)
        })
    }

    /// Scripts use collections as properties of a JS object. Returns the error message for a missing one.
    fn find_missing_collection(&mut self, request: &str) -> Result<Option<String>, DbError> {
        let request: Value = serde_json::from_str(request).map_err(|_| invalid_command())?;
        let Some(name) = request["mustExist"].as_str() else {
            return Ok(None);
        };
        let collections = self.list_collections()?;
        if collections.iter().any(|x| x.1 == name) {
            return Ok(None);
        }
        let prefix = format!("{name}.");
        Ok(Some(
            if collections.iter().any(|x| x.1.starts_with(&prefix)) {
                format!("db.{name}.find is not a function")
            } else {
                "Cannot read properties of undefined (reading 'find')".to_string()
            },
        ))
    }

    fn read_rows(&mut self, command: &[u8]) -> Result<(Vec<u8>, Vec<usize>), DbError> {
        self.read_again(|client, database| {
            let mut data = vec![];
            let mut ends = vec![];
            let command = Document::new().append(command);
            read_cursor(client, database, command, &mut |document| {
                to_json(&mut data, document, Format::Extended)?;
                ends.push(data.len());
                Ok(())
            })?;
            Ok((data, ends))
        })
    }

    fn request(&mut self, request: &Value) -> Result<Vec<u8>, DbError> {
        let kind = request["kind"].as_str().unwrap_or_default();
        if kind == "update" {
            return self.update(request).map(String::into_bytes);
        }
        let (data, ends) = self.read_rows(&decode(&request["command"])?)?;
        let mut start = 0;
        let mut rows = ends.iter().map(|end| {
            let row = &data[start..*end];
            start = *end;
            row
        });
        if kind == "count" {
            let count = rows.next().and_then(|x| get_property(x, "n"));
            return Ok([b"{\"count\":", count.unwrap_or(b"0"), b"}"].concat());
        }
        let mut res = Vec::with_capacity(data.len() + ends.len() + 32);
        let mut fields = Fields::default();
        match kind {
            "find" | "aggregate" => {
                res.extend_from_slice(b"{\"rows\":[");
                for (index, row) in rows.enumerate() {
                    if index > 0 {
                        res.push(b',');
                    }
                    if kind == "find" {
                        res.extend_from_slice(row);
                    } else {
                        flatten_group(&mut res, row, &mut fields);
                    }
                }
                res.extend_from_slice(b"]}");
            }
            "fieldValues" => {
                let mut used = std::collections::HashSet::new();
                res.push(b'[');
                for row in rows {
                    let value = match get_property(row, "_id") {
                        Some([b'{' | b'[', ..]) => b"null",
                        value => value.unwrap_or(b"null"),
                    };
                    if used.insert(value) {
                        if res.len() > 1 {
                            res.push(b',');
                        }
                        res.extend_from_slice(b"{\"value\":");
                        res.extend_from_slice(value);
                        res.push(b'}');
                    }
                }
                res.push(b']');
            }
            _ => return Err(invalid_command()),
        }
        Ok(res)
    }

    /// Changes are not repeated after a failure of the connection.
    fn update(&mut self, request: &Value) -> Result<String, DbError> {
        // the server could close the connection since the last request
        if !self.client.as_mut().is_some_and(Client::is_alive) {
            self.client = None;
        }
        let mut results = json!({ "inserted": [], "updated": [], "deleted": [], "replaced": [] });
        for change in request["changes"].as_array().into_iter().flatten() {
            let command = decode(&change["command"])?;
            let result = change["result"].as_str().unwrap_or_default();
            let command = Document::new().append(&command);
            if result != "replaced" {
                self.run(|client, database| client.command(database, command))?;
            } else if !self.replace(change, command)? {
                continue;
            }
            // the driver doesn't return ID in the property used by DbGate
            if let Some(results) = results[result].as_array_mut() {
                results.push(Value::Null);
            }
        }
        Ok(results.to_string())
    }

    /// Replaces the found document except of its ID. Returns false if there is no such document.
    fn replace(&mut self, change: &Value, find: Document) -> Result<bool, DbError> {
        let reply = self.run(|client, database| client.command(database, find))?;
        let Some(id) = first_document(&reply).and_then(|x| get(x, "_id")) else {
            return Ok(false);
        };
        let replacement = Document::new()
            .element("_id", &id)
            .append(&decode(&change["document"])?);
        let update = Document::new()
            .raw(kind::DOCUMENT, "q", &decode(&change["condition"])?)
            .document("u", replacement);
        let command = Document::new()
            .string("update", change["collection"].as_str().unwrap_or_default())
            .array("updates", [update])
            .bool("ordered", true);
        self.run(|client, database| client.command(database, command))?;
        Ok(true)
    }

    /// Counts and sizes, None when they are not available for all collections
    fn collection_stats(
        &mut self,
        names: &[&str],
    ) -> Result<Option<Vec<CollectionStats>>, DbError> {
        let options = self.options.clone();
        self.read_again(|client, database| {
            // the server executes commands of one connection one after another
            let count = names.len().div_ceil(COLLECTIONS_PER_CONNECTION);
            let size = names.len().div_ceil(count.clamp(1, MAX_CONNECTIONS)).max(1);
            let mut parts = names.chunks(size);
            let first = parts.next().unwrap_or_default();
            std::thread::scope(|scope| {
                let others: Vec<_> = parts
                    .map(|names| {
                        let options = &options;
                        let load = move || {
                            let mut client = Client::connect(options).ok()?;
                            load_stats(&mut client, database, names).ok()
                        };
                        (names, scope.spawn(load))
                    })
                    .collect();
                let mut res = load_stats(client, database, first)?;
                for (names, thread) in others {
                    let stats = match thread.join() {
                        Ok(Some(stats)) => stats,
                        // it couldn't use its own connection
                        _ => load_stats(client, database, names)?,
                    };
                    res = res.zip(stats).map(|(mut res, stats)| {
                        res.extend(stats);
                        res
                    });
                }
                Ok(res)
            })
        })
    }
}

fn load_stats(
    client: &mut Client,
    database: &str,
    names: &[&str],
) -> Result<Option<Vec<CollectionStats>>, DbError> {
    let mut res = Vec::with_capacity(names.len());
    let mut is_complete = true;
    for names in names.chunks(PIPELINE_SIZE) {
        for name in names {
            let stats = Document::new()
                .document("count", Document::new())
                .document("storageStats", Document::new());
            let command = Document::new()
                .string("aggregate", name)
                .array("pipeline", [Document::new().document("$collStats", stats)])
                .document("cursor", Document::new());
            client.send(database, command)?;
        }
        for _ in names {
            let reply = match client.receive() {
                Ok(reply) => reply,
                Err(DbError::Db(_)) => {
                    is_complete = false;
                    continue;
                }
                Err(err) => return Err(err),
            };
            let Some(stats) = first_document(&reply) else {
                is_complete = false;
                continue;
            };
            let storage = get(stats, "storageStats").and_then(|x| x.as_document());
            res.push(CollectionStats {
                count: get(stats, "count").map(element_value).transpose()?,
                size: storage
                    .and_then(|x| get(x, "size"))
                    .map(element_value)
                    .transpose()?,
            });
        }
        if !is_complete {
            return Ok(None);
        }
    }
    Ok(Some(res))
}

fn element_value(element: Element) -> Result<Value, DbError> {
    let mut document = to_value(&Document::new().element("value", &element).finish())?;
    Ok(document["value"].take())
}

fn first_document(reply: &Reply) -> Option<&[u8]> {
    let cursor = reply.get("cursor")?.as_document()?;
    let batch = get(cursor, "firstBatch")?.as_document()?;
    elements(batch).next()?.ok()?.as_document()
}

fn collection_info(name: &str, stats: CollectionStats) -> Value {
    let key = || Some(json!([{ "columnName": "_id" }]));
    object([
        ("pureName", Some(json!(name))),
        ("tableRowCount", stats.count),
        ("sizeBytes", stats.size),
        ("uniqueKey", key()),
        ("partitionKey", key()),
        ("clusterKey", key()),
    ])
}

impl Driver for MongoDriver {
    fn engine(&self) -> &'static str {
        ENGINE
    }

    /// Never used, SQL is not created for this database.
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &[]
    }

    fn begin_transaction_sql(&self) -> &'static str {
        ""
    }

    fn isolation_level_sql(&self, _level: &str) -> String {
        String::new()
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        if !self.client.as_mut().is_none_or(Client::is_alive) {
            self.client = None;
        }
        Ok(())
    }

    fn execute(&mut self, _sql: &str) -> Result<(), DbError> {
        Err(not_supported())
    }

    fn query(&mut self, _sql: &str, _timeout_ms: Option<i64>) -> Result<JsonResult, DbError> {
        Err(not_supported())
    }

    /// `sql` is a request created by the parent process, scripts are never sent here.
    fn stream(
        &mut self,
        sql: &str,
        _statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError> {
        if let Some(message) = self.find_missing_collection(sql)? {
            let message = format!("Error evaluating expression: {message}");
            let time = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            handler.failed(json!({ "message": message, "time": time, "severity": "error" }));
            return Err(DbError::from_text(&message));
        }
        handler.recordset(&json!({ "__isDynamicStructure": true }), false);
        let res = self.read(sql, handler);
        if let Err(err) = &res {
            handler.failed(json!({ "message": err.to_string(), "severity": "error" }));
        }
        // the connection will be opened again
        res.map_err(|err| DbError::from_text(&err.to_string()))
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        if let Some(message) = self.find_missing_collection(sql)? {
            return Err(DbError::from_text(&message));
        }
        let request: Value = serde_json::from_str(sql).map_err(|_| invalid_command())?;
        let command = decode(&request["command"])?;
        let format = match request["kind"].as_str() {
            Some("json") => Format::Row,
            _ => Format::Extended,
        };
        self.run(|client, database| {
            let command = Document::new().append(&command);
            let mut row = JsonRow(vec![]);
            read_cursor(client, database, command, &mut |document| {
                row.0.clear();
                to_json(&mut row.0, document, format)?;
                handler.row(&row);
                Ok(())
            })
        })
    }

    fn error_line(&self, _sql: &str, _err: &DbError) -> Option<u64> {
        None
    }

    fn version(&mut self) -> Result<Value, DbError> {
        let command = || Document::new().int("buildInfo", 1);
        let reply = self.read_again(|client, _| client.command("admin", command()))?;
        let mut version = to_value(reply.document())?;
        let text = version["version"].as_str().unwrap_or("undefined");
        version["versionText"] = json!(format!("MongoDB {text}"));
        Ok(version)
    }

    fn list_schemas(&mut self) -> Result<Value, DbError> {
        Ok(Value::Null)
    }

    fn analyse(
        &mut self,
        _database: &str,
        _version: &Value,
        _previous: Option<&Value>,
        _feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        let items = self.list_collections()?;
        let names = |kind: &str| -> Vec<&str> {
            let items = items.iter().filter(|x| x.0 == kind);
            items.map(|x| x.1.as_str()).collect()
        };
        let collections = names("collection");
        let stats = match self.collection_stats(&collections) {
            Ok(stats) => stats.unwrap_or_default(),
            Err(err) => {
                ipc::log(
                    "warn",
                    &format!("DBGM-00000 Error loading statistics: {err}"),
                );
                vec![]
            }
        };
        let mut stats = stats.into_iter();
        let mut infos: Vec<Value> = vec![];
        for name in collections {
            infos.push(collection_info(name, stats.next().unwrap_or_default()));
        }
        infos.extend(
            names("view")
                .iter()
                .map(|x| collection_info(x, CollectionStats::default())),
        );
        let mut res = json!({
            "tables": [],
            "collections": infos,
            "views": [],
            "matviews": [],
            "functions": [],
            "procedures": [],
            "triggers": [],
            "schedulerEvents": [],
        });
        add_engine_field(&mut res, ENGINE);
        Ok(Some(res))
    }

    fn view_expression(&self, _data_type: &str, _column: &Value) -> Option<Value> {
        None
    }

    /// Errors are a part of the result.
    fn document_request(&mut self, request: &Value) -> Vec<u8> {
        self.request(request).unwrap_or_else(|err| {
            let mut res = b"{\"errorMessage\":".to_vec();
            write_json_string(&mut res, &err.to_string());
            res.push(b'}');
            res
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups() {
        let flatten = |row: &str| {
            let mut out = vec![];
            flatten_group(&mut out, row.as_bytes(), &mut Fields::default());
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            flatten(r#"{"_id":{"a":1,"b":{"$oid":"x"}},"count":5,"a":2}"#),
            r#"{"a":2,"b":{"$oid":"x"},"count":5}"#
        );
        assert_eq!(flatten(r#"{"_id":{},"count":5}"#), r#"{"count":5}"#);
        assert_eq!(flatten(r#"{"_id":{}}"#), "{}");
    }
}
