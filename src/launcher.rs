//! `agy-N` and `agyc`: register with the daemon, then run agy in a private
//! Linux mount namespace or a private macOS Gemini directory.

#[cfg(unix)]
use rustix::fs::{Access, Mode, OFlags, access, openat};
use std::env;
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs::File;
use std::io::{BufReader, IsTerminal};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::ipc;
use crate::paths::Paths;
use crate::proto::{self, Request, Response};
use crate::select::{self, ResolvedModel, SelectionReport};

pub const ACCOUNT_ENV: &str = "AGY_ACCOUNT";
/// Set on self-spawned internal CLI invocations (`daemon`, `run <N>`) so a
/// hardlinked `agy-1.exe` / `agyc.exe` bypasses `argv[0]` account dispatch.
pub const INTERNAL_CLI_ENV: &str = "AGY_ACCOUNTS_INTERNAL_CLI";
/// Set when spawning the Windows daemon detached with `bInheritHandles = FALSE`
/// so the daemon attaches its own `daemon.log` handle instead of inheriting
/// parent shell stdout/stderr pipes.
#[cfg(windows)]
pub const DAEMON_LOG_ENV: &str = "AGY_ACCOUNTS_DAEMON_LOG";

/// Connect to the daemon, accepting only a peer running as this user.
pub fn connect(paths: &Paths) -> Option<ipc::Stream> {
    ipc::connect(paths)
}

pub fn check_spawn_allowed() -> Result<()> {
    if env::var_os("AGY_ACCOUNTS_NO_AUTOSTART").is_some() {
        bail!("daemon unavailable and autostart disabled");
    }
    if env::var_os(ACCOUNT_ENV).is_some() {
        bail!("daemon is not reachable and cannot be started from inside an agy-accounts session");
    }
    Ok(())
}

