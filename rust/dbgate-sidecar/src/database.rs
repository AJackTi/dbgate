//! Port of databaseConnectionProcess.js. Messages which are not handled here are sent by the parent
//! process to the JS implementation, see packages/api/src/utility/rustSidecar.js

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::db::{self, ConnectFailure, DbError, Driver, JsonResult};
use crate::ipc;
use crate::sqltree::{is_truthy, select_to_sql, Dialect};
use crate::structure::split_composite_name;

const ALIVE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Status {
    current: Map<String, Value>,
    counter: u64,
}

impl Status {
    fn set(&mut self, change: Value) {
        let mut status = self.current.clone();
        if let Value::Object(change) = change {
            status.extend(change);
        }
        if status == self.current {
            return;
        }
        self.counter += 1;
        self.current = status.clone();
        status.insert("counter".into(), json!(self.counter));
        ipc::send(json!({ "msgtype": "status", "status": status }));
    }

    fn set_name(&mut self, name: &str) {
        self.set(json!({ "name": name, "message": null }));
    }
}

struct DatabaseProcess {
    connection: Box<dyn Driver>,
    /// Database name, it can contain also a schema
    database: String,
    use_separate_schemas: bool,
    version: Value,
    structure: Value,
    status: Status,
}

pub fn run(messages: Receiver<Value>) {
    let mut status = Status::default();
    // requests received before the connection is opened have to wait
    let mut waiting = vec![];
    let connect_message = loop {
        match messages.recv() {
            Ok(message) if message["msgtype"] == "connect" => break message,
            Ok(message) => waiting.push(message),
            Err(_) => return,
        }
    };

    let has_structure = connect_message["structure"].is_object();
    if !has_structure {
        status.set_name("pending");
    }
    let connection_info = &connect_message["connection"];
    let mut connection = match db::open(connection_info) {
        Ok(connection) => connection,
        Err(ConnectFailure::Unsupported(reason)) => {
            ipc::send(json!({ "msgtype": "sidecarUnsupported", "reason": reason }));
            return;
        }
        Err(ConnectFailure::Error(err)) => {
            let message = err.to_string();
            status.set(json!({ "name": "error", "message": message }));
            ipc::send(json!({ "msgtype": "error", "error": message }));
            exit_after_error()
        }
    };
    let version = connection.version().unwrap_or_else(|err| {
        ipc::log(
            "error",
            &format!("DBGM-00000 Error getting DB server version: {err}"),
        );
        json!({ "version": "Unknown" })
    });
    ipc::send(json!({ "msgtype": "version", "version": version }));

    let mut process = DatabaseProcess {
        connection,
        database: connection_info["database"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        use_separate_schemas: connection_info["useSeparateSchemas"] == json!(true),
        version,
        structure: connect_message["structure"].clone(),
        status,
    };
    process.refresh(!has_structure, has_structure);
    for message in waiting {
        process.handle_message(&message);
    }

    let refresh_interval = auto_refresh_interval(&connect_message["globalSettings"]);
    let mut last_refresh = Instant::now();
    loop {
        match messages.recv_timeout(ALIVE_CHECK_INTERVAL) {
            Ok(message) => process.handle_message(&message),
            Err(RecvTimeoutError::Timeout) => {
                let res = process.connection.check_alive();
                exit_if_broken(&res);
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if refresh_interval.is_some_and(|x| last_refresh.elapsed() >= x) {
            process.refresh(false, false);
            last_refresh = Instant::now();
        }
    }
}

fn auto_refresh_interval(settings: &Value) -> Option<Duration> {
    if !is_truthy(&settings["connection.autoRefresh"]) {
        return None;
    }
    let seconds = crate::int_setting(settings, "connection.autoRefreshInterval", 30, 3, 3600);
    Some(Duration::from_secs(seconds))
}

/// The same delay as in JS, parent shows the status until this process exits.
fn exit_after_error() -> ! {
    std::thread::sleep(Duration::from_secs(1));
    std::process::exit(1);
}

/// Parent process handles exit as a closed connection.
fn exit_if_broken<T>(res: &Result<T, DbError>) {
    if let Err(DbError::Connection(message)) = res {
        ipc::log(
            "error",
            &format!("DBGM-00000 Database connection failed: {message}"),
        );
        std::process::exit(1);
    }
}

impl DatabaseProcess {
    fn refresh(&mut self, is_full: bool, force_send: bool) {
        if self.use_separate_schemas && split_composite_name(&self.database).1.is_none() {
            // structure is loaded only for a selected schema
            return;
        }
        let is_full = is_full || !self.structure.is_object();
        self.status.set_name(if is_full {
            "loadStructure"
        } else {
            "checkStructure"
        });
        let status = &mut self.status;
        let mut feedback = |feedback: Value| status.set(json!({ "feedback": feedback }));
        let previous = if is_full { None } else { Some(&self.structure) };
        let res = self
            .connection
            .analyse(&self.database, &self.version, previous, &mut feedback);
        let new_structure = res.unwrap_or_else(|err| {
            let message = err.to_string();
            ipc::log(
                "error",
                &format!("DBGM-00000 Error loading database structure: {message}"),
            );
            self.status
                .set(json!({ "name": "error", "message": message }));
            exit_after_error()
        });
        let is_changed = new_structure.is_some();
        if let Some(structure) = new_structure {
            self.structure = structure;
        }
        if is_changed || force_send {
            ipc::send(json!({ "msgtype": "structure", "structure": self.structure }));
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        ipc::send(json!({ "msgtype": "structureTime", "analysedTime": time.as_millis() as u64 }));
        self.status.set_name("ok");
    }

    fn handle_message(&mut self, message: &Value) {
        let msgid = &message["msgid"];
        let msgtype = message["msgtype"].as_str().unwrap_or_default();
        let res = match msgtype {
            "syncModel" => {
                self.refresh(message["isFullRefresh"] == json!(true), false);
                return;
            }
            "getStructure" => {
                ipc::send_response(msgid, json!({ "structure": self.structure }));
                return;
            }
            "queryData" => {
                let sql = message["sql"].as_str().unwrap_or_default();
                self.query(msgid, sql, message, false)
            }
            "sqlSelect" => match select_to_sql(&message["select"], self.connection.dialect()) {
                Ok(sql) => self.query(msgid, &sql, message, true),
                Err(err) => Err(DbError::from_text(&err)),
            },
            "loadFieldValues" => self.load_field_values(message),
            "documentRequest" => {
                let result = self.connection.document_request(&message["request"]);
                send_raw_result(msgid, &result);
                Ok(())
            }
            "schemaList" => self
                .connection
                .list_schemas()
                .map(|x| ipc::send_response(msgid, json!({ "result": x }))),
            "runScript" => {
                let statements = message["sqlItems"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice);
                let res = self
                    .connection
                    .run_script(statements, message["useTransaction"] == json!(true));
                if res.is_ok() {
                    let response = &message["response"];
                    ipc::send_response(
                        msgid,
                        if response.is_object() {
                            response.clone()
                        } else {
                            json!({})
                        },
                    );
                }
                res
            }
            other => Err(DbError::from_text(&format!(
                "DBGM-00000 Message {other} is not supported by the Rust sidecar"
            ))),
        };
        if let Err(err) = &res {
            if let Some(reason) = err.unsupported_reason().filter(|_| msgtype != "runScript") {
                // it is repeated by the JS driver
                ipc::send(
                    json!({ "msgtype": "sidecarUnsupported", "reason": reason, "msgid": msgid }),
                );
                return;
            }
            ipc::send_response(msgid, json!({ "errorMessage": err.to_string() }));
        }
        exit_if_broken(&res);
    }

    fn query(
        &mut self,
        msgid: &Value,
        sql: &str,
        message: &Value,
        include_sql: bool,
    ) -> Result<(), DbError> {
        let timeout = message["commandTimeout"].as_i64().filter(|x| *x != 0);
        let JsonResult { rows, columns } = self.connection.query(sql, timeout)?;
        // parent adds source tables to columns, it needs SQL for expressions
        let sql = if include_sql { json!(sql) } else { Value::Null };
        let mut response = format!(
            "{{\"msgtype\":\"response\",\"msgid\":{msgid},\"columns\":{columns},\"sidecarSql\":{sql},\"rows\":"
        )
        .into_bytes();
        response.extend_from_slice(&rows);
        response.push(b'}');
        ipc::send_raw(response);
        Ok(())
    }

    fn load_field_values(&mut self, message: &Value) -> Result<(), DbError> {
        let select = field_values_select(message, self.connection.as_ref());
        let sql = select_to_sql(&select, self.connection.dialect())
            .map_err(|err| DbError::from_text(&err))?;
        let res = self.connection.query(&sql, None)?;
        send_raw_result(&message["msgid"], &res.rows);
        Ok(())
    }
}

/// `result` is a JSON text.
fn send_raw_result(msgid: &Value, result: &[u8]) {
    let mut response =
        format!("{{\"msgtype\":\"response\",\"msgid\":{msgid},\"result\":").into_bytes();
    response.extend_from_slice(result);
    response.push(b'}');
    ipc::send_raw(response);
}

/// Port of driverBase.loadFieldValues
fn field_values_select(message: &Value, driver: &dyn Driver) -> Value {
    let name = json!({ "schemaName": message["schemaName"], "pureName": message["pureName"] });
    let column_name = &message["field"];
    let source_column =
        json!({ "exprType": "column", "columnName": column_name, "source": { "name": name } });
    let expression = message["dataType"]
        .as_str()
        .and_then(|x| driver.view_expression(x, &source_column))
        .unwrap_or_else(
            || json!({ "exprType": "column", "columnName": column_name, "alias": "value" }),
        );
    let mut select = json!({
        "commandType": "select",
        "distinct": true,
        "from": { "name": name },
        "columns": [expression],
        "orderBy": [{ "exprType": "column", "columnName": column_name, "direction": "ASC" }],
    });
    if driver.dialect() == Dialect::Mssql {
        select["topRecords"] = json!(100);
    } else {
        select["range"] = json!({ "offset": 0, "limit": 100 });
    }
    let conditions: Vec<Value> = message["search"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(|token| {
            json!({
                "conditionType": "like",
                "left": { "exprType": "column", "columnName": column_name },
                "right": { "exprType": "value", "value": format!("%{token}%") },
            })
        })
        .collect();
    if !conditions.is_empty() {
        select["where"] = json!({ "conditionType": "and", "conditions": conditions });
    }
    select
}
