//! Port of the MySQL and MariaDB drivers: `connect`, `getVersion`, `stream` and `readQuery`.

use std::time::Duration;

use serde_json::{json, Value};

use super::analyser::Analyser;
use super::client::{Client, ConnectOptions, Field, QueryHandler};
use super::rows::{query_json, MysqlRow, RowWriter};
use crate::db::{
    text, tls_options, ConnectFailure, DbError, Driver, Feedback, JsonResult, ResultHandler,
};
use crate::sqltree::Dialect;

pub const MYSQL_ENGINE: &str = "mysql@dbgate-plugin-mysql";
pub const MARIADB_ENGINE: &str = "mariadb@dbgate-plugin-mysql";

const SPATIAL_TYPES: [&str; 9] = [
    "POINT",
    "LINESTRING",
    "POLYGON",
    "GEOMETRY",
    "MULTIPOINT",
    "MULTILINESTRING",
    "MULTIPOLYGON",
    "GEOMCOLLECTION",
    "GEOMETRYCOLLECTION",
];

pub struct MysqlDriver {
    client: Client,
    engine: &'static str,
}

/// Loads a small result processed in this process, rows are the same as in JS.
pub fn query_rows(client: &mut Client, sql: &str) -> Result<Vec<Value>, DbError> {
    let res = query_json(client, sql, None)?;
    let rows: Option<Vec<Value>> = serde_json::from_slice(&res.rows)
        .map_err(|e| DbError::from_text(&format!("Invalid row: {e}")))?;
    Ok(rows.unwrap_or_default())
}

impl MysqlDriver {
    pub fn open(connection: &Value, engine: &'static str) -> Result<MysqlDriver, ConnectFailure> {
        let options = ConnectOptions {
            host: text(&connection["server"]).unwrap_or_else(|| "localhost".to_string()),
            port: text(&connection["port"])
                .and_then(|x| x.trim().parse().ok())
                .unwrap_or(3306),
            socket_path: text(&connection["socketPath"]),
            user: text(&connection["user"]).unwrap_or_default(),
            password: text(&connection["password"]).unwrap_or_default(),
            database: text(&connection["database"]).unwrap_or_default(),
            enable_cleartext: connection["enableCleartextPlugin"] == json!(true),
            tls: tls_options(connection, false)?,
        };
        let mut res = MysqlDriver {
            client: Client::connect(&options)?,
            engine,
        };
        if connection["isReadOnly"] == json!(true) {
            res.execute("SET SESSION TRANSACTION READ ONLY")?;
        }
        Ok(res)
    }
}

impl Driver for MysqlDriver {
    fn engine(&self) -> &'static str {
        self.engine
    }

    fn dialect(&self) -> Dialect {
        Dialect::Mysql
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &[
            "READ UNCOMMITTED",
            "READ COMMITTED",
            "REPEATABLE READ",
            "SERIALIZABLE",
        ]
    }

    fn begin_transaction_sql(&self) -> &'static str {
        "START TRANSACTION"
    }

    fn isolation_level_sql(&self, level: &str) -> String {
        format!("SET SESSION TRANSACTION ISOLATION LEVEL {level}")
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        self.client.check_alive()
    }

    fn execute(&mut self, sql: &str) -> Result<(), DbError> {
        struct IgnoreResults;
        impl QueryHandler for IgnoreResults {}
        self.client.query(sql, None, &mut IgnoreResults)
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
        let mut adapter = StreamAdapter {
            handler,
            writer: None,
        };
        self.client.query(sql, None, &mut adapter)
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        let mut adapter = ReaderAdapter {
            handler,
            writer: None,
            is_finished: false,
        };
        self.client.query(sql, None, &mut adapter)
    }

    /// Line is only a part of the message text.
    fn error_line(&self, _sql: &str, _err: &DbError) -> Option<u64> {
        Some(0)
    }

    fn version(&mut self) -> Result<Value, DbError> {
        let rows = query_rows(&mut self.client, "show variables like 'version'")?;
        let version = rows
            .first()
            .and_then(|x| x["Value"].as_str())
            .unwrap_or_default();
        let version_text = match version.rsplit_once("-MariaDB-") {
            Some((number, _)) => format!("MariaDB {number}"),
            None => format!("MySQL {version}"),
        };
        Ok(json!({ "version": version, "versionText": version_text }))
    }

    /// Databases don't have schemas.
    fn list_schemas(&mut self) -> Result<Value, DbError> {
        Ok(Value::Null)
    }

    fn analyse(
        &mut self,
        database: &str,
        version: &Value,
        previous: Option<&Value>,
        feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        let analyser = Analyser::new(&mut self.client, self.engine, database, version, feedback);
        match previous {
            Some(structure) => analyser.analyse_incremental(structure),
            None => analyser.analyse_full().map(Some),
        }
    }

    fn view_expression(&self, data_type: &str, column: &Value) -> Option<Value> {
        SPATIAL_TYPES
            .contains(&data_type.to_uppercase().as_str())
            .then(|| {
                json!({
                    "exprType": "call",
                    "func": "ST_AsText",
                    "alias": "value",
                    "args": [column],
                })
            })
    }
}

struct StreamAdapter<'a> {
    handler: &'a mut dyn ResultHandler,
    writer: Option<RowWriter>,
}

impl QueryHandler for StreamAdapter<'_> {
    fn fields(&mut self, fields: &[Field]) {
        let writer = RowWriter::new(fields);
        self.handler.recordset(&writer.columns, true);
        self.writer = Some(writer);
    }

    fn row(&mut self, fields: &[Field], row: &[u8]) {
        if let Some(writer) = &self.writer {
            self.handler.row(&MysqlRow {
                writer,
                fields,
                row,
            });
        }
    }

    fn ok(&mut self, affected_rows: u64) {
        self.handler.rows_affected(affected_rows);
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

struct ReaderAdapter<'a> {
    handler: &'a mut dyn ResultHandler,
    writer: Option<RowWriter>,
    is_finished: bool,
}

impl QueryHandler for ReaderAdapter<'_> {
    fn fields(&mut self, fields: &[Field]) {
        if self.writer.is_some() {
            self.is_finished = true;
            return;
        }
        let writer = RowWriter::new(fields);
        self.handler.recordset(&writer.columns, true);
        self.writer = Some(writer);
    }

    fn row(&mut self, fields: &[Field], row: &[u8]) {
        if let Some(writer) = self.writer.as_ref().filter(|_| !self.is_finished) {
            self.handler.row(&MysqlRow {
                writer,
                fields,
                row,
            });
        }
    }

    fn wants_idle(&self) -> bool {
        true
    }

    fn idle(&mut self) {
        self.handler.idle();
    }
}
