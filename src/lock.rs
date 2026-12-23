use gravpath::{Error, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

pub struct InstanceLock {
    _file: File,
}

fn lock_path() -> PathBuf {
    if let Ok(custom) = std::env::var("GRAVPATH_LOCK")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    std::env::temp_dir().join("gravpath.lock")
}

fn open_lock_file() -> Result<File> {
    let path = lock_path();
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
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
        Err(TryLockError::WouldBlock) => {
            let holder = read_holder(&mut file);
            Err(Error::InvalidRequest(format!(
                "gravpath is already running ({holder})"
            )))
        }
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

/// Shared lock for `gravpath run` — blocked while `gravpath start` holds an exclusive lock.
pub fn acquire_shared() -> Result<InstanceLock> {
    let mut file = open_lock_file()?;
    match file.try_lock_shared() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(TryLockError::WouldBlock) => {
            let holder = read_holder(&mut file);
            Err(Error::InvalidRequest(format!(
                "cannot run while gravpath server is active ({holder})"
            )))
        }
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}
