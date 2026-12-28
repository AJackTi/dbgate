//! Port of the postgres driver: `connect`, `getVersion`, `stream`, `readQuery` and `listSchemas`.

use postgres_protocol::message::backend::DataRowBody;
use serde_json::{json, Value};

use super::analyser::Analyser;
use super::client::{Client, ConnectOptions, Field, QueryHandler};
use super::rows::{query_json, query_text, RowWriter, TypeNames};
use crate::db::{
    text, tls_options, ConnectFailure, DbError, DbMessage, Driver, Feedback, JsonResult,
    ResultHandler, Row,
};
use crate::sqltree::Dialect;
use crate::structure::split_composite_name;

pub const ENGINE: &str = "postgres@dbgate-plugin-postgres";

pub struct PgDriver {
    client: Client,
    type_names: TypeNames,
}

fn connect_options(connection: &Value) -> Result<ConnectOptions, DbError> {
    let user = text(&connection["user"])
        .or_else(|| std::env::var("PGUSER").ok())
        .or_else(|| std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).ok())
        .unwrap_or_default();
    let database = connection["database"].as_str().unwrap_or_default();
    Ok(ConnectOptions {
        host: text(&connection["server"]).unwrap_or_else(|| "localhost".to_string()),
        port: text(&connection["port"])
            .and_then(|x| x.trim().parse().ok())
            .unwrap_or(5432),
        socket_path: text(&connection["socketPath"]),
        user,
        password: text(&connection["password"]).or_else(|| std::env::var("PGPASSWORD").ok()),
        database: match split_composite_name(database).0 {
            "" => "postgres".to_string(),
            name => name.to_string(),
        },
        tls: tls_options(connection, true)?,
    })
}

impl PgDriver {
    pub fn open(connection: &Value) -> Result<PgDriver, ConnectFailure> {
        let mut client = Client::connect(&connect_options(connection)?)?;

        let types = query_text(
            &mut client,
            "SELECT oid, typname FROM pg_type WHERE typname in ('geography', 'bytea')",
        )?;
        let type_names: TypeNames = types
            .iter()
            .filter_map(|x| Some((x.text("oid")?.parse().ok()?, x.text("typname")?.to_string())))
            .collect();
        if type_names.values().any(|x| x == "geography") {
            return Err(ConnectFailure::Unsupported(
                "PostGIS geography type".to_string(),
            ));
        }

        let mut res = PgDriver { client, type_names };
        if connection["isReadOnly"] == json!(true) {
            res.execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")?;
        }
        Ok(res)
    }
}

