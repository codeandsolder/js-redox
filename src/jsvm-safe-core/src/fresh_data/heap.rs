//! Abstract heap for flow-local ordinary allocations. References are sets of
//! allocation identities, never snapshots of object contents. Consequently an
//! effect or a write through an alias also affects previously captured refs.
use super::{
    cells::{CellId, CellJoin, CellStore, InstanceId},
    origins::IdentityOrigins,
    scope_instances::ClosureOrigin,
};
use crate::numeric::{exact_u32, js_number_from_u64};
use crate::value_eval::{
    ResultFacts, ResultTypes, Value, canonical_array_index_key, identical_primitive_value,
    strict_result_equality,
};
use ecma_semantics::{JsStr, JsString};
use foldhash::{HashMap as NumericMap, HashSet as NumericSet};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use work_budget::{BudgetExceeded, WorkBudget};

/// Charge variable-sized operations before allocating or iterating.
pub(super) fn charge(budget: &WorkBudget, units: usize) -> Result<(), BudgetExceeded> {
    budget.consume(u64::try_from(units).unwrap_or(u64::MAX))
}

mod shape;
pub(super) use shape::EnumerationPlan;
use shape::{KeyChange, KeyPresence, KeyShape};

pub(super) type AllocationId = usize;
pub(super) type Locations = Rc<[AllocationId]>;

#[derive(Clone)]
pub(super) enum Fact {
    Primitive(Value),
    // Only ordinary primitives: never discard allocation edges to
    // represent an imprecise reference as a scalar.
    PartialPrimitive(ResultFacts),
    Objects(Locations),
}

impl Fact {
    pub(super) fn same_fact(
        &self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        self.charge_merge(other, budget)?;
        Ok(match (self, other) {
            (Self::Primitive(left), Self::Primitive(right)) => {
                identical_primitive_value(left, right)
            }
            (Self::Objects(left), Self::Objects(right)) => Rc::ptr_eq(left, right) || left == right,
            (Self::PartialPrimitive(left), Self::PartialPrimitive(right)) => left == right,
            _ => false,
        })
    }

    pub(super) fn join(
        &self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<Option<Self>, BudgetExceeded> {
        self.charge_merge(other, budget)?;
        Ok(self.join_proven(other))
    }

    pub(super) fn copy(&self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        charge(budget, self.clone_weight())?;
        Ok(self.clone())
    }

    pub(super) const fn clone_weight(&self) -> usize {
        match self {
            Self::Primitive(value) => value_weight(value),
            Self::Objects(_) | Self::PartialPrimitive(_) => 1,
        }
    }

    fn merge_weight(&self) -> usize {
        match self {
            Self::Objects(locations) => locations.len().saturating_add(1),
            Self::Primitive(_) | Self::PartialPrimitive(_) => self.clone_weight(),
        }
    }

    fn charge_merge(&self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if let (Self::Objects(a), Self::Objects(b)) = (self, other)
            && Rc::ptr_eq(a, b)
        {
            return Ok(());
        }
        charge(
            budget,
            self.merge_weight().saturating_add(other.merge_weight()),
        )
    }

    fn join_proven(&self, other: &Self) -> Option<Self> {
        match (self, other) {
            (Self::Primitive(a), Self::Primitive(b)) if identical_primitive_value(a, b) => {
                Some(self.clone())
            }
            (Self::Objects(a), Self::Objects(b)) => {
                if Rc::ptr_eq(a, b) || a == b {
                    return Some(self.clone());
                }
                let mut ids = Vec::with_capacity(a.len() + b.len());
                let mut left = a.iter().copied().peekable();
                let mut right = b.iter().copied().peekable();
                while let (Some(&x), Some(&y)) = (left.peek(), right.peek()) {
                    match x.cmp(&y) {
                        std::cmp::Ordering::Less => ids.extend(left.next()),
                        std::cmp::Ordering::Greater => ids.extend(right.next()),
                        std::cmp::Ordering::Equal => {
                            ids.push(x);
                            left.next();
                            right.next();
                        }
                    }
                }
                ids.extend(left);
                ids.extend(right);
                Some(Self::Objects(ids.into()))
            }
            _ => Some(Self::from_primitive_facts(
                self.primitive_facts()?.join(other.primitive_facts()?),
            )),
        }
    }

    pub(super) fn from_primitive_facts(facts: ResultFacts) -> Self {
        debug_assert!(facts.types.ordinary_primitive());
        facts
            .unique_value()
            .map_or(Self::PartialPrimitive(facts), Self::Primitive)
    }

    pub(super) fn primitive_facts(&self) -> Option<ResultFacts> {
        match self {
            Self::Primitive(value) => Some(ResultFacts::exact(value)),
            Self::PartialPrimitive(facts) => Some(*facts),
            Self::Objects(_) => None,
        }
    }

    pub(super) const fn is_primitive(&self) -> bool {
        matches!(self, Self::Primitive(_) | Self::PartialPrimitive(_))
    }

    pub(super) fn nullish(&self) -> Option<bool> {
        match self {
            Self::Objects(_) => Some(false),
            _ => self.primitive_facts()?.nullish(),
        }
    }

    pub(super) fn is_nullish(&self) -> bool {
        self.nullish() == Some(true)
    }

    pub(super) fn may_be_undefined(&self) -> bool {
        self.primitive_facts()
            .is_some_and(|facts| facts.types.includes(ResultTypes::UNDEFINED))
    }

    pub(super) fn truthy(&self) -> Option<bool> {
        match self {
            Self::Objects(_) => Some(true),
            _ => self.primitive_facts()?.truthiness,
        }
    }

    pub(super) fn strict_equal(
        &self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<Option<bool>, BudgetExceeded> {
        self.charge_merge(other, budget)?;
        Ok(match (self, other) {
            (Self::Objects(a), Self::Objects(b)) => {
                if a.len() == 1 && b.len() == 1 {
                    return Ok(Some(a == b));
                }
                if Rc::ptr_eq(a, b) {
                    return Ok(None);
                }
                let mut left = a.iter().peekable();
                let mut right = b.iter().peekable();
                while let (Some(x), Some(y)) = (left.peek(), right.peek()) {
                    match x.cmp(y) {
                        std::cmp::Ordering::Less => {
                            left.next();
                        }
                        std::cmp::Ordering::Greater => {
                            right.next();
                        }
                        std::cmp::Ordering::Equal => return Ok(None),
                    }
                }
                Some(false)
            }
            (Self::Objects(_), _) | (_, Self::Objects(_)) => Some(false),
            _ => self
                .primitive_facts()
                .zip(other.primitive_facts())
                .and_then(|(left, right)| {
                    strict_result_equality(self.primitive(), left, other.primitive(), right)
                }),
        })
    }

    pub(super) const fn primitive(&self) -> Option<&Value> {
        match self {
            Self::Primitive(value) => Some(value),
            Self::Objects(_) | Self::PartialPrimitive(_) => None,
        }
    }
}

pub(super) const fn value_weight(value: &Value) -> usize {
    match value {
        Value::String(value) => value.len_bytes().saturating_add(1),
        _ => 1,
    }
}

/// Strings are indexed by UTF-16 code units, including lone surrogates.
fn string_code_unit(unit: u16) -> Fact {
    Fact::Primitive(Value::String(ecma_semantics::JsString::from_utf16([unit])))
}

/// Mandatory string exotic own descriptors are non-writable and non-configurable.
enum StringOwnProperty {
    Length,
    Index(u16),
}

fn string_own_property(
    text: &ecma_semantics::JsString,
    key: JsStr<'_>,
    budget: &WorkBudget,
) -> Result<Option<StringOwnProperty>, BudgetExceeded> {
    charge(budget, key.as_wtf8().len())?;
    if key == "length" {
        return Ok(Some(StringOwnProperty::Length));
    }
    let Some(key_text) = key.as_utf8() else {
        return Ok(None);
    };
    let Ok(index) = key_text.parse::<usize>() else {
        return Ok(None);
    };
    // Unlike array indexes, string exotic indexes have no uint32 bound.
    // A canonical nonnegative decimal below the actual UTF-16 length suffices.
    if index.to_string() != key_text || index >= text.len_utf16() {
        return Ok(None);
    }
    charge(
        budget,
        text.len_bytes()
            .min(index.saturating_add(1).saturating_mul(3)),
    )?;
    Ok(text.view().unit_at(index).map(StringOwnProperty::Index))
}

/// Prove only the mandatory own properties of a primitive string wrapper.
/// All other lookups can reach a modified String.prototype.
fn read_string_own(
    text: &ecma_semantics::JsString,
    key: JsStr<'_>,
    budget: &WorkBudget,
) -> Result<Lookup, BudgetExceeded> {
    match string_own_property(text, key, budget)? {
        Some(StringOwnProperty::Length) => {
            let length = text.len_utf16();
            // ECMAScript string lengths are bounded by the largest safe integer.
            let Ok(length) = u64::try_from(length) else {
                return Ok(Access::Opaque);
            };
            if length >= (1_u64 << 53) {
                return Ok(Access::Opaque);
            }
            Ok(Access::Normal(Some(Fact::Primitive(Value::Number(
                js_number_from_u64(length),
            )))))
        }
        Some(StringOwnProperty::Index(unit)) => Ok(Access::Normal(Some(string_code_unit(unit)))),
        None => Ok(Access::Opaque),
    }
}

/// Boxing a non-nullish primitive makes a fresh, inaccessible wrapper.
/// Deletion never resolves inherited properties, so modified prototypes
/// cannot affect its result. Only string wrappers have mandatory own keys.
pub(super) fn delete_primitive<'k>(
    value: &Value,
    key: impl Into<JsStr<'k>>,
    strict: Option<bool>,
    budget: &WorkBudget,
) -> Result<Access<bool>, BudgetExceeded> {
    let key = key.into();
    match value {
        Value::Null | Value::Undefined => Ok(Access::Throw),
        Value::String(text) if string_own_property(text, key, budget)?.is_some() => {
            Ok(Access::rejected(strict, false))
        }
        _ => Ok(Access::Normal(true)),
    }
}

/// `PutValue` on a mandatory string own descriptor cannot invoke a setter
/// or mutate the primitive. Other primitive properties can reach an
/// arbitrary inherited setter, so their effects remain opaque.
pub(super) fn plan_primitive_write<'k>(
    value: &Value,
    key: impl Into<JsStr<'k>>,
    strict: Option<bool>,
    budget: &WorkBudget,
) -> Result<Access<()>, BudgetExceeded> {
    let key = key.into();
    match value {
        Value::Null | Value::Undefined => Ok(Access::Throw),
        Value::String(text) if string_own_property(text, key, budget)?.is_some() => {
            Ok(Access::rejected(strict, ()))
        }
        _ => Ok(Access::Opaque),
    }
}

/// The value lattice is separate from the descriptor lattice. Unknown data
/// values do not imply arbitrary getters or setters. `MaybeData` means either
/// an absent own property or a writable own data property on every path.
fn join_value(left: Option<&Fact>, right: Option<&Fact>) -> Option<Fact> {
    left?.join_proven(right?)
}

fn same_value(
    left: Option<&Fact>,
    right: Option<&Fact>,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    match (left, right) {
        (Some(left), Some(right)) => left.same_fact(right, budget),
        (None, None) => Ok(true),
        _ => Ok(false),
    }
}

fn charge_value_pair(
    left: Option<&Fact>,
    right: Option<&Fact>,
    budget: &WorkBudget,
) -> Result<(), BudgetExceeded> {
    match (left, right) {
        (Some(left), Some(right)) => left.charge_merge(right, budget),
        _ => charge(
            budget,
            left.map_or(1, Fact::clone_weight)
                .saturating_add(right.map_or(1, Fact::clone_weight)),
        ),
    }
}

/// All modeled data properties are writable. Enumerability is independent
/// of presence and value, and a mapped argument descriptor stores a cell
/// reference rather than a snapshot. Non-configurable opaque accessors
/// (the unmapped arguments callee poison) are represented separately.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Enumerable {
    Yes,
    No,
    Maybe,
}

impl Enumerable {
    fn join(self, other: Self) -> Self {
        if self == other { self } else { Self::Maybe }
    }
}

#[derive(Clone)]
enum DataStorage {
    Value(Option<Fact>),
    Cell(CellId),
}

#[derive(Clone)]
struct DataDescriptor {
    storage: DataStorage,
    enumerable: Enumerable,
}

impl DataDescriptor {
    const fn plain(value: Option<Fact>, enumerable: Enumerable) -> Self {
        Self {
            storage: DataStorage::Value(value),
            enumerable,
        }
    }

    const fn mapped(cell: CellId) -> Self {
        Self {
            storage: DataStorage::Cell(cell),
            enumerable: Enumerable::Yes,
        }
    }

    const fn may_enumerate(&self) -> bool {
        !matches!(self.enumerable, Enumerable::No)
    }

    const fn fact(&self) -> Option<&Fact> {
        match &self.storage {
            DataStorage::Value(value) => value.as_ref(),
            DataStorage::Cell(_) => None,
        }
    }

    const fn cell(&self) -> Option<CellId> {
        match self.storage {
            DataStorage::Cell(cell) => Some(cell),
            DataStorage::Value(_) => None,
        }
    }

    fn value<'a>(&'a self, cells: &'a CellStore) -> Option<&'a Fact> {
        match &self.storage {
            DataStorage::Value(value) => value.as_ref(),
            DataStorage::Cell(cell) => cells.get(*cell),
        }
    }

    fn join(&self, other: &Self) -> Option<Self> {
        let storage = match (&self.storage, &other.storage) {
            (DataStorage::Value(left), DataStorage::Value(right)) => {
                DataStorage::Value(join_value(left.as_ref(), right.as_ref()))
            }
            (DataStorage::Cell(left), DataStorage::Cell(right)) if left == right => {
                DataStorage::Cell(*left)
            }
            _ => return None,
        };
        Some(Self {
            storage,
            enumerable: self.enumerable.join(other.enumerable),
        })
    }

    fn same(&self, other: &Self, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        if self.enumerable != other.enumerable {
            return Ok(false);
        }
        match (&self.storage, &other.storage) {
            (DataStorage::Cell(left), DataStorage::Cell(right)) => Ok(left == right),
            (DataStorage::Value(left), DataStorage::Value(right)) => {
                same_value(left.as_ref(), right.as_ref(), budget)
            }
            _ => Ok(false),
        }
    }

    fn into_enumerable(
        self,
        maybe_absent: bool,
        cells: &CellStore,
        budget: &WorkBudget,
    ) -> Result<Property, BudgetExceeded> {
        if self.enumerable == Enumerable::No {
            return Ok(Property::Absent);
        }
        let maybe = maybe_absent || self.enumerable == Enumerable::Maybe;
        let value = match self.storage {
            DataStorage::Value(value) => value,
            DataStorage::Cell(cell) => cells.get(cell).map(|fact| fact.copy(budget)).transpose()?,
        };
        let descriptor = Self::plain(value, Enumerable::Yes);
        Ok(if maybe {
            Property::MaybeData(descriptor)
        } else {
            Property::Data(descriptor)
        })
    }
}

mod accessor;
use accessor::{AccessorDescriptor, AccessorEndpoint, AccessorProperty};

#[derive(Clone)]
enum Property {
    Absent,
    Data(DataDescriptor),
    MaybeData(DataDescriptor),
    Accessor(Box<AccessorProperty>),
    /// Definitely present ordinary descriptor, but reading or assigning
    /// its value may execute arbitrary code.
    PresentOpaque(Enumerable),
    /// Unknown ordinary own descriptor: either absent or present with
    /// unknown access behavior and attributes.
    Opaque,
    Restricted,
}

impl Property {
    const fn data(value: Option<Fact>) -> Self {
        Self::Data(DataDescriptor::plain(value, Enumerable::Yes))
    }

    const fn hidden_data(value: Option<Fact>) -> Self {
        Self::Data(DataDescriptor::plain(value, Enumerable::No))
    }

    /// The possible presence of an enumerable own key is independent of
    /// whether its getter/value can be evaluated.
    const fn may_enumerate(&self) -> bool {
        match self {
            Self::Absent | Self::Restricted => false,
            Self::Data(data) | Self::MaybeData(data) => data.may_enumerate(),
            Self::PresentOpaque(enumerable) => !matches!(enumerable, Enumerable::No),
            Self::Accessor(_) | Self::Opaque => true,
        }
    }

    const fn maybe_data(value: Option<Fact>) -> Self {
        Self::MaybeData(DataDescriptor::plain(value, Enumerable::Yes))
    }

    const fn fact(&self) -> Option<&Fact> {
        match self {
            Self::Data(value) | Self::MaybeData(value) => value.fact(),
            Self::Accessor(_)
            | Self::Absent
            | Self::PresentOpaque(_)
            | Self::Opaque
            | Self::Restricted => None,
        }
    }

    const fn mapped_cell(&self) -> Option<CellId> {
        match self {
            Self::Data(value) => value.cell(),
            _ => None,
        }
    }

    fn clone_weight(&self) -> usize {
        if let Self::Accessor(accessor) = self {
            return accessor.weight();
        }
        self.fact().map_or(1, Fact::clone_weight)
    }

    fn charge_pair(&self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        match (self, other) {
            (Self::Accessor(left), Self::Accessor(right)) => {
                left.endpoints.charge_pair(&right.endpoints, budget)?;
            }
            (Self::Accessor(accessor), _) | (_, Self::Accessor(accessor)) => {
                charge(budget, accessor.endpoints.weight())?;
            }
            _ => {}
        }
        charge_value_pair(self.data_for_merge(), other.data_for_merge(), budget)
    }

    /// Data alternatives contribute to join cost even when a read also
    /// has an executable accessor alternative.
    fn data_for_merge(&self) -> Option<&Fact> {
        match self {
            Self::Accessor(accessor) => accessor.data.as_ref().and_then(DataDescriptor::fact),
            _ => self.fact(),
        }
    }

    fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Absent, Self::Absent) => Self::Absent,
            (Self::Restricted, Self::Restricted) => Self::Restricted,
            (Self::Data(left), Self::Data(right)) => left.join(right).map_or_else(
                || Self::PresentOpaque(left.enumerable.join(right.enumerable)),
                Self::Data,
            ),
            (Self::Absent, Self::Data(value) | Self::MaybeData(value))
            | (Self::Data(value) | Self::MaybeData(value), Self::Absent)
                if value.cell().is_none() =>
            {
                Self::MaybeData(value.clone())
            }
            (Self::Data(left) | Self::MaybeData(left), Self::MaybeData(right))
            | (Self::MaybeData(left), Self::Data(right)) => {
                left.join(right).map_or(Self::Opaque, Self::MaybeData)
            }
            (Self::Accessor(accessor), other) | (other, Self::Accessor(accessor)) => {
                accessor.join(other)
            }
            (Self::PresentOpaque(left), Self::PresentOpaque(right)) => {
                Self::PresentOpaque(left.join(*right))
            }
            (Self::PresentOpaque(opaque), Self::Data(data))
            | (Self::Data(data), Self::PresentOpaque(opaque)) => {
                Self::PresentOpaque(opaque.join(data.enumerable))
            }
            _ => Self::Opaque,
        }
    }

    fn same_descriptor(&self, other: &Self, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        match (self, other) {
            (Self::Accessor(left), Self::Accessor(right)) => left.same(right, budget),
            (Self::PresentOpaque(left), Self::PresentOpaque(right)) => Ok(left == right),
            (Self::Absent, Self::Absent)
            | (Self::Opaque, Self::Opaque)
            | (Self::Restricted, Self::Restricted) => Ok(true),
            (Self::Data(left), Self::Data(right))
            | (Self::MaybeData(left), Self::MaybeData(right)) => left.same(right, budget),
            _ => Ok(false),
        }
    }

    fn assigned(&self, value: Option<Fact>) -> Self {
        let enumerable = match self {
            Self::Data(descriptor) => descriptor.enumerable,
            Self::MaybeData(descriptor) => descriptor.enumerable.join(Enumerable::Yes),
            Self::Accessor(accessor) => accessor.assigned_enumerability(),
            _ => Enumerable::Yes,
        };
        Self::Data(DataDescriptor::plain(value, enumerable))
    }

    fn into_enumerable(
        self,
        cells: &CellStore,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        match self {
            Self::Data(descriptor) => descriptor.into_enumerable(false, cells, budget),
            Self::MaybeData(descriptor) => descriptor.into_enumerable(true, cells, budget),
            Self::Absent | Self::Restricted | Self::PresentOpaque(Enumerable::No) => {
                Ok(Self::Absent)
            }
            Self::Accessor(_) | Self::PresentOpaque(_) | Self::Opaque => Ok(Self::Opaque),
        }
    }
}

/// Sparse, disjoint half-open ranges of possible own array-index descriptors.
/// Gaps are absent. The upper endpoint excludes 2^32 - 1, which is an
/// ordinary string key rather than an array index.
#[derive(Clone, Default)]
struct IndexedProperties {
    ranges: Vec<IndexRange>,
}

#[derive(Clone)]
struct IndexRange {
    start: u32,
    end: u32,
    property: Property,
}

impl IndexedProperties {
    fn tail(start: u32, property: Property) -> Self {
        let mut result = Self::default();
        if start < u32::MAX && !matches!(property, Property::Absent) {
            result.ranges.push(IndexRange {
                start,
                end: u32::MAX,
                property,
            });
        }
        result
    }

    fn get(&self, index: u32) -> &Property {
        self.ranges
            .get(self.ranges.partition_point(|range| range.end <= index))
            .filter(|range| range.start <= index)
            .map_or(&Property::Absent, |range| &range.property)
    }

    fn charge_clone(&self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        charge(budget, self.ranges.len())?;
        for range in &self.ranges {
            charge(budget, range.property.clone_weight())?;
        }
        Ok(())
    }

    fn at(&self, index: u32, cursor: &mut usize) -> (&Property, u32) {
        while let Some(range) = self.ranges.get(*cursor) {
            if index < range.start {
                return (&Property::Absent, range.start);
            }
            if index < range.end {
                return (&range.property, range.end);
            }
            *cursor += 1;
        }
        (&Property::Absent, u32::MAX)
    }

    /// The common partition of both summaries is sufficient for either a
    /// control-flow join or an enumerable-property overlay. No per-index
    /// iteration is needed, even for an array at the maximum length.
    fn combine(
        &self,
        other: &Self,
        operation: impl Fn(&Property, &Property) -> Property,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        self.try_combine(
            other,
            |left, right| {
                left.charge_pair(right, budget)?;
                Ok(operation(left, right))
            },
            budget,
        )
    }

    fn try_combine(
        &self,
        other: &Self,
        operation: impl Fn(&Property, &Property) -> Result<Property, BudgetExceeded>,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        if self.ranges.is_empty() && other.ranges.is_empty() {
            return Ok(Self::default());
        }
        let mut result = Self::default();
        let (mut left_cursor, mut right_cursor, mut index) = (0, 0, 0);
        while index < u32::MAX {
            let (left, left_end) = self.at(index, &mut left_cursor);
            let (right, right_end) = other.at(index, &mut right_cursor);
            let end = left_end.min(right_end);
            let property = operation(left, right)?;
            if !matches!(property, Property::Absent) {
                if let Some(last) = result.ranges.last_mut()
                    && last.end == index
                    && last.property.same_descriptor(&property, budget)?
                {
                    last.end = end;
                    index = end;
                    continue;
                }
                result.ranges.push(IndexRange {
                    start: index,
                    end,
                    property,
                });
            }
            index = end;
        }
        Ok(result)
    }

    fn truncate(
        &mut self,
        end: u32,
        strength: Strength,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if self.ranges.last().is_none_or(|range| range.end <= end) {
            return Ok(());
        }
        match strength {
            Strength::Strong => {
                let keep = self.ranges.partition_point(|range| range.start < end);
                charge(
                    budget,
                    self.ranges.len().saturating_sub(keep).saturating_add(1),
                )?;
                self.ranges.truncate(keep);
                if let Some(last) = self.ranges.last_mut() {
                    last.end = last.end.min(end);
                }
            }
            Strength::Weak => {
                self.charge_clone(budget)?;
                let mut truncated = self.clone();
                truncated.truncate(end, Strength::Strong, budget)?;
                *self = self.combine(&truncated, Property::join, budget)?;
            }
        }
        Ok(())
    }
}

/// Enumerably copied properties are always writable own data on the
/// fresh destination, regardless of the source's prototype. Reuse the
/// same sparse descriptor lattice for source joins and destination overlays.
#[derive(Clone)]
struct Properties {
    listed: HashMap<JsString, Property>,
    unlisted: Property,
    indexed: IndexedProperties,
    shape: KeyShape,
}

impl Default for Properties {
    fn default() -> Self {
        Self {
            listed: HashMap::new(),
            unlisted: Property::Absent,
            indexed: IndexedProperties::default(),
            shape: KeyShape::default(),
        }
    }
}

impl Property {
    fn copied_over(&self, previous: &Self) -> Self {
        match self {
            Self::Absent => previous.clone(),
            Self::Data(value) => Self::Data(value.clone()),
            Self::MaybeData(value) => previous.join(&Self::Data(value.clone())),
            Self::Accessor(_) | Self::PresentOpaque(_) | Self::Opaque | Self::Restricted => {
                Self::Opaque
            }
        }
    }
}

impl Properties {
    fn get<'k>(&self, key: impl Into<JsStr<'k>>) -> &Property {
        let key = key.into();
        self.listed
            .get(key.as_wtf8())
            .unwrap_or_else(|| self.unlisted_for_key(key))
    }

    fn unlisted_for_key<'k>(&self, key: impl Into<JsStr<'k>>) -> &Property {
        let key = key.into();
        canonical_array_index_key(key).map_or(&self.unlisted, |index| self.indexed.get(index))
    }

    fn insert(&mut self, key: JsString, property: Property) {
        let previous = self.get(&key);
        let before = previous.own_presence();
        let change = KeyChange::replacement(previous, &property);
        self.shape
            .insert(key.view(), before, property.own_presence(), change);
        self.listed.insert(key, property);
    }

    fn replace<'k>(
        &mut self,
        key: impl Into<JsStr<'k>>,
        next: Property,
        strength: Strength,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let key = key.into();
        charge(
            budget,
            key.as_wtf8().len().saturating_add(next.clone_weight()),
        )?;
        let previous = self.get(key);
        let change = KeyChange::replacement(previous, &next);
        let before = previous.own_presence();
        let replacement = strength.replace(previous, next, budget)?;
        let after = replacement.own_presence();
        self.shape.charge_insert(key, before, after, budget)?;
        self.shape.insert(key, before, after, change);
        self.listed.insert(key.to_owned(), replacement);
        Ok(())
    }

    fn charge_clone(&self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        charge(budget, self.listed.capacity())?;
        for (key, property) in &self.listed {
            charge(
                budget,
                key.len_bytes().saturating_add(property.clone_weight()),
            )?;
        }
        charge(budget, self.unlisted.clone_weight())?;
        self.indexed.charge_clone(budget)
    }

    fn data_only(&self) -> bool {
        !matches!(self.unlisted, Property::Opaque)
            && self
                .indexed
                .ranges
                .iter()
                .all(|range| !matches!(range.property, Property::Opaque))
            && self
                .listed
                .values()
                .all(|property| !matches!(property, Property::Opaque))
    }

    /// Indexed summaries may have every possible enumerable key overridden
    /// by an explicit descriptor. Count those keys rather than expanding the
    /// interval; the exact descriptors are visited separately by enumeration.
    fn has_unlisted_enumerable_keys(&self, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        self.has_unlisted_keys(budget, Property::may_enumerate)
    }

    fn has_unlisted_keys(
        &self,
        budget: &WorkBudget,
        includes: impl Fn(&Property) -> bool,
    ) -> Result<bool, BudgetExceeded> {
        if includes(&self.unlisted) {
            return Ok(true);
        }
        charge(budget, self.indexed.ranges.len())?;
        let mut remaining = self
            .indexed
            .ranges
            .iter()
            .filter(|range| includes(&range.property))
            .map(|range| u64::from(range.end - range.start))
            .sum::<u64>();
        if remaining == 0 {
            return Ok(false);
        }
        if remaining > u64::try_from(self.listed.len()).unwrap_or(u64::MAX) {
            return Ok(true);
        }
        charge(budget, self.listed.capacity())?;
        for key in self.listed.keys() {
            charge(budget, key.len_bytes())?;
            if canonical_array_index_key(key).is_some_and(|index| includes(self.indexed.get(index)))
            {
                remaining -= 1;
            }
        }
        Ok(remaining != 0)
    }

    fn define_unknown(
        &mut self,
        definition: &Property,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.define_unknown_with(
            |previous| {
                previous.charge_pair(definition, budget)?;
                Ok(previous.join(definition))
            },
            budget,
        )
    }

    /// The computed key may alias any existing descriptor or be a new key.
    /// Apply the definition only on that alternative, retaining the original
    /// on the others, including the unlisted symbol and index summaries.
    fn define_unknown_with(
        &mut self,
        operation: impl Fn(&Property) -> Result<Property, BudgetExceeded>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.shape.unknown();
        charge(budget, self.listed.capacity())?;
        for property in self.listed.values_mut() {
            *property = operation(property)?;
        }
        self.unlisted = operation(&self.unlisted)?;
        // A nonempty partition forces a visit to every gap, even if the
        // old array-index summary was empty.
        let partition = IndexedProperties::tail(0, Property::Opaque);
        self.indexed =
            self.indexed
                .try_combine(&partition, |previous, _| operation(previous), budget)?;
        Ok(())
    }

    fn combine(
        &mut self,
        other: &Self,
        budget: &WorkBudget,
        operation: impl Fn(&Property, &Property) -> Property,
    ) -> Result<(), BudgetExceeded> {
        charge(
            budget,
            self.listed
                .capacity()
                .saturating_add(other.listed.capacity()),
        )?;
        for (key, property) in &mut self.listed {
            charge(budget, key.len_bytes())?;
            let right = other.get(key);
            property.charge_pair(right, budget)?;
            *property = operation(property, right);
        }
        for (key, property) in &other.listed {
            charge(budget, key.len_bytes())?;
            if !self.listed.contains_key(key) {
                let left = self.unlisted_for_key(key);
                left.charge_pair(property, budget)?;
                let merged = operation(left, property);
                self.listed.insert(key.clone(), merged);
            }
        }
        self.unlisted.charge_pair(&other.unlisted, budget)?;
        self.unlisted = operation(&self.unlisted, &other.unlisted);
        self.indexed = self.indexed.combine(&other.indexed, operation, budget)?;
        Ok(())
    }

    fn join(&mut self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        self.shape.join(&other.shape, budget)?;
        self.combine(other, budget, Property::join)
    }

    fn copy_from(&mut self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        self.copy_key_order(other, budget)?;
        self.combine(other, budget, |previous, source| {
            source.copied_over(previous)
        })
    }
}

/// A possible receiver retains both the old and new descriptor states.
#[derive(Clone, Copy)]
enum Strength {
    Strong,
    Weak,
}

impl Strength {
    fn replace(
        self,
        previous: &Property,
        next: Property,
        budget: &WorkBudget,
    ) -> Result<Property, BudgetExceeded> {
        match self {
            Self::Strong => Ok(next),
            Self::Weak => {
                previous.charge_pair(&next, budget)?;
                Ok(previous.join(&next))
            }
        }
    }
}

/// Explicit prototypes of fresh allocations are known by identity. The
/// ordinary intrinsic prototype is deliberately unknown: its properties
/// may have been modified before a literal was even evaluated.
#[derive(Clone)]
enum Prototype {
    Unknown,
    Null,
    Objects(Locations),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AllocationKind {
    Ordinary,
    Array,
    Callable,
}

#[derive(Clone)]
pub(super) struct OwnData {
    kind: AllocationKind,
    prototype: Prototype,
    properties: Properties,
    closure: Option<ClosureOrigin>,
}

impl OwnData {
    pub(super) fn new(kind: AllocationKind) -> Self {
        let mut properties = Properties::default();
        if kind == AllocationKind::Array {
            // Every fresh Array has a mandatory non-enumerable length,
            // even before its elements or unknown spread tail are defined.
            properties.insert(
                "length".into(),
                Property::hidden_data(Some(Fact::Primitive(Value::Number(0.0)))),
            );
        }
        Self {
            kind,
            prototype: Prototype::Unknown,
            properties,
            closure: None,
        }
    }

    pub(super) fn callable(origin: Option<ClosureOrigin>) -> Self {
        let mut data = Self::new(AllocationKind::Callable);
        // Function-specific own descriptors (name, length, prototype,
        // arguments and caller) are not ordinary writable literal slots.
        data.properties.shape.unknown();
        data.properties.unlisted = Property::Opaque;
        data.properties.indexed = IndexedProperties::tail(0, Property::Opaque);
        data.closure = origin;
        data
    }

    pub(super) fn define_data(&mut self, key: JsString, value: Option<Fact>) {
        let property = if self.is_length(&key) {
            Property::hidden_data(value)
        } else {
            Property::data(value)
        };
        self.properties.insert(key, property);
    }

    pub(super) fn define_hidden_data(&mut self, key: JsString, value: Option<Fact>) {
        self.properties.insert(key, Property::hidden_data(value));
    }

    pub(super) fn define_mapped(&mut self, key: JsString, cell: CellId) {
        self.properties
            .insert(key, Property::Data(DataDescriptor::mapped(cell)));
    }

    pub(super) fn define_restricted(&mut self, key: JsString) {
        self.properties.insert(key, Property::Restricted);
    }

    #[cfg(test)]
    pub(super) fn define_accessor(&mut self, key: JsString) {
        self.properties
            .insert(key, Property::PresentOpaque(Enumerable::Yes));
    }

    pub(super) fn define_literal_accessor(
        &mut self,
        key: Option<JsString>,
        value: Option<Fact>,
        getter: bool,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let endpoint = AccessorEndpoint::defined(value);
        let definition = |previous: &Property| {
            let other = match previous {
                Property::Accessor(accessor) => accessor.other_endpoint(getter, budget)?,
                Property::Opaque | Property::PresentOpaque(_) => AccessorEndpoint::Unknown,
                _ => AccessorEndpoint::missing(),
            };
            charge(budget, endpoint.weight())?;
            let endpoint = endpoint.clone();
            let (get, set) = if getter {
                (endpoint, other)
            } else {
                (other, endpoint)
            };
            Ok(Property::Accessor(Box::new(AccessorProperty::exact(
                AccessorDescriptor { get, set },
            ))))
        };
        if let Some(key) = key {
            let next = definition(self.property(&key))?;
            self.properties.insert(key, next);
            Ok(())
        } else {
            self.properties.define_unknown_with(
                |previous| {
                    let next = definition(previous)?;
                    Strength::Weak.replace(previous, next, budget)
                },
                budget,
            )
        }
    }

    pub(super) fn set_literal_prototype(&mut self, value: Option<Fact>) {
        match value {
            Some(Fact::Primitive(Value::Null)) => self.prototype = Prototype::Null,
            Some(Fact::Objects(locations)) => self.prototype = Prototype::Objects(locations),
            Some(Fact::PartialPrimitive(facts)) if !facts.types.includes(ResultTypes::NULL) => {}
            None | Some(Fact::PartialPrimitive(_)) => self.prototype = Prototype::Unknown,
            // The special colon form ignores non-object, non-null values.
            Some(Fact::Primitive(_)) => {}
        }
    }

    fn delete_own(
        &mut self,
        key: JsStr<'_>,
        strength: Strength,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.properties
            .replace(key, Property::Absent, strength, budget)
    }

    /// An unknown computed definition can overwrite any one own key,
    /// and an unknown spread can overwrite any subset. Both join with the
    /// previous descriptor instead of conflating unknown values with accessors.
    pub(super) fn define_unknown_key(
        &mut self,
        value: Option<Fact>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.properties
            .define_unknown(&Property::data(value), budget)
    }

