//! Derive the entire bitwise result, not a catalog of guessed expressions.
//!
//! The admitted arithmetic form is an exact sum of independent per-bit
//! Boolean functions. Relative to the all-zero input, changing only one
//! input bit must either preserve the result or toggle that same output
//! bit. These observations determine all 32 Boolean truth tables, including
//! the negatively weighted sign bit. A carry, borrow, or out-of-range
//! result violates that certificate and cannot be rendered as bitwise logic.
use super::{Form, MAX_VARIABLES, NumericKind, OperandFacts};
use oxc_syntax::symbol::SymbolId;
use std::collections::BTreeMap;

const fn signed_mask(mask: u32) -> i32 {
    i32::from_ne_bytes(mask.to_ne_bytes())
}

fn selector_tables(count: usize) -> Option<(u16, Vec<u16>)> {
    if count == 0 || count > MAX_VARIABLES {
        return None;
    }
    let selectors = 1usize << count;
    let full = u16::try_from((1u32 << selectors) - 1).ok()?;
    let tables = (0..count)
        .map(|index| {
            (0..selectors).fold(0u16, |table, selector| {
                table | (u16::from(selector & (1 << index) != 0) << selector)
            })
        })
        .collect();
    Some((full, tables))
}

/// Evaluate each bitwise subexpression over all Boolean assignments in
/// parallel. Each table bit is one selector, not one JavaScript word bit.
fn bit_table(
    bits: &super::Bits,
    mask: i32,
    full: u16,
    variables: &BTreeMap<SymbolId, u16>,
) -> Option<u16> {
    use super::Bits::{And, Constant, Not, Or, Variable, Xor};
    Some(match bits {
        Variable(symbol) => *variables.get(symbol)?,
        Constant(value) => {
            if value & mask != 0 {
                full
            } else {
                0
            }
        }
        Not(inner) => full ^ bit_table(inner, mask, full, variables)?,
        And(a, b) => bit_table(a, mask, full, variables)? & bit_table(b, mask, full, variables)?,
        Or(a, b) => bit_table(a, mask, full, variables)? | bit_table(b, mask, full, variables)?,
        Xor(a, b) => bit_table(a, mask, full, variables)? ^ bit_table(b, mask, full, variables)?,
    })
}

fn bit_coefficients(
    form: &Form,
    mask: i32,
    full: u16,
    variables: &BTreeMap<SymbolId, u16>,
) -> Option<[i64; 16]> {
    let mut coefficients = [0i64; 16];
    for (coefficient, bits) in &form.terms {
        let mut table = bit_table(bits, mask, full, variables)?;
        while table != 0 {
            let selector = usize::try_from(table.trailing_zeros()).ok()?;
            coefficients[selector] = coefficients[selector].checked_add(*coefficient)?;
            table &= table - 1;
        }
    }
    Some(coefficients)
}

