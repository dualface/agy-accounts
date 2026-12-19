//! Install and uninstall the privileged `agy-mount` helper under
//! `/usr/local/libexec/agy-mount-<UID>`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};

const HELPER_DIR: &str = "/usr/local/libexec";
const HELPER_TMP_PREFIX: &str = "/usr/local/libexec/.agy-mount.";
const HELPER_TMP_TEMPLATE: &str = "/usr/local/libexec/.agy-mount.XXXXXXXX";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub source: PathBuf,
    pub target: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub target: PathBuf,
    pub removed: bool,
}

pub fn target_path_for_uid(uid: u32) -> PathBuf {
    PathBuf::from(format!("{HELPER_DIR}/agy-mount-{uid}"))
}

pub fn format_install_json(report: &InstallReport) -> Result<Value> {
    let source = report.source.to_str().ok_or_else(|| {
        anyhow!(
            "mount helper source path is not valid UTF-8 and cannot be formatted as JSON: {}",
            report.source.display()
        )
    })?;
    let target = report.target.to_str().ok_or_else(|| {
        anyhow!(
            "mount helper target path is not valid UTF-8 and cannot be formatted as JSON: {}",
            report.target.display()
        )
    })?;
    Ok(json!({
        "source": source,
        "target": target,
    }))
}

pub fn format_uninstall_json(report: &UninstallReport) -> Result<Value> {
    let target = report.target.to_str().ok_or_else(|| {
        anyhow!(
            "mount helper target path is not valid UTF-8 and cannot be formatted as JSON: {}",
            report.target.display()
        )
    })?;
    Ok(json!({
        "target": target,
        "removed": report.removed,
    }))
}

fn validate_regular_file(path: &Path) -> Result<PathBuf> {
    let meta = fs::metadata(path)
        .with_context(|| format!("mount helper not found at {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "mount helper path is not a regular file: {}",
        path.display()
    );
    Ok(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Locate the source `agy-mount` binary in priority order:
/// 1. Explicit `--helper <PATH>`
/// 2. `../libexec/agy-mount` relative to the canonicalized `agy-accounts` binary (Homebrew layout)
/// 3. Sibling `agy-mount` next to the canonicalized `agy-accounts` binary (source build / flat dir)
pub fn resolve_helper_source(explicit: Option<&Path>, current_exe: &Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return validate_regular_file(path);
    }

    let resolved_exe = fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let exe_dir = resolved_exe.parent().ok_or_else(|| {
        anyhow!(
            "cannot determine directory of current executable: {}",
            resolved_exe.display()
        )
    })?;

    let mut candidates = Vec::with_capacity(2);
    if let Some(prefix) = exe_dir.parent() {
        candidates.push(prefix.join("libexec").join("agy-mount"));
    }
    candidates.push(exe_dir.join("agy-mount"));

    for candidate in &candidates {
        if fs::metadata(candidate).is_ok_and(|m| m.is_file()) {
            return Ok(fs::canonicalize(candidate).unwrap_or_else(|_| candidate.clone()));
        }
    }

    let searched: Vec<String> = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    bail!(
        "could not locate agy-mount binary (checked: {}); pass --helper <PATH> or reinstall agy-accounts",
        searched.join(", ")
    );
}

fn verify_dir_component(path: &Path, expected_owner_uid: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("inspect directory component {}", path.display()))?;
    let file_type = meta.file_type();
    ensure!(
        !file_type.is_symlink(),
        "refusing to use symlink directory component: {}",
        path.display()
    );
    ensure!(
        file_type.is_dir(),
        "expected directory component, found non-directory: {}",
        path.display()
    );
    ensure!(
        meta.uid() == expected_owner_uid,
        "refusing to use directory not owned by uid {expected_owner_uid} (actual uid {}): {}",
        meta.uid(),
        path.display()
    );
    let mode = meta.mode() & 0o7777;
    ensure!(
        mode & 0o022 == 0,
        "refusing to use group- or world-writable directory (mode {:04o}): {}",
        mode,
        path.display()
    );
    Ok(())
}

/// Verify that `dir` and every ancestor component from `/` down to `dir` is a
/// real directory (not a symlink), owned by `expected_owner_uid`, and not
/// group- or world-writable (`mode & 0o022 == 0`).
fn verify_trusted_dir_chain_with_owner(dir: &Path, expected_owner_uid: u32) -> Result<()> {
    ensure!(
        dir.is_absolute(),
        "trusted directory path must be absolute: {}",
        dir.display()
    );
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::RootDir => {
                cur.push(comp.as_os_str());
                continue;
            }
            Component::Normal(part) => cur.push(part),
            _ => bail!("invalid path component in trusted directory: {}", dir.display()),
        }
        verify_dir_component(&cur, expected_owner_uid)?;
    }
    Ok(())
}

