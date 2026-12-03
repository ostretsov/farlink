//! Background self-update: ask the server for the published version, download,
//! check the SHA-256, swap the program file. The service manager (systemd or
//! the Windows service) starts the new version.

use crate::util::{sha256_hex, url_encode};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Exit code meaning "updated, please start me again".
pub const EXIT_UPDATED: i32 = 42;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    pub sha256: String,
    pub size: u64,
    /// Path on the server, e.g. `/download/x86_64-pc-windows-gnu/farlink-host.exe`.
    pub path: String,
}

/// Ask the server what is published for `app` on this platform.
/// Returns `Some` only if it is newer than the running version.
pub fn check(server: &str, app: &str, target: &str, installed: &str) -> Result<Option<UpdateInfo>> {
    Ok(published(server, app, target)?
        .filter(|info| crate::version::is_newer(&info.version, installed)))
}

/// What the server publishes for `app` on `target` (`None`: nothing for this platform).
pub fn published(server: &str, app: &str, target: &str) -> Result<Option<UpdateInfo>> {
    let url = format!(
        "{}/api/update?app={}&target={}",
        server.trim_end_matches('/'),
        url_encode(app),
        url_encode(target)
    );
    let mut resp = match crate::dns::http().get(&url).call() {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(e) => return Err(e).context("asking server for updates"),
    };
    Ok(Some(resp.body_mut().read_json()?))
}

pub fn download(server: &str, info: &UpdateInfo) -> Result<Vec<u8>> {
    let url = format!("{}{}", server.trim_end_matches('/'), info.path);
    let bytes = crate::dns::http()
        .get(&url)
        .call()
        .context("downloading update")?
        .body_mut()
        .with_config()
        .limit(400 * 1024 * 1024)
        .read_to_vec()?;
    verify(&bytes, info)?;
    Ok(bytes)
}

/// Make sure downloaded bytes are exactly what the server published.
pub fn verify(bytes: &[u8], info: &UpdateInfo) -> Result<()> {
    if bytes.len() as u64 != info.size {
        bail!(
            "update has wrong size ({} instead of {})",
            bytes.len(),
            info.size
        );
    }
    let got = sha256_hex(bytes);
    if !got.eq_ignore_ascii_case(&info.sha256) {
        bail!("update checksum mismatch");
    }
    Ok(())
}

fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Where a new version waits before it replaces `exe`: next to it, with the
/// same extension (`farlink-host.new.exe`), so Windows will start it.
fn staged(exe: &Path) -> PathBuf {
    let stem = exe.file_stem().unwrap_or_default().to_string_lossy();
    match exe.extension() {
        Some(ext) => exe.with_file_name(format!("{stem}.new.{}", ext.to_string_lossy())),
        None => exe.with_file_name(format!("{stem}.new")),
    }
}

/// How long the new version may take to answer [`starts_and_answers`].
pub const TRY_RUN_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Start `program version` once and check it answers `want`: a new version
/// that can't run here (a library missing, damaged, blocked) is found out
/// before it replaces the one that works.
pub fn starts_and_answers(program: &Path, want: &str) -> Result<()> {
    let (said, err) = run_version(program)?;
    if said != want {
        bail!(
            "it says it is version {said:?}, not {want}{}",
            program_output("", &err)
        );
    }
    Ok(())
}

/// The version `program version` prints (it must start and answer within
/// [`TRY_RUN_LIMIT`]).
pub fn program_version(program: &Path) -> Result<String> {
    Ok(run_version(program)?.0)
}

/// Runs `program version`: what it printed (trimmed) and its error output.
fn run_version(program: &Path) -> Result<(String, String)> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(program);
    cmd.arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: nothing flashes on screen
    }
    // A file just written may be "busy" for a moment on Linux (another
    // thread starting a program at the same time still holds it open).
    let mut tries = 0;
    let mut child = loop {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(26) && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            r => break r.context("it does not start")?,
        }
    };
    // Read both outputs on their own threads: a program that writes a lot
    // must not stop on a full pipe.
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(64 * 1024).read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let out_reader = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err_reader = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > TRY_RUN_LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("it did not answer within {} s", TRY_RUN_LIMIT.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "it stopped at once ({status}){}{}",
            exit_hint(status.code()),
            program_output(&out, &err)
        );
    }
    Ok((out.trim().to_string(), err))
}

