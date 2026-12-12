//! Settings files of the three programs.

use crate::quality::Quality;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};

/// Read a JSON file; a missing or broken file gives the default value.
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            log::warn!("ignoring unreadable {}: {e}", path.display());
            T::default()
        }),
        Err(_) => T::default(),
    }
}

/// Write a JSON file atomically (temp file + rename) so a crash never leaves
/// half a file behind.
pub fn save_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", crate::util::random_token(4)));
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    make_private(&tmp, path);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Settings files hold secrets (machine keys, sign-ins, link tokens): only
/// their owner may read them. A file replaced by someone else (root running
/// `farlink-server set-password`) keeps its old owner, so the service can
/// still read it.
#[cfg(unix)]
fn make_private(tmp: &Path, target: &Path) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _ = std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o600));
    if let Ok(old) = std::fs::metadata(target) {
        let _ = std::os::unix::fs::chown(tmp, Some(old.uid()), Some(old.gid()));
    }
}

#[cfg(not(unix))]
fn make_private(_tmp: &Path, _target: &Path) {}

// ---------------------------------------------------------------- host

/// Settings of the helper on a remote machine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostConfig {
    pub server_url: String,
    /// One-time enrolment token from the install link.
    #[serde(default)]
    pub enroll_token: Option<String>,
    /// Identity given by the server after enrolment.
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    /// Id of the installation that wrote this file (see `install_log`); sent
    /// to the relay with the first registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<String>,
}

impl HostConfig {
    pub fn is_enrolled(&self) -> bool {
        self.machine_id.is_some() && self.secret.is_some()
    }
}

/// Where the host keeps its settings.
/// Windows: `%ProgramData%\Farlink\host.json` (only SYSTEM/Administrators).
/// Linux: [`LINUX_HOST_CONFIG`] (system service, root only; the unit sets
/// `FARLINK_HOST_CONFIG` too); installs from before it:
/// `~/.config/farlink/host.json`, seeded from `/etc/farlink/host.json`.
pub fn host_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("FARLINK_HOST_CONFIG") {
        return PathBuf::from(p);
    }
    #[cfg(target_os = "linux")]
    if unsafe { libc::geteuid() } == 0 && Path::new(LINUX_HOST_CONFIG).exists() {
        return PathBuf::from(LINUX_HOST_CONFIG);
    }
    if cfg!(windows) {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        PathBuf::from(base).join("Farlink").join("host.json")
    } else {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("farlink")
            .join("host.json")
    }
}

/// Settings of the Linux helper's system service (`linux_service`).
pub const LINUX_HOST_CONFIG: &str = "/var/lib/farlink/host.json";

/// System-wide seed written by the Linux installer before the system service.
pub const LINUX_HOST_SEED: &str = "/etc/farlink/host.json";

/// Load the host settings, falling back to the installer's seed file.
pub fn load_host_config() -> (PathBuf, HostConfig) {
    let path = host_config_path();
    let mut cfg: HostConfig = load_json(&path);
    if cfg.server_url.is_empty() && cfg!(target_os = "linux") {
        let seed: HostConfig = load_json(Path::new(LINUX_HOST_SEED));
        if !seed.server_url.is_empty() {
            cfg = seed;
        }
    }
    (path, cfg)
}

