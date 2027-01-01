#![cfg(target_os = "windows")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agy_accounts::{ipc, paths::Paths, win_sec};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_agy-accounts");
const HUNG_HOME_ENV: &str = "AGY_WIN_TEST_HUNG_HOME";

static SEQ: AtomicUsize = AtomicUsize::new(0);

// Fake agy wrapper exercising --gemini_dir, AGY_CLI_FORCE_FILE_TOKEN_STORAGE,
// empty login probes, usage --json, shared conversations, settings/history
// edits, and -p prompt execution without requiring real credentials.
const FAKE_AGY_CMD: &str = concat!(
    "@echo off\r\n",
    "setlocal enabledelayedexpansion\r\n",
    "if /I not \"%AGY_CLI_FORCE_FILE_TOKEN_STORAGE%\"==\"true\" exit /b 91\r\n",
    "if not \"%~1\"==\"--gemini_dir\" exit /b 92\r\n",
    "set \"PROFILE=%~2\"\r\n",
    "shift\r\n",
    "shift\r\n",
    "if \"%~1\"==\"login\" (\r\n",
    "  if \"%~2\"==\"--status\" (\r\n",
    "    if exist \"%USERPROFILE%\\unexpected-login\" exit /b 0\r\n",
    "    echo Error: not signed in 1>&2\r\n",
    "    exit /b 1\r\n",
    "  )\r\n",
    ")\r\n",
    "if not \"%~1\"==\"--dangerously-skip-permissions\" exit /b 93\r\n",
    "shift\r\n",
    "if not \"%~1\"==\"--settings\" exit /b 94\r\n",
    "shift\r\n",
    "shift\r\n",
    "if \"%~1\"==\"--model\" (\r\n",
    "  shift\r\n",
    "  shift\r\n",
    ")\r\n",
    "cd /d \"%PROFILE%\\antigravity-cli\" || exit /b 95\r\n",
    "if \"%~1\"==\"--log-file\" (\r\n",
    "  echo {\"status\":\"SUCCESS\",\"command\":{\"name\":\"usage\",\"data\":{\"groups\":[{\"name\":\"Gemini Models\",\"buckets\":[{\"id\":\"gemini-weekly\",\"name\":\"Weekly\",\"window\":\"weekly\",\"remaining_fraction\":0.6,\"reset_time\":\"2027-01-05T00:00:00Z\"},{\"id\":\"gemini-5h\",\"name\":\"5h\",\"window\":\"5h\",\"remaining_fraction\":0.9,\"reset_time\":\"2027-01-01T15:00:00Z\"}]}]}}}\r\n",
    "  exit /b 0\r\n",
    ")\r\n",
    "if \"%~1\"==\"edit\" (\r\n",
    "  > \"conversations\\from-%AGY_ACCOUNT%.txt\" echo from-%AGY_ACCOUNT%\r\n",
    "  > settings.json echo {\"theme\":\"dark\",\"account%AGY_ACCOUNT%\":true}\r\n",
    "  >> history.jsonl echo hist-%AGY_ACCOUNT%\r\n",
    "  echo edited:%AGY_ACCOUNT%\r\n",
    "  exit /b 0\r\n",
    ")\r\n",
    "if \"%~1\"==\"edit-concurrent\" goto edit_concurrent\r\n",
    "if \"%~1\"==\"-p\" (\r\n",
    "  echo %AGY_ACCOUNT%:%~2\r\n",
    "  exit /b 0\r\n",
    ")\r\n",
    "exit /b 17\r\n",
    ":edit_concurrent\r\n",
    "> \"%USERPROFILE%\\ready-%AGY_ACCOUNT%\" echo ready\r\n",
    "set /a tries=0\r\n",
    ":wait_go\r\n",
    "if exist \"%USERPROFILE%\\go\" goto do_concurrent\r\n",
    "set /a tries+=1\r\n",
    "if !tries! GTR 20 exit /b 96\r\n",
    "ping -n 2 127.0.0.1 >nul\r\n",
    "goto wait_go\r\n",
    ":do_concurrent\r\n",
    "if \"%AGY_ACCOUNT%\"==\"1\" (\r\n",
    "  > settings.json echo {\"theme\":\"dark\",\"account1\":true}\r\n",
    ") else (\r\n",
    "  > settings.json echo {\"theme\":\"light\",\"account2\":true}\r\n",
    ")\r\n",
    ">> history.jsonl echo hist-%AGY_ACCOUNT%\r\n",
    "echo edited:%AGY_ACCOUNT%\r\n",
    "exit /b 0\r\n",
);

