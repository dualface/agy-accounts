//! End-to-end tests for `agyc`, daemon atomic reservations, on-demand refresh,
//! handover state continuity, manual `agy-N` regression, and IPC validation.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::io::BufReader;
#[cfg(target_os = "linux")]
use std::os::fd::IntoRawFd;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;

use crate::alias;
use crate::daemon::{Daemon, TestPoller};
#[cfg(target_os = "linux")]
use crate::handover;
use crate::launcher::{self, AcquireOutcome};
use crate::model::{ModelGroup, ResolvedModel};
use crate::paths::Paths;
use crate::plan;
use crate::proto::{self, Request, Response};
use crate::reservation::{ReservationBook, ReservationBookSnap};
use crate::shared::Shared;
use crate::usage::{self, Bucket, Group, Record};

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn temp_paths(tag: &str) -> Paths {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("agyc-{:.3}-{}-{seq}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&home);
    paths_at(home)
}

pub(crate) fn paths_at(home: PathBuf) -> Paths {
    let root = home.join(".agy-accounts");
    // Darwin's long temporary directory leaves little room in sockaddr_un.
    let runtime = home.join("r");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    Paths {
        real_gemini: home.join(".gemini"),
        real: home.join(".gemini/antigravity-cli"),
        #[cfg(target_os = "linux")]
        real_cfg: home.join(".config/antigravity"),
        root,
        runtime,
        home,
    }
}

fn mark_logged_in(paths: &Paths, account: u32) {
    let store = paths.account(account).store;
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join(usage::UNIFIED_TOKEN_FILE), "tok").unwrap();
}

fn write_usage(paths: &Paths, rec: &Record) {
    let dir = paths.account(rec.account).dir;
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("usage.json"),
        serde_json::to_vec_pretty(rec).unwrap(),
    )
    .unwrap();
}

fn full_groups_with_resets(
    g_w: f64,
    g_5h: f64,
    tp_w: f64,
    tp_5h: f64,
    w_offset_secs: i64,
) -> Vec<Group> {
    let future_w = Timestamp::from_second(Timestamp::now().as_second() + w_offset_secs)
        .unwrap()
        .to_string();
    let future_5h = Timestamp::from_second(Timestamp::now().as_second() + 3600)
        .unwrap()
        .to_string();
    vec![
        Group {
            name: "Gemini Models".into(),
            buckets: vec![
                Bucket {
                    id: "gemini-weekly".into(),
                    name: "Weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: Some(g_w),
                    reset_time: Some(future_w.clone()),
                },
                Bucket {
                    id: "gemini-5h".into(),
                    name: "5h".into(),
                    window: "5h".into(),
                    remaining_fraction: Some(g_5h),
                    reset_time: Some(future_5h.clone()),
                },
            ],
        },
        Group {
            name: "Claude and GPT models".into(),
            buckets: vec![
                Bucket {
                    id: "3p-weekly".into(),
                    name: "Weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: Some(tp_w),
                    reset_time: Some(future_w),
                },
                Bucket {
                    id: "3p-5h".into(),
                    name: "5h".into(),
                    window: "5h".into(),
                    remaining_fraction: Some(tp_5h),
                    reset_time: Some(future_5h),
                },
            ],
        },
    ]
}

fn full_groups(g_w: f64, g_5h: f64, tp_w: f64, tp_5h: f64) -> Vec<Group> {
    full_groups_with_resets(g_w, g_5h, tp_w, tp_5h, 4 * 86400)
}

fn fresh_record(account: u32, groups: Vec<Group>) -> Record {
    let now = Timestamp::now().to_string();
    Record {
        account,
        polled_at: now.clone(),
        ok: true,
        error: None,
        last_success_at: Some(now),
        groups,
    }
}

pub(crate) struct TestDaemon {
    pub(crate) daemon: Arc<Daemon>,
    paths: Paths,
}

