//! A meeting: an hour of two tracks, the microphone and the sound of the computer, written down as
//! it goes into the store (`meeting_store`).
//!
//! The sound comes first and the text behind it. Each track has its thread, which cuts the sound
//! into pieces (`cut`) and puts each piece on the disk as soon as it closes; one thread decodes
//! the pieces in the order they closed, with the engine kept loaded for the length of the meeting
//! (`server`), writes each as its turns, then erases its sound. A busy machine falls behind, and
//! catches up.
//!
//! # The voices
//!
//! The microphone is `Me` (voice 0); the track that holds several people, the computer's (the
//! microphone's with `room`), has its voices told apart (`voices`): once a piece of it is decoded,
//! it is given to the model, each word goes to the voice that speaks in its middle, and the piece
//! is written as one turn per voice, in the order they spoke. The voices are numbered from 1 in
//! the order they are first written, after the highest number the meeting has; with `room` the
//! computer is one voice more, numbered when it is first written. Nothing of a voice is kept but
//! its number: a model started again (after a crash of it or of the daemon) gives new numbers.
//! A piece of that track written more than a minute after it closed (the time held back by a
//! dictation, a failing engine or what a crash left not counted) means the machine does not
//! keep up: its voices are not told apart for the rest of the meeting. On loudspeakers the
//! microphone hears the others again: what the computer played at the same time is taken out
//! of it (`echo`) before it is cut. The model and the canceller run in processes of their own
//! (`helper`).
//!
//! The meeting is a thing of its own beside the dictation (`daemon::Core`). They meet in one
//! place: while a dictation listens, the microphone track hears silence, and while a dictation
//! runs, nothing is decoded, the voices neither.
//!
//! # What it survives
//!
//! - **The daemon dies** (a crash, `kill -9`, a SIGTERM: the service stopped, the session
//!   closed): the daemon started again takes the meeting up (`recover`, on a thread of its own,
//!   so the socket and a dictation do not wait), in the state it was in. If recording, a turn
//!   `missed` covers the time from its last sound to now, and the tracks are opened again. If the
//!   machine started again in between, or nothing was heard of it for more than 5 minutes, it is
//!   cut instead: `finishing` while what it recorded is written, then `cut`, ended at its last
//!   sound; a `start` meanwhile is refused, and says so.
//! - **A hole in a track** (a sleep, a device gone): a track is dated by its samples, from a time
//!   read on the clock that counts a sleep. A track that falls behind that clock by more than
//!   3 s more than it ever was has a hole: its open piece is closed, a turn `missed` as long as
//!   the hole is written (once, if both tracks had it), and what follows is dated after it.
//! - **A track that ends, fails, or gives nothing for 5 s** is opened again until it works: the
//!   new default device is recorded; the time it was not heard is a hole.
//! - **The engine fails on a piece** (an error, no answer in 2 minutes): the piece is tried again
//!   on a fresh engine, then is a turn `missed` of its voice. A piece of 3 s or more with no word
//!   is tried once more on a fresh engine; if that one finds no word either, an empty answer is
//!   believed for 10 minutes, so music does not start the engine again and again.
//! - **A piece that cannot be put on the disk** (a full disk) is a turn `missed` of its voice.
//!
//! # What it tells
//!
//! Every change of the meeting (it starts, is paused, goes on, is stopped, is over, is taken up
//! or cut) and every problem (the engine that does not start or fails piece after piece, a track
//! that is lost) goes to `Shared::tell`, the one place, as an `Event` for whoever `tell_to` gave.
//! It is called under the lock of the meeting, from the thread that makes the change: the events
//! come in the order of the changes, and what is told to must not wait (the daemon sends them to
//! its own thread). A problem is told once as long as it lasts, and is in `Report::problems`
//! until it is over.
//!
//! Three events go to the programs of the session as well, with bugle (`announce`): the meeting
//! started, its progress every `[meeting] every`, and its end. They are sent to a thread of
//! their own, never waited for, and carry no word of what is said.
//!
//! # On the disk
//!
//! Everything a daemon started again needs to take a meeting up is in the store and in its
//! folder, `$XDG_DATA_HOME/vocaline/meetings/<meeting>/`, private to its owner:
//!
//! - `meeting.json`: `{"meeting":12,"started_at":<ms>,"room":false,"boot":"<boot id>",
//!   "paused_at":null,"stopped_at":null,"cut":false,"every":"10m","announced":0}`, written whole at the start and again when
//!   it is paused (`paused_at`: a pause has no sound to date it), resumed, stopped (`stopped_at`)
//!   or cut (`cut`, and its last sound as `stopped_at`), and when its pace is changed (`every`) or
//!   an event was sent (`announced`, the last turn told).
//! - `alive`: the time, rewritten every second while the meeting goes on, not synced.
//! - `mic/` and `computer/`, one per track.
//! - in each, `<ms>.open`: the piece being recorded, as it grows; `<ms>.pcm`: a closed piece, not
//!   yet written. Raw 16 kHz mono signed 16-bit little-endian; `<ms>` is the wall-clock time of its
//!   first sample, in milliseconds since the Unix epoch, and its length gives its end. A `.pcm`
//!   is written whole, then renamed, then its `.open` removed: a `.pcm` wins over an `.open` of
//!   the same name. An `.open` a crash left is a piece like a `.pcm`; half a sample at its end is
//!   dropped.
//! - A piece is written as its turns, all in one transaction, each with its track; the first
//!   starts at the piece's `<ms>`. A piece is erased once its turns are in the store. A piece
//!   whose turns are in the store but that a crash left on the disk is the one the store has a
//!   turn of, of the same meeting and track, that starts at its `<ms>`: it is not written twice.
//!   A piece with no word has no turn, and decoding it again writes nothing.
//! - The folder goes with the meeting once everything is written.
//!
//! With `[meeting] keep_audio`, the whole sound of each track, as it was heard (pauses and holes
//! left out), is also written to `$XDG_DATA_HOME/vocaline/meeting-audio/<meeting>/mic.wav` and
//! `computer.wav`: G.711 µ-law, 8 bits at 16 kHz, which any player plays, appended as it comes;
//! the lengths in their header are written when the meeting is over. The folder is the meeting's
//! `audio_path`.

mod announce;
mod cut;
mod echo;
mod helper;
mod server;
mod short;
mod voices;

pub use announce::{Every, System, VOCALINE};
pub use echo::{Cancel, Canceller};
pub use helper::{HelperEcho, HelperVoices, run_helper};
pub use server::{CrispServer, Heard, Server, Transcriber};
pub use voices::{Diarizer, Session};

use crate::audio::{Capture, Microphone, SAMPLE_RATE};
use crate::events::{Event, State};
use crate::meeting_store::{Ending, Kind, NewTurn, Status, Store};
use crate::phrases::Fillers;
use crate::stats::count_words;
use crate::vocabulary::Vocabulary;
use cut::Cutter;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{DirBuilder, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// How long an engine that could not start, or a turn that could not be written, waits before it
/// is tried again: the piece stays on the disk.
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 5_000 });

/// How often a track that cannot be opened is tried again.
const REOPEN: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1_000 });

/// A track that gives no sound for this long is opened again: its device may be gone.
const STALL: Duration = Duration::from_secs(5);

/// How often a meeting going on says on the disk that it is alive.
const ALIVE: Duration = Duration::from_secs(1);

/// A daemon started again this soon after the last sign of a meeting, on the same start of the
/// machine, takes it up; later, nobody expects to be recorded any more and it is cut.
const TAKE_UP_MS: i64 = 5 * 60_000;

/// A track behind the clock by this much more than it ever was has a hole: a sleep, a device
/// gone. Less is a busy machine that reads late what is waiting in the pipe.
const HOLE_MS: i64 = 3_000;

/// A piece this long that comes back with no word may be the engine's fault (#66 saw one): it
/// is tried once more on a fresh engine.
const LONG_PIECE: usize = 3 * SAMPLE_RATE as usize;

/// After a fresh engine found no word either, an empty answer is believed this long: music or
/// noise does not start the engine again and again.
const BELIEVE_EMPTY_MS: i64 = 10 * 60_000;

