//! **Stream tests**: how quick and how sharp the picture of a remote computer
//! is with given settings, measured by a real viewing session (the MCP tool
//! `stream_test`, `crate::mcp`). Meant for finding good default settings and
//! for diagnosing a slow connection: every result is also appended to
//! `stream-tests.jsonl` in the app's settings folder ([`log_path`]).
//!
//! What a test does, after connecting with the chosen [`Quality`]:
//! * records every picture message (`net::StreamLog`: size, format, decode
//!   time) and the host's once-a-second `Timing` (capture, compress, round trip,
//!   automatic pace);
//! * **full-screen probe** (`refresh`): asks for the whole screen again
//!   (`SessionMsg::Refresh`, nothing changes on the remote computer) and times
//!   it until complete and until sharpened and quiet: what switching windows
//!   costs, and the link's real throughput;
//! * **latency probe** (`ping`): a Ctrl+Shift+click "ping" (`InputEvent::Ping`:
//!   small ripples on the remote screen for a second, see `crate::ping`) and
//!   the time until its first pixels show in the received picture: input →
//!   remote → capture → compress → network → decode, i.e. what a click feels like;
//! * **sharpness**: the received picture against a lossless screenshot of the
//!   same screen once things are still (PSNR, share of exact pixels).
//!
//! [`summarize`] is pure (tests feed it a made-up log); [`hints`] turns a
//! report into plain advice, the first version of choosing settings per computer.

use crate::codec::Frame;
use crate::net::{ConnState, PictureArrival, SessionHandle, StreamLog, Target};
use crate::proto::{InputEvent, SessionMsg, TileFormat};
use crate::quality::Quality;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest wait for the session to go live and for the first pictures.
const CONNECT_WAIT: Duration = Duration::from_secs(20);
/// No picture message for this long = the screen is complete and quiet.
const QUIET: Duration = Duration::from_millis(700);
/// Longest wait for a ping to show up in the picture.
const PING_WAIT: Duration = Duration::from_secs(2);
/// A ping's ripples last ~1.1 s (`crate::ping::DURATION`); the next probe waits.
const PING_GAP: Duration = Duration::from_millis(1600);
/// Longest wait for a full screen after a refresh.
const REFRESH_WAIT: Duration = Duration::from_secs(10);
/// Longest wait for a quiet moment before a probe (a busy screen never
/// gets one: the probes then run anyway).
const PROBE_QUIET_LIMIT: Duration = Duration::from_millis(500);
/// Half the side of the square watched for a ping, in picture pixels.
const PING_BOX: u32 = 4;

/// What to measure.
#[derive(Debug, Clone)]
pub struct Options {
    pub quality: Quality,
    /// Measuring time after the first complete picture.
    pub secs: f32,
    /// Monitor indexes to watch (`None` = all, as the app shows them).
    pub monitors: Option<Vec<u8>>,
    /// Latency probe: monitor index and spot (0..1).
    pub ping: Option<(u8, f32, f32)>,
    /// Full-screen probe.
    pub refresh: bool,
    /// Compare with a lossless screenshot at the end.
    pub sharpness: bool,
    /// Stay on the relay (no direct path), to compare the two.
    pub relay_only: bool,
}

/// One full-screen probe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RefreshSample {
    /// Refresh asked → every watched screen complete.
    pub full_ms: Option<f32>,
    /// → last picture message before things went quiet (sharpened parts included).
    pub settled_ms: Option<f32>,
    /// Bytes received until settled (or until the probe gave up).
    pub kb: f32,
}

/// Received picture against a lossless screenshot of one screen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sharpness {
    pub screen: u8,
    /// Over RGB; ≥ 45 dB looks identical, < 30 dB visibly soft. `None` = identical.
    pub psnr_db: Option<f32>,
    /// Pixels within 2 levels of the screenshot.
    pub exact_pct: f32,
    /// The received picture's size (the screenshot is scaled to it).
    pub width: u32,
    pub height: u32,
}

/// One second of the measuring time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Second {
    /// Complete pictures per watched screen.
    pub fps: f32,
    pub kbps: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f32>,
}

/// Smallest / middle / 95th percentile / largest of some samples.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Spread {
    pub min: f32,
    pub p50: f32,
    pub p95: f32,
    pub max: f32,
    pub avg: f32,
}

impl Spread {
    pub fn of(values: &[f32]) -> Option<Spread> {
        let mut v: Vec<f32> = values.iter().copied().filter(|x| x.is_finite()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f32::total_cmp);
        let at = |q: f32| v[((v.len() - 1) as f32 * q).round() as usize];
        Some(Spread {
            min: v[0],
            p50: at(0.5),
            p95: at(0.95),
            max: v[v.len() - 1],
            avg: v.iter().sum::<f32>() / v.len() as f32,
        })
    }
}

/// Bytes and messages of one picture format.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormatShare {
    pub messages: u32,
    pub kb: f32,
}

