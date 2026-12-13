//! Declarative cells belong to dynamic lexical environment instances.
//!
//! Copy-on-write maps are partitioned by environment, so changing one
//! activation or copying a loop's per-iteration environment does not clone
//! the captured cells of unrelated live closures.
use super::heap::{Fact, MIN_COLLECTION_SIZE, charge, clear_shared};
use foldhash::{HashMap, HashMapExt as _, HashSet};
use oxc_syntax::symbol::SymbolId;
use std::rc::Rc;
use work_budget::{BudgetExceeded, WorkBudget};

pub(super) type InstanceId = usize;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Binding {
    Symbol(SymbolId),
    This,
    Arguments,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct CellId {
    instance: InstanceId,
    binding: Binding,
}

impl CellId {
    pub(super) const fn symbol(instance: InstanceId, symbol: SymbolId) -> Self {
        Self {
            instance,
            binding: Binding::Symbol(symbol),
        }
    }

    pub(super) const fn symbol_id(self) -> Option<SymbolId> {
        match self.binding {
            Binding::Symbol(symbol) => Some(symbol),
            Binding::This | Binding::Arguments => None,
        }
    }

    pub(super) const fn instance(self) -> InstanceId {
        self.instance
    }

    pub(super) const fn arguments(instance: InstanceId) -> Self {
        Self {
            instance,
            binding: Binding::Arguments,
        }
    }

    pub(super) const fn receiver(instance: InstanceId) -> Self {
        Self {
            instance,
            binding: Binding::This,
        }
    }
}

type InstanceCells = HashMap<Binding, Fact>;

#[derive(Clone, Default)]
pub(super) struct CellStore {
    instances: Rc<HashMap<InstanceId, Rc<InstanceCells>>>,
}

fn charge_cells(cells: &InstanceCells, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
    charge(budget, cells.capacity())?;
    for value in cells.values() {
        charge(budget, value.clone_weight())?;
    }
    Ok(())
}

/// A fallible filter can keep a value, replace it, or remove it. Preserve
/// the original table until every decision and value copy has succeeded.
enum Filtered<V> {
    Keep,
    Remove,
    Replace(V),
}

/// Allocate the replacement only when a decision changes the table.
/// Before that point all visited values were retained, so reconstruct
/// just the unchanged prefix without repeating any fallible predicates.
/// This avoids temporary vectors and new hash tables on no-op filters.
fn changed_map<K, V>(
    source: &HashMap<K, V>,
    budget: &WorkBudget,
    mut decide: impl FnMut(K, &V) -> Result<Filtered<V>, BudgetExceeded>,
    mut copy: impl FnMut(&V) -> Result<V, BudgetExceeded>,
) -> Result<Option<HashMap<K, V>>, BudgetExceeded>
where
    K: Copy + Eq + std::hash::Hash,
{
    charge(budget, source.capacity())?;
    let mut changed: Option<HashMap<K, V>> = None;
    for (index, (&key, value)) in source.iter().enumerate() {
        let decision = decide(key, value)?;
        if changed.is_none() {
            if matches!(decision, Filtered::Keep) {
                continue;
            }
            charge(budget, index)?;
            let mut prefix = HashMap::with_capacity(index);
            for (&key, value) in source.iter().take(index) {
                prefix.insert(key, copy(value)?);
            }
            changed = Some(prefix);
        }
        if let Some(result) = &mut changed {
            match decision {
                Filtered::Keep => {
                    result.insert(key, copy(value)?);
                }
                Filtered::Replace(value) => {
                    result.insert(key, value);
                }
                Filtered::Remove => {}
            }
        }
    }
    Ok(changed)
}

/// Widening is used only by an isolated loop-progress trial; ordinary
/// reaching joins retain their exact primitive refinements.
#[derive(Clone, Copy)]
pub(super) enum CellJoin {
    Reaching,
    Widening,
}

impl CellJoin {
    fn merge(
        self,
        left: &Fact,
        right: &Fact,
        budget: &WorkBudget,
    ) -> Result<Option<Fact>, BudgetExceeded> {
        let joined = left.join(right, budget)?;
        if let (Self::Widening, Some(Fact::PartialPrimitive(facts))) = (self, joined.as_ref())
            && !left.same_fact(right, budget)?
        {
            // Different exact scalar values need not share their incidental
            // truthiness forever (for instance two positive loop counters).
            return Ok(Some(Fact::from_primitive_facts(
                crate::value_eval::ResultFacts::of_type(facts.types),
            )));
        }
        Ok(joined)
    }
}

impl CellStore {
    fn charge_copy(&self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if Rc::strong_count(&self.instances) > 1 {
            charge(budget, self.instances.capacity())?;
        }
        Ok(())
    }

    fn mutable_instance(
        &mut self,
        id: InstanceId,
        budget: &WorkBudget,
    ) -> Result<&mut InstanceCells, BudgetExceeded> {
        self.charge_copy(budget)?;
        let cells = Rc::make_mut(&mut self.instances).entry(id).or_default();
        if Rc::strong_count(cells) > 1 {
            charge_cells(cells, budget)?;
        }
        Ok(Rc::make_mut(cells))
    }

    pub(super) fn get(&self, id: CellId) -> Option<&Fact> {
        self.instances.get(&id.instance)?.get(&id.binding)
    }

    pub(super) fn insert(
        &mut self,
        id: CellId,
        value: Fact,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.mutable_instance(id.instance, budget)?
            .insert(id.binding, value);
        Ok(())
    }

    pub(super) fn remove(&mut self, id: CellId, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if self.get(id).is_some() {
            self.mutable_instance(id.instance, budget)?
                .remove(&id.binding);
        }
        Ok(())
    }

    pub(super) fn copy_instance(
        &mut self,
        from: InstanceId,
        to: InstanceId,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if let Some(cells) = self.instances.get(&from).cloned() {
            self.charge_copy(budget)?;
            Rc::make_mut(&mut self.instances).insert(to, cells);
        }
        Ok(())
    }

    pub(super) fn same_state(
        &self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        if Rc::ptr_eq(&self.instances, &other.instances) {
            return Ok(true);
        }
        if self.instances.len() != other.instances.len() {
            return Ok(false);
        }
        charge(budget, self.instances.capacity())?;
        for &id in self.instances.keys() {
            if !other.instances.contains_key(&id) || !self.same_instance(other, id, budget)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn same_instance(
        &self,
        other: &Self,
        id: InstanceId,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let (left, right) = match (self.instances.get(&id), other.instances.get(&id)) {
            (Some(left), Some(right)) => (left, right),
            (Some(cells), None) | (None, Some(cells)) => return Ok(cells.is_empty()),
            (None, None) => return Ok(true),
        };
        if Rc::ptr_eq(left, right) {
            return Ok(true);
        }
        if left.len() != right.len() {
            return Ok(false);
        }
        charge(budget, left.capacity())?;
        for (key, value) in left.iter() {
            let Some(old) = right.get(key) else {
                return Ok(false);
            };
            if !value.same_fact(old, budget)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn clear(&mut self) {
        clear_shared(&mut self.instances);
    }

    /// Drop every object edge and every primitive cell that an opaque
    /// operation can write. Reuse unchanged instance maps without cloning
    /// their values; copy only the surviving values of changed maps.
    pub(super) fn retain_primitives(
        &mut self,
        mut keep: impl FnMut(CellId) -> Result<bool, BudgetExceeded>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let changed = changed_map(
            &self.instances,
            budget,
            |instance, cells| {
                let filtered = changed_map(
                    cells,
                    budget,
                    |binding, fact| {
                        Ok(
                            if fact.is_primitive() && keep(CellId { instance, binding })? {
                                Filtered::Keep
                            } else {
                                Filtered::Remove
                            },
                        )
                    },
                    |fact| fact.copy(budget),
                )?;
                Ok(match filtered {
                    None => Filtered::Keep,
                    Some(filtered) if filtered.is_empty() => Filtered::Remove,
                    Some(filtered) => Filtered::Replace(Rc::new(filtered)),
                })
            },
            |cells| Ok(Rc::clone(cells)),
        )?;
        if let Some(instances) = changed {
            self.instances = Rc::new(instances);
        }
        Ok(())
    }

    pub(super) fn len(&self) -> usize {
        self.instances.len()
    }

    pub(super) fn capacity(&self) -> usize {
        self.instances.capacity()
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = InstanceId> + '_ {
        self.instances.keys().copied()
    }

    pub(super) fn instance(&self, id: InstanceId) -> Option<&InstanceCells> {
        self.instances.get(&id).map(Rc::as_ref)
    }

    pub(super) fn retain(
        &mut self,
        marked: &HashSet<InstanceId>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        charge(budget, self.instances.capacity())?;
        if self.instances.keys().any(|id| !marked.contains(id)) {
            self.charge_copy(budget)?;
            Rc::make_mut(&mut self.instances).retain(|id, _| marked.contains(id));
        }
        if self.instances.capacity()
            > self
                .instances
                .len()
                .saturating_mul(4)
                .max(MIN_COLLECTION_SIZE)
        {
            self.charge_copy(budget)?;
            Rc::make_mut(&mut self.instances).shrink_to_fit();
        }
        Ok(())
    }

    /// Preserve an absent instance's cells only when the instance was
    /// never born on that path. Absence of an individual cell in a shared
    /// instance always means its value is not proved.
    pub(super) fn join(
        &mut self,
        other: &Self,
        absent_left: impl Fn(InstanceId) -> Result<bool, BudgetExceeded>,
        absent_right: impl Fn(InstanceId) -> Result<bool, BudgetExceeded>,
        mode: CellJoin,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if Rc::ptr_eq(&self.instances, &other.instances) {
            return Ok(());
        }
        self.charge_copy(budget)?;
        charge(budget, self.capacity().saturating_add(other.capacity()))?;
        let instances = Rc::make_mut(&mut self.instances);
        let mut failure = Ok(());
        instances.retain(|&id, left| {
            if failure.is_err() {
                return true;
            }
            let Some(right) = other.instances.get(&id) else {
                return match absent_right(id) {
                    Ok(keep) => keep,
                    Err(error) => {
                        failure = Err(error);
                        true
                    }
                };
            };
            if Rc::ptr_eq(left, right) {
                return true;
            }
            failure = join_cells(left, right, mode, budget);
            true
        });
        failure?;
        for (&id, cells) in other.instances.iter() {
            if let std::collections::hash_map::Entry::Vacant(entry) = instances.entry(id)
                && absent_left(id)?
            {
                entry.insert(Rc::clone(cells));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn shares(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.instances, &other.instances)
    }
}

fn join_cells(
    left: &mut Rc<InstanceCells>,
    right: &InstanceCells,
    mode: CellJoin,
    budget: &WorkBudget,
) -> Result<(), BudgetExceeded> {
    charge(budget, left.capacity())?;
    if Rc::strong_count(left) > 1 {
        charge_cells(left, budget)?;
    }
    let mut failure = Ok(());
    Rc::make_mut(left).retain(|symbol, fact| {
        if failure.is_err() {
            return true;
        }
        let Some(right) = right.get(symbol) else {
            return false;
        };
        match mode.merge(fact, right, budget) {
            Ok(Some(joined)) => {
                *fact = joined;
                true
            }
            Ok(None) => false,
            Err(error) => {
                failure = Err(error);
                true
            }
        }
    });
    failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value_eval::Value;
    use work_budget::BudgetLimits;

    #[test]
    fn opaque_filter_preserves_selected_primitives_and_independent_snapshots()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("primitive-filter");
        let mut store = CellStore::default();
        let a = CellId::symbol(0, SymbolId::new(0));
        let b = CellId::symbol(0, SymbolId::new(1));
        let c = CellId::symbol(1, SymbolId::new(0));
        let d = CellId::symbol(2, SymbolId::new(0));
        store.insert(a, Fact::Primitive(Value::Number(7.0)), &budget)?;
        store.insert(b, Fact::Primitive(Value::Number(9.0)), &budget)?;
        store.insert(c, Fact::Primitive(Value::Bool(true)), &budget)?;
        store.insert(d, Fact::Objects(Rc::from([3])), &budget)?;
        let snapshot = store.clone();

        // The entire replacement is transactional, even when some earlier
        // predicates already selected cells for removal.
        let exhausted = WorkBudget::new("filter-failure", BudgetLimits::work(0));
        let mut visited = 0;
        assert!(
            store
                .retain_primitives(
                    |_| {
                        visited += 1;
                        if visited == 2 {
                            exhausted.consume(1)?;
                        }
                        Ok(false)
                    },
                    &budget
                )
                .is_err()
        );
        assert!(store.same_state(&snapshot, &budget)?);

        store.retain_primitives(|cell| Ok(cell != b), &budget)?;
        assert!(matches!(
            store.get(a),
            Some(Fact::Primitive(Value::Number(7.0)))
        ));
        assert!(matches!(
            store.get(c),
            Some(Fact::Primitive(Value::Bool(true)))
        ));
        assert!(store.get(b).is_none());
        assert!(store.get(d).is_none());
        assert!(matches!(
            snapshot.get(b),
            Some(Fact::Primitive(Value::Number(9.0)))
        ));
        assert!(matches!(snapshot.get(d), Some(Fact::Objects(_))));

        let retained = store.clone();
        store.retain_primitives(|_| Ok(true), &budget)?;
        assert!(store.same_state(&retained, &budget)?);
        Ok(())
    }
}
