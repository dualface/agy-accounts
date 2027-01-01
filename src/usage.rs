//! Periodic quota polling (`agy usage --json`) for every logged-in account,
//! plus the `agy-accounts usage` report.
//!
//! The daemon polls one account at a time, `GAP` apart. A new round starts
//! `ACTIVE_ROUND` after the previous one while any agy process is running,
//! and `IDLE_ROUND` after it otherwise. Transient network or timeout errors
//! use bounded fast inline retries within the single-poll timeout budget and
//! per-account exponential backoff retries in `poll_loop` before falling back
//! to the regular round cadence. Each account keeps its latest result in
//! `usage.json` (with the last successful data even when the latest poll
//! failed) and every poll in `usage-history.jsonl`, trimmed to `HISTORY_KEEP`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

mod refresh;
mod retry;
pub use refresh::RefreshCoordinator;
pub(crate) use refresh::RefreshProgress;
#[cfg(test)]
pub(crate) use retry::RetryPolicy;
use retry::{
    PollOutcome, RetryScheduler, apply_poll_outcome, is_retryable_network_error,
    run_usage_with_retry,
};
#[cfg(not(test))]
use retry::RetryPolicy;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::alias;
use crate::daemon::Daemon;
use crate::log;
use crate::paths::Paths;
use crate::select::ModelGroup;

const ACTIVE_ROUND: i64 = 300;
const IDLE_ROUND: i64 = 900;
const NO_ACCOUNTS_RECHECK: Duration = Duration::from_secs(900);
const HISTORY_KEEP_SECS: i64 = 7 * 24 * 3600;
const LATEST: &str = "usage.json";
const HISTORY: &str = "usage-history.jsonl";
const POLL_LOG: &str = "usage-poll.log";
#[cfg(target_os = "linux")]
const SELF_EXE: &str = "/proc/self/exe";
pub const OAUTH_TOKEN_FILES: [&str; 2] = ["antigravity-oauth-token", UNIFIED_TOKEN_FILE];
pub const UNIFIED_TOKEN_FILE: &str = "antigravity-oauth-token-unified";
pub const UNIFIED_SESSION_FILE: &str = "antigravity-unified-session";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Bucket {
    pub id: String,
    pub name: String,
    pub window: String,
    #[serde(default)]
    pub remaining_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Group {
    pub name: String,
    pub buckets: Vec<Bucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub account: u32,
    pub polled_at: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    #[serde(default)]
    pub groups: Vec<Group>,
}

pub fn has_oauth_token(store: &Path) -> bool {
    OAUTH_TOKEN_FILES
        .iter()
        .any(|name| store.join(name).is_file())
}

#[cfg(windows)]
fn check_poll_paths(paths: &Paths, account: u32) -> Result<()> {
    let ap = paths.account(account);
    for dir in [&paths.root, &ap.dir] {
        let Some(id) = agy_accounts::win_sec::file_identity(dir)? else {
            anyhow::bail!("missing account directory: {}", dir.display());
        };
        anyhow::ensure!(
            !id.is_reparse_point
                && id.is_dir
                && agy_accounts::win_sec::is_trusted_private_owner(&id.owner_sid)?,
            "invalid account directory: {}",
            dir.display()
        );
    }
    for file in [LATEST, HISTORY, POLL_LOG] {
        crate::paths::check_file(&ap.dir.join(file))?;
    }
    Ok(())
}

// Discovery must be read-only. Validate again at both writes, since a poll
// can run for up to 90 seconds and its child may fail the launch preflight.
#[cfg(target_os = "macos")]
fn check_poll_paths(paths: &Paths, account: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let ap = paths.account(account);
    for dir in [&paths.root, &ap.dir] {
        let meta = fs::symlink_metadata(dir)?;
        anyhow::ensure!(
            meta.is_dir() && meta.uid() == rustix::process::getuid().as_raw(),
            "invalid account directory: {}",
            dir.display()
        );
    }
    for file in [LATEST, HISTORY, POLL_LOG] {
        crate::paths::check_file(&ap.dir.join(file))?;
    }
    Ok(())
}

/// Accounts that have logged in at least once.
pub fn accounts(paths: &Paths) -> Vec<u32> {
    let mut v: Vec<u32> = fs::read_dir(&paths.root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .filter(|n| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if let Err(e) = check_poll_paths(paths, *n) {
                log!("account {n}: skipping unsafe usage path: {e:#}");
                return false;
            }
            has_oauth_token(&paths.account(*n).store)
        })
        .collect();
    v.sort_unstable();
    v
}

pub fn parse_usage(stdout: &str) -> Result<Vec<Group>> {
    let v: Value = serde_json::from_str(stdout.trim()).context("usage output is not JSON")?;
    if v["status"] != "SUCCESS" {
        let msg = v["error"]
            .as_str()
            .or(v["response"].as_str())
            .unwrap_or("usage failed");
        bail!("{}", msg.trim());
    }
    let groups = v["command"]["data"]["groups"]
        .as_array()
        .context("usage output has no groups")?;
    groups
        .iter()
        .map(|g| -> Result<Group> {
            Ok(Group {
                name: g["name"].as_str().unwrap_or_default().to_string(),
                buckets: g["buckets"]
                    .as_array()
                    .context("group has no buckets")?
                    .iter()
                    .map(|b| Bucket {
                        id: b["id"].as_str().unwrap_or_default().to_string(),
                        name: b["name"].as_str().unwrap_or_default().to_string(),
                        window: b["window"].as_str().unwrap_or_default().to_string(),
                        remaining_fraction: b
                            .get("remaining_fraction")
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite()),
                        reset_time: b["reset_time"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    })
                    .collect(),
            })
        })
        .collect()
}

fn first_error_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no output")
        .trim_start_matches("Error: ")
        .to_string()
}

