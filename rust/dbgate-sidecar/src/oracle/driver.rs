//! Port of the Oracle driver, only for connections in the thin mode: plugins/dbgate-plugin-oracle

use std::time::Duration;

use serde_json::{json, Value};

use super::analyser::Analyser;
use super::client::{Batch, Client, ConnectOptions, IgnoreRows, RowHandler, VERSION_MAX};
use super::rows::{OracleRow, RowWriter};
use super::types::Column;
use crate::db::{
    text, ConnectFailure, DbError, Driver, Feedback, JsonResult, ResultHandler, TransactionSql,
};
use crate::ipc;
use crate::sqltree::Dialect;

pub const ENGINE: &str = "oracle@dbgate-plugin-oracle";

/// Results which are loaded at once in JS are sent earlier when they are bigger.
const MAX_BUFFERED_SIZE: usize = 64 * 1024 * 1024;

pub struct OracleDriver {
    client: Client,
}

#[derive(Default)]
struct JsonCollector {
    rows: Vec<u8>,
    writer: Option<RowWriter>,
}

impl RowHandler for JsonCollector {
    fn columns(&mut self, columns: &[Column], time_zone: i32) {
        self.writer = Some(RowWriter::new(columns, time_zone));
    }

    fn rows(&mut self, columns: &[Column], batch: &Batch) -> Result<(), String> {
        if let Some(writer) = &self.writer {
            for row in 0..batch.row_count() {
                self.rows
                    .push(if self.rows.is_empty() { b'[' } else { b',' });
                writer.write(&mut self.rows, columns, batch, row)?;
            }
        }
        Ok(())
    }
}

fn query_json(
    client: &mut Client,
    sql: &str,
    timeout: Option<Duration>,
) -> Result<JsonResult, DbError> {
    let mut collector = JsonCollector::default();
    if !sql.trim().is_empty() {
        client.query(strip_semicolon(sql), timeout, &mut collector)?;
    }
    let mut rows = collector.rows;
    if rows.is_empty() {
        rows.push(b'[');
    }
    rows.push(b']');
    Ok(JsonResult {
        rows,
        columns: collector.writer.map_or_else(|| json!([]), |x| x.columns),
    })
}

/// JS: /^(.*);\s*$/s
fn strip_semicolon(sql: &str) -> &str {
    sql.trim_end().strip_suffix(';').unwrap_or(sql)
}

/// Loads a small result processed in this process, rows are the same as in JS.
pub fn query_rows(client: &mut Client, sql: &str) -> Result<Vec<Value>, DbError> {
    let res = query_json(client, sql, None)?;
    serde_json::from_slice(&res.rows).map_err(|e| DbError::from_text(&format!("Invalid row: {e}")))
}

/// Names are put into the connect descriptor, only simple ones are used.
fn is_simple_name(name: &str) -> bool {
    name.chars()
        .all(|x| x.is_ascii_alphanumeric() || matches!(x, '.' | '-' | '_' | '$' | '#'))
}

impl OracleDriver {
    pub fn open(connection: &Value) -> Result<OracleDriver, ConnectFailure> {
        let unsupported = |reason: &str| Err(ConnectFailure::Unsupported(reason.to_string()));
        let host = text(&connection["server"]).unwrap_or_default();
        let service_name = text(&connection["serviceName"]).unwrap_or_default();
        let user = text(&connection["user"]).unwrap_or_default();
        let password = text(&connection["password"]).unwrap_or_default();
        let port = match text(&connection["port"]) {
            Some(port) => port.trim().parse().ok(),
            None => Some(1521),
        };
        let Some(port) = port else {
            return unsupported("port of the server");
        };
        if host.is_empty() || !is_simple_name(&host) || !is_simple_name(&service_name) {
            return unsupported("format of the connect string");
        }
        if user.trim().is_empty() || user.contains(['[', '"']) || password.is_empty() {
            return unsupported("authentication without a simple name and password");
        }
        if !has_same_time_zone(&connection["timeZoneOffsets"]) {
            return unsupported("local time zone is not known");
        }
        let mut client = Client::connect(&ConnectOptions {
            host,
            port,
            service_name,
            user,
            password,
            max_version: VERSION_MAX,
        })?;
        if let Some(database) = text(&connection["database"]) {
            let sql = format!("ALTER SESSION SET CURRENT_SCHEMA = {database}");
            client.query(&sql, None, &mut IgnoreRows)?;
        }
        Ok(OracleDriver { client })
    }
}