/// How often a decoding held back by a dictation looks again.
const DICTATION_WAIT: Duration = Duration::from_millis(50);

/// A piece of the track of several voices written this long after it closed (a dictation and
/// a failing engine left out) means the machine does not keep up with the voices: #65 saw a
/// line at most 13 s after its sentence, on a laptop on battery. Past it, the voices are not
/// told apart for the rest of the meeting, and the text catches up.
const TOO_SLOW_MS: i64 = 60_000;

/// How long the microphone waits for what the computer played at the same time, to take its
/// echo out: the two tracks are read apart, a little more or less late.
const FAR_WAIT: Duration = Duration::from_millis(150);

/// A canceller that failed is started again after this.
const CANCEL_AGAIN_MS: i64 = 10_000;

/// The clocks of a meeting; a test sets them by hand.
pub trait Clock: Send + Sync {
    /// The time, in milliseconds since the Unix epoch.
    fn now(&self) -> i64;
    /// Milliseconds since the machine started, sleep included, and never set back: how long a
    /// track was not heard.
    fn since_boot(&self) -> i64;
    /// What tells this start of the machine from the others.
    fn boot(&self) -> String;
}

/// The clocks of the machine.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        jiff::Timestamp::now().as_millisecond()
    }

    fn since_boot(&self) -> i64 {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        t.tv_sec * 1000 + t.tv_nsec / 1_000_000
    }

    fn boot(&self) -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_string())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Track {
    Mic,
    Computer,
}

impl Track {
    const BOTH: [Track; 2] = [Track::Mic, Track::Computer];

    fn name(self) -> &'static str {
        match self {
            Track::Mic => "mic",
            Track::Computer => "computer",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// What a meeting is recorded and written with.
pub struct Ports {
    pub mic: Arc<dyn Microphone>,
    /// The sound the computer plays.
    pub computer: Arc<dyn Microphone>,
    pub transcriber: Arc<dyn Transcriber>,
    /// Tells the voices of the track that holds several people apart.
    pub voices: Arc<dyn Diarizer>,
    /// Takes the echo of the computer out of the microphone.
    pub echo: Arc<dyn Canceller>,
    pub clock: Arc<dyn Clock>,
}

/// Where a meeting is kept.
pub struct Places {
    /// The store of the meetings.
    pub store: PathBuf,
    /// The folder of the sound not yet written, one folder per meeting.
    pub sound: PathBuf,
    /// The user's vocabulary, read when a meeting starts.
    pub vocabulary: PathBuf,
    /// Where the whole sound of each meeting is kept, one folder per meeting; none: it is not.
    pub kept_audio: Option<PathBuf>,
}

/// A meeting as the commands show it (see docs/events.md). Times are ISO 8601 with the offset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub meeting: i64,
    pub title: Option<String>,
    pub status: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    /// The number of the last turn written, 0 before the first.
    pub last: i64,
    /// Seconds of sound heard and not yet written.
    pub behind_s: u64,
    /// The whole sound stays on the disk once the text is written (`[meeting] keep_audio`).
    pub keeps_sound: bool,
    /// Why the voices are not told apart now; none while they are, or when nothing tells.
    #[serde(default)]
    pub voices_off: Option<String>,
    /// What goes wrong at this moment, one sentence each: the engine does not start, a track is
    /// lost. Empty once it is over.
    #[serde(default)]
    pub problems: Vec<String>,
    /// How often the progress of the meeting is announced; none for one that is not going on.
    #[serde(default)]
    pub every: Option<Every>,
}

/// The time of `ms` where the machine is, with its offset.
pub fn iso(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| {
            t.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%dT%H:%M:%S%:z")
                .to_string()
        })
        .unwrap_or_default()
}

impl Report {
    /// A meeting as the store has it, with `behind` samples not yet written.
    pub fn of(
        meeting: &crate::meeting_store::Meeting,
        behind: u64,
        voices_off: Option<String>,
    ) -> Report {
        Report {
            meeting: meeting.id,
            title: (!meeting.title.is_empty()).then(|| meeting.title.clone()),
            status: meeting.status.as_str().into(),
            started_at: iso(meeting.started_at),
            ended_at: meeting.ended_at.map(iso),
            last: meeting.last,
            behind_s: (behind + u64::from(SAMPLE_RATE) / 2) / u64::from(SAMPLE_RATE),
            keeps_sound: meeting.audio_path.is_some(),
            voices_off,
            problems: Vec::new(),
            every: None,
        }
    }
}

/// The meetings of the daemon: at most one at a time.
#[derive(Clone)]
pub struct Meetings {
    shared: Arc<Shared>,
}

struct Shared {
    ports: Ports,
    places: Places,
    fillers: Fillers,
    /// The state of the dictation, as the daemon sets it.
    dictation: Arc<Mutex<State>>,
    going: Mutex<Option<Going>>,
    /// Told when a piece is waiting, written, or a track has ended.
    changed: Condvar,
    /// A test killed this daemon: nothing more is done, as after a `kill -9`.
    dead: AtomicBool,
    /// What the computer played lately, for the microphone to take its echo out.
    far: Mutex<echo::Far>,
    /// Told when more of it is known.
    played: Condvar,
    /// Where the changes of the meeting and its problems are told, as events (`tell_to`).
    told: Mutex<Vec<Teller>>,
    /// What announces the meetings with bugle, once `announce_with` gave it.
    heralding: OnceLock<announce::Heralding>,
}

/// Who is told what the meeting does (`Meetings::tell_to`).
type Teller = Box<dyn Fn(Event) + Send + Sync>;

/// What can go wrong while a meeting is recorded, told once as long as it lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Problem {
    /// The engine does not start, or fails piece after piece.
    Engine,
    Track(Track),
}

struct Going {
    id: i64,
    title: String,
    status: Status,
    /// What `meeting.json` says.
    about: About,
    folder: PathBuf,
    /// The tracks record while it is true; each pause has its own.
    run: Arc<AtomicBool>,
    /// The track threads still running.
    recording: usize,
    /// The closed pieces not yet written, in the order they closed.
    waiting: VecDeque<Waiting>,
    /// The samples of the piece each track holds open.
    open: [u64; 2],
    /// The holes already told: a sleep is one hole for both tracks.
    holes: Vec<(i64, i64)>,
    /// The folder the whole sound is kept in, when it is.
    kept: Option<PathBuf>,
    /// The time (`since_boot`, ms) the decoding spent held back by what is not the machine's
    /// speed: a dictation, a failing engine, what a crash left.
    held: i64,
    /// Why the voices are not told apart now.
    voices_off: Option<String>,
    /// What goes wrong now, each with the sentence that told it.
    problems: Vec<(Problem, String)>,
    /// How its progress is announced.
    pace: announce::Pace,
}

/// `meeting.json`: what the store does not say and a daemon started again needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct About {
    meeting: i64,
    started_at: i64,
    room: bool,
    /// The start of the machine it was recorded on.
    #[serde(default)]
    boot: String,
    /// When the pause going on began.
    #[serde(default)]
    paused_at: Option<i64>,
    /// When it was stopped, or when its last sound was, for one that is cut.
    #[serde(default)]
    stopped_at: Option<i64>,
    /// It ends `cut`, not `done`.
    #[serde(default)]
    cut: bool,
    /// The pace of its progress, once it was given one: it holds if the daemon dies.
    #[serde(default)]
    every: Option<Every>,
    /// The last turn an event was sent for, written once the event was sent.
    #[serde(default)]
    announced: i64,
}

#[derive(Debug, Clone)]
struct Waiting {
    track: Track,
    start: i64,
    end: i64,
    what: What,
    /// When it closed (`since_boot`) and the time held back then; none for what a crash left.
    closed: Option<(i64, i64)>,
}

#[derive(Debug, Clone)]
enum What {
    /// A piece on the disk, to decode.
    Piece { path: PathBuf, samples: usize },
    /// The track heard nothing: a turn `missed`, of no voice.
    Hole,
    /// A piece that could not be kept: a turn `missed`, of its voice.
    Lost,
}

#[derive(Deserialize)]
struct StartAsk {
    #[serde(default)]
    title: String,
    #[serde(default)]
    room: bool,
    #[serde(default)]
    every: Option<Every>,
}

