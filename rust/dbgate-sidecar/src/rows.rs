//! Conversion of rows to JSON, shared by drivers.

use std::collections::HashSet;
use std::io::Write;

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

/// The same format as JSON.stringify.
pub fn write_js_number(out: &mut Vec<u8>, value: f64) {
    if !value.is_finite() {
        out.extend_from_slice(b"null");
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
