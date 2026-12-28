//! Connection to one server with the OP_MSG protocol.

use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use md5::{Digest, Md5};
use ring::{digest, hmac, pbkdf2};
use serde_json::{json, Map, Value};

use super::bson::{self, elements, get, take_document, Document, Element};
use super::to_json::{write_document, Format};
use super::url::{Credentials, Options};
use crate::db::{ConnectFailure, DbError, DbMessage};
use crate::net::{is_timeout, Stream};

const OP_MSG: i32 = 2013;
const HEADER_SIZE: usize = 16;
const MAX_MESSAGE_SIZE: usize = 48_000_000;
/// The JS driver tries it for a longer time, if this one fails
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Versions of the protocol supported by the JS driver
const WIRE_VERSIONS: std::ops::RangeInclusive<i64> = 8..=27;

pub struct Client {
    stream: Stream,
    request_id: i32,
    pub max_document_size: usize,
}

/// Received document
pub struct Reply {
    data: Vec<u8>,
    start: usize,
}

impl Reply {
    pub fn document(&self) -> &[u8] {
        &self.data[self.start..]
    }

    pub fn get(&self, name: &str) -> Option<Element<'_>> {
        get(self.document(), name)
    }
}

/// Error with the same properties as in the JS driver
fn server_error(document: &[u8]) -> DbError {
    let mut text = vec![];
    let response: Value = match write_document(&mut text, document, Format::Stringify) {
        Ok(()) => serde_json::from_slice(&text).unwrap_or_default(),
        Err(_) => Value::Null,
    };
    let message = response["errmsg"].as_str().unwrap_or("n/a");
    let mut fields = Map::new();
    fields.insert("message".into(), json!(message));
    fields.insert("errorResponse".into(), response.clone());
    if let Value::Object(response) = &response {
        let copied = response
            .iter()
            .filter(|x| !matches!(x.0.as_str(), "errorLabels" | "errmsg" | "message"));
        fields.extend(copied.map(|(key, value)| (key.clone(), value.clone())));
    }
    DbError::Db(DbMessage { fields })
}

fn invalid_reply() -> DbError {
    DbError::Connection("DBGM-00000 Unexpected message from the server".to_string())
}

/// Server is not a primary any more, it has to be found by the JS driver.
fn is_state_change(document: &[u8]) -> bool {
    let code = get(document, "code").and_then(|x| x.as_i64());
    matches!(code, Some(91 | 189 | 10107 | 11600 | 11602 | 13435 | 13436))
}

fn check_reply(document: &[u8]) -> Result<(), DbError> {
    if !get(document, "ok").is_some_and(|x| x.as_bool() == Some(true)) {
        if is_state_change(document) {
            return Err(DbError::Connection(server_error(document).to_string()));
        }
        return Err(server_error(document));
    }
    if let Some(errors) = get(document, "writeErrors").and_then(|x| x.as_document()) {
        if let Some(Ok(error)) = elements(errors).next() {
            return Err(server_error(error.value));
        }
    }
    if let Some(error) = get(document, "writeConcernError").and_then(|x| x.as_document()) {
        return Err(server_error(error));
    }
    Ok(())
}

impl Client {
    /// All failures except of a refused login are left to the JS driver, it creates the message and can try it again.
    pub fn connect(options: &Options) -> Result<Client, ConnectFailure> {
        let unsupported = |err: DbError| ConnectFailure::Unsupported(err.to_string());
        let mut stream = Stream::connect_tcp(&options.host, options.port, Some(CONNECT_TIMEOUT))
            .map_err(unsupported)?;
        stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        if let Some(tls) = &options.tls {
            stream.start_tls(&options.host, tls).map_err(unsupported)?;
        }
        let mut client = Client {
            stream,
            request_id: 0,
            max_document_size: 16 * 1024 * 1024,
        };
        client.handshake(options).map_err(|err| match err {
            ConnectFailure::Error(DbError::Connection(message)) => {
                ConnectFailure::Unsupported(message)
            }
            err => err,
        })?;
        client.stream.set_read_timeout(None)?;
        Ok(client)
    }