fn remove_tree_with_junctions(root: &Path) {
    match win_sec::file_identity(root) {
        Ok(Some(id)) if !id.is_reparse_point && id.is_dir => {}
        _ => return,
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(Some(id)) = win_sec::file_identity(&p) {
                if id.is_reparse_point && id.is_dir {
                    let _ = fs::remove_dir(&p);
                } else if id.is_dir {
                    remove_tree_with_junctions(&p);
                }
            }
        }
    }
    let _ = fs::remove_dir_all(root);
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    home: PathBuf,
    fake_agy: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "agy-win-it-{name}-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir(&home).unwrap();
        let fake_agy = home.join("fake-agy.cmd");
        fs::write(&fake_agy, FAKE_AGY_CMD).unwrap();
        let f = Self { home, fake_agy };
        f.ok(&["link", "--count", "2"]);
        f
    }

    fn cmd(&self, bin: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut c = Command::new(bin);
        c.env("USERPROFILE", &self.home)
            .env("HOME", &self.home)
            .env("AGY_BIN", &self.fake_agy)
            .env_remove("AGY_ACCOUNT")
            .env_remove("AGY_ACCOUNTS_NO_AUTOSTART")
            .current_dir(&self.home);
        c
    }

    fn entry(&self, name: &str) -> Command {
        self.cmd(self.home.join(".local").join("bin").join(name))
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.cmd(BIN).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "command {args:?} failed: status={:?}\nstdout={}\nstderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        out
    }

    fn store(&self, account: u32) -> PathBuf {
        self.home
            .join(".agy-accounts")
            .join(account.to_string())
            .join("gemini")
            .join("antigravity-cli")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.cmd(BIN).args(["stop", "--force"]).output();
        remove_tree_with_junctions(&self.home);
    }
}

#[test]
fn junction_shared_dirs_and_conflict_refusal() {
    let f = Fixture::new("junc");
    let out = f.entry("agy-1.exe").arg("edit").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "edited:1");

    // Conversation written inside account 1 traverses NTFS Junction into host dir.
    let host_conv = f
        .home
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversations")
        .join("from-1.txt");
    assert_eq!(fs::read_to_string(&host_conv).unwrap().trim(), "from-1");

    // invalid-state: plant an unexpected regular directory at account 2's shared entry.
    let bad_dir = f.store(2).join("conversations");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join("keep.txt"), b"preserve").unwrap();

    let blocked = f.entry("agy-2.exe").args(["-p", "hi"]).output().unwrap();
    assert!(!blocked.status.success(), "{blocked:?}");
    assert!(
        String::from_utf8_lossy(&blocked.stderr)
            .contains("refusing to replace unexpected profile entry"),
        "stderr={}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert_eq!(fs::read(bad_dir.join("keep.txt")).unwrap(), b"preserve");
}