    /// Array spread cannot overwrite any of the already created prefix
    /// elements. Unknown later indices are data or absent, never accessors.
    pub(super) fn unknown_array_tail(&mut self, start: u32) {
        self.properties.shape.changed();
        self.properties.indexed = IndexedProperties::tail(start, Property::maybe_data(None));
    }

    fn property<'k>(&self, key: impl Into<JsStr<'k>>) -> &Property {
        let key = key.into();
        self.properties.get(key)
    }

    fn join(&mut self, other: &Self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        // A single allocation's prototype cannot change on any modeled
        // path. Unknown prototype mutation invalidates the allocation.
        self.properties.join(&other.properties, budget)
    }

    fn enumerable_data(
        &self,
        cells: &CellStore,
        excluded: &HashSet<JsString>,
        budget: &WorkBudget,
    ) -> Result<Option<Properties>, BudgetExceeded> {
        self.properties.charge_clone(budget)?;
        let mut properties = self.properties.clone();
        if self.kind == AllocationKind::Callable {
            return Ok(None);
        }
        for key in excluded {
            charge(budget, key.len_bytes())?;
            properties.listed.insert(key.clone(), Property::Absent);
        }
        for property in properties
            .listed
            .values_mut()
            .chain(std::iter::once(&mut properties.unlisted))
            .chain(
                properties
                    .indexed
                    .ranges
                    .iter_mut()
                    .map(|range| &mut range.property),
            )
        {
            *property =
                std::mem::replace(property, Property::Absent).into_enumerable(cells, budget)?;
        }
        properties
            .indexed
            .ranges
            .retain(|range| !matches!(range.property, Property::Absent));
        properties.filter_copied_key_order(budget)?;
        Ok(properties.data_only().then_some(properties))
    }

    /// Fast bulk copy of data-only descriptors, without executing user code.
    /// Accessor-bearing snapshots are interpreted in the shared evaluator.
    pub(super) fn spread_excluding(
        &mut self,
        environment: &Environment,
        source: &Fact,
        excluded: &HashSet<JsString>,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let Some(properties) = environment.enumerable_data(source, excluded, budget)? else {
            return Ok(false);
        };
        self.properties.copy_from(&properties, budget)?;
        Ok(true)
    }

    /// The destination is still under construction, not exposed to getters.
    /// Forked source alternatives therefore share its prototype but join
    /// independently defined properties and creation order.
    pub(super) fn copy_target(&self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        self.properties.charge_clone(budget)?;
        Ok(self.clone())
    }

    pub(super) fn join_copy_target(
        &mut self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.properties.join(&other.properties, budget)
    }

    /// `CopyDataProperties` uses `CreateDataProperty`, never a setter on the
    /// destination. A maybe-present source key may leave the old property.
    pub(super) fn define_copied_key<'k>(
        &mut self,
        key: impl Into<JsStr<'k>>,
        value: Option<Fact>,
        present: bool,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let key = key.into();
        self.properties.replace(
            key,
            Property::data(value),
            if present {
                Strength::Strong
            } else {
                Strength::Weak
            },
            budget,
        )
    }

    fn is_length<'k>(&self, key: impl Into<JsStr<'k>>) -> bool {
        let key = key.into();
        self.kind == AllocationKind::Array && key == "length"
    }

    fn length_value(value: Option<&Fact>) -> Option<u32> {
        exact_u32(value?.primitive()?.number()?)
    }

    fn exact_length(&self) -> Option<u32> {
        let Property::Data(value) = self.property("length") else {
            return None;
        };
        Self::length_value(value.fact())
    }

    fn can_write(&self, key: JsStr<'_>, value: Option<&Fact>) -> bool {
        !self.is_length(key) || Self::length_value(value).is_some()
    }

    fn write(
        &mut self,
        key: JsStr<'_>,
        value: Option<Fact>,
        strength: Strength,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if self.property(key).mapped_cell().is_some() {
            // The environment applies the cell write exactly once. Its
            // mapped descriptor and attributes remain unchanged.
            return Ok(());
        }
        if self.is_length(key) {
            let Some(length) = Self::length_value(value.as_ref()) else {
                return Ok(());
            };
            // Truncation changes only the removed indices and length.
            charge(budget, self.properties.listed.capacity())?;
            let mut changed = self
                .properties
                .indexed
                .ranges
                .last()
                .is_some_and(|range| range.end > length);
            for (key, property) in &mut self.properties.listed {
                charge(budget, key.len_bytes())?;
                if canonical_array_index_key(key).is_some_and(|index| index >= length) {
                    changed |= property.key_presence() != KeyPresence::Absent;
                    *property = strength.replace(property, Property::Absent, budget)?;
                }
            }
            if changed {
                self.properties.shape.changed();
            }
            self.properties.indexed.truncate(length, strength, budget)?;
            self.properties.replace(
                key,
                Property::hidden_data(Some(Fact::Primitive(Value::Number(f64::from(length))))),
                strength,
                budget,
            )
        } else {
            if self.kind == AllocationKind::Array
                && let Some(index) = canonical_array_index_key(key)
            {
                let length = self
                    .exact_length()
                    .map(|length| Fact::Primitive(Value::Number(f64::from(length.max(index + 1)))));
                self.properties.replace(
                    "length",
                    Property::hidden_data(length),
                    strength,
                    budget,
                )?;
            }
            let replacement = self.property(key).assigned(value);
            self.properties.replace(key, replacement, strength, budget)
        }
    }
}

/// Symbol keys are not individually tracked yet. Their descriptors are
/// covered by the existing unlisted-property lattice, including unknown
/// computed definitions and spreads. Query it without conflating a symbol
/// with its description or with a string key.
#[derive(Clone, Copy)]
enum LookupKey<'a> {
    String(JsStr<'a>),
    UntrackedSymbol,
}

impl LookupKey<'_> {
    fn property(self, data: &OwnData) -> &Property {
        match self {
            Self::String(key) => data.property(key),
            Self::UntrackedSymbol => &data.properties.unlisted,
        }
    }

    const fn weight(self) -> usize {
        match self {
            Self::String(key) => key.as_wtf8().len(),
            Self::UntrackedSymbol => 1,
        }
    }
}

/// A descriptor resolution distinguishes the ordinary missing-key result
/// from an opaque descriptor and from a known throwing intrinsic accessor.
#[derive(Clone, Copy)]
enum ResolvedDescriptor<'a> {
    Absent,
    Data(&'a DataDescriptor),
    Accessor(&'a AccessorDescriptor),
    PresentOpaque(Enumerable),
    Restricted,
}

impl ResolvedDescriptor<'_> {
    const fn enumerability(&self) -> Enumerable {
        match self {
            Self::Absent | Self::Restricted => Enumerable::No,
            Self::Data(data) => data.enumerable,
            Self::Accessor(_) => Enumerable::Yes,
            Self::PresentOpaque(enumerable) => *enumerable,
        }
    }

    const fn may_enumerate(&self) -> bool {
        !matches!(self.enumerability(), Enumerable::No)
    }
}

impl Property {
    /// Visit every possible present own descriptor. The returned flag is
    /// the distinct absent alternative; only a normal property lookup
    /// follows the prototype on that path.
    fn visit_own_descriptors(
        &self,
        mut visit: impl FnMut(ResolvedDescriptor<'_>) -> Result<(), BudgetExceeded>,
    ) -> Result<bool, BudgetExceeded> {
        Ok(match self {
            Self::Data(data) | Self::MaybeData(data) => {
                visit(ResolvedDescriptor::Data(data))?;
                matches!(self, Self::MaybeData(_))
            }
            Self::Absent => true,
            Self::Restricted => {
                visit(ResolvedDescriptor::Restricted)?;
                false
            }
            Self::Accessor(accessor) => {
                if let Some(data) = &accessor.data {
                    visit(ResolvedDescriptor::Data(data))?;
                }
                visit(ResolvedDescriptor::Accessor(&accessor.endpoints))?;
                accessor.absent
            }
            Self::PresentOpaque(enumerable) => {
                visit(ResolvedDescriptor::PresentOpaque(*enumerable))?;
                false
            }
            Self::Opaque => {
                visit(ResolvedDescriptor::PresentOpaque(Enumerable::Maybe))?;
                true
            }
        })
    }
}

/// A traversal client can stop at an own descriptor, examine the prototype
/// too, or reject an unproved shape. No path may silently skip a prototype.
enum PrototypeVisit {
    Stop,
    Follow,
    Unknown,
}

/// A modeled operation may have ordinary and intrinsic-throw outcomes.
/// Neither implies arbitrary user code. Opaque operations can have any
/// effects and are deliberately distinct from a known unknown data value.
pub(super) enum Access<T> {
    Normal(T),
    Throw,
    NormalOrThrow(T),
    Opaque,
}

impl<T> Access<T> {
    fn from_paths(normal: Option<T>, throws: bool) -> Self {
        match (normal, throws) {
            (Some(value), false) => Self::Normal(value),
            (Some(value), true) => Self::NormalOrThrow(value),
            (None, true) => Self::Throw,
            (None, false) => Self::Opaque,
        }
    }

    /// Rejection by an ordinary internal method has no effect before
    /// `PutValue` or deletion converts false to `TypeError` in strict code.
    fn rejected(strict: Option<bool>, result: T) -> Self {
        Self::from_paths(
            (strict != Some(true)).then_some(result),
            strict != Some(false),
        )
    }

    fn try_map<U>(
        self,
        map: impl FnOnce(T) -> Result<U, BudgetExceeded>,
    ) -> Result<Access<U>, BudgetExceeded> {
        Ok(match self {
            Self::Normal(value) => Access::Normal(map(value)?),
            Self::NormalOrThrow(value) => Access::NormalOrThrow(map(value)?),
            Self::Throw => Access::Throw,
            Self::Opaque => Access::Opaque,
        })
    }

    pub(super) const fn may_throw(&self) -> bool {
        matches!(self, Self::Throw | Self::NormalOrThrow(_))
    }
}

pub(super) type Lookup = Access<Option<Fact>>;

/// Receivers that may be changed on normal completion. A rejected sloppy
/// operation may also complete normally without changing any receiver.
pub(super) struct MutationTargets {
    locations: Locations,
    may_skip: bool,
}

impl MutationTargets {
    fn certain(locations: &Locations) -> Self {
        Self {
            locations: Rc::clone(locations),
            may_skip: false,
        }
    }

    fn from_alternatives(locations: Vec<AllocationId>, may_skip: bool) -> Option<Self> {
        (!locations.is_empty() || may_skip).then(|| Self {
            locations: locations.into(),
            may_skip,
        })
    }

    fn strength(&self) -> Strength {
        if self.locations.len() == 1 && !self.may_skip {
            Strength::Strong
        } else {
            Strength::Weak
        }
    }
}

pub(super) struct AccessorCall {
    pub(super) receiver: Fact,
    pub(super) callee: Fact,
}

pub(super) struct WritePlan {
    pub(super) data: Option<MutationTargets>,
    pub(super) setters: Vec<AccessorCall>,
}

#[derive(Default)]
struct WriteResolution {
    data: bool,
    throws: bool,
    skip: bool,
    setter: Option<Fact>,
}

pub(super) struct DeletePlan {
    targets: MutationTargets,
    pub(super) result: Option<bool>,
}

/// Merge an arbitrary number of possible property values without
/// repeatedly allocating growing sorted location unions. Preserve the
/// original shared fact until a genuinely different location set arrives.
#[derive(Default)]
enum LookupValues {
    #[default]
    Unseen,
    Unknown,
    Single(Fact),
    Union(NumericSet<AllocationId>),
}

impl LookupValues {
    fn add(&mut self, value: Option<&Fact>, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if matches!(self, Self::Unknown) {
            return Ok(());
        }
        let Some(value) = value else {
            *self = Self::Unknown;
            return Ok(());
        };
        match self {
            Self::Unseen => {
                *self = Self::Single(value.copy(budget)?);
            }
            Self::Single(previous) => {
                if let (Fact::Objects(left), Fact::Objects(right)) = (&*previous, value) {
                    if Rc::ptr_eq(left, right) {
                        return Ok(());
                    }
                    charge(budget, left.len().saturating_add(right.len()))?;
                    if left != right {
                        let mut union = NumericSet::default();
                        union.extend(left.iter().copied());
                        union.extend(right.iter().copied());
                        *self = Self::Union(union);
                    }
                } else {
                    *self = previous
                        .join(value, budget)?
                        .map_or(Self::Unknown, Self::Single);
                }
            }
            Self::Union(union) => {
                if let Fact::Objects(locations) = value {
                    charge(budget, locations.len())?;
                    union.extend(locations.iter().copied());
                } else {
                    *self = Self::Unknown;
                }
            }
            Self::Unknown => {}
        }
        Ok(())
    }

    fn finish(self, budget: &WorkBudget) -> Result<Option<Fact>, BudgetExceeded> {
        match self {
            Self::Unseen | Self::Unknown => Ok(None),
            Self::Single(value) => Ok(Some(value)),
            Self::Union(union) => {
                charge(
                    budget,
                    union.capacity().saturating_add(
                        union.len().saturating_mul(
                            usize::try_from(union.len().max(1).ilog2())
                                .unwrap_or(usize::MAX)
                                .saturating_add(1),
                        ),
                    ),
                )?;
                let mut locations = union.into_iter().collect::<Vec<_>>();
                locations.sort_unstable();
                Ok(Some(Fact::Objects(locations.into())))
            }
        }
    }
}

/// The same descriptor traversal can collect ordinary values or partition
/// them by callability. The latter must not collapse callable/nullish
/// alternatives into an unknown ordinary value before `GetMethod`.
trait ReadValues: Default {
    type Output;

    fn insert(
        &mut self,
        environment: &Environment,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded>;

    fn collect(self, budget: &WorkBudget) -> Result<Option<Self::Output>, BudgetExceeded>;
}

impl ReadValues for LookupValues {
    type Output = Option<Fact>;

    fn insert(
        &mut self,
        _environment: &Environment,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.add(value, budget)
    }

    fn collect(self, budget: &WorkBudget) -> Result<Option<Self::Output>, BudgetExceeded> {
        self.finish(budget).map(Some)
    }
}

pub(super) enum ReadPlan<T = Option<Fact>> {
    Value(T),
    Call {
        getters: Vec<AccessorCall>,
        data: Option<T>,
    },
}

struct ReadResolution<T> {
    data: Option<T>,
    getter: Option<Fact>,
    throws: bool,
}

impl<T> ReadResolution<T> {
    fn for_receiver(self, receiver: Fact) -> Access<ReadPlan<T>> {
        let normal = match self.getter {
            Some(callee) => Some(ReadPlan::Call {
                getters: vec![AccessorCall { receiver, callee }],
                data: self.data,
            }),
            None => self.data.map(ReadPlan::Value),
        };
        Access::from_paths(normal, self.throws)
    }
}

#[derive(Default)]
struct ReadCollector<D> {
    data: Option<D>,
    getters: LookupValues,
    throws: bool,
    opaque: bool,
}

impl<D: ReadValues> ReadCollector<D> {
    fn add(
        &mut self,
        descriptor: ResolvedDescriptor<'_>,
        environment: &Environment,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let undefined = Fact::Primitive(Value::Undefined);
        match descriptor {
            ResolvedDescriptor::Absent => self.add_data(Some(&undefined), environment, budget)?,
            ResolvedDescriptor::Data(value) => {
                self.add_data(value.value(&environment.bindings), environment, budget)?;
            }
            ResolvedDescriptor::Accessor(accessor) => match &accessor.get {
                AccessorEndpoint::Unknown => self.opaque = true,
                AccessorEndpoint::Known { callee, missing } => {
                    if *missing {
                        self.add_data(Some(&undefined), environment, budget)?;
                    }
                    if let Some(getter) = callee {
                        self.getters.add(Some(getter), budget)?;
                    }
                }
            },
            ResolvedDescriptor::Restricted => self.throws = true,
            ResolvedDescriptor::PresentOpaque(_) => self.opaque = true,
        }
        Ok(())
    }

    fn add_data(
        &mut self,
        value: Option<&Fact>,
        environment: &Environment,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.data
            .get_or_insert_with(D::default)
            .insert(environment, value, budget)
    }

    fn finish(
        self,
        budget: &WorkBudget,
    ) -> Result<Option<ReadResolution<D::Output>>, BudgetExceeded> {
        if self.opaque {
            return Ok(None);
        }
        let data = match self.data {
            Some(data) => {
                let Some(data) = data.collect(budget)? else {
                    return Ok(None);
                };
                Some(data)
            }
            None => None,
        };
        Ok(Some(ReadResolution {
            data,
            getter: self.getters.finish(budget)?,
            throws: self.throws,
        }))
    }
}

/// A snapshotted own key can become absent or non-enumerable before it
/// is visited. Reading only the eligible descriptors must never resolve
/// a prototype on the skipped path.
pub(super) enum OwnCopyPlan {
    Skip,
    Read {
        access: Access<ReadPlan>,
        may_skip: bool,
    },
}

/// A descriptor's possible call targets, without conflating nullish
/// absence, a noncallable value and an unknown effectful lookup.
#[derive(Default)]
pub(super) struct MethodCandidates {
    pub(super) callable: Option<Fact>,
    pub(super) missing: bool,
    pub(super) invalid: bool,
}

#[derive(Default)]
struct MethodCandidateBuilder {
    candidates: MethodCandidates,
    targets: NumericSet<AllocationId>,
    opaque: bool,
}

impl MethodCandidateBuilder {
    fn add(
        &mut self,
        environment: &Environment,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        match value {
            Some(Fact::Primitive(Value::Null | Value::Undefined)) => {
                self.candidates.missing = true;
            }
            Some(Fact::Primitive(_)) => self.candidates.invalid = true,
            Some(Fact::PartialPrimitive(facts)) => {
                self.candidates.missing |= facts.nullish() != Some(false);
                self.candidates.invalid |= facts.nullish() != Some(true);
            }
            Some(Fact::Objects(ids)) => {
                charge(budget, ids.len())?;
                for &id in ids.iter() {
                    match environment.allocation_kind(id) {
                        Some(AllocationKind::Callable) => {
                            self.targets.insert(id);
                        }
                        Some(_) => self.candidates.invalid = true,
                        None => self.opaque = true,
                    }
                }
            }
            None => self.opaque = true,
        }
        Ok(())
    }

