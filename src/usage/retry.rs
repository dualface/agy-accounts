//! Network-error classification and backoff scheduling for usage polling.

use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::log;

use super::Group;

pub(crate) const POLL_TIMEOUT: Duration = Duration::from_secs(90);
pub(crate) const GAP: Duration = Duration::from_secs(30);
const MIN_RETRY_BUDGET: Duration = Duration::from_secs(15);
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
    pub(crate) inline_delays: &'static [Duration],
    pub(crate) backoff_delays: &'static [Duration],
    pub(crate) round_gap: Duration,
}

impl RetryPolicy {
    pub(crate) const DEFAULT: Self = Self {
        poll_timeout: POLL_TIMEOUT,
        min_retry_budget: MIN_RETRY_BUDGET,
        inline_delays: &INLINE_RETRY_DELAYS,
        backoff_delays: &BACKOFF_RETRY_DELAYS,
        round_gap: GAP,
    };
}

/// Final classification of one `poll_one` execution for background backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollOutcome {
    Succeeded,
    RetryableNetworkError,
    NonRetryableError,
}

const NON_RETRYABLE_PATTERNS: &[&str] = &[
    "please sign in",
    "not eligible",
    "invalid_grant",
    "unauthorized",
    "forbidden",
    "login changed",
    "start usage poll:",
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

fn contains_token_number(lower: &str, code: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(code) {
        let abs = start + pos;
        let end = abs + code.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_digit();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_digit();
        if left_ok && right_ok {
            return true;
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
        .any(|code| contains_token_number(&lower, code))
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
    attempts: usize,
    next_due: Option<Instant>,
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

    /// Record a retryable network failure for `account` and schedule its next
    /// background retry when backoff slots remain. Returns the scheduled delay,
    /// or `None` when retries are exhausted and the account falls back to the
    /// regular polling cadence.
    pub(crate) fn on_network_failure(
        &mut self,
        account: u32,
        now: Instant,
        reset_if_exhausted: bool,
    ) -> Option<Duration> {
        let entry = self.entries.entry(account).or_insert(RetryEntry {
            attempts: 0,
            next_due: None,
            exhausted: false,
        });
        if entry.exhausted {
            if reset_if_exhausted {
                entry.attempts = 0;
                entry.exhausted = false;
            } else {
                entry.next_due = None;
                return None;
            }
        }
        if let Some(&delay) = self.delays.get(entry.attempts) {
            entry.attempts += 1;
            entry.next_due = Some(now + delay);
            Some(delay)
        } else {
            entry.exhausted = true;
            entry.next_due = None;
            None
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
            .filter_map(|(acc, entry)| entry.next_due.filter(|&due| due <= now).map(|due| (acc, due)))
            .min_by_key(|&(&acc, due)| (due, acc))?;
        if let Some(entry) = self.entries.get_mut(&account) {
            entry.next_due = None;
        }
        Some(account)
    }

    /// Remaining time until the earliest pending retry, if any.
    pub(crate) fn time_until_next(&self, now: Instant) -> Option<Duration> {
        self.entries
            .values()
            .filter_map(|entry| entry.next_due)
            .min()
            .map(|due| due.saturating_duration_since(now))
    }
}

/// Execute one usage poll with bounded fast inline backoff retries on transient
/// network errors. Never exceeds `policy.poll_timeout` and stops immediately if
/// `login_unchanged` turns false.
pub(crate) fn run_usage_with_retry<L, F>(
    account: u32,
    allow_inline_retry: bool,
    policy: &RetryPolicy,
    mut login_unchanged: L,
    mut poll_fn: F,
) -> Result<Vec<Group>>
where
    L: FnMut() -> bool,
    F: FnMut(Duration) -> Result<Vec<Group>>,
{
    let deadline = Instant::now() + policy.poll_timeout;
    let mut result = poll_fn(policy.poll_timeout);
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
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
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
        let Some(attempt_budget) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if attempt_budget < policy.min_retry_budget {
            break;
        }
        result = poll_fn(attempt_budget);
    }
    result
}

pub(crate) fn apply_poll_outcome(
    retries: &mut RetryScheduler,
    account: u32,
    outcome: PollOutcome,
    reset_if_exhausted: bool,
) {
    match outcome {
        PollOutcome::Succeeded => retries.on_success(account),
        PollOutcome::NonRetryableError => retries.on_non_retryable(account),
        PollOutcome::RetryableNetworkError => {
            if let Some(delay) =
                retries.on_network_failure(account, Instant::now(), reset_if_exhausted)
            {
                log!(
                    "account {account}: scheduling usage retry in {}",
                    format_delay(delay)
                );
            }
        }
    }
}
