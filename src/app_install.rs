//! The desktop app installs itself on Windows. What people download is a
//! bare `farlink.exe`: started from wherever it was saved (Downloads, the
//! Desktop), it copies itself to `%LOCALAPPDATA%\Programs\Farlink\farlink.exe`
//! (per-user: no administrator needed, and the app's own updates can replace
//! it), adds "Farlink" to the Start menu and the Desktop, registers itself
//! under Settings › Apps (`farlink uninstall`), points "Start at login" and
//! Claude Desktop at the installed copy, starts that copy and removes the
//! downloaded file.
//!
//! Not for `--portable`, debug builds, the demo, screenshots, `mcp`, a copy
//! in Program Files (put there by an administrator) or the per-user update
//! copy (`update::user_copy`). Anything that goes wrong leaves the app
//! running from where it is, as before.

use std::path::{Path, PathBuf};

/// Under Settings › Apps and the Start menu.
pub const DISPLAY_NAME: &str = "Farlink";
/// Switch: run from here, never install.
pub const PORTABLE_SWITCH: &str = "portable";
/// Set by the downloaded program for the installed one it starts: the
/// downloaded file, to remove once it has closed.
pub const INSTALLED_FROM_ENV: &str = "FARLINK_INSTALLED_FROM";
/// Tests: install even from a debug build (otherwise development builds
/// would install themselves).
pub const IN_DEBUG_ENV: &str = "FARLINK_INSTALL_IN_DEBUG";
/// A downloaded file that could not be removed (still running, e.g. as
/// Claude Desktop's `farlink mcp`) is moved here and removed on a later start.
#[cfg_attr(not(windows), allow(dead_code))]
const LEFT_OVER: &str = "downloaded.old.exe";

/// `%LOCALAPPDATA%\Programs\Farlink` (where per-user programs go).
pub fn install_dir() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join("Programs").join(DISPLAY_NAME))
}

/// The installed program.
pub fn installed_exe() -> Option<PathBuf> {
    Some(install_dir()?.join("farlink.exe"))
}

/// What a start of the app does.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    /// Run from here (installed already, or not to be installed).
    Here,
    /// Copy this program into place, then start the installed one.
    Install,
    /// A newer version is installed: start it and leave it as it is.
    RunInstalled,
}

/// `me` = this program, `installed` = [`installed_exe`] and the version it
/// answers (None = not there or not answering), `own` = this version,
/// `skip` = not to be installed (see the module doc).
pub fn start_choice(
    me: &Path,
    installed: &Path,
    installed_version: Option<&str>,
    own: &str,
    skip: bool,
) -> Start {
    if skip || same_path(me, installed) || same_folder(me, installed) {
        return Start::Here;
    }
    match installed_version {
        Some(v) if crate::version::is_newer(v, own) => Start::RunInstalled,
        _ => Start::Install,
    }
}

/// Windows paths ignore case (and `canonicalize` adds `\\?\`, so compare
/// the plain text).
fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let (a, b) = (split_name(a).0, split_name(b).0);
    !a.is_empty() && a.to_lowercase() == b.to_lowercase()
}

/// Folder and file name, splitting on either slash (Windows paths are
/// tested on Linux too).
fn split_name(file: &Path) -> (String, String) {
    let text = file.to_string_lossy();
    match text.rfind(['\\', '/']) {
        Some(i) => (text[..i].to_string(), text[i + 1..].to_string()),
        None => (String::new(), text.into_owned()),
    }
}

/// Under `C:\Program Files` (or the x86 one): someone installed it there on
/// purpose, for everyone.
pub fn in_program_files(exe: &Path, program_files: &[PathBuf]) -> bool {
    let exe = exe.to_string_lossy().to_lowercase();
    program_files.iter().any(|p| {
        let p = p.to_string_lossy().to_lowercase();
        !p.is_empty() && exe.starts_with(&format!("{}\\", p.trim_end_matches('\\')))
    })
}

/// Only a file that is plainly a downloaded Farlink app is ever removed.
pub fn removable_download(file: &Path) -> bool {
    let name = split_name(file).1.to_lowercase();
    name.starts_with("farlink") && name.ends_with(".exe")
}

