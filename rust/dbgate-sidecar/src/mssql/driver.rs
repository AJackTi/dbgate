//! Port of the SQL Server driver, connections by tedious are supported: tediousDriver.js

use std::time::Duration;

use serde_json::{json, Value};

use super::analyser::Analyser;
use super::bulk::BulkTable;
use super::client::{Client, ConnectOptions, IgnoreResults, QueryHandler, RowData, ServerMessage};
use super::rows::{MssqlRow, RowWriter};
use super::types::Column;
use crate::db::{
    text, tls_options, ConnectFailure, DbError, Driver, Feedback, JsonResult, ResultHandler,
    ScriptMessage,
};
use crate::sqltree::{is_truthy, Dialect};
use crate::structure::split_composite_name;
use crate::tls::TlsOptions;

pub const ENGINE: &str = "mssql@dbgate-plugin-mssql";

const AZURE_DOMAIN: &str = ".database.windows.net";

/// The same query as in the JS driver
fn version_query() -> &'static str {
    let source = include_str!("../../../../plugins/dbgate-plugin-mssql/src/backend/driver.js");
    let start = "const versionQuery = `";
    source
        .split_once(start)
        .and_then(|x| x.1.split_once('`'))
        .map_or("SELECT @@VERSION AS version", |x| x.0)
}

pub struct MssqlDriver {
    client: Client,
}

#[derive(Default)]
struct JsonCollector {
    rows: Vec<u8>,
    writer: Option<RowWriter>,
}

impl QueryHandler for JsonCollector {
    /// Rows of all results are joined, columns are from the last one.
    fn columns(&mut self, columns: &[Column]) {
        self.writer = Some(RowWriter::new(columns));
    }

    fn row(&mut self, columns: &[Column], row: &RowData) {
        if let Some(writer) = &self.writer {
            self.rows
                .push(if self.rows.is_empty() { b'[' } else { b',' });
            writer.write(&mut self.rows, columns, row);
        }
    }
}