    fn handshake(&mut self, options: &Options) -> Result<(), ConnectFailure> {
        let driver = Document::new()
            .string("name", "dbgate-sidecar")
            .string("version", env!("CARGO_PKG_VERSION"));
        let metadata = Document::new()
            .document("driver", driver)
            .document("os", Document::new().string("type", std::env::consts::OS));
        // understood also by servers which don't know `hello`
        let mut command = Document::new()
            .int("ismaster", 1)
            .bool("helloOk", true)
            .document("client", metadata);
        if let Some(login) = &options.credentials {
            let name = format!("{}.{}", login.source, login.user);
            command = command.string("saslSupportedMechs", &name);
        }
        let hello = self
            .command("admin", command)
            .map_err(|err| ConnectFailure::Unsupported(err.to_string()))?;

        let number = |name: &str| hello.get(name).and_then(|x| x.as_i64()).unwrap_or(0);
        let (min_version, max_version) = (number("minWireVersion"), number("maxWireVersion"));
        if max_version < *WIRE_VERSIONS.start() || min_version > *WIRE_VERSIONS.end() {
            return Err(ConnectFailure::Unsupported(format!(
                "version {max_version} of the protocol"
            )));
        }
        if !is_supported_topology(
            hello.document(),
            &format!("{}:{}", options.host, options.port),
        ) {
            return Err(ConnectFailure::Unsupported(
                "server is not a standalone server or a primary".into(),
            ));
        }
        if let Ok(size @ 1..) = usize::try_from(number("maxBsonObjectSize")) {
            self.max_document_size = size;
        }
        if let Some(login) = &options.credentials {
            let mechanisms = hello
                .get("saslSupportedMechs")
                .and_then(|x| x.as_document());
            let is_sha256 = match (&login.mechanism, mechanisms) {
                (Some(mechanism), _) => mechanism == "SCRAM-SHA-256",
                (None, Some(mechanisms)) => elements(mechanisms)
                    .map_while(Result::ok)
                    .any(|x| x.as_str() == Some("SCRAM-SHA-256")),
                (None, None) => true,
            };
            self.authenticate(login, is_sha256)?;
        }
        Ok(())
    }

    fn authenticate(&mut self, login: &Credentials, is_sha256: bool) -> Result<(), ConnectFailure> {
        let nonce = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()].map(|x| *x.as_bytes());
        let mut scram = Scram::new(login, is_sha256, &STANDARD.encode(nonce.concat()))
            .map_err(ConnectFailure::Unsupported)?;
        let start = Document::new()
            .int("saslStart", 1)
            .string("mechanism", scram.mechanism())
            .binary("payload", format!("n,,{}", scram.first).as_bytes())
            .int("autoAuthorize", 1)
            .document("options", Document::new().bool("skipEmptyExchange", true));
        let mut reply = self.command(&login.source, start)?;
        let payload = |reply: &Reply| {
            let payload = reply.get("payload").and_then(|x| x.as_binary());
            String::from_utf8(payload.unwrap_or_default().to_vec()).unwrap_or_default()
        };
        let last = scram.last_message(&payload(&reply)).map_err(protocol)?;
        let mut data = last.into_bytes();
        for is_empty in [false, true] {
            let conversation = reply.get("conversationId").ok_or_else(invalid_reply)?;
            let command = Document::new()
                .int("saslContinue", 1)
                .element("conversationId", &conversation)
                .binary("payload", &data);
            reply = self.command(&login.source, command)?;
            if !is_empty {
                scram.verify(&payload(&reply)).map_err(protocol)?;
            }
            if reply.get("done").and_then(|x| x.as_bool()) == Some(true) {
                return Ok(());
            }
            data.clear();
        }
        Err(invalid_reply().into())
    }

    pub fn command(&mut self, database: &str, command: Document) -> Result<Reply, DbError> {
        self.send(database, command)?;
        self.receive()
    }

    /// Replies of more sent commands are received in the same order.
    pub fn send(&mut self, database: &str, command: Document) -> Result<(), DbError> {
        self.send_with_documents(database, command, None)
    }

    /// `documents` are the name of an array in the command and its content.
    pub fn send_with_documents(
        &mut self,
        database: &str,
        command: Document,
        documents: Option<(&str, &[u8])>,
    ) -> Result<(), DbError> {
        let command = command.string("$db", database).finish();
        let mut message = Vec::with_capacity(command.len() + 64);
        message.extend_from_slice(&[0; HEADER_SIZE + 4]);
        message.push(0);
        message.extend_from_slice(&command);
        let mut size = message.len();
        if let Some((name, documents)) = documents {
            let sequence_size = 4 + name.len() + 1 + documents.len();
            message.push(1);
            message.extend_from_slice(&(sequence_size as i32).to_le_bytes());
            message.extend_from_slice(name.as_bytes());
            message.push(0);
            size = message.len() + documents.len();
        }
        self.request_id = self.request_id.wrapping_add(1);
        let header = [size as i32, self.request_id, 0, OP_MSG];
        for (index, value) in header.into_iter().enumerate() {
            message[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        self.stream.write_all(&message)?;
        if let Some((_, documents)) = documents {
            self.stream.write_all(documents)?;
        }
        self.stream.flush()?;
        Ok(())
    }

    /// Error of the type `Connection` means that the connection cannot be used any more.
    pub fn receive(&mut self) -> Result<Reply, DbError> {
        let mut header = [0; HEADER_SIZE];
        self.stream.read_exact(&mut header).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                return DbError::Connection("connection closed".into());
            }
            err.into()
        })?;
        let number = |index: usize| bson::read_i32(&header[index * 4..]).unwrap_or(0);
        let size = usize::try_from(number(0)).unwrap_or(0);
        if number(3) != OP_MSG || !(HEADER_SIZE + 10..=MAX_MESSAGE_SIZE + 16_384).contains(&size) {
            return Err(invalid_reply());
        }
        let length = size - HEADER_SIZE;
        let mut data = Vec::with_capacity(length);
        (&mut self.stream)
            .take(length as u64)
            .read_to_end(&mut data)?;
        if data.len() < length {
            return Err(DbError::Connection("connection closed".into()));
        }
        // flags are not used, the message contains only one document
        let start = 5;
        if data[4] != 0 || take_document(&data[start..]).is_err() {
            return Err(invalid_reply());
        }
        let reply = Reply { data, start };
        check_reply(reply.document())?;
        Ok(reply)
    }

    /// The server sends nothing when the connection is idle.
    pub fn is_alive(&mut self) -> bool {
        let timeout = Duration::from_millis(1);
        if self.stream.set_read_timeout(Some(timeout)).is_err() {
            return false;
        }
        let is_alive = match self.stream.read(&mut [0]) {
            Ok(_) => false,
            Err(err) => is_timeout(&err) || err.kind() == io::ErrorKind::Interrupted,
        };
        is_alive && self.stream.set_read_timeout(None).is_ok()
    }
}

