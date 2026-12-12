//! Per-user daemon: owns the FUSE mounts and tracks running instances.
//!
//! Each launcher keeps its connection open while agy runs; EOF means the
//! instance is gone. A mount is dropped once its account has had no
//! instances for `UNMOUNT_GRACE`, and the daemon exits after `EXIT_IDLE`
//! with nothing mounted.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::BufReader;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fuser::{BackgroundSession, Config, MountOption};

use crate::fs::AgyFs;
use crate::log;
use crate::paths::Paths;
use crate::proto::{self, AccountStatus, Request, Response, StatusReport};
use crate::setup;
use crate::shared::Shared;

const UNMOUNT_GRACE: Duration = Duration::from_secs(5);
const EXIT_IDLE: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_secs(1);

struct Mount {
    session: BackgroundSession,
    idle_since: Option<Instant>,
}

struct Daemon {
    paths: Paths,
    shared: Arc<Shared>,
    mounts: Mutex<HashMap<u32, Mount>>,
    setup_lock: Mutex<()>,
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
        mounts: Mutex::new(HashMap::new()),
        setup_lock: Mutex::new(()),
    });

    let reaper = Arc::clone(&daemon);
    thread::spawn(move || reaper.reap_loop());

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let d = Arc::clone(&daemon);
                thread::spawn(move || {
                    if let Err(e) = d.serve(s) {
                        log!("connection error: {e:#}");
                    }
                });
            }
            Err(e) => log!("accept failed: {e}"),
        }
    }
    drop(lock);
    Ok(())
}

impl Daemon {
    fn serve(&self, stream: UnixStream) -> Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;
        let Some(req) = proto::recv::<_, Request>(&mut reader)? else {
            return Ok(());
        };
        match req {
            Request::Register { account, pid, cwd } => {
                let ready = {
                    let _g = self.setup_lock.lock().unwrap();
                    setup::prepare(&self.paths, account).and_then(|()| self.ensure_mount(account))
                };
                if let Err(e) = ready {
                    log!("account {account}: setup failed: {e:#}");
                    return proto::send(&mut writer, &Response::Error { message: format!("{e:#}") });
                }
                let id = self.shared.register(account, pid, cwd.clone());
                log!("account {account}: instance {id} started (pid {pid}, cwd {cwd})");
                let mountpoint = self.paths.account(account).mnt.display().to_string();
                let sent = proto::send(&mut writer, &Response::Ready { mountpoint });
                if sent.is_ok() {
                    let mut sink = Vec::new();
                    let _ = std::io::Read::read_to_end(&mut reader, &mut sink);
                }
                self.shared.unregister(id);
                log!("account {account}: instance {id} exited");
                sent
            }
            Request::Status => proto::send(&mut writer, &Response::Status(self.status())),
            Request::Stop { force } => {
                let running = self.shared.total_instances();
                if running > 0 && !force {
                    return proto::send(
                        &mut writer,
                        &Response::Error {
                            message: format!("{running} agy instance(s) still running; use --force"),
                        },
                    );
                }
                proto::send(&mut writer, &Response::Stopping)?;
                self.shutdown("stop requested");
            }
        }
    }

    fn status(&self) -> StatusReport {
        let mounts = self.mounts.lock().unwrap();
        let mut accounts: Vec<u32> = mounts.keys().copied().collect();
        accounts.extend(self.shared.accounts());
        accounts.sort_unstable();
        accounts.dedup();
        StatusReport {
            daemon_pid: std::process::id(),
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
        let fs = AgyFs::new(account, self.paths.real.clone(), ap.store.clone(), Arc::clone(&self.shared));
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::FSName(format!("agy-accounts-{account}")),
            MountOption::Subtype("agy-accounts".into()),
            MountOption::DefaultPermissions,
            MountOption::NoDev,
            MountOption::NoSuid,
        ];
        let session = fuser::spawn_mount(fs, &ap.mnt, &config)
            .with_context(|| format!("mount {}", ap.mnt.display()))?;
        log!("account {account}: mounted {}", ap.mnt.display());
        mounts.insert(account, Mount { session, idle_since: None });
        Ok(())
    }

    fn reap_loop(&self) {
        let mut empty_since = Instant::now();
        loop {
            thread::sleep(TICK);
            let now = Instant::now();
            let mut to_unmount = Vec::new();
            {
                let mut mounts = self.mounts.lock().unwrap();
                for (account, m) in mounts.iter_mut() {
                    if self.shared.instance_count(*account) > 0 {
                        m.idle_since = None;
                    } else {
                        let since = *m.idle_since.get_or_insert(now);
                        if now.duration_since(since) >= UNMOUNT_GRACE {
                            to_unmount.push(*account);
                        }
                    }
                }
                for account in &to_unmount {
                    if let Some(m) = mounts.remove(account) {
                        unmount(*account, m);
                    }
                }
                if !mounts.is_empty() || self.shared.total_instances() > 0 {
                    empty_since = now;
                }
            }
            if now.duration_since(empty_since) >= EXIT_IDLE {
                self.shutdown("idle");
            }
        }
    }

    fn shutdown(&self, reason: &str) -> ! {
        let mut mounts = self.mounts.lock().unwrap();
        for (account, m) in mounts.drain() {
            unmount(account, m);
        }
        let _ = fs::remove_file(self.paths.socket());
        log!("daemon exiting ({reason})");
        std::process::exit(0);
    }
}

fn unmount(account: u32, m: Mount) {
    match m.session.umount_and_join() {
        Ok(()) => log!("account {account}: unmounted"),
        Err(e) => log!("account {account}: unmount failed: {e}"),
    }
}

fn clear_stale_mount(mnt: &Path) {
    let mounted = fs::read_to_string("/proc/self/mountinfo")
        .map(|s| {
            let target = mnt.display().to_string();
            s.lines().any(|l| l.split(' ').nth(4) == Some(target.as_str()))
        })
        .unwrap_or(false);
    if mounted {
        let status = Command::new("fusermount3").arg("-u").arg("-z").arg(mnt).status();
        log!("cleared stale mount {} ({status:?})", mnt.display());
    }
}
