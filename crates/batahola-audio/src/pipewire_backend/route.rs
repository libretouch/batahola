//! Hardware volume, set through the device's `Route` param.
//!
//! Setting `channelVolumes` in a node's `Props` — which is what
//! [`super::gain`] builds — is *software* volume, and on a sink backed by an
//! ALSA device with a hardware mixer it does not survive: WirePlumber owns
//! that node's volume and mirrors it from the card's active route, so a third
//! party writing node Props is overwritten with no error and no log line.
//! Measured on the device: batahola's `Volume` property moved 0.3 -> 0.8
//! while the sink stayed at 0.56 and `amixer` stayed at 56%, and a single
//! `wpctl set-volume` moved both at once.
//!
//! So master volume goes where `wpctl` and `pactl` put it: `SPA_PARAM_Route`
//! on the *Device*, carrying an embedded Props object. That keeps attenuation
//! in the codec rather than in the samples — which matters on a 16-bit path,
//! where a digital -20 dB throws away three bits — and it is why the ALSA
//! mixer then agrees with what the speaker is actually doing.
//!
//! Per-stream gain (crossfades) still goes through node Props, and correctly
//! so: those are batahola's own stream nodes, which nothing else manages.

use pipewire::spa::pod::deserialize::PodDeserializer;
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{Object, Property, Value, ValueArray};
use pipewire::spa::sys as spa_sys;

/// Which route to write to, as named by the device itself.
///
/// Both numbers come back from `enum_params(Route)` and both are required on
/// the way in: `index` selects the route, `device` selects the one card
/// device within it. Guessing either produces a POD the daemon discards
/// silently, which is the failure mode this module exists to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteTarget {
    pub index: i32,
    pub device: i32,
}

/// Pull the output route out of one `Route` param.
///
/// Returns `None` for input routes and for anything that is not a well-formed
/// route object, so the caller can feed it every param the device enumerates
/// and keep what sticks.
#[must_use]
pub fn parse_output_route(bytes: &[u8]) -> Option<RouteTarget> {
    let (_, value) = PodDeserializer::deserialize_any_from(bytes).ok()?;
    let Value::Object(object) = value else {
        return None;
    };
    if object.type_ != spa_sys::SPA_TYPE_OBJECT_ParamRoute {
        return None;
    }

    let find = |key: u32| object.properties.iter().find(|p| p.key == key);
    let direction = match find(spa_sys::SPA_PARAM_ROUTE_direction)?.value {
        Value::Id(id) => id.0,
        Value::Int(value) => u32::try_from(value).ok()?,
        _ => return None,
    };
    if direction != spa_sys::SPA_DIRECTION_OUTPUT {
        return None;
    }

    let Value::Int(index) = find(spa_sys::SPA_PARAM_ROUTE_index)?.value else {
        return None;
    };
    let Value::Int(device) = find(spa_sys::SPA_PARAM_ROUTE_device)?.value else {
        return None;
    };
    Some(RouteTarget { index, device })
}

/// The volume a `Route` param currently carries: the first entry of its
/// props' `channelVolumes`, as linear amplitude.
///
/// Used to notice the session manager overwriting the level the daemon set,
/// so it can be put back.
#[must_use]
pub fn parse_route_volume(bytes: &[u8]) -> Option<f32> {
    let (_, value) = PodDeserializer::deserialize_any_from(bytes).ok()?;
    let Value::Object(object) = value else {
        return None;
    };
    let props = object
        .properties
        .iter()
        .find(|p| p.key == spa_sys::SPA_PARAM_ROUTE_props)?;
    let Value::Object(props) = &props.value else {
        return None;
    };
    let volumes = props
        .properties
        .iter()
        .find(|p| p.key == spa_sys::SPA_PROP_channelVolumes)?;
    match &volumes.value {
        Value::ValueArray(ValueArray::Float(values)) => values.first().copied(),
        _ => None,
    }
}

/// Whether a route reporting `current` has drifted from the `wanted` gain far
/// enough to be put back.
///
/// The route's volume lands on a hardware control with steps of roughly a
/// decibel, so the value read back after a write differs slightly from the
/// one written. Only a deviation larger than that counts; otherwise every
/// write would trigger another, forever.
#[must_use]
pub fn route_volume_drifted(wanted: f32, current: f32) -> bool {
    const TOLERANCE_DB: f32 = 2.0;
    const SILENT: f32 = 1e-5;
    if wanted <= SILENT || current <= SILENT {
        return (wanted <= SILENT) != (current <= SILENT);
    }
    (20.0 * (current / wanted).log10()).abs() > TOLERANCE_DB
}

