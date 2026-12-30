use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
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
