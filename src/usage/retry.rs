//! Network-error classification and backoff scheduling for usage polling.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use jiff::Timestamp;

use crate::daemon::Daemon;
use crate::log;

use super::{Group, NO_ACCOUNTS_RECHECK, Next};

pub(crate) const POLL_TIMEOUT: Duration = Duration::from_secs(90);
pub(crate) const GAP: Duration = Duration::from_secs(30);
const MIN_RETRY_BUDGET: Duration = Duration::from_secs(15);
const FINALIZE_MARGIN: Duration = Duration::from_secs(1);
const INLINE_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(4)];
const BACKOFF_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];

/// Timing bounds and backoff schedules for usage polling retries.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RetryPolicy {
    pub(crate) poll_timeout: Duration,
    pub(crate) min_retry_budget: Duration,
    pub(crate) finalize_margin: Duration,
    pub(crate) inline_delays: &'static [Duration],
    pub(crate) backoff_delays: &'static [Duration],
    pub(crate) round_gap: Duration,
}

impl RetryPolicy {
    pub(crate) const DEFAULT: Self = Self {
        poll_timeout: POLL_TIMEOUT,
        min_retry_budget: MIN_RETRY_BUDGET,
        finalize_margin: FINALIZE_MARGIN,
        inline_delays: &INLINE_RETRY_DELAYS,
        backoff_delays: &BACKOFF_RETRY_DELAYS,
        round_gap: GAP,
    };

    /// Minimum remaining gap time required before interleaving a due background
    /// retry during a multi-account round gap.
    pub(crate) fn gap_retry_min_window(&self) -> Duration {
        self.min_retry_budget
            .min(self.round_gap / 3)
            .saturating_add(self.finalize_margin)
    }
}

/// Final classification of one `poll_one` execution for background backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollOutcome {
    Succeeded,
    RetryableNetworkError,
    NonRetryableError,
    /// A GAP-interleaved retry hit the GAP ceiling before its full poll timeout
    /// and was preempted without publishing a failure or consuming a retry slot.
    DeferredByGap { has_waiters: bool },
}

/// Which path initiated a usage poll, used to keep background retry counts
/// accurate when urgent refreshes or regular rounds overlap pending retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollSource {
    RegularRound,
    UrgentRefresh,
    BackgroundRetry,
}

const NON_RETRYABLE_PATTERNS: &[&str] = &[
    "please sign in",
    "not eligible",
    "invalid_grant",
    "unauthorized",
    "forbidden",
    "login changed",
    "start usage poll:",
    "agy-accounts:",
    "agy_bin not found",
    "agy_bin is not executable",
    "agy not found",
    "agy is not executable",
    "usage output is not json",
    "usage output has no groups",
    "group has no buckets",
    "invalid account directory",
    "missing account directory",
];

const RETRYABLE_PATTERNS: &[&str] = &[
    ": eof",
    "unexpected eof",
    "timed out",
    "timeout",
    "context deadline exceeded",
    "deadline exceeded",
    "connection reset",
    "connection refused",
    "connection aborted",
    "broken pipe",
    "closed network connection",
    "no such host",
    "temporary failure in name resolution",
    "server misbehaving",
    "network is unreachable",
    "host is unreachable",
    "no route to host",
    "network is down",
    "tls handshake",
    "remote error: tls",
    "dial tcp",
    "read tcp",
    "write tcp",
    "proxyconnect",
    "http2:",
    "stream error:",
    "goaway",
    "too many requests",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
];

const RETRYABLE_HTTP_STATUS_CODES: &[&str] = &["429", "502", "503", "504"];

fn is_http_status_prefix(word: &str) -> bool {
    if matches!(word, "http" | "status" | "code" | "response" | "returned") {
        return true;
    }
    let Some(ver) = word.strip_prefix("http/") else {
        return false;
    };
    let mut parts = ver.split('.');
    let major_ok = parts
        .next()
        .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let minor_ok = parts
        .next()
        .is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    major_ok && minor_ok && parts.next().is_none()
}

