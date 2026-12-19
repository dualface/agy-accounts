//! Shared top-level files served from memory by the daemon, plus the
//! registry that attributes FUSE requests to agy instances.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
use crate::log;
#[cfg(target_os = "linux")]
use crate::merge::{merge_json, merge_lines};
use crate::proto::InstanceStatus;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Json,
    Lines,
}

pub const SHARED_FILES: [(&str, Kind); 3] = [
    ("settings.json", Kind::Json),
    ("keybindings.json", Kind::Json),
    ("history.jsonl", Kind::Lines),
];

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub account: u32,
    pub instance: Option<u64>,
}

#[cfg(target_os = "linux")]
pub fn shared_kind(name: &str) -> Option<(&'static str, Kind)> {
    SHARED_FILES.iter().find(|(n, _)| *n == name).copied()
}

#[derive(Debug)]
struct Instance {
    account: u32,
    pid: u32,
    cwd: String,
    started_unix: u64,
    #[cfg(target_os = "linux")]
    bases: HashMap<&'static str, Vec<u8>>,
}

#[derive(Default)]
struct Registry {
    next_id: u64,
    instances: HashMap<u64, Instance>,
    pid_cache: HashMap<u32, Option<u64>>,
    #[cfg(target_os = "linux")]
    fallback: HashMap<(u32, &'static str), Vec<u8>>,
}

pub struct Shared {
    #[cfg(target_os = "linux")]
    real: PathBuf,
    registry: Mutex<Registry>,
    #[cfg(target_os = "linux")]
    write_lock: Mutex<()>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InstanceSnap {
    pub id: u64,
    pub account: u32,
    pub pid: u32,
    pub cwd: String,
    pub started_unix: u64,
    #[cfg(target_os = "linux")]
    pub bases: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RegistrySnap {
    pub next_id: u64,
    pub instances: Vec<InstanceSnap>,
    #[cfg(target_os = "linux")]
    pub fallback: Vec<(u32, String, Vec<u8>)>,
}

#[cfg(target_os = "linux")]
fn static_name(name: &str) -> Option<&'static str> {
    shared_kind(name).map(|(n, _)| n)
}

impl Shared {
    pub fn snapshot(&self) -> RegistrySnap {
        let reg = self.registry.lock().unwrap();
        RegistrySnap {
            next_id: reg.next_id,
            instances: reg
                .instances
                .iter()
                .map(|(id, i)| InstanceSnap {
                    id: *id,
                    account: i.account,
                    pid: i.pid,
                    cwd: i.cwd.clone(),
                    started_unix: i.started_unix,
                    #[cfg(target_os = "linux")]
                    bases: i
                        .bases
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect(),
                })
                .collect(),
            #[cfg(target_os = "linux")]
            fallback: reg
                .fallback
                .iter()
                .map(|((a, n), v)| (*a, n.to_string(), v.clone()))
                .collect(),
        }
    }

    pub fn restore(_real: PathBuf, snap: RegistrySnap) -> Self {
        let mut reg = Registry {
            next_id: snap.next_id,
            ..Registry::default()
        };
        for i in snap.instances {
            #[cfg(target_os = "linux")]
            let bases = i
                .bases
                .into_iter()
                .filter_map(|(k, v)| static_name(&k).map(|n| (n, v)))
                .collect();
            reg.instances.insert(
                i.id,
                Instance {
                    account: i.account,
                    pid: i.pid,
                    cwd: i.cwd,
                    started_unix: i.started_unix,
                    #[cfg(target_os = "linux")]
                    bases,
                },
            );
        }
        #[cfg(target_os = "linux")]
        for (a, n, v) in snap.fallback {
            if let Some(n) = static_name(&n) {
                reg.fallback.insert((a, n), v);
            }
        }
        Self {
            #[cfg(target_os = "linux")]
            real: _real,
            registry: Mutex::new(reg),
            #[cfg(target_os = "linux")]
            write_lock: Mutex::new(()),
        }
    }
}

impl Shared {
    pub fn new(_real: PathBuf) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            real: _real,
            registry: Mutex::new(Registry::default()),
            #[cfg(target_os = "linux")]
            write_lock: Mutex::new(()),
        }
    }

    pub fn register(&self, account: u32, pid: u32, cwd: String) -> u64 {
        let mut reg = self.registry.lock().unwrap();
        reg.next_id += 1;
        let id = reg.next_id;
        let started_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        reg.instances.insert(
            id,
            Instance {
                account,
                pid,
                cwd,
                started_unix,
                #[cfg(target_os = "linux")]
                bases: HashMap::new(),
            },
        );
        reg.pid_cache.clear();
        id
    }

    pub fn unregister(&self, id: u64) {
        let mut reg = self.registry.lock().unwrap();
        reg.instances.remove(&id);
        reg.pid_cache.clear();
    }

    pub fn instance_count(&self, account: u32) -> usize {
        let reg = self.registry.lock().unwrap();
        reg.instances
            .values()
            .filter(|i| i.account == account)
            .count()
    }

