//! Who is registered, what they offer, and who holds the audio path.
//!
//! Deliberately free of D-Bus and of the audio backend, so the routing policy
//! — the part with genuinely tricky behaviour — is testable directly.
//!
//! # The model
//!
//! At any moment the graph carries **at most one exclusive source** plus **any
//! number of parallel ones**. Activating an exclusive source stops the
//! previous exclusive source and leaves the parallel ones alone. Parallel
//! sources neither stop anything nor are stopped by anything.
//!
//! Every transition carries a crossfade duration, so a switch is a pair of
//! gain ramps rather than a cut.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use batahola_core::{
    ActivationCause, MixMode, PluginId, SourceCapabilities, SourceId, capability::PluginRole,
};
use batahola_ipc::SourceDescriptor;

use crate::config::{DaemonConfig, RoutingPolicy};

/// A registered plugin process.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RegisteredPlugin {
    pub id: PluginId,
    pub role: PluginRole,
    pub bus_name: String,
}

/// One source, plus the daemon's own bookkeeping for it.
#[derive(Debug, Clone)]
pub struct RegisteredSource {
    pub plugin: PluginId,
    pub descriptor: SourceDescriptor,
    /// PipeWire node, once the plugin has announced one.
    pub node_id: Option<u32>,
}

impl RegisteredSource {
    #[must_use]
    pub const fn capabilities(&self) -> SourceCapabilities {
        self.descriptor.capabilities()
    }
}

/// Why an activation was refused. Only `policy = "priority"` refuses anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// No such source.
    UnknownSource,
    /// Something with a higher priority holds the path.
    Outranked,
    /// Outranked only because a human chose the incumbent — the claim would
    /// have succeeded on raw priority alone. Distinguished because it is the
    /// case an operator is most likely to want to retune.
    UserChoiceProtected,
    /// `routing.allow_preemption` is off and something is already playing.
    PreemptionDisabled,
}

/// What the daemon should do about an activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Routing {
    Grant(Grant),
    Deny(Denial),
}

/// An activation the daemon should carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub source: SourceId,
    /// Passed to the plugin so it knows whether to tell its backend to start.
    pub cause: ActivationCause,
    pub mix: MixMode,
    /// Exclusive sources being displaced. Fade these out, then deactivate them.
    pub stop: Vec<SourceId>,
    /// Ramp length for both the fade-in and the fade-out.
    pub crossfade: Duration,
    /// `false` when the source was already active in the same mode, so the
    /// daemon can skip re-linking the graph.
    pub changed: bool,
}

impl Grant {
    /// Whether the daemon should ask the plugin's backend to start playing.
    #[must_use]
    pub const fn should_request_playback(&self) -> bool {
        self.cause.should_request_playback()
    }
}

/// How the current exclusive source came to be active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Chosen by a human through a control surface.
    User,
    /// Claimed by a plugin that started producing audio.
    Plugin,
}

impl From<ActivationCause> for Origin {
    fn from(cause: ActivationCause) -> Self {
        match cause {
            ActivationCause::UserSelected => Self::User,
            ActivationCause::PluginInitiated => Self::Plugin,
        }
    }
}

// Part of the tested policy surface that the bus service does not call yet:
// `deactivate`/`deactivate_all` have no `Control1` verb that releases the
// audio path outright (Stop forwards to the plugin and leaves the source
// selected), and `plugin`/`role`/`bus_name` are for diagnostics still to come.
#[allow(dead_code)]
#[derive(Debug)]
pub struct Registry {
    plugins: BTreeMap<PluginId, RegisteredPlugin>,
    sources: BTreeMap<SourceId, RegisteredSource>,
    /// The single exclusive source holding the path.
    exclusive: Option<(SourceId, Origin)>,
    /// Sources always mixed in, regardless of what else is playing.
    parallel: BTreeSet<SourceId>,
    config: DaemonConfig,
}

