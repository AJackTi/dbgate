//! Reading of lines from a file, which can be appended by a running query at the same time.

use std::fs::{File, Metadata};
use std::io;
use std::time::{Duration, SystemTime};

use memchr::{memchr2, memchr2_iter, memrchr2};

use super::value::{Res, Unsupported};

const READ_SIZE: usize = 128 * 1024;
const MIN_BLOCK_SIZE: usize = 256 * 1024;
const MAX_BLOCK_SIZE: usize = 4 * 1024 * 1024;
/// Limits memory used for one line
const MAX_LINE_SIZE: usize = 512 * 1024 * 1024;
const FINGERPRINT_SIZE: u64 = 4096;

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], position: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, position)
}

#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], position: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, position)
}

pub fn read_exact_at(file: &File, mut buffer: &mut [u8], mut position: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        match read_at(file, buffer, position) {
            // the file was truncated
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => {
                buffer = &mut buffer[count..];
                position += count as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn read_range(file: &File, start: u64, end: u64) -> io::Result<Vec<u8>> {
    let mut res = vec![0; (end - start) as usize];
    read_exact_at(file, &mut res, start)?;
    Ok(res)
}

/// Detects changes of the file
#[derive(PartialEq, Clone)]
struct Identity {
    size: u64,
    modified: Option<SystemTime>,
    file_id: (u64, u64),
}

impl Identity {
    fn new(metadata: &Metadata) -> Identity {
        #[cfg(unix)]
        let file_id = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(not(unix))]
        let file_id = (0, 0);
        Identity {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            file_id,
        }
    }

    /// The file could be changed again without a change of the time
    fn is_recent(&self) -> bool {
        self.modified
            .and_then(|x| SystemTime::now().duration_since(x).ok())
            .is_none_or(|x| x < Duration::from_millis(100))
    }
}

/// Version of the file with a known range of rows
#[derive(Clone)]
pub struct Snapshot {
    identity: Identity,
    is_recent: bool,
    /// Beginning of the file and the part before `end`
    fingerprint: (Vec<u8>, Vec<u8>),
    /// Position of the first line after the header
    pub start: u64,
    /// End of the last finished line
    pub end: u64,
    /// The last line without a line break. It is not finished yet, when a query is running.
    pub tail: Vec<u8>,
}

pub enum Change {
    None,
    /// New lines were added
    Appended,
    Replaced,
}

impl Snapshot {
    pub fn empty() -> Snapshot {
        Snapshot {
            identity: Identity {
                size: u64::MAX,
                modified: None,
                file_id: (0, 0),
            },
            is_recent: true,
            fingerprint: (vec![], vec![]),
            start: 0,
            end: 0,
            tail: vec![],
        }
    }

    pub fn size(&self) -> u64 {
        self.identity.size
    }

    fn read_fingerprint(file: &File, end: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
        Ok((
            read_range(file, 0, end.min(FINGERPRINT_SIZE))?,
            read_range(file, end.saturating_sub(FINGERPRINT_SIZE), end)?,
        ))
    }

    /// `can_append` is set only for results of queries, whose existing lines are never changed
    pub fn update(&mut self, file: &File, can_append: bool) -> io::Result<Change> {
        let identity = Identity::new(&file.metadata()?);
        let is_same_file = identity.file_id == self.identity.file_id;
        if identity == self.identity && (can_append || !self.is_recent) {
            return Ok(Change::None);
        }
        let is_appended = can_append
            && is_same_file
            && identity.size >= self.identity.size
            && Self::read_fingerprint(file, self.end)? == self.fingerprint;

        let size = identity.size;
        let from = if is_appended { self.end } else { 0 };
        let mut end = from;
        let mut block_end = size;
        while block_end > from {
            let block_start = block_end.saturating_sub(READ_SIZE as u64).max(from);
            let block = read_range(file, block_start, block_end)?;
            if let Some(index) = memrchr2(b'\n', b'\r', &block) {
                end = block_start + index as u64 + 1;
                break;
            }
            block_end = block_start;
        }
        if size - end > MAX_LINE_SIZE as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.tail = read_range(file, end, size)?;
        self.end = end;
        self.fingerprint = Self::read_fingerprint(file, end)?;
        self.is_recent = identity.is_recent();
        self.identity = identity;
        if is_appended {
            return Ok(Change::Appended);
        }
        self.start = 0;
        Ok(Change::Replaced)
    }
}

/// Reads lines one by one, empty lines are skipped
pub struct LineReader<'a> {
    file: &'a File,
    end: u64,
    buffer: Vec<u8>,
    /// Position of the buffer in the file
    buffer_start: u64,
    /// Position in the buffer
    position: usize,
}

impl<'a> LineReader<'a> {
    /// `end` is the end of a finished line
    pub fn new(file: &'a File, start: u64, end: u64) -> Self {
        LineReader {
            file,
            end,
            buffer: vec![],
            buffer_start: start,
            position: 0,
        }
    }

    pub fn seek(&mut self, position: u64) {
        let buffer_end = self.buffer_start + self.buffer.len() as u64;
        if (self.buffer_start..buffer_end).contains(&position) {
            self.position = (position - self.buffer_start) as usize;
        } else {
            self.buffer.clear();
            self.buffer_start = position;
            self.position = 0;
        }
    }

    pub fn next_line(&mut self) -> Res<Option<(u64, &[u8])>> {
        let mut searched = self.position;
        loop {
            match memchr2(b'\n', b'\r', &self.buffer[searched..]) {
                Some(0) if searched == self.position => {
                    self.position += 1;
                    searched += 1;
                }
                Some(length) => {
                    let start = self.position;
                    let end = searched + length;
                    self.position = end + 1;
                    let offset = self.buffer_start + start as u64;
                    return Ok(Some((offset, &self.buffer[start..end])));
                }
                None => {
                    self.buffer.drain(..self.position);
                    self.buffer_start += self.position as u64;
                    self.position = 0;
                    searched = self.buffer.len();
                    let file_position = self.buffer_start + searched as u64;
                    if file_position >= self.end {
                        return Ok(None);
                    }
                    if searched > MAX_LINE_SIZE {
                        return Err(Unsupported);
                    }
                    // longer lines are read by bigger parts
                    let size = (READ_SIZE.max(searched) as u64).min(self.end - file_position);
                    self.buffer.resize(searched + size as usize, 0);
                    read_exact_at(self.file, &mut self.buffer[searched..], file_position)?;
                }
            }
        }
    }
}

/// Lines of a block with their positions in the file
pub fn lines_of(block: &[u8], block_start: u64) -> impl Iterator<Item = (u64, &[u8])> {
    let mut start = 0;
    memchr2_iter(b'\n', b'\r', block)
        .map(move |end| {
            let line = &block[start..end];
            let offset = block_start + start as u64;
            start = end + 1;
            (offset, line)
        })
        .filter(|(_, line)| !line.is_empty())
}

pub fn thread_count() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    // other processes need CPU, too
    cores.div_ceil(2).min(4)
}

