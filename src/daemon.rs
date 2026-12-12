//! Per-user daemon: owns the FUSE mounts and tracks running instances.
//!
//! Each launcher keeps its connection open while agy runs; EOF means the
//! instance is gone. A mount is dropped once its account has had no
//! instances for `UNMOUNT_GRACE`. While any account is logged in the daemon
//! stays up to poll quota usage; otherwise it exits after `EXIT_IDLE` with
//! nothing mounted. When its executable is replaced on disk, the daemon
//! hands over to the new binary without unmounting (see `handover`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufReader, Read};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fuser::{BackgroundSession, Config, InitFlags, MountOption, Session, Version};

use crate::fs::{AgyFs, State};
use crate::handover;
use crate::log;
use crate::paths::Paths;
use crate::proto::{self, AccountStatus, Request, Response, StatusReport};
use crate::setup;
use crate::shared::Shared;
use crate::usage;

const UNMOUNT_GRACE: Duration = Duration::from_secs(5);
const EXIT_IDLE: Duration = Duration::from_secs(30);

pub(crate) struct Mount {
    pub(crate) session: Option<BackgroundSession>,
    pub(crate) fuse_fd: OwnedFd,
    pub(crate) negotiated: (Version, InitFlags, InitFlags),
    pub(crate) state: Arc<Mutex<State>>,
    pub(crate) resumed: bool,
    pub(crate) idle_since: Option<Instant>,
}

pub(crate) struct Daemon {
    pub(crate) paths: Paths,
    pub(crate) shared: Arc<Shared>,
    pub(crate) gate: Arc<RwLock<()>>,
    pub(crate) mounts: Mutex<HashMap<u32, Mount>>,
    pub(crate) setup_lock: Mutex<()>,
    pub(crate) conns: Mutex<HashMap<u64, RawFd>>,
    pub(crate) listener_fd: RawFd,
    pub(crate) lock_fd: OwnedFd,
    pub(crate) handovers: u32,
    pub(crate) wake: (Mutex<bool>, Condvar),
    pub(crate) poll_wake: (Mutex<bool>, Condvar),
}

pub(crate) fn fuse_config(account: u32) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(format!("agy-accounts-{account}")),
        MountOption::Subtype("agy-accounts".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    config
}

pub fn run(paths: Paths) -> Result<()> {
    fs::create_dir_all(&paths.runtime)?;
    fs::set_permissions(&paths.runtime, fs::Permissions::from_mode(0o700))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(paths.lock())?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(());
    }
    let sock = paths.socket();
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    log!("daemon started (pid {})", std::process::id());
    let daemon = Arc::new(Daemon {
        shared: Arc::new(Shared::new(paths.real.clone())),
        paths,
        gate: Arc::new(RwLock::new(())),
        mounts: Mutex::new(HashMap::new()),
        setup_lock: Mutex::new(()),
        conns: Mutex::new(HashMap::new()),
        listener_fd: listener.as_raw_fd(),
        lock_fd: OwnedFd::from(lock),
        handovers: 0,
        wake: (Mutex::new(false), Condvar::new()),
        poll_wake: (Mutex::new(false), Condvar::new()),
    });
    serve(daemon, listener)
}

pub fn resume(paths: Paths, state_fd: RawFd) -> Result<()> {
    let (daemon, listener) = handover::resume(paths, state_fd)?;
    serve(daemon, listener)
}

fn serve(daemon: Arc<Daemon>, listener: UnixListener) -> Result<()> {
    let reaper = Arc::clone(&daemon);
    thread::spawn(move || reaper.reap_loop());
    let watcher = Arc::clone(&daemon);
    thread::spawn(move || handover::watch_exe(watcher));
    let poller = Arc::clone(&daemon);
    thread::spawn(move || usage::poll_loop(poller));
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let d = Arc::clone(&daemon);
                thread::spawn(move || {
                    if let Err(e) = d.serve_conn(s) {
                        log!("connection error: {e:#}");
                    }
                });
            }
            Err(e) => log!("accept failed: {e}"),
        }
    }
    Ok(())
}