trait CommandRunner {
    fn run_status(&mut self, program: &str, args: &[OsString]) -> Result<()>;
    fn run_stdout(&mut self, program: &str, args: &[OsString]) -> Result<String>;
    fn dir_exists(&self, path: &Path) -> bool;
    fn path_exists(&self, path: &Path) -> bool;
    fn verify_trusted_dir(&self, path: &Path) -> Result<()>;
}

struct SystemRunner;

impl SystemRunner {
    fn command_hint(args: &[OsString]) -> &'static str {
        match args.first().and_then(|a| a.to_str()) {
            Some("setfacl") => " (install package `acl` on Debian/Ubuntu)",
            Some("setcap") => " (install package `libcap2-bin` on Debian/Ubuntu)",
            _ => "",
        }
    }
}

impl CommandRunner for SystemRunner {
    fn run_status(&mut self, program: &str, args: &[OsString]) -> Result<()> {
        let status = Command::new(program).args(args).status().with_context(|| {
            format!(
                "failed to run `{program}`{}",
                Self::command_hint(args)
            )
        })?;
        ensure!(
            status.success(),
            "command `{program} {}` exited with {status}{}",
            args.iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            Self::command_hint(args),
        );
        Ok(())
    }

    fn run_stdout(&mut self, program: &str, args: &[OsString]) -> Result<String> {
        let output = Command::new(program).args(args).output().with_context(|| {
            format!(
                "failed to run `{program}`{}",
                Self::command_hint(args)
            )
        })?;
        ensure!(
            output.status.success(),
            "command `{program} {}` exited with {}{}",
            args.iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            output.status,
            Self::command_hint(args),
        );
        let text = String::from_utf8(output.stdout).context("non-UTF-8 output from helper setup")?;
        Ok(text.trim_end_matches(['\r', '\n']).to_owned())
    }

    fn dir_exists(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.symlink_metadata().is_ok()
    }

    fn verify_trusted_dir(&self, path: &Path) -> Result<()> {
        verify_trusted_dir_chain_with_owner(path, 0)
    }
}

fn os_args<const N: usize>(items: [&str; N]) -> Vec<OsString> {
    items.into_iter().map(OsString::from).collect()
}