/// Everything a stream test found.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Report {
    /// Unix seconds when it started.
    pub when: u64,
    pub computer: String,
    pub machine_id: String,
    pub host_version: String,
    pub os: String,
    /// Watched screens: (index, width, height) of the real screen.
    pub screens: Vec<(u8, u32, u32)>,
    pub quality: Option<Quality>,
    /// The host can send video (else Video settings fall back to Auto).
    pub host_video: bool,
    /// "via relay" / "direct (LAN)" / "direct (p2p)" at the end…
    pub route: String,
    /// …why not direct (when via relay), and every change while measuring
    /// (seconds since the start of measuring, route).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_why: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_changes: Vec<(f32, String)>,
    pub connect_ms: f32,
    /// Live → every watched screen complete, and its size.
    pub first_picture_ms: Option<f32>,
    pub first_picture_kb: f32,
    pub measured_secs: f32,
    /// Complete pictures per watched screen per second, and data rate.
    pub fps: f32,
    pub kbps: f32,
    pub peak_kbps: f32,
    pub jpeg: FormatShare,
    pub png: FormatShare,
    pub video: FormatShare,
    /// Video pieces that could not be decoded.
    pub broken_video: u32,
    /// Host's own figures (one per second while pictures go out).
    pub capture_ms: Option<Spread>,
    pub encode_ms: Option<Spread>,
    pub rtt_ms: Option<Spread>,
    pub pace_fps: Option<Spread>,
    /// Decoding here, per picture message.
    pub decode_ms: Option<Spread>,
    /// Longest time without any picture message while the screen was
    /// changing (> 0.3 s gaps only count between messages less than 2 s apart).
    pub longest_stall_ms: f32,
    pub ping_ms: Vec<f32>,
    pub ping_missed: u32,
    pub ping: Option<Spread>,
    pub refresh: Vec<RefreshSample>,
    /// Effective throughput of the full-screen probes (Mbit/s, median).
    pub throughput_mbit: Option<f32>,
    pub sharpness: Vec<Sharpness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharpness_error: Option<String>,
    pub seconds: Vec<Second>,
    /// Plain advice from [`hints`].
    pub hints: Vec<String>,
    /// What the tester said about it (what was on screen…).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// Run a test. `screenshot(index)` gives a lossless full-size picture of a
/// screen (for [`Options::sharpness`]; `None` = skip).
pub fn run(
    target: Target,
    opts: &Options,
    screenshot: Option<&dyn Fn(u8) -> Result<Frame>>,
) -> Result<Report> {
    let started = Instant::now();
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Pings are input: they need control.
    let view_only = opts.ping.is_none();
    let h = SessionHandle::start(target, opts.quality, view_only, Arc::new(|| {}));
    h.record();
    if opts.relay_only {
        h.relay_only();
    }
    let live = wait(&h, CONNECT_WAIT, "connecting", |s| {
        (s.state == ConnState::Live).then_some(())
    });
    live?;
    let connect_ms = ms(started.elapsed());
    let live_at = Instant::now();
    let (monitors, host_video) = {
        let s = h.shared.lock().unwrap();
        (s.monitors.clone(), s.helper_video)
    };
    if monitors.is_empty() {
        bail!("the computer shows no screen (nobody signed in to a desktop?)");
    }
    let watched: Vec<u8> = monitors
        .iter()
        .map(|m| m.index)
        .filter(|i| opts.monitors.as_ref().is_none_or(|w| w.contains(i)))
        .collect();
    if watched.is_empty() {
        bail!("none of the asked screens exists");
    }
    h.send(SessionMsg::Watch {
        monitors: watched.clone(),
    });
    // Every watched screen complete.
    let first = wait(&h, CONNECT_WAIT, "waiting for the first picture", |s| {
        let log = s.log.as_ref()?;
        let done = watched.iter().all(|&m| {
            s.canvases.get(&m).is_some_and(|c| c.frame.is_some())
                && log.pictures.iter().any(|p| p.monitor == m && p.last)
        });
        done.then(|| ms(live_at.elapsed()))
    })
    .ok();
    let first_kb = kb(h
        .shared
        .lock()
        .unwrap()
        .log
        .as_ref()
        .map_or(0, |l| l.pictures.iter().map(|p| p.bytes).sum()));

    // ---- measuring
    let measure_start = Instant::now();
    let deadline = measure_start + Duration::from_secs_f32(opts.secs.max(1.0));
    let mut refresh = Vec::new();
    let mut pings = Vec::new();
    let mut missed = 0;
    let mut routes: Vec<(f32, String)> = Vec::new();
    let note_route = |routes: &mut Vec<(f32, String)>| {
        let r = h.shared.lock().unwrap().route.short().to_string();
        if routes.last().is_none_or(|(_, last)| *last != r) {
            routes.push((measure_start.elapsed().as_secs_f32(), r));
        }
    };
    note_route(&mut routes);
    std::thread::sleep(Duration::from_millis(500).min(deadline - Instant::now()));
    while Instant::now() < deadline {
        if closed(&h) {
            break;
        }
        note_route(&mut routes);
        let mut probed = false;
        if let Some(spot) = opts.ping
            && Instant::now() + PING_GAP < deadline
        {
            match ping_probe(&h, spot) {
                Some(v) => pings.push(v),
                None => missed += 1,
            }
            probed = true;
        }
        // Full screens are slow on a slow link: one at most every other round.
        if opts.refresh
            && Instant::now() + Duration::from_secs(1) < deadline
            && (opts.ping.is_none() || pings.len() + missed as usize > 2 * refresh.len())
        {
            refresh.push(refresh_probe(&h, &watched));
            probed = true;
        }
        if !probed {
            std::thread::sleep(Duration::from_millis(200).min(deadline - Instant::now()));
        }
    }
    let measure_end = Instant::now();
    note_route(&mut routes);

    // ---- sharpness, once still
    let mut sharpness = Vec::new();
    let mut sharpness_error = None;
    if opts.sharpness
        && let Some(shot) = screenshot
        && !closed(&h)
    {
        wait_quiet(&h, Duration::from_secs(1), Duration::from_secs(4));
        for &m in &watched {
            match shot(m) {
                Ok(real) => {
                    let s = h.shared.lock().unwrap();
                    if let Some(got) = s.canvases.get(&m).and_then(|c| c.frame.as_ref()) {
                        sharpness.push(compare(m, got, &real));
                    }
                }
                Err(e) => sharpness_error = Some(format!("{e:#}")),
            }
        }
    }

    let s = h.shared.lock().unwrap();
    let log = s.log.clone().unwrap_or_default();
    let (route, route_why) = match &s.route {
        crate::net::Route::Relay { .. } if opts.relay_only => (
            "via relay".to_string(),
            Some("relay_only asked".to_string()),
        ),
        crate::net::Route::Relay { why, .. } => ("via relay".to_string(), why.clone()),
        r => (r.short().to_string(), None),
    };
    let mut report = summarize(&log, &watched, measure_start, measure_end);
    report.when = when;
    report.computer = s.hostname.clone();
    report.os = s.os.clone();
    report.host_version = s.host_version.clone();
    report.screens = monitors
        .iter()
        .filter(|m| watched.contains(&m.index))
        .map(|m| (m.index, m.width, m.height))
        .collect();
    report.quality = Some(opts.quality.for_helper(host_video));
    report.host_video = host_video;
    report.route = route;
    report.route_why = route_why;
    report.route_changes = if routes.len() > 1 { routes } else { Vec::new() };
    report.connect_ms = connect_ms;
    report.first_picture_ms = first;
    report.first_picture_kb = first_kb;
    report.ping = Spread::of(&pings);
    report.ping_ms = pings;
    report.ping_missed = missed;
    report.throughput_mbit = median(
        refresh
            .iter()
            .filter_map(|r: &RefreshSample| {
                let t = r.settled_ms.or(r.full_ms)?;
                (t > 0.0 && r.kb > 50.0).then(|| r.kb * 8.0 / 1024.0 / (t / 1000.0))
            })
            .collect(),
    );
    report.refresh = refresh;
    report.sharpness = sharpness;
    report.sharpness_error = sharpness_error;
    drop(s);
    report.hints = hints(&report);
    Ok(report)
}

