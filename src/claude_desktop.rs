//! "Connect to Claude Desktop" in the app (Settings tab): adds `farlink mcp` (see `mcp.rs`)
//! to Claude Desktop's `claude_desktop_config.json`, so Claude Desktop starts
//! it by itself and works on the computers of the account in use in the app.
//!
//! The entry is `"farlink": { "command": <this program>, "args": ["mcp"] }`:
//! no `--server` and no password, so `mcp::Login::find` follows whatever
//! account the app is signed in to. Everything else in the file is kept.
//!
//! Where Claude Desktop keeps its settings: `<config dir>/Claude` (Windows
//! `%APPDATA%\Claude`, macOS `~/Library/Application Support/Claude`, Linux
//! builds `~/.config/Claude`), and for the Windows Store (MSIX) install
//! `%LOCALAPPDATA%\Packages\Claude_*\LocalCache\Roaming\Claude`. Only folders
//! that exist count: no folder = Claude Desktop isn't installed = a
//! download link instead of the button.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// The settings file's name inside Claude Desktop's folder.
pub const CONFIG_FILE: &str = "claude_desktop_config.json";
/// The key of Farlink's entry under `mcpServers`.
pub const SERVER_KEY: &str = "farlink";

/// Claude Desktop's settings folders on this computer (only those that exist).
pub fn folders() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Some(dir) = dirs::config_dir() {
        found.push(dir.join("Claude"));
    }
    if cfg!(windows)
        && let Some(local) = dirs::data_local_dir()
        && let Ok(entries) = std::fs::read_dir(local.join("Packages"))
    {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("Claude_") {
                found.push(e.path().join("LocalCache").join("Roaming").join("Claude"));
            }
        }
    }
    found.retain(|d| d.is_dir());
    found
}

/// What the app's Settings tab shows: a download link, the button, or "Connected".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    NotConnected,
    Connected,
}

/// Looks at the settings in `folders`.
pub fn state(folders: &[PathBuf]) -> State {
    if folders.is_empty() {
        State::NotInstalled
    } else if folders.iter().any(|d| has_farlink(&d.join(CONFIG_FILE))) {
        State::Connected
    } else {
        State::NotConnected
    }
}

/// The file names a server that runs `farlink mcp` with a Farlink program
/// that is still there (a moved or removed program needs connecting again).
pub fn has_farlink(file: &Path) -> bool {
    let Ok(bytes) = std::fs::read(file) else {
        return false;
    };
    let Ok(cfg) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(servers) = cfg.get("mcpServers").and_then(Value::as_object) else {
        return false;
    };
    servers.values().any(runs_farlink_mcp)
}

fn runs_farlink_mcp(entry: &Value) -> bool {
    let Some(command) = entry.get("command").and_then(Value::as_str) else {
        return false;
    };
    let first_arg = entry
        .get("args")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str);
    let path = Path::new(command);
    let named_farlink = path
        .file_stem()
        .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("farlink"));
    // A bare "farlink" is found on PATH by Claude Desktop: trust it.
    let present = path.components().count() == 1 || path.is_file();
    named_farlink && first_arg == Some("mcp") && present
}

/// Adds (or replaces) Farlink's entry in every folder's settings file,
/// creating the file when there is none yet. A file that isn't a JSON
/// object is left alone and reported, never overwritten.
/// Returns the files written.
pub fn connect(folders: &[PathBuf], exe: &Path) -> Result<Vec<PathBuf>> {
    if folders.is_empty() {
        bail!("Claude Desktop isn't installed on this computer");
    }
    let mut written = Vec::new();
    let mut errors = Vec::new();
    for dir in folders {
        let file = dir.join(CONFIG_FILE);
        match add_entry(&file, exe) {
            Ok(()) => written.push(file),
            Err(e) => errors.push(format!("{}: {e:#}", file.display())),
        }
    }
    if written.is_empty() {
        bail!("{}", errors.join("; "));
    }
    for e in &errors {
        log::warn!("Claude Desktop settings not changed: {e}");
    }
    Ok(written)
}

/// The app moved from `old` to `new` (installed itself): every Farlink entry
/// that ran `old` now runs `new`, so Claude Desktop keeps working. Files that
/// don't name `old` (or aren't JSON) are left as they are. Returns the files
/// changed.
pub fn repoint(folders: &[PathBuf], old: &Path, new: &Path) -> Vec<PathBuf> {
    let mut changed = Vec::new();
    for dir in folders {
        let file = dir.join(CONFIG_FILE);
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let Ok(mut cfg) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(servers) = cfg.get_mut("mcpServers").and_then(Value::as_object_mut) else {
            continue;
        };
        let mut any = false;
        for entry in servers.values_mut() {
            let runs_old = entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|c| same_path(Path::new(c), old));
            if runs_old {
                entry["command"] = Value::String(new.to_string_lossy().into_owned());
                any = true;
            }
        }
        if any {
            match crate::config::save_json(&file, &cfg) {
                Ok(()) => changed.push(file),
                Err(e) => log::warn!("{}: {e:#}", file.display()),
            }
        }
    }
    changed
}