// ---------------------------------------------------------------- viewer

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewerConfig {
    #[serde(default)]
    pub server_url: String,
    /// Admin session token from signing in (never the password).
    #[serde(default)]
    pub admin_token: Option<String>,
    /// Sign-in name (empty = administrator).
    #[serde(default)]
    pub user_name: String,
    #[serde(default = "app_quality", deserialize_with = "upgrade_quality")]
    pub quality: Quality,
    /// Machines open in view-only mode by default.
    #[serde(default)]
    pub view_only_default: bool,
    /// Temporary links opened in this app (newest first).
    #[serde(default)]
    pub recent_links: Vec<String>,
    /// Check for viewer updates in the background.
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// How remote screens are drawn in their windows (last choice is remembered).
    #[serde(default)]
    pub scale_mode: ScaleMode,
    /// "Start at login" was switched on once (on the first start); after that
    /// only the tray menu changes it.
    #[serde(default)]
    pub autostart_set_up: bool,
    /// Remote computers whose screen windows show only the remote screen
    /// (the controls come back while the mouse rests at the top edge); same
    /// keys as [`ViewerConfig::muted`]. Everyone else's show the controls.
    #[serde(default)]
    pub hidden_controls: std::collections::BTreeSet<String>,
    /// File browser, this computer's side: the folder it was last in and
    /// whether hidden files are shown.
    #[serde(default)]
    pub files_local: FilesSide,
    /// File browser, per remote computer (by machine id): the same.
    #[serde(default)]
    pub files_remote: std::collections::BTreeMap<String, FilesSide>,
    /// Compression last chosen per remote computer (by machine id): pictures
    /// (Auto / JPEG / PNG) or video. Its next connection starts with it; the
    /// other picture settings are shared ([`ViewerConfig::quality`]).
    #[serde(default)]
    pub codec_remote: std::collections::BTreeMap<String, crate::quality::Codec>,
    /// Video became the default compression ([`ViewerConfig::upgraded`] ran).
    #[serde(default)]
    pub video_default: bool,
    /// Remote computers whose sound is not played here (machine id, or
    /// `host:<name>` for temporary links). Everyone else's is.
    #[serde(default)]
    pub muted: std::collections::BTreeSet<String>,
    /// The computer list puts the busiest computers first (mouse and keyboard
    /// use of the last 5 minutes, see `crate::activity`), else sorts by name.
    #[serde(default)]
    pub sort_by_activity: bool,
    /// The other sign-ins this app remembers (other servers, or another
    /// account on the same one); the one in use is `server_url` /
    /// `admin_token` / `user_name`. Switched in the status bar's account menu.
    #[serde(default)]
    pub accounts: Vec<SavedAccount>,
}

/// A sign-in kept for switching to later (the session token, never the password).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedAccount {
    pub server_url: String,
    /// Sign-in name (empty = the built-in administrator).
    #[serde(default)]
    pub user_name: String,
    pub token: String,
    /// The name the server showed for it ("Administrator", "Anna"), for the menu.
    #[serde(default)]
    pub display: String,
    /// Signed in as an administrator (else a person with the simple view).
    #[serde(default)]
    pub admin: bool,
}

impl SavedAccount {
    /// Server address without `https://` and the trailing `/`.
    pub fn host(&self) -> &str {
        self.server_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
    }

    /// "Anna · relay.example.com".
    pub fn label(&self) -> String {
        let who = if !self.display.is_empty() {
            self.display.clone()
        } else if self.user_name.is_empty() {
            "Administrator".into()
        } else {
            self.user_name.clone()
        };
        format!("{who} · {}", self.host())
    }

    fn same(&self, server_url: &str, user_name: &str) -> bool {
        crate::util::normalize_server_url(&self.server_url)
            == crate::util::normalize_server_url(server_url)
            && self.user_name.trim().eq_ignore_ascii_case(user_name.trim())
    }
}

impl ViewerConfig {
    /// Mute `key`'s sound, or play it again. Returns whether it is muted now.
    pub fn toggle_muted(&mut self, key: &str) -> bool {
        if !self.muted.remove(key) {
            self.muted.insert(key.to_string());
        }
        self.muted.contains(key)
    }

    /// Whether `key`'s screen windows hide their controls (shown unless hidden before).
    pub fn controls_hidden(&self, key: &str) -> bool {
        self.hidden_controls.contains(key)
    }

    /// Remember whether `key`'s screen windows hide their controls.
    /// Returns whether that changed anything (so it needs saving).
    pub fn set_controls_hidden(&mut self, key: &str, hidden: bool) -> bool {
        if hidden {
            self.hidden_controls.insert(key.to_string())
        } else {
            self.hidden_controls.remove(key)
        }
    }

    /// Settings saved before video was the default: computers left on Auto
    /// (remembered with any picture setting change, not only the
    /// compression's) start with the default (video) again, once.
    pub fn upgraded(mut self) -> ViewerConfig {
        if !self.video_default {
            self.codec_remote
                .retain(|_, c| *c != crate::quality::Codec::Auto);
            self.video_default = true;
        }
        self
    }

    /// Picture settings to open `machine` with: the shared ones, with that
    /// computer's own compression if one was chosen for it.
    pub fn quality_for(&self, machine: Option<&str>) -> Quality {
        let mut q = self.quality;
        if let Some(c) = machine.and_then(|m| self.codec_remote.get(m)) {
            q.codec = *c;
        }
        q
    }
}

