//! Blocking client of the TDS 7.4 protocol. It behaves in the same way as tedious, which is used by the JS driver.

use std::io::{self, Read, Write};
use std::ops::Range;
use std::time::{Duration, Instant};

use super::charset::Collation;
use super::types::{Column, Layout};
use crate::db::{ConnectFailure, DbError};
use crate::net::{is_timeout, Stream, TlsError};
use crate::tls::TlsOptions;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// `idle` is called when nothing was received for this time.
const IDLE_FLUSH_DELAY: Duration = Duration::from_millis(20);
const MAX_LOGIN_RETRIES: usize = 3;
const LOGIN_RETRY_DELAY: Duration = Duration::from_millis(500);
const TRANSIENT_LOGIN_ERRORS: [u32; 6] = [4060, 10928, 10929, 40197, 40501, 40613];
const MAX_REDIRECTS: usize = 10;

const HEADER_LENGTH: usize = 8;
const LOGIN_PACKET_SIZE: usize = 4096;
/// The biggest size which is not allocated from a special memory in the server
const PACKET_SIZE: u32 = 8000;
const READ_BUFFER_SIZE: usize = 64 * 1024;

const SQL_BATCH: u8 = 0x01;
const RPC: u8 = 0x03;
const ATTENTION: u8 = 0x06;
const BULK_LOAD: u8 = 0x07;
const LOGIN7: u8 = 0x10;
const PRELOGIN: u8 = 0x12;

const END_OF_MESSAGE: u8 = 0x01;

const DONE_ERROR: u16 = 0x02;
const DONE_COUNT: u16 = 0x10;
const DONE_ATTENTION: u16 = 0x20;

const UNKNOWN_ERROR: &str = "An unknown error has occurred.";

/// Settings of a new session, the same as in tedious with options of the JS driver.
const INITIAL_SQL: &str = "set ansi_nulls on
set ansi_null_dflt_on on
set ansi_padding on
set ansi_warnings on
set arithabort on
set concat_null_yields_null on
set datefirst 7
set dateformat mdy
set implicit_transactions off
set language us_english
set numeric_roundabort off
set quoted_identifier on
set textsize 2147483647
set transaction isolation level read committed
set xact_abort off";

pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    pub encrypt: bool,
    pub tls: TlsOptions,
}

/// Error or information
pub struct ServerMessage {
    pub number: u32,
    pub text: String,
    pub procedure: String,
    pub line: u32,
    pub is_error: bool,
}

#[derive(Clone)]
pub enum Cell {
    Null,
    Data(Range<usize>),
    /// Value received in chunks
    Joined(Range<usize>),
}

/// Received row, its values are only positions in buffers.
pub struct RowData<'a> {
    data: &'a [u8],
    joined: &'a [u8],
    cells: &'a [Cell],
}

impl RowData<'_> {
    pub fn values(&self) -> impl Iterator<Item = Option<&[u8]>> {
        self.cells.iter().map(|cell| match cell {
            Cell::Null => None,
            Cell::Data(range) => Some(&self.data[range.clone()]),
            Cell::Joined(range) => Some(&self.joined[range.clone()]),
        })
    }
}

pub trait QueryHandler {
    fn columns(&mut self, _columns: &[Column]) {}
    fn row(&mut self, _columns: &[Column], _row: &RowData) {}
    fn message(&mut self, _message: &ServerMessage) {}
    fn database_changed(&mut self, _name: &str) {}
    /// Called when the server has not sent anything for a while, only if `wants_idle` is true.
    fn idle(&mut self) {}
    fn wants_idle(&self) -> bool {
        false
    }
}

pub struct IgnoreResults;
impl QueryHandler for IgnoreResults {}

/// Network connection with buffers. Values are read from payloads of packets, which are joined.
pub struct Reader {
    stream: Stream,
    /// Data from the network
    raw: Vec<u8>,
    raw_range: Range<usize>,
    data: Vec<u8>,
    position: usize,
    /// The last packet of the message was received.
    is_complete: bool,
    deadline: Option<Instant>,
}

