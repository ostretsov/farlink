//! The helper on a remote machine. It keeps one connection open to the relay
//! (outgoing only — nothing listens on this machine), opens a session socket
//! when someone wants to see the screen, and installs updates by itself.

use crate::clipboard::ClipboardSync;
use crate::codec::{Frame, MonitorEncoder, prepare};
use crate::config::{HostConfig, save_json};
use crate::desktop::{Desktop, TestPattern, open_desktop};
use crate::power::PowerEvent;
use crate::proto::{AgentMsg, MonitorInfo, PREVIEW_MAX, PreviewShot, SessionMsg};
use crate::quality::{Codec, Quality};
use crate::update::EXIT_UPDATED;
use crate::util::{current_target, hostname, os_label, url_encode, ws_url};
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

/// How often the host asks for updates on its own (the server also pushes).
const UPDATE_CHECK: Duration = Duration::from_secs(6 * 3600);
/// Updates (they restart the host, ending its connections) wait until nobody
/// has been connected for this long: its own checks, and an offer from the
/// relay that arrives while someone is connected. The relay's default
/// (`ServerConfig.update_quiet_secs`). An administrator's "Update" doesn't wait.
const UPDATE_QUIET: Duration = Duration::from_secs(15 * 60);

/// Connections open on this computer and when the last one ended, so updates
/// never interrupt someone's work.
#[derive(Clone, Default)]
pub struct InUse(Arc<std::sync::Mutex<InUseState>>);

#[derive(Default)]
struct InUseState {
    open: usize,
    ended: Option<Instant>,
}

/// Held by a session while it runs ([`InUse::start`]).
pub struct InUseGuard(InUse);

impl InUse {
    pub fn start(&self) -> InUseGuard {
        self.0.lock().unwrap().open += 1;
        InUseGuard(self.clone())
    }

    /// Nobody connected now, nor within `quiet` before `now`.
    pub fn quiet(&self, quiet: Duration, now: Instant) -> bool {
        let s = self.0.lock().unwrap();
        s.open == 0
            && s.ended
                .is_none_or(|t| now.saturating_duration_since(t) >= quiet)
    }
}

impl Drop for InUseGuard {
    fn drop(&mut self) {
        let mut s = (self.0).0.lock().unwrap();
        s.open -= 1;
        s.ended = Some(Instant::now());
    }
}
const HEARTBEAT: Duration = Duration::from_secs(30);
/// A screen still for this long gets its rough JPEG parts sent again sharp.
const REFINE_AFTER: Duration = Duration::from_millis(300);
/// A screen still for this long is sent again after its palette was replaced.
const PALETTE_REPAINT_AFTER: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct HostOptions {
    /// Show a pretend two-monitor desktop instead of the real one.
    pub demo: bool,
    /// Never self-update (used by tests).
    pub no_update: bool,
}

fn desktop(demo: bool) -> Result<Box<dyn Desktop>> {
    if demo {
        Ok(Box::new(TestPattern::dual()))
    } else {
        open_desktop()
    }
}

fn current_monitors(demo: bool) -> Vec<MonitorInfo> {
    desktop(demo)
        .and_then(|mut d| d.monitors())
        .unwrap_or_default()
}

/// Run until updated (returns [`EXIT_UPDATED`]) — reconnects forever otherwise.
pub async fn run_agent(cfg_path: PathBuf, mut cfg: HostConfig, opts: HostOptions) -> Result<i32> {
    if cfg.server_url.is_empty() {
        bail!("no server configured — install this computer from your Farlink install link");
    }
    if !opts.no_update
        && let Ok(exe) = std::env::current_exe()
    {
        crate::update::cleanup_old(&exe);
    }
    let mut backoff = Duration::from_secs(2);
    let mut last_update_check = Instant::now();
    // The "Locate" icon stays while the relay is out of reach; the relay says
    // again on every connection whether it should be there.
    let (mut locate, mut locate_clicks) = crate::locate::LocateIcon::new();
    let mut power = crate::power::watch();
    // Mouse and keyboard use of the person here, measured all the time.
    let activity = crate::activity::Watch::start(opts.demo);
    // Which programs the person here uses (while they use the computer).
    let apps = crate::app_usage::Watch::start(opts.demo, activity.clone());
    // Disk health, checked every few hours whether the relay is there or not.
    let disks = crate::disk_health::Watch::start(opts.demo);
    // UPS batteries, read every few seconds.
    let ups = crate::ups::Watch::start(opts.demo);
    // "Someone connected" notices (each viewer once in a while), told by
    // the sessions' screen threads.
    let notices = Arc::new(std::sync::Mutex::new(crate::notice::Notices::default()));
    // Open connections, so updates wait for nobody to be connected.
    let in_use = InUse::default();
    // The administrators' message for everyone stays on screen while the
    // relay is out of reach.
    let (mut announcer, mut announce_done) = crate::announce::Announcer::new(opts.demo);
    loop {
        let mut agent = Agent {
            announcer: &mut announcer,
            announce_done: &mut announce_done,
            locate: &mut locate,
            locate_clicks: &mut locate_clicks,
            power: &mut power,
            activity: &activity,
            apps: &apps,
            disks: &disks,
            ups: &ups,
            notices: &notices,
            in_use: &in_use,
        };
        match agent_connection(
            &cfg_path,
            &mut cfg,
            &opts,
            &mut last_update_check,
            &mut agent,
        )
        .await
        {
            Ok(Some(code)) => return Ok(code),
            Ok(None) => backoff = Duration::from_secs(2),
            Err(e) => log::warn!("relay connection: {e:#}"),
        }
        // Waking up from sleep: try again now instead of after the long wait.
        tokio::select! {
            _ = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(Duration::from_secs(60)),
            Some(PowerEvent::Resume) = power.recv() => backoff = Duration::from_secs(2),
        }
    }
}

/// What outlives one relay connection.
struct Agent<'a> {
    locate: &'a mut crate::locate::LocateIcon,
    locate_clicks: &'a mut tokio::sync::mpsc::UnboundedReceiver<Instant>,
    power: &'a mut tokio::sync::mpsc::UnboundedReceiver<PowerEvent>,
    activity: &'a crate::activity::Watch,
    apps: &'a crate::app_usage::Watch,
    disks: &'a crate::disk_health::Watch,
    ups: &'a crate::ups::Watch,
    notices: &'a Arc<std::sync::Mutex<crate::notice::Notices>>,
    in_use: &'a InUse,
    announcer: &'a mut crate::announce::Announcer,
    announce_done: &'a mut tokio::sync::mpsc::UnboundedReceiver<crate::announce::Outcome>,
}

/// Confirmations of the message for everyone the relay hasn't heard of.
async fn send_confirmations<S>(
    sink: &mut S,
    announcer: &mut crate::announce::Announcer,
) -> Result<()>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    for (id, user) in announcer.take_unsent() {
        let msg = AgentMsg::AnnounceConfirmed { id, user };
        sink.send(Message::Text(serde_json::to_string(&msg)?.into()))
            .await?;
    }
    Ok(())
}

/// After telling the relay the computer is going to sleep, the helper stays
/// away this long at most (in case it never did go to sleep).
const ASLEEP_WAIT: Duration = Duration::from_secs(120);

