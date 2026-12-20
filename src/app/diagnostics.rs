//! Local, bounded diagnostics for correlating LBX timer decisions with Hubstaff.

use chrono::{SecondsFormat, Utc};
use lbx_timer::sync_diagnostics::append_path_suffix;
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
        let previous = append_path_suffix(&path, "hubstaff.log.1");
        let path = append_path_suffix(&path, "hubstaff.log");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hubstaff_paths_append_log_suffixes_to_database_names() {
        let diagnostics = Diagnostics::beside_database(PathBuf::from("timer.archive.db"));
        assert_eq!(
            diagnostics.path,
            PathBuf::from("timer.archive.db.hubstaff.log")
        );
        assert_eq!(
            diagnostics.previous,
            PathBuf::from("timer.archive.db.hubstaff.log.1")
        );
    }

    #[cfg(unix)]
    #[test]
    fn hubstaff_paths_preserve_non_utf8_database_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let database = PathBuf::from(OsString::from_vec(b"timer-\xff.db".to_vec()));
        let diagnostics = Diagnostics::beside_database(database);
        assert_eq!(
            diagnostics.path.as_os_str().as_bytes(),
            b"timer-\xff.db.hubstaff.log"
        );
        assert_eq!(
            diagnostics.previous.as_os_str().as_bytes(),
            b"timer-\xff.db.hubstaff.log.1"
        );
    }
}
