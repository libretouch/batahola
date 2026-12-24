//! Daemon configuration, loaded from TOML.

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::Context as _;
use batahola_audio::{CrossfadeConfig, SinkConfig};
use batahola_core::{MixMode, PluginId, Volume};
use serde::{Deserialize, Serialize};

/// Default config location on an appliance.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/batahola/config.toml";

/// Directory of drop-in fragments merged over the main config.
///
/// This is how a third-party plugin package contributes its routing settings
/// without editing a file another package owns: it ships
/// `/etc/batahola/config.d/50-myplugin.toml` containing only its own
/// `[plugins.myplugin]` table. Fragments are applied in filename order, and a
/// later one wins key by key.
pub const DEFAULT_CONFIG_DIR: &str = "/etc/batahola/config.d";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub sink: SinkConfig,
    pub routing: RoutingConfig,
    pub volume: VolumeConfig,
    /// Per-plugin overrides, keyed by plugin id.
    pub plugins: BTreeMap<String, PluginConfig>,
}

/// The system volume: where it starts, and who renders a source's own.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VolumeConfig {
    /// Volume when nothing was saved yet, `0.0..=1.0`.
    pub default: f32,
    /// At startup the saved volume is clamped into
    /// `startup_min..=startup_max`, so a device left at full volume does not
    /// come back at full volume, and one left near silence is audible.
    pub startup_min: f32,
    pub startup_max: f32,
    /// Render the volume of a source that owns its volume (a phone with
    /// absolute volume) at the speaker, through the sink's volume law,
    /// instead of leaving the speaker at full level for the source to
    /// attenuate itself.
    ///
    /// The source's volume then *is* the system volume: kept, restored on
    /// the next source, and still sent back to the source so its slider
    /// follows. Only correct when nothing else applies that volume -- for
    /// Bluetooth, the session manager must not apply AVRCP volume to the node.
    pub render_source_volume: bool,
}

impl Default for VolumeConfig {
    fn default() -> Self {
        Self {
            default: 0.5,
            startup_min: 0.0,
            startup_max: 1.0,
            render_source_volume: false,
        }
    }
}

impl VolumeConfig {
    /// The volume to start at, given what was saved.
    pub fn startup_volume(&self, saved: Option<Volume>) -> anyhow::Result<Volume> {
        let in_range = |v: f32| v.is_finite() && (0.0..=1.0).contains(&v);
        anyhow::ensure!(
            in_range(self.default) && in_range(self.startup_min) && in_range(self.startup_max),
            "volume.default, startup_min and startup_max must lie in 0.0..=1.0"
        );
        anyhow::ensure!(
            self.startup_min <= self.startup_max,
            "volume.startup_min must not exceed startup_max"
        );
        let wanted = saved.map_or(self.default, Volume::get);
        Ok(Volume::saturating(
            wanted.clamp(self.startup_min, self.startup_max),
        ))
    }
}

impl DaemonConfig {
    /// Load `path`, then merge every `*.toml` in `dropin_dir` over it in
    /// filename order.
    ///
    /// A missing main file, a missing drop-in directory, and a directory with
    /// no fragments are all normal — on first boot none of them exist, and on
    /// a device where only plugin packages are installed there may be
    /// fragments but no main file.
    ///
    /// A *malformed* file is an error, wherever it came from. Booting with a
    /// silently defaulted sink rate on hardware that needs another produces
    /// pitch-shifted audio, which is far more confusing than a refusal to
    /// start.
    pub fn load_with_dropins(path: &Path, dropin_dir: Option<&Path>) -> anyhow::Result<Self> {
        let mut merged = read_table(path)?.unwrap_or_default();

        for fragment in dropin_files(dropin_dir)? {
            let Some(table) = read_table(&fragment)? else {
                continue;
            };
            tracing::debug!(path = %fragment.display(), "merging config fragment");
            merge_tables(&mut merged, table);
        }

        // Deserialise once, at the end, so `deny_unknown_fields` sees the
        // whole picture rather than rejecting a fragment for being partial.
        Ok(toml::Table::try_into(merged)?)
    }
}

