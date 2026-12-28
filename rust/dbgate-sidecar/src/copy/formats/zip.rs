//! Entries of a ZIP file. Files with anything unusual are left to the JS implementation.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use flate2::read::DeflateDecoder;

use super::unsupported;
use crate::copy::CopyError;

const END_LENGTH: u64 = 22;
const MAX_COMMENT_LENGTH: u64 = 65535;

struct Entry {
    is_compressed: bool,
    compressed_size: u64,
    size: u64,
    offset: u64,
}

pub struct ZipFile {
    file: File,
    /// By lowercase name
    entries: HashMap<String, Entry>,
}

fn number(bytes: &[u8], position: usize, length: usize) -> u64 {
    let bytes = &bytes[position..position + length];
    bytes.iter().rev().fold(0, |x, y| x << 8 | u64::from(*y))
}

fn invalid() -> CopyError {
    unsupported("unexpected format of a ZIP file")
}

/// Fails when the data don't have the expected size, content is not checked in JS.
struct SizedReader<R> {
    reader: R,
    remaining: u64,
}

impl<R: Read> Read for SizedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = self.reader.read(buffer)?;
        let is_end = length == 0 && !buffer.is_empty();
        if length as u64 > self.remaining || (is_end && self.remaining > 0) {
            return Err(io::Error::other("unexpected size of a file in ZIP"));
        }
        self.remaining -= length as u64;
        Ok(length)
    }
}

impl ZipFile {
    pub fn open(mut file: File) -> Result<ZipFile, CopyError> {
        let length = file.seek(SeekFrom::End(0))?;
        let tail_length = length.min(END_LENGTH + MAX_COMMENT_LENGTH);
        let mut tail = vec![];
        file.seek(SeekFrom::Start(length - tail_length))?;
        file.read_to_end(&mut tail)?;
        let end = tail.windows(4).rposition(|x| x == b"PK\x05\x06");
        let end = end.map(|x| &tail[x..]).filter(|x| x.len() >= 22);
        let end = end.ok_or_else(invalid)?;
        let count = number(end, 10, 2);
        let start = number(end, 16, 4);
        let size = number(end, 12, 4);
        if start + size > length || count == 0xffff {
            return Err(invalid());
        }

        let mut directory = vec![0; size as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut directory)?;
        let mut entries = HashMap::new();
        let mut rest = directory.as_slice();
        for _ in 0..count {
            if rest.len() < 46 || !rest.starts_with(b"PK\x01\x02") {
                return Err(invalid());
            }
            let flags = number(rest, 8, 2);
            let method = number(rest, 10, 2);
            let name_end = 46 + number(rest, 28, 2) as usize;
            let entry_end = name_end + (number(rest, 30, 2) + number(rest, 32, 2)) as usize;
            let entry = Entry {
                is_compressed: method == 8,
                compressed_size: number(rest, 20, 4),
                size: number(rest, 24, 4),
                offset: number(rest, 42, 4),
            };
            let sizes = [entry.compressed_size, entry.size, entry.offset];
            let is_supported = flags & 0x2041 == 0
                && matches!(method, 0 | 8)
                && sizes.iter().all(|x| *x < u32::MAX.into())
                && rest.len() >= entry_end;
            if !is_supported {
                return Err(invalid());
            }
            let name = String::from_utf8_lossy(&rest[46..name_end]).to_lowercase();
            if entries.insert(name, entry).is_some() {
                return Err(invalid());
            }
            rest = &rest[entry_end..];
        }
        Ok(ZipFile { file, entries })
    }

    /// `name` must be in lowercase.
    pub fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    pub fn reader(&self, name: &str) -> Result<Box<dyn Read>, CopyError> {
        let entry = self.entries.get(&name.to_lowercase());
        let entry = entry.ok_or_else(|| unsupported("missing file in ZIP"))?;
        let mut file = self.file.try_clone()?;
        let mut header = [0; 30];
        file.seek(SeekFrom::Start(entry.offset))?;
        file.read_exact(&mut header)?;
        if !header.starts_with(b"PK\x03\x04") {
            return Err(invalid());
        }
        let start = entry.offset + 30 + number(&header, 26, 2) + number(&header, 28, 2);
        file.seek(SeekFrom::Start(start))?;
        let data = BufReader::with_capacity(64 * 1024, file.take(entry.compressed_size));
        let reader: Box<dyn Read> = match entry.is_compressed {
            true => Box::new(DeflateDecoder::new(data)),
            false => Box::new(data),
        };
        Ok(Box::new(SizedReader {
            reader,
            remaining: entry.size,
        }))
    }

    pub fn read_text(&self, name: &str) -> Result<String, CopyError> {
        let mut text = String::new();
        self.reader(name)?
            .read_to_string(&mut text)
            .map_err(|_| invalid())?;
        Ok(text)
    }
}
