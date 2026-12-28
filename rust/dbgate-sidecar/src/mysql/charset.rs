//! Character sets of the connection. It is utf8mb4, unless it is changed by the user (SET NAMES).

use std::borrow::Cow;

use encoding_rs::*;

#[derive(Clone, Copy, PartialEq)]
pub enum Charset {
    Utf8,
    /// Not decoded, value is binary.
    Binary,
    /// ISO-8859-1, this is how MySQL latin1 is decoded in mysql2.
    Latin1,
    Other(&'static Encoding),
}

impl Charset {
    /// Returns None for character sets which cannot be decoded.
    pub fn from_collation(id: u16) -> Option<Charset> {
        // MariaDB variants without padding
        let id = if (1024..2048).contains(&id) {
            id - 1024
        } else {
            id
        };
        Some(match id {
            63 => Charset::Binary,
            5 | 8 | 11 | 15 | 31 | 47 | 48 | 49 | 65 | 94 => Charset::Latin1,
            1 | 84 => Charset::Other(BIG5),
            2 | 9 | 21 | 27 | 77 => Charset::Other(ISO_8859_2),
            7 | 74 => Charset::Other(KOI8_R),
            12 | 91 | 97 | 98 => Charset::Other(EUC_JP),
            13 | 88 | 95 | 96 => Charset::Other(SHIFT_JIS),
            14 | 23 | 50 | 51 | 52 => Charset::Other(WINDOWS_1251),
            16 | 71 => Charset::Other(ISO_8859_8),
            18 | 89 => Charset::Other(WINDOWS_874),
            19 | 85 => Charset::Other(EUC_KR),
            20 | 41 | 42 | 79 => Charset::Other(ISO_8859_13),
            22 | 75 => Charset::Other(KOI8_U),
            24 | 28 | 86 | 87 => Charset::Other(GBK),
            25 | 70 => Charset::Other(ISO_8859_7),
            26 | 34 | 44 | 66 | 99 => Charset::Other(WINDOWS_1250),
            29 | 58 | 59 => Charset::Other(WINDOWS_1257),
            30 | 78 => Charset::Other(WINDOWS_1254),
            36 | 68 => Charset::Other(IBM866),
            57 | 67 => Charset::Other(WINDOWS_1256),
            248..=250 => Charset::Other(GB18030),
            3
            | 4
            | 6
            | 10
            | 32
            | 35
            | 37..=40
            | 43
            | 53..=56
            | 60..=62
            | 64
            | 69
            | 72
            | 73
            | 80..=82
            | 90
            | 92
            | 93
            | 101..=124
            | 128..=151
            | 159..=183
            | 2560.. => return None,
            _ => Charset::Utf8,
        })
    }

    /// Value of character_set_client, None for unknown names.
    pub fn from_name(name: &str) -> Option<Charset> {
        Some(match name {
            "utf8" | "utf8mb3" | "utf8mb4" => Charset::Utf8,
            "latin1" | "ascii" => Charset::Latin1,
            "big5" => Charset::Other(BIG5),
            "latin2" => Charset::Other(ISO_8859_2),
            "koi8r" => Charset::Other(KOI8_R),
            "ujis" | "eucjpms" => Charset::Other(EUC_JP),
            "sjis" | "cp932" => Charset::Other(SHIFT_JIS),
            "cp1251" => Charset::Other(WINDOWS_1251),
            "hebrew" => Charset::Other(ISO_8859_8),
            "tis620" => Charset::Other(WINDOWS_874),
            "euckr" => Charset::Other(EUC_KR),
            "latin7" => Charset::Other(ISO_8859_13),
            "koi8u" => Charset::Other(KOI8_U),
            "gb2312" | "gbk" => Charset::Other(GBK),
            "greek" => Charset::Other(ISO_8859_7),
            "cp1250" => Charset::Other(WINDOWS_1250),
            "cp1257" => Charset::Other(WINDOWS_1257),
            "latin5" => Charset::Other(WINDOWS_1254),
            "cp866" => Charset::Other(IBM866),
            "cp1256" => Charset::Other(WINDOWS_1256),
            "gb18030" => Charset::Other(GB18030),
            _ => return None,
        })
    }

    pub fn decode(self, bytes: &[u8]) -> Cow<'_, str> {
        match self {
            Charset::Utf8 | Charset::Binary => String::from_utf8_lossy(bytes),
            Charset::Latin1 => bytes.iter().map(|x| *x as char).collect(),
            Charset::Other(encoding) => encoding.decode_without_bom_handling(bytes).0,
        }
    }

    pub fn encode(self, text: &str) -> Cow<'_, [u8]> {
        match self {
            Charset::Utf8 | Charset::Binary => Cow::Borrowed(text.as_bytes()),
            Charset::Latin1 => text
                .chars()
                .map(|x| u8::try_from(x as u32).unwrap_or(b'?'))
                .collect(),
            Charset::Other(encoding) => {
                let mut res = Vec::with_capacity(text.len());
                for part in text.chars() {
                    let mut buffer = [0; 4];
                    // unknown characters would be replaced by HTML entities
                    match encoding.encode(part.encode_utf8(&mut buffer)) {
                        (bytes, _, false) => res.extend_from_slice(&bytes),
                        _ => res.push(b'?'),
                    }
                }
                Cow::Owned(res)
            }
        }
    }
}
