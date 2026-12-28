use serde_json::{json, Value};

use super::analyser;
use super::client::{returns_rows, Client, STREAM_ERROR_PREFIX};
use super::rows::RowReader;
use crate::db::{DbError, Driver, Feedback, JsonResult, ResultHandler, Row};
use crate::sqltree::Dialect;

pub const ENGINE: &str = "clickhouse@dbgate-plugin-clickhouse";

pub struct ClickhouseDriver {
    client: Client,
}

struct Collector {
    rows: Vec<u8>,
    columns: Value,
}

impl ResultHandler for Collector {
    fn recordset(&mut self, columns: &Value, _include_engine: bool) {
        self.columns = columns.clone();
    }

    fn row(&mut self, row: &dyn Row) {
        if self.rows.len() > 1 {
            self.rows.push(b',');
        }
        row.write_json(&mut self.rows);
    }
}

pub fn query(client: &mut Client, sql: &str) -> Result<JsonResult, DbError> {
    let mut collector = Collector {
        rows: vec![b'['],
        columns: json!([]),
    };
    client
        .query(sql, &mut RowReader::new(&mut collector))
        .map_err(|err| match err {
            // the prefix is only in errors of the SQL editor
            DbError::Db(mut err) => {
                let message = err.message();
                let message = message.strip_prefix(STREAM_ERROR_PREFIX).unwrap_or(message);
                let message = json!(message);
                err.fields.insert("message".into(), message);
                DbError::Db(err)
            }
            err => err,
        })?;
    collector.rows.push(b']');
    Ok(JsonResult {
        rows: collector.rows,
        columns: collector.columns,
    })
}

impl ClickhouseDriver {
    /// The server is not contacted yet, the same as in JS.
    pub fn open(connection: &Value) -> ClickhouseDriver {
        ClickhouseDriver {
            client: Client::new(&connection["clickhouse"]),
        }
    }
}

impl Driver for ClickhouseDriver {
    fn engine(&self) -> &'static str {
        ENGINE
    }

    fn dialect(&self) -> Dialect {
        Dialect::Clickhouse
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &[]
    }

    fn begin_transaction_sql(&self) -> &'static str {
        "BEGIN TRANSACTION"
    }

    fn supports_script_transactions(&self) -> bool {
        false
    }

    fn isolation_level_sql(&self, _level: &str) -> String {
        String::new()
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        Ok(())
    }

    fn execute(&mut self, sql: &str) -> Result<(), DbError> {
        self.client.command(sql)
    }

    fn query(&mut self, sql: &str, timeout_ms: Option<i64>) -> Result<JsonResult, DbError> {
        let limit = timeout_ms.filter(|x| *x > 0).map(|x| (x + 999) / 1000);
        if limit.is_some() {
            self.client.max_execution_time = limit;
            let res = query(&mut self.client, sql);
            self.client.max_execution_time = None;
            // users with the read-only profile cannot change settings
            let is_refused = matches!(&res, Err(DbError::Db(x)) if x.get("code") == Some("164"));
            if !is_refused {
                return res;
            }
        }
        query(&mut self.client, sql)
    }

    fn stream(
        &mut self,
        sql: &str,
        _statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError> {
        if !returns_rows(sql) {
            return self.client.command(sql);
        }
        self.read(sql, handler)
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        self.client.query(sql, &mut RowReader::new(handler))
    }

    /// Line is only in texts of syntax errors: `(line 1, col 5)`
    fn error_line(&self, _sql: &str, err: &DbError) -> Option<u64> {
        let message = err.to_string();
        if message.starts_with(STREAM_ERROR_PREFIX) {
            return None;
        }
        message.match_indices("(line ").find_map(|(index, x)| {
            let rest = &message[index + x.len()..];
            let (number, _) = rest.split_once(',')?;
            let is_number = !number.is_empty() && number.bytes().all(|x| x.is_ascii_digit());
            number
                .parse::<u64>()
                .ok()
                .filter(|_| is_number)?
                .checked_sub(1)
        })
    }

    fn version(&mut self) -> Result<Value, DbError> {
        let rows = analyser::query_rows(&mut self.client, "SELECT version() as version")?;
        Ok(json!({ "version": rows[0]["version"] }))
    }

    fn list_schemas(&mut self) -> Result<Value, DbError> {
        Ok(Value::Null)
    }

    fn analyse(
        &mut self,
        database: &str,
        _version: &Value,
        previous: Option<&Value>,
        feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        Ok(analyser::analyse(
            &mut self.client,
            database,
            previous,
            feedback,
        ))
    }

    fn view_expression(&self, _data_type: &str, _column: &Value) -> Option<Value> {
        None
    }

    fn bulk_load(&mut self, sql: &str, payload: &[u8]) -> Result<(), DbError> {
        self.client.insert(sql, payload)
    }
}
