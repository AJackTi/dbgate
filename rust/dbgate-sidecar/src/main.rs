//! Replacement of forked Node processes, which hold database connections. Started by
//! packages/api/src/utility/rustSidecar.js, see rust/README.md for the protocol.

mod clickhouse;
mod copy;
mod database;
mod db;
mod grid;
mod ipc;
mod jsl;
mod mongo;
mod mssql;
mod mysql;
mod net;
mod oracle;
mod pg;
mod rows;
mod session;
mod sqlite;
mod sqltree;
mod structure;
mod tls;
mod watchdog;

use std::io::{self, BufRead};
use std::sync::mpsc::channel;
use std::time::Duration;

use serde_json::Value;

use watchdog::Watchdog;

/// Port of extractIntSettingsValue
pub fn int_setting(settings: &Value, name: &str, default: u64, min: u64, max: u64) -> u64 {
    let value = match &settings[name] {
        Value::String(x) => x.trim().parse::<f64>().ok(),
        other => other.as_f64(),
    };
    value.map_or(default, |x| (x as u64).clamp(min, max))
}

fn main() {
    let process_name = std::env::args().nth(1).unwrap_or_default();
    let ping_timeout = match process_name.as_str() {
        "databaseConnectionProcess" => Duration::from_secs(40),
        "sessionProcess" => Duration::from_secs(120),
        // finished together with the parent process, there are no pings
        "copyProcess" => Duration::from_secs(u32::MAX.into()),
        // used by tests, reads `select` commands from standard input
        "dumpSqlSelect" => {
            return dump_sql_selects(match std::env::args().nth(2).as_deref() {
                Some("mysql") => sqltree::Dialect::Mysql,
                Some("mssql") => sqltree::Dialect::Mssql,
                Some("clickhouse") => sqltree::Dialect::Clickhouse,
                Some("sqlite") => sqltree::Dialect::Sqlite,
                Some("oracle") => sqltree::Dialect::Oracle,
                _ => sqltree::Dialect::Postgres,
            })
        }
        "jslProcess" => return grid::run(),
        "--version" => return println!("{}", env!("CARGO_PKG_VERSION")),
        other => {
            eprintln!("Unknown process: {other}");
            std::process::exit(2);
        }
    };
    let is_copy = process_name == "copyProcess";
    let is_session = process_name == "sessionProcess";
    let watchdog = Watchdog::start(ping_timeout);
    let (message_sender, messages) = channel();
    let (reply_sender, replies) = channel();

    let worker_watchdog = watchdog.clone();
    let worker = std::thread::Builder::new().stack_size(copy::STACK_SIZE);
    let run_worker = move || {
        if is_copy {
            copy::run(messages);
        } else if is_session {
            session::run(messages, replies, worker_watchdog);
        } else {
            database::run(messages);
        }
        std::process::exit(0);
    };
    worker.spawn(run_worker).expect("starting a thread");

    for line in io::stdin().lock().split(b'\n') {
        let Ok(line) = line else { break };
        let message: Value = match serde_json::from_slice(&line) {
            Ok(message) => message,
            Err(err) => {
                ipc::log("error", &format!("DBGM-00000 Invalid message: {err}"));
                continue;
            }
        };
        match message["msgtype"].as_str().unwrap_or_default() {
            "ping" => watchdog.ping(),
            "enrichColumnsResponse" => drop(reply_sender.send(message)),
            msgtype => {
                if is_session && msgtype == "connect" {
                    let settings = &message["globalSettings"];
                    if settings.is_object()
                        && settings
                            .get("session.autoClose")
                            .is_none_or(sqltree::is_truthy)
                    {
                        let minutes = int_setting(settings, "session.autoCloseTimeout", 15, 1, 120);
                        watchdog.set_inactivity_timeout(Duration::from_secs(60 * minutes));
                    }
                }
                drop(message_sender.send(message));
            }
        }
    }
    // parent process closed the pipe or died
    std::process::exit(0);
}

fn dump_sql_selects(dialect: sqltree::Dialect) {
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let res = serde_json::from_str(&line)
            .map_err(|e| e.to_string())
            .and_then(|select| sqltree::select_to_sql(&select, dialect));
        let output = match res {
            Ok(sql) => serde_json::json!({ "sql": sql }),
            Err(error) => serde_json::json!({ "error": error }),
        };
        println!("{output}");
    }
}