fn contains_http_status_code(lower: &str, code: &str) -> bool {
    if lower == code {
        return true;
    }
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(code) {
        let abs = start + pos;
        let end = abs + code.len();
        let left_char = (abs > 0).then(|| bytes[abs - 1]);
        let left_ok = left_char.is_none_or(|b| !b.is_ascii_digit() && b != b'/' && b != b'-');
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_digit();
        if left_ok && right_ok {
            let prefix = lower[..abs].trim_end_matches(|c: char| {
                c.is_ascii_whitespace() || matches!(c, ':' | '=' | '(' | '[')
            });
            let prev_word = prefix
                .rsplit(|c: char| {
                    c.is_ascii_whitespace() || matches!(c, ':' | '=' | '(' | '[' | ',' | ';')
                })
                .next()
                .unwrap_or("");
            if is_http_status_prefix(prev_word) {
                return true;
            }
        }
        start = abs + 1;
    }
    false
}

/// Whether a usage poll error indicates a transient network or timeout failure
/// that should be retried with backoff instead of waiting for the next round.
pub(crate) fn is_retryable_network_error(msg: &str) -> bool {
    let lower = msg.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if NON_RETRYABLE_PATTERNS
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return false;
    }
    if lower == "eof" || lower.ends_with(" eof") {
        return true;
    }
    if RETRYABLE_PATTERNS.iter().any(|pat| lower.contains(pat)) {
        return true;
    }
    RETRYABLE_HTTP_STATUS_CODES
        .iter()
        .any(|code| contains_http_status_code(&lower, code))
}

