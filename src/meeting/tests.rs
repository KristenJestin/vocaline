use super::*;
use crate::daemon::{self, Command};
use crate::engine::{Engine, EngineEvent, EngineInput, Sink};
use crate::meeting_store::{Page, Turn, Window};
use crate::output::Paste;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicI64, AtomicUsize};
use std::sync::mpsc;
use std::time::Instant;

// How long a test waits for something that must arrive; only a failing test waits all of it.
const WAIT: Duration = Duration::from_secs(30);

/// 2026-12-31 14:00 UTC.
const T0: i64 = 1_798_725_600_000;

const WORDS: [&str; 12] = [
    "", "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
    "juliett", "kilo",
];

const S: usize = SAMPLE_RATE as usize;

/// A word as the fake engine hears it: 0.3 s of a tone whose loudness says which word, then a
/// breath.
fn word(name: &str) -> Vec<i16> {
    let k = WORDS.iter().position(|w| *w == name).expect("a known word") as i16;
    let mut samples: Vec<i16> = (0..S * 3 / 10)
        .map(|i| if i % 2 == 0 { 1000 * k } else { -1000 * k })
        .collect();
    samples.extend(quiet(0.05));
    samples
}

fn quiet(seconds: f64) -> Vec<i16> {
    vec![0; (seconds * S as f64) as usize]
}

fn sentence(words: &str) -> Vec<i16> {
    words.split_whitespace().flat_map(word).collect()
}

/// A track a test speaks into: silence unless told otherwise, like a microphone in a quiet room.
#[derive(Default)]
struct Source {
    fail: bool,
    feed: Mutex<Option<mpsc::Sender<Vec<i16>>>>,
    opened: AtomicUsize,
    open_now: Arc<AtomicUsize>,
    pushed: AtomicUsize,
    /// The chunks pushed that the meeting has read and dealt with.
    processed: Arc<AtomicUsize>,
}

struct SourceCapture {
    feed: mpsc::Receiver<Vec<i16>>,
    open_now: Arc<AtomicUsize>,
    processed: Arc<AtomicUsize>,
    /// The last read gave a chunk pushed by the test.
    gave: bool,
}

impl Microphone for Source {
    fn open(&self) -> io::Result<Box<dyn Capture>> {
        if self.fail {
            return Err(io::Error::other("no such device"));
        }
        let (send, feed) = mpsc::channel();
        *self.feed.lock().unwrap() = Some(send);
        self.opened.fetch_add(1, Ordering::SeqCst);
        self.open_now.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(SourceCapture {
            feed,
            open_now: Arc::clone(&self.open_now),
            processed: Arc::clone(&self.processed),
            gave: false,
        }))
    }
}

impl Source {
    /// Says `samples` into the capture open now, and waits until the meeting has dealt with
    /// them.
    fn say(&self, samples: &[i16]) {
        let feed = self
            .feed
            .lock()
            .unwrap()
            .clone()
            .expect("a capture is open");
        let mut sent = 0;
        for chunk in samples.chunks(S / 10) {
            if feed.send(chunk.to_vec()).is_ok() {
                sent += 1;
            }
        }
        let wanted = self.pushed.fetch_add(sent, Ordering::SeqCst) + sent;
        wait_until("the meeting to read what was said", || {
            self.processed.load(Ordering::SeqCst) >= wanted
        });
    }
}

impl Capture for SourceCapture {
    fn read(&mut self, buf: &mut [i16]) -> io::Result<usize> {
        // Asked for more: the chunk given last has been dealt with.
        if std::mem::take(&mut self.gave) {
            self.processed.fetch_add(1, Ordering::SeqCst);
        }
        match self.feed.recv_timeout(Duration::from_millis(10)) {
            Ok(chunk) => {
                buf[..chunk.len()].copy_from_slice(&chunk);
                self.gave = true;
                Ok(chunk.len())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                buf.fill(0);
                Ok(buf.len())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(0),
        }
    }
}

impl Drop for SourceCapture {
    fn drop(&mut self) {
        if self.gave {
            self.processed.fetch_add(1, Ordering::SeqCst);
        }
        self.open_now.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Holds the fake engine back until a test lets it go.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn closed() -> Arc<Gate> {
        Arc::new(Gate::default())
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn pass(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.changed.wait(open).unwrap();
        }
    }
}

/// An engine that hears the words of `word`, one per run of the same loudness.
#[derive(Default)]
struct FakeEngine {
    missing: bool,
    gate: Option<Arc<Gate>>,
    started: AtomicUsize,
    loaded: Arc<AtomicUsize>,
    /// The pieces it was given, by length.
    pieces: Arc<Mutex<Vec<usize>>>,
}

struct FakeServer {
    gate: Option<Arc<Gate>>,
    loaded: Arc<AtomicUsize>,
    pieces: Arc<Mutex<Vec<usize>>>,
}

impl Transcriber for FakeEngine {
    fn check(&self) -> Result<(), String> {
        if self.missing {
            return Err("the model file is missing".into());
        }
        Ok(())
    }

