# The event stream and the control socket

This is a contract: a desktop shell (which draws the phrase being spoken) and a voice assistant
(which only listens) read it. A change to it is described here and in the pull request that
makes it.

**Version 1.** The version is raised when a line changes meaning or loses a field. Adding a
field or a new event type does not raise it: a reader ignores what it does not know.

## Where

The daemon listens on a Unix socket, `$XDG_RUNTIME_DIR/vocaline.sock`. A client connects,
writes one command on one line, and reads the answer.

| Command | Answer |
|---|---|
| `press` | the key went down: `stop` when loading or listening, otherwise `start` and remember when; answers the state reached |
| `release` | the key went up: `stop` if it is still loading or listening and the key was held at least `hold_ms` (250 ms by default) since the `press` that started it; otherwise nothing; answers the state |
| `start` | starts listening; answers the state reached |
| `start --rule <name>` | `start`, with the rule of that name governing the dictation whatever the window; an unknown name is refused (`{"error":"no rule is named <name>"}`) and published as an `error` event |
| `press --rule <name>` | `press`, with the rule applied if it starts a dictation |
| `start --no-paste` | `start`, but the final phrases of this dictation are not pasted, only streamed |
| `stop` | stops listening, the open phrase is finalised; answers the state reached |
| `toggle` | `start` when idle, `stop` when loading or listening |
| `status` | the current state |
| `watch` | the event stream, until the client hangs up |
| `last` | the last final phrases of this session (at most 20, oldest first), kept in memory only |
| `meeting start {"title":"…","room":false}` | starts recording a meeting (both fields optional); answers the meeting |
| `meeting pause` | stops hearing the meeting until `meeting resume`; answers the meeting |
| `meeting resume` | hears it again; the pause becomes a turn of kind `pause` |
| `meeting stop` | stops recording; what is left is written after; answers the meeting, `finishing` |
| `meeting status` | the meeting going on, or `{"meeting":null}` |

`press` and `release` are for one key bound to both (hold to talk, or tap to start and tap to
stop). A `release` with no `press` before it, or after a `press` that stopped the dictation, does
nothing. A `press` while stopping is refused, like `start`. `start`, `stop` and `toggle` are for
callers that are not a key. The event stream does not change with the rules per application (the
README describes them): `partial` and `final` hold the phrases as heard, after the vocabulary,
whatever a rule does to the paste. The only trace of a rule in the stream is an `error` event
when a forced rule does not exist.

The answer to `press`, `release`, `start`, `stop`, `toggle` and `status` is one JSON line, then the daemon closes the
connection:

```json
{"state":"loading"}
{"error":"still stopping the last dictation, try again"}
```

The answer to `last` is one line too, with the phrases as they were shown (after the vocabulary):

```json
{"phrases":["Bonjour.","Ça va ?"]}
```

The answer to the `meeting` commands is one line too, the meeting as `vocaline meeting … --json`
prints it, or an error:

```json
{"meeting":12,"title":"Planning","status":"recording","started_at":"2026-12-31T14:00:00+01:00","ended_at":null,"last":44,"behind_s":6,"keeps_sound":false,"voices_off":null,"problems":[],"every":"10m"}
{"meeting":null}
{"error":"meeting 12 is going on"}
```

