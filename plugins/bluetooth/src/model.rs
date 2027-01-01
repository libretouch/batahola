//! Pure logic: BlueZ property maps and device state turned into Batahola
//! types, with no D-Bus connection anywhere in sight.
//!
//! Everything here operates on plain Rust values — `String`, `bool`,
//! `HashMap<String, OwnedVariant>` — so it is exercised directly in tests
//! without a system bus, a session bus, or a phone. [`crate::bluez`] and
//! [`crate::handler`] are the thin layer that feeds real BlueZ data through
//! this module.

use crate::recent::Recent;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use batahola_core::{
    ClockClass, MixMode, PlaybackStatus, SampleRate, SourceCapabilities, SourceId, StreamFormat,
    TrackMetadata,
    audio::{ChannelLayout, SampleFormat},
};
use batahola_ipc::{SourceDescriptor, StreamFormatWire};
use zbus::OwnedVariant;

/// `org.bluez.Device1`. Kept here rather than in `handler` because
/// [`affects_source_list`] is the one decision that needs to name it.
pub const DEVICE_INTERFACE: &str = "org.bluez.Device1";

/// The A2DP Source UUID. A *phone* advertising this is a Batahola source —
/// this speaker is the sink, so we only care about devices offering to send
/// us audio, not the (rarer) reverse.
pub const A2DP_SOURCE_UUID: &str = "0000110a-0000-1000-8000-00805f9b34fb";

/// A BlueZ property map as delivered by `GetManagedObjects`, `InterfacesAdded`,
/// or a `PropertiesChanged` delta.
pub type PropMap = HashMap<String, OwnedVariant>;

fn get_string(map: &PropMap, key: &str) -> Option<String> {
    let value = map.get(key)?.try_clone().ok()?;
    String::try_from(value).ok().filter(|s| !s.is_empty())
}

fn get_bool(map: &PropMap, key: &str) -> Option<bool> {
    let value = map.get(key)?.try_clone().ok()?;
    bool::try_from(value).ok()
}

fn get_u32(map: &PropMap, key: &str) -> Option<u32> {
    let value = map.get(key)?.try_clone().ok()?;
    u32::try_from(value).ok()
}

fn get_string_vec(map: &PropMap, key: &str) -> Option<Vec<String>> {
    let value = map.get(key)?.try_clone().ok()?;
    Vec::<String>::try_from(value).ok()
}

/// Use BlueZ's device name as the Batahola source id.
///
/// The address is a stable fallback for devices that do not publish a name.
/// Source ids are opaque strings on the Batahola D-Bus API, so the advertised
/// name does not need to be rewritten into a D-Bus name element.
#[must_use]
pub fn source_id_for_device(name: Option<&str>, address: &str) -> SourceId {
    SourceId::new(name.filter(|name| !name.is_empty()).unwrap_or(address))
}

/// AVRCP `Status` string to [`PlaybackStatus`].
///
/// An unrecognised string decodes as [`PlaybackStatus::Stopped`] — the same
/// conservative choice `PlaybackStatus` itself defaults to — rather than
/// leaving stale "playing" state visible to a control surface.
#[must_use]
pub fn status_from_avrcp(status: &str) -> PlaybackStatus {
    match status {
        "playing" => PlaybackStatus::Playing,
        "paused" => PlaybackStatus::Paused,
        // "stopped", "forward-seek", "reverse-seek", "error", and anything
        // this build has never heard of all collapse to the same safe state.
        _ => PlaybackStatus::Stopped,
    }
}

/// BlueZ `MediaPlayer1.Track` (`a{sv}`) to [`TrackMetadata`].
///
/// Never fails; an absent or wrongly typed field is simply omitted, matching
/// the leniency of [`batahola_ipc::metadata::decode`]. A `Duration` of zero —
/// BlueZ's way of saying "unknown length", which live radio-style AVRCP
/// sources sometimes report — is treated the same as an absent one: live.
#[must_use]
pub fn track_from_bluez(track: &PropMap) -> TrackMetadata {
    let duration = get_u32(track, "Duration")
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(u64::from(ms)));

    TrackMetadata {
        title: get_string(track, "Title"),
        artist: get_string(track, "Artist"),
        album: get_string(track, "Album"),
        genre: get_string(track, "Genre"),
        track_number: get_u32(track, "TrackNumber"),
        duration,
        ..TrackMetadata::default()
    }
}

/// What the phone calls the cover of `track`, if it has one.
#[must_use]
pub fn cover_from_bluez(track: &PropMap) -> Option<String> {
    get_string(track, "ImgHandle")
}

/// A BlueZ device's playable state, assembled from `org.bluez.Device1`
/// properties.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceState {
    pub address: String,
    pub alias: Option<String>,
    pub name: Option<String>,
    pub connected: bool,
    pub paired: bool,
    pub uuids: Vec<String>,
}

impl DeviceState {
    /// Build state from a full `Device1` property set, as delivered by
    /// `GetManagedObjects` or `InterfacesAdded`.
    #[must_use]
    pub fn from_properties(props: &PropMap) -> Self {
        let mut state = Self::default();
        state.apply(props);
        state
    }

    /// Merge a partial (or full) property set. A key that is absent leaves
    /// the existing value untouched, which is what a `PropertiesChanged`
    /// delta needs — it only carries what changed.
    pub fn apply(&mut self, props: &PropMap) {
        if let Some(address) = get_string(props, "Address") {
            self.address = address;
        }
        if let Some(alias) = get_string(props, "Alias") {
            self.alias = Some(alias);
        }
        if let Some(name) = get_string(props, "Name") {
            self.name = Some(name);
        }
        if let Some(connected) = get_bool(props, "Connected") {
            self.connected = connected;
        }
        if let Some(paired) = get_bool(props, "Paired") {
            self.paired = paired;
        }
        if let Some(uuids) = get_string_vec(props, "UUIDs") {
            self.uuids = uuids;
        }
    }

    #[must_use]
    pub fn source_id(&self) -> SourceId {
        source_id_for_device(self.name.as_deref(), &self.address)
    }

