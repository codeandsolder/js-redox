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

type Tree = Option<Node>;

/// A radix prefix covers the aligned interval with `bits` unconstrained
/// low bits. Split nodes may skip levels, but their children occupy the
/// two distinct halves. Full nodes represent every identity in the prefix.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Prefix {
    base: usize,
    bits: u32,
}

impl Prefix {
    const fn new(id: usize, bits: u32) -> Self {
        Self {
            base: prefix(id, bits),
            bits,
        }
    }

    const fn contains(self, id: usize) -> bool {
        prefix(id, self.bits) == self.base
    }

    const fn covers(self, other: Self) -> bool {
        self.bits >= other.bits && self.contains(other.base)
    }

    const fn right_half(self, id: usize) -> bool {
        id & (1usize << (self.bits - 1)) != 0
    }

    const fn spanning(self, other: Self) -> Self {
        Self::new(self.base, (self.base ^ other.base).bit_width())
    }
}

const BLOCK_BITS: u32 = u64::BITS.trailing_zeros();

const fn membership_bit(id: usize) -> u64 {
    1u64 << (id & ((1usize << BLOCK_BITS) - 1))
}

/// A machine-word bitmap represents any subset of an aligned 64-identity
/// block. Complete aligned ranges and partial blocks need no allocation;
/// only a branch spanning multiple blocks owns shared storage.
#[derive(Clone)]
enum Node {
    Full(Prefix),
    Block { base: usize, mask: u64 },
    Split(Rc<Branch>),
}

struct Branch {
    prefix: Prefix,
    left: Node,
    right: Node,
}

const fn prefix(id: usize, bits: u32) -> usize {
    if bits == usize::BITS {
        0
    } else {
        (id >> bits) << bits
    }
}

impl Node {
    const fn block(base: usize, mask: u64) -> Self {
        if mask == u64::MAX {
            Self::Full(Prefix::new(base, BLOCK_BITS))
        } else {
            Self::Block { base, mask }
        }
    }

    const fn singleton(id: usize) -> Self {
        Self::block(prefix(id, BLOCK_BITS), membership_bit(id))
    }

    fn prefix(&self) -> Prefix {
        match self {
            Self::Full(prefix) => *prefix,
            Self::Block { base, .. } => Prefix::new(*base, BLOCK_BITS),
            Self::Split(branch) => branch.prefix,
        }
    }

