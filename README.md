# Vocaline

Local dictation for Linux: the phrase shows while you speak, and the dictation is pasted once, when it stops.
Parakeet through CrispASR, on the GPU when there is one. Nothing leaves the machine.

Work in progress: see the issues. Agents read `AGENTS.md`.

## Installing it (Arch Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/KristenJestin/vocaline/dev/install.sh | sh                 # the latest stable release
curl -fsSL https://raw.githubusercontent.com/KristenJestin/vocaline/dev/install.sh | sh -s -- --beta    # the latest beta
```

Run it as yourself, in a terminal. It downloads the package of that release, checks it against the
sha256 GitHub publishes, installs it with `sudo pacman -U` (which asks for your password and the
confirmation), downloads the models and starts the service. Run again, it does no harm: it hands
over to `vocaline update` (below), which is the command to use from then on.

CI builds the package. Every change that lands in `dev` publishes a beta of its own, a
pre-release that is never replaced: `v0.2.0-beta.7`, with the package as its file. The `N` is
the number of commits of `dev` since the last stable release: the same commit has the same
number, a later one a higher number, and a number may be skipped when two changes land
together. The ten latest betas are kept. A stable release is a tag `vX.Y.Z` on a commit of
`dev`, whose package says `X.Y.Z` (the tag must match `Cargo.toml`). The package spells a beta
`0.2.0beta7`, so pacman puts it after the release before it and before the one it leads to,
and `vocaline --version` says the version and the commit: `vocaline 0.2.0-beta.7 (bd549b5)`.
A build made by hand, outside the package, says `(built by hand)` in place of the commit.

The package installs `vocaline`, a systemd user unit, this documentation, and the engine under
`/usr/lib/vocaline/crispasr`: [CrispASR](https://github.com/CrispStrobe/CrispASR) 0.8.61 (MIT),
built from its source with Vocaline's patch (below), with the CUDA backend and the CPU backends,
which it loads at run time: the same binary runs on a machine without CUDA. For the `cuda`
backend, install `cuda` too. The `vulkan` backend is not in it: point `command` at CrispASR's
Vulkan bundle (below).
Removing the package leaves only your configuration and your models.

What the script runs once the package is there, as yourself:

```sh
vocaline setup                                   # downloads the models, their size shown first
systemctl --user enable --now vocaline.service   # the daemon, with the graphical session
```

`vocaline setup` downloads the model and the VAD model the configuration names into
`~/.local/share/vocaline/models`, checks their sha256, and leaves alone a file already there:
Parakeet TDT 0.6B v3 q8_0 (674 MB) and Silero VAD v6.2.0 (0.9 MB) by default, and the model that
tells the voices of a meeting apart, NVIDIA's Nemotron-3-Diarization q8_0 (107 MB, under the
[OpenMDW 1.1](https://openmdw.ai/license/1-1/) licence, which lets anyone download and use it). It knows
`parakeet-tdt-0.6b-v3-q8_0.gguf`, `-q5_0`, `-q4_k` (for a smaller machine) and
`canary-1b-v2-q8_0.gguf`; another file, put it in the models folder yourself.

Without an NVIDIA GPU (`nvidia-smi -L` lists none), `vocaline setup` sets the engine up for the
CPU. With no `config.toml` yet it writes this block, says so, and downloads the q4_k model:

```toml
[engine]
model = "parakeet-tdt-0.6b-v3-q4_k.gguf"
backend = "cpu"
partial_ms = 1500
```

On the CPU it takes about half the CPU of the default and keeps up with a long phrase; the
first grey text comes about a second later (1.7 s instead of 0.7 s). On a machine without a
GPU, `partial_decode_ms` goes further: the grey text is decoded on its own cadence while the
step stays short, so a phrase still ends as soon as the pause is heard. `0` decodes no grey text
at all (the engine still emits about one just before each final). A `config.toml` that
exists is never edited: if it does not set `backend`, setup prints the block for you to copy.

The unit is bound to `graphical-session.target`, which Hyprland started through `uwsm`
reaches. The daemon pastes through Wayland and asks Hyprland which window has the focus: the
user manager must have `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE` in its environment
(`uwsm` does it; otherwise `systemctl --user import-environment WAYLAND_DISPLAY
HYPRLAND_INSTANCE_SIGNATURE` at login).

## Updating it

`vocaline update` moves the installed package to a release of GitHub, forward or back:

```sh
vocaline update              # the latest of what is installed: a beta stays on the betas
vocaline update --beta       # the latest beta (or the latest stable release, if it is above it)
vocaline update --stable     # the latest stable release, even when it is older than what is installed
vocaline update --version 0.2.0-beta.7
```

It reads the releases from GitHub's public API (no token), says what is installed and what it
will install, downloads the package into a private folder, checks it against the sha256 GitHub
publishes (a package without one is refused), then runs `sudo pacman -U` on that file in your
terminal: `sudo` and pacman ask their own questions, and pacman asks you to confirm. Without a
terminal it installs nothing and prints the command to run in one. The folder is removed when it
ends, whatever the way. If what is installed is already what it would install, or is above the
latest release (`update` and `--beta` never go back, `--stable` and `--version` do), it says so
and downloads nothing. It goes to the network only when you run it: nothing updates by itself.

It never cuts what is going on: while a meeting is recorded, paused or still being written, or a
dictation is going on, it refuses in one sentence, and looks again after the download, just before
installing. Once installed, it runs `vocaline setup` of the new version, which downloads the
models that version needs and you do not have, then `vocaline.service` is started again if it was
running, and left stopped if it was not. If a meeting began while pacman waited for your answer,
the service is not restarted (it keeps running the old version; the command to restart it is
printed). If the setup fails, the version is installed all the same, and it says to run
`vocaline setup` again.

A Vocaline that the package did not install (built by hand, or run from another path) says it
cannot be updated this way.

## Choosing a model

Parakeet guesses the language by itself and ignores `language`: a short phrase can come out
in English (`allô` → `Hello?`). The package's engine cuts most of it (below), but not all.
**Canary 1B v2** obeys `language`, at a cost: on the same GPU
it takes about 3.5 times the CPU while you speak, 0.4 GB more VRAM and 0.15 s more before each
final. To use it, set `model = "canary-1b-v2-q8_0.gguf"` and run `vocaline setup` again.

## The engine's patch

Under 2 s, CrispASR never decodes a phrase again: its final is decoded on that short slice
alone, often too little for Parakeet to settle on the language, so a short French phrase comes
out in English. `packaging/arch/crispasr-short-context.patch` adds `--stream-short-context-sec
N` to CrispASR's stream mode: such a phrase is decoded again with up to N s of the audio before
it (from the previous phrase), and only the words after the silence between them are kept.
Vocaline passes 10 s (`short_context_sec`). On 144 short synthetic French phrases: not French
17 → 4, right 114 → 131, about 0.05 s more before a short final and 70 MiB more VRAM. With the
option off, CrispASR's output is the same as without the patch. The patch is Vocaline's own,
not part of CrispASR; it is installed with CrispASR's licence.

## Building it yourself

`cargo build --release` gives a `vocaline` that looks `crispasr` up in `PATH`; set `command`
to use another one. The package itself is built by `makepkg` in `packaging/arch`, CrispASR
with it (long: CUDA for six GPU architectures).

To build only the patched CrispASR, from a clone of it at `v0.8.61` with its submodules:

```sh
git apply /path/to/vocaline/packaging/arch/crispasr-short-context.patch
cmake -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=ON -DGGML_BACKEND_DL=ON \
  -DGGML_NATIVE=OFF -DGGML_CPU_ALL_VARIANTS=ON -DGGML_CUDA=ON \
  -DCMAKE_LIBRARY_OUTPUT_DIRECTORY="$PWD/build/bin" -DCMAKE_BUILD_WITH_INSTALL_RPATH=ON \
  -DCMAKE_INSTALL_RPATH='$ORIGIN'