impl Meetings {
    pub fn new(
        ports: Ports,
        places: Places,
        fillers: Fillers,
        dictation: Arc<Mutex<State>>,
    ) -> Meetings {
        Meetings {
            shared: Arc::new(Shared {
                ports,
                places,
                fillers,
                dictation,
                going: Mutex::new(None),
                changed: Condvar::new(),
                dead: AtomicBool::new(false),
                far: Mutex::new(echo::Far::default()),
                played: Condvar::new(),
                told: Mutex::new(Vec::new()),
                heralding: OnceLock::new(),
            }),
        }
    }

    /// The answer line to a `meeting …` command of the socket, `meeting ` taken off.
    pub fn answer(&self, command: &str) -> String {
        let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
        let result = match (verb, rest.trim()) {
            ("start", ask) => {
                serde_json::from_str::<StartAsk>(if ask.is_empty() { "{}" } else { ask })
                    .map_err(|e| format!("meeting start: {e}"))
                    .and_then(|ask| self.start_paced(&ask.title, ask.room, ask.every))
                    .map(Some)
            }
            ("pause", "") => self.pause().map(Some),
            ("resume", "") => self.resume().map(Some),
            ("stop", "") => self.stop().map(Some),
            ("every", pace) => pace
                .parse::<Every>()
                .and_then(|every| self.every(every))
                .map(Some),
            ("status", "") => self.status(),
            _ => Err(format!("unknown command: meeting {command}")),
        };
        match result {
            Ok(Some(report)) => serde_json::to_string(&report).expect("a report serialises"),
            Ok(None) => r#"{"meeting":null}"#.into(),
            Err(error) => serde_json::json!({ "error": error }).to_string(),
        }
    }

    /// A meeting that tells its progress as the daemon does.
    #[cfg(test)]
    pub fn start(&self, title: &str, room: bool) -> Result<Report, String> {
        self.start_paced(title, room, None)
    }

    /// Starts a meeting that tells its progress `every`; none: as the daemon does.
    pub fn start_paced(
        &self,
        title: &str,
        room: bool,
        every: Option<Every>,
    ) -> Result<Report, String> {
        let shared = &self.shared;
        let mut going = shared.going.lock().unwrap();
        if let Some(going) = &*going {
            return Err(going_on(going.id, going.status));
        }
        shared.ports.transcriber.check()?;
        let mut store = shared.store()?;
        // One a crash left open is being taken up (`recover`): another one is not started over it.
        if let Some(left) = store.going().map_err(|e| e.to_string())? {
            return Err(going_on(left.id, left.status));
        }
        // Both tracks before the meeting is made: a track that cannot be heard makes none.
        let mic = shared
            .ports
            .mic
            .open()
            .map_err(|e| format!("the microphone could not be opened: {e}"))?;
        let computer = shared
            .ports
            .computer
            .open()
            .map_err(|e| format!("the sound of the computer could not be recorded: {e}"))?;
        let clock = &shared.ports.clock;
        let (now, since_boot) = (clock.now(), clock.since_boot());
        let pace = shared.pace(every, 0, now);
        let id = store
            .start_meeting(title.trim(), now)
            .map_err(|e| e.to_string())?;
        let about = About {
            meeting: id,
            started_at: now,
            room,
            boot: clock.boot(),
            paused_at: None,
            stopped_at: None,
            cut: false,
            every: Some(pace.every()),
            announced: 0,
        };
        let folder = shared.places.sound.join(id.to_string());
        let kept = shared
            .places
            .kept_audio
            .as_ref()
            .map(|kept| kept.join(id.to_string()));
        let made = make_folder(&folder, &about).and_then(|()| match &kept {
            Some(kept) => private_folder(kept).and_then(|()| {
                store
                    .set_audio_path(id, kept)
                    .map_err(|e| io::Error::other(e.to_string()))
            }),
            None => Ok(()),
        });
        if let Err(e) = made {
            // Nothing was recorded: no meeting was made.
            let _ = store.end_meeting(id, now, Ending::Done);
            let _ = store.delete_meeting(id);
            let _ = std::fs::remove_dir_all(&folder);
            if let Some(kept) = &kept {
                let _ = std::fs::remove_dir_all(kept);
            }
            return Err(format!(
                "the sound of the meeting cannot be kept in {}: {e}",
                folder.display()
            ));
        }
        let run = Arc::new(AtomicBool::new(true));
        *going = Some(Going {
            id,
            title: title.trim().to_string(),
            status: Status::Recording,
            about,
            folder,
            run: Arc::clone(&run),
            recording: 2,
            waiting: VecDeque::new(),
            open: [0, 0],
            holes: Vec::new(),
            kept,
            held: 0,
            voices_off: None,
            problems: Vec::new(),
            pace,
        });
        shared.tell(going.as_ref().expect("made above").seen());
        shared.announce_started(going.as_ref().expect("made above"));
        drop(going);
        self.record(Track::Mic, Some(mic), &run, (now, since_boot));
        self.record(Track::Computer, Some(computer), &run, (now, since_boot));
        self.beat(id);
        self.pace(id);
        let this = self.clone();
        thread::spawn(move || this.decode(id));
        self.report(id)
    }

    pub fn pause(&self) -> Result<Report, String> {
        let id = {
            let mut going = self.shared.going.lock().unwrap();
            let going = going.as_mut().ok_or(NO_MEETING)?;
            match going.status {
                Status::Recording => {
                    self.shared
                        .store()?
                        .set_status(going.id, Status::Paused)
                        .map_err(|e| e.to_string())?;
                    going.run.store(false, Ordering::SeqCst);
                    going.status = Status::Paused;
                    // On the disk: a pause has no sound to date it after a crash.
                    going.about.paused_at = Some(self.shared.ports.clock.now());
                    going.save();
                    going.clear_tracks();
                    self.shared.tell(going.seen());
                }
                Status::Paused => {}
                _ => return Err(format!("meeting {} is finishing", going.id)),
            }
            going.id
        };
        self.report(id)
    }

    pub fn resume(&self) -> Result<Report, String> {
        let shared = &self.shared;
        let mut guard = shared.going.lock().unwrap();
        let going = guard.as_mut().ok_or(NO_MEETING)?;
        let id = going.id;
        match going.status {
            Status::Paused => {}
            Status::Recording => {
                drop(guard);
                return self.report(id);
            }
            _ => return Err(format!("meeting {id} is finishing")),
        }
        let mic = shared
            .ports
            .mic
            .open()
            .map_err(|e| format!("the microphone could not be opened: {e}"))?;
        let computer = shared
            .ports
            .computer
            .open()
            .map_err(|e| format!("the sound of the computer could not be recorded: {e}"))?;
        let (now, since_boot) = (shared.ports.clock.now(), shared.ports.clock.since_boot());
        let mut store = shared.store()?;
        write_pause(&mut store, going, now)?;
        store
            .set_status(id, Status::Recording)
            .map_err(|e| e.to_string())?;
        going.save();
        let run = Arc::new(AtomicBool::new(true));
        going.run = Arc::clone(&run);
        going.status = Status::Recording;
        going.recording += 2;
        going.pace.resumed(now);
        shared.tell(going.seen());
        drop(guard);
        self.record(Track::Mic, Some(mic), &run, (now, since_boot));
        self.record(Track::Computer, Some(computer), &run, (now, since_boot));
        self.report(id)
    }

    pub fn stop(&self) -> Result<Report, String> {
        let mut going = self.shared.going.lock().unwrap();
        let going = going.as_mut().ok_or(NO_MEETING)?;
        let now = self.shared.ports.clock.now();
        match going.status {
            Status::Recording | Status::Paused => {
                let mut store = self.shared.store()?;
                write_pause(&mut store, going, now)?;
                store
                    .set_status(going.id, Status::Finishing)
                    .map_err(|e| e.to_string())?;
                going.run.store(false, Ordering::SeqCst);
                going.status = Status::Finishing;
                going.about.stopped_at = Some(now);
                going.save();
                going.clear_tracks();
                self.shared.tell(going.seen());
                self.shared.changed.notify_all();
            }
            _ => {}
        }
        // Before the lock is let go: with nothing left to write, the meeting is over at once.
        self.report_of(going.id, Some(going))
    }

