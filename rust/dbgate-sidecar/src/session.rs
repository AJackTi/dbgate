//! Port of sessionProcess.js and of the used parts of handleQueryStream.js

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::db::{
    self, ConnectFailure, DbError, DbMessage, Driver, ResultHandler, Row, ScriptMessage,
};
use crate::ipc;
use crate::jsl::JslWriter;
use crate::sqltree::Dialect;
use crate::watchdog::Watchdog;

const ALIVE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

struct Session<'a> {
    connection: Option<Box<dyn Driver>>,
    /// Something was already executed, so the JS process cannot replace this one.
    is_used: bool,
    jsl_directory: PathBuf,
    /// Responses to `enrichColumns` requests
    replies: &'a Receiver<Value>,
}

pub fn run(messages: Receiver<Value>, replies: Receiver<Value>, watchdog: Arc<Watchdog>) {
    let mut session = Session {
        connection: None,
        is_used: false,
        jsl_directory: PathBuf::new(),
        replies: &replies,
    };
    loop {
        let message = match messages.recv_timeout(ALIVE_CHECK_INTERVAL) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(Err(err)) = session.connection.as_mut().map(|x| x.check_alive()) {
                    send_error(&err.to_string());
                    std::process::exit(1);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        watchdog.activity_started();
        let res = session.handle_message(&message);
        watchdog.activity_finished();
        if let Err(err) = res {
            if message["msgid"].is_string() {
                ipc::send_response(
                    &message["msgid"],
                    json!({ "errorMessage": err.to_string() }),
                );
            } else {
                send_error(&err.to_string());
            }
            if matches!(err, DbError::Connection(_)) && session.connection.is_some() {
                std::process::exit(1);
            }
        }
    }
}

fn send_info(info: Value) {
    ipc::send(json!({ "msgtype": "info", "info": info }));
}

fn send_error(message: &str) {
    send_info(json!({ "message": message, "severity": "error" }));
}

/// The first query is repeated by the JS process, when only its driver can load the result.
fn exit_if_replaceable(res: &Result<(), DbError>, was_used: bool) {
    let reason = res.as_ref().err().and_then(DbError::unsupported_reason);
    if let Some(reason) = reason.filter(|_| !was_used) {
        ipc::send(json!({ "msgtype": "sidecarUnsupported", "reason": reason }));
        std::process::exit(0);
    }
}

/// The client waits for the message `done` also after an error.
fn finish_control_command(res: Result<(), DbError>, command: &str) -> Result<(), DbError> {
    match res {
        Ok(()) => ipc::send(json!({ "msgtype": "done", "controlCommand": command })),
        Err(err @ DbError::Connection(_)) => return Err(err),
        Err(err) => {
            send_info(json!({ "message": err.to_string(), "severity": "error", "time": now() }));
            ipc::send(json!({ "msgtype": "done", "skipFinishedMessage": true }));
        }
    }
    Ok(())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl Session<'_> {
    fn handle_message(&mut self, message: &Value) -> Result<(), DbError> {
        let msgtype = message["msgtype"].as_str().unwrap_or_default();
        if msgtype == "connect" {
            return self.connect(message);
        }
        let Some(connection) = self.connection.as_mut() else {
            send_error("Session is not connected to the database");
            ipc::send(json!({ "msgtype": "done", "skipFinishedMessage": true }));
            return Ok(());
        };
        let was_used = std::mem::replace(&mut self.is_used, true);
        match msgtype {
            "executeQuery" => self.execute_query(message, was_used),
            "executeReader" => self.execute_reader(message, was_used),
            "executeControlCommand" => {
                let command = message["command"].as_str().unwrap_or_default();
                let res = connection.execute(match command {
                    "commitTransaction" => "COMMIT",
                    "rollbackTransaction" => "ROLLBACK",
                    "beginTransaction" => connection.begin_transaction_sql(),
                    _ => "",
                });
                finish_control_command(res, command)
            }
            "setIsolationLevel" => {
                let level = message["level"].as_str().unwrap_or_default();
                let levels = connection.isolation_levels();
                if levels.is_empty() {
                    ipc::send(json!({ "msgtype": "done", "skipFinishedMessage": true }));
                    return Ok(());
                }
                if !levels.contains(&level) {
                    send_error(&format!(
                        "Isolation level \"{level}\" is not supported by this driver. Supported levels: {}",
                        levels.join(", ")
                    ));
                    ipc::send(json!({ "msgtype": "done", "skipFinishedMessage": true }));
                    return Ok(());
                }
                finish_control_command(connection.set_isolation_level(level), "setIsolationLevel")
            }
            // saveQueryResultData, SQL was created by the parent process
            "runScript" => {
                let statements = message["sqlItems"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice);
                connection.run_script(statements, false)?;
                if !statements.is_empty() && message["autoCommit"] == json!(true) {
                    connection.execute("COMMIT")?;
                }
                ipc::send_response(&message["msgid"], message["response"].clone());
                Ok(())
            }
            other => {
                send_error(&format!(
                    "DBGM-00000 Message {other} is not supported by the Rust sidecar"
                ));
                Ok(())
            }
        }
    }

    fn connect(&mut self, message: &Value) -> Result<(), DbError> {
        self.jsl_directory = PathBuf::from(message["jslDirectory"].as_str().unwrap_or_default());
        match db::open(&message["connection"]) {
            Ok(connection) => {
                self.connection = Some(connection);
                Ok(())
            }
            Err(ConnectFailure::Error(err)) => Err(err),
            Err(ConnectFailure::Unsupported(reason)) => {
                ipc::send(json!({ "msgtype": "sidecarUnsupported", "reason": reason }));
                std::process::exit(0);
            }
        }
    }

    fn execute_query(&mut self, message: &Value, mut was_used: bool) -> Result<(), DbError> {
        let connection = self.connection.as_mut().expect("checked by the caller");
        let mut result_index = 0;
        for item in message["sqlItems"].as_array().into_iter().flatten() {
            let sql = item["text"].as_str().unwrap_or_default();
            let statements = item["statements"].as_array().map_or(&[][..], Vec::as_slice);
            let mut handler = StreamHandler {
                sql,
                engine: connection.engine(),
                jsl_directory: &self.jsl_directory,
                replies: self.replies,
                limit_rows: message["limitRows"].as_u64().filter(|x| *x > 0),
                result_index: &mut result_index,
                current: None,
                line: vec![],
                error: None,
                start_line: item["startLine"].as_u64(),
                has_reported_error: false,
                failure: None,
            };
            let res = connection.stream(sql, statements, &mut handler);
            exit_if_replaceable(&res, was_used);
            was_used = true;
            handler.close_recordset();
            if let Some(info) = handler.failure.take() {
                send_info(info);
            } else if let Some(err) = res.as_ref().err().filter(|_| !handler.has_reported_error) {
                let line = connection
                    .error_line(sql, err)
                    .and_then(|line| Some(item["startLine"].as_u64()? + line));
                let mut info = json!({
                    "message": err.to_string(),
                    "line": line,
                    "time": now(),
                    "severity": "error",
                });
                if let DbError::Db(DbMessage { fields }) = err {
                    if let Some(offset) = fields.get("offset") {
                        info["offset"] = offset.clone();
                    }
                }
                // undefined in the JS driver, others use null
                if let (None, Dialect::Clickhouse, Value::Object(info)) =
                    (line, connection.dialect(), &mut info)
                {
                    info.shift_remove("line");
                }
                send_info(info);
            }
            if let Some(error) = &handler.error {
                send_error(error);
            }
            if let Err(DbError::Connection(_)) = res {
                std::process::exit(1);
            }
            if res.is_err() || handler.error.is_some() {
                break;
            }
        }
        let mut done = json!({ "msgtype": "done" });
        if let Some(auto_commit) = message.get("autoCommit") {
            done["autoCommit"] = auto_commit.clone();
        }
        ipc::send(done);
        Ok(())
    }

    /// Stores result into a file with an ID which was created by the parent process.
    fn execute_reader(&mut self, message: &Value, was_used: bool) -> Result<(), DbError> {
        let connection = self.connection.as_mut().expect("checked by the caller");
        let file_content;
        let sql = match message["fileName"].as_str() {
            Some(file_name) => {
                file_content = std::fs::read_to_string(file_name)
                    .map_err(|e| DbError::from_text(&format!("Cannot read {file_name}: {e}")))?;
                file_content.as_str()
            }
            None => message["sql"].as_str().unwrap_or_default(),
        };
        let jslid = message["jslid"].as_str().unwrap_or_default();
        let mut handler = ReaderHandler {
            jslid,
            engine: connection.engine(),
            jsl_directory: &self.jsl_directory,
            writer: None,
            line: vec![],
            error: None,
        };
        let res = connection.read(sql, &mut handler);
        exit_if_replaceable(&res, was_used);
        if let Err(err) = &res {
            ipc::log(
                "error",
                &format!("DBGM-00000 Error in session reader: {err}"),
            );
            handler.error.get_or_insert_with(|| err.to_string());
        }
        if let Some(error) = handler.error {
            send_info(json!({ "message": error, "severity": "error", "time": now() }));
        }
        if let Some(writer) = handler.writer {
            writer.close()?;
        }
        ipc::send(json!({ "msgtype": "done" }));
        match res {
            Err(err @ DbError::Connection(_)) => Err(err),
            _ => Ok(()),
        }
    }
}

/// Source tables of columns are resolved in the parent process, which has the database structure.
fn enrich_columns(replies: &Receiver<Value>, sql: &str, columns: Value) -> Value {
    ipc::send(json!({ "msgtype": "enrichColumns", "sql": sql, "columns": columns }));
    match replies.recv() {
        Ok(reply) => reply["columns"].clone(),
        Err(_) => columns,
    }
}

struct StreamHandler<'a> {
    sql: &'a str,
    engine: &'static str,
    jsl_directory: &'a Path,
    replies: &'a Receiver<Value>,
    limit_rows: Option<u64>,
    result_index: &'a mut u64,
    current: Option<JslWriter>,
    line: Vec<u8>,
    /// Failure of writing to disk
    error: Option<String>,
    start_line: Option<u64>,
    /// The query has failed with an error, which was already sent as a message
    has_reported_error: bool,
    /// Message sent instead of the error of the query
    failure: Option<Value>,
}

