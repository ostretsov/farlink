//! MCP server: lets an AI assistant (Claude Code, Claude Desktop, any MCP
//! client) use the computers of a Farlink relay — list them, look at their
//! screens, click and type, run shell commands and move files.
//!
//! ```text
//! farlink mcp [--server https://remote.example.com] [--user anna] [--read-only]
//! ```
//!
//! It speaks JSON-RPC 2.0 over stdin/stdout (one message per line, the MCP
//! "stdio" transport) and signs in to the relay like the desktop app does:
//! `FARLINK_PASSWORD` (with `--user` / `FARLINK_USER` for an Administrator
//! account), else `FARLINK_TOKEN`, else the desktop app's saved sign-in.
//! Administrators only: a person (role User) is refused here and by the
//! relay (`server::no_mcp_for_people`).
//!
//! Each computer gets one control session, opened on first use and kept
//! (no screens watched, so nothing is captured until a screenshot is asked
//! for: those come from the helper at full size, like "Take screenshot").

use crate::net::{
    Api, ConnState, SessionHandle, SessionShared, ShellText, Target, Transfer, TransferState,
};
use crate::proto::{FsEntry, InputEvent, MonitorInfo, MouseButton, SessionMsg};
use crate::server::{MachineView, Overview};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// MCP versions this server knows (newest last); a client asking for
/// another one gets the newest.
const PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// Longest side of a screenshot unless the call says otherwise (pictures
/// much bigger than this are scaled down by the model anyway).
pub const SHOT_SIZE: u32 = 1280;
/// Most output of one command handed back (the end is kept).
pub const MAX_OUTPUT: usize = 100 * 1024;
/// Biggest file `read_file` returns as text.
pub const MAX_READ: u64 = 2 * 1024 * 1024;
const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 3600;
/// An open connection that does not come up within this long has failed.
const CONNECT_WAIT: f32 = 20.0;
/// A computer's connection unused for this long is closed (it shows in the
/// relay's "Connected now" list and keeps the helper busy); the next tool
/// call for that computer opens a new one, in the same shell folder.
pub const SESSION_IDLE: Duration = Duration::from_secs(120);
/// How often `run` looks for idle connections while no request comes.
const IDLE_CHECK: Duration = Duration::from_secs(15);
/// A transfer that moves no bytes for this long has failed.
const STALL: Duration = Duration::from_secs(60);
/// An upload to a helper that doesn't report progress (before `FsProgress`):
/// what was sent may still sit in socket, relay and QUIC buffers (many MB),
/// so after the last byte left it gets extra time to drain at this rate…
const SLOW_LINK: u64 = 64 * 1024;
/// …for at most this much of it.
const MAX_IN_FLIGHT: u64 = 32 * 1024 * 1024;
/// `wait_until_still`: time between two looks at the screen…
const STILL_GAP: Duration = Duration::from_millis(300);
/// …and the longest it waits before handing back the latest picture.
const STILL_LIMIT: Duration = Duration::from_secs(5);

/// How to sign in to the relay.
#[derive(Debug, Clone, Default)]
pub struct Login {
    pub server: String,
    /// Empty = the administrator.
    pub user: String,
    pub password: Option<String>,
    pub token: Option<String>,
}

impl Login {
    /// From the command line, the environment and the desktop app's saved
    /// settings, in that order.
    pub fn find(args: &crate::util::Args) -> Result<Login> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let saved: crate::config::ViewerConfig =
            crate::config::load_json(&crate::config::viewer_dir().join("viewer.json"));
        let server = args
            .get("server")
            .map(str::to_string)
            .or_else(|| env("FARLINK_SERVER"))
            .unwrap_or_else(|| saved.server_url.clone());
        let server = crate::util::normalize_server_url(&server);
        if server.is_empty() {
            bail!(
                "No server: pass --server https://your-relay (or set FARLINK_SERVER), \
                 or sign in once in the Farlink app"
            );
        }
        let password = env("FARLINK_PASSWORD");
        let explicit_user = args
            .get("user")
            .map(str::to_string)
            .or_else(|| env("FARLINK_USER"));
        let mut token = env("FARLINK_TOKEN");
        let same_server = crate::util::normalize_server_url(&saved.server_url) == server;
        let mut user = explicit_user.clone().unwrap_or_default();
        if password.is_none() && token.is_none() && same_server {
            token = saved.admin_token.clone();
            if explicit_user.is_none() {
                user = saved.user_name.clone();
            }
        }
        if password.is_none() && token.is_none() {
            bail!(
                "Not signed in: set FARLINK_PASSWORD (and --user for an administrator account), \
                 or FARLINK_TOKEN, or sign in to {server} once in the Farlink app"
            );
        }
        Ok(Login {
            server,
            user,
            password,
            token,
        })
    }
}

/// The MCP server's state: the relay sign-in and one session per computer.
pub struct Mcp {
    api: Api,
    login: Login,
    /// Signed in as the administrator (shell, notes).
    admin: bool,
    /// Only look: no input, shell, uploads or new folders.
    read_only: bool,
    /// Not signed in yet: the command line to sign in with on the first
    /// tool call ([`Mcp::later`]). Signing in before answering `initialize`
    /// made a slow relay look like a hung server (Claude Desktop gives up
    /// after 60 s); now a failed sign-in is that tool call's error and the
    /// next call tries again.
    sign_in_later: Option<crate::util::Args>,
    sessions: HashMap<String, SessionHandle>,
    /// When each computer's connection was last used ([`SESSION_IDLE`]).
    last_used: HashMap<String, Instant>,
    /// The shell folder of a computer whose idle connection was closed: the
    /// next `run_command` starts there again.
    shell_dirs: HashMap<String, String>,
    /// Size of the last screenshot per (machine, monitor index): click
    /// coordinates are in its pixels.
    shot_size: HashMap<(String, u8), (u32, u32)>,
    /// Where `stream_test` keeps its results (`stream_test::log_path`; tests
    /// put it elsewhere).
    pub stream_log: PathBuf,
}

impl Mcp {
    /// Sign in and find out who we are.
    pub fn connect(login: Login, read_only: bool) -> Result<Mcp> {
        // The relay refuses a person through MCP with 403 (`server::no_mcp_for_people`).
        let admins_only = |e: anyhow::Error| {
            if e.to_string().contains("403") {
                anyhow::anyhow!("{}", crate::server::MCP_ADMINS_ONLY)
            } else {
                e
            }
        };
        let token = match (&login.password, &login.token) {
            (Some(pw), _) => Api::login(&login.server, &login.user, pw).map_err(admins_only)?,
            (None, Some(t)) => t.clone(),
            (None, None) => bail!("no password or token"),
        };
        let api = Api {
            server: login.server.clone(),
            token,
        };
        let ov = api.overview().map_err(admins_only)?;
        // An older relay doesn't refuse: say no here too.
        if ov.role != "admin" {
            bail!("{}", crate::server::MCP_ADMINS_ONLY);
        }
        let mut mcp = Mcp::new(api, true, read_only);
        mcp.login = login;
        Ok(mcp)
    }

    /// Answers `initialize` and `tools/list` at once; signs in (with `args`,
    /// see [`Login::find`]) on the first tool call.
    pub fn later(args: crate::util::Args, read_only: bool) -> Mcp {
        let mut mcp = Mcp::new(
            Api {
                server: String::new(),
                token: String::new(),
            },
            true,
            read_only,
        );
        mcp.sign_in_later = Some(args);
        mcp
    }

    /// Signs in now if [`Mcp::later`] left it for the first tool call.
    fn signed_in(&mut self) -> Result<()> {
        let Some(args) = &self.sign_in_later else {
            return Ok(());
        };
        let login = Login::find(args)?;
        let fresh =
            Mcp::connect(login, self.read_only).context("Cannot sign in to the Farlink server")?;
        log::info!("farlink MCP server signed in to {}", fresh.api.server);
        self.api = fresh.api;
        self.login = fresh.login;
        self.sign_in_later = None;
        Ok(())
    }

    /// With a sign-in made elsewhere (tests).
    pub fn new(api: Api, admin: bool, read_only: bool) -> Mcp {
        Mcp {
            sign_in_later: None,
            login: Login {
                server: api.server.clone(),
                ..Default::default()
            },
            api,
            admin,
            read_only,
            sessions: HashMap::new(),
            last_used: HashMap::new(),
            shell_dirs: HashMap::new(),
            shot_size: HashMap::new(),
            stream_log: crate::stream_test::log_path(),
        }
    }

    /// One JSON-RPC message (a line from the client) → the line to answer
    /// with (`None` for notifications).
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let reply = match serde_json::from_str::<Value>(line) {
            Err(e) => Some(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
            Ok(Value::Array(batch)) => {
                let out: Vec<Value> = batch.into_iter().filter_map(|m| self.handle(m)).collect();
                (!out.is_empty()).then_some(Value::Array(out))
            }
            Ok(m) => self.handle(m),
        };
        reply.map(|r| r.to_string())
    }

