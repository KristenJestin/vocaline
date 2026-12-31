//! The meetings, kept in one SQLite file: `$XDG_DATA_HOME/vocaline/meetings.db`.
//!
//! The file is the only thing kept of a meeting; Markdown and JSON are ways of showing it. The
//! daemon writes (#66) while the command line reads, and may name a voice (#67), so every write
//! is one immediate transaction: a turn gets its number in the transaction that writes it, and
//! a reader, who sees only what is committed, never sees turn 45 before turn 44.
//!
//! Every `Store` is one connection, and a connection belongs to one thread: each program, each
//! thread, opens its own. Times are milliseconds since the Unix epoch, UTC.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "nothing uses the store until the daemon (#66) and the command line (#67) do"
    )
)]

use crate::stats::count_words;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::fmt;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a write waits for another one before it gives up: nobody waits long, and nobody
/// gets an error for it.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A change of the schema.
#[derive(Debug, Clone, Copy)]
struct Change {
    sql: &'static str,
    /// It does not only add: it removes or renames something, or adds what an earlier version
    /// cannot write around. An earlier version then refuses the file.
    breaking: bool,
}

impl Change {
    /// A change that only adds.
    const fn adds(sql: &'static str) -> Change {
        Change {
            sql,
            breaking: false,
        }
    }
}

/// What a file says of its schema, kept in `user_version`: the low 16 bits count the changes run
/// on it, the bits above are the least number of changes a version must know to open it.
///
/// The second number is 0 while every change only added, so the file has the number it would
/// have had with a count alone. A version that finds a file with more changes than it knows
/// opens it as it is, and never writes either number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Version {
    changes: i64,
    needs: i64,
}

impl Version {
    fn unpack(user_version: i64) -> Version {
        Version {
            changes: user_version & 0xFFFF,
            needs: user_version >> 16,
        }
    }

    fn pack(self) -> i64 {
        (self.needs << 16) | self.changes
    }
}

/// The schema, one entry per change: a file has had as many run on it as its version says. A
/// change to the schema is a new entry at the end, never an edit.
///
/// **A change only adds**: a table, or a column that may be empty or has a default. It removes
/// and renames nothing, and it adds no value to a column that lists them (`status`, `kind`),
/// which would be a new `CHECK`. An earlier version then goes on reading and writing a file a
/// newer one has changed, and leaves what it added. So every query names its columns.
///
/// A change that cannot be like that is marked `breaking`: the file then says that no version
/// that does not know it may open it, and the version that does not know it refuses the file
/// in a sentence, without touching it. Such a change is a decision of its own, never an
/// accident of a feature.
const MIGRATIONS: &[Change] = &[
    Change::adds(
        "
    CREATE TABLE meeting (
        -- AUTOINCREMENT: a number is never given again, even after a deletion.
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        title      TEXT    NOT NULL DEFAULT '',
        started_at INTEGER NOT NULL,
        ended_at   INTEGER,
        status     TEXT    NOT NULL
                   CHECK (status IN ('recording', 'paused', 'finishing', 'done', 'cut')),
        audio_path TEXT
    );

    -- A person is a name, and nothing else.
    CREATE TABLE person (
        id   INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE
    );

    CREATE TABLE voice (
        id         INTEGER PRIMARY KEY,
        meeting_id INTEGER NOT NULL REFERENCES meeting (id) ON DELETE CASCADE,
        number     INTEGER NOT NULL,
        person_id  INTEGER REFERENCES person (id),
        UNIQUE (meeting_id, number)
    );
    CREATE INDEX voice_person ON voice (person_id);

    CREATE TABLE turn (
        meeting_id INTEGER NOT NULL REFERENCES meeting (id) ON DELETE CASCADE,
        n          INTEGER NOT NULL,
        kind       TEXT    NOT NULL CHECK (kind IN ('speech', 'pause', 'missed')),
        started_at INTEGER NOT NULL,
        ended_at   INTEGER NOT NULL,
        voice_id   INTEGER REFERENCES voice (id),
        text       TEXT    NOT NULL,
        PRIMARY KEY (meeting_id, n)
    ) WITHOUT ROWID;
",
    ),
    Change::adds(
        "
    -- The track a piece of speech was heard on (`mic`, `computer`): one piece may now be
    -- written as several turns of several voices. None for a pause or a gap.
    ALTER TABLE turn ADD COLUMN track TEXT;
",
    ),
];

