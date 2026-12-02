//! **Screen recording** (administrators, desktop app): a screen window's
//! picture is written to an MP4 video in the temporary folder.
//!
//! The viewer hands over a copy of the screen (with the remote pointer drawn
//! in: [`draw_pointer`]) whenever it changed, at most [`RECORD_FPS`] times a
//! second ([`Recording::due`] / [`Recording::push`]). A thread of its own
//! compresses them with OpenH264 (the encoder Farlink already carries) and
//! [`Mp4Writer`] stores them in a plain MP4 (H.264 track, variable frame
//! rate: a still screen costs nothing and the time it stayed still is kept),
//! which every player opens. The file is complete once [`Recording::stop`]
//! (or dropping the recording) has written its index at the end: a recording
//! cut off by a crash can't be played.

use anyhow::{Context, Result, bail};
use openh264::OpenH264API;
use openh264::Timestamp;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange,
    RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::codec::Frame;
use crate::desktop::PointerImage;

/// Most pictures per second in a recording.
pub const RECORD_FPS: u32 = 15;
/// A keyframe at least every this many pictures (seeking in a player).
const KEYFRAME_EVERY: u32 = RECORD_FPS * 4;
/// Pictures waiting for the encoder; more are dropped rather than piling up.
const QUEUED: usize = 3;

/// Biggest picture OpenH264 encodes (bigger screens are scaled down).
const MAX_SIDE: u32 = 3840;
const MAX_SHORT_SIDE: u32 = 2160;

/// One screen being recorded.
pub struct Recording {
    path: PathBuf,
    started: Instant,
    last_push: Option<Instant>,
    tx: Option<SyncSender<(Frame, u64)>>,
    thread: Option<JoinHandle<Result<()>>>,
    /// The encoder thread stopped with this error.
    error: Arc<Mutex<Option<String>>>,
    /// Pictures handed over / dropped because the encoder was busy.
    pub pushed: u64,
    pub dropped: u64,
}

