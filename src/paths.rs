use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Local;
use directories::BaseDirs;

pub fn home_dir() -> PathBuf {
    BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn support_dir() -> PathBuf {
    home_dir().join("Library/Application Support/devicit")
}

pub fn logs_dir() -> PathBuf {
    home_dir().join("Library/Logs/devicit")
}

pub fn movies_dir() -> PathBuf {
    home_dir().join("Movies/devicit")
}

pub fn prefs_path() -> PathBuf {
    support_dir().join("prefs.json")
}

pub fn instance_lock_path() -> PathBuf {
    support_dir().join("instance.lock")
}

pub fn instance_sock_path() -> PathBuf {
    support_dir().join("instance.sock")
}

pub fn ensure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("无法创建目录 {}", path.display()))
}

pub fn sanitize_media_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() { "device".into() } else { s }
}

pub fn create_unique_media_file(
    dir: &Path,
    device_name: &str,
    ext: &str,
) -> Result<(PathBuf, File)> {
    ensure_dir(dir)?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let safe = sanitize_media_name(device_name);
    let mut n = 1u32;
    loop {
        let filename = if n == 1 {
            format!("{safe}-{stamp}.{ext}")
        } else {
            format!("{safe}-{stamp}-{n}.{ext}")
        };
        let path = dir.join(filename);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                n += 1;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("无法创建 {}", path.display()));
            }
        }
    }
}

pub fn server_bytes() -> &'static [u8] {
    include_bytes!("../assets/scrcpy-server-v5.2")
}

pub fn server_cache_path() -> PathBuf {
    support_dir().join("scrcpy-server-v5.2")
}

pub fn harmony_asset_dir() -> PathBuf {
    support_dir().join("hosscrcpy")
}

pub fn updates_dir() -> PathBuf {
    support_dir().join("updates")
}

pub fn updater_log_path() -> PathBuf {
    logs_dir().join("updater.log")
}
