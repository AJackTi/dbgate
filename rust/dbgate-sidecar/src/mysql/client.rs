//! Minimal blocking client for the text protocol of MySQL and MariaDB.
//!
//! Capabilities are the same as in mysql2, because some of them change behaviour of the server (eg. number of
//! affected rows, or metadata of JSON columns in MariaDB).

use std::fs::File;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::time::{Duration, Instant};

use serde_json::json;

use super::auth::{self, Auth};
use super::charset::Charset;
use crate::db::{DbError, DbMessage};
use crate::net::{is_timeout, Stream};
use crate::tls::TlsOptions;

const READ_CHUNK: usize = 64 * 1024;
const MAX_PACKET: usize = 0xff_ffff;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a streamed query waits for more data before buffered rows are published.
const IDLE_FLUSH_DELAY: Duration = Duration::from_millis(20);

const CLIENT_LONG_PASSWORD: u32 = 1;
const CLIENT_CONNECT_WITH_DB: u32 = 1 << 3;
const CLIENT_SSL: u32 = 1 << 11;
const CLIENT_PLUGIN_AUTH: u32 = 1 << 19;
const CLIENT_SESSION_TRACK: u32 = 1 << 23;
const CLIENT_FLAGS: u32 = CLIENT_LONG_PASSWORD
    | 1 << 1 // FOUND_ROWS
    | 1 << 2 // LONG_FLAG
    | CLIENT_CONNECT_WITH_DB
    | 1 << 6 // ODBC
    | 1 << 7 // LOCAL_FILES
    | 1 << 8 // IGNORE_SPACE
    | 1 << 9 // PROTOCOL_41
    | 1 << 12 // IGNORE_SIGPIPE
    | 1 << 13 // TRANSACTIONS
    | 1 << 14 // RESERVED
    | 1 << 15 // SECURE_CONNECTION
    | 1 << 17 // MULTI_RESULTS
    | CLIENT_PLUGIN_AUTH
    | 1 << 21 // PLUGIN_AUTH_LENENC_CLIENT_DATA
    | CLIENT_SESSION_TRACK;
const MARIADB_CLIENT_EXTENDED_METADATA: u32 = 1 << 3;
const UTF8MB4_UNICODE_CI: u8 = 224;

const SERVER_MORE_RESULTS_EXISTS: u16 = 8;
const SERVER_SESSION_STATE_CHANGED: u16 = 0x4000;

#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub socket_path: Option<String>,
    pub user: String,
    pub password: String,
    pub database: String,
    pub enable_cleartext: bool,
    pub tls: Option<TlsOptions>,
}

pub struct Field {
    pub schema: String,
    pub org_table: String,
    pub name: String,
    pub org_name: String,
    pub charset: Charset,
    pub type_id: u8,
    pub flags: u16,
    /// JSON is sent as text by MariaDB
    pub is_mariadb_json: bool,
}

/// Receives results of a query, there can be more of them.
pub trait QueryHandler {
    fn fields(&mut self, _fields: &[Field]) {}
    /// `row` is a sequence of values with their lengths, see `Reader`.
    fn row(&mut self, _fields: &[Field], _row: &[u8]) {}
    /// End of a statement which doesn't return rows.
    fn ok(&mut self, _affected_rows: u64) {}
    fn database_changed(&mut self, _name: &str) {}
    /// Called when the server has not sent anything for a while, only if `wants_idle` is true.
    fn idle(&mut self) {}
    fn wants_idle(&self) -> bool {
        false
    }
}

struct IgnoreResults;
impl QueryHandler for IgnoreResults {}

/// Reads values from a packet. Invalid packets lead to empty values, not to a crash.
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Reader<'a> {
        Reader { data }
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    fn bytes(&mut self, count: usize) -> &'a [u8] {
        let (res, rest) = self.data.split_at(count.min(self.data.len()));
        self.data = rest;
        res
    }

    fn int(&mut self, size: usize) -> u64 {
        let bytes = self.bytes(size).iter().rev();
        bytes.fold(0, |res, x| res << 8 | *x as u64)
    }

    /// Returns None for NULL.
    fn length(&mut self) -> Option<u64> {
        Some(match self.int(1) {
            0xfb => return None,
            0xfc => self.int(2),
            0xfd => self.int(3),
            0xfe => self.int(8),
            value => value,
        })
    }

    pub fn value(&mut self) -> Option<&'a [u8]> {
        let length = self.length()?;
        Some(self.bytes(usize::try_from(length).unwrap_or(usize::MAX)))
    }

    fn zero_terminated(&mut self) -> &'a [u8] {
        let end = self.data.iter().position(|x| *x == 0);
        let res = self.bytes(end.unwrap_or(self.data.len()));
        self.bytes(1);
        res
    }
}

