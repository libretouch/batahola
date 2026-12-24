//! Bounded PCM handoff between the decode thread (producer) and the
//! PipeWire RT callback (consumer).
//!
//! A plain `Mutex<VecDeque<f32>>` rather than a lock-free ring: the
//! callback's hold time is a slice copy, not blocking I/O, and this plugin
//! is not pursuing sub-millisecond RT guarantees anywhere else either — see
//! `plugins/aux/src/capture.rs`, which sends across a channel from inside
//! the same kind of callback.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub type Samples = Arc<Mutex<VecDeque<f32>>>;

#[must_use]
pub fn new_ring() -> Samples {
    Arc::new(Mutex::new(VecDeque::new()))
}

/// How many interleaved samples `buffer_ms` of audio holds at `rate`/`channels`.
#[must_use]
pub fn capacity(buffer_ms: u32, rate: u32, channels: u16) -> usize {
    let frames = u64::from(rate) * u64::from(buffer_ms) / 1000;
    usize::try_from(frames * u64::from(channels)).unwrap_or(usize::MAX)
}

/// Push `data` onto `ring`, blocking in short increments while it is at
/// `capacity` so a decode thread that outruns playback backs off instead of
/// growing the buffer without bound. Gives up early, without pushing
/// everything, once `stop` is set — the caller is shutting down and no
/// longer wants this data delivered.
pub fn push_blocking(ring: &Samples, data: &[f32], capacity: usize, stop: &AtomicBool) {
    let mut offset = 0;
    while offset < data.len() {
        let take = {
            let mut queue = ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Looked at with the lock held: nothing may follow a fade-out.
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let room = capacity.saturating_sub(queue.len());
            if room == 0 {
                0
            } else {
                let take = room.min(data.len() - offset);
                queue.extend(&data[offset..offset + take]);
                take
            }
        };
        if take == 0 {
            std::thread::sleep(Duration::from_millis(20));
        } else {
            offset += take;
        }
    }
}

/// Keep at most `length` of what is on `ring` and fade it to silence, so that
/// playback ends without a click. Returns how long it still plays.
///
/// Whoever fills the ring has to have been told to stop.
#[allow(clippy::cast_precision_loss)]
pub fn fade_out(ring: &Samples, length: Duration, rate: u32, channels: u16) -> Duration {
    let channels = usize::from(channels.max(1));
    let wanted = length.as_millis() * u128::from(rate) / 1000;
    let mut queue = ring
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let frames = (queue.len() / channels).min(usize::try_from(wanted).unwrap_or(usize::MAX));
    queue.truncate(frames * channels);
    for (at, sample) in queue.iter_mut().enumerate() {
        *sample *= 1.0 - (at / channels) as f32 / frames as f32;
    }
    Duration::from_secs_f64(frames as f64 / f64::from(rate.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_rate_times_channels_times_seconds() {
        assert_eq!(capacity(1_000, 44_100, 2), 88_200);
        assert_eq!(capacity(500, 48_000, 1), 24_000);
    }

    #[test]
    fn push_within_capacity_lands_everything() {
        let ring = new_ring();
        let stop = AtomicBool::new(false);
        push_blocking(&ring, &[1.0, 2.0, 3.0], 10, &stop);
        assert_eq!(
            ring.lock().unwrap().iter().copied().collect::<Vec<_>>(),
            vec![1.0, 2.0, 3.0]
        );
    }

    #[test]
    fn a_fade_out_ends_in_silence_and_drops_the_rest() {
        let ring = new_ring();
        ring.lock().unwrap().extend([1.0; 20]);
        // 4 of the 10 frames.
        let left = fade_out(&ring, Duration::from_millis(400), 10, 2);
        assert_eq!(left, Duration::from_millis(400));
        assert_eq!(
            ring.lock().unwrap().iter().copied().collect::<Vec<_>>(),
            [1.0, 1.0, 0.75, 0.75, 0.5, 0.5, 0.25, 0.25]
        );
    }

    #[test]
    fn a_fade_out_makes_do_with_what_there_is() {
        let ring = new_ring();
        ring.lock().unwrap().extend([1.0; 2]);
        let second = Duration::from_secs(1);
        assert_eq!(fade_out(&ring, second, 10, 1), Duration::from_millis(200));
        assert_eq!(*ring.lock().unwrap(), [1.0, 0.5]);
        ring.lock().unwrap().clear();
        assert_eq!(fade_out(&ring, second, 10, 1), Duration::ZERO);
    }

    #[test]
    fn nothing_is_pushed_once_stop_is_set() {
        let ring = new_ring();
        push_blocking(&ring, &[9.0], 10, &AtomicBool::new(true));
        assert!(ring.lock().unwrap().is_empty());
    }

    #[test]
    fn push_stops_early_once_stop_is_set_and_the_ring_is_full() {
        let ring = new_ring();
        ring.lock().unwrap().extend([0.0; 4]);
        let stop = AtomicBool::new(true);
        // Capacity 4 is already full; with `stop` set this must return
        // rather than looping forever waiting for room that will never
        // appear because nothing is draining the ring in this test.
        push_blocking(&ring, &[9.0, 9.0], 4, &stop);
        assert_eq!(ring.lock().unwrap().len(), 4, "no room, so nothing landed");
    }
}