/// What the file browser remembers about one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesSide {
    /// Last folder ("" = none yet).
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub show_hidden: bool,
}

/// How a remote screen is drawn in its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScaleMode {
    /// One remote pixel = one local pixel; the window is sized to the remote
    /// screen, scroll bars if it does not fit, black around it if bigger.
    #[default]
    Original,
    /// Stretch (keeping the aspect ratio) to fill the window.
    Fit,
}

impl ScaleMode {
    pub fn label(self) -> &'static str {
        match self {
            ScaleMode::Original => "Original size",
            ScaleMode::Fit => "Fit to window",
        }
    }
}

fn yes() -> bool {
    true
}

/// What the app starts with: Balanced (video where the helper can).
fn app_quality() -> Quality {
    Quality::preset(crate::quality::Preset::Balanced)
}

/// Saved older presets become the new (sharper, faster) presets.
fn upgrade_quality<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Quality, D::Error> {
    Ok(Quality::deserialize(d)?.upgraded())
}

impl Default for ViewerConfig {
    fn default() -> Self {
        ViewerConfig {
            server_url: String::new(),
            admin_token: None,
            user_name: String::new(),
            quality: app_quality(),
            view_only_default: false,
            recent_links: Vec::new(),
            auto_update: true,
            scale_mode: ScaleMode::default(),
            autostart_set_up: false,
            hidden_controls: Default::default(),
            files_local: Default::default(),
            files_remote: Default::default(),
            codec_remote: Default::default(),
            video_default: true,
            muted: Default::default(),
            sort_by_activity: false,
            accounts: Vec::new(),
        }
    }
}

impl ViewerConfig {
    /// The sign-in in use, as it would be remembered (`display`/`admin` as
    /// the server last said). None when not signed in.
    pub fn current_account(&self, display: &str, admin: bool) -> Option<SavedAccount> {
        let token = self.admin_token.clone()?;
        (!self.server_url.is_empty()).then(|| SavedAccount {
            server_url: self.server_url.clone(),
            user_name: self.user_name.clone(),
            token,
            display: display.to_string(),
            admin,
        })
    }

    /// Put the sign-in in use aside (kept in [`ViewerConfig::accounts`]) so
    /// another one can be signed in: "Add account".
    pub fn set_current_aside(&mut self, display: &str, admin: bool) {
        if let Some(cur) = self.current_account(display, admin) {
            self.remember_account(cur);
        }
        self.admin_token = None;
        self.user_name.clear();
    }

    /// Use the remembered sign-in number `i`; the one in use (if any) takes
    /// its place in the list. False when there is no such account.
    pub fn switch_account(&mut self, i: usize, display: &str, admin: bool) -> bool {
        if i >= self.accounts.len() {
            return false;
        }
        let to = self.accounts.remove(i);
        if let Some(cur) = self.current_account(display, admin) {
            self.accounts.insert(i, cur);
        }
        self.server_url = to.server_url;
        self.user_name = to.user_name;
        self.admin_token = Some(to.token);
        true
    }

    /// A new sign-in is in use: it is no longer one of the others (signing
    /// in again with a remembered account replaces it).
    pub fn signed_in_now(&mut self) {
        let (server, user) = (self.server_url.clone(), self.user_name.clone());
        self.accounts.retain(|a| !a.same(&server, &user));
    }

    fn remember_account(&mut self, a: SavedAccount) {
        self.accounts
            .retain(|o| !o.same(&a.server_url, &a.user_name));
        self.accounts.push(a);
    }
}

impl ViewerConfig {
    pub fn remember_link(&mut self, link: &str) {
        self.recent_links.retain(|l| l != link);
        self.recent_links.insert(0, link.to_string());
        self.recent_links.truncate(8);
    }
}

