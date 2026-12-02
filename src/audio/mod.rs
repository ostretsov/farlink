//! The remote computer's sound.
//!
//! Host: while a viewer asks ([`SessionMsg::Audio`] `on`), [`AudioService`]
//! records what the computer plays (Linux: the PulseAudio / PipeWire monitor
//! of the default output, see `pulse.rs`; Windows: WASAPI loopback, see
//! `wasapi.rs`), cuts it into 20 ms pieces, leaves out silence
//! ([`SilenceGate`]) and sends each piece as one Opus packet in a binary
//! [`crate::proto::AUDIO_MAGIC`] message, next to the pictures.
//!
//! Viewer: [`Player`] decodes the packets on its own thread and plays them on
//! this computer's default output. Never more than [`MAX_QUEUED`] pieces wait:
//! sound that comes late is dropped rather than played late.
//!
//! Neither side links a sound library: PulseAudio is loaded when sound is
//! first needed, so a computer without it just has no sound.

#[cfg(target_os = "linux")]
mod pulse;
#[cfg(windows)]
mod wasapi;

use crate::proto::SessionMsg;
use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Samples per second, per channel.
pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one piece (20 ms).
pub const FRAME: usize = 960;
/// Interleaved samples in one piece.
pub const FRAME_SAMPLES: usize = FRAME * CHANNELS;
/// Opus bits per second (stereo music sounds clean, ~12 KB/s).
pub const BITRATE: i32 = 96_000;
/// Pieces waiting to be played at most (100 ms); newer ones are dropped.
pub const MAX_QUEUED: usize = 5;
/// Quieter than this (out of 32767) counts as silence (about -72 dB).
pub const QUIET_LEVEL: i16 = 8;
/// Silent pieces still sent after the sound stops (so it fades out cleanly).
pub const QUIET_TAIL: u32 = 10;

/// Something that gives the computer's sound, 20 ms at a time.
pub trait Source {
    /// The next [`FRAME_SAMPLES`] interleaved samples, or `None` when
    /// nothing came for a while (nothing plays, on Windows): ask again.
    fn next(&mut self) -> Result<Option<Vec<i16>>>;
}

/// Somewhere to play sound.
pub trait Sink {
    /// Play interleaved samples; waits while the output's buffer is full.
    fn play(&mut self, pcm: &[i16]) -> Result<()>;
}

/// Opens a [`Sink`] (on the player's thread).
pub type SinkFactory = Arc<dyn Fn() -> Result<Box<dyn Sink>> + Send + Sync>;

/// What this computer plays (`demo`: a soft chime every few seconds).
pub fn open_source(demo: bool) -> Result<Box<dyn Source>> {
    if demo {
        return Ok(Box::new(DemoSound::default()));
    }
    #[cfg(target_os = "linux")]
    return Ok(Box::new(pulse::Stream::record_output()?));
    #[cfg(windows)]
    return Ok(Box::new(wasapi::Loopback::open()?));
    #[allow(unreachable_code)]
    {
        bail!("sound isn't supported on this system")
    }
}

/// This computer's default output.
pub fn open_sink() -> Result<Box<dyn Sink>> {
    #[cfg(target_os = "linux")]
    return Ok(Box::new(pulse::Stream::playback()?));
    #[cfg(windows)]
    return Ok(Box::new(wasapi::Render::open()?));
    #[allow(unreachable_code)]
    {
        bail!("sound isn't supported on this system")
    }
}

/// Opus encoder set up for this stream.
pub struct Encoder {
    opus: opus::Encoder,
    out: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Result<Encoder> {
        let mut opus = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::Audio)
            .context("Opus encoder")?;
        opus.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
        Ok(Encoder {
            opus,
            out: vec![0; 4000],
        })
    }

    /// One piece ([`FRAME_SAMPLES`] samples) as an Opus packet.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>> {
        if pcm.len() != FRAME_SAMPLES {
            bail!("{} samples, expected {FRAME_SAMPLES}", pcm.len());
        }
        let n = self.opus.encode(pcm, &mut self.out)?;
        Ok(self.out[..n].to_vec())
    }
}

/// Opus decoder for this stream.
pub struct Decoder {
    opus: opus::Decoder,
}

impl Decoder {
    pub fn new() -> Result<Decoder> {
        Ok(Decoder {
            opus: opus::Decoder::new(RATE, opus::Channels::Stereo).context("Opus decoder")?,
        })
    }

    /// Interleaved samples of one packet.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        // Up to 120 ms per packet is allowed by Opus.
        let mut pcm = vec![0i16; 6 * FRAME_SAMPLES];
        let per_channel = self.opus.decode(packet, &mut pcm, false)?;
        pcm.truncate(per_channel * CHANNELS);
        Ok(pcm)
    }
}

