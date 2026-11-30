//! Ordinary own-key ordering and enumeration stability certificates.
//!
//! Preserve named-key creation order separately from descriptor values.
//! A retained revision changes only when a modeled mutation can alter
//! presence/attributes/order, so value writes and branch joins can keep
//! an enumeration witness alive.
use super::{
    canonical_array_index_key, charge, AllocationId, Enumerable, Environment, Fact, Locations,
    LookupKey, Properties, Property, Prototype, PrototypeVisit,
};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use work_budget::{BudgetExceeded, WorkBudget};

/// Presence and enumeration attributes are independent of property values.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyPresence {
    Absent,
    Hidden,
    Enumerable,
    Unknown,
}

impl Property {
    /// Presence is independent of the enumerable attribute.
    fn own_presence(&self) -> Option<bool> {
        match self {
            Self::Absent => Some(false),
            Self::Data(_) | Self::Restricted | Self::PresentOpaque(_) => Some(true),
            Self::Accessor(accessor) if !accessor.absent => Some(true),
            Self::MaybeData(_) | Self::Opaque | Self::Accessor(_) => None,
        }
    }

    pub(super) fn key_presence(&self) -> KeyPresence {
        let enumerable = match self {
            Self::Absent => return KeyPresence::Absent,
            Self::Restricted => return KeyPresence::Hidden,
            Self::Data(data) => data.enumerable,
            Self::Accessor(accessor) => {
                if accessor.absent {
                    return KeyPresence::Unknown;
                }
                accessor.enumerability()
            }
            Self::PresentOpaque(enumerable) => *enumerable,
            Self::MaybeData(_) | Self::Opaque => return KeyPresence::Unknown,
        };
        match enumerable {
            Enumerable::Yes => KeyPresence::Enumerable,
            Enumerable::No => KeyPresence::Hidden,
            Enumerable::Maybe => KeyPresence::Unknown,
        }
    }
}

/// Classify the concrete replacement operation before joining a possible
/// receiver's old and new states. A maybe-present enumerable property
/// assigned another enumerable value can only be added or overwritten,
/// even if its joined descriptor remains maybe-present.
#[derive(Clone, Copy)]
pub(super) enum KeyChange {
    Stable,
    Addition,
    Structural,
}

impl KeyChange {
    pub(super) fn replacement(before: &Property, next: &Property) -> Self {
        match (before, next) {
            (Property::Absent, Property::Absent) => Self::Stable,
            (Property::Absent, _) => Self::Addition,
            (Property::MaybeData(old), Property::Data(new))
                if old.enumerable == new.enumerable && old.enumerable != Enumerable::Maybe =>
            {
                Self::Addition
            }
            _ => {
                let before = before.key_presence();
                let next = next.key_presence();
                if before == next && before != KeyPresence::Unknown {
                    Self::Stable
                } else {
                    Self::Structural
                }
            }
        }
    }
}

/// Non-index strings use chronological creation order. The revision is
/// independent of values: even a delete/reinsert restoring identical
/// descriptors changes the identity of the shape. A retained enumeration
/// plan can therefore detect transient structural mutations.
#[derive(Clone)]
pub(super) struct KeyShape {
    names: Option<Rc<Vec<String>>>,
    revision: Rc<()>,
    root_revision: Rc<()>,
}

impl Default for KeyShape {
    fn default() -> Self {
        Self {
            names: Some(Rc::default()),
            revision: Rc::new(()),
            root_revision: Rc::new(()),
        }
    }
}

impl KeyShape {
    fn revise(revision: &mut Rc<()>) {
        // No retained shape witness can distinguish changes to an
        // exclusively owned revision.
        if Rc::strong_count(revision) > 1 {
            *revision = Rc::new(());
        }
    }

    fn added(&mut self) {
        // Own-key snapshots ignore additions to the enumerated root.
        Self::revise(&mut self.revision);
    }

