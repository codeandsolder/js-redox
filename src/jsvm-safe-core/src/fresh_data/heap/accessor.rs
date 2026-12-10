//! Accessor endpoint and ordinary descriptor alternatives.
//!
//! The descriptor domain preserves executable local getters/setters when a
//! control-flow join can also leave a writable data property or no own key.
//! The data-only hot path retains its existing compact property variants.
use super::{DataDescriptor, Enumerable, Fact, Property, charge, charge_value_pair, same_value};
use work_budget::{BudgetExceeded, WorkBudget};

/// Local callable identities and optional absence are independent. Unknown
/// is reserved for endpoints whose callable effects cannot be modeled.
#[derive(Clone)]
pub(super) enum AccessorEndpoint {
    Unknown,
    Known { callee: Option<Fact>, missing: bool },
}

impl AccessorEndpoint {
    pub(super) const fn missing() -> Self {
        Self::Known {
            callee: None,
            missing: true,
        }
    }

    pub(super) fn defined(value: Option<Fact>) -> Self {
        match value {
            Some(callee @ Fact::Objects(_)) => Self::Known {
                callee: Some(callee),
                missing: false,
            },
            _ => Self::Unknown,
        }
    }

    const fn callee(&self) -> Option<&Fact> {
        match self {
            Self::Known { callee, .. } => callee.as_ref(),
            Self::Unknown => None,
        }
    }

    pub(super) fn weight(&self) -> usize {
        self.callee().map_or(1, Fact::clone_weight)
    }

    fn join(&self, other: &Self) -> Self {
        let (
            Self::Known {
                callee: left,
                missing: left_missing,
            },
            Self::Known {
                callee: right,
                missing: right_missing,
            },
        ) = (self, other)
        else {
            return Self::Unknown;
        };
        let callee = match (left, right) {
            (Some(left), Some(right)) => {
                let Some(joined) = left.join_proven(right) else {
                    return Self::Unknown;
                };
                Some(joined)
            }
            (Some(value), None) | (None, Some(value)) => Some(value.clone()),
            (None, None) => None,
        };
        Self::Known {
            callee,
            missing: *left_missing || *right_missing,
        }
    }

    fn same(&self, other: &Self, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        match (self, other) {
            (Self::Unknown, Self::Unknown) => Ok(true),
            (
                Self::Known {
                    callee: left,
                    missing: left_missing,
                },
                Self::Known {
                    callee: right,
                    missing: right_missing,
                },
            ) => {
                Ok(left_missing == right_missing
                    && same_value(left.as_ref(), right.as_ref(), budget)?)
            }
            _ => Ok(false),
        }
    }
}

/// A definite literal accessor has two independently defined endpoints.
#[derive(Clone)]
pub(super) struct AccessorDescriptor {
    pub(super) get: AccessorEndpoint,
    pub(super) set: AccessorEndpoint,
}

impl AccessorDescriptor {
    fn join(&self, other: &Self) -> Self {
        Self {
            get: self.get.join(&other.get),
            set: self.set.join(&other.set),
        }
    }

    fn same(&self, other: &Self, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        Ok(self.get.same(&other.get, budget)? && self.set.same(&other.set, budget)?)
    }

    pub(super) fn facts(&self) -> impl Iterator<Item = &Fact> {
        self.get.callee().into_iter().chain(self.set.callee())
    }

    pub(super) fn charge_pair(
        &self,
        other: &Self,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        charge_value_pair(self.get.callee(), other.get.callee(), budget)?;
        charge_value_pair(self.set.callee(), other.set.callee(), budget)
    }

    pub(super) fn weight(&self) -> usize {
        self.get.weight().saturating_add(self.set.weight())
    }
}

/// At least one reaching path has an ordinary accessor. Other paths may
/// have a plain writable data descriptor or no own descriptor at all.
/// Mapped argument cells cannot be conflated with ordinary data storage.
#[derive(Clone)]
pub(super) struct AccessorProperty {
    pub(super) endpoints: AccessorDescriptor,
    pub(super) data: Option<DataDescriptor>,
    pub(super) absent: bool,
}

impl AccessorProperty {
    pub(super) const fn exact(endpoints: AccessorDescriptor) -> Self {
        Self {
            endpoints,
            data: None,
            absent: false,
        }
    }

    pub(super) fn weight(&self) -> usize {
        self.endpoints.weight().saturating_add(
            self.data
                .as_ref()
                .and_then(DataDescriptor::fact)
                .map_or(1, Fact::clone_weight),
        )
    }

    pub(super) fn same(&self, other: &Self, budget: &WorkBudget) -> Result<bool, BudgetExceeded> {
        if self.absent != other.absent || !self.endpoints.same(&other.endpoints, budget)? {
            return Ok(false);
        }
        match (&self.data, &other.data) {
            (None, None) => Ok(true),
            (Some(left), Some(right)) => left.same(right, budget),
            _ => Ok(false),
        }
    }

    /// A later literal accessor definition preserves the other endpoint
    /// only on paths that already had an accessor.
    pub(super) fn other_endpoint(
        &self,
        getter: bool,
        budget: &WorkBudget,
    ) -> Result<AccessorEndpoint, BudgetExceeded> {
        let endpoint = if getter {
            &self.endpoints.set
        } else {
            &self.endpoints.get
        };
        charge(budget, endpoint.weight())?;
        Ok(if self.absent || self.data.is_some() {
            endpoint.join(&AccessorEndpoint::missing())
        } else {
            endpoint.clone()
        })
    }

    pub(super) fn enumerability(&self) -> Enumerable {
        self.data.as_ref().map_or(Enumerable::Yes, |data| {
            data.enumerable.join(Enumerable::Yes)
        })
    }

    /// The data-only assignment branch cannot select an own accessor.
    pub(super) fn assigned_enumerability(&self) -> Enumerable {
        self.data.as_ref().map_or(Enumerable::Yes, |data| {
            if self.absent {
                data.enumerable.join(Enumerable::Yes)
            } else {
                data.enumerable
            }
        })
    }

    pub(super) fn join(&self, other: &Property) -> Property {
        let (endpoints, data, absent) = match other {
            Property::Absent => (None, None, true),
            Property::Data(data) => (None, Some(data), false),
            Property::MaybeData(data) => (None, Some(data), true),
            Property::Accessor(other) => {
                (Some(&other.endpoints), other.data.as_ref(), other.absent)
            }
            Property::PresentOpaque(enumerable) if !self.absent => {
                return Property::PresentOpaque(self.enumerability().join(*enumerable));
            }
            _ => return Property::Opaque,
        };
        let absent = self.absent || absent;
        // A mapped cell that might no longer be the selected descriptor
        // requires a separate cell-store alternative, not a value snapshot.
        let data = match (&self.data, data) {
            (_, Some(data)) if data.cell().is_some() => {
                return if absent {
                    Property::Opaque
                } else {
                    Property::PresentOpaque(self.enumerability().join(data.enumerable))
                };
            }
            (Some(left), Some(right)) => {
                let Some(joined) = left.join(right) else {
                    return Property::Opaque;
                };
                Some(joined)
            }
            (Some(data), None) | (None, Some(data)) => Some(data.clone()),
            (None, None) => None,
        };
        Property::Accessor(Box::new(Self {
            endpoints: endpoints.map_or_else(
                || self.endpoints.clone(),
                |other| self.endpoints.join(other),
            ),
            data,
            absent,
        }))
    }
}