    fn finish(mut self, budget: &WorkBudget) -> Result<Option<MethodCandidates>, BudgetExceeded> {
        if self.opaque {
            return Ok(None);
        }
        charge(
            budget,
            self.targets
                .capacity()
                .saturating_add(self.targets.len().saturating_mul(
                    usize::try_from(self.targets.len().bit_width()).unwrap_or(usize::MAX),
                )),
        )?;
        if !self.targets.is_empty() {
            let mut locations = self.targets.into_iter().collect::<Vec<_>>();
            locations.sort_unstable();
            self.candidates.callable = Some(Fact::Objects(locations.into()));
        }
        Ok(Some(self.candidates))
    }
}

impl ReadValues for MethodCandidateBuilder {
    type Output = MethodCandidates;

    fn insert(
        &mut self,
        environment: &Environment,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.add(environment, value, budget)
    }

    fn collect(self, budget: &WorkBudget) -> Result<Option<Self::Output>, BudgetExceeded> {
        self.finish(budget)
    }
}

impl MethodCandidates {
    pub(super) fn join(mut self, other: Self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        self.missing |= other.missing;
        self.invalid |= other.invalid;
        self.callable = match (self.callable, other.callable) {
            (Some(left), Some(right)) => left.join(&right, budget)?,
            (left, right) => left.or(right),
        };
        Ok(self)
    }
}

/// Bound dead allocation retention without tracing the entire live heap
/// after every statement. Collection is amortized against heap growth;
/// the first threshold avoids overhead on ordinary short functions.
pub(super) const MIN_COLLECTION_SIZE: usize = 64;

#[derive(Clone)]
pub(super) struct Environment {
    reachable: bool,
    bindings: CellStore,
    allocations: Rc<NumericMap<AllocationId, Rc<OwnData>>>,
    collection_threshold: usize,
    collection_floor: AllocationId,
    collection_suspended: bool,
    origins: Option<IdentityOrigins>,
}

impl Default for Environment {
    fn default() -> Self {
        Self {
            reachable: true,
            bindings: CellStore::default(),
            allocations: Rc::default(),
            collection_threshold: MIN_COLLECTION_SIZE,
            collection_floor: 0,
            collection_suspended: false,
            origins: None,
        }
    }
}

/// One trace owns its frontier and marks. Charge all traversed edges,
/// including location unions, rather than merely charging visited nodes.
struct Reachability<'b> {
    marked: NumericSet<AllocationId>,
    pending: Vec<AllocationId>,
    marked_instances: NumericSet<InstanceId>,
    pending_instances: Vec<InstanceId>,
    weight: usize,
    budget: &'b WorkBudget,
}

struct ExitProjection<'a, 'b> {
    entry: AllocationId,
    left: &'a Reachability<'b>,
    right: &'a Reachability<'b>,
}

impl<'b> Reachability<'b> {
    fn new(budget: &'b WorkBudget) -> Self {
        Self {
            marked: NumericSet::default(),
            pending: Vec::new(),
            marked_instances: NumericSet::default(),
            pending_instances: Vec::new(),
            weight: 0,
            budget,
        }
    }

    fn charge(&mut self, weight: usize) -> Result<(), BudgetExceeded> {
        self.budget
            .consume(u64::try_from(weight).unwrap_or(u64::MAX))?;
        self.weight = self.weight.saturating_add(weight);
        Ok(())
    }

    fn mark(&mut self, id: AllocationId) {
        if self.marked.insert(id) {
            self.pending.push(id);
        }
    }

    fn mark_instance(&mut self, id: InstanceId) {
        if self.marked_instances.insert(id) {
            self.pending_instances.push(id);
        }
    }

    fn locations(&mut self, locations: &Locations) -> Result<(), BudgetExceeded> {
        self.charge(locations.len())?;
        for &id in locations.iter() {
            self.mark(id);
        }
        Ok(())
    }

    fn fact(&mut self, fact: &Fact) -> Result<(), BudgetExceeded> {
        if let Fact::Objects(locations) = fact {
            self.locations(locations)?;
        }
        Ok(())
    }

    fn property(&mut self, property: &Property) -> Result<(), BudgetExceeded> {
        if let Some(fact) = property.fact() {
            self.fact(fact)?;
        }
        if let Property::Accessor(accessor) = property {
            for fact in accessor
                .endpoints
                .facts()
                .chain(accessor.data.as_ref().and_then(DataDescriptor::fact))
            {
                self.fact(fact)?;
            }
        }
        if let Some(cell) = property.mapped_cell() {
            self.charge(1)?;
            self.mark_instance(cell.instance());
        }
        Ok(())
    }

    fn object(&mut self, data: &OwnData) -> Result<(), BudgetExceeded> {
        self.charge(data.properties.listed.capacity().saturating_add(1))?;
        if let Some(closure) = &data.closure {
            for instance in closure.instances() {
                self.charge(1)?;
                self.mark_instance(instance);
            }
        }
        if let Prototype::Objects(locations) = &data.prototype {
            self.locations(locations)?;
        }
        for property in data.properties.listed.values() {
            self.property(property)?;
        }
        self.charge(data.properties.indexed.ranges.len())?;
        for range in &data.properties.indexed.ranges {
            self.property(&range.property)?;
        }
        self.property(&data.properties.unlisted)
    }
}

// Avoid cloning an entire shared map merely to discard its contents.
pub(super) fn clear_shared<K, V>(map: &mut Rc<NumericMap<K, V>>)
where
    K: std::hash::Hash + Eq,
{
    if let Some(unique) = Rc::get_mut(map) {
        unique.clear();
        unique.shrink_to(MIN_COLLECTION_SIZE);
    } else {
        *map = Rc::default();
    }
}

impl Environment {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// This heap is the state of the ordinary continuation. An expression
    /// whose every modeled outcome throws has no such continuation; its
    /// exceptional snapshots are owned by the surrounding completion flow.
    pub(super) const fn reachable(&self) -> bool {
        self.reachable
    }

    pub(super) const fn terminate(&mut self) {
        self.reachable = false;
    }

    /// Recognize a repeated abstract state cheaply. This is only a
    /// speculation stop condition, never a proof that the concrete loop
    /// diverges. Ignore allocation-birth history and collector bookkeeping.
    /// Descriptor sharing is sufficient for equality; changed descriptors
    /// deliberately prevent this fast path.
    pub(super) fn same_reaching_state(
        &self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        if !Rc::ptr_eq(&self.allocations, &other.allocations) {
            if self.allocations.len() != other.allocations.len() {
                return Ok(false);
            }
            charge(budget, self.allocations.capacity())?;
            if self.allocations.iter().any(|(id, data)| {
                !other
                    .allocations
                    .get(id)
                    .is_some_and(|other| Rc::ptr_eq(data, other))
            }) {
                return Ok(false);
            }
        }
        self.bindings.same_state(&other.bindings, budget)
    }

    /// Repeated loop bodies can leave unreachable lexical instances and
    /// allocations in otherwise identical heaps. Collection is deliberately
    /// amortized (and can be suspended while a caller holds temporaries),
    /// so raw map equality alone cannot detect an abstract stall.
    ///
    /// Compare the reachable graph without mutating either continuation.
    /// Pre-loop identities include suspended caller references and pending
    /// expression temporaries. Birth history itself does not represent a
    /// live value; it remains untouched for subsequent actual path joins.
    pub(super) fn same_live_loop_state(
        &self,
        other: &Self,
        roots: &[InstanceId],
        entry: AllocationId,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        // A changing induction or state cell is usually enough to decide
        // inequality, without tracing an entire live object graph.
        charge(budget, roots.len())?;
        for &id in roots {
            if !self.bindings.same_instance(&other.bindings, id, budget)? {
                return Ok(false);
            }
        }
        let floor = entry.max(self.collection_floor).max(other.collection_floor);
        let left = self.trace_reachable(roots.iter().copied(), floor, None, budget)?;
        let right = other.trace_reachable(roots.iter().copied(), floor, None, budget)?;
        charge(
            budget,
            left.marked
                .capacity()
                .saturating_add(left.marked_instances.capacity()),
        )?;
        if left.marked != right.marked || left.marked_instances != right.marked_instances {
            return Ok(false);
        }
        for id in left.marked {
            match (self.allocations.get(&id), other.allocations.get(&id)) {
                (Some(a), Some(b)) if Rc::ptr_eq(a, b) => {}
                (None, None) => {}
                _ => return Ok(false),
            }
        }
        for id in left.marked_instances {
            if !self.bindings.same_instance(&other.bindings, id, budget)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn clear(&mut self) {
        self.bindings.clear();
        clear_shared(&mut self.allocations);
        self.collection_threshold = MIN_COLLECTION_SIZE;
    }

    pub(super) fn opaque_effect(
        &mut self,
        keep: impl FnMut(CellId) -> Result<bool, BudgetExceeded>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.bindings.retain_primitives(keep, budget)?;
        clear_shared(&mut self.allocations);
        self.collection_threshold = MIN_COLLECTION_SIZE;
        Ok(())
    }

    /// An opaque exception can occur anywhere in the protected evaluation.
    /// All identities allocated so far may exist on that path, but no
    /// descriptor or binding fact can be carried across it.
    pub(super) fn unknown_exception(&self, next_identity: usize) -> Self {
        let mut environment = self.clone();
        environment.reachable = true;
        environment.clear();
        environment.origins = Some(IdentityOrigins::new(next_identity));
        environment
    }

    /// An exact ordinary function object's internal call target cannot be
    /// replaced by an own-property write. Unknown effects still erase
    /// its descriptor proof along with other heap information.
    pub(super) fn callable_origin(&self, id: AllocationId) -> Option<ClosureOrigin> {
        self.allocations.get(&id)?.closure.clone()
    }

    pub(super) fn allocation_kind(&self, id: AllocationId) -> Option<AllocationKind> {
        Some(self.allocations.get(&id)?.kind)
    }

    pub(super) fn reference_type(
        &self,
        locations: &Locations,
        budget: &WorkBudget,
    ) -> Result<Option<&'static str>, BudgetExceeded> {
        charge(budget, locations.len())?;
        let mut callable = None;
        for id in locations.iter() {
            let Some(data) = self.allocations.get(id) else {
                return Ok(None);
            };
            let kind = data.kind == AllocationKind::Callable;
            if callable.is_some_and(|previous| previous != kind) {
                return Ok(None);
            }
            callable = Some(kind);
        }
        Ok(callable.map(|kind| if kind { "function" } else { "object" }))
    }

    /// Internal callability is independent of ordinary property values.
    /// A primitive or a set of proven non-callable allocation identities
    /// cannot be invoked. Unknown values and lost identities prove nothing.
    pub(super) fn definitely_noncallable(
        &self,
        fact: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        match fact {
            Some(Fact::Primitive(_) | Fact::PartialPrimitive(_)) => Ok(true),
            Some(Fact::Objects(locations)) => {
                Ok(self.reference_type(locations, budget)? == Some("object"))
            }
            None => Ok(false),
        }
    }

    pub(super) fn get(&self, cell: CellId) -> Option<&Fact> {
        self.bindings.get(cell)
    }

    pub(super) fn read_binding(
        &self,
        cell: CellId,
        budget: &WorkBudget,
    ) -> Result<Option<Fact>, BudgetExceeded> {
        self.get(cell).map(|fact| fact.copy(budget)).transpose()
    }

    fn charge_allocation_copy(&self, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if Rc::strong_count(&self.allocations) > 1 {
            charge(budget, self.allocations.capacity())?;
        }
        Ok(())
    }

    pub(super) fn insert(
        &mut self,
        cell: CellId,
        fact: Fact,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.bindings.insert(cell, fact, budget)
    }

    pub(super) fn remove(
        &mut self,
        cell: CellId,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.bindings.remove(cell, budget)
    }

    pub(super) fn record_birth(
        &mut self,
        id: usize,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if let Some(origins) = &mut self.origins {
            origins.record(id, budget)?;
        }
        Ok(())
    }

    pub(super) fn copy_instance(
        &mut self,
        from: InstanceId,
        to: InstanceId,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.record_birth(to, budget)?;
        self.bindings.copy_instance(from, to, budget)
    }

    pub(super) fn allocate(
        &mut self,
        id: AllocationId,
        data: OwnData,
        budget: &WorkBudget,
    ) -> Result<Fact, BudgetExceeded> {
        self.charge_allocation_copy(budget)?;
        self.record_birth(id, budget)?;
        Rc::make_mut(&mut self.allocations).insert(id, Rc::new(data));
        Ok(Fact::Objects(Rc::from([id])))
    }

    /// The caller can have pending receiver/argument/return temporaries
    /// which are not represented by a lexical binding in the callee.
    pub(super) fn track_paths(&mut self, next_identity: usize) {
        self.origins
            .get_or_insert_with(|| IdentityOrigins::new(next_identity));
    }

    pub(super) fn enter_activation(&mut self, next_identity: usize) {
        self.collection_suspended = true;
        // An enclosing activation needs the entire nested creation
        // history, including allocations invalidated before a return.
        self.track_paths(next_identity);
    }

    pub(super) fn leave_activation(&mut self, caller: &Self) {
        self.collection_suspended = caller.collection_suspended;
        self.collection_floor = caller.collection_floor;
        if caller.origins.is_none() {
            self.origins = None;
        }
    }

    /// Preserve allocations that existed before an outstanding branch
    /// fork. The join interprets an absent pre-fork entry as invalidation,
    /// so ordinary unreachability must not erase that distinction.
    pub(super) const fn protect_before(&mut self, first_new: AllocationId) -> AllocationId {
        std::mem::replace(&mut self.collection_floor, first_new)
    }

    /// This may run only at statement boundaries, when no caller-held
    /// expression temporaries, pending assignment receivers or in-progress
    /// object literals need to be kept alive. Lexical bindings and their
    /// transitive (own-property and prototype) edges are the roots.
    pub(super) fn collect_if_needed(
        &mut self,
        roots: impl Iterator<Item = InstanceId>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if self.collection_suspended
            || self.allocations.len().saturating_add(self.bindings.len())
                < self.collection_threshold
        {
            return Ok(());
        }
        self.collect(roots, budget)
    }

    pub(super) fn collect_after_scope_exit(
        &mut self,
        retired: InstanceId,
        roots: impl Iterator<Item = InstanceId>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if self.collection_suspended {
            return Ok(());
        }
        let retired_cells = self.bindings.instance(retired).map_or(0, NumericMap::len);
        if retired_cells >= MIN_COLLECTION_SIZE
            && retired_cells >= self.allocations.len().div_ceil(2)
        {
            self.collect(roots, budget)?;
        }
        Ok(())
    }

    fn collect(
        &mut self,
        roots: impl Iterator<Item = InstanceId>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let trace = self.trace_reachable(roots, self.collection_floor, None, budget)?;
        self.retain_reachable(&trace, budget)
    }

    fn trace_reachable<'b>(
        &self,
        roots: impl Iterator<Item = InstanceId>,
        floor: AllocationId,
        value: Option<&Fact>,
        budget: &'b WorkBudget,
    ) -> Result<Reachability<'b>, BudgetExceeded> {
        let mut trace = Reachability::new(budget);
        if let Some(value) = value {
            trace.fact(value)?;
        }
        for instance in roots {
            trace.charge(1)?;
            trace.mark_instance(instance);
        }
        if floor != 0 {
            trace.charge(
                self.allocations
                    .capacity()
                    .saturating_add(self.bindings.capacity()),
            )?;
            for &id in self.allocations.keys() {
                if id < floor {
                    trace.mark(id);
                }
            }
            for id in self.bindings.ids() {
                if id < floor {
                    trace.mark_instance(id);
                }
            }
        }
        loop {
            if let Some(instance) = trace.pending_instances.pop() {
                if let Some(cells) = self.bindings.instance(instance) {
                    trace.charge(cells.capacity())?;
                    for fact in cells.values() {
                        trace.fact(fact)?;
                    }
                }
            } else if let Some(id) = trace.pending.pop() {
                if let Some(data) = self.allocations.get(&id) {
                    trace.object(data)?;
                }
            } else {
                break;
            }
        }
        Ok(trace)
    }

    fn retain_reachable(
        &mut self,
        trace: &Reachability<'_>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.bindings.retain(&trace.marked_instances, budget)?;
        charge(budget, self.allocations.capacity())?;
        if self.allocations.keys().any(|id| !trace.marked.contains(id)) {
            self.charge_allocation_copy(budget)?;
            Rc::make_mut(&mut self.allocations).retain(|id, _| trace.marked.contains(id));
        }
        if self.allocations.capacity()
            > self
                .allocations
                .len()
                .saturating_mul(4)
                .max(MIN_COLLECTION_SIZE)
        {
            self.charge_allocation_copy(budget)?;
            Rc::make_mut(&mut self.allocations).shrink_to_fit();
        }
        let live = self.allocations.len().saturating_add(self.bindings.len());
        self.collection_threshold = live
            .saturating_add(trace.weight.max(live))
            .max(MIN_COLLECTION_SIZE);
        Ok(())
    }

    /// Join normal reaching paths. Allocations created after the fork exist
    /// only in the branch that created them. Older allocations must still
    /// be valid in both branches: a missing entry means effects invalidated
    /// that proof, not that the allocation never existed.
    pub(super) fn join(
        &mut self,
        other: &Self,
        first_new: AllocationId,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        match (self.reachable, other.reachable) {
            (true, true) => {
                self.join_paths(other, Some(first_new), None, CellJoin::Reaching, budget)
            }
            (false, true) => {
                *self = other.clone();
                Ok(())
            }
            (_, false) => Ok(()),
        }
    }

