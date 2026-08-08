//! Deciding which registry node is the target sink.
//!
//! Pure so it can be tested without a running PipeWire server; the thread
//! shell just calls this from the registry's `global` callback as each Node
//! arrives.

use super::registry::PropertyMap;

/// Whether a node's properties identify it as the sink `device` names.
///
/// An empty `device` means "the desktop default", which — absent a session
/// manager to ask — this backend approximates as the first `Audio/Sink` node
/// seen. That is a known simplification: see the module-level status note in
/// `mod.rs`.
#[must_use]
pub fn is_target_sink(props: &PropertyMap, device: &str) -> bool {
    if props.get("media.class").map(String::as_str) != Some("Audio/Sink") {
        return false;
    }
    if device.is_empty() {
        return true;
    }
    props.get("node.name").map(String::as_str) == Some(device)
        || props.get("api.alsa.path").map(String::as_str) == Some(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(pairs: &[(&str, &str)]) -> PropertyMap {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_non_sink_node_never_matches() {
        let source = props(&[("media.class", "Audio/Source"), ("node.name", "hw:0")]);
        assert!(!is_target_sink(&source, "hw:0"));
        assert!(!is_target_sink(&source, ""));
    }

    #[test]
    fn an_empty_device_accepts_the_first_sink_seen() {
        let sink = props(&[("media.class", "Audio/Sink"), ("node.name", "anything")]);
        assert!(is_target_sink(&sink, ""));
    }

    #[test]
    fn a_configured_device_must_match_the_node_name() {
        let sink = props(&[
            ("media.class", "Audio/Sink"),
            ("node.name", "hw:CARD=speaker"),
        ]);
        assert!(is_target_sink(&sink, "hw:CARD=speaker"));
        assert!(!is_target_sink(&sink, "hw:CARD=other"));
    }

    #[test]
    fn a_configured_device_may_match_the_alsa_path_instead() {
        let sink = props(&[
            ("media.class", "Audio/Sink"),
            ("node.name", "batahola.sink"),
            ("api.alsa.path", "hw:CARD=speaker,DEV=0"),
        ]);
        assert!(is_target_sink(&sink, "hw:CARD=speaker,DEV=0"));
    }
}
