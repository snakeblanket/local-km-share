//! The log file of the service and its engine: they have no stderr, and before the GUI is
//! connected nowhere else to say what went wrong.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

/// A log file of at most `cap` bytes, with one older one (`.log.old`) beside it.
pub struct LogFile {
    path: PathBuf,
    cap: u64,
    file: Option<File>,
    size: u64,
}

impl LogFile {
    pub fn open(path: PathBuf, cap: u64) -> io::Result<LogFile> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(LogFile { path, cap, file: Some(file), size })
    }

    fn rotate(&mut self) {
        self.file = None;
        // If this fails, the file is emptied instead: the cap holds either way.
        let _ = fs::rename(&self.path, self.path.with_extension("log.old"));
        self.file = File::create(&self.path).ok();
        self.size = 0;
    }
}

impl Write for LogFile {
    /// Takes a whole record; nothing that goes wrong is worth telling the logger.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.size > 0 && self.size + buf.len() as u64 > self.cap {
            self.rotate();
        }
        if let Some(file) = &mut self.file {
            if file.write_all(buf).is_ok() {
                self.size += buf.len() as u64;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes everything to the first, when there is one, and to the second.
pub struct Tee<A, B>(pub Option<A>, pub B);

impl<A: Write, B: Write> Write for Tee<A, B> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(first) = &mut self.0 {
            let _ = first.write_all(buf);
        }
        self.1.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lkvm-logfile-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn appends_and_keeps_one_older_file_within_the_cap() {
        let path = dir("cap").join("a.log");
        let mut log = LogFile::open(path.clone(), 10).unwrap();
        log.write_all(b"one\n").unwrap();
        drop(log);
        // A restart goes on where the file ended.
        let mut log = LogFile::open(path.clone(), 10).unwrap();
        log.write_all(b"two\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        log.write_all(b"three\n").unwrap();
        log.write_all(b"four\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "four\n");
        assert_eq!(fs::read_to_string(path.with_extension("log.old")).unwrap(), "three\n");
    }

    #[test]
    fn a_tee_writes_both_even_without_a_file() {
        let path = dir("tee").join("a.log");
        let mut got = Vec::new();
        Tee(Some(LogFile::open(path.clone(), 100).unwrap()), &mut got).write_all(b"x\n").unwrap();
        Tee(None::<LogFile>, &mut got).write_all(b"y\n").unwrap();
        assert_eq!(got, b"x\ny\n");
        assert_eq!(fs::read_to_string(path).unwrap(), "x\n");
    }

    #[test]
    fn an_unopenable_file_is_an_error_to_carry_on_from() {
        assert!(LogFile::open(dir("no").join("missing").join("a.log"), 100).is_err());
    }
}