    pub(super) fn changed(&mut self) {
        self.added();
        Self::revise(&mut self.root_revision);
    }

    pub(super) fn unknown(&mut self) {
        self.names = None;
        self.changed();
    }

    pub(super) fn insert(
        &mut self,
        key: &str,
        before: KeyPresence,
        after: KeyPresence,
        change: KeyChange,
    ) {
        match change {
            KeyChange::Stable => return,
            KeyChange::Addition => self.added(),
            KeyChange::Structural => self.changed(),
        }
        if canonical_array_index_key(key).is_some() {
            return;
        }
        if before == KeyPresence::Unknown || after == KeyPresence::Unknown {
            self.names = None;
        } else if let Some(names) = &mut self.names {
            if before == KeyPresence::Absent {
                Rc::make_mut(names).push(key.to_owned());
            } else if after == KeyPresence::Absent {
                Rc::make_mut(names).retain(|name| name != key);
            }
        }
    }

    pub(super) fn charge_insert(
        &self,
        key: &str,
        before: KeyPresence,
        after: KeyPresence,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if before == after
            || before == KeyPresence::Unknown
            || after == KeyPresence::Unknown
            || canonical_array_index_key(key).is_some()
        {
            return Ok(());
        }
        if let Some(names) = &self.names {
            if after == KeyPresence::Absent
                || (before == KeyPresence::Absent && Rc::strong_count(names) > 1)
            {
                charge_names(names, budget)?;
            }
        }
        Ok(())
    }

    pub(super) fn join(&mut self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if !Rc::ptr_eq(&self.root_revision, &other.root_revision) {
            Self::revise(&mut self.root_revision);
        }
        if Rc::ptr_eq(&self.revision, &other.revision) {
            return Ok(());
        }
        if let (Some(left), Some(right)) = (&self.names, &other.names) {
            if !Rc::ptr_eq(left, right) {
                charge_names(left, budget)?;
                charge_names(right, budget)?;
                if left != right {
                    self.names = None;
                }
            }
        } else {
            self.names = None;
        }
        self.added();
        Ok(())
    }
}

fn charge_names(names: &[String], budget: &WorkBudget) -> Result<(), BudgetExceeded> {
    charge(budget, names.len())?;
    for name in names {
        charge(budget, name.len())?;
    }
    Ok(())
}

type OrderedKeys<'a> = Vec<(&'a str, bool)>;
type OrderedGraph<'a> = HashMap<AllocationId, OrderedKeys<'a>>;

