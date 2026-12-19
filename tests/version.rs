use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;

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

#[test]
fn status_uses_the_daemons_version_and_preserves_json() {
    let home = std::env::temp_dir().join(format!("agy-version-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let runtime = home.join(".agy-accounts/run");
    fs::create_dir_all(&runtime).unwrap();
    let listener = UnixListener::bind(runtime.join("daemon.sock")).unwrap();
    let server = std::thread::spawn(move || {
        let mut reply = serde_json::json!({
            "type": "status", "daemon_pid": 123, "version": "0.0.1", "accounts": []
        });
        for i in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            if i == 1 {
                reply["display_version"] = "0.0.1 (2020-01-02 abc1234)".into();
            }
            writeln!(stream, "{reply}").unwrap();
        }
    });

    let status = |args: &[&str]| {
        let out = Command::new(BIN)
            .env("HOME", &home)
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
