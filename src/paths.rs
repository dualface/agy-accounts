use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub real_gemini: PathBuf,
    pub real: PathBuf,
    pub real_cfg: PathBuf,
    pub root: PathBuf,
    pub runtime: PathBuf,
}

#[derive(Debug, Clone)]
pub struct AccountPaths {
    pub dir: PathBuf,
    pub store: PathBuf,
    pub cfg: PathBuf,
    pub mnt: PathBuf,
    pub gemini: PathBuf,
    pub gemini_mnt: PathBuf,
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
            real_cfg: home.join(".config/antigravity"),
            root,
            runtime,
            home,
        })
    }

    pub fn account(&self, n: u32) -> AccountPaths {
        let dir = self.root.join(n.to_string());
        AccountPaths {
            store: dir.join("store"),
            cfg: dir.join("config-antigravity"),
            mnt: dir.join("mnt"),
            gemini: dir.join("gemini"),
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

fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for b in bytes {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x01000193);
    }
    h
}