/// Leaves out pieces while nothing plays, after a short tail.
#[derive(Debug, Default)]
pub struct SilenceGate {
    quiet: u32,
}

impl SilenceGate {
    /// Should this piece be sent?
    pub fn pass(&mut self, pcm: &[i16]) -> bool {
        if pcm.iter().any(|s| s.unsigned_abs() > QUIET_LEVEL as u16) {
            self.quiet = 0;
            true
        } else {
            self.quiet = self.quiet.saturating_add(1);
            self.quiet <= QUIET_TAIL
        }
    }
}

/// The demo computer's sound: a soft two-note chime every 3 seconds.
#[derive(Debug, Default)]
pub struct DemoSound {
    pos: usize,
}

impl Source for DemoSound {
    fn next(&mut self) -> Result<Option<Vec<i16>>> {
        // Paced like a real recording.
        std::thread::sleep(Duration::from_millis(20));
        let period = 3 * RATE as usize;
        let mut pcm = Vec::with_capacity(FRAME_SAMPLES);
        for i in 0..FRAME {
            let t = (self.pos + i) % period;
            let secs = t as f32 / RATE as f32;
            let (freq, start) = if secs < 0.25 {
                (660.0, 0.0)
            } else {
                (880.0, 0.25)
            };
            let age = secs - start;
            let v = if secs < 0.9 {
                (age * freq * std::f32::consts::TAU).sin() * (-age * 6.0).exp() * 0.15
            } else {
                0.0
            };
            let s = (v * i16::MAX as f32) as i16;
            pcm.extend([s, s]);
        }
        self.pos = (self.pos + FRAME) % period;
        Ok(Some(pcm))
    }
}

/// Record from `source` and send Opus messages to `out` until `stop` (or
/// the session ends). A full `out` drops the piece: sound is never late.
pub fn send_sound(
    source: &mut dyn Source,
    out: &tokio::sync::mpsc::Sender<Message>,
    stop: &AtomicBool,
) -> Result<()> {
    let mut enc = Encoder::new()?;
    let mut gate = SilenceGate::default();
    while !stop.load(Ordering::Relaxed) {
        let Some(pcm) = source.next()? else { continue };
        if pcm.len() != FRAME_SAMPLES || !gate.pass(&pcm) || stop.load(Ordering::Relaxed) {
            continue;
        }
        let msg = Message::Binary(crate::proto::audio_encode(&enc.encode(&pcm)?).into());
        if let Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) = out.try_send(msg) {
            break;
        }
    }
    Ok(())
}

/// Host side of one session: records and sends while the viewer asks.
pub struct AudioService {
    demo: bool,
    running: Option<Arc<AtomicBool>>,
}

impl AudioService {
    pub fn new(demo: bool) -> AudioService {
        AudioService {
            demo,
            running: None,
        }
    }

    pub fn is_on(&self) -> bool {
        self.running.is_some()
    }