    /// One JSON-RPC message → its answer (`None` for notifications).
    pub fn handle(&mut self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        // Notifications (and answers to requests we never make) need no reply.
        let id = id?;
        let result = match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or("");
                let version = PROTOCOLS
                    .iter()
                    .find(|v| **v == asked)
                    .unwrap_or(PROTOCOLS.last().unwrap());
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "farlink", "title": "Farlink", "version": crate::VERSION },
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": self.tools() }),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or("").to_string();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.call(&name, &args) {
                    Ok(content) => json!({ "content": content, "isError": false }),
                    Err(e) => json!({ "content": [text(&format!("{e:#}"))], "isError": true }),
                }
            }
            "" => return Some(rpc_error(id, -32600, "invalid request")),
            other => return Some(rpc_error(id, -32601, &format!("unknown method {other}"))),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// The tools this sign-in may use.
    pub fn tools(&self) -> Vec<Value> {
        tool_list()
            .into_iter()
            .filter(|t| {
                let name = t["name"].as_str().unwrap_or("");
                (self.admin || !ADMIN_TOOLS.contains(&name))
                    && (!self.read_only || READ_TOOLS.contains(&name))
            })
            .collect()
    }

    /// Run one tool.
    pub fn call(&mut self, name: &str, args: &Value) -> Result<Vec<Value>> {
        if !self.tools().iter().any(|t| t["name"] == name) {
            if name == "run_command" && !self.admin {
                bail!("The remote shell is for the administrator only");
            }
            if ADMIN_TOOLS.contains(&name) && !self.admin {
                bail!("{name} is for the administrator only");
            }
            if self.read_only && tool_list().iter().any(|t| t["name"] == name) {
                bail!("{name} is switched off: this Farlink MCP server runs with --read-only");
            }
            bail!("Unknown tool {name}");
        }
        self.signed_in()?;
        let a = ArgList(args);
        if name == "list_computers" {
            let ov = self.overview()?;
            return Ok(vec![text(&list_computers(&ov, a.opt_str("search")))]);
        }
        if name == "disk_health" {
            let ov = self.overview()?;
            let only = match a.opt_str("computer") {
                Some(c) => Some(find_machine(&ov.machines, c)?.machine.id.clone()),
                None => None,
            };
            return Ok(vec![text(&disk_health(&ov, only.as_deref()))]);
        }
        if name == "ups_status" {
            let ov = self.overview()?;
            let only = match a.opt_str("computer") {
                Some(c) => Some(find_machine(&ov.machines, c)?.machine.id.clone()),
                None => None,
            };
            return Ok(vec![text(&ups_status(&ov, only.as_deref()))]);
        }
        if name == "stream_test_log" {
            return Ok(vec![text(&stream_test_log(
                &self.stream_log,
                a.opt_str("computer"),
                a.num("limit").map_or(20, |v| v.clamp(1.0, 500.0) as usize),
                a.bool("full"),
            ))]);
        }
        if name == "audit_log" || name == "download_audit_logs" {
            let filter = self.audit_filter(&a, name == "audit_log")?;
            return if name == "audit_log" {
                self.audit_log(&a, &filter)
            } else {
                self.download_audit_logs(&a, &filter)
            };
        }
        let machine = self.machine(a.str("computer")?)?;
        if name == "wake_computer" {
            if machine.online {
                return Ok(vec![text(&format!(
                    "{} is already online.",
                    machine.machine.name
                ))]);
            }
            let via = self.api.wake(&machine.machine.id)?;
            return Ok(vec![text(&format!(
                "Wake signal sent via {}. {} should come online within a minute or two \
                 (list_computers shows it); if it does not, Wake-on-LAN is probably off in its BIOS or network card settings.",
                via.join(", "),
                machine.machine.name
            ))]);
        }
        if name == "ups_self_test" {
            return self.ups_self_test(&machine, a.opt_bool("wait").unwrap_or(true));
        }
        if name == "stream_test" {
            return self.stream_test(&machine, &a);
        }
        match name {
            "screenshot" => self.screenshot(&machine, &a),
            "click" | "move_mouse" | "drag" | "scroll" | "type_text" | "press_keys" => {
                let events = self.input_events(&machine, name, &a)?;
                let h = self.session(&machine)?;
                for event in events {
                    h.send(SessionMsg::Input { event });
                }
                // Give the computer a moment to react before the next look.
                std::thread::sleep(Duration::from_millis(150));
                Ok(vec![text(
                    "Done. Take a screenshot to see the result (wait_until_still: true if something is still opening or loading).",
                )])
            }
            "run_command" => self.run_command(&machine, &a),
            "list_files" => self.list_files(&machine, a.opt_str("path").unwrap_or("")),
            "read_file" => self.read_file(&machine, &a),
            "download_file" => self.download_file(&machine, &a),
            "upload_file" => self.upload_file(&machine, &a),
            "write_file" => self.write_file(&machine, &a),
            "make_folder" => self.make_folder(&machine, a.str("path")?),
            _ => bail!("Unknown tool {name}"),
        }
    }

    /// The relay's overview (signs in again with the password if the
    /// sign-in ran out).
    fn overview(&mut self) -> Result<Overview> {
        match self.api.overview() {
            Ok(ov) => Ok(ov),
            Err(e) => match &self.login.password {
                Some(pw) if e.to_string().contains("signed out") => {
                    self.api.token = Api::login(&self.login.server, &self.login.user, pw)?;
                    self.sessions.clear();
                    self.api.overview()
                }
                _ => Err(e),
            },
        }
    }

    /// Start the UPS self-test, then (with `wait`) follow the readings until
    /// the result is in, at most [`UPS_TEST_WAIT`].
    fn ups_self_test(&mut self, machine: &MachineView, wait: bool) -> Result<Vec<Value>> {
        let name = machine.machine.name.clone();
        if machine.ups.is_none() {
            bail!("{name} reports no UPS connected over USB");
        }
        let started = self.overview()?.now;
        self.api.ups_test(&machine.machine.id)?;
        if !wait {
            return Ok(vec![text(&format!(
                "UPS self-test started on {name}. The result shows in ups_status within a minute."
            ))]);
        }
        let until = Instant::now() + UPS_TEST_WAIT;
        loop {
            std::thread::sleep(UPS_TEST_LOOK);
            let ov = self.overview()?;
            let done = ov
                .machines
                .iter()
                .find(|m| m.machine.id == machine.machine.id)
                .and_then(|m| m.ups.as_ref())
                .filter(|r| {
                    r.units.iter().any(|u| {
                        u.test_at.is_some_and(|t| t >= started)
                            && u.ups.test != Some(crate::ups::TestResult::InProgress)
                    })
                })
                .is_some();
            if done {
                return Ok(vec![text(&format!(
                    "UPS self-test of {name} finished.\n{}",
                    ups_status(&ov, Some(&machine.machine.id))
                ))]);
            }
            if Instant::now() >= until {
                return Ok(vec![text(&format!(
                    "UPS self-test started on {name}, but no result came within {} s (some UPSes only report it later). Look again with ups_status.\n{}",
                    UPS_TEST_WAIT.as_secs(),
                    ups_status(&ov, Some(&machine.machine.id))
                ))]);
            }
        }
    }

    /// Measure the picture of a computer with given settings (`crate::stream_test`).
    fn stream_test(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        if !m.online {
            bail!("{} is offline right now", m.machine.name);
        }
        let quality = stream_quality(a)?;
        let monitors: Option<Vec<u8>> = match a.0.get("screens").and_then(Value::as_array) {
            Some(list) => Some(
                list.iter()
                    .filter_map(Value::as_u64)
                    .filter(|n| *n >= 1)
                    .map(|n| (n - 1) as u8)
                    .collect(),
            ),
            None => None,
        };
        let main = monitor(m, a)?.index;
        let ping_screen = monitors
            .as_ref()
            .and_then(|w| (!w.contains(&main)).then(|| w.first().copied()).flatten())
            .unwrap_or(main);
        let opts = crate::stream_test::Options {
            quality,
            secs: a.num("seconds").unwrap_or(12.0).clamp(3.0, 120.0) as f32,
            monitors,
            ping: a.opt_bool("latency_probe").unwrap_or(true).then(|| {
                (
                    ping_screen,
                    a.num("ping_x").unwrap_or(0.9).clamp(0.0, 1.0) as f32,
                    a.num("ping_y").unwrap_or(0.85).clamp(0.0, 1.0) as f32,
                )
            }),
            refresh: a.opt_bool("full_screen_probe").unwrap_or(true),
            sharpness: a.opt_bool("sharpness").unwrap_or(true),
            relay_only: a.bool("relay_only"),
        };
        let target = Target::Admin {
            server: self.api.server.clone(),
            token: self.api.token.clone(),
            machine_id: m.machine.id.clone(),
            view_only: opts.ping.is_none(),
            mcp: true,
        };
        let api = &self.api;
        let id = m.machine.id.clone();
        let shot = move |i: u8| api.screenshot(&id, i);
        let mut report = crate::stream_test::run(target, &opts, Some(&shot))
            .with_context(|| format!("Stream test of {} failed", m.machine.name))?;
        report.computer = m.machine.name.clone();
        report.machine_id = m.machine.id.clone();
        if let Some(note) = a.opt_str("note") {
            report.note = note.chars().take(200).collect();
        }
        let saved = match crate::stream_test::save(&self.stream_log, &report) {
            Ok(p) => format!("Saved to {}", p.display()),
            Err(e) => format!("Not saved: {e:#}"),
        };
        Ok(vec![text(&format!(
            "{}
{saved}

Full report (JSON):
{}",
            crate::stream_test::describe(&report),
            serde_json::to_string(&report)?
        ))])
    }

    fn machine(&mut self, query: &str) -> Result<MachineView> {
        let ov = self.overview()?;
        find_machine(&ov.machines, query).cloned()
    }

    /// Close the connections unused for `idle` (tool calls run one at a
    /// time, so none of them is in the middle of something). Returns how many.
    pub fn close_idle(&mut self, idle: Duration) -> usize {
        let old: Vec<String> = self
            .sessions
            .keys()
            .filter(|id| self.last_used.get(*id).is_none_or(|t| t.elapsed() >= idle))
            .cloned()
            .collect();
        for id in &old {
            if let Some(h) = self.sessions.remove(id)
                && let Some(dir) = h.shared.lock().unwrap().shell.cwd.clone()
            {
                self.shell_dirs.insert(id.clone(), dir);
            }
            self.last_used.remove(id);
            // Dropping the handle ends its connection.
        }
        if !old.is_empty() {
            log::info!("closed {} idle connection(s)", old.len());
        }
        old.len()
    }

    /// Open connections now (tests).
    pub fn open_sessions(&self) -> usize {
        self.sessions.len()
    }

    /// This computer's session, opened (and waited for) when needed.
    fn session(&mut self, m: &MachineView) -> Result<&SessionHandle> {
        let id = &m.machine.id;
        self.last_used.insert(id.clone(), Instant::now());
        if self.sessions.get(id).is_some_and(|h| h.is_closed()) {
            self.sessions.remove(id);
        }
        if !self.sessions.contains_key(id) {
            if !m.online {
                bail!("{} is offline right now", m.machine.name);
            }
            let target = Target::Admin {
                server: self.api.server.clone(),
                token: self.api.token.clone(),
                machine_id: id.clone(),
                view_only: false,
                mcp: true,
            };
            let h = SessionHandle::start(target, Default::default(), false, Arc::new(|| {}));
            wait(&h, CONNECT_WAIT, "connecting", |s| {
                (s.state == ConnState::Live).then_some(())
            })
            .with_context(|| format!("Cannot connect to {}", m.machine.name))?;
            // Nothing to capture: screenshots come from the helper on their own.
            h.send(SessionMsg::Watch { monitors: vec![] });
            self.sessions.insert(id.clone(), h);
        }
        Ok(&self.sessions[id])
    }

    fn screenshot(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        let mon = monitor(m, a)?;
        if !m.online {
            bail!("{} is offline right now", m.machine.name);
        }
        let max = a
            .num("max_size")
            .map(|v| v as u32)
            .unwrap_or(SHOT_SIZE)
            .clamp(256, 4096);
        let (frame, waited) = if a.bool("wait_until_still") {
            let (f, s) = wait_until_still(
                || self.api.screenshot(&m.machine.id, mon.index),
                STILL_GAP,
                STILL_LIMIT,
            )?;
            (f, Some(s))
        } else {
            (self.api.screenshot(&m.machine.id, mon.index)?, None)
        };
        let (w, h, jpeg) = crate::codec::thumbnail_jpeg(&frame, max, 85)?;
        self.shot_size
            .insert((m.machine.id.clone(), mon.index), (w, h));
        let screens = m.machine.monitors.len();
        let mut about = format!(
            "{}, screen {} of {screens} ({}×{}), picture {w}×{h}. Click coordinates are pixels of this picture.",
            m.machine.name,
            mon.index + 1,
            frame.width,
            frame.height,
        );
        match waited {
            Some(Still::Stopped(t)) => {
                about += &format!(
                    " The screen stopped changing after {:.1} s.",
                    t.as_secs_f32()
                )
            }
            Some(Still::KeptChanging(t)) => {
                about += &format!(
                    " The screen kept changing for {:.0} s; this is the latest picture.",
                    t.as_secs_f32()
                )
            }
            None => {}
        }
        Ok(vec![
            json!({ "type": "image", "data": crate::util::base64_encode(&jpeg), "mimeType": "image/jpeg" }),
            text(&about),
        ])
    }

    /// The input a mouse / keyboard tool stands for.
    fn input_events(&self, m: &MachineView, tool: &str, a: &ArgList) -> Result<Vec<InputEvent>> {
        let point = |xk: &str, yk: &str| -> Result<(u8, f32, f32)> {
            let mon = monitor(m, a)?;
            let size = self
                .shot_size
                .get(&(m.machine.id.clone(), mon.index))
                .copied()
                .unwrap_or_else(|| scaled_size(mon.width, mon.height, SHOT_SIZE));
            let x = a.num(xk).with_context(|| format!("{xk} is missing"))?;
            let y = a.num(yk).with_context(|| format!("{yk} is missing"))?;
            let (fx, fy) = to_fraction(x, y, size);
            Ok((mon.index, fx, fy))
        };
        let mut ev = Vec::new();
        match tool {
            "click" => {
                let (mon, x, y) = point("x", "y")?;
                let button = match a.opt_str("button").unwrap_or("left") {
                    "left" => MouseButton::Left,
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    other => bail!("button must be left, right or middle, not {other}"),
                };
                ev.push(InputEvent::MouseMove { mon, x, y });
                let times = if a.bool("double") { 2 } else { 1 };
                for _ in 0..times {
                    for down in [true, false] {
                        ev.push(InputEvent::MouseButton {
                            mon,
                            x,
                            y,
                            button,
                            down,
                        });
                    }
                }
            }
            "move_mouse" => {
                let (mon, x, y) = point("x", "y")?;
                ev.push(InputEvent::MouseMove { mon, x, y });
            }
            "drag" => {
                let (mon, x0, y0) = point("from_x", "from_y")?;
                let (_, x1, y1) = point("to_x", "to_y")?;
                let button = MouseButton::Left;
                ev.push(InputEvent::MouseMove { mon, x: x0, y: y0 });
                ev.push(InputEvent::MouseButton {
                    mon,
                    x: x0,
                    y: y0,
                    button,
                    down: true,
                });
                for i in 1..=10 {
                    let t = i as f32 / 10.0;
                    ev.push(InputEvent::MouseMove {
                        mon,
                        x: x0 + (x1 - x0) * t,
                        y: y0 + (y1 - y0) * t,
                    });
                }
                ev.push(InputEvent::MouseButton {
                    mon,
                    x: x1,
                    y: y1,
                    button,
                    down: false,
                });
            }
            "scroll" => {
                if a.num("x").is_some() || a.num("y").is_some() {
                    let (mon, x, y) = point("x", "y")?;
                    ev.push(InputEvent::MouseMove { mon, x, y });
                }
                let amount = a
                    .num("amount")
                    .context("amount is missing")?
                    .clamp(-50.0, 50.0) as f32;
                ev.push(InputEvent::Scroll {
                    dx: 0.0,
                    dy: amount,
                });
            }
            "type_text" => {
                let t = a.str("text")?;
                for (i, line) in t.split('\n').enumerate() {
                    if i > 0 {
                        ev.extend(press(&["Enter".to_string()]));
                    }
                    let line = line.trim_end_matches('\r');
                    if !line.is_empty() {
                        ev.push(InputEvent::Text {
                            text: line.to_string(),
                        });
                    }
                }
            }
            "press_keys" => {
                for combo in a.str("keys")?.split_whitespace() {
                    let names = key_combo(combo)?;
                    if is_ctrl_alt_del(&names) {
                        ev.push(InputEvent::CtrlAltDel);
                    } else {
                        ev.extend(press(&names));
                    }
                }
                if ev.is_empty() {
                    bail!("keys is empty");
                }
            }
            _ => unreachable!(),
        }
        Ok(ev)
    }

    fn run_command(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        let command = a.str("command")?.to_string();
        if command.trim().is_empty() {
            bail!("command is empty");
        }
        let timeout = a
            .num("timeout_secs")
            .map(|v| v as u64)
            .unwrap_or(DEFAULT_TIMEOUT)
            .clamp(1, MAX_TIMEOUT);
        let stdin = a.opt_str("stdin").map(str::to_string);
        let powershell = a.opt_bool("powershell").unwrap_or(true);
        let name = m.machine.name.clone();
        let remembered = self.shell_dirs.remove(&m.machine.id);
        let h = self.session(m)?;
        // The first time: ask where the shell is (tells Windows apart too).
        if h.shared.lock().unwrap().shell.cwd.is_none() {
            h.shell_hello();
            wait(h, 15.0, "the remote shell", |s| {
                s.shell.cwd.is_some().then_some(())
            })
            .context("The remote shell did not answer (is the host older than this app?)")?;
            // A connection closed while idle: back to the folder it was in.
            if let Some(dir) = remembered {
                go_back_to(h, &dir);
            }
        }
        {
            let mut s = h.shared.lock().unwrap();
            if s.shell.running.is_some() {
                bail!("A command is still running on {name}");
            }
            s.shell.clear();
            s.shell.done = None;
            s.shell.powershell = powershell;
        }
        h.shell_run(&command);
        let req = h
            .shared
            .lock()
            .unwrap()
            .shell
            .running
            .context("the command did not start")?;
        if let Some(t) = &stdin
            && !t.is_empty()
        {
            h.shell_input(t);
        }
        h.shell_input(""); // nobody types: end of its input
        let finished = |s: &mut SessionShared| s.shell.done.clone().filter(|d| d.0 == req);
        let mut stopped = false;
        let done = match wait(h, timeout as f32, "command", finished) {
            Ok(d) => Some(d),
            Err(_) if !h.is_closed() => {
                stopped = true;
                h.shell_stop();
                wait(h, 10.0, "stopping", finished).ok()
            }
            Err(e) => return Err(e),
        };
        let (output, cwd) = {
            let s = h.shared.lock().unwrap();
            let out: String = s
                .shell
                .parts
                .iter()
                .filter(|(k, _)| matches!(k, ShellText::Out | ShellText::Err))
                .map(|(_, t)| t.as_str())
                .collect();
            (out, s.shell.cwd.clone().unwrap_or_default())
        };
        if done.is_none() {
            // It never ended: a fresh connection next time.
            self.sessions.remove(&m.machine.id);
        }
        let mut out = keep_end(&output, MAX_OUTPUT);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if stopped {
            out.push_str(&format!("[stopped after {timeout} s]\n"));
        }
        match done {
            Some((_, _, Some(e))) => out.push_str(&format!("[{e}]\n")),
            Some((_, Some(code), None)) => out.push_str(&format!("[exit code {code}]\n")),
            _ => {}
        }
        out.push_str(&format!("[folder: {cwd}]"));
        Ok(vec![text(&out)])
    }

    fn listing(&mut self, m: &MachineView, path: &str) -> Result<crate::net::RemoteDir> {
        let h = self.session(m)?;
        h.list_remote(path);
        let dir = wait(h, 30.0, "folder listing", |s| {
            (!s.remote_dir.loading).then(|| s.remote_dir.clone())
        })?;
        if let Some(e) = &dir.error {
            bail!("{path}: {e}");
        }
        Ok(dir)
    }

    fn list_files(&mut self, m: &MachineView, path: &str) -> Result<Vec<Value>> {
        let dir = self.listing(m, path)?;
        Ok(vec![text(&format_listing(&dir))])
    }

    /// Size of a remote file (from its folder's listing).
    fn remote_file(&mut self, m: &MachineView, path: &str) -> Result<FsEntry> {
        let (parent, name) =
            split_path(path).with_context(|| format!("{path} is not a file path"))?;
        let dir = self.listing(m, &parent)?;
        let e = dir
            .entries
            .into_iter()
            .find(|e| e.name == name)
            .with_context(|| format!("{path} does not exist"))?;
        if e.is_dir {
            bail!("{path} is a folder (use list_files)");
        }
        Ok(e)
    }

    /// Copy a remote file into `local_dir`; returns where it went.
    fn fetch(&mut self, m: &MachineView, entry: &FsEntry, local_dir: PathBuf) -> Result<PathBuf> {
        let h = self.session(m)?;
        let req = h.download(entry, local_dir);
        wait_transfer(h, req)
    }

    fn read_file(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        let path = a.str("path")?;
        let entry = self.remote_file(m, path)?;
        if entry.size > MAX_READ {
            bail!(
                "{path} is {} bytes, more than read_file returns ({MAX_READ}); use download_file",
                entry.size
            );
        }
        let dir = crate::util::unique_temp_dir("farlink-mcp-read");
        let got = self
            .fetch(m, &entry, dir.clone())
            .and_then(|p| Ok(std::fs::read(p)?));
        let _ = std::fs::remove_dir_all(&dir);
        let data = got?;
        match String::from_utf8(data) {
            Ok(t) => Ok(vec![text(&t)]),
            Err(e) => bail!(
                "{path} is not text ({} bytes); use download_file",
                e.into_bytes().len()
            ),
        }
    }

    fn download_file(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        let path = a.str("path")?;
        let local_dir = match a.opt_str("local_folder") {
            Some(d) => PathBuf::from(d),
            None => dirs::download_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_else(std::env::temp_dir),
        };
        let entry = self.remote_file(m, path)?;
        if !local_dir.is_dir() {
            std::fs::create_dir_all(&local_dir).with_context(|| {
                format!(
                    "Cannot make the folder {} on this computer",
                    local_dir.display()
                )
            })?;
        }
        let local = self.fetch(m, &entry, local_dir)?;
        Ok(vec![text(&format!(
            "Saved {path} ({} bytes) as {}",
            entry.size,
            local.display()
        ))])
    }

    /// The days (and for `audit_log` the computer and text) a call names.
    fn audit_filter(&mut self, a: &ArgList, with_computer: bool) -> Result<crate::audit::Filter> {
        let now = crate::util::now_secs();
        let day = |k: &str| -> Result<Option<String>> {
            let Some(d) = a.opt_str(k).map(str::trim).filter(|d| !d.is_empty()) else {
                return Ok(None);
            };
            let d = match d {
                "today" => crate::audit::day_of(now),
                "yesterday" => crate::audit::day_of(now.saturating_sub(86_400)),
                d if crate::audit::valid_day(d) => d.to_string(),
                d => bail!("{k}: {d:?} is not a day like 2026-11-30 (or today / yesterday)"),
            };
            Ok(Some(d))
        };
        let mut from = day("from")?;
        let to = day("to")?;
        if from.is_none()
            && let Some(n) = a.num("last_days").filter(|n| *n >= 1.0)
        {
            from = Some(crate::audit::day_of(
                now.saturating_sub((n as u64 - 1) * 86_400),
            ));
        }
        let machine = match a
            .opt_str("computer")
            .filter(|c| with_computer && !c.trim().is_empty())
        {
            // A removed computer is still in old lines: its id works too.
            Some(c) => Some(match self.machine(c) {
                Ok(m) => m.machine.id,
                Err(_) if c.chars().all(|ch| ch.is_ascii_alphanumeric()) => c.to_string(),
                Err(e) => return Err(e),
            }),
            None => None,
        };
        Ok(crate::audit::Filter {
            machine,
            from,
            to,
            text: a
                .opt_str("search")
                .map(str::to_string)
                .filter(|t| !t.is_empty()),
        })
    }

    fn audit_log(&mut self, a: &ArgList, filter: &crate::audit::Filter) -> Result<Vec<Value>> {
        let limit = a.num("limit").map_or(200, |n| n as usize).clamp(1, 2000);
        let (lines, more) = self.api.audit(filter, limit)?;
        if lines.is_empty() {
            return Ok(vec![text("No matching lines in the audit log.")]);
        }
        let mut out = format!(
            "{} line{} of the audit log, oldest first (JSON per line, times in UTC):\n",
            lines.len(),
            if lines.len() == 1 { "" } else { "s" }
        );
        for l in &lines {
            out.push_str(l);
            out.push('\n');
        }
        if more {
            out.push_str(
                "(Older matching lines were left out: narrow it with computer/from/to/search, raise limit (max 2000), or use download_audit_logs and grep the files.)\n",
            );
        }
        Ok(vec![text(&out)])
    }

    fn download_audit_logs(
        &mut self,
        a: &ArgList,
        filter: &crate::audit::Filter,
    ) -> Result<Vec<Value>> {
        let dir = match a.opt_str("local_folder").filter(|d| !d.trim().is_empty()) {
            Some(d) => PathBuf::from(d),
            None => dirs::download_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_else(std::env::temp_dir)
                .join("farlink-audit"),
        };
        let files: Vec<crate::audit::FileInfo> = self
            .api
            .audit_files()?
            .into_iter()
            .filter(|f| crate::audit::valid_file_name(&f.name))
            .filter(|f| filter.from.as_deref().is_none_or(|d| f.day.as_str() >= d))
            .filter(|f| filter.to.as_deref().is_none_or(|d| f.day.as_str() <= d))
            .collect();
        if files.is_empty() {
            return Ok(vec![text("The audit log has no files for those days.")]);
        }
        std::fs::create_dir_all(&dir).with_context(|| {
            format!("Cannot make the folder {} on this computer", dir.display())
        })?;
        let mut saved = Vec::new();
        for f in &files {
            let data = self.api.audit_file(&f.name)?;
            let path = dir.join(&f.name);
            std::fs::write(&path, &data)
                .with_context(|| format!("Cannot write {}", path.display()))?;
            // A day finished on the relay since an earlier download: the
            // open file it was is now the .gz, so drop the stale copy.
            if let Some(stem) = f.name.strip_suffix(".gz") {
                let _ = std::fs::remove_file(dir.join(stem));
            }
            saved.push(format!("{} ({} bytes)", f.name, data.len()));
        }
        Ok(vec![text(&format!(
            "Saved {} file{} in {} (files of the same name there were replaced with the newer copy):\n{}\n\n\
             One JSON object per line, UTC times; .jsonl.gz = finished days. Search them all with e.g.\n  \
             cd {:?} && zgrep -h '\"event\":\"command\"' *.jsonl* | jq -c '{{ts, computer, user, command}}'\n\
             (zgrep and zcat read the plain .jsonl too).",
            saved.len(),
            if saved.len() == 1 { "" } else { "s" },
            dir.display(),
            saved.join("\n"),
            dir.display(),
        ))])
    }

    /// Copy a local file into a remote folder; returns its remote path.
    fn send_file(&mut self, m: &MachineView, local: PathBuf, folder: &str) -> Result<String> {
        if !local.is_file() {
            bail!("{} is not a file on this computer", local.display());
        }
        let h = self.session(m)?;
        let req = h.upload(local, folder.to_string());
        wait_transfer(h, req)?;
        let s = h.shared.lock().unwrap();
        Ok(s.transfers
            .iter()
            .find(|t| t.req == req)
            .and_then(|t| t.remote.clone())
            .unwrap_or_default())
    }

    fn upload_file(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        let local = PathBuf::from(a.str("local_path")?);
        let remote = self.send_file(m, local.clone(), a.str("folder")?)?;
        let size = std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
        Ok(vec![text(&format!(
            "Uploaded {} ({size} bytes, all written there) as {remote}",
            local.display()
        ))])
    }

    fn write_file(&mut self, m: &MachineView, a: &ArgList) -> Result<Vec<Value>> {
        let name = a.str("name")?;
        let safe = crate::files::safe_name(name)
            .with_context(|| format!("{name:?} is not a usable file name"))?;
        let dir = crate::util::unique_temp_dir("farlink-mcp-write");
        let local = dir.join(&safe);
        let res = std::fs::write(&local, a.str("content")?)
            .map_err(anyhow::Error::from)
            .and_then(|_| self.send_file(m, local, a.str("folder")?));
        let _ = std::fs::remove_dir_all(&dir);
        let remote = res?;
        let note = if !remote.ends_with(&safe) {
            " (a file with that name was there already)"
        } else {
            ""
        };
        Ok(vec![text(&format!("Wrote {remote}{note}"))])
    }

    fn make_folder(&mut self, m: &MachineView, path: &str) -> Result<Vec<Value>> {
        let h = self.session(m)?;
        let req = h.mkdir_remote(path);
        let (_, error) = wait(h, 30.0, "new folder", |s| {
            s.fs_done.clone().filter(|d| d.0 == req)
        })?;
        match error {
            Some(e) => bail!("{path}: {e}"),
            None => Ok(vec![text(&format!("Made {path}"))]),
        }
    }
}

