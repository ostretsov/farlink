//! Relay + web admin + install links + update feed (`farlink-server`).
//!
//! * Hosts keep a control WebSocket open (`/ws/agent`); they never accept
//!   incoming connections.
//! * Viewers (desktop app or browser) connect to `/ws/view/{machine}` (admin)
//!   or `/ws/guest/{token}` (temporary link). The relay asks the host to open
//!   a session socket and then pipes the two together, dropping mouse and
//!   keyboard messages for view-only sessions.
//! * Withdrawing or expiring a link ends its sessions immediately.

use crate::config::{ServerConfig, load_json, save_json};
use crate::grants::{Grant, HostInfo, Machine, Role, Store, StoreError, Who};
use crate::proto::{AgentMsg, ConnectedBy, PowerAction, Preview, PreviewShot, SessionMsg};
use crate::update::UpdateInfo;
use crate::util::{now_secs, random_token, sha256_hex};
use anyhow::Result;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{delete, get, post};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot, watch};

const ADMIN_HTML: &str = include_str!("web/admin.html");
const VIEWER_HTML: &str = include_str!("web/viewer.html");
const INSTALL_HTML: &str = include_str!("web/install.html");
const INSTALL_PERSON_HTML: &str = include_str!("web/install-person.html");
const INSTALL_HOST_HTML: &str = include_str!("web/install-host.html");
const INSTALL_APP_HTML: &str = include_str!("web/install-app.html");
const INSTALL_HOST_WINDOWS_HTML: &str = include_str!("web/install-host-windows.html");
const INSTALL_HOST_LINUX_HTML: &str = include_str!("web/install-host-linux.html");
const INSTALL_APP_WINDOWS_HTML: &str = include_str!("web/install-app-windows.html");
const INSTALL_APP_LINUX_HTML: &str = include_str!("web/install-app-linux.html");
const INSTALL_JS: &str = include_str!("web/install.js");
const LOGS_HTML: &str = include_str!("web/logs.html");
const LOGS_JS: &str = include_str!("web/logs.js");
const AUDIT_HTML: &str = include_str!("web/audit.html");
const AUDIT_JS: &str = include_str!("web/audit.js");
const MESSAGE_HTML: &str = include_str!("web/message.html");
const APP_CSS: &str = include_str!("web/app.css");
const ICON_SVG: &str = include_str!("web/icon.svg");
const ADMIN_JS: &str = include_str!("web/admin.js");
const VIEWER_JS: &str = include_str!("web/viewer.js");
const HEADER_HTML: &str = include_str!("web/header.html");
const NAV_JS: &str = include_str!("web/nav.js");
const LIVE_JS: &str = include_str!("web/live.js");

/// The pages of the web admin's top menu, in order: (address, label, hover text).
const NAV_PAGES: [(&str, &str, &str); 5] = [
    ("/", "Computers", "Every computer and how to add one"),
    (
        "/users",
        "Users",
        "Accounts, temporary links and who is connected now",
    ),
    (
        "/logs",
        "Installation logs",
        "What the installer and host updates showed on each computer",
    ),
    (
        "/audit",
        "Audit log",
        "Who connected to which computer and what they did there",
    ),
    (
        "/version",
        "Version",
        "This relay server's version and updates",
    ),
];

/// `html` with its `<!--header-->` replaced by the top bar shared by every
/// page, the menu item for `active` marked as the current page.
fn with_header(html: &str, active: &str) -> String {
    let nav: String = NAV_PAGES
        .iter()
        .map(|(href, label, title)| {
            let current = if *href == active {
                r#" class="active" aria-current="page""#
            } else {
                ""
            };
            // Beside "Users": sessions open now (`/api/events`, live.js);
            // beside "Version": this relay's version.
            let extra = match *href {
                "/users" => {
                    r#"<span class="count hidden" id="navConnected" title="Connected now"></span>"#
                        .to_string()
                }
                "/version" => format!(
                    r#"<small class="ver" title="Relay server version">v{}</small>"#,
                    crate::VERSION
                ),
                _ => String::new(),
            };
            format!(r#"<a href="{href}"{current} title="{title}">{label}{extra}</a>"#)
        })
        .collect::<Vec<_>>()
        .join("\n    ");
    html.replacen("<!--header-->", &HEADER_HTML.replace("<!--nav-->", &nav), 1)
}

/// The admin page (Computers, Users and Version are its parts) and the log pages.
fn page(path: &'static str) -> Html<String> {
    Html(match path {
        "/logs" => with_header(LOGS_HTML, path),
        "/audit" => with_header(AUDIT_HTML, path),
        _ => with_header(ADMIN_HTML, path),
    })
}

/// Files that may be downloaded from the releases folder.
const PUBLISHED_APPS: [&str; 3] = ["farlink-host", "farlink", crate::util::DEB_APP];

struct AgentConn {
    tx: mpsc::UnboundedSender<AgentMsg>,
    conn: String,
    version: String,
    /// Load, memory and disks from the latest heartbeat (memory only).
    stats: Option<crate::sysstat::SystemStats>,
    /// Mouse and keyboard use of the last 5 minutes (memory only).
    activity: Option<crate::activity::Activity>,
    /// Where it connected from (`guard::client_key`), to tell which computers
    /// sit behind the same router (Wake-on-LAN).
    public: Option<String>,
    /// The version this connection was last told to update to (an offer is
    /// made once, when nobody uses the computer: `Relay::offer_updates`).
    offered: Option<String>,
}

/// When connections last ended ([`Relay::quiet_for`]).
#[derive(Default)]
struct LastUse {
    any: Option<Instant>,
    machines: HashMap<String, Instant>,
}

struct Pending {
    machine_id: String,
    tx: oneshot::Sender<WebSocket>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionView {
    pub id: String,
    pub machine_id: String,
    pub who: String,
    pub view_only: bool,
    pub started: u64,
    /// Pictures go straight from the computer to the viewer (peer-to-peer),
    /// not through this relay.
    #[serde(default)]
    pub direct: bool,
    /// Opened by an AI assistant through `farlink mcp`.
    #[serde(default)]
    pub mcp: bool,
    /// Latest round trip between the computer and the viewer (a picture
    /// sent → its ack back), from the host; `None` before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f32>,
    #[serde(skip)]
    pub grant: Option<String>,
    /// Account (user id) that opened it, administrator or user; `None` = the
    /// built-in "admin" or a link.
    #[serde(skip)]
    pub user: Option<String>,
}

struct SessionEntry {
    view: SessionView,
    kill: watch::Sender<Option<String>>,
}

pub struct Relay {
    pub cfg: ServerConfig,
    state_path: PathBuf,
    store: Mutex<Store>,
    agents: Mutex<HashMap<String, AgentConn>>,
    /// CPU and memory of the last 10 minutes per machine (memory only; kept
    /// over a helper restart so the chart just shows a gap).
    load: Mutex<HashMap<String, crate::sysstat::LoadHistory>>,
    pending: Mutex<HashMap<String, Pending>>,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    /// When the last connection ended, per computer and anywhere (memory
    /// only): automatic updates wait for quiet (`Relay::quiet_for`).
    last_use: Mutex<LastUse>,
    /// How many sessions are open right now ("Connected now"), for the
    /// web admin's live count next to "Users" (`/api/events`).
    connected: watch::Sender<usize>,
    sha_cache: Mutex<HashMap<PathBuf, (SystemTime, u64, String)>>,
    update_status: Mutex<crate::server_update::UpdateStatus>,
    /// Wakes the update loop for a check right now.
    pub update_now: tokio::sync::Notify,
    /// UDP port the STUN answerer runs on (0: not running = no direct connections).
    stun_live: std::sync::atomic::AtomicU16,
    /// Preview requests waiting for the host: req -> (machine, answer).
    previews: Mutex<HashMap<u32, (String, oneshot::Sender<Vec<PreviewShot>>)>>,
    preview_seq: AtomicU32,
    /// Restart / shut down orders waiting for the helper's answer:
    /// req -> (machine, error or none). Numbered with `preview_seq`.
    power_waits: Mutex<HashMap<u32, (String, oneshot::Sender<Option<String>>)>>,
    /// Latest preview per machine, shared by everyone looking at it.
    preview_cache: Mutex<HashMap<String, (Instant, Preview)>>,
    /// Updates the administrator asked for, per machine (not saved).
    forced_updates: Mutex<HashMap<String, ForcedUpdate>>,
    /// When the person at a computer last clicked its "Locate" icon (not saved).
    located: Mutex<HashMap<String, Instant>>,
    /// When someone last asked to wake a computer (not saved; cleared when it
    /// comes online).
    waking: Mutex<HashMap<String, Instant>>,
    /// Computers whose helper said it was going to sleep (not saved; cleared
    /// when it connects again).
    asleep: Mutex<HashSet<String>>,
    /// Failed sign-ins per address and name (password guessing brake).
    login_guard: Mutex<crate::guard::LoginGuard>,
    /// Password checks running at once: they are slow on purpose, so a flood
    /// of sign-ins must not take every CPU core.
    login_slots: tokio::sync::Semaphore,
    /// What installers showed on the remote computers (`<data>/install-logs/`).
    pub install_logs: crate::install_log::InstallLogs,
    /// Who connected where and what they did (`<data>/audit/`, see `crate::audit`).
    pub audit: crate::audit::AuditLog,
    /// Disk health readings and their history (`<data>/disk-health.json`).
    disks: Mutex<crate::disk_health::DiskStore>,
    /// UPS readings and their history (`<data>/ups.json`).
    ups: Mutex<crate::ups::UpsStore>,
    /// When each computer is used, 10-minute slots of the last 3 months
    /// (`<data>/activity.sqlite`, its own thread: never blocks).
    pub activity_history: crate::activity_history::History,
}

/// File of [`Relay::ups`] in the data folder.
const UPS_FILE: &str = "ups.json";

/// File of [`Relay::disks`] in the data folder.
const DISK_HEALTH: &str = "disk-health.json";

/// Password checks allowed at the same time.
const LOGIN_SLOTS: usize = 2;
/// Longest password or sign-in name looked at.
const MAX_CREDENTIAL: usize = 1024;

/// An "Update" the administrator pressed for one computer.
#[derive(Clone, Debug)]
struct ForcedUpdate {
    /// Version the helper was told to install.
    version: String,
    asked: Instant,
    /// What went wrong, as reported by the helper.
    error: Option<String>,
}

/// The log a computer's failed updates to `version` go to (`InstallLogs` id).
pub fn update_log_id(machine_id: &str, version: &str) -> String {
    let v: String = version
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    let v = if v.is_empty() {
        "latest".to_string()
    } else {
        v
    };
    let m: String = machine_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(32)
        .collect();
    format!("update-{m}-{v}")
}

/// At most this many helpers send the packets for one "Wake".
const MAX_WAKE_SENDERS: usize = 4;

/// After this long without the helper coming back, "updating" is no longer shown.
const FORCED_UPDATE_WAIT: Duration = Duration::from_secs(180);

/// Previews younger than this are served from the cache.
const PREVIEW_CACHE: Duration = Duration::from_secs(3);
/// How long the relay waits for a host's preview pictures.
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a restart / shut down order waits for the helper's answer.
const POWER_TIMEOUT: Duration = Duration::from_secs(15);
/// … and for one full-size screenshot (a big PNG takes a moment to make and send).
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(30);

pub type Shared = Arc<Relay>;

const UPDATE_STATUS: &str = "update-status.json";

/// Load the saved state or create it. Returns the new admin password when
/// the server starts for the very first time.
pub fn load_or_init_store(path: &std::path::Path) -> Result<(Store, Option<String>)> {
    if path.exists() {
        let store: Store = load_json(path);
        if !store.admin_hash.is_empty() {
            return Ok((store, None));
        }
    }
    let password = random_token(6);
    let store = Store::new(&password, now_secs());
    save_json(path, &store)?;
    Ok((store, Some(password)))
}

impl Relay {
    pub fn new(cfg: ServerConfig) -> Result<(Shared, Option<String>)> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        // Sign-ins, link tokens and the certificate key live here: owner only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) =
                std::fs::set_permissions(&cfg.data_dir, std::fs::Permissions::from_mode(0o700))
            {
                log::warn!("could not make {} private: {e}", cfg.data_dir.display());
            }
        }
        let state_path = cfg.data_dir.join("state.json");
        let (store, first_password) = load_or_init_store(&state_path)?;
        let source = cfg
            .update_from_github
            .clone()
            .filter(|r| !r.trim().is_empty());
        let update_status = crate::server_update::UpdateStatus::load(
            &cfg.data_dir.join(UPDATE_STATUS),
            source,
            now_secs(),
        );
        if let Err(e) = save_json(&cfg.data_dir.join(UPDATE_STATUS), &update_status) {
            log::warn!("saving update status: {e}");
        }
        let install_logs = crate::install_log::InstallLogs::new(cfg.data_dir.join("install-logs"));
        let audit = crate::audit::AuditLog::new(cfg.data_dir.join("audit"), cfg.audit.clone());
        let disks: crate::disk_health::DiskStore = load_json(&cfg.data_dir.join(DISK_HEALTH));
        let ups: crate::ups::UpsStore = load_json(&cfg.data_dir.join(UPS_FILE));
        let activity_history = crate::activity_history::History::open(
            cfg.data_dir.join(crate::activity_history::FILE),
        );
        let relay = Relay {
            activity_history,
            disks: Mutex::new(disks),
            ups: Mutex::new(ups),
            install_logs,
            audit,
            cfg,
            state_path,
            store: Mutex::new(store),
            agents: Mutex::new(HashMap::new()),
            load: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            last_use: Mutex::new(LastUse::default()),
            connected: watch::channel(0).0,
            sha_cache: Mutex::new(HashMap::new()),
            update_status: Mutex::new(update_status),
            update_now: tokio::sync::Notify::new(),
            stun_live: std::sync::atomic::AtomicU16::new(0),
            previews: Mutex::new(HashMap::new()),
            preview_seq: AtomicU32::new(1),
            power_waits: Mutex::new(HashMap::new()),
            preview_cache: Mutex::new(HashMap::new()),
            forced_updates: Mutex::new(HashMap::new()),
            located: Mutex::new(HashMap::new()),
            waking: Mutex::new(HashMap::new()),
            asleep: Mutex::new(HashSet::new()),
            login_guard: Mutex::new(crate::guard::LoginGuard::default()),
            login_slots: tokio::sync::Semaphore::new(LOGIN_SLOTS),
        };
        Ok((Arc::new(relay), first_password))
    }

    /// Change the disk health readings and save them.
    fn with_disks(&self, f: impl FnOnce(&mut crate::disk_health::DiskStore)) {
        let mut d = self.disks.lock().unwrap();
        f(&mut d);
        if let Err(e) = save_json(&self.cfg.data_dir.join(DISK_HEALTH), &*d) {
            log::error!("saving disk health: {e}");
        }
    }

    /// Take a UPS reading; saved when it is worth it.
    fn record_ups(&self, machine: &str, units: Vec<crate::ups::Ups>) {
        let mut u = self.ups.lock().unwrap();
        if u.record(machine, units, now_secs())
            && let Err(e) = save_json(&self.cfg.data_dir.join(UPS_FILE), &*u)
        {
            log::error!("saving UPS readings: {e}");
        }
    }

    /// Forget a removed computer's UPS readings.
    fn forget_ups(&self, machine: &str) {
        let mut u = self.ups.lock().unwrap();
        u.forget(machine);
        if let Err(e) = save_json(&self.cfg.data_dir.join(UPS_FILE), &*u) {
            log::error!("saving UPS readings: {e}");
        }
    }

    /// Forget all failed sign-ins (tests).
    pub fn reset_login_guard(&self) {
        *self.login_guard.lock().unwrap() = crate::guard::LoginGuard::default();
    }

    /// Change the store and save it to disk.
    pub fn with_store<R>(&self, f: impl FnOnce(&mut Store) -> R) -> R {
        let mut store = self.store.lock().unwrap();
        let r = f(&mut store);
        if let Err(e) = save_json(&self.state_path, &*store) {
            log::error!("saving state: {e}");
        }
        r
    }

    pub fn update_status(&self) -> crate::server_update::UpdateStatus {
        self.update_status.lock().unwrap().clone()
    }

    /// Change the update status and save it.
    pub fn set_update_status(&self, f: impl FnOnce(&mut crate::server_update::UpdateStatus)) {
        let mut s = self.update_status.lock().unwrap();
        f(&mut s);
        if let Err(e) = save_json(&self.cfg.data_dir.join(UPDATE_STATUS), &*s) {
            log::warn!("saving update status: {e}");
        }
    }

    fn read_store<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        f(&self.store.lock().unwrap())
    }

    pub fn enroll_token(&self) -> String {
        self.read_store(|s| s.enroll_token.clone())
    }

    pub fn install_url(&self) -> String {
        format!(
            "{}/install/{}",
            self.cfg.public_url.trim_end_matches('/'),
            self.enroll_token()
        )
    }

    pub fn grant_url(&self, token: &str) -> String {
        format!("{}/g/{}", self.cfg.public_url.trim_end_matches('/'), token)
    }

    pub fn is_online(&self, machine_id: &str) -> bool {
        self.agents.lock().unwrap().contains_key(machine_id)
    }

    /// Version published in the releases folder (`version.txt`).
    pub fn release_version(&self) -> Option<String> {
        std::fs::read_to_string(self.cfg.releases_dir.join("version.txt"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| crate::version::Version::parse(s).is_some())
    }

    pub fn release_info(&self, app: &str, target: &str) -> Option<UpdateInfo> {
        if !PUBLISHED_APPS.contains(&app) || !safe_segment(target) {
            return None;
        }
        let version = self.release_version()?;
        let file = crate::util::published_file(app, target)?;
        let path = self.cfg.releases_dir.join(target).join(&file);
        let meta = std::fs::metadata(&path).ok()?;
        let mtime = meta.modified().ok()?;
        let mut cache = self.sha_cache.lock().unwrap();
        let sha = match cache.get(&path) {
            Some((t, len, sha)) if *t == mtime && *len == meta.len() => sha.clone(),
            _ => {
                let sha = sha256_hex(&std::fs::read(&path).ok()?);
                cache.insert(path.clone(), (mtime, meta.len(), sha.clone()));
                sha
            }
        };
        Some(UpdateInfo {
            version,
            sha256: sha,
            size: meta.len(),
            path: format!("/download/{target}/{file}"),
        })
    }

    /// A connection to `machine` just ended (for [`Relay::quiet_for`]).
    fn note_used(&self, machine: &str) {
        let now = Instant::now();
        let mut last = self.last_use.lock().unwrap();
        last.any = Some(now);
        last.machines.insert(machine.to_string(), now);
    }

    /// How long nobody has had a connection open to `machine` (`None`: to
    /// any computer). `None` = someone is connected (or connecting) now;
    /// `Duration::MAX` = nobody since the relay started.
    pub fn quiet_for(&self, machine: Option<&str>) -> Option<Duration> {
        let here = |m: &str| machine.is_none_or(|x| x == m);
        if self
            .sessions
            .lock()
            .unwrap()
            .values()
            .any(|e| here(&e.view.machine_id))
            || self
                .pending
                .lock()
                .unwrap()
                .values()
                .any(|p| here(&p.machine_id))
        {
            return None;
        }
        let last = self.last_use.lock().unwrap();
        let ended = match machine {
            None => last.any,
            Some(m) => last.machines.get(m).copied(),
        };
        Some(ended.map_or(Duration::MAX, |t| t.elapsed()))
    }

    /// Nobody has used `machine` (`None`: any computer) for
    /// `ServerConfig.update_quiet_secs`: an automatic update may go ahead.
    pub fn quiet_enough(&self, machine: Option<&str>) -> bool {
        let need = Duration::from_secs(self.cfg.update_quiet_secs);
        need.is_zero() || self.quiet_for(machine).is_some_and(|q| q >= need)
    }

    /// Tell every connected host that is older than the published version,
    /// once per version, and only while nobody uses its computer (an update
    /// restarts the host and ends its connections). Called every few seconds,
    /// so a busy computer is told once it has been quiet long enough.
    pub fn offer_updates(&self) -> usize {
        let Some(v) = self.release_version() else {
            return 0;
        };
        let older: Vec<String> = self
            .agents
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, a)| {
                crate::version::is_newer(&v, &a.version) && a.offered.as_ref() != Some(&v)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let quiet: Vec<String> = older
            .into_iter()
            .filter(|id| self.quiet_enough(Some(id)))
            .collect();
        let mut agents = self.agents.lock().unwrap();
        let mut n = 0;
        for id in quiet {
            if let Some(a) = agents.get_mut(&id)
                && a.offered.as_ref() != Some(&v)
                && a.tx
                    .send(AgentMsg::UpdateAvailable {
                        version: v.clone(),
                        force: false,
                    })
                    .is_ok()
            {
                a.offered = Some(v.clone());
                log::info!("told {id} to update {} -> {v}", a.version);
                n += 1;
            }
        }
        n
    }

    /// Tell one online helper to install the published version now, even if
    /// it would not do so on its own. Returns that version.
    pub fn force_update(&self, machine_id: &str) -> Result<String, String> {
        let v = self
            .release_version()
            .ok_or("No version is published for computers yet")?;
        let agents = self.agents.lock().unwrap();
        let a = agents.get(machine_id).ok_or("This computer is offline")?;
        if a.version == v {
            return Err(format!("Already running {v}"));
        }
        a.tx.send(AgentMsg::UpdateAvailable {
            version: v.clone(),
            force: true,
        })
        .map_err(|_| "This computer is offline")?;
        let asked = ForcedUpdate {
            version: v.clone(),
            asked: Instant::now(),
            error: None,
        };
        self.forced_updates
            .lock()
            .unwrap()
            .insert(machine_id.to_string(), asked);
        log::info!(
            "administrator asked {machine_id} to update {} -> {v}",
            a.version
        );
        Ok(v)
    }

    /// [`Relay::force_update`] for every online helper older than the
    /// published version (except those already updating).
    pub fn force_update_all(&self) -> usize {
        let Some(v) = self.release_version() else {
            return 0;
        };
        let older: Vec<String> = {
            let agents = self.agents.lock().unwrap();
            agents
                .iter()
                .filter(|(_, a)| crate::version::is_newer(&v, &a.version))
                .map(|(id, _)| id.clone())
                .collect()
        };
        let older: Vec<String> = older
            .into_iter()
            .filter(|id| !self.forced_update_state(id, true).0)
            .collect();
        older
            .iter()
            .filter(|id| self.force_update(id).is_ok())
            .count()
    }

    /// Is "Locate" on?
    pub fn locate_on(&self) -> bool {
        self.read_store(|s| s.locate)
    }

    /// Switches "Locate" on or off and tells every connected helper.
    pub fn set_locate(&self, on: bool) {
        self.with_store(|s| s.locate = on);
        if !on {
            self.located.lock().unwrap().clear();
        }
        for a in self.agents.lock().unwrap().values() {
            let _ = a.tx.send(AgentMsg::Locate { on });
        }
    }

    /// Tells every connected helper the message for everyone as it is now.
    fn tell_announcement(&self) {
        let msg = self.read_store(|s| s.announce_msg());
        for a in self.agents.lock().unwrap().values() {
            let _ = a.tx.send(msg.clone());
        }
    }

    /// Shows a new message to everyone (replacing the one before).
    pub fn set_announcement(
        &self,
        title: &str,
        text: &str,
        read_secs: u32,
    ) -> Result<crate::proto::Announcement, StoreError> {
        let m = self.with_store(|s| s.set_announcement(title, text, read_secs, now_secs()))?;
        log::info!("message for everyone: {}", m.title);
        self.tell_announcement();
        Ok(m)
    }

    /// Stops the message: it closes on every computer.
    pub fn clear_announcement(&self) -> Option<crate::grants::ActiveAnnouncement> {
        let was = self.with_store(|s| s.clear_announcement());
        if was.is_some() {
            log::info!("message for everyone: off");
        }
        self.tell_announcement();
        was
    }

    /// `user` at this computer pressed OK on the message `id`. Every helper
    /// hears it, so the same person's message closes on their other
    /// computers too.
    fn announcement_confirmed(&self, machine_id: &str, id: &str, user: &str) {
        if !self.with_store(|s| s.confirm_announcement(id, user, machine_id, now_secs())) {
            return;
        }
        log::info!("{machine_id}: {user} confirmed the message for everyone");
        self.audit.record(
            crate::audit::Entry::new("announce_confirmed")
                .on(machine_id, &self.computer_name(machine_id))
                .with("person", user)
                .with(
                    "title",
                    self.read_store(|s| {
                        s.announcement
                            .as_ref()
                            .map(|a| a.message.title.clone())
                            .unwrap_or_default()
                    }),
                ),
        );
        self.tell_announcement();
    }

    /// The person at this computer clicked its "Locate" icon.
    fn located(&self, machine_id: &str) {
        if self.read_store(|s| s.locate) {
            log::info!("{machine_id}: Locate icon clicked");
            self.located
                .lock()
                .unwrap()
                .insert(machine_id.to_string(), Instant::now());
        }
    }

    /// Seconds since this computer's "Locate" icon was clicked, while it is
    /// still highlighted.
    fn located_secs(&self, machine_id: &str) -> Option<u64> {
        let mut located = self.located.lock().unwrap();
        located.retain(|_, at| at.elapsed().as_secs() < crate::proto::LOCATE_SHOWN_SECS);
        located.get(machine_id).map(|at| at.elapsed().as_secs())
    }

    /// Wake a sleeping computer: online helpers in its LAN send the
    /// Wake-on-LAN packet (`crate::wake`). Helpers in the same IPv4 network
    /// are asked first; only when there are none, those behind the same
    /// router. Returns the names of the computers that were asked.
    pub fn wake(&self, machine_id: &str) -> Result<Vec<String>, String> {
        let info = self
            .read_store(|s| s.machines.get(machine_id).map(|m| m.wake.clone()))
            .ok_or("Unknown computer")?
            .ok_or(
                "Farlink does not know this computer's network card yet: its Farlink host must be \
                 updated and online once before it can be woken",
            )?;
        if self.is_online(machine_id) {
            return Err("This computer is already online".into());
        }
        let msg = AgentMsg::Wake {
            macs: info.macs.clone(),
            to: info.broadcasts(),
        };
        let senders: Vec<String> = {
            let agents = self.agents.lock().unwrap();
            let mut near: Vec<(crate::wake::Reach, &String, &AgentConn)> = agents
                .iter()
                .filter(|(id, _)| id.as_str() != machine_id)
                .filter_map(|(id, a)| {
                    // Only helpers that report their networks know the message.
                    let nets = crate::wake::own_nets(a.stats.as_ref()?);
                    if nets.is_empty() {
                        return None;
                    }
                    Some((
                        crate::wake::reach(&info, &nets, a.public.as_deref())?,
                        id,
                        a,
                    ))
                })
                .collect();
            near.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
            let best = near.first().map(|n| n.0);
            near.iter()
                .filter(|n| Some(n.0) == best)
                .take(MAX_WAKE_SENDERS)
                .filter(|(_, _, a)| a.tx.send(msg.clone()).is_ok())
                .map(|(_, id, _)| (*id).clone())
                .collect()
        };
        if senders.is_empty() {
            return Err(
                "No computer in its network is online to send the wake signal \
                 (one of the computers in the same LAN must be on and have an updated Farlink host)"
                    .into(),
            );
        }
        self.waking
            .lock()
            .unwrap()
            .insert(machine_id.to_string(), Instant::now());
        let names: Vec<String> = self.read_store(|s| {
            senders
                .iter()
                .map(|id| {
                    s.machines
                        .get(id)
                        .map_or_else(|| id.clone(), |m| m.name.clone())
                })
                .collect()
        });
        log::info!("waking {machine_id} via {}", names.join(", "));
        Ok(names)
    }

    /// Was this offline computer asked to wake up a moment ago?
    fn is_waking(&self, machine_id: &str, online: bool) -> bool {
        let mut waking = self.waking.lock().unwrap();
        waking.retain(|_, at| at.elapsed().as_secs() < crate::wake::WAKE_WAIT_SECS);
        if online {
            waking.remove(machine_id);
            return false;
        }
        waking.contains_key(machine_id)
    }

    /// (`updating`, last error) of an update the administrator asked for.
    fn forced_update_state(&self, machine_id: &str, online: bool) -> (bool, Option<String>) {
        match self.forced_updates.lock().unwrap().get(machine_id) {
            Some(f) => (
                online && f.error.is_none() && f.asked.elapsed() < FORCED_UPDATE_WAIT,
                f.error.clone(),
            ),
            None => (false, None),
        }
    }

    /// Writes a helper's failed update into the computer's logs (one log per
    /// computer and version, so repeated tries add to it: `/logs`).
    pub fn log_update_failure(&self, machine_id: &str, version: &str, error: &str, log: &str) {
        let Some((hostname, os, person)) = self.read_store(|s| {
            s.machines.get(machine_id).map(|m| {
                let people: Vec<String> = m
                    .users
                    .iter()
                    .filter_map(|u| s.users.get(u))
                    .map(|u| u.name.clone())
                    .collect();
                (m.hostname.clone(), m.os.clone(), people.join(", "))
            })
        }) else {
            return;
        };
        let id = update_log_id(machine_id, version);
        let text = if log.trim().is_empty() {
            format!(
                "Update to {} failed\n(this host sends no details)\n\nerror:\n  {error}\n",
                if version.is_empty() {
                    "the published version"
                } else {
                    version
                }
            )
        } else {
            log.to_string()
        };
        let part = crate::install_log::Part {
            source: "update",
            outcome: "failed",
            hostname: &hostname,
            os: &os,
            text: &text,
        };
        if let Err(e) =
            self.install_logs
                .append_for(&id, "", &person, &part, now_secs(), Some(machine_id))
        {
            log::warn!("saving the update log of {machine_id}: {e:#}");
        }
    }

    /// A helper is back with `version` (it was `before`): if updating to it
    /// had failed earlier, its log says that it worked in the end.
    fn log_update_success(&self, machine_id: &str, before: &str, version: &str) {
        let id = update_log_id(machine_id, version);
        if before == version || self.install_logs.read(&id).is_none() {
            return;
        }
        let part = crate::install_log::Part {
            source: "update",
            outcome: "ok",
            text: &format!("Now running {version} (was {before})\n"),
            ..Default::default()
        };
        if let Err(e) = self.install_logs.append(&id, "", "", &part, now_secs()) {
            log::warn!("saving the update log of {machine_id}: {e:#}");
        }
    }

    fn update_failed(&self, machine_id: &str, version: String, error: String) {
        log::warn!("{machine_id} could not update to {version}: {error}");
        let mut forced = self.forced_updates.lock().unwrap();
        let f = forced
            .entry(machine_id.to_string())
            .or_insert_with(|| ForcedUpdate {
                version,
                asked: Instant::now(),
                error: None,
            });
        f.error = Some(error);
    }

    /// End sessions matching `pred`, telling the viewer why.
    pub fn kill_sessions(&self, reason: &str, pred: impl Fn(&SessionView) -> bool) -> usize {
        let sessions = self.sessions.lock().unwrap();
        let mut n = 0;
        for s in sessions.values().filter(|s| pred(&s.view)) {
            let _ = s.kill.send(Some(reason.to_string()));
            n += 1;
        }
        n
    }

    pub fn session_list(&self) -> Vec<SessionView> {
        let mut v: Vec<SessionView> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .map(|s| s.view.clone())
            .collect();
        v.sort_by_key(|s| s.started);
        v
    }

    /// End sessions whose temporary link expired.
    pub fn expire_sessions(&self) -> usize {
        let now = now_secs();
        let expired: Vec<String> = self
            .session_list()
            .into_iter()
            .filter_map(|s| s.grant)
            .filter(|g| self.read_store(|st| st.active_grant(g, now).is_none()))
            .collect();
        if expired.is_empty() {
            return 0;
        }
        self.kill_sessions("This temporary link has expired", |s| {
            s.grant.as_ref().is_some_and(|g| expired.contains(g))
        })
    }

    /// Ask the host for a session socket and wait for it.
    async fn open_session(
        self: &Arc<Self>,
        machine_id: &str,
        view_only: bool,
        shell: bool,
        grant: Option<String>,
        user: Option<String>,
        who: String,
        mcp: bool,
        by: crate::proto::ConnectedBy,
    ) -> std::result::Result<(String, WebSocket, watch::Receiver<Option<String>>), String> {
        let tx = {
            let agents = self.agents.lock().unwrap();
            agents
                .get(machine_id)
                .map(|a| a.tx.clone())
                .ok_or("This computer is offline right now")?
        };
        let session_id = random_token(12);
        let (otx, orx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            session_id.clone(),
            Pending {
                machine_id: machine_id.to_string(),
                tx: otx,
            },
        );
        if tx
            .send(AgentMsg::OpenSession {
                session_id: session_id.clone(),
                view_only,
                shell,
                by,
            })
            .is_err()
        {
            self.pending.lock().unwrap().remove(&session_id);
            return Err("This computer just went offline".into());
        }
        let host = match tokio::time::timeout(Duration::from_secs(20), orx).await {
            Ok(Ok(ws)) => ws,
            _ => {
                self.pending.lock().unwrap().remove(&session_id);
                return Err("The computer did not answer in time".into());
            }
        };
        let (kill_tx, kill_rx) = watch::channel(None);
        let view = SessionView {
            id: session_id.clone(),
            machine_id: machine_id.into(),
            who,
            view_only,
            started: now_secs(),
            direct: false,
            mcp,
            rtt_ms: None,
            grant,
            user,
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.insert(
                session_id.clone(),
                SessionEntry {
                    view,
                    kill: kill_tx,
                },
            );
            self.connected.send_replace(sessions.len());
        }
        Ok((session_id, host, kill_rx))
    }
}