    /// Return paths may diverge at different points in a function or loop.
    /// Absence must be established by per-path creation history, not by
    /// assuming every object created after the call began is branch-local.
    pub(super) fn join_returns(
        &mut self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.join_paths(other, None, None, CellJoin::Reaching, budget)
    }

    /// Join loop-head alternatives while widening changing scalar cells.
    /// No ordinary control-flow join uses this less precise domain.
    pub(super) fn widen_loop_head(
        &mut self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.join_paths(other, None, None, CellJoin::Widening, budget)
    }

    /// Project each completed invocation onto every caller-held identity
    /// and the returned value before joining. A local identity inaccessible
    /// through all tracked roots on one path cannot contribute contents to
    /// a read through a known reference on that path. Unknown edges remain
    /// unknown (and effects through them still invalidate the heap).
    ///
    /// Keep all pre-call identities, including caller temporaries, and mark
    /// referenced identities even when their descriptors were invalidated.
    /// This distinguishes an inaccessible local allocation from a live
    /// reference whose contents are unknown. Do not change birth history.
    pub(super) fn join_activation_exits(
        &mut self,
        other: &Self,
        left_value: Option<&Fact>,
        right_value: Option<&Fact>,
        entry: AllocationId,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let left = self.trace_reachable(std::iter::empty(), entry, left_value, budget)?;
        let right = other.trace_reachable(std::iter::empty(), entry, right_value, budget)?;
        self.retain_reachable(&left, budget)?;
        let mut other = other.clone();
        other.retain_reachable(&right, budget)?;
        let projection = ExitProjection {
            entry,
            left: &left,
            right: &right,
        };
        self.join_paths(&other, None, Some(&projection), CellJoin::Reaching, budget)
    }

