//! [`SourceHandler`] implementation and the BlueZ watch task.
//!
//! This is the thin, unavoidably-untestable layer over [`crate::model`]: it
//! turns real `org.freedesktop.DBus.ObjectManager` and
//! `org.freedesktop.DBus.Properties` traffic into the pure types `model`
//! already knows how to fold into a [`DeviceRegistry`], and turns registry
//! changes into calls on [`DaemonPush`] and [`MediaPlayer1Proxy`]. Nothing
//! here has its own logic worth unit-testing in isolation; the decisions
//! (capability bits, clock class, status mapping, the playable-set diff) all
//! live in `model` where they can be exercised without a bus.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use batahola_core::{
    ActivationCause, Error as CoreError, PlaybackStatus, Result as CoreResult, SourceId,
    TrackMetadata, Volume,
};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::{PluginContext, SourceHandler};
use futures_util::StreamExt;
use tokio::sync::{Mutex, mpsc, watch as watch_channel};
use zbus::{Connection, proxy::CacheProperties};

use crate::{
    bluez::{Device1Proxy, MediaPlayer1Proxy, MediaTransport1Proxy},
    covers::Covers,
    model::{
        DEVICE_INTERFACE, DeviceRegistry, DeviceState, PropMap, TransportState,
        affects_source_list, cover_from_bluez, diff_playable, is_media_control, status_from_avrcp,
        track_from_bluez,
    },
    push::DaemonPush,
    recent::Recent,
    settings::Settings,
};

const PLAYER_INTERFACE: &str = "org.bluez.MediaPlayer1";
const TRANSPORT_INTERFACE: &str = "org.bluez.MediaTransport1";
const BLUEZ_SERVICE: &str = "org.bluez";
/// `ActivateSource` reports the source as playing when `activate` returns; what
/// this plugin says about connecting has to come after that.
const ACTIVATION_SETTLES: Duration = Duration::from_millis(300);
/// BlueZ gives up after a few seconds on a device out of range, but takes
/// longer if the device answers and then stalls.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
/// How long after connecting the phone's audio, and then its player, may take.
const PROFILE_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a phone may take to say that it has moved.
const SEEK_TIMEOUT: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const ABSOLUTE_VOLUME_MAX: u16 = 127;
/// The same for the volume control service that comes with LE Audio.
const LE_VOLUME_MAX: u16 = 255;

fn unsupported(source: &SourceId, capability: &'static str) -> CoreError {
    CoreError::Unsupported {
        source_id: source.clone(),
        capability,
    }
}

/// How long after a failed attempt a phone may still be given the volume.
const VOLUME_OWED: Duration = Duration::from_secs(10);

/// A volume the phone could not be given yet.
///
/// The audio is there before the remote control connection that carries the
/// volume. By the time that is up, the phone announces its own volume, which
/// would become the speaker's. Its announcement is the moment to give it the
/// volume it should have had.
#[derive(Debug)]
struct OwedVolume {
    transport: String,
    volume: u16,
    since: Instant,
}

impl OwedVolume {
    /// What to answer to `reported` on `transport`, if this is still owed.
    ///
    /// `BlueZ` reports the volume it was given even if the phone never got it,
    /// so the same value says nothing about the phone.
    fn answer(
        owed: &mut Option<Self>,
        transport: &str,
        reported: u16,
        now: Instant,
    ) -> Option<u16> {
        owed.take_if(|owed| now.duration_since(owed.since) >= VOLUME_OWED);
        owed.take_if(|owed| owed.transport == transport && owed.volume != reported)
            .map(|owed| owed.volume)
    }
}

/// Which newly announced devices ask for the audio path.
#[derive(Debug, Clone, Copy)]
enum Claim {
    /// Any: it has just connected.
    Connected,
    /// Only one that is already streaming.
    Streaming,
}

/// Watches BlueZ, keeps a [`DeviceRegistry`] up to date, and answers the
/// daemon's `Source1` calls against it.
///
/// Cheap to clone: the registry is shared, the connections are shared handles,
/// and settings are small. This is deliberate — the watch task and the
/// [`SourceHandler`] impl need independent ownership of the same state (see
/// [`crate::push`] for why they cannot simply share one [`PluginContext`]).
///
/// [`PluginContext`]: batahola_plugin::PluginContext
#[derive(Debug, Clone)]
pub struct BluetoothHandler {
    system_bus: Connection,
    push: DaemonPush,
    settings: Settings,
    registry: Arc<Mutex<DeviceRegistry>>,
    /// Transport proxies by object path; see [`Self::transport_proxy`].
    transports: Arc<Mutex<HashMap<String, MediaTransport1Proxy<'static>>>>,
    /// Counts registrations. A daemon that restarted has forgotten the
    /// devices, so each one makes the watch task announce them again.
    registrations: Arc<watch_channel::Sender<u64>>,
    /// The device this plugin is connecting to because its source was chosen.
    connecting: Arc<Mutex<Option<String>>>,
    /// The volume the phone is still to be given.
    owed_volume: Arc<Mutex<Option<OwedVolume>>>,
    /// The volume a source should have. An LE Audio transport that appears is
    /// told, as there may have been none when the daemon said it.
    wanted_volume: Arc<Mutex<Option<(SourceId, f64)>>>,
    covers: Covers,
}

