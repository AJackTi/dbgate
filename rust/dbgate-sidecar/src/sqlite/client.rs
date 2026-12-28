//! Safe wrapper of the SQLite library, with behaviour of better-sqlite3.

use std::ffi::{c_char, c_int, CStr, CString};
use std::io::Write;
use std::path::Path;
use std::ptr;

use super::ffi::*;
use crate::db::{DbError, Row};
use crate::rows::{json_keys, write_binary, write_js_number, write_json_string, MAX_SAFE_INTEGER};

const BUSY_TIMEOUT_MS: c_int = 5000;
/// Maximal length of a string in V8, longer values are refused also by better-sqlite3
const MAX_LENGTH: c_int = (1 << 29) - 24;

pub struct Client {
    db: *mut Sqlite3,
}

// SAFETY: SQLite is compiled with SQLITE_THREADSAFE=2, connection can be used by any thread, but not by more
// threads at once. This type is not Sync and statements borrow it, so they cannot be moved separately.
unsafe impl Send for Client {}

impl Client {
    pub fn open(file: &str, is_read_only: bool) -> Result<Client, DbError> {
        let file = file.trim();
        let is_temporary = file.is_empty() || file == ":memory:";
        if is_temporary && is_read_only {
            return Err(DbError::from_text(
                "In-memory/temporary databases cannot be readonly",
            ));
        }
        let directory = Path::new(file).parent();
        let has_directory = directory.is_none_or(|x| x.as_os_str().is_empty() || x.exists());
        if !is_temporary && !has_directory {
            return Err(DbError::from_text(
                "Cannot open database because the directory does not exist",
            ));
        }
        let file = CString::new(file).map_err(|e| DbError::from_text(&e.to_string()))?;
        let flags = if is_read_only {
            SQLITE_OPEN_READONLY
        } else {
            SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE
        };
        let mut client = Client {
            db: ptr::null_mut(),
        };
        // SAFETY: the handle is valid also after an error (except of out of memory, handled by `error`),
        // it is closed only in `drop`
        unsafe {
            if sqlite3_open_v2(file.as_ptr(), &mut client.db, flags, ptr::null()) != SQLITE_OK {
                return Err(client.error());
            }
            sqlite3_busy_timeout(client.db, BUSY_TIMEOUT_MS);
            sqlite3_limit(client.db, SQLITE_LIMIT_LENGTH, MAX_LENGTH);
            sqlite3_limit(client.db, SQLITE_LIMIT_SQL_LENGTH, MAX_LENGTH);
            let enabled: c_int = 1;
            sqlite3_db_config(
                client.db,
                SQLITE_DBCONFIG_DEFENSIVE,
                enabled,
                ptr::null_mut::<c_int>(),
            );
        }
        Ok(client)
    }

    fn error(&self) -> DbError {
        // SAFETY: the message is valid until the next call, it is copied
        let message = unsafe { optional_text(sqlite3_errmsg(self.db)) };
        DbError::from_text(&message.unwrap_or_default())
    }

    pub fn is_in_transaction(&self) -> bool {
        // SAFETY: the connection is open
        unsafe { sqlite3_get_autocommit(self.db) == 0 }
    }

    /// Text must contain exactly one statement.
    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>, DbError> {
        let mut text = Vec::with_capacity(sql.len() + 1);
        text.extend_from_slice(sql.as_bytes());
        text.push(0);
        let length =
            c_int::try_from(text.len()).map_err(|_| DbError::from_text("statement too long"))?;
        let mut stmt = ptr::null_mut();
        let mut tail: *const c_char = ptr::null();
        // SAFETY: `text` is terminated by zero and lives longer than `tail`, which points into it
        let rest = unsafe {
            let sql = text.as_ptr().cast();
            if sqlite3_prepare_v2(self.db, sql, length, &mut stmt, &mut tail) != SQLITE_OK {
                return Err(self.error());
            }
            CStr::from_ptr(tail).to_bytes()
        };
        if stmt.is_null() {
            return Err(DbError::from_text(
                "The supplied SQL string contains no statements",
            ));
        }
        let mut statement = Statement {
            client: self,
            stmt,
            column_count: 0,
            keys: vec![],
        };
        if !is_empty_sql(rest) {
            return Err(DbError::from_text(
                "The supplied SQL string contains more than one statement",
            ));
        }
        // SAFETY: the statement is valid
        statement.column_count = unsafe { sqlite3_column_count(stmt) };
        Ok(statement)
    }