/// What is wrong, in a sentence that is good to show as it is.
#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    Io(io::Error),
    /// The file was changed by a newer Vocaline in a way this one cannot read around.
    Newer {
        needs: i64,
        known: i64,
    },
    /// A meeting goes on: only one at a time, and a meeting that goes on is not deleted.
    MeetingGoing(i64),
    NoMeeting(i64),
    /// The meeting is over (or there is none): its status no longer changes.
    NotGoing(i64),
    NoVoice {
        meeting: i64,
        number: i64,
    },
    EmptyName,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sqlite(e) => write!(f, "the meetings file failed: {e}"),
            Error::Io(e) => write!(f, "the meetings file cannot be opened: {e}"),
            Error::Newer { needs, known } => write!(
                f,
                "the meetings file was changed by a newer Vocaline (it needs schema {needs}, this \
                 one knows {known}): update Vocaline to use it"
            ),
            Error::MeetingGoing(id) => write!(f, "meeting {id} is going on"),
            Error::NoMeeting(id) => write!(f, "there is no meeting {id}"),
            Error::NotGoing(id) => write!(f, "meeting {id} is not going on"),
            Error::NoVoice { meeting, number } => {
                write!(f, "meeting {meeting} has no voice {number}")
            }
            Error::EmptyName => f.write_str("a name cannot be empty"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Error {
        Error::Sqlite(e)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Recording,
    Paused,
    /// Stopped, and what is left is being written.
    Finishing,
    Done,
    /// Ended because the machine or the service stopped, not by `stop`.
    Cut,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Recording => "recording",
            Status::Paused => "paused",
            Status::Finishing => "finishing",
            Status::Done => "done",
            Status::Cut => "cut",
        }
    }

    /// The meeting is not over.
    pub fn is_going(self) -> bool {
        !matches!(self, Status::Done | Status::Cut)
    }
}

impl FromSql for Status {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Status> {
        Ok(match value.as_str()? {
            "recording" => Status::Recording,
            "paused" => Status::Paused,
            "finishing" => Status::Finishing,
            "done" => Status::Done,
            "cut" => Status::Cut,
            other => return Err(FromSqlError::Other(format!("status {other:?}").into())),
        })
    }
}

/// How a meeting that goes on ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Done,
    Cut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Speech,
    Pause,
    /// Nothing was heard: the machine slept, the service restarted, the microphone was gone.
    Missed,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Speech => "speech",
            Kind::Pause => "pause",
            Kind::Missed => "missed",
        }
    }
}

