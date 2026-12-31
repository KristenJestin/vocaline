// What a meeting announces with bugle (`docs/events.md`): the three events, on a fake bus. No test
// touches a session bus.

use super::super::announce::{Bugle, described};
use super::*;
use serde_json::{Value, json};

/// A session bus a test holds in its hand: it hears what is emitted, and can be missing, deaf or
/// slow.
struct FakeBus {
    store: PathBuf,
    /// There is a session bus; if not, `emit` fails as bugle does.
    up: AtomicBool,
    /// Somebody listens: what is emitted is kept; if not, it is gone, as in bugle.
    listening: AtomicBool,
    /// Every emit that was tried, heard or not.
    tried: AtomicUsize,
    /// Every emit that went through, heard or not.
    sent: AtomicUsize,
    heard: Mutex<Vec<(String, Value)>>,
    /// What the store said when `MeetingEnded` came: the status and the last turn.
    at_the_end: Mutex<Vec<(Status, i64)>>,
    /// The bus is slow: an emit waits, once it is heard, for a test to let it go.
    hold: AtomicBool,
}

impl FakeBus {
    fn new(desk: &Desk) -> Arc<FakeBus> {
        Arc::new(FakeBus {
            store: desk.places.join("meetings.db"),
            up: AtomicBool::new(true),
            listening: AtomicBool::new(true),
            tried: AtomicUsize::new(0),
            sent: AtomicUsize::new(0),
            heard: Mutex::new(Vec::new()),
            at_the_end: Mutex::new(Vec::new()),
            hold: AtomicBool::new(false),
        })
    }

    fn events(&self) -> Vec<(String, Value)> {
        self.heard.lock().unwrap().clone()
    }

    fn names(&self) -> Vec<String> {
        self.events().into_iter().map(|(name, _)| name).collect()
    }

    fn wait_for(&self, count: usize) {
        wait_until(&format!("{count} events, got {:?}", self.events()), || {
            self.events().len() >= count
        });
    }

    /// Long enough for a meeting that was going to announce something to have done so.
    fn settle(&self) {
        thread::sleep(Duration::from_millis(150));
    }
}

