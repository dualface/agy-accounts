#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_agy-accounts");

// The executable exercises real argv[0] links, daemon autostart and background
// polling. No installed agy, keychain entry or user HOME is needed.
const FAKE_AGY: &str = r#"#!/bin/sh
set -eu
test "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" = true
test "$1" = --gemini_dir
profile=$2
shift 2
if [ "$1" = login ] && [ "$2" = --status ]; then
    test ! -e "$HOME/unexpected-login" || exit 0
    echo "Error: not signed in" >&2
    exit 1
fi
test "$profile" = "$HOME/.agy-accounts/$AGY_ACCOUNT/gemini"
test "$1" = --dangerously-skip-permissions
test "$2" = --settings
shift 3
if [ "$1" = --model ]; then shift 2; fi
cd "$profile/antigravity-cli"
case "$1" in
    --log-file)
        test "$3" = usage
        if [ -e "$HOME/hold-poll" ]; then
            touch "$HOME/polling"
            while [ ! -e "$HOME/go" ]; do sleep 0.05; done
        fi
        echo '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.5},{"id":"gemini-5h","window":"5h","remaining_fraction":0.9}]}]}}}'
        ;;
    edit)
        echo "from $AGY_ACCOUNT" > "conversations/$AGY_ACCOUNT"
        touch "$HOME/ready-$AGY_ACCOUNT"
        while [ ! -e "$HOME/go" ]; do sleep 0.05; done
        echo "{\"theme\":\"dark\",\"account$AGY_ACCOUNT\":true}" > settings.tmp
        mv settings.tmp settings.json
        echo "$AGY_ACCOUNT" >> history.jsonl
        ;;
    -c)
        # The fixture has just one conversation. -c does not take its ID.
        test "$#" = 3
        test "$2" = -p
        printf '%s:%s:%s\n' "$AGY_ACCOUNT" "$(cat conversations/*)" "$3"
        ;;
    -p)
        printf '%s:%s\n' "$AGY_ACCOUNT" "$2"
        ;;
    *) exit 17 ;;
