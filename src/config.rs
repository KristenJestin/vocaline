//! What differs between machines: the engine binary, the model, the backend, the cadence.

use crate::meeting::Every;
use crate::phrases::DEFAULT_FILLERS;
use crate::rules::{self, Rule};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The engine binary when the configuration names none. The Arch package bundles CrispASR in
/// its own folder and sets `VOCALINE_ENGINE` at build time, so it never clashes with another
/// `crispasr` in `PATH`; a plain `cargo build` looks it up in `PATH`.
pub const DEFAULT_ENGINE: &str = match option_env!("VOCALINE_ENGINE") {
    Some(path) => path,
    None => "crispasr",
};

/// The model that tells the voices of a meeting apart (#65).
pub const VOICE_MODEL: &str = "Nemotron-3-Diarization.q8_0.gguf";

/// The folders Vocaline uses, from the XDG variables.
#[derive(Debug, Clone, PartialEq)]
pub struct Dirs {
    /// `$XDG_CONFIG_HOME/vocaline`: holds `config.toml` and `vocabulary.txt`.
    pub config: PathBuf,
    /// `$XDG_DATA_HOME/vocaline`: a relative model path is read from its `models` folder.
    pub data: PathBuf,
    /// `$XDG_RUNTIME_DIR`: holds the control socket.
    pub runtime: PathBuf,
}

impl Dirs {
    pub fn from_env() -> Result<Dirs, String> {
        Dirs::from_vars(|name| std::env::var_os(name).map(PathBuf::from))
    }

