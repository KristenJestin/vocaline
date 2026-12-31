//! The voices and the echo canceller are C and C++ libraries: they never run in the daemon,
//! where a crash would take the dictation down with them. Each runs in a process of its own,
//! the same program started as `vocaline meeting-helper voices|echo`, for as long as the meeting
//! needs it, at the lowest priority and killed with the daemon. The daemon talks to it on its
//! standard input and output, in little-endian binary:
//!
//! - voices: it says how many voices the model has (`u32`) once loaded; then for each `u32 n`
//!   and `n` samples (`i16`) of the track, it answers `u32 rows` and `rows` × voices `f32`.
//! - echo: for each `u32 n`, `n` samples of the microphone and `n` of the computer, it answers
//!   the `n` samples of the microphone without the echo.
//!
//! A helper that dies or does not answer in time is a failure of what it does, never of the
//! meeting: the text goes on without it.

use super::echo::{Cancel, Canceller};
use super::voices::{Diarizer, Session};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// The threads of the voices, as #65 measured them, shared with the text: one is decoded at a
/// time.
const THREADS: c_int = 4;
/// Up to 14 chunks of 0.72 s waiting are decoded at once: a piece costs about one step.
const CATCHUP: c_int = 14;
/// How long the model of the voices may take to load.
const LOADING: Duration = Duration::from_secs(120);
/// How long a piece (11 s at most) may take: a helper silent this long is stuck.
const VOICES_ANSWER: Duration = Duration::from_secs(60);
/// How long 100 ms of the microphone may take to come back without its echo.
const ECHO_ANSWER: Duration = Duration::from_secs(1);
/// The canceller PipeWire's echo-cancel module uses, a plugin of `pipewire-audio`.
const ECHO_PLUGIN: &str = "/usr/lib/spa-0.2/aec/libspa-aec-webrtc.so";

/// The model and the library of the voices.
pub struct HelperVoices {
    /// `libcrispasr.so`, which CrispASR installs beside its program.
    library: Option<PathBuf>,
    model: PathBuf,
}

impl HelperVoices {
    /// The voices of the CrispASR whose program is `engine` (a path, or a name looked up in
    /// `PATH`), with `model`.
    pub fn new(engine: &Path, model: PathBuf) -> HelperVoices {
        HelperVoices {
            library: beside(engine),
            model,
        }
    }
}

/// The `libcrispasr.so…` in the folder of the program `engine`.
fn beside(engine: &Path) -> Option<PathBuf> {
    let program = if engine.components().count() > 1 {
        engine.to_path_buf()
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|folder| folder.join(engine))
            .find(|path| path.is_file())?
    };
    let folder = program.canonicalize().ok()?.parent()?.to_path_buf();
    let mut found: Vec<PathBuf> = std::fs::read_dir(&folder)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("libcrispasr.so"))
        })
        .collect();
    // The shortest name is the link to the others, or the only one.
    found.sort_by_key(|path| path.as_os_str().len());
    found.into_iter().next()
}

impl Diarizer for HelperVoices {
    fn check(&self) -> Result<(), String> {
        if !self.model.exists() {
            return Err(format!(
                "the voice model {} is missing: `vocaline setup` fetches it",
                self.model.display()
            ));
        }
        if self.library.is_none() {
            return Err("CrispASR's library (libcrispasr.so) is not beside its program".into());
        }
        Ok(())
    }

    fn start(&self) -> io::Result<Box<dyn Session>> {
        let library = self
            .library
            .as_ref()
            .ok_or_else(|| io::Error::other("libcrispasr.so is not beside crispasr"))?;
        let mut helper = Helper::start(&[
            "voices".as_ref(),
            library.as_os_str(),
            self.model.as_os_str(),
        ])?;
        let mut speakers = [0; 4];
        helper.read(&mut speakers, LOADING)?;
        Ok(Box::new(VoicesSession {
            helper,
            speakers: u32::from_le_bytes(speakers) as usize,
        }))
    }
}

