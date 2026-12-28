//! Blocking network streams shared by database clients.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rustls::{ClientConnection, StreamOwned};

use crate::db::DbError;
use crate::tls::{create_tls_connection, TlsOptions};

pub enum Stream {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

/// Text of the error is the same as in Node.
fn connect_error(address: &str, err: &io::Error) -> DbError {
    let reason = match err.kind() {
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED".to_string(),
        io::ErrorKind::TimedOut => "ETIMEDOUT".to_string(),
        io::ErrorKind::NotFound => "ENOENT".to_string(),
        _ => err.to_string(),
    };
    DbError::Connection(format!("connect {reason} {address}"))
}

impl Stream {
    pub fn connect_tcp(
        host: &str,
        port: u16,
        timeout: Option<Duration>,
    ) -> Result<Stream, DbError> {
        let address = format!("{host}:{port}");
        let connect = || -> io::Result<TcpStream> {
            let Some(timeout) = timeout else {
                return TcpStream::connect((host, port));
            };
            let mut error = io::Error::other("host has no address");
            for address in (host, port).to_socket_addrs()? {
                match TcpStream::connect_timeout(&address, timeout) {
                    Ok(stream) => return Ok(stream),
                    Err(err) => error = err,
                }
            }
            Err(error)
        };
        let tcp = connect().map_err(|err| connect_error(&address, &err))?;
        tcp.set_nodelay(true)?;
        Ok(Stream::Tcp(tcp))
    }

    #[cfg(unix)]
    pub fn connect_unix(path: &str) -> Result<Stream, DbError> {
        UnixStream::connect(path)
            .map(Stream::Unix)
            .map_err(|err| connect_error(path, &err))
    }

    #[cfg(not(unix))]
    pub fn connect_unix(path: &str) -> Result<Stream, DbError> {
        Err(DbError::Connection(format!(
            "Unix sockets are not supported on this platform: {path}"
        )))
    }

    /// Called after the server accepted the request for encryption.
    pub fn start_tls(&mut self, host: &str, options: &TlsOptions) -> Result<(), DbError> {
        let Stream::Tcp(tcp) = self else {
            return Ok(());
        };
        let connection = create_tls_connection(host, options).map_err(DbError::Connection)?;
        let mut stream = StreamOwned::new(connection, tcp.try_clone()?);
        // report certificate errors now, not as a failure of the next message
        while stream.conn.is_handshaking() {
            stream.conn.complete_io(&mut stream.sock)?;
        }
        *self = Stream::Tls(Box::new(stream));
        Ok(())
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_read_timeout(timeout),
            Stream::Tls(s) => s.sock.set_read_timeout(timeout),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(timeout),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

pub fn is_timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}
