//! Demand-driven guaranteed alignment facts over immutable WASM SSA.
use super::ir::i32_const;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use waffle::{Func, FunctionBody, Module, Operator, Terminator, Type, Value, ValueDef};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

const BITS: u32 = u32::BITS;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Value(Func, Value),
    Return(Func),
}

#[derive(Clone, Copy)]
enum Transfer {
    Constant(u32),
    Minimum,
    Maximum,
    Multiply,
    ShiftLeft(u32),
    ShiftRight(u32),
}

struct Rule {
    transfer: Transfer,
    inputs: Vec<Key>,
}

impl Rule {
    const fn constant(bits: u32) -> Self {
        Self {
            transfer: Transfer::Constant(bits),
            inputs: Vec::new(),
        }
    }

    fn from_inputs(transfer: Transfer, inputs: Vec<Key>) -> Self {
        if inputs.is_empty() {
            Self::constant(0)
        } else {
            Self { transfer, inputs }
        }
    }

    fn unary(transfer: Transfer, input: Key) -> Self {
        Self {
            transfer,
            inputs: vec![input],
        }
    }

    fn evaluate(&self, facts: &BTreeMap<Key, Fact>) -> u32 {
        let bits = self.inputs.iter().map(|key| facts[key].bits);
        match self.transfer {
            Transfer::Constant(bits) => bits,
            Transfer::Minimum => bits.min().unwrap_or(0),
            Transfer::Maximum => bits.max().unwrap_or(0),
            Transfer::Multiply => bits.fold(0u32, |sum, bits| sum.saturating_add(bits).min(BITS)),
            Transfer::ShiftLeft(shift) => bits.min().unwrap_or(0).saturating_add(shift).min(BITS),
            Transfer::ShiftRight(shift) => {
                let input = bits.min().unwrap_or(0);
                if input == BITS {
                    BITS
                } else {
                    input.saturating_sub(shift)
                }
            }
        }
    }
}

struct Fact {
    rule: Rule,
    bits: u32,
    users: Vec<Key>,
}

type PhiInputs = BTreeMap<Value, Vec<Value>>;

/// A snapshot-scoped alignment analysis. Facts describe all normal executions
/// of an SSA value, not one particular input or call path. The finite domain
/// starts at the most precise bound and monotonically weakens it until every
/// dependency constraint is satisfied, including loop-carried values and
/// mutually recursive return summaries.
pub(super) struct AlignmentAnalysis<'m, 'a, 'b> {
    pub(super) module: &'m Module<'a>,
    root: Func,
    budget: &'b WorkBudget,
    facts: BTreeMap<Key, Fact>,
    phis: BTreeMap<Func, PhiInputs>,
}

fn index_phis(body: &FunctionBody, poller: &mut BudgetPoller) -> Result<PhiInputs, BudgetExceeded> {
    let mut inputs = PhiInputs::new();
    for (_, block) in body.blocks.entries() {
        if !poller.poll(1) {
            break;
        }
        block.terminator.visit_targets(|target| {
            for ((_, parameter), argument) in
                body.blocks[target.block].params.iter().zip(&target.args)
            {
                if !poller.poll(1) {
                    break;
                }
                let parameter = body.resolve_alias(*parameter);
                let argument = body.resolve_alias(*argument);
                inputs.entry(parameter).or_default().push(argument);
            }
        });
    }
    poller.finish()?;
    for values in inputs.values_mut() {
        values.sort_unstable();
        values.dedup();
    }
    Ok(inputs)
}

fn single_i32_return(module: &Module<'_>, function: Func) -> bool {
    module.signatures[module.funcs[function].sig()]
        .returns
        .as_slice()
        == [Type::I32]
}

fn return_rule(
    module: &Module<'_>,
    function: Func,
    poller: &mut BudgetPoller,
) -> Result<Rule, BudgetExceeded> {
    let Some(body) = module.funcs[function].body() else {
        return Ok(Rule::constant(0));
    };
    if !single_i32_return(module, function) {
        return Ok(Rule::constant(0));
    }
    let mut inputs = Vec::new();
    for (_, block) in body.blocks.entries() {
        if !poller.poll(1) {
            break;
        }
        if let Terminator::Return { values } = &block.terminator {
            let [value] = values.as_slice() else {
                return Ok(Rule::constant(0));
            };
            inputs.push(Key::Value(function, *value));
        }
    }
    poller.finish()?;
    Ok(Rule::from_inputs(Transfer::Minimum, inputs))
}