    pub fn instance_counts(&self) -> HashMap<u32, usize> {
        let reg = self.registry.lock().unwrap();
        let mut counts = HashMap::new();
        for inst in reg.instances.values() {
            *counts.entry(inst.account).or_insert(0) += 1;
        }
        counts
    }

    pub fn total_instances(&self) -> usize {
        self.registry.lock().unwrap().instances.len()
    }

    pub fn instances(&self, account: u32) -> Vec<InstanceStatus> {
        let reg = self.registry.lock().unwrap();
        let mut out: Vec<InstanceStatus> = reg
            .instances
            .iter()
            .filter(|(_, i)| i.account == account)
            .map(|(id, i)| InstanceStatus {
                id: *id,
                pid: i.pid,
                cwd: i.cwd.clone(),
                started_unix: i.started_unix,
            })
            .collect();
        out.sort_by_key(|i| i.id);
        out
    }

    pub fn accounts(&self) -> Vec<u32> {
        let reg = self.registry.lock().unwrap();
        let mut v: Vec<u32> = reg.instances.values().map(|i| i.account).collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

#[cfg(target_os = "linux")]
impl Shared {
    fn attribute(reg: &mut Registry, account: u32, pid: u32) -> Option<u64> {
        if let Some(hit) = reg.pid_cache.get(&pid) {
            return *hit;
        }
        let mut p = pid;
        let mut found = None;
        for _ in 0..64 {
            if p <= 1 {
                break;
            }
            if let Some((id, _)) = reg
                .instances
                .iter()
                .find(|(_, i)| i.pid == p && i.account == account)
            {
                found = Some(*id);
                break;
            }
            match parent_pid(p) {
                Some(pp) => p = pp,
                None => break,
            }
        }
        reg.pid_cache.insert(pid, found);
        found
    }

    /// The instance a request from `pid` belongs to, resolved once so that
    /// later commits do not depend on that thread still existing.
    pub fn owner(&self, account: u32, pid: u32) -> Owner {
        let mut reg = self.registry.lock().unwrap();
        Owner {
            account,
            instance: Self::attribute(&mut reg, account, pid),
        }
    }

    fn set_base(&self, owner: Owner, name: &'static str, content: Vec<u8>) {
        let mut reg = self.registry.lock().unwrap();
        match owner.instance {
            Some(id) => {
                if let Some(inst) = reg.instances.get_mut(&id) {
                    inst.bases.insert(name, content);
                }
            }
            None => {
                reg.fallback.insert((owner.account, name), content);
            }
        }
    }

    fn base(&self, owner: Owner, name: &'static str) -> Option<Vec<u8>> {
        let reg = self.registry.lock().unwrap();
        match owner.instance {
            Some(id) => reg
                .instances
                .get(&id)
                .and_then(|i| i.bases.get(name).cloned()),
            None => reg.fallback.get(&(owner.account, name)).cloned(),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.real.join(name)
    }

    pub fn current(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.path(name)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn exists(&self, name: &str) -> bool {
        self.path(name).is_file()
    }

    /// Create an empty shared file unless it exists. Returns whether it existed.
    pub fn ensure_exists(&self, name: &str) -> io::Result<bool> {
        let _guard = self.write_lock.lock().unwrap();
        if self.exists(name) {
            return Ok(true);
        }
        write_atomic(&self.path(name), b"")?;
        Ok(false)
    }

    /// Content served to a reader; remembered as that instance's base.
    pub fn read_for(&self, owner: Owner, name: &'static str) -> io::Result<Vec<u8>> {
        let content = self.current(name)?.unwrap_or_default();
        self.set_base(owner, name, content.clone());
        Ok(content)
    }

    /// Fold content written by an instance into the shared file.
    pub fn commit(
        &self,
        owner: Owner,
        name: &'static str,
        kind: Kind,
        new: &[u8],
        reject_dir: &Path,
    ) -> io::Result<()> {
        let account = owner.account;
        let who = owner.instance.map_or_else(
            || "an unregistered process".to_string(),
            |i| format!("instance {i}"),
        );
        let _guard = self.write_lock.lock().unwrap();
        let current = self.current(name)?.unwrap_or_default();
        let base = self.base(owner, name);
        let merged = match kind {
            Kind::Json => match merge_json(&current, base.as_deref(), new) {
                Ok(m) => m,
                Err(e) => {
                    let rejected = reject_dir.join(format!("{name}.rejected"));
                    write_atomic(&rejected, new)?;
                    log!(
                        "account {account}: {name} write from {who} not merged ({e}); saved to {}",
                        rejected.display()
                    );
                    return Ok(());
                }
            },
            Kind::Lines => merge_lines(&current, base.as_deref(), new),
        };
        if let Some(bytes) = merged {
            write_atomic(&self.path(name), &bytes)?;
            log!("account {account}: merged {name} from {who}");
        }
        self.set_base(owner, name, new.to_vec());
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Replace `path` atomically. The temp file gets a unique name and is created
/// with the final mode, so concurrent writers never share it and its content
/// is never more readable than the target.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.agy-accounts.{}.{seq}", std::process::id()));
    let mode = fs::metadata(path)
        .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
        .unwrap_or(0o600);
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
