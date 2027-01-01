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
