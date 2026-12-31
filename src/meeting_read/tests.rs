use super::*;
use crate::meeting_store::{Ending, Kind, NewTurn, Status, Store};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::io;
use std::sync::mpsc;
use std::thread;

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!(
        "vocaline-meeting-read-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// +01:00 all year: the tests do not depend on the zone of the machine.
fn zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(1))
}

fn ms(local: &str) -> i64 {
    format!("{local}+01:00")
        .parse::<Timestamp>()
        .unwrap()
        .as_millisecond()
}

/// A context in a folder of its own, at 15:00 on 2026-12-31, the language French; the store does
/// not exist yet.
fn ctx(name: &str) -> Ctx {
    let folder = folder(name);
    Ctx {
        store: folder.join("data").join("meetings.db"),
        words: Words::French,
        zone: zone(),
        now: ms("2026-12-31T15:00:00"),
        folder,
        step: Duration::from_millis(5),
        page: 200,
    }
}

fn open(ctx: &Ctx) -> Store {
    Store::open(&ctx.store).unwrap()
}

fn shown(f: impl FnOnce(&mut Vec<u8>) -> Result<(), String>) -> String {
    let mut out = Vec::new();
    f(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn failed(f: impl FnOnce(&mut Vec<u8>) -> Result<(), String>) -> String {
    f(&mut Vec::new()).unwrap_err()
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn read_of(ctx: &Ctx, ask: &Read) -> String {
    shown(|out| read(ctx, ask, out))
}

fn after(n: i64) -> Read {
    Read {
        after: n,
        ..Read::default()
    }
}

fn json_read(n: i64) -> Read {
    Read {
        after: n,
        json: true,
        ..Read::default()
    }
}

/// A turn said by `voice` (none: not known) at `at`, which lasts 3 s.
fn say(store: &mut Store, meeting: i64, voice: Option<i64>, at: &str, text: &str) -> i64 {
    let voice = voice.map(|number| store.voice(meeting, number).unwrap());
    store
        .add_turn(
            meeting,
            &NewTurn {
                kind: Kind::Speech,
                started_at: ms(at),
                ended_at: ms(at) + 3_000,
                voice,
                text: text.into(),
            },
        )
        .unwrap()
        .unwrap()
}

fn silence(store: &mut Store, meeting: i64, kind: Kind, at: &str, seconds: i64) {
    store
        .add_turn(
            meeting,
            &NewTurn {
                kind,
                started_at: ms(at),
                ended_at: ms(at) + seconds * 1_000,
                voice: None,
                text: String::new(),
            },
        )
        .unwrap();
}

fn end(store: &mut Store, meeting: i64, at: &str, how: Ending) {
    store.end_meeting(meeting, ms(at), how).unwrap();
}

/// Makes and deletes `count` meetings, so the next one has a bigger number.
fn burn(store: &mut Store, count: usize) {
    for _ in 0..count {
        let id = store.start_meeting("", ms("2026-11-01T09:00:00")).unwrap();
        end(store, id, "2026-11-01T09:01:00", Ending::Done);
        store.delete_meeting(id).unwrap();
    }
}

/// The meeting of the ticket's examples, over, with its turns 1 to 5 written.
fn planning(ctx: &Ctx) -> i64 {
    let mut store = open(ctx);
    let id = store
        .start_meeting("Planning", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:02:07",
        "On commence par la livraison ?",
    );
    let sam = say(
        &mut store,
        id,
        Some(1),
        "2026-12-31T14:02:11",
        "Oui, il reste deux points à vérifier.",
    );
    say(
        &mut store,
        id,
        Some(2),
        "2026-12-31T14:03:40",
        "Je prends le premier.",
    );
    silence(&mut store, id, Kind::Pause, "2026-12-31T14:05:00", 180);
    silence(&mut store, id, Kind::Missed, "2026-12-31T14:09:12", 12);
    assert_eq!(sam, 2);
    store.name_voice(id, 1, "Sam").unwrap();
    end(&mut store, id, "2026-12-31T14:58:00", Ending::Done);
    id
}

// A meeting going on and one that is over.

#[test]
fn a_meeting_going_on_and_one_that_is_over_are_listed_most_recent_first() {
    let ctx = ctx("list");
    let mut store = open(&ctx);
    burn(&mut store, 10);
    let old = store.start_meeting("", ms("2026-12-30T10:30:00")).unwrap();
    say(&mut store, old, Some(0), "2026-12-30T10:31:00", "Bonjour");
    say(&mut store, old, Some(1), "2026-12-30T10:32:00", "Salut");
    end(&mut store, old, "2026-12-30T10:54:00", Ending::Done);
    drop(store);
    assert_eq!(planning(&ctx), 12);
    assert_eq!(old, 11);
    assert_eq!(
        shown(|out| list(&ctx, false, out)),
        "12  2026-12-31 14:00  58 min  Planning    Moi, Sam, Voix 2\n\
         11  2026-12-30 10:30  24 min  (no title)  Moi, Voix 1\n"
    );
    // One that goes on says so, and has lasted until now.
    let mut store = open(&ctx);
    store
        .start_meeting("Retro", ms("2026-12-31T14:30:00"))
        .unwrap();
    drop(store);
    assert_eq!(
        shown(|out| list(&ctx, false, out)),
        "13  2026-12-31 14:30  30 min  Retro       -                 recording\n\
         12  2026-12-31 14:00  58 min  Planning    Moi, Sam, Voix 2\n\
         11  2026-12-30 10:30  24 min  (no title)  Moi, Voix 1\n"
    );
}

#[test]
fn a_meeting_that_was_cut_says_so_in_list_read_and_export() {
    let ctx = ctx("cut");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Planning", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "Bonjour");
    end(&mut store, id, "2026-12-31T14:20:00", Ending::Cut);
    drop(store);

    let listed = shown(|out| list(&ctx, false, out));
    assert!(listed.trim_end().ends_with("cut"), "{listed}");
    assert!(listed.contains("20 min"), "{listed}");

    let text = read_of(&ctx, &Read::default());
    assert!(text.contains("meeting 1 was cut"), "{text}");
    let as_json = json_of(&read_of(&ctx, &json_read(0)));
    assert_eq!(as_json["status"], "cut");
    let as_json = json_of(&shown(|out| list(&ctx, true, out)));
    assert_eq!(as_json["meetings"][0]["status"], "cut");

    let path = ctx.folder.join("cut.md");
    shown(|out| export(&ctx, None, Some(&path), out));
    let exported = std::fs::read_to_string(&path).unwrap();
    assert!(exported.contains("was cut"), "{exported}");
    // A meeting that is over normally says nothing of the kind.
    let done = planning(&Ctx {
        store: ctx.folder.join("other.db"),
        ..ctx.clone()
    });
    let text = read_of(
        &Ctx {
            store: ctx.folder.join("other.db"),
            ..ctx.clone()
        },
        &Read {
            meeting: Some(done),
            ..Read::default()
        },
    );
    assert!(!text.contains("cut"), "{text}");
}

// None at all.

#[test]
fn with_no_meeting_list_says_there_is_none_and_nothing_is_made() {
    let ctx = ctx("none");
    assert_eq!(shown(|out| list(&ctx, false, out)), "no meeting\n");
    assert_eq!(shown(|out| list(&ctx, true, out)), "{\"meetings\":[]}\n");
    assert!(!ctx.store.exists());
    assert!(!ctx.store.parent().unwrap().exists());
}

#[test]
fn with_no_meeting_the_other_commands_are_an_error_and_make_nothing() {
    let ctx = ctx("none-others");
    assert_eq!(
        failed(|out| read(&ctx, &Read::default(), out)),
        "there is no meeting"
    );
    assert_eq!(
        failed(|out| read(&ctx, &json_read(0), out)),
        "there is no meeting"
    );
    assert_eq!(
        failed(|out| export(&ctx, None, None, out)),
        "there is no meeting"
    );
    assert_eq!(
        failed(|out| name(&ctx, 1, "Sam", None, out)),
        "there is no meeting"
    );
    assert_eq!(failed(|out| delete(&ctx, 3, out)), "there is no meeting 3");
    assert!(!ctx.store.exists());
    assert!(!ctx.store.parent().unwrap().exists());
    assert_eq!(std::fs::read_dir(&ctx.folder).unwrap().count(), 0);
}

// A meeting given by its number, and one that does not exist.

#[test]
fn a_meeting_is_read_by_its_number() {
    let ctx = ctx("number");
    let mut store = open(&ctx);
    let first = store
        .start_meeting("First", ms("2026-12-30T09:00:00"))
        .unwrap();
    say(&mut store, first, Some(0), "2026-12-30T09:01:00", "premier");
    end(&mut store, first, "2026-12-30T09:30:00", Ending::Done);
    let second = store
        .start_meeting("Second", ms("2026-12-31T09:00:00"))
        .unwrap();
    say(&mut store, second, Some(0), "2026-12-31T09:01:00", "second");
    end(&mut store, second, "2026-12-31T09:30:00", Ending::Done);
    drop(store);
    let ask = |meeting| Read {
        meeting,
        ..Read::default()
    };
    assert!(read_of(&ctx, &ask(Some(1))).contains("premier"));
    assert!(!read_of(&ctx, &ask(Some(1))).contains("second"));
    // None given: the last one.
    assert!(read_of(&ctx, &ask(None)).contains("second"));
    assert!(!read_of(&ctx, &ask(None)).contains("premier"));
    // And the one going on, which is the last one made.
    let mut store = open(&ctx);
    let third = store
        .start_meeting("Third", ms("2026-12-31T10:00:00"))
        .unwrap();
    say(
        &mut store,
        third,
        Some(0),
        "2026-12-31T10:01:00",
        "troisième",
    );
    drop(store);
    assert!(read_of(&ctx, &ask(None)).contains("troisième"));
    assert!(read_of(&ctx, &ask(Some(2))).contains("second"));
}

#[test]
fn a_meeting_that_does_not_exist_is_an_error_in_one_sentence() {
    let ctx = ctx("unknown");
    planning(&ctx);
    let wanted = Read {
        meeting: Some(99),
        ..Read::default()
    };
    assert_eq!(
        failed(|out| read(&ctx, &wanted, out)),
        "there is no meeting 99"
    );
    let wanted = Read {
        json: true,
        ..wanted
    };
    assert_eq!(
        failed(|out| read(&ctx, &wanted, out)),
        "there is no meeting 99"
    );
    assert_eq!(
        failed(|out| export(&ctx, Some(99), None, out)),
        "there is no meeting 99"
    );
    assert_eq!(
        failed(|out| name(&ctx, 1, "Sam", Some(99), out)),
        "there is no meeting 99"
    );
    assert_eq!(
        failed(|out| delete(&ctx, 99, out)),
        "there is no meeting 99"
    );
    // Nothing was written to the folder by the ones that failed.
    assert!(!ctx.folder.join("2026-12-31-planning.md").exists());
}

// The look of `read`, the JSON of `read` and of `list`.

#[test]
fn read_shows_the_turns_as_the_ticket_does() {
    let ctx = ctx("look");
    let mut store = open(&ctx);
    burn(&mut store, 11);
    drop(store);
    // Turns 1 to 40 are before the ones of the ticket.
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Planning", ms("2026-12-31T14:00:00"))
        .unwrap();
    assert_eq!(id, 12);
    for i in 1..=40 {
        say(
            &mut store,
            id,
            Some(0),
            "2026-12-31T14:01:00",
            &format!("avant {i}"),
        );
    }
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:02:07",
        "On commence par la livraison ?",
    );
    say(
        &mut store,
        id,
        Some(1),
        "2026-12-31T14:02:11",
        "Oui, il reste deux points à vérifier.",
    );
    say(
        &mut store,
        id,
        Some(2),
        "2026-12-31T14:03:40",
        "Je prends le premier.",
    );
    silence(&mut store, id, Kind::Pause, "2026-12-31T14:05:00", 180);
    silence(&mut store, id, Kind::Missed, "2026-12-31T14:09:12", 12);
    store.name_voice(id, 1, "Sam").unwrap();
    drop(store);
    let ask = Read {
        meeting: Some(12),
        after: 40,
        ..Read::default()
    };
    assert_eq!(
        read_of(&ctx, &ask),
        "41  14:02:07  Moi     On commence par la livraison ?\n\
         42  14:02:11  Sam     Oui, il reste deux points à vérifier.\n\
         43  14:03:40  Voix 2  Je prends le premier.\n\
         44  14:05:00  pause   3 min\n\
         45  14:09:12  coupure 12 s\n"
    );
}

#[test]
fn the_json_of_read_is_the_one_of_the_ticket() {
    let ctx = ctx("json-read");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Planning", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "avant");
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:02:07",
        "On commence par la livraison ?",
    );
    say(
        &mut store,
        id,
        Some(1),
        "2026-12-31T14:02:11",
        "Oui, il reste deux points à vérifier.",
    );
    store.name_voice(id, 1, "Sam").unwrap();
    silence(&mut store, id, Kind::Pause, "2026-12-31T14:05:00", 180);
    drop(store);
    assert_eq!(
        read_of(&ctx, &json_read(1)),
        concat!(
            r#"{"meeting":1,"title":"Planning","status":"recording","last":4,"more":false,"turns":["#,
            r#"{"n":2,"kind":"speech","start":"2026-12-31T14:02:07+01:00","end":"2026-12-31T14:02:10+01:00","voice":0,"name":null,"text":"On commence par la livraison ?"},"#,
            r#"{"n":3,"kind":"speech","start":"2026-12-31T14:02:11+01:00","end":"2026-12-31T14:02:14+01:00","voice":1,"name":"Sam","text":"Oui, il reste deux points à vérifier."},"#,
            r#"{"n":4,"kind":"pause","start":"2026-12-31T14:05:00+01:00","end":"2026-12-31T14:08:00+01:00","voice":null,"name":null,"text":""}]}"#,
            "\n"
        )
    );
}

#[test]
fn the_json_of_list_is_the_one_of_the_ticket() {
    let ctx = ctx("json-list");
    planning(&ctx);
    assert_eq!(
        shown(|out| list(&ctx, true, out)),
        concat!(
            r#"{"meetings":[{"meeting":1,"title":"Planning","status":"done","started_at":"2026-12-31T14:00:00+01:00","ended_at":"2026-12-31T14:58:00+01:00","last":5,"voices":["#,
            r#"{"voice":0,"name":null},{"voice":1,"name":"Sam"},{"voice":2,"name":null}]}]}"#,
            "\n"
        )
    );
}

#[test]
fn json_never_holds_the_words_of_the_language() {
    let ctx = ctx("json-words");
    planning(&ctx);
    let french = read_of(&ctx, &json_read(0));
    let english = read_of(
        &Ctx {
            words: Words::English,
            ..ctx.clone()
        },
        &json_read(0),
    );
    assert_eq!(french, english);
    for word in ["Moi", "Voix", "coupure"] {
        assert!(!french.contains(word), "{word}");
    }
}

// `--after`, neither a hole nor a repeat.

#[test]
fn after_three_announcements_ago_gives_everything_written_since() {
    let ctx = ctx("after");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    let mut last = 0;
    let mut seen = Vec::new();
    let mut announced = Vec::new();
    for round in 0..4 {
        for i in 0..3 {
            say(
                &mut store,
                id,
                Some(0),
                "2026-12-31T14:01:00",
                &format!("tour {round} mot {i}"),
            );
        }
        let answer = json_of(&read_of(&ctx, &json_read(last)));
        announced.push(last);
        last = answer["last"].as_i64().unwrap();
        seen.extend(
            answer["turns"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["n"].as_i64().unwrap()),
        );
    }
    assert_eq!(seen, (1..=12).collect::<Vec<_>>());
    // The `last` of three answers ago asks for everything since, and no more.
    let answer = json_of(&read_of(&ctx, &json_read(announced[1])));
    let ns: Vec<i64> = answer["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["n"].as_i64().unwrap())
        .collect();
    assert_eq!(ns, (4..=12).collect::<Vec<_>>());
    assert_eq!(answer["last"], 12);
}

#[test]
fn after_asked_again_and_again_while_the_meeting_is_written_has_no_hole_and_no_repeat() {
    let ctx = ctx("after-live");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    let writer = thread::spawn(move || {
        for i in 0..300 {
            say(
                &mut store,
                id,
                Some(i % 3),
                "2026-12-31T14:01:00",
                &format!("mot {i}"),
            );
        }
        end(&mut store, id, "2026-12-31T14:30:00", Ending::Done);
    });
    let small = Ctx {
        page: 7,
        ..ctx.clone()
    };
    let (mut last, mut seen) = (0, Vec::new());
    loop {
        let answer = json_of(&read_of(&small, &json_read(last)));
        let turns = answer["turns"].as_array().unwrap();
        seen.extend(turns.iter().map(|t| t["n"].as_i64().unwrap()));
        last = answer["last"].as_i64().unwrap();
        if answer["status"] == "done" && !answer["more"].as_bool().unwrap() && turns.is_empty() {
            break;
        }
    }
    writer.join().unwrap();
    assert_eq!(seen, (1..=300).collect::<Vec<_>>());
}

#[test]
fn after_the_last_turn_is_an_empty_answer_and_last_is_the_number_given() {
    let ctx = ctx("after-last");
    planning(&ctx);
    assert_eq!(read_of(&ctx, &after(5)), "");
    let answer = json_of(&read_of(&ctx, &json_read(5)));
    assert_eq!(answer["turns"], json!([]));
    assert_eq!(answer["last"], 5);
    assert_eq!(answer["more"], false);
    // A meeting with no turn at all: last is 0, the number given.
    let mut store = open(&ctx);
    let empty = store.start_meeting("", ms("2026-12-31T16:00:00")).unwrap();
    drop(store);
    let answer = json_of(&read_of(
        &ctx,
        &Read {
            meeting: Some(empty),
            json: true,
            ..Read::default()
        },
    ));
    assert_eq!(
        (answer["turns"].clone(), answer["last"].clone()),
        (json!([]), json!(0))
    );
    assert_eq!(answer["status"], "recording");
}

// `--from`, `--to`, `--last`.

fn midnight(ctx: &Ctx) -> i64 {
    let mut store = open(ctx);
    let id = store
        .start_meeting("Night", ms("2026-12-30T23:50:00"))
        .unwrap();
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-30T23:55:00",
        "avant minuit",
    );
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T00:05:00",
        "après minuit",
    );
    say(&mut store, id, Some(0), "2026-12-31T00:20:00", "plus tard");
    end(&mut store, id, "2026-12-31T00:30:00", Ending::Done);
    id
}

