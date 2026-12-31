//! The command line: the daemon, and the commands that talk to it through its socket.

use crate::daemon::{Answer, Command};
use crate::events::State;
use crate::meeting_cli;
use crate::update::Request;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// The package passes its own version (`0.2.0-beta.7`, from `tools/version.sh`); a plain
/// `cargo build` says the one of Cargo.toml.
pub const VERSION: &str = match option_env!("VOCALINE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// What `--version` prints: the version and the commit the package was built from, or the
/// admission that nobody packaged this build (a `cargo build` knows no commit).
pub fn version_line() -> String {
    describe(VERSION, option_env!("VOCALINE_COMMIT"))
}

fn describe(version: &str, commit: Option<&str>) -> String {
    match commit {
        Some(commit) => format!("vocaline {version} ({commit})"),
        None => format!("vocaline {version} (built by hand)"),
    }
}

pub const USAGE: &str = "\
usage: vocaline <command>

  daemon [--audio-file <wav>] [--computer-file <wav>]
                               own the microphone and the engine; with --audio-file, each
                               dictation and meeting plays that 16 kHz mono recording instead
                               of the microphone; with --computer-file, a meeting plays that
                               one instead of the sound of the computer
  press [--rule <name>]        the key went down: stop when listening, otherwise start; with
                               --rule, the rule of that name governs the dictation it starts
  release                      the key went up: stop if it was held long enough (hold-to-talk)
  start [--no-paste | --rule <name>]
                               start listening; with --no-paste, the final phrases are only
                               in the event stream, nothing is pasted; with --rule, the rule
                               of that name governs the dictation, whatever the window
  stop                         stop listening; the open phrase is finalised
  toggle                       start, or stop
  status                       print the state: idle, loading, listening or stopping
  watch                        print the event stream, one JSON object per line
  last                         print the last final phrases of this session, one per line
  teach \"<heard>\" \"<wanted>\"  add an entry to the vocabulary: what the model writes, and
                               what you want instead (read from the next dictation on)
  stats [--json]               print how much you dictated (today, the last 7 days, all
                               time) by day and by application, and the time from the stop
                               to the paste; with --json, one JSON object. Reads the file
                               the daemon keeps, so the daemon need not run
  meeting start [--title <t>] [--room] [--yes] [--every <pace>] [--json]
                               record a meeting: the microphone (Me, or several people with
                               --room) and the sound of the computer, written as it goes;
                               everyone recorded must be told: asked once in a terminal,
                               --yes says it; its progress is announced to the programs that
                               listen every <pace> (1m to 60m, or never; [meeting] every
                               says it when none is given)
  meeting every <pace>         change how often the progress of the meeting going on is
                               announced: 1m to 60m, or never
  meeting pause | resume       stop hearing the meeting for a while, then hear it again
  meeting stop [--wait] [--json]
                               stop recording; what is left is written after; with --wait,
                               answer once everything is written
  meeting status [--json]      the meeting going on, how far behind its text is, and the pace
                               of its announcements
  meeting list [--json]        the meetings, the most recent first
  meeting read [<n>] [--after <turn>] [--from 14:00] [--to 14:10] [--last 5m] [--follow]
               [--json]        what was said in a meeting (the one going on, otherwise the
                               last); --after gives only what is written after that turn, with
                               no hole and no repeat: how a program goes on from where it was
  meeting export [<n>] [<path>]
                               write a meeting as a Markdown file; with no path, a new file
                               in the current folder named after its date and title
  meeting name <voice> <name> [--meeting <n>]
                               give a voice of a meeting the name of a person
  meeting delete <n>           delete a meeting that is over: its text, its voices, its sound
  events --json                every event Vocaline announces on the session bus: its name, when
                               it comes, its fields and an example. It needs no daemon
  setup                        download the model and the VAD model the configuration names,
                               if they are missing; their size is shown first
  update [--beta | --stable | --version <v>]
                               move the installed package to a release of GitHub, forward or
                               back: with nothing, the latest of what is installed (a beta
                               stays on the betas); --beta, the latest beta (or the latest
                               stable release, if it is above it); --stable, the latest
                               stable release, even when it is older than what is installed;
                               --version, that one, such as 0.2.0-beta.7 or 0.2.0. It checks
                               the package against the sha256 GitHub publishes, then runs
                               `sudo pacman -U` in the terminal, which asks for the
                               confirmation, and `vocaline setup` for the models it lacks.
                               Nothing is cut: it refuses while a meeting or a dictation
                               goes on. The service is started again if it ran
  --version                    print the version and the commit it was built from";

#[derive(Debug, PartialEq)]
pub enum Cli {
    Daemon {
        audio_file: Option<PathBuf>,
        computer_file: Option<PathBuf>,
    },
    Meeting(meeting_cli::Order),
    Command(Command),
    Watch,
    Last,
    Teach {
        heard: String,
        wanted: String,
    },
    Stats {
        json: bool,
    },
    /// What is announced with bugle, as JSON.
    Events,
    Setup,
    Update(Request),
    Version,
    Help,
    /// `meeting-helper …`: what a meeting runs apart from the daemon; never typed.
    Helper(Vec<String>),
}

impl Cli {
    pub fn parse(args: &[String]) -> Result<Cli, String> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["daemon", options @ ..] => daemon_options(options),
            ["meeting", words @ ..] => meeting_cli::parse(words).map(Cli::Meeting),
            ["start", "--no-paste"] => Ok(Cli::Command(Command::StartNoPaste)),
            [verb @ ("start" | "press"), "--rule", name] => {
                Command::parse(&format!("{verb} --rule {name}"))
                    .map(Cli::Command)
                    .ok_or_else(|| format!("a rule name is one word, not {name:?}"))
            }
            ["watch"] => Ok(Cli::Watch),
            ["last"] => Ok(Cli::Last),
            ["teach", heard, wanted] => Ok(Cli::Teach {
                heard: heard.to_string(),
                wanted: wanted.to_string(),
            }),
            ["stats"] => Ok(Cli::Stats { json: false }),
            ["stats", "--json"] => Ok(Cli::Stats { json: true }),
            ["events", "--json"] => Ok(Cli::Events),
            ["events", ..] => Err("events: expected --json".into()),
            ["setup"] => Ok(Cli::Setup),
            ["update", options @ ..] => update_options(options).map(Cli::Update),
            ["meeting-helper", rest @ ..] => Ok(Cli::Helper(
                rest.iter().map(|word| word.to_string()).collect(),
            )),
            ["help" | "--help" | "-h"] => Ok(Cli::Help),
            ["--version" | "-V"] => Ok(Cli::Version),
            [word] => Command::parse(word)
                .map(Cli::Command)
                .ok_or_else(|| format!("unknown command: {word}")),
            _ => Err("expected one command".into()),
        }
    }
}

