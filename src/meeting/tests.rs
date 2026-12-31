use super::server::Word;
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
    /// The device is not there: it does not open.
    gone: AtomicBool,
    /// Nothing is heard but what is said: no silence between.
    held: Arc<AtomicBool>,
    /// How many times it was asked to open, whether it did or not.
    tried: AtomicUsize,
    feed: Mutex<Option<mpsc::Sender<Vec<i16>>>>,
    opened: AtomicUsize,
    open_now: Arc<AtomicUsize>,
    pushed: AtomicUsize,
    /// The chunks pushed that the meeting has read and dealt with.
    processed: Arc<AtomicUsize>,
}

struct SourceCapture {
    feed: mpsc::Receiver<Vec<i16>>,
    held: Arc<AtomicBool>,
    open_now: Arc<AtomicUsize>,
    processed: Arc<AtomicUsize>,
    /// The last read gave a chunk pushed by the test.
    gave: bool,
}

impl Microphone for Source {
    fn open(&self) -> io::Result<Box<dyn Capture>> {
        self.tried.fetch_add(1, Ordering::SeqCst);
        if self.fail || self.gone.load(Ordering::SeqCst) {
            return Err(io::Error::other("no such device"));
        }
        let (send, feed) = mpsc::channel();
        *self.feed.lock().unwrap() = Some(send);
        self.opened.fetch_add(1, Ordering::SeqCst);
        self.open_now.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(SourceCapture {
            feed,
            held: Arc::clone(&self.held),
            open_now: Arc::clone(&self.open_now),
            processed: Arc::clone(&self.processed),
            gave: false,
        }))
    }
}

impl Source {
    /// The device goes, or is replaced: the capture open now ends.
    fn unplug(&self) {
        self.feed.lock().unwrap().take();
    }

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
        loop {
            return match self.feed.recv_timeout(Duration::from_millis(10)) {
                Ok(chunk) => {
                    buf[..chunk.len()].copy_from_slice(&chunk);
                    self.gave = true;
                    Ok(chunk.len())
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.held.load(Ordering::SeqCst) => {
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    buf.fill(0);
                    Ok(buf.len())
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(0),
            };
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
    /// Never answers: every piece times out.
    hang: bool,
    /// Dies on every piece that holds this word.
    dies_on: Option<&'static str>,
    /// A server answers nothing once it has answered this many pieces.
    tired_after: Option<usize>,
    /// Does not start, until a test sets it back.
    no_start: AtomicBool,
    started: AtomicUsize,
    loaded: Arc<AtomicUsize>,
    /// The pieces it was given, by length.
    pieces: Arc<Mutex<Vec<usize>>>,
}

struct FakeServer {
    gate: Option<Arc<Gate>>,
    hang: bool,
    dies_on: Option<&'static str>,
    tired_after: Option<usize>,
    answered: usize,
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
        if self.no_start.load(Ordering::SeqCst) {
            return Err(io::Error::other("the model cannot be loaded"));
        }
        self.loaded.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeServer {
            gate: self.gate.clone(),
            hang: self.hang,
            dies_on: self.dies_on,
            tired_after: self.tired_after,
            answered: 0,
            loaded: Arc::clone(&self.loaded),
            pieces: Arc::clone(&self.pieces),
        }))
    }
}

impl Server for FakeServer {
    fn transcribe(&mut self, pcm: &[i16]) -> io::Result<Heard> {
        if let Some(gate) = &self.gate {
            gate.pass();
        }
        self.pieces.lock().unwrap().push(pcm.len());
        if self.hang {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer"));
        }
        let heard = hear(pcm);
        if self.dies_on.is_some_and(|word| heard.text.contains(word)) {
            return Err(io::Error::new(io::ErrorKind::ConnectionReset, "died"));
        }
        self.answered += 1;
        if self.tired_after.is_some_and(|n| self.answered > n) {
            return Ok(Heard::default());
        }
        Ok(heard)
    }
}

/// The word a frame of 10 ms says, by its loudness; 0 is none.
fn loudness(frame: &[i16]) -> usize {
    let loudest = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    ((loudest + 500) / 1000) as usize
}

/// The words of `word` in a sound, one per run of the same loudness, with their times.
fn hear(pcm: &[i16]) -> Heard {
    let mut words: Vec<Word> = Vec::new();
    let mut last = 0;
    for (i, frame) in pcm.chunks(S / 100).enumerate() {
        let k = loudness(frame);
        let at = i as i64 * 10;
        if k != 0 && k == last {
            words.last_mut().expect("a word going on").end = at + 10;
        } else if k != 0 {
            words.push(Word {
                text: WORDS[k].into(),
                start: at,
                end: at + 10,
            });
        }
        last = k;
    }
    let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
    Heard {
        text: text.join(" "),
        words,
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.loaded.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Tells the voices apart by the word: each word is said by its voices (`said_by`), voice 0
/// when not given. Its rows come 1.07 s behind what it was given, as the model's do.
#[derive(Default)]
struct FakeVoices {
    said_by: Vec<(&'static str, Vec<(usize, f32)>)>,
    missing: bool,
    /// A session fails once it has been given this many pieces.
    fails_after: Option<usize>,
    started: AtomicUsize,
    /// The sessions alive.
    running: Arc<AtomicUsize>,
}

impl FakeVoices {
    fn saying(said_by: &[(&'static str, usize)]) -> FakeVoices {
        FakeVoices {
            said_by: said_by
                .iter()
                .map(|&(word, voice)| (word, vec![(voice, 0.9)]))
                .collect(),
            ..FakeVoices::default()
        }
    }
}

struct FakeVoicesSession {
    said_by: Vec<(&'static str, Vec<(usize, f32)>)>,
    fails_after: Option<usize>,
    pushes: usize,
    pushed: usize,
    rows: Vec<Vec<f32>>,
    given: usize,
    running: Arc<AtomicUsize>,
}

impl Diarizer for FakeVoices {
    fn check(&self) -> Result<(), String> {
        if self.missing {
            return Err("the voice model is missing: `vocaline setup` fetches it".into());
        }
        Ok(())
    }

    fn start(&self) -> io::Result<Box<dyn Session>> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.running.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeVoicesSession {
            said_by: self.said_by.clone(),
            fails_after: self.fails_after,
            pushes: 0,
            pushed: 0,
            rows: Vec::new(),
            given: 0,
            running: Arc::clone(&self.running),
        }))
    }
}

impl Session for FakeVoicesSession {
    fn push(&mut self, pcm: &[i16]) -> io::Result<Vec<Vec<f32>>> {
        self.pushes += 1;
        if self.fails_after.is_some_and(|n| self.pushes > n) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "died"));
        }
        for frame in pcm.chunks(S / 100) {
            let mut row = vec![0.0; 8];
            let k = loudness(frame);
            if k != 0 {
                let by = self.said_by.iter().find(|(word, _)| *word == WORDS[k]);
                for &(voice, p) in by.map_or(&vec![(0, 0.9)], |(_, by)| by) {
                    row[voice] = p;
                }
            }
            self.rows.push(row);
        }
        self.pushed += pcm.len();
        let ready = self.pushed.saturating_sub(17_040) / (S / 100);
        let given = self.rows[self.given..ready.max(self.given)].to_vec();
        self.given = ready.max(self.given);
        Ok(given)
    }
}

