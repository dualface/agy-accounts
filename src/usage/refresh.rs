use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::CachedRecord;

type PollResult = Arc<OnceLock<Result<CachedRecord, String>>>;

pub(crate) enum RefreshProgress {
    Waiting {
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
    outstanding: HashMap<u32, PollResult>,
    pending: Vec<u32>,
    in_flight: Option<u32>,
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
        self.wait_until(deadline, || {
            targets.iter().all(|(_, target)| target.get().is_some())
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
        let (targets, deadline) = self.enqueue(wake, accounts, per_account_timeout);
        let total = targets.len();
        for (index, (account, target)) in targets.into_iter().enumerate() {
            progress(RefreshProgress::Waiting {
                account,
                index: index + 1,
                total,
            })?;
            self.wait_until(deadline, || target.get().is_some())?;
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
    ) -> (Vec<(u32, PollResult)>, Instant) {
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

    fn wait_until(&self, deadline: Instant, ready: impl Fn() -> bool) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        while !ready() {
            let now = Instant::now();
            if now >= deadline {
                bail!("usage refresh timed out before all requested accounts finished refreshing");
            }
            let (g, _) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
        Ok(())
    }

    fn completed_record(account: u32, target: &PollResult) -> Result<CachedRecord> {
        target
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
        st.in_flight = Some(acc);
        Some(acc)
    }

    pub fn begin_background(&self, account: u32) {
        let mut st = self.state.lock().unwrap();
        st.pending.retain(|&a| a != account);
        st.in_flight = Some(account);
    }

    pub fn finish(&self, account: u32, recorded: Result<CachedRecord>) {
        let mut st = self.state.lock().unwrap();
        if st.in_flight == Some(account) {
            st.in_flight = None;
        }
        if let Some(result) = st.outstanding.remove(&account) {
            result
                .set(recorded.map_err(|e| format!("{e:#}")))
                .expect("poll completed twice");
        }
        self.cv.notify_all();
    }

    pub fn has_pending(&self) -> bool {
        !self.state.lock().unwrap().pending.is_empty()
    }
}