fn update_options(words: &[&str]) -> Result<Request, String> {
    match words {
        [] => Ok(Request::Same),
        ["--beta"] => Ok(Request::Beta),
        ["--stable"] => Ok(Request::Stable),
        ["--version", version] => version.parse().map(Request::Version),
        ["--version"] => Err("update: --version wants a version, such as 0.2.0-beta.7".into()),
        _ => Err("update: expected nothing, --beta, --stable or --version <version>".into()),
    }
}

fn daemon_options(mut words: &[&str]) -> Result<Cli, String> {
    let (mut audio_file, mut computer_file) = (None, None);
    while let [option, path, rest @ ..] = words {
        match *option {
            "--audio-file" => audio_file = Some(PathBuf::from(path)),
            "--computer-file" => computer_file = Some(PathBuf::from(path)),
            _ => break,
        }
        words = rest;
    }
    match words {
        [] => Ok(Cli::Daemon {
            audio_file,
            computer_file,
        }),
        _ => Err(format!("daemon: unexpected {:?}", words.join(" "))),
    }
}

/// Sends `command` to the daemon and returns the state it reached.
pub fn request(socket: &Path, command: &str) -> Result<State, String> {
    match ask(socket, command)? {
        Answer {
            state: Some(state), ..
        } => Ok(state),
        Answer {
            error: Some(error), ..
        } => Err(error),
        answer => Err(format!("unexpected answer from the daemon: {answer:?}")),
    }
}

/// The last final phrases of the daemon's session, oldest first.
pub fn last(socket: &Path) -> Result<Vec<String>, String> {
    match ask(socket, "last")? {
        Answer {
            phrases: Some(phrases),
            ..
        } => Ok(phrases),
        Answer {
            error: Some(error), ..
        } => Err(error),
        answer => Err(format!("unexpected answer from the daemon: {answer:?}")),
    }
}