    /// The meeting going on, none when there is none.
    pub fn status(&self) -> Result<Option<Report>, String> {
        let going = self.shared.going.lock().unwrap();
        going
            .as_ref()
            .map(|g| self.report_of(g.id, Some(g)))
            .transpose()
    }

    /// Sends every change of the meeting, and every problem, to `tell` as an event, in the
    /// order they happen. `tell` runs on the thread that makes the change, under the lock of the
    /// meeting: it must not wait for anything. Set before `recover` and the first meeting.
    pub fn tell_to(&self, tell: impl Fn(Event) + Send + Sync + 'static) {
        self.shared.told.lock().unwrap().push(Box::new(tell));
    }

    /// Takes up, on a thread of its own, the meeting a daemon that died left going: the same
    /// meeting in the state it was in, or, after a restart of the machine or too long a gap,
    /// what it recorded written and the meeting cut.
    pub fn recover(&self) {
        let this = self.clone();
        thread::spawn(move || {
            if let Err(e) = this.take_up() {
                eprintln!("vocaline: the meeting left going cannot be taken up: {e}");
            }
        });
    }

    fn take_up(&self) -> Result<(), String> {
        let shared = &self.shared;
        let clock = &shared.ports.clock;
        let mut guard = shared.going.lock().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        let mut store = shared.store()?;
        let Some(left) = store.going().map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let id = left.id;
        let folder = shared.places.sound.join(id.to_string());
        let about = std::fs::read(folder.join("meeting.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<About>(&bytes).ok());
        let room = about.as_ref().is_some_and(|a| a.room);
        let pieces = left_on_disk(&folder, &store, id);
        let alive = std::fs::read_to_string(folder.join("alive"))
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        let heard = pieces.iter().map(|p| p.end).chain(alive).max();
        let (now, since_boot) = (clock.now(), clock.since_boot());
        let mut about = about.unwrap_or(About {
            meeting: id,
            started_at: left.started_at,
            room,
            boot: String::new(),
            paused_at: None,
            stopped_at: None,
            cut: false,
            every: None,
            announced: 0,
        });
        // The last sound: a pause or a stop has none after it.
        let last_sound = match left.status {
            Status::Paused => about.paused_at,
            Status::Finishing => about.stopped_at,
            _ => None,
        }
        .or(heard)
        .unwrap_or(left.started_at)
        .max(left.started_at);
        let last_sign = heard.unwrap_or(last_sound).max(last_sound);
        let same_boot = !about.boot.is_empty() && about.boot == clock.boot();
        let take_up = same_boot && now - last_sign <= TAKE_UP_MS && !about.cut;
        let mut status = left.status;
        if !take_up && !about.cut {
            eprintln!("vocaline: meeting {id} was cut; what it recorded is written");
            store
                .set_status(id, Status::Finishing)
                .map_err(|e| e.to_string())?;
            status = Status::Finishing;
            about.stopped_at = Some(last_sound);
            about.cut = true;
        }
        let recording = status == Status::Recording;
        if recording && now > last_sound {
            eprintln!("vocaline: meeting {id} is taken up");
            store
                .add_turn(
                    id,
                    &NewTurn {
                        kind: Kind::Missed,
                        started_at: last_sound,
                        ended_at: now,
                        voice: None,
                        text: String::new(),
                    },
                )
                .map_err(|e| e.to_string())?;
        }
        let run = Arc::new(AtomicBool::new(recording));
        let pace = shared.pace(about.every, about.announced, now);
        let going = Going {
            id,
            title: left.title,
            status,
            about,
            folder,
            run: Arc::clone(&run),
            recording: if recording { 2 } else { 0 },
            waiting: pieces.into(),
            open: [0, 0],
            holes: Vec::new(),
            kept: left.audio_path,
            held: 0,
            voices_off: None,
            problems: Vec::new(),
            pace,
        };
        if going.folder.exists() {
            going.save();
        }
        shared.tell(going.seen());
        *guard = Some(going);
        drop(guard);
        if recording {
            // Opened as soon as they can be: a device may not be back yet.
            self.record(Track::Mic, None, &run, (now, since_boot));
            self.record(Track::Computer, None, &run, (now, since_boot));
        }
        self.beat(id);
        self.pace(id);
        let this = self.clone();
        thread::spawn(move || this.decode(id));
        Ok(())
    }

    /// The daemon dies: its threads stop where they are, and leave the disk and the store as
    /// they are.
    #[cfg(test)]
    pub fn kill(&self) {
        self.shared.dead.store(true, Ordering::SeqCst);
        self.shared.changed.notify_all();
    }

    fn dead(&self) -> bool {
        self.shared.dead.load(Ordering::SeqCst)
    }

    fn report(&self, id: i64) -> Result<Report, String> {
        let going = self.shared.going.lock().unwrap();
        self.report_of(id, going.as_ref().filter(|g| g.id == id))
    }

    /// Under the lock of the meeting, `going`: the end of a meeting is written under it too, so
    /// what the store says and what the daemon knows are of the same moment.
    fn report_of(&self, id: i64, going: Option<&Going>) -> Result<Report, String> {
        let store = self.shared.store()?;
        let meeting = store
            .meeting(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("there is no meeting {id}"))?;
        let (behind, voices_off, problems, every) =
            going.map_or((0, None, Vec::new(), None), |g| {
                let behind = g
                    .waiting
                    .iter()
                    .map(|w| match w.what {
                        What::Piece { samples, .. } => samples as u64,
                        _ => 0,
                    })
                    .sum::<u64>()
                    + g.open.iter().sum::<u64>();
                let problems = g.problems.iter().map(|(_, said)| said.clone()).collect();
                (behind, g.voices_off.clone(), problems, Some(g.pace.every()))
            });
        Ok(Report {
            problems,
            every,
            ..Report::of(&meeting, behind, voices_off)
        })
    }

    /// Records a track on its own thread, until its `run` is false. `origin` is the time, on
    /// both clocks, its first sample is heard at; with no capture, it is opened there.
    fn record(
        &self,
        track: Track,
        capture: Option<Box<dyn Capture>>,
        run: &Arc<AtomicBool>,
        origin: (i64, i64),
    ) {
        let (folder, kept) = {
            let going = self.shared.going.lock().unwrap();
            let going = going.as_ref().expect("a meeting going on");
            (
                going.folder.join(track.name()),
                going
                    .kept
                    .as_ref()
                    .map(|kept| kept.join(format!("{}.wav", track.name()))),
            )
        };
        let microphone = match track {
            Track::Mic => Arc::clone(&self.shared.ports.mic),
            Track::Computer => Arc::clone(&self.shared.ports.computer),
        };
        let recorder = Recorder {
            meetings: self.clone(),
            track,
            microphone,
            run: Arc::clone(run),
            folder,
            segment: Segment::new(origin.0, origin.1),
            mirror: None,
            cancel: None,
            cancel_again: 0,
            kept: kept.and_then(|path| match open_kept(&path) {
                Ok(file) => Some(file),
                Err(e) => {
                    eprintln!(
                        "vocaline: the sound cannot be kept in {}: {e}",
                        path.display()
                    );
                    None
                }
            }),
        };
        thread::spawn(move || recorder.run(capture));
    }

    /// Says on the disk, every second, that the meeting is alive: a daemon started again
    /// knows from it how long the meeting was not heard.
    fn beat(&self, id: i64) {
        let this = self.clone();
        thread::spawn(move || {
            loop {
                let folder = {
                    let going = this.shared.going.lock().unwrap();
                    match going.as_ref().filter(|g| g.id == id) {
                        Some(going) if !this.dead() => going.folder.clone(),
                        _ => return,
                    }
                };
                let now = this.shared.ports.clock.now();
                // Not synced: a power cut loses a second of it at most.
                let part = folder.join("alive.part");
                if std::fs::write(&part, now.to_string()).is_ok() {
                    let _ = std::fs::rename(&part, folder.join("alive"));
                }
                thread::sleep(ALIVE);
            }
        });
    }

    /// Decodes the pieces of the meeting as they come, then ends it once it is stopped and all
    /// written.
    fn decode(&self, id: i64) {
        let shared = &self.shared;
        let Some((room, folder)) = shared
            .going
            .lock()
            .unwrap()
            .as_ref()
            .filter(|g| g.id == id)
            .map(|g| (g.about.room, g.folder.clone()))
        else {
            return;
        };
        let mut store = loop {
            match shared.store() {
                Ok(store) => break store,
                Err(e) => {
                    eprintln!("vocaline: meeting {id} cannot be written: {e}");
                    thread::sleep(RETRY);
                }
            }
        };
        // `Me` is the microphone with a headset; the others are numbered as they are first
        // written, after the numbers the meeting has (a daemon started again numbers on).
        let me = if room { None } else { store.voice(id, 0).ok() };
        let next = store
            .voices(id)
            .ok()
            .and_then(|voices| voices.iter().map(|v| v.number + 1).max())
            .unwrap_or(1)
            .max(1);
        let several = if room { Track::Mic } else { Track::Computer };
        let mut teller = voices::Teller::new(Arc::clone(&shared.ports.voices), next);
        // With `--room`, the sound of the computer is one voice, numbered when first written.
        let mut computer: Option<i64> = None;
        // As in a dictation: an edit is read from the next meeting on.
        let (vocabulary, _) = Vocabulary::load(&shared.places.vocabulary);
        let clean = |text: &str| shared.fillers.drop(&vocabulary.correct(text));
        let mut engine = Loaded::new(Arc::clone(&shared.ports.transcriber));
        // What was last said on each track, for the short pieces after it.
        let mut before = [short::Before::default(), short::Before::default()];
        // How the piece in front went so far.
        let mut failed = 0;
        let mut emptied = false;
        // Its turns, once known: a write that failed is tried again with them.
        let mut ready: Option<Vec<NewTurn>> = None;
        // The pieces in a row the engine failed on twice.
        let mut strikes = 0;
        let this_meeting = |g: &Going| g.id == id;
        while let Some(piece) = self.next_piece(id) {
            let clock = &shared.ports.clock;
            let began = clock.since_boot();
            // A dictation goes first.
            while *shared.dictation.lock().unwrap() != State::Idle && !self.dead() {
                thread::sleep(DICTATION_WAIT);
            }
            self.hold(id, clock.since_boot() - began);
            if self.dead() {
                return;
            }
            if piece.track == several
                && let Some((closed, held)) = piece.closed
                && teller.off(clock.since_boot()).is_none()
            {
                let late = clock.since_boot() - closed - (self.held(id) - held);
                if late > TOO_SLOW_MS {
                    eprintln!(
                        "vocaline: meeting {id} is {} s behind: its voices are not told apart \
                         any more, its text catches up",
                        late / 1000
                    );
                    teller.too_slow();
                }
            }
            let voice = match piece.track {
                Track::Mic => me,
                Track::Computer => computer,
            };
            let missed = |voice| NewTurn {
                kind: Kind::Missed,
                started_at: piece.start,
                ended_at: piece.end,
                voice,
                text: String::new(),
            };
            let turns = match (ready.take(), &piece.what) {
                (Some(turns), _) => turns,
                (None, What::Hole) => vec![missed(None)],
                (None, What::Lost) => vec![missed(voice)],
                (None, What::Piece { path, .. }) => match read_pcm(path) {
                    Err(e) => {
                        eprintln!("vocaline: a piece of meeting {id} cannot be read: {e}");
                        vec![missed(voice)]
                    }
                    Ok(pcm) => {
                        let fresh = engine.server.is_none() || engine.answered == 0;
                        let asked = clock.since_boot();
                        let server = match engine.server() {
                            Ok(server) => server,
                            Err(e) => {
                                eprintln!(
                                    "vocaline: the engine of meeting {id} could not start: {e}"
                                );
                                self.trouble(
                                    Problem::Engine,
                                    format!("the engine of meeting {id} could not start: {e}"),
                                    this_meeting,
                                );
                                thread::sleep(RETRY);
                                self.hold(id, clock.since_boot() - asked);
                                continue;
                            }
                        };
                        let answer = before[piece.track.index()].transcribe(server.as_mut(), &pcm);
                        if self.dead() {
                            return;
                        }
                        engine.answered += 1;
                        match answer {
                            Err(e) => {
                                engine.server = None;
                                self.hold(id, clock.since_boot() - asked);
                                failed += 1;
                                if failed < 2 {
                                    eprintln!(
                                        "vocaline: the engine of meeting {id} failed, the piece \
                                         is tried on a fresh one: {e}"
                                    );
                                    continue;
                                }
                                eprintln!(
                                    "vocaline: the engine of meeting {id} failed twice on a \
                                     piece, it is missed: {e}"
                                );
                                strikes += 1;
                                // One piece missed is not an error; piece after piece is.
                                if strikes >= 2 {
                                    self.trouble(
                                        Problem::Engine,
                                        format!("the engine of meeting {id} keeps failing: {e}"),
                                        this_meeting,
                                    );
                                }
                                vec![missed(voice)]
                            }
                            Ok(heard) => {
                                strikes = 0;
                                self.relieved(Problem::Engine, this_meeting);
                                let since_boot = clock.since_boot();
                                if count_words(&heard.text) == 0 && pcm.len() >= LONG_PIECE {
                                    if !fresh && since_boot >= engine.believe_empty_until {
                                        // The engine may have gone wrong, not the piece.
                                        eprintln!(
                                            "vocaline: a long piece of meeting {id} came back \
                                             with no word, it is tried on a fresh engine"
                                        );
                                        engine.server = None;
                                        emptied = true;
                                        continue;
                                    }
                                    if fresh && emptied {
                                        engine.believe_empty_until = since_boot + BELIEVE_EMPTY_MS;
                                    }
                                }
                                let mut voice = voice;
                                if piece.track == Track::Computer
                                    && room
                                    && computer.is_none()
                                    && count_words(&heard.text) > 0
                                {
                                    computer = store.voice(id, teller.new_number()).ok();
                                    voice = computer;
                                }
                                // The voices once the text is known: a piece with no word
                                // costs them nothing.
                                let rows = (piece.track == several && !heard.words.is_empty())
                                    .then(|| teller.rows(&pcm, since_boot))
                                    .flatten();
                                let runs: Vec<_> = match rows {
                                    Some(rows) => {
                                        let mut slots = voices::slots(&heard.words, &rows);
                                        voices::smooth(&heard.words, &mut slots);
                                        voices::runs(&slots)
                                            .into_iter()
                                            .map(|(slot, words)| {
                                                let number = teller.number(slot);
                                                (store.voice(id, number).ok(), words)
                                            })
                                            .collect()
                                    }
                                    None => Vec::new(),
                                };
                                piece_turns(&piece, &heard, &runs, voice, clean)
                            }
                        }
                    }
                },
            };
            self.voices_off(id, teller.off(clock.since_boot()));
            if self.dead() {
                return;
            }
            let added = match piece.what {
                What::Hole => store.add_turn(id, &turns[0]).map(drop),
                _ => store.add_turns(id, piece.track.name(), &turns).map(drop),
            };
            if let Err(e) = added {
                eprintln!("vocaline: a turn of meeting {id} could not be written: {e}");
                ready = Some(turns);
                thread::sleep(RETRY);
                continue;
            }
            if let What::Piece { path, .. } = &piece.what
                && let Err(e) = std::fs::remove_file(path)
            {
                eprintln!("vocaline: a piece of meeting {id} could not be erased: {e}");
            }
            // What a crash left is not how fast the machine is.
            if piece.closed.is_none() {
                self.hold(id, clock.since_boot() - began);
            }
            failed = 0;
            emptied = false;
            self.written(id);
        }
        if self.dead() {
            return;
        }
        drop(teller);
        // Unloaded before the meeting is said to be over.
        drop(engine);
        let mut going = shared.going.lock().unwrap();
        let (stopped_at, how, kept) = going
            .as_ref()
            .map(|g| {
                (
                    g.about.stopped_at,
                    if g.about.cut {
                        Ending::Cut
                    } else {
                        Ending::Done
                    },
                    g.kept.clone(),
                )
            })
            .unwrap_or((None, Ending::Done, None));
        let stopped_at = stopped_at.unwrap_or_else(|| shared.ports.clock.now());
        if let Some(kept) = kept {
            for track in Track::BOTH {
                let path = kept.join(format!("{}.wav", track.name()));
                if let Err(e) = close_kept(&path) {
                    eprintln!("vocaline: the sound kept in {}: {e}", path.display());
                }
            }
        }
        let ended = store.end_meeting(id, stopped_at, how);
        if let Err(e) = &ended {
            eprintln!("vocaline: meeting {id} could not be ended: {e}");
            shared.tell(Event::Error {
                message: format!("meeting {id} could not be ended: {e}"),
            });
        }
        match std::fs::remove_dir_all(&folder) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                eprintln!("vocaline: the sound folder of meeting {id} could not be removed: {e}");
            }
            _ => {}
        }
        if let Some(g) = going.as_mut().filter(|_| ended.is_ok()) {
            g.status = if how == Ending::Cut {
                Status::Cut
            } else {
                Status::Done
            };
            shared.tell(g.seen());
            self.announce_ended(&store, id, how == Ending::Cut);
        }
        *going = None;
        shared.changed.notify_all();
    }

