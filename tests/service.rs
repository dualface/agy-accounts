use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::Command;

use agy_accounts::{ipc, paths::Paths};
use serde_json::{Value, json};

#[test]
fn service_reuses_running_daemon_and_respects_busy_refusal() {
    let home = std::env::temp_dir().join(format!("sv-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let mut paths = Paths::from_home(home.clone()).unwrap();
    paths.runtime = paths.root.join("run");
    fs::create_dir_all(&paths.runtime).unwrap();
    let listener = ipc::bind(&paths).unwrap();
    let server = std::thread::spawn(move || {
        for (op, reply) in [
            (
                "status",
                json!({"type":"status","daemon_pid":123,"accounts":[]}),
            ),
            ("stop", json!({"type":"error","message":"busy"})),
        ] {
            let mut stream = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["op"], op);
            if op == "stop" {
                assert_eq!(req["force"], false);
            }
            writeln!(stream, "{reply}").unwrap();
        }
    });
    let call = |cmd| {
        Command::new(env!("CARGO_BIN_EXE_agy-accounts"))
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env_remove("AGY_ACCOUNT")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("AGY_ACCOUNTS_NO_AUTOSTART")
            .args([cmd, "--json"])
            .output()
            .unwrap()
    };
    let out = call("start");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["daemon_pid"],
        123
    );
    let out = call("restart");
    assert!(!out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["message"],
        "busy"
    );
    server.join().unwrap();
    fs::remove_dir_all(home).unwrap();
}
