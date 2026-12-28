//! Port of the used parts of @clickhouse/client.

use std::time::Duration;

use base64::Engine;
use serde_json::{json, Map, Value};

use super::http::{Endpoint, Head, HttpClient, OnIdle};
use crate::db::{DbError, DbMessage};
use crate::tls::TlsOptions;

const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";
const EXCEPTION_MARKER: &str = "__exception__";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

pub struct Client {
    http: HttpClient,
    path: String,
    /// Settings, database and session, they are sent with all queries.
    parameters: Vec<(String, String)>,
    /// Limit for the next queries in seconds
    pub max_execution_time: Option<i64>,
}

/// Lines of a response in the order in which they are received.
pub trait LineHandler {
    /// Returns false when it is not a valid line. Line break is not included.
    fn line(&mut self, line: &[u8]) -> Result<bool, DbError>;
    fn idle(&mut self) {}
}

fn is_js_space(x: char) -> bool {
    x == '\u{feff}' || (x.is_whitespace() && x != '\u{85}')
}

/// Query without spaces and semicolons around it
fn clean_query(sql: &str) -> &str {
    let sql = sql.trim_matches(is_js_space);
    let without_end = sql.trim_end_matches(';');
    // not changed also in the JS client
    if without_end.is_empty() {
        sql
    } else {
        without_end
    }
}

/// Is it a query which is expected to return rows? Other ones are run without reading their results.
pub fn returns_rows(sql: &str) -> bool {
    let sql = sql.trim_start_matches(is_js_space).as_bytes();
    [&b"SELECT"[..], b"WITH"].iter().any(|keyword| {
        let is_word = |x: &u8| x.is_ascii_alphanumeric() || *x == b'_';
        sql.len() >= keyword.len()
            && sql[..keyword.len()].eq_ignore_ascii_case(keyword)
            && !sql.get(keyword.len()).is_some_and(is_word)
    })
}

fn encode_parameter(out: &mut String, text: &str) {
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
}

/// Type of the exception in parentheses, returns its text and position after it.
fn find_exception_type(text: &str) -> Option<(usize, &str)> {
    let bytes = text.as_bytes();
    // message has at least one character
    let first = text.chars().next()?.len_utf8();
    memchr::memchr_iter(b'(', &bytes[first..]).find_map(|index| {
        let start = first + index + 1;
        let is_name = |x: &u8| x.is_ascii_uppercase() || x.is_ascii_digit() || *x == b'_';
        let length = bytes[start..].iter().take_while(|x| is_name(x)).count();
        let name = &text[start..start + length];
        let has_letters = name
            .as_bytes()
            .windows(3)
            .any(|x| x.iter().all(u8::is_ascii_uppercase));
        (has_letters && bytes.get(start + length) == Some(&b')')).then_some((start - 1, name))
    })
}

/// Message, code and type of an exception. Port of the regular expression in `parseError`.
fn parse_exception(text: &str) -> Option<(&str, &str, &str)> {
    let mut starts: Vec<usize> = ["Code: ", "Error: "]
        .iter()
        .flat_map(|x| text.match_indices(x).map(|found| found.0 + x.len()))
        .collect();
    starts.sort_unstable();
    starts.into_iter().find_map(|start| {
        let digits = text[start..].bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let rest = &text[start + digits..];
        rest.rmatch_indices("Exception: ").find_map(|(index, x)| {
            let message = &rest[index + x.len()..];
            let (end, name) = find_exception_type(message)?;
            Some((&message[..end], &text[start..start + digits], name))
        })
    })
}

fn exception(text: &str, prefix: &str) -> DbError {
    let mut fields = Map::new();
    match parse_exception(text) {
        Some((message, code, name)) => {
            fields.insert("message".into(), json!(format!("{prefix}{message}")));
            fields.insert("code".into(), json!(code));
            fields.insert("type".into(), json!(name));
        }
        None => drop(fields.insert("message".into(), json!(format!("{prefix}{text}")))),
    }
    DbError::Db(DbMessage { fields })
}

/// Errors from a stream, they are shown by the JS driver together with a name of their class.
pub const STREAM_ERROR_PREFIX: &str = "Error: ";

fn stream_error(err: DbError) -> DbError {
    DbError::from_text(&format!("{STREAM_ERROR_PREFIX}{err}"))
}

