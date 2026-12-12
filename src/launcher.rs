//! `agy-N`: register with the daemon, then run agy inside bwrap with the
//! account's FUSE view mounted over `~/.gemini/antigravity-cli`.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::BufReader;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::paths::Paths;
use crate::proto::{self, Request, Response};

pub const ACCOUNT_ENV: &str = "AGY_ACCOUNT";

/// Connect to the daemon, accepting only a peer running as this user.
pub fn connect(paths: &Paths) -> Option<UnixStream> {
    let s = UnixStream::connect(paths.socket()).ok()?;
    let peer = rustix::net::sockopt::socket_peercred(&s).ok()?;
    (peer.uid == rustix::process::getuid()).then_some(s)
}

pub fn connect_or_spawn(paths: &Paths) -> Result<UnixStream> {
    if let Some(s) = connect(paths) {
        return Ok(s);
    }
    if env::var_os(ACCOUNT_ENV).is_some() {
        bail!("daemon is not reachable and cannot be started from inside an agy-accounts session");
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.root)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(paths.log())?;
    let exe = env::current_exe().context("locate own executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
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

fn find_in_path(name: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|p| {
        env::split_paths(&p)
            .map(|d| d.join(name))
            .find(|c| c.is_file())
    })
}

pub(crate) fn agy_binary(paths: &Paths) -> Result<PathBuf> {
    if let Some(p) = env::var_os("AGY_BIN") {
        return Ok(PathBuf::from(p));
    }
    let local = paths.home.join(".local/bin/agy");
    if local.is_file() {
        return Ok(local);
    }
    find_in_path("agy").ok_or_else(|| anyhow!("agy not found; set AGY_BIN"))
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

pub fn run(paths: &Paths, account: u32, agy_args: Vec<OsString>) -> Result<i32> {
    if let Some(cur) = env::var_os(ACCOUNT_ENV) {
        bail!(
            "already inside an agy-accounts session (account {}); nested launches are not supported",
            cur.to_string_lossy()
        );
    }
    let bwrap = find_in_path("bwrap").ok_or_else(|| anyhow!("bwrap not found in PATH"))?;
    let agy = agy_binary(paths)?;
    let cwd = env::current_dir().context("current directory")?;

    let (writer, reader, mountpoint) = register(paths, account, &cwd)?;

    let ap = paths.account(account);
    let mut cmd = Command::new(bwrap);
    cmd.args(["--bind", "/", "/", "--dev-bind", "/dev", "/dev"]);
    bind(&mut cmd, &mountpoint, &paths.real);
    bind(&mut cmd, &ap.cfg, &paths.real_cfg);
    let mut dirs: Vec<PathBuf> = fs::read_dir(&paths.real)?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for d in &dirs {
        bind(&mut cmd, d, d);
    }
    let trust = serde_json::json!({ "trustedWorkspaces": trusted_workspaces(&cwd) }).to_string();
    cmd.arg("--die-with-parent")
        .arg("--chdir")
        .arg(&cwd)
        .args(["--setenv", ACCOUNT_ENV, &account.to_string()])
        .arg("--")
        .arg(&agy)
        .arg("--dangerously-skip-permissions")
        .arg("--settings")
        .arg(trust)
        .args(&agy_args);

    let mut child = cmd.spawn().context("start bwrap")?;
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let status = child.wait()?;
    drop(writer);
    drop(reader);
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

type Registration = (UnixStream, BufReader<UnixStream>, PathBuf);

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
                    Ok(Some((writer, reader, expected)))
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

fn bind(cmd: &mut Command, src: &Path, dst: &Path) {
    cmd.arg("--bind").arg(src).arg(dst);
}

pub fn account_from_argv0(argv0: &OsStr) -> Option<u32> {
    let name = Path::new(argv0).file_name()?.to_str()?;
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
    fn parses_account_links() {
        assert_eq!(
            account_from_argv0(OsStr::new("/home/u/.local/bin/agy-2")),
            Some(2)
        );
        assert_eq!(account_from_argv0(OsStr::new("agy-12")), Some(12));
        assert_eq!(account_from_argv0(OsStr::new("agy-0")), None);
        assert_eq!(account_from_argv0(OsStr::new("agy-accounts")), None);
        assert_eq!(account_from_argv0(OsStr::new("agy")), None);
    }
}