/// The constant offset is included in the zero-input evaluation. The
/// coefficient of a signed bit weight can change by exactly zero or by the
/// one unit that toggles the corresponding baseline output bit. Checking
/// coefficients directly avoids repeating whole-word evaluations per selector.
fn truth_tables(form: &Form, variables: &[SymbolId]) -> Option<BTreeMap<u16, u32>> {
    let (full, tables) = selector_tables(variables.len())?;
    let bindings = variables
        .iter()
        .copied()
        .zip(tables)
        .collect::<BTreeMap<_, _>>();
    let mut coefficients = Vec::with_capacity(32);
    let mut base = form.constant;
    for bit in 0..32 {
        let signed = signed_mask(1u32 << bit);
        let values = bit_coefficients(form, signed, full, &bindings)?;
        base = base.checked_add(i64::from(signed).checked_mul(values[0])?)?;
        coefficients.push(values);
    }
    let base = i32::try_from(base).ok()?;
    let mut groups = BTreeMap::<u16, u32>::new();
    for (bit, values) in coefficients.iter().enumerate() {
        let mask = 1u32 << bit;
        let baseline = base & signed_mask(mask) != 0;
        let toggle = if baseline { -1 } else { 1 };
        let mut table = 0u16;
        for (selector, &coefficient) in values[..(1usize << variables.len())].iter().enumerate() {
            let delta = coefficient.checked_sub(values[0])?;
            let output = if delta == 0 {
                baseline
            } else if delta == toggle {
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

/// The constant offset is included in the zero-input evaluation. Independent
/// single-bit deltas uniquely determine the result for simultaneous inputs.
#[cfg(test)]
fn scalar_truth_tables(form: &Form, variables: &[SymbolId]) -> Option<BTreeMap<u16, u32>> {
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
    raw_variable: Option<usize>,
}

impl Expr {
    fn atom(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            precedence: 5,
            raw_variable: None,
        }
    }

    fn variable(name: &str, index: usize) -> Self {
        Self {
            raw_variable: Some(index),
            ..Self::atom(name)
        }
    }

    /// A standalone Number variable must explicitly retain the conversion
    /// that every bitwise operator would otherwise perform automatically.
    fn into_value(self, variables: &[SymbolId], facts: &OperandFacts<'_>) -> Option<String> {
        if let Some(index) = self.raw_variable {
            match facts.kind(*variables.get(index)?) {
                NumericKind::Int32 => {}
                NumericKind::Number => return Some(format!("{} | 0", self.text)),
                NumericKind::Unknown => return None,
            }
        }
        Some(self.text)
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
            raw_variable: None,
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
            raw_variable: None,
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
        let (full, variables) = selector_tables(names.len())?;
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
            let x = Expr::variable(self.names[index], index);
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

pub(super) fn recover(form: &Form, facts: &OperandFacts<'_>) -> Option<String> {
    let variables = form.variables.iter().copied().collect::<Vec<_>>();
    let groups = truth_tables(form, &variables)?;
    let names = variables
        .iter()
        .map(|&id| facts.scoping.symbol_name(id))
        .collect::<Vec<_>>();
    BooleanSynthesis::new(&names)?
        .assemble(&groups)?
        .into_value(&variables, facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value_eval::{Value, eval_with_resolver};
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
        let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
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
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(expression)] = program.body.as_slice() else {
                unreachable!("{source}");
            };
            for _ in 0..8 {
                let values = std::array::from_fn::<_, 4, _>(|_| signed_mask(next_word(&mut state)));
                assert_eq!(
                    evaluate_rendered(&expression.expression, &names, &values),
                    Some(word_from_tables(&groups, &values)),
                    "{groups:?}: {source}"
                );
            }
        }
    }
    fn word_from_tables(groups: &BTreeMap<u16, u32>, values: &[i32]) -> i32 {
        let mut expected = 0u32;
        for (&table, &mask) in groups {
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
                            selector | (usize::from(value & signed_mask(bit_mask) != 0) << index)
                        });
                if table & (1 << selector) != 0 {
                    expected |= bit_mask;
                }
            }
        }
        signed_mask(expected)
    }

    fn random_bits(state: &mut u64, variables: &[SymbolId], depth: usize) -> super::super::Bits {
        use super::super::Bits;
        if depth == 0 || next_word(state).trailing_zeros() >= 2 {
            return if next_word(state) & 1 == 0 {
                Bits::Constant(signed_mask(next_word(state)))
            } else {
                let index = usize::try_from(next_word(state)).unwrap_or_default() % variables.len();
                Bits::Variable(variables[index])
            };
        }
        let left = Box::new(random_bits(state, variables, depth - 1));
        match next_word(state) & 3 {
            0 => Bits::Not(left),
            1 => Bits::And(left, Box::new(random_bits(state, variables, depth - 1))),
            2 => Bits::Or(left, Box::new(random_bits(state, variables, depth - 1))),
            _ => Bits::Xor(left, Box::new(random_bits(state, variables, depth - 1))),
        }
    }

    fn arbitrary_form(state: &mut u64, variables: &[SymbolId]) -> Form {
        let count = usize::try_from(next_word(state) & 3).unwrap_or_default() + 1;
        Form {
            constant: i64::from(next_word(state) & 7) - 3,
            terms: (0..count)
                .map(|_| {
                    (
                        i64::from(next_word(state) & 7) - 3,
                        random_bits(state, variables, 3),
                    )
                })
                .collect(),
            variables: variables.iter().copied().collect(),
        }
    }

    fn disjoint_mask_form(state: &mut u64, variables: &[SymbolId]) -> Form {
        use super::super::Bits;
        let mask = signed_mask(next_word(state));
        let term = |value, mask| {
            (
                1,
                Bits::And(Box::new(value), Box::new(Bits::Constant(mask))),
            )
        };
        Form {
            constant: 0,
            terms: vec![
                term(random_bits(state, variables, 3), mask),
                term(random_bits(state, variables, 3), !mask),
            ],
            variables: variables.iter().copied().collect(),
        }
    }

    #[test]
    fn parallel_coefficient_proof_matches_independent_scalar_oracle() {
        let mut state = 0xfedc_ba98_7654_3210;
        let mut accepted = 0usize;
        let mut rejected = 0usize;
        let mut scalar = std::time::Duration::ZERO;
        let mut parallel = std::time::Duration::ZERO;
        for count in 1..=4 {
            let variables = (0..count).map(SymbolId::new).collect::<Vec<_>>();
            for _ in 0..128 {
                for form in [
                    arbitrary_form(&mut state, &variables),
                    disjoint_mask_form(&mut state, &variables),
                ] {
                    assert!(form.bounded());
                    let start = std::time::Instant::now();
                    let expected = scalar_truth_tables(&form, &variables);
                    scalar += start.elapsed();
                    let start = std::time::Instant::now();
                    let actual = truth_tables(&form, &variables);
                    parallel += start.elapsed();
                    assert_eq!(actual, expected);
                    if let Some(groups) = actual {
                        accepted += 1;
                        for _ in 0..8 {
                            let values = variables
                                .iter()
                                .map(|_| signed_mask(next_word(&mut state)))
                                .collect::<Vec<_>>();
                            let bindings = variables
                                .iter()
                                .copied()
                                .zip(values.iter().copied())
                                .collect();
                            assert_eq!(
                                form.evaluate(&bindings),
                                Some(i64::from(word_from_tables(&groups, &values)))
                            );
                        }
                    } else {
                        rejected += 1;
                    }
                }
            }
        }
        assert!(accepted >= 512);
        assert!(rejected > 0);
        let total = accepted + rejected;
        let checks = accepted * 8;
        println!(
            "{total} coefficient proofs ({accepted} accepted, {rejected} rejected), {checks} independent whole-word checks; scalar {scalar:?}, parallel {parallel:?}"
        );
    }
}
