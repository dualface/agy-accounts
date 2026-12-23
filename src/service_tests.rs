//! Stop daemons that run as separate processes, in the broken states that
//! `restart` has to recover from.
//!
//! Keep "run" and "usage" out of the test names here: the poll command spawned
//! by the usage tests passes both to this binary, where they select tests.

use std::process::{Child, Command, Stdio};

use super::*;
use crate::agyc_tests::{TestDaemon, paths_at, temp_paths};
use crate::log;
use crate::reservation::ReservationBookSnap;

const HOME: &str = "AGY_TEST_DAEMON_HOME";
const MODE: &str = "AGY_TEST_DAEMON_MODE";

/// Not a test: the daemon process, started by `FakeDaemon`. Its command line
/// is `<test binary> daemon ...`, which also selects it by name here.
#[test]
#[ignore = "helper process"]
fn daemon_process() {
    let Some(home) = std::env::var_os(HOME) else {
        return;
    };
    let mode = std::env::var(MODE).unwrap();
    let paths = paths_at(home.into());
    let snap = ReservationBookSnap::default();
    let (td, listener) = TestDaemon::prepare(paths.clone(), None, snap, Duration::from_secs(1));
    flock(
        &td.daemon.lock_fd,
        FlockOperation::NonBlockingLockExclusive,
    )
    .unwrap();
    #[cfg(target_os = "macos")]
    record_pid(&td.daemon.lock_fd).unwrap();
    if mode.contains("busy") {
        td.daemon.shared.register(2, 4242, "/work".into());
    }
    if mode.contains("poisoned") || mode.contains("log") {
        let d = std::sync::Arc::clone(&td.daemon);
        let poison = mode.contains("poisoned");
        let _ = thread::spawn(move || {
            let _setup = d.setup_lock.lock().unwrap();
            log!("account 4: unmounted");
            assert!(!poison);
        })
        .join();
    }
    if mode.contains("socketless") {
        fs::remove_file(paths.socket()).unwrap();
    }
    if mode.contains("stubborn") {
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    if !mode.contains("silent") {
        TestDaemon::spawn_loops(td.daemon, listener.try_clone().unwrap());
    }
    fs::write(paths.home.join("ready"), "").unwrap();
    loop {
        thread::park();
    }
}

struct FakeDaemon {
    paths: Paths,
    child: Child,
}

impl FakeDaemon {
    fn start(mode: &str) -> Self {
        let exe = std::env::current_exe().unwrap();
        Self::spawn(temp_paths("svc"), &exe, mode, Stdio::null())
    }

    fn spawn(paths: Paths, exe: &std::path::Path, mode: &str, log: Stdio) -> Self {
        let mut cmd = Command::new(exe);
        #[cfg(target_os = "macos")]
        std::os::unix::process::CommandExt::arg0(&mut cmd, "agy-accounts");
        let child = cmd
            .args(["daemon", "--ignored", "--nocapture"])
            .env(HOME, &paths.home)
            .env(MODE, mode)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut daemon = Self { paths, child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !daemon.paths.home.join("ready").exists() {
            assert!(daemon.running() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn pid(&self) -> Pid {
        Pid::from_child(&self.child)
    }

    fn refusal(&mut self) -> String {
        let e = stop(&self.paths, false).unwrap_err().to_string();
        assert!(self.running(), "{e}");
        e
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.paths.home);
    }
}

#[test]
fn responsive_process_stops_by_itself_and_only_refuses_for_sessions() {
    let idle = FakeDaemon::start("idle");
    assert_eq!(stop(&idle.paths, false).unwrap(), Stopped::Gracefully);
    assert_eq!(stop(&idle.paths, false).unwrap(), Stopped::NotRunning);

    let mut busy = FakeDaemon::start("busy");
    assert_eq!(
        busy.refusal(),
        "1 agy instance(s) still running (agy-2 pid 4242 cwd /work); use --force"
    );
    assert_eq!(stop(&busy.paths, true).unwrap(), Stopped::Gracefully);
}

#[test]
fn poisoned_setup_lock_is_recovered_without_force_when_idle() {
    let d = FakeDaemon::start("poisoned");
    assert_eq!(stop(&d.paths, false).unwrap(), Stopped::Killed(d.pid()));
    assert_eq!(stop(&d.paths, false).unwrap(), Stopped::NotRunning);
}

#[test]
fn poisoned_setup_lock_still_protects_active_sessions() {
    let mut d = FakeDaemon::start("poisoned busy");
    let e = d.refusal();
    assert!(e.contains("agy-2 pid 4242 cwd /work"), "{e}");
    assert!(e.contains("--force"), "{e}");
    assert_eq!(stop(&d.paths, true).unwrap(), Stopped::Killed(d.pid()));
}

#[test]
fn silent_process_needs_force_because_sessions_are_unknown() {
    let mut d = FakeDaemon::start("silent");
    let e = d.refusal();
    assert!(e.contains("cannot be checked"), "{e}");
    assert_eq!(stop(&d.paths, true).unwrap(), Stopped::Killed(d.pid()));
}

#[test]
fn process_without_socket_that_ignores_sigterm_is_found_and_killed() {
    let mut d = FakeDaemon::start("socketless stubborn");
    let e = d.refusal();
    assert!(e.contains("cannot be checked"), "{e}");
    assert_eq!(stop(&d.paths, true).unwrap(), Stopped::Killed(d.pid()));
}

#[test]
fn other_programs_holding_the_lock_are_not_signalled() {
    let paths = temp_paths("svc");
    let lock = fs::File::create(paths.lock()).unwrap();
    flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
    #[cfg(target_os = "macos")]
    record_pid(&lock).unwrap();
    // Reaching the assertion shows that this process was not signalled.
    let e = stop(&paths, true).unwrap_err().to_string();
    assert!(e.contains("cannot be identified"), "{e}");
    fs::remove_dir_all(paths.home).unwrap();
}

#[test]
fn another_program_with_the_same_arguments_is_not_signalled() {
    let paths = temp_paths("svc");
    let exe = paths.home.join("other-program");
    // Copied by another process, see `poll_command_spawns_after_own_image_is_deleted`.
    let copied = Command::new("cp")
        .arg(std::env::current_exe().unwrap())
        .arg(&exe)
        .status();
    assert!(copied.unwrap().success());
    let mut other = FakeDaemon::spawn(paths, &exe, "socketless", Stdio::null());
    let e = stop(&other.paths, true).unwrap_err().to_string();
    assert!(e.contains("cannot be identified"), "{e}");
    assert!(other.running());
}

#[test]
fn live_process_is_never_taken_for_gone_while_other_locks_change() {
    let mut d = FakeDaemon::start("silent");
    let stop_churn = std::sync::atomic::AtomicBool::new(false);
    thread::scope(|s| {
        for n in 0..2 {
            let path = d.paths.home.join(format!("other-{n}"));
            let done = &stop_churn;
            s.spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let f = fs::File::create(&path).unwrap();
                    flock(&f, FlockOperation::LockExclusive).unwrap();
                }
            });
        }
        let found = (0..300).all(|_| {
            matches!(holder(&d.paths), Ok(h @ Holder::Daemon(_))
                if !wait_gone(&d.paths, &h, Duration::ZERO).unwrap())
        });
        stop_churn.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(found);
    });
    assert!(d.running());
}

#[cfg(target_os = "linux")]
#[test]
fn full_disk_does_not_break_a_thread_that_logs_under_a_lock() {
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    let exe = std::env::current_exe().unwrap();
    let d = FakeDaemon::spawn(temp_paths("svc"), &exe, "log", full.into());
    assert_eq!(stop(&d.paths, false).unwrap(), Stopped::Gracefully);
}