/// Command that runs one usage poll for `account` through the CLI.
///
/// On Linux it executes /proc/self/exe: the daemon's own image stays
/// executable there after an upgrade deletes its file, and the poll then
/// speaks the daemon's protocol.
fn poll_command(account: u32, poll_log: &Path, home: &Path) -> Result<Command> {
    #[cfg(target_os = "linux")]
    let exe = std::path::PathBuf::from(SELF_EXE);
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let exe = crate::upgrade::stable_exe_path(&std::env::current_exe()?);
    let mut child = Command::new(exe);
    #[cfg(windows)]
    child
        .env(crate::launcher::INTERNAL_CLI_ENV, "1")
        .env_remove(crate::launcher::DAEMON_LOG_ENV);
    child
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY")
        .arg("run")
        .arg(account.to_string())
        .arg("--")
        .arg("--log-file")
        .arg(poll_log)
        .args(["usage", "--json"])
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(child)
}

pub(crate) fn run_usage(d: &Daemon, account: u32, timeout: Duration) -> Result<Vec<Group>> {
    let paths = &d.paths;
    let dir = paths.account(account).dir;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    check_poll_paths(paths, account)?;
    let poll_log = dir.join(POLL_LOG);
    let _ = fs::remove_file(&poll_log);
    let mut child = poll_command(account, &poll_log, &paths.home)?;
    let mut child = {
        #[cfg(target_os = "linux")]
        let _spawn = d.spawn_lock.read().unwrap();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let result = child.spawn();
        #[cfg(target_os = "macos")]
        let result = crate::upgrade::spawn_poll(&mut child);
        result.context("start usage poll")?
    };
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("usage poll timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(200));
    };
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    match parse_usage(&out) {
        Ok(g) => Ok(g),
        Err(e) if status.success() => Err(e),
        Err(_) => Err(anyhow!(first_error_line(if out.trim().is_empty() {
            &err
        } else {
            &out
        }))),
    }
}

// Only file metadata is used. The contents of the login files stay with agy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LoginFile {
    inode: u64,
    modified: std::time::SystemTime,
}

type LoginVersion = [Option<LoginFile>; OAUTH_TOKEN_FILES.len()];