/// Read a TOML file, or `None` if it does not exist.
fn read_table(path: &Path) -> anyhow::Result<Option<toml::Table>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(
            text.parse::<toml::Table>()
                .with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(path = %path.display(), "no such config file");
            Ok(None)
        }
        Err(err) => Err(anyhow::Error::from(err).context(format!("reading {}", path.display()))),
    }
}

/// `*.toml` in `dir`, sorted by filename so ordering is deterministic.
fn dropin_files(dir: Option<&Path>) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let Some(dir) = dir else {
        return Ok(Vec::new());
    };

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(anyhow::Error::from(err).context(format!("reading {}", dir.display())));
        }
    };

    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    files.sort();
    Ok(files)
}

/// Recursively merge `overlay` into `base`.
///
/// Tables merge key by key; anything else replaces. This is what lets a
/// fragment set one field of `[sink]` without having to restate the rest.
fn merge_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(incoming)) => {
                merge_tables(existing, incoming);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// How the daemon decides who holds the audio path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutingPolicy {
    /// Whoever activates most recently takes the path, and the previous
    /// exclusive source is stopped.
    ///
    /// The default, and what a speaker should do: starting a cast from your
    /// phone means you want the cast, and connecting over Bluetooth means you
    /// want Bluetooth. Nobody expects to be told their speaker is busy.
    #[default]
    LastWins,

    /// Rank sources and let the higher one win, refusing claims that would
    /// interrupt something more important.
    ///
    /// For installations that want a source to be hard to displace — a shop
    /// playing a fixed stream that a customer's phone must not hijack.
    Priority,
}

/// Routing and transition behaviour.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    pub policy: RoutingPolicy,

    /// Transition length in milliseconds, and the ramp shape.
    ///
    /// Applies to every change of source: replacing one exclusive source with
    /// another, a parallel source joining or leaving, and starting or stopping
    /// from silence.
    pub crossfade: CrossfadeConfig,

    /// Whether a source fades in while the one it replaces fades out.
    ///
    /// Both are decoded, converted and mixed meanwhile. Off, the new one waits
    /// until the old one is gone, for devices that cannot keep up with two.
    pub overlap: bool,

    // --- Used only when `policy = "priority"` ---
    /// Priority for a plugin with no entry of its own.
    pub default_priority: u32,

    /// Priority by source id, overriding the owning plugin's value.
    pub source_priority: BTreeMap<String, u32>,

    /// Added to the current source's priority when a *human* chose it.
    ///
    /// The dial for how rude auto-connecting devices may be: `0` lets them
    /// preempt purely on priority, a large value makes a human selection
    /// effectively absolute.
    pub user_choice_bonus: u32,

    /// Whether plugins may take the path from an active source at all.
    ///
    /// Explicit activation from a control surface is unaffected — a person
    /// pressing a button is never refused.
    pub allow_preemption: bool,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            policy: RoutingPolicy::default(),
            crossfade: CrossfadeConfig::default(),
            overlap: true,
            default_priority: 50,
            source_priority: BTreeMap::new(),
            user_choice_bonus: 100,
            allow_preemption: true,
        }
    }
}

/// Per-plugin overrides.
///
/// Every field is optional; `None` means "use the global default, or what the
/// plugin asked for".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginConfig {
    /// Force this plugin's sources exclusive or parallel.
    ///
    /// Unset honours the plugin's own request. Setting `parallel` makes the
    /// plugin's audio always part of the mix: it never stops another source
    /// and is never stopped by one.
    pub mix: Option<MixMode>,

    /// Transition length for this plugin, overriding `routing.crossfade`.
    ///
    /// A chime wants a short fade or none at all; a music source wants the
    /// full half second.
    pub crossfade_ms: Option<u64>,

    /// Priority under `policy = "priority"`. Ignored under `last-wins`.
    pub priority: Option<u32>,
}

