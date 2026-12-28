//! Transport of messages: TNS packets, encoding of integers and texts. See `client` for messages.

use std::io::{self, Read, Write};
use std::ops::Range;
use std::time::{Duration, Instant};

use crate::net::{is_timeout, Stream};

const PACKET_CONNECT: u8 = 1;
const PACKET_ACCEPT: u8 = 2;
const PACKET_DATA: u8 = 6;
const PACKET_RESEND: u8 = 11;
const PACKET_MARKER: u8 = 12;
const PACKET_CONTROL: u8 = 14;

const HEADER_LENGTH: usize = 8;
const DATA_FLAGS_LENGTH: usize = 2;
const CONNECT_PACKET_LENGTH: usize = 74;
/// Longer data are sent in the next packet.
const MAX_INLINE_CONNECT_DATA: usize = 230;
/// Later versions mark ends of responses in a different way.
const PROTOCOL_VERSION: u16 = 318;
const MIN_PROTOCOL_VERSION: u16 = 300;
/// Oracle 12.1, packets with 32-bit lengths
const MIN_ACCEPTED_VERSION: u16 = 315;
const PROTOCOL_CHARACTERISTICS: u16 = 0x130e;
const SDU: u32 = 8192;
const TDU: u32 = 2_097_152;
const NO_NETWORK_SERVICES: u8 = 0x08;
const NETWORK_SERVICES_DISABLED: u8 = 0x04;
const COMPRESSION_ON: u8 = 0x80;
const FLAG_END_OF_FILE: u16 = 0x40;

const MARKER_RESET: u8 = 2;
const MARKER_INTERRUPT: u8 = 3;

const READ_BUFFER_SIZE: usize = 64 * 1024;
/// Processed data are removed from the buffer when there are more of them.
const COMPACT_SIZE: usize = 64 * 1024;
/// Handler is informed when nothing was received for this time.
const TICK: Duration = Duration::from_millis(20);

const MAX_SHORT_LENGTH: usize = 252;
const LONG_LENGTH: u8 = 254;
const NULL_LENGTH: u8 = 255;
const CHUNK_SIZE: usize = 32767;

#[derive(Debug)]
pub enum ReadError {
    /// Server has interrupted the response, the next message describes an error.
    Break,
    Connection(String),
    /// Received data are not understood, connection cannot be used any more.
    Protocol(String),
}

impl From<io::Error> for ReadError {
    fn from(err: io::Error) -> Self {
        ReadError::Connection(err.to_string())
    }
}

pub type ReadResult<T> = Result<T, ReadError>;

fn protocol_error<T>(text: &str) -> ReadResult<T> {
    Err(ReadError::Protocol(text.to_string()))
}

/// Body of a message
#[derive(Default)]
pub struct Writer {
    pub data: Vec<u8>,
}

impl Writer {
    pub fn u8(&mut self, value: u8) {
        self.data.push(value);
    }

    pub fn raw(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }

    pub fn u16(&mut self, value: u16) {
        self.raw(&value.to_be_bytes());
    }

    /// Integer with a variable length
    pub fn ub4(&mut self, value: u32) {
        match value {
            0 => self.u8(0),
            1..=0xff => self.raw(&[1, value as u8]),
            0x100..=0xffff => {
                self.u8(2);
                self.u16(value as u16);
            }
            _ => {
                self.u8(4);
                self.raw(&value.to_be_bytes());
            }
        }
    }

    pub fn length(&mut self, value: usize) {
        self.ub4(u32::try_from(value).unwrap_or(u32::MAX));
    }

    pub fn bytes(&mut self, value: &[u8]) {
        if value.len() <= MAX_SHORT_LENGTH {
            self.u8(value.len() as u8);
            return self.raw(value);
        }
        self.u8(LONG_LENGTH);
        for chunk in value.chunks(CHUNK_SIZE) {
            self.length(chunk.len());
            self.raw(chunk);
        }
        self.ub4(0);
    }

