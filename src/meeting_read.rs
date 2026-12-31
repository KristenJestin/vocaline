//! `vocaline meeting list | read | export | name | delete`: what one does with the meetings that
//! are stored, while one goes on or long after.
//!
//! None of it needs the daemon: the commands read the store file themselves, which the daemon
//! may be writing at the same time. A reader sees only what is committed, so turn 45 is never
//! seen before turn 44, and `read --after 44` is neither a hole nor a repeat.

use crate::config::{Config, Dirs};
use crate::meeting_cli::lasted;
use crate::meeting_store::{Kind, Meeting, Status, Store, Turn, Window};
use jiff::civil::Time;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde::Serialize;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

/// How many turns an answer holds at most.
const PAGE: usize = 200;

/// How often `--follow` looks at the store.
const FOLLOW_STEP: Duration = Duration::from_millis(200);

/// What a meeting without a title is called, wherever it is shown.
const NO_TITLE: &str = "(no title)";

/// The voice that has no name and no number: the engine did not tell, or `--room` was not used
/// with a voice the engine could tell apart. A dash, so it is the same in every language.
const UNKNOWN_VOICE: &str = "-";

/// The width of the column of voices at least, which is that of `coupure`: what is shown does
/// not change width from one answer to the next while the voices are short.
const WHO_WIDTH: usize = 7;

/// A reading command, as the command line gives it.
#[derive(Debug, Clone, PartialEq)]
pub enum Order {
    List {
        json: bool,
    },
    Read(Read),
    Export {
        meeting: Option<i64>,
        path: Option<PathBuf>,
    },
    Name {
        voice: i64,
        name: String,
        meeting: Option<i64>,
    },
    Delete {
        meeting: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Read {
    /// None: the one going on, otherwise the last one.
    pub meeting: Option<i64>,
    /// Everything written after this turn; 0 is from the start.
    pub after: i64,
    /// A time of the day of the meeting.
    pub from: Option<Time>,
    pub to: Option<Time>,
    /// The last so many seconds.
    pub last: Option<i64>,
    pub follow: bool,
    pub json: bool,
}

/// The words that follow the configured language: French, or English for anything else.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Words {
    English,
    French,
}

impl Words {
    pub fn of(language: &str) -> Words {
        if language == "fr" {
            Words::French
        } else {
            Words::English
        }
    }

    fn me(self) -> &'static str {
        match self {
            Words::French => "Moi",
            Words::English => "Me",
        }
    }

    fn voice(self, number: i64) -> String {
        match self {
            Words::French => format!("Voix {number}"),
            Words::English => format!("Voice {number}"),
        }
    }

    fn pause(self) -> &'static str {
        "pause"
    }

    fn gap(self) -> &'static str {
        match self {
            Words::French => "coupure",
            Words::English => "gap",
        }
    }

    /// French puts a space before a colon.
    fn colon(self) -> &'static str {
        match self {
            Words::French => " :",
            Words::English => ":",
        }
    }
}

/// What a command needs from the machine, given rather than found so a test chooses it.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub store: PathBuf,
    pub words: Words,
    pub zone: TimeZone,
    /// Milliseconds since the Unix epoch.
    pub now: i64,
    /// Where `export` puts a file it names itself.
    pub folder: PathBuf,
    /// How often `--follow` looks at the store.
    pub step: Duration,
    /// How many turns a JSON answer holds at most.
    pub page: usize,
}

// The command line.

