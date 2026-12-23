//! Explicit daemon lifecycle commands. A stop acknowledgement precedes teardown.
//!
//! Stopping never depends on the daemon's cooperation: one that drops the
//! request, does not answer or does not exit is ended by signal. The daemon
//! lock identifies the process, so this also works once its socket is gone.
use std::fs;
use std::io::BufReader;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, Signal};
use serde_json::json;

use crate::paths::Paths;
use crate::proto::{self, Request, Response};
use crate::{launcher, request};

/// A healthy daemon can hold the setup lock for a while as it unmounts.
const STOP_REPLY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
const STATUS_REPLY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
const EXIT_WAIT: Duration = Duration::from_secs(15);
/// A daemon removes its socket shortly before it exits.
const EXIT_GRACE: Duration = Duration::from_secs(1);
const SIGNAL_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    NotRunning,
    Gracefully,
    Killed(Pid),
}

/// Who holds the daemon lock.
enum Holder {
    Nobody,
    /// Held, but not by a process known to be the daemon.
    Unidentified,
    Daemon(Process),
}

struct Process {
    pid: Pid,
    /// Keeps the process number from being reused.
    #[cfg(target_os = "linux")]
    pinned: std::os::fd::OwnedFd,
}

fn lock_held(paths: &Paths) -> Result<bool> {
    let lock = match fs::File::open(paths.lock()) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("open daemon lock"),
    };
    match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(false),
        Err(rustix::io::Errno::AGAIN) => Ok(true),
        Err(e) => Err(e).context("inspect daemon lock"),
    }
}

fn holder(paths: &Paths) -> Result<Holder> {
    // Another command may hold the lock for a moment to inspect it, and
    // reading /proc/locks can miss entries while other locks change.
    for _ in 0..10 {
        if !lock_held(paths)? {
            return Ok(Holder::Nobody);
        }
        if let Some(process) = Process::locate(paths)? {
            return Ok(Holder::Daemon(process));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(Holder::Unidentified)
}

fn parse_pid(pid: &str) -> Option<Pid> {
    pid.parse().ok().filter(|p| *p > 0).and_then(Pid::from_raw)
}

#[cfg(target_os = "linux")]
impl Process {
    /// The kernel's own record also covers daemons of earlier versions.
    fn locate(paths: &Paths) -> Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(paths.lock()).context("inspect daemon lock")?;
        let id = format!(
            "{:02x}:{:02x}:{}",
            rustix::fs::major(meta.dev()),
            rustix::fs::minor(meta.dev()),
            meta.ino()
        );
        let locks = fs::read_to_string("/proc/locks").context("read /proc/locks")?;
        let Some(pid) = locks
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .find(|f| f.get(1) == Some(&"FLOCK") && f.get(5) == Some(&id.as_str()))
            .and_then(|f| parse_pid(f[4]))
        else {
            return Ok(None);
        };
        let flags = rustix::process::PidfdFlags::empty();
        let pinned = match rustix::process::pidfd_open(pid, flags) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => return Ok(None),
            Err(e) => return Err(e).context("open daemon process"),
        };
        Ok(is_daemon(pid).then_some(Self { pid, pinned }))
    }

    /// All its descriptors, the lock included, are closed by then.
    fn exited(&self, _paths: &Paths) -> Result<bool> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(&self.pinned, PollFlags::IN)];
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        Ok(poll(&mut fds, Some(&now)).context("watch daemon process")? > 0)
    }

    fn signal(&self, signal: Signal) -> rustix::io::Result<()> {
        rustix::process::pidfd_send_signal(&self.pinned, signal)
    }
}

#[cfg(target_os = "macos")]
impl Process {
    /// Daemons before 0.3.2 leave the lock file empty.
    fn locate(paths: &Paths) -> Result<Option<Self>> {
        let pid = fs::read_to_string(paths.lock()).context("read daemon lock")?;
        Ok(parse_pid(&pid)
            .filter(|pid| is_daemon(*pid))
            .map(|pid| Self { pid }))
    }

    fn exited(&self, paths: &Paths) -> Result<bool> {
        let recorded = fs::read_to_string(paths.lock()).context("read daemon lock")?;
        // A successor records its own number in the same file.
        Ok(!lock_held(paths)? || parse_pid(&recorded) != Some(self.pid))
    }

    fn signal(&self, signal: Signal) -> rustix::io::Result<()> {
        rustix::process::kill_process(self.pid, signal)
    }
}

/// Darwin does not report who holds a flock, so the daemon records itself.
#[cfg(target_os = "macos")]
pub(crate) fn record_pid(lock: impl std::os::fd::AsFd) -> Result<()> {
    rustix::fs::ftruncate(&lock, 0)?;
    rustix::io::pwrite(&lock, std::process::id().to_string().as_bytes(), 0)?;
    Ok(())
}

/// File name of this program, which the daemon runs as well.
fn own_name() -> Option<String> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    Some(exe.file_name()?.to_str()?.to_owned())
}

/// Never signal another program that happens to hold the lock.
#[cfg(target_os = "linux")]
fn is_daemon(pid: Pid) -> bool {
    use std::os::unix::fs::MetadataExt;
    let dir = format!("/proc/{}", pid.as_raw_nonzero());
    let own = fs::metadata(&dir).is_ok_and(|m| m.uid() == rustix::process::getuid().as_raw());
    let args = fs::read(format!("{dir}/cmdline")).unwrap_or_default();
    // An upgrade may have deleted the file that the daemon runs from.
    let program = fs::read_link(format!("{dir}/exe")).is_ok_and(|exe| {
        let name = exe.file_name().and_then(|n| n.to_str());
        name.map(|n| n.trim_end_matches(" (deleted)")) == own_name().as_deref()
    });
    own && program && args.split(|b| *b == 0).nth(1) == Some(b"daemon")
}