impl Recording {
    /// Start writing `path` (made at once, so a folder that can't be written
    /// to fails here and not later).
    pub fn start(path: &Path) -> Result<Recording> {
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("can't write {}", path.display()))?;
        let (tx, rx) = sync_channel(QUEUED);
        let error = Arc::new(Mutex::new(None));
        let err = error.clone();
        let thread = std::thread::Builder::new()
            .name("farlink-record".into())
            .spawn(move || {
                let r = encode_loop(BufWriter::new(file), rx);
                if let Err(e) = &r {
                    log::warn!("recording failed: {e:#}");
                    *err.lock().unwrap() = Some(format!("{e:#}"));
                }
                r
            })?;
        Ok(Recording {
            path: path.to_path_buf(),
            started: Instant::now(),
            last_push: None,
            tx: Some(tx),
            thread: Some(thread),
            error,
            pushed: 0,
            dropped: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How long it has been recording.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Why the recording stopped working, if it did.
    pub fn failed(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    /// How long until the next picture may be taken (zero: now).
    pub fn due(&self, now: Instant) -> Duration {
        let gap = Duration::from_secs(1) / RECORD_FPS;
        self.last_push
            .map_or(Duration::ZERO, |t| gap.saturating_sub(now - t))
    }

    /// Hand over the screen as it looks at `now` (dropped if the encoder is
    /// still busy with earlier ones).
    pub fn push(&mut self, frame: Frame, now: Instant) {
        let Some(tx) = &self.tx else { return };
        self.last_push = Some(now);
        let ms = now.saturating_duration_since(self.started).as_millis() as u64;
        match tx.try_send((frame, ms)) {
            Ok(()) => self.pushed += 1,
            Err(TrySendError::Full(_)) => self.dropped += 1,
            Err(TrySendError::Disconnected(_)) => self.tx = None,
        }
    }

    /// Finish the file (its length is the time recorded until now).
    pub fn stop(mut self) -> Result<PathBuf> {
        self.finish()?;
        Ok(self.path.clone())
    }

    fn finish(&mut self) -> Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        if let Some(tx) = self.tx.take() {
            // The end time: the last picture lasts until now.
            let end = self.started.elapsed().as_millis() as u64;
            let _ = tx.send((Frame::new(0, 0), end));
        }
        match thread.join() {
            Ok(r) => r,
            Err(_) => bail!("the recording crashed"),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            log::warn!("recording {}: {e:#}", self.path.display());
        }
    }
}

/// The encoder thread: pictures in, MP4 out. An empty picture = the end.
fn encode_loop<W: Write + Seek>(out: W, rx: Receiver<(Frame, u64)>) -> Result<()> {
    let mut enc: Option<(Encoder, YUVBuffer, Mp4Writer<W>)> = None;
    let mut out = Some(out);
    let (mut w, mut h) = (0, 0);
    let mut count = 0u32;
    let mut end = 0;
    for (frame, ms) in rx {
        end = ms;
        if frame.width == 0 {
            break;
        }
        if enc.is_none() {
            (w, h) = video_size(frame.width, frame.height);
            if w < 16 || h < 16 {
                bail!("the screen is too small to record");
            }
            let encoder =
                Encoder::with_api_config(OpenH264API::from_source(), encoder_config(w, h))
                    .context("starting the H.264 encoder")?;
            let writer = Mp4Writer::new(out.take().unwrap(), w, h)?;
            enc = Some((encoder, YUVBuffer::new(w as usize, h as usize), writer));
        }
        let (encoder, yuv, writer) = enc.as_mut().unwrap();
        let picture = fit_picture(&frame, w, h);
        yuv.read_rgba8(RgbaSliceU8::new(&picture.rgba, (w as usize, h as usize)));
        if count % KEYFRAME_EVERY == 0 {
            encoder.force_intra_frame();
        }
        let bits = encoder
            .encode_at(yuv, Timestamp::from_millis(ms))
            .context("H.264 encoding")?;
        if matches!(bits.frame_type(), FrameType::Skip | FrameType::Invalid) {
            continue;
        }
        let key = bits.frame_type() == FrameType::IDR;
        writer.add(&bits.to_vec(), ms, key)?;
        count += 1;
    }
    // Nothing ever shown: the file stays empty.
    if let Some((_, _, writer)) = enc {
        writer.finish(end)?;
    }
    Ok(())
}

fn encoder_config(w: u32, h: u32) -> EncoderConfig {
    // Camera mode at low complexity: screen-content mode spends ~2.5× the
    // time for about the same size (measured for `video.rs`). A few cores,
    // so a full-HD screen keeps up with RECORD_FPS.
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 4) as u16;
    // Generous for a screen (text must stay readable); a still screen sends nothing.
    let bps = (w as f64 * h as f64 * RECORD_FPS as f64 * 0.12).clamp(500_000.0, 40_000_000.0);
    EncoderConfig::new()
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bps as u32))
        .max_frame_rate(FrameRate::from_hz(RECORD_FPS as f32))
        .skip_frames(false)
        .complexity(Complexity::Low)
        .num_threads(threads)
        .qp(QpRange::new(16, 32))
        .adaptive_quantization(false)
        .background_detection(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(0))
        // OpenH264 turns RGB into YUV the BT.601 way (limited range): say so.
        .vui(VuiConfig::bt601())
}

/// The video's size for a screen of `w` × `h`: even sides (4:2:0 colours),
/// scaled down to what H.264 level 5.2 allows.
pub fn video_size(w: u32, h: u32) -> (u32, u32) {
    let (long, short) = (w.max(h) as f64, w.min(h) as f64);
    let f = (MAX_SIDE as f64 / long)
        .min(MAX_SHORT_SIDE as f64 / short)
        .min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(w as f64 * f), even(h as f64 * f))
}

