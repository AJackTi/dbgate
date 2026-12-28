use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::analyser;
use super::client::Client;
use crate::db::{DbError, Driver, Feedback, JsonResult, ResultHandler, TransactionSql};
use crate::sqltree::Dialect;
use crate::structure::object;

pub const ENGINE: &str = "sqlite@dbgate-plugin-sqlite";

/// Minimal time between messages with a number of changed rows
const CHANGES_INTERVAL: Duration = Duration::from_secs(1);

pub struct SqliteDriver {
    client: Client,
}

impl SqliteDriver {
    pub fn open(connection: &Value) -> Result<SqliteDriver, DbError> {
        let file = connection["databaseFile"].as_str().unwrap_or_default();
        let client = Client::open(file, connection["isReadOnly"] == json!(true))?;
        Ok(SqliteDriver { client })
    }

    fn run_statements(
        &self,
        statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError> {
        let mut changes = 0;
        let mut first_change: Option<Instant> = None;
        for sql in statements.iter().filter_map(Value::as_str) {
            let mut statement = self.client.prepare(sql)?;
            if statement.returns_rows() {
                let columns = statement
                    .columns()
                    .into_iter()
                    .map(|x| json!({ "columnName": x.name, "dataType": x.data_type }));
                handler.recordset(&columns.collect(), true);
                statement.for_each_row(|row| handler.row(row))?;
            } else {
                changes += statement.run()?;
                let started = *first_change.get_or_insert_with(Instant::now);
                if started.elapsed() > CHANGES_INTERVAL {
                    handler.rows_affected(changes);
                    changes = 0;
                    first_change = None;
                }
            }
        }
        if first_change.is_some() {
            handler.rows_affected(changes);
        }
        Ok(())
    }
}

/// Columns with their source, which is known by SQLite
fn columns_json(statement: &super::client::Statement) -> Value {
    let not_empty = |x: Option<String>| x.filter(|x| !x.is_empty()).map(Value::from);
    statement
        .columns()
        .into_iter()
        .map(|x| {
            object([
                ("columnName", Some(json!(x.name))),
                ("dataType", Some(json!(x.data_type))),
                ("tableName", not_empty(x.table)),
                ("tableSchema", not_empty(x.database)),
                ("sourceColumnName", not_empty(x.origin)),
            ])
        })
        .collect()
}

pub fn query(client: &Client, sql: &str) -> Result<JsonResult, DbError> {
    let mut statement = client.prepare(sql)?;
    if !statement.returns_rows() {
        statement.run()?;
        return Ok(JsonResult {
            rows: b"[]".to_vec(),
            columns: json!([]),
        });
    }
    let columns = columns_json(&statement);
    let mut rows = vec![b'['];
    statement.for_each_row(|row| {
        if rows.len() > 1 {
            rows.push(b',');
        }
        row.write_json(&mut rows);
    })?;
    rows.push(b']');
    Ok(JsonResult { rows, columns })
}

impl Driver for SqliteDriver {
    fn engine(&self) -> &'static str {
        ENGINE
    }

    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &[]
    }

    fn begin_transaction_sql(&self) -> &'static str {
        "BEGIN TRANSACTION"
    }

    fn isolation_level_sql(&self, _level: &str) -> String {
        String::new()
    }

    /// Port of `transaction` from better-sqlite3
    fn transaction_sql(&self) -> TransactionSql {
        if self.client.is_in_transaction() {
            TransactionSql {
                begin: "SAVEPOINT dbgate_sidecar",
                commit: "RELEASE dbgate_sidecar",
                rollback: &["ROLLBACK TO dbgate_sidecar", "RELEASE dbgate_sidecar"],
            }
        } else {
            TransactionSql {
                begin: "BEGIN",
                commit: "COMMIT",
                rollback: &["ROLLBACK"],
            }
        }
    }

    fn runs_scripts_in_transaction(&self) -> bool {
        true
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        Ok(())
    }

    fn execute(&mut self, sql: &str) -> Result<(), DbError> {
        self.client.run(sql).map(drop)
    }

    fn query(&mut self, sql: &str, _timeout_ms: Option<i64>) -> Result<JsonResult, DbError> {
        query(&self.client, sql)
    }

    fn stream(
        &mut self,
        _sql: &str,
        statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError> {
        let transaction = self.transaction_sql();
        self.execute(transaction.begin)?;
        let res = self
            .run_statements(statements, handler)
            .and_then(|()| self.execute(transaction.commit));
        // SQLite itself can roll back the transaction
        if res.is_err() && self.client.is_in_transaction() {
            for sql in transaction.rollback {
                self.execute(sql)?;
            }
        }
        res
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        let mut statement = self.client.prepare(sql)?;
        if !statement.returns_rows() {
            return Err(DbError::from_text(
                "The columns() method is only for statements that return data",
            ));
        }
        handler.recordset(&columns_json(&statement), true);
        statement.for_each_row(|row| handler.row(row))
    }

    /// Position is not known
    fn error_line(&self, _sql: &str, _err: &DbError) -> Option<u64> {
        Some(0)
    }

    fn version(&mut self) -> Result<Value, DbError> {
        // fails also when the file is not a database
        let rows = analyser::query_rows(&self.client, "SELECT sqlite_version() AS version")?;
        let version = rows[0]["version"].as_str().unwrap_or_default();
        Ok(json!({ "version": version, "versionText": format!("SQLite {version}") }))
    }

    fn list_schemas(&mut self) -> Result<Value, DbError> {
        Ok(Value::Null)
    }

    fn analyse(
        &mut self,
        _database: &str,
        _version: &Value,
        previous: Option<&Value>,
        _feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        analyser::analyse(&self.client, previous)
    }

    fn view_expression(&self, _data_type: &str, _column: &Value) -> Option<Value> {
        None
    }
}
