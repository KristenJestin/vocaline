use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

fn folder(name: &str) -> PathBuf {
    let folder =
        std::env::temp_dir().join(format!("vocaline-meetings-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

/// A store in a folder of its own, which does not exist yet.
fn store(name: &str) -> (Store, PathBuf) {
    let path = folder(name).join("vocaline").join("meetings.db");
    (Store::open(&path).expect("a store opens"), path)
}

/// The path of a store file whose folder exists, for the tests that open it by hand.
fn file(name: &str) -> PathBuf {
    let path = folder(name).join("meetings.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn say(at: i64, text: &str) -> NewTurn {
    NewTurn {
        kind: Kind::Speech,
        started_at: at,
        ended_at: at + 1_000,
        voice: None,
        text: text.into(),
    }
}

fn numbers(page: &Page) -> Vec<i64> {
    page.turns.iter().map(|t| t.n).collect()
}

fn all(store: &Store, meeting: i64) -> Page {
    store.turns(meeting, &Window::default(), 1_000).unwrap()
}

fn after(n: i64) -> Window {
    Window {
        after: n,
        ..Window::default()
    }
}

fn people(store: &Store) -> Vec<String> {
    let mut statement = store
        .connection
        .prepare("SELECT name FROM person ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

const T0: i64 = 1_798_725_600_000;

#[test]
fn a_store_made_from_nothing_is_private_to_its_owner() {
    let (mut store, path) = store("private");
    // A write makes the -wal and -shm files: they are as private as the file.
    let meeting = store.start_meeting("Planning", T0).unwrap();
    store.add_turn(meeting, &say(T0, "hello")).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    for suffix in ["-wal", "-shm"] {
        let mut side = path.clone().into_os_string();
        side.push(suffix);
        assert_eq!(mode(Path::new(&side)), 0o600, "{suffix}");
    }
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert!(store.going().unwrap().is_some());
}

#[test]
fn a_store_that_exists_is_opened_again_with_what_it_holds() {
    let (mut first, path) = store("reopen");
    let meeting = first.start_meeting("Planning", T0).unwrap();
    first.add_turn(meeting, &say(T0, "one")).unwrap();
    drop(first);
    let second = Store::open(&path).unwrap();
    assert_eq!(second.meeting(meeting).unwrap().unwrap().title, "Planning");
    assert_eq!(all(&second, meeting).turns.len(), 1);
}

#[test]
fn a_turn_gets_the_number_after_the_previous_one() {
    let (mut store, _) = store("numbers");
    let meeting = store.start_meeting("", T0).unwrap();
    let numbers: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|text| store.add_turn(meeting, &say(T0, text)).unwrap())
        .collect();
    assert_eq!(numbers, [Some(1), Some(2), Some(3)]);
    assert_eq!(store.meeting(meeting).unwrap().unwrap().last, 3);
}

#[test]
fn turn_numbers_count_from_one_in_each_meeting() {
    let (mut store, _) = store("two-meetings");
    let first = store.start_meeting("first", T0).unwrap();
    store.add_turn(first, &say(T0, "a")).unwrap();
    store.add_turn(first, &say(T0, "b")).unwrap();
    store.end_meeting(first, T0 + 5_000, Ending::Done).unwrap();
    let second = store.start_meeting("second", T0 + 10_000).unwrap();
    assert_eq!(store.add_turn(second, &say(T0, "c")).unwrap(), Some(1));
    assert_eq!(numbers(&all(&store, first)), [1, 2]);
    assert_eq!(numbers(&all(&store, second)), [1]);
}

#[test]
fn a_meeting_number_is_not_given_again_after_a_deletion() {
    let (mut store, _) = store("autoincrement");
    let first = store.start_meeting("first", T0).unwrap();
    store.end_meeting(first, T0 + 1, Ending::Done).unwrap();
    let second = store.start_meeting("second", T0 + 2).unwrap();
    store.end_meeting(second, T0 + 3, Ending::Done).unwrap();
    store.delete_meeting(second).unwrap();
    let third = store.start_meeting("third", T0 + 4).unwrap();
    assert!(third > second, "{third} after {second}");
}

#[test]
fn a_second_meeting_is_refused_while_one_goes_on() {
    let (mut store, _) = store("one-at-a-time");
    let first = store.start_meeting("first", T0).unwrap();
    for status in [Status::Recording, Status::Paused, Status::Finishing] {
        store.set_status(first, status).unwrap();
        assert!(matches!(
            store.start_meeting("second", T0 + 1),
            Err(Error::MeetingGoing(n)) if n == first
        ));
    }
    assert_eq!(store.meetings().unwrap().len(), 1);
}

#[test]
fn a_meeting_may_start_once_the_last_one_is_over() {
    let (mut store, _) = store("after-done");
    let first = store.start_meeting("first", T0).unwrap();
    store.end_meeting(first, T0 + 1, Ending::Cut).unwrap();
    assert!(store.start_meeting("second", T0 + 2).is_ok());
}

#[test]
fn a_meeting_has_its_status_and_its_end() {
    let (mut store, _) = store("status");
    let id = store.start_meeting("Planning", T0).unwrap();
    let meeting = store.meeting(id).unwrap().unwrap();
    assert_eq!(meeting.status, Status::Recording);
    assert_eq!(meeting.started_at, T0);
    assert_eq!(meeting.ended_at, None);
    store.set_status(id, Status::Paused).unwrap();
    assert_eq!(store.going().unwrap().unwrap().status, Status::Paused);
    store.end_meeting(id, T0 + 60_000, Ending::Cut).unwrap();
    let meeting = store.meeting(id).unwrap().unwrap();
    assert_eq!(meeting.status, Status::Cut);
    assert_eq!(meeting.ended_at, Some(T0 + 60_000));
    assert_eq!(store.going().unwrap(), None);
}

#[test]
fn a_meeting_that_is_over_cannot_go_on_again() {
    let (mut store, _) = store("over");
    let id = store.start_meeting("", T0).unwrap();
    store.end_meeting(id, T0 + 1, Ending::Done).unwrap();
    assert!(matches!(
        store.set_status(id, Status::Recording),
        Err(Error::NotGoing(n)) if n == id
    ));
    assert!(matches!(
        store.end_meeting(id, T0 + 2, Ending::Cut),
        Err(Error::NotGoing(_))
    ));
    assert!(matches!(
        store.set_status(999, Status::Paused),
        Err(Error::NotGoing(999))
    ));
}

#[test]
#[should_panic(expected = "end_meeting")]
fn a_status_that_means_over_is_not_set_without_an_end() {
    let (mut store, _) = store("set-over");
    let id = store.start_meeting("", T0).unwrap();
    let _ = store.set_status(id, Status::Done);
}

#[test]
fn the_meeting_left_open_by_a_crash_is_found_when_the_store_is_opened_again() {
    let (mut store, path) = store("crash");
    let id = store.start_meeting("Planning", T0).unwrap();
    store.set_status(id, Status::Paused).unwrap();
    store.add_turn(id, &say(T0, "before")).unwrap();
    drop(store);
    let again = Store::open(&path).unwrap();
    let left = again.going().unwrap().unwrap();
    assert_eq!((left.id, left.status, left.last), (id, Status::Paused, 1));
}

#[test]
fn a_turn_with_no_word_is_not_written() {
    let (mut store, _) = store("no-word");
    let meeting = store.start_meeting("", T0).unwrap();
    for text in ["", "   ", "?", " ... "] {
        assert_eq!(store.add_turn(meeting, &say(T0, text)).unwrap(), None);
    }
    assert_eq!(store.add_turn(meeting, &say(T0, "yes")).unwrap(), Some(1));
    assert_eq!(all(&store, meeting).turns.len(), 1);
}

#[test]
fn a_pause_and_a_gap_are_written_with_no_text_and_no_voice() {
    let (mut store, _) = store("pause");
    let meeting = store.start_meeting("", T0).unwrap();
    for kind in [Kind::Pause, Kind::Missed] {
        let turn = NewTurn {
            kind,
            started_at: T0,
            ended_at: T0 + 180_000,
            voice: None,
            text: String::new(),
        };
        assert!(store.add_turn(meeting, &turn).unwrap().is_some());
    }
    let page = all(&store, meeting);
    assert_eq!(
        page.turns.iter().map(|t| t.kind).collect::<Vec<_>>(),
        [Kind::Pause, Kind::Missed]
    );
    assert!(page.turns.iter().all(|t| t.voice.is_none()));
}

#[test]
fn a_turn_keeps_what_was_given_and_its_voice() {
    let (mut store, _) = store("round-trip");
    let meeting = store.start_meeting("", T0).unwrap();
    let voice = store.voice(meeting, 2).unwrap();
    let turn = NewTurn {
        voice: Some(voice),
        ..say(T0 + 500, "Je prends le premier.")
    };
    store.add_turn(meeting, &turn).unwrap();
    assert_eq!(
        all(&store, meeting).turns,
        [Turn {
            n: 1,
            kind: Kind::Speech,
            started_at: T0 + 500,
            ended_at: T0 + 1_500,
            voice: Some(2),
            name: None,
            text: "Je prends le premier.".into(),
        }]
    );
}

#[test]
fn a_voice_is_found_by_its_number_or_added() {
    let (mut store, _) = store("voice");
    let meeting = store.start_meeting("", T0).unwrap();
    let me = store.voice(meeting, 0).unwrap();
    let other = store.voice(meeting, 1).unwrap();
    assert_ne!(me, other);
    assert_eq!(store.voice(meeting, 0).unwrap(), me);
    let numbers: Vec<_> = store
        .voices(meeting)
        .unwrap()
        .iter()
        .map(|v| v.number)
        .collect();
    assert_eq!(numbers, [0, 1]);
}

#[test]
fn a_voice_of_one_meeting_is_not_the_voice_of_another() {
    let (mut store, _) = store("voice-per-meeting");
    let first = store.start_meeting("", T0).unwrap();
    let in_first = store.voice(first, 1).unwrap();
    store.end_meeting(first, T0 + 1, Ending::Done).unwrap();
    let second = store.start_meeting("", T0 + 2).unwrap();
    assert_ne!(store.voice(second, 1).unwrap(), in_first);
}

#[test]
fn a_voice_of_a_meeting_that_does_not_exist_is_refused() {
    let (mut store, _) = store("voice-nowhere");
    assert!(matches!(store.voice(404, 1), Err(Error::NoMeeting(404))));
}

#[test]
fn everything_after_a_turn_is_everything_written_after_it() {
    let (mut store, _) = store("after");
    let meeting = store.start_meeting("", T0).unwrap();
    for i in 0..5 {
        store.add_turn(meeting, &say(T0 + i, "word")).unwrap();
    }
    assert_eq!(
        numbers(&store.turns(meeting, &after(3), 100).unwrap()),
        [4, 5]
    );
    store.add_turn(meeting, &say(T0, "late")).unwrap();
    assert_eq!(numbers(&store.turns(meeting, &after(5), 100).unwrap()), [6]);
}

#[test]
fn nothing_after_the_last_turn_is_an_empty_answer() {
    let (mut store, _) = store("after-last");
    let meeting = store.start_meeting("", T0).unwrap();
    store.add_turn(meeting, &say(T0, "a")).unwrap();
    let empty = Page {
        turns: vec![],
        more: false,
    };
    assert_eq!(store.turns(meeting, &after(1), 100).unwrap(), empty);
    assert_eq!(store.turns(meeting, &after(50), 100).unwrap(), empty);
}

#[test]
fn an_answer_that_is_long_is_cut_and_the_rest_can_be_asked_for() {
    let (mut store, _) = store("limit");
    let meeting = store.start_meeting("", T0).unwrap();
    for _ in 0..5 {
        store.add_turn(meeting, &say(T0, "word")).unwrap();
    }
    let first = store.turns(meeting, &Window::default(), 3).unwrap();
    assert_eq!((numbers(&first), first.more), (vec![1, 2, 3], true));
    let rest = store.turns(meeting, &after(3), 3).unwrap();
    assert_eq!((numbers(&rest), rest.more), (vec![4, 5], false));
    // Exactly the limit is not "more".
    let exact = store.turns(meeting, &Window::default(), 5).unwrap();
    assert!(!exact.more);
}

#[test]
fn turns_between_two_times_are_those_that_began_in_them() {
    let (mut store, _) = store("between");
    let meeting = store.start_meeting("", T0).unwrap();
    for minute in [0, 2, 4, 6, 8] {
        store
            .add_turn(meeting, &say(T0 + minute * 60_000, "word"))
            .unwrap();
    }
    let window = Window {
        from: Some(T0 + 2 * 60_000),
        to: Some(T0 + 6 * 60_000),
        ..Window::default()
    };
    // The start is in, the end is out: two neighbouring ranges share nothing.
    assert_eq!(
        numbers(&store.turns(meeting, &window, 100).unwrap()),
        [2, 3]
    );
    let from_only = Window {
        from: Some(T0 + 6 * 60_000),
        ..Window::default()
    };
    assert_eq!(
        numbers(&store.turns(meeting, &from_only, 100).unwrap()),
        [4, 5]
    );
}

#[test]
fn turns_are_in_the_order_they_were_written_even_when_they_overlap() {
    let (mut store, _) = store("overlap");
    let meeting = store.start_meeting("", T0).unwrap();
    store
        .add_turn(meeting, &say(T0 + 5_000, "second to start"))
        .unwrap();
    store.add_turn(meeting, &say(T0, "first to start")).unwrap();
    let texts: Vec<_> = all(&store, meeting)
        .turns
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert_eq!(texts, ["second to start", "first to start"]);
}

#[test]
fn a_reader_never_sees_a_turn_before_the_one_that_precedes_it() {
    let (mut store, path) = store("reader-while-writing");
    let meeting = store.start_meeting("", T0).unwrap();
    let writer = std::thread::spawn(move || {
        for i in 0..300 {
            store.add_turn(meeting, &say(T0 + i, "word")).unwrap();
        }
    });
    let reader = Store::open(&path).unwrap();
    let mut seen = 0;
    while seen < 300 {
        // Small pages, asked again from the last number: neither a hole nor a repeat.
        let page = reader.turns(meeting, &after(seen), 7).unwrap();
        for turn in &page.turns {
            seen += 1;
            assert_eq!(turn.n, seen);
        }
    }
    writer.join().unwrap();
}

#[test]
fn a_write_waits_for_another_instead_of_failing() {
    let (mut store, path) = store("busy");
    let meeting = store.start_meeting("", T0).unwrap();
    store.add_turn(meeting, &say(T0, "one")).unwrap();
    // Another connection holds the write lock for a moment: the write waits, with no error.
    let holder = rusqlite::Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        holder.execute_batch("COMMIT").unwrap();
    });
    // A reader is not blocked by the writer at all.
    let reader = Store::open(&path).unwrap();
    assert_eq!(all(&reader, meeting).turns.len(), 1);
    assert_eq!(store.add_turn(meeting, &say(T0, "two")).unwrap(), Some(2));
    release.join().unwrap();
}

#[test]
fn two_writers_at_once_give_every_turn_its_own_number() {
    let (mut store, path) = store("two-writers");
    let meeting = store.start_meeting("", T0).unwrap();
    let mut other = Store::open(&path).unwrap();
    let thread = std::thread::spawn(move || {
        for _ in 0..100 {
            other.add_turn(meeting, &say(T0, "other")).unwrap();
        }
    });
    for _ in 0..100 {
        store.add_turn(meeting, &say(T0, "main")).unwrap();
    }
    thread.join().unwrap();
    assert_eq!(
        numbers(&all(&store, meeting)),
        (1..=200).collect::<Vec<_>>()
    );
}

#[test]
fn what_is_written_is_synced_to_the_disk_at_each_write() {
    let (store, _) = store("sync");
    let pragma = |name: &str| -> String {
        store
            .connection
            .query_row(&format!("PRAGMA {name}"), [], |row| {
                row.get::<_, rusqlite::types::Value>(0)
            })
            .map(|value| match value {
                rusqlite::types::Value::Integer(n) => n.to_string(),
                rusqlite::types::Value::Text(text) => text,
                other => format!("{other:?}"),
            })
            .unwrap()
    };
    // synchronous 2 is FULL: a commit that returned survives the power going.
    assert_eq!(pragma("synchronous"), "2");
    assert_eq!(pragma("journal_mode"), "wal");
    assert_eq!(pragma("foreign_keys"), "1");
}

/// The child of `a_writer_killed_in_the_middle_leaves_what_was_written`: it writes turns,
/// saying each number once written, until it is killed. It does nothing when run alone.
#[test]
fn killed_writer_child() {
    let Some(path) = std::env::var_os("VOCALINE_TEST_KILLED_WRITER") else {
        return;
    };
    let mut store = Store::open(Path::new(&path)).unwrap();
    let meeting = store.start_meeting("", T0).unwrap();
    loop {
        let n = store.add_turn(meeting, &say(T0, "word")).unwrap().unwrap();
        println!("written {n}");
    }
}

#[test]
fn a_writer_killed_in_the_middle_leaves_what_was_written() {
    let path = file("killed");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "meeting_store::tests::killed_writer_child",
            "--nocapture",
        ])
        .env("VOCALINE_TEST_KILLED_WRITER", &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut acknowledged = 0;
    while acknowledged < 50 {
        let line = lines.next().expect("the child writes").unwrap();
        if let Some(n) = line.strip_prefix("written ") {
            acknowledged = n.parse().unwrap();
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();

    let store = Store::open(&path).unwrap();
    let meeting = store
        .going()
        .unwrap()
        .expect("the meeting is still there")
        .id;
    let kept = numbers(&all(&store, meeting));
    assert!(
        kept.len() as i64 >= acknowledged,
        "{} < {acknowledged}",
        kept.len()
    );
    assert_eq!(kept, (1..=kept.len() as i64).collect::<Vec<_>>());
}

#[test]
fn a_name_given_twice_is_one_person() {
    let (mut store, _) = store("one-person");
    let meeting = store.start_meeting("", T0).unwrap();
    store.voice(meeting, 1).unwrap();
    store.voice(meeting, 2).unwrap();
    // The engine took one person for two voices.
    store.name_voice(meeting, 1, "Sam").unwrap();
    store.name_voice(meeting, 2, "Sam").unwrap();
    assert_eq!(people(&store), ["Sam"]);
    let names: Vec<_> = store
        .voices(meeting)
        .unwrap()
        .into_iter()
        .map(|v| v.name)
        .collect();
    assert_eq!(names, [Some("Sam".into()), Some("Sam".into())]);
}

#[test]
fn a_voice_named_in_the_middle_shows_its_name_on_every_turn_and_no_number_changes() {
    let (mut store, _) = store("name-in-the-middle");
    let meeting = store.start_meeting("", T0).unwrap();
    let voice = store.voice(meeting, 1).unwrap();
    for i in 0..3 {
        let turn = NewTurn {
            voice: Some(voice),
            ..say(T0 + i, "word")
        };
        store.add_turn(meeting, &turn).unwrap();
        if i == 0 {
            store.name_voice(meeting, 1, "Sam").unwrap();
        }
    }
    let page = all(&store, meeting);
    assert_eq!(numbers(&page), [1, 2, 3]);
    assert!(
        page.turns
            .iter()
            .all(|t| t.name.as_deref() == Some("Sam") && t.voice == Some(1))
    );
}

#[test]
fn a_voice_named_again_takes_the_new_name_and_the_old_person_goes() {
    let (mut store, _) = store("rename");
    let meeting = store.start_meeting("", T0).unwrap();
    store.voice(meeting, 1).unwrap();
    store.name_voice(meeting, 1, "Sam").unwrap();
    store.name_voice(meeting, 1, "Alex").unwrap();
    assert_eq!(
        store.voices(meeting).unwrap()[0].name.as_deref(),
        Some("Alex")
    );
    assert_eq!(people(&store), ["Alex"]);
}

#[test]
fn a_name_is_trimmed_and_not_empty() {
    let (mut store, _) = store("name-form");
    let meeting = store.start_meeting("", T0).unwrap();
    store.voice(meeting, 1).unwrap();
    assert!(matches!(
        store.name_voice(meeting, 1, "  "),
        Err(Error::EmptyName)
    ));
    store.name_voice(meeting, 1, "  Sam ").unwrap();
    assert_eq!(people(&store), ["Sam"]);
}

#[test]
fn a_voice_that_does_not_exist_cannot_be_named() {
    let (mut store, _) = store("no-voice");
    let meeting = store.start_meeting("", T0).unwrap();
    assert!(matches!(
        store.name_voice(meeting, 7, "Sam"),
        Err(Error::NoVoice { number: 7, .. })
    ));
    assert_eq!(people(&store), Vec::<String>::new());
}

/// Two meetings with voices, turns and a person each, and one person in both.
fn two_meetings(store: &mut Store) -> (i64, i64) {
    let first = store.start_meeting("first", T0).unwrap();
    for number in [0, 1, 2] {
        let voice = store.voice(first, number).unwrap();
        let turn = NewTurn {
            voice: Some(voice),
            ..say(T0, "word")
        };
        store.add_turn(first, &turn).unwrap();
    }
    store.name_voice(first, 1, "Sam").unwrap();
    store.name_voice(first, 2, "Alex").unwrap();
    store
        .set_audio_path(first, Path::new("/kept/first.opus"))
        .unwrap();
    store.end_meeting(first, T0 + 10, Ending::Done).unwrap();
    let second = store.start_meeting("second", T0 + 20).unwrap();
    store.voice(second, 1).unwrap();
    store.name_voice(second, 1, "Sam").unwrap();
    store.end_meeting(second, T0 + 30, Ending::Done).unwrap();
    (first, second)
}

#[test]
fn a_meeting_deleted_leaves_nothing_of_it() {
    let (mut store, _) = store("delete");
    let (first, second) = two_meetings(&mut store);
    store.delete_meeting(first).unwrap();
    assert_eq!(store.meeting(first).unwrap(), None);
    let count = |table: &str| -> i64 {
        store
            .connection
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE meeting_id = ?1"),
                [first],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!((count("turn"), count("voice")), (0, 0));
    // The other meeting is untouched.
    assert!(store.meeting(second).unwrap().is_some());
    assert_eq!(store.voices(second).unwrap().len(), 1);
}

#[test]
fn a_person_only_the_deleted_meeting_named_goes_and_one_named_elsewhere_stays() {
    let (mut store, _) = store("delete-people");
    let (first, _) = two_meetings(&mut store);
    assert_eq!(people(&store), ["Alex", "Sam"]);
    store.delete_meeting(first).unwrap();
    assert_eq!(people(&store), ["Sam"]);
}

#[test]
fn the_words_of_a_deleted_meeting_are_not_left_in_the_files() {
    let (mut store, path) = store("erased");
    let meeting = store.start_meeting("Planning", T0).unwrap();
    for _ in 0..200 {
        store.add_turn(meeting, &say(T0, "unmistakable")).unwrap();
    }
    store.end_meeting(meeting, T0 + 1, Ending::Done).unwrap();
    let held = |path: &Path| {
        let mut wal = path.to_path_buf().into_os_string();
        wal.push("-wal");
        [path, Path::new(&wal)].iter().any(|file| {
            let bytes = std::fs::read(file).unwrap_or_default();
            bytes.windows(12).any(|w| w == b"unmistakable")
        })
    };
    assert!(held(&path));
    store.delete_meeting(meeting).unwrap();
    assert!(!held(&path));
}

#[test]
fn deleting_a_meeting_gives_back_the_kept_sound_to_remove() {
    let (mut store, _) = store("delete-sound");
    let (first, second) = two_meetings(&mut store);
    assert_eq!(
        store.delete_meeting(first).unwrap(),
        Some(PathBuf::from("/kept/first.opus"))
    );
    assert_eq!(store.delete_meeting(second).unwrap(), None);
}

#[test]
fn a_meeting_that_goes_on_cannot_be_deleted() {
    let (mut store, _) = store("delete-going");
    let id = store.start_meeting("", T0).unwrap();
    assert!(matches!(store.delete_meeting(id), Err(Error::MeetingGoing(n)) if n == id));
    assert!(matches!(
        store.delete_meeting(404),
        Err(Error::NoMeeting(404))
    ));
    assert!(store.meeting(id).unwrap().is_some());
}

#[test]
fn the_meetings_are_listed_most_recent_first_and_the_latest_is_found() {
    let (mut store, _) = store("list");
    assert_eq!(store.latest().unwrap(), None);
    let (first, second) = two_meetings(&mut store);
    let ids: Vec<_> = store.meetings().unwrap().iter().map(|m| m.id).collect();
    assert_eq!(ids, [second, first]);
    assert_eq!(store.latest().unwrap().unwrap().id, second);
    let first = store.meeting(first).unwrap().unwrap();
    assert_eq!(first.last, 3);
    assert_eq!(first.audio_path, Some("/kept/first.opus".into()));
    assert_eq!(store.meeting(second).unwrap().unwrap().audio_path, None);
}

/// A store as the first release of the schema made it, with one meeting in it.
fn old_schema(path: &Path) {
    let mut store = Store::open_with(path, &MIGRATIONS[..1]).unwrap();
    let meeting = store.start_meeting("old", T0).unwrap();
    // As that release wrote a turn: it had no track.
    store
        .connection
        .execute(
            "INSERT INTO turn (meeting_id, n, kind, started_at, ended_at, text)
             VALUES (?1, 1, 'speech', ?2, ?2, 'kept')",
            params![meeting, T0],
        )
        .unwrap();
}

#[test]
fn an_older_schema_is_brought_up_to_date_when_it_is_opened() {
    let path = file("older");
    old_schema(&path);
    let steps = [
        MIGRATIONS[0],
        adds("ALTER TABLE meeting ADD COLUMN note TEXT"),
    ];
    let store = Store::open_with(&path, &steps).unwrap();
    let version: i64 = store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    // What was there is still there, and the new column is.
    let latest = store.latest().unwrap().unwrap();
    assert_eq!(latest.title, "old");
    assert_eq!(all(&store, latest.id).turns.len(), 1);
    store
        .connection
        .execute("UPDATE meeting SET note = 'x'", [])
        .unwrap();
}

#[test]
fn an_older_schema_is_not_brought_up_to_date_twice() {
    let path = file("older-twice");
    let steps = [
        MIGRATIONS[0],
        adds("ALTER TABLE meeting ADD COLUMN note TEXT"),
    ];
    drop(Store::open_with(&path, &steps).unwrap());
    // A second run of the ALTER would fail: duplicate column.
    assert!(Store::open_with(&path, &steps).is_ok());
}

#[test]
fn a_newer_schema_is_refused_with_a_sentence() {
    let path = file("newer");
    drop(Store::open(&path).unwrap());
    let connection = rusqlite::Connection::open(&path).unwrap();
    // Nobody can open it before change 99, and it has 99 of them.
    connection
        .pragma_update(None, "user_version", (99 << 16) | 99)
        .unwrap();
    drop(connection);
    let error = Store::open(&path).err().expect("refused");
    assert!(matches!(error, Error::Newer { needs: 99, .. }));
    let sentence = error.to_string();
    assert!(sentence.contains("newer"), "{sentence}");
    assert!(sentence.contains("99"), "{sentence}");
    assert!(!sentence.contains('\n'));
}

/// A change that only adds, as a test writes it.
fn adds(sql: &'static str) -> Change {
    Change::adds(sql)
}

/// A change that removes something, as a test writes it.
fn breaks(sql: &'static str) -> Change {
    Change {
        sql,
        breaking: true,
    }
}

/// What a third change of the schema adds to the two we have: a column and a table.
const NOTE: Change = Change::adds(
    "ALTER TABLE turn ADD COLUMN note TEXT;
     CREATE TABLE tag (id INTEGER PRIMARY KEY, label TEXT NOT NULL);",
);

fn three() -> [Change; 3] {
    [MIGRATIONS[0], MIGRATIONS[1], NOTE]
}

fn raw_version(path: &Path) -> i64 {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

/// A file made by the version that has the third change, with a meeting and a turn that has a
/// note and a tag.
fn newer_file(name: &str) -> (PathBuf, i64) {
    let path = file(name);
    let mut newer = Store::open_with(&path, &three()).unwrap();
    let meeting = newer.start_meeting("newer", T0).unwrap();
    newer.add_turns(meeting, "mic", &[say(T0, "Un.")]).unwrap();
    newer
        .connection
        .execute_batch("UPDATE turn SET note = 'kept'; INSERT INTO tag (label) VALUES ('t');")
        .unwrap();
    (path, meeting)
}

#[test]
fn a_file_with_an_added_column_is_read_and_written_by_an_earlier_version() {
    let (path, meeting) = newer_file("added-column");
    let mut earlier = Store::open(&path).unwrap();
    assert_eq!(all(&earlier, meeting).turns[0].text, "Un.");
    let written = earlier
        .add_turns(meeting, "mic", &[say(T0 + 5_000, "Deux.")])
        .unwrap();
    assert_eq!(written, [2]);
    earlier.voice(meeting, 1).unwrap();
    earlier.name_voice(meeting, 1, "Ana").unwrap();
    earlier
        .end_meeting(meeting, T0 + 9_000, Ending::Done)
        .unwrap();
    assert_eq!(all(&earlier, meeting).turns.len(), 2);
    assert_eq!(
        earlier.meeting(meeting).unwrap().unwrap().status,
        Status::Done
    );
}

#[test]
fn an_earlier_version_leaves_what_the_newer_one_added() {
    let (path, meeting) = newer_file("added-kept");
    let mut earlier = Store::open(&path).unwrap();
    earlier
        .add_turns(meeting, "mic", &[say(T0 + 5_000, "Deux.")])
        .unwrap();
    drop(earlier);
    let newer = Store::open_with(&path, &three()).unwrap();
    let note: Option<String> = newer
        .connection
        .query_row("SELECT note FROM turn WHERE n = 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(note.as_deref(), Some("kept"));
    let tags: i64 = newer
        .connection
        .query_row("SELECT COUNT(*) FROM tag", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tags, 1);
}

#[test]
fn the_newer_version_finds_the_turns_written_meanwhile() {
    let (path, meeting) = newer_file("written-meanwhile");
    let mut earlier = Store::open(&path).unwrap();
    earlier
        .add_turns(meeting, "mic", &[say(T0 + 5_000, "Deux.")])
        .unwrap();
    drop(earlier);
    let newer = Store::open_with(&path, &three()).unwrap();
    assert_eq!(numbers(&all(&newer, meeting)), [1, 2]);
    // What the earlier one did not know to write is empty, not wrong.
    let note: Option<String> = newer
        .connection
        .query_row("SELECT note FROM turn WHERE n = 2", [], |row| row.get(0))
        .unwrap();
    assert_eq!(note, None);
}

#[test]
fn an_earlier_version_does_not_lower_the_version_of_the_file() {
    let (path, _) = newer_file("not-lowered");
    assert_eq!(raw_version(&path), 3);
    drop(Store::open(&path).unwrap());
    assert_eq!(raw_version(&path), 3);
}

#[test]
fn an_earlier_version_does_not_run_its_changes_again() {
    let (path, _) = newer_file("not-run-again");
    // Its second change would fail on a file that has it already: duplicate column.
    assert!(Store::open(&path).is_ok());
    // And neither does the newer one, back.
    assert!(Store::open_with(&path, &three()).is_ok());
}

#[test]
fn the_newer_version_back_runs_only_what_is_missing() {
    let (path, meeting) = newer_file("only-missing");
    drop(Store::open(&path).unwrap());
    let fourth = adds("ALTER TABLE meeting ADD COLUMN note TEXT");
    let steps = [MIGRATIONS[0], MIGRATIONS[1], NOTE, fourth];
    // Its third change adds a column the file has: it would fail if it ran again.
    let newer = Store::open_with(&path, &steps).unwrap();
    assert_eq!(raw_version(&path), 4);
    assert_eq!(all(&newer, meeting).turns.len(), 1);
}

#[test]
fn a_file_whose_change_breaks_the_rule_is_refused_by_an_earlier_version_and_not_touched() {
    let path = file("breaking");
    let steps = [
        MIGRATIONS[0],
        MIGRATIONS[1],
        breaks("ALTER TABLE turn RENAME COLUMN text TO words"),
    ];
    drop(Store::open_with(&path, &steps).unwrap());
    let before = std::fs::read(&path).unwrap();
    let error = Store::open(&path).err().expect("refused");
    assert!(matches!(error, Error::Newer { needs: 3, known: 2 }));
    let sentence = error.to_string();
    assert!(sentence.contains("newer"), "{sentence}");
    assert!(sentence.contains('3'), "{sentence}");
    assert!(!sentence.contains('\n'));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(raw_version(&path), (3 << 16) | 3);
    // The version that made the change opens it.
    assert!(Store::open_with(&path, &steps).is_ok());
}

#[test]
fn a_change_that_breaks_the_rule_stays_told_by_the_changes_after_it() {
    let path = file("breaking-kept");
    let broken = breaks("ALTER TABLE turn RENAME COLUMN text TO words");
    let steps = [MIGRATIONS[0], MIGRATIONS[1], broken];
    drop(Store::open_with(&path, &steps).unwrap());
    let later = [
        MIGRATIONS[0],
        MIGRATIONS[1],
        broken,
        adds("ALTER TABLE meeting ADD COLUMN note TEXT"),
    ];
    drop(Store::open_with(&path, &later).unwrap());
    // The version that knows the break still opens it, the one before does not.
    assert!(Store::open_with(&path, &steps).is_ok());
    assert!(matches!(
        Store::open(&path).err().expect("refused"),
        Error::Newer { needs: 3, known: 2 }
    ));
}

#[test]
fn a_change_that_breaks_the_rule_is_told_when_it_is_run_on_an_older_file() {
    let path = file("breaking-on-older");
    old_schema(&path);
    let steps = [
        MIGRATIONS[0],
        breaks("ALTER TABLE meeting ADD COLUMN note TEXT NOT NULL DEFAULT ''"),
        adds("ALTER TABLE meeting ADD COLUMN other TEXT"),
    ];
    drop(Store::open_with(&path, &steps).unwrap());
    // The file needs the version that knows the break, which is the second.
    assert_eq!(raw_version(&path), (2 << 16) | 3);
    assert!(Store::open_with(&path, &steps[..2]).is_ok());
    assert!(matches!(
        Store::open_with(&path, &steps[..1]).err().expect("refused"),
        Error::Newer { needs: 2, known: 1 }
    ));
}

#[test]
fn a_file_with_no_change_that_breaks_the_rule_has_the_number_it_always_had() {
    let path = file("before-the-rule");
    drop(Store::open(&path).unwrap());
    assert_eq!(raw_version(&path), 2);
}

#[test]
fn the_daemon_and_the_commands_opening_one_file_at_once_all_get_it() {
    let path = file("opened-at-once");
    old_schema(&path);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let threads: Vec<_> = (0..6)
        .map(|i| {
            let (path, barrier) = (path.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                // Some are the earlier version, some the newer.
                let store = if i % 2 == 0 {
                    Store::open_with(&path, MIGRATIONS)
                } else {
                    Store::open_with(&path, &three())
                };
                store.map(|_| ()).map_err(|e| e.to_string())
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap().expect("every one opens it");
    }
    // The earlier one never lowers it, whoever came first.
    assert_eq!(raw_version(&path), 3);
}

#[test]
fn every_change_of_the_schema_we_have_only_adds() {
    // Each change is run on what the ones before made, and nothing that was there may be gone
    // or changed: not a table, not a column, not its kind. What is added to a table that was
    // there may be left out of a write.
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    let mut before = columns(&connection);
    for (n, change) in MIGRATIONS.iter().enumerate() {
        assert!(!change.breaking, "change {n} says it breaks the rule");
        connection.execute_batch(change.sql).unwrap();
        let after = columns(&connection);
        for (table, column, kind, _) in &before {
            assert!(
                after
                    .iter()
                    .any(|c| (&c.0, &c.1, &c.2) == (table, column, kind)),
                "change {n} removed or changed {table}.{column}"
            );
        }
        for (table, column, _, may_be_left_out) in &after {
            let was_there = before.iter().any(|c| (&c.0, &c.1) == (table, column));
            let table_was_there = before.iter().any(|c| &c.0 == table);
            assert!(
                was_there || *may_be_left_out || !table_was_there,
                "change {n} adds {table}.{column}, which cannot be left out"
            );
        }
        before = after;
    }
}

/// Every column of every table: its table, name, kind, and whether a write may leave it out
/// (it may be empty, or has a default).
fn columns(connection: &rusqlite::Connection) -> Vec<(String, String, String, bool)> {
    connection
        .prepare(
            "SELECT m.name, c.name, c.type, c.\"notnull\" = 0 OR c.dflt_value IS NOT NULL
             FROM sqlite_master m, pragma_table_info(m.name) c
             WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn every_reader_and_writer_of_the_store_names_its_columns() {
    // An earlier version must go on working on a file that has columns it does not know, so
    // nothing may read or write "every column".
    let source = include_str!("../meeting_store.rs");
    let star = ["SELECT", " *"].concat();
    assert!(!source.contains(&star), "a SELECT of every column");
    assert!(!source.contains(".*"), "a table.* in a SELECT");
    assert!(!source.contains("RETURNING *"));
    let insert = ["INS", "ERT "].concat();
    for (at, _) in source.match_indices(&insert) {
        let table = source[at..]
            .split_whitespace()
            .skip_while(|word| *word != "INTO")
            .nth(2)
            .expect("an insert names its table");
        assert!(
            table.starts_with('('),
            "an insert without its columns: {table}"
        );
    }
}

#[test]
fn an_error_of_the_store_reads_as_a_sentence() {
    for error in [
        Error::MeetingGoing(12),
        Error::NoMeeting(12),
        Error::NotGoing(12),
        Error::NoVoice {
            meeting: 12,
            number: 3,
        },
        Error::EmptyName,
    ] {
        let sentence = error.to_string();
        assert!(
            !sentence.is_empty() && !sentence.contains('\n'),
            "{sentence}"
        );
    }
}

#[test]
fn a_piece_is_written_when_its_meeting_has_a_turn_of_its_track_that_starts_with_it() {
    let (mut store, _) = store("written");
    let id = store.start_meeting("", 0).unwrap();
    let two = store.voice(id, 2).unwrap();
    store
        .add_turns(
            id,
            "computer",
            &[
                NewTurn {
                    voice: Some(two),
                    ..say(1_000, "Bonjour.")
                },
                say(1_500, "Sans voix."),
            ],
        )
        .unwrap();
    assert!(store.has_turn(id, "computer", 1_000).unwrap());
    assert!(!store.has_turn(id, "mic", 1_000).unwrap());
    assert!(!store.has_turn(id, "computer", 1_001).unwrap());
    assert!(!store.has_turn(id + 1, "computer", 1_000).unwrap());
}

#[test]
fn the_turns_of_one_piece_are_written_all_together_or_not_at_all() {
    let (mut store, _) = store("together");
    let id = store.start_meeting("", 0).unwrap();
    let one = store.voice(id, 1).unwrap();
    let written = store
        .add_turns(
            id,
            "computer",
            &[
                NewTurn {
                    voice: Some(one),
                    ..say(1_000, "Bonjour.")
                },
                say(1_500, ""),
                say(2_000, "Au revoir."),
            ],
        )
        .unwrap();
    assert_eq!(written, [1, 2]);
    // A voice that is not of the meeting fails the second turn: the first is not kept either.
    let failed = store.add_turns(
        id,
        "computer",
        &[
            say(3_000, "Encore."),
            NewTurn {
                voice: Some(999),
                ..say(3_500, "Personne.")
            },
        ],
    );
    assert!(failed.is_err());
    assert_eq!(numbers(&all(&store, id)), [1, 2]);
    assert!(!store.has_turn(id, "computer", 3_000).unwrap());
}

#[test]
fn a_store_of_the_first_schema_tells_the_track_of_the_turns_written_after() {
    let path = file("first-schema");
    old_schema(&path);
    let mut store = Store::open(&path).unwrap();
    let id = store.latest().unwrap().unwrap().id;
    assert!(!store.has_turn(id, "mic", T0).unwrap());
    store
        .add_turns(id, "mic", &[say(T0 + 5_000, "Nouveau.")])
        .unwrap();
    assert!(store.has_turn(id, "mic", T0 + 5_000).unwrap());
    assert_eq!(all(&store, id).turns.len(), 2);
}
