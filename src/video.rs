//! "Video (H.264)" compression ([`Codec::Video`]): the whole monitor goes as
//! H.264 through Cisco's OpenH264 (built from source by the `openh264`
//! crate, so there is nothing to install on either side), tuned for screens
//! (`ScreenContentRealTime`, no frame skipping, no B-frames, one slice).
//!
//! Video is much smaller than pictures while things move (scrolling, video,
//! dragging windows) but blurs small coloured text (4:2:0 colours). So the
//! host still sends only pictures that changed, the viewer copies only the
//! changed 64×64 parts out of each decoded frame, and once a monitor has
//! been still for a moment `MonitorEncoder::refine` sends those parts again
//! lossless. Moving = video, still = sharp.
//!
//! Payload of a [`TileFormat::H264`](crate::proto::TileFormat) message (the
//! tile header covers the whole monitor):
//!
//! The monitor is cut into up to [`MAX_BANDS`] horizontal bands, each its
//! own H.264 stream: they are encoded in parallel (OpenH264 uses one core per
//! stream) and only when something in them changed. All numbers little endian:
//!
//! ```text
//! u16 n = changed parts, then n × (x, y, w, h) as u16
//! u8 bands of the picture | u16 rows per band (whole 16-row blocks) | u8 m
//! m × (u8 band | u32 frame number (0 = keyframe: a new stream) | u32 len | len bytes H.264 Annex B)
//! ```
//!
//! The frame numbers let the viewer notice a missing frame (it then asks for
//! [`SessionMsg::Refresh`](crate::proto::SessionMsg), which starts new
//! streams) instead of decoding against the wrong picture.

use anyhow::{Context, Result, bail};
use openh264::OpenH264API;
use openh264::Timestamp;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange,
    RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
use std::time::Instant;

use crate::codec::{Frame, Rect};
use crate::quality::Quality;

/// Largest picture OpenH264 encodes (level 5.2); bigger monitors go as
/// pictures (or choose a smaller picture size).
pub const MAX_SIDE: u32 = 3840;
pub const MAX_SHORT_SIDE: u32 = 2160;

/// Can a `w` × `h` picture go as video?
pub fn fits(w: u32, h: u32) -> bool {
    let (a, b) = (w.max(h), w.min(h));
    w >= 16 && h >= 16 && a <= MAX_SIDE && b <= MAX_SHORT_SIDE
}

/// H.264 works on 16×16 blocks: the picture is padded to whole blocks.
fn padded(v: u32) -> u32 {
    v.div_ceil(16) * 16
}

/// Target bits per second for a `w` × `h` picture at the quality slider
/// `q.jpeg_quality` (10..=95) and its highest pictures per second. Screens
/// mostly stay still, so the real rate is usually far below.
pub fn bitrate(w: u32, h: u32, q: &Quality) -> u32 {
    let q = q.clamped();
    let t = (q.jpeg_quality as f64 - 10.0) / 85.0;
    let bits_per_pixel = 0.03 + 0.25 * t * t;
    let bps = w as f64 * h as f64 * q.max_fps as f64 * bits_per_pixel;
    bps.clamp(300_000.0, 60_000_000.0) as u32
}

/// Coarsest quantiser allowed (H.264: 0 = best, 51 = worst): keeps text
/// readable while it moves instead of letting the rate control smear it.
pub fn max_qp(q: &Quality) -> u8 {
    let q = q.clamped().jpeg_quality as u32;
    (46 - (q - 10) * 20 / 85) as u8
}

/// How many bands a picture `ph` rows high is cut into: each band is its own
/// H.264 stream, encoded on its own core (OpenH264 itself uses one core per
/// slice) and only when something in it changed.
fn band_layout(ph: u32) -> (u32, u32) {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
    let count = (ph / 256).clamp(1, cores.clamp(1, MAX_BANDS));
    let band_h = padded(ph.div_ceil(count));
    (ph.div_ceil(band_h), band_h)
}

/// Most bands per monitor.
pub const MAX_BANDS: u32 = 4;

struct Band {
    enc: Encoder,
    /// First row and number of rows (whole 16-row blocks).
    y: u32,
    h: u32,
    yuv: YUVBuffer,
    /// Number of the next frame (0 = the next one is a keyframe).
    next: u32,
}

/// Host side: the H.264 streams (one per band) of one monitor.
pub struct VideoEncoder {
    bands: Vec<Band>,
    band_h: u32,
    /// What the encoder was made for: padded size, quality, highest rate.
    made_for: (u32, u32, u8, u8),
    /// The picture padded to whole 16×16 blocks (unused when it already is).
    pad: Vec<u8>,
    started: Instant,
}