cmake --build build --target crispasr-cli   # build/bin: crispasr and its libraries
```

`packaging/arch/PKGBUILD` has the exact flags. An upstream CrispASR (a release bundle:
`crispasr-linux-x86_64-cuda13.tar.gz`, `-vulkan`, or the CPU one) works too, without the
patch: it does not know the option and refuses to start with it, so set `short_context_sec = 0`.

## Configuration

`$XDG_CONFIG_HOME/vocaline/config.toml` (usually `~/.config/vocaline/config.toml`); every key is
optional, these are the defaults:

```toml
[engine]
command = "/usr/lib/vocaline/crispasr/crispasr" # the package's engine ("crispasr", from PATH, built by hand)
model = "parakeet-tdt-0.6b-v3-q8_0.gguf"      # or canary-1b-v2-q8_0.gguf; relative: read from ~/.local/share/vocaline/models
vad_model = "ggml-silero-v6.2.0.bin"          # relative: read from the models folder; "auto": CrispASR fetches it
backend = "cuda"                              # cuda, vulkan or cpu
language = "fr"
partial_ms = 400                              # the engine's step: how often it listens, so how soon the end of a phrase is seen
# partial_decode_ms = 1500                    # not set: the open phrase is decoded at every step; set, this often (0: no grey text, finals only)
final_silence_ms = 700                        # this much silence ends a phrase
short_context_sec = 10                        # a phrase under 2 s is decoded again with this much audio before it; 0: off (an upstream CrispASR)

