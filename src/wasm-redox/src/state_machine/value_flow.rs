//! Indexed value flow over an immutable, fully expanded module.
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
};
use waffle::{Block, Func, FunctionBody, Module, Operator, Terminator, Value, ValueDef};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

#[derive(Default)]
struct Incoming {
    edges: Vec<(Block, Value)>,
    values: Vec<Value>,
}

pub(super) struct ValueFlow<'a> {
    pub(super) body: &'a FunctionBody,
    incoming: BTreeMap<Value, Incoming>,
    // Candidate two-arm diamonds keyed by their predecessor pair.
    diamonds: BTreeMap<(Block, Block), Vec<(Value, Block)>>,
}

impl<'a> ValueFlow<'a> {
    fn build(body: &'a FunctionBody, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        let mut poller = BudgetPoller::new(budget, 128);
        let mut incoming = BTreeMap::<Value, Incoming>::new();
        let mut predecessors = BTreeMap::<Block, BTreeSet<Block>>::new();
        for (block, definition) in body.blocks.entries() {
            if !poller.poll(1) {
                break;
            }
            definition.terminator.visit_targets(|target| {
                if !poller.poll(1) {
                    return;
                }
                predecessors.entry(target.block).or_default().insert(block);
                for ((_, parameter), argument) in
                    body.blocks[target.block].params.iter().zip(&target.args)
                {
                    if !poller.poll(1) {
                        break;
                    }
                    let parameter = body.resolve_alias(*parameter);
                    let argument = body.resolve_alias(*argument);
                    incoming
                        .entry(parameter)
                        .or_default()
                        .edges
                        .push((block, argument));
                }
            });
        }
        poller.finish()?;
        for entry in incoming.values_mut() {
            if !poller.poll(entry.edges.len() as u64) {
                break;
            }
            entry.edges.sort_unstable();
            entry.edges.dedup();
            entry.values = entry.edges.iter().map(|(_, value)| *value).collect();
            entry.values.sort_unstable();
            entry.values.dedup();
        }
        poller.finish()?;

        let mut reachable = BTreeSet::new();
        let mut queue = VecDeque::from([body.entry]);
        while let Some(block) = queue.pop_front() {
            if !poller.poll(1) {
                break;
            }
            if reachable.insert(block) {
                body.blocks[block]
                    .terminator
                    .visit_targets(|target| queue.push_back(target.block));
            }
        }
        poller.finish()?;
        let mut diamonds = BTreeMap::<_, Vec<_>>::new();
        for (block, definition) in body.blocks.entries() {
            if !poller.poll(1) {
                break;
            }
            if !reachable.contains(&block) {
                continue;
            }
            let Terminator::CondBr {
                cond,
                if_true,
                if_false,
            } = &definition.terminator
            else {
                continue;
            };
            let (left, right) = (if_true.block, if_false.block);
            if left == right {
                continue;
            }
            let sole_predecessor = |target| {
                predecessors.get(&target).is_some_and(|preds| {
                    preds
                        .iter()
                        .filter(|pred| reachable.contains(pred))
                        .copied()
                        .eq([block])
                })
            };
            if sole_predecessor(left) && sole_predecessor(right) {
                let key = (left.min(right), left.max(right));
                diamonds
                    .entry(key)
                    .or_default()
                    .push((body.resolve_alias(*cond), left));
            }
        }
        poller.finish()?;
        Ok(Self {
            body,
            incoming,
            diamonds,
        })
    }

    /// Every predecessor argument, including a self edge for fixed-point analyses.
    pub(super) fn all_incoming_values(&self, value: Value) -> &[Value] {
        self.incoming
            .get(&self.body.resolve_alias(value))
            .map_or(&[], |entry| entry.values.as_slice())
    }

    /// A transparent-origin query ignores identity-carrying self edges.
    pub(super) fn origins(&self, value: Value) -> impl Iterator<Item = Value> + '_ {
        let value = self.body.resolve_alias(value);
        self.all_incoming_values(value)
            .iter()
            .copied()
            .filter(move |incoming| *incoming != value)
    }

    pub(super) fn unique_origin(&self, value: Value) -> Option<Value> {
        let mut origins = self.origins(value);
        let first = origins.next()?;
        origins.next().is_none().then_some(first)
    }

    pub(super) fn conditional_phi_inputs(&self, value: Value) -> Option<(Value, Value, Value)> {
        let value = self.body.resolve_alias(value);
        let mut edges = self
            .incoming
            .get(&value)?
            .edges
            .iter()
            .copied()
            .filter(|(_, argument)| *argument != value);
        let (left, left_value) = edges.next()?;
        let (right, right_value) = edges.next()?;
        if left == right || edges.next().is_some() {
            return None;
        }
        let candidates = self.diamonds.get(&(left, right))?;
        let mut result = None;
        for &(condition, true_block) in candidates {
            let candidate = if true_block == left {
                (condition, left_value, right_value)
            } else {
                (condition, right_value, left_value)
            };
            if result.is_some_and(|previous| previous != candidate) {
                return None;
            }
            result = Some(candidate);
        }
        result
    }

    /// Stop at the first nontransparent or ambiguous value (or depth boundary).
    pub(super) fn transparent_origin(&self, value: Value, depth: usize) -> Value {
        let mut value = self.body.resolve_alias(value);
        for _ in 0..depth {
            let next = match &self.body.values[value] {
                ValueDef::PickOutput(source, 0, _) => Some(*source),
                ValueDef::BlockParam(..) => self.unique_origin(value),
                _ => None,
            };
            let Some(next) = next else {
                break;
            };
            value = self.body.resolve_alias(next);
        }
        value
    }

    /// Resolve a call result without changing the caller's phi policy.
    pub(super) fn call_origin(
        &self,
        value: Value,
        depth: usize,
        allow_phi: bool,
    ) -> Option<(Func, &'a [Value])> {
        let mut value = self.body.resolve_alias(value);
        for _ in 0..depth {
            value = match &self.body.values[value] {
                ValueDef::Operator(Operator::Call { function_index }, args, _) => {
                    return Some((*function_index, &self.body.arg_pool[*args]));
                }
                ValueDef::PickOutput(source, 0, _) => self.body.resolve_alias(*source),
                ValueDef::BlockParam(..) if allow_phi => self.unique_origin(value)?,
                _ => return None,
            };
        }
        None
    }
}

/// A module-wide lazy inventory. Each immutable function's index is built
/// once and shared by recognition, copied-input proofs, alignment and rendering.
pub(super) struct ModuleFlows<'m, 'a, 'b> {
    pub(super) module: &'m Module<'a>,
    pub(super) budget: &'b WorkBudget,
    cache: RefCell<BTreeMap<Func, Rc<ValueFlow<'m>>>>,
}

impl<'m, 'a, 'b> ModuleFlows<'m, 'a, 'b> {
    pub(super) const fn new(module: &'m Module<'a>, budget: &'b WorkBudget) -> Self {
        Self {
            module,
            budget,
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    pub(super) fn get(&self, function: Func) -> Result<Option<Rc<ValueFlow<'m>>>, BudgetExceeded> {
        self.budget.checkpoint()?;
        if let Some(flow) = self.cache.borrow().get(&function) {
            return Ok(Some(Rc::clone(flow)));
        }
        let Some(body) = self.module.funcs[function].body() else {
            return Ok(None);
        };
        let flow = Rc::new(ValueFlow::build(body, self.budget)?);
        self.cache.borrow_mut().insert(function, Rc::clone(&flow));
        Ok(Some(flow))
    }
}
