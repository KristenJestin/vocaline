//! `vocaline meeting …`: the commands that start, pause, resume, stop and show a meeting.
//!
//! The command never records: it hands the order to the daemon, which the system runs
//! (`vocaline.service`), and ends. What launched it can be closed, the meeting goes on.

use crate::config::Dirs;
use crate::meeting::{Every, Report};
use crate::meeting_read;
use crate::meeting_store::Store;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

/// How long `start` waits for the service it asked the system to start.
const SERVICE_WAIT: Duration = Duration::from_secs(5);

/// How often `stop --wait` looks at the store.
const WAIT_STEP: Duration = Duration::from_millis(200);

const QUESTION: &str = "Everyone in this meeting must be told that it is recorded.\n\
                        Have you told them? This is asked only once. [y/N] ";

const NOT_TOLD: &str = "everyone in the meeting must be told that it is recorded: once they \
                        have been, start it with --yes";

#[derive(Debug, Clone, PartialEq)]
pub enum Order {
    Start {
        title: String,
        room: bool,
        yes: bool,
        json: bool,
        every: Option<Every>,
    },
    Pause,
    Resume,
    Stop {
        wait: bool,
        json: bool,
    },
    Status {
        json: bool,
    },
    /// How often the progress of the meeting going on is announced.
    Every(Every),
    /// `list`, `read`, `export`, `name` and `delete`: they read the store, not the daemon.
    Reading(meeting_read::Order),
}

/// The words after `meeting`.
pub fn parse(words: &[&str]) -> Result<Order, String> {
    let (verb, mut rest) = words.split_first().ok_or("meeting: expected a command")?;
    if matches!(*verb, "list" | "read" | "export" | "name" | "delete") {
        return meeting_read::parse(verb, rest).map(Order::Reading);
    }
    if *verb == "every" {
        return match rest {
            [pace] => pace.parse().map(Order::Every),
            _ => Err("meeting every: expected a pace, such as 10m or never".into()),
        };
    }
    let mut title = String::new();
    let mut every = None;
    let (mut room, mut yes, mut json, mut wait) = (false, false, false, false);
    while let Some((word, after)) = rest.split_first() {
        rest = after;
        match (*verb, *word) {
            ("start", "--title") => {
                let (given, after) = rest.split_first().ok_or("--title wants a title")?;
                title = given.to_string();
                rest = after;
            }
            ("start", "--every") => {
                let (given, after) = rest.split_first().ok_or("--every wants a pace")?;
                every = Some(given.parse()?);
                rest = after;
            }
            ("start", "--room") => room = true,
            ("start", "--yes") => yes = true,
            ("start" | "stop" | "status", "--json") => json = true,
            ("stop", "--wait") => wait = true,
            _ => return Err(format!("meeting {verb}: unexpected {word:?}")),
        }
    }
    match *verb {
        "start" => Ok(Order::Start {
            title,
            room,
            yes,
            json,
            every,
        }),
        "pause" => Ok(Order::Pause),
        "resume" => Ok(Order::Resume),
        "stop" => Ok(Order::Stop { wait, json }),
        "status" => Ok(Order::Status { json }),
        _ => Err(format!("unknown command: meeting {verb}")),
    }
}

/// What starts the daemon when it does not run: the system, never this command, whose end
/// would take it along.
pub trait Service {
    fn start(&self) -> Result<(), String>;
}

/// The package's user unit.
pub struct Systemd;

impl Systemd {
    fn command() -> Command {
        let mut command = Command::new("systemctl");
        command.args(["--user", "start", "vocaline.service"]);
        command
    }
}