/// `f` as a `w` × `h` picture: the same size cut to even sides, else scaled
/// (a screen that changed size during the recording).
fn fit_picture(f: &Frame, w: u32, h: u32) -> std::borrow::Cow<'_, Frame> {
    use std::borrow::Cow;
    if (f.width, f.height) == (w, h) {
        return Cow::Borrowed(f);
    }
    if f.width.abs_diff(w) <= 1 && f.height.abs_diff(h) <= 1 && f.width >= w && f.height >= h {
        return Cow::Owned(f.crop(crate::codec::Rect { x: 0, y: 0, w, h }));
    }
    Cow::Owned(crate::codec::scale(f, w, h))
}

/// Draw the pointer `img` into `frame` with its hot spot at `x`, `y` (the
/// picture's pixels; parts outside are left out). `img` is straight-alpha RGBA.
pub fn draw_pointer(frame: &mut Frame, img: &PointerImage, x: i32, y: i32) {
    let (fw, fh) = (frame.width as i32, frame.height as i32);
    let (x0, y0) = (x - img.hot_x as i32, y - img.hot_y as i32);
    for py in 0..img.height as i32 {
        let ty = y0 + py;
        if ty < 0 || ty >= fh {
            continue;
        }
        for px in 0..img.width as i32 {
            let tx = x0 + px;
            if tx < 0 || tx >= fw {
                continue;
            }
            let s = ((py as u32 * img.width + px as u32) * 4) as usize;
            let Some(src) = img.rgba.get(s..s + 4) else {
                return;
            };
            let a = src[3] as u32;
            if a == 0 {
                continue;
            }
            let d = ((ty * fw + tx) * 4) as usize;
            let dst = &mut frame.rgba[d..d + 4];
            for c in 0..3 {
                dst[c] = ((src[c] as u32 * a + dst[c] as u32 * (255 - a) + 127) / 255) as u8;
            }
            dst[3] = 255;
        }
    }
}

// ------------------------------------------------------------------ MP4

/// Writes one H.264 track as an MP4 file: `ftyp`, then the pictures in
/// `mdat` as they come, and at the end the index (`moov`) plus `mdat`'s size.
pub struct Mp4Writer<W: Write + Seek> {
    out: W,
    width: u32,
    height: u32,
    /// Where `mdat`'s 64-bit size goes.
    mdat_size_at: u64,
    pos: u64,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// Per picture: where it is, how big, when (ms), keyframe.
    samples: Vec<(u64, u32, u64, bool)>,
}

/// Time scale of the file: milliseconds.
const TIMESCALE: u32 = 1000;

impl<W: Write + Seek> Mp4Writer<W> {
    pub fn new(mut out: W, width: u32, height: u32) -> Result<Self> {
        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(b"isom");
        ftyp.extend_from_slice(&0x200u32.to_be_bytes());
        for b in [b"isom", b"iso2", b"avc1", b"mp41"] {
            ftyp.extend_from_slice(b);
        }
        let ftyp = mp4_box(b"ftyp", &ftyp);
        out.write_all(&ftyp)?;
        // mdat with a 64-bit size, filled in by `finish`.
        out.write_all(&1u32.to_be_bytes())?;
        out.write_all(b"mdat")?;
        out.write_all(&0u64.to_be_bytes())?;
        let mdat_size_at = ftyp.len() as u64 + 8;
        Ok(Mp4Writer {
            out,
            width,
            height,
            mdat_size_at,
            pos: mdat_size_at + 8,
            sps: None,
            pps: None,
            samples: Vec::new(),
        })
    }