/// The figures that come from the recorded messages alone.
pub fn summarize(log: &StreamLog, watched: &[u8], from: Instant, to: Instant) -> Report {
    let secs = to.saturating_duration_since(from).as_secs_f32().max(0.001);
    let inside: Vec<&PictureArrival> = log
        .pictures
        .iter()
        .filter(|p| p.at >= from && p.at <= to)
        .collect();
    let screens = watched.len().max(1) as f32;
    let complete = inside.iter().filter(|p| p.last).count() as f32;
    let bytes: usize = inside.iter().map(|p| p.bytes).sum();
    let share = |f: TileFormat| {
        let of: Vec<_> = inside.iter().filter(|p| p.format == f).collect();
        FormatShare {
            messages: of.len() as u32,
            kb: kb(of.iter().map(|p| p.bytes).sum()),
        }
    };
    let (jpeg, png, video) = (
        share(TileFormat::Jpeg),
        share(TileFormat::Png),
        share(TileFormat::H264),
    );
    let n = secs.ceil().max(1.0) as usize;
    let mut seconds: Vec<Second> = (0..n)
        .map(|i| {
            let lo = from + Duration::from_secs(i as u64);
            let hi = (lo + Duration::from_secs(1)).min(to);
            let span = hi.saturating_duration_since(lo).as_secs_f32().max(0.05);
            let these = inside.iter().filter(|p| p.at >= lo && p.at < hi);
            let (c, b) = these.fold((0usize, 0usize), |(c, b), p| {
                (c + p.last as usize, b + p.bytes)
            });
            let rtt: Vec<f32> = log
                .timings
                .iter()
                .filter(|(at, _)| *at >= lo && *at < hi)
                .filter_map(|(_, t)| t.rtt_ms)
                .collect();
            Second {
                fps: c as f32 / screens / span,
                kbps: kb(b) / span,
                rtt_ms: median(rtt),
            }
        })
        .collect();
    seconds.iter_mut().for_each(|s| {
        s.fps = round1(s.fps);
        s.kbps = round1(s.kbps);
    });
    let timings: Vec<_> = log
        .timings
        .iter()
        .filter(|(at, _)| *at >= from && *at <= to)
        .map(|(_, t)| *t)
        .collect();
    let mut stall = 0f32;
    for w in inside.windows(2) {
        let gap = ms(w[1].at.duration_since(w[0].at));
        if gap > 300.0 && gap < 2000.0 {
            stall = stall.max(gap);
        }
    }
    Report {
        measured_secs: secs,
        fps: complete / screens / secs,
        kbps: kb(bytes) / secs,
        peak_kbps: seconds.iter().map(|s| s.kbps).fold(0.0, f32::max),
        jpeg,
        png,
        video,
        broken_video: log.broken,
        capture_ms: Spread::of(&timings.iter().map(|t| t.capture_ms).collect::<Vec<_>>()),
        encode_ms: Spread::of(&timings.iter().map(|t| t.encode_ms).collect::<Vec<_>>()),
        rtt_ms: Spread::of(&timings.iter().filter_map(|t| t.rtt_ms).collect::<Vec<_>>()),
        pace_fps: Spread::of(
            &timings
                .iter()
                .filter_map(|t| t.pace_fps)
                .collect::<Vec<_>>(),
        ),
        decode_ms: Spread::of(&inside.iter().map(|p| ms(p.decode)).collect::<Vec<_>>()),
        longest_stall_ms: stall,
        seconds,
        ..Report::default()
    }
}

