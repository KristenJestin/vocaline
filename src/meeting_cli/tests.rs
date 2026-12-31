use super::*;
use crate::meeting_store::{Ending, Status};
use std::cell::Cell;
use std::io::{BufReader, Read};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!(
        "vocaline-meeting-cli-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn words(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

#[test]
fn each_meeting_command_is_read_from_its_words() {
    assert_eq!(
        parse(&["start", "--title", "Planning", "--room", "--yes", "--json"]),
        Ok(Order::Start {
            title: "Planning".into(),
            room: true,
            yes: true,
            json: true,
            every: None
        })
    );
    assert_eq!(
        parse(&words("start")),
        Ok(Order::Start {
            title: String::new(),
            room: false,
            yes: false,
            json: false,
            every: None
        })
    );
    assert_eq!(parse(&words("pause")), Ok(Order::Pause));
    assert_eq!(parse(&words("resume")), Ok(Order::Resume));
    assert_eq!(
        parse(&words("stop --wait --json")),
        Ok(Order::Stop {
            wait: true,
            json: true
        })
    );
    assert_eq!(
        parse(&words("status --json")),
        Ok(Order::Status { json: true })
    );
    for wrong in [
        "",
        "dance",
        "start --title",
        "pause --json",
        "status --wait",
        "stop --room",
        "start Planning",
    ] {
        assert!(parse(&words(wrong)).is_err(), "{wrong}");
    }
}

/// An input that fails the test if anything reads it.
struct Untouched;

impl Read for Untouched {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("the input was read");
    }
}

impl BufRead for Untouched {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        panic!("the input was read");
    }

    fn consume(&mut self, _: usize) {}
}

#[test]
fn start_with_no_terminal_and_no_yes_is_refused_at_once_without_reading_the_input() {
    let told = folder("no-terminal").join("meeting-told");
    // Even once told in a terminal: a program says it every time.
    std::fs::write(&told, "yes\n").unwrap();
    let error = consent(&told, false, None).unwrap_err();
    assert!(error.contains("--yes"), "{error}");
}

#[test]
fn start_with_yes_is_started_without_being_asked() {
    let told = folder("yes").join("meeting-told");
    let mut asked = Vec::new();
    assert_eq!(consent(&told, true, None), Ok(()));
    assert_eq!(
        consent(&told, true, Some((&mut Untouched, &mut asked))),
        Ok(())
    );
    assert!(asked.is_empty());
}

#[test]
fn in_a_terminal_it_is_asked_the_first_time_only() {
    let told = folder("terminal").join("data").join("meeting-told");
    let mut asked = Vec::new();
    let error = consent(&told, false, Some((&mut "n\n".as_bytes(), &mut asked))).unwrap_err();
    assert!(error.contains("not started"), "{error}");
    assert_eq!(String::from_utf8(asked).unwrap(), QUESTION);
    // No is not kept: asked again.
    let mut asked = Vec::new();
    assert_eq!(
        consent(&told, false, Some((&mut "y\n".as_bytes(), &mut asked))),
        Ok(())
    );
    assert_eq!(String::from_utf8(asked).unwrap(), QUESTION);
    let mut asked = Vec::new();
    assert_eq!(
        consent(&told, false, Some((&mut Untouched, &mut asked))),
        Ok(())
    );
    assert!(asked.is_empty());
}

/// A system that starts the daemon, or cannot.
struct FakeService {
    asked: Cell<usize>,
    /// The daemon it starts: it listens on the socket once started.
    socket: Option<PathBuf>,
}

impl Service for FakeService {
    fn start(&self) -> Result<(), String> {
        self.asked.set(self.asked.get() + 1);
        let Some(socket) = &self.socket else {
            return Err("the service vocaline.service could not be started: Unit not found".into());
        };
        let listener = UnixListener::bind(socket).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                // `start` looks whether the daemon answers before it asks it anything.
                if line.is_empty() {
                    continue;
                }
                assert!(line.starts_with("meeting start "), "{line}");
                (&stream)
                    .write_all(
                        b"{\"meeting\":3,\"title\":null,\"status\":\"recording\",\"started_at\":\"2026-12-31T14:00:00+01:00\",\"ended_at\":null,\"last\":0,\"behind_s\":0,\"keeps_sound\":false,\"voices_off\":null}\n",
                    )
                    .unwrap();
            }
        });
        Ok(())
    }
}

