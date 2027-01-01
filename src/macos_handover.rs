//! Darwin live upgrades. The profile baselines are already on disk. Only the
//! registry, quota reservations and open Unix connections need to cross exec.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Seek};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::daemon::{DEFAULT_REFRESH_WAIT_TIMEOUT, Daemon, Mount};
use crate::log;
use crate::paths::Paths;
use crate::select::{ReservationBook, ReservationBookSnap};
use crate::shared::{RegistrySnap, Shared};
use crate::upgrade::{Ident, ident, probe_version, stable_exe_path};
use crate::usage;

pub const STATE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    handovers: u32,
    listener_fd: RawFd,
    lock_fd: RawFd,
    accounts: Vec<u32>,
    registry: RegistrySnap,
    conns: HashMap<u64, RawFd>,
    reservations: ReservationBookSnap,
}

pub fn watch_exe(d: Arc<Daemon>) {
    let Ok(exe) = std::env::current_exe() else {
        log!("cannot locate daemon executable for upgrades");
        return;
    };
    let current = ident(&exe);
    let target = stable_exe_path(&exe);
    let mut rejected = None;
    let mut compatible = None;
    // Follow the path, including after a missing opt link or a deleted keg.
    // A watch on the old vnode would stop receiving events after unlink.
    loop {
        thread::sleep(Duration::from_secs(1));
        let Some(id) = ident(&target) else { continue };
        if Some(id) == current || Some(id) == rejected {
            continue;
        }
        let Ok(candidate) = target.canonicalize() else {
            continue;
        };
        if compatible != Some(id) {
            thread::sleep(Duration::from_millis(300));
            if ident(&candidate) != Some(id) {
                continue;
            }
            match probe_version(&candidate) {
                Ok(STATE_VERSION) => compatible = Some(id),
                result => {
                    log!(
                        "keeping current daemon: expected handover v{STATE_VERSION}, probe returned {result:?}"
                    );
                    rejected = Some(id);
                    continue;
                }
            }
        }
        if let Err(e) = perform(&d, &target, &candidate, id) {
            log!("handover failed, keeping current daemon: {e:#}");
            rejected = Some(id);
        }
    }
}

// Unlink before writing anything. No named file can expose a snapshot or be
// mistaken for the state of a later daemon.
fn state_file(paths: &Paths, snap: &Snapshot) -> Result<File> {
    let path = paths
        .runtime
        .join(format!("handover-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    fs::remove_file(path)?;
    serde_json::to_writer(&mut file, snap)?;
    file.rewind()?;
    Ok(file)
}

fn cloexec(fd: RawFd, on: bool) -> Result<()> {
    let flags = if on { libc::FD_CLOEXEC } else { 0 };
    // F_SETFD takes an integer flag, and rejects unopened descriptors.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn perform(d: &Daemon, target: &Path, candidate: &Path, id: Ident) -> Result<()> {
    // Skip a busy poll: it can itself need setup_lock to launch agy.
    let Ok(_no_spawn) = d.spawn_lock.try_write() else {
        return Ok(());
    };
    let _setup = d.setup_lock.lock().unwrap();
    let mounts = d.mounts.lock().unwrap();
    let conns = d.conns.lock().unwrap();
    let book = d.reservations.lock().unwrap();
    let reservations = book.snapshot_for_handover();
    // Never exec between a watcher consuming a commit/release message and
    // applying it. The next check will see the committed or released book.
    if reservations.reservations.iter().any(|r| !r.committed) {
        return Ok(());
    }
    let snap = Snapshot {
        version: STATE_VERSION,
        handovers: d.handovers + 1,
        listener_fd: d.listener_fd,
        lock_fd: d.lock_fd.as_raw_fd(),
        accounts: mounts.keys().copied().collect(),
        registry: d.shared.snapshot(),
        conns: conns.clone(),
        reservations,
    };
    let state = state_file(&d.paths, &snap)?;
    // The installer may have switched opt again while the probe ran.
    if ident(target) != Some(id) || ident(candidate) != Some(id) {
        return Ok(());
    }
    let mut fds = vec![state.as_raw_fd(), snap.listener_fd, snap.lock_fd];
    fds.extend(conns.values());
    let result = (|| {
        for &fd in &fds {
            cloexec(fd, false)?;
        }
        let err = Command::new(candidate)
            .arg0("agy-accounts")
            .args(["daemon", "--resume-fd", &state.as_raw_fd().to_string()])
            .exec();
        Err(err).context("exec new binary")
    })();
    // Restore every descriptor even if one failed the initial flag change.
    for fd in fds {
        if let Err(e) = cloexec(fd, true) {
            log!("cannot restore close-on-exec for descriptor {fd}: {e:#}");
        }
    }
    result
}

pub fn resume(paths: Paths, state_fd: RawFd) -> Result<(Arc<Daemon>, UnixListener)> {
    let mut seen = HashSet::new();
    let mut inherit = |fd| -> Result<OwnedFd> {
        ensure!(
            fd > 2 && seen.insert(fd),
            "invalid handover descriptor {fd}"
        );
        cloexec(fd, true)?;
        // exec transferred ownership. The flag change above checked that
        // this unique descriptor is open before we take ownership.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };
    let state = File::from(inherit(state_fd)?);
    let snap: Snapshot = serde_json::from_reader(BufReader::new(state))?;
    ensure!(snap.version == STATE_VERSION, "incompatible handover state");
    let listener = UnixListener::from(inherit(snap.listener_fd)?);
    let lock_fd = inherit(snap.lock_fd)?;
    crate::service::record_pid(&lock_fd)?;
    let mut streams = Vec::new();
    for (&id, &fd) in &snap.conns {
        streams.push((id, UnixStream::from(inherit(fd)?)));
    }
    let mounts = snap
        .accounts
        .into_iter()
        .map(|account| (account, Mount { idle_since: None }))
        .collect();
    let daemon = Arc::new(Daemon {
        shared: Arc::new(Shared::restore(paths.real.clone(), snap.registry)),
        paths,
        mounts: Mutex::new(mounts),
        setup_lock: Mutex::new(()),
        conns: Mutex::new(snap.conns),
        listener_fd: listener.as_raw_fd(),
        lock_fd,
        handovers: snap.handovers,
        wake: (Mutex::new(true), Condvar::new()),
        poll_wake: (Mutex::new(false), Condvar::new()),
        spawn_lock: RwLock::new(()),
        reservations: Mutex::new(ReservationBook::restore(snap.reservations)),
        refresh: usage::RefreshCoordinator::new(),
        refresh_wait_timeout: DEFAULT_REFRESH_WAIT_TIMEOUT,
        #[cfg(test)]
        test_poller: None,
        #[cfg(test)]
        test_skip_mount: false,
        #[cfg(test)]
        test_handover_stopped: std::sync::atomic::AtomicBool::new(false),
        #[cfg(test)]
        test_active_watchers: std::sync::atomic::AtomicUsize::new(0),
    });
    for (id, stream) in streams {
        let d = Arc::clone(&daemon);
        let stream = crate::ipc::Stream::from_unix_stream(stream);
        thread::spawn(move || d.watch_instance_conn(id, BufReader::new(stream)));
    }
    log!(
        "resumed after handover #{} (pid {})",
        snap.handovers,
        std::process::id()
    );
    Ok((daemon, listener))
}