[key]
hold_ms = 250                                 # a key held this long stops on release (see below)

[output]
paste = true                                  # false: the phrases are only in the event stream

[media]
pause = false                                 # true: the players that are playing (MPRIS) are paused while you dictate, then play again

[text]
filler_words = ["euh", "heu", "euhm", "hum", "hmm", "mmh", "uh", "um", "mm"]  # dropped from every phrase; []: off

[meeting]
backend = "cpu"                               # where a meeting is decoded (see "Meetings"); the model is the one of [engine]
keep_audio = false                            # true: the whole sound of each meeting is kept beside its text
every = "10m"                                 # how often a meeting announces its progress to the programs that listen: "1m" to "60m", or "never"
```

With `pause = true`, only the players Vocaline paused play again, and only if they are still paused.
It talks to the session bus through `busctl` (part of systemd); a player it cannot reach is a
warning in the log, never a failed dictation.

Rules per application are `[[rule]]` tables, none by default: see "Rules per application".

## Using it

```sh
vocaline daemon &      # owns the microphone (PipeWire, through pw-record) and the engine; or the unit
vocaline watch         # the event stream, one JSON object per line (docs/events.md)
vocaline start         # or stop, toggle, status
```

The model is loaded when listening starts and unloaded when it stops.
`vocaline daemon --audio-file speech.wav` plays a 16 kHz mono recording instead of the
microphone at each `start`: to try a machine without speaking.

## One key for hold and tap

Vocaline grabs no key: bind `vocaline press` to the key going down and `vocaline release` to the
same key going up. On Hyprland:

```
bind = SUPER, A, exec, vocaline press
bindr = SUPER, A, exec, vocaline release
```

Hold the key while you speak and release it to stop. Or tap it (shorter than `hold_ms`): it keeps
listening, and the next press stops it. Either way, the phrase being spoken is finalised first.
`start`, `stop` and `toggle` stay for a button or another program.

Showing the phrase while you speak is the desktop's job: any program (a bar, a notification, a
voice assistant) can read `vocaline watch`.

## Pasting

Nothing is written while you speak: the phrases are cut at each pause and decoded right away,
but only the event stream has them (a desktop shell can show them as a live preview). When the
dictation stops (key released, second tap, `stop`), its phrases are joined, in order, and pasted
once, as soon as the last open phrase is decoded. A dictation with no phrase pastes nothing.

The pause that cuts a phrase does not always end a sentence: the model punctuates each phrase
alone. When a phrase ends with an ellipsis (`...` or `…`) or with no closing mark (`.`, `!`,
`?`), the next one goes on from it: in the pasted text the ellipsis goes and the next phrase
starts lowercase (`Je voulais dire... Que ça marche.` is pasted as `Je voulais dire que ça
marche.`). A phrase that ended (`.`, `!`, `?`) is followed by a space and keeps its capital. A
capital that is not the start of a sentence stays: `I`, a word in capitals (`NASA`), a word with
a capital inside, a word your vocabulary writes with one. The ellipsis that ends the whole text
stays. Only the pasted text is joined: `vocaline last` and the event stream keep one phrase each,
as shown. With a rule's `drop_period`, the join comes first, then the period that ends the whole
text goes.

The text is pasted in the window that had the focus when the dictation started, even if the
focus moved since: the focus is given back to it first (if it was closed, the text goes where
the focus is).

The phrase goes through the clipboard and a paste shortcut typed by `wtype`: Ctrl+Shift+V in a
terminal (foot, Alacritty, kitty, Ghostty, WezTerm…), Ctrl+V elsewhere. The clipboard is put
back as it was, with every type it held (a screenshot stays a screenshot), once the application
has read the phrase and at least 400 ms after the paste: the application reads the clipboard on
its own time after the shortcut, and a busy one (an Electron app whose main thread is held up)
reads it a second later. One that has not read it after 2 s is taken as having dropped the
shortcut. The shortcut is typed once the compositor holds the phrase, and 15 ms after the last
read of it by a clipboard history, which reads each new selection at once. The text is offered
with the `x-kde-passwordManagerHint` type, so a clipboard history that honours it keeps no copy
of what was dictated.

While a modifier is held (SUPER of SUPER+A, Ctrl, Alt, Shift), the paste waits for its release:
pressed with it, the shortcut would be another one.

It needs Hyprland with its Lua API (it is asked which window has the focus and which keys are
down), `wtype`, and a compositor with the Wayland ext-data-control protocol. `vocaline start
--no-paste`, or `paste = false`, leaves the phrases in the event stream only.

## Rules per application

What you want after a dictation depends on where you dictate: a chat sends it, a terminal runs it,
an assistant only listens. A rule says so for a window class (`hyprctl activewindow` shows it):

```toml
[[rule]]
name = "terminal"
class = "foot"           # case ignored; * stands for any run of characters
enter = true             # press Enter once, after the paste
drop_period = true       # no period at the end of the pasted text