    /// Tells a problem once, for as long as it lasts: `current` says it is still the going
    /// meeting's, or the track's, that has it.
    fn trouble(&self, problem: Problem, said: String, current: impl Fn(&Going) -> bool) {
        let mut going = self.shared.going.lock().unwrap();
        if let Some(g) = going.as_mut().filter(|g| current(g))
            && g.raise(problem, said.clone())
        {
            self.shared.tell(Event::Error { message: said });
        }
    }

    /// The problem is over: `status` no more says it.
    fn relieved(&self, problem: Problem, current: impl Fn(&Going) -> bool) {
        if let Some(g) = self
            .shared
            .going
            .lock()
            .unwrap()
            .as_mut()
            .filter(|g| current(g))
        {
            g.clear(problem);
        }
    }

    /// The first piece waiting; none once the meeting is stopped and every piece written.
    fn next_piece(&self, id: i64) -> Option<Waiting> {
        let mut going = self.shared.going.lock().unwrap();
        loop {
            if self.dead() {
                return None;
            }
            let g = going.as_ref().filter(|g| g.id == id)?;
            if let Some(piece) = g.waiting.front() {
                return Some(piece.clone());
            }
            if g.status == Status::Finishing && g.recording == 0 {
                return None;
            }
            going = self.shared.changed.wait(going).unwrap();
        }
    }