struct VoicesSession {
    helper: Helper,
    speakers: usize,
}

impl Session for VoicesSession {
    fn push(&mut self, pcm: &[i16]) -> io::Result<Vec<Vec<f32>>> {
        let mut asked = (pcm.len() as u32).to_le_bytes().to_vec();
        asked.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        self.helper.write(&asked)?;
        let mut rows = [0; 4];
        self.helper.read(&mut rows, VOICES_ANSWER)?;
        let rows = u32::from_le_bytes(rows) as usize;
        let mut bytes = vec![0; rows * self.speakers * 4];
        self.helper.read(&mut bytes, VOICES_ANSWER)?;
        let floats: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        Ok(floats
            .chunks(self.speakers.max(1))
            .map(<[f32]>::to_vec)
            .collect())
    }
}

/// The echo canceller of PipeWire.
pub struct HelperEcho;

impl Canceller for HelperEcho {
    fn start(&self) -> io::Result<Box<dyn Cancel>> {
        Ok(Box::new(EchoSession {
            helper: Helper::start(&["echo".as_ref()])?,
        }))
    }
}

struct EchoSession {
    helper: Helper,
}

impl Cancel for EchoSession {
    fn cancel(&mut self, near: &mut [i16], far: &[i16]) -> io::Result<()> {
        let mut asked = (near.len() as u32).to_le_bytes().to_vec();
        asked.extend(near.iter().chain(far).flat_map(|s| s.to_le_bytes()));
        self.helper.write(&asked)?;
        let mut bytes = vec![0; near.len() * 2];
        self.helper.read(&mut bytes, ECHO_ANSWER)?;
        for (sample, b) in near.iter_mut().zip(bytes.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*b);
        }
        Ok(())
    }
}