    /// One encoded picture (H.264 Annex B, as OpenH264 gives it) shown from
    /// `ms`. Parameter sets go into the index, the rest is stored with
    /// 4-byte lengths.
    pub fn add(&mut self, annex_b: &[u8], ms: u64, key: bool) -> Result<()> {
        let mut data = Vec::with_capacity(annex_b.len() + 16);
        for nal in nal_units(annex_b) {
            match nal[0] & 0x1f {
                7 => {
                    self.sps.get_or_insert_with(|| nal.to_vec());
                }
                8 => {
                    self.pps.get_or_insert_with(|| nal.to_vec());
                }
                _ => {
                    data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    data.extend_from_slice(nal);
                }
            }
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.samples.is_empty() && !key {
            bail!("the video must start with a keyframe");
        }
        // Times only go forward.
        let ms = self.samples.last().map_or(ms, |s| ms.max(s.2 + 1));
        self.out.write_all(&data)?;
        self.samples.push((self.pos, data.len() as u32, ms, key));
        self.pos += data.len() as u64;
        Ok(())
    }

    /// Write the index; the last picture lasts until `end_ms`.
    pub fn finish(mut self, end_ms: u64) -> Result<W> {
        let (Some(sps), Some(pps)) = (self.sps.clone(), self.pps.clone()) else {
            bail!("no H.264 parameter sets were made");
        };
        if sps.len() < 4 {
            bail!("H.264 parameter set too short");
        }
        let mut durations = Vec::with_capacity(self.samples.len());
        for (i, s) in self.samples.iter().enumerate() {
            let next = self.samples.get(i + 1).map_or(end_ms.max(s.2 + 1), |n| n.2);
            durations.push((next - s.2).clamp(1, u32::MAX as u64) as u32);
        }
        let total: u64 = durations.iter().map(|&d| d as u64).sum();
        let moov = self.moov(&sps, &pps, &durations, total);
        self.out.write_all(&moov)?;
        let mdat_size = self.pos - (self.mdat_size_at - 8);
        self.out.seek(SeekFrom::Start(self.mdat_size_at))?;
        self.out.write_all(&mdat_size.to_be_bytes())?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        Ok(self.out)
    }

    fn moov(&self, sps: &[u8], pps: &[u8], durations: &[u32], total: u64) -> Vec<u8> {
        let total = total.min(u32::MAX as u64) as u32;
        let (w, h) = (self.width, self.height);
        let matrix: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
        let mut m = Vec::new();
        // mvhd
        let mut b = full(0, 0);
        put32(&mut b, &[0, 0, TIMESCALE, total, 0x10000]);
        b.extend_from_slice(&0x0100u16.to_be_bytes());
        b.extend_from_slice(&[0; 10]);
        put32(&mut b, &matrix);
        b.extend_from_slice(&[0; 24]);
        put32(&mut b, &[2]);
        m.extend(mp4_box(b"mvhd", &b));
        // tkhd: enabled, in movie, in preview
        let mut tkhd = full(0, 3);
        put32(&mut tkhd, &[0, 0, 1, 0, total, 0, 0]);
        tkhd.extend_from_slice(&[0; 8]); // layer, group, volume, reserved
        put32(&mut tkhd, &matrix);
        put32(&mut tkhd, &[w << 16, h << 16]);
        // mdia
        let mut mdhd = full(0, 0);
        put32(&mut mdhd, &[0, 0, TIMESCALE, total]);
        mdhd.extend_from_slice(&[0x55, 0xc4, 0, 0]); // "und"
        let mut hdlr = full(0, 0);
        put32(&mut hdlr, &[0]);
        hdlr.extend_from_slice(b"vide");
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.extend_from_slice(b"Farlink screen\0");
        // minf
        let mut vmhd = full(0, 1);
        vmhd.extend_from_slice(&[0; 8]);
        let mut dref = full(0, 0);
        put32(&mut dref, &[1]);
        dref.extend(mp4_box(b"url ", &full(0, 1)));
        let dinf = mp4_box(b"dinf", &mp4_box(b"dref", &dref));
        let stbl = self.stbl(sps, pps, durations, w, h);
        let mut minf = mp4_box(b"vmhd", &vmhd);
        minf.extend(dinf);
        minf.extend(mp4_box(b"stbl", &stbl));
        let mut mdia = mp4_box(b"mdhd", &mdhd);
        mdia.extend(mp4_box(b"hdlr", &hdlr));
        mdia.extend(mp4_box(b"minf", &minf));
        let mut trak = mp4_box(b"tkhd", &tkhd);
        trak.extend(mp4_box(b"mdia", &mdia));
        m.extend(mp4_box(b"trak", &trak));
        mp4_box(b"moov", &m)
    }

    fn stbl(&self, sps: &[u8], pps: &[u8], durations: &[u32], w: u32, h: u32) -> Vec<u8> {
        // stsd → avc1 → avcC
        let mut avcc = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(pps);
        let mut avc1 = vec![0; 6];
        avc1.extend_from_slice(&1u16.to_be_bytes()); // data reference
        avc1.extend_from_slice(&[0; 16]);
        avc1.extend_from_slice(&(w as u16).to_be_bytes());
        avc1.extend_from_slice(&(h as u16).to_be_bytes());
        put32(&mut avc1, &[0x0048_0000, 0x0048_0000, 0]);
        avc1.extend_from_slice(&1u16.to_be_bytes()); // frames per sample
        avc1.extend_from_slice(&[0; 32]); // compressor name
        avc1.extend_from_slice(&0x18u16.to_be_bytes());
        avc1.extend_from_slice(&0xffffu16.to_be_bytes());
        avc1.extend(mp4_box(b"avcC", &avcc));
        let mut stsd = full(0, 0);
        put32(&mut stsd, &[1]);
        stsd.extend(mp4_box(b"avc1", &avc1));
        // stts: runs of equal durations
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for &d in durations {
            match runs.last_mut() {
                Some((n, last)) if *last == d => *n += 1,
                _ => runs.push((1, d)),
            }
        }
        let mut stts = full(0, 0);
        put32(&mut stts, &[runs.len() as u32]);
        for (n, d) in runs {
            put32(&mut stts, &[n, d]);
        }
        let keys: Vec<u32> = (1..)
            .zip(&self.samples)
            .filter(|(_, s)| s.3)
            .map(|(i, _)| i)
            .collect();
        let mut stss = full(0, 0);
        put32(&mut stss, &[keys.len() as u32]);
        put32(&mut stss, &keys);
        // Every picture its own chunk.
        let mut stsc = full(0, 0);
        put32(&mut stsc, &[1, 1, 1, 1]);
        let mut stsz = full(0, 0);
        put32(&mut stsz, &[0, self.samples.len() as u32]);
        let sizes: Vec<u32> = self.samples.iter().map(|s| s.1).collect();
        put32(&mut stsz, &sizes);
        let mut co64 = full(0, 0);
        put32(&mut co64, &[self.samples.len() as u32]);
        for s in &self.samples {
            co64.extend_from_slice(&s.0.to_be_bytes());
        }
        let mut out = mp4_box(b"stsd", &stsd);
        for (name, body) in [
            (b"stts", stts),
            (b"stss", stss),
            (b"stsc", stsc),
            (b"stsz", stsz),
            (b"co64", co64),
        ] {
            out.extend(mp4_box(name, &body));
        }
        out
    }
}

fn mp4_box(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(body.len() + 8);
    b.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    b.extend_from_slice(name);
    b.extend_from_slice(body);
    b
}

/// Start of a "full box": version and flags.
fn full(version: u8, flags: u32) -> Vec<u8> {
    let mut b = flags.to_be_bytes().to_vec();
    b[0] = version;
    b
}

fn put32(b: &mut Vec<u8>, v: &[u32]) {
    for x in v {
        b.extend_from_slice(&x.to_be_bytes());
    }
}

/// The NAL units of an H.264 Annex B stream (without start codes).
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
        // A 4-byte start code leaves one more zero before the next unit.
        while e > s && data[e - 1] == 0 && starts.get(k + 1).is_some() {
            e -= 1;
        }
        if e > s {
            out.push(&data[s..e]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;
    use std::io::Cursor;

    /// A test screen: gradient with a moving block.
    fn screen(w: u32, h: u32, t: u32) -> Frame {
        let mut f = Frame::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let inside = x >= t * 8 % w && x < t * 8 % w + 20 && y >= 10 && y < 40;
                let c = if inside {
                    [250, 40, 40, 255]
                } else {
                    [(x * 255 / w) as u8, (y * 255 / h) as u8, 120, 255]
                };
                f.rgba[i..i + 4].copy_from_slice(&c);
            }
        }
        f
    }

