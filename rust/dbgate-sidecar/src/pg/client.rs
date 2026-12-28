//! Minimal blocking PostgreSQL client which speaks only the simple query protocol.
//!
//! tokio-postgres is not used, because its `simple_query` does not expose type OID, table OID and
//! column number of result columns. DbGate needs them, and it needs values in the text format.

use std::io::{self, Read, Write};
use std::time::Duration;

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::{md5_hash, sasl};
use postgres_protocol::message::backend::{DataRowBody, ErrorFields, Message};
use postgres_protocol::message::frontend;
use serde_json::{json, Map};

use crate::db::{DbError, DbMessage};
use crate::net::{is_timeout, Stream};
use crate::tls::TlsOptions;

const READ_CHUNK: usize = 64 * 1024;
/// How long a streamed query waits for more data before buffered rows are published.
const IDLE_FLUSH_DELAY: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub socket_path: Option<String>,
    pub user: String,
    pub password: Option<String>,
    pub database: String,
    pub tls: Option<TlsOptions>,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub table_oid: u32,
    pub column_id: i16,
    pub type_oid: u32,
}

/// Fields of ErrorResponse or NoticeResponse.
fn parse_message(mut fields: ErrorFields<'_>) -> io::Result<DbMessage> {
    let mut res = Map::new();
    while let Some(field) = fields.next()? {
        // names are the same as in the pg package, notices are passed to frontend
        let name = match field.type_() {
            b'S' => "severity",
            b'C' => "code",
            b'M' => "message",
            b'D' => "detail",
            b'H' => "hint",
            b'P' => "position",
            b'p' => "internalPosition",
            b'q' => "internalQuery",
            b'W' => "where",
            b's' => "schema",
            b't' => "table",
            b'c' => "column",
            b'd' => "dataType",
            b'n' => "constraint",
            b'F' => "file",
            b'L' => "line",
            b'R' => "routine",
            _ => continue,
        };
        res.insert(
            name.into(),
            json!(String::from_utf8_lossy(field.value_bytes())),
        );
    }
    Ok(DbMessage { fields: res })
}

/// Receives results of a query. There is no way to cancel it, parent process kills this process instead.
pub trait QueryHandler {
    fn row_description(&mut self, _fields: Vec<Field>) {}
    fn row(&mut self, _row: &DataRowBody) {}
    fn command_complete(&mut self, _tag: &str) {}
    fn notice(&mut self, _notice: DbMessage) {}
    /// Called when the server has not sent anything for a while, only if `wants_idle` is true.
    fn idle(&mut self) {}
    fn wants_idle(&self) -> bool {
        false
    }
}

pub struct Client {
    stream: Stream,
    buf: BytesMut,
    chunk: Vec<u8>,
}

fn open_stream(options: &ConnectOptions) -> Result<Stream, DbError> {
    if let Some(directory) = &options.socket_path {
        return Stream::connect_unix(&format!("{directory}/.s.PGSQL.{}", options.port));
    }
    let mut stream = Stream::connect_tcp(&options.host, options.port, None)?;
    let Some(tls) = &options.tls else {
        return Ok(stream);
    };

    let mut request = BytesMut::new();
    frontend::ssl_request(&mut request);
    stream.write_all(&request)?;
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer)?;
    if answer[0] != b'S' {
        return Err(DbError::Connection(
            "The server does not support SSL connections".to_string(),
        ));
    }
    stream.start_tls(&options.host, tls)?;
    Ok(stream)
}

impl Client {
    pub fn connect(options: &ConnectOptions) -> Result<Client, DbError> {
        let mut client = Client {
            stream: open_stream(options)?,
            buf: BytesMut::with_capacity(READ_CHUNK),
            chunk: vec![0; READ_CHUNK],
        };
        client.startup(options)?;
        Ok(client)
    }