    /// Whether the device offers the A2DP Source role — i.e. it is a phone
    /// that can send us audio, not merely a sink we could send audio to.
    #[must_use]
    pub fn is_a2dp_source(&self) -> bool {
        self.uuids
            .iter()
            .any(|u| u.eq_ignore_ascii_case(A2DP_SOURCE_UUID))
    }

    /// Whether this device should currently be advertised as a Batahola
    /// source.
    #[must_use]
    pub fn is_playable(&self) -> bool {
        self.connected && self.is_a2dp_source()
    }

    #[must_use]
    pub fn display_name(&self) -> String {
        self.alias
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| self.address.clone())
    }

    /// The [`SourceDescriptor`] this device advertises.
    ///
    /// `player` is what takes its commands, if anything does. `BlueZ`
    /// makes one only for a device whose AVRCP record says so. That is as much
    /// as can be known: the feature bits of a player are the same for every
    /// app on Android, whether the app can skip or not.
    #[must_use]
    pub fn descriptor(
        &self,
        available: bool,
        player: PlayerKind,
        low_energy: bool,
    ) -> SourceDescriptor {
        let mut capabilities = SourceCapabilities::PLAY
            | SourceCapabilities::PAUSE
            | SourceCapabilities::OWN_VOLUME
            | SourceCapabilities::REMOTE_DRIVEN;
        capabilities.set(
            SourceCapabilities::NEXT | SourceCapabilities::PREVIOUS,
            player != PlayerKind::None,
        );
        capabilities.set(SourceCapabilities::SEEK, player == PlayerKind::Seekable);
        capabilities.set(SourceCapabilities::DISCONNECTED, !available);

        // What phones send: with LE Audio, music comes at 48 kHz.
        let rate = if low_energy { 48_000 } else { 44_100 };
        let format = StreamFormat {
            rate: SampleRate::new(rate).expect("both rates are within the supported range"),
            channels: ChannelLayout::Stereo,
            sample_format: SampleFormat::F32,
            // The single most important field on this descriptor: the
            // phone's crystal drifts against the DAC. Anything but
            // `RemoteClocked` produces audio that plays fine for minutes and
            // then glitches once the drift accumulates past the buffer.
            clock: ClockClass::RemoteClocked,
        };

        SourceDescriptor {
            id: self.source_id().to_string(),
            display_name: self.display_name(),
            capabilities: capabilities.bits(),
            format: StreamFormatWire::from(format),
            icon_name: "bluetooth".to_owned(),
            default_mix: MixMode::Exclusive.as_u8(),
        }
    }
}

/// The UUID of an LE Audio transport on which this end receives: `BlueZ` names
/// a transport after the local endpoint, here the published audio capability
/// of a sink.
const LE_AUDIO_SINK_UUID: &str = "00002bc9-0000-1000-8000-00805f9b34fb";

/// What can be done with the player of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerKind {
    /// There is none.
    None,
    /// It takes commands, but only tells where it is: AVRCP.
    Skips,
    /// It can also be told where to go: the media control service.
    Seekable,
}

/// One `org.bluez.MediaTransport1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TransportInfo {
    state: TransportState,
    /// LE Audio rather than A2DP.
    low_energy: bool,
}

/// `org.bluez.MediaTransport1`'s `State`.
///
/// A phone that is merely connected sits at `Idle`; the transport leaves it
/// when the phone starts sending. That edge — not the connection — is the
/// moment the speaker should be playing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TransportState {
    /// Connected but not streaming. Also what an unknown state maps to: a
    /// state we cannot read must not be mistaken for audio arriving.
    #[default]
    Idle,
    /// The phone has started the stream and BlueZ is waiting for this end to
    /// take the file descriptor.
    Pending,
    /// Audio is flowing.
    Active,
}

impl TransportState {
    #[must_use]
    pub fn from_bluez(value: &str) -> Self {
        match value {
            "active" => Self::Active,
            "pending" => Self::Pending,
            _ => Self::Idle,
        }
    }

    /// Whether the phone is sending, or trying to.
    ///
    /// `Pending` counts. On a speaker in standby it is the *only* state that
    /// ever appears: PipeWire acquires the transport when something drains
    /// the node, nothing drains it until the source is activated, and the
    /// source is not activated until this says the phone started. Waiting for
    /// `Active` here would wait forever.
    #[must_use]
    pub fn is_streaming(self) -> bool {
        matches!(self, Self::Pending | Self::Active)
    }
}

/// Tracks every BlueZ device and AVRCP player this plugin currently knows
/// about, keyed by D-Bus object path — the identity BlueZ itself uses, and
/// the only one guaranteed stable across `InterfacesAdded`/`Removed` and
/// `PropertiesChanged`.
#[derive(Debug, Clone, Default)]
pub struct DeviceRegistry {
    devices: HashMap<String, DeviceState>,
    /// AVRCP player object paths. BlueZ nests a device's player under the
    /// device's own path (`.../dev_AA_BB_.../player0`), which is what lets us
    /// associate one with the other without an extra property lookup.
    /// Each with its last known `Status`, if it has reported one.
    players: HashMap<String, Option<PlaybackStatus>>,
    /// Those of them whose position can be set.
    seekable: HashSet<String>,
    /// `MediaTransport1` objects, nested below their device just like
    /// AVRCP players. Their writable `Volume` property is Bluetooth absolute
    /// volume, or the volume control service with LE Audio.
    transports: HashMap<String, TransportInfo>,
    /// Devices that have used LE Audio since they connected. An A2DP transport
    /// stays for as long as the phone does; one of LE Audio only exists while
    /// there is something to hear, so its absence says nothing.
    low_energy: HashSet<String>,
    recent: Recent,
    /// How many devices to offer that are not connected.
    recent_shown: usize,
}

impl DeviceRegistry {
    #[must_use]
    pub fn new(recent: Recent, recent_shown: usize) -> Self {
        Self {
            recent,
            recent_shown,
            ..Self::default()
        }
    }

    /// Forget every object, for when BlueZ itself went away.
    pub fn clear(&mut self) {
        self.devices.clear();
        self.players.clear();
        self.seekable.clear();
        self.transports.clear();
        self.low_energy.clear();
    }

    /// Note that the device at `path` is in use now.
    pub fn touch(&mut self, path: &str) {
        if let Some(device) = self.devices.get(path) {
            self.recent.touch(&device.address);
        }
    }

