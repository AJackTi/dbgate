//! Port of sessionProcess.js and of the used parts of handleQueryStream.js

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use postgres_protocol::message::backend::DataRowBody;
use serde_json::{json, Value};

use crate::analyser::ENGINE;
use crate::connection::{ConnectFailure, Connection, ISOLATION_LEVELS};
use crate::ipc;
use crate::jsl::JslWriter;
use crate::pg::client::{Field, PgError, PgMessage, QueryHandler};
use crate::pg::rows::{RowWriter, TypeNames};
use crate::watchdog::Watchdog;

const ALIVE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

struct Session<'a> {
    connection: Option<Connection>,
    jsl_directory: PathBuf,
    /// Responses to `enrichColumns` requests
    replies: &'a Receiver<Value>,
}

pub fn run(messages: Receiver<Value>, replies: Receiver<Value>, watchdog: Arc<Watchdog>) {
    let mut session = Session {
        connection: None,
        jsl_directory: PathBuf::new(),
        replies: &replies,
    };
    loop {
        let message = match messages.recv_timeout(ALIVE_CHECK_INTERVAL) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(Err(err)) = session.connection.as_mut().map(|x| x.client.check_alive())
                {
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
            if matches!(err, PgError::Connection(_)) && session.connection.is_some() {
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

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl Session<'_> {
    fn handle_message(&mut self, message: &Value) -> Result<(), PgError> {
        let msgtype = message["msgtype"].as_str().unwrap_or_default();
        if msgtype == "connect" {
            return self.connect(message);
        }
        let Some(connection) = self.connection.as_mut() else {
            send_error("Session is not connected to the database");
            ipc::send(json!({ "msgtype": "done", "skipFinishedMessage": true }));
            return Ok(());
        };
        match msgtype {
            "executeQuery" => self.execute_query(message),
            "executeReader" => self.execute_reader(message),
            "executeControlCommand" => {
                let command = message["command"].as_str().unwrap_or_default();
                connection.execute(match command {
                    "commitTransaction" => "COMMIT",
                    "rollbackTransaction" => "ROLLBACK",
                    "beginTransaction" => "BEGIN TRANSACTION",
                    _ => "",
                })?;
                ipc::send(json!({ "msgtype": "done", "controlCommand": command }));
                Ok(())
            }
            "setIsolationLevel" => {
                let level = message["level"].as_str().unwrap_or_default();
                if !ISOLATION_LEVELS.contains(&level) {
                    send_error(&format!(
                        "Isolation level \"{level}\" is not supported by this driver. Supported levels: {}",
                        ISOLATION_LEVELS.join(", ")
                    ));
                    ipc::send(json!({ "msgtype": "done", "skipFinishedMessage": true }));
                    return Ok(());
                }
                connection.set_isolation_level(level)?;
                ipc::send(json!({ "msgtype": "done", "controlCommand": "setIsolationLevel" }));
                Ok(())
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
                ipc::send_response(&message["msgid"], json!({ "result": { "state": "ok" } }));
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

    fn connect(&mut self, message: &Value) -> Result<(), PgError> {
        self.jsl_directory = PathBuf::from(message["jslDirectory"].as_str().unwrap_or_default());
        match Connection::open(&message["connection"]) {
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

    fn execute_query(&mut self, message: &Value) -> Result<(), PgError> {
        let connection = self.connection.as_mut().expect("checked by the caller");
        let mut result_index = 0;
        for item in message["sqlItems"].as_array().into_iter().flatten() {
            let sql = item["text"].as_str().unwrap_or_default();
            let mut handler = StreamHandler {
                sql,
                jsl_directory: &self.jsl_directory,
                type_names: &connection.type_names,
                replies: self.replies,
                limit_rows: message["limitRows"].as_u64().filter(|x| *x > 0),
                result_index: &mut result_index,
                fields: vec![],
                current: None,
                was_header: false,
                command: None,
                line: vec![],
                error: None,
            };
            let res = connection.client.simple_query(sql, &mut handler);
            let is_ok = handler.finish(&res, item["startLine"].as_u64());
            if let Err(PgError::Connection(_)) = res {
                std::process::exit(1);
            }
            if !is_ok {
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
    fn execute_reader(&mut self, message: &Value) -> Result<(), PgError> {
        let connection = self.connection.as_mut().expect("checked by the caller");
        let file_content;
        let sql = match message["fileName"].as_str() {
            Some(file_name) => {
                file_content = std::fs::read_to_string(file_name).map_err(|e| {
                    PgError::Db(PgMessage::from_text(&format!(
                        "Cannot read {file_name}: {e}"
                    )))
                })?;
                file_content.as_str()
            }
            None => message["sql"].as_str().unwrap_or_default(),
        };
        let jslid = message["jslid"].as_str().unwrap_or_default();
        let mut handler = ReaderHandler {
            jslid,
            jsl_directory: &self.jsl_directory,
            type_names: &connection.type_names,
            writer: None,
            line: vec![],
            error: None,
        };
        let res = connection.client.simple_query(sql, &mut handler);
        if let Err(err) = &res {
            ipc::log(
                "error",
                &format!("DBGM-00000 Error in session reader: {err}"),
            );
        }
        if let Some(error) = handler.error {
            send_info(json!({ "message": error, "severity": "error", "time": now() }));
        }
        if let Some((_, writer)) = handler.writer {
            writer.close()?;
        }
        ipc::send(json!({ "msgtype": "done" }));
        match res {
            Err(err @ PgError::Connection(_)) => Err(err),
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
    jsl_directory: &'a Path,
    type_names: &'a TypeNames,
    replies: &'a Receiver<Value>,
    limit_rows: Option<u64>,
    result_index: &'a mut u64,
    fields: Vec<Field>,
    current: Option<(RowWriter, JslWriter)>,
    was_header: bool,
    command: Option<(String, Option<u64>)>,
    line: Vec<u8>,
    /// Failure of writing to disk
    error: Option<String>,
}

impl StreamHandler<'_> {
    fn open_recordset(&mut self, include_engine: bool) {
        self.was_header = true;
        if self.fields.is_empty() {
            return;
        }
        let row_writer = RowWriter::new(&self.fields, self.type_names);
        let columns = enrich_columns(self.replies, self.sql, row_writer.columns.clone());
        let mut header = json!({ "columns": columns, "__isStreamHeader": true });
        if include_engine {
            header["engine"] = json!(ENGINE);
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
                self.current = Some((row_writer, writer));
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    fn close_recordset(&mut self) {
        if let Some((_, writer)) = self.current.take() {
            if let Err(err) = writer.close() {
                self.error = Some(err.to_string());
            }
        }
    }

    /// Returns false when execution of the script should be stopped.
    fn finish(mut self, res: &Result<(), PgError>, start_line: Option<u64>) -> bool {
        match res {
            Ok(()) => {
                if let Some((command, Some(row_count))) = &self.command {
                    if command != "SELECT" {
                        send_info(json!({
                            "message": format!("{row_count} rows affected"),
                            "time": now(),
                            "severity": "info",
                            "rowsAffected": row_count,
                        }));
                    }
                }
                if !self.was_header {
                    self.open_recordset(false);
                }
            }
            Err(err) => {
                let position = match err {
                    PgError::Db(message) => message
                        .get("position")
                        .and_then(|x| x.parse::<usize>().ok()),
                    PgError::Connection(_) => None,
                };
                let line = position.map(|position| {
                    let lines = self
                        .sql
                        .chars()
                        .take(position)
                        .filter(|c| *c == '\n')
                        .count() as u64;
                    start_line.map(|x| x + lines)
                });
                send_info(json!({
                    "message": err.to_string(),
                    "line": line,
                    "time": now(),
                    "severity": "error",
                }));
            }
        }
        self.close_recordset();
        if let Some(error) = &self.error {
            send_error(error);
        }
        res.is_ok() && self.error.is_none()
    }
}

/// `INSERT 0 5` => (INSERT, 5)
fn parse_command_tag(tag: &str) -> (String, Option<u64>) {
    let mut parts = tag.split(' ');
    let command = parts.next().unwrap_or_default().to_string();
    let first = parts.next().and_then(|x| x.parse().ok());
    let second = parts.next().and_then(|x| x.parse().ok());
    (command, first.and(second).or(first))
}

impl QueryHandler for StreamHandler<'_> {
    fn row_description(&mut self, fields: Vec<Field>) {
        self.fields = fields;
    }

    fn row(&mut self, row: &DataRowBody) {
        if !self.was_header {
            self.open_recordset(true);
        }
        let Some((row_writer, jsl)) = &mut self.current else {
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
        self.line.clear();
        row_writer.write(&mut self.line, row);
        self.line.push(b'\n');
        if let Err(err) = jsl.write_row(&self.line) {
            self.error = Some(err.to_string());
            self.current = None;
        }
    }

    fn command_complete(&mut self, tag: &str) {
        self.command = Some(parse_command_tag(tag));
    }

    fn notice(&mut self, notice: PgMessage) {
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

    fn wants_idle(&self) -> bool {
        true
    }

    fn idle(&mut self) {
        if let Some((_, jsl)) = &mut self.current {
            if let Err(err) = jsl.publish() {
                self.error = Some(err.to_string());
            }
        }
    }
}

struct ReaderHandler<'a> {
    jslid: &'a str,
    jsl_directory: &'a Path,
    type_names: &'a TypeNames,
    writer: Option<(RowWriter, JslWriter)>,
    line: Vec<u8>,
    error: Option<String>,
}

impl QueryHandler for ReaderHandler<'_> {
    fn row_description(&mut self, fields: Vec<Field>) {
        if self.writer.is_some() || self.error.is_some() {
            return;
        }
        let row_writer = RowWriter::new(&fields, self.type_names);
        let header =
            json!({ "__isStreamHeader": true, "engine": ENGINE, "columns": row_writer.columns });
        match JslWriter::create(self.jsl_directory, self.jslid.to_string(), &header) {
            Ok(writer) => {
                ipc::send(json!({ "msgtype": "initializeFile", "jslid": self.jslid }));
                self.writer = Some((row_writer, writer));
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    fn row(&mut self, row: &DataRowBody) {
        let Some((row_writer, jsl)) = &mut self.writer else {
            return;
        };
        self.line.clear();
        row_writer.write(&mut self.line, row);
        self.line.push(b'\n');
        if let Err(err) = jsl.write_row(&self.line) {
            self.error = Some(err.to_string());
            self.writer = None;
        }
    }

    fn wants_idle(&self) -> bool {
        true
    }

    fn idle(&mut self) {
        if let Some((_, jsl)) = &mut self.writer {
            if let Err(err) = jsl.publish() {
                self.error = Some(err.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_command_tag;

    #[test]
    fn command_tags() {
        assert_eq!(
            parse_command_tag("INSERT 0 5"),
            ("INSERT".to_string(), Some(5))
        );
        assert_eq!(
            parse_command_tag("UPDATE 3"),
            ("UPDATE".to_string(), Some(3))
        );
        assert_eq!(
            parse_command_tag("CREATE TABLE"),
            ("CREATE".to_string(), None)
        );
    }
}