fn clock(h: i8, m: i8, s: i8) -> Option<Time> {
    Some(Time::new(h, m, s, 0).unwrap())
}

fn texts(ctx: &Ctx, ask: &Read) -> Vec<String> {
    let answer = json_of(&read_of(
        ctx,
        &Read {
            json: true,
            ..ask.clone()
        },
    ));
    answer["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["text"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn from_and_to_are_times_of_the_day_of_the_meeting() {
    let ctx = ctx("from-to");
    planning(&ctx);
    let ask = |from, to| Read {
        from,
        to,
        ..Read::default()
    };
    assert_eq!(
        texts(&ctx, &ask(clock(14, 2, 10), clock(14, 3, 40))),
        ["Oui, il reste deux points à vérifier."]
    );
    // From is inclusive, to is not: a turn that began at 14:03:40 is not before 14:03:40.
    assert_eq!(
        texts(&ctx, &ask(clock(14, 2, 11), clock(14, 3, 41))),
        [
            "Oui, il reste deux points à vérifier.",
            "Je prends le premier."
        ]
    );
    assert_eq!(texts(&ctx, &ask(clock(14, 4, 0), None)).len(), 2);
    assert_eq!(texts(&ctx, &ask(None, clock(14, 2, 8))).len(), 1);
    // Both are read in the zone given, not UTC.
    assert!(texts(&ctx, &ask(clock(13, 0, 0), clock(13, 59, 0))).is_empty());
}

#[test]
fn from_and_to_over_midnight_are_the_first_such_times_after_the_start() {
    let ctx = ctx("midnight");
    midnight(&ctx);
    let ask = |from, to| Read {
        from,
        to,
        ..Read::default()
    };
    // Before midnight: the day it started.
    assert_eq!(
        texts(&ctx, &ask(clock(23, 52, 0), clock(0, 10, 0))),
        ["avant minuit", "après minuit"]
    );
    // After: the next day.
    assert_eq!(
        texts(&ctx, &ask(clock(0, 0, 0), clock(0, 10, 0))),
        ["après minuit"]
    );
    assert_eq!(texts(&ctx, &ask(clock(0, 10, 0), None)), ["plus tard"]);
    // 23:00 is before the start: it is the next evening, when nothing was said.
    assert!(texts(&ctx, &ask(clock(23, 0, 0), None)).is_empty());
}

#[test]
fn a_time_in_the_minute_the_meeting_started_is_its_start() {
    let ctx = ctx("minute");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:30")).unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:00:40", "tout début");
    drop(store);
    let ask = Read {
        from: clock(14, 0, 0),
        ..Read::default()
    };
    assert_eq!(texts(&ctx, &ask), ["tout début"]);
}