impl Drop for FakeVoicesSession {
    fn drop(&mut self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A canceller that takes out of the microphone exactly what the computer played.
struct Subtract;

impl Canceller for Subtract {
    fn start(&self) -> io::Result<Box<dyn Cancel>> {
        Ok(Box::new(Subtract))
    }
}

impl Cancel for Subtract {
    fn cancel(&mut self, near: &mut [i16], far: &[i16]) -> io::Result<()> {
        for (near, far) in near.iter_mut().zip(far) {
            *near = near.wrapping_sub(*far);
        }
        Ok(())
    }
}

/// A canceller that leaves the microphone as it is: a headset.
struct Untouched;

impl Canceller for Untouched {
    fn start(&self) -> io::Result<Box<dyn Cancel>> {
        Ok(Box::new(Untouched))
    }
}

impl Cancel for Untouched {
    fn cancel(&mut self, _: &mut [i16], _: &[i16]) -> io::Result<()> {
        Ok(())
    }
}

/// The clocks of a test: they move only when the test moves them.
struct FakeClock {
    wall: AtomicI64,
    since_boot: AtomicI64,
    boot: Mutex<String>,
}

impl Default for FakeClock {
    fn default() -> FakeClock {
        FakeClock {
            wall: AtomicI64::new(T0),
            since_boot: AtomicI64::new(3_600_000),
            boot: Mutex::new("first boot".into()),
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> i64 {
        self.wall.load(Ordering::SeqCst)
    }

    fn since_boot(&self) -> i64 {
        self.since_boot.load(Ordering::SeqCst)
    }

    fn boot(&self) -> String {
        self.boot.lock().unwrap().clone()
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
    voices: Arc<FakeVoices>,
    clock: Arc<FakeClock>,
    places: PathBuf,
    /// What the meetings told, in order.
    told: Arc<Mutex<Vec<Event>>>,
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

/// A desk that keeps the whole sound of its meetings.
fn desk_keeping(name: &str) -> Desk {
    let places = folder(name);
    std::fs::create_dir_all(&places).unwrap();
    std::fs::write(places.join("vocabulary.txt"), "").unwrap();
    desk_in(
        places,
        Arc::new(FakeClock::default()),
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        Arc::new(Mutex::new(State::Idle)),
        true,
        FakeVoices::default(),
        Arc::new(Untouched),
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
    desk_in(
        places,
        Arc::new(FakeClock::default()),
        mic,
        computer,
        engine,
        dictation,
        false,
        FakeVoices::default(),
        Arc::new(Untouched),
    )
}

#[allow(clippy::too_many_arguments)]
fn desk_in(
    places: PathBuf,
    clock: Arc<FakeClock>,
    mic: Source,
    computer: Source,
    engine: FakeEngine,
    dictation: Arc<Mutex<State>>,
    keep_audio: bool,
    voices: FakeVoices,
    echo: Arc<dyn Canceller>,
) -> Desk {
    let (mic, computer, engine) = (Arc::new(mic), Arc::new(computer), Arc::new(engine));
    let voices = Arc::new(voices);
    let meetings = Meetings::new(
        Ports {
            mic: mic.clone(),
            computer: computer.clone(),
            transcriber: engine.clone(),
            voices: voices.clone(),
            echo,
            clock: clock.clone(),
        },
        Places {
            store: places.join("meetings.db"),
            sound: places.join("meetings"),
            vocabulary: places.join("vocabulary.txt"),
            kept_audio: keep_audio.then(|| places.join("meeting-audio")),
        },
        Fillers::new(&["euh".to_string()]),
        dictation,
    );
    let told = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&told);
    meetings.tell_to(move |event| sink.lock().unwrap().push(event));
    Desk {
        meetings,
        mic,
        computer,
        engine,
        voices,
        clock,
        places,
        told,
    }
}

impl Desk {
    /// The daemon is killed: nothing more is heard, decoded, written or erased.
    fn kill(&self) {
        self.meetings.kill();
    }

    /// The daemon started again on the same disk and clock, which takes up what it finds.
    fn again(&self, engine: FakeEngine) -> Desk {
        let desk = self.restarted(engine);
        desk.meetings.recover();
        desk
    }

    /// The daemon started again, before it has taken anything up.
    fn restarted(&self, engine: FakeEngine) -> Desk {
        desk_in(
            self.places.clone(),
            Arc::clone(&self.clock),
            Source::default(),
            Source::default(),
            engine,
            Arc::new(Mutex::new(State::Idle)),
            false,
            FakeVoices::default(),
            Arc::new(Untouched),
        )
    }

    /// Moves both clocks, as a sleep or a gap does.
    fn later(&self, ms: i64) {
        self.clock.wall.fetch_add(ms, Ordering::SeqCst);
        self.clock.since_boot.fetch_add(ms, Ordering::SeqCst);
    }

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

    /// The lines of the `meeting` events told so far.
    fn meeting_lines(&self) -> Vec<String> {
        let told = self.told.lock().unwrap();
        told.iter()
            .filter(|e| matches!(e, Event::Meeting { .. }))
            .map(Event::to_line)
            .collect()
    }

    /// The messages of the `error` events told so far.
    fn errors(&self) -> Vec<String> {
        let told = self.told.lock().unwrap();
        told.iter()
            .filter_map(|e| match e {
                Event::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn wait_meeting_lines(&self, count: usize) {
        wait_until(
            &format!("{count} meeting events, got {:?}", self.meeting_lines()),
            || self.meeting_lines().len() >= count,
        );
    }

    fn problems(&self) -> Vec<String> {
        self.meetings
            .status()
            .unwrap()
            .map(|report| report.problems)
            .unwrap_or_default()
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
            .all(|n| *n <= 11 * S)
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
    desk.clock.wall.store(T0 + 60_000, Ordering::SeqCst);
    assert_eq!(desk.meetings.pause().unwrap().status, "paused");
    wait_until("the tracks to close", || {
        desk.mic.open_now.load(Ordering::SeqCst) == 0
            && desk.computer.open_now.load(Ordering::SeqCst) == 0
    });
    desk.clock.wall.store(T0 + 180_000, Ordering::SeqCst);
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
fn stop_and_status_never_mix_what_a_meeting_was_with_what_it_became() {
    // Nothing was said: the meeting is over the moment it is stopped, while the answer is made.
    let desk = desk(
        "coherent",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    for _ in 0..20 {
        let id = desk.meetings.start("", false).unwrap().meeting;
        let watcher = {
            let meetings = desk.meetings.clone();
            thread::spawn(move || {
                let mut seen = Vec::new();
                while let Some(report) = meetings.status().unwrap() {
                    seen.push((report.status.to_string(), report.every));
                    // The daemon is asked now and then, not in a loop that keeps the lock.
                    thread::sleep(Duration::from_micros(200));
                }
                seen
            })
        };
        let stopped = desk.meetings.stop().unwrap();
        assert_eq!(stopped.status, "finishing");
        assert_eq!(stopped.every, Some(Every::Never));
        for (status, every) in watcher.join().unwrap() {
            assert_ne!(status, "done");
            assert_eq!(every, Some(Every::Never), "{status}");
        }
        desk.wait_done(id);
    }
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
            r#"{{"meeting":1,"title":"Planning","status":"recording","started_at":"{started}","ended_at":null,"last":0,"behind_s":0,"keeps_sound":false,"voices_off":null,"problems":[],"every":"never"}}"#
        )
    );
    assert!(started.ends_with(":00"), "{started}");
    assert_eq!(desk.meetings.answer("status"), start);
    desk.clock.wall.store(T0 + 60_000, Ordering::SeqCst);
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
        // A meeting that is over has no pace: it is only the store that tells it.
        start
            .replace("recording", "done")
            .replace(
                "\"ended_at\":null",
                &format!("\"ended_at\":\"{}\"", iso(T0 + 60_000))
            )
            .replace("\"every\":\"never\"", "\"every\":null")
    );
    // No title is null, and an error is one sentence.
    assert_eq!(
        desk.meetings.answer("start"),
        format!(
            r#"{{"meeting":2,"title":null,"status":"recording","started_at":"{}","ended_at":null,"last":0,"behind_s":0,"keeps_sound":false,"voices_off":null,"problems":[],"every":"never"}}"#,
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

// #75: a meeting survives a crash, a sleep, a power cut and a failing engine.

fn missed(turns: &[Turn]) -> Vec<&Turn> {
    turns.iter().filter(|t| t.kind == Kind::Missed).collect()
}

fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

impl Desk {
    fn wait_status(&self, status: &str) {
        wait_until(&format!("the meeting to be {status}"), || {
            self.meetings
                .status()
                .unwrap()
                .is_some_and(|r| r.status == status)
        });
    }

    fn the_turn(&self, id: i64, text: &str) -> Turn {
        self.turns(id)
            .into_iter()
            .find(|t| t.text == text)
            .unwrap_or_else(|| panic!("no turn {text:?}"))
    }
}

#[test]
fn the_daemon_killed_in_the_middle_takes_the_same_meeting_up_and_writes_what_was_left_once() {
    let gate = Gate::closed();
    let desk = desk(
        "killed-recording",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha bravo"));
    desk.mic.say(&quiet(1.0));
    desk.computer.say(&sentence("delta"));
    desk.computer.say(&quiet(1.0));
    // Being said when the daemon dies: only its `.open` file is on the disk.
    desk.mic.held.store(true, Ordering::SeqCst);
    desk.mic.say(&sentence("charlie"));
    desk.kill();
    gate.open();
    // The last write of the open piece was cut in the middle of a sample.
    let mic = desk.sound(id).join("mic");
    let open = files(&mic)
        .into_iter()
        .find(|f| f.ends_with(".open"))
        .expect("the open piece is on the disk");
    let mut file = File::options().append(true).open(mic.join(open)).unwrap();
    file.write_all(&[7]).unwrap();
    drop(file);

    desk.later(20_000);
    let again = desk.again(FakeEngine::default());
    again.wait_status("recording");
    assert_eq!(again.meetings.status().unwrap().unwrap().meeting, id);
    again.mic.say(&sentence("echo"));
    again.mic.say(&quiet(1.0));
    again.finish();

    let turns = again.turns(id);
    assert_eq!(
        sorted(said(&turns)),
        [
            (Some(0), "alpha bravo".into()),
            (Some(0), "charlie".into()),
            (Some(0), "echo".into()),
            (Some(1), "delta".into()),
        ]
    );
    let gap = missed(&turns);
    assert_eq!(gap.len(), 1, "{turns:?}");
    assert_eq!(gap[0].ended_at, T0 + 20_000);
    assert!(gap[0].started_at < gap[0].ended_at, "{gap:?}");
    assert!(gap[0].voice.is_none());
    let charlie = again.the_turn(id, "charlie");
    assert!(gap[0].started_at >= charlie.ended_at, "{gap:?} {charlie:?}");
    assert!(again.the_turn(id, "echo").started_at >= T0 + 20_000);
    assert_eq!(again.store().meetings().unwrap().len(), 1);
    assert!(!again.sound(id).exists(), "nothing of the sound is left");
}

#[test]
fn the_daemon_killed_while_paused_takes_the_meeting_up_paused() {
    let desk = desk(
        "killed-paused",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    wait_until("alpha to be written", || desk.turns(id).len() == 1);
    desk.clock.wall.store(T0 + 60_000, Ordering::SeqCst);
    desk.meetings.pause().unwrap();
    desk.kill();

    desk.later(30_000);
    let again = desk.again(FakeEngine::default());
    again.wait_status("paused");
    assert_eq!(again.mic.opened.load(Ordering::SeqCst), 0);
    again.clock.wall.store(T0 + 120_000, Ordering::SeqCst);
    assert_eq!(again.meetings.resume().unwrap().status, "recording");
    again.mic.say(&sentence("bravo"));
    again.mic.say(&quiet(1.0));
    again.finish();

    let turns = again.turns(id);
    assert_eq!(
        said(&turns),
        [(Some(0), "alpha".into()), (Some(0), "bravo".into())]
    );
    let pauses: Vec<_> = turns
        .iter()
        .filter(|t| t.kind == Kind::Pause)
        .map(|t| (t.started_at, t.ended_at))
        .collect();
    assert_eq!(pauses, [(T0 + 60_000, T0 + 120_000)]);
    // Nothing was to be heard while it was paused: nothing was missed.
    assert!(missed(&turns).is_empty(), "{turns:?}");
}

#[test]
fn the_daemon_killed_while_finishing_writes_what_was_left_and_ends_at_the_stop() {
    let gate = Gate::closed();
    let desk = desk(
        "killed-finishing",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.computer.say(&sentence("bravo"));
    desk.computer.say(&quiet(1.0));
    desk.clock.wall.store(T0 + 60_000, Ordering::SeqCst);
    desk.meetings.stop().unwrap();
    desk.kill();
    gate.open();

    desk.later(10_000);
    let again = desk.again(FakeEngine::default());
    again.wait_done(id);
    let meeting = again.store().meeting(id).unwrap().unwrap();
    assert_eq!(
        (meeting.status, meeting.ended_at),
        (Status::Done, Some(T0 + 60_000))
    );
    let turns = again.turns(id);
    assert_eq!(
        sorted(said(&turns)),
        [(Some(0), "alpha".into()), (Some(1), "bravo".into())]
    );
    assert!(missed(&turns).is_empty(), "{turns:?}");
    assert_eq!(again.meetings.status(), Ok(None));
}

#[test]
fn killed_while_a_piece_is_decoded_the_piece_is_written_once() {
    let gate = Gate::closed();
    let desk = desk(
        "killed-decoding",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    wait_until("the engine to be started for the piece", || {
        desk.engine.started.load(Ordering::SeqCst) == 1
    });
    // Killed while the engine decodes it: its answer comes to nobody.
    desk.kill();
    gate.open();
    let again = desk.again(FakeEngine::default());
    again.wait_status("recording");
    again.finish();
    assert_eq!(said(&again.turns(id)), [(Some(0), "alpha".into())]);
}

#[test]
fn killed_after_a_piece_is_written_and_before_it_is_erased_it_is_not_written_twice() {
    let desk = desk(
        "killed-written",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    wait_until("alpha to be written", || desk.turns(id).len() == 1);
    wait_until("its sound to be erased", || {
        files(&desk.sound(id).join("mic")).is_empty()
    });
    desk.kill();
    // As if the daemon had died between the turn and the erasing.
    let alpha = desk.the_turn(id, "alpha");
    std::fs::write(
        desk.sound(id)
            .join("mic")
            .join(format!("{}.pcm", alpha.started_at)),
        pcm_bytes(&sentence("alpha")),
    )
    .unwrap();
    let again = desk.again(FakeEngine::default());
    again.wait_status("recording");
    again.finish();
    assert_eq!(said(&again.turns(id)), [(Some(0), "alpha".into())]);
}

#[test]
fn started_again_after_more_than_five_minutes_the_meeting_is_cut_with_everything_recorded() {
    let desk = desk(
        "five-minutes",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Gate::closed()),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.mic.say(&sentence("bravo"));
    desk.kill();

    desk.later(6 * 60_000);
    let gate = Gate::closed();
    let again = desk.again(FakeEngine {
        gate: Some(Arc::clone(&gate)),
        ..FakeEngine::default()
    });
    again.wait_status("finishing");
    // What it recorded is written first: a new meeting is told why it waits.
    let refused = again.meetings.start("", false).unwrap_err();
    assert!(
        refused.contains(&format!("meeting {id} is finishing")),
        "{refused}"
    );
    assert_eq!(again.mic.opened.load(Ordering::SeqCst), 0);
    gate.open();
    again.wait_done(id);

    let meeting = again.store().meeting(id).unwrap().unwrap();
    assert_eq!(meeting.status, Status::Cut);
    let turns = again.turns(id);
    assert_eq!(
        said(&turns),
        [(Some(0), "alpha".into()), (Some(0), "bravo".into())]
    );
    let bravo = again.the_turn(id, "bravo");
    let ended = meeting.ended_at.unwrap();
    assert!(ended >= bravo.ended_at && ended < T0 + 60_000, "{ended}");
    assert!(missed(&turns).is_empty(), "{turns:?}");
    assert!(!again.sound(id).exists());
    assert!(again.meetings.start("", false).is_ok());
    again.finish();
}

#[test]
fn started_again_after_the_machine_restarted_the_meeting_is_cut_with_everything_recorded() {
    let desk = desk(
        "restarted",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Gate::closed()),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.computer.say(&sentence("alpha"));
    desk.computer.say(&quiet(1.0));
    desk.kill();

    *desk.clock.boot.lock().unwrap() = "second boot".into();
    desk.clock.wall.fetch_add(30_000, Ordering::SeqCst);
    desk.clock.since_boot.store(10_000, Ordering::SeqCst);
    let again = desk.again(FakeEngine::default());
    again.wait_done(id);
    let meeting = again.store().meeting(id).unwrap().unwrap();
    assert_eq!(meeting.status, Status::Cut);
    assert!(meeting.ended_at.unwrap() < T0 + 30_000);
    assert_eq!(said(&again.turns(id)), [(Some(1), "alpha".into())]);
    assert_eq!(again.mic.opened.load(Ordering::SeqCst), 0);
}

#[test]
fn a_sleep_is_one_missed_turn_as_long_as_it_then_the_meeting_goes_on() {
    let desk = desk(
        "sleep",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.later(60_000);
    desk.mic.say(&sentence("bravo"));
    desk.mic.say(&quiet(1.0));
    desk.computer.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    // The piece open when the machine slept is closed at its last sound.
    assert_eq!(
        said(&turns),
        [(Some(0), "alpha".into()), (Some(0), "bravo".into())]
    );
    let gap = missed(&turns);
    assert_eq!(gap.len(), 1, "both tracks slept, once: {turns:?}");
    let length = gap[0].ended_at - gap[0].started_at;
    assert!((59_000..=60_000).contains(&length), "{length}");
    let apart = desk.the_turn(id, "bravo").started_at - desk.the_turn(id, "alpha").ended_at;
    assert!(apart >= 59_000, "{apart}");
}

#[test]
fn a_hole_of_a_minute_in_one_track_does_not_shift_what_is_said_after_it() {
    let desk = desk(
        "hole",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    // The track gives nothing for a minute, then its sound again.
    desk.later(60_000);
    desk.mic.say(&sentence("bravo"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let alpha = desk.the_turn(id, "alpha");
    let bravo = desk.the_turn(id, "bravo");
    let apart = bravo.started_at - alpha.ended_at;
    assert!((59_000..90_000).contains(&apart), "{apart}");
}

#[test]
fn the_microphone_changed_the_recording_goes_on_with_the_new_one() {
    let desk = desk(
        "mic-changed",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.unplug();
    wait_until("the new microphone to be opened", || {
        desk.mic.opened.load(Ordering::SeqCst) == 2
    });
    desk.mic.say(&sentence("bravo"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    assert_eq!(
        said(&turns),
        [(Some(0), "alpha".into()), (Some(0), "bravo".into())]
    );
    assert!(missed(&turns).is_empty(), "{turns:?}");
}

#[test]
fn the_output_changed_the_recording_goes_on_with_the_new_one() {
    let desk = desk(
        "output-changed",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.computer.say(&sentence("alpha"));
    desk.computer.say(&quiet(1.0));
    desk.computer.unplug();
    wait_until("the new output to be opened", || {
        desk.computer.opened.load(Ordering::SeqCst) == 2
    });
    desk.computer.say(&sentence("bravo"));
    desk.computer.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    assert_eq!(
        said(&turns),
        [(Some(1), "alpha".into()), (Some(1), "bravo".into())]
    );
    assert!(missed(&turns).is_empty(), "{turns:?}");
}

#[test]
fn the_microphone_gone_and_back_what_was_not_heard_is_missed_and_the_other_track_goes_on() {
    let desk = desk(
        "mic-gone",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.mic.gone.store(true, Ordering::SeqCst);
    desk.mic.unplug();
    desk.computer.say(&sentence("bravo"));
    desk.computer.say(&quiet(1.0));
    desk.later(30_000);
    desk.mic.gone.store(false, Ordering::SeqCst);
    wait_until("the microphone to be opened again", || {
        desk.mic.opened.load(Ordering::SeqCst) == 2
    });
    desk.mic.say(&sentence("charlie"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    assert_eq!(
        sorted(said(&turns)),
        [
            (Some(0), "alpha".into()),
            (Some(0), "charlie".into()),
            (Some(1), "bravo".into()),
        ]
    );
    let gap = missed(&turns);
    assert_eq!(gap.len(), 1, "{turns:?}");
    let length = gap[0].ended_at - gap[0].started_at;
    assert!((29_000..=30_000).contains(&length), "{length}");
    let apart = desk.the_turn(id, "charlie").started_at - desk.the_turn(id, "alpha").ended_at;
    assert!(apart >= 29_000, "{apart}");
}

#[test]
fn a_short_piece_is_decoded_with_what_was_said_before_on_its_track_and_written_once() {
    let desk = desk(
        "short-piece",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    let long = ["alpha bravo"; 5].join(" ");
    desk.mic.say(&sentence(&long));
    desk.mic.say(&quiet(1.0));
    wait_until("the long piece is written", || desk.turns(id).len() == 1);
    desk.computer.say(&sentence("charlie"));
    desk.computer.say(&quiet(1.0));
    wait_until("the first of the computer is written", || {
        desk.turns(id).len() == 2
    });
    desk.mic.say(&sentence("delta"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    assert_eq!(
        said(&desk.turns(id)),
        [
            (Some(0), long),
            (Some(1), "charlie".into()),
            (Some(0), "delta".into())
        ]
    );
    // The long one as it is, the first of the computer in silence (nothing of the microphone),
    // the last with the long one before it.
    let pieces = desk.engine.pieces.lock().unwrap();
    let seconds: Vec<usize> = pieces.iter().map(|n| (n + S / 2) / S).collect();
    assert_eq!(seconds, [4, 3, 5]);
}

#[test]
fn an_engine_that_never_answers_makes_each_piece_a_missed_turn_and_the_meeting_goes_on() {
    let desk = desk(
        "hang",
        Source::default(),
        Source::default(),
        FakeEngine {
            hang: true,
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.mic.say(&sentence("bravo"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    let gap = missed(&turns);
    assert_eq!(gap.len(), 2, "{turns:?}");
    assert!(
        gap.iter()
            .all(|t| t.voice == Some(0) && t.ended_at > t.started_at)
    );
    // Each piece is tried again on a fresh engine before it is given up.
    assert_eq!(desk.engine.pieces.lock().unwrap().len(), 4);
    assert_eq!(desk.engine.started.load(Ordering::SeqCst), 4);
    assert_eq!(desk.engine.loaded.load(Ordering::SeqCst), 0);
}

#[test]
fn an_engine_that_dies_on_a_piece_misses_that_piece_only() {
    let desk = desk(
        "dies",
        Source::default(),
        Source::default(),
        FakeEngine {
            dies_on: Some("bravo"),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    for words in ["alpha", "bravo", "charlie"] {
        desk.mic.say(&sentence(words));
        desk.mic.say(&quiet(1.0));
    }
    desk.finish();
    let turns = desk.turns(id);
    assert_eq!(
        said(&turns),
        [(Some(0), "alpha".into()), (Some(0), "charlie".into())]
    );
    let gap = missed(&turns);
    assert_eq!(gap.len(), 1, "{turns:?}");
    assert!(gap[0].started_at > desk.the_turn(id, "alpha").ended_at);
    assert!(gap[0].ended_at < desk.the_turn(id, "charlie").started_at);
}

#[test]
fn an_engine_that_answers_nothing_for_a_long_piece_is_started_again_and_the_piece_written() {
    let desk = desk(
        "tired",
        Source::default(),
        Source::default(),
        FakeEngine {
            tired_after: Some(1),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    let long = "bravo charlie delta echo foxtrot golf hotel india juliett kilo";
    desk.mic.say(&sentence(long));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    assert_eq!(
        said(&desk.turns(id)),
        [(Some(0), "alpha".into()), (Some(0), long.into())]
    );
    assert_eq!(desk.engine.started.load(Ordering::SeqCst), 2);
}

#[test]
fn ten_minutes_of_music_do_not_start_the_engine_again_and_again() {
    let desk = desk(
        "music",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    // Loud enough to be cut into pieces, with no word in it.
    let mut music: Vec<i16> = Vec::new();
    while music.len() < 600 * S {
        music.extend((0..S).map(|i| if i % 2 == 0 { 300 } else { -300 }));
        music.extend(quiet(0.3));
    }
    desk.computer.say(&music);
    desk.computer.say(&quiet(1.0));
    desk.finish();
    let pieces = desk.engine.pieces.lock().unwrap().len();
    assert!(pieces > 40, "{pieces}");
    assert!(desk.engine.started.load(Ordering::SeqCst) <= 2);
    let turns = desk.turns(id);
    assert_eq!(said(&turns), [(Some(0), "alpha".into())]);
    assert!(missed(&turns).is_empty());
}

#[test]
fn a_piece_that_cannot_be_kept_on_a_full_disk_is_a_missed_turn() {
    if rustix::process::geteuid().is_root() {
        // Root writes into a folder that is not writable: the disk cannot be made to refuse.
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let desk = desk(
        "full",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mic = desk.sound(id).join("mic");
    let mode = |m| std::fs::set_permissions(&mic, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    mode(0o700);
    desk.mic.say(&sentence("bravo"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let turns = desk.turns(id);
    assert_eq!(said(&turns), [(Some(0), "bravo".into())]);
    let gap = missed(&turns);
    assert_eq!(gap.len(), 1, "{turns:?}");
    assert_eq!(gap[0].voice, Some(0));
    assert!(gap[0].ended_at > gap[0].started_at);
}

#[test]
fn the_sound_is_erased_after_a_crash() {
    let desk = desk(
        "erased-crash",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Gate::closed()),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.mic.say(&sentence("bravo"));
    desk.kill();
    desk.later(6 * 60_000);
    let again = desk.again(FakeEngine::default());
    again.wait_done(id);
    assert!(!again.sound(id).exists());
    assert_eq!(files(&again.places.join("meetings")), Vec::<String>::new());
    assert!(!again.places.join("meeting-audio").exists());
    assert_eq!(again.store().meeting(id).unwrap().unwrap().audio_path, None);
}

/// The samples of a WAV file of 16 kHz mono G.711 µ-law, with its header checked.
fn mulaw_wav(path: &Path) -> Vec<i16> {
    let bytes = std::fs::read(path).unwrap();
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let u16_at = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(u32_at(4) as usize, bytes.len() - 8);
    assert_eq!(&bytes[8..16], b"WAVEfmt ");
    // µ-law, one channel, 16 kHz, 8 bits.
    assert_eq!(
        (u16_at(20), u16_at(22), u32_at(24), u16_at(34)),
        (7, 1, 16_000, 8)
    );
    let data = bytes.windows(4).position(|w| w == b"data").unwrap();
    assert_eq!(u32_at(data + 4) as usize, bytes.len() - data - 8);
    bytes[data + 8..]
        .iter()
        .map(|&u| {
            let u = !u;
            let magnitude = ((i32::from(u & 0x0f) << 3) + 0x84) << ((u >> 4) & 7);
            let x = magnitude - 0x84;
            (if u & 0x80 != 0 { -x } else { x }) as i16
        })
        .collect()
}

#[test]
fn kept_when_asked_the_whole_sound_is_played_back() {
    let desk = desk_keeping("kept");
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&quiet(1.0));
    desk.mic.say(&sentence("alpha bravo"));
    desk.mic.say(&quiet(1.0));
    desk.computer.say(&sentence("charlie"));
    desk.computer.say(&quiet(1.0));
    desk.mic.say(&sentence("delta"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    let kept = desk
        .store()
        .meeting(id)
        .unwrap()
        .unwrap()
        .audio_path
        .unwrap();
    assert_eq!(kept, desk.places.join("meeting-audio").join(id.to_string()));
    assert_eq!(files(&kept), ["computer.wav", "mic.wav"]);
    let mic = mulaw_wav(&kept.join("mic.wav"));
    // Four seconds said, and the silence heard between.
    assert!(mic.len() >= 4 * S, "{}", mic.len());
    assert_eq!(hear(&mic).text, "alpha bravo delta");
    assert_eq!(hear(&mulaw_wav(&kept.join("computer.wav"))).text, "charlie");
    assert!(
        !desk.sound(id).exists(),
        "the pieces are erased all the same"
    );
}

// The voices (#68). In a meeting with a headset the sound of the computer holds the others,
// told apart; the microphone is `Me`.

/// A desk whose voices are told by `voices`, and whose microphone goes through `echo`.
fn desk_voiced(name: &str, voices: FakeVoices, echo: Arc<dyn Canceller>) -> Desk {
    let places = folder(name);
    std::fs::create_dir_all(&places).unwrap();
    std::fs::write(places.join("vocabulary.txt"), "").unwrap();
    desk_in(
        places,
        Arc::new(FakeClock::default()),
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        Arc::new(Mutex::new(State::Idle)),
        false,
        voices,
        echo,
    )
}

/// The speech turns in the order they were written, with the number of their voice.
fn in_order(turns: &[Turn]) -> Vec<(Option<i64>, String)> {
    turns
        .iter()
        .filter(|t| t.kind == Kind::Speech)
        .map(|t| (t.voice, t.text.clone()))
        .collect()
}

fn voiced(pairs: &[(i64, &str)]) -> Vec<(Option<i64>, String)> {
    pairs
        .iter()
        .map(|&(voice, text)| (Some(voice), text.to_string()))
        .collect()
}

#[test]
fn three_voices_on_one_track_are_numbered_in_the_order_they_first_speak() {
    let voices = FakeVoices::saying(&[
        ("alpha", 2),
        ("bravo", 2),
        ("charlie", 0),
        ("delta", 0),
        ("echo", 5),
        ("foxtrot", 5),
        ("golf", 2),
    ]);
    let desk = desk_voiced("three", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("hotel"));
    desk.mic.say(&quiet(1.0));
    // Three people one after the other, in one piece, then the first again on their own.
    let mut theirs = sentence("alpha bravo");
    theirs.extend(quiet(0.3));
    theirs.extend(sentence("charlie delta"));
    theirs.extend(quiet(0.3));
    theirs.extend(sentence("echo foxtrot"));
    theirs.extend(quiet(1.5));
    theirs.extend(sentence("golf"));
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    let turns = desk.turns(id);
    let theirs: Vec<_> = in_order(&turns)
        .into_iter()
        .filter(|(voice, _)| *voice != Some(0))
        .collect();
    assert_eq!(
        theirs,
        voiced(&[
            (1, "alpha bravo"),
            (2, "charlie delta"),
            (3, "echo foxtrot"),
            (1, "golf")
        ])
    );
    assert!(said(&turns).contains(&(Some(0), "hotel".into())));
    // Each begins where its words do, and ends where the next one begins.
    let speech: Vec<&Turn> = turns
        .iter()
        .filter(|t| t.kind == Kind::Speech && t.voice != Some(0))
        .collect();
    assert!(speech[0].ended_at == speech[1].started_at, "{speech:?}");
    assert!(speech[1].ended_at == speech[2].started_at, "{speech:?}");
}

#[test]
fn two_voices_at_once_each_word_is_written_once_with_the_stronger() {
    let voices = FakeVoices {
        said_by: vec![
            ("alpha", vec![(0, 0.9)]),
            ("bravo", vec![(0, 0.9)]),
            // Both speak: the second softer.
            ("charlie", vec![(0, 0.8), (1, 0.7)]),
            ("delta", vec![(1, 0.6), (0, 0.9)]),
            ("echo", vec![(1, 0.9)]),
            ("foxtrot", vec![(1, 0.9)]),
        ],
        ..FakeVoices::default()
    };
    let desk = desk_voiced("at-once", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = sentence("alpha bravo charlie delta echo foxtrot");
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    assert_eq!(
        in_order(&desk.turns(id)),
        voiced(&[(1, "alpha bravo charlie delta"), (2, "echo foxtrot")])
    );
}

#[test]
fn a_voice_that_comes_back_after_twenty_minutes_keeps_its_number() {
    let voices = FakeVoices::saying(&[("alpha", 3), ("bravo", 1), ("charlie", 3)]);
    let desk = desk_voiced("twenty", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = sentence("alpha");
    theirs.extend(quiet(1.0));
    theirs.extend(sentence("bravo"));
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    // Twenty minutes with nobody on the call.
    desk.computer.say(&quiet(20.0 * 60.0));
    let mut theirs = sentence("charlie");
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    let turns = desk.turns(id);
    assert_eq!(
        in_order(&turns),
        voiced(&[(1, "alpha"), (2, "bravo"), (1, "charlie")])
    );
    let last = turns.iter().find(|t| t.text == "charlie").unwrap();
    let first = turns.iter().find(|t| t.text == "alpha").unwrap();
    assert!(last.started_at - first.started_at >= 20 * 60_000);
}

/// What a microphone on loudspeakers hears: what is said, and the computer, both at once.
fn on_loudspeakers(desk: &Desk, mine: &[i16], theirs: &[i16]) {
    desk.mic.held.store(true, Ordering::SeqCst);
    desk.computer.held.store(true, Ordering::SeqCst);
    let length = mine.len().max(theirs.len()).div_ceil(S / 10) * (S / 10);
    let at = |track: &[i16], i: usize| track.get(i).copied().unwrap_or(0);
    for start in (0..length).step_by(S / 10) {
        let played: Vec<i16> = (start..start + S / 10).map(|i| at(theirs, i)).collect();
        let heard: Vec<i16> = (start..start + S / 10)
            .map(|i| at(mine, i).wrapping_add(at(theirs, i)))
            .collect();
        // What the computer played is known before the microphone hears its echo.
        desk.computer.say(&played);
        desk.mic.say(&heard);
    }
    desk.mic.held.store(false, Ordering::SeqCst);
    desk.computer.held.store(false, Ordering::SeqCst);
}

#[test]
fn a_call_on_loudspeakers_writes_no_sentence_twice() {
    let desk = desk_voiced("loudspeakers", FakeVoices::default(), Arc::new(Subtract));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = quiet(0.5);
    theirs.extend(sentence("golf hotel india"));
    theirs.extend(quiet(3.0));
    let mut mine = quiet(2.0);
    // Said while they still speak, then alone.
    mine.extend(sentence("alpha bravo"));
    mine.extend(quiet(2.0));
    on_loudspeakers(&desk, &mine, &theirs);
    desk.finish();
    assert_eq!(
        in_order(&desk.turns(id)),
        voiced(&[(1, "golf hotel india"), (0, "alpha bravo")])
    );
}

#[test]
fn with_room_the_voices_are_told_apart_on_the_microphone_mine_among_them() {
    let voices = FakeVoices::saying(&[("alpha", 4), ("bravo", 0), ("charlie", 0)]);
    let desk = desk_voiced("room-voices", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", true).unwrap().meeting;
    let mut room = sentence("alpha");
    room.extend(quiet(0.3));
    room.extend(sentence("bravo"));
    room.extend(quiet(1.0));
    desk.mic.say(&room);
    let mut theirs = sentence("charlie");
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    // The computer is one voice more, numbered when it first speaks.
    assert_eq!(
        in_order(&desk.turns(id)),
        voiced(&[(1, "alpha"), (2, "bravo"), (3, "charlie")])
    );
    let voices = desk.store().voices(id).unwrap();
    assert!(voices.iter().all(|v| v.number != 0), "{voices:?}");
}

#[test]
fn a_machine_too_slow_writes_the_text_without_the_voices_and_says_so() {
    let gate = Gate::closed();
    let places = folder("too-slow");
    std::fs::create_dir_all(&places).unwrap();
    std::fs::write(places.join("vocabulary.txt"), "").unwrap();
    let desk = desk_in(
        places,
        Arc::new(FakeClock::default()),
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
        Arc::new(Mutex::new(State::Idle)),
        false,
        FakeVoices::default(),
        Arc::new(Untouched),
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    let piece = |word| {
        let mut said = sentence(word);
        said.extend(quiet(1.0));
        said
    };
    // The first piece is held by a slow engine; the second waits behind it for a minute.
    desk.computer.say(&piece("alpha"));
    desk.computer.say(&piece("bravo"));
    desk.later(61_000);
    gate.open();
    desk.computer.say(&piece("charlie"));
    wait_until("the third piece to be written", || {
        desk.turns(id).iter().any(|t| t.text == "charlie")
    });
    let status = desk.meetings.status().unwrap().unwrap();
    assert_eq!(
        status.voices_off.as_deref(),
        Some("this machine is too slow")
    );
    // The model is unloaded, and is not started again: the voices do not come and go.
    assert_eq!(desk.voices.running.load(Ordering::SeqCst), 0);
    desk.finish();
    assert_eq!(
        in_order(&desk.turns(id)),
        [
            (Some(1), "alpha".to_string()),
            (None, "bravo".to_string()),
            (None, "charlie".to_string())
        ]
    );
    assert_eq!(desk.voices.started.load(Ordering::SeqCst), 1);
}

#[test]
fn nothing_of_a_voice_is_on_the_disk_once_the_meeting_is_over() {
    let voices = FakeVoices::saying(&[("alpha", 0), ("bravo", 1)]);
    let desk = desk_voiced("nothing-left", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = sentence("alpha");
    theirs.extend(quiet(0.3));
    theirs.extend(sentence("bravo"));
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    assert_eq!(in_order(&desk.turns(id)).len(), 2);
    // The model is unloaded with the meeting, and the folder holds only the store.
    assert_eq!(desk.voices.running.load(Ordering::SeqCst), 0);
    let mut left: Vec<String> = std::fs::read_dir(&desk.places)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        // The store, and its journal while it is open.
        .filter(|name| !name.starts_with("meetings.db"))
        .collect();
    left.sort();
    assert_eq!(left, ["meetings", "vocabulary.txt"]);
    assert_eq!(
        std::fs::read_dir(desk.places.join("meetings"))
            .unwrap()
            .count(),
        0
    );
    // The store has numbers, nothing else of a voice.
    let voices = desk.store().voices(id).unwrap();
    assert_eq!(
        voices.iter().map(|v| v.number).collect::<Vec<_>>(),
        [0, 1, 2]
    );
}

#[test]
fn a_word_given_to_another_voice_in_the_middle_of_a_sentence_stays_with_the_sentence() {
    let voices = FakeVoices::saying(&[("delta", 1)]);
    let desk = desk_voiced("stray", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = sentence("alpha bravo charlie delta echo foxtrot");
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    assert_eq!(
        in_order(&desk.turns(id)),
        voiced(&[(1, "alpha bravo charlie delta echo foxtrot")])
    );
}

#[test]
fn a_short_answer_said_on_its_own_keeps_its_own_voice() {
    let voices = FakeVoices::saying(&[("charlie", 1)]);
    let desk = desk_voiced("short", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = sentence("alpha bravo");
    theirs.extend(quiet(0.6));
    theirs.extend(sentence("charlie"));
    theirs.extend(quiet(0.6));
    theirs.extend(sentence("delta echo"));
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    desk.finish();
    assert_eq!(
        in_order(&desk.turns(id)),
        voiced(&[(1, "alpha bravo"), (2, "charlie"), (1, "delta echo")])
    );
}

#[test]
fn the_daemon_restarted_in_the_middle_numbers_the_voices_on_and_gives_none_to_somebody_else() {
    let voices = FakeVoices::saying(&[("alpha", 0), ("bravo", 1)]);
    let desk = desk_voiced("restarted", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut theirs = sentence("alpha");
    theirs.extend(quiet(0.3));
    theirs.extend(sentence("bravo"));
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    wait_until("the voices to be written", || desk.turns(id).len() == 2);
    desk.kill();
    // The daemon started again: its model hears the first voice again, as its voice 0.
    let again = desk.again(FakeEngine::default());
    wait_until("the meeting to be taken up", || {
        again.computer.open_now.load(Ordering::SeqCst) > 0
    });
    let mut theirs = sentence("charlie");
    theirs.extend(quiet(1.0));
    again.computer.say(&theirs);
    again.finish();
    assert_eq!(
        in_order(&again.turns(id)),
        voiced(&[(1, "alpha"), (2, "bravo"), (3, "charlie")])
    );
}

#[test]
fn a_voice_engine_that_dies_leaves_the_text_and_starts_again_with_new_numbers() {
    let voices = FakeVoices {
        fails_after: Some(1),
        ..FakeVoices::default()
    };
    let desk = desk_voiced("voices-die", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    for word in ["alpha", "bravo", "charlie"] {
        let mut theirs = sentence(word);
        theirs.extend(quiet(1.0));
        desk.computer.say(&theirs);
    }
    desk.finish();
    assert_eq!(
        in_order(&desk.turns(id)),
        [
            (Some(1), "alpha".to_string()),
            (None, "bravo".to_string()),
            (Some(2), "charlie".to_string())
        ]
    );
    assert_eq!(desk.voices.started.load(Ordering::SeqCst), 2);
}

#[test]
fn without_the_voice_model_the_meeting_is_written_with_no_voices_and_says_why() {
    let voices = FakeVoices {
        missing: true,
        ..FakeVoices::default()
    };
    let desk = desk_voiced("no-model", voices, Arc::new(Untouched));
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    let mut theirs = sentence("bravo");
    theirs.extend(quiet(1.0));
    desk.computer.say(&theirs);
    wait_until("both to be written", || desk.turns(id).len() == 2);
    let status = desk.meetings.status().unwrap().unwrap();
    assert!(
        status
            .voices_off
            .as_deref()
            .is_some_and(|why| why.contains("vocaline setup")),
        "{status:?}"
    );
    desk.finish();
    assert_eq!(
        sorted(said(&desk.turns(id))),
        [(None, "bravo".to_string()), (Some(0), "alpha".to_string())]
    );
    assert_eq!(desk.voices.started.load(Ordering::SeqCst), 0);
}

// What the meeting says as it goes: the events (`docs/events.md`) and the problems.

impl Desk {
    fn line(&self, id: i64, title: Option<&str>, status: &str, started: i64) -> String {
        Event::Meeting {
            meeting: Some(id),
            title: title.map(String::from),
            status: Some(status.into()),
            started_at: Some(iso(started)),
        }
        .to_line()
    }

    fn wait_turns(&self, id: i64, count: usize) {
        wait_until(&format!("{count} turns"), || self.turns(id).len() >= count);
    }
}

#[test]
fn each_change_of_a_meeting_is_told_with_its_number_its_title_and_its_start() {
    let desk = desk(
        "told-each",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.meetings.pause().unwrap();
    // Nothing changed: nothing is told.
    desk.meetings.pause().unwrap();
    desk.meetings.resume().unwrap();
    desk.meetings.resume().unwrap();
    desk.meetings.stop().unwrap();
    desk.meetings.stop().unwrap();
    desk.wait_done(id);
    desk.wait_meeting_lines(5);
    let said = |status| desk.line(id, Some("Planning"), status, T0);
    assert_eq!(
        desk.meeting_lines(),
        [
            said("recording"),
            said("paused"),
            said("recording"),
            said("finishing"),
            said("done")
        ]
    );
    assert_eq!(
        said("recording"),
        format!(
            r#"{{"type":"meeting","meeting":1,"title":"Planning","status":"recording","started_at":"{}"}}"#,
            iso(T0)
        )
    );
}

#[test]
fn a_meeting_with_no_title_is_told_with_a_null_title() {
    let desk = desk(
        "told-untitled",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("  ", false).unwrap().meeting;
    assert_eq!(desk.meeting_lines(), [desk.line(id, None, "recording", T0)]);
    assert!(desk.meeting_lines()[0].contains(r#""title":null"#));
    desk.finish();
}

#[test]
fn what_is_said_in_a_meeting_is_never_in_what_is_told() {
    let desk = desk(
        "told-silent",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha bravo"));
    desk.mic.say(&quiet(1.0));
    desk.finish();
    desk.wait_meeting_lines(3);
    let told = format!("{:?}", desk.told.lock().unwrap());
    assert!(!told.contains("alpha") && !told.contains("bravo"), "{told}");
    assert_eq!(said(&desk.turns(id)).len(), 1);
}

#[test]
fn a_meeting_cut_when_the_daemon_starts_is_told_finishing_then_cut() {
    let desk = desk(
        "told-cut",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.kill();
    desk.later(6 * 60_000);
    let again = desk.again(FakeEngine::default());
    again.wait_done(id);
    again.wait_meeting_lines(2);
    let said = |status| again.line(id, Some("Planning"), status, T0);
    assert_eq!(again.meeting_lines(), [said("finishing"), said("cut")]);
}

#[test]
fn a_meeting_taken_up_after_a_crash_is_told_in_the_state_it_was_in() {
    let desk = desk(
        "told-taken-up",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.kill();
    desk.later(20_000);
    let again = desk.again(FakeEngine::default());
    again.wait_status("recording");
    assert_eq!(
        again.meeting_lines(),
        [again.line(id, Some("Planning"), "recording", T0)]
    );
    again.meetings.pause().unwrap();
    again.kill();
    let paused = again.again(FakeEngine::default());
    paused.wait_status("paused");
    assert_eq!(
        paused.meeting_lines(),
        [paused.line(id, Some("Planning"), "paused", T0)]
    );
}

#[test]
fn an_engine_that_does_not_start_is_one_error_however_many_tries_and_status_says_it() {
    let desk = desk(
        "problem-no-start",
        Source::default(),
        Source::default(),
        FakeEngine {
            no_start: AtomicBool::new(true),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    wait_until("the engine to be tried again and again", || {
        desk.engine.started.load(Ordering::SeqCst) >= 5
    });
    let sentence = "the engine of meeting 1 could not start: the model cannot be loaded";
    assert_eq!(desk.errors(), [sentence]);
    assert_eq!(desk.problems(), [sentence]);
    assert!(
        desk.meetings
            .answer("status")
            .contains(&format!(r#","problems":["{sentence}"],"#)),
        "{}",
        desk.meetings.answer("status")
    );
    // It starts: the text comes, and status says no more.
    desk.engine.no_start.store(false, Ordering::SeqCst);
    desk.wait_turns(id, 1);
    wait_until("the problem to be over", || desk.problems().is_empty());
    assert_eq!(desk.errors().len(), 1);
    desk.finish();
    assert_eq!(said(&desk.turns(id)), [(Some(0), "alpha".into())]);
}

#[test]
fn an_engine_that_fails_piece_after_piece_is_one_error_and_one_piece_missed_is_none() {
    let desk = desk(
        "problem-fails",
        Source::default(),
        Source::default(),
        FakeEngine {
            dies_on: Some("bravo"),
            ..FakeEngine::default()
        },
    );
    let id = desk.meetings.start("", false).unwrap().meeting;
    let mut turns = 0;
    let mut say = |words: &str| {
        desk.mic.say(&sentence(words));
        desk.mic.say(&quiet(1.0));
        turns += 1;
        desk.wait_turns(id, turns);
    };
    say("alpha");
    say("bravo");
    // One piece missed, then one that is heard: not an error.
    assert_eq!((desk.errors().len(), desk.problems().len()), (0, 0));
    say("charlie");
    say("bravo");
    assert_eq!((desk.errors().len(), desk.problems().len()), (0, 0));
    // Two in a row: the engine is failing.
    say("bravo");
    assert_eq!(desk.errors().len(), 1, "{:?}", desk.errors());
    assert_eq!(desk.problems(), desk.errors());
    // Not told again for the next one.
    say("bravo");
    assert_eq!(desk.errors().len(), 1);
    // A piece it hears: over.
    say("alpha");
    assert!(desk.problems().is_empty());
    assert_eq!(desk.errors().len(), 1);
    // Failing again is a new problem.
    say("bravo");
    say("bravo");
    assert_eq!(desk.errors().len(), 2);
    desk.finish();
}

#[test]
fn a_track_that_is_lost_is_one_error_and_status_says_it_until_it_is_heard_again() {
    let desk = desk(
        "problem-track",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    desk.meetings.start("", false).unwrap();
    desk.mic.say(&sentence("alpha"));
    desk.mic.gone.store(true, Ordering::SeqCst);
    desk.mic.unplug();
    wait_until("the microphone to be tried again and again", || {
        desk.mic.tried.load(Ordering::SeqCst) >= 6
    });
    let errors = desk.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("the mic track ended, it is opened again"),
        "{errors:?}"
    );
    assert_eq!(desk.problems(), errors);
    // The other track is fine.
    desk.computer.say(&sentence("bravo"));
    assert_eq!(desk.problems().len(), 1);
    desk.mic.gone.store(false, Ordering::SeqCst);
    wait_until("the microphone to be opened again", || {
        desk.mic.opened.load(Ordering::SeqCst) == 2
    });
    desk.mic.say(&sentence("charlie"));
    wait_until("the problem to be over", || desk.problems().is_empty());
    assert_eq!(desk.errors().len(), 1);
    // Lost again: another problem.
    desk.mic.unplug();
    wait_until("the second error", || desk.errors().len() == 2);
    desk.finish();
}

#[test]
fn a_track_that_cannot_be_opened_when_a_meeting_is_taken_up_is_an_error() {
    let desk = desk(
        "problem-taken-up",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    desk.meetings.start("", false).unwrap();
    desk.kill();
    desk.later(20_000);
    let again = desk.restarted(FakeEngine::default());
    again.computer.gone.store(true, Ordering::SeqCst);
    again.meetings.recover();
    wait_until("the error", || !again.errors().is_empty());
    let errors = again.errors();
    assert!(
        errors[0].starts_with("the computer track cannot be opened, it is tried again"),
        "{errors:?}"
    );
    assert_eq!(again.problems(), errors);
}

#[test]
fn the_problem_of_a_track_ends_with_the_pause_and_with_the_stop() {
    let desk = desk(
        "problem-pause",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    desk.meetings.start("", false).unwrap();
    desk.mic.gone.store(true, Ordering::SeqCst);
    desk.mic.unplug();
    wait_until("the problem", || desk.problems().len() == 1);
    desk.meetings.pause().unwrap();
    assert!(desk.problems().is_empty());
    assert_eq!(desk.errors().len(), 1);
    desk.mic.gone.store(false, Ordering::SeqCst);
    desk.meetings.resume().unwrap();
    desk.mic.gone.store(true, Ordering::SeqCst);
    desk.mic.unplug();
    wait_until("the problem again", || desk.problems().len() == 1);
    let id = desk.meetings.stop().unwrap().meeting;
    assert!(desk.problems().is_empty());
    desk.wait_done(id);
}

// The readers: a program that watches the stream.

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Lines {
    fn all(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    fn wait(&self, count: usize) -> Vec<String> {
        wait_until(&format!("{count} lines, got {:?}", self.all()), || {
            self.all().len() >= count
        });
        self.all()
    }

    /// The lines whose `type` is `kind`.
    fn of(&self, kind: &str) -> Vec<String> {
        let marker = format!(r#"{{"type":"{kind}""#);
        self.all()
            .into_iter()
            .filter(|l| l.starts_with(&marker))
            .collect()
    }
}

const HELLO: &str = r#"{"type":"hello","version":1}"#;
const IDLE: &str = r#"{"type":"state","state":"idle"}"#;

#[test]
fn a_reader_that_connects_in_the_middle_learns_the_meeting_at_once_and_none_when_there_is_none() {
    let dictation = dictation_daemon(None);
    let desk = desk_with(
        "stream-middle",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        dictation.state(),
        "",
    );
    let daemon = dictation.with_meetings(desk.meetings.clone());
    let none = Event::no_meeting().to_line();
    let early = Lines::default();
    daemon.watch(Box::new(early.clone()));
    assert_eq!(early.wait(3), [HELLO, IDLE, &none]);

    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    let at = |status| desk.line(id, Some("Planning"), status, T0);
    assert_eq!(early.wait(4)[3], at("recording"));
    desk.meetings.pause().unwrap();
    assert_eq!(early.wait(5)[4], at("paused"));
    let middle = Lines::default();
    daemon.watch(Box::new(middle.clone()));
    assert_eq!(middle.wait(3), [HELLO, IDLE, &at("paused")]);

    desk.meetings.resume().unwrap();
    desk.meetings.stop().unwrap();
    desk.wait_done(id);
    let end = early.wait(8);
    assert_eq!(
        end[3..],
        [
            at("recording"),
            at("paused"),
            at("recording"),
            at("finishing"),
            at("done")
        ]
    );
    // Over: there is no meeting any more.
    let late = Lines::default();
    daemon.watch(Box::new(late.clone()));
    assert_eq!(late.wait(3), [HELLO, IDLE, &none]);
    assert_eq!(
        middle.wait(6)[2..],
        [at("paused"), at("recording"), at("finishing"), at("done")]
    );
}

#[test]
fn a_reader_that_connects_before_the_recovery_is_over_is_told_the_meeting_taken_up() {
    let before = desk(
        "stream-recovery",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = before.meetings.start("Planning", false).unwrap().meeting;
    before.kill();
    before.later(6 * 60_000);
    let restarted = before.restarted(FakeEngine::default());
    let daemon = dictation_daemon(None).with_meetings(restarted.meetings.clone());
    let reader = Lines::default();
    daemon.watch(Box::new(reader.clone()));
    assert_eq!(reader.wait(3)[2], Event::no_meeting().to_line());
    restarted.meetings.recover();
    restarted.wait_done(id);
    let at = |status| restarted.line(id, Some("Planning"), status, T0);
    assert_eq!(reader.wait(5)[3..], [at("finishing"), at("cut")]);
}

#[test]
fn a_daemon_restarted_in_the_middle_of_a_meeting_tells_a_reader_that_connects_after() {
    let before = desk(
        "stream-restart",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let id = before.meetings.start("Planning", false).unwrap().meeting;
    before.kill();
    before.later(20_000);
    let restarted = before.restarted(FakeEngine::default());
    let daemon = dictation_daemon(None).with_meetings(restarted.meetings.clone());
    restarted.meetings.recover();
    restarted.wait_status("recording");
    let reader = Lines::default();
    daemon.watch(Box::new(reader.clone()));
    assert_eq!(
        reader.wait(3)[2],
        restarted.line(id, Some("Planning"), "recording", T0)
    );
    restarted.finish();
}

#[test]
fn a_dictation_during_a_meeting_leaves_its_own_states_as_they_are() {
    let dictation = dictation_daemon(None);
    let desk = desk_with(
        "stream-dictation",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        dictation.state(),
        "",
    );
    let daemon = dictation.with_meetings(desk.meetings.clone());
    let reader = Lines::default();
    daemon.watch(Box::new(reader.clone()));
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    reader.wait(4);
    daemon.command(Command::Start).unwrap();
    wait_until("listening", || {
        daemon.command(Command::Status) == Ok(State::Listening)
    });
    daemon.command(Command::Stop).unwrap();
    wait_until("idle", || {
        daemon.command(Command::Status) == Ok(State::Idle)
    });
    wait_until("the last state", || reader.of("state").len() == 5);
    let states: Vec<String> = reader.of("state");
    assert_eq!(
        states,
        ["idle", "loading", "listening", "stopping", "idle"]
            .map(|s| format!(r#"{{"type":"state","state":"{s}"}}"#))
    );
    // The meeting says nothing of the dictation, and it goes on.
    assert_eq!(
        reader.of("meeting"),
        [
            Event::no_meeting().to_line(),
            desk.line(id, Some("Planning"), "recording", T0)
        ]
    );
    desk.finish();
}

#[test]
fn a_problem_of_the_meeting_is_an_error_event_for_the_readers() {
    let dictation = dictation_daemon(None);
    let desk = desk_with(
        "stream-error",
        Source::default(),
        Source::default(),
        FakeEngine {
            no_start: AtomicBool::new(true),
            ..FakeEngine::default()
        },
        dictation.state(),
        "",
    );
    let daemon = dictation.with_meetings(desk.meetings.clone());
    let reader = Lines::default();
    daemon.watch(Box::new(reader.clone()));
    desk.meetings.start("", false).unwrap();
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    wait_until("the engine to be tried again", || {
        desk.engine.started.load(Ordering::SeqCst) >= 4
    });
    wait_until("the error", || reader.of("error").len() == 1);
    assert_eq!(
        reader.of("error"),
        [
            r#"{"type":"error","message":"the engine of meeting 1 could not start: the model cannot be loaded"}"#
        ]
    );
    desk.engine.no_start.store(false, Ordering::SeqCst);
    desk.finish();
}

mod announcing;