impl Bugle for FakeBus {
    fn emit(&self, name: &str, data: &Value) -> Result<(), String> {
        self.tried.fetch_add(1, Ordering::SeqCst);
        // On the thread that announces: a test that waits for the event then says it never came.
        as_described(name, data).unwrap();
        if !self.up.load(Ordering::SeqCst) {
            return Err("no session bus".into());
        }
        if name == "MeetingEnded" {
            let store = Store::open(&self.store).unwrap();
            let id = data["meeting"].as_i64().unwrap();
            let meeting = store.meeting(id).unwrap().unwrap();
            self.at_the_end
                .lock()
                .unwrap()
                .push((meeting.status, meeting.last));
        }
        if self.listening.load(Ordering::SeqCst) {
            self.heard
                .lock()
                .unwrap()
                .push((name.to_string(), data.clone()));
        }
        while self.hold.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        self.sent.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Whether an event is in the list of `vocaline events --json`, with the fields and the types of
/// its example.
fn as_described(name: &str, data: &Value) -> Result<(), String> {
    let list = serde_json::to_value(described()).unwrap();
    let event = list["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["name"] == name)
        .ok_or_else(|| format!("{name} is not in the list"))?;
    let types = |data: &Value| -> Vec<(String, &'static str)> {
        let fields = data.as_object().unwrap();
        let mut types: Vec<_> = fields
            .iter()
            .map(|(field, value)| {
                let kind = match value {
                    Value::Null => "null",
                    Value::Bool(_) => "true or false",
                    Value::Number(_) => "number",
                    Value::String(_) => "text",
                    Value::Array(_) => "list",
                    Value::Object(_) => "object",
                };
                (field.clone(), kind)
            })
            .collect();
        types.sort();
        types
    };
    let (told, example) = (types(data), types(&event["example"]));
    if told == example {
        Ok(())
    } else {
        Err(format!("{name} has {told:?}, its example {example:?}"))
    }
}

/// A desk whose meetings announce on a fake bus, at `every` unless a meeting says otherwise.
fn announcing(name: &str, every: Every) -> (Desk, Arc<FakeBus>) {
    let desk = desk(
        name,
        Source::default(),
        Source::default(),
        FakeEngine::default(),
    );
    let bus = FakeBus::new(&desk);
    desk.meetings.announce_with(bus.clone(), every);
    (desk, bus)
}

/// The daemon started again on the same disk, which announces on `bus` and takes up what it finds.
fn started_again(desk: &Desk, engine: FakeEngine, every: Every) -> (Desk, Arc<FakeBus>) {
    let again = desk.restarted(engine);
    let bus = FakeBus::new(&again);
    again.meetings.announce_with(bus.clone(), every);
    again.meetings.recover();
    (again, bus)
}

/// The time goes by on the wall clock, as in a meeting that lasts: what is heard is not a hole.
fn advance(desk: &Desk, minutes: i64) {
    desk.clock
        .wall
        .fetch_add(minutes * 60_000, Ordering::SeqCst);
}

/// Says `words` and a silence after, and waits until there are `turns` turns in the meeting.
fn say(desk: &Desk, id: i64, words: &str, turns: usize) {
    desk.mic.say(&sentence(words));
    desk.mic.say(&quiet(1.0));
    desk.wait_turns(id, turns);
}

fn progressed(meeting: i64, first: i64, last: i64) -> (String, Value) {
    (
        "MeetingProgressed".into(),
        json!({ "meeting": meeting, "first": first, "last": last }),
    )
}

fn about(desk: &Desk, id: i64) -> About {
    let file = desk.sound(id).join("meeting.json");
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

#[test]
fn a_meeting_announces_its_start_its_progress_and_its_end_with_their_data() {
    let (desk, bus) = announcing("announce-all", Every::Minutes(10));
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    bus.wait_for(1);
    assert_eq!(
        bus.events(),
        [(
            "MeetingStarted".into(),
            json!({ "meeting": id, "title": "Planning" })
        )]
    );

    say(&desk, id, "alpha bravo", 1);
    say(&desk, id, "charlie", 2);
    advance(&desk, 10);
    bus.wait_for(2);
    assert_eq!(bus.events()[1], progressed(id, 1, 2));

    say(&desk, id, "delta", 3);
    desk.finish();
    bus.wait_for(3);
    assert_eq!(
        bus.events()[2],
        (
            "MeetingEnded".into(),
            json!({ "meeting": id, "last": 3, "duration_s": 600, "cut": false })
        )
    );
    bus.settle();
    assert_eq!(bus.events().len(), 3, "{:?}", bus.events());
}

#[test]
fn a_meeting_with_no_title_is_announced_with_an_empty_title() {
    let (desk, bus) = announcing("announce-untitled", Every::Never);
    let id = desk.meetings.start("", false).unwrap().meeting;
    bus.wait_for(1);
    assert_eq!(
        bus.events(),
        [(
            "MeetingStarted".into(),
            json!({ "meeting": id, "title": "" })
        )]
    );
    desk.finish();
}

#[test]
fn with_nobody_listening_the_meeting_goes_on_and_the_next_event_starts_after_what_was_sent() {
    let (desk, bus) = announcing("announce-deaf", Every::Minutes(10));
    bus.listening.store(false, Ordering::SeqCst);
    let id = desk.meetings.start("", false).unwrap().meeting;
    say(&desk, id, "alpha", 1);
    advance(&desk, 10);
    // The start and the progress went to nobody: bugle does not keep them.
    wait_until("both events to be sent", || {
        bus.sent.load(Ordering::SeqCst) >= 2
    });
    assert!(bus.events().is_empty());
    bus.listening.store(true, Ordering::SeqCst);

    say(&desk, id, "bravo", 2);
    advance(&desk, 10);
    bus.wait_for(1);
    assert_eq!(bus.events()[0], progressed(id, 2, 2));
    desk.finish();
    bus.wait_for(2);
    assert_eq!(bus.names(), ["MeetingProgressed", "MeetingEnded"]);
}

#[test]
fn with_no_session_bus_the_meeting_is_not_held_back_and_the_next_event_covers_what_was_missed() {
    let (desk, bus) = announcing("announce-no-bus", Every::Minutes(10));
    bus.up.store(false, Ordering::SeqCst);
    let id = desk.meetings.start("", false).unwrap().meeting;
    say(&desk, id, "alpha", 1);
    advance(&desk, 10);
    wait_until("the start and the progress to be tried", || {
        bus.tried.load(Ordering::SeqCst) >= 2
    });
    // Nothing of it is in the way of the meeting.
    assert_eq!(desk.meetings.status().unwrap().unwrap().status, "recording");
    assert!(bus.events().is_empty());
    assert_eq!(about(&desk, id).announced, 0);

    bus.up.store(true, Ordering::SeqCst);
    say(&desk, id, "bravo", 2);
    advance(&desk, 10);
    bus.wait_for(1);
    // The first one had nowhere to go: this one gives its turns too.
    assert_eq!(bus.events()[0], progressed(id, 1, 2));
    desk.finish();
    bus.wait_for(2);
    assert_eq!(bus.names(), ["MeetingProgressed", "MeetingEnded"]);
    assert_eq!(desk.turns(id).len(), 2);
}

#[test]
fn the_pace_changed_in_the_middle_makes_the_next_one_come_at_the_new_pace() {
    let (desk, bus) = announcing("announce-pace", Every::Minutes(10));
    let id = desk.meetings.start("", false).unwrap().meeting;
    say(&desk, id, "alpha", 1);
    advance(&desk, 9);
    desk.meetings.every(Every::Minutes(2)).unwrap();
    // The ten minutes of the start are over, but it is two minutes from the change that count.
    advance(&desk, 1);
    bus.settle();
    assert_eq!(bus.names(), ["MeetingStarted"]);
    advance(&desk, 1);
    bus.wait_for(2);
    assert_eq!(bus.events()[1], progressed(id, 1, 1));

    // And so on at the new pace.
    say(&desk, id, "bravo", 2);
    advance(&desk, 2);
    bus.wait_for(3);
    assert_eq!(bus.events()[2], progressed(id, 2, 2));
    desk.finish();
}

#[test]
fn never_tells_no_progress_but_the_start_and_the_end_are_told() {
    let (desk, bus) = announcing("announce-never", Every::Never);
    let id = desk.meetings.start("", false).unwrap().meeting;
    say(&desk, id, "alpha", 1);
    advance(&desk, 600);
    bus.settle();
    say(&desk, id, "bravo", 2);
    desk.finish();
    bus.wait_for(2);
    bus.settle();
    assert_eq!(bus.names(), ["MeetingStarted", "MeetingEnded"]);
    assert_eq!(bus.events()[1].1["last"], 2);
}

#[test]
fn nothing_said_nothing_announced() {
    let (desk, bus) = announcing("announce-silent", Every::Minutes(5));
    let id = desk.meetings.start("", false).unwrap().meeting;
    advance(&desk, 5);
    bus.settle();
    advance(&desk, 5);
    bus.settle();
    // Two paces went by with nothing in the meeting: nothing was told.
    assert_eq!(bus.names(), ["MeetingStarted"]);
    say(&desk, id, "alpha", 1);
    advance(&desk, 5);
    bus.wait_for(2);
    assert_eq!(bus.events()[1], progressed(id, 1, 1));
    // Nothing new since: no event at the next pace either.
    advance(&desk, 5);
    bus.settle();
    assert_eq!(bus.events().len(), 2);
    desk.finish();
}

#[test]
fn a_pause_tells_nothing_and_the_pace_starts_again_when_the_meeting_goes_on() {
    let (desk, bus) = announcing("announce-pause", Every::Minutes(10));
    let id = desk.meetings.start("", false).unwrap().meeting;
    say(&desk, id, "alpha", 1);
    desk.meetings.pause().unwrap();
    wait_until("the tracks to close", || {
        desk.mic.open_now.load(Ordering::SeqCst) == 0
            && desk.computer.open_now.load(Ordering::SeqCst) == 0
    });
    advance(&desk, 30);
    bus.settle();
    assert_eq!(bus.names(), ["MeetingStarted"]);

    desk.meetings.resume().unwrap();
    advance(&desk, 9);
    bus.settle();
    assert_eq!(bus.names(), ["MeetingStarted"]);
    advance(&desk, 1);
    bus.wait_for(2);
    // The pause is a turn of the meeting, and has its number.
    assert_eq!(bus.events()[1], progressed(id, 1, 2));
    // A meeting that goes on after a pause did not start again.
    desk.finish();
    bus.wait_for(3);
    assert_eq!(
        bus.names(),
        ["MeetingStarted", "MeetingProgressed", "MeetingEnded"]
    );
}

#[test]
fn the_end_is_announced_once_the_last_turn_is_in_the_store() {
    let gate = Gate::closed();
    let desk = desk(
        "announce-end",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let bus = FakeBus::new(&desk);
    desk.meetings.announce_with(bus.clone(), Every::Never);
    let id = desk.meetings.start("", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.computer.say(&sentence("bravo"));
    desk.computer.say(&quiet(1.0));
    // Stopped, but what was said is not written: the meeting is not over.
    desk.meetings.stop().unwrap();
    bus.settle();
    assert_eq!(bus.names(), ["MeetingStarted"]);
    assert_eq!(
        desk.store().meeting(id).unwrap().unwrap().status,
        Status::Finishing
    );

    gate.open();
    bus.wait_for(2);
    assert_eq!(bus.events()[1].1["last"], 2);
    assert_eq!(bus.events()[1].1["cut"], false);
    // When the bus was told, the meeting was done and its two turns were in the store.
    assert_eq!(*bus.at_the_end.lock().unwrap(), [(Status::Done, 2)]);
}

#[test]
fn a_meeting_cut_while_the_daemon_was_off_is_announced_cut_when_the_daemon_starts() {
    let gate = Gate::closed();
    let desk = desk(
        "announce-cut",
        Source::default(),
        Source::default(),
        FakeEngine {
            gate: Some(Arc::clone(&gate)),
            ..FakeEngine::default()
        },
    );
    let bus = FakeBus::new(&desk);
    desk.meetings.announce_with(bus.clone(), Every::Minutes(10));
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.mic.say(&sentence("alpha"));
    desk.mic.say(&quiet(1.0));
    desk.mic.say(&sentence("bravo"));
    desk.kill();
    gate.open();
    bus.wait_for(1);

    desk.later(6 * 60_000);
    let (again, again_bus) = started_again(&desk, FakeEngine::default(), Every::Minutes(10));
    again.wait_done(id);
    again_bus.wait_for(1);
    // Taking up a meeting is not starting it; the end is, once what it recorded is written.
    assert_eq!(again_bus.names(), ["MeetingEnded"]);
    let (_, data) = &again_bus.events()[0];
    assert_eq!(data["meeting"], id);
    assert_eq!(data["cut"], true);
    assert_eq!(data["last"], 2);
    assert!(data["duration_s"].as_i64().unwrap() < 60, "{data}");
    assert_eq!(*again_bus.at_the_end.lock().unwrap(), [(Status::Cut, 2)]);
}

#[test]
fn a_daemon_started_again_keeps_the_pace_and_announces_no_turn_twice_nor_leaves_one_out() {
    let (desk, bus) = announcing("announce-again", Every::Minutes(10));
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    desk.meetings.every(Every::Minutes(2)).unwrap();
    say(&desk, id, "alpha", 1);
    advance(&desk, 2);
    bus.wait_for(2);
    assert_eq!(bus.events()[1], progressed(id, 1, 1));
    // The note on the disk comes once the event is sent.
    wait_until("the note of the announcement", || {
        about(&desk, id).announced == 1
    });
    say(&desk, id, "bravo", 2);
    desk.kill();

    // The daemon is back 20 s later: what it did not hear is a turn of its own, which has a
    // number like the others.
    desk.later(20_000);
    let (again, again_bus) = started_again(&desk, FakeEngine::default(), Every::Minutes(10));
    again.wait_status("recording");
    wait_until("the microphone", || {
        again.mic.opened.load(Ordering::SeqCst) >= 1
    });
    assert_eq!(
        again.meetings.status().unwrap().unwrap().every,
        Some(Every::Minutes(2)),
        "the pace of the meeting holds, not the one of the daemon"
    );
    say(&again, id, "charlie", 4);
    advance(&again, 2);
    again_bus.wait_for(1);
    assert_eq!(again_bus.events()[0], progressed(id, 2, 4));
    again.finish();
    again_bus.wait_for(2);

    // No second start; the end comes with the number of the last turn.
    assert_eq!(again_bus.names(), ["MeetingProgressed", "MeetingEnded"]);
    assert_eq!(
        again_bus.events()[1].1,
        json!({ "meeting": id, "last": 4, "duration_s": 260, "cut": false })
    );
    assert_eq!(bus.names(), ["MeetingStarted", "MeetingProgressed"]);
}

#[test]
fn a_daemon_killed_between_an_event_and_its_note_announces_those_turns_again_and_leaves_none_out() {
    let (desk, bus) = announcing("announce-killed", Every::Minutes(10));
    let id = desk.meetings.start("", false).unwrap().meeting;
    bus.wait_for(1);
    say(&desk, id, "alpha", 1);
    // The progress is on the bus, and the daemon dies before it is through with it.
    bus.hold.store(true, Ordering::SeqCst);
    advance(&desk, 10);
    bus.wait_for(2);
    // A daemon that comes back after a long gap would cut the meeting: it was alive just now.
    wait_until("the meeting to say it is alive", || {
        std::fs::read_to_string(desk.sound(id).join("alive"))
            .is_ok_and(|alive| alive.trim() == desk.clock.wall.load(Ordering::SeqCst).to_string())
    });
    desk.kill();
    bus.hold.store(false, Ordering::SeqCst);
    bus.settle();
    assert_eq!(bus.events()[1], progressed(id, 1, 1));
    assert_eq!(
        about(&desk, id).announced,
        0,
        "the note comes after the event"
    );

    let (again, again_bus) = started_again(&desk, FakeEngine::default(), Every::Minutes(10));
    again.wait_status("recording");
    wait_until("the microphone", || {
        again.mic.opened.load(Ordering::SeqCst) >= 1
    });
    say(&again, id, "bravo", again.turns(id).len() + 1);
    let last = again.turns(id).len() as i64;
    advance(&again, 10);
    again_bus.wait_for(1);
    // The turn that was told is told again, and the ones after it with it: none is left out.
    assert_eq!(again_bus.events()[0], progressed(id, 1, last));
    assert!(last >= 2);
    again.finish();
}

#[test]
fn no_word_of_the_meeting_is_in_any_event() {
    let (desk, bus) = announcing("announce-words", Every::Minutes(1));
    let id = desk.meetings.start("Planning", false).unwrap().meeting;
    say(&desk, id, "alpha bravo charlie", 1);
    advance(&desk, 1);
    bus.wait_for(2);
    say(&desk, id, "delta echo foxtrot golf", 2);
    advance(&desk, 1);
    bus.wait_for(3);
    desk.finish();
    bus.wait_for(4);

    let everything: String = bus
        .events()
        .iter()
        .map(|(name, data)| format!("{name} {data}"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    // The search is not empty: the words are in the meeting, and the title is in the start.
    let written: String = desk
        .turns(id)
        .iter()
        .map(|t| t.text.clone())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(written, "alpha bravo charlie delta echo foxtrot golf");
    assert!(everything.contains("planning"), "{everything}");
    for word in written.split(' ') {
        assert!(!everything.contains(word), "{word} is in {everything}");
    }
}

#[test]
fn a_bus_that_hangs_holds_the_meeting_back_from_nothing() {
    let (desk, bus) = announcing("announce-hang", Every::Minutes(10));
    bus.hold.store(true, Ordering::SeqCst);
    let id = desk.meetings.start("", false).unwrap().meeting;
    say(&desk, id, "alpha", 1);
    advance(&desk, 10);
    say(&desk, id, "bravo", 2);
    // Everything goes on though the first event is still on the bus.
    assert_eq!(desk.meetings.status().unwrap().unwrap().status, "recording");
    desk.finish();
    assert_eq!(bus.sent.load(Ordering::SeqCst), 0);

    bus.hold.store(false, Ordering::SeqCst);
    bus.wait_for(3);
    assert_eq!(
        bus.names(),
        ["MeetingStarted", "MeetingProgressed", "MeetingEnded"]
    );
    assert_eq!(bus.events()[2].1["last"], 2);
}

#[test]
fn a_dictation_announces_nothing() {
    let pasted = Pasted::default();
    let dictation = dictation_daemon(Some(pasted.clone()));
    let desk = desk_with(
        "announce-dictation",
        Source::default(),
        Source::default(),
        FakeEngine::default(),
        dictation.state(),
        "",
    );
    let bus = FakeBus::new(&desk);
    desk.meetings.announce_with(bus.clone(), Every::Never);
    // A dictation alone: no meeting, so nothing at all.
    dictation.command(Command::Start).unwrap();
    dictation.command(Command::Stop).unwrap();
    wait_until("the dictation to end", || {
        dictation.command(Command::Status) == Ok(State::Idle)
    });
    assert_eq!(*pasted.0.lock().unwrap(), ["Dictated text."]);
    assert_eq!(bus.tried.load(Ordering::SeqCst), 0);

    // One during a meeting: the meeting says what the meeting does, and that is all.
    let id = desk.meetings.start("", false).unwrap().meeting;
    dictation.command(Command::Start).unwrap();
    dictation.command(Command::Stop).unwrap();
    wait_until("the dictation to end", || {
        dictation.command(Command::Status) == Ok(State::Idle)
    });
    say(&desk, id, "alpha", 1);
    desk.finish();
    bus.wait_for(2);
    bus.settle();
    assert_eq!(bus.names(), ["MeetingStarted", "MeetingEnded"]);
}

#[test]
fn the_pace_is_the_one_asked_at_the_start_or_the_daemon_s_and_the_status_says_it() {
    let (desk, _bus) = announcing("announce-status", Every::Minutes(7));
    let started = desk.meetings.start("", false).unwrap();
    assert_eq!(started.every, Some(Every::Minutes(7)));
    let line = desk.meetings.answer("status");
    assert!(line.contains(r#""every":"7m""#), "{line}");
    let line = desk.meetings.answer("every never");
    assert!(line.contains(r#""every":"never""#), "{line}");
    assert_eq!(
        desk.meetings.status().unwrap().unwrap().every,
        Some(Every::Never)
    );
    // It is on the disk, where a daemon started again reads it.
    assert_eq!(about(&desk, started.meeting).every, Some(Every::Never));
    desk.finish();

    let line = desk
        .meetings
        .answer(r#"start {"title":"Planning","every":"3m"}"#);
    assert!(line.contains(r#""every":"3m""#), "{line}");
    desk.finish();
}

#[test]
fn a_pace_that_is_not_one_is_refused_in_one_sentence() {
    let (desk, _bus) = announcing("announce-refused", Every::Minutes(10));
    let none = desk.meetings.answer("every 5m");
    assert!(none.contains("no meeting is going on"), "{none}");

    let refused = desk.meetings.answer(r#"start {"every":"61m"}"#);
    assert!(refused.contains("1m to 60m, or never"), "{refused}");
    assert!(
        desk.meetings.status().unwrap().is_none(),
        "no meeting was made"
    );
    desk.meetings.start("", false).unwrap();
    for wrong in ["every", "every 0m", "every 90m", "every soon", "every 5"] {
        let refused = desk.meetings.answer(wrong);
        let sentence: Value = serde_json::from_str(&refused).unwrap();
        let error = sentence["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{wrong}: {refused}"));
        assert!(error.contains("1m to 60m, or never"), "{wrong}: {error}");
        assert!(!error.contains('\n'));
    }
    assert_eq!(
        desk.meetings.status().unwrap().unwrap().every,
        Some(Every::Minutes(10))
    );
    desk.finish();
    wait_until("the meeting to be gone", || {
        desk.meetings.status().unwrap().is_none()
    });
    // A meeting that is over has no pace to change.
    let over = desk.meetings.answer("every 5m");
    assert!(over.contains("no meeting is going on"), "{over}");
}

#[test]
fn a_pace_is_written_as_it_is_read() {
    for text in ["1m", "10m", "60m", "never"] {
        let every: Every = text.parse().unwrap();
        assert_eq!(every.to_string(), text);
        assert_eq!(serde_json::to_string(&every).unwrap(), format!("{text:?}"));
        assert_eq!(
            serde_json::from_str::<Every>(&format!("{text:?}")).unwrap(),
            every
        );
    }
}

#[test]
fn every_event_announced_is_in_the_list_with_the_fields_and_the_types_of_its_example() {
    let mut told = Vec::new();
    // With a title and turns, then with no title and nothing said: what can be missing is.
    for (title, words) in [("Planning", Some("alpha")), ("", None)] {
        let (desk, bus) = announcing(&format!("described-{title}"), Every::Minutes(10));
        let id = desk.meetings.start(title, false).unwrap().meeting;
        if let Some(words) = words {
            say(&desk, id, words, 1);
            advance(&desk, 10);
            bus.wait_for(2);
        }
        desk.finish();
        bus.wait_for(if words.is_some() { 3 } else { 2 });
        told.extend(bus.events());
    }
    for (name, data) in &told {
        as_described(name, data).unwrap();
    }

    // And the list holds nothing that is not announced.
    let mut told: Vec<&str> = told.iter().map(|(name, _)| name.as_str()).collect();
    told.sort();
    told.dedup();
    let mut listed: Vec<&str> = described().events.iter().map(|event| event.name).collect();
    listed.sort();
    assert_eq!(told, listed);
}

#[test]
fn an_event_that_is_not_as_described_is_seen() {
    let right = json!({ "meeting": 1, "first": 1, "last": 2 });
    assert_eq!(as_described("MeetingProgressed", &right), Ok(()));
    for (name, data) in [
        ("MeetingForgotten", right.clone()),
        ("MeetingProgressed", json!({ "meeting": 1, "first": 1 })),
        (
            "MeetingProgressed",
            json!({ "meeting": 1, "first": 1, "last": "2" }),
        ),
        (
            "MeetingProgressed",
            json!({ "meeting": 1, "first": 1, "last": 2, "more": 3 }),
        ),
        ("MeetingStarted", json!({ "meeting": 1, "title": null })),
    ] {
        assert!(as_described(name, &data).is_err(), "{name} {data}");
    }
}

#[test]
fn the_list_says_who_speaks_and_describes_every_field_of_every_event() {
    let list = serde_json::to_value(described()).unwrap();
    assert_eq!(list["source"], "app.vocaline");
    assert_eq!(list["title"], "Vocaline");
    assert_eq!(list["more"], "vocaline meeting read <id>");
    assert_eq!(list.as_object().unwrap().len(), 4);
    for event in list["events"].as_array().unwrap() {
        assert_eq!(event.as_object().unwrap().len(), 4, "{event}");
        assert!(!event["when"].as_str().unwrap().is_empty(), "{event}");
        let fields = |of: &str| -> Vec<String> {
            let mut fields: Vec<_> = event[of].as_object().unwrap().keys().cloned().collect();
            fields.sort();
            fields
        };
        assert_eq!(fields("data"), fields("example"), "{event}");
        for what in event["data"].as_object().unwrap().values() {
            assert!(!what.as_str().unwrap().is_empty(), "{event}");
        }
    }
}
