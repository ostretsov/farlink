//! Desktop viewer networking: the server API and live sessions.

use crate::codec::Canvas;
use crate::codec::Frame;
use crate::proto::{
    FileChunk, FsEntry, InputEvent, MonitorInfo, PREVIEW_MAX, Preview, PreviewShot, SessionMsg,
    TileFormat, TileHeader,
};
use crate::quality::Quality;
use crate::server::Overview;
use crate::util::{url_encode, ws_url};
use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// One shared async runtime for all network work of the desktop app.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("farlink-net")
            .build()
            .expect("tokio runtime")
    })
}

fn api_error(e: ureq::Error) -> anyhow::Error {
    match e {
        ureq::Error::StatusCode(401) => anyhow!("Wrong password or signed out"),
        ureq::Error::StatusCode(403) => anyhow!("Not allowed for this account (error 403)"),
        ureq::Error::StatusCode(404) => anyhow!("Not found (link expired or withdrawn?)"),
        ureq::Error::StatusCode(c) => anyhow!("Server answered with error {c}"),
        other => anyhow!("Cannot reach the server: {other}"),
    }
}

/// Request header naming the program that calls the API ("app" or "mcp"),
/// for the relay's audit log. A label only: it grants nothing.
pub const CLIENT_HEADER: &str = "x-farlink-client";

static CLIENT_NAME: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// This process is `farlink mcp` (its API calls say "mcp", else "app").
pub fn set_client_name(name: &'static str) {
    let _ = CLIENT_NAME.set(name);
}

fn client_name() -> &'static str {
    CLIENT_NAME.get().copied().unwrap_or("app")
}

/// HTTP calls to the admin API (blocking — call from a background thread).
#[derive(Clone, Debug)]
pub struct Api {
    pub server: String,
    pub token: String,
}

impl Api {
    /// Sign in. `username` empty = administrator; otherwise a person.
    pub fn login(server: &str, username: &str, password: &str) -> Result<String> {
        let url = format!("{}/api/login", server.trim_end_matches('/'));
        let mut r = crate::dns::http()
            .post(&url)
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "username": username, "password": password }))
            .map_err(api_error)?;
        let v: serde_json::Value = r.body_mut().read_json()?;
        v["token"]
            .as_str()
            .map(str::to_string)
            .context("unexpected server answer")
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.server.trim_end_matches('/'), path)
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.token)
    }

    pub fn overview(&self) -> Result<Overview> {
        let mut r = crate::dns::http()
            .get(&self.url("/api/overview"))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(api_error)?;
        Ok(r.body_mut().read_json()?)
    }

    /// Small pictures of a computer's screens (taken by its helper right now).
    pub fn preview(&self, machine_id: &str) -> Result<Preview> {
        let mut r = crate::dns::http()
            .get(&self.url(&format!("/api/machines/{}/preview", url_encode(machine_id))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(503) => anyhow!("This computer is offline right now"),
                ureq::Error::StatusCode(504) => {
                    anyhow!("No preview from this computer (its Farlink host may be too old)")
                }
                e => api_error(e),
            })?;
        Ok(r.body_mut().read_json()?)
    }

    /// When a computer is used, day by day (administrator; see
    /// `crate::activity_history`).
    pub fn activity_history(
        &self,
        machine_id: &str,
    ) -> Result<crate::activity_history::HistoryView> {
        let mut r = crate::dns::http()
            .get(&self.url(&format!(
                "/api/machines/{}/activity",
                url_encode(machine_id)
            )))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(503) => {
                    anyhow!("The activity history can't be read right now")
                }
                ureq::Error::StatusCode(404) => {
                    anyhow!("No activity history here (the relay may be older)")
                }
                e => api_error(e),
            })?;
        Ok(r.body_mut().read_json()?)
    }

    /// Audit log lines (administrator; see `server::api_audit`): oldest
    /// first, and whether older matching lines were left out.
    pub fn audit(
        &self,
        filter: &crate::audit::Filter,
        limit: usize,
    ) -> Result<(Vec<String>, bool)> {
        let mut q = vec![format!("limit={limit}")];
        let mut add = |k: &str, v: &Option<String>| {
            if let Some(v) = v {
                q.push(format!("{k}={}", url_encode(v)));
            }
        };
        add("machine", &filter.machine);
        add("from", &filter.from);
        add("to", &filter.to);
        add("q", &filter.text);
        let mut r = crate::dns::http()
            .get(&self.url(&format!("/api/audit?{}", q.join("&"))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(api_error)?;
        #[derive(serde::Deserialize)]
        struct Answer {
            lines: Vec<String>,
            more: bool,
        }
        let a: Answer = r.body_mut().with_config().limit(256 << 20).read_json()?;
        Ok((a.lines, a.more))
    }

    /// The audit log's files, oldest first (administrator).
    pub fn audit_files(&self) -> Result<Vec<crate::audit::FileInfo>> {
        let mut r = crate::dns::http()
            .get(&self.url("/api/audit/files"))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(api_error)?;
        #[derive(serde::Deserialize)]
        struct Answer {
            files: Vec<crate::audit::FileInfo>,
        }
        Ok(r.body_mut().read_json::<Answer>()?.files)
    }

    /// One audit log file as stored (`.jsonl` or `.jsonl.gz`).
    pub fn audit_file(&self, name: &str) -> Result<Vec<u8>> {
        let mut r = crate::dns::http()
            .get(&self.url(&format!("/api/audit/files/{}", url_encode(name))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(api_error)?;
        Ok(r.body_mut().with_config().limit(256 << 20).read_to_vec()?)
    }

    /// One screen at full size, taken by the computer's helper right now.
    /// Older helpers answer with the small preview pictures instead.
    pub fn screenshot(&self, machine_id: &str, index: u8) -> Result<Frame> {
        let mut r = crate::dns::http()
            .get(&self.url(&format!(
                "/api/machines/{}/screenshot/{index}",
                url_encode(machine_id)
            )))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .config()
            .timeout_global(Some(std::time::Duration::from_secs(60)))
            .build()
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(503) => anyhow!("This computer is offline right now"),
                ureq::Error::StatusCode(504) => anyhow!("The computer did not send the screenshot"),
                e => api_error(e),
            })?;
        let p: Preview = r.body_mut().with_config().limit(64 << 20).read_json()?;
        decode_preview(&p)
            .into_iter()
            .find(|(i, _)| *i == index)
            .map(|(_, f)| f)
            .ok_or_else(|| anyhow!("The computer sent no picture of this screen"))
    }

    pub fn create_grant(
        &self,
        machine_id: &str,
        minutes: u64,
        view_only: bool,
        label: &str,
    ) -> Result<String> {
        let mut r = crate::dns::http().post(&self.url("/api/grants"))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "machine_id": machine_id, "minutes": minutes, "view_only": view_only, "label": label }))
            .map_err(api_error)?;
        let v: serde_json::Value = r.body_mut().read_json()?;
        v["url"]
            .as_str()
            .map(str::to_string)
            .context("unexpected server answer")
    }

    /// Give a computer a new display name (administrator only).
    pub fn rename(&self, machine_id: &str, name: &str) -> Result<()> {
        crate::dns::http()
            .post(&self.url(&format!("/api/machines/{machine_id}/rename")))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "name": name }))
            .map_err(api_error)?;
        Ok(())
    }

    /// Replace the administrator's notes about a computer.
    pub fn set_notes(&self, machine_id: &str, notes: &str) -> Result<()> {
        crate::dns::http()
            .post(&self.url(&format!("/api/machines/{}/notes", url_encode(machine_id))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "notes": notes }))
            .map_err(api_error)?;
        Ok(())
    }

    /// Replace a computer's tags (administrator only).
    pub fn set_machine_tags(&self, machine_id: &str, tags: &[String]) -> Result<()> {
        crate::dns::http()
            .post(&self.url(&format!("/api/machines/{}/tags", url_encode(machine_id))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "tags": tags }))
            .map_err(api_error)?;
        Ok(())
    }

    /// Make a new tag (administrator only).
    pub fn create_tag(&self, name: &str, color: &str) -> Result<crate::grants::Tag> {
        let mut r = crate::dns::http()
            .post(&self.url("/api/tags"))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "name": name, "color": color }))
            .map_err(api_error)?;
        Ok(r.body_mut().read_json()?)
    }

    /// Rename or recolour a tag (administrator only).
    pub fn edit_tag(&self, id: &str, name: &str, color: &str) -> Result<()> {
        crate::dns::http()
            .post(&self.url(&format!("/api/tags/{}", url_encode(id))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "name": name, "color": color }))
            .map_err(api_error)?;
        Ok(())
    }

    /// Remove a tag from the server and every computer (administrator only).
    pub fn delete_tag(&self, id: &str) -> Result<()> {
        crate::dns::http()
            .delete(&self.url(&format!("/api/tags/{}", url_encode(id))))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(api_error)?;
        Ok(())
    }

    /// Make a computer's helper install the published version now
    /// (administrator only). Returns that version.
    pub fn update_machine(&self, machine_id: &str) -> Result<String> {
        let v =
            self.post_reading_error(&format!("/api/machines/{}/update", url_encode(machine_id)))?;
        v["version"]
            .as_str()
            .map(str::to_string)
            .context("unexpected server answer")
    }

    /// Update every online helper older than the published version. Returns how many.
    pub fn update_all(&self) -> Result<u64> {
        let v = self.post_reading_error("/api/machines/update-all")?;
        v["updating"].as_u64().context("unexpected server answer")
    }

    /// Show or hide the "Locate" tray icon on every computer (administrator only).
    pub fn set_locate(&self, on: bool) -> Result<()> {
        crate::dns::http()
            .post(&self.url("/api/locate"))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_json(json!({ "on": on }))
            .map_err(api_error)?;
        Ok(())
    }

    /// Wake a sleeping computer (Wake-on-LAN through another computer in its
    /// LAN). Returns the names of the computers sending the signal.
    pub fn wake(&self, machine_id: &str) -> Result<Vec<String>> {
        let v =
            self.post_reading_error(&format!("/api/machines/{}/wake", url_encode(machine_id)))?;
        Ok(v["via"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// A person asks the administrators to let them use their computers;
    /// returns when the request was made (unix seconds).
    pub fn ask_access(&self) -> Result<u64> {
        let v = self.post_reading_error("/api/access/ask")?;
        Ok(v["access_asked"].as_u64().unwrap_or_default())
    }

    /// Let a person use their computers for `hours` (1, 3, 6 or 12), or take
    /// it away / turn their request down (0); administrators only. Returns
    /// until when (0 = no access).
    pub fn set_user_access(&self, user_id: &str, hours: u64) -> Result<u64> {
        let v = self.post_json_reading_error(
            &format!("/api/users/{}/access", url_encode(user_id)),
            Some(serde_json::json!({ "hours": hours })),
        )?;
        Ok(v["access_until"].as_u64().unwrap_or_default())
    }

    /// Restart or switch off a computer (administrator only); returns once
    /// its helper took the order.
    pub fn power(&self, machine_id: &str, action: crate::proto::PowerAction) -> Result<()> {
        self.post_reading_error(&format!(
            "/api/machines/{}/{}",
            url_encode(machine_id),
            action.name()
        ))?;
        Ok(())
    }

    /// Start the UPS self-test of a computer (administrator only); returns
    /// once its helper started it.
    pub fn ups_test(&self, machine_id: &str) -> Result<()> {
        self.post_reading_error(&format!(
            "/api/machines/{}/ups-test",
            url_encode(machine_id)
        ))?;
        Ok(())
    }

    /// Remove the Farlink host from a computer and the computer from the
    /// list (administrator only; `confirm` = the computer's name, as typed).
    /// Returns once its helper is going away.
    pub fn uninstall(&self, machine_id: &str, confirm: &str) -> Result<()> {
        self.post_json_reading_error(
            &format!("/api/machines/{}/uninstall", url_encode(machine_id)),
            Some(serde_json::json!({ "confirm": confirm })),
        )?;
        Ok(())
    }

    /// POST without a body; a refusal shows the server's own explanation.
    fn post_reading_error(&self, path: &str) -> Result<serde_json::Value> {
        self.post_json_reading_error(path, None)
    }

    /// POST (with a JSON body if given); a refusal shows the server's own
    /// explanation.
    fn post_json_reading_error(
        &self,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let req = crate::dns::http()
            .post(&self.url(path))
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name());
        let mut r = match body {
            Some(b) => req.send_json(b),
            None => req.send_empty(),
        }
        .map_err(api_error)?;
        let status = r.status().as_u16();
        let v: serde_json::Value = r.body_mut().read_json().unwrap_or_default();
        match status {
            200..=299 => Ok(v),
            _ => match v["error"].as_str() {
                Some(e) => Err(anyhow!("{e}")),
                None => Err(api_error(ureq::Error::StatusCode(status))),
            },
        }
    }

    pub fn revoke(&self, token: &str) -> Result<()> {
        crate::dns::http()
            .delete(&self.url(&format!("/api/grants/{token}")))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .call()
            .map_err(api_error)?;
        Ok(())
    }

    pub fn logout(&self) {
        let _ = crate::dns::http()
            .post(&self.url("/api/logout"))
            .header("Authorization", &self.auth())
            .header(CLIENT_HEADER, client_name())
            .send_empty();
    }
}

/// Decode the pictures of a [`Preview`] (broken ones are left out).
pub fn decode_preview(p: &Preview) -> Vec<(u8, Frame)> {
    p.shots
        .iter()
        .filter_map(|s| {
            let data = crate::util::base64_decode(&s.jpeg)?;
            let f = crate::codec::decode_image(&data).ok()?;
            Some((s.index, f))
        })
        .collect()
}

/// Preview of a sample computer (demo mode): the fake desktop of each monitor.
pub fn demo_preview(monitors: &[MonitorInfo], tick: u32) -> Preview {
    let shots = monitors
        .iter()
        .filter_map(|m| {
            let f = crate::desktop::TestPattern::render(
                m,
                tick,
                Some((m.width as i32 / 2, m.height as i32 / 2)),
            );
            let (width, height, jpeg) = crate::codec::thumbnail_jpeg(&f, PREVIEW_MAX, 70).ok()?;
            Some(PreviewShot {
                index: m.index,
                width,
                height,
                jpeg: crate::util::base64_encode(&jpeg),
            })
        })
        .collect();
    Preview {
        taken: crate::util::now_secs(),
        shots,
    }
}

/// A temporary access link: `https://server/g/<token>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLink {
    pub server: String,
    pub token: String,
}