    /// Start or stop sending sound into `out`.
    pub fn set(&mut self, on: bool, out: &tokio::sync::mpsc::Sender<Message>) {
        if on == self.is_on() {
            return;
        }
        if let Some(stop) = self.running.take() {
            stop.store(true, Ordering::Relaxed);
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, out, demo) = (stop.clone(), out.clone(), self.demo);
        let started = std::thread::Builder::new()
            .name("sound".into())
            .spawn(move || {
                let result =
                    open_source(demo).and_then(|mut s| send_sound(s.as_mut(), &out, &stop2));
                if let Err(e) = result {
                    log::info!("sound: {e:#}");
                    let text = format!("No sound from this computer: {e:#}");
                    let _ = out.try_send(crate::direct::json(&SessionMsg::Notice { text }));
                }
            });
        if started.is_ok() {
            self.running = Some(stop);
        }
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        if let Some(stop) = self.running.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Viewer side: plays one session's sound on its own thread. Dropping it
/// stops the sound and closes the output.
pub struct Player {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    error: Arc<Mutex<Option<String>>>,
}

impl Player {
    pub fn start(open: SinkFactory) -> Player {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(MAX_QUEUED);
        let error = Arc::new(Mutex::new(None));
        let err2 = error.clone();
        let _ = std::thread::Builder::new()
            .name("sound".into())
            .spawn(move || {
                let result = (|| {
                    let mut sink = open()?;
                    let mut dec = Decoder::new()?;
                    while let Ok(packet) = rx.recv() {
                        // A broken packet is skipped, not the end of the sound.
                        match dec.decode(&packet) {
                            Ok(pcm) => sink.play(&pcm)?,
                            Err(e) => log::debug!("sound: {e}"),
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                })();
                if let Err(e) = result {
                    log::info!("sound: {e:#}");
                    *err2.lock().unwrap() = Some(format!("{e:#}"));
                }
            });
        Player { tx, error }
    }

    /// Queue one Opus packet (dropped when [`MAX_QUEUED`] are waiting).
    pub fn push(&self, packet: &[u8]) {
        let _ = self.tx.try_send(packet.to_vec());
    }

    /// Why nothing can be played (the output didn't open), if so.
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A 440 Hz tone, `amp` of full scale.
    fn tone(amp: f32, pieces: usize) -> Vec<Vec<i16>> {
        (0..pieces)
            .map(|p| {
                (0..FRAME)
                    .flat_map(|i| {
                        let t = (p * FRAME + i) as f32 / RATE as f32;
                        let s = ((t * 440.0 * std::f32::consts::TAU).sin() * amp * 32767.0) as i16;
                        [s, s]
                    })
                    .collect()
            })
            .collect()
    }

    fn rms(pcm: &[i16]) -> f32 {
        (pcm.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / pcm.len().max(1) as f32).sqrt()
    }

    #[test]
    fn opus_carries_a_tone_through_small_packets() {
        let mut enc = Encoder::new().unwrap();
        let mut dec = Decoder::new().unwrap();
        let input = tone(0.5, 25);
        let mut sizes = 0;
        let mut out = Vec::new();
        for piece in &input {
            let packet = enc.encode(piece).unwrap();
            sizes += packet.len();
            out.extend(dec.decode(&packet).unwrap());
        }
        assert_eq!(out.len(), 25 * FRAME_SAMPLES);
        // About the bitrate: 96 kbit/s = 240 bytes per 20 ms.
        assert!(sizes / 25 < 400, "{} bytes per packet", sizes / 25);
        let want = rms(&input.concat());
        let got = rms(&out[FRAME_SAMPLES * 5..]); // after the codec's start-up
        assert!((got / want - 1.0).abs() < 0.1, "level {got} vs {want}");
        assert!(enc.encode(&[0; 10]).is_err(), "wrong piece size");
    }

    #[test]
    fn silence_is_left_out_after_a_short_tail() {
        let mut gate = SilenceGate::default();
        let quiet = vec![QUIET_LEVEL; FRAME_SAMPLES];
        let loud = tone(0.1, 1).remove(0);
        assert!(gate.pass(&loud));
        let sent = (0..100).filter(|_| gate.pass(&quiet)).count();
        assert_eq!(sent, QUIET_TAIL as usize);
        assert!(gate.pass(&loud), "sound again: sent at once");
        assert!(gate.pass(&quiet));
    }

    #[test]
    fn demo_sound_chimes_and_then_is_quiet() {
        let mut demo = DemoSound::default();
        let first = demo.next().unwrap().unwrap();
        assert_eq!(first.len(), FRAME_SAMPLES);
        assert!(rms(&first) > 500.0);
        demo.pos = 2 * RATE as usize; // after the chime
        assert!(demo.next().unwrap().unwrap().iter().all(|&s| s == 0));
    }

    /// A source of `pieces` given ones, then nothing.
    struct Given(Vec<Vec<i16>>);
    impl Source for Given {
        fn next(&mut self) -> Result<Option<Vec<i16>>> {
            if self.0.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
                return Ok(None);
            }
            Ok(Some(self.0.remove(0)))
        }
    }

    #[test]
    fn sender_sends_sound_and_leaves_out_silence() {
        let mut pieces = tone(0.3, 10);
        pieces.extend(vec![vec![0; FRAME_SAMPLES]; 50]);
        let mut src = Given(pieces);
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| send_sound(&mut src, &tx, &stop).unwrap());
            std::thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
        });
        let mut dec = Decoder::new().unwrap();
        let mut n = 0;
        while let Ok(Message::Binary(b)) = rx.try_recv() {
            let packet = crate::proto::audio_decode(&b).expect("a sound message");
            assert_eq!(dec.decode(packet).unwrap().len(), FRAME_SAMPLES);
            n += 1;
        }
        assert_eq!(n, 10 + QUIET_TAIL as usize);
    }

