//! The backend abstraction.
//!
//! Deliberately narrow: create a sink, link plugin nodes into it, set volume,
//! tear down. It says nothing about samples, which is the whole point — the
//! daemon must never be in the audio path.
//!
//! The methods are synchronous. PipeWire drives its own main loop and the
//! calls here are graph edits rather than I/O, so the backend runs on its own
//! thread and the daemon talks to it over a channel.

use std::{collections::BTreeMap, fmt::Debug};

use batahola_core::{Result, SampleRate, StreamFormat, Volume};

use crate::resample::ResamplerMode;

/// A node in the audio graph, as identified by the backend.
///
/// For the PipeWire backend this is the global object id a plugin reports via
/// `AnnounceNode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

/// A live link from a source node into the sink chain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamHandle {
    pub node: NodeId,
    pub mode: ResamplerMode,
}

/// Graph operations the daemon needs.
pub trait AudioBackend: Debug + Send {
    /// The rate the sink runs at. Fixed for the process lifetime.
    fn sink_rate(&self) -> SampleRate;

    /// Link `node` into the sink chain, inserting whatever conversion
    /// [`crate::plan_resampling`] calls for.
    fn attach(&mut self, node: NodeId, format: StreamFormat) -> Result<StreamHandle>;

    /// Unlink a previously attached node. Idempotent: detaching something
    /// already gone succeeds, because a plugin that crashed has already taken
    /// its node with it.
    fn detach(&mut self, handle: StreamHandle) -> Result<()>;

    /// Set the master volume applied in the sink chain.
    ///
    /// Takes a [`Volume`], which is perceptual; the backend converts to
    /// amplitude at the point it talks to the graph. Contrast `set_node_gain`
    /// below, which takes a raw amplitude — the two are different scales and
    /// the type is what keeps them apart.
    ///
    /// Not called for sources that advertised `OWN_VOLUME`; those are sent
    /// their level directly so the signal is not attenuated twice.
    fn set_master_volume(&mut self, volume: Volume) -> Result<()>;

    /// Set the gain of one attached node, independent of master volume.
    ///
    /// This is how crossfades are performed: the daemon ramps the outgoing
    /// node down and the incoming one up over the transition. Keeping it per
    /// node rather than folding it into master volume means a transition does
    /// not disturb the level the user set.
    fn set_node_gain(&mut self, node: NodeId, gain: f32) -> Result<()>;

    /// Set named controls of the configured filter (`[sink] filter`), such
    /// as a filter-chain's `"bass:Gain 1"`. Kept and applied again whenever
    /// the filter node (re)appears. Without a configured filter this does
    /// nothing.
    fn set_filter_controls(&mut self, controls: &[(String, f32)]) -> Result<()>;

    /// Currently attached streams, for diagnostics.
    fn attached(&self) -> Vec<StreamHandle>;

    /// Resolve a node by property match, for audio the plugin did not create.
    ///
    /// Bluetooth and aux both need this: BlueZ and the session manager create
    /// those nodes, so the plugin never learns an id and names the node by
    /// properties instead (`Daemon1.AnnounceNodeMatch`). All supplied
    /// properties must match.
    ///
    /// A backend that finds nothing should *remember the query*, so a node
    /// appearing later — a phone connecting — is reported through
    /// [`Self::take_newly_matched`] rather than being missed.
    ///
    /// The default resolves nothing, which is right for a backend with no
    /// graph to search.
    fn resolve_node(&self, properties: &BTreeMap<String, String>) -> Option<NodeId> {
        let _ = properties;
        None
    }

    /// Drain queries from [`Self::resolve_node`] that have since matched a node.
    ///
    /// Meant to be polled. Returns the original query alongside the node, so
    /// the caller can map it back to whichever source registered it.
    fn take_newly_matched(&self) -> Vec<(BTreeMap<String, String>, NodeId)> {
        Vec::new()
    }

    /// Drain the nodes that have left the graph, with whatever was linked to
    /// them.
    ///
    /// Meant to be polled. A node's id is free for another one afterwards, so
    /// each comes with whether a node of that id is in the graph now.
    fn take_vanished(&self) -> Vec<(NodeId, bool)> {
        Vec::new()
    }
}
