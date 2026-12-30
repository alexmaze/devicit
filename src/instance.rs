use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use anyhow::Result;

use crate::paths::{ensure_dir, instance_lock_path, instance_sock_path, support_dir};

pub enum InstanceRole {
    Primary { activate_rx: Receiver<()> },
    Secondary,
}

pub fn claim() -> Result<InstanceRole> {
    ensure_dir(&support_dir())?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .mode(0o644)
        .open(instance_lock_path())?;
    let fd = lock.as_raw_fd();
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        if let Ok(mut stream) = UnixStream::connect(instance_sock_path()) {
            let _ = stream.write_all(b"activate");
        }
        return Ok(InstanceRole::Secondary);
    }
    // Keep lock file open for process lifetime.
    std::mem::forget(lock);
    let sock = instance_sock_path();
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut buf = [0u8; 16];
            let mut stream = stream;
            let _ = stream.read(&mut buf);
            let _ = tx.send(());
        }
    });
    Ok(InstanceRole::Primary { activate_rx: rx })
}