/// The words after `meeting <verb>`.
pub fn parse(verb: &str, words: &[&str]) -> Result<Order, String> {
    let wrong = |what: &str| format!("meeting {verb}: {what}");
    match verb {
        "list" => {
            let given = scan(verb, words, &[], &["--json"])?;
            no_more(verb, &given.positional, 0)?;
            Ok(Order::List {
                json: given.has("--json"),
            })
        }
        "read" => {
            let given = scan(
                verb,
                words,
                &["--after", "--from", "--to", "--last"],
                &["--follow", "--json"],
            )?;
            no_more(verb, &given.positional, 1)?;
            let (follow, json) = (given.has("--follow"), given.has("--json"));
            if follow && json {
                return Err(wrong(
                    "--follow is for a person; a program asks again with --after",
                ));
            }
            let time = |option| given.value(option).map(|v| clock(option, v)).transpose();
            let (from, to) = (time("--from")?, time("--to")?);
            let last = given
                .value("--last")
                .map(|v| length("--last", v))
                .transpose()?;
            if last.is_some() && (from.is_some() || to.is_some()) {
                return Err(wrong("--last cannot go with --from or --to"));
            }
            let after = match given.value("--after") {
                Some(v) => number("--after", v)?,
                None => 0,
            };
            Ok(Order::Read(Read {
                meeting: given
                    .positional
                    .first()
                    .map(|v| number("meeting", v))
                    .transpose()?,
                after,
                from,
                to,
                last,
                follow,
                json,
            }))
        }
        "export" => {
            let given = scan(verb, words, &[], &[])?;
            no_more(verb, &given.positional, 2)?;
            // A first word made of digits is a meeting; a file of that name is `./12`.
            let numbered = given
                .positional
                .first()
                .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit()));
            let (meeting, path) = match (numbered, given.positional.as_slice()) {
                (true, [meeting, path @ ..]) => (Some(number("meeting", meeting)?), path.first()),
                (false, [_, _]) => return Err(wrong("expected a meeting number, then a path")),
                (false, path) => (None, path.first()),
                (true, []) => unreachable!("a first word was found"),
            };
            Ok(Order::Export {
                meeting,
                path: path.map(PathBuf::from),
            })
        }
        "name" => {
            let given = scan(verb, words, &["--meeting"], &[])?;
            let [voice, name] = given.positional.as_slice() else {
                return Err(wrong("expected a voice number and a name"));
            };
            Ok(Order::Name {
                voice: number("voice", voice)?,
                name: name.to_string(),
                meeting: given
                    .value("--meeting")
                    .map(|v| number("--meeting", v))
                    .transpose()?,
            })
        }
        "delete" => {
            let given = scan(verb, words, &[], &[])?;
            let [meeting] = given.positional.as_slice() else {
                return Err(wrong("expected the number of the meeting to delete"));
            };
            Ok(Order::Delete {
                meeting: number("meeting", meeting)?,
            })
        }
        _ => Err(format!("unknown command: meeting {verb}")),
    }
}

/// The words of a command, sorted into what is asked with a value, what is a flag, and the rest.
struct Given<'a> {
    positional: Vec<&'a str>,
    options: Vec<(&'a str, &'a str)>,
    flags: Vec<&'a str>,
}

impl<'a> Given<'a> {
    fn has(&self, flag: &str) -> bool {
        self.flags.contains(&flag)
    }

    /// The last value given to an option.
    fn value(&self, option: &str) -> Option<&'a str> {
        self.options
            .iter()
            .rev()
            .find(|(o, _)| *o == option)
            .map(|(_, v)| *v)
    }
}

fn scan<'a>(
    verb: &str,
    mut words: &[&'a str],
    valued: &[&str],
    flags: &[&str],
) -> Result<Given<'a>, String> {
    let mut given = Given {
        positional: Vec::new(),
        options: Vec::new(),
        flags: Vec::new(),
    };
    while let Some((word, after)) = words.split_first() {
        words = after;
        if valued.contains(word) {
            let (value, after) = words
                .split_first()
                .ok_or_else(|| format!("meeting {verb}: {word} wants a value"))?;
            given.options.push((word, value));
            words = after;
        } else if flags.contains(word) {
            given.flags.push(word);
        } else if word.starts_with("--") {
            return Err(format!("meeting {verb}: unexpected {word:?}"));
        } else {
            given.positional.push(word);
        }
    }
    Ok(given)
}