impl DaemonConfig {
    fn plugin(&self, plugin: &PluginId) -> Option<&PluginConfig> {
        self.plugins.get(plugin.as_str())
    }

    /// The mix mode for a source, given what its plugin asked for.
    ///
    /// Configuration wins over the plugin's request, so an operator can make
    /// any plugin parallel without its cooperation.
    #[must_use]
    pub fn mix_for(&self, plugin: &PluginId, requested: MixMode) -> MixMode {
        self.plugin(plugin)
            .and_then(|config| config.mix)
            .unwrap_or(requested)
    }

    /// The crossfade to use when a source of this plugin starts or stops.
    #[must_use]
    pub fn crossfade_for(&self, plugin: &PluginId) -> CrossfadeConfig {
        let mut crossfade = self.routing.crossfade;
        if let Some(ms) = self.plugin(plugin).and_then(|config| config.crossfade_ms) {
            crossfade.duration_ms = ms;
        }
        crossfade
    }

    /// Transition length for this plugin.
    #[must_use]
    pub fn crossfade_duration_for(&self, plugin: &PluginId) -> Duration {
        self.crossfade_for(plugin).duration()
    }

    /// Priority of a source under `policy = "priority"`.
    #[must_use]
    pub fn priority_for_source(&self, plugin: &PluginId, source: &str) -> u32 {
        self.routing
            .source_priority
            .get(source)
            .copied()
            .unwrap_or_else(|| self.priority_for(plugin))
    }

    /// Priority of a plugin under `policy = "priority"`.
    #[must_use]
    pub fn priority_for(&self, plugin: &PluginId) -> u32 {
        self.plugin(plugin)
            .and_then(|config| config.priority)
            .unwrap_or(self.routing.default_priority)
    }
}

#[cfg(test)]
mod tests {
    use batahola_audio::CrossfadeCurve;

    use super::*;

    #[test]
    fn the_startup_volume_is_the_saved_one_clamped() {
        let config = VolumeConfig {
            default: 0.3,
            startup_min: 0.1,
            startup_max: 0.7,
            render_source_volume: true,
        };
        let v = |x: f32| Volume::new(x).unwrap();
        assert!((config.startup_volume(None).unwrap().get() - 0.3).abs() < 1e-6);
        assert!((config.startup_volume(Some(v(0.5))).unwrap().get() - 0.5).abs() < 1e-6);
        assert!((config.startup_volume(Some(v(0.95))).unwrap().get() - 0.7).abs() < 1e-6);
        assert!((config.startup_volume(Some(v(0.02))).unwrap().get() - 0.1).abs() < 1e-6);
    }

    #[test]
    fn an_inconsistent_startup_range_is_rejected() {
        let config = VolumeConfig {
            startup_min: 0.8,
            startup_max: 0.2,
            ..VolumeConfig::default()
        };
        assert!(config.startup_volume(None).is_err());
    }

    #[test]
    fn missing_config_file_yields_defaults() {
        let config =
            DaemonConfig::load_with_dropins(Path::new("/nonexistent/batahola.toml"), None).unwrap();
        assert_eq!(config.sink.rate_hz, 46_800);
        assert_eq!(config.routing.policy, RoutingPolicy::LastWins);
        assert_eq!(
            config.routing.crossfade.duration_ms,
            batahola_audio::crossfade::DEFAULT_CROSSFADE_MS
        );
    }

    #[test]
    fn the_default_policy_is_last_wins_with_a_half_second_equal_power_fade() {
        let config = DaemonConfig::default();
        assert_eq!(config.routing.policy, RoutingPolicy::LastWins);
        assert_eq!(
            config.crossfade_duration_for(&PluginId::new("anything")),
            Duration::from_millis(500)
        );
        assert_eq!(config.routing.crossfade.curve, CrossfadeCurve::EqualPower);
    }