impl Service for Systemd {
    fn start(&self) -> Result<(), String> {
        let output = Systemd::command()
            .output()
            .map_err(|e| format!("systemctl could not be run: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "the service vocaline.service could not be started: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

pub fn run(order: Order, dirs: &Dirs, out: &mut impl Write) -> Result<(), String> {
    let socket = dirs.socket();
    match order {
        Order::Reading(order) => meeting_read::run(order, dirs, out),
        Order::Start {
            title,
            room,
            yes,
            json,
            every,
        } => {
            let stdin = io::stdin();
            let terminal = stdin.is_terminal();
            let mut input = stdin.lock();
            let mut asking = io::stderr();
            consent(
                &dirs.meeting_told_file(),
                yes,
                terminal.then_some((
                    &mut input as &mut dyn BufRead,
                    &mut asking as &mut dyn Write,
                )),
            )?;
            let mut ask = serde_json::json!({ "title": title, "room": room });
            if let Some(every) = every {
                ask["every"] = every.to_string().into();
            }
            let report = start(&socket, &ask.to_string(), &Systemd, SERVICE_WAIT)?;
            show(out, &report, json, Shown::Started)
        }
        Order::Every(every) => show(
            out,
            &order_daemon(&socket, &format!("every {every}"))?,
            false,
            Shown::Paced,
        ),
        Order::Pause => show(out, &order_daemon(&socket, "pause")?, false, Shown::Started),
        Order::Resume => show(
            out,
            &order_daemon(&socket, "resume")?,
            false,
            Shown::Started,
        ),
        Order::Stop { wait, json } => {
            let report = order_daemon(&socket, "stop")?;
            if !wait {
                return show(out, &report, json, Shown::Stopped);
            }
            if !json {
                show(out, &report, false, Shown::Stopped)?;
            }
            let done = wait_written(&dirs.meetings_file(), report.meeting, WAIT_STEP)?;
            show(out, &done, json, Shown::Done)
        }
        Order::Status { json } => {
            let report = ask(&socket, "meeting status")?;
            match (report, json) {
                (None, true) => writeln!(out, r#"{{"meeting":null}}"#),
                (None, false) => writeln!(out, "no meeting is going on"),
                (Some(report), json) => return show(out, &report, json, Shown::Status),
            }
            .map_err(|e| e.to_string())
        }
    }
}

/// Whether the people recorded have been told. Without a terminal it never asks nor reads:
/// `--yes` says it, every time. In a terminal it asks until the answer is yes, then never again.
pub fn consent(
    told: &Path,
    yes: bool,
    terminal: Option<(&mut dyn BufRead, &mut dyn Write)>,
) -> Result<(), String> {
    if yes {
        return Ok(());
    }
    let Some((input, output)) = terminal else {
        return Err(NOT_TOLD.into());
    };
    if told.exists() {
        return Ok(());
    }
    output
        .write_all(QUESTION.as_bytes())
        .and_then(|()| output.flush())
        .map_err(|e| e.to_string())?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|e| e.to_string())?;
    if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return Err("not started: tell everyone in the meeting that it is recorded first".into());
    }
    if let Some(folder) = told.parent() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    }
    std::fs::write(told, "yes\n").map_err(|e| format!("{}: {e}", told.display()))
}

/// Starts a meeting, the daemon first if it does not run.
pub fn start(
    socket: &Path,
    wanted: &str,
    service: &dyn Service,
    wait: Duration,
) -> Result<Report, String> {
    if UnixStream::connect(socket).is_err() {
        service.start()?;
        let deadline = Instant::now() + wait;
        while UnixStream::connect(socket).is_err() {
            if Instant::now() > deadline {
                return Err(format!(
                    "the service vocaline.service was started but does not answer on {}",
                    socket.display()
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    ask(socket, &format!("meeting start {wanted}"))?.ok_or_else(|| "no meeting was started".into())
}

fn order_daemon(socket: &Path, verb: &str) -> Result<Report, String> {
    ask(socket, &format!("meeting {verb}"))?.ok_or_else(|| "no meeting is going on".into())
}

/// The meeting the daemon answers with; none for `{"meeting":null}`.
fn ask(socket: &Path, line: &str) -> Result<Option<Report>, String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| {
        format!(
            "no daemon on {} ({e}); start it with `systemctl --user start vocaline.service`",
            socket.display()
        )
    })?;
    writeln!(stream, "{line}").map_err(|e| e.to_string())?;
    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    read_answer(&answer)
}

fn read_answer(line: &str) -> Result<Option<Report>, String> {
    let unexpected = || format!("unexpected answer from the daemon: {line:?}");
    let value: serde_json::Value = serde_json::from_str(line).map_err(|_| unexpected())?;
    if let Some(error) = value.get("error").and_then(|e| e.as_str()) {
        return Err(error.into());
    }
    if value.get("meeting").is_some_and(|m| m.is_null()) {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|_| unexpected())
}

/// Waits until every turn of the meeting is in the store, which the store tells by itself: the
/// wait goes on across a restart of the daemon.
pub fn wait_written(store: &Path, meeting: i64, step: Duration) -> Result<Report, String> {
    loop {
        let found = Store::open(store)
            .and_then(|store| store.meeting(meeting))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("there is no meeting {meeting}"))?;
        if !found.status.is_going() {
            return Ok(Report::of(&found, 0, None));
        }
        thread::sleep(step);
    }
}

#[derive(Clone, Copy)]
enum Shown {
    Started,
    Stopped,
    Done,
    Status,
    Paced,
}

fn show(out: &mut impl Write, report: &Report, json: bool, shown: Shown) -> Result<(), String> {
    let text = if json {
        serde_json::to_string(report).expect("a report serialises")
    } else {
        human(report, shown, jiff::Timestamp::now())
    };
    writeln!(out, "{text}").map_err(|e| e.to_string())
}

fn human(report: &Report, shown: Shown, now: jiff::Timestamp) -> String {
    let name = match &report.title {
        Some(title) => format!("{} {} {title:?}", report.status, report.meeting),
        None => format!("{} {}", report.status, report.meeting),
    };
    match shown {
        Shown::Started => name,
        Shown::Stopped if report.behind_s == 0 => format!("{name}: nothing left to write"),
        Shown::Stopped => format!("{name}: {} s left to write", report.behind_s),
        Shown::Done => format!("{name}: {} turns written", report.last),
        Shown::Paced => match report.every {
            Some(Every::Minutes(minutes)) => {
                format!("{name}: its progress is announced every {minutes} min")
            }
            _ => format!("{name}: its progress is never announced"),
        },
        Shown::Status => {
            let started: Option<jiff::Timestamp> = report.started_at.parse().ok();
            let since = started.map_or(String::new(), |started| {
                let local = started.to_zoned(jiff::tz::TimeZone::system());
                format!(
                    " for {}, since {}",
                    lasted((now.as_second() - started.as_second()).max(0)),
                    local.strftime("%H:%M")
                )
            });
            let sound = if report.keeps_sound {
                "kept"
            } else {
                "erased once written"
            };
            let voices = report.voices_off.as_ref().map_or(String::new(), |why| {
                format!("\n  voices   not told apart: {why}")
            });
            let announced = match report.every {
                Some(Every::Minutes(minutes)) => format!("\n  announce every {minutes} min"),
                Some(Every::Never) => "\n  announce never".to_string(),
                None => String::new(),
            };
            let problems: String = report
                .problems
                .iter()
                .map(|problem| format!("\n  problem  {problem}"))
                .collect();
            format!(
                "{name}{since}\n  text     {} s behind\n  sound    {sound}{voices}{announced}{problems}",
                report.behind_s
            )
        }
    }
}

pub fn lasted(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        _ => format!("{} h {:02} min", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests;