#[allow(dead_code)]
impl Registry {
    #[must_use]
    pub fn new(config: DaemonConfig) -> Self {
        Self {
            plugins: BTreeMap::new(),
            sources: BTreeMap::new(),
            exclusive: None,
            parallel: BTreeSet::new(),
            config,
        }
    }

    pub fn add_plugin(&mut self, plugin: RegisteredPlugin) {
        self.plugins.insert(plugin.id.clone(), plugin);
    }

    /// Replace every source belonging to `plugin`.
    ///
    /// If an active source disappears, it releases the path — a Bluetooth
    /// device that unpaired cannot keep holding it. One that stays keeps its
    /// node, too: a changed name or capability does not touch what plays, and
    /// a node that leaves is reported to [`Self::clear_node`].
    pub fn set_sources(&mut self, plugin: &PluginId, descriptors: Vec<SourceDescriptor>) {
        let nodes: BTreeMap<SourceId, u32> = self
            .sources
            .iter()
            .filter(|(_, source)| &source.plugin == plugin)
            .filter_map(|(id, source)| Some((id.clone(), source.node_id?)))
            .collect();
        self.sources.retain(|_, source| &source.plugin != plugin);
        for descriptor in descriptors {
            let id = descriptor.source_id();
            let node_id = nodes.get(&id).copied();
            self.sources.insert(
                id,
                RegisteredSource {
                    plugin: plugin.clone(),
                    descriptor,
                    node_id,
                },
            );
        }
        self.drop_missing();
    }

    /// Remove a plugin and everything it offered.
    pub fn remove_plugin(&mut self, plugin: &PluginId) {
        self.plugins.remove(plugin);
        self.sources.retain(|_, source| &source.plugin != plugin);
        self.drop_missing();
    }

    fn drop_missing(&mut self) {
        if let Some((active, _)) = &self.exclusive
            && !self.sources.contains_key(active)
        {
            self.exclusive = None;
        }
        self.parallel.retain(|id| self.sources.contains_key(id));
    }

    pub fn set_node(&mut self, source: &SourceId, node_id: u32) -> bool {
        match self.sources.get_mut(source) {
            Some(entry) => {
                entry.node_id = Some(node_id);
                true
            }
            None => false,
        }
    }

    /// Forget node `node_id`, which is gone. Returns the source it was of.
    pub fn clear_node(&mut self, node_id: u32) -> Option<SourceId> {
        let (source, entry) = self
            .sources
            .iter_mut()
            .find(|(_, entry)| entry.node_id == Some(node_id))?;
        entry.node_id = None;
        Some(source.clone())
    }

    #[must_use]
    pub fn source(&self, id: &SourceId) -> Option<&RegisteredSource> {
        self.sources.get(id)
    }

    #[must_use]
    pub fn plugin(&self, id: &PluginId) -> Option<&RegisteredPlugin> {
        self.plugins.get(id)
    }

    #[must_use]
    pub fn descriptors(&self) -> Vec<SourceDescriptor> {
        self.sources
            .values()
            .map(|s| s.descriptor.clone())
            .collect()
    }

    /// The exclusive source currently holding the path, if any.
    #[must_use]
    pub fn active(&self) -> Option<&SourceId> {
        self.exclusive.as_ref().map(|(id, _)| id)
    }

    /// Sources currently mixed in alongside the exclusive one.
    #[must_use]
    pub fn parallel(&self) -> Vec<SourceId> {
        self.parallel.iter().cloned().collect()
    }

    /// Everything currently audible.
    #[must_use]
    pub fn audible(&self) -> Vec<SourceId> {
        self.active()
            .cloned()
            .into_iter()
            .chain(self.parallel())
            .collect()
    }

    /// The effective mix mode of a source: configuration, else what the plugin
    /// asked for.
    #[must_use]
    pub fn mix_mode(&self, source: &SourceId) -> MixMode {
        self.sources
            .get(source)
            .map_or(MixMode::Exclusive, |entry| {
                self.config
                    .mix_for(&entry.plugin, entry.descriptor.default_mix())
            })
    }

