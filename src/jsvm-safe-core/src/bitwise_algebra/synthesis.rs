//! Derive the entire bitwise result, not a catalog of guessed expressions.
//!
//! The admitted arithmetic form is an exact sum of independent per-bit
//! Boolean functions. Relative to the all-zero input, changing only one
//! input bit must either preserve the result or toggle that same output
//! bit. These observations determine all 32 Boolean truth tables, including
//! the negatively weighted sign bit. A carry, borrow, or out-of-range
//! result violates that certificate and cannot be rendered as bitwise logic.
use super::{Form, MAX_VARIABLES};
use oxc_semantic::Scoping;
use oxc_syntax::symbol::SymbolId;
use std::collections::BTreeMap;

fn signed_mask(mask: u32) -> i32 {
    i32::from_ne_bytes(mask.to_ne_bytes())
}

/// The constant offset is included in the zero-input evaluation. Independent
/// single-bit deltas uniquely determine the result for simultaneous inputs.
fn truth_tables(form: &Form, variables: &[SymbolId]) -> Option<BTreeMap<u16, u32>> {
    if variables.is_empty() || variables.len() > MAX_VARIABLES {
        return None;
    }
    let mut values = variables
        .iter()
        .map(|&id| (id, 0))
        .collect::<BTreeMap<_, _>>();
    let base = i32::try_from(form.evaluate(&values)?).ok()?;
    let mut groups = BTreeMap::<u16, u32>::new();
    for bit in 0..32 {
        let mask = 1u32 << bit;
        let signed = signed_mask(mask);
        let baseline = base & signed != 0;
        let mut table = u16::from(baseline);
        for selector in 1..(1usize << variables.len()) {
            for (index, &symbol) in variables.iter().enumerate() {
                values.insert(
                    symbol,
                    if selector & (1 << index) != 0 {
                        signed
                    } else {
                        0
                    },
                );
            }
            let value = form.evaluate(&values)?;
            let output = if value == i64::from(base) {
                baseline
            } else if value == i64::from(base ^ signed) {
                !baseline
            } else {
                return None;
            };
            table |= u16::from(output) << selector;
        }
        *groups.entry(table).or_default() |= mask;
    }
    Some(groups)
}

#[derive(Clone, Copy)]
enum Operator {
    Or,
    Xor,
    And,
}

impl Operator {
    const fn token(self) -> &'static str {
        match self {
            Self::Or => "|",
            Self::Xor => "^",
            Self::And => "&",
        }
    }

    const fn precedence(self) -> u8 {
        match self {
            Self::Or => 1,
            Self::Xor => 2,
            Self::And => 3,
        }
    }
}

/// Render with JavaScript's actual bitwise precedence. Equal-precedence
/// children use the same associative operator and need no extra brackets.
#[derive(Clone)]
struct Expr {
    text: String,
    precedence: u8,
}

impl Expr {
    fn atom(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            precedence: 5,
        }
    }

    fn at(&self, precedence: u8) -> String {
        if self.precedence < precedence {
            format!("({})", self.text)
        } else {
            self.text.clone()
        }
    }

    fn not(&self) -> Self {
        Self {
            text: format!("~{}", self.at(4)),
            precedence: 4,
        }
    }

    fn combine(&self, operator: Operator, right: &Self) -> Self {
        let precedence = operator.precedence();
        Self {
            text: format!(
                "{} {} {}",
                self.at(precedence),
                operator.token(),
                right.at(precedence)
            ),
            precedence,
        }
    }
}

fn choose(best: &mut Option<Expr>, candidate: Expr) {
    if best
        .as_ref()
        .is_none_or(|old| candidate.text.len() < old.text.len())
    {
        *best = Some(candidate);
    }
}

struct BooleanSynthesis<'a> {
    names: &'a [&'a str],
    full: u16,
    variables: Vec<u16>,
    cache: BTreeMap<u16, Expr>,
}

