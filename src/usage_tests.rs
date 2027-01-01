use super::*;

const SAMPLE: &str = r#"{"status":"SUCCESS","response":"x","command":{"name":"usage","data":{"groups":[
    {"name":"Gemini Models","buckets":[
        {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.168,"reset_time":"2026-12-17T01:18:18Z"},
        {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.8}]},
    {"name":"Claude and GPT models","buckets":[
        {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}]}]}}}"#;

#[cfg(target_os = "linux")]
#[test]
fn poll_command_runs_own_image_not_a_disk_path() {
    let cmd = poll_command(
        3,
        Path::new("/h/.agy-accounts/3/usage-poll.log"),
        Path::new("/h"),
    )
    .unwrap();
    // A literal, so a change of SELF_EXE to a disk path fails here.
    assert_eq!(cmd.get_program(), "/proc/self/exe");
    let args: Vec<_> = cmd.get_args().collect();
    assert_eq!(
        args,
        [
            "run",
            "3",
            "--",
            "--log-file",
            "/h/.agy-accounts/3/usage-poll.log",
            "usage",
            "--json"
        ]
    );
    assert_eq!(cmd.get_current_dir(), Some(Path::new("/h")));
}

#[cfg(target_os = "linux")]
const DELETED_IMAGE_ENV: &str = "AGY_ACCOUNTS_TEST_DELETED_IMAGE";

