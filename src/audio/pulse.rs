//! PulseAudio (and PipeWire's PulseAudio server) through its "simple" API,
//! loaded at run time: no build-time library, and no sound (rather than no
//! program) on a computer without it.

use super::{CHANNELS, FRAME_SAMPLES, RATE, Sink, Source};
use anyhow::{Result, anyhow, bail};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::OnceLock;

const PA_SAMPLE_S16LE: c_int = 3;
const PA_STREAM_PLAYBACK: c_int = 1;
const PA_STREAM_RECORD: c_int = 2;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
/// Bytes of 1 ms of sound.
const MS: u32 = RATE / 1000 * CHANNELS as u32 * 2;

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type NewFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    c_int,
    *const c_char,
    *const c_char,
    *const SampleSpec,
    *const c_void,
    *const BufferAttr,
    *mut c_int,
) -> *mut c_void;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type WriteFn = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
type ReadFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int;
type StrErrorFn = unsafe extern "C" fn(c_int) -> *const c_char;
type PtrFn = unsafe extern "C" fn() -> *mut c_void;
type PtrPtrFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type VoidFn = unsafe extern "C" fn(*mut c_void);
type IntFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type IterateFn = unsafe extern "C" fn(*mut c_void, c_int, *mut c_int) -> c_int;
type ContextNewFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type ConnectFn = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
type InfoCb = unsafe extern "C" fn(*mut c_void, *const ServerInfo, *mut c_void);
type ServerInfoFn = unsafe extern "C" fn(*mut c_void, InfoCb, *mut c_void) -> *mut c_void;

/// The start of `pa_server_info` (only what is read).
#[repr(C)]
struct ServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
    sample_spec: SampleSpec,
    default_sink_name: *const c_char,
}

struct Lib {
    new: NewFn,
    free: FreeFn,
    write: WriteFn,
    read: ReadFn,
    strerror: StrErrorFn,
    mainloop_new: PtrFn,
    mainloop_get_api: PtrPtrFn,
    mainloop_iterate: IterateFn,
    mainloop_free: VoidFn,
    context_new: ContextNewFn,
    context_connect: ConnectFn,
    context_get_state: IntFn,
    context_get_server_info: ServerInfoFn,
    context_disconnect: VoidFn,
    context_unref: VoidFn,
    operation_unref: VoidFn,
}

fn lib() -> Result<&'static Lib> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        let h = libc::dlopen(c"libpulse-simple.so.0".as_ptr(), libc::RTLD_NOW);
        if h.is_null() {
            return Err("PulseAudio isn't installed (libpulse-simple.so.0)".into());
        }
        // pa_strerror and the pa_context / pa_mainloop calls live in
        // libpulse, which libpulse-simple loads.
        let sym = |name: &CStr| {
            let p = libc::dlsym(h, name.as_ptr());
            if p.is_null() {
                Err(format!("PulseAudio has no {}", name.to_string_lossy()))
            } else {
                Ok(p)
            }
        };
        Ok(Lib {
            new: std::mem::transmute::<*mut c_void, NewFn>(sym(c"pa_simple_new")?),
            free: std::mem::transmute::<*mut c_void, FreeFn>(sym(c"pa_simple_free")?),
            write: std::mem::transmute::<*mut c_void, WriteFn>(sym(c"pa_simple_write")?),
            read: std::mem::transmute::<*mut c_void, ReadFn>(sym(c"pa_simple_read")?),
            strerror: std::mem::transmute::<*mut c_void, StrErrorFn>(sym(c"pa_strerror")?),
            mainloop_new: std::mem::transmute::<*mut c_void, PtrFn>(sym(c"pa_mainloop_new")?),
            mainloop_get_api: std::mem::transmute::<*mut c_void, PtrPtrFn>(sym(
                c"pa_mainloop_get_api",
            )?),
            mainloop_iterate: std::mem::transmute::<*mut c_void, IterateFn>(sym(
                c"pa_mainloop_iterate",
            )?),
            mainloop_free: std::mem::transmute::<*mut c_void, VoidFn>(sym(c"pa_mainloop_free")?),
            context_new: std::mem::transmute::<*mut c_void, ContextNewFn>(sym(c"pa_context_new")?),
            context_connect: std::mem::transmute::<*mut c_void, ConnectFn>(sym(
                c"pa_context_connect",
            )?),
            context_get_state: std::mem::transmute::<*mut c_void, IntFn>(sym(
                c"pa_context_get_state",
            )?),
            context_get_server_info: std::mem::transmute::<*mut c_void, ServerInfoFn>(sym(
                c"pa_context_get_server_info",
            )?),
            context_disconnect: std::mem::transmute::<*mut c_void, VoidFn>(sym(
                c"pa_context_disconnect",
            )?),
            context_unref: std::mem::transmute::<*mut c_void, VoidFn>(sym(c"pa_context_unref")?),
            operation_unref: std::mem::transmute::<*mut c_void, VoidFn>(sym(
                c"pa_operation_unref",
            )?),
        })
    })
    .as_ref()
    .map_err(|e| anyhow!("{e}"))
}