impl BluetoothHandler {
    #[must_use]
    pub fn new(system_bus: Connection, push: DaemonPush, settings: Settings) -> Self {
        let registry = DeviceRegistry::new(Recent::from_environment(), settings.recent_devices);
        let covers = Covers::new(system_bus.clone(), settings.obexd.clone());
        Self {
            covers,
            system_bus,
            push,
            settings,
            registry: Arc::new(Mutex::new(registry)),
            connecting: Arc::new(Mutex::new(None)),
            owed_volume: Arc::new(Mutex::new(None)),
            wanted_volume: Arc::new(Mutex::new(None)),
            transports: Arc::new(Mutex::new(HashMap::new())),
            registrations: Arc::new(watch_channel::Sender::new(0)),
        }
    }

    async fn device_for_source(&self, source: &SourceId) -> Option<DeviceState> {
        let registry = self.registry.lock().await;
        let path = registry.device_path_for_source(source)?;
        registry.device(path).cloned()
    }

    async fn player_path_for_source(&self, source: &SourceId) -> Option<String> {
        let registry = self.registry.lock().await;
        let path = registry.device_path_for_source(source)?;
        registry.player_for_device(path).map(str::to_owned)
    }

    async fn player_proxy(&self, path: &str) -> zbus::Result<MediaPlayer1Proxy<'static>> {
        MediaPlayer1Proxy::builder(&self.system_bus)
            .destination(BLUEZ_SERVICE)
            .path(path.to_owned())
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    async fn transport_path_for_source(&self, source: &SourceId) -> Option<String> {
        let registry = self.registry.lock().await;
        let device = registry.device_path_for_source(source)?;
        registry.transport_for_device(device).map(str::to_owned)
    }

