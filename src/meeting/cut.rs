//! Where a track of a meeting is cut into pieces, live: a piece closes at 0.8 s of quiet, and
//! before it passes 11 s it is cut at its last short quiet (#65 measured both at 12 s; #75 found
//! that crispasr 0.8.61 answers nothing, every time and on a fresh server, for some pieces longer
//! than about 11.4 s, and always answered those of 11.4 s and less).
//!
//! What is speech is told by loudness against the track's own noise floor: the quietest 10 ms of
//! the last 3 s. It costs nothing next to the decoding and needs no model nor library; Silero
//! (as in #65) tells speech from music or a loud room better, which this does not try to.

use crate::audio::{SAMPLE_RATE, rms};
use std::collections::VecDeque;

/// 10 ms: the step at which speech is told from quiet.
const FRAME: usize = SAMPLE_RATE as usize / 100;
/// The quiet that closes a piece.
const CLOSE: usize = SAMPLE_RATE as usize * 8 / 10;
/// The length a piece does not pass.
const LONGEST: usize = SAMPLE_RATE as usize * 11;
/// A quiet this long inside a piece is where a piece too long is cut.
const SHORT_QUIET: usize = SAMPLE_RATE as usize / 5;
/// Sound kept before the first speech and after the last, so no word loses its edge.
const PAD: usize = SAMPLE_RATE as usize / 5;
/// Less speech than this (a click, a knock) is not a piece.
const LEAST_SPEECH: usize = SAMPLE_RATE as usize / 10;
/// Below this loudness nothing is speech, however quiet the track.
const MIN_LEVEL: f32 = 0.003;
/// Speech is this many times louder than the noise floor.
const ABOVE_FLOOR: f32 = 3.0;
/// The frames the floor is the quietest of: 3 s, long enough to hold a breath between words, so
/// a long sentence never becomes the floor.
const FLOOR_FRAMES: usize = 300;

/// A closed piece: its first sample counted from the start of the track, and its sound.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub start: u64,
    pub samples: Vec<i16>,
}

struct Open {
    start: u64,
    samples: Vec<i16>,
    /// Where the first speech begins, and where the last one ends, in `samples`.
    first_speech: usize,
    speech_end: usize,
    /// The quiet heard since the last speech.
    quiet: usize,
    /// The middle of the last short quiet, and where the speech after it began: where a piece
    /// too long is cut.
    cut: Option<(usize, usize)>,
}

pub struct Cutter {
    /// The loudness of the last frames, for the floor.
    levels: VecDeque<f32>,
    /// Samples seen, a frame at a time.
    seen: u64,
    /// Samples not yet a whole frame.
    rest: Vec<i16>,
    /// The last `PAD` samples before a piece opens.
    before: VecDeque<i16>,
    open: Option<Open>,
}

impl Default for Cutter {
    fn default() -> Cutter {
        Cutter {
            // Until the track has been heard for 3 s, anything over the least level is speech:
            // a word said as the meeting starts is not lost, a noisy room costs one piece.
            levels: vec![MIN_LEVEL / ABOVE_FLOOR; FLOOR_FRAMES].into(),
            seen: 0,
            rest: Vec::new(),
            before: VecDeque::new(),
            open: None,
        }
    }
}

impl Cutter {
    /// The pieces that `samples` closed, in order.
    pub fn push(&mut self, samples: &[i16]) -> Vec<Piece> {
        self.rest.extend_from_slice(samples);
        let whole = self.rest.len() / FRAME * FRAME;
        let frames: Vec<i16> = self.rest.drain(..whole).collect();
        let mut closed = Vec::new();
        for frame in frames.chunks(FRAME) {
            closed.extend(self.frame(frame));
        }
        closed
    }

    /// The piece left open, as it is now, from its first sample.
    pub fn open(&self) -> Option<(u64, &[i16])> {
        self.open
            .as_ref()
            .map(|open| (open.start, &open.samples[..]))
    }

    /// The track ended: the open piece is closed.
    pub fn finish(mut self) -> Option<Piece> {
        let rest = std::mem::take(&mut self.rest);
        if let Some(open) = &mut self.open {
            open.samples.extend_from_slice(&rest);
        }
        self.open.take().and_then(close)
    }

    fn frame(&mut self, frame: &[i16]) -> Option<Piece> {
        let level = rms(frame);
        self.levels.pop_front();
        self.levels.push_back(level);
        let floor = self.levels.iter().copied().fold(f32::INFINITY, f32::min);
        let speech = level > MIN_LEVEL.max(floor * ABOVE_FLOOR);
        let start = self.seen;
        self.seen += frame.len() as u64;

        let Some(open) = &mut self.open else {
            if speech {
                let mut samples: Vec<i16> = self.before.drain(..).collect();
                let first_speech = samples.len();
                samples.extend_from_slice(frame);
                self.open = Some(Open {
                    start: start - first_speech as u64,
                    speech_end: samples.len(),
                    samples,
                    first_speech,
                    quiet: 0,
                    cut: None,
                });
            } else {
                self.before.extend(frame);
                let over = self.before.len().saturating_sub(PAD);
                self.before.drain(..over);
            }
            return None;
        };

        let at = open.samples.len();
        open.samples.extend_from_slice(frame);
        if speech {
            if open.quiet >= SHORT_QUIET {
                open.cut = Some((at - open.quiet / 2, at));
            }
            open.quiet = 0;
            open.speech_end = open.samples.len();
        } else {
            open.quiet += frame.len();
        }

        if open.quiet >= CLOSE {
            let open = self.open.take().expect("open");
            // The quiet after the piece is what comes before the next one.
            let tail = &open.samples[open.samples.len() - PAD..];
            self.before = tail.iter().copied().collect();
            return close(open);
        }
        if open.samples.len() < LONGEST {
            return None;
        }
        let open = self.open.take().expect("open");
        match open.cut {
            Some((cut, resumed)) => {
                let rest = Open {
                    start: open.start + cut as u64,
                    samples: open.samples[cut..].to_vec(),
                    first_speech: resumed - cut,
                    speech_end: open.speech_end - cut,
                    quiet: open.quiet,
                    cut: None,
                };
                self.open = Some(rest);
                close(Open {
                    samples: open.samples[..cut].to_vec(),
                    ..open
                })
            }
            // Speech with no quiet in it for 11 s: cut where it is.
            None => close(open),
        }
    }
}