#[cfg(unix)]
fn login_version(store: &Path) -> Result<LoginVersion> {
    use std::os::unix::fs::MetadataExt;
    let mut version = [None, None];
    for (slot, name) in version.iter_mut().zip(OAUTH_TOKEN_FILES) {
        match fs::metadata(store.join(name)) {
            Ok(m) => {
                *slot = Some(LoginFile {
                    inode: m.ino(),
                    modified: m.modified()?,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(version)
}

#[cfg(windows)]
fn login_version(store: &Path) -> Result<LoginVersion> {
    let mut version = [None, None];
    for (slot, name) in version.iter_mut().zip(OAUTH_TOKEN_FILES) {
        let p = store.join(name);
        if !crate::paths::check_file(&p)? {
            continue;
        }
        let Some(id) = agy_accounts::win_sec::file_identity(&p)? else {
            continue;
        };
        let modified = fs::metadata(&p)?.modified()?;
        *slot = Some(LoginFile {
            inode: id.file_index,
            modified,
        });
    }
    Ok(version)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CachedRecord {
    #[serde(flatten)]
    record: Record,
    #[serde(default)]
    login_version: Option<LoginVersion>,
}

impl CachedRecord {
    /// An early result may be obsolete by the time the last account finishes.
    /// Recheck on receipt without substituting a later poll's cache entry.
    pub(crate) fn into_refresh_result(self, paths: &Paths) -> Record {
        let mut record = self.record;
        let current = login_version(&paths.account(record.account).store);
        if !current.is_ok_and(|v| Some(v) == self.login_version) {
            record.ok = false;
            record.error = Some("login changed or unavailable; retry refresh".into());
            record.last_success_at = None;
            record.groups.clear();
        }
        record
    }
}

pub fn load(paths: &Paths, account: u32) -> Option<Record> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    check_poll_paths(paths, account).ok()?;
    let ap = paths.account(account);
    let file = fs::File::open(ap.dir.join(LATEST)).ok()?;
    let modified = file.metadata().ok()?.modified().ok()?;
    let cached: CachedRecord = serde_json::from_reader(std::io::BufReader::new(file)).ok()?;
    let current = login_version(&ap.store).ok()?;
    let valid = match cached.login_version {
        Some(version) => current == version,
        // Pre-0.3 caches have no login metadata.
        None => current.iter().flatten().all(|f| f.modified <= modified),
    };
    (valid && cached.record.account == account).then_some(cached.record)
}

/// Normalize a cached record for public `usage --json` output so missing/null
/// fractions keep the legacy numeric `0.0` contract while on-disk cache retains
/// `None` for selection and reservation-coverage checks.
pub fn public_record(rec: &Record) -> Record {
    let mut out = rec.clone();
    for g in &mut out.groups {
        for b in &mut g.buckets {
            if b.remaining_fraction.is_none() {
                b.remaining_fraction = Some(0.0);
            }
        }
    }
    out
}

fn append_history(dir: &Path, rec: &Record) -> Result<()> {
    let mut line = if rec.ok {
        serde_json::to_vec(rec)?
    } else {
        serde_json::to_vec(&Record {
            groups: Vec::new(),
            ..rec.clone()
        })?
    };
    line.push(b'\n');
    let history = dir.join(HISTORY);
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&history)?
        .write_all(&line)?;
    trim_history(&history)
}

#[cfg(test)]
fn record(paths: &Paths, account: u32, result: Result<Vec<Group>>) -> Result<()> {
    let now = Timestamp::now().to_string();
    let prev = load(paths, account);
    let rec = match result {
        Ok(groups) => Record {
            account,
            polled_at: now.clone(),
            ok: true,
            error: None,
            last_success_at: Some(now),
            groups,
        },
        Err(e) => Record {
            account,
            polled_at: now,
            ok: false,
            error: Some(format!("{e:#}")),
            last_success_at: prev.as_ref().and_then(|p| p.last_success_at.clone()),
            groups: prev.map(|p| p.groups).unwrap_or_default(),
        },
    };
    let dir = paths.account(account).dir;
    fs::create_dir_all(&dir)?;
    crate::shared::write_atomic(&dir.join(LATEST), &serde_json::to_vec_pretty(&rec)?)?;
    append_history(&dir, &rec)
}

#[cfg(all(test, unix))]
pub(crate) fn publish_poll_result(
    d: &Daemon,
    account: u32,
    committed_at_start: &HashSet<u64>,
    result: Result<Vec<Group>>,
) -> Result<CachedRecord> {
    let login = login_version(&d.paths.account(account).store)?;
    publish_for_login(d, account, committed_at_start, result, login)
}

/// Atomically publish `usage.json` and, on success, clear reservations for
/// `account` that were already committed when the poll started and covered by
/// valid returned buckets. On poll or disk failure, reservations are preserved.
fn publish_for_login(
    d: &Daemon,
    account: u32,
    committed_at_start: &HashSet<u64>,
    result: Result<Vec<Group>>,
    initial_login: LoginVersion,
) -> Result<CachedRecord> {
    let now = Timestamp::now().to_string();
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    check_poll_paths(&d.paths, account)?;
    let store = d.paths.account(account).store;
    let login = login_version(&store)?;
    let changed = initial_login != login;
    // Record a failure without retaining the old account's data. Otherwise
    // repeated login changes could trigger continuous background retries.
    let result = if changed {
        Err(anyhow!("login changed during poll; retry refresh"))
    } else {
        result
    };
    let (rec, covered) = match result {
        Ok(groups) => {
            let covered = ModelGroup::covered_groups(&groups);
            (
                Record {
                    account,
                    polled_at: now.clone(),
                    ok: true,
                    error: None,
                    last_success_at: Some(now),
                    groups,
                },
                Some(covered),
            )
        }
        Err(e) => {
            let prev = if changed { None } else { load(&d.paths, account) };
            (
                Record {
                    account,
                    polled_at: now,
                    ok: false,
                    error: Some(format!("{e:#}")),
                    last_success_at: prev.as_ref().and_then(|p| p.last_success_at.clone()),
                    groups: prev.map(|p| p.groups).unwrap_or_default(),
                },
                None,
            )
        }
    };
    let dir = d.paths.account(account).dir;
    #[cfg(target_os = "linux")]
    fs::create_dir_all(&dir)?;
    let check_login = || -> Result<()> {
        anyhow::ensure!(login_version(&store)? == login, "login changed during poll; retry refresh");
        Ok(())
    };
    let snapshot = CachedRecord {
        record: rec,
        login_version: Some(login.clone()),
    };
    let latest_bytes = serde_json::to_vec_pretty(&snapshot)?;
    {
        let mut book = d.reservations.lock().unwrap();
        check_login()?;
        crate::shared::write_atomic(&dir.join(LATEST), &latest_bytes)?;
        check_login()?;
        if let Some(covered_groups) = &covered {
            book.clear_covered(account, covered_groups, committed_at_start);
        }
    }
    append_history(&dir, &snapshot.record)?;
    Ok(snapshot)
}

#[cfg(all(test, unix))]
pub(crate) fn poll_pending_batch(d: &Daemon) {
    poll_pending_batch_with_policy(d, &RetryPolicy::DEFAULT);
}

#[cfg(all(test, unix))]
pub(crate) fn poll_pending_batch_with_policy(d: &Daemon, policy: &RetryPolicy) {
    d.wait_poll_wake(Duration::from_secs(5));
    while let Some(account) = d.refresh.pop_pending() {
        poll_one(d, account, true, policy);
    }
}

fn login_unchanged(store: &Path, initial_login: &LoginVersion) -> bool {
    login_version(store).is_ok_and(|current| &current == initial_login)
}

fn poll_one(
    d: &Daemon,
    account: u32,
    allow_inline_retry: bool,
    policy: &RetryPolicy,
) -> PollOutcome {
    // Darwin cannot reattach a child poll after exec. Finish publishing
    // the result (including reservation coverage) before handing over.
    #[cfg(target_os = "macos")]
    let _poll = d.spawn_lock.read().unwrap();
    let store = d.paths.account(account).store;
    let mut outcome = PollOutcome::NonRetryableError;
    let recorded = login_version(&store).and_then(|login| {
        let committed = d.reservations.lock().unwrap().committed_ids(account);
        let result = run_usage_with_retry(
            account,
            allow_inline_retry,
            policy,
            || login_unchanged(&store, &login),
            |timeout| d.run_usage_poll(account, timeout),
        );
        match &result {
            Ok(_) => outcome = PollOutcome::Succeeded,
            Err(e) => {
                let msg = format!("{e:#}");
                log!("account {account}: usage poll failed: {msg}");
                if is_retryable_network_error(&msg) {
                    outcome = PollOutcome::RetryableNetworkError;
                }
            }
        }
        publish_for_login(d, account, &committed, result, login)
    });
    match &recorded {
        Ok(snapshot) => {
            if !snapshot.record.ok {
                let retryable = snapshot
                    .record
                    .error
                    .as_deref()
                    .is_some_and(is_retryable_network_error);
                if !retryable {
                    outcome = PollOutcome::NonRetryableError;
                }
            }
        }
        Err(e) => {
            log!("account {account}: cannot record usage: {e:#}");
            outcome = PollOutcome::NonRetryableError;
        }
    }
    d.refresh.finish(account, recorded);
    outcome
}

fn trim_history(path: &Path) -> Result<()> {
    let text = fs::read_to_string(path)?;
    let cutoff = Timestamp::now().as_second() - HISTORY_KEEP_SECS;
    let keep_from = text
        .lines()
        .position(|l| {
            serde_json::from_str::<Record>(l)
                .ok()
                .and_then(|r| r.polled_at.parse::<Timestamp>().ok())
                .is_some_and(|t| t.as_second() >= cutoff)
        })
        .unwrap_or(0);
    if keep_from > 0 {
        let rest: Vec<&str> = text.lines().skip(keep_from).collect();
        crate::shared::write_atomic(path, format!("{}\n", rest.join("\n")).as_bytes())?;
    }
    Ok(())
}

fn last_round_start(paths: &Paths, accounts: &[u32]) -> Option<i64> {
    // An urgent poll of one account must not postpone every other account.
    let mut oldest = None;
    for &account in accounts {
        let timestamp = load(paths, account)?.polled_at.parse::<Timestamp>().ok()?;
        oldest = Some(oldest.map_or(timestamp, |t: Timestamp| t.min(timestamp)));
    }
    oldest.map(|t| t.as_second())
}

/// Daemon thread: poll every logged-in account, one at a time.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Poll,
    Wait(i64),
}

/// Decide whether a round is due. `active` is only consulted once the short
/// interval has passed, so the process scan runs at most once per wake-up.
fn next_round(now: i64, last_start: Option<i64>, active: impl FnOnce() -> bool) -> Next {
    let Some(start) = last_start else {
        return Next::Poll;
    };
    if now < start + ACTIVE_ROUND {
        return Next::Wait(start + ACTIVE_ROUND - now);
    }
    if now < start + IDLE_ROUND && !active() {
        return Next::Wait(start + IDLE_ROUND - now);
    }
    Next::Poll
}

/// True when any process runs the agy binary.
#[cfg(target_os = "linux")]
fn agy_running(paths: &Paths) -> bool {
    let Ok(agy) = crate::launcher::agy_binary(paths) else {
        return false;
    };
    let agy = fs::canonicalize(&agy).unwrap_or(agy);
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                return false;
            };
            fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
                use std::os::unix::ffi::OsStrExt;
                let b = exe.as_os_str().as_bytes();
                Path::new(std::ffi::OsStr::from_bytes(
                    b.strip_suffix(b" (deleted)").unwrap_or(b),
                )) == agy
            })
        })
}