    pub fn key_value(&mut self, key: &str, value: &str, flags: u32) {
        self.length(key.len());
        self.bytes(key.as_bytes());
        self.length(value.len());
        if !value.is_empty() {
            self.bytes(value.as_bytes());
        }
        self.ub4(flags);
    }
}

/// Network connection with buffers. Values are read from joined payloads of packets.
pub struct Channel {
    stream: Stream,
    packet_size: usize,
    has_long_header: bool,
    /// Data from the network
    raw: Vec<u8>,
    raw_range: Range<usize>,
    data: Vec<u8>,
    position: usize,
    /// Value received in chunks
    joined: Vec<u8>,
    deadline: Option<Instant>,
    is_interrupted: bool,
}

pub enum Accepted {
    Yes,
    /// Reason why the JS driver has to be used
    No(String),
}

fn connect_packet(connect_data: &[u8]) -> Vec<u8> {
    let is_inline = connect_data.len() <= MAX_INLINE_CONNECT_DATA;
    let mut packet = vec![0; CONNECT_PACKET_LENGTH];
    let mut put = |position: usize, bytes: &[u8]| {
        packet[position..position + bytes.len()].copy_from_slice(bytes);
    };
    let length = CONNECT_PACKET_LENGTH + if is_inline { connect_data.len() } else { 0 };
    put(0, &(length as u16).to_be_bytes());
    put(4, &[PACKET_CONNECT]);
    put(8, &PROTOCOL_VERSION.to_be_bytes());
    put(10, &MIN_PROTOCOL_VERSION.to_be_bytes());
    // no special options
    put(12, &1u16.to_be_bytes());
    put(14, &(SDU as u16).to_be_bytes());
    put(16, &u16::MAX.to_be_bytes());
    put(18, &PROTOCOL_CHARACTERISTICS.to_be_bytes());
    put(22, &1u16.to_be_bytes());
    put(24, &(connect_data.len() as u16).to_be_bytes());
    put(26, &(CONNECT_PACKET_LENGTH as u16).to_be_bytes());
    put(32, &[NO_NETWORK_SERVICES, NO_NETWORK_SERVICES]);
    put(58, &SDU.to_be_bytes());
    put(62, &TDU.to_be_bytes());
    if is_inline {
        packet.extend_from_slice(connect_data);
    } else {
        let length = HEADER_LENGTH + DATA_FLAGS_LENGTH + connect_data.len();
        packet.extend_from_slice(&(length as u16).to_be_bytes());
        packet.extend_from_slice(&[0, 0, PACKET_DATA, 0, 0, 0, 0, 0]);
        packet.extend_from_slice(connect_data);
    }
    packet
}

impl Channel {
    pub fn new(stream: Stream) -> Channel {
        Channel {
            stream,
            packet_size: SDU as usize,
            has_long_header: false,
            raw: vec![0; READ_BUFFER_SIZE],
            raw_range: 0..0,
            data: Vec::with_capacity(READ_BUFFER_SIZE),
            position: 0,
            joined: vec![],
            deadline: None,
            is_interrupted: false,
        }
    }

    pub fn set_connect_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    /// Opens a session with the listener.
    pub fn connect(&mut self, connect_data: &str) -> ReadResult<Accepted> {
        let request = connect_packet(connect_data.as_bytes());
        self.stream.write_all(&request)?;
        loop {
            let Some((packet_type, packet)) = self.next_packet()? else {
                return Err(ReadError::Connection("timeout".to_string()));
            };
            let packet = &self.raw[packet];
            match packet_type {
                PACKET_RESEND => self.stream.write_all(&request)?,
                PACKET_ACCEPT => {
                    let Some(accept) = packet.first_chunk::<45>() else {
                        return Ok(Accepted::No("old version of the server".to_string()));
                    };
                    if u16::from_be_bytes([accept[8], accept[9]]) < MIN_ACCEPTED_VERSION {
                        return Ok(Accepted::No("old version of the server".to_string()));
                    }
                    if accept[23] & NO_NETWORK_SERVICES == 0
                        && accept[22] & NETWORK_SERVICES_DISABLED == 0
                    {
                        return Ok(Accepted::No("network encryption".to_string()));
                    }
                    if accept[40] & COMPRESSION_ON != 0 {
                        return Ok(Accepted::No("network compression".to_string()));
                    }
                    let size = u32::from_be_bytes([accept[32], accept[33], accept[34], accept[35]]);
                    if !(512..=TDU).contains(&size) {
                        return protocol_error("invalid packet size");
                    }
                    self.packet_size = size as usize;
                    self.has_long_header = true;
                    return Ok(Accepted::Yes);
                }
                other => {
                    return Ok(Accepted::No(format!("response {other} of the listener")));
                }
            }
        }
    }

