//! Blocking network streams shared by database clients.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rustls::{ClientConnection, StreamOwned};

use crate::db::DbError;
use crate::tls::{create_tls_connection, TlsOptions};

/// The same as in Node (autoSelectFamilyAttemptTimeout), used for all addresses of a host but the last one. Windows
/// needs 2 seconds to refuse a connection to `::1`, when the server listens only on IPv4.
const ADDRESS_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub enum TlsError {
    Tls(String),
    /// Messages could not be sent or received
    Exchange(DbError),
}

/// Handshake with messages transferred by the caller, at most TLS 1.2 is used.
pub struct TlsHandshake {
    connection: ClientConnection,
}

impl TlsHandshake {
    pub fn new(host: &str, options: &TlsOptions) -> Result<TlsHandshake, TlsError> {
        let options = TlsOptions {
            disable_tls13: true,
            ..options.clone()
        };
        let connection = create_tls_connection(host, &options).map_err(TlsError::Tls)?;
        Ok(TlsHandshake { connection })
    }

    /// Returns None when the handshake is finished.
    pub fn next_message(&mut self) -> Result<Option<Vec<u8>>, TlsError> {
        if !self.connection.is_handshaking() {
            return Ok(None);
        }
        let mut message = vec![];
        while self.connection.wants_write() {
            let res = self.connection.write_tls(&mut message);
            res.map_err(|x| TlsError::Tls(x.to_string()))?;
        }
        Ok(Some(message))
    }

    pub fn receive(&mut self, mut message: &[u8]) -> Result<(), TlsError> {
        while !message.is_empty() {
            let res = self.connection.read_tls(&mut message);
            res.map_err(|x| TlsError::Tls(x.to_string()))?;
            let res = self.connection.process_new_packets();
            res.map_err(|x| TlsError::Tls(x.to_string()))?;
        }
        Ok(())
    }
}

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
            let addresses: Vec<_> = (host, port).to_socket_addrs()?.collect();
            let Some((last, others)) = addresses.split_last() else {
                return Err(io::Error::other("host has no address"));
            };
            for address in others {
                if let Ok(stream) = TcpStream::connect_timeout(address, ADDRESS_ATTEMPT_TIMEOUT) {
                    return Ok(stream);
                }
            }
            match timeout {
                Some(timeout) => TcpStream::connect_timeout(last, timeout),
                None => TcpStream::connect(last),
            }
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

    pub fn finish_tls(&mut self, handshake: TlsHandshake) -> io::Result<()> {
        if let Stream::Tcp(tcp) = self {
            let stream = StreamOwned::new(handshake.connection, tcp.try_clone()?);
            *self = Stream::Tls(Box::new(stream));
        }
        Ok(())
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        let tcp = match self {
            Stream::Tcp(s) => s,
            Stream::Tls(s) => &s.sock,
            #[cfg(unix)]
            Stream::Unix(s) => return s.set_read_timeout(timeout),
        };
        // Windows prolongs timeouts by up to 500 ms, 1 ms is used only for checking of received data
        #[cfg(windows)]
        {
            let is_check = timeout.is_some_and(|x| x <= Duration::from_millis(1));
            tcp.set_nonblocking(is_check)?;
        }
        tcp.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_write_timeout(timeout),
            Stream::Tls(s) => s.sock.set_write_timeout(timeout),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_write_timeout(timeout),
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
