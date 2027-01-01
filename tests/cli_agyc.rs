use std::fs;
use std::process::Command;

use serde_json::Value;

#[test]
fn cli_link_plan_usage_and_help_in_temp_dir() {
    let bin = env!("CARGO_BIN_EXE_agy-accounts");
    let home = std::env::temp_dir().join(format!("agyc-cli-it-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();

    let run_bin = |args: &[&str]| {
        Command::new(bin)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .args(args)
            .output()
            .unwrap()
    };

    // 1) link creates agy-1, agy-2, and agyc pointing to the same executable.
    let link_dir = home.join("links");
    let out = Command::new(bin)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args(["link", "--count", "2", "--dir"])
        .arg(&link_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "link failed: {:?}", out);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["links"].as_array().unwrap().len(), 3);
    #[cfg(unix)]
    {
        let t1 = fs::read_link(link_dir.join("agy-1")).unwrap();
        let t2 = fs::read_link(link_dir.join("agy-2")).unwrap();
        let tc = fs::read_link(link_dir.join("agyc")).unwrap();
        assert_eq!(t1, t2);
        assert_eq!(t1, tc);
    }
    #[cfg(windows)]
    {
        assert!(link_dir.join("agy-1.exe").is_file());
        assert!(link_dir.join("agy-2.exe").is_file());
        assert!(link_dir.join("agyc.exe").is_file());
    }

    let link = || {
        Command::new(bin)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .args(["link", "--count", "2", "--dir"])
            .arg(&link_dir)
            .output()
            .unwrap()
    };
    assert!(link().status.success());
    let agy1_name = if cfg!(windows) { "agy-1.exe" } else { "agy-1" };
    let agyc_name = if cfg!(windows) { "agyc.exe" } else { "agyc" };
    fs::remove_file(link_dir.join(agy1_name)).unwrap();
    let auto = link_dir.join(agyc_name);
    fs::remove_file(&auto).unwrap();
    fs::write(&auto, "my launcher").unwrap();
    let conflict = link();
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("agyc"));
    assert_eq!(fs::read(&auto).unwrap(), b"my launcher");
    #[cfg(unix)]
    assert!(!link_dir.join("agy-1").is_symlink());
    #[cfg(windows)]
    assert!(!link_dir.join("agy-1.exe").exists());
    #[cfg(unix)]
    {
        fs::remove_file(&auto).unwrap();
        std::os::unix::fs::symlink("other-launcher", &auto).unwrap();
        assert!(!link().status.success());
        assert_eq!(fs::read_link(&auto).unwrap().to_str(), Some("other-launcher"));
    }

    // 2) plan set / show / list / --clear / --json / unknown plan rejection.
    let out = run_bin(&["plan", "1", "unknown-plan"]);
    assert!(!out.status.success());

    let out = run_bin(&["plan", "1", "20x", "--json"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["account"], 1);
    assert_eq!(v["plan"], "20x");

    let out = run_bin(&["plan", "1"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "20x");

    let out = run_bin(&["plan", "--json"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);

    // 3) usage table shows PLAN column and usage --json includes plan (1x when unset)
    //    and keeps legacy numeric remaining_fraction (0.0) even when cache stores null.
    for n in [1u32, 2u32] {
        let dir = home.join(".agy-accounts").join(n.to_string());
        let store = if cfg!(any(target_os = "macos", target_os = "windows")) {
            dir.join("gemini").join("antigravity-cli")
        } else {
            dir.join("store")
        };
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("antigravity-oauth-token-unified"), "tok").unwrap();
        let five_h_frac = if n == 1 { "0.8" } else { "null" };
        fs::write(
            dir.join("usage.json"),
            format!(
                r#"{{"account":{n},"polled_at":"2026-12-19T10:00:00Z","ok":true,"last_success_at":"2026-12-19T10:00:00Z","groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.5}},{{"id":"gemini-5h","name":"5h","window":"5h","remaining_fraction":{five_h_frac}}}]}}]}}"#
            ),
        )
        .unwrap();
    }

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("AGY_ACCOUNTS_NO_AUTOSTART", "1")
        .args(["usage", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let accs = v["accounts"].as_array().unwrap();
    assert_eq!(accs[0]["account"], 1);
    assert_eq!(accs[0]["plan"], "20x");
    assert_eq!(accs[1]["account"], 2);
    assert_eq!(accs[1]["plan"], "1x");
    assert_eq!(
        accs[1]["usage"]["groups"][0]["buckets"][1]["remaining_fraction"].as_f64(),
        Some(0.0)
    );

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("AGY_ACCOUNTS_NO_AUTOSTART", "1")
        .arg("usage")
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.lines().next().unwrap().contains("PLAN"));
    assert!(text.contains("20x"));

    // 4) plan --clear removes plan.
    let out = run_bin(&["plan", "1", "--clear"]);
    assert!(out.status.success());

    let out = run_bin(&["plan", "1", "--json"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["plan"], "1x");
    assert!(!home.join(".agy-accounts").join("1").join("plan").exists());
    let all = run_bin(&["plan", "--json"]);
    let plans: Value = serde_json::from_slice(&all.stdout).unwrap();
    assert_eq!(
        plans,
        serde_json::json!([{"account":1,"plan":"1x"},{"account":2,"plan":"1x"}])
    );

    // 5) CLI help reflects plan, select, and agyc.
    let out = Command::new(bin).arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(help.contains("agyc"));
    assert!(help.contains("plan"));
    assert!(help.contains("select"));

    fs::remove_dir_all(&home).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn link_json_displays_non_utf8_paths_without_changing_the_destination() {
    use std::os::unix::ffi::OsStrExt;

    let home = std::env::temp_dir().join(format!("agy-link-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let dir = home.join(std::ffi::OsStr::from_bytes(b"bin-\xff"));
    let out = Command::new(env!("CARGO_BIN_EXE_agy-accounts"))
        .env("HOME", &home)
        .args(["link", "--json", "--count", "1", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    for (i, name) in ["agy-1", "agyc"].iter().enumerate() {
        let path = dir.join(name);
        assert!(path.is_symlink());
        assert_eq!(report["links"][i], path.display().to_string());
    }
    fs::remove_dir_all(home).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn helper_subcommands_dispatch_without_home_env() {
    let bin = env!("CARGO_BIN_EXE_agy-accounts");
    let out = Command::new(bin)
        .env_remove("HOME")
        .args(["install-helper", "--helper", "/nonexistent/agy-mount-missing"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let expected = if rustix::process::getuid().as_raw() == 0 {
        "UID 0"
    } else {
        "mount helper not found"
    };
    assert!(
        stderr.contains(expected),
        "expected {expected:?} without HOME, got: {stderr}"
    );
}
