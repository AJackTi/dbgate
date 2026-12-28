//! Minimal reader and writer of BSON documents.

pub mod kind {
    pub const DOUBLE: u8 = 1;
    pub const STRING: u8 = 2;
    pub const DOCUMENT: u8 = 3;
    pub const ARRAY: u8 = 4;
    pub const BINARY: u8 = 5;
    pub const UNDEFINED: u8 = 6;
    pub const OBJECT_ID: u8 = 7;
    pub const BOOLEAN: u8 = 8;
    pub const DATE: u8 = 9;
    pub const NULL: u8 = 10;
    pub const REGEX: u8 = 11;
    pub const DB_POINTER: u8 = 12;
    pub const CODE: u8 = 13;
    pub const SYMBOL: u8 = 14;
    pub const CODE_WITH_SCOPE: u8 = 15;
    pub const INT32: u8 = 16;
    pub const TIMESTAMP: u8 = 17;
    pub const INT64: u8 = 18;
    pub const DECIMAL128: u8 = 19;
    pub const MAX_KEY: u8 = 127;
    pub const MIN_KEY: u8 = 255;
}

#[derive(Debug, PartialEq)]
pub struct InvalidBson;

type Res<T> = Result<T, InvalidBson>;

#[derive(Debug, Clone, Copy)]
pub struct Element<'a> {
    pub kind: u8,
    pub name: &'a [u8],
    /// Encoded value, its length is always valid for the kind
    pub value: &'a [u8],
}

fn bytes<const N: usize>(data: &[u8]) -> Res<[u8; N]> {
    data.get(..N)
        .and_then(|x| x.try_into().ok())
        .ok_or(InvalidBson)
}

pub fn read_i32(data: &[u8]) -> Res<i32> {
    bytes(data).map(i32::from_le_bytes)
}

fn read_length(data: &[u8]) -> Res<usize> {
    read_i32(data)?.try_into().map_err(|_| InvalidBson)
}

/// Text ended by a zero byte, returns also the rest.
pub fn split_cstring(data: &[u8]) -> Res<(&[u8], &[u8])> {
    let end = data.iter().position(|x| *x == 0).ok_or(InvalidBson)?;
    Ok((&data[..end], &data[end + 1..]))
}

/// Text with a length, returns also the rest.
pub fn split_string(data: &[u8]) -> Res<(&[u8], &[u8])> {
    let length = read_length(data)?;
    let content = data
        .get(4..)
        .and_then(|x| x.get(..length))
        .ok_or(InvalidBson)?;
    match content.split_last() {
        Some((0, text)) => Ok((text, &data[4 + length..])),
        _ => Err(InvalidBson),
    }
}

/// Document at the beginning of `data`, including its length.
pub fn take_document(data: &[u8]) -> Res<&[u8]> {
    let length = read_length(data)?;
    let document = data.get(..length).ok_or(InvalidBson)?;
    match document {
        [_, _, _, _, .., 0] => Ok(document),
        _ => Err(InvalidBson),
    }
}

fn value_length(kind: u8, data: &[u8]) -> Res<usize> {
    let rest_length = |rest: &[u8]| data.len() - rest.len();
    Ok(match kind {
        kind::DOUBLE | kind::DATE | kind::TIMESTAMP | kind::INT64 => 8,
        kind::STRING | kind::CODE | kind::SYMBOL => rest_length(split_string(data)?.1),
        kind::DOCUMENT | kind::ARRAY => take_document(data)?.len(),
        kind::BINARY => read_length(data)?.checked_add(5).ok_or(InvalidBson)?,
        kind::UNDEFINED | kind::NULL | kind::MIN_KEY | kind::MAX_KEY => 0,
        kind::OBJECT_ID => 12,
        kind::BOOLEAN => 1,
        kind::REGEX => rest_length(split_cstring(split_cstring(data)?.1)?.1),
        kind::DB_POINTER => rest_length(split_string(data)?.1) + 12,
        kind::CODE_WITH_SCOPE => read_length(data)?,
        kind::INT32 => 4,
        kind::DECIMAL128 => 16,
        _ => return Err(InvalidBson),
    })
}

/// Elements of a document or an array
pub struct Elements<'a> {
    rest: &'a [u8],
}

pub fn elements(document: &[u8]) -> Elements<'_> {
    Elements {
        rest: document.get(4..).unwrap_or_default(),
    }
}

impl<'a> Elements<'a> {
    fn read(&mut self) -> Res<Element<'a>> {
        let (kind, data) = self.rest.split_first().ok_or(InvalidBson)?;
        let (name, data) = split_cstring(data)?;
        let length = value_length(*kind, data)?;
        let value = data.get(..length).ok_or(InvalidBson)?;
        self.rest = &data[length..];
        Ok(Element {
            kind: *kind,
            name,
            value,
        })
    }
}

impl<'a> Iterator for Elements<'a> {
    type Item = Res<Element<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        // zero ends the document
        if self.rest.len() <= 1 {
            return None;
        }
        let res = self.read();
        if res.is_err() {
            self.rest = &[];
        }
        Some(res)
    }
}

