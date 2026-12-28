//! Interface between processes and database drivers.

use std::fmt;
use std::io;

use serde_json::{json, Map, Value};

use crate::ipc;
use crate::mssql::bulk::BulkTable;
use crate::sqltree::Dialect;
use crate::tls::TlsOptions;
use crate::{clickhouse, mongo, mssql, mysql, oracle, pg, sqlite};

/// Error or notice sent by the server.
#[derive(Debug, Clone, Default)]
pub struct DbMessage {
    pub fields: Map<String, Value>,
}

impl DbMessage {
    pub fn from_text(text: &str) -> DbMessage {
        let mut fields = Map::new();
        fields.insert("message".into(), json!(text));
        DbMessage { fields }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields.get(name).and_then(Value::as_str)
    }

    pub fn message(&self) -> &str {
        self.get("message").unwrap_or("Unknown database error")
    }
}

#[derive(Debug)]
pub enum DbError {
    /// Statement failed, connection is still usable.
    Db(DbMessage),
    /// Connection is broken.
    Connection(String),
}

impl DbError {
    pub fn from_text(text: &str) -> DbError {
        DbError::Db(DbMessage::from_text(text))
    }

    /// Result of the query can be loaded only by the JS driver.
    pub fn unsupported(reason: &str) -> DbError {
        let mut message = DbMessage::from_text(&format!(
            "DBGM-00000 Not supported by the Rust sidecar: {reason}"
        ));
        message
            .fields
            .insert("sidecarUnsupported".into(), json!(reason));
        DbError::Db(message)
    }

    pub fn unsupported_reason(&self) -> Option<&str> {
        match self {
            DbError::Db(message) => message.get("sidecarUnsupported"),
            DbError::Connection(_) => None,
        }
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Db(msg) => f.write_str(msg.message()),
            DbError::Connection(msg) => f.write_str(msg),
        }
    }
}

impl From<io::Error> for DbError {
    fn from(err: io::Error) -> Self {
        DbError::Connection(err.to_string())
    }
}

pub enum ConnectFailure {
    Error(DbError),
    /// This database has to be handled by the JS driver.
    Unsupported(String),
}

impl From<DbError> for ConnectFailure {
    fn from(err: DbError) -> Self {
        ConnectFailure::Error(err)
    }
}

impl From<io::Error> for ConnectFailure {
    fn from(err: io::Error) -> Self {
        ConnectFailure::Error(err.into())
    }
}

/// Error or information from the server with a position in the script
pub struct ScriptMessage<'a> {
    pub text: &'a str,
    pub procedure: &'a str,
    /// Counted from zero
    pub line: u64,
    pub is_error: bool,
}

/// Received row, valid only when it is being processed.
pub trait Row {
    /// Appends the row as a JSON object.
    fn write_json(&self, out: &mut Vec<u8>);
}

/// Receives results of a streamed query. There is no way to cancel it, parent process kills this process instead.
pub trait ResultHandler {
    /// Starts a new result, all following rows belong to it.
    fn recordset(&mut self, columns: &Value, include_engine: bool);
    fn row(&mut self, row: &dyn Row);
    fn rows_affected(&mut self, _count: u64) {}
    fn notice(&mut self, _notice: DbMessage) {}
    /// When it is an error, the query fails also with the same error.
    fn message(&mut self, _message: &ScriptMessage) {}
    fn database_changed(&mut self, _name: &str) {}
    /// The query will fail, `info` is sent instead of its error.
    fn failed(&mut self, _info: Value) {}
    /// Called when the server has not sent anything for a while.
    fn idle(&mut self) {}
}

/// Result of a query as JSON text. Rows can be big, they are never parsed in this process.
pub struct JsonResult {
    pub rows: Vec<u8>,
    pub columns: Value,
}

/// Statements of a transaction around a script
pub struct TransactionSql {
    pub begin: &'static str,
    pub commit: &'static str,
    pub rollback: &'static [&'static str],
}

pub type Feedback<'a> = &'a mut dyn FnMut(Value);