pub(crate) fn format_delay(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetryEntry {
    /// Number of dispatched background retries that have already failed.
    failed_retries: usize,
    /// When the next background retry is due, or `None` while a background
    /// retry is running or after all backoff slots are exhausted.
    next_due: Option<Instant>,
    /// True once all `delays.len()` background retries have failed.
    exhausted: bool,
}

/// Per-account in-memory exponential backoff scheduler for `poll_loop`.
pub(crate) struct RetryScheduler {
    delays: &'static [Duration],
    entries: HashMap<u32, RetryEntry>,
}

impl RetryScheduler {
    pub(crate) fn new(delays: &'static [Duration]) -> Self {
        Self {
            delays,
            entries: HashMap::new(),
        }
    }

    pub(crate) fn on_success(&mut self, account: u32) {
        self.entries.remove(&account);
    }

    pub(crate) fn on_non_retryable(&mut self, account: u32) {
        self.entries.remove(&account);
    }

    /// Restore a due background retry that was preempted by a GAP ceiling
    /// without incrementing `failed_retries`, so it runs with a full budget
    /// once the next account proceeds.
    pub(crate) fn on_deferred(&mut self, account: u32, now: Instant) {
        if let Some(entry) = self.entries.get_mut(&account)
            && !entry.exhausted
            && entry.next_due.is_none()
        {
            entry.next_due = Some(now);
        }
    }

    /// Record a retryable network failure for `account`.
    ///
    /// - A `RegularRound` or `UrgentRefresh` failure preserves an already
    ///   pending background retry so unexecuted retries are neither postponed
    ///   nor counted toward exhaustion.
    /// - Only a `BackgroundRetry` failure increments `failed_retries` and
    ///   advances to the next backoff slot (or marks the account exhausted once
    ///   all `delays.len()` background retries have failed).
    /// - An `UrgentRefresh` failure while exhausted resets the backoff cycle.
    pub(crate) fn on_network_failure(
        &mut self,
        account: u32,
        now: Instant,
        source: PollSource,
    ) -> Option<Duration> {
        if self.delays.is_empty() {
            self.entries.insert(
                account,
                RetryEntry {
                    failed_retries: 0,
                    next_due: None,
                    exhausted: true,
                },
            );
            return None;
        }
        let entry = self.entries.entry(account).or_insert(RetryEntry {
            failed_retries: 0,
            next_due: None,
            exhausted: false,
        });
        match source {
            PollSource::RegularRound => {
                if entry.exhausted || entry.next_due.is_some() {
                    return None;
                }
                let delay = *self.delays.get(entry.failed_retries)?;
                entry.next_due = Some(now + delay);
                Some(delay)
            }
            PollSource::UrgentRefresh => {
                if entry.next_due.is_some() {
                    return None;
                }
                if entry.exhausted {
                    entry.failed_retries = 0;
                    entry.exhausted = false;
                }
                let delay = *self.delays.get(entry.failed_retries)?;
                entry.next_due = Some(now + delay);
                Some(delay)
            }
            PollSource::BackgroundRetry => {
                entry.failed_retries += 1;
                if let Some(&delay) = self.delays.get(entry.failed_retries) {
                    entry.next_due = Some(now + delay);
                    Some(delay)
                } else {
                    entry.exhausted = true;
                    entry.next_due = None;
                    None
                }
            }
        }
    }

    /// Whether `account` has exhausted its background retry budget and should
    /// wait for the regular round without compounding inline retries.
    pub(crate) fn is_exhausted(&self, account: u32) -> bool {
        self.entries.get(&account).is_some_and(|e| e.exhausted)
    }

    /// Drop retry state for accounts that are no longer logged in.
    pub(crate) fn retain_accounts(&mut self, active: &[u32]) {
        self.entries.retain(|acc, _| active.contains(acc));
    }

    /// Pop the earliest account whose retry is due at or before `now`.
    /// Ties break by lowest account number.
    pub(crate) fn pop_due(&mut self, now: Instant) -> Option<u32> {
        let (&account, _) = self
            .entries
            .iter()
            .filter_map(|(acc, entry)| {
                entry.next_due.filter(|&due| due <= now).map(|due| (acc, due))
            })
            .min_by_key(|&(&acc, due)| (due, acc))?;
        if let Some(entry) = self.entries.get_mut(&account) {
            entry.next_due = None;
        }
        Some(account)
    }

    /// Earliest pending retry timestamp, if any.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.entries.values().filter_map(|entry| entry.next_due).min()
    }

    /// Remaining time until the earliest pending retry, if any.
    pub(crate) fn time_until_next(&self, now: Instant) -> Option<Duration> {
        self.next_due().map(|due| due.saturating_duration_since(now))
    }
}

/// Execute one usage poll with bounded fast inline backoff retries on transient
/// network errors. Every attempt shares `attempt_deadline` (already leaving
/// `policy.finalize_margin` before `poll_deadline`), and retries stop
/// immediately if `login_unchanged` turns false.
pub(crate) fn run_usage_with_retry<L, F>(
    account: u32,
    allow_inline_retry: bool,
    policy: &RetryPolicy,
    poll_deadline: Instant,
    mut login_unchanged: L,
    mut poll_fn: F,
) -> Result<Vec<Group>>
where
    L: FnMut() -> bool,
    F: FnMut(Instant) -> Result<Vec<Group>>,
{
    let attempt_deadline = poll_deadline
        .checked_sub(policy.finalize_margin)
        .unwrap_or(poll_deadline);
    let mut result = poll_fn(attempt_deadline);
    if !allow_inline_retry || result.is_ok() {
        return result;
    }
    let total_attempts = 1 + policy.inline_delays.len();
    for (idx, &delay) in policy.inline_delays.iter().enumerate() {
        let Err(err) = &result else {
            break;
        };
        let msg = format!("{err:#}");
        if !is_retryable_network_error(&msg) || !login_unchanged() {
            break;
        }
        let Some(remaining) = attempt_deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining < delay.saturating_add(policy.min_retry_budget) {
            break;
        }
        log!(
            "account {account}: usage poll failed (attempt {}/{total_attempts}): {msg}; retrying in {}",
            idx + 1,
            format_delay(delay)
        );
        thread::sleep(delay);
        if !login_unchanged() {
            break;
        }
        let Some(attempt_budget) = attempt_deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if attempt_budget < policy.min_retry_budget {
            break;
        }
        result = poll_fn(attempt_deadline);
    }
    result
}

