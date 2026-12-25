//! Pure bookkeeping for the PipeWire node registry.
//!
//! Two jobs: keep a node id -> properties map (so the backend can log what a
//! node advertised, and Bluetooth/aux can be told), and resolve or queue
//! property-match queries against it (needed by
//! [`crate::AudioBackend::resolve_node`]). Kept free of any PipeWire types
//! so it can be exercised without a running server.

use std::collections::{BTreeMap, BTreeSet};

/// A property bag, either reported by the registry or supplied as a match
/// query.
pub type PropertyMap = BTreeMap<String, String>;

/// Node id -> properties, plus outstanding match queries waiting for a node
/// that has not appeared yet.
#[derive(Debug, Default)]
pub struct NodeRegistry {
    nodes: BTreeMap<u32, PropertyMap>,
    pending: Vec<PropertyMap>,
    newly_matched: Vec<(PropertyMap, u32)>,
    vanished: BTreeSet<u32>,
}

impl NodeRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a node appearing. Satisfies any pending match queries this
    /// node now answers, moving them to [`Self::take_newly_matched`].
    pub fn add_node(&mut self, id: u32, props: PropertyMap) {
        self.match_pending(id, &props);
        self.nodes.insert(id, props);
    }

    /// Merge properties learned from a node-info event into an existing node.
    ///
    /// PipeWire's registry announcement can contain only a subset of the
    /// properties later reported by the bound node. Bluetooth addresses are
    /// one such late property, so updates must also satisfy pending matches.
    pub fn update_node(&mut self, id: u32, props: PropertyMap) {
        let Some(existing) = self.nodes.get_mut(&id) else {
            return;
        };
        existing.extend(props);
        let merged = existing.clone();
        self.match_pending(id, &merged);
    }

    fn match_pending(&mut self, id: u32, props: &PropertyMap) {
        let (matched, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|query| properties_match(props, query));
        self.pending = pending;
        self.newly_matched
            .extend(matched.into_iter().map(|query| (query, id)));
    }

    /// Forget a node that left the registry.
    ///
    /// A query it answered that nobody has picked up yet goes to another node
    /// that answers it, or waits for one again. Reported with a node that is
    /// gone, it would be used up, and the next node would go unnoticed.
    pub fn remove_node(&mut self, id: u32) {
        if self.nodes.remove(&id).is_none() {
            return;
        }
        self.vanished.insert(id);

        let (lost, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.newly_matched)
            .into_iter()
            .partition(|(_, node)| *node == id);
        self.newly_matched = kept;
        for (query, _) in lost {
            if let Some(next) = self.resolve(&query) {
                self.newly_matched.push((query, next));
            }
        }
    }

    /// Drain the ids of nodes that left, each with whether another node has
    /// that id by now.
    pub fn take_vanished(&mut self) -> Vec<(u32, bool)> {
        std::mem::take(&mut self.vanished)
            .into_iter()
            .map(|id| (id, self.nodes.contains_key(&id)))
            .collect()
    }

    /// The properties last recorded for `id`, if it is still present.
    #[must_use]
    pub fn props(&self, id: u32) -> Option<&PropertyMap> {
        self.nodes.get(&id)
    }

    /// Resolve `query` against nodes currently known. If nothing matches yet,
    /// the query is remembered so a node arriving later is reported through
    /// [`Self::take_newly_matched`].
    pub fn resolve(&mut self, query: &PropertyMap) -> Option<u32> {
        if let Some(id) = find_matching_node(&self.nodes, query) {
            return Some(id);
        }
        if !self.pending.contains(query) {
            self.pending.push(query.clone());
        }
        None
    }

    /// Drain queries that matched a node which appeared after they were
    /// registered via [`Self::resolve`].
    pub fn take_newly_matched(&mut self) -> Vec<(PropertyMap, u32)> {
        std::mem::take(&mut self.newly_matched)
    }
}

/// Whether every property in `query` is present in `props` with an equal
/// value. An empty query matches nothing — a match must name at least one
/// property, or every node on the bus would resolve.
#[must_use]
pub fn properties_match(props: &PropertyMap, query: &PropertyMap) -> bool {
    !query.is_empty() && query.iter().all(|(k, v)| props.get(k) == Some(v))
}

