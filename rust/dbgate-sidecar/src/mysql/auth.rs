//! Authentication plugins supported by mysql2.

use rsa::pkcs8::DecodePublicKey;
use rsa::rand_core::OsRng;
use rsa::{Oaep, RsaPublicKey};
use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::db::DbError;

pub const NATIVE: &str = "mysql_native_password";
pub const CACHING_SHA2: &str = "caching_sha2_password";
pub const SHA256: &str = "sha256_password";
pub const CLEAR: &str = "mysql_clear_password";

fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b.iter().cycle()).map(|(x, y)| x ^ y).collect()
}

fn native_token(password: &str, scramble: &[u8]) -> Vec<u8> {
    let stage1 = Sha1::digest(password);
    let stage2 = Sha1::digest(stage1);
    let stage3 = Sha1::new()
        .chain_update(scramble)
        .chain_update(stage2)
        .finalize();
    xor(&stage1, &stage3)
}

fn sha2_token(password: &str, scramble: &[u8]) -> Vec<u8> {
    let stage1 = Sha256::digest(password);
    let stage2 = Sha256::digest(stage1);
    let stage3 = Sha256::new()
        .chain_update(stage2)
        .chain_update(scramble)
        .finalize();
    xor(&stage1, &stage3)
}

fn zero_terminated(password: &str) -> Vec<u8> {
    [password.as_bytes(), b"\0"].concat()
}

fn encrypt(password: &str, scramble: &[u8], public_key: &[u8]) -> Result<Vec<u8>, DbError> {
    let failed = |err: String| DbError::Connection(format!("Cannot use server public key: {err}"));
    let pem = std::str::from_utf8(public_key).map_err(|e| failed(e.to_string()))?;
    let key = RsaPublicKey::from_public_key_pem(pem.trim_matches(['\0', '\n', ' ']))
        .map_err(|e| failed(e.to_string()))?;
    let message = xor(&zero_terminated(password), scramble);
    key.encrypt(&mut OsRng, Oaep::new::<Sha1>(), &message)
        .map_err(|e| failed(e.to_string()))
}

/// State of authentication, one instance exists for each plugin requested by the server.
pub struct Auth<'a> {
    pub plugin: String,
    password: &'a str,
    scramble: Vec<u8>,
    /// TLS or a local socket
    is_secure: bool,
    waits_for_key: bool,
}

impl<'a> Auth<'a> {
    pub fn new(plugin: &str, data: &[u8], password: &'a str, is_secure: bool) -> Auth<'a> {
        Auth {
            plugin: plugin.to_string(),
            password,
            scramble: data[..data.len().min(20)].to_vec(),
            is_secure,
            waits_for_key: false,
        }
    }

    pub fn first_response(
        &mut self,
        is_tls: bool,
        enable_cleartext: bool,
    ) -> Result<Vec<u8>, DbError> {
        match self.plugin.as_str() {
            NATIVE if self.password.is_empty() => Ok(vec![]),
            NATIVE => Ok(native_token(self.password, &self.scramble)),
            CACHING_SHA2 if self.password.is_empty() => Ok(vec![]),
            CACHING_SHA2 => Ok(sha2_token(self.password, &self.scramble)),
            SHA256 if self.password.is_empty() => Ok(vec![0]),
            SHA256 if is_tls => Ok(zero_terminated(self.password)),
            SHA256 => {
                self.waits_for_key = true;
                Ok(vec![1])
            }
            CLEAR if enable_cleartext => Ok(zero_terminated(self.password)),
            CLEAR => Err(DbError::Connection(
                "Server requested authentication using mysql_clear_password, which sends the password in \
                 plaintext over the network and is disabled by default. Enable cleartext plugin in the \
                 connection, only use this over a secure connection (TLS/SSL)."
                    .to_string(),
            )),
            other => Err(DbError::Connection(format!(
                "Server requests authentication using unknown plugin {other}."
            ))),
        }
    }

    /// Returns None when there is nothing to send.
    pub fn next_response(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, DbError> {
        if self.waits_for_key {
            self.waits_for_key = false;
            return encrypt(self.password, &self.scramble, data).map(Some);
        }
        match (self.plugin.as_str(), data) {
            // cached password was accepted
            (CACHING_SHA2, [3]) => Ok(None),
            // full authentication
            (CACHING_SHA2, [4]) if self.is_secure => Ok(Some(zero_terminated(self.password))),
            (CACHING_SHA2, [4]) => {
                self.waits_for_key = true;
                Ok(Some(vec![2]))
            }
            _ => Err(DbError::Connection(format!(
                "Unexpected data received by {} plugin",
                self.plugin
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let hex = |x: Vec<u8>| x.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let scramble: Vec<u8> = (1..=20).collect();
        // expected values were created by mysql2
        assert_eq!(
            hex(native_token("secret", &scramble)),
            "b32bb3a583e1340c0a1108d58b1be49781ad8c2f"
        );
        assert_eq!(
            hex(sha2_token("secret", &scramble)),
            "746ebe205d56a0707acb3e796e834e0dd7b1d61743b26bd5202c7a623230c7c9"
        );
    }
}
