//! Code pages of collations. Port of collation.js from tedious, texts are converted in the same way as in iconv-lite.

use encoding_rs::*;

pub type Collation = [u8; 5];

const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
const CP850: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜø£Ø×ƒáíóúñÑªº¿®¬½¼¡«»░▒▓│┤ÁÂÀ©╣║╗╝¢¥┐└┴┬├─┼ãÃ╚╔╩╦╠═╬¤ðÐÊËÈıÍÎÏ┘┌█▄¦Ì▀ÓßÔÒõÕµþÞÚÛÙýÝ¯´\u{ad}±‗¾¶§÷¸°¨·¹³²■\u{a0}";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Charset {
    Utf8,
    /// Characters of bytes from 128 to 255
    Table(&'static str),
    SingleByte(&'static Encoding),
    MultiByte(&'static Encoding),
}

impl Charset {
    pub fn from_collation(collation: &Collation) -> Charset {
        let [b0, b1, _, b3, sort_id] = *collation;
        let is_utf8 = b3 & 0x04 != 0;
        if is_utf8 {
            return Charset::Utf8;
        }
        if sort_id > 0 {
            return match sort_id {
                30..=34 => Charset::Table(CP437),
                40..=44 | 49 | 55..=61 => Charset::Table(CP850),
                51..=54 | 183..=186 => Charset::SingleByte(WINDOWS_1252),
                80..=96 => Charset::SingleByte(WINDOWS_1250),
                104..=108 => Charset::SingleByte(WINDOWS_1251),
                112..=114 | 120..=122 | 124 => Charset::SingleByte(WINDOWS_1253),
                128..=130 => Charset::SingleByte(WINDOWS_1254),
                136..=138 => Charset::SingleByte(WINDOWS_1255),
                144..=146 => Charset::SingleByte(WINDOWS_1256),
                152..=160 => Charset::SingleByte(WINDOWS_1257),
                _ => Charset::Utf8,
            };
        }
        Charset::SingleByte(match u16::from_le_bytes([b0, b1]) {
            0x0404 | 0x0c04 | 0x1404 => return Charset::MultiByte(BIG5),
            0x0411 => return Charset::MultiByte(SHIFT_JIS),
            0x0412 => return Charset::MultiByte(EUC_KR),
            0x0804 => return Charset::MultiByte(GBK),
            0x0405
            | 0x040e
            | 0x0415
            | 0x0418
            | 0x041a..=0x041c
            | 0x0424
            | 0x0442
            | 0x081a
            | 0x141a => WINDOWS_1250,
            0x0419 | 0x0422 | 0x042f | 0x043f | 0x0444 | 0x046d | 0x0485 | 0x082c | 0x0c1a
            | 0x201a => WINDOWS_1251,
            0x0406
            | 0x0407
            | 0x0409..=0x040c
            | 0x040f
            | 0x0414
            | 0x0417
            | 0x042e
            | 0x0437
            | 0x043b
            | 0x0452
            | 0x0462
            | 0x047a
            | 0x047c
            | 0x047e
            | 0x0483
            | 0x083b
            | 0x085f
            | 0x0c0a => WINDOWS_1252,
            0x0408 => WINDOWS_1253,
            0x041f | 0x042c | 0x0443 => WINDOWS_1254,
            0x040d => WINDOWS_1255,
            0x0401 | 0x0420 | 0x0429 | 0x0480 | 0x048c => WINDOWS_1256,
            0x0425..=0x0427 => WINDOWS_1257,
            0x042a => WINDOWS_1258,
            0x041e => WINDOWS_874,
            // the default of tedious
            _ => return Charset::Utf8,
        })
    }

    pub fn decode(self, bytes: &[u8]) -> String {
        match self {
            Charset::Utf8 => {
                // iconv-lite removes the byte order mark
                let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
                String::from_utf8_lossy(bytes).into_owned()
            }
            Charset::Table(table) => bytes
                .iter()
                .map(|x| match x.checked_sub(128) {
                    Some(index) => table.chars().nth(index.into()).unwrap_or_default(),
                    None => char::from(*x),
                })
                .collect(),
            Charset::SingleByte(encoding) => {
                let text = encoding.decode_without_bom_handling(bytes).0;
                if !text.chars().any(is_undefined) {
                    return text.into_owned();
                }
                text.chars()
                    .map(|x| match is_undefined(x) {
                        true => char::REPLACEMENT_CHARACTER,
                        false => x,
                    })
                    .collect()
            }
            Charset::MultiByte(encoding) => {
                encoding.decode_without_bom_handling(bytes).0.into_owned()
            }
        }
    }

    pub fn encode(self, text: &str) -> Vec<u8> {
        if self == Charset::Utf8 || text.is_ascii() {
            return text.as_bytes().to_vec();
        }
        let mut res = Vec::with_capacity(text.len());
        for character in text.chars() {
            match self {
                _ if character.is_ascii() => res.push(character as u8),
                Charset::Table(table) => {
                    match table.chars().position(|x| x == character) {
                        Some(index) => res.push(128 + index as u8),
                        // one for every UTF-16 unit
                        None => res.extend(std::iter::repeat_n(b'?', character.len_utf16())),
                    }
                }
                Charset::SingleByte(encoding) => {
                    match encoding.encode(character.encode_utf8(&mut [0; 4])) {
                        (bytes, _, false) if !is_undefined(character) => {
                            res.extend_from_slice(&bytes)
                        }
                        _ => res.extend(std::iter::repeat_n(b'?', character.len_utf16())),
                    }
                }
                Charset::MultiByte(encoding) => {
                    match encoding.encode(character.encode_utf8(&mut [0; 4])) {
                        (bytes, _, false) => res.extend_from_slice(&bytes),
                        _ => res.push(b'?'),
                    }
                }
                Charset::Utf8 => {}
            }
        }
        res
    }
}

/// Web encodings map undefined bytes to control characters.
fn is_undefined(character: char) -> bool {
    ('\u{80}'..='\u{9f}').contains(&character)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables() {
        assert_eq!(CP437.chars().count(), 128);
        assert_eq!(CP850.chars().count(), 128);
    }

    #[test]
    fn collations() {
        let latin = Charset::from_collation(&[0x09, 0x04, 0xd0, 0x00, 0x34]);
        assert_eq!(latin, Charset::SingleByte(WINDOWS_1252));
        assert_eq!(latin.decode(b"a\x80\x81\xe9"), "a€\u{fffd}é");
        assert_eq!(latin.encode("a€\u{81}é中😀"), b"a\x80?\xe9???");
        let utf8 = Charset::from_collation(&[0x09, 0x04, 0xd0, 0x04, 0x00]);
        assert_eq!(utf8, Charset::Utf8);
        let table = Charset::from_collation(&[0x09, 0x04, 0, 0, 30]);
        assert_eq!(table.decode(b"\x80\xe0"), "Çα");
        assert_eq!(table.encode("Çα€"), b"\x80\xe0?");
    }
}