#[test]
fn last_counts_from_now_for_a_meeting_going_on() {
    let ctx = ctx("last-going");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:50:00", "trop tôt");
    say(&mut store, id, Some(0), "2026-12-31T14:57:00", "récent");
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:58:30",
        "tout récent",
    );
    drop(store);
    // Now is 15:00: the last 5 minutes begin at 14:55.
    let ask = Read {
        last: Some(300),
        ..Read::default()
    };
    assert_eq!(texts(&ctx, &ask), ["récent", "tout récent"]);
    let later = Ctx {
        now: ms("2026-12-31T15:30:00"),
        ..ctx
    };
    assert!(texts(&later, &ask).is_empty());
}

#[test]
fn last_counts_from_its_end_for_a_meeting_that_is_over() {
    let ctx = ctx("last-over");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:50:00", "trop tôt");
    say(&mut store, id, Some(0), "2026-12-31T14:57:00", "récent");
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:58:30",
        "tout récent",
    );
    end(&mut store, id, "2026-12-31T14:58:40", Ending::Done);
    drop(store);
    // Hours later, the last 5 minutes are still those of the end of the meeting.
    let later = Ctx {
        now: ms("2026-12-31T18:00:00"),
        ..ctx
    };
    let ask = Read {
        last: Some(300),
        ..Read::default()
    };
    assert_eq!(texts(&later, &ask), ["récent", "tout récent"]);
}