impl Properties {
    /// `OrdinaryOwnPropertyKeys` order for a complete descriptor shape: canonical
    /// indices ascending, then non-index strings in creation order.
    /// Symbol keys are not string enumeration candidates.
    fn ordered_keys(&self, budget: &WorkBudget) -> Result<Option<OrderedKeys<'_>>, BudgetExceeded> {
        if self.has_unlisted_keys(budget, |property| !matches!(property, Property::Absent))? {
            return Ok(None);
        }
        let Some(names) = &self.shape.names else {
            return Ok(None);
        };
        charge(budget, self.listed.capacity())?;
        let mut indexed = Vec::new();
        let mut named_count = 0;
        for (key, property) in &self.listed {
            charge(budget, key.len())?;
            let enumerable = match property.key_presence() {
                KeyPresence::Absent => continue,
                KeyPresence::Hidden => false,
                KeyPresence::Enumerable => true,
                KeyPresence::Unknown => return Ok(None),
            };
            if let Some(index) = canonical_array_index_key(key) {
                indexed.push((index, key.as_str(), enumerable));
            } else {
                named_count += 1;
            }
        }
        if named_count != names.len() {
            return Ok(None);
        }
        charge(
            budget,
            indexed
                .len()
                .saturating_mul(usize::try_from(indexed.len().bit_width()).unwrap_or(usize::MAX)),
        )?;
        indexed.sort_unstable_by_key(|(index, _, _)| *index);
        let mut result = indexed
            .into_iter()
            .map(|(_, key, enumerable)| (key, enumerable))
            .collect::<Vec<_>>();
        for key in names.iter() {
            charge(budget, key.len())?;
            let enumerable = match self.get(key).key_presence() {
                KeyPresence::Hidden => false,
                KeyPresence::Enumerable => true,
                _ => return Ok(None),
            };
            result.push((key.as_str(), enumerable));
        }
        Ok(Some(result))
    }

    pub(super) fn copy_key_order(
        &mut self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        // CopyDataProperties defines keys in source own-key order. Existing
        // destination keys keep their creation position; only new names append.
        self.shape.changed();
        let Some(mut names) = self.shape.names.take() else {
            return Ok(());
        };
        if !matches!(other.unlisted, Property::Absent) {
            return Ok(());
        }
        if let Some(source) = &other.shape.names {
            if names.is_empty() {
                names = Rc::clone(source);
            } else {
                for key in source.iter() {
                    charge(budget, key.len())?;
                    match self.get(key).own_presence() {
                        Some(true) => {}
                        Some(false) => {
                            if Rc::strong_count(&names) > 1 {
                                charge_names(&names, budget)?;
                            }
                            Rc::make_mut(&mut names).push(key.clone());
                        }
                        None => return Ok(()),
                    }
                }
            }
        } else {
            // Unknown source order cannot change destination creation order
            // when every possible copied named key already exists there.
            charge(budget, other.listed.capacity())?;
            for (key, property) in &other.listed {
                charge(budget, key.len())?;
                if canonical_array_index_key(key).is_none()
                    && property.may_enumerate()
                    && self.get(key).own_presence() != Some(true)
                {
                    return Ok(());
                }
            }
        }
        self.shape.names = Some(names);
        Ok(())
    }

    pub(super) fn filter_copied_key_order(
        &mut self,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        // A purely enumerable copy can share the original order. Only
        // excluded/hidden names require a copy-on-write filter.
        if let Some(names) = &mut self.shape.names {
            charge_names(names, budget)?;
            let mut filtered = false;
            let mut exact = true;
            for key in names.iter() {
                match self.listed.get(key).map(Property::key_presence) {
                    Some(KeyPresence::Enumerable) => {}
                    Some(KeyPresence::Absent) => filtered = true,
                    _ => {
                        exact = false;
                        break;
                    }
                }
            }
            if !exact {
                self.shape.names = None;
            } else if filtered {
                charge_names(names, budget)?;
                Rc::make_mut(names).retain(|key| {
                    self.listed
                        .get(key)
                        .is_some_and(|property| property.key_presence() == KeyPresence::Enumerable)
                });
            }
        }
        self.shape.changed();
        Ok(())
    }
}

/// A root's own keys are snapshotted before the first yielded key.
/// Additions to that root alone are permitted; additions anywhere in a
/// possible prototype chain, removals and attribute changes are not.
#[derive(Clone, Copy)]
enum EnumerationRole {
    Root,
    Prototype,
}

impl EnumerationRole {
    const fn revision(self, shape: &KeyShape) -> &Rc<()> {
        match self {
            Self::Root => &shape.root_revision,
            Self::Prototype => &shape.revision,
        }
    }
}

struct ShapeWitness {
    id: AllocationId,
    role: EnumerationRole,
    revision: Rc<()>,
}

/// Complete ordinary enumeration sequence and mutation witnesses for all
/// possible receiver/prototype identities.
pub(in crate::fresh_data) struct EnumerationPlan {
    pub(in crate::fresh_data) keys: Vec<String>,
    revisions: Vec<ShapeWitness>,
}