/// Daemon thread: poll every logged-in account, one at a time, while also
/// serving urgent on-demand refreshes immediately and backing off failed
/// network polls without waiting for the next full round.
pub fn poll_loop(d: Arc<Daemon>) {
    poll_loop_with_policy(d, RetryPolicy::DEFAULT);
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

pub(crate) fn poll_loop_with_policy(d: Arc<Daemon>, policy: RetryPolicy) {
    let mut retries = RetryScheduler::new(policy.backoff_delays);
    loop {
        if test_poller_stopped(&d) {
            return;
        }
        if let Some(urgent) = d.refresh.pop_pending() {
            let outcome = poll_one(&d, urgent, true, &policy);
            apply_poll_outcome(&mut retries, urgent, outcome, true);
            continue;
        }
        d.clear_poll_wake();
        if test_poller_stopped(&d) {
            return;
        }
        if d.refresh.has_pending() {
            continue;
        }
        let accounts = accounts(&d.paths);
        retries.retain_accounts(&accounts);
        if accounts.is_empty() {
            d.wait_poll_wake(NO_ACCOUNTS_RECHECK);
            continue;
        }
        if let Some(retry_account) = retries.pop_due(Instant::now()) {
            d.refresh.begin_background(retry_account);
            let outcome = poll_one(&d, retry_account, false, &policy);
            apply_poll_outcome(&mut retries, retry_account, outcome, false);
            continue;
        }
        let now = Timestamp::now().as_second();
        let last = last_round_start(&d.paths, &accounts);
        #[cfg(target_os = "linux")]
        let active = || d.shared.total_instances() > 0 || agy_running(&d.paths);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let active = || d.shared.total_instances() > 0;
        if let Next::Wait(secs) = next_round(now, last, active) {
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
                let outcome = poll_one(&d, urgent, true, &policy);
                apply_poll_outcome(&mut retries, urgent, outcome, true);
                polled_this_round.insert(urgent);
            }
            if polled_this_round.contains(&account) {
                continue;
            }
            if i > 0 {
                let gap_deadline = Instant::now() + policy.round_gap;
                loop {
                    if test_poller_stopped(&d) {
                        return;
                    }
                    while let Some(urgent) = d.refresh.pop_pending() {
                        let outcome = poll_one(&d, urgent, true, &policy);
                        apply_poll_outcome(&mut retries, urgent, outcome, true);
                        polled_this_round.insert(urgent);
                    }
                    if polled_this_round.contains(&account) {
                        break;
                    }
                    let now = Instant::now();
                    if now >= gap_deadline {
                        break;
                    }
                    if let Some(retry_account) = retries.pop_due(now) {
                        if !self::accounts(&d.paths).contains(&retry_account) {
                            retries.on_non_retryable(retry_account);
                            continue;
                        }
                        d.refresh.begin_background(retry_account);
                        let outcome = poll_one(&d, retry_account, false, &policy);
                        apply_poll_outcome(&mut retries, retry_account, outcome, false);
                        polled_this_round.insert(retry_account);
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
                        .time_until_next(Instant::now())
                        .map_or(remaining_gap, |retry_wait| remaining_gap.min(retry_wait));
                    d.wait_poll_wake(wait);
                }
                if polled_this_round.contains(&account) {
                    continue;
                }
            }
            d.refresh.begin_background(account);
            let allow_inline = !retries.is_exhausted(account);
            let outcome = poll_one(&d, account, allow_inline, &policy);
            apply_poll_outcome(&mut retries, account, outcome, false);
            polled_this_round.insert(account);
        }
    }
}

fn local(ts: &str) -> Option<jiff::ZonedDateTime> {
    Some(
        ts.parse::<Timestamp>()
            .ok()?
            .to_zoned_datetime(TimeZone::system()),
    )
}

fn ago(ts: &str) -> String {
    let Ok(t) = ts.parse::<Timestamp>() else {
        return "-".into();
    };
    let s = (Timestamp::now().as_second() - t.as_second()).max(0);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h{}m ago", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h ago", s / 86400, s % 86400 / 3600),
    }
}