fn connection_lost(reason: &str) -> DbError {
    DbError::Connection(format!("Connection lost - {reason}"))
}

fn is_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|x| Instant::now() >= x)
}

impl Reader {
    fn new(stream: Stream) -> Reader {
        Reader {
            stream,
            raw: vec![0; READ_BUFFER_SIZE],
            raw_range: 0..0,
            data: Vec::with_capacity(READ_BUFFER_SIZE),
            position: 0,
            is_complete: true,
            deadline: None,
        }
    }

    fn start_message(&mut self) {
        self.data.clear();
        self.position = 0;
        self.is_complete = false;
    }

    /// Returns false when nothing was received within the read timeout of the stream.
    fn fill_raw(&mut self) -> Result<bool, DbError> {
        if self.raw_range.is_empty() {
            self.raw_range = 0..0;
        } else if self.raw_range.end == self.raw.len() || self.raw_range.start > self.raw.len() / 2
        {
            self.raw.copy_within(self.raw_range.clone(), 0);
            self.raw_range = 0..self.raw_range.len();
        }
        loop {
            match self.stream.read(&mut self.raw[self.raw_range.end..]) {
                Ok(0) => return Err(connection_lost("socket hang up")),
                Ok(count) => {
                    self.raw_range.end += count;
                    return Ok(true);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if is_timeout(&err) => return Ok(false),
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {
                    return Err(connection_lost("read ECONNRESET"));
                }
                Err(err) => return Err(connection_lost(&err.to_string())),
            }
        }
    }

    /// Appends payload of the next packet. Returns false after a timeout.
    fn read_packet(&mut self) -> Result<bool, DbError> {
        loop {
            let received = &self.raw[self.raw_range.clone()];
            if let Some(header) = received.first_chunk::<HEADER_LENGTH>() {
                let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                if length < HEADER_LENGTH {
                    return Err(DbError::Connection("Invalid packet length".to_string()));
                }
                if let Some(packet) = received.get(..length) {
                    self.is_complete = header[1] & END_OF_MESSAGE != 0;
                    self.data.extend_from_slice(&packet[HEADER_LENGTH..]);
                    self.raw_range.start += length;
                    return Ok(true);
                }
            }
            if !self.fill_raw()? {
                return Ok(false);
            }
        }
    }

    fn available(&self) -> usize {
        self.data.len() - self.position
    }

    fn require(&mut self, count: usize) -> Result<(), DbError> {
        while self.available() < count {
            if self.is_complete {
                return Err(DbError::Connection("Unexpected end of data".to_string()));
            }
            if !self.read_packet()? && is_expired(self.deadline) {
                return Err(connection_lost("read ETIMEDOUT"));
            }
        }
        Ok(())
    }

    /// Processed data are removed, must not be called while positions in the buffer are used.
    fn release(&mut self) {
        if self.available() == 0 {
            self.data.clear();
            self.position = 0;
        } else if self.position > READ_BUFFER_SIZE {
            self.data.drain(..self.position);
            self.position = 0;
        }
    }

    fn range(&mut self, count: usize) -> Result<Range<usize>, DbError> {
        self.require(count)?;
        self.position += count;
        Ok(self.position - count..self.position)
    }

    pub fn bytes(&mut self, count: usize) -> Result<&[u8], DbError> {
        let range = self.range(count)?;
        Ok(&self.data[range])
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DbError> {
        let mut res = [0; N];
        res.copy_from_slice(self.bytes(N)?);
        Ok(res)
    }

    pub fn u8(&mut self) -> Result<u8, DbError> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u16(&mut self) -> Result<u16, DbError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32, DbError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, DbError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn text(&mut self, length: usize) -> Result<String, DbError> {
        Ok(decode_ucs2(self.bytes(2 * length)?))
    }

    /// Text with length in one byte
    pub fn byte_text(&mut self) -> Result<String, DbError> {
        let length = self.u8()?;
        self.text(length.into())
    }

    /// Text with length in two bytes
    pub fn short_text(&mut self) -> Result<String, DbError> {
        let length = self.u16()?;
        self.text(length.into())
    }

    fn cell(&mut self, layout: Layout, joined: &mut Vec<u8>) -> Result<Cell, DbError> {
        let length = match layout {
            Layout::Fixed(length) => length,
            Layout::ByteLength => match self.u8()? {
                0 => return Ok(Cell::Null),
                length => length.into(),
            },
            Layout::ShortLength => match self.u16()? {
                u16::MAX => return Ok(Cell::Null),
                length => length.into(),
            },
            Layout::IntLength => match self.u32()? {
                0 => return Ok(Cell::Null),
                length => length as usize,
            },
            Layout::TextPointer => {
                let pointer_length = self.u8()?;
                if pointer_length == 0 {
                    return Ok(Cell::Null);
                }
                // pointer and timestamp
                self.range(usize::from(pointer_length) + 8)?;
                self.u32()? as usize
            }
            Layout::Chunked => {
                if self.u64()? == u64::MAX {
                    return Ok(Cell::Null);
                }
                let start = joined.len();
                loop {
                    let length = self.u32()? as usize;
                    if length == 0 {
                        return Ok(Cell::Joined(start..joined.len()));
                    }
                    joined.extend_from_slice(self.bytes(length)?);
                }
            }
        };
        Ok(Cell::Data(self.range(length)?))
    }
}

pub fn decode_ucs2(bytes: &[u8]) -> String {
    let (units, _) = bytes.as_chunks::<2>();
    let units = units.iter().map(|x| u16::from_le_bytes(*x));
    char::decode_utf16(units)
        .map(|x| x.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

pub fn encode_ucs2(out: &mut Vec<u8>, text: &str) {
    out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
}

enum LoginResult {
    Connected,
    Redirected { host: String, port: u16 },
    TransientError(DbError),
}

pub struct Client {
    reader: Reader,
    packet_size: usize,
    transaction: [u8; 8],
    /// Collation of the current database
    collation: Collation,
    joined: Vec<u8>,
    cells: Vec<Cell>,
}

impl Client {
    pub fn connect(options: &ConnectOptions) -> Result<Client, ConnectFailure> {
        let mut address = (options.host.clone(), options.port);
        let mut retries = 0;
        let mut redirects = 0;
        loop {
            let (mut client, res) = Client::login(options, &address.0, address.1)?;
            match res {
                LoginResult::Connected => {
                    client.query(INITIAL_SQL, None, &mut IgnoreResults)?;
                    client.reader.deadline = None;
                    client.reader.stream.set_read_timeout(None)?;
                    return Ok(client);
                }
                LoginResult::Redirected { host, port } if redirects < MAX_REDIRECTS => {
                    redirects += 1;
                    address = (host, port);
                }
                LoginResult::Redirected { .. } => {
                    return Err(DbError::Connection("Too many redirects".to_string()).into());
                }
                LoginResult::TransientError(_) if retries < MAX_LOGIN_RETRIES => {
                    retries += 1;
                    std::thread::sleep(LOGIN_RETRY_DELAY);
                }
                LoginResult::TransientError(err) => return Err(err.into()),
            }
        }
    }

    fn login(
        options: &ConnectOptions,
        host: &str,
        port: u16,
    ) -> Result<(Client, LoginResult), ConnectFailure> {
        let failed = |reason: &str| {
            DbError::Connection(format!("Failed to connect to {host}:{port}{reason}"))
        };
        let timeout_error = || failed(&format!(" in {}ms", CONNECT_TIMEOUT.as_millis()));
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let stream = Stream::connect_tcp(host, port, Some(CONNECT_TIMEOUT)).map_err(|err| {
            if is_expired(Some(deadline)) {
                timeout_error()
            } else {
                failed(&format!(" - {err}"))
            }
        })?;
        stream.set_read_timeout(Some(IDLE_FLUSH_DELAY))?;
        let mut client = Client {
            reader: Reader::new(stream),
            packet_size: LOGIN_PACKET_SIZE,
            transaction: [0; 8],
            collation: Collation::default(),
            joined: vec![],
            cells: vec![],
        };
        client.reader.deadline = Some(deadline);
        let res = client.negotiate(options, host).and_then(|()| {
            client.send(LOGIN7, &login_packet(options, host))?;
            Ok(client.read_login_response()?)
        });
        match res {
            Ok(res) => Ok((client, res)),
            Err(_) if is_expired(Some(deadline)) => Err(timeout_error().into()),
            Err(err) => Err(err),
        }
    }

    fn negotiate(&mut self, options: &ConnectOptions, host: &str) -> Result<(), ConnectFailure> {
        self.send(PRELOGIN, &prelogin_packet(options.encrypt))?;
        let response = self.read_message()?;
        let is_encrypted = matches!(prelogin_option(&response, 0x01), Some([1 | 3, ..]));
        if options.encrypt && !is_encrypted {
            return Err(DbError::Connection(
                "Server did not negotiate encryption, but the 'encrypt' config option is set to `true`. Set 'encrypt' to `false` to allow unencrypted connections."
                    .to_string(),
            )
            .into());
        }
        if !options.encrypt && is_encrypted {
            return Err(DbError::Connection(
                "Server requires encryption, set 'encrypt' config option to `true`.".to_string(),
            )
            .into());
        }
        if !is_encrypted {
            return Ok(());
        }
        self.start_tls(host, &options.tls).map_err(|err| match err {
            // the JS driver supports more algorithms and it has better descriptions of errors
            TlsError::Tls(err) => ConnectFailure::Unsupported(format!("TLS: {err}")),
            TlsError::Exchange(err) => err.into(),
        })
    }

    /// Messages of the handshake are wrapped in packets.
    fn start_tls(&mut self, host: &str, options: &TlsOptions) -> Result<(), TlsError> {
        let mut handshake = crate::net::TlsHandshake::new(host, options)?;
        while let Some(message) = handshake.next_message()? {
            self.send(PRELOGIN, &message).map_err(TlsError::Exchange)?;
            let response = self.read_message().map_err(TlsError::Exchange)?;
            handshake.receive(&response)?;
        }
        self.reader
            .stream
            .finish_tls(handshake)
            .map_err(|err| TlsError::Exchange(err.into()))
    }

    fn send(&mut self, message_type: u8, payload: &[u8]) -> Result<(), DbError> {
        let max_length = self.packet_size - HEADER_LENGTH;
        let count = payload.len().div_ceil(max_length).max(1);
        let mut out = Vec::with_capacity(payload.len() + count * HEADER_LENGTH);
        for index in 0..count {
            let start = index * max_length;
            let part = &payload[start..payload.len().min(start + max_length)];
            let status = if index + 1 == count {
                END_OF_MESSAGE
            } else {
                0
            };
            out.extend_from_slice(&[message_type, status]);
            out.extend_from_slice(&((part.len() + HEADER_LENGTH) as u16).to_be_bytes());
            out.extend_from_slice(&[0, 0, (index + 1) as u8, 0]);
            out.extend_from_slice(part);
        }
        let stream = &mut self.reader.stream;
        stream
            .write_all(&out)
            .and_then(|()| stream.flush())
            .map_err(|err| connection_lost(&err.to_string()))
    }

    fn read_message(&mut self) -> Result<Vec<u8>, DbError> {
        self.reader.start_message();
        while !self.reader.is_complete {
            if !self.reader.read_packet()? && is_expired(self.reader.deadline) {
                return Err(connection_lost("read ETIMEDOUT"));
            }
        }
        Ok(std::mem::take(&mut self.reader.data))
    }

    fn read_login_response(&mut self) -> Result<LoginResult, DbError> {
        #[derive(Default)]
        struct LoginHandler {
            error: Option<(u32, DbError)>,
        }
        impl QueryHandler for LoginHandler {
            fn message(&mut self, message: &ServerMessage) {
                if message.is_error {
                    let err = DbError::Connection(message.text.clone());
                    self.error = Some((message.number, err));
                }
            }
        }
        let mut handler = LoginHandler::default();
        let response = self.read_response(None, &mut handler)?;
        if !response.is_logged_in {
            return match handler.error {
                Some((number, err)) if TRANSIENT_LOGIN_ERRORS.contains(&number) => {
                    Ok(LoginResult::TransientError(err))
                }
                Some((_, err)) => Err(err),
                None => Err(DbError::Connection("Login failed.".to_string())),
            };
        }
        Ok(match response.redirect {
            Some((host, port)) => LoginResult::Redirected { host, port },
            None => LoginResult::Connected,
        })
    }

    /// Returns count of affected rows.
    pub fn query(
        &mut self,
        sql: &str,
        timeout: Option<Duration>,
        handler: &mut dyn QueryHandler,
    ) -> Result<u64, DbError> {
        let mut payload = self.request_headers();
        encode_ucs2(&mut payload, sql);
        self.request(SQL_BATCH, &payload, timeout, handler)
    }

    /// Runs the query by sp_executesql.
    pub fn execute_sql(
        &mut self,
        sql: &str,
        handler: &mut dyn QueryHandler,
    ) -> Result<u64, DbError> {
        const EXECUTE_SQL: u16 = 10;
        let mut payload = self.request_headers();
        payload.extend_from_slice(&u16::MAX.to_le_bytes());
        payload.extend_from_slice(&EXECUTE_SQL.to_le_bytes());
        // options and name of the parameter
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.push(super::types::NVAR_CHAR);
        payload.extend_from_slice(&u16::MAX.to_le_bytes());
        payload.extend_from_slice(&self.collation);
        let mut text = vec![];
        encode_ucs2(&mut text, sql);
        super::types::write_chunked(&mut payload, &text);
        self.request(RPC, &payload, None, handler)
    }

    pub fn collation(&self) -> Collation {
        self.collation
    }

    /// Payload are rows with description of columns, `sql` is INSERT BULK command.
    pub fn bulk_load(&mut self, sql: &str, payload: &[u8]) -> Result<(), DbError> {
        self.query(sql, None, &mut IgnoreResults).map_err(|err| match err {
            DbError::Db(message) if message.message() == UNKNOWN_ERROR => DbError::from_text(&format!(
                "{UNKNOWN_ERROR} This is likely because the schema of the BulkLoad does not match the schema of the table you are attempting to insert into."
            )),
            err => err,
        })?;
        self.request(BULK_LOAD, payload, None, &mut IgnoreResults)?;
        Ok(())
    }

    fn request_headers(&self) -> Vec<u8> {
        let mut res = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        res.extend_from_slice(&self.transaction);
        res.extend_from_slice(&[1, 0, 0, 0]);
        res
    }

    fn request(
        &mut self,
        message_type: u8,
        payload: &[u8],
        timeout: Option<Duration>,
        handler: &mut dyn QueryHandler,
    ) -> Result<u64, DbError> {
        let is_ticking = timeout.is_some() || handler.wants_idle();
        let is_connected = self.reader.deadline.is_none();
        self.send(message_type, payload)?;
        if is_ticking && is_connected {
            let delay = Some(IDLE_FLUSH_DELAY);
            self.reader.stream.set_read_timeout(delay)?;
        }
        let response = self.read_response(timeout, handler)?;
        if is_ticking && is_connected {
            self.reader.stream.set_read_timeout(None)?;
        }
        if response.is_timeout {
            return Err(DbError::from_text(&format!(
                "Timeout: Request failed to complete in {}ms",
                timeout.unwrap_or_default().as_millis()
            )));
        }
        if !response.errors.is_empty() {
            return Err(DbError::from_text(&response.errors.join("\n")));
        }
        Ok(response.row_count)
    }

    fn read_response(
        &mut self,
        timeout: Option<Duration>,
        handler: &mut dyn QueryHandler,
    ) -> Result<Response, DbError> {
        // only the start of the response is limited
        let mut deadline = timeout.map(|x| Instant::now() + x);
        let mut response = Response::default();
        let mut columns: Vec<Column> = vec![];
        let mut layouts: Vec<Layout> = vec![];
        self.reader.start_message();
        loop {
            self.reader.release();
            while self.reader.available() == 0 {
                if self.reader.is_complete {
                    if response.is_timeout && !response.is_attention_confirmed {
                        // confirmation is sent in the next message
                        self.reader.start_message();
                        continue;
                    }
                    return Ok(response);
                }
                if self.reader.read_packet()? {
                    deadline = None;
                    continue;
                }
                if is_expired(self.reader.deadline) {
                    return Err(connection_lost("read ETIMEDOUT"));
                }
                if is_expired(deadline) {
                    deadline = None;
                    response.is_timeout = true;
                    self.send(ATTENTION, &[])?;
                }
                if !response.is_timeout {
                    handler.idle();
                }
            }

            let reader = &mut self.reader;
            let token = reader.u8()?;
            match token {
                // ROW and ROW with a bitmap of nulls
                0xd1 | 0xd2 => {
                    self.joined.clear();
                    self.cells.clear();
                    let nulls = match token {
                        0xd2 => Some(reader.range(columns.len().div_ceil(8))?),
                        _ => None,
                    };
                    for (index, layout) in layouts.iter().enumerate() {
                        let is_null = nulls.as_ref().is_some_and(|x| {
                            reader.data[x.start + index / 8] & (1 << (index % 8)) != 0
                        });
                        self.cells.push(match is_null {
                            true => Cell::Null,
                            false => reader.cell(*layout, &mut self.joined)?,
                        });
                    }
                    if !response.is_timeout {
                        let row = RowData {
                            data: &reader.data,
                            joined: &self.joined,
                            cells: &self.cells,
                        };
                        handler.row(&columns, &row);
                    }
                }
                // COLMETADATA
                0x81 => {
                    let count = reader.u16()?;
                    columns.clear();
                    if count != u16::MAX {
                        for _ in 0..count {
                            columns.push(Column::read_named(reader)?);
                        }
                    }
                    layouts = columns.iter().map(Column::layout).collect();
                    if !response.is_timeout {
                        handler.columns(&columns);
                    }
                }
                // ERROR and INFO
                0xaa | 0xab => {
                    let _length = reader.u16()?;
                    let number = reader.u32()?;
                    let _state_and_class = reader.u16()?;
                    let text = reader.short_text()?;
                    let _server = reader.byte_text()?;
                    let message = ServerMessage {
                        number,
                        text,
                        procedure: reader.byte_text()?,
                        line: reader.u32()?,
                        is_error: token == 0xaa,
                    };
                    if !response.is_timeout {
                        handler.message(&message);
                        if message.is_error {
                            response.errors.push(message.text);
                        }
                    }
                }
                // DONE, DONEPROC and DONEINPROC
                0xfd..=0xff => {
                    let status = reader.u16()?;
                    let _command = reader.u16()?;
                    let count = reader.u64()?;
                    if status & DONE_COUNT != 0 {
                        response.row_count += count;
                    }
                    if status & DONE_ATTENTION != 0 {
                        response.is_attention_confirmed = true;
                    }
                    if token != 0xff && status & DONE_ERROR != 0 && response.errors.is_empty() {
                        response.errors.push(UNKNOWN_ERROR.to_string());
                    }
                }
                0xe3 => self.environment_change(&mut response, handler)?,
                // RETURNSTATUS
                0x79 => {
                    reader.u32()?;
                }
                // RETURNVALUE
                0xac => {
                    let _ordinal = reader.u16()?;
                    let _name = reader.byte_text()?;
                    let _status = reader.u8()?;
                    let column = Column::read(reader)?;
                    reader.cell(column.layout(), &mut vec![])?;
                }
                // LOGINACK
                0xad => {
                    let length = reader.u16()?;
                    reader.range(length.into())?;
                    response.is_logged_in = true;
                }
                // TABNAME, COLINFO, ORDER, SSPI
                0xa4 | 0xa5 | 0xa9 | 0xed => {
                    let length = reader.u16()?;
                    reader.range(length.into())?;
                }
                // FEATUREEXTACK
                0xae => {
                    while reader.u8()? != 0xff {
                        let length = reader.u32()?;
                        reader.range(length as usize)?;
                    }
                }
                // SESSIONSTATE, FEDAUTHINFO
                0xe4 | 0xee => {
                    let length = reader.u32()?;
                    reader.range(length as usize)?;
                }
                other => {
                    return Err(DbError::Connection(format!("Unknown type: {other}")));
                }
            }
        }
    }

    fn environment_change(
        &mut self,
        response: &mut Response,
        handler: &mut dyn QueryHandler,
    ) -> Result<(), DbError> {
        let reader = &mut self.reader;
        let length = usize::from(reader.u16()?);
        reader.require(length)?;
        let end = reader.position + length;
        match reader.u8()? {
            1 => {
                let name = reader.byte_text()?;
                handler.database_changed(&name);
            }
            4 => {
                if let Ok(size) = reader.byte_text()?.parse::<usize>() {
                    self.packet_size = size.clamp(512, 32767);
                }
            }
            7 => {
                let length = reader.u8()?;
                let value = reader.bytes(length.into())?;
                self.collation = value.try_into().unwrap_or_default();
            }
            8 => {
                let length = reader.u8()?;
                self.transaction = reader.bytes(length.into())?.try_into().unwrap_or_default();
            }
            9 | 10 => self.transaction = [0; 8],
            20 => {
                let _length = reader.u16()?;
                let _protocol = reader.u8()?;
                let port = reader.u16()?;
                let server = reader.short_text()?;
                let host = server.split('\\').next().unwrap_or_default().to_string();
                response.redirect = Some((host, port));
            }
            _ => {}
        }
        reader.position = end;
        Ok(())
    }

    /// Detects a connection closed by the server.
    pub fn check_alive(&mut self) -> Result<(), DbError> {
        let reader = &mut self.reader;
        if !reader.raw_range.is_empty() {
            return Ok(());
        }
        reader
            .stream
            .set_read_timeout(Some(Duration::from_millis(1)))?;
        reader.fill_raw()?;
        reader.stream.set_read_timeout(None)?;
        Ok(())
    }
}

#[derive(Default)]
struct Response {
    errors: Vec<String>,
    row_count: u64,
    is_timeout: bool,
    is_attention_confirmed: bool,
    is_logged_in: bool,
    redirect: Option<(String, u16)>,
}

fn prelogin_packet(encrypt: bool) -> Vec<u8> {
    // options with their offsets and lengths
    let mut res = vec![
        0x00, 0, 26, 0, 6, // version
        0x01, 0, 32, 0, 1, // encryption
        0x02, 0, 33, 0, 1, // instance
        0x03, 0, 34, 0, 4, // thread
        0x04, 0, 38, 0, 1, // more active result sets
        0xff,
    ];
    const NOT_SUPPORTED: u8 = 2;
    res.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    res.push(if encrypt { 1 } else { NOT_SUPPORTED });
    res.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    res
}

fn prelogin_option(response: &[u8], id: u8) -> Option<&[u8]> {
    let (options, _) = response.as_chunks::<5>();
    let option = options.iter().take_while(|x| x[0] != 0xff);
    let [_, o1, o2, l1, l2] = *option.into_iter().find(|x| x[0] == id)?;
    let start = usize::from(u16::from_be_bytes([o1, o2]));
    response.get(start..start + usize::from(u16::from_be_bytes([l1, l2])))
}

fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::fs::read_to_string("/proc/sys/kernel/hostname"))
        .or_else(|_| std::env::var("HOSTNAME"))
        .map_or_else(
            |_| "localhost".to_string(),
            |x| x.trim().chars().take(128).collect(),
        )
}

fn login_packet(options: &ConnectOptions, server: &str) -> Vec<u8> {
    const FIXED_LENGTH: usize = 94;
    const TDS_7_4: u32 = 0x7400_0004;
    /// Database and language warnings, failed selection of the database is an error
    const FLAGS: [u8; 4] = [0xf0, 0, 0, 0x18];
    const LANGUAGE_ID: u32 = 0x409;

    let mut fixed = vec![0; 4];
    fixed.extend_from_slice(&TDS_7_4.to_le_bytes());
    fixed.extend_from_slice(&PACKET_SIZE.to_le_bytes());
    fixed.extend_from_slice(&[0; 4]);
    fixed.extend_from_slice(&std::process::id().to_le_bytes());
    fixed.extend_from_slice(&[0; 4]);
    fixed.extend_from_slice(&FLAGS);
    fixed.extend_from_slice(&[0; 4]);
    fixed.extend_from_slice(&LANGUAGE_ID.to_le_bytes());

    let mut data: Vec<u8> = vec![];
    let mut add = |fixed: &mut Vec<u8>, text: &str| -> usize {
        let offset = FIXED_LENGTH + data.len();
        encode_ucs2(&mut data, text);
        let length = (FIXED_LENGTH + data.len() - offset) / 2;
        fixed.extend_from_slice(&(offset as u16).to_le_bytes());
        fixed.extend_from_slice(&(length as u16).to_le_bytes());
        offset - FIXED_LENGTH
    };
    add(&mut fixed, &host_name());
    add(&mut fixed, &options.user);
    let password_start = add(&mut fixed, &options.password);
    let password_end = add(&mut fixed, "DbGate");
    add(&mut fixed, server);
    // pointer to extensions
    let extension = add(&mut fixed, "\0\0");
    let extension_length = fixed.len() - 2;
    fixed[extension_length] = 4;
    add(&mut fixed, "Tedious");
    add(&mut fixed, "us_english");
    add(&mut fixed, &options.database);
    fixed.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
    for _ in 0..3 {
        add(&mut fixed, "");
    }
    fixed.extend_from_slice(&[0; 4]);

    for byte in &mut data[password_start..password_end] {
        *byte = byte.rotate_left(4) ^ 0xa5;
    }
    let end = (FIXED_LENGTH + data.len()) as u32;
    data[extension..extension + 4].copy_from_slice(&end.to_le_bytes());
    fixed.extend_from_slice(&data);
    // support of UTF-8 collations
    fixed.extend_from_slice(&[0x0a, 1, 0, 0, 0, 1, 0xff]);
    let length = fixed.len() as u32;
    fixed[..4].copy_from_slice(&length.to_le_bytes());
    fixed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login() {
        let options = ConnectOptions {
            host: String::new(),
            port: 0,
            user: "sa".to_string(),
            password: "ab".to_string(),
            database: "mydb".to_string(),
            encrypt: false,
            tls: TlsOptions::default(),
        };
        let packet = login_packet(&options, "localhost");
        assert_eq!(packet[0] as usize, packet.len());
        let field = |position: usize| {
            let number = |x: usize| usize::from(u16::from_le_bytes([packet[x], packet[x + 1]]));
            let start = number(position);
            packet[start..start + 2 * number(position + 2)].to_vec()
        };
        assert_eq!(decode_ucs2(&field(40)), "sa");
        assert_eq!(field(44), [0xb3, 0xa5, 0x83, 0xa5]);
        assert_eq!(decode_ucs2(&field(48)), "DbGate");
        assert_eq!(decode_ucs2(&field(68)), "mydb");
        assert_eq!(packet[72..78], [1, 2, 3, 4, 5, 6]);
        let extension = usize::from(u16::from_le_bytes([packet[56], packet[57]]));
        assert_eq!(packet[58], 4);
        assert_eq!(usize::from(packet[extension]), packet.len() - 7);
    }

    #[test]
    fn prelogin() {
        let packet = prelogin_packet(true);
        assert_eq!(prelogin_option(&packet, 1), Some(&[1][..]));
        assert_eq!(prelogin_option(&packet, 4), Some(&[0][..]));
        assert_eq!(prelogin_option(&packet, 6), None);
    }
}