fn no_more(verb: &str, positional: &[&str], most: usize) -> Result<(), String> {
    match positional.get(most) {
        Some(word) => Err(format!("meeting {verb}: unexpected {word:?}")),
        None => Ok(()),
    }
}

/// A number of a meeting, a voice or a turn: whole, and not below 0.
fn number(what: &str, text: &str) -> Result<i64, String> {
    text.parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| format!("{what}: {text:?} is not a number"))
}

/// `14:00` or `14:00:30`.
fn clock(option: &str, text: &str) -> Result<Time, String> {
    let wrong = || format!("{option}: {text:?} is not a time of the day, like 14:00 or 14:00:30");
    let parts: Vec<&str> = text.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return Err(wrong());
    }
    let part = |p: &str| -> Result<i8, String> {
        if p.is_empty() || p.len() > 2 || !p.chars().all(|c| c.is_ascii_digit()) {
            return Err(wrong());
        }
        p.parse().map_err(|_| wrong())
    };
    let seconds = parts.get(2).map_or(Ok(0), |p| part(p))?;
    Time::new(part(parts[0])?, part(parts[1])?, seconds, 0).map_err(|_| wrong())
}

/// `30s`, `5m`, `2h`, `1h30m`: in seconds.
fn length(option: &str, text: &str) -> Result<i64, String> {
    let wrong = || format!("{option}: {text:?} is not a length of time, like 90s, 5m or 1h30m");
    let (mut total, mut digits) = (0i64, String::new());
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return Err(wrong()),
        };
        let count = digits.parse::<i64>().map_err(|_| wrong())?;
        total = count
            .checked_mul(unit)
            .and_then(|seconds| total.checked_add(seconds))
            .ok_or_else(wrong)?;
        digits.clear();
    }
    if !digits.is_empty() || total == 0 {
        return Err(wrong());
    }
    Ok(total)
}

pub fn run(order: Order, dirs: &Dirs, out: &mut impl Write) -> Result<(), String> {
    let words = match order {
        Order::Name { .. } | Order::Delete { .. } => Words::English,
        _ => Words::of(&Config::load(dirs)?.engine.language),
    };
    let ctx = Ctx {
        store: dirs.meetings_file(),
        words,
        zone: TimeZone::system(),
        now: Timestamp::now().as_millisecond(),
        folder: std::env::current_dir().map_err(text)?,
        step: FOLLOW_STEP,
        page: PAGE,
    };
    match order {
        Order::List { json } => list(&ctx, json, out),
        Order::Read(ask) => read(&ctx, &ask, out),
        Order::Export { meeting, path } => export(&ctx, meeting, path.as_deref(), out),
        Order::Name {
            voice,
            name: given,
            meeting,
        } => name(&ctx, voice, &given, meeting, out),
        Order::Delete { meeting } => delete(&ctx, meeting, out),
    }
}

fn text(e: impl ToString) -> String {
    e.to_string()
}

// The store.

/// The store, when there is one: reading never makes it.
fn open(ctx: &Ctx) -> Result<Option<Store>, String> {
    if !ctx.store.exists() {
        return Ok(None);
    }
    Store::open(&ctx.store).map(Some).map_err(text)
}

/// The meeting asked for, or the one going on, otherwise the last one.
fn pick(ctx: &Ctx, wanted: Option<i64>) -> Result<(Store, Meeting), String> {
    let none = || match wanted {
        Some(id) => format!("there is no meeting {id}"),
        None => "there is no meeting".to_string(),
    };
    let store = open(ctx)?.ok_or_else(none)?;
    let meeting = match wanted {
        Some(id) => store.meeting(id),
        None => store.latest(),
    }
    .map_err(text)?
    .ok_or_else(none)?;
    Ok((store, meeting))
}

// Times.

fn zoned(ctx: &Ctx, at: i64) -> Result<jiff::Zoned, String> {
    Timestamp::from_millisecond(at)
        .map(|t| t.to_zoned(ctx.zone.clone()))
        .map_err(text)
}

