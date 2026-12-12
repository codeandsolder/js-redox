//! Object and lexical-environment existence on arbitrary reaching paths.
//!
//! A missing descriptor can mean that an identity was never born on this
//! path, or that effects invalidated its contents. Keep the exact union of
//! possible births. A persistent radix tree shares the unchanged history
//! of forks and compresses complete aligned ranges. Recording an identity
//! or joining a small divergent suffix does not copy the growing prefix.
use super::heap::charge;
use std::rc::Rc;
use work_budget::{BudgetExceeded, WorkBudget};

type Tree = Option<Rc<Node>>;

/// A radix prefix covers the aligned interval with `bits` unconstrained
/// low bits. Split nodes may skip levels, but their children occupy the
/// two distinct halves. Full nodes represent every identity in the prefix.
struct Node {
    base: usize,
    bits: u32,
    kind: Kind,
}

enum Kind {
    Full,
    Split { left: Rc<Node>, right: Rc<Node> },
}

const fn prefix(id: usize, bits: u32) -> usize {
    if bits == usize::BITS {
        0
    } else {
        (id >> bits) << bits
    }
}

impl Node {
    fn full(base: usize, bits: u32) -> Rc<Self> {
        Rc::new(Self {
            base,
            bits,
            kind: Kind::Full,
        })
    }

    fn split(base: usize, bits: u32, left: Rc<Self>, right: Rc<Self>) -> Rc<Self> {
        debug_assert!(bits > 0);
        debug_assert_eq!(prefix(left.base, bits), base);
        debug_assert_eq!(prefix(right.base, bits), base);
        debug_assert!(!Self::right_half(left.base, bits));
        debug_assert!(Self::right_half(right.base, bits));
        if left.bits == bits - 1
            && right.bits == bits - 1
            && matches!(left.kind, Kind::Full)
            && matches!(right.kind, Kind::Full)
        {
            return Self::full(base, bits);
        }
        Rc::new(Self {
            base,
            bits,
            kind: Kind::Split { left, right },
        })
    }

    const fn right_half(id: usize, bits: u32) -> bool {
        id & (1usize << (bits - 1)) != 0
    }

    const fn covers(&self, other: &Self) -> bool {
        self.bits >= other.bits && prefix(other.base, self.bits) == self.base
    }

    fn contains(&self, id: usize, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        let mut node = self;
        loop {
            charge(budget, 1)?;
            if prefix(id, node.bits) != node.base {
                return Ok(false);
            }
            match &node.kind {
                Kind::Full => return Ok(true),
                Kind::Split { left, right } => {
                    node = if Self::right_half(id, node.bits) {
                        right
                    } else {
                        left
                    };
                }
            }
        }
    }

    /// Aligned radix prefixes are either disjoint or nested. Reuse shared
    /// subtrees and traverse only the differing branches of overlapping
    /// prefixes, even when either side is a compressed full range.
    fn union(a: &Rc<Self>, b: &Rc<Self>, budget: &WorkBudget) -> Result<Rc<Self>, BudgetExceeded> {
        if Rc::ptr_eq(a, b) {
            return Ok(Rc::clone(a));
        }
        charge(budget, 1)?;
        if a.base == b.base && a.bits == b.bits {
            return match (&a.kind, &b.kind) {
                (Kind::Full, _) => Ok(Rc::clone(a)),
                (_, Kind::Full) => Ok(Rc::clone(b)),
                (
                    Kind::Split {
                        left: al,
                        right: ar,
                    },
                    Kind::Split {
                        left: bl,
                        right: br,
                    },
                ) => {
                    let left = Self::union(al, bl, budget)?;
                    let right = Self::union(ar, br, budget)?;
                    if Rc::ptr_eq(bl, &left) && Rc::ptr_eq(br, &right) {
                        Ok(Rc::clone(b))
                    } else {
                        Ok(Self::replace_children(a, al, ar, left, right))
                    }
                }
            };
        }
        if a.covers(b) {
            return Self::union_nested(a, b, budget);
        }
        if b.covers(a) {
            return Self::union_nested(b, a, budget);
        }
        let bits = (a.base ^ b.base).bit_width();
        let base = prefix(a.base, bits);
        let (left, right) = if a.base < b.base { (a, b) } else { (b, a) };
        Ok(Self::split(base, bits, Rc::clone(left), Rc::clone(right)))
    }

