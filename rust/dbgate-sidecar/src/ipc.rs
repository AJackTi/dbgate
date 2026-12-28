//! Messages for the parent process, one JSON document per line on stdout.

use std::io::{self, Write};
use std::sync::Mutex;

use serde_json::{json, Value};

static OUTPUT: Mutex<()> = Mutex::new(());

fn write_line(line: &[u8]) {
    let _guard = OUTPUT.lock().unwrap();
    let mut stdout = io::stdout().lock();
    if stdout.write_all(line).and_then(|_| stdout.flush()).is_err() {
        // parent died
        std::process::exit(1);
    }
}

pub fn send(message: Value) {
    let mut line = serde_json::to_vec(&message).expect("writing to memory");
    line.push(b'\n');
    write_line(&line);
}

/// Sends message, which already is a JSON text without line breaks.
pub fn send_raw(mut message: Vec<u8>) {
    debug_assert!(!message.contains(&b'\n'));
    message.push(b'\n');
    write_line(&message);
}

pub fn log(level: &str, message: &str) {
    send(json!({ "msgtype": "sidecarLog", "level": level, "message": message }));
}

pub fn send_response(msgid: &Value, mut response: Value) {
    response["msgtype"] = json!("response");
    response["msgid"] = msgid.clone();
    send(response);
}