    /// Whether audio can come from the device right now.
    #[must_use]
    pub fn is_available(&self, path: &str) -> bool {
        self.devices.get(path).is_some_and(|device| {
            device.is_playable() && self.transport_for_device(path).is_some()
                || device.connected && self.low_energy.contains(path)
        })
    }

    /// The devices to offer: every available one, then the most recently used
    /// of the paired ones that are not here. A source is identified by its
    /// name, so of two devices with the same name only the first counts.
    fn offered(&self) -> Vec<(&str, &DeviceState, bool)> {
        let mut known: Vec<_> = self
            .devices
            .iter()
            .map(|(path, state)| (path.as_str(), state, self.is_available(path)))
            .filter(|(_, state, available)| *available || (state.paired && state.is_a2dp_source()))
            .collect();
        known.sort_by_key(|(_, state, available)| {
            (!available, self.recent.rank(&state.address), &state.address)
        });
        let mut names = HashSet::new();
        known.retain(|(_, state, _)| names.insert(state.source_id()));
        let available = known.iter().filter(|(.., available)| *available).count();
        known.truncate(available + self.recent_shown);
        known
    }

    pub fn upsert_device(&mut self, path: impl Into<String>, state: DeviceState) {
        self.devices.insert(path.into(), state);
    }

    /// Merge a property delta into an already-known device. A device that is
    /// not yet known is created first — defensive against a `PropertiesChanged`
    /// racing ahead of our own bookkeeping.
    pub fn apply_device_properties(&mut self, path: &str, props: &PropMap) {
        let device = self.devices.entry(path.to_owned()).or_default();
        device.apply(props);
        if !device.connected {
            self.low_energy.remove(path);
        }
    }

    /// Removes the device and any player nested under its path.
    pub fn remove_device(&mut self, path: &str) {
        self.devices.remove(path);
        self.low_energy.remove(path);
        let prefix = format!("{path}/");
        self.players.retain(|p, _| !p.starts_with(&prefix));
        self.seekable.retain(|p| !p.starts_with(&prefix));
        self.transports.retain(|p, _| !p.starts_with(&prefix));
    }

    /// Record a player, without disturbing a `Status` already known for it.
    pub fn upsert_player(&mut self, path: impl Into<String>) {
        self.players.entry(path.into()).or_default();
    }

    pub fn remove_player(&mut self, path: &str) {
        self.players.remove(path);
        self.seekable.remove(path);
    }

    /// Note that the position of the player at `path` can be set.
    pub fn set_seekable(&mut self, path: &str) {
        self.seekable.insert(path.to_owned());
    }

    fn player_kind(&self, device_path: &str) -> PlayerKind {
        match self.player_for_device(device_path) {
            None => PlayerKind::None,
            Some(player) if self.seekable.contains(player) => PlayerKind::Seekable,
            Some(_) => PlayerKind::Skips,
        }
    }

    /// Record a transport, without disturbing a `State` already known for it —
    /// `InterfacesAdded` and the initial `GetManagedObjects` sweep can both
    /// land for the same path.
    pub fn upsert_transport(&mut self, path: impl Into<String>) {
        self.transports.entry(path.into()).or_default();
    }

    /// Record a transport's `State`, returning whether this is the edge on
    /// which the phone *started* streaming.
    ///
    /// Only the transition out of a non-streaming state is that moment.
    /// `Pending` to `Active` is the same stream continuing, and re-reporting a
    /// state the transport already had must not claim the audio path again,
    /// or a device the user has deliberately sent to standby would wake on
    /// the next property refresh.
    pub fn apply_transport_state(&mut self, path: &str, state: TransportState) -> bool {
        let transport = self.transports.entry(path.to_owned()).or_default();
        let previous = std::mem::replace(&mut transport.state, state);
        state.is_streaming() && !previous.is_streaming()
    }

    /// Record what kind of transport it is, returning whether its device has
    /// just turned out to use LE Audio.
    pub fn apply_transport_uuid(&mut self, path: &str, uuid: &str) -> bool {
        let low_energy = uuid.eq_ignore_ascii_case(LE_AUDIO_SINK_UUID);
        self.transports
            .entry(path.to_owned())
            .or_default()
            .low_energy = low_energy;
        // Its device need not be known yet, but the path tells.
        low_energy
            && path
                .rsplit_once('/')
                .is_some_and(|(device, _)| self.low_energy.insert(device.to_owned()))
    }

    /// Whether the transport at `path` is one of LE Audio.
    #[must_use]
    pub fn is_low_energy(&self, path: &str) -> bool {
        self.transports
            .get(path)
            .is_some_and(|transport| transport.low_energy)
    }

    /// Whether to listen to the player at `path`. A phone with LE Audio may
    /// have two that say the same: that of AVRCP, and the media control
    /// service that comes with LE Audio.
    #[must_use]
    pub fn is_player_used(&self, path: &str) -> bool {
        let Some((device, _)) = self.device_for_player(path) else {
            return false;
        };
        let prefix = format!("{device}/");
        let wanted = self.low_energy.contains(device);
        is_media_control(path) == wanted
            || !self
                .players
                .keys()
                .any(|other| other.starts_with(&prefix) && is_media_control(other) == wanted)
    }

    /// Record a player's `Status`, returning whether the phone has started to
    /// play again into a stream that was still open.
    ///
    /// A phone keeps its stream for a few seconds after a pause. Pressing play
    /// in that time leaves the transport as it is, so
    /// [`Self::apply_transport_state`] has nothing to notice. A player whose
    /// status was not known before has not been seen to start.
    pub fn apply_player_status(&mut self, path: &str, status: PlaybackStatus) -> bool {
        let previous = self.players.insert(path.to_owned(), Some(status)).flatten();
        status == PlaybackStatus::Playing
            && previous.is_some_and(|previous| previous != PlaybackStatus::Playing)
            && self
                .device_for_player(path)
                .is_some_and(|(device, _)| self.is_streaming(device))
    }