    #[test]
    fn a_plugin_defaults_to_the_mix_mode_it_asked_for() {
        let config = DaemonConfig::default();
        let chime = PluginId::new("chime");
        assert_eq!(config.mix_for(&chime, MixMode::Parallel), MixMode::Parallel);
        assert_eq!(
            config.mix_for(&PluginId::new("cast"), MixMode::Exclusive),
            MixMode::Exclusive
        );
    }

    #[test]
    fn configuration_overrides_what_the_plugin_asked_for() {
        let text = r#"
            [plugins.tts]
            mix = "parallel"

            [plugins.chime]
            mix = "exclusive"
        "#;
        let config: DaemonConfig = toml::from_str(text).unwrap();

        assert_eq!(
            config.mix_for(&PluginId::new("tts"), MixMode::Exclusive),
            MixMode::Parallel,
            "an operator can make any plugin parallel without its cooperation"
        );
        assert_eq!(
            config.mix_for(&PluginId::new("chime"), MixMode::Parallel),
            MixMode::Exclusive,
            "and can equally refuse a plugin's request to be parallel"
        );
    }

    #[test]
    fn a_plugin_can_override_the_crossfade_length_only() {
        let text = r#"
            [routing.crossfade]
            duration_ms = 800
            curve = "linear"

            [plugins.chime]
            crossfade_ms = 0
        "#;
        let config: DaemonConfig = toml::from_str(text).unwrap();

        assert_eq!(
            config.crossfade_duration_for(&PluginId::new("cast")),
            Duration::from_millis(800)
        );

        let chime = config.crossfade_for(&PluginId::new("chime"));
        assert!(chime.is_instant());
        assert_eq!(
            chime.curve,
            CrossfadeCurve::Linear,
            "the curve is still global"
        );
    }

    #[test]
    fn priority_settings_live_on_the_plugin_entry() {
        let text = r#"
            [routing]
            policy = "priority"
            default_priority = 40

            [plugins.bluetooth]
            priority = 100

            [routing.source_priority]
            bt_kitchen_phone = 5
        "#;
        let config: DaemonConfig = toml::from_str(text).unwrap();
        let bluetooth = PluginId::new("bluetooth");

        assert_eq!(config.routing.policy, RoutingPolicy::Priority);
        assert_eq!(config.priority_for(&bluetooth), 100);
        assert_eq!(config.priority_for(&PluginId::new("upnp")), 40);
        assert_eq!(
            config.priority_for_source(&bluetooth, "bt_kitchen_phone"),
            5,
            "one badly behaved phone can be demoted without demoting bluetooth"
        );
    }

    #[test]
    fn a_misspelled_key_is_rejected() {
        // `deny_unknown_fields` throughout: a typo would otherwise leave the
        // policy silently at its defaults.
        assert!(toml::from_str::<DaemonConfig>("[routing]\npolciy = \"priority\"").is_err());
        assert!(toml::from_str::<DaemonConfig>("[plugins.aux]\nmixx = \"parallel\"").is_err());
    }

    #[test]
    fn an_empty_config_is_valid() {
        let config: DaemonConfig = toml::from_str("").unwrap();
        assert_eq!(config.routing.default_priority, 50);
        assert!(config.plugins.is_empty());
    }

    // --- drop-in fragments, the third-party packaging path ---

    /// A throwaway directory tree; removed on drop.
    struct TempTree(std::path::PathBuf);

    impl TempTree {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "batahola-test-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join("config.d")).unwrap();
            Self(path)
        }

        fn main(&self) -> std::path::PathBuf {
            self.0.join("config.toml")
        }

        fn dropins(&self) -> std::path::PathBuf {
            self.0.join("config.d")
        }

        fn write_main(&self, text: &str) {
            std::fs::write(self.main(), text).unwrap();
        }

        fn write_dropin(&self, name: &str, text: &str) {
            std::fs::write(self.dropins().join(name), text).unwrap();
        }

