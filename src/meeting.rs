//! A meeting: an hour of two tracks, the microphone and the sound of the computer, written down as
//! it goes into the store (`meeting_store`).
//!
//! The sound comes first and the text behind it. Each track has its thread, which cuts the sound
//! into pieces (`cut`) and puts each piece on the disk as soon as it closes; one thread decodes
//! the pieces in the order they closed, with the engine kept loaded for the length of the meeting
//! (`server`), writes each as a turn, then erases its sound. A busy machine falls behind, and
//! catches up.
//!
//! The meeting is a thing of its own beside the dictation (`daemon::Core`). They meet in one
//! place: while a dictation listens, the microphone track hears silence, and while a dictation
//! runs, nothing is decoded.
//!
//! # On the disk
//!
//! Everything a daemon started again needs to take a meeting up (#75) is in the store and in its
//! folder, `$XDG_DATA_HOME/vocaline/meetings/<meeting>/`, private to its owner:
//!
//! - `meeting.json`: `{"meeting":12,"started_at":<ms>,"room":false}`, written at the start.
//! - `mic/` and `computer/`, one per track; the voice of `mic` is 0 (`Me`), none with `room`; the
//!   voice of `computer` is 1.
//! - in each, `<ms>.open`: the piece being recorded, as it grows; `<ms>.pcm`: a closed piece, not
//!   yet written. Raw 16 kHz mono signed 16-bit little-endian; `<ms>` is the wall-clock time of its
//!   first sample, in milliseconds since the Unix epoch, and its length gives its end. A `.pcm`
//!   is written whole, then renamed, then its `.open` removed: a `.pcm` wins over an `.open` of
//!   the same name.
//! - A piece is erased once its turn is in the store. A piece whose turn is in the store but that
//!   a crash left on the disk is the one the store has a turn of, of the same meeting, with its
//!   voice and its `<ms>` as `started_at`: it is not written twice. A piece with no word has no
//!   turn, and decoding it again writes nothing.
//! - The folder goes with the meeting once everything is written.

mod cut;
mod server;

pub use server::{CrispServer, Server, Transcriber};

use crate::audio::{Capture, Microphone, SAMPLE_RATE};
use crate::events::State;
use crate::meeting_store::{Ending, Kind, NewTurn, Status, Store};
use crate::phrases::Fillers;
use crate::vocabulary::Vocabulary;
use cut::Cutter;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// How long a decoding that failed waits before it is tried again: the piece stays on the disk.
const RETRY: Duration = Duration::from_secs(5);

/// How often a decoding held back by a dictation looks again.
const DICTATION_WAIT: Duration = Duration::from_millis(50);

/// The time, in milliseconds since the Unix epoch; a test sets it by hand.
pub type WallClock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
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
    pub clock: WallClock,
}