`status` is `recording`, `paused` or `finishing` (stopped, or cut, the rest being written); a
meeting that is over is no longer the daemon's, it is read from the store, `done` or `cut` (the
machine or the service stopped and it could not be taken up). While one is `finishing`, `meeting
start` answers `{"error":"meeting 12 is finishing: a new one can start once what it recorded is
written"}`. `title` is null when none was
given; `last` is the number of the last turn written (0 before the first); `behind_s` the seconds
of sound heard and not yet written; `keeps_sound` whether the whole sound stays on the disk once
the text is written; `voices_off` why the voices are not told apart now (`"this machine is too
slow"`, a missing model, a failure), null while they are; `problems` what goes wrong at this moment, one sentence each (the engine
does not start or fails piece after piece, a track is lost), empty when nothing does. `meeting
start` asks nobody whether the people recorded were told: the command line does, before it
sends it. What changes in a meeting is told in the event stream too (see "The meeting in the
stream" below).

`vocaline watch` prints the stream to its standard output, so a program can also read it from
there.

## The events

One JSON object per line, UTF-8, `type` names the event.

```json
{"type":"hello","version":1}
{"type":"state","state":"loading"}
{"type":"state","state":"listening"}
{"type":"level","rms":0.031}
{"type":"silence"}
{"type":"partial","utterance":3,"text":"Bonjour, je voudrais"}
{"type":"partial","utterance":3,"text":"Bonjour, je voudrais tester la dictée"}
{"type":"final","utterance":3,"text":"Bonjour, je voudrais tester la dictée vocale."}
{"type":"state","state":"stopping"}
{"type":"state","state":"idle"}
```

| `type` | Fields | Meaning |
|---|---|---|
| `hello` | `version` | the first line of every `watch`; the version of this format |
| `state` | `state` | the daemon's state changed; the second line of every `watch` is the current state, the third the meeting (below) |
| `level` | `rms` | loudness of the last 100 ms of microphone audio, 0 to 1, ten per second while listening |
| `partial` | `utterance`, `text` | the phrase being spoken, as heard so far; the next partial of the same utterance replaces it |
| `final` | `utterance`, `text` | the phrase, frozen at the pause; it replaces the partials of its utterance and closes it |
| `silence` | | the engine heard no speech in its last step (one per step, every `partial_ms`) |
| `fallback` | `reason` | the GPU had no memory left for the engine, which died: the whole dictation is decoded again on the CPU once it stops; `reason` is the engine's line that said so |
| `meeting` | `meeting`, `title`, `status`, `started_at` | the meeting being recorded changed, or there is none (every field is null); see below |
| `error` | `message` | something went wrong (a model file is missing, the engine could not start or stopped, or stopped by itself, with its last lines of diagnostics, the statistics could not be written, or what a meeting needs to be written: see below); the state follows, for a dictation |

The states:

| `state` | Meaning |
|---|---|
| `idle` | not listening; the model is not loaded |
| `loading` | the microphone is open and its audio kept; the engine is loading the model |
| `listening` | the engine is transcribing |
| `stopping` | the microphone is closed; the engine finishes the open phrase |

### The meeting in the stream

A meeting (`vocaline meeting`, see the README) is recorded for an hour and has no window: the
stream is how a desktop shows, all along, that one is being recorded. It is a `meeting` event, a
new type, beside the dictation's: `state` and the version of the format are not changed by it,
and a reader that does not know it ignores it, as it ignores any unknown type.

```json
{"type":"meeting","meeting":12,"title":"Planning","status":"recording","started_at":"2026-12-31T14:00:00+01:00"}
{"type":"meeting","meeting":12,"title":"Planning","status":"paused","started_at":"2026-12-31T14:00:00+01:00"}
{"type":"meeting","meeting":12,"title":"Planning","status":"recording","started_at":"2026-12-31T14:00:00+01:00"}
{"type":"meeting","meeting":12,"title":"Planning","status":"finishing","started_at":"2026-12-31T14:00:00+01:00"}
{"type":"meeting","meeting":12,"title":"Planning","status":"done","started_at":"2026-12-31T14:00:00+01:00"}
{"type":"meeting","meeting":null,"title":null,"status":null,"started_at":null}
```

- One event for each change, never twice for the same one: `recording` when it starts (and
  when `resume` hears it again), `paused`, `finishing` when it is stopped and what is left is
  written, then `done`. A meeting cut (`cut`, see above) goes `finishing`, then `cut`. `title` is
  null when none was given; `started_at` is the time the meeting began, as `meeting status`
  gives it. Never a word of what is said.
- After `done` or `cut` there is no meeting going on: a reader that connects then reads the
  line with every field null.
- A reader that connects in the middle is told the meeting at once, as it is told the state:
  `hello`, `state`, then one `meeting` event, which holds the status the meeting is in, or null
  fields when none is going on. A daemon that records no meeting sends no such line.
- A meeting a daemon that died left going is taken up (or cut) as the daemon starts, on a
  thread of its own: a reader that connects before it is done reads the line with null fields,
  then the events of the take-up, `recording` (or `paused`, `finishing`), or `finishing` then
  `cut`.
- A dictation during a meeting keeps its own states, `loading` to `idle`, and says nothing of
  the meeting; a meeting does not change them.
- What goes wrong while a meeting is recorded, and that its user must know, is an `error` event:
  the engine that does not start or fails again and again (two pieces in a row it failed twice
  on; one piece missed is not told), a track that is lost (the microphone or the sound of the
  computer cannot be opened, ended, or gave nothing for 5 s), a meeting that cannot be ended.
  One event for a problem, however many times the daemon tries again (every 1 to 5 s); a problem
  that is over and comes back is told again. `meeting status` holds the same in `problems` for
  as long as it lasts, and no more once it is over. An `error` of a meeting is not followed by a
  `state`.

### A meeting on the session bus

The event stream is for a program that stays connected to the daemon. A meeting also announces
three events on the D-Bus session bus, with [bugle](https://github.com/KristenJestin/bugle), so
that any program can follow it without being connected to anything of Vocaline: Vocaline is told
nothing of who listens, or whether anybody does. Linux only, for now.

An event is a D-Bus signal of the session bus: the path is `/app/vocaline`, the interface
`app.vocaline`, the member the name of the event, and its only argument a string, the JSON of its
data.

| Event | Data |
|---|---|
| `MeetingStarted` | `meeting`: its number; `title`: the title, empty when none was given |
| `MeetingProgressed` | `meeting`; `first` and `last`: the numbers of the first and the last turn written since the announcement before |
| `MeetingEnded` | `meeting`; `last`: the number of its last turn, 0 when it has none; `duration_s`: seconds from its start to its end, pauses included; `cut`: true when the machine or the service stopping ended it |

`vocaline events --json` gives this list to a program: who speaks (`source`), and for each event
its `name`, `when` it comes, its `data` (each field and what it is) and a real `example`, with the
same fields and the same types as what is announced. It answers with no daemon running, and before
Vocaline was ever used.

```sh
$ dbus-monitor --session "type='signal',interface='app.vocaline'"
signal time=1798722034.307648 sender=:1.1 -> destination=(null destination) serial=1 path=/app/vocaline; interface=app.vocaline; member=MeetingStarted
   string "{"meeting":1,"title":"Budget review"}"
signal time=1798722094.312369 sender=:1.2 -> destination=(null destination) serial=4 path=/app/vocaline; interface=app.vocaline; member=MeetingProgressed
   string "{"first":1,"last":5,"meeting":1}"
signal time=1798722160.487624 sender=:1.4 -> destination=(null destination) serial=10 path=/app/vocaline; interface=app.vocaline; member=MeetingEnded
   string "{"cut":false,"duration_s":125,"last":15,"meeting":1}"
```

`busctl --user monitor --match "type='signal',interface='app.vocaline'"` shows the same. The keys
of the JSON are in no given order. A program of its own listens with bugle (`bugle::listen("app.vocaline")`).

- **Never a word of what is said.** The title a person gave the meeting is the only text. A
  program reads the words with `vocaline meeting read <meeting> --after <n> --json`, from the last
  turn it has: `last` of the event it has just got.
- **An event is news, not the thing itself, and bugle keeps none.** A program that was not
  listening has missed what was announced; the next event, or `read --after`, gives the rest. A
  program that listens does not ask anything of Vocaline, and Vocaline does not wait for it.
- `MeetingStarted` comes once for a meeting: not when it goes on after a `resume`, and not when a
  daemon that died takes it up again.
- `MeetingProgressed` comes every 10 minutes by default, if turns were written since the last one:
  the turns `first` to `last` are what to read. The number of a turn is the one `meeting read`
  gives, and a `missed` turn and a `pause` have theirs, so `first` is always the turn after the
  `last` before it. Nothing new, or a pause: no event, and the time of a pause is not counted. A
  pace is whole minutes from `1m` to `60m`, or `never`:
  - `[meeting] every = "10m"` in the configuration is the pace of every meeting;
  - `vocaline meeting start --every 5m` gives one to the meeting it starts;
  - `vocaline meeting every 5m` changes the pace of the meeting going on, from then on: the next
    event comes that long after the change.

  The pace of a meeting is kept with it: a daemon started again takes it up with the same pace.
  `vocaline meeting status` says it, and `--json` holds it as `every` (`"10m"`, `"never"`).
- `MeetingEnded` comes once the meeting is over **and everything said is in the store**, not
  when `stop` is called: `last` is then the last turn of `meeting read`. The turns written after
  the last `MeetingProgressed` are all given by it, with no other event. A meeting cut by the
  machine going off, or by the service stopping for good, gets it too, with `cut` true, when the
  daemon starts again and has written what it recorded.
- A daemon that dies between an announcement and the note it keeps of it announces the same turns
  again when it is started again: a program may read a range twice, never miss one. An event the
  bus did not take (no session bus) is not counted as announced: the next one covers it.
- A dictation announces nothing.

### What a reader can rely on

- `utterance` is a number that only grows for as long as the daemon runs, across dictations.
  An utterance ends with one `final`. The engine may still drop one it decides was not speech:
  a partial left open when the state comes back to `idle` is to be dropped.
- A `final` can arrive while `stopping`: stopping finalises the open phrase instead of losing
  it. `idle` comes after the last `final`.
- A partial can be empty or shorter than the previous one: it is the engine's latest reading,
  not a growing prefix. That reading is steadied: a word already shown changes only when two
  readings in a row agree on the change, so the phrase does not blink between two readings. The
  last word follows the engine at once. The `final` is not steadied.
- The text of `partial` and `final` is corrected by the user's vocabulary
  (`$XDG_CONFIG_HOME/vocaline/vocabulary.txt`, see the README): the format does not change, only
  the words inside. The vocabulary is read when a dictation starts; a line of it that cannot be
  read is reported by an `error` event at that moment, and the state goes on.
- The filler words (`euh`, `uh`… the list is in the configuration, see the README) are dropped
  from `partial` and `final`, after the vocabulary, with the punctuation that hangs on them. A
  utterance made only of fillers still ends with one `final`, whose `text` is empty: a reader
  skips it. `last` and the statistics do not keep it.
- The paste joins the phrases of a dictation a pause has cut (the event stream does not: one
  `final` per phrase, as heard). A reader that wants the same text does the same: when a
  `final` ends with an ellipsis (`...` or `…`) or with no closing mark (`.`, `!`, `?`), drop the
  ellipsis and start the next one lowercase, unless its first word is `I`, in capitals, or has a
  capital inside; the README gives the rule. Otherwise the two are joined by a space.
- A dictation the GPU had no memory for is not lost (since #38). The engine dies; the daemon
  publishes a `fallback` and stays `listening` until the dictation is stopped, the microphone
  still heard but nothing decoded. Once it stops, the whole dictation is decoded again on the
  CPU as one recording: one `final` under a new `utterance` number, with no `partial`, after the
  `stopping`, holds the text of all of it and replaces the phrases the dictation had before the
  `fallback` (the paste, `last` and the statistics hold only that one). A reader that keeps the
  phrases of a dictation drops them at the `fallback`. `idle` comes later than on the GPU: 1.6 s
  after the stop for 17 s of dictation, 10 s for a minute, on an 8-core desktop CPU.

  ```json
  {"type":"final","utterance":4,"text":"Bonjour"}
  {"type":"fallback","reason":"ggml_backend_cuda_buffer_type_alloc_buffer: allocating 232.73 MiB on device 0: cudaMalloc failed: out of memory"}
  {"type":"state","state":"stopping"}
  {"type":"final","utterance":5,"text":"Bonjour tout le monde, je voudrais tester la dictée."}
  {"type":"state","state":"idle"}
  ```
- A reader that cannot keep up is disconnected rather than slowing the daemon down.