fn protocol(message: &str) -> DbError {
    DbError::Db(DbMessage::from_text(message))
}

/// The JS driver connects to addresses returned by a replica set, so they have to be the same.
fn is_supported_topology(hello: &[u8], address: &str) -> bool {
    let flag = |name: &str| get(hello, name).is_some_and(|x| x.as_bool() == Some(true));
    if get(hello, "msg").is_some() || flag("isreplicaset") {
        return false;
    }
    if get(hello, "setName").is_none() {
        return true;
    }
    let hosts = get(hello, "hosts").and_then(|x| x.as_document());
    (flag("ismaster") || flag("isWritablePrimary"))
        && hosts.is_some_and(|hosts| {
            elements(hosts)
                .map_while(Result::ok)
                .any(|x| x.as_str().is_some_and(|x| x.eq_ignore_ascii_case(address)))
        })
}

struct Scram {
    is_sha256: bool,
    password: Vec<u8>,
    nonce: String,
    /// First message without its header
    first: String,
    server_signature: Vec<u8>,
}

impl Scram {
    fn new(login: &Credentials, is_sha256: bool, nonce: &str) -> Result<Scram, String> {
        if login.password.is_empty() {
            return Err("empty password".into());
        }
        let password = if is_sha256 {
            stringprep::saslprep(&login.password)
                .map_err(|_| "characters in the password")?
                .into_owned()
        } else {
            let text = format!("{}:mongo:{}", login.user, login.password);
            let digest = Md5::digest(text.as_bytes());
            digest.iter().map(|x| format!("{x:02x}")).collect()
        };
        let user = login.user.replace('=', "=3D").replace(',', "=2C");
        Ok(Scram {
            is_sha256,
            password: password.into_bytes(),
            nonce: nonce.to_string(),
            first: format!("n={user},r={nonce}"),
            server_signature: vec![],
        })
    }