// An answer that is cut, then the next part.

#[test]
fn an_answer_that_is_long_is_cut_and_the_rest_is_asked_for_next() {
    let ctx = Ctx {
        page: 4,
        ..ctx("cut-answer")
    };
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    for i in 1..=10 {
        say(
            &mut store,
            id,
            Some(0),
            "2026-12-31T14:01:00",
            &format!("mot {i}"),
        );
    }
    drop(store);
    let first = json_of(&read_of(&ctx, &json_read(0)));
    assert_eq!(first["more"], true);
    assert_eq!(first["last"], 4);
    assert_eq!(first["turns"].as_array().unwrap().len(), 4);
    let second = json_of(&read_of(&ctx, &json_read(4)));
    assert_eq!(
        (second["more"].clone(), second["last"].clone()),
        (json!(true), json!(8))
    );
    let third = json_of(&read_of(&ctx, &json_read(8)));
    assert_eq!(
        (third["more"].clone(), third["last"].clone()),
        (json!(false), json!(10))
    );
    assert_eq!(third["turns"].as_array().unwrap().len(), 2);
    // A person is shown the whole of it, not a part.
    let text = read_of(&ctx, &Read::default());
    assert_eq!(text.lines().count(), 10);
}

// `--follow`.

/// A writer that hands each line to a channel as it is written.
struct Lines(mpsc::Sender<String>, Vec<u8>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.1.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        while let Some(end) = self.1.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.1.drain(..=end).collect();
            self.0.send(String::from_utf8(line).unwrap()).unwrap();
        }
        Ok(())
    }
}