/// What a Windows exit code of a program that could not start means.
fn exit_hint(code: Option<i32>) -> &'static str {
    match code.map(|c| c as u32) {
        Some(0xC000_0135) => ": a DLL it needs is missing",
        Some(0xC000_0139) => ": a DLL it needs is too old (entry point not found)",
        Some(0xC000_007B) => ": a DLL it loads is for another kind of processor",
        Some(0xC000_0142) => ": Windows could not start it (DLL initialisation failed)",
        Some(0xC000_0005) => ": it crashed (access violation)",
        _ => "",
    }
}

/// The trial run's own output, for the update log (empty when it said nothing).
fn program_output(out: &str, err: &str) -> String {
    let mut text = String::new();
    for (name, s) in [("output", out.trim()), ("errors", err.trim())] {
        if !s.is_empty() {
            let s: String = s.chars().take(2000).collect();
            text.push_str(&format!("\n{name}:\n{s}"));
        }
    }
    text
}

/// The text the helper sends to the relay when an update did not work
/// (`AgentMsg::UpdateFailed.log`): what was tried, every cause of the error,
/// and what is in the program's folder.
pub fn failure_report(
    server: &str,
    app: &str,
    wanted: Option<&str>,
    forced: bool,
    error: &anyhow::Error,
) -> String {
    let exe = std::env::current_exe().ok();
    let mut r = String::new();
    r.push_str(&format!("Update of {app} failed\n"));
    r.push_str(&format!(
        "running:   {} ({})\n",
        crate::VERSION,
        crate::util::current_target()
    ));
    r.push_str(&format!(
        "wanted:    {}\n",
        wanted.unwrap_or("the published version")
    ));
    r.push_str(&format!(
        "asked by:  {}\n",
        if forced {
            "the administrator (Update)"
        } else {
            "automatic update"
        }
    ));
    r.push_str(&format!("server:    {server}\n"));
    r.push_str(&format!("system:    {}\n", crate::util::os_label()));
    if let Some(exe) = &exe {
        r.push_str(&format!("program:   {}\n", exe.display()));
    }
    r.push_str("\nerror:\n");
    for (i, cause) in error.chain().enumerate() {
        let lead = if i == 0 { "  " } else { "  caused by: " };
        for (j, line) in cause.to_string().lines().enumerate() {
            r.push_str(if j == 0 { lead } else { "    " });
            r.push_str(line);
            r.push('\n');
        }
    }
    if let Some(dir) = exe.as_deref().and_then(Path::parent) {
        r.push_str(&format!("\nfiles in {}:\n", dir.display()));
        r.push_str(&folder_listing(dir));
    }
    r
}

/// Names and sizes of the files in `dir`, sorted (at most 100).
fn folder_listing(dir: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return "  (cannot be read)\n".into();
    };
    let mut files: Vec<(String, Option<u64>)> = entries
        .flatten()
        .map(|e| {
            let size = e.metadata().ok().filter(|m| m.is_file()).map(|m| m.len());
            (e.file_name().to_string_lossy().into_owned(), size)
        })
        .collect();
    files.sort();
    let mut text = String::new();
    for (name, size) in files.iter().take(100) {
        match size {
            Some(n) => text.push_str(&format!("  {name}  {n} bytes\n")),
            None => text.push_str(&format!("  {name}/\n")),
        }
    }
    if files.len() > 100 {
        text.push_str(&format!("  … and {} more\n", files.len() - 100));
    }
    text
}

/// Replace the program file. Works while it is running: on Windows a running
/// program may be renamed (not overwritten), so the old one is moved aside.
pub fn replace_exe(exe: &Path, new_bytes: &[u8]) -> Result<()> {
    replace_exe_checked(exe, new_bytes, |_| Ok(()))
}

/// [`replace_exe`] after making sure the new program runs here and is
/// version `want` ([`starts_and_answers`]). Otherwise nothing changes: the
/// running version stays, and tries again when the next one comes.
pub fn replace_exe_tested(exe: &Path, new_bytes: &[u8], want: &str) -> Result<()> {
    replace_exe_checked(exe, new_bytes, |new| {
        starts_and_answers(new, want).with_context(|| {
            format!(
                "version {want} can't run on this computer, keeping {}",
                crate::VERSION
            )
        })
    })
}