/// Where a meeting is kept.
pub struct Places {
    /// The store of the meetings.
    pub store: PathBuf,
    /// The folder of the sound not yet written, one folder per meeting.
    pub sound: PathBuf,
    /// The user's vocabulary, read when a meeting starts.
    pub vocabulary: PathBuf,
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
    pub fn of(meeting: &crate::meeting_store::Meeting, behind: u64) -> Report {
        Report {
            meeting: meeting.id,
            title: (!meeting.title.is_empty()).then(|| meeting.title.clone()),
            status: meeting.status.as_str().into(),
            started_at: iso(meeting.started_at),
            ended_at: meeting.ended_at.map(iso),
            last: meeting.last,
            behind_s: (behind + u64::from(SAMPLE_RATE) / 2) / u64::from(SAMPLE_RATE),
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
}

struct Going {
    id: i64,
    status: Status,
    paused_at: Option<i64>,
    stopped_at: Option<i64>,
    folder: PathBuf,
    /// The tracks record while it is true; each pause has its own.
    run: Arc<AtomicBool>,
    /// The track threads still running.
    recording: usize,
    /// The closed pieces not yet written, in the order they closed.
    waiting: VecDeque<Waiting>,
    /// The samples of the piece each track holds open.
    open: [u64; 2],
}

#[derive(Debug, Clone)]
struct Waiting {
    track: Track,
    start: i64,
    samples: usize,
    path: PathBuf,
}

#[derive(Deserialize)]
struct StartAsk {
    #[serde(default)]
    title: String,
    #[serde(default)]
    room: bool,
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
                    .and_then(|ask| self.start(&ask.title, ask.room))
                    .map(Some)
            }
            ("pause", "") => self.pause().map(Some),
            ("resume", "") => self.resume().map(Some),
            ("stop", "") => self.stop().map(Some),
            ("status", "") => self.status(),
            _ => Err(format!("unknown command: meeting {command}")),
        };
        match result {
            Ok(Some(report)) => serde_json::to_string(&report).expect("a report serialises"),
            Ok(None) => r#"{"meeting":null}"#.into(),
            Err(error) => serde_json::json!({ "error": error }).to_string(),
        }
    }

    pub fn start(&self, title: &str, room: bool) -> Result<Report, String> {
        let shared = &self.shared;
        let mut going = shared.going.lock().unwrap();
        if let Some(going) = &*going {
            return Err(format!("meeting {} is going on", going.id));
        }
        shared.ports.transcriber.check()?;
        let mut store = shared.store()?;
        // A meeting a crash left open is #75's to take up; another one is not started over it.
        if let Some(left) = store.going().map_err(|e| e.to_string())? {
            return Err(format!("meeting {} is going on", left.id));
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
        let now = (shared.ports.clock)();
        let id = store
            .start_meeting(title.trim(), now)
            .map_err(|e| e.to_string())?;
        let folder = shared.places.sound.join(id.to_string());
        if let Err(e) = make_folder(&folder, id, now, room) {
            // Nothing was recorded: no meeting was made.
            let _ = store.end_meeting(id, now, Ending::Done);
            let _ = store.delete_meeting(id);
            let _ = std::fs::remove_dir_all(&folder);
            return Err(format!(
                "the sound of the meeting cannot be kept in {}: {e}",
                folder.display()
            ));
        }
        let run = Arc::new(AtomicBool::new(true));
        *going = Some(Going {
            id,
            status: Status::Recording,
            paused_at: None,
            stopped_at: None,
            folder: folder.clone(),
            run: Arc::clone(&run),
            recording: 2,
            waiting: VecDeque::new(),
            open: [0, 0],
        });
        drop(going);
        self.record(Track::Mic, mic, &run, now, &folder);
        self.record(Track::Computer, computer, &run, now, &folder);
        let this = self.clone();
        thread::spawn(move || this.decode(id, room, folder));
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
                    going.paused_at = Some((self.shared.ports.clock)());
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
        let now = (shared.ports.clock)();
        let mut store = shared.store()?;
        write_pause(&mut store, going, now)?;
        store
            .set_status(id, Status::Recording)
            .map_err(|e| e.to_string())?;
        let run = Arc::new(AtomicBool::new(true));
        going.run = Arc::clone(&run);
        going.status = Status::Recording;
        going.recording += 2;
        let folder = going.folder.clone();
        drop(guard);
        self.record(Track::Mic, mic, &run, now, &folder);
        self.record(Track::Computer, computer, &run, now, &folder);
        self.report(id)
    }

    pub fn stop(&self) -> Result<Report, String> {
        let id = {
            let mut going = self.shared.going.lock().unwrap();
            let going = going.as_mut().ok_or(NO_MEETING)?;
            let now = (self.shared.ports.clock)();
            match going.status {
                Status::Recording | Status::Paused => {
                    let mut store = self.shared.store()?;
                    write_pause(&mut store, going, now)?;
                    store
                        .set_status(going.id, Status::Finishing)
                        .map_err(|e| e.to_string())?;
                    going.run.store(false, Ordering::SeqCst);
                    going.status = Status::Finishing;
                    going.stopped_at = Some(now);
                    self.shared.changed.notify_all();
                }
                _ => {}
            }
            going.id
        };
        self.report(id)
    }

    /// The meeting going on, none when there is none.
    pub fn status(&self) -> Result<Option<Report>, String> {
        let id = self.shared.going.lock().unwrap().as_ref().map(|g| g.id);
        id.map(|id| self.report(id)).transpose()
    }

    fn report(&self, id: i64) -> Result<Report, String> {
        let store = self.shared.store()?;
        let meeting = store
            .meeting(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("there is no meeting {id}"))?;
        let behind = self
            .shared
            .going
            .lock()
            .unwrap()
            .as_ref()
            .filter(|g| g.id == id)
            .map_or(0, |g| {
                g.waiting.iter().map(|w| w.samples as u64).sum::<u64>() + g.open.iter().sum::<u64>()
            });
        Ok(Report::of(&meeting, behind))
    }

    /// Records a track on its own thread, until its `run` is false or its capture ends.
    fn record(
        &self,
        track: Track,
        capture: Box<dyn Capture>,
        run: &Arc<AtomicBool>,
        origin: i64,
        folder: &Path,
    ) {
        let recorder = Recorder {
            meetings: self.clone(),
            track,
            run: Arc::clone(run),
            origin,
            folder: folder.join(track.name()),
            mirror: None,
        };
        thread::spawn(move || recorder.run(capture));
    }

    /// Decodes the pieces of the meeting as they come, then ends it once it is stopped and all
    /// written.
    fn decode(&self, id: i64, room: bool, folder: PathBuf) {
        let shared = &self.shared;
        let mut store = loop {
            match shared.store() {
                Ok(store) => break store,
                Err(e) => {
                    eprintln!("vocaline: meeting {id} cannot be written: {e}");
                    thread::sleep(RETRY);
                }
            }
        };
        let voices = [if room { None } else { Some(0) }, Some(1)]
            .map(|number| number.and_then(|number| store.voice(id, number).ok()));
        // As in a dictation: an edit is read from the next meeting on.
        let (vocabulary, _) = Vocabulary::load(&shared.places.vocabulary);
        let mut server: Option<Box<dyn Server>> = None;
        while let Some(piece) = self.next_piece(id) {
            // A dictation goes first.
            while *shared.dictation.lock().unwrap() != State::Idle {
                thread::sleep(DICTATION_WAIT);
            }
            let pcm = match read_pcm(&piece.path) {
                Ok(pcm) => pcm,
                Err(e) => {
                    eprintln!(
                        "vocaline: a piece of meeting {id} cannot be read, it is skipped: {e}"
                    );
                    self.written(id);
                    continue;
                }
            };
            let engine = match &mut server {
                Some(engine) => engine,
                None => match shared.ports.transcriber.start() {
                    Ok(engine) => server.insert(engine),
                    Err(e) => {
                        eprintln!("vocaline: the engine of meeting {id} could not start: {e}");
                        thread::sleep(RETRY);
                        continue;
                    }
                },
            };
            let text = match engine.transcribe(&pcm) {
                Ok(text) => text,
                Err(e) => {
                    eprintln!(
                        "vocaline: the engine of meeting {id} failed, it is started again: {e}"
                    );
                    server = None;
                    thread::sleep(RETRY);
                    continue;
                }
            };
            let text = shared.fillers.drop(&vocabulary.correct(&text));
            let turn = NewTurn {
                kind: Kind::Speech,
                started_at: piece.start,
                ended_at: piece.start + ms(piece.samples as u64),
                voice: voices[piece.track.index()],
                text,
            };
            if let Err(e) = store.add_turn(id, &turn) {
                eprintln!("vocaline: a turn of meeting {id} could not be written: {e}");
                thread::sleep(RETRY);
                continue;
            }
            if let Err(e) = std::fs::remove_file(&piece.path) {
                eprintln!("vocaline: a piece of meeting {id} could not be erased: {e}");
            }
            self.written(id);
        }
        // Unloaded before the meeting is said to be over.
        drop(server);
        let mut going = shared.going.lock().unwrap();
        let stopped_at = going
            .as_ref()
            .and_then(|g| g.stopped_at)
            .unwrap_or_else(|| (shared.ports.clock)());
        if let Err(e) = store.end_meeting(id, stopped_at, Ending::Done) {
            eprintln!("vocaline: meeting {id} could not be ended: {e}");
        }
        if let Err(e) = std::fs::remove_dir_all(&folder) {
            eprintln!("vocaline: the sound folder of meeting {id} could not be removed: {e}");
        }
        *going = None;
        shared.changed.notify_all();
    }

    /// The first piece waiting; none once the meeting is stopped and every piece written.
    fn next_piece(&self, id: i64) -> Option<Waiting> {
        let mut going = self.shared.going.lock().unwrap();
        loop {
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

    fn written(&self, id: i64) {
        let mut going = self.shared.going.lock().unwrap();
        if let Some(g) = going.as_mut().filter(|g| g.id == id) {
            g.waiting.pop_front();
        }
        self.shared.changed.notify_all();
    }
}

const NO_MEETING: &str = "no meeting is going on";

impl Shared {
    fn store(&self) -> Result<Store, String> {
        Store::open(&self.places.store).map_err(|e| e.to_string())
    }
}

/// The pause that ends now, as its turn.
fn write_pause(store: &mut Store, going: &mut Going, now: i64) -> Result<(), String> {
    let Some(paused_at) = going.paused_at.take() else {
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

fn make_folder(folder: &Path, id: i64, started_at: i64, room: bool) -> io::Result<()> {
    for track in Track::BOTH {
        private_folder(&folder.join(track.name()))?;
    }
    let about = serde_json::json!({ "meeting": id, "started_at": started_at, "room": room });
    write_synced(&folder.join("meeting.json"), about.to_string().as_bytes())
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

/// One track of the meeting, on its own thread.
struct Recorder {
    meetings: Meetings,
    track: Track,
    run: Arc<AtomicBool>,
    /// The wall-clock time of its first sample.
    origin: i64,
    folder: PathBuf,
    /// The `.open` file of the piece being recorded: its first sample, and the samples written.
    mirror: Option<(u64, File, usize)>,
}

impl Recorder {
    fn run(mut self, mut capture: Box<dyn Capture>) {
        let mut cutter = Cutter::default();
        // 100 ms, as a dictation reads it.
        let mut buf = vec![0; SAMPLE_RATE as usize / 10];
        loop {
            let n = match capture.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    eprintln!("vocaline: the {} track stopped: {e}", self.track.name());
                    break;
                }
            };
            // Heard after the pause or the stop: dropped.
            if !self.run.load(Ordering::SeqCst) {
                break;
            }
            let chunk = &mut buf[..n];
            if self.track == Track::Mic && self.dictating() {
                chunk.fill(0);
            }
            for piece in cutter.push(chunk) {
                self.keep(piece);
            }
            self.mirror(&cutter);
        }
        drop(capture);
        if let Some(piece) = cutter.finish() {
            self.keep(piece);
        }
        self.drop_mirror();
        let shared = &self.meetings.shared;
        let mut going = shared.going.lock().unwrap();
        if let Some(g) = going.as_mut() {
            g.recording -= 1;
            g.open[self.track.index()] = 0;
        }
        shared.changed.notify_all();
    }

    /// What a dictation hears is not the meeting's.
    fn dictating(&self) -> bool {
        matches!(
            *self.meetings.shared.dictation.lock().unwrap(),
            State::Loading | State::Listening
        )
    }

    fn path(&self, start: u64, extension: &str) -> PathBuf {
        self.folder
            .join(format!("{}.{extension}", self.origin + ms(start)))
    }

    /// Puts a closed piece on the disk, and in the queue.
    fn keep(&mut self, piece: cut::Piece) {
        let path = self.path(piece.start, "pcm");
        if let Err(e) = write_synced(&path, &pcm_bytes(&piece.samples)) {
            eprintln!(
                "vocaline: a piece of the meeting could not be kept, it is lost: {}: {e}",
                path.display()
            );
            return;
        }
        if self
            .mirror
            .as_ref()
            .is_some_and(|(start, ..)| *start == piece.start)
        {
            self.drop_mirror();
        }
        let shared = &self.meetings.shared;
        let mut going = shared.going.lock().unwrap();
        if let Some(g) = going.as_mut() {
            g.waiting.push_back(Waiting {
                track: self.track,
                start: self.origin + ms(piece.start),
                samples: piece.samples.len(),
                path,
            });
        }
        shared.changed.notify_all();
    }

    /// Keeps the `.open` file in step with the open piece.
    fn mirror(&mut self, cutter: &Cutter) {
        let open = cutter.open();
        if self.mirror.as_ref().map(|(start, ..)| *start) != open.map(|(start, _)| start) {
            self.drop_mirror();
        }
        let held = open.map_or(0, |(_, samples)| samples.len() as u64);
        if let Some(g) = self.meetings.shared.going.lock().unwrap().as_mut() {
            g.open[self.track.index()] = held;
        }
        let Some((start, samples)) = open else {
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
