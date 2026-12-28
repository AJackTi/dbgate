//! Messages of the TTC protocol: login, execution of SQL and fetching of rows.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use base64::Engine;
use chrono::{Local, Offset};

use super::auth::Credentials;
use super::protocol::{Accepted, Channel, ReadError, ReadResult, Writer};
use super::statement::Statement;
use super::types::*;
use crate::db::{ConnectFailure, DbError, DbMessage};
use crate::ipc;
use crate::net::Stream;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const DRIVER_NAME: &str = concat!("dbgate-sidecar : ", env!("CARGO_PKG_VERSION"), " thn");
/// Version of node-oracledb 6.0, whose behaviour is expected from the server
const CLIENT_VERSION: u32 = 6 << 24;

const MESSAGE_PROTOCOL: u8 = 1;
const MESSAGE_DATA_TYPES: u8 = 2;
const MESSAGE_FUNCTION: u8 = 3;
const MESSAGE_ERROR: u8 = 4;
const MESSAGE_ROW_HEADER: u8 = 6;
const MESSAGE_ROW_DATA: u8 = 7;
const MESSAGE_PARAMETER: u8 = 8;
const MESSAGE_STATUS: u8 = 9;
const MESSAGE_WARNING: u8 = 15;
const MESSAGE_DESCRIBE_INFO: u8 = 16;
const MESSAGE_PIGGYBACK: u8 = 17;
const MESSAGE_BIT_VECTOR: u8 = 21;
const MESSAGE_SERVER_PIGGYBACK: u8 = 23;
const MESSAGE_IMPLICIT_RESULTS: u8 = 27;

const FUNCTION_FETCH: u8 = 5;
const FUNCTION_LOGOFF: u8 = 9;
const FUNCTION_EXECUTE: u8 = 94;
const FUNCTION_CLOSE_CURSORS: u8 = 105;
const FUNCTION_AUTH_PHASE_TWO: u8 = 115;
const FUNCTION_AUTH_PHASE_ONE: u8 = 118;

const EXECUTE_PARSE: u32 = 0x01;
const EXECUTE_DEFINE: u32 = 0x10;
const EXECUTE_EXECUTE: u32 = 0x20;
const EXECUTE_FETCH: u32 = 0x40;
const EXECUTE_NOT_PLSQL: u32 = 0x8000;
const EXECUTE_FLAG_IMPLICIT_RESULTS: u32 = 0x8000;

const LOGON_WITH_PASSWORD: u32 = 0x101;
const VERIFIER_12C: u64 = 0x4815;

/// Position of the version in capabilities
const CAPABILITY_VERSION: usize = 7;
const VERSION_12_2: u8 = 8;
const VERSION_12_2_EXT_1: u8 = 9;
const VERSION_20_1: u8 = 14;
const VERSION_23_1: u8 = 17;
const VERSION_23_1_EXT_1: u8 = 18;
const VERSION_23_1_EXT_3: u8 = 20;
pub const VERSION_MAX: u8 = 24;

const CHARSET_UTF8: u16 = 873;
const CHARSET_UTF16: u16 = 2000;
const MAX_LONG_SIZE: u32 = 0x7fff_ffff;
const LOB_PREFETCH: u32 = 0x200_0000;
const JSON_MAX_SIZE: u32 = 32 * 1024 * 1024;
const VECTOR_MAX_SIZE: u32 = 1024 * 1024;
const BIND_USE_INDICATORS: u8 = 1;

const ERROR_NO_DATA_FOUND: u64 = 1403;
const ERROR_COMPILATION: u64 = 24344;
const ERROR_INVALID_CURSOR: u64 = 24338;

/// Errors after which the connection is closed, see adjustErrorXref in errors.js.
const CLOSING_ERRORS: [u64; 27] = [
    22, 28, 31, 45, 378, 600, 602, 603, 609, 1012, 1041, 1043, 1089, 1092, 2396, 3113, 3114, 3122,
    3135, 12153, 12537, 12547, 12570, 12583, 27146, 28511, 56600,
];
pub const CONNECTION_CLOSED: &str = "NJS-500: connection to Oracle Database was closed or broken";

/// The JS driver delivers rows by these groups, so rows before an error are lost only from the last one.
const GROUP_SIZE: usize = 100;
/// Number of rows fetched by the JS driver together with the execution
const JS_PREFETCH: usize = 2;
/// Rows before an error are lost by the server from the whole fetch, so the first ones are loaded like in JS.
const SMALL_FETCHES_COUNT: usize = 10;
const FETCH_SIZE: usize = 1000;
/// Used when nothing is delivered after an error
const FETCH_ALL_SIZE: usize = 5000;

pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub service_name: String,
    pub user: String,
    pub password: String,
    /// The oldest protocol which has to work, used by tests.
    pub max_version: u8,
}

/// Position of a value in the batch
type Cell = Option<Range<usize>>;

/// Received rows
#[derive(Default)]
pub struct Batch {
    data: Vec<u8>,
    cells: Vec<Cell>,
    column_count: usize,
}

impl Batch {
    pub fn row_count(&self) -> usize {
        self.cells.len() / self.column_count.max(1)
    }

    pub fn values(&self, row: usize) -> impl Iterator<Item = Option<&[u8]>> {
        let start = row * self.column_count;
        self.cells[start..start + self.column_count]
            .iter()
            .map(|x| x.clone().map(|x| &self.data[x]))
    }