fn replace_exe_checked(
    exe: &Path,
    new_bytes: &[u8],
    check: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let new = staged(exe);
    let old = sibling(exe, ".old");
    std::fs::write(&new, new_bytes).with_context(|| format!("writing {}", new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    if let Err(e) = check(&new) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    let _ = std::fs::remove_file(&old);
    if exe.exists() {
        std::fs::rename(exe, &old).context("moving old version aside")?;
    }
    if let Err(e) = std::fs::rename(&new, exe) {
        // Put the old one back so the machine keeps working.
        let _ = std::fs::rename(&old, exe);
        return Err(e).context("installing new version");
    }
    Ok(())
}

/// Remove the previous version left by [`replace_exe`] (call at start-up).
pub fn cleanup_old(exe: &Path) {
    let _ = std::fs::remove_file(sibling(exe, ".old"));
    let _ = std::fs::remove_file(sibling(exe, ".new")); // name used before 0.1.29
    let _ = std::fs::remove_file(staged(exe));
}

/// Check + download + install in one go. Returns the new version if updated.
pub fn update_self(server: &str, app: &str) -> Result<Option<String>> {
    let target = crate::util::current_target();
    let Some(info) = check(server, app, target, crate::VERSION)? else {
        return Ok(None);
    };
    install(server, app, &info).map(Some)
}

/// Install whatever version the server publishes, as long as it differs from
/// the running one (the administrator asked for it, so also an older one).
pub fn install_published(server: &str, app: &str) -> Result<String> {
    let target = crate::util::current_target();
    let Some(info) = published(server, app, target)? else {
        bail!("the server has no {app} for {target}");
    };
    if info.version == crate::VERSION {
        bail!("already running {}", info.version);
    }
    install(server, app, &info)
}

/// Download, check and install `info` in place of the running program.
pub fn install(server: &str, app: &str, info: &UpdateInfo) -> Result<String> {
    let bytes = download(server, info)?;
    let exe = std::env::current_exe()?;
    replace_exe_tested(&exe, &bytes, &info.version)?;
    log::info!("updated {app} {} -> {}", crate::VERSION, info.version);
    Ok(info.version.clone())
}

// ------------------------------------------------------------ Debian package

/// Where the .deb installs the desktop app. The program file belongs to
/// root, so an app running from here updates its [`user_copy`] instead.
pub const DEB_EXE: &str = "/usr/bin/farlink";

pub fn installed_from_deb(exe: &Path) -> bool {
    cfg!(target_os = "linux") && exe == Path::new(DEB_EXE)
}

// ------------------------------------------------------------ per-user copy

/// Where the desktop app keeps newer versions when it can't replace its own
/// program file (installed from the .deb, or in a folder only an
/// administrator may change, like Program Files): `~/.local/share/farlink/bin/farlink`
/// (Windows: `%LOCALAPPDATA%\farlink\bin\farlink.exe`). The installed
/// program starts this copy instead of itself while the copy is newer
/// ([`newer_copy`]), so updates never need a password.
pub fn user_copy() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "farlink.exe"
    } else {
        "farlink"
    };
    Some(
        dirs::data_local_dir()?
            .join("farlink")
            .join("bin")
            .join(name),
    )
}

/// Set for the per-user copy by the installed program that started it: its
/// path (restarts and "Start at login" keep going through the installed one,
/// so a newer package installed later wins).
pub const LAUNCHER_ENV: &str = "FARLINK_LAUNCHER";

/// The version of the copy at `exe`, written once it is fully in place.
fn copy_version_file(exe: &Path) -> PathBuf {
    exe.with_file_name("version.txt")
}

/// The copy at `exe`, if it is there and newer than `own`.
pub fn newer_copy(exe: &Path, own: &str) -> Option<String> {
    let v = std::fs::read_to_string(copy_version_file(exe)).ok()?;
    let v = v.trim();
    (exe.is_file() && crate::version::is_newer(v, own)).then(|| v.to_string())
}

