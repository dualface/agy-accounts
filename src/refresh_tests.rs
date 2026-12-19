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
    assert_eq!(one, [2]);
    assert_eq!(print_usage(&paths, &one, true, true, true).unwrap(), 0);
    assert_eq!(
        usage::load(&paths, 2).unwrap().groups[0].buckets[0].remaining_fraction,
        Some(0.1)
    );
    let all = refresh_usage(&paths, None).unwrap();
    assert_eq!(all, [1, 2]);
    assert_eq!(print_usage(&paths, &all, true, true, false).unwrap(), 1);
    let failed = usage::load(&paths, 1).unwrap();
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
                refresh.finish(3, false);
            },
            &[3],
            Duration::from_secs(1),
        )
        .unwrap_err();
    assert!(err.to_string().contains("cannot record refreshed usage"));
}