impl Relay {
    /// Small pictures of a machine's screens (from the cache or asked from the
    /// host); with `full`, that one screen at full size (never cached).
    pub async fn preview(
        &self,
        machine_id: &str,
        full: Option<u8>,
    ) -> std::result::Result<Preview, (StatusCode, &'static str)> {
        if full.is_none()
            && let Some((at, p)) = self.preview_cache.lock().unwrap().get(machine_id)
            && at.elapsed() < PREVIEW_CACHE
        {
            return Ok(p.clone());
        }
        let tx = self
            .agents
            .lock()
            .unwrap()
            .get(machine_id)
            .map(|a| a.tx.clone());
        let Some(tx) = tx else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "This computer is offline right now",
            ));
        };
        let req = self.preview_seq.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.previews
            .lock()
            .unwrap()
            .insert(req, (machine_id.to_string(), otx));
        if tx.send(AgentMsg::PreviewRequest { req, full }).is_err() {
            self.previews.lock().unwrap().remove(&req);
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "This computer just went offline",
            ));
        }
        let wait = if full.is_some() {
            SCREENSHOT_TIMEOUT
        } else {
            PREVIEW_TIMEOUT
        };
        let shots = match tokio::time::timeout(wait, orx).await {
            Ok(Ok(shots)) => shots,
            _ => {
                self.previews.lock().unwrap().remove(&req);
                return Err((
                    StatusCode::GATEWAY_TIMEOUT,
                    "The computer did not send a preview",
                ));
            }
        };
        let p = Preview {
            taken: now_secs(),
            shots,
        };
        if full.is_some() {
            return Ok(p);
        }
        self.preview_cache
            .lock()
            .unwrap()
            .insert(machine_id.to_string(), (Instant::now(), p.clone()));
        Ok(p)
    }

    /// Restart or switch off an online computer: its helper runs the system's
    /// command and says whether it was taken. No answer = a helper too old
    /// to know the order.
    pub async fn power(
        &self,
        machine_id: &str,
        action: PowerAction,
    ) -> std::result::Result<(), String> {
        let tx = self
            .agents
            .lock()
            .unwrap()
            .get(machine_id)
            .map(|a| a.tx.clone());
        let Some(tx) = tx else {
            return Err("This computer is offline".into());
        };
        let req = self.preview_seq.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.power_waits
            .lock()
            .unwrap()
            .insert(req, (machine_id.to_string(), otx));
        if tx.send(AgentMsg::Power { req, action }).is_err() {
            self.power_waits.lock().unwrap().remove(&req);
            return Err("This computer just went offline".into());
        }
        let answer = tokio::time::timeout(POWER_TIMEOUT, orx).await;
        self.power_waits.lock().unwrap().remove(&req);
        match answer {
            Ok(Ok(None)) => {
                log::info!(
                    "{machine_id}: {} on the administrator's order",
                    action.name()
                );
                Ok(())
            }
            Ok(Ok(Some(e))) => Err(format!("The computer refused: {e}")),
            _ => Err(
                "The computer did not answer: its Farlink host may be too old for this (update it first)"
                    .into(),
            ),
        }
    }

    /// Start the UPS self-test on an online computer: its helper says
    /// whether it started (the result comes with its next readings).
    pub async fn ups_test(&self, machine_id: &str) -> std::result::Result<(), String> {
        let tx = self
            .agents
            .lock()
            .unwrap()
            .get(machine_id)
            .map(|a| a.tx.clone());
        let Some(tx) = tx else {
            return Err("This computer is offline".into());
        };
        let req = self.preview_seq.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.power_waits
            .lock()
            .unwrap()
            .insert(req, (machine_id.to_string(), otx));
        if tx.send(AgentMsg::UpsTest { req }).is_err() {
            self.power_waits.lock().unwrap().remove(&req);
            return Err("This computer just went offline".into());
        }
        let answer = tokio::time::timeout(POWER_TIMEOUT, orx).await;
        self.power_waits.lock().unwrap().remove(&req);
        match answer {
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(e))) => Err(format!("Not started: {e}")),
            _ => Err(
                "The computer did not answer: its Farlink host may be too old for this (update it first)"
                    .into(),
            ),
        }
    }

    /// Remove the Farlink host from an online computer (`crate::uninstall`):
    /// its helper says whether it is going away. No answer = a helper too old.
    pub async fn uninstall(&self, machine_id: &str) -> std::result::Result<(), String> {
        let tx = self
            .agents
            .lock()
            .unwrap()
            .get(machine_id)
            .map(|a| a.tx.clone());
        let Some(tx) = tx else {
            return Err(
                "This computer is offline: its Farlink host can only be removed while it is online"
                    .into(),
            );
        };
        let req = self.preview_seq.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.power_waits
            .lock()
            .unwrap()
            .insert(req, (machine_id.to_string(), otx));
        if tx.send(AgentMsg::Uninstall { req }).is_err() {
            self.power_waits.lock().unwrap().remove(&req);
            return Err("This computer just went offline".into());
        }
        let answer = tokio::time::timeout(POWER_TIMEOUT, orx).await;
        self.power_waits.lock().unwrap().remove(&req);
        match answer {
            Ok(Ok(None)) => {
                log::info!("{machine_id}: Farlink host uninstalled on the administrator's order");
                Ok(())
            }
            Ok(Ok(Some(e))) => Err(format!("Not uninstalled: {e}")),
            _ => Err(
                "The computer did not answer: its Farlink host may be too old for this (update it first)"
                    .into(),
            ),
        }
    }

    /// Forget a computer the store no longer has: its sessions, numbers,
    /// histories and control connection ("Remove", "Uninstall").
    fn forget_machine(&self, id: &str, why: &str) {
        self.kill_sessions(why, |s| s.machine_id == id);
        self.load.lock().unwrap().remove(id);
        self.with_disks(|d| d.forget(id));
        self.forget_ups(id);
        self.activity_history.forget(id);
        if let Some(a) = self.agents.lock().unwrap().remove(id) {
            let _ = a.tx.send(AgentMsg::Rejected {
                reason: "removed by administrator".into(),
            });
        }
    }

    /// A helper answered a restart / shut down order (only its own count).
    fn power_answered(&self, machine_id: &str, req: u32, error: Option<String>) {
        let mut waits = self.power_waits.lock().unwrap();
        if waits.get(&req).is_some_and(|(m, _)| m == machine_id)
            && let Some((_, tx)) = waits.remove(&req)
        {
            let _ = tx.send(error);
        }
    }

    /// A host answered a preview request (only its own requests count).
    fn preview_arrived(&self, machine_id: &str, req: u32, shots: Vec<PreviewShot>) {
        let mut pending = self.previews.lock().unwrap();
        if pending.get(&req).is_some_and(|(m, _)| m == machine_id)
            && let Some((_, tx)) = pending.remove(&req)
        {
            let _ = tx.send(shots);
        }
    }
}

fn safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 100
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !s.contains("..")
}

pub fn router(relay: Shared) -> Router {
    Router::new()
        .route("/", get(|| async { page("/") }))
        .route("/users", get(|| async { page("/users") }))
        .route("/version", get(|| async { page("/version") }))
        .route(
            "/assets/app.css",
            get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS) }),
        )
        .route(
            "/assets/icon.svg",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "image/svg+xml"),
                        (header::CACHE_CONTROL, "public, max-age=86400"),
                    ],
                    ICON_SVG,
                )
            }),
        )
        .route(
            "/assets/admin.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    ADMIN_JS,
                )
            }),
        )
        .route(
            "/assets/install.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    INSTALL_JS,
                )
            }),
        )
        .route(
            "/assets/viewer.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    VIEWER_JS,
                )
            }),
        )
        .route("/view/{machine}", get(admin_viewer_page))
        .route("/g/{token}", get(guest_page))
        // Never reveal an install link to someone who just guesses the address.
        .route(
            "/install",
            get(|| async {
                message_page(
                    "Install link needed",
                    "Ask the administrator for the install link of this computer.",
                )
            }),
        )
        .route("/app", get(app_download_page))
        .route("/app/{os}", get(app_os_page))
        .route("/install/{token}", get(install_page))
        .route("/install/{token}/host", get(install_host_page))
        .route("/install/{token}/host/{os}", get(install_host_os_page))
        .route("/install/{token}/linux.sh", get(install_linux))
        .route("/install/{token}/windows.ps1", get(install_windows))
        .route(
            "/install/{token}/install-windows.cmd",
            get(install_windows_cmd),
        )
        .route("/install/{token}/log", post(install_log_upload))
        .route("/logs", get(|| async { page("/logs") }))
        .route("/audit", get(|| async { page("/audit") }))
        .route(
            "/assets/live.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    LIVE_JS,
                )
            }),
        )
        .route(
            "/assets/nav.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    NAV_JS,
                )
            }),
        )
        .route(
            "/assets/audit.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    AUDIT_JS,
                )
            }),
        )
        .route(
            "/assets/logs.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    LOGS_JS,
                )
            }),
        )
        .route("/api/install-logs", get(api_install_logs))
        .route("/api/install-logs.zip", get(api_install_logs_zip))
        .route("/api/install-logs/{id}", get(api_install_log))
        .route("/api/audit", get(api_audit))
        .route("/api/audit/files", get(api_audit_files))
        .route("/api/audit/files/{name}", get(api_audit_file))
        .route("/download/{target}/{file}", get(download))
        .route("/api/update", get(api_update))
        .route("/api/login", post(api_login))
        .route("/api/logout", post(api_logout))
        .route("/api/overview", get(api_overview))
        .route("/api/machines/{id}/rename", post(api_rename))
        .route("/api/machines/{id}/notes", post(api_notes))
        .route("/api/machines/{id}/tags", post(api_machine_tags))
        .route("/api/tags", post(api_create_tag))
        .route("/api/tags/{id}", post(api_edit_tag).delete(api_delete_tag))
        .route("/api/machines/{id}", delete(api_remove_machine))
        .route("/api/machines/{id}/users", post(api_machine_users))
        .route("/api/machines/{id}/preview", get(api_preview))
        .route("/api/machines/{id}/screenshot/{index}", get(api_screenshot))
        .route("/api/machines/{id}/update", post(api_update_machine))
        .route("/api/machines/{id}/wake", post(api_wake))
        .route("/api/machines/{id}/restart", post(api_restart))
        .route("/api/machines/{id}/shutdown", post(api_shutdown))
        .route("/api/machines/{id}/ups-test", post(api_ups_test))
        .route("/api/machines/{id}/uninstall", post(api_uninstall))
        .route("/api/machines/{id}/activity", get(api_activity_history))
        .route("/api/machines/{id}/apps", get(api_app_usage))
        .route("/api/machines/update-all", post(api_update_all))
        .route("/api/locate", post(api_locate))
        .route(
            "/api/announcement",
            post(api_announce).delete(api_announce_off),
        )
        .route("/api/admin/password", post(api_admin_password))
        .route("/api/admin/off", post(api_admin_off))
        .route("/api/users", post(api_create_user))
        .route("/api/users/{id}", delete(api_delete_user))
        .route("/api/users/{id}/password", post(api_user_password))
        .route("/api/users/{id}/role", post(api_user_role))
        .route("/api/users/{id}/machines", post(api_user_machines))
        .route("/api/users/{id}/access", post(api_user_access))
        .route("/api/access/ask", post(api_ask_access))
        .route("/api/grants", post(api_create_grant))
        .route("/api/grants/{token}", delete(api_revoke))
        .route("/api/sessions/{id}/end", post(api_end_session))
        .route("/api/events", get(api_events))
        .route("/api/enroll/rotate", post(api_rotate))
        .route("/api/server/check-update", post(api_check_update))
        .route("/api/guest/{token}", get(api_guest_info))
        .route("/ws/agent", get(ws_agent))
        .route("/ws/host-session/{session}", get(ws_host_session))
        .route("/ws/view/{machine}", get(ws_view))
        .route("/ws/guest/{token}", get(ws_guest))
        .layer(axum::middleware::from_fn_with_state(
            relay.clone(),
            no_mcp_for_people,
        ))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(relay)
}

/// What a person signed in through `farlink mcp` is told.
pub const MCP_ADMINS_ONLY: &str = "Farlink for AI assistants (MCP) is for administrators only";

/// `farlink mcp` is for administrators only: an API call that says it comes
/// from it (`net::CLIENT_HEADER`) with a person's sign-in is refused. The
/// sign-in itself (`api_login`) and screen connections (`ws_view`,
/// `client=mcp`) check the same. Like every label this stops the real
/// `farlink mcp`, not a person writing their own program against the API:
/// that one can still do only what the person may do in the app.
async fn no_mcp_for_people(
    State(r): State<Shared>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if client_kind(req.headers()) == "mcp" && matches!(who(&r, req.headers()), Some(Who::User(_))) {
        return mcp_refused();
    }
    next.run(req).await
}

fn mcp_refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": MCP_ADMINS_ONLY})),
    )
        .into_response()
}

/// Browser protections on every answer: no framing (clickjacking), scripts
/// and connections only from this server, no links leaking tokens in the
/// address (`/g/…`, `/install/…`) to other sites, nothing private cached.
async fn security_headers(mut res: Response) -> Response {
    use axum::http::HeaderValue;
    let h = res.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.entry(k).or_insert(HeaderValue::from_static(v));
    };
    set(h, "x-content-type-options", "nosniff");
    set(h, "x-frame-options", "DENY");
    set(h, "referrer-policy", "no-referrer");
    set(
        h,
        "content-security-policy",
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; \
         form-action 'self'; frame-ancestors 'none'",
    );
    set(h, "cache-control", "no-store");
    res
}

/// The client's address, as the connection shows it.
#[derive(Clone, Copy, Debug)]
pub struct ClientAddr(pub std::net::SocketAddr);

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>>
    for ClientAddr
{
    fn connect_info(s: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        ClientAddr(*s.remote_addr())
    }
}

impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, crate::tls::PlainListener>,
    > for ClientAddr
{
    fn connect_info(s: axum::serve::IncomingStream<'_, crate::tls::PlainListener>) -> Self {
        ClientAddr(*s.remote_addr())
    }
}

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, crate::tls::TlsListener>>
    for ClientAddr
{
    fn connect_info(s: axum::serve::IncomingStream<'_, crate::tls::TlsListener>) -> Self {
        ClientAddr(*s.remote_addr())
    }
}

/// Who is knocking, for counting failed sign-ins. Behind a proxy on this
/// same machine the proxy's `X-Forwarded-For` / `X-Real-IP` counts; from
/// anywhere else those headers are ignored (anyone could send them).
fn client_key(ext: &axum::http::Extensions, headers: &HeaderMap) -> String {
    client_ip(ext, headers).map_or_else(|| "unknown".into(), crate::guard::client_key)
}

/// The client's address (a proxy on this machine may name it, see `client_key`).
fn client_ip(ext: &axum::http::Extensions, headers: &HeaderMap) -> Option<std::net::IpAddr> {
    let axum::extract::ConnectInfo(ClientAddr(peer)) =
        ext.get::<axum::extract::ConnectInfo<ClientAddr>>()?;
    if peer.ip().is_loopback() {
        let forwarded = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .or_else(|| headers.get("x-real-ip").and_then(|v| v.to_str().ok()))
            .and_then(|v| v.trim().parse::<std::net::IpAddr>().ok());
        if forwarded.is_some() {
            return forwarded;
        }
    }
    Some(peer.ip())
}

/// What a request came from, for the audit log: "mcp" / "app" (they say so,
/// `net::CLIENT_HEADER`), "browser" (browsers always send these headers on
/// fetches and WebSockets), else unknown. A label only: it grants nothing.
fn client_kind(headers: &HeaderMap) -> &'static str {
    match headers
        .get(crate::net::CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        Some("mcp") => "mcp",
        Some("app") => "app",
        _ if headers.contains_key("origin") || headers.contains_key("sec-fetch-site") => "browser",
        _ => "",
    }
}

impl Relay {
    /// Who is asking, for the audit log.
    fn actor(
        &self,
        who: &Who,
        ext: &axum::http::Extensions,
        headers: &HeaderMap,
    ) -> crate::audit::Actor {
        let (role, name) = match who {
            Who::Admin(None) => ("admin", "admin".to_string()),
            Who::Admin(Some(_)) => ("admin", self.read_store(|s| s.display_name(who))),
            Who::User(_) => ("person", self.read_store(|s| s.display_name(who))),
        };
        crate::audit::Actor {
            role,
            name,
            client: client_kind(headers),
            ip: client_ip(ext, headers)
                .map(|ip| ip.to_string())
                .unwrap_or_default(),
        }
    }

    /// A computer's name now ("" if unknown).
    fn computer_name(&self, id: &str) -> String {
        self.read_store(|s| {
            s.machines
                .get(id)
                .map(|m| m.name.clone())
                .unwrap_or_default()
        })
    }

    /// An audit line for an API call on computer `machine` ("" = none) by
    /// whoever signed this request.
    fn api_entry(
        &self,
        event: &str,
        ext: &axum::http::Extensions,
        headers: &HeaderMap,
        machine: &str,
    ) -> crate::audit::Entry {
        let who = who(self, headers).unwrap_or(Who::BUILT_IN);
        let e = crate::audit::Entry::new(event).by(&self.actor(&who, ext, headers));
        if machine.is_empty() {
            e
        } else {
            e.on(machine, &self.computer_name(machine))
        }
    }
}

/// Background jobs: expire link sessions, prune old links, push updates.
pub fn spawn_housekeeping(relay: Shared) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        let mut last_release = relay.release_version();
        relay.offer_updates();
        let mut n: u64 = 0;
        loop {
            tick.tick().await;
            n += 1;
            relay.expire_sessions();
            kill_lost_access(&relay);
            if n.is_multiple_of(360) {
                relay.with_store(|s| s.prune(now_secs()));
            }
            let release = relay.release_version();
            if release != last_release {
                last_release = release;
                log::info!("new release published; computers update once nobody uses them");
            }
            relay.offer_updates();
        }
    });
}

/// Run the server on an already-bound listener (plain TCP, or TLS from `crate::tls`).
pub async fn serve<L>(relay: Shared, listener: L) -> Result<()>
where
    L: axum::serve::Listener,
    L::Addr: std::fmt::Debug,
    ClientAddr: for<'a> axum::extract::connect_info::Connected<axum::serve::IncomingStream<'a, L>>,
{
    spawn_housekeeping(relay.clone());
    if relay.cfg.stun_port != 0 {
        match tokio::net::UdpSocket::bind(("0.0.0.0", relay.cfg.stun_port)).await {
            Ok(sock) => {
                relay
                    .stun_live
                    .store(relay.cfg.stun_port, Ordering::Relaxed);
                tokio::spawn(crate::stun::serve(sock));
            }
            Err(e) => log::warn!(
                "direct connections off: cannot use UDP port {}: {e}",
                relay.cfg.stun_port
            ),
        }
    }
    if let Some(repo) = relay
        .cfg
        .update_from_github
        .clone()
        .filter(|r| !r.trim().is_empty())
    {
        crate::server_update::spawn(relay.clone(), repo.trim().to_string());
    }
    let public = relay.cfg.public_url.trim().to_lowercase();
    if !public.starts_with("https://")
        && !public.contains("://127.0.0.1")
        && !public.contains("://localhost")
    {
        log::warn!(
            "the public address {} is not https://: passwords, sign-ins and computer keys travel unencrypted. \
             Use HTTPS (--tls-domain or certificate files) unless this is a closed test network",
            relay.cfg.public_url
        );
    }
    axum::serve(
        listener,
        router(relay).into_make_service_with_connect_info::<ClientAddr>(),
    )
    .await?;
    Ok(())
}

// ------------------------------------------------------------------ helpers

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string()
}

/// Signed in as an administrator (the built-in "admin" or an account with
/// the Administrator role)?
fn is_admin(relay: &Relay, headers: &HeaderMap) -> bool {
    who(relay, headers).is_some_and(|w| w.is_admin())
}

fn who(relay: &Relay, headers: &HeaderMap) -> Option<Who> {
    let token = bearer(headers);
    relay.read_store(|s| s.who(&token, now_secs()))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "Please sign in again"})),
    )
        .into_response()
}

fn bad(msg: impl ToString) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": msg.to_string()})),
    )
        .into_response()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn message_page(title: &str, text: &str) -> Html<String> {
    Html(
        MESSAGE_HTML
            .replace("{{TITLE}}", &html_escape(title))
            .replace("{{TEXT}}", &html_escape(text)),
    )
}

/// Viewer page configuration (JSON embedded in the page).
fn viewer_page(cfg: serde_json::Value) -> Html<String> {
    let json = serde_json::to_string(&cfg).unwrap().replace('<', "\\u003c");
    Html(VIEWER_HTML.replace("{{CONFIG}}", &json))
}

// ------------------------------------------------------------------ pages

/// Client page: the desktop app for every system (no install token needed).
async fn app_download_page(State(r): State<Shared>) -> Html<String> {
    Html(install_html(
        InstallView::App,
        &public_base(&r),
        "",
        &shown_version(&r),
    ))
}

/// Client page for one system (`/app/windows`, `/app/linux`).
async fn app_os_page(State(r): State<Shared>, Path(os): Path<String>) -> Response {
    let Some(os) = InstallOs::from_path(&os) else {
        return no_such_system();
    };
    Html(install_html(
        InstallView::AppOn(os),
        &public_base(&r),
        "",
        &shown_version(&r),
    ))
    .into_response()
}

/// The page itself is public (the sign-in token lives in the browser), so it
/// tells nothing about the computer: the script asks for its name signed in.
async fn admin_viewer_page(Path(machine): Path<String>) -> Response {
    if !safe_segment(&machine) {
        return message_page(
            "Not found",
            "This computer is not registered on this server.",
        )
        .into_response();
    }
    viewer_page(json!({"mode": "admin", "machine": machine, "name": ""})).into_response()
}

