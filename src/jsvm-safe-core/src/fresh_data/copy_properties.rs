//! Ordered `CopyDataProperties` for object spread, binding rest and assignment rest.
//! Bulk data-only copies retain the existing compact descriptor summaries.
//! Accessor-bearing copies snapshot keys, then recheck the own descriptor at
//! each step. No destination property is exposed to source getter code.
use super::{
    Access, AllocationId, Analyzer, Environment, Fact, OwnData,
    heap::{OwnCopyPlan, ReadPlan, charge},
};
use ecma_semantics::JsString;
use std::collections::HashSet;

impl Analyzer<'_, '_> {
    /// Return whether the copy is inert on every normal path.
    pub(super) fn copy_data_properties(
        &mut self,
        target: &mut OwnData,
        source: Option<&Fact>,
        excluded: Option<&HashSet<JsString>>,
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
        self.heap_result(target.define_unknown_key(None, self.budget))?;
        Some(false)
    }

    fn copy_own_snapshot(
        &mut self,
        target: &mut OwnData,
        id: AllocationId,
        excluded: &HashSet<JsString>,
        environment: &mut Environment,
    ) -> Option<bool> {
        let Some(keys) =
            self.heap_result(environment.own_key_snapshot(id, excluded, self.budget))?
        else {
            return self.opaque_copy(target, environment);
        };
        let mut inert = true;
        for key in keys {
            if !environment.reachable() {
                return Some(false);
            }
            let plan = self.heap_result(environment.own_copy_plan(id, &key, self.budget))?;
            let OwnCopyPlan::Read { access, may_skip } = plan else {
                continue;
            };
            if let Access::Normal(ReadPlan::Value(value)) = access {
                // Inert reads need no heap fork even if the key can be skipped.
                self.heap_result(target.define_copied_key(&key, value, !may_skip, self.budget))?;
            } else if may_skip {
                let first_new = self.next_identity;
                let mut candidate = environment.clone();
                inert &= self.copy_key(target, &key, access, false, &mut candidate)?;
                if !self.join_heap(environment, &candidate, first_new) {
                    return None;
                }
            } else {
                inert &= self.copy_key(target, &key, access, true, environment)?;
            }
        }
        Some(inert && environment.reachable())
    }

    fn copy_key(
        &mut self,
        target: &mut OwnData,
        key: &JsString,
        access: Access<ReadPlan>,
        present: bool,
        environment: &mut Environment,
    ) -> Option<bool> {
        let result = self.execute_read_plan(access, environment);
        if self.failure.is_some() {
            return None;
        }
        if !environment.reachable() {
            return Some(false);
        }
        let (value, inert) = result.map_or_else(
            || {
                self.invalidate(environment);
                (None, false)
            },
            |result| (result.fact, result.inert),
        );
        // A selected own getter may delete itself, but its normal result
        // still creates a destination key.
        self.heap_result(target.define_copied_key(key, value, present, self.budget))?;
        Some(inert)
    }
}
