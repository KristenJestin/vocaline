//! Who said each word of the track that holds several people: the sound of the computer with a
//! headset, the microphone with `--room`.
//!
//! The model (#65: Nemotron-3-Diarization, a live session in its `low_latency` mode) is fed each
//! piece of that track as it is written, and gives back, every 10 ms, how likely each of its
//! eight voices is to speak. A word is given the voice that speaks in its middle; a word or two
//! given to another voice in the middle of a sentence, with no pause around them, go back to the
//! sentence. The voices are numbered in the order they are first written, after the numbers
//! the meeting already has; nothing of them is kept but these numbers.
//!
//! The model runs in a process of its own (`helper`): behind a trait, so the meeting is tested
//! with a fake.

use super::server::Word;
use crate::audio::SAMPLE_RATE;
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::Arc;

/// The samples of a row: the model says who speaks every 10 ms.
const ROW: usize = SAMPLE_RATE as usize / 100;
/// The quiet pushed after each piece. In `low_latency` the rows of a sound come back once 1.07 s
/// more is pushed: with this after it, a piece has all its rows at once.
const FLUSH: usize = SAMPLE_RATE as usize * 6 / 5;
/// A voice above this speaks.
const SPEAKS: f32 = 0.5;
/// When nobody speaks in the middle of a word, the strongest voice this many rows around it
/// (0.3 s) has it, as #65 measured.
const NEAR: usize = 30;
/// A run of at most this many words between two runs of one other voice is theirs…
const STRAY: usize = 2;
/// …unless a pause this long sets it apart: a short answer said on its own.
const PAUSE_MS: i64 = 500;
/// A voice engine that failed to start is tried again after this.
const RETRY_MS: i64 = 60_000;

/// What tells the voices apart.
pub trait Diarizer: Send + Sync {
    /// Whether what it needs is there, asked when a meeting starts.
    fn check(&self) -> Result<(), String> {
        Ok(())
    }

    /// A new session: a voice it numbers is new to it.
    fn start(&self) -> io::Result<Box<dyn Session>>;
}

pub trait Session: Send {
    /// Takes more of the track, 16 kHz mono, and gives the rows it completed: one every 10 ms
    /// from the start of the session, a probability per voice.
    fn push(&mut self, pcm: &[i16]) -> io::Result<Vec<Vec<f32>>>;
}

/// The voices of one meeting, as its decoding thread tells them.
pub struct Teller {
    diarizer: Arc<dyn Diarizer>,
    open: Option<Open>,
    off: Option<Off>,
    /// The number the next new voice gets.
    next: i64,
}

/// A session going on.
struct Open {
    session: Box<dyn Session>,
    /// Samples pushed.
    pushed: u64,
    /// The rows not yet used, the first being row `base` of the session.
    rows: Vec<Vec<f32>>,
    base: u64,
    /// The number of each voice of the session written so far.
    numbers: HashMap<usize, i64>,
}

#[derive(Debug, Clone, PartialEq)]
enum Off {
    /// For the whole meeting.
    For(String),
    /// Until then (`since_boot`).
    Until(i64, String),
}

impl Teller {
    /// `next`: the number after the highest the meeting has.
    pub fn new(diarizer: Arc<dyn Diarizer>, next: i64) -> Teller {
        let off = diarizer.check().err().map(Off::For);
        Teller {
            diarizer,
            open: None,
            off,
            next,
        }
    }

    /// Why the voices are not told apart at `since_boot`, as the end of "the voices are not told
    /// apart: …"; none while they are.
    pub fn off(&self, since_boot: i64) -> Option<&str> {
        match &self.off {
            Some(Off::For(why)) => Some(why),
            Some(Off::Until(until, why)) if since_boot < *until => Some(why),
            _ => None,
        }
    }

    /// The machine cannot keep up: the voices are not told apart for the rest of the meeting,
    /// and the model is unloaded.
    pub fn too_slow(&mut self) {
        self.open = None;
        self.off = Some(Off::For("this machine is too slow".into()));
    }