/// Run a copy of this test binary that deletes its own file and then
/// spawns the production poll command, as a daemon does after Homebrew
/// cleaned up its keg.
#[cfg(target_os = "linux")]
#[test]
fn poll_command_spawns_after_own_image_is_deleted() {
    // The child's poll re-runs this binary with filters such as "usage",
    // which select this test again; stop the recursion there.
    if std::env::var_os(DELETED_IMAGE_ENV).is_some() {
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "agy-accounts-deleted-image-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let image = dir.join("image");
    // Copy in another process: a child forked by a concurrent test would
    // inherit our write descriptor and make the image "busy" for exec.
    let copied = Command::new("cp")
        .arg(std::env::current_exe().unwrap())
        .arg(&image)
        .status();
    assert!(copied.unwrap().success());
    let out = Command::new(&image)
        .args(["--exact", "usage::tests::deleted_image_child", "--ignored"])
        .env(DELETED_IMAGE_ENV, &image)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Child half of `poll_command_spawns_after_own_image_is_deleted`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only by poll_command_spawns_after_own_image_is_deleted"]
fn deleted_image_child() {
    use std::os::unix::ffi::OsStrExt;
    let Some(image) = std::env::var_os(DELETED_IMAGE_ENV) else {
        return;
    };
    let image = Path::new(&image);
    fs::remove_file(image).unwrap();
    let own = fs::read_link("/proc/self/exe").unwrap();
    assert!(
        own.as_os_str().as_bytes().ends_with(b" (deleted)"),
        "{own:?}"
    );
    let dir = image.parent().unwrap();
    let status = poll_command(3, &dir.join("poll.log"), dir)
        .unwrap()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn poll from a deleted image");
    assert!(status.success());
}

#[test]
fn parses_groups_and_buckets() {
    let g = parse_usage(SAMPLE).unwrap();
    assert_eq!(g.len(), 2);
    assert_eq!(g[0].buckets[0].window, "weekly");
    assert!((g[0].buckets[0].remaining_fraction.unwrap() - 0.168).abs() < 1e-9);
    assert_eq!(g[0].buckets[1].reset_time, None);
    assert_eq!(g[1].buckets[0].remaining_fraction, Some(1.0));
}

#[test]
fn failed_status_is_an_error() {
    let err =
        parse_usage(r#"{"status":"ERROR","error":"timed out waiting for authentication"}"#)
            .unwrap_err();
    assert_eq!(err.to_string(), "timed out waiting for authentication");
}

#[test]
fn render_marks_failures_and_missing_accounts() {
    let rec = Record {
        account: 2,
        polled_at: Timestamp::now().to_string(),
        ok: false,
        error: Some("boom".into()),
        last_success_at: None,
        groups: parse_usage(SAMPLE).unwrap(),
    };
    let out = render(
        &[(1, None), (2, Some(rec))],
        &HashMap::from([(2, "work".to_string())]),
        &HashMap::from([(2, "20x".to_string())]),
    );
    assert!(out.lines().next().unwrap().starts_with("ACCOUNT"));
    assert!(out.lines().next().unwrap().contains("PLAN"));
    assert!(out.lines().nth(1).unwrap().starts_with("agy-1"));
    assert!(out.contains("\n\nwork (agy-2)"));
    assert_eq!(out.lines().filter(|line| line.is_empty()).count(), 1);
    assert!(out.contains("20x"));
    assert!(out.contains("17%"));
    assert!(out.contains("work (agy-2): last poll failed"));
}

#[test]
fn schedules_short_round_only_while_agy_runs() {
    assert_eq!(next_round(1000, None, || false), Next::Poll);
    assert_eq!(
        next_round(1100, Some(1000), || panic!("not consulted")),
        Next::Wait(200)
    );
    assert_eq!(next_round(1300, Some(1000), || true), Next::Poll);
    assert_eq!(next_round(1300, Some(1000), || false), Next::Wait(600));
    assert_eq!(next_round(1900, Some(1000), || false), Next::Poll);
}

#[cfg(target_os = "linux")]
#[test]
fn detects_running_agy_binary() {
    let dir = std::env::temp_dir().join(format!("agy-accounts-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("agy");
    fs::copy(fs::canonicalize("/usr/bin/python3").unwrap(), &fake).unwrap();
    unsafe { std::env::set_var("AGY_BIN", &fake) };
    let paths = Paths::from_env().unwrap();
    assert!(!agy_running(&paths));
    let mut child = Command::new(&fake)
        .args(["-c", "import time; time.sleep(30)"])
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(agy_running(&paths));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!agy_running(&paths));
    unsafe { std::env::remove_var("AGY_BIN") };
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn first_error_line_strips_prefix() {
    assert_eq!(first_error_line("\nError: timed out\nmore"), "timed out");
}

#[test]
fn accounts_recognizes_legacy_and_unified_oauth_tokens() {
    let home = std::env::temp_dir().join(format!("agy-usage-accounts-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let paths = Paths {
        real_gemini: home.join(".gemini"),
        real: home.join(".gemini").join("antigravity-cli"),
        #[cfg(target_os = "linux")]
        real_cfg: home.join(".config").join("antigravity"),
        root: home.join(".agy-accounts"),
        runtime: home.join("run"),
        home: home.clone(),
    };
    fs::create_dir_all(paths.account(1).store).unwrap();
    fs::create_dir_all(paths.account(2).store).unwrap();
    fs::create_dir_all(paths.account(3).store).unwrap();
    fs::write(paths.account(1).store.join("antigravity-oauth-token"), "a").unwrap();
    fs::write(paths.account(3).store.join(UNIFIED_TOKEN_FILE), "b").unwrap();

    assert_eq!(accounts(&paths), vec![1, 3]);
    assert_eq!(last_round_start(&paths, &[1, 3]), None);

    record(&paths, 1, Ok(Vec::new())).unwrap();
    assert_eq!(last_round_start(&paths, &[1, 3]), None);
    record(&paths, 3, Ok(Vec::new())).unwrap();
    let old = Timestamp::now().as_second() - 600;
    let mut stale = load(&paths, 1).unwrap();
    stale.polled_at = Timestamp::from_second(old).unwrap().to_string();
    fs::write(
        paths.account(1).dir.join(LATEST),
        serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    assert_eq!(last_round_start(&paths, &[1, 3]), Some(old));

    fs::remove_dir_all(&home).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_login_version_tracks_file_index_and_rejects_reparse_point() {
    let dir = std::env::temp_dir().join(format!("agy-usage-win-{}", std::process::id()));
    crate::setup::remove_tree_with_junctions(&dir);
    let store = dir.join("store");
    fs::create_dir_all(&store).unwrap();

    assert_eq!(login_version(&store).unwrap(), [None, None]);

    let tok = store.join(OAUTH_TOKEN_FILES[0]);
    fs::write(&tok, b"t1").unwrap();
    let v1 = login_version(&store).unwrap();
    assert!(v1[0].is_some());
    assert!(v1[1].is_none());

    let replacement = store.join("replacement");
    fs::write(&replacement, b"t2").unwrap();
    fs::remove_file(&tok).unwrap();
    fs::rename(&replacement, &tok).unwrap();
    let v2 = login_version(&store).unwrap();
    assert!(v2[0].is_some());

    // Replacing token path with a junction (invalid-state) must fail login_version.
    fs::remove_file(&tok).unwrap();
    let other = dir.join("other");
    fs::create_dir_all(&other).unwrap();
    crate::setup::create_junction(&other, &tok).unwrap();
    assert!(login_version(&store).is_err());

    crate::setup::remove_tree_with_junctions(&dir);
}