impl Driver for PgDriver {
    fn engine(&self) -> &'static str {
        ENGINE
    }

    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn isolation_levels(&self) -> &'static [&'static str] {
        &["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"]
    }

    fn begin_transaction_sql(&self) -> &'static str {
        "BEGIN TRANSACTION"
    }

    fn isolation_level_sql(&self, level: &str) -> String {
        format!("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL {level}")
    }

    fn check_alive(&mut self) -> Result<(), DbError> {
        self.client.check_alive()
    }

    fn execute(&mut self, sql: &str) -> Result<(), DbError> {
        query_text(&mut self.client, sql).map(|_| ())
    }

    fn query(&mut self, sql: &str, timeout_ms: Option<i64>) -> Result<JsonResult, DbError> {
        let Some(timeout) = timeout_ms else {
            return query_json(&mut self.client, sql, &self.type_names);
        };
        self.execute(&format!("SET statement_timeout = {timeout}"))?;
        let res = query_json(&mut self.client, sql, &self.type_names);
        // fails in an aborted transaction
        let _ = self.execute("SET statement_timeout = 0");
        res
    }

    fn stream(
        &mut self,
        sql: &str,
        _statements: &[Value],
        handler: &mut dyn ResultHandler,
    ) -> Result<(), DbError> {
        let mut adapter = StreamAdapter {
            handler,
            type_names: &self.type_names,
            fields: vec![],
            writer: None,
            command: None,
        };
        self.client.simple_query(sql, &mut adapter)?;
        if let Some((command, Some(row_count))) = &adapter.command {
            if command != "SELECT" {
                adapter.handler.rows_affected(*row_count);
            }
        }
        if adapter.writer.is_none() {
            adapter.open_recordset(false);
        }
        Ok(())
    }

    fn read(&mut self, sql: &str, handler: &mut dyn ResultHandler) -> Result<(), DbError> {
        let mut adapter = ReaderAdapter {
            handler,
            type_names: &self.type_names,
            writer: None,
        };
        self.client.simple_query(sql, &mut adapter)
    }

    fn reports_reader_errors(&self) -> bool {
        false
    }

    fn error_line(&self, sql: &str, err: &DbError) -> Option<u64> {
        let DbError::Db(message) = err else {
            return None;
        };
        let position: usize = message.get("position")?.parse().ok()?;
        Some(sql.chars().take(position).filter(|c| *c == '\n').count() as u64)
    }

    fn version(&mut self) -> Result<Value, DbError> {
        let rows = query_text(&mut self.client, "SELECT version()")?;
        let version = rows
            .iter()
            .next()
            .map_or("", |x| x.js_text("version"))
            .to_string();
        let is_fips = self.execute("SELECT MD5('test')").is_err();

        let lower = version.to_lowercase();
        let is_cockroach = lower.contains("cockroachdb");
        let is_redshift = lower.contains("redshift");
        let is_number_char = |c: char| c.is_ascii_digit() || c == '.';
        let number: String = version
            .chars()
            .skip_while(|c| !is_number_char(*c))
            .take_while(|c| is_number_char(*c))
            .collect();
        let product = match (is_cockroach, is_redshift) {
            (_, true) => "Redshift",
            (true, _) => "CockroachDB",
            _ => "PostgreSQL",
        };
        let parts: Vec<Option<i64>> = number.split('.').map(|x| x.parse().ok()).collect();
        Ok(json!({
            "version": version,
            "versionText": if number.is_empty() { None } else { Some(format!("{product} {number}")) },
            "isPostgres": !is_cockroach && !is_redshift,
            "isCockroach": is_cockroach,
            "isRedshift": is_redshift,
            "versionMajor": parts.first().copied().flatten(),
            "versionMinor": parts.get(1).copied().flatten(),
            "isFipsComplianceOn": is_fips,
        }))
    }

    fn list_schemas(&mut self) -> Result<Value, DbError> {
        let client = &mut self.client;
        let schemas = query_text(
            client,
            "select oid as \"object_id\", nspname as \"schema_name\" from pg_catalog.pg_namespace",
        )?;
        let default_rows = query_text(client, "SELECT current_schema")?;
        let default_schema = default_rows
            .iter()
            .next()
            .and_then(|x| x.text("current_schema"));
        Ok(schemas
            .iter()
            .map(|x| {
                json!({
                    "schemaName": x.value("schema_name"),
                    "objectId": x.value("object_id"),
                    "isDefault": x.text("schema_name") == default_schema,
                })
            })
            .collect())
    }

    fn analyse(
        &mut self,
        database: &str,
        version: &Value,
        previous: Option<&Value>,
        feedback: Feedback,
    ) -> Result<Option<Value>, DbError> {
        let analyser = Analyser::new(&mut self.client, database, version, feedback);
        match previous {
            Some(structure) => analyser.analyse_incremental(structure),
            None => analyser.analyse_full().map(Some),
        }
    }

    fn view_expression(&self, data_type: &str, column: &Value) -> Option<Value> {
        match data_type.to_lowercase().as_str() {
            "geography" | "geometry" => Some(json!({
                "exprType": "call",
                "func": "ST_AsText",
                "alias": "value",
                "args": [column],
            })),
            "uuid" => Some(json!({
                "exprType": "unaryRaw",
                "expr": column,
                "afterSql": "::text",
                "alias": "value",
            })),
            _ => None,
        }
    }
}

struct PgRow<'a> {
    writer: &'a RowWriter,
    row: &'a DataRowBody,
}

impl Row for PgRow<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        self.writer.write(out, self.row);
    }
}

/// Result is opened with its first row, or after the end of the query.
struct StreamAdapter<'a> {
    handler: &'a mut dyn ResultHandler,
    type_names: &'a TypeNames,
    fields: Vec<Field>,
    writer: Option<RowWriter>,
    command: Option<(String, Option<u64>)>,
}

impl StreamAdapter<'_> {
    fn open_recordset(&mut self, include_engine: bool) {
        let writer = RowWriter::new(&self.fields, self.type_names);
        if !self.fields.is_empty() {
            self.handler.recordset(&writer.columns, include_engine);
        }
        self.writer = Some(writer);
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

impl QueryHandler for StreamAdapter<'_> {
    fn row_description(&mut self, fields: Vec<Field>) {
        self.fields = fields;
    }

    fn row(&mut self, row: &DataRowBody) {
        if self.writer.is_none() {
            self.open_recordset(true);
        }
        if let Some(writer) = &self.writer {
            self.handler.row(&PgRow { writer, row });
        }
    }

    fn command_complete(&mut self, tag: &str) {
        self.command = Some(parse_command_tag(tag));
    }

    fn notice(&mut self, notice: DbMessage) {
        self.handler.notice(notice);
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
    type_names: &'a TypeNames,
    writer: Option<RowWriter>,
}

impl QueryHandler for ReaderAdapter<'_> {
    fn row_description(&mut self, fields: Vec<Field>) {
        if self.writer.is_none() {
            let writer = RowWriter::new(&fields, self.type_names);
            self.handler.recordset(&writer.columns, true);
            self.writer = Some(writer);
        }
    }

    fn row(&mut self, row: &DataRowBody) {
        if let Some(writer) = &self.writer {
            self.handler.row(&PgRow { writer, row });
        }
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