fn install_with_runner(
    uid: u32,
    source: &Path,
    require_utf8_json: bool,
    runner: &mut impl CommandRunner,
) -> Result<InstallReport> {
    ensure!(
        uid != 0,
        "refusing to run install-helper as root (UID 0); run as your normal user"
    );
    if require_utf8_json {
        ensure!(
            source.to_str().is_some(),
            "mount helper source path is not valid UTF-8 and cannot be formatted as JSON: {}",
            source.display()
        );
    }

    let helper_dir = Path::new(HELPER_DIR);
    let target = target_path_for_uid(uid);

    if !runner.path_exists(helper_dir) {
        if let Some(parent) = helper_dir.parent() {
            runner
                .verify_trusted_dir(parent)
                .with_context(|| format!("untrusted parent directory for {HELPER_DIR}"))?;
        }
        runner
            .run_status(
                "sudo",
                &os_args([
                    "install", "-d", "-o", "root", "-g", "root", "-m", "0755", HELPER_DIR,
                ]),
            )
            .context("create /usr/local/libexec")?;
    } else if !runner.dir_exists(helper_dir) {
        bail!("refusing to use non-directory or symlink path: {HELPER_DIR}");
    }

    runner
        .verify_trusted_dir(helper_dir)
        .with_context(|| format!("untrusted helper directory {HELPER_DIR}"))?;

    let tmp_path = runner
        .run_stdout("sudo", &os_args(["mktemp", HELPER_TMP_TEMPLATE]))
        .context("create temporary file in /usr/local/libexec")?;
    ensure!(
        tmp_path.starts_with(HELPER_TMP_PREFIX) && !tmp_path.contains(['\n', '\r']),
        "unexpected temporary path returned by mktemp: {tmp_path:?}"
    );

    let acl_spec = format!("u:{uid}:rx");
    let step_result = (|| -> Result<()> {
        let mut install_args = os_args(["install", "-o", "root", "-g", "root", "-m", "0700"]);
        install_args.push(source.as_os_str().to_os_string());
        install_args.push(OsString::from(&tmp_path));
        runner
            .run_status("sudo", &install_args)
            .context("install agy-mount binary")?;

        runner
            .run_status(
                "sudo",
                &os_args(["setfacl", "-m", &acl_spec, &tmp_path]),
            )
            .context("grant user execute ACL on agy-mount")?;

        runner
            .run_status(
                "sudo",
                &os_args(["setcap", "cap_sys_admin=ep", &tmp_path]),
            )
            .context("set cap_sys_admin on agy-mount")?;

        let mut mv_args = os_args(["mv", "-Tf"]);
        mv_args.push(OsString::from(&tmp_path));
        mv_args.push(target.as_os_str().to_os_string());
        runner
            .run_status("sudo", &mv_args)
            .context("atomically replace agy-mount helper")?;

        Ok(())
    })();

    if let Err(err) = step_result {
        let _ = runner.run_status("sudo", &os_args(["rm", "-f", &tmp_path]));
        return Err(err);
    }

    Ok(InstallReport {
        source: source.to_path_buf(),
        target,
    })
}

fn uninstall_with_runner(uid: u32, runner: &mut impl CommandRunner) -> Result<UninstallReport> {
    ensure!(
        uid != 0,
        "refusing to run uninstall-helper as root (UID 0); run as your normal user"
    );

    let target = target_path_for_uid(uid);
    let existed = runner.path_exists(&target);
    let mut rm_args = os_args(["rm", "-f"]);
    rm_args.push(target.as_os_str().to_os_string());
    runner
        .run_status("sudo", &rm_args)
        .with_context(|| format!("remove {}", target.display()))?;

    Ok(UninstallReport {
        target,
        removed: existed,
    })
}

pub fn install_helper(explicit: Option<&Path>, as_json: bool) -> Result<InstallReport> {
    let uid = rustix::process::getuid().as_raw();
    ensure!(
        uid != 0,
        "refusing to run install-helper as root (UID 0); run as your normal user"
    );
    let current_exe = env::current_exe().context("locate own executable")?;
    let source = resolve_helper_source(explicit, &current_exe)?;
    let mut runner = SystemRunner;
    install_with_runner(uid, &source, as_json, &mut runner)
}

