//! Small HTTP/1.1 client for one server. Bodies of requests are in memory, bodies of responses are streamed.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use crate::db::DbError;
use crate::net::{is_timeout, Stream};
use crate::tls::TlsOptions;

/// Unused connections are not reused after this time, the same as in the JS client.
const MAX_IDLE_TIME: Duration = Duration::from_millis(2500);
/// First delay without data, when received rows should be shown
const IDLE_DELAY: Duration = Duration::from_millis(20);
const NEXT_IDLE_DELAY: Duration = Duration::from_millis(500);
const READ_SIZE: usize = 128 * 1024;
const MAX_HEAD_SIZE: usize = 1024 * 1024;

pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub tls: Option<TlsOptions>,
    /// Value of the header, it is different for IPv6 addresses
    pub host_header: String,
    pub authorization: String,
    /// Time without any communication, None when it is not limited
    pub timeout: Option<Duration>,
}

pub struct Head {
    pub status: u16,
    headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self
            .headers
            .iter()
            .find(|x| x.0.eq_ignore_ascii_case(name))?;
        Some(&found.1)
    }

    fn header_contains(&self, name: &str, value: &str) -> bool {
        self.header(name).is_some_and(|x| {
            x.split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(value))
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Body {
    /// Bytes to the end of the body
    Length(u64),
    /// Bytes to the end of the current chunk
    Chunk(u64),
    /// Line with the size of the next chunk follows
    ChunkSize,
    UntilClose,
    Finished,
}

struct Connection {
    stream: Stream,
    /// Received data, which were not processed yet
    buffer: Vec<u8>,
    position: usize,
    read_timeout: Option<Duration>,
    body: Body,
    keep_alive: bool,
    last_used: Instant,
}

pub type OnIdle<'a> = &'a mut dyn FnMut();

/// Texts of errors are the same as in the JS client.
fn io_error(err: &io::Error) -> DbError {
    DbError::from_text(&match err.kind() {
        io::ErrorKind::ConnectionReset => "read ECONNRESET".to_string(),
        io::ErrorKind::BrokenPipe => "write EPIPE".to_string(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "Timeout error.".to_string(),
        _ => err.to_string(),
    })
}

fn invalid_response() -> DbError {
    DbError::from_text("DBGM-00000 Invalid HTTP response")
}

impl Connection {
    fn open(endpoint: &Endpoint) -> Result<Connection, DbError> {
        let mut stream = Stream::connect_tcp(&endpoint.host, endpoint.port, endpoint.timeout)?;
        stream.set_read_timeout(endpoint.timeout)?;
        stream.set_write_timeout(endpoint.timeout)?;
        if let Some(options) = &endpoint.tls {
            stream.start_tls(&endpoint.host, options)?;
        }
        Ok(Connection {
            stream,
            buffer: vec![],
            position: 0,
            read_timeout: endpoint.timeout,
            body: Body::Finished,
            keep_alive: true,
            last_used: Instant::now(),
        })
    }

    fn is_reusable(&mut self) -> bool {
        if self.body != Body::Finished
            || !self.keep_alive
            || self.last_used.elapsed() >= MAX_IDLE_TIME
            || self.position < self.buffer.len()
        {
            return false;
        }
        // the server could close the connection
        self.read_timeout = Some(Duration::from_millis(1));
        if self.stream.set_read_timeout(self.read_timeout).is_err() {
            return false;
        }
        matches!(self.stream.read(&mut [0]), Err(err) if is_timeout(&err))
    }

    /// Reads more data into the buffer, returns false when the connection was closed.
    fn fill(&mut self, timeout: Option<Duration>, on_idle: OnIdle) -> Result<bool, DbError> {
        if self.position == self.buffer.len() {
            self.buffer.clear();
            self.position = 0;
        } else if self.position >= READ_SIZE {
            self.buffer.drain(..self.position);
            self.position = 0;
        }
        let start = self.buffer.len();
        self.buffer.resize(start + READ_SIZE, 0);
        let started = Instant::now();
        let mut delay = IDLE_DELAY;
        let res = loop {
            if self.read_timeout != Some(delay) {
                self.read_timeout = Some(delay);
                if let Err(err) = self.stream.set_read_timeout(self.read_timeout) {
                    break Err(err);
                }
            }
            match self.stream.read(&mut self.buffer[start..]) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if is_timeout(&err) => {
                    if timeout.is_some_and(|x| started.elapsed() >= x) {
                        break Err(err);
                    }
                    on_idle();
                    delay = NEXT_IDLE_DELAY.min(timeout.unwrap_or(NEXT_IDLE_DELAY));
                }
                // TLS connection closed without a message
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break Ok(0),
                res => break res,
            }
        };
        self.buffer
            .truncate(start + res.as_ref().copied().unwrap_or(0));
        res.map(|x| x > 0).map_err(|x| io_error(&x))
    }

    /// Line without its end
    fn read_line(&mut self, timeout: Option<Duration>, on_idle: OnIdle) -> Result<String, DbError> {
        loop {
            let data = &self.buffer[self.position..];
            if let Some(end) = memchr::memchr(b'\n', data) {
                let line = String::from_utf8_lossy(&data[..end]);
                let line = line.trim_end_matches('\r').to_string();
                self.position += end + 1;
                return Ok(line);
            }
            if data.len() > MAX_HEAD_SIZE {
                return Err(invalid_response());
            }
            if !self.fill(timeout, on_idle)? {
                return Err(DbError::from_text("aborted"));
            }
        }
    }

    fn read_head(&mut self, timeout: Option<Duration>, on_idle: OnIdle) -> Result<Head, DbError> {
        if !self.fill(timeout, on_idle)? {
            return Err(DbError::from_text("socket hang up"));
        }
        loop {
            let status_line = self.read_line(timeout, on_idle)?;
            let mut parts = status_line.splitn(3, ' ');
            let version = parts.next().unwrap_or_default().to_string();
            let status = parts.next().and_then(|x| x.parse::<u16>().ok());
            let Some(status) = status.filter(|_| version.starts_with("HTTP/1.")) else {
                return Err(invalid_response());
            };
            let mut head = Head {
                status,
                headers: vec![],
            };
            let mut size = 0;
            loop {
                let line = self.read_line(timeout, on_idle)?;
                if line.is_empty() {
                    break;
                }
                size += line.len();
                let (name, value) = line.split_once(':').ok_or_else(invalid_response)?;
                if size > MAX_HEAD_SIZE {
                    return Err(invalid_response());
                }
                head.headers
                    .push((name.to_string(), value.trim().to_string()));
            }
            if (100..200).contains(&status) {
                continue;
            }
            self.keep_alive = version != "HTTP/1.0" && !head.header_contains("connection", "close");
            self.body = if status == 204 || status == 304 {
                Body::Finished
            } else if head.header_contains("transfer-encoding", "chunked") {
                Body::ChunkSize
            } else if let Some(length) = head.header("content-length") {
                match length.parse().map_err(|_| invalid_response())? {
                    0 => Body::Finished,
                    length => Body::Length(length),
                }
            } else {
                self.keep_alive = false;
                Body::UntilClose
            };
            return Ok(head);
        }
    }

    /// Appends the next part of the body, returns false at its end.
    fn read_body(
        &mut self,
        out: &mut Vec<u8>,
        timeout: Option<Duration>,
        on_idle: OnIdle,
    ) -> Result<bool, DbError> {
        let mut has_data = false;
        loop {
            let available = self.buffer.len() - self.position;
            let rest = match self.body {
                Body::Finished => return Ok(has_data),
                Body::ChunkSize => {
                    // whole line can be received later, the data before it should be processed now
                    let is_received =
                        memchr::memchr(b'\n', &self.buffer[self.position..]).is_some();
                    if has_data && !is_received {
                        return Ok(true);
                    }
                    let line = self.read_line(timeout, on_idle)?;
                    let size = line.split(';').next().unwrap_or_default().trim();
                    let size = u64::from_str_radix(size, 16).map_err(|_| invalid_response())?;
                    if size > 0 {
                        self.body = Body::Chunk(size);
                        continue;
                    }
                    // trailers
                    while !self.read_line(timeout, on_idle)?.is_empty() {}
                    self.body = Body::Finished;
                    self.last_used = Instant::now();
                    return Ok(has_data);
                }
                Body::Length(rest) | Body::Chunk(rest) => rest,
                Body::UntilClose => u64::MAX,
            };
            if available == 0 {
                if has_data {
                    return Ok(true);
                }
                if !self.fill(timeout, on_idle)? {
                    if self.body == Body::UntilClose {
                        self.body = Body::Finished;
                        return Ok(false);
                    }
                    return Err(DbError::from_text("aborted"));
                }
                continue;
            }
            let length = available.min(usize::try_from(rest).unwrap_or(usize::MAX));
            out.extend_from_slice(&self.buffer[self.position..self.position + length]);
            self.position += length;
            has_data = true;
            let rest = rest - length as u64;
            self.body = match self.body {
                Body::Chunk(_) if rest == 0 => {
                    // line break after the chunk
                    self.read_line(timeout, on_idle)?;
                    Body::ChunkSize
                }
                Body::Chunk(_) => Body::Chunk(rest),
                Body::Length(_) if rest == 0 => {
                    self.last_used = Instant::now();
                    Body::Finished
                }
                Body::Length(_) => Body::Length(rest),
                other => other,
            };
        }
    }
}

pub struct HttpClient {
    endpoint: Endpoint,
    connection: Option<Connection>,
}

impl HttpClient {
    pub fn new(endpoint: Endpoint) -> HttpClient {
        HttpClient {
            endpoint,
            connection: None,
        }
    }

    /// Body of the response has to be read by `read_body`, otherwise the connection is not used again.
    pub fn post(&mut self, path: &str, body: &[u8], on_idle: OnIdle) -> Result<Head, DbError> {
        if !self
            .connection
            .as_mut()
            .is_some_and(Connection::is_reusable)
        {
            self.connection = None;
        }
        let connection = match &mut self.connection {
            Some(connection) => connection,
            None => self.connection.insert(Connection::open(&self.endpoint)?),
        };
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\nUser-Agent: dbgate-sidecar\r\n\
             Authorization: {}\r\nContent-Length: {}\r\n\r\n",
            self.endpoint.host_header,
            self.endpoint.authorization,
            body.len()
        );
        let mut request = head.into_bytes();
        // small requests are sent in one packet
        let (first, rest) = body.split_at(body.len().min(16 * 1024));
        request.extend_from_slice(first);
        // set until the head of the response is parsed
        connection.keep_alive = false;
        let sent = connection
            .stream
            .write_all(&request)
            .and_then(|()| connection.stream.write_all(rest))
            .and_then(|()| connection.stream.flush());
        match (connection.read_head(self.endpoint.timeout, on_idle), sent) {
            // the server can refuse the request before it is whole sent
            (Ok(head), sent) => {
                connection.keep_alive &= sent.is_ok();
                Ok(head)
            }
            (Err(_), Err(err)) => Err(io_error(&err)),
            (Err(err), Ok(())) => Err(err),
        }
    }

    /// Appends the next part of the body, returns false at its end.
    pub fn read_body(&mut self, out: &mut Vec<u8>, on_idle: OnIdle) -> Result<bool, DbError> {
        let Some(connection) = &mut self.connection else {
            return Ok(false);
        };
        let res = connection.read_body(out, self.endpoint.timeout, on_idle);
        if res.is_err() {
            self.connection = None;
        }
        res
    }
}
