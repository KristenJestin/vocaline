//! What a meeting tells the programs around it: three events, sent with bugle as `app.vocaline`
//! (docs/events.md). Vocaline knows none of those who listen.
//!
//! - `MeetingStarted` when a meeting is started: not when it goes on after a pause, nor when a
//!   daemon that died takes it up.
//! - `MeetingProgressed` every `every`, if turns were written since: from the turn after the last
//!   one announced to the last one written. A pause counts for nothing, and the pace starts again
//!   at its end, as it does when a person changes it.
//! - `MeetingEnded` once the meeting is over and everything said is in the store (a cut one too),
//!   with the number of its last turn, which the turns written since the last `MeetingProgressed`
//!   hang on.
//!
//! `described` is the list of these events for a program (`vocaline events --json`): a new one is
//! described there, and a test holds what is announced to it. bugle is called in one place, `System::emit`.
//!
//! What was said is never in an event, but the title a person gave the meeting. A program reads
//! the turns with `vocaline meeting read`.
//!
//! `bugle::emit` may wait a quarter of a second: it is called by a thread of its own (`Herald`),
//! which is only sent to, so no recording thread and no lock of the meeting waits for it.
//!
//! The last turn announced is in `meeting.json`, and is written once the event is sent, not
//! before: a daemon killed in between announces the same turns again when it is started again,
//! and no turn is left out. An event the system did not take (no bus) does not count as
//! announced either: the next one covers it.

use super::{Going, Meetings, Shared, Status, Store};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

/// Who speaks, for bugle.
pub const SOURCE: &str = "app.vocaline";

/// How often a meeting looks at whether its progress is due.
const PACE_TICK: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1_000 });

/// What announces: bugle on the session bus, or a fake in a test.
pub trait Bugle: Send + Sync {
    /// Tells `name` with `data`; an error when the system could not be told.
    fn emit(&self, name: &str, data: &Value) -> Result<(), String>;
}

/// bugle, on the session bus: the only place that calls it. Nobody listening is not an error.
pub struct System;

impl Bugle for System {
    fn emit(&self, name: &str, data: &Value) -> Result<(), String> {
        match bugle::emit(SOURCE, name, data) {
            None => Ok(()),
            Some(error) => Err(error.to_string()),
        }
    }
}

/// How often a meeting tells its progress: whole minutes from 1 to 60, or never.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Every {
    Minutes(u8),
    Never,
}

impl Every {
    /// Ten minutes.
    pub const DEFAULT: Every = Every::Minutes(10);

    /// The time between two, in milliseconds; none for never.
    fn ms(self) -> Option<i64> {
        match self {
            Every::Minutes(minutes) => Some(i64::from(minutes) * 60_000),
            Every::Never => None,
        }
    }
}

impl FromStr for Every {
    type Err = String;

    fn from_str(text: &str) -> Result<Every, String> {
        let wrong = || {
            format!(
                "{text:?} is not a pace for the announcements: say whole minutes from 1m to 60m, \
                 or never"
            )
        };
        if text == "never" {
            return Ok(Every::Never);
        }
        let digits = text.strip_suffix('m').ok_or_else(wrong)?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(wrong());
        }
        match digits.parse::<u8>() {
            Ok(minutes @ 1..=60) => Ok(Every::Minutes(minutes)),
            _ => Err(wrong()),
        }
    }
}

impl fmt::Display for Every {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Every::Minutes(minutes) => write!(out, "{minutes}m"),
            Every::Never => out.write_str("never"),
        }
    }
}

impl Serialize for Every {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Every {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Every, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// An event of a meeting, as it goes out.
#[derive(Debug, Clone, PartialEq)]
pub enum Announcement {
    Started {
        meeting: i64,
        /// Empty when none was given: a field keeps one type.
        title: String,
    },
    Progressed {
        meeting: i64,
        first: i64,
        last: i64,
    },
    Ended {
        meeting: i64,
        last: i64,
        duration_s: i64,
        cut: bool,
    },
}

impl Announcement {
    pub fn name(&self) -> &'static str {
        match self {
            Announcement::Started { .. } => "MeetingStarted",
            Announcement::Progressed { .. } => "MeetingProgressed",
            Announcement::Ended { .. } => "MeetingEnded",
        }
    }