fn band_encoder(w: u32, h: u32, q: &Quality) -> Result<Encoder> {
    let config = EncoderConfig::new()
        // Screen-content mode spends 2.5× the time (its scroll search) for
        // about the same size on real desktops: camera mode, fast settings.
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bitrate(w, h, q)))
        .max_frame_rate(FrameRate::from_hz(q.max_fps as f32))
        // Every frame we hand over must come out: the viewer copies the
        // changed parts from it.
        .skip_frames(false)
        .complexity(Complexity::Low)
        .qp(QpRange::new(10, max_qp(q)))
        .scene_change_detect(true)
        .background_detection(false)
        .adaptive_quantization(false)
        .num_threads(1)
        // Keyframes only when asked for (start, refresh, lost frame).
        .intra_frame_period(IntraFramePeriod::from_num_frames(0));
    Encoder::with_api_config(OpenH264API::from_source(), config)
        .context("starting the H.264 encoder")
}

impl VideoEncoder {
    pub fn new(w: u32, h: u32, q: &Quality) -> Result<VideoEncoder> {
        if !fits(w, h) {
            bail!("{w}×{h} is too large for video (at most {MAX_SIDE}×{MAX_SHORT_SIDE})");
        }
        let q = q.clamped();
        let (pw, ph) = (padded(w), padded(h));
        let (count, band_h) = band_layout(ph);
        let bands = (0..count)
            .map(|i| {
                let y = i * band_h;
                let bh = band_h.min(ph - y);
                Ok(Band {
                    enc: band_encoder(pw, bh, &q)?,
                    y,
                    h: bh,
                    yuv: YUVBuffer::new(pw as usize, bh as usize),
                    next: 0,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(VideoEncoder {
            bands,
            band_h,
            made_for: (pw, ph, q.jpeg_quality, q.max_fps),
            pad: Vec::new(),
            started: Instant::now(),
        })
    }

    /// Made for this picture size and these settings (else make a new one).
    pub fn suits(&self, w: u32, h: u32, q: &Quality) -> bool {
        let q = q.clamped();
        self.made_for == (padded(w), padded(h), q.jpeg_quality, q.max_fps)
    }

    /// Every band starts a new stream (keyframe) the next time it is sent.
    pub fn reset(&mut self) {
        self.bands.iter_mut().for_each(|b| b.next = 0);
    }

    /// Compress the bands of `f` that `changed` touches (all of them when
    /// `changed` is empty); the viewer copies only the `changed` parts.
    /// `Ok(None)`: the encoder produced nothing (send pictures instead).
    pub fn encode(&mut self, f: &Frame, changed: &[Rect]) -> Result<Option<Vec<u8>>> {
        let (pw, ph) = (padded(f.width), padded(f.height));
        if (pw, ph) != (self.made_for.0, self.made_for.1) {
            bail!("picture size changed");
        }
        let rgba: &[u8] = if (pw, ph) == (f.width, f.height) {
            &f.rgba
        } else {
            pad_into(f, pw, ph, &mut self.pad);
            &self.pad
        };
        let wanted = |b: &Band| {
            changed.is_empty() || changed.iter().any(|r| r.y < b.y + b.h && r.y + r.h > b.y)
        };
        let ms = self.started.elapsed().as_millis() as u64;
        let row = pw as usize * 4;
        let encode_band = |b: &mut Band| -> Result<Option<Vec<u8>>> {
            let rows = &rgba[b.y as usize * row..(b.y + b.h) as usize * row];
            b.yuv
                .read_rgba8(RgbaSliceU8::new(rows, (pw as usize, b.h as usize)));
            if b.next == 0 {
                b.enc.force_intra_frame();
            }
            let bits = b
                .enc
                .encode_at(&b.yuv, Timestamp::from_millis(ms))
                .context("H.264 encoding")?;
            if matches!(bits.frame_type(), FrameType::Skip | FrameType::Invalid) {
                return Ok(None);
            }
            let data = bits.to_vec();
            Ok((!data.is_empty()).then_some(data))
        };
        let mut todo: Vec<(usize, &mut Band)> = self
            .bands
            .iter_mut()
            .enumerate()
            .filter(|(_, b)| wanted(b))
            .collect();
        // (band, its frame number, what came out)
        type Done = (usize, u32, Result<Option<Vec<u8>>>);
        let results: Vec<Done> = if todo.len() == 1 {
            let (i, b) = todo.pop().unwrap();
            vec![(i, b.next, encode_band(b))]
        } else {
            std::thread::scope(|s| {
                let jobs: Vec<_> = todo
                    .into_iter()
                    .map(|(i, b)| {
                        let n = b.next;
                        (i, n, s.spawn(|| encode_band(b)))
                    })
                    .collect();
                jobs.into_iter()
                    .map(|(i, n, j)| {
                        (
                            i,
                            n,
                            j.join()
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("H.264 encoder crashed"))),
                        )
                    })
                    .collect()
            })
        };
        let mut streams = Vec::new();
        for (i, number, r) in results {
            let Some(data) = r? else {
                // Nothing came out of this band: its stream is unchanged, but
                // the viewer would miss the change. Pictures instead.
                return Ok(None);
            };
            streams.push((i, number, data));
        }
        for (i, _, _) in &streams {
            let b = &mut self.bands[*i];
            b.next = b.next.wrapping_add(1).max(1);
        }
        let mut out = Vec::with_capacity(
            16 + changed.len() * 8 + streams.iter().map(|s| s.2.len() + 9).sum::<usize>(),
        );
        let n = changed.len().min(u16::MAX as usize);
        out.extend_from_slice(&(n as u16).to_le_bytes());
        for r in &changed[..n] {
            for v in [r.x, r.y, r.w, r.h] {
                out.extend_from_slice(&(v as u16).to_le_bytes());
            }
        }
        out.push(self.bands.len() as u8);
        out.extend_from_slice(&(self.band_h as u16).to_le_bytes());
        out.push(streams.len() as u8);
        for (i, number, data) in &streams {
            out.push(*i as u8);
            out.extend_from_slice(&number.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
        }
        Ok(Some(out))
    }
}

/// `f` grown to `pw` × `ph`, repeating its last column and row (a hard edge
/// to black would cost bits and ring into the picture).
fn pad_into(f: &Frame, pw: u32, ph: u32, out: &mut Vec<u8>) {
    let (w, h) = (f.width as usize, f.height as usize);
    let (pw, ph) = (pw as usize, ph as usize);
    out.resize(pw * ph * 4, 0);
    for y in 0..ph {
        let sy = y.min(h - 1);
        let src = &f.rgba[sy * w * 4..(sy + 1) * w * 4];
        let dst = &mut out[y * pw * 4..(y + 1) * pw * 4];
        dst[..w * 4].copy_from_slice(src);
        let last = [
            src[w * 4 - 4],
            src[w * 4 - 3],
            src[w * 4 - 2],
            src[w * 4 - 1],
        ];
        for px in dst[w * 4..].chunks_exact_mut(4) {
            px.copy_from_slice(&last);
        }
    }
}

/// One band's frame in a payload.
pub struct BandFrame<'a> {
    pub index: u8,
    /// 0 = a keyframe that starts the band's stream again.
    pub number: u32,
    pub h264: &'a [u8],
}

/// The parts of a payload.
pub struct Payload<'a> {
    pub changed: Vec<Rect>,
    /// Bands of the picture and rows per band (the last may be shorter).
    pub band_count: u8,
    pub band_h: u32,
    pub frames: Vec<BandFrame<'a>>,
}

/// Split a payload (`None` if it is cut short or makes no sense).
pub fn parse(data: &[u8]) -> Option<Payload<'_>> {
    let u16_at = |i: usize| Some(u16::from_le_bytes(data.get(i..i + 2)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?));
    let n = u16_at(0)? as usize;
    let mut changed = Vec::with_capacity(n);
    for i in 0..n {
        let at = 2 + i * 8;
        changed.push(Rect {
            x: u16_at(at)? as u32,
            y: u16_at(at + 2)? as u32,
            w: u16_at(at + 4)? as u32,
            h: u16_at(at + 6)? as u32,
        });
    }
    let mut at = 2 + n * 8;
    let band_count = *data.get(at)?;
    let band_h = u16_at(at + 1)? as u32;
    let streams = *data.get(at + 3)? as usize;
    at += 4;
    if band_count == 0 || band_count as u32 > MAX_BANDS || band_h == 0 || !band_h.is_multiple_of(16)
    {
        return None;
    }
    let mut frames = Vec::with_capacity(streams);
    for _ in 0..streams {
        let index = *data.get(at)?;
        let number = u32_at(at + 1)?;
        let len = u32_at(at + 5)? as usize;
        let h264 = data.get(at + 9..at + 9 + len)?;
        if index >= band_count {
            return None;
        }
        frames.push(BandFrame {
            index,
            number,
            h264,
        });
        at += 9 + len;
    }
    Some(Payload {
        changed,
        band_count,
        band_h,
        frames,
    })
}