fn operator_rule(function: Func, body: &FunctionBody, operator: &Operator, args: &[Value]) -> Rule {
    let key = |value| Key::Value(function, value);
    let transfer = match operator {
        Operator::I32Const { value } => return Rule::constant(value.trailing_zeros()),
        Operator::I32Add | Operator::I32Sub | Operator::I32Or | Operator::I32Xor => {
            Transfer::Minimum
        }
        Operator::I32Mul => Transfer::Multiply,
        Operator::I32And => Transfer::Maximum,
        Operator::I32Shl | Operator::I32ShrS | Operator::I32ShrU => {
            let [input, shift] = args else {
                return Rule::constant(0);
            };
            let Some(shift) = i32_const(body, *shift) else {
                return Rule::constant(0);
            };
            let transfer = if matches!(operator, Operator::I32Shl) {
                Transfer::ShiftLeft(shift & 31)
            } else {
                Transfer::ShiftRight(shift & 31)
            };
            return Rule::unary(transfer, key(*input));
        }
        Operator::Select | Operator::TypedSelect { .. } => {
            let [left, right, _] = args else {
                return Rule::constant(0);
            };
            return Rule::from_inputs(Transfer::Minimum, vec![key(*left), key(*right)]);
        }
        Operator::Call { function_index } => {
            return Rule::unary(Transfer::Minimum, Key::Return(*function_index));
        }
        _ => return Rule::constant(0),
    };
    let [left, right] = args else {
        return Rule::constant(0);
    };
    Rule::from_inputs(transfer, vec![key(*left), key(*right)])
}

impl<'m, 'a, 'b> AlignmentAnalysis<'m, 'a, 'b> {
    pub(super) const fn new(module: &'m Module<'a>, root: Func, budget: &'b WorkBudget) -> Self {
        Self {
            module,
            root,
            budget,
            facts: BTreeMap::new(),
            phis: BTreeMap::new(),
        }
    }

    fn value_rule(
        &mut self,
        function: Func,
        value: Value,
        poller: &mut BudgetPoller,
    ) -> Result<Rule, BudgetExceeded> {
        let Some(body) = self.module.funcs[function].body() else {
            return Ok(Rule::constant(0));
        };
        let key = |value| Key::Value(function, value);
        let rule = match &body.values[value] {
            ValueDef::Alias(alias) => Rule::unary(Transfer::Minimum, key(*alias)),
            ValueDef::BlockParam(block, _, Type::I32) if *block != body.entry => {
                if let std::collections::btree_map::Entry::Vacant(entry) = self.phis.entry(function)
                {
                    entry.insert(index_phis(body, poller)?);
                }
                let inputs = self.phis[&function]
                    .get(&value)
                    .into_iter()
                    .flatten()
                    .copied()
                    .map(key)
                    .collect();
                Rule::from_inputs(Transfer::Minimum, inputs)
            }
            ValueDef::Operator(operator, args, types) if body.type_pool[*types] == [Type::I32] => {
                operator_rule(function, body, operator, &body.arg_pool[*args])
            }
            ValueDef::PickOutput(source, 0, Type::I32) => {
                let source = body.resolve_alias(*source);
                if let ValueDef::Operator(Operator::Call { function_index }, _, _) =
                    &body.values[source]
                {
                    Rule::unary(Transfer::Minimum, Key::Return(*function_index))
                } else {
                    Rule::constant(0)
                }
            }
            _ => Rule::constant(0),
        };
        Ok(rule)
    }

    fn discover(
        &mut self,
        root: Key,
        poller: &mut BudgetPoller,
    ) -> Result<Vec<Key>, BudgetExceeded> {
        let mut pending = vec![root];
        let mut new = Vec::new();
        while let Some(key) = pending.pop() {
            if !poller.poll(1) {
                break;
            }
            if self.facts.contains_key(&key) {
                continue;
            }
            let rule = match key {
                Key::Value(function, value) => self.value_rule(function, value, poller)?,
                Key::Return(function) => return_rule(self.module, function, poller)?,
            };
            pending.extend(rule.inputs.iter().copied());
            self.facts.insert(
                key,
                Fact {
                    rule,
                    bits: BITS,
                    users: Vec::new(),
                },
            );
            new.push(key);
        }
        poller.finish()?;
        // Previously solved facts are immutable constraints; only the newly
        // discovered dependencies need to be attached to their reverse edges.
        for &key in &new {
            if !poller.poll(1) {
                break;
            }
            let inputs = self.facts[&key].rule.inputs.clone();
            for input in inputs {
                if !poller.poll(1) {
                    break;
                }
                self.facts
                    .entry(input)
                    .and_modify(|fact| fact.users.push(key));
            }
        }
        poller.finish()?;
        Ok(new)
    }