    #[test]
    fn sender_drops_sound_when_the_session_is_backed_up() {
        let mut src = Given(tone(0.3, 20));
        let (tx, mut rx) = tokio::sync::mpsc::channel(3);
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| send_sound(&mut src, &tx, &stop).unwrap());
            std::thread::sleep(Duration::from_millis(200));
            stop.store(true, Ordering::Relaxed);
        });
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, 3, "the rest were dropped, the sender never waited");
    }

    #[test]
    fn service_starts_and_stops_with_the_viewer() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let mut svc = AudioService::new(true);
        svc.set(true, &tx);
        assert!(svc.is_on());
        svc.set(true, &tx); // no second recording
        let t = Instant::now();
        let mut got = 0;
        while got < 3 && t.elapsed() < Duration::from_secs(5) {
            if let Ok(Message::Binary(b)) = rx.try_recv() {
                assert!(crate::proto::audio_decode(&b).is_some());
                got += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got, 3, "the demo chime arrives");
        svc.set(false, &tx);
        assert!(!svc.is_on());
        std::thread::sleep(Duration::from_millis(100));
        while rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(150));
        assert!(rx.try_recv().is_err(), "nothing after muting");
    }

    /// Plays into memory, `delay` per piece.
    struct Recorder(Arc<Mutex<Vec<i16>>>, Duration);
    impl Sink for Recorder {
        fn play(&mut self, pcm: &[i16]) -> Result<()> {
            std::thread::sleep(self.1);
            self.0.lock().unwrap().extend_from_slice(pcm);
            Ok(())
        }
    }

    fn packets(pieces: Vec<Vec<i16>>) -> Vec<Vec<u8>> {
        let mut enc = Encoder::new().unwrap();
        pieces.iter().map(|p| enc.encode(p).unwrap()).collect()
    }

    fn wait_for(played: &Mutex<Vec<i16>>, samples: usize) {
        let t = Instant::now();
        while played.lock().unwrap().len() < samples && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn player_plays_what_arrives() {
        let played = Arc::new(Mutex::new(Vec::new()));
        let p2 = played.clone();
        let player = Player::start(Arc::new(move || {
            Ok(Box::new(Recorder(p2.clone(), Duration::ZERO)) as Box<dyn Sink>)
        }));
        for packet in packets(tone(0.3, 20)) {
            player.push(&packet);
            std::thread::sleep(Duration::from_millis(2));
        }
        wait_for(&played, 20 * FRAME_SAMPLES);
        assert_eq!(played.lock().unwrap().len(), 20 * FRAME_SAMPLES);
        assert!(rms(&played.lock().unwrap()[5 * FRAME_SAMPLES..]) > 3000.0);
        player.push(&[0xff, 0xff, 0xff]); // broken: skipped
        assert_eq!(player.error(), None);
    }

    #[test]
    fn player_drops_sound_that_would_be_late() {
        let played = Arc::new(Mutex::new(Vec::new()));
        let p2 = played.clone();
        // An output that takes 20 ms per piece, and 40 pieces at once.
        let player = Player::start(Arc::new(move || {
            Ok(Box::new(Recorder(p2.clone(), Duration::from_millis(20))) as Box<dyn Sink>)
        }));
        for packet in packets(tone(0.3, 40)) {
            player.push(&packet);
        }
        std::thread::sleep(Duration::from_millis(400));
        let n = played.lock().unwrap().len() / FRAME_SAMPLES;
        assert!(n <= MAX_QUEUED + 1, "{n} pieces played, the rest dropped");
        assert!(n >= 1);
    }

    #[test]
    fn player_says_why_when_there_is_no_output() {
        let player = Player::start(Arc::new(|| bail!("no sound card")));
        let t = Instant::now();
        while player.error().is_none() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(player.error().as_deref(), Some("no sound card"));
        player.push(&[1, 2, 3]); // fine: nobody plays it
    }

    /// What is recorded is the output, not a microphone: with nothing
    /// playing it is silent. `cargo test -- --ignored real_sound`
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn real_sound_is_the_output_not_a_microphone() {
        let mut rec = open_source(false).expect("recording the output");
        for _ in 0..30 {
            let p = rec.next().unwrap().unwrap();
            assert!(rms(&p) < 50.0, "nothing plays, yet rms {:.0}", rms(&p));
        }
    }

    /// The real thing on this computer: play a tone and record it back from
    /// the output's monitor. `cargo test -- --ignored real_sound --nocapture`
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn real_sound_round_trip() {
        let mut rec = open_source(false).expect("recording the output");
        let input = tone(0.2, 50);
        let player = std::thread::spawn(move || {
            let mut sink = open_sink().expect("playing");
            for p in &input {
                sink.play(p).unwrap();
            }
            std::thread::sleep(Duration::from_millis(300));
        });
        let mut loudest: f32 = 0.0;
        for _ in 0..80 {
            if let Some(p) = rec.next().unwrap() {
                loudest = loudest.max(rms(&p));
            }
        }
        player.join().unwrap();
        let want = rms(&tone(0.2, 1)[0]);
        println!("loudest recorded piece: rms {loudest:.0} (played {want:.0})");
        assert!(
            (loudest / want - 1.0).abs() < 0.3,
            "the tone comes back as loud as played"
        );
    }
}
