//! Port of QueryStreamTableWriter: result of a session query stored in a JSONL file.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::ipc;

/// Limits how often is frontend notified about new rows, when they are coming continuously.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);

pub struct JslWriter {
    jslid: String,
    file_name: PathBuf,
    file: BufWriter<File>,
    row_count: u64,
    change_index: u64,
    started: Instant,
    last_publish: Option<Instant>,
    has_unpublished_rows: bool,
}

impl JslWriter {
    pub fn create(directory: &Path, jslid: String, header: &Value) -> io::Result<JslWriter> {
        let file_name = directory.join(format!("{jslid}.jsonl"));
        let mut file = BufWriter::with_capacity(256 * 1024, File::create(&file_name)?);
        serde_json::to_writer(&mut file, header)?;
        file.write_all(b"\n")?;
        // file can be read as soon as parent process knows about it
        file.flush()?;
        let mut res = JslWriter {
            jslid,
            file_name,
            file,
            row_count: 0,
            change_index: 1,
            started: Instant::now(),
            last_publish: None,
            has_unpublished_rows: false,
        };
        res.write_stats(false, false)?;
        Ok(res)
    }

    pub fn row_count(&self) -> u64 {
        self.row_count
    }

    /// `line` is a JSON text of the row, including the line break.
    pub fn write_row(&mut self, line: &[u8]) -> io::Result<()> {
        self.file.write_all(line)?;
        self.row_count += 1;
        self.has_unpublished_rows = true;
        // clock is not read for each row
        if self.row_count % 64 == 1
            && self
                .last_publish
                .is_none_or(|x| x.elapsed() >= PUBLISH_INTERVAL)
        {
            self.publish()?;
        }
        Ok(())
    }

    pub fn publish(&mut self) -> io::Result<()> {
        if !self.has_unpublished_rows {
            return Ok(());
        }
        self.has_unpublished_rows = false;
        self.last_publish = Some(Instant::now());
        self.file.flush()?;
        self.write_stats(false, true)
    }

    fn write_stats(&mut self, is_finished: bool, emit_event: bool) -> io::Result<()> {
        let mut stats = json!({
            "rowCount": self.row_count,
            "changeIndex": self.change_index,
            "isFinished": is_finished,
            "jslid": self.jslid,
        });
        let mut stats_file = self.file_name.clone().into_os_string();
        stats_file.push(".stats");
        fs::write(stats_file, stats.to_string())?;
        self.change_index += 1;
        if emit_event {
            stats["msgtype"] = json!("stats");
            ipc::send(stats);
        }
        Ok(())
    }

    pub fn close(mut self) -> io::Result<()> {
        self.file.flush()?;
        self.write_stats(true, true)?;
        ipc::send(json!({
            "msgtype": "endrecordset",
            "jslid": self.jslid,
            "rowCount": self.row_count,
            "durationMs": self.started.elapsed().as_millis() as u64,
        }));
        Ok(())
    }
}