#[test]
fn follow_shows_each_turn_as_it_comes_and_ends_with_the_meeting() {
    let ctx = ctx("follow");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "déjà là");
    let (sender, lines) = mpsc::channel();
    let ask = Read {
        follow: true,
        ..Read::default()
    };
    let follower = thread::spawn({
        let ctx = ctx.clone();
        move || read(&ctx, &ask, &mut Lines(sender, Vec::new()))
    });
    let wait = || lines.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(wait().contains("déjà là"));
    // Each turn comes while the meeting still goes on: the command has not ended.
    say(&mut store, id, Some(1), "2026-12-31T14:02:00", "puis ceci");
    assert!(wait().contains("puis ceci"));
    say(&mut store, id, Some(0), "2026-12-31T14:03:00", "et cela");
    assert!(wait().contains("et cela"));
    assert!(!follower.is_finished());
    silence(&mut store, id, Kind::Pause, "2026-12-31T14:04:00", 60);
    end(&mut store, id, "2026-12-31T14:05:00", Ending::Done);
    // What was written last, then the end: nothing is lost with the meeting.
    assert!(wait().contains("pause"));
    follower.join().unwrap().unwrap();
    assert!(lines.try_recv().is_err());
}

#[test]
fn follow_on_a_meeting_that_is_over_shows_it_and_ends() {
    let ctx = ctx("follow-over");
    planning(&ctx);
    let ask = Read {
        follow: true,
        ..Read::default()
    };
    let text = read_of(&ctx, &ask);
    assert_eq!(text.lines().count(), 5);
    assert_eq!(text, read_of(&ctx, &Read::default()));
}

#[test]
fn follow_ends_when_its_output_is_closed() {
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
    let ctx = ctx("follow-closed");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "bonjour");
    // The meeting goes on, nobody reads: it must end by itself, with no error.
    let ask = Read {
        follow: true,
        ..Read::default()
    };
    assert_eq!(read(&ctx, &ask, &mut Closed), Ok(()));
}

// Naming a voice.