    fn from_vars(var: impl Fn(&str) -> Option<PathBuf>) -> Result<Dirs, String> {
        // The XDG specification says a relative value is invalid and must be ignored.
        let var = |name: &str| var(name).filter(|p| p.is_absolute());
        let home = var("HOME");
        let base = |name: &str, fallback: &str| {
            var(name)
                .or_else(|| home.as_ref().map(|h| h.join(fallback)))
                .ok_or_else(|| format!("neither {name} nor HOME is set"))
        };
        Ok(Dirs {
            config: base("XDG_CONFIG_HOME", ".config")?.join("vocaline"),
            data: base("XDG_DATA_HOME", ".local/share")?.join("vocaline"),
            runtime: var("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?,
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    pub fn vocabulary_file(&self) -> PathBuf {
        self.config.join("vocabulary.txt")
    }

    /// What the daemon keeps of each dictation: counts and durations, never text.
    pub fn stats_file(&self) -> PathBuf {
        self.data.join("stats.jsonl")
    }

    /// The model that tells the voices of a meeting apart, fetched by `vocaline setup`.
    pub fn voice_model(&self) -> PathBuf {
        self.data.join("models").join(VOICE_MODEL)
    }

    /// The meetings: one SQLite file, readable by its owner only.
    pub fn meetings_file(&self) -> PathBuf {
        self.data.join("meetings.db")
    }

    /// The sound of a meeting not yet written, a folder per meeting.
    pub fn meetings_sound(&self) -> PathBuf {
        self.data.join("meetings")
    }

    /// The whole sound of each meeting, when `[meeting] keep_audio` asks for it: a folder per
    /// meeting.
    pub fn meetings_kept_audio(&self) -> PathBuf {
        self.data.join("meeting-audio")
    }

    /// Kept once the user has said, in a terminal, that the people of their meetings are told.
    pub fn meeting_told_file(&self) -> PathBuf {
        self.data.join("meeting-told")
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("vocaline.sock")
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub engine: EngineConfig,
    pub key: KeyConfig,
    pub output: OutputConfig,
    pub media: MediaConfig,
    pub meeting: MeetingConfig,
    pub text: TextConfig,
    /// What a dictation does depending on its window, first match wins (see `rules`).
    pub rule: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Paste each final phrase where the dictation started; off, the phrases are only in the
    /// event stream (for a voice assistant).
    pub paste: bool,
}

impl Default for OutputConfig {
    fn default() -> OutputConfig {
        OutputConfig { paste: true }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    /// Pause the media players that are playing while a dictation runs, and play again the ones
    /// it paused.
    pub pause: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeetingConfig {
    /// Where the engine of a meeting runs. The model is the one of `[engine]`.
    pub backend: Backend,
    /// Keep the whole sound of each meeting beside the text; off, nothing of the sound is left
    /// once a meeting is written.
    pub keep_audio: bool,
    /// How often the progress of a meeting is announced to the programs that listen
    /// (docs/events.md): whole minutes from `1m` to `60m`, or `never`.
    pub every: Every,
}

impl Default for MeetingConfig {
    fn default() -> MeetingConfig {
        // The GPU is the dictation's: a meeting decodes each piece once, which the CPU keeps up
        // with (#65).
        MeetingConfig {
            backend: Backend::Cpu,
            keep_audio: false,
            every: Every::DEFAULT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TextConfig {
    /// Hesitations the engine writes, dropped from every phrase with the punctuation that hangs
    /// on them; whole words, case and accents ignored. Empty: nothing is dropped.
    pub filler_words: Vec<String>,
}

impl Default for TextConfig {
    fn default() -> TextConfig {
        TextConfig {
            filler_words: DEFAULT_FILLERS.map(String::from).to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyConfig {
    /// A key held at least this long stops the dictation on release; a shorter press is a tap
    /// that leaves it listening.
    pub hold_ms: u64,
}

impl Default for KeyConfig {
    fn default() -> KeyConfig {
        KeyConfig { hold_ms: 250 }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineConfig {
    /// The `crispasr` binary: a path, or a name looked up in `PATH`.
    pub command: PathBuf,
    /// The GGUF model, Parakeet or Canary: crispasr knows which from the file. A relative path
    /// is read from `$XDG_DATA_HOME/vocaline/models`.
    pub model: PathBuf,
    /// The Silero VAD model, read like `model`; `auto` lets CrispASR fetch and cache it itself.
    pub vad_model: String,
    pub backend: Backend,
    pub language: String,
    /// How often the open utterance is decoded again (a partial).
    pub partial_ms: u32,
    /// How often the open utterance is decoded again to show the partial text, apart from
    /// `partial_ms`, which also sets how soon the end of a phrase is seen. Not set: crispasr
    /// follows the step. 0: no partial text, only the finals.
    pub partial_decode_ms: Option<u32>,
    /// The silence that ends a phrase (a final).
    pub final_silence_ms: u32,
    /// A phrase under 2 s is decoded again with up to this many seconds of the audio before
    /// it, so a short French phrase is not heard as English. It needs the patched crispasr of
    /// the package; 0 passes nothing, for an upstream crispasr, which does not know the option.
    pub short_context_sec: u32,
}

impl Default for EngineConfig {
    fn default() -> EngineConfig {
        EngineConfig {
            command: PathBuf::from(DEFAULT_ENGINE),
            model: PathBuf::from("parakeet-tdt-0.6b-v3-q8_0.gguf"),
            vad_model: "ggml-silero-v6.2.0.bin".into(),
            backend: Backend::Cuda,
            language: "fr".into(),
            partial_ms: 400,
            partial_decode_ms: None,
            final_silence_ms: 700,
            short_context_sec: 10,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Cuda,
    Vulkan,
    Cpu,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Cuda => "cuda",
            Backend::Vulkan => "vulkan",
            Backend::Cpu => "cpu",
        }
    }
}

impl Config {
    /// Reads the configuration file of `dirs`; a missing file means the defaults.
    pub fn load(dirs: &Dirs) -> Result<Config, String> {
        let path = dirs.config_file();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Config::parse(&text, dirs).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn parse(text: &str, dirs: &Dirs) -> Result<Config, String> {
        let mut config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        let models = dirs.data.join("models");
        config.engine.model = models.join(expand_home(&config.engine.model));
        if config.engine.vad_model != "auto" {
            let vad = models.join(expand_home(Path::new(&config.engine.vad_model)));
            config.engine.vad_model = vad.to_string_lossy().into_owned();
        }
        config.engine.command = expand_home(&config.engine.command);
        rules::check(&config.rule)?;
        Ok(config)
    }
}

/// `~/x` is what people write in a configuration file; the shell is not there to expand it.
fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> Dirs {
        Dirs {
            config: "/cfg/vocaline".into(),
            data: "/data/vocaline".into(),
            runtime: "/run/user/1".into(),
        }
    }

    #[test]
    fn defaults_are_the_values_of_the_issue() {
        let config = Config::parse("", &dirs()).unwrap();
        let engine = config.engine;
        assert_eq!(engine.command, PathBuf::from(DEFAULT_ENGINE));
        assert_eq!(
            engine.model,
            PathBuf::from("/data/vocaline/models/parakeet-tdt-0.6b-v3-q8_0.gguf")
        );
        assert_eq!(
            engine.vad_model,
            "/data/vocaline/models/ggml-silero-v6.2.0.bin"
        );
        assert_eq!(engine.backend, Backend::Cuda);
        assert_eq!(engine.language, "fr");
        assert_eq!(engine.partial_ms, 400);
        assert_eq!(engine.final_silence_ms, 700);
    }

    #[test]
    fn the_key_holds_for_250_ms_by_default_and_the_file_can_change_it() {
        assert_eq!(Config::parse("", &dirs()).unwrap().key.hold_ms, 250);
        let config = Config::parse("[key]\nhold_ms = 400", &dirs()).unwrap();
        assert_eq!(config.key.hold_ms, 400);
    }

    #[test]
    fn the_media_section_is_read_from_the_configuration() {
        assert!(!Config::parse("", &dirs()).unwrap().media.pause);
        let config = Config::parse("[media]\npause = true", &dirs()).unwrap();
        assert!(config.media.pause);
    }

    #[test]
    fn a_meeting_is_decoded_on_the_cpu_unless_the_file_says_otherwise() {
        assert_eq!(
            Config::parse("", &dirs()).unwrap().meeting.backend,
            Backend::Cpu
        );
        let config = Config::parse("[meeting]\nbackend = \"cuda\"", &dirs()).unwrap();
        assert_eq!(config.meeting.backend, Backend::Cuda);
    }

    #[test]
    fn the_progress_of_a_meeting_is_announced_every_ten_minutes_unless_the_file_says_otherwise() {
        let every = |text: &str| Config::parse(text, &dirs()).map(|c| c.meeting.every);
        assert_eq!(every(""), Ok(Every::Minutes(10)));
        assert_eq!(every("[meeting]\nevery = \"1m\""), Ok(Every::Minutes(1)));
        assert_eq!(every("[meeting]\nevery = \"60m\""), Ok(Every::Minutes(60)));
        assert_eq!(every("[meeting]\nevery = \"never\""), Ok(Every::Never));
        // What is not a pace is refused with the values that are.
        for wrong in ["0m", "61m", "10", "often", "", "1.5m", "-5m"] {
            let refused = every(&format!("[meeting]\nevery = \"{wrong}\"")).unwrap_err();
            assert!(
                refused.contains("1m to 60m, or never"),
                "{wrong}: {refused}"
            );
        }
    }

    #[test]
    fn pasting_is_on_by_default_and_the_file_can_turn_it_off() {
        assert!(Config::parse("", &dirs()).unwrap().output.paste);
        let config = Config::parse("[output]\npaste = false", &dirs()).unwrap();
        assert!(!config.output.paste);
    }

    #[test]
    fn the_filler_words_are_the_ones_of_the_issue_and_the_file_can_change_the_list() {
        let words = Config::parse("", &dirs()).unwrap().text.filler_words;
        assert_eq!(
            words,
            ["euh", "heu", "euhm", "hum", "hmm", "mmh", "uh", "um", "mm"]
        );
        let text = "[text]\nfiller_words = [\"euh\", \"bof\"]";
        let words = Config::parse(text, &dirs()).unwrap().text.filler_words;
        assert_eq!(words, ["euh", "bof"]);
        let text = "[text]\nfiller_words = []";
        assert!(
            Config::parse(text, &dirs())
                .unwrap()
                .text
                .filler_words
                .is_empty()
        );
    }

    #[test]
    fn the_file_overrides_what_differs_between_machines() {
        let text = r#"
            [engine]
            command = "/opt/crispasr/crispasr"
            model = "/models/parakeet-q4_k.gguf"
            backend = "cpu"
            language = "en"
            partial_ms = 800
            final_silence_ms = 1000
        "#;
        let engine = Config::parse(text, &dirs()).unwrap().engine;
        assert_eq!(engine.command, PathBuf::from("/opt/crispasr/crispasr"));
        assert_eq!(engine.model, PathBuf::from("/models/parakeet-q4_k.gguf"));
        assert_eq!(engine.backend, Backend::Cpu);
        assert_eq!(engine.language, "en");
        assert_eq!(engine.partial_ms, 800);
        assert_eq!(engine.final_silence_ms, 1000);
    }

    #[test]
    fn the_partial_decode_cadence_is_not_set_by_default() {
        let config = Config::parse("", &dirs()).unwrap();
        assert_eq!(config.engine.partial_decode_ms, None);
    }

    #[test]
    fn the_file_can_set_the_partial_decode_cadence_apart_from_the_step() {
        let text = "[engine]\npartial_ms = 400\npartial_decode_ms = 1500";
        let engine = Config::parse(text, &dirs()).unwrap().engine;
        assert_eq!(engine.partial_ms, 400);
        assert_eq!(engine.partial_decode_ms, Some(1500));
    }

    #[test]
    fn a_partial_decode_cadence_of_zero_is_kept_as_zero() {
        let text = "[engine]\npartial_decode_ms = 0";
        let engine = Config::parse(text, &dirs()).unwrap().engine;
        assert_eq!(engine.partial_decode_ms, Some(0));
    }

    #[test]
    fn a_negative_or_not_a_number_partial_decode_cadence_is_an_error() {
        for value in ["-1", "\"fast\"", "1.5", "true"] {
            let text = format!("[engine]\npartial_decode_ms = {value}");
            let error = Config::parse(&text, &dirs()).unwrap_err();
            assert!(error.contains("partial_decode_ms"), "{value}: {error}");
        }
    }

    #[test]
    fn short_finals_get_10_s_of_context_by_default() {
        let config = Config::parse("", &dirs()).unwrap();
        assert_eq!(config.engine.short_context_sec, 10);
    }

    #[test]
    fn the_file_can_change_the_short_context_or_turn_it_off() {
        let engine = Config::parse("[engine]\nshort_context_sec = 4", &dirs())
            .unwrap()
            .engine;
        assert_eq!(engine.short_context_sec, 4);
        let engine = Config::parse("[engine]\nshort_context_sec = 0", &dirs())
            .unwrap()
            .engine;
        assert_eq!(engine.short_context_sec, 0);
    }

    #[test]
    fn a_negative_or_not_a_number_short_context_is_an_error() {
        for value in ["-1", "\"long\"", "1.5", "true"] {
            let text = format!("[engine]\nshort_context_sec = {value}");
            let error = Config::parse(&text, &dirs()).unwrap_err();
            assert!(error.contains("short_context_sec"), "{value}: {error}");
        }
    }

    #[test]
    fn a_relative_model_is_read_from_the_data_folder() {
        let text = "[engine]\nmodel = \"other.gguf\"";
        let engine = Config::parse(text, &dirs()).unwrap().engine;
        assert_eq!(
            engine.model,
            PathBuf::from("/data/vocaline/models/other.gguf")
        );
    }

    #[test]
    fn there_is_no_rule_by_default() {
        assert!(Config::parse("", &dirs()).unwrap().rule.is_empty());
    }

    #[test]
    fn rules_are_read_in_the_order_of_the_file() {
        let text = r#"
            [[rule]]
            name = "terminal"
            class = "foot"
            enter = true
            drop_period = true

            [[rule]]
            name = "chat"
            class = "org.example.*"
            enter = true
            vocabulary = ["foo bar -> Foobar"]

            [[rule]]
            name = "silent"
            paste = false
        "#;
        let rules = Config::parse(text, &dirs()).unwrap().rule;
        let names: Vec<_> = rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["terminal", "chat", "silent"]);
        assert!(rules[0].paste && rules[0].enter && rules[0].drop_period);
        assert_eq!(rules[1].class.as_deref(), Some("org.example.*"));
        assert_eq!(rules[1].vocabulary, ["foo bar -> Foobar"]);
        assert!(!rules[2].paste && rules[2].class.is_none());
    }

    #[test]
    fn a_rule_with_an_unknown_key_or_a_bad_vocabulary_is_an_error() {
        let error = Config::parse("[[rule]]\nname = \"a\"\nenter_twice = true", &dirs());
        assert!(error.unwrap_err().contains("enter_twice"));
        let text = "[[rule]]\nname = \"a\"\nvocabulary = [\"no arrow\"]";
        assert!(Config::parse(text, &dirs()).unwrap_err().contains("rule a"));
        let text = "[[rule]]\nname = \"a\"\n[[rule]]\nname = \"a\"";
        assert!(Config::parse(text, &dirs()).is_err());
    }

    #[test]
    fn a_relative_vad_model_is_read_from_the_data_folder_and_auto_is_left_to_crispasr() {
        let text = "[engine]\nvad_model = \"silero.bin\"";
        let engine = Config::parse(text, &dirs()).unwrap().engine;
        assert_eq!(engine.vad_model, "/data/vocaline/models/silero.bin");
        let text = "[engine]\nvad_model = \"auto\"";
        assert_eq!(
            Config::parse(text, &dirs()).unwrap().engine.vad_model,
            "auto"
        );
    }

    #[test]
    fn a_build_without_a_bundled_engine_looks_crispasr_up_in_path() {
        if option_env!("VOCALINE_ENGINE").is_none() {
            assert_eq!(DEFAULT_ENGINE, "crispasr");
        }
    }

    #[test]
    fn an_unknown_key_is_an_error_not_a_silent_default() {
        let error = Config::parse("[engine]\npartial = 400", &dirs()).unwrap_err();
        assert!(error.contains("partial"), "{error}");
    }

    #[test]
    fn an_unknown_backend_is_an_error() {
        assert!(Config::parse("[engine]\nbackend = \"metal\"", &dirs()).is_err());
    }

    #[test]
    fn a_missing_file_means_the_defaults() {
        let folder = std::env::temp_dir().join(format!("vocaline-config-{}", std::process::id()));
        let dirs = Dirs {
            config: folder.join("vocaline"),
            ..dirs()
        };
        assert_eq!(
            Config::load(&dirs).unwrap(),
            Config::parse("", &dirs).unwrap()
        );
    }

    #[test]
    fn the_folders_follow_xdg_and_fall_back_on_home() {
        let vars = |name: &str| match name {
            "HOME" => Some(PathBuf::from("/home/u")),
            "XDG_RUNTIME_DIR" => Some(PathBuf::from("/run/user/1")),
            "XDG_CONFIG_HOME" => Some(PathBuf::from("/tmp/cfg")),
            "XDG_DATA_HOME" => Some(PathBuf::from("relative/ignored")),
            _ => None,
        };
        let dirs = Dirs::from_vars(vars).unwrap();
        assert_eq!(
            dirs.config_file(),
            PathBuf::from("/tmp/cfg/vocaline/config.toml")
        );
        assert_eq!(dirs.data, PathBuf::from("/home/u/.local/share/vocaline"));
        assert_eq!(dirs.socket(), PathBuf::from("/run/user/1/vocaline.sock"));
    }

    #[test]
    fn the_statistics_are_kept_in_the_data_folder() {
        let dirs = Dirs {
            data: PathBuf::from("/home/u/.local/share/vocaline"),
            ..dirs()
        };
        assert_eq!(
            dirs.stats_file(),
            PathBuf::from("/home/u/.local/share/vocaline/stats.jsonl")
        );
    }

    #[test]
    fn the_meetings_are_kept_in_the_data_folder() {
        let dirs = Dirs {
            data: PathBuf::from("/home/u/.local/share/vocaline"),
            ..dirs()
        };
        assert_eq!(
            dirs.meetings_file(),
            PathBuf::from("/home/u/.local/share/vocaline/meetings.db")
        );
    }

    #[test]
    fn no_runtime_folder_is_an_error() {
        let vars = |name: &str| (name == "HOME").then(|| PathBuf::from("/home/u"));
        assert!(Dirs::from_vars(vars).is_err());
    }
}
