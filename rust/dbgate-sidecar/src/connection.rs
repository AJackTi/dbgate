//! Opened database connection, port of `connect` and `getVersion` from the JS driver.

use serde_json::{json, Value};

use crate::analyser::split_composite_name;
use crate::ipc;
use crate::pg::client::{Client, ConnectOptions, PgError};
use crate::pg::rows::{query_json, query_text, JsonResult, TypeNames};
use crate::pg::tls::TlsOptions;

pub const ISOLATION_LEVELS: [&str; 3] = ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"];

pub enum ConnectFailure {
    Error(PgError),
    /// This database has to be handled by the JS driver.
    Unsupported(String),
}

impl From<PgError> for ConnectFailure {
    fn from(err: PgError) -> Self {
        ConnectFailure::Error(err)
    }
}

pub struct Connection {
    pub client: Client,
    pub type_names: TypeNames,
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(x) if !x.is_empty() => Some(x.clone()),
        Value::Number(x) => Some(x.to_string()),
        _ => None,
    }
}

/// `connection` was resolved by the parent process: decrypted, with SSH tunnel address and SSL parameters.
fn connect_options(connection: &Value) -> Result<ConnectOptions, String> {
    let ssl = &connection["ssl"];
    let tls = if ssl.is_object() {
        let ca_pem = match ssl["caFile"].as_str() {
            Some(file) => {
                Some(std::fs::read(file).map_err(|e| format!("Cannot read {file}: {e}"))?)
            }
            None => None,
        };
        Some(TlsOptions {
            ca_pem,
            // the same default as in Node
            reject_unauthorized: ssl["rejectUnauthorized"] != json!(false),
        })
    } else {
        None
    };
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
        tls,
    })
}

impl Connection {
    pub fn open(connection: &Value) -> Result<Connection, ConnectFailure> {
        // eg. SSH tunnel failed
        if let Some(error) = connection["error"].as_str() {
            return Err(PgError::Connection(error.to_string()).into());
        }
        let options = connect_options(connection).map_err(PgError::Connection)?;
        let mut client = Client::connect(&options)?;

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

        let mut res = Connection { client, type_names };
        if connection["isReadOnly"] == json!(true) {
            res.execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")?;
        }
        if let Some(level) = text(&connection["defaultIsolationLevel"]) {
            res.set_isolation_level(&level)?;
        }
        ipc::send(json!({ "msgtype": "sidecarConnected" }));
        Ok(res)
    }

    pub fn execute(&mut self, sql: &str) -> Result<(), PgError> {
        query_text(&mut self.client, sql).map(|_| ())
    }

    pub fn query(
        &mut self,
        sql: &str,
        command_timeout: Option<i64>,
    ) -> Result<JsonResult, PgError> {
        let Some(timeout) = command_timeout else {
            return query_json(&mut self.client, sql, &self.type_names);
        };
        self.execute(&format!("SET statement_timeout = {timeout}"))?;
        let res = query_json(&mut self.client, sql, &self.type_names);
        // fails in an aborted transaction
        let _ = self.execute("SET statement_timeout = 0");
        res
    }

    /// Statements were split by the parent process.
    pub fn run_script(
        &mut self,
        statements: &[Value],
        use_transaction: bool,
    ) -> Result<(), PgError> {
        if use_transaction {
            self.execute("BEGIN TRANSACTION")?;
        }
        for statement in statements.iter().filter_map(Value::as_str) {
            if let Err(err) = self.execute(statement) {
                if use_transaction {
                    let _ = self.execute("ROLLBACK");
                }
                return Err(err);
            }
        }
        if use_transaction {
            self.execute("COMMIT")?;
        }
        Ok(())
    }

    pub fn set_isolation_level(&mut self, level: &str) -> Result<(), PgError> {
        if !ISOLATION_LEVELS.contains(&level) {
            return Err(PgError::Connection(format!(
                "Isolation level \"{level}\" is not supported. Supported levels: {}",
                ISOLATION_LEVELS.join(", ")
            )));
        }
        self.execute(&format!(
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL {level}"
        ))
    }

    pub fn version(&mut self) -> Result<Value, PgError> {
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
}