pub fn parse_link(link: &str) -> Option<GuestLink> {
    let s = link.trim().trim_end_matches('/');
    let (server, token) = s.rsplit_once("/g/")?;
    if !(server.starts_with("http://") || server.starts_with("https://")) || server.len() < 10 {
        return None;
    }
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(GuestLink {
        server: server.to_string(),
        token: token.to_string(),
    })
}

/// Where a session connects.
#[derive(Debug, Clone)]
pub enum Target {
    Admin {
        server: String,
        token: String,
        machine_id: String,
        view_only: bool,
        /// Opened by `farlink mcp` (an AI assistant): the relay shows it as such.
        mcp: bool,
    },
    Guest(GuestLink),
    /// In-process pretend computer (no network).
    Demo,
}

impl Target {
    pub fn url(&self) -> Option<String> {
        match self {
            Target::Admin {
                server,
                token,
                machine_id,
                view_only,
                mcp,
            } => Some(ws_url(
                server,
                &format!(
                    "/ws/view/{}?token={}&view_only={}{}",
                    url_encode(machine_id),
                    url_encode(token),
                    if *view_only { 1 } else { 0 },
                    if *mcp { "&client=mcp" } else { "" }
                ),
            )),
            Target::Guest(g) => Some(ws_url(&g.server, &format!("/ws/guest/{}", g.token))),
            Target::Demo => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    Connecting,
    Live,
    Closed(String),
}

/// Everything the UI shows about a session, updated by the network task.
pub struct SessionShared {
    pub state: ConnState,
    pub hostname: String,
    pub os: String,
    /// The host program's version (from its hello).
    pub host_version: String,
    pub monitors: Vec<MonitorInfo>,
    pub view_only: bool,
    /// A view-only temporary link: the mode can't be switched to control.
    pub view_locked: bool,
    /// The helper can send video (`Codec::Video`; its hello said so).
    pub helper_video: bool,
    /// The helper can send its computer's sound (its hello said so).
    pub helper_audio: bool,
    /// This viewer wants the sound (not muted): see [`SessionHandle::set_sound`].
    pub sound: bool,
    /// Sound pieces received so far.
    pub sound_packets: u64,
    /// Plays the sound while [`Self::sound`] (started with the first piece).
    player: Option<crate::audio::Player>,
    /// Opens this computer's output for [`Self::player`].
    sound_out: crate::audio::SinkFactory,
    pub canvases: HashMap<u8, Canvas>,
    pub notice: Option<String>,
    pub fps: f32,
    pub kbps: f32,
    /// How the pictures get here (shown with the latency).
    pub route: Route,
    /// Where the time goes from screen to screen (see [`Latency`]).
    pub latency: Latency,
    /// Decode / draw times of the current one-second window (sum ms, count).
    window_decode: (f32, u32),
    window_draw: (f32, u32),
    /// Monitors with a complete picture not drawn yet, and when it arrived.
    undrawn: HashMap<u8, Instant>,
    window_start: Instant,
    window_bytes: usize,
    window_frames: usize,
    /// Folder shown in the remote pane of the file browser.
    pub remote_dir: RemoteDir,
    /// Uploads and downloads, newest last.
    pub transfers: Vec<Transfer>,
    /// The remote folder changed (upload finished): list it again.
    pub remote_changed: bool,
    /// Text copied on the remote computer, waiting to be put on this
    /// computer's clipboard.
    pub clipboard_in: Option<String>,
    /// What the remote clipboard holds as far as we know (sent or received),
    /// so the same text is not sent again.
    pub remote_clipboard: Option<String>,
    /// Pointer shapes from the host, by id. Empty = the host draws the
    /// pointer into the pictures (older helper).
    pub pointer_shapes: HashMap<u32, crate::desktop::PointerImage>,
    /// Where the remote pointer is (virtual-desktop pixels) and its shape id.
    pub pointer: Option<(i32, i32, u32)>,
    /// The remote shell's transcript (this window's memory only).
    pub shell: ShellLog,
    /// The last upload / new folder the host finished: (request, error).
    pub fs_done: Option<(u32, Option<String>)>,
    next_req: u32,
    /// Download request -> (local folder, open file once it started).
    downloads: HashMap<u32, (PathBuf, Option<std::fs::File>)>,
    /// Every picture message and host timing, for a stream test
    /// (`crate::stream_test`); `None` = not recorded (the app).
    pub log: Option<StreamLog>,
    /// Decode time of the message being applied (for [`Self::log`]).
    last_decode: Option<std::time::Duration>,
    /// Never try the direct path (`SessionHandle::relay_only`, stream tests).
    pub relay_only: bool,
}

/// One picture message as it arrived (see [`StreamLog`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureArrival {
    pub at: Instant,
    /// Whole message, header included.
    pub bytes: usize,
    pub format: TileFormat,
    pub monitor: u8,
    /// The last part of picture `seq` (acked).
    pub last: bool,
    pub seq: u32,
    /// Pixels the part covers (a video frame: the whole monitor).
    pub area: u32,
    /// Time to decode it here.
    pub decode: std::time::Duration,
}

/// What a recorded session received (`SessionHandle::record`).
#[derive(Debug, Clone, Default)]
pub struct StreamLog {
    pub pictures: Vec<PictureArrival>,
    pub timings: Vec<(Instant, HostTiming)>,
    /// Pieces of video that could not be decoded (asked for a refresh).
    pub broken: u32,
}

/// What a piece of the shell transcript is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellText {
    /// The prompt and what was typed.
    Command,
    Out,
    Err,
    /// Exit codes and problems.
    Note,
}

/// Most transcript text kept per shell window (the oldest goes first).
pub const MAX_SHELL_TEXT: usize = 512 * 1024;

/// The remote shell's transcript. Never saved anywhere: it goes when the
/// window closes.
#[derive(Debug)]
pub struct ShellLog {
    pub parts: Vec<(ShellText, String)>,
    /// The shell's folder on the remote computer (`None` until it answered).
    pub cwd: Option<String>,
    /// The command running now.
    pub running: Option<u32>,
    /// When the first question ("which folder?") went out.
    pub asked: Option<Instant>,
    /// Windows computer: run with PowerShell (else cmd). Starts on.
    pub powershell: bool,
    /// The last command that ended: (request, exit code, why it did not run).
    pub done: Option<(u32, Option<i32>, Option<String>)>,
    len: usize,
}

impl Default for ShellLog {
    fn default() -> Self {
        ShellLog {
            parts: Vec::new(),
            cwd: None,
            running: None,
            asked: None,
            powershell: true,
            done: None,
            len: 0,
        }
    }
}

/// Programs that draw a full screen and need a real terminal: in the shell
/// window (pipes, `TERM=dumb`) they fail or hang showing nothing. Returns
/// what to say instead of running the command, or `None` to run it.
/// Windows commands are never checked.
pub fn needs_terminal(command: &str) -> Option<String> {
    for part in command.split(['|', ';', '&', '\n', '(', ')', '`']) {
        let mut words = part.split_whitespace().skip_while(|w| {
            matches!(
                *w,
                "sudo" | "env" | "nice" | "time" | "exec" | "command" | "nohup"
            ) || w.starts_with('-')
                || w.contains('=')
        });
        let Some(first) = words.next() else { continue };
        let program = first.rsplit('/').next().unwrap_or(first);
        let args: Vec<&str> = words.collect();
        // Only the program's own first option: `watch df -h` still needs a terminal.
        if args
            .first()
            .is_some_and(|a| matches!(*a, "--help" | "--version"))
        {
            continue;
        }
        // `top -b`, `top -bn1`, `iotop --batch`: printed once, no terminal needed.
        let batch = args.iter().any(|a| {
            *a == "--batch" || (a.starts_with('-') && !a.starts_with("--") && a.contains('b'))
        });
        let instead = match program {
            "top" | "atop" if batch => continue,
            "top" | "htop" | "btop" | "atop" | "glances" => {
                "try `top -b -n 1 | head -20` or `ps aux --sort=-%cpu | head`"
            }
            "iotop" if batch => continue,
            "iotop" => "try `iotop -b -n 1`",
            "iftop" | "nload" | "bmon" => "try `ip -s link` or `cat /proc/net/dev`",
            "emacs" if args.iter().any(|a| matches!(*a, "--batch" | "--script")) => continue,
            "vi" | "vim" | "nvim" | "nano" | "pico" | "emacs" | "mc" => {
                "read files with `cat`, change them with `sed`, or download, edit and upload them in Files"
            }
            "watch" => "run the command itself; Up and Enter run it again",
            "tmux" | "screen" => "run the commands here directly",
            _ => continue,
        };
        return Some(format!(
            "{program} needs a full terminal, which this window is not: {instead}"
        ));
    }
    None
}