[[rule]]
name = "chat"
class = "org.example.*"
enter = true
vocabulary = ["foo bar -> Foobar"]   # same lines as vocabulary.txt, added to it

[[rule]]
name = "assistant"
paste = false            # nothing is pasted, the phrases stay in the event stream
```

- **The first rule whose `class` matches wins**; a window that matches none gets the defaults
  (paste, no Enter, the text as heard). The class is the one of the window that had the focus
  when the dictation **started**, the same window the text is pasted in, not where the focus is
  when it stops.
- **`paste`** (default `true`), **`enter`** (default `false`) and **`drop_period`** (default
  `false`) are all a rule can change about the paste. `enter` presses Return once, after the one
  paste (and after the application has had time to read it, so a terminal runs the whole line);
  it presses nothing when nothing was pasted. `drop_period` removes the period that ends the
  whole text, not the ones inside it, and leaves `?`, `!` and an ellipsis alone. The `final`
  events and `vocaline last` keep the phrases as heard: only the paste changes.
- **`vocabulary`** adds lines (the format of the next section) to the common vocabulary, for the
  dictations this rule governs; on the same heard words, the rule wins. It corrects the
  partials, the finals and the paste, like the common one.
- A rule needs a one-word `name`, used once. Without a `class` it never matches a window: it is
  only reached by name. A mistake in a rule (unknown key, bad vocabulary line, repeated name)
  stops the daemon at startup with the rule named.
- With `paste = false` under `[output]`, or `start --no-paste`, nothing is pasted and the
  window is not asked: no rule is chosen by window, and `--no-paste` takes no `--rule`. Under
  `[output]`, a forced rule still adds its vocabulary.

### Forcing a rule

`vocaline start --rule terminal` makes the rule of that name govern the dictation, whatever the
window, for a key bound to one use. So does `vocaline press --rule terminal`, because the key of
the previous section is a `press` / `release` pair and the rule is only needed when the key
starts the dictation (`release` takes none):

```
bind = SUPER, T, exec, vocaline press --rule terminal
bindr = SUPER, T, exec, vocaline release
```

A name that is not a rule is refused before the microphone opens, and said in an `error` event.
It governs that one dictation only. `toggle` takes no rule: use `start --rule` and `stop`.

## Your own vocabulary

Parakeet is very good in French but still writes some names its own way. After you see a
mistake, one command fixes it for good:

```sh
vocaline teach "foo bar" "Foobar"
```

It adds a line to `$XDG_CONFIG_HOME/vocaline/vocabulary.txt` (usually
`~/.config/vocaline/vocabulary.txt`), a plain file you can edit by hand:

```
# what the model writes -> what I want
foo bar -> Foobar
élodie -> Elodie
```

One entry per line; empty lines and lines starting with `#` are ignored; when two lines hear the
same words the later one wins. Matching ignores case and accents, and respects word boundaries:
`bar` changes `bar` and `sous-bar` but not `barbare`. An entry of several words matches them
across any run of spaces. A line that cannot be read is named in an `error` event and left out;
the others still apply.

The correction happens where the engine's text enters the daemon, so the partial phrase, the
final phrase (both in the event stream, see `docs/events.md`) and the pasted text hold the same
words. The file is read again when a dictation starts: an entry applies from the next dictation,
and `teach` works with no daemon running.

