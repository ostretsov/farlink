//! The desktop app's per-user copy (`update::user_copy`), with the real
//! `farlink` program as the installed one (like `/usr/bin/farlink` from the
//! .deb) and a script as the newer copy, which writes down how it was
//! started instead of opening a window.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(name: &str) -> Home {
        Home {
            dir: farlink::util::unique_temp_dir(name),
        }
    }

    /// Where `update::user_copy` is for this home.
    fn copy(&self) -> PathBuf {
        self.dir
            .join("data")
            .join("farlink")
            .join("bin")
            .join("farlink")
    }

    fn ran(&self) -> PathBuf {
        self.dir.join("copy-ran.txt")
    }

    /// A copy claiming `version` that records its launcher and arguments.
    fn put_copy(&self, version: &str) {
        use std::os::unix::fs::PermissionsExt;
        let copy = self.copy();
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$FARLINK_LAUNCHER|$*\" > '{}'\n",
            self.ran().display()
        );
        std::fs::write(&copy, script).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(copy.with_file_name("version.txt"), version).unwrap();
    }

    /// Start the installed app (`farlink mcp`: ends at once here, no server
    /// is known) in this home, with `launcher` as FARLINK_LAUNCHER.
    fn start_installed(&self, launcher: Option<&Path>) -> std::process::ExitStatus {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_farlink"));
        cmd.arg("mcp")
            .env("HOME", self.dir.join("home"))
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env_remove("FARLINK_SERVER")
            .env_remove("FARLINK_TOKEN")
            .env_remove("FARLINK_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match launcher {
            Some(l) => cmd.env("FARLINK_LAUNCHER", l),
            None => cmd.env_remove("FARLINK_LAUNCHER"),
        };
        let mut child = cmd.spawn().unwrap();
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if start.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                panic!("the app did not end");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn installed() -> String {
    env!("CARGO_BIN_EXE_farlink").to_string()
}

#[test]
fn the_installed_app_runs_a_newer_copy() {
    let home = Home::new("farlink-app-copy");
    home.put_copy("99.0.0");
    assert!(home.start_installed(None).success());
    let ran = std::fs::read_to_string(home.ran()).expect("the copy was started");
    assert_eq!(
        ran.trim(),
        format!("{}|mcp", installed()),
        "the copy learns who started it"
    );
}

/// What "Restart" after an update did: the copy started the installed
/// program with FARLINK_LAUNCHER still set, and the installed (older) one
/// took itself for the copy and ran its own old version again.
#[test]
fn a_restart_from_the_copy_still_ends_in_the_newer_copy() {
    let home = Home::new("farlink-app-restart");
    home.put_copy("99.0.0");
    assert!(
        home.start_installed(Some(Path::new(&installed())))
            .success()
    );
    let ran = std::fs::read_to_string(home.ran())
        .expect("the newer copy was started, not the installed one");
    assert_eq!(ran.trim(), format!("{}|mcp", installed()));
}

#[test]
fn a_copy_the_installed_app_caught_up_with_is_removed() {
    let home = Home::new("farlink-app-old-copy");
    home.put_copy("0.0.1");
    home.start_installed(None);
    assert!(!home.ran().exists(), "an older copy never runs");
    assert!(!home.copy().exists(), "and is removed");
    assert!(!home.copy().with_file_name("version.txt").exists());
}

#[test]
fn a_program_started_by_the_copy_never_removes_it() {
    let home = Home::new("farlink-app-keep-copy");
    home.put_copy("0.0.1");
    home.start_installed(Some(&home.copy()));
    assert!(!home.ran().exists());
    assert!(
        home.copy().exists(),
        "kept: it may be the copy itself under another path"
    );
}