    /// Take in every object BlueZ has, in whatever order it lists them.
    pub fn load(&mut self, objects: &zbus::fdo::ManagedObjects) {
        for (path, interfaces) in objects {
            for (interface, props) in interfaces {
                match interface.as_str() {
                    DEVICE_INTERFACE => {
                        self.upsert_device(path.to_string(), DeviceState::from_properties(props));
                    }
                    "org.bluez.MediaPlayer1" => {
                        self.upsert_player(path.to_string());
                        if let Some(status) = get_string(props, "Status") {
                            self.apply_player_status(path, status_from_avrcp(&status));
                        }
                    }
                    "org.bluez.MediaTransport1" => {
                        self.upsert_transport(path.to_string());
                        if let Some(uuid) = get_string(props, "UUID") {
                            self.apply_transport_uuid(path, &uuid);
                        }
                        if let Some(state) = get_string(props, "State") {
                            self.apply_transport_state(path, TransportState::from_bluez(&state));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Whether the phone at `device_path` is sending audio.
    #[must_use]
    pub fn is_streaming(&self, device_path: &str) -> bool {
        let prefix = format!("{device_path}/");
        self.transports
            .iter()
            .any(|(path, transport)| path.starts_with(&prefix) && transport.state.is_streaming())
    }

    pub fn remove_transport(&mut self, path: &str) {
        self.transports.remove(path);
    }

    #[must_use]
    pub fn device(&self, path: &str) -> Option<&DeviceState> {
        self.devices.get(path)
    }

    #[must_use]
    pub fn device_paths(&self) -> Vec<String> {
        self.devices.keys().cloned().collect()
    }

    #[must_use]
    pub fn player_paths(&self) -> Vec<String> {
        self.players.keys().cloned().collect()
    }

    #[must_use]
    pub fn transport_paths(&self) -> Vec<String> {
        self.transports.keys().cloned().collect()
    }

    /// The player nested under `device_path`, if its `MediaPlayer1` has
    /// appeared yet. `None` is a normal, temporary state: a device can be
    /// `Connected` before AVRCP finishes negotiating.
    #[must_use]
    pub fn player_for_device(&self, device_path: &str) -> Option<&str> {
        let prefix = format!("{device_path}/");
        self.players
            .keys()
            .filter(|path| path.starts_with(&prefix))
            .max_by_key(|path| self.is_player_used(path))
            .map(String::as_str)
    }

    /// The device that owns `player_path`, found by path nesting rather than
    /// arrival order — so it does not matter whether `Device1` or
    /// `MediaPlayer1` showed up first.
    #[must_use]
    pub fn device_for_player(&self, player_path: &str) -> Option<(&str, &DeviceState)> {
        self.devices
            .iter()
            .find(|(path, _)| player_path.starts_with(&format!("{path}/")))
            .map(|(path, state)| (path.as_str(), state))
    }

    #[must_use]
    pub fn transport_for_device(&self, device_path: &str) -> Option<&str> {
        let prefix = format!("{device_path}/");
        self.transports
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            // A phone can have one of each kind.
            .max_by_key(|(_, transport)| (transport.state.is_streaming(), transport.low_energy))
            .map(|(path, _)| path.as_str())
    }

    #[must_use]
    pub fn device_for_transport(&self, transport_path: &str) -> Option<(&str, &DeviceState)> {
        self.devices
            .iter()
            .find(|(path, _)| transport_path.starts_with(&format!("{path}/")))
            .map(|(path, state)| (path.as_str(), state))
    }

    /// The device path advertising `source_id`, if any.
    #[must_use]
    pub fn device_path_for_source(&self, source_id: &SourceId) -> Option<&str> {
        self.offered()
            .into_iter()
            .map(|(path, state, _)| (path, state))
            // One that is not offered at the moment is still known.
            .chain(
                self.devices
                    .iter()
                    .map(|(path, state)| (path.as_str(), state)),
            )
            .find(|(_, state)| state.source_id() == *source_id)
            .map(|(path, _)| path)
    }

    /// Object paths of every currently playable device — connected and
    /// offering A2DP Source or LE Audio.
    #[must_use]
    pub fn playable_paths(&self) -> HashSet<String> {
        self.devices
            .keys()
            .filter(|path| self.is_available(path))
            .cloned()
            .collect()
    }

    /// The full source list to hand `DaemonPush::update_sources`.
    #[must_use]
    pub fn sources(&self) -> Vec<SourceDescriptor> {
        self.offered()
            .into_iter()
            .map(|(path, state, available)| {
                state.descriptor(
                    available,
                    self.player_kind(path),
                    self.low_energy.contains(path),
                )
            })
            .collect()
    }

    /// The list without the devices that are not here, and without `except`.
    #[must_use]
    pub fn sources_held(&self, except: Option<&str>) -> Vec<SourceDescriptor> {
        self.offered()
            .into_iter()
            .filter(|(path, _, available)| *available && Some(*path) != except)
            .map(|(path, state, _)| {
                state.descriptor(true, self.player_kind(path), self.low_energy.contains(path))
            })
            .collect()
    }
}

/// Whether the player at `path` is the media control service of LE Audio.
/// `BlueZ` names players after the profile: `mcp_gmcs/player0`, `avrcp/player0`.
pub fn is_media_control(path: &str) -> bool {
    path.rsplit('/')
        .nth(1)
        .is_some_and(|profile| profile.starts_with("mcp"))
}

/// Whether a `PropertiesChanged` delta can have changed the advertised
/// source list, and so warrants a full reconcile.
///
/// Reconciling pushes every descriptor to the daemon, which broadcasts
/// `SourcesChanged` to every control surface. Doing that after *any* property
/// delta means a volume change — which arrives here as a transport property,
/// several times a second while a volume key is held — re-advertises the
/// whole source list and wakes every client, for nothing.
///
/// Only `Device1` matters. Playability is `Connected` plus the A2DP Source
/// UUID, the descriptor is built from the name and alias, and a transport
/// appearing or disappearing arrives as an interface add/remove rather than a
/// property change — so player and transport deltas can never move the list.
#[must_use]
pub fn affects_source_list(interface: &str, changed: &PropMap) -> bool {
    const RELEVANT: &[&str] = &["Connected", "Paired", "UUIDs", "Name", "Alias", "Address"];
    if interface != DEVICE_INTERFACE {
        return false;
    }
    changed.keys().any(|key| RELEVANT.contains(&key.as_str()))
}

/// Which device paths became playable, and which stopped being playable,
/// between `previous` and the registry's current state.
///
/// This is the diff that drives whether a fresh `announce_node_match` /
/// `request_activation` is due (newly playable) versus nothing further to do
/// (already accounted for) — computed without touching a bus, so the
/// bookkeeping can be tested on its own.
#[must_use]
pub fn diff_playable(
    previous: &HashSet<String>,
    registry: &DeviceRegistry,
) -> (Vec<String>, Vec<String>) {
    let now = registry.playable_paths();
    let newly = now.difference(previous).cloned().collect();
    let gone = previous.difference(&now).cloned().collect();
    (newly, gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(v: impl Into<zbus::Variant<'static>>) -> OwnedVariant {
        OwnedVariant::try_from(v.into()).unwrap()
    }

    fn device_props() -> PropMap {
        let mut map = PropMap::new();
        map.insert("Address".into(), value("AA:BB:CC:DD:EE:FF"));
        map.insert("Alias".into(), value("Bernhard's Phone"));
        map.insert("Connected".into(), value(true));
        map.insert(
            "UUIDs".into(),
            value(vec![
                A2DP_SOURCE_UUID.to_owned(),
                "0000110b-0000-1000-8000-00805f9b34fb".to_owned(),
            ]),
        );
        map
    }

    // --- BlueZ name -> source id ---

    #[test]
    fn device_name_becomes_source_id() {
        assert_eq!(
            source_id_for_device(Some("bs24"), "AA:BB:CC:DD:EE:FF").as_str(),
            "bs24"
        );
    }

    #[test]
    fn missing_or_empty_name_falls_back_to_address() {
        let address = "AA:BB:CC:DD:EE:FF";
        assert_eq!(source_id_for_device(None, address).as_str(), address);
        assert_eq!(source_id_for_device(Some(""), address).as_str(), address);
    }

    // --- BlueZ Track a{sv} -> TrackMetadata ---

    #[test]
    fn full_track_is_decoded() {
        let mut track = PropMap::new();
        track.insert("Title".into(), value("Suzanne"));
        track.insert("Artist".into(), value("Leonard Cohen"));
        track.insert("Album".into(), value("Songs of Leonard Cohen"));
        track.insert("Genre".into(), value("Folk"));
        track.insert("TrackNumber".into(), value(1u32));
        track.insert("Duration".into(), value(218_500u32));

        let meta = track_from_bluez(&track);
        assert_eq!(meta.title.as_deref(), Some("Suzanne"));
        assert_eq!(meta.artist.as_deref(), Some("Leonard Cohen"));
        assert_eq!(meta.album.as_deref(), Some("Songs of Leonard Cohen"));
        assert_eq!(meta.genre.as_deref(), Some("Folk"));
        assert_eq!(meta.track_number, Some(1));
        assert_eq!(meta.duration, Some(Duration::from_millis(218_500)));
    }

    #[test]
    fn empty_track_map_decodes_to_default_metadata() {
        assert_eq!(track_from_bluez(&PropMap::new()), TrackMetadata::default());
    }

    #[test]
    fn duration_in_milliseconds_becomes_a_std_duration() {
        let mut track = PropMap::new();
        track.insert("Duration".into(), value(60_000u32));
        assert_eq!(
            track_from_bluez(&track).duration,
            Some(Duration::from_mins(1))
        );
    }

    #[test]
    fn zero_duration_is_treated_as_live() {
        // BlueZ reports 0 when the player does not know the track length —
        // an AVRCP analogue of an unbounded radio stream.
        let mut track = PropMap::new();
        track.insert("Duration".into(), value(0u32));
        let meta = track_from_bluez(&track);
        assert_eq!(meta.duration, None);
        assert!(meta.is_live());
    }

    #[test]
    fn wrongly_typed_field_is_ignored_not_fatal() {
        let mut track = PropMap::new();
        track.insert("Title".into(), value(42u32));
        track.insert("Artist".into(), value("Leonard Cohen"));

        let meta = track_from_bluez(&track);
        assert_eq!(
            meta.title, None,
            "a mistyped title must not kill the rest of the message"
        );
        assert_eq!(meta.artist.as_deref(), Some("Leonard Cohen"));
    }

    // --- AVRCP status -> PlaybackStatus ---

    #[test]
    fn avrcp_status_strings_map_to_playback_status() {
        assert_eq!(status_from_avrcp("playing"), PlaybackStatus::Playing);
        assert_eq!(status_from_avrcp("paused"), PlaybackStatus::Paused);
        assert_eq!(status_from_avrcp("stopped"), PlaybackStatus::Stopped);
    }

    #[test]
    fn unknown_avrcp_status_fails_safe_to_stopped() {
        assert_eq!(status_from_avrcp("levitating"), PlaybackStatus::Stopped);
    }

    // --- device state -> descriptor ---

    #[test]
    fn playable_device_descriptor_has_the_expected_capability_bits() {
        let state = DeviceState::from_properties(&device_props());
        assert!(state.is_playable());

        let descriptor = state.descriptor(true, PlayerKind::Skips, false);
        let caps = descriptor.capabilities();
        assert!(caps.contains(SourceCapabilities::PLAY));
        assert!(caps.contains(SourceCapabilities::PAUSE));
        assert!(caps.contains(SourceCapabilities::NEXT));
        assert!(caps.contains(SourceCapabilities::PREVIOUS));
        assert!(caps.is_remote_driven());
        assert!(caps.owns_volume());
        assert_eq!(descriptor.default_mix(), MixMode::Exclusive);
        assert_eq!(descriptor.display_name, "Bernhard's Phone");
    }

    #[test]
    fn descriptor_declares_remote_clocked() {
        // This is the field the whole plugin exists to get right: a phone's
        // crystal drifts against the DAC. Declaring anything other than
        // `RemoteClocked` here produces audio that plays correctly for
        // minutes and then glitches once the drift accumulates — see
        // `ClockClass::RemoteClocked`'s own docs.
        let state = DeviceState::from_properties(&device_props());
        let format =
            StreamFormat::try_from(state.descriptor(true, PlayerKind::Skips, false).format)
                .unwrap();
        assert_eq!(format.clock, ClockClass::RemoteClocked);
    }

    #[test]
    fn a_sink_only_device_is_not_playable() {
        let mut props = device_props();
        props.insert(
            "UUIDs".into(),
            value(vec!["0000110b-0000-1000-8000-00805f9b34fb".to_owned()]),
        );
        let state = DeviceState::from_properties(&props);
        assert!(
            !state.is_playable(),
            "A2DP Sink UUID alone must not make this device a source"
        );
    }

    #[test]
    fn a_disconnected_a2dp_source_is_not_playable() {
        let mut props = device_props();
        props.insert("Connected".into(), value(false));
        let state = DeviceState::from_properties(&props);
        assert!(!state.is_playable());
    }

    #[test]
    fn display_name_falls_back_through_alias_name_address() {
        let mut props = device_props();
        props.remove("Alias");
        let mut state = DeviceState::from_properties(&props);
        assert_eq!(state.display_name(), "AA:BB:CC:DD:EE:FF");

        state.name = Some("Phone".into());
        assert_eq!(state.display_name(), "Phone");

        state.alias = Some("Kitchen Phone".into());
        assert_eq!(state.display_name(), "Kitchen Phone");
    }

    #[test]
    fn a_partial_properties_changed_delta_does_not_clobber_the_rest() {
        let mut state = DeviceState::from_properties(&device_props());
        let mut delta = PropMap::new();
        delta.insert("Connected".into(), value(false));
        state.apply(&delta);

        assert!(!state.connected);
        assert_eq!(
            state.address, "AA:BB:CC:DD:EE:FF",
            "an unrelated field must survive a partial update"
        );
        assert_eq!(state.alias.as_deref(), Some("Bernhard's Phone"));
    }

    // --- connected/disconnected set diff ---

    #[test]
    fn newly_connected_device_appears_in_the_playable_diff() {
        let mut registry = DeviceRegistry::default();
        let previous = registry.playable_paths();
        let device_path = "/org/bluez/hci0/dev_AA";
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));
        registry.upsert_transport(format!("{device_path}/fd0"));

        let (newly, gone) = diff_playable(&previous, &registry);
        assert_eq!(newly, vec!["/org/bluez/hci0/dev_AA".to_owned()]);
        assert!(gone.is_empty());
    }

    #[test]
    fn disconnecting_moves_a_device_from_newly_to_gone() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));
        registry.upsert_transport(format!("{device_path}/fd0"));
        let previous = registry.playable_paths();

        registry.apply_device_properties("/org/bluez/hci0/dev_AA", &{
            let mut delta = PropMap::new();
            delta.insert("Connected".into(), value(false));
            delta
        });

        let (newly, gone) = diff_playable(&previous, &registry);
        assert!(newly.is_empty());
        assert_eq!(gone, vec!["/org/bluez/hci0/dev_AA".to_owned()]);
    }

    #[test]
    fn removing_a_device_drops_its_nested_player() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));
        registry.upsert_player(format!("{device_path}/player0"));
        registry.upsert_transport(format!("{device_path}/fd0"));