`vocaline last` prints the last 20 final phrases of the session, as they were shown, one per
line. They are kept in the daemon's memory only: never written to disk or to a log, and gone when
the daemon stops.

## Filler words

The model writes everything that is said, hesitations included: `Mais surtout sur la partie
euh... Vocaline et tout.` Vocaline drops the words of `filler_words` (see "Configuration")
and the punctuation that hangs on them, so that phrase becomes `Mais surtout sur la partie
Vocaline et tout.` No model is involved and it costs nothing.

- Whole words only, case and accents ignored, like the vocabulary: `euh` goes, `heureux` and
  `humain` stay. The words that carry a meaning (`bah`, `ben`, `bon`, `oui`, `yeah`) are not in
  the default list; add the ones you want gone. An empty list (`filler_words = []`) turns the
  step off.
- A filler that started a phrase leaves the next word with a capital (`Euh, donc on y va.`
  becomes `Donc on y va.`). A `.`, `!` or `?` hanging on a last filler goes back to the word
  before it (`on y va, euh.` becomes `on y va.`); an ellipsis goes with it.
- A phrase made only of fillers disappears: it is not pasted, not in `vocaline last`, and
  it counts for no word in the statistics. Its `final` event still closes the utterance, with an
  empty `text`.
- It happens right after the vocabulary, where the engine's text comes in, so the partial
  phrase, the final phrase and the pasted text hold the same words. `mm` is in the list because
  the model writes it for a hum; right after a number (`5 mm`, `2,5 mm`) a filler word is a
  unit, not a hesitation, and is kept.

## Meetings

`vocaline meeting` listens for an hour instead of a phrase, and writes down what is said as it
goes. Two tracks are recorded: the microphone (`Me`) and the sound of the computer (the other side
of a call), whose people are told apart: `Voice 1`, `Voice 2`… in the order they first speak.

```sh
vocaline meeting start --title "Planning"   # gives its number and ends at once; --every 5m: how often it announces its progress
vocaline meeting every 5m                   # changes that, for the meeting going on
vocaline meeting status                     # how long, and how far behind the text is
vocaline meeting pause                      # nothing is heard until resume; the pause is in the meeting
vocaline meeting resume
vocaline meeting stop                       # answers at once; what is left is written after
vocaline meeting stop --wait                # answers once everything is written
```

```
$ vocaline meeting start --title "Planning"
Everyone in this meeting must be told that it is recorded.
Have you told them? This is asked only once. [y/N] y
recording 12 "Planning"

$ vocaline meeting status
recording 12 "Planning" for 42 min, since 14:00
  text     6 s behind
  sound    erased once written
  voices   not told apart: this machine is too slow     # only when they are not
  announce every 10 min

$ vocaline meeting stop
finishing 12 "Planning": 9 s left to write
```

**Everyone recorded must be told.** In a terminal, the first `start` asks, and never again once
the answer is yes. A program (a script, an agent) has no terminal: it adds `--yes`, every time,
once everyone has been told; without it the meeting is refused at once and nothing is read from
its input. With `--room`, several people are around the microphone: none of them is `Me`.

`start`, `stop` and `status` take `--json`, and then print one object, times in
ISO 8601 with their offset; `last` is the number of the last turn written, `behind_s` the seconds
of sound heard and not yet written, `keeps_sound` whether the sound stays (see `keep_audio` below),
`voices_off` why the voices are not told apart now (`null` while they are), `problems` what goes
wrong right now (empty when nothing does, see below), `every` the pace at which its progress is
announced (see below; null once it is over); with no meeting going on, `status` prints
`{"meeting":null}`:

```json
{"meeting":12,"title":"Planning","status":"recording","started_at":"2026-12-31T14:00:00+01:00","ended_at":null,"last":44,"behind_s":6,"keeps_sound":false,"voices_off":null,"problems":[],"every":"10m"}
```

An error is one sentence on the error output and an exit code that is not 0. Only one meeting
goes on at a time; a microphone that cannot be opened makes none.

**One sees all along that a meeting is recorded.** Vocaline has no window; it says so in the
event stream (`vocaline watch`, see `docs/events.md`), where a desktop shows it. A `meeting`
event tells each change, with the number, the title and when it started, never a word of what is
said, and a program that connects in the middle is told the meeting at once:

```
{"type":"hello","version":1}
{"type":"state","state":"idle"}
{"type":"meeting","meeting":12,"title":"Planning","status":"paused","started_at":"2026-12-31T14:00:00+01:00"}
{"type":"meeting","meeting":12,"title":"Planning","status":"recording","started_at":"2026-12-31T14:00:00+01:00"}
```