#[test]
fn a_voice_named_in_the_middle_shows_its_name_on_every_turn_and_no_number_changes() {
    let ctx = ctx("name-middle");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    say(
        &mut store,
        id,
        Some(1),
        "2026-12-31T14:01:00",
        "avant le nom",
    );
    say(&mut store, id, Some(0), "2026-12-31T14:01:30", "moi");
    drop(store);
    let before = read_of(&ctx, &json_read(0));
    assert!(before.contains(r#""voice":1,"name":null"#), "{before}");

    assert_eq!(
        shown(|out| name(&ctx, 1, " Sam ", None, out)),
        "voice 1 is Sam\n"
    );
    let mut store = open(&ctx);
    say(
        &mut store,
        id,
        Some(1),
        "2026-12-31T14:02:00",
        "après le nom",
    );
    drop(store);
    let after_name = json_of(&read_of(&ctx, &json_read(0)));
    let seen: Vec<(i64, i64, Option<String>)> = after_name["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["n"].as_i64().unwrap(),
                t["voice"].as_i64().unwrap(),
                t["name"].as_str().map(str::to_string),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (1, 1, Some("Sam".into())),
            (2, 0, None),
            (3, 1, Some("Sam".into()))
        ]
    );
    let text = read_of(&ctx, &Read::default());
    assert!(text.contains("Sam"), "{text}");
    assert!(!text.contains("Voix 1"), "{text}");
}

#[test]
fn a_name_given_to_a_voice_of_a_meeting_that_is_not_the_last_one() {
    let ctx = ctx("name-other");
    planning(&ctx);
    let mut store = open(&ctx);
    store.start_meeting("", ms("2026-12-31T16:00:00")).unwrap();
    drop(store);
    assert_eq!(
        shown(|out| name(&ctx, 2, "Alex", Some(1), out)),
        "voice 2 is Alex\n"
    );
    let text = read_of(
        &ctx,
        &Read {
            meeting: Some(1),
            ..Read::default()
        },
    );
    assert!(text.contains("Alex    Je prends le premier."), "{text}");
}

#[test]
fn a_name_given_twice_is_one_person_and_two_voices_may_have_it() {
    let ctx = ctx("name-twice");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Planning", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "bonjour");
    say(&mut store, id, Some(1), "2026-12-31T14:02:00", "oui");
    say(&mut store, id, Some(2), "2026-12-31T14:03:00", "non");
    drop(store);
    shown(|out| name(&ctx, 1, "Sam", None, out));
    shown(|out| name(&ctx, 2, "Sam", None, out));
    // Given again, the same: nothing changes, and it is not an error.
    assert_eq!(
        shown(|out| name(&ctx, 2, "Sam", None, out)),
        "voice 2 is Sam\n"
    );
    let listed = shown(|out| list(&ctx, false, out));
    assert!(listed.contains("Moi, Sam"), "{listed}");
    assert!(!listed.contains("Sam, Sam"), "{listed}");
    // Both voices keep their number, and both show the name.
    let answer = json_of(&read_of(&ctx, &json_read(0)));
    assert_eq!(answer["turns"][1]["name"], "Sam");
    assert_eq!(answer["turns"][2]["name"], "Sam");
    assert_eq!(answer["turns"][2]["voice"], 2);
}

#[test]
fn a_voice_that_does_not_exist_or_a_name_that_is_empty_is_an_error() {
    let ctx = ctx("name-wrong");
    planning(&ctx);
    assert_eq!(
        failed(|out| name(&ctx, 7, "Sam", None, out)),
        "meeting 1 has no voice 7"
    );
    assert_eq!(
        failed(|out| name(&ctx, 1, "  ", None, out)),
        "a name cannot be empty"
    );
}

// Export.

const PLANNING_EXPORTED: &str = "# Planning\n2026-12-31 14:00\n\n\
    - 14:02:07 Moi : On commence par la livraison ?\n\
    - 14:02:11 Sam : Oui, il reste deux points à vérifier.\n\
    - 14:03:40 Voix 2 : Je prends le premier.\n\
    - 14:05:00 (pause, 3 min)\n\
    - 14:09:12 (coupure, 12 s)\n";

#[test]
fn an_export_is_the_markdown_of_the_ticket_and_its_path_is_printed() {
    let ctx = ctx("export");
    planning(&ctx);
    let path = ctx.folder.join("planning.md");
    let said = shown(|out| export(&ctx, Some(1), Some(&path), out));
    assert_eq!(said, format!("{}\n", path.display()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PLANNING_EXPORTED);
}

#[test]
fn an_export_then_a_name_then_the_export_again_shows_the_name() {
    let ctx = ctx("export-again");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Planning", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(
        &mut store,
        id,
        Some(2),
        "2026-12-31T14:03:40",
        "Je prends le premier.",
    );
    end(&mut store, id, "2026-12-31T14:58:00", Ending::Done);
    drop(store);
    let path = ctx.folder.join("planning.md");
    shown(|out| export(&ctx, None, Some(&path), out));
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("Voix 2 : Je")
    );
    shown(|out| name(&ctx, 2, "Alex", None, out));
    shown(|out| export(&ctx, None, Some(&path), out));
    let again = std::fs::read_to_string(&path).unwrap();
    assert!(again.contains("Alex : Je prends"), "{again}");
    assert!(!again.contains("Voix 2"), "{again}");
    // The same file, made again: nothing of the first one is left in it.
    assert_eq!(again.matches("Je prends").count(), 1);
}

#[test]
fn an_export_with_no_path_is_a_new_file_named_after_the_date_and_the_title() {
    let ctx = ctx("export-default");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Planning: Q1 / réunion !", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "bonjour");
    end(&mut store, id, "2026-12-31T14:58:00", Ending::Done);
    let untitled = store.start_meeting("", ms("2026-12-30T09:00:00")).unwrap();
    say(
        &mut store,
        untitled,
        Some(0),
        "2026-12-30T09:01:00",
        "salut",
    );
    drop(store);
    let first = ctx.folder.join("2026-12-31-planning-q1-réunion.md");
    assert_eq!(
        shown(|out| export(&ctx, Some(id), None, out)),
        format!("{}\n", first.display())
    );
    assert!(
        std::fs::read_to_string(&first)
            .unwrap()
            .starts_with("# Planning: Q1 / réunion !\n")
    );
    // Another file of that name is never overwritten: the next export is a file of its own.
    std::fs::write(&first, "mine").unwrap();
    let second = ctx.folder.join("2026-12-31-planning-q1-réunion-2.md");
    assert_eq!(
        shown(|out| export(&ctx, Some(id), None, out)),
        format!("{}\n", second.display())
    );
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "mine");
    assert!(second.exists());
    let third = ctx.folder.join("2026-12-31-planning-q1-réunion-3.md");
    shown(|out| export(&ctx, Some(id), None, out));
    assert!(third.exists());
    // No title: the number of the meeting is the name.
    assert_eq!(
        shown(|out| export(&ctx, Some(untitled), None, out)),
        format!("{}\n", ctx.folder.join("2026-12-30-meeting-2.md").display())
    );
}

#[test]
fn an_export_is_private_to_its_owner() {
    use std::os::unix::fs::PermissionsExt;
    let ctx = ctx("export-private");
    planning(&ctx);
    let path = ctx.folder.join("planning.md");
    shown(|out| export(&ctx, None, Some(&path), out));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "{mode:o}");
}

#[test]
fn text_that_would_be_markdown_stays_text() {
    let ctx = ctx("export-markdown");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("# Not a heading", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "# titre");
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:01:10",
        "* puce *deux* et _trois_",
    );
    say(&mut store, id, Some(0), "2026-12-31T14:01:20", "| a | b |");
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:01:30",
        "voir `ls` et [lien](x) <b>",
    );
    say(
        &mut store,
        id,
        Some(0),
        "2026-12-31T14:01:40",
        "deux\n# lignes",
    );
    drop(store);
    let path = ctx.folder.join("m.md");
    shown(|out| export(&ctx, None, Some(&path), out));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# \\# Not a heading\n2026-12-31 14:00\n\n\
         - 14:01:00 Moi : \\# titre\n\
         - 14:01:10 Moi : \\* puce \\*deux\\* et \\_trois\\_\n\
         - 14:01:20 Moi : \\| a \\| b \\|\n\
         - 14:01:30 Moi : voir \\`ls\\` et \\[lien\\](x) \\<b>\n\
         - 14:01:40 Moi : deux \\# lignes\n"
    );
}

