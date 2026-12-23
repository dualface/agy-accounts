//! Per-user daemon: tracks instances and owns Linux mounts or macOS profiles.
//!
//! Each launcher keeps its connection open while agy runs; EOF means the
//! instance is gone. A mount is dropped once its account has had no
//! instances for `UNMOUNT_GRACE`. While any account is logged in the daemon
//! stays up to poll quota usage; otherwise it exits after `EXIT_IDLE` with
//! nothing mounted. When its executable is replaced on disk, the daemon
//! hands over to compatible versions without disconnecting sessions (see `handover`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufReader, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use fuser::{BackgroundSession, Config, InitFlags, MountOption, Session, Version};
use jiff::Timestamp;

#[cfg(target_os = "linux")]
use crate::fs::{AgyFs, State};
use crate::handover;
use crate::log;
use crate::paths::Paths;
use crate::plan::{self, PlanConfig};
use crate::proto::{self, AccountStatus, Request, Response, StatusReport};
use crate::select::{self, ModelGroup, ReservationBook, ResolvedModel};
use crate::setup;
use crate::shared::Shared;
use crate::usage;

const UNMOUNT_GRACE: Duration = Duration::from_secs(5);
const EXIT_IDLE: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const UNMOUNT_WAIT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_REFRESH_WAIT_TIMEOUT: Duration = Duration::from_secs(95);

#[cfg(target_os = "linux")]
pub(crate) struct FuseMount {
    pub(crate) session: Option<BackgroundSession>,
    pub(crate) fuse_fd: OwnedFd,
    pub(crate) negotiated: (Version, InitFlags, InitFlags),
    pub(crate) state: Arc<Mutex<State>>,
    pub(crate) resumed: bool,
}

pub(crate) struct Mount {
    #[cfg(target_os = "linux")]
    pub(crate) cli: FuseMount,
    #[cfg(target_os = "linux")]
    pub(crate) gemini: Option<FuseMount>,
    pub(crate) idle_since: Option<Instant>,
}

#[cfg(test)]
pub(crate) type TestPoller = Arc<dyn Fn(u32) -> Result<Vec<usage::Group>> + Send + Sync>;

pub(crate) struct Daemon {
    pub(crate) paths: Paths,
    pub(crate) shared: Arc<Shared>,
    #[cfg(target_os = "linux")]
    pub(crate) gate: Arc<RwLock<()>>,
    pub(crate) mounts: Mutex<HashMap<u32, Mount>>,
    pub(crate) setup_lock: Mutex<()>,
    pub(crate) conns: Mutex<HashMap<u64, RawFd>>,
    pub(crate) listener_fd: RawFd,
    pub(crate) lock_fd: OwnedFd,
    pub(crate) handovers: u32,
    pub(crate) wake: (Mutex<bool>, Condvar),
    pub(crate) poll_wake: (Mutex<bool>, Condvar),
    /// Read-held around every child spawn; write-held by a handover while
    /// descriptors have close-on-exec cleared.
    pub(crate) spawn_lock: RwLock<()>,
    pub(crate) reservations: Mutex<ReservationBook>,
    pub(crate) refresh: usage::RefreshCoordinator,
    pub(crate) refresh_wait_timeout: Duration,
    #[cfg(test)]
    pub(crate) test_poller: Option<TestPoller>,
    #[cfg(test)]
    pub(crate) test_skip_mount: bool,
    #[cfg(test)]
    pub(crate) test_handover_stopped: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) test_active_watchers: std::sync::atomic::AtomicUsize,
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
pub(crate) fn fuse_config_gemini(account: u32) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(format!("agy-accounts-gemini-{account}")),
        MountOption::Subtype("agy-accounts".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    config
}

