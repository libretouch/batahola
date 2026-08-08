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
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let take = {
            let mut queue = ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