    fn join_paths(
        &mut self,
        other: &Self,
        first_new: Option<AllocationId>,
        projection: Option<&ExitProjection<'_, '_>>,
        mode: CellJoin,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        // A failed join is not a usable abstract state: its caller aborts
        // the analysis. Stop merging immediately at the first budget error.
        let left_origins = self.origins.as_ref();
        let right_origins = other.origins.as_ref();
        let absent = |id, origins: Option<&IdentityOrigins>, trace: Option<&Reachability<'_>>| {
            if trace.is_some_and(|trace| {
                projection.is_some_and(|projection| id >= projection.entry)
                    && !trace.marked.contains(&id)
                    && !trace.marked_instances.contains(&id)
            }) {
                return Ok(true);
            }
            if let Some(floor) = first_new {
                return Ok(id >= floor);
            }
            if let Some(history) = origins {
                return Ok(!history.may_exist(id, budget)?);
            }
            Ok(false)
        };
        let absent_left = |id| absent(id, left_origins, projection.map(|p| p.left));
        let absent_right = |id| absent(id, right_origins, projection.map(|p| p.right));
        // Shared entries require no birth-history query. Check membership
        // only for genuinely absent identities, charging each visited radix
        // node instead of precharging all entries in both maps.
        self.bindings
            .join(&other.bindings, absent_left, absent_right, mode, budget)?;
        if !Rc::ptr_eq(&self.allocations, &other.allocations) {
            self.charge_allocation_copy(budget)?;
            charge(
                budget,
                self.allocations
                    .capacity()
                    .saturating_add(other.allocations.capacity()),
            )?;
            let allocations = Rc::make_mut(&mut self.allocations);
            let mut failure = Ok(());
            allocations.retain(|id, data| {
                if failure.is_err() {
                    return true;
                }
                let Some(right) = other.allocations.get(id) else {
                    return match absent_right(*id) {
                        Ok(keep) => keep,
                        Err(error) => {
                            failure = Err(error);
                            true
                        }
                    };
                };
                if !Rc::ptr_eq(data, right) {
                    failure = (|| {
                        if Rc::strong_count(data) > 1 {
                            data.properties.charge_clone(budget)?;
                        }
                        Rc::make_mut(data).join(right, budget)
                    })();
                }
                true
            });
            failure?;
            for (&id, data) in other.allocations.iter() {
                if let std::collections::hash_map::Entry::Vacant(entry) = allocations.entry(id)
                    && absent_left(id)?
                {
                    entry.insert(Rc::clone(data));
                }
            }
        }
        // Ordinary branch joins also combine creation history: losing a
        // birth here would let a later return join resurrect invalid data.
        if let (Some(left), Some(right)) = (&mut self.origins, &other.origins) {
            left.join(right, budget)?;
        } else {
            self.origins = None;
        }
        Ok(())
    }

    fn enumerable_data(
        &self,
        source: &Fact,
        excluded: &HashSet<JsString>,
        budget: &WorkBudget,
    ) -> Result<Option<Properties>, BudgetExceeded> {
        match source {
            Fact::Objects(locations) => {
                charge(budget, locations.len())?;
                let mut merged: Option<Properties> = None;
                for id in locations.iter() {
                    let Some(data) = self.allocations.get(id) else {
                        return Ok(None);
                    };
                    let Some(properties) =
                        data.enumerable_data(&self.bindings, excluded, budget)?
                    else {
                        return Ok(None);
                    };
                    if let Some(merged) = &mut merged {
                        merged.join(&properties, budget)?;
                    } else {
                        merged = Some(properties);
                    }
                }
                Ok(merged)
            }
            Fact::Primitive(value) => {
                let mut properties = Properties::default();
                // CopyDataProperties skips null/undefined, and primitive
                // wrappers other than String have no enumerable own keys.
                if let Value::String(value) = value {
                    budget.consume(u64::try_from(value.len_bytes()).unwrap_or(u64::MAX))?;
                    for (index, unit) in value.units().enumerate() {
                        if index % 256 == 0 {
                            budget.checkpoint()?;
                        }
                        // Each UTF-16 code unit is an independent own property.
                        let fact = Some(string_code_unit(unit));
                        let key = JsString::from(index.to_string());
                        if !excluded.contains(&key) {
                            properties.insert(key, Property::data(fact));
                        }
                    }
                }
                Ok(Some(properties))
            }
            Fact::PartialPrimitive(facts) if !facts.types.includes(ResultTypes::STRING) => {
                Ok(Some(Properties::default()))
            }
            Fact::PartialPrimitive(_) => Ok(None),
        }
    }

    /// Walk all reachable ordinary prototype alternatives once. The
    /// visitor decides whether an own descriptor shadows the rest of that
    /// path; the null endpoint is an explicit absent-descriptor witness.
    fn visit_prototype_paths<'a>(
        &'a self,
        locations: &Locations,
        budget: &WorkBudget,
        mut visit: impl FnMut(
            Option<(AllocationId, &'a OwnData)>,
        ) -> Result<PrototypeVisit, BudgetExceeded>,
    ) -> Result<bool, BudgetExceeded> {
        charge(budget, locations.len())?;
        if locations.is_empty() {
            return Ok(false);
        }
        let mut pending = locations.to_vec();
        let mut visited = NumericSet::default();
        while let Some(id) = pending.pop() {
            charge(budget, 1)?;
            if !visited.insert(id) {
                continue;
            }
            let Some(data) = self.allocations.get(&id) else {
                return Ok(false);
            };
            match visit(Some((id, data)))? {
                PrototypeVisit::Stop => continue,
                PrototypeVisit::Unknown => return Ok(false),
                PrototypeVisit::Follow => {}
            }
            match &data.prototype {
                Prototype::Unknown => return Ok(false),
                Prototype::Null => {
                    if matches!(visit(None)?, PrototypeVisit::Unknown) {
                        return Ok(false);
                    }
                }
                Prototype::Objects(prototypes) => {
                    charge(budget, prototypes.len())?;
                    if prototypes.is_empty() || prototypes.iter().any(|&prototype| prototype >= id)
                    {
                        return Ok(false);
                    }
                    pending.extend(prototypes.iter().copied());
                }
            }
        }
        Ok(true)
    }

    /// Resolve descriptors, not their values. A possible own data property
    /// contributes both its present descriptor and its inherited alternative.
    /// Attribute-only operations must not execute a getter.
    fn visit_resolved_descriptors(
        &self,
        locations: &Locations,
        key: LookupKey<'_>,
        budget: &WorkBudget,
        mut visit: impl FnMut(ResolvedDescriptor<'_>) -> Result<(), BudgetExceeded>,
    ) -> Result<bool, BudgetExceeded> {
        // Preserve the hot singleton own-data lookup without a graph allocation.
        if let [id] = locations.as_ref() {
            charge(budget, key.weight())?;
            let Some(data) = self.allocations.get(id) else {
                return Ok(false);
            };
            if let Property::Data(value) = key.property(data) {
                visit(ResolvedDescriptor::Data(value))?;
                return Ok(true);
            }
        }
        self.visit_prototype_paths(locations, budget, |data| {
            let Some((_, data)) = data else {
                visit(ResolvedDescriptor::Absent)?;
                return Ok(PrototypeVisit::Stop);
            };
            charge(budget, key.weight())?;
            Ok(if key.property(data).visit_own_descriptors(&mut visit)? {
                PrototypeVisit::Follow
            } else {
                PrototypeVisit::Stop
            })
        })
    }

    /// `HasProperty` needs descriptor presence, not `GetValue`. A getter
    /// (including an intrinsic throwing accessor) can be known to exist
    /// without being called. Uncertain ordinary presence is still inert;
    /// unknown prototypes or unproved descriptors may run proxy traps.
    pub(super) fn has_property<'k>(
        &self,
        locations: &Locations,
        key: impl Into<JsStr<'k>>,
        budget: &WorkBudget,
    ) -> Result<Access<Option<bool>>, BudgetExceeded> {
        let key = key.into();
        let mut present = false;
        let mut absent = false;
        let complete = self.visit_resolved_descriptors(
            locations,
            LookupKey::String(key),
            budget,
            |descriptor| {
                if matches!(descriptor, ResolvedDescriptor::Absent) {
                    absent = true;
                } else {
                    present = true;
                }
                Ok(())
            },
        )?;
        Ok(if complete {
            Access::Normal((present != absent).then_some(present))
        } else {
            Access::Opaque
        })
    }

    /// For-in does not read property values. Prove an empty enumeration
    /// from a complete ordinary prototype graph and the effective
    /// enumerability of every candidate string key. A definite hidden
    /// own property shadows even an enumerable inherited accessor.
    pub(super) fn definitely_empty_enumeration(
        &self,
        source: &Fact,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let Fact::Objects(locations) = source else {
            // Non-nullish primitive wrappers can inherit enumerable keys
            // from mutable ambient prototypes.
            return Ok(source.is_nullish());
        };
        let mut keys = HashSet::new();
        let complete = self.visit_prototype_paths(locations, budget, |data| {
            let Some((_, data)) = data else {
                return Ok(PrototypeVisit::Stop);
            };
            if data.properties.has_unlisted_enumerable_keys(budget)? {
                // There may be an untracked enumerable string key.
                return Ok(PrototypeVisit::Unknown);
            }
            charge(budget, data.properties.listed.capacity())?;
            for (key, property) in &data.properties.listed {
                if property.may_enumerate() {
                    charge(budget, key.len_bytes())?;
                    keys.insert(key.view());
                }
            }
            Ok(PrototypeVisit::Follow)
        })?;
        if !complete {
            return Ok(false);
        }
        for key in keys {
            let mut enumerable = false;
            let complete = self.visit_resolved_descriptors(
                locations,
                LookupKey::String(key),
                budget,
                |descriptor| {
                    enumerable |= descriptor.may_enumerate();
                    Ok(())
                },
            )?;
            if !complete || enumerable {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Partition resolved data values by internal callability. Unknown
    /// symbol identity contributes the unlisted descriptor's alternatives:
    /// success can select a known local callable even if absence is also
    /// possible. Never identify an ambient expression with @@iterator.
    pub(super) fn method_plan(
        &self,
        source: &Fact,
        key: Option<JsStr<'_>>,
        budget: &WorkBudget,
    ) -> Result<Access<ReadPlan<MethodCandidates>>, BudgetExceeded> {
        let Fact::Objects(locations) = source else {
            return Ok(if source.is_nullish() {
                Access::Throw
            } else {
                Access::Opaque
            });
        };
        self.object_read_plan::<MethodCandidateBuilder>(
            locations,
            key.map_or(LookupKey::UntrackedSymbol, LookupKey::String),
            budget,
        )
    }

    pub(super) fn classify_method(
        &self,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<Option<MethodCandidates>, BudgetExceeded> {
        let mut builder = MethodCandidateBuilder::default();
        builder.add(self, value, budget)?;
        builder.finish(budget)
    }

    /// Acquisition fails on every path if no possible iterator method is
    /// callable and the descriptor traversal itself is proved.
    pub(super) fn definitely_noniterable(
        &self,
        source: &Fact,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        Ok(match self.method_plan(source, None, budget)? {
            Access::Throw => true,
            Access::Normal(ReadPlan::Value(methods))
            | Access::NormalOrThrow(ReadPlan::Value(methods)) => methods.callable.is_none(),
            _ => false,
        })
    }

    /// Collect all resolved data and getter alternatives in one traversal.
    /// The evaluator invokes getters on the original receiver and joins
    /// their normal heaps with the data-only alternatives.
    pub(super) fn read_plan<'k>(
        &self,
        receiver: &Fact,
        key: impl Into<JsStr<'k>>,
        budget: &WorkBudget,
    ) -> Result<Access<ReadPlan>, BudgetExceeded> {
        let key = key.into();
        match receiver {
            Fact::Objects(locations) => {
                self.object_read_plan::<LookupValues>(locations, LookupKey::String(key), budget)
            }
            Fact::Primitive(Value::String(text)) => {
                read_string_own(text, key, budget)?.try_map(|fact| Ok(ReadPlan::Value(fact)))
            }
            Fact::Primitive(_) | Fact::PartialPrimitive(_) => Ok(Access::Opaque),
        }
    }

    fn object_read_plan<D: ReadValues>(
        &self,
        locations: &Locations,
        key: LookupKey<'_>,
        budget: &WorkBudget,
    ) -> Result<Access<ReadPlan<D::Output>>, BudgetExceeded> {
        let Some(resolution) = self.resolve_read::<D>(locations, key, budget)? else {
            return Ok(Access::Opaque);
        };
        if resolution.getter.is_none() || locations.len() == 1 {
            return Ok(resolution.for_receiver(Fact::Objects(Rc::clone(locations))));
        }
        // Data-only reads retain the shared prototype traversal above.
        // For executable descriptors resolve each receiver separately.
        let mut getters = Vec::new();
        charge(budget, locations.len())?;
        for &id in locations.iter() {
            let receiver = Rc::from([id]);
            let Some(path) = self.resolve_read::<LookupValues>(&receiver, key, budget)? else {
                return Ok(Access::Opaque);
            };
            if let Some(callee) = path.getter {
                getters.push(AccessorCall {
                    receiver: Fact::Objects(receiver),
                    callee,
                });
            }
        }
        Ok(Access::from_paths(
            Some(ReadPlan::Call {
                getters,
                data: resolution.data,
            }),
            resolution.throws,
        ))
    }

    fn resolve_read<D: ReadValues>(
        &self,
        locations: &Locations,
        key: LookupKey<'_>,
        budget: &WorkBudget,
    ) -> Result<Option<ReadResolution<D::Output>>, BudgetExceeded> {
        let mut collector = ReadCollector::<D>::default();
        let complete = self.visit_resolved_descriptors(locations, key, budget, |descriptor| {
            collector.add(descriptor, self, budget)
        })?;
        if !complete {
            return Ok(None);
        }
        collector.finish(budget)
    }

    pub(super) fn own_copy_plan<'k>(
        &self,
        id: AllocationId,
        key: impl Into<JsStr<'k>>,
        budget: &WorkBudget,
    ) -> Result<OwnCopyPlan, BudgetExceeded> {
        let key = key.into();
        charge(budget, key.as_wtf8().len())?;
        let Some(source) = self.allocations.get(&id) else {
            return Ok(OwnCopyPlan::Read {
                access: Access::Opaque,
                may_skip: true,
            });
        };
        let mut collector = ReadCollector::<LookupValues>::default();
        let mut may_skip = false;
        let mut eligible = false;
        let absent = source.property(key).visit_own_descriptors(|descriptor| {
            let enumerable = descriptor.enumerability();
            may_skip |= enumerable != Enumerable::Yes;
            if enumerable != Enumerable::No {
                eligible = true;
                collector.add(descriptor, self, budget)?;
            }
            Ok(())
        })?;
        if !eligible {
            return Ok(OwnCopyPlan::Skip);
        }
        let access = collector
            .finish(budget)?
            .map_or(Access::Opaque, |resolution| {
                resolution.for_receiver(Fact::Objects(Rc::from([id])))
            });
        Ok(OwnCopyPlan::Read {
            access,
            may_skip: may_skip || absent,
        })
    }

    // Low-level data lookup tests deliberately do not execute user code.
    #[cfg(test)]
    pub(super) fn read_value<'k>(
        &self,
        receiver: &Fact,
        key: impl Into<JsStr<'k>>,
        budget: &WorkBudget,
    ) -> Result<Lookup, BudgetExceeded> {
        let key = key.into();
        let result = self.read_plan(receiver, key, budget)?;
        Ok(match result {
            Access::Normal(ReadPlan::Value(value)) => Access::Normal(value),
            Access::NormalOrThrow(ReadPlan::Value(value)) => Access::NormalOrThrow(value),
            Access::Throw => Access::Throw,
            _ => Access::Opaque,
        })
    }

    #[cfg(test)]
    pub(super) fn read<'k>(
        &self,
        locations: &Locations,
        key: impl Into<JsStr<'k>>,
        budget: &WorkBudget,
    ) -> Result<Lookup, BudgetExceeded> {
        let key = key.into();
        self.read_value(&Fact::Objects(Rc::clone(locations)), key, budget)
    }

    fn update(
        &mut self,
        targets: &MutationTargets,
        budget: &WorkBudget,
        apply: impl Fn(&mut OwnData, Strength) -> Result<(), BudgetExceeded>,
    ) -> Result<bool, BudgetExceeded> {
        let locations = &targets.locations;
        charge(budget, locations.len())?;
        if locations.is_empty() {
            return Ok(targets.may_skip);
        }
        let strength = targets.strength();
        self.charge_allocation_copy(budget)?;
        let allocations = Rc::make_mut(&mut self.allocations);
        for id in locations.iter() {
            let Some(data) = allocations.get_mut(id) else {
                return Ok(false);
            };
            if Rc::strong_count(data) > 1 {
                data.properties.charge_clone(budget)?;
            }
            apply(Rc::make_mut(data), strength)?;
        }
        Ok(true)
    }

    fn write_mapped_cells(
        &mut self,
        targets: &MutationTargets,
        key: JsStr<'_>,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let mut cells = NumericSet::default();
        let mut plain = targets.may_skip;
        for id in targets.locations.iter() {
            charge(budget, 1)?;
            let cell = self
                .allocations
                .get(id)
                .and_then(|data| data.property(key).mapped_cell());
            if let Some(cell) = cell {
                cells.insert(cell);
            } else {
                plain = true;
            }
        }
        let strong = !plain && cells.len() == 1;
        for cell in cells {
            let next = if strong {
                value.map(|fact| fact.copy(budget)).transpose()?
            } else if let (Some(old), Some(value)) = (self.bindings.get(cell), value) {
                old.join(value, budget)?
            } else {
                None
            };
            if let Some(next) = next {
                self.bindings.insert(cell, next, budget)?;
            } else {
                self.bindings.remove(cell, budget)?;
            }
        }
        Ok(())
    }

    /// Partition ordinary [[Set]] outcomes before evaluating any setter.
    /// Unlike `GetValue` this must distinguish missing setter from missing
    /// getter, and use the original receiver even for inherited setters.
    fn resolve_write(
        &self,
        locations: &Locations,
        key: JsStr<'_>,
        strict: Option<bool>,
        budget: &WorkBudget,
    ) -> Result<Option<WriteResolution>, BudgetExceeded> {
        let mut result = WriteResolution::default();
        let mut setters = LookupValues::default();
        let mut opaque = false;
        let complete = self.visit_resolved_descriptors(
            locations,
            LookupKey::String(key),
            budget,
            |descriptor| {
                match descriptor {
                    ResolvedDescriptor::Absent | ResolvedDescriptor::Data(_) => result.data = true,
                    ResolvedDescriptor::Restricted => {
                        // V8 can reject a restricted arguments write without
                        // invoking the throwing setter in sloppy execution.
                        result.throws = true;
                        result.skip |= strict != Some(true);
                    }
                    ResolvedDescriptor::Accessor(accessor) => match &accessor.set {
                        AccessorEndpoint::Unknown => opaque = true,
                        AccessorEndpoint::Known { callee, missing } => {
                            if *missing {
                                result.throws |= strict != Some(false);
                                result.skip |= strict != Some(true);
                            }
                            if let Some(setter) = callee {
                                setters.add(Some(setter), budget)?;
                            }
                        }
                    },
                    ResolvedDescriptor::PresentOpaque(_) => opaque = true,
                }
                Ok(())
            },
        )?;
        if !complete || opaque {
            return Ok(None);
        }
        result.setter = setters.finish(budget)?;
        Ok(Some(result))
    }

    pub(super) fn plan_write<'k>(
        &self,
        locations: &Locations,
        key: impl Into<JsStr<'k>>,
        value: Option<&Fact>,
        strict: Option<bool>,
        budget: &WorkBudget,
    ) -> Result<Access<WritePlan>, BudgetExceeded> {
        let key = key.into();
        let Some(resolution) = self.resolve_write(locations, key, strict, budget)? else {
            return Ok(Access::Opaque);
        };
        charge(budget, locations.len())?;
        if key == "length" {
            charge(
                budget,
                locations
                    .len()
                    .saturating_mul(value.map_or(1, Fact::clone_weight)),
            )?;
        }
        if resolution.data
            && !resolution.throws
            && !resolution.skip
            && resolution.setter.is_none()
            && locations.iter().all(|id| {
                self.allocations
                    .get(id)
                    .is_some_and(|data| data.can_write(key, value))
            })
        {
            return Ok(Access::Normal(WritePlan {
                data: Some(MutationTargets::certain(locations)),
                setters: Vec::new(),
            }));
        }
        self.plan_alternative_writes(locations, key, value, strict, budget)
    }

    fn plan_alternative_writes(
        &self,
        locations: &Locations,
        key: JsStr<'_>,
        value: Option<&Fact>,
        strict: Option<bool>,
        budget: &WorkBudget,
    ) -> Result<Access<WritePlan>, BudgetExceeded> {
        let mut normal = Vec::with_capacity(locations.len());
        let mut setters = Vec::new();
        let mut throws = false;
        let mut may_skip = false;
        for &id in locations.iter() {
            charge(budget, 1)?;
            let Some(data) = self.allocations.get(&id) else {
                return Ok(Access::Opaque);
            };
            let receiver = Rc::from([id]);
            let Some(resolution) = self.resolve_write(&receiver, key, strict, budget)? else {
                return Ok(Access::Opaque);
            };
            throws |= resolution.throws;
            may_skip |= resolution.skip;
            if let Some(callee) = resolution.setter {
                setters.push(AccessorCall {
                    receiver: Fact::Objects(receiver),
                    callee,
                });
            }
            if resolution.data {
                if data.can_write(key, value) {
                    normal.push(id);
                } else if value
                    .and_then(Fact::primitive)
                    .and_then(Value::number)
                    .is_some()
                {
                    // Only a known invalid primitive ArraySetLength proves a throw.
                    throws = true;
                } else {
                    return Ok(Access::Opaque);
                }
            }
        }
        let data = MutationTargets::from_alternatives(normal, may_skip);
        let normal = (data.is_some() || !setters.is_empty()).then_some(WritePlan { data, setters });
        Ok(Access::from_paths(normal, throws))
    }

    pub(super) fn apply_write<'k>(
        &mut self,
        targets: &MutationTargets,
        key: impl Into<JsStr<'k>>,
        value: Option<&Fact>,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let key = key.into();
        self.write_mapped_cells(targets, key, value, budget)?;
        self.update(targets, budget, |data, strength| {
            if let Some(value) = value {
                charge(budget, value.clone_weight())?;
            }
            data.write(key, value.cloned(), strength, budget)
        })
    }

    /// Own-property deletion cannot invoke an inherited accessor. Array
    /// length and restricted arguments properties are non-configurable.
    /// Strict failure throws before mutation; sloppy failure returns false.
    /// When strictness is unknown, both completions must be retained.
    pub(super) fn plan_delete<'k>(
        &self,
        locations: &Locations,
        key: impl Into<JsStr<'k>>,
        strict: Option<bool>,
        budget: &WorkBudget,
    ) -> Result<Access<DeletePlan>, BudgetExceeded> {
        let key = key.into();
        charge(budget, locations.len())?;
        let mut rejected = false;
        for id in locations.iter() {
            let Some(data) = self.allocations.get(id) else {
                return Ok(Access::Opaque);
            };
            if data.kind == AllocationKind::Callable {
                return Ok(Access::Opaque);
            }
            rejected |= data.is_length(key) || matches!(data.property(key), Property::Restricted);
        }
        if !rejected {
            return Ok(Access::Normal(DeletePlan {
                targets: MutationTargets::certain(locations),
                result: Some(true),
            }));
        }
        let mut normal = Vec::with_capacity(locations.len());
        for &id in locations.iter() {
            charge(budget, 1)?;
            let Some(data) = self.allocations.get(&id) else {
                return Ok(Access::Opaque);
            };
            if !data.is_length(key) && !matches!(data.property(key), Property::Restricted) {
                normal.push(id);
            }
        }
        let may_skip = strict != Some(true);
        let result = if !may_skip {
            Some(true)
        } else if normal.is_empty() {
            Some(false)
        } else {
            None
        };
        Ok(Access::from_paths(
            MutationTargets::from_alternatives(normal, may_skip)
                .map(|targets| DeletePlan { targets, result }),
            strict != Some(false),
        ))
    }

    pub(super) fn apply_delete<'k>(
        &mut self,
        plan: &DeletePlan,
        key: impl Into<JsStr<'k>>,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let key = key.into();
        self.update(&plan.targets, budget, |data, strength| {
            data.delete_own(key, strength, budget)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_syntax::symbol::SymbolId;

    impl Environment {
        fn write_normal(
            &mut self,
            locations: &Locations,
            key: &str,
            value: Option<&Fact>,
            budget: &WorkBudget,
        ) -> Result<bool, BudgetExceeded> {
            if let Access::Normal(WritePlan {
                data: Some(locations),
                setters,
            }) = self.plan_write(locations, key, value, Some(true), budget)?
            {
                assert!(setters.is_empty());
                self.apply_write(&locations, key, value, budget)
            } else {
                Ok(false)
            }
        }
    }

    #[test]
    fn enumeration_order_and_revisions_preserve_only_structurally_stable_paths()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("ordered-key-shapes");
        let mut heap = Environment::new();
        let mut prototype = OwnData::new(AllocationKind::Ordinary);
        prototype.set_literal_prototype(Some(Fact::Primitive(Value::Null)));
        prototype.define_accessor("x".into());
        prototype.define_data("z".into(), None);
        let prototype = heap.allocate(0, prototype, &budget)?;

        let mut data = OwnData::new(AllocationKind::Ordinary);
        data.set_literal_prototype(Some(prototype));
        data.define_data("b".into(), None);
        data.define_hidden_data("x".into(), None);
        data.define_data("10".into(), None);
        data.define_data("2".into(), None);
        data.define_data("b".into(), Some(Fact::Primitive(Value::Number(1.0))));
        data.define_data("a".into(), None);
        let source = heap.allocate(1, data, &budget)?;
        let plan = heap
            .enumeration_plan(&source, &budget)?
            .unwrap_or_else(|| unreachable!());
        assert_eq!(plan.keys, ["2", "10", "b", "a", "z"]);
        assert!(plan.unchanged(&heap, &budget)?);

        let mut value_update = heap.clone();
        let target = Rc::from([1]);
        let value = Fact::Primitive(Value::Number(7.0));
        assert!(value_update.write_normal(&target, "b", Some(&value), &budget)?);
        assert!(plan.unchanged(&value_update, &budget)?);
        let mut joined = heap.clone();
        joined.join(&value_update, 2, &budget)?;
        assert!(plan.unchanged(&joined, &budget)?);

        let mut added = value_update.clone();
        assert!(added.write_normal(&target, "new", Some(&value), &budget)?);
        assert!(plan.unchanged(&added, &budget)?);
        let mut joined_add = value_update.clone();
        joined_add.join(&added, 2, &budget)?;
        assert!(plan.unchanged(&joined_add, &budget)?);
        let mut inherited_add = value_update.clone();
        assert!(inherited_add.write_normal(&Rc::from([0]), "new", Some(&value), &budget)?);
        assert!(!plan.unchanged(&inherited_add, &budget)?);

        let mut changed = value_update;
        let Access::Normal(deletion) = changed.plan_delete(&target, "a", Some(false), &budget)?
        else {
            unreachable!()
        };
        assert!(changed.apply_delete(&deletion, "a", &budget)?);
        assert!(changed.write_normal(&target, "a", None, &budget)?);
        let restored = changed
            .enumeration_plan(&source, &budget)?
            .unwrap_or_else(|| unreachable!());
        assert_eq!(restored.keys, plan.keys);
        assert!(!plan.unchanged(&changed, &budget)?);
        joined.join(&changed, 2, &budget)?;
        assert!(!plan.unchanged(&joined, &budget)?);
        Ok(())
    }

    #[test]
    fn enumeration_shared_prototype_dag_proof_does_not_expand_paths() -> Result<(), BudgetExceeded>
    {
        let unlimited = WorkBudget::unlimited("enumeration-dag-setup");
        let mut heap = Environment::new();
        let mut previous = Fact::Primitive(Value::Null);
        // 2^20 possible prototype routes, but only 40 allocation nodes.
        for layer in 0..20 {
            let first = layer * 2;
            for id in first..first + 2 {
                let mut data = OwnData::new(AllocationKind::Ordinary);
                data.set_literal_prototype(Some(previous.clone()));
                data.define_data(format!("k{layer}").into(), None);
                if id == first {
                    data.define_hidden_data("shadow".into(), None);
                } else {
                    data.define_data("shadow".into(), None);
                }
                heap.allocate(id, data, &unlimited)?;
            }
            previous = Fact::Objects(Rc::from([first, first + 1]));
        }
        let mut root = OwnData::new(AllocationKind::Ordinary);
        root.set_literal_prototype(Some(previous));
        root.define_hidden_data("shadow".into(), None);
        let source = heap.allocate(40, root, &unlimited)?;
        let budget = WorkBudget::new(
            "enumeration-dag-proof",
            work_budget::BudgetLimits::work(40_000),
        );
        let plan = heap
            .enumeration_plan(&source, &budget)?
            .unwrap_or_else(|| unreachable!());
        assert_eq!(
            plan.keys,
            (0..20)
                .rev()
                .map(|layer| JsString::from(format!("k{layer}")))
                .collect::<Vec<_>>()
        );
        assert!(plan.unchanged(&heap, &budget)?);
        Ok(())
    }

    #[test]
    fn empty_enumeration_resolves_descriptor_attributes_without_get_value()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("empty-enumeration");
        let mut heap = Environment::new();
        let null = Fact::Primitive(Value::Null);
        assert!(heap.definitely_empty_enumeration(&null, &budget)?);
        assert!(!heap.definitely_empty_enumeration(
            &Fact::Primitive(Value::String(ecma_semantics::JsString::new())),
            &budget
        )?);

        let mut inherited = OwnData::new(AllocationKind::Ordinary);
        inherited.set_literal_prototype(Some(null.clone()));
        inherited.define_accessor("x".into());
        let inherited = heap.allocate(0, inherited, &budget)?;
        assert!(!heap.definitely_empty_enumeration(&inherited, &budget)?);

        let mut shadow = OwnData::new(AllocationKind::Ordinary);
        shadow.set_literal_prototype(Some(inherited.clone()));
        shadow.define_hidden_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        let shadow = heap.allocate(1, shadow, &budget)?;
        assert!(heap.definitely_empty_enumeration(&shadow, &budget)?);

        let mut restricted = OwnData::new(AllocationKind::Ordinary);
        restricted.set_literal_prototype(Some(inherited.clone()));
        restricted.define_restricted("x".into());
        let restricted = heap.allocate(2, restricted, &budget)?;
        assert!(heap.definitely_empty_enumeration(&restricted, &budget)?);
        assert!(matches!(
            heap.read_value(&restricted, "x", &budget)?,
            Access::Throw
        ));

        let mut maybe_shadow = OwnData::new(AllocationKind::Ordinary);
        maybe_shadow.set_literal_prototype(Some(inherited));
        maybe_shadow.define_hidden_data("x".into(), None);
        maybe_shadow.delete_own(JsStr::from_utf8("x"), Strength::Weak, &budget)?;
        let maybe_shadow = heap.allocate(3, maybe_shadow, &budget)?;
        assert!(!heap.definitely_empty_enumeration(&maybe_shadow, &budget)?);

        let empty_alternatives = Fact::Objects(Rc::from([1, 2]));
        assert!(heap.definitely_empty_enumeration(&empty_alternatives, &budget)?);
        let nonempty_alternatives = Fact::Objects(Rc::from([1, 3]));
        assert!(!heap.definitely_empty_enumeration(&nonempty_alternatives, &budget)?);

        let mut unknown = OwnData::new(AllocationKind::Ordinary);
        unknown.set_literal_prototype(Some(null.clone()));
        unknown.define_unknown_key(Some(Fact::Primitive(Value::Number(7.0))), &budget)?;
        let unknown = heap.allocate(4, unknown, &budget)?;
        assert!(!heap.definitely_empty_enumeration(&unknown, &budget)?);

        let mut array = OwnData::new(AllocationKind::Array);
        array.set_literal_prototype(Some(null));
        array.define_data("length".into(), Some(Fact::Primitive(Value::Number(0.0))));
        let array = heap.allocate(5, array, &budget)?;
        assert!(heap.definitely_empty_enumeration(&array, &budget)?);
        let locations = Rc::from([5]);
        assert!(heap.write_normal(
            &locations,
            "length",
            Some(&Fact::Primitive(Value::Number(4.0))),
            &budget
        )?);
        assert!(heap.definitely_empty_enumeration(&array, &budget)?);
        assert!(heap.write_normal(
            &locations,
            "0",
            Some(&Fact::Primitive(Value::Number(7.0))),
            &budget
        )?);
        assert!(!heap.definitely_empty_enumeration(&array, &budget)?);
        let Access::Normal(plan) = heap.plan_delete(&locations, "0", Some(false), &budget)? else {
            unreachable!()
        };
        assert!(heap.apply_delete(&plan, "0", &budget)?);
        assert!(heap.definitely_empty_enumeration(&array, &budget)?);
        Ok(())
    }

    #[test]
    fn intrinsic_access_plans_keep_normal_receivers_and_exceptional_paths()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("descriptor-completions");
        let mut heap = Environment::new();
        let mut poison = OwnData::new(AllocationKind::Ordinary);
        poison.define_restricted("callee".into());
        heap.allocate(0, poison, &budget)?;
        let mut ordinary = OwnData::new(AllocationKind::Ordinary);
        ordinary.define_data("callee".into(), Some(Fact::Primitive(Value::Number(7.0))));
        heap.allocate(1, ordinary, &budget)?;
        let mut opaque = OwnData::new(AllocationKind::Ordinary);
        opaque.define_accessor("callee".into());
        heap.allocate(2, opaque, &budget)?;
        assert!(matches!(
            heap.read(&Rc::from([0]), "callee", &budget)?,
            Access::Throw
        ));
        let mixed = Rc::from([0, 1]);
        assert!(matches!(
            heap.read(&mixed, "callee", &budget)?,
            Access::NormalOrThrow(Some(Fact::Primitive(Value::Number(7.0))))
        ));
        assert!(matches!(
            heap.read(&Rc::from([0, 1, 2]), "callee", &budget)?,
            Access::Opaque
        ));
        let value = Fact::Primitive(Value::Number(9.0));
        let Access::NormalOrThrow(WritePlan {
            data: Some(normal),
            setters,
        }) = heap.plan_write(&mixed, "callee", Some(&value), Some(true), &budget)?
        else {
            unreachable!()
        };
        assert!(setters.is_empty());
        assert_eq!(&*normal.locations, &[1]);
        assert!(!normal.may_skip);
        assert!(heap.apply_write(&normal, "callee", Some(&value), &budget)?);
        assert!(matches!(
            heap.read(&mixed, "callee", &budget)?,
            Access::NormalOrThrow(Some(Fact::Primitive(Value::Number(9.0))))
        ));
        Ok(())
    }

    fn assert_partial_normal(access: Access<Option<Fact>>, expected: ResultFacts) {
        let Access::Normal(Some(fact)) = access else {
            unreachable!("expected a proved ordinary data read");
        };
        assert!(
            fact.primitive().is_none(),
            "read incorrectly claims an exact value"
        );
        assert_eq!(fact.primitive_facts(), Some(expected));
    }

    #[test]
    fn rejected_sloppy_writes_keep_unmodified_normal_heaps_and_mapped_cells()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("sloppy-write-completions");
        let mut heap = Environment::new();
        let mut poison = OwnData::new(AllocationKind::Ordinary);
        poison.define_restricted("callee".into());
        heap.allocate(0, poison, &budget)?;
        let mut mapped = OwnData::new(AllocationKind::Ordinary);
        mapped.define_mapped("callee".into(), cell(0));
        heap.allocate(1, mapped, &budget)?;
        heap.insert(cell(0), Fact::Primitive(Value::Number(7.0)), &budget)?;

        let value = Fact::Primitive(Value::Number(9.0));
        let Access::NormalOrThrow(WritePlan {
            data: Some(rejected),
            setters,
        }) = heap.plan_write(&Rc::from([0]), "callee", Some(&value), Some(false), &budget)?
        else {
            unreachable!()
        };
        assert!(setters.is_empty());
        assert!(rejected.may_skip && rejected.locations.is_empty());
        assert!(heap.apply_write(&rejected, "callee", Some(&value), &budget)?);
        assert!(matches!(
            heap.read(&Rc::from([0]), "callee", &budget)?,
            Access::Throw
        ));

        let Access::NormalOrThrow(WritePlan {
            data: Some(mixed),
            setters,
        }) = heap.plan_write(
            &Rc::from([0, 1]),
            "callee",
            Some(&value),
            Some(false),
            &budget,
        )?
        else {
            unreachable!()
        };
        assert!(setters.is_empty());
        assert!(mixed.may_skip);
        assert_eq!(&*mixed.locations, &[1]);
        assert!(heap.apply_write(&mixed, "callee", Some(&value), &budget)?);
        let expected = ResultFacts::with_truthiness(ResultTypes::NUMBER, true);
        let binding = heap.get(cell(0)).unwrap_or_else(|| unreachable!());
        assert!(binding.primitive().is_none());
        assert_eq!(binding.primitive_facts(), Some(expected));
        assert_partial_normal(heap.read(&Rc::from([1]), "callee", &budget)?, expected);
        Ok(())
    }

    #[test]
    fn delete_plans_distinguish_rejected_normal_and_exceptional_paths() -> Result<(), BudgetExceeded>
    {
        let budget = WorkBudget::unlimited("delete-completions");
        let mut heap = Environment::new();
        let mut array = OwnData::new(AllocationKind::Array);
        array.define_data("length".into(), Some(Fact::Primitive(Value::Number(1.0))));
        heap.allocate(0, array, &budget)?;
        let mut object = OwnData::new(AllocationKind::Ordinary);
        object.set_literal_prototype(Some(Fact::Primitive(Value::Null)));
        object.define_data("length".into(), Some(Fact::Primitive(Value::Number(7.0))));
        heap.allocate(1, object, &budget)?;

        let array = Rc::from([0]);
        assert!(matches!(
            heap.plan_delete(&array, "length", Some(true), &budget)?,
            Access::Throw
        ));
        let Access::Normal(rejected) = heap.plan_delete(&array, "length", Some(false), &budget)?
        else {
            unreachable!()
        };
        assert_eq!(rejected.result, Some(false));
        assert!(heap.apply_delete(&rejected, "length", &budget)?);
        assert!(matches!(
            heap.read(&array, "length", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(1.0))))
        ));
        assert!(matches!(
            heap.plan_delete(&array, "length", None, &budget)?,
            Access::NormalOrThrow(_)
        ));

        let mixed = Rc::from([0, 1]);
        let mut sloppy = heap.clone();
        let Access::Normal(plan) = sloppy.plan_delete(&mixed, "length", Some(false), &budget)?
        else {
            unreachable!()
        };
        assert_eq!(plan.result, None);
        assert!(sloppy.apply_delete(&plan, "length", &budget)?);
        assert_partial_normal(
            sloppy.read(&Rc::from([1]), "length", &budget)?,
            ResultFacts::of_type(ResultTypes::NUMBER.union(ResultTypes::UNDEFINED)),
        );

        let Access::NormalOrThrow(plan) =
            heap.plan_delete(&mixed, "length", Some(true), &budget)?
        else {
            unreachable!()
        };
        assert_eq!(plan.result, Some(true));
        assert!(heap.apply_delete(&plan, "length", &budget)?);
        assert!(matches!(
            heap.read(&Rc::from([1]), "length", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Undefined)))
        ));
        Ok(())
    }

    #[test]
    fn array_length_failure_plans_do_not_mutate_the_heap() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("array-length-completions");
        let mut heap = Environment::new();
        let mut array = OwnData::new(AllocationKind::Array);
        array.define_data("length".into(), Some(Fact::Primitive(Value::Number(1.0))));
        array.define_data("0".into(), Some(Fact::Primitive(Value::Number(7.0))));
        heap.allocate(0, array, &budget)?;
        let mut ordinary = OwnData::new(AllocationKind::Ordinary);
        ordinary.define_data("length".into(), Some(Fact::Primitive(Value::Number(0.0))));
        heap.allocate(1, ordinary, &budget)?;
        let invalid = Fact::Primitive(Value::Number(-1.0));
        assert!(matches!(
            heap.plan_write(
                &Rc::from([0]),
                "length",
                Some(&invalid),
                Some(false),
                &budget
            )?,
            Access::Throw
        ));
        assert!(matches!(
            heap.plan_write(&Rc::from([0]), "length", None, Some(false), &budget)?,
            Access::Opaque
        ));
        let mixed = Rc::from([0, 1]);
        let Access::NormalOrThrow(WritePlan {
            data: Some(normal),
            setters,
        }) = heap.plan_write(&mixed, "length", Some(&invalid), Some(false), &budget)?
        else {
            unreachable!()
        };
        assert!(setters.is_empty());
        assert_eq!(&*normal.locations, &[1]);
        assert!(!normal.may_skip);
        assert!(heap.apply_write(&normal, "length", Some(&invalid), &budget)?);
        assert!(matches!(
            heap.read(&Rc::from([0]), "length", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(1.0))))
        ));
        assert!(matches!(
            heap.read(&Rc::from([0]), "0", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));
        assert!(matches!(
            heap.read(&Rc::from([1]), "length", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(-1.0))))
        ));
        Ok(())
    }

    const ROOT: InstanceId = 0;
    fn cell(index: usize) -> CellId {
        CellId::symbol(ROOT, SymbolId::new(index))
    }

    fn descriptor_shape(property: &Property) -> (u8, Option<String>) {
        match property {
            Property::Absent => (0, None),
            Property::Data(value) => (
                1,
                value
                    .fact()
                    .and_then(Fact::primitive)
                    .and_then(Value::render),
            ),
            Property::MaybeData(value) => (
                2,
                value
                    .fact()
                    .and_then(Fact::primitive)
                    .and_then(Value::render),
            ),
            Property::Accessor(_)
            | Property::PresentOpaque(_)
            | Property::Opaque
            | Property::Restricted => (3, None),
        }
    }

    #[test]
    fn return_joins_keep_disjoint_births_but_never_resurrect_invalidated_data()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("return-heap-join");
        let mut data = OwnData::new(AllocationKind::Ordinary);
        data.define_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        let mut heap = Environment::new();
        heap.allocate(0, data.clone(), &budget)?;
        heap.enter_activation(1);
        let mut left = heap.clone();
        let mut right = heap.clone();
        left.allocate(1, data.clone(), &budget)?;
        right.allocate(2, data.clone(), &budget)?;
        left.join_returns(&right, &budget)?;
        assert!(matches!(
            left.read(&Rc::from([0, 1, 2]), "x", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));

        // Both sides can contain allocation 3; one side loses its data
        // after an effect. A third return from the original state must
        // not revive that descriptor through the first two returns.
        left.allocate(3, data.clone(), &budget)?;
        let third = left.clone();
        let mut invalidated = left.clone();
        invalidated.clear();
        left.join_returns(&invalidated, &budget)?;
        left.join_returns(&third, &budget)?;
        assert!(matches!(
            left.read(&Rc::from([3]), "x", &budget)?,
            Access::Opaque
        ));

        // A nested activation shares the parent birth history and a
        // normal structured branch join must preserve invalidated births.
        let mut nested = heap.clone();
        nested.enter_activation(4);
        nested.allocate(4, data.clone(), &budget)?;
        nested.leave_activation(&heap);
        let original = nested.clone();
        let mut cleared = nested.clone();
        cleared.clear();
        let mut sibling = heap;
        sibling.allocate(5, data, &budget)?;
        cleared.join(&sibling, 4, &budget)?;
        cleared.join_returns(&original, &budget)?;
        assert!(matches!(
            cleared.read(&Rc::from([4]), "x", &budget)?,
            Access::Opaque
        ));
        assert!(matches!(
            cleared.read(&Rc::from([5]), "x", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));
        Ok(())
    }

    #[test]
    fn activation_exit_projection_distinguishes_unreachable_from_unknown()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("activation-exit-projection");
        let mut data = OwnData::new(AllocationKind::Ordinary);
        data.define_data("x".into(), Some(Fact::Primitive(Value::Number(0.0))));
        let mut base = Environment::new();
        base.enter_activation(1);
        let local = base.allocate(1, data.clone(), &budget)?;
        let mut left = base.clone();
        let mut right = base;
        data.define_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        let alternative = left.allocate(2, data, &budget)?;
        assert!(right.write_normal(
            &Rc::from([1]),
            "x",
            Some(&Fact::Primitive(Value::Number(7.0))),
            &budget
        )?);

        let mut projected = left.clone();
        projected.join_activation_exits(&right, Some(&alternative), Some(&local), 1, &budget)?;
        assert!(matches!(
            projected.read(&Rc::from([1, 2]), "x", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));

        // A caller-held cell keeps the otherwise local object observable.
        left.insert(cell(0), local.clone(), &budget)?;
        right.insert(cell(0), local.clone(), &budget)?;
        let mut escaped = left.clone();
        escaped.join_activation_exits(&right, Some(&alternative), Some(&local), 1, &budget)?;
        assert_partial_normal(
            escaped.read(&Rc::from([1]), "x", &budget)?,
            ResultFacts::of_type(ResultTypes::NUMBER),
        );

        // A known reference may outlive its invalidated descriptor.
        // Projection must mark it even when no data entry remains.
        left.clear();
        left.join_activation_exits(&right, Some(&local), Some(&local), 1, &budget)?;
        assert!(matches!(
            left.read(&Rc::from([1]), "x", &budget)?,
            Access::Opaque
        ));
        Ok(())
    }

    #[test]
    fn instance_joins_preserve_births_and_copy_on_write_isolation() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("instance-cell-join");
        let first = CellId::symbol(1, SymbolId::new(0));
        let second = CellId::symbol(2, SymbolId::new(0));
        let third = CellId::symbol(3, SymbolId::new(0));
        let mut base = Environment::new();
        base.enter_activation(1);
        base.record_birth(1, &budget)?;
        base.insert(first, Fact::Primitive(Value::Number(7.0)), &budget)?;
        let mut left = base.clone();
        let mut right = base.clone();
        left.copy_instance(1, 2, &budget)?;
        left.insert(second, Fact::Primitive(Value::Number(9.0)), &budget)?;
        right.copy_instance(1, 3, &budget)?;
        assert!(matches!(
            left.read_binding(first, &budget)?,
            Some(Fact::Primitive(Value::Number(7.0)))
        ));
        left.join_returns(&right, &budget)?;
        assert!(matches!(
            left.read_binding(second, &budget)?,
            Some(Fact::Primitive(Value::Number(9.0)))
        ));
        assert!(matches!(
            left.read_binding(third, &budget)?,
            Some(Fact::Primitive(Value::Number(7.0)))
        ));
        let original = left.clone();
        let mut invalidated = left.clone();
        invalidated.clear();
        left.join_returns(&invalidated, &budget)?;
        left.join_returns(&original, &budget)?;
        for cell in [first, second, third] {
            assert!(left.read_binding(cell, &budget)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn binding_reads_charge_primitive_copies_but_not_shared_location_contents()
    -> Result<(), BudgetExceeded> {
        let unlimited = WorkBudget::unlimited("binding-setup");
        let mut heap = Environment::new();
        let symbol = cell(0);
        heap.insert(
            symbol,
            Fact::Primitive(Value::String("x".repeat(8192).into())),
            &unlimited,
        )?;
        let bounded = WorkBudget::new("binding-read", work_budget::BudgetLimits::work(32));
        assert!(heap.read_binding(symbol, &bounded).is_err());
        let locations = Rc::from((0..1024).collect::<Vec<_>>());
        heap.insert(symbol, Fact::Objects(Rc::clone(&locations)), &unlimited)?;
        let bounded = WorkBudget::new("binding-read", work_budget::BudgetLimits::work(32));
        let Some(Fact::Objects(read)) = heap.read_binding(symbol, &bounded)? else {
            unreachable!()
        };
        assert!(Rc::ptr_eq(&read, &locations));
        Ok(())
    }

    #[test]
    fn lookup_accumulates_many_object_values_in_one_set() -> Result<(), BudgetExceeded> {
        let unlimited = WorkBudget::unlimited("lookup-setup");
        let mut heap = Environment::new();
        let mut receivers = Vec::new();
        let count = 1024;
        for index in 0..count {
            let target = heap.allocate(
                index * 2,
                OwnData::new(AllocationKind::Ordinary),
                &unlimited,
            )?;
            let mut receiver = OwnData::new(AllocationKind::Ordinary);
            receiver.define_data("x".into(), Some(target));
            heap.allocate(index * 2 + 1, receiver, &unlimited)?;
            receivers.push(index * 2 + 1);
        }
        let receivers = Rc::from(receivers);
        // A sequential union would traverse more than 500,000 IDs.
        let bounded = WorkBudget::new("lookup-many-values", work_budget::BudgetLimits::work(32768));
        let Access::Normal(Some(Fact::Objects(result))) = heap.read(&receivers, "x", &bounded)?
        else {
            unreachable!()
        };
        assert_eq!(result.len(), count);
        assert!(result.iter().copied().eq((0..count).map(|index| index * 2)));
        let mut values = LookupValues::default();
        let fact = Fact::Objects(Rc::clone(&result));
        values.add(Some(&fact), &unlimited)?;
        values.add(Some(&fact), &unlimited)?;
        let Some(Fact::Objects(shared)) = values.finish(&unlimited)? else {
            unreachable!()
        };
        assert!(Rc::ptr_eq(&shared, &result));
        Ok(())
    }

    #[test]
    fn descriptor_proof_does_not_materialize_unused_inherited_values() -> Result<(), BudgetExceeded>
    {
        let unlimited = WorkBudget::unlimited("lookup-setup");
        let mut heap = Environment::new();
        for id in 0..2 {
            let mut data = OwnData::new(AllocationKind::Ordinary);
            data.define_data(
                "x".into(),
                Some(Fact::Primitive(Value::String("a".repeat(8192).into()))),
            );
            let parent = heap.allocate(id * 2, data, &unlimited)?;
            let mut child = OwnData::new(AllocationKind::Ordinary);
            child.set_literal_prototype(Some(parent));
            heap.allocate(id * 2 + 1, child, &unlimited)?;
        }
        let locations = Rc::from([1, 3]);
        let bounded = WorkBudget::new(
            "write-with-large-inherited-value",
            work_budget::BudgetLimits::work(128),
        );
        assert!(heap.write_normal(
            &locations,
            "x",
            Some(&Fact::Primitive(Value::Number(9.0))),
            &bounded
        )?);
        assert_partial_normal(
            heap.read(&locations, "x", &unlimited)?,
            ResultFacts::with_truthiness(ResultTypes::STRING.union(ResultTypes::NUMBER), true),
        );
        // An opaque path must still reject a write, even when earlier
        // paths have already established unknown ordinary data.
        let mut opaque = OwnData::new(AllocationKind::Ordinary);
        opaque.define_accessor("x".into());
        heap.allocate(4, opaque, &unlimited)?;
        assert!(!heap.write_normal(&Rc::from([1, 3, 4]), "x", None, &unlimited)?);
        let bounded = WorkBudget::new("read-large-value", work_budget::BudgetLimits::work(128));
        assert!(heap.read(&Rc::from([0]), "x", &bounded).is_err());
        Ok(())
    }

    #[test]
    fn indexed_ranges_join_overlay_and_truncate_at_boundaries() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("indexed-range-partitions");
        let value = |n| Property::maybe_data(Some(Fact::Primitive(Value::Number(n))));
        let mut left = IndexedProperties::tail(3, value(7.0));
        left.truncate(9, Strength::Strong, &budget)?;
        let mut right = IndexedProperties::tail(6, value(9.0));
        right.truncate(12, Strength::Strong, &budget)?;
        let joined = left.combine(&right, Property::join, &budget)?;
        let overlay = left.combine(&right, |old, new| new.copied_over(old), &budget)?;
        for index in [0, 2, 3, 5, 6, 8, 9, 11, 12, u32::MAX - 1] {
            for (summary, operation) in [
                (
                    &joined,
                    Property::join as fn(&Property, &Property) -> Property,
                ),
                (&overlay, |old, new| new.copied_over(old)),
            ] {
                assert!(
                    summary
                        .get(index)
                        .same_descriptor(&operation(left.get(index), right.get(index)), &budget)?
                );
            }
        }
        let mut weak = joined.clone();
        weak.truncate(7, Strength::Weak, &budget)?;
        let mut strong = joined.clone();
        strong.truncate(7, Strength::Strong, &budget)?;
        for index in [0, 3, 6, 7, 11, 12] {
            assert!(
                weak.get(index)
                    .same_descriptor(&joined.get(index).join(strong.get(index)), &budget)?
            );
        }
        let full = IndexedProperties::tail(0, Property::maybe_data(None));
        let tiny_budget = WorkBudget::new("max-index-range", work_budget::BudgetLimits::work(32));
        assert_eq!(
            full.combine(&full, Property::join, &tiny_budget)?
                .ranges
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn indexed_ranges_preserve_sparse_overrides_and_key_domains() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("index-key-domains");
        let mut left = Properties {
            indexed: IndexedProperties::tail(2, Property::maybe_data(None)),
            ..Properties::default()
        };
        let mut right = Properties::default();
        right.insert(
            "1".into(),
            Property::data(Some(Fact::Primitive(Value::Number(7.0)))),
        );
        right.insert(
            "2".into(),
            Property::data(Some(Fact::Primitive(Value::Number(9.0)))),
        );
        left.copy_from(&right, &budget)?;
        assert!(matches!(left.get("0"), Property::Absent));
        assert!(matches!(left.get("1"), Property::Data(_)));
        assert!(matches!(left.get("2"), Property::Data(_)));
        assert!(matches!(left.get("3"), Property::MaybeData(_)));
        assert!(matches!(left.get("4294967294"), Property::MaybeData(_)));
        for key in ["4294967295", "01", "-1", "x", "length"] {
            assert!(matches!(left.get(key), Property::Absent));
        }
        left.define_unknown(
            &Property::data(Some(Fact::Primitive(Value::Number(7.0)))),
            &budget,
        )?;
        assert!(matches!(left.get("0"), Property::MaybeData(_)));
        assert!(matches!(left.get("x"), Property::MaybeData(_)));
        assert!(matches!(left.unlisted, Property::MaybeData(_)));
        Ok(())
    }

    #[test]
    fn finite_index_ranges_can_be_fully_shadowed_without_expansion() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("finite-index-overrides");
        let mut properties = Properties {
            indexed: IndexedProperties::tail(3, Property::maybe_data(None)),
            ..Properties::default()
        };
        properties.indexed.truncate(6, Strength::Strong, &budget)?;
        properties.insert("3".into(), Property::Absent);
        properties.insert("4".into(), Property::hidden_data(None));
        properties.insert("05".into(), Property::Absent);
        assert!(properties.has_unlisted_enumerable_keys(&budget)?);
        properties.insert("5".into(), Property::data(None));
        assert!(!properties.has_unlisted_enumerable_keys(&budget)?);
        Ok(())
    }

    #[test]
    fn local_weak_mutations_match_full_object_join() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("weak-update-oracle");
        for kind in [AllocationKind::Ordinary, AllocationKind::Array] {
            for unknown_tail in [false, true] {
                let mut original = OwnData::new(kind);
                for key in ["0", "1", "3", "x"] {
                    original.define_data(key.into(), Some(Fact::Primitive(Value::Number(7.0))));
                }
                original.define_data("length".into(), Some(Fact::Primitive(Value::Number(4.0))));
                original.define_accessor("getter".into());
                if unknown_tail {
                    original.unknown_array_tail(0);
                }
                for (key, value) in [
                    ("0", Some(Fact::Primitive(Value::Number(8.0)))),
                    ("3", None),
                    ("9", Some(Fact::Primitive(Value::Number(8.0)))),
                    ("length", Some(Fact::Primitive(Value::Number(1.0)))),
                    ("x", None),
                    ("new", None),
                ] {
                    let mut changed = original.clone();
                    changed.write(key.into(), value.clone(), Strength::Strong, &budget)?;
                    let mut expected = original.clone();
                    expected.join(&changed, &budget)?;
                    let mut actual = original.clone();
                    actual.write(key.into(), value, Strength::Weak, &budget)?;
                    for key in [
                        "0", "1", "3", "9", "length", "x", "new", "getter", "unlisted",
                    ] {
                        assert_eq!(
                            descriptor_shape(actual.property(key)),
                            descriptor_shape(expected.property(key)),
                            "{key}"
                        );
                    }
                }
                for key in ["0", "3", "x", "getter", "new"] {
                    let mut changed = original.clone();
                    changed.delete_own(key.into(), Strength::Strong, &budget)?;
                    let mut expected = original.clone();
                    expected.join(&changed, &budget)?;
                    let mut actual = original.clone();
                    actual.delete_own(key.into(), Strength::Weak, &budget)?;
                    for key in ["0", "1", "3", "length", "x", "new", "getter", "unlisted"] {
                        assert_eq!(
                            descriptor_shape(actual.property(key)),
                            descriptor_shape(expected.property(key)),
                            "{key}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn budget_accounts_for_prototype_edges_and_weak_descriptor_updates()
    -> Result<(), BudgetExceeded> {
        let unlimited = WorkBudget::unlimited("heap-setup");
        let mut heap = Environment::new();
        let mut base = OwnData::new(AllocationKind::Ordinary);
        base.define_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        let mut prior = heap.allocate(0, base, &unlimited)?;
        for id in 1..128 {
            let mut next = OwnData::new(AllocationKind::Ordinary);
            next.set_literal_prototype(Some(prior));
            prior = heap.allocate(id, next, &unlimited)?;
        }
        let Fact::Objects(locations) = prior else {
            unreachable!()
        };
        let bounded = WorkBudget::new("prototype", work_budget::BudgetLimits::work(32));
        assert!(heap.read(&locations, "x", &bounded).is_err());
        assert!(matches!(
            heap.read(&locations, "x", &unlimited)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));

        let mut data = OwnData::new(AllocationKind::Ordinary);
        for index in 0..128 {
            data.define_data(
                format!("key{index}").into(),
                Some(Fact::Primitive(Value::Number(7.0))),
            );
        }
        heap.allocate(128, data.clone(), &unlimited)?;
        heap.allocate(129, data, &unlimited)?;
        let locations = Rc::from([128, 129]);
        let shared = heap.clone();
        let bounded = WorkBudget::new("weak-write-copy", work_budget::BudgetLimits::work(32));
        assert!(
            heap.write_normal(
                &locations,
                "key0",
                Some(&Fact::Primitive(Value::Number(9.0))),
                &bounded
            )
            .is_err()
        );
        assert!(matches!(
            heap.read(&locations, "key0", &unlimited)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));
        drop(shared);
        let bounded = WorkBudget::new("weak-write-local", work_budget::BudgetLimits::work(128));
        assert!(heap.write_normal(
            &locations,
            "key0",
            Some(&Fact::Primitive(Value::Number(9.0))),
            &bounded
        )?);
        assert_partial_normal(
            heap.read(&locations, "key0", &unlimited)?,
            ResultFacts::with_truthiness(ResultTypes::NUMBER, true),
        );
        Ok(())
    }

    #[test]
    fn budget_charges_changed_maps_without_charging_identical_forks() -> Result<(), BudgetExceeded>
    {
        let unlimited = WorkBudget::unlimited("heap-setup");
        let mut heap = Environment::new();
        let mut data = OwnData::new(AllocationKind::Ordinary);
        data.define_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        for id in 0..128 {
            let fact = heap.allocate(id, data.clone(), &unlimited)?;
            heap.insert(cell(id), fact, &unlimited)?;
        }
        let mut fork = heap.clone();
        let bounded = WorkBudget::new("unchanged-join", work_budget::BudgetLimits::work(0));
        heap.join(&fork, 128, &bounded)?;
        let bounded = WorkBudget::new("map-detach", work_budget::BudgetLimits::work(16));
        assert!(
            fork.insert(cell(0), Fact::Primitive(Value::Null), &bounded)
                .is_err()
        );
        fork.insert(cell(0), Fact::Primitive(Value::Null), &unlimited)?;
        let bounded = WorkBudget::new("changed-join", work_budget::BudgetLimits::work(16));
        assert!(heap.join(&fork, 128, &bounded).is_err());
        assert!(matches!(heap.get(cell(0)), Some(Fact::Objects(_))));
        heap.join(&fork, 128, &unlimited)?;
        assert!(heap.get(cell(0)).is_none());
        Ok(())
    }

    #[test]
    fn location_join_is_ordered_unique_and_preserves_exact_identity() -> Result<(), BudgetExceeded>
    {
        let budget = WorkBudget::unlimited("heap-join");
        let left = Fact::Objects(Rc::from([0, 2, 4, 6]));
        let right = Fact::Objects(Rc::from([1, 2, 3, 6, 7]));
        let Some(Fact::Objects(joined)) = left.join(&right, &budget)? else {
            unreachable!()
        };
        assert_eq!(joined.as_ref(), &[0, 1, 2, 3, 4, 6, 7]);
        assert_eq!(left.strict_equal(&right, &budget)?, None);
        assert_eq!(
            left.strict_equal(&Fact::Objects(Rc::from([1, 3])), &budget)?,
            Some(false)
        );
        let same = left.join(&left, &budget)?;
        let (Fact::Objects(original), Some(Fact::Objects(same))) = (left, same) else {
            unreachable!()
        };
        assert!(Rc::ptr_eq(&original, &same));
        Ok(())
    }

    #[test]
    fn fork_shares_unchanged_maps_and_isolates_the_first_mutation() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("heap-fork");
        let symbol = cell(0);
        let mut heap = Environment::new();
        let mut data = OwnData::new(AllocationKind::Ordinary);
        data.define_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        let object = heap.allocate(0, data, &budget)?;
        let Fact::Objects(locations) = &object else {
            unreachable!()
        };
        heap.insert(symbol, object.clone(), &budget)?;

        let unchanged = heap.clone();
        assert!(heap.bindings.shares(&unchanged.bindings));
        assert!(Rc::ptr_eq(&heap.allocations, &unchanged.allocations));
        heap.join(&unchanged, 1, &budget)?;
        assert!(heap.bindings.shares(&unchanged.bindings));
        assert!(Rc::ptr_eq(&heap.allocations, &unchanged.allocations));

        let mut changed = heap.clone();
        assert!(changed.write_normal(
            locations,
            "x",
            Some(&Fact::Primitive(Value::Number(9.0))),
            &budget
        )?);
        assert!(heap.bindings.shares(&changed.bindings));
        assert!(!Rc::ptr_eq(&heap.allocations, &changed.allocations));
        assert!(matches!(
            heap.read(locations, "x", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));
        heap.join(&changed, 1, &budget)?;
        assert_partial_normal(
            heap.read(locations, "x", &budget)?,
            ResultFacts::with_truthiness(ResultTypes::NUMBER, true),
        );

        let mut invalidated = heap.clone();
        invalidated.clear();
        assert_eq!(invalidated.bindings.len(), 0);
        assert!(invalidated.allocations.is_empty());
        assert!(heap.get(symbol).is_some());
        assert!(heap.allocations.contains_key(&0));
        heap.join(&invalidated, 1, &budget)?;
        assert!(heap.get(symbol).is_none());
        assert!(heap.allocations.is_empty());
        Ok(())
    }

    #[test]
    fn loop_progress_ignores_only_unreachable_new_identities() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("loop-progress");
        let mut checkpoint = Environment::new();
        checkpoint.insert(cell(0), Fact::Primitive(Value::Number(7.0)), &budget)?;
        let mut caller_data = OwnData::new(AllocationKind::Ordinary);
        caller_data.define_data("x".into(), Some(Fact::Primitive(Value::Undefined)));
        let caller_object = checkpoint.allocate(1, caller_data, &budget)?;
        let mut next = checkpoint.clone();
        let retired = CellId::symbol(2, SymbolId::new(1));
        next.insert(retired, Fact::Primitive(Value::Number(9.0)), &budget)?;
        let local = next.allocate(3, OwnData::new(AllocationKind::Ordinary), &budget)?;
        assert!(checkpoint.same_live_loop_state(&next, &[ROOT], 2, &budget)?);

        // A pre-loop allocation may be held by the suspended caller even
        // without a lexical alias in this activation.
        let Fact::Objects(locations) = caller_object else {
            unreachable!();
        };
        assert!(next.write_normal(&locations, "x", Some(&local), &budget)?);
        assert!(!checkpoint.same_live_loop_state(&next, &[ROOT], 2, &budget)?);

        // Changes to a root or a reachable allocation are real progress.
        let mut next = checkpoint.clone();
        next.insert(cell(0), Fact::Primitive(Value::Number(8.0)), &budget)?;
        assert!(!checkpoint.same_live_loop_state(&next, &[ROOT], 2, &budget)?);
        let mut next = checkpoint.clone();
        let local = next.allocate(3, OwnData::new(AllocationKind::Ordinary), &budget)?;
        next.insert(cell(1), local, &budget)?;
        assert!(!checkpoint.same_live_loop_state(&next, &[ROOT], 2, &budget)?);
        Ok(())
    }

    #[test]
    fn collection_bounds_churn_and_preserves_reachable_cycles() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("heap-collection");
        let mut heap = Environment::new();
        let mut parent = OwnData::new(AllocationKind::Ordinary);
        parent.define_data("next".into(), None);
        let root = heap.allocate(0, parent, &budget)?;
        let child = heap.allocate(1, OwnData::new(AllocationKind::Ordinary), &budget)?;
        let Fact::Objects(root_locations) = &root else {
            unreachable!()
        };
        assert!(heap.write_normal(root_locations, "next", Some(&child), &budget)?);
        let mut child_data = OwnData::new(AllocationKind::Ordinary);
        child_data.set_literal_prototype(Some(root.clone()));
        Rc::make_mut(&mut heap.allocations).insert(1, Rc::new(child_data));
        heap.insert(cell(0), root, &budget)?;
        let mut uncollected = heap.clone();
        let mut peak = 0usize;
        let (mut collected_entries, mut original_entries) = (0usize, 0usize);
        for id in 2..4096 {
            heap.allocate(id, OwnData::new(AllocationKind::Ordinary), &budget)?;
            uncollected.allocate(id, OwnData::new(AllocationKind::Ordinary), &budget)?;
            heap.collect_if_needed(std::iter::once(ROOT), &budget)?;
            peak = peak.max(heap.allocations.len());
            // Both maps would be copied at an unknown conditional branch.
            collected_entries += heap.allocations.len();
            original_entries += uncollected.allocations.len();
        }
        assert!(peak < MIN_COLLECTION_SIZE);
        assert!(collected_entries < original_entries / 32);
        eprintln!(
            "peak retained allocations: {peak} vs {}; cumulative fork entries: {collected_entries} vs {original_entries}",
            uncollected.allocations.len()
        );
        heap.collect(std::iter::once(ROOT), &budget)?;
        assert_eq!(heap.allocations.len(), 2);
        heap.remove(cell(0), &budget)?;
        heap.collect(std::iter::once(ROOT), &budget)?;
        assert!(heap.allocations.is_empty());
        Ok(())
    }

    #[test]
    fn retiring_entire_scope_releases_large_allocation_graph() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("heap-collection");
        let mut heap = Environment::new();
        let symbols = (0..256).map(cell).collect::<Vec<_>>();
        for (id, &symbol) in symbols.iter().enumerate() {
            let object = heap.allocate(id, OwnData::new(AllocationKind::Ordinary), &budget)?;
            heap.insert(symbol, object, &budget)?;
            heap.collect_if_needed(std::iter::once(ROOT), &budget)?;
        }
        assert_eq!(heap.allocations.len(), symbols.len());
        heap.collect_after_scope_exit(ROOT, std::iter::empty(), &budget)?;
        assert!(heap.allocations.is_empty());
        assert_eq!(heap.collection_threshold, MIN_COLLECTION_SIZE);
        Ok(())
    }

    #[test]
    fn collection_distinguishes_unreachable_branch_data_from_invalidation()
    -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("heap-collection");
        let symbol = cell(0);
        let mut heap = Environment::new();
        let mut data = OwnData::new(AllocationKind::Ordinary);
        data.define_data("x".into(), Some(Fact::Primitive(Value::Number(7.0))));
        let root = heap.allocate(0, data.clone(), &budget)?;
        heap.insert(symbol, root.clone(), &budget)?;
        let mut other = heap.clone();
        let first_new = 1;
        heap.protect_before(first_new);
        other.protect_before(first_new);
        let replacement = heap.allocate(first_new, data, &budget)?;
        heap.insert(symbol, replacement, &budget)?;
        heap.collect(std::iter::once(ROOT), &budget)?;
        assert!(heap.allocations.contains_key(&0));
        heap.protect_before(0);
        other.protect_before(0);
        heap.join(&other, first_new, &budget)?;
        let Some(Fact::Objects(locations)) = heap.get(symbol) else {
            unreachable!()
        };
        assert!(matches!(
            heap.read(locations, "x", &budget)?,
            Access::Normal(Some(Fact::Primitive(Value::Number(7.0))))
        ));
        let mut invalidated = other.clone();
        invalidated.clear();
        invalidated.insert(symbol, root, &budget)?;
        other.join(&invalidated, first_new, &budget)?;
        assert!(!other.allocations.contains_key(&0));
        Ok(())
    }
}
