//! The `channelVolumes` POD sent to a node's `Props` param.
//!
//! Used both for [`crate::AudioBackend::set_node_gain`] (per-node, for
//! crossfades) and `set_master_volume` (on the sink node). PipeWire silently
//! drops a malformed POD rather than erroring, so a mistake here would look
//! exactly like the daemon's crossfade logic doing nothing — worth getting
//! right and worth testing without a live server, which the POD serializer
//! allows: it is pure Rust with no connection to a running instance.

use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{Object, Property, Value, ValueArray};
use pipewire::spa::sys as spa_sys;

/// Serialize a `channelVolumes` property covering `channels` identical
/// linear-gain channels (clamped to `0.0..=1.0`), wrapped as the
/// `SPA_TYPE_OBJECT_Props` / `SPA_PARAM_Props` object `Node::set_param`
/// expects.
///
/// Returns the serialized POD bytes; the caller turns them back into a
/// `Pod` reference (`Pod::from_bytes`) to hand to `set_param`. `channels` is
/// clamped to at least one — a POD with an empty array is not meaningful.
#[must_use]
pub fn channel_volumes_pod(gain: f32, channels: usize) -> Vec<u8> {
    let gain = gain.clamp(0.0, 1.0);
    let channels = channels.max(1);

    let object = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Props,
        id: spa_sys::SPA_PARAM_Props,
        properties: vec![Property::new(
            spa_sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(vec![gain; channels])),
        )],
    };

    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .expect("serializing a well-formed Props object cannot fail")
        .0
        .into_inner()
}

/// Serialize named control values as the `params` property of a `Props`
/// object: a struct of alternating name and value, the form a filter-chain
/// node takes for its controls (`"bass:Gain 1"`, ...).
#[must_use]
pub fn params_pod(controls: &[(String, f32)]) -> Vec<u8> {
    let fields = controls
        .iter()
        .flat_map(|(name, value)| [Value::String(name.clone()), Value::Float(*value)])
        .collect();
    let object = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Props,
        id: spa_sys::SPA_PARAM_Props,
        properties: vec![Property::new(
            spa_sys::SPA_PROP_params,
            Value::Struct(fields),
        )],
    };

    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .expect("serializing a well-formed Props object cannot fail")
        .0
        .into_inner()
}

#[cfg(test)]
mod tests {
    use pipewire::spa::pod::deserialize::PodDeserializer;

    use super::*;

    fn channel_volumes(bytes: &[u8]) -> Vec<f32> {
        let (_, value) = PodDeserializer::deserialize_any_from(bytes).expect("valid pod");
        let Value::Object(object) = value else {
            panic!("expected an object pod, got {value:?}");
        };
        assert_eq!(object.type_, spa_sys::SPA_TYPE_OBJECT_Props);
        assert_eq!(object.id, spa_sys::SPA_PARAM_Props);

        let property = object
            .properties
            .iter()
            .find(|p| p.key == spa_sys::SPA_PROP_channelVolumes)
            .expect("channelVolumes property present");
        match &property.value {
            Value::ValueArray(ValueArray::Float(values)) => values.clone(),
            other => panic!("expected a float array, got {other:?}"),
        }
    }

    #[test]
    fn params_alternate_names_and_values() {
        let bytes = params_pod(&[("bass:Gain 1".into(), 0.75), ("bass:Gain 2".into(), 0.25)]);
        let (_, value) = PodDeserializer::deserialize_any_from(&bytes).expect("valid pod");
        let Value::Object(object) = value else {
            panic!("expected an object pod, got {value:?}");
        };
        assert_eq!(object.id, spa_sys::SPA_PARAM_Props);
        let property = object
            .properties
            .iter()
            .find(|p| p.key == spa_sys::SPA_PROP_params)
            .expect("params property present");
        assert_eq!(
            property.value,
            Value::Struct(vec![
                Value::String("bass:Gain 1".into()),
                Value::Float(0.75),
                Value::String("bass:Gain 2".into()),
                Value::Float(0.25),
            ])
        );
    }

    #[test]
    fn round_trips_one_gain_per_channel() {
        let bytes = channel_volumes_pod(0.25, 2);
        assert_eq!(channel_volumes(&bytes), vec![0.25, 0.25]);
    }

    #[test]
    fn gain_above_unity_is_clamped() {
        let bytes = channel_volumes_pod(4.0, 1);
        assert_eq!(channel_volumes(&bytes), vec![1.0]);
    }

    #[test]
    fn negative_gain_is_clamped_to_silence() {
        let bytes = channel_volumes_pod(-1.0, 2);
        assert_eq!(channel_volumes(&bytes), vec![0.0, 0.0]);
    }

    #[test]
    fn zero_channels_still_produces_one_slot() {
        // A POD with an empty channelVolumes array is not meaningful; a node
        // always has at least one channel to set.
        let bytes = channel_volumes_pod(0.5, 0);
        assert_eq!(channel_volumes(&bytes), vec![0.5]);
    }
}