/// Expected packet of the running query.
#[derive(Clone, Copy, PartialEq)]
enum State {
    Idle,
    Header,
    Fields(u64),
    FieldsEnd,
    Rows,
}

enum Packet {
    /// Position in `Client::buf`, valid until the next packet is read
    Buffered(Range<usize>),
    /// Joined parts of a packet over 16 MB, in `Client::large`
    Large,
}

pub struct Client {
    stream: Stream,
    buf: Vec<u8>,
    large: Vec<u8>,
    partial: Vec<u8>,
    /// Received and not yet processed part of the buffer
    unread: Range<usize>,
    sequence: u8,
    server_flags: u32,
    has_extended_metadata: bool,
    /// Used for SQL text
    charset: Charset,
    state: State,
    fields: Vec<Field>,
}

fn connection_lost() -> DbError {
    DbError::Connection("Connection lost: The server closed the connection.".to_string())
}

fn parse_error(packet: &[u8]) -> DbMessage {
    let mut reader = Reader::new(packet);
    reader.bytes(1);
    let code = reader.int(2);
    if reader.data.first() == Some(&b'#') {
        reader.bytes(6);
    }
    let mut res = DbMessage::from_text(&String::from_utf8_lossy(reader.data));
    res.fields.insert("code".into(), json!(code));
    res
}

/// The same text as in Node
fn file_error(name: &str, err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => format!("ENOENT: no such file or directory, open '{name}'"),
        io::ErrorKind::PermissionDenied => format!("EACCES: permission denied, open '{name}'"),
        _ => format!("{err}, open '{name}'"),
    }
}

impl Client {
    pub fn connect(options: &ConnectOptions) -> Result<Client, DbError> {
        let stream = match &options.socket_path {
            Some(path) => Stream::connect_unix(path)?,
            None => Stream::connect_tcp(&options.host, options.port, Some(CONNECT_TIMEOUT))?,
        };
        stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        let mut client = Client {
            stream,
            buf: vec![0; READ_CHUNK],
            large: vec![],
            partial: vec![],
            unread: 0..0,
            sequence: 0,
            server_flags: 0,
            has_extended_metadata: false,
            charset: Charset::Utf8,
            state: State::Idle,
            fields: vec![],
        };
        client.handshake(options)?;
        client.stream.set_read_timeout(None)?;
        Ok(client)
    }