    fn start(&self) -> io::Result<Box<dyn Server>> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.loaded.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeServer {
            gate: self.gate.clone(),
            loaded: Arc::clone(&self.loaded),
            pieces: Arc::clone(&self.pieces),
        }))
    }
}

impl Server for FakeServer {
    fn transcribe(&mut self, pcm: &[i16]) -> io::Result<String> {
        if let Some(gate) = &self.gate {
            gate.pass();
        }
        self.pieces.lock().unwrap().push(pcm.len());
        let mut words = Vec::new();
        let mut last = 0;
        for frame in pcm.chunks(S / 100) {
            let loudest = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            let k = ((loudest + 500) / 1000) as usize;
            if k != 0 && k != last {
                words.push(WORDS[k]);
            }
            last = k;
        }
        Ok(words.join(" "))
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.loaded.fetch_sub(1, Ordering::SeqCst);
    }
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn folder(name: &str) -> PathBuf {
    let folder =
        std::env::temp_dir().join(format!("vocaline-meeting-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

/// A meeting desk with fake tracks and a fake engine, and a dictation that never runs.
struct Desk {
    meetings: Meetings,
    mic: Arc<Source>,
    computer: Arc<Source>,
    engine: Arc<FakeEngine>,
    clock: Arc<AtomicI64>,
    places: PathBuf,
}

fn desk(name: &str, mic: Source, computer: Source, engine: FakeEngine) -> Desk {
    desk_with(
        name,
        mic,
        computer,
        engine,
        Arc::new(Mutex::new(State::Idle)),
        "",
    )
}

fn desk_with(
    name: &str,
    mic: Source,
    computer: Source,
    engine: FakeEngine,
    dictation: Arc<Mutex<State>>,
    vocabulary: &str,
) -> Desk {
    let places = folder(name);
    std::fs::create_dir_all(&places).unwrap();
    std::fs::write(places.join("vocabulary.txt"), vocabulary).unwrap();
    let (mic, computer, engine) = (Arc::new(mic), Arc::new(computer), Arc::new(engine));
    let clock = Arc::new(AtomicI64::new(T0));
    let now = Arc::clone(&clock);
    let meetings = Meetings::new(
        Ports {
            mic: mic.clone(),
            computer: computer.clone(),
            transcriber: engine.clone(),
            clock: Arc::new(move || now.load(Ordering::SeqCst)),
        },
        Places {
            store: places.join("meetings.db"),
            sound: places.join("meetings"),
            vocabulary: places.join("vocabulary.txt"),
        },
        Fillers::new(&["euh".to_string()]),
        dictation,
    );
    Desk {
        meetings,
        mic,
        computer,
        engine,
        clock,
        places,
    }
}

impl Desk {
    fn store(&self) -> Store {
        Store::open(&self.places.join("meetings.db")).unwrap()
    }

    fn turns(&self, id: i64) -> Vec<Turn> {
        let Page { turns, .. } = self.store().turns(id, &Window::default(), 1_000).unwrap();
        turns
    }

    /// Stops the meeting and waits until it is all written.
    fn finish(&self) -> i64 {
        let id = self.meetings.stop().unwrap().meeting;
        self.wait_done(id);
        id
    }

    fn wait_done(&self, id: i64) {
        wait_until("the meeting to be over", || {
            self.store()
                .meeting(id)
                .unwrap()
                .is_some_and(|m| !m.status.is_going())
        });
        // The store says it first: the folder of the sound goes just after, under the same lock.
        wait_until("the meeting to be let go", || {
            self.meetings.status().unwrap().is_none()
        });
    }

    fn sound(&self, id: i64) -> PathBuf {
        self.places.join("meetings").join(id.to_string())
    }
}

/// The words of the speech turns, one string per turn, with the number of their voice.
fn said(turns: &[Turn]) -> Vec<(Option<i64>, String)> {
    turns
        .iter()
        .filter(|t| t.kind == Kind::Speech)
        .map(|t| (t.voice, t.text.clone()))
        .collect()
}

fn sorted(mut said: Vec<(Option<i64>, String)>) -> Vec<(Option<i64>, String)> {
    said.sort();
    said
}

#[test]
fn a_long_talk_with_pauses_on_both_tracks_is_written_once_each_on_its_track() {
    let desk = desk(
        "long",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    // A minute of talk on both tracks at once, with pauses; the second one speaks for 16 s at a
    // time, which is cut where it breathes.
    let mut mine = Vec::new();
    let mut theirs = Vec::new();
    for _ in 0..3 {
        mine.extend(sentence("alpha bravo charlie"));
        mine.extend(quiet(1.5));
        mine.extend(sentence("delta echo"));
        mine.extend(quiet(2.0));
        for _ in 0..4 {
            theirs.extend(sentence(
                "foxtrot golf hotel india juliett kilo golf hotel india",
            ));
            theirs.extend(quiet(0.3));
        }
        theirs.extend(quiet(1.5));
    }
    let (mic, computer) = (Arc::clone(&desk.mic), Arc::clone(&desk.computer));
    let saying = thread::spawn(move || mic.say(&mine));
    computer.say(&theirs);
    saying.join().unwrap();
    desk.finish();

    let turns = desk.turns(id);
    let mic_said: Vec<String> = said(&turns)
        .into_iter()
        .filter(|(voice, _)| *voice == Some(0))
        .map(|(_, text)| text)
        .collect();
    let computer_said: Vec<String> = said(&turns)
        .into_iter()
        .filter(|(voice, _)| *voice == Some(1))
        .map(|(_, text)| text)
        .collect();
    assert_eq!(
        sorted(mic_said.iter().map(|t| (None, t.clone())).collect()),
        sorted(
            ["alpha bravo charlie", "delta echo"]
                .repeat(3)
                .iter()
                .map(|t| (None, t.to_string()))
                .collect()
        )
    );
    let heard = computer_said.join(" ");
    assert_eq!(
        heard,
        "foxtrot golf hotel india juliett kilo golf hotel india "
            .repeat(12)
            .trim()
    );
    assert!(
        desk.engine
            .pieces
            .lock()
            .unwrap()
            .iter()
            .all(|n| *n <= 12 * S)
    );
    assert!(
        computer_said.len() > 3,
        "the long talk is cut: {computer_said:?}"
    );
    // Every turn has the time of its speech, and none overlaps another of its track.
    for voice in [0, 1] {
        let mut times: Vec<(i64, i64)> = turns
            .iter()
            .filter(|t| t.voice == Some(voice))
            .map(|t| (t.started_at, t.ended_at))
            .collect();
        times.sort();
        assert!(times.windows(2).all(|w| w[0].1 <= w[1].0), "{times:?}");
        assert!(times.iter().all(|(start, end)| *start >= T0 && start < end));
    }
}

/// A dictation engine that hears one phrase per dictation, said when its audio ends.
struct Dictation;

struct DictationInput(Arc<Sink>);

impl Engine for Dictation {
    fn open(&self, sink: Sink) -> io::Result<Box<dyn EngineInput>> {
        sink(EngineEvent::Ready);
        Ok(Box::new(DictationInput(Arc::new(sink))))
    }
}

impl EngineInput for DictationInput {
    fn write(&mut self, _: &[i16]) -> io::Result<()> {
        Ok(())
    }

    fn finish(self: Box<Self>) {
        (self.0)(EngineEvent::Final {
            utterance: 1,
            text: "Dictated text.".into(),
        });
        (self.0)(EngineEvent::Ended(Ok(())));
    }
}

/// The microphone of the dictation: a tone, every 5 ms, until it is closed.
struct DictationMic;

struct Tone;

impl Microphone for DictationMic {
    fn open(&self) -> io::Result<Box<dyn Capture>> {
        Ok(Box::new(Tone))
    }
}

impl Capture for Tone {
    fn read(&mut self, buf: &mut [i16]) -> io::Result<usize> {
        thread::sleep(Duration::from_millis(5));
        buf.fill(4_000);
        Ok(buf.len())
    }
}

#[derive(Clone, Default)]
struct Pasted(Arc<Mutex<Vec<String>>>);

impl Paste for Pasted {
    fn begin(&self) -> Option<String> {
        None
    }

    fn phrase(&self, text: String) {
        self.0.lock().unwrap().push(text);
    }

    fn enter(&self) {}
}

fn dictation_daemon(paste: Option<Pasted>) -> daemon::Handle {
    daemon::spawn(
        Arc::new(DictationMic),
        Arc::new(Dictation),
        paste.map(|p| Box::new(p) as Box<dyn Paste>),
        Duration::from_millis(250),
        Arc::new(Instant::now),
        PathBuf::from("/nonexistent/vocaline/vocabulary.txt"),
        Vec::new(),
    )
}

#[test]
fn a_meeting_goes_on_when_the_program_that_started_it_is_killed() {
    let desk = desk(
        "killed",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let socket = desk.places.join("vocaline.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let handle = dictation_daemon(None).with_meetings(desk.meetings.clone());
    thread::spawn(move || daemon::serve(listener, handle));
    // The command hands the order over, and is gone before it reads the answer.
    let mut client = UnixStream::connect(&socket).unwrap();
    writeln!(
        client,
        r#"meeting start {{"title":"Planning","room":false}}"#
    )
    .unwrap();
    drop(client);
    wait_until("the meeting to start", || {
        desk.meetings.status().unwrap().is_some()
    });
    desk.mic.say(&sentence("alpha bravo"));
    desk.mic.say(&quiet(1.0));
    let id = desk.finish();
    assert_eq!(said(&desk.turns(id)), [(Some(0), "alpha bravo".into())]);
}

#[test]
fn a_decoder_slower_than_the_speech_falls_behind_says_it_and_ends_after_stop_with_nothing_lost() {
    let gate = Gate::closed();
    let desk = desk(
        "slow",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    for _ in 0..5 {
        desk.mic.say(&sentence("alpha bravo charlie delta"));
        desk.mic.say(&quiet(1.0));
    }
    let behind = desk.meetings.status().unwrap().unwrap().behind_s;
    // Five pieces of 1.75 s wait (1.35 s of words and 0.2 s on each side), none is written.
    assert_eq!(behind, 9, "behind");
    let stopped = desk.meetings.stop().unwrap();
    assert_eq!(stopped.status, "finishing");
    assert_eq!(stopped.behind_s, 9);
    assert_eq!(stopped.last, 0);
    gate.open();
    desk.wait_done(id);
    assert_eq!(
        said(&desk.turns(id)),
        vec![(Some(0), "alpha bravo charlie delta".to_string()); 5]
    );
    assert_eq!(desk.meetings.status(), Ok(None));
}

#[test]
fn stop_wait_answers_after_the_last_turn_is_in_the_store() {
    let gate = Gate::closed();
    let desk = desk(
        "wait",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha bravo"));
    desk.mic.say(&quiet(1.0));
    desk.meetings.stop().unwrap();
    let store = desk.places.join("meetings.db");
    let waiting = thread::spawn(move || {
        crate::meeting_cli::wait_written(&store, id, Duration::from_millis(5))
    });
    thread::sleep(Duration::from_millis(100));
    assert!(!waiting.is_finished(), "it answered before the last turn");
    gate.open();
    let done = waiting.join().unwrap().unwrap();
    assert_eq!((done.status.as_str(), done.last), ("done", 1));
    assert_eq!(said(&desk.turns(id)), [(Some(0), "alpha bravo".into())]);
}

#[test]
fn a_dictation_during_a_meeting_is_pasted_and_not_in_the_meeting() {
    let pasted = Pasted::default();
    let dictation = dictation_daemon(Some(pasted.clone()));
    let desk = desk_with(
        "dictation",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        dictation.state(),
        "",
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha bravo"));
    dictation.command(Command::Start).unwrap();
    // What the user dictates is heard by the meeting's microphone too.
    desk.mic.say(&sentence("charlie delta echo"));
    desk.mic.say(&quiet(1.0));
    // Nothing is decoded while the dictation runs.
    assert_eq!(desk.engine.started.load(Ordering::SeqCst), 0);
    dictation.command(Command::Stop).unwrap();
    wait_until("the dictation to end", || {
        dictation.command(Command::Status) == Ok(State::Idle)
    });
    desk.mic.say(&sentence("foxtrot"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    assert_eq!(*pasted.0.lock().unwrap(), ["Dictated text."]);
    assert_eq!(
        said(&desk.turns(id)),
        [(Some(0), "alpha bravo".into()), (Some(0), "foxtrot".into())]
    );
}

#[test]
fn paused_and_resumed_nothing_is_heard_in_between_and_the_pause_is_its_turn() {
    let desk = desk(
        "pause",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.clock.store(T0 + 60_000, Ordering::SeqCst);
    assert_eq!(desk.meetings.pause().unwrap().status, "paused");
    wait_until("the tracks to close", || {
        desk.mic.open_now.load(Ordering::SeqCst) == 0
            && desk.computer.open_now.load(Ordering::SeqCst) == 0
    });
    desk.clock.store(T0 + 180_000, Ordering::SeqCst);
    assert_eq!(desk.meetings.resume().unwrap().status, "recording");
    assert_eq!(desk.mic.opened.load(Ordering::SeqCst), 2);
    desk.mic.say(&sentence("bravo"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    let pause: Vec<_> = turns.iter().filter(|t| t.kind == Kind::Pause).collect();
    assert_eq!(pause.len(), 1);
    assert_eq!(
        (pause[0].started_at, pause[0].ended_at),
        (T0 + 60_000, T0 + 180_000)
    );
    assert_eq!(
        said(&turns),
        [(Some(0), "alpha".into()), (Some(0), "bravo".into())]
    );
    let bravo = turns.iter().find(|t| t.text == "bravo").unwrap();
    assert!(bravo.started_at >= T0 + 180_000);
}

#[test]
fn the_sound_is_erased_as_it_is_written() {
    let gate = Gate::closed();
    let desk = desk(
        "erased",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    let pieces = |desk: &Desk| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(desk.sound(id).join("mic"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    desk.mic.say(&sentence("alpha"));
    // Being said: on the disk as it comes.
    let open = pieces(&desk);
    assert_eq!(open.len(), 1);
    assert!(open[0].ends_with(".open"), "{open:?}");
    desk.mic.say(&quiet(1.0));
    let closed = pieces(&desk);
    assert_eq!(closed.len(), 1);
    assert!(closed[0].ends_with(".pcm"), "{closed:?}");
    // Private to its owner.
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&desk.sound(id)), 0o700);
    assert_eq!(mode(&desk.sound(id).join("mic").join(&closed[0])), 0o600);
    gate.open();
    wait_until("the piece to be written", || desk.turns(id).len() == 1);
    wait_until("its sound to be erased", || pieces(&desk).is_empty());
    desk.finish();
    assert!(!desk.sound(id).exists(), "nothing of the sound is left");
}

#[test]
fn with_room_nobody_is_me() {
    let desk = desk(
        "room",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", true).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.computer.say(&sentence("bravo"));
    desk.computer.say(&quiet(1.0));
    desk.finish();
    assert_eq!(
        sorted(said(&desk.turns(id))),
        [(None, "alpha".into()), (Some(1), "bravo".into())]
    );
    let voices = desk.store().voices(id).unwrap();
    assert!(voices.iter().all(|v| v.number != 0), "{voices:?}");
}

#[test]
fn a_second_start_is_refused_with_the_number_of_the_first() {
    let desk = desk(
        "second",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    assert_eq!(
        desk.meetings.start("again", false),
        Err(format!("meeting {id} is going on"))
    );
    desk.finish();
}

#[test]
fn a_microphone_that_does_not_open_makes_no_meeting() {
    for (mic, computer, what) in [
        (true, false, "microphone"),
        (false, true, "sound of the computer"),
    ] {
        let desk = desk(
            &format!("no-{}", what.len()),
            Source {
                fail: mic,
                ..Source::default()
            },
            Source {
                fail: computer,
                ..Source::default()
            },
            FakeEngine::default(),
        );
        let error = desk.meetings.start("", false).unwrap_err();
        assert!(error.contains(what), "{error}");
        assert_eq!(desk.store().latest().unwrap(), None);
        assert_eq!(desk.meetings.status(), Ok(None));
        assert_eq!(
            desk.mic.open_now.load(Ordering::SeqCst)
                + desk.computer.open_now.load(Ordering::SeqCst),
            0
        );
    }
}

#[test]
fn a_missing_model_makes_no_meeting() {
    let desk = desk(
        "model",
        Source::default(),
        Source::default(),
        FakeEngine {
            missing: true,
            ..FakeEngine::default()
        },
    );
    assert!(desk.meetings.start("", false).is_err());
    assert_eq!(desk.store().latest().unwrap(), None);
}

#[test]
fn the_json_of_start_stop_and_status_with_and_without_a_meeting() {
    let desk = desk(
        "json",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    assert_eq!(desk.meetings.answer("status"), r#"{"meeting":null}"#);
    let start = desk
        .meetings
        .answer(r#"start {"title":"Planning","room":false}"#);
    let started = iso(T0);
    assert_eq!(
        start,
        format!(
            r#"{{"meeting":1,"title":"Planning","status":"recording","started_at":"{started}","ended_at":null,"last":0,"behind_s":0}}"#
        )
    );
    assert!(started.ends_with(":00"), "{started}");
    assert_eq!(desk.meetings.answer("status"), start);
    desk.clock.store(T0 + 60_000, Ordering::SeqCst);
    assert_eq!(
        desk.meetings.answer("stop"),
        start.replace("recording", "finishing")
    );
    desk.wait_done(1);
    assert_eq!(desk.meetings.answer("status"), r#"{"meeting":null}"#);
    assert_eq!(
        serde_json::to_string(
            &crate::meeting_cli::wait_written(
                &desk.places.join("meetings.db"),
                1,
                Duration::from_millis(5)
            )
            .unwrap()
        )
        .unwrap(),
        start.replace("recording", "done").replace(
            "\"ended_at\":null",
            &format!("\"ended_at\":\"{}\"", iso(T0 + 60_000))
        )
    );
    // No title is null, and an error is one sentence.
    assert_eq!(
        desk.meetings.answer("start"),
        format!(
            r#"{{"meeting":2,"title":null,"status":"recording","started_at":"{}","ended_at":null,"last":0,"behind_s":0}}"#,
            iso(T0 + 60_000)
        )
    );
    assert_eq!(
        desk.meetings.answer("start"),
        r#"{"error":"meeting 2 is going on"}"#
    );
    desk.finish();
    assert_eq!(
        desk.meetings.answer("stop"),
        r#"{"error":"no meeting is going on"}"#
    );
}

#[test]
fn the_text_of_a_piece_goes_through_the_vocabulary_and_the_fillers() {
    let desk = desk_with(
        "vocabulary",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        Arc::new(Mutex::new(State::Idle)),
        "bravo -> Bravissimo\ncharlie -> euh\n",
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha bravo charlie"));
    desk.mic.say(&quiet(1.0));
    // A piece with no word left is not a turn.
    desk.mic.say(&sentence("charlie"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    assert_eq!(
        said(&desk.turns(id)),
        [(Some(0), "alpha Bravissimo".into())]
    );
}

#[test]
fn the_engine_is_loaded_once_for_the_meeting_and_unloaded_with_it() {
    let desk = desk(
        "engine",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    desk.meetings.start("", false).unwrap();
    for _ in 0..3 {
        desk.mic.say(&sentence("alpha"));
        desk.mic.say(&quiet(1.0));
    }
    desk.finish();
    assert_eq!(desk.engine.started.load(Ordering::SeqCst), 1);
    assert_eq!(desk.engine.loaded.load(Ordering::SeqCst), 0);
}
