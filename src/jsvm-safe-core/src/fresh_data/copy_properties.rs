//! Ordered `CopyDataProperties` for object spread, binding rest and assignment rest.
//! Bulk data-only copies retain the existing compact descriptor summaries.
//! Accessor-bearing copies snapshot keys, then recheck the own descriptor at
//! each step. No destination property is exposed to source getter code.
use super::{heap::charge, AllocationId, Analyzer, Environment, Fact, OwnData};
use std::collections::HashSet;
use std::rc::Rc;

impl Analyzer<'_, '_> {
    /// Return whether the copy is inert on every normal path.
    pub(super) fn copy_data_properties(
        &mut self,
        target: &mut OwnData,
        source: Option<&Fact>,
        excluded: Option<&HashSet<String>>,
        environment: &mut Environment,
    ) -> Option<bool> {
        if !environment.reachable() {
            return Some(false);
        }
        let (Some(source), Some(excluded)) = (source, excluded) else {
            return self.opaque_copy(target, environment);
        };
        if self.heap_result(target.spread_excluding(environment, source, excluded, self.budget))? {
            return Some(true);
        }
        let Fact::Objects(locations) = source else {
            return self.opaque_copy(target, environment);
        };
        self.heap_result(charge(self.budget, locations.len()))?;
        if let [id] = locations.as_ref() {
            return self.copy_own_snapshot(target, *id, excluded, environment);
        }
        // Each possible source is selected before its first getter runs.
        // Do not mix the getter sequence of two different receiver identities.
        let base = environment.clone();
        let first_new = self.next_identity;
        let mut joined: Option<OwnData> = None;
        let mut inert = true;
        environment.terminate();
        for &id in locations.iter() {
            let mut candidate = base.clone();
            let mut copy = self.heap_result(target.copy_target(self.budget))?;
            inert &= self.copy_own_snapshot(&mut copy, id, excluded, &mut candidate)?;
            if candidate.reachable() {
                if let Some(joined) = &mut joined {
                    self.heap_result(joined.join_copy_target(&copy, self.budget))?;
                } else {
                    joined = Some(copy);
                }
                if !self.join_heap(environment, &candidate, first_new) {
                    return None;
                }
            }
        }
        if let Some(joined) = joined {
            *target = joined;
        }
        Some(inert && environment.reachable())
    }

    fn opaque_copy(&mut self, target: &mut OwnData, environment: &mut Environment) -> Option<bool> {
        self.invalidate(environment);
        self.heap_result(target.define_unknown_key(true, None, self.budget))?;
        Some(false)
    }

    fn copy_own_snapshot(
        &mut self,
        target: &mut OwnData,
        id: AllocationId,
        excluded: &HashSet<String>,
        environment: &mut Environment,
    ) -> Option<bool> {
        let Some(keys) =
            self.heap_result(environment.own_key_snapshot(id, excluded, self.budget))?
        else {
            return self.opaque_copy(target, environment);
        };
        let receiver = Fact::Objects(Rc::from([id]));
        let mut inert = true;
        for key in keys {
            if !environment.reachable() {
                return Some(false);
            }
            match self.heap_result(environment.own_copy_presence(id, &key, self.budget))? {
                Some(false) => {}
                Some(true) => {
                    let result = self.read_descriptor(&receiver, &key, environment);
                    if !environment.reachable() {
                        return Some(false);
                    }
                    let value = if let Some(result) = result {
                        inert &= result.inert;
                        result.fact
                    } else {
                        if self.failure.is_some() {
                            return None;
                        }
                        self.invalidate(environment);
                        inert = false;
                        None
                    };
                    // Presence was checked before the getter; even a getter
                    // that deletes itself still produces a destination key.
                    self.heap_result(target.define_copied_key(&key, value, true, self.budget))?;
                }
                None => {
                    // Unknown current descriptor may be absent, hidden, data
                    // or effectful. Only this remaining snapshot key can be
                    // overwritten; the preceding destination keys stay intact.
                    self.invalidate(environment);
                    self.heap_result(target.define_copied_key(&key, None, false, self.budget))?;
                    inert = false;
                }
            }
        }
        Some(inert)
    }
}
