//! **One helper per computer.** `farlink-host run` takes [`HelperLock`] (a
//! file next to `host.json`) before it connects to the relay. A second copy,
//! started by hand, from a remote shell or left behind by a service, finds it
//! taken and stops instead of connecting with the same computer id: two copies
//! push each other off the relay, and the computer looks offline.
//!
//! The lock belongs to the open file, so the system lets go of it when the
//! process ends, however it ends (crash, kill, update): no stale lock to clean
//! up. Linux: `flock`. Windows: the file opened for writing without sharing
//! writes; others can still read the process id in it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Held for as long as this helper runs.
pub struct HelperLock {
    _file: File,
}

/// Where the lock of the helper whose settings are at `cfg_path` lives.
pub fn lock_path(cfg_path: &Path) -> PathBuf {
    cfg_path.with_file_name("host.lock")
}

impl HelperLock {
    /// `Ok(None)` when another helper holds it.
    pub fn take(path: &Path) -> std::io::Result<Option<HelperLock>> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let Some(mut file) = open_locked(path)? else {
            return Ok(None);
        };
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        write!(file, "{}", std::process::id())?;
        file.flush()?;
        Ok(Some(HelperLock { _file: file }))
    }

    /// Process id of the helper holding the lock, as it wrote it.
    pub fn holder(path: &Path) -> Option<u32> {
        let mut text = String::new();
        std::fs::File::open(path)
            .ok()?
            .read_to_string(&mut text)
            .ok()?;
        text.trim().parse().ok()
    }
}

#[cfg(unix)]
fn open_locked(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(e)
    }
}

#[cfg(windows)]
fn open_locked(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder_at_a_time_and_released_when_dropped() {
        let dir = std::env::temp_dir().join(format!("farlink-lock-{}", std::process::id()));
        let path = lock_path(&dir.join("host.json"));
        let first = HelperLock::take(&path).unwrap().expect("free at first");
        assert_eq!(HelperLock::holder(&path), Some(std::process::id()));
        assert!(
            HelperLock::take(&path).unwrap().is_none(),
            "a second copy must not get it"
        );
        drop(first);
        let again = HelperLock::take(&path).unwrap();
        assert!(again.is_some(), "free again once the holder is gone");
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