esac
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        // The system temp path can exceed sockaddr_un.sun_path on Darwin.
        let home = PathBuf::from(format!(
            "/private/tmp/agy test {}-{name}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        let exe = home.join("fake agy");
        fs::write(&exe, FAKE_AGY).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self(home);
        fixture.ok(&["link", "--count", "2"]);
        fixture
    }

    fn cmd(&self, bin: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(bin);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.0)
            .env("AGY_BIN", self.0.join("fake agy"))
            .current_dir(&self.0);
        command
    }

    fn entry(&self, name: &str) -> Command {
        self.cmd(self.0.join(".local/bin").join(name).to_str().unwrap())
    }

    fn ok(&self, args: &[&str]) -> Output {
        let output = self.cmd(BIN).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        output
    }

    fn store(&self, n: u32) -> PathBuf {
        self.0
            .join(format!(".agy-accounts/{n}/gemini/antigravity-cli"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::write(self.0.join("go"), "");
        let _ = self.cmd(BIN).args(["stop", "--force"]).output();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait_for(mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for daemon");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn cold_start_waits_for_the_launcher_and_opens_one_private_log() {
    let f = Fixture::new("startup");
    let root = f.0.join(".agy-accounts");
    fs::create_dir(&root).unwrap();
    let log = root.join("daemon.log");
    // Simulate a launcher stalled before creating the log or socket. Other
    // clients must time out without racing it to create the log.
    let lock = fs::File::open(&root).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let out = f.entry("agy-1").args(["-p", "blocked"]).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("waiting for daemon startup"));
    assert!(!log.exists());
    drop(lock);

    let mut children = Vec::new();
    for n in [1, 2, 1, 2] {
        children.push((
            n,
            f.entry(&format!("agy-{n}"))
                .args(["-p", "ready"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        ));
    }
    for (n, child) in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, format!("{n}:ready\n").as_bytes());
    }
    assert_eq!(
        fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(log)
            .unwrap()
            .matches("daemon started (pid ")
            .count(),
        1
    );
}

#[test]
fn concurrent_links_share_only_selected_paths_and_merge_independent_changes() {
    let f = Fixture::new("merge");
    let real = f.0.join(".gemini/antigravity-cli");
    fs::create_dir_all(&real).unwrap();
    let settings = real.join("settings.json");
    fs::write(&settings, r#"{"theme":"dark"}"#).unwrap();
    let mut first = f.entry("agy-1").arg("edit").spawn().unwrap();
    let mut second = f.entry("agy-2").arg("edit").spawn().unwrap();
    wait_for(|| f.0.join("ready-1").exists() && f.0.join("ready-2").exists());
    let status: Value = serde_json::from_slice(&f.ok(&["status", "--json"]).stdout).unwrap();
    assert_eq!(status["accounts"].as_array().unwrap().len(), 2);
    for n in [1, 2] {
        let local = f.store(n);
        assert!(real.join(format!("conversations/{n}")).exists());
        assert!(!local.join("daemon").is_symlink());
        assert!(!local.join("settings.json").is_symlink());
        assert_eq!(
            fs::metadata(&local).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    fs::write(settings.clone(), r#"{"theme":"light"}"#).unwrap();
    fs::write(f.0.join("go"), "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    wait_for(|| {
        let v: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        let history = fs::read_to_string(real.join("history.jsonl")).unwrap_or_default();
        v == json!({"theme":"light","account1":true,"account2":true})
            && matches!(history.as_str(), "1\n2\n" | "2\n1\n")
    });
    f.ok(&["run", "1", "--", "-p", "next"]);
    assert_eq!(
        fs::read(f.store(1).join("settings.json")).unwrap(),
        fs::read(settings).unwrap()
    );
}

#[test]
fn config_links_survive_agy_migration_and_repeated_launches() {
    let f = Fixture::new("migration");
    let legacy = f.0.join(".gemini/antigravity-cli/plugins");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("keep"), "installed").unwrap();
    f.ok(&["run", "1", "--", "-p", "before"]);
    let shared = f.0.join(".gemini/config");
    let local = f.store(1).join("plugins");
    // Mirror agy's migration of the old CLI entry on its first usage query.
    fs::rename(&local, shared.join("plugins")).unwrap();
    symlink(f.0.join(".agy-accounts/1/gemini/config/plugins"), &local).unwrap();
    for n in [1, 2] {
        f.ok(&["run", &n.to_string(), "--", "-p", "after"]);
        assert_eq!(
            fs::read(f.store(n).join("plugins/keep")).unwrap(),
            b"installed"
        );
        for name in ["agents", "skills", "workflows"] {
            assert_eq!(
                fs::canonicalize(f.store(n).join(name)).unwrap(),
                fs::canonicalize(shared.join(name)).unwrap()
            );
        }
    }
    fs::remove_file(shared.join("plugins")).unwrap();
    symlink(f.store(1).join("daemon"), shared.join("plugins")).unwrap();
    let out = f.entry("agy-1").args(["-p", "reject"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected shared config link"));
}

#[test]
fn existing_profiles_follow_config_migrated_by_standalone_agy() {
    let f = Fixture::new("standalone");
    let legacy = f.0.join(".gemini/antigravity-cli");
    let shared = f.0.join(".gemini/config");
    let names = ["plugins", "agents", "skills", "workflows"];
    for name in names {
        fs::create_dir_all(legacy.join(name)).unwrap();
    }
    f.ok(&["run", "1", "--", "-p", "old"]);
    // Standalone agy moves the host directory, leaving the profile untouched.
    fs::rename(legacy.join("plugins"), shared.join("plugins")).unwrap();
    symlink(shared.join("plugins"), legacy.join("plugins")).unwrap();
    // Other accounts can have old links to empty or already removed directories.
    for name in ["agents", "skills", "workflows"] {
        fs::create_dir(shared.join(name)).unwrap();
    }
    fs::remove_dir(legacy.join("skills")).unwrap();
    for name in names {
        fs::write(shared.join(name).join("keep"), name).unwrap();
    }
    for n in [1, 2, 1] {
        f.ok(&["run", &n.to_string(), "--", "-p", "new"]);
        for name in names {
            let local = f.store(n).join(name);
            assert_eq!(fs::canonicalize(&local).unwrap(), shared.join(name));
            assert_eq!(fs::read_to_string(local.join("keep")).unwrap(), name);
        }
    }
    assert_eq!(
        fs::read_link(legacy.join("plugins")).unwrap(),
        shared.join("plugins")
    );
    assert!(legacy.join("agents").is_dir());
    assert!(!legacy.join("skills").exists());
}

#[test]
fn config_migration_preserves_conflicting_content_and_unexpected_links() {
    let f = Fixture::new("conflict");
    let legacy = f.0.join(".gemini/antigravity-cli/plugins");
    let shared = f.0.join(".gemini/config/plugins");
    let local = f.store(1).join("plugins");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("keep"), "old").unwrap();
    f.ok(&["run", "1", "--", "-p", "init"]);
    fs::create_dir(&shared).unwrap();
    fs::write(shared.join("keep"), "new").unwrap();
    let launch = || f.entry("agy-1").args(["-p", "reject"]).output().unwrap();
    let out = launch();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("conflicting config directories"));
    assert_eq!(fs::read_link(&local).unwrap(), legacy);
    assert_eq!(fs::read(legacy.join("keep")).unwrap(), b"old");
    assert_eq!(fs::read(shared.join("keep")).unwrap(), b"new");

    fs::rename(&legacy, f.0.join("backup")).unwrap();
    symlink(f.store(1).join("daemon"), &legacy).unwrap();
    assert!(!launch().status.success());
    assert_eq!(fs::read_link(&local).unwrap(), legacy);
    fs::remove_file(&local).unwrap();
    symlink(f.store(1).join("daemon"), &local).unwrap();
    assert!(!launch().status.success());
    assert_eq!(fs::read_link(&local).unwrap(), f.store(1).join("daemon"));
}

#[test]
fn explicit_start_restart_and_refresh() {
    let f = Fixture::new("service");
    let pid = |cmd| {
        let out = f.ok(&[cmd, "--json"]);
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        value["daemon_pid"].as_u64().unwrap()
    };
    let first = pid("start");
    assert_eq!(first, pid("start"));
    assert_ne!(first, pid("restart"));
    fs::create_dir_all(f.store(2)).unwrap();
    fs::write(f.store(2).join("antigravity-oauth-token-unified"), []).unwrap();
    let out = f.ok(&["refresh", "2", "--json"]);
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["accounts"][0]["plan"], "1x");
    assert_eq!(value["accounts"][0]["usage"]["ok"], true);
}

#[test]
fn restart_requires_force_with_an_active_instance() {
    let f = Fixture::new("busy");
    let mut child = f.entry("agy-1").arg("edit").spawn().unwrap();
    wait_for(|| f.0.join("ready-1").exists());
    let before = f.status()["daemon_pid"].as_u64().unwrap();
    let denied = f.cmd(BIN).arg("restart").output().unwrap();
    assert!(!denied.status.success());
    assert_eq!(f.status()["daemon_pid"], before);
    f.ok(&["restart", "--force"]);
    assert_ne!(f.status()["daemon_pid"].as_u64().unwrap(), before);
    fs::write(f.0.join("go"), "").unwrap();
    child.wait().unwrap();
}

#[test]
fn agyc_starts_daemon_polls_profile_and_preserves_stdout() {
    let f = Fixture::new("auto");
    fs::create_dir_all(f.store(2)).unwrap();
    fs::write(f.store(2).join("antigravity-oauth-token-unified"), []).unwrap();
    f.ok(&["plan", "2", "20x"]);
    let out = f
        .entry("agyc")
        .args(["--model", "gemini-4-neon", "-p", "hello world"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"2:hello world\n");
    assert!(out.stderr.is_empty());
    assert!(!f.store(1).exists());
}

#[test]
fn incompatible_cli_profile_overrides_and_unexpected_links_are_rejected() {
    let f = Fixture::new("reject");
    fs::write(f.0.join("unexpected-login"), []).unwrap();
    let out = f.entry("agy-1").arg("edit").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("empty login profile"));
    fs::remove_file(f.0.join("unexpected-login")).unwrap();
    for arg in [
        "--gemini_dir=/tmp",
        "-app_data_dir",
        "--app_data_dir=other",
        "-gemini_dir",
    ] {
        let out = f.entry("agy-1").arg(arg).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stderr).contains("manages"));
    }
    symlink(f.store(1).join("daemon"), f.store(1).join("conversations")).unwrap();
    let out = f.entry("agy-1").arg("-p").output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unexpected profile entry"),
        "{out:?}"
    );
}

