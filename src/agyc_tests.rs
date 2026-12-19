//! End-to-end tests for `agyc`, daemon atomic reservations, on-demand refresh,
//! handover state continuity, manual `agy-N` regression, and CLI subcommands.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::BufReader;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;

use crate::alias;
use crate::daemon::{Daemon, TestPoller};
use crate::launcher::{self, AcquireOutcome};
use crate::model::{ModelGroup, ResolvedModel};
use crate::paths::Paths;
use crate::plan;
use crate::proto::{self, Request, Response};
use crate::reservation::{ReservationBook, ReservationBookSnap};
use crate::shared::Shared;
use crate::usage::{self, Bucket, Group, Record};

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_paths(tag: &str) -> Paths {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!(
        "agyc-it-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&home);
    let root = home.join(".agy-accounts");
    let runtime = root.join("run");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    Paths {
        real_gemini: home.join(".gemini"),
        real: home.join(".gemini/antigravity-cli"),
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

fn full_groups(g_w: f64, g_5h: f64, tp_w: f64, tp_5h: f64) -> Vec<Group> {
    let future_w = Timestamp::from_second(Timestamp::now().as_second() + 4 * 86400)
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
                    remaining_fraction: g_w,
                    reset_time: Some(future_w.clone()),
                },
                Bucket {
                    id: "gemini-5h".into(),
                    name: "5h".into(),
                    window: "5h".into(),
                    remaining_fraction: g_5h,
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
                    remaining_fraction: tp_w,
                    reset_time: Some(future_w),
                },
                Bucket {
                    id: "3p-5h".into(),
                    name: "5h".into(),
                    window: "5h".into(),
                    remaining_fraction: tp_5h,
                    reset_time: Some(future_5h),
                },
            ],
        },
    ]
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

struct TestDaemon {
    daemon: Arc<Daemon>,
    paths: Paths,
}

