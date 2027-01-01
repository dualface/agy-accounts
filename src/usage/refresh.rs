use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::CachedRecord;

#[derive(Default)]
struct Poll {
    start_order: OnceLock<u64>,
    result: OnceLock<Result<CachedRecord, String>>,
}

pub(crate) enum RefreshProgress {
    Started {
        account: u32,
        index: usize,
        total: usize,
    },
    Finished(Result<CachedRecord>),
}

#[derive(Default)]
struct RefreshState {
    // Each waiter holds the result of the exact poll it joined, even if
    // another round finishes before the waiter wakes up.
    outstanding: HashMap<u32, Arc<Poll>>,
    pending: Vec<u32>,
    in_flight: Option<u32>,
    next_start_order: u64,
}

impl RefreshState {
    fn start(&mut self, account: u32) {
        let _ = self
            .outstanding
            .entry(account)
            .or_default()
            .start_order
            .set(self.next_start_order);
        self.next_start_order += 1;
        self.in_flight = Some(account);
    }
}

/// Single-flight coordinator between `poll_loop` and on-demand refresh callers.
pub struct RefreshCoordinator {
    state: Mutex<RefreshState>,
    cv: Condvar,
}

impl RefreshCoordinator {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RefreshState::default()),
            cv: Condvar::new(),
        }
    }

    /// Enqueue missing/stale accounts for urgent refresh (deduplicating against
    /// pending and in-flight polls) and wait with a bounded budget scaled to
    /// the serial poll slots ahead of and including the requested accounts.
    pub fn request_and_wait(
        &self,
        wake: impl Fn(),
        accounts: &[u32],
        per_account_timeout: Duration,
    ) -> Result<Vec<CachedRecord>> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let (targets, deadline) = self.enqueue(wake, accounts, per_account_timeout);
        self.wait_for(deadline, || {
            targets
                .iter()
                .all(|(_, target)| target.result.get().is_some())
                .then_some(())
        })?;
        targets
            .into_iter()
            .map(|(account, target)| Self::completed_record(account, &target))
            .collect()
    }

    pub(crate) fn request_with_progress(
        &self,
        wake: impl Fn(),
        accounts: &[u32],
        per_account_timeout: Duration,
        mut progress: impl FnMut(RefreshProgress) -> Result<()>,
    ) -> Result<()> {
        if accounts.is_empty() {
            return Ok(());
        }
        let (mut targets, deadline) = self.enqueue(wake, accounts, per_account_timeout);
        let total = targets.len();
        for index in 1..=total {
            // A poll joined by this request may already be running or queued
            // ahead of an account with a lower number.
            let next = self.wait_for(deadline, || {
                targets
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, target))| target.start_order.get().map(|order| (order, i)))
                    .min()
                    .map(|(_, i)| i)
            })?;
            let (account, target) = targets.swap_remove(next);
            progress(RefreshProgress::Started {
                account,
                index,
                total,
            })?;
            self.wait_for(deadline, || target.result.get())?;
            // Progress writes to the client socket outside the coordinator lock.
            progress(RefreshProgress::Finished(Self::completed_record(
                account, &target,
            )))?;
        }
        Ok(())
    }

    fn enqueue(
        &self,
        wake: impl Fn(),
        accounts: &[u32],
        per_account_timeout: Duration,
    ) -> (Vec<(u32, Arc<Poll>)>, Instant) {
        let (targets, slots) = {
            let mut st = self.state.lock().unwrap();
            let mut seen = HashSet::new();
            let mut targets = Vec::new();
            for &acc in accounts {
                if !seen.insert(acc) {
                    continue;
                }
                let target = st.outstanding.entry(acc).or_default().clone();
                if st.in_flight != Some(acc) && !st.pending.contains(&acc) {
                    st.pending.push(acc);
                }
                targets.push((acc, target));
            }
            let max_pending_pos = targets
                .iter()
                .filter_map(|(acc, _)| st.pending.iter().position(|p| p == acc).map(|i| i + 1))
                .max()
                .unwrap_or(0);
            let in_flight_slot = usize::from(st.in_flight.is_some());
            let slots = (in_flight_slot + max_pending_pos).clamp(1, 32) as u32;
            (targets, slots)
        };
        wake();
        let deadline = Instant::now() + per_account_timeout.saturating_mul(slots);
        (targets, deadline)
    }

    fn wait_for<T>(&self, deadline: Instant, ready: impl Fn() -> Option<T>) -> Result<T> {
        let mut guard = self.state.lock().unwrap();
        loop {
            if let Some(value) = ready() {
                return Ok(value);
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("usage refresh timed out before all requested accounts finished refreshing");
            }
            let (g, _) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
    }

    fn completed_record(account: u32, target: &Poll) -> Result<CachedRecord> {
        target
            .result
            .get()
            .expect("completed poll")
            .clone()
            .map_err(|e| anyhow::anyhow!("cannot record refreshed usage for agy-{account}: {e}"))
    }

    pub fn pop_pending(&self) -> Option<u32> {
        let mut st = self.state.lock().unwrap();
        if st.pending.is_empty() {
            return None;
        }
        let acc = st.pending.remove(0);
        st.start(acc);
        self.cv.notify_all();
        Some(acc)
    }

    pub fn begin_background(&self, account: u32) {
        let mut st = self.state.lock().unwrap();
        st.pending.retain(|&a| a != account);
        st.start(account);
        self.cv.notify_all();
    }

    pub fn finish(&self, account: u32, recorded: Result<CachedRecord>) {
        let mut st = self.state.lock().unwrap();
        if st.in_flight == Some(account) {
            st.in_flight = None;
        }
        if let Some(poll) = st.outstanding.remove(&account) {
            poll.result
                .set(recorded.map_err(|e| format!("{e:#}")))
                .expect("poll completed twice");
        }
        self.cv.notify_all();
    }

    /// Release an in-flight background retry that was preempted by a GAP
    /// deadline without publishing a result. Returns `true` when an on-demand
    /// caller already joined this poll; the shared `Poll` entry stays in
    /// `outstanding` (not yet queued in `pending`) so the caller's turn can be
    /// re-queued via `requeue_deferred` immediately after the next account runs.
    pub(crate) fn defer_background(&self, account: u32) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.in_flight == Some(account) {
            st.in_flight = None;
        }
        let has_waiters = st
            .outstanding
            .get(&account)
            .is_some_and(|poll| Arc::strong_count(poll) > 1);
        if !has_waiters {
            st.outstanding.remove(&account);
        }
        self.cv.notify_all();
        has_waiters
    }

    /// Re-enqueue a deferred poll that still has waiting callers at the front
    /// of `pending` so it executes next with a full budget.
    pub(crate) fn requeue_deferred(&self, account: u32) {
        let mut st = self.state.lock().unwrap();
        if st.outstanding.contains_key(&account)
            && st.in_flight != Some(account)
            && !st.pending.contains(&account)
        {
            st.pending.insert(0, account);
            self.cv.notify_all();
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.state.lock().unwrap().pending.is_empty()
    }
}
