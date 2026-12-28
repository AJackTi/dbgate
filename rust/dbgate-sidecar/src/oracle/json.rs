//! Decoding of binary JSON (OSON) and vectors, port of oson.js and vector.js from node-oracledb.

use std::collections::HashMap;

use chrono::NaiveDateTime;

use super::rows::*;
use crate::rows::{write_binary, write_js_number, write_json_string};

/// Oracle allows 1024 levels.
const MAX_DEPTH: usize = 1100;

const FLAG_RELATIVE_OFFSETS: u16 = 0x01;
const FLAG_LONG_NAME_COUNT: u16 = 0x08;
const FLAG_SCALAR: u16 = 0x10;
const FLAG_SHORT_NAME_COUNT: u16 = 0x0400;
const FLAG_LONG_NAME_SEGMENT: u16 = 0x0800;
const FLAG_LONG_TREE: u16 = 0x1000;
const SECONDARY_FLAG_SHORT_NAME_SEGMENT: u16 = 0x0100;

const VECTOR_FLAG_NORM: u16 = 0x02;
const VECTOR_FLAG_SPARSE: u16 = 0x20;

type Decoded<T> = Result<T, String>;

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, length: usize) -> Decoded<&'a [u8]> {
        let bytes = self
            .data
            .get(self.position..)
            .and_then(|x| x.get(..length))
            .ok_or_else(invalid_value)?;
        self.position += length;
        Ok(bytes)
    }

    fn unsigned(&mut self, size: usize) -> Decoded<usize> {
        let bytes = self.bytes(size)?;
        Ok(bytes.iter().fold(0, |x, byte| x << 8 | usize::from(*byte)))
    }

    fn flags(&mut self) -> Decoded<u16> {
        self.bytes(2).map(|x| u16::from_be_bytes([x[0], x[1]]))
    }
}

struct Decoder<'a> {
    reader: Reader<'a>,
    names: Vec<String>,
    name_id_size: usize,
    has_relative_offsets: bool,
    tree_start: usize,
}

/// Writes a value of the JSON type. Dates and binary data are converted only when they are not nested.
pub fn write_json_value(out: &mut Vec<u8>, raw: &[u8]) -> Decoded<()> {
    let mut reader = Reader {
        data: raw,
        position: 0,
    };
    if reader.bytes(3)? != [0xff, b'J', b'Z'] {
        return Err(invalid_value());
    }
    let version = reader.unsigned(1)?;
    if version != 1 && version != 3 {
        return Err(format!("NJS-126: OSON version {version} is not supported"));
    }
    let flags = reader.flags()?;
    let has = |mask: u16| flags & mask != 0;
    let tree_size = if has(FLAG_LONG_TREE) { 4 } else { 2 };
    let mut names = vec![];
    let mut name_id_size = 1;
    if has(FLAG_SCALAR) {
        reader.bytes(tree_size)?;
    } else {
        if has(FLAG_LONG_NAME_COUNT) {
            name_id_size = 4;
        } else if has(FLAG_SHORT_NAME_COUNT) {
            name_id_size = 2;
        }
        let short_count = reader.unsigned(name_id_size)?;
        let short_offset_size = if has(FLAG_LONG_NAME_SEGMENT) { 4 } else { 2 };
        let short_segment_size = reader.unsigned(short_offset_size)?;
        let mut long_offset_size = 4;
        let mut long_count = 0;
        let mut long_segment_size = 0;
        if version == 3 {
            if reader.flags()? & SECONDARY_FLAG_SHORT_NAME_SEGMENT != 0 {
                long_offset_size = 2;
            }
            long_count = reader.unsigned(4)?;
            long_segment_size = reader.unsigned(4)?;
        }
        // size of the tree and count of tiny nodes
        reader.bytes(tree_size + 2)?;
        if short_count > 0 {
            let sizes = (short_offset_size, 1);
            read_names(
                &mut reader,
                &mut names,
                short_count,
                sizes,
                short_segment_size,
            )?;
        }
        if long_count > 0 {
            let sizes = (long_offset_size, 2);
            read_names(
                &mut reader,
                &mut names,
                long_count,
                sizes,
                long_segment_size,
            )?;
        }
    }
    let mut decoder = Decoder {
        tree_start: reader.position,
        reader,
        names,
        name_id_size,
        has_relative_offsets: has(FLAG_RELATIVE_OFFSETS),
    };
    decoder.write_node(out, 0)
}

/// Sizes are of an offset and of a name length.
fn read_names(
    reader: &mut Reader,
    names: &mut Vec<String>,
    count: usize,
    (offset_size, length_size): (usize, usize),
    segment_size: usize,
) -> Decoded<()> {
    // hashes
    reader.bytes(count.checked_mul(length_size).ok_or_else(invalid_value)?)?;
    let offsets = reader.bytes(count.checked_mul(offset_size).ok_or_else(invalid_value)?)?;
    let segment = reader.bytes(segment_size)?;
    for offset in offsets.chunks(offset_size) {
        let mut name = Reader {
            data: segment,
            position: offset.iter().fold(0, |x, byte| x << 8 | usize::from(*byte)),
        };
        let length = name.unsigned(length_size)?;
        names.push(String::from_utf8_lossy(name.bytes(length)?).into_owned());
    }
    Ok(())
}