/// Build the `Route` POD that sets `channelVolumes` on `target`.
///
/// `save = true` asks the session manager to remember the level across
/// restarts, which is what a speaker should do: the volume you left it at is
/// the volume it comes back at.
#[must_use]
pub fn route_volume_pod(target: RouteTarget, gain: f32, channels: usize) -> Vec<u8> {
    let gain = gain.clamp(0.0, 1.0);
    let channels = channels.max(1);

    let props = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Props,
        id: spa_sys::SPA_PARAM_Route,
        properties: vec![Property::new(
            spa_sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(vec![gain; channels])),
        )],
    };

    let route = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamRoute,
        id: spa_sys::SPA_PARAM_Route,
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_ROUTE_index, Value::Int(target.index)),
            Property::new(spa_sys::SPA_PARAM_ROUTE_device, Value::Int(target.device)),
            Property::new(spa_sys::SPA_PARAM_ROUTE_props, Value::Object(props)),
            Property::new(spa_sys::SPA_PARAM_ROUTE_save, Value::Bool(true)),
        ],
    };

    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(route))
        .expect("serializing a well-formed Route object cannot fail")
        .0
        .into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a Route param the way a device would announce one.
    fn announced_route(index: i32, device: i32, direction: u32) -> Vec<u8> {
        let object = Object {
            type_: spa_sys::SPA_TYPE_OBJECT_ParamRoute,
            id: spa_sys::SPA_PARAM_Route,
            properties: vec![
                Property::new(spa_sys::SPA_PARAM_ROUTE_index, Value::Int(index)),
                Property::new(spa_sys::SPA_PARAM_ROUTE_device, Value::Int(device)),
                Property::new(
                    spa_sys::SPA_PARAM_ROUTE_direction,
                    Value::Id(pipewire::spa::utils::Id(direction)),
                ),
            ],
        };
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
            .expect("valid pod")
            .0
            .into_inner()
    }

    fn route_props(bytes: &[u8]) -> (RouteTarget, Vec<f32>, bool) {
        let (_, value) = PodDeserializer::deserialize_any_from(bytes).expect("valid pod");
        let Value::Object(object) = value else {
            panic!("expected an object pod");
        };
        assert_eq!(object.type_, spa_sys::SPA_TYPE_OBJECT_ParamRoute);

        let find = |key: u32| {
            object
                .properties
                .iter()
                .find(|p| p.key == key)
                .map(|p| p.value.clone())
        };
        let Some(Value::Int(index)) = find(spa_sys::SPA_PARAM_ROUTE_index) else {
            panic!("no index");
        };
        let Some(Value::Int(device)) = find(spa_sys::SPA_PARAM_ROUTE_device) else {
            panic!("no device");
        };
        let Some(Value::Bool(save)) = find(spa_sys::SPA_PARAM_ROUTE_save) else {
            panic!("no save");
        };
        let Some(Value::Object(props)) = find(spa_sys::SPA_PARAM_ROUTE_props) else {
            panic!("no props");
        };
        let volumes = props
            .properties
            .iter()
            .find(|p| p.key == spa_sys::SPA_PROP_channelVolumes)
            .map(|p| match &p.value {
                Value::ValueArray(ValueArray::Float(values)) => values.clone(),
                other => panic!("expected a float array, got {other:?}"),
            })
            .expect("channelVolumes present");
        (RouteTarget { index, device }, volumes, save)
    }

    #[test]
    fn the_volume_written_into_a_route_reads_back() {
        let target = RouteTarget {
            index: 3,
            device: 1,
        };
        let bytes = route_volume_pod(target, 0.25, 2);
        let read = parse_route_volume(&bytes).expect("volume present");
        assert!((read - 0.25).abs() < 1e-6);
    }

    #[test]
    fn only_a_real_deviation_counts_as_drift() {
        // Hardware step rounding: well within tolerance.
        assert!(!route_volume_drifted(0.002, 0.00215));
        assert!(!route_volume_drifted(0.5, 0.45));
        // The session manager's own default replacing a low level.
        assert!(route_volume_drifted(0.002, 0.064));
        assert!(route_volume_drifted(0.002, 1.0));
        // Silence is only matched by silence.
        assert!(route_volume_drifted(0.0, 0.064));
        assert!(route_volume_drifted(0.064, 0.0));
        assert!(!route_volume_drifted(0.0, 0.0));
    }

    #[test]
    fn output_routes_are_recognised() {
        let bytes = announced_route(3, 1, spa_sys::SPA_DIRECTION_OUTPUT);
        assert_eq!(
            parse_output_route(&bytes),
            Some(RouteTarget {
                index: 3,
                device: 1
            })
        );
    }

    #[test]
    fn input_routes_are_ignored() {
        // The card has a capture route too. Writing playback volume to it
        // would move the microphone gain and leave the speaker untouched.
        let bytes = announced_route(4, 0, spa_sys::SPA_DIRECTION_INPUT);
        assert_eq!(parse_output_route(&bytes), None);
    }

    #[test]
    fn a_pod_that_is_not_a_route_is_not_mistaken_for_one() {
        let bytes = super::super::gain::channel_volumes_pod(0.5, 2);
        assert_eq!(parse_output_route(&bytes), None);
    }

    #[test]
    fn the_target_survives_the_round_trip() {
        let target = RouteTarget {
            index: 2,
            device: 7,
        };
        let (parsed, volumes, save) = route_props(&route_volume_pod(target, 0.25, 2));
        assert_eq!(parsed, target);
        assert_eq!(volumes, vec![0.25, 0.25]);
        assert!(save, "the level should outlive a restart");
    }

    #[test]
    fn gain_is_clamped_like_the_node_path() {
        let target = RouteTarget {
            index: 0,
            device: 0,
        };
        let (_, loud, _) = route_props(&route_volume_pod(target, 4.0, 1));
        assert_eq!(loud, vec![1.0]);
        let (_, quiet, _) = route_props(&route_volume_pod(target, -1.0, 2));
        assert_eq!(quiet, vec![0.0, 0.0]);
    }
}