async fn guest_page(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    let now = now_secs();
    let info = r.read_store(|s| {
        s.active_grant(&token, now).map(|g| {
            let name = s
                .machines
                .get(&g.machine_id)
                .map(|m| m.name.clone())
                .unwrap_or_default();
            (name, g.view_only, g.expires, g.label.clone())
        })
    });
    match info {
        Some((name, view_only, expires, label)) => viewer_page(json!({
            "mode": "guest", "token": token, "name": name, "view_only": view_only,
            "expires": expires, "label": label,
        }))
        .into_response(),
        None => message_page("Link not available", "This link has expired or the access was withdrawn. Ask the administrator for a new one.")
            .into_response(),
    }
}

/// The general install link or a person's own install link.
fn valid_enroll(r: &Relay, token: &str) -> bool {
    r.read_store(|s| s.enroll_owner(token).is_some())
}

/// What an install page shows. `All` = the general install link: a Host
/// section (give access to this PC) and a Client section (the app); each
/// has its own page, and each system in it a page of its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InstallView {
    All,
    Host,
    HostOn(InstallOs),
    App,
    AppOn(InstallOs),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InstallOs {
    Windows,
    Linux,
}

impl InstallOs {
    /// The last part of `/install/{token}/host/{os}` and `/app/{os}`.
    pub fn from_path(s: &str) -> Option<InstallOs> {
        match s {
            "windows" => Some(InstallOs::Windows),
            "linux" | "ubuntu" => Some(InstallOs::Linux),
            _ => None,
        }
    }
}

/// An install page (pure): the shared page with the hero (icon, name,
/// version) and the view's sections. `token` = the install link's token
/// (unused by the Client pages).
pub fn install_html(view: InstallView, server: &str, token: &str, version: &str) -> String {
    let own = |href: &str| format!(r#"<a class="own" href="{href}">Open as its own page ↗</a>"#);
    let (title, narrow, body) = match view {
        InstallView::All => (
            "Install Farlink",
            false,
            format!(
                "  <div class=\"grid2 sides\">\n{}{}  </div>\n  <p class=\"muted footnote\">This is the general install \
                 link: computers installed with it appear in the administrators' list. For a person's own computer, \
                 send them their personal link from the Users page instead.</p>\n",
                INSTALL_HOST_HTML.replace("{{OWN_PAGE}}", &own("/install/{{TOKEN}}/host")),
                INSTALL_APP_HTML.replace("{{OWN_PAGE}}", &own("/app")),
            ),
        ),
        InstallView::Host => (
            "Give access to this PC · Farlink",
            true,
            INSTALL_HOST_HTML.replace("{{OWN_PAGE}}", ""),
        ),
        InstallView::App => (
            "Connect to remote PCs · Farlink",
            true,
            INSTALL_APP_HTML.replace("{{OWN_PAGE}}", ""),
        ),
        InstallView::HostOn(InstallOs::Windows) => (
            "Give access to this Windows PC · Farlink",
            true,
            INSTALL_HOST_WINDOWS_HTML.into(),
        ),
        InstallView::HostOn(InstallOs::Linux) => (
            "Give access to this Ubuntu PC · Farlink",
            true,
            INSTALL_HOST_LINUX_HTML.into(),
        ),
        InstallView::AppOn(InstallOs::Windows) => {
            ("Farlink for Windows", true, INSTALL_APP_WINDOWS_HTML.into())
        }
        InstallView::AppOn(InstallOs::Linux) => {
            ("Farlink for Ubuntu", true, INSTALL_APP_LINUX_HTML.into())
        }
    };
    install_shell(title, narrow, &body, server, token, version)
}

/// The shared page around an install page's sections. Values go in after the
/// sections, so the sections' own placeholders are filled too.
fn install_shell(
    title: &str,
    narrow: bool,
    body: &str,
    server: &str,
    token: &str,
    version: &str,
) -> String {
    INSTALL_HTML
        .replace("{{TITLE}}", title)
        .replace(
            "{{MAIN_CLASS}}",
            if narrow { "install narrow" } else { "install" },
        )
        .replace("{{BODY}}", body)
        .replace("{{SERVER}}", &html_escape(server))
        .replace("{{TOKEN}}", &html_escape(token))
        .replace("{{VERSION}}", &html_escape(version))
}

/// A person's own install link: one page written for them (who it is for,
/// what it means for them), whichever part of the link they open.
pub fn install_person_html(name: &str, server: &str, token: &str, version: &str) -> String {
    install_shell(
        "Set up Farlink on your computer",
        false,
        INSTALL_PERSON_HTML,
        server,
        token,
        version,
    )
    // Last, so a name can't bring in the other placeholders.
    .replace("{{NAME}}", &html_escape(name))
}

fn public_base(r: &Relay) -> String {
    r.cfg.public_url.trim_end_matches('/').to_string()
}

fn shown_version(r: &Relay) -> String {
    r.release_version().unwrap_or_else(|| crate::VERSION.into())
}

fn no_such_system() -> Response {
    (
        StatusCode::NOT_FOUND,
        message_page(
            "Not found",
            "There are instructions for Windows and Ubuntu only.",
        ),
    )
        .into_response()
}

/// An install link's page: `None` = not a valid link (404); a person's own
/// link always gets their page.
fn install_link_page(r: &Relay, token: &str, view: InstallView) -> Response {
    let person = r.read_store(|s| match s.enroll_owner(token) {
        None => None,
        Some(owner) => Some(
            owner
                .and_then(|id| s.users.get(&id))
                .filter(|u| u.role == Role::User)
                .map(|u| u.name.clone()),
        ),
    });
    let Some(person) = person else {
        return (
            StatusCode::NOT_FOUND,
            message_page(
                "Install link not valid",
                "It may have been replaced by a newer one. Ask your administrator for a fresh install link.",
            ),
        )
            .into_response();
    };
    let (base, version) = (public_base(r), shown_version(r));
    Html(match person {
        Some(name) => install_person_html(&name, &base, token, &version),
        None => install_html(view, &base, token, &version),
    })
    .into_response()
}

/// The general install link: Host and Client sections.
async fn install_page(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    install_link_page(&r, &token, InstallView::All)
}

/// Host section only, for someone who just has to install the host.
async fn install_host_page(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    install_link_page(&r, &token, InstallView::Host)
}

/// Host instructions for one system.
async fn install_host_os_page(
    State(r): State<Shared>,
    Path((token, os)): Path<(String, String)>,
) -> Response {
    let Some(os) = InstallOs::from_path(&os) else {
        return no_such_system();
    };
    install_link_page(&r, &token, InstallView::HostOn(os))
}

pub fn linux_script(server: &str, token: &str) -> String {
    format!(
        r#"#!/bin/sh
# Farlink host installer for Ubuntu (X11 desktop): a root system service that
# follows the sign-in screen and whoever is signed in.
# What it shows is also sent to the server as this computer's installation log
# (the sudo password is typed straight to sudo and never part of it).
SERVER='{server}'
TOKEN='{token}'
ID=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || echo "$(date +%s)-$$-farlink")
HOST=$(uname -n 2>/dev/null | tr -cd 'A-Za-z0-9._-')
LOG=$(mktemp)
report() {{
  curl -fsS -m 15 -o /dev/null -H 'Content-Type: text/plain; charset=utf-8' --data-binary @"$2" \
    "$SERVER/install/$TOKEN/log?id=$ID&source=script&outcome=$1&host=$HOST" 2>/dev/null || true
}}
# Shown here and sent at once (live), so the log shows how far it got even
# when something hangs or the computer restarts in the middle.
progress() {{
  echo "$*"
  printf '%s\n' "$*" | curl -fsS -m 5 -o /dev/null -H 'Content-Type: text/plain; charset=utf-8' --data-binary @- \
    "$SERVER/install/$TOKEN/log?id=$ID&source=script&outcome=progress&host=$HOST" 2>/dev/null || true
}}
fail() {{ echo "Install failed: $*" >&2; exit 1; }}
main() {{
  echo "Farlink install $ID on $(uname -n) ($(uname -sm)), run by $(id -un)"
  TARGET=x86_64-unknown-linux-gnu
  case "$(uname -m)" in aarch64|arm64) TARGET=aarch64-unknown-linux-gnu;; esac
  TMP=$(mktemp -d) || fail "could not make a temporary folder"
  progress "Downloading the Farlink host..."
  T=$(date +%s)
  curl -fsSL "$SERVER/download/$TARGET/farlink-host" -o "$TMP/farlink-host" || fail "could not download the host from $SERVER after $(( $(date +%s) - T )) s"
  progress "  downloaded $(( $(wc -c < "$TMP/farlink-host") / 1048576 )) MB in $(( $(date +%s) - T )) s"
  chmod +x "$TMP/farlink-host" || fail "could not make the host runnable"
  USER_NAME="${{SUDO_USER:-$(id -un)}}"
  echo "Desktop user: $USER_NAME"
  if [ "$(id -u)" -ne 0 ]; then SUDO=sudo; else SUDO=; fi
  progress "Starting the host installer (its steps follow)..."
  T=$(date +%s)
  $SUDO "$TMP/farlink-host" install --server "$SERVER" --token "$TOKEN" --user "$USER_NAME" --install-id "$ID" \
    || fail "the host installer stopped with an error after $(( $(date +%s) - T )) s (see above)"
  progress "Host installer finished after $(( $(date +%s) - T )) s."
  rm -rf "$TMP"
  echo "Done."
}}
echo "Install started on $HOST by $(id -un)" > "$LOG"
report started "$LOG"
: > "$LOG"
{{ ( main ); echo $? > "$LOG.status"; }} 2>&1 | tee -a "$LOG"
STATUS=$(cat "$LOG.status" 2>/dev/null || echo 1)
if [ "$STATUS" = 0 ]; then report ok "$LOG"; else report failed "$LOG"; fi
# A copy stays here (install token blanked), easy to send when something failed.
KEEP="${{HOME:-/tmp}}/farlink-install-$(date +%Y-%m-%d_%H-%M-%S).log"
sed "s/$TOKEN/<install-token>/g" "$LOG" > "$KEEP" 2>/dev/null || KEEP=
rm -f "$LOG" "$LOG.status"
if [ "$STATUS" != 0 ]; then
  echo
  echo "Farlink was NOT installed. Your administrator can see what went wrong in the Farlink installation logs."
  if [ -n "$KEEP" ]; then
    echo "The whole log is in $KEEP - send it to your administrator."
    # Open it in a text editor when this is the person's own desktop.
    if [ "$(id -u)" -ne 0 ] && [ -n "$DISPLAY$WAYLAND_DISPLAY" ] && command -v xdg-open >/dev/null 2>&1; then
      xdg-open "$KEEP" >/dev/null 2>&1 &
    fi
  fi
elif [ -n "$KEEP" ]; then
  echo "Installation log: $KEEP"
fi
exit "$STATUS"
"#
    )
}

/// Where the Windows install keeps its logs (install token blanked): one
/// file per install, the newest `WINDOWS_LOGS_KEPT`, readable by
/// administrators once the host is installed (the folder's rights).
const WINDOWS_LOG_DIR: &str = r"Farlink\install-logs";
const WINDOWS_LOGS_KEPT: usize = 20;
/// No install window closes sooner than this after its last words.
const WINDOWS_CLOSE_SECS: u32 = 60;
/// A failed install's window stays this long.
const WINDOWS_FAILED_SECS: u32 = 120;
/// Exit code of PowerShell when the install failed and the person was told
/// (log in Notepad, window waited): `install-farlink.cmd` then adds nothing.
const WINDOWS_EXPLAINED: u32 = 3;

