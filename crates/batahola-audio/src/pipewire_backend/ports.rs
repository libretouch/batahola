//! Pairing a source node's output ports with the sink's input ports.
//!
//! PipeWire negotiates the actual data conversion; this module only decides
//! *which* output port feeds *which* input port, so the caller can create one
//! `PipeWire link` per pair. Kept free of any PipeWire types so it can be
//! exercised without a running server.

/// A port as seen in the registry, reduced to what pairing needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInfo {
    /// The port's registry global id.
    pub id: u32,
    /// The `audio.channel` property (`FL`, `FR`, `MONO`, ...), if the node
    /// bothered to report one.
    pub channel: Option<String>,
}

impl PortInfo {
    #[must_use]
    pub fn new(id: u32, channel: Option<String>) -> Self {
        Self { id, channel }
    }
}

/// One link to create: `source` port feeds `sink` port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortPairing {
    pub source: u32,
    pub sink: u32,
}

/// Which strategy [`pair_ports`] used, so the caller can log the fallback —
/// it means the source or the sink did not report `audio.channel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingStrategy {
    ByChannel,
    Positional,
}

/// Decide which source ports feed which sink ports.
///
/// Prefers matching on the `audio.channel` property (`FL` -> `FL`, `FR` ->
/// `FR`); falls back to positional pairing when either side is missing the
/// property on any port. In the positional fallback, a single (mono) source
/// port fans out to every sink port rather than feeding only the first —
/// otherwise mono material would only ever reach one speaker.
#[must_use]
pub fn pair_ports(source: &[PortInfo], sink: &[PortInfo]) -> (Vec<PortPairing>, PairingStrategy) {
    if let Some(pairs) = pair_by_channel(source, sink) {
        return (pairs, PairingStrategy::ByChannel);
    }
    (pair_positionally(source, sink), PairingStrategy::Positional)
}

fn pair_by_channel(source: &[PortInfo], sink: &[PortInfo]) -> Option<Vec<PortPairing>> {
    if source.is_empty() || sink.is_empty() {
        return None;
    }
    if source.iter().chain(sink).any(|p| p.channel.is_none()) {
        return None;
    }

    let pairs: Vec<PortPairing> = source
        .iter()
        .filter_map(|s| {
            sink.iter()
                .find(|d| d.channel == s.channel)
                .map(|d| PortPairing {
                    source: s.id,
                    sink: d.id,
                })
        })
        .collect();

    if pairs.is_empty() { None } else { Some(pairs) }
}

fn pair_positionally(source: &[PortInfo], sink: &[PortInfo]) -> Vec<PortPairing> {
    if let [mono] = source {
        return sink
            .iter()
            .map(|d| PortPairing {
                source: mono.id,
                sink: d.id,
            })
            .collect();
    }
    source
        .iter()
        .zip(sink.iter())
        .map(|(s, d)| PortPairing {
            source: s.id,
            sink: d.id,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(id: u32, channel: &str) -> PortInfo {
        PortInfo::new(id, Some(channel.to_owned()))
    }

    fn unlabeled(id: u32) -> PortInfo {
        PortInfo::new(id, None)
    }

    #[test]
    fn channel_property_pairs_matching_channels() {
        let source = [port(10, "FL"), port(11, "FR")];
        let sink = [port(20, "FL"), port(21, "FR")];
        let (pairs, strategy) = pair_ports(&source, &sink);
        assert_eq!(strategy, PairingStrategy::ByChannel);
        assert_eq!(
            pairs,
            vec![
                PortPairing {
                    source: 10,
                    sink: 20
                },
                PortPairing {
                    source: 11,
                    sink: 21
                },
            ]
        );
    }

    #[test]
    fn channel_pairing_ignores_declaration_order() {
        // The sink enumerates FR before FL; matching must not assume order.
        let source = [port(10, "FL"), port(11, "FR")];
        let sink = [port(21, "FR"), port(20, "FL")];
        let (pairs, _) = pair_ports(&source, &sink);
        assert_eq!(
            pairs,
            vec![
                PortPairing {
                    source: 10,
                    sink: 20
                },
                PortPairing {
                    source: 11,
                    sink: 21
                },
            ]
        );
    }

    #[test]
    fn a_source_channel_absent_from_the_sink_is_dropped_not_guessed() {
        let source = [port(10, "FL"), port(11, "RC")];
        let sink = [port(20, "FL"), port(21, "FR")];
        let (pairs, strategy) = pair_ports(&source, &sink);
        assert_eq!(strategy, PairingStrategy::ByChannel);
        assert_eq!(
            pairs,
            vec![PortPairing {
                source: 10,
                sink: 20
            }]
        );
    }

    #[test]
    fn missing_channel_property_falls_back_to_positional() {
        let source = [unlabeled(10), unlabeled(11)];
        let sink = [unlabeled(20), unlabeled(21)];
        let (pairs, strategy) = pair_ports(&source, &sink);
        assert_eq!(strategy, PairingStrategy::Positional);
        assert_eq!(
            pairs,
            vec![
                PortPairing {
                    source: 10,
                    sink: 20
                },
                PortPairing {
                    source: 11,
                    sink: 21
                },
            ]
        );
    }

    #[test]
    fn one_missing_channel_property_falls_back_for_the_whole_link() {
        // Only the sink's second port is unlabeled, but that is enough to
        // distrust the property across the board.
        let source = [port(10, "FL"), port(11, "FR")];
        let sink = [port(20, "FL"), unlabeled(21)];
        let (_, strategy) = pair_ports(&source, &sink);
        assert_eq!(strategy, PairingStrategy::Positional);
    }

    #[test]
    fn mono_source_fans_out_to_every_sink_port_when_positional() {
        let source = [unlabeled(10)];
        let sink = [unlabeled(20), unlabeled(21)];
        let (pairs, strategy) = pair_ports(&source, &sink);
        assert_eq!(strategy, PairingStrategy::Positional);
        assert_eq!(
            pairs,
            vec![
                PortPairing {
                    source: 10,
                    sink: 20
                },
                PortPairing {
                    source: 10,
                    sink: 21
                },
            ]
        );
    }

    #[test]
    fn excess_source_ports_beyond_the_sink_are_left_unlinked() {
        let source = [unlabeled(10), unlabeled(11), unlabeled(12)];
        let sink = [unlabeled(20)];
        let (pairs, _) = pair_ports(&source, &sink);
        assert_eq!(
            pairs,
            vec![PortPairing {
                source: 10,
                sink: 20
            }]
        );
    }

    #[test]
    fn no_ports_on_either_side_produces_no_pairing() {
        assert_eq!(pair_ports(&[], &[]).0, Vec::new());
        assert_eq!(pair_ports(&[unlabeled(10)], &[]).0, Vec::new());
        assert_eq!(pair_ports(&[], &[unlabeled(20)]).0, Vec::new());
    }
}
