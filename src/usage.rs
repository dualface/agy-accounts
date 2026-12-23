//! Periodic quota polling (`agy usage --json`) for every logged-in account,
//! plus the `agy-accounts usage` report.
//!
//! The daemon polls one account at a time, `GAP` apart. A new round starts
//! `ACTIVE_ROUND` after the previous one while any agy process is running,
//! and `IDLE_ROUND` after it otherwise. Each account keeps its latest result in `usage.json` (with
//! the last successful data even when the latest poll failed) and every poll
//! in `usage-history.jsonl`, trimmed to `HISTORY_KEEP`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

mod refresh;
pub use refresh::RefreshCoordinator;
pub(crate) use refresh::RefreshProgress;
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
const GAP: Duration = Duration::from_secs(30);
const POLL_TIMEOUT: Duration = Duration::from_secs(90);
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
            #[cfg(target_os = "macos")]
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
    #[cfg(target_os = "macos")]
    let exe = crate::upgrade::stable_exe_path(&std::env::current_exe()?);
    let mut child = Command::new(exe);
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

pub(crate) fn run_usage(d: &Daemon, account: u32) -> Result<Vec<Group>> {
    let paths = &d.paths;
    let dir = paths.account(account).dir;
    #[cfg(target_os = "macos")]
    check_poll_paths(paths, account)?;
    let poll_log = dir.join(POLL_LOG);
    let _ = fs::remove_file(&poll_log);
    let mut child = poll_command(account, &poll_log, &paths.home)?;
    let mut child = {
        #[cfg(target_os = "linux")]
        let _spawn = d.spawn_lock.read().unwrap();
        #[cfg(target_os = "linux")]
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
    let deadline = Instant::now() + POLL_TIMEOUT;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("usage poll timed out after {}s", POLL_TIMEOUT.as_secs());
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

fn login_version(store: &Path) -> Result<LoginVersion> {
    use std::os::unix::fs::MetadataExt;
    let mut version = [None, None];
    for (slot, name) in version.iter_mut().zip(OAUTH_TOKEN_FILES) {
        match fs::metadata(store.join(name)) {
            Ok(m) => *slot = Some(LoginFile { inode: m.ino(), modified: m.modified()? }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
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
    #[cfg(target_os = "macos")]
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

#[cfg(test)]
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
    #[cfg(target_os = "macos")]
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

#[cfg(test)]
pub(crate) fn poll_pending_batch(d: &Daemon) {
    d.wait_poll_wake(Duration::from_secs(5));
    while let Some(account) = d.refresh.pop_pending() {
        poll_one(d, account);
    }
}

fn poll_one(d: &Daemon, account: u32) {
    // Darwin cannot reattach a child poll after exec. Finish publishing
    // the result (including reservation coverage) before handing over.
    #[cfg(target_os = "macos")]
    let _poll = d.spawn_lock.read().unwrap();
    let recorded = login_version(&d.paths.account(account).store).and_then(|login| {
        let committed = d.reservations.lock().unwrap().committed_ids(account);
        let result = d.run_usage_poll(account);
        if let Err(e) = &result {
            log!("account {account}: usage poll failed: {e:#}");
        }
        publish_for_login(d, account, &committed, result, login)
    });
    if let Err(e) = &recorded {
        log!("account {account}: cannot record usage: {e:#}");
    }
    d.refresh.finish(account, recorded);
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
/// serving urgent on-demand refreshes immediately.
pub fn poll_loop(d: Arc<Daemon>) {
    loop {
        if let Some(urgent) = d.refresh.pop_pending() {
            poll_one(&d, urgent);
            continue;
        }
        d.clear_poll_wake();
        if d.refresh.has_pending() {
            continue;
        }
        let accounts = accounts(&d.paths);
        if accounts.is_empty() {
            d.wait_poll_wake(NO_ACCOUNTS_RECHECK);
            continue;
        }
        let now = Timestamp::now().as_second();
        let last = last_round_start(&d.paths, &accounts);
        #[cfg(target_os = "linux")]
        let active = || d.shared.total_instances() > 0 || agy_running(&d.paths);
        #[cfg(target_os = "macos")]
        let active = || d.shared.total_instances() > 0;
        if let Next::Wait(secs) = next_round(now, last, active) {
            d.wait_poll_wake(Duration::from_secs(secs as u64));
            continue;
        }
        let mut polled_this_round = HashSet::new();
        for (i, account) in accounts.iter().enumerate() {
            while let Some(urgent) = d.refresh.pop_pending() {
                poll_one(&d, urgent);
                polled_this_round.insert(urgent);
            }
            if polled_this_round.contains(account) {
                continue;
            }
            if i > 0 {
                d.clear_poll_wake();
                if !d.refresh.has_pending() {
                    d.wait_poll_wake(GAP);
                }
                while let Some(urgent) = d.refresh.pop_pending() {
                    poll_one(&d, urgent);
                    polled_this_round.insert(urgent);
                }
                if polled_this_round.contains(account) {
                    continue;
                }
            }
            d.refresh.begin_background(*account);
            poll_one(&d, *account);
            polled_this_round.insert(*account);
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
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"status":"SUCCESS","response":"x","command":{"name":"usage","data":{"groups":[
        {"name":"Gemini Models","buckets":[
            {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.168,"reset_time":"2026-12-17T01:18:18Z"},
            {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.8}]},
        {"name":"Claude and GPT models","buckets":[
            {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}]}]}}}"#;

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_command_runs_own_image_not_a_disk_path() {
        let cmd = poll_command(
            3,
            Path::new("/h/.agy-accounts/3/usage-poll.log"),
            Path::new("/h"),
        )
        .unwrap();
        // A literal, so a change of SELF_EXE to a disk path fails here.
        assert_eq!(cmd.get_program(), "/proc/self/exe");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "run",
                "3",
                "--",
                "--log-file",
                "/h/.agy-accounts/3/usage-poll.log",
                "usage",
                "--json"
            ]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/h")));
    }

    #[cfg(target_os = "linux")]
    const DELETED_IMAGE_ENV: &str = "AGY_ACCOUNTS_TEST_DELETED_IMAGE";

    /// Run a copy of this test binary that deletes its own file and then
    /// spawns the production poll command, as a daemon does after Homebrew
    /// cleaned up its keg.
    #[cfg(target_os = "linux")]
    #[test]
    fn poll_command_spawns_after_own_image_is_deleted() {
        // The child's poll re-runs this binary with filters such as "usage",
        // which select this test again; stop the recursion there.
        if std::env::var_os(DELETED_IMAGE_ENV).is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "agy-accounts-deleted-image-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("image");
        // Copy in another process: a child forked by a concurrent test would
        // inherit our write descriptor and make the image "busy" for exec.
        let copied = Command::new("cp").arg(std::env::current_exe().unwrap()).arg(&image).status();
        assert!(copied.unwrap().success());
        let out = Command::new(&image)
            .args(["--exact", "usage::tests::deleted_image_child", "--ignored"])
            .env(DELETED_IMAGE_ENV, &image)
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Child half of `poll_command_spawns_after_own_image_is_deleted`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run only by poll_command_spawns_after_own_image_is_deleted"]
    fn deleted_image_child() {
        use std::os::unix::ffi::OsStrExt;
        let Some(image) = std::env::var_os(DELETED_IMAGE_ENV) else {
            return;
        };
        let image = Path::new(&image);
        fs::remove_file(image).unwrap();
        let own = fs::read_link("/proc/self/exe").unwrap();
        assert!(
            own.as_os_str().as_bytes().ends_with(b" (deleted)"),
            "{own:?}"
        );
        let dir = image.parent().unwrap();
        let status = poll_command(3, &dir.join("poll.log"), dir)
            .unwrap()
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("spawn poll from a deleted image");
        assert!(status.success());
    }

    #[test]
    fn parses_groups_and_buckets() {
        let g = parse_usage(SAMPLE).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].buckets[0].window, "weekly");
        assert!((g[0].buckets[0].remaining_fraction.unwrap() - 0.168).abs() < 1e-9);
        assert_eq!(g[0].buckets[1].reset_time, None);
        assert_eq!(g[1].buckets[0].remaining_fraction, Some(1.0));
    }

    #[test]
    fn failed_status_is_an_error() {
        let err =
            parse_usage(r#"{"status":"ERROR","error":"timed out waiting for authentication"}"#)
                .unwrap_err();
        assert_eq!(err.to_string(), "timed out waiting for authentication");
    }

    #[test]
    fn render_marks_failures_and_missing_accounts() {
        let rec = Record {
            account: 2,
            polled_at: Timestamp::now().to_string(),
            ok: false,
            error: Some("boom".into()),
            last_success_at: None,
            groups: parse_usage(SAMPLE).unwrap(),
        };
        let out = render(
            &[(1, None), (2, Some(rec))],
            &HashMap::from([(2, "work".to_string())]),
            &HashMap::from([(2, "20x".to_string())]),
        );
        assert!(out.lines().next().unwrap().starts_with("ACCOUNT"));
        assert!(out.lines().next().unwrap().contains("PLAN"));
        assert!(out.lines().nth(1).unwrap().starts_with("agy-1"));
        assert!(out.contains("\n\nwork (agy-2)"));
        assert_eq!(out.lines().filter(|line| line.is_empty()).count(), 1);
        assert!(out.contains("20x"));
        assert!(out.contains("17%"));
        assert!(out.contains("work (agy-2): last poll failed"));
    }

    #[test]
    fn schedules_short_round_only_while_agy_runs() {
        assert_eq!(next_round(1000, None, || false), Next::Poll);
        assert_eq!(
            next_round(1100, Some(1000), || panic!("not consulted")),
            Next::Wait(200)
        );
        assert_eq!(next_round(1300, Some(1000), || true), Next::Poll);
        assert_eq!(next_round(1300, Some(1000), || false), Next::Wait(600));
        assert_eq!(next_round(1900, Some(1000), || false), Next::Poll);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_running_agy_binary() {
        let dir = std::env::temp_dir().join(format!("agy-accounts-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("agy");
        fs::copy(fs::canonicalize("/usr/bin/python3").unwrap(), &fake).unwrap();
        unsafe { std::env::set_var("AGY_BIN", &fake) };
        let paths = Paths::from_env().unwrap();
        assert!(!agy_running(&paths));
        let mut child = Command::new(&fake)
            .args(["-c", "import time; time.sleep(30)"])
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(agy_running(&paths));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!agy_running(&paths));
        unsafe { std::env::remove_var("AGY_BIN") };
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn first_error_line_strips_prefix() {
        assert_eq!(first_error_line("\nError: timed out\nmore"), "timed out");
    }

    #[test]
    fn accounts_recognizes_legacy_and_unified_oauth_tokens() {
        let home = std::env::temp_dir().join(format!("agy-usage-accounts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let paths = Paths {
            real_gemini: home.join(".gemini"),
            real: home.join(".gemini/antigravity-cli"),
            #[cfg(target_os = "linux")]
            real_cfg: home.join(".config/antigravity"),
            root: home.join(".agy-accounts"),
            runtime: home.join("run"),
            home: home.clone(),
        };
        fs::create_dir_all(paths.account(1).store).unwrap();
        fs::create_dir_all(paths.account(2).store).unwrap();
        fs::create_dir_all(paths.account(3).store).unwrap();
        fs::write(paths.account(1).store.join("antigravity-oauth-token"), "a").unwrap();
        fs::write(paths.account(3).store.join(UNIFIED_TOKEN_FILE), "b").unwrap();

        assert_eq!(accounts(&paths), vec![1, 3]);
        assert_eq!(last_round_start(&paths, &[1, 3]), None);

        record(&paths, 1, Ok(Vec::new())).unwrap();
        assert_eq!(last_round_start(&paths, &[1, 3]), None);
        record(&paths, 3, Ok(Vec::new())).unwrap();
        let old = Timestamp::now().as_second() - 600;
        let mut stale = load(&paths, 1).unwrap();
        stale.polled_at = Timestamp::from_second(old).unwrap().to_string();
        fs::write(paths.account(1).dir.join(LATEST), serde_json::to_vec(&stale).unwrap()).unwrap();
        assert_eq!(last_round_start(&paths, &[1, 3]), Some(old));

        fs::remove_dir_all(&home).unwrap();
    }
}
