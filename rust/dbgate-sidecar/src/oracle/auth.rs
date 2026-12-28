//! Password authentication: O5LOGON with the verifier used since Oracle 12c.
//! Follows encryptDecrypt.js and auth.js of node-oracledb.

use std::collections::HashMap;
use std::num::NonZeroU32;

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes256;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha512};

const BLOCK_SIZE: usize = 16;
const KEY_LENGTH: usize = 32;
const MAX_ITERATIONS: u32 = 100_000;
const INVALID_RESPONSE: &str = "invalid server response to login request";

/// Data for the second phase
pub struct Credentials {
    pub session_key: String,
    pub speedy_key: String,
    pub password: String,
    combo_key: [u8; KEY_LENGTH],
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u8>> = text
        .chars()
        .map(|x| x.to_digit(16).map(|x| x as u8))
        .collect();
    let digits = digits?;
    let (pairs, rest) = digits.as_chunks::<2>();
    rest.is_empty()
        .then(|| pairs.iter().map(|x| x[0] << 4 | x[1]).collect())
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|x| format!("{x:02X}")).collect()
}

/// CBC mode with an empty initialization vector
fn encrypt(key: &[u8; KEY_LENGTH], text: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new(key.into());
    let padding = BLOCK_SIZE - text.len() % BLOCK_SIZE;
    let mut data = text.to_vec();
    data.resize(text.len() + padding, padding as u8);
    let mut previous = [0; BLOCK_SIZE];
    for block in data.as_chunks_mut::<BLOCK_SIZE>().0 {
        for (byte, mask) in block.iter_mut().zip(previous) {
            *byte ^= mask;
        }
        cipher.encrypt_block(block.into());
        previous = *block;
    }
    data
}

fn decrypt(key: &[u8; KEY_LENGTH], data: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new(key.into());
    let mut data = data.to_vec();
    let mut previous = [0; BLOCK_SIZE];
    for block in data.as_chunks_mut::<BLOCK_SIZE>().0 {
        let encrypted = *block;
        cipher.decrypt_block(block.into());
        for (byte, mask) in block.iter_mut().zip(previous) {
            *byte ^= mask;
        }
        previous = encrypted;
    }
    data
}

fn derive_key<const N: usize>(secret: &[u8], salt: &[u8], iterations: NonZeroU32) -> [u8; N] {
    let mut key = [0; N];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        iterations,
        salt,
        secret,
        &mut key,
    );
    key
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "random numbers are not available".to_string())?;
    Ok(bytes)
}

impl Credentials {
    /// `session` was returned by the first phase.
    pub fn new(session: &HashMap<String, String>, password: &str) -> Result<Credentials, String> {
        Credentials::with_random(session, password, random()?, random()?, random()?)
    }

    fn with_random(
        session: &HashMap<String, String>,
        password: &str,
        client_part: [u8; KEY_LENGTH],
        key_salt: [u8; BLOCK_SIZE],
        password_salt: [u8; BLOCK_SIZE],
    ) -> Result<Credentials, String> {
        let bytes = |name: &str| {
            session
                .get(name)
                .and_then(|x| decode_hex(x))
                .ok_or_else(|| INVALID_RESPONSE.to_string())
        };
        let iterations = |name: &str| {
            session
                .get(name)
                .and_then(|x| x.parse::<u32>().ok())
                .filter(|x| *x <= MAX_ITERATIONS)
                .and_then(NonZeroU32::new)
                .ok_or_else(|| INVALID_RESPONSE.to_string())
        };
        let verifier = bytes("AUTH_VFR_DATA")?;
        let salt = [&verifier[..], b"AUTH_PBKDF2_SPEEDY_KEY"].concat();
        let password_key: [u8; 64] = derive_key(
            password.as_bytes(),
            &salt,
            iterations("AUTH_PBKDF2_VGEN_COUNT")?,
        );
        let hash = Sha512::new()
            .chain_update(password_key)
            .chain_update(&verifier)
            .finalize();
        let password_hash: [u8; KEY_LENGTH] = hash
            .first_chunk()
            .copied()
            .ok_or_else(|| INVALID_RESPONSE.to_string())?;

        let server_part = decrypt(&password_hash, &bytes("AUTH_SESSKEY")?);
        if server_part.len() != KEY_LENGTH {
            return Err(INVALID_RESPONSE.to_string());
        }
        let session_key = encrypt(&password_hash, &client_part);
        let parts = encode_hex(&[&client_part[..], &server_part].concat());
        let combo_key: [u8; KEY_LENGTH] = derive_key(
            parts.as_bytes(),
            &bytes("AUTH_PBKDF2_CSK_SALT")?,
            iterations("AUTH_PBKDF2_SDER_COUNT")?,
        );
        let speedy_key = encrypt(&combo_key, &[&key_salt[..], &password_key].concat());
        let password = encrypt(
            &combo_key,
            &[&password_salt[..], password.as_bytes()].concat(),
        );
        Ok(Credentials {
            session_key: encode_hex(&session_key[..KEY_LENGTH]),
            speedy_key: encode_hex(&speedy_key[..80]),
            password: encode_hex(&password),
            combo_key,
        })
    }

    /// The server has to know the password too.
    pub fn verify_server(&self, session: &HashMap<String, String>) -> bool {
        session
            .get("AUTH_SVR_RESPONSE")
            .and_then(|x| decode_hex(x))
            .is_some_and(|x| decrypt(&self.combo_key, &x).get(16..32) == Some(b"SERVER_TO_CLIENT"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cipher() {
        let key = [7; KEY_LENGTH];
        for length in [0, 1, 16, 31] {
            let text = vec![b'a'; length];
            let encrypted = encrypt(&key, &text);
            assert_eq!(encrypted.len() % BLOCK_SIZE, 0);
            assert_eq!(decrypt(&key, &encrypted)[..length], text);
        }
        assert_eq!(decode_hex("0Aff"), Some(vec![10, 255]));
        assert_eq!(decode_hex("0"), None);
    }

    /// Values were computed by node-oracledb with the same random numbers.
    #[test]
    fn credentials() {
        let session = [
            ("AUTH_VFR_DATA", "00112233445566778899AABBCCDDEEFF"),
            ("AUTH_PBKDF2_VGEN_COUNT", "4096"),
            ("AUTH_PBKDF2_SDER_COUNT", "3"),
            ("AUTH_PBKDF2_CSK_SALT", "0102030405060708090A0B0C0D0E0F10"),
            (
                "AUTH_SESSKEY",
                "A0A1A2A3A4A5A6A7A8A9AAABACADAEAFB0B1B2B3B4B5B6B7B8B9BABBBCBDBEBF",
            ),
        ];
        let session = session
            .iter()
            .map(|x| (x.0.to_string(), x.1.to_string()))
            .collect();
        let credentials =
            Credentials::with_random(&session, "heslo ě", [1; 32], [2; 16], [3; 16]).unwrap();
        assert_eq!(
            credentials.session_key,
            "6A38FC764E898D664BA825105919825F28E3A9CC38CFFE86B7E05728DF337C9E"
        );
        assert_eq!(credentials.speedy_key, "7C88AD7BD6D6D04142DD818B79F44EFC9AFF32AF422022652C139933836FCE699345BC5D9743B7D1E6D184D7BDF2C3D0F09FBC002F42E54297319C69E587349C3CFCD903ED13F1491ED93BEB51C074A9");
        assert_eq!(
            credentials.password,
            "5DBD10F347D0BDFDFA75625E1E7243AB380AE0B79DF5E091969330BD48360686"
        );
        assert!(!credentials.verify_server(&session));
    }
}
