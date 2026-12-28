//! Used part of the SQLite C API, the library is compiled by build.rs

use std::ffi::{c_char, c_double, c_int, c_uchar, c_void};

#[repr(C)]
pub struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
pub struct Stmt {
    _private: [u8; 0],
}

pub const SQLITE_OK: c_int = 0;
pub const SQLITE_ROW: c_int = 100;
pub const SQLITE_DONE: c_int = 101;

pub const SQLITE_INTEGER: c_int = 1;
pub const SQLITE_FLOAT: c_int = 2;
pub const SQLITE_TEXT: c_int = 3;
pub const SQLITE_BLOB: c_int = 4;

pub const SQLITE_OPEN_READONLY: c_int = 1;
pub const SQLITE_OPEN_READWRITE: c_int = 2;
pub const SQLITE_OPEN_CREATE: c_int = 4;

pub const SQLITE_LIMIT_LENGTH: c_int = 0;
pub const SQLITE_LIMIT_SQL_LENGTH: c_int = 1;
pub const SQLITE_DBCONFIG_DEFENSIVE: c_int = 1010;

extern "C" {
    pub fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut Sqlite3,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    pub fn sqlite3_close(db: *mut Sqlite3) -> c_int;
    pub fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
    pub fn sqlite3_busy_timeout(db: *mut Sqlite3, ms: c_int) -> c_int;
    pub fn sqlite3_limit(db: *mut Sqlite3, id: c_int, value: c_int) -> c_int;
    pub fn sqlite3_db_config(db: *mut Sqlite3, option: c_int, ...) -> c_int;
    pub fn sqlite3_get_autocommit(db: *mut Sqlite3) -> c_int;
    pub fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
    pub fn sqlite3_total_changes(db: *mut Sqlite3) -> c_int;

    pub fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        sql: *const c_char,
        length: c_int,
        stmt: *mut *mut Stmt,
        tail: *mut *const c_char,
    ) -> c_int;
    pub fn sqlite3_step(stmt: *mut Stmt) -> c_int;
    pub fn sqlite3_reset(stmt: *mut Stmt) -> c_int;
    pub fn sqlite3_finalize(stmt: *mut Stmt) -> c_int;

    pub fn sqlite3_column_count(stmt: *mut Stmt) -> c_int;
    pub fn sqlite3_column_name(stmt: *mut Stmt, index: c_int) -> *const c_char;
    pub fn sqlite3_column_decltype(stmt: *mut Stmt, index: c_int) -> *const c_char;
    pub fn sqlite3_column_database_name(stmt: *mut Stmt, index: c_int) -> *const c_char;
    pub fn sqlite3_column_table_name(stmt: *mut Stmt, index: c_int) -> *const c_char;
    pub fn sqlite3_column_origin_name(stmt: *mut Stmt, index: c_int) -> *const c_char;

    pub fn sqlite3_column_type(stmt: *mut Stmt, index: c_int) -> c_int;
    pub fn sqlite3_column_int64(stmt: *mut Stmt, index: c_int) -> i64;
    pub fn sqlite3_column_double(stmt: *mut Stmt, index: c_int) -> c_double;
    pub fn sqlite3_column_text(stmt: *mut Stmt, index: c_int) -> *const c_uchar;
    pub fn sqlite3_column_blob(stmt: *mut Stmt, index: c_int) -> *const c_void;
    pub fn sqlite3_column_bytes(stmt: *mut Stmt, index: c_int) -> c_int;
}