/// Processes blocks of whole lines in more threads. Results are given to `sink` in the original order together with
/// the end of the block, until it returns false.
pub fn process_blocks<T: Send>(
    file: &File,
    start: u64,
    end: u64,
    work: impl Fn(&[u8], u64) -> T + Sync,
    mut sink: impl FnMut(T, u64) -> Res<bool>,
) -> Res<()> {
    let mut position = start;
    let mut block_size = MIN_BLOCK_SIZE;
    let mut buffers: Vec<Vec<u8>> = (0..thread_count()).map(|_| vec![]).collect();
    while position < end {
        let mut blocks: Vec<(&[u8], u64)> = vec![];
        for buffer in &mut buffers {
            if position == end {
                break;
            }
            buffer.clear();
            let mut size = block_size;
            let length = loop {
                let read = buffer.len();
                let wanted = (size as u64).min(end - position) as usize;
                buffer.resize(wanted, 0);
                read_exact_at(file, &mut buffer[read..], position + read as u64)?;
                if let Some(index) = memrchr2(b'\n', b'\r', &buffer[read..]) {
                    break read + index + 1;
                }
                if wanted < size || size > MAX_LINE_SIZE {
                    // end of the range is always an end of a line
                    return Err(Unsupported);
                }
                size *= 2;
            };
            blocks.push((&buffer[..length], position));
            position += length as u64;
        }
        block_size = (block_size * 2).min(MAX_BLOCK_SIZE);
        let results: Vec<T> = std::thread::scope(|scope| {
            let (first, others) = blocks.split_first().expect("not empty range");
            let work = &work;
            let threads: Vec<_> = others
                .iter()
                .map(|&(block, start)| scope.spawn(move || work(block, start)))
                .collect();
            let first = work(first.0, first.1);
            let others = threads.into_iter().map(|x| x.join().expect("thread"));
            std::iter::once(first).chain(others).collect()
        });
        for (result, &(block, block_start)) in results.into_iter().zip(&blocks) {
            if !sink(result, block_start + block.len() as u64)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Positions of rows. When there are too many of them, only every `stride`-th position is stored.
pub struct Positions {
    stride: u64,
    positions: Vec<u64>,
    pub count: u64,
}

const MAX_POSITIONS: usize = 1 << 20;

impl Positions {
    pub fn new() -> Self {
        Positions {
            stride: 1,
            positions: vec![],
            count: 0,
        }
    }

    pub fn push(&mut self, position: u64) {
        if self.count.is_multiple_of(self.stride) {
            if self.positions.len() == MAX_POSITIONS {
                let mut index = 0;
                self.positions.retain(|_| {
                    index += 1;
                    index % 2 == 1
                });
                self.stride *= 2;
            }
            // MAX_POSITIONS is even, so the current one belongs also to the longer stride
            self.positions.push(position);
        }
        self.count += 1;
    }

    /// Known position of the row
    pub fn get(&self, index: u64) -> Option<u64> {
        let is_stored = index < self.count && index.is_multiple_of(self.stride);
        is_stored.then(|| self.positions[(index / self.stride) as usize])
    }

    /// The nearest stored row which isn't after `index`
    pub fn before(&self, index: u64) -> Option<(u64, u64)> {
        let stored = (index / self.stride) as usize;
        let position = self.positions.get(stored)?;
        Some((stored as u64 * self.stride, *position))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_with_stride() {
        let mut positions = Positions::new();
        let count = MAX_POSITIONS as u64 * 5 + 3;
        for index in 0..count {
            positions.push(index * 10);
        }
        assert_eq!(positions.count, count);
        assert!(positions.positions.len() <= MAX_POSITIONS);
        for index in [0, 1, 7, 8, 12345, count - 1] {
            let (stored, position) = positions.before(index).unwrap();
            assert_eq!(position, stored * 10);
            assert!(index - stored < positions.stride);
            assert_eq!(positions.get(stored), Some(position));
        }
        assert_eq!(positions.get(count), None);
    }

    #[test]
    fn lines_of_block() {
        let lines: Vec<_> = lines_of(b"a\r\nb\n\nc\rd\n", 10).collect();
        let expected: Vec<(u64, &[u8])> = vec![(10, b"a"), (13, b"b"), (16, b"c"), (18, b"d")];
        assert_eq!(lines, expected);
    }
}
