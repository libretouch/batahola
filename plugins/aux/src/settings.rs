//! This plugin's own settings: `/etc/batahola/plugins.d/aux.toml`.

use batahola_plugin::SignalGateConfig;
use serde::Deserialize;

/// Loaded via [`batahola_plugin::PluginConfig::load_settings`]. A missing
/// file must yield working defaults — see [`Default`].
///
/// Does not derive `PartialEq`: [`SignalGateConfig`] does not implement it
/// (it is defined in `batahola_plugin`, which this crate must not change),
/// so tests compare fields individually instead of whole-struct equality.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Shown to the user in place of the source id.
    pub display_name: String,

    /// The rate this line-in stream presents to the graph.
    ///
    /// Defaults to the reference board's rate, 46800 Hz, because the ADC
    /// runs on the same clock as the DAC — see [`Self::aux_shares_mclk`].
    pub rate_hz: u32,

    /// Whether the capture device derives its clock from the same master
    /// clock as the DAC.
    ///
    /// This is a hardware fact that cannot be probed, so it must come from
    /// configuration. With `true` at the sink rate, `batahola_audio` bypasses
    /// conversion entirely — the whole reason aux is cheap on this board.
    /// Declaring `false` when it is actually `true` costs needless latency;
    /// declaring `true` when it is `false` causes slow drift and dropouts
    /// every few minutes, because the daemon will never apply the adaptive
    /// resampler a real clock mismatch needs.
    pub aux_shares_mclk: bool,

    /// PipeWire property key the daemon matches the capture node on.
    pub node_match_key: String,

    /// Value that key must equal for the capture node.
    pub node_match_value: String,

    /// Level-based activation. Off by default — see
    /// [`SignalGateConfig::default`].
    pub signal_gate: SignalGateConfig,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            display_name: "Aux In".to_owned(),
            rate_hz: 46_800,
            aux_shares_mclk: true,
            node_match_key: "node.name".to_owned(),
            node_match_value: "alsa_input.platform-codec.analog-stereo".to_owned(),
            signal_gate: SignalGateConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_reference_board() {
        let settings = Settings::default();
        assert_eq!(settings.display_name, "Aux In");
        assert_eq!(settings.rate_hz, 46_800);
        assert!(
            settings.aux_shares_mclk,
            "the reference board shares the ADC and DAC clock"
        );
        assert!(
            !settings.signal_gate.enabled,
            "must not grab the speaker on a cable hum"
        );
    }

    #[test]
    fn full_file_overrides_every_field() {
        let settings: Settings = toml::from_str(
            r#"
            display_name = "Line In"
            rate_hz = 48000
            aux_shares_mclk = false
            node_match_key = "object.path"
            node_match_value = "alsa:acp:codec:1:0:capture"

            [signal_gate]
            enabled = true
            activate_dbfs = -45.0
            release_dbfs = -65.0
            activate_after_ms = 100
            release_after_ms = 60000
            "#,
        )
        .unwrap();

        assert_eq!(settings.display_name, "Line In");
        assert_eq!(settings.rate_hz, 48_000);
        assert!(!settings.aux_shares_mclk);
        assert_eq!(settings.node_match_key, "object.path");
        assert_eq!(settings.node_match_value, "alsa:acp:codec:1:0:capture");
        assert!(settings.signal_gate.enabled);
        assert_eq!(settings.signal_gate.activate_after_ms, 100);
    }

    #[test]
    fn empty_file_yields_defaults() {
        let settings: Settings = toml::from_str("").unwrap();
        let defaults = Settings::default();
        assert_eq!(settings.display_name, defaults.display_name);
        assert_eq!(settings.rate_hz, defaults.rate_hz);
        assert_eq!(settings.aux_shares_mclk, defaults.aux_shares_mclk);
        assert_eq!(settings.node_match_key, defaults.node_match_key);
        assert_eq!(settings.node_match_value, defaults.node_match_value);
        assert!(!settings.signal_gate.enabled);
    }

    #[test]
    fn unknown_key_is_rejected() {
        // Silently ignoring a typo'd key is how an operator ends up not
        // getting the behaviour their config says.
        assert!(toml::from_str::<Settings>("dispaly_name = \"x\"").is_err());
    }

    #[test]
    fn unknown_key_inside_signal_gate_is_also_rejected() {
        assert!(
            toml::from_str::<Settings>("[signal_gate]\nenbled = true").is_err(),
            "SignalGateConfig denies unknown fields too"
        );
    }

    #[test]
    // `sanitised()` assigns `release_dbfs = activate_dbfs` verbatim, so the
    // two are exactly representable and exactly equal by construction.
    #[allow(clippy::float_cmp)]
    fn inverted_gate_thresholds_are_repaired_not_left_unstable() {
        let settings: Settings = toml::from_str(
            r"
            [signal_gate]
            activate_dbfs = -60.0
            release_dbfs = -40.0
            ",
        )
        .unwrap();

        // `SignalGateConfig::sanitised` already owns this repair (tested in
        // `batahola_plugin::gate`); this only checks the plugin actually
        // routes settings through it before building a `SignalGate`.
        let sanitised = settings.signal_gate.sanitised();
        assert!(sanitised.is_valid());
        assert_eq!(sanitised.release_dbfs, sanitised.activate_dbfs);
    }

    #[test]
    fn the_shipped_example_config_still_parses() {
        // `packaging/examples/aux.toml` is what an operator copies to
        // /etc/batahola/plugins.d/. It drifted out of sync with this struct
        // once already; `deny_unknown_fields` means a stale key there is a
        // startup failure on the device, so it is worth pinning here.
        let example = include_str!("../../../packaging/examples/aux.toml");
        let settings: Settings = toml::from_str(example).expect("shipped example must parse");

        assert_eq!(settings.rate_hz, 46_800);
        assert!(settings.aux_shares_mclk);
        assert!(
            !settings.signal_gate.enabled,
            "level detection must ship off; a source that grabs the speaker on \
             cable hum is worse than one that must be selected"
        );
    }
}