#[cfg(target_os = "macos")]
fn is_daemon(pid: Pid) -> bool {
    let Ok(out) = std::process::Command::new("/bin/ps")
        .args(["-ww", "-o", "uid=,ucomm=,args=", "-p"])
        .arg(pid.as_raw_nonzero().to_string())
        .output()
    else {
        return false;
    };
    let line = String::from_utf8_lossy(&out.stdout);
    // The launcher and handover both start it as `agy-accounts daemon`.
    let mut fields = line.split_whitespace();
    let own = fields.next() == Some(&rustix::process::getuid().as_raw().to_string());
    // The kernel keeps at most 16 bytes of the program name.
    let program = own_name().is_some_and(|n| fields.next() == Some(n.get(..16).unwrap_or(&n)));
    own && program && fields.nth(1) == Some("daemon")
}

/// Wait until `daemon` is gone. A successor that another command starts
/// meanwhile is a different process, and must not be touched.
fn wait_gone(paths: &Paths, daemon: &Holder, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let gone = match daemon {
            Holder::Nobody => true,
            Holder::Unidentified => !lock_held(paths)?,
            Holder::Daemon(process) => process.exited(paths)?,
        };
        if gone || Instant::now() >= deadline {
            return Ok(gone);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// `request` with a bound on the whole exchange. Even connecting blocks once
/// a hung daemon's backlog is full, hence a thread rather than socket timeouts.
fn ask(paths: &Paths, req: Request, timeout: Duration) -> Result<Option<Response>> {
    let (tx, rx) = mpsc::channel();
    let paths = paths.clone();
    thread::spawn(move || tx.send(request(&paths, &req)));
    rx.recv_timeout(timeout)
        .context("daemon did not answer in time")?
}

fn ensure_no_sessions(paths: &Paths) -> Result<()> {
    let Ok(Some(Response::Status(report))) = ask(paths, Request::Status, STATUS_REPLY) else {
        bail!(
            "daemon is not responding, so running agy sessions cannot be checked; \
             use --force to end it and interrupt any sessions"
        );
    };
    let sessions = report.sessions();
    ensure!(
        sessions.is_empty(),
        "daemon is not responding to stop and {} agy instance(s) still running ({}); \
         use --force to end it and interrupt them",
        sessions.len(),
        sessions.join("; ")
    );
    Ok(())
}

fn kill(paths: &Paths, daemon: &Holder) -> Result<Pid> {
    let Holder::Daemon(process) = daemon else {
        bail!("daemon is not responding and its process cannot be identified; end it manually");
    };
    for signal in [Signal::TERM, Signal::KILL] {
        match process.signal(signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => (),
            Err(e) => return Err(e).context("signal daemon"),
        }
        if wait_gone(paths, daemon, SIGNAL_WAIT)? {
            return Ok(process.pid);
        }
    }
    bail!("daemon (pid {}) did not exit after SIGKILL", process.pid)
}

/// Stop the daemon and wait until it is gone, whatever state it is in.
/// Without `force`, refuse while sessions run or cannot be ruled out.
pub fn stop(paths: &Paths, force: bool) -> Result<Stopped> {
    let daemon = holder(paths)?;
    match ask(paths, Request::Stop { force }, STOP_REPLY) {
        Ok(Some(Response::Stopping)) => {
            if wait_gone(paths, &daemon, EXIT_WAIT)? {
                return Ok(Stopped::Gracefully);
            }
        }
        Ok(Some(Response::Error { message })) if !force => bail!("{message}"),
        reply => {
            if wait_gone(paths, &daemon, EXIT_GRACE)? {
                return match reply {
                    Ok(None) => Ok(Stopped::NotRunning),
                    Ok(Some(other)) => bail!("unexpected daemon reply: {other:?}"),
                    Err(e) if matches!(daemon, Holder::Nobody) => Err(e),
                    Err(_) => Ok(Stopped::Gracefully),
                };
            }
            if !force {
                ensure_no_sessions(paths)?;
            }
        }
    }
    kill(paths, &daemon).map(Stopped::Killed)
}

fn start(paths: &Paths) -> Result<u32> {
    let mut stream = launcher::connect_or_spawn(paths)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    proto::send(&mut stream, &Request::Status)?;
    match proto::recv(&mut BufReader::new(stream))? {
        Some(Response::Status(report)) => Ok(report.daemon_pid),
        Some(Response::Error { message }) => bail!("{message}"),
        Some(other) => bail!("unexpected daemon reply: {other:?}"),
        None => bail!("daemon exited during startup"),
    }
}

fn start_or_restart(paths: &Paths, restart: Option<bool>) -> Result<(u32, String)> {
    let mut note = String::new();
    if let Some(force) = restart {
        // Never stop a daemon from a context where spawning its replacement is forbidden.
        launcher::check_spawn_allowed()?;
        if let Stopped::Killed(old) = stop(paths, force)? {
            note = format!("; ended unresponsive daemon (pid {old})");
        }
    }
    let pid = start(paths)?;
    Ok((pid, format!("daemon running (pid {pid}){note}")))
}

pub fn run(paths: &Paths, restart: Option<bool>, as_json: bool) -> Result<i32> {
    let (pid, message) = match start_or_restart(paths, restart) {
        Ok((pid, message)) => (Some(pid), message),
        Err(e) => (None, format!("{e:#}")),
    };
    if as_json {
        println!(
            "{}",
            json!({"ok":pid.is_some(),"message":message,"daemon_pid":pid})
        );
    } else if pid.is_some() {
        println!("{message}");
    } else {
        eprintln!("agy-accounts: {message}");
    }
    Ok(i32::from(pid.is_none()))
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