impl FromSql for Kind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Kind> {
        Ok(match value.as_str()? {
            "speech" => Kind::Speech,
            "pause" => Kind::Pause,
            "missed" => Kind::Missed,
            other => return Err(FromSqlError::Other(format!("kind {other:?}").into())),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Meeting {
    pub id: i64,
    /// Empty when none was given.
    pub title: String,
    pub started_at: i64,
    /// None while it goes on.
    pub ended_at: Option<i64>,
    pub status: Status,
    /// None unless the sound is kept.
    pub audio_path: Option<PathBuf>,
    /// The number of the last turn written: 0 before the first.
    pub last: i64,
}

/// A voice of a meeting. Its `number` is what people see (0 is `Me`); its `id` is what a turn
/// is written with.
#[derive(Debug, Clone, PartialEq)]
pub struct Voice {
    pub id: i64,
    pub number: i64,
    /// The name of the person it was given to, if any.
    pub name: Option<String>,
}

/// A turn, as the daemon gives it: it has no number yet.
#[derive(Debug, Clone, PartialEq)]
pub struct NewTurn {
    pub kind: Kind,
    pub started_at: i64,
    pub ended_at: i64,
    /// The `id` of a voice of the same meeting; none for a pause, a gap, or a voice not known.
    pub voice: Option<i64>,
    pub text: String,
}

/// A turn, as it is read.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// Counts from 1 in each meeting and never changes.
    pub n: i64,
    pub kind: Kind,
    pub started_at: i64,
    pub ended_at: i64,
    /// The `number` of its voice.
    pub voice: Option<i64>,
    /// The name given to that voice, as it is now.
    pub name: Option<String>,
    pub text: String,
}

/// Which turns to read: those written after turn `after`, that began at `from` or later and
/// before `to`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Window {
    pub after: i64,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// In the order they were written.
    pub turns: Vec<Turn>,
    /// The answer was cut at the limit: ask again from the number of its last turn.
    pub more: bool,
}

pub struct Store {
    connection: Connection,
}

/// The persons no voice names any more: a person lives as long as a voice names it.
const DROP_UNNAMED_PEOPLE: &str =
    "DELETE FROM person WHERE id NOT IN (SELECT person_id FROM voice WHERE person_id IS NOT NULL)";

const MEETING_COLUMNS: &str = "m.id, m.title, m.started_at, m.ended_at, m.status, m.audio_path,
    COALESCE((SELECT MAX(n) FROM turn WHERE meeting_id = m.id), 0)";

fn meeting_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Meeting> {
    Ok(Meeting {
        id: row.get(0)?,
        title: row.get(1)?,
        started_at: row.get(2)?,
        ended_at: row.get(3)?,
        status: row.get(4)?,
        audio_path: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
        last: row.get(6)?,
    })
}

impl Store {
    /// Opens the store, making it (private to its owner) if it does not exist, and bringing it
    /// up to date if it is older. A newer one is opened as it is, unless it was changed in a way
    /// this version cannot read around: it is then refused.
    pub fn open(path: &Path) -> Result<Store, Error> {
        Store::open_with(path, MIGRATIONS)
    }

