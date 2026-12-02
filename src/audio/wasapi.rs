//! Windows sound through WASAPI (shared mode, the default output device):
//! [`Loopback`] records what it plays, [`Render`] plays. Windows converts to
//! and from our 48 kHz 16-bit stereo itself (`AUTOCONVERTPCM`).
//! Compile-checked only; never run on real Windows yet.

use super::{CHANNELS, FRAME_SAMPLES, RATE, Sink, Source};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM,
    WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

/// 100-nanosecond units per millisecond.
const MS: i64 = 10_000;

fn format() -> WAVEFORMATEX {
    let block = (CHANNELS * 2) as u16;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * block as u32,
        nBlockAlign: block,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// A started shared-mode client on the default output.
fn client(flags: u32, buffer_ms: i64) -> Result<IAudioClient> {
    unsafe {
        // Once per thread; "already initialised" is fine too.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).context("sound devices")?;
        let device = devices
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("no sound output")?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).context("sound output")?;
        let fmt = format();
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                buffer_ms * MS,
                0,
                &fmt,
                None,
            )
            .context("opening the sound output")?;
        Ok(client)
    }
}

/// Records what the default output plays.
pub struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    buf: Vec<i16>,
}

impl Loopback {
    pub fn open() -> Result<Loopback> {
        let client = client(AUDCLNT_STREAMFLAGS_LOOPBACK, 200)?;
        unsafe {
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Loopback {
                client,
                capture,
                buf: Vec::new(),
            })
        }
    }
}

impl Source for Loopback {
    fn next(&mut self) -> Result<Option<Vec<i16>>> {
        // Nothing plays = no packets at all: give up after a while.
        let until = Instant::now() + Duration::from_millis(100);
        loop {
            if self.buf.len() >= FRAME_SAMPLES {
                return Ok(Some(self.buf.drain(..FRAME_SAMPLES).collect()));
            }
            let waiting = unsafe { self.capture.GetNextPacketSize()? };
            if waiting == 0 {
                if Instant::now() >= until {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize * CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.buf.extend(std::iter::repeat_n(0, n));
                } else {
                    self.buf
                        .extend_from_slice(std::slice::from_raw_parts(data as *const i16, n));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Plays on the default output.
pub struct Render {
    client: IAudioClient,
    render: IAudioRenderClient,
    size: u32,
}

impl Render {
    pub fn open() -> Result<Render> {
        let client = client(0, 100)?;
        unsafe {
            let render: IAudioRenderClient = client.GetService()?;
            let size = client.GetBufferSize()?;
            client.Start()?;
            Ok(Render {
                client,
                render,
                size,
            })
        }
    }
}

impl Sink for Render {
    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        let total = pcm.len() / CHANNELS;
        let mut done = 0;
        while done < total {
            let free = self.size - unsafe { self.client.GetCurrentPadding()? };
            if free == 0 {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let n = (free as usize).min(total - done);
            unsafe {
                let dst = self.render.GetBuffer(n as u32)?;
                std::ptr::copy_nonoverlapping(
                    pcm[done * CHANNELS..].as_ptr(),
                    dst as *mut i16,
                    n * CHANNELS,
                );
                self.render.ReleaseBuffer(n as u32, 0)?;
            }
            done += n;
        }
        Ok(())
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
