//! Local, bounded diagnostics for correlating LBX timer decisions with Hubstaff.

use chrono::{SecondsFormat, Utc};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

const MAX_LOG_BYTES: u64 = 1024 * 1024;

pub(super) struct Diagnostics {
    path: PathBuf,
    previous: PathBuf,
}

impl Diagnostics {
    pub(super) fn beside_database(path: PathBuf) -> Self {
        let previous = path.with_added_extension("hubstaff.log.1");
        let path = path.with_added_extension("hubstaff.log");
        Self { path, previous }
    }

    pub(super) fn record(&self, message: std::fmt::Arguments<'_>) -> io::Result<()> {
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let line = format!("{timestamp} pid={} {message}\n", std::process::id());
        match fs::metadata(&self.path) {
            Ok(metadata) if metadata.len() + line.len() as u64 > MAX_LOG_BYTES => {
                fs::rename(&self.path, &self.previous)?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(line.as_bytes())
    }
}