    /// The decoding of meeting `id` was held back `ms` by what is not the machine's speed.
    fn hold(&self, id: i64, ms: i64) {
        if let Some(g) = self
            .shared
            .going
            .lock()
            .unwrap()
            .as_mut()
            .filter(|g| g.id == id)
        {
            g.held += ms.max(0);
        }
    }

    fn held(&self, id: i64) -> i64 {
        let going = self.shared.going.lock().unwrap();
        going.as_ref().filter(|g| g.id == id).map_or(0, |g| g.held)
    }

    fn voices_off(&self, id: i64, why: Option<&str>) {
        if let Some(g) = self
            .shared
            .going
            .lock()
            .unwrap()
            .as_mut()
            .filter(|g| g.id == id)
        {
            g.voices_off = why.map(String::from);
        }
    }

    fn written(&self, id: i64) {
        let mut going = self.shared.going.lock().unwrap();
        if let Some(g) = going.as_mut().filter(|g| g.id == id) {
            g.waiting.pop_front();
        }
        self.shared.changed.notify_all();
    }
}

const NO_MEETING: &str = "no meeting is going on";

fn going_on(id: i64, status: Status) -> String {
    if status == Status::Finishing {
        format!("meeting {id} is finishing: a new one can start once what it recorded is written")
    } else {
        format!("meeting {id} is going on")
    }
}

impl Shared {
    fn store(&self) -> Result<Store, String> {
        Store::open(&self.places.store).map_err(|e| e.to_string())
    }

    /// The one place where a change of the meeting, or a problem, is told: to whoever
    /// `tell_to` gave. Called under the lock of the meeting, so the events come in the order of
    /// the changes.
    fn tell(&self, event: Event) {
        for tell in &*self.told.lock().unwrap() {
            tell(event.clone());
        }
    }
}

impl Going {
    /// The meeting as the stream tells it: its number, title, status and start, never what is
    /// said in it.
    fn seen(&self) -> Event {
        Event::Meeting {
            meeting: Some(self.id),
            title: (!self.title.is_empty()).then(|| self.title.clone()),
            status: Some(self.status.as_str().into()),
            started_at: Some(iso(self.about.started_at)),
        }
    }

    /// Notes a problem; false if it is already there.
    fn raise(&mut self, problem: Problem, said: String) -> bool {
        if self.problems.iter().any(|(has, _)| *has == problem) {
            return false;
        }
        self.problems.push((problem, said));
        true
    }

    fn clear(&mut self, problem: Problem) {
        self.problems.retain(|(has, _)| *has != problem);
    }

    /// A track that is not recorded cannot be lost.
    fn clear_tracks(&mut self) {
        self.problems
            .retain(|(has, _)| !matches!(has, Problem::Track(_)));
    }

    /// Puts `about` on the disk, whole or not at all.
    fn save(&self) {
        let json = serde_json::to_vec(&self.about).expect("about serialises");
        if let Err(e) = write_synced(&self.folder.join("meeting.json"), &json) {
            eprintln!(
                "vocaline: meeting {} cannot be put on the disk: {e}",
                self.id
            );
        }
    }
}

/// The engine of a meeting, started when a piece needs it.
struct Loaded {
    transcriber: Arc<dyn Transcriber>,
    server: Option<Box<dyn Server>>,
    /// The pieces the server running now has answered.
    answered: usize,
    /// Until then (`since_boot`), an empty answer is not the engine's fault.
    believe_empty_until: i64,
}

impl Loaded {
    fn new(transcriber: Arc<dyn Transcriber>) -> Loaded {
        Loaded {
            transcriber,
            server: None,
            answered: 0,
            believe_empty_until: 0,
        }
    }

    fn server(&mut self) -> io::Result<&mut Box<dyn Server>> {
        if self.server.is_none() {
            self.answered = 0;
            self.server = Some(self.transcriber.start()?);
        }
        Ok(self.server.as_mut().expect("started above"))
    }
}

/// The turns of a piece: one per voice in the order they spoke (`runs`, the words of each), or,
/// when its voices are not told, one of `voice`. The first starts with the piece, each ends
/// where the next begins; a turn left with no word once `clean` is not written.
fn piece_turns(
    piece: &Waiting,
    heard: &Heard,
    runs: &[(Option<i64>, std::ops::Range<usize>)],
    voice: Option<i64>,
    clean: impl Fn(&str) -> String,
) -> Vec<NewTurn> {
    let turn = |voice, started_at, text| NewTurn {
        kind: Kind::Speech,
        started_at,
        ended_at: piece.end,
        voice,
        text,
    };
    if runs.is_empty() {
        return vec![turn(voice, piece.start, clean(&heard.text))];
    }
    let mut turns: Vec<NewTurn> = Vec::new();
    for (voice, words) in runs {
        let said: Vec<&str> = heard.words[words.clone()]
            .iter()
            .map(|w| w.text.as_str())
            .collect();
        let text = clean(&said.join(" "));
        if count_words(&text) == 0 {
            continue;
        }
        let start = (piece.start + heard.words[words.start].start).clamp(piece.start, piece.end);
        match turns.last_mut() {
            Some(last) if last.voice == *voice => {
                last.text.push(' ');
                last.text.push_str(&text);
            }
            Some(last) => {
                let start = start.max(last.started_at);
                last.ended_at = start;
                turns.push(turn(*voice, start, text));
            }
            None => turns.push(turn(*voice, piece.start, text)),
        }
    }
    turns
}