/// What a starting app does about the per-user copy (`main::run_newer_copy`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Launch {
    /// The copy is newer: run it instead (it gets `LAUNCHER_ENV` = `me`).
    Copy,
    /// Run this program; `forget` = remove the copy (this one caught up).
    Here { forget: bool },
}

/// `me` = this program, `copy` = [`user_copy`], `own` = this version,
/// `started_by_copy` = `LAUNCHER_ENV` is set. Only the path says "this is
/// the copy": the variable alone does not, since a copy restarting the
/// installed program could pass it on, and an older installed program then
/// ran itself instead of the newer copy. Set, it still keeps the copy from
/// being removed (it may be the copy under another path).
pub fn launch_choice(me: &Path, copy: &Path, own: &str, started_by_copy: bool) -> Launch {
    let resolved = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if me == copy || resolved(me) == resolved(copy) {
        return Launch::Here { forget: false };
    }
    if newer_copy(copy, own).is_some() {
        Launch::Copy
    } else {
        Launch::Here {
            forget: !started_by_copy,
        }
    }
}

/// A finished copy at `exe` that is not newer than `own` (a newer package
/// was installed since) is of no use any more: remove it.
pub fn forget_old_copy(exe: &Path, own: &str) {
    let version = copy_version_file(exe);
    if std::fs::read_to_string(&version).is_ok() && newer_copy(exe, own).is_none() {
        let _ = std::fs::remove_file(exe);
        let _ = std::fs::remove_file(&version);
        cleanup_old(exe);
    }
}

/// Put version `version` at `exe` (the per-user copy), tested like
/// [`replace_exe_tested`]. The version file goes away first and comes back
/// last, so a half-done copy is never started.
pub fn install_copy(exe: &Path, bytes: &[u8], version: &str) -> Result<()> {
    if let Some(dir) = exe.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = copy_version_file(exe);
    let _ = std::fs::remove_file(&file);
    replace_exe_tested(exe, bytes, version)?;
    std::fs::write(&file, version).with_context(|| format!("writing {}", file.display()))
}