#[test]
fn check_cli_rejects_managed_flags_and_leaked_login_probe() {
    let f = Fixture::new("probe");

    for flag in ["--gemini_dir", "--app_data_dir"] {
        let out = f
            .entry("agy-1.exe")
            .args([flag, r"C:\override", "-p", "hi"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("manages --gemini_dir"),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Simulate agy ignoring --gemini_dir and reporting signed-in on an empty profile.
    fs::write(f.home.join("unexpected-login"), b"").unwrap();
    let out = f.entry("agy-1.exe").args(["-p", "hi"]).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("empty login profile"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn daemon_lifecycle_start_status_restart_stop() {
    let f = Fixture::new("lifecycle");

    let started: Value = serde_json::from_slice(&f.ok(&["start", "--json"]).stdout).unwrap();
    assert_eq!(started["ok"], true);
    let pid1 = started["daemon_pid"].as_u64().unwrap();

    let status: Value = serde_json::from_slice(&f.ok(&["status", "--json"]).stdout).unwrap();
    assert_eq!(status["running"], true);
    assert_eq!(status["daemon_pid"], pid1);
    assert_eq!(status["handovers"], 0);

    let restarted: Value = serde_json::from_slice(&f.ok(&["restart", "--json"]).stdout).unwrap();
    assert_eq!(restarted["ok"], true);
    let pid2 = restarted["daemon_pid"].as_u64().unwrap();
    assert_ne!(pid1, pid2);

    let stopped: Value = serde_json::from_slice(&f.ok(&["stop", "--json"]).stdout).unwrap();
    assert_eq!(stopped["ok"], true);

    let after: Value = serde_json::from_slice(&f.ok(&["status", "--json"]).stdout).unwrap();
    assert_eq!(after["running"], false);
}

#[test]
fn multi_account_settings_and_history_merge() {
    let f = Fixture::new("merge");

    // Seed shared base files before both accounts launch concurrently so the
    // daemon snapshots the same base for each account and 3-way merges both edits.
    let host_cli = f.home.join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&host_cli).unwrap();
    fs::write(host_cli.join("settings.json"), "{\"theme\":\"light\"}\n").unwrap();
    fs::write(host_cli.join("history.jsonl"), "hist-0\n").unwrap();

    let c1 = f
        .entry("agy-1.exe")
        .arg("edit-concurrent")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let c2 = f
        .entry("agy-2.exe")
        .arg("edit-concurrent")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    while !(f.home.join("ready-1").exists() && f.home.join("ready-2").exists()) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for both accounts to prepare"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    fs::write(f.home.join("go"), b"go").unwrap();

    let o1 = c1.wait_with_output().unwrap();
    assert!(o1.status.success(), "{o1:?}");
    let o2 = c2.wait_with_output().unwrap();
    assert!(o2.status.success(), "{o2:?}");

    // Graceful stop flushes all profiles before exiting.
    f.ok(&["stop", "--json"]);

    let settings: Value =
        serde_json::from_slice(&fs::read(host_cli.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(settings["account1"], true);
    assert_eq!(settings["account2"], true);

    let history = fs::read_to_string(host_cli.join("history.jsonl")).unwrap();
    assert!(history.contains("hist-0"), "history={history:?}");
    assert!(history.contains("hist-1"), "history={history:?}");
    assert!(history.contains("hist-2"), "history={history:?}");
}

#[test]
fn link_creates_reuses_and_refuses_foreign_command() {
    let f = Fixture::new("link");
    let custom_dir = f.home.join("custom-bin");

    let out = f.ok(&[
        "link",
        "--count",
        "2",
        "--dir",
        custom_dir.to_str().unwrap(),
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["links"].as_array().unwrap().len(), 3);
    for name in ["agy-1.exe", "agy-2.exe", "agyc.exe"] {
        assert!(custom_dir.join(name).is_file(), "missing {name}");
    }

    // Re-running link is idempotent.
    f.ok(&["link", "--count", "2", "--dir", custom_dir.to_str().unwrap()]);

    // invalid-state: replace agyc.exe with a foreign command and remove agy-1.exe.
    fs::remove_file(custom_dir.join("agy-1.exe")).unwrap();
    fs::remove_file(custom_dir.join("agyc.exe")).unwrap();
    fs::write(custom_dir.join("agyc.exe"), b"foreign-launcher").unwrap();

    let conflict = f
        .cmd(BIN)
        .args(["link", "--count", "2", "--dir", custom_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("agyc.exe"));
    assert_eq!(
        fs::read(custom_dir.join("agyc.exe")).unwrap(),
        b"foreign-launcher"
    );
    assert!(!custom_dir.join("agy-1.exe").exists());
}

#[test]
fn agyc_auto_select_and_refresh_usage() {
    let f = Fixture::new("agyc");

    // Mark accounts 1 and 2 as logged in with different plans.
    for n in [1u32, 2u32] {
        let store = f.store(n);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("antigravity-oauth-token"), "dummy-token").unwrap();
    }
    f.ok(&["plan", "1", "5x"]);
    f.ok(&["plan", "2", "20x"]);

    // Refresh both accounts through the live daemon + fake agy.
    let refreshed: Value = serde_json::from_slice(&f.ok(&["refresh", "--json"]).stdout).unwrap();
    let accs = refreshed["accounts"].as_array().unwrap();
    assert_eq!(accs.len(), 2);
    assert_eq!(accs[0]["usage"]["ok"], true);
    assert_eq!(accs[1]["usage"]["ok"], true);

    // usage --json reports cached records and plans.
    let usage: Value = serde_json::from_slice(&f.ok(&["usage", "--json"]).stdout).unwrap();
    assert_eq!(usage["accounts"].as_array().unwrap().len(), 2);

    // agyc selects an eligible account and forwards prompt to fake agy.
    let launch = f
        .entry("agyc.exe")
        .args(["--model", "gemini-4-neon-high", "-p", "hello-win"])
        .output()
        .unwrap();
    assert!(
        launch.status.success(),
        "agyc failed: stdout={} stderr={}",
        String::from_utf8_lossy(&launch.stdout),
        String::from_utf8_lossy(&launch.stderr)
    );
    let out = String::from_utf8_lossy(&launch.stdout);
    assert!(
        out.trim() == "1:hello-win" || out.trim() == "2:hello-win",
        "unexpected agyc output: {out:?}"
    );
}

/// Helper process spawned under an `agy-99.exe` copy of this test binary so
/// `service::Process::locate` recognizes it as a wedged daemon belonging to
/// the current user.
#[test]
#[ignore = "helper process for stop_terminates_unresponsive_daemon_on_timeout"]
fn hung_daemon_helper() {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let Some(home) = std::env::var_os(HUNG_HOME_ENV) else {
        return;
    };
    let paths = Paths::from_home(PathBuf::from(home)).unwrap();
    fs::create_dir_all(&paths.runtime).unwrap();

    let mut lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(paths.lock())
        .unwrap();
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = 0x0001_0000;
    let ok = unsafe {
        LockFileEx(
            lock.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    assert_ne!(ok, 0, "failed to acquire daemon lock");
    lock.set_len(0).unwrap();
    lock.seek(SeekFrom::Start(0)).unwrap();
    lock.write_all(std::process::id().to_string().as_bytes())
        .unwrap();
    lock.flush().unwrap();

    // Bind pipe (publishing daemon.pipe) and intentionally never accept(),
    // simulating a wedged daemon that never replies to Stop/Status.
    let _listener = ipc::bind(&paths).unwrap();
    fs::write(paths.home.join("hung-ready"), b"").unwrap();
    loop {
        std::thread::park();
    }
}

#[test]
fn stop_terminates_unresponsive_daemon_on_timeout() {
    let f = Fixture::new("hung");
    // Copy this test binary to agy-99.exe so `service::is_daemon_win` identifies it.
    let fake_daemon_exe = f.home.join("agy-99.exe");
    fs::copy(std::env::current_exe().unwrap(), &fake_daemon_exe).unwrap();

    let mut child = ChildGuard(
        Command::new(&fake_daemon_exe)
            .args(["--exact", "hung_daemon_helper", "--ignored"])
            .env(HUNG_HOME_ENV, &f.home)
            .env("USERPROFILE", &f.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let hung_pid = child.0.id();

    let ready = f.home.join("hung-ready");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "hung helper exited early"
        );
        assert!(Instant::now() < deadline, "timed out waiting for hung helper");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Without --force, stop must refuse because running sessions cannot be checked.
    let refused = f.cmd(BIN).args(["stop", "--json"]).output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let refused_json: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused_json["ok"], false);
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "hung helper must still be alive"
    );

    // With --force, stop times out waiting for reply and terminates the wedged daemon.
    let killed = f
        .cmd(BIN)
        .args(["stop", "--force", "--json"])
        .output()
        .unwrap();
    assert!(killed.status.success(), "{killed:?}");
    let killed_json: Value = serde_json::from_slice(&killed.stdout).unwrap();
    assert_eq!(killed_json["ok"], true);
    assert!(
        killed_json["message"]
            .as_str()
            .unwrap_or_default()
            .contains(&hung_pid.to_string()),
        "unexpected stop message: {killed_json}"
    );

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if child.0.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= exit_deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(exited, "hung daemon process should have been terminated");
}