        fn load(&self) -> anyhow::Result<DaemonConfig> {
            DaemonConfig::load_with_dropins(&self.main(), Some(&self.dropins()))
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_third_party_fragment_adds_its_plugin_without_touching_the_main_file() {
        let tree = TempTree::new("thirdparty");
        tree.write_main("[sink]\nrate_hz = 46800\n\n[plugins.cast]\npriority = 90\n");
        tree.write_dropin(
            "50-acme-radio.toml",
            "[plugins.acme_radio]\nmix = \"parallel\"\ncrossfade_ms = 100\n",
        );

        let config = tree.load().unwrap();
        let acme = PluginId::new("acme_radio");

        assert_eq!(config.mix_for(&acme, MixMode::Exclusive), MixMode::Parallel);
        assert_eq!(
            config.crossfade_duration_for(&acme),
            Duration::from_millis(100)
        );
        assert_eq!(
            config.priority_for(&PluginId::new("cast")),
            90,
            "the main file's settings survive"
        );
        assert_eq!(config.sink.rate_hz, 46_800);
    }

    #[test]
    fn a_fragment_overrides_one_field_without_restating_the_section() {
        let tree = TempTree::new("partial");
        tree.write_main("[sink]\nrate_hz = 46800\ndevice = \"hw:CARD=speaker\"\n");
        tree.write_dropin("10-rate.toml", "[sink]\nrate_hz = 48000\n");

        let config = tree.load().unwrap();
        assert_eq!(config.sink.rate_hz, 48_000);
        assert_eq!(
            config.sink.device, "hw:CARD=speaker",
            "a deep merge must not drop sibling keys"
        );
    }

    #[test]
    fn fragments_apply_in_filename_order() {
        let tree = TempTree::new("ordering");
        tree.write_main("");
        tree.write_dropin("10-first.toml", "[routing]\ncrossfade.duration_ms = 100\n");
        tree.write_dropin("90-last.toml", "[routing]\ncrossfade.duration_ms = 900\n");

        assert_eq!(tree.load().unwrap().routing.crossfade.duration_ms, 900);
    }

    #[test]
    fn non_toml_files_in_the_dropin_directory_are_ignored() {
        // Editor backups and package manager leftovers must not break boot.
        let tree = TempTree::new("noise");
        tree.write_main("");
        tree.write_dropin("50-plugin.toml", "[plugins.acme]\npriority = 7\n");
        tree.write_dropin("50-plugin.toml.rpmsave", "this is not toml at all {{{");
        tree.write_dropin("README", "notes");

        let config = tree.load().unwrap();
        assert_eq!(config.priority_for(&PluginId::new("acme")), 7);
    }

    #[test]
    fn a_missing_main_file_still_picks_up_fragments() {
        // The expected state on a device where only plugin packages are
        // installed and nobody has written a main config.
        let tree = TempTree::new("nomain");
        tree.write_dropin("50-acme.toml", "[plugins.acme]\nmix = \"parallel\"\n");

        let config = tree.load().unwrap();
        assert_eq!(
            config.mix_for(&PluginId::new("acme"), MixMode::Exclusive),
            MixMode::Parallel
        );
        assert_eq!(config.sink.rate_hz, 46_800, "defaults elsewhere");
    }

    #[test]
    fn a_malformed_fragment_is_an_error_not_a_silent_skip() {
        let tree = TempTree::new("malformed");
        tree.write_main("");
        tree.write_dropin("50-broken.toml", "[plugins.acme\nmix =");

        let err = tree.load().unwrap_err();
        assert!(
            format!("{err:#}").contains("50-broken.toml"),
            "the message must name the offending file: {err:#}"
        );
    }

    #[test]
    fn a_fragment_with_an_unknown_key_is_rejected() {
        let tree = TempTree::new("unknownkey");
        tree.write_main("");
        tree.write_dropin("50-typo.toml", "[plugins.acme]\nmixx = \"parallel\"\n");

        assert!(tree.load().is_err());
    }

    #[test]
    fn a_missing_dropin_directory_is_fine() {
        let config =
            DaemonConfig::load_with_dropins(Path::new("/nonexistent/config.toml"), None).unwrap();
        assert_eq!(config.routing.policy, RoutingPolicy::LastWins);
    }
}
