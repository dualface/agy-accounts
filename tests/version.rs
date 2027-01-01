use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::Command;

use agy_accounts::{ipc, paths::Paths};

const BIN: &str = env!("CARGO_BIN_EXE_agy-accounts");

#[test]
fn version_identifies_the_checked_out_commit() {
    let mut expected = format!("agy-accounts {}", env!("CARGO_PKG_VERSION"));
    if let Ok(git) = Command::new("git")
        .args([
            "--git-dir=.git",
            "log",
            "-1",
            "--no-show-signature",
            "--format=%cs %H",
        ])
        .output()
        && git.status.success()
    {
        let line = String::from_utf8(git.stdout).unwrap();
        let (date, hash) = line.trim().split_once(' ').unwrap();
        expected.push_str(&format!(" ({date} {})", &hash[..7]));
    }
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
}

#[cfg(unix)]
#[test]
fn agyc_forwards_only_a_standalone_version_probe_without_an_account() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    let home = std::env::temp_dir().join(format!("agyc-version-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir(&home).unwrap();
    let agy = home.join("agy");
    fs::write(
        &agy,
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = --version ] || exit 2
echo 'agy 1.2.3'
exit "${PROBE_EXIT:-0}"
"#,
    )
    .unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.arg0("agyc")
        .env("HOME", &home)
        .env("AGY_BIN", &agy)
        .env_remove("AGY_ACCOUNT")
        .env_remove("PROBE_EXIT")
        .arg("--version");
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"agy 1.2.3\n");
    assert!(out.stderr.is_empty());
    assert!(!home.join(".agy-accounts").exists());

    let failed = cmd.env("PROBE_EXIT", "17").output().unwrap();
    assert_eq!(failed.status.code(), Some(17));

    let mixed = cmd.env("AGY_ACCOUNT", "1").arg("extra").output().unwrap();
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("nested launches"));
    fs::remove_dir_all(home).unwrap();
}

#[cfg(windows)]
#[test]
fn agyc_forwards_only_a_standalone_version_probe_without_an_account() {
    let home = std::env::temp_dir().join(format!("agyc-version-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir(&home).unwrap();
    let agy = home.join("agy.cmd");
    fs::write(
        &agy,
        "@echo off\r\nif not \"%~1\"==\"--version\" exit /b 2\r\nif not \"%~2\"==\"\" exit /b 2\r\necho agy 1.2.3\r\nif defined PROBE_EXIT exit /b %PROBE_EXIT%\r\nexit /b 0\r\n",
    )
    .unwrap();
    let agyc = home.join("agyc.exe");
    fs::copy(BIN, &agyc).unwrap();

    let mut cmd = Command::new(&agyc);
    cmd.env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("AGY_BIN", &agy)
        .env_remove("AGY_ACCOUNT")
        .env_remove("PROBE_EXIT")
        .arg("--version");
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "agy 1.2.3");
    assert!(out.stderr.is_empty());
    assert!(!home.join(".agy-accounts").exists());

    let failed = cmd.env("PROBE_EXIT", "17").output().unwrap();
    assert_eq!(failed.status.code(), Some(17));

    let mixed = cmd.env("AGY_ACCOUNT", "1").arg("extra").output().unwrap();
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("nested launches"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn status_uses_the_daemons_version_and_preserves_json() {
    let home = std::env::temp_dir().join(format!("v{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let mut paths = Paths::from_home(home.clone()).unwrap();
    paths.runtime = paths.root.join("run");
    fs::create_dir_all(&paths.runtime).unwrap();
    let listener = ipc::bind(&paths).unwrap();
    let server = std::thread::spawn(move || {
        let mut reply = serde_json::json!({
            "type": "status", "daemon_pid": 123, "version": "0.0.1", "accounts": []
        });
        for i in 0..3 {
            let mut stream = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            if i == 1 {
                reply["display_version"] = "0.0.1 (2020-01-02 abc1234)".into();
            }
            writeln!(stream, "{reply}").unwrap();
        }
    });

    let status = |args: &[&str]| {
        let out = Command::new(BIN)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env_remove("XDG_RUNTIME_DIR")
            .arg("status")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(status(&[]).contains("version 0.0.1,"));
    assert!(status(&[]).contains("version 0.0.1 (2020-01-02 abc1234),"));
    let json: serde_json::Value = serde_json::from_str(&status(&["--json"])).unwrap();
    assert_eq!(json["version"], "0.0.1");
    server.join().unwrap();
    fs::remove_dir_all(home).unwrap();
}