    /// Transition length for a source.
    #[must_use]
    pub fn crossfade(&self, source: &SourceId) -> Duration {
        self.sources.get(source).map_or_else(
            || self.config.routing.crossfade.duration(),
            |entry| self.config.crossfade_duration_for(&entry.plugin),
        )
    }

    /// Configured priority of a source, before any user-choice bonus.
    #[must_use]
    pub fn priority(&self, source: &SourceId) -> u32 {
        self.sources.get(source).map_or(0, |entry| {
            self.config
                .priority_for_source(&entry.plugin, source.as_str())
        })
    }

    fn defended_priority(&self, source: &SourceId, origin: Origin) -> u32 {
        let base = self.priority(source);
        match origin {
            Origin::User => base.saturating_add(self.config.routing.user_choice_bonus),
            Origin::Plugin => base,
        }
    }

    /// A person selecting a source from a control surface.
    ///
    /// Never refused, under any policy. The plugin is told the cause was a
    /// user selection so it can ask its backend to start playing.
    pub fn activate_by_user(&mut self, source: &SourceId) -> Routing {
        self.activate(source, ActivationCause::UserSelected)
    }

    /// A plugin claiming the path because it started producing audio.
    pub fn activate_by_plugin(&mut self, source: &SourceId) -> Routing {
        self.activate(source, ActivationCause::PluginInitiated)
    }

    /// Route an activation.
    pub fn activate(&mut self, source: &SourceId, cause: ActivationCause) -> Routing {
        if !self.sources.contains_key(source) {
            return Routing::Deny(Denial::UnknownSource);
        }

        let mix = self.mix_mode(source);
        let crossfade = self.crossfade(source);

        if mix == MixMode::Parallel {
            // Joins the mix; displaces nothing, and cannot be refused, since
            // there is nothing to contend for.
            let changed = self.parallel.insert(source.clone());
            return Routing::Grant(Grant {
                source: source.clone(),
                cause,
                mix,
                stop: Vec::new(),
                crossfade,
                changed,
            });
        }

        // A source that was parallel and has been reconfigured exclusive must
        // not remain in both sets.
        self.parallel.remove(source);

        let grant = |registry: &mut Self, stop: Vec<SourceId>, changed: bool| {
            registry.exclusive = Some((source.clone(), cause.into()));
            Routing::Grant(Grant {
                source: source.clone(),
                cause,
                mix: MixMode::Exclusive,
                stop,
                crossfade,
                changed,
            })
        };

        let Some((incumbent, origin)) = self.exclusive.clone() else {
            return grant(self, Vec::new(), true);
        };

        if incumbent == *source {
            // Already active. Still a grant, so a user pressing the button
            // again re-sends the play command, but nothing is re-linked.
            return grant(self, Vec::new(), false);
        }

        let displaces = vec![incumbent.clone()];

        match (self.config.routing.policy, cause) {
            // A person is never refused.
            (_, ActivationCause::UserSelected) => grant(self, displaces, true),

            // Last activation wins: starting a source means you want it.
            (RoutingPolicy::LastWins, ActivationCause::PluginInitiated) => {
                grant(self, displaces, true)
            }

            (RoutingPolicy::Priority, ActivationCause::PluginInitiated) => {
                if !self.config.routing.allow_preemption {
                    return Routing::Deny(Denial::PreemptionDisabled);
                }

                let claimant = self.priority(source);
                if claimant <= self.defended_priority(&incumbent, origin) {
                    // Report which dial would change the outcome.
                    let denial = if origin == Origin::User && claimant > self.priority(&incumbent) {
                        Denial::UserChoiceProtected
                    } else {
                        Denial::Outranked
                    };
                    return Routing::Deny(denial);
                }
                grant(self, displaces, true)
            }
        }
    }