    fn union_nested(
        outer: &Rc<Self>,
        inner: &Rc<Self>,
        budget: &WorkBudget,
    ) -> Result<Rc<Self>, BudgetExceeded> {
        let Kind::Split { left, right } = &outer.kind else {
            return Ok(Rc::clone(outer));
        };
        let (new_left, new_right) = if Self::right_half(inner.base, outer.bits) {
            (Rc::clone(left), Self::union(right, inner, budget)?)
        } else {
            (Self::union(left, inner, budget)?, Rc::clone(right))
        };
        Ok(Self::replace_children(
            outer, left, right, new_left, new_right,
        ))
    }

    fn replace_children(
        original: &Rc<Self>,
        left: &Rc<Self>,
        right: &Rc<Self>,
        new_left: Rc<Self>,
        new_right: Rc<Self>,
    ) -> Rc<Self> {
        if Rc::ptr_eq(left, &new_left) && Rc::ptr_eq(right, &new_right) {
            Rc::clone(original)
        } else {
            Self::split(original.base, original.bits, new_left, new_right)
        }
    }

    /// Identities below the conservative floor already may exist. Drop
    /// wholly subsumed subtrees when the floor advances. Keeping a full
    /// range which straddles the floor needs no expansion or extra memory.
    fn trim(node: &Rc<Self>, floor: usize, budget: &WorkBudget) -> Result<Tree, BudgetExceeded> {
        charge(budget, 1)?;
        if floor <= node.base {
            return Ok(Some(Rc::clone(node)));
        }
        if prefix(floor, node.bits) != node.base {
            return Ok(None);
        }
        let Kind::Split { left, right } = &node.kind else {
            return Ok(Some(Rc::clone(node)));
        };
        match (
            Self::trim(left, floor, budget)?,
            Self::trim(right, floor, budget)?,
        ) {
            (Some(new_left), Some(new_right)) => Ok(Some(Self::replace_children(
                node, left, right, new_left, new_right,
            ))),
            (left, right) => Ok(left.or(right)),
        }
    }
}

#[derive(Clone)]
pub(super) struct IdentityOrigins {
    floor: usize,
    births: Tree,
}

impl IdentityOrigins {
    pub(super) const fn new(floor: usize) -> Self {
        Self {
            floor,
            births: None,
        }
    }

    /// Identities older than this history may have existed on every path.
    pub(super) fn may_exist(&self, id: usize, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        charge(budget, 1)?;
        if id < self.floor {
            return Ok(true);
        }
        self.births
            .as_ref()
            .map_or(Ok(false), |node| node.contains(id, budget))
    }

    pub(super) fn record(&mut self, id: usize, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        charge(budget, 1)?;
        if id < self.floor {
            return Ok(());
        }
        let node = Node::full(id, 0);
        let next = match &self.births {
            Some(previous) => Node::union(previous, &node, budget)?,
            None => node,
        };
        self.births = Some(next);
        Ok(())
    }

    pub(super) fn join(&mut self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        let floor = self.floor.max(other.floor);
        let left = if self.floor == floor {
            self.births.clone()
        } else if let Some(node) = &self.births {
            Node::trim(node, floor, budget)?
        } else {
            None
        };
        let right = if other.floor == floor {
            other.births.clone()
        } else if let Some(node) = &other.births {
            Node::trim(node, floor, budget)?
        } else {
            None
        };
        let births = match (left, right) {
            (Some(left), Some(right)) => Some(Node::union(&left, &right, budget)?),
            (left, right) => left.or(right),
        };
        self.floor = floor;
        self.births = births;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use work_budget::BudgetLimits;

    #[test]
    fn origins_merge_path_births_without_inventing_intermediate_objects()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("allocation-origins");
        let mut left = IdentityOrigins::new(10);
        for id in [10, 11, 14, 15, 18] {
            left.record(id, &budget)?;
        }
        let mut right = IdentityOrigins::new(10);
        for id in [11, 12, 14, 17, 18, 19] {
            right.record(id, &budget)?;
        }
        let retained = left.clone();
        assert!(!left.may_exist(12, &budget)?);
        assert!(!right.may_exist(10, &budget)?);
        left.join(&right, &budget)?;
        let expected = [10, 11, 12, 14, 15, 17, 18, 19];
        for id in 0..32 {
            assert_eq!(
                left.may_exist(id, &budget)?,
                id < 10 || expected.contains(&id)
            );
        }
        assert!(!retained.may_exist(12, &budget)?);
        Ok(())
    }