    /// The rows of a piece, from its first sample to its last; none when the voices are not
    /// told apart now. A session that fails is dropped: the next piece starts another, whose
    /// voices get new numbers.
    pub fn rows(&mut self, pcm: &[i16], since_boot: i64) -> Option<Vec<Vec<f32>>> {
        if self.off(since_boot).is_some() {
            return None;
        }
        if self.open.is_none() {
            match self.diarizer.start() {
                Ok(session) => {
                    self.off = None;
                    self.open = Some(Open {
                        session,
                        pushed: 0,
                        rows: Vec::new(),
                        base: 0,
                        numbers: HashMap::new(),
                    });
                }
                Err(e) => {
                    eprintln!(
                        "vocaline: the voices cannot be told apart, tried again in a minute: {e}"
                    );
                    self.off = Some(Off::Until(since_boot + RETRY_MS, e.to_string()));
                    return None;
                }
            }
        }
        let open = self.open.as_mut().expect("opened above");
        let first = open.pushed / ROW as u64;
        let mut sound = pcm.to_vec();
        sound.resize(pcm.len() + FLUSH, 0);
        match open.session.push(&sound) {
            Ok(rows) => open.rows.extend(rows),
            Err(e) => {
                eprintln!("vocaline: the voice engine failed, it is started again: {e}");
                self.open = None;
                return None;
            }
        }
        open.pushed += sound.len() as u64;
        let wanted = pcm.len().div_ceil(ROW);
        let rows: Vec<Vec<f32>> = (0..wanted as u64)
            .map(|i| {
                (first + i)
                    .checked_sub(open.base)
                    .and_then(|at| open.rows.get(at as usize).cloned())
                    .unwrap_or_default()
            })
            .collect();
        // What comes next is after the quiet pushed: nothing before it is asked again.
        let used =
            ((open.pushed / ROW as u64).saturating_sub(open.base) as usize).min(open.rows.len());
        open.rows.drain(..used);
        open.base += used as u64;
        Some(rows)
    }

    /// The number of the voice `slot` of the session that gave the last rows: a new number the
    /// first time it is written.
    pub fn number(&mut self, slot: usize) -> i64 {
        let next = &mut self.next;
        let open = self
            .open
            .as_mut()
            .expect("a number is asked for the rows just given");
        *open.numbers.entry(slot).or_insert_with(|| {
            *next += 1;
            *next - 1
        })
    }

    /// A number for a voice the model does not tell, the next one.
    pub fn new_number(&mut self) -> i64 {
        self.next += 1;
        self.next - 1
    }
}

/// The voice of each word: the one that speaks in its middle, or the strongest near it when
/// none does there.
pub fn slots(words: &[Word], rows: &[Vec<f32>]) -> Vec<usize> {
    let strongest = |row: &[f32]| {
        row.iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map_or((0, 0.0), |(slot, &p)| (slot, p))
    };
    words
        .iter()
        .map(|word| {
            let middle = ((word.start + word.end) / 2 / 10).max(0) as usize;
            let at = middle.min(rows.len().saturating_sub(1));
            let (slot, p) = rows.get(at).map_or((0, 0.0), |row| strongest(row));
            if p > SPEAKS {
                return slot;
            }
            let near = &rows[at.saturating_sub(NEAR)..(at + NEAR).min(rows.len())];
            let mut most = vec![0.0f32; near.first().map_or(0, Vec::len)];
            for row in near {
                for (m, &p) in most.iter_mut().zip(row) {
                    *m = m.max(p);
                }
            }
            strongest(&most).0
        })
        .collect()
}

/// A run of at most `STRAY` words between two runs of one other voice, with no pause of
/// `PAUSE_MS` on either side, is given to that voice: the model often gives a word or two of a
/// sentence to the person who spoke just before. One said on its own keeps its voice.
pub fn smooth(words: &[Word], slots: &mut [usize]) {
    loop {
        let runs = runs(slots);
        let stray = runs.windows(3).find(|w| {
            let (before, run, after) = (&w[0], &w[1], &w[2]);
            before.0 == after.0
                && run.1.len() <= STRAY
                && words[run.1.start].start - words[before.1.end - 1].end < PAUSE_MS
                && words[after.1.start].start - words[run.1.end - 1].end < PAUSE_MS
        });
        let Some(w) = stray else {
            return;
        };
        let (voice, range) = (w[0].0, w[1].1.clone());
        slots[range].fill(voice);
    }
}