    fn push(&mut self, value: Option<&[u8]>) {
        let start = self.data.len();
        self.data.extend_from_slice(value.unwrap_or_default());
        self.cells.push(value.map(|_| start..self.data.len()));
    }
}

/// Receives rows of one query by groups of the same size as in JS. The last group is lost when the query fails.
pub trait RowHandler {
    /// `time_zone` is used for TIMESTAMP WITH LOCAL TIME ZONE.
    fn columns(&mut self, _columns: &[Column], _time_zone: i32) {}
    fn rows(&mut self, _columns: &[Column], _batch: &Batch) -> Result<(), String> {
        Ok(())
    }
    /// Rows received before an error are used.
    fn uses_partial_result(&self) -> bool {
        false
    }
    /// Called when the server has not sent anything for a while, only if `wants_idle` is true.
    fn idle(&mut self) {}
    fn wants_idle(&self) -> bool {
        false
    }
}

pub struct IgnoreRows;
impl RowHandler for IgnoreRows {}

#[derive(Default)]
struct ServerError {
    number: u64,
    position: Option<i64>,
    text: String,
}

/// State of the running statement
struct Execution<'a> {
    handler: &'a mut dyn RowHandler,
    columns: Vec<Column>,
    /// Minutes
    time_zone: i32,
    cursor: u32,
    batch: Batch,
    /// The last row of the previous batch, its values can be repeated.
    previous: Batch,
    /// Columns which are sent, others are the same as in the previous row
    bit_vector: Option<Vec<u8>>,
    has_header: bool,
    is_ticking: bool,
    is_finished: bool,
    row_count: u64,
    error: Option<ServerError>,
    failure: Option<String>,
    /// Name of a column which has to be loaded by the JS driver
    unsupported: Option<String>,
}