/// There is no permanent connection, so the next query can work also after a network error.
fn as_query_error(err: DbError) -> DbError {
    match err {
        DbError::Connection(message) => DbError::from_text(&message),
        err => err,
    }
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

impl Client {
    /// `options` were created from the URL by packages/api/src/utility/rustClickhouse.js
    pub fn new(options: &Value) -> Client {
        let credentials = format!("{}:{}", text(options, "user"), text(options, "password"));
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
        let timeout = options["requestTimeout"]
            .as_f64()
            .unwrap_or(DEFAULT_TIMEOUT_MS as f64);
        let is_secure = options["isSecure"] == json!(true);
        let endpoint = Endpoint {
            host: text(options, "host").to_string(),
            port: options["port"].as_u64().unwrap_or(0) as u16,
            tls: is_secure.then_some(TlsOptions {
                ca_pem: None,
                reject_unauthorized: true,
                verify_identity: true,
                disable_tls13: false,
            }),
            host_header: text(options, "hostHeader").to_string(),
            authorization: format!("Basic {encoded}"),
            timeout: (timeout >= 1.0).then(|| Duration::from_millis(timeout as u64)),
        };
        let mut parameters: Vec<(String, String)> = options["settings"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_string()))
            .collect();
        let database = text(options, "database");
        if options["database"].is_string() && database != "default" {
            parameters.push(("database".into(), database.to_string()));
        }
        if !text(options, "sessionId").is_empty() {
            parameters.push(("session_id".into(), text(options, "sessionId").to_string()));
        }
        Client {
            http: HttpClient::new(endpoint),
            path: text(options, "path").to_string(),
            parameters,
            max_execution_time: None,
        }
    }

    /// `insert_sql` is set when `body` contains only data.
    fn send(
        &mut self,
        insert_sql: Option<&str>,
        body: &[u8],
        on_idle: OnIdle,
    ) -> Result<Head, DbError> {
        let mut path = format!("{}?query_id={}", self.path, uuid::Uuid::new_v4());
        let common = self.parameters.iter().map(|x| (x.0.as_str(), x.1.as_str()));
        let limit = self.max_execution_time.map(|x| x.to_string());
        let limit = limit.as_deref().map(|x| ("max_execution_time", x));
        for (name, value) in common.chain(limit).chain(insert_sql.map(|x| ("query", x))) {
            path.push('&');
            encode_parameter(&mut path, name);
            path.push('=');
            encode_parameter(&mut path, value);
        }
        let head = self
            .http
            .post(&path, body, on_idle)
            .map_err(as_query_error)?;
        if (200..300).contains(&head.status) && head.header("x-clickhouse-exception-code").is_none()
        {
            return Ok(head);
        }
        let mut text = vec![];
        while self
            .http
            .read_body(&mut text, on_idle)
            .map_err(as_query_error)?
        {}
        if text.is_empty() {
            let message = format!("DBGM-00000 Server returned HTTP status {}", head.status);
            return Err(DbError::from_text(&message));
        }
        Err(exception(&String::from_utf8_lossy(&text), ""))
    }

    fn send_and_drain(&mut self, insert_sql: Option<&str>, body: &[u8]) -> Result<(), DbError> {
        self.send(insert_sql, body, &mut || {})?;
        let mut data = vec![];
        while self
            .http
            .read_body(&mut data, &mut || {})
            .map_err(as_query_error)?
        {
            data.clear();
        }
        Ok(())
    }

    /// Runs a query and ignores its result.
    pub fn command(&mut self, sql: &str) -> Result<(), DbError> {
        self.send_and_drain(None, clean_query(sql).as_bytes())
    }

    /// `sql` is INSERT command with a format of the data.
    pub fn insert(&mut self, sql: &str, data: &[u8]) -> Result<(), DbError> {
        self.send_and_drain(Some(sql), data)
    }

    /// Lines of the result are JSON arrays: names, types and rows.
    pub fn query(&mut self, sql: &str, handler: &mut dyn LineHandler) -> Result<(), DbError> {
        let body = format!("{} \nFORMAT {FORMAT}", clean_query(sql));
        let head = self.send(None, body.as_bytes(), &mut || handler.idle())?;
        let tag = head
            .header("x-clickhouse-exception-tag")
            .map(str::to_string);
        let mut buffer = vec![];
        // position of the first byte where the end of line was not searched yet
        let mut searched = 0;
        loop {
            let has_data = self
                .http
                .read_body(&mut buffer, &mut || handler.idle())
                .map_err(|x| stream_error(as_query_error(x)))?;
            if !has_data {
                break;
            }
            let mut start = 0;
            while let Some(length) = memchr::memchr(b'\n', &buffer[searched..]) {
                let line = start..searched + length;
                if buffer[line.clone()].ends_with(b"\r") || !handler.line(&buffer[line])? {
                    buffer.drain(..start);
                    return Err(self.read_exception(buffer, tag.as_deref()));
                }
                searched += length + 1;
                start = searched;
            }
            buffer.drain(..start);
            searched = buffer.len();
        }
        if buffer.is_empty() {
            return Ok(());
        }
        Err(self.read_exception(buffer, tag.as_deref()))
    }

    /// Query has failed when its result was already being sent. The rest of the response contains the exception.
    fn read_exception(&mut self, mut data: Vec<u8>, tag: Option<&str>) -> DbError {
        // servers close the connection after the exception
        while matches!(self.http.read_body(&mut data, &mut || {}), Ok(true)) {}
        let text = String::from_utf8_lossy(&data);
        let message = tag.and_then(|tag| tagged_exception(&text, tag));
        // older servers send it as a row
        let rows: Option<Vec<String>> = serde_json::from_str(&text).ok();
        let message = message.or_else(|| Some(rows.as_ref()?.first()?.as_str()));
        exception(message.unwrap_or(text.trim()), STREAM_ERROR_PREFIX)
    }
}