    /// The boxes inside `data` (a box's body), by name.
    fn boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 8 <= data.len() {
            let mut size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
            let name: [u8; 4] = data[i + 4..i + 8].try_into().unwrap();
            let mut head = 8;
            if size == 1 {
                size = u64::from_be_bytes(data[i + 8..i + 16].try_into().unwrap()) as usize;
                head = 16;
            }
            assert!(
                size >= head && i + size <= data.len(),
                "box {name:?} runs past its parent"
            );
            out.push((name, &data[i + head..i + size]));
            i += size;
        }
        assert_eq!(i, data.len(), "boxes fill their parent exactly");
        out
    }

    fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> &'a [u8] {
        boxes(data)
            .into_iter()
            .find(|b| &b.0 == name)
            .unwrap_or_else(|| panic!("no {}", String::from_utf8_lossy(name)))
            .1
    }

    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
    }

    /// Decode every picture of an MP4 made here, with its duration (ms).
    fn read_back(file: &[u8]) -> (u32, u32, Vec<(u32, bool)>, Vec<(usize, usize)>) {
        let top = boxes(file);
        let names: Vec<_> = top.iter().map(|b| b.0).collect();
        assert_eq!(names, [*b"ftyp", *b"mdat", *b"moov"]);
        let moov = top[2].1;
        let mvhd = child(moov, b"mvhd");
        let movie_ms = u32_at(mvhd, 16);
        let stbl = child(
            child(child(child(moov, b"trak"), b"mdia"), b"minf"),
            b"stbl",
        );
        let stsd = child(stbl, b"stsd");
        let avc1 = &stsd[8 + 8..];
        let (w, h) = (
            u16::from_be_bytes([avc1[24], avc1[25]]) as u32,
            u16::from_be_bytes([avc1[26], avc1[27]]) as u32,
        );
        let avcc = child(&avc1[78..], b"avcC");
        let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
        let sps = &avcc[8..8 + sps_len];
        let pps = &avcc[8 + sps_len + 3..];
        let stts = child(stbl, b"stts");
        let mut durations = Vec::new();
        for k in 0..u32_at(stts, 4) as usize {
            let (n, d) = (u32_at(stts, 8 + k * 8), u32_at(stts, 12 + k * 8));
            durations.extend(std::iter::repeat_n(d, n as usize));
        }
        assert_eq!(
            durations.iter().sum::<u32>(),
            movie_ms,
            "movie length = all pictures"
        );
        let stss = child(stbl, b"stss");
        let keys: Vec<u32> = (0..u32_at(stss, 4) as usize)
            .map(|k| u32_at(stss, 8 + k * 4))
            .collect();
        let stsz = child(stbl, b"stsz");
        let co64 = child(stbl, b"co64");
        let count = u32_at(stsz, 8) as usize;
        assert_eq!(count, durations.len());
        let mut dec = Decoder::new().unwrap();
        let mut annex = vec![0, 0, 0, 1];
        annex.extend_from_slice(sps);
        annex.extend_from_slice(&[0, 0, 0, 1]);
        annex.extend_from_slice(pps);
        dec.decode(&annex).unwrap();
        let mut sizes = Vec::new();
        for k in 0..count {
            let size = u32_at(stsz, 12 + k * 4) as usize;
            let at = u64::from_be_bytes(co64[8 + k * 8..16 + k * 8].try_into().unwrap()) as usize;
            let mut sample = &file[at..at + size];
            let mut annex = Vec::new();
            while !sample.is_empty() {
                let n = u32_at(sample, 0) as usize;
                annex.extend_from_slice(&[0, 0, 0, 1]);
                annex.extend_from_slice(&sample[4..4 + n]);
                sample = &sample[4 + n..];
            }
            let pic = dec.decode(&annex).unwrap().expect("a picture per sample");
            sizes.push(pic.dimensions());
        }
        let pics = durations
            .into_iter()
            .enumerate()
            .map(|(i, d)| (d, keys.contains(&(i as u32 + 1))))
            .collect();
        (w, h, pics, sizes)
    }

    fn encoded(frames: &[(Frame, u64)], end: u64) -> Vec<u8> {
        let (tx, rx) = sync_channel(frames.len() + 1);
        for f in frames {
            tx.send(f.clone()).unwrap();
        }
        tx.send((Frame::new(0, 0), end)).unwrap();
        drop(tx);
        let mut out = Cursor::new(Vec::new());
        encode_loop(&mut out, rx).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_recording_is_a_playable_mp4_with_the_real_timing() {
        let frames: Vec<(Frame, u64)> = [0u64, 70, 140, 1500, 1570]
            .iter()
            .enumerate()
            .map(|(i, &ms)| (screen(160, 96, i as u32), ms))
            .collect();
        let file = encoded(&frames, 4000);
        let (w, h, pics, sizes) = read_back(&file);
        assert_eq!((w, h), (160, 96));
        assert!(sizes.iter().all(|&s| s == (160, 96)));
        let ms: Vec<u32> = pics.iter().map(|p| p.0).collect();
        // A still screen keeps its time; the last picture lasts until "stop".
        assert_eq!(ms, [70, 70, 1360, 70, 2430]);
        assert!(pics[0].1, "starts with a keyframe");
    }

    #[test]
    fn odd_and_changing_screen_sizes_still_make_one_video() {
        let frames = vec![
            (screen(161, 97, 0), 0),
            (screen(161, 97, 1), 100),
            // The remote screen changed resolution meanwhile.
            (screen(320, 200, 2), 200),
        ];
        let file = encoded(&frames, 300);
        let (w, h, pics, sizes) = read_back(&file);
        assert_eq!((w, h), (160, 96));
        assert_eq!(pics.len(), 3);
        assert!(sizes.iter().all(|&s| s == (160, 96)));
    }

    #[test]
    fn long_recordings_get_keyframes_for_seeking() {
        let frames: Vec<(Frame, u64)> = (0..KEYFRAME_EVERY + 5)
            .map(|i| (screen(64, 48, i), i as u64 * 70))
            .collect();
        let file = encoded(&frames, 10_000);
        let (_, _, pics, _) = read_back(&file);
        let keys: Vec<usize> = pics
            .iter()
            .enumerate()
            .filter(|p| p.1.1)
            .map(|p| p.0)
            .collect();
        assert_eq!(keys, [0, KEYFRAME_EVERY as usize]);
    }

    #[test]
    fn nothing_shown_leaves_an_empty_file() {
        let file = encoded(&[], 500);
        assert!(file.is_empty());
    }

    #[test]
    fn video_sizes_are_even_and_within_h264_limits() {
        assert_eq!(video_size(1920, 1080), (1920, 1080));
        assert_eq!(video_size(1366, 767), (1366, 766));
        assert_eq!(video_size(5120, 1440), (3840, 1080));
        assert_eq!(video_size(2160, 3840), (2160, 3840));
        assert_eq!(video_size(7680, 4320), (3840, 2160));
    }

    #[test]
    fn nal_units_split_on_both_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
        ];
        let units = nal_units(&data);
        assert_eq!(units, [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 9]]);
    }

    #[test]
    fn the_pointer_is_blended_in_at_its_hot_spot_and_clipped() {
        let mut f = Frame::filled(10, 10, [0, 0, 0, 255]);
        let img = PointerImage {
            width: 3,
            height: 3,
            hot_x: 1,
            hot_y: 1,
            rgba: [[255, 255, 255, 255], [255, 255, 255, 0], [255, 0, 0, 128]]
                .iter()
                .cycle()
                .take(9)
                .flatten()
                .copied()
                .collect(),
        };
        let px = |f: &Frame, x: u32, y: u32| {
            let i = ((y * 10 + x) * 4) as usize;
            [f.rgba[i], f.rgba[i + 1], f.rgba[i + 2]]
        };
        // Hot spot (1, 1) at (5, 5): image pixel (x, y) lands on (4 + x, 4 + y).
        draw_pointer(&mut f, &img, 5, 5);
        assert_eq!(px(&f, 4, 4), [255, 255, 255], "opaque");
        assert_eq!(px(&f, 5, 4), [0, 0, 0], "transparent");
        assert_eq!(px(&f, 6, 4), [128, 0, 0], "half");
        // At the corner: only the part inside the picture is drawn.
        let mut g = Frame::filled(10, 10, [0, 0, 0, 255]);
        draw_pointer(&mut g, &img, 0, 0);
        assert_eq!(px(&g, 0, 0), [0, 0, 0], "image (1, 1)");
        assert_eq!(px(&g, 1, 0), [128, 0, 0], "image (2, 1)");
        assert_eq!(px(&g, 1, 1), [128, 0, 0], "image (2, 2)");
        draw_pointer(&mut f, &img, 50, -50); // far outside: nothing, no panic
    }

    #[test]
    fn a_recording_writes_its_file_and_paces_pictures() {
        let dir = std::env::temp_dir().join(format!("farlink-rec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.mp4");
        let _ = std::fs::remove_file(&path);
        let mut rec = Recording::start(&path).unwrap();
        assert!(Recording::start(&path).is_err(), "never overwrites");
        let now = Instant::now();
        assert_eq!(rec.due(now), Duration::ZERO);
        rec.push(screen(64, 48, 0), now);
        assert!(rec.due(now) > Duration::ZERO, "the next picture waits");
        assert_eq!(rec.due(now + Duration::from_millis(100)), Duration::ZERO);
        rec.push(screen(64, 48, 1), now + Duration::from_millis(100));
        assert_eq!(rec.stop().unwrap(), path);
        let (w, h, pics, _) = read_back(&std::fs::read(&path).unwrap());
        assert_eq!((w, h, pics.len()), (64, 48, 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Another program reads it: `cargo test -- --ignored ffmpeg_plays_a_recording`
    /// (needs `ffprobe` and `ffmpeg`).
    #[test]
    #[ignore]
    fn ffmpeg_plays_a_recording() {
        let frames: Vec<(Frame, u64)> = (0..40)
            .map(|i| (screen(321, 181, i), i as u64 * 100))
            .collect();
        let file = encoded(&frames, 5000);
        let path = std::env::temp_dir().join(format!("farlink-ffmpeg-{}.mp4", std::process::id()));
        std::fs::write(&path, file).unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,width,height,nb_frames:format=duration",
                "-of",
                "default=nw=1",
            ])
            .arg(&path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&probe.stdout).to_string();
        assert!(
            probe.status.success() && probe.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        for want in [
            "codec_name=h264",
            "width=320",
            "height=180",
            "nb_frames=40",
            "duration=5.0",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
        // Decoding every picture gives no errors.
        let play = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            play.status.success() && play.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&play.stderr)
        );
        std::fs::remove_file(&path).unwrap();
    }
}