/// A helper running, killed when dropped.
struct Helper {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Helper {
    fn start(args: &[&std::ffi::OsStr]) -> io::Result<Helper> {
        // The program running, even if an update replaced its file: the helper speaks its tongue.
        let mut command = Command::new("/proc/self/exe");
        command
            .arg("meeting-helper")
            .args(args)
            // The voices never take the GPU: it is the dictation's.
            .env("CUDA_VISIBLE_DEVICES", "")
            .env("OMP_NUM_THREADS", THREADS.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // SAFETY: only system calls between the fork and the exec, no allocation, no lock.
        unsafe {
            command.pre_exec(|| {
                // Killed with the daemon, even one killed: never left running.
                rustix::process::set_parent_process_death_signal(Some(
                    rustix::process::Signal::KILL,
                ))?;
                // A meeting falls behind on a busy machine rather than slowing what is used.
                rustix::process::setpriority_process(None, 19)?;
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let input = child.stdin.take().expect("piped");
        let output = child.stdout.take().expect("piped");
        Ok(Helper {
            child,
            input,
            output,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.input.write_all(bytes)?;
        self.input.flush()
    }

    /// Fills `buf`, or fails once nothing came for `timeout`.
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut got = 0;
        while got < buf.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            let wait = rustix::time::Timespec {
                tv_sec: left.as_secs() as i64,
                tv_nsec: i64::from(left.subsec_nanos()),
            };
            let fd = self.output.as_fd();
            let mut fds = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            if rustix::event::poll(&mut fds, Some(&wait))? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the helper did not answer in time",
                ));
            }
            match self.output.read(&mut buf[got..])? {
                0 => {
                    let status = self.child.try_wait().ok().flatten();
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("the helper stopped ({status:?})"),
                    ));
                }
                n => got += n,
            }
        }
        Ok(())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `vocaline meeting-helper …`, in the process the daemon started: it serves until its input
/// ends.
pub fn run_helper(args: &[String]) -> Result<(), String> {
    match args {
        [what, library, model] if what == "voices" => voices(Path::new(library), model),
        [what] if what == "echo" => echo(),
        _ => Err("meeting-helper: started by the daemon, never by hand".into()),
    }
}

unsafe extern "C" {
    fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
    fn free(pointer: *mut c_void);
}

const RTLD_NOW: c_int = 2;

/// A library loaded for the life of the helper.
fn open_library(path: &Path) -> Result<*mut c_void, String> {
    let name = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: a C string; the library is never closed.
    let handle = unsafe { dlopen(name.as_ptr(), RTLD_NOW) };
    if handle.is_null() {
        return Err(format!("{}: {}", path.display(), last_error()));
    }
    Ok(handle)
}

/// The function `name` of the library, as a `T`, which must be its C type.
///
/// # Safety
/// `T` must be the `extern "C"` function pointer type of the symbol.
unsafe fn function<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
    // SAFETY: a handle from dlopen and a C string.
    let found = unsafe { dlsym(handle, name.as_ptr()) };
    if found.is_null() {
        return Err(format!("{}: {}", name.to_string_lossy(), last_error()));
    }
    // SAFETY: the caller gives the type of the symbol; a function pointer is a pointer.
    Ok(unsafe { std::mem::transmute_copy(&found) })
}

fn last_error() -> String {
    // SAFETY: dlerror gives a C string or null.
    let error = unsafe { dlerror() };
    if error.is_null() {
        return "not found".into();
    }
    // SAFETY: not null, a C string.
    unsafe { CStr::from_ptr(error) }
        .to_string_lossy()
        .into_owned()
}

fn read_request(input: &mut impl Read, samples: usize) -> io::Result<Option<Vec<i16>>> {
    let mut head = [0; 4];
    match input.read_exact(&mut head) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let n = u32::from_le_bytes(head) as usize * samples;
    let mut bytes = vec![0; n * 2];
    input.read_exact(&mut bytes)?;
    Ok(Some(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect(),
    ))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DiarParams {
    n_threads: c_int,
    use_gpu: bool,
    verbosity: c_int,
}

/// Serves the voices of the model, with CrispASR's library.
fn voices(library: &Path, model: &str) -> Result<(), String> {
    // ggml finds its backends (one per kind of CPU) beside the program or in the working
    // folder: beside the library.
    if let Some(folder) = library.parent() {
        std::env::set_current_dir(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    }
    let lib = open_library(library)?;
    type Defaults = unsafe extern "C" fn() -> DiarParams;
    type Init = unsafe extern "C" fn(*const c_char, DiarParams) -> *mut c_void;
    type Speakers = unsafe extern "C" fn(*mut c_void) -> c_int;
    type Begin = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
    type Catchup = unsafe extern "C" fn(*mut c_void, c_int);
    type Push = unsafe extern "C" fn(*mut c_void, *const f32, c_int, *mut c_int) -> *mut f32;
    // SAFETY: the types of nemotron3_diar.h, CrispASR 0.8.61.
    let (defaults, init, speakers, begin, catchup, push) = unsafe {
        (
            function::<Defaults>(lib, c"nemotron3_diar_default_params")?,
            function::<Init>(lib, c"nemotron3_diar_init_from_file")?,
            function::<Speakers>(lib, c"nemotron3_diar_n_speakers")?,
            function::<Begin>(lib, c"nemotron3_diar_stream_begin")?,
            function::<Catchup>(lib, c"nemotron3_diar_stream_set_catchup")?,
            function::<Push>(lib, c"nemotron3_diar_stream_push")?,
        )
    };
    let path = CString::new(model).map_err(|e| e.to_string())?;
    // SAFETY: as nemotron3_diar.h says; the context and the stream live until the process ends.
    let (stream, speakers) = unsafe {
        let mut params = defaults();
        params.n_threads = THREADS;
        params.use_gpu = false;
        params.verbosity = 0;
        let context = init(path.as_ptr(), params);
        if context.is_null() {
            return Err(format!("the voice model {model} could not be loaded"));
        }
        let stream = begin(context, c"low_latency".as_ptr());
        if stream.is_null() {
            return Err("the voices could not start".into());
        }
        catchup(stream, CATCHUP);
        (stream, speakers(context).max(0) as usize)
    };
    let (mut input, mut output) = (io::stdin().lock(), io::stdout().lock());
    let fail = |e: io::Error| e.to_string();
    output
        .write_all(&(speakers as u32).to_le_bytes())
        .and_then(|()| output.flush())
        .map_err(fail)?;
    while let Some(pcm) = read_request(&mut input, 1).map_err(fail)? {
        let pcm: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let mut rows: c_int = 0;
        // SAFETY: `pcm` holds as many samples as said; the rows given are ours to free.
        let probabilities = unsafe {
            let given = push(stream, pcm.as_ptr(), pcm.len() as c_int, &mut rows);
            let rows = if given.is_null() { 0 } else { rows.max(0) };
            let kept = if given.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(given, rows as usize * speakers).to_vec()
            };
            free(given.cast());
            kept
        };
        let rows = probabilities.len() / speakers.max(1);
        let mut answer = (rows as u32).to_le_bytes().to_vec();
        answer.extend(probabilities.iter().flat_map(|p| p.to_le_bytes()));
        output
            .write_all(&answer)
            .and_then(|()| output.flush())
            .map_err(fail)?;
    }
    Ok(())
}

// The C types of PipeWire's SPA plugins (spa/support/plugin.h, spa/interfaces/audio/aec.h).

#[repr(C)]
struct HandleFactory {
    version: u32,
    name: *const c_char,
    info: *const c_void,
    get_size: unsafe extern "C" fn(*const HandleFactory, *const Dict) -> usize,
    init: unsafe extern "C" fn(
        *const HandleFactory,
        *mut Handle,
        *const Dict,
        *const c_void,
        u32,
    ) -> c_int,
}

#[repr(C)]
struct Handle {
    version: u32,
    get_interface: unsafe extern "C" fn(*mut Handle, *const c_char, *mut *mut c_void) -> c_int,
    clear: unsafe extern "C" fn(*mut Handle) -> c_int,
}

#[repr(C)]
struct AudioAec {
    kind: *const c_char,
    version: u32,
    methods: *const AecMethods,
    data: *mut c_void,
}

#[repr(C)]
struct AecMethods {
    version: u32,
    add_listener: *const c_void,
    init: unsafe extern "C" fn(*mut c_void, *const Dict, *const AudioInfo) -> c_int,
    run: unsafe extern "C" fn(
        *mut c_void,
        *const *const f32,
        *const *const f32,
        *const *mut f32,
        u32,
    ) -> c_int,
}

#[repr(C)]
struct DictItem {
    key: *const c_char,
    value: *const c_char,
}

#[repr(C)]
struct Dict {
    flags: u32,
    n_items: u32,
    items: *const DictItem,
}

#[repr(C)]
struct AudioInfo {
    format: u32,
    flags: u32,
    rate: u32,
    channels: u32,
    position: [u32; 64],
}

/// `SPA_AUDIO_FORMAT_F32P`: one array of floats per channel.
const F32_PLANAR: u32 = 518;
/// The canceller works on 10 ms at a time.
const BLOCK: usize = crate::audio::SAMPLE_RATE as usize / 100;

/// Serves the echo canceller of PipeWire.
fn echo() -> Result<(), String> {
    let lib = open_library(Path::new(ECHO_PLUGIN))?;
    type Enum = unsafe extern "C" fn(*mut *const HandleFactory, *mut u32) -> c_int;
    // SAFETY: the type of spa_handle_factory_enum.
    let factories = unsafe { function::<Enum>(lib, c"spa_handle_factory_enum")? };
    // The settings are PipeWire's echo-cancel ones, as #65 measured them: the echo, a high-pass
    // filter and the noise taken out, the gain left alone. They are not the user's to choose.
    let items = [
        (c"webrtc.extended_filter", c"true"),
        (c"webrtc.delay_agnostic", c"true"),
        (c"webrtc.high_pass_filter", c"true"),
        (c"webrtc.noise_suppression", c"true"),
        (c"webrtc.gain_control", c"false"),
    ]
    .map(|(key, value)| DictItem {
        key: key.as_ptr(),
        value: value.as_ptr(),
    });
    let settings = Dict {
        flags: 0,
        n_items: items.len() as u32,
        items: items.as_ptr(),
    };
    let info = AudioInfo {
        format: F32_PLANAR,
        flags: 0,
        rate: crate::audio::SAMPLE_RATE,
        channels: 1,
        position: [0; 64],
    };
    // SAFETY: as the SPA headers say; the handle lives until the process ends.
    let (run, aec) = unsafe {
        let mut factory: *const HandleFactory = std::ptr::null();
        let mut index = 0;
        if factories(&mut factory, &mut index) != 1 || factory.is_null() {
            return Err("the echo canceller has no factory".into());
        }
        let size = ((*factory).get_size)(factory, std::ptr::null());
        let memory: &'static mut [u64] = Box::leak(vec![0u64; size.div_ceil(8)].into_boxed_slice());
        let handle = memory.as_mut_ptr().cast::<Handle>();
        if ((*factory).init)(factory, handle, std::ptr::null(), std::ptr::null(), 0) != 0 {
            return Err("the echo canceller could not start".into());
        }
        let mut aec: *mut c_void = std::ptr::null_mut();
        if ((*handle).get_interface)(
            handle,
            c"Spa:Pointer:Interface:Audio:AEC".as_ptr(),
            &mut aec,
        ) != 0
            || aec.is_null()
        {
            return Err("the echo canceller has no AEC".into());
        }
        let aec = &*aec.cast::<AudioAec>();
        let methods = &*aec.methods;
        if (methods.init)(aec.data, &settings, &info) != 0 {
            return Err("the echo canceller refused its settings".into());
        }
        (methods.run, aec.data)
    };
    let (mut input, mut output) = (io::stdin().lock(), io::stdout().lock());
    let fail = |e: io::Error| e.to_string();
    let (mut near, mut far, mut out) = ([0f32; BLOCK], [0f32; BLOCK], [0f32; BLOCK]);
    while let Some(both) = read_request(&mut input, 2).map_err(fail)? {
        let (heard, played) = both.split_at(both.len() / 2);
        let mut answer = Vec::with_capacity(heard.len() * 2);
        for (heard, played) in heard.chunks(BLOCK).zip(played.chunks(BLOCK)) {
            near.fill(0.0);
            far.fill(0.0);
            for (to, &from) in near.iter_mut().zip(heard) {
                *to = f32::from(from) / 32768.0;
            }
            for (to, &from) in far.iter_mut().zip(played) {
                *to = f32::from(from) / 32768.0;
            }
            let (rec, play, cleaned) = ([near.as_ptr()], [far.as_ptr()], [out.as_mut_ptr()]);
            // SAFETY: one channel of BLOCK samples each.
            let done = unsafe {
                run(
                    aec,
                    rec.as_ptr(),
                    play.as_ptr(),
                    cleaned.as_ptr(),
                    BLOCK as u32,
                )
            };
            if done < 0 {
                return Err(format!("the echo canceller failed ({done})"));
            }
            for &sample in &out[..heard.len()] {
                let sample = (sample * 32768.0).clamp(-32768.0, 32767.0) as i16;
                answer.extend(sample.to_le_bytes());
            }
        }
        output
            .write_all(&answer)
            .and_then(|()| output.flush())
            .map_err(fail)?;
    }
    Ok(())
}