/// The PowerShell that fetches and runs `windows.ps1` in an elevated window
/// (from `install-farlink.cmd`, or `windows.ps1` asking for administrator
/// permission). When even that fails (relay unreachable, the script cut off),
/// the error is shown, kept as a log, opened in Notepad, and the window stays
/// for [`WINDOWS_CLOSE_SECS`] instead of vanishing. Exit code 3 = failed
/// and explained ([`WINDOWS_EXPLAINED`]).
pub fn windows_fetch_script(server: &str, token: &str) -> String {
    let mark = crate::install_log::TOKEN_MARK;
    format!(
        r#"$ErrorActionPreference = 'Stop'
try {{
  [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
  iex (irm '{server}/install/{token}/windows.ps1')
}} catch {{
  $text = ("Farlink install on $env:COMPUTERNAME ($([Environment]::OSVersion.VersionString)), " + (Get-Date -Format 'yyyy-MM-dd HH:mm:ss') + "`r`n" +
    "Could not get or start the installer from {server}: $($_.Exception.Message)`r`n$($_.InvocationInfo.PositionMessage)").Replace('{token}', '{mark}')
  Write-Host ''
  Write-Host $text -ForegroundColor Red
  Write-Host ''
  Write-Host 'Farlink was NOT installed.'
  try {{
    if ($env:FARLINK_CMD_LOG -and (Test-Path $env:FARLINK_CMD_LOG)) {{
      # install-farlink.cmd started this: its checks are in that log already.
      $file = $env:FARLINK_CMD_LOG
      Add-Content -Path $file -Value $text -Encoding UTF8 -ErrorAction Stop
    }} else {{
      $dir = Join-Path $env:ProgramData '{dir}'
      New-Item -ItemType Directory -Force $dir | Out-Null
      $file = Join-Path $dir ('farlink-install-' + (Get-Date -Format 'yyyy-MM-dd_HH-mm-ss') + '.log')
      Set-Content -Path $file -Value $text -Encoding UTF8 -ErrorAction Stop
    }}
    Write-Host "The log opens in Notepad ($file): please send it to your administrator."
    Start-Process notepad.exe -ArgumentList "`"$file`""
  }} catch {{ }}
  Write-Host 'This window closes by itself in {secs} seconds.'
  Start-Sleep -Seconds {secs}
  # 3 = explained already (install-farlink.cmd adds nothing).
  exit 3
}}
"#,
        dir = WINDOWS_LOG_DIR,
        secs = WINDOWS_CLOSE_SECS,
    )
}

/// PowerShell functions for `windows.ps1`: what the installation log says
/// about this computer, so a failed install can be understood from the log
/// alone (antivirus programs, Defender, PowerShell limits, proxy, the
/// server's certificate as this computer sees it, an earlier Farlink).
/// `Checks` runs before anything is changed, `After-Failure` when it failed.
/// Every check stands alone: one that fails says so and the rest go on.
/// Uses `$server`, `$pf`, `$dl`, `$started` and `Took` from the script.
const WINDOWS_CHECKS_PS: &str = r#"# Names of security programs seen getting in the way of programs like Farlink.
$securityNames = 'AVG|Avast|\b360\b|McAfee|Norton|Symantec|Kaspersky|ESET|Bitdefender|Sophos|Trend Micro|Malwarebytes|Panda|Webroot|Comodo|Avira|F-Secure|G DATA|Reason|\bRAV\b|CleanPro|Total Security|Internet Security|Antivirus|Anti-Virus|Endpoint|Dr\.Web|Quick Heal|ZoneAlarm|CrowdStrike|SentinelOne|Cylance|Carbon Black'
$securityProcesses = '^(AVG\w*|avgsvc\w*|Avast\w*|asw\w+|360Tray|360sd|360rp|ZhuDongFangYu|QHActiveDefense|mcshield|mfe\w+|McAPExe|NortonSecurity|ns|ccSvcHst|avp|avpui|ekrn|egui|bdagent|bdservicehost|vsserv|Sophos\w*|SavService|MBAMService|mbamtray|PSANHost|WRSA|cmdagent|avguard|Avira\w*|fsav\w*|AVKService|rsEngineSvc|rsWSC|rsClientSvc|RAV\w*|CleanPro\w*|SentinelAgent|CSFalconService|CylanceSvc|MsMpEng|MsSense)$'
function Check($title, [scriptblock]$block) {
  try {
    $got = @(& $block)
    if (-not $got) { $got = @('-') }
    foreach ($line in $got) { "  " + $title + ': ' + $line }
  } catch {
    "  " + $title + ': could not check (' + $_.Exception.Message + ')'
  }
}
function Farlink-Detections {
  $found = @(Get-MpThreatDetection -ErrorAction Stop | Where-Object { ($_.Resources -join ' ') -match 'farlink' })
  if (-not $found) { return 'none' }
  $names = @{}
  Get-MpThreat -ErrorAction SilentlyContinue | ForEach-Object { $names[[string]$_.ThreatID] = $_.ThreatName }
  foreach ($d in $found) {
    "$($d.InitialDetectionTime) $($names[[string]$d.ThreatID]), removed: $($d.ActionSuccess), " + (($d.Resources | Where-Object { $_ -match 'farlink' }) -join ', ')
  }
}
function Server-Certificate {
  $u = [uri]$server
  if ($u.Scheme -ne 'https') { return 'plain http, no certificate' }
  $tcp = New-Object Net.Sockets.TcpClient
  try {
    $tcp.ReceiveTimeout = 5000
    $tcp.SendTimeout = 5000
    if (-not $tcp.ConnectAsync($u.Host, $u.Port).Wait(5000)) { return "no connection to $($u.Host):$($u.Port) within 5 s" }
    $ssl = New-Object Net.Security.SslStream($tcp.GetStream(), $false, [Net.Security.RemoteCertificateValidationCallback]{ $true })
    $ssl.AuthenticateAsClient($u.Host, $null, [Security.Authentication.SslProtocols]::Tls12, $false)
    $c = New-Object Security.Cryptography.X509Certificates.X509Certificate2($ssl.RemoteCertificate)
    "issued by $($c.Issuer) for $($c.Subject), valid $($c.NotBefore) to $($c.NotAfter)"
    if ($c.Issuer -match $securityNames -or $c.Issuer -match 'Shield|Web ?Guard|Scanner') {
      'NOTE: an antivirus program looks into this computer''s secure connections (its own certificate above)'
    }
  } finally { $tcp.Close() }
}
function Checks {
  'Checking this computer (for the installation log):'
  Check 'Windows' {
    $os = Get-CimInstance Win32_OperatingSystem
    $cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    "$($os.Caption) $($cv.DisplayVersion) (build $($os.BuildNumber).$($cv.UBR)), $($os.OSArchitecture), language $($os.MUILanguages -join ' ')"
    "installed $($os.InstallDate), started $($os.LastBootUpTime), now $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss zzz')"
  }
  Check 'Computer' {
    $cs = Get-CimInstance Win32_ComputerSystem
    $joined = if ($cs.PartOfDomain) { "domain $($cs.Domain)" } else { "workgroup $($cs.Workgroup)" }
    "$($cs.Manufacturer) $($cs.Model), $([math]::Round($cs.TotalPhysicalMemory / 1GB, 1)) GB memory, $joined"
  }
  Check 'Free space' {
    $d = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='$env:SystemDrive'"
    "$env:SystemDrive $([math]::Round($d.FreeSpace / 1GB, 1)) GB free of $([math]::Round($d.Size / 1GB, 1)) GB"
  }
  Check 'PowerShell' {
    $bits = if ([Environment]::Is64BitProcess) { '64-bit' } else { '32-bit' }
    "$($PSVersionTable.PSVersion) $bits, language mode $($ExecutionContext.SessionState.LanguageMode), $([Diagnostics.Process]::GetCurrentProcess().Path)"
    'execution policy ' + ((Get-ExecutionPolicy -List | ForEach-Object { "$($_.Scope)=$($_.ExecutionPolicy)" }) -join ', ')
  }
  Check 'Antivirus' {
    $products = @(Get-CimInstance -Namespace root/SecurityCenter2 -ClassName AntiVirusProduct -ErrorAction Stop)
    if (-not $products) { 'none registered with Windows Security' }
    foreach ($p in $products) {
      $s = [int]$p.productState
      $on = if ($s -band 0x1000) { 'on' } else { 'off' }
      $signatures = if ($s -band 0x10) { 'out of date' } else { 'up to date' }
      "$($p.displayName): $on, $signatures (state 0x$('{0:X6}' -f $s), $($p.pathToSignedReportingExe))"
    }
    if ($products.Count -gt 1) { "NOTE: $($products.Count) antivirus programs: they often block each other and normal programs" }
  }
  Check 'Firewall programs' {
    (@(Get-CimInstance -Namespace root/SecurityCenter2 -ClassName FirewallProduct -ErrorAction Stop) | ForEach-Object { $_.displayName }) -join ', '
  }
  Check 'Windows Defender' {
    $m = Get-MpComputerStatus -ErrorAction Stop
    "mode $($m.AMRunningMode), real-time protection $($m.RealTimeProtectionEnabled), tamper protection $($m.IsTamperProtected), signatures from $($m.AntivirusSignatureLastUpdated)"
  }
  Check 'Defender exclusions for Farlink' {
    $x = @((Get-MpPreference -ErrorAction Stop).ExclusionPath | Where-Object { $_ -match 'farlink' })
    if ($x) { $x -join ', ' } else { 'none yet' }
  }
  Check 'Defender found Farlink' { Farlink-Detections }
  Check 'Security programs installed' {
    $keys = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
            'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
            'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
    $found = @(Get-ItemProperty $keys -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -match $securityNames } |
      ForEach-Object { "$($_.DisplayName) $($_.DisplayVersion)".Trim() } | Sort-Object -Unique)
    if ($found) { $found -join '; ' } else { 'none of the known ones' }
  }
  Check 'Security programs running' {
    $found = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -match $securityProcesses } |
      ForEach-Object { $_.ProcessName } | Sort-Object -Unique)
    if ($found) { $found -join ', ' } else { 'none of the known ones' }
  }
  Check 'Limits' {
    $limits = @()
    if (Test-Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\SrpV2') { $limits += 'AppLocker rules' }
    if (Test-Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Safer\CodeIdentifiers') { $limits += 'software restriction policies' }
    if ($env:__PSLockdownPolicy) { $limits += "__PSLockdownPolicy=$env:__PSLockdownPolicy" }
    $ci = Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy' -ErrorAction SilentlyContinue
    if ($ci -and $ci.SkuPolicyRequired -eq 1) { $limits += 'Windows in S mode' }
    if ($limits) { $limits -join ', ' } else { 'none found' }
  }
  Check 'Earlier Farlink' {
    $svc = Get-CimInstance Win32_Service -Filter "Name='FarlinkHost'" -ErrorAction SilentlyContinue
    if ($svc) { "service $($svc.State), starts $($svc.StartMode): $($svc.PathName)" } else { 'no service' }
    $exe = Join-Path $pf 'Farlink\farlink-host.exe'
    if (Test-Path $exe) { $f = Get-Item $exe; "$exe $([math]::Round($f.Length / 1MB, 1)) MB from $($f.LastWriteTime)" }
    if (Test-Path (Join-Path $env:ProgramData 'Farlink\host.json')) { 'settings in ProgramData\Farlink\host.json (set up before)' }
  }
  Check 'Restart pending' {
    $waiting = @('HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending',
                 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') | Where-Object { Test-Path $_ }
    if ($waiting) { 'yes, Windows waits for a restart' } else { 'no' }
  }
  Check 'Proxy' {
    $p = [Net.WebRequest]::DefaultWebProxy.GetProxy([uri]$server)
    if ($p.Host -eq ([uri]$server).Host) { 'none' } else { $p.AbsoluteUri }
  }
  Check 'Server' {
    $t = Get-Date
    $r = Invoke-WebRequest -UseBasicParsing -Uri "$server/assets/icon.svg" -TimeoutSec 15
    "$server answered $($r.StatusCode) in $(Took $t)"
  }
  Check 'Server certificate' { Server-Certificate }
}
# What changed while the install failed: what an antivirus removed or blocked.
function After-Failure {
  'After the failure:'
  Check 'Defender found Farlink' { Farlink-Detections }
  Check 'Defender events' {
    $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'Microsoft-Windows-Windows Defender/Operational'; Id = 1006, 1007, 1008, 1015, 1116, 1117, 1118, 1119; StartTime = $started } -ErrorAction SilentlyContinue |
      Where-Object { $_.Message -match 'farlink' } | Select-Object -First 5)
    if (-not $events) { 'none about Farlink' }
    foreach ($e in $events) { "$($e.TimeCreated) event $($e.Id): " + (($e.Message -split "`n" | Select-Object -First 6 | ForEach-Object { $_.Trim() }) -join ' | ') }
  }
  Check 'Downloaded host' {
    $file = Join-Path $dl 'farlink-host-setup.exe'
    if (Test-Path $file) { "still there ($([math]::Round((Get-Item $file).Length / 1MB, 1)) MB)" } else { 'gone' }
  }
  Check 'Installed host' {
    $exe = Join-Path $pf 'Farlink\farlink-host.exe'
    if (Test-Path $exe) { "$exe is there" } else { "$exe is missing" }
    $svc = Get-Service FarlinkHost -ErrorAction SilentlyContinue
    if ($svc) { "service $($svc.Status)" } else { 'no service' }
  }
  Check 'Errors in the Application log' {
    $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Level = 1, 2; StartTime = $started } -ErrorAction SilentlyContinue | Select-Object -First 8)
    if (-not $events) { 'none' }
    foreach ($e in $events) {
      $first = ($e.Message -split "`n" | Select-Object -First 1)
      if ($first.Length -gt 200) { $first = $first.Substring(0, 200) + '...' }
      "$($e.TimeCreated) $($e.ProviderName): $($first.Trim())"
    }
  }
  Check 'Security programs running' {
    $found = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -match $securityProcesses } |
      ForEach-Object { $_.ProcessName } | Sort-Object -Unique)
    if ($found) { $found -join ', ' } else { 'none of the known ones' }
  }
}
"#;

pub fn windows_script(server: &str, token: &str) -> String {
    let elevated = crate::shell::powershell_encoded(&windows_fetch_script(server, token));
    let mark = crate::install_log::TOKEN_MARK;
    let (dir, kept, secs) = (WINDOWS_LOG_DIR, WINDOWS_LOGS_KEPT, WINDOWS_CLOSE_SECS);
    let (failed_secs, explained, checks) = (WINDOWS_FAILED_SECS, WINDOWS_EXPLAINED, WINDOWS_CHECKS_PS);
    format!(
        r#"# Farlink host installer for Windows 10/11 and Windows Server 2016+.
# What it shows is also sent to the server as this computer's installation log,
# and kept on this computer in <ProgramData>\{dir} (opened in Notepad when
# the install fails, so it is easy to send).
$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$server = '{server}'
$token = '{token}'
# Nothing here ever waits for a key. A click into the window would freeze it
# (QuickEdit selects text and stops the program until Enter), so turn that off.
try {{
  Add-Type -Name Console -Namespace FarlinkSetup -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int h);
[DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr h, out uint m);
[DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr h, uint m);
'@
  $in = [FarlinkSetup.Console]::GetStdHandle(-10)
  [uint32]$mode = 0
  if ([FarlinkSetup.Console]::GetConsoleMode($in, [ref]$mode)) {{
    # ENABLE_EXTENDED_FLAGS on, ENABLE_QUICK_EDIT_MODE off.
    [void][FarlinkSetup.Console]::SetConsoleMode($in, [uint32](($mode -bor 0x80) -bxor ($mode -band 0x40)))
  }}
}} catch {{ }}
# Never shorter than {secs} s: time to read what happened.
function Close-Later($seconds) {{
  Write-Host "This window closes by itself in $seconds seconds."
  Start-Sleep -Seconds $seconds
}}
$me = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {{
  Write-Host 'Farlink needs administrator permission. Please click "Yes" in the window Windows shows now.'
  try {{
    # Encoded: the elevated window fetches and runs this script, and stays
    # open with the error if even that fails.
    Start-Process powershell.exe -Verb RunAs -ArgumentList "-NoProfile -ExecutionPolicy Bypass -EncodedCommand {elevated}" -ErrorAction Stop
    Write-Host 'The install goes on in the new window.'
  }} catch {{
    Write-Host ''
    Write-Host 'Farlink was not installed: Windows did not give it administrator permission.' -ForegroundColor Red
    Write-Host 'Run the installer again and click "Yes" (or ask someone with an administrator account).'
    Close-Later {secs}
  }}
  return
}}
# install-farlink.cmd sends its checks under this id: one log on the server.
$id = if ($env:FARLINK_INSTALL_ID -match '^[A-Za-z0-9-]{{8,64}}$') {{ $env:FARLINK_INSTALL_ID }} else {{ [guid]::NewGuid().ToString() }}
$started = Get-Date
# The 64-bit Program Files also from a 32-bit PowerShell (used when an
# antivirus blocks the 64-bit one).
$pf = if ($env:ProgramW6432) {{ $env:ProgramW6432 }} else {{ $env:ProgramFiles }}
$dl = Join-Path $env:TEMP 'farlink-setup'
$log = Join-Path $env:TEMP "farlink-install-$id.log"
$logDir = Join-Path $env:ProgramData '{dir}'
# Shared with the functions below whatever scope this runs in (iex).
$state = @{{ kept = $null }}
function Send-Log($outcome, $text, $timeout = 15) {{
  try {{
    $url = "$server/install/$token/log?id=$id&source=script&outcome=$outcome&host=" + [uri]::EscapeDataString($env:COMPUTERNAME)
    Invoke-WebRequest -UseBasicParsing -Method Post -Uri $url -TimeoutSec $timeout -ContentType 'text/plain; charset=utf-8' -Body ([Text.Encoding]::UTF8.GetBytes([string]$text)) | Out-Null
  }} catch {{ }}
}}
# Shown here and sent at once (live), so the log shows how far it got even
# when something hangs or the computer restarts in the middle.
function Progress($text) {{
  Write-Host $text
  Send-Log 'progress' $text 5
}}
function Took($since) {{
  "$([math]::Round(((Get-Date) - $since).TotalSeconds, 1)) s"
}}
# Ends the log: kept on this computer (install token blanked, the newest
# {kept}), then sent to the server.
function Report($outcome) {{
  try {{ Stop-Transcript | Out-Null }} catch {{ }}
  $text = ''
  try {{ $text = Get-Content -Raw -Path $log -ErrorAction Stop }} catch {{ }}
  $text = ([string]$text).Replace($token, '{mark}')
  try {{
    New-Item -ItemType Directory -Force $logDir | Out-Null
    $file = Join-Path $logDir ('farlink-install-' + (Get-Date -Format 'yyyy-MM-dd_HH-mm-ss') + '.log')
    $local = $text
    if ($env:FARLINK_CMD_LOG -and (Test-Path $env:FARLINK_CMD_LOG)) {{
      # One file: install-farlink.cmd's checks (sent by it already), then this.
      $file = $env:FARLINK_CMD_LOG
      $local = (Get-Content -Raw -Encoding UTF8 -Path $file) + "`r`n" + $text
    }}
    Set-Content -Path $file -Value $local -Encoding UTF8 -ErrorAction Stop
    $state.kept = $file
    Get-ChildItem $logDir -Filter 'farlink-install-*.log' | Sort-Object LastWriteTime -Descending |
      Select-Object -Skip {kept} | Remove-Item -ErrorAction SilentlyContinue
  }} catch {{ }}
  Send-Log $outcome $text
  if ($state.kept) {{
    Remove-Item $log -ErrorAction SilentlyContinue
  }} elseif (Test-Path $log) {{
    $state.kept = $log
  }}
}}
{checks}
function Fail($msg) {{
  Write-Host ''
  Write-Host $msg -ForegroundColor Red
  Write-Host ''
  try {{ After-Failure | ForEach-Object {{ Write-Host $_ }} }} catch {{ }}
  Report 'failed'
  Write-Host 'Farlink was NOT installed. Your administrator can see what went wrong in the Farlink installation logs.'
  if ($state.kept) {{
    Write-Host "The whole log opens in Notepad ($($state.kept)): please send it to your administrator."
    try {{ Start-Process notepad.exe -ArgumentList "`"$($state.kept)`"" }} catch {{ }}
  }}
  Close-Later {failed_secs}
  exit {explained}
}}
Send-Log 'started' "Install started on $env:COMPUTERNAME by $env:USERDOMAIN\$env:USERNAME"
try {{ Start-Transcript -Path $log -Force | Out-Null }} catch {{ }}
try {{
  Write-Host "Farlink install $id on $env:COMPUTERNAME ($([Environment]::OSVersion.VersionString)), run by $env:USERDOMAIN\$env:USERNAME"
  # Before anything changes: what may get in the way (antivirus, limits, network).
  $t = Get-Date
  $found = @(Checks)
  $found | ForEach-Object {{ Write-Host $_ }}
  Send-Log 'progress' (($found + "  (checked in $(Took $t))") -join "`n") 10
  # Windows Defender often flags new, unsigned remote-control programs. Allow
  # the Farlink folders (and a private download folder) before downloading.
  $allowed = @("$pf\Farlink", "$env:ProgramData\Farlink", $dl)
  Progress 'Adding Windows Defender exclusions...'
  $t = Get-Date
  try {{
    Add-MpPreference -ExclusionPath $allowed -ErrorAction Stop
    Progress "  done in $(Took $t)"
  }} catch {{ Progress "  Note: could not add Windows Defender exclusions after $(Took $t) ($($_.Exception.Message))." }}
  New-Item -ItemType Directory -Force $dl | Out-Null
  $tmp = Join-Path $dl 'farlink-host-setup.exe'
  Progress 'Downloading the Farlink host...'
  $t = Get-Date
  try {{
    Invoke-WebRequest -UseBasicParsing -Uri "$server/download/x86_64-pc-windows-gnu/farlink-host.exe" -OutFile $tmp
  }} catch {{
    Fail "Could not download the Farlink host from $server after $(Took $t): $($_.Exception.Message)"
  }}
  Progress "  downloaded $([math]::Round((Get-Item $tmp).Length / 1MB, 1)) MB in $(Took $t)"
  Start-Sleep -Seconds 2
  if (-not (Test-Path $tmp)) {{
    Fail ("The downloaded host disappeared - most likely your antivirus (Windows Defender) removed it.`n" +
          "Open Windows Security > Virus & threat protection > Protection history, allow 'farlink-host', then run this install link again.")
  }}
  # The host sends its own steps and output to the same log (--install-id).
  # Its output goes through PowerShell so the local log has it too (the
  # transcript misses what programs print straight to the console).
  Progress 'Starting the host installer (its steps follow)...'
  $t = Get-Date
  $ErrorActionPreference = 'Continue'
  & $tmp install --server $server --token $token --install-id $id 2>&1 | ForEach-Object {{ Write-Host "$_" }}
  $code = $LASTEXITCODE
  $ErrorActionPreference = 'Stop'
  Progress "Host installer finished (exit code $code) after $(Took $t)."
  Remove-Item $tmp -ErrorAction SilentlyContinue
  try {{ Remove-MpPreference -ExclusionPath $dl -ErrorAction Stop }} catch {{ }}
  if ($code -ne 0) {{
    Fail "The Farlink installer failed (exit code $code). See the messages above."
  }}
  if (-not (Get-Service FarlinkHost -ErrorAction SilentlyContinue)) {{
    Fail ("The Farlink service was not installed - most likely your antivirus removed the program.`n" +
          "Check Windows Security > Protection history, allow 'farlink-host', then run this install link again.")
  }}
}} catch {{
  Fail "Unexpected error: $($_.Exception.Message)`n$($_.InvocationInfo.PositionMessage)"
}}
Write-Host 'Done. This computer now appears in your Farlink list.' -ForegroundColor Green
Report 'ok'
if ($state.kept) {{ Write-Host "Installation log: $($state.kept)" }}
Close-Later {secs}
"#
    )
}

/// The downloadable `install-farlink.cmd`: asks for administrator permission
/// itself (UAC), then, in that one elevated window, **checks this computer
/// without PowerShell** (`WINDOWS_CMD_CHECKS`: an antivirus may block
/// PowerShell itself, as AVG + 360 + RAV did), writes that into the
/// installation log (local file, sent to the relay with `curl.exe` under the
/// same install id `windows.ps1` then uses), tries the 64-bit PowerShell and
/// falls back to the 32-bit one, and runs the install. When PowerShell can't
/// start or is ended from outside, the log opens in Notepad. Nothing waits
/// for a key (no `pause`), and no window closes sooner than
/// [`WINDOWS_CLOSE_SECS`] after its last words.
pub fn windows_cmd(server: &str, token: &str) -> String {
    let fetch = crate::shell::powershell_encoded(&windows_fetch_script(server, token));
    let host = server_host(server);
    WINDOWS_CMD
        .replace("@CHECKS@", WINDOWS_CMD_CHECKS)
        .replace("@SERVER@", server)
        .replace("@HOST@", &host)
        .replace("@TOKEN@", token)
        .replace("@FETCH@", &fetch)
        .replace("@LOGDIR@", WINDOWS_LOG_DIR)
        .replace("@SECS@", &WINDOWS_CLOSE_SECS.to_string())
        .replace("@FAILED_SECS@", &WINDOWS_FAILED_SECS.to_string())
        .replace("@EXPLAINED@", &WINDOWS_EXPLAINED.to_string())
        .replace('\n', "\r\n")
}

/// `https://name:port/x` → `name` (for `nslookup`).
fn server_host(server: &str) -> String {
    let rest = server.split_once("://").map_or(server, |(_, r)| r);
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    host.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        .collect()
}

const WINDOWS_CMD: &str = r#"@echo off
title Farlink setup
set "SELF=%~f0"
rem fltmc only works for an administrator.
fltmc >nul 2>&1
if errorlevel 1 goto elevate
rem Program output as UTF-8, so the log reads right on any Windows language.
chcp 65001 >nul
set "FARLINK_INSTALL_ID=cmd-%RANDOM%%RANDOM%-%RANDOM%%RANDOM%-%RANDOM%%RANDOM%"
set "LOGDIR=%ProgramData%\@LOGDIR@"
if not exist "%LOGDIR%\" mkdir "%LOGDIR%" >nul 2>&1
set "LOG=%LOGDIR%\farlink-install-%FARLINK_INSTALL_ID%.log"
rem windows.ps1 adds its part to the same file.
set "FARLINK_CMD_LOG=%LOG%"
set "CURL=%SystemRoot%\System32\curl.exe"
if not exist "%CURL%" set "CURL="
set "LOGURL=@SERVER@/install/@TOKEN@/log?id=%FARLINK_INSTALL_ID%&source=cmd&host=%COMPUTERNAME%&outcome="
echo Checking this computer for the installation log...
call :checks > "%LOG%" 2>&1
call :send started "%LOG%"
if not defined PS goto no_powershell
echo Installing Farlink host...
"%PS%" -NoProfile -ExecutionPolicy Bypass -EncodedCommand @FETCH@
set "CODE=%ERRORLEVEL%"
if "%CODE%"=="0" exit /b 0
if "%CODE%"=="@EXPLAINED@" exit /b @EXPLAINED@
call :fail "PowerShell stopped with exit code %CODE% before the install finished. Something ended it from outside, most likely an antivirus program."
exit /b @EXPLAINED@

:no_powershell
call :fail "PowerShell could not start on this computer, so Farlink can't be installed. Most likely an antivirus program blocks it - AVG, Avast, 360 Total Security and RAV Endpoint Protection have done so. See the checks above."
exit /b @EXPLAINED@

rem Shown, added to the log, sent; the log opens in Notepad; the window waits.
:fail
echo.
echo %~1
>>"%LOG%" echo.
>>"%LOG%" echo %~1
>"%LOG%.end" echo %~1
call :send failed "%LOG%.end"
del "%LOG%.end" >nul 2>&1
echo.
echo Farlink was NOT installed. The log opens in Notepad: please send it to your administrator.
echo %LOG%
start "" notepad.exe "%LOG%"
echo This window closes by itself in @FAILED_SECS@ seconds.
timeout /t @FAILED_SECS@ >nul
goto :eof

rem Sends file %2 to the server's installation log, outcome %1.
:send
if not defined CURL goto :eof
"%CURL%" -s -m 15 --ssl-no-revoke -o nul -H "Content-Type: text/plain; charset=utf-8" --data-binary "@%~2" "%LOGURL%%~1" >nul 2>&1
goto :eof

@CHECKS@
:elevate
echo Farlink needs administrator permission. Please click "Yes" in the window Windows shows now.
rem The path goes through the environment: no quoting trouble with odd folder names.
set "FARLINK_SETUP=%SELF%"
powershell -NoProfile -Command "try { Start-Process -FilePath $env:FARLINK_SETUP -Verb RunAs -ErrorAction Stop } catch { exit 1 }"
if errorlevel 1 goto refused
echo The install goes on in the new window.
goto close
:refused
echo.
echo Farlink was not installed: Windows did not give it administrator permission.
echo Open the installer again and click "Yes" (or ask someone with an administrator account).
:close
echo This window closes by itself in @SECS@ seconds.
timeout /t @SECS@ >nul
"#;

/// `install-farlink.cmd`'s checks (`call :checks`, all output into the
/// log): plain Windows commands only, so they work when PowerShell is
/// blocked; ends by finding a PowerShell that starts (`PS`, empty = none).
/// The deeper checks follow in `windows.ps1` ([`WINDOWS_CHECKS_PS`]).
const WINDOWS_CMD_CHECKS: &str = r#":checks
echo Farlink install %FARLINK_INSTALL_ID%: checks by install-farlink.cmd
echo Time: %DATE% %TIME%
echo Computer: %COMPUTERNAME%, run by %USERDOMAIN%\%USERNAME%
echo Installer: %SELF%
echo Downloaded from (Zone.Identifier):
more < "%SELF%:Zone.Identifier"
echo.
echo --- Windows
ver
for %%V in (ProductName DisplayVersion CurrentBuild UBR EditionID InstallationType) do for /f "tokens=2,*" %%A in ('reg query "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion" /v %%V 2^>nul ^| findstr /i /c:"%%V"') do echo %%V: %%B
echo Architecture: %PROCESSOR_ARCHITECTURE% %PROCESSOR_ARCHITEW6432%
fsutil volume diskfree %SystemDrive%
reg query "HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending" >nul 2>&1 && echo Restart pending: yes
reg query "HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy" /v SkuPolicyRequired 2>nul | findstr /c:"0x1" >nul && echo Windows in S mode: yes
echo.
echo --- Antivirus registered with Windows Security
if exist "%SystemRoot%\System32\wbem\wmic.exe" wmic /namespace:\\root\SecurityCenter2 path AntiVirusProduct get displayName,productState,pathToSignedReportingExe /format:list | more
if not exist "%SystemRoot%\System32\wbem\wmic.exe" echo wmic is not on this Windows, see the PowerShell checks further down.
echo --- Security programs installed, known names
for %%K in ("HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall" "HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall" "HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall") do reg query %%K /s /v DisplayName 2>nul | findstr /i /c:"AVG" /c:"Avast" /c:"360 " /c:"McAfee" /c:"Norton" /c:"Symantec" /c:"Kaspersky" /c:"ESET" /c:"Bitdefender" /c:"Sophos" /c:"Trend Micro" /c:"Malwarebytes" /c:"Panda" /c:"Webroot" /c:"Comodo" /c:"Avira" /c:"F-Secure" /c:"G DATA" /c:"Reason" /c:"RAV " /c:"CleanPro" /c:"Total Security" /c:"Internet Security" /c:"Antivirus" /c:"Anti-Virus" /c:"Endpoint" /c:"Dr.Web" /c:"Quick Heal" /c:"ZoneAlarm"
echo --- Security programs running, known names
tasklist /nh /fo csv | findstr /i /c:"avg" /c:"avast" /c:"asw" /c:"360tray" /c:"360sd" /c:"360rp" /c:"zhudong" /c:"qhactive" /c:"mcshield" /c:"mfe" /c:"mcapexe" /c:"norton" /c:"ccsvchst" /c:"avp.exe" /c:"avpui" /c:"ekrn" /c:"egui" /c:"bdagent" /c:"bdservice" /c:"vsserv" /c:"sophos" /c:"savservice" /c:"mbam" /c:"psanhost" /c:"wrsa" /c:"cmdagent" /c:"avguard" /c:"avira" /c:"fsav" /c:"avkservice" /c:"rsengine" /c:"rswsc" /c:"rsclient" /c:"rav" /c:"cleanpro" /c:"msmpeng" /c:"mssense" /c:"sentinel" /c:"csfalcon" /c:"cylance"
echo --- Windows Defender
sc query WinDefend | findstr /i "STATE"
reg query "HKLM\SOFTWARE\Policies\Microsoft\Windows Defender" /s 2>nul
echo.
echo --- Limits
reg query "HKLM\SOFTWARE\Policies\Microsoft\Windows\PowerShell" /s 2>nul
if defined __PSLockdownPolicy echo __PSLockdownPolicy=%__PSLockdownPolicy%
reg query "HKLM\SOFTWARE\Policies\Microsoft\Windows\SrpV2" >nul 2>&1 && echo AppLocker rules: present
reg query "HKLM\SOFTWARE\Policies\Microsoft\Windows\Safer\CodeIdentifiers" >nul 2>&1 && echo Software restriction policies: present
echo.
echo --- Earlier Farlink
sc query FarlinkHost
if exist "%ProgramFiles%\Farlink\" dir /a "%ProgramFiles%\Farlink"
if exist "%ProgramData%\Farlink\host.json" echo Settings: ProgramData\Farlink\host.json, set up before
echo.
echo --- Network
netsh winhttp show proxy
reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings" /v ProxyEnable 2>nul
reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings" /v ProxyServer 2>nul
nslookup @HOST@
if not defined CURL echo curl.exe is not on this Windows: the server is checked by PowerShell further down.
if defined CURL "%CURL%" -sS -m 20 -o nul -w "Server: HTTP %%{http_code} in %%{time_total} s from %%{remote_ip}\n" "@SERVER@/assets/icon.svg"
echo.
echo --- PowerShell, which the install needs
set "PS="
set "PS64=%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe"
if exist "%SystemRoot%\Sysnative\WindowsPowerShell\v1.0\powershell.exe" set "PS64=%SystemRoot%\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
set "PS32=%SystemRoot%\SysWOW64\WindowsPowerShell\v1.0\powershell.exe"
echo 64-bit: %PS64%
"%PS64%" -NoProfile -NonInteractive -Command "'starts: ' + $PSVersionTable.PSVersion + ', language mode ' + $ExecutionContext.SessionState.LanguageMode"
if not errorlevel 1 set "PS=%PS64%"
if defined PS goto :eof
echo The 64-bit PowerShell did not start, exit code %ERRORLEVEL%.
if not exist "%PS32%" goto :eof
echo 32-bit: %PS32%
"%PS32%" -NoProfile -NonInteractive -Command "'starts: ' + $PSVersionTable.PSVersion + ', language mode ' + $ExecutionContext.SessionState.LanguageMode"
if errorlevel 1 echo The 32-bit PowerShell did not start either, exit code %ERRORLEVEL%.
if not errorlevel 1 set "PS=%PS32%"
if defined PS echo NOTE: using the 32-bit PowerShell, something blocks the 64-bit one.
goto :eof
"#;

async fn install_linux(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    if !valid_enroll(&r, &token) {
        return (
            StatusCode::NOT_FOUND,
            "echo 'This install link is not valid any more'; exit 1\n",
        )
            .into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        linux_script(r.cfg.public_url.trim_end_matches('/'), &token),
    )
        .into_response()
}

async fn install_windows(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    if !valid_enroll(&r, &token) {
        return (
            StatusCode::NOT_FOUND,
            "Write-Host 'This install link is not valid any more'\n",
        )
            .into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        windows_script(r.cfg.public_url.trim_end_matches('/'), &token),
    )
        .into_response()
}

async fn install_windows_cmd(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    if !valid_enroll(&r, &token) {
        return (StatusCode::NOT_FOUND, "install link not valid").into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"install-farlink.cmd\"".to_string(),
            ),
        ],
        windows_cmd(r.cfg.public_url.trim_end_matches('/'), &token),
    )
        .into_response()
}

/// Query of `POST /install/{token}/log` (the text is the body).
#[derive(Deserialize, Default)]
struct LogQuery {
    #[serde(default)]
    id: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    outcome: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    os: String,
}

/// An installer sends what it showed (install scripts and `farlink-host
/// install`). Only with a valid install link; size limits in `install_log`.
async fn install_log_upload(
    State(r): State<Shared>,
    Path(token): Path<String>,
    Query(q): Query<LogQuery>,
    body: axum::body::Bytes,
) -> Response {
    let Some(owner) = r.read_store(|s| {
        s.enroll_owner(&token)
            .map(|o| o.and_then(|id| s.users.get(&id).map(|u| u.name.clone())))
    }) else {
        return (StatusCode::NOT_FOUND, "install link not valid").into_response();
    };
    if !crate::install_log::valid_id(&q.id) {
        return (StatusCode::BAD_REQUEST, "invalid install id").into_response();
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(crate::install_log::MAX_PART_BYTES)])
        .into_owned();
    let person = owner.unwrap_or_default();
    let r2 = r.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let part = crate::install_log::Part {
            source: &q.source,
            outcome: &q.outcome,
            hostname: &q.host,
            os: &q.os,
            text: &text,
        };
        r2.install_logs
            .append(&q.id, &token, &person, &part, now_secs())
    })
    .await;
    match saved {
        Ok(Ok(_)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => {
            log::warn!("saving install log: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "could not save the log").into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Most audit lines one search answers.
pub const AUDIT_MAX_LINES: usize = 5000;

/// Audit log lines (administrator): `machine` (id), `from`/`to` (UTC days
/// `2026-11-30`, both included), `q` (text, any case), `limit` (newest kept,
/// default 500). Answers `{lines: [JSON text, oldest first], more}`.
async fn api_audit(
    State(r): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let day = |k: &str| {
        q.get(k)
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
    };
    let (from, to) = (day("from"), day("to"));
    if [&from, &to]
        .into_iter()
        .flatten()
        .any(|d| !crate::audit::valid_day(d))
    {
        return bad("Days look like 2026-11-30");
    }
    let filter = crate::audit::Filter {
        machine: q.get("machine").filter(|m| !m.is_empty()).cloned(),
        from,
        to,
        text: q.get("q").filter(|t| !t.is_empty()).cloned(),
    };
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(500)
        .clamp(1, AUDIT_MAX_LINES);
    let r2 = r.clone();
    let (lines, more) = tokio::task::spawn_blocking(move || r2.audit.search(&filter, limit))
        .await
        .unwrap_or_default();
    Json(json!({ "lines": lines, "more": more })).into_response()
}

/// The audit log's files, oldest first (administrator).
async fn api_audit_files(State(r): State<Shared>, headers: HeaderMap) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let r2 = r.clone();
    let files = tokio::task::spawn_blocking(move || r2.audit.files())
        .await
        .unwrap_or_default();
    Json(json!({ "files": files })).into_response()
}

/// One audit log file as stored (administrator): `.jsonl` or `.jsonl.gz`.
async fn api_audit_file(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let r2 = r.clone();
    let n = name.clone();
    let Some(data) = tokio::task::spawn_blocking(move || r2.audit.read_file(&n))
        .await
        .ok()
        .flatten()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "No such audit log file"})),
        )
            .into_response();
    };
    let kind = if name.ends_with(".gz") {
        "application/gzip"
    } else {
        "application/x-ndjson"
    };
    (
        [
            (header::CONTENT_TYPE, kind.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        data,
    )
        .into_response()
}

/// Machine id -> name, for naming the computers logs created.
fn machine_names(r: &Relay) -> HashMap<String, String> {
    r.read_store(|s| {
        s.machines
            .values()
            .map(|m| (m.id.clone(), m.name.clone()))
            .collect()
    })
}

/// Every installation log (administrator), newest first, with the name of
/// the computer each one created.
async fn api_install_logs(State(r): State<Shared>, headers: HeaderMap) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let r2 = r.clone();
    let list = tokio::task::spawn_blocking(move || r2.install_logs.list())
        .await
        .unwrap_or_default();
    let names = machine_names(&r);
    let logs: Vec<serde_json::Value> = list
        .into_iter()
        .map(|l| {
            let machine_name = l.machine_id.as_ref().and_then(|m| names.get(m).cloned());
            let mut v = serde_json::to_value(&l).unwrap_or_default();
            v["machine_name"] = json!(machine_name);
            v
        })
        .collect();
    Json(json!({ "logs": logs })).into_response()
}

/// One installation log as text (administrator).
async fn api_install_log(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let r2 = r.clone();
    let found = tokio::task::spawn_blocking(move || r2.install_logs.read(&id))
        .await
        .ok()
        .flatten();
    let Some((info, text)) = found else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "No such installation log"})),
        )
            .into_response();
    };
    let names = machine_names(&r);
    let linked = info.machine_id.as_ref().map(|m| {
        names
            .get(m)
            .cloned()
            .unwrap_or_else(|| format!("{m} (removed)"))
    });
    let body = format!(
        "{}\n{text}",
        crate::install_log::summary(&info, linked.as_deref())
    );
    (
        [
            (
                header::CONTENT_TYPE,
                "text/plain; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"{}\"",
                    crate::install_log::file_name(&info)
                ),
            ),
        ],
        body,
    )
        .into_response()
}

/// All installation logs in one ZIP file (administrator).
async fn api_install_logs_zip(State(r): State<Shared>, headers: HeaderMap) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let names = machine_names(&r);
    let r2 = r.clone();
    let zip =
        tokio::task::spawn_blocking(move || r2.install_logs.zip_all(|id| names.get(id).cloned()))
            .await
            .unwrap_or_default();
    let name = format!(
        "farlink-install-logs-{}.zip",
        crate::mcp::date(now_secs())
            .replace(' ', "_")
            .replace(':', "-")
    );
    (
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        zip,
    )
        .into_response()
}

async fn download(
    State(r): State<Shared>,
    Path((target, file)): Path<(String, String)>,
) -> Response {
    let allowed = PUBLISHED_APPS
        .iter()
        .any(|a| crate::util::published_file(a, &target).as_deref() == Some(file.as_str()));
    if !allowed || !safe_segment(&target) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    match tokio::fs::read(r.cfg.releases_dir.join(&target).join(&file)).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{file}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            "This program has not been published on the server yet",
        )
            .into_response(),
    }
}

// ------------------------------------------------------------------ API

async fn api_update(State(r): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let app = q.get("app").map(String::as_str).unwrap_or("farlink-host");
    let target = q.get("target").map(String::as_str).unwrap_or("");
    match r.release_info(app, target) {
        Some(info) => Json(info).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "nothing published"})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct LoginReq {
    /// Empty (or "admin") for the administrator.
    #[serde(default)]
    username: String,
    password: String,
}