pub fn until(ts: &str) -> String {
    let Ok(t) = ts.parse::<Timestamp>() else {
        return String::new();
    };
    let s = (t.as_second() - Timestamp::now().as_second()).max(0);
    let rel = match s {
        0..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h{}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86400, s % 86400 / 3600),
    };
    match local(ts) {
        Some(z) => format!("{} (in {rel})", z.strftime("%m-%d %H:%M")),
        None => format!("in {rel}"),
    }
}

pub fn render(
    records: &[(u32, Option<Record>)],
    aliases: &HashMap<u32, String>,
    plans: &HashMap<u32, String>,
) -> String {
    let mut rows: Vec<[String; 7]> = vec![[
        "ACCOUNT".into(),
        "PLAN".into(),
        "GROUP".into(),
        "WINDOW".into(),
        "REMAINING".into(),
        "RESETS".into(),
        "UPDATED".into(),
    ]];
    let mut notes = Vec::new();
    for (account, rec) in records {
        let name = alias::display(*account, aliases.get(account).map(String::as_str));
        let plan = plans.get(account).cloned().unwrap_or_else(|| "-".into());
        let Some(rec) = rec else {
            rows.push([
                name,
                plan,
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                "never".into(),
            ]);
            continue;
        };
        let updated = rec
            .last_success_at
            .as_deref()
            .map(ago)
            .unwrap_or_else(|| "never".into());
        if !rec.ok {
            notes.push(format!(
                "{name}: last poll failed {}: {}",
                ago(&rec.polled_at),
                rec.error.as_deref().unwrap_or("unknown error")
            ));
        }
        if rec.groups.is_empty() {
            rows.push([
                name,
                plan,
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                updated,
            ]);
            continue;
        }
        let mut first = true;
        for g in &rec.groups {
            for b in &g.buckets {
                rows.push([
                    if first { name.clone() } else { String::new() },
                    if first { plan.clone() } else { String::new() },
                    g.name.clone(),
                    b.window.clone(),
                    match b.remaining_fraction {
                        Some(v) if v.is_finite() && (0.0..=1.0).contains(&v) => {
                            format!("{:.0}%", v * 100.0)
                        }
                        _ => "-".into(),
                    },
                    b.reset_time.as_deref().map(until).unwrap_or_default(),
                    if first {
                        updated.clone()
                    } else {
                        String::new()
                    },
                ]);
                first = false;
            }
        }
    }
    let widths: Vec<usize> = (0..7)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for (i, r) in rows.iter().enumerate() {
        // Only the first row for each account has a label in column zero.
        if i > 1 && !r[0].is_empty() {
            out.push('\n');
        }
        let line: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(c, v)| {
                if c == 4 {
                    format!("{v:>w$}", w = widths[c])
                } else {
                    format!("{v:<w$}", w = widths[c])
                }
            })
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    for n in notes {
        out.push_str(&n);
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod tests;