    /// The transport proxy for `path`, built once and kept.
    ///
    /// Volume is written through this on every step of a held volume key.
    /// Building a fresh proxy each time adds a `GetAll` and a match rule to
    /// bluetoothd per step, and bluetoothd is the single-threaded process
    /// also servicing the A2DP stream. Property caching is off for the same
    /// reason and costs nothing: the watch task already subscribes to this
    /// path's `PropertiesChanged`, so the cache would only duplicate it.
    async fn transport_proxy(&self, path: &str) -> zbus::Result<MediaTransport1Proxy<'static>> {
        if let Some(proxy) = self.transports.lock().await.get(path) {
            return Ok(proxy.clone());
        }
        let proxy = MediaTransport1Proxy::builder(&self.system_bus)
            .destination(BLUEZ_SERVICE)
            .path(path.to_owned())
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        self.transports
            .lock()
            .await
            .insert(path.to_owned(), proxy.clone());
        Ok(proxy)
    }

    async fn write_volume(&self, transport: &str, volume: u16) -> zbus::Result<()> {
        self.transport_proxy(transport)
            .await?
            .set_volume(volume)
            .await
    }

    /// Ask the daemon to give this source the audio path. The daemon owns the
    /// arbitration policy, so a refusal is normal and not an error.
    async fn claim_path(&self, source_id: &SourceId) {
        match self.push.request_activation(source_id).await {
            Ok(true) => tracing::info!(%source_id, "activation granted"),
            Ok(false) => tracing::debug!(%source_id, "activation refused"),
            Err(err) => tracing::warn!(%err, %source_id, "request_activation failed"),
        }
    }

    /// Push the current source list, and announce/request-activate anything
    /// newly playable since `previously_playable`.
    async fn reconcile(&self, previously_playable: &mut HashSet<String>) {
        self.announce(previously_playable, Claim::Connected).await;
    }

    /// Tell a daemon that knows nothing yet about every device, and what the
    /// phones are doing.
    ///
    /// Only a phone that is streaming claims the audio path here. It did not
    /// just connect: this plugin or the daemon restarted, and an idle phone
    /// must not take over from whatever else is playing.
    async fn announce_all(&self, objects: &zbus::fdo::ManagedObjects) -> HashSet<String> {
        let mut playable = HashSet::new();
        self.announce(&mut playable, Claim::Streaming).await;
        for (path, interfaces) in objects {
            for (interface, props) in interfaces {
                match interface.as_str() {
                    PLAYER_INTERFACE => {
                        self.look_at_player(path.as_str()).await;
                        self.handle_player_change(path.as_str(), props).await;
                    }
                    TRANSPORT_INTERFACE => {
                        self.handle_transport_added(path.as_str(), props).await;
                    }
                    _ => {}
                }
            }
        }
        playable
    }

    async fn announce(&self, previously_playable: &mut HashSet<String>, claim: Claim) {
        let (registry, newly, gone) = {
            let mut registry = self.registry.lock().await;
            let (newly, gone) = diff_playable(previously_playable, &registry);
            for path in &newly {
                registry.touch(path);
            }
            (registry.clone(), newly, gone)
        };
        let requested = self
            .connecting
            .lock()
            .await
            .take_if(|path| newly.contains(path));
        let wanted = match requested.as_deref().and_then(|path| registry.device(path)) {
            Some(device) => self.push.is_active(&device.source_id()).await,
            None => false,
        };

        // A device stays listed when it leaves, and the daemon takes the audio
        // path only from a source that disappears: so it does, for a moment.
        // The same for one that arrives because it was chosen: it holds the
        // path since then, and only a fresh activation gives the phone the
        // speaker's volume instead of the other way round.
        if !gone.is_empty() || wanted {
            self.release(&registry, requested.as_deref()).await;
        }
        if let Err(err) = self.push.update_sources(&registry.sources()).await {
            tracing::warn!(%err, "update_sources failed");
        }

        for path in &gone {
            tracing::info!(%path, "bluetooth device no longer playable");
        }
        for path in &newly {
            let Some(device) = registry.device(path) else {
                continue;
            };
            let source_id = device.source_id();
            tracing::info!(%source_id, address = %device.address, "bluetooth device playable");

            if let Err(err) = self
                .push
                .announce_node_match(
                    &source_id,
                    &[(
                        self.settings.node_match_key.as_str(),
                        device.address.as_str(),
                    )],
                )
                .await
            {
                tracing::warn!(%err, %source_id, "announce_node_match failed");
            }

            let claims = if requested.as_ref() == Some(path) {
                // Something else may have been chosen while it connected.
                wanted
            } else {
                self.settings.auto_activate
                    && match claim {
                        Claim::Connected => true,
                        Claim::Streaming => registry.is_streaming(path),
                    }
            };
            if claims {
                self.claim_path(&source_id).await;
            }
        }

        *previously_playable = registry.playable_paths();
    }

    /// Make the daemon take the audio path from every device that is not here,
    /// and from `except`. The full list has to follow.
    async fn release(&self, registry: &DeviceRegistry, except: Option<&str>) {
        if let Err(err) = self
            .push
            .update_sources(&registry.sources_held(except))
            .await
        {
            tracing::warn!(%err, "update_sources failed");
        }
    }

    async fn is_available(&self, path: &str) -> bool {
        self.registry.lock().await.is_available(path)
    }

    /// Connect to the device at `path` because `source` was chosen, and press
    /// play on it once it is there.
    ///
    /// The watch task sees the device arrive and hands it the audio path; see
    /// [`Self::announce`].
    async fn connect(&self, source: SourceId, path: String) {
        {
            let mut connecting = self.connecting.lock().await;
            if connecting.as_ref() == Some(&path) {
                return;
            }
            *connecting = Some(path.clone());
        }
        tokio::time::sleep(ACTIVATION_SETTLES).await;
        if let Err(err) = self
            .push
            .report_status(&source, PlaybackStatus::Buffering)
            .await
        {
            tracing::debug!(%err, "report_status failed");
        }

        tracing::info!(%source, "connecting to a bluetooth device");
        let connected = self.connect_device(&path).await;
        if let Err(err) = &connected {
            tracing::info!(%err, %source, "bluetooth device did not connect");
        }
        let arrived =
            connected.is_ok() && wait_until(PROFILE_TIMEOUT, || self.is_available(&path)).await;
        let active = self.push.is_active(&source).await;
        if !arrived {
            self.connecting.lock().await.take_if(|held| *held == path);
            if active {
                let registry = self.registry.lock().await.clone();
                self.release(&registry, None).await;
                if let Err(err) = self.push.update_sources(&registry.sources()).await {
                    tracing::warn!(%err, "update_sources failed");
                }
            }
            return;
        }

        // The hand-over above releases the path for a moment, so wait for it.
        if !wait_until(Duration::from_secs(2), || self.push.is_active(&source)).await {
            tracing::info!(%source, "no longer wanted; disconnecting again");
            if let Ok(device) = self.device_proxy(&path).await {
                let _ = device.disconnect().await;
            }
            return;
        }
        wait_until(PROFILE_TIMEOUT, || async {
            self.player_path_for_source(&source).await.is_some()
        })
        .await;
        if self.push.is_active(&source).await
            && let Err(err) = self.play(&source).await
        {
            tracing::warn!(%err, %source, "AVRCP play failed");
        }
    }

    async fn device_proxy(&self, path: &str) -> zbus::Result<Device1Proxy<'static>> {
        Device1Proxy::builder(&self.system_bus)
            .destination(BLUEZ_SERVICE)
            .path(path.to_owned())
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    async fn connect_device(&self, path: &str) -> anyhow::Result<()> {
        let device = self.device_proxy(path).await?;
        if let Ok(result) = tokio::time::timeout(CONNECT_TIMEOUT, device.connect()).await {
            return Ok(result?);
        }
        // Also ends an attempt that is still under way.
        let _ = device.disconnect().await;
        anyhow::bail!("timed out")
    }

    /// Fold one delta in, returning whether the source list may have moved
    /// and so a reconcile is due. See [`affects_source_list`].
    async fn handle_prop_change(&self, change: PropChange) -> bool {
        match change.interface.as_str() {
            DEVICE_INTERFACE => {
                self.registry
                    .lock()
                    .await
                    .apply_device_properties(&change.path, &change.changed);
            }
            PLAYER_INTERFACE => {
                self.handle_player_change(&change.path, &change.changed)
                    .await;
            }
            TRANSPORT_INTERFACE => {
                self.handle_transport_change(&change.path, &change.changed)
                    .await;
            }
            _ => {}
        }
        affects_source_list(&change.interface, &change.changed)
    }

    /// Report AVRCP `Status`/`Track` changes for the player at `player_path`,
    /// resolving it back to the source id of the device it is nested under.
    async fn handle_player_change(&self, player_path: &str, changed: &PropMap) {
        let Some((source_id, address)) = self
            .registry
            .lock()
            .await
            .device_for_player(player_path)
            .map(|(_, device)| (device.source_id(), device.address.clone()))
        else {
            return;
        };

        if let Some(port) = changed
            .get("ObexPort")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| u16::try_from(value).ok())
        {
            self.covers.open(player_path, &address, port);
        }
        if !self.registry.lock().await.is_player_used(player_path) {
            return;
        }

        if let Some(status) = changed
            .get("Status")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| String::try_from(v).ok())
            .map(|status| status_from_avrcp(&status))
        {
            let resumed = self
                .registry
                .lock()
                .await
                .apply_player_status(player_path, status);
            // Before the report: the daemon ignores the status of a source
            // that does not hold the audio path.
            if resumed && self.settings.auto_activate && !self.push.is_active(&source_id).await {
                tracing::info!(%source_id, "the phone plays again into its open stream");
                self.claim_path(&source_id).await;
            }
            if let Err(err) = self.push.report_status(&source_id, status).await {
                tracing::warn!(%err, %source_id, "report_status failed");
            }
        }

        if let Some(track) = changed
            .get("Track")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| PropMap::try_from(v).ok())
        {
            let track = self.covers.track(
                player_path,
                track_from_bluez(&track),
                cover_from_bluez(&track),
            );
            self.report_track(&source_id, &track).await;
        }
    }

    async fn report_track(&self, source_id: &SourceId, track: &TrackMetadata) {
        if let Err(err) = self.push.report_metadata(source_id, track).await {
            tracing::warn!(%err, %source_id, "report_metadata failed");
        }
    }

    /// Report a track again whose cover has come after it.
    async fn handle_cover(&self, player_path: &str, track: &TrackMetadata) {
        let source_id = self
            .registry
            .lock()
            .await
            .device_for_player(player_path)
            .map(|(_, device)| device.source_id());
        if let Some(source_id) = source_id {
            self.report_track(&source_id, track).await;
        }
    }

    async fn handle_transport_change(&self, transport_path: &str, changed: &PropMap) {
        let source = {
            self.registry
                .lock()
                .await
                .device_for_transport(transport_path)
                .map(|(_, device)| device.source_id())
        };
        let Some(source) = source else { return };

        self.handle_transport_state(transport_path, &source, changed)
            .await;

        if let Some(volume) = changed
            .get("Volume")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| u16::try_from(value).ok())
            && self.connecting.lock().await.is_none()
        {
            let owed = OwedVolume::answer(
                &mut *self.owed_volume.lock().await,
                transport_path,
                volume,
                Instant::now(),
            );
            if let Some(owed) = owed {
                tracing::info!(%source, volume = owed, phone = volume, "giving the phone the volume");
                match self.write_volume(transport_path, owed).await {
                    Ok(()) => return,
                    Err(err) => tracing::warn!(%err, %source, "the phone did not take the volume"),
                }
            }
            let low_energy = self.registry.lock().await.is_low_energy(transport_path);
            let volume = from_steps(volume, low_energy);
            *self.wanted_volume.lock().await = Some((source.clone(), volume));
            if let Err(err) = self.push.report_volume(&source, volume).await {
                tracing::warn!(%err, %source, "report_volume failed");
            }
        }
    }

    /// Take in a transport that has just appeared.
    async fn handle_transport_added(&self, path: &str, props: &PropMap) {
        let uuid = props
            .get("UUID")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| String::try_from(value).ok())
            .unwrap_or_default();
        let (low_energy, player, source) = {
            let mut registry = self.registry.lock().await;
            registry.upsert_transport(path);
            let is_new = registry.apply_transport_uuid(path, &uuid);
            let device = registry.device_for_transport(path);
            let source = device.map(|(_, device)| device.source_id());
            let player = device
                .filter(|_| is_new)
                .and_then(|(device, _)| registry.player_for_device(device))
                .map(str::to_owned);
            (registry.is_low_energy(path), player, source)
        };
        if !low_energy {
            return self.handle_transport_change(path, props).await;
        }

        if let Some(player) = player {
            // Nobody listened to this one so far.
            match self.player_properties(&player).await {
                Ok(props) => self.handle_player_change(&player, &props).await,
                Err(err) => tracing::debug!(%err, "cannot read the player"),
            }
        }
        let Some(source) = source else { return };
        // The volume it comes with is not the phone's but one that BlueZ
        // keeps for this end, which starts anywhere. So it is not taken over
        // but set.
        let wanted = self.wanted_volume.lock().await.clone();
        if let Some((_, volume)) = wanted.filter(|(wanted, _)| *wanted == source)
            && let Err(err) = self.write_volume(path, to_steps(volume, true)).await
        {
            tracing::debug!(%err, %source, "the phone did not take the volume");
        }
        self.handle_transport_state(path, &source, props).await;
    }

    /// Find out whether the position of a player can be set. LE Audio has that,
    /// but `BlueZ` itself does not offer it as of 5.86.
    async fn look_at_player(&self, path: &str) {
        if !is_media_control(path) {
            return;
        }
        let xml = async {
            zbus::fdo::IntrospectableProxy::builder(&self.system_bus)
                .destination(BLUEZ_SERVICE)
                .path(path.to_owned())
                .build()
                .await?
                .introspect()
                .await
                .map_err(zbus::Error::from)
        };
        match xml.await {
            Ok(xml) if position_is_writable(&xml) => {
                self.registry.lock().await.set_seekable(path);
            }
            Ok(_) => {}
            Err(err) => tracing::debug!(%err, "cannot look at the player"),
        }
    }

    async fn player_properties(&self, path: &str) -> anyhow::Result<PropMap> {
        let proxy = zbus::fdo::PropertiesProxy::builder(&self.system_bus)
            .destination(BLUEZ_SERVICE)
            .path(path.to_owned())
            .build()
            .await?;
        Ok(proxy.get_all(PLAYER_INTERFACE.try_into()?).await?)
    }

    /// Track `MediaTransport1.State` and claim the audio path on the edge
    /// where the phone starts streaming.
    ///
    /// A phone that stays connected while the speaker is in standby produces
    /// no device or transport arrival for [`Self::reconcile`] to notice, so
    /// this is the signal that someone pressed play over there. Only when the
    /// stream is still open from before does it stay away; then the player's
    /// `Status` tells, see [`DeviceRegistry::apply_player_status`].
    ///
    /// See [`TransportState::is_streaming`] for why `Pending` has to count.
    async fn handle_transport_state(
        &self,
        transport_path: &str,
        source: &SourceId,
        changed: &PropMap,
    ) {
        let Some(state) = changed
            .get("State")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| String::try_from(value).ok())
            .map(|state| TransportState::from_bluez(&state))
        else {
            return;
        };

        let began_streaming = self
            .registry
            .lock()
            .await
            .apply_transport_state(transport_path, state);

        if began_streaming && self.settings.auto_activate {
            tracing::info!(%source, "bluetooth transport started streaming");
            self.claim_path(source).await;
        }
    }
}