    fn solve(&mut self, root: Key) -> Result<u32, BudgetExceeded> {
        let mut poller = BudgetPoller::new(self.budget, 128);
        let new = self.discover(root, &mut poller)?;
        let mut queued = new.iter().copied().collect::<BTreeSet<_>>();
        let mut work = VecDeque::from(new);
        while let Some(key) = work.pop_front() {
            if !poller.poll(1) {
                break;
            }
            queued.remove(&key);
            let bits = self.facts[&key].rule.evaluate(&self.facts);
            if let Some(fact) = self.facts.get_mut(&key)
                && bits < fact.bits
            {
                fact.bits = bits;
                for &user in &fact.users {
                    if !poller.poll(1) {
                        break;
                    }
                    if queued.insert(user) {
                        work.push_back(user);
                    }
                }
            }
        }
        poller.finish()?;
        Ok(self.facts[&root].bits)
    }

    pub(super) fn guaranteed_bits(&mut self, value: Value) -> Result<u32, BudgetExceeded> {
        self.solve(Key::Value(self.root, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use waffle::{FrontendOptions, entity::EntityRef};

    fn assert_return_bits(source: &str, expected: &[(usize, u32)]) -> Result<()> {
        let bytes = wat::parse_str(source)?;
        let mut module = Module::from_wasm_bytes(&bytes, &FrontendOptions::default())?;
        module.expand_all_funcs()?;
        let budget = WorkBudget::unlimited("alignment-test");
        let mut analysis = AlignmentAnalysis::new(&module, Func::new(0), &budget);
        for &(function, bits) in expected {
            assert_eq!(
                analysis.solve(Key::Return(Func::new(function)))?,
                bits,
                "function {function}"
            );
        }
        Ok(())
    }

    #[test]
    fn loop_alignment_is_a_fixed_point_not_a_recursive_guess() -> Result<()> {
        assert_return_bits(
            r"(module
            (func (param $count i32) (param $input i32) (result i32)
                (local $v i32)
                local.get $input i32.const -8 i32.and local.set $v
                block $exit
                    loop $again
                        local.get $count i32.eqz br_if $exit
                        local.get $v i32.const 8 i32.add local.set $v
                        local.get $count i32.const 1 i32.sub local.set $count
                        br $again
                    end
                end
                local.get $v)
            (func (param $count i32) (param $input i32) (result i32)
                (local $v i32)
                local.get $input i32.const -8 i32.and local.set $v
                block $exit
                    loop $again
                        local.get $count i32.eqz br_if $exit
                        local.get $v i32.const 1 i32.shr_u local.set $v
                        local.get $count i32.const 1 i32.sub local.set $count
                        br $again
                    end
                end
                local.get $v)
            (func (param i32 i32 i32) (result i32)
                local.get 0 i32.const -8 i32.and
                local.get 1 i32.const -16 i32.and
                local.get 2 select))",
            &[(0, 3), (1, 0), (2, 3)],
        )
    }

    #[test]
    fn summaries_join_every_normal_return_including_recursive_calls() -> Result<()> {
        assert_return_bits(
            r"(module
            (func $a (param i32) (result i32)
                local.get 0 i32.eqz
                if (result i32) i32.const 16
                else local.get 0 i32.const 1 i32.sub call $b end)
            (func $b (param i32) (result i32)
                local.get 0 i32.eqz
                if (result i32) i32.const 24
                else local.get 0 i32.const 1 i32.sub call $a end)
            (func (param i32) (result i32)
                local.get 0 call $a i32.const 1 i32.shr_u))",
            &[(2, 2), (0, 3), (1, 3)],
        )
    }

    #[test]
    fn unknown_returns_and_exact_zero_are_not_confused() -> Result<()> {
        assert_return_bits(
            r#"(module
            (import "host" "unknown" (func $unknown (result i32)))
            (func (result i32) call $unknown i32.const -4 i32.and)
            (func (result i32) i32.const 0 i32.const 13 i32.shr_s)
            (func (param i32) (result i32) local.get 0 i32.const 35 i32.shl)
            (func (param i32) (result i32)
                local.get 0 i32.const 8 i32.mul i32.const 16 i32.add)
            (func (param i32) (result i32)
                local.get 0 i32.const -8 i32.and call $unknown i32.or))"#,
            &[(1, 2), (2, 32), (3, 3), (4, 3), (5, 0)],
        )
    }
}
