//! The signal the mock source produces.
//!
//! A test needs audio it can recognise coming out of the graph, not audio
//! that sounds good, so this is a plain sine at a configurable frequency —
//! cheap enough to generate in the realtime callback with no ring buffer and
//! no producer thread behind it.
//!
//! Phase is carried across callbacks. Restarting it per buffer would put a
//! discontinuity at every quantum boundary, which is audible as a buzz and
//! would show up in any spectral assertion a test makes.

use std::f32::consts::TAU;

/// A running sine, sampled one frame at a time.
#[derive(Debug, Clone, Copy)]
pub struct Tone {
    /// Radians advanced per frame.
    step: f32,
    /// Current phase, kept in `[0, TAU)` so it cannot drift into the range
    /// where `f32` steps coarser than the increment and the pitch sags.
    phase: f32,
    amplitude: f32,
}

impl Tone {
    /// `frequency` and `rate` in Hz; `amplitude` is linear, clamped to
    /// `[0, 1]`.
    #[must_use]
    pub fn new(frequency: f32, rate: u32, amplitude: f32) -> Self {
        let rate = rate.max(1);
        Self {
            #[allow(clippy::cast_precision_loss)] // Sample rates are far below f32's exact range.
            step: TAU * frequency / rate as f32,
            phase: 0.0,
            amplitude: amplitude.clamp(0.0, 1.0),
        }
    }

    /// The next frame's sample value, advancing the phase.
    pub fn next_sample(&mut self) -> f32 {
        let value = self.phase.sin() * self.amplitude;
        self.phase += self.step;
        if self.phase >= TAU {
            self.phase -= TAU;
        }
        value
    }

    /// Fill `frames` of interleaved audio, the same sample on every channel.
    ///
    /// Mono content duplicated across channels rather than a stereo image:
    /// a test asserting on one channel should not have to know which.
    pub fn fill(&mut self, frames: &mut [f32], channels: u16) {
        let channels = usize::from(channels.max(1));
        for frame in frames.chunks_mut(channels) {
            let value = self.next_sample();
            frame.fill(value);
        }
    }

    /// Silence of the same shape, for the stopped state.
    pub fn fill_silence(frames: &mut [f32]) {
        frames.fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Peak of a full sine period, within a tolerance that allows for the
    /// sample grid never landing exactly on the crest.
    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0_f32, |max, s| max.max(s.abs()))
    }

    #[test]
    fn amplitude_is_respected_and_clamped() {
        let mut quiet = Tone::new(1_000.0, 48_000, 0.25);
        let mut buffer = [0.0; 480];
        quiet.fill(&mut buffer, 1);
        assert!((peak(&buffer) - 0.25).abs() < 0.01);

        let mut loud = Tone::new(1_000.0, 48_000, 9.0);
        loud.fill(&mut buffer, 1);
        assert!(peak(&buffer) <= 1.0, "amplitude must not exceed full scale");
    }

    #[test]
    fn phase_carries_across_buffers() {
        // The join between two fills must be as smooth as the middle of one,
        // or every quantum boundary clicks.
        let mut tone = Tone::new(1_000.0, 48_000, 1.0);
        let mut first = [0.0; 64];
        let mut second = [0.0; 64];
        tone.fill(&mut first, 1);
        tone.fill(&mut second, 1);

        let inner_step = (first[1] - first[0]).abs();
        let joint_step = (second[0] - first[63]).abs();
        assert!(
            joint_step < inner_step * 3.0,
            "discontinuity at the buffer joint: {joint_step} vs {inner_step}"
        );
    }

    #[test]
    fn phase_stays_bounded_over_a_long_run() {
        // Left to accumulate, phase reaches magnitudes where f32's spacing
        // exceeds the per-frame step and the tone drifts flat.
        let mut tone = Tone::new(440.0, 48_000, 1.0);
        let mut buffer = vec![0.0; 4_800];
        for _ in 0..200 {
            tone.fill(&mut buffer, 2);
        }
        assert!(tone.phase >= 0.0 && tone.phase < TAU);
        assert!(
            (peak(&buffer) - 1.0).abs() < 0.01,
            "the tone must not decay"
        );
    }

    #[test]
    fn every_channel_carries_the_same_frame() {
        let mut tone = Tone::new(1_000.0, 48_000, 1.0);
        let mut buffer = [0.0; 8];
        tone.fill(&mut buffer, 2);
        for frame in buffer.chunks(2) {
            assert!((frame[0] - frame[1]).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn a_zero_rate_does_not_divide_by_zero() {
        let mut tone = Tone::new(440.0, 0, 1.0);
        let mut buffer = [0.0; 16];
        tone.fill(&mut buffer, 1);
        assert!(buffer.iter().all(|s| s.is_finite()));
    }
}