#[test]
fn no_daemon_the_system_is_asked_to_start_it() {
    let socket = folder("service").join("vocaline.sock");
    let service = FakeService {
        asked: Cell::new(0),
        socket: Some(socket.clone()),
    };
    let report = start(&socket, "{}", &service, Duration::from_secs(30)).unwrap();
    assert_eq!(report.meeting, 3);
    assert_eq!(service.asked.get(), 1);
}

#[test]
fn no_daemon_and_the_system_cannot_start_it_is_an_error_at_once() {
    let socket = folder("no-service").join("vocaline.sock");
    let service = FakeService {
        asked: Cell::new(0),
        socket: None,
    };
    let began = Instant::now();
    let error = start(&socket, "{}", &service, Duration::from_secs(30)).unwrap_err();
    assert!(error.contains("could not be started"), "{error}");
    assert!(began.elapsed() < Duration::from_secs(1));
}

#[test]
fn the_system_is_asked_for_the_package_s_user_unit() {
    let command = Systemd::command();
    assert_eq!(command.get_program(), "systemctl");
    let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(args, ["--user", "start", "vocaline.service"]);
}

#[test]
fn stop_wait_goes_on_waiting_across_a_restart_of_the_daemon() {
    // No daemon at all: the store alone says when the meeting is written.
    let path = folder("restart").join("meetings.db");
    let mut store = Store::open(&path).unwrap();
    let id = store.start_meeting("", 1_000).unwrap();
    store.set_status(id, Status::Finishing).unwrap();
    let store_path = path.clone();
    let waiting = thread::spawn(move || wait_written(&store_path, id, Duration::from_millis(5)));
    thread::sleep(Duration::from_millis(100));
    assert!(!waiting.is_finished());
    store.end_meeting(id, 2_000, Ending::Done).unwrap();
    assert_eq!(waiting.join().unwrap().unwrap().status, "done");
}

fn report(title: Option<&str>, status: &str, behind_s: u64) -> Report {
    Report {
        meeting: 12,
        title: title.map(String::from),
        status: status.into(),
        started_at: "2026-12-31T14:00:00+01:00".into(),
        ended_at: None,
        last: 44,
        behind_s,
        keeps_sound: false,
        voices_off: None,
        problems: Vec::new(),
        every: Some(Every::Minutes(10)),
    }
}

#[test]
fn a_person_reads_the_meeting_as_the_issue_shows_it() {
    let now: jiff::Timestamp = "2026-12-31T14:42:10+01:00".parse().unwrap();
    let planning = report(Some("Planning"), "recording", 6);
    assert_eq!(
        human(&planning, Shown::Started, now),
        "recording 12 \"Planning\""
    );
    let status = human(&planning, Shown::Status, now);
    let mut lines = status.lines();
    let first = lines.next().unwrap();
    assert!(
        first.starts_with("recording 12 \"Planning\" for 42 min, since "),
        "{first}"
    );
    assert_eq!(
        lines.collect::<Vec<_>>(),
        [
            "  text     6 s behind",
            "  sound    erased once written",
            "  announce every 10 min"
        ]
    );
    let kept = Report {
        keeps_sound: true,
        ..planning.clone()
    };
    let slow = Report {
        voices_off: Some("this machine is too slow".into()),
        ..planning.clone()
    };
    assert!(
        human(&slow, Shown::Status, now)
            .contains("\n  voices   not told apart: this machine is too slow")
    );
    assert!(human(&kept, Shown::Status, now).contains("\n  sound    kept\n"));
    // What goes wrong is said while it lasts, one line each, and not otherwise.
    let wrong = Report {
        problems: vec![
            "the engine of meeting 12 could not start: no model".into(),
            "the mic track ended, it is opened again".into(),
        ],
        ..planning.clone()
    };
    assert_eq!(
        human(&wrong, Shown::Status, now)
            .lines()
            .skip(4)
            .collect::<Vec<_>>(),
        [
            "  problem  the engine of meeting 12 could not start: no model",
            "  problem  the mic track ended, it is opened again"
        ]
    );
    assert!(!human(&planning, Shown::Status, now).contains("problem"));
    assert_eq!(
        human(
            &report(Some("Planning"), "finishing", 9),
            Shown::Stopped,
            now
        ),
        "finishing 12 \"Planning\": 9 s left to write"
    );
    assert_eq!(
        human(&report(None, "finishing", 0), Shown::Stopped, now),
        "finishing 12: nothing left to write"
    );
    assert_eq!(
        human(&report(None, "done", 0), Shown::Done, now),
        "done 12: 44 turns written"
    );
    assert_eq!(lasted(42), "42 s");
    assert_eq!(lasted(3 * 3600 + 5 * 60), "3 h 05 min");
}