pub fn viewer_dir() -> PathBuf {
    if let Ok(p) = std::env::var("FARLINK_VIEWER_DIR") {
        return PathBuf::from(p);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("farlink")
}

// ---------------------------------------------------------------- server

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Public address people and machines use, e.g. `https://rd.example.com`.
    pub public_url: String,
    /// Address to listen on: `0.0.0.0:443` with built-in HTTPS, or a local
    /// port behind an HTTPS proxy.
    pub bind: String,
    /// Where the state file lives.
    pub data_dir: PathBuf,
    /// Published program files: `<releases>/<target>/<file>` and
    /// `<releases>/version.txt`.
    pub releases_dir: PathBuf,
    /// HTTPS on `bind` (off: plain HTTP, e.g. behind a proxy or on a LAN).
    #[serde(default)]
    pub tls: Tls,
    /// GitHub repository (`owner/repo`) whose releases this server installs
    /// on its own: itself plus the programs for computers. `None`: manual
    /// updates only (`farlink-server publish`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_from_github: Option<String>,
    /// UDP port of the STUN answerer that lets viewers and helpers connect
    /// directly (peer-to-peer, see `crate::direct`); `0` = direct connections
    /// off, everything goes through this relay.
    #[serde(default = "default_stun_port")]
    pub stun_port: u16,
    /// Public STUN servers (`host:port`) viewers and helpers also ask, to
    /// tell a "hard" NAT (a new port for every destination: hole punching
    /// can't work, so they stay on the relay). Empty: only this relay is
    /// asked, and hard NATs just fail to connect directly after a few seconds.
    /// These servers see the public addresses of viewers and helpers.
    #[serde(default = "default_extra_stun")]
    pub extra_stun_servers: Vec<String>,
    /// How often helpers' control connections are pinged (they count as gone
    /// after three silent pings). Not a setting: `None` =
    /// [`crate::proto::AGENT_PING_SECS`]; tests make it short.
    #[serde(skip)]
    pub agent_ping: Option<std::time::Duration>,
    /// Audit log limits (`<data>/audit/`, see `crate::audit`): total size
    /// (`max_mb`, default 50) and age (`keep_days`, 0 = no age limit).
    #[serde(default)]
    pub audit: crate::audit::AuditSettings,
    /// A person's (role User) control session with no mouse/keyboard use or
    /// file transfer for this long is ended by the relay, so nobody stays
    /// connected to a computer for days. 0 = never. Default 3600 (1 hour).
    #[serde(default = "default_person_idle_secs")]
    pub person_idle_secs: u64,
    /// Automatic updates wait until nobody has had a connection open for this
    /// long: the server's own update (it ends every connection) until nobody
    /// is connected to any computer, a computer's Farlink host until nobody is
    /// connected to that computer. An administrator's "Update now" / "Update"
    /// doesn't wait. 0 = don't wait. Default 900 (15 minutes).
    #[serde(default = "default_update_quiet_secs")]
    pub update_quiet_secs: u64,
}

fn default_person_idle_secs() -> u64 {
    3600
}

fn default_update_quiet_secs() -> u64 {
    900
}

fn default_stun_port() -> u16 {
    crate::stun::DEFAULT_PORT
}

pub fn default_extra_stun() -> Vec<String> {
    vec![
        "stun.cloudflare.com:3478".into(),
        "stun.l.google.com:19302".into(),
    ]
}

/// Where the server's HTTPS certificate comes from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Tls {
    /// Plain HTTP.
    #[default]
    Off,
    /// Let's Encrypt, obtained and renewed automatically. Let's Encrypt checks
    /// the domain on port 443, so `bind` must be port 443 (or 443 forwarded to
    /// it) and DNS for `domain` must point here.
    Auto {
        domain: String,
        /// Optional contact address given to Let's Encrypt.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        email: String,
        /// Use the Let's Encrypt test service (certificates browsers don't trust).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        staging: bool,
    },
    /// PEM files you manage yourself (full chain + private key). Read at start.
    Files { cert: PathBuf, key: PathBuf },
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            public_url: "http://127.0.0.1:8470".into(),
            bind: "127.0.0.1:8470".into(),
            data_dir: PathBuf::from("farlink-data"),
            releases_dir: PathBuf::from("farlink-data/releases"),
            tls: Tls::Off,
            update_from_github: None,
            stun_port: crate::stun::DEFAULT_PORT,
            extra_stun_servers: default_extra_stun(),
            agent_ping: None,
            audit: Default::default(),
            person_idle_secs: default_person_idle_secs(),
            update_quiet_secs: default_update_quiet_secs(),
        }
    }
}

pub const SERVER_CONFIG_PATH: &str = "/etc/farlink-server/config.json";