impl StreamHandler<'_> {
    fn close_recordset(&mut self) {
        if let Some(writer) = self.current.take() {
            if let Err(err) = writer.close() {
                self.error = Some(err.to_string());
            }
        }
    }
}

impl ResultHandler for StreamHandler<'_> {
    fn recordset(&mut self, columns: &Value, include_engine: bool) {
        self.close_recordset();
        if self.error.is_some() {
            return;
        }
        let mut header = if columns.is_object() {
            // structure of a document database
            columns.clone()
        } else {
            json!({ "columns": enrich_columns(self.replies, self.sql, columns.clone()) })
        };
        header["__isStreamHeader"] = json!(true);
        if include_engine {
            header["engine"] = json!(self.engine);
        }
        let jslid = uuid::Uuid::new_v4().to_string();
        match JslWriter::create(self.jsl_directory, jslid.clone(), &header) {
            Ok(writer) => {
                ipc::send(json!({
                    "msgtype": "recordset",
                    "jslid": jslid,
                    "resultIndex": *self.result_index,
                }));
                *self.result_index += 1;
                self.current = Some(writer);
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    fn row(&mut self, row: &dyn Row) {
        let Some(jsl) = &mut self.current else {
            return;
        };
        if self
            .limit_rows
            .is_some_and(|limit| jsl.row_count() >= limit)
        {
            send_error(&format!(
                "Rows limit overflow, loaded {} rows, canceling query",
                jsl.row_count()
            ));
            self.close_recordset();
            // query is cancelled by closing the connection, the same way as in JS
            std::process::exit(0);
        }
        if let Err(err) = write_row(jsl, &mut self.line, row) {
            self.error = Some(err.to_string());
            self.current = None;
        }
    }

    fn rows_affected(&mut self, count: u64) {
        send_info(json!({
            "message": format!("{count} rows affected"),
            "time": now(),
            "severity": "info",
            "rowsAffected": count,
        }));
    }

    fn notice(&mut self, notice: DbMessage) {
        let mut detail = notice.fields.clone();
        detail.insert("name".into(), json!("notice"));
        let mut info = json!({
            "message": notice.message(),
            "time": now(),
            "severity": "info",
            "detail": detail,
        });
        if let Some(procedure) = notice.get("where") {
            info["procedure"] = json!(procedure);
        }
        send_info(info);
    }

    fn message(&mut self, message: &ScriptMessage) {
        self.has_reported_error |= message.is_error;
        send_info(json!({
            "message": message.text,
            "line": self.start_line.map(|x| x + message.line),
            "procedure": message.procedure,
            "time": now(),
            "severity": if message.is_error { "error" } else { "info" },
        }));
    }

    fn database_changed(&mut self, name: &str) {
        ipc::send(json!({ "msgtype": "changedCurrentDatabase", "database": name }));
    }

    fn failed(&mut self, info: Value) {
        self.failure = Some(info);
    }

    fn idle(&mut self) {
        if let Some(Err(err)) = self.current.as_mut().map(JslWriter::publish) {
            self.error = Some(err.to_string());
        }
    }
}

fn write_row(jsl: &mut JslWriter, line: &mut Vec<u8>, row: &dyn Row) -> std::io::Result<()> {
    line.clear();
    row.write_json(line);
    line.push(b'\n');
    jsl.write_row(line)
}

struct HeaderRow<'a>(&'a Value);

impl Row for HeaderRow<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        crate::rows::write_json(out, self.0);
    }
}