What goes wrong while a meeting is recorded, and that you must know (the engine does not start or
fails piece after piece, the microphone or the sound of the computer is lost), is an `error` event,
told once however many times the service tries again. `vocaline meeting status` says it for as
long as it lasts, and no more once it is over:

```
$ vocaline meeting status
recording 12 "Planning" for 42 min, since 14:00
  text     6 s behind
  sound    erased once written
  announce every 10 min
  problem  the mic track ended, it is opened again
```

**Any program can follow a meeting.** A meeting announces itself on the session bus, with
[bugle](https://github.com/KristenJestin/bugle), as `app.vocaline`: `MeetingStarted` (its number
and its title), `MeetingProgressed` (the numbers of the first and the last turn written since the
announcement before) and `MeetingEnded` (the number of its last turn, its duration, and whether it
was cut). Vocaline knows none of those who listen and waits for none; never a word of what is said
is in an event: a program reads the turns with `vocaline meeting read <n> --after <turn> --json`.
`MeetingProgressed` comes every 10 minutes (`[meeting] every`, `meeting start --every 5m`,
`meeting every 5m`: from `1m` to `60m`, or `never`), and only when there is something new.
`vocaline events --json` lists the three events for a program (when each comes, its fields, an
example), with no daemon needed. `docs/events.md` says them too, and how to watch them with
`dbus-monitor`.

**The service records, never the command.** `start` hands the order to the daemon and ends: the
terminal or the script that ran it can be closed, the meeting goes on. The daemon is the one the
system runs (`vocaline.service`); if it does not run, `start` asks the system to start it
(`systemctl --user start vocaline.service`) and says at once why if it cannot.

**What is kept, and where.**

- The text: in `$XDG_DATA_HOME/vocaline/meetings.db` (usually
  `~/.local/share/vocaline/meetings.db`), a SQLite file readable by you only, one turn per piece
  of speech and per person in it, each with the time it was said and the number of its voice
  (nothing else of a voice is kept). The vocabulary and the filler words apply as in a
  dictation.
- The sound: on the disk first, in `$XDG_DATA_HOME/vocaline/meetings/<number>/`, private to you,
  in pieces of at most 11 s closed at a pause; each piece is erased as soon as its text is
  written, and the folder goes with the meeting. Nothing of the sound is left once the meeting
  is written, after a crash too. `meeting-told` beside them remembers that you answered yes.
- **A short piece** (less than 2 s of speech) is decoded with the last 4 s said before it on its
  track, held in memory, and only its own words are written: alone, a breath is written `Yeah.` and a
  short French phrase can come out in English. An English word can still slip into a long sentence.
- With `[meeting] keep_audio = true`, the whole sound is kept as well, in
  `$XDG_DATA_HOME/vocaline/meeting-audio/<number>/`: `mic.wav` and `computer.wav`, one per track,
  as it was heard (the pauses and what was missed left out), in G.711 µ-law at 16 kHz: about
  58 MB an hour for each, and any player plays them. `meeting delete` removes them with the text.
- Nothing leaves the machine.

**How it is decoded.** The engine is loaded once for the length of the meeting
(`crispasr --server`, on 127.0.0.1, at the lowest priority, 4 threads), on the CPU unless
`[meeting] backend` says otherwise: the GPU stays free for a dictation. Each piece is decoded once,
with no grey text. A busy machine falls behind and catches up; `status` says by how much. A
dictation during a meeting goes first: what you dictate is pasted and is not in the meeting, and
nothing of the meeting is decoded until the dictation is over. A meeting does not pause the
media players.

**The voices.** The sound of the computer is given, piece by piece, to Nemotron-3-Diarization,
which says every 10 ms who of its voices speaks; each word goes to the voice that speaks
in its middle, and a piece where several people speak is written as one turn per person, in
the order they spoke. A word or two given to someone else in the middle of a sentence stays with
the sentence; a short answer said on its own (`oui`, `d'accord`) keeps its own voice. When two
speak at once, each word is written once, with the louder.

- **Told apart, not recognised.** What the model needs to compare voices stays in its memory,
  for the meeting; nothing of a voice is written to the disk but its number, so nobody is
  recognised from one meeting to the next. A name is given by hand (`meeting name`, below).