/// The words of each voice in turn: its slot and the range of its words.
pub fn runs(slots: &[usize]) -> Vec<(usize, Range<usize>)> {
    let mut runs: Vec<(usize, Range<usize>)> = Vec::new();
    for (i, &slot) in slots.iter().enumerate() {
        match runs.last_mut() {
            Some((last, range)) if *last == slot => range.end = i + 1,
            _ => runs.push((slot, i..i + 1)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, start: i64, end: i64) -> Word {
        Word {
            text: text.into(),
            start,
            end,
        }
    }

    /// Rows of two voices, 10 ms each: `who[i]` speaks in row i (none: nobody).
    fn rows(who: &[Option<usize>]) -> Vec<Vec<f32>> {
        who.iter()
            .map(|w| {
                let mut row = vec![0.0; 2];
                if let Some(slot) = w {
                    row[*slot] = 0.9;
                }
                row
            })
            .collect()
    }

    #[test]
    fn a_word_has_the_voice_that_speaks_in_its_middle_or_the_strongest_near_it() {
        // Voice 1 from 0 to 1 s, nobody until 1.2 s, voice 0 after.
        let mut who = vec![Some(1); 100];
        who.extend(vec![None; 20]);
        who.extend(vec![Some(0); 100]);
        let words = [
            word("a", 100, 300),
            word("b", 1_000, 1_100),
            word("c", 1_500, 1_700),
        ];
        assert_eq!(slots(&words, &rows(&who)), [1, 1, 0]);
    }

    #[test]
    fn a_stray_word_in_a_sentence_goes_back_to_it_and_one_said_apart_does_not() {
        let words = [
            word("C'est", 0, 200),
            word("lui", 200, 400),
            word("qui", 400, 600),
            word("gère", 650, 900),
            word("la", 950, 1_050),
            word("strette.", 1_050, 1_500),
            word("Oui.", 2_200, 2_500),
            word("Bien.", 3_200, 3_500),
        ];
        let mut slots = vec![0, 0, 0, 1, 0, 0, 1, 0];
        smooth(&words, &mut slots);
        assert_eq!(slots, [0, 0, 0, 0, 0, 0, 1, 0]);
    }

    struct Fake;

    struct FakeSession {
        pushed: usize,
    }

    impl Diarizer for Fake {
        fn start(&self) -> io::Result<Box<dyn Session>> {
            Ok(Box::new(FakeSession { pushed: 0 }))
        }
    }

    /// Rows lag 1.07 s behind what is pushed, as in `low_latency`; voice `slot` is the piece's
    /// first sample.
    impl Session for FakeSession {
        fn push(&mut self, pcm: &[i16]) -> io::Result<Vec<Vec<f32>>> {
            let before = self.pushed.saturating_sub(17_040) / ROW;
            self.pushed += pcm.len();
            let after = self.pushed.saturating_sub(17_040) / ROW;
            Ok((before..after).map(|_| vec![0.9, 0.0]).collect())
        }
    }

    #[test]
    fn a_piece_gets_all_its_rows_at_once_and_its_voices_new_numbers() {
        let mut teller = Teller::new(Arc::new(Fake), 3);
        for len in [16_000, 3_000, 176_000] {
            let rows = teller.rows(&vec![1; len], 0).unwrap();
            assert_eq!(rows.len(), len.div_ceil(ROW));
            assert!(rows.iter().all(|row| row.len() == 2), "{len}");
        }
        assert_eq!(teller.number(1), 3);
        assert_eq!(teller.number(0), 4);
        assert_eq!(teller.number(1), 3);
    }
}