// The words of the language.

#[test]
fn the_words_follow_the_language_in_list_read_and_export() {
    let french = ctx("words");
    planning(&french);
    let english = Ctx {
        words: Words::English,
        ..french.clone()
    };
    let text = read_of(&english, &Read::default());
    assert!(text.contains("Me   "), "{text}");
    assert!(text.contains("Voice 2"), "{text}");
    assert!(text.contains("gap "), "{text}");
    assert!(!text.contains("coupure") && !text.contains("Moi"), "{text}");
    assert!(shown(|out| list(&english, false, out)).contains("Me, Sam, Voice 2"));
    let path = english.folder.join("en.md");
    shown(|out| export(&english, None, Some(&path), out));
    let exported = std::fs::read_to_string(&path).unwrap();
    // English has no space before the colon.
    assert!(exported.contains("14:02:07 Me: On commence"), "{exported}");
    assert!(exported.contains("Voice 2: Je prends"), "{exported}");
    assert!(exported.contains("(gap, 12 s)"), "{exported}");
    assert!(exported.contains("(pause, 3 min)"), "{exported}");
    // And French has one.
    let path = french.folder.join("fr.md");
    shown(|out| export(&french, None, Some(&path), out));
    assert!(std::fs::read_to_string(&path).unwrap().contains("Moi : On"));
}

#[test]
fn french_is_the_language_fr_and_anything_else_is_english() {
    assert_eq!(Words::of("fr"), Words::French);
    assert_eq!(Words::of("en"), Words::English);
    assert_eq!(Words::of("de"), Words::English);
    assert_eq!(Words::of(""), Words::English);
}

#[test]
fn a_voice_with_no_name_and_no_number_shows_as_a_dash() {
    let ctx = ctx("dash");
    let mut store = open(&ctx);
    let id = store.start_meeting("T", ms("2026-12-31T14:00:00")).unwrap();
    say(&mut store, id, None, "2026-12-31T14:01:00", "qui parle");
    end(&mut store, id, "2026-12-31T14:10:00", Ending::Done);
    drop(store);
    assert_eq!(
        read_of(&ctx, &Read::default()),
        "1  14:01:00  -       qui parle\n"
    );
    let answer = json_of(&read_of(&ctx, &json_read(0)));
    assert_eq!(answer["turns"][0]["voice"], Value::Null);
    let path = ctx.folder.join("dash.md");
    shown(|out| export(&ctx, None, Some(&path), out));
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("- 14:01:00 qui parle\n")
    );
}

// Delete.

#[test]
fn a_meeting_deleted_leaves_nothing_of_it() {
    let ctx = ctx("delete");
    let mut store = open(&ctx);
    let id = store
        .start_meeting("Secret", ms("2026-12-31T14:00:00"))
        .unwrap();
    say(
        &mut store,
        id,
        Some(1),
        "2026-12-31T14:01:00",
        "zebrafish zebrafish",
    );
    store.name_voice(id, 1, "Quentin").unwrap();
    let sound = ctx.folder.join("meeting-audio").join("1");
    std::fs::create_dir_all(&sound).unwrap();
    std::fs::write(sound.join("mic.wav"), b"RIFF").unwrap();
    std::fs::write(sound.join("computer.wav"), b"RIFF").unwrap();
    store.set_audio_path(id, &sound).unwrap();
    end(&mut store, id, "2026-12-31T14:10:00", Ending::Done);
    let other = store
        .start_meeting("Other", ms("2026-12-31T15:00:00"))
        .unwrap();
    say(&mut store, other, Some(0), "2026-12-31T15:01:00", "reste");
    end(&mut store, other, "2026-12-31T15:10:00", Ending::Done);
    drop(store);

    assert_eq!(shown(|out| delete(&ctx, id, out)), "meeting 1 deleted\n");
    assert!(!sound.exists());
    let store = open(&ctx);
    assert_eq!(store.meeting(id).unwrap(), None);
    assert!(store.voices(id).unwrap().is_empty());
    assert!(
        store
            .turns(id, &crate::meeting_store::Window::default(), 10)
            .unwrap()
            .turns
            .is_empty()
    );
    // The other one is as it was.
    assert_eq!(store.meeting(other).unwrap().unwrap().last, 1);
    drop(store);
    // The words are not in the files either, nor the name of the person only it named.
    for file in ["meetings.db", "meetings.db-wal"] {
        let bytes = std::fs::read(ctx.store.with_file_name(file)).unwrap_or_default();
        for needle in ["zebrafish", "Quentin", "Secret"] {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "{needle} is left in {file}"
            );
        }
    }
}

#[test]
fn a_kept_sound_that_is_already_gone_is_not_an_error() {
    let ctx = ctx("delete-gone");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    store.set_audio_path(id, &ctx.folder.join("gone")).unwrap();
    end(&mut store, id, "2026-12-31T14:10:00", Ending::Done);
    drop(store);
    assert_eq!(shown(|out| delete(&ctx, id, out)), "meeting 1 deleted\n");
    assert_eq!(open(&ctx).meeting(id).unwrap(), None);
}

#[test]
fn a_meeting_that_goes_on_cannot_be_deleted() {
    let ctx = ctx("delete-going");
    let mut store = open(&ctx);
    let id = store.start_meeting("", ms("2026-12-31T14:00:00")).unwrap();
    let sound = ctx.folder.join("meeting-audio").join("1");
    std::fs::create_dir_all(&sound).unwrap();
    std::fs::write(sound.join("mic.wav"), b"RIFF").unwrap();
    std::fs::write(sound.join("computer.wav"), b"RIFF").unwrap();
    store.set_audio_path(id, &sound).unwrap();
    drop(store);
    assert_eq!(failed(|out| delete(&ctx, id, out)), "meeting 1 is going on");
    assert!(sound.exists());
    assert_eq!(
        open(&ctx).meeting(id).unwrap().unwrap().status,
        Status::Recording
    );
}