#[async_trait]
impl SourceHandler for BluetoothHandler {
    async fn sources(&self) -> Vec<SourceDescriptor> {
        self.registry.lock().await.sources()
    }

    async fn started(&self, _context: PluginContext) {
        self.registrations.send_modify(|count| *count += 1);
    }

    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> CoreResult<()> {
        let device = self
            .device_for_source(source)
            .await
            .ok_or_else(|| CoreError::UnknownSource(source.clone()))?;

        let absent = {
            let registry = self.registry.lock().await;
            registry
                .device_path_for_source(source)
                .filter(|path| !registry.is_available(path))
                .map(str::to_owned)
        };
        if let Some(path) = absent {
            let (handler, source) = (self.clone(), source.clone());
            tokio::spawn(async move { handler.connect(source, path).await });
            return Ok(());
        }

        if cause.should_request_playback() {
            if let Some(path) = self.player_path_for_source(source).await {
                match self.player_proxy(&path).await {
                    Ok(proxy) => {
                        if let Err(err) = proxy.play().await {
                            tracing::warn!(%err, %source, "AVRCP play failed");
                        }
                    }
                    Err(err) => tracing::warn!(%err, %source, "cannot reach AVRCP player"),
                }
            } else {
                tracing::debug!(%source, "no AVRCP player yet; nothing to press play on");
            }
        }
        // `PluginInitiated` means the phone is already producing audio;
        // sending it Play here would be redundant and, on some phones,
        // restarts the current track from the beginning.

        if let Err(err) = self
            .push
            .announce_node_match(
                source,
                &[(
                    self.settings.node_match_key.as_str(),
                    device.address.as_str(),
                )],
            )
            .await
        {
            tracing::warn!(%err, %source, "announce_node_match failed");
        }

        Ok(())
    }

