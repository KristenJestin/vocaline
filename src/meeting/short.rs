//! A short piece alone is too little for Parakeet to settle on a language, or to tell there is
//! no speech: a breath is written `Yeah.`, `Allô ?` comes out `I know.`. It is decoded with the
//! last sound heard before it on its track, and only its own words are kept.
//!
//! Measured on the engine (synthetic sound, #93), piece alone → this: 144 short French phrases,
//! not French 13 → 1, right 123 → 139; 40 noises, written as words 17 → 0. Longer pieces are
//! left alone: with sound before them, the engine now and then drops a whole sentence.

use super::server::{Heard, Server, Word};
use crate::audio::SAMPLE_RATE;
use std::io;

const SECOND: usize = SAMPLE_RATE as usize;
/// A piece shorter than this is short: 2 s of speech, and the 0.2 s kept on each side of it.
const SHORT: usize = SECOND * 24 / 10;
/// How much of the sound before is given: 4 s does as well as 10 s, for less work.
const BEFORE: usize = SECOND * 4;
/// The quiet put between two pieces, which were further apart than that.
const GAP: usize = SECOND / 2;
/// The silence put on each side of a piece when the sound before gives nothing.
const SILENCE: usize = SECOND;

/// The end of what was said on a track, in memory only.
#[derive(Default)]
pub struct Before(Vec<i16>);

impl Before {
    /// What `server` hears in the next piece of the track.
    pub fn transcribe(&mut self, server: &mut dyn Server, pcm: &[i16]) -> io::Result<Heard> {
        let heard = if pcm.len() < SHORT {
            self.short(server, pcm)?
        } else {
            server.transcribe(pcm)?
        };
        // A noise says nothing of the language.
        if !heard.text.is_empty() {
            if !self.0.is_empty() {
                self.0.resize(self.0.len() + GAP, 0);
            }
            self.0.extend_from_slice(pcm);
            let over = self.0.len().saturating_sub(BEFORE);
            self.0.drain(..over);
        }
        Ok(heard)
    }

    fn short(&self, server: &mut dyn Server, pcm: &[i16]) -> io::Result<Heard> {
        if !self.0.is_empty() {
            let sound = [&self.0[..], &[0; GAP], pcm].concat();
            let heard = server.transcribe(&sound)?;
            let from = ms(self.0.len() + GAP / 2);
            let own: Vec<Word> = heard
                .words
                .into_iter()
                .filter(|word| word.start >= from)
                .collect();
            if !own.is_empty() {
                let text: Vec<&str> = own.iter().map(|word| word.text.as_str()).collect();
                return Ok(Heard {
                    text: text.join(" "),
                    words: within(own, self.0.len() + GAP, pcm.len()),
                });
            }
        }
        // The engine sometimes stops at the sound before: a real word is still heard in silence,
        // and a noise is not.
        let sound = [&[0; SILENCE], pcm, &[0; SILENCE]].concat();
        let heard = server.transcribe(&sound)?;
        Ok(Heard {
            words: within(heard.words, SILENCE, pcm.len()),
            ..heard
        })
    }
}

/// `words` timed from the start of the piece, which began at the sample `offset` and has `len`.
fn within(mut words: Vec<Word>, offset: usize, len: usize) -> Vec<Word> {
    for word in &mut words {
        word.start = (word.start - ms(offset)).clamp(0, ms(len));
        word.end = (word.end - ms(offset)).clamp(0, ms(len));
    }
    words
}

fn ms(samples: usize) -> i64 {
    super::ms(samples as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers what it is told to, in order, and keeps what it was sent.
    struct Told {
        answers: Vec<Heard>,
        sent: Vec<Vec<i16>>,
    }

    impl Server for Told {
        fn transcribe(&mut self, pcm: &[i16]) -> io::Result<Heard> {
            self.sent.push(pcm.to_vec());
            Ok(self.answers.remove(0))
        }
    }

    fn told(answers: &[Heard]) -> Told {
        Told {
            answers: answers.to_vec(),
            sent: Vec::new(),
        }
    }

    fn heard(words: &[(&str, i64, i64)]) -> Heard {
        let words: Vec<Word> = words
            .iter()
            .map(|&(text, start, end)| Word {
                text: text.into(),
                start,
                end,
            })
            .collect();
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        Heard {
            text: text.join(" "),
            words,
        }
    }

    fn sound(level: i16, seconds: usize) -> Vec<i16> {
        vec![level; seconds * SECOND]
    }

    #[test]
    fn a_long_piece_is_sent_as_it_is() {
        let mut before = Before::default();
        let mut server = told(&[heard(&[("un", 0, 100)]), heard(&[("deux", 0, 100)])]);
        before.transcribe(&mut server, &sound(1, 3)).unwrap();
        before.transcribe(&mut server, &sound(2, 3)).unwrap();
        assert_eq!(server.sent, [sound(1, 3), sound(2, 3)]);
    }

    #[test]
    fn a_short_piece_is_heard_after_the_sound_before_it_and_only_its_words_are_kept() {
        let mut before = Before::default();
        let mut server = told(&[
            heard(&[("la", 0, 100), ("fin", 5_800, 6_000)]),
            // 4 s before, 0.5 s of quiet, then the piece.
            heard(&[
                ("fin", 3_800, 4_000),
                ("allô", 4_450, 4_900),
                ("oui", 5_000, 9_000),
            ]),
        ]);
        before.transcribe(&mut server, &sound(1, 6)).unwrap();
        let answer = before.transcribe(&mut server, &sound(2, 1)).unwrap();
        assert_eq!(answer, heard(&[("allô", 0, 400), ("oui", 500, 1_000)]));
        assert_eq!(
            server.sent[1],
            [sound(1, 4), vec![0; GAP], sound(2, 1)].concat()
        );
    }

    #[test]
    fn a_short_piece_that_gives_no_word_after_the_sound_before_is_heard_in_silence() {
        let mut before = Before::default();
        let mut server = told(&[
            heard(&[("la", 0, 100)]),
            heard(&[("la", 0, 100)]),
            heard(&[("voilà", 1_200, 1_600)]),
        ]);
        before.transcribe(&mut server, &sound(1, 3)).unwrap();
        let answer = before.transcribe(&mut server, &sound(2, 1)).unwrap();
        assert_eq!(answer, heard(&[("voilà", 200, 600)]));
        assert_eq!(
            server.sent[2],
            [sound(0, 1), sound(2, 1), sound(0, 1)].concat()
        );
    }

    #[test]
    fn the_first_short_piece_of_a_track_is_heard_in_silence() {
        let mut server = told(&[heard(&[("bonjour", 1_000, 1_500)])]);
        let answer = Before::default()
            .transcribe(&mut server, &sound(2, 1))
            .unwrap();
        assert_eq!(answer, heard(&[("bonjour", 0, 500)]));
        assert_eq!(server.sent.len(), 1);
    }

    #[test]
    fn a_piece_with_no_word_is_never_the_sound_before() {
        let mut before = Before::default();
        let mut server = told(&[
            heard(&[("la", 0, 100)]),
            heard(&[]),
            heard(&[]),
            heard(&[("oui", 3_600, 3_900)]),
        ]);
        before.transcribe(&mut server, &sound(1, 3)).unwrap();
        before.transcribe(&mut server, &sound(9, 1)).unwrap();
        before.transcribe(&mut server, &sound(2, 1)).unwrap();
        assert_eq!(
            server.sent[3],
            [sound(1, 3), vec![0; GAP], sound(2, 1)].concat()
        );
    }
}