- **At most eight people** are told apart in a meeting: the model has eight voices. A ninth
  person is given the number of the voice the model finds closest.
- **After a crash** (of the daemon, or of the process that runs the model), nothing of the voices
  is left: the people heard after it get new numbers, never one somebody else had.
- **With `--room`**, the voices are told apart on the microphone instead, yours among them, and
  the sound of the computer is one voice more.
- **On loudspeakers** the others come back in through the microphone: PipeWire's echo canceller
  (WebRTC, the one of its `echo-cancel` module) takes them out of it, with what the computer
  played as its reference, so a sentence is not written twice. With a headset there is nothing
  to take out. Its settings are not yours to choose.
- **A machine that cannot keep up** writes the text without the voices rather than falling
  behind: once a piece is written a minute after it was heard (a dictation and a failing engine
  not counted), the voices are not told apart for the rest of the meeting, the model is
  unloaded, and `status` says so. Without the model (`vocaline setup` fetches it), a meeting is
  written with no voices and `status` says why.
- The model and the echo canceller each run in a process of their own (`vocaline
  meeting-helper`, started and killed by the daemon, at the lowest priority, the GPU left
  alone): one that crashes or hangs costs the voices, or the echo, of a moment, never the
  meeting nor a dictation; it is started again.

These were measured on synthetic voices only: the easy case.

**A meeting is not lost.** Every piece of sound is on the disk before it is decoded, so:

- If the daemon dies (a crash, the service stopped or updated) and starts again within 5 minutes
  on the same start of the machine, it takes the meeting up as it was (recording, paused or
  finishing), writes what it had not written yet, and a turn `missed` covers the time nothing was
  recorded. Later than that, or after the machine went off or the session was closed and opened
  again later, what was recorded is written and the meeting ends `cut`, at its last sound; a
  new `start` meanwhile is refused until it is written.
- A sleep (the lid closed), a microphone or an output that changes or goes away, or a device that
  stops giving sound: the recording follows the new default device, and what could not be heard
  is a turn `missed`, at its time; what is said after it keeps its right time.
- An engine that fails on a piece, or does not answer within 2 minutes, is started again and the
  piece tried once more; one that still cannot be written is a turn `missed` at its time, and so
  is a piece that could not be put on a full disk. A long piece that comes back with no word is
  tried once more on a fresh engine; music or noise does not start it again and again.

`vocaline daemon --audio-file mic.wav --computer-file computer.wav` plays two 16 kHz mono
recordings instead of the microphone and the sound of the computer: to try a meeting without
anyone speaking. Give both: without `--computer-file`, a meeting records what the computer plays.

## Reading a meeting

What a meeting wrote is read from its store, so none of these commands needs the daemon, and
they work while the meeting goes on and long after. `<n>` is the number of a meeting; with none
given, it is the one going on, otherwise the last one.

```sh
vocaline meeting list                       # the meetings, the most recent first
vocaline meeting read 12                    # what was said
vocaline meeting read 12 --after 44         # only what was written after turn 44
vocaline meeting read --from 14:00 --to 14:10
vocaline meeting read --last 5m --follow    # the last 5 minutes, then each turn as it comes
vocaline meeting export 12 planning.md      # a Markdown file; with no path, a new file in
                                            # this folder, named after its date and title
vocaline meeting name 1 Sam                 # voice 1 is Sam, in the whole meeting, at once
vocaline meeting delete 12                  # its text, its voices, its sound: nothing is left
```

```
$ vocaline meeting list
12  2026-12-31 14:00  58 min  Planning    Moi, Sam, Voix 2
11  2026-12-30 10:30  24 min  (no title)  Moi, Voix 1

$ vocaline meeting read 12 --after 40
41  14:02:07  Moi     On commence par la livraison ?
42  14:02:11  Sam     Oui, il reste deux points à vérifier.
43  14:03:40  Voix 2  Je prends le premier.
44  14:05:00  pause   3 min
45  14:09:12  coupure 12 s

$ vocaline meeting name 1 Sam
voice 1 is Sam
```

- **Times** are those of the machine. `--from` and `--to` are times of the day of the meeting
  (`14:00`, `14:00:30`): a meeting that passes midnight takes the first such time after its start,
  and `--to` is not part of the answer. `--last 5m` (`30s`, `2h`, `1h30m`) counts from now for a
  meeting going on, from its end for one that is over. `--last` does not go with `--from` or
  `--to`.