#[test]
fn restart_recovers_pending_edits_and_preserves_malformed_files() {
    let f = Fixture::new("recover");
    let shared = f.0.join(".gemini/antigravity-cli");
    fs::create_dir_all(&shared).unwrap();
    let host = shared.join("settings.json");
    let profile = f.store(1).join("settings.json");
    fs::write(&host, r#"{"a":1,"b":1}"#).unwrap();
    f.ok(&["run", "1", "--", "-p", "init"]);
    wait_for(|| {
        let status: Value = serde_json::from_slice(&f.ok(&["status", "--json"]).stdout).unwrap();
        status["accounts"][0]["instances"] == json!([])
    });
    f.ok(&["stop"]);
    wait_for(|| !f.0.join(".agy-accounts/run/daemon.sock").exists());
    fs::write(&host, r#"{"a":2,"b":1}"#).unwrap();
    fs::write(&profile, r#"{"a":1,"b":2}"#).unwrap();
    f.ok(&["run", "1", "--", "-p", "recover"]);
    let merged = fs::read(&host).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&merged).unwrap(),
        json!({"a":2,"b":2})
    );
    assert_eq!(merged, fs::read(&profile).unwrap());
    let base = f.0.join(".agy-accounts/1/base/settings.json");
    let before = fs::read(&base).unwrap();
    fs::write(&profile, "{").unwrap();
    fs::write(f.store(1).join("history.jsonl"), "pending\n").unwrap();
    let out = f.entry("agy-1").args(["-p", "must fail"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(fs::read(&host).unwrap(), merged);
    assert_eq!(fs::read(&profile).unwrap(), b"{");
    assert_eq!(fs::read(&base).unwrap(), before);
    assert_eq!(fs::read(shared.join("history.jsonl")).unwrap(), b"pending\n");
}

impl Fixture {
    fn status(&self) -> Value {
        serde_json::from_slice(&self.ok(&["status", "--json"]).stdout).unwrap()
    }

    fn wait_handover(&self, count: u32) -> Value {
        let log = self.0.join(".agy-accounts/daemon.log");
        wait_for(|| {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .contains(&format!("resumed after handover #{count} "))
        });
        self.status()
    }

    fn reserve_pct(&self) -> f64 {
        let out = self.ok(&["select", "--model", "gemini-4-neon", "--json"]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        report["selected"]["reserved_5h_pct"].as_f64().unwrap()
    }

    fn link_keg(&self, version: &str) -> PathBuf {
        let keg = self.0.join("Cellar/agy-accounts").join(version);
        fs::create_dir_all(keg.join("bin")).unwrap();
        fs::copy(BIN, keg.join("bin/agy-accounts")).unwrap();
        let opt = self.0.join("opt");
        fs::create_dir_all(&opt).unwrap();
        symlink(&keg, opt.join("new")).unwrap();
        fs::rename(opt.join("new"), opt.join("agy-accounts")).unwrap();
        keg
    }
}

#[test]
fn brew_upgrade_keeps_connections_reservations_and_profile_sync() {
    let f = Fixture::new("upgrade");
    let old = f.link_keg("v1");
    let bin = f.0.join("commands");
    for _ in 0..2 {
        let out = f
            .cmd(old.join("bin/agy-accounts"))
            .args(["link", "--count", "2", "--dir"])
            .arg(&bin)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    for name in ["agy-1", "agy-2", "agyc"] {
        assert_eq!(
            fs::read_link(bin.join(name)).unwrap(),
            f.0.join("opt/agy-accounts/bin/agy-accounts")
        );
    }
    fs::create_dir_all(f.store(1)).unwrap();
    fs::write(f.store(1).join("antigravity-oauth-token-unified"), []).unwrap();
    f.ok(&["plan", "1", "20x"]);
    let mut first = f
        .cmd(bin.join("agyc"))
        .args(["--model", "gemini-4-neon", "edit"])
        .spawn()
        .unwrap();
    wait_for(|| f.0.join("ready-1").exists());
    let reserved = f.reserve_pct();
    assert!(reserved > 0.0);
    let before = f.status();
    let instances = &before["accounts"][0]["instances"];
    assert_eq!(instances.as_array().unwrap().len(), 1);
    let current = f.link_keg("v2");
    fs::remove_dir_all(old).unwrap();
    let after = f.wait_handover(1);
    assert_eq!(before["daemon_pid"], after["daemon_pid"]);
    assert_eq!(after["handovers"], 1);
    assert_eq!(*instances, after["accounts"][0]["instances"]);
    assert_eq!(f.reserve_pct(), reserved);
    let lock = fs::File::open(f.0.join(".agy-accounts/run/daemon.lock")).unwrap();
    assert_eq!(
        rustix::fs::flock(lock, rustix::fs::FlockOperation::NonBlockingLockExclusive),
        Err(rustix::io::Errno::AGAIN)
    );
    let second = f
        .cmd(bin.join("agy-2"))
        .args(["-c", "-p", "keep going"])
        .output()
        .unwrap();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(second.stdout, b"2:from 1:keep going\n");
    assert!(!f.cmd(BIN).arg("stop").output().unwrap().status.success());

    f.link_keg("v3");
    fs::remove_dir_all(current).unwrap();
    let again = f.wait_handover(2);
    assert_eq!(again["daemon_pid"], before["daemon_pid"]);
    assert_eq!(*instances, again["accounts"][0]["instances"]);
    fs::write(f.0.join("go"), "").unwrap();
    assert!(first.wait().unwrap().success());
    let real = f.0.join(".gemini/antigravity-cli");
    wait_for(|| {
        f.status()["accounts"][0]["instances"] == json!([])
            && fs::read_to_string(real.join("history.jsonl")).unwrap_or_default() == "1\n"
            && fs::read_to_string(real.join("settings.json"))
                .unwrap_or_default()
                .contains("account1")
    });
    // A fresh covering poll through the new link releases the reservation.
    fs::remove_file(f.0.join(".agy-accounts/1/usage.json")).unwrap();
    assert_eq!(f.reserve_pct(), 0.0);
}

fn replace(path: &Path, contents: Option<&str>) {
    let new = path.with_extension("new");
    if let Some(script) = contents {
        fs::write(&new, script).unwrap();
        fs::set_permissions(&new, fs::Permissions::from_mode(0o700)).unwrap();
    } else {
        fs::copy(BIN, &new).unwrap();
    }
    fs::rename(new, path).unwrap();
}

#[test]
fn source_upgrade_ignores_incompatible_version_then_accepts_replacement() {
    let f = Fixture::new("source");
    let exe = f.0.join("agy-accounts");
    replace(&exe, None);
    let output = f
        .cmd(&exe)
        .args(["run", "1", "--", "-p", "start"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let before = f.status();
    replace(&exe, Some("#!/bin/sh\necho 999\n"));
    wait_for(|| {
        fs::read_to_string(f.0.join(".agy-accounts/daemon.log"))
            .unwrap_or_default()
            .contains("probe returned Ok(999)")
    });
    f.ok(&["run", "2", "--", "-p", "still here"]);
    let status = f.status();
    assert_eq!(status["handovers"], 0);
    assert_eq!(status["daemon_pid"], before["daemon_pid"]);
    replace(&exe, None);
    let after = f.wait_handover(1);
    assert_eq!(after["daemon_pid"], before["daemon_pid"]);
    assert_eq!(after["handovers"], 1);
}

#[test]
fn brew_upgrade_waits_for_poll_and_follows_opt_even_before_handover() {
    let f = Fixture::new("poll");
    let old = f.link_keg("v1");
    fs::create_dir_all(f.store(1)).unwrap();
    fs::write(f.store(1).join("antigravity-oauth-token-unified"), []).unwrap();
    fs::write(f.0.join("hold-poll"), []).unwrap();
    f.ok(&["plan", "1", "20x"]);
    let out = f
        .cmd(old.join("bin/agy-accounts"))
        .arg("usage")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    wait_for(|| f.0.join("polling").exists());
    let pid = f.status()["daemon_pid"].clone();
    // A release which can run the CLI but cannot inherit the daemon state.
    let replacement = f.0.join("Cellar/agy-accounts/v2");
    fs::create_dir_all(replacement.join("bin")).unwrap();
    symlink(BIN, f.0.join("cli")).unwrap();
    replace(
        &replacement.join("bin/agy-accounts"),
        Some(
            r#"#!/bin/sh
if [ "$1" = daemon ]; then
    echo 999
    exit 0
fi
touch "$HOME/used-new-cli"
exec "$HOME/cli" "$@"
"#,
        ),
    );
    let opt = f.0.join("opt/agy-accounts");
    fs::remove_file(&opt).unwrap();
    fs::remove_dir_all(old).unwrap();
    symlink(&replacement, &opt).unwrap();
    wait_for(|| {
        fs::read_to_string(f.0.join(".agy-accounts/daemon.log"))
            .unwrap_or_default()
            .contains("probe returned Ok(999)")
    });
    fs::write(f.0.join("go"), []).unwrap();
    let usage = f.0.join(".agy-accounts/1/usage.json");
    wait_for(|| usage.exists());
    // Trigger another poll exactly while opt is missing. The daemon removes
    // the old poll log just before attempting to spawn the CLI.
    let poll_log = usage.with_file_name("usage-poll.log");
    fs::write(&poll_log, []).unwrap();
    fs::remove_file(&opt).unwrap();
    fs::remove_file(&usage).unwrap();
    let mut retry = f
        .cmd(BIN)
        .args(["select", "--model", "gemini-4-neon"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for(|| !poll_log.exists());
    std::thread::sleep(Duration::from_millis(250));
    symlink(&replacement, &opt).unwrap();
    assert!(retry.wait().unwrap().success());
    assert_eq!(f.reserve_pct(), 0.0);
    assert!(f.0.join("used-new-cli").is_file());
    assert_eq!(f.status()["handovers"], 0);

    fs::remove_file(f.0.join("go")).unwrap();
    fs::remove_file(f.0.join("polling")).unwrap();
    fs::remove_file(&usage).unwrap();
    let mut select = f
        .cmd(BIN)
        .args(["select", "--model", "gemini-4-neon"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for(|| f.0.join("polling").exists());
    f.link_keg("v3");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(f.status()["handovers"], 0);
    fs::write(f.0.join("go"), []).unwrap();
    assert!(select.wait().unwrap().success());
    assert_eq!(f.wait_handover(1)["daemon_pid"], pid);
    assert!(usage.is_file());
}

#[test]
fn brew_link_does_not_report_a_pinned_cellar_link_as_migrated() {
    let f = Fixture::new("pinned");
    let installed = f.link_keg("v1").join("bin/agy-accounts");
    let bin = f.0.join("commands");
    fs::create_dir(&bin).unwrap();
    let pinned = bin.join("agy-2");
    symlink(&installed, &pinned).unwrap();
    let out = f
        .cmd(&installed)
        .args(["link", "--count", "2", "--dir"])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Cellar"));
    assert_eq!(fs::read_link(pinned).unwrap(), installed);
    assert!(!bin.join("agy-1").is_symlink());
}