pub(crate) fn apply_poll_outcome(
    retries: &mut RetryScheduler,
    account: u32,
    outcome: PollOutcome,
    source: PollSource,
) {
    match outcome {
        PollOutcome::Succeeded => retries.on_success(account),
        PollOutcome::NonRetryableError => retries.on_non_retryable(account),
        PollOutcome::DeferredByGap { .. } => retries.on_deferred(account, Instant::now()),
        PollOutcome::RetryableNetworkError => {
            if let Some(delay) = retries.on_network_failure(account, Instant::now(), source) {
                log!(
                    "account {account}: scheduling usage retry in {}",
                    format_delay(delay)
                );
            }
        }
    }
}

#[cfg(test)]
fn test_poller_stopped(d: &Daemon) -> bool {
    d.test_handover_stopped
        .load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(test))]
fn test_poller_stopped(_d: &Daemon) -> bool {
    false
}

pub(crate) fn poll_loop_with_runner<F>(d: Arc<Daemon>, policy: RetryPolicy, runner: F)
where
    F: FnMut(u32, Instant) -> Result<Vec<Group>>,
{
    poll_loop_impl(d, policy, runner, |_| {});
}

#[cfg(all(test, unix))]
pub(crate) fn poll_loop_with_observer<F, O>(
    d: Arc<Daemon>,
    policy: RetryPolicy,
    runner: F,
    on_gap_deadline: O,
) where
    F: FnMut(u32, Instant) -> Result<Vec<Group>>,
    O: FnMut(Instant),
{
    poll_loop_impl(d, policy, runner, on_gap_deadline);
}

