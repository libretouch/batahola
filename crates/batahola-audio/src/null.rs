//! A backend that wires nothing and plays nothing.
//!
//! It still runs the real policy — [`crate::plan_resampling`] decides each
//! stream's mode exactly as it would on hardware — so daemon logic can be
//! tested on a workstation with no PipeWire, no sound card, and no plugins.

use std::collections::BTreeMap;

use batahola_core::{Result, SampleRate, StreamFormat, Volume};

use crate::{
    backend::{AudioBackend, NodeId, StreamHandle},
    config::SinkConfig,
    resample::plan_resampling,
};

#[derive(Debug)]
pub struct NullBackend {
    rate: SampleRate,
    attached: Vec<StreamHandle>,
    volume: Volume,
    gains: BTreeMap<u32, f32>,
    filter_controls: BTreeMap<String, f32>,
}

impl NullBackend {
    pub fn new(config: &SinkConfig) -> Result<Self> {
        Ok(Self {
            rate: config.sample_rate()?,
            attached: Vec::new(),
            volume: Volume::default(),
            gains: BTreeMap::new(),
            filter_controls: BTreeMap::new(),
        })
    }

    /// The last volume set, for assertions in tests.
    #[must_use]
    pub const fn volume(&self) -> Volume {
        self.volume
    }

    /// The last gain set on a node, for assertions in tests.
    #[must_use]
    pub fn node_gain(&self, node: NodeId) -> Option<f32> {
        self.gains.get(&node.0).copied()
    }

    /// The last value set for a filter control, for assertions in tests.
    #[must_use]
    pub fn filter_control(&self, name: &str) -> Option<f32> {
        self.filter_controls.get(name).copied()
    }
}

impl AudioBackend for NullBackend {
    fn sink_rate(&self) -> SampleRate {
        self.rate
    }

    fn attach(&mut self, node: NodeId, format: StreamFormat) -> Result<StreamHandle> {
        let handle = StreamHandle {
            node,
            mode: plan_resampling(&format, self.rate),
        };
        tracing::debug!(
            node = node.0,
            plan = %crate::resample::explain(&format, self.rate),
            "null backend attach"
        );
        self.attached.retain(|h| h.node != node);
        self.attached.push(handle);
        Ok(handle)
    }

    fn detach(&mut self, handle: StreamHandle) -> Result<()> {
        self.attached.retain(|h| h.node != handle.node);
        self.gains.remove(&handle.node.0);
        Ok(())
    }

    fn set_master_volume(&mut self, volume: Volume) -> Result<()> {
        self.volume = volume;
        Ok(())
    }

    fn set_node_gain(&mut self, node: NodeId, gain: f32) -> Result<()> {
        self.gains.insert(node.0, gain.clamp(0.0, 1.0));
        Ok(())
    }

    fn set_filter_controls(&mut self, controls: &[(String, f32)]) -> Result<()> {
        for (name, value) in controls {
            self.filter_controls.insert(name.clone(), *value);
        }
        Ok(())
    }

    fn attached(&self) -> Vec<StreamHandle> {
        self.attached.clone()
    }
}

#[cfg(test)]
mod tests {
    use batahola_core::{
        ClockClass,
        audio::{ChannelLayout, SampleFormat},
    };

    use super::*;
    use crate::resample::ResamplerMode;

    fn backend() -> NullBackend {
        NullBackend::new(&SinkConfig::default()).unwrap()
    }

    fn format(rate: u32, clock: ClockClass) -> StreamFormat {
        StreamFormat {
            rate: SampleRate::new(rate).unwrap(),
            channels: ChannelLayout::Stereo,
            sample_format: SampleFormat::F32,
            clock,
        }
    }

    #[test]
    fn attach_applies_the_real_resampling_policy() {
        let mut backend = backend();
        let handle = backend
            .attach(NodeId(7), format(48_000, ClockClass::Clockless))
            .unwrap();
        assert_eq!(
            handle.mode,
            ResamplerMode::FixedRatio {
                numerator: 39,
                denominator: 40
            }
        );
        assert_eq!(backend.attached().len(), 1);
    }

    #[test]
    fn reattaching_the_same_node_replaces_rather_than_duplicates() {
        let mut backend = backend();
        backend
            .attach(NodeId(7), format(48_000, ClockClass::Clockless))
            .unwrap();
        let second = backend
            .attach(NodeId(7), format(44_100, ClockClass::RemoteClocked))
            .unwrap();

        assert_eq!(backend.attached(), vec![second]);
        assert!(second.mode.is_adaptive());
    }

    #[test]
    fn detaching_an_unknown_node_succeeds() {
        // A plugin that crashed took its node with it; the daemon still calls
        // detach during cleanup and must not be told that is an error.
        let mut backend = backend();
        let ghost = StreamHandle {
            node: NodeId(99),
            mode: ResamplerMode::Bypass,
        };
        assert!(backend.detach(ghost).is_ok());
        assert!(backend.attached().is_empty());
    }

    #[test]
    fn node_gain_is_tracked_per_node_and_clamped() {
        let mut backend = backend();
        backend
            .attach(NodeId(1), format(48_000, ClockClass::Clockless))
            .unwrap();
        backend
            .attach(NodeId(2), format(48_000, ClockClass::Clockless))
            .unwrap();

        backend.set_node_gain(NodeId(1), 0.25).unwrap();
        backend.set_node_gain(NodeId(2), 4.0).unwrap();

        assert_eq!(backend.node_gain(NodeId(1)), Some(0.25));
        assert_eq!(
            backend.node_gain(NodeId(2)),
            Some(1.0),
            "gain must not exceed unity"
        );
    }

    #[test]
    fn detaching_forgets_the_nodes_gain() {
        // Otherwise a node id reused by a later plugin would inherit a gain
        // left mid-crossfade, and come back quieter than it should.
        let mut backend = backend();
        let handle = backend
            .attach(NodeId(1), format(48_000, ClockClass::Clockless))
            .unwrap();
        backend.set_node_gain(NodeId(1), 0.3).unwrap();
        backend.detach(handle).unwrap();

        assert_eq!(backend.node_gain(NodeId(1)), None);
    }

    #[test]
    fn sink_rate_comes_from_config() {
        let config = SinkConfig {
            rate_hz: 96_000,
            ..SinkConfig::default()
        };
        assert_eq!(NullBackend::new(&config).unwrap().sink_rate().get(), 96_000);
    }
}