/// These properties are always before others in JS.
fn array_index(name: &str) -> Option<u32> {
    let index: u32 = name.parse().ok()?;
    (index != u32::MAX && index.to_string() == name).then_some(index)
}

fn write_nested_time(out: &mut Vec<u8>, time: NaiveDateTime) {
    let time = local_to_utc(time).format("\"%Y-%m-%dT%H:%M:%S%.3fZ\"");
    out.extend_from_slice(time.to_string().as_bytes());
}

fn write_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for byte in bytes {
        out.extend_from_slice(format!("{byte:02x}").as_bytes());
    }
    out.push(b'"');
}

/// JSON of Buffer
fn write_buffer(out: &mut Vec<u8>, bytes: &[u8]) {
    let items: Vec<String> = bytes.iter().map(u8::to_string).collect();
    let text = format!("{{\"type\":\"Buffer\",\"data\":[{}]}}", items.join(","));
    out.extend_from_slice(text.as_bytes());
}

impl Decoder<'_> {
    fn child_count(&mut self, node_type: u8) -> Decoded<Option<usize>> {
        Ok(match node_type & 0x18 {
            0 => Some(self.reader.unsigned(1)?),
            0x08 => Some(self.reader.unsigned(2)?),
            0x10 => Some(self.reader.unsigned(4)?),
            // the same names as in another object
            _ => None,
        })
    }

    fn write_container(&mut self, out: &mut Vec<u8>, node_type: u8, depth: usize) -> Decoded<()> {
        if depth > MAX_DEPTH {
            return Err(invalid_value());
        }
        let start = self.reader.position - self.tree_start - 1;
        let offset_size = if node_type & 0x20 != 0 { 4 } else { 2 };
        let is_object = node_type & 0x40 == 0;
        let mut count = self.child_count(node_type)?;
        let mut offsets = self.reader.position;
        let mut name_ids = offsets;
        if count.is_none() {
            let shared = self.reader.unsigned(offset_size)?;
            offsets = self.reader.position;
            self.reader.position = self.tree_start + shared;
            let shared_type = self.reader.unsigned(1)? as u8;
            count = self.child_count(shared_type)?;
            name_ids = self.reader.position;
        } else if is_object {
            offsets += self.name_id_size * count.unwrap_or(0);
        }
        let count = count.ok_or_else(invalid_value)?;
        if count > self.reader.data.len() {
            return Err(invalid_value());
        }

        out.push(if is_object { b'{' } else { b'[' });
        let mut items: Vec<(usize, Vec<u8>)> = vec![];
        for index in 0..count {
            self.reader.position = offsets + index * offset_size;
            let mut offset = self.reader.unsigned(offset_size)?;
            if self.has_relative_offsets {
                offset += start;
            }
            let position = self.tree_start + offset;
            if !is_object {
                if index > 0 {
                    out.push(b',');
                }
                self.reader.position = position;
                self.write_node(out, depth + 1)?;
                continue;
            }
            self.reader.position = name_ids + index * self.name_id_size;
            let name_id = self.reader.unsigned(self.name_id_size)?;
            let name_index = name_id.checked_sub(1).ok_or_else(invalid_value)?;
            self.reader.position = position;
            let mut value = vec![];
            self.write_node(&mut value, depth + 1)?;
            items.push((name_index, value));
        }
        if is_object {
            self.write_properties(out, items)?;
        }
        out.push(if is_object { b'}' } else { b']' });
        Ok(())
    }

    fn write_properties(&self, out: &mut Vec<u8>, items: Vec<(usize, Vec<u8>)>) -> Decoded<()> {
        let mut positions = HashMap::new();
        let mut properties: Vec<(&str, Vec<u8>)> = vec![];
        for (name_index, value) in items {
            let name = self.names.get(name_index).ok_or_else(invalid_value)?;
            // it changes only the prototype in JS
            if name == "__proto__" {
                continue;
            }
            let position = *positions.entry(name).or_insert(properties.len());
            match properties.get_mut(position) {
                Some(property) => property.1 = value,
                None => properties.push((name, value)),
            }
        }
        properties.sort_by_key(|x| array_index(x.0).map_or(u64::MAX, u64::from));
        for (index, (name, value)) in properties.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            write_json_string(out, name);
            out.push(b':');
            out.extend_from_slice(value);
        }
        Ok(())
    }

    fn write_node(&mut self, out: &mut Vec<u8>, depth: usize) -> Decoded<()> {
        let is_nested = depth > 0;
        let node_type = self.reader.unsigned(1)? as u8;
        let reader = &mut self.reader;
        let mut write_time = |time: NaiveDateTime| {
            if is_nested {
                write_nested_time(out, time);
            } else {
                write_local_time(out, time);
            }
        };
        match node_type {
            0x80.. => self.write_container(out, node_type, depth)?,
            0x30 => out.extend_from_slice(b"null"),
            0x31 => out.extend_from_slice(b"true"),
            0x32 => out.extend_from_slice(b"false"),
            0x33 | 0x37 | 0x38 => {
                let size = match node_type {
                    0x33 => 1,
                    0x37 => 2,
                    _ => 4,
                };
                let length = reader.unsigned(size)?;
                write_text(out, reader.bytes(length)?);
            }
            0x34 => {
                let length = reader.unsigned(1)?;
                if matches!(length, 0 | 255) {
                    // parseFloat(null)
                    out.extend_from_slice(b"null");
                } else {
                    write_number(out, reader.bytes(length)?)?;
                }
            }
            0x36 => write_js_number(out, binary_double(reader.bytes(8)?)?),
            0x7f => write_js_number(out, binary_float(reader.bytes(4)?)?.into()),
            0x3c | 0x7d => write_time(date_time(reader.bytes(7)?, true)?),
            0x39 => write_time(date_time(reader.bytes(11)?, true)?),
            0x7c => write_time(date_time(reader.bytes(13)?, true)?),
            0x3d => write_interval_ym(out, reader.bytes(5)?)?,
            0x3e => write_interval_ds(out, reader.bytes(11)?)?,
            0x7e => {
                let length = reader.unsigned(1)?;
                write_hex(out, reader.bytes(length)?);
            }
            0x3a | 0x3b => {
                let length = reader.unsigned(if node_type == 0x3a { 2 } else { 4 })?;
                let bytes = reader.bytes(length)?;
                if is_nested {
                    write_buffer(out, bytes);
                } else {
                    write_binary(out, bytes);
                }
            }
            0x7b if reader.unsigned(1)? == 1 => {
                let length = reader.unsigned(4)?;
                write_vector(out, reader.bytes(length)?)?;
            }
            0x20..=0x2f | 0x60..=0x6f => {
                let length = usize::from(node_type & 0x0f) + 1;
                write_number(out, reader.bytes(length)?)?;
            }
            0x40..=0x5f => {
                let length = usize::from(node_type & 0x0f);
                write_number(out, reader.bytes(length)?)?;
            }
            0..=0x1f => write_text(out, reader.bytes(node_type.into())?),
            other => {
                return Err(format!(
                    "NJS-078: unsupported data type {other} in JSON value"
                ))
            }
        }
        Ok(())
    }
}