/// Servers since 25.11 send exceptions as `\r\n__exception__\r\nTAG\r\nmessage\nlength TAG\r\n__exception__\r\n`.
fn tagged_exception<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let start = format!("{EXCEPTION_MARKER}\r\n{tag}\r\n");
    let (_, rest) = text.split_once(&start)?;
    // the end is missing when the connection was interrupted
    let end = format!(" {tag}\r\n{EXCEPTION_MARKER}");
    let rest = match rest.rfind(&end) {
        Some(end) => rest[..end].rsplit_once('\n').map_or(rest, |x| x.0),
        None => rest,
    };
    Some(rest.trim_end_matches('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries() {
        assert_eq!(clean_query("\u{feff} select 1 ;; \n"), "select 1 ");
        assert_eq!(clean_query(" ;; "), ";;");
        assert_eq!(clean_query(""), "");
        assert!(returns_rows("\n select*from x"));
        assert!(returns_rows("With x as (select 1) select 1"));
        assert!(returns_rows("SELECT"));
        assert!(!returns_rows("select_1"));
        assert!(!returns_rows("/* x */ select 1"));
        assert!(!returns_rows("é"));
    }

    #[test]
    fn exceptions() {
        let parse = parse_exception;
        assert_eq!(
            parse("Code: 60. DB::Exception: Table (a) is (X1). (UNKNOWN_TABLE) (version 25.8 (official build))"),
            Some(("Table (a) is (X1). ", "60", "UNKNOWN_TABLE"))
        );
        // error from another node of a cluster
        let nested =
            "Code: 57. DB::Exception: There was an error on [x]: Code: 58. DB::Exception: Exists. \
            (TABLE_EXISTS) (version 1). (TABLE_EXISTS) (version 1)";
        assert_eq!(parse(nested), Some(("Exists. ", "57", "TABLE_EXISTS")));
        assert_eq!(
            parse("Code: x Error: 1 Exception: (ABC)"),
            None,
            "empty message"
        );
        assert_eq!(parse("<html>Bad Gateway</html>"), None);
        let text = "\r\n__exception__\r\ntag\r\nfirst\nsecond\n13 tag\r\n__exception__\r\n";
        assert_eq!(tagged_exception(text, "tag"), Some("first\nsecond"));
        assert_eq!(
            tagged_exception("__exception__\r\ntag\r\nfirst\nsec", "tag"),
            Some("first\nsec")
        );
        assert_eq!(tagged_exception("x", "tag"), None);
    }
}