#[cfg(test)]
mod tests {
    #[test]
    fn compression_is_remembered_per_computer() {
        use crate::quality::Codec;
        let mut v = ViewerConfig::default();
        v.quality.codec = Codec::Png;
        v.codec_remote.insert("m1".into(), Codec::Video);
        assert_eq!(v.quality_for(Some("m1")).codec, Codec::Video);
        assert_eq!(
            v.quality_for(Some("m2")).codec,
            Codec::Png,
            "never chosen: the last choice"
        );
        assert_eq!(v.quality_for(None).codec, Codec::Png);
        assert_eq!(v.quality_for(Some("m1")).scale_pct, v.quality.scale_pct);
        let back: ViewerConfig = serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(back, v);
        let old: ViewerConfig = serde_json::from_str(r#"{"server_url":"x"}"#).unwrap();
        assert!(old.codec_remote.is_empty());
    }

    use super::*;

    #[test]
    fn accounts_switch_and_come_back() {
        let mut v = ViewerConfig {
            server_url: "https://a.example.com".into(),
            admin_token: Some("ta".into()),
            ..Default::default()
        };
        assert!(
            !v.switch_account(0, "Administrator", true),
            "nothing to switch to"
        );
        // "Add account": the admin sign-in is put aside, a person signs in on another server.
        v.set_current_aside("Administrator", true);
        assert_eq!(v.admin_token, None);
        assert_eq!(v.accounts.len(), 1);
        v.server_url = "https://b.example.com".into();
        v.user_name = "anna".into();
        v.admin_token = Some("tb".into());
        v.signed_in_now();
        assert_eq!(v.accounts.len(), 1);
        assert_eq!(v.accounts[0].label(), "Administrator · a.example.com");
        // Switch back: anna is remembered in its place.
        assert!(v.switch_account(0, "Anna", false));
        assert_eq!(
            (
                v.server_url.as_str(),
                v.user_name.as_str(),
                v.admin_token.as_deref()
            ),
            ("https://a.example.com", "", Some("ta"))
        );
        assert_eq!(
            v.accounts,
            vec![SavedAccount {
                server_url: "https://b.example.com".into(),
                user_name: "anna".into(),
                token: "tb".into(),
                display: "Anna".into(),
                admin: false,
            }]
        );
        // Signing in again as anna (expired token) does not keep two of her.
        v.set_current_aside("Administrator", true);
        v.server_url = "b.example.com".into();
        v.user_name = "Anna".into();
        v.admin_token = Some("tb2".into());
        v.signed_in_now();
        assert_eq!(v.accounts.len(), 1);
        assert_eq!(v.accounts[0].host(), "a.example.com");
        // Old settings have no list.
        let old: ViewerConfig = serde_json::from_str(r#"{"server_url":"x"}"#).unwrap();
        assert!(old.accounts.is_empty());
        let back: ViewerConfig = serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn muted_computers_are_remembered() {
        let mut v = ViewerConfig::default();
        assert!(v.muted.is_empty(), "every computer is heard at first");
        assert!(v.toggle_muted("m1"));
        assert!(v.muted.contains("m1") && !v.muted.contains("m2"));
        let back: ViewerConfig = serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(back.muted, v.muted);
        assert!(!v.toggle_muted("m1"), "heard again");
        assert!(v.muted.is_empty());
        let old: ViewerConfig = serde_json::from_str(r#"{"server_url":"x"}"#).unwrap();
        assert!(old.muted.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn saved_settings_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::util::unique_temp_dir("farlink-private");
        let p = dir.join("state.json");
        std::fs::write(&p, "{}").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_json(&p, &serde_json::json!({"secret": "x"})).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600,
            "replaced file is owner-only"
        );
        let fresh = dir.join("new.json");
        save_json(&fresh, &1).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_round_trip_and_atomic_write() {
        let dir = crate::util::unique_temp_dir("farlink-cfg");
        let p = dir.join("sub").join("host.json");
        let cfg = HostConfig {
            server_url: "https://rd.example.com".into(),
            enroll_token: Some("t".into()),
            machine_id: None,
            secret: None,
            install_id: None,
        };
        save_json(&p, &cfg).unwrap();
        assert_eq!(load_json::<HostConfig>(&p), cfg);
        let leftovers: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no temp files left");
        assert!(!cfg.is_enrolled());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn server_tls_settings() {
        let old: ServerConfig =
            serde_json::from_str(r#"{"public_url":"https://x","bind":"127.0.0.1:8470","data_dir":"/d","releases_dir":"/d/r"}"#).unwrap();
        assert_eq!(
            old.tls,
            Tls::Off,
            "configs written before built-in HTTPS still load"
        );
        let auto: ServerConfig = serde_json::from_str(
            r#"{"public_url":"https://x","bind":"0.0.0.0:443","data_dir":"/d","releases_dir":"/d/r",
                "tls":{"mode":"auto","domain":"rd.example.com"}}"#,
        )
        .unwrap();
        assert_eq!(
            auto.tls,
            Tls::Auto {
                domain: "rd.example.com".into(),
                email: String::new(),
                staging: false
            }
        );
        let back: ServerConfig =
            serde_json::from_str(&serde_json::to_string(&auto).unwrap()).unwrap();
        assert_eq!(back, auto);
        let files: Tls =
            serde_json::from_str(r#"{"mode":"files","cert":"/c.pem","key":"/k.pem"}"#).unwrap();
        assert_eq!(
            files,
            Tls::Files {
                cert: "/c.pem".into(),
                key: "/k.pem".into()
            }
        );
    }

    #[test]
    fn old_viewer_files_still_load() {
        let v: ViewerConfig = serde_json::from_str(r#"{"server_url":"https://x"}"#).unwrap();
        assert!(v.auto_update);
        assert_eq!(v.quality, Quality::preset(crate::quality::Preset::Balanced));
        assert_eq!(
            v.quality.codec,
            crate::quality::Codec::Video,
            "video by default"
        );
    }

    #[test]
    fn computers_left_on_auto_move_to_video_once() {
        use crate::quality::Codec;
        let old: ViewerConfig = serde_json::from_str(
            r#"{"quality":{"scale_pct":100,"max_fps":30,"codec":"auto","jpeg_quality":75,"color":"optimized"},
                "codec_remote":{"a":"auto","b":"png","c":"video"}}"#,
        )
        .unwrap();
        assert!(!old.video_default);
        let mut v = old.upgraded();
        assert_eq!(v.quality_for(Some("a")).codec, Codec::Video);
        assert_eq!(
            v.quality_for(Some("b")).codec,
            Codec::Png,
            "other choices are kept"
        );
        assert_eq!(v.quality_for(Some("c")).codec, Codec::Video);
        v.codec_remote.insert("a".into(), Codec::Auto);
        let again: ViewerConfig =
            serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(
            again.upgraded().quality_for(Some("a")).codec,
            Codec::Auto,
            "Auto chosen after that stays"
        );
    }

    #[test]
    fn hidden_controls_are_remembered_per_computer() {
        let v: ViewerConfig = serde_json::from_str(r#"{"server_url":"https://x"}"#).unwrap();
        assert!(
            !v.controls_hidden("m1"),
            "controls shown unless hidden before"
        );
        // The old shared switch no longer hides anything.
        let old: ViewerConfig =
            serde_json::from_str(r#"{"server_url":"https://x","hide_controls":true}"#).unwrap();
        assert!(!old.controls_hidden("m1"));

        let mut v = ViewerConfig::default();
        assert!(v.set_controls_hidden("m1", true));
        assert!(
            !v.set_controls_hidden("m1", true),
            "no change, nothing to save"
        );
        assert!(v.set_controls_hidden("host:pc", true));
        assert!(v.controls_hidden("m1") && v.controls_hidden("host:pc"));
        assert!(
            !v.controls_hidden("m2"),
            "other computers keep their controls"
        );
        let mut back: ViewerConfig =
            serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert!(back.controls_hidden("m1") && !back.controls_hidden("m2"));
        assert!(back.set_controls_hidden("m1", false));
        assert!(!back.set_controls_hidden("m1", false));
        assert!(!back.controls_hidden("m1") && back.controls_hidden("host:pc"));
    }

    #[test]
    fn recent_links_are_unique_and_bounded() {
        let mut v = ViewerConfig::default();
        for i in 0..12 {
            v.remember_link(&format!("https://x/g/{i}"));
        }
        v.remember_link("https://x/g/5");
        assert_eq!(v.recent_links.len(), 8);
        assert_eq!(v.recent_links[0], "https://x/g/5");
        assert_eq!(
            v.recent_links
                .iter()
                .filter(|l| *l == "https://x/g/5")
                .count(),
            1
        );
    }
}