    pub fn data(&self) -> Value {
        match self {
            Announcement::Started { meeting, title } => {
                json!({ "meeting": meeting, "title": title })
            }
            Announcement::Progressed {
                meeting,
                first,
                last,
            } => json!({ "meeting": meeting, "first": first, "last": last }),
            Announcement::Ended {
                meeting,
                last,
                duration_s,
                cut,
            } => json!({ "meeting": meeting, "last": last, "duration_s": duration_s, "cut": cut }),
        }
    }
}

impl Announcement {
    /// One of each, as a meeting really tells them.
    fn examples() -> Vec<Announcement> {
        vec![
            Announcement::Started {
                meeting: 12,
                title: "Budget review".into(),
            },
            Announcement::Progressed {
                meeting: 12,
                first: 45,
                last: 61,
            },
            Announcement::Ended {
                meeting: 12,
                last: 128,
                duration_s: 3720,
                cut: false,
            },
        ]
    }

    /// When it comes, and what each of its fields is.
    fn explained(&self) -> (&'static str, Value) {
        match self {
            Announcement::Started { .. } => (
                "A meeting has just started to be recorded.",
                json!({
                    "meeting": "the number of the meeting",
                    "title": "the title given to the meeting, empty when there is none",
                }),
            ),
            Announcement::Progressed { .. } => (
                "New lines of the meeting are written; every 10 minutes unless another pace is \
                 set, and only when there are some.",
                json!({
                    "meeting": "the number of the meeting",
                    "first": "the number of the first line written since the last announcement",
                    "last": "the number of the last line written",
                }),
            ),
            Announcement::Ended { .. } => (
                "The meeting is over and everything said is written.",
                json!({
                    "meeting": "the number of the meeting",
                    "last": "the number of the last line written, 0 when there is none",
                    "duration_s": "seconds from the start to the end, pauses included",
                    "cut": "true when the machine or the service stopping ended the meeting",
                }),
            ),
        }
    }
}

/// Everything Vocaline announces, for a program that wants to know before it listens.
#[derive(Debug, Serialize)]
pub struct Described {
    source: &'static str,
    title: &'static str,
    pub events: Vec<Event>,
    /// The command that gives what an event does not say.
    more: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub name: &'static str,
    when: &'static str,
    data: Value,
    example: Value,
}

/// The list of `vocaline events --json`: it needs no daemon and no file.
pub fn described() -> Described {
    Described {
        source: SOURCE,
        title: "Vocaline",
        events: Announcement::examples()
            .iter()
            .map(|event| {
                let (when, data) = event.explained();
                Event {
                    name: event.name(),
                    when,
                    data,
                    example: event.data(),
                }
            })
            .collect(),
        more: "vocaline meeting read <id>",
    }
}

/// Run by the herald once the event was sent: whether the system took it.
type Then = Box<dyn FnOnce(bool) + Send>;

/// The thread that announces: it is sent to and never waited for.
pub(super) struct Herald {
    send: Sender<(Announcement, Option<Then>)>,
}

impl Herald {
    fn new(port: Arc<dyn Bugle>) -> Herald {
        let (send, receive) = mpsc::channel::<(Announcement, Option<Then>)>();
        thread::spawn(move || {
            // Told once as long as the system does not take them: no meeting is a stream of
            // lines in the log.
            let failing = AtomicBool::new(false);
            for (announcement, then) in receive {
                let sent = port.emit(announcement.name(), &announcement.data());
                match &sent {
                    Err(e) if !failing.swap(true, Ordering::Relaxed) => {
                        eprintln!("vocaline: the meetings are not announced: {e}");
                    }
                    Ok(()) => failing.store(false, Ordering::Relaxed),
                    Err(_) => {}
                }
                if let Some(then) = then {
                    then(sent.is_ok());
                }
            }
        });
        Herald { send }
    }
}

/// A daemon that announces: with what, and at which pace a meeting that says none starts.
pub(super) struct Heralding {
    herald: Herald,
    every: Every,
}

/// How a meeting going on tells its progress.
pub(super) struct Pace {
    every: Every,
    /// The last turn sent in an event.
    announced: i64,
    /// The time (`Clock::now`) the next one is due.
    next_at: i64,
}

impl Pace {
    pub(super) fn every(&self) -> Every {
        self.every
    }

    fn restart(&mut self, now: i64) {
        self.next_at = self.every.ms().map_or(i64::MAX, |ms| now + ms);
    }

    /// The pace a person gives a meeting going on: it counts from now.
    fn set(&mut self, every: Every, now: i64) {
        self.every = every;
        self.restart(now);
    }

    /// The meeting goes on after a pause: what was waited before it counts for nothing.
    pub(super) fn resumed(&mut self, now: i64) {
        self.restart(now);
    }
}

impl Shared {
    /// Sends an event to the herald, if the daemon announces; never waits.
    fn announce(&self, announcement: Announcement, then: Option<Then>) {
        if let Some(heralding) = self.heralding.get() {
            // The herald lives as long as the daemon: a send that fails has nobody to tell.
            let _ = heralding.herald.send.send((announcement, then));
        }
    }

