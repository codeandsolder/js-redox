//! Cooperative, hierarchical work budgets for analysis of untrusted inputs.
//!
//! A [`WorkBudget`] is cheap to clone and safe to share across threads. Child
//! budgets inherit every ancestor constraint while adding their own tighter
//! deadline and/or deterministic work allowance. Algorithms should checkpoint
//! at natural progress boundaries and charge deterministic work where a useful
//! unit exists.

use std::{
    error::Error,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

mod command;
pub use command::{CommandRunError, run_command};

const ACTIVE: u8 = 0;
const DEADLINE_EXCEEDED: u8 = 1;
const WORK_EXCEEDED: u8 = 2;
const CANCELLED: u8 = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BudgetLimits {
    pub wall_time: Option<Duration>,
    pub work: Option<u64>,
}

impl BudgetLimits {
    #[must_use = "Use the constructed value when explicitly selecting unlimited work"]
    pub const fn unlimited() -> Self {
        Self {
            wall_time: None,
            work: None,
        }
    }

    #[must_use = "Use the returned limits to impose the wall-time bound"]
    pub const fn wall_time(wall_time: Duration) -> Self {
        Self {
            wall_time: Some(wall_time),
            work: None,
        }
    }

    #[must_use = "Use the returned limits to impose the work bound"]
    pub const fn work(work: u64) -> Self {
        Self {
            wall_time: None,
            work: Some(work),
        }
    }

    #[must_use = "Use the returned limits; the previous value is consumed"]
    pub const fn with_wall_time(mut self, wall_time: Duration) -> Self {
        self.wall_time = Some(wall_time);
        self
    }

    #[must_use = "Use the returned limits; the previous value is consumed"]
    pub const fn with_work(mut self, work: u64) -> Self {
        self.work = Some(work);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetExceededKind {
    Deadline,
    Work,
    Cancelled,
}

impl fmt::Display for BudgetExceededKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deadline => formatter.write_str("deadline exceeded"),
            Self::Work => formatter.write_str("work allowance exhausted"),
            Self::Cancelled => formatter.write_str("cancelled"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BudgetExceeded {
    scope: Arc<str>,
    kind: BudgetExceededKind,
    elapsed: Duration,
    work_limit: Option<u64>,
    work_consumed: Option<u64>,
    inherited: bool,
}

impl BudgetExceeded {
    #[must_use = "Use the returned scope name to identify the exhausted budget"]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    #[must_use = "Use the returned failure kind to distinguish exhaustion causes"]
    pub const fn kind(&self) -> BudgetExceededKind {
        self.kind
    }

    #[must_use = "Use the returned elapsed duration for exhaustion accounting"]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    #[must_use = "Use the returned work limit when assessing exhaustion"]
    pub const fn work_limit(&self) -> Option<u64> {
        self.work_limit
    }

    #[must_use = "Use the returned consumption count for budget accounting"]
    pub const fn work_consumed(&self) -> Option<u64> {
        self.work_consumed
    }

    /// Whether the exhausted constraint belongs to an ancestor of the budget
    /// that observed it, rather than the observing operation's local scope.
    #[must_use = "Check whether exhaustion originates from an ancestor budget"]
    pub const fn is_inherited(&self) -> bool {
        self.inherited
    }

    /// Whether the exhausted constraint belongs to the budget scope that
    /// observed it rather than one of its ancestors.
    #[must_use = "Check whether exhaustion originates from the current budget"]
    pub const fn is_local(&self) -> bool {
        !self.inherited
    }

    const fn with_inherited(mut self, inherited: bool) -> Self {
        self.inherited = inherited;
        self
    }
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "work budget {} in {:?} after {:?}",
            self.kind, self.scope, self.elapsed
        )?;
        if let (Some(consumed), Some(limit)) = (self.work_consumed, self.work_limit) {
            write!(formatter, " ({consumed}/{limit} work units consumed)")?;
        }
        Ok(())
    }
}

impl Error for BudgetExceeded {}

#[derive(Debug)]
struct BudgetState {
    scope: Arc<str>,
    started: Instant,
    deadline: Option<Instant>,
    work_limit: Option<u64>,
    remaining_work: AtomicU64,
    status: AtomicU8,
}

impl BudgetState {
    fn new(scope: Arc<str>, limits: BudgetLimits) -> Self {
        let started = Instant::now();
        // An unrepresentably distant deadline is effectively unbounded. Treating
        // `Instant` overflow as `started` would turn a huge allowance into an
        // immediate timeout.
        let deadline = limits
            .wall_time
            .and_then(|duration| started.checked_add(duration));
        Self {
            scope,
            started,
            deadline,
            work_limit: limits.work,
            remaining_work: AtomicU64::new(limits.work.unwrap_or(0)),
            status: AtomicU8::new(ACTIVE),
        }
    }

    fn exceeded(&self, kind: BudgetExceededKind, now: Instant) -> BudgetExceeded {
        let work_consumed = self.work_limit.map(|limit| {
            let remaining = self.remaining_work.load(Ordering::Relaxed).min(limit);
            limit - remaining
        });
        BudgetExceeded {
            scope: Arc::clone(&self.scope),
            kind,
            elapsed: now.saturating_duration_since(self.started),
            work_limit: self.work_limit,
            work_consumed,
            inherited: false,
        }
    }

    fn status_error(&self, now: Instant) -> Option<BudgetExceeded> {
        let kind = match self.status.load(Ordering::Acquire) {
            ACTIVE => return None,
            DEADLINE_EXCEEDED => BudgetExceededKind::Deadline,
            WORK_EXCEEDED => BudgetExceededKind::Work,
            _ => BudgetExceededKind::Cancelled,
        };
        Some(self.exceeded(kind, now))
    }

    fn checkpoint(&self, now: Instant) -> Result<(), BudgetExceeded> {
        if let Some(error) = self.status_error(now) {
            return Err(error);
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            let _ = self.status.compare_exchange(
                ACTIVE,
                DEADLINE_EXCEEDED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            if let Some(error) = self.status_error(now) {
                return Err(error);
            }
            return Err(self.exceeded(BudgetExceededKind::Deadline, now));
        }
        Ok(())
    }

    fn ensure_work_available(&self, units: u64, now: Instant) -> Result<(), BudgetExceeded> {
        self.checkpoint(now)?;
        if units == 0 || self.work_limit.is_none() {
            return Ok(());
        }
        if self.remaining_work.load(Ordering::Acquire) < units {
            let _ = self.status.compare_exchange(
                ACTIVE,
                WORK_EXCEEDED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            if let Some(error) = self.status_error(now) {
                return Err(error);
            }
            return Err(self.exceeded(BudgetExceededKind::Work, now));
        }
        Ok(())
    }

    fn charge_work(&self, units: u64) {
        if units == 0 || self.work_limit.is_none() {
            return;
        }
        let previous = self.remaining_work.fetch_sub(units, Ordering::AcqRel);
        debug_assert!(previous >= units);
    }
}

/// Maximum approximate work between cooperative checks in an explicitly
/// amortized, work-unbounded analysis. Large operations check immediately.
const CHARGE_POLL_QUANTUM: u64 = 64;

/// A hierarchical cooperative budget.
///
/// Each child stores its own constraint plus the inherited ancestor constraints.
/// A checkpoint or work charge must satisfy every constraint in the chain.
#[derive(Debug, Clone)]
pub struct WorkBudget {
    states: Arc<[Arc<BudgetState>]>,
    charge_lock: Arc<Mutex<()>>,
    has_work_limit: bool,
    charge_progress: Option<Arc<AtomicU64>>,
}

impl WorkBudget {
    #[must_use = "Use the newly constructed budget or poller to account for subsequent work"]
    pub fn new(scope: impl Into<Arc<str>>, limits: BudgetLimits) -> Self {
        Self {
            states: Arc::from([Arc::new(BudgetState::new(scope.into(), limits))]),
            charge_lock: Arc::new(Mutex::new(())),
            has_work_limit: limits.work.is_some(),
            charge_progress: None,
        }
    }

    #[must_use = "Use the constructed value when explicitly selecting unlimited work"]
    pub fn unlimited(scope: impl Into<Arc<str>>) -> Self {
        Self::new(scope, BudgetLimits::unlimited())
    }

    #[must_use = "Use the returned child budget to enforce inherited and local limits"]
    pub fn child(&self, scope: impl Into<Arc<str>>, limits: BudgetLimits) -> Self {
        let mut states = self.states.to_vec();
        states.push(Arc::new(BudgetState::new(scope.into(), limits)));
        Self {
            states: Arc::from(states),
            charge_lock: Arc::clone(&self.charge_lock),
            has_work_limit: self.has_work_limit || limits.work.is_some(),
            charge_progress: None,
        }
    }

    /// Create a cooperative charge view for a bounded analysis phase.
    ///
    /// The view shares the same constraints and cancellation state. When no
    /// deterministic allowance is present, small charges collectively check
    /// the clock every 64 work units; zero-unit charges count as one polling
    /// tick. Large charges check immediately. Cancellation and previously
    /// observed exhaustion remain visible on every charge. Clones share
    /// polling progress; child budgets start with exact checks. Deterministic work accounting
    /// is never amortized. Explicit checkpoints always check immediately.
    ///
    /// The caller must checkpoint before publishing the phase's results.
    ///
    /// # Errors
    /// Returns an existing cancellation or exhaustion before entering the phase.
    pub fn amortized_charges(&self) -> Result<Self, BudgetExceeded> {
        self.checkpoint()?;
        let mut view = self.clone();
        if !self.has_work_limit && view.charge_progress.is_none() {
            view.charge_progress = Some(Arc::new(AtomicU64::new(0)));
        }
        Ok(view)
    }

    /// Check cancellation/deadline constraints without charging deterministic work.
    ///
    /// # Errors
    ///
    /// Returns `BudgetExceeded` if this scope or any ancestor is cancelled
    /// or exceeds its deadline/work limit.
    pub fn checkpoint(&self) -> Result<(), BudgetExceeded> {
        let now = Instant::now();
        for (index, state) in self.states.iter().enumerate() {
            if let Err(error) = state.checkpoint(now) {
                return Err(error.with_inherited(index + 1 < self.states.len()));
            }
        }
        Ok(())
    }

    /// Mark progress without charging deterministic work.
    ///
    /// Normally equivalent to a checkpoint. An explicitly amortized view
    /// counts this as one polling tick while retaining immediate cancellation.
    ///
    /// # Errors
    /// Returns an observed cancellation or exhausted budget.
    pub fn poll(&self) -> Result<(), BudgetExceeded> {
        self.poll_charge(1)
    }

    fn poll_charge(&self, units: u64) -> Result<(), BudgetExceeded> {
        if let Some(progress) = &self.charge_progress {
            let ticks = units.clamp(1, CHARGE_POLL_QUANTUM);
            let previous = progress.fetch_add(ticks, Ordering::Relaxed);
            // The power-of-two quantum also divides the wrapping
            // atomic counter's range, so rollover preserves the bound.
            if (previous & (CHARGE_POLL_QUANTUM - 1)) + ticks < CHARGE_POLL_QUANTUM
                && self
                    .states
                    .iter()
                    .all(|state| state.status.load(Ordering::Acquire) == ACTIVE)
            {
                return Ok(());
            }
        }
        self.checkpoint()
    }

    /// Charge deterministic work against every bounded scope in the hierarchy.
    ///
    /// The charge is transactional across parent/child scopes: if any scope is
    /// already exhausted, no ancestor or sibling-visible allowance is consumed.
    ///
    /// # Errors
    ///
    /// Returns `BudgetExceeded` when any scope has insufficient work allowance
    /// or is cancelled/deadline-exceeded; no work is charged on failure.
    pub fn consume(&self, units: u64) -> Result<(), BudgetExceeded> {
        // With no deterministic allowance, a charge is just a checkpoint.
        // No shared counter can change, so the transactional debit lock
        // is unnecessary. Cancellation remains visible via atomic status.
        if !self.has_work_limit {
            return self.poll_charge(units);
        }
        let _guard = self
            .charge_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        for (index, state) in self.states.iter().enumerate() {
            if let Err(error) = state.ensure_work_available(units, now) {
                return Err(error.with_inherited(index + 1 < self.states.len()));
            }
        }
        for state in self.states.iter() {
            state.charge_work(units);
        }
        Ok(())
    }

    /// Cooperatively cancel the current (innermost) scope.
    pub fn cancel(&self) {
        let _guard = self
            .charge_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = self.states.last() {
            let _ = state.status.compare_exchange(
                ACTIVE,
                CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    #[must_use = "Check this result to stop work when the budget is exhausted"]
    pub fn is_exhausted(&self) -> bool {
        self.checkpoint().is_err()
    }

    #[must_use = "Use the returned scope depth for budget diagnostics"]
    pub fn depth(&self) -> usize {
        self.states.len()
    }

    #[must_use = "Check whether any inherited or local work limit applies"]
    pub const fn has_work_limit(&self) -> bool {
        self.has_work_limit
    }

    /// Return the tightest deterministic work allowance still available in this
    /// scope hierarchy. `None` means every scope is work-unbounded.
    #[must_use = "Use the remaining work estimate to bound further analysis"]
    pub fn remaining_work(&self) -> Option<u64> {
        self.states
            .iter()
            .filter_map(|state| {
                state
                    .work_limit
                    .map(|_| state.remaining_work.load(Ordering::Acquire))
            })
            .min()
    }
}

/// Adapts a [`WorkBudget`] to callback/visitor APIs that cannot return errors.
///
/// The first budget error is latched. With deterministic work limits, every
/// unit is charged exactly. Without work limits, deadline/cancellation checks
/// are amortized to one per `poll_interval` units.
#[derive(Debug, Clone)]
pub struct BudgetPoller {
    budget: WorkBudget,
    poll_interval: u64,
    pending: u64,
    error: Option<BudgetExceeded>,
    exact_work: bool,
}

impl BudgetPoller {
    #[must_use = "Use the newly constructed budget or poller to account for subsequent work"]
    pub fn new(budget: &WorkBudget, poll_interval: u64) -> Self {
        Self {
            budget: budget.clone(),
            poll_interval: poll_interval.max(1),
            pending: 0,
            error: None,
            exact_work: budget.has_work_limit(),
        }
    }

    /// Record progress. Returns `false` after the budget is exhausted so a
    /// callback can prune the remaining subtree immediately.
    pub fn poll(&mut self, units: u64) -> bool {
        if self.error.is_some() {
            return false;
        }
        if self.exact_work {
            if let Err(error) = self.budget.consume(units) {
                self.error = Some(error);
                return false;
            }
            return true;
        }

        self.pending = self.pending.saturating_add(units);
        if self.pending < self.poll_interval {
            return true;
        }
        self.pending = 0;
        if let Err(error) = self.budget.checkpoint() {
            self.error = Some(error);
            return false;
        }
        true
    }

    /// Finish the polling interval and check the underlying budget.
    ///
    /// # Errors
    ///
    /// Returns on an earlier budget failure or when the final checkpoint
    /// detects a cancelled or exhausted budget.
    pub fn finish(&mut self) -> Result<(), BudgetExceeded> {
        if self.error.is_none() {
            self.pending = 0;
            self.error = self.budget.checkpoint().err();
        }
        self.error.clone().map_or(Ok(()), Err)
    }
}

/// Find a budget-exhaustion error anywhere in a standard error source chain.
#[must_use = "Inspect the returned budget failure before treating the error as unrelated"]
pub fn find_budget_exceeded<'a>(
    mut error: &'a (dyn Error + 'static),
) -> Option<&'a BudgetExceeded> {
    loop {
        if let Some(exceeded) = error.downcast_ref::<BudgetExceeded>() {
            return Some(exceeded);
        }
        error = error.source()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::process::Command;

    #[test]
    fn deterministic_work_limit_is_shared_by_clones() {
        let budget = WorkBudget::new("scan", BudgetLimits::work(5));
        let other = budget.clone();
        assert!(budget.consume(2).is_ok());
        assert!(other.consume(3).is_ok());
        assert!(matches!(
            budget.consume(1),
            Err(ref error)
                if error.kind() == BudgetExceededKind::Work
                    && error.scope() == "scan"
                    && error.work_limit() == Some(5)
                    && error.work_consumed() == Some(5)
        ));
    }

    #[test]
    fn child_enforces_both_parent_and_local_limits() {
        let root = WorkBudget::new("project", BudgetLimits::work(10));
        let child = root.child("unit", BudgetLimits::work(3));
        assert_eq!(child.depth(), 2);
        assert!(child.consume(3).is_ok());
        assert!(matches!(
            child.consume(1),
            Err(ref error)
                if error.scope() == "unit"
                    && error.kind() == BudgetExceededKind::Work
                    && error.is_local()
        ));

        let sibling = root.child("sibling", BudgetLimits::work(10));
        // The rejected child charge must not consume parent allowance.
        assert!(sibling.consume(7).is_ok());
        assert!(matches!(
            sibling.consume(1),
            Err(ref error) if error.scope() == "project" && error.is_inherited()
        ));
    }

    #[test]
    fn unmetered_charges_check_inherited_cancellation_and_deadlines() {
        let root = WorkBudget::unlimited("root");
        let child = root.child("child", BudgetLimits::wall_time(Duration::from_secs(60)));
        assert!(!child.has_work_limit());
        assert!(child.consume(u64::MAX).is_ok());
        let metered = child.child("metered", BudgetLimits::work(2));
        let leaf = metered.child("leaf", BudgetLimits::unlimited());
        assert!(leaf.has_work_limit());
        assert!(leaf.consume(2).is_ok());
        assert!(
            matches!(leaf.consume(1), Err(ref error) if error.kind() == BudgetExceededKind::Work && error.scope() == "metered" && error.is_inherited())
        );
        assert!(child.consume(1).is_ok());
        root.cancel();
        assert!(
            matches!(child.consume(0), Err(ref error) if error.kind() == BudgetExceededKind::Cancelled && error.scope() == "root" && error.is_inherited())
        );
        let deadline = WorkBudget::new("deadline", BudgetLimits::wall_time(Duration::ZERO));
        assert!(
            matches!(deadline.consume(1), Err(ref error) if error.kind() == BudgetExceededKind::Deadline)
        );
    }

    #[test]
    fn amortized_charges_preserve_cancellation_and_explicit_boundaries()
    -> Result<(), BudgetExceeded> {
        let root = WorkBudget::unlimited("project");
        let child = root.child("phase", BudgetLimits::wall_time(Duration::from_secs(60)));
        let view = child.amortized_charges()?;
        let clone = view.clone();
        view.consume(31)?;
        clone.consume(32)?;
        root.cancel();
        assert!(matches!(clone.consume(0), Err(ref error)
            if error.kind() == BudgetExceededKind::Cancelled && error.is_inherited()));
        assert!(matches!(view.poll(), Err(ref error)
            if error.kind() == BudgetExceededKind::Cancelled && error.is_inherited()));
        assert!(clone.checkpoint().is_err());
        assert!(clone.amortized_charges().is_err());
        assert!(
            clone
                .child("exact-child", BudgetLimits::unlimited())
                .consume(0)
                .is_err()
        );
        assert!(view.consume(u64::MAX).is_err());
        assert!(child.consume(0).is_err());
        Ok(())
    }

    #[test]
    fn amortized_phase_detects_expiration_at_publication_and_during_progress()
    -> Result<(), BudgetExceeded> {
        let limits = BudgetLimits::wall_time(Duration::from_secs(1));
        let phase = WorkBudget::new("loop", limits).amortized_charges()?;
        let clone = phase.clone();
        let publication = WorkBudget::new("publication", limits).amortized_charges()?;
        phase.consume(31)?;
        publication.poll()?;
        std::thread::sleep(Duration::from_secs(1));

        // A completed phase must check its deadline even when it did
        // too little work to trigger a periodic clock sample.
        assert!(matches!(publication.checkpoint(), Err(ref error)
            if error.kind() == BudgetExceededKind::Deadline));

        // Continued progress cannot postpone expiry beyond one quantum,
        // even when separate handles alternate charges.
        let error = (0..CHARGE_POLL_QUANTUM).find_map(|index| {
            let handle = if index % 2 == 0 { &phase } else { &clone };
            handle.consume(1).err()
        });
        assert!(matches!(error, Some(ref error)
            if error.kind() == BudgetExceededKind::Deadline));
        assert!(phase.poll().is_err());
        assert!(clone.consume(1).is_err());
        Ok(())
    }

    #[test]
    fn expired_budget_cannot_enter_an_amortized_phase() {
        let root = WorkBudget::new("root", BudgetLimits::wall_time(Duration::ZERO));
        let phase = root.child("phase", BudgetLimits::unlimited());
        assert!(matches!(phase.amortized_charges(), Err(ref error)
            if error.kind() == BudgetExceededKind::Deadline && error.is_inherited()));
    }

    #[test]
    fn amortized_view_retains_transactional_deterministic_limits() -> Result<(), BudgetExceeded> {
        let root = WorkBudget::new("root", BudgetLimits::work(5));
        let phase = root
            .child("phase", BudgetLimits::work(2))
            .amortized_charges()?;
        phase.consume(2)?;
        phase.poll()?;
        assert!(matches!(phase.consume(1), Err(ref error)
            if error.kind() == BudgetExceededKind::Work && error.is_local()));
        assert_eq!(root.remaining_work(), Some(3));
        root.consume(3)?;
        Ok(())
    }

    #[test]
    fn remaining_work_uses_tightest_hierarchical_allowance() {
        let root = WorkBudget::new("root", BudgetLimits::work(10));
        let child = root.child("child", BudgetLimits::work(4));
        assert_eq!(child.remaining_work(), Some(4));
        assert!(child.consume(3).is_ok());
        assert_eq!(child.remaining_work(), Some(1));
        assert_eq!(root.remaining_work(), Some(7));
        assert_eq!(WorkBudget::unlimited("unlimited").remaining_work(), None);
    }

    #[test]
    fn zero_deadline_fails_immediately_and_stays_failed() {
        let budget = WorkBudget::new("parse", BudgetLimits::wall_time(Duration::ZERO));
        assert!(matches!(
            budget.checkpoint(),
            Err(ref error)
                if error.kind() == BudgetExceededKind::Deadline && error.scope() == "parse"
        ));
        assert!(matches!(
            budget.checkpoint(),
            Err(ref error) if error.kind() == BudgetExceededKind::Deadline
        ));
    }

    #[test]
    fn explicit_cancellation_is_visible_to_all_clones() {
        let budget = WorkBudget::unlimited("analysis");
        let other = budget.clone();
        budget.cancel();
        assert!(matches!(
            other.checkpoint(),
            Err(ref error) if error.kind() == BudgetExceededKind::Cancelled
        ));
    }

    #[test]
    fn poller_charges_work_exactly_when_work_is_bounded() {
        let budget = WorkBudget::new("visitor", BudgetLimits::work(2));
        let mut poller = BudgetPoller::new(&budget, 256);
        assert!(poller.poll(1));
        assert!(poller.poll(1));
        assert!(!poller.poll(1));
        assert!(matches!(
            poller.finish(),
            Err(ref error) if error.kind() == BudgetExceededKind::Work
        ));
    }

    #[test]
    fn poller_latches_cancellation_for_non_result_visitors() {
        let budget = WorkBudget::unlimited("visitor");
        let mut poller = BudgetPoller::new(&budget, 2);
        assert!(poller.poll(1));
        budget.cancel();
        assert!(!poller.poll(1));
        assert!(!poller.poll(1));
        assert!(matches!(
            poller.finish(),
            Err(ref error) if error.kind() == BudgetExceededKind::Cancelled
        ));
    }

    #[test]
    fn finish_latches_failure_before_next_poll_interval() {
        let budget = WorkBudget::unlimited("visitor");
        let mut poller = BudgetPoller::new(&budget, 256);
        assert!(poller.poll(1));
        budget.cancel();
        let failure = poller.finish().err();
        assert!(matches!(
            failure.as_ref(),
            Some(error) if error.kind() == BudgetExceededKind::Cancelled
        ));
        assert!(!poller.poll(1));
        assert_eq!(
            poller.finish().err().map(|error| error.elapsed()),
            failure.map(|error| error.elapsed())
        );
    }

    #[cfg(unix)]
    #[test]
    fn budgeted_command_captures_output() -> Result<(), CommandRunError> {
        let budget = WorkBudget::new("child", BudgetLimits::wall_time(Duration::from_secs(1)));
        let mut command = Command::new("sh");
        command.args(["-c", "printf stdout; printf stderr >&2"]);
        let output = run_command(&mut command, &budget)?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"stdout");
        assert_eq!(output.stderr, b"stderr");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn budgeted_command_drains_both_busy_pipes() -> Result<(), CommandRunError> {
        let budget = WorkBudget::new("child", BudgetLimits::wall_time(Duration::from_secs(5)));
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "head -c 262144 /dev/zero & head -c 262144 /dev/zero >&2 & wait",
        ]);
        let output = run_command(&mut command, &budget)?;
        assert!(output.status.success());
        assert_eq!(output.stdout, vec![0; 262_144]);
        assert_eq!(output.stderr, vec![0; 262_144]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn successful_child_does_not_wait_for_escaped_descendant_pipes() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let ready = directory.path().join("ready");
        let mut command = Command::new("sh");
        // The marker is created only after the descendant changes session and
        // writes its output. It retains both descriptors until its short sleep
        // finishes; the direct child exits without waiting for it.
        command.args([
            "-c",
            "setsid sh -c 'printf escaped; printf stderr >&2; : > \"$1\"; sleep 3' sh \"$1\" & while [ ! -e \"$1\" ]; do sleep 0.01; done; printf parent",
            "sh",
        ]).arg(&ready);
        let budget = WorkBudget::new("child", BudgetLimits::wall_time(Duration::from_secs(1)));
        let output = run_command(&mut command, &budget)?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"escapedparent");
        assert_eq!(output.stderr, b"stderr");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn budgeted_command_kills_child_after_deadline() {
        let budget = WorkBudget::new("child", BudgetLimits::wall_time(Duration::from_millis(20)));
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5"]);
        assert!(matches!(
            run_command(&mut command, &budget),
            Err(CommandRunError::Budget(ref error))
                if error.kind() == BudgetExceededKind::Deadline
        ));
    }
    #[cfg(unix)]
    #[test]
    fn budgeted_command_kills_descendant_process_group() {
        let budget = WorkBudget::new(
            "child-tree",
            BudgetLimits::wall_time(Duration::from_millis(20)),
        );
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5 & wait"]);
        let started = Instant::now();
        assert!(matches!(
            run_command(&mut command, &budget),
            Err(CommandRunError::Budget(ref error))
                if error.kind() == BudgetExceededKind::Deadline
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