/// Plain advice: what limits this connection and which setting would help.
pub fn hints(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    let q = r.quality;
    let rtt = r.rtt_ms.map(|s| s.p50);
    if r.route == "via relay" {
        out.push(format!(
            "Pictures go through the relay{}: every click travels viewer → relay → computer and back.",
            r.route_why
                .as_ref()
                .map_or(String::new(), |w| format!(" (no direct path: {w})"))
        ));
    }
    // Relay → direct at the start is how every session begins; going back is not.
    let fell_back = r
        .route_changes
        .windows(2)
        .any(|w| w[0].1.starts_with("direct") && w[1].1 == "via relay");
    if fell_back {
        out.push(format!(
            "The path changed while measuring ({}): the direct connection is unstable.",
            r.route_changes
                .iter()
                .map(|(t, p)| format!("{t:.0} s {p}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if r.route == "direct (LAN)" {
        out.push("Direct inside the local network: the quickest path there is.".into());
    }
    if let Some(rtt) = rtt {
        if rtt >= 150.0 {
            out.push(format!(
                "Round trip {rtt:.0} ms is long: prefer small pictures (video or JPEG, lower scale) over sharp lossless ones."
            ));
        } else if rtt <= 30.0 {
            out.push(format!(
                "Round trip {rtt:.0} ms is short: the link itself adds little delay."
            ));
        }
    }
    if let (Some(rtt), Some(p)) = (rtt, r.rtt_ms)
        && p.p95 > rtt * 3.0
        && p.p95 > 100.0
    {
        out.push(format!(
            "The round trip jumps (middle {rtt:.0} ms, worst 5 % {:.0} ms): pictures queue up somewhere, a sign of a link at its limit or a busy Wi-Fi.",
            p.p95
        ));
    }
    let host_ms = r.capture_ms.map_or(0.0, |c| c.p50) + r.encode_ms.map_or(0.0, |e| e.p50);
    if host_ms >= 40.0 {
        out.push(format!(
            "The remote computer needs {host_ms:.0} ms per picture to read and compress the screen: its CPU limits the pace{}.",
            if q.is_some_and(|q| q.codec == crate::quality::Codec::Png) {
                " (lossless PNG is the slowest to compress)"
            } else {
                ""
            }
        ));
    }
    if let Some(d) = r.decode_ms
        && d.p95 >= 30.0
    {
        out.push(format!(
            "Decoding here takes up to {:.0} ms per picture: this computer is slow to show it.",
            d.p95
        ));
    }
    if let Some(t) = r.throughput_mbit {
        let full = r
            .refresh
            .iter()
            .filter_map(|s| s.full_ms)
            .collect::<Vec<_>>();
        if let Some(full) = median(full) {
            out.push(format!(
                "A whole new screen (switching windows) takes {full:.0} ms and about {:.0} KB; the link delivered ~{t:.1} Mbit/s.",
                median(r.refresh.iter().map(|s| s.kb).collect()).unwrap_or(0.0)
            ));
            if full >= 700.0 {
                out.push(
                    "Over 0.7 s for a full screen feels sluggish: use video (Balanced) or Fast, or a lower scale.".into(),
                );
            }
        }
    }
    if let Some(p) = r.ping {
        let feel = match p.p50 {
            v if v < 80.0 => "feels instant",
            v if v < 150.0 => "feels responsive",
            v if v < 250.0 => "is noticeable",
            _ => "feels laggy",
        };
        out.push(format!(
            "Input → visible on screen here: {:.0} ms typical, {:.0} ms worst; it {feel}.",
            p.p50, p.max
        ));
    }
    if r.ping_missed > 0 {
        out.push(format!(
            "{} latency probe(s) never showed within {} s (the ping overlay may not work on this computer, or the picture stalled).",
            r.ping_missed,
            PING_WAIT.as_secs()
        ));
    }
    if r.broken_video > 0 {
        out.push(format!(
            "{} video pieces could not be decoded (lost or out of order): each costs a full refresh.",
            r.broken_video
        ));
    }
    if let Some(q) = q
        && q.codec == crate::quality::Codec::Video
        && !r.host_video
    {
        out.push("This host can't send video: it got Auto pictures instead.".into());
    }
    if let Some(worst) = r
        .sharpness
        .iter()
        .filter_map(|s| s.psnr_db)
        .fold(None, |a: Option<f32>, v| Some(a.map_or(v, |a| a.min(v))))
        && worst < 32.0
    {
        out.push(format!(
            "The still picture is visibly softer than the screen ({worst:.1} dB): text may look blurry."
        ));
    }
    if r.longest_stall_ms >= 700.0 {
        out.push(format!(
            "The picture stalled for {:.0} ms once while things were changing.",
            r.longest_stall_ms
        ));
    }
    out
}

/// Ask for every watched screen again and time it.
fn refresh_probe(h: &SessionHandle, watched: &[u8]) -> RefreshSample {
    wait_quiet(h, Duration::from_millis(300), PROBE_QUIET_LIMIT);
    let (from, sizes) = {
        let s = h.shared.lock().unwrap();
        let sizes: Vec<(u8, u64)> = watched
            .iter()
            .map(|&m| {
                let px = s
                    .canvases
                    .get(&m)
                    .and_then(|c| c.frame.as_ref())
                    .map_or(1, |f| f.width as u64 * f.height as u64);
                (m, px)
            })
            .collect();
        (s.log.as_ref().map_or(0, |l| l.pictures.len()), sizes)
    };
    let t0 = Instant::now();
    h.send(SessionMsg::Refresh);
    // Complete: since the refresh, ≥ 90 % of the screen arrived and a last part came.
    let full = wait(h, REFRESH_WAIT.as_secs_f32(), "refresh", |s| {
        let new = &s.log.as_ref()?.pictures[from..];
        let done = sizes.iter().all(|&(m, px)| {
            let mut area = 0u64;
            new.iter().filter(|p| p.monitor == m).any(|p| {
                area += p.area as u64;
                p.last && area * 10 >= px * 9
            })
        });
        done.then(|| ms(t0.elapsed()))
    })
    .ok();
    let settled = full.and_then(|_| {
        wait_quiet(h, QUIET, REFRESH_WAIT).then(|| {
            let s = h.shared.lock().unwrap();
            s.log
                .as_ref()
                .and_then(|l| l.pictures[from..].last())
                .map(|p| ms(p.at.saturating_duration_since(t0)))
        })?
    });
    let bytes = {
        let s = h.shared.lock().unwrap();
        s.log
            .as_ref()
            .map_or(0, |l| l.pictures[from..].iter().map(|p| p.bytes).sum())
    };
    RefreshSample {
        full_ms: full,
        settled_ms: settled,
        kb: kb(bytes),
    }
}

/// Ping a spot and time until the picture there changes. `None` = never.
fn ping_probe(h: &SessionHandle, (mon, x, y): (u8, f32, f32)) -> Option<f32> {
    wait_quiet(h, Duration::from_millis(300), PROBE_QUIET_LIMIT);
    let region = |s: &crate::net::SessionShared| -> Option<Vec<[u8; 4]>> {
        let f = s.canvases.get(&mon)?.frame.as_ref()?;
        let cx = ((x * f.width as f32) as u32).min(f.width - 1);
        let cy = ((y * f.height as f32) as u32).min(f.height - 1);
        let mut out = Vec::new();
        for py in cy.saturating_sub(PING_BOX)..=(cy + PING_BOX).min(f.height - 1) {
            for px in cx.saturating_sub(PING_BOX)..=(cx + PING_BOX).min(f.width - 1) {
                out.push(f.pixel(px, py));
            }
        }
        Some(out)
    };
    let before = region(&h.shared.lock().unwrap())?;
    let t0 = Instant::now();
    h.send(SessionMsg::Input {
        event: InputEvent::Ping { mon, x, y },
    });
    let mut seen = None;
    while t0.elapsed() < PING_WAIT {
        if let Some(now) = region(&h.shared.lock().unwrap())
            && now.len() == before.len()
            && now
                .iter()
                .zip(&before)
                .any(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 24))
        {
            seen = Some(ms(t0.elapsed()));
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    // Let the ripples end before the next probe.
    if let Some(rest) = (t0 + PING_GAP).checked_duration_since(Instant::now()) {
        std::thread::sleep(rest);
    }
    seen
}

/// Received picture `got` against the lossless `real` (scaled to `got`).
pub fn compare(screen: u8, got: &Frame, real: &Frame) -> Sharpness {
    let real = if (real.width, real.height) == (got.width, got.height) {
        real.clone()
    } else {
        crate::codec::scale(real, got.width, got.height)
    };
    let (mut sq, mut exact, mut n) = (0f64, 0u64, 0u64);
    for (a, b) in got.rgba.chunks_exact(4).zip(real.rgba.chunks_exact(4)) {
        let mut close = true;
        for i in 0..3 {
            let d = a[i] as f64 - b[i] as f64;
            sq += d * d;
            close &= d.abs() <= 2.0;
        }
        exact += close as u64;
        n += 1;
    }
    let mse = sq / (n.max(1) * 3) as f64;
    Sharpness {
        screen,
        psnr_db: (mse > 0.0).then(|| round1((10.0 * (255.0f64 * 255.0 / mse).log10()) as f32)),
        exact_pct: round1(exact as f32 * 100.0 / n.max(1) as f32),
        width: got.width,
        height: got.height,
    }
}

/// Wait until no picture message came for `quiet` (at most `limit`).
/// False = the screen kept changing.
fn wait_quiet(h: &SessionHandle, quiet: Duration, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        let last = h
            .shared
            .lock()
            .unwrap()
            .log
            .as_ref()
            .and_then(|l| l.pictures.last().map(|p| p.at));
        if last.is_none_or(|t| t.elapsed() >= quiet) {
            return true;
        }
        if Instant::now() >= end || closed(h) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn closed(h: &SessionHandle) -> bool {
    matches!(h.shared.lock().unwrap().state, ConnState::Closed(_))
}

/// Wait until `f` gives something (or the session closes, or time runs out).
fn wait<T>(
    h: &SessionHandle,
    secs: impl Into<WaitSecs>,
    what: &str,
    mut f: impl FnMut(&mut crate::net::SessionShared) -> Option<T>,
) -> Result<T> {
    let limit = secs.into().0;
    let end = Instant::now() + limit;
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
            return Err(anyhow::anyhow!(
                "{what}: nothing within {:.0} s",
                limit.as_secs_f32()
            ))
            .context("stream test");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct WaitSecs(Duration);
impl From<Duration> for WaitSecs {
    fn from(d: Duration) -> Self {
        WaitSecs(d)
    }
}
impl From<f32> for WaitSecs {
    fn from(s: f32) -> Self {
        WaitSecs(Duration::from_secs_f32(s))
    }
}

fn ms(d: Duration) -> f32 {
    round1(d.as_secs_f32() * 1000.0)
}

fn kb(bytes: usize) -> f32 {
    round1(bytes as f32 / 1024.0)
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn median(mut v: Vec<f32>) -> Option<f32> {
    v.retain(|x| x.is_finite());
    v.sort_by(f32::total_cmp);
    (!v.is_empty()).then(|| v[v.len() / 2])
}

/// Middle full-screen probe time (complete).
pub fn median_full(r: &Report) -> Option<f32> {
    median(r.refresh.iter().filter_map(|s| s.full_ms).collect())
}

/// Where every report is kept: `stream-tests.jsonl` in the app's folder.
pub fn log_path() -> std::path::PathBuf {
    crate::config::viewer_dir().join("stream-tests.jsonl")
}

/// Append a report to `path` (one JSON line; normally [`log_path`]).
pub fn save(path: &std::path::Path, r: &Report) -> Result<std::path::PathBuf> {
    use std::io::Write;
    let path = path.to_path_buf();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    writeln!(f, "{}", serde_json::to_string(r)?)?;
    Ok(path)
}

/// The reports saved in `path`, oldest first (lines that don't read are skipped).
pub fn load(path: &std::path::Path) -> Vec<Report> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The settings in a few words: "video q60 100% ≤30fps auto, optimised".
pub fn quality_words(q: &Quality) -> String {
    let codec = match q.codec {
        crate::quality::Codec::Auto => "auto",
        crate::quality::Codec::Jpeg => "jpeg",
        crate::quality::Codec::Png => "png",
        crate::quality::Codec::Video => "video",
    };
    format!(
        "{codec} q{} {}% ≤{}fps{} {}",
        q.jpeg_quality,
        q.scale_pct,
        q.max_fps,
        if q.auto_fps { " auto" } else { "" },
        q.color.short_label().to_lowercase()
    )
}

/// A report for people (and the assistant), a few lines.
pub fn describe(r: &Report) -> String {
    let sp = |s: &Option<Spread>| {
        s.map_or("–".into(), |s| {
            format!("{:.0} (p95 {:.0}, max {:.0})", s.p50, s.p95, s.max)
        })
    };
    let mut t = format!(
        "{} · {} · host {} · screens {}\nSettings: {}\nPath: {}{}\n",
        r.computer,
        r.os,
        r.host_version,
        r.screens
            .iter()
            .map(|(i, w, h)| format!("{}: {w}×{h}", i + 1))
            .collect::<Vec<_>>()
            .join(", "),
        r.quality.as_ref().map_or("–".into(), quality_words),
        r.route,
        r.route_why
            .as_ref()
            .map_or(String::new(), |w| format!(" ({w})")),
    );
    t += &format!(
        "Connect {:.0} ms · first full picture {} ({:.0} KB)\n",
        r.connect_ms,
        r.first_picture_ms
            .map_or("never".into(), |v| format!("{v:.0} ms after")),
        r.first_picture_kb
    );
    t += &format!(
        "Measured {:.1} s: {:.1} pictures/s per screen, {:.0} KB/s (peak {:.0}); jpeg {:.0} KB, png {:.0} KB, video {:.0} KB\n",
        r.measured_secs, r.fps, r.kbps, r.peak_kbps, r.jpeg.kb, r.png.kb, r.video.kb
    );
    t += &format!(
        "Host ms: capture {} · compress {} · round trip {} · auto pace {} fps\nDecode here ms: {}\n",
        sp(&r.capture_ms),
        sp(&r.encode_ms),
        sp(&r.rtt_ms),
        sp(&r.pace_fps),
        sp(&r.decode_ms)
    );
    if !r.refresh.is_empty() {
        t += &format!(
            "Full screen probes (complete / sharp+quiet / KB): {}\n",
            r.refresh
                .iter()
                .map(|s| format!(
                    "{}/{}/{:.0}",
                    s.full_ms.map_or("–".into(), |v| format!("{v:.0}")),
                    s.settled_ms.map_or("–".into(), |v| format!("{v:.0}")),
                    s.kb
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !r.ping_ms.is_empty() || r.ping_missed > 0 {
        t += &format!(
            "Input → visible (ping probes) ms: {}{}\n",
            r.ping_ms
                .iter()
                .map(|v| format!("{v:.0}"))
                .collect::<Vec<_>>()
                .join(", "),
            if r.ping_missed > 0 {
                format!(" ({} not seen)", r.ping_missed)
            } else {
                String::new()
            }
        );
    }
    for s in &r.sharpness {
        t += &format!(
            "Sharpness screen {}: {} dB, {:.1} % pixels exact ({}×{} received)\n",
            s.screen + 1,
            s.psnr_db.map_or("identical".into(), |v| format!("{v:.1}")),
            s.exact_pct,
            s.width,
            s.height
        );
    }
    if let Some(e) = &r.sharpness_error {
        t += &format!("Sharpness: no screenshot ({e})\n");
    }
    t += &format!(
        "Per second (fps/KB/s): {}\n",
        r.seconds
            .iter()
            .map(|s| format!("{:.0}/{:.0}", s.fps, s.kbps))
            .collect::<Vec<_>>()
            .join(" ")
    );
    if !r.hints.is_empty() {
        t += "\nWhat it means:\n";
        for h in &r.hints {
            t += &format!("- {h}\n");
        }
    }
    t
}

// ---------------------------------------------------------------- real sessions

/// How the picture of a real session went: what a host reports to the
/// relay's audit log (`audit::Action::Stream`, event `stream`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamSummary {
    pub secs: u32,
    /// Complete pictures sent (all screens).
    pub pictures: u32,
    pub kb: u32,
    /// Share of the bytes that went on the direct path…
    pub direct_pct: u8,
    /// …and whether that path was inside one local network (else across the internet).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lan: bool,
    pub video_kb: u32,
    pub jpeg_kb: u32,
    pub png_kb: u32,
    /// Picture sent → acked (middle, worst 5 %).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_p95_ms: Option<u32>,
    /// Per picture on the host (middle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_ms: Option<u32>,
    /// The automatic pace (middle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace_fps: Option<f32>,
    /// Why pictures went through the relay instead of the direct path, as
    /// the host saw it ([`crate::direct::DirectState::why_not`]): the last
    /// real reason, else "looking for a direct path" (the first moments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_why: Option<String>,
    /// The viewer's settings last asked ([`quality_words`]).
    #[serde(default)]
    pub settings: String,
}

/// Fewer pictures than this are not reported.
pub const MIN_PICTURES: u32 = 3;

/// How often a host reports a session's picture while it goes on.
pub const REPORT_EVERY: Duration = Duration::from_secs(300);

/// Counts what a host session sends (`host::run_session` shows it every
/// outgoing message) → [`StreamSummary`].
#[derive(Debug)]
pub struct Tally {
    since: Instant,
    pictures: u32,
    bytes: u64,
    direct_bytes: u64,
    lan: bool,
    format_bytes: [u64; 3],
    rtt: Vec<f32>,
    capture: Vec<f32>,
    encode: Vec<f32>,
    pace: Vec<f32>,
    relay_why: Option<&'static str>,
    settings: String,
}

impl Tally {
    pub fn new(now: Instant) -> Tally {
        Tally {
            since: now,
            pictures: 0,
            bytes: 0,
            direct_bytes: 0,
            lan: false,
            format_bytes: [0; 3],
            rtt: Vec::new(),
            capture: Vec::new(),
            encode: Vec::new(),
            pace: Vec::new(),
            relay_why: None,
            settings: String::new(),
        }
    }

    /// The viewer asked for these settings.
    pub fn quality(&mut self, q: &Quality) {
        self.settings = quality_words(q);
    }

    /// A message going to the viewer (`direct`: on the direct path, to this
    /// peer; else `relay_why` says why not).
    pub fn sent(
        &mut self,
        m: &tokio_tungstenite::tungstenite::Message,
        direct: Option<std::net::SocketAddr>,
        relay_why: Option<&'static str>,
    ) {
        use tokio_tungstenite::tungstenite::Message;
        match m {
            Message::Binary(b) => {
                let Some((h, _)) = crate::proto::TileHeader::decode(b) else {
                    return;
                };
                self.bytes += b.len() as u64;
                if let Some(peer) = direct {
                    self.direct_bytes += b.len() as u64;
                    self.lan |= crate::direct::is_lan(peer.ip());
                } else if let Some(why) = relay_why
                    && !(crate::direct::passing(why)
                        && self.relay_why.is_some_and(|w| !crate::direct::passing(w)))
                {
                    self.relay_why = Some(why);
                }
                self.format_bytes[(h.format as usize).min(2)] += b.len() as u64;
                self.pictures += h.is_last() as u32;
            }
            Message::Text(t) if t.contains("\"t\":\"timing\"") => {
                if let Ok(SessionMsg::Timing {
                    capture_ms,
                    encode_ms,
                    rtt_ms,
                    pace_fps,
                }) = serde_json::from_str(t)
                    && self.capture.len() < 4000
                {
                    self.capture.push(capture_ms);
                    self.encode.push(encode_ms);
                    self.rtt.extend(rtt_ms);
                    self.pace.extend(pace_fps);
                }
            }
            _ => {}
        }
    }

    /// The summary since the last one, if pictures went out (and it is time:
    /// `force` at the end of the session).
    pub fn take(&mut self, now: Instant, force: bool) -> Option<StreamSummary> {
        // A stray first picture (an MCP or files-only session says `Watch []`
        // just after it) tells nothing about the connection.
        if self.pictures < MIN_PICTURES || (!force && now.duration_since(self.since) < REPORT_EVERY)
        {
            return None;
        }
        let p = |v: &[f32], q: f32| Spread::of(v).map(|s| if q > 0.9 { s.p95 } else { s.p50 });
        let kb = |b: u64| (b / 1024) as u32;
        let out = StreamSummary {
            secs: now.duration_since(self.since).as_secs() as u32,
            pictures: self.pictures,
            kb: kb(self.bytes),
            direct_pct: (self.direct_bytes * 100 / self.bytes.max(1)) as u8,
            lan: self.lan,
            jpeg_kb: kb(self.format_bytes[TileFormat::Jpeg as usize]),
            png_kb: kb(self.format_bytes[TileFormat::Png as usize]),
            video_kb: kb(self.format_bytes[TileFormat::H264 as usize]),
            rtt_ms: p(&self.rtt, 0.5).map(|v| v.round() as u32),
            rtt_p95_ms: p(&self.rtt, 0.95).map(|v| v.round() as u32),
            capture_ms: p(&self.capture, 0.5).map(|v| v.round() as u32),
            encode_ms: p(&self.encode, 0.5).map(|v| v.round() as u32),
            pace_fps: p(&self.pace, 0.5).map(round1),
            relay_why: self.relay_why.map(str::to_string),
            settings: self.settings.clone(),
        };
        let settings = std::mem::take(&mut self.settings);
        *self = Tally::new(now);
        self.settings = settings;
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::HostTiming;

    fn arrival(at: Instant, bytes: usize, format: TileFormat, last: bool) -> PictureArrival {
        PictureArrival {
            at,
            bytes,
            format,
            monitor: 0,
            last,
            seq: 1,
            area: 100,
            decode: Duration::from_millis(2),
        }
    }

    #[test]
    fn summary_counts_pictures_bytes_and_host_times_inside_the_window() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut log = StreamLog::default();
        log.pictures
            .push(arrival(at(0), 999_999, TileFormat::Png, true)); // before: not counted
        for i in 0..10 {
            log.pictures.push(arrival(
                at(100 + i * 100),
                10 * 1024,
                TileFormat::H264,
                true,
            ));
        }
        log.pictures
            .push(arrival(at(1500), 2048, TileFormat::Png, false));
        for (ms, rtt) in [(1100, 20.0), (1900, 40.0)] {
            log.timings.push((
                at(ms),
                HostTiming {
                    capture_ms: 5.0,
                    encode_ms: 10.0,
                    rtt_ms: Some(rtt),
                    pace_fps: Some(25.0),
                },
            ));
        }
        let r = summarize(&log, &[0], at(50), at(2050));
        assert!((r.fps - 5.0).abs() < 0.1, "10 pictures in 2 s: {}", r.fps);
        assert_eq!(r.video.messages, 10);
        assert_eq!(r.video.kb, 100.0);
        assert_eq!(r.png.kb, 2.0);
        assert_eq!(r.seconds.len(), 2);
        assert_eq!(r.seconds[1].rtt_ms, Some(40.0));
        let rtt = r.rtt_ms.unwrap();
        assert_eq!((rtt.min, rtt.max), (20.0, 40.0));
        assert_eq!(r.decode_ms.unwrap().p50, 2.0);
        // 100 ms between messages, then 500 ms before the PNG part.
        assert_eq!(r.longest_stall_ms, 500.0);
    }

    #[test]
    fn spread_and_sharpness() {
        let s = Spread::of(&[1.0, 2.0, 3.0, 4.0, 100.0]).unwrap();
        assert_eq!((s.min, s.p50, s.max), (1.0, 3.0, 100.0));
        assert!(Spread::of(&[]).is_none());
        let a = Frame::filled(8, 8, [100, 100, 100, 255]);
        let same = compare(0, &a, &a);
        assert_eq!((same.psnr_db, same.exact_pct), (None, 100.0));
        let b = Frame::filled(16, 16, [110, 100, 100, 255]); // scaled down to 8×8
        let off = compare(0, &a, &b);
        assert_eq!(off.exact_pct, 0.0);
        let db = off.psnr_db.unwrap();
        // One channel 10 levels off: MSE 100/3.
        assert!((db - 32.9).abs() < 0.1, "{db}");
    }

    #[test]
    fn hints_name_the_limit() {
        let r = Report {
            route: "via relay".into(),
            route_why: Some("hard NAT".into()),
            rtt_ms: Spread::of(&[200.0, 210.0]),
            capture_ms: Spread::of(&[30.0]),
            encode_ms: Spread::of(&[25.0]),
            ping: Spread::of(&[300.0]),
            ..Report::default()
        };
        let h = hints(&r).join("\n");
        assert!(h.contains("hard NAT"), "{h}");
        assert!(
            h.contains("Round trip 205 ms") || h.contains("Round trip 210 ms"),
            "{h}"
        );
        assert!(h.contains("its CPU limits"), "{h}");
        assert!(h.contains("laggy"), "{h}");
    }

    #[test]
    fn a_session_tally_reports_every_few_minutes_and_at_the_end() {
        use tokio_tungstenite::tungstenite::Message;
        let t0 = Instant::now();
        let mut t = Tally::new(t0);
        assert_eq!(t.take(t0, true), None, "nothing sent, nothing to say");
        t.quality(&Quality::preset(crate::quality::Preset::Balanced));
        let tile = |format, last| {
            crate::proto::TileHeader {
                monitor: 0,
                format,
                flags: if last { crate::proto::FLAG_LAST } else { 0 },
                frame_w: 10,
                frame_h: 10,
                x: 0,
                y: 0,
                w: 10,
                h: 10,
                seq: 1,
            }
            .encode(&[0u8; 2028])
        };
        let lan_peer = Some("192.168.1.20:5000".parse().unwrap());
        t.sent(
            &Message::Binary(tile(TileFormat::H264, true).into()),
            lan_peer,
            None,
        );
        t.sent(
            &Message::Binary(tile(TileFormat::Png, false).into()),
            None,
            None,
        );
        t.sent(
            &Message::Binary(tile(TileFormat::Png, true).into()),
            None,
            None,
        );
        t.sent(
            &Message::Binary(tile(TileFormat::Png, true).into()),
            None,
            None,
        );
        let timing = serde_json::to_string(&SessionMsg::Timing {
            capture_ms: 8.0,
            encode_ms: 12.0,
            rtt_ms: Some(90.0),
            pace_fps: Some(24.0),
        })
        .unwrap();
        t.sent(&Message::Text(timing.into()), lan_peer, None);
        assert_eq!(t.take(t0 + Duration::from_secs(10), false), None, "not yet");
        let s = t.take(t0 + REPORT_EVERY, false).unwrap();
        assert_eq!((s.pictures, s.kb, s.video_kb, s.png_kb), (3, 8, 2, 6));
        assert_eq!((s.direct_pct, s.lan), (25, true));
        assert_eq!(
            (s.rtt_ms, s.capture_ms, s.pace_fps),
            (Some(90), Some(8), Some(24.0))
        );
        assert!(s.settings.starts_with("video q60"), "{}", s.settings);
        // Started over, settings kept.
        assert_eq!(t.take(t0 + REPORT_EVERY * 3, true), None);
        t.sent(
            &Message::Binary(tile(TileFormat::Jpeg, true).into()),
            None,
            None,
        );
        assert_eq!(
            t.take(t0 + REPORT_EVERY * 3, true),
            None,
            "one stray picture"
        );
        for _ in 0..2 {
            t.sent(
                &Message::Binary(tile(TileFormat::Jpeg, true).into()),
                None,
                None,
            );
        }
        let end = t.take(t0 + REPORT_EVERY * 3, true).unwrap();
        assert_eq!(
            (end.pictures, end.jpeg_kb, end.direct_pct, end.lan),
            (3, 6, 0, false)
        );
        assert!(end.settings.starts_with("video"));
    }

    #[test]
    fn the_report_says_why_pictures_went_through_the_relay() {
        use tokio_tungstenite::tungstenite::Message;
        let t0 = Instant::now();
        let pic = || {
            Message::Binary(
                crate::proto::TileHeader {
                    monitor: 0,
                    format: TileFormat::H264,
                    flags: crate::proto::FLAG_LAST,
                    frame_w: 10,
                    frame_h: 10,
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 10,
                    seq: 1,
                }
                .encode(&[0u8; 100])
                .into(),
            )
        };
        let peer = Some("203.0.113.5:4000".parse().unwrap());
        let looking = Some("looking for a direct path");
        let strict = Some("the viewer is behind a strict NAT");
        let mut t = Tally::new(t0);
        // All direct: nothing to explain (a reason given meanwhile is stale).
        for _ in 0..3 {
            t.sent(&pic(), peer, None);
        }
        let s = t.take(t0, true).unwrap();
        assert_eq!((s.direct_pct, s.relay_why), (100, None));
        // The first moments go through the relay while looking, then the
        // real reason is found: that one is reported, and stays.
        t.sent(&pic(), None, looking);
        t.sent(&pic(), None, strict);
        t.sent(&pic(), None, looking); // the next attempt starts
        let s = t.take(t0, true).unwrap();
        assert_eq!(s.relay_why.as_deref(), strict);
        // Only the start went through the relay: that is what it says.
        t.sent(&pic(), None, looking);
        t.sent(&pic(), peer, None);
        t.sent(&pic(), peer, None);
        let s = t.take(t0, true).unwrap();
        assert_eq!(s.relay_why.as_deref(), looking);
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["relay_why"], "looking for a direct path");
        // Text messages never count.
        for _ in 0..3 {
            t.sent(&pic(), peer, None);
        }
        t.sent(&Message::Text("{}".into()), None, strict);
        assert_eq!(t.take(t0, true).unwrap().relay_why, None);
    }

    /// A whole test against the in-process demo computer: pictures come,
    /// a full-screen probe completes and the ping shows up.
    #[test]
    fn demo_computer_is_measured() {
        let opts = Options {
            quality: Quality::default(),
            secs: 8.0,
            monitors: Some(vec![0]),
            ping: Some((0, 0.5, 0.5)),
            refresh: true,
            sharpness: false,
            relay_only: false,
        };
        let r = run(Target::Demo, &opts, None).unwrap();
        assert_eq!(r.screens.len(), 1);
        assert!(r.first_picture_ms.is_some(), "{r:?}");
        assert!(
            !r.refresh.is_empty() && r.refresh[0].full_ms.is_some(),
            "{r:?}"
        );
        assert!(!r.ping_ms.is_empty(), "ping seen: {r:?}");
        assert!(!describe(&r).is_empty());
    }
}