    #[test]
    fn contiguous_births_and_failed_forks_preserve_exact_membership() -> Result<(), BudgetExceeded>
    {
        let budget = WorkBudget::unlimited("allocation-origins");
        let mut origins = IdentityOrigins::new(0);
        for id in 0..1024 {
            origins.record(id, &budget)?;
        }
        for id in 0..1024 {
            assert!(origins.may_exist(id, &budget)?);
        }
        assert!(!origins.may_exist(1024, &budget)?);
        let mut other = origins.clone();
        let bounded = WorkBudget::new("origin-copy", BudgetLimits::work(1));
        assert!(other.record(1024, &bounded).is_err());
        assert!(!other.may_exist(1024, &budget)?);
        assert!(!origins.may_exist(1024, &budget)?);
        Ok(())
    }

    #[test]
    fn branching_histories_agree_with_explicit_sets_after_arbitrary_joins()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("origin-union");
        let mut histories = vec![(IdentityOrigins::new(0), BTreeSet::new(), 0)];
        let mut random = 0x7d31_4a5b_u64;
        for index in 0..300usize {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let first = usize::try_from(random >> 32).unwrap_or_default() % histories.len();
            let second = usize::try_from(random & 0xffff).unwrap_or_default() % histories.len();
            let (mut history, mut expected, mut floor) = histories[first].clone();
            let id = (index * 97) % 2048;
            history.record(id, &budget)?;
            expected.insert(id);
            if index % 3 == 0 {
                let (other, other_expected, other_floor) = &histories[second];
                history.join(other, &budget)?;
                expected.extend(other_expected);
                floor = floor.max(*other_floor);
            }
            if index % 11 == 0 {
                let advanced = (index * 13) % 2048;
                history.join(&IdentityOrigins::new(advanced), &budget)?;
                floor = floor.max(advanced);
            }
            for candidate in 0..2048 {
                assert_eq!(
                    history.may_exist(candidate, &budget)?,
                    candidate < floor || expected.contains(&candidate),
                    "history {index}, identity {candidate}"
                );
            }
            histories.push((history, expected, floor));
        }
        let mut edges = IdentityOrigins::new(0);
        edges.record(0, &budget)?;
        edges.record(usize::MAX, &budget)?;
        assert!(edges.may_exist(0, &budget)?);
        assert!(edges.may_exist(usize::MAX, &budget)?);
        assert!(!edges.may_exist(usize::MAX - 1, &budget)?);
        Ok(())
    }

    #[test]
    fn repeated_divergent_suffixes_have_bounded_work_without_losing_births()
    -> Result<(), BudgetExceeded> {
        // Each iteration forks the entire previous history, creates
        // identities on distinct paths and merges the resulting history.
        // A flat copied interval vector needs quadratic work even though
        // each iteration contributes only two new birth ranges.
        let budget = WorkBudget::new("origin-branch-churn", BudgetLimits::work(500_000));
        let mut history = IdentityOrigins::new(0);
        for iteration in 0..4096 {
            let mut other = history.clone();
            history.record(iteration * 4, &budget)?;
            other.record(iteration * 4 + 2, &budget)?;
            history.join(&other, &budget)?;
        }
        let verification = WorkBudget::unlimited("origin-membership");
        for id in 0..16384 {
            assert_eq!(history.may_exist(id, &verification)?, id % 2 == 0);
        }
        Ok(())
    }
}