    fn handshake(&mut self, options: &ConnectOptions) -> Result<(), DbError> {
        let packet = self.read_handshake_packet()?;
        let mut reader = Reader::new(&packet);
        let protocol = reader.int(1);
        if protocol != 10 {
            return Err(DbError::Connection(format!(
                "Unsupported protocol version {protocol}"
            )));
        }
        reader.zero_terminated(); // server version
        reader.bytes(4); // connection ID
        let mut scramble = reader.bytes(8).to_vec();
        reader.bytes(1);
        self.server_flags = reader.int(2) as u32;
        reader.bytes(3); // charset, status
        self.server_flags |= (reader.int(2) as u32) << 16;
        let scramble_length = reader.int(1) as usize;
        reader.bytes(6);
        let mariadb_flags = reader.int(4) as u32;
        scramble.extend_from_slice(reader.bytes(scramble_length.saturating_sub(8).max(13)));
        scramble.truncate(20);
        let mut plugin = String::from_utf8_lossy(reader.zero_terminated()).into_owned();

        let optional_flags = CLIENT_PLUGIN_AUTH | CLIENT_SESSION_TRACK;
        let mut flags = CLIENT_FLAGS & (self.server_flags | !optional_flags);
        // meaning of extended flags is defined only when the server doesn't have CLIENT_LONG_PASSWORD (CLIENT_MYSQL)
        self.has_extended_metadata = self.server_flags & CLIENT_LONG_PASSWORD == 0
            && mariadb_flags & MARIADB_CLIENT_EXTENDED_METADATA != 0;
        let mut extended_flags = 0;
        if self.has_extended_metadata {
            flags &= !CLIENT_LONG_PASSWORD;
            extended_flags = MARIADB_CLIENT_EXTENDED_METADATA;
        }
        if options.tls.is_some() {
            flags |= CLIENT_SSL;
        }

        let mut response = vec![];
        response.extend_from_slice(&flags.to_le_bytes());
        response.extend_from_slice(&[0; 4]); // max packet size
        response.push(UTF8MB4_UNICODE_CI);
        response.extend_from_slice(&[0; 19]);
        response.extend_from_slice(&u32::to_le_bytes(extended_flags));

        if let Some(tls) = &options.tls {
            if self.server_flags & CLIENT_SSL == 0 {
                return Err(DbError::Connection(
                    "Server does not support secure connection".to_string(),
                ));
            }
            // anything received before encryption is not trusted
            if !self.unread.is_empty() {
                return Err(DbError::Connection(
                    "Unexpected data received before SSL negotiation".to_string(),
                ));
            }
            self.write_packet(&response)?;
            self.stream.start_tls(&options.host, tls)?;
        }

        let is_tls = options.tls.is_some();
        let is_secure = is_tls || options.socket_path.is_some();
        let can_use_plugin = match plugin.as_str() {
            auth::NATIVE | auth::CACHING_SHA2 => true,
            auth::SHA256 => is_tls,
            auth::CLEAR => is_secure && options.enable_cleartext,
            _ => false,
        };
        if !can_use_plugin {
            // server requests its plugin again
            plugin = auth::NATIVE.to_string();
        }
        let mut auth = Auth::new(&plugin, &scramble, &options.password, is_secure);
        let token = auth.first_response(is_tls, options.enable_cleartext)?;

        response.extend_from_slice(options.user.as_bytes());
        response.push(0);
        write_length(&mut response, token.len());
        response.extend_from_slice(&token);
        response.extend_from_slice(options.database.as_bytes());
        response.push(0);
        if flags & CLIENT_PLUGIN_AUTH != 0 {
            response.extend_from_slice(plugin.as_bytes());
            response.push(0);
        }
        self.write_packet(&response)?;

        loop {
            let packet = self.read_handshake_packet()?;
            let mut reader = Reader::new(&packet);
            match reader.int(1) {
                0 => return Ok(()),
                0xfe => {
                    let plugin = String::from_utf8_lossy(reader.zero_terminated()).into_owned();
                    auth = Auth::new(&plugin, reader.data, &options.password, is_secure);
                    let response = auth.first_response(is_tls, options.enable_cleartext)?;
                    self.write_packet(&response)?;
                }
                1 => {
                    if let Some(response) = auth.next_response(reader.data)? {
                        self.write_packet(&response)?;
                    }
                }
                _ => {
                    return Err(DbError::Connection(
                        "Unexpected packet during handshake phase".to_string(),
                    ))
                }
            }
        }
    }

    /// Error packets are converted to a failed connection.
    fn read_handshake_packet(&mut self) -> Result<Vec<u8>, DbError> {
        let packet = self
            .read_packet()?
            .ok_or_else(|| DbError::Connection("connect ETIMEDOUT".to_string()))?;
        let packet = self.data(&packet).to_vec();
        if packet.first() == Some(&0xff) {
            return Err(DbError::Connection(
                parse_error(&packet).message().to_string(),
            ));
        }
        Ok(packet)
    }

    fn data(&self, packet: &Packet) -> &[u8] {
        match packet {
            Packet::Buffered(range) => &self.buf[range.clone()],
            Packet::Large => &self.large,
        }
    }

    /// Returns None when nothing was received within the read timeout of the stream.
    fn read_packet(&mut self) -> Result<Option<Packet>, DbError> {
        loop {
            let start = self.unread.start;
            let mut needed = 4;
            if self.unread.len() >= 4 {
                let header = &self.buf[start..start + 4];
                let length = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
                needed += length;
                if self.unread.len() >= needed {
                    self.sequence = header[3].wrapping_add(1);
                    let range = start + 4..start + needed;
                    self.unread.start = range.end;
                    if length < MAX_PACKET && self.partial.is_empty() {
                        return Ok(Some(Packet::Buffered(range)));
                    }
                    self.partial.extend_from_slice(&self.buf[range]);
                    if length < MAX_PACKET {
                        self.large = std::mem::take(&mut self.partial);
                        return Ok(Some(Packet::Large));
                    }
                    continue;
                }
            }
            if self.unread.is_empty() {
                self.unread = 0..0;
            }
            if self.unread.start + needed > self.buf.len() || self.unread.end == self.buf.len() {
                self.buf.copy_within(self.unread.clone(), 0);
                self.unread = 0..self.unread.len();
                if needed > self.buf.len() {
                    self.buf.resize(needed, 0);
                }
            }
            if !self.fill_buffer()? {
                return Ok(None);
            }
        }
    }