/// Whether this user may replace the program file `exe` itself (not from
/// the .deb, and its folder can be written to).
pub fn can_replace(exe: &Path) -> bool {
    if installed_from_deb(exe) {
        return false;
    }
    let Some(dir) = exe.parent() else {
        return false;
    };
    let probe = dir.join(format!(".farlink-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell script standing in for a downloaded program.
    #[cfg(unix)]
    fn script(body: &str) -> Vec<u8> {
        format!("#!/bin/sh\n{body}\n").into_bytes()
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_runs_replaces_the_old_one() {
        let dir = crate::util::unique_temp_dir("farlink-try-run-ok");
        let exe = dir.join("farlink-host");
        std::fs::write(&exe, b"old").unwrap();
        let new = script(r#"[ "$1" = version ] && echo 9.9.9"#);
        replace_exe_tested(&exe, &new, "9.9.9").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        assert_eq!(std::fs::read(dir.join("farlink-host.old")).unwrap(), b"old");
        assert!(!staged(&exe).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_cannot_run_leaves_the_old_one_in_place() {
        let dir = crate::util::unique_temp_dir("farlink-try-run-bad");
        let exe = dir.join("farlink-host");
        for (bad, why) in [
            (
                script("echo 'libstdc++-6.dll was not found' >&2; exit 127"),
                "stopped at once",
            ),
            (script("echo 9.9.8"), "not 9.9.9"),
            (b"MZ\x90\x00 not a program here".to_vec(), "does not start"),
        ] {
            std::fs::write(&exe, b"old").unwrap();
            let e = format!("{:#}", replace_exe_tested(&exe, &bad, "9.9.9").unwrap_err());
            assert!(
                e.contains("can't run on this computer") && e.contains(why),
                "{e}"
            );
            assert_eq!(
                std::fs::read(&exe).unwrap(),
                b"old",
                "the working version stays"
            );
            assert!(!staged(&exe).exists(), "nothing left behind");
            assert!(!dir.join("farlink-host.old").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_trial_run_says_what_the_program_printed() {
        let dir = crate::util::unique_temp_dir("farlink-try-run-output");
        let exe = dir.join("farlink-host");
        std::fs::write(&exe, b"old").unwrap();
        let bad = script("echo 'error while loading shared libraries: libfoo.so.1' >&2; exit 127");
        let e = format!("{:#}", replace_exe_tested(&exe, &bad, "9.9.9").unwrap_err());
        assert!(
            e.contains("errors:\nerror while loading shared libraries: libfoo.so.1"),
            "{e}"
        );
        // Lots of output can't make it hang (pipes are read while it runs).
        let noisy = script(
            "i=0; while [ $i -lt 4000 ]; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; i=$((i+1)); done; exit 1",
        );
        let e = format!(
            "{:#}",
            replace_exe_tested(&exe, &noisy, "9.9.9").unwrap_err()
        );
        assert!(
            e.contains("stopped at once") && e.len() < 4000,
            "cut short: {} bytes",
            e.len()
        );
    }

    #[test]
    fn windows_start_failures_are_explained() {
        assert!(exit_hint(Some(0xC000_0135_u32 as i32)).contains("DLL it needs is missing"));
        assert!(exit_hint(Some(0xC000_0139_u32 as i32)).contains("too old"));
        assert_eq!(exit_hint(Some(1)), "");
        assert_eq!(exit_hint(None), "");
        assert_eq!(program_output("", "  "), "");
        assert_eq!(program_output("9.9.8\n", ""), "\noutput:\n9.9.8");
    }

    #[test]
    fn failure_report_tells_the_whole_story() {
        let e =
            anyhow::anyhow!("it stopped at once (exit status: 127)\nerrors:\nlibfoo.so.1 missing")
                .context("version 9.9.9 can't run on this computer, keeping 0.1.0");
        let r = failure_report(
            "https://relay.example",
            "farlink-host",
            Some("9.9.9"),
            false,
            &e,
        );
        for want in [
            "Update of farlink-host failed\n",
            &format!(
                "running:   {} ({})",
                crate::VERSION,
                crate::util::current_target()
            ),
            "wanted:    9.9.9",
            "asked by:  automatic update",
            "server:    https://relay.example",
            "\nerror:\n  version 9.9.9 can't run on this computer, keeping 0.1.0\n",
            "  caused by: it stopped at once (exit status: 127)\n    errors:\n    libfoo.so.1 missing\n",
            "files in ",
        ] {
            assert!(r.contains(want), "{want:?} missing from:\n{r}");
        }
        let r = failure_report("s", "farlink-host", None, true, &anyhow::anyhow!("offline"));
        assert!(
            r.contains("wanted:    the published version")
                && r.contains("the administrator (Update)"),
            "{r}"
        );
    }

    #[test]
    fn folder_listing_names_files_with_sizes() {
        let dir = crate::util::unique_temp_dir("farlink-listing");
        std::fs::write(dir.join("farlink-host.exe"), b"12345").unwrap();
        std::fs::create_dir(dir.join("logs")).unwrap();
        assert_eq!(
            folder_listing(&dir),
            "  farlink-host.exe  5 bytes\n  logs/\n"
        );
        assert!(folder_listing(&dir.join("missing")).contains("cannot be read"));
    }

    #[test]
    fn new_versions_wait_under_a_name_windows_will_start() {
        let p = |s: &str| staged(Path::new(s)).to_string_lossy().replace('\\', "/");
        assert_eq!(p("/x/farlink-host.exe"), "/x/farlink-host.new.exe");
        assert_eq!(p("/x/farlink-host"), "/x/farlink-host.new");
    }

    fn info_for(bytes: &[u8]) -> UpdateInfo {
        UpdateInfo {
            version: "9.9.9".into(),
            sha256: sha256_hex(bytes),
            size: bytes.len() as u64,
            path: "/x".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_user_copy_is_used_only_while_it_is_newer() {
        let dir = crate::util::unique_temp_dir("farlink-user-copy");
        let exe = dir.join("bin").join("farlink");
        assert_eq!(newer_copy(&exe, "1.0.0"), None);
        install_copy(
            &exe,
            &script(r#"[ "$1" = version ] && echo 1.2.0"#),
            "1.2.0",
        )
        .unwrap();
        assert_eq!(newer_copy(&exe, "1.0.0").as_deref(), Some("1.2.0"));
        assert_eq!(newer_copy(&exe, "1.2.0"), None);
        forget_old_copy(&exe, "1.0.0");
        assert!(exe.exists(), "still newer: kept");
        // A newer package came: the copy goes away.
        forget_old_copy(&exe, "1.3.0");
        assert!(!exe.exists());
        assert!(!copy_version_file(&exe).exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_installed_app_starts_a_newer_copy_whoever_started_it() {
        let dir = crate::util::unique_temp_dir("farlink-launch");
        let installed = dir.join("usr-bin-farlink");
        std::fs::write(&installed, "").unwrap();
        let copy = dir.join("bin").join("farlink");
        // No copy yet.
        assert_eq!(
            launch_choice(&installed, &copy, "0.1.38", false),
            Launch::Here { forget: true }
        );
        install_copy(
            &copy,
            &script(r#"[ "$1" = version ] && echo 0.1.47"#),
            "0.1.47",
        )
        .unwrap();
        assert_eq!(
            launch_choice(&installed, &copy, "0.1.38", false),
            Launch::Copy
        );
        // Restarted by the copy (which used to pass LAUNCHER_ENV on): still the copy.
        assert_eq!(
            launch_choice(&installed, &copy, "0.1.38", true),
            Launch::Copy
        );
        // The copy itself, by its path or through a symlinked folder, runs as it is.
        assert_eq!(
            launch_choice(&copy, &copy, "0.1.47", true),
            Launch::Here { forget: false }
        );
        #[cfg(unix)]
        {
            let link = dir.join("linked");
            std::os::unix::fs::symlink(dir.join("bin"), &link).unwrap();
            assert_eq!(
                launch_choice(&link.join("farlink"), &copy, "0.1.47", true),
                Launch::Here { forget: false }
            );
        }
        // A newer package caught up: the copy is removed, but never by a
        // program the copy started (it may be the copy under another path).
        assert_eq!(
            launch_choice(&installed, &copy, "0.1.47", false),
            Launch::Here { forget: true }
        );
        assert_eq!(
            launch_choice(&installed, &copy, "0.1.50", true),
            Launch::Here { forget: false }
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_user_copy_that_cannot_run_is_never_started() {
        let dir = crate::util::unique_temp_dir("farlink-user-copy-bad");
        let exe = dir.join("bin").join("farlink");
        assert!(install_copy(&exe, &script("exit 3"), "1.2.0").is_err());
        assert_eq!(newer_copy(&exe, "1.0.0"), None);
    }

    #[cfg(unix)]
    #[test]
    fn only_writable_program_files_are_replaced() {
        let dir = crate::util::unique_temp_dir("farlink-can-replace");
        assert!(can_replace(&dir.join("farlink")));
        assert!(!can_replace(Path::new("/usr/bin/farlink")));
        assert!(!can_replace(Path::new("/proc/farlink")));
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "the probe is removed"
        );
    }

    #[test]
    fn deb_install_is_recognised_by_its_path() {
        assert_eq!(
            installed_from_deb(Path::new("/usr/bin/farlink")),
            cfg!(target_os = "linux")
        );
        assert!(!installed_from_deb(Path::new("/home/a/.local/bin/farlink")));
        assert!(!installed_from_deb(Path::new("/usr/bin/farlink.old")));
    }

    #[test]
    fn verify_checks_size_and_hash() {
        let data = b"new program";
        let info = info_for(data);
        assert!(verify(data, &info).is_ok());
        assert!(verify(b"new program!", &info).is_err());
        assert!(verify(b"NEW PROGRAM", &info).is_err());
    }

    #[test]
    fn replace_keeps_running_copy_aside_then_cleans_up() {
        let dir = crate::util::unique_temp_dir("farlink-upd");
        let exe = dir.join("farlink-host");
        std::fs::write(&exe, b"v1").unwrap();
        replace_exe(&exe, b"v2").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"v2");
        assert_eq!(std::fs::read(dir.join("farlink-host.old")).unwrap(), b"v1");
        cleanup_old(&exe);
        assert!(!dir.join("farlink-host.old").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn replace_works_when_exe_missing() {
        let dir = crate::util::unique_temp_dir("farlink-upd");
        let exe = dir.join("prog.exe");
        replace_exe(&exe, b"fresh").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"fresh");
        let _ = std::fs::remove_dir_all(dir);
    }
}
