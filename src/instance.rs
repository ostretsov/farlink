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

// ------------------------------------------------------------------ the app

/// **One desktop app per user.** The first `farlink` takes `app.lock` in the
/// app's settings folder and listens on a loopback port for later starts; a
/// second start finds the lock taken, asks the running app to show its
/// window (or to open the temporary link it was given) and exits. Not for
/// `--demo` / `--screenshot` (development, tests) or `farlink mcp`.
///
/// The lock file holds `pid port secret`; only the owner can read it (0600 /
/// the user's own AppData), and the running app answers only the secret.
pub struct AppLock {
    _file: File,
    listener: std::net::TcpListener,
    secret: String,
}

/// What a later start of the app asks the running one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRequest {
    /// Show the main window.
    Show,
    /// Show the main window and open this temporary link.
    Open(String),
    /// Close the app for good (the uninstaller is about to remove it).
    Quit,
}

/// Result of [`AppLock::take`].
pub enum AppStart {
    /// This is the only app: keep the lock while it runs.
    First(AppLock),
    /// Another app holds the lock (its process id, if it wrote one).
    Running(Option<u32>),
}

/// Where the app's lock lives in its settings folder.
pub fn app_lock_path(viewer_dir: &Path) -> PathBuf {
    viewer_dir.join("app.lock")
}

impl AppLock {
    pub fn take(path: &Path) -> std::io::Result<AppStart> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let Some(mut file) = open_locked(path)? else {
            return Ok(AppStart::Running(read_contact(path).map(|c| c.pid)));
        };
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let secret = crate::util::random_token(16);
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        write!(
            file,
            "{} {} {}",
            std::process::id(),
            listener.local_addr()?.port(),
            secret
        )?;
        file.flush()?;
        Ok(AppStart::First(AppLock {
            _file: file,
            listener,
            secret,
        }))
    }

    /// Like [`AppLock::take`], but waits up to `wait` for the lock to be let
    /// go (a restart after an update: the old app is still closing).
    pub fn take_waiting(path: &Path, wait: std::time::Duration) -> std::io::Result<AppStart> {
        let until = std::time::Instant::now() + wait;
        loop {
            match Self::take(path)? {
                AppStart::Running(_) if std::time::Instant::now() < until => {
                    std::thread::sleep(std::time::Duration::from_millis(200))
                }
                start => return Ok(start),
            }
        }
    }

    /// Answers later starts on a thread of its own: each request goes to the
    /// returned channel, then `wake` is called (repaints the app).
    pub fn serve(
        &self,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<std::sync::mpsc::Receiver<AppRequest>> {
        let listener = self.listener.try_clone()?;
        let secret = self.secret.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("farlink-app-lock".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    if let Some(req) = read_request(stream, &secret) {
                        if tx.send(req).is_err() {
                            return;
                        }
                        wake();
                    }
                }
            })?;
        Ok(rx)
    }

    /// From a second start: hands `req` to the app holding the lock at `path`.
    pub fn ask_running(path: &Path, req: &AppRequest) -> std::io::Result<()> {
        let c = read_contact(path)
            .ok_or_else(|| std::io::Error::other("the running app left no address"))?;
        #[cfg(windows)]
        allow_to_come_forward(c.pid);
        let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, c.port));
        let mut s = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(2))?;
        s.set_write_timeout(Some(std::time::Duration::from_secs(2)))?;
        let line = match req {
            AppRequest::Show => "show".to_string(),
            AppRequest::Open(link) => format!("open {}", link.replace(['\r', '\n'], "")),
            AppRequest::Quit => "quit".to_string(),
        };
        s.write_all(format!("{}\n{line}\n", c.secret).as_bytes())?;
        s.flush()
    }
}

struct Contact {
    pid: u32,
    port: u16,
    secret: String,
}

fn read_contact(path: &Path) -> Option<Contact> {
    let mut text = String::new();
    File::open(path).ok()?.read_to_string(&mut text).ok()?;
    parse_contact(&text)
}

fn parse_contact(text: &str) -> Option<Contact> {
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let port = parts.next()?.parse().ok()?;
    let secret = parts.next()?.to_string();
    Some(Contact { pid, port, secret })
}

/// One request: the secret on the first line, `show` / `open LINK` / `quit` on the
/// second. Anything else (or too slow, or too long) is ignored.
fn read_request(stream: std::net::TcpStream, secret: &str) -> Option<AppRequest> {
    use std::io::BufRead;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok()?;
    let mut r = std::io::BufReader::new(stream.take(4096));
    let mut first = String::new();
    r.read_line(&mut first).ok()?;
    if first.trim_end() != secret {
        return None;
    }
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    parse_request(line.trim_end())
}

fn parse_request(line: &str) -> Option<AppRequest> {
    match line.split_once(' ') {
        None if line == "show" => Some(AppRequest::Show),
        None if line == "quit" => Some(AppRequest::Quit),
        Some(("open", link)) if !link.trim().is_empty() => {
            Some(AppRequest::Open(link.trim().to_string()))
        }
        _ => None,
    }
}

/// Windows lets only the foreground program bring another one forward: the
/// second start is in front (just launched), so it passes that right on.
#[cfg(windows)]
fn allow_to_come_forward(pid: u32) {
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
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

    #[test]
    fn a_second_app_start_reaches_the_first_one() {
        let dir = std::env::temp_dir().join(format!("farlink-applock-{}", std::process::id()));
        let path = app_lock_path(&dir);
        let AppStart::First(first) = AppLock::take(&path).unwrap() else {
            panic!("free at first")
        };
        let (woke_tx, woke_rx) = std::sync::mpsc::channel();
        let requests = first
            .serve(move || {
                let _ = woke_tx.send(());
            })
            .unwrap();
        match AppLock::take(&path).unwrap() {
            AppStart::Running(pid) => assert_eq!(pid, Some(std::process::id())),
            AppStart::First(_) => panic!("a second copy must not get it"),
        }
        let wait = std::time::Duration::from_secs(5);
        AppLock::ask_running(&path, &AppRequest::Show).unwrap();
        assert_eq!(requests.recv_timeout(wait), Ok(AppRequest::Show));
        woke_rx.recv_timeout(wait).unwrap();
        let link = AppRequest::Open("https://relay.example/g/abc".into());
        AppLock::ask_running(&path, &link).unwrap();
        assert_eq!(requests.recv_timeout(wait), Ok(link));
        // Without the secret nothing gets through.
        let c = read_contact(&path).unwrap();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", c.port)).unwrap();
        s.write_all(b"guess\nshow\n").unwrap();
        drop(s);
        AppLock::ask_running(&path, &AppRequest::Show).unwrap();
        assert_eq!(requests.recv_timeout(wait), Ok(AppRequest::Show));
        assert!(requests.try_recv().is_err());
        drop(first);
        assert!(matches!(AppLock::take(&path).unwrap(), AppStart::First(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requests_are_read_strictly() {
        assert_eq!(parse_request("show"), Some(AppRequest::Show));
        assert_eq!(parse_request("quit"), Some(AppRequest::Quit));
        assert_eq!(
            parse_request("open https://x/g/t"),
            Some(AppRequest::Open("https://x/g/t".into()))
        );
        assert_eq!(parse_request("open "), None);
        assert_eq!(parse_request("quit now"), None);
        assert!(parse_contact("12 345 abc").is_some());
        assert!(parse_contact("12 abc").is_none());
    }
}
