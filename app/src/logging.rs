//! Ограниченный JSONL-журнал. Записываем только явно выбранные диагностические поля.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
static WRITER: OnceLock<Mutex<LogWriter>> = OnceLock::new();
static SESSION: AtomicU64 = AtomicU64::new(1);

pub fn new_session() -> u64 {
    SESSION.fetch_add(1, Ordering::Relaxed)
}

pub fn init(directory: PathBuf) -> io::Result<()> {
    let writer = LogWriter::open(directory, MAX_BYTES)?;
    WRITER
        .set(Mutex::new(writer))
        .map_err(|_| io::Error::other("журнал уже открыт"))
}

pub fn directory() -> Option<PathBuf> {
    WRITER
        .get()?
        .lock()
        .ok()
        .map(|writer| writer.directory.clone())
}

pub fn event(session: u64, name: &str, fields: Value) {
    let Some(writer) = WRITER.get() else { return };
    let record = json!({
        "time_unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
        "pid": std::process::id(),
        "session": session,
        "event": name,
        "fields": fields,
    });
    if let Ok(mut writer) = writer.lock() {
        if let Err(error) = writer.append(&record) {
            eprintln!("не удалось записать журнал: {error}");
        }
    }
}

struct LogWriter {
    directory: PathBuf,
    file: Option<File>,
    length: u64,
    limit: u64,
}

impl LogWriter {
    fn open(directory: PathBuf, limit: u64) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        let file = Self::open_file(&directory)?;
        let length = file.metadata()?.len();
        Ok(Self {
            directory,
            file: Some(file),
            length,
            limit,
        })
    }

    fn open_file(directory: &Path) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("bmcview.log"))
    }

    fn append(&mut self, record: &Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(record)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "запись превышает лимит журнала",
            ));
        }
        if self.length > 0 && self.length + bytes.len() as u64 > self.limit {
            self.file.take(); // Windows не позволяет переименовать открытый файл.
            let previous = self.directory.join("bmcview.previous.log");
            match fs::remove_file(&previous) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            fs::rename(self.directory.join("bmcview.log"), previous)?;
            self.length = 0;
        }
        if self.file.is_none() {
            self.file = Some(Self::open_file(&self.directory)?);
        }
        let file = self.file.as_mut().expect("файл открыт выше");
        file.write_all(&bytes)?;
        file.flush()?;
        self.length += bytes.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_complete_json_lines() {
        let directory = std::env::temp_dir().join(format!(
            "bmcview-log-test-{}-{}",
            std::process::id(),
            new_session()
        ));
        let mut writer = LogWriter::open(directory.clone(), 80).unwrap();
        let record = json!({"event": "video_status", "decoded": 0});
        for _ in 0..10 {
            writer.append(&record).unwrap();
        }
        drop(writer);
        for name in ["bmcview.log", "bmcview.previous.log"] {
            let contents = fs::read_to_string(directory.join(name)).unwrap();
            assert!(contents.len() <= 80);
            for line in contents.lines() {
                assert_eq!(serde_json::from_str::<Value>(line).unwrap(), record);
            }
        }
        fs::remove_dir_all(directory).unwrap();
    }
}