        registry.remove_device(device_path);

        assert!(registry.device(device_path).is_none());
        assert!(registry.player_paths().is_empty());
        assert!(registry.transport_paths().is_empty());
    }

    // --- what warrants re-advertising the source list ---

    fn delta(pairs: &[(&str, OwnedVariant)]) -> PropMap {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.try_clone().unwrap()))
            .collect()
    }

    #[test]
    fn a_transport_volume_change_does_not_touch_the_source_list() {
        // The reason this function exists. A held volume key produces these
        // several times a second; reconciling on each one re-advertises every
        // source and broadcasts SourcesChanged to every client, for nothing.
        assert!(!affects_source_list(
            "org.bluez.MediaTransport1",
            &delta(&[("Volume", value(64_u16))])
        ));
    }

    #[test]
    fn a_transport_state_change_does_not_touch_the_source_list() {
        // It claims the audio path, which is a separate concern from what is
        // advertised; playability already required the transport to exist.
        assert!(!affects_source_list(
            "org.bluez.MediaTransport1",
            &delta(&[("State", value("active"))])
        ));
    }

    #[test]
    fn avrcp_status_does_not_touch_the_source_list() {
        assert!(!affects_source_list(
            "org.bluez.MediaPlayer1",
            &delta(&[("Status", value("playing"))])
        ));
    }

    #[test]
    fn connecting_or_disconnecting_does_touch_the_source_list() {
        assert!(affects_source_list(
            DEVICE_INTERFACE,
            &delta(&[("Connected", value(true))])
        ));
    }

    #[test]
    fn gaining_the_a2dp_uuid_touches_the_source_list() {
        // UUIDs arrive after connection on some phones, and until they do the
        // device is not playable.
        assert!(affects_source_list(
            DEVICE_INTERFACE,
            &delta(&[("UUIDs", value(vec![A2DP_SOURCE_UUID.to_owned()]))])
        ));
    }

    #[test]
    fn a_renamed_device_touches_the_source_list() {
        // The name is the source id and the alias is the display name, so
        // either changing means the advertised descriptor is stale.
        assert!(affects_source_list(
            DEVICE_INTERFACE,
            &delta(&[("Alias", value("New Name"))])
        ));
    }

    #[test]
    fn an_unrelated_device_property_does_not_touch_the_source_list() {
        // RSSI and friends change constantly while scanning.
        assert!(!affects_source_list(
            DEVICE_INTERFACE,
            &delta(&[("RSSI", value(-60_i16))])
        ));
    }

    // --- transport state: the phone starting to stream ---

    #[test]
    fn a_transport_leaving_idle_is_the_edge_that_claims_the_path() {
        let mut registry = DeviceRegistry::default();
        let transport_path = "/org/bluez/hci0/dev_AA/fd0";
        registry.upsert_transport(transport_path);

        assert!(
            !registry.apply_transport_state(transport_path, TransportState::Idle),
            "a connected but silent phone has not started anything"
        );
        assert!(registry.apply_transport_state(transport_path, TransportState::Active));
    }

    #[test]
    fn pending_alone_claims_the_path() {
        // What a speaker in standby actually observes: BlueZ reports the phone
        // has started, but nothing acquires the transport until the source is
        // activated, so `Active` never arrives on its own.
        let mut registry = DeviceRegistry::default();
        let transport_path = "/org/bluez/hci0/dev_AA/fd0";
        registry.upsert_transport(transport_path);

        assert!(registry.apply_transport_state(transport_path, TransportState::Pending));
    }

    #[test]
    fn pending_becoming_active_is_the_same_stream_continuing() {
        let mut registry = DeviceRegistry::default();
        let transport_path = "/org/bluez/hci0/dev_AA/fd0";
        registry.apply_transport_state(transport_path, TransportState::Pending);

        assert!(!registry.apply_transport_state(transport_path, TransportState::Active));
    }

    #[test]
    fn a_transport_already_active_does_not_claim_the_path_again() {
        // Otherwise a property refresh would drag a device the user just sent
        // to standby straight back out of it.
        let mut registry = DeviceRegistry::default();
        let transport_path = "/org/bluez/hci0/dev_AA/fd0";
        registry.apply_transport_state(transport_path, TransportState::Active);

        assert!(!registry.apply_transport_state(transport_path, TransportState::Active));
    }

    #[test]
    fn a_transport_returning_to_active_after_a_pause_claims_the_path_again() {
        let mut registry = DeviceRegistry::default();
        let transport_path = "/org/bluez/hci0/dev_AA/fd0";
        registry.apply_transport_state(transport_path, TransportState::Active);
        registry.apply_transport_state(transport_path, TransportState::Idle);

        assert!(registry.apply_transport_state(transport_path, TransportState::Active));
    }

    #[test]
    fn playing_again_counts_only_while_the_stream_is_still_open() {
        use PlaybackStatus::{Paused, Playing};
        let mut registry = DeviceRegistry::default();
        let (device, player, transport) = ("/a/dev_AA", "/a/dev_AA/player0", "/a/dev_AA/fd0");
        registry.upsert_device(device, DeviceState::from_properties(&device_props()));
        registry.upsert_player(player);
        registry.apply_transport_state(transport, TransportState::Active);

        assert!(
            !registry.apply_player_status(player, Playing),
            "not seen to start"
        );
        assert!(!registry.apply_player_status(player, Paused));
        assert!(registry.apply_player_status(player, Playing));
        assert!(!registry.apply_player_status(player, Playing), "no news");

        // A closed stream is opened again, and that is noticed by itself.
        assert!(!registry.apply_player_status(player, Paused));
        registry.apply_transport_state(transport, TransportState::Idle);
        assert!(!registry.apply_player_status(player, Playing));
    }

    #[test]
    fn upserting_a_known_transport_keeps_the_state_it_already_had() {
        // `InterfacesAdded` and the startup sweep can both deliver the same
        // path; the second must not look like a fresh idle transport.
        let mut registry = DeviceRegistry::default();
        let transport_path = "/org/bluez/hci0/dev_AA/fd0";
        registry.apply_transport_state(transport_path, TransportState::Active);

        registry.upsert_transport(transport_path);

        assert!(!registry.apply_transport_state(transport_path, TransportState::Active));
    }

    #[test]
    fn an_unrecognised_transport_state_counts_as_not_streaming() {
        assert_eq!(TransportState::from_bluez("active"), TransportState::Active);
        assert_eq!(
            TransportState::from_bluez("pending"),
            TransportState::Pending
        );
        assert_eq!(TransportState::from_bluez("idle"), TransportState::Idle);
        assert_eq!(TransportState::from_bluez("wat"), TransportState::Idle);
    }

    #[test]
    fn transport_is_associated_with_its_device_in_either_direction() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        let transport_path = format!("{device_path}/fd0");
        registry.upsert_transport(transport_path.clone());
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));

        assert_eq!(
            registry.transport_for_device(device_path),
            Some(transport_path.as_str())
        );
        let (found_path, _) = registry.device_for_transport(&transport_path).unwrap();
        assert_eq!(found_path, device_path);
    }

    #[test]
    fn player_arriving_before_the_device_is_still_associated() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        // AVRCP negotiation can outrun our own bookkeeping of the device.
        registry.upsert_player(format!("{device_path}/player0"));
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));

        assert_eq!(
            registry.player_for_device(device_path),
            Some(format!("{device_path}/player0").as_str())
        );
        let (found_path, _) = registry
            .device_for_player(&format!("{device_path}/player0"))
            .unwrap();
        assert_eq!(found_path, device_path);
    }

    #[test]
    fn player_arriving_after_the_device_is_also_associated() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));
        registry.upsert_player(format!("{device_path}/player0"));

        assert_eq!(
            registry.player_for_device(device_path),
            Some(format!("{device_path}/player0").as_str())
        );
    }

    #[test]
    fn source_lookup_by_id_finds_the_owning_device_path() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        let state = DeviceState::from_properties(&device_props());
        let source_id = state.source_id();
        registry.upsert_device(device_path, state);

        assert_eq!(
            registry.device_path_for_source(&source_id),
            Some(device_path)
        );
        assert_eq!(
            registry.device_path_for_source(&SourceId::new("bt_does_not_exist")),
            None
        );
    }

    #[test]
    fn sources_only_lists_playable_devices() {
        let mut registry = DeviceRegistry::default();
        let playable_path = "/dev/playable";
        registry.upsert_device(playable_path, DeviceState::from_properties(&device_props()));
        registry.upsert_transport(format!("{playable_path}/fd0"));

        let mut unplayable_props = device_props();
        unplayable_props.insert("Connected".into(), value(false));
        registry.upsert_device(
            "/dev/unplayable",
            DeviceState::from_properties(&unplayable_props),
        );

        assert_eq!(registry.sources().len(), 1);
    }

    #[test]
    fn connected_device_waits_for_an_a2dp_transport() {
        let mut registry = DeviceRegistry::default();
        let device_path = "/org/bluez/hci0/dev_AA";
        registry.upsert_device(device_path, DeviceState::from_properties(&device_props()));

        assert!(registry.sources().is_empty());
        assert!(registry.playable_paths().is_empty());

        registry.upsert_transport(format!("{device_path}/fd0"));
        assert_eq!(registry.sources().len(), 1);
        assert_eq!(
            registry.playable_paths(),
            HashSet::from([device_path.to_owned()])
        );
    }

    fn paired(name: &str, address: &str) -> DeviceState {
        DeviceState {
            address: address.into(),
            name: Some(name.into()),
            paired: true,
            uuids: vec![A2DP_SOURCE_UUID.into()],
            ..DeviceState::default()
        }
    }

    #[test]
    fn a_phone_with_le_audio_stays_while_nothing_plays() {
        let mut registry = DeviceRegistry::new(Recent::default(), 0);
        registry.upsert_device("/a", paired("a", "a"));
        registry.apply_device_properties("/a", &delta(&[("Connected", value(true))]));
        assert!(!registry.is_available("/a"));

        registry.upsert_transport("/a/fd0");
        assert!(registry.apply_transport_uuid("/a/fd0", LE_AUDIO_SINK_UUID));
        assert!(!registry.apply_transport_uuid("/a/fd0", LE_AUDIO_SINK_UUID));
        assert!(registry.apply_transport_state("/a/fd0", TransportState::Pending));
        assert!(registry.is_low_energy("/a/fd0"));
        registry.remove_transport("/a/fd0");
        assert!(registry.is_available("/a"));

        registry.apply_device_properties("/a", &delta(&[("Connected", value(false))]));
        assert!(!registry.is_available("/a"));
    }

    #[test]
    fn a_phone_with_le_audio_need_not_know_a2dp() {
        let mut registry = DeviceRegistry::new(Recent::default(), 0);
        let mut phone = paired("a", "a");
        phone.uuids.clear();
        phone.connected = true;
        registry.upsert_device("/a", phone);
        registry.apply_transport_uuid("/a/fd0", A2DP_SOURCE_UUID);
        assert!(registry.sources().is_empty());
        registry.apply_transport_uuid("/a/fd1", LE_AUDIO_SINK_UUID);
        let sources = registry.sources();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].format.rate, 48_000);
    }

    #[test]
    fn the_transport_in_use_is_preferred() {
        let mut registry = DeviceRegistry::default();
        registry.upsert_transport("/a/fd0");
        registry.apply_transport_uuid("/a/fd1", LE_AUDIO_SINK_UUID);
        assert_eq!(registry.transport_for_device("/a"), Some("/a/fd1"));
        registry.apply_transport_state("/a/fd0", TransportState::Active);
        assert_eq!(registry.transport_for_device("/a"), Some("/a/fd0"));
        assert!(registry.is_streaming("/a"));
    }

    #[test]
    fn the_player_belongs_to_the_kind_of_audio() {
        let (avrcp, mcp) = ("/a/avrcp/player0", "/a/mcp_gmcs/player1");
        let mut registry = DeviceRegistry::default();
        registry.upsert_device("/a", paired("a", "a"));
        registry.apply_device_properties("/a", &delta(&[("Connected", value(true))]));
        registry.upsert_player(mcp);
        // Better than none.
        assert!(registry.is_player_used(mcp));
        registry.upsert_player(avrcp);
        assert_eq!(registry.player_for_device("/a"), Some(avrcp));
        assert!(!registry.is_player_used(mcp));

        registry.set_seekable(mcp);
        assert_eq!(registry.player_kind("/a"), PlayerKind::Skips);
        registry.apply_transport_uuid("/a/fd0", LE_AUDIO_SINK_UUID);
        assert_eq!(registry.player_kind("/a"), PlayerKind::Seekable);
        let phone = registry.sources().remove(0);
        assert!(phone.capabilities().contains(SourceCapabilities::SEEK));
        assert_eq!(registry.player_for_device("/a"), Some(mcp));
        assert!(!registry.is_player_used(avrcp));
    }

    #[test]
    fn only_a_device_with_a_player_can_skip() {
        let skip = SourceCapabilities::NEXT | SourceCapabilities::PREVIOUS;
        let mut registry = DeviceRegistry::new(Recent::default(), 0);
        registry.upsert_device("/a", paired("a", "a"));
        registry.apply_device_properties("/a", &delta(&[("Connected", value(true))]));
        registry.upsert_transport("/a/fd0");
        assert!(!registry.sources()[0].capabilities().intersects(skip));

        registry.upsert_player("/a/player0");
        assert!(registry.sources()[0].capabilities().contains(skip));
        assert!(registry.sources_held(None)[0].capabilities().contains(skip));

        registry.remove_player("/a/player0");
        assert!(!registry.sources()[0].capabilities().intersects(skip));
    }

    #[test]
    fn the_latest_absent_devices_are_offered_after_the_connected_one() {
        let mut registry = DeviceRegistry::new(Recent::default(), 2);
        for name in ["a", "b", "c", "d"] {
            registry.upsert_device(format!("/{name}"), paired(name, name));
        }
        for path in ["/a", "/d", "/c", "/b"] {
            registry.touch(path);
        }
        registry.apply_device_properties("/a", &delta(&[("Connected", value(true))]));
        registry.upsert_transport("/a/fd0");

        let offered: Vec<_> = registry
            .sources()
            .into_iter()
            .map(|source| {
                let gone = source
                    .capabilities()
                    .contains(SourceCapabilities::DISCONNECTED);
                (source.id, gone)
            })
            .collect();
        assert_eq!(
            offered,
            [("a".into(), false), ("b".into(), true), ("c".into(), true)]
        );
        assert_eq!(registry.sources_held(None).len(), 1);
        assert!(registry.sources_held(Some("/a")).is_empty());
    }

    #[test]
    fn a_device_merely_seen_nearby_is_not_offered() {
        let mut registry = DeviceRegistry::new(Recent::default(), 3);
        let mut stranger = paired("stranger", "x");
        stranger.paired = false;
        registry.upsert_device("/x", stranger);
        assert!(registry.sources().is_empty());
    }

    #[test]
    fn of_two_devices_with_one_name_the_connected_one_is_meant() {
        let mut registry = DeviceRegistry::new(Recent::default(), 3);
        registry.upsert_device("/old", paired("phone", "1"));
        registry.upsert_device("/new", paired("phone", "2"));
        registry.apply_device_properties("/new", &delta(&[("Connected", value(true))]));
        registry.upsert_transport("/new/fd0");
        assert_eq!(registry.sources().len(), 1);
        assert_eq!(
            registry.device_path_for_source(&SourceId::new("phone")),
            Some("/new")
        );
    }
}
