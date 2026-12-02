//! One desktop app per user: the real `farlink` program, started while an app
//! (this test, holding `app.lock` the way the app does) already runs, hands
//! its request over and exits without opening a window.
#![cfg(target_os = "linux")]

use farlink::instance::{AppLock, AppRequest, AppStart, app_lock_path};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::Duration;

/// The app's settings folder and a home with no per-user copy.
fn start_app(dir: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_farlink"));
    cmd.args(args)
        .env("FARLINK_VIEWER_DIR", dir.join("viewer"))
        .env("HOME", dir.join("home"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        // No display: a start that wrongly went on would fail, not open a window.
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("FARLINK_RESTARTED")
        .stdin(Stdio::null());
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_output(child, Duration::from_secs(20))
}

fn wait_output(mut child: std::process::Child, limit: Duration) -> std::process::Output {
    let until = std::time::Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > until {
            let _ = child.kill();
            panic!("the second app did not exit by itself");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

fn running_app(dir: &Path) -> (AppLock, Receiver<AppRequest>) {
    let path = app_lock_path(&dir.join("viewer"));
    let AppStart::First(lock) = AppLock::take(&path).unwrap() else {
        panic!("nobody else holds {}", path.display())
    };
    let rx = lock.serve(|| {}).unwrap();
    (lock, rx)
}

fn temp(name: &str) -> PathBuf {
    farlink::util::unique_temp_dir(name)
}

#[test]
fn a_second_start_shows_the_running_app_and_exits() {
    let dir = temp("single-app-show");
    let (_lock, rx) = running_app(&dir);
    let out = start_app(&dir, &[]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already running"),
        "{out:?}"
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Ok(AppRequest::Show)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_start_with_a_link_hands_the_link_over() {
    let dir = temp("single-app-link");
    let (_lock, rx) = running_app(&dir);
    let link = "https://relay.invalid/g/sometoken";
    let out = start_app(&dir, &[link]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Ok(AppRequest::Open(link.into()))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_start_at_login_leaves_the_running_app_alone() {
    let dir = temp("single-app-tray");
    let (_lock, rx) = running_app(&dir);
    let out = start_app(&dir, &["--tray"]);
    assert!(out.status.success(), "{out:?}");
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_restarted_app_waits_for_the_old_one_to_close() {
    let dir = temp("single-app-restart");
    let (lock, rx) = running_app(&dir);
    let path = app_lock_path(&dir.join("viewer"));
    // The old app closes a moment after starting the new one.
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        drop(lock);
    });
    let started = std::time::Instant::now();
    let got = AppLock::take_waiting(&path, Duration::from_secs(10)).unwrap();
    closer.join().unwrap();
    assert!(matches!(got, AppStart::First(_)), "took over the lock");
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(rx.try_recv().is_err(), "the old app was not asked to show");
    let _ = std::fs::remove_dir_all(&dir);
}