    async fn deactivate(&self, source: &SourceId) -> CoreResult<()> {
        if let Some(path) = self.player_path_for_source(source).await {
            match self.player_proxy(&path).await {
                Ok(proxy) => {
                    if let Err(err) = proxy.pause().await {
                        tracing::warn!(%err, %source, "AVRCP pause failed");
                    }
                }
                Err(err) => tracing::warn!(%err, %source, "cannot reach AVRCP player"),
            }
        }
        // The device stays connected — deactivation is not disconnection;
        // the user did not ask to unpair or drop the link.
        Ok(())
    }

    async fn play(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "play"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "play"))?;
        proxy.play().await.map_err(|_| unsupported(source, "play"))
    }

    async fn pause(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "pause"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "pause"))?;
        proxy
            .pause()
            .await
            .map_err(|_| unsupported(source, "pause"))
    }

    async fn next(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "next"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "next"))?;
        proxy.next().await.map_err(|_| unsupported(source, "next"))
    }

    async fn previous(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "previous"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "previous"))?;
        proxy
            .previous()
            .await
            .map_err(|_| unsupported(source, "previous"))
    }

    async fn set_volume(&self, source: &SourceId, volume: Volume) -> CoreResult<()> {
        *self.wanted_volume.lock().await = Some((source.clone(), f64::from(volume.get())));
        let path = self
            .transport_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "set_volume"))?;
        let low_energy = self.registry.lock().await.is_low_energy(&path);
        let absolute = to_steps(f64::from(volume.get()), low_energy);
        // Before the attempt: the phone may announce its volume meanwhile.
        *self.owed_volume.lock().await = Some(OwedVolume {
            transport: path.clone(),
            volume: absolute,
            since: Instant::now(),
        });
        self.write_volume(&path, absolute)
            .await
            .map_err(|_| unsupported(source, "set_volume"))?;
        *self.owed_volume.lock().await = None;
        Ok(())
    }

    async fn seek(&self, source: &SourceId, position: Duration) -> CoreResult<()> {
        let refused = || unsupported(source, "seek");
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(refused)?;
        let player = self.player_proxy(&path).await.map_err(|_| refused())?;
        let target = u32::try_from(position.as_millis()).map_err(|_| refused())?;
        if let Err(err) = player.set_position(target).await {
            tracing::debug!(%err, %source, "the phone does not seek");
            return Err(refused());
        }
        // The daemon asks for the position next, so let the phone get there.
        wait_until(SEEK_TIMEOUT, async || {
            let now = player.position().await;
            now.is_ok_and(|now| now.abs_diff(target) < 2000)
        })
        .await;
        Ok(())
    }

    async fn position(&self, source: &SourceId) -> CoreResult<Duration> {
        let Some(path) = self.player_path_for_source(source).await else {
            return Ok(Duration::ZERO);
        };
        let Ok(proxy) = self.player_proxy(&path).await else {
            return Ok(Duration::ZERO);
        };
        let ms = proxy.position().await.unwrap_or(0);
        Ok(Duration::from_millis(u64::from(ms)))
    }
}

