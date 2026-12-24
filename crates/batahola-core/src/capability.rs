//! What a plugin declares it can do.
//!
//! Capabilities are negotiated once at registration. Control surfaces render
//! from them — a transport bar greys out `Seek` for internet radio, and the
//! queue view disappears entirely for Bluetooth.

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    /// Which halves of the plugin protocol a process implements.
    ///
    /// These are not exclusive. Bluetooth and network casting are both: they
    /// deliver audio *and* carry transport commands from the phone, which is
    /// why control surfaces are not a separate plugin kind.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct PluginRole: u8 {
        /// Publishes one or more playable sources.
        const SOURCE  = 1 << 0;
        /// Issues transport commands and consumes state broadcasts.
        const CONTROL = 1 << 1;
    }
}

bitflags! {
    /// Per-source transport and browsing features.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct SourceCapabilities: u32 {
        const PLAY     = 1 << 0;
        const PAUSE    = 1 << 1;
        const STOP     = 1 << 2;
        const NEXT     = 1 << 3;
        const PREVIOUS = 1 << 4;
        /// Seeking within the current item.
        const SEEK     = 1 << 5;
        /// Hierarchical browsing (file trees, UPnP containers, playlists).
        const BROWSE   = 1 << 6;
        const SEARCH   = 1 << 7;
        /// The daemon owns a queue for this source.
        const QUEUE    = 1 << 8;
        const SHUFFLE  = 1 << 9;
        const REPEAT   = 1 << 10;
        /// The source applies volume itself (Bluetooth absolute volume,
        /// network casting). The daemon forwards level changes instead of
        /// applying them in the graph, to avoid attenuating twice.
        const OWN_VOLUME = 1 << 11;
        /// Transport state can change without the daemon asking — a phone
        /// pressing play over AVRCP. The daemon treats the source as the
        /// authority rather than the other way round.
        const REMOTE_DRIVEN = 1 << 12;

        /// The source offers named actions beyond transport — "like this
        /// track", "enter pairing mode", "add to favourites".
        ///
        /// The daemon routes them and never interprets them, which is why
        /// there is one bit rather than one per action: what a thumbs-up
        /// means is the plugin's business.
        const ACTIONS = 1 << 13;

        /// The source's audio must not be captured.
        ///
        /// A declaration, not a guarantee. On a device the user physically
        /// controls, capture cannot be prevented — this exists so the daemon
        /// can refuse the routes that *are* enforceable, chiefly sending the
        /// audio off the device over a network, and can decline monitor
        /// links. It is not DRM and the daemon never claims that it is.
        const PROTECTED_CONTENT = 1 << 14;

        /// Some of the source's containers belong to the user: items can be
        /// added, updated and removed. Which ones is marked per browse
        /// entry, see `TrackMetadata::writable`.
        const EDITABLE = 1 << 15;

        /// The source is known but not there right now, like a phone that was
        /// used before. Activating it establishes the connection first; while
        /// that lasts it reports `Buffering`, and if it fails the source
        /// releases the path again.
        const DISCONNECTED = 1 << 16;

        /// The common set for a local, fully controllable library source.
        const LOCAL_LIBRARY = Self::PLAY.bits()
            | Self::PAUSE.bits()
            | Self::STOP.bits()
            | Self::NEXT.bits()
            | Self::PREVIOUS.bits()
            | Self::SEEK.bits()
            | Self::BROWSE.bits()
            | Self::SEARCH.bits()
            | Self::QUEUE.bits()
            | Self::SHUFFLE.bits()
            | Self::REPEAT.bits();

        /// An unbounded stream: it plays or it does not.
        const LIVE_STREAM = Self::PLAY.bits() | Self::STOP.bits();
    }
}

impl SourceCapabilities {
    /// Whether the daemon should treat the source as the authority on
    /// transport state rather than issuing commands and assuming they took.
    #[must_use]
    pub const fn is_remote_driven(self) -> bool {
        self.contains(Self::REMOTE_DRIVEN)
    }

    /// Whether volume changes must be forwarded to the source instead of
    /// applied in the audio graph.
    #[must_use]
    pub const fn owns_volume(self) -> bool {
        self.contains(Self::OWN_VOLUME)
    }

    /// Whether this source's audio may leave the device.
    ///
    /// The one capture route a daemon can genuinely close is the network one,
    /// because it is the only one that does not require physical access. Any
    /// streaming or multi-room output must consult this before adding a
    /// source to a group.
    #[must_use]
    pub const fn may_leave_the_device(self) -> bool {
        !self.contains(Self::PROTECTED_CONTENT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_can_be_both_source_and_control() {
        let bluetooth = PluginRole::SOURCE | PluginRole::CONTROL;
        assert!(bluetooth.contains(PluginRole::SOURCE));
        assert!(bluetooth.contains(PluginRole::CONTROL));
    }

    #[test]
    fn live_stream_cannot_seek_or_skip() {
        let radio = SourceCapabilities::LIVE_STREAM;
        assert!(radio.contains(SourceCapabilities::PLAY));
        assert!(!radio.contains(SourceCapabilities::SEEK));
        assert!(!radio.contains(SourceCapabilities::NEXT));
    }

    #[test]
    fn local_library_is_fully_controllable_but_does_not_own_volume() {
        let files = SourceCapabilities::LOCAL_LIBRARY;
        assert!(files.contains(SourceCapabilities::SEEK | SourceCapabilities::QUEUE));
        assert!(!files.owns_volume());
        assert!(!files.is_remote_driven());
    }

    #[test]
    fn an_ordinary_source_may_leave_the_device() {
        assert!(SourceCapabilities::LOCAL_LIBRARY.may_leave_the_device());
        assert!(SourceCapabilities::LIVE_STREAM.may_leave_the_device());
    }

    #[test]
    fn protected_content_may_not_leave_the_device() {
        // The only capture route a daemon can genuinely close is the network
        // one; everything else needs physical access it cannot deny.
        let protected = SourceCapabilities::LIVE_STREAM | SourceCapabilities::PROTECTED_CONTENT;
        assert!(!protected.may_leave_the_device());
    }

    #[test]
    fn protection_is_independent_of_every_other_capability() {
        // A protected source is otherwise ordinary: it still seeks, browses,
        // and reports metadata. Nothing else may be inferred from the bit.
        let protected = SourceCapabilities::LOCAL_LIBRARY | SourceCapabilities::PROTECTED_CONTENT;
        assert!(protected.contains(SourceCapabilities::SEEK));
        assert!(protected.contains(SourceCapabilities::BROWSE));
        assert!(!protected.is_remote_driven());
    }

    #[test]
    fn bluetooth_shape_is_remote_driven_and_owns_volume() {
        let bt = SourceCapabilities::PLAY
            | SourceCapabilities::PAUSE
            | SourceCapabilities::NEXT
            | SourceCapabilities::PREVIOUS
            | SourceCapabilities::OWN_VOLUME
            | SourceCapabilities::REMOTE_DRIVEN;
        assert!(bt.is_remote_driven());
        assert!(bt.owns_volume());
        assert!(!bt.contains(SourceCapabilities::BROWSE));
    }
}