/// The lowest-id node whose properties satisfy every entry in `query`.
///
/// Deterministic when several nodes match: PipeWire hands out ids in
/// creation order, and `nodes` is keyed by id, so iteration order already
/// favours the oldest surviving match.
#[must_use]
pub fn find_matching_node(nodes: &BTreeMap<u32, PropertyMap>, query: &PropertyMap) -> Option<u32> {
    nodes
        .iter()
        .find(|(_, props)| properties_match(props, query))
        .map(|(id, _)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_that_left_is_reported_even_if_its_id_is_in_use_again() {
        let mut registry = NodeRegistry::new();
        registry.add_node(5, props(&[("node.name", "phone")]));
        registry.add_node(6, props(&[("node.name", "radio")]));
        assert!(registry.take_vanished().is_empty());

        registry.remove_node(5);
        registry.remove_node(6);
        registry.remove_node(7); // a port or a link, not a node
        registry.add_node(5, props(&[("node.name", "phone")]));

        assert_eq!(registry.take_vanished(), vec![(5, true), (6, false)]);
        assert!(registry.take_vanished().is_empty());
    }

    fn props(pairs: &[(&str, &str)]) -> PropertyMap {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn all_supplied_properties_must_match() {
        let nodes = BTreeMap::from([(
            1,
            props(&[
                ("media.class", "Audio/Source"),
                ("api.bluez5.address", "AA:BB"),
            ]),
        )]);
        let query = props(&[
            ("media.class", "Audio/Source"),
            ("api.bluez5.address", "AA:BB"),
        ]);
        assert_eq!(find_matching_node(&nodes, &query), Some(1));
    }

    #[test]
    fn a_partial_match_is_not_a_match() {
        let nodes = BTreeMap::from([(1, props(&[("media.class", "Audio/Source")]))]);
        let query = props(&[
            ("media.class", "Audio/Source"),
            ("api.bluez5.address", "AA:BB"),
        ]);
        assert_eq!(find_matching_node(&nodes, &query), None);
    }

    #[test]
    fn an_empty_query_matches_nothing() {
        let nodes = BTreeMap::from([(1, props(&[("media.class", "Audio/Source")]))]);
        assert_eq!(find_matching_node(&nodes, &PropertyMap::new()), None);
    }

    #[test]
    fn the_lowest_id_wins_when_several_nodes_match() {
        let query = props(&[("media.class", "Audio/Source")]);
        let nodes = BTreeMap::from([
            (7, props(&[("media.class", "Audio/Source")])),
            (3, props(&[("media.class", "Audio/Source")])),
        ]);
        assert_eq!(find_matching_node(&nodes, &query), Some(3));
    }

    #[test]
    fn resolving_before_the_node_exists_registers_a_pending_query() {
        let mut registry = NodeRegistry::new();
        let query = props(&[("api.bluez5.address", "AA:BB")]);
        assert_eq!(registry.resolve(&query), None);
        assert!(registry.take_newly_matched().is_empty());

        registry.add_node(9, props(&[("api.bluez5.address", "AA:BB")]));

        assert_eq!(registry.take_newly_matched(), vec![(query, 9)]);
    }

    #[test]
    fn take_newly_matched_drains_and_does_not_repeat() {
        let mut registry = NodeRegistry::new();
        let query = props(&[("api.bluez5.address", "AA:BB")]);
        registry.resolve(&query);
        registry.add_node(9, props(&[("api.bluez5.address", "AA:BB")]));

        assert_eq!(registry.take_newly_matched().len(), 1);
        assert!(registry.take_newly_matched().is_empty());
    }

    #[test]
    fn a_match_whose_node_left_before_it_was_taken_waits_for_the_next() {
        let mut registry = NodeRegistry::new();
        let query = props(&[("api.bluez5.address", "AA")]);
        assert_eq!(registry.resolve(&query), None);

        registry.add_node(60, query.clone());
        registry.remove_node(60);
        assert!(registry.take_newly_matched().is_empty());
        registry.add_node(61, query.clone());
        assert_eq!(registry.take_newly_matched(), vec![(query, 61)]);
    }

    #[test]
    fn a_match_whose_node_left_goes_to_another_that_is_there() {
        let mut registry = NodeRegistry::new();
        let query = props(&[("api.bluez5.address", "AA")]);
        assert_eq!(registry.resolve(&query), None);

        registry.add_node(60, query.clone());
        registry.add_node(61, query.clone());
        registry.remove_node(60);
        assert_eq!(registry.take_newly_matched(), vec![(query, 61)]);
    }

    #[test]
    fn registering_the_same_pending_match_twice_resolves_once() {
        let mut registry = NodeRegistry::new();
        let query = props(&[("api.bluez5.address", "AA:BB")]);
        assert_eq!(registry.resolve(&query), None);
        assert_eq!(registry.resolve(&query), None);

        registry.add_node(9, props(&[("api.bluez5.address", "AA:BB")]));

        assert_eq!(registry.take_newly_matched(), vec![(query, 9)]);
    }

    #[test]
    fn a_node_present_when_resolve_is_called_answers_immediately() {
        let mut registry = NodeRegistry::new();
        registry.add_node(9, props(&[("api.bluez5.address", "AA:BB")]));

        let query = props(&[("api.bluez5.address", "AA:BB")]);
        assert_eq!(registry.resolve(&query), Some(9));
        // Nothing was pending, so nothing should show up as newly matched.
        assert!(registry.take_newly_matched().is_empty());
    }

    #[test]
    fn a_late_property_update_resolves_a_pending_match() {
        let mut registry = NodeRegistry::new();
        registry.add_node(9, props(&[("node.name", "bluez_input.phone.2")]));
        let query = props(&[("api.bluez5.address", "AA:BB")]);
        assert_eq!(registry.resolve(&query), None);

        registry.update_node(9, props(&[("api.bluez5.address", "AA:BB")]));

        assert_eq!(registry.take_newly_matched(), vec![(query, 9)]);
        assert_eq!(
            registry.props(9),
            Some(&props(&[
                ("api.bluez5.address", "AA:BB"),
                ("node.name", "bluez_input.phone.2"),
            ]))
        );
    }

    #[test]
    fn an_update_for_an_unknown_node_is_ignored() {
        let mut registry = NodeRegistry::new();
        registry.update_node(9, props(&[("api.bluez5.address", "AA:BB")]));
        assert_eq!(registry.props(9), None);
    }

    #[test]
    fn removing_a_node_forgets_its_properties() {
        let mut registry = NodeRegistry::new();
        registry.add_node(9, props(&[("api.bluez5.address", "AA:BB")]));
        registry.remove_node(9);

        assert_eq!(registry.props(9), None);
        let query = props(&[("api.bluez5.address", "AA:BB")]);
        assert_eq!(registry.resolve(&query), None);
    }
}