/// `offsets` are pairs of time and offset from Node, which has its own database of time zones.
fn has_same_time_zone(offsets: &Value) -> bool {
    use chrono::{Local, Offset, TimeZone};
    offsets.as_array().into_iter().flatten().all(|x| {
        let time = Local.timestamp_millis_opt(x[0].as_i64().unwrap_or(0));
        let offset = time
            .single()
            .map(|x| x.offset().fix().local_minus_utc() / 60);
        offset.map(i64::from) == x[1].as_i64()
    })
}

impl Driver for OracleDriver {
    fn engine(&self) -> &'static str {
        ENGINE
    }

    fn dialect(&self) -> Dialect {
        Dialect::Oracle
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &[]
    }

    /// Transactions are started implicitly.
    fn begin_transaction_sql(&self) -> &'static str {
        ""
    }

    fn transaction_sql(&self) -> TransactionSql {
        TransactionSql {
            begin: "",
            commit: "COMMIT",
            rollback: &["ROLLBACK"],
        }
    }

    fn isolation_level_sql(&self, _level: &str) -> String {
        String::new()
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        self.client.check_alive()
    }

    fn execute(&mut self, sql: &str) -> Result<(), DbError> {
        if !sql.trim().is_empty() {
            self.client
                .query(strip_semicolon(sql), None, &mut IgnoreRows)?;
        }
        Ok(())
    }

    fn query(&mut self, sql: &str, timeout_ms: Option<i64>) -> Result<JsonResult, DbError> {
        let timeout = timeout_ms.map(|x| Duration::from_millis(x.max(0) as u64));
        query_json(&mut self.client, sql, timeout)
    }

    fn stream(
        &mut self,
        sql: &str,
        _statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError> {
        let is_streamed = sql.trim().to_lowercase().starts_with("select");
        let mut adapter = HandlerAdapter {
            handler,
            writer: None,
            json: vec![],
            row_ends: vec![],
            is_buffered: !is_streamed,
            has_header: false,
        };
        let count = self.client.query(sql, None, &mut adapter)?;
        adapter.flush();
        if let Some(count) = count.filter(|x| *x > 0) {
            adapter.handler.rows_affected(count);
        }
        Ok(())
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        let mut adapter = HandlerAdapter {
            handler,
            writer: None,
            json: vec![],
            row_ends: vec![],
            is_buffered: false,
            has_header: false,
        };
        self.client.query(sql, None, &mut adapter)?;
        Ok(())
    }

    /// JS driver only ends the file.
    fn reports_reader_errors(&self) -> bool {
        false
    }

    /// Lines before the offset, all of them when it is not known
    fn error_line(&self, sql: &str, err: &DbError) -> Option<u64> {
        let offset = match err {
            DbError::Db(message) => message.fields.get("offset").and_then(Value::as_u64),
            DbError::Connection(_) => None,
        };
        let mut position = 0;
        let mut line = 0;
        for character in sql.chars() {
            position += character.len_utf16() as u64;
            if offset.is_some_and(|x| position > x) {
                break;
            }
            line += u64::from(character == '\n');
        }
        Some(line)
    }

    fn version(&mut self) -> Result<Value, DbError> {
        let mut load = |sql: &str| {
            let rows = query_rows(&mut self.client, sql).ok()?;
            Some(rows.first()?["version"].as_str()?.to_string())
        };
        let version = load(
            "SELECT product || ' ' || version_full as \"version\" FROM product_component_version \
             WHERE product LIKE 'Oracle%Database%'",
        )
        .map(|x| x.replacen("  ", " ", 1))
        .or_else(|| load("SELECT banner as \"version\" FROM v$version"));
        Ok(version.map_or_else(unknown_version, |x| version_info(&x)))
    }

    /// Schemas are used as databases.
    fn list_schemas(&mut self) -> Result<Value, DbError> {
        Ok(Value::Null)
    }

    fn analyse(
        &mut self,
        database: &str,
        _version: &Value,
        _previous: Option<&Value>,
        feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        Analyser::new(&mut self.client, database, feedback)
            .analyse()
            .map(Some)
    }

    fn view_expression(&self, data_type: &str, column: &Value) -> Option<Value> {
        (data_type.to_uppercase() == "GEOGRAPHY").then(|| {
            json!({
                "exprType": "call",
                "func": "ST_AsText",
                "alias": "value",
                "args": [column],
            })
        })
    }
}

