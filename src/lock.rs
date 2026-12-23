use gravpath::{Error, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};

pub struct InstanceLock {
    _file: File,
}

fn open_lock_file() -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(std::env::temp_dir().join("gravpath.lock"))
        .map_err(Error::Io)
}

fn read_holder(file: &mut File) -> String {
    let mut info = String::new();
    let _ = file.seek(SeekFrom::Start(0));
    let _ = file.read_to_string(&mut info);
    let trimmed = info.trim();
    if trimmed.is_empty() {
        "another instance".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Exclusive lock for `gravpath start` — blocks any other `start` or `run`.
pub fn acquire_exclusive(mode: &str) -> Result<InstanceLock> {
    let mut file = open_lock_file()?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = writeln!(file, "mode={mode} pid={}", std::process::id());
            let _ = file.flush();
            Ok(InstanceLock { _file: file })
        }
        Err(TryLockError::WouldBlock) => Err(Error::InvalidRequest(format!(
            "gravpath is already running ({})",
            read_holder(&mut file)
        ))),
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

/// Shared lock for `gravpath run` — blocked while `gravpath start` holds the lock.
pub fn acquire_shared() -> Result<InstanceLock> {
    let mut file = open_lock_file()?;
    match file.try_lock_shared() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(Error::InvalidRequest(format!(
            "cannot run while gravpath server is active ({})",
            read_holder(&mut file)
        ))),
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}