    fn startup(&mut self, options: &ConnectOptions) -> Result<(), DbError> {
        let mut out = BytesMut::new();
        frontend::startup_message(
            [
                ("user", options.user.as_str()),
                ("database", options.database.as_str()),
                ("application_name", "DbGate"),
                ("client_encoding", "UTF8"),
            ],
            &mut out,
        )?;
        self.stream.write_all(&out)?;

        let password = || {
            options
                .password
                .as_deref()
                .filter(|x| !x.is_empty())
                .ok_or_else(|| {
                    DbError::Connection(
                        "Server requested a password, but it is not set".to_string(),
                    )
                })
        };

        let mut scram: Option<sasl::ScramSha256> = None;
        loop {
            let mut out = BytesMut::new();
            match self.read_message(None)? {
                Message::AuthenticationOk
                | Message::ParameterStatus(_)
                | Message::BackendKeyData(_)
                | Message::NoticeResponse(_) => {}
                Message::AuthenticationCleartextPassword => {
                    frontend::password_message(password()?.as_bytes(), &mut out)?;
                }
                Message::AuthenticationMd5Password(body) => {
                    let hash =
                        md5_hash(options.user.as_bytes(), password()?.as_bytes(), body.salt());
                    frontend::password_message(hash.as_bytes(), &mut out)?;
                }
                Message::AuthenticationSasl(body) => {
                    let supported = body.mechanisms().any(|m| Ok(m == sasl::SCRAM_SHA_256))?;
                    if !supported {
                        return Err(DbError::Connection(
                            "SASL: Only mechanism SCRAM-SHA-256 is currently supported".to_string(),
                        ));
                    }
                    let state = sasl::ScramSha256::new(
                        password()?.as_bytes(),
                        sasl::ChannelBinding::unsupported(),
                    );
                    frontend::sasl_initial_response(
                        sasl::SCRAM_SHA_256,
                        state.message(),
                        &mut out,
                    )?;
                    scram = Some(state);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let state = scram.as_mut().ok_or_else(unexpected_message)?;
                    state.update(body.data())?;
                    frontend::sasl_response(state.message(), &mut out)?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    scram
                        .as_mut()
                        .ok_or_else(unexpected_message)?
                        .finish(body.data())?;
                }
                Message::ErrorResponse(body) => {
                    return Err(DbError::Db(parse_message(body.fields())?))
                }
                Message::ReadyForQuery(_) => return Ok(()),
                _ => {
                    return Err(DbError::Connection(
                        "Authentication method requested by the server is not supported"
                            .to_string(),
                    ))
                }
            }
            if !out.is_empty() {
                self.stream.write_all(&out)?;
            }
        }
    }

    fn read_message(
        &mut self,
        mut handler: Option<&mut dyn QueryHandler>,
    ) -> Result<Message, DbError> {
        loop {
            if let Some(message) = Message::parse(&mut self.buf)? {
                return Ok(message);
            }
            match self.stream.read(&mut self.chunk) {
                Ok(0) => {
                    return Err(DbError::Connection(
                        "Connection terminated unexpectedly".to_string(),
                    ))
                }
                Ok(count) => self.buf.extend_from_slice(&self.chunk[..count]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if is_timeout(&err) => {
                    if let Some(handler) = handler.as_mut() {
                        handler.idle();
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    pub fn simple_query(
        &mut self,
        sql: &str,
        handler: &mut dyn QueryHandler,
    ) -> Result<(), DbError> {
        let mut out = BytesMut::with_capacity(sql.len() + 16);
        // fails for SQL with zero bytes, nothing was sent, so connection is still usable
        if let Err(err) = frontend::query(sql, &mut out) {
            return Err(DbError::Db(DbMessage::from_text(&err.to_string())));
        }
        self.stream.write_all(&out)?;

        let wants_idle = handler.wants_idle();
        if wants_idle {
            self.stream.set_read_timeout(Some(IDLE_FLUSH_DELAY))?;
        }
        let res = self.process_query_messages(handler);
        if wants_idle {
            self.stream.set_read_timeout(None)?;
        }
        res
    }

    fn process_query_messages(&mut self, handler: &mut dyn QueryHandler) -> Result<(), DbError> {
        let mut error = None;
        loop {
            match self.read_message(Some(&mut *handler))? {
                Message::RowDescription(body) => {
                    let fields = body
                        .fields()
                        .map(|f| {
                            Ok(Field {
                                name: f.name().to_string(),
                                table_oid: f.table_oid(),
                                column_id: f.column_id(),
                                type_oid: f.type_oid(),
                            })
                        })
                        .collect()?;
                    handler.row_description(fields);
                }
                Message::DataRow(body) => handler.row(&body),
                Message::CommandComplete(body) => handler.command_complete(body.tag()?),
                Message::NoticeResponse(body) => handler.notice(parse_message(body.fields())?),
                Message::CopyInResponse(_) => {
                    let mut out = BytesMut::new();
                    frontend::copy_fail("No source stream defined", &mut out)?;
                    self.stream.write_all(&out)?;
                }
                Message::ErrorResponse(body) => {
                    let message = parse_message(body.fields())?;
                    error.get_or_insert(message);
                }
                Message::ReadyForQuery(_) => {
                    return match error {
                        Some(err) => Err(DbError::Db(err)),
                        None => Ok(()),
                    }
                }
                _ => {}
            }
        }
    }

    /// Detects a connection closed by the server while no query is running.
    pub fn check_alive(&mut self) -> Result<(), DbError> {
        self.stream
            .set_read_timeout(Some(Duration::from_millis(1)))?;
        let res = match self.stream.read(&mut self.chunk) {
            Ok(0) => Err(DbError::Connection(
                "Connection terminated unexpectedly".to_string(),
            )),
            // notices or parameter changes, these are processed with the next query
            Ok(count) => {
                self.buf.extend_from_slice(&self.chunk[..count]);
                Ok(())
            }
            Err(err) if is_timeout(&err) || err.kind() == io::ErrorKind::Interrupted => Ok(()),
            Err(err) => Err(err.into()),
        };
        self.stream.set_read_timeout(None)?;
        res
    }
}

fn unexpected_message() -> DbError {
    DbError::Connection("Unexpected authentication message".to_string())
}
