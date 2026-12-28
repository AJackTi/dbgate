//! Conversion of rows to JSON, shared by drivers.

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

pub const MAX_SAFE_INTEGER: u64 = 9007199254740991;

pub fn write_json_string(out: &mut Vec<u8>, text: &str) {
    serde_json::to_writer(out, text).expect("writing to memory");
}

pub fn write_json(out: &mut Vec<u8>, value: &Value) {
    serde_json::to_writer(out, value).expect("writing to memory");
}

/// Messages and JSONL files are line based. Line breaks in valid JSON are only insignificant whitespace.
pub fn write_raw_json(out: &mut Vec<u8>, raw: &[u8]) {
    out.extend(
        raw.iter()
            .map(|c| if matches!(c, b'\n' | b'\r') { b' ' } else { *c }),
    );
}

static KEEP_JS_VALUES: AtomicBool = AtomicBool::new(false);

/// Prefix of an object which is not plain, eg. PostgresInterval
pub const OBJECT_MARK: u8 = b'P';

/// Prefix of a string, which was an instance of Date in JS
pub const DATE_MARK: u8 = b'D';

/// Values which don't exist in JSON, but they are needed when copying rows to other formats: infinite numbers, NaN,
/// objects with `OBJECT_MARK` and dates with `DATE_MARK`.
pub fn keep_js_values(value: bool) {
    KEEP_JS_VALUES.store(value, Ordering::Relaxed);
}

pub fn write_object_mark(out: &mut Vec<u8>) {
    if KEEP_JS_VALUES.load(Ordering::Relaxed) {
        out.push(OBJECT_MARK);
    }
}

pub fn write_date_mark(out: &mut Vec<u8>) {
    if KEEP_JS_VALUES.load(Ordering::Relaxed) {
        out.push(DATE_MARK);
    }
}

/// `text` is NaN, Infinity or -Infinity.
pub fn write_non_finite(out: &mut Vec<u8>, text: &str) {
    let is_kept = KEEP_JS_VALUES.load(Ordering::Relaxed);
    out.extend_from_slice(if is_kept { text } else { "null" }.as_bytes());
}

/// The same format as JSON.stringify.
pub fn write_js_number(out: &mut Vec<u8>, value: f64) {
    if value.is_nan() {
        write_non_finite(out, "NaN");
    } else if value.is_infinite() {
        write_non_finite(out, if value > 0.0 { "Infinity" } else { "-Infinity" });
    } else if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64 {
        write!(out, "{}", value as i64).expect("writing to memory");
    } else {
        out.extend_from_slice(ryu_js::Buffer::new().format_finite(value).as_bytes());
    }
}

pub fn write_binary(out: &mut Vec<u8>, bytes: &[u8]) {
    use base64::Engine;
    out.extend_from_slice(b"{\"$binary\":{\"base64\":\"");
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    out.extend_from_slice(encoded.as_bytes());
    out.extend_from_slice(b"\"}}");
}

/// Port of makeUniqueColumnNames, items are pairs of column name and table name.
pub fn make_unique_names(columns: &[(&str, &str)]) -> Vec<String> {
    let mut seen = HashSet::new();
    let conflicting: HashSet<&str> = columns
        .iter()
        .map(|x| x.0)
        .filter(|x| !seen.insert(*x))
        .collect();
    let mut used = HashSet::new();
    columns
        .iter()
        .map(|(column, table)| {
            let mut name = column.to_string();
            let with_table = format!("{table}_{column}");
            if conflicting.contains(column) && !table.is_empty() && !used.contains(&with_table) {
                name = with_table;
            } else if used.contains(&name) {
                let mut suffix = 2;
                while used.contains(&format!("{column}{suffix}")) {
                    suffix += 1;
                }
                name = format!("{column}{suffix}");
            }
            used.insert(name.clone());
            name
        })
        .collect()
}

/// Keys of JSON objects including separators, they are serialized only once.
pub fn json_keys(names: &[String]) -> Vec<Vec<u8>> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut key = if index > 0 { b",".to_vec() } else { vec![] };
            write_json_string(&mut key, name);
            key.push(b':');
            key
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names() {
        let names = |columns: &[(&str, &str)]| make_unique_names(columns).join(",");
        assert_eq!(
            names(&[("a", ""), ("a", ""), ("a2", ""), ("a", "")]),
            "a,a2,a22,a3"
        );
        assert_eq!(
            names(&[("id", "t"), ("id", "u"), ("x", "t"), ("id", "t")]),
            "t_id,u_id,x,id"
        );
    }

    #[test]
    fn js_numbers() {
        let format = |x: f64| {
            let mut out = vec![];
            write_js_number(&mut out, x);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(format(-0.0), "0");
        assert_eq!(format(1e21), "1e+21");
        assert_eq!(format(1.5e-7), "1.5e-7");
        assert_eq!(format(1e17), "100000000000000000");
    }
}