    fn mechanism(&self) -> &'static str {
        if self.is_sha256 {
            "SCRAM-SHA-256"
        } else {
            "SCRAM-SHA-1"
        }
    }

    fn hmac(&self, key: &[u8], data: &[u8]) -> hmac::Tag {
        let algorithm = match self.is_sha256 {
            true => hmac::HMAC_SHA256,
            false => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        };
        hmac::sign(&hmac::Key::new(algorithm, key), data)
    }

    fn last_message(&mut self, server_first: &str) -> Result<String, &'static str> {
        const INVALID: &str = "DBGM-00000 Invalid authentication message from the server";
        let part = |name: &str| server_first.split(',').find_map(|x| x.strip_prefix(name));
        let (Some(nonce), Some(salt), Some(iterations)) = (part("r="), part("s="), part("i="))
        else {
            return Err(INVALID);
        };
        let salt = STANDARD.decode(salt).map_err(|_| INVALID)?;
        let iterations: u32 = iterations.parse().map_err(|_| INVALID)?;
        if !nonce.starts_with(&self.nonce) || nonce.len() == self.nonce.len() || iterations < 4096 {
            return Err(INVALID);
        }
        let iterations = NonZeroU32::new(iterations).ok_or(INVALID)?;
        let (algorithm, hash) = match self.is_sha256 {
            true => (pbkdf2::PBKDF2_HMAC_SHA256, &digest::SHA256),
            false => (pbkdf2::PBKDF2_HMAC_SHA1, &digest::SHA1_FOR_LEGACY_USE_ONLY),
        };
        let mut salted = vec![0; hash.output_len()];
        pbkdf2::derive(algorithm, iterations, &salt, &self.password, &mut salted);

        let without_proof = format!("c=biws,r={nonce}");
        let auth_message = format!("{},{server_first},{without_proof}", self.first);
        let client_key = self.hmac(&salted, b"Client Key");
        let stored_key = digest::digest(hash, client_key.as_ref());
        let signature = self.hmac(stored_key.as_ref(), auth_message.as_bytes());
        let proof: Vec<u8> = client_key
            .as_ref()
            .iter()
            .zip(signature.as_ref())
            .map(|(x, y)| x ^ y)
            .collect();
        let server_key = self.hmac(&salted, b"Server Key");
        let server_signature = self.hmac(server_key.as_ref(), auth_message.as_bytes());
        self.server_signature = server_signature.as_ref().to_vec();
        Ok(format!("{without_proof},p={}", STANDARD.encode(proof)))
    }

    fn verify(&self, server_last: &str) -> Result<(), &'static str> {
        let signature = server_last
            .split(',')
            .find_map(|x| x.strip_prefix("v="))
            .and_then(|x| STANDARD.decode(x).ok());
        // it proves that the server knows the password, the value is not secret any more
        if signature.is_none_or(|x| x != self.server_signature) {
            return Err("Server returned an invalid signature");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Messages from RFC 7677
    #[test]
    fn scram() {
        let login = Credentials {
            user: "user".into(),
            password: "pencil".into(),
            source: "admin".into(),
            mechanism: None,
        };
        let mut scram = Scram::new(&login, true, "rOprNGfwEbeRWgbNEkqO").unwrap();
        assert_eq!(scram.first, "n=user,r=rOprNGfwEbeRWgbNEkqO");
        let nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let last = scram
            .last_message(&format!("r={nonce},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"))
            .unwrap();
        let proof = "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        assert_eq!(last, format!("c=biws,r={nonce},p={proof}"));
        let signature = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";
        assert_eq!(scram.verify(signature), Ok(()));
        assert!(scram.verify("v=AAAA").is_err());
        assert!(scram.verify("e=other").is_err());
        assert!(scram.last_message("r=other,s=AAAA,i=4096").is_err());
    }

    #[test]
    fn topology() {
        let hosts = || {
            let hosts = Document::new().string("0", "Db:1").finish();
            Document::new()
                .string("setName", "rs")
                .raw(bson::kind::ARRAY, "hosts", &hosts)
        };
        let primary = hosts().bool("ismaster", true).finish();
        assert!(is_supported_topology(&primary, "db:1"));
        assert!(!is_supported_topology(&primary, "127.0.0.1:1"));
        let secondary = hosts().bool("ismaster", false).finish();
        assert!(!is_supported_topology(&secondary, "db:1"));
        assert!(is_supported_topology(&Document::new().finish(), "db:1"));
        let router = Document::new().string("msg", "isdbgrid").finish();
        assert!(!is_supported_topology(&router, "db:1"));
    }
}