fn error_text(lib: &Lib, code: c_int) -> String {
    let p = unsafe { (lib.strerror)(code) };
    if p.is_null() {
        format!("error {code}")
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// The name of the default output ("sink"), asked from the sound server.
fn default_output(lib: &Lib) -> Result<String> {
    unsafe extern "C" fn got(_: *mut c_void, info: *const ServerInfo, out: *mut c_void) {
        let out = unsafe { &mut *(out as *mut Option<String>) };
        if let Some(info) = unsafe { info.as_ref() }
            && !info.default_sink_name.is_null()
        {
            let name = unsafe { CStr::from_ptr(info.default_sink_name) };
            *out = Some(name.to_string_lossy().into_owned());
        } else {
            *out = Some(String::new());
        }
    }
    unsafe {
        let ml = (lib.mainloop_new)();
        if ml.is_null() {
            bail!("PulseAudio: no main loop");
        }
        let ctx = (lib.context_new)((lib.mainloop_get_api)(ml), c"Farlink".as_ptr());
        let mut answer: Option<String> = None;
        let result = (|| {
            if ctx.is_null()
                || (lib.context_connect)(ctx, std::ptr::null(), 0, std::ptr::null()) < 0
            {
                bail!("PulseAudio: cannot reach the sound server");
            }
            // Never waits more than about 2 s (the server may hang).
            let mut op: *mut c_void = std::ptr::null_mut();
            for _ in 0..400 {
                (lib.mainloop_iterate)(ml, 0, std::ptr::null_mut());
                match (lib.context_get_state)(ctx) {
                    PA_CONTEXT_READY if op.is_null() => {
                        op = (lib.context_get_server_info)(
                            ctx,
                            got,
                            (&mut answer as *mut Option<String>).cast(),
                        );
                    }
                    PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED => {
                        bail!("PulseAudio: cannot reach the sound server")
                    }
                    _ => {}
                }
                if answer.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if !op.is_null() {
                (lib.operation_unref)(op);
            }
            match answer.take() {
                Some(name) if !name.is_empty() => Ok(name),
                Some(_) => bail!("this computer has no sound output"),
                None => bail!("PulseAudio: the sound server didn't answer"),
            }
        })();
        if !ctx.is_null() {
            (lib.context_disconnect)(ctx);
            (lib.context_unref)(ctx);
        }
        (lib.mainloop_free)(ml);
        result
    }
}

/// One open PulseAudio stream (recording or playing).
pub struct Stream {
    lib: &'static Lib,
    s: *mut c_void,
}

impl Stream {
    fn open(dir: c_int, device: Option<&str>, what: &str, attr: BufferAttr) -> Result<Stream> {
        let lib = lib()?;
        let spec = SampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: RATE,
            channels: CHANNELS as u8,
        };
        let device = device.map(|d| CString::new(d).unwrap());
        let what_c = CString::new(what).unwrap();
        let mut err: c_int = 0;
        let s = unsafe {
            (lib.new)(
                std::ptr::null(),
                c"Farlink".as_ptr(),
                dir,
                device.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                what_c.as_ptr(),
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            )
        };
        if s.is_null() {
            bail!("PulseAudio: {} ({what})", error_text(lib, err));
        }
        Ok(Stream { lib, s })
    }

    /// Record what the computer plays (the default output's monitor), in
    /// pieces of 20 ms. The monitor is named after the output, never
    /// `@DEFAULT_MONITOR@`: some PipeWire versions give the default
    /// *input* for that, i.e. the microphone.
    pub fn record_output() -> Result<Stream> {
        let monitor = format!("{}.monitor", default_output(lib()?)?);
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: 20 * MS,
        };
        Stream::open(
            PA_STREAM_RECORD,
            Some(&monitor),
            "Sound for Farlink viewers",
            attr,
        )
    }

    /// Play on the default output, about 60 ms buffered.
    pub fn playback() -> Result<Stream> {
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: 60 * MS,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };
        Stream::open(PA_STREAM_PLAYBACK, None, "Remote computer", attr)
    }
}

// The stream is used by one thread at a time (it is moved, never shared).
unsafe impl Send for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { (self.lib.free)(self.s) };
    }
}

impl Source for Stream {
    fn next(&mut self) -> Result<Option<Vec<i16>>> {
        let mut pcm = vec![0i16; FRAME_SAMPLES];
        let mut err: c_int = 0;
        let r =
            unsafe { (self.lib.read)(self.s, pcm.as_mut_ptr().cast(), pcm.len() * 2, &mut err) };
        if r < 0 {
            bail!("PulseAudio: {}", error_text(self.lib, err));
        }
        Ok(Some(pcm))
    }
}

impl Sink for Stream {
    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        let mut err: c_int = 0;
        let r = unsafe { (self.lib.write)(self.s, pcm.as_ptr().cast(), pcm.len() * 2, &mut err) };
        if r < 0 {
            bail!("PulseAudio: {}", error_text(self.lib, err));
        }
        Ok(())
    }
}