/// Opened database connection.
pub trait Driver: Send {
    fn engine(&self) -> &'static str;
    fn dialect(&self) -> Dialect;
    fn isolation_levels(&self) -> &'static [&'static str];
    fn begin_transaction_sql(&self) -> &'static str;
    fn transaction_sql(&self) -> TransactionSql {
        TransactionSql {
            begin: self.begin_transaction_sql(),
            commit: "COMMIT",
            rollback: &["ROLLBACK"],
        }
    }
    /// Scripts are always run in a transaction, even if it was not requested.
    fn runs_scripts_in_transaction(&self) -> bool {
        false
    }
    /// When it is false, a transaction requested for a script is ignored.
    fn supports_script_transactions(&self) -> bool {
        true
    }
    /// Sets level which was already checked.
    fn isolation_level_sql(&self, level: &str) -> String;

    /// Detects a connection closed by the server while no query is running.
    fn check_alive(&mut self) -> Result<(), DbError>;
    /// Runs SQL and ignores its results.
    fn execute(&mut self, sql: &str) -> Result<(), DbError>;
    fn query(&mut self, sql: &str, timeout_ms: Option<i64>) -> Result<JsonResult, DbError>;
    /// Query from the SQL editor. When the driver runs more statements at once, they are split in `statements`.
    fn stream(
        &mut self,
        sql: &str,
        statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError>;
    /// Query read into a file, only its first result is used.
    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError>;
    fn reports_reader_errors(&self) -> bool {
        true
    }
    /// Line in `sql` where the error is reported.
    fn error_line(&self, sql: &str, err: &DbError) -> Option<u64>;

    fn version(&mut self) -> Result<Value, DbError>;
    fn list_schemas(&mut self) -> Result<Value, DbError>;
    /// Returns None if nothing was changed since `previous`.
    fn analyse(
        &mut self,
        database: &str,
        version: &Value,
        previous: Option<&Value>,
        feedback: Feedback,
    ) -> Result<Option<Value>, DbError>;

    /// Port of createColumnViewExpression
    fn view_expression(&self, data_type: &str, column: &Value) -> Option<Value>;

    /// Returns None when rows are inserted by INSERT commands. `table` is a quoted name.
    fn create_bulk_table(
        &mut self,
        _table: &str,
        _columns: &[&str],
    ) -> Result<Option<BulkTable>, DbError> {
        Ok(None)
    }
    /// Loads rows into the table created by `create_bulk_table`, all of them or nothing.
    fn bulk_load(&mut self, _sql: &str, _payload: &[u8]) -> Result<(), DbError> {
        Err(DbError::from_text("DBGM-00000 Bulk load is not supported"))
    }
    /// Request for a document database, returns its result as JSON.
    fn document_request(&mut self, _request: &Value) -> Vec<u8> {
        b"null".to_vec()
    }
}

impl dyn Driver {
    pub fn set_isolation_level(&mut self, level: &str) -> Result<(), DbError> {
        let levels = self.isolation_levels();
        if !levels.contains(&level) {
            return Err(DbError::Connection(format!(
                "Isolation level \"{level}\" is not supported. Supported levels: {}",
                levels.join(", ")
            )));
        }
        self.execute(&self.isolation_level_sql(level))
    }

    /// Statements were split by the parent process.
    pub fn run_script(
        &mut self,
        statements: &[Value],
        use_transaction: bool,
    ) -> Result<(), DbError> {
        let use_transaction = (use_transaction || self.runs_scripts_in_transaction())
            && self.supports_script_transactions();
        let transaction = self.transaction_sql();
        if use_transaction {
            self.execute(transaction.begin)?;
        }
        for statement in statements.iter().filter_map(Value::as_str) {
            if let Err(err) = self.execute(statement) {
                if use_transaction {
                    for sql in transaction.rollback {
                        let _ = self.execute(sql);
                    }
                }
                return Err(err);
            }
        }
        if use_transaction {
            self.execute(transaction.commit)?;
        }
        Ok(())
    }
}

/// Non-empty text or number
pub fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(x) if !x.is_empty() => Some(x.clone()),
        Value::Number(x) => Some(x.to_string()),
        _ => None,
    }
}

pub fn tls_options(
    connection: &Value,
    verify_identity: bool,
) -> Result<Option<TlsOptions>, DbError> {
    let ssl = &connection["ssl"];
    if !ssl.is_object() {
        return Ok(None);
    }
    let ca_pem = match ssl["caFile"].as_str() {
        Some(file) => Some(
            std::fs::read(file)
                .map_err(|e| DbError::Connection(format!("Cannot read {file}: {e}")))?,
        ),
        None => None,
    };
    Ok(Some(TlsOptions {
        ca_pem,
        // the same default as in Node
        reject_unauthorized: ssl["rejectUnauthorized"] != json!(false),
        verify_identity,
        disable_tls13: false,
    }))
}

/// `connection` was resolved by the parent process: decrypted, with SSH tunnel address and SSL parameters.
pub fn open(connection: &Value) -> Result<Box<dyn Driver>, ConnectFailure> {
    // eg. SSH tunnel failed
    if let Some(error) = connection["error"].as_str() {
        return Err(DbError::Connection(error.to_string()).into());
    }
    let mut driver: Box<dyn Driver> = match connection["engine"].as_str().unwrap_or_default() {
        pg::driver::ENGINE => Box::new(pg::driver::PgDriver::open(connection)?),
        mysql::driver::MYSQL_ENGINE => Box::new(mysql::driver::MysqlDriver::open(
            connection,
            mysql::driver::MYSQL_ENGINE,
        )?),
        mysql::driver::MARIADB_ENGINE => Box::new(mysql::driver::MysqlDriver::open(
            connection,
            mysql::driver::MARIADB_ENGINE,
        )?),
        sqlite::driver::ENGINE => Box::new(sqlite::driver::SqliteDriver::open(connection)?),
        clickhouse::driver::ENGINE => {
            Box::new(clickhouse::driver::ClickhouseDriver::open(connection))
        }
        mssql::driver::ENGINE => Box::new(mssql::driver::MssqlDriver::open(connection)?),
        mongo::driver::ENGINE => Box::new(mongo::driver::MongoDriver::open(connection)?),
        oracle::driver::ENGINE => Box::new(oracle::driver::OracleDriver::open(connection)?),
        other => {
            return Err(ConnectFailure::Unsupported(format!("engine {other}")));
        }
    };
    let default_level = text(&connection["defaultIsolationLevel"]);
    if let Some(level) = default_level.filter(|_| !driver.isolation_levels().is_empty()) {
        driver.set_isolation_level(&level)?;
    }
    ipc::send(json!({ "msgtype": "sidecarConnected" }));
    Ok(driver)
}