/// The piece, without the quiet after its last speech but `PAD`; none if it holds too little
/// speech to be any.
fn close(open: Open) -> Option<Piece> {
    let end = (open.speech_end + PAD).min(open.samples.len());
    if open.speech_end.saturating_sub(open.first_speech) < LEAST_SPEECH {
        return None;
    }
    let mut samples = open.samples;
    samples.truncate(end);
    Some(Piece {
        start: open.start,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: usize = SAMPLE_RATE as usize;

    fn quiet(seconds: f64) -> Vec<i16> {
        vec![0; (seconds * S as f64) as usize]
    }

    /// A loud tone with a 10 ms dip every half second, as speech has between its sounds.
    fn speech(seconds: f64) -> Vec<i16> {
        (0..(seconds * S as f64) as usize)
            .map(|i| match (i / FRAME % 50, i % 2) {
                (25, _) => 0,
                (_, 0) => 3000,
                _ => -3000,
            })
            .collect()
    }

    fn cut(parts: &[Vec<i16>]) -> Vec<Piece> {
        let mut cutter = Cutter::default();
        let mut pieces = Vec::new();
        for part in parts {
            // As a capture gives it: 100 ms at a time.
            for chunk in part.chunks(S / 10) {
                pieces.extend(cutter.push(chunk));
            }
        }
        pieces.extend(cutter.finish());
        pieces
    }

    fn seconds(samples: usize) -> f64 {
        samples as f64 / S as f64
    }

    #[test]
    fn a_pause_of_a_second_closes_a_piece_and_a_short_one_does_not() {
        let pieces = cut(&[
            quiet(1.0),
            speech(2.0),
            quiet(0.5),
            speech(1.0),
            quiet(1.0),
            speech(1.0),
            quiet(2.0),
        ]);
        assert_eq!(pieces.len(), 2);
        // From 0.2 s before the first speech to 0.2 s after the last.
        assert_eq!(seconds(pieces[0].start as usize), 0.8);
        assert_eq!(seconds(pieces[0].samples.len()), 3.9);
        assert_eq!(seconds(pieces[1].start as usize), 5.3);
        assert_eq!(seconds(pieces[1].samples.len()), 1.4);
    }

    #[test]
    fn a_piece_never_passes_eleven_seconds_and_is_cut_at_its_last_short_quiet() {
        let pieces = cut(&[
            speech(5.0),
            quiet(0.4),
            speech(5.0),
            quiet(0.3),
            speech(5.0),
            quiet(1.0),
        ]);
        assert_eq!(pieces.len(), 2);
        assert!(pieces.iter().all(|p| p.samples.len() <= 11 * S));
        // Cut in the middle of the second quiet; nothing lost or doubled between the two.
        assert_eq!(seconds(pieces[1].start as usize), 10.55);
        assert_eq!(
            pieces[0].start as usize + pieces[0].samples.len(),
            pieces[1].start as usize
        );
    }

    #[test]
    fn speech_with_no_quiet_is_cut_at_eleven_seconds_without_losing_a_sample() {
        let pieces = cut(&[speech(30.0)]);
        assert_eq!(pieces.len(), 3);
        let total: usize = pieces.iter().map(|p| p.samples.len()).sum();
        assert_eq!(total, 30 * S);
        assert_eq!(pieces[1].start as usize, 11 * S);
    }

    #[test]
    fn a_click_is_not_a_piece() {
        assert!(cut(&[quiet(1.0), speech(0.05), quiet(2.0)]).is_empty());
        assert!(cut(&[quiet(3.0)]).is_empty());
    }

    #[test]
    fn a_steady_noise_becomes_the_floor_and_speech_over_it_is_still_cut() {
        let noise = |i: usize| if i.is_multiple_of(2) { 600 } else { -600 };
        let over_noise = |samples: Vec<i16>| -> Vec<i16> {
            samples
                .into_iter()
                .enumerate()
                .map(|(i, s)| s.saturating_add(noise(i)))
                .collect()
        };
        let noisy = |seconds: f64| over_noise(quiet(seconds));
        let pieces = cut(&[
            noisy(4.0),
            over_noise(speech(1.0)),
            noisy(2.0),
            over_noise(speech(1.0)),
            noisy(2.0),
        ]);
        let starts: Vec<f64> = pieces.iter().map(|p| seconds(p.start as usize)).collect();
        // The first 3 s, before the floor is known, are taken for speech.
        assert_eq!(starts, [0.0, 3.8, 6.8]);
    }

    #[test]
    fn the_open_piece_is_shown_from_its_first_sample() {
        let mut cutter = Cutter::default();
        cutter.push(&quiet(1.0));
        assert!(cutter.open().is_none());
        cutter.push(&speech(0.5));
        let (start, samples) = cutter.open().unwrap();
        assert_eq!(seconds(start as usize), 0.8);
        assert_eq!(seconds(samples.len()), 0.7);
    }
}