/// The app's icon as a Windows `.ico` (PNG entries, 16–256 px) for the
/// shortcuts and Settings › Apps: the program file itself has none.
pub fn icon_file() -> Vec<u8> {
    let sizes = [16u32, 24, 32, 48, 64, 256];
    let pngs: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let mut out = Vec::new();
            let mut enc = png::Encoder::new(&mut out, s, s);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().expect("png header");
            w.write_image_data(&crate::tray::icon::rgba(s))
                .expect("png data");
            drop(w);
            out
        })
        .collect();
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&s, png) in sizes.iter().zip(&pngs) {
        let side = if s >= 256 { 0 } else { s as u8 };
        ico.extend_from_slice(&[side, side, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for png in &pngs {
        ico.extend_from_slice(png);
    }
    ico
}

/// At the start of the app, before anything else (see the module doc). Exits
/// the process when the installed copy was started instead.
pub fn at_start(skip: bool) {
    #[cfg(windows)]
    win::at_start(skip);
    #[cfg(not(windows))]
    let _ = skip;
}

/// Removing the downloaded program, still going on (see [`finish`]).
static CLEANUP: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

/// Before the process exits early (another app runs already): let the
/// removal of the downloaded program finish first (≤ 15 s).
pub fn finish() {
    if let Some(job) = CLEANUP.lock().unwrap().take() {
        let _ = job.join();
    }
}

/// `farlink uninstall` (Settings › Apps).
pub fn uninstall() -> anyhow::Result<()> {
    #[cfg(windows)]
    return win::uninstall();
    #[cfg(not(windows))]
    anyhow::bail!("only the Windows app installs itself: nothing to uninstall here")
}

#[cfg(windows)]
mod win {
    use super::*;
    use anyhow::{Context, Result};
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Farlink";

    pub fn at_start(skip: bool) {
        let (Ok(me), Some(installed)) = (std::env::current_exe(), installed_exe()) else {
            return;
        };
        if same_path(&me, &installed) {
            installed_start(&installed);
            return;
        }
        let program_files: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
            .iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .collect();
        let copy = crate::update::user_copy();
        let skip = skip
            || in_program_files(&me, &program_files)
            || copy.is_some_and(|c| same_path(&me, &c));
        let installed_version = if skip || !installed.is_file() {
            None
        } else {
            crate::update::program_version(&installed).ok()
        };
        match start_choice(
            &me,
            &installed,
            installed_version.as_deref(),
            crate::VERSION,
            skip,
        ) {
            Start::Here => return,
            Start::RunInstalled => {}
            Start::Install => {
                if let Err(e) = install(&me, &installed) {
                    log::warn!("installing Farlink: {e:#}; running from {}", me.display());
                    return;
                }
            }
        }
        let mut cmd = std::process::Command::new(&installed);
        cmd.args(std::env::args_os().skip(1))
            .env(INSTALLED_FROM_ENV, &me)
            .env_remove(crate::update::LAUNCHER_ENV);
        match cmd.spawn() {
            Ok(_) => std::process::exit(0),
            Err(e) => log::warn!("starting {}: {e}", installed.display()),
        }
    }

    /// The installed program starts: tidy up after the downloaded one, keep
    /// the version in Settings › Apps current (the app updates itself).
    fn installed_start(installed: &Path) {
        let dir = installed.parent().expect("has a folder").to_path_buf();
        let _ = std::fs::remove_file(dir.join(LEFT_OVER));
        // Only while registered (not after `uninstall`, or for a copy put
        // there by hand).
        if registered() {
            let _ = set_value(UNINSTALL_KEY, "DisplayVersion", crate::VERSION);
        }
        let Some(from) = std::env::var_os(INSTALLED_FROM_ENV).map(PathBuf::from) else {
            return;
        };
        // Not for the programs this one starts (restarts, updates).
        // SAFETY: still at the very start of main, before any other thread.
        unsafe { std::env::remove_var(INSTALLED_FROM_ENV) };
        if !removable_download(&from) || same_path(&from, installed) {
            return;
        }
        let job = std::thread::spawn(move || {
            // The downloaded program exits right after starting this one.
            for _ in 0..30 {
                if std::fs::remove_file(&from).is_ok() || !from.exists() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            // Still running (Claude Desktop's `farlink mcp`): a running
            // program may be moved, not removed.
            if let Err(e) = std::fs::rename(&from, dir.join(LEFT_OVER)) {
                log::warn!("could not remove {}: {e}", from.display());
            }
        });
        *CLEANUP.lock().unwrap() = Some(job);
    }

    fn install(me: &Path, installed: &Path) -> Result<()> {
        let dir = installed.parent().expect("has a folder");
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let bytes = std::fs::read(me).with_context(|| format!("reading {}", me.display()))?;
        crate::update::replace_exe(installed, &bytes)?;
        let icon = dir.join("farlink.ico");
        if let Err(e) = std::fs::write(&icon, icon_file()) {
            log::warn!("writing {}: {e}", icon.display());
        }
        // Shortcuts use COM: on a thread of its own, so the window code
        // later finds this one as it expects.
        let (exe, ico) = (installed.to_path_buf(), icon.clone());
        let shortcuts = std::thread::spawn(move || {
            for place in shortcut_places() {
                if let Err(e) = shortcut(&place, &exe, &ico) {
                    log::warn!("shortcut {}: {e:#}", place.display());
                }
            }
        });
        let _ = shortcuts.join();
        if let Err(e) = register(installed, &icon, bytes.len()) {
            log::warn!("Settings › Apps entry: {e:#}");
        }
        if let Err(e) = crate::autostart::refresh(installed) {
            log::warn!("start at login: {e:#}");
        }
        crate::claude_desktop::repoint(&crate::claude_desktop::folders(), me, installed);
        Ok(())
    }

    /// Start menu and Desktop.
    fn shortcut_places() -> Vec<PathBuf> {
        let name = format!("{DISPLAY_NAME}.lnk");
        let mut places = Vec::new();
        if let Some(roaming) = dirs::data_dir() {
            places.push(
                roaming
                    .join(r"Microsoft\Windows\Start Menu\Programs")
                    .join(&name),
            );
        }
        if let Some(desktop) = dirs::desktop_dir() {
            places.push(desktop.join(&name));
        }
        places
    }

    fn shortcut(place: &Path, exe: &Path, icon: &Path) -> Result<()> {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            IPersistFile,
        };
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        use windows::core::{HSTRING, Interface};
        if let Some(dir) = place.parent() {
            std::fs::create_dir_all(dir)?;
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(exe.as_os_str()))?;
            if let Some(dir) = exe.parent() {
                link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
            }
            link.SetDescription(&HSTRING::from("See and control your computers"))?;
            link.SetIconLocation(&HSTRING::from(icon.as_os_str()), 0)?;
            link.cast::<IPersistFile>()?
                .Save(&HSTRING::from(place.as_os_str()), true)?;
        }
        Ok(())
    }

    /// Settings › Apps (per user: `HKCU\…\Uninstall\Farlink`).
    fn register(exe: &Path, icon: &Path, size: usize) -> Result<()> {
        let exe_s = exe.to_string_lossy();
        let dir = exe.parent().expect("has a folder").to_string_lossy();
        for (name, value) in [
            ("DisplayName", DISPLAY_NAME.to_string()),
            ("DisplayVersion", crate::VERSION.to_string()),
            ("Publisher", DISPLAY_NAME.to_string()),
            ("DisplayIcon", icon.to_string_lossy().into_owned()),
            ("InstallLocation", dir.into_owned()),
            ("UninstallString", format!("\"{exe_s}\" uninstall")),
            ("QuietUninstallString", format!("\"{exe_s}\" uninstall")),
        ] {
            set_value(UNINSTALL_KEY, name, &value)?;
        }
        for (name, value) in [
            ("NoModify", 1u32),
            ("NoRepair", 1),
            ("EstimatedSize", (size / 1024) as u32),
        ] {
            set_dword(UNINSTALL_KEY, name, value)?;
        }
        Ok(())
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn registered() -> bool {
        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW,
        };
        let (k, n) = (wide(UNINSTALL_KEY), wide("DisplayName"));
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                n.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        rc == 0
    }

    fn set_value(key: &str, name: &str, value: &str) -> Result<()> {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
        let (k, n, v) = (wide(key), wide(name), wide(value));
        let rc = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                n.as_ptr(),
                REG_SZ,
                v.as_ptr().cast(),
                (v.len() * 2) as u32,
            )
        };
        anyhow::ensure!(rc == 0, "writing {name} (error {rc})");
        Ok(())
    }

    fn set_dword(key: &str, name: &str, value: u32) -> Result<()> {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, RegSetKeyValueW};
        let (k, n) = (wide(key), wide(name));
        let rc = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                n.as_ptr(),
                REG_DWORD,
                (&value as *const u32).cast(),
                4,
            )
        };
        anyhow::ensure!(rc == 0, "writing {name} (error {rc})");
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        use crate::instance::{AppLock, AppRequest, AppStart};
        // Close the running app first: its program file is in use.
        let lock_path = crate::instance::app_lock_path(&crate::config::viewer_dir());
        if let Ok(AppStart::Running(_)) = AppLock::take(&lock_path) {
            let _ = AppLock::ask_running(&lock_path, &AppRequest::Quit);
            let _ = AppLock::take_waiting(&lock_path, std::time::Duration::from_secs(15));
        }
        let installed = installed_exe();
        // "Start at login" only when it runs the installed program.
        if let Some(exe) = &installed
            && crate::autostart::is_enabled()
            && crate::autostart::points_at(exe)
        {
            let _ = crate::autostart::set(false, exe);
        }
        for place in shortcut_places() {
            let _ = std::fs::remove_file(place);
        }
        {
            use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
            let k = wide(UNINSTALL_KEY);
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
        }
        // This very program is one of the files: a detached cmd removes the
        // folders once it has exited. Settings and sign-ins stay.
        let mut folders: Vec<PathBuf> = install_dir().into_iter().collect();
        if let Some(copy) = crate::update::user_copy()
            && let Some(bin) = copy.parent()
        {
            folders.push(bin.to_path_buf());
        }
        let mut script = String::from("ping -n 4 127.0.0.1 >nul");
        for f in &folders {
            script.push_str(&format!(" & rmdir /s /q \"{}\"", f.display()));
        }
        std::process::Command::new("cmd.exe")
            .raw_arg(format!("/d /c \"{script}\""))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("starting the clean-up")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTALLED: &str = r"C:\Users\a\AppData\Local\Programs\Farlink\farlink.exe";

    #[test]
    fn a_downloaded_app_installs_itself() {
        let me = Path::new(r"C:\Users\a\Desktop\farlink.exe");
        let installed = Path::new(INSTALLED);
        assert_eq!(
            start_choice(me, installed, None, "0.1.58", false),
            Start::Install
        );
        // An older or the same version installed: replaced.
        assert_eq!(
            start_choice(me, installed, Some("0.1.50"), "0.1.58", false),
            Start::Install
        );
        assert_eq!(
            start_choice(me, installed, Some("0.1.58"), "0.1.58", false),
            Start::Install
        );
        // A newer one installed (it updated itself): just start it.
        assert_eq!(
            start_choice(me, installed, Some("0.1.60"), "0.1.58", false),
            Start::RunInstalled
        );
        assert_eq!(
            start_choice(me, installed, None, "0.1.58", true),
            Start::Here,
            "portable, mcp, demo…"
        );
    }

    #[test]
    fn the_installed_app_runs_as_it_is() {
        let installed = Path::new(INSTALLED);
        let upper = PathBuf::from(INSTALLED.to_uppercase());
        assert_eq!(
            start_choice(&upper, installed, None, "0.1.58", false),
            Start::Here
        );
        // Its own staged update next to it.
        let staged = Path::new(r"C:\Users\a\AppData\Local\Programs\Farlink\farlink.new.exe");
        assert_eq!(
            start_choice(staged, installed, None, "0.1.58", false),
            Start::Here
        );
    }

    #[test]
    fn program_files_count_as_installed() {
        let pf = vec![PathBuf::from(r"C:\Program Files"), PathBuf::new()];
        assert!(in_program_files(
            Path::new(r"C:\Program Files\Farlink\farlink.exe"),
            &pf
        ));
        assert!(!in_program_files(
            Path::new(r"C:\Program Files Old\farlink.exe"),
            &pf
        ));
        assert!(!in_program_files(
            Path::new(r"C:\Users\a\Downloads\farlink.exe"),
            &pf
        ));
    }

    #[test]
    fn only_farlink_programs_are_removed() {
        assert!(removable_download(Path::new(
            r"C:\Users\a\Desktop\farlink.exe"
        )));
        assert!(removable_download(Path::new(
            r"C:\Users\a\Downloads\farlink (1).exe"
        )));
        assert!(!removable_download(Path::new(
            r"C:\Users\a\Desktop\notes.txt"
        )));
        assert!(!removable_download(Path::new(
            r"C:\Users\a\Desktop\other.exe"
        )));
    }

    #[test]
    fn the_icon_file_is_a_valid_ico() {
        let ico = icon_file();
        assert_eq!(&ico[..4], &[0, 0, 1, 0]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(count, 6);
        for i in 0..count {
            let e = &ico[6 + 16 * i..6 + 16 * (i + 1)];
            let size = u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize;
            let off = u32::from_le_bytes(e[12..16].try_into().unwrap()) as usize;
            assert_eq!(&ico[off + 1..off + 4], b"PNG");
            assert!(off + size <= ico.len());
        }
    }
}