/// Output as the transcript shows it: no colour codes or other terminal
/// control sequences, no carriage returns.
pub fn clean_output(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI: parameters up to a final letter.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ESC \.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl ShellLog {
    /// The remote computer is Windows (its folders start with a drive letter).
    pub fn windows(&self) -> bool {
        self.cwd
            .as_deref()
            .is_some_and(|c| c.as_bytes().get(1) == Some(&b':'))
    }

    /// The prompt shown before a command.
    pub fn prompt(&self) -> String {
        let cwd = self.cwd.as_deref().unwrap_or("");
        match (self.windows(), self.powershell) {
            (true, true) => format!("PS {cwd}>"),
            (true, false) => format!("{cwd}>"),
            (false, _) => format!("{cwd} $"),
        }
    }

    pub fn push(&mut self, kind: ShellText, text: &str) {
        let text = if kind == ShellText::Command {
            text.to_string()
        } else {
            clean_output(text)
        };
        if text.is_empty() {
            return;
        }
        self.len += text.len();
        match self.parts.last_mut() {
            Some((k, t)) if *k == kind => t.push_str(&text),
            _ => self.parts.push((kind, text)),
        }
        while self.len > MAX_SHELL_TEXT && !self.parts.is_empty() {
            let over = self.len - MAX_SHELL_TEXT;
            let first = &mut self.parts[0].1;
            if first.len() <= over {
                self.len -= first.len();
                self.parts.remove(0);
            } else {
                let mut cut = over;
                while !first.is_char_boundary(cut) {
                    cut += 1;
                }
                first.drain(..cut);
                self.len -= cut;
            }
        }
    }

    /// Text that ends the current line first (output may stop mid-line).
    fn push_line(&mut self, kind: ShellText, text: &str) {
        if self.parts.last().is_some_and(|(_, t)| !t.ends_with('\n')) {
            self.push(kind, "\n");
        }
        self.push(kind, text);
    }

    pub fn clear(&mut self) {
        self.parts.clear();
        self.len = 0;
    }

    /// Everything as plain text (for copying).
    pub fn text(&self) -> String {
        self.parts.iter().map(|(_, t)| t.as_str()).collect()
    }

    fn message(&mut self, m: SessionMsg) {
        match m {
            SessionMsg::ShellOutput { text, err, .. } => {
                self.push(if err { ShellText::Err } else { ShellText::Out }, &text)
            }
            SessionMsg::ShellDone {
                req,
                code,
                cwd,
                error,
            } => {
                if !cwd.is_empty() {
                    self.cwd = Some(cwd);
                }
                self.done = Some((req, code, error.clone()));
                let was_running = self.running == Some(req);
                if was_running {
                    self.running = None;
                }
                match (code, error) {
                    (_, Some(e)) => self.push_line(ShellText::Note, &format!("[{e}]\n")),
                    (Some(c), None) if c != 0 => {
                        self.push_line(ShellText::Note, &format!("[exit code {c}]\n"))
                    }
                    _ if was_running => self.push_line(ShellText::Note, ""),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoteDir {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<FsEntry>,
    pub error: Option<String>,
    pub loading: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransferState {
    Running,
    Done,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub req: u32,
    pub name: String,
    pub upload: bool,
    /// Bytes moved: received (download) or sent from here (upload).
    pub done: u64,
    pub total: u64,
    /// Upload: bytes the helper says it has written (`FsProgress`). `None`
    /// until it says so (older helpers never do): what was sent from here
    /// may still be on its way.
    pub confirmed: Option<u64>,
    pub state: TransferState,
    /// Where it is (or will be) on this computer.
    pub local: PathBuf,
    /// Upload: where it went on the remote computer (its name may have
    /// changed, files are never overwritten).
    pub remote: Option<String>,
}

impl Transfer {
    /// How far it got as far as is known: for an upload what the helper
    /// confirmed (else what was sent from here).
    pub fn progress(&self) -> u64 {
        self.confirmed.unwrap_or(self.done)
    }
}

impl SessionShared {
    fn take_req(&mut self) -> u32 {
        self.next_req += 1;
        self.next_req
    }

    fn transfer(&mut self, req: u32) -> Option<&mut Transfer> {
        self.transfers.iter_mut().find(|t| t.req == req)
    }

    fn file_message(&mut self, m: SessionMsg) {
        match m {
            SessionMsg::FsListing {
                path,
                parent,
                entries,
                error,
                ..
            } => {
                self.remote_dir = RemoteDir {
                    path,
                    parent,
                    entries,
                    error,
                    loading: false,
                };
            }
            SessionMsg::FsBegin { req, name, size } => {
                let Some((dir, file)) = self.downloads.get_mut(&req) else {
                    return;
                };
                let name = crate::files::safe_name(&name).unwrap_or_else(|| "download".into());
                let path = crate::files::unique_path(dir, &name);
                let opened = std::fs::File::create(&path);
                let err = opened.as_ref().err().map(|e| e.to_string());
                *file = opened.ok();
                if let Some(t) = self.transfer(req) {
                    t.total = size;
                    t.local = path;
                    if let Some(e) = err {
                        t.state = TransferState::Failed(e);
                    }
                }
            }
            SessionMsg::FsProgress { req, done } => {
                if let Some(t) = self.transfer(req)
                    && t.upload
                {
                    t.confirmed = Some(done.min(t.total));
                }
            }
            SessionMsg::FsDone { req, error, path } => {
                self.downloads.remove(&req);
                self.fs_done = Some((req, error.clone()));
                if let Some(t) = self.transfer(req) {
                    if t.upload && error.is_none() {
                        t.remote = Some(path);
                        t.confirmed = Some(t.total);
                    }
                    t.state = match error {
                        Some(e) => TransferState::Failed(e),
                        None => TransferState::Done,
                    };
                    if t.upload {
                        self.remote_changed = true;
                    }
                } else {
                    self.remote_changed = true; // new folder
                }
            }
            _ => {}
        }
    }

    fn file_chunk(&mut self, c: FileChunk, data: &[u8]) {
        use std::io::Write;
        let Some((_, Some(file))) = self.downloads.get_mut(&c.req) else {
            return;
        };
        let res = file.write_all(data);
        let last = c.last;
        if let Some(t) = self.transfer(c.req) {
            t.done += data.len() as u64;
            if let Err(e) = res {
                t.state = TransferState::Failed(e.to_string());
            } else if last {
                t.state = TransferState::Done;
            }
        }
        if last {
            self.downloads.remove(&c.req);
        }
    }

    fn new(view_only: bool) -> SessionShared {
        SessionShared {
            remote_dir: RemoteDir::default(),
            transfers: Vec::new(),
            remote_changed: false,
            shell: ShellLog::default(),
            fs_done: None,
            clipboard_in: None,
            remote_clipboard: None,
            pointer_shapes: HashMap::new(),
            pointer: None,
            next_req: 0,
            downloads: HashMap::new(),
            log: None,
            last_decode: None,
            relay_only: false,
            state: ConnState::Connecting,
            hostname: String::new(),
            os: String::new(),
            host_version: String::new(),
            monitors: Vec::new(),
            view_only,
            view_locked: false,
            helper_video: false,
            helper_audio: false,
            sound: false,
            sound_packets: 0,
            player: None,
            sound_out: Arc::new(crate::audio::open_sink),
            canvases: HashMap::new(),
            notice: None,
            fps: 0.0,
            kbps: 0.0,
            route: Route::Demo,
            latency: Latency::default(),
            window_decode: (0.0, 0),
            window_draw: (0.0, 0),
            undrawn: HashMap::new(),
            window_start: Instant::now(),
            window_bytes: 0,
            window_frames: 0,
        }
    }

    /// Apply one incoming message. Returns a reply to send (ack / refresh).
    /// (Video frames need [`Pictures`] and are ignored here.)
    pub fn apply(&mut self, msg: &Message, quality: &Quality) -> Vec<SessionMsg> {
        self.apply_decoded(msg, None, quality)
    }

    /// Like [`apply`](Self::apply), with the picture part already decoded by
    /// [`Pictures::decode`] (done before taking the lock, so the UI never
    /// waits for decoding).
    pub fn apply_decoded(
        &mut self,
        msg: &Message,
        decoded: Option<Picture>,
        quality: &Quality,
    ) -> Vec<SessionMsg> {
        let mut replies = Vec::new();
        match msg {
            Message::Text(t) => match serde_json::from_str::<SessionMsg>(t) {
                Ok(SessionMsg::Hello {
                    hostname,
                    os,
                    version,
                    monitors,
                    view_only,
                    video,
                    audio,
                }) => {
                    self.hostname = hostname;
                    self.host_version = version;
                    self.os = os;
                    self.monitors = monitors;
                    self.view_only |= view_only;
                    self.helper_video = video;
                    self.helper_audio = audio;
                    self.state = ConnState::Live;
                    replies.push(SessionMsg::Quality {
                        quality: quality.for_helper(video),
                    });
                    if audio && self.sound {
                        replies.push(SessionMsg::Audio { on: true });
                    }
                    // Draw the pointer here: it then moves without waiting for the network.
                    replies.push(SessionMsg::PointerMode { local: true });
                }
                Ok(SessionMsg::Monitors { monitors }) => {
                    self.monitors = monitors;
                    self.canvases.clear();
                    replies.push(SessionMsg::Refresh);
                }
                Ok(SessionMsg::Notice { text }) => self.notice = Some(text),
                Ok(SessionMsg::Closed { reason }) => self.state = ConnState::Closed(reason),
                Ok(SessionMsg::ViewMode { view_only, locked }) => {
                    self.view_only = view_only;
                    self.view_locked = locked;
                }
                Ok(SessionMsg::Clipboard { text }) => {
                    self.remote_clipboard = Some(text.clone());
                    self.clipboard_in = Some(text);
                }
                Ok(SessionMsg::PointerShape {
                    id,
                    width,
                    height,
                    hot_x,
                    hot_y,
                    rgba,
                }) => {
                    if let Some(rgba) = crate::util::base64_decode(&rgba)
                        && (1..=256).contains(&width)
                        && (1..=256).contains(&height)
                        && rgba.len() == (width * height * 4) as usize
                        && id != 0
                    {
                        let img = crate::desktop::PointerImage {
                            width,
                            height,
                            hot_x: hot_x.min(width - 1),
                            hot_y: hot_y.min(height - 1),
                            rgba,
                        };
                        self.pointer_shapes.insert(id, img);
                    }
                }
                Ok(SessionMsg::Pointer { x, y, shape }) => self.pointer = Some((x, y, shape)),
                Ok(SessionMsg::Timing {
                    capture_ms,
                    encode_ms,
                    rtt_ms,
                    pace_fps,
                }) => {
                    let clean = |v: f32| {
                        if v.is_finite() {
                            v.clamp(0.0, 60_000.0)
                        } else {
                            0.0
                        }
                    };
                    let t = HostTiming {
                        capture_ms: clean(capture_ms),
                        encode_ms: clean(encode_ms),
                        rtt_ms: rtt_ms.map(clean),
                        pace_fps: pace_fps.map(|v| clean(v).min(1000.0)),
                    };
                    self.latency.host = Some(t);
                    if let Some(log) = &mut self.log {
                        log.timings.push((Instant::now(), t));
                    }
                }
                Ok(
                    m @ (SessionMsg::FsListing { .. }
                    | SessionMsg::FsBegin { .. }
                    | SessionMsg::FsProgress { .. }
                    | SessionMsg::FsDone { .. }),
                ) => self.file_message(m),
                Ok(m @ (SessionMsg::ShellOutput { .. } | SessionMsg::ShellDone { .. })) => {
                    self.shell.message(m)
                }
                _ => {}
            },
            Message::Binary(b) => {
                self.window_bytes += b.len();
                if let Some((c, data)) = FileChunk::decode(b) {
                    self.file_chunk(c, data);
                } else if let Some(packet) = crate::proto::audio_decode(b) {
                    self.sound_packets += 1;
                    if self.sound {
                        let out = self.sound_out.clone();
                        self.player
                            .get_or_insert_with(|| crate::audio::Player::start(out))
                            .push(packet);
                    }
                } else if let Some((h, data)) = TileHeader::decode(b) {
                    let decode = self.last_decode.take().unwrap_or_default();
                    if let Some(log) = &mut self.log {
                        if matches!(decoded, Some(Picture::Broken { .. })) {
                            log.broken += 1;
                        }
                        log.pictures.push(PictureArrival {
                            at: Instant::now(),
                            bytes: b.len(),
                            format: h.format,
                            monitor: h.monitor,
                            last: h.is_last(),
                            seq: h.seq,
                            area: if h.format == TileFormat::H264 {
                                h.frame_w as u32 * h.frame_h as u32
                            } else {
                                h.w as u32 * h.h as u32
                            },
                            decode,
                        });
                    }
                    let decoded = match decoded {
                        Some(p) => Ok(p),
                        None if h.format == TileFormat::H264 => Err(anyhow::anyhow!("no decoder")),
                        None => crate::codec::decode_tile(h.format, data).map(Picture::Tile),
                    };
                    match decoded {
                        Ok(Picture::Tile(tile)) => self
                            .canvases
                            .entry(h.monitor)
                            .or_default()
                            .apply_tile(&h, &tile),
                        Ok(Picture::Video { frame, changed }) => self
                            .canvases
                            .entry(h.monitor)
                            .or_default()
                            .apply_video(&h, &frame, &changed),
                        // A new stream (keyframe) comes with a refresh.
                        Ok(Picture::Broken { refresh }) => {
                            if refresh {
                                replies.push(SessionMsg::Refresh);
                            }
                        }
                        Err(e) => log::debug!("bad tile: {e}"),
                    }
                    if h.is_last() {
                        self.window_frames += 1; // acked on arrival: see `ack_for`
                        self.undrawn.entry(h.monitor).or_insert_with(Instant::now);
                    }
                }
            }
            _ => {}
        }
        let secs = self.window_start.elapsed().as_secs_f32();
        if secs >= 1.0 {
            let mons = self.monitors.len().max(1) as f32;
            self.fps = self.window_frames as f32 / secs / mons;
            self.kbps = self.window_bytes as f32 / 1024.0 / secs;
            let avg = |(sum, n): (f32, u32), old: Option<f32>| {
                if n > 0 { Some(sum / n as f32) } else { old }
            };
            self.latency.decode_ms = avg(
                std::mem::take(&mut self.window_decode),
                self.latency.decode_ms,
            );
            self.latency.draw_ms = avg(std::mem::take(&mut self.window_draw), self.latency.draw_ms);
            self.window_start = Instant::now();
            self.window_bytes = 0;
            self.window_frames = 0;
        }
        replies
    }
}

impl SessionShared {
    /// Why the sound can't be played here, if it can't.
    pub fn sound_error(&self) -> Option<String> {
        self.player.as_ref().and_then(|p| p.error())
    }

    /// A picture part took `d` to decode.
    pub fn note_decode(&mut self, d: std::time::Duration) {
        self.last_decode = Some(d);
        self.window_decode.0 += d.as_secs_f32() * 1000.0;
        self.window_decode.1 += 1;
    }

    /// The viewer just put monitor `mon`'s picture on screen.
    pub fn drawn(&mut self, mon: u8) {
        if let Some(t) = self.undrawn.remove(&mon) {
            self.window_draw.0 += t.elapsed().as_secs_f32() * 1000.0;
            self.window_draw.1 += 1;
        }
    }
}

/// Decode `msg` (timed, outside the lock) and apply it.
fn receive(
    shared: &Mutex<SessionShared>,
    pictures: &mut Pictures,
    msg: &Message,
    quality: &Quality,
) -> Vec<SessionMsg> {
    let t = Instant::now();
    let decoded = pictures.decode(msg);
    let took = t.elapsed();
    let mut sh = shared.lock().unwrap();
    if decoded.is_some() {
        sh.note_decode(took);
    }
    sh.apply_decoded(msg, decoded, quality)
}

/// How pictures reach this viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Through the Farlink server. `encrypted` = wss (HTTPS); `why`: why
    /// there is no direct path (`None`: not known yet).
    Relay {
        server: String,
        encrypted: bool,
        why: Option<String>,
    },
    /// Straight to the remote computer at `peer` over QUIC (see
    /// [`crate::direct`]); the server at `server` still watches over the session.
    Direct {
        server: String,
        encrypted: bool,
        peer: std::net::SocketAddr,
    },
    /// The pretend computer inside this program.
    Demo,
}

impl Route {
    pub fn for_url(url: Option<&str>) -> Route {
        let Some(url) = url else { return Route::Demo };
        let encrypted = url.starts_with("wss://");
        let rest = url.split_once("://").map_or(url, |(_, r)| r);
        let server = rest.split(['/', '?']).next().unwrap_or(rest).to_string();
        Route::Relay {
            server,
            encrypted,
            why: None,
        }
    }

    /// The route now, given the direct-path state.
    pub fn with(&self, direct: &crate::direct::DirectState) -> Route {
        let (server, encrypted) = match self {
            Route::Relay {
                server, encrypted, ..
            }
            | Route::Direct {
                server, encrypted, ..
            } => (server.clone(), *encrypted),
            Route::Demo => return Route::Demo,
        };
        match direct.remote() {
            Some(peer) => Route::Direct {
                server,
                encrypted,
                peer,
            },
            None => Route::Relay {
                server,
                encrypted,
                why: direct.why_not().map(str::to_string),
            },
        }
    }

    /// Short text for the screen window's bar.
    pub fn short(&self) -> &'static str {
        match self {
            Route::Relay { .. } => "via relay",
            Route::Direct { peer, .. } if crate::direct::is_lan(peer.ip()) => "direct (LAN)",
            Route::Direct { .. } => "direct (p2p)",
            Route::Demo => "local demo",
        }
    }

    pub fn is_direct(&self) -> bool {
        matches!(self, Route::Direct { .. })
    }

    /// One line for the hover text.
    pub fn describe(&self) -> String {
        match self {
            Route::Relay {
                server,
                encrypted,
                why,
            } => format!(
                "Connection: all traffic goes through the relay {server} ({}){}",
                if *encrypted {
                    "encrypted, HTTPS"
                } else {
                    "NOT encrypted, plain HTTP"
                },
                why.as_ref()
                    .map_or(String::new(), |w| format!("\nNo direct path: {w}"))
            ),
            Route::Direct { server, peer, .. } => format!(
                "Connection: direct peer-to-peer to {peer} ({}), encrypted (QUIC, certificates exchanged through {server}). \
                 The server only watches over the session",
                if crate::direct::is_lan(peer.ip()) {
                    "same local network"
                } else {
                    "across the internet"
                }
            ),
            Route::Demo => "Connection: pretend computer inside this program (no network)".into(),
        }
    }
}

/// What the host says about its share of the time (see `SessionMsg::Timing`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HostTiming {
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub rtt_ms: Option<f32>,
    /// Pictures per second the helper chose itself (automatic pace).
    pub pace_fps: Option<f32>,
}

/// Where the time goes from the remote screen changing to this screen
/// showing it, in milliseconds (one-second averages).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Latency {
    /// From the host; `None` = an older helper that doesn't tell.
    pub host: Option<HostTiming>,
    pub decode_ms: Option<f32>,
    /// Complete picture arrived → put on screen here.
    pub draw_ms: Option<f32>,
}

impl Latency {
    /// Roughly what a click costs until its result is seen: the round trip
    /// stands for the input going there plus the picture coming back.
    /// `None` until the host has sent a round trip.
    pub fn total_ms(&self) -> Option<f32> {
        let h = self.host?;
        Some(
            h.capture_ms
                + h.encode_ms
                + h.rtt_ms?
                + self.decode_ms.unwrap_or(0.0)
                + self.draw_ms.unwrap_or(0.0),
        )
    }

    /// The breakdown, one part per line.
    pub fn describe(&self) -> String {
        let ms = |v: Option<f32>| v.map_or("–".to_string(), |v| format!("{v:.0} ms"));
        let Some(h) = self.host else {
            return format!(
                "The remote Farlink host doesn't report its times (older version)\nDecode here: {}\nOn screen here: {}",
                ms(self.decode_ms),
                ms(self.draw_ms)
            );
        };
        let pace = h.pace_fps.map_or(String::new(), |f| {
            format!("\nPictures per second (automatic): up to {f:.0}")
        });
        format!(
            "≈ {} from a click to seeing its result\n\nRead screen (remote): {}\nCompress (remote): {}\nNetwork round trip: {}\nDecode here: {}\nOn screen here: {}{pace}",
            ms(self.total_ms()),
            ms(Some(h.capture_ms)),
            ms(Some(h.encode_ms)),
            ms(h.rtt_ms),
            ms(self.decode_ms),
            ms(self.draw_ms),
        )
    }
}

/// The ack for a picture's last part, sent the moment it arrives (before
/// decoding), so the host's round-trip measurement sees the network only.
pub fn ack_for(msg: &Message) -> Option<SessionMsg> {
    let Message::Binary(b) = msg else { return None };
    let (h, _) = TileHeader::decode(b)?;
    h.is_last().then_some(SessionMsg::Ack { seq: h.seq })
}

/// A decoded picture message.
pub enum Picture {
    /// A part of the picture (JPEG / PNG).
    Tile(crate::codec::Frame),
    /// A video frame (padded to whole blocks) and the parts of it to copy.
    Video {
        frame: Arc<crate::codec::Frame>,
        changed: Vec<crate::codec::Rect>,
    },
    /// The monitor's video stream is broken until the next keyframe;
    /// `refresh`: ask for one (once per break).
    Broken { refresh: bool },
}

/// Decoders of one session: a video stream per monitor keeps state from
/// frame to frame, so these see every picture message, in order.
#[derive(Default)]
pub struct Pictures {
    video: HashMap<u8, crate::video::VideoDecoder>,
    /// Monitors whose broken stream a refresh was already asked for.
    asked: std::collections::HashSet<u8>,
}

impl Pictures {
    /// Decode the picture in a binary message (`None` for anything else).
    pub fn decode(&mut self, msg: &Message) -> Option<Picture> {
        let Message::Binary(b) = msg else { return None };
        if FileChunk::decode(b).is_some() {
            return None;
        }
        let (h, data) = TileHeader::decode(b)?;
        if h.format != TileFormat::H264 {
            return crate::codec::decode_tile(h.format, data)
                .ok()
                .map(Picture::Tile);
        }
        let dec = match self.video.entry(h.monitor) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match crate::video::VideoDecoder::new()
            {
                Ok(d) => e.insert(d),
                Err(err) => {
                    log::warn!("{err:#}");
                    return None;
                }
            },
        };
        match dec.decode(data) {
            Ok((frame, changed)) => {
                self.asked.remove(&h.monitor);
                Some(Picture::Video { frame, changed })
            }
            Err(e) => {
                let refresh = self.asked.insert(h.monitor);
                if refresh {
                    log::info!("monitor {}: {e:#}, asking for a new picture", h.monitor);
                }
                Some(Picture::Broken { refresh })
            }
        }
    }
}

/// Handle the UI keeps for an open session.
pub struct SessionHandle {
    pub shared: Arc<Mutex<SessionShared>>,
    tx: mpsc::UnboundedSender<SessionMsg>,
    /// Ordered, paced channel for uploads (announcement + file pieces).
    raw: mpsc::Sender<Message>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl SessionHandle {
    /// Start connecting. `repaint` is called whenever something changed.
    pub fn start(
        target: Target,
        quality: Quality,
        view_only: bool,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> SessionHandle {
        let shared = Arc::new(Mutex::new(SessionShared::new(view_only)));
        shared.lock().unwrap().route = Route::for_url(target.url().as_deref());
        let (tx, rx) = mpsc::unbounded_channel();
        let (raw, raw_rx) = mpsc::channel(4);
        let s2 = shared.clone();
        let r2 = repaint.clone();
        match target.url() {
            Some(url) => {
                runtime().spawn(network_task(url, s2, rx, raw_rx, quality, r2));
            }
            None => {
                runtime().spawn(demo_task(s2, rx, raw_rx, quality, view_only, r2));
            }
        }
        SessionHandle {
            shared,
            tx,
            raw,
            repaint,
        }
    }

    /// A handle connected to nothing: what the app sends comes out of the
    /// receiver (tests of the screen windows).
    #[cfg(test)]
    pub fn recording(view_only: bool) -> (SessionHandle, mpsc::UnboundedReceiver<SessionMsg>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (raw, _) = mpsc::channel(4);
        let shared = Arc::new(Mutex::new(SessionShared::new(view_only)));
        (
            SessionHandle {
                shared,
                tx,
                raw,
                repaint: Arc::new(|| {}),
            },
            rx,
        )
    }

    pub fn send(&self, m: SessionMsg) {
        let _ = self.tx.send(m);
    }

    /// Stay on the relay, never try a direct path (compare the two in a
    /// stream test). Call right after [`Self::start`].
    pub fn relay_only(&self) {
        self.shared.lock().unwrap().relay_only = true;
    }

    /// Keep every picture message and host timing in `shared.log` from now
    /// on (`crate::stream_test`). Call right after [`Self::start`].
    pub fn record(&self) {
        self.shared
            .lock()
            .unwrap()
            .log
            .get_or_insert_with(StreamLog::default);
    }

    /// Sends input from another thread (keys read during an Alt+Tab grab).
    pub fn input_sender(&self) -> impl Fn(InputEvent) + Send + 'static {
        let tx = self.tx.clone();
        move |event| {
            let _ = tx.send(SessionMsg::Input { event });
        }
    }

    /// Put `text` (copied on this computer) on the remote clipboard, unless
    /// it is already there or the session only watches. Sent before any
    /// input that follows, so a Ctrl+V right after pastes it.
    pub fn send_clipboard(&self, text: &str) {
        if text.is_empty() || text.len() > crate::clipboard::MAX_TEXT {
            return;
        }
        {
            let mut s = self.shared.lock().unwrap();
            if s.view_only
                || s.remote_clipboard
                    .as_deref()
                    .is_some_and(|r| crate::clipboard::same_text(r, text))
            {
                return;
            }
            s.remote_clipboard = Some(text.to_string());
        }
        self.send(SessionMsg::Clipboard {
            text: text.to_string(),
        });
    }

    /// Hear the remote computer (`on`) or mute it. Only a change is sent;
    /// a helper that said hello since gets it with the answer to the hello.
    pub fn set_sound(&self, on: bool) {
        let send = {
            let mut s = self.shared.lock().unwrap();
            if s.sound == on {
                return;
            }
            s.sound = on;
            if !on {
                s.player = None; // stops at once, closes the output
            }
            s.state == ConnState::Live && s.helper_audio
        };
        if send {
            self.send(SessionMsg::Audio { on });
        }
    }

    /// Play this session's sound on `out` instead of the default output (tests).
    pub fn set_sound_output(&self, out: crate::audio::SinkFactory) {
        self.shared.lock().unwrap().sound_out = out;
    }

    /// Switch between "only watch" and "control" (ignored for locked links).
    pub fn set_view_only(&self, view_only: bool) {
        {
            let mut s = self.shared.lock().unwrap();
            if s.view_locked {
                return;
            }
            s.view_only = view_only; // the relay confirms with ViewMode
        }
        self.send(SessionMsg::SetViewOnly { view_only });
        (self.repaint)();
    }

    /// Show a remote folder ("" = starting places) in the file browser.
    pub fn list_remote(&self, path: &str) {
        let req = {
            let mut s = self.shared.lock().unwrap();
            s.remote_dir.loading = true;
            s.remote_changed = false;
            s.take_req()
        };
        self.send(SessionMsg::FsList {
            req,
            path: path.to_string(),
        });
    }

    /// Make a remote folder. Returns the request (answered by `FsDone`).
    pub fn mkdir_remote(&self, path: &str) -> u32 {
        let req = self.shared.lock().unwrap().take_req();
        self.send(SessionMsg::FsMkdir {
            req,
            path: path.to_string(),
        });
        req
    }

    /// Copy a remote file into `local_dir` (never overwrites).
    /// Returns the request (its [`Transfer`] has the same `req`).
    pub fn download(&self, remote: &FsEntry, local_dir: PathBuf) -> u32 {
        let req = {
            let mut s = self.shared.lock().unwrap();
            let req = s.take_req();
            s.downloads.insert(req, (local_dir.clone(), None));
            s.transfers.push(Transfer {
                req,
                name: remote.name.clone(),
                upload: false,
                done: 0,
                total: remote.size,
                confirmed: None,
                state: TransferState::Running,
                local: local_dir.join(&remote.name),
                remote: None,
            });
            req
        };
        self.send(SessionMsg::FsDownload {
            req,
            path: remote.path.clone(),
        });
        req
    }

    /// Copy a local file into the remote folder `remote_dir`.
    /// Returns the request (its [`Transfer`] has the same `req`).
    pub fn upload(&self, local: PathBuf, remote_dir: String) -> u32 {
        let name = local
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
        let req = {
            let mut s = self.shared.lock().unwrap();
            let req = s.take_req();
            s.transfers.push(Transfer {
                req,
                name: name.clone(),
                upload: true,
                done: 0,
                total: size,
                confirmed: None,
                state: TransferState::Running,
                local: local.clone(),
                remote: None,
            });
            req
        };
        let (raw, shared, repaint) = (self.raw.clone(), self.shared.clone(), self.repaint.clone());
        runtime().spawn(async move {
            use tokio::io::AsyncReadExt;
            let fail = |e: String| {
                if let Some(t) = shared.lock().unwrap().transfer(req) {
                    t.state = TransferState::Failed(e);
                }
                repaint();
            };
            let mut f = match tokio::fs::File::open(&local).await {
                Ok(f) => f,
                Err(e) => return fail(e.to_string()),
            };
            let announce = SessionMsg::FsUpload {
                req,
                dir: remote_dir,
                name,
                size,
            };
            if raw
                .send(Message::Text(
                    serde_json::to_string(&announce).unwrap().into(),
                ))
                .await
                .is_err()
            {
                return fail("connection closed".into());
            }
            if size == 0 {
                return;
            }
            let mut buf = vec![0u8; FileChunk::SIZE];
            let mut sent = 0u64;
            loop {
                let n = match f.read(&mut buf).await {
                    Ok(n) => n,
                    Err(e) => return fail(e.to_string()),
                };
                sent += n as u64;
                let last = n == 0 || sent >= size;
                if raw
                    .send(Message::Binary(
                        FileChunk { req, last }.encode(&buf[..n]).into(),
                    ))
                    .await
                    .is_err()
                {
                    return fail("connection closed".into());
                }
                if let Some(t) = shared.lock().unwrap().transfer(req) {
                    t.done = sent;
                }
                repaint();
                if last {
                    return;
                }
            }
        });
        req
    }

    /// Ask the remote shell which folder it is in (an empty command).
    pub fn shell_hello(&self) {
        let req = {
            let mut s = self.shared.lock().unwrap();
            s.shell.asked = Some(Instant::now());
            s.take_req()
        };
        self.send(SessionMsg::ShellRun {
            req,
            command: String::new(),
            powershell: false,
        });
    }

    /// Run a command in the remote shell (one at a time).
    pub fn shell_run(&self, command: &str) {
        let req = {
            let mut s = self.shared.lock().unwrap();
            if s.shell.running.is_some() {
                return;
            }
            let req = s.take_req();
            let line = format!("{} {command}\n", s.shell.prompt());
            s.shell.push_line(ShellText::Command, &line);
            s.shell.running = Some(req);
            (req, s.shell.windows() && s.shell.powershell)
        };
        let (req, powershell) = req;
        self.send(SessionMsg::ShellRun {
            req,
            command: command.to_string(),
            powershell,
        });
    }

    /// A command that is not run (`why` says so): shown in the transcript only.
    pub fn shell_not_run(&self, command: &str, why: &str) {
        let mut s = self.shared.lock().unwrap();
        let line = format!("{} {command}\n", s.shell.prompt());
        s.shell.push_line(ShellText::Command, &line);
        s.shell.push(ShellText::Note, &format!("[{why}]\n"));
    }

    /// Type into the running command (`""` = end of its input).
    pub fn shell_input(&self, text: &str) {
        let req = {
            let mut s = self.shared.lock().unwrap();
            let Some(req) = s.shell.running else { return };
            if text.is_empty() {
                s.shell.push(ShellText::Note, "[end of input]\n");
            } else {
                s.shell.push(ShellText::Command, text);
            }
            req
        };
        self.send(SessionMsg::ShellInput {
            req,
            text: text.to_string(),
        });
    }

    pub fn shell_stop(&self) {
        let running = self.shared.lock().unwrap().shell.running;
        if let Some(req) = running {
            self.send(SessionMsg::ShellStop { req });
        }
    }

    pub fn is_closed(&self) -> bool {
        matches!(self.shared.lock().unwrap().state, ConnState::Closed(_))
    }
}

async fn network_task(
    url: String,
    shared: Arc<Mutex<SessionShared>>,
    mut rx: mpsc::UnboundedReceiver<SessionMsg>,
    mut raw_rx: mpsc::Receiver<Message>,
    quality: Quality,
    repaint: Arc<dyn Fn() + Send + Sync>,
) {
    let mut quality = quality;
    let close = |reason: String| {
        let mut s = shared.lock().unwrap();
        if !matches!(s.state, ConnState::Closed(_)) {
            s.state = ConnState::Closed(reason);
        }
    };
    let ws = match crate::dns::ws_connect(url.as_str()).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            close(match e {
                tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 401 => {
                    "Please sign in again".into()
                }
                tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 403 => {
                    "This link has expired or the access was withdrawn".into()
                }
                other => format!("Cannot reach the server: {other}"),
            });
            repaint();
            return;
        }
    };
    let (mut sink, mut stream) = ws.split();
    let (mut direct, mut direct_events) = crate::direct::DirectState::new(true);
    let server = Route::for_url(Some(&url));
    let server_url = url
        .replacen("wss://", "https://", 1)
        .replacen("ws://", "http://", 1);
    let mut relay_ping = tokio::time::interval(crate::direct::RELAY_PING);
    let mut pictures = Pictures::default();
    loop {
        // What to send (through `direct.send`: the direct path when in use).
        let mut out: Vec<Message> = Vec::new();
        // Signalling for the relay only.
        let mut relay: Vec<SessionMsg> = Vec::new();
        // From the host (either path): acked at once, then decoded.
        let mut inbox: Vec<Message> = Vec::new();
        let mut relay_ping_due = false;
        tokio::select! {
            _ = relay_ping.tick() => relay_ping_due = true,
            msg = stream.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(_)) | None => { close("Connection lost".into()); break; }
                };
                if let Message::Close(_) = msg { close("Connection closed".into()); break; }
                match direct_signal(&msg) {
                    Some(SessionMsg::DirectInfo { stun_port, stun_servers }) => {
                        if !shared.lock().unwrap().relay_only {
                            direct.allowed(&server_url, stun_port, stun_servers);
                        }
                    }
                    Some(SessionMsg::DirectOffer { fp, addrs, hard_nat, attempt }) => relay.extend(direct.offer(fp, addrs, hard_nat, attempt)),
                    Some(SessionMsg::PathSwitch { direct: d }) => {
                        if let Some(m) = direct.peer_switched(d) {
                            relay.push(m);
                            out.push(crate::direct::json(&SessionMsg::Refresh));
                        }
                    }
                    _ => inbox.push(msg),
                }
            }
            msg = direct.recv() => match msg {
                // Only pictures and the host's own messages: the relay's never come this way.
                Ok(msg) => if direct_signal(&msg).is_none() && !relay_message(&msg) {
                    inbox.push(msg);
                },
                Err(e) => {
                    log::info!("direct connection lost: {e:#}");
                    relay.extend(direct.broken());
                    out.push(crate::direct::json(&SessionMsg::Refresh)); // pictures on the way are lost
                }
            },
            Some(ev) = direct_events.recv() => {
                relay.extend(match ev {
                    crate::direct::Event::Bound(n, ep) => direct.bound(n, ep),
                    crate::direct::Event::Linked(n, link) => direct.linked(n, link),
                    crate::direct::Event::Retry(n) => { direct.retry(n); None }
                    crate::direct::Event::NoAnswer(n) => { direct.no_answer(n); None }
                });
            }
            cmd = rx.recv() => match cmd {
                // From this program: leave the direct path, as if it broke
                // (it is tried again later).
                Some(SessionMsg::PathSwitch { direct: false }) => {
                    relay.extend(direct.broken());
                    out.push(crate::direct::json(&SessionMsg::Refresh));
                }
                // Mode switches go to the relay, never the direct path: the relay
                // decides and tells the host, which ignores them from the viewer.
                Some(m @ SessionMsg::SetViewOnly { .. }) => relay.push(m),
                Some(m) => {
                    let m = match m {
                        SessionMsg::Quality { quality: q } => {
                            quality = q;
                            // Only what this helper understands.
                            let video = shared.lock().unwrap().helper_video;
                            SessionMsg::Quality { quality: q.for_helper(video) }
                        }
                        m => m,
                    };
                    out.push(crate::direct::json(&m));
                }
                None => { let _ = sink.close().await; break; }
            },
            Some(m) = raw_rx.recv() => out.push(m),
        }
        let mut ok = true;
        if relay_ping_due {
            ok &= sink.send(Message::Ping(Default::default())).await.is_ok();
        }
        for m in &relay {
            ok &= sink.send(crate::direct::json(m)).await.is_ok();
        }
        // Acks go out before decoding, so the host's round trip is the network's.
        let acks: Vec<Message> = inbox
            .iter()
            .filter_map(ack_for)
            .map(|a| crate::direct::json(&a))
            .collect();
        for m in acks.into_iter().chain(out) {
            for m in direct.send(m).await {
                ok &= sink.send(m).await.is_ok();
            }
        }
        for msg in &inbox {
            let replies = receive(&shared, &mut pictures, msg, &quality);
            for r in &replies {
                for m in direct.send(crate::direct::json(r)).await {
                    ok &= sink.send(m).await.is_ok();
                }
            }
        }
        if !ok {
            close("Connection lost".into());
            break;
        }
        let route = server.with(&direct);
        {
            let mut sh = shared.lock().unwrap();
            if sh.route != route {
                sh.route = route;
            }
        }
        repaint();
        if matches!(shared.lock().unwrap().state, ConnState::Closed(_)) {
            break;
        }
    }
    direct.broken();
    repaint();
}