    /// Runs a statement, returned rows are ignored. Returns number of changed rows.
    pub fn run(&self, sql: &str) -> Result<u64, DbError> {
        self.prepare(sql)?.run()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // SAFETY: statements borrow the client, so all of them are already finalized
        unsafe { sqlite3_close(self.db) };
    }
}

/// Checks that there are only whitespaces, semicolons and comments.
fn is_empty_sql(mut sql: &[u8]) -> bool {
    loop {
        sql = match sql {
            [] => return true,
            [b' ' | b'\t' | b'\n' | b'\r' | 0x0c | b';', rest @ ..] => rest,
            [b'/', b'*', rest @ ..] => match rest.windows(2).position(|x| x == b"*/") {
                Some(end) => &rest[end + 2..],
                None => return true,
            },
            [b'-', b'-', rest @ ..] => match rest.iter().position(|x| *x == b'\n') {
                Some(end) => &rest[end + 1..],
                None => return true,
            },
            _ => return false,
        }
    }
}

/// # Safety
/// `text` must be null or a valid string terminated by zero.
unsafe fn optional_text(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    Some(CStr::from_ptr(text).to_string_lossy().into_owned())
}

pub struct Column {
    pub name: String,
    pub data_type: Option<String>,
    pub database: Option<String>,
    pub table: Option<String>,
    pub origin: Option<String>,
}

/// Prepared statement. When it is used as a row, it writes values of the current row.
pub struct Statement<'a> {
    client: &'a Client,
    stmt: *mut Stmt,
    column_count: c_int,
    /// Index of the column and its JSON key
    keys: Vec<(c_int, Vec<u8>)>,
}

impl Statement<'_> {
    pub fn returns_rows(&self) -> bool {
        self.column_count > 0
    }

    pub fn columns(&self) -> Vec<Column> {
        (0..self.column_count)
            // SAFETY: indexes are valid, returned strings are copied
            .map(|index| unsafe {
                Column {
                    name: optional_text(sqlite3_column_name(self.stmt, index)).unwrap_or_default(),
                    data_type: optional_text(sqlite3_column_decltype(self.stmt, index)),
                    database: optional_text(sqlite3_column_database_name(self.stmt, index)),
                    table: optional_text(sqlite3_column_table_name(self.stmt, index)),
                    origin: optional_text(sqlite3_column_origin_name(self.stmt, index)),
                }
            })
            .collect()
    }

    pub fn run(&mut self) -> Result<u64, DbError> {
        let db = self.client.db;
        // SAFETY: the connection and the statement are valid
        unsafe {
            let total_changes = sqlite3_total_changes(db);
            sqlite3_step(self.stmt);
            if sqlite3_reset(self.stmt) != SQLITE_OK {
                return Err(self.client.error());
            }
            Ok(if sqlite3_total_changes(db) == total_changes {
                0
            } else {
                sqlite3_changes(db) as u64
            })
        }
    }

    pub fn for_each_row(&mut self, mut callback: impl FnMut(&dyn Row)) -> Result<(), DbError> {
        let names: Vec<String> = self.columns().into_iter().map(|x| x.name).collect();
        // object in JS contains only the last one of columns with the same name
        let (indexes, unique_names): (Vec<_>, Vec<_>) = names
            .iter()
            .enumerate()
            .filter(|(index, name)| !names[index + 1..].contains(name))
            .map(|(index, name)| (index as c_int, name.clone()))
            .unzip();
        self.keys = indexes.into_iter().zip(json_keys(&unique_names)).collect();
        loop {
            // SAFETY: the statement is valid
            match unsafe { sqlite3_step(self.stmt) } {
                SQLITE_ROW => callback(self),
                SQLITE_DONE => return Ok(()),
                _ => return Err(self.client.error()),
            }
        }
    }

    /// Value converted to text or blob, valid until the next step.
    fn bytes(&self, index: c_int, is_text: bool) -> &[u8] {
        // SAFETY: pointer is valid until the next step or another conversion of the same column,
        // length must be read after the pointer
        unsafe {
            let data: *const u8 = if is_text {
                sqlite3_column_text(self.stmt, index)
            } else {
                sqlite3_column_blob(self.stmt, index).cast()
            };
            let length = sqlite3_column_bytes(self.stmt, index);
            if data.is_null() || length <= 0 {
                return &[];
            }
            std::slice::from_raw_parts(data, length as usize)
        }
    }
}

