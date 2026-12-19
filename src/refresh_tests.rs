use super::*;
use crate::{print_usage, refresh_usage};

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
    let (entered, waiting) = std::sync::mpsc::sync_channel(0);
    let (resume, paused) = std::sync::mpsc::sync_channel(0);
    let paused = Mutex::new(paused);
    let td = TestDaemon::start(
        paths.clone(),
        Some(Arc::new(move |n| {
            if n == 2 {
                entered.send(()).unwrap();
                paused
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            Ok(full_groups(1.0, 1.0, 1.0, 1.0))
        })),
        ReservationBookSnap::default(),
        Duration::from_secs(5),
    );
    let client = paths.clone();
    let batch = thread::spawn(move || refresh_usage(&client, None));
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    // Hold the next background scan at clear_poll_wake until teardown. The
    // changed login would otherwise trigger a new poll while files are removed.
    let _guard = td.daemon.poll_wake.0.lock().unwrap();
    let first = paths.account(1).store;
    fs::write(first.join("replacement"), []).unwrap();
    fs::rename(
        first.join("replacement"),
        first.join(usage::UNIFIED_TOKEN_FILE),
    )
    .unwrap();
    resume.send(()).unwrap();
    let rows = batch.join().unwrap().unwrap();
    let stale = rows[0].1.as_ref().unwrap();
    assert!(!stale.ok);
    assert!(stale.groups.is_empty() && stale.last_success_at.is_none());
    assert!(stale.error.as_ref().unwrap().contains("retry refresh"));
    assert!(rows[1].1.as_ref().unwrap().ok);
    assert_eq!(print_usage(&paths, &rows, true, true, true).unwrap(), 1);
    fs::remove_dir_all(paths.home).unwrap();
}
