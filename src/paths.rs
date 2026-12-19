use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub real_gemini: PathBuf,
    pub real: PathBuf,
    #[cfg(target_os = "linux")]
    pub real_cfg: PathBuf,
    pub root: PathBuf,
    pub runtime: PathBuf,
}

#[derive(Debug, Clone)]
pub struct AccountPaths {
    pub dir: PathBuf,
    pub store: PathBuf,
    #[cfg(target_os = "linux")]
    pub cfg: PathBuf,
    pub mnt: PathBuf,
    pub gemini: PathBuf,
    #[cfg(target_os = "linux")]
    pub gemini_mnt: PathBuf,
}

#[cfg(target_os = "macos")]
pub(crate) fn check_file(path: &std::path::Path) -> Result<bool> {
    use std::{fs, io, os::unix::fs::MetadataExt};
    match fs::symlink_metadata(path) {
        Ok(m) => {
            anyhow::ensure!(
                m.is_file() && m.nlink() == 1 && m.uid() == rustix::process::getuid().as_raw(),
                "expected an owned regular file: {}",
                path.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
        if !home.is_absolute() {
            bail!("HOME must be an absolute path");
        }
        let root = home.join(".agy-accounts");
        // Without a per-user runtime dir, stay inside the private account
        // root rather than a predictable /tmp path another user could squat.
        #[cfg(target_os = "macos")]
        let runtime = root.join("run");
        #[cfg(target_os = "linux")]
        let runtime = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(base) => PathBuf::from(base).join("agy-accounts").join(format!(
                "{:08x}",
                fnv1a(root.as_os_str().as_encoded_bytes())
            )),
            None => root.join("run"),
        };
        Ok(Self {
            real_gemini: home.join(".gemini"),
            real: home.join(".gemini/antigravity-cli"),
            #[cfg(target_os = "linux")]
            real_cfg: home.join(".config/antigravity"),
            root,
            runtime,
            home,
        })
    }

    pub fn account(&self, n: u32) -> AccountPaths {
        let dir = self.root.join(n.to_string());
        AccountPaths {
            #[cfg(target_os = "linux")]
            store: dir.join("store"),
            #[cfg(target_os = "linux")]
            cfg: dir.join("config-antigravity"),
            #[cfg(target_os = "linux")]
            mnt: dir.join("mnt"),
            #[cfg(target_os = "macos")]
            store: dir.join("gemini/antigravity-cli"),
            #[cfg(target_os = "macos")]
            mnt: dir.join("gemini"),
            gemini: dir.join("gemini"),
            #[cfg(target_os = "linux")]
            gemini_mnt: dir.join("gemini-mnt"),
            dir,
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("daemon.sock")
    }

    pub fn lock(&self) -> PathBuf {
        self.runtime.join("daemon.lock")
    }

    pub fn log(&self) -> PathBuf {
        self.root.join("daemon.log")
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config.json")
    }
}

#[cfg(target_os = "linux")]
fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for b in bytes {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x01000193);
    }
    h
}
