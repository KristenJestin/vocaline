//! On loudspeakers the others come back in through the microphone. The WebRTC echo canceller
//! (#65: the one PipeWire uses; 91 of 94 sentences written twice without it, none with it) takes
//! them out of what the microphone heard, with what the computer played at that time as its
//! reference. With a headset there is no echo, and it changes nothing that matters.
//!
//! The canceller runs in a process of its own (`helper`), behind a trait.

use std::collections::VecDeque;
use std::io;

/// What takes the echo out.
pub trait Canceller: Send + Sync {
    fn start(&self) -> io::Result<Box<dyn Cancel>>;
}

pub trait Cancel: Send {
    /// Takes out of `near`, what the microphone heard, the echo of `far`, what the computer
    /// played at the same time: as many samples, 16 kHz mono.
    fn cancel(&mut self, near: &mut [i16], far: &[i16]) -> io::Result<()>;
}

/// The samples per millisecond.
const PER_MS: i64 = crate::audio::SAMPLE_RATE as i64 / 1000;
/// What the computer played is kept this long.
const KEPT: usize = 2 * crate::audio::SAMPLE_RATE as usize;

/// What the computer played lately, by the time of its samples.
#[derive(Default)]
pub struct Far {
    /// The time of the first sample kept, in milliseconds.
    start: i64,
    samples: VecDeque<i16>,
}

impl Far {
    /// The computer played `chunk`, its first sample at `at`.
    pub fn played(&mut self, at: i64, chunk: &[i16]) {
        let end = self.start + self.samples.len() as i64 / PER_MS;
        // A hole, or a track opened again: what was kept is not before it any more.
        if self.samples.is_empty() || (at - end).abs() > 50 {
            self.samples.clear();
            self.start = at;
        }
        self.samples.extend(chunk);
        let over = self.samples.len().saturating_sub(KEPT);
        self.samples.drain(..over);
        self.start += over as i64 / PER_MS;
    }

    /// The time after the last sample known; none before the first.
    pub fn end(&self) -> Option<i64> {
        (!self.samples.is_empty()).then(|| self.start + self.samples.len() as i64 / PER_MS)
    }

    /// What was played from `at`, `n` samples; quiet where nothing is known.
    pub fn from(&self, at: i64, n: usize) -> Vec<i16> {
        let first = (at - self.start) * PER_MS;
        (0..n as i64)
            .map(|i| {
                usize::try_from(first + i)
                    .ok()
                    .and_then(|i| self.samples.get(i).copied())
                    .unwrap_or(0)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_computer_played_is_found_by_its_time() {
        let mut far = Far::default();
        far.played(1_000, &[1; 1_600]);
        far.played(1_100, &[2; 1_600]);
        assert_eq!(far.end(), Some(1_200));
        let heard = far.from(1_050, 1_600);
        assert_eq!(&heard[..800], &[1; 800][..]);
        assert_eq!(&heard[800..], &[2; 800][..]);
        // Before what is kept, and after: quiet.
        assert_eq!(far.from(900, 1_600)[..1_600], [0; 1_600]);
        // A track opened again later starts it over.
        far.played(5_000, &[3; 160]);
        assert_eq!(far.from(5_000, 160), [3; 160]);
        assert_eq!(far.end(), Some(5_010));
    }
}