/// The pieces a daemon that died left on the disk and not written, in the order they began. The
/// written ones are erased.
fn left_on_disk(folder: &Path, store: &Store, id: i64) -> Vec<Waiting> {
    let mut left = Vec::new();
    for track in Track::BOTH {
        let Ok(entries) = std::fs::read_dir(folder.join(track.name())) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        // A `.pcm` before the `.open` of the same name, which it wins over.
        paths.sort_by_key(|path| path.extension() != Some("pcm".as_ref()));
        let mut seen = std::collections::HashSet::new();
        for path in paths {
            let start = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<i64>().ok());
            let piece = matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("pcm" | "open")
            );
            let Some(start) = start.filter(|_| piece) else {
                // A `.part` a crash left: its `.open` is still there.
                if path.extension() == Some("part".as_ref()) {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            };
            // Half a sample at the end of an `.open` is not a sample.
            let samples = std::fs::metadata(&path).map_or(0, |m| m.len() as usize / 2);
            let written = store.has_turn(id, track.name(), start).unwrap_or(false);
            if !seen.insert(start) || samples == 0 || written {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            left.push(Waiting {
                track,
                start,
                end: start + ms(samples as u64),
                what: What::Piece { path, samples },
                closed: None,
            });
        }
    }
    left.sort_by_key(|piece| piece.start);
    left
}

/// The pause that ends now, as its turn.
fn write_pause(store: &mut Store, going: &mut Going, now: i64) -> Result<(), String> {
    let Some(paused_at) = going.about.paused_at.take() else {
        return Ok(());
    };
    store
        .add_turn(
            going.id,
            &NewTurn {
                kind: Kind::Pause,
                started_at: paused_at,
                ended_at: now,
                voice: None,
                text: String::new(),
            },
        )
        .map(drop)
        .map_err(|e| e.to_string())
}

fn ms(samples: u64) -> i64 {
    (samples * 1000 / u64::from(SAMPLE_RATE)) as i64
}

fn private_folder(folder: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(folder)
}

fn make_folder(folder: &Path, about: &About) -> io::Result<()> {
    for track in Track::BOTH {
        private_folder(&folder.join(track.name()))?;
    }
    let json = serde_json::to_vec(about).expect("about serialises");
    write_synced(&folder.join("meeting.json"), &json)
}

/// Writes a file whole under a temporary name, then renames it: it is there whole or not at all.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let part = path.with_extension("part");
    let mut file = private_file(&part)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&part, path)
}

fn private_file(path: &Path) -> io::Result<File> {
    File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn read_pcm(path: &Path) -> io::Result<Vec<i16>> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect())
}

// The sound kept: a WAV file of G.711 µ-law, 8 bits a sample, which any player plays, half the
// size of the samples and written as they come with no library.

/// The length of the header `open_kept` writes.
const KEPT_HEADER: u64 = 58;

/// The file a track's whole sound is appended to, made with its header if it is new.
fn open_kept(path: &Path) -> io::Result<File> {
    let mut file = File::options()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.len() == 0 {
        let mut header = Vec::with_capacity(KEPT_HEADER as usize);
        header.extend(b"RIFF");
        // Not known until the end: as long as it can be, as a recorder streaming does.
        header.extend(u32::MAX.to_le_bytes());
        header.extend(b"WAVEfmt ");
        header.extend(18u32.to_le_bytes());
        header.extend(7u16.to_le_bytes()); // µ-law
        header.extend(1u16.to_le_bytes());
        header.extend(SAMPLE_RATE.to_le_bytes());
        header.extend(SAMPLE_RATE.to_le_bytes());
        header.extend(1u16.to_le_bytes());
        header.extend(8u16.to_le_bytes());
        header.extend(0u16.to_le_bytes());
        header.extend(b"fact");
        header.extend(4u32.to_le_bytes());
        header.extend(u32::MAX.to_le_bytes());
        header.extend(b"data");
        header.extend(u32::MAX.to_le_bytes());
        file.write_all(&header)?;
    }
    Ok(file)
}

/// Writes the lengths in the header of a kept file, once nothing more is added to it.
fn close_kept(path: &Path) -> io::Result<()> {
    let mut file = match File::options().write(true).open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    let length = file.metadata()?.len();
    let data = u32::try_from(length.saturating_sub(KEPT_HEADER)).unwrap_or(u32::MAX);
    let whole = u32::try_from(length - 8).unwrap_or(u32::MAX);
    for (at, value) in [(4, whole), (46, data), (54, data)] {
        file.seek(SeekFrom::Start(at))?;
        file.write_all(&value.to_le_bytes())?;
    }
    file.sync_all()
}

/// A sample in G.711 µ-law.
fn mulaw(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32_635;
    let x = i32::from(sample);
    let sign = if x < 0 { 0x80 } else { 0 };
    let x = x.abs().min(CLIP) + BIAS;
    let exponent = (31 - x.leading_zeros() as i32) - 7;
    let mantissa = (x >> (exponent + 3)) & 0x0f;
    !((sign | (exponent << 4) | mantissa) as u8)
}

/// One track of the meeting, on its own thread.
struct Recorder {
    meetings: Meetings,
    track: Track,
    microphone: Arc<dyn Microphone>,
    run: Arc<AtomicBool>,
    folder: PathBuf,
    segment: Segment,
    /// The `.open` file of the piece being recorded: the time of its first sample, and the
    /// samples written.
    mirror: Option<(i64, File, usize)>,
    /// The file the whole sound of the track is kept in, when it is.
    kept: Option<File>,
    /// The microphone's echo canceller, started with its first sound.
    cancel: Option<Box<dyn Cancel>>,
    /// When (`since_boot`) a canceller that failed is started again.
    cancel_again: i64,
}

/// A stretch of a track heard with no hole in it: its samples are dated by their count from its
/// start. A hole begins a new one.
struct Segment {
    cutter: Cutter,
    /// The time of its first sample.
    wall: i64,
    /// The same time on the clock that counts a sleep and is never set back.
    since_boot: i64,
    /// Its samples heard.
    heard: u64,
    /// The samples heard when its cutter began.
    cut_at: u64,
    /// The least the samples were ever late on the clock: a machine where they come faster
    /// than the clock (a test, a fast device) is not taken for one with holes.
    least_late: i64,
}

impl Segment {
    fn new(wall: i64, since_boot: i64) -> Segment {
        Segment {
            cutter: Cutter::default(),
            wall,
            since_boot,
            heard: 0,
            cut_at: 0,
            least_late: 0,
        }
    }

    /// The time of the sample `at`, counted from the start of the cutter.
    fn time(&self, at: u64) -> i64 {
        self.wall + ms(self.cut_at + at)
    }
}

impl Recorder {
    fn run(mut self, mut capture: Option<Box<dyn Capture>>) {
        // 100 ms, as a dictation reads it.
        let mut buf = vec![0; SAMPLE_RATE as usize / 10];
        // A failure is told once, until the track is heard again.
        let mut told = false;
        let name = self.track.name();
        let tell = |told: &mut bool, what: String| {
            (!std::mem::replace(told, true)).then(|| {
                eprintln!("vocaline: the {name} track {what}");
                format!("the {name} track {what}")
            })
        };

        while self.run.load(Ordering::SeqCst) {
            if self.meetings.dead() {
                return;
            }
            let Some(open) = capture.as_mut() else {
                match self.microphone.open() {
                    Ok(open) => capture = Some(open),
                    Err(e) => {
                        self.lost(tell(
                            &mut told,
                            format!("cannot be opened, it is tried again: {e}"),
                        ));
                        thread::sleep(REOPEN);
                    }
                }
                continue;
            };
            let n = match open.read_timeout(&mut buf, STALL) {
                Ok(0) => {
                    self.lost(tell(&mut told, "ended, it is opened again".into()));
                    None
                }
                Ok(n) => Some(n),
                Err(e) => {
                    self.lost(tell(&mut told, format!("stopped, it is opened again: {e}")));
                    None
                }
            };
            if self.meetings.dead() {
                return;
            }
            let Some(n) = n else {
                // A new device may be another default one: what was open is closed here.
                capture = None;
                self.flush();
                continue;
            };
            // Heard after the pause or the stop: dropped.
            if !self.run.load(Ordering::SeqCst) {
                break;
            }
            if std::mem::take(&mut told) {
                self.found();
            }
            let since_boot = self.meetings.shared.ports.clock.since_boot();
            self.hear(&mut buf[..n], since_boot);
        }
        drop(capture);
        self.flush();
        let shared = &self.meetings.shared;
        let mut going = shared.going.lock().unwrap();
        if let Some(g) = going.as_mut() {
            g.recording -= 1;
        }
        shared.changed.notify_all();
    }

