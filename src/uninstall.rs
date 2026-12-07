//! **Uninstall from Farlink**: an administrator removes the Farlink host from
//! a computer they won't need again (a person's home PC after helping them).
//!
//! App details card / web admin row menu "Uninstall host..." → the
//! administrator types the computer's name (`confirmed`, checked again by the
//! relay) → `POST /api/machines/{id}/uninstall` `{confirm}` →
//! `Relay::uninstall` sends [`crate::proto::AgentMsg::Uninstall`] and waits
//! for `UninstallDone` → the relay forgets the computer (like "Remove").
//!
//! Helper: [`refusal`] says whether this copy can remove itself; if so it
//! answers, closes the relay connection and exits with [`EXIT_UNINSTALL`].
//! Windows: the service (`host::service`, not inside the helper's
//! kill-on-close job) sees that code and runs [`finish_windows`]: the
//! service is marked for deletion (`sc delete`: gone once it stops), the
//! firewall rule and the Defender exclusion go, and a detached `cmd`
//! ([`cleanup_script`]) removes `Program Files\Farlink` and
//! `ProgramData\Farlink` once the service has exited. Linux: not yet (the
//! helper refuses and names `sudo farlink-host uninstall`). The demo helper
//! only logs and stays.

use std::path::{Path, PathBuf};

/// The helper's exit code for "remove me" (the service does it).
pub const EXIT_UNINSTALL: i32 = 43;

/// Did the administrator type the computer's name? Spaces around it and
/// letter case don't matter; an empty name never matches.
pub fn confirmed(typed: &str, name: &str) -> bool {
    let (typed, name) = (typed.trim(), name.trim());
    !name.is_empty() && typed.to_lowercase() == name.to_lowercase()
}

/// Why this helper can't remove itself, or `None` when it can: on Windows,
/// only the installed program (`<Program Files>\Farlink\farlink-host.exe`,
/// run by the service) can, since the service does the removing.
pub fn refusal(windows: bool, exe: &Path, program_files: &Path) -> Option<String> {
    if !windows {
        return Some(
            "uninstalling from Farlink works on Windows computers only for now: \
             run `sudo farlink-host uninstall` on this computer"
                .into(),
        );
    }
    let installed = program_files.join("Farlink").join("farlink-host.exe");
    // Windows paths: letter case and `\` vs `/` don't matter.
    let plain = |p: &Path| p.to_string_lossy().to_lowercase().replace('/', "\\");
    let same = plain(exe) == plain(&installed);
    (!same).then(|| {
        format!(
            "this Farlink host was not started by its Windows service ({} is not {}): \
             nothing was removed",
            exe.display(),
            installed.display()
        )
    })
}

/// `Program Files` and `ProgramData` of this Windows computer.
pub fn windows_folders() -> (PathBuf, PathBuf) {
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    (pf.into(), pd.into())
}

/// Can the helper running now remove itself? (`None` = yes.)
pub fn refusal_here() -> Option<String> {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return Some(format!("cannot tell where this program is: {e}")),
    };
    refusal(cfg!(windows), &exe, &windows_folders().0)
}

/// The `cmd` script that removes the folders once the service has gone
/// (two tries: the program file stays locked until its process ended).
/// Only folders named `Farlink` are ever removed.
pub fn cleanup_script(folders: &[PathBuf]) -> String {
    let remove: String = folders
        .iter()
        .filter(|f| f.to_string_lossy().rsplit(['\\', '/']).next() == Some("Farlink"))
        .map(|f| format!(" & rmdir /s /q \"{}\" 2>nul", f.display()))
        .collect();
    format!("ping -n 4 127.0.0.1 >nul{remove} & ping -n 6 127.0.0.1 >nul{remove}")
}

/// The service's part on Windows (it runs as SYSTEM): everything
/// `farlink-host uninstall` does, then the folders (after it exits).
#[cfg(windows)]
pub fn finish_windows() -> anyhow::Result<()> {
    use anyhow::Context;
    use std::os::windows::process::CommandExt;
    let (pf, pd) = windows_folders();
    // Silent: every program runs without a window (the service is in
    // session 0 anyway), and nothing tells the person at the computer.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    log::warn!("uninstalling the Farlink host on the administrator's order");
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    for step in crate::install::host_windows_self_uninstall_plan(&pf, &pd) {
        let crate::install::Step::Run { program, args, .. } = step else {
            continue;
        };
        match std::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .current_dir(&system)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(out) => log::info!(
                "uninstall: {program} {} → {} {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stdout).trim()
            ),
            Err(e) => log::warn!("uninstall: {program} did not start: {e}"),
        }
    }
    let script = cleanup_script(&[pf.join("Farlink"), pd.join("Farlink")]);
    std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
        .raw_arg(format!("/d /c \"{script}\""))
        .current_dir(&system) // not inside a folder about to be removed
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("starting the clean-up")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_computer_name_must_be_typed() {
        assert!(confirmed("Anna's PC", "Anna's PC"));
        assert!(confirmed("  anna's pc ", "Anna's PC"), "case and spaces");
        assert!(!confirmed("Anna", "Anna's PC"));
        assert!(!confirmed("DELETE", "Anna's PC"));
        assert!(!confirmed("", ""), "an empty name never matches");
        assert!(!confirmed(" ", "  "));
    }

    #[test]
    fn only_the_installed_windows_program_removes_itself() {
        let pf = Path::new(r"C:\Program Files");
        let installed = Path::new(r"C:\Program Files\Farlink\farlink-host.exe");
        assert_eq!(refusal(true, installed, pf), None);
        assert_eq!(
            refusal(
                true,
                Path::new(r"c:\program files\farlink\FARLINK-HOST.EXE"),
                pf
            ),
            None,
            "Windows paths ignore case"
        );
        let by_hand = refusal(
            true,
            Path::new(r"C:\Users\a\Downloads\farlink-host.exe"),
            pf,
        );
        assert!(
            by_hand
                .unwrap()
                .contains("not started by its Windows service")
        );
        let linux = refusal(false, Path::new("/opt/farlink/farlink-host"), pf).unwrap();
        assert!(
            linux.contains("Windows computers only")
                && linux.contains("sudo farlink-host uninstall")
        );
    }

    #[test]
    fn the_cleanup_removes_both_folders_twice() {
        let s = cleanup_script(&[
            PathBuf::from(r"C:\Program Files\Farlink"),
            PathBuf::from(r"C:\ProgramData\Farlink"),
        ]);
        assert!(
            s.starts_with("ping -n 4 127.0.0.1 >nul & rmdir /s /q \"C:\\Program Files\\Farlink\""),
            "{s}"
        );
        assert_eq!(
            s.matches(r#"rmdir /s /q "C:\Program Files\Farlink""#)
                .count(),
            2
        );
        assert_eq!(
            s.matches(r#"rmdir /s /q "C:\ProgramData\Farlink""#).count(),
            2
        );
        let odd = cleanup_script(&[PathBuf::from(r"C:\"), PathBuf::from(r"C:\Program Files")]);
        assert!(!odd.contains("rmdir"), "only Farlink folders: {odd}");
    }
}