fn write_typed_array(
    out: &mut Vec<u8>,
    count: usize,
    mut write_item: impl FnMut(&mut Vec<u8>) -> Decoded<()>,
) -> Decoded<()> {
    out.push(b'{');
    for index in 0..count {
        let separator = if index > 0 { "," } else { "" };
        out.extend_from_slice(format!("{separator}\"{index}\":").as_bytes());
        write_item(out)?;
    }
    out.push(b'}');
    Ok(())
}

/// Vectors are typed arrays in JS, JSON of them is an object.
pub fn write_vector(out: &mut Vec<u8>, raw: &[u8]) -> Decoded<()> {
    let mut reader = Reader {
        data: raw,
        position: 0,
    };
    if reader.unsigned(1)? != 0xdb {
        return Err(invalid_value());
    }
    let version = reader.unsigned(1)?;
    if version > 2 {
        return Err(format!(
            "NJS-145: VECTOR version {version} is not supported"
        ));
    }
    let flags = reader.flags()?;
    let format = reader.unsigned(1)?;
    let mut count = reader.unsigned(4)?;
    if format == 5 || flags & VECTOR_FLAG_NORM != 0 {
        reader.bytes(8)?;
    }
    let is_sparse = flags & VECTOR_FLAG_SPARSE != 0;
    if is_sparse {
        out.extend_from_slice(format!("{{\"numDimensions\":{count},\"indices\":").as_bytes());
        count = reader.unsigned(2)?;
        write_typed_array(out, count, |out| {
            let index = reader.unsigned(4)?;
            out.extend_from_slice(index.to_string().as_bytes());
            Ok(())
        })?;
        out.extend_from_slice(b",\"values\":");
    }
    if format == 5 {
        count /= 8;
    }
    write_typed_array(out, count, |out| {
        match format {
            2 => write_js_number(out, binary_float(reader.bytes(4)?)?.into()),
            3 => write_js_number(out, binary_double(reader.bytes(8)?)?),
            4 => write_js_number(out, (reader.unsigned(1)? as u8 as i8).into()),
            5 => write_js_number(out, reader.unsigned(1)? as f64),
            other => return Err(format!("NJS-144: VECTOR format {other} is not supported")),
        }
        Ok(())
    })?;
    if is_sparse {
        out.push(b'}');
    }
    Ok(())
}