impl<'a> BooleanSynthesis<'a> {
    fn new(names: &'a [&'a str]) -> Option<Self> {
        if names.is_empty() || names.len() > MAX_VARIABLES {
            return None;
        }
        let selectors = 1usize << names.len();
        let full = u16::try_from((1u32 << selectors) - 1).ok()?;
        let variables = (0..names.len())
            .map(|index| {
                (0..selectors).fold(0u16, |table, selector| {
                    table | (u16::from(selector & (1 << index) != 0) << selector)
                })
            })
            .collect();
        Some(Self {
            names,
            full,
            variables,
            cache: BTreeMap::new(),
        })
    }

    /// Keep a full-width table for each cofactor; it is constant along the
    /// eliminated dimension. This gives one memo key per Boolean function.
    fn cofactors(&self, table: u16, index: usize) -> (u16, u16) {
        let mask = 1usize << index;
        (0..(1usize << self.names.len())).fold((0, 0), |(low, high), selector| {
            let lo = (table >> (selector & !mask)) & 1;
            let hi = (table >> (selector | mask)) & 1;
            (low | (lo << selector), high | (hi << selector))
        })
    }

    fn synthesize(&mut self, table: u16) -> Option<Expr> {
        if let Some(value) = self.cache.get(&table) {
            return Some(value.clone());
        }
        if table == 0 || table == self.full {
            return Some(Expr::atom(if table == 0 { "0" } else { "-1" }));
        }
        let mut best = None;
        for index in 0..self.names.len() {
            let x = Expr::atom(self.names[index]);
            if table == self.variables[index] {
                choose(&mut best, x);
                continue;
            }
            if table == self.full ^ self.variables[index] {
                choose(&mut best, x.not());
                continue;
            }
            let (lo, hi) = self.cofactors(table, index);
            if lo != hi {
                self.shannon(&mut best, &x, lo, hi)?;
            }
        }
        let result = best?;
        self.cache.insert(table, result.clone());
        Some(result)
    }

    fn shannon(&mut self, best: &mut Option<Expr>, x: &Expr, lo: u16, hi: u16) -> Option<()> {
        let low = self.synthesize(lo)?;
        let high = self.synthesize(hi)?;
        let nx = x.not();
        let candidate = if lo == 0 {
            x.combine(Operator::And, &high)
        } else if hi == 0 {
            nx.combine(Operator::And, &low)
        } else if lo == self.full {
            nx.combine(Operator::Or, &high)
        } else if hi == self.full {
            x.combine(Operator::Or, &low)
        } else if lo ^ hi == self.full {
            x.combine(Operator::Xor, &low)
        } else {
            // Sum of products, product of sums and the two XOR-multiplexer
            // forms cover the same truth table with different text costs.
            let product = nx
                .combine(Operator::And, &low)
                .combine(Operator::Or, &x.combine(Operator::And, &high));
            choose(best, product);
            let sum = x
                .combine(Operator::Or, &low)
                .combine(Operator::And, &nx.combine(Operator::Or, &high));
            choose(best, sum);
            let delta = self.synthesize(lo ^ hi)?;
            choose(
                best,
                high.combine(Operator::Xor, &nx.combine(Operator::And, &delta)),
            );
            low.combine(Operator::Xor, &x.combine(Operator::And, &delta))
        };
        choose(best, candidate);
        Some(())
    }

    fn masked(&mut self, table: u16, mask: u32) -> Option<Expr> {
        if mask == 0 || table == 0 {
            return Some(Expr::atom("0"));
        }
        if table == self.full {
            return Some(Expr::atom(signed_mask(mask).to_string()));
        }
        let expression = self.synthesize(table)?;
        Some(if mask == u32::MAX {
            expression
        } else {
            expression.combine(Operator::And, &Expr::atom(signed_mask(mask).to_string()))
        })
    }

    /// OR of disjoint mask groups. Bits already forced true by a constant
    /// term may be included in another mask without changing the result.
    fn grouped_or(&mut self, groups: &BTreeMap<u16, u32>) -> Option<Expr> {
        let ones = groups.get(&self.full).copied().unwrap_or(0);
        let mut output: Option<Expr> = None;
        for (&table, &mask) in groups {
            if table == 0 {
                continue;
            }
            let mut term = self.masked(table, mask)?;
            let widened = self.masked(table, mask | ones)?;
            if widened.text.len() < term.text.len() {
                term = widened;
            }
            output =
                Some(output.map_or_else(|| term.clone(), |old| old.combine(Operator::Or, &term)));
        }
        Some(output.unwrap_or_else(|| Expr::atom("0")))
    }

    /// A base Boolean function may be cheaper than separate masks, with
    /// disjoint XOR corrections for all bits that use a different function.
    fn grouped_xor(&mut self, groups: &BTreeMap<u16, u32>, base: u16) -> Option<Expr> {
        let mut output = self.synthesize(base)?;
        for (&table, &mask) in groups {
            let delta = base ^ table;
            if delta != 0 {
                output = output.combine(Operator::Xor, &self.masked(delta, mask)?);
            }
        }
        Some(output)
    }

    fn assemble(&mut self, groups: &BTreeMap<u16, u32>) -> Option<Expr> {
        let mut best = Some(self.grouped_or(groups)?);
        if groups.len() > 1 {
            let complement = groups
                .iter()
                .map(|(&table, &mask)| (self.full ^ table, mask))
                .collect();
            choose(&mut best, self.grouped_or(&complement)?.not());
            for &base in groups.keys().filter(|&&base| base != 0) {
                choose(&mut best, self.grouped_xor(groups, base)?);
            }
        }
        best
    }
}