    /// Parts of the message are sent in packets.
    pub fn send(&mut self, message: &Writer) -> io::Result<()> {
        self.data.clear();
        self.position = 0;
        let payload_size = self.packet_size - HEADER_LENGTH - DATA_FLAGS_LENGTH;
        let mut packets = Vec::with_capacity(message.data.len() + 64);
        for part in message.data.chunks(payload_size) {
            self.start_packet(&mut packets, PACKET_DATA, DATA_FLAGS_LENGTH + part.len());
            packets.extend_from_slice(&[0, 0]);
            packets.extend_from_slice(part);
            if packets.len() >= READ_BUFFER_SIZE {
                self.stream.write_all(&packets)?;
                packets.clear();
            }
        }
        self.stream.write_all(&packets)?;
        self.stream.flush()
    }

    fn start_packet(&self, packets: &mut Vec<u8>, packet_type: u8, length: usize) {
        packets.extend_from_slice(&((HEADER_LENGTH + length) as u32).to_be_bytes());
        packets.extend_from_slice(&[packet_type, 0, 0, 0]);
    }

    fn send_marker(&mut self, marker: u8) -> io::Result<()> {
        let mut packet = vec![];
        self.start_packet(&mut packet, PACKET_MARKER, 3);
        packet.extend_from_slice(&[1, 0, marker]);
        self.stream.write_all(&packet)?;
        self.stream.flush()
    }

    pub fn send_end_of_file(&mut self) {
        let mut packet = vec![];
        self.start_packet(&mut packet, PACKET_DATA, DATA_FLAGS_LENGTH);
        packet.extend_from_slice(&FLAG_END_OF_FILE.to_be_bytes());
        let _ = self.stream.write_all(&packet);
    }

    /// Responses are read with a timeout, if it is needed for the deadline or for `has_data`.
    pub fn start_ticking(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.deadline = timeout.map(|x| Instant::now() + x);
        self.is_interrupted = false;
        self.stream.set_read_timeout(Some(TICK))
    }

    /// Returns true if the running call was interrupted, because it took too long.
    pub fn stop_ticking(&mut self) -> io::Result<bool> {
        self.deadline = None;
        self.stream.set_read_timeout(None)?;
        Ok(std::mem::take(&mut self.is_interrupted))
    }

    /// Waits for the next message, returns false when nothing was received for a while.
    pub fn has_data(&mut self) -> ReadResult<bool> {
        if self.position < self.data.len() || !self.raw_range.is_empty() || self.fill_raw()? {
            return Ok(true);
        }
        self.interrupt_after_deadline()?;
        Ok(false)
    }

    fn interrupt_after_deadline(&mut self) -> io::Result<()> {
        if self.deadline.is_some_and(|x| Instant::now() >= x) {
            self.deadline = None;
            self.is_interrupted = true;
            self.send_marker(MARKER_INTERRUPT)?;
        }
        Ok(())
    }