    /// Returns false after a timeout. There must be a free space in the buffer.
    fn fill_buffer(&mut self) -> Result<bool, DbError> {
        loop {
            match self.stream.read(&mut self.buf[self.unread.end..]) {
                Ok(0) => return Err(connection_lost()),
                Ok(count) => {
                    self.unread.end += count;
                    return Ok(true);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if is_timeout(&err) => return Ok(false),
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn write_packet(&mut self, data: &[u8]) -> Result<(), DbError> {
        let mut rest = data;
        loop {
            let (part, next) = rest.split_at(rest.len().min(MAX_PACKET));
            rest = next;
            let mut packet = Vec::with_capacity(part.len() + 4);
            packet.extend_from_slice(&(part.len() as u32).to_le_bytes()[..3]);
            packet.push(self.sequence);
            packet.extend_from_slice(part);
            self.sequence = self.sequence.wrapping_add(1);
            self.stream.write_all(&packet)?;
            if part.len() < MAX_PACKET {
                self.stream.flush()?;
                return Ok(());
            }
        }
    }

    /// After the timeout, an error is returned and the rest of the result is skipped before the next query. The
    /// query still runs on the server, the same as in mysql2.
    pub fn query(
        &mut self,
        sql: &str,
        timeout: Option<Duration>,
        handler: &mut dyn QueryHandler,
    ) -> Result<(), DbError> {
        if self.state != State::Idle {
            if let Err(err @ DbError::Connection(_)) =
                self.process_results(&mut IgnoreResults, None)
            {
                return Err(err);
            }
        }
        self.release_buffers();

        let deadline = timeout.map(|x| Instant::now() + x);
        let mut command = vec![3]; // COM_QUERY
        command.extend_from_slice(&self.charset.encode(sql));
        self.sequence = 0;
        self.write_packet(&command)?;
        self.state = State::Header;

        let is_ticking = deadline.is_some() || handler.wants_idle();
        if is_ticking {
            self.stream.set_read_timeout(Some(IDLE_FLUSH_DELAY))?;
        }
        let res = self.process_results(handler, deadline);
        if is_ticking {
            self.stream.set_read_timeout(None)?;
        }
        res
    }

    fn release_buffers(&mut self) {
        self.large = vec![];
        if self.unread.is_empty() && self.buf.len() > READ_CHUNK {
            self.unread = 0..0;
            self.buf = vec![0; READ_CHUNK];
        }
    }

    fn process_results(
        &mut self,
        handler: &mut dyn QueryHandler,
        deadline: Option<Instant>,
    ) -> Result<(), DbError> {
        let mut file_error = None;
        loop {
            if deadline.is_some_and(|x| Instant::now() >= x) {
                return Err(DbError::from_text("Query inactivity timeout"));
            }
            let Some(packet) = self.read_packet()? else {
                handler.idle();
                continue;
            };
            let data = self.data(&packet);
            let marker = data.first().copied().unwrap_or_default();
            if marker == 0xff {
                let error = parse_error(data);
                self.state = State::Idle;
                return Err(DbError::Db(error));
            }
            let is_eof = marker == 0xfe && data.len() < 9;
            let mut status = None;
            match self.state {
                State::Header if marker == 0 => {
                    status = Some(match file_error {
                        // the statement is reported only as failed
                        Some(_) => self.process_ok(&packet, &mut IgnoreResults),
                        None => self.process_ok(&packet, handler),
                    })
                }
                State::Header if marker == 0xfb => {
                    let name = self.charset.decode(&data[1..]).into_owned();
                    file_error = self.send_file(&name)?;
                }
                State::Header => {
                    let count = Reader::new(data).length().unwrap_or_default();
                    self.fields = vec![];
                    self.state = State::Fields(count);
                }
                State::Fields(count) => {
                    let field = self.parse_field(data)?;
                    self.fields.push(field);
                    self.state = State::Fields(count - 1);
                    if count <= 1 {
                        handler.fields(&self.fields);
                        self.state = State::FieldsEnd;
                    }
                }
                State::FieldsEnd => self.state = State::Rows,
                State::Rows if is_eof => {
                    let mut reader = Reader::new(&data[1..]);
                    reader.bytes(2); // warnings
                    status = Some(reader.int(2) as u16);
                }
                State::Rows => handler.row(&self.fields, data),
                State::Idle => {
                    return Err(DbError::Connection("Unexpected packet".to_string()));
                }
            }
            if let Some(status) = status {
                self.state = if status & SERVER_MORE_RESULTS_EXISTS != 0 {
                    State::Header
                } else {
                    State::Idle
                };
                if let Some(error) = file_error.take() {
                    return Err(DbError::from_text(&error));
                }
                if self.state == State::Idle {
                    return Ok(());
                }
            }
        }
    }

    /// Returns server status.
    fn process_ok(&mut self, packet: &Packet, handler: &mut dyn QueryHandler) -> u16 {
        let mut client_charset = None;
        let mut reader = Reader::new(&self.data(packet)[1..]);
        let affected_rows = reader.length().unwrap_or_default();
        reader.length(); // last insert ID
        let status = reader.int(2) as u16;
        reader.bytes(2); // warnings
        handler.ok(affected_rows);

        let is_tracked = self.server_flags & CLIENT_SESSION_TRACK != 0;
        if is_tracked && status & SERVER_SESSION_STATE_CHANGED != 0 {
            reader.value(); // info
            let mut changes = Reader::new(reader.value().unwrap_or_default());
            while !changes.is_empty() {
                let kind = changes.int(1);
                let mut change = Reader::new(changes.value().unwrap_or_default());
                let first = change.value().unwrap_or_default();
                match kind {
                    0 if first == b"character_set_client" => {
                        let name = change.value().unwrap_or_default();
                        client_charset = Charset::from_name(&String::from_utf8_lossy(name));
                    }
                    1 if !first.is_empty() => handler.database_changed(&self.charset.decode(first)),
                    _ => {}
                }
            }
        }
        if let Some(charset) = client_charset {
            self.charset = charset;
        }
        status
    }

    fn parse_field(&self, data: &[u8]) -> Result<Field, DbError> {
        let mut reader = Reader::new(data);
        let mut value = || reader.value().unwrap_or_default();
        value(); // catalog
        let schema = value();
        value(); // table alias
        let org_table = value();
        let name = value();
        let org_name = value();
        let mut is_mariadb_json = false;
        if self.has_extended_metadata {
            let mut metadata = Reader::new(value());
            while !metadata.is_empty() {
                let kind = metadata.int(1);
                let text = metadata.value().unwrap_or_default();
                is_mariadb_json |= kind == 1 && text == b"json";
            }
        }
        reader.bytes(1);
        let collation = reader.int(2) as u16;
        let charset = Charset::from_collation(collation).ok_or_else(|| {
            DbError::Connection(format!(
                "DBGM-00000 Character set of the result (collation {collation}) is not supported by the Rust sidecar"
            ))
        })?;
        reader.bytes(4); // length
        Ok(Field {
            schema: charset.decode(schema).into_owned(),
            org_table: charset.decode(org_table).into_owned(),
            name: charset.decode(name).into_owned(),
            org_name: charset.decode(org_name).into_owned(),
            charset,
            type_id: reader.int(1) as u8,
            flags: reader.int(2) as u16,
            is_mariadb_json,
        })
    }

    /// LOAD DATA LOCAL reads files from the machine where API runs. Returns an error of reading, which is reported
    /// after the server finishes the statement.
    fn send_file(&mut self, name: &str) -> Result<Option<String>, DbError> {
        let mut chunk = vec![0; READ_CHUNK];
        let mut read = || -> Result<Option<String>, DbError> {
            let mut file = match File::open(name) {
                Ok(file) => file,
                Err(err) => return Ok(Some(file_error(name, &err))),
            };
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => return Ok(None),
                    Ok(count) => self.write_packet(&chunk[..count])?,
                    Err(err) => return Ok(Some(file_error(name, &err))),
                }
            }
        };
        let res = read()?;
        self.write_packet(&[])?;
        Ok(res)
    }

    /// Detects a connection closed by the server while no query is running.
    pub fn check_alive(&mut self) -> Result<(), DbError> {
        // the rest of a result after timeout is received with the next query
        if self.state != State::Idle || !self.unread.is_empty() {
            return Ok(());
        }
        self.unread = 0..0;
        self.stream
            .set_read_timeout(Some(Duration::from_millis(1)))?;
        let is_received = self.fill_buffer()?;
        self.stream.set_read_timeout(None)?;
        if is_received {
            // the server sends an error before it closes an idle connection
            return Err(connection_lost());
        }
        Ok(())
    }
}

fn write_length(out: &mut Vec<u8>, length: usize) {
    if length < 251 {
        out.push(length as u8);
    } else {
        out.push(0xfc);
        out.extend_from_slice(&(length as u16).to_le_bytes());
    }
}