pub fn run(paths: Paths) -> Result<()> {
    crate::home::validate(&paths.home)?;
    #[cfg(target_os = "macos")]
    setup::runtime(&paths)?;
    #[cfg(target_os = "linux")]
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.runtime)?;
    #[cfg(target_os = "linux")]
    fs::set_permissions(&paths.runtime, fs::Permissions::from_mode(0o700))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(paths.lock())?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    crate::service::record_pid(&lock)?;
    let sock = paths.socket();
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    log!("daemon started (pid {})", std::process::id());
    let daemon = Arc::new(Daemon {
        shared: Arc::new(Shared::new(paths.real.clone())),
        paths,
        #[cfg(target_os = "linux")]
        gate: Arc::new(RwLock::new(())),
        mounts: Mutex::new(HashMap::new()),
        setup_lock: Mutex::new(()),
        conns: Mutex::new(HashMap::new()),
        listener_fd: listener.as_raw_fd(),
        lock_fd: OwnedFd::from(lock),
        handovers: 0,
        wake: (Mutex::new(false), Condvar::new()),
        poll_wake: (Mutex::new(false), Condvar::new()),
        spawn_lock: RwLock::new(()),
        reservations: Mutex::new(ReservationBook::default()),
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
            Ok(s) if !same_user(&s) => log!("rejected a connection from another user"),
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
    pub(crate) fn run_usage_poll(&self, account: u32) -> Result<Vec<usage::Group>> {
        #[cfg(test)]
        if let Some(poller) = &self.test_poller {
            return poller(account);
        }
        usage::run_usage(self, account)
    }

    fn refresh_if_needed(&self, cfg: &PlanConfig, group: ModelGroup) -> Result<()> {
        let now = Timestamp::now();
        let stale = select::stale_accounts(&self.paths, cfg, group, now);
        self.wait_for_usage(&stale).map(|_| ())
    }

    fn wait_for_usage(&self, accounts: &[u32]) -> Result<Vec<usage::CachedRecord>> {
        self.refresh.request_and_wait(
            || self.wake_poller(),
            accounts,
            self.refresh_wait_timeout,
        )
    }

    fn refresh_usage(
        &self,
        account: Option<u32>,
        progress: bool,
        writer: &mut impl Write,
    ) -> Result<Response> {
        let mut accounts = usage::accounts(&self.paths);
        if let Some(n) = account {
            anyhow::ensure!(accounts.contains(&n), "agy-{n} is not logged in");
            accounts.retain(|a| *a == n);
        }
        anyhow::ensure!(!accounts.is_empty(), "no logged-in accounts");
        if progress {
            self.refresh.request_with_progress(
                || self.wake_poller(),
                &accounts,
                self.refresh_wait_timeout,
                |event| {
                    let reply = match event {
                        usage::RefreshProgress::Started {
                            account,
                            index,
                            total,
                        } => Response::Refreshing {
                            account,
                            index,
                            total,
                        },
                        usage::RefreshProgress::Finished(result) => Response::RefreshResult {
                            result: result.map(Box::new).map_err(|e| format!("{e:#}")),
                        },
                    };
                    proto::send(writer, &reply)
                },
            )?;
            return Ok(Response::RefreshFinished);
        }
        let records = self.wait_for_usage(&accounts)?;
        Ok(Response::Refreshed { records })
    }

    #[cfg(target_os = "macos")]
    fn prepare_and_mount_locked(&self, account: u32) -> Result<()> {
        #[cfg(test)]
        if self.test_skip_mount {
            return Ok(());
        }
        self.flush_profiles();
        setup::prepare(
            &self.paths,
            account,
            self.shared.instance_count(account) == 0,
        )?;
        self.mounts
            .lock()
            .unwrap()
            .insert(account, Mount { idle_since: None });
        self.wake_reaper();
        Ok(())
    }

    // The setup lock serializes merges into the host's files across accounts.
    #[cfg(target_os = "macos")]
    fn flush_profiles(&self) {
        for account in self.mounts.lock().unwrap().keys() {
            if let Err(e) = setup::flush(&self.paths, *account) {
                log!("account {account}: could not merge profile: {e:#}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn prepare_and_mount_locked(&self, account: u32) -> Result<()> {
        #[cfg(test)]
        if self.test_skip_mount {
            return Ok(());
        }
        let ap = self.paths.account(account);
        let (cli_active, gemini_active) = {
            let mounts = self.mounts.lock().unwrap();
            (
                mounts.contains_key(&account),
                mounts.get(&account).is_some_and(|m| m.gemini.is_some()),
            )
        };
        setup::prepare(&self.paths, account, |mnt| {
            if (mnt == ap.mnt && !cli_active) || (mnt == ap.gemini_mnt && !gemini_active) {
                clear_stale_mount(mnt);
            }
        })?;
        self.ensure_mount(account)
    }

    pub(crate) fn watch_instance_conn(&self, instance_id: u64, mut reader: BufReader<UnixStream>) {
        #[cfg(test)]
        struct WatcherGuard<'a>(&'a std::sync::atomic::AtomicUsize);
        #[cfg(test)]
        impl Drop for WatcherGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        #[cfg(test)]
        let _watcher_guard = {
            self.test_active_watchers
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            WatcherGuard(&self.test_active_watchers)
        };
        #[cfg(test)]
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(20)));
        loop {
            #[cfg(test)]
            if self
                .test_handover_stopped
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            match proto::recv::<_, Request>(&mut reader) {
                Ok(Some(Request::CommitReservation { reservation_id })) => {
                    self.reservations
                        .lock()
                        .unwrap()
                        .commit_for_instance(instance_id, reservation_id);
                }
                Ok(Some(Request::ReleaseReservation { reservation_id })) => {
                    self.reservations
                        .lock()
                        .unwrap()
                        .release_for_instance(instance_id, reservation_id);
                }
                Ok(Some(other)) => {
                    log!("instance {instance_id}: ignoring unexpected request {other:?}");
                }
                Ok(None) => break,
                #[cfg(test)]
                Err(e)
                    if e.downcast_ref::<std::io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        )
                    }) =>
                {
                    continue;
                }
                Err(e) => {
                    log!("instance {instance_id}: connection read error: {e:#}");
                    break;
                }
            }
        }
        self.instance_gone(instance_id);
    }

    pub(crate) fn serve_conn(&self, stream: UnixStream) -> Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;
        let Some(req) = proto::recv::<_, Request>(&mut reader)? else {
            return Ok(());
        };
        match req {
            Request::Register { account, pid, cwd } => {
                if account == 0 {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: "account number must be >= 1".to_string(),
                        },
                    );
                }
                let registered = {
                    let _g = self.setup_lock.lock().unwrap();
                    match self.prepare_and_mount_locked(account) {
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
                                    self.wake_reaper();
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
                self.watch_instance_conn(id, reader);
                Ok(())
            }
            Request::Select {
                model,
                model_source,
                group,
            } => {
                if select::classify_model(&model).ok() != Some(group) {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!("model {model:?} does not match group {group:?}"),
                        },
                    );
                }
                let cfg = match plan::load_config(&self.paths) {
                    Ok(c) => c,
                    Err(e) => {
                        return proto::send(
                            &mut writer,
                            &Response::Error {
                                message: format!("{e:#}"),
                            },
                        );
                    }
                };
                if let Err(e) = self.refresh_if_needed(&cfg, group) {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!("{e:#}"),
                        },
                    );
                }
                let resolved = ResolvedModel {
                    model,
                    source: model_source,
                    group,
                };
                let report = {
                    let book = self.reservations.lock().unwrap();
                    let counts = self.shared.instance_counts();
                    let candidates =
                        select::collect_candidates(&self.paths, &cfg, group, &book, &counts);
                    select::evaluate(&resolved, &candidates, Timestamp::now())
                };
                proto::send(&mut writer, &Response::Selection(Box::new(report)))
            }
            Request::Acquire {
                model,
                model_source,
                group,
                pid,
                cwd,
            } => {
                if select::classify_model(&model).ok() != Some(group) {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!("model {model:?} does not match group {group:?}"),
                        },
                    );
                }
                let cfg = match plan::load_config(&self.paths) {
                    Ok(c) => c,
                    Err(e) => {
                        return proto::send(
                            &mut writer,
                            &Response::Error {
                                message: format!("{e:#}"),
                            },
                        );
                    }
                };
                if let Err(e) = self.refresh_if_needed(&cfg, group) {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!("{e:#}"),
                        },
                    );
                }
                let resolved = ResolvedModel {
                    model,
                    source: model_source,
                    group,
                };
                let (report, reserved) = {
                    let mut book = self.reservations.lock().unwrap();
                    let now = Timestamp::now();
                    let counts = self.shared.instance_counts();
                    let candidates =
                        select::collect_candidates(&self.paths, &cfg, group, &book, &counts);
                    let report = select::evaluate(&resolved, &candidates, now);
                    let reserved = report.selected.as_ref().and_then(|sel| {
                        let policy = cfg.get(&sel.plan)?;
                        let res_id =
                            book.reserve(sel.account, group, policy.task_5h, now.as_millisecond());
                        Some((sel.account, res_id))
                    });
                    (report, reserved)
                };
                let Some((account, reservation_id)) = reserved else {
                    return proto::send(&mut writer, &Response::AcquireFailed(Box::new(report)));
                };
                let registered = {
                    let _g = self.setup_lock.lock().unwrap();
                    match self.prepare_and_mount_locked(account) {
                        Err(e) => {
                            self.reservations.lock().unwrap().release(reservation_id);
                            Err(e)
                        }
                        Ok(()) => {
                            let id = self.shared.register(account, pid, cwd.clone());
                            self.conns
                                .lock()
                                .unwrap()
                                .insert(id, reader.get_ref().as_raw_fd());
                            self.reservations
                                .lock()
                                .unwrap()
                                .bind_instance(reservation_id, id);
                            let mountpoint = self.paths.account(account).mnt.display().to_string();
                            match proto::send(
                                &mut writer,
                                &Response::Acquired {
                                    account,
                                    reservation_id,
                                    mountpoint,
                                    report: Box::new(report),
                                },
                            ) {
                                Ok(()) => Ok(id),
                                Err(e) => {
                                    self.conns.lock().unwrap().remove(&id);
                                    self.shared.unregister(id);
                                    self.reservations.lock().unwrap().release(reservation_id);
                                    self.wake_reaper();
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
                log!(
                    "account {account}: instance {id} acquired (reservation {reservation_id}, pid {pid}, cwd {cwd})"
                );
                self.wake_poller();
                self.watch_instance_conn(id, reader);
                Ok(())
            }
            Request::CommitReservation { .. } | Request::ReleaseReservation { .. } => proto::send(
                &mut writer,
                &Response::Error {
                    message: "reservation control requires an active acquire connection"
                        .to_string(),
                },
            ),
            Request::Refresh { account, progress } => {
                let reply = self
                    .refresh_usage(account, progress, &mut writer)
                    .unwrap_or_else(|e| Response::Error {
                        message: format!("{e:#}"),
                    });
                proto::send(&mut writer, &reply)
            }
            Request::Status => proto::send(&mut writer, &Response::Status(self.status())),
            Request::Stop { force } => {
                // Serialize with registration and handover before answering.
                let setup = self.setup_lock.lock().unwrap();
                let running = self.shared.total_instances();
                if running > 0 && !force {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!(
                                "{running} agy instance(s) still running ({}); use --force",
                                self.status().sessions().join("; ")
                            ),
                        },
                    );
                }
                proto::send(&mut writer, &Response::Stopping)?;
                self.shutdown_locked(setup, "stop requested");
            }
        }
    }

    pub(crate) fn instance_gone(&self, id: u64) {
        // Snapshot the registry and its connection descriptors as one unit.
        #[cfg(target_os = "macos")]
        let _setup = self.setup_lock.lock().unwrap();
        self.conns.lock().unwrap().remove(&id);
        self.shared.unregister(id);
        let released = self
            .reservations
            .lock()
            .unwrap()
            .release_uncommitted_for_instance(id);
        if released > 0 {
            log!("instance {id} exited before launch commit; released {released} reservation(s)");
        }
        log!("instance {id} exited");
        #[cfg(target_os = "macos")]
        self.wake_poller();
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
            display_version: Some(env!("AGY_VERSION").to_owned()),
            handovers: self.handovers,
            accounts: accounts
                .into_iter()
                .map(|a| AccountStatus {
                    account: a,
                    mounted: cfg!(target_os = "linux") && mounts.contains_key(&a),
                    mountpoint: self.paths.account(a).mnt.display().to_string(),
                    instances: self.shared.instances(a),
                })
                .collect(),
        }
    }

    #[cfg(target_os = "linux")]
    fn spawn_fuse(fs: AgyFs, mnt: &Path, config: &Config) -> Result<FuseMount> {
        let state = fs.state_handle();
        let session = Session::new(fs, mnt, config)
            .with_context(|| format!("mount {}", mnt.display()))?;
        let negotiated = session
            .negotiated_state()
            .context("FUSE session finished INIT without a protocol version")?;
        let fuse_fd = rustix::io::fcntl_dupfd_cloexec(session.as_fd(), 0)?;
        let session = session.spawn()?;
        Ok(FuseMount {
            session: Some(session),
            fuse_fd,
            negotiated,
            state,
            resumed: false,
        })
    }

    #[cfg(target_os = "linux")]
    fn mount_gemini(&self, account: u32) -> Result<FuseMount> {
        let ap = self.paths.account(account);
        let fs = AgyFs::new_gemini(
            account,
            self.paths.real_gemini.clone(),
            ap.gemini.clone(),
            Arc::clone(&self.shared),
            Arc::clone(&self.gate),
        );
        let mounted = Self::spawn_fuse(fs, &ap.gemini_mnt, &fuse_config_gemini(account))?;
        log!("account {account}: mounted {}", ap.gemini_mnt.display());
        Ok(mounted)
    }

    #[cfg(target_os = "linux")]
    fn ensure_mount(&self, account: u32) -> Result<()> {
        let mut mounts = self.mounts.lock().unwrap();
        if let Some(m) = mounts.get_mut(&account) {
            m.idle_since = None;
            if m.gemini.is_none() {
                m.gemini = Some(self.mount_gemini(account)?);
            }
            return Ok(());
        }
        let ap = self.paths.account(account);
        let fs = AgyFs::new(
            account,
            self.paths.real.clone(),
            ap.store.clone(),
            Arc::clone(&self.shared),
            Arc::clone(&self.gate),
        );
        let cli = Self::spawn_fuse(fs, &ap.mnt, &fuse_config(account))?;
        log!("account {account}: mounted {}", ap.mnt.display());
        let gemini = match self.mount_gemini(account) {
            Ok(g) => g,
            Err(e) => {
                drop(mounts);
                self.unmount_fuse(account, &ap.mnt, cli);
                return Err(e);
            }
        };
        mounts.insert(
            account,
            Mount {
                cli,
                gemini: Some(gemini),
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
            let setup = self.setup_lock.lock().unwrap();
            #[cfg(target_os = "macos")]
            self.flush_profiles();
            let mut mounts = self.mounts.lock().unwrap();
            let mut idle_mounts = Vec::new();
            wait = None;
            for (account, m) in mounts.iter_mut() {
                if self.shared.instance_count(*account) > 0 {
                    #[cfg(target_os = "macos")]
                    {
                        wait = Some(Duration::from_secs(1));
                    }
                    m.idle_since = None;
                    continue;
                }
                let idle = now.duration_since(*m.idle_since.get_or_insert(now));
                if idle >= UNMOUNT_GRACE {
                    idle_mounts.push(*account);
                } else {
                    let left = UNMOUNT_GRACE - idle;
                    wait = Some(wait.map_or(left, |w| w.min(left)));
                }
            }
            let detached: Vec<(u32, Mount)> = idle_mounts
                .into_iter()
                .filter_map(|a| mounts.remove(&a).map(|m| (a, m)))
                .collect();
            drop(mounts);
            #[cfg(target_os = "macos")]
            drop(detached);
            #[cfg(target_os = "linux")]
            for (account, m) in detached {
                self.unmount(account, m);
            }
            let busy = !self.mounts.lock().unwrap().is_empty()
                || self.shared.total_instances() > 0
                || !self.reservations.lock().unwrap().is_empty()
                || !usage::accounts(&self.paths).is_empty();
            if busy {
                empty_since = now;
                continue;
            }
            let idle = now.duration_since(empty_since);
            if idle >= EXIT_IDLE {
                self.shutdown_locked(setup, "idle");
            }
            drop(setup);
            let left = EXIT_IDLE - idle;
            wait = Some(wait.map_or(left, |w| w.min(left)));
        }
    }

    /// Detach an account's mounts. Must be called with `setup_lock` held so a
    /// new mount at the same path cannot appear meanwhile. If leftover
    /// processes still use the filesystem, its session keeps serving them
    /// until they exit instead of blocking here.
    #[cfg(target_os = "linux")]
    fn unmount(&self, account: u32, m: Mount) {
        let ap = self.paths.account(account);
        if let Some(gemini) = m.gemini {
            self.unmount_fuse(account, &ap.gemini_mnt, gemini);
        }
        self.unmount_fuse(account, &ap.mnt, m.cli);
    }

    #[cfg(target_os = "linux")]
    fn unmount_fuse(&self, account: u32, mnt: &Path, mut m: FuseMount) {
        {
            let _spawn = self.spawn_lock.read().unwrap();
            fusermount_unmount(mnt);
        }
        let Some(session) = m.session.take() else {
            return;
        };
        if !connection_ended(m.fuse_fd.as_fd(), UNMOUNT_WAIT) {
            log!(
                "account {account}: unmounted {}; still used by leftover processes, serving them until they exit",
                mnt.display()
            );
            std::mem::forget(session);
            return;
        }
        let result = if m.resumed {
            session.join()
        } else {
            session.umount_and_join()
        };
        match result {
            Ok(()) => log!("account {account}: unmounted {}", mnt.display()),
            Err(e) => log!("account {account}: unmount {} finished with: {e}", mnt.display()),
        }
    }

    /// Exit now. Mounts are detached without waiting; exiting closes the FUSE
    /// connections, and stale mount points are cleared on the next mount.
    fn shutdown_locked(&self, _setup: std::sync::MutexGuard<'_, ()>, reason: &str) -> ! {
        #[cfg(target_os = "macos")]
        self.flush_profiles();
        #[cfg(target_os = "linux")]
        let mounts = self.mounts.lock().unwrap();
        #[cfg(target_os = "linux")]
        for (account, m) in mounts.iter() {
            let ap = self.paths.account(*account);
            if m.gemini.is_some() {
                fusermount_unmount(&ap.gemini_mnt);
            }
            fusermount_unmount(&ap.mnt);
        }
        let _ = fs::remove_file(self.paths.socket());
        log!("daemon exiting ({reason})");
        std::process::exit(0);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn same_user(s: &UnixStream) -> bool {
    let (mut uid, mut gid) = (0, 0);
    // getpeereid writes the peer IDs for a connected Unix domain socket.
    let rc = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
    rc == 0 && uid == rustix::process::getuid().as_raw()
}

#[cfg(target_os = "linux")]
pub(crate) fn same_user(s: &UnixStream) -> bool {
    rustix::net::sockopt::socket_peercred(s).is_ok_and(|c| c.uid == rustix::process::getuid())
}

/// Wait until the kernel reports the FUSE connection behind `fd` as gone.
#[cfg(target_os = "linux")]
fn connection_ended(fd: std::os::fd::BorrowedFd<'_>, timeout: Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, poll};
    let deadline = Instant::now() + timeout;
    loop {
        let mut fds = [PollFd::new(&fd, PollFlags::empty())];
        let ended = matches!(
            poll(
                &mut fds,
                Some(&rustix::fs::Timespec {
                    tv_sec: 0,
                    tv_nsec: 0
                })
            ),
            Ok(1)
        ) && fds[0].revents().contains(PollFlags::ERR);
        if ended {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Escape a path the way /proc/self/mountinfo does.
#[cfg(target_os = "linux")]
fn mountinfo_escape(p: &Path) -> String {
    let mut out = String::new();
    for c in p.display().to_string().chars() {
        match c {
            ' ' => out.push_str("\\040"),
            '\t' => out.push_str("\\011"),
            '\n' => out.push_str("\\012"),
            '\\' => out.push_str("\\134"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn clear_stale_mount(mnt: &Path) {
    let mounted = fs::read_to_string("/proc/self/mountinfo")
        .map(|s| {
            let target = mountinfo_escape(mnt);
            s.lines()
                .any(|l| l.split(' ').nth(4) == Some(target.as_str()))
        })
        .unwrap_or(false);
    if mounted {
        fusermount_unmount(mnt);
        log!("cleared stale mount {}", mnt.display());
    }
}