/// Windows paths ignore case.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn add_entry(file: &Path, exe: &Path) -> Result<()> {
    let mut cfg = match std::fs::read(file) {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Value::Object(Map::new()),
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .context("not valid JSON, fix or remove it first")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => return Err(e).context("can't read it"),
    };
    let Some(root) = cfg.as_object_mut() else {
        bail!("not a JSON object");
    };
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers) = servers.as_object_mut() else {
        bail!("\"mcpServers\" is not a JSON object");
    };
    servers.insert(
        SERVER_KEY.into(),
        json!({ "command": exe.to_string_lossy(), "args": ["mcp"] }),
    );
    crate::config::save_json(file, &cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "farlink-claude-{name}-{}",
            crate::util::random_token(6)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn no_folder_means_not_installed() {
        assert_eq!(state(&[]), State::NotInstalled);
        assert!(connect(&[], Path::new("/x/farlink")).is_err());
    }

    #[test]
    fn connecting_keeps_other_settings_and_is_then_seen() {
        let dir = temp_dir("keep");
        let exe = dir.join(if cfg!(windows) {
            "farlink.exe"
        } else {
            "farlink"
        });
        std::fs::write(&exe, b"").unwrap();
        let file = dir.join(CONFIG_FILE);
        std::fs::write(
            &file,
            r#"{"globalShortcut":"Ctrl+Space","mcpServers":{"other":{"command":"npx","args":["x"]}}}"#,
        )
        .unwrap();
        let folders = vec![dir.clone()];
        assert_eq!(state(&folders), State::NotConnected);

        assert_eq!(connect(&folders, &exe).unwrap(), vec![file.clone()]);
        assert_eq!(state(&folders), State::Connected);
        let cfg: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(cfg["globalShortcut"], "Ctrl+Space");
        assert_eq!(cfg["mcpServers"]["other"]["command"], "npx");
        assert_eq!(cfg["mcpServers"]["farlink"]["args"], json!(["mcp"]));
        assert_eq!(
            cfg["mcpServers"]["farlink"]["command"],
            exe.to_string_lossy().as_ref()
        );

        // The program gone: not connected any more, the button comes back.
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(state(&folders), State::NotConnected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_empty_file_is_created() {
        let dir = temp_dir("new");
        connect(&[dir.clone()], Path::new("farlink")).unwrap();
        assert_eq!(state(&[dir.clone()]), State::Connected);
        std::fs::write(dir.join(CONFIG_FILE), "  \n").unwrap();
        connect(&[dir.clone()], Path::new("farlink")).unwrap();
        assert!(has_farlink(&dir.join(CONFIG_FILE)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_moved_app_is_followed() {
        let dir = temp_dir("moved");
        let file = dir.join(CONFIG_FILE);
        let old = dir.join("Desktop").join("farlink.exe");
        let new = dir.join("Programs").join("farlink.exe");
        std::fs::write(
            &file,
            serde_json::to_vec(&json!({"mcpServers": {
                "farlink": {"command": old.to_string_lossy(), "args": ["mcp"]},
                "other": {"command": "npx", "args": ["x"]}
            }}))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            repoint(std::slice::from_ref(&dir), &old, &new),
            vec![file.clone()]
        );
        let cfg: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            cfg["mcpServers"]["farlink"]["command"],
            new.to_string_lossy().as_ref()
        );
        assert_eq!(cfg["mcpServers"]["other"]["command"], "npx");
        // Nothing names the old place any more: nothing written.
        assert!(repoint(std::slice::from_ref(&dir), &old, &new).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_is_never_overwritten() {
        let dir = temp_dir("broken");
        let file = dir.join(CONFIG_FILE);
        std::fs::write(&file, "{ not json").unwrap();
        assert!(connect(&[dir.clone()], Path::new("farlink")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_under_another_name_counts() {
        let dir = temp_dir("other-name");
        std::fs::write(
            dir.join(CONFIG_FILE),
            r#"{"mcpServers":{"remote-pcs":{"command":"farlink","args":["mcp","--server","https://r"]}}}"#,
        )
        .unwrap();
        assert_eq!(state(&[dir.clone()]), State::Connected);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
