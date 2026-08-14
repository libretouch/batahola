//! A record of what the daemon asked this plugin to do.
//!
//! The point of the mock: a test can assert on the daemon's *outgoing*
//! behaviour, which is otherwise only visible as side effects on real
//! hardware. "Selecting a preset activates the source before loading the
//! item" and "a plugin-initiated activation does not also send play" are both
//! statements about this sequence, and both were previously only checkable by
//! reading logs.
//!
//! Bounded, because a long-running mock left in a test rig must not grow
//! without limit; the oldest entries are dropped first, since a test asserts
//! on what happened most recently.

use std::collections::VecDeque;

/// Every call the daemon can make into a source, flattened to one type.
///
/// Rendered as a single string rather than a struct because the whole point
/// is comparing sequences: `busctl` printing `activate:mock:user` is directly
/// assertable in a shell test, and a Rust test can match on the same text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub call: String,
}

impl Entry {
    pub fn new(call: impl Into<String>) -> Self {
        Self { call: call.into() }
    }
}

/// A bounded, ordered record of daemon calls.
#[derive(Debug)]
pub struct Journal {
    entries: VecDeque<Entry>,
    capacity: usize,
}

impl Journal {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    pub fn record(&mut self, call: impl Into<String>) {
        if self.entries.len() == self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry::new(call));
    }

    /// Everything recorded, oldest first.
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.call.clone()).collect()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Whether `expected` appears as a contiguous run, oldest-to-newest.
    ///
    /// Contiguous rather than merely ordered: a test that says "activate then
    /// load" usually means nothing came between, and a subsequence match
    /// would quietly pass when the daemon interposed something unexpected.
    #[must_use]
    pub fn contains_sequence(&self, expected: &[String]) -> bool {
        if expected.is_empty() {
            return true;
        }
        let calls = self.calls();
        calls.windows(expected.len()).any(|w| w == expected)
    }
}

impl Default for Journal {
    fn default() -> Self {
        Self::new(256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn calls_come_back_oldest_first() {
        let mut journal = Journal::new(8);
        journal.record("activate");
        journal.record("play");
        assert_eq!(journal.calls(), strings(&["activate", "play"]));
    }

    #[test]
    fn the_oldest_entry_is_dropped_at_capacity() {
        let mut journal = Journal::new(2);
        journal.record("a");
        journal.record("b");
        journal.record("c");
        assert_eq!(journal.calls(), strings(&["b", "c"]));
    }

    #[test]
    fn a_contiguous_run_matches() {
        let mut journal = Journal::new(8);
        for call in ["activate", "load", "play"] {
            journal.record(call);
        }
        assert!(journal.contains_sequence(&strings(&["activate", "load"])));
        assert!(journal.contains_sequence(&strings(&["load", "play"])));
    }

    #[test]
    fn an_interrupted_run_does_not_match() {
        // The distinction that makes the assertion worth anything.
        let mut journal = Journal::new(8);
        for call in ["activate", "pause", "load"] {
            journal.record(call);
        }
        assert!(!journal.contains_sequence(&strings(&["activate", "load"])));
    }

    #[test]
    fn an_empty_expectation_is_vacuously_true() {
        assert!(Journal::new(4).contains_sequence(&[]));
    }

    #[test]
    fn clearing_gives_a_test_a_fresh_start() {
        let mut journal = Journal::new(4);
        journal.record("activate");
        journal.clear();
        assert!(journal.calls().is_empty());
    }

    #[test]
    fn zero_capacity_is_treated_as_one() {
        // Configuration should not be able to produce a journal that panics
        // or silently records nothing.
        let mut journal = Journal::new(0);
        journal.record("activate");
        assert_eq!(journal.calls(), strings(&["activate"]));
    }
}
