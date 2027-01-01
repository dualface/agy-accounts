use std::io::{BufRead, BufWriter, Read};

use super::*;
use crate::{print_usage, refresh_text, refresh_usage};

#[test]
fn explicit_refresh_ignores_fresh_cache_and_reports_each_account() {
    let paths = temp_paths("explicit");
    for n in 1..=2 {
        mark_logged_in(&paths, n);
        write_usage(&paths, &fresh_record(n, full_groups(0.6, 1.0, 0.7, 1.0)));
    }
    let polls = Arc::new(Mutex::new(Vec::new()));
    let calls = polls.clone();
    let _td = TestDaemon::start(
        paths.clone(),
        Some(Arc::new(move |n| {
            calls.lock().unwrap().push(n);
            if n == 1 {
                anyhow::bail!("test poll failed");
            }
            Ok(full_groups(0.1, 0.2, 0.3, 0.4))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    assert!(
        refresh_usage(&paths, Some(9))
            .unwrap_err()
            .to_string()
            .contains("not logged in")
    );
    let one = refresh_usage(&paths, Some(2)).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].0, 2);
    assert_eq!(print_usage(&paths, &one, true, true, true).unwrap(), 0);
    assert_eq!(
        usage::load(&paths, 2).unwrap().groups[0].buckets[0].remaining_fraction,
        Some(0.1)
    );
    let all = refresh_usage(&paths, None).unwrap();
    assert_eq!(all.iter().map(|row| row.0).collect::<Vec<_>>(), [1, 2]);
    // A newer successful write must not change this caller's failed result.
    let failed = usage::load(&paths, 1).unwrap();
    write_usage(&paths, &fresh_record(1, full_groups(1.0, 1.0, 1.0, 1.0)));
    assert_eq!(print_usage(&paths, &all, true, true, false).unwrap(), 1);
    assert!(!failed.ok);
    assert_eq!(failed.error.as_deref(), Some("test poll failed"));
    assert_eq!(*polls.lock().unwrap(), [2, 1, 2]);
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn text_refresh_flushes_progress_and_each_account_before_the_next_finishes() {
    let paths = temp_paths("progress");
    for n in 1..=2 {
        mark_logged_in(&paths, n);
    }
    alias::set(&paths, 1, "work").unwrap();
    let (release_poll, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |n| {
            gate.lock().unwrap().recv_timeout(Duration::from_secs(5))?;
            if n == 2 {
                anyhow::bail!("test poll failed");
            }
            Ok(full_groups(0.1, 0.2, 0.3, 0.4))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(5),
    );
    let server = Arc::clone(&td.daemon);
    let handler = thread::spawn(move || {
        server.serve_conn(crate::ipc::Stream::from_unix_stream(
            listener.accept().unwrap().0,
        ))
    });
    let poller = thread::spawn(move || usage::poll_pending_batch(&td.daemon));
    let (writer, reader) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let cli_paths = paths.clone();
    let cli = thread::spawn(move || refresh_text(&cli_paths, None, BufWriter::new(writer)));

    let mut output = BufReader::new(reader);
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "[1/2] Refreshing work (agy-1)...\n");
    release_poll.send(()).unwrap();

    let mut first_table = String::new();
    loop {
        line.clear();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        if line == "[2/2] Refreshing agy-2...\n" {
            break;
        }
        first_table.push_str(&line);
    }
    assert!(first_table.starts_with("ACCOUNT"));
    assert!(first_table.contains("10%"));
    assert!(first_table.ends_with("\n\n"));
    assert_eq!(first_table.matches("\n\n").count(), 1);
    release_poll.send(()).unwrap();

    let mut second_table = String::new();
    output.read_to_string(&mut second_table).unwrap();
    assert!(second_table.contains("test poll failed"));
    assert!(!second_table.ends_with("\n\n"));
    assert_eq!(cli.join().unwrap().unwrap(), 1);
    handler.join().unwrap().unwrap();
    poller.join().unwrap();
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn text_refresh_accepts_a_batch_from_an_older_daemon() {
    let paths = temp_paths("legacy");
    mark_logged_in(&paths, 1);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(|_| Ok(full_groups(0.1, 0.2, 0.3, 0.4)))),
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    let server = Arc::clone(&td.daemon);
    let poller = thread::spawn(move || usage::poll_pending_batch(&td.daemon));
    let handler = thread::spawn(move || {
        server
            .serve_conn(crate::ipc::Stream::from_unix_stream(
                listener.accept().unwrap().0,
            ))
            .unwrap();
        let record: usage::CachedRecord = serde_json::from_reader(
            File::open(server.paths.account(1).dir.join("usage.json")).unwrap(),
        )
        .unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let request: serde_json::Value = proto::recv(&mut reader).unwrap().unwrap();
        assert_eq!(
            request,
            serde_json::json!({"op": "refresh", "account": 1, "progress": true})
        );
        proto::send(
            &mut stream,
            &Response::Refreshed {
                records: vec![record],
            },
        )
        .unwrap();
    });
    refresh_usage(&paths, Some(1)).unwrap();
    let mut out = Vec::new();
    assert_eq!(refresh_text(&paths, Some(1), &mut out).unwrap(), 0);
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("ACCOUNT"));
    assert!(text.contains("agy-1"));
    assert!(text.contains("10%"));
    handler.join().unwrap();
    poller.join().unwrap();
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn login_change_invalidates_previous_quota_even_on_failed_refresh() {
    let paths = temp_paths("login");
    mark_logged_in(&paths, 1);
    write_usage(&paths, &fresh_record(1, full_groups(0.6, 1.0, 0.7, 1.0)));
    let cache = paths.account(1).dir.join("usage.json");
    File::options()
        .write(true)
        .open(cache)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    assert!(usage::load(&paths, 1).is_none());
    let _td = TestDaemon::start(
        paths.clone(),
        Some(Arc::new(|_| anyhow::bail!("test poll failed"))),
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    refresh_usage(&paths, Some(1)).unwrap();
    let rec = usage::load(&paths, 1).unwrap();
    assert!(!rec.ok);
    assert!(rec.groups.is_empty());
    assert!(rec.last_success_at.is_none());
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn refresh_does_not_report_cached_success_when_publication_fails() {
    let refresh = usage::RefreshCoordinator::new();
    let err = refresh
        .request_and_wait(
            || {
                assert_eq!(refresh.pop_pending(), Some(3));
                refresh.finish(3, Err(anyhow::anyhow!("write failed")));
            },
            &[3],
            Duration::from_secs(1),
        )
        .unwrap_err();
    assert!(err.to_string().contains("cannot record refreshed usage"));
}

#[test]
fn refresh_progress_reports_the_poll_already_in_flight_first() {
    let refresh = usage::RefreshCoordinator::new();
    refresh.begin_background(2);
    let (send, receive) = std::sync::mpsc::channel();

    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            refresh.request_with_progress(
                || {},
                &[1, 2],
                Duration::from_secs(3),
                |event| {
                    send.send(event)?;
                    Ok(())
                },
            )
        });
        let next_event = || receive.recv_timeout(Duration::from_secs(2)).unwrap();
        for (index, account) in [(1, 2), (2, 1)] {
            assert!(matches!(
                next_event(),
                usage::RefreshProgress::Started { account: n, index: i, total: 2 }
                    if n == account && i == index
            ));
            refresh.finish(account, Err(anyhow::anyhow!("test write failed")));
            let usage::RefreshProgress::Finished(Err(error)) = next_event() else {
                panic!("expected the current poll's result before the next progress event");
            };
            assert!(
                error
                    .to_string()
                    .contains(&format!("cannot record refreshed usage for agy-{account}"))
            );
            if account == 2 {
                assert_eq!(refresh.pop_pending(), Some(1));
            }
        }
        waiter.join().unwrap().unwrap();
    });
}

#[test]
fn in_flight_login_change_discards_quota_and_keeps_reservations() {
    let paths = temp_paths("switch");
    mark_logged_in(&paths, 1);
    write_usage(&paths, &fresh_record(1, full_groups(0.6, 1.0, 0.7, 1.0)));
    let mut book = ReservationBook::default();
    let id = book.reserve(1, ModelGroup::Gemini, 10.0, 100);
    book.bind_instance(id, 1);
    book.commit_for_instance(1, id);
    let store = paths.account(1).store;
    let td = TestDaemon::start(
        paths.clone(),
        Some(Arc::new(move |_| {
            // Simulate login replacing the file after the poll read the old login.
            fs::write(store.join("new"), []).unwrap();
            fs::rename(store.join("new"), store.join(usage::UNIFIED_TOKEN_FILE)).unwrap();
            Ok(full_groups(1.0, 1.0, 1.0, 1.0))
        })),
        book.snapshot_for_handover(),
        Duration::from_secs(2),
    );
    let result = refresh_usage(&paths, Some(1)).unwrap();
    assert_eq!(print_usage(&paths, &result, true, true, true).unwrap(), 1);
    let record = usage::load(&paths, 1).unwrap();
    assert!(!record.ok);
    assert!(record.error.unwrap().contains("login changed"));
    assert!(record.groups.is_empty());
    assert_eq!(td.daemon.reservations.lock().unwrap().len(), 1);
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn batch_rechecks_earlier_logins_after_the_last_poll() {
    let paths = temp_paths("batch");
    for n in 1..=2 {
        mark_logged_in(&paths, n);
        write_usage(&paths, &fresh_record(n, full_groups(0.6, 1.0, 0.7, 1.0)));
    }
    let first = paths.account(1).store;
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |n| {
            if n == 2 {
                fs::write(first.join("replacement"), []).unwrap();
                fs::rename(
                    first.join("replacement"),
                    first.join(usage::UNIFIED_TOKEN_FILE),
                )
                .unwrap();
            }
            Ok(full_groups(1.0, 1.0, 1.0, 1.0))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(2),
    );
    // Process just the requested batch. An automatic rescan of the replaced
    // login could otherwise start writing again while the fixture is removed.
    let server = Arc::clone(&td.daemon);
    let handler = thread::spawn(move || {
        server.serve_conn(crate::ipc::Stream::from_unix_stream(
            listener.accept().unwrap().0,
        ))
    });
    let poller = thread::spawn(move || usage::poll_pending_batch(&td.daemon));
    let rows = refresh_usage(&paths, None).unwrap();
    handler.join().unwrap().unwrap();
    poller.join().unwrap();
    let stale = rows[0].1.as_ref().unwrap();
    assert!(!stale.ok);
    assert!(stale.groups.is_empty() && stale.last_success_at.is_none());
    assert!(stale.error.as_ref().unwrap().contains("retry refresh"));
    assert!(rows[1].1.as_ref().unwrap().ok);
    assert_eq!(print_usage(&paths, &rows, true, true, true).unwrap(), 1);
    fs::remove_dir_all(paths.home).unwrap();
}

fn spawn_test_poller(
    daemon: Arc<Daemon>,
    listener: UnixListener,
    policy: usage::RetryPolicy,
) -> (thread::JoinHandle<()>, Arc<Daemon>) {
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
    let handle = thread::spawn(move || usage::poll_loop_with_policy(poll_d, policy));
    (handle, daemon)
}

fn stop_test_poller(daemon: &Daemon, handle: thread::JoinHandle<()>) {
    daemon
        .test_handover_stopped
        .store(true, std::sync::atomic::Ordering::SeqCst);
    daemon.wake_poller();
    handle.join().unwrap();
}

#[test]
fn inline_retry_recovers_urgent_refresh_and_publishes_once() {
    static INLINE: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(15)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(100),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &INLINE,
        backoff_delays: &[],
        round_gap: Duration::from_millis(20),
    };
    let paths = temp_paths("inline-ok");
    mark_logged_in(&paths, 1);
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 3 {
                anyhow::bail!(
                    r#"Eligibility check failed: Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF"#
                );
            }
            Ok(full_groups(0.5, 0.8, 0.9, 1.0))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let server = Arc::clone(&td.daemon);
    let handler = thread::spawn(move || {
        server.serve_conn(crate::ipc::Stream::from_unix_stream(
            listener.accept().unwrap().0,
        ))
    });
    let poller = thread::spawn(move || usage::poll_pending_batch_with_policy(&td.daemon, &policy));
    let rows = refresh_usage(&paths, Some(1)).unwrap();
    handler.join().unwrap().unwrap();
    poller.join().unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(rows[0].1.as_ref().unwrap().ok);
    assert!(usage::load(&paths, 1).unwrap().ok);
    let history = fs::read_to_string(paths.account(1).dir.join("usage-history.jsonl")).unwrap();
    assert_eq!(history.lines().count(), 1);
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn inline_retry_aborts_when_login_changes_during_network_failure() {
    static INLINE: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(15)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(100),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &INLINE,
        backoff_delays: &[],
        round_gap: Duration::from_millis(20),
    };
    let paths = temp_paths("inline-login");
    mark_logged_in(&paths, 1);
    write_usage(&paths, &fresh_record(1, full_groups(0.6, 1.0, 0.7, 1.0)));
    let store = paths.account(1).store;
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            fs::write(store.join("new"), b"tok2").unwrap();
            fs::rename(store.join("new"), store.join(usage::UNIFIED_TOKEN_FILE)).unwrap();
            anyhow::bail!(
                r#"Eligibility check failed: Get "https://www.googleapis.com/oauth2/v2/userinfo": EOF"#
            );
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let server = Arc::clone(&td.daemon);
    let handler = thread::spawn(move || {
        server.serve_conn(crate::ipc::Stream::from_unix_stream(
            listener.accept().unwrap().0,
        ))
    });
    let poller = thread::spawn(move || usage::poll_pending_batch_with_policy(&td.daemon, &policy));
    let rows = refresh_usage(&paths, Some(1)).unwrap();
    handler.join().unwrap().unwrap();
    poller.join().unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let rec = rows[0].1.as_ref().unwrap();
    assert!(!rec.ok);
    assert!(rec.error.as_deref().unwrap().contains("login changed"));
    assert!(rec.groups.is_empty());
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn poll_loop_retries_network_failure_with_backoff_and_exhausts_without_inline_stacking() {
    static INLINE: [Duration; 2] = [Duration::from_millis(5), Duration::from_millis(5)];
    static BACKOFF: [Duration; 2] = [Duration::from_millis(20), Duration::from_millis(30)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(50),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &INLINE,
        backoff_delays: &BACKOFF,
        round_gap: Duration::from_millis(20),
    };
    // Part 1: recovers on 2nd background retry (3 initial attempts + 2 background retries = 5).
    let paths = temp_paths("backoff-ok");
    mark_logged_in(&paths, 1);
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 5 {
                anyhow::bail!("retrieving quota summary: context deadline exceeded");
            }
            Ok(full_groups(0.4, 0.9, 0.5, 1.0))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller, daemon) = spawn_test_poller(Arc::clone(&td.daemon), listener, policy);
    assert!(wait_until(Duration::from_secs(2), || {
        usage::load(&paths, 1).is_some_and(|r| r.ok)
    }));
    assert_eq!(attempts.load(Ordering::SeqCst), 5);
    stop_test_poller(&daemon, poller);
    fs::remove_dir_all(paths.home).unwrap();

    // Part 2: persistent network failure stops after 3 initial + 2 background retries = 5
    // (does not spin or wait on extra inline retries during background backoff).
    let paths2 = temp_paths("backoff-exhaust");
    mark_logged_in(&paths2, 1);
    let attempts2 = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&attempts2);
    let (td2, listener2) = TestDaemon::prepare(
        paths2.clone(),
        Some(Arc::new(move |_| {
            calls2.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("timed out waiting for authentication");
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller2, daemon2) = spawn_test_poller(Arc::clone(&td2.daemon), listener2, policy);
    assert!(wait_until(Duration::from_secs(2), || {
        attempts2.load(Ordering::SeqCst) == 5
    }));
    thread::sleep(Duration::from_millis(120));
    assert_eq!(attempts2.load(Ordering::SeqCst), 5);
    stop_test_poller(&daemon2, poller2);
    fs::remove_dir_all(paths2.home).unwrap();
}

#[test]
fn urgent_refresh_wakes_poll_loop_during_backoff_and_clears_retry() {
    static BACKOFF: [Duration; 2] = [Duration::from_secs(60), Duration::from_secs(120)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(50),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &[],
        backoff_delays: &BACKOFF,
        round_gap: Duration::from_millis(20),
    };
    let paths = temp_paths("backoff-wake");
    mark_logged_in(&paths, 1);
    mark_logged_in(&paths, 2);
    // Account 2 is already fresh; account 1 has no record so the first round polls it and fails.
    write_usage(&paths, &fresh_record(2, full_groups(0.8, 0.9, 0.8, 0.9)));
    let a1_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&a1_calls);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |n| {
            if n == 1 && calls.fetch_add(1, Ordering::SeqCst) == 0 {
                anyhow::bail!(
                    r#"Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF"#
                );
            }
            Ok(full_groups(0.7, 0.8, 0.7, 0.8))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller, daemon) = spawn_test_poller(Arc::clone(&td.daemon), listener, policy);
    assert!(wait_until(Duration::from_secs(2), || {
        usage::load(&paths, 1).is_some_and(|r| !r.ok)
    }));
    // Now poll_loop is sleeping on the 60s backoff; urgent refresh must wake immediately.
    let started = Instant::now();
    let rows = refresh_usage(&paths, Some(1)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(rows[0].1.as_ref().unwrap().ok);
    assert!(usage::load(&paths, 1).unwrap().ok);
    stop_test_poller(&daemon, poller);
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn multi_account_round_runs_due_retry_during_gap_and_skips_non_network_retry() {
    static BACKOFF: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(50)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(50),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &[],
        backoff_delays: &BACKOFF,
        // Generous gap above backoff (25ms) + min_gap_window (70ms) so VM timer
        // jitter on macOS runners does not push account 1's retry past account 2.
        round_gap: Duration::from_millis(450),
    };
    let paths = temp_paths("gap-retry");
    for n in 1..=3 {
        mark_logged_in(&paths, n);
    }
    let events = Arc::new(Mutex::new(Vec::<u32>::new()));
    let ev = Arc::clone(&events);
    let a1_calls = Arc::new(AtomicUsize::new(0));
    let a1 = Arc::clone(&a1_calls);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |n| {
            ev.lock().unwrap().push(n);
            match n {
                1 if a1.fetch_add(1, Ordering::SeqCst) == 0 => {
                    anyhow::bail!(
                        r#"Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF"#
                    );
                }
                2 => anyhow::bail!("Please sign in to view account usage"),
                _ => Ok(full_groups(0.5, 0.5, 0.5, 0.5)),
            }
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller, daemon) = spawn_test_poller(Arc::clone(&td.daemon), listener, policy);
    assert!(wait_until(Duration::from_secs(5), || {
        usage::load(&paths, 3).is_some_and(|r| r.ok)
    }));
    // Wait past account 2's would-be retry window to confirm non-network errors do not retry.
    thread::sleep(Duration::from_millis(80));
    stop_test_poller(&daemon, poller);

    let seq = events.lock().unwrap().clone();
    // Account 1 fails, retries during the gap before account 2, then accounts 2 and 3 run.
    assert_eq!(seq, vec![1, 1, 2, 3]);
    assert!(usage::load(&paths, 1).unwrap().ok);
    assert!(!usage::load(&paths, 2).unwrap().ok);
    assert!(usage::load(&paths, 3).unwrap().ok);
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn background_retry_deduplicates_with_concurrent_refresh() {
    static BACKOFF: [Duration; 1] = [Duration::from_millis(20)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(50),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &[],
        backoff_delays: &BACKOFF,
        round_gap: Duration::from_millis(20),
    };
    let paths = temp_paths("retry-dedup");
    mark_logged_in(&paths, 1);
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let (retry_started_tx, retry_started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                anyhow::bail!(
                    r#"Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF"#
                );
            }
            let _ = retry_started_tx.send(());
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))?;
            Ok(full_groups(0.6, 0.7, 0.8, 0.9))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller, daemon) = spawn_test_poller(Arc::clone(&td.daemon), listener, policy);
    retry_started_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    // A concurrent refresh joins the in-flight background retry instead of running a 3rd poll.
    let cli_paths = paths.clone();
    let refresh_thread = thread::spawn(move || refresh_usage(&cli_paths, Some(1)));
    thread::sleep(Duration::from_millis(40));
    release_tx.send(()).unwrap();

    let rows = refresh_thread.join().unwrap().unwrap();
    assert!(rows[0].1.as_ref().unwrap().ok);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    stop_test_poller(&daemon, poller);
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn missing_agy_bin_with_503_path_does_not_retry_while_http_503_does() {
    static INLINE: [Duration; 2] = [Duration::from_millis(5), Duration::from_millis(5)];
    static BACKOFF: [Duration; 2] = [Duration::from_millis(20), Duration::from_millis(30)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(2),
        min_retry_budget: Duration::from_millis(50),
        finalize_margin: Duration::from_millis(20),
        inline_delays: &INLINE,
        backoff_delays: &BACKOFF,
        round_gap: Duration::from_millis(20),
    };

    // Local launcher failure with "503" in AGY_BIN path: exactly 1 poll, no backoff retry.
    let paths = temp_paths("local-503");
    mark_logged_in(&paths, 1);
    write_usage(&paths, &fresh_record(1, full_groups(0.5, 0.5, 0.5, 0.5)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        Some(Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("agy-accounts: AGY_BIN not found at /opt/agy-503/bin/agy");
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller, daemon) = spawn_test_poller(Arc::clone(&td.daemon), listener, policy);
    let rows = refresh_usage(&paths, Some(1)).unwrap();
    assert!(!rows[0].1.as_ref().unwrap().ok);
    thread::sleep(Duration::from_millis(80));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    stop_test_poller(&daemon, poller);
    fs::remove_dir_all(paths.home).unwrap();

    // Real HTTP/2.0 503 error triggers inline retries on urgent refresh and
    // schedules background backoff retries when it persists.
    let paths2 = temp_paths("http-503");
    mark_logged_in(&paths2, 1);
    write_usage(&paths2, &fresh_record(1, full_groups(0.5, 0.5, 0.5, 0.5)));
    let attempts2 = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&attempts2);
    let (td2, listener2) = TestDaemon::prepare(
        paths2.clone(),
        Some(Arc::new(move |_| {
            let n = calls2.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 4 {
                anyhow::bail!("HTTP/2.0 503");
            }
            Ok(full_groups(0.6, 0.7, 0.8, 0.9))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let (poller2, daemon2) = spawn_test_poller(Arc::clone(&td2.daemon), listener2, policy);
    let rows2 = refresh_usage(&paths2, Some(1)).unwrap();
    // Urgent refresh ran 1 initial + 2 inline retries = 3 attempts, then scheduled backoff retry #1.
    assert!(!rows2[0].1.as_ref().unwrap().ok);
    assert_eq!(attempts2.load(Ordering::SeqCst), 3);
    assert!(wait_until(Duration::from_secs(2), || {
        usage::load(&paths2, 1).is_some_and(|r| r.ok)
    }));
    assert_eq!(attempts2.load(Ordering::SeqCst), 4);
    stop_test_poller(&daemon2, poller2);
    fs::remove_dir_all(paths2.home).unwrap();
}

#[test]
fn unresponsive_child_finishes_within_poll_timeout_budget_without_inline_retry() {
    use std::process::{Command, Stdio};

    static INLINE: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(10)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_millis(450),
        min_retry_budget: Duration::from_millis(100),
        finalize_margin: Duration::from_millis(150),
        inline_delays: &INLINE,
        backoff_delays: &[],
        round_gap: Duration::from_millis(20),
    };
    let paths = temp_paths("child-bound");
    mark_logged_in(&paths, 1);
    let (td, _listener) = TestDaemon::prepare(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    let runner_d = Arc::clone(&td.daemon);
    let started = Instant::now();
    let result = td.daemon.refresh.request_and_wait(
        || {
            let acc = td.daemon.refresh.pop_pending().unwrap();
            usage::poll_one_with_runner(&td.daemon, acc, true, &policy, None, |_, deadline| {
                calls.fetch_add(1, Ordering::SeqCst);
                let mut cmd = Command::new("/bin/sleep");
                cmd.arg("30")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                usage::run_usage_command(&runner_d, cmd, deadline)
            });
        },
        &[1],
        Duration::from_secs(2),
    );
    let elapsed = started.elapsed();
    let records = result.unwrap();
    let rec = records[0].clone().into_refresh_result(&paths);
    assert!(!rec.ok);
    assert!(rec.error.as_deref().unwrap().contains("timed out"));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(
        elapsed <= policy.poll_timeout,
        "poll_one exceeded poll_timeout ({:?} > {:?})",
        elapsed,
        policy.poll_timeout
    );
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn gap_interleaved_slow_retry_defers_without_failure_or_slot_loss_and_advances_next_account() {
    use std::process::{Command, Stdio};

    // Account 1's subprocess takes 280ms to return valid JSON (longer than the ~170ms
    // remaining GAP window after the 80ms backoff + 50ms margin, shorter than 3s poll_timeout).
    // With only 1 backoff slot, if GAP preemption wrongly consumed that slot, account 1
    // would be exhausted and never recover after account 2 runs.
    static BACKOFF: [Duration; 1] = [Duration::from_millis(80)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(3),
        min_retry_budget: Duration::from_millis(80),
        finalize_margin: Duration::from_millis(50),
        inline_delays: &[],
        backoff_delays: &BACKOFF,
        round_gap: Duration::from_millis(300),
    };
    let paths = temp_paths("gap-defer");
    mark_logged_in(&paths, 1);
    mark_logged_in(&paths, 2);
    let (td, _listener) = TestDaemon::prepare(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(3),
    );
    let a1_calls = Arc::new(AtomicUsize::new(0));
    let a1_calls_r = Arc::clone(&a1_calls);
    let gap_deadline_seen = Arc::new(Mutex::new(None::<Instant>));
    let gap_deadline_r = Arc::clone(&gap_deadline_seen);
    let a2_started_at = Arc::new(Mutex::new(None::<Instant>));
    let a2_started_r = Arc::clone(&a2_started_at);
    let poll_d = Arc::clone(&td.daemon);
    let runner_d = Arc::clone(&td.daemon);
    let sample_json = r#"{"status":"SUCCESS","response":"x","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.8},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.9}]}]}}}"#;
    let sh_script = format!("sleep 0.28; printf '%s\\n' '{sample_json}'");
    let poller = thread::spawn(move || {
        usage::poll_loop_with_observer(
            poll_d,
            policy,
            move |acc, deadline| match acc {
                1 => {
                    let n = a1_calls_r.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        anyhow::bail!(
                            r#"Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF"#
                        );
                    }
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", &sh_script])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    usage::run_usage_command(&runner_d, cmd, deadline)
                }
                2 => {
                    *a2_started_r.lock().unwrap() = Some(Instant::now());
                    Ok(full_groups(0.5, 0.5, 0.5, 0.5))
                }
                _ => unreachable!(),
            },
            move |deadline| {
                let mut slot = gap_deadline_r.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(deadline);
                }
            },
        );
    });

    assert!(wait_until(Duration::from_secs(3), || {
        usage::load(&paths, 2).is_some_and(|r| r.ok)
            && usage::load(&paths, 1).is_some_and(|r| r.ok)
    }));
    stop_test_poller(&td.daemon, poller);

    let gap_deadline = gap_deadline_seen.lock().unwrap().unwrap();
    let a2_start = a2_started_at.lock().unwrap().unwrap();
    assert!(
        a2_start >= gap_deadline,
        "account 2 started before gap_deadline"
    );
    assert!(
        a2_start.saturating_duration_since(gap_deadline) <= Duration::from_millis(80),
        "account 2 started too late past gap_deadline: {:?}",
        a2_start.saturating_duration_since(gap_deadline)
    );
    // Attempt 1 failed with EOF, attempt 2 was deferred by GAP without publishing a timeout
    // failure or consuming the single retry slot, and attempt 3 succeeded with full budget.
    assert_eq!(a1_calls.load(Ordering::SeqCst), 3);
    let history = fs::read_to_string(paths.account(1).dir.join("usage-history.jsonl")).unwrap();
    assert_eq!(
        history.lines().count(),
        2,
        "GAP deferral must not publish a spurious timeout failure: {history}"
    );
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn gap_deferred_retry_with_joined_refresh_runs_after_next_account_without_slot_loss() {
    use std::process::{Command, Stdio};

    static BACKOFF: [Duration; 1] = [Duration::from_millis(80)];
    let policy = usage::RetryPolicy {
        poll_timeout: Duration::from_secs(3),
        min_retry_budget: Duration::from_millis(80),
        finalize_margin: Duration::from_millis(50),
        inline_delays: &[],
        backoff_delays: &BACKOFF,
        round_gap: Duration::from_millis(300),
    };
    let paths = temp_paths("gap-joined");
    mark_logged_in(&paths, 1);
    mark_logged_in(&paths, 2);
    let (td, listener) = TestDaemon::prepare(
        paths.clone(),
        None,
        ReservationBookSnap::default(),
        Duration::from_secs(5),
    );
    let accept_d = Arc::clone(&td.daemon);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let d = Arc::clone(&accept_d);
            thread::spawn(move || {
                let _ = d.serve_conn(crate::ipc::Stream::from_unix_stream(stream));
            });
        }
    });
    let a1_calls = Arc::new(AtomicUsize::new(0));
    let a1_calls_r = Arc::clone(&a1_calls);
    let gap_deadline_seen = Arc::new(Mutex::new(None::<Instant>));
    let gap_deadline_r = Arc::clone(&gap_deadline_seen);
    let a2_started_at = Arc::new(Mutex::new(None::<Instant>));
    let a2_started_r = Arc::clone(&a2_started_at);
    let (retry_started_tx, retry_started_rx) = std::sync::mpsc::channel();
    let poll_d = Arc::clone(&td.daemon);
    let runner_d = Arc::clone(&td.daemon);
    let sample_json = r#"{"status":"SUCCESS","response":"x","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.8},{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":0.9}]}]}}}"#;
    let sh_script = format!("sleep 0.28; printf '%s\\n' '{sample_json}'");
    let poller = thread::spawn(move || {
        usage::poll_loop_with_observer(
            poll_d,
            policy,
            move |acc, deadline| match acc {
                1 => {
                    let n = a1_calls_r.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        anyhow::bail!(
                            r#"Post "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist": EOF"#
                        );
                    }
                    if n == 2 {
                        let _ = retry_started_tx.send(());
                    }
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", &sh_script])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    usage::run_usage_command(&runner_d, cmd, deadline)
                }
                2 => {
                    *a2_started_r.lock().unwrap() = Some(Instant::now());
                    Ok(full_groups(0.5, 0.5, 0.5, 0.5))
                }
                _ => unreachable!(),
            },
            move |deadline| {
                let mut slot = gap_deadline_r.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(deadline);
                }
            },
        );
    });

    // Wait for account 1's GAP retry to start, then join it with an explicit refresh 1.
    retry_started_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let rows = refresh_usage(&paths, Some(1)).unwrap();
    assert!(rows[0].1.as_ref().unwrap().ok);
    assert!(usage::load(&paths, 2).is_some_and(|r| r.ok));
    stop_test_poller(&td.daemon, poller);

    let gap_deadline = gap_deadline_seen.lock().unwrap().unwrap();
    let a2_start = a2_started_at.lock().unwrap().unwrap();
    assert!(
        a2_start >= gap_deadline,
        "account 2 started before gap_deadline"
    );
    assert!(
        a2_start.saturating_duration_since(gap_deadline) <= Duration::from_millis(80),
        "account 2 was delayed past gap_deadline by deferred joined refresh: {:?}",
        a2_start.saturating_duration_since(gap_deadline)
    );
    assert_eq!(a1_calls.load(Ordering::SeqCst), 3);
    let history = fs::read_to_string(paths.account(1).dir.join("usage-history.jsonl")).unwrap();
    assert_eq!(
        history.lines().count(),
        2,
        "GAP deferral with joined waiter must not publish a spurious timeout failure: {history}"
    );
    fs::remove_dir_all(paths.home).unwrap();
}