fn iso(ctx: &Ctx, at: i64) -> String {
    zoned(ctx, at)
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string())
        .unwrap_or_default()
}

fn clock_of(ctx: &Ctx, at: i64) -> String {
    zoned(ctx, at)
        .map(|t| t.strftime("%H:%M:%S").to_string())
        .unwrap_or_default()
}

fn seconds_between(from: i64, to: i64) -> i64 {
    (to.saturating_sub(from).max(0) + 500) / 1000
}

/// The first moment at `time` of the day that is not before the start of the meeting: that
/// day's, or the next day's when the meeting began later in the day. A time in the minute the
/// meeting began (14:00 for a meeting that began at 14:00:30) is its start, as it reads.
fn first_after_start(ctx: &Ctx, started: i64, time: Time) -> Result<i64, String> {
    let start = zoned(ctx, started)?.datetime();
    let floor = if time.second() == 0 {
        start.with().second(0).subsec_nanosecond(0).build()
    } else {
        start.with().subsec_nanosecond(0).build()
    }
    .map_err(text)?;
    let mut wanted = start.date().to_datetime(time);
    if wanted < floor {
        wanted = wanted.checked_add(1.day()).map_err(text)?;
    }
    wanted
        .to_zoned(ctx.zone.clone())
        .map(|z| z.timestamp().as_millisecond())
        .map_err(text)
}

fn window(ctx: &Ctx, meeting: &Meeting, ask: &Read) -> Result<Window, String> {
    let (from, to) = match ask.last {
        Some(seconds) => {
            // For a meeting that goes on, now is its end; for one that is over, its end is.
            let end = match (meeting.status.is_going(), meeting.ended_at) {
                (false, Some(ended)) => ended,
                _ => ctx.now,
            };
            (Some(end.saturating_sub(seconds.saturating_mul(1000))), None)
        }
        None => {
            let time = |t: Option<Time>| {
                t.map(|t| first_after_start(ctx, meeting.started_at, t))
                    .transpose()
            };
            (time(ask.from)?, time(ask.to)?)
        }
    };
    Ok(Window {
        after: ask.after,
        from,
        to,
    })
}

// What is shown of a turn.

/// Who says a turn, or what it is.
fn who(words: Words, turn: &Turn) -> String {
    match turn.kind {
        Kind::Pause => words.pause().into(),
        Kind::Missed => words.gap().into(),
        Kind::Speech => match (&turn.name, turn.voice) {
            (Some(name), _) => one_line(name),
            (None, Some(0)) => words.me().into(),
            (None, Some(number)) => words.voice(number),
            (None, None) => UNKNOWN_VOICE.into(),
        },
    }
}

/// What a turn says: its text, or how long a pause or a gap lasted.
fn said(turn: &Turn) -> String {
    match turn.kind {
        Kind::Speech => one_line(&turn.text),
        Kind::Pause | Kind::Missed => lasted(seconds_between(turn.started_at, turn.ended_at)),
    }
}

/// A line of the screen is a line: what was said is never allowed to break it.
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

/// The columns of `read`, which a person reads: the number, the time, who, what.
struct Layout {
    number: usize,
    who: usize,
}

impl Layout {
    fn of(words: Words, turns: &[Turn], at_least: usize) -> Layout {
        Layout {
            number: turns
                .iter()
                .map(|t| t.n.to_string().len())
                .max()
                .unwrap_or(0)
                .max(at_least),
            who: turns
                .iter()
                .map(|t| who(words, t).chars().count())
                .max()
                .unwrap_or(0)
                .max(WHO_WIDTH),
        }
    }

    fn line(&self, ctx: &Ctx, turn: &Turn) -> String {
        format!(
            "{:<number$}  {}  {:<who$} {}",
            turn.n,
            clock_of(ctx, turn.started_at),
            who(ctx.words, turn),
            said(turn),
            number = self.number,
            who = self.who,
        )
    }
}