async fn api_login(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Response {
    let addr = client_key(&ext, &headers);
    let blocked = || {
        r.login_guard
            .lock()
            .unwrap()
            .blocked(&addr, &req.username, now_secs())
    };
    let refuse = |wait: u64| {
        log::warn!("sign-in from {addr} refused: too many wrong passwords");
        let mins = wait.div_ceil(60).max(1);
        let msg = format!(
            "Too many wrong passwords. Try again in {mins} minute{}.",
            if mins == 1 { "" } else { "s" }
        );
        (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": msg}))).into_response()
    };
    if let Some(wait) = blocked() {
        return refuse(wait);
    }
    // The slow password check runs outside the state lock and on a blocking
    // thread, a few at a time. The slot is kept until a wrong password is
    // counted, and the count is looked at again once it is our turn:
    // otherwise a burst of guesses would all get in before the first counts.
    let Ok(slot) = r.login_slots.acquire().await else {
        return unauthorized();
    };
    if let Some(wait) = blocked() {
        return refuse(wait);
    }
    let ok = if req.username.len() > MAX_CREDENTIAL || req.password.len() > MAX_CREDENTIAL {
        None
    } else {
        let (hash, who, name) = r.read_store(|s| s.credentials(&req.username));
        let pw = req.password.clone();
        let old = hash.clone();
        let (right, stronger) = tokio::task::spawn_blocking(move || {
            let right = crate::grants::verify_password(&pw, &hash);
            // A hash from before the settings were raised is made anew. For a
            // wrong password too (then thrown away): checking an old hash
            // alone is faster, which would show that the name exists.
            let stronger =
                crate::grants::weak_hash(&hash).then(|| crate::grants::hash_password(&pw));
            (right, stronger)
        })
        .await
        .unwrap_or_default();
        if let (true, Some(who), Some(new)) = (right, &who, stronger) {
            r.with_store(|s| s.upgrade_hash(who, &old, new));
        }
        match who {
            // Right password, but a person through `farlink mcp`: no sign-in.
            Some(Who::User(_)) if right && client_kind(&headers) == "mcp" => {
                return mcp_refused();
            }
            Some(who) if right => r
                .with_store(|s| s.start_session(&who, now_secs()))
                .map(|t| (t, who, name)),
            _ => None,
        }
    };
    match ok {
        Some((t, who, name)) => {
            r.login_guard.lock().unwrap().succeeded(&addr);
            r.audit
                .record(crate::audit::Entry::new("sign_in").by(&r.actor(&who, &ext, &headers)));
            let role = who.role().as_str();
            Json(json!({"token": t, "role": role, "name": name})).into_response()
        }
        None => {
            r.login_guard
                .lock()
                .unwrap()
                .failed(&addr, &req.username, now_secs());
            drop(slot);
            log::info!("wrong password from {addr}");
            let name: String = req.username.chars().take(80).collect();
            r.audit.record(
                crate::audit::Entry::new("sign_in_failed")
                    .with(
                        "name",
                        if name.is_empty() {
                            "admin".to_string()
                        } else {
                            name
                        },
                    )
                    .with(
                        "ip",
                        client_ip(&ext, &headers)
                            .map(|ip| ip.to_string())
                            .unwrap_or_default(),
                    )
                    .with("client", client_kind(&headers)),
            );
            tokio::time::sleep(Duration::from_millis(800)).await; // slow down guessing
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "Wrong password"})),
            )
                .into_response()
        }
    }
}

async fn api_logout(State(r): State<Shared>, headers: HeaderMap) -> Response {
    let t = bearer(&headers);
    r.with_store(|s| s.logout(&t));
    Json(json!({"ok": true})).into_response()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MachineView {
    #[serde(flatten)]
    pub machine: MachineSummary,
    pub online: bool,
    pub sessions: usize,
    pub up_to_date: bool,
    /// Names of the users given this computer (administrators only see it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_names: Vec<String>,
    /// The administrator pressed "Update" and the helper has not come back yet.
    #[serde(default)]
    pub updating: bool,
    /// Why the last update of this helper failed.
    #[serde(default)]
    pub update_error: Option<String>,
    /// CPU, memory and disks while online (helpers from 0.1.9 on).
    #[serde(default)]
    pub stats: Option<crate::sysstat::SystemStats>,
    /// CPU and memory use of the last 10 minutes, oldest first (while online).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub load: Vec<crate::sysstat::LoadPoint>,
    /// Seconds since the person at this computer clicked its "Locate" icon;
    /// only within [`crate::proto::LOCATE_SHOWN_SECS`] (then: highlight it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub located: Option<u64>,
    /// Offline, and its network card is known: "Wake" may work.
    #[serde(default)]
    pub can_wake: bool,
    /// Someone asked to wake it in the last [`crate::wake::WAKE_WAIT_SECS`]
    /// and it is not online yet.
    #[serde(default)]
    pub waking: bool,
    /// Offline because its helper said the computer was going to sleep
    /// (since `last_seen`).
    #[serde(default)]
    pub asleep: bool,
    /// Mouse and keyboard use of the person at it in the last 5 minutes,
    /// while online (helpers from 0.1.34 on; administrator only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<crate::activity::Activity>,
    /// Health of its physical disks from the last check, kept while it is
    /// offline (Windows helpers from 0.1.36 on; see `crate::disk_health`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_health: Option<crate::disk_health::DiskReport>,
    /// The UPS(es) connected to it over USB and their batteries' health,
    /// from the last reading (Windows helpers from 0.1.59 on; administrators
    /// only; see `crate::ups`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ups: Option<crate::ups::UpsReport>,
    /// Seconds since this computer was added, only within
    /// [`NEW_COMPUTER_SECS`] (then: "new" in the lists).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
}

/// How long a newly added computer is marked "new" in the lists.
pub const NEW_COMPUTER_SECS: u64 = 24 * 3600;

/// Seconds since `first_seen`, while the computer still counts as new.
pub fn added_ago(first_seen: u64, now: u64) -> Option<u64> {
    let ago = now.checked_sub(first_seen)?;
    (first_seen > 0 && ago < NEW_COMPUTER_SECS).then_some(ago)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MachineSummary {
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub monitors: Vec<crate::proto::MonitorInfo>,
    pub last_seen: u64,
    /// Ids of the users given this computer (empty for users).
    #[serde(default)]
    pub users: Vec<String>,
    /// Administrator's notes (empty for people).
    #[serde(default)]
    pub notes: String,
    /// Ids of the administrator's tags ([`Overview::tags`]; empty for people).
    #[serde(default)]
    pub tags: Vec<String>,
}

impl From<&Machine> for MachineSummary {
    fn from(m: &Machine) -> Self {
        MachineSummary {
            id: m.id.clone(),
            name: m.name.clone(),
            hostname: m.hostname.clone(),
            os: m.os.clone(),
            version: m.version.clone(),
            monitors: m.monitors.clone(),
            last_seen: m.last_seen,
            users: m.users.clone(),
            notes: m.notes.clone(),
            tags: m.tags.clone(),
        }
    }
}

/// A sign-in account, as administrators see it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UserView {
    pub id: String,
    pub name: String,
    pub login: String,
    /// "admin" or "user" ([`crate::grants::Role`]).
    #[serde(default = "user_role")]
    pub role: String,
    /// Their personal install link.
    pub install_url: String,
    /// Ids of the computers given to them (administrators reach every one).
    pub machines: Vec<String>,
    /// A user may use their computers until then (unix seconds, 0 = not let
    /// in; see `Store::set_user_access`).
    #[serde(default)]
    pub access_until: u64,
    /// When they asked for access (0 = not asking).
    #[serde(default)]
    pub access_asked: u64,
}

fn user_role() -> String {
    "user".into()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GrantView {
    #[serde(flatten)]
    pub grant: Grant,
    pub url: String,
    pub machine_name: String,
    pub status: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Overview {
    pub machines: Vec<MachineView>,
    pub grants: Vec<GrantView>,
    pub sessions: Vec<serde_json::Value>,
    pub install_url: String,
    /// When the general install link was made (0 = not known).
    #[serde(default)]
    pub install_created: u64,
    pub server_version: String,
    pub release_version: Option<String>,
    pub now: u64,
    /// "admin" or "user".
    #[serde(default = "admin_role")]
    pub role: String,
    /// Who is signed in.
    #[serde(default)]
    pub user_name: String,
    /// The signed-in account's id ("" = the built-in "admin").
    #[serde(default)]
    pub user_id: String,
    /// People (admin only).
    #[serde(default)]
    pub users: Vec<UserView>,
    /// The server's own updates (what went wrong: admin only).
    #[serde(default)]
    pub server_update: crate::server_update::UpdateStatus,
    /// The command that makes this relay faster, when its Linux still slows
    /// connections down after every pause (admin only; see
    /// `install::TCP_WARM_SYSCTL`).
    #[serde(default)]
    pub slow_after_pause_fix: Option<String>,
    /// "Locate" is on: the helpers show their tray icon (admin only).
    #[serde(default)]
    pub locate: bool,
    /// The administrator's tags, sorted by name (admin only).
    #[serde(default)]
    pub tags: Vec<crate::grants::Tag>,
    /// The built-in "admin" sign-in is turned off (admin only).
    #[serde(default)]
    pub admin_off: bool,
    /// The message for everyone while it is on, with who confirmed it
    /// (admin only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announcement: Option<AnnouncementView>,
    /// A user's own access window: their computers are listed only until
    /// then (unix seconds, 0 = not let in; user only).
    #[serde(default)]
    pub access_until: u64,
    /// When the user asked an administrator for access (0 = not asking;
    /// user only).
    #[serde(default)]
    pub access_asked: u64,
}

impl Overview {
    /// A user signed in but not let in by an administrator right now: no
    /// computers are listed, they should ask for access.
    pub fn needs_access(&self) -> bool {
        self.role == "user" && self.now >= self.access_until
    }
}

/// The message for everyone as administrators see it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AnnouncementView {
    pub message: crate::proto::Announcement,
    pub confirmed: Vec<ConfirmedView>,
}

/// Someone pressed OK: who, on which computer (its name now), when.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConfirmedView {
    pub user: String,
    pub machine: String,
    pub computer: String,
    pub at: u64,
}

fn announcement_view(s: &Store) -> Option<AnnouncementView> {
    let a = s.announcement.as_ref()?;
    Some(AnnouncementView {
        message: a.message.clone(),
        confirmed: a
            .confirmed
            .iter()
            .map(|c| ConfirmedView {
                user: c.user.clone(),
                machine: c.machine.clone(),
                computer: s
                    .machines
                    .get(&c.machine)
                    .map(|m| m.name.clone())
                    .unwrap_or_default(),
                at: c.at,
            })
            .collect(),
    })
}

fn admin_role() -> String {
    "admin".into()
}

/// What the signed-in account may see: everything for administrators; for a
/// user only the computers given to them, with no technical details (users
/// are not technical people): name, online, asleep, can be woken.
pub fn overview_for(r: &Relay, who: &Who) -> Overview {
    let mut o = overview(r);
    if let Who::Admin(Some(id)) = who {
        o.user_name = r.read_store(|s| s.display_name(who));
        o.user_id = id.clone();
    }
    if let Who::User(uid) = who {
        let (name, until, asked) = r.read_store(|s| {
            let u = s.users.get(uid);
            (
                s.display_name(who),
                u.map_or(0, |u| u.access_until),
                u.map_or(0, |u| u.access_asked),
            )
        });
        only_for_user(&mut o, uid, name);
        o.access_until = until;
        o.access_asked = asked;
        if o.needs_access() {
            // Their computers stay hidden until an administrator lets them in.
            o.machines.clear();
        }
    }
    o
}

/// The system in plain words, without edition, release or build:
/// "Windows 11 Pro 23H2 (build 22631)" → "Windows 11", "Ubuntu 24.04.1 LTS"
/// → "Ubuntu".
pub fn simple_os(os: &str) -> String {
    let mut words = os.split_whitespace();
    let Some(first) = words.next() else {
        return String::new();
    };
    match words.next() {
        Some(w)
            if first.eq_ignore_ascii_case("windows")
                && (w.chars().all(|c| c.is_ascii_digit()) || w == "Server") =>
        {
            let year = if w == "Server" {
                words
                    .next()
                    .filter(|y| y.chars().all(|c| c.is_ascii_digit()))
            } else {
                None
            };
            [Some(first), Some(w), year]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        }
        _ => first.to_string(),
    }
}

/// Cut an administrator's overview down to what a user sees: the computers
/// given to them, with no technical details (name, online, asleep, in use,
/// can be woken), and nothing about the server or other accounts.
pub fn only_for_user(o: &mut Overview, uid: &str, name: String) {
    o.machines
        .retain(|m| m.machine.users.iter().any(|u| u == uid));
    o.machines.iter_mut().for_each(|m| {
        m.machine.os = simple_os(&m.machine.os);
        // Notes, tags, who else may use it and who is busy where are the
        // administrators' own; the rest is technical.
        m.machine.notes.clear();
        m.machine.tags.clear();
        m.machine.users.clear();
        m.machine.hostname.clear();
        m.machine.version.clear();
        m.user_names.clear();
        m.activity = None;
        m.stats = None;
        m.load.clear();
        m.disk_health = None;
        m.ups = None;
        m.up_to_date = true;
        m.updating = false;
        m.update_error = None;
        m.located = None;
        m.added = None;
    });
    o.tags.clear();
    // Who is connected (addresses, assistants...) is not theirs to see;
    // `MachineView.sessions` still says a computer is in use.
    o.sessions.clear();
    o.grants.clear();
    o.users.clear();
    o.install_url.clear();
    o.install_created = 0;
    o.slow_after_pause_fix = None;
    o.locate = false;
    o.admin_off = false;
    o.announcement = None;
    o.role = "user".into();
    o.user_id = uid.to_string();
    if !o.server_update.last_check_ok && o.server_update.last_check.is_some() {
        o.server_update.last_check_result = "failed".into();
    }
    o.user_name = name;
}

pub fn overview(r: &Relay) -> Overview {
    let now = now_secs();
    let release = r.release_version();
    let sessions = r.session_list();
    let base = r.cfg.public_url.trim_end_matches('/').to_string();
    let (machines, grants, users) = r.read_store(|s| {
        let mut machines: Vec<MachineView> = s
            .machines
            .values()
            .map(|m| {
                let online = r.is_online(&m.id);
                let (updating, update_error) = r.forced_update_state(&m.id, online);
                MachineView {
                    machine: m.into(),
                    online,
                    sessions: sessions.iter().filter(|x| x.machine_id == m.id).count(),
                    up_to_date: release
                        .as_ref()
                        .is_none_or(|v| !crate::version::is_newer(v, &m.version)),
                    user_names: m
                        .users
                        .iter()
                        .filter_map(|u| s.users.get(u))
                        .map(|u| u.name.clone())
                        .collect(),
                    updating,
                    update_error,
                    stats: if online {
                        r.agents
                            .lock()
                            .unwrap()
                            .get(&m.id)
                            .and_then(|a| a.stats.clone())
                    } else {
                        None
                    },
                    load: if online {
                        r.load
                            .lock()
                            .unwrap()
                            .get(&m.id)
                            .map(|h| h.recent(now_secs()))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    },
                    located: r.located_secs(&m.id),
                    can_wake: !online && m.wake.is_some(),
                    waking: r.is_waking(&m.id, online),
                    asleep: !online && r.asleep.lock().unwrap().contains(&m.id),
                    activity: if online {
                        r.agents.lock().unwrap().get(&m.id).and_then(|a| a.activity)
                    } else {
                        None
                    },
                    disk_health: r.disks.lock().unwrap().report(&m.id, now),
                    ups: r.ups.lock().unwrap().report(&m.id, now),
                    added: added_ago(m.first_seen, now),
                }
            })
            .collect();
        let mut users: Vec<UserView> = s
            .users
            .values()
            .map(|u| UserView {
                id: u.id.clone(),
                name: u.name.clone(),
                login: u.login.clone(),
                role: u.role.as_str().into(),
                install_url: format!("{base}/install/{}", u.enroll_token),
                machines: s.machines_of(&u.id),
                access_until: u.access_until,
                access_asked: u.access_asked,
            })
            .collect();
        users.sort_by_key(|u| u.name.to_lowercase());
        machines.sort_by(|a, b| {
            b.online.cmp(&a.online).then(
                a.machine
                    .name
                    .to_lowercase()
                    .cmp(&b.machine.name.to_lowercase()),
            )
        });
        let mut grants: Vec<GrantView> = s
            .grants
            .values()
            .map(|g| GrantView {
                grant: g.clone(),
                url: r.grant_url(&g.token),
                machine_name: s
                    .machines
                    .get(&g.machine_id)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "(removed)".into()),
                status: g.status(now).into(),
            })
            .collect();
        grants.sort_by(|a, b| b.grant.created.cmp(&a.grant.created));
        (machines, grants, users)
    });
    Overview {
        machines,
        grants,
        sessions: sessions
            .iter()
            .map(|s| serde_json::to_value(s).unwrap())
            .collect(),
        install_url: r.install_url(),
        install_created: r.read_store(|s| s.enroll_created),
        server_version: crate::VERSION.into(),
        release_version: release,
        now,
        role: "admin".into(),
        user_name: "Administrator".into(),
        user_id: String::new(),
        users,
        server_update: r.update_status(),
        slow_after_pause_fix: (crate::install::tcp_stays_warm() == Some(false))
            .then(|| crate::install::TCP_WARM_FIX.to_string()),
        locate: r.read_store(|s| s.locate),
        tags: r.read_store(|s| s.sorted_tags()),
        admin_off: r.read_store(|s| s.admin_off),
        announcement: r.read_store(announcement_view),
        access_until: 0,
        access_asked: 0,
    }
}