impl EnumerationPlan {
    pub(in crate::fresh_data) fn unchanged(
        &self,
        environment: &Environment,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        charge(budget, self.revisions.len())?;
        Ok(self.revisions.iter().all(|witness| {
            environment
                .allocations
                .get(&witness.id)
                .is_some_and(|data| {
                    Rc::ptr_eq(
                        &witness.revision,
                        witness.role.revision(&data.properties.shape),
                    )
                })
        }))
    }
}

impl Environment {
    /// Snapshot ordinary own keys, including hidden keys. `CopyDataProperties`
    /// rechecks enumerability after earlier getters have executed; additions
    /// to the source after this snapshot are never copied.
    pub(in crate::fresh_data) fn own_key_snapshot(
        &self,
        id: AllocationId,
        excluded: &HashSet<String>,
        budget: &WorkBudget,
    ) -> Result<Option<Vec<String>>, BudgetExceeded> {
        let Some(data) = self.allocations.get(&id) else {
            return Ok(None);
        };
        let Some(keys) = data.properties.ordered_keys(budget)? else {
            return Ok(None);
        };
        let mut result = Vec::with_capacity(keys.len());
        for (key, _) in keys {
            charge(budget, key.len())?;
            if !excluded.contains(key) {
                result.push(key.to_owned());
            }
        }
        Ok(Some(result))
    }

    /// The current own descriptor, not the inherited descriptor, decides
    /// whether a key from the snapshot is still eligible for copying.
    pub(in crate::fresh_data) fn own_copy_presence(
        &self,
        id: AllocationId,
        key: &str,
        budget: &WorkBudget,
    ) -> Result<Option<bool>, BudgetExceeded> {
        charge(budget, key.len())?;
        Ok(self
            .allocations
            .get(&id)
            .and_then(|data| match data.property(key).key_presence() {
                KeyPresence::Absent | KeyPresence::Hidden => Some(false),
                KeyPresence::Enumerable => Some(true),
                KeyPresence::Unknown => None,
            }))
    }

    /// Extract each reachable own-key shape once. A single prototype
    /// path needs one linear traversal; alternative paths use polynomial
    /// membership and adjacent-order proofs rather than expanding a DAG.
    pub(in crate::fresh_data) fn enumeration_plan(
        &self,
        source: &Fact,
        budget: &WorkBudget,
    ) -> Result<Option<EnumerationPlan>, BudgetExceeded> {
        let Fact::Objects(locations) = source else {
            return Ok(None);
        };
        let mut ordered = HashMap::new();
        let mut inherited = HashSet::new();
        let mut alternatives = locations.len() != 1;
        let complete = self.visit_prototype_paths(locations, budget, |data| {
            let Some((id, data)) = data else {
                return Ok(PrototypeVisit::Stop);
            };
            let Some(keys) = data.properties.ordered_keys(budget)? else {
                return Ok(PrototypeVisit::Unknown);
            };
            if let Prototype::Objects(prototypes) = &data.prototype {
                charge(budget, prototypes.len())?;
                alternatives |= prototypes.len() > 1;
                inherited.extend(prototypes.iter().copied());
            }
            ordered.insert(id, keys);
            Ok(PrototypeVisit::Follow)
        })?;
        if !complete {
            return Ok(None);
        }
        let Some(expected) = self.first_enumeration_path(locations, &ordered, budget)? else {
            return Ok(None);
        };
        if alternatives
            && !self.verify_enumeration_alternatives(locations, &ordered, &expected, budget)?
        {
            return Ok(None);
        }
        charge(
            budget,
            expected
                .iter()
                .map(|key| key.len().saturating_add(1))
                .fold(0usize, usize::saturating_add),
        )?;
        charge(budget, ordered.capacity())?;
        let mut revisions = Vec::with_capacity(ordered.len());
        for &id in ordered.keys() {
            let Some(data) = self.allocations.get(&id) else {
                return Ok(None);
            };
            let role = if inherited.contains(&id) {
                EnumerationRole::Prototype
            } else {
                EnumerationRole::Root
            };
            revisions.push(ShapeWitness {
                id,
                role,
                revision: Rc::clone(role.revision(&data.properties.shape)),
            });
        }
        Ok(Some(EnumerationPlan {
            keys: expected.into_iter().map(str::to_owned).collect(),
            revisions,
        }))
    }

