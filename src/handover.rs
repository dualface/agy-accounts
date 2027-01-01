//! Live handover to a replaced binary.
//!
//! When the executable on disk changes, the daemon freezes FUSE handling
//! (write-locks the gate, so in-flight requests finish and new ones park
//! before doing any work), writes its state to a memfd, clears close-on-exec
//! on every descriptor that must survive and execs the new binary in place.
//! The new process adopts the /dev/fuse connections without a handshake and
//! sends FUSE_NOTIFY_RESEND so the kernel re-queues the parked requests.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fuser::{InitFlags, Session, SessionACL, Version};
use rustix::fs::inotify;
use rustix::io::FdFlags;
use serde::{Deserialize, Serialize};

use crate::daemon::{
    DEFAULT_REFRESH_WAIT_TIMEOUT, Daemon, FuseMount, Mount, fuse_config, fuse_config_gemini,
};
use crate::fs::{AgyFs, Handle, Node, SharedHandle, State};
use crate::log;
use crate::paths::Paths;
use crate::select::{ReservationBook, ReservationBookSnap};
use crate::shared::{Owner, RegistrySnap, Shared, shared_kind};
use crate::upgrade::{Ident, homebrew_opt, ident, probe_version};
use crate::usage;

pub const STATE_VERSION: u32 = 1;
const SETTLE: Duration = Duration::from_secs(1);
const STABLE_FOR: Duration = Duration::from_millis(300);
const FUSE_NOTIFY_RESEND: i32 = 7;

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    handovers: u32,
    listener_fd: RawFd,
    lock_fd: RawFd,
    mounts: Vec<MountSnap>,
    #[serde(default)]
    gemini_mounts: Vec<MountSnap>,
    registry: RegistrySnap,
    conns: Vec<(u64, RawFd)>,
    #[serde(default)]
    reservations: ReservationBookSnap,
}

#[derive(Serialize, Deserialize)]
struct MountSnap {
    account: u32,
    fuse_fd: RawFd,
    proto: (u32, u32),
    negotiated: u64,
    capabilities: u64,
    fs: FsSnap,
}

#[derive(Serialize, Deserialize)]
struct FsSnap {
    next_ino: u64,
    next_fh: u64,
    inodes: Vec<(u64, NodeSnap)>,
    handles: Vec<(u64, HandleSnap)>,
    #[serde(default)]
    file_inos: Vec<(u64, u64)>,
}