/// The direct-path messages the relay passes on (`None` for anything else).
fn direct_signal(msg: &Message) -> Option<SessionMsg> {
    let Message::Text(t) = msg else { return None };
    let t = t.as_str();
    if !(t.contains(r#""t":"direct_"#) || t.contains(r#""t":"path_switch""#)) {
        return None;
    }
    serde_json::from_str(t).ok().filter(|m| {
        matches!(
            m,
            SessionMsg::DirectInfo { .. }
                | SessionMsg::DirectOffer { .. }
                | SessionMsg::PathSwitch { .. }
        )
    })
}

/// Messages only the relay sends (never taken from the direct path).
fn relay_message(msg: &Message) -> bool {
    let Message::Text(t) = msg else { return false };
    matches!(
        serde_json::from_str::<SessionMsg>(t.as_str()),
        Ok(SessionMsg::Closed { .. } | SessionMsg::ViewMode { .. })
    )
}

/// Same as a network session but talking to a pretend two-screen computer
/// inside this program — lets the person try windows and quality settings.
async fn demo_task(
    shared: Arc<Mutex<SessionShared>>,
    mut rx: mpsc::UnboundedReceiver<SessionMsg>,
    mut raw_rx: mpsc::Receiver<Message>,
    quality: Quality,
    mut view_only: bool,
    repaint: Arc<dyn Fn() + Send + Sync>,
) {
    let mut quality = quality;
    let mut pictures = Pictures::default();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(32);
    let file_out = out_tx.clone();
    // The demo computer's files are this computer's files.
    let mut files = crate::files::FileService::default();
    // ...and its shell is this computer's shell.
    let mut shell = crate::shell::ShellService::new(true);
    // ...and it plays a chime now and then.
    let mut audio = crate::audio::AudioService::new(true);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::spawn(move || {
        crate::host::screen_loop(true, view_only, false, None, cmd_rx, out_tx, stop2)
    });
    loop {
        tokio::select! {
            out = out_rx.recv() => match out {
                Some(msg) => {
                    if let Some(ack) = ack_for(&msg) { let _ = cmd_tx.send(ack); }
                    let replies = receive(&shared, &mut pictures, &msg, &quality);
                    for r in replies { let _ = cmd_tx.send(r); }
                    repaint();
                }
                None => break,
            },
            cmd = rx.recv() => match cmd {
                Some(m) => {
                    if let SessionMsg::Quality { quality: q } = &m { quality = *q; }
                    if let SessionMsg::SetViewOnly { view_only: v } = m {
                        // The demo plays the relay's part: confirm the switch.
                        view_only = v;
                        let _ = cmd_tx.send(SessionMsg::SetViewOnly { view_only: v });
                        shared.lock().unwrap().view_only = v;
                        repaint();
                        continue;
                    }
                    if view_only && m.is_control() { continue; }
                    if let SessionMsg::Audio { on } = m {
                        audio.set(on, &file_out);
                    } else if m.is_file_request() {
                        files.handle(m, &file_out).await;
                    } else if m.is_shell_request() {
                        shell.handle(m, &file_out).await;
                    } else {
                        let _ = cmd_tx.send(m);
                    }
                }
                None => break,
            },
            Some(m) = raw_rx.recv() => {
                if view_only { continue; }
                match m {
                    Message::Text(t) => {
                        if let Ok(m) = serde_json::from_str::<SessionMsg>(&t) { files.handle(m, &file_out).await; }
                    }
                    Message::Binary(b) => {
                        if let Some((c, data)) = FileChunk::decode(&b)
                            && let Some(reply) = files.chunk(c, data)
                        {
                            let _ = file_out.send(Message::Text(serde_json::to_string(&reply).unwrap().into())).await;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    #[test]
    fn video_session_reproduces_the_screen_and_sharpens_it_once_still() {
        use crate::codec::{MonitorEncoder, Rect};
        use crate::quality::{Codec, ColorDepth};
        let q = Quality {
            codec: Codec::Video,
            color: ColorDepth::Full,
            ..Quality::default()
        };
        let (w, h) = (330, 210); // not whole 16×16 blocks
        let screen = |shift: u32| {
            let mut f = crate::codec::Frame::filled(w, h, [240, 240, 240, 255]);
            for y in 0..h {
                for x in 0..w {
                    if y < 100 && ((x + shift) / 5 + y / 7).is_multiple_of(4) {
                        f.set_pixel(x, y, [20, 40, 160, 255]);
                    }
                }
            }
            f
        };
        let mut enc = MonitorEncoder::default();
        let mut pictures = Pictures::default();
        let mut s = SessionShared::new(false);
        let mut seq = 0;
        let send = |msgs: Vec<Vec<u8>>, s: &mut SessionShared, p: &mut Pictures| {
            for m in msgs {
                let m = Message::Binary(m.into());
                let decoded = p.decode(&m);
                assert!(
                    s.apply_decoded(&m, decoded, &q).is_empty(),
                    "no refresh needed"
                );
            }
        };
        for shift in [0, 3, 9] {
            seq += 1;
            let msgs = enc.encode(screen(shift), &q, 0, seq).unwrap();
            assert_eq!(msgs.len(), 1, "one video frame");
            assert_eq!(
                TileHeader::decode(&msgs[0]).unwrap().0.format,
                TileFormat::H264
            );
            send(msgs, &mut s, &mut pictures);
            let got = s.canvases[&0].frame.as_ref().unwrap();
            assert_eq!((got.width, got.height), (w, h));
            let expect = screen(shift);
            let off = (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let (a, b) = (got.pixel(x, y), expect.pixel(x, y));
                    (0..3).any(|i| a[i].abs_diff(b[i]) > 60)
                })
                .count();
            assert!(
                off < (w * h / 50) as usize,
                "picture {shift}: {off} pixels far off"
            );
        }
        // Nothing moved: nothing sent.
        assert!(enc.encode(screen(9), &q, 0, seq + 1).unwrap().is_empty());
        // Still: the soft parts come again lossless, as pictures.
        assert!(enc.needs_refine());
        let sharp = enc.refine(&q, 0, seq + 2).unwrap();
        assert!(
            sharp
                .iter()
                .all(|m| TileHeader::decode(m).unwrap().0.format != TileFormat::H264)
        );
        send(sharp, &mut s, &mut pictures);
        assert_eq!(
            s.canvases[&0].frame.as_ref().unwrap(),
            &screen(9),
            "exact once still"
        );
        // A small change: only that part is copied from the next video frame.
        let mut moved = screen(9);
        moved.fill_rect(
            Rect {
                x: 200,
                y: 150,
                w: 20,
                h: 20,
            },
            [200, 0, 0, 255],
        );
        send(
            enc.encode(moved, &q, 0, seq + 3).unwrap(),
            &mut s,
            &mut pictures,
        );
        let got = s.canvases[&0].frame.as_ref().unwrap();
        assert_eq!(
            got.pixel(10, 10),
            screen(9).pixel(10, 10),
            "still parts stay sharp"
        );
        let red = got.pixel(210, 160);
        assert!(red[0] > 150 && red[1] < 60, "{red:?}");
    }

    #[test]
    fn a_lost_video_frame_asks_for_one_refresh() {
        use crate::codec::MonitorEncoder;
        let q = Quality {
            codec: crate::quality::Codec::Video,
            ..Quality::default()
        };
        let f = |c: u8| crate::codec::Frame::filled(64, 48, [c, 100, 100, 255]);
        let mut enc = MonitorEncoder::default();
        let mut pictures = Pictures::default();
        let mut s = SessionShared::new(false);
        let mut apply = |m: Vec<u8>, s: &mut SessionShared| {
            let m = Message::Binary(m.into());
            let d = pictures.decode(&m);
            s.apply_decoded(&m, d, &q)
        };
        assert!(apply(enc.encode(f(10), &q, 0, 1).unwrap().remove(0), &mut s).is_empty());
        let _lost = enc.encode(f(50), &q, 0, 2).unwrap();
        let r = apply(enc.encode(f(90), &q, 0, 3).unwrap().remove(0), &mut s);
        assert_eq!(r, vec![SessionMsg::Refresh]);
        let r = apply(enc.encode(f(130), &q, 0, 4).unwrap().remove(0), &mut s);
        assert!(r.is_empty(), "asked once");
        enc.reset(); // what the host does on Refresh
        assert!(apply(enc.encode(f(170), &q, 0, 5).unwrap().remove(0), &mut s).is_empty());
    }

    #[test]
    fn video_only_goes_to_helpers_that_can() {
        let q = Quality {
            codec: crate::quality::Codec::Video,
            ..Quality::default()
        };
        assert_eq!(q.for_helper(true).codec, crate::quality::Codec::Video);
        assert_eq!(q.for_helper(false).codec, crate::quality::Codec::Auto);
        let old_hello = r#"{"t":"hello","hostname":"pc","os":"Linux","version":"0.1.27","monitors":[],"view_only":false}"#;
        let mut s = SessionShared::new(false);
        let r = s.apply(&Message::Text(old_hello.into()), &q);
        assert!(!s.helper_video);
        assert!(r.contains(&SessionMsg::Quality {
            quality: q.for_helper(false)
        }));
    }

    use super::*;

    #[test]
    fn helper_progress_is_how_far_an_upload_got() {
        let mut s = SessionShared::new(false);
        let transfer = |req, upload| Transfer {
            req,
            name: "big.bin".into(),
            upload,
            done: 0,
            total: 5_000_000,
            confirmed: None,
            state: TransferState::Running,
            local: PathBuf::from("big.bin"),
            remote: None,
        };
        s.transfers.push(transfer(1, true));
        s.transfers.push(transfer(2, false));
        // Everything handed to the connection: that's not yet arrived.
        s.transfer(1).unwrap().done = 5_000_000;
        assert_eq!(s.transfer(1).unwrap().progress(), 5_000_000);
        let progress = |req, done| {
            Message::Text(
                serde_json::to_string(&SessionMsg::FsProgress { req, done })
                    .unwrap()
                    .into(),
            )
        };
        let q = Quality::default();
        s.apply_decoded(&progress(1, 1_048_576), None, &q);
        assert_eq!(s.transfer(1).unwrap().confirmed, Some(1_048_576));
        assert_eq!(s.transfer(1).unwrap().progress(), 1_048_576);
        assert_eq!(s.transfer(1).unwrap().state, TransferState::Running);
        // Never more than the file, never for downloads or unknown requests.
        s.apply_decoded(&progress(1, 9_999_999), None, &q);
        assert_eq!(s.transfer(1).unwrap().confirmed, Some(5_000_000));
        s.apply_decoded(&progress(2, 1_000), None, &q);
        s.apply_decoded(&progress(77, 1_000), None, &q);
        assert_eq!(s.transfer(2).unwrap().confirmed, None);
        // The end confirms all of it.
        s.transfer(1).unwrap().confirmed = Some(2_000_000);
        let done = SessionMsg::FsDone {
            req: 1,
            path: "C:\\big.bin".into(),
            error: None,
        };
        s.apply_decoded(
            &Message::Text(serde_json::to_string(&done).unwrap().into()),
            None,
            &q,
        );
        let t = s.transfer(1).unwrap();
        assert_eq!(
            (t.confirmed, &t.state),
            (Some(5_000_000), &TransferState::Done)
        );
        assert_eq!(t.remote.as_deref(), Some("C:\\big.bin"));
    }

    #[test]
    fn route_tells_relay_and_encryption() {
        assert_eq!(
            Route::for_url(Some("wss://rd.example.com/ws/view/m1?token=x")),
            Route::Relay {
                server: "rd.example.com".into(),
                encrypted: true,
                why: None
            }
        );
        assert_eq!(
            Route::for_url(Some("ws://10.0.0.5:8470/ws/guest/ab")),
            Route::Relay {
                server: "10.0.0.5:8470".into(),
                encrypted: false,
                why: None
            }
        );
        assert_eq!(Route::for_url(None), Route::Demo);
        assert!(
            Route::for_url(Some("ws://h/x"))
                .describe()
                .contains("NOT encrypted")
        );
        let why = Route::Relay {
            server: "s".into(),
            encrypted: true,
            why: Some("the remote computer is behind a strict NAT".into()),
        };
        assert_eq!(why.short(), "via relay");
        assert!(
            why.describe()
                .contains("No direct path: the remote computer is behind a strict NAT")
        );
        let lan = Route::Direct {
            server: "s".into(),
            encrypted: true,
            peer: "192.168.1.9:4000".parse().unwrap(),
        };
        assert_eq!(lan.short(), "direct (LAN)");
        assert!(lan.describe().contains("same local network"));
        let p2p = Route::Direct {
            server: "s".into(),
            encrypted: true,
            peer: "203.0.113.9:4000".parse().unwrap(),
        };
        assert_eq!(p2p.short(), "direct (p2p)");
    }

    #[test]
    fn latency_adds_up_host_network_and_viewer_parts() {
        let mut s = SessionShared::new(false);
        assert_eq!(s.latency.total_ms(), None);
        let t = serde_json::to_string(&SessionMsg::Timing {
            capture_ms: 3.0,
            encode_ms: 7.0,
            rtt_ms: Some(30.0),
            pace_fps: Some(14.0),
        })
        .unwrap();
        s.apply(&Message::Text(t.into()), &Quality::default());
        assert_eq!(
            s.latency.total_ms(),
            Some(40.0),
            "nothing measured here yet"
        );
        s.latency.decode_ms = Some(2.0);
        s.latency.draw_ms = Some(8.0);
        assert_eq!(s.latency.total_ms(), Some(50.0));
        assert!(s.latency.describe().contains("Network round trip: 30 ms"));
        assert!(s.latency.describe().contains("automatic): up to 14"));
        // A host that sends nonsense can't break the numbers.
        let bad = r#"{"t":"timing","capture_ms":-5.0,"encode_ms":1e30,"rtt_ms":null}"#;
        s.apply(&Message::Text(bad.into()), &Quality::default());
        let h = s.latency.host.unwrap();
        assert_eq!((h.capture_ms, h.encode_ms, h.rtt_ms), (0.0, 60_000.0, None));
        assert_eq!(s.latency.total_ms(), None, "no round trip yet");
    }

    #[test]
    fn drawn_measures_arrival_to_screen() {
        let mut s = SessionShared::new(false);
        s.undrawn
            .insert(0, Instant::now() - std::time::Duration::from_millis(12));
        s.drawn(0);
        s.drawn(1); // nothing waiting: ignored
        assert_eq!(s.window_draw.1, 1);
        assert!(s.window_draw.0 >= 12.0);
    }

    #[test]
    fn parses_temporary_links() {
        assert_eq!(
            parse_link(" https://rd.example.com/g/abc123 "),
            Some(GuestLink {
                server: "https://rd.example.com".into(),
                token: "abc123".into()
            })
        );
        assert_eq!(
            parse_link("http://10.0.0.2:8470/g/ff00/").unwrap().server,
            "http://10.0.0.2:8470"
        );
        assert!(parse_link("https://rd.example.com/x/abc").is_none());
        assert!(parse_link("rd.example.com/g/abc").is_none());
        assert!(parse_link("https://rd.example.com/g/a b").is_none());
    }

    #[test]
    fn target_urls() {
        let t = Target::Admin {
            server: "https://rd.x.com".into(),
            token: "tk".into(),
            machine_id: "m1".into(),
            view_only: true,
            mcp: false,
        };
        assert_eq!(
            t.url().unwrap(),
            "wss://rd.x.com/ws/view/m1?token=tk&view_only=1"
        );
        let t = Target::Admin {
            server: "http://h:1".into(),
            token: "tk".into(),
            machine_id: "m1".into(),
            view_only: false,
            mcp: true,
        };
        assert_eq!(
            t.url().unwrap(),
            "ws://h:1/ws/view/m1?token=tk&view_only=0&client=mcp"
        );
        let g = Target::Guest(GuestLink {
            server: "http://h:1".into(),
            token: "zz".into(),
        });
        assert_eq!(g.url().unwrap(), "ws://h:1/ws/guest/zz");
        assert!(Target::Demo.url().is_none());
    }

    #[test]
    fn sound_is_asked_for_only_when_wanted_and_the_helper_can() {
        let q = Quality::default();
        let hello = |audio| {
            let m = SessionMsg::Hello {
                hostname: "pc".into(),
                os: "Linux".into(),
                version: "1".into(),
                monitors: vec![],
                view_only: false,
                video: false,
                audio,
            };
            Message::Text(serde_json::to_string(&m).unwrap().into())
        };
        let asks = |r: &[SessionMsg]| r.contains(&SessionMsg::Audio { on: true });
        let mut muted = SessionShared::new(false);
        assert!(!asks(&muted.apply(&hello(true), &q)), "muted");
        assert!(muted.helper_audio);
        let mut old = SessionShared::new(false);
        old.sound = true;
        assert!(
            !asks(&old.apply(&hello(false), &q)),
            "an older Farlink host"
        );
        let mut s = SessionShared::new(false);
        s.sound = true;
        assert!(asks(&s.apply(&hello(true), &q)));

        // Pieces are counted always, played only while wanted.
        let played = Arc::new(Mutex::new(0usize));
        let p2 = played.clone();
        struct Count(Arc<Mutex<usize>>);
        impl crate::audio::Sink for Count {
            fn play(&mut self, pcm: &[i16]) -> Result<()> {
                *self.0.lock().unwrap() += pcm.len();
                Ok(())
            }
        }
        s.sound_out =
            Arc::new(move || Ok(Box::new(Count(p2.clone())) as Box<dyn crate::audio::Sink>));
        let mut enc = crate::audio::Encoder::new().unwrap();
        let piece = Message::Binary(
            crate::proto::audio_encode(&enc.encode(&[0; crate::audio::FRAME_SAMPLES]).unwrap())
                .into(),
        );
        assert!(s.apply(&piece, &q).is_empty());
        assert_eq!(s.sound_packets, 1);
        for _ in 0..100 {
            if *played.lock().unwrap() > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(*played.lock().unwrap(), crate::audio::FRAME_SAMPLES);
        s.sound = false;
        s.player = None;
        s.apply(&piece, &q);
        assert_eq!(s.sound_packets, 2);
        assert!(s.player.is_none(), "muted: nothing opens the output");
    }

    #[test]
    fn shared_state_follows_messages() {
        let mut s = SessionShared::new(false);
        let q = Quality::default();
        let hello = SessionMsg::Hello {
            hostname: "pc".into(),
            os: "Windows".into(),
            version: "1".into(),
            monitors: crate::desktop::TestPattern::dual().monitors,
            view_only: true,
            video: false,
            audio: false,
        };
        let r = s.apply(
            &Message::Text(serde_json::to_string(&hello).unwrap().into()),
            &q,
        );
        assert_eq!(
            r,
            vec![
                SessionMsg::Quality { quality: q },
                SessionMsg::PointerMode { local: true }
            ],
            "sends our quality on hello and asks to draw the pointer here"
        );
        assert_eq!(s.state, ConnState::Live);
        assert!(s.view_only, "host can force view-only");
        assert_eq!(s.monitors.len(), 2);

        let mut enc = crate::codec::MonitorEncoder::default();
        let frame = crate::codec::Frame::filled(100, 50, [1, 2, 3, 255]);
        let msgs = enc.encode(frame, &q, 1, 7).unwrap();
        let mut acks = Vec::new();
        for m in msgs {
            let m = Message::Binary(m.into());
            acks.extend(ack_for(&m));
            assert!(
                s.apply(&m, &q).is_empty(),
                "acks go before decoding, not from apply"
            );
        }
        assert_eq!(acks, vec![SessionMsg::Ack { seq: 7 }]);
        assert_eq!(ack_for(&Message::Text("{}".into())), None);
        assert_eq!(s.canvases[&1].frame.as_ref().unwrap().width, 100);

        // Pointer shapes are checked before use; positions are kept.
        let arrow = crate::desktop::PointerImage::arrow();
        let shape = |id, rgba: String| SessionMsg::PointerShape {
            id,
            width: arrow.width,
            height: arrow.height,
            hot_x: 0,
            hot_y: 0,
            rgba,
        };
        for bad in [
            shape(0, crate::util::base64_encode(&arrow.rgba)),
            shape(2, "AAAA".into()),
            shape(3, "not base64!".into()),
        ] {
            s.apply(
                &Message::Text(serde_json::to_string(&bad).unwrap().into()),
                &q,
            );
        }
        assert!(s.pointer_shapes.is_empty(), "broken shapes ignored");
        s.apply(
            &Message::Text(
                serde_json::to_string(&shape(1, crate::util::base64_encode(&arrow.rgba)))
                    .unwrap()
                    .into(),
            ),
            &q,
        );
        assert_eq!(s.pointer_shapes[&1], arrow);
        let pos = SessionMsg::Pointer {
            x: 10,
            y: 20,
            shape: 1,
        };
        s.apply(
            &Message::Text(serde_json::to_string(&pos).unwrap().into()),
            &q,
        );
        assert_eq!(s.pointer, Some((10, 20, 1)));

        let closed = SessionMsg::Closed {
            reason: "bye".into(),
        };
        s.apply(
            &Message::Text(serde_json::to_string(&closed).unwrap().into()),
            &q,
        );
        assert_eq!(s.state, ConnState::Closed("bye".into()));
    }

    #[test]
    fn demo_previews_decode_and_broken_pictures_are_skipped() {
        let mons = crate::desktop::TestPattern::dual().monitors;
        let mut p = demo_preview(&mons, 1);
        assert_eq!(p.shots.len(), 2);
        let frames = decode_preview(&p);
        assert_eq!(
            frames
                .iter()
                .map(|(i, f)| (*i, f.width, f.height))
                .collect::<Vec<_>>(),
            vec![(0, 480, 270), (1, 480, 384)]
        );
        p.shots[0].jpeg = "not base64!".into();
        p.shots[1].jpeg = crate::util::base64_encode(b"not a jpeg");
        assert!(decode_preview(&p).is_empty());
    }

    #[test]
    fn full_screen_programs_are_explained_instead_of_run() {
        for c in [
            "htop",
            "top",
            "sudo htop",
            "/usr/bin/top -d 1",
            "vim notes.txt",
            "nano",
            "watch df -h",
            "watch -n 1 ls -b",
            "ps aux | less && htop",
            "LANG=C top",
            "iftop -i eth0",
            "tmux",
            "cd /tmp; vi x",
        ] {
            assert!(needs_terminal(c).is_some(), "{c}");
        }
        assert!(
            needs_terminal("htop")
                .unwrap()
                .starts_with("htop needs a full terminal")
        );
        for c in [
            "top -b -n 1",
            "top -bn1 | head",
            "iotop --batch -n 1",
            "less /etc/hostname",
            "man ls",
            "echo htop",
            "grep top /etc/services",
            "vim --version",
            "emacs --batch -l x.el",
            "stop",
            "ls -la",
            "",
        ] {
            assert_eq!(needs_terminal(c), None, "{c}");
        }
    }

    #[test]
    fn a_command_not_run_shows_why() {
        let handle = SessionHandle::start(Target::Demo, Quality::default(), false, Arc::new(|| {}));
        handle.shell_not_run("htop", "htop needs a full terminal");
        let s = handle.shared.lock().unwrap();
        assert_eq!(
            s.shell.running, None,
            "nothing runs, so the next command can"
        );
        assert_eq!(s.shell.text(), " $ htop\n[htop needs a full terminal]\n");
    }

    #[test]
    fn shell_output_loses_terminal_codes_and_carriage_returns() {
        assert_eq!(clean_output("\x1b[1;31mred\x1b[0m ok\r\n"), "red ok\n");
        assert_eq!(clean_output("\x1b]0;title\x07after\tTab"), "after\tTab");
        assert_eq!(clean_output("\x1b]8;;http://x\x1b\\link"), "link");
        assert_eq!(clean_output("bell\x07 back\x08"), "bell back");
        assert_eq!(clean_output("Привет"), "Привет");
    }

    #[test]
    fn shell_transcript_marks_failures_and_keeps_the_folder() {
        let mut log = ShellLog::default();
        assert_eq!(log.cwd, None);
        log.message(SessionMsg::ShellDone {
            req: 1,
            code: None,
            cwd: "/home/a".into(),
            error: None,
        });
        assert_eq!(log.cwd.as_deref(), Some("/home/a"));
        assert!(
            log.parts.is_empty(),
            "the first answer only names the folder"
        );
        assert_eq!(log.prompt(), "/home/a $");
        assert!(!log.windows());

        log.running = Some(2);
        log.message(SessionMsg::ShellOutput {
            req: 2,
            text: "partial".into(),
            err: false,
        });
        log.message(SessionMsg::ShellOutput {
            req: 2,
            text: " line".into(),
            err: false,
        });
        log.message(SessionMsg::ShellOutput {
            req: 2,
            text: "boom\n".into(),
            err: true,
        });
        log.message(SessionMsg::ShellDone {
            req: 2,
            code: Some(2),
            cwd: "/tmp".into(),
            error: None,
        });
        assert_eq!(log.running, None);
        assert_eq!(log.cwd.as_deref(), Some("/tmp"));
        assert_eq!(
            log.parts,
            vec![
                (ShellText::Out, "partial line".into()),
                (ShellText::Err, "boom\n".into()),
                (ShellText::Note, "[exit code 2]\n".into()),
            ]
        );

        log.running = Some(3);
        log.message(SessionMsg::ShellOutput {
            req: 3,
            text: "no newline".into(),
            err: false,
        });
        log.message(SessionMsg::ShellDone {
            req: 3,
            code: Some(0),
            cwd: "/tmp".into(),
            error: None,
        });
        assert!(
            log.text().ends_with("no newline\n"),
            "the next prompt starts on its own line"
        );
        log.message(SessionMsg::ShellDone {
            req: 4,
            code: None,
            cwd: "/tmp".into(),
            error: Some("Another command is still running".into()),
        });
        assert!(log.text().ends_with("[Another command is still running]\n"));

        log.clear();
        assert!(log.parts.is_empty() && log.text().is_empty());
    }

    #[test]
    fn windows_prompts_follow_the_chosen_shell() {
        let mut log = ShellLog {
            cwd: Some("C:\\Users\\admin".into()),
            ..Default::default()
        };
        assert!(log.windows());
        assert!(log.powershell, "PowerShell by default");
        assert_eq!(log.prompt(), "PS C:\\Users\\admin>");
        log.powershell = false;
        assert_eq!(log.prompt(), "C:\\Users\\admin>");
    }

    #[test]
    fn shell_transcript_drops_the_oldest_text_past_the_limit() {
        let mut log = ShellLog::default();
        log.push(ShellText::Command, "first\n");
        let chunk = "ж".repeat(1000); // 2 bytes each: cuts must land between characters
        for i in 0..400 {
            log.push(
                if i % 2 == 0 {
                    ShellText::Out
                } else {
                    ShellText::Err
                },
                &chunk,
            );
        }
        let text = log.text();
        assert!(text.len() <= MAX_SHELL_TEXT);
        assert!(text.len() > MAX_SHELL_TEXT - 4);
        assert!(!text.contains("first"), "the oldest went first");
        assert_eq!(log.len, text.len());
    }

    /// The demo computer's shell is this computer's: a whole round through
    /// the session handle, as the shell window does it.
    #[cfg(unix)]
    #[test]
    fn demo_shell_runs_commands_through_the_session() {
        let handle = SessionHandle::start(Target::Demo, Quality::default(), false, Arc::new(|| {}));
        let wait = |what: &str, done: &dyn Fn(&ShellLog) -> bool| {
            let start = Instant::now();
            while !done(&handle.shared.lock().unwrap().shell) {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(10),
                    "waiting for {what}"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        handle.shell_hello();
        wait("the folder", &|l| l.cwd.is_some());
        handle.shell_run("echo from-the-shell; echo warn >&2");
        assert!(handle.shared.lock().unwrap().shell.running.is_some());
        handle.shell_run("echo ignored while busy");
        wait("the end", &|l| l.running.is_none());
        let shared = handle.shared.lock().unwrap();
        let log = &shared.shell;
        let text = log.text();
        assert!(
            text.contains("$ echo from-the-shell; echo warn >&2\n"),
            "{text}"
        );
        assert!(text.contains("from-the-shell\n"), "{text}");
        assert!(
            log.parts
                .iter()
                .any(|(k, t)| *k == ShellText::Err && t.contains("warn"))
        );
        assert!(!text.contains("ignored"), "one command at a time");
    }
}