impl Row for Statement<'_> {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.push(b'{');
        for (index, key) in &self.keys {
            let index = *index;
            out.extend_from_slice(key);
            // SAFETY: called only from `for_each_row`, when the statement has a row
            match unsafe { sqlite3_column_type(self.stmt, index) } {
                SQLITE_INTEGER => {
                    let value = unsafe { sqlite3_column_int64(self.stmt, index) };
                    if value.unsigned_abs() <= MAX_SAFE_INTEGER {
                        write!(out, "{value}").expect("writing to memory");
                    } else {
                        write!(out, "{{\"$bigint\":\"{value}\"}}").expect("writing to memory");
                    }
                }
                SQLITE_FLOAT => {
                    write_js_number(out, unsafe { sqlite3_column_double(self.stmt, index) });
                }
                SQLITE_TEXT => {
                    write_json_string(out, &String::from_utf8_lossy(self.bytes(index, true)));
                }
                SQLITE_BLOB => write_binary(out, self.bytes(index, false)),
                _ => out.extend_from_slice(b"null"),
            }
        }
        out.push(b'}');
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: the statement is finalized only here
        unsafe { sqlite3_finalize(self.stmt) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(client: &Client, sql: &str) -> Result<String, String> {
        let mut out = vec![];
        let mut statement = client.prepare(sql).map_err(|e| e.to_string())?;
        statement
            .for_each_row(|row| row.write_json(&mut out))
            .map_err(|e| e.to_string())?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn values() {
        let client = Client::open(":memory:", false).unwrap();
        assert_eq!(
            rows(
                &client,
                "SELECT 9007199254740991 a, -9007199254740992 b, 1.0 c, x'00ff' d, 'é' || char(0) e, NULL f, 9e999 g, 1 a"
            )
            .unwrap(),
            r#"{"b":{"$bigint":"-9007199254740992"},"c":1,"d":{"$binary":{"base64":"AP8="}},"e":"é\u0000","f":null,"g":null,"a":1}"#
        );
    }

    #[test]
    fn statements() {
        let client = Client::open("", false).unwrap();
        assert!(rows(&client, "SELECT 1; -- x\n /* y */ ;").is_ok());
        assert!(rows(&client, "SELECT 1; SELECT 2")
            .unwrap_err()
            .contains("more than one"));
        assert!(rows(&client, " -- x")
            .unwrap_err()
            .contains("no statements"));
        assert_eq!(client.run("CREATE TABLE t (a)").unwrap(), 0);
        assert_eq!(client.run("INSERT INTO t VALUES (1), (2)").unwrap(), 2);
        assert_eq!(client.run("CREATE TABLE u (a)").unwrap(), 0);
        assert_eq!(client.run("DELETE FROM t LIMIT 1").unwrap(), 1);
        assert!(!client.is_in_transaction());
        client.run("BEGIN").unwrap();
        assert!(client.is_in_transaction());
    }
}