impl TestDaemon {
    fn start(
        paths: Paths,
        poller: Option<TestPoller>,
        res_snap: ReservationBookSnap,
        refresh_timeout: Duration,
    ) -> Self {
        let (td, listener) = Self::prepare(paths, poller, res_snap, refresh_timeout);
        Self::spawn_loops(Arc::clone(&td.daemon), listener);
        td
    }

    pub(crate) fn prepare(
        paths: Paths,
        poller: Option<TestPoller>,
        res_snap: ReservationBookSnap,
        refresh_timeout: Duration,
    ) -> (Self, UnixListener) {
        let sock = paths.socket();
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let lock = File::create(paths.lock()).unwrap();
        let daemon = Arc::new(Daemon {
            shared: Arc::new(Shared::new(paths.real.clone())),
            paths: paths.clone(),
            #[cfg(target_os = "linux")]
            gate: Arc::new(RwLock::new(())),
            mounts: Mutex::new(HashMap::new()),
            setup_lock: Mutex::new(()),
            conns: Mutex::new(HashMap::new()),
            listener_fd: listener.as_raw_fd(),
            lock_fd: OwnedFd::from(lock),
            handovers: 0,
            wake: (Mutex::new(false), Condvar::new()),
            poll_wake: (Mutex::new(false), Condvar::new()),
            spawn_lock: RwLock::new(()),
            reservations: Mutex::new(ReservationBook::restore(res_snap)),
            refresh: usage::RefreshCoordinator::new(),
            refresh_wait_timeout: refresh_timeout,
            test_poller: poller,
            test_skip_mount: true,
            test_handover_stopped: std::sync::atomic::AtomicBool::new(false),
            test_active_watchers: std::sync::atomic::AtomicUsize::new(0),
        });
        (Self { daemon, paths }, listener)
    }

    pub(crate) fn spawn_loops(daemon: Arc<Daemon>, listener: UnixListener) {
        let accept_d = Arc::clone(&daemon);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let d = Arc::clone(&accept_d);
                thread::spawn(move || {
                    let _ = d.serve_conn(crate::ipc::Stream::from_unix_stream(stream));
                });
            }
        });
        let poll_d = Arc::clone(&daemon);
        thread::spawn(move || usage::poll_loop(poll_d));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn linked_account_cannot_redirect_a_usage_poll_or_its_failure_record() {
    let paths = temp_paths("unsafe");
    mark_logged_in(&paths, 1);
    let account = paths.account(1).dir;
    let moved = paths.home.join("other");
    fs::rename(&account, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &account).unwrap();
    let files = ["usage-poll.log", "usage.json", "usage-history.jsonl"];
    for name in files {
        fs::write(moved.join(name), "untouched").unwrap();
    }
    assert!(usage::accounts(&paths).is_empty());
    let td = TestDaemon::start(
        paths,
        None,
        ReservationBook::default().snapshot_for_handover(),
        Duration::from_secs(2),
    );
    let result = td.daemon.run_usage_poll(1, Instant::now() + Duration::from_secs(2));
    assert!(result.is_err());
    assert!(usage::publish_poll_result(&td.daemon, 1, &Default::default(), result).is_err());
    for name in files {
        assert_eq!(fs::read(moved.join(name)).unwrap(), b"untouched");
    }
    fs::remove_dir_all(td.paths.home).unwrap();
}

fn resolved(model: &str, group: ModelGroup) -> ResolvedModel {
    ResolvedModel {
        model: model.into(),
        source: "--model".into(),
        group,
    }
}

fn wait_until(timeout: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    cond()
}