    /// Stop a source, whichever set it is in.
    ///
    /// Returns the fade-out length, or `None` if it was not audible.
    pub fn deactivate(&mut self, source: &SourceId) -> Option<Duration> {
        let crossfade = self.crossfade(source);

        if self.parallel.remove(source) {
            return Some(crossfade);
        }
        if self.exclusive.as_ref().is_some_and(|(id, _)| id == source) {
            self.exclusive = None;
            return Some(crossfade);
        }
        None
    }

    /// Stop everything. Each source keeps its own fade-out length.
    pub fn deactivate_all(&mut self) -> Vec<(SourceId, Duration)> {
        let stopping = self.audible();
        stopping
            .into_iter()
            .map(|id| {
                let crossfade = self.crossfade(&id);
                self.parallel.remove(&id);
                if self
                    .exclusive
                    .as_ref()
                    .is_some_and(|(active, _)| *active == id)
                {
                    self.exclusive = None;
                }
                (id, crossfade)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use batahola_ipc::wire::{ClockWire, StreamFormatWire};

    use super::*;

    fn descriptor(id: &str, mix: MixMode) -> SourceDescriptor {
        SourceDescriptor {
            id: id.to_owned(),
            display_name: id.to_owned(),
            capabilities: SourceCapabilities::LIVE_STREAM.bits(),
            format: StreamFormatWire {
                rate: 44_100,
                channels: 2,
                sample_format: 3,
                clock: ClockWire {
                    kind: 0,
                    shares_mclk: false,
                },
            },
            icon_name: String::new(),
            default_mix: mix.as_u8(),
        }
    }

    /// cast, bluetooth, radio (all exclusive) and chime (parallel).
    fn registry_with(config: DaemonConfig) -> Registry {
        let mut registry = Registry::new(config);
        let sources = [
            ("cast", "cast0", MixMode::Exclusive),
            ("bluetooth", "bt0", MixMode::Exclusive),
            ("radio", "radio6", MixMode::Exclusive),
            ("chime", "doorbell", MixMode::Parallel),
        ];
        for (plugin, source, mix) in sources {
            let id = PluginId::new(plugin);
            registry.add_plugin(RegisteredPlugin {
                id: id.clone(),
                role: PluginRole::SOURCE,
                bus_name: id.bus_name(),
            });
            registry.set_sources(&id, vec![descriptor(source, mix)]);
        }
        registry
    }

    fn registry() -> Registry {
        registry_with(DaemonConfig::default())
    }

    fn granted(routing: Routing) -> Grant {
        match routing {
            Routing::Grant(grant) => grant,
            Routing::Deny(denial) => panic!("expected a grant, got {denial:?}"),
        }
    }

    // --- default policy: last activation wins ---

    #[test]
    fn a_plugin_starting_takes_the_path_and_stops_the_previous_source() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("radio6"));

        // a cast starts playing on the user's phone.
        let grant = granted(registry.activate_by_plugin(&SourceId::new("cast0")));
        assert_eq!(grant.source, SourceId::new("cast0"));
        assert_eq!(grant.stop, vec![SourceId::new("radio6")]);
        assert!(grant.changed);
        assert_eq!(registry.active(), Some(&SourceId::new("cast0")));
    }

    #[test]
    fn bluetooth_connecting_displaces_cast_and_vice_versa() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("cast0"));

        let grant = granted(registry.activate_by_plugin(&SourceId::new("bt0")));
        assert_eq!(grant.stop, vec![SourceId::new("cast0")]);