/// Whether the introspection data of a player says that one can set where it is.
fn position_is_writable(xml: &str) -> bool {
    xml.split("<property ")
        .filter_map(|rest| rest.split('>').next())
        .any(|property| {
            property.contains("name=\"Position\"") && property.contains("access=\"readwrite\"")
        })
}

/// A volume from 0 to 1 in the steps of a transport.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_steps(volume: f64, low_energy: bool) -> u16 {
    (volume.clamp(0.0, 1.0) * f64::from(volume_max(low_energy))).round() as u16
}

fn from_steps(steps: u16, low_energy: bool) -> f64 {
    let max = volume_max(low_energy);
    f64::from(steps.min(max)) / f64::from(max)
}

const fn volume_max(low_energy: bool) -> u16 {
    if low_energy {
        LE_VOLUME_MAX
    } else {
        ABSOLUTE_VOLUME_MAX
    }
}

/// Ask repeatedly until `condition` holds; `false` if it does not in time.
async fn wait_until<F: Future<Output = bool>>(
    limit: Duration,
    mut condition: impl FnMut() -> F,
) -> bool {
    let poll = async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(limit, poll).await.is_ok()
}

/// One `PropertiesChanged` delta, forwarded from a per-object watcher task to
/// the central watch loop that owns the registry.
struct PropChange {
    path: String,
    interface: String,
    changed: PropMap,
}