/// Live numbers for the web admin's top bar (administrators), as Server-Sent
/// Events: `connected` = how many sessions are open right now, sent at once
/// and on every change. The token comes in the address (`?token=`): a
/// browser's `EventSource` can't send headers. Who it is gets looked up again
/// on every change and every `EVENTS_RECHECK`, so signing out or losing the
/// administrator role ends the stream.
async fn api_events(State(r): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};
    let token = q.get("token").cloned().unwrap_or_default();
    let still_admin = {
        let r = r.clone();
        move || {
            r.read_store(|s| s.who(&token, now_secs()))
                .is_some_and(|w| w.is_admin())
        }
    };
    if !still_admin() {
        return unauthorized();
    }
    let rx = r.connected.subscribe();
    let stream = futures_util::stream::unfold((rx, true), move |(mut rx, first)| {
        let still_admin = still_admin.clone();
        async move {
            if !first {
                loop {
                    match tokio::time::timeout(EVENTS_RECHECK, rx.changed()).await {
                        Ok(Ok(())) => break,
                        Ok(Err(_)) => return None,
                        Err(_) if still_admin() => continue,
                        Err(_) => return None,
                    }
                }
                if !still_admin() {
                    return None;
                }
            }
            let n = *rx.borrow_and_update();
            let ev = Event::default().event("connected").data(n.to_string());
            Some((Ok::<_, std::convert::Infallible>(ev), (rx, false)))
        }
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// How often an open `/api/events` stream checks its sign-in is still good.
const EVENTS_RECHECK: Duration = Duration::from_secs(30);

async fn api_overview(State(r): State<Shared>, headers: HeaderMap) -> Response {
    match who(&r, &headers) {
        Some(w) => Json(overview_for(&r, &w)).into_response(),
        None => unauthorized(),
    }
}

#[derive(Deserialize)]
struct NewUserReq {
    name: String,
    login: String,
    password: String,
    /// "admin" or "user" (missing = user).
    #[serde(default)]
    role: Option<String>,
}

/// The role in a request ("" or missing = user).
fn parse_role(role: Option<&str>) -> Result<Role, Response> {
    match role.unwrap_or("") {
        "" => Ok(Role::User),
        r => Role::parse(r).ok_or_else(|| {
            bad(StoreError::InvalidRequest(
                "role must be admin or user".into(),
            ))
        }),
    }
}

/// An account's name and sign-in name for the audit log.
fn account_names(r: &Relay, id: &str) -> (String, String) {
    r.read_store(|s| {
        s.users
            .get(id)
            .map(|u| (u.name.clone(), u.login.clone()))
            .unwrap_or_default()
    })
}

async fn api_create_user(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<NewUserReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let role = match parse_role(req.role.as_deref()) {
        Ok(role) => role,
        Err(e) => return e,
    };
    match r.with_store(|s| s.create_user(&req.name, &req.login, &req.password, role, now_secs())) {
        Ok(u) => {
            r.audit.record(
                r.api_entry("account_add", &ext, &headers, "")
                    .with("account", u.name.clone())
                    .with("login", u.login.clone())
                    .with("account_role", role.as_str()),
            );
            let url = format!(
                "{}/install/{}",
                r.cfg.public_url.trim_end_matches('/'),
                u.enroll_token
            );
            Json(json!({"id": u.id, "login": u.login, "role": role.as_str(), "install_url": url}))
                .into_response()
        }
        Err(e) => bad(e),
    }
}

/// Nobody removes or demotes their own account: an administrator can't
/// lock themselves out by mistake.
fn own_account(r: &Relay, headers: &HeaderMap, id: &str) -> bool {
    who(r, headers).is_some_and(|w| w.account() == Some(id))
}

async fn api_delete_user(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if own_account(&r, &headers, &id) {
        return bad(StoreError::InvalidRequest(
            "you can't remove your own account".into(),
        ));
    }
    let (name, login) = account_names(&r, &id);
    match r.with_store(|s| s.delete_user(&id)) {
        Ok(()) => {
            r.kill_sessions("Your access was removed by the administrator", |s| {
                s.user.as_deref() == Some(id.as_str())
            });
            r.audit.record(
                r.api_entry("account_remove", &ext, &headers, "")
                    .with("account", name)
                    .with("login", login),
            );
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct PasswordReq {
    password: String,
}

async fn api_user_password(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<PasswordReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    // Changing your own password keeps you signed in here.
    let own = own_account(&r, &headers, &id);
    let token = bearer(&headers);
    let keep = own.then_some(token.as_str());
    match r.with_store(|s| s.set_user_password(&id, &req.password, keep)) {
        Ok(()) => {
            // A new password signs them out everywhere, open screens too
            // (but not the administrator changing their own).
            if !own {
                r.kill_sessions("Your password was changed. Please sign in again", |s| {
                    s.user.as_deref() == Some(id.as_str())
                });
            }
            let (name, login) = account_names(&r, &id);
            r.audit.record(
                r.api_entry("account_password", &ext, &headers, "")
                    .with("account", name)
                    .with("login", login),
            );
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

/// A built-in "admin" sign-in's open connections (not links, not accounts).
fn built_in_admin_session(s: &SessionView) -> bool {
    s.user.is_none() && s.grant.is_none()
}

/// New password for the built-in "admin" (any administrator). Everyone
/// signed in as "admin" is signed out, except the admin changing it.
async fn api_admin_password(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<PasswordReq>,
) -> Response {
    let Some(me) = who(&r, &headers).filter(|w| w.is_admin()) else {
        return unauthorized();
    };
    let own = me == Who::BUILT_IN;
    let token = bearer(&headers);
    match r.with_store(|s| s.change_admin_password(&req.password, own.then_some(token.as_str()))) {
        Ok(()) => {
            if !own {
                r.kill_sessions(
                    "The admin password was changed. Please sign in again",
                    built_in_admin_session,
                );
            }
            r.audit.record(
                r.api_entry("admin_password", &ext, &headers, "")
                    .with("login", "admin"),
            );
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct AdminOffReq {
    off: bool,
    /// The new password when turning it on again.
    #[serde(default)]
    password: Option<String>,
}

/// Turn the built-in "admin" sign-in off (needs another administrator
/// account) or on again with a new password.
async fn api_admin_off(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<AdminOffReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    // Who asked, before turning "admin" off makes the request nobody's.
    let entry = r
        .api_entry("admin_off", &ext, &headers, "")
        .with("on", !req.off);
    let was_off = r.read_store(|s| s.admin_off);
    match r.with_store(|s| s.set_admin_off(req.off, req.password.as_deref())) {
        Ok(()) => {
            if req.off && !was_off {
                r.kill_sessions(
                    "The built-in admin sign-in was turned off",
                    built_in_admin_session,
                );
            }
            if req.off != was_off {
                r.audit.record(entry);
            }
            Json(json!({"ok": true, "admin_off": req.off})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct RoleReq {
    role: String,
}

async fn api_user_role(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<RoleReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let role = match parse_role(Some(&req.role)) {
        Ok(role) => role,
        Err(e) => return e,
    };
    if own_account(&r, &headers, &id) {
        return bad(StoreError::InvalidRequest(
            "you can't change your own role".into(),
        ));
    }
    let before = r.read_store(|s| s.users.get(&id).map(|u| u.role));
    match r.with_store(|s| s.set_user_role(&id, role)) {
        Ok(()) => {
            if before != Some(role) {
                // What they had open was opened with the old role (a shell,
                // computers no longer theirs): they connect again.
                r.kill_sessions("Your access was changed by the administrator", |s| {
                    s.user.as_deref() == Some(id.as_str())
                });
                let (name, login) = account_names(&r, &id);
                r.audit.record(
                    r.api_entry("account_role", &ext, &headers, "")
                        .with("account", name)
                        .with("login", login)
                        .with("account_role", role.as_str()),
                );
            }
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

/// Disconnect users from the computers they may no longer reach: taken
/// away, or their access window is over (checked by the housekeeping too).
pub fn kill_lost_access(r: &Relay) {
    let now = now_secs();
    // (user, machine) → why they may not, for users' sessions only.
    let lost: Vec<(String, String, &'static str)> = r.read_store(|s| {
        r.session_list()
            .into_iter()
            .filter_map(|v| {
                let u = s.users.get(v.user.as_deref()?)?;
                if u.role != Role::User {
                    return None;
                }
                let why = if !u.access_open(now) {
                    ACCESS_ENDED
                } else if !s.can_access(&Who::User(u.id.clone()), &v.machine_id, now) {
                    "You can't use this computer any more"
                } else {
                    return None;
                };
                Some((u.id.clone(), v.machine_id, why))
            })
            .collect()
    });
    for why in [ACCESS_ENDED, "You can't use this computer any more"] {
        r.kill_sessions(why, |v| {
            lost.iter().any(|(u, m, w)| {
                *w == why && v.user.as_deref() == Some(u.as_str()) && v.machine_id == *m
            })
        });
    }
}

/// What a user is told when their access window closes.
pub const ACCESS_ENDED: &str =
    "Your access time is over. Ask an administrator to let you in again.";

#[derive(Deserialize)]
struct AccessReq {
    /// 1, 3, 6 or 12 (`grants::ACCESS_HOURS`); 0 = take access away / turn
    /// the request down.
    hours: u64,
}

/// Let a user use their computers for some hours, or take it away
/// (administrators).
async fn api_user_access(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<AccessReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let now = now_secs();
    let before = r.read_store(|s| s.users.get(&id).map(|u| (u.access_open(now), u.access_asked)));
    match r.with_store(|s| s.set_user_access(&id, req.hours, now)) {
        Ok(until) => {
            let (name, login) = account_names(&r, &id);
            if req.hours > 0 {
                r.audit.record(
                    r.api_entry("access_given", &ext, &headers, "")
                        .with("account", name)
                        .with("login", login)
                        .with("hours", req.hours)
                        .with("until", until),
                );
            } else {
                kill_lost_access(&r);
                let (was_open, asked) = before.unwrap_or_default();
                if was_open || asked > 0 {
                    r.audit.record(
                        r.api_entry("access_taken", &ext, &headers, "")
                            .with("account", name)
                            .with("login", login)
                            .with("declined", !was_open),
                    );
                }
            }
            Json(json!({"ok": true, "access_until": until})).into_response()
        }
        Err(e) => bad(e),
    }
}

/// A user asks the administrators to let them use their computers.
async fn api_ask_access(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
) -> Response {
    let Some(Who::User(id)) = who(&r, &headers) else {
        return match who(&r, &headers) {
            Some(_) => bad(StoreError::InvalidRequest(
                "administrators always have access".into(),
            )),
            None => unauthorized(),
        };
    };
    let now = now_secs();
    let was = r.read_store(|s| s.users.get(&id).map_or(0, |u| u.access_asked));
    match r.with_store(|s| s.ask_access(&id, now)) {
        Ok(()) => {
            if was == 0 {
                r.audit.record(r.api_entry("access_asked", &ext, &headers, ""));
            }
            let asked = r.read_store(|s| s.users.get(&id).map_or(0, |u| u.access_asked));
            Json(json!({"ok": true, "access_asked": asked})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct MachinesReq {
    machines: Vec<String>,
}

/// Give a user exactly these computers.
async fn api_user_machines(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<MachinesReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.set_user_machines(&id, &req.machines)) {
        Ok(()) => {
            kill_lost_access(&r);
            let (name, login) = account_names(&r, &id);
            let computers = r.read_store(|s| {
                s.machines_of(&id)
                    .iter()
                    .filter_map(|m| s.machines.get(m))
                    .map(|m| m.name.clone())
                    .collect::<Vec<_>>()
            });
            r.audit.record(
                r.api_entry("account_computers", &ext, &headers, "")
                    .with("account", name)
                    .with("login", login)
                    .with("computers", computers.join(", ")),
            );
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct UsersReq {
    users: Vec<String>,
}

/// Let exactly these users reach a computer.
async fn api_machine_users(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<UsersReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.set_machine_users(&id, &req.users)) {
        Ok(()) => {
            kill_lost_access(&r);
            let names = r.read_store(|s| {
                s.machines
                    .get(&id)
                    .map(|m| {
                        m.users
                            .iter()
                            .filter_map(|u| s.users.get(u))
                            .map(|u| u.name.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            });
            r.audit.record(
                r.api_entry("computer_users", &ext, &headers, &id)
                    .with("users", names.join(", ")),
            );
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct RenameReq {
    name: String,
}

async fn api_rename(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<RenameReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let entry = r.api_entry("rename", &ext, &headers, &id);
    match r.with_store(|s| s.rename_machine(&id, &req.name)) {
        Ok(()) => {
            r.audit.record(entry.with("to", r.computer_name(&id)));
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct NotesReq {
    notes: String,
}

async fn api_notes(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<NotesReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.set_notes(&id, &req.notes)) {
        Ok(()) => {
            r.audit.record(
                r.api_entry("notes", &ext, &headers, &id)
                    .with("chars", req.notes.chars().count()),
            );
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct TagReq {
    name: String,
    color: String,
}

/// Make a new tag (admin): answers the tag with its id.
async fn api_create_tag(
    State(r): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<TagReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.create_tag(&req.name, &req.color)) {
        Ok(tag) => Json(tag).into_response(),
        Err(e) => bad(e),
    }
}

/// Rename or recolour a tag (admin).
async fn api_edit_tag(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<TagReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.edit_tag(&id, &req.name, &req.color)) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => bad(e),
    }
}

/// Remove a tag from the server and every computer (admin).
async fn api_delete_tag(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.delete_tag(&id)) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct MachineTagsReq {
    tags: Vec<String>,
}

/// Replace a computer's tags (admin).
async fn api_machine_tags(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<MachineTagsReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| s.set_machine_tags(&id, &req.tags)) {
        Ok(()) => {
            let names: Vec<String> = r.read_store(|s| {
                let ids = s
                    .machines
                    .get(&id)
                    .map(|m| m.tags.clone())
                    .unwrap_or_default();
                ids.iter()
                    .filter_map(|t| s.tags.get(t).map(|t| t.name.clone()))
                    .collect()
            });
            r.audit
                .record(r.api_entry("tags", &ext, &headers, &id).with("tags", names));
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

/// Small pictures of a computer's screens (admin, or the person it belongs to).
async fn api_preview(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(who) = who(&r, &headers) else {
        return unauthorized();
    };
    if !r.read_store(|s| s.can_access(&who, &id, now_secs())) {
        return (StatusCode::FORBIDDEN, "not your computer").into_response();
    }
    match r.preview(&id, None).await {
        Ok(p) => Json(p).into_response(),
        Err((code, msg)) => (code, msg).into_response(),
    }
}

/// One screen of a computer at full size, for "Take screenshot" (same access as previews).
async fn api_screenshot(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path((id, index)): Path<(String, u8)>,
) -> Response {
    let Some(who) = who(&r, &headers) else {
        return unauthorized();
    };
    if !r.read_store(|s| s.can_access(&who, &id, now_secs())) {
        return (StatusCode::FORBIDDEN, "not your computer").into_response();
    }
    match r.preview(&id, Some(index)).await {
        Ok(p) => {
            r.audit.record(
                r.api_entry("screenshot", &ext, &headers, &id)
                    .with("screen", index),
            );
            Json(p).into_response()
        }
        Err((code, msg)) => (code, msg).into_response(),
    }
}

/// Make a computer's helper install the published version now (administrator).
async fn api_update_machine(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.force_update(&id) {
        Ok(v) => {
            r.audit.record(
                r.api_entry("update", &ext, &headers, &id)
                    .with("version", v.clone()),
            );
            Json(json!({"ok": true, "version": v})).into_response()
        }
        Err(e) => bad(e),
    }
}

/// Wake a sleeping computer (Wake-on-LAN): the administrator, or the person
/// it belongs to. Temporary links have no sign-in, so never.
async fn api_wake(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(who) = who(&r, &headers) else {
        return unauthorized();
    };
    if !r.read_store(|s| s.can_access(&who, &id, now_secs())) {
        return (StatusCode::FORBIDDEN, "not your computer").into_response();
    }
    match r.wake(&id) {
        Ok(via) => {
            r.audit.record(
                r.api_entry("wake", &ext, &headers, &id)
                    .with("via", via.clone()),
            );
            Json(json!({"ok": true, "via": via})).into_response()
        }
        Err(e) => bad(e),
    }
}

async fn api_restart(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    api_power(r, ext, headers, id, PowerAction::Restart).await
}

async fn api_shutdown(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    api_power(r, ext, headers, id, PowerAction::Shutdown).await
}

/// Restart / shut down a computer (administrators only; the app asks first).
/// Audited whether or not the computer took it.
async fn api_power(
    r: Shared,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    id: String,
    action: PowerAction,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if !r.read_store(|s| s.machines.contains_key(&id)) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Unknown computer"})),
        )
            .into_response();
    }
    let result = r.power(&id, action).await;
    let entry = r.api_entry(action.name(), &ext, &headers, &id);
    match result {
        Ok(()) => {
            r.audit.record(entry);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => {
            r.audit.record(entry.with("error", e.clone()));
            bad(e)
        }
    }
}

/// When a computer was used, day by day (`crate::activity_history`;
/// administrators only, like the live activity). 503 while the history
/// can't be read.
async fn api_activity_history(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if !r.read_store(|s| s.machines.contains_key(&id)) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Unknown computer"})),
        )
            .into_response();
    }
    let now = now_secs();
    match r.activity_history.read(&id, now).await {
        Some(slots) => Json(crate::activity_history::summarize(&slots, now)).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "The activity history can't be read right now"})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct AppsQuery {
    days: Option<u32>,
}

/// Which programs a computer's person used over the last `days` days
/// (`crate::app_usage`; administrators only). 503 while it can't be read.
async fn api_app_usage(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<AppsQuery>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if !r.read_store(|s| s.machines.contains_key(&id)) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Unknown computer"})),
        )
            .into_response();
    }
    let now = now_secs();
    let days = q.days.unwrap_or(crate::app_usage::KEEP_DAYS as u32);
    match r.activity_history.read_apps(&id, now).await {
        Some(times) => Json(crate::app_usage::summarize(&times, now, days)).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "The programs used can't be read right now"})),
        )
            .into_response(),
    }
}

/// Start the UPS self-test of a computer (administrators only). Audited
/// (`ups_test`) whether or not it started.
async fn api_ups_test(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if !r.read_store(|s| s.machines.contains_key(&id)) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Unknown computer"})),
        )
            .into_response();
    }
    let result = r.ups_test(&id).await;
    let entry = r.api_entry("ups_test", &ext, &headers, &id);
    match result {
        Ok(()) => {
            r.audit.record(entry);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => {
            r.audit.record(entry.with("error", e.clone()));
            bad(e)
        }
    }
}

/// Update every online helper that is older than the published version.
async fn api_update_all(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if r.release_version().is_none() {
        return bad("No version is published for computers yet");
    }
    let updating = r.force_update_all();
    r.audit.record(
        r.api_entry("update_all", &ext, &headers, "")
            .with("computers", json!(updating)),
    );
    Json(json!({"ok": true, "updating": updating})).into_response()
}

#[derive(Deserialize)]
struct LocateReq {
    on: bool,
}

/// Shows (or hides) the "Locate" tray icon on every computer (admin).
async fn api_locate(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<LocateReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    r.set_locate(req.on);
    r.audit
        .record(r.api_entry("locate", &ext, &headers, "").with("on", req.on));
    Json(json!({"ok": true, "locate": req.on})).into_response()
}

#[derive(Deserialize)]
struct AnnounceReq {
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default = "announce_read_default")]
    read_secs: u32,
}

fn announce_read_default() -> u32 {
    crate::grants::ANNOUNCE_READ_DEFAULT
}

/// Shows a message on every computer, on top of everything, until it is
/// switched off (admin).
async fn api_announce(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<AnnounceReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.set_announcement(&req.title, &req.text, req.read_secs) {
        Ok(m) => {
            r.audit.record(
                r.api_entry("announce", &ext, &headers, "")
                    .with("title", m.title.clone())
                    .with("text", m.text.clone())
                    .with("read_secs", m.read_secs),
            );
            Json(json!({"ok": true, "message": m})).into_response()
        }
        Err(e) => bad(e),
    }
}

/// Takes the message away from every computer (admin).
async fn api_announce_off(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if let Some(was) = r.clear_announcement() {
        r.audit.record(
            r.api_entry("announce_off", &ext, &headers, "")
                .with("title", was.message.title)
                .with("confirmed", was.confirmed.len()),
        );
    }
    Json(json!({"ok": true})).into_response()
}

async fn api_remove_machine(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let entry = r.api_entry("remove_computer", &ext, &headers, &id);
    match r.with_store(|s| s.remove_machine(&id)) {
        Ok(_) => {
            r.audit.record(entry);
            r.forget_machine(&id, "This computer was removed by the administrator");
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct UninstallReq {
    /// The computer's name, typed by the administrator.
    #[serde(default)]
    confirm: String,
}

/// Remove the Farlink host from a computer and the computer from the list
/// (administrators only, `crate::uninstall`). The computer's name must be
/// typed (`confirm`), checked here too. Audited (`uninstall`) whether or not
/// it was done.
async fn api_uninstall(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<UninstallReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let Some(name) = r.read_store(|s| s.machines.get(&id).map(|m| m.name.clone())) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Unknown computer"})),
        )
            .into_response();
    };
    if !crate::uninstall::confirmed(&req.confirm, &name) {
        return bad(format!(
            "Type the computer's name ({name}) to uninstall its Farlink host"
        ));
    }
    let result = r.uninstall(&id).await;
    let entry = r.api_entry("uninstall", &ext, &headers, &id);
    match result {
        Ok(()) => {
            r.audit.record(entry);
            let _ = r.with_store(|s| s.remove_machine(&id));
            r.forget_machine(&id, "The Farlink host was uninstalled from this computer");
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => {
            r.audit.record(entry.with("error", e.clone()));
            bad(e)
        }
    }
}

#[derive(Deserialize)]
pub struct GrantReq {
    pub machine_id: String,
    pub minutes: u64,
    pub view_only: bool,
    #[serde(default)]
    pub label: String,
}

async fn api_create_grant(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Json(req): Json<GrantReq>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    match r.with_store(|s| {
        s.create_grant(
            &req.machine_id,
            req.minutes,
            req.view_only,
            &req.label,
            now_secs(),
        )
    }) {
        Ok(g) => {
            r.audit.record(
                r.api_entry("link_created", &ext, &headers, &req.machine_id)
                    .with("label", req.label.clone())
                    .with("view_only", req.view_only)
                    .with("minutes", req.minutes),
            );
            Json(json!({"token": g.token, "url": r.grant_url(&g.token), "expires": g.expires}))
                .into_response()
        }
        Err(e) => bad(e),
    }
}

async fn api_revoke(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let grant = r.read_store(|s| {
        s.grants
            .get(&token)
            .map(|g| (g.machine_id.clone(), g.label.clone()))
    });
    let changed = r.with_store(|s| s.revoke(&token));
    if let Some((machine, label)) = grant {
        r.audit.record(
            r.api_entry("link_withdrawn", &ext, &headers, &machine)
                .with("label", label),
        );
    }
    let ended = r.kill_sessions("The administrator withdrew this access", |s| {
        s.grant.as_deref() == Some(token.as_str())
    });
    Json(json!({"ok": true, "withdrawn": changed, "sessions_ended": ended})).into_response()
}

async fn api_end_session(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    let machine = r
        .sessions
        .lock()
        .unwrap()
        .get(&id)
        .map(|e| e.view.machine_id.clone());
    let n = r.kill_sessions("The administrator ended this session", |s| s.id == id);
    if let Some(machine) = machine {
        r.audit.record(
            r.api_entry("end_session", &ext, &headers, &machine)
                .session(&id),
        );
    }
    Json(json!({"ok": n > 0})).into_response()
}

/// Ask the server to look for a new release now (and install it).
async fn api_check_update(State(r): State<Shared>, headers: HeaderMap) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    if r.update_status().source.is_none() {
        return bad(
            "Automatic updates are off. Set \"update_from_github\" in the server settings.",
        );
    }
    r.set_update_status(|s| s.checking = true);
    r.update_now.notify_one();
    Json(json!({"ok": true})).into_response()
}

async fn api_rotate(State(r): State<Shared>, headers: HeaderMap) -> Response {
    if !is_admin(&r, &headers) {
        return unauthorized();
    }
    r.with_store(|s| s.rotate_enroll_token(now_secs()));
    Json(json!({"install_url": r.install_url()})).into_response()
}

/// Public info about a temporary link (used by the desktop app).
async fn api_guest_info(State(r): State<Shared>, Path(token): Path<String>) -> Response {
    let now = now_secs();
    let info = r.read_store(|s| {
        s.active_grant(&token, now).map(|g| {
            let m = s.machines.get(&g.machine_id);
            json!({
                "machine_id": g.machine_id,
                "name": m.map(|m| m.name.clone()).unwrap_or_default(),
                "os": m.map(|m| m.os.clone()).unwrap_or_default(),
                "view_only": g.view_only,
                "expires": g.expires,
                "label": g.label,
            })
        })
    });
    match info {
        Some(v) => Json(v).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "This link has expired or was withdrawn"})),
        )
            .into_response(),
    }
}

// ------------------------------------------------------------------ WebSockets

async fn ws_agent(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let public = Some(client_key(&ext, &headers)).filter(|k| k != "unknown");
    // Room for a full-size screenshot (PNG up to `codec::SCREENSHOT_PNG_MAX`, base64).
    ws.max_message_size(24 << 20)
        .max_frame_size(24 << 20)
        .on_upgrade(move |socket| agent_loop(r, socket, public))
}

async fn agent_loop(r: Shared, socket: WebSocket, public: Option<String>) {
    let (mut sink, mut stream) = socket.split();
    let first = match tokio::time::timeout(Duration::from_secs(15), stream.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<AgentMsg>(t.as_str()).ok(),
        _ => None,
    };
    let Some(AgentMsg::Register {
        enroll_token,
        machine_id,
        secret,
        hostname,
        os,
        version,
        target,
        monitors,
        install_id,
    }) = first
    else {
        return;
    };
    let enrolling = enroll_token.is_some() && machine_id.is_none();
    let version_before = machine_id
        .as_deref()
        .and_then(|m| r.read_store(|s| s.machines.get(m).map(|m| m.version.clone())));
    let info = HostInfo {
        hostname,
        os,
        version: version.clone(),
        target,
        monitors,
    };
    let result = r.with_store(|s| {
        s.register(
            enroll_token.as_deref(),
            machine_id.as_deref(),
            secret.as_deref(),
            info,
            now_secs(),
        )
    });
    let (id, secret, name) = match result {
        Ok(v) => {
            // A new computer from an install: its log now belongs to it.
            if enrolling && let Some(install) = install_id.as_deref() {
                r.install_logs.link(install, &v.0);
            }
            v
        }
        Err(e) => {
            let msg = AgentMsg::Rejected {
                reason: e.to_string(),
            };
            let _ = sink
                .send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
                .await;
            return;
        }
    };
    let reply = AgentMsg::Registered {
        machine_id: id.clone(),
        secret,
        name: name.clone(),
    };
    if sink
        .send(Message::Text(serde_json::to_string(&reply).unwrap().into()))
        .await
        .is_err()
    {
        return;
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let conn = random_token(8);
    if let Some(old) = r.agents.lock().unwrap().insert(
        id.clone(),
        AgentConn {
            tx: tx.clone(),
            conn: conn.clone(),
            version: version.clone(),
            stats: None,
            activity: None,
            public: public.clone(),
            offered: None,
        },
    ) {
        drop(old); // an older connection of the same machine: its loop ends (rx gives None)
    }
    r.asleep.lock().unwrap().remove(&id);
    log::info!("'{name}' online ({version})");
    if let Some(before) = version_before {
        let (r2, machine, v) = (r.clone(), id.clone(), version.clone());
        tokio::task::spawn_blocking(move || r2.log_update_success(&machine, &before, &v));
    }
    {
        // Back with the version it was asked to install: the update worked.
        let mut forced = r.forced_updates.lock().unwrap();
        if forced.get(&id).is_some_and(|f| f.version == version) {
            forced.remove(&id);
        }
    }
    let _ = tx.send(AgentMsg::Locate {
        on: r.read_store(|s| s.locate),
    });
    let _ = tx.send(r.read_store(|s| s.announce_msg()));
    // An older host is told now if nobody uses the computer, else later
    // (housekeeping).
    r.offer_updates();
    // Only the `agents` entry may keep the channel open: when a newer connection
    // of the same machine replaces it, `rx` ends and this socket is closed, so
    // that helper reconnects. Kept open, it went on answering pings while the
    // relay had forgotten it, and showed as offline for good once the newer
    // connection (a second copy of the helper) went away.
    drop(tx);
    // A sleeping or unplugged computer leaves its connection open but silent:
    // only our own pings show that nobody is there any more.
    let ping_every = r
        .cfg
        .agent_ping
        .unwrap_or(Duration::from_secs(crate::proto::AGENT_PING_SECS));
    let silent_limit = ping_every * crate::proto::AGENT_SILENT_PINGS;
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    // Once the network buffers are full, a send to a dead peer would wait forever.
    let send_limit = Duration::from_secs(10);
    let mut why = "closed";
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(m) => {
                    let stop = matches!(m, AgentMsg::Rejected { .. });
                    let text = Message::Text(serde_json::to_string(&m).unwrap().into());
                    if !matches!(tokio::time::timeout(send_limit, sink.send(text)).await, Ok(Ok(()))) || stop { break; }
                }
                None => {
                    why = "replaced by a newer connection";
                    break;
                }
            },
            _ = ping.tick() => {
                if heard.elapsed() >= silent_limit {
                    why = "stopped answering";
                    break;
                }
                if !matches!(tokio::time::timeout(send_limit, sink.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) {
                    break;
                }
            }
            msg = stream.next() => {
                if matches!(msg, Some(Ok(_))) {
                    heard = Instant::now();
                }
                match msg {
                Some(Ok(Message::Text(t))) => match serde_json::from_str::<AgentMsg>(t.as_str()) {
                    Ok(AgentMsg::Preview { req, shots }) => r.preview_arrived(&id, req, shots),
                    Ok(AgentMsg::PowerDone { req, error }) => r.power_answered(&id, req, error),
                    Ok(AgentMsg::UpsTestDone { req, error }) => r.power_answered(&id, req, error),
                    Ok(AgentMsg::UninstallDone { req, error }) => r.power_answered(&id, req, error),
                    Ok(AgentMsg::UpdateFailed { version, error, log }) => {
                        let r2 = r.clone();
                        let (machine, v, e) = (id.clone(), version.clone(), error.clone());
                        tokio::task::spawn_blocking(move || r2.log_update_failure(&machine, &v, &e, &log));
                        r.update_failed(&id, version, error);
                    }
                    Ok(AgentMsg::Located) => r.located(&id),
                    Ok(AgentMsg::AnnounceConfirmed { id: msg, user }) => r.announcement_confirmed(&id, &msg, &user),
                    Ok(AgentMsg::Activity { mouse, keys }) => {
                        if let Some(a) = r.agents.lock().unwrap().get_mut(&id).filter(|a| a.conn == conn) {
                            a.activity = Some(crate::activity::Activity { mouse: mouse.max(0.0), keys });
                        }
                    }
                    Ok(AgentMsg::ActivitySlots { slots }) => {
                        if r.agents.lock().unwrap().get(&id).is_some_and(|a| a.conn == conn) {
                            r.activity_history.record(&id, slots, now_secs());
                        }
                    }
                    Ok(AgentMsg::AppUsage { times }) => {
                        if r.agents.lock().unwrap().get(&id).is_some_and(|a| a.conn == conn) {
                            r.activity_history.record_apps(&id, times, now_secs());
                        }
                    }
                    Ok(AgentMsg::DiskHealth { disks }) => {
                        if r.agents.lock().unwrap().get(&id).is_some_and(|a| a.conn == conn) {
                            let bad = disks.iter().filter(|d| d.health != crate::disk_health::Health::Healthy).count();
                            log::info!("'{name}': health of {} disk(s) ({bad} not reported healthy)", disks.len());
                            r.with_disks(|d| d.record(&id, disks, now_secs()));
                        }
                    }
                    Ok(AgentMsg::Ups { units }) => {
                        if r.agents.lock().unwrap().get(&id).is_some_and(|a| a.conn == conn) {
                            if let Some(u) = units.iter().find(|u| u.on_battery) {
                                log::info!("'{name}': {} is on battery ({})", u.name(), u.charge_text());
                            }
                            r.record_ups(&id, units);
                        }
                    }
                    Ok(AgentMsg::Sleeping) => {
                        if r.agents.lock().unwrap().get(&id).is_some_and(|a| a.conn == conn) {
                            r.asleep.lock().unwrap().insert(id.clone());
                        }
                        why = "going to sleep";
                        break;
                    }
                    Ok(AgentMsg::Heartbeat { monitors, stats }) => {
                        if let Some(s) = &stats {
                            r.load.lock().unwrap().entry(id.clone()).or_default().push(now_secs(), s);
                        }
                        let wake = stats.as_ref().and_then(|s| crate::wake::WakeInfo::from_stats(s, public.clone()));
                        if stats.is_some()
                            && let Some(a) = r.agents.lock().unwrap().get_mut(&id).filter(|a| a.conn == conn)
                        {
                            a.stats = stats;
                        }
                        // Saved only when it changed (heartbeats come every 30 s).
                        if wake.is_some() && r.read_store(|s| s.machines.get(&id).is_some_and(|m| m.wake != wake)) {
                            r.with_store(|s| if let Some(m) = s.machines.get_mut(&id) { m.wake = wake; });
                        }
                        let changed = r.read_store(|s| s.machines.get(&id).is_some_and(|m| m.monitors != monitors));
                        if changed {
                            r.with_store(|s| if let Some(m) = s.machines.get_mut(&id) { m.monitors = monitors; m.last_seen = now_secs(); });
                        } else if let Some(m) = r.store.lock().unwrap().machines.get_mut(&id) {
                            m.last_seen = now_secs();
                        }
                    }
                    _ => {}
                },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
                }
            }
        }
    }
    {
        let mut agents = r.agents.lock().unwrap();
        if agents.get(&id).is_some_and(|a| a.conn == conn) {
            agents.remove(&id);
        }
    }
    r.with_store(|s| {
        if let Some(m) = s.machines.get_mut(&id) {
            m.last_seen = now_secs();
        }
    });
    log::info!("'{name}' offline ({why})");
}

async fn ws_host_session(
    State(r): State<Shared>,
    Path(session): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let machine = q.get("machine").cloned().unwrap_or_default();
    let secret = q.get("secret").cloned().unwrap_or_default();
    let ok_secret = r.read_store(|s| {
        s.machines.get(&machine).is_some_and(|m| {
            crate::util::constant_time_eq(&m.secret_hash, &sha256_hex(secret.as_bytes()))
        })
    });
    let pending = {
        let mut p = r.pending.lock().unwrap();
        match p.get(&session) {
            Some(x) if ok_secret && x.machine_id == machine => p.remove(&session),
            _ => None,
        }
    };
    let Some(pending) = pending else {
        return (StatusCode::FORBIDDEN, "unknown session").into_response();
    };
    ws.max_message_size(8 << 20)
        .on_upgrade(move |socket| async move {
            let _ = pending.tx.send(socket);
        })
}

async fn ws_view(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(machine): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let token = q.get("token").cloned().unwrap_or_default();
    let Some(who) = r.read_store(|s| s.who(&token, now_secs())) else {
        return (StatusCode::UNAUTHORIZED, "sign in first").into_response();
    };
    // People only reach their own computers.
    let (allowed, name) = r.read_store(|s| (s.can_access(&who, &machine, now_secs()), s.display_name(&who)));
    if !allowed {
        return (StatusCode::FORBIDDEN, "not your computer").into_response();
    }
    let mut actor = r.actor(&who, &ext, &headers);
    let admin = who.is_admin();
    let user = who.account().map(str::to_string);
    let view_only = q.get("view_only").is_some_and(|v| v == "1" || v == "true");
    // A label for the session list, and `farlink mcp` is administrators' only.
    let mcp = q.get("client").is_some_and(|c| c == "mcp");
    if mcp && !admin {
        return (StatusCode::FORBIDDEN, MCP_ADMINS_ONLY).into_response();
    }
    actor.client = if mcp {
        "mcp"
    } else if actor.client == "browser" {
        "browser"
    } else {
        "app"
    };
    ws.max_message_size(1 << 20).on_upgrade(move |socket| {
        let by = if admin {
            ConnectedBy::Admin {
                assistant: mcp,
                // An account's name; the built-in "admin" has none.
                name: if user.is_some() {
                    name.clone()
                } else {
                    String::new()
                },
            }
        } else {
            ConnectedBy::Person { name: name.clone() }
        };
        viewer_loop(
            r, socket, machine, view_only, None, user, admin, name, mcp, by, actor,
        )
    })
}

async fn ws_guest(
    State(r): State<Shared>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    Path(token): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let now = now_secs();
    let grant = r.with_store(|s| {
        let g = s.grants.get_mut(&token).filter(|g| g.is_active(now))?;
        g.uses += 1;
        Some((g.machine_id.clone(), g.view_only, g.label.clone()))
    });
    let Some((machine, view_only, label)) = grant else {
        return (
            StatusCode::FORBIDDEN,
            "This link has expired or was withdrawn",
        )
            .into_response();
    };
    let who = if label.is_empty() {
        "Temporary link".to_string()
    } else {
        format!("Link: {label}")
    };
    let actor = crate::audit::Actor {
        role: "link",
        name: label.clone(),
        client: if client_kind(&headers) == "browser" {
            "browser"
        } else {
            "app"
        },
        ip: client_ip(&ext, &headers)
            .map(|ip| ip.to_string())
            .unwrap_or_default(),
    };
    let by = ConnectedBy::Link { label };
    ws.max_message_size(1 << 20).on_upgrade(move |socket| {
        viewer_loop(
            r,
            socket,
            machine,
            view_only,
            Some(token),
            None,
            false,
            who,
            false,
            by,
            actor,
        )
    })
}

/// Ends a person's control session nobody has used for a while
/// (`ServerConfig.person_idle_secs`). Use = mouse/keyboard input or a file
/// request seen on the relay, or any helper report of what was done
/// (`SessionMsg::Audit`, sent on the relay socket on either path: input is
/// reported once a minute). Watching only, or a view-only session, never
/// ends it; switching to control starts the clock again.
#[derive(Debug, Clone)]
pub struct IdleWatch {
    limit: Option<Duration>,
    last: Instant,
}

impl IdleWatch {
    /// `limit`: `None` = never ends (administrators, links, setting 0).
    pub fn new(limit: Option<Duration>, now: Instant) -> IdleWatch {
        IdleWatch { limit, last: now }
    }

    pub fn used(&mut self, now: Instant) {
        self.last = self.last.max(now);
    }

    /// Has the session been unused (and in control) for too long?
    pub fn expired(&self, now: Instant, view_only: bool) -> bool {
        !view_only
            && self
                .limit
                .is_some_and(|l| now.saturating_duration_since(self.last) >= l)
    }

    /// How often to look: often enough to end it within ~1/10 of the limit.
    pub fn check_every(&self) -> Duration {
        self.limit
            .map(|l| (l / 10).clamp(Duration::from_millis(50), Duration::from_secs(30)))
            .unwrap_or(Duration::from_secs(3600))
    }

    /// Why the session ended, for the viewer and the audit log.
    pub fn reason(&self) -> String {
        let secs = self.limit.map(|l| l.as_secs()).unwrap_or(0);
        let span = if secs >= 3600 && secs % 3600 == 0 {
            match secs / 3600 {
                1 => "1 hour".to_string(),
                h => format!("{h} hours"),
            }
        } else if secs >= 60 && secs % 60 == 0 {
            match secs / 60 {
                1 => "1 minute".to_string(),
                m => format!("{m} minutes"),
            }
        } else {
            format!("{secs} seconds")
        };
        format!("Disconnected: the remote computer was not used for {span}")
    }
}

/// Does this viewer message count as using the computer? Mouse clicks,
/// keys, typed text, scrolling (what [`crate::audit::InputTally`] counts;
/// a pointer that only moves doesn't) and file requests.
pub fn viewer_message_is_use(text: &str) -> bool {
    if !(text.starts_with(r#"{"t":"input""#) || text.starts_with(r#"{"t":"fs_"#)) {
        return false;
    }
    match serde_json::from_str::<SessionMsg>(text) {
        Ok(SessionMsg::Input { event }) => {
            let mut t = crate::audit::InputTally::default();
            t.count(&event);
            t.take().is_some()
        }
        Ok(m) => m.is_file_request(),
        Err(_) => false,
    }
}

async fn send_closed(sink: &mut futures_util::stream::SplitSink<WebSocket, Message>, reason: &str) {
    let m = SessionMsg::Closed {
        reason: reason.to_string(),
    };
    let _ = sink
        .send(Message::Text(serde_json::to_string(&m).unwrap().into()))
        .await;
    let _ = sink.close().await;
}

/// Should a message from the viewer reach the host? `shell`: the viewer is
/// the administrator (only they may use the remote shell).
pub fn viewer_message_allowed(text: &str, view_only: bool, shell: bool) -> bool {
    match serde_json::from_str::<SessionMsg>(text) {
        // Mode changes go through the relay's own check, never straight to the host.
        Ok(m) => {
            !(view_only && m.is_control())
                && !(!shell && m.is_shell_request())
                && !matches!(
                    m,
                    SessionMsg::Hello { .. }
                        | SessionMsg::Closed { .. }
                        | SessionMsg::SetViewOnly { .. }
                        | SessionMsg::ViewMode { .. }
                        | SessionMsg::Timing { .. }
                        | SessionMsg::DirectInfo { .. }
                        | SessionMsg::Audit { .. }
                        | SessionMsg::Latency { .. }
                )
        }
        Err(_) => false,
    }
}

/// May this text message from the host reach the viewer? Copied text never
/// goes to view-only viewers (the host holds it back too).
/// The round trip a host message reports (`timing` or `latency`), if any.
fn session_rtt(text: &str) -> Option<f32> {
    if !(text.starts_with(r#"{"t":"timing""#) || text.starts_with(r#"{"t":"latency""#)) {
        return None;
    }
    match serde_json::from_str(text).ok()? {
        SessionMsg::Timing { rtt_ms, .. } => rtt_ms,
        SessionMsg::Latency { rtt_ms } => Some(rtt_ms),
        _ => None,
    }
    .filter(|r| r.is_finite() && *r >= 0.0)
}

pub fn host_message_allowed(text: &str, view_only: bool) -> bool {
    !(view_only && text.trim_start().starts_with(r#"{"t":"clipboard""#))
}

async fn viewer_loop(
    r: Shared,
    viewer: WebSocket,
    machine: String,
    view_only: bool,
    grant: Option<String>,
    user: Option<String>,
    admin: bool,
    who: String,
    mcp: bool,
    by: ConnectedBy,
    actor: crate::audit::Actor,
) {
    let (mut vs, mut vr) = viewer.split();
    let computer = r.computer_name(&machine);
    let mode_word = |v: bool| if v { "view" } else { "control" };
    // A view-only temporary link stays view-only; everyone else may switch.
    let locked = grant.is_some() && view_only;
    // The remote shell: administrators only (no user, no temporary link).
    let shell = grant.is_none() && admin;
    // A person's control session ends after a while unused.
    let person = grant.is_none() && !admin && user.is_some();
    let idle_limit =
        (person && r.cfg.person_idle_secs > 0).then(|| Duration::from_secs(r.cfg.person_idle_secs));
    let mut view_only = view_only;
    let (session_id, host, mut kill) = match r
        .open_session(&machine, view_only, shell, grant, user, who, mcp, by)
        .await
    {
        Ok(x) => x,
        Err(reason) => {
            r.audit.record(
                crate::audit::Entry::new("connect_failed")
                    .on(&machine, &computer)
                    .by(&actor)
                    .with("mode", mode_word(view_only))
                    .with("reason", reason.clone()),
            );
            send_closed(&mut vs, &reason).await;
            return;
        }
    };
    let started = Instant::now();
    // Every line of this session names the computer, the session and who.
    let session_entry = {
        let (machine, computer, session_id, actor) = (
            machine.clone(),
            computer.clone(),
            session_id.clone(),
            actor.clone(),
        );
        move |event: &str| {
            crate::audit::Entry::new(event)
                .on(&machine, &computer)
                .session(&session_id)
                .by(&actor)
        }
    };
    r.audit.record(
        session_entry("connect")
            .with("mode", mode_word(view_only))
            .with("shell", shell),
    );
    let mode = |v: bool| {
        Message::Text(
            serde_json::to_string(&SessionMsg::ViewMode {
                view_only: v,
                locked,
            })
            .unwrap()
            .into(),
        )
    };
    let _ = vs.send(mode(view_only)).await;
    let (mut hs, mut hr) = host.split();
    // Direct connections allowed: both sides learn where to ask for their address.
    let stun_port = r.stun_live.load(Ordering::Relaxed);
    if stun_port != 0 {
        let info = SessionMsg::DirectInfo {
            stun_port,
            stun_servers: r.cfg.extra_stun_servers.clone(),
        };
        let info = Message::Text(serde_json::to_string(&info).unwrap().into());
        let _ = vs.send(info.clone()).await;
        let _ = hs.send(info).await;
    }
    let view_only_now = Arc::new(std::sync::atomic::AtomicBool::new(view_only));
    let down_view_only = view_only_now.clone();
    let idle = Arc::new(std::sync::Mutex::new(IdleWatch::new(
        idle_limit,
        Instant::now(),
    )));
    let down_idle = idle.clone();
    let mut idle_check = tokio::time::interval(idle.lock().unwrap().check_every());
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Pictures (host → viewer) flow in their own task: a big picture on its
    // way to a slow viewer never holds up mouse, keys and acks going back.
    let (to_viewer, mut to_viewer_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let (down_r, down_session, down_entry) = (r.clone(), session_id.clone(), session_entry.clone());
    // The viewer can't be reached any more: the session ends, but this task
    // goes on reading the helper until it closes, for its last audit reports.
    let viewer_gone = Arc::new(tokio::sync::Notify::new());
    let down_gone = viewer_gone.clone();
    let mut down = tokio::spawn(async move {
        let (mut viewer_ok, mut relay_open) = (true, true);
        let reason = loop {
            tokio::select! {
                m = hr.next() => match m {
                    Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => {
                        // What the helper did, for the audit log: never for the viewer.
                        if let Message::Text(t) = &msg
                            && t.as_str().starts_with(r#"{"t":"audit""#)
                        {
                            if let Ok(SessionMsg::Audit { action }) = serde_json::from_str(t.as_str()) {
                                // Done on the computer (either path): it is in use.
                                if !matches!(action, crate::audit::Action::Stream(_)) {
                                    down_idle.lock().unwrap().used(Instant::now());
                                }
                                let mut e = down_entry(action.event());
                                e.details = action.details();
                                down_r.audit.record(e);
                            }
                            continue;
                        }
                        // The round trip, for the sessions list: `latency` (direct path) is
                        // for the relay only, `timing` (relay path) goes on to the viewer.
                        if let Message::Text(t) = &msg
                            && let Some(rtt) = session_rtt(t.as_str())
                        {
                            if let Some(e) = down_r.sessions.lock().unwrap().get_mut(&down_session) {
                                e.view.rtt_ms = Some(rtt);
                            }
                            if t.as_str().starts_with(r#"{"t":"latency""#) {
                                continue;
                            }
                        }
                        if let Message::Text(t) = &msg
                            && !host_message_allowed(t.as_str(), down_view_only.load(std::sync::atomic::Ordering::Relaxed))
                        {
                            continue;
                        }
                        // The pictures' path, for the sessions list.
                        if let Message::Text(t) = &msg
                            && t.as_str().starts_with(r#"{"t":"path_switch""#)
                            && let Ok(SessionMsg::PathSwitch { direct }) = serde_json::from_str(t.as_str())
                        {
                            let changed = down_r.sessions.lock().unwrap().get_mut(&down_session).is_some_and(|e| {
                                let changed = e.view.direct != direct;
                                e.view.direct = direct;
                                if changed {
                                    e.view.rtt_ms = None; // measured on the other path
                                }
                                changed
                            });
                            if changed {
                                down_r.audit.record(down_entry("path").with("path", if direct { "direct" } else { "relay" }));
                            }
                        }
                        if viewer_ok && vs.send(msg).await.is_err() {
                            viewer_ok = false;
                            down_gone.notify_one();
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        break if relay_open && viewer_ok { "The remote computer ended the session".to_string() } else { String::new() };
                    }
                    _ => {}
                },
                m = to_viewer_rx.recv(), if relay_open => match m {
                    // The end of the session (`Closed` went just before): nothing more for the viewer.
                    Some(Message::Close(_)) => {
                        if viewer_ok {
                            let _ = vs.close().await;
                        }
                        viewer_ok = false;
                    }
                    Some(m) => if viewer_ok && vs.send(m).await.is_err() {
                        viewer_ok = false;
                        down_gone.notify_one();
                    },
                    None => relay_open = false,
                },
            }
        };
        (vs, reason)
    });
    let mut finished = None;
    let reason = loop {
        tokio::select! {
            m = vr.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(SessionMsg::SetViewOnly { view_only: want }) = serde_json::from_str::<SessionMsg>(t.as_str()) {
                        let next = want || locked;
                        if next != view_only {
                            view_only = next;
                            // Taking control starts the unused clock again.
                            idle.lock().unwrap().used(Instant::now());
                            view_only_now.store(view_only, std::sync::atomic::Ordering::Relaxed);
                            if let Some(e) = r.sessions.lock().unwrap().get_mut(&session_id) {
                                e.view.view_only = view_only;
                            }
                            r.audit.record(session_entry("mode").with("mode", mode_word(view_only)));
                            let m = SessionMsg::SetViewOnly { view_only };
                            if hs.send(Message::Text(serde_json::to_string(&m).unwrap().into())).await.is_err() {
                                break "The remote computer disconnected".to_string();
                            }
                        }
                        let _ = to_viewer.send(mode(view_only));
                        continue;
                    }
                    if !view_only && viewer_message_is_use(t.as_str()) {
                        idle.lock().unwrap().used(Instant::now());
                    }
                    if viewer_message_allowed(t.as_str(), view_only, shell) && hs.send(Message::Text(t)).await.is_err() {
                        break "The remote computer disconnected".to_string();
                    }
                }
                // Uploaded file pieces: control sessions only.
                Some(Ok(Message::Binary(b))) => {
                    if !view_only && crate::proto::FileChunk::decode(&b).is_some() {
                        idle.lock().unwrap().used(Instant::now());
                        if hs.send(Message::Binary(b)).await.is_err() {
                            break "The remote computer disconnected".to_string();
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break String::new(),
                _ => {}
            },
            done = &mut down => {
                let Ok((vs, reason)) = done else { break String::new() };
                finished = Some(vs);
                break reason;
            },
            _ = viewer_gone.notified() => break String::new(),
            _ = idle_check.tick(), if idle_limit.is_some() => {
                let watch = idle.lock().unwrap().clone();
                if watch.expired(Instant::now(), view_only) {
                    break watch.reason();
                }
            },
            _ = kill.changed() => {
                break kill.borrow().clone().unwrap_or_else(|| "Session ended".into());
            }
        }
    };
    {
        let mut sessions = r.sessions.lock().unwrap();
        if let Some(e) = sessions.remove(&session_id) {
            r.note_used(&e.view.machine_id);
        }
        r.connected.send_replace(sessions.len());
    }
    let bye = SessionMsg::Closed {
        reason: "viewer left".into(),
    };
    let _ = hs
        .send(Message::Text(serde_json::to_string(&bye).unwrap().into()))
        .await;
    let _ = hs.close().await;
    let vs = match finished {
        Some(vs) => Some(vs),
        None => {
            // The viewer hears why at once; the helper task still reads the
            // helper's last audit reports until it closes (5 s at most).
            if !reason.is_empty() {
                let closed = SessionMsg::Closed {
                    reason: reason.clone(),
                };
                let _ = to_viewer.send(Message::Text(
                    serde_json::to_string(&closed).unwrap().into(),
                ));
                let _ = to_viewer.send(Message::Close(None));
            }
            drop(to_viewer);
            if tokio::time::timeout(Duration::from_secs(5), &mut down)
                .await
                .is_err()
            {
                down.abort();
            }
            None
        }
    };
    r.audit.record(
        session_entry("disconnect")
            .with("secs", started.elapsed().as_secs())
            .with(
                "reason",
                if reason.is_empty() {
                    "viewer left".to_string()
                } else {
                    reason.clone()
                },
            ),
    );
    if let Some(mut vs) = vs
        && !reason.is_empty()
    {
        send_closed(&mut vs, &reason).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "https://relay.example";
    const T: &str = "tok123";

    fn all_views() -> Vec<InstallView> {
        let mut v = vec![InstallView::All, InstallView::Host, InstallView::App];
        for os in [InstallOs::Windows, InstallOs::Linux] {
            v.push(InstallView::HostOn(os));
            v.push(InstallView::AppOn(os));
        }
        v
    }

    #[test]
    fn every_install_page_has_the_hero_and_no_placeholders_left() {
        for view in all_views() {
            let page = install_html(view, S, T, "1.2.3");
            assert!(!page.contains("{{"), "{view:?} left a placeholder");
            assert!(page.contains(r#"<header class="hero">"#), "{view:?}");
            assert!(
                page.contains(r#"Farlink <span class="ver">v1.2.3</span>"#),
                "{view:?}"
            );
            assert!(page.contains("/assets/install.js"), "{view:?}");
            // The hero is inside the page's column, not a top bar.
            assert!(!page.contains(r#"class="top""#), "{view:?}");
        }
        let page = install_person_html("Anna", S, T, "1.2.3");
        assert!(!page.contains("{{") && page.contains(r#"<header class="hero">"#));
    }

    #[test]
    fn the_general_link_shows_host_and_client_with_their_own_pages() {
        let page = install_html(InstallView::All, S, T, "1");
        assert!(page.contains("I want to give access to my PC"));
        assert!(page.contains("I want to connect to remote PCs"));
        assert!(page.contains(r#"class="own" href="/install/tok123/host""#));
        assert!(page.contains(r#"class="own" href="/app""#));
        for href in [
            "/install/tok123/host/windows",
            "/install/tok123/host/linux",
            "/app/windows",
            "/app/linux",
        ] {
            assert!(page.contains(&format!(r#"href="{href}""#)), "{href}");
        }
        assert!(page.contains("/install/tok123/install-windows.cmd"));
        assert!(page.contains("curl -fsSL https://relay.example/install/tok123/linux.sh | sh"));
        assert!(page.contains("/download/x86_64-pc-windows-gnu/farlink.exe"));
        assert!(page.contains("/download/x86_64-unknown-linux-gnu/farlink.deb"));
        assert!(page.contains("general install link"));
        assert!(!page.contains("narrow"));
    }

    #[test]
    fn a_section_page_shows_only_that_section() {
        let host = install_html(InstallView::Host, S, T, "1");
        assert!(host.contains("I want to give access to my PC"));
        assert!(!host.contains("I want to connect to remote PCs"));
        assert!(
            !host.contains(r#"class="own""#),
            "no link to the page itself"
        );
        assert!(!host.contains("general install link"));
        assert!(host.contains(r#"class="install narrow""#));
        assert!(host.contains("/install/tok123/host/windows"));

        let app = install_html(InstallView::App, S, T, "1");
        assert!(app.contains("I want to connect to remote PCs"));
        assert!(!app.contains("I want to give access to my PC"));
        assert!(
            !app.contains("tok123"),
            "the app pages need no install link"
        );
        assert!(!app.contains(r#"class="own""#));
    }

    #[test]
    fn a_system_page_shows_only_that_system() {
        let win = install_html(InstallView::HostOn(InstallOs::Windows), S, T, "1");
        assert!(win.contains("/install/tok123/install-windows.cmd"));
        assert!(win.contains("iex (irm 'https://relay.example/install/tok123/windows.ps1')"));
        assert!(!win.contains("linux.sh"));
        assert!(
            win.contains(r#"href="/install/tok123/host/linux""#),
            "link to the other system"
        );

        let lin = install_html(InstallView::HostOn(InstallOs::Linux), S, T, "1");
        assert!(lin.contains("curl -fsSL https://relay.example/install/tok123/linux.sh | sh"));
        assert!(!lin.contains("install-windows.cmd") && !lin.contains("windows.ps1"));

        let app_win = install_html(InstallView::AppOn(InstallOs::Windows), S, T, "1");
        assert!(app_win.contains("/download/x86_64-pc-windows-gnu/farlink.exe"));
        assert!(!app_win.contains("farlink.deb") && !app_win.contains("tok123"));

        let app_lin = install_html(InstallView::AppOn(InstallOs::Linux), S, T, "1");
        assert!(app_lin.contains("/download/x86_64-unknown-linux-gnu/farlink.deb"));
        assert!(!app_lin.contains("farlink.exe") && !app_lin.contains("tok123"));
    }

    #[test]
    fn system_names_in_addresses() {
        assert_eq!(InstallOs::from_path("windows"), Some(InstallOs::Windows));
        assert_eq!(InstallOs::from_path("linux"), Some(InstallOs::Linux));
        assert_eq!(InstallOs::from_path("ubuntu"), Some(InstallOs::Linux));
        assert_eq!(InstallOs::from_path("macos"), None);
        assert_eq!(InstallOs::from_path("Windows"), None);
    }

    #[test]
    fn install_pages_escape_what_they_are_given() {
        let page = install_html(InstallView::All, "https://a<b>", "t\"x", "<1>");
        assert!(!page.contains("a<b>") && !page.contains("t\"x") && !page.contains("v<1>"));
        let person = install_person_html("{{TOKEN}} <i>Eve</i>", S, T, "1");
        assert!(
            person.contains("{{TOKEN}} &lt;i&gt;Eve&lt;/i&gt;"),
            "a name is not filled in again"
        );
        assert!(person.contains("/install/tok123/install-windows.cmd"));
    }

    #[test]
    fn an_unused_control_session_expires_after_the_limit() {
        let t0 = Instant::now();
        let hour = Duration::from_secs(3600);
        let mut w = IdleWatch::new(Some(hour), t0);
        assert!(!w.expired(t0 + hour - Duration::from_secs(1), false));
        assert!(w.expired(t0 + hour, false));
        assert!(
            !w.expired(t0 + hour * 5, true),
            "view-only sessions are never ended"
        );
        // Used half way: the hour starts again.
        w.used(t0 + hour / 2);
        assert!(!w.expired(t0 + hour, false));
        assert!(w.expired(t0 + hour + hour / 2, false));
        // An older time never winds the clock back.
        w.used(t0);
        assert!(!w.expired(t0 + hour, false));
        assert_eq!(
            w.reason(),
            "Disconnected: the remote computer was not used for 1 hour"
        );
        // No limit (administrators, links, setting 0): never.
        let never = IdleWatch::new(None, t0);
        assert!(!never.expired(t0 + hour * 1000, false));
    }

    #[test]
    fn the_idle_check_is_frequent_enough_and_the_reason_readable() {
        let t0 = Instant::now();
        let w = |secs| IdleWatch::new(Some(Duration::from_secs(secs)), t0);
        assert_eq!(w(3600).check_every(), Duration::from_secs(30));
        assert_eq!(w(2).check_every(), Duration::from_millis(200));
        assert_eq!(
            IdleWatch::new(Some(Duration::from_millis(100)), t0).check_every(),
            Duration::from_millis(50)
        );
        assert!(w(7200).reason().ends_with("for 2 hours"));
        assert!(w(1800).reason().ends_with("for 30 minutes"));
        assert!(w(60).reason().ends_with("for 1 minute"));
        assert!(w(90).reason().ends_with("for 90 seconds"));
    }

    #[test]
    fn clicks_keys_text_scrolls_and_files_count_as_use_a_moving_pointer_not() {
        use crate::proto::{InputEvent as I, MouseButton};
        let input = |event| serde_json::to_string(&SessionMsg::Input { event }).unwrap();
        let is_use = |m: &SessionMsg| viewer_message_is_use(&serde_json::to_string(m).unwrap());
        assert!(viewer_message_is_use(&input(I::Key {
            key: "a".into(),
            down: true
        })));
        assert!(!viewer_message_is_use(&input(I::Key {
            key: "a".into(),
            down: false
        })));
        assert!(viewer_message_is_use(&input(I::Text { text: "hi".into() })));
        assert!(viewer_message_is_use(&input(I::Scroll {
            dx: 0.0,
            dy: 1.0
        })));
        assert!(viewer_message_is_use(&input(I::MouseButton {
            mon: 0,
            x: 0.5,
            y: 0.5,
            button: MouseButton::Left,
            down: true,
        })));
        assert!(!viewer_message_is_use(&input(I::MouseMove {
            mon: 0,
            x: 0.1,
            y: 0.2
        })));
        assert!(is_use(&SessionMsg::FsList {
            req: 1,
            path: "/".into()
        }));
        assert!(!is_use(&SessionMsg::Watch { monitors: vec![0] }));
        assert!(!is_use(&SessionMsg::Refresh));
        assert!(!viewer_message_is_use("not json"));
    }

    #[test]
    fn people_are_disconnected_after_an_hour_by_default() {
        assert_eq!(ServerConfig::default().person_idle_secs, 3600);
        let old: ServerConfig = serde_json::from_value(serde_json::json!({
            "public_url": "https://rd.example.com",
            "bind": "127.0.0.1:8470",
            "data_dir": "/tmp/x",
            "releases_dir": "/tmp/x/releases",
        }))
        .unwrap();
        assert_eq!(old.person_idle_secs, 3600, "settings files from before");
    }

    #[test]
    fn users_see_the_system_in_plain_words() {
        assert_eq!(simple_os("Windows 11 Pro 23H2 (build 22631)"), "Windows 11");
        assert_eq!(simple_os("Windows 10 Pro"), "Windows 10");
        assert_eq!(
            simple_os("Windows Server 2016 Standard (build 14393)"),
            "Windows Server 2016"
        );
        assert_eq!(simple_os("Windows"), "Windows");
        assert_eq!(simple_os("Ubuntu 22.04.4 LTS"), "Ubuntu");
        assert_eq!(simple_os(""), "");
    }

    #[test]
    fn update_logs_are_one_per_computer_and_version_with_safe_names() {
        let id = update_log_id("0a1b2c3d4e5f6071", "0.1.30");
        assert_eq!(id, "update-0a1b2c3d4e5f6071-0-1-30");
        assert!(crate::install_log::valid_id(&id));
        assert_ne!(id, update_log_id("0a1b2c3d4e5f6071", "0.1.31"));
        assert_eq!(update_log_id("m1", ""), "update-m1-latest");
        let odd = update_log_id("../x", "1.0/../../etc");
        assert!(crate::install_log::valid_id(&odd), "{odd}");
        assert!(!odd.contains('/') && !odd.contains('.'));
    }

    #[test]
    fn computers_of_the_last_day_are_new() {
        let now = 1_000_000;
        assert_eq!(added_ago(now - 3 * 3600, now), Some(3 * 3600));
        assert_eq!(added_ago(now, now), Some(0));
        assert_eq!(
            added_ago(now - NEW_COMPUTER_SECS, now),
            None,
            "a day old: no longer new"
        );
        assert_eq!(added_ago(now + 60, now), None, "clock went back");
        assert_eq!(added_ago(0, now), None, "unknown");
    }

    #[test]
    fn located_computers_are_highlighted_while_locate_is_on() {
        let dir = crate::util::unique_temp_dir("farlink-locate");
        let cfg = ServerConfig {
            data_dir: dir.clone(),
            releases_dir: dir.join("releases"),
            ..Default::default()
        };
        let (r, _) = Relay::new(cfg).unwrap();
        r.located("m1");
        assert_eq!(r.located_secs("m1"), None, "off: a click does nothing");
        r.set_locate(true);
        assert!(r.locate_on());
        r.located("m1");
        assert_eq!(r.located_secs("m1"), Some(0));
        assert_eq!(r.located_secs("m2"), None);
        // Its time is up: no longer highlighted, and forgotten.
        let long_ago = Instant::now() - Duration::from_secs(crate::proto::LOCATE_SHOWN_SECS + 1);
        r.located.lock().unwrap().insert("m1".into(), long_ago);
        assert_eq!(r.located_secs("m1"), None);
        assert!(r.located.lock().unwrap().is_empty());
        // Switching off forgets every click, and is saved.
        r.located("m1");
        r.set_locate(false);
        assert_eq!(r.located_secs("m1"), None);
        let saved: Store =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert!(!saved.locate);
        r.set_locate(true);
        let saved: Store =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert!(saved.locate, "kept over a restart");
    }

    #[test]
    fn the_message_for_everyone_survives_a_restart_and_is_the_admins_to_see() {
        let dir = crate::util::unique_temp_dir("farlink-announce");
        let cfg = || ServerConfig {
            data_dir: dir.clone(),
            releases_dir: dir.join("releases"),
            ..Default::default()
        };
        let (r, _) = Relay::new(cfg()).unwrap();
        let m = r.set_announcement("Maintenance", "Tonight", 5).unwrap();
        r.announcement_confirmed("pc1", &m.id, "Anna");
        r.announcement_confirmed("pc2", &m.id, "anna");
        r.announcement_confirmed("pc2", "older", "bob");
        drop(r);

        let (r, _) = Relay::new(cfg()).unwrap();
        let o = overview_for(&r, &Who::BUILT_IN);
        let a = o.announcement.clone().expect("kept over a restart");
        assert_eq!(a.message, m);
        assert_eq!(a.confirmed.len(), 1, "one per person, this message only");
        assert_eq!(
            (
                a.confirmed[0].user.as_str(),
                a.confirmed[0].machine.as_str()
            ),
            ("Anna", "pc1")
        );
        let mut person = o;
        only_for_user(&mut person, "u1", "Olga".into());
        assert!(person.announcement.is_none());

        assert!(r.clear_announcement().is_some());
        assert!(r.clear_announcement().is_none());
        drop(r);
        let (r, _) = Relay::new(cfg()).unwrap();
        assert!(overview_for(&r, &Who::BUILT_IN).announcement.is_none());
    }

    /// Every event the relay writes (its name is a string literal in this
    /// file) has words on the audit page.
    #[test]
    fn the_audit_page_describes_every_relay_event() {
        let src = include_str!("server.rs");
        let js = include_str!("web/audit.js");
        let mut events = std::collections::BTreeSet::new();
        for call in [
            "Entry::new(\"",
            "api_entry(\"",
            "session_entry(\"",
            "down_entry(\"",
        ] {
            for (i, _) in src.match_indices(call) {
                let rest = &src[i + call.len()..];
                let name = &rest[..rest.find('"').unwrap()];
                if !name.contains('{')
                    && !name.is_empty()
                    && name.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                {
                    events.insert(name.to_string());
                }
            }
        }
        for must in [
            "connect",
            "connect_failed",
            "disconnect",
            "mode",
            "path",
            "sign_in",
            "sign_in_failed",
            "screenshot",
            "rename",
        ] {
            assert!(events.contains(must), "{must} not found in {events:?}");
        }
        for e in &events {
            assert!(
                js.contains(&format!("case '{e}':")),
                "web/audit.js has no words for {e}"
            );
        }
    }

    /// `matchesTags` and `pickTag` (one after the other) out of `web/admin.js`,
    /// whatever its line endings.
    fn tag_filter_js(js: &str) -> String {
        let js = js.replace("\r\n", "\n");
        let start = js
            .find("function matchesTags")
            .expect("matchesTags in admin.js");
        let end = start + js[start..].find("\n}\n").unwrap() + 3;
        let end = end
            + js[end..]
                .find("function pickTag")
                .expect("pickTag after it");
        let end = end + js[end..].find("\n}\n").unwrap() + 3;
        js[start..end].to_string()
    }

    /// CI (Windows, v0.1.69): git checks `admin.js` out with CRLF line
    /// endings there, and the tag filter test found no "\n}\n" in it.
    #[test]
    fn the_web_tag_filter_is_found_with_windows_line_endings() {
        let js = include_str!("web/admin.js");
        let unix = tag_filter_js(&js.replace("\r\n", "\n"));
        assert_eq!(
            tag_filter_js(&js.replace("\r\n", "\n").replace('\n', "\r\n")),
            unix
        );
        assert!(unix.starts_with("function matchesTags") && unix.contains("function pickTag"));
    }

    /// The web admin's tag filter (`matchesTags`, `pickTag` in `web/admin.js`),
    /// run with Node when it is installed (GitHub's runners have it).
    #[test]
    fn the_web_tag_filter_hides_computers_picked_without() {
        let js = include_str!("web/admin.js");
        let script = format!(
            r#"{}
const assert = require('assert');
const ms = [{{ id: 'a', tags: ['office', 'wol'] }}, {{ id: 'b', tags: ['servers'] }}, {{ id: 'c' }}];
const shown = (f) => ms.filter((m) => matchesTags(m, new Map(f))).map((m) => m.id).join(',');
assert.strictEqual(shown([]), 'a,b,c');
assert.strictEqual(shown([['wol', 'with']]), 'a');
assert.strictEqual(shown([['wol', 'without']]), 'b,c');
assert.strictEqual(shown([['servers', 'without'], ['office', 'without']]), 'c');
assert.strictEqual(shown([['office', 'with'], ['servers', 'without']]), 'a');
assert.strictEqual(shown([['office', 'with'], ['wol', 'without']]), '');
const f = new Map();
pickTag(f, 't', 'with'); assert.strictEqual(f.get('t'), 'with');
pickTag(f, 't', 'without'); assert.strictEqual(f.get('t'), 'without');
pickTag(f, 't', 'with'); assert.strictEqual(f.get('t'), 'with');
pickTag(f, 't', 'with'); assert.strictEqual(f.size, 0);
pickTag(f, 't', 'without'); pickTag(f, 't', 'without'); assert.strictEqual(f.size, 0);
console.log('ok');
"#,
            tag_filter_js(js)
        );
        let file =
            std::env::temp_dir().join(format!("farlink-tagfilter-{}.js", std::process::id()));
        std::fs::write(&file, script).unwrap();
        let out = std::process::Command::new("node").arg(&file).output();
        let _ = std::fs::remove_file(&file);
        match out {
            Err(e) => eprintln!("node not found ({e}): web tag filter not checked"),
            Ok(out) => assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("ok"),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        }
        // The chips: a click cycles with → without → off (`nextPick`), a
        // right-click picks without (or takes it off again, `pickTag`).
        assert!(js.contains("onclick=\"clickChip(${fname}, '${id}')\""));
        assert!(js.contains("oncontextmenu=\"return rightClickChip(${fname}, '${id}')\""));
        assert!(
            js.contains("function rightClickChip(filter, id) { pickTag(filter, id, 'without');")
        );
        let js = js.replace("\r\n", "\n");
        let start = js.find("function nextPick").expect("nextPick in admin.js");
        let next_pick = &js[start..start + js[start..].find('\n').unwrap()];
        let script = format!(
            r#"{next_pick}
const assert = require('assert');
assert.strictEqual(nextPick(undefined), 'with');
assert.strictEqual(nextPick('with'), 'without');
assert.strictEqual(nextPick('without'), null);
console.log('ok');
"#
        );
        let file = std::env::temp_dir().join(format!("farlink-nextpick-{}.js", std::process::id()));
        std::fs::write(&file, script).unwrap();
        let out = std::process::Command::new("node").arg(&file).output();
        let _ = std::fs::remove_file(&file);
        if let Ok(out) = out {
            assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("ok"),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// One piece of `web/admin.js`: from the line starting with `from` up to
    /// (not including) the line starting with `to`.
    fn admin_js_part(from: &str, to: &str) -> String {
        let js = include_str!("web/admin.js").replace("\r\n", "\n");
        let start = js.find(&format!("\n{from}")).unwrap_or_else(|| panic!("{from}")) + 1;
        let end = start + js[start..].find(&format!("\n{to}")).unwrap_or_else(|| panic!("{to}")) + 1;
        js[start..end].to_string()
    }

    /// The web pages' access window: a person without access gets "Ask for
    /// access" (or when they asked), administrators a card of who is asking
    /// with 1/3/6/12 h buttons. Run with Node when it is installed.
    #[test]
    fn the_web_pages_show_and_answer_access_requests() {
        let script = format!(
            r#"const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({{ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }}[c]));
const els = {{}};
const $ = (id) => (els[id] ||= {{ html: '', hidden: false, classList: {{ add() {{}}, toggle(c, on) {{ if (c === 'hidden') els[id].hidden = on; }} }} }});
const setHTML = (el, html) => {{ el.html = html; }};
let data;
{ago_left}
{access}
const assert = require('assert');
const now = 1000000;
data = {{ role: 'user', now, access_until: 0, access_asked: 0, users: [] }};
assert.ok(needsAccess());
renderNoAccess();
assert.ok(els.machines.html.includes('No access right now'));
assert.ok(els.machines.html.includes('onclick="askAccess()"'));
data.access_asked = now - 60;
renderNoAccess();
assert.ok(els.machines.html.includes('You asked at'));
assert.ok(!els.machines.html.includes('askAccess()'));
data.access_until = now + 60;
assert.ok(!needsAccess());
data.role = 'admin'; data.access_until = 0;
assert.ok(!needsAccess(), 'administrators always');

const user = (id, until, asked) => ({{ id, name: id, login: id, role: 'user', access_until: until, access_asked: asked }});
data = {{ role: 'admin', now, users: [user('olga', 0, now - 600), user('anna', now + 3600, 0), user('ivan', 0, 0),
  {{ id: 'boss', name: 'Boss', login: 'boss', role: 'admin', access_until: 0, access_asked: now - 5 }}] }};
renderAsking();
assert.strictEqual(els.askCard.hidden, false);
const rows = els.asking.html;
assert.ok(rows.includes('olga') && !rows.includes('anna') && !rows.includes('ivan') && !rows.includes('Boss'), rows);
for (const h of [1, 3, 6, 12]) assert.ok(rows.includes(`onclick="setAccess('olga', ${{h}})"`), h);
assert.ok(rows.includes(`<button class="small primary" onclick="setAccess('olga', 12)"`), '12 h is the default');
assert.ok(rows.includes(`onclick="setAccess('olga', 0)"`), 'turn down');
assert.ok(accessText(data.users[1]).includes('until'));
assert.ok(accessText(data.users[0]).includes('asking since'));
assert.ok(accessText(data.users[2]).includes('no access'));
data.users = [user('anna', now + 3600, 0)];
renderAsking();
assert.strictEqual(els.askCard.hidden, true, 'nobody asking: no card');
console.log('ok');
"#,
            ago_left = admin_js_part("function ago(", "// Who besides administrators"),
            access = admin_js_part("const ACCESS_HOURS", "function dotHtml"),
        );
        let file = std::env::temp_dir().join(format!("farlink-access-{}.js", std::process::id()));
        std::fs::write(&file, script).unwrap();
        let out = std::process::Command::new("node").arg(&file).output();
        let _ = std::fs::remove_file(&file);
        match out {
            Err(e) => eprintln!("node not found ({e}): web access requests not checked"),
            Ok(out) => assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("ok"),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        }
        // Wired into the page: a person without access never gets the list.
        let js = include_str!("web/admin.js");
        assert!(js.contains("if (needsAccess()) { $('filter').classList.add('hidden'); renderNoAccess(); return; }"));
        assert!(js.contains("renderAsking();"));
        let html = include_str!("web/admin.html");
        assert!(html.contains("id=\"askCard\"") && html.contains("id=\"asking\"") && html.contains("<th>Access</th>"));
    }

    #[test]
    fn copied_text_only_flows_in_control_sessions() {
        let clip = serde_json::to_string(&SessionMsg::Clipboard {
            text: "secret".into(),
        })
        .unwrap();
        assert!(!viewer_message_allowed(&clip, true, true));
        assert!(viewer_message_allowed(&clip, false, true));
        assert!(!host_message_allowed(&clip, true));
        assert!(host_message_allowed(&clip, false));
        let notice = serde_json::to_string(&SessionMsg::Notice { text: "hi".into() }).unwrap();
        assert!(host_message_allowed(&notice, true));
    }

    #[test]
    fn the_round_trip_is_read_from_timing_and_latency() {
        let timing = |rtt_ms| {
            serde_json::to_string(&SessionMsg::Timing {
                capture_ms: 3.0,
                encode_ms: 5.0,
                rtt_ms,
                pace_fps: None,
            })
            .unwrap()
        };
        assert_eq!(session_rtt(&timing(Some(42.5))), Some(42.5));
        assert_eq!(session_rtt(&timing(None)), None, "no ack yet");
        let latency = serde_json::to_string(&SessionMsg::Latency { rtt_ms: 17.0 }).unwrap();
        assert_eq!(session_rtt(&latency), Some(17.0));
        assert_eq!(session_rtt(r#"{"t":"latency","rtt_ms":-1}"#), None);
        assert_eq!(session_rtt(r#"{"t":"notice","text":"rtt_ms"}"#), None);
        assert_eq!(session_rtt(r#"{"t":"timing", broken"#), None);
        // Only the host reports it: a viewer can't put numbers in the list.
        assert!(!viewer_message_allowed(&latency, false, true));
    }

    #[test]
    fn view_only_blocks_input_but_not_acks() {
        let input = r#"{"t":"input","event":{"k":"text","text":"rm -rf"}}"#;
        let ack = r#"{"t":"ack","seq":5}"#;
        let quality = serde_json::to_string(&SessionMsg::Quality {
            quality: crate::quality::Quality::default(),
        })
        .unwrap();
        assert!(!viewer_message_allowed(input, true, true));
        assert!(viewer_message_allowed(input, false, true));
        assert!(viewer_message_allowed(ack, true, true));
        assert!(viewer_message_allowed(&quality, true, true));
        assert!(!viewer_message_allowed("not json", false, true));
        assert!(
            !viewer_message_allowed(r#"{"t":"closed","reason":"x"}"#, false, true),
            "viewer can't fake relay messages"
        );
        assert!(
            !viewer_message_allowed(r#"{"t":"direct_info","stun_port":1}"#, false, true),
            "only the relay allows direct connections"
        );
        let offer = r#"{"t":"direct_offer","fp":"ab","addrs":["192.168.1.2:5000"]}"#;
        assert!(
            viewer_message_allowed(offer, true, true),
            "view-only sessions may go direct too (pictures only)"
        );
        assert!(viewer_message_allowed(
            r#"{"t":"path_switch","direct":true}"#,
            true,
            true
        ));
        let ping = r#"{"t":"input","event":{"k":"ping","mon":0,"x":0.5,"y":0.5}}"#;
        assert!(
            !viewer_message_allowed(ping, true, true),
            "view-only can't ping"
        );
        assert!(viewer_message_allowed(ping, false, true));
    }

    #[test]
    fn only_the_administrator_reaches_the_shell() {
        let run = r#"{"t":"shell_run","req":1,"command":"whoami"}"#;
        let stop = r#"{"t":"shell_stop","req":1}"#;
        assert!(viewer_message_allowed(run, false, true));
        assert!(viewer_message_allowed(stop, false, true));
        assert!(
            !viewer_message_allowed(run, false, false),
            "people and links get no shell"
        );
        assert!(!viewer_message_allowed(stop, false, false));
        assert!(
            !viewer_message_allowed(run, true, true),
            "not while watching only"
        );
    }

    #[test]
    fn scripts_embed_server_and_token() {
        let sh = linux_script("https://rd.example.com", "abc");
        assert!(sh.contains("SERVER='https://rd.example.com'"));
        assert!(sh.contains("TOKEN='abc'"));
        assert!(sh.contains("install --server"));
        let ps = windows_script("https://rd.example.com", "abc");
        assert!(
            ps.contains("Tls12"),
            "Server 2016 needs TLS 1.2 switched on"
        );
        assert!(ps.contains("RunAs"));
        assert!(ps.contains("farlink-host.exe"));
        assert!(
            ps.contains("Add-MpPreference"),
            "allows the Farlink folders in Defender"
        );
        assert!(
            ps.contains("Test-Path $tmp"),
            "notices when antivirus removes the download"
        );
        assert!(
            ps.contains("$LASTEXITCODE"),
            "does not claim success when the installer failed"
        );
        assert!(ps.find("Done.").unwrap() > ps.find("Get-Service FarlinkHost").unwrap());
        let fetch = windows_fetch_script("https://x.y", "t");
        assert!(fetch.contains("iex (irm 'https://x.y/install/t/windows.ps1')"));
        let encoded = crate::shell::powershell_encoded(&fetch);
        assert!(windows_cmd("https://x.y", "t").contains(&encoded));
        assert!(
            windows_script("https://x.y", "t").contains(&encoded),
            "the elevated window runs the same"
        );
    }

    #[test]
    fn install_scripts_send_their_milestones_live() {
        let ps = windows_script("https://rd.example.com", "abc");
        assert!(ps.contains("outcome=$outcome"), "{ps}");
        for step in [
            "Progress 'Adding Windows Defender exclusions...'",
            "Progress 'Downloading the Farlink host...'",
            "Progress 'Starting the host installer (its steps follow)...'",
            "Progress \"Host installer finished (exit code $code) after $(Took $t).\"",
        ] {
            assert!(ps.contains(step), "{step}");
        }
        // Live sends wait less than the final report.
        assert!(ps.contains("Send-Log 'progress' $text 5"));
        let sh = linux_script("https://rd.example.com", "abc");
        assert!(sh.contains("outcome=progress"));
        assert!(sh.contains("progress \"Starting the host installer (its steps follow)...\""));
    }

    #[test]
    fn windows_install_never_waits_for_a_key() {
        let encoded =
            crate::shell::powershell_encoded(&windows_fetch_script("https://rd.example.com", "abc"));
        // The encoded payload is checked as text (`fetch`), not as base64.
        let ps = windows_script("https://rd.example.com", "abc").replace(&encoded, "");
        let cmd = windows_cmd("https://rd.example.com", "abc").replace(&encoded, "");
        let fetch = windows_fetch_script("https://rd.example.com", "abc");
        for bad in ["Read-Host", "ReadKey", "pause", "Pause"] {
            assert!(!ps.contains(bad), "script waits for input: {bad}");
            assert!(!cmd.contains(bad), "cmd waits for input: {bad}");
            assert!(!fetch.contains(bad), "fetch waits for input: {bad}");
        }
        // A click into the window must not freeze the install (QuickEdit).
        assert!(ps.contains("SetConsoleMode"));
        assert!(ps.find("SetConsoleMode").unwrap() < ps.find("RunAs").unwrap());
        // The .cmd asks for administrator rights itself and runs the install only when it has them.
        assert!(cmd.find("fltmc").unwrap() < cmd.find("-EncodedCommand").unwrap());
        assert!(cmd.contains("-Verb RunAs"));
        assert!(
            cmd.find("goto refused").unwrap() < cmd.find("Windows did not give it").unwrap(),
            "a refused UAC prompt is explained, then closes"
        );
        assert!(
            !cmd.replace("\r\n", "").contains('\n'),
            "Windows line endings"
        );
    }

    /// Every number after `word` in `text`.
    fn numbers_after(text: &str, word: &str) -> Vec<u32> {
        text.match_indices(word)
            .filter_map(|(i, _)| {
                let rest = &text[i + word.len()..];
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse().ok()
            })
            .collect()
    }

    fn fetch_exits_explained() -> bool {
        windows_fetch_script("https://rd.example.com", "abc").contains("\n  exit 3\n}")
    }

    #[test]
    fn install_windows_stay_open_for_at_least_a_minute() {
        let ps = windows_script("https://rd.example.com", "abc");
        let closes = numbers_after(&ps, "Close-Later ");
        assert!(closes.len() >= 3, "{closes:?}");
        assert!(closes.iter().all(|&s| s >= 60), "{closes:?}");
        let cmd = windows_cmd("https://rd.example.com", "abc");
        let waits = numbers_after(&cmd, "timeout /t ");
        assert_eq!(waits, vec![120, 60]);
        // The first window always ends in the wait; the elevated one leaves at
        // once only after PowerShell ran and waited itself (success, or 3 =
        // explained); anything else goes through `:fail`, which waits.
        assert!(cmd.trim_end().ends_with("timeout /t 60 >nul"));
        let exits: Vec<&str> = cmd.lines().filter(|l| l.contains("exit /b")).collect();
        assert_eq!(
            exits,
            [
                "if \"%CODE%\"==\"0\" exit /b 0",
                "if \"%CODE%\"==\"3\" exit /b 3",
                "exit /b 3",
                "exit /b 3",
            ]
        );
        for after_fail in cmd.match_indices("\r\nexit /b 3").map(|(i, _)| i) {
            let before = cmd[..after_fail].lines().last().unwrap();
            assert!(before.starts_with("call :fail "), "{before}");
        }
        let fail = &cmd[cmd.find("\r\n:fail\r\n").unwrap()..];
        let fail = &fail[..fail.find("goto :eof").unwrap()];
        assert!(fail.contains("timeout /t 120"));
        // PowerShell's own waits: Fail and the fetch wrapper both say "explained".
        assert_eq!(ps.matches("\n  exit 3\n}").count(), 1, "Fail");
        assert!(fetch_exits_explained());
        let fetch = windows_fetch_script("https://rd.example.com", "abc");
        assert_eq!(numbers_after(&fetch, "Start-Sleep -Seconds "), vec![60]);
    }

    #[test]
    fn the_cmd_checks_the_computer_without_powershell_first() {
        let cmd = windows_cmd("https://rd.example.com:8443/", "abc");
        let checks = &cmd[cmd.find("\r\n:checks\r\n").unwrap()..cmd.find("\r\n:elevate").unwrap()];
        // Nothing before the PowerShell test needs PowerShell (an antivirus may block it).
        let before_ps = &checks[..checks.find("--- PowerShell").unwrap()];
        assert!(!before_ps.to_lowercase().contains("powershell.exe"), "{before_ps}");
        for what in [
            "ver\r\n",
            "SecurityCenter2 path AntiVirusProduct",
            "/s /v DisplayName",
            "tasklist /nh /fo csv",
            "sc query WinDefend",
            "Policies\\Microsoft\\Windows\\PowerShell",
            "sc query FarlinkHost",
            "netsh winhttp show proxy",
            "nslookup rd.example.com\r\n",
            "%%{http_code}",
            "Zone.Identifier",
        ] {
            assert!(checks.contains(what), "{what}");
        }
        // The 32-bit PowerShell is the fallback (seen working when AVG blocked the 64-bit one).
        assert!(checks.find("set \"PS=%PS64%\"").unwrap() < checks.find("set \"PS=%PS32%\"").unwrap());
        // Checks run before the install, into the log, sent under the id windows.ps1 then uses.
        let main = &cmd[..cmd.find("\r\n:no_powershell").unwrap()];
        assert!(main.find("call :checks > \"%LOG%\"").unwrap() < main.find("call :send started").unwrap());
        assert!(main.find("call :send started").unwrap() < main.find("-EncodedCommand").unwrap());
        assert!(main.contains("if not defined PS goto no_powershell"));
        assert!(main.contains("log?id=%FARLINK_INSTALL_ID%&source=cmd"));
        let ps = windows_script("https://rd.example.com", "abc");
        assert!(ps.contains("$env:FARLINK_INSTALL_ID -match '^[A-Za-z0-9-]{8,64}$'"));
        assert!(crate::install_log::valid_id("cmd-12345-6789-01234"));
        // One local file: windows.ps1 adds to the cmd's log.
        assert!(ps.contains("$file = $env:FARLINK_CMD_LOG"));
        assert!(main.contains("set \"FARLINK_CMD_LOG=%LOG%\""));
        // Placeholders all filled, Windows line endings.
        for left in ["@SERVER@", "@HOST@", "@TOKEN@", "@FETCH@", "@LOGDIR@", "@SECS@", "@FAILED_SECS@", "@EXPLAINED@", "@CHECKS@"] {
            assert!(!cmd.contains(left), "{left}");
        }
        assert!(!cmd.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn windows_ps_checks_cover_what_got_in_the_way_before() {
        let ps = windows_script("https://rd.example.com", "abc");
        for what in [
            "AntiVirusProduct",
            "Get-MpComputerStatus",
            "Get-MpThreatDetection",
            "LanguageMode",
            "Get-ExecutionPolicy -List",
            "Uninstall\\*",
            "$securityProcesses",
            "Server-Certificate",
            "DefaultWebProxy",
            "RebootPending",
            "Microsoft-Windows-Windows Defender/Operational",
        ] {
            assert!(ps.contains(what), "{what}");
        }
        // Checks before anything changes; the after-failure ones before the log is closed.
        let body = &ps[ps.find("$found = @(Checks)").unwrap()..];
        assert!(body.find("$found = @(Checks)").unwrap() < body.find("Add-MpPreference").unwrap());
        let fail = &ps[ps.find("function Fail").unwrap()..];
        assert!(fail.find("After-Failure").unwrap() < fail.find("Report 'failed'").unwrap());
        // From a 32-bit PowerShell, still the real Program Files.
        assert!(ps.contains("$env:ProgramW6432"));
        assert!(!ps.contains("$env:ProgramFiles\\Farlink"));
        // Braces and parentheses pair up (a cheap guard: nothing runs PowerShell here).
        for text in [ps.as_str(), windows_fetch_script("https://rd.example.com", "abc").as_str()] {
            for (open, close) in [('{', '}'), ('(', ')')] {
                assert_eq!(text.matches(open).count(), text.matches(close).count(), "{open}{close}");
            }
        }
        assert_eq!(server_host("https://rd.example.com:8443/x"), "rd.example.com");
        assert_eq!(server_host("http://[::1]:8470"), "::1");
    }

    #[test]
    fn install_logs_are_kept_and_opened_when_the_install_fails() {
        let ps = windows_script("https://rd.example.com", "abc");
        // Kept on the computer with the install token blanked, the newest few.
        let report = &ps[ps.find("function Report").unwrap()..ps.find("function Fail").unwrap()];
        assert!(report.contains("Replace($token, '<install-token>')"));
        assert!(report.find("Replace(").unwrap() < report.find("Set-Content").unwrap());
        assert!(ps.contains(r"$logDir = Join-Path $env:ProgramData 'Farlink\install-logs'"));
        assert!(report.contains("-Skip 20"));
        // A failure opens it in Notepad, after the log is complete.
        let fail = &ps[ps.find("function Fail").unwrap()..];
        assert!(fail.find("Report 'failed'").unwrap() < fail.find("notepad.exe").unwrap());
        assert!(fail.find("notepad.exe").unwrap() < fail.find("Close-Later").unwrap());
        // Unexpected errors end in Fail too, not in a vanishing window.
        assert!(ps.contains("Fail \"Unexpected error:"));
        // The host installer's own output reaches the local log.
        assert!(ps.contains("--install-id $id 2>&1 | ForEach-Object { Write-Host \"$_\" }"));
        // Even fetching the script failing leaves a log in Notepad.
        let fetch = windows_fetch_script("https://rd.example.com", "abc");
        assert!(fetch.contains("notepad.exe"));
        assert!(fetch.contains(".Replace('abc', '<install-token>')"));
        assert!(fetch.find("notepad.exe").unwrap() < fetch.find("Start-Sleep").unwrap());
        // Linux keeps a copy too, token blanked, and says where.
        let sh = linux_script("https://rd.example.com", "abc");
        assert!(sh.contains("sed \"s/$TOKEN/<install-token>/g\" \"$LOG\" > \"$KEEP\""));
        assert!(sh.find("> \"$KEEP\"").unwrap() < sh.find("rm -f \"$LOG\"").unwrap());
        assert!(sh.contains("send it to your administrator"));
    }

    #[test]
    fn scripts_send_the_installation_log() {
        let sh = linux_script("https://rd.example.com", "abc");
        assert!(sh.contains("$SERVER/install/$TOKEN/log?id=$ID&source=script&outcome=$1"));
        assert!(
            sh.contains("--install-id \"$ID\""),
            "the host's part joins the same log"
        );
        assert!(
            sh.contains("report started"),
            "a record even if the window is closed early"
        );
        assert!(sh.contains("tee -a \"$LOG\""), "everything shown is kept");
        assert!(sh.find("report started").unwrap() < sh.find("( main )").unwrap());
        let ps = windows_script("https://rd.example.com", "abc");
        assert!(ps.contains("$server/install/$token/log?id=$id&source=script&outcome=$outcome"));
        assert!(ps.contains("--install-id $id"));
        assert!(ps.contains("Start-Transcript"));
        assert!(ps.contains("Send-Log 'started'"));
        // A failure is reported before waiting for Enter (the window may just be closed).
        let fail = &ps[ps.find("function Fail").unwrap()..];
        assert!(fail.find("Report 'failed'").unwrap() < fail.find("Close-Later").unwrap());
        assert!(ps.find("Report 'ok'").unwrap() > ps.find("Get-Service FarlinkHost").unwrap());
        // The id is made only once elevated, so one install = one log.
        assert!(ps.find("NewGuid").unwrap() > ps.find("RunAs").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn linux_script_is_valid_shell() {
        let dir = crate::util::unique_temp_dir("farlink-sh");
        let p = dir.join("linux.sh");
        std::fs::write(&p, linux_script("https://rd.example.com", "abc")).unwrap();
        let out = std::process::Command::new("sh")
            .arg("-n")
            .arg(&p)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn path_segments_are_checked() {
        assert!(safe_segment("x86_64-pc-windows-gnu"));
        assert!(!safe_segment("../etc"));
        assert!(!safe_segment("a/b"));
        assert!(!safe_segment(""));
    }

    #[test]
    fn escaping() {
        assert_eq!(
            html_escape("<b>\"x\"&'"),
            "&lt;b&gt;&quot;x&quot;&amp;&#39;"
        );
    }
}