impl<'a> Execution<'a> {
    fn new(handler: &'a mut dyn RowHandler) -> Execution<'a> {
        Execution {
            handler,
            columns: vec![],
            time_zone: 0,
            cursor: 0,
            batch: Batch::default(),
            previous: Batch::default(),
            bit_vector: None,
            has_header: false,
            is_ticking: false,
            is_finished: false,
            row_count: 0,
            error: None,
            failure: None,
            unsupported: None,
        }
    }

    fn send_header(&mut self) {
        if !self.has_header && self.unsupported.is_none() {
            self.has_header = true;
            self.handler.columns(&self.columns, self.time_zone);
        }
    }

    fn flush(&mut self) {
        self.send_header();
        if self.failure.is_none() && self.unsupported.is_none() {
            self.failure = self.handler.rows(&self.columns, &self.batch).err();
        }
        std::mem::swap(&mut self.batch, &mut self.previous);
        self.batch.data.clear();
        self.batch.cells.clear();
        self.batch.column_count = self.columns.len();
    }

    fn is_repeated(&self, column: usize) -> bool {
        self.bit_vector
            .as_ref()
            .and_then(|x| x.get(column / 8))
            .is_some_and(|x| x & (1 << (column % 8)) == 0)
    }

    fn repeat_value(&mut self, column: usize) {
        let count = self.columns.len();
        if self.batch.cells.len() >= count {
            let cell = self.batch.cells[self.batch.cells.len() - count].clone();
            return self.batch.cells.push(cell);
        }
        let row = self.previous.row_count().checked_sub(1);
        let value = row.and_then(|x| self.previous.values(x).nth(column).flatten());
        self.batch.push(value);
    }
}

pub struct Client {
    channel: Channel,
    sequence: u8,
    version: u8,
    /// Longer values are followed by other fields.
    max_string_size: u32,
    cursors_to_close: Vec<u32>,
    /// Minutes, None when it is a named region
    database_time_zone: Option<i32>,
    database_region: String,
}

fn hostname() -> String {
    let from_env = |name| std::env::var(name).ok();
    from_env("HOSTNAME")
        .or_else(|| from_env("COMPUTERNAME"))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|x| sanitize(x.trim()))
        .filter(|x| !x.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .map(|x| sanitize(&x))
        .ok()
        .filter(|x| !x.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|x| match x {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => x,
            _ => '?',
        })
        .collect()
}

/// Client capabilities, positions are from capabilities.js of node-oracledb.
fn compile_capabilities(version: u8) -> [u8; 53] {
    let mut res = [0; 53];
    for (index, value) in [
        (0, 6),   // SQL version
        (4, 234), // logon types
        (5, 24),  // implicit pool and messages about tokens
        (CAPABILITY_VERSION, version),
        (8, 1), // the server converts defined columns
        (9, 1),
        (15, 41), // bit vectors, status after calls
        (16, 144),
        (17, 3),
        (18, 7),
        (19, 3),
        (21, 1),
        (23, 207), // LOBs with prefetched data
        (26, 4),
        (27, 1),
        (31, 16),
        (34, 12),
        (35, 32),
        (37, 184), // implicit results, long values in chunks
        (39, 8),
        (40, 4),
        (42, 5), // LOBs up to 2 GB
        (44, 8), // vectors
        (52, 3), // binary and sparse vectors
    ] {
        res[index] = value;
    }
    res
}

const RUNTIME_CAPABILITIES: [u8; 7] = [2, 1, 0, 0, 0, 0, 5];

/// The same statement as in JS, also with its format of the offset.
fn time_zone_statement(offset_minutes: i32) -> String {
    let sign = if offset_minutes >= 60 { '+' } else { '-' };
    let hours = (offset_minutes / 60).abs();
    let minutes = (offset_minutes % 60).abs();
    format!("ALTER SESSION SET TIME_ZONE ='{sign}{hours:02}:{minutes}'\0")
}

fn local_offset_minutes() -> i32 {
    Local::now().offset().fix().local_minus_utc() / 60
}

fn lost(reason: &ReadError) -> DbError {
    match reason {
        ReadError::Protocol(text) => DbError::Connection(format!(
            "DBGM-00000 Unexpected response from Oracle Database: {text}"
        )),
        ReadError::Connection(text) => {
            ipc::log("debug", &format!("DBGM-00000 Connection lost: {text}"));
            DbError::Connection(CONNECTION_CLOSED.to_string())
        }
        ReadError::Break => DbError::Connection(CONNECTION_CLOSED.to_string()),
    }
}

impl ServerError {
    fn into_db_error(self) -> DbError {
        let mut text = self.text;
        if text.find(':').is_some_and(|x| x > 0) {
            text.push_str(&format!(
                "\nHelp: https://docs.oracle.com/error-help/db/ora-{:05}/",
                self.number
            ));
        }
        if CLOSING_ERRORS.contains(&self.number) {
            return DbError::Connection(format!("{CONNECTION_CLOSED}\n{text}"));
        }
        let prefix = match self.number {
            ERROR_COMPILATION => "NJS-700: creation succeeded with compilation errors\n",
            ERROR_INVALID_CURSOR => "NJS-107: invalid cursor\n",
            _ => "",
        };
        let mut message = DbMessage::from_text(&format!("{prefix}{text}"));
        if let Some(position) = self.position {
            message.fields.insert("offset".into(), position.into());
        }
        DbError::Db(message)
    }
}

impl Client {
    pub fn connect(options: &ConnectOptions) -> Result<Client, ConnectFailure> {
        // the JS driver reports details of errors, when the login has not started yet
        let unsupported = |text: String| ConnectFailure::Unsupported(text);
        let stream = Stream::connect_tcp(&options.host, options.port, Some(CONNECT_TIMEOUT))
            .map_err(|x| unsupported(x.to_string()))?;
        let mut channel = Channel::new(stream);
        channel.set_connect_timeout(Some(CONNECT_TIMEOUT))?;
        let connection_id = base64::engine::general_purpose::STANDARD.encode(uuid::Uuid::new_v4());
        let connect_data = format!(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST={})(PORT={}))(CONNECT_DATA=(SERVICE_NAME={})\
             (CID=(PROGRAM=dbgate-sidecar)(HOST={})(USER={}))(CONNECTION_ID={connection_id})))",
            options.host,
            options.port,
            options.service_name,
            hostname(),
            username()
        );
        match channel.connect(&connect_data) {
            Ok(Accepted::Yes) => {}
            Ok(Accepted::No(reason)) => return Err(unsupported(reason)),
            Err(err) => return Err(unsupported(format!("{err:?}"))),
        }
        let mut client = Client {
            channel,
            sequence: 1,
            version: options.max_version,
            max_string_size: 4000,
            cursors_to_close: vec![],
            database_time_zone: None,
            database_region: String::new(),
        };
        let has_time_zone = client
            .negotiate()
            .map_err(|err| unsupported(format!("{err:?}")))?;
        client.login(options)?;
        client.channel.set_connect_timeout(None)?;
        if !has_time_zone {
            client.load_database_time_zone()?;
        }
        Ok(client)
    }

    /// Returns true when the time zone of the database is known.
    fn negotiate(&mut self) -> ReadResult<bool> {
        let mut message = Writer::default();
        message.raw(&[MESSAGE_PROTOCOL, 6, 0]);
        message.raw(b"dbgate-sidecar\0");
        self.channel.send(&message)?;
        if self.channel.u8()? != MESSAGE_PROTOCOL {
            return Err(ReadError::Protocol("protocol negotiation".to_string()));
        }
        let channel = &mut self.channel;
        channel.skip(2)?;
        // name of the server
        while channel.u8()? != 0 {}
        channel.skip(3)?;
        let count = channel.u16_le()?;
        channel.skip(usize::from(count) * 5)?;
        let length = channel.u16_be()?;
        let info = channel.raw(length.into())?;
        let info_byte = |index: usize| info.get(index).copied().unwrap_or(0);
        let position = 6 + usize::from(info_byte(5)) + usize::from(info_byte(6));
        let charset = u16::from_be_bytes([info_byte(position + 3), info_byte(position + 4)]);
        if charset != CHARSET_UTF16 {
            return Err(ReadError::Protocol(format!("national charset {charset}")));
        }
        let mut compile = compile_capabilities(self.version);
        if let Some(server) = channel.bytes()?.and_then(|x| x.get(CAPABILITY_VERSION)) {
            self.version = self.version.min(*server);
        }
        compile[CAPABILITY_VERSION] = self.version;
        let mut runtime = RUNTIME_CAPABILITIES;
        if let Some(server) = channel.bytes()? {
            let has = |index: usize, mask: u8| server.get(index).is_some_and(|x| x & mask != 0);
            if !has(1, 1) {
                runtime[1] = 0;
            }
            if has(6, 4) {
                self.max_string_size = 32767;
            }
        }

        let mut message = Writer::default();
        message.u8(MESSAGE_DATA_TYPES);
        message.raw(&CHARSET_UTF8.to_le_bytes());
        message.raw(&CHARSET_UTF8.to_le_bytes());
        message.u8(3);
        message.bytes(&compile);
        message.bytes(&runtime);
        let has_time_zone = runtime[1] != 0;
        if has_time_zone {
            let offset = local_offset_minutes();
            message.raw(&[0x80, 0, 0, 0]);
            message.raw(&[(offset / 60 + 60) as u8, (offset % 60 + 60) as u8]);
            message.raw(&[0x80, 0, 0, 0, 0]);
        }
        for (data_type, transferred, representation) in negotiated_types() {
            message.u16(data_type);
            message.u16(transferred);
            message.u16(representation);
            message.u16(0);
        }
        message.u16(0);
        self.channel.send(&message)?;
        if self.channel.u8()? != MESSAGE_DATA_TYPES {
            return Err(ReadError::Protocol("data type negotiation".to_string()));
        }
        if has_time_zone {
            let zone = self.channel.raw(11)?;
            let (hours, minutes) = (i32::from(zone[4]), i32::from(zone[5]));
            // otherwise it is an ID of a region
            if hours <= 120 {
                self.database_time_zone = Some((hours - 60) * 60 + minutes - 60);
            }
        }
        while self.channel.u16_be()? != 0 {
            if self.channel.u16_be()? != 0 {
                self.channel.skip(4)?;
            }
        }
        Ok(self.database_time_zone.is_some())
    }

    fn start_function(&mut self, function: u8) -> Writer {
        let mut message = Writer::default();
        if !self.cursors_to_close.is_empty() {
            self.write_header(&mut message, MESSAGE_PIGGYBACK, FUNCTION_CLOSE_CURSORS);
            message.u8(1);
            message.length(self.cursors_to_close.len());
            for cursor in self.cursors_to_close.drain(..) {
                message.ub4(cursor);
            }
        }
        self.write_header(&mut message, MESSAGE_FUNCTION, function);
        message
    }

    fn write_header(&mut self, message: &mut Writer, message_type: u8, function: u8) {
        message.raw(&[message_type, function, self.sequence]);
        self.sequence = self.sequence.wrapping_add(1);
        if self.version >= VERSION_23_1_EXT_1 {
            message.ub4(0);
        }
    }

    fn login(&mut self, options: &ConnectOptions) -> Result<(), ConnectFailure> {
        let user = options.user.trim();
        let mut message = self.start_function(FUNCTION_AUTH_PHASE_ONE);
        let write_user = |message: &mut Writer, pair_count: u32, first_pointer: u8| {
            message.u8(1);
            message.length(user.len());
            message.ub4(LOGON_WITH_PASSWORD);
            message.u8(1);
            message.ub4(pair_count);
            message.raw(&[first_pointer, 1]);
            message.bytes(user.as_bytes());
        };
        write_user(&mut message, 5, 0);
        message.key_value("AUTH_TERMINAL", "unknown", 0);
        message.key_value("AUTH_PROGRAM_NM", "dbgate-sidecar", 0);
        message.key_value("AUTH_MACHINE", &hostname(), 0);
        message.key_value("AUTH_PID", &std::process::id().to_string(), 0);
        message.key_value("AUTH_SID", &username(), 0);
        let (session, verifier) = self.exchange_login(&message)?;
        if verifier != VERIFIER_12C {
            return Err(ConnectFailure::Unsupported(format!(
                "password verifier {verifier:#x}"
            )));
        }

        let credentials = Credentials::new(&session, &options.password)
            .map_err(|text| DbError::Connection(format!("DBGM-00000 {text}")))?;
        let mut message = self.start_function(FUNCTION_AUTH_PHASE_TWO);
        write_user(&mut message, 7, 1);
        message.key_value("AUTH_SESSKEY", &credentials.session_key, 1);
        message.key_value("AUTH_PBKDF2_SPEEDY_KEY", &credentials.speedy_key, 0);
        message.key_value("SESSION_CLIENT_CHARSET", "873", 0);
        message.key_value("SESSION_CLIENT_DRIVER_NAME", DRIVER_NAME, 0);
        message.key_value("SESSION_CLIENT_VERSION", &CLIENT_VERSION.to_string(), 0);
        let statement = time_zone_statement(local_offset_minutes());
        message.key_value("AUTH_ALTER_SESSION", &statement, 1);
        message.key_value("AUTH_PASSWORD", &credentials.password, 0);
        let (session, _) = self.exchange_login(&message)?;
        if !credentials.verify_server(&session) {
            let text = "NJS-173: Invalid server response to connection request";
            return Err(DbError::Connection(text.to_string()).into());
        }
        Ok(())
    }

    /// Returns values from the response and type of the verifier.
    fn exchange_login(
        &mut self,
        message: &Writer,
    ) -> Result<(HashMap<String, String>, u64), DbError> {
        self.channel.send(message)?;
        let mut values = HashMap::new();
        let mut verifier = 0;
        loop {
            match self.read_login_message(&mut values, &mut verifier) {
                Ok(None) | Err(ReadError::Break) => {}
                Ok(Some(error)) if error.number == 0 => return Ok((values, verifier)),
                Ok(Some(error)) => return Err(error.into_db_error()),
                Err(err) => return Err(lost(&err)),
            }
        }
    }

    /// Returns a message which ends the response.
    fn read_login_message(
        &mut self,
        values: &mut HashMap<String, String>,
        verifier: &mut u64,
    ) -> ReadResult<Option<ServerError>> {
        self.channel.start_message();
        match self.channel.u8()? {
            MESSAGE_PARAMETER => {
                for _ in 0..self.channel.int()? {
                    let key = self.channel.sized_text()?;
                    let value = self.channel.sized_text()?;
                    let flags = self.channel.unsigned()?;
                    if key == "AUTH_VFR_DATA" {
                        *verifier = flags;
                    }
                    values.insert(key, value);
                }
                Ok(None)
            }
            MESSAGE_ERROR => self.read_error().map(|x| Some(x.error)),
            other => self.read_other_message(other),
        }
    }

    fn load_database_time_zone(&mut self) -> Result<(), DbError> {
        struct Zone(String);
        impl RowHandler for Zone {
            fn rows(&mut self, _: &[Column], batch: &Batch) -> Result<(), String> {
                if batch.row_count() > 0 {
                    let value = batch.values(0).next().flatten().unwrap_or_default();
                    self.0 = String::from_utf8_lossy(value).into_owned();
                }
                Ok(())
            }
        }
        let mut zone = Zone(String::new());
        self.query("SELECT DBTIMEZONE FROM DUAL", None, &mut zone)?;
        self.database_time_zone = parse_fixed_zone(&zone.0);
        self.database_region = zone.0;
        Ok(())
    }

    /// Time zone of values with type TIMESTAMP WITH LOCAL TIME ZONE
    pub fn database_time_zone(&self) -> Result<i32, String> {
        self.database_time_zone.ok_or_else(|| {
            format!(
                "NJS-201: TIMESTAMP WITH LOCAL TIME ZONE is not supported in Thin mode when DBTIMEZONE is a region: {}. \
                 Use a fixed-offset DBTIMEZONE, such as +00:00, to use this type in Thin mode.",
                self.database_region
            )
        })
    }

    /// Runs one statement, rows are passed to the handler. Returns count of processed rows, if it is known.
    pub fn query(
        &mut self,
        sql: &str,
        timeout: Option<Duration>,
        handler: &mut dyn RowHandler,
    ) -> Result<Option<u64>, DbError> {
        let statement = Statement::parse(sql);
        if !statement.bind_names.is_empty() {
            return Err(DbError::from_text(&format!(
                "NJS-098: {} bind placeholders were used in the SQL statement but 0 bind values were provided",
                statement.bind_names.len()
            )));
        }
        let is_ticking = timeout.is_some() || handler.wants_idle();
        if is_ticking {
            self.channel.start_ticking(timeout)?;
        }
        let mut execution = Execution::new(handler);
        execution.is_ticking = is_ticking;
        let res = self.run(sql, &statement, &mut execution);
        if execution.cursor != 0 {
            self.cursors_to_close.push(execution.cursor);
        }
        let row_count = execution.row_count;
        let failure = execution.failure.take();
        let is_interrupted = is_ticking && self.channel.stop_ticking()?;
        match res {
            Err(DbError::Db(_)) if is_interrupted => Err(DbError::from_text(&format!(
                "NJS-123: call timeout of {} ms exceeded",
                timeout.unwrap_or_default().as_millis()
            ))),
            Err(err) => Err(err),
            Ok(()) => match failure {
                Some(text) => Err(DbError::from_text(&text)),
                None => Ok((!statement.is_query && !statement.is_plsql).then_some(row_count)),
            },
        }
    }

    fn run(
        &mut self,
        sql: &str,
        statement: &Statement,
        execution: &mut Execution,
    ) -> Result<(), DbError> {
        let is_partial = execution.handler.uses_partial_result();
        let row_count = if is_partial { JS_PREFETCH } else { FETCH_SIZE };
        let message = self.execute_message(sql, statement, row_count);
        self.exchange(&message, execution)?;
        if let Some(name) = &execution.unsupported {
            return Err(DbError::unsupported(&format!("data type of column {name}")));
        }
        if !statement.is_query {
            return Ok(());
        }
        if execution.columns.iter().any(Column::needs_define) {
            let message = self.define_message(execution, row_count);
            self.exchange(&message, execution)?;
        }
        execution.send_header();
        let mut fetch_count = 0;
        while !execution.is_finished && execution.failure.is_none() {
            let row_count = match execution.batch.row_count() {
                _ if !is_partial => FETCH_ALL_SIZE,
                _ if fetch_count >= SMALL_FETCHES_COUNT => FETCH_SIZE,
                pending => GROUP_SIZE - pending,
            };
            fetch_count += 1;
            let mut message = self.start_function(FUNCTION_FETCH);
            message.ub4(execution.cursor);
            message.length(row_count);
            self.exchange(&message, execution)?;
        }
        execution.flush();
        Ok(())
    }

    fn execute_message(&mut self, sql: &str, statement: &Statement, row_count: usize) -> Writer {
        let mut options = EXECUTE_PARSE | EXECUTE_EXECUTE;
        if statement.is_query {
            options |= EXECUTE_FETCH;
        }
        if !statement.is_plsql {
            options |= EXECUTE_NOT_PLSQL;
        }
        let row_count = if statement.is_query {
            row_count as u32
        } else {
            1
        };
        let mut message = self.start_function(FUNCTION_EXECUTE);
        self.write_execute(&mut message, options, 0, sql.len(), row_count, 0);
        message.bytes(sql.as_bytes());
        message.ub4(1);
        message.ub4(u32::from(!statement.is_query));
        write_execute_flags(
            &mut message,
            statement.is_query,
            EXECUTE_FLAG_IMPLICIT_RESULTS,
        );
        message
    }

    /// Requests values of LOBs directly in rows.
    fn define_message(&mut self, execution: &Execution, row_count: usize) -> Writer {
        let mut message = self.start_function(FUNCTION_EXECUTE);
        let options = EXECUTE_DEFINE | EXECUTE_NOT_PLSQL;
        let row_count = row_count as u32;
        self.write_execute(
            &mut message,
            options,
            execution.cursor,
            0,
            row_count,
            execution.columns.len(),
        );
        message.ub4(0);
        message.ub4(row_count);
        write_execute_flags(&mut message, true, 0);
        for column in &execution.columns {
            let (max_size, flags, prefetch) = match column.type_id {
                CLOB | BLOB => (MAX_LONG_SIZE, 0, 0),
                JSON => (JSON_MAX_SIZE, LOB_PREFETCH, JSON_MAX_SIZE),
                VECTOR => (VECTOR_MAX_SIZE, LOB_PREFETCH, VECTOR_MAX_SIZE),
                _ => (column.max_size, 0, 0),
            };
            let (type_id, max_size) = match column.fetch_type() {
                ROWID | UROWID => (VARCHAR, 5267),
                other => (other, max_size),
            };
            self.write_type(&mut message, type_id, max_size, flags, column, prefetch);
        }
        message
    }

    fn write_type(
        &self,
        message: &mut Writer,
        type_id: u8,
        max_size: u32,
        flags: u32,
        column: &Column,
        prefetch: u32,
    ) {
        message.raw(&[type_id, BIND_USE_INDICATORS, 0, 0]);
        message.ub4(max_size);
        // array size, flags, object ID and its version
        message.ub4(0);
        message.ub4(flags);
        message.raw(&[0, 0]);
        message.ub4(if column.charset_form == 0 {
            0
        } else {
            CHARSET_UTF8.into()
        });
        message.u8(column.charset_form);
        message.ub4(prefetch);
        if self.version >= VERSION_12_2 {
            message.ub4(0);
        }
    }

    fn write_execute(
        &self,
        message: &mut Writer,
        options: u32,
        cursor: u32,
        sql_length: usize,
        row_count: u32,
        define_count: usize,
    ) {
        message.ub4(options);
        message.ub4(cursor);
        message.u8(u8::from(cursor == 0));
        message.length(sql_length);
        // vector of 13 integers
        message.raw(&[1, 1, 13]);
        message.raw(&[0, 0, 0]);
        message.ub4(row_count);
        message.ub4(MAX_LONG_SIZE);
        // bind variables
        message.raw(&[0, 0]);
        message.raw(&[0; 5]);
        message.u8(u8::from(define_count > 0));
        message.length(define_count);
        message.raw(&[0, 0, 1, 0, 0, 0, 0, 0]);
        message.raw(&[0, 0, 0]);
        if self.version >= VERSION_12_2 {
            message.raw(&[0; 5]);
        }
        if self.version >= VERSION_12_2_EXT_1 {
            message.raw(&[0, 0]);
        }
    }

    /// Sends a message and processes the whole response.
    fn exchange(&mut self, message: &Writer, execution: &mut Execution) -> Result<(), DbError> {
        self.channel
            .send(message)
            .map_err(|_| DbError::Connection(CONNECTION_CLOSED.to_string()))?;
        loop {
            match self.read_message(execution) {
                Ok(false) | Err(ReadError::Break) => {}
                Ok(true) => break,
                Err(err) => return Err(lost(&err)),
            }
        }
        match execution.error.take() {
            None => Ok(()),
            Some(error) => Err(error.into_db_error()),
        }
    }

    /// Returns true at the end of the response.
    fn read_message(&mut self, execution: &mut Execution) -> ReadResult<bool> {
        self.channel.start_message();
        while execution.is_ticking && !self.channel.has_data()? {
            execution.handler.idle();
        }
        let message_type = self.channel.u8()?;
        match message_type {
            MESSAGE_ROW_DATA => self.read_row(execution)?,
            MESSAGE_BIT_VECTOR => {
                self.channel.int()?;
                let length = execution.columns.len().div_ceil(8);
                execution.bit_vector = Some(self.channel.raw(length)?.to_vec());
            }
            MESSAGE_ROW_HEADER => {
                self.channel.skip(1)?;
                self.channel.skip_ints(4)?;
                if let Some(bits) = self.channel.sized_bytes()? {
                    execution.bit_vector = Some(bits.to_vec());
                }
                self.channel.sized_bytes()?;
            }
            MESSAGE_DESCRIBE_INFO => {
                self.channel.bytes()?;
                execution.columns = self.read_columns()?;
                execution.batch.column_count = execution.columns.len();
                if let Some(column) = execution.columns.iter().find(|x| !x.is_supported()) {
                    execution.unsupported = Some(column.name.clone());
                } else if execution.columns.iter().any(|x| x.type_id == TIMESTAMP_LTZ) {
                    match self.database_time_zone() {
                        Ok(time_zone) => execution.time_zone = time_zone,
                        Err(text) => execution.failure = Some(text),
                    }
                }
            }
            MESSAGE_IMPLICIT_RESULTS => {
                for _ in 0..self.channel.int()? {
                    let length = self.channel.u8()?;
                    self.channel.skip(length.into())?;
                    self.read_columns()?;
                    let cursor = self.channel.unsigned()? as u32;
                    self.cursors_to_close.push(cursor);
                }
            }
            MESSAGE_PARAMETER => self.read_parameters()?,
            MESSAGE_ERROR => {
                let status = self.read_error()?;
                if status.cursor != 0 {
                    execution.cursor = status.cursor;
                }
                execution.row_count = status.row_count;
                if status.error.number == ERROR_NO_DATA_FOUND && !execution.columns.is_empty() {
                    execution.is_finished = true;
                } else if status.error.number != 0 {
                    execution.error = Some(status.error);
                }
                return Ok(true);
            }
            other => return Ok(self.read_other_message(other)?.is_some()),
        }
        Ok(false)
    }

    /// Messages common for all calls. Returns a message which ends the response.
    fn read_other_message(&mut self, message_type: u8) -> ReadResult<Option<ServerError>> {
        match message_type {
            MESSAGE_STATUS => {
                self.channel.skip_ints(2)?;
                return Ok(Some(ServerError::default()));
            }
            MESSAGE_WARNING => {
                self.channel.int()?;
                let length = self.channel.int()?;
                self.channel.int()?;
                if length > 0 {
                    self.channel.bytes()?;
                }
            }
            MESSAGE_SERVER_PIGGYBACK => self.read_piggyback()?,
            other => return Err(ReadError::Protocol(format!("message {other}"))),
        }
        Ok(None)
    }

    fn read_piggyback(&mut self) -> ReadResult<()> {
        let channel = &mut self.channel;
        match channel.u8()? {
            // query cache, tracing
            1 | 3 => {}
            // process ID
            2 => {
                let length = channel.length()?;
                channel.skip(1 + length)?;
            }
            // returned session
            4 => {
                channel.int()?;
                channel.skip(1)?;
                let count = channel.int()?;
                if count > 0 {
                    channel.skip(1)?;
                }
                for _ in 0..count {
                    channel.sized_bytes()?;
                    channel.sized_bytes()?;
                    channel.int()?;
                }
                channel.skip_ints(3)?;
            }
            // changed session, eg. current schema
            5 => {
                channel.int()?;
                channel.skip(1)?;
                let count = channel.int()?;
                channel.skip(1)?;
                for _ in 0..count {
                    channel.sized_bytes()?;
                    channel.sized_bytes()?;
                    channel.int()?;
                }
                channel.int()?;
            }
            // transaction ID
            7 => drop(channel.sized_bytes()?),
            // replay context
            8 => {
                channel.int()?;
                channel.skip(1)?;
                channel.skip_ints(2)?;
                channel.skip(1)?;
                channel.sized_bytes()?;
            }
            9 => {
                channel.int()?;
                channel.skip(1)?;
            }
            // signature
            10 => {
                channel.int()?;
                channel.skip(1)?;
                channel.skip_ints(3)?;
            }
            other => return Err(ReadError::Protocol(format!("piggyback {other}"))),
        }
        Ok(())
    }

    fn read_parameters(&mut self) -> ReadResult<()> {
        let channel = &mut self.channel;
        let count = channel.length()?;
        channel.skip_ints(count)?;
        let length = channel.length()?;
        channel.skip(length)?;
        for _ in 0..channel.int()? {
            channel.sized_bytes()?;
            channel.sized_bytes()?;
            channel.int()?;
        }
        let length = channel.length()?;
        channel.skip(length)
    }

    fn read_error(&mut self) -> ReadResult<CallStatus> {
        let channel = &mut self.channel;
        channel.skip_ints(6)?;
        let cursor = channel.unsigned()? as u32;
        let position = channel.int()?;
        channel.skip(6)?;
        // row ID
        channel.skip_ints(2)?;
        channel.skip(1)?;
        channel.skip_ints(2)?;
        channel.int()?;
        channel.skip(2)?;
        channel.skip_ints(2)?;
        channel.sized_bytes()?;
        // errors in batches are never requested
        for _ in 0..3 {
            if channel.int()? > 0 {
                return Err(ReadError::Protocol("errors of a batch".to_string()));
            }
        }
        let number = channel.unsigned()?;
        let row_count = channel.unsigned()?;
        if self.version >= VERSION_20_1 {
            channel.skip_ints(2)?;
        }
        let mut error = ServerError {
            number,
            ..ServerError::default()
        };
        if number != 0 {
            error.position = Some(position).filter(|x| *x >= 0);
            error.text = channel.text()?.trim().to_string();
        }
        Ok(CallStatus {
            cursor,
            row_count,
            error,
        })
    }

    fn read_columns(&mut self) -> ReadResult<Vec<Column>> {
        self.channel.int()?;
        let count = self.channel.length()?;
        if count > 0 {
            self.channel.skip(1)?;
        }
        let mut columns = vec![];
        for _ in 0..count {
            columns.push(self.read_column()?);
        }
        self.channel.sized_bytes()?;
        self.channel.skip_ints(4)?;
        self.channel.sized_bytes()?;
        Ok(columns)
    }

    fn read_column(&mut self) -> ReadResult<Column> {
        let channel = &mut self.channel;
        let type_id = channel.u8()?;
        // flags, precision and scale
        channel.skip(3)?;
        let max_size = channel.unsigned()? as u32;
        channel.skip_ints(2)?;
        channel.sized_bytes()?;
        channel.skip_ints(2)?;
        let charset_form = channel.u8()?;
        channel.int()?;
        if self.version >= VERSION_12_2 {
            channel.int()?;
        }
        // nullable, old length of the name
        channel.skip(2)?;
        let name = channel.sized_text()?;
        let schema = channel.sized_text()?;
        let type_name = channel.sized_text()?;
        channel.skip_ints(2)?;
        if self.version >= VERSION_23_1 {
            channel.sized_bytes()?;
            channel.sized_bytes()?;
        }
        if self.version >= VERSION_23_1_EXT_3 && channel.int()? > 0 {
            channel.skip(1)?;
            let count = channel.int()?;
            channel.skip(1)?;
            for _ in 0..count {
                channel.sized_bytes()?;
                channel.sized_bytes()?;
                channel.int()?;
            }
            channel.int()?;
        }
        if self.version >= VERSION_MAX {
            // properties of vectors
            channel.int()?;
            channel.skip(2)?;
        }
        Ok(Column {
            name,
            type_id,
            charset_form,
            max_size,
            is_xml: type_id == OBJECT && schema == "SYS" && type_name == "XMLTYPE",
        })
    }

    fn read_row(&mut self, execution: &mut Execution) -> ReadResult<()> {
        for index in 0..execution.columns.len() {
            if execution.is_repeated(index) {
                execution.repeat_value(index);
            } else {
                self.read_value(&execution.columns[index], &mut execution.batch)?;
            }
        }
        execution.bit_vector = None;
        let row_count = execution.batch.row_count();
        if row_count == GROUP_SIZE {
            execution.flush();
        }
        Ok(())
    }

    fn read_value(&mut self, column: &Column, batch: &mut Batch) -> ReadResult<()> {
        let channel = &mut self.channel;
        let is_long = matches!(column.type_id, LONG | LONG_RAW | CLOB | BLOB);
        if column.max_size == 0 && !is_long && !matches!(column.type_id, UROWID | JSON | VECTOR) {
            batch.push(None);
            return Ok(());
        }
        match column.type_id {
            ROWID => {
                let is_null = matches!(channel.u8()?, 0 | 255);
                if is_null {
                    batch.push(None);
                } else {
                    let object = channel.unsigned()? as u32;
                    let file = channel.unsigned()? as u16;
                    channel.skip(1)?;
                    let block = channel.unsigned()? as u32;
                    let slot = channel.unsigned()? as u16;
                    let mut id = [0; 12];
                    id[..4].copy_from_slice(&object.to_be_bytes());
                    id[4..6].copy_from_slice(&file.to_be_bytes());
                    id[6..10].copy_from_slice(&block.to_be_bytes());
                    id[10..].copy_from_slice(&slot.to_be_bytes());
                    batch.push(Some(&id));
                }
            }
            UROWID => {
                let is_null = channel.bytes()?.is_none();
                batch.push(if is_null { None } else { channel.bytes()? });
            }
            JSON | VECTOR => {
                if channel.length()? == 0 {
                    batch.push(None);
                } else {
                    // size and chunk size
                    channel.skip_ints(2)?;
                    batch.push(Some(channel.bytes()?.unwrap_or_default()));
                    // locator
                    channel.bytes()?;
                }
            }
            OBJECT => {
                for _ in 0..3 {
                    channel.sized_bytes()?;
                }
                channel.int()?;
                let length = channel.length()?;
                channel.int()?;
                batch.push(if length > 0 { channel.bytes()? } else { None });
            }
            CURSOR => {
                if !matches!(channel.u8()?, 0 | 255) {
                    self.read_columns()?;
                    let cursor = self.channel.unsigned()? as u32;
                    if cursor != 0 {
                        self.cursors_to_close.push(cursor);
                    }
                }
                batch.push(None);
            }
            BFILE => {
                channel.sized_bytes()?;
                batch.push(None);
            }
            _ => batch.push(channel.bytes()?),
        }
        if is_long || column.max_size > self.max_string_size {
            // null indicator and return code
            self.channel.skip_ints(2)?;
        }
        Ok(())
    }

    pub fn check_alive(&mut self) -> Result<(), DbError> {
        self.channel.check_alive().map_err(|err| lost(&err))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let message = self.start_function(FUNCTION_LOGOFF);
        if self.channel.send(&message).is_ok() {
            self.channel.send_end_of_file();
        }
    }
}

struct CallStatus {
    cursor: u32,
    row_count: u64,
    error: ServerError,
}

fn write_execute_flags(message: &mut Writer, is_query: bool, flags: u32) {
    message.raw(&[0; 5]);
    message.ub4(u32::from(is_query));
    message.ub4(0);
    message.ub4(flags);
    message.raw(&[0; 3]);
}

/// Returns None for regions.
fn parse_fixed_zone(text: &str) -> Option<i32> {
    if ["UTC", "GMT", "UNIVERSAL", "ZULU"].contains(&text.to_uppercase().as_str()) {
        return Some(0);
    }
    let (sign, rest) = text.split_at_checked(1)?;
    let (hours, minutes) = rest.split_once(':')?;
    let offset = hours.parse::<i32>().ok()? * 60 + minutes.parse::<i32>().ok()?;
    match sign {
        "+" => Some(offset),
        "-" => Some(-offset),
        _ => None,
    }
}