fn write_executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn concurrent_acquire_caps_at_three_and_cross_group_is_independent() {
    let paths = temp_paths("concurrent");
    mark_logged_in(&paths, 1);
    plan::set(&paths, 1, "20x").unwrap();
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.32, 0.5, 0.5)));

    let td = TestDaemon::start(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );

    let preview =
        launcher::preview_select(&paths, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
            .unwrap();
    assert_eq!(preview.selected.as_ref().map(|s| s.account), Some(1));
    assert!(td.daemon.reservations.lock().unwrap().is_empty());

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let p = paths.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            let outcome = launcher::acquire(
                &p,
                &resolved("gemini-4-neon-high", ModelGroup::Gemini),
                &p.home,
            )
            .unwrap();
            match outcome {
                AcquireOutcome::Acquired(mut s) => {
                    let _ = proto::send(
                        &mut s.conn.0,
                        &Request::CommitReservation {
                            reservation_id: s.reservation_id,
                        },
                    );
                    Some(s)
                }
                AcquireOutcome::Failed(_) => None,
            }
        }));
    }
    let mut kept = Vec::new();
    let mut failed = 0;
    for h in handles {
        match h.join().unwrap() {
            Some(s) => kept.push(s),
            None => failed += 1,
        }
    }
    assert_eq!(kept.len(), 3);
    assert_eq!(failed, 3);

    let tp = launcher::acquire(
        &paths,
        &resolved("claude-sonnet-5-5-high", ModelGroup::ThirdParty),
        &paths.home,
    )
    .unwrap();
    assert!(matches!(tp, AcquireOutcome::Acquired(s) if s.account == 1));

    drop(kept);
    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn launch_failure_releases_reservation_and_normal_exit_retains_it() {
    let paths = temp_paths("launch-flow");
    mark_logged_in(&paths, 1);
    alias::set(&paths, 1, "work").unwrap();
    plan::set(&paths, 1, "20x").unwrap();
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.15, 0.5, 0.5)));
    fs::write(
        paths.real.join("settings.json"),
        r#"{"model":"Gemini 4 Neon (XHigh)"}"#,
    )
    .unwrap();

    let bin_dir = paths.home.join(".local/bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let args_log = paths.home.join("args.log");
    let fake_agy = bin_dir.join("agy");
    write_executable(
        &fake_agy,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$AGY_ACCOUNT\" > {log}\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {log}; done\nprintf '{{\"ok\":true}}\\n'\nexit 0\n",
            log = args_log.display()
        ),
    );
    let fake_helper = paths.home.join("fake-helper.sh");
    write_executable(&fake_helper, "#!/bin/sh\nshift 2\nexec \"$@\"\n");

    let td = TestDaemon::start(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );

    // 0) Missing or non-executable agy binary fails BEFORE acquiring any reservation.
    let missing_agy = bin_dir.join("missing-agy");
    let mut err_buf = Vec::new();
    let res = launcher::run_auto_with_backend(
        &paths,
        vec![OsString::from("-c")],
        launcher::Backend::Helper(fake_helper.to_str().unwrap()),
        &missing_agy,
        false,
        true,
        &mut err_buf,
    );
    assert!(res.is_err());
    assert!(td.daemon.reservations.lock().unwrap().is_empty());

    // 1) Helper spawn failure releases reservation immediately.
    let missing_helper = paths.home.join("does-not-exist-helper");
    let mut err_buf = Vec::new();
    let res = launcher::run_auto_with_backend(
        &paths,
        vec![OsString::from("-c")],
        launcher::Backend::Helper(missing_helper.to_str().unwrap()),
        &fake_agy,
        false,
        true,
        &mut err_buf,
    );
    assert!(res.is_err());
    assert!(wait_until(Duration::from_secs(2), || {
        td.daemon.reservations.lock().unwrap().is_empty()
    }));

    // 2) Non-interactive launch succeeds cleanly, forwards args, retains reservation on exit.
    let mut err_buf = Vec::new();
    let code = launcher::run_auto_with_backend(
        &paths,
        vec![
            OsString::from("-p"),
            OsString::from("hello"),
            OsString::from("--output-format"),
            OsString::from("json"),
            OsString::from("--model"),
            OsString::from("gemini-4-neon-high"),
        ],
        launcher::Backend::Helper(fake_helper.to_str().unwrap()),
        &fake_agy,
        false,
        false,
        &mut err_buf,
    )
    .unwrap();
    assert_eq!(code, 0);
    assert!(err_buf.is_empty(), "non-interactive must not write stderr");
    let logged = fs::read_to_string(&args_log).unwrap();
    assert!(logged.starts_with("1\n"));
    assert!(logged.contains("--dangerously-skip-permissions\n"));
    assert!(logged.contains("trustedWorkspaces"));
    assert!(logged.contains("-p\nhello\n--output-format\njson\n--model\ngemini-4-neon-high\n"));

    assert_eq!(td.daemon.reservations.lock().unwrap().len(), 1);
    let mut err_buf2 = Vec::new();
    let code2 = launcher::run_auto_with_backend(
        &paths,
        vec![OsString::from("-c")],
        launcher::Backend::Helper(fake_helper.to_str().unwrap()),
        &fake_agy,
        false,
        true,
        &mut err_buf2,
    )
    .unwrap();
    assert_eq!(code2, 1);
    assert!(String::from_utf8(err_buf2)
        .unwrap()
        .contains("estimated earliest recovery"));

    // 3) Interactive launch prints 1 line to stderr and propagates exit code.
    let exit42_agy = bin_dir.join("agy-exit42");
    write_executable(&exit42_agy, "#!/bin/sh\nexit 42\n");
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.5, 0.5, 0.5)));
    let mut interactive_err = Vec::new();
    let code3 = launcher::run_auto_with_backend(
        &paths,
        vec![OsString::from("-c")],
        launcher::Backend::Helper(fake_helper.to_str().unwrap()),
        &exit42_agy,
        false,
        true,
        &mut interactive_err,
    )
    .unwrap();
    assert_eq!(code3, 42);
    let line = String::from_utf8(interactive_err).unwrap();
    assert_eq!(line.lines().count(), 1);
    assert!(line.contains("work (agy-1)"));
    assert!(line.contains("[20x]"));
    assert!(line.contains("Gemini Models"));

    // 4) Manual `run` (agy-N) works on an unconfigured account with 0% quota.
    mark_logged_in(&paths, 2);
    write_usage(&paths, &fresh_record(2, full_groups(0.0, 0.0, 0.0, 0.0)));
    let manual_code = launcher::run_with_backend(
        &paths,
        2,
        vec![OsString::from("-c")],
        launcher::Backend::Helper(fake_helper.to_str().unwrap()),
        &exit42_agy,
    )
    .unwrap();
    assert_eq!(manual_code, 42);

    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn refresh_deduplicates_refreshes_missing_group_and_preserves_uncommitted_interleaving() {
    let paths = temp_paths("refresh-interleave");
    mark_logged_in(&paths, 1);
    plan::set(&paths, 1, "20x").unwrap();

    // Start with fresh Gemini-only snapshot (missing 3p) and 15% Gemini 5h.
    let mut gemini_only = full_groups(0.6, 0.15, 0.6, 0.5);
    gemini_only.truncate(1);
    write_usage(&paths, &fresh_record(1, gemini_only));

    let poll_calls = Arc::new(AtomicUsize::new(0));
    let poll_started = Arc::new((Mutex::new(false), Condvar::new()));
    let poll_release = Arc::new((Mutex::new(false), Condvar::new()));

    let calls_c = Arc::clone(&poll_calls);
    let started_c = Arc::clone(&poll_started);
    let release_c = Arc::clone(&poll_release);

    let poller: TestPoller = Arc::new(move |_acc| {
        calls_c.fetch_add(1, Ordering::SeqCst);
        {
            let mut s = started_c.0.lock().unwrap();
            *s = true;
            started_c.1.notify_all();
        }
        {
            let guard = release_c.0.lock().unwrap();
            drop(release_c.1.wait_while(guard, |ok| !*ok).unwrap());
        }
        // Return full Gemini (15% 5h, pre-launch snapshot) + 3p (50% 5h).
        Ok(full_groups(0.6, 0.15, 0.6, 0.5))
    });

    // Seed pre-existing committed 3p reservation (10%) to verify covered clearing.
    let mut init_book = ReservationBook::default();
    let pre_tp = init_book.reserve(1, ModelGroup::ThirdParty, 10.0, 100);
    init_book.bind_instance(pre_tp, 1);
    init_book.commit_for_instance(1, pre_tp);

    let td = TestDaemon::start(
        paths.clone(),
        Some(poller),
        init_book.snapshot_for_handover(),
        Duration::from_secs(5),
    );

    // Acquire Gemini slot (UNCOMMITTED yet!) before the 3p refresh starts.
    let AcquireOutcome::Acquired(mut pending_gemini) = launcher::acquire(
        &paths,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths.home,
    )
    .unwrap()
    else {
        panic!("expected Gemini acquire to succeed");
    };

    // Now request 3p concurrently (2 callers): missing 3p buckets trigger 1 coalesced refresh.
    let p1 = paths.clone();
    let t1 = thread::spawn(move || {
        launcher::preview_select(&p1, &resolved("claude-sonnet-5-5-high", ModelGroup::ThirdParty))
    });
    let p2 = paths.clone();
    let t2 = thread::spawn(move || {
        launcher::preview_select(&p2, &resolved("claude-sonnet-5-5-high", ModelGroup::ThirdParty))
    });

    // Wait until poll has started (capturing committed_at_start BEFORE Gemini commits!).
    {
        let guard = poll_started.0.lock().unwrap();
        drop(
            poll_started
                .1
                .wait_timeout_while(guard, Duration::from_secs(3), |s| !*s)
                .unwrap(),
        );
    }

    // Commit pending Gemini reservation DURING the poll.
    proto::send(
        &mut pending_gemini.conn.0,
        &Request::CommitReservation {
            reservation_id: pending_gemini.reservation_id,
        },
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        td.daemon
            .reservations
            .lock()
            .unwrap()
            .committed_ids(1)
            .contains(&pending_gemini.reservation_id)
    }));

    // Release poll: publishes Gemini 15% + 3p 50%.
    {
        let mut r = poll_release.0.lock().unwrap();
        *r = true;
        poll_release.1.notify_all();
    }
    let r1 = t1.join().unwrap().unwrap();
    let r2 = t2.join().unwrap().unwrap();
    assert_eq!(r1.selected.as_ref().map(|s| s.account), Some(1));
    assert_eq!(r2.selected.as_ref().map(|s| s.account), Some(1));
    assert_eq!(poll_calls.load(Ordering::SeqCst), 1, "refreshes must coalesce");

    // Pre-existing committed 3p cleared (0%), while uncommitted-at-poll-start Gemini
    // reservation MUST be retained (10%) so another Gemini acquire on 15% is rejected!
    {
        let book = td.daemon.reservations.lock().unwrap();
        assert!((book.reserved_pct(1, ModelGroup::ThirdParty) - 0.0).abs() < 1e-9);
        assert!((book.reserved_pct(1, ModelGroup::Gemini) - 10.0).abs() < 1e-9);
    }
    let dup = launcher::acquire(
        &paths,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths.home,
    )
    .unwrap();
    assert!(matches!(dup, AcquireOutcome::Failed(_)));

    // Failed poll preserves reservations and excludes the account.
    let committed = td.daemon.reservations.lock().unwrap().committed_ids(1);
    usage::publish_poll_result(&td.daemon, 1, &committed, Err(anyhow::anyhow!("boom"))).unwrap();
    assert!(
        (td.daemon
            .reservations
            .lock()
            .unwrap()
            .reserved_pct(1, ModelGroup::Gemini)
            - 10.0)
            .abs()
            < 1e-9
    );
    let failed_preview =
        launcher::preview_select(&paths, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
            .unwrap();
    assert!(failed_preview.selected.is_none());

    drop(pending_gemini);
    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn multi_account_slow_refresh_scales_budget_and_times_out_explicitly() {
    let paths = temp_paths("refresh-budget");
    mark_logged_in(&paths, 1);
    mark_logged_in(&paths, 2);
    plan::set(&paths, 1, "20x").unwrap();
    plan::set(&paths, 2, "20x").unwrap();

    // Account 1 sleeps 250ms (later weekly reset); Account 2 sleeps 250ms (earlier weekly reset).
    // Total 500ms > single per_account_timeout (350ms), < 2 * 350ms scaled budget.
    let poller: TestPoller = Arc::new(|acc| {
        thread::sleep(Duration::from_millis(250));
        if acc == 1 {
            Ok(full_groups_with_resets(0.5, 0.8, 0.5, 0.8, 5 * 86400))
        } else {
            Ok(full_groups_with_resets(0.5, 0.8, 0.5, 0.8, 2 * 86400))
        }
    });
    let _td = TestDaemon::start(
        paths.clone(),
        Some(poller),
        ReservationBookSnap::default(),
        Duration::from_millis(350),
    );
    let report =
        launcher::preview_select(&paths, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
            .unwrap();
    assert_eq!(report.selected.as_ref().map(|s| s.account), Some(2));

    // When a poller exceeds the scaled budget, daemon returns an explicit timeout error.
    let paths_to = temp_paths("refresh-timeout");
    mark_logged_in(&paths_to, 1);
    plan::set(&paths_to, 1, "20x").unwrap();
    let slow: TestPoller = Arc::new(|_| {
        thread::sleep(Duration::from_millis(400));
        Ok(full_groups(0.5, 0.8, 0.5, 0.8))
    });
    let _td_to = TestDaemon::start(
        paths_to.clone(),
        Some(slow),
        ReservationBookSnap::default(),
        Duration::from_millis(80),
    );
    let err =
        launcher::preview_select(&paths_to, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
            .unwrap_err();
    assert!(err.to_string().contains("timed out"));

    fs::remove_dir_all(&paths.home).unwrap();
    fs::remove_dir_all(&paths_to.home).unwrap();
}

#[test]
fn invalid_missing_and_out_of_range_fractions_never_clear_reservations_or_allocate() {
    let paths = temp_paths("invalid-frac");
    mark_logged_in(&paths, 1);
    plan::set(&paths, 1, "20x").unwrap();

    let mut init_book = ReservationBook::default();
    let r = init_book.reserve(1, ModelGroup::Gemini, 10.0, 100);
    init_book.bind_instance(r, 1);
    init_book.commit_for_instance(1, r);

    let td = TestDaemon::start(
        paths.clone(),
        None,
        init_book.snapshot_for_handover(),
        Duration::from_secs(2),
    );

    // 1) null / missing remaining_fraction -> parsed as None, does NOT clear reservation or allocate.
    let raw_null = r#"{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
        {"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.5},
        {"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":null}]}]}}}"#;
    let parsed_null = usage::parse_usage(raw_null).unwrap();
    assert_eq!(parsed_null[0].buckets[1].remaining_fraction, None);
    let committed = td.daemon.reservations.lock().unwrap().committed_ids(1);
    usage::publish_poll_result(&td.daemon, 1, &committed, Ok(parsed_null)).unwrap();
    assert!(
        (td.daemon
            .reservations
            .lock()
            .unwrap()
            .reserved_pct(1, ModelGroup::Gemini)
            - 10.0)
            .abs()
            < 1e-9
    );

    // 2) > 1.0 remaining_fraction -> rejected as invalid, does NOT clear reservation or allocate.
    let raw_over = r#"{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
        {"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.5},
        {"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":1.2}]}]}}}"#;
    let parsed_over = usage::parse_usage(raw_over).unwrap();
    usage::publish_poll_result(&td.daemon, 1, &committed, Ok(parsed_over)).unwrap();
    assert!(
        (td.daemon
            .reservations
            .lock()
            .unwrap()
            .reserved_pct(1, ModelGroup::Gemini)
            - 10.0)
            .abs()
            < 1e-9
    );
    let eval_over = crate::select::evaluate(
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &crate::select::collect_candidates(
            &paths,
            &plan::PlanConfig::defaults(),
            ModelGroup::Gemini,
            &td.daemon.reservations.lock().unwrap(),
            &HashMap::new(),
        ),
        Timestamp::now(),
    );
    assert!(eval_over.selected.is_none());

    // 3) Real 0.0 remaining_fraction -> valid [0, 1], DOES clear reservation, rejects allocation.
    let raw_zero = r#"{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
        {"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.5},
        {"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.0}]}]}}}"#;
    let parsed_zero = usage::parse_usage(raw_zero).unwrap();
    assert_eq!(parsed_zero[0].buckets[1].remaining_fraction, Some(0.0));
    usage::publish_poll_result(&td.daemon, 1, &committed, Ok(parsed_zero)).unwrap();
    assert!(td.daemon.reservations.lock().unwrap().is_empty());

    fs::remove_dir_all(&paths.home).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn production_handover_preserves_reservations_and_resumed_conn_controls() {
    let paths = temp_paths("prod-handover");
    mark_logged_in(&paths, 1);
    plan::set(&paths, 1, "20x").unwrap();
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.32, 0.5, 0.5)));

    let td1 = TestDaemon::start(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );

    // 2 committed connections + 1 bound-uncommitted connection (= 3 slots on 32% 5h).
    let mut committed_conns = Vec::new();
    for _ in 0..2 {
        let AcquireOutcome::Acquired(mut s) = launcher::acquire(
            &paths,
            &resolved("gemini-4-neon-high", ModelGroup::Gemini),
            &paths.home,
        )
        .unwrap()
        else {
            panic!("expected committed acquire");
        };
        proto::send(
            &mut s.conn.0,
            &Request::CommitReservation {
                reservation_id: s.reservation_id,
            },
        )
        .unwrap();
        committed_conns.push(s);
    }
    let AcquireOutcome::Acquired(mut pending_conn) = launcher::acquire(
        &paths,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths.home,
    )
    .unwrap()
    else {
        panic!("expected pending acquire");
    };
    assert!(wait_until(Duration::from_secs(2), || {
        td1.daemon.reservations.lock().unwrap().committed_ids(1).len() == 2
    }));

    // Also insert an unbound uncommitted reservation (simulating pre-setup_lock race);
    // production handover snapshot must exclude it.
    td1.daemon
        .reservations
        .lock()
        .unwrap()
        .reserve(1, ModelGroup::Gemini, 10.0, 999);

    // Snapshot Daemon 1 via production `handover::snapshot_for_test` (build_snapshot_locked + memfd)
    // and resume Daemon 2 via production `handover::resume_inner`. Stop Daemon 1's reader
    // threads first (simulating exec replacing Daemon 1) so only Daemon 2 reads the sockets.
    let mut paths2 = paths.clone();
    paths2.runtime = paths.root.join("run2");
    fs::create_dir_all(&paths2.runtime).unwrap();
    let listener2 = UnixListener::bind(paths2.socket()).unwrap();
    let lock2 = File::create(paths2.lock()).unwrap();
    let memfd = handover::snapshot_for_test(
        &td1.daemon,
        listener2.into_raw_fd(),
        lock2.into_raw_fd(),
    )
    .unwrap();
    td1.daemon
        .test_handover_stopped
        .store(true, Ordering::SeqCst);
    assert!(wait_until(Duration::from_secs(2), || {
        td1.daemon.test_active_watchers.load(Ordering::SeqCst) == 0
    }));
    let (daemon2, resumed_listener) =
        handover::resume_inner(paths2.clone(), memfd.into_raw_fd(), true).unwrap();
    TestDaemon::spawn_loops(Arc::clone(&daemon2), resumed_listener);

    // Daemon 2 has exactly 3 reservations (orphan excluded), so a 4th acquire fails.
    assert_eq!(daemon2.reservations.lock().unwrap().len(), 3);
    let fourth = launcher::acquire(
        &paths2,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths2.home,
    )
    .unwrap();
    assert!(matches!(fourth, AcquireOutcome::Failed(_)));

    // Sending ReleaseReservation on the resumed uncommitted connection releases it on Daemon 2!
    proto::send(
        &mut pending_conn.conn.0,
        &Request::ReleaseReservation {
            reservation_id: pending_conn.reservation_id,
        },
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        daemon2.reservations.lock().unwrap().len() == 2
    }));

    // Now Daemon 2 accepts a new 3rd acquire!
    let replacement = launcher::acquire(
        &paths2,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths2.home,
    )
    .unwrap();
    assert!(matches!(replacement, AcquireOutcome::Acquired(_)));

    // Dropping a resumed COMMITTED connection retains its reservation on Daemon 2.
    drop(committed_conns);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(daemon2.reservations.lock().unwrap().committed_ids(1).len(), 2);

    drop(pending_conn);
    drop(replacement);
    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn status_reports_the_daemons_build_version() {
    let td = TestDaemon::start(
        temp_paths("status-version"),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    let Some(Response::Status(report)) = crate::request(&td.paths, &Request::Status).unwrap()
    else {
        panic!("expected a status report");
    };
    assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(report.display_version.as_deref(), Some(env!("AGY_VERSION")));
    fs::remove_dir_all(&td.paths.home).unwrap();
}

#[test]
fn ipc_rejects_mismatched_model_group_and_unscoped_reservation_control() {
    let paths = temp_paths("ipc-validate");
    let td = TestDaemon::start(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    let mut stream = UnixStream::connect(td.paths.socket()).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    proto::send(
        &mut stream,
        &Request::ReleaseReservation { reservation_id: 1 },
    )
    .unwrap();
    let resp: Response = proto::recv(&mut reader).unwrap().unwrap();
    assert!(matches!(resp, Response::Error { .. }));

    let mut stream2 = UnixStream::connect(td.paths.socket()).unwrap();
    let mut reader2 = BufReader::new(stream2.try_clone().unwrap());
    proto::send(
        &mut stream2,
        &Request::Select {
            model: "gemini-4-neon-high".into(),
            model_source: "--model".into(),
            group: ModelGroup::ThirdParty,
        },
    )
    .unwrap();
    let resp2: Response = proto::recv(&mut reader2).unwrap().unwrap();
    assert!(matches!(resp2, Response::Error { .. }));

    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn default_plan_refreshes_and_requires_full_five_hour_quota() {
    let paths = temp_paths("default");
    mark_logged_in(&paths, 1);
    let _td = TestDaemon::start(
        paths.clone(),
        Some(Arc::new(|_| Ok(full_groups(0.5, 1.0, 0.5, 0.99)))),
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    let preview = |model, group| launcher::preview_select(&paths, &resolved(model, group)).unwrap();
    let chosen = preview("gemini-4-neon-high", ModelGroup::Gemini)
        .selected
        .unwrap();
    assert_eq!(chosen.plan, "1x");
    assert!(
        preview("claude-sonnet-5-5-high", ModelGroup::ThirdParty)
            .selected
            .is_none()
    );
    fs::write(paths.config(), r#"{"plans":{"1x":{"task_5h":90}}}"#).unwrap();
    assert!(
        preview("claude-sonnet-5-5-high", ModelGroup::ThirdParty)
            .selected
            .is_some()
    );
    fs::remove_dir_all(paths.home).unwrap();
}

#[path = "refresh_tests.rs"]
mod refresh_tests;
