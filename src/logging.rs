use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::Local;

use crate::paths::{ensure_dir, logs_dir};

static LOG_FILE: Mutex<Option<fs::File>> = Mutex::new(None);

pub fn init() -> Result<()> {
    let dir = logs_dir();
    ensure_dir(&dir)?;
    prune_old_logs(&dir)?;
    let path = dir.join(format!("devicit-{}.log", Local::now().format("%Y%m%d")));
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    *LOG_FILE.lock().unwrap() = Some(file);
    log::set_logger(&FileLogger).ok();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("devicit started");
    Ok(())
}

fn prune_old_logs(dir: &std::path::Path) -> Result<()> {
    let cutoff = SystemTime::now() - Duration::from_secs(7 * 24 * 3600);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("log") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if modified < cutoff {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }
    }
    Ok(())
}

struct FileLogger;

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {:<5} {}\n",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.level(),
            record.args()
        );
        if let Ok(mut guard) = LOG_FILE.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.write_all(line.as_bytes());
            }
        }
        eprint!("{line}");
    }

    fn flush(&self) {
        if let Ok(mut guard) = LOG_FILE.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.flush();
            }
        }
    }
}