        let grant = granted(registry.activate_by_plugin(&SourceId::new("cast0")));
        assert_eq!(
            grant.stop,
            vec![SourceId::new("bt0")],
            "last activation wins in both directions; nothing is sticky"
        );
    }

    #[test]
    fn nothing_is_ever_refused_under_the_default_policy() {
        let mut registry = registry();
        for source in ["radio6", "bt0", "cast0", "radio6"] {
            assert!(matches!(
                registry.activate_by_plugin(&SourceId::new(source)),
                Routing::Grant(_)
            ));
        }
    }

    #[test]
    fn an_unknown_source_is_still_refused() {
        let mut registry = registry();
        assert_eq!(
            registry.activate_by_user(&SourceId::new("nope")),
            Routing::Deny(Denial::UnknownSource)
        );
    }

    // --- activation cause ---

    #[test]
    fn a_button_press_asks_the_plugin_to_start_playing() {
        let mut registry = registry();
        let grant = granted(registry.activate_by_user(&SourceId::new("cast0")));

        assert_eq!(grant.cause, ActivationCause::UserSelected);
        assert!(
            grant.should_request_playback(),
            "the plugin must be told to press play on its backend"
        );
    }

    #[test]
    fn a_plugin_that_started_on_its_own_is_not_sent_a_play_command() {
        let mut registry = registry();
        let grant = granted(registry.activate_by_plugin(&SourceId::new("bt0")));

        assert_eq!(grant.cause, ActivationCause::PluginInitiated);
        assert!(
            !grant.should_request_playback(),
            "it is already playing; a redundant play command can confuse a backend"
        );
    }

    #[test]
    fn reselecting_the_active_source_replays_without_relinking() {
        let mut registry = registry();
        registry.activate_by_user(&SourceId::new("cast0"));

        let grant = granted(registry.activate_by_user(&SourceId::new("cast0")));
        assert!(!grant.changed, "the graph is already correct");
        assert!(
            grant.stop.is_empty(),
            "a source must not be asked to stop itself"
        );
        assert!(
            grant.should_request_playback(),
            "but pressing play on a paused source must still start it"
        );
    }

    // --- parallel sources ---

    #[test]
    fn a_parallel_source_joins_without_stopping_the_music() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("cast0"));

        let grant = granted(registry.activate_by_plugin(&SourceId::new("doorbell")));
        assert_eq!(grant.mix, MixMode::Parallel);
        assert!(grant.stop.is_empty());
        assert_eq!(
            registry.active(),
            Some(&SourceId::new("cast0")),
            "the exclusive source keeps the path"
        );
        assert_eq!(registry.parallel(), vec![SourceId::new("doorbell")]);
    }

    #[test]
    fn a_parallel_source_is_not_stopped_when_the_music_changes() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("doorbell"));
        registry.activate_by_plugin(&SourceId::new("cast0"));

        let grant = granted(registry.activate_by_plugin(&SourceId::new("bt0")));
        assert_eq!(grant.stop, vec![SourceId::new("cast0")]);
        assert!(
            registry.parallel().contains(&SourceId::new("doorbell")),
            "a chime is not the music and must survive a source switch"
        );
        assert_eq!(registry.audible().len(), 2);
    }

    #[test]
    fn activating_a_parallel_source_twice_is_idempotent() {
        let mut registry = registry();
        assert!(granted(registry.activate_by_plugin(&SourceId::new("doorbell"))).changed);
        assert!(!granted(registry.activate_by_plugin(&SourceId::new("doorbell"))).changed);
        assert_eq!(registry.parallel().len(), 1);
    }

    #[test]
    fn config_can_make_an_ordinary_plugin_parallel() {
        let config: DaemonConfig = toml::from_str("[plugins.radio]\nmix = \"parallel\"").unwrap();
        let mut registry = registry_with(config);

        registry.activate_by_plugin(&SourceId::new("cast0"));
        let grant = granted(registry.activate_by_plugin(&SourceId::new("radio6")));

        assert_eq!(grant.mix, MixMode::Parallel);
        assert!(grant.stop.is_empty());
        assert_eq!(registry.audible().len(), 2);
    }

    #[test]
    fn config_can_refuse_a_plugins_request_to_be_parallel() {
        let config: DaemonConfig = toml::from_str("[plugins.chime]\nmix = \"exclusive\"").unwrap();
        let mut registry = registry_with(config);

        registry.activate_by_plugin(&SourceId::new("cast0"));
        let grant = granted(registry.activate_by_plugin(&SourceId::new("doorbell")));

        assert_eq!(grant.mix, MixMode::Exclusive);
        assert_eq!(grant.stop, vec![SourceId::new("cast0")]);
    }

    // --- crossfade ---

    #[test]
    fn every_transition_carries_the_default_half_second_fade() {
        let mut registry = registry();
        let grant = granted(registry.activate_by_plugin(&SourceId::new("cast0")));
        assert_eq!(grant.crossfade, Duration::from_millis(500));
    }

    #[test]
    fn a_plugin_can_shorten_its_own_transition() {
        let config: DaemonConfig = toml::from_str("[plugins.chime]\ncrossfade_ms = 50").unwrap();
        let mut registry = registry_with(config);

        assert_eq!(
            granted(registry.activate_by_plugin(&SourceId::new("doorbell"))).crossfade,
            Duration::from_millis(50)
        );
        assert_eq!(
            granted(registry.activate_by_plugin(&SourceId::new("cast0"))).crossfade,
            Duration::from_millis(500),
            "other plugins keep the global default"
        );
    }

    #[test]
    fn stopping_reports_the_sources_own_fade_out() {
        let config: DaemonConfig = toml::from_str("[plugins.chime]\ncrossfade_ms = 50").unwrap();
        let mut registry = registry_with(config);
        registry.activate_by_plugin(&SourceId::new("doorbell"));

        assert_eq!(
            registry.deactivate(&SourceId::new("doorbell")),
            Some(Duration::from_millis(50))
        );
        assert!(registry.parallel().is_empty());
    }

    #[test]
    fn deactivating_something_inaudible_reports_nothing() {
        let mut registry = registry();
        assert_eq!(registry.deactivate(&SourceId::new("bt0")), None);
    }

    #[test]
    fn deactivate_all_clears_both_sets() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("cast0"));
        registry.activate_by_plugin(&SourceId::new("doorbell"));

        let stopped = registry.deactivate_all();
        assert_eq!(stopped.len(), 2);
        assert!(registry.active().is_none());
        assert!(registry.parallel().is_empty());
    }

    // --- optional priority policy ---

    fn priority_registry(extra: &str) -> Registry {
        let text = format!(
            "[routing]\npolicy = \"priority\"\n{extra}\n\
             [plugins.bluetooth]\npriority = 100\n\
             [plugins.radio]\npriority = 50\n\
             [plugins.cast]\npriority = 10\n"
        );
        registry_with(toml::from_str(&text).unwrap())
    }

    #[test]
    fn under_priority_a_lower_ranked_plugin_is_refused() {
        let mut registry = priority_registry("");
        registry.activate_by_plugin(&SourceId::new("bt0"));

        assert_eq!(
            registry.activate_by_plugin(&SourceId::new("cast0")),
            Routing::Deny(Denial::Outranked)
        );
        assert_eq!(registry.active(), Some(&SourceId::new("bt0")));
    }

    #[test]
    fn under_priority_a_higher_ranked_plugin_preempts() {
        let mut registry = priority_registry("");
        registry.activate_by_plugin(&SourceId::new("cast0"));

        let grant = granted(registry.activate_by_plugin(&SourceId::new("bt0")));
        assert_eq!(grant.stop, vec![SourceId::new("cast0")]);
    }

    #[test]
    fn under_priority_a_user_choice_still_resists_a_higher_ranked_device() {
        let mut registry = priority_registry("");
        registry.activate_by_user(&SourceId::new("radio6"));

        assert_eq!(
            registry.activate_by_plugin(&SourceId::new("bt0")),
            Routing::Deny(Denial::UserChoiceProtected),
            "the denial names the bonus, since that is the dial to turn"
        );
    }

    #[test]
    fn a_zero_bonus_lets_devices_preempt_a_user_choice() {
        let mut registry = priority_registry("user_choice_bonus = 0");
        registry.activate_by_user(&SourceId::new("radio6"));

        let grant = granted(registry.activate_by_plugin(&SourceId::new("bt0")));
        assert_eq!(grant.stop, vec![SourceId::new("radio6")]);
    }

    #[test]
    fn disabling_preemption_blocks_plugins_but_never_the_user() {
        let mut registry = priority_registry("allow_preemption = false");
        registry.activate_by_plugin(&SourceId::new("cast0"));

        assert_eq!(
            registry.activate_by_plugin(&SourceId::new("bt0")),
            Routing::Deny(Denial::PreemptionDisabled)
        );
        assert_eq!(
            granted(registry.activate_by_user(&SourceId::new("bt0"))).stop,
            vec![SourceId::new("cast0")],
            "a person pressing a button is never refused"
        );
    }

    #[test]
    fn priority_never_applies_to_parallel_sources() {
        // A chime has no priority entry, so it would lose on rank — but rank
        // is irrelevant to something that contends for nothing.
        let mut registry = priority_registry("");
        registry.activate_by_plugin(&SourceId::new("bt0"));

        let grant = granted(registry.activate_by_plugin(&SourceId::new("doorbell")));
        assert!(grant.stop.is_empty());
        assert_eq!(registry.active(), Some(&SourceId::new("bt0")));
    }

    // --- lifecycle ---

    #[test]
    fn a_vanishing_plugin_releases_the_path() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("bt0"));
        registry.remove_plugin(&PluginId::new("bluetooth"));

        assert!(registry.active().is_none());
        assert!(registry.source(&SourceId::new("bt0")).is_none());
        assert_eq!(registry.descriptors().len(), 3);
    }

    #[test]
    fn a_vanishing_parallel_source_leaves_the_mix() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("doorbell"));
        registry.set_sources(&PluginId::new("chime"), vec![]);

        assert!(registry.parallel().is_empty());
    }

    #[test]
    fn a_refresh_keeps_the_node_of_a_source_that_stays() {
        let mut registry = registry();
        assert!(registry.set_node(&SourceId::new("bt0"), 42));
        registry.set_sources(
            &PluginId::new("bluetooth"),
            vec![descriptor("bt0", MixMode::Exclusive)],
        );
        assert_eq!(
            registry.source(&SourceId::new("bt0")).unwrap().node_id,
            Some(42),
        );

        registry.set_sources(&PluginId::new("bluetooth"), vec![]);
        registry.set_sources(
            &PluginId::new("bluetooth"),
            vec![descriptor("bt0", MixMode::Exclusive)],
        );
        assert_eq!(
            registry.source(&SourceId::new("bt0")).unwrap().node_id,
            None,
            "a source that is new again has not created its node yet"
        );
    }

    #[test]
    fn a_node_cannot_be_recorded_for_an_unknown_source() {
        let mut registry = registry();
        assert!(!registry.set_node(&SourceId::new("ghost"), 7));
    }

    #[test]
    fn a_source_reconfigured_exclusive_does_not_linger_in_the_parallel_set() {
        let mut registry = registry();
        registry.activate_by_plugin(&SourceId::new("doorbell"));
        assert_eq!(registry.parallel().len(), 1);

        // Same registry, chime now forced exclusive.
        let config: DaemonConfig = toml::from_str("[plugins.chime]\nmix = \"exclusive\"").unwrap();
        registry.config = config;

        let grant = granted(registry.activate_by_plugin(&SourceId::new("doorbell")));
        assert_eq!(grant.mix, MixMode::Exclusive);
        assert!(
            registry.parallel().is_empty(),
            "otherwise it would be counted audible twice"
        );
        assert_eq!(registry.active(), Some(&SourceId::new("doorbell")));
    }
}