#[cfg(unix)]
pub fn connect_or_spawn(paths: &Paths) -> Result<ipc::Stream> {
    if let Some(s) = connect(paths) {
        return Ok(s);
    }
    check_spawn_allowed()?;
    crate::home::validate(&paths.home)?;
    let root = crate::setup::private_root(paths)?;
    // On Darwin simultaneous first opens of daemon.log with O_CREAT can
    // return ENOENT. Elect one launcher before opening any shared file. The
    // private directory fd holds the lock until we connect or return an error.
    #[cfg(target_os = "macos")]
    let deadline = Instant::now() + Duration::from_secs(5);
    #[cfg(target_os = "macos")]
    {
        use rustix::fs::{FlockOperation, flock};
        loop {
            let locked = match flock(&root, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => true,
                Err(rustix::io::Errno::AGAIN) => false,
                Err(e) => return Err(e).context("lock daemon startup directory"),
            };
            // Another launcher may have finished between connect and flock.
            if let Some(s) = connect(paths) {
                return Ok(s);
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for daemon startup");
            }
            if locked {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let log = File::from(
        openat(
            &root,
            "daemon.log",
            OFlags::CREATE | OFlags::APPEND | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .context("open daemon.log")?,
    );
    let exe = env::current_exe().context("locate own executable")?;
    #[cfg(target_os = "macos")]
    let exe = exe.canonicalize().context("resolve launcher symlink")?;
    let mut cmd = Command::new(exe);
    #[cfg(target_os = "macos")]
    if env::var_os("AGY_BIN").is_some() {
        cmd.env("AGY_BIN", agy_binary(paths)?);
    }
    // On macOS current_exe can retain the agy-N/agyc symlink. Never
    // dispatch a daemon through the launcher's argv[0] a second time.
    cmd.arg0("agy-accounts")
        .arg("daemon")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .current_dir("/");
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid().map_err(std::io::Error::from)?;
            Ok(())
        });
    }
    cmd.spawn().context("start daemon")?;
    #[cfg(target_os = "linux")]
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(s) = connect(paths) {
            return Ok(s);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!(
        "daemon did not come up; see {}",
        paths.log().display()
    ))
}

#[cfg(windows)]
pub fn connect_or_spawn(paths: &Paths) -> Result<ipc::Stream> {
    if let Some(s) = connect(paths) {
        return Ok(s);
    }
    check_spawn_allowed()?;
    crate::home::validate(&paths.home)?;
    crate::setup::private_root(paths)?;

    // Serialize concurrent first-time daemon spawns using a startup lock file.
    let deadline = Instant::now() + Duration::from_secs(5);
    let start_lock_path = paths.root.join(".daemon-start.lock");
    crate::paths::check_file(&start_lock_path)?;
    let _start_lock = {
        let f = crate::service::open_lock_file(&start_lock_path)?;
        loop {
            if crate::service::try_lock_exclusive(&f)? {
                break f;
            }
            if let Some(s) = connect(paths) {
                return Ok(s);
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for daemon startup");
            }
            thread::sleep(Duration::from_millis(50));
        }
    };
    if let Some(s) = connect(paths) {
        return Ok(s);
    }

    let exe = env::current_exe().context("locate own executable")?;
    let resolved_agy = if env::var_os("AGY_BIN").is_some() {
        Some(agy_binary(paths)?)
    } else {
        None
    };
    crate::setup::spawn_detached_daemon(&exe, &paths.root, resolved_agy.as_deref())?;

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_deadline {
        if let Some(s) = connect(paths) {
            return Ok(s);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!(
        "daemon did not come up; see {}",
        paths.log().display()
    ))
}

#[cfg(unix)]
fn find_in_path_env(name: &OsStr, path_env: Option<&OsStr>) -> Option<PathBuf> {
    path_env.and_then(|p| {
        env::split_paths(p)
            .map(|d| d.join(name))
            .find(|c| c.is_file() && access(c, Access::EXEC_OK).is_ok())
    })
}

#[cfg(unix)]
fn ensure_executable(path: &Path, label: &str) -> Result<()> {
    if !path.is_file() {
        bail!("{label} not found at {}", path.display());
    }
    access(path, Access::EXEC_OK)
        .with_context(|| format!("{label} is not executable: {}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn resolve_agy_binary(
    agy_bin: Option<&OsStr>,
    path_env: Option<&OsStr>,
    home: &Path,
) -> Result<PathBuf> {
    if let Some(p) = agy_bin {
        let path = PathBuf::from(p);
        let resolved = if !p.as_bytes().contains(&b'/') {
            find_in_path_env(p, path_env)
                .ok_or_else(|| anyhow!("AGY_BIN {} not found in PATH", path.display()))?
        } else {
            path
        };
        ensure_executable(&resolved, "AGY_BIN")?;
        return Ok(resolved);
    }
    let local = home.join(".local/bin/agy");
    if local.is_file() {
        ensure_executable(&local, "agy")?;
        return Ok(local);
    }
    let found = find_in_path_env(OsStr::new("agy"), path_env)
        .ok_or_else(|| anyhow!("agy not found; set AGY_BIN"))?;
    ensure_executable(&found, "agy")?;
    Ok(found)
}

#[cfg(windows)]
fn ensure_executable(path: &Path, label: &str) -> Result<()> {
    if !path.is_file() {
        bail!("{label} not found at {}", path.display());
    }
    Ok(())
}

#[cfg(windows)]
fn find_win_in_dir(dir: &Path, name: &OsStr) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    if Path::new(name).extension().is_none() {
        for ext in ["exe", "cmd", "bat"] {
            let mut candidate = name.to_os_string();
            candidate.push(".");
            candidate.push(ext);
            let p = dir.join(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(windows)]
fn find_in_path_env(name: &OsStr, path_env: Option<&OsStr>) -> Option<PathBuf> {
    path_env.and_then(|p| env::split_paths(p).find_map(|d| find_win_in_dir(&d, name)))
}

#[cfg(windows)]
fn resolve_agy_binary(
    agy_bin: Option<&OsStr>,
    path_env: Option<&OsStr>,
    home: &Path,
) -> Result<PathBuf> {
    resolve_agy_binary_win(agy_bin, path_env, home, env::var_os("LOCALAPPDATA").as_deref())
}

#[cfg(windows)]
fn resolve_agy_binary_win(
    agy_bin: Option<&OsStr>,
    path_env: Option<&OsStr>,
    home: &Path,
    local_app_data: Option<&OsStr>,
) -> Result<PathBuf> {
    if let Some(p) = agy_bin {
        let s = p.to_string_lossy();
        let has_sep = s.contains('\\') || s.contains('/') || s.contains(':');
        let resolved = if !has_sep {
            find_in_path_env(p, path_env)
                .ok_or_else(|| anyhow!("AGY_BIN {} not found in PATH", Path::new(p).display()))?
        } else {
            let direct = PathBuf::from(p);
            if direct.is_file() {
                direct
            } else if direct.extension().is_none() {
                ["exe", "cmd", "bat"]
                    .into_iter()
                    .map(|ext| direct.with_extension(ext))
                    .find(|c| c.is_file())
                    .unwrap_or(direct)
            } else {
                direct
            }
        };
        ensure_executable(&resolved, "AGY_BIN")?;
        return Ok(resolved);
    }
    if let Some(local_app) = local_app_data {
        let candidate = Path::new(local_app).join("agy").join("bin").join("agy.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let local_bin = home.join(".local").join("bin").join("agy.exe");
    if local_bin.is_file() {
        return Ok(local_bin);
    }
    find_in_path_env(OsStr::new("agy.exe"), path_env)
        .ok_or_else(|| anyhow!("agy.exe not found; set AGY_BIN"))
}

pub(crate) fn agy_binary(paths: &Paths) -> Result<PathBuf> {
    let agy_bin = env::var_os("AGY_BIN");
    let path_env = env::var_os("PATH");
    let agy = resolve_agy_binary(agy_bin.as_deref(), path_env.as_deref(), &paths.home)?;
    std::path::absolute(&agy).context("resolve agy path")
}

#[derive(Clone, Copy)]
pub(crate) enum Backend<'a> {
    #[cfg(any(all(test, unix), target_os = "linux"))]
    Helper(&'a str),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Profile(&'a Paths),
}

impl Backend<'_> {
    fn describe(self) -> String {
        match self {
            #[cfg(any(all(test, unix), target_os = "linux"))]
            Self::Helper(path) => {
                format!("start {path} (run agy-accounts install-helper or make install)")
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Self::Profile(_) => "start agy with the account's Gemini directory".into(),
        }
    }

    fn command(self, account: u32, agy: &Path) -> Command {
        match self {
            #[cfg(any(all(test, unix), target_os = "linux"))]
            Self::Helper(helper) => {
                let mut cmd = Command::new(helper);
                cmd.arg(account.to_string())
                    .arg(std::process::id().to_string())
                    .arg(agy);
                cmd
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Self::Profile(paths) => crate::setup::command(agy, &paths.account(account).gemini),
        }
    }
}

#[cfg(target_os = "linux")]
fn mount_helper_path() -> String {
    format!(
        "/usr/local/libexec/agy-mount-{}",
        rustix::process::getuid().as_raw()
    )
}

fn trusted_workspaces(cwd: &Path) -> Vec<String> {
    let mut v = vec![cwd.display().to_string()];
    if let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stderr(Stdio::null())
        .output()
    {
        let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !root.is_empty() && !v.contains(&root) {
            v.push(root);
        }
    }
    v
}

fn build_command(
    backend: Backend<'_>,
    account: u32,
    agy: &Path,
    cwd: &Path,
    agy_args: &[OsString],
) -> Command {
    let mut cmd = backend.command(account, agy);
    let trust = serde_json::json!({ "trustedWorkspaces": trusted_workspaces(cwd) }).to_string();
    cmd.env(ACCOUNT_ENV, account.to_string())
        .env_remove(INTERNAL_CLI_ENV);
    #[cfg(windows)]
    cmd.env_remove(DAEMON_LOG_ENV);
    cmd.arg("--dangerously-skip-permissions")
        .arg("--settings")
        .arg(trust)
        .args(agy_args);
    cmd
}

#[cfg(unix)]
fn wait_for_child(mut child: std::process::Child) -> Result<i32> {
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let status = child.wait()?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

#[cfg(windows)]
unsafe extern "system" fn ignore_ctrl_c(ctrl_type: u32) -> windows_sys::Win32::Foundation::BOOL {
    use windows_sys::Win32::System::Console::CTRL_C_EVENT;
    if ctrl_type == CTRL_C_EVENT { 1 } else { 0 }
}

#[cfg(windows)]
fn wait_for_child(mut child: std::process::Child) -> Result<i32> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe {
        SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1);
    }
    let status = child.wait()?;
    Ok(status.code().unwrap_or(1))
}

pub fn run(paths: &Paths, account: u32, agy_args: Vec<OsString>) -> Result<i32> {
    if let Some(cur) = env::var_os(ACCOUNT_ENV) {
        bail!(
            "already inside an agy-accounts session (account {}); nested launches are not supported",
            cur.to_string_lossy()
        );
    }
    crate::home::validate(&paths.home)?;
    crate::setup::preflight(paths, account)?;
    let agy = agy_binary(paths)?;
    #[cfg(target_os = "linux")]
    let backend = Backend::Helper(&mount_helper_path());
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let backend = {
        crate::setup::check_cli(paths, &agy, &agy_args)?;
        Backend::Profile(paths)
    };
    run_with_backend(paths, account, agy_args, backend, &agy)
}

pub(crate) fn run_with_backend(
    paths: &Paths,
    account: u32,
    agy_args: Vec<OsString>,
    backend: Backend<'_>,
    agy: &Path,
) -> Result<i32> {
    let cwd = env::current_dir().context("current directory")?;
    let (writer, reader) = register(paths, account, &cwd)?;
    let mut cmd = build_command(backend, account, agy, &cwd, &agy_args);
    let child = cmd.spawn().with_context(|| backend.describe())?;
    let code = wait_for_child(child)?;
    drop(writer);
    drop(reader);
    Ok(code)
}

pub fn run_auto(paths: &Paths, agy_args: Vec<OsString>) -> Result<i32> {
    if agy_args == ["--version"] {
        #[cfg(unix)]
        return Err(Command::new(agy_binary(paths)?).arg("--version").exec())
            .context("exec agy --version");
        #[cfg(windows)]
        {
            let child = Command::new(agy_binary(paths)?)
                .arg("--version")
                .spawn()
                .context("spawn agy --version")?;
            return wait_for_child(child);
        }
    }
    if let Some(cur) = env::var_os(ACCOUNT_ENV) {
        bail!(
            "already inside an agy-accounts session (account {}); nested launches are not supported",
            cur.to_string_lossy()
        );
    }
    crate::home::validate(&paths.home)?;
    let agy = agy_binary(paths)?;
    #[cfg(target_os = "linux")]
    let helper = mount_helper_path();
    #[cfg(target_os = "linux")]
    let backend = {
        ensure_executable(
            Path::new(&helper),
            "mount helper (run agy-accounts install-helper or make install)",
        )?;
        Backend::Helper(&helper)
    };
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let backend = {
        crate::setup::check_cli(paths, &agy, &agy_args)?;
        Backend::Profile(paths)
    };
    let interactive = select::is_interactive(
        &agy_args,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    );
    let mut stderr = std::io::stderr();
    run_auto_with_backend(
        paths,
        agy_args,
        backend,
        &agy,
        true,
        interactive,
        &mut stderr,
    )
}

pub(crate) fn run_auto_with_backend<W: std::io::Write>(
    paths: &Paths,
    agy_args: Vec<OsString>,
    backend: Backend<'_>,
    agy: &Path,
    run_preflight: bool,
    interactive: bool,
    err_out: &mut W,
) -> Result<i32> {
    let resolved = select::resolve_model(&agy_args, paths)?;
    ensure_executable(agy, "agy")?;
    let cwd = env::current_dir().context("current directory")?;
    let acquired = match acquire(paths, &resolved, &cwd)? {
        AcquireOutcome::Acquired(a) => a,
        AcquireOutcome::Failed(report) => {
            let _ = writeln!(err_out, "agyc: {}", select::format_failure(&report));
            return Ok(1);
        }
    };
    let (mut writer, reader) = acquired.conn;
    if run_preflight
        && let Err(e) = crate::setup::preflight(paths, acquired.account)
    {
        let _ = proto::send(
            &mut writer,
            &Request::ReleaseReservation {
                reservation_id: acquired.reservation_id,
            },
        );
        drop(writer);
        drop(reader);
        return Err(e);
    }
    let mut cmd = build_command(backend, acquired.account, agy, &cwd, &agy_args);
    if interactive && let Some(line) = select::format_launch_line(&acquired.report) {
        let _ = writeln!(err_out, "{line}");
    }
    let child = match cmd.spawn().with_context(|| backend.describe()) {
        Ok(c) => c,
        Err(e) => {
            let _ = proto::send(
                &mut writer,
                &Request::ReleaseReservation {
                    reservation_id: acquired.reservation_id,
                },
            );
            drop(writer);
            drop(reader);
            return Err(e);
        }
    };
    let _ = proto::send(
        &mut writer,
        &Request::CommitReservation {
            reservation_id: acquired.reservation_id,
        },
    );
    let code = wait_for_child(child)?;
    drop(writer);
    drop(reader);
    Ok(code)
}

/// Preview selection through the daemon (so live reservations, instance counts
/// and on-demand refresh match `agyc`).
pub fn preview_select(paths: &Paths, resolved: &ResolvedModel) -> Result<SelectionReport> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let attempt = (|| -> Result<Option<SelectionReport>> {
            let stream = connect_or_spawn(paths)?;
            let mut writer = stream.try_clone()?;
            let mut reader = BufReader::new(stream);
            let req = Request::Select {
                model: resolved.model.clone(),
                model_source: resolved.source.clone(),
                group: resolved.group,
            };
            if proto::send(&mut writer, &req).is_err() {
                return Ok(None);
            }
            match proto::recv::<_, Response>(&mut reader) {
                Ok(Some(Response::Selection(report))) => Ok(Some(*report)),
                Ok(Some(Response::Error { message })) => bail!("daemon: {message}"),
                Ok(Some(other)) => bail!("unexpected daemon reply: {other:?}"),
                Ok(None) | Err(_) => Ok(None),
            }
        })()?;
        if let Some(report) = attempt {
            return Ok(report);
        }
        if Instant::now() > deadline {
            bail!(
                "daemon kept closing the connection; see {}",
                paths.log().display()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub(crate) type Registration = (ipc::Stream, BufReader<ipc::Stream>);

pub(crate) struct AcquiredSession {
    pub(crate) account: u32,
    pub(crate) reservation_id: u64,
    pub(crate) report: SelectionReport,
    pub(crate) conn: Registration,
}

pub(crate) enum AcquireOutcome {
    Acquired(AcquiredSession),
    Failed(SelectionReport),
}

pub(crate) fn acquire(
    paths: &Paths,
    resolved: &ResolvedModel,
    cwd: &Path,
) -> Result<AcquireOutcome> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let attempt = (|| -> Result<Option<AcquireOutcome>> {
            let stream = connect_or_spawn(paths)?;
            let mut writer = stream.try_clone()?;
            let mut reader = BufReader::new(stream);
            let req = Request::Acquire {
                model: resolved.model.clone(),
                model_source: resolved.source.clone(),
                group: resolved.group,
                pid: std::process::id(),
                cwd: cwd.display().to_string(),
            };
            if proto::send(&mut writer, &req).is_err() {
                return Ok(None);
            }
            match proto::recv::<_, Response>(&mut reader) {
                Ok(Some(Response::Acquired {
                    account,
                    reservation_id,
                    mountpoint,
                    report,
                })) => {
                    let expected = paths.account(account).mnt;
                    if Path::new(&mountpoint) != expected {
                        let _ = proto::send(
                            &mut writer,
                            &Request::ReleaseReservation { reservation_id },
                        );
                        bail!("daemon returned unexpected mountpoint {mountpoint}");
                    }
                    Ok(Some(AcquireOutcome::Acquired(AcquiredSession {
                        account,
                        reservation_id,
                        report: *report,
                        conn: (writer, reader),
                    })))
                }
                Ok(Some(Response::AcquireFailed(report))) => {
                    Ok(Some(AcquireOutcome::Failed(*report)))
                }
                Ok(Some(Response::Error { message })) => bail!("daemon: {message}"),
                Ok(Some(other)) => bail!("unexpected daemon reply: {other:?}"),
                Ok(None) | Err(_) => Ok(None),
            }
        })()?;
        if let Some(outcome) = attempt {
            return Ok(outcome);
        }
        if Instant::now() > deadline {
            bail!(
                "daemon kept closing the connection; see {}",
                paths.log().display()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Register this instance. A connection dropped before the reply (the daemon
/// was handing over or exiting) is retried with a fresh connection.
fn register(paths: &Paths, account: u32, cwd: &Path) -> Result<Registration> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let attempt = (|| -> Result<Option<Registration>> {
            let stream = connect_or_spawn(paths)?;
            let mut writer = stream.try_clone()?;
            let mut reader = BufReader::new(stream);
            let req = Request::Register {
                account,
                pid: std::process::id(),
                cwd: cwd.display().to_string(),
            };
            if proto::send(&mut writer, &req).is_err() {
                return Ok(None);
            }
            match proto::recv::<_, Response>(&mut reader) {
                Ok(Some(Response::Ready { mountpoint })) => {
                    // Never bind a path the daemon names; use the known one.
                    let expected = paths.account(account).mnt;
                    if Path::new(&mountpoint) != expected {
                        bail!("daemon returned unexpected mountpoint {mountpoint}");
                    }
                    Ok(Some((writer, reader)))
                }
                Ok(Some(Response::Error { message })) => bail!("daemon: {message}"),
                Ok(Some(other)) => bail!("unexpected daemon reply: {other:?}"),
                Ok(None) | Err(_) => Ok(None),
            }
        })()?;
        if let Some(r) = attempt {
            return Ok(r);
        }
        if Instant::now() > deadline {
            bail!(
                "daemon kept closing the connection; see {}",
                paths.log().display()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn normalize_argv0_stem(argv0: &OsStr) -> Option<String> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    #[cfg(windows)]
    {
        let lower = name.to_ascii_lowercase();
        Some(lower.strip_suffix(".exe").unwrap_or(&lower).to_string())
    }
    #[cfg(not(windows))]
    {
        Some(name.to_string())
    }
}

pub fn is_auto_argv0(argv0: &OsStr) -> bool {
    normalize_argv0_stem(argv0).as_deref() == Some("agyc")
}

pub fn account_from_argv0(argv0: &OsStr) -> Option<u32> {
    let name = normalize_argv0_stem(argv0)?;
    let n = name.strip_prefix("agy-")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) || n.starts_with('0') {
        return None;
    }
    n.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_account_and_auto_links() {
        assert!(is_auto_argv0(OsStr::new("/home/u/.local/bin/agyc")));
        assert!(is_auto_argv0(OsStr::new("agyc")));
        assert!(!is_auto_argv0(OsStr::new("agy-1")));
        assert!(!is_auto_argv0(OsStr::new("agy-accounts")));
        assert_eq!(
            account_from_argv0(OsStr::new("/home/u/.local/bin/agy-2")),
            Some(2)
        );
        assert_eq!(account_from_argv0(OsStr::new("agy-12")), Some(12));
        assert_eq!(account_from_argv0(OsStr::new("agy-0")), None);
        assert_eq!(account_from_argv0(OsStr::new("agy-accounts")), None);
        assert_eq!(account_from_argv0(OsStr::new("agy")), None);

        #[cfg(windows)]
        {
            assert!(is_auto_argv0(OsStr::new(r"C:\Users\u\.local\bin\agyc.exe")));
            assert!(is_auto_argv0(OsStr::new("AGYC.EXE")));
            assert_eq!(
                account_from_argv0(OsStr::new(r"C:\Users\u\.local\bin\agy-3.exe")),
                Some(3)
            );
            assert_eq!(account_from_argv0(OsStr::new("AGY-15.EXE")), Some(15));
            assert_eq!(account_from_argv0(OsStr::new("agy-accounts.exe")), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolves_bare_agy_bin_via_path_and_checks_executability() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("agy-bin-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let wrapper = bin_dir.join("agy-wrapper");
        std::fs::write(&wrapper, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let nonexec = bin_dir.join("agy-nonexec");
        std::fs::write(&nonexec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&nonexec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let resolved = resolve_agy_binary(
            Some(OsStr::new("agy-wrapper")),
            Some(bin_dir.as_os_str()),
            &dir,
        )
        .unwrap();
        assert_eq!(resolved, wrapper);

        assert!(
            resolve_agy_binary(
                Some(OsStr::new("agy-nonexec")),
                Some(bin_dir.as_os_str()),
                &dir,
            )
            .is_err()
        );
        assert!(
            resolve_agy_binary(Some(nonexec.as_os_str()), Some(bin_dir.as_os_str()), &dir).is_err()
        );
        assert!(
            resolve_agy_binary(
                Some(OsStr::new("missing-wrapper")),
                Some(bin_dir.as_os_str()),
                &dir,
            )
            .is_err()
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn resolves_windows_agy_binary_priority_order() {
        let dir = std::env::temp_dir().join(format!("agy-win-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let local_app = dir.join("LocalAppData");
        let local_agy = local_app.join("agy").join("bin").join("agy.exe");
        let dot_local_agy = dir.join(".local").join("bin").join("agy.exe");
        let path_dir1 = dir.join("pathbin1");
        let path_dir2 = dir.join("pathbin2");
        let path_cmd = path_dir1.join("agy.cmd");
        let path_exe = path_dir2.join("agy.exe");
        let custom_agy = path_dir1.join("my-agy.cmd");
        std::fs::create_dir_all(local_agy.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dot_local_agy.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&path_dir1).unwrap();
        std::fs::create_dir_all(&path_dir2).unwrap();
        std::fs::write(&local_agy, b"").unwrap();
        std::fs::write(&dot_local_agy, b"").unwrap();
        std::fs::write(&path_cmd, b"").unwrap();
        std::fs::write(&path_exe, b"").unwrap();
        std::fs::write(&custom_agy, b"").unwrap();
        let joined_path = env::join_paths([&path_dir1, &path_dir2]).unwrap();

        // 1. Bare AGY_BIN resolves via PATH with .cmd extension.
        assert_eq!(
            resolve_agy_binary_win(
                Some(OsStr::new("my-agy")),
                Some(joined_path.as_os_str()),
                &dir,
                Some(local_app.as_os_str()),
            )
            .unwrap(),
            custom_agy
        );

        // 2. Default prefers %LOCALAPPDATA%\agy\bin\agy.exe.
        assert_eq!(
            resolve_agy_binary_win(
                None,
                Some(joined_path.as_os_str()),
                &dir,
                Some(local_app.as_os_str()),
            )
            .unwrap(),
            local_agy
        );

        // 3. Falls back to %USERPROFILE%\.local\bin\agy.exe when LocalAppData copy absent.
        std::fs::remove_file(&local_agy).unwrap();
        assert_eq!(
            resolve_agy_binary_win(
                None,
                Some(joined_path.as_os_str()),
                &dir,
                Some(local_app.as_os_str()),
            )
            .unwrap(),
            dot_local_agy
        );

        // 4. Default PATH search skips agy.cmd in dir1 and finds agy.exe in dir2.
        std::fs::remove_file(&dot_local_agy).unwrap();
        assert_eq!(
            resolve_agy_binary_win(
                None,
                Some(joined_path.as_os_str()),
                &dir,
                Some(local_app.as_os_str()),
            )
            .unwrap(),
            path_exe
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