impl TestDaemon {
    fn start(
        paths: Paths,
        poller: Option<TestPoller>,
        res_snap: ReservationBookSnap,
        refresh_timeout: Duration,
    ) -> Self {
        let sock = paths.socket();
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let lock = File::create(paths.lock()).unwrap();
        let daemon = Arc::new(Daemon {
            shared: Arc::new(Shared::new(paths.real.clone())),
            paths: paths.clone(),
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
        });
        let accept_d = Arc::clone(&daemon);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let d = Arc::clone(&accept_d);
                thread::spawn(move || {
                    let _ = d.serve_conn(stream);
                });
            }
        });
        let poll_d = Arc::clone(&daemon);
        thread::spawn(move || usage::poll_loop(poll_d));
        Self { daemon, paths }
    }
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

    // Preview does not reserve.
    let preview =
        launcher::preview_select(&paths, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
            .unwrap();
    assert_eq!(preview.selected.as_ref().map(|s| s.account), Some(1));
    assert!(td.daemon.reservations.lock().unwrap().is_empty());

    // 6 concurrent Gemini launches against 32% 5h (task_5h = 10%): at most 3 accepted.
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

    // Claude/GPT (3p) is independent of Gemini reservations on the same account.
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
    // 15% 5h allows only 1 launch at 10% task_5h.
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.15, 0.5, 0.5)));
    fs::write(
        paths.real.join("settings.json"),
        r#"{"model":"Gemini 4 Neon (XHigh)"}"#,
    )
    .unwrap();

    // Fake agy script: echoes JSON to stdout and records received argv.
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
    // Helper shim mimics agy-mount: strips `<account> <pid>`, execs `<agy> <args...>`.
    let fake_helper = paths.home.join("fake-helper.sh");
    write_executable(
        &fake_helper,
        "#!/bin/sh\nshift 2\nexec \"$@\"\n",
    );

    let td = TestDaemon::start(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );

    // 1) Spawn failure releases reservation immediately.
    let missing_helper = paths.home.join("does-not-exist-helper");
    let mut err_buf = Vec::new();
    let res = launcher::run_auto_with_helper(
        &paths,
        vec![OsString::from("-c")],
        missing_helper.to_str().unwrap(),
        &fake_agy,
        false,
        true,
        &mut err_buf,
    );
    assert!(res.is_err());
    assert!(wait_until(Duration::from_secs(2), || {
        td.daemon.reservations.lock().unwrap().is_empty()
    }));

    // 2) Non-interactive launch succeeds with clean stdout/stderr, forwards args,
    //    and retains reservation after normal exit.
    let mut err_buf = Vec::new();
    let code = launcher::run_auto_with_helper(
        &paths,
        vec![
            OsString::from("-p"),
            OsString::from("hello"),
            OsString::from("--output-format"),
            OsString::from("json"),
            OsString::from("--model"),
            OsString::from("gemini-4-neon-high"),
        ],
        fake_helper.to_str().unwrap(),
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

    // Reservation retained after normal exit, so a second launch on 15% 5h fails.
    assert_eq!(td.daemon.reservations.lock().unwrap().len(), 1);
    let mut err_buf2 = Vec::new();
    let code2 = launcher::run_auto_with_helper(
        &paths,
        vec![OsString::from("-c")],
        fake_helper.to_str().unwrap(),
        &fake_agy,
        false,
        true,
        &mut err_buf2,
    )
    .unwrap();
    assert_eq!(code2, 1);
    let err_text = String::from_utf8(err_buf2).unwrap();
    assert!(err_text.contains("estimated earliest recovery"));

    // 3) Interactive launch prints one concise line to stderr and propagates exit code.
    let exit42_agy = bin_dir.join("agy-exit42");
    write_executable(&exit42_agy, "#!/bin/sh\nexit 42\n");
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.5, 0.5, 0.5)));
    let mut interactive_err = Vec::new();
    let code3 = launcher::run_auto_with_helper(
        &paths,
        vec![OsString::from("-c")],
        fake_helper.to_str().unwrap(),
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
    let manual_code = launcher::run_with_helper(
        &paths,
        2,
        vec![OsString::from("-c")],
        fake_helper.to_str().unwrap(),
        &exit42_agy,
    )
    .unwrap();
    assert_eq!(manual_code, 42);

    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn refresh_deduplicates_handles_failure_and_preserves_in_flight_reservations() {
    let paths = temp_paths("refresh-interleave");
    mark_logged_in(&paths, 1);
    plan::set(&paths, 1, "20x").unwrap();

    // Start with stale (>20m) snapshot so on-demand refresh is triggered.
    let old_ts = Timestamp::from_second(Timestamp::now().as_second() - 25 * 60)
        .unwrap()
        .to_string();
    write_usage(
        &paths,
        &Record {
            account: 1,
            polled_at: old_ts.clone(),
            ok: true,
            error: None,
            last_success_at: Some(old_ts),
            groups: full_groups(0.5, 0.5, 0.5, 0.5),
        },
    );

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
        // Return ONLY Gemini buckets so 3p reservation is uncovered and preserved!
        let mut groups = full_groups(0.6, 0.4, 0.6, 0.4);
        groups.truncate(1);
        Ok(groups)
    });

    // Seed pre-existing committed reservations: 10% Gemini + 10% 3p.
    let mut init_book = ReservationBook::default();
    let pre_g = init_book.reserve(1, ModelGroup::Gemini, 10.0, 100);
    init_book.bind_instance(pre_g, 1);
    init_book.commit_for_instance(1, pre_g);
    let pre_tp = init_book.reserve(1, ModelGroup::ThirdParty, 10.0, 101);
    init_book.bind_instance(pre_tp, 2);
    init_book.commit_for_instance(2, pre_tp);

    let td = TestDaemon::start(
        paths.clone(),
        Some(poller),
        init_book.snapshot(),
        Duration::from_secs(5),
    );

    // Trigger 2 concurrent previews -> both coalesce onto 1 poll.
    let p1 = paths.clone();
    let t1 = thread::spawn(move || {
        launcher::preview_select(&p1, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
    });
    let p2 = paths.clone();
    let t2 = thread::spawn(move || {
        launcher::preview_select(&p2, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
    });

    // Wait until poll is in-flight, then add a new Gemini reservation DURING the poll.
    {
        let guard = poll_started.0.lock().unwrap();
        let _ = poll_started
            .1
            .wait_timeout_while(guard, Duration::from_secs(3), |s| !*s)
            .unwrap();
    }
    let during_g = td
        .daemon
        .reservations
        .lock()
        .unwrap()
        .reserve(1, ModelGroup::Gemini, 10.0, 500);
    td.daemon
        .reservations
        .lock()
        .unwrap()
        .bind_instance(during_g, 3);
    td.daemon
        .reservations
        .lock()
        .unwrap()
        .commit_for_instance(3, during_g);

    // Release poll to succeed (Gemini-only response).
    {
        let mut r = poll_release.0.lock().unwrap();
        *r = true;
        poll_release.1.notify_all();
    }
    let r1 = t1.join().unwrap().unwrap();
    let r2 = t2.join().unwrap().unwrap();
    assert_eq!(r1.selected.as_ref().map(|s| s.account), Some(1));
    assert_eq!(r2.selected.as_ref().map(|s| s.account), Some(1));
    assert_eq!(poll_calls.load(Ordering::SeqCst), 1, "concurrent refreshes must coalesce");

    // Pre-boundary Gemini cleared, during-poll Gemini kept (10%), uncovered 3p kept (10%).
    {
        let book = td.daemon.reservations.lock().unwrap();
        assert!((book.reserved_pct(1, ModelGroup::Gemini) - 10.0).abs() < 1e-9);
        assert!((book.reserved_pct(1, ModelGroup::ThirdParty) - 10.0).abs() < 1e-9);
    }

    // Now simulate a failed poll: reservations MUST be preserved.
    let boundary = td.daemon.reservations.lock().unwrap().snapshot_boundary();
    usage::publish_poll_result(&td.daemon, 1, boundary, Err(anyhow::anyhow!("boom"))).unwrap();
    {
        let book = td.daemon.reservations.lock().unwrap();
        assert!((book.reserved_pct(1, ModelGroup::Gemini) - 10.0).abs() < 1e-9);
        assert!((book.reserved_pct(1, ModelGroup::ThirdParty) - 10.0).abs() < 1e-9);
    }
    // Failed latest poll excludes the account.
    let failed_preview =
        launcher::preview_select(&paths, &resolved("gemini-4-neon-high", ModelGroup::Gemini))
            .unwrap();
    assert!(failed_preview.selected.is_none());

    fs::remove_dir_all(&paths.home).unwrap();
}

#[test]
fn handover_retains_reservations_for_subsequent_allocations() {
    let paths = temp_paths("handover");
    mark_logged_in(&paths, 1);
    plan::set(&paths, 1, "20x").unwrap();
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.32, 0.5, 0.5)));

    let td1 = TestDaemon::start(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    // Reserve 2 of 3 slots on Daemon 1.
    let mut conns = Vec::new();
    for _ in 0..2 {
        let AcquireOutcome::Acquired(mut s) = launcher::acquire(
            &paths,
            &resolved("gemini-4-neon-high", ModelGroup::Gemini),
            &paths.home,
        )
        .unwrap()
        else {
            panic!("expected acquire to succeed");
        };
        proto::send(
            &mut s.conn.0,
            &Request::CommitReservation {
                reservation_id: s.reservation_id,
            },
        )
        .unwrap();
        conns.push(s);
    }
    assert!(wait_until(Duration::from_secs(2), || {
        td1.daemon
            .reservations
            .lock()
            .unwrap()
            .snapshot()
            .reservations
            .iter()
            .all(|r| r.committed)
    }));

    // Simulate handover snapshot transfer into Daemon 2 on a fresh socket path.
    let snap_bytes = serde_json::to_vec(&td1.daemon.reservations.lock().unwrap().snapshot()).unwrap();
    let restored_snap: ReservationBookSnap = serde_json::from_slice(&snap_bytes).unwrap();
    let mut paths2 = paths.clone();
    paths2.runtime = paths.root.join("run2");
    fs::create_dir_all(&paths2.runtime).unwrap();
    let _td2 = TestDaemon::start(paths2.clone(), None, restored_snap, Duration::from_secs(2));

    // Daemon 2 allows exactly 1 more allocation (3rd total), then rejects the 4th.
    let third = launcher::acquire(
        &paths2,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths2.home,
    )
    .unwrap();
    assert!(matches!(third, AcquireOutcome::Acquired(_)));

    let fourth = launcher::acquire(
        &paths2,
        &resolved("gemini-4-neon-high", ModelGroup::Gemini),
        &paths2.home,
    )
    .unwrap();
    assert!(matches!(fourth, AcquireOutcome::Failed(_)));

    // Dropping the uncommitted `third` connection releases its reservation on Daemon 2.
    drop(third);
    assert!(wait_until(Duration::from_secs(2), || {
        _td2.daemon.reservations.lock().unwrap().len() == 2
    }));

    drop(conns);
    fs::remove_dir_all(&paths.home).unwrap();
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