fn poll_loop_impl<F, O>(
    d: Arc<Daemon>,
    policy: RetryPolicy,
    mut runner: F,
    mut on_gap_deadline: O,
) where
    F: FnMut(u32, Instant) -> Result<Vec<Group>>,
    O: FnMut(Instant),
{
    let mut retries = RetryScheduler::new(policy.backoff_delays);
    let min_gap_window = policy.gap_retry_min_window();
    loop {
        if test_poller_stopped(&d) {
            return;
        }
        if let Some(urgent) = d.refresh.pop_pending() {
            let outcome = super::poll_one_with_runner(&d, urgent, true, &policy, None, &mut runner);
            apply_poll_outcome(&mut retries, urgent, outcome, PollSource::UrgentRefresh);
            continue;
        }
        d.clear_poll_wake();
        if test_poller_stopped(&d) {
            return;
        }
        if d.refresh.has_pending() {
            continue;
        }
        let accounts = super::accounts(&d.paths);
        retries.retain_accounts(&accounts);
        if accounts.is_empty() {
            d.wait_poll_wake(NO_ACCOUNTS_RECHECK);
            continue;
        }
        if let Some(retry_account) = retries.pop_due(Instant::now()) {
            d.refresh.begin_background(retry_account);
            let outcome =
                super::poll_one_with_runner(&d, retry_account, false, &policy, None, &mut runner);
            apply_poll_outcome(
                &mut retries,
                retry_account,
                outcome,
                PollSource::BackgroundRetry,
            );
            continue;
        }
        let now = Timestamp::now().as_second();
        let last = super::last_round_start(&d.paths, &accounts);
        #[cfg(target_os = "linux")]
        let active = || d.shared.total_instances() > 0 || super::agy_running(&d.paths);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let active = || d.shared.total_instances() > 0;
        if let Next::Wait(secs) = super::next_round(now, last, active) {
            let round_wait = Duration::from_secs(secs as u64);
            let wait = retries
                .time_until_next(Instant::now())
                .map_or(round_wait, |retry_wait| round_wait.min(retry_wait));
            d.wait_poll_wake(wait);
            continue;
        }
        let mut polled_this_round = HashSet::new();
        for (i, &account) in accounts.iter().enumerate() {
            if test_poller_stopped(&d) {
                return;
            }
            while let Some(urgent) = d.refresh.pop_pending() {
                let outcome =
                    super::poll_one_with_runner(&d, urgent, true, &policy, None, &mut runner);
                apply_poll_outcome(&mut retries, urgent, outcome, PollSource::UrgentRefresh);
                polled_this_round.insert(urgent);
            }
            if polled_this_round.contains(&account) {
                continue;
            }
            let mut deferred_urgent = Vec::new();
            if i > 0 {
                let gap_deadline = Instant::now() + policy.round_gap;
                on_gap_deadline(gap_deadline);
                loop {
                    if test_poller_stopped(&d) {
                        return;
                    }
                    while let Some(urgent) = d.refresh.pop_pending() {
                        let outcome = super::poll_one_with_runner(
                            &d,
                            urgent,
                            true,
                            &policy,
                            None,
                            &mut runner,
                        );
                        apply_poll_outcome(
                            &mut retries,
                            urgent,
                            outcome,
                            PollSource::UrgentRefresh,
                        );
                        polled_this_round.insert(urgent);
                    }
                    if polled_this_round.contains(&account) {
                        break;
                    }
                    let now = Instant::now();
                    let remaining_gap = gap_deadline.saturating_duration_since(now);
                    if remaining_gap.is_zero() {
                        break;
                    }
                    if remaining_gap >= min_gap_window
                        && let Some(retry_account) = retries.pop_due(now)
                    {
                        if !super::accounts(&d.paths).contains(&retry_account) {
                            retries.on_non_retryable(retry_account);
                            continue;
                        }
                        d.refresh.begin_background(retry_account);
                        let outcome = super::poll_one_with_runner(
                            &d,
                            retry_account,
                            false,
                            &policy,
                            Some(gap_deadline),
                            &mut runner,
                        );
                        apply_poll_outcome(
                            &mut retries,
                            retry_account,
                            outcome,
                            PollSource::BackgroundRetry,
                        );
                        match outcome {
                            PollOutcome::DeferredByGap { has_waiters } => {
                                if has_waiters {
                                    deferred_urgent.push(retry_account);
                                }
                            }
                            _ => {
                                polled_this_round.insert(retry_account);
                            }
                        }
                        continue;
                    }
                    d.clear_poll_wake();
                    if test_poller_stopped(&d) {
                        return;
                    }
                    if d.refresh.has_pending() {
                        continue;
                    }
                    let remaining_gap = gap_deadline.saturating_duration_since(Instant::now());
                    if remaining_gap.is_zero() {
                        break;
                    }
                    let wait = retries
                        .next_due()
                        .filter(|&due| due + min_gap_window <= gap_deadline)
                        .map(|due| due.saturating_duration_since(Instant::now()))
                        .map_or(remaining_gap, |retry_wait| remaining_gap.min(retry_wait));
                    d.wait_poll_wake(wait);
                }
                if polled_this_round.contains(&account) {
                    for acc in deferred_urgent.drain(..) {
                        d.refresh.requeue_deferred(acc);
                    }
                    continue;
                }
            }
            d.refresh.begin_background(account);
            let allow_inline = !retries.is_exhausted(account);
            let outcome =
                super::poll_one_with_runner(&d, account, allow_inline, &policy, None, &mut runner);
            apply_poll_outcome(&mut retries, account, outcome, PollSource::RegularRound);
            polled_this_round.insert(account);
            for acc in deferred_urgent.drain(..) {
                d.refresh.requeue_deferred(acc);
            }
        }
    }
}