fn to_owned_props(props: &HashMap<&str, zbus::Variant<'_>>) -> PropMap {
    props
        .iter()
        .filter_map(|(key, value)| {
            let owned = zbus::OwnedVariant::try_from(value.try_clone().ok()?).ok()?;
            Some(((*key).to_owned(), owned))
        })
        .collect()
}

/// Subscribe to `PropertiesChanged` on one object path, forwarding every
/// delta to `tx`. Runs until the underlying stream ends or `tx`'s receiver is
/// dropped (plugin shutdown); a subscription failure is logged, not fatal to
/// the rest of the plugin.
fn spawn_property_watcher(
    connection: &Connection,
    path: String,
    tx: mpsc::UnboundedSender<PropChange>,
) {
    let connection = connection.clone();
    tokio::spawn(async move {
        if let Err(err) = run_property_watcher(&connection, &path, &tx).await {
            tracing::warn!(%err, %path, "property watcher ended");
        }
    });
}

async fn run_property_watcher(
    connection: &Connection,
    path: &str,
    tx: &mpsc::UnboundedSender<PropChange>,
) -> zbus::Result<()> {
    let proxy = zbus::fdo::PropertiesProxy::builder(connection)
        .destination(BLUEZ_SERVICE)
        .path(path.to_owned())
        .build()
        .await?;
    let mut stream = proxy.receive_properties_changed().await?;

    while let Some(signal) = stream.next().await {
        let Ok(args) = signal.args() else { continue };
        let interface = args.interface_name().as_str().to_owned();
        let changed = to_owned_props(args.changed_properties());
        if tx
            .send(PropChange {
                path: path.to_owned(),
                interface,
                changed,
            })
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

async fn spawn_known_property_watchers(
    handler: &BluetoothHandler,
    spawned: &mut HashSet<String>,
    tx: &mpsc::UnboundedSender<PropChange>,
) {
    let registry = handler.registry.lock().await;
    let paths = registry
        .device_paths()
        .into_iter()
        .chain(registry.player_paths())
        .chain(registry.transport_paths());
    for path in paths {
        if spawned.insert(path.clone()) {
            spawn_property_watcher(&handler.system_bus, path, tx.clone());
        }
    }
}

/// Follow BlueZ for as long as the plugin runs, starting over whenever
/// bluetoothd is restarted or not there yet.
pub async fn watch(handler: BluetoothHandler) {
    loop {
        match watch_inner(&handler).await {
            Ok(()) => tracing::info!("bluetoothd went away; starting over"),
            Err(err) => tracing::warn!(%err, "cannot follow bluetoothd; trying again"),
        }
        // Whatever was connected went with it.
        handler.registry.lock().await.clear();
        handler.transports.lock().await.clear();
        handler.covers.clear();
        if let Err(err) = handler.push.update_sources(&[]).await {
            tracing::debug!(%err, "update_sources failed");
        }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one subscribe-then-dispatch loop; the arms read best side by side"
)]
async fn watch_inner(handler: &BluetoothHandler) -> anyhow::Result<()> {
    let om = zbus::fdo::ObjectManagerProxy::builder(&handler.system_bus)
        .destination(BLUEZ_SERVICE)
        .path("/")
        .build()
        .await?;

    let (tx, mut rx) = mpsc::unbounded_channel::<PropChange>();
    let mut spawned: HashSet<String> = HashSet::new();

    // Subscribe before taking the snapshot. BlueZ commonly restores paired
    // devices while this plugin is starting; subscribing afterwards leaves a
    // gap in which a device is absent from GetManagedObjects and its
    // InterfacesAdded signal is also lost. The registry upserts below are
    // idempotent, so an object present in both the snapshot and the queued
    // signal is harmless.
    let mut added = om.receive_interfaces_added().await?;
    let mut removed = om.receive_interfaces_removed().await?;

    let mut bluez_changes = om.inner().receive_owner_changed().await?;

    // Initial sweep, into the registry only.
    let objects = om.get_managed_objects().await?;
    handler.registry.lock().await.load(&objects);

    spawn_known_property_watchers(handler, &mut spawned, &tx).await;

    // The daemon may come up after this plugin; what BlueZ reports meanwhile
    // waits in the streams.
    let mut registrations = handler.registrations.subscribe();
    registrations.wait_for(|count| *count > 0).await?;
    registrations.mark_unchanged();
    let mut previously_playable = handler.announce_all(&objects).await;

    loop {
        tokio::select! {
            _ = bluez_changes.next() => break,
            changed = registrations.changed() => {
                changed?;
                // Status and track are not kept here, so read them again.
                let objects = om.get_managed_objects().await?;
                previously_playable = handler.announce_all(&objects).await;
            }
            signal = added.next() => {
                let Some(signal) = signal else { break };
                let args = signal.args()?;
                let path = args.object_path().to_string();

                for (interface, props) in args.interfaces_and_properties() {
                    let owned = to_owned_props(props);
                    match interface.as_str() {
                        DEVICE_INTERFACE => {
                            handler.registry.lock().await.apply_device_properties(&path, &owned);
                        }
                        PLAYER_INTERFACE => {
                            handler.registry.lock().await.upsert_player(path.clone());
                            handler.look_at_player(&path).await;
                            handler.handle_player_change(&path, &owned).await;
                        }
                        TRANSPORT_INTERFACE => {
                            handler.handle_transport_added(&path, &owned).await;
                        }
                        _ => {}
                    }
                }
                if spawned.insert(path.clone()) {
                    spawn_property_watcher(&handler.system_bus, path, tx.clone());
                }
                handler.reconcile(&mut previously_playable).await;
            }
            signal = removed.next() => {
                let Some(signal) = signal else { break };
                let args = signal.args()?;
                let path = args.object_path().to_string();

                let mut is_device = false;
                let mut is_player = false;
                let mut is_transport = false;
                for interface in args.interfaces().iter() {
                    match interface.as_str() {
                        DEVICE_INTERFACE => is_device = true,
                        PLAYER_INTERFACE => is_player = true,
                        TRANSPORT_INTERFACE => is_transport = true,
                        _ => {}
                    }
                }
                // A gone-for-good device also drops any player nested under
                // it, even if BlueZ never sends a separate removal for that
                // nested path — `remove_device` already accounts for that.
                if is_device || is_player {
                    handler.covers.close(&path);
                }
                if is_device {
                    handler.registry.lock().await.remove_device(&path);
                    // BlueZ recycles transport paths (fd0, fd1, ...), so a
                    // proxy kept for a departed device must not be handed to
                    // whatever takes that path next.
                    let prefix = format!("{path}/");
                    handler
                        .transports
                        .lock()
                        .await
                        .retain(|held, _| !held.starts_with(&prefix));
                } else if is_player {
                    handler.registry.lock().await.remove_player(&path);
                } else if is_transport {
                    handler.registry.lock().await.remove_transport(&path);
                    handler.transports.lock().await.remove(&path);
                }
                handler.reconcile(&mut previously_playable).await;
            }
            tracks = handler.covers.arrived() => {
                for (player, track) in tracks {
                    handler.handle_cover(&player, &track).await;
                }
            }
            change = rx.recv() => {
                let Some(change) = change else { continue };
                if handler.handle_prop_change(change).await {
                    handler.reconcile(&mut previously_playable).await;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRANSPORT: &str = "/org/bluez/hci0/dev_1/fd0";

    #[test]
    fn a_position_that_can_be_set_is_recognised() {
        let xml = |access: &str| {
            format!(
                "<interface name=\"org.bluez.MediaPlayer1\">\
                 <property name=\"Repeat\" type=\"s\" access=\"readwrite\"></property>\
                 <property name=\"Position\" type=\"u\" access=\"{access}\"></property></interface>"
            )
        };
        assert!(position_is_writable(&xml("readwrite")));
        assert!(!position_is_writable(&xml("read")));
        assert!(!position_is_writable(""));
    }

    #[test]
    fn the_volume_has_the_steps_of_the_transport() {
        for (low_energy, max) in [(false, 127), (true, 255)] {
            assert_eq!(to_steps(0.0, low_energy), 0);
            assert_eq!(to_steps(1.0, low_energy), max);
            for steps in 0..=max {
                assert_eq!(to_steps(from_steps(steps, low_energy), low_energy), steps);
            }
        }
        assert!((from_steps(300, true) - 1.0).abs() < f64::EPSILON);
    }

    fn owed(since: Instant) -> OwedVolume {
        OwedVolume {
            transport: TRANSPORT.to_owned(),
            volume: 38,
            since,
        }
    }

    #[test]
    fn the_phones_first_volume_is_answered_with_the_speakers_once() {
        let now = Instant::now();
        let mut volume = Some(owed(now));
        // What BlueZ says after the failed attempt, then the phone itself.
        assert_eq!(OwedVolume::answer(&mut volume, TRANSPORT, 38, now), None);
        assert_eq!(
            OwedVolume::answer(&mut volume, TRANSPORT, 90, now),
            Some(38)
        );
        assert_eq!(OwedVolume::answer(&mut volume, TRANSPORT, 95, now), None);
    }

    #[test]
    fn a_later_change_or_another_phone_is_left_alone() {
        let now = Instant::now();
        let mut volume = Some(owed(now));
        assert_eq!(OwedVolume::answer(&mut volume, "/other", 90, now), None);
        assert_eq!(
            OwedVolume::answer(&mut volume, TRANSPORT, 90, now + VOLUME_OWED),
            None
        );
        assert!(volume.is_none());
    }
}