    /// Whether this thread is the one of the recording going on: not one of a pause that is over.
    fn ours(&self) -> impl Fn(&Going) -> bool + use<> {
        let run = Arc::clone(&self.run);
        move |g| Arc::ptr_eq(&g.run, &run) && run.load(Ordering::SeqCst)
    }

    /// The track is lost: told once, until it is heard again.
    fn lost(&self, said: Option<String>) {
        if let Some(said) = said {
            self.meetings
                .trouble(Problem::Track(self.track), said, self.ours());
        }
    }

    fn found(&self) {
        self.meetings
            .relieved(Problem::Track(self.track), self.ours());
    }

    fn hear(&mut self, chunk: &mut [i16], since_boot: i64) {
        let n = chunk.len() as u64;
        let segment = &mut self.segment;
        let late = since_boot - segment.since_boot - ms(segment.heard + n);
        let hole = late - segment.least_late;
        if hole > HOLE_MS {
            // What was heard before ends where its samples say; what comes now begins after the
            // hole, as long as the clock says it was.
            let end = segment.wall + ms(segment.heard);
            self.flush();
            self.segment = Segment::new(end + hole, since_boot - ms(n));
            self.hole(end, end + hole);
        } else {
            segment.least_late = segment.least_late.min(late);
        }
        let at = self.segment.wall + ms(self.segment.heard);
        match self.track {
            Track::Mic if self.dictating() => chunk.fill(0),
            Track::Mic => self.cancel_echo(chunk, at, since_boot),
            Track::Computer => {
                let shared = &self.meetings.shared;
                shared.far.lock().unwrap().played(at, chunk);
                shared.played.notify_all();
            }
        }
        if let Some(kept) = &mut self.kept {
            let bytes: Vec<u8> = chunk.iter().map(|&s| mulaw(s)).collect();
            if let Err(e) = kept.write_all(&bytes) {
                eprintln!("vocaline: the sound of the meeting cannot be kept any more: {e}");
                self.kept = None;
            }
        }
        let pieces = self.segment.cutter.push(chunk);
        self.segment.heard += n;
        for piece in pieces {
            self.keep(piece);
        }
        self.mirror();
    }

    /// Closes the piece open, if any, and begins a new cutter.
    fn flush(&mut self) {
        let cutter = std::mem::take(&mut self.segment.cutter);
        if let Some(piece) = cutter.finish() {
            self.keep(piece);
        }
        self.segment.cut_at = self.segment.heard;
        self.drop_mirror();
        if let Some(g) = self.meetings.shared.going.lock().unwrap().as_mut() {
            g.open[self.track.index()] = 0;
        }
    }

    /// Nothing was heard from `start` to `end`: one turn `missed`, whichever track tells it
    /// first.
    fn hole(&self, start: i64, end: i64) {
        let shared = &self.meetings.shared;
        let mut going = shared.going.lock().unwrap();
        if let Some(g) = going.as_mut()
            && !g.holes.iter().any(|&(s, e)| s < end && start < e)
        {
            g.holes.push((start, end));
            g.waiting.push_back(Waiting {
                track: self.track,
                start,
                end,
                what: What::Hole,
                closed: None,
            });
        }
        shared.changed.notify_all();
    }

    /// Takes out of what the microphone heard at `at` the echo of what the computer played then.
    fn cancel_echo(&mut self, chunk: &mut [i16], at: i64, since_boot: i64) {
        let shared = &self.meetings.shared;
        if self.cancel.is_none() {
            if since_boot < self.cancel_again {
                return;
            }
            match shared.ports.echo.start() {
                Ok(cancel) => self.cancel = Some(cancel),
                Err(e) => {
                    eprintln!("vocaline: the echo canceller cannot start, tried again soon: {e}");
                    self.cancel_again = since_boot + CANCEL_AGAIN_MS;
                    return;
                }
            }
        }
        let far = {
            let mut far = shared.far.lock().unwrap();
            let deadline = Instant::now() + FAR_WAIT;
            // Waited for only while the computer's track is just behind: one that stopped, or
            // that is ahead, is not.
            let until = at + ms(chunk.len() as u64);
            while far.end().is_some_and(|end| end < until && end >= at - 500) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || self.meetings.dead() {
                    break;
                }
                far = shared.played.wait_timeout(far, left).unwrap().0;
            }
            far.from(at, chunk.len())
        };
        let cancel = self.cancel.as_mut().expect("started above");
        if let Err(e) = cancel.cancel(chunk, &far) {
            eprintln!("vocaline: the echo canceller failed, it is started again soon: {e}");
            self.cancel = None;
            self.cancel_again = since_boot + CANCEL_AGAIN_MS;
        }
    }

    /// What a dictation hears is not the meeting's.
    fn dictating(&self) -> bool {
        matches!(
            *self.meetings.shared.dictation.lock().unwrap(),
            State::Loading | State::Listening
        )
    }

    fn path(&self, start: i64, extension: &str) -> PathBuf {
        self.folder.join(format!("{start}.{extension}"))
    }

    /// Puts a closed piece on the disk, and in the queue; one that cannot be is a turn
    /// `missed`.
    fn keep(&mut self, piece: cut::Piece) {
        let start = self.segment.time(piece.start);
        let end = start + ms(piece.samples.len() as u64);
        let path = self.path(start, "pcm");
        let what = match write_synced(&path, &pcm_bytes(&piece.samples)) {
            Ok(()) => What::Piece {
                path,
                samples: piece.samples.len(),
            },
            Err(e) => {
                eprintln!(
                    "vocaline: a piece of the meeting could not be kept, it is missed: {}: {e}",
                    path.display()
                );
                let _ = std::fs::remove_file(path.with_extension("part"));
                What::Lost
            }
        };
        if self
            .mirror
            .as_ref()
            .is_some_and(|(open, ..)| *open == start)
        {
            self.drop_mirror();
        }
        let shared = &self.meetings.shared;
        let since_boot = shared.ports.clock.since_boot();
        let mut going = shared.going.lock().unwrap();
        if let Some(g) = going.as_mut() {
            g.waiting.push_back(Waiting {
                track: self.track,
                start,
                end,
                what,
                closed: Some((since_boot, g.held)),
            });
        }
        shared.changed.notify_all();
    }

    /// Keeps the `.open` file in step with the open piece.
    fn mirror(&mut self) {
        let open = self
            .segment
            .cutter
            .open()
            .map(|(start, samples)| (self.segment.time(start), samples.len()));
        if self.mirror.as_ref().map(|(start, ..)| *start) != open.map(|(start, _)| start) {
            self.drop_mirror();
        }
        let held = open.map_or(0, |(_, samples)| samples as u64);
        if let Some(g) = self.meetings.shared.going.lock().unwrap().as_mut() {
            g.open[self.track.index()] = held;
        }
        let Some((start, _)) = open else {
            return;
        };
        if self.mirror.is_none() {
            match private_file(&self.path(start, "open")) {
                Ok(file) => self.mirror = Some((start, file, 0)),
                // The piece is still kept whole when it closes.
                Err(e) => {
                    eprintln!("vocaline: the open piece cannot be put on the disk: {e}");
                    return;
                }
            }
        }
        let (_, file, written) = self.mirror.as_mut().expect("opened above");
        let (_, samples) = self.segment.cutter.open().expect("open above");
        if file.write_all(&pcm_bytes(&samples[*written..])).is_ok() {
            *written = samples.len();
        }
    }

    fn drop_mirror(&mut self) {
        if let Some((start, ..)) = self.mirror.take() {
            let _ = std::fs::remove_file(self.path(start, "open"));
        }
    }
}

#[cfg(test)]
mod tests;