pub(super) fn recover(form: &Form, scoping: &Scoping) -> Option<String> {
    let variables = form.variables.iter().copied().collect::<Vec<_>>();
    let groups = truth_tables(form, &variables)?;
    let names = variables
        .iter()
        .map(|&id| scoping.symbol_name(id))
        .collect::<Vec<_>>();
    Some(BooleanSynthesis::new(&names)?.assemble(&groups)?.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value_eval::{eval_with_resolver, Value};
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{Expression, Statement};
    use oxc_span::SourceType;

    fn evaluate_rendered(
        expression: &Expression<'_>,
        names: &[&str],
        values: &[i32],
    ) -> Option<i32> {
        let Value::Number(result) = eval_with_resolver(expression, &|expr| {
            let Expression::Identifier(identifier) = expr else {
                return None;
            };
            let index = names.iter().position(|&name| identifier.name == name)?;
            Some(Value::Number(f64::from(values[index])))
        })?
        else {
            return None;
        };
        let result = crate::numeric::exact_i64(result)?;
        i32::try_from(result).ok()
    }

    fn assert_boolean_table(synthesis: &mut BooleanSynthesis<'_>, table: u16) {
        let result = synthesis
            .synthesize(table)
            .unwrap_or_else(|| unreachable!("{table:#x}"));
        let source = format!("{};", result.text);
        let allocator = Allocator::default();
        let program = crate::parse_as(&allocator, &source, SourceType::cjs())
            .unwrap_or_else(|| unreachable!("{source}"));
        let [Statement::ExpressionStatement(expression)] = program.body.as_slice() else {
            unreachable!("{source}");
        };
        for selector in 0..(1usize << synthesis.names.len()) {
            let values = (0..synthesis.names.len())
                .map(|index| if selector & (1 << index) != 0 { -1 } else { 0 })
                .collect::<Vec<_>>();
            let expected = if table & (1 << selector) != 0 { -1 } else { 0 };
            assert_eq!(
                evaluate_rendered(&expression.expression, synthesis.names, &values),
                Some(expected),
                "{table:#x}, {selector}: {source}"
            );
        }
    }

    #[test]
    fn all_three_input_boolean_functions_have_correct_renderings() {
        let names = ["a", "b", "c"];
        let mut synthesis = BooleanSynthesis::new(&names).unwrap_or_else(|| unreachable!());
        for table in 0..=255 {
            assert_boolean_table(&mut synthesis, table);
        }
    }

    fn next_word(state: &mut u64) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        u32::try_from(*state & u64::from(u32::MAX)).unwrap_or_default()
    }

    #[test]
    fn four_input_functions_and_signed_mask_groups_roundtrip() {
        let names = ["a", "b", "c", "d"];
        let mut synthesis = BooleanSynthesis::new(&names).unwrap_or_else(|| unreachable!());
        let mut state = 0x1234_5678_9abc_def0;
        for _ in 0..512 {
            let table =
                u16::try_from(next_word(&mut state) & u32::from(u16::MAX)).unwrap_or_default();
            assert_boolean_table(&mut synthesis, table);
        }
        for _ in 0..128 {
            let tables = [
                0,
                u16::MAX,
                0xaaaa,
                u16::try_from(next_word(&mut state) & u32::from(u16::MAX)).unwrap_or_default(),
            ];
            let mut groups = BTreeMap::<u16, u32>::new();
            for bit in 0..32 {
                let index = usize::try_from(next_word(&mut state) & 3).unwrap_or_default();
                *groups.entry(tables[index]).or_default() |= 1u32 << bit;
            }
            let rendered = synthesis
                .assemble(&groups)
                .unwrap_or_else(|| unreachable!());
            let source = format!("{};", rendered.text);
            let allocator = Allocator::default();
            let program = crate::parse_as(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(expression)] = program.body.as_slice() else {
                unreachable!("{source}");
            };
            for _ in 0..8 {
                let values = std::array::from_fn::<_, 4, _>(|_| signed_mask(next_word(&mut state)));
                let mut expected = 0u32;
                for (&table, &mask) in &groups {
                    for bit in 0..32 {
                        let bit_mask = 1u32 << bit;
                        if mask & bit_mask == 0 {
                            continue;
                        }
                        let selector =
                            values
                                .iter()
                                .enumerate()
                                .fold(0usize, |selector, (index, &value)| {
                                    selector
                                        | (usize::from(value & signed_mask(bit_mask) != 0) << index)
                                });
                        if table & (1 << selector) != 0 {
                            expected |= bit_mask;
                        }
                    }
                }
                assert_eq!(
                    evaluate_rendered(&expression.expression, &names, &values),
                    Some(signed_mask(expected)),
                    "{groups:?}: {source}"
                );
            }
        }
    }
}