/// Read requests from stdin and answer on stdout until stdin ends.
pub fn run(args: &crate::util::Args) -> Result<()> {
    crate::net::set_client_name("mcp");
    // Answer the assistant at once; sign in on the first tool call.
    let mut mcp = Mcp::later(args.clone(), args.has("read-only"));
    // Lines come from their own thread, so idle connections are closed
    // while the assistant does something else.
    let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut stdout = std::io::stdout().lock();
    loop {
        mcp.close_idle(SESSION_IDLE);
        let line = match rx.recv_timeout(IDLE_CHECK) {
            Ok(line) => line?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = mcp.handle_line(&line) {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// `cd` to `dir` in a fresh shell (PowerShell on Windows); a folder that is
/// gone just leaves the shell where it started.
fn go_back_to(h: &SessionHandle, dir: &str) {
    let windows = {
        let mut s = h.shared.lock().unwrap();
        if s.shell.cwd.as_deref() == Some(dir) {
            return;
        }
        s.shell.powershell = true;
        s.shell.windows()
    };
    h.shell_run(&cd_command(dir, windows));
    let Some(req) = h.shared.lock().unwrap().shell.running else {
        return;
    };
    let _ = wait(h, 15.0, "folder", |s| {
        s.shell.done.clone().filter(|d| d.0 == req)
    });
}

/// The command that changes to `dir`: PowerShell on Windows, sh elsewhere.
fn cd_command(dir: &str, windows: bool) -> String {
    if windows {
        format!("Set-Location -LiteralPath '{}'", dir.replace('\'', "''"))
    } else {
        format!("cd -- '{}'", dir.replace('\'', "'\\''"))
    }
}

// ------------------------------------------------------------------ tools

const INSTRUCTIONS: &str = "Farlink reaches the user's own computers through their Farlink relay. \
Start with list_computers; every other tool takes `computer` (its name, hostname or id). \
To work with a screen: screenshot, then click / type_text / press_keys using pixel coordinates \
of that screenshot, then screenshot again to check. Prefer run_command (administrator only) and \
the file tools over clicking when a task can be done without the screen. These are real computers, \
possibly with someone working on them: ask before anything destructive.";

/// Longest `ups_self_test` waits for the result, and how often it looks.
const UPS_TEST_WAIT: Duration = Duration::from_secs(90);
const UPS_TEST_LOOK: Duration = Duration::from_millis(1500);

/// Tools that only look (all that `--read-only` leaves).
const READ_TOOLS: &[&str] = &[
    "list_computers",
    "disk_health",
    "screenshot",
    "list_files",
    "read_file",
    "download_file",
    "ups_status",
    "audit_log",
    "download_audit_logs",
    "stream_test_log",
];

/// Tools only the administrator gets (not even listed for people).
const ADMIN_TOOLS: &[&str] = &[
    "run_command",
    "stream_test",
    "stream_test_log",
    "audit_log",
    "download_audit_logs",
    "ups_status",
    "ups_self_test",
];

fn tool_list() -> Vec<Value> {
    let computer = json!({ "type": "string", "description": "Computer name, hostname or id (from list_computers)" });
    let screen = json!({ "type": "integer", "minimum": 1, "description": "Screen number, 1 = first (default: the main screen)" });
    let coord = |what: &str| json!({ "type": "number", "description": format!("{what} in pixels of the last screenshot of this screen") });
    let tool = |name: &str,
                title: &str,
                description: &str,
                props: Value,
                required: &[&str],
                read_only: bool| {
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": { "type": "object", "properties": props, "required": required },
            "annotations": { "readOnlyHint": read_only, "openWorldHint": true },
        })
    };
    vec![
        tool(
            "list_computers",
            "List computers",
            "The computers on this Farlink relay: name, online or not, operating system, who is signed in, network addresses, screens, load and the administrator's tags.",
            json!({ "search": { "type": "string", "description": "Only computers whose name, hostname, OS, user, address or tag contains this" } }),
            &[],
            true,
        ),
        tool(
            "disk_health",
            "Disk health",
            "Health of the physical disks of one computer, or of every computer (worst first): verdict (healthy / watch / replace soon / not known) with the reasons, \
             SSD wear (% of rated life used), temperature, hours in use, errors the disk could not correct, and which drive letters are on it. \
             From the host's last check (Windows computers, every 6 hours; kept while a computer is offline). \
             Use it to find disks that are wearing out or failing before they die.",
            json!({ "computer": { "type": "string", "description": "Only this computer (name, hostname or id); leave out for all" } }),
            &[],
            true,
        ),
        tool(
            "screenshot",
            "Take a screenshot",
            "A picture of one screen of a computer, as it is right now. Coordinates for click, move_mouse, drag and scroll are pixels of the last screenshot of that screen.",
            json!({
                "computer": computer, "screen": screen,
                "max_size": { "type": "integer", "minimum": 256, "maximum": 4096, "description": format!("Longest side of the picture (default {SHOT_SIZE})") },
                "wait_until_still": { "type": "boolean", "description": format!("Wait (up to {} s) until the screen stops changing, e.g. after a click opened a window or a page is loading. A blinking cursor or a small spinner does not count as a change", STILL_LIMIT.as_secs()) },
            }),
            &["computer"],
            true,
        ),
        tool(
            "click",
            "Click",
            "Move the mouse to a point and click.",
            json!({
                "computer": computer, "screen": screen, "x": coord("x"), "y": coord("y"),
                "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "default left" },
                "double": { "type": "boolean", "description": "Double-click" },
            }),
            &["computer", "x", "y"],
            false,
        ),
        tool(
            "move_mouse",
            "Move the mouse",
            "Move the mouse pointer (hover) without clicking.",
            json!({ "computer": computer, "screen": screen, "x": coord("x"), "y": coord("y") }),
            &["computer", "x", "y"],
            false,
        ),
        tool(
            "drag",
            "Drag",
            "Press the left button at one point, move to another and let go.",
            json!({
                "computer": computer, "screen": screen,
                "from_x": coord("Start x"), "from_y": coord("Start y"), "to_x": coord("End x"), "to_y": coord("End y"),
            }),
            &["computer", "from_x", "from_y", "to_x", "to_y"],
            false,
        ),
        tool(
            "scroll",
            "Scroll",
            "Turn the mouse wheel, optionally over a point first.",
            json!({
                "computer": computer, "screen": screen, "x": coord("x"), "y": coord("y"),
                "amount": { "type": "number", "description": "Wheel steps: positive scrolls up, negative down" },
            }),
            &["computer", "amount"],
            false,
        ),
        tool(
            "type_text",
            "Type text",
            "Type text where the keyboard focus is (any language; a newline presses Enter).",
            json!({ "computer": computer, "text": { "type": "string" } }),
            &["computer", "text"],
            false,
        ),
        tool(
            "press_keys",
            "Press keys",
            "Press keys or shortcuts, one after another, separated by spaces: \"ctrl+c\", \"alt+tab\", \"enter\", \"ctrl+shift+escape\", \"win+r\", \"f5 tab tab enter\". Ctrl+Alt+Delete works too.",
            json!({ "computer": computer, "keys": { "type": "string" } }),
            &["computer", "keys"],
            false,
        ),
        tool(
            "run_command",
            "Run a shell command",
            "Run a command on the computer (bash on Linux, PowerShell or cmd on Windows; as the Farlink host's user: SYSTEM on Windows) and get its output and exit code. No terminal: interactive full-screen programs don't work. The shell's folder is kept between calls (`cd` changes it). Administrator only.",
            json!({
                "computer": computer,
                "command": { "type": "string" },
                "stdin": { "type": "string", "description": "Text for the command's standard input" },
                "timeout_secs": { "type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT, "description": format!("Stop the command after this long (default {DEFAULT_TIMEOUT})") },
                "powershell": { "type": "boolean", "description": "Windows: PowerShell (default) or cmd (false)" },
            }),
            &["computer", "command"],
            false,
        ),
        tool(
            "list_files",
            "List a folder",
            "The files and folders in a folder of the computer. Without a path: the starting places (home folder, drives).",
            json!({ "computer": computer, "path": { "type": "string", "description": "Folder on the computer" } }),
            &["computer"],
            true,
        ),
        tool(
            "read_file",
            "Read a text file",
            "The contents of a text file on the computer (up to 2 MB).",
            json!({ "computer": computer, "path": { "type": "string", "description": "File on the computer" } }),
            &["computer", "path"],
            true,
        ),
        tool(
            "download_file",
            "Download a file",
            "Copy a file from the computer to this computer (where the MCP server runs). Never overwrites: a copy gets \"(2)\" added.",
            json!({
                "computer": computer,
                "path": { "type": "string", "description": "File on the remote computer" },
                "local_folder": { "type": "string", "description": "Folder here, made if missing (default: Downloads)" },
            }),
            &["computer", "path"],
            true,
        ),
        tool(
            "upload_file",
            "Upload a file",
            "Copy a file from this computer (where the MCP server runs) into a folder of the remote computer. Never overwrites: a copy gets \"(2)\" added.",
            json!({
                "computer": computer,
                "local_path": { "type": "string", "description": "File here" },
                "folder": { "type": "string", "description": "Folder on the remote computer" },
            }),
            &["computer", "local_path", "folder"],
            false,
        ),
        tool(
            "write_file",
            "Write a new text file",
            "Make a new text file in a folder of the computer. Never overwrites: if the name is taken, the new file gets \"(2)\" added (to replace a file, use run_command).",
            json!({
                "computer": computer,
                "folder": { "type": "string", "description": "Folder on the computer" },
                "name": { "type": "string", "description": "File name" },
                "content": { "type": "string" },
            }),
            &["computer", "folder", "name", "content"],
            false,
        ),
        tool(
            "wake_computer",
            "Wake up a computer",
            "Wake a sleeping or switched-off computer with Wake-on-LAN, sent by another Farlink computer that is on in the same network. Works only when Wake-on-LAN is enabled on that computer and its Farlink host was online at least once since being updated.",
            json!({ "computer": computer }),
            &["computer"],
            false,
        ),
        tool(
            "ups_status",
            "UPS battery health",
            "The UPS (battery backup) connected over USB to one computer or to all, worst first: battery health verdict and why (the UPS asks for a new battery, failed self-test, runtime at full charge falling, age), charge, runtime, load, whether it runs on battery now (power cut), power cuts of the last 30 days, and the last self-test result.",
            json!({ "computer": { "type": "string", "description": "Only this computer (default: every computer with a UPS)" } }),
            &[],
            true,
        ),
        tool(
            "ups_self_test",
            "Run a UPS self-test",
            "Start the quick self-test of the UPS connected to a computer and (by default) wait up to 90 s for the result. The UPS runs the computer on its battery for about 10 seconds: \
             a worn-out battery may not hold that long and the computer could switch off, losing unsaved work. Ask the user before running it on a computer someone works at. \
             Refused during a power cut, while a test is running or when the battery is low.",
            json!({
                "computer": computer,
                "wait": { "type": "boolean", "description": "Wait for the result (default true)" },
            }),
            &["computer"],
            false,
        ),
        tool(
            "audit_log",
            "Read the audit log",
            "Who connected to which computer and what they did, as recorded by the Farlink relay (administrator only). One JSON object per line, oldest first, times in UTC. \
             Fields: ts, event, machine (id), computer (name then), session (grep it for a whole connection), role (admin / person / link), user, client (app / browser / mcp = an AI assistant), ip, plus details. \
             Events: connect / connect_failed / disconnect (secs, reason) / mode (view or control) / path (direct = peer-to-peer, or relay); what was done in a session: \
             command (command, shell, cwd) and command_done (code, secs), upload / download / mkdir (path, size, error), clipboard_in / clipboard_out (chars only), ctrl_alt_del, \
             input (key presses, clicks, typed characters and wheel steps per minute; never what was typed), \
             stream (how the picture went, every 5 minutes and at the end: secs, pictures, kb, direct_pct + lan (direct inside one local network) + relay_why (why pictures went through the relay instead), video_kb / jpeg_kb / png_kb, rtt_ms / rtt_p95_ms = picture sent → acked, capture_ms / encode_ms per picture on the host, pace_fps, settings: use it to diagnose a slow session); and sign_in, sign_in_failed, screenshot, wake, update, update_all, rename, notes, tags, \
             link_created, link_withdrawn, end_session, remove_computer, locate. For long periods use download_audit_logs and grep the files.",
            json!({
                "computer": { "type": "string", "description": "Only this computer (name, hostname or id; ids of removed computers work too)" },
                "from": { "type": "string", "description": "First day, 2026-11-30 (UTC), or today / yesterday" },
                "to": { "type": "string", "description": "Last day, included" },
                "last_days": { "type": "integer", "minimum": 1, "description": "Instead of from: this many days up to today" },
                "search": { "type": "string", "description": "Only lines containing this text (any case): a user, an IP, a session id, a command, a file name…" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Most lines (the newest are kept; default 200)" },
            }),
            &[],
            true,
        ),
        tool(
            "download_audit_logs",
            "Download the audit log files",
            "Save the relay's audit log files (one per UTC day: YYYY-MM-DD.jsonl, finished days compressed as .jsonl.gz) in a folder on this computer, to search them with zgrep, jq or other tools (administrator only). Files already there with the same name are replaced by the newer copy.",
            json!({
                "local_folder": { "type": "string", "description": "Folder here, made if missing (default: Downloads/farlink-audit)" },
                "from": { "type": "string", "description": "First day, 2026-11-30 (UTC), or today / yesterday (default: all)" },
                "to": { "type": "string", "description": "Last day, included" },
                "last_days": { "type": "integer", "minimum": 1, "description": "Instead of from: this many days up to today" },
            }),
            &[],
            true,
        ),
        tool(
            "stream_test",
            "Measure picture quality and responsiveness",
            "Connect to a computer's screens the way the desktop app does, with the given picture settings, and measure for some seconds: \
             pictures per second, data rate, the host's capture / compress times and network round trip, decoding here, the path (direct or via relay), \
             a full-screen probe (the whole screen sent again, as when switching windows: time until complete and until sharpened, KB, link throughput), \
             a latency probe (a 'ping': small ripples drawn on the remote screen for a second, timed until they show in the received picture = what a click feels like), \
             and sharpness of the still picture against a lossless screenshot. Ends with plain advice. Every result is appended to stream-tests.jsonl (read it back with stream_test_log). \
             Settings: a preset (fast / balanced = the app's default / sharp), then any of codec, jpeg_quality, scale_pct, max_fps, auto_fps, color on top. \
             Run the same test with different settings to compare them; the screen should look the same during each run (an idle screen, or the same video playing). \
             The latency probe is visible to someone working at the computer: switch it off then (latency_probe false).",
            json!({
                "computer": computer,
                "seconds": { "type": "number", "minimum": 3, "maximum": 120, "description": "Measuring time after the first full picture (default 12)" },
                "preset": { "type": "string", "enum": ["fast", "balanced", "sharp"], "description": "Starting point (default balanced)" },
                "codec": { "type": "string", "enum": ["auto", "jpeg", "png", "video"] },
                "jpeg_quality": { "type": "integer", "minimum": 10, "maximum": 95, "description": "JPEG quality; with video: the video quality" },
                "scale_pct": { "type": "integer", "minimum": 25, "maximum": 100 },
                "max_fps": { "type": "integer", "minimum": 1, "maximum": 30 },
                "auto_fps": { "type": "boolean", "description": "Host picks the pace itself up to max_fps (default true)" },
                "color": { "type": "string", "enum": ["optimized", "full", "high", "low", "gray"] },
                "screens": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "Screens to watch (default all, as the app opens them)" },
                "screen": screen,
                "latency_probe": { "type": "boolean", "description": "Ping probes every ~2 s (default true; visible on the remote screen)" },
                "ping_x": { "type": "number", "minimum": 0, "maximum": 1, "description": "Where to ping, 0..1 across the screen (default 0.9)" },
                "ping_y": { "type": "number", "minimum": 0, "maximum": 1, "description": "0..1 down the screen (default 0.85)" },
                "full_screen_probe": { "type": "boolean", "description": "Ask for the whole screen again every ~2 s (default true; invisible remotely)" },
                "sharpness": { "type": "boolean", "description": "Compare with a lossless screenshot at the end (default true)" },
                "relay_only": { "type": "boolean", "description": "Stay on the relay, no direct peer-to-peer path (to compare the two)" },
                "note": { "type": "string", "description": "Saved with the result: what was on the screen, what you were testing" },
            }),
            &["computer"],
            false,
        ),
        tool(
            "stream_test_log",
            "Earlier stream test results",
            "The results of earlier stream_test runs kept on this computer (newest last), one line each: when, computer, settings, path, fps, KB/s, round trip, ping, full screen time, sharpness, note. With full: the whole JSON reports.",
            json!({
                "computer": { "type": "string", "description": "Only this computer (name or id, part of it is enough)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Newest this many (default 20)" },
                "full": { "type": "boolean", "description": "Whole JSON reports instead of one line each" },
            }),
            &[],
            true,
        ),
        tool(
            "make_folder",
            "Make a folder",
            "Make a new folder on the computer.",
            json!({ "computer": computer, "path": { "type": "string", "description": "The new folder's full path" } }),
            &["computer", "path"],
            false,
        ),
    ]
}

// ---------------------------------------------------------------- helpers

/// The settings a `stream_test` call asks for: a preset, then single values.
fn stream_quality(a: &ArgList) -> Result<crate::quality::Quality> {
    use crate::quality::{Codec, ColorDepth, Preset, Quality};
    let mut q = Quality::preset(match a.opt_str("preset").unwrap_or("balanced") {
        "fast" => Preset::Fast,
        "balanced" => Preset::Balanced,
        "sharp" => Preset::Sharp,
        other => bail!("unknown preset {other} (fast, balanced or sharp)"),
    });
    if let Some(c) = a.opt_str("codec") {
        q.codec = match c {
            "auto" => Codec::Auto,
            "jpeg" => Codec::Jpeg,
            "png" => Codec::Png,
            "video" => Codec::Video,
            other => bail!("unknown codec {other}"),
        };
    }
    if let Some(c) = a.opt_str("color") {
        q.color = match c {
            "optimized" | "optimised" => ColorDepth::Optimized,
            "full" => ColorDepth::Full,
            "high" => ColorDepth::High,
            "low" => ColorDepth::Low,
            "gray" | "grey" => ColorDepth::Gray,
            other => bail!("unknown color {other}"),
        };
    }
    if let Some(v) = a.num("jpeg_quality") {
        q.jpeg_quality = v as u8;
    }
    if let Some(v) = a.num("scale_pct") {
        q.scale_pct = v as u8;
    }
    if let Some(v) = a.num("max_fps") {
        q.max_fps = v as u8;
    }
    if let Some(v) = a.opt_bool("auto_fps") {
        q.auto_fps = v;
    }
    Ok(q.clamped())
}

/// Earlier stream tests, one line each (or whole JSON with `full`).
pub fn stream_test_log(
    path: &std::path::Path,
    computer: Option<&str>,
    limit: usize,
    full: bool,
) -> String {
    let all = crate::stream_test::load(path);
    let want = computer.map(str::to_lowercase);
    let picked: Vec<_> = all
        .iter()
        .filter(|r| {
            want.as_ref().is_none_or(|w| {
                r.computer.to_lowercase().contains(w) || r.machine_id.to_lowercase() == *w
            })
        })
        .collect();
    if picked.is_empty() {
        return format!(
            "No stream tests saved yet{} ({}).",
            computer.map_or(String::new(), |c| format!(" for {c}")),
            path.display()
        );
    }
    let skip = picked.len().saturating_sub(limit);
    picked[skip..]
        .iter()
        .map(|r| {
            if full {
                return serde_json::to_string(r).unwrap_or_default();
            }
            let p = |v: Option<f32>| v.map_or("–".into(), |v| format!("{v:.0}"));
            format!(
                "{} {} | {} | {} | {:.1} fps {:.0} KB/s | rtt {} | ping {} | full {} | sharp {} | {}",
                date(r.when),
                r.computer,
                r.quality.as_ref().map_or("–".into(), crate::stream_test::quality_words),
                r.route,
                r.fps,
                r.kbps,
                p(r.rtt_ms.map(|s| s.p50)),
                p(r.ping.map(|s| s.p50)),
                p(crate::stream_test::median_full(r)),
                r.sharpness
                    .iter()
                    .map(|s| s.psnr_db.map_or("=".into(), |v| format!("{v:.0}dB")))
                    .collect::<Vec<_>>()
                    .join("/"),
                r.note
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text(t: &str) -> Value {
    json!({ "type": "text", "text": t })
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A tool call's arguments.
struct ArgList<'a>(&'a Value);

impl ArgList<'_> {
    fn opt_str(&self, k: &str) -> Option<&str> {
        self.0.get(k).and_then(Value::as_str)
    }
    fn str(&self, k: &str) -> Result<&str> {
        self.opt_str(k).with_context(|| format!("{k} is missing"))
    }
    fn num(&self, k: &str) -> Option<f64> {
        let v = self.0.get(k)?;
        v.as_f64()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .filter(|v| v.is_finite())
    }
    fn opt_bool(&self, k: &str) -> Option<bool> {
        self.0.get(k).and_then(Value::as_bool)
    }
    fn bool(&self, k: &str) -> bool {
        self.opt_bool(k).unwrap_or(false)
    }
}

/// The screen a call names (`screen` counts from 1), else the main one.
fn monitor<'a>(m: &'a MachineView, a: &ArgList) -> Result<&'a MonitorInfo> {
    let mons = &m.machine.monitors;
    match a.num("screen") {
        Some(n) => {
            let n = n as usize;
            mons.iter()
                .find(|mon| mon.index as usize + 1 == n)
                .with_context(|| {
                    format!(
                        "{} has no screen {n} (it has {})",
                        m.machine.name,
                        mons.len()
                    )
                })
        }
        None => mons
            .iter()
            .find(|mon| mon.primary)
            .or(mons.first())
            .with_context(|| format!("{} has no screens", m.machine.name)),
    }
}

/// Wait until `f` gives something (or the session closes, or time runs out).
fn wait<T>(
    h: &SessionHandle,
    secs: f32,
    what: &str,
    mut f: impl FnMut(&mut SessionShared) -> Option<T>,
) -> Result<T> {
    let end = Instant::now() + Duration::from_secs_f32(secs);
    loop {
        {
            let mut s = h.shared.lock().unwrap();
            if let Some(v) = f(&mut s) {
                return Ok(v);
            }
            if let ConnState::Closed(r) = &s.state {
                bail!("{what}: the connection closed ({r})");
            }
        }
        if Instant::now() >= end {
            bail!("{what}: no answer within {secs} s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Notices a transfer that stopped moving.
struct StallWatch {
    /// Bytes sent/received here and confirmed by the helper, last seen…
    seen: (u64, Option<u64>),
    /// …and when they last changed.
    since: Instant,
}

impl StallWatch {
    fn new(now: Instant) -> StallWatch {
        StallWatch {
            seen: (0, None),
            since: now,
        }
    }

    /// `Some(limit)` once `t` has not moved for longer than its limit.
    fn stuck(&mut self, t: &Transfer, now: Instant) -> Option<Duration> {
        let seen = (t.done, t.confirmed);
        if seen != self.seen {
            self.seen = seen;
            self.since = now;
            return None;
        }
        let limit = stall_limit(t);
        (now.duration_since(self.since) > limit).then_some(limit)
    }
}

/// How long `t` may stay still. Bytes "sent" from here have only been
/// handed to buffers: until the helper confirms them (`Transfer::confirmed`)
/// an upload gets time for what may still be on its way.
fn stall_limit(t: &Transfer) -> Duration {
    if t.upload && t.confirmed.is_none() {
        STALL + Duration::from_secs(t.done.min(MAX_IN_FLIGHT) / SLOW_LINK)
    } else {
        STALL
    }
}

/// Wait for a transfer to end while it keeps moving; its local path.
fn wait_transfer(h: &SessionHandle, req: u32) -> Result<PathBuf> {
    let mut watch = StallWatch::new(Instant::now());
    loop {
        let t = {
            let s = h.shared.lock().unwrap();
            if let ConnState::Closed(r) = &s.state {
                bail!("the connection closed ({r})");
            }
            s.transfers
                .iter()
                .find(|t| t.req == req)
                .cloned()
                .context("transfer lost")?
        };
        match t.state {
            TransferState::Done => return Ok(t.local),
            TransferState::Failed(e) => bail!("{}: {e}", t.name),
            TransferState::Running => {}
        }
        if let Some(limit) = watch.stuck(&t, Instant::now()) {
            bail!("{}", stalled_message(&t, limit));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Why `wait_transfer` gave up on `t`.
fn stalled_message(t: &Transfer, limit: Duration) -> String {
    let mut m = format!(
        "{}: nothing moved for {} s ({} of {} bytes {})",
        t.name,
        limit.as_secs(),
        t.progress(),
        t.total,
        if !t.upload {
            "received"
        } else if t.confirmed.is_some() {
            "written there"
        } else {
            "sent"
        }
    );
    if t.upload {
        m.push_str(
            ". It may still arrive: list the folder before uploading it again \
             (files are never overwritten, a second copy gets \"(2)\" added)",
        );
    }
    m
}

/// The computer a name, hostname or id stands for. Exact matches first,
/// then a unique partial one.
pub fn find_machine<'a>(machines: &'a [MachineView], query: &str) -> Result<&'a MachineView> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        bail!("computer is missing");
    }
    let exact: Vec<_> = machines
        .iter()
        .filter(|m| {
            m.machine.id.to_lowercase() == q
                || m.machine.name.to_lowercase() == q
                || m.machine.hostname.to_lowercase() == q
        })
        .collect();
    let found = if exact.is_empty() {
        machines
            .iter()
            .filter(|m| {
                m.machine.name.to_lowercase().contains(&q)
                    || m.machine.hostname.to_lowercase().contains(&q)
            })
            .collect()
    } else {
        exact
    };
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(anyhow!("No computer called {query:?} (see list_computers)")),
        many => {
            // The same name twice: the online one is meant, if only one is.
            let online: Vec<_> = many.iter().filter(|m| m.online).collect();
            if let [one] = online.as_slice() {
                return Ok(one);
            }
            let names: Vec<String> = many
                .iter()
                .map(|m| format!("{} (id {})", m.machine.name, m.machine.id))
                .collect();
            Err(anyhow!(
                "{query:?} could be any of: {}; use the id",
                names.join(", ")
            ))
        }
    }
}

/// The computers as text for the model, online ones first.
/// Names of a computer's tags (the administrator's only), sorted.
fn tag_names<'a>(ov: &'a Overview, m: &crate::server::MachineSummary) -> Vec<&'a str> {
    ov.tags
        .iter()
        .filter(|t| m.tags.contains(&t.id))
        .map(|t| t.name.as_str())
        .collect()
}

pub fn list_computers(ov: &Overview, search: Option<&str>) -> String {
    let q = search
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let mut list: Vec<&MachineView> = ov
        .machines
        .iter()
        .filter(|m| {
            let Some(q) = &q else { return true };
            let user = m
                .stats
                .as_ref()
                .and_then(|s| s.user.clone())
                .unwrap_or_default();
            let addrs: Vec<&str> = m
                .stats
                .as_ref()
                .map(|s| s.addrs().collect())
                .unwrap_or_default();
            let tags = tag_names(ov, &m.machine).join(" ");
            [
                &m.machine.name,
                &m.machine.hostname,
                &m.machine.os,
                &user,
                &tags,
            ]
            .iter()
            .any(|f| f.to_lowercase().contains(q))
                || addrs.iter().any(|a| a.contains(q.as_str()))
        })
        .collect();
    list.sort_by_key(|m| (!m.online, m.machine.name.to_lowercase()));
    if list.is_empty() {
        return if ov.machines.is_empty() {
            "No computers yet: install the Farlink host with the install link from the web admin."
                .into()
        } else {
            "No computer matches.".into()
        };
    }
    let mut out = String::new();
    for m in list {
        let mc = &m.machine;
        let state = if m.online {
            "online".to_string()
        } else {
            format!(
                "{}, last seen {} ago{}",
                if m.waking {
                    "waking up"
                } else if m.asleep {
                    "asleep"
                } else {
                    "offline"
                },
                crate::util::human_duration(ov.now.saturating_sub(mc.last_seen)),
                if m.can_wake {
                    " (wake_computer can wake it)"
                } else {
                    ""
                }
            )
        };
        out.push_str(&format!("- {} — {state}\n  id: {}", mc.name, mc.id));
        if mc.hostname != mc.name {
            out.push_str(&format!(" · hostname: {}", mc.hostname));
        }
        out.push_str(&format!("\n  system: {} · host {}\n", mc.os, mc.version));
        let screens: Vec<String> = mc
            .monitors
            .iter()
            .map(|s| {
                format!(
                    "{}: {}×{}{}",
                    s.index + 1,
                    s.width,
                    s.height,
                    if s.primary { " (main)" } else { "" }
                )
            })
            .collect();
        if !screens.is_empty() {
            out.push_str(&format!("  screens: {}\n", screens.join(", ")));
        }
        if let Some(s) = &m.stats {
            if let Some(u) = crate::sysstat::user_line(s) {
                out.push_str(&format!("  signed in: {u}\n"));
            }
            let addrs: Vec<&str> = s.addrs().collect();
            if !addrs.is_empty() {
                out.push_str(&format!("  addresses: {}\n", addrs.join(", ")));
            }
            let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
            out.push_str(&format!(
                "  load: CPU {:.0}% of {} cores · memory {:.1} of {:.1} GB\n",
                s.cpu,
                s.cores,
                gb(s.mem_used),
                gb(s.mem_total)
            ));
        }
        if m.sessions > 0 {
            out.push_str(&format!("  open connections: {}\n", m.sessions));
        }
        if !m.user_names.is_empty() {
            out.push_str(&format!(
                "  users who may use it: {}\n",
                m.user_names.join(", ")
            ));
        }
        if let Some(r) = &m.disk_health {
            let problems = r.problems();
            let what = if problems.is_empty() {
                r.level.label().to_string()
            } else {
                format!("{} — {}", r.level.label(), problems.join("; "))
            };
            out.push_str(&format!(
                "  disk health: {what} (checked {} ago)\n",
                crate::util::human_duration(ov.now.saturating_sub(r.checked))
            ));
        }
        if let Some(r) = &m.ups {
            out.push_str(&format!(
                "  UPS: {} (read {} ago)\n",
                r.summary().join(" | "),
                crate::util::human_duration(ov.now.saturating_sub(r.checked))
            ));
        }
        let tags = tag_names(ov, mc);
        if !tags.is_empty() {
            out.push_str(&format!("  tags: {}\n", tags.join(", ")));
        }
        let notes = mc.notes.trim();
        if !notes.is_empty() {
            out.push_str(&format!("  notes: {}\n", notes.replace('\n', " / ")));
        }
    }
    out
}

/// `ups_status` for one computer that reports no UPS.
const NO_UPS_HERE: &str = "No UPS is connected to it over USB, or its Farlink host can't read one (Windows: Farlink host 0.1.59 or newer; Linux: NUT must run, `apt install nut`, and the Farlink host must be 0.1.80 or newer).";

/// The UPSes of one computer (`only`) or of all, worst first.
pub fn ups_status(ov: &Overview, only: Option<&str>) -> String {
    use crate::ups::minutes_text;
    let mut list: Vec<&MachineView> = ov
        .machines
        .iter()
        .filter(|m| only.is_none_or(|id| m.machine.id == id))
        .filter(|m| m.ups.is_some())
        .collect();
    list.sort_by_key(|m| {
        (
            std::cmp::Reverse(m.ups.as_ref().map(|r| r.level)),
            m.machine.name.to_lowercase(),
        )
    });
    if list.is_empty() {
        return match only {
            Some(_) => NO_UPS_HERE.into(),
            None => "No computer reports a UPS connected over USB.".into(),
        };
    }
    let ago = |t: u64| crate::util::human_duration(ov.now.saturating_sub(t));
    let mut out = String::new();
    for m in list {
        let r = m.ups.as_ref().unwrap();
        out.push_str(&format!(
            "- {}{} (read {} ago)\n",
            m.machine.name,
            if m.online { "" } else { " — offline" },
            ago(r.checked)
        ));
        for u in &r.units {
            let x = &u.ups;
            let mut facts = Vec::new();
            if x.on_battery {
                facts.push(format!(
                    "ON BATTERY{}",
                    u.on_battery_since
                        .map(|t| format!(" for {}", ago(t)))
                        .unwrap_or_default()
                ));
            }
            if let Some(c) = x.charge {
                facts.push(format!("charge {c}%"));
            }
            if let Some(rt) = x.runtime {
                facts.push(format!("runtime about {}", minutes_text(rt)));
            }
            if let Some(l) = x.load {
                facts.push(format!("load {l}%"));
            }
            if let Some(w) = x.watts {
                facts.push(format!("rated {w} W"));
            }
            let test = x.test.map_or("not reported", |t| t.label());
            facts.push(format!(
                "self-test {test}{}",
                u.test_at
                    .map(|t| format!(" ({} ago)", ago(t)))
                    .unwrap_or_default()
            ));
            out.push_str(&format!(
                "  * {} — {}\n    {}\n",
                x.name(),
                u.verdict(),
                facts.join(" · ")
            ));
            if let Some((cur, then, share)) = u.runtime_trend {
                out.push_str(&format!(
                    "    runtime at full charge: was {}, now {} ({:.0}%)\n",
                    minutes_text(then),
                    minutes_text(cur),
                    share * 100.0
                ));
            }
            if !u.outages.is_empty() {
                let o = u.outages[0];
                out.push_str(&format!(
                    "    {} power cut(s) in 30 days; last {} ago, {} on battery\n",
                    u.outages.len(),
                    ago(o.start),
                    minutes_text(o.secs as u32)
                ));
            }
            for why in &u.reasons {
                out.push_str(&format!("    why: {why}\n"));
            }
            if let Some(w) = &u.warning {
                out.push_str(&format!("    WARNING: {w}\n"));
            }
        }
    }
    out
}

/// The disks' health of one computer (`only`) or of all, worst first.
pub fn disk_health(ov: &Overview, only: Option<&str>) -> String {
    use crate::disk_health::Level;
    let mut list: Vec<&MachineView> = ov
        .machines
        .iter()
        .filter(|m| only.is_none_or(|id| m.machine.id == id))
        .collect();
    list.sort_by_key(|m| {
        (
            std::cmp::Reverse(m.disk_health.as_ref().map(|r| r.level)),
            m.machine.name.to_lowercase(),
        )
    });
    let mut out = String::new();
    let mut unknown = Vec::new();
    for m in list {
        let Some(r) = &m.disk_health else {
            unknown.push(m.machine.name.as_str());
            continue;
        };
        out.push_str(&format!(
            "- {} — {} (checked {} ago)\n",
            m.machine.name,
            r.level.label(),
            crate::util::human_duration(ov.now.saturating_sub(r.checked))
        ));
        for d in &r.disks {
            let disk = &d.disk;
            let mut facts = vec![disk.kind(), crate::disk_health::size_text(disk.size)];
            if !disk.volumes.is_empty() {
                facts.push(disk.volumes.join(" "));
            }
            if !disk.serial.is_empty() {
                facts.push(format!("serial {}", disk.serial));
            }
            out.push_str(&format!(
                "  * {} ({}) — {}\n",
                disk.model,
                facts.join(", "),
                d.level.label()
            ));
            let mut nums = Vec::new();
            if let Some(w) = disk.wear {
                nums.push(format!("wear {w}% of rated life"));
            }
            if let Some(t) = disk.temp {
                nums.push(format!("{t} °C"));
            }
            if let Some(h) = disk.hours {
                nums.push(format!("{h} hours in use"));
            }
            if let Some(e) = disk.read_errors {
                nums.push(format!("{e} uncorrected read errors"));
            }
            if let Some(e) = disk.write_errors {
                nums.push(format!("{e} uncorrected write errors"));
            }
            if !nums.is_empty() {
                out.push_str(&format!("    {}\n", nums.join(" · ")));
            }
            for why in &d.reasons {
                out.push_str(&format!(
                    "    {}: {why}\n",
                    if d.level >= Level::Watch {
                        "why"
                    } else {
                        "note"
                    }
                ));
            }
        }
    }
    if !unknown.is_empty() {
        if only.is_some() {
            out.push_str(&format!(
                "{}: no disk health yet. Its Farlink host reports it on Windows from version 0.1.36 on, a minute after it starts and then every 6 hours.\n",
                unknown[0]
            ));
        } else {
            out.push_str(&format!(
                "No disk health (yet) for: {}.\n",
                unknown.join(", ")
            ));
        }
    }
    if out.is_empty() {
        out.push_str("No computers yet.\n");
    }
    out
}

/// A folder listing as text.
fn format_listing(d: &crate::net::RemoteDir) -> String {
    let mut out = if d.path.is_empty() {
        "Starting places:\n".to_string()
    } else {
        format!("Folder: {}\n", d.path)
    };
    if let Some(p) = &d.parent {
        out.push_str(&format!("Parent: {p}\n"));
    }
    if d.entries.is_empty() {
        out.push_str("(empty)\n");
    }
    for e in &d.entries {
        if e.is_dir {
            out.push_str(&format!("[dir]  {}  ({})\n", e.name, e.path));
        } else {
            out.push_str(&format!(
                "{:>12}  {}  {}\n",
                e.size,
                date(e.modified),
                e.name
            ));
        }
    }
    out
}

/// "2026-11-28 14:05" (UTC) for seconds since 1970.
pub fn date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// A remote path's folder and name (either kind of slash).
pub fn split_path(path: &str) -> Option<(String, String)> {
    let path = path.trim();
    let cut = path.rfind(['/', '\\'])?;
    let name = &path[cut + 1..];
    if name.is_empty() {
        return None;
    }
    let mut parent = path[..cut].to_string();
    // "/file" → "/", "C:\file" → "C:\".
    if parent.is_empty() || (parent.len() == 2 && parent.ends_with(':')) {
        parent.push_str(&path[cut..cut + 1]);
    }
    Some((parent, name.to_string()))
}

/// How a `wait_until_still` screenshot went (time since the first look).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Still {
    Stopped(Duration),
    KeptChanging(Duration),
}

/// Look at the screen (`take`) every `gap` until two pictures in a row are
/// [`nearly_same`], at most `limit` long; the last picture and how it went.
pub fn wait_until_still(
    mut take: impl FnMut() -> Result<crate::codec::Frame>,
    gap: Duration,
    limit: Duration,
) -> Result<(crate::codec::Frame, Still)> {
    let start = Instant::now();
    let mut prev = take()?;
    loop {
        if start.elapsed() + gap > limit {
            return Ok((prev, Still::KeptChanging(start.elapsed())));
        }
        std::thread::sleep(gap);
        let cur = take()?;
        if nearly_same(&prev, &cur) {
            return Ok((cur, Still::Stopped(start.elapsed())));
        }
        prev = cur;
    }
}

/// Same size and at most 0.01 % of the pixels different (at least 64):
/// a blinking text cursor or a small spinner is not "changing".
pub fn nearly_same(a: &crate::codec::Frame, b: &crate::codec::Frame) -> bool {
    if (a.width, a.height) != (b.width, b.height) {
        return false;
    }
    let allowed = (a.width as usize * a.height as usize / 10_000).max(64);
    let mut differ = 0;
    for (pa, pb) in a.rgba.chunks_exact(4).zip(b.rgba.chunks_exact(4)) {
        if pa[..3] != pb[..3] {
            differ += 1;
            if differ > allowed {
                return false;
            }
        }
    }
    true
}

/// The size a screenshot of a `w`×`h` screen gets with longest side `max`
/// (the same rounding as [`crate::codec::thumbnail_jpeg`]).
pub fn scaled_size(w: u32, h: u32, max: u32) -> (u32, u32) {
    let k = (max as f32 / w.max(h).max(1) as f32).min(1.0);
    (
        ((w as f32 * k).round() as u32).max(1),
        ((h as f32 * k).round() as u32).max(1),
    )
}

/// Picture pixels → the 0..1 position inside the screen the protocol uses.
/// The middle of the pixel; outside the picture means its edge.
pub fn to_fraction(x: f64, y: f64, (w, h): (u32, u32)) -> (f32, f32) {
    let f = |v: f64, size: u32| (((v + 0.5) / size.max(1) as f64).clamp(0.0, 1.0)) as f32;
    (f(x, w), f(y, h))
}

/// The end of `s`, at most `max` bytes (on a character boundary).
fn keep_end(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = s.len() - max;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    format!("[… {cut} bytes of earlier output left out]\n{}", &s[cut..])
}

/// "ctrl+shift+t" → the protocol's key names, in order.
pub fn key_combo(combo: &str) -> Result<Vec<String>> {
    combo
        .split('+')
        .map(|k| {
            // "ctrl++" = Control and the plus key.
            let k = if k.is_empty() { "+" } else { k };
            key_name(k).with_context(|| format!("Unknown key {k:?} in {combo:?}"))
        })
        .collect::<Result<Vec<_>>>()
        .and_then(|v| {
            if v.is_empty() {
                bail!("no keys")
            } else {
                Ok(v)
            }
        })
}

/// One key as people write it → the protocol's name for it.
fn key_name(k: &str) -> Option<String> {
    let lower = k.trim().to_lowercase();
    let alias = match lower.as_str() {
        "ctrl" | "control" | "ctl" => "Control",
        "shift" => "Shift",
        "alt" | "option" | "opt" | "altgr" => "Alt",
        "win" | "windows" | "super" | "meta" | "cmd" | "command" | "start" => "Meta",
        "enter" | "return" => "Enter",
        "esc" | "escape" => "Escape",
        "tab" => "Tab",
        "space" | "spacebar" => "Space",
        "backspace" | "bksp" => "Backspace",
        "delete" | "del" => "Delete",
        "insert" | "ins" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" | "pgup" => "PageUp",
        "pagedown" | "pgdn" | "pgdown" => "PageDown",
        "up" | "arrowup" => "ArrowUp",
        "down" | "arrowdown" => "ArrowDown",
        "left" | "arrowleft" => "ArrowLeft",
        "right" | "arrowright" => "ArrowRight",
        "capslock" | "caps" => "CapsLock",
        "printscreen" | "prtsc" | "print" => "PrintScreen",
        "menu" | "contextmenu" | "apps" => "ContextMenu",
        "-" | "minus" => "Minus",
        "=" | "equals" | "equal" => "Equals",
        "[" => "OpenBracket",
        "]" => "CloseBracket",
        "\\" => "Backslash",
        ";" => "Semicolon",
        "'" => "Quote",
        "," | "comma" => "Comma",
        "." | "period" | "dot" => "Period",
        "/" | "slash" => "Slash",
        "`" | "backtick" => "Backtick",
        _ => "",
    };
    let name = if !alias.is_empty() {
        alias.to_string()
    } else if lower.len() == 1 {
        lower.to_uppercase()
    } else if let Some(n) = lower
        .strip_prefix('f')
        .filter(|n| n.chars().all(|c| c.is_ascii_digit()))
    {
        format!("F{n}")
    } else {
        crate::keys::all_names()
            .into_iter()
            .find(|n| n.to_lowercase() == lower)?
    };
    crate::keys::keysym(&name).is_some().then_some(name)
}

fn is_ctrl_alt_del(names: &[String]) -> bool {
    let mut v: Vec<&str> = names.iter().map(String::as_str).collect();
    v.sort();
    v == ["Alt", "Control", "Delete"]
}

/// Press keys in order and let go of them the other way round.
fn press(names: &[String]) -> Vec<InputEvent> {
    let down = names.iter().map(|k| InputEvent::Key {
        key: k.clone(),
        down: true,
    });
    let up = names.iter().rev().map(|k| InputEvent::Key {
        key: k.clone(),
        down: false,
    });
    down.chain(up).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{Frame, Rect};
    use crate::server::MachineSummary;

    fn transfer(upload: bool, done: u64, confirmed: Option<u64>) -> Transfer {
        Transfer {
            req: 1,
            name: "big.bin".into(),
            upload,
            done,
            total: 13_100_000,
            confirmed,
            state: TransferState::Running,
            local: PathBuf::from("big.bin"),
            remote: None,
        }
    }

    #[test]
    fn a_sent_upload_gets_time_to_arrive_from_an_older_helper() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = StallWatch::new(t0);
        // All 13.1 MB handed to the connection at once, the helper says nothing:
        // most of it may still be in buffers on a slow link.
        let sent = transfer(true, 13_100_000, None);
        assert_eq!(w.stuck(&sent, at(0)), None);
        assert_eq!(
            w.stuck(&sent, at(61)),
            None,
            "the old 60 s limit gave up here"
        );
        let limit = stall_limit(&sent);
        assert_eq!(limit, STALL + Duration::from_secs(13_100_000 / SLOW_LINK));
        assert_eq!(w.stuck(&sent, at(limit.as_secs())), None);
        assert_eq!(w.stuck(&sent, at(limit.as_secs() + 1)), Some(limit));
        // What can be in flight is bounded.
        assert_eq!(
            stall_limit(&transfer(true, 10 * MAX_IN_FLIGHT, None)),
            STALL + Duration::from_secs(MAX_IN_FLIGHT / SLOW_LINK)
        );
    }

    #[test]
    fn helper_progress_keeps_an_upload_alive_and_bounds_the_wait() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = StallWatch::new(t0);
        let mut t = transfer(true, 13_100_000, Some(1_048_576));
        assert_eq!(w.stuck(&t, at(0)), None);
        // Each report starts the minute again…
        t.confirmed = Some(2_097_152);
        assert_eq!(w.stuck(&t, at(50)), None);
        t.confirmed = Some(3_145_728);
        assert_eq!(w.stuck(&t, at(100)), None);
        assert_eq!(w.stuck(&t, at(159)), None);
        // …and a helper that reports progress gets no extra time once it stops.
        assert_eq!(w.stuck(&t, at(161)), Some(STALL));
        let m = stalled_message(&t, STALL);
        assert!(m.contains("3145728 of 13100000 bytes written there"), "{m}");
        assert!(
            m.contains("list the folder before uploading it again"),
            "{m}"
        );
    }

    #[test]
    fn a_still_download_fails_after_a_minute() {
        let t0 = Instant::now();
        let mut w = StallWatch::new(t0);
        let mut t = transfer(false, 0, None);
        assert_eq!(w.stuck(&t, t0 + Duration::from_secs(59)), None);
        t.done = 500_000;
        assert_eq!(w.stuck(&t, t0 + Duration::from_secs(100)), None);
        assert_eq!(w.stuck(&t, t0 + Duration::from_secs(161)), Some(STALL));
        let m = stalled_message(&t, STALL);
        assert!(m.contains("500000 of 13100000 bytes received"), "{m}");
        assert!(!m.contains("list the folder"), "{m}");
    }

    /// A 1000×500 screen with a `w`×`h` block drawn in the corner.
    fn screen_with_block(w: u32, h: u32) -> Frame {
        let mut f = Frame::new(1000, 500);
        f.fill_rect(Rect { x: 0, y: 0, w, h }, [255, 0, 0, 255]);
        f
    }

    #[test]
    fn a_blinking_cursor_is_not_a_change() {
        let empty = screen_with_block(0, 0);
        // 2×20 cursor = 40 pixels; 0.01 % of 500 000 = 50, at least 64.
        assert!(nearly_same(&empty, &screen_with_block(2, 20)));
        assert!(nearly_same(&empty, &screen_with_block(8, 8)));
        assert!(!nearly_same(&empty, &screen_with_block(9, 8)));
        // A window opening is.
        assert!(!nearly_same(&empty, &screen_with_block(300, 200)));
        // So is another screen size.
        assert!(!nearly_same(&empty, &Frame::new(500, 1000)));
    }

    #[test]
    fn waits_until_two_looks_agree() {
        // A window opening over three looks, then staying.
        let mut looks = [0, 100, 200, 300, 300, 300].into_iter();
        let mut taken = 0;
        let (f, how) = wait_until_still(
            || {
                taken += 1;
                Ok(screen_with_block(looks.next().unwrap(), 100))
            },
            Duration::ZERO,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(matches!(how, Still::Stopped(_)));
        assert_eq!(taken, 5);
        assert_eq!(f.rgba, screen_with_block(300, 100).rgba);
    }

    #[test]
    fn gives_up_on_a_screen_that_keeps_changing() {
        let mut n = 0;
        let (f, how) = wait_until_still(
            || {
                n += 50;
                Ok(screen_with_block(n % 1000, 100))
            },
            Duration::from_millis(20),
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(matches!(how, Still::KeptChanging(t) if t < Duration::from_millis(400)));
        // The latest picture comes back.
        assert_eq!(f.rgba, screen_with_block(n % 1000, 100).rgba);
        // A failed look ends it.
        let err = wait_until_still(|| bail!("offline"), Duration::ZERO, Duration::from_secs(1));
        assert!(err.is_err());
    }

    /// `farlink mcp` answers the assistant before it signs in: `initialize`,
    /// `ping` and `tools/list` need no relay (this one can't be reached), and
    /// it still waits to sign in on the first tool call.
    #[test]
    fn answers_before_signing_in() {
        let args = crate::util::Args::parse(
            ["mcp", "--server", "http://127.0.0.1:9"].map(String::from),
            &["server", "user"],
        );
        let mut m = Mcp::later(args, true);
        let started = Instant::now();
        let init = m
            .handle(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}))
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "farlink");
        assert!(
            m.handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .is_none()
        );
        assert_eq!(
            m.handle(json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
                .unwrap()["result"],
            json!({})
        );
        let tools = m
            .handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .unwrap();
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"list_computers") && !names.contains(&"click"),
            "read-only: {names:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "no network on the way"
        );
        assert!(m.sign_in_later.is_some(), "not signed in yet");
    }

    fn mcp() -> Mcp {
        Mcp::new(
            Api {
                server: "http://127.0.0.1:9".into(),
                token: "t".into(),
            },
            true,
            false,
        )
    }

    fn machine(id: &str, name: &str, host: &str, online: bool) -> MachineView {
        MachineView {
            machine: MachineSummary {
                id: id.into(),
                name: name.into(),
                hostname: host.into(),
                os: "Ubuntu 24.04".into(),
                version: "0.1.24".into(),
                monitors: crate::desktop::TestPattern::dual().monitors,
                last_seen: 100,
                users: Vec::new(),
                notes: String::new(),
                tags: Vec::new(),
            },
            online,
            sessions: 0,
            up_to_date: true,
            user_names: Vec::new(),
            updating: false,
            update_error: None,
            located: None,
            stats: None,
            load: Vec::new(),
            can_wake: false,
            waking: false,
            asleep: false,
            activity: None,
            disk_health: None,
            ups: None,
            added: None,
        }
    }

    #[test]
    fn going_back_to_a_folder_survives_quotes() {
        assert_eq!(
            cd_command("/home/o'neil/x y", false),
            r"cd -- '/home/o'\''neil/x y'"
        );
        assert_eq!(
            cd_command(r"C:\Users\O'Neil", true),
            r"Set-Location -LiteralPath 'C:\Users\O''Neil'"
        );
        // Both are recognised as a change of folder by the helper.
        use crate::shell::{Shell, is_cd};
        assert!(is_cd(&cd_command("/tmp/a b", false), Shell::Sh));
        assert!(is_cd(&cd_command(r"D:\data", true), Shell::PowerShell));
    }

    fn reply(m: &mut Mcp, req: Value) -> Value {
        serde_json::from_str(&m.handle_line(&req.to_string()).expect("an answer")).unwrap()
    }

    #[test]
    fn initialize_ping_and_unknown_methods() {
        let mut m = mcp();
        let r = reply(
            &mut m,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        );
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "farlink");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let r = reply(
            &mut m,
            json!({"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":"1999-01-01"}}),
        );
        assert_eq!(
            r["result"]["protocolVersion"],
            *PROTOCOLS.last().unwrap(),
            "unknown version: the newest"
        );

        assert!(
            m.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
        assert_eq!(
            reply(&mut m, json!({"jsonrpc":"2.0","id":2,"method":"ping"}))["result"],
            json!({})
        );
        assert_eq!(
            reply(
                &mut m,
                json!({"jsonrpc":"2.0","id":3,"method":"resources/list"})
            )["error"]["code"],
            -32601
        );
        let bad: Value = serde_json::from_str(&m.handle_line("{nope").unwrap()).unwrap();
        assert_eq!(bad["error"]["code"], -32700);
        let batch: Value = serde_json::from_str(
            &m.handle_line(
                r#"[{"jsonrpc":"2.0","id":7,"method":"ping"},{"jsonrpc":"2.0","method":"x"}]"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            batch.as_array().unwrap().len(),
            1,
            "notifications in a batch get no answer"
        );
    }

    #[test]
    fn tools_follow_the_sign_in() {
        let names = |m: &Mcp| {
            m.tools()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let admin = mcp();
        assert!(names(&admin).contains(&"run_command".to_string()));
        assert_eq!(names(&admin).len(), tool_list().len());
        for t in admin.tools() {
            assert_eq!(t["inputSchema"]["type"], "object", "{t}");
            for r in t["inputSchema"]["required"].as_array().unwrap() {
                assert!(
                    t["inputSchema"]["properties"]
                        .get(r.as_str().unwrap())
                        .is_some(),
                    "{t}"
                );
            }
        }
        let mut person = mcp();
        person.admin = false;
        assert!(!names(&person).contains(&"run_command".to_string()));
        let err = person
            .call("run_command", &json!({"computer":"x","command":"ls"}))
            .unwrap_err();
        assert!(err.to_string().contains("administrator"), "{err}");

        let mut look = mcp();
        look.read_only = true;
        assert_eq!(names(&look), READ_TOOLS);
        let err = look
            .call("click", &json!({"computer":"x","x":1,"y":1}))
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
        // A refused call is a tool error, not a protocol error.
        let r = reply(
            &mut look,
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"type_text","arguments":{}}}),
        );
        assert_eq!(r["result"]["isError"], true);
    }

    #[test]
    fn computers_are_found_by_name_hostname_or_id() {
        let list = vec![
            machine("m1", "Office PC", "DESKTOP-1", true),
            machine("m2", "Laptop", "anna-laptop", false),
            machine("m3", "Laptop", "old-laptop", true),
            machine("m4", "Office printer box", "pbox", true),
        ];
        assert_eq!(find_machine(&list, "office pc").unwrap().machine.id, "m1");
        assert_eq!(find_machine(&list, "desktop-1").unwrap().machine.id, "m1");
        assert_eq!(find_machine(&list, "M2").unwrap().machine.id, "m2");
        assert_eq!(
            find_machine(&list, "Laptop").unwrap().machine.id,
            "m3",
            "the online one of two"
        );
        assert_eq!(
            find_machine(&list, "printer").unwrap().machine.id,
            "m4",
            "a unique part"
        );
        assert!(
            find_machine(&list, "office")
                .unwrap_err()
                .to_string()
                .contains("m4")
        );
        assert!(find_machine(&list, "nothing").is_err());
        assert!(find_machine(&list, " ").is_err());
    }

    #[test]
    fn computer_list_text() {
        let mut ov: Overview = serde_json::from_value(json!({
            "machines": [], "grants": [], "sessions": [], "install_url": "", "server_version": "x",
            "release_version": null, "now": 7300,
        }))
        .unwrap();
        assert!(list_computers(&ov, None).contains("No computers yet"));
        let mut pc = machine("m1", "Office PC", "DESKTOP-1", true);
        pc.machine.notes = "Reception\nfront desk".into();
        ov.tags = vec![
            crate::grants::Tag {
                id: "t1".into(),
                name: "Office".into(),
                color: "blue".into(),
            },
            crate::grants::Tag {
                id: "t2".into(),
                name: "WoL".into(),
                color: "teal".into(),
            },
        ];
        pc.machine.tags = vec!["t2".into(), "t1".into()];
        pc.stats = Some(crate::sysstat::SystemStats {
            cpu: 12.0,
            cores: 8,
            mem_total: 16 << 30,
            mem_used: 4 << 30,
            user: Some("olga".into()),
            ifaces: vec![crate::sysstat::NetIface {
                name: "eth0".into(),
                addrs: vec!["192.168.1.20".into()],
                ..Default::default()
            }],
            ..Default::default()
        });
        ov.machines = vec![machine("m2", "Attic", "attic", false), pc];
        let t = list_computers(&ov, None);
        assert!(
            t.find("Office PC").unwrap() < t.find("Attic").unwrap(),
            "online first: {t}"
        );
        for want in [
            "id: m1",
            "hostname: DESKTOP-1",
            "signed in: olga",
            "192.168.1.20",
            "1: 1600×900 (main), 2: 1280×1024",
            "notes: Reception / front desk",
            "tags: Office, WoL",
            "CPU 12% of 8 cores",
            "last seen 2 h ago",
        ] {
            assert!(t.contains(want), "{want} in {t}");
        }
        let only = list_computers(&ov, Some("192.168"));
        assert!(
            only.contains("Office PC") && !only.contains("Attic"),
            "{only}"
        );
        let wol = list_computers(&ov, Some("wol"));
        assert!(
            wol.contains("Office PC") && !wol.contains("Attic"),
            "by tag: {wol}"
        );
        assert_eq!(list_computers(&ov, Some("zzz")), "No computer matches.");

        // Disk health: a line in the list, the details from disk_health.
        let mut disks = crate::disk_health::DiskStore::default();
        disks.record("m2", crate::disk_health::demo_disks(), 7300 - 2 * 3600);
        ov.machines[0].disk_health = disks.report("m2", 7300);
        let t = list_computers(&ov, None);
        assert!(
            t.contains("disk health: watch — WDC WD10EZEX-08WN4A0: 3 errors it could not correct (not rising) (checked 2 h ago)"),
            "{t}"
        );
        assert!(
            !t.contains("disk health: healthy"),
            "Office PC never reported: {t}"
        );
        let all = disk_health(&ov, None);
        for want in [
            "- Attic — watch (checked 2 h ago)",
            "* Samsung SSD 980 PRO 1TB (NVMe SSD, 1 TB, C:, serial S5GXNF0R123456) — healthy",
            "wear 7% of rated life · 41 °C · 3120 hours in use · 0 uncorrected read errors",
            "* WDC WD10EZEX-08WN4A0 (SATA HDD, 1 TB, D:, serial WD-WCC6Y1234567) — watch",
            "why: 3 errors it could not correct (not rising)",
            "No disk health (yet) for: Office PC.",
        ] {
            assert!(all.contains(want), "{want} in {all}");
        }
        let one = disk_health(&ov, Some("m1"));
        assert!(one.starts_with("Office PC: no disk health yet"), "{one}");
        assert!(!disk_health(&ov, Some("m2")).contains("Office PC"));

        // UPS: a line in the list, when one is connected.
        let mut ups = crate::ups::UpsStore::default();
        let mut bad = crate::ups::demo_ups();
        bad.replace_battery = true;
        ups.record("m2", vec![bad], 7300 - 60);
        ov.machines[0].ups = ups.report("m2", 7300);
        let t = list_computers(&ov, None);
        assert!(
            t.contains("UPS: CyberPower CP1500PFCLCD: replace battery · 100% — the UPS reports that its battery must be replaced (read 1 min ago)"),
            "{t}"
        );
        assert_eq!(t.matches("UPS:").count(), 1, "Office PC has none: {t}");

        // A computer that would run its UPS down to 10% is warned about.
        let late = crate::ups::Ups {
            shutdown_at: Some(10),
            ..crate::ups::demo_ups()
        };
        ups.record("m2", vec![late], 7300 - 30);
        ov.machines[0].ups = ups.report("m2", 7300);
        let st = ups_status(&ov, Some("m2"));
        assert!(
            st.contains("WARNING: the computer shuts down on battery only at 10%"),
            "{st}"
        );
        assert!(list_computers(&ov, None).contains("only at 10%"));

        // A UPS that stopped answering (NUT: data stale) is still listed.
        let quiet = crate::ups::Ups {
            model: "CST135UC2".into(),
            no_answer: true,
            ..Default::default()
        };
        ups.record("m2", vec![quiet], 7300 - 15);
        ov.machines[0].ups = ups.report("m2", 7300);
        let st = ups_status(&ov, Some("m2"));
        assert!(
            st.contains("* CST135UC2 — not answering\n    self-test not reported"),
            "{st}"
        );
        assert!(
            st.contains("WARNING: the UPS is not answering over USB"),
            "{st}"
        );
        assert!(
            list_computers(&ov, None).contains("UPS: CST135UC2: not answering — the UPS is not answering"),
            "{}",
            list_computers(&ov, None)
        );

        // None at all: why there may be one that isn't seen, Linux included.
        ov.machines[0].ups = None;
        let none = ups_status(&ov, Some("m2"));
        assert_eq!(none, NO_UPS_HERE);
        assert!(none.contains("NUT") && !none.contains("not on Windows"), "{none}");
    }

    #[test]
    fn keys_as_people_write_them() {
        assert_eq!(
            key_combo("ctrl+shift+t").unwrap(),
            ["Control", "Shift", "T"]
        );
        assert_eq!(key_combo("Win+R").unwrap(), ["Meta", "R"]);
        assert_eq!(key_combo("alt+F4").unwrap(), ["Alt", "F4"]);
        assert_eq!(key_combo("Enter").unwrap(), ["Enter"]);
        assert_eq!(key_combo("PageDown").unwrap(), ["PageDown"]);
        assert_eq!(key_combo("ctrl+-").unwrap(), ["Control", "Minus"]);
        assert_eq!(key_combo("cmd+.").unwrap(), ["Meta", "Period"]);
        assert!(key_combo("ctrl+banana").is_err());
        assert!(key_combo("f99").is_err());
        assert!(is_ctrl_alt_del(&key_combo("ctrl+alt+del").unwrap()));
        assert!(!is_ctrl_alt_del(&key_combo("ctrl+shift+esc").unwrap()));
        let ev = press(&key_combo("ctrl+c").unwrap());
        let k = |key: &str, down| InputEvent::Key {
            key: key.into(),
            down,
        };
        assert_eq!(
            ev,
            [
                k("Control", true),
                k("C", true),
                k("C", false),
                k("Control", false)
            ]
        );
    }

    #[test]
    fn input_follows_the_last_screenshot() {
        let m = mcp();
        let pc = machine("m1", "Office PC", "DESKTOP-1", true);
        let a = json!({"x": 639, "y": 0, "button": "right"});
        let ev = m.input_events(&pc, "click", &ArgList(&a)).unwrap();
        // Screen 1 is 1600×900 → screenshots 1280×720 by default.
        let InputEvent::MouseMove { mon: 0, x, y } = ev[0] else {
            panic!("{ev:?}")
        };
        assert!((x - 0.5).abs() < 0.001 && y < 0.001, "{x} {y}");
        assert!(matches!(
            ev[1],
            InputEvent::MouseButton {
                button: MouseButton::Right,
                down: true,
                ..
            }
        ));
        assert_eq!(ev.len(), 3);

        let mut m = m;
        m.shot_size.insert(("m1".into(), 1), (100, 50));
        let a = json!({"screen": 2, "x": 49.5, "y": 200, "double": true});
        let ev = m.input_events(&pc, "click", &ArgList(&a)).unwrap();
        assert_eq!(ev.len(), 5, "move + two clicks");
        let InputEvent::MouseMove { mon: 1, x, y } = ev[0] else {
            panic!("{ev:?}")
        };
        assert!(
            (x - 0.5).abs() < 0.001 && y == 1.0,
            "outside = the edge: {x} {y}"
        );
        assert!(
            m.input_events(
                &pc,
                "click",
                &ArgList(&json!({"screen": 3, "x": 1, "y": 1}))
            )
            .is_err()
        );
        assert!(
            m.input_events(&pc, "click", &ArgList(&json!({"x": 1})))
                .is_err()
        );

        let ev = m
            .input_events(
                &pc,
                "type_text",
                &ArgList(&json!({"text": "ls -l\r\nпривет"})),
            )
            .unwrap();
        assert_eq!(
            ev[0],
            InputEvent::Text {
                text: "ls -l".into()
            }
        );
        assert_eq!(
            ev[1],
            InputEvent::Key {
                key: "Enter".into(),
                down: true
            }
        );
        assert_eq!(
            ev[3],
            InputEvent::Text {
                text: "привет".into()
            }
        );
        let ev = m
            .input_events(
                &pc,
                "press_keys",
                &ArgList(&json!({"keys": "ctrl+alt+delete tab"})),
            )
            .unwrap();
        assert_eq!(ev[0], InputEvent::CtrlAltDel);
        assert_eq!(ev.len(), 3);
        let ev = m
            .input_events(&pc, "scroll", &ArgList(&json!({"amount": -3})))
            .unwrap();
        assert_eq!(ev, [InputEvent::Scroll { dx: 0.0, dy: -3.0 }]);
        let ev = m
            .input_events(
                &pc,
                "drag",
                &ArgList(&json!({"from_x": 0, "from_y": 0, "to_x": 1279, "to_y": 719})),
            )
            .unwrap();
        assert!(
            matches!(ev.last(), Some(InputEvent::MouseButton { down: false, x, y, .. }) if *x > 0.99 && *y > 0.99),
            "{ev:?}"
        );
    }

    #[test]
    fn stream_test_settings_start_from_a_preset() {
        use crate::quality::{Codec, ColorDepth};
        let q = |v: Value| stream_quality(&ArgList(&v));
        let balanced = q(json!({})).unwrap();
        assert_eq!(
            balanced,
            crate::quality::Quality::preset(crate::quality::Preset::Balanced)
        );
        let fast = q(json!({"preset": "fast"})).unwrap();
        assert_eq!((fast.codec, fast.scale_pct), (Codec::Jpeg, 75));
        let mixed = q(
            json!({"preset": "sharp", "codec": "auto", "jpeg_quality": 40, "scale_pct": 10,
            "max_fps": 99, "auto_fps": false, "color": "grey"}),
        )
        .unwrap();
        assert_eq!(mixed.codec, Codec::Auto);
        assert_eq!(mixed.color, ColorDepth::Gray);
        assert_eq!(
            (mixed.jpeg_quality, mixed.scale_pct, mixed.max_fps),
            (40, 25, 30),
            "clamped"
        );
        assert!(!mixed.auto_fps);
        assert!(
            q(json!({"preset": "turbo"}))
                .unwrap_err()
                .to_string()
                .contains("turbo")
        );
        assert!(q(json!({"codec": "gif"})).is_err());
        assert!(q(json!({"color": "sepia"})).is_err());
    }

    #[test]
    fn stream_test_results_are_listed_per_computer() {
        use crate::stream_test::{Report, Sharpness, Spread};
        let dir = crate::util::unique_temp_dir("farlink-stream-log");
        let path = dir.join("stream-tests.jsonl");
        assert!(stream_test_log(&path, None, 20, false).starts_with("No stream tests saved yet"));
        let report = |computer: &str, preset, note: &str| Report {
            when: 1_796_300_000,
            computer: computer.into(),
            machine_id: format!("id-{computer}"),
            quality: Some(crate::quality::Quality::preset(preset)),
            route: "direct (LAN)".into(),
            fps: 12.5,
            kbps: 300.0,
            rtt_ms: Spread::of(&[20.0, 30.0]),
            ping: Spread::of(&[90.0]),
            refresh: vec![crate::stream_test::RefreshSample {
                full_ms: Some(400.0),
                settled_ms: Some(900.0),
                kb: 800.0,
            }],
            sharpness: vec![Sharpness {
                screen: 0,
                psnr_db: Some(41.2),
                exact_pct: 90.0,
                width: 10,
                height: 10,
            }],
            note: note.into(),
            ..Report::default()
        };
        use crate::quality::Preset;
        for r in [
            report("PC-ONE", Preset::Balanced, "first"),
            report("PC-TWO", Preset::Fast, ""),
            report("PC-ONE", Preset::Sharp, "third"),
        ] {
            crate::stream_test::save(&path, &r).unwrap();
        }
        std::fs::write(
            &path,
            std::fs::read_to_string(&path).unwrap() + "not json\n",
        )
        .unwrap();
        let all = stream_test_log(&path, None, 20, false);
        assert_eq!(all.lines().count(), 3, "{all}");
        let w8 = stream_test_log(&path, Some("pc-o"), 20, false);
        let lines: Vec<_> = w8.lines().collect();
        assert_eq!(lines.len(), 2, "{w8}");
        assert!(lines[0].contains("PC-ONE | video q60 100%"), "{w8}");
        assert!(
            lines[0].contains("direct (LAN) | 12.5 fps 300 KB/s | rtt 30 | ping 90 | full 400 | sharp 41dB | first"),
            "{w8}"
        );
        assert!(
            lines[1].contains("png q90") && lines[1].ends_with("third"),
            "{w8}"
        );
        assert_eq!(
            stream_test_log(&path, Some("id-pc-two"), 20, false)
                .lines()
                .count(),
            1
        );
        let newest = stream_test_log(&path, None, 1, true);
        let back: Report = serde_json::from_str(&newest).unwrap();
        assert_eq!(back, report("PC-ONE", Preset::Sharp, "third"));
        assert!(stream_test_log(&path, Some("nowhere"), 20, false).contains("for nowhere"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn small_helpers() {
        assert_eq!(scaled_size(1920, 1080, 1280), (1280, 720));
        assert_eq!(scaled_size(800, 600, 1280), (800, 600), "never bigger");
        assert_eq!(scaled_size(1080, 1920, 1280), (720, 1280));
        assert_eq!(to_fraction(-5.0, 10_000.0, (100, 100)), (0.0, 1.0));
        assert_eq!(date(0), "1970-01-01 00:00");
        assert_eq!(date(1_795_865_100), "2026-11-28 11:25");
        assert_eq!(date(951_782_400), "2000-02-29 00:00");
        assert_eq!(
            split_path("/home/a/notes.txt"),
            Some(("/home/a".into(), "notes.txt".into()))
        );
        assert_eq!(
            split_path("/notes.txt"),
            Some(("/".into(), "notes.txt".into()))
        );
        assert_eq!(
            split_path(r"C:\Users\a\x.log"),
            Some((r"C:\Users\a".into(), "x.log".into()))
        );
        assert_eq!(
            split_path(r"C:\x.log"),
            Some((r"C:\".into(), "x.log".into()))
        );
        assert_eq!(split_path("notes.txt"), None);
        assert_eq!(split_path("/home/"), None);
        assert_eq!(keep_end("hello", 10), "hello");
        let cut = keep_end("ааааа", 4);
        assert!(cut.ends_with("аа") && cut.contains("6 bytes"), "{cut}");
    }
}