- **The words** `Me`, `Voice 2`, `pause` and the gap follow `language` in `[engine]`: `Moi`, `Voix 2`,
  `pause`, `coupure` for `fr`, the English ones for anything else. Everything else, the commands
  and the errors, is English, and so is all of the JSON. A voice the engine could not name or
  number is a dash.
- **A meeting that was cut** (the machine or the service stopped before `stop`) says so in `list`,
  `read` and `export`; one that goes on says `recording`, `paused` or `finishing` in `list`.
- **`export`** makes the file from the store each time and never reads it again, so a name given
  after is in the next export. With no path it never takes the place of a file: the next one is
  `…-2.md`. A file is private to you, like the store. Text that would be Markdown (a turn that
  begins with `#`, `*` or a pipe) is escaped and stays text.
- **`name`** may be given during the meeting or after, and the same name is the same person, so
  two voices may have it (a person the engine took for two). `delete` refuses a meeting that
  goes on.
- An error is one sentence on the error output and an exit code that is not 0 (`there is no
  meeting 99`). A machine with no meeting makes nothing when it is read: `list` says `no meeting`,
  and `list --json` gives `{"meetings":[]}`.

**For a program.** Start the meeting, ask again from where you were, and wait for the end:

```sh
vocaline meeting start --yes --json --title "Planning"   # once everyone has been told
vocaline meeting read --after 0 --json                   # then --after <last>, again and again
vocaline meeting stop --wait --json                      # answers once everything is written
```

```json
{"meeting":12,"title":"Planning","status":"recording","last":42,"more":false,"turns":[
  {"n":41,"kind":"speech","start":"2026-12-31T14:02:07+01:00","end":"2026-12-31T14:02:10+01:00","voice":0,"name":null,"text":"On commence par la livraison ?"},
  {"n":42,"kind":"speech","start":"2026-12-31T14:02:11+01:00","end":"2026-12-31T14:02:15+01:00","voice":1,"name":"Sam","text":"Oui, il reste deux points à vérifier."}]}
```

`read --after <n> --json` gives the turns written after turn `n`, with neither a hole nor a
repeat, even while the meeting is written: a turn is seen only with all those before it. `last`
is the number to give to the next `--after`; with nothing new, `turns` is empty, `last` is the
number that was given and the exit code is 0. `more` says that the answer was cut because it was
long (200 turns): ask again at once with `--after <last>`. `status` says whether the meeting goes
on (`recording`, `paused`, `finishing`) or is over (`done`, `cut`): when it is over and `turns`
is empty, there is nothing more to wait for. A turn's `kind` is `speech`, `pause` or `missed`
(a gap: nothing was heard); `voice` is 0 for you, `null` when the voices were not told apart,
`name` is the name given to the voice as it is now, and a pause or a gap has neither (its length
is `end` minus `start`). `--follow` is for a
person and does not go with `--json`.

## Statistics

```sh
vocaline stats           # today, the last 7 days, all time
vocaline stats --json    # the same, as one JSON object, for a program
```

For each period: the dictations, the words (without the filler words), the minutes heard, the time from the stop to the
paste (median and maximum), and the same by application (the class of the window the dictation
started in) and, for the last 7 days, by day, and how many dictations the GPU had no memory
for, which were decoded on the CPU instead (the line shows only when there is one). A dictation that pastes nothing (`start --no-paste`,
`paste = false`) does not ask for the window, so it is counted under `unknown`, like one whose
window the desktop could not name. A dictation in which nothing was heard is not counted.

The daemon appends one line per dictation to `$XDG_DATA_HOME/vocaline/stats.jsonl` (usually
`~/.local/share/vocaline/stats.jsonl`) when the dictation ends; `stats` reads that file itself, so
it works with no daemon running. Removing the package leaves it, like the configuration; delete
it to start over.

**No dictated text is stored**: a line holds the day, the class of the window, a word count, the
audio duration in milliseconds, the time to paste in milliseconds and, for a dictation decoded
on the CPU because the GPU was full, `"cpu_fallback":true`. Not a word of the text,
not even a window title. If the file cannot be written, an `error` event says so and the
dictation is pasted all the same.

The time to paste runs from the stop (second tap, release, `stop`) to the moment the text is
handed to the output, which then pastes it in a few tens of milliseconds more. The minutes are
the time the microphone was heard, silences included.

## Licence

Free software under the [AGPL-3.0](LICENSE). The CrispASR engine it bundles keeps its own MIT licence ([`NOTICE`](NOTICE)).