fn unknown_version() -> Value {
    json!({
        "version": "???",
        "versionText": "Oracle ???",
        "versionMajor": null,
        "versionMinor": null,
    })
}

/// JS: /(\d+[a-z]+)\s+(\w+).*?(\d+)\.(\d+)/
fn version_info(version: &str) -> Value {
    let regex = regex_lite::Regex::new(r"(\d+[a-z]+)\s+(\w+).*?(\d+)\.(\d+)");
    let captures = regex.ok().and_then(|x| x.captures(version));
    let number = |index: usize| {
        let captures = captures.as_ref()?;
        captures[index].parse::<u64>().ok()
    };
    json!({
        "version": version,
        "versionText": captures.as_ref().map(|x| format!("Oracle {} {}", &x[1], &x[2])),
        "versionMajor": number(3),
        "versionMinor": number(4),
    })
}

struct HandlerAdapter<'a> {
    handler: &'a mut dyn ResultHandler,
    writer: Option<RowWriter>,
    /// Rows which were not sent yet
    json: Vec<u8>,
    row_ends: Vec<usize>,
    /// Nothing is sent when the query fails.
    is_buffered: bool,
    has_header: bool,
}

impl HandlerAdapter<'_> {
    fn flush(&mut self) {
        let Some(writer) = &self.writer else {
            return;
        };
        if !self.has_header {
            self.has_header = true;
            self.handler.recordset(&writer.columns, true);
        }
        let mut start = 0;
        for end in self.row_ends.drain(..) {
            self.handler.row(&OracleRow {
                json: &self.json[start..end],
            });
            start = end;
        }
        self.json.clear();
    }
}

impl RowHandler for HandlerAdapter<'_> {
    fn columns(&mut self, columns: &[Column], time_zone: i32) {
        self.writer = Some(RowWriter::new(columns, time_zone));
        if !self.is_buffered {
            self.flush();
        }
    }

    fn rows(&mut self, columns: &[Column], batch: &Batch) -> Result<(), String> {
        let start = (self.json.len(), self.row_ends.len());
        if let Some(writer) = &self.writer {
            for row in 0..batch.row_count() {
                if let Err(err) = writer.write(&mut self.json, columns, batch, row) {
                    self.json.truncate(start.0);
                    self.row_ends.truncate(start.1);
                    return Err(err);
                }
                self.row_ends.push(self.json.len());
            }
        }
        if self.is_buffered && self.json.len() > MAX_BUFFERED_SIZE {
            ipc::log(
                "debug",
                "DBGM-00000 Result is too big, it is sent partially",
            );
            self.is_buffered = false;
        }
        if !self.is_buffered {
            self.flush();
        }
        Ok(())
    }

    fn uses_partial_result(&self) -> bool {
        !self.is_buffered
    }

    fn wants_idle(&self) -> bool {
        true
    }

    fn idle(&mut self) {
        self.handler.idle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let version = "Oracle AI Database 26ai Free 23.26.4.0.0";
        assert_eq!(
            version_info(version),
            json!({
                "version": version,
                "versionText": "Oracle 26ai Free",
                "versionMajor": 23,
                "versionMinor": 26,
            })
        );
        assert_eq!(version_info("x")["versionText"], Value::Null);
    }

    #[test]
    fn semicolons() {
        assert_eq!(strip_semicolon("select 1;\n"), "select 1");
        assert_eq!(strip_semicolon("a;; "), "a;");
        assert_eq!(strip_semicolon("a "), "a ");
    }
}
