//! Install and uninstall the privileged `agy-mount` helper under
//! `/usr/local/libexec/agy-mount-<UID>`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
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

pub fn format_install_json(report: &InstallReport) -> Value {
    json!({
        "source": report.source,
        "target": report.target,
    })
}

pub fn format_uninstall_json(report: &UninstallReport) -> Value {
    json!({
        "target": report.target,
        "removed": report.removed,
    })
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

trait CommandRunner {
    fn run_status(&mut self, program: &str, args: &[OsString]) -> Result<()>;
    fn run_stdout(&mut self, program: &str, args: &[OsString]) -> Result<String>;
    fn dir_exists(&self, path: &Path) -> bool;
    fn path_exists(&self, path: &Path) -> bool;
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
        path.is_dir()
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.symlink_metadata().is_ok()
    }
}

fn os_args<const N: usize>(items: [&str; N]) -> Vec<OsString> {
    items.into_iter().map(OsString::from).collect()
}

fn install_with_runner(
    uid: u32,
    source: &Path,
    runner: &mut impl CommandRunner,
) -> Result<InstallReport> {
    ensure!(
        uid != 0,
        "refusing to run install-helper as root (UID 0); run as your normal user"
    );

    let target = target_path_for_uid(uid);

    if !runner.dir_exists(Path::new(HELPER_DIR)) {
        runner
            .run_status(
                "sudo",
                &os_args([
                    "install", "-d", "-o", "root", "-g", "root", "-m", "0755", HELPER_DIR,
                ]),
            )
            .context("create /usr/local/libexec")?;
    }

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

pub fn install_helper(explicit: Option<&Path>) -> Result<InstallReport> {
    let uid = rustix::process::getuid().as_raw();
    ensure!(
        uid != 0,
        "refusing to run install-helper as root (UID 0); run as your normal user"
    );
    let current_exe = env::current_exe().context("locate own executable")?;
    let source = resolve_helper_source(explicit, &current_exe)?;
    let mut runner = SystemRunner;
    install_with_runner(uid, &source, &mut runner)
}

pub fn uninstall_helper() -> Result<UninstallReport> {
    let uid = rustix::process::getuid().as_raw();
    let mut runner = SystemRunner;
    uninstall_with_runner(uid, &mut runner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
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
        let err = install_with_runner(0, Path::new("/tmp/agy-mount"), &mut runner).unwrap_err();
        assert!(err.to_string().contains("UID 0"));
        assert!(runner.calls.is_empty());

        let err = uninstall_with_runner(0, &mut runner).unwrap_err();
        assert!(err.to_string().contains("UID 0"));
        assert!(runner.calls.is_empty());
    }

    #[test]
    fn install_runs_exact_privileged_sequence_and_creates_dir_when_missing() {
        let mut runner = MockRunner {
            dir_exists: false,
            mktemp_output: "/usr/local/libexec/.agy-mount.AbCdEf12".into(),
            ..Default::default()
        };

        let report =
            install_with_runner(1000, Path::new("/opt/brew/libexec/agy-mount"), &mut runner)
                .unwrap();

        assert_eq!(report.source, PathBuf::from("/opt/brew/libexec/agy-mount"));
        assert_eq!(report.target, PathBuf::from("/usr/local/libexec/agy-mount-1000"));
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
            mktemp_output: "/usr/local/libexec/.agy-mount.Fail1234".into(),
            fail_on_subcommand: Some("setcap".into()),
            ..Default::default()
        };

        let err =
            install_with_runner(1001, Path::new("/opt/brew/libexec/agy-mount"), &mut runner)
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
        });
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
        });
        assert_eq!(
            uninstall_val,
            json!({
                "target": "/usr/local/libexec/agy-mount-1000",
                "removed": true
            })
        );
    }
}
