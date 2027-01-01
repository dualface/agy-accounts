//! Explicit daemon lifecycle commands. A stop acknowledgement precedes teardown.
//!
//! Stopping never depends on the daemon's cooperation: one that drops the
//! request, does not answer or does not exit is ended by signal/termination.
//! The daemon lock identifies the process, so this also works once its IPC
//! endpoint is gone.
use std::fs;
use std::io::BufReader;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use rustix::fs::{FlockOperation, flock};
#[cfg(unix)]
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

/// On Windows, LockFileEx is mandatory. Lock a byte far past the PID text so
/// another process can read the PID while probing the lock range independently.
#[cfg(windows)]
const WIN_LOCK_OFFSET: u32 = 0x0001_0000;

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    NotRunning,
    Gracefully,
    Killed(u32),
}

/// Who holds the daemon lock.
enum Holder {
    Nobody,
    /// Held, but not by a process known to be the daemon.
    Unidentified,
    Daemon(Process),
}

#[cfg(unix)]
struct Process {
    pid: Pid,
    /// Keeps the process number from being reused.
    #[cfg(target_os = "linux")]
    pinned: std::os::fd::OwnedFd,
}

#[cfg(windows)]
struct Process {
    pid: u32,
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for Process {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn open_lock_file(path: &std::path::Path) -> Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
        .with_context(|| format!("open lock {}", path.display()))
}

#[cfg(windows)]
pub(crate) fn try_lock_exclusive(file: &fs::File) -> Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, GetLastError, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = WIN_LOCK_OFFSET;
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_LOCK_VIOLATION {
        return Ok(false);
    }
    Err(std::io::Error::from_raw_os_error(err as i32)).context("LockFileEx")
}

#[cfg(windows)]
fn unlock_exclusive(file: &fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = WIN_LOCK_OFFSET;
    unsafe {
        UnlockFileEx(file.as_raw_handle() as HANDLE, 0, 1, 0, &mut ov);
    }
}

#[cfg(windows)]
pub(crate) fn record_pid(mut lock: &fs::File) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    lock.set_len(0)?;
    lock.seek(SeekFrom::Start(0))?;
    lock.write_all(std::process::id().to_string().as_bytes())?;
    lock.flush()?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn acquire_daemon_lock(paths: &Paths) -> Result<Option<std::os::fd::OwnedFd>> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(paths.lock())?;
    if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    record_pid(&lock)?;
    Ok(Some(std::os::fd::OwnedFd::from(lock)))
}

#[cfg(windows)]
pub(crate) struct WinDaemonHandles {
    _lock: fs::File,
    _log: Option<fs::File>,
}

#[cfg(windows)]
pub(crate) fn acquire_daemon_lock(paths: &Paths) -> Result<Option<WinDaemonHandles>> {
    let _log = attach_daemon_log_if_detached(paths)?;
    crate::home::validate(&paths.home)?;
    crate::setup::runtime(paths)?;
    let lock_path = paths.lock();
    crate::paths::check_file(&lock_path)?;
    let _lock = open_lock_file(&lock_path)?;
    if !try_lock_exclusive(&_lock)? {
        return Ok(None);
    }
    record_pid(&_lock)?;
    Ok(Some(WinDaemonHandles { _lock, _log }))
}

/// When spawned detached by `connect_or_spawn` with `bInheritHandles = FALSE`,
/// bind `STD_ERROR_HANDLE` to `daemon.log` so `log!` writes there directly
/// without inheriting any parent shell stdout/stderr pipes.
#[cfg(windows)]
pub(crate) fn attach_daemon_log_if_detached(paths: &Paths) -> Result<Option<fs::File>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, SetStdHandle};

    if std::env::var_os(crate::launcher::DAEMON_LOG_ENV).is_none() {
        return Ok(None);
    }
    crate::setup::private_root(paths)?;
    let log_path = paths.log();
    crate::paths::check_file(&log_path)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, file.as_raw_handle() as HANDLE);
    }
    Ok(Some(file))
}

#[cfg(unix)]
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

