mod audio;
mod cli;
mod config;
mod daemon;
mod engine;
mod events;
mod media;
mod meeting;
mod meeting_cli;
mod meeting_read;
mod meeting_store;
mod output;
mod phrases;
mod rules;
mod setup;
mod stats;
mod steady;
mod update;
mod vocabulary;

use audio::{Microphone, PwOutput, PwRecord, WavFile};
use cli::Cli;
use config::{Config, Dirs};
use engine::CrispAsr;
use output::{Hyprland, Output, Paste, Ports, Timing, Wayland, Wtype};
use phrases::Fillers;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match Cli::parse(&args) {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("vocaline: {error}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vocaline: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    // A helper of the daemon's meeting serves its pipes, and nothing else.
    if let Cli::Helper(args) = &cli {
        return meeting::run_helper(args);
    }
    // The version needs no session: it answers outside one, in a build script or over ssh.
    if cli == Cli::Version {
        println!("{}", cli::version_line());
        return Ok(());
    }
    // Nor does the list of what is announced: a program asks before Vocaline ever ran.
    if cli == Cli::Events {
        let list =
            serde_json::to_string_pretty(&meeting::described()).map_err(|e| e.to_string())?;
        println!("{list}");
        return Ok(());
    }
    let dirs = Dirs::from_env()?;
    match cli {
        Cli::Help => println!("{}", cli::USAGE),
        Cli::Version | Cli::Events | Cli::Helper(_) => unreachable!("answered above"),
        Cli::Daemon {
            audio_file,
            computer_file,
        } => run_daemon(&dirs, audio_file.as_deref(), computer_file.as_deref())?,
        Cli::Meeting(order) => meeting_cli::run(order, &dirs, &mut std::io::stdout().lock())?,
        Cli::Command(command) => {
            println!("{}", cli::request(&dirs.socket(), &command.word())?.name());
        }
        Cli::Last => {
            for phrase in cli::last(&dirs.socket())? {
                println!("{phrase}");
            }
        }
        Cli::Teach { heard, wanted } => {
            vocabulary::teach(&dirs.vocabulary_file(), &heard, &wanted)?;
            println!("{} -> {}", heard.trim(), wanted.trim());
        }
        Cli::Stats { json } => {
            let skipped = stats::print(
                &stats::Store::new(dirs.stats_file()),
                jiff::Zoned::now().date(),
                json,
                &mut std::io::stdout().lock(),
            )?;
            if skipped > 0 {
                eprintln!("vocaline: {skipped} unreadable line(s) of the statistics skipped");
            }
        }
        Cli::Watch => cli::watch(&dirs.socket(), &mut std::io::stdout().lock())?,
        Cli::Update(request) => {
            let ports = update::Ports {
                api: &update::CurlApi,
                download: &setup::Curl,
                packages: &update::Pacman,
                unit: &meeting_cli::Systemd,
                daemon: &update::Socket(dirs.socket()),
                models: &update::ConfigModels(dirs.clone()),
                // `sudo` and `pacman` ask on the terminal: stdin tells whether there is one.
                terminal: std::io::stdin().is_terminal(),
                scratch: &std::env::temp_dir(),
            };
            update::update(request, &ports, &mut std::io::stdout().lock())?;
        }
        Cli::Setup => {
            let mut out = std::io::stdout().lock();
            let config = setup::configure(&dirs, &setup::NvidiaSmi, &mut out)?;
            setup::setup(
                &setup::wanted_all(&config.engine, &dirs),
                setup::CATALOGUE,
                &setup::Curl,
                &mut out,
            )?;
        }
    }
    Ok(())
}

fn run_daemon(
    dirs: &Dirs,
    audio_file: Option<&Path>,
    computer_file: Option<&Path>,
) -> Result<(), String> {
    let config = Config::load(dirs)?;
    let mic: Arc<dyn Microphone> = match audio_file {
        Some(path) => Arc::new(WavFile::new(path)),
        None => Arc::new(PwRecord),
    };
    let computer: Arc<dyn Microphone> = match computer_file {
        Some(path) => Arc::new(WavFile::new(path)),
        None => Arc::new(PwOutput),
    };
    let transcriber = Arc::new(meeting::CrispServer::new(
        config.engine.clone(),
        config.meeting.backend,
    ));
    let voices = Arc::new(meeting::HelperVoices::new(
        &config.engine.command,
        dirs.voice_model(),
    ));
    let fillers = Fillers::new(&config.text.filler_words);
    let engine = Arc::new(CrispAsr::new(config.engine));
    let socket = dirs.socket();
    let listener = daemon::bind(&socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    eprintln!("vocaline: listening for commands on {}", socket.display());
    let hold = Duration::from_millis(config.key.hold_ms);
    let paste = config.output.paste.then(|| {
        Box::new(Output::spawn(
            Ports {
                desktop: Arc::new(Hyprland),
                clipboard: Arc::new(Wayland),
                keyboard: Arc::new(Wtype),
            },
            Timing::default(),
        )) as Box<dyn Paste>
    });
    let daemon = daemon::spawn_recording(
        Some(Box::new(stats::Store::new(dirs.stats_file()))),
        Arc::clone(&mic),
        engine,
        paste,
        hold,
        Arc::new(Instant::now),
        dirs.vocabulary_file(),
        fillers.clone(),
        config.rule,
        media::Pauser::for_config(&config.media, Arc::new(media::Mpris)),
    );
    // The meeting does not pause the media players: it is not given them.
    let meetings = meeting::Meetings::new(
        meeting::Ports {
            mic,
            computer,
            transcriber,
            voices,
            echo: Arc::new(meeting::HelperEcho),
            clock: Arc::new(meeting::SystemClock),
        },
        meeting::Places {
            store: dirs.meetings_file(),
            sound: dirs.meetings_sound(),
            vocabulary: dirs.vocabulary_file(),
            kept_audio: config
                .meeting
                .keep_audio
                .then(|| dirs.meetings_kept_audio()),
        },
        fillers,
        daemon.state(),
    );
    // A meeting announces itself to whoever listens on the session bus: a dictation does not.
    meetings.announce_with(Arc::new(meeting::System), config.meeting.every);
    // The stream is wired to the meetings first: what recovery tells is not lost.
    let daemon = daemon.with_meetings(meetings.clone());
    // On a thread of its own: the socket answers at once, and a dictation is not delayed.
    meetings.recover();
    daemon::serve(listener, daemon);
    Ok(())
}