    fn same_node(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Full(left), Self::Full(right)) => left == right,
            (
                Self::Block {
                    base: left,
                    mask: lm,
                },
                Self::Block {
                    base: right,
                    mask: rm,
                },
            ) => left == right && lm == rm,
            (Self::Split(left), Self::Split(right)) => Rc::ptr_eq(left, right),
            _ => false,
        }
    }

    const fn siblings_fill(parent: Prefix, left: &Self, right: &Self) -> bool {
        matches!((left, right), (Self::Full(l), Self::Full(r))
            if l.bits == parent.bits - 1 && r.bits == parent.bits - 1)
    }

    fn split(parent: Prefix, left: Self, right: Self) -> Self {
        debug_assert!(parent.bits > BLOCK_BITS);
        debug_assert!(parent.contains(left.prefix().base));
        debug_assert!(parent.contains(right.prefix().base));
        debug_assert!(!parent.right_half(left.prefix().base));
        debug_assert!(parent.right_half(right.prefix().base));
        if Self::siblings_fill(parent, &left, &right) {
            Self::Full(parent)
        } else {
            Self::Split(Rc::new(Branch {
                prefix: parent,
                left,
                right,
            }))
        }
    }

    fn contains(&self, id: usize, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        let mut node = self;
        loop {
            charge(budget, 1)?;
            let prefix = node.prefix();
            if !prefix.contains(id) {
                return Ok(false);
            }
            match node {
                Self::Full(_) => return Ok(true),
                Self::Block { mask, .. } => return Ok(mask & membership_bit(id) != 0),
                Self::Split(branch) => {
                    node = if prefix.right_half(id) {
                        &branch.right
                    } else {
                        &branch.left
                    };
                }
            }
        }
    }

    /// Aligned radix prefixes are either disjoint or nested. Reuse shared
    /// subtrees and traverse only the differing branches of overlapping
    /// prefixes, even when either side is a compressed full range.
    fn union(a: &Self, b: &Self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        if a.same_node(b) {
            return Ok(a.clone());
        }
        charge(budget, 1)?;
        let (ap, bp) = (a.prefix(), b.prefix());
        if ap == bp {
            return match (a, b) {
                (Self::Full(_), _) => Ok(a.clone()),
                (_, Self::Full(_)) => Ok(b.clone()),
                (Self::Block { base, mask: left }, Self::Block { mask: right, .. }) => {
                    Ok(Self::block(*base, left | right))
                }
                (Self::Split(al), Self::Split(bl)) => {
                    let left = Self::union(&al.left, &bl.left, budget)?;
                    let right = Self::union(&al.right, &bl.right, budget)?;
                    if bl.left.same_node(&left) && bl.right.same_node(&right) {
                        Ok(b.clone())
                    } else {
                        Ok(Self::replace_children(al, left, right))
                    }
                }
                // A branch spans more than one bitmap block, so their
                // prefixes cannot be equal.
                _ => unreachable!("a block and a branch cannot share a radix prefix"),
            };
        }
        if ap.covers(bp) {
            return Self::union_nested(a, b, budget);
        }
        if bp.covers(ap) {
            return Self::union_nested(b, a, budget);
        }
        let parent = ap.spanning(bp);
        let (left, right) = if ap.base < bp.base { (a, b) } else { (b, a) };
        Ok(Self::split(parent, left.clone(), right.clone()))
    }

    fn union_nested(
        outer: &Self,
        inner: &Self,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let Self::Split(branch) = outer else {
            return Ok(outer.clone());
        };
        let (left, right) = if branch.prefix.right_half(inner.prefix().base) {
            (
                branch.left.clone(),
                Self::union(&branch.right, inner, budget)?,
            )
        } else {
            (
                Self::union(&branch.left, inner, budget)?,
                branch.right.clone(),
            )
        };
        Ok(Self::replace_children(branch, left, right))
    }

    fn replace_children(original: &Rc<Branch>, left: Self, right: Self) -> Self {
        if original.left.same_node(&left) && original.right.same_node(&right) {
            Self::Split(Rc::clone(original))
        } else {
            Self::split(original.prefix, left, right)
        }
    }

    /// A singleton birth changes only one radix branch. Mutate exclusively
    /// owned ancestors in place and preserve shared histories. Every charge
    /// on that path succeeds before the first semantic mutation, so a failed
    /// insertion leaves even an unshared history unchanged.
    fn insert(&mut self, id: usize, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        charge(budget, 1)?;
        let current = self.prefix();
        if !current.contains(id) {
            let leaf = Self::singleton(id);
            let parent = current.spanning(leaf.prefix());
            let (left, right) = if current.base < id {
                (self.clone(), leaf)
            } else {
                (leaf, self.clone())
            };
            *self = Self::split(parent, left, right);
            return Ok(());
        }
        let branch = match self {
            Self::Full(_) => return Ok(()),
            Self::Block { base, mask } => {
                *self = Self::block(*base, *mask | membership_bit(id));
                return Ok(());
            }
            Self::Split(branch) => branch,
        };
        let right_half = current.right_half(id);
        if let Some(unique) = Rc::get_mut(branch) {
            let child = if right_half {
                &mut unique.right
            } else {
                &mut unique.left
            };
            child.insert(id, budget)?;
            if Self::siblings_fill(current, &unique.left, &unique.right) {
                *self = Self::Full(current);
            }
        } else {
            let mut left = branch.left.clone();
            let mut right = branch.right.clone();
            let child = if right_half { &mut right } else { &mut left };
            child.insert(id, budget)?;
            *self = Self::replace_children(branch, left, right);
        }
        Ok(())
    }

    /// Identities below the conservative floor already may exist. Drop
    /// wholly subsumed subtrees when the floor advances. Keeping a full
    /// range or bitmap which straddles the floor needs no expansion.
    fn trim(&self, floor: usize, budget: &WorkBudget) -> Result<Tree, BudgetExceeded> {
        charge(budget, 1)?;
        let current = self.prefix();
        if floor <= current.base {
            return Ok(Some(self.clone()));
        }
        if !current.contains(floor) {
            return Ok(None);
        }
        let Self::Split(branch) = self else {
            return Ok(Some(self.clone()));
        };
        match (
            branch.left.trim(floor, budget)?,
            branch.right.trim(floor, budget)?,
        ) {
            (Some(left), Some(right)) => Ok(Some(Self::replace_children(branch, left, right))),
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
        if let Some(previous) = &mut self.births {
            previous.insert(id, budget)?;
        } else {
            self.births = Some(Node::singleton(id));
        }
        Ok(())
    }

    pub(super) fn join(&mut self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        let floor = self.floor.max(other.floor);
        let left = if self.floor == floor {
            self.births.clone()
        } else if let Some(node) = &self.births {
            node.trim(floor, budget)?
        } else {
            None
        };
        let right = if other.floor == floor {
            other.births.clone()
        } else if let Some(node) = &other.births {
            node.trim(floor, budget)?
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
    fn failed_deep_insertions_preserve_shared_and_exclusive_histories() -> Result<(), BudgetExceeded>
    {
        let verification = WorkBudget::unlimited("origin-membership");
        // Exercise both halves of deep compressed histories, including
        // insertions that coalesce neighboring ranges and distant leaves.
        let initial = [0, 1, 4, 8, 12, 14, 16, 20, 24, 28, 30, 63, 64];
        for id in [5, 13, 15, 17, 25, 29, 31, 65, usize::MAX] {
            for allowance in 0..12 {
                for shared in [false, true] {
                    let mut history = IdentityOrigins::new(0);
                    for initial_id in initial {
                        history.record(initial_id, &verification)?;
                    }
                    let snapshot = shared.then(|| history.clone());
                    let bounded =
                        WorkBudget::new("origin-insertion", BudgetLimits::work(allowance));
                    let inserted = history.record(id, &bounded).is_ok();
                    for candidate in (0..=65).chain([usize::MAX]) {
                        assert_eq!(
                            history.may_exist(candidate, &verification)?,
                            initial.contains(&candidate) || (inserted && candidate == id),
                            "identity {candidate}, insertion {id}, allowance {allowance}"
                        );
                        if let Some(snapshot) = &snapshot {
                            assert_eq!(
                                snapshot.may_exist(candidate, &verification)?,
                                initial.contains(&candidate)
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn interleaved_births_cover_complete_blocks_without_inventing_holes()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("block-membership");
        let starts = [0, 64, 128, usize::MAX - 63];
        for start in starts {
            let mut even = IdentityOrigins::new(0);
            let mut odd = IdentityOrigins::new(0);
            for offset in 0..64 {
                let target = if offset % 2 == 0 { &mut even } else { &mut odd };
                target.record(start + offset, &budget)?;
            }
            let snapshot = even.clone();
            for offset in 0..64 {
                assert_eq!(even.may_exist(start + offset, &budget)?, offset % 2 == 0);
                assert_eq!(odd.may_exist(start + offset, &budget)?, offset % 2 != 0);
            }
            even.join(&odd, &budget)?;
            for offset in 0..64 {
                assert!(even.may_exist(start + offset, &budget)?);
                assert_eq!(
                    snapshot.may_exist(start + offset, &budget)?,
                    offset % 2 == 0
                );
            }
            if let Some(before) = start.checked_sub(1) {
                assert!(!even.may_exist(before, &budget)?);
            }
            if let Some(after) = start.checked_add(64) {
                assert!(!even.may_exist(after, &budget)?);
            }
            even.join(&IdentityOrigins::new(start + 17), &budget)?;
            assert!(even.may_exist(start + 63, &budget)?);
        }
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