    pub(super) fn pace(&self, wanted: Option<Every>, announced: i64, now: i64) -> Pace {
        let every =
            wanted.unwrap_or_else(|| self.heralding.get().map_or(Every::Never, |h| h.every));
        let mut pace = Pace {
            every,
            announced,
            next_at: 0,
        };
        pace.restart(now);
        pace
    }

    pub(super) fn announce_started(&self, going: &Going) {
        self.announce(
            Announcement::Started {
                meeting: going.id,
                title: going.title.clone(),
            },
            None,
        );
    }
}

impl Meetings {
    /// Announces the meetings with `port`; a meeting that is given no pace tells its progress
    /// `every`. Set once, before `recover` and the first meeting.
    pub fn announce_with(&self, port: Arc<dyn Bugle>, every: Every) {
        let _ = self.shared.heralding.set(Heralding {
            herald: Herald::new(port),
            every,
        });
    }

    /// Gives the meeting going on a pace for its progress, which it keeps if the daemon dies.
    pub fn every(&self, every: Every) -> Result<super::Report, String> {
        let id = {
            let mut going = self.shared.going.lock().unwrap();
            let going = going.as_mut().ok_or(super::NO_MEETING)?;
            if going.status == Status::Finishing {
                return Err(format!("meeting {} is finishing", going.id));
            }
            going.pace.set(every, self.shared.ports.clock.now());
            going.about.every = Some(every);
            going.save();
            going.id
        };
        self.report(id)
    }

    /// Looks at the progress of the meeting every second, on a thread of its own, until it is
    /// over.
    pub(super) fn pace(&self, id: i64) {
        if self.shared.heralding.get().is_none() {
            return;
        }
        let this = self.clone();
        thread::spawn(move || {
            while this.progress(id) {
                thread::sleep(PACE_TICK);
            }
        });
    }

    /// Tells the turns written since the last announcement if it is due and there are some;
    /// false once the meeting is not the one going on any more.
    fn progress(&self, id: i64) -> bool {
        if self.dead() {
            return false;
        }
        let mut going = self.shared.going.lock().unwrap();
        let Some(going) = going.as_mut().filter(|g| g.id == id) else {
            return false;
        };
        let now = self.shared.ports.clock.now();
        // A pause, or the end, tells nothing.
        if going.status != Status::Recording || now < going.pace.next_at {
            return true;
        }
        going.pace.restart(now);
        let last = match self.shared.store().and_then(|store| {
            store
                .meeting(id)
                .map_err(|e| e.to_string())?
                .map(|meeting| meeting.last)
                .ok_or_else(|| format!("there is no meeting {id}"))
        }) {
            Ok(last) => last,
            Err(e) => {
                eprintln!("vocaline: the progress of meeting {id} cannot be read: {e}");
                return true;
            }
        };
        let first = going.pace.announced + 1;
        if last < first {
            return true;
        }
        going.pace.announced = last;
        let this = self.clone();
        self.shared.announce(
            Announcement::Progressed {
                meeting: id,
                first,
                last,
            },
            Some(Box::new(move |taken| this.noted(id, last, taken))),
        );
        true
    }

    /// What the herald did with the turns up to `last`: the disk says so only if the system took
    /// them; if it did not, they are told again by the next one.
    fn noted(&self, id: i64, last: i64, taken: bool) {
        // A daemon that died writes nothing more.
        if self.dead() {
            return;
        }
        let mut going = self.shared.going.lock().unwrap();
        let Some(going) = going.as_mut().filter(|g| g.id == id) else {
            return;
        };
        if taken {
            going.about.announced = going.about.announced.max(last);
            going.save();
        } else {
            going.pace.announced = going.about.announced;
        }
    }

    /// The meeting is over and everything said is in the store, `how` it ended.
    pub(super) fn announce_ended(&self, store: &Store, id: i64, cut: bool) {
        if self.shared.heralding.get().is_none() {
            return;
        }
        match store.meeting(id) {
            Ok(Some(meeting)) => {
                let ended = meeting.ended_at.unwrap_or(meeting.started_at);
                self.shared.announce(
                    Announcement::Ended {
                        meeting: id,
                        last: meeting.last,
                        duration_s: ((ended - meeting.started_at) / 1000).max(0),
                        cut,
                    },
                    None,
                );
            }
            Ok(None) => {}
            Err(e) => eprintln!("vocaline: the end of meeting {id} cannot be announced: {e}"),
        }
    }
}