    fn open_with(path: &Path, steps: &[Change]) -> Result<Store, Error> {
        if let Some(folder) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder)?;
        }
        // Made private before SQLite writes a byte in it, so it is never readable by others, not
        // even for an instant. SQLite gives its -wal and -shm files the mode of this one.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let connection = Connection::open(path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        // WAL: a reader does not wait for the writer, nor the writer for a reader.
        connection.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        // FULL: a write that returned is on the disk, so it survives the power going.
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        // What is deleted is overwritten, not only forgotten: these are people's words.
        connection.pragma_update(None, "secure_delete", true)?;
        let mut store = Store { connection };
        store.migrate(steps)?;
        Ok(store)
    }

    fn migrate(&mut self, steps: &[Change]) -> Result<(), Error> {
        let known = steps.len() as i64;
        let version = |connection: &Connection| -> rusqlite::Result<Version> {
            Ok(Version::unpack(connection.pragma_query_value(
                None,
                "user_version",
                |row| row.get(0),
            )?))
        };
        let refused = |found: Version| Error::Newer {
            needs: found.needs,
            known,
        };
        let found = version(&self.connection)?;
        if found.needs > known {
            return Err(refused(found));
        }
        if found.changes >= known {
            return Ok(());
        }
        let tx = self.write()?;
        // Another program may have done it while this one waited for the lock.
        let found = version(&tx)?;
        if found.needs > known {
            return Err(refused(found));
        }
        if found.changes >= known {
            return Ok(());
        }
        let mut now = Version {
            changes: known,
            ..found
        };
        for (n, step) in (found.changes..).zip(&steps[found.changes as usize..]) {
            tx.execute_batch(step.sql)?;
            if step.breaking {
                now.needs = n + 1;
            }
        }
        tx.pragma_update(None, "user_version", now.pack())?;
        Ok(tx.commit()?)
    }

    /// A write: it takes the lock at once, and waits for it, instead of starting as a reader and
    /// failing when it wants to write.
    fn write(&mut self) -> rusqlite::Result<Transaction<'_>> {
        self.connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }

    // What the daemon writes (#66).

    /// Starts a meeting, `Recording`. Refused while another one goes on.
    pub fn start_meeting(&mut self, title: &str, now: i64) -> Result<i64, Error> {
        let tx = self.write()?;
        if let Some(going) = going(&tx)? {
            return Err(Error::MeetingGoing(going.id));
        }
        tx.execute(
            "INSERT INTO meeting (title, started_at, status) VALUES (?1, ?2, ?3)",
            params![title, now, Status::Recording.as_str()],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// `Recording`, `Paused` or `Finishing`, for a meeting that goes on. A meeting is ended by
    /// `end_meeting`.
    pub fn set_status(&mut self, meeting: i64, status: Status) -> Result<(), Error> {
        assert!(status.is_going(), "a meeting is ended with end_meeting");
        self.update_going(meeting, status, None)
    }

    /// Ends a meeting that goes on, at the time given (the last sound of a cut one).
    pub fn end_meeting(&mut self, meeting: i64, at: i64, how: Ending) -> Result<(), Error> {
        let status = match how {
            Ending::Done => Status::Done,
            Ending::Cut => Status::Cut,
        };
        self.update_going(meeting, status, Some(at))
    }

    fn update_going(
        &mut self,
        meeting: i64,
        status: Status,
        ended_at: Option<i64>,
    ) -> Result<(), Error> {
        let changed = self.connection.execute(
            "UPDATE meeting SET status = ?2, ended_at = ?3
             WHERE id = ?1 AND status IN ('recording', 'paused', 'finishing')",
            params![meeting, status.as_str(), ended_at],
        )?;
        if changed == 0 {
            return Err(Error::NotGoing(meeting));
        }
        Ok(())
    }

    /// The folder where the sound of a meeting is kept, when it is.
    pub fn set_audio_path(&mut self, meeting: i64, path: &Path) -> Result<(), Error> {
        let path = path.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "the sound's path is not UTF-8")
        })?;
        let changed = self.connection.execute(
            "UPDATE meeting SET audio_path = ?2 WHERE id = ?1",
            params![meeting, path],
        )?;
        if changed == 0 {
            return Err(Error::NoMeeting(meeting));
        }
        Ok(())
    }

    /// The `id` of the voice of a meeting that has this `number`, added if it is the first time.
    pub fn voice(&mut self, meeting: i64, number: i64) -> Result<i64, Error> {
        let tx = self.write()?;
        let found = tx
            .query_row(
                "SELECT id FROM voice WHERE meeting_id = ?1 AND number = ?2",
                params![meeting, number],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = found {
            return Ok(id);
        }
        if !exists(&tx, meeting)? {
            return Err(Error::NoMeeting(meeting));
        }
        tx.execute(
            "INSERT INTO voice (meeting_id, number) VALUES (?1, ?2)",
            params![meeting, number],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Writes a turn, which gets its number now: the one after the last of its meeting. Gives
    /// that number, or none when a `Speech` has no word, which is not written.
    pub fn add_turn(&mut self, meeting: i64, turn: &NewTurn) -> Result<Option<i64>, Error> {
        Ok(self
            .write_turns(meeting, None, std::slice::from_ref(turn))?
            .first()
            .copied())
    }

    /// Writes the turns of one piece heard on `track`, in one transaction: all of them, in
    /// order, or none. Gives their numbers; a `Speech` with no word is not written.
    pub fn add_turns(
        &mut self,
        meeting: i64,
        track: &str,
        turns: &[NewTurn],
    ) -> Result<Vec<i64>, Error> {
        self.write_turns(meeting, Some(track), turns)
    }

    fn write_turns(
        &mut self,
        meeting: i64,
        track: Option<&str>,
        turns: &[NewTurn],
    ) -> Result<Vec<i64>, Error> {
        let turns: Vec<&NewTurn> = turns
            .iter()
            .filter(|turn| turn.kind != Kind::Speech || count_words(&turn.text) > 0)
            .collect();
        if turns.is_empty() {
            return Ok(Vec::new());
        }
        // The numbers are read and used in one transaction that holds the write lock, so two
        // turns never get the same one, and a turn is visible only with all those before it.
        let tx = self.write()?;
        let first: i64 = tx.query_row(
            "SELECT COALESCE(MAX(n), 0) + 1 FROM turn WHERE meeting_id = ?1",
            [meeting],
            |row| row.get(0),
        )?;
        if !exists(&tx, meeting)? {
            return Err(Error::NoMeeting(meeting));
        }
        let mut written = Vec::with_capacity(turns.len());
        for (n, turn) in (first..).zip(turns) {
            tx.execute(
                "INSERT INTO turn (meeting_id, n, kind, started_at, ended_at, voice_id, text, track)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    meeting,
                    n,
                    turn.kind.as_str(),
                    turn.started_at,
                    turn.ended_at,
                    turn.voice,
                    turn.text,
                    track
                ],
            )?;
            written.push(n);
        }
        tx.commit()?;
        Ok(written)
    }

    /// Whether the meeting has a turn heard on `track` that starts at `started_at`: how a daemon
    /// started again tells a piece written from one that is not (the first turn of a piece
    /// starts with it).
    pub fn has_turn(&self, meeting: i64, track: &str, started_at: i64) -> Result<bool, Error> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM turn
             WHERE meeting_id = ?1 AND track = ?2 AND started_at = ?3)",
            params![meeting, track, started_at],
            |row| row.get(0),
        )?)
    }

    /// The meeting that goes on, or that a crash left open: there is at most one.
    pub fn going(&self) -> Result<Option<Meeting>, Error> {
        going(&self.connection)
    }

    // What the command line reads and does (#67).

    pub fn meeting(&self, id: i64) -> Result<Option<Meeting>, Error> {
        Ok(self
            .connection
            .query_row(
                &format!("SELECT {MEETING_COLUMNS} FROM meeting m WHERE m.id = ?1"),
                [id],
                meeting_row,
            )
            .optional()?)
    }

    /// The last one made: the one that goes on if there is one.
    pub fn latest(&self) -> Result<Option<Meeting>, Error> {
        Ok(self
            .connection
            .query_row(
                &format!("SELECT {MEETING_COLUMNS} FROM meeting m ORDER BY m.id DESC LIMIT 1"),
                [],
                meeting_row,
            )
            .optional()?)
    }

    /// All of them, the most recent first.
    pub fn meetings(&self) -> Result<Vec<Meeting>, Error> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {MEETING_COLUMNS} FROM meeting m ORDER BY m.id DESC"
        ))?;
        Ok(statement
            .query_map([], meeting_row)?
            .collect::<Result<_, _>>()?)
    }

    /// The voices of a meeting, by number.
    pub fn voices(&self, meeting: i64) -> Result<Vec<Voice>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT v.id, v.number, p.name FROM voice v
             LEFT JOIN person p ON p.id = v.person_id
             WHERE v.meeting_id = ?1 ORDER BY v.number",
        )?;
        Ok(statement
            .query_map([meeting], |row| {
                Ok(Voice {
                    id: row.get(0)?,
                    number: row.get(1)?,
                    name: row.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    /// At most `limit` turns of a meeting that are in the window, in the order they were
    /// written. A meeting that does not exist has none.
    pub fn turns(&self, meeting: i64, window: &Window, limit: usize) -> Result<Page, Error> {
        let mut statement = self.connection.prepare(
            "SELECT t.n, t.kind, t.started_at, t.ended_at, v.number, p.name, t.text
             FROM turn t
             LEFT JOIN voice v ON v.id = t.voice_id
             LEFT JOIN person p ON p.id = v.person_id
             WHERE t.meeting_id = ?1 AND t.n > ?2
               AND (?3 IS NULL OR t.started_at >= ?3)
               AND (?4 IS NULL OR t.started_at < ?4)
             ORDER BY t.n LIMIT ?5",
        )?;
        // One more than asked, to know whether there is more.
        let mut turns: Vec<Turn> = statement
            .query_map(
                params![
                    meeting,
                    window.after,
                    window.from,
                    window.to,
                    limit as i64 + 1
                ],
                |row| {
                    Ok(Turn {
                        n: row.get(0)?,
                        kind: row.get(1)?,
                        started_at: row.get(2)?,
                        ended_at: row.get(3)?,
                        voice: row.get(4)?,
                        name: row.get(5)?,
                        text: row.get(6)?,
                    })
                },
            )?
            .collect::<Result<_, _>>()?;
        let more = turns.len() > limit;
        turns.truncate(limit);
        Ok(Page { turns, more })
    }

    /// Gives the voice of a meeting that has this `number` the name of a person. The same name
    /// is the same person, wherever it is given; two voices may have it.
    pub fn name_voice(&mut self, meeting: i64, number: i64, name: &str) -> Result<(), Error> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::EmptyName);
        }
        let tx = self.write()?;
        let voice: i64 = tx
            .query_row(
                "SELECT id FROM voice WHERE meeting_id = ?1 AND number = ?2",
                params![meeting, number],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::NoVoice { meeting, number })?;
        tx.execute("INSERT OR IGNORE INTO person (name) VALUES (?1)", [name])?;
        tx.execute(
            "UPDATE voice SET person_id = (SELECT id FROM person WHERE name = ?2) WHERE id = ?1",
            params![voice, name],
        )?;
        // The voice may have had another name before.
        tx.execute(DROP_UNNAMED_PEOPLE, [])?;
        Ok(tx.commit()?)
    }

    /// Deletes a meeting that is over, with its turns and its voices, and the persons no other
    /// meeting names. Gives the path of its kept sound, which is the caller's to remove.
    pub fn delete_meeting(&mut self, meeting: i64) -> Result<Option<PathBuf>, Error> {
        let tx = self.write()?;
        let found = tx
            .query_row(
                "SELECT status, audio_path FROM meeting WHERE id = ?1",
                [meeting],
                |row| Ok((row.get::<_, Status>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((status, audio_path)) = found else {
            return Err(Error::NoMeeting(meeting));
        };
        if status.is_going() {
            return Err(Error::MeetingGoing(meeting));
        }
        // The turns and the voices go with it (ON DELETE CASCADE).
        tx.execute("DELETE FROM meeting WHERE id = ?1", [meeting])?;
        tx.execute(DROP_UNNAMED_PEOPLE, [])?;
        tx.commit()?;
        // The words are still in the -wal file until it is emptied. A reader in the way only
        // puts that off to the next checkpoint: the meeting is deleted all the same.
        self.connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(audio_path.map(PathBuf::from))
    }
}

fn going(connection: &Connection) -> Result<Option<Meeting>, Error> {
    Ok(connection
        .query_row(
            &format!(
                "SELECT {MEETING_COLUMNS} FROM meeting m
                 WHERE m.status IN ('recording', 'paused', 'finishing')
                 ORDER BY m.id DESC LIMIT 1"
            ),
            [],
            meeting_row,
        )
        .optional()?)
}

fn exists(connection: &Connection, meeting: i64) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM meeting WHERE id = ?1)",
        [meeting],
        |row| row.get(0),
    )
}

#[cfg(test)]
mod tests;