    fn first_enumeration_path<'a>(
        &self,
        locations: &Locations,
        ordered: &OrderedGraph<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<Vec<&'a str>>, BudgetExceeded> {
        let Some(&first) = locations.first() else {
            return Ok(None);
        };
        let mut id = first;
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        loop {
            charge(budget, 1)?;
            let (Some(own), Some(data)) = (ordered.get(&id), self.allocations.get(&id)) else {
                return Ok(None);
            };
            for &(key, enumerable) in own {
                charge(budget, key.len().saturating_add(1))?;
                if seen.insert(key) && enumerable {
                    keys.push(key);
                }
            }
            match &data.prototype {
                Prototype::Null => return Ok(Some(keys)),
                Prototype::Objects(prototypes) => {
                    let Some(&prototype) = prototypes.first() else {
                        return Ok(None);
                    };
                    id = prototype;
                }
                Prototype::Unknown => return Ok(None),
            }
        }
    }

    /// The reference sequence is exact iff every key has the same
    /// effective enumerability on every path and each adjacent pair
    /// appears in the same order. First occurrence also accounts for
    /// hidden-key shadowing; no descriptor values are read.
    fn verify_enumeration_alternatives(
        &self,
        locations: &Locations,
        ordered: &OrderedGraph<'_>,
        expected: &[&str],
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let mut emitted = HashSet::new();
        for &key in expected {
            charge(budget, key.len().saturating_add(1))?;
            emitted.insert(key);
        }
        let mut candidates = HashSet::new();
        charge(budget, ordered.capacity())?;
        for keys in ordered.values() {
            for &(key, enumerable) in keys {
                charge(budget, key.len().saturating_add(1))?;
                if enumerable {
                    candidates.insert(key);
                }
            }
        }
        for key in candidates {
            let should_emit = emitted.contains(key);
            let mut agrees = true;
            let complete = self.visit_resolved_descriptors(
                locations,
                LookupKey::String(key),
                budget,
                |descriptor| {
                    agrees &= descriptor.may_enumerate() == should_emit;
                    Ok(())
                },
            )?;
            if !complete || !agrees {
                return Ok(false);
            }
        }
        self.verify_enumeration_order(locations, ordered, expected, budget)
    }

    fn verify_enumeration_order(
        &self,
        locations: &Locations,
        ordered: &OrderedGraph<'_>,
        expected: &[&str],
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        if expected.len() < 2 {
            return Ok(true);
        }
        let mut positions = HashMap::with_capacity(ordered.len());
        charge(budget, ordered.capacity())?;
        for (&id, keys) in ordered {
            let mut own = HashMap::with_capacity(keys.len());
            for (position, &(key, _)) in keys.iter().enumerate() {
                charge(budget, key.len().saturating_add(1))?;
                own.insert(key, position);
            }
            positions.insert(id, own);
        }
        for (left, right) in expected.iter().zip(expected.iter().skip(1)) {
            let complete = self.visit_prototype_paths(locations, budget, |data| {
                let Some((id, _)) = data else {
                    return Ok(PrototypeVisit::Unknown);
                };
                let Some(own) = positions.get(&id) else {
                    return Ok(PrototypeVisit::Unknown);
                };
                charge(budget, left.len().saturating_add(right.len()))?;
                Ok(match (own.get(left), own.get(right)) {
                    (None, None) => PrototypeVisit::Follow,
                    (Some(left), right) if right.is_none_or(|right| left < right) => {
                        PrototypeVisit::Stop
                    }
                    _ => PrototypeVisit::Unknown,
                })
            })?;
            if !complete {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