/// One connection to the relay. `Ok(Some(code))` means exit the program.
async fn agent_connection(
    cfg_path: &PathBuf,
    cfg: &mut HostConfig,
    opts: &HostOptions,
    last_update_check: &mut Instant,
    agent: &mut Agent<'_>,
) -> Result<Option<i32>> {
    let url = ws_url(&cfg.server_url, "/ws/agent");
    let (ws, _) = crate::dns::ws_connect(url.as_str())
        .await
        .with_context(|| format!("connecting to {url}"))?;
    let (mut sink, mut stream) = ws.split();
    let demo = opts.demo;
    let monitors = tokio::task::spawn_blocking(move || current_monitors(demo))
        .await
        .unwrap_or_default();
    let register = AgentMsg::Register {
        enroll_token: if cfg.is_enrolled() {
            None
        } else {
            cfg.enroll_token.clone()
        },
        machine_id: cfg.machine_id.clone(),
        secret: cfg.secret.clone(),
        hostname: hostname(),
        os: os_label(),
        version: crate::VERSION.to_string(),
        target: current_target().to_string(),
        monitors: monitors.clone(),
        install_id: if cfg.is_enrolled() {
            None
        } else {
            cfg.install_id.clone()
        },
    };
    sink.send(Message::Text(serde_json::to_string(&register)?.into()))
        .await?;
    log::info!("connected to {}", cfg.server_url);

    // Preview pictures are taken on their own thread (screen APIs block).
    let (preview_tx, preview_rx) = std::sync::mpsc::channel::<(u32, Option<u8>)>();
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel::<AgentMsg>();
    let power_reply = reply_tx.clone();
    std::thread::Builder::new()
        .name("preview".into())
        .spawn(move || preview_worker(move || desktop(demo), preview_rx, reply_tx))?;

    // The first heartbeat goes right away, so the relay has the computer's
    // load and disks as soon as it is online.
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    let sampler = Arc::new(std::sync::Mutex::new(crate::sysstat::Sampler::default()));
    // After sleep or a network change the connection can be dead without
    // anything saying so: ping the relay and give up when it stays silent.
    let ping_every = Duration::from_secs(crate::proto::AGENT_PING_SECS);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    // The relay offered an update while someone was connected: installed
    // once nobody has been for `UPDATE_QUIET`.
    let mut offer_waits = false;
    let mut activity_tick = tokio::time::interval(crate::activity::SEND_EVERY);
    let mut activity_sent = None;
    let mut apps_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + crate::app_usage::SEND_EVERY,
        crate::app_usage::SEND_EVERY,
    );
    // The newest disk reading goes once per connection (and again when a
    // newer one is made).
    let mut disk_tick = tokio::time::interval(Duration::from_secs(2));
    let mut disks_sent = 0;
    // UPS readings likewise (looked at on the same tick: a power cut goes
    // within seconds).
    let mut ups_sent = 0;
    // Who is signed in is looked at every second while there is a message.
    let mut announce_tick = tokio::time::interval(Duration::from_secs(1));
    announce_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    send_confirmations(&mut sink, agent.announcer).await?;
    loop {
        tokio::select! {
            _ = announce_tick.tick() => agent.announcer.tick(Instant::now()),
            Some(o) = agent.announce_done.recv() => {
                agent.announcer.outcome(o, Instant::now());
                send_confirmations(&mut sink, agent.announcer).await?;
            }
            _ = disk_tick.tick() => {
                if let Some((n, disks)) = agent.disks.newer_than(disks_sent) {
                    let msg = AgentMsg::DiskHealth { disks };
                    sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    disks_sent = n;
                }
                if let Some((n, units)) = agent.ups.newer_than(ups_sent) {
                    let msg = AgentMsg::Ups { units };
                    sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    ups_sent = n;
                }
            }
            _ = activity_tick.tick() => {
                // Sent when it changed (the relay forgets it when we go).
                let now = agent.activity.current();
                if let Some(a) = now.filter(|_| now != activity_sent) {
                    let msg = AgentMsg::Activity { mouse: a.mouse, keys: a.keys };
                    sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    activity_sent = now;
                }
                // Finished slots for the history; kept for later when they can't go.
                let slots = agent.activity.take_slots();
                if !slots.is_empty() {
                    let msg = AgentMsg::ActivitySlots { slots: slots.clone() };
                    if let Err(e) = sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await {
                        agent.activity.put_back(slots);
                        return Err(e.into());
                    }
                }
            }
            _ = apps_tick.tick() => {
                // Kept for later when it can't go.
                let times = agent.apps.take();
                if !times.is_empty() {
                    let msg = AgentMsg::AppUsage { times: times.clone() };
                    if let Err(e) = sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await {
                        agent.apps.put_back(times);
                        return Err(e.into());
                    }
                }
            }
            _ = ping.tick() => {
                if heard.elapsed() >= ping_every * crate::proto::AGENT_SILENT_PINGS {
                    bail!("the relay stopped answering");
                }
                sink.send(Message::Ping(Default::default())).await?;
            }
            Some(ev) = agent.power.recv() => match ev {
                PowerEvent::Suspend(done) => {
                    let bye = Message::Text(serde_json::to_string(&AgentMsg::Sleeping)?.into());
                    let sent = tokio::time::timeout(crate::power::GOODBYE_WAIT, sink.send(bye)).await;
                    let _ = done.send(());
                    log::info!("going to sleep{}", if matches!(sent, Ok(Ok(()))) { "" } else { " (the relay was not told)" });
                    // No reconnecting while the computer falls asleep: that
                    // would show it online again.
                    let wait = tokio::time::sleep(ASLEEP_WAIT);
                    tokio::pin!(wait);
                    loop {
                        tokio::select! {
                            _ = &mut wait => break,
                            Some(ev) = agent.power.recv() => if matches!(ev, PowerEvent::Resume) { break },
                        }
                    }
                    log::info!("awake again");
                    return Ok(None);
                }
                PowerEvent::Resume => {
                    log::info!("awake again: connecting anew");
                    return Ok(None);
                }
            },
            reply = reply_rx.recv() => {
                let Some(reply) = reply else { continue };
                sink.send(Message::Text(serde_json::to_string(&reply)?.into())).await?;
            }
            Some(at) = agent.locate_clicks.recv() => {
                if crate::locate::click_still_useful(at, Instant::now()) {
                    sink.send(Message::Text(serde_json::to_string(&AgentMsg::Located)?.into())).await?;
                }
            }
            msg = stream.next() => {
                let Some(msg) = msg else { return Ok(None) };
                heard = Instant::now();
                let text = match msg? {
                    Message::Text(t) => t.to_string(),
                    Message::Close(_) => return Ok(None),
                    _ => continue,
                };
                let Ok(msg) = serde_json::from_str::<AgentMsg>(&text) else { continue };
                match msg {
                    AgentMsg::Registered { machine_id, secret, name } => {
                        if cfg.machine_id.as_deref() != Some(&machine_id) || cfg.secret.as_deref() != Some(&secret) {
                            cfg.machine_id = Some(machine_id);
                            cfg.secret = Some(secret);
                            cfg.enroll_token = None;
                            if let Err(e) = save_json(cfg_path, cfg) {
                                log::error!("cannot save {}: {e}", cfg_path.display());
                            }
                        }
                        log::info!("registered as '{name}'");
                    }
                    AgentMsg::Rejected { reason } => {
                        log::error!("server refused this computer: {reason}");
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return Ok(None);
                    }
                    AgentMsg::OpenSession { session_id, view_only, shell, by } => {
                        let (Some(id), Some(secret)) = (cfg.machine_id.clone(), cfg.secret.clone()) else { continue };
                        // The person here is told who is watching once the
                        // viewer looks at a screen (see `crate::notice`).
                        let notices = agent.notices.clone();
                        let viewer = by.clone();
                        // Kept by the session: the notice goes when it ends.
                        let mut shown = None;
                        let on_viewing: OnViewing = Box::new(move |view_only| {
                            let notice = notices.lock().unwrap().opened(&viewer, view_only, Instant::now());
                            if let Some(notice) = notice {
                                // (The one before, if any, closes.)
                                shown.replace(crate::notice::show(&notice));
                            }
                        });
                        let server = cfg.server_url.clone();
                        // A person's (or a link's) input is someone using this computer.
                        let counts = crate::activity::counts_as_use(&by);
                        let in_use = agent.in_use.start();
                        tokio::spawn(async move {
                            let _in_use = in_use;
                            if let Err(e) = run_session(server, id, secret, session_id, view_only, shell, counts, Some(on_viewing), demo).await {
                                log::warn!("session ended: {e:#}");
                            }
                        });
                    }
                    AgentMsg::PreviewRequest { req, full } => {
                        let _ = preview_tx.send((req, full));
                    }
                    AgentMsg::Locate { on } => agent.locate.set(on),
                    AgentMsg::Announce { message, confirmed } => {
                        agent.announcer.set(message, confirmed);
                        agent.announcer.tick(Instant::now());
                    }
                    AgentMsg::Wake { macs, to } => {
                        // Another computer in this LAN is asleep: send its magic packet.
                        tokio::task::spawn_blocking(move || {
                            if demo {
                                log::info!("demo: would wake {}", macs.join(", "));
                                return;
                            }
                            let nets: Vec<String> = crate::sysstat::net_interfaces().into_iter().flat_map(|i| i.nets).collect();
                            match crate::wake::send(&macs, &to, &nets) {
                                Ok(n) => log::info!("sent {n} wake packets for {}", macs.join(", ")),
                                Err(e) => log::warn!("could not send the wake packet for {}: {e}", macs.join(", ")),
                            }
                        });
                    }
                    AgentMsg::UpsTest { req } => {
                        let reply = power_reply.clone();
                        let ups = agent.ups.clone();
                        tokio::task::spawn_blocking(move || {
                            let error = ups.start_test().err();
                            if let Some(e) = &error {
                                log::warn!("UPS self-test not started: {e}");
                            }
                            let _ = reply.send(AgentMsg::UpsTestDone { req, error });
                        });
                    }
                    AgentMsg::Power { req, action } => {
                        // Restart / shut down: the answer goes out as soon as the
                        // system took the order (Windows waits a few seconds).
                        let reply = power_reply.clone();
                        tokio::task::spawn_blocking(move || {
                            let error = crate::power::perform(action, demo).err();
                            if let Some(e) = &error {
                                log::warn!("could not {}: {e}", action.name());
                            }
                            let _ = reply.send(AgentMsg::PowerDone { req, error });
                        });
                    }
                    AgentMsg::Uninstall { req } => {
                        // Removed for good (`crate::uninstall`): answer, then
                        // exit for the service to do the removing. Nothing is
                        // shown to the person at the computer.
                        let error = if demo { None } else { crate::uninstall::refusal_here() };
                        let leaving = error.is_none() && !demo;
                        match &error {
                            Some(e) => log::warn!("not uninstalled: {e}"),
                            None if demo => log::info!("demo: would uninstall the Farlink host now"),
                            None => log::warn!("uninstalling on the administrator's order"),
                        }
                        let done = AgentMsg::UninstallDone { req, error };
                        sink.send(Message::Text(serde_json::to_string(&done)?.into())).await?;
                        if leaving {
                            let _ = tokio::time::timeout(Duration::from_secs(2), sink.close()).await;
                            return Ok(Some(crate::uninstall::EXIT_UNINSTALL));
                        }
                    }
                    AgentMsg::UpdateAvailable { version, force } => {
                        if !force && (opts.no_update || !crate::version::is_newer(&version, crate::VERSION)) {
                            continue;
                        }
                        // The relay offers only while nobody is connected, but
                        // someone may have connected since: not now.
                        if !force && !agent.in_use.quiet(Duration::ZERO, Instant::now()) {
                            log::info!("update to {version} waits: someone is connected");
                            offer_waits = true;
                            continue;
                        }
                        let result = if opts.no_update {
                            Err(UpdateError::new(Some(version.clone()), "updates are switched off on this computer".into(), String::new()))
                        } else {
                            run_update(&cfg.server_url, force).await
                        };
                        heard = Instant::now(); // nothing was read meanwhile
                        match result {
                            Ok(Some(code)) => return Ok(Some(code)),
                            Ok(None) => {}
                            Err(e) => {
                                let msg = e.message(version);
                                sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ = heartbeat.tick() => {
                let sampler = sampler.clone();
                let stats = tokio::task::spawn_blocking(move || {
                    if demo { crate::sysstat::demo_stats() } else { sampler.lock().unwrap().sample() }
                })
                .await
                .ok();
                let hb = AgentMsg::Heartbeat { monitors: monitors.clone(), stats };
                sink.send(Message::Text(serde_json::to_string(&hb)?.into())).await?;
                // Not in the middle of someone's work: tried again on a later
                // heartbeat until nobody has been connected for a while.
                if !opts.no_update
                    && (offer_waits || last_update_check.elapsed() > UPDATE_CHECK)
                    && agent.in_use.quiet(UPDATE_QUIET, Instant::now())
                {
                    *last_update_check = Instant::now();
                    offer_waits = false;
                    let result = run_update(&cfg.server_url, false).await;
                    heard = Instant::now(); // nothing was read meanwhile
                    match result {
                        Ok(Some(code)) => return Ok(Some(code)),
                        Ok(None) => {}
                        Err(e) => {
                            let msg = e.message(String::new());
                            sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                        }
                    }
                }
            }
        }
    }
}

/// Keep the desktop open this long after the last preview (Windows screen
/// capture takes a moment to start; previews come every few seconds).
const PREVIEW_KEEP_OPEN: Duration = Duration::from_secs(60);

/// Answers [`AgentMsg::PreviewRequest`]s until the connection ends.
fn preview_worker(
    mut open: impl FnMut() -> Result<Box<dyn Desktop>>,
    rx: std::sync::mpsc::Receiver<(u32, Option<u8>)>,
    tx: tokio::sync::mpsc::UnboundedSender<AgentMsg>,
) {
    let mut desk: Option<Box<dyn Desktop>> = None;
    loop {
        let first = match rx.recv_timeout(PREVIEW_KEEP_OPEN) {
            Ok(r) => r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                desk = None;
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let pending: Vec<(u32, Option<u8>)> = std::iter::once(first).chain(rx.try_iter()).collect();
        if desk.is_none() {
            desk = open().map_err(|e| log::debug!("preview: {e:#}")).ok();
            // Never hold the screen duplication a session that starts right
            // after the previews needs (Windows: one per screen per process).
            if let Some(d) = desk.as_mut() {
                d.live_capture(false);
            }
        }
        // Requests for small pictures that piled up meanwhile all get the same
        // ones; each full-size screenshot is taken on its own.
        let mut small: Option<Vec<PreviewShot>> = None;
        for (req, full) in pending {
            let result = match (desk.as_mut(), full) {
                (None, _) => Ok(Vec::new()),
                (Some(d), Some(index)) => {
                    screenshot_shot(d.as_mut(), index).map(|s| s.into_iter().collect())
                }
                (Some(_), None) if small.is_some() => Ok(small.clone().unwrap()),
                (Some(d), None) => preview_shots(d.as_mut()).inspect(|s| small = Some(s.clone())),
            };
            let shots = result.unwrap_or_else(|e| {
                log::debug!("preview: {e:#}");
                desk = None; // e.g. the desktop switched; open it again next time
                Vec::new()
            });
            if tx.send(AgentMsg::Preview { req, shots }).is_err() {
                return;
            }
        }
    }
}

/// Small JPEG pictures of every monitor.
pub fn preview_shots(desk: &mut dyn Desktop) -> Result<Vec<PreviewShot>> {
    let _ = desk.changed(); // lets change-tracking capture (DXGI) take the newest picture
    let mut shots = Vec::new();
    for m in desk.monitors()? {
        let frame = desk.capture(&m)?;
        let (width, height, jpeg) = crate::codec::thumbnail_jpeg(&frame, PREVIEW_MAX, 70)?;
        shots.push(PreviewShot {
            index: m.index,
            width,
            height,
            jpeg: crate::util::base64_encode(&jpeg),
        });
    }
    Ok(shots)
}

/// One monitor at full size ("Take screenshot"); `None` if there is no such monitor.
pub fn screenshot_shot(desk: &mut dyn Desktop, index: u8) -> Result<Option<PreviewShot>> {
    let _ = desk.changed();
    let Some(m) = desk.monitors()?.into_iter().find(|m| m.index == index) else {
        return Ok(None);
    };
    let frame = desk.capture(&m)?;
    let (data, _) = crate::codec::screenshot_image(&frame)?;
    Ok(Some(PreviewShot {
        index,
        width: frame.width,
        height: frame.height,
        jpeg: crate::util::base64_encode(&data),
    }))
}

/// An update that did not work, as told to the relay.
#[derive(Debug)]
pub struct UpdateError {
    /// The version it tried to install, when known.
    pub version: Option<String>,
    /// One line for the list ("update failed: …").
    pub error: String,
    /// The whole story for the relay's logs.
    pub log: String,
}

impl UpdateError {
    fn new(version: Option<String>, error: String, log: String) -> UpdateError {
        log::warn!(
            "update{} failed: {error}",
            version
                .as_deref()
                .map(|v| format!(" to {v}"))
                .unwrap_or_default()
        );
        UpdateError {
            version,
            error,
            log,
        }
    }

    /// [`AgentMsg::UpdateFailed`]; `asked` = the version the relay asked for.
    pub fn message(self, asked: String) -> AgentMsg {
        AgentMsg::UpdateFailed {
            version: self.version.filter(|v| !v.is_empty()).unwrap_or(asked),
            error: self.error,
            log: self.log,
        }
    }
}

/// Update to the published version (`force`: even if not newer). Returns
/// [`EXIT_UPDATED`] after installing it.
pub async fn run_update(server: &str, force: bool) -> Result<Option<i32>, UpdateError> {
    let server = server.to_string();
    let job = tokio::task::spawn_blocking(move || {
        let app = "farlink-host";
        let target = current_target();
        let mut wanted = None;
        let result = (|| {
            let Some(info) = crate::update::published(&server, app, target)? else {
                if force {
                    bail!("the server has no {app} for {target}");
                }
                return Ok(None);
            };
            wanted = Some(info.version.clone());
            if info.version == crate::VERSION
                || (!force && !crate::version::is_newer(&info.version, crate::VERSION))
            {
                if force {
                    bail!("already running {}", info.version);
                }
                return Ok(None);
            }
            crate::update::install(&server, app, &info).map(Some)
        })();
        result.map_err(|e| {
            let log = crate::update::failure_report(&server, app, wanted.as_deref(), force, &e);
            UpdateError::new(wanted, format!("{e:#}"), log)
        })
    });
    match job.await {
        Ok(Ok(Some(v))) => {
            log::info!("updated to {v}, restarting");
            Ok(Some(EXIT_UPDATED))
        }
        Ok(Ok(None)) => Ok(None),
        Ok(Err(e)) => Err(e),
        Err(e) => Err(UpdateError::new(None, format!("{e}"), String::new())),
    }
}

/// One viewing session: connect the session socket and stream pictures.
/// Starts through the relay; when the relay allows it, a direct connection
/// to the viewer is tried meanwhile and used once it works (see
/// [`crate::direct`]). The relay socket stays the authority either way:
/// mode switches and the end of the session only ever come from it.
/// `shell`: the relay opened it for the administrator (remote shell allowed).
/// `on_viewing`: tells the person here (see [`OnViewing`]).
#[allow(clippy::too_many_arguments)]
pub async fn run_session(
    server: String,
    machine_id: String,
    secret: String,
    session_id: String,
    view_only: bool,
    shell: bool,
    counts_as_use: bool,
    on_viewing: Option<OnViewing>,
    demo: bool,
) -> Result<()> {
    let url = ws_url(
        &server,
        &format!(
            "/ws/host-session/{}?machine={}&secret={}",
            url_encode(&session_id),
            url_encode(&machine_id),
            url_encode(&secret)
        ),
    );
    let (ws, _) = crate::dns::ws_connect(url.as_str())
        .await
        .context("opening session")?;
    let (mut sink, mut stream) = ws.split();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<SessionMsg>();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Message>(32);
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    // Copied text both ways (control sessions only).
    let clip = Arc::new(std::sync::Mutex::new(ClipboardSync::for_host(demo)));
    let clip_view_only = Arc::new(AtomicBool::new(view_only));
    {
        let (clip, tx, vo, stop) = (
            clip.clone(),
            out_tx.clone(),
            clip_view_only.clone(),
            stop.clone(),
        );
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || crate::clipboard::poll_loop(clip, tx, vo, stop))?;
    }
    // What happens here is reported to the relay's audit log, always on the
    // relay socket: on the direct path the relay can't see it.
    let (audit_tx, mut audit_rx) = tokio::sync::mpsc::unbounded_channel();
    let tap = Arc::new(AuditTap::new(audit_tx));
    let mut audit_input = tokio::time::interval(AUDIT_INPUT_EVERY);
    audit_input.tick().await;
    // How the picture goes, for the audit log (to diagnose slow connections).
    let mut stream_tally = crate::stream_test::Tally::new(std::time::Instant::now());
    let mut viewer = ViewerInput {
        tap: tap.clone(),
        view_only,
        clip,
        clip_view_only,
        files: crate::files::FileService::default(),
        shell: crate::shell::ShellService::new(shell),
        audio: crate::audio::AudioService::new(demo),
        file_out: out_tx.clone(),
        cmd_tx: cmd_tx.clone(),
    };
    // The viewer's messages are handled in their own task, in order. Their
    // answers go into `out_tx`, which only this loop empties: awaited here,
    // a full channel (pictures) would stop the loop for good.
    let (to_viewer_input, mut viewer_rx) = tokio::sync::mpsc::unbounded_channel::<FromViewer>();
    let viewer_task = tokio::spawn(async move {
        while let Some(m) = viewer_rx.recv().await {
            match m {
                FromViewer::Text(m) => viewer.message(m).await,
                FromViewer::Binary(b) => viewer.binary(&b).await,
                FromViewer::ViewOnly(v) => viewer.set_view_only(v),
            }
        }
    });
    let viewer = to_viewer_input;
    std::thread::Builder::new()
        .name("screen".into())
        .spawn(move || {
            screen_loop(
                demo,
                view_only,
                counts_as_use,
                on_viewing,
                cmd_rx,
                out_tx,
                stop2,
            )
        })?;
    let (mut direct, mut direct_events) = crate::direct::DirectState::new(false);
    let mut relay_ping = tokio::time::interval(crate::direct::RELAY_PING);
    // Back on the relay: pictures sent on the broken path are lost, so the
    // screen thread forgets them (flow control) and sends everything again.
    let fell_back = |cmd_tx: &std::sync::mpsc::Sender<SessionMsg>| {
        let _ = cmd_tx.send(SessionMsg::PathSwitch { direct: false });
    };
    let result = async {
        loop {
            tokio::select! {
                _ = relay_ping.tick() => sink.send(Message::Ping(Default::default())).await?,
                Some(action) = audit_rx.recv() => sink.send(crate::direct::json(&SessionMsg::Audit { action })).await?,
                _ = audit_input.tick() => {
                    if let Some(action) = tap.take_input() {
                        sink.send(crate::direct::json(&SessionMsg::Audit { action })).await?;
                    }
                    if let Some(s) = stream_tally.take(std::time::Instant::now(), false) {
                        let action = crate::audit::Action::Stream(s);
                        sink.send(crate::direct::json(&SessionMsg::Audit { action })).await?;
                    }
                }
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => {
                        let Ok(m) = serde_json::from_str::<SessionMsg>(&t) else { continue };
                        // Only the relay ends sessions, switches modes and arranges the direct path.
                        match m {
                            SessionMsg::Closed { .. } => break,
                            SessionMsg::DirectInfo { stun_port, stun_servers } => direct.allowed(&server, stun_port, stun_servers),
                            SessionMsg::DirectOffer { fp, addrs, hard_nat, attempt } => {
                                // A newer attempt from the viewer replaces a direct path we still had.
                                if let Some(m) = direct.offer(fp, addrs, hard_nat, attempt) {
                                    sink.send(crate::direct::json(&m)).await?;
                                    fell_back(&cmd_tx);
                                }
                            }
                            SessionMsg::PathSwitch { direct: d } => {
                                if let Some(m) = direct.peer_switched(d) {
                                    sink.send(crate::direct::json(&m)).await?;
                                    fell_back(&cmd_tx);
                                }
                            }
                            SessionMsg::SetViewOnly { view_only: v } => {
                                let _ = viewer.send(FromViewer::ViewOnly(v));
                            }
                            m => {
                                if let SessionMsg::Quality { quality } = &m {
                                    stream_tally.quality(quality);
                                }
                                let _ = viewer.send(FromViewer::Text(m));
                            }
                        }
                    }
                    Some(Ok(Message::Binary(b))) => { let _ = viewer.send(FromViewer::Binary(b.to_vec())); }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(e)) => return Err(e.into()),
                    _ => {}
                },
                msg = direct.recv() => match msg {
                    Ok(Message::Text(t)) => {
                        if let Ok(m) = serde_json::from_str::<SessionMsg>(&t)
                            && !relay_only(&m)
                        {
                            if let SessionMsg::Quality { quality } = &m {
                                stream_tally.quality(quality);
                            }
                            let _ = viewer.send(FromViewer::Text(m));
                        }
                    }
                    Ok(Message::Binary(b)) => { let _ = viewer.send(FromViewer::Binary(b.to_vec())); }
                    Ok(_) => {}
                    Err(e) => {
                        log::info!("direct connection lost: {e:#}");
                        if let Some(m) = direct.broken() {
                            sink.send(crate::direct::json(&m)).await?;
                            fell_back(&cmd_tx);
                        }
                    }
                },
                Some(ev) = direct_events.recv() => {
                    let say = match ev {
                        crate::direct::Event::Bound(n, ep) => direct.bound(n, ep),
                        crate::direct::Event::Linked(n, link) => direct.linked(n, link),
                        crate::direct::Event::Retry(_) | crate::direct::Event::NoAnswer(_) => None, // the viewer's business
                    };
                    if let Some(m) = say {
                        sink.send(crate::direct::json(&m)).await?;
                    }
                }
                out = out_rx.recv() => match out {
                    Some(m) => {
                        tap.answer(&m);
                        let was_direct = direct.remote().is_some();
                        stream_tally.sent(&m, direct.remote(), direct.why_not());
                        // The relay can't read `Timing` on the direct path: tell it the round trip.
                        let latency = match &m {
                            Message::Text(t) if was_direct && t.as_str().starts_with(r#"{"t":"timing""#) => {
                                match serde_json::from_str(t.as_str()) {
                                    Ok(SessionMsg::Timing { rtt_ms: Some(rtt_ms), .. }) => Some(SessionMsg::Latency { rtt_ms }),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        for m in direct.send(m).await {
                            sink.send(m).await?;
                        }
                        if let Some(l) = latency
                            && direct.remote().is_some()
                        {
                            sink.send(crate::direct::json(&l)).await?;
                        }
                        if was_direct && direct.remote().is_none() {
                            fell_back(&cmd_tx);
                        }
                    }
                    None => break,
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    stop.store(true, Ordering::Relaxed);
    // Ends the viewer task: running commands stop, open files close.
    drop(viewer);
    viewer_task.abort();
    direct.broken();
    // The last reports (the relay still listens for a moment after the end).
    audit_rx.close();
    let mut last: Vec<_> = std::iter::from_fn(|| audit_rx.try_recv().ok()).collect();
    last.extend(tap.take_input());
    last.extend(
        stream_tally
            .take(std::time::Instant::now(), true)
            .map(crate::audit::Action::Stream),
    );
    for action in last {
        if sink
            .send(crate::direct::json(&SessionMsg::Audit { action }))
            .await
            .is_err()
        {
            break;
        }
    }
    let _ = sink.close().await;
    result
}

/// How often mouse and keyboard use is reported ([`crate::audit::Action::Input`]).
const AUDIT_INPUT_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What a file request was, until its answer goes out.
enum FileAsked {
    Upload { size: u64 },
    Download { path: String },
    Mkdir,
}

/// Turns what the viewer asks and what this helper answers into
/// [`crate::audit::Action`]s for the relay (see `run_session`). Only counts
/// and names: never typed text, copied text, file contents or output.
struct AuditTap {
    tx: tokio::sync::mpsc::UnboundedSender<crate::audit::Action>,
    files: std::sync::Mutex<std::collections::HashMap<u32, FileAsked>>,
    commands: std::sync::Mutex<std::collections::HashMap<u32, std::time::Instant>>,
    input: std::sync::Mutex<crate::audit::InputTally>,
}

impl AuditTap {
    fn new(tx: tokio::sync::mpsc::UnboundedSender<crate::audit::Action>) -> AuditTap {
        AuditTap {
            tx,
            files: Default::default(),
            commands: Default::default(),
            input: Default::default(),
        }
    }

    fn report(&self, a: crate::audit::Action) {
        let _ = self.tx.send(a);
    }

    /// A request from the viewer that will be carried out (control session).
    fn asked(&self, m: &SessionMsg, shell: &crate::shell::ShellService) {
        use crate::audit::Action;
        match m {
            SessionMsg::FsUpload { req, size, .. } => {
                self.files
                    .lock()
                    .unwrap()
                    .insert(*req, FileAsked::Upload { size: *size });
            }
            SessionMsg::FsDownload { req, path } => {
                self.files
                    .lock()
                    .unwrap()
                    .insert(*req, FileAsked::Download { path: path.clone() });
            }
            SessionMsg::FsMkdir { req, .. } => {
                self.files.lock().unwrap().insert(*req, FileAsked::Mkdir);
            }
            SessionMsg::ShellRun {
                req,
                command,
                powershell,
            } if shell.allowed() && !command.trim().is_empty() => {
                let kind = match crate::shell::Shell::here(*powershell) {
                    crate::shell::Shell::Sh => "sh",
                    crate::shell::Shell::Cmd => "cmd",
                    crate::shell::Shell::PowerShell => "powershell",
                };
                self.commands
                    .lock()
                    .unwrap()
                    .insert(*req, std::time::Instant::now());
                self.report(Action::Command {
                    req: *req,
                    command: command.clone(),
                    shell: kind.into(),
                    cwd: shell.cwd(),
                });
            }
            SessionMsg::Clipboard { text } => self.report(Action::ClipboardIn {
                chars: text.chars().count(),
            }),
            SessionMsg::Input { event } => {
                if matches!(event, crate::proto::InputEvent::CtrlAltDel) {
                    self.report(Action::CtrlAltDel);
                }
                self.input.lock().unwrap().count(event);
            }
            _ => {}
        }
    }

    /// A message on its way to the viewer: the answers that finish a request.
    fn answer(&self, m: &Message) {
        use crate::audit::Action;
        let Message::Text(t) = m else { return };
        let t = t.as_str();
        let wanted = [
            r#"{"t":"fs_done""#,
            r#"{"t":"fs_begin""#,
            r#"{"t":"shell_done""#,
            r#"{"t":"clipboard""#,
        ];
        if !wanted.iter().any(|w| t.starts_with(w)) {
            return;
        }
        match serde_json::from_str::<SessionMsg>(t) {
            Ok(SessionMsg::FsDone { req, path, error }) => {
                match self.files.lock().unwrap().remove(&req) {
                    Some(FileAsked::Upload { size }) => {
                        self.report(Action::Upload { path, size, error })
                    }
                    Some(FileAsked::Download { path }) => self.report(Action::Download {
                        path,
                        size: None,
                        error,
                    }),
                    Some(FileAsked::Mkdir) => self.report(Action::Mkdir { path, error }),
                    None => {}
                }
            }
            Ok(SessionMsg::FsBegin { req, size, .. }) => {
                if let Some(FileAsked::Download { path }) = self.files.lock().unwrap().remove(&req)
                {
                    self.report(Action::Download {
                        path,
                        size: Some(size),
                        error: None,
                    });
                }
            }
            Ok(SessionMsg::ShellDone {
                req, code, error, ..
            }) => {
                if let Some(t0) = self.commands.lock().unwrap().remove(&req) {
                    self.report(Action::CommandDone {
                        req,
                        code,
                        error,
                        secs: t0.elapsed().as_secs(),
                    });
                }
            }
            Ok(SessionMsg::Clipboard { text }) => self.report(Action::ClipboardOut {
                chars: text.chars().count(),
            }),
            _ => {}
        }
    }

    /// Mouse and keyboard use since the last call, if any.
    fn take_input(&self) -> Option<crate::audit::Action> {
        self.input.lock().unwrap().take()
    }
}

/// Messages only the relay may send: never taken from the direct path.
fn relay_only(m: &SessionMsg) -> bool {
    matches!(
        m,
        SessionMsg::Closed { .. }
            | SessionMsg::SetViewOnly { .. }
            | SessionMsg::ViewMode { .. }
            | SessionMsg::DirectInfo { .. }
            | SessionMsg::DirectOffer { .. }
            | SessionMsg::PathSwitch { .. }
            | SessionMsg::Hello { .. }
            | SessionMsg::Audit { .. }
            | SessionMsg::Latency { .. }
    )
}

/// To the task that handles what the viewer sends (see `run_session`).
enum FromViewer {
    Text(SessionMsg),
    Binary(Vec<u8>),
    /// The relay switched the session's mode.
    ViewOnly(bool),
}

/// What the viewer sends, from either path. The helper checks the mode
/// itself: on the direct path the relay can't.
struct ViewerInput {
    /// Reports for the relay's audit log.
    tap: Arc<AuditTap>,
    view_only: bool,
    clip: Arc<std::sync::Mutex<ClipboardSync>>,
    clip_view_only: Arc<AtomicBool>,
    files: crate::files::FileService,
    shell: crate::shell::ShellService,
    /// The computer's sound, while the viewer wants it.
    audio: crate::audio::AudioService,
    file_out: tokio::sync::mpsc::Sender<Message>,
    cmd_tx: std::sync::mpsc::Sender<SessionMsg>,
}

impl ViewerInput {
    fn set_view_only(&mut self, v: bool) {
        self.view_only = v;
        self.clip_view_only.store(v, Ordering::Relaxed);
        if v {
            self.shell.stop(None); // watching only: nothing runs
        }
        let _ = self.cmd_tx.send(SessionMsg::SetViewOnly { view_only: v });
    }

    async fn message(&mut self, m: SessionMsg) {
        if matches!(m, SessionMsg::Audit { .. }) {
            return; // the relay's business, never the viewer's
        }
        if !self.view_only {
            self.tap.asked(&m, &self.shell);
        }
        if let SessionMsg::Audio { on } = m {
            self.audio.set(on, &self.file_out);
            return;
        }
        if let SessionMsg::Clipboard { text } = m {
            // Done before later messages go on, so the Ctrl+V that follows
            // pastes this text.
            if !self.view_only {
                let clip = self.clip.clone();
                let _ =
                    tokio::task::spawn_blocking(move || clip.lock().unwrap().receive(text)).await;
            }
            return;
        }
        if m.is_file_request() {
            // Files only in control sessions (the relay checks too).
            if !self.view_only {
                self.files.handle(m, &self.file_out).await;
            }
            return;
        }
        if m.is_shell_request() {
            // Control sessions of the administrator only (the relay checks too).
            if !self.view_only {
                self.shell.handle(m, &self.file_out).await;
            }
            return;
        }
        // Input is dropped by the screen thread while view-only.
        let _ = self.cmd_tx.send(m);
    }

    async fn binary(&mut self, b: &[u8]) {
        if !self.view_only
            && let Some((c, data)) = crate::proto::FileChunk::decode(b)
            && let Some(reply) = self.files.chunk(c, data)
        {
            let _ = self.file_out.send(crate::direct::json(&reply)).await;
        }
    }
}

/// Called by the screen thread with the session's view-only when the person
/// at this computer should be told that someone is watching (or now also
/// using) the screen: [`crate::notice::SessionNotice`] decides when.
/// Dropped when the session's screen thread ends (the viewer disconnected),
/// which takes a notice still on screen away.
pub type OnViewing = Box<dyn FnMut(bool) + Send>;

/// Capture + encode loop on its own thread (screen APIs are not async).
/// `counts_as_use`: the viewer's input is someone using this computer
/// (`crate::activity::counts_as_use`), so the activity meter sees it.
pub fn screen_loop(
    demo: bool,
    view_only: bool,
    counts_as_use: bool,
    on_viewing: Option<OnViewing>,
    rx: std::sync::mpsc::Receiver<SessionMsg>,
    tx: tokio::sync::mpsc::Sender<Message>,
    stop: Arc<AtomicBool>,
) {
    run_screen_for(
        &|| desktop(demo),
        view_only,
        counts_as_use,
        on_viewing,
        rx,
        tx,
        stop,
    )
}

/// [`screen_loop`] with the desktop to use (`open` is called again when the
/// screen stops working, e.g. after a desktop switch).
pub fn run_screen(
    open: &dyn Fn() -> Result<Box<dyn Desktop>>,
    view_only: bool,
    rx: std::sync::mpsc::Receiver<SessionMsg>,
    tx: tokio::sync::mpsc::Sender<Message>,
    stop: Arc<AtomicBool>,
) {
    run_screen_for(open, view_only, false, None, rx, tx, stop)
}

/// [`run_screen`]; `counts_as_use`: the input injected for this viewer is
/// left for the activity meter to see (a person, not an administrator).
pub fn run_screen_for(
    open: &dyn Fn() -> Result<Box<dyn Desktop>>,
    mut view_only: bool,
    counts_as_use: bool,
    mut on_viewing: Option<OnViewing>,
    rx: std::sync::mpsc::Receiver<SessionMsg>,
    tx: tokio::sync::mpsc::Sender<Message>,
    stop: Arc<AtomicBool>,
) {
    // An administrator's input must not look like the person here working.
    let note_injected = || {
        if !counts_as_use {
            crate::activity::note_injected();
        }
    };
    let send_json = |m: &SessionMsg| {
        tx.blocking_send(Message::Text(serde_json::to_string(m).unwrap().into()))
            .is_ok()
    };
    let mut desk = match open() {
        Ok(d) => d,
        Err(e) => {
            send_json(&SessionMsg::Notice {
                text: format!("Cannot show this screen: {e:#}"),
            });
            // No screen (e.g. nobody signed in to an X11 desktop): the
            // session still goes live without monitors, so the shell and
            // files work (viewers wait for the hello before using them).
            send_json(&SessionMsg::Hello {
                hostname: hostname(),
                os: os_label(),
                version: crate::VERSION.into(),
                monitors: Vec::new(),
                view_only,
                video: false,
                audio: false,
            });
            return;
        }
    };
    let mut monitors = desk.monitors().unwrap_or_default();
    if !send_json(&SessionMsg::Hello {
        hostname: hostname(),
        os: os_label(),
        version: crate::VERSION.into(),
        monitors: monitors.clone(),
        view_only,
        video: true,
        audio: true,
    }) {
        return;
    }
    let mut notice = crate::notice::SessionNotice::new(Instant::now());
    let mut quality = Quality::default();
    // The viewer answers the hello with its quality choice; wait for it
    // briefly so the first (largest) picture is already the right size.
    match rx.recv_timeout(Duration::from_millis(1500)) {
        Ok(SessionMsg::Quality { quality: q }) => quality = q.clamped(),
        Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
    }
    let mut encoders: Vec<MonitorEncoder> =
        monitors.iter().map(|_| MonitorEncoder::default()).collect();
    // Last full-size picture per monitor: unchanged screens are not scaled or encoded.
    let mut prev_raw: Vec<Option<Frame>> = monitors.iter().map(|_| None).collect();
    // When each monitor's picture last changed (rough parts are sharpened after a pause).
    let mut last_change: Vec<Instant> = monitors.iter().map(|_| Instant::now()).collect();
    // Monitors the viewer has on screen (None = all).
    let mut watch: Option<Vec<u8>> = None;
    // Told to the desktop (`Desktop::live_capture`): someone watches a screen.
    let mut live = true;
    let mut idle = IdleTracker::new(Instant::now());
    let mut pace = AutoPace::new(Instant::now(), &quality);
    let mut seq: u32 = 0;
    let mut flow = FlowControl::new(Instant::now());
    let mut timing = TimingStats::default();
    let mut spare = SpareCpu::new(Instant::now());
    let mut last_monitor_check = Instant::now();
    let mut errors = 0u32;
    // When to look at the screen next. Until then the thread waits for
    // viewer messages, so input is applied the moment it arrives.
    let mut next_look = Instant::now();
    let mut last_look = Instant::now() - Duration::from_secs(1);
    let mut pointer = PointerSender::default();
    let mut last_input: Option<Instant> = None;
    // "Colour optimised": the screen's own colours, learned as pictures go by.
    let mut learner = crate::palette::PaletteLearner::default();
    // The palette was replaced: the viewer's picture was drawn with the old
    // one, so everything is sent again once the screen is still.
    let mut repaint_for_palette = false;

    // Keys and buttons pressed here and not let go yet: released when input
    // may have been lost (direct path broke), the session turns view-only,
    // or it ends, so nothing stays stuck down on this computer.
    let mut held = HeldInput::default();
    // (A closure so every way out of the loop ends up below.)
    let mut session = || {
        while !stop.load(Ordering::Relaxed) {
            loop {
                let now = Instant::now();
                let msg = if now >= next_look {
                    match rx.try_recv() {
                        Ok(m) => m,
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                    }
                } else {
                    match rx.recv_timeout(next_look - now) {
                        Ok(m) => m,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                };
                match msg {
                    SessionMsg::Quality { quality: q } => {
                        let was_video = quality.codec == Codec::Video;
                        quality = q.clamped();
                        if quality.codec == Codec::Video && !was_video {
                            pace.go_fast(&quality);
                        }
                        encoders.iter_mut().for_each(|e| e.reset());
                        prev_raw.iter_mut().for_each(|p| *p = None);
                    }
                    SessionMsg::SetViewOnly { view_only: v } => {
                        view_only = v;
                        if v {
                            // Its let-go would be dropped from now on.
                            release_held(desk.as_mut(), &monitors, &mut held, counts_as_use);
                        }
                    }
                    SessionMsg::Input { event } => {
                        let now = Instant::now();
                        idle.activity(now);
                        if !view_only {
                            last_input = Some(now);
                            held.note(&event);
                            note_injected();
                            if let Err(e) = desk.input(&monitors, &event) {
                                log::debug!("input: {e}");
                            }
                        }
                        next_look = next_look.min(after_input(now, last_look));
                    }
                    SessionMsg::Ack { seq: s } => flow.acked(s, Instant::now()),
                    // (From `run_session`.) The direct path broke: pictures on it
                    // are lost, so don't wait for their acks; send everything again.
                    SessionMsg::PathSwitch { direct: false } => {
                        // Input on its way was lost too, maybe a key's let-go.
                        release_held(desk.as_mut(), &monitors, &mut held, counts_as_use);
                        flow.forget_in_flight();
                        encoders.iter_mut().for_each(|e| e.reset());
                        prev_raw.iter_mut().for_each(|p| *p = None);
                        pointer.resend();
                    }
                    SessionMsg::Refresh => {
                        encoders.iter_mut().for_each(|e| e.reset());
                        prev_raw.iter_mut().for_each(|p| *p = None);
                        pointer.resend();
                    }
                    SessionMsg::Watch { monitors: w } => {
                        // Screens that come back into view get a complete picture.
                        for (i, m) in monitors.iter().enumerate() {
                            let was = watch.as_ref().is_none_or(|v| v.contains(&m.index));
                            if !was && w.contains(&m.index) {
                                encoders[i].reset();
                                prev_raw[i] = None;
                            }
                        }
                        watch = Some(w);
                        idle.activity(Instant::now());
                    }
                    SessionMsg::PointerMode { local } => {
                        // Only if this system can tell where the pointer is.
                        let on = local && desk.pointer().is_some();
                        if on != pointer.on {
                            pointer = PointerSender {
                                on,
                                ..PointerSender::default()
                            };
                            desk.set_pointer_in_picture(!on);
                            // Pictures with / without the pointer drawn in.
                            encoders.iter_mut().for_each(|e| e.reset());
                            prev_raw.iter_mut().for_each(|p| *p = None);
                        }
                    }
                    _ => {}
                }
            }
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let start = Instant::now();
            // Watching a screen: the person here is told.
            let watching = watch.as_ref().is_none_or(|w| !w.is_empty()) && !monitors.is_empty();
            // Shell / files / assistant sessions watch no screen: they must
            // not hold the screen duplication a session showing it needs.
            if watching != live {
                live = watching;
                desk.live_capture(live);
            }
            if let Some(tell) = on_viewing.as_mut()
                && let Some(v) = notice.due(start, watching, view_only)
            {
                tell(v);
            }

            if last_monitor_check.elapsed() > Duration::from_secs(3) {
                last_monitor_check = Instant::now();
                if let Ok(now) = desk.monitors()
                    && now != monitors
                {
                    monitors = now;
                    encoders = monitors.iter().map(|_| MonitorEncoder::default()).collect();
                    prev_raw = monitors.iter().map(|_| None).collect();
                    last_change = monitors.iter().map(|_| Instant::now()).collect();
                    if !send_json(&SessionMsg::Monitors {
                        monitors: monitors.clone(),
                    }) {
                        return;
                    }
                }
            }

            // The pointer goes on its own, small and quick, whatever the pictures do.
            let moved = pointer.step(desk.as_mut(), start);
            if !moved.is_empty() {
                idle.activity(start);
                if !moved.iter().all(send_json) {
                    return;
                }
            }

            // Flow control: only so many pictures on the way (see `FlowControl`).
            if !flow.can_send(start) {
                next_look = start + Duration::from_millis(5);
                continue;
            }

            let optimised = quality.color == crate::quality::ColorDepth::Optimized
                && quality.codec != crate::quality::Codec::Jpeg;
            if optimised {
                repaint_for_palette |= learner.step(start);
                if repaint_for_palette
                    && last_change
                        .iter()
                        .all(|t| t.elapsed() >= PALETTE_REPAINT_AFTER)
                {
                    repaint_for_palette = false;
                    encoders.iter_mut().for_each(|e| e.reset());
                    prev_raw.iter_mut().for_each(|p| *p = None);
                    idle.activity(start); // look now, not at the idle pace
                }
            } else {
                repaint_for_palette = false;
            }

            // Auto quality: parts first sent as rough JPEG (photos, video) are
            // sent again sharp once that screen has been still for a moment.
            let mut refined = false;
            for (i, m) in monitors.iter().enumerate() {
                if watch.as_ref().is_some_and(|w| !w.contains(&m.index))
                    || !encoders[i].needs_refine()
                    || last_change[i].elapsed() < REFINE_AFTER
                {
                    continue;
                }
                seq = seq.wrapping_add(1).max(1);
                match encoders[i].refine(&quality, m.index, seq) {
                    Ok(msgs) => {
                        for msg in msgs {
                            refined = true;
                            if tx.blocking_send(Message::Binary(msg.into())).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => log::warn!("encode: {e}"),
                }
            }
            if refined {
                flow.sent(seq, Instant::now());
                next_look = Instant::now();
                continue; // flow control first, then look at the screen again
            }

            // Nothing changed on screen (X11 tells us), and no safety re-check is
            // due: don't even read the screen.
            let now = Instant::now();
            // After a reset (new palette, refresh...) the next picture is sent whole.
            let reset = monitors
                .iter()
                .zip(&encoders)
                .any(|(m, e)| e.is_reset() && watch.as_ref().is_none_or(|w| w.contains(&m.index)));
            // On Windows `changed()` is where DXGI copies the new picture off
            // the graphics card: part of the capture time.
            let t_look = Instant::now();
            let changed = desk.changed() || reset;
            let look_time = t_look.elapsed();
            if !changed && !idle.recheck_due(now) {
                pace.step(now, &quality, &mut flow);
                let regular = idle.interval(pace.regular(&quality), now);
                next_look = next_after(
                    start,
                    look_interval(
                        regular,
                        last_input.map(|t| now.duration_since(t)),
                        None,
                        Duration::ZERO,
                    ),
                    &pointer,
                );
                continue;
            }
            idle.checked(now);
            last_look = now;

            seq = seq.wrapping_add(1).max(1);
            let mut sent_any = false;
            let (mut capture_time, mut encode_time) = (look_time, Duration::ZERO);
            for (i, m) in monitors.iter().enumerate() {
                if watch.as_ref().is_some_and(|w| !w.contains(&m.index)) {
                    continue; // nobody is looking at this screen
                }
                let t_capture = Instant::now();
                let captured = desk.capture(m);
                capture_time += t_capture.elapsed();
                let t_encode = Instant::now();
                let frame = match captured {
                    Ok(f) => {
                        errors = 0;
                        f
                    }
                    Err(e) => {
                        errors += 1;
                        log::debug!("capture: {e}");
                        if errors > 10 {
                            std::thread::sleep(Duration::from_millis(500));
                            if let Ok(mut d) = open() {
                                d.set_pointer_in_picture(!pointer.on);
                                desk = d;
                                pointer.resend();
                            }
                            errors = 0;
                        }
                        continue;
                    }
                };
                let prepared = if quality.scale_pct >= 100 {
                    frame // nothing to prepare (colours are reduced per part); the encoder skips unchanged parts itself
                } else {
                    if prev_raw[i].as_ref() == Some(&frame) {
                        continue; // identical picture: skip scaling and compression
                    }
                    let prepared = prepare(&frame, &quality);
                    prev_raw[i] = Some(frame);
                    prepared
                };
                encoders[i].tight = flow.far() || spare.check(now);
                if optimised {
                    learner.observe(&prepared, start);
                    if learner.palette().is_none() {
                        learner.step(start); // the first palette, before the first picture
                    }
                    encoders[i].palette = learner.palette();
                } else {
                    encoders[i].palette = None;
                }
                let encoded = encoders[i].encode(prepared, &quality, m.index, seq);
                encode_time += t_encode.elapsed();
                match encoded {
                    Ok(msgs) => {
                        if !msgs.is_empty() {
                            last_change[i] = Instant::now();
                        }
                        for msg in msgs {
                            sent_any = true;
                            if tx.blocking_send(Message::Binary(msg.into())).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => log::warn!("encode: {e}"),
                }
            }
            if sent_any {
                flow.sent(seq, Instant::now());
                idle.activity(Instant::now());
                timing.picture(capture_time, encode_time);
                pace.picture(capture_time + encode_time);
                let pace_fps = quality.auto_fps.then(|| pace.pictures_per_second(&quality));
                if let Some(t) = timing.report(Instant::now(), &mut flow, pace_fps)
                    && !send_json(&t)
                {
                    return;
                }
            }
            let now = Instant::now();
            pace.step(now, &quality, &mut flow);
            let regular = idle.interval(pace.regular(&quality), now);
            let interval = look_interval(
                regular,
                last_input.map(|t| now.duration_since(t)),
                Some(now.duration_since(start)),
                pace.burst_gap(&quality),
            );
            next_look = next_after(start, interval, &pointer);
        }
    };
    session();
    release_held(desk.as_mut(), &monitors, &mut held, counts_as_use);
}

/// Keys and mouse buttons the viewer pressed and has not let go of yet.
#[derive(Default, Debug)]
pub struct HeldInput {
    keys: Vec<String>,
    buttons: Vec<crate::proto::MouseButton>,
    /// Where the pointer last was (monitor, x, y), to let buttons go there.
    at: Option<(u8, f32, f32)>,
}

impl HeldInput {
    pub fn note(&mut self, ev: &crate::proto::InputEvent) {
        use crate::proto::InputEvent;
        match ev {
            InputEvent::Key { key, down: true } => {
                if !self.keys.contains(key) {
                    self.keys.push(key.clone());
                }
            }
            InputEvent::Key { key, down: false } => self.keys.retain(|k| k != key),
            InputEvent::MouseMove { mon, x, y } => self.at = Some((*mon, *x, *y)),
            InputEvent::MouseButton {
                mon,
                x,
                y,
                button,
                down,
            } => {
                self.at = Some((*mon, *x, *y));
                self.buttons.retain(|b| b != button);
                if *down {
                    self.buttons.push(*button);
                }
            }
            _ => {}
        }
    }

    /// The let-go events for everything still held (newest first), and
    /// forget it.
    pub fn release(&mut self) -> Vec<crate::proto::InputEvent> {
        use crate::proto::InputEvent;
        let (mon, x, y) = self.at.unwrap_or((0, 0.5, 0.5));
        let buttons = self
            .buttons
            .drain(..)
            .rev()
            .map(|button| InputEvent::MouseButton {
                mon,
                x,
                y,
                button,
                down: false,
            });
        let keys = self
            .keys
            .drain(..)
            .rev()
            .map(|key| InputEvent::Key { key, down: false });
        buttons.chain(keys).collect()
    }
}

/// Let go of everything still held on this computer.
fn release_held(
    desk: &mut dyn Desktop,
    monitors: &[MonitorInfo],
    held: &mut HeldInput,
    counts_as_use: bool,
) {
    for ev in held.release() {
        log::debug!("letting go of {ev:?}");
        if !counts_as_use {
            crate::activity::note_injected();
        }
        if let Err(e) = desk.input(monitors, &ev) {
            log::debug!("input: {e}");
        }
    }
}

/// Is the computer mostly idle? Then lossless parts are compressed harder
/// for every viewer, not just far ones: smaller pictures for CPU nobody uses.
/// Measured every [`Self::EVERY`]; on below [`Self::ON_BELOW`] % busy, off
/// again only above [`Self::OFF_ABOVE`] %, so the extra work our own
/// compression adds does not switch it straight back off.
struct SpareCpu {
    load: crate::sysstat::CpuLoad,
    cores: usize,
    next: Instant,
    spare: bool,
}

impl SpareCpu {
    const EVERY: Duration = Duration::from_secs(2);
    const ON_BELOW: f32 = 40.0;
    const OFF_ABOVE: f32 = 70.0;
    /// Fewer cores than this: always quick compression (parts are encoded in parallel).
    const MIN_CORES: usize = 4;

    fn new(now: Instant) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let mut load = crate::sysstat::CpuLoad::default();
        load.busy(); // first reading
        SpareCpu {
            load,
            cores,
            next: now + Self::EVERY,
            spare: false,
        }
    }

    fn check(&mut self, now: Instant) -> bool {
        if now >= self.next {
            self.next = now + Self::EVERY;
            if let Some(busy) = self.load.busy() {
                self.spare = Self::decide(self.spare, busy, self.cores);
            }
        }
        self.spare
    }

    fn decide(spare: bool, busy: f32, cores: usize) -> bool {
        cores >= Self::MIN_CORES
            && if spare {
                busy <= Self::OFF_ABOVE
            } else {
                busy < Self::ON_BELOW
            }
    }
}

/// Host-side time per picture, reported to the viewer as
/// [`SessionMsg::Timing`] about once a second while pictures go out.
#[derive(Default)]
pub struct TimingStats {
    capture: Duration,
    encode: Duration,
    pictures: u32,
    last_report: Option<Instant>,
}

impl TimingStats {
    pub const EVERY: Duration = Duration::from_secs(1);

    /// One picture went out: it took `capture` to read and `encode` to
    /// scale + compress (all monitors together).
    pub fn picture(&mut self, capture: Duration, encode: Duration) {
        self.capture += capture;
        self.encode += encode;
        self.pictures += 1;
    }

    /// The message to send now, if one is due (nothing while no pictures go).
    /// `pace_fps`: the automatic pace now ([`AutoPace`]), if on.
    pub fn report(
        &mut self,
        now: Instant,
        flow: &mut FlowControl,
        pace_fps: Option<f32>,
    ) -> Option<SessionMsg> {
        if self.pictures == 0
            || self
                .last_report
                .is_some_and(|t| now.duration_since(t) < Self::EVERY)
        {
            return None;
        }
        let ms = |d: Duration| d.as_secs_f32() * 1000.0;
        let n = self.pictures;
        let msg = SessionMsg::Timing {
            capture_ms: ms(self.capture / n),
            encode_ms: ms(self.encode / n),
            rtt_ms: flow.take_rtt().map(ms),
            pace_fps,
        };
        *self = TimingStats {
            last_report: Some(now),
            ..TimingStats::default()
        };
        Some(msg)
    }
}

/// How many pictures may be on the way to the viewer (sent, not yet
/// acknowledged). Too few wastes a long link (the host waits a whole round
/// trip per picture); too many lets pictures queue up, so what the viewer
/// sees falls behind. The window grows while every slot gets used and the
/// round trip stays near the best seen, and shrinks as soon as the round
/// trip grows (pictures are queueing somewhere).
pub struct FlowControl {
    /// Pictures on the way: (seq, when sent).
    in_flight: std::collections::VecDeque<(u32, Instant)>,
    window: usize,
    /// Best round trip lately (the link without queues), and when it was set.
    base_rtt: Option<(Duration, Instant)>,
    /// When the window last changed (changes at most once per round trip).
    changed: Instant,
    /// A picture was held back or sent into a full window since the last change.
    limited: bool,
    /// Round trips measured since the last [`Self::take_rtt`] (sum, count),
    /// and the latest one.
    rtt_sum: (Duration, u32),
    last_rtt: Option<Duration>,
    /// Since the last [`Self::take_pressure`]: pictures were held back with
    /// the window at its largest.
    pressure: bool,
    /// Since the last [`Self::take_pressure`]: acks counted, and the least
    /// any of them came back later than the queue-free round trip allows.
    late: (u32, Option<Duration>),
}

impl FlowControl {
    pub const MIN: usize = 2;
    pub const MAX: usize = 8;
    /// A picture not acknowledged after this long is taken as lost, so a
    /// lost ack can't freeze the session.
    pub const LOST_AFTER: Duration = Duration::from_secs(3);
    pub const FAR: Duration = Duration::from_millis(40);
    /// The best round trip is measured afresh this often (routes change).
    const BASE_FOR: Duration = Duration::from_secs(30);

    pub fn new(now: Instant) -> FlowControl {
        FlowControl {
            in_flight: Default::default(),
            window: Self::MIN,
            base_rtt: None,
            changed: now,
            limited: false,
            rtt_sum: (Duration::ZERO, 0),
            last_rtt: None,
            pressure: false,
            late: (0, None),
        }
    }

    pub fn window(&self) -> usize {
        self.window
    }

    /// Pictures on the way were lost (the path they took broke).
    pub fn forget_in_flight(&mut self) {
        self.in_flight.clear();
    }

    /// Average round trip (picture sent → its ack back) since the last call,
    /// or the latest one if no ack came since. `None` before the first ack.
    pub fn take_rtt(&mut self) -> Option<Duration> {
        let (sum, n) = std::mem::replace(&mut self.rtt_sum, (Duration::ZERO, 0));
        if n > 0 { Some(sum / n) } else { self.last_rtt }
    }

    /// Did pictures pile up on the way since the last call? (See [`AutoPace`].)
    ///
    /// Only when *every* ack since then (at least two) came back late: a
    /// queue that keeps growing delays them all, while one big picture (a
    /// keyframe, a sharp lossless part, a full screen) or a Wi-Fi hiccup
    /// delays only those around it. On a link of a few ms those take longer
    /// than the 20 ms allowed, and counting them used to hold near
    /// sessions at the slowest pace.
    pub fn take_pressure(&mut self) -> bool {
        let (acks, least_late) = std::mem::take(&mut self.late);
        let queued = acks >= 2 && least_late.is_some_and(|d| d > Duration::ZERO);
        std::mem::take(&mut self.pressure) || queued
    }

    /// The viewer is far away (round trip of [`Self::FAR`] or more): bytes
    /// cost more than CPU there, so lossless parts are compressed harder.
    pub fn far(&self) -> bool {
        self.base_rtt.is_some_and(|(rtt, _)| rtt >= Self::FAR)
    }

    /// May another picture go now?
    pub fn can_send(&mut self, now: Instant) -> bool {
        if self
            .in_flight
            .front()
            .is_some_and(|f| now.duration_since(f.1) >= Self::LOST_AFTER)
        {
            self.in_flight.clear();
        }
        let ok = self.in_flight.len() < self.window;
        if !ok {
            self.limited = true;
            self.pressure |= self.window >= Self::MAX;
        }
        ok
    }

    pub fn sent(&mut self, seq: u32, now: Instant) {
        self.in_flight.push_back((seq, now));
        if self.in_flight.len() >= self.window {
            self.limited = true;
        }
    }

    /// The viewer has picture `seq` (and so everything before it).
    pub fn acked(&mut self, seq: u32, now: Instant) {
        let mut sent_at = None;
        // `seq` wraps around; compare by distance.
        while let Some(&(s, t)) = self.in_flight.front()
            && (seq.wrapping_sub(s) as i32) >= 0
        {
            self.in_flight.pop_front();
            sent_at = Some(t);
        }
        let Some(sent_at) = sent_at else { return };
        let rtt = now.duration_since(sent_at);
        self.rtt_sum = (self.rtt_sum.0 + rtt, self.rtt_sum.1 + 1);
        self.last_rtt = Some(rtt);
        let base = match self.base_rtt {
            Some((b, set)) if rtt >= b && now.duration_since(set) < Self::BASE_FOR => b,
            _ => {
                self.base_rtt = Some((rtt, now));
                rtt
            }
        };
        let allowed = base + (base / 2).max(Duration::from_millis(20));
        let queueing = rtt > allowed;
        let late = rtt.saturating_sub(allowed);
        self.late = (
            self.late.0 + 1,
            Some(self.late.1.map_or(late, |l| l.min(late))),
        );
        if now.duration_since(self.changed) < rtt.max(Duration::from_millis(10)) {
            return;
        }
        if queueing && self.window > Self::MIN {
            self.window -= 1;
            self.changed = now;
        } else if !queueing && self.limited && self.window < Self::MAX {
            self.window += 1;
            self.changed = now;
        }
        self.limited = false;
    }
}

/// Automatic pictures per second ([`Quality::auto_fps`]): the pace follows
/// how responsive the session is. Pictures that can't get through in time
/// only queue up in front of the next reaction to a click or key, so the
/// helper starts at [`Self::START`] (10 a second) and goes faster only while
/// every picture arrives without queueing and the computer reads and
/// compresses them easily. As soon as pictures pile up on the way, it slows
/// down again (down to [`Self::SLOWEST`]).
#[derive(Debug)]
pub struct AutoPace {
    gap: Duration,
    /// Capture + compress time of the pictures since the last step (sum, count).
    cost: (Duration, u32),
    next: Instant,
    /// Pictures are at least this many times their capture + compress time
    /// apart ([`Self::COST_SHARE`]; tests compare older rules).
    cost_share: (u32, u32),
}

impl AutoPace {
    pub const START: Duration = Duration::from_millis(100);
    pub const SLOWEST: Duration = Duration::from_millis(250);
    /// The pace is reconsidered this often.
    pub const EVERY: Duration = Duration::from_millis(500);
    /// Pictures at least 1.5× their capture + compress time apart: the screen
    /// thread works at most two thirds of the time, the rest stays for input
    /// and the computer's own work. It used to be 2× (half the time), which
    /// held a computer reading its screen in 40 ms + compressing in 20 ms to
    /// ~8 pictures a second (relay audit logs: the Linux server at 9.6/s,
    /// a PC on GDI capture at 6.5/s) while the link could carry more.
    pub const COST_SHARE: (u32, u32) = (3, 2);

    /// Pictures start at [`Self::START`] apart and go faster while they
    /// arrive without queueing. Video frames of a changing screen are small,
    /// so video starts at the highest rate (backing off only if they pile up):
    /// the first moves after connecting are as quick as later ones.
    pub fn new(now: Instant, q: &Quality) -> AutoPace {
        let mut pace = AutoPace {
            gap: Self::START,
            cost: (Duration::ZERO, 0),
            next: now + Self::EVERY,
            cost_share: Self::COST_SHARE,
        };
        if q.codec == Codec::Video {
            pace.go_fast(q);
        }
        pace
    }

    /// Jump to the highest rate `q` allows (the viewer switched to video).
    pub fn go_fast(&mut self, q: &Quality) {
        self.gap = Self::fastest(q);
    }

    /// A picture went out; reading and compressing it took `cost`.
    pub fn picture(&mut self, cost: Duration) {
        self.cost = (self.cost.0 + cost, self.cost.1 + 1);
    }

    /// Reconsider the pace (every [`Self::EVERY`]). `pressure`: pictures
    /// piled up on the way since the last step ([`FlowControl::take_pressure`]).
    pub fn step(&mut self, now: Instant, q: &Quality, flow: &mut FlowControl) {
        if now < self.next {
            return;
        }
        self.next = now + Self::EVERY;
        let pressure = flow.take_pressure();
        let (sum, n) = std::mem::take(&mut self.cost);
        if pressure {
            self.gap = self.gap * 3 / 2;
        } else if n > 0 {
            self.gap = self.gap * 4 / 5;
        }
        // Leave the computer time for input and its own work.
        if n > 0 {
            let (times, per) = self.cost_share;
            self.gap = self.gap.max(sum / n * times / per);
        }
        self.gap = self
            .gap
            .clamp(Self::fastest(q), Self::SLOWEST.max(Self::fastest(q)));
    }

    fn fastest(q: &Quality) -> Duration {
        Duration::from_millis(q.frame_interval_ms())
    }

    /// Time between pictures while the screen changes.
    pub fn regular(&self, q: &Quality) -> Duration {
        if q.auto_fps {
            self.gap.max(Self::fastest(q))
        } else {
            Self::fastest(q)
        }
    }

    /// Pictures right after input may come twice as fast as [`Self::regular`]
    /// (the reaction to a click matters most), never faster than this.
    pub fn burst_gap(&self, q: &Quality) -> Duration {
        if q.auto_fps {
            self.gap / 2
        } else {
            Duration::ZERO
        }
    }

    pub fn pictures_per_second(&self, q: &Quality) -> f32 {
        1.0 / self.regular(q).as_secs_f32()
    }
}

#[cfg(test)]
mod pace_tests {
    use super::*;
    use crate::quality::Preset;

    #[test]
    fn video_starts_at_full_pace_pictures_ramp_up() {
        let now = Instant::now();
        let video = Quality::preset(Preset::Balanced);
        assert_eq!(video.codec, Codec::Video);
        let pace = AutoPace::new(now, &video);
        assert_eq!(pace.regular(&video), Duration::from_millis(33));
        let pictures = Quality::default();
        let pace = AutoPace::new(now, &pictures);
        assert_eq!(pace.regular(&pictures), AutoPace::START);
        // Pile-ups still slow video down.
        let mut pace = AutoPace::new(now, &video);
        let mut flow = FlowControl::new(now);
        flow.pressure = true;
        pace.picture(Duration::from_millis(5));
        pace.step(now + AutoPace::EVERY, &video, &mut flow);
        assert!(pace.regular(&video) > Duration::from_millis(33));
    }

    /// A network path for [`simulate`]: pictures leave one after another at
    /// `kb_per_sec`, each ack comes back `rtt` (+ up to `jitter`) after its
    /// picture got through, in order (one stream).
    struct Link {
        rtt: u64,
        jitter: u64,
        kb_per_sec: u64,
    }

    /// What the helper did over a simulated session.
    struct Run {
        /// Pictures per second sent over the last half.
        fps: f64,
        /// Average round trip (ms) over the last half.
        rtt: f64,
    }

    /// Drive [`FlowControl`] + [`AutoPace`] the way `run_screen` does, on a
    /// screen that changes all the time: `size(n)` = bytes of picture `n`,
    /// each costing 10 ms to read and compress. 1 ms steps, 20 s.
    fn simulate(link: &Link, size: impl Fn(u32) -> u64) -> Run {
        simulate_with(link, size, 10, AutoPace::COST_SHARE)
    }

    /// [`simulate`] with `cost_ms` to read and compress each picture and the
    /// pace rule `cost_share` ([`AutoPace::COST_SHARE`] or an older one).
    fn simulate_with(
        link: &Link,
        size: impl Fn(u32) -> u64,
        cost_ms: u64,
        cost_share: (u32, u32),
    ) -> Run {
        let q = Quality::preset(Preset::Balanced);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut flow = FlowControl::new(t0);
        let mut pace = AutoPace::new(t0, &q);
        pace.cost_share = cost_share;
        let mut acks = std::collections::VecDeque::<(u64, u32, u64)>::new();
        let (mut free_at, mut last_ack, mut next_picture) = (0u64, 0u64, 0u64);
        let mut seq = 0u32;
        let mut noise = 12345u64;
        let (mut sent, mut rtt_sum, mut rtt_n) = (0u32, 0u64, 0u64);
        const END: u64 = 20_000;
        for t in 0..END {
            while let Some(&(when, s, sent_at)) = acks.front()
                && when <= t
            {
                acks.pop_front();
                flow.acked(s, at(when));
                if t >= END / 2 {
                    rtt_sum += when - sent_at;
                    rtt_n += 1;
                }
            }
            if t >= next_picture && flow.can_send(at(t)) {
                seq += 1;
                let bytes = size(seq);
                free_at = free_at.max(t) + bytes / link.kb_per_sec;
                noise = noise
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let jitter = if link.jitter > 0 {
                    (noise >> 33) % link.jitter
                } else {
                    0
                };
                last_ack = last_ack.max(free_at + link.rtt + jitter);
                acks.push_back((last_ack, seq, t));
                flow.sent(seq, at(t));
                pace.picture(Duration::from_millis(cost_ms));
                if t >= END / 2 {
                    sent += 1;
                }
                next_picture = t + pace.regular(&q).as_millis() as u64;
            }
            pace.step(at(t), &q, &mut flow);
        }
        Run {
            fps: sent as f64 / (END / 2 / 1000) as f64,
            rtt: rtt_sum as f64 / rtt_n.max(1) as f64,
        }
    }

    /// The pace rule before [`AutoPace::COST_SHARE`]: pictures at least twice
    /// their capture + compress time apart.
    const OLD_COST_SHARE: (u32, u32) = (2, 1);

    /// A computer that reads and compresses slowly (the Linux server of the
    /// audit logs: 40 + 20 ms) on a link with room to spare gets more
    /// pictures a second than under the old rule, without them piling up,
    /// and still leaves a third of the time free.
    #[test]
    fn slow_capture_gets_more_pictures_than_the_old_rule() {
        let link = Link {
            rtt: 180,
            jitter: 20,
            kb_per_sec: 2_500,
        };
        let small = |_| 8_000;
        let old = simulate_with(&link, small, 60, OLD_COST_SHARE);
        let new = simulate_with(&link, small, 60, AutoPace::COST_SHARE);
        assert!(
            new.fps > old.fps * 1.2,
            "new {:.1}/s vs old {:.1}/s",
            new.fps,
            old.fps
        );
        assert!(old.fps <= 1000.0 / 120.0 + 0.5, "old rule: ≤ 1 per 120 ms");
        assert!(new.fps <= 1000.0 / 90.0 + 0.5, "never closer than 1.5 × 60 ms");
        assert!(new.rtt < link.rtt as f64 + 60.0, "no pile-up: {:.0} ms", new.rtt);
        // A fast computer is held by its link and settings, not by this rule:
        // both rules give the same.
        let fast_old = simulate_with(&link, small, 5, OLD_COST_SHARE);
        let fast_new = simulate_with(&link, small, 5, AutoPace::COST_SHARE);
        assert!((fast_old.fps - fast_new.fps).abs() < 1.0);
    }

    /// Mostly small video frames, now and then a big one (a keyframe, a
    /// sharp lossless part, a full screen): 200 KB every 2 s or so.
    fn video_with_big_ones(n: u32) -> u64 {
        if n % 60 == 0 {
            200_000
        } else {
            // 2–40 KB, mixed (typing, scrolling, a menu opening).
            2_000 + (n as u64).wrapping_mul(2654435761) % 38_000
        }
    }

    #[test]
    fn a_near_link_keeps_full_pace_despite_big_pictures() {
        // The helper's own LAN / a person at home 35 ms away: big pictures
        // take longer to get through than the round trip, which is not a
        // sign of pictures piling up.
        for link in [
            Link {
                rtt: 30,
                jitter: 10,
                kb_per_sec: 2_500,
            },
            Link {
                rtt: 30,
                jitter: 0,
                kb_per_sec: 2_500,
            },
            Link {
                rtt: 10,
                jitter: 5,
                kb_per_sec: 6_000,
            },
            Link {
                rtt: 3,
                jitter: 0,
                kb_per_sec: 1_500,
            },
        ] {
            let run = simulate(&link, video_with_big_ones);
            assert!(
                run.fps >= 24.0,
                "{} ms, {} KB/s: {:.1} pictures/s",
                link.rtt,
                link.kb_per_sec,
                run.fps
            );
        }
    }

    #[test]
    fn wifi_jitter_is_not_taken_for_pictures_piling_up() {
        let link = Link {
            rtt: 5,
            jitter: 40,
            kb_per_sec: 5_000,
        };
        let run = simulate(&link, |_| 8_000);
        assert!(run.fps >= 24.0, "{:.1} pictures/s", run.fps);
    }

    #[test]
    fn a_far_link_keeps_full_pace_too() {
        let link = Link {
            rtt: 180,
            jitter: 10,
            kb_per_sec: 2_500,
        };
        let run = simulate(&link, video_with_big_ones);
        assert!(run.fps >= 24.0, "{:.1} pictures/s", run.fps);
    }

    #[test]
    fn a_link_too_slow_for_the_pictures_slows_the_pace_down() {
        // 150 KB/s carries ~10 pictures of 15 KB a second: sending 30 would
        // only make every reaction wait behind a queue.
        for rtt in [30, 180] {
            let link = Link {
                rtt,
                jitter: 0,
                kb_per_sec: 150,
            };
            let run = simulate(&link, |_| 15_000);
            assert!(run.fps <= 12.0, "{rtt} ms: {:.1} pictures/s", run.fps);
            assert!(
                run.rtt <= rtt as f64 + 400.0,
                "{rtt} ms: round trip {:.0} ms, pictures queue",
                run.rtt
            );
        }
    }
}

/// After mouse / keyboard input the screen is looked at again this soon
/// (the reaction is usually drawn by then) instead of at the next regular
/// time, which can be up to [`IdleTracker::IDLE_INTERVAL`] away.
pub const INPUT_FOLLOW_UP: Duration = Duration::from_millis(8);
/// Even while input keeps coming, at most one look at the screen per this.
pub const MIN_LOOK_GAP: Duration = Duration::from_millis(15);
/// How often the pointer is checked for viewers that draw it themselves.
pub const POINTER_EVERY: Duration = Duration::from_millis(15);

/// For this long after input the screen is watched closely: programs answer
/// a click or key within a few frames, and that answer should not wait for
/// the next regular look (33 ms apart at 30 pictures per second).
pub const INPUT_BURST: Duration = Duration::from_millis(200);
/// Time between cheap "did anything change?" checks during the burst.
pub const BURST_POLL: Duration = Duration::from_millis(8);
/// Time between pictures during the burst.
pub const BURST_FRAME: Duration = Duration::from_millis(16);

/// Time until the next look. `regular`: the normal pace; `since_input`: how
/// long ago mouse / keyboard input arrived; `cost`: how long this look took
/// when the screen was read (`None`: the system said nothing changed, which
/// costs nothing). A slow capture is never repeated faster than it can go.
/// `burst_gap`: pictures after input never come faster than this
/// ([`AutoPace::burst_gap`]).
pub fn look_interval(
    regular: Duration,
    since_input: Option<Duration>,
    cost: Option<Duration>,
    burst_gap: Duration,
) -> Duration {
    if since_input.is_none_or(|t| t >= INPUT_BURST) {
        return regular;
    }
    match cost {
        None => regular.min(BURST_POLL),
        Some(cost) => regular.min(BURST_FRAME.max(cost * 2).max(burst_gap)),
    }
}

/// When to look at the screen after input arrived at `now`.
pub fn after_input(now: Instant, last_look: Instant) -> Instant {
    (now + INPUT_FOLLOW_UP).max(last_look + MIN_LOOK_GAP)
}

/// Next regular look; sooner while the pointer has to be followed.
fn next_after(start: Instant, interval: Duration, pointer: &PointerSender) -> Instant {
    let interval = if pointer.on && pointer.recently_moved(start) {
        interval.min(POINTER_EVERY)
    } else {
        interval
    };
    start + interval
}

/// Sends the pointer's position and shape to viewers that draw it
/// themselves ([`SessionMsg::PointerMode`]).
#[derive(Default)]
pub struct PointerSender {
    /// The viewer asked for it and this system can do it.
    pub on: bool,
    /// Desktop shape key -> id sent to the viewer.
    ids: std::collections::HashMap<u64, u32>,
    last: Option<(i32, i32, u32)>,
    checked: Option<Instant>,
    moved: Option<Instant>,
}

impl PointerSender {
    /// Send shape and position again (new viewer picture, new desktop).
    pub fn resend(&mut self) {
        self.ids.clear();
        self.last = None;
    }

    fn recently_moved(&self, now: Instant) -> bool {
        self.moved
            .is_some_and(|t| now.duration_since(t) < IdleTracker::IDLE_AFTER)
    }

    /// Look at the pointer (at most every [`POINTER_EVERY`]). Returns what to
    /// send: nothing while it stays put, else a new shape (if any) and then
    /// the position.
    pub fn step(&mut self, desk: &mut dyn Desktop, now: Instant) -> Vec<SessionMsg> {
        if !self.on
            || self
                .checked
                .is_some_and(|t| now.duration_since(t) < POINTER_EVERY)
        {
            return Vec::new();
        }
        self.checked = Some(now);
        let Some(p) = desk.pointer() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let id = match self.ids.get(&p.shape) {
            Some(&id) => id,
            None => match desk.pointer_image() {
                Some(img) => {
                    let id = self.ids.len() as u32 + 1;
                    self.ids.insert(p.shape, id);
                    out.push(SessionMsg::PointerShape {
                        id,
                        width: img.width,
                        height: img.height,
                        hot_x: img.hot_x,
                        hot_y: img.hot_y,
                        rgba: crate::util::base64_encode(&img.rgba),
                    });
                    id
                }
                None => self.last.map(|l| l.2).unwrap_or(0),
            },
        };
        let now_at = (p.x, p.y, id);
        if self.last == Some(now_at) {
            return out;
        }
        self.last = Some(now_at);
        self.moved = Some(now);
        out.push(SessionMsg::Pointer {
            x: p.x,
            y: p.y,
            shape: id,
        });
        out
    }
}

/// Picture pacing: full speed while things happen, slow checks when the
/// screen has been still for a while (an idle session costs almost nothing).
#[derive(Debug, Clone, Copy)]
pub struct IdleTracker {
    last_activity: Instant,
    last_check: Instant,
}

impl IdleTracker {
    /// After this long without changes the session counts as idle.
    pub const IDLE_AFTER: Duration = Duration::from_secs(2);
    /// Checks per second while idle.
    pub const IDLE_INTERVAL: Duration = Duration::from_millis(250);
    /// Even when the system says "nothing changed", look again this often.
    pub const RECHECK: Duration = Duration::from_secs(2);

    pub fn new(now: Instant) -> IdleTracker {
        IdleTracker {
            last_activity: now,
            last_check: now,
        }
    }

    /// Something changed or the person used mouse/keyboard.
    pub fn activity(&mut self, now: Instant) {
        self.last_activity = now;
    }

    pub fn checked(&mut self, now: Instant) {
        self.last_check = now;
    }

    pub fn recheck_due(&self, now: Instant) -> bool {
        now.duration_since(self.last_check) >= Self::RECHECK
    }

    pub fn is_idle(&self, now: Instant) -> bool {
        now.duration_since(self.last_activity) >= Self::IDLE_AFTER
    }

    /// Time between screen checks right now; `busy` = the pace while the
    /// screen changes ([`AutoPace::regular`]).
    pub fn interval(&self, busy: Duration, now: Instant) -> Duration {
        if self.is_idle(now) {
            busy.max(Self::IDLE_INTERVAL)
        } else {
            busy
        }
    }
}

// ------------------------------------------------------------------ logging

/// Simple log file next to the settings (services have no console).
pub struct FileLogger {
    file: std::sync::Mutex<std::fs::File>,
}

impl FileLogger {
    pub fn install(path: &std::path::Path) -> Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        if std::fs::metadata(path)
            .map(|m| m.len() > 5_000_000)
            .unwrap_or(false)
        {
            let _ = std::fs::rename(path, path.with_extension("log.1"));
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        log::set_boxed_logger(Box::new(FileLogger {
            file: std::sync::Mutex::new(file),
        }))
        .map(|()| log::set_max_level(log::LevelFilter::Info))
        .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

impl log::Log for FileLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            use std::io::Write;
            let mut f = self.file.lock().unwrap();
            let _ = writeln!(f, "{} {} {}", crate::util::now_secs(), r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

// ------------------------------------------------------------------ Windows service

#[cfg(windows)]
pub mod service {
    //! Windows service (runs as SYSTEM). It starts `farlink-host run` inside
    //! the active console session with a SYSTEM token, so the helper can see
    //! the sign-in screen and UAC prompts, restarts it when the session
    //! changes, and sends Ctrl+Alt+Del on the helper's request.
    //!
    //! The helper runs in a job object that ends it together with the service
    //! (`helper_job`): a helper left running by a killed or crashed service
    //! would otherwise keep its old session, and the restarted service could
    //! not start its own (`instance::HelperLock`).

    use crate::desktop::windows::{SAS_EVENT, send_sas, wide};
    use crate::install::WIN_SERVICE;
    use crate::update::EXIT_UPDATED;
    use std::ffi::OsString;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Security::*;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows_sys::Win32::System::Threading::*;

    define_windows_service!(ffi_service_main, service_main);

    pub fn run() -> anyhow::Result<()> {
        service_dispatcher::start(WIN_SERVICE, ffi_service_main)?;
        Ok(())
    }

    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = run_service() {
            log::error!("service: {e:#}");
        }
    }

    fn status(state: ServiceState, code: u32) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: if code == 0 {
                ServiceExitCode::Win32(0)
            } else {
                ServiceExitCode::ServiceSpecific(code)
            },
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        }
    }

    struct Child {
        process: HANDLE,
        session: u32,
    }

    fn run_service() -> anyhow::Result<()> {
        let (stop_tx, stop_rx) = mpsc::channel();
        let handle = service_control_handler::register(WIN_SERVICE, move |c| match c {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop_tx.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
        handle.set_service_status(status(ServiceState::Running, 0))?;

        // Ctrl+Alt+Del requests from the helper.
        std::thread::spawn(|| unsafe {
            let ev = CreateEventW(null(), 0, 0, wide(SAS_EVENT).as_ptr());
            if ev.is_null() {
                return;
            }
            loop {
                if WaitForSingleObject(ev, INFINITE) == WAIT_OBJECT_0 {
                    send_sas();
                }
            }
        });

        let job = helper_job();
        let mut child: Option<Child> = None;
        let mut exit_code = 0;
        loop {
            if stop_rx.recv_timeout(Duration::from_millis(700)).is_ok() {
                break;
            }
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            if let Some(c) = &child {
                let mut code = 0u32;
                unsafe { GetExitCodeProcess(c.process, &mut code) };
                if code != STILL_ACTIVE as u32 {
                    unsafe { CloseHandle(c.process) };
                    child = None;
                    if code as i32 == EXIT_UPDATED {
                        // The program file was replaced: stop with an error so
                        // Windows restarts the (new) service.
                        exit_code = EXIT_UPDATED as u32;
                        break;
                    }
                    if code as i32 == crate::uninstall::EXIT_UNINSTALL {
                        // An administrator removed this host: the service is
                        // marked for deletion and stops cleanly (code 0, so
                        // its restart-on-failure doesn't bring it back).
                        if let Err(e) = crate::uninstall::finish_windows() {
                            log::error!("uninstall: {e:#}");
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                if c.session != session {
                    unsafe {
                        TerminateProcess(c.process, 0);
                        CloseHandle(c.process);
                    }
                    child = None;
                }
            }
            if child.is_none() && session != 0xFFFF_FFFF {
                match spawn_in_session(session, job) {
                    Ok(p) => {
                        child = Some(Child {
                            process: p,
                            session,
                        })
                    }
                    Err(e) => {
                        log::error!("starting host: {e:#}");
                        std::thread::sleep(Duration::from_secs(3));
                    }
                }
            }
        }
        if let Some(c) = child {
            unsafe {
                TerminateProcess(c.process, 0);
                CloseHandle(c.process);
            }
        }
        handle.set_service_status(status(ServiceState::Stopped, exit_code))?;
        Ok(())
    }

    /// A job whose processes end when its last handle closes, i.e. when the
    /// service process ends in any way. Null when it can't be made (the helper
    /// then runs without it, as before).
    fn helper_job() -> HANDLE {
        unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                log::warn!("no job object for the host ({})", GetLastError());
                return null_mut();
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                log::warn!(
                    "host job: SetInformationJobObject failed ({})",
                    GetLastError()
                );
                CloseHandle(job);
                return null_mut();
            }
            job
        }
    }

    /// Start `farlink-host run` in `session` as SYSTEM on winsta0\default,
    /// inside `job` (put there before it runs a single instruction).
    fn spawn_in_session(session: u32, job: HANDLE) -> anyhow::Result<HANDLE> {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token) == 0 {
                anyhow::bail!("OpenProcessToken failed");
            }
            let mut dup: HANDLE = null_mut();
            let ok = DuplicateTokenEx(
                token,
                0x0200_0000, /* MAXIMUM_ALLOWED */
                null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut dup,
            );
            CloseHandle(token);
            if ok == 0 {
                anyhow::bail!("DuplicateTokenEx failed");
            }
            let mut sid = session;
            SetTokenInformation(
                dup,
                TokenSessionId,
                &mut sid as *mut u32 as *const _,
                size_of::<u32>() as u32,
            );

            let exe = std::env::current_exe()?;
            let app = wide(&exe.display().to_string());
            let mut cmd = wide(&format!("\"{}\" run", exe.display()));
            let mut desktop = wide("winsta0\\default");
            let mut si: STARTUPINFOW = zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = zeroed();
            let ok = CreateProcessAsUserW(
                dup,
                app.as_ptr(),
                cmd.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                null(),
                null(),
                &si,
                &mut pi,
            );
            CloseHandle(dup);
            if ok == 0 {
                anyhow::bail!("CreateProcessAsUserW failed ({})", GetLastError());
            }
            if !job.is_null() && AssignProcessToJobObject(job, pi.hProcess) == 0 {
                log::warn!("host not in its job ({})", GetLastError());
            }
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn updates_wait_until_nobody_is_connected() {
        use super::{Duration, InUse, Instant};
        let quiet = Duration::from_secs(900);
        let in_use = InUse::default();
        assert!(in_use.quiet(quiet, Instant::now()), "never used");
        let a = in_use.start();
        let b = in_use.start();
        assert!(
            !in_use.quiet(Duration::ZERO, Instant::now()),
            "connected now"
        );
        drop(a);
        assert!(
            !in_use.quiet(Duration::ZERO, Instant::now()),
            "one still open"
        );
        drop(b);
        let now = Instant::now();
        assert!(in_use.quiet(Duration::ZERO, now), "nobody connected now");
        assert!(!in_use.quiet(quiet, now), "but just now");
        assert!(in_use.quiet(quiet, now + quiet), "quiet long enough");
    }

    #[test]
    fn spare_cpu_switches_with_a_gap() {
        let d = SpareCpu::decide;
        assert!(d(false, 10.0, 8), "idle machine: compress harder");
        assert!(!d(false, 50.0, 8), "half busy: stay quick");
        assert!(
            d(true, 60.0, 8),
            "already on: our own work does not switch it off"
        );
        assert!(!d(true, 80.0, 8), "busy: back to quick");
        assert!(!d(false, 5.0, 2), "two cores: always quick");
    }

    use super::*;
    use crate::proto::TileHeader;
    use crate::quality::Preset;

    #[test]
    fn idle_sessions_slow_down_and_wake_on_activity() {
        let t0 = Instant::now();
        let mut idle = IdleTracker::new(t0);
        let q = Duration::from_millis(50);
        assert_eq!(
            idle.interval(q, t0),
            Duration::from_millis(50),
            "busy: full speed"
        );
        let later = t0 + Duration::from_secs(3);
        assert!(idle.is_idle(later));
        assert_eq!(
            idle.interval(q, later),
            IdleTracker::IDLE_INTERVAL,
            "idle: 4 checks a second"
        );
        idle.activity(later);
        assert_eq!(
            idle.interval(q, later),
            Duration::from_millis(50),
            "mouse use wakes it up"
        );
        assert!(!idle.recheck_due(t0 + Duration::from_millis(500)));
        assert!(idle.recheck_due(t0 + IdleTracker::RECHECK));
    }

    #[test]
    fn without_a_screen_the_session_still_goes_live_for_the_shell_and_files() {
        let (_cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(8);
        let no_desktop = || -> Result<Box<dyn Desktop>> {
            anyhow::bail!("no desktop is running on this computer")
        };
        run_screen(
            &no_desktop,
            false,
            cmd_rx,
            out_tx,
            Arc::new(AtomicBool::new(false)),
        );
        let mut got = Vec::new();
        while let Ok(Message::Text(t)) = out_rx.try_recv() {
            got.push(serde_json::from_str::<SessionMsg>(&t).unwrap());
        }
        assert!(
            matches!(&got[0], SessionMsg::Notice { text } if text.contains("no desktop is running")),
            "{got:?}"
        );
        assert!(
            matches!(&got[1], SessionMsg::Hello { monitors, audio: false, video: false, .. } if monitors.is_empty()),
            "{got:?}"
        );
        assert_eq!(got.len(), 2);
    }

    /// Runs the real capture loop on the pretend two-screen computer.
    fn run_loop(first: Vec<SessionMsg>, millis: u64) -> Vec<Message> {
        run_loop_with(first, millis, None)
    }

    fn run_loop_with(
        first: Vec<SessionMsg>,
        millis: u64,
        on_viewing: Option<OnViewing>,
    ) -> Vec<Message> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let th = std::thread::spawn(move || {
            screen_loop(true, false, false, on_viewing, cmd_rx, out_tx, s2)
        });
        for m in first {
            cmd_tx.send(m).unwrap();
        }
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_millis(millis);
        while Instant::now() < end {
            match out_rx.try_recv() {
                Ok(m) => {
                    if let Message::Binary(b) = &m
                        && let Some((h, _)) = TileHeader::decode(b)
                        && h.is_last()
                    {
                        let _ = cmd_tx.send(SessionMsg::Ack { seq: h.seq });
                    }
                    got.push(m);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        stop.store(true, Ordering::Relaxed);
        drop(out_rx);
        let _ = th.join();
        got
    }

    fn tile_monitors(msgs: &[Message]) -> HashSet<u8> {
        msgs.iter()
            .filter_map(|m| match m {
                Message::Binary(b) => TileHeader::decode(b).map(|(h, _)| h.monitor),
                _ => None,
            })
            .collect()
    }

    use std::collections::HashSet;

    /// What a session tells the person at the computer, with these first
    /// viewer messages.
    fn notices_for(first: Vec<SessionMsg>) -> std::thread::JoinHandle<Vec<bool>> {
        std::thread::spawn(move || {
            let told = Arc::new(std::sync::Mutex::new(Vec::new()));
            let t = told.clone();
            let millis = (crate::notice::WATCHING_FOR + Duration::from_millis(1500)).as_millis();
            run_loop_with(
                first,
                millis as u64,
                Some(Box::new(move |v| t.lock().unwrap().push(v))),
            );
            told.lock().unwrap().clone()
        })
    }

    #[test]
    fn the_person_is_told_when_a_screen_is_watched_only() {
        let fast = Quality::preset(Preset::Fast);
        let screen = notices_for(vec![SessionMsg::Quality { quality: fast }]);
        // The desktop app's shell and file windows: no screens.
        let shell = notices_for(vec![
            SessionMsg::Quality { quality: fast },
            SessionMsg::Watch { monitors: vec![] },
        ]);
        let one = notices_for(vec![SessionMsg::Watch { monitors: vec![1] }]);
        assert_eq!(screen.join().unwrap(), vec![false], "control session");
        assert_eq!(shell.join().unwrap(), Vec::<bool>::new(), "shell / files");
        assert_eq!(one.join().unwrap(), vec![false], "one screen watched");
    }

    #[test]
    fn only_watched_screens_are_captured() {
        let fast = Quality::preset(Preset::Fast);
        let all = run_loop(vec![SessionMsg::Quality { quality: fast }], 600);
        assert_eq!(tile_monitors(&all), HashSet::from([0, 1]));
        let one = run_loop(
            vec![
                SessionMsg::Quality { quality: fast },
                SessionMsg::Watch { monitors: vec![1] },
            ],
            600,
        );
        assert_eq!(
            tile_monitors(&one),
            HashSet::from([1]),
            "screen 1 window closed: not captured"
        );
        let none = run_loop(
            vec![
                SessionMsg::Quality { quality: fast },
                SessionMsg::Watch { monitors: vec![] },
            ],
            400,
        );
        assert!(
            tile_monitors(&none).is_empty(),
            "all windows minimised: nothing captured"
        );
    }

    /// The pretend computer, noting when input arrived and when the screen was read.
    struct Timed {
        inner: TestPattern,
        log: Arc<std::sync::Mutex<Vec<(&'static str, Instant)>>>,
    }

    impl Desktop for Timed {
        fn monitors(&mut self) -> Result<Vec<MonitorInfo>> {
            self.inner.monitors()
        }
        fn capture(&mut self, m: &MonitorInfo) -> Result<Frame> {
            self.log.lock().unwrap().push(("capture", Instant::now()));
            self.inner.capture(m)
        }
        fn input(&mut self, m: &[MonitorInfo], ev: &crate::proto::InputEvent) -> Result<()> {
            self.log.lock().unwrap().push(("input", Instant::now()));
            self.inner.input(m, ev)
        }
        fn set_pointer_in_picture(&mut self, on: bool) {
            self.inner.set_pointer_in_picture(on)
        }
        fn pointer(&mut self) -> Option<crate::desktop::PointerPos> {
            self.inner.pointer()
        }
        fn pointer_image(&mut self) -> Option<crate::desktop::PointerImage> {
            self.inner.pointer_image()
        }
    }

    /// The pretend computer, noting the input it was given.
    struct Recording {
        inner: TestPattern,
        input: Arc<std::sync::Mutex<Vec<crate::proto::InputEvent>>>,
    }

    impl Desktop for Recording {
        fn monitors(&mut self) -> Result<Vec<MonitorInfo>> {
            self.inner.monitors()
        }
        fn capture(&mut self, m: &MonitorInfo) -> Result<Frame> {
            self.inner.capture(m)
        }
        fn input(&mut self, m: &[MonitorInfo], ev: &crate::proto::InputEvent) -> Result<()> {
            self.input.lock().unwrap().push(ev.clone());
            self.inner.input(m, ev)
        }
    }

    /// Run the screen loop on a [`Recording`] desktop: `script` = messages
    /// with a pause after each; returns all input it applied (the session
    /// ends after the script).
    fn input_applied(script: Vec<SessionMsg>) -> Vec<crate::proto::InputEvent> {
        let input = Arc::new(std::sync::Mutex::new(Vec::new()));
        let i2 = input.clone();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(1024);
        let th = std::thread::spawn(move || {
            let open = move || -> Result<Box<dyn Desktop>> {
                Ok(Box::new(Recording {
                    inner: TestPattern::new(&[(800, 600)]),
                    input: i2.clone(),
                }))
            };
            run_screen(
                &open,
                false,
                cmd_rx,
                out_tx,
                Arc::new(AtomicBool::new(false)),
            )
        });
        let drain = std::thread::spawn(move || while out_rx.blocking_recv().is_some() {});
        cmd_tx
            .send(SessionMsg::Quality {
                quality: Quality::preset(Preset::Fast),
            })
            .unwrap();
        for m in script {
            cmd_tx.send(m).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        }
        drop(cmd_tx); // the session ends
        th.join().unwrap();
        drain.join().unwrap();
        let input = input.lock().unwrap().clone();
        input
    }

    #[test]
    fn held_input_is_remembered_and_let_go_newest_first() {
        use crate::proto::{InputEvent, MouseButton};
        let key = |k: &str, down| InputEvent::Key {
            key: k.into(),
            down,
        };
        let mut h = HeldInput::default();
        assert!(h.release().is_empty());
        for ev in [
            key("Shift", true),
            key("Control", true),
            key("a", true),
            key("a", false),
            key("Shift", true), // auto-repeat: still once
            InputEvent::MouseButton {
                mon: 1,
                x: 0.2,
                y: 0.3,
                button: MouseButton::Left,
                down: true,
            },
            InputEvent::MouseMove {
                mon: 1,
                x: 0.6,
                y: 0.7,
            },
            InputEvent::Text { text: "x".into() },
        ] {
            h.note(&ev);
        }
        assert_eq!(
            h.release(),
            vec![
                InputEvent::MouseButton {
                    mon: 1,
                    x: 0.6,
                    y: 0.7,
                    button: MouseButton::Left,
                    down: false
                },
                key("Control", false),
                key("Shift", false),
            ],
            "the drag ends where the pointer is now"
        );
        assert!(h.release().is_empty(), "forgotten once let go");
    }

    #[test]
    fn held_keys_are_let_go_when_the_direct_path_breaks() {
        use crate::proto::InputEvent;
        let shift = |down| SessionMsg::Input {
            event: InputEvent::Key {
                key: "Shift".into(),
                down,
            },
        };
        let applied = input_applied(vec![shift(true), SessionMsg::PathSwitch { direct: false }]);
        assert_eq!(
            applied.last(),
            Some(&InputEvent::Key {
                key: "Shift".into(),
                down: false
            }),
            "{applied:?}"
        );
        assert_eq!(
            applied.len(),
            2,
            "let go once, not again at the end: {applied:?}"
        );
        // Nothing held: a broken path changes nothing.
        let applied = input_applied(vec![
            shift(true),
            shift(false),
            SessionMsg::PathSwitch { direct: false },
        ]);
        assert_eq!(applied.len(), 2);
    }

    #[test]
    fn held_input_is_let_go_when_the_session_ends_or_turns_view_only() {
        use crate::proto::{InputEvent, MouseButton};
        let press = SessionMsg::Input {
            event: InputEvent::MouseButton {
                mon: 0,
                x: 0.5,
                y: 0.5,
                button: MouseButton::Left,
                down: true,
            },
        };
        let up = InputEvent::MouseButton {
            mon: 0,
            x: 0.5,
            y: 0.5,
            button: MouseButton::Left,
            down: false,
        };
        let applied = input_applied(vec![press.clone()]);
        assert_eq!(
            applied.last(),
            Some(&up),
            "the viewer left mid-drag: {applied:?}"
        );
        let applied = input_applied(vec![press, SessionMsg::SetViewOnly { view_only: true }]);
        assert_eq!(
            applied.last(),
            Some(&up),
            "its let-go would be dropped in view-only: {applied:?}"
        );
        assert_eq!(applied.len(), 2);
    }

    #[test]
    fn input_is_applied_at_once_and_its_reaction_looked_at_soon() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l2 = log.clone();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(1024);
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        // One picture a second: the old loop slept up to a second before
        // even reading the input.
        let slow = Quality {
            max_fps: 1,
            ..Quality::preset(Preset::Fast)
        };
        cmd_tx.send(SessionMsg::Quality { quality: slow }).unwrap();
        let th = std::thread::spawn(move || {
            let open = move || -> Result<Box<dyn Desktop>> {
                Ok(Box::new(Timed {
                    inner: TestPattern::new(&[(800, 600)]),
                    log: l2.clone(),
                }))
            };
            run_screen(&open, false, cmd_rx, out_tx, s2)
        });
        // Acks so flow control never holds pictures back.
        let acker = {
            let cmd_tx = cmd_tx.clone();
            std::thread::spawn(move || {
                while let Some(m) = out_rx.blocking_recv() {
                    if let Message::Binary(b) = &m
                        && let Some((h, _)) = TileHeader::decode(b)
                        && h.is_last()
                    {
                        let _ = cmd_tx.send(SessionMsg::Ack { seq: h.seq });
                    }
                }
            })
        };
        std::thread::sleep(Duration::from_millis(300)); // first picture sent, loop now waiting
        let sent = Instant::now();
        let click = crate::proto::InputEvent::MouseMove {
            mon: 0,
            x: 0.5,
            y: 0.5,
        };
        cmd_tx.send(SessionMsg::Input { event: click }).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        drop(cmd_tx);
        th.join().unwrap();
        acker.join().unwrap();
        let log = log.lock().unwrap();
        let input = log
            .iter()
            .find(|(k, _)| *k == "input")
            .expect("input applied")
            .1;
        assert!(
            input.duration_since(sent) < Duration::from_millis(30),
            "input waited {:?}",
            input.duration_since(sent)
        );
        let look = log
            .iter()
            .find(|(k, t)| *k == "capture" && *t > input)
            .expect("screen read after the input")
            .1;
        assert!(
            look.duration_since(input) < Duration::from_millis(100),
            "reaction looked at after {:?}",
            look.duration_since(input)
        );
    }

    #[test]
    fn pointer_is_sent_apart_from_the_pictures_when_the_viewer_draws_it() {
        let fast = Quality::preset(Preset::Fast);
        let move_to = |x| SessionMsg::Input {
            event: crate::proto::InputEvent::MouseMove { mon: 0, x, y: 0.5 },
        };
        let msgs = run_loop(
            vec![
                SessionMsg::Quality { quality: fast },
                SessionMsg::PointerMode { local: true },
                move_to(0.25),
            ],
            400,
        );
        let json: Vec<SessionMsg> = msgs
            .iter()
            .filter_map(|m| match m {
                Message::Text(t) => serde_json::from_str(t).ok(),
                _ => None,
            })
            .collect();
        let shapes: Vec<_> = json
            .iter()
            .filter(|m| matches!(m, SessionMsg::PointerShape { .. }))
            .collect();
        assert_eq!(shapes.len(), 1, "the shape goes once");
        let SessionMsg::PointerShape {
            id,
            width,
            height,
            rgba,
            ..
        } = shapes[0]
        else {
            unreachable!()
        };
        assert_eq!(
            crate::util::base64_decode(rgba).unwrap().len(),
            (width * height * 4) as usize
        );
        let last = json.iter().rev().find_map(|m| match m {
            SessionMsg::Pointer { x, y, shape } => Some((*x, *y, *shape)),
            _ => None,
        });
        assert_eq!(
            last,
            Some((400, 450, *id)),
            "follows the injected move (1600x900 screen)"
        );
        // Without asking, nothing pointer-related is sent.
        let plain = run_loop(vec![SessionMsg::Quality { quality: fast }], 300);
        assert!(
            !plain
                .iter()
                .any(|m| matches!(m, Message::Text(t) if t.contains("pointer")))
        );
    }

    #[test]
    fn flow_window_grows_on_a_long_free_link_and_shrinks_when_pictures_queue() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut f = FlowControl::new(t0);
        assert_eq!(f.window(), FlowControl::MIN);
        // 100 ms round trip, always room: every round trip one more slot.
        let mut seq = 0;
        let mut t = 0;
        for _ in 0..20 {
            while f.can_send(ms(t)) {
                seq += 1;
                f.sent(seq, ms(t));
            }
            t += 100;
            f.acked(seq, ms(t));
        }
        assert_eq!(
            f.window(),
            FlowControl::MAX,
            "a long, empty link gets more pictures on the way"
        );
        // Now acks come back late (pictures queue): the window shrinks.
        for _ in 0..20 {
            while f.can_send(ms(t)) {
                seq += 1;
                f.sent(seq, ms(t));
            }
            t += 400;
            f.acked(seq, ms(t));
        }
        assert_eq!(
            f.window(),
            FlowControl::MIN,
            "but never below the old fixed two"
        );
        assert!(f.far(), "100 ms away: worth compressing harder");
        let mut near = FlowControl::new(t0);
        assert!(!near.far(), "unknown distance: quick compression");
        near.sent(1, ms(0));
        near.acked(1, ms(5));
        assert!(!near.far());
    }

    #[test]
    fn the_screen_is_watched_closely_right_after_input() {
        let ms = Duration::from_millis;
        let regular = ms(33);
        // No input lately: the normal pace.
        assert_eq!(look_interval(regular, None, None, ms(0)), regular);
        assert_eq!(
            look_interval(regular, Some(INPUT_BURST), Some(ms(2)), ms(0)),
            regular
        );
        // Just after input: cheap checks every few ms, pictures at 60 per second.
        assert_eq!(
            look_interval(regular, Some(ms(10)), None, ms(0)),
            BURST_POLL
        );
        assert_eq!(
            look_interval(regular, Some(ms(10)), Some(ms(3)), ms(0)),
            BURST_FRAME
        );
        // A slow capture gets room to breathe, and a faster regular pace wins.
        assert_eq!(
            look_interval(regular, Some(ms(10)), Some(ms(12)), ms(0)),
            ms(24)
        );
        assert_eq!(
            look_interval(regular, Some(ms(10)), Some(ms(40)), ms(0)),
            regular
        );
        assert_eq!(look_interval(ms(5), Some(ms(10)), None, ms(0)), ms(5));
    }

    #[test]
    fn flow_control_survives_lost_acks_and_wrapping_numbers() {
        let t0 = Instant::now();
        let mut f = FlowControl::new(t0);
        f.sent(u32::MAX - 1, t0);
        f.sent(u32::MAX, t0);
        assert!(!f.can_send(t0));
        f.acked(u32::MAX - 1, t0 + Duration::from_millis(5));
        assert!(f.can_send(t0), "one acked: room again");
        f.sent(1, t0); // numbers wrapped
        f.acked(1, t0 + Duration::from_millis(6));
        assert!(f.can_send(t0), "ack after wrap clears older pictures too");
        f.sent(2, t0);
        f.sent(3, t0);
        assert!(!f.can_send(t0 + Duration::from_secs(1)));
        assert!(
            f.can_send(t0 + FlowControl::LOST_AFTER),
            "lost acks don't freeze the session"
        );
        f.acked(1, t0 + Duration::from_secs(4)); // stale ack: harmless
    }

    #[test]
    fn timing_reports_once_a_second_with_averages() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut f = FlowControl::new(t0);
        let mut t = TimingStats::default();
        assert_eq!(
            t.report(t0, &mut f, None),
            None,
            "nothing sent: nothing to say"
        );
        f.sent(1, t0);
        f.acked(1, t0 + ms(20));
        f.sent(2, t0);
        f.acked(2, t0 + ms(40));
        t.picture(ms(2), ms(10));
        t.picture(ms(4), ms(20));
        let Some(SessionMsg::Timing {
            capture_ms,
            encode_ms,
            rtt_ms,
            pace_fps,
        }) = t.report(t0, &mut f, Some(10.0))
        else {
            panic!()
        };
        assert_eq!(pace_fps, Some(10.0));
        assert!((capture_ms - 3.0).abs() < 0.01 && (encode_ms - 15.0).abs() < 0.01);
        assert!((rtt_ms.unwrap() - 30.0).abs() < 0.01, "average round trip");
        t.picture(ms(1), ms(1));
        assert_eq!(
            t.report(t0 + ms(500), &mut f, None),
            None,
            "at most once a second"
        );
        let Some(SessionMsg::Timing { rtt_ms, .. }) = t.report(t0 + ms(1000), &mut f, None) else {
            panic!()
        };
        assert!(
            (rtt_ms.unwrap() - 40.0).abs() < 0.01,
            "no new ack: the latest round trip"
        );
    }

    #[test]
    fn preview_has_a_small_picture_of_every_screen() {
        let mut desk = TestPattern::dual();
        let shots = preview_shots(&mut desk).unwrap();
        assert_eq!(
            shots
                .iter()
                .map(|s| (s.index, s.width, s.height))
                .collect::<Vec<_>>(),
            vec![(0, 480, 270), (1, 480, 384)]
        );
        for s in &shots {
            let jpeg = crate::util::base64_decode(&s.jpeg).unwrap();
            let f = crate::codec::decode_tile(crate::proto::TileFormat::Jpeg, &jpeg).unwrap();
            assert_eq!((f.width, f.height), (s.width, s.height));
            assert!(
                jpeg.len() < 100_000,
                "previews stay small: {} bytes",
                jpeg.len()
            );
        }
    }

    #[test]
    fn screenshot_is_full_size_and_lossless() {
        let mut desk = TestPattern::dual();
        let m = desk.monitors().unwrap().remove(0);
        let shot = screenshot_shot(&mut desk, 0).unwrap().unwrap();
        assert_eq!(
            (shot.index, shot.width, shot.height),
            (0, m.width, m.height)
        );
        let data = crate::util::base64_decode(&shot.jpeg).unwrap();
        assert!(data.starts_with(b"\x89PNG"));
        let f = crate::codec::decode_image(&data).unwrap();
        let _ = desk.changed();
        let orig = desk.capture(&m).unwrap();
        assert_eq!((f.width, f.height), (orig.width, orig.height));
    }

    #[test]
    fn preview_worker_answers_every_request_and_stops_with_the_connection() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        // Several requests at once share one set of pictures.
        for req in [7, 8, 9] {
            tx.send((req, None)).unwrap();
        }
        // A full-size screenshot of the second screen, and one of a screen that isn't there.
        tx.send((10, Some(1))).unwrap();
        tx.send((11, Some(5))).unwrap();
        let th = std::thread::spawn(move || preview_worker(|| desktop(true), rx, out_tx));
        let mut answered = Vec::new();
        for _ in 0..5 {
            match out_rx.blocking_recv().unwrap() {
                AgentMsg::Preview { req: 10, shots } => {
                    assert_eq!(
                        shots
                            .iter()
                            .map(|s| (s.index, s.width, s.height))
                            .collect::<Vec<_>>(),
                        vec![(1, 1280, 1024)]
                    );
                    answered.push(10);
                }
                AgentMsg::Preview { req: 11, shots } => {
                    assert!(shots.is_empty());
                    answered.push(11);
                }
                AgentMsg::Preview { req, shots } => {
                    assert_eq!(shots.len(), 2);
                    answered.push(req);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(answered, vec![7, 8, 9, 10, 11]);
        drop(tx);
        th.join().unwrap();
        assert!(
            out_rx.blocking_recv().is_none(),
            "worker ended when the connection went away"
        );
    }

    /// A desktop that tells whether it was put on occasional use.
    struct Occasional(TestPattern, std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl Desktop for Occasional {
        fn monitors(&mut self) -> Result<Vec<MonitorInfo>> {
            self.0.monitors()
        }
        fn capture(&mut self, m: &MonitorInfo) -> Result<crate::codec::Frame> {
            self.0.capture(m)
        }
        fn input(&mut self, monitors: &[MonitorInfo], ev: &crate::proto::InputEvent) -> Result<()> {
            self.0.input(monitors, ev)
        }
        fn live_capture(&mut self, on: bool) {
            if !on {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// A desktop that records what it was told about live capture.
    struct LiveLog(TestPattern, Arc<std::sync::Mutex<Vec<bool>>>);

    impl Desktop for LiveLog {
        fn monitors(&mut self) -> Result<Vec<MonitorInfo>> {
            self.0.monitors()
        }
        fn capture(&mut self, m: &MonitorInfo) -> Result<crate::codec::Frame> {
            self.0.capture(m)
        }
        fn input(&mut self, monitors: &[MonitorInfo], ev: &crate::proto::InputEvent) -> Result<()> {
            self.0.input(monitors, ev)
        }
        fn changed(&mut self) -> bool {
            self.0.changed()
        }
        fn live_capture(&mut self, on: bool) {
            self.1.lock().unwrap().push(on);
        }
    }

    #[test]
    fn sessions_that_watch_no_screen_hold_no_live_capture() {
        // Prod (WAREHOUSE8, v0.1.81): an assistant's shell session (`Watch []`)
        // held Windows' only screen duplication, so the session showing the
        // screen right after it captured with slow GDI (70 ms per picture).
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let t = told.clone();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let th = std::thread::spawn(move || {
            let open =
                move || Ok(Box::new(LiveLog(TestPattern::dual(), t.clone())) as Box<dyn Desktop>);
            run_screen_for(&open, false, false, None, cmd_rx, out_tx, s2)
        });
        let drain = |out_rx: &mut tokio::sync::mpsc::Receiver<Message>, ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                if out_rx.try_recv().is_err() {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        };
        cmd_tx
            .send(SessionMsg::Quality {
                quality: Quality::preset(Preset::Fast),
            })
            .unwrap();
        cmd_tx.send(SessionMsg::Watch { monitors: vec![] }).unwrap();
        drain(&mut out_rx, 300);
        assert_eq!(
            *told.lock().unwrap(),
            vec![false],
            "shell session: not live"
        );
        cmd_tx
            .send(SessionMsg::Watch { monitors: vec![1] })
            .unwrap();
        drain(&mut out_rx, 300);
        assert_eq!(
            *told.lock().unwrap(),
            vec![false, true],
            "a screen opened: live again"
        );
        stop.store(true, Ordering::Relaxed);
        drop(out_rx);
        th.join().unwrap();
    }

    #[test]
    fn previews_never_hold_what_a_session_needs() {
        // Windows allows one screen duplication per screen per process: a
        // preview desktop holding it sent sessions started right after the
        // previews to slow GDI capture for up to a minute.
        let marked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let (m, o) = (marked.clone(), opened.clone());
        let th = std::thread::spawn(move || {
            preview_worker(
                move || {
                    o.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(Box::new(Occasional(TestPattern::dual(), m.clone())) as Box<dyn Desktop>)
                },
                rx,
                out_tx,
            )
        });
        tx.send((1, None)).unwrap();
        tx.send((2, Some(0))).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                out_rx.blocking_recv().unwrap(),
                AgentMsg::Preview { .. }
            ));
        }
        drop(tx);
        th.join().unwrap();
        let opened = opened.load(std::sync::atomic::Ordering::SeqCst);
        assert!(opened >= 1);
        assert_eq!(
            marked.load(std::sync::atomic::Ordering::SeqCst),
            opened,
            "every desktop the previews open is told it is not live"
        );
    }
}