#[derive(Serialize, Deserialize)]
enum NodeSnap {
    Root,
    Shared(String),
    Path(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
enum HandleSnap {
    File(RawFd),
    Shared {
        name: String,
        buf: Vec<u8>,
        dirty: bool,
        #[serde(default)]
        append: bool,
        #[serde(default)]
        instance: Option<u64>,
    },
}

/// Path of the running executable, without the " (deleted)" marker the
/// kernel appends once the file has been replaced.
fn current_exe_path() -> PathBuf {
    let raw = fs::read_link("/proc/self/exe").unwrap_or_default();
    let s = raw.as_os_str().as_bytes();
    PathBuf::from(std::ffi::OsString::from_vec(
        s.strip_suffix(b" (deleted)").unwrap_or(s).to_vec(),
    ))
}

/// Directory entry to watch and the path to probe for a replacement binary.
#[derive(Debug, PartialEq, Eq)]
struct WatchTarget {
    dir: PathBuf,
    name: Vec<u8>,
    probe: PathBuf,
}

fn watch_target(exe: &Path) -> Option<WatchTarget> {
    if let Some(probe) = homebrew_opt(exe) {
        let opt = probe.parent()?.parent()?;
        return Some(WatchTarget {
            dir: opt.parent()?.to_path_buf(),
            name: opt.file_name()?.as_bytes().to_vec(),
            probe,
        });
    }
    Some(WatchTarget {
        dir: exe.parent()?.to_path_buf(),
        name: exe.file_name()?.as_bytes().to_vec(),
        probe: exe.to_path_buf(),
    })
}

/// Watches the daemon's own executable for replacement.
struct ExeWatch {
    /// Identity of the binary this process runs, `None` once it was deleted.
    current: Option<Ident>,
    rejected: Option<Ident>,
}

impl ExeWatch {
    fn new() -> Self {
        let deleted = fs::read_link("/proc/self/exe")
            .is_ok_and(|p| p.as_os_str().as_bytes().ends_with(b" (deleted)"));
        let current = if deleted {
            None
        } else {
            ident(&current_exe_path())
        };
        Self {
            current,
            rejected: None,
        }
    }

    /// The identity of the binary at `probe` once it differs from the running
    /// one and has stopped changing.
    fn settled_replacement(&self, probe: &Path) -> Option<Ident> {
        let first = ident(probe)?;
        if Some(first) == self.current || Some(first) == self.rejected {
            return None;
        }
        thread::sleep(STABLE_FOR);
        (ident(probe) == Some(first)).then_some(first)
    }
}

/// Block on inotify for changes to the daemon's executable and hand over
/// once a replacement has settled. Costs nothing while the binary is idle.
///
/// Under Homebrew the watch follows `<prefix>/opt/<formula>` rather than the
/// versioned Cellar directory, which an upgrade never touches and its cleanup
/// deletes. Since the probe resolves symlinks, a daemon that starts while opt
/// already points at another version hands over at once.
pub fn watch_exe(d: Arc<Daemon>) {
    let exe = current_exe_path();
    let Some(target) = watch_target(&exe) else {
        log!("cannot watch executable {}", exe.display());
        return;
    };
    if let Err(e) = watch_loop(&target, ExeWatch::new(), |probe| perform(&d, probe)) {
        log!("executable watch on {} stopped: {e}", target.dir.display());
    }
}

/// Probe `target` once, then again after every matching inotify event, and
/// call `hand_over` with the probe path for each settled replacement.
/// `hand_over` returns only on failure; that binary is then not retried.
fn watch_loop(
    target: &WatchTarget,
    mut watch: ExeWatch,
    mut hand_over: impl FnMut(&Path) -> Result<()>,
) -> rustix::io::Result<()> {
    let fd = inotify::init(inotify::CreateFlags::CLOEXEC)?;
    let flags = inotify::WatchFlags::CLOSE_WRITE
        | inotify::WatchFlags::MOVED_TO
        | inotify::WatchFlags::CREATE;
    inotify::add_watch(&fd, &target.dir, flags)?;
    let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
    let mut reader = inotify::Reader::new(&fd, &mut buf);
    let mut try_hand_over = |watch: &mut ExeWatch| {
        if let Some(id) = watch.settled_replacement(&target.probe)
            && let Err(e) = hand_over(&target.probe)
        {
            log!("handover failed, keeping current daemon: {e:#}");
            watch.rejected = Some(id);
        }
    };
    try_hand_over(&mut watch);
    loop {
        let event = reader.next()?;
        if event.file_name().map(|n| n.to_bytes()) != Some(target.name.as_slice()) {
            continue;
        }
        thread::sleep(SETTLE);
        try_hand_over(&mut watch);
    }
}

fn set_cloexec(fd: RawFd, on: bool) {
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let flags = if on {
        FdFlags::CLOEXEC
    } else {
        FdFlags::empty()
    };
    let _ = rustix::io::fcntl_setfd(fd, flags);
}

fn snap_state(st: &State, fds: &mut Vec<RawFd>) -> FsSnap {
    FsSnap {
        next_ino: st.next_ino,
        next_fh: st.next_fh,
        inodes: st
            .by_ino
            .iter()
            .map(|(i, n)| {
                let n = match n {
                    Node::Root => NodeSnap::Root,
                    Node::Shared(name, _) => NodeSnap::Shared(name.to_string()),
                    Node::Path(p) => NodeSnap::Path(p.as_os_str().as_bytes().to_vec()),
                };
                (*i, n)
            })
            .collect(),
        handles: st
            .handles
            .iter()
            .map(|(fh, h)| {
                let h = match h {
                    Handle::File(f) => {
                        fds.push(f.as_raw_fd());
                        HandleSnap::File(f.as_raw_fd())
                    }
                    Handle::Shared(h) => HandleSnap::Shared {
                        name: h.name.to_string(),
                        buf: h.buf.clone(),
                        dirty: h.dirty,
                        append: h.append,
                        instance: h.owner.instance,
                    },
                };
                (*fh, h)
            })
            .collect(),
        file_inos: st.file_ino.iter().map(|(f, i)| (*f, *i)).collect(),
    }
}

fn build_snapshot_locked(
    d: &Daemon,
    mounts: &HashMap<u32, Mount>,
    conns_guard: &HashMap<u64, RawFd>,
) -> (Snapshot, Vec<RawFd>) {
    let mut fds = vec![d.listener_fd, d.lock_fd.as_raw_fd()];
    let mut mount_snaps = Vec::new();
    let mut gemini_snaps = Vec::new();
    for (account, m) in mounts.iter() {
        let mut push_snap = |fm: &FuseMount, out: &mut Vec<MountSnap>| {
            let st = fm.state.lock().unwrap();
            fds.push(fm.fuse_fd.as_raw_fd());
            let (v, neg, caps) = fm.negotiated;
            out.push(MountSnap {
                account: *account,
                fuse_fd: fm.fuse_fd.as_raw_fd(),
                proto: (v.0, v.1),
                negotiated: neg.bits(),
                capabilities: caps.bits(),
                fs: snap_state(&st, &mut fds),
            });
        };
        push_snap(&m.cli, &mut mount_snaps);
        if let Some(gemini) = &m.gemini {
            push_snap(gemini, &mut gemini_snaps);
        }
    }
    let conns: Vec<(u64, RawFd)> = conns_guard.iter().map(|(k, v)| (*k, *v)).collect();
    fds.extend(conns.iter().map(|c| c.1));
    let reservations = d.reservations.lock().unwrap().snapshot_for_handover();
    let snap = Snapshot {
        version: STATE_VERSION,
        handovers: d.handovers + 1,
        listener_fd: d.listener_fd,
        lock_fd: d.lock_fd.as_raw_fd(),
        mounts: mount_snaps,
        gemini_mounts: gemini_snaps,
        registry: d.shared.snapshot(),
        conns,
        reservations,
    };
    (snap, fds)
}

fn write_snapshot_memfd(snap: &Snapshot) -> Result<File> {
    let memfd = rustix::fs::memfd_create("agy-accounts-handover", rustix::fs::MemfdFlags::empty())?;
    let mut state_file = File::from(memfd);
    state_file.write_all(&serde_json::to_vec(snap)?)?;
    state_file.seek(SeekFrom::Start(0))?;
    Ok(state_file)
}

/// Snapshot a running test daemon through the production handover snapshot path
/// (duplicating descriptors so both daemons can coexist in the test process).
#[cfg(test)]
pub(crate) fn snapshot_for_test(d: &Daemon, new_listener_fd: RawFd, new_lock_fd: RawFd) -> Result<OwnedFd> {
    let _setup = d.setup_lock.lock().unwrap();
    let mounts = d.mounts.lock().unwrap();
    let _frozen = d.gate.write().unwrap();
    let conns_guard = d.conns.lock().unwrap();
    let _no_spawn = d.spawn_lock.write().unwrap();

    let (mut snap, _) = build_snapshot_locked(d, &mounts, &conns_guard);
    snap.listener_fd = new_listener_fd;
    snap.lock_fd = new_lock_fd;
    snap.conns = snap
        .conns
        .into_iter()
        .map(|(id, fd)| {
            let dup = rustix::io::fcntl_dupfd_cloexec(unsafe { BorrowedFd::borrow_raw(fd) }, 0)
                .unwrap();
            (id, std::os::fd::IntoRawFd::into_raw_fd(dup))
        })
        .collect();
    let file = write_snapshot_memfd(&snap)?;
    Ok(OwnedFd::from(file))
}

/// Freeze, snapshot and exec the replacement. Returns only on failure, with
/// the daemon left running as before.
pub fn perform(d: &Daemon, exe: &Path) -> Result<()> {
    let version = probe_version(exe)?;
    if version != STATE_VERSION {
        bail!("new binary uses handover state v{version}, this daemon writes v{STATE_VERSION}");
    }
    // Held until exec: no registration, mount change or FUSE request may run,
    // no instance connection may close (its descriptor number is recorded),
    // and no child may be spawned while descriptors lose close-on-exec.
    let _setup = d.setup_lock.lock().unwrap();
    let mounts = d.mounts.lock().unwrap();
    let _frozen = d.gate.write().unwrap();
    let conns_guard = d.conns.lock().unwrap();
    let _no_spawn = d.spawn_lock.write().unwrap();

    let (snap, fds) = build_snapshot_locked(d, &mounts, &conns_guard);
    let state_file = write_snapshot_memfd(&snap)?;

    for fd in &fds {
        set_cloexec(*fd, false);
    }
    log!(
        "handing over to {} ({} mount(s), {} instance(s))",
        exe.display(),
        snap.mounts.len(),
        snap.conns.len()
    );
    let err = Command::new(exe)
        .args(["daemon", "--resume-fd", &state_file.as_raw_fd().to_string()])
        .exec();
    for fd in &fds {
        set_cloexec(*fd, true);
    }
    Err(err).context("exec new binary")
}

fn restore_state(account: u32, fs: FsSnap) -> State {
    let mut st = State {
        next_ino: fs.next_ino,
        next_fh: fs.next_fh,
        ..State::default()
    };
    for (i, n) in fs.inodes {
        let node = match n {
            NodeSnap::Root => Node::Root,
            NodeSnap::Shared(name) => match shared_kind(&name) {
                Some((n, k)) => Node::Shared(n, k),
                None => continue,
            },
            NodeSnap::Path(p) => Node::Path(PathBuf::from(std::ffi::OsString::from_vec(p))),
        };
        st.by_ino.insert(i, node.clone());
        st.by_node.insert(node, i);
    }
    for (fh, h) in fs.handles {
        let h = match h {
            HandleSnap::File(fd) => Handle::File(unsafe { File::from_raw_fd(fd) }),
            HandleSnap::Shared {
                name,
                buf,
                dirty,
                append,
                instance,
            } => match shared_kind(&name) {
                Some((name, kind)) => Handle::Shared(SharedHandle {
                    name,
                    kind,
                    buf,
                    dirty,
                    append,
                    owner: Owner { account, instance },
                }),
                None => continue,
            },
        };
        st.handles.insert(fh, h);
    }
    st.file_ino = fs.file_inos.into_iter().collect();
    st
}

fn notify_resend(fd: BorrowedFd<'_>) {
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&16u32.to_ne_bytes());
    hdr[4..8].copy_from_slice(&FUSE_NOTIFY_RESEND.to_ne_bytes());
    if let Err(e) = rustix::io::write(fd, &hdr) {
        log!("FUSE_NOTIFY_RESEND failed: {e}");
    }
}

/// Rebuild the daemon from a handover snapshot in the freshly exec'd process.
pub fn resume(paths: Paths, state_fd: RawFd) -> Result<(Arc<Daemon>, UnixListener)> {
    resume_inner(paths, state_fd, false)
}

pub(crate) fn resume_inner(
    paths: Paths,
    state_fd: RawFd,
    _skip_mount: bool,
) -> Result<(Arc<Daemon>, UnixListener)> {
    let mut raw = String::new();
    unsafe { File::from_raw_fd(state_fd) }.read_to_string(&mut raw)?;
    let snap: Snapshot = serde_json::from_str(&raw).context("parse handover state")?;
    if snap.version != STATE_VERSION {
        bail!("unsupported handover state v{}", snap.version);
    }
    let mut all_fds = vec![snap.listener_fd, snap.lock_fd];
    for m in snap.mounts.iter().chain(snap.gemini_mounts.iter()) {
        all_fds.push(m.fuse_fd);
        all_fds.extend(m.fs.handles.iter().filter_map(|(_, h)| match h {
            HandleSnap::File(fd) => Some(*fd),
            HandleSnap::Shared { .. } => None,
        }));
    }
    all_fds.extend(snap.conns.iter().map(|c| c.1));
    for fd in &all_fds {
        set_cloexec(*fd, true);
    }

    let listener = unsafe { UnixListener::from_raw_fd(snap.listener_fd) };
    let lock_fd = unsafe { OwnedFd::from_raw_fd(snap.lock_fd) };
    let shared = Arc::new(Shared::restore(paths.real.clone(), snap.registry));
    let gate = Arc::new(RwLock::new(()));
    let mut mounts = HashMap::new();
    let resume_fuse = |fs: AgyFs,
                       account: u32,
                       fuse_fd: RawFd,
                       proto: (u32, u32),
                       negotiated: u64,
                       capabilities: u64,
                       config: fuser::Config|
     -> Result<FuseMount> {
        let state = fs.state_handle();
        let fuse = unsafe { OwnedFd::from_raw_fd(fuse_fd) };
        let keep = rustix::io::fcntl_dupfd_cloexec(&fuse, 0)?;
        // Re-queue requests the old process read but never answered, before
        // any new reader starts, so nothing read from now on is replayed.
        notify_resend(fuse.as_fd());
        let version = Version(proto.0, proto.1);
        let negotiated = InitFlags::from_bits_retain(negotiated);
        let caps = InitFlags::from_bits_retain(capabilities);
        let session = Session::resume_fd(
            fs,
            fuse,
            SessionACL::Owner,
            config,
            version,
            negotiated,
            caps,
        )
        .spawn()
        .with_context(|| format!("resume account {account}"))?;
        Ok(FuseMount {
            session: Some(session),
            fuse_fd: keep,
            negotiated: (version, negotiated, caps),
            state,
            resumed: true,
        })
    };
    for m in snap.mounts {
        let ap = paths.account(m.account);
        let fs = AgyFs::with_state(
            m.account,
            paths.real.clone(),
            ap.store.clone(),
            Arc::clone(&shared),
            Arc::clone(&gate),
            restore_state(m.account, m.fs),
        );
        let cli = resume_fuse(
            fs,
            m.account,
            m.fuse_fd,
            m.proto,
            m.negotiated,
            m.capabilities,
            fuse_config(m.account),
        )?;
        mounts.insert(
            m.account,
            Mount {
                cli,
                gemini: None,
                idle_since: None,
            },
        );
    }
    for m in snap.gemini_mounts {
        let ap = paths.account(m.account);
        let fs = AgyFs::with_gemini_state(
            m.account,
            paths.real_gemini.clone(),
            ap.gemini.clone(),
            Arc::clone(&shared),
            Arc::clone(&gate),
            restore_state(m.account, m.fs),
        );
        let gemini = resume_fuse(
            fs,
            m.account,
            m.fuse_fd,
            m.proto,
            m.negotiated,
            m.capabilities,
            fuse_config_gemini(m.account),
        )?;
        if let Some(entry) = mounts.get_mut(&m.account) {
            entry.gemini = Some(gemini);
        }
    }

    let daemon = Arc::new(Daemon {
        paths,
        shared,
        gate,
        mounts: Mutex::new(mounts),
        setup_lock: Mutex::new(()),
        conns: Mutex::new(HashMap::new()),
        listener_fd: listener.as_raw_fd(),
        lock_fd,
        handovers: snap.handovers,
        wake: (Mutex::new(false), std::sync::Condvar::new()),
        poll_wake: (Mutex::new(false), std::sync::Condvar::new()),
        spawn_lock: RwLock::new(()),
        reservations: Mutex::new(ReservationBook::restore(snap.reservations)),
        refresh: usage::RefreshCoordinator::new(),
        refresh_wait_timeout: DEFAULT_REFRESH_WAIT_TIMEOUT,
        #[cfg(test)]
        test_poller: None,
        #[cfg(test)]
        test_skip_mount: _skip_mount,
        #[cfg(test)]
        test_handover_stopped: std::sync::atomic::AtomicBool::new(false),
        #[cfg(test)]
        test_active_watchers: std::sync::atomic::AtomicUsize::new(0),
    });
    for (id, fd) in snap.conns {
        daemon.conns.lock().unwrap().insert(id, fd);
        let d = Arc::clone(&daemon);
        thread::spawn(move || {
            let stream = crate::ipc::Stream::from_unix_stream(unsafe { UnixStream::from_raw_fd(fd) });
            d.watch_instance_conn(id, BufReader::new(stream));
        });
    }
    log!(
        "resumed after handover #{} (pid {})",
        snap.handovers,
        std::process::id()
    );
    Ok((daemon, listener))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::Kind;

    #[test]
    fn watch_target_follows_opt_symlink_under_homebrew() {
        let target = watch_target(Path::new(
            "/brew/Cellar/agy-accounts/0.2.1/bin/agy-accounts",
        ))
        .unwrap();
        assert_eq!(
            target,
            WatchTarget {
                dir: PathBuf::from("/brew/opt"),
                name: b"agy-accounts".to_vec(),
                probe: PathBuf::from("/brew/opt/agy-accounts/bin/agy-accounts"),
            }
        );
    }

    /// Repoint a Homebrew-style opt symlink inside a temporary prefix and
    /// expect the production watch loop to probe through it, also after the
    /// versioned directories it started from were deleted.
    #[test]
    fn watch_loop_hands_over_when_opt_symlink_is_repointed() {
        let prefix =
            std::env::temp_dir().join(format!("agy-accounts-watch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&prefix);
        let keg = |v: &str| prefix.join("Cellar/agy-accounts").join(v);
        for v in ["A", "B", "C"] {
            fs::create_dir_all(keg(v).join("bin")).unwrap();
            fs::write(keg(v).join("bin/agy-accounts"), v).unwrap();
        }
        fs::create_dir_all(prefix.join("opt")).unwrap();
        let opt = prefix.join("opt/agy-accounts");
        // Delete and recreate the symlink, as Homebrew's Keg#optlink does.
        let repoint = |v: &str| {
            let _ = fs::remove_file(&opt);
            std::os::unix::fs::symlink(format!("../Cellar/agy-accounts/{v}"), &opt).unwrap();
        };
        repoint("A");
        let running = keg("A").join("bin/agy-accounts");
        let target = watch_target(&running).unwrap();
        let watch = ExeWatch {
            current: ident(&running),
            rejected: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = watch_loop(&target, watch, |probe| {
                tx.send((probe.to_path_buf(), fs::read_to_string(probe).unwrap()))
                    .unwrap();
                bail!("test keeps watching");
            });
        });
        thread::sleep(Duration::from_millis(200));
        let wait = || rx.recv_timeout(Duration::from_secs(10)).unwrap();
        repoint("B");
        assert_eq!(wait(), (opt.join("bin/agy-accounts"), "B".to_string()));
        // Only an inotify event on opt can produce this second handover.
        fs::remove_dir_all(keg("A")).unwrap();
        fs::remove_dir_all(keg("B")).unwrap();
        repoint("C");
        assert_eq!(wait(), (opt.join("bin/agy-accounts"), "C".to_string()));
        let _ = fs::remove_dir_all(&prefix);
    }

    #[test]
    fn watch_target_watches_executable_itself_elsewhere() {
        let target = watch_target(Path::new("/home/u/.local/bin/agy-accounts")).unwrap();
        assert_eq!(
            target,
            WatchTarget {
                dir: PathBuf::from("/home/u/.local/bin"),
                name: b"agy-accounts".to_vec(),
                probe: PathBuf::from("/home/u/.local/bin/agy-accounts"),
            }
        );
        assert_eq!(watch_target(Path::new("")), None);
    }

    #[test]
    fn fs_state_round_trips() {
        let mut st = State::default();
        let root = st.ino(Node::Root);
        let shared = st.ino(Node::Shared("settings.json", Kind::Json));
        let path = st.ino(Node::Path(PathBuf::from("/s/token")));
        let devnull = File::open("/dev/null").unwrap();
        let file_fh = st.add_handle(Handle::File(devnull));
        let shared_fh = st.add_handle(Handle::Shared(SharedHandle {
            name: "history.jsonl",
            kind: Kind::Lines,
            buf: b"x\n".to_vec(),
            dirty: true,
            append: true,
            owner: Owner {
                account: 4,
                instance: Some(9),
            },
        }));
        let mut fds = Vec::new();
        let snap = snap_state(&st, &mut fds);
        assert_eq!(fds.len(), 1);
        let json = serde_json::to_vec(&snap).unwrap();
        std::mem::forget(st);
        let back = restore_state(4, serde_json::from_slice(&json).unwrap());
        assert_eq!(back.by_ino[&root], Node::Root);
        assert_eq!(
            back.by_ino[&shared],
            Node::Shared("settings.json", Kind::Json)
        );
        assert_eq!(back.by_ino[&path], Node::Path(PathBuf::from("/s/token")));
        assert_eq!(back.by_node[&Node::Path(PathBuf::from("/s/token"))], path);
        assert!(matches!(back.handles[&file_fh], Handle::File(_)));
        match &back.handles[&shared_fh] {
            Handle::Shared(h) => {
                assert_eq!(
                    (h.name, h.kind, h.buf.as_slice()),
                    ("history.jsonl", Kind::Lines, &b"x\n"[..])
                );
                assert!(h.dirty && h.append);
                assert_eq!(
                    h.owner,
                    Owner {
                        account: 4,
                        instance: Some(9)
                    }
                );
            }
            Handle::File(_) => panic!("expected shared handle"),
        }
        assert_eq!((back.next_ino, back.next_fh), (3, 2));
    }

    #[test]
    fn reads_v1_snapshots_from_older_daemons() {
        let old = r#"{"next_ino":2,"next_fh":1,"inodes":[[1,"Root"],[2,{"Shared":"settings.json"}]],
            "handles":[[1,{"Shared":{"name":"settings.json","buf":[123,125],"dirty":false,"pid":42}}]]}"#;
        let back = restore_state(3, serde_json::from_str(old).unwrap());
        match &back.handles[&1] {
            Handle::Shared(h) => {
                assert!(!h.append);
                assert_eq!(
                    h.owner,
                    Owner {
                        account: 3,
                        instance: None
                    }
                );
                assert_eq!(h.buf, b"{}");
            }
            Handle::File(_) => panic!("expected shared handle"),
        }
    }

    #[test]
    fn snapshot_preserves_reservations_and_accepts_legacy_v1() {
        let legacy_snap = r#"{
            "version": 1,
            "handovers": 2,
            "listener_fd": 10,
            "lock_fd": 11,
            "mounts": [],
            "registry": {"next_id": 1, "instances": [], "fallback": []},
            "conns": []
        }"#;
        let parsed: Snapshot = serde_json::from_str(legacy_snap).unwrap();
        assert_eq!(parsed.version, STATE_VERSION);
        assert!(parsed.reservations.reservations.is_empty());

        let mut book = ReservationBook::default();
        let r1 = book.reserve(1, crate::model::ModelGroup::Gemini, 10.0, 100);
        book.bind_instance(r1, 5);
        book.commit_for_instance(5, r1);
        let r2 = book.reserve(2, crate::model::ModelGroup::ThirdParty, 40.0, 200);
        book.bind_instance(r2, 6);
        let snap = Snapshot {
            version: STATE_VERSION,
            handovers: 3,
            listener_fd: 10,
            lock_fd: 11,
            mounts: Vec::new(),
            gemini_mounts: Vec::new(),
            registry: RegistrySnap {
                next_id: 6,
                instances: Vec::new(),
                fallback: Vec::new(),
            },
            conns: Vec::new(),
            reservations: book.snapshot_for_handover(),
        };
        let encoded = serde_json::to_vec(&snap).unwrap();
        let decoded: Snapshot = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.reservations.next_id, 2);
        assert_eq!(decoded.reservations.reservations.len(), 2);
        assert!(decoded.reservations.reservations[0].committed);
        assert!(!decoded.reservations.reservations[1].committed);
    }
}