fn ask(socket: &Path, command: &str) -> Result<Answer, String> {
    let mut stream = connect(socket)?;
    writeln!(stream, "{command}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|_| format!("unexpected answer from the daemon: {line:?}"))
}

/// Copies the event stream to `out` until the daemon goes away.
pub fn watch(socket: &Path, out: &mut impl Write) -> Result<(), String> {
    let mut stream = connect(socket)?;
    writeln!(stream, "watch").map_err(|e| e.to_string())?;
    for line in BufReader::new(stream).lines() {
        let line = line.map_err(|e| e.to_string())?;
        // A reader on the other side of a pipe wants each event as it happens.
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn connect(socket: &Path) -> Result<UnixStream, String> {
    UnixStream::connect(socket).map_err(|e| {
        format!(
            "no daemon on {} ({e}); start it with `vocaline daemon`",
            socket.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn each_command_is_read_from_its_word() {
        assert_eq!(
            Cli::parse(&args(&["daemon"])),
            Ok(Cli::Daemon {
                audio_file: None,
                computer_file: None
            })
        );
        assert_eq!(
            Cli::parse(&args(&["daemon", "--audio-file", "a.wav"])),
            Ok(Cli::Daemon {
                audio_file: Some("a.wav".into()),
                computer_file: None
            })
        );
        assert_eq!(
            Cli::parse(&args(&[
                "daemon",
                "--audio-file",
                "a.wav",
                "--computer-file",
                "c.wav"
            ])),
            Ok(Cli::Daemon {
                audio_file: Some("a.wav".into()),
                computer_file: Some("c.wav".into())
            })
        );
        assert_eq!(
            Cli::parse(&args(&["start"])),
            Ok(Cli::Command(Command::Start))
        );
        assert_eq!(
            Cli::parse(&args(&["stop"])),
            Ok(Cli::Command(Command::Stop))
        );
        assert_eq!(
            Cli::parse(&args(&["toggle"])),
            Ok(Cli::Command(Command::Toggle))
        );
        assert_eq!(
            Cli::parse(&args(&["press"])),
            Ok(Cli::Command(Command::Press))
        );
        assert_eq!(
            Cli::parse(&args(&["release"])),
            Ok(Cli::Command(Command::Release))
        );
        assert_eq!(
            Cli::parse(&args(&["status"])),
            Ok(Cli::Command(Command::Status))
        );
        assert_eq!(
            Cli::parse(&args(&["start", "--no-paste"])),
            Ok(Cli::Command(Command::StartNoPaste))
        );
        assert_eq!(
            Cli::parse(&args(&["start", "--rule", "terminal"])),
            Ok(Cli::Command(Command::StartRule("terminal".into())))
        );
        assert_eq!(
            Cli::parse(&args(&["press", "--rule", "chat"])),
            Ok(Cli::Command(Command::PressRule("chat".into())))
        );
        assert_eq!(Cli::parse(&args(&["watch"])), Ok(Cli::Watch));
        assert_eq!(Cli::parse(&args(&["setup"])), Ok(Cli::Setup));
        assert_eq!(Cli::parse(&args(&["--help"])), Ok(Cli::Help));
        assert_eq!(Cli::parse(&args(&["--version"])), Ok(Cli::Version));
        assert_eq!(Cli::parse(&args(&["-V"])), Ok(Cli::Version));
        assert_eq!(Cli::parse(&args(&["last"])), Ok(Cli::Last));
        assert_eq!(
            Cli::parse(&args(&["teach", "foo bar", "Foobar"])),
            Ok(Cli::Teach {
                heard: "foo bar".into(),
                wanted: "Foobar".into()
            })
        );
    }

    #[test]
    fn each_form_of_update_is_read() {
        let update = |words: &[&str]| Cli::parse(&args(words));
        assert_eq!(update(&["update"]), Ok(Cli::Update(Request::Same)));
        assert_eq!(
            update(&["update", "--beta"]),
            Ok(Cli::Update(Request::Beta))
        );
        assert_eq!(
            update(&["update", "--stable"]),
            Ok(Cli::Update(Request::Stable))
        );
        assert_eq!(
            update(&["update", "--version", "0.2.0-beta.7"]),
            Ok(Cli::Update(Request::Version(
                "0.2.0-beta.7".parse().unwrap()
            )))
        );
        assert_eq!(
            update(&["update", "--version", "v0.2.0"]),
            Ok(Cli::Update(Request::Version("0.2.0".parse().unwrap())))
        );
        for wrong in [
            &["update", "--beta", "--stable"][..],
            &["update", "--version"],
            &["update", "--version", "latest"],
            &["update", "--version", "0.2.0", "--beta"],
            &["update", "--yes"],
            &["update", "0.2.0"],
        ] {
            assert!(update(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn events_is_read_with_json_only() {
        assert_eq!(Cli::parse(&args(&["events", "--json"])), Ok(Cli::Events));
        for wrong in [&["events"][..], &["events", "--json", "more"]] {
            assert!(Cli::parse(&args(wrong)).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn stats_is_read_with_or_without_json() {
        assert_eq!(
            Cli::parse(&args(&["stats"])),
            Ok(Cli::Stats { json: false })
        );
        assert_eq!(
            Cli::parse(&args(&["stats", "--json"])),
            Ok(Cli::Stats { json: true })
        );
        assert!(Cli::parse(&args(&["stats", "--xml"])).is_err());
        assert!(Cli::parse(&args(&["stats", "--json", "now"])).is_err());
    }

    #[test]
    fn the_version_of_a_package_names_its_commit() {
        assert_eq!(
            describe("0.2.0-beta.7", Some("bd549b5")),
            "vocaline 0.2.0-beta.7 (bd549b5)"
        );
    }

    #[test]
    fn the_version_of_a_build_made_by_hand_says_so() {
        assert_eq!(describe("0.2.0", None), "vocaline 0.2.0 (built by hand)");
    }

    #[test]
    fn a_build_given_no_version_says_the_one_of_cargo_toml() {
        if option_env!("VOCALINE_VERSION").is_none() {
            assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        }
    }

    #[test]
    fn a_wrong_command_line_is_an_error() {
        assert!(Cli::parse(&args(&[])).is_err());
        assert!(Cli::parse(&args(&["dance"])).is_err());
        assert!(Cli::parse(&args(&["start", "now"])).is_err());
        assert!(Cli::parse(&args(&["daemon", "--audio-file"])).is_err());
        assert!(Cli::parse(&args(&["start", "--rule"])).is_err());
        assert!(Cli::parse(&args(&["start", "--rule", ""])).is_err());
        assert!(Cli::parse(&args(&["start", "--rule", "two words"])).is_err());
        assert!(Cli::parse(&args(&["start", "--rule", "a", "--no-paste"])).is_err());
        assert!(Cli::parse(&args(&["release", "--rule", "a"])).is_err());
        assert!(Cli::parse(&args(&["toggle", "--rule", "a"])).is_err());
        assert!(Cli::parse(&args(&["last", "now"])).is_err());
        assert!(Cli::parse(&args(&["teach"])).is_err());
        assert!(Cli::parse(&args(&["teach", "foo bar"])).is_err());
        assert!(Cli::parse(&args(&["teach", "foo", "bar", "baz"])).is_err());
    }

    /// A daemon that answers one connection with `answer` and returns what it was asked.
    fn one_answer(name: &str, answer: &'static str) -> (PathBuf, thread::JoinHandle<String>) {
        let folder = std::env::temp_dir().join(format!("vocaline-cli-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(name);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let asked = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
            line
        });
        (path, asked)
    }

    #[test]
    fn a_command_is_sent_as_the_word_the_daemon_parses() {
        for command in [
            Command::StartRule("terminal".into()),
            Command::PressRule("chat".into()),
            Command::Start,
            Command::StartNoPaste,
            Command::Release,
        ] {
            assert_eq!(Command::parse(&command.word()), Some(command));
        }
    }

    #[test]
    fn a_rule_is_sent_to_the_daemon_on_the_command_line() {
        let (path, asked) = one_answer("rule.sock", "{\"state\":\"loading\"}\n");
        let command = Command::StartRule("terminal".into());
        assert_eq!(request(&path, &command.word()), Ok(State::Loading));
        assert_eq!(asked.join().unwrap(), "start --rule terminal\n");
    }

    #[test]
    fn a_command_returns_the_state_the_daemon_reached() {
        let (path, asked) = one_answer("state.sock", "{\"state\":\"loading\"}\n");
        assert_eq!(request(&path, "start"), Ok(State::Loading));
        assert_eq!(asked.join().unwrap(), "start\n");
    }

    #[test]
    fn a_refused_command_is_an_error_with_the_daemon_reason() {
        let (path, _) = one_answer("refused.sock", "{\"error\":\"still stopping\"}\n");
        assert_eq!(request(&path, "start"), Err("still stopping".into()));
    }

    #[test]
    fn no_daemon_is_an_error_that_says_how_to_start_it() {
        let error = request(Path::new("/nonexistent/vocaline.sock"), "status").unwrap_err();
        assert!(error.contains("vocaline daemon"), "{error}");
    }

    #[test]
    fn last_returns_the_phrases_the_daemon_kept() {
        let (path, asked) = one_answer("last.sock", "{\"phrases\":[\"Bonjour.\",\"Ça va ?\"]}\n");
        assert_eq!(last(&path), Ok(vec!["Bonjour.".into(), "Ça va ?".into()]));
        assert_eq!(asked.join().unwrap(), "last\n");
    }

    #[test]
    fn last_is_an_error_when_the_daemon_does_not_answer_with_phrases() {
        let (path, _) = one_answer("last-state.sock", "{\"state\":\"idle\"}\n");
        assert!(last(&path).is_err());
    }

    #[test]
    fn watch_copies_the_stream_line_by_line() {
        let lines = "{\"type\":\"hello\",\"version\":1}\n{\"type\":\"state\",\"state\":\"idle\"}\n";
        let (path, asked) = one_answer("watch.sock", lines);
        let mut out = Vec::new();
        watch(&path, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), lines);
        assert_eq!(asked.join().unwrap(), "watch\n");
    }
}