/// Viewer side: decodes one monitor's streams into its (padded) picture.
pub struct VideoDecoder {
    /// Per band: its decoder and the number of the frame that must come
    /// next (`None`: wait for a keyframe).
    bands: Vec<(Decoder, Option<u32>)>,
    layout: (u8, u32),
    /// The decoded picture, padded to whole blocks. Shared with the caller
    /// until it has copied the changed parts (then written in place again).
    frame: std::sync::Arc<Frame>,
}

impl VideoDecoder {
    pub fn new() -> Result<VideoDecoder> {
        Ok(VideoDecoder {
            bands: Vec::new(),
            layout: (0, 0),
            frame: std::sync::Arc::new(Frame::new(0, 0)),
        })
    }

    /// Waiting for a keyframe (a frame went missing or decoding failed).
    pub fn waiting(&self) -> bool {
        self.bands.is_empty() || self.bands.iter().any(|b| b.1.is_none())
    }

    /// Decode one payload. Gives the picture (padded to whole 16×16 blocks:
    /// only the changed parts, which lie inside the monitor, are meant to be
    /// copied) and the changed parts. An error means a stream is broken until
    /// its next keyframe: ask the host for a refresh.
    pub fn decode(&mut self, data: &[u8]) -> Result<(std::sync::Arc<Frame>, Vec<Rect>)> {
        let p = parse(data).context("cut-off video frame")?;
        if self.layout != (p.band_count, p.band_h) {
            self.layout = (p.band_count, p.band_h);
            self.bands = (0..p.band_count)
                .map(|_| Ok((Decoder::new().context("starting the H.264 decoder")?, None)))
                .collect::<Result<_>>()?;
        }
        for bf in &p.frames {
            let band = &mut self.bands[bf.index as usize];
            if bf.number != 0 && band.1 != Some(bf.number) {
                band.1 = None;
                bail!("a video frame went missing");
            }
            let yuv = match band.0.decode(bf.h264) {
                Ok(Some(yuv)) => yuv,
                Ok(None) => {
                    band.1 = None;
                    bail!("the video decoder gave no picture");
                }
                Err(e) => {
                    band.1 = None;
                    bail!("H.264 decoding: {e}");
                }
            };
            let (w, h) = yuv.dimensions();
            let y0 = bf.index as usize * p.band_h as usize;
            if h > p.band_h as usize {
                band.1 = None;
                bail!("video band taller than announced");
            }
            let frame = std::sync::Arc::make_mut(&mut self.frame);
            let full = p.band_count as usize * p.band_h as usize;
            if frame.width as usize != w || (frame.height as usize) < full {
                *frame = Frame::new(w as u32, full as u32);
            }
            let rows = &mut frame.rgba[y0 * w * 4..(y0 + h) * w * 4];
            yuv.write_rgba8(rows);
            band.1 = Some(bf.number.wrapping_add(1).max(1));
        }
        // Never copy from a band that has no picture yet.
        let band_h = p.band_h;
        let unready = p.changed.iter().any(|r| {
            (r.y / band_h..(r.y + r.h).div_ceil(band_h))
                .any(|i| self.bands.get(i as usize).is_none_or(|b| b.1.is_none()))
        });
        if unready {
            bail!("video for a part that has no picture yet");
        }
        Ok((self.frame.clone(), p.changed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::Codec;

    fn q(quality: u8) -> Quality {
        Quality {
            codec: Codec::Video,
            jpeg_quality: quality,
            ..Quality::default()
        }
    }

    /// A desktop-ish picture: flat window, a few text-like lines, a gradient.
    fn screen(w: u32, h: u32, shift: u32) -> Frame {
        let mut f = Frame::filled(w, h, [235, 238, 242, 255]);
        for y in 0..h {
            for x in 0..w {
                if y < h / 4 {
                    let v = ((x + shift) * 255 / w) as u8;
                    f.set_pixel(x, y, [v, 90, 255 - v, 255]);
                } else if (y / 6) % 3 == 0 && ((x + shift) / 4) % 3 != 0 && x > 20 && x < w - 20 {
                    f.set_pixel(x, y, [20, 20, 30, 255]);
                }
            }
        }
        f
    }

    fn whole(f: &Frame) -> Vec<Rect> {
        vec![Rect {
            x: 0,
            y: 0,
            w: f.width,
            h: f.height,
        }]
    }

    fn mean_error(a: &Frame, b: &Frame) -> f64 {
        let mut sum = 0u64;
        for y in 0..a.height {
            for x in 0..a.width {
                let (p, q) = (a.pixel(x, y), b.pixel(x, y));
                sum += (0..3).map(|i| p[i].abs_diff(q[i]) as u64).sum::<u64>();
            }
        }
        sum as f64 / (a.width * a.height * 3) as f64
    }

    #[test]
    fn round_trip_with_odd_size_keeps_the_picture() {
        let (w, h) = (301, 187); // not whole blocks: padded
        let mut enc = VideoEncoder::new(w, h, &q(80)).unwrap();
        let mut dec = VideoDecoder::new().unwrap();
        for shift in 0..5 {
            let f = screen(w, h, shift * 7);
            let data = enc.encode(&f, &whole(&f)).unwrap().expect("a frame");
            assert!(
                parse(&data)
                    .unwrap()
                    .frames
                    .iter()
                    .all(|b| b.number == shift)
            );
            let (out, changed) = dec.decode(&data).unwrap();
            assert_eq!(out.width, 304);
            assert!(out.height >= 192);
            assert_eq!(changed, whole(&f));
            let err = mean_error(&f, &out.crop(whole(&f)[0]));
            assert!(err < 6.0, "frame {shift}: mean error {err}");
        }
    }

    #[test]
    fn moving_frames_are_much_smaller_than_the_first() {
        let (w, h) = (640, 400);
        let mut enc = VideoEncoder::new(w, h, &q(75)).unwrap();
        let key = enc.encode(&screen(w, h, 0), &[]).unwrap().unwrap().len();
        let next = enc.encode(&screen(w, h, 1), &[]).unwrap().unwrap().len();
        let still = enc.encode(&screen(w, h, 1), &[]).unwrap().unwrap().len();
        assert!(next < key / 2, "key {key}, next {next}");
        // (The helper never sends an unchanged screen; the encoder still
        // only touches up what it has.)
        assert!(still < key / 4, "key {key}, still {still}");
    }

    #[test]
    fn missing_frame_waits_for_a_keyframe() {
        let (w, h) = (128, 96);
        let mut enc = VideoEncoder::new(w, h, &q(75)).unwrap();
        let mut dec = VideoDecoder::new().unwrap();
        let f0 = enc.encode(&screen(w, h, 0), &[]).unwrap().unwrap();
        let _lost = enc.encode(&screen(w, h, 3), &[]).unwrap().unwrap();
        let f2 = enc.encode(&screen(w, h, 6), &[]).unwrap().unwrap();
        dec.decode(&f0).unwrap();
        assert!(dec.decode(&f2).is_err());
        assert!(dec.waiting());
        enc.reset();
        let key = enc.encode(&screen(w, h, 9), &[]).unwrap().unwrap();
        assert!(parse(&key).unwrap().frames.iter().all(|b| b.number == 0));
        dec.decode(&key).unwrap();
        assert!(!dec.waiting());
    }

    #[test]
    fn a_new_decoder_needs_a_keyframe() {
        let (w, h) = (64, 64);
        let mut enc = VideoEncoder::new(w, h, &q(75)).unwrap();
        enc.encode(&screen(w, h, 0), &[]).unwrap().unwrap();
        let p = enc.encode(&screen(w, h, 2), &[]).unwrap().unwrap();
        assert!(VideoDecoder::new().unwrap().decode(&p).is_err());
    }

    #[test]
    fn limits_and_settings() {
        assert!(fits(3840, 2160) && fits(2160, 3840) && fits(1920, 1080));
        assert!(!fits(5120, 1440) && !fits(8, 8));
        assert!(VideoEncoder::new(5120, 2880, &q(75)).is_err());
        assert!(max_qp(&q(95)) < max_qp(&q(50)) && max_qp(&q(10)) <= 46);
        assert!(bitrate(1920, 1088, &q(90)) > bitrate(1920, 1088, &q(40)));
        let enc = VideoEncoder::new(1920, 1080, &q(75)).unwrap();
        assert!(enc.suits(1920, 1080, &q(75)) && enc.suits(1912, 1076, &q(75)));
        assert!(!enc.suits(1920, 1080, &q(60)) && !enc.suits(1280, 720, &q(75)));
        assert!(
            parse(&[5, 0, 1, 0]).is_none(),
            "5 parts announced, none there"
        );
        assert!(
            parse(&[0, 0, 1, 16, 0, 1, 0, 0, 0, 0, 0, 200, 0, 0, 0]).is_none(),
            "cut short"
        );
        assert!(
            parse(&[0, 0, 1, 16, 0, 1, 3, 0, 0, 0, 0, 0, 0, 0, 0]).is_none(),
            "no such band"
        );
        assert!(
            parse(&[0, 0, 1, 15, 0, 0]).is_none(),
            "bands of whole blocks"
        );
        assert_eq!(parse(&[0, 0, 2, 16, 0, 0]).unwrap().frames.len(), 0);
    }
}
