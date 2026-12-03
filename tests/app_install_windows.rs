//! The Windows desktop app installs itself (`app_install.rs`), tested with the
//! real `farlink.exe` on GitHub's Windows runner: a copy started from a
//! "Downloads" folder copies itself to `%LOCALAPPDATA%\Programs\Farlink`, adds
//! the shortcuts and the Settings › Apps entry, moves "Start at login" and
//! Claude Desktop over to the installed program, starts it and removes the
//! download; `farlink uninstall` closes the running app and takes it all away.
//!
//! The test holds the app's lock (like `single_app.rs`), so the installed
//! program hands its "show" over and exits: no window ever opens.
//!
//! It writes to the real Start menu, Desktop, `HKCU` and Claude Desktop's
//! settings, so it runs only where `CI` is set (a throw-away runner).
#![cfg(windows)]

use farlink::instance::{AppLock, AppRequest, AppStart, app_lock_path};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Farlink";

fn farlink(exe: &Path, viewer: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("FARLINK_VIEWER_DIR", viewer)
        .env(farlink::app_install::IN_DEBUG_ENV, "1")
        .env_remove("FARLINK_RESTARTED")
        .env_remove(farlink::update::LAUNCHER_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn wait(mut child: std::process::Child, limit: Duration, what: &str) -> Output {
    let until = Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > until {
            let _ = child.kill();
            panic!("{what} did not exit by itself");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

fn reg_query(key: &str, value: &str) -> Option<String> {
    let out = Command::new("reg.exe")
        .args(["query", key, "/v", value])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn eventually(limit: Duration, what: &str, ok: impl Fn() -> bool) {
    let until = Instant::now() + limit;
    while !ok() {
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn shortcuts() -> Vec<PathBuf> {
    vec![
        dirs::data_dir()
            .unwrap()
            .join(r"Microsoft\Windows\Start Menu\Programs\Farlink.lnk"),
        dirs::desktop_dir().unwrap().join("Farlink.lnk"),
    ]
}

#[test]
fn a_downloaded_app_installs_itself_and_uninstalls() {
    if std::env::var_os("CI").is_none() {
        eprintln!("skipped: changes this computer's Start menu and registry (runs on CI only)");
        return;
    }
    let installed = farlink::app_install::installed_exe().unwrap();
    assert!(
        !installed.exists(),
        "Farlink is installed on this computer already: {}",
        installed.display()
    );
    let dir = farlink::util::unique_temp_dir("app-install");
    let viewer = dir.join("viewer");
    let downloads = dir.join("Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let downloaded = downloads.join("farlink.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_farlink"), &downloaded).unwrap();

    // Like Roma's PC: "Start at login" and Claude Desktop run the download.
    let run = format!("\"{}\" --tray", downloaded.display());
    assert!(
        Command::new("reg.exe")
            .args([
                "add", RUN_KEY, "/v", "Farlink", "/t", "REG_SZ", "/d", &run, "/f"
            ])
            .status()
            .unwrap()
            .success()
    );
    let claude = dirs::config_dir().unwrap().join("Claude");
    let claude_was_there = claude.exists();
    std::fs::create_dir_all(&claude).unwrap();
    let claude_cfg = claude.join("claude_desktop_config.json");
    let old_claude_cfg = std::fs::read(&claude_cfg).ok();
    std::fs::write(
        &claude_cfg,
        serde_json::to_vec(&serde_json::json!({"mcpServers": {
            "farlink": {"command": downloaded.to_string_lossy(), "args": ["mcp"]}
        }}))
        .unwrap(),
    )
    .unwrap();

    // "The app" runs already (this test): the installed program hands its
    // start over instead of opening a window.
    let lock_path = app_lock_path(&viewer);
    let AppStart::First(lock) = AppLock::take(&lock_path).unwrap() else {
        panic!("nobody else holds {}", lock_path.display())
    };
    let requests = lock.serve(|| {}).unwrap();

    let out = wait(
        farlink(&downloaded, &viewer, &[]).spawn().unwrap(),
        Duration::from_secs(60),
        "the downloaded app",
    );
    assert!(out.status.success(), "downloaded app: {out:?}");
    assert_eq!(
        requests.recv_timeout(Duration::from_secs(60)),
        Ok(AppRequest::Show),
        "the installed program was started and found the running app"
    );

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert!(installed.is_file(), "{} is there", installed.display());
        assert_eq!(
            farlink::update::program_version(&installed).unwrap(),
            farlink::VERSION
        );
        assert!(installed.with_file_name("farlink.ico").is_file());
        for s in shortcuts() {
            assert!(s.is_file(), "shortcut {}", s.display());
        }
        let entry = reg_query(UNINSTALL_KEY, "UninstallString").expect("Settings › Apps entry");
        assert!(entry.contains("uninstall"), "{entry}");
        assert!(
            reg_query(UNINSTALL_KEY, "DisplayVersion")
                .unwrap()
                .contains(farlink::VERSION)
        );
        let run = reg_query(RUN_KEY, "Farlink").expect("start at login");
        assert!(
            run.to_lowercase()
                .contains(&installed.to_string_lossy().to_lowercase()),
            "start at login runs the installed program: {run}"
        );
        let cfg: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&claude_cfg).unwrap()).unwrap();
        assert_eq!(
            cfg["mcpServers"]["farlink"]["command"],
            installed.to_string_lossy().as_ref()
        );
        eventually(
            Duration::from_secs(20),
            "the downloaded program is removed",
            || !downloaded.exists(),
        );
    }));

    // Uninstall (also after a failure above: leave the runner clean). It
    // asks the running app (this test) to quit and waits for it.
    let child = farlink(&installed, &viewer, &["uninstall"])
        .spawn()
        .unwrap();
    let quit = requests.recv_timeout(Duration::from_secs(30));
    drop(lock);
    let out = wait(child, Duration::from_secs(60), "farlink uninstall");
    if claude_was_there {
        match old_claude_cfg {
            Some(bytes) => std::fs::write(&claude_cfg, bytes).unwrap(),
            None => std::fs::remove_file(&claude_cfg).unwrap(),
        }
    } else {
        let _ = std::fs::remove_dir_all(&claude);
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
    assert_eq!(
        quit,
        Ok(AppRequest::Quit),
        "the running app was asked to quit"
    );
    assert!(out.status.success(), "uninstall: {out:?}");
    for s in shortcuts() {
        assert!(!s.exists(), "shortcut {} removed", s.display());
    }
    assert_eq!(reg_query(UNINSTALL_KEY, "DisplayName"), None);
    assert_eq!(reg_query(RUN_KEY, "Farlink"), None, "start at login off");
    let folder = installed.parent().unwrap().to_path_buf();
    eventually(
        Duration::from_secs(30),
        "the program folder is removed",
        || !folder.exists(),
    );
    let _ = std::fs::remove_dir_all(&dir);
}