impl Daemon {
    fn serve_conn(&self, stream: UnixStream) -> Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;
        let Some(req) = proto::recv::<_, Request>(&mut reader)? else {
            return Ok(());
        };
        match req {
            Request::Register { account, pid, cwd } => {
                let registered = {
                    let _g = self.setup_lock.lock().unwrap();
                    match setup::prepare(&self.paths, account)
                        .and_then(|()| self.ensure_mount(account))
                    {
                        Err(e) => Err(e),
                        Ok(()) => {
                            let id = self.shared.register(account, pid, cwd.clone());
                            self.conns
                                .lock()
                                .unwrap()
                                .insert(id, reader.get_ref().as_raw_fd());
                            let mountpoint = self.paths.account(account).mnt.display().to_string();
                            match proto::send(&mut writer, &Response::Ready { mountpoint }) {
                                Ok(()) => Ok(id),
                                Err(e) => {
                                    self.conns.lock().unwrap().remove(&id);
                                    self.shared.unregister(id);
                                    return Err(e);
                                }
                            }
                        }
                    }
                };
                let id = match registered {
                    Ok(id) => id,
                    Err(e) => {
                        log!("account {account}: setup failed: {e:#}");
                        return proto::send(
                            &mut writer,
                            &Response::Error {
                                message: format!("{e:#}"),
                            },
                        );
                    }
                };
                log!("account {account}: instance {id} started (pid {pid}, cwd {cwd})");
                self.wake_poller();
                let mut sink = Vec::new();
                let _ = reader.read_to_end(&mut sink);
                self.instance_gone(id);
                Ok(())
            }
            Request::Status => proto::send(&mut writer, &Response::Status(self.status())),
            Request::Stop { force } => {
                let running = self.shared.total_instances();
                if running > 0 && !force {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!(
                                "{running} agy instance(s) still running; use --force"
                            ),
                        },
                    );
                }
                proto::send(&mut writer, &Response::Stopping)?;
                self.shutdown("stop requested");
            }
        }
    }

    pub(crate) fn instance_gone(&self, id: u64) {
        self.conns.lock().unwrap().remove(&id);
        self.shared.unregister(id);
        log!("instance {id} exited");
        self.wake_reaper();
    }

    pub(crate) fn clear_poll_wake(&self) {
        *self.poll_wake.0.lock().unwrap() = false;
    }

    /// Sleep until an instance registers or `timeout` passes.
    pub(crate) fn wait_poll_wake(&self, timeout: Duration) {
        let guard = self.poll_wake.0.lock().unwrap();
        let _ = self.poll_wake.1.wait_timeout_while(guard, timeout, |w| !*w);
    }

    fn wake_poller(&self) {
        *self.poll_wake.0.lock().unwrap() = true;
        self.poll_wake.1.notify_one();
    }

    fn wake_reaper(&self) {
        *self.wake.0.lock().unwrap() = true;
        self.wake.1.notify_one();
    }

    /// Sleep until an instance exits, or until `timeout` when one is given.
    fn wait_for_wake(&self, timeout: Option<Duration>) {
        let guard = self.wake.0.lock().unwrap();
        let mut woken = match timeout {
            Some(t) => self.wake.1.wait_timeout_while(guard, t, |w| !*w).unwrap().0,
            None => self.wake.1.wait_while(guard, |w| !*w).unwrap(),
        };
        *woken = false;
    }

    fn status(&self) -> StatusReport {
        let mounts = self.mounts.lock().unwrap();
        let mut accounts: Vec<u32> = mounts.keys().copied().collect();
        accounts.extend(self.shared.accounts());
        accounts.sort_unstable();
        accounts.dedup();
        StatusReport {
            daemon_pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            handovers: self.handovers,
            accounts: accounts
                .into_iter()
                .map(|a| AccountStatus {
                    account: a,
                    mounted: mounts.contains_key(&a),
                    mountpoint: self.paths.account(a).mnt.display().to_string(),
                    instances: self.shared.instances(a),
                })
                .collect(),
        }
    }

    fn ensure_mount(&self, account: u32) -> Result<()> {
        let mut mounts = self.mounts.lock().unwrap();
        if let Some(m) = mounts.get_mut(&account) {
            m.idle_since = None;
            return Ok(());
        }
        let ap = self.paths.account(account);
        clear_stale_mount(&ap.mnt);
        let fs = AgyFs::new(
            account,
            self.paths.real.clone(),
            ap.store.clone(),
            Arc::clone(&self.shared),
            Arc::clone(&self.gate),
        );
        let state = fs.state_handle();
        let session = Session::new(fs, &ap.mnt, &fuse_config(account))
            .with_context(|| format!("mount {}", ap.mnt.display()))?;
        let negotiated = session
            .negotiated_state()
            .context("FUSE session finished INIT without a protocol version")?;
        let fuse_fd = rustix::io::fcntl_dupfd_cloexec(session.as_fd(), 0)?;
        let session = session.spawn()?;
        log!("account {account}: mounted {}", ap.mnt.display());
        mounts.insert(
            account,
            Mount {
                session: Some(session),
                fuse_fd,
                negotiated,
                state,
                resumed: false,
                idle_since: None,
            },
        );
        Ok(())
    }

    /// Unmounts idle accounts and exits when idle. Event driven: it wakes
    /// when an instance exits and otherwise only for a pending grace period.
    fn reap_loop(&self) {
        let mut empty_since = Instant::now();
        let mut wait = Some(EXIT_IDLE);
        loop {
            self.wait_for_wake(wait);
            let now = Instant::now();
            let mut mounts = self.mounts.lock().unwrap();
            let mut to_unmount = Vec::new();
            wait = None;
            for (account, m) in mounts.iter_mut() {
                if self.shared.instance_count(*account) > 0 {
                    m.idle_since = None;
                    continue;
                }
                let idle = now.duration_since(*m.idle_since.get_or_insert(now));
                if idle >= UNMOUNT_GRACE {
                    to_unmount.push(*account);
                } else {
                    wait = Some(wait.map_or(UNMOUNT_GRACE - idle, |w| w.min(UNMOUNT_GRACE - idle)));
                }
            }
            for account in to_unmount {
                if let Some(m) = mounts.remove(&account) {
                    self.unmount(account, m);
                }
            }
            if !mounts.is_empty() || self.shared.total_instances() > 0 {
                empty_since = now;
            }
            drop(mounts);
            if !usage::accounts(&self.paths).is_empty() {
                empty_since = now;
                continue;
            }
            let idle = now.duration_since(empty_since);
            if idle >= EXIT_IDLE {
                self.shutdown("idle");
            }
            if self.shared.total_instances() == 0 {
                let left = EXIT_IDLE - idle;
                wait = Some(wait.map_or(left, |w| w.min(left)));
            }
        }
    }

    fn unmount(&self, account: u32, mut m: Mount) {
        let Some(session) = m.session.take() else {
            return;
        };
        let result = if m.resumed {
            fusermount_unmount(&self.paths.account(account).mnt);
            session.join()
        } else {
            session.umount_and_join()
        };
        match result {
            Ok(()) => log!("account {account}: unmounted"),
            Err(e) => log!("account {account}: unmount failed: {e}"),
        }
    }

    fn shutdown(&self, reason: &str) -> ! {
        let mut mounts = self.mounts.lock().unwrap();
        let all: Vec<(u32, Mount)> = mounts.drain().collect();
        for (account, m) in all {
            self.unmount(account, m);
        }
        let _ = fs::remove_file(self.paths.socket());
        log!("daemon exiting ({reason})");
        std::process::exit(0);
    }
}

fn fusermount_unmount(mnt: &Path) {
    if let Err(e) = Command::new("fusermount3")
        .arg("-u")
        .arg("-z")
        .arg(mnt)
        .status()
    {
        log!("fusermount3 -u {} failed: {e}", mnt.display());
    }
}

fn clear_stale_mount(mnt: &Path) {
    let mounted = fs::read_to_string("/proc/self/mountinfo")
        .map(|s| {
            let target = mnt.display().to_string();
            s.lines()
                .any(|l| l.split(' ').nth(4) == Some(target.as_str()))
        })
        .unwrap_or(false);
    if mounted {
        fusermount_unmount(mnt);
        log!("cleared stale mount {}", mnt.display());
    }
}