// No daemon.

#[test]
fn no_command_needs_the_daemon() {
    use crate::meeting_cli::{Order as Meeting, run as run_meeting};
    let folder = folder("no-daemon");
    let dirs = Dirs {
        config: folder.join("config"),
        data: folder.join("data"),
        runtime: folder.join("run"),
    };
    // No socket, no configuration, no data: the answers are still answers.
    let mut out = Vec::new();
    run_meeting(
        Meeting::Reading(Order::List { json: true }),
        &dirs,
        &mut out,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "{\"meetings\":[]}\n");
    assert!(!dirs.socket().exists());
    // A store with a meeting in it, and the language of the configuration file.
    let mut store = Store::open(&dirs.meetings_file()).unwrap();
    let id = store.start_meeting("T", ms("2026-12-31T14:00:00")).unwrap();
    say(&mut store, id, Some(0), "2026-12-31T14:01:00", "hello");
    end(&mut store, id, "2026-12-31T14:10:00", Ending::Done);
    std::fs::create_dir_all(&dirs.config).unwrap();
    std::fs::write(dirs.config_file(), "[engine]\nlanguage = \"en\"\n").unwrap();
    let mut out = Vec::new();
    let order = Meeting::Reading(Order::Read(Read::default()));
    run_meeting(order, &dirs, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Me ") && text.contains("hello"), "{text}");
    assert!(!dirs.socket().exists());
}

// The command line.

fn words(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

fn parsed(verb: &str, line: &str) -> Result<Order, String> {
    parse(verb, &words(line))
}

#[test]
fn each_reading_command_is_read_from_its_words() {
    assert_eq!(parsed("list", ""), Ok(Order::List { json: false }));
    assert_eq!(parsed("list", "--json"), Ok(Order::List { json: true }));
    assert_eq!(parsed("read", ""), Ok(Order::Read(Read::default())));
    assert_eq!(
        parsed("read", "12 --after 44 --json"),
        Ok(Order::Read(Read {
            meeting: Some(12),
            after: 44,
            json: true,
            ..Read::default()
        }))
    );
    assert_eq!(
        parsed("read", "--from 14:00 --to 14:10:30 3"),
        Ok(Order::Read(Read {
            meeting: Some(3),
            from: clock(14, 0, 0),
            to: clock(14, 10, 30),
            ..Read::default()
        }))
    );
    assert_eq!(
        parsed("read", "--last 5m --follow"),
        Ok(Order::Read(Read {
            last: Some(300),
            follow: true,
            ..Read::default()
        }))
    );
    assert_eq!(
        parsed("export", ""),
        Ok(Order::Export {
            meeting: None,
            path: None
        })
    );
    assert_eq!(
        parsed("export", "12"),
        Ok(Order::Export {
            meeting: Some(12),
            path: None
        })
    );
    assert_eq!(
        parsed("export", "12 notes.md"),
        Ok(Order::Export {
            meeting: Some(12),
            path: Some("notes.md".into())
        })
    );
    assert_eq!(
        parsed("export", "notes.md"),
        Ok(Order::Export {
            meeting: None,
            path: Some("notes.md".into())
        })
    );
    assert_eq!(
        parse("name", &["1", "Sam Smith"]),
        Ok(Order::Name {
            voice: 1,
            name: "Sam Smith".into(),
            meeting: None
        })
    );
    assert_eq!(
        parse("name", &["2", "Sam", "--meeting", "12"]),
        Ok(Order::Name {
            voice: 2,
            name: "Sam".into(),
            meeting: Some(12)
        })
    );
    assert_eq!(parsed("delete", "12"), Ok(Order::Delete { meeting: 12 }));
}

#[test]
fn a_length_of_time_and_a_time_of_the_day_are_read_or_refused_in_a_sentence() {
    for (text, seconds) in [("30s", 30), ("5m", 300), ("2h", 7200), ("1h30m", 5400)] {
        assert_eq!(
            parsed("read", &format!("--last {text}")),
            Ok(Order::Read(Read {
                last: Some(seconds),
                ..Read::default()
            })),
            "{text}"
        );
    }
    for wrong in ["", "5", "m", "0m", "5x", "-5m", "5m3", "five"] {
        let error = parse("read", &["--last", wrong]).unwrap_err();
        assert!(error.contains("--last"), "{wrong}: {error}");
    }
    for wrong in ["", "14", "25:00", "14:60", "14:00:61", "a:b", "14:00:00:00"] {
        let error = parse("read", &["--from", wrong]).unwrap_err();
        assert!(error.contains("--from"), "{wrong}: {error}");
        assert!(parse("read", &["--to", wrong]).is_err(), "{wrong}");
    }
}

#[test]
fn a_wrong_reading_command_line_is_an_error() {
    for (verb, line) in [
        ("list", "12"),
        ("list", "--follow"),
        ("read", "x"),
        ("read", "1 2"),
        ("read", "--after"),
        ("read", "--after x"),
        ("read", "--after -1"),
        ("read", "--wait"),
        ("read", "--follow --json"),
        ("read", "--last 5m --from 14:00"),
        ("read", "--last 5m --to 14:00"),
        ("export", "1 a b"),
        ("name", "1"),
        ("name", "x Sam"),
        ("name", "1 Sam Smith"),
        ("name", "1 Sam --meeting"),
        ("name", "1 Sam --meeting x"),
        ("delete", ""),
        ("delete", "x"),
        ("delete", "1 2"),
        ("delete", "1 --json"),
    ] {
        assert!(parsed(verb, line).is_err(), "{verb} {line}");
    }
}