#[cfg(windows)]
fn lock_held(paths: &Paths) -> Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    let lock = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(paths.lock())
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("open daemon lock"),
    };
    if try_lock_exclusive(&lock)? {
        unlock_exclusive(&lock);
        Ok(false)
    } else {
        Ok(true)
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

#[cfg(unix)]
fn parse_pid(pid: &str) -> Option<Pid> {
    pid.trim()
        .parse()
        .ok()
        .filter(|p| *p > 0)
        .and_then(Pid::from_raw)
}

#[cfg(windows)]
fn parse_pid_u32(pid: &str) -> Option<u32> {
    pid.trim().parse().ok().filter(|p| *p > 0)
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

    fn pid_u32(&self) -> u32 {
        self.pid.as_raw_nonzero().get() as u32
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

    fn pid_u32(&self) -> u32 {
        self.pid.as_raw_nonzero().get() as u32
    }
}

#[cfg(windows)]
impl Process {
    fn locate(paths: &Paths) -> Result<Option<Self>> {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        };

        let mut f = match fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(paths.lock())
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("read daemon lock"),
        };
        let mut raw = String::new();
        f.read_to_string(&mut raw).context("read daemon lock")?;
        let Some(pid) = parse_pid_u32(&raw) else {
            return Ok(None);
        };
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return Ok(None);
        }
        if !is_daemon_win(handle) {
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self { pid, handle }))
    }

    fn exited(&self, _paths: &Paths) -> Result<bool> {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        Ok(unsafe { WaitForSingleObject(self.handle, 0) } == WAIT_OBJECT_0)
    }

    fn terminate(&self) -> Result<()> {
        use windows_sys::Win32::System::Threading::TerminateProcess;
        if self.exited_raw() {
            return Ok(());
        }
        if unsafe { TerminateProcess(self.handle, 1) } == 0 && !self.exited_raw() {
            return Err(std::io::Error::last_os_error()).context("TerminateProcess");
        }
        Ok(())
    }

    fn exited_raw(&self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    fn pid_u32(&self) -> u32 {
        self.pid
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

/// Verify that `handle` belongs to the current `TokenUser` SID and runs an
/// `agy-accounts` executable image (`agy-accounts.exe`, `agy-<N>.exe`, `agyc.exe`,
/// or the current test binary name).
#[cfg(windows)]
fn is_daemon_win(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use std::path::Path;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{OpenProcessToken, QueryFullProcessImageNameW};

    // 1. Verify process owner matches current TokenUser SID.
    let mut token: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(handle, TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    let same_user = if needed > 0 {
        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok != 0 {
            let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
            let sid_len = unsafe { GetLengthSid(user.User.Sid) } as usize;
            let proc_sid = unsafe { std::slice::from_raw_parts(user.User.Sid.cast::<u8>(), sid_len) };
            agy_accounts::win_sec::current_user_sid_bytes()
                .is_ok_and(|me| agy_accounts::win_sec::equal_sid(proc_sid, &me))
        } else {
            false
        }
    } else {
        false
    };
    unsafe {
        CloseHandle(token);
    }
    if !same_user {
        return false;
    }

    // 2. Verify executable image name belongs to agy-accounts (or current binary).
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return false;
    }
    let image = String::from_utf16_lossy(&buf[..len as usize]);
    let Some(name) = Path::new(&image).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if own_name().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
        return true;
    }
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name);
    stem.eq_ignore_ascii_case("agy-accounts")
        || crate::launcher::is_auto_argv0(std::ffi::OsStr::new(name))
        || crate::launcher::account_from_argv0(std::ffi::OsStr::new(name)).is_some()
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

#[cfg(unix)]
fn kill(paths: &Paths, daemon: &Holder) -> Result<u32> {
    let Holder::Daemon(process) = daemon else {
        bail!("daemon is not responding and its process cannot be identified; end it manually");
    };
    for signal in [Signal::TERM, Signal::KILL] {
        match process.signal(signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => (),
            Err(e) => return Err(e).context("signal daemon"),
        }
        if wait_gone(paths, daemon, SIGNAL_WAIT)? {
            return Ok(process.pid_u32());
        }
    }
    bail!("daemon (pid {}) did not exit after SIGKILL", process.pid_u32())
}

#[cfg(windows)]
fn kill(paths: &Paths, daemon: &Holder) -> Result<u32> {
    let Holder::Daemon(process) = daemon else {
        bail!("daemon is not responding and its process cannot be identified; end it manually");
    };
    process.terminate()?;
    if wait_gone(paths, daemon, SIGNAL_WAIT)? {
        return Ok(process.pid_u32());
    }
    bail!(
        "daemon (pid {}) did not exit after TerminateProcess",
        process.pid_u32()
    )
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

#[cfg(all(test, unix))]
#[path = "service_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    #[test]
    fn windows_lock_file_allows_pid_read_while_locked() {
        let dir = std::env::temp_dir().join(format!("agy-svc-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let paths = Paths::from_home(dir.clone()).unwrap();
        fs::create_dir_all(&paths.runtime).unwrap();

        assert!(!lock_held(&paths).unwrap());
        let lock = open_lock_file(&paths.lock()).unwrap();
        assert!(try_lock_exclusive(&lock).unwrap());
        record_pid(&lock).unwrap();

        assert!(lock_held(&paths).unwrap());
        // Current test process is our own exe & same TokenUser, so locate succeeds.
        let found = Process::locate(&paths).unwrap().expect("locate self");
        assert_eq!(found.pid_u32(), std::process::id());
        assert!(!found.exited(&paths).unwrap());

        drop(lock);
        assert!(!lock_held(&paths).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