fn query_json(
    client: &mut Client,
    sql: &str,
    timeout: Option<Duration>,
) -> Result<JsonResult, DbError> {
    let mut collector = JsonCollector::default();
    client.query(sql, timeout, &mut collector)?;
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

/// Loads a small result processed in this process, rows are the same as in JS.
pub fn query_rows(client: &mut Client, sql: &str) -> Result<Vec<Value>, DbError> {
    let res = query_json(client, sql, None)?;
    serde_json::from_slice(&res.rows).map_err(|e| DbError::from_text(&format!("Invalid row: {e}")))
}

/// JS: parseInt(value, 10) || 0
fn parse_int(text: &str) -> i64 {
    let digits: String = text
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or(0)
}

impl MssqlDriver {
    pub fn open(connection: &Value) -> Result<MssqlDriver, ConnectFailure> {
        let host = text(&connection["server"]).unwrap_or_default();
        let is_trusted = is_truthy(&connection["trustServerCertificate"]);
        let tls = tls_options(connection, true)?;
        let database = text(&connection["database"]).unwrap_or_default();
        let client = Client::connect(&ConnectOptions {
            port: text(&connection["port"])
                .and_then(|x| x.trim().parse().ok())
                .unwrap_or(1433),
            user: text(&connection["user"]).unwrap_or_default(),
            password: text(&connection["password"]).unwrap_or_default(),
            database: split_composite_name(&database).0.to_string(),
            encrypt: tls.is_some() || host.ends_with(AZURE_DOMAIN),
            // rejectUnauthorized is ignored also in the JS driver
            tls: TlsOptions {
                reject_unauthorized: !is_trusted,
                verify_identity: true,
                ..tls.unwrap_or_default()
            },
            host,
        })?;
        Ok(MssqlDriver { client })
    }
}

impl Driver for MssqlDriver {
    fn engine(&self) -> &'static str {
        ENGINE
    }

    fn dialect(&self) -> Dialect {
        Dialect::Mssql
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &[
            "READ UNCOMMITTED",
            "READ COMMITTED",
            "REPEATABLE READ",
            "SNAPSHOT",
            "SERIALIZABLE",
        ]
    }

    fn begin_transaction_sql(&self) -> &'static str {
        "BEGIN TRANSACTION"
    }

    fn isolation_level_sql(&self, level: &str) -> String {
        format!("SET TRANSACTION ISOLATION LEVEL {level}")
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        self.client.check_alive()
    }

    fn execute(&mut self, sql: &str) -> Result<(), DbError> {
        self.client.query(sql, None, &mut IgnoreResults)?;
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
        let mut adapter = HandlerAdapter {
            handler,
            writer: None,
            has_rows: false,
        };
        let count = self.client.query(sql, None, &mut adapter)?;
        if !adapter.has_rows {
            adapter.handler.rows_affected(count);
        }
        Ok(())
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        let mut adapter = HandlerAdapter {
            handler,
            writer: None,
            has_rows: false,
        };
        self.client.execute_sql(sql, &mut adapter)?;
        Ok(())
    }

    /// JS driver only ends the file.
    fn reports_reader_errors(&self) -> bool {
        false
    }

    /// Errors from the server are reported as messages with their lines.
    fn error_line(&self, _sql: &str, _err: &DbError) -> Option<u64> {
        None
    }

    fn version(&mut self) -> Result<Value, DbError> {
        let rows = query_rows(&mut self.client, version_query())?;
        let mut res = rows.into_iter().next().unwrap_or_else(|| json!({}));
        let number = res["productVersion"].as_str().map_or(0, parse_int);
        res["engineEdition"] = json!(res["engineEdition"].as_i64().unwrap_or(0));
        res["productVersionNumber"] = json!(number);
        Ok(res)
    }

    fn list_schemas(&mut self) -> Result<Value, DbError> {
        let mut rows = query_rows(
            &mut self.client,
            "select schema_id as objectId, name as schemaName from sys.schemas",
        )?;
        let default_schema = query_rows(&mut self.client, "SELECT SCHEMA_NAME() as name")?;
        let default_schema = default_schema.first().map_or(&Value::Null, |x| &x["name"]);
        for row in &mut rows {
            let is_default = row["schemaName"] == *default_schema;
            row["isDefault"] = json!(is_default);
        }
        Ok(json!(rows))
    }

    fn analyse(
        &mut self,
        database: &str,
        _version: &Value,
        previous: Option<&Value>,
        feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        let analyser = Analyser::new(&mut self.client, database, feedback);
        match previous {
            Some(structure) => analyser.analyse_incremental(structure),
            None => analyser.analyse_full().map(Some),
        }
    }

    fn view_expression(&self, data_type: &str, column: &Value) -> Option<Value> {
        match data_type.to_uppercase().as_str() {
            "GEOGRAPHY" => Some(json!({
                "exprType": "methodCall",
                "method": "STAsText",
                "alias": "value",
                "thisObject": column,
            })),
            "XML" => Some(json!({
                "exprType": "call",
                "func": "CONVERT",
                "alias": "value",
                "args": [{ "exprType": "raw", "sql": "NVARCHAR(MAX)" }, column],
            })),
            _ => None,
        }
    }

    fn create_bulk_table(
        &mut self,
        table: &str,
        columns: &[&str],
    ) -> Result<Option<BulkTable>, DbError> {
        BulkTable::load(&mut self.client, table, columns).map(Some)
    }

    fn bulk_load(&mut self, sql: &str, payload: &[u8]) -> Result<(), DbError> {
        self.client.bulk_load(sql, payload)
    }
}

struct HandlerAdapter<'a> {
    handler: &'a mut dyn ResultHandler,
    writer: Option<RowWriter>,
    has_rows: bool,
}

impl QueryHandler for HandlerAdapter<'_> {
    fn columns(&mut self, columns: &[Column]) {
        let writer = RowWriter::new(columns);
        self.handler.recordset(&writer.columns, true);
        self.writer = Some(writer);
    }

    fn row(&mut self, columns: &[Column], row: &RowData) {
        self.has_rows = true;
        if let Some(writer) = &self.writer {
            self.handler.row(&MssqlRow {
                writer,
                columns,
                row,
            });
        }
    }

    fn message(&mut self, message: &ServerMessage) {
        self.handler.message(&ScriptMessage {
            text: &message.text,
            procedure: &message.procedure,
            line: message.line.saturating_sub(1).into(),
            is_error: message.is_error,
        });
    }

    fn database_changed(&mut self, name: &str) {
        self.handler.database_changed(name);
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
    fn version_queries() {
        assert!(version_query().contains("SERVERPROPERTY ('EngineEdition')"));
        assert!(version_query().trim_end().ends_with("AS versionText"));
        assert_eq!(parse_int("16.0.4335.5"), 16);
        assert_eq!(parse_int("x"), 0);
    }
}
