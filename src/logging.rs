use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::Local;

use crate::paths::{ensure_dir, logs_dir};

static LOG_TX: OnceLock<SyncSender<LogMsg>> = OnceLock::new();
static STDERR_TTY: AtomicBool = AtomicBool::new(false);

enum LogMsg {
    Line(String),
    Flush,
}

pub fn init() -> Result<()> {
    let dir = logs_dir();
    ensure_dir(&dir)?;
    prune_old_logs(&dir)?;
    let path = dir.join(format!("devicit-{}.log", Local::now().format("%Y%m%d")));
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    let is_tty = unsafe { libc::isatty(libc::STDERR_FILENO) != 0 };
    STDERR_TTY.store(is_tty, Ordering::Relaxed);

    let (tx, rx) = mpsc::sync_channel::<LogMsg>(512);
    let _ = LOG_TX.set(tx);

    thread::Builder::new()
        .name("devicit-log".into())
        .spawn(move || {
            let mut writer = BufWriter::with_capacity(32 * 1024, file);
            let mut dirty = false;
            loop {
                let wait = if dirty {
                    Duration::from_millis(250)
                } else {
                    Duration::from_secs(60)
                };
                match rx.recv_timeout(wait) {
                    Ok(LogMsg::Line(line)) => {
                        let _ = writer.write_all(line.as_bytes());
                        dirty = true;
                        while let Ok(msg) = rx.try_recv() {
                            match msg {
                                LogMsg::Line(more) => {
                                    let _ = writer.write_all(more.as_bytes());
                                }
                                LogMsg::Flush => {
                                    let _ = writer.flush();
                                    dirty = false;
                                }
                            }
                        }
                    }
                    Ok(LogMsg::Flush) => {
                        let _ = writer.flush();
                        dirty = false;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if dirty {
                            let _ = writer.flush();
                            dirty = false;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        let _ = writer.flush();
                        break;
                    }
                }
            }
        })
        .ok();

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
        if STDERR_TTY.load(Ordering::Relaxed) {
            eprint!("{line}");
        }
        if let Some(tx) = LOG_TX.get() {
            let _ = tx.try_send(LogMsg::Line(line));
        }
    }

    fn flush(&self) {
        if let Some(tx) = LOG_TX.get() {
            let _ = tx.try_send(LogMsg::Flush);
        }
    }
}