impl<'a> Element<'a> {
    pub fn as_document(&self) -> Option<&'a [u8]> {
        matches!(self.kind, kind::DOCUMENT | kind::ARRAY).then_some(self.value)
    }

    pub fn as_str(&self) -> Option<&'a str> {
        if self.kind != kind::STRING {
            return None;
        }
        std::str::from_utf8(split_string(self.value).ok()?.0).ok()
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self.kind {
            kind::INT32 => read_i32(self.value).ok().map(i64::from),
            kind::INT64 => bytes(self.value).ok().map(i64::from_le_bytes),
            kind::DOUBLE => bytes(self.value).ok().map(|x| f64::from_le_bytes(x) as i64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.kind {
            kind::BOOLEAN => Some(self.value[0] != 0),
            _ => self.as_i64().map(|x| x != 0),
        }
    }

    pub fn as_binary(&self) -> Option<&'a [u8]> {
        (self.kind == kind::BINARY).then(|| &self.value[5..])
    }
}

pub fn get<'a>(document: &'a [u8], name: &str) -> Option<Element<'a>> {
    elements(document)
        .map_while(Result::ok)
        .find(|x| x.name == name.as_bytes())
}

/// Encoder of one document. Names must not contain zero bytes.
pub struct Document {
    data: Vec<u8>,
}

impl Document {
    pub fn new() -> Document {
        Document { data: vec![0; 4] }
    }

    pub fn raw(mut self, kind: u8, name: &str, value: &[u8]) -> Document {
        debug_assert!(!name.contains('\0'));
        self.data.push(kind);
        self.data.extend_from_slice(name.as_bytes());
        self.data.push(0);
        self.data.extend_from_slice(value);
        self
    }

    pub fn element(self, name: &str, element: &Element) -> Document {
        self.raw(element.kind, name, element.value)
    }

    pub fn int(self, name: &str, value: i32) -> Document {
        self.raw(kind::INT32, name, &value.to_le_bytes())
    }

    pub fn long(self, name: &str, value: i64) -> Document {
        self.raw(kind::INT64, name, &value.to_le_bytes())
    }

    pub fn bool(self, name: &str, value: bool) -> Document {
        self.raw(kind::BOOLEAN, name, &[value.into()])
    }

    pub fn string(self, name: &str, value: &str) -> Document {
        let mut data = (value.len() as i32 + 1).to_le_bytes().to_vec();
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        self.raw(kind::STRING, name, &data)
    }

    pub fn binary(self, name: &str, value: &[u8]) -> Document {
        let mut data = (value.len() as i32).to_le_bytes().to_vec();
        data.push(0);
        data.extend_from_slice(value);
        self.raw(kind::BINARY, name, &data)
    }

    pub fn document(self, name: &str, value: Document) -> Document {
        self.raw(kind::DOCUMENT, name, &value.finish())
    }

    pub fn array(self, name: &str, items: impl IntoIterator<Item = Document>) -> Document {
        let mut array = Document::new();
        for (index, item) in items.into_iter().enumerate() {
            array = array.document(&index.to_string(), item);
        }
        self.raw(kind::ARRAY, name, &array.finish())
    }

    pub fn append(mut self, document: &[u8]) -> Document {
        if let Some(elements) = document.get(4..document.len().max(5) - 1) {
            self.data.extend_from_slice(elements);
        }
        self
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.data.push(0);
        finish_document(&mut self.data, 0);
        self.data
    }
}

/// Sets the length of a document from `start` to the end of `data`.
pub fn finish_document(data: &mut [u8], start: usize) {
    let length = (data.len() - start) as i32;
    data[start..start + 4].copy_from_slice(&length.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let data = Document::new()
            .int("a", -5)
            .string("b", "žx")
            .array("c", [Document::new().bool("d", true), Document::new()])
            .binary("e", b"\0\x01")
            .finish();
        assert_eq!(take_document(&data), Ok(&data[..]));
        assert_eq!(elements(&data).count(), 4);
        assert_eq!(get(&data, "a").unwrap().as_i64(), Some(-5));
        assert_eq!(get(&data, "b").unwrap().as_str(), Some("žx"));
        assert_eq!(get(&data, "e").unwrap().as_binary(), Some(&b"\0\x01"[..]));
        let array = get(&data, "c").unwrap().as_document().unwrap();
        let items: Vec<_> = elements(array).map(Result::unwrap).collect();
        assert_eq!(items.len(), 2);
        let first = get(items[0].as_document().unwrap(), "d").unwrap();
        assert_eq!(first.as_bool(), Some(true));
        let copy = Document::new().append(&data).finish();
        assert_eq!(copy, data);
    }

    #[test]
    fn invalid_documents() {
        let data = Document::new().string("a", "text").finish();
        for length in 0..data.len() {
            assert_eq!(take_document(&data[..length]), Err(InvalidBson));
            // must not panic
            let _ = elements(&data[..length]).count();
        }
        for index in 0..data.len() {
            for value in [0, 1, 5, 0x7f, 0xff] {
                let mut changed = data.clone();
                changed[index] = value;
                let _ = elements(&changed).count();
            }
        }
        assert!(elements(b"\x09\0\0\0\x20a\0\0").next().unwrap().is_err());
    }
}