    /// Returns false when nothing was received within the read timeout of the stream.
    fn fill_raw(&mut self) -> ReadResult<bool> {
        if self.raw_range.is_empty() {
            self.raw_range = 0..0;
        } else if self.raw_range.end == self.raw.len() {
            if self.raw_range.start == 0 {
                self.raw.resize(self.raw.len() * 2, 0);
            } else {
                self.raw.copy_within(self.raw_range.clone(), 0);
                self.raw_range = 0..self.raw_range.len();
            }
        }
        loop {
            match self.stream.read(&mut self.raw[self.raw_range.end..]) {
                Ok(0) => return Err(ReadError::Connection("socket hang up".to_string())),
                Ok(count) => {
                    self.raw_range.end += count;
                    return Ok(true);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if is_timeout(&err) => return Ok(false),
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Returns type and position of the next packet, None after a timeout.
    fn next_packet(&mut self) -> ReadResult<Option<(u8, Range<usize>)>> {
        loop {
            let received = &self.raw[self.raw_range.clone()];
            if let Some(header) = received.first_chunk::<HEADER_LENGTH>() {
                let length = if self.has_long_header {
                    u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize
                } else {
                    u16::from_be_bytes([header[0], header[1]]).into()
                };
                if length < HEADER_LENGTH || length > TDU as usize {
                    return protocol_error("invalid length of a packet");
                }
                if received.len() >= length {
                    let start = self.raw_range.start;
                    let packet_type = header[4];
                    self.raw_range.start += length;
                    return Ok(Some((packet_type, start..start + length)));
                }
            }
            if !self.fill_raw()? {
                return Ok(None);
            }
        }
    }

    fn wait_for_packet(&mut self) -> ReadResult<(u8, Range<usize>)> {
        loop {
            if let Some(packet) = self.next_packet()? {
                return Ok(packet);
            }
            self.interrupt_after_deadline()?;
        }
    }

    fn is_reset(&self, packet: &Range<usize>) -> bool {
        self.raw[packet.clone()].get(8..11) == Some(&[1, 0, MARKER_RESET])
    }

    /// Appends payload of the next packet.
    fn receive(&mut self) -> ReadResult<()> {
        let (packet_type, packet) = self.wait_for_packet()?;
        match packet_type {
            PACKET_DATA => {
                let payload = packet.start + HEADER_LENGTH + DATA_FLAGS_LENGTH;
                self.data
                    .extend_from_slice(self.raw.get(payload..packet.end).unwrap_or_default());
                Ok(())
            }
            PACKET_MARKER => {
                let mut is_reset = self.is_reset(&packet);
                self.send_marker(MARKER_RESET)?;
                while !is_reset {
                    let (packet_type, packet) = self.wait_for_packet()?;
                    is_reset = packet_type == PACKET_MARKER && self.is_reset(&packet);
                }
                self.data.clear();
                self.position = 0;
                Err(ReadError::Break)
            }
            PACKET_CONTROL => Ok(()),
            other => protocol_error(&format!("unexpected packet {other}")),
        }
    }

    /// Detects a connection closed by the server.
    pub fn check_alive(&mut self) -> ReadResult<()> {
        if self.raw_range.is_empty() {
            self.stream
                .set_read_timeout(Some(Duration::from_millis(1)))?;
            self.fill_raw()?;
            self.stream.set_read_timeout(None)?;
        }
        Ok(())
    }

    /// Everything before the current position can be forgotten.
    pub fn start_message(&mut self) {
        if self.position == self.data.len() {
            self.data.clear();
            self.position = 0;
        } else if self.position > COMPACT_SIZE {
            self.data.drain(..self.position);
            self.position = 0;
        }
    }

    /// Next bytes of the message, they are valid until the next `start_message`.
    fn take(&mut self, length: usize) -> ReadResult<Range<usize>> {
        while self.data.len() - self.position < length {
            self.receive()?;
        }
        let start = self.position;
        self.position += length;
        Ok(start..self.position)
    }

    pub fn raw(&mut self, length: usize) -> ReadResult<&[u8]> {
        let range = self.take(length)?;
        Ok(&self.data[range])
    }

    pub fn skip(&mut self, length: usize) -> ReadResult<()> {
        self.take(length).map(drop)
    }

    pub fn u8(&mut self) -> ReadResult<u8> {
        Ok(self.raw(1)?[0])
    }

    fn array<const N: usize>(&mut self) -> ReadResult<[u8; N]> {
        let bytes = self.raw(N)?;
        Ok(bytes.first_chunk().copied().unwrap_or([0; N]))
    }

    pub fn u16_be(&mut self) -> ReadResult<u16> {
        self.array().map(u16::from_be_bytes)
    }

    pub fn u16_le(&mut self) -> ReadResult<u16> {
        self.array().map(u16::from_le_bytes)
    }

    /// Integer with a variable length, any size
    pub fn int(&mut self) -> ReadResult<i64> {
        let size = self.u8()?;
        let length = usize::from(size & 0x7f);
        if length > 8 {
            return protocol_error("invalid integer");
        }
        let value = self
            .raw(length)?
            .iter()
            .fold(0u64, |value, byte| value << 8 | u64::from(*byte)) as i64;
        Ok(if size & 0x80 == 0 {
            value
        } else {
            value.wrapping_neg()
        })
    }

    pub fn unsigned(&mut self) -> ReadResult<u64> {
        self.int().map(|x| x as u64)
    }

    pub fn length(&mut self) -> ReadResult<usize> {
        match usize::try_from(self.int()?) {
            Ok(value) if value <= u32::MAX as usize => Ok(value),
            _ => protocol_error("invalid length"),
        }
    }

    pub fn skip_ints(&mut self, count: usize) -> ReadResult<()> {
        for _ in 0..count {
            self.int()?;
        }
        Ok(())
    }

    /// Value with its length, None is used for empty values and NULL.
    pub fn bytes(&mut self) -> ReadResult<Option<&[u8]>> {
        match self.u8()? {
            0 | NULL_LENGTH => Ok(None),
            LONG_LENGTH => {
                self.joined.clear();
                loop {
                    let length = self.length()?;
                    if length == 0 {
                        return Ok(Some(&self.joined));
                    }
                    let range = self.take(length)?;
                    self.joined.extend_from_slice(&self.data[range]);
                }
            }
            length => self.raw(length.into()).map(Some),
        }
    }

    pub fn text(&mut self) -> ReadResult<String> {
        let bytes = self.bytes()?.unwrap_or_default();
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Value stored after its length, the length is there twice.
    pub fn sized_bytes(&mut self) -> ReadResult<Option<&[u8]>> {
        match self.length()? {
            0 => Ok(None),
            _ => self.bytes(),
        }
    }

    pub fn sized_text(&mut self) -> ReadResult<String> {
        let bytes = self.sized_bytes()?.unwrap_or_default();
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers() {
        let mut writer = Writer::default();
        for value in [0, 5, 256, 70_000] {
            writer.ub4(value);
        }
        assert_eq!(writer.data, [0, 1, 5, 2, 1, 0, 4, 0, 1, 0x11, 0x70]);
    }

    #[test]
    fn long_values() {
        let mut writer = Writer::default();
        writer.bytes(&[7; 252]);
        assert_eq!(writer.data.len(), 253);
        writer.data.clear();
        writer.bytes(&[7; 253]);
        assert_eq!(writer.data[..4], [254, 1, 253, 7]);
        assert_eq!(writer.data.len(), 1 + 2 + 253 + 1);
    }

    #[test]
    fn connect_packets() {
        let packet = connect_packet(&[b'x'; 10]);
        assert_eq!(packet.len(), 84);
        assert_eq!(packet[..5], [0, 84, 0, 0, 1]);
        let packet = connect_packet(&[b'x'; 300]);
        assert_eq!(packet[..2], [0, 74]);
        assert_eq!(packet[74..79], [1, 54, 0, 0, 6]);
        assert_eq!(packet.len(), 74 + 310);
    }
}