pub fn uninstall_helper() -> Result<UninstallReport> {
    let uid = rustix::process::getuid().as_raw();
    let mut runner = SystemRunner;
    uninstall_with_runner(uid, &mut runner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "agy-accounts-helper-test-{}-{}-{n}",
                std::process::id(),
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct MockRunner {
        dir_exists: bool,
        path_exists: bool,
        trusted_dir_error: Option<String>,
        mktemp_output: String,
        fail_on_subcommand: Option<String>,
        calls: Vec<(String, Vec<String>)>,
    }

    impl CommandRunner for MockRunner {
        fn run_status(&mut self, program: &str, args: &[OsString]) -> Result<()> {
            let str_args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            self.calls.push((program.to_owned(), str_args.clone()));
            if let Some(fail) = &self.fail_on_subcommand
                && str_args.first().map(String::as_str) == Some(fail.as_str())
            {
                bail!("simulated failure on {fail}");
            }
            Ok(())
        }

        fn run_stdout(&mut self, program: &str, args: &[OsString]) -> Result<String> {
            let str_args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            self.calls.push((program.to_owned(), str_args));
            Ok(self.mktemp_output.clone())
        }

        fn dir_exists(&self, _path: &Path) -> bool {
            self.dir_exists
        }

        fn path_exists(&self, _path: &Path) -> bool {
            self.path_exists
        }

        fn verify_trusted_dir(&self, _path: &Path) -> Result<()> {
            if let Some(err) = &self.trusted_dir_error {
                bail!("{err}");
            }
            Ok(())
        }
    }

    #[test]
    fn resolve_prefers_explicit_then_libexec_then_sibling() {
        let tmp = TempDir::new("resolve-order");
        let cellar_bin = tmp.path().join("cellar/bin");
        let cellar_libexec = tmp.path().join("cellar/libexec");
        let brew_bin = tmp.path().join("brew/bin");
        fs::create_dir_all(&cellar_bin).unwrap();
        fs::create_dir_all(&cellar_libexec).unwrap();
        fs::create_dir_all(&brew_bin).unwrap();

        let real_exe = cellar_bin.join("agy-accounts");
        let linked_exe = brew_bin.join("agy-accounts");
        let libexec_helper = cellar_libexec.join("agy-mount");
        let sibling_helper = cellar_bin.join("agy-mount");
        let explicit_helper = tmp.path().join("custom-agy-mount");

        fs::write(&real_exe, b"exe").unwrap();
        symlink(&real_exe, &linked_exe).unwrap();
        fs::write(&libexec_helper, b"libexec").unwrap();
        fs::write(&sibling_helper, b"sibling").unwrap();
        fs::write(&explicit_helper, b"explicit").unwrap();

        // 1. Explicit overrides everything
        let got = resolve_helper_source(Some(&explicit_helper), &linked_exe).unwrap();
        assert_eq!(got, fs::canonicalize(&explicit_helper).unwrap());

        // 2. Homebrew ../libexec/agy-mount (resolved through symlink) beats sibling
        let got = resolve_helper_source(None, &linked_exe).unwrap();
        assert_eq!(got, fs::canonicalize(&libexec_helper).unwrap());

        // 3. Fallback to sibling when ../libexec/agy-mount does not exist
        fs::remove_file(&libexec_helper).unwrap();
        let got = resolve_helper_source(None, &linked_exe).unwrap();
        assert_eq!(got, fs::canonicalize(&sibling_helper).unwrap());

        // 4. Error when none exists
        fs::remove_file(&sibling_helper).unwrap();
        let err = resolve_helper_source(None, &linked_exe).unwrap_err();
        assert!(err.to_string().contains("could not locate agy-mount binary"));
    }

    #[test]
    fn resolve_rejects_directory_as_explicit_helper() {
        let tmp = TempDir::new("resolve-dir");
        let exe = tmp.path().join("agy-accounts");
        fs::write(&exe, b"exe").unwrap();
        let err = resolve_helper_source(Some(tmp.path()), &exe).unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
    }

    #[test]
    fn install_and_uninstall_reject_root_uid() {
        let mut runner = MockRunner::default();
        let err =
            install_with_runner(0, Path::new("/tmp/agy-mount"), false, &mut runner).unwrap_err();
        assert!(err.to_string().contains("UID 0"));
        assert!(runner.calls.is_empty());

        let err = uninstall_with_runner(0, &mut runner).unwrap_err();
        assert!(err.to_string().contains("UID 0"));
        assert!(runner.calls.is_empty());
    }

    #[test]
    fn install_rejects_untrusted_directory_before_sudo() {
        let mut runner = MockRunner {
            dir_exists: true,
            path_exists: true,
            trusted_dir_error: Some("group- or world-writable".into()),
            mktemp_output: "/usr/local/libexec/.agy-mount.ShouldNotRun".into(),
            ..Default::default()
        };

        let err = install_with_runner(
            1000,
            Path::new("/opt/brew/libexec/agy-mount"),
            false,
            &mut runner,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("group- or world-writable"));
        assert!(runner.calls.is_empty());

        // Symlink helper_dir (path_exists=true, dir_exists=false) is also rejected before sudo.
        let mut symlink_runner = MockRunner {
            dir_exists: false,
            path_exists: true,
            ..Default::default()
        };
        let err = install_with_runner(
            1000,
            Path::new("/opt/brew/libexec/agy-mount"),
            false,
            &mut symlink_runner,
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-directory or symlink"));
        assert!(symlink_runner.calls.is_empty());
    }

    #[test]
    fn verify_trusted_dir_chain_rejects_writable_symlink_and_wrong_owner() {
        let tmp = TempDir::new("trusted-dir");
        let uid = rustix::process::getuid().as_raw();

        // Group-writable directory (0775) is rejected.
        let writable = tmp.path().join("writable");
        fs::create_dir_all(&writable).unwrap();
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o775)).unwrap();
        let err = verify_dir_component(&writable, uid).unwrap_err();
        assert!(err.to_string().contains("writable"));

        // Safe directory (0755) owned by expected uid passes.
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o755)).unwrap();
        verify_dir_component(&writable, uid).unwrap();

        // Symlink component is rejected.
        let link_dir = tmp.path().join("link");
        symlink(&writable, &link_dir).unwrap();
        let err = verify_dir_component(&link_dir, uid).unwrap_err();
        assert!(err.to_string().contains("symlink"));

        // Wrong owner is rejected.
        let err = verify_dir_component(&writable, uid.wrapping_add(1)).unwrap_err();
        assert!(err.to_string().contains("not owned"));

        // Full chain check on /usr verifies root ownership and non-writable ancestors.
        if Path::new("/usr").is_dir() {
            verify_trusted_dir_chain_with_owner(Path::new("/usr"), 0).unwrap();
            let err = verify_trusted_dir_chain_with_owner(Path::new("/usr"), 999_999).unwrap_err();
            assert!(err.to_string().contains("not owned"));
        }
    }

    #[test]
    fn install_json_rejects_non_utf8_source_before_sudo_and_never_panics() {
        let non_utf8 = Path::new(OsStr::from_bytes(b"/opt/brew/agy-mount-\xff"));
        let mut runner = MockRunner {
            dir_exists: true,
            path_exists: true,
            mktemp_output: "/usr/local/libexec/.agy-mount.ShouldNotRun".into(),
            ..Default::default()
        };

        let err = install_with_runner(1000, non_utf8, true, &mut runner).unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"));
        assert!(runner.calls.is_empty());

        let fmt_err = format_install_json(&InstallReport {
            source: non_utf8.to_path_buf(),
            target: PathBuf::from("/usr/local/libexec/agy-mount-1000"),
        })
        .unwrap_err();
        assert!(fmt_err.to_string().contains("not valid UTF-8"));
    }

    #[test]
    fn install_runs_exact_privileged_sequence_and_creates_dir_when_missing() {
        let mut runner = MockRunner {
            dir_exists: false,
            path_exists: false,
            mktemp_output: "/usr/local/libexec/.agy-mount.AbCdEf12".into(),
            ..Default::default()
        };

        let report = install_with_runner(
            1000,
            Path::new("/opt/brew/libexec/agy-mount"),
            false,
            &mut runner,
        )
        .unwrap();

        assert_eq!(report.source, PathBuf::from("/opt/brew/libexec/agy-mount"));
        assert_eq!(
            report.target,
            PathBuf::from("/usr/local/libexec/agy-mount-1000")
        );
        assert_eq!(
            runner.calls,
            vec![
                (
                    "sudo".into(),
                    vec![
                        "install", "-d", "-o", "root", "-g", "root", "-m", "0755",
                        "/usr/local/libexec"
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect()
                ),
                (
                    "sudo".into(),
                    vec!["mktemp", "/usr/local/libexec/.agy-mount.XXXXXXXX"]
                        .into_iter()
                        .map(String::from)
                        .collect()
                ),
                (
                    "sudo".into(),
                    vec![
                        "install",
                        "-o",
                        "root",
                        "-g",
                        "root",
                        "-m",
                        "0700",
                        "/opt/brew/libexec/agy-mount",
                        "/usr/local/libexec/.agy-mount.AbCdEf12"
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect()
                ),
                (
                    "sudo".into(),
                    vec![
                        "setfacl",
                        "-m",
                        "u:1000:rx",
                        "/usr/local/libexec/.agy-mount.AbCdEf12"
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect()
                ),
                (
                    "sudo".into(),
                    vec![
                        "setcap",
                        "cap_sys_admin=ep",
                        "/usr/local/libexec/.agy-mount.AbCdEf12"
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect()
                ),
                (
                    "sudo".into(),
                    vec![
                        "mv",
                        "-Tf",
                        "/usr/local/libexec/.agy-mount.AbCdEf12",
                        "/usr/local/libexec/agy-mount-1000"
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect()
                ),
            ]
        );
    }

    #[test]
    fn install_cleans_up_temp_file_on_failure() {
        let mut runner = MockRunner {
            dir_exists: true,
            path_exists: true,
            mktemp_output: "/usr/local/libexec/.agy-mount.Fail1234".into(),
            fail_on_subcommand: Some("setcap".into()),
            ..Default::default()
        };

        let err = install_with_runner(
            1001,
            Path::new("/opt/brew/libexec/agy-mount"),
            false,
            &mut runner,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("simulated failure on setcap"));

        let last = runner.calls.last().unwrap();
        assert_eq!(last.0, "sudo");
        assert_eq!(
            last.1,
            vec!["rm", "-f", "/usr/local/libexec/.agy-mount.Fail1234"]
        );
    }

    #[test]
    fn uninstall_removes_target_and_reports_existed_flag() {
        let mut runner = MockRunner {
            path_exists: true,
            ..Default::default()
        };
        let report = uninstall_with_runner(1000, &mut runner).unwrap();
        assert_eq!(
            report,
            UninstallReport {
                target: PathBuf::from("/usr/local/libexec/agy-mount-1000"),
                removed: true,
            }
        );
        assert_eq!(
            runner.calls,
            vec![(
                "sudo".into(),
                vec!["rm", "-f", "/usr/local/libexec/agy-mount-1000"]
                    .into_iter()
                    .map(String::from)
                    .collect()
            )]
        );

        let mut runner_missing = MockRunner {
            path_exists: false,
            ..Default::default()
        };
        let report_missing = uninstall_with_runner(1000, &mut runner_missing).unwrap();
        assert!(!report_missing.removed);
    }

    #[test]
    fn json_format_contains_expected_fields() {
        let install_val = format_install_json(&InstallReport {
            source: PathBuf::from("/opt/brew/libexec/agy-mount"),
            target: PathBuf::from("/usr/local/libexec/agy-mount-1000"),
        })
        .unwrap();
        assert_eq!(
            install_val,
            json!({
                "source": "/opt/brew/libexec/agy-mount",
                "target": "/usr/local/libexec/agy-mount-1000"
            })
        );

        let uninstall_val = format_uninstall_json(&UninstallReport {
            target: PathBuf::from("/usr/local/libexec/agy-mount-1000"),
            removed: true,
        })
        .unwrap();
        assert_eq!(
            uninstall_val,
            json!({
                "target": "/usr/local/libexec/agy-mount-1000",
                "removed": true
            })
        );
    }
}