fn cut_line(meeting: &Meeting) -> String {
    format!(
        "meeting {} was cut (the machine or the service stopped)",
        meeting.id
    )
}

/// Every turn of the window, a page at a time: what a person reads is whole.
fn every_turn(
    store: &Store,
    meeting: i64,
    mut window: Window,
    page: usize,
) -> Result<Vec<Turn>, String> {
    let mut turns = Vec::new();
    loop {
        let got = store.turns(meeting, &window, page).map_err(text)?;
        if let Some(last) = got.turns.last() {
            window.after = last.n;
        }
        turns.extend(got.turns);
        if !got.more {
            return Ok(turns);
        }
    }
}

// list

#[derive(Serialize)]
struct Listed {
    meeting: i64,
    title: Option<String>,
    status: &'static str,
    started_at: String,
    ended_at: Option<String>,
    last: i64,
    voices: Vec<Named>,
}

#[derive(Serialize)]
struct Meetings {
    meetings: Vec<Listed>,
}

#[derive(Serialize)]
struct Named {
    voice: i64,
    name: Option<String>,
}

fn list(ctx: &Ctx, json: bool, out: &mut impl Write) -> Result<(), String> {
    let store = open(ctx)?;
    let meetings = store
        .as_ref()
        .map_or(Ok(Vec::new()), |s| s.meetings())
        .map_err(text)?;
    if json {
        let mut listed = Vec::new();
        for meeting in &meetings {
            let voices = store
                .as_ref()
                .expect("a meeting was found")
                .voices(meeting.id)
                .map_err(text)?;
            listed.push(Listed {
                meeting: meeting.id,
                title: (!meeting.title.is_empty()).then(|| meeting.title.clone()),
                status: meeting.status.as_str(),
                started_at: iso(ctx, meeting.started_at),
                ended_at: meeting.ended_at.map(|at| iso(ctx, at)),
                last: meeting.last,
                voices: voices
                    .into_iter()
                    .map(|v| Named {
                        voice: v.number,
                        name: v.name,
                    })
                    .collect(),
            });
        }
        let answer =
            serde_json::to_string(&Meetings { meetings: listed }).expect("a list serialises");
        return writeln!(out, "{answer}").map_err(text);
    }
    let Some(store) = store.filter(|_| !meetings.is_empty()) else {
        return writeln!(out, "no meeting").map_err(text);
    };
    let mut rows = Vec::new();
    for meeting in &meetings {
        let mut people: Vec<String> = Vec::new();
        for voice in store.voices(meeting.id).map_err(text)? {
            let label = match (voice.name, voice.number) {
                (Some(name), _) => one_line(&name),
                (None, 0) => ctx.words.me().to_string(),
                (None, number) => ctx.words.voice(number),
            };
            if !people.contains(&label) {
                people.push(label);
            }
        }
        let started = zoned(ctx, meeting.started_at)?;
        rows.push([
            meeting.id.to_string(),
            started.strftime("%Y-%m-%d %H:%M").to_string(),
            lasted(seconds_between(
                meeting.started_at,
                meeting.ended_at.unwrap_or(ctx.now),
            )),
            if meeting.title.is_empty() {
                NO_TITLE.to_string()
            } else {
                one_line(&meeting.title)
            },
            if people.is_empty() {
                UNKNOWN_VOICE.to_string()
            } else {
                people.join(", ")
            },
            // Only what is not the usual: a meeting that is over says nothing.
            if meeting.status == Status::Done {
                String::new()
            } else {
                meeting.status.as_str().to_string()
            },
        ]);
    }
    let widths: Vec<usize> = (0..6)
        .map(|c| {
            rows.iter()
                .map(|row| row[c].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        writeln!(out, "{}", line.join("  ").trim_end()).map_err(text)?;
    }
    Ok(())
}

// read

#[derive(Serialize)]
struct Answer<'a> {
    meeting: i64,
    title: Option<&'a str>,
    status: &'static str,
    last: i64,
    more: bool,
    turns: Vec<Shown>,
}

#[derive(Serialize)]
struct Shown {
    n: i64,
    kind: &'static str,
    start: String,
    end: String,
    voice: Option<i64>,
    name: Option<String>,
    text: String,
}

fn read(ctx: &Ctx, ask: &Read, out: &mut impl Write) -> Result<(), String> {
    // The meeting is read before its turns: when it is seen over, every turn is already there.
    let (store, meeting) = pick(ctx, ask.meeting)?;
    let window = window(ctx, &meeting, ask)?;
    if ask.json {
        let page = store.turns(meeting.id, &window, ctx.page).map_err(text)?;
        let answer = Answer {
            meeting: meeting.id,
            title: (!meeting.title.is_empty()).then_some(meeting.title.as_str()),
            status: meeting.status.as_str(),
            last: page.turns.last().map_or(ask.after, |t| t.n),
            more: page.more,
            turns: page
                .turns
                .iter()
                .map(|t| Shown {
                    n: t.n,
                    kind: t.kind.as_str(),
                    start: iso(ctx, t.started_at),
                    end: iso(ctx, t.ended_at),
                    voice: t.voice,
                    name: t.name.clone(),
                    text: t.text.clone(),
                })
                .collect(),
        };
        let answer = serde_json::to_string(&answer).expect("an answer serialises");
        return writeln!(out, "{answer}").map_err(text);
    }
    if ask.follow {
        return follow(ctx, &store, &meeting, window, out);
    }
    let turns = every_turn(&store, meeting.id, window, ctx.page)?;
    let layout = Layout::of(ctx.words, &turns, 0);
    for turn in &turns {
        writeln!(out, "{}", layout.line(ctx, turn)).map_err(text)?;
    }
    if meeting.status == Status::Cut {
        writeln!(out, "{}", cut_line(&meeting)).map_err(text)?;
    }
    Ok(())
}

/// Writes a line and flushes it, so what reads the other end of a pipe gets it now. False when
/// the other end is closed: nobody is reading any more.
fn emit(out: &mut impl Write, line: &str) -> Result<bool, String> {
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// Shows what is there, then each turn as it is written, until the meeting is over.
fn follow(
    ctx: &Ctx,
    store: &Store,
    first: &Meeting,
    mut window: Window,
    out: &mut impl Write,
) -> Result<(), String> {
    let mut meeting = first.clone();
    // The numbers of a meeting that goes on may grow a digit while it is shown.
    let mut layout: Option<Layout> = None;
    loop {
        let page = store.turns(meeting.id, &window, ctx.page).map_err(text)?;
        let layout = layout.get_or_insert_with(|| {
            Layout::of(
                ctx.words,
                &page.turns,
                if meeting.status.is_going() { 3 } else { 0 },
            )
        });
        for turn in &page.turns {
            if !emit(out, &layout.line(ctx, turn))? {
                return Ok(());
            }
        }
        if let Some(last) = page.turns.last() {
            window.after = last.n;
        }
        if page.more {
            continue;
        }
        if !meeting.status.is_going() {
            break;
        }
        thread::sleep(ctx.step);
        // Read before the turns of the next round: a meeting seen over has all of them.
        meeting = store
            .meeting(meeting.id)
            .map_err(text)?
            .ok_or_else(|| format!("there is no meeting {}", meeting.id))?;
    }
    if meeting.status == Status::Cut {
        emit(out, &cut_line(&meeting))?;
    }
    Ok(())
}

// export

/// Markdown is not wanted in what people said: what could turn into it is escaped.
fn plain(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in one_line(text).chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '#' | '|') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn markdown(ctx: &Ctx, meeting: &Meeting, turns: &[Turn]) -> Result<String, String> {
    let words = ctx.words;
    let title = if meeting.title.is_empty() {
        NO_TITLE.to_string()
    } else {
        plain(&meeting.title)
    };
    let started = zoned(ctx, meeting.started_at)?;
    let mut text = format!("# {title}\n{}\n", started.strftime("%Y-%m-%d %H:%M"));
    if meeting.status == Status::Cut {
        text += &format!("{}\n", cut_line(meeting));
    }
    text.push('\n');
    for turn in turns {
        let time = clock_of(ctx, turn.started_at);
        match turn.kind {
            Kind::Speech => {
                let said = plain(&turn.text);
                match who(words, turn) {
                    unknown if unknown == UNKNOWN_VOICE => text += &format!("- {time} {said}\n"),
                    who => text += &format!("- {time} {}{} {said}\n", plain(&who), words.colon()),
                }
            }
            Kind::Pause | Kind::Missed => {
                text += &format!("- {time} ({}, {})\n", who(words, turn), said(turn));
            }
        }
    }
    Ok(text)
}

/// `2026-12-31-planning`: the date the meeting began, and its title.
fn base_name(ctx: &Ctx, meeting: &Meeting) -> Result<String, String> {
    let date = zoned(ctx, meeting.started_at)?
        .strftime("%Y-%m-%d")
        .to_string();
    let mut slug = String::new();
    for c in meeting.title.chars() {
        if c.is_alphanumeric() {
            slug.extend(c.to_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.chars().take(50).collect();
    let slug = slug.trim_end_matches('-');
    Ok(if slug.is_empty() {
        format!("{date}-meeting-{}", meeting.id)
    } else {
        format!("{date}-{slug}")
    })
}

fn export(
    ctx: &Ctx,
    wanted: Option<i64>,
    path: Option<&Path>,
    out: &mut impl Write,
) -> Result<(), String> {
    let (store, meeting) = pick(ctx, wanted)?;
    let turns = every_turn(&store, meeting.id, Window::default(), ctx.page)?;
    let body = markdown(ctx, &meeting, &turns)?;
    // What people said: for its owner only, like the store it comes from.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).mode(0o600);
    let (path, mut file) = match path {
        // A path that was named is the one to write, again each time.
        Some(path) => (
            path.to_path_buf(),
            options
                .create(true)
                .truncate(true)
                .open(path)
                .map_err(|e| format!("{}: {e}", path.display()))?,
        ),
        // A name that is made up never takes the place of a file that is there.
        None => {
            let base = base_name(ctx, &meeting)?;
            options.create_new(true);
            let mut attempt = 1;
            loop {
                let name = if attempt == 1 {
                    format!("{base}.md")
                } else {
                    format!("{base}-{attempt}.md")
                };
                let path = ctx.folder.join(name);
                match options.open(&path) {
                    Ok(file) => break (path, file),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
                    Err(e) => return Err(format!("{}: {e}", path.display())),
                }
            }
        }
    };
    file.write_all(body.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    writeln!(out, "{}", path.display()).map_err(text)
}

// name, delete

fn name(
    ctx: &Ctx,
    voice: i64,
    name: &str,
    meeting: Option<i64>,
    out: &mut impl Write,
) -> Result<(), String> {
    let (mut store, meeting) = pick(ctx, meeting)?;
    store.name_voice(meeting.id, voice, name).map_err(text)?;
    writeln!(out, "voice {voice} is {}", name.trim()).map_err(text)
}

fn delete(ctx: &Ctx, meeting: i64, out: &mut impl Write) -> Result<(), String> {
    let mut store = open(ctx)?.ok_or_else(|| format!("there is no meeting {meeting}"))?;
    let sound = store.delete_meeting(meeting).map_err(text)?;
    // The store gives the path back and never removes anything: a folder already gone is as good.
    if let Some(sound) = sound {
        match std::fs::remove_dir_all(&sound) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "meeting {meeting} is deleted, but its sound {} could not be removed: {e}",
                    sound.display()
                ));
            }
        }
    }
    writeln!(out, "meeting {meeting} deleted").map_err(text)
}

#[cfg(test)]
mod tests;