struct ReaderHandler<'a> {
    jslid: &'a str,
    engine: &'static str,
    jsl_directory: &'a Path,
    writer: Option<JslWriter>,
    line: Vec<u8>,
    error: Option<String>,
}

impl ResultHandler for ReaderHandler<'_> {
    fn recordset(&mut self, columns: &Value, include_engine: bool) {
        let engine = include_engine.then(|| json!(self.engine));
        let header = crate::structure::object([
            ("__isStreamHeader", Some(json!(true))),
            ("engine", engine),
            ("columns", Some(columns.clone())),
        ]);
        if self.writer.is_some() {
            // headers of other results are stored as rows, like in JS
            return self.row(&HeaderRow(&header));
        }
        match JslWriter::create(self.jsl_directory, self.jslid.to_string(), &header) {
            Ok(writer) => {
                ipc::send(json!({ "msgtype": "initializeFile", "jslid": self.jslid }));
                self.writer = Some(writer);
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    fn row(&mut self, row: &dyn Row) {
        let Some(jsl) = &mut self.writer else {
            return;
        };
        if let Err(err) = write_row(jsl, &mut self.line, row) {
            self.error = Some(err.to_string());
            self.writer = None;
        }
    }

    fn idle(&mut self) {
        if let Some(Err(err)) = self.writer.as_mut().map(JslWriter::publish) {
            self.error = Some(err.to_string());
        }
    }
}