#[test]
fn a_program_reads_one_object_and_an_error_is_one_sentence() {
    assert_eq!(read_answer(r#"{"meeting":null}"#), Ok(None));
    let line = serde_json::to_string(&report(Some("Planning"), "recording", 6)).unwrap();
    assert_eq!(
        line,
        r#"{"meeting":12,"title":"Planning","status":"recording","started_at":"2026-12-31T14:00:00+01:00","ended_at":null,"last":44,"behind_s":6,"keeps_sound":false,"voices_off":null,"problems":[],"every":"10m"}"#
    );
    assert_eq!(
        read_answer(&line),
        Ok(Some(report(Some("Planning"), "recording", 6)))
    );
    assert_eq!(
        read_answer(r#"{"error":"meeting 12 is going on"}"#),
        Err("meeting 12 is going on".into())
    );
    let mut out = Vec::new();
    show(
        &mut out,
        &report(Some("Planning"), "recording", 6),
        true,
        Shown::Status,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), format!("{line}\n"));
}

#[test]
fn the_pace_of_the_announcements_is_read_at_the_start_and_from_the_every_command() {
    assert_eq!(
        parse(&words("start --every 5m --title Planning")),
        Ok(Order::Start {
            title: "Planning".into(),
            room: false,
            yes: false,
            json: false,
            every: Some(Every::Minutes(5))
        })
    );
    assert_eq!(
        parse(&words("start --every never")),
        Ok(Order::Start {
            title: String::new(),
            room: false,
            yes: false,
            json: false,
            every: Some(Every::Never)
        })
    );
    assert_eq!(
        parse(&words("every 30m")),
        Ok(Order::Every(Every::Minutes(30)))
    );
    assert_eq!(parse(&words("every never")), Ok(Order::Every(Every::Never)));
    for wrong in [
        "every",
        "every soon",
        "every 0m",
        "every 61m",
        "every 5",
        "every 5m 6m",
        "start --every",
    ] {
        assert!(parse(&words(wrong)).is_err(), "{wrong}");
    }
    // A bad pace is refused in one sentence that says the value and what is allowed.
    let refused = parse(&words("every 90m")).unwrap_err();
    assert!(!refused.contains('\n'), "{refused}");
    assert!(
        refused.contains("\"90m\"") && refused.contains("1m to 60m, or never"),
        "{refused}"
    );
}

#[test]
fn the_status_says_the_pace_and_a_meeting_over_says_none() {
    let now: jiff::Timestamp = "2026-12-31T14:42:10+01:00".parse().unwrap();
    let never = Report {
        every: Some(Every::Never),
        ..report(None, "recording", 0)
    };
    assert!(human(&never, Shown::Status, now).ends_with("\n  announce never"));
    let over = Report {
        every: None,
        ..report(None, "done", 0)
    };
    assert!(!human(&over, Shown::Status, now).contains("announce"));
    assert_eq!(
        human(&never, Shown::Paced, now),
        "recording 12: its progress is never announced"
    );
    assert_eq!(
        human(&report(Some("Planning"), "paused", 0), Shown::Paced, now),
        "paused 12 \"Planning\": its progress is announced every 10 min"
    );
}
