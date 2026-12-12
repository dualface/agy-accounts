//! Account directory preparation and migration from the earlier
//! symlink-based layout (`<account>/antigravity-cli`, `<account>/base`).

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result};

use crate::log;
use crate::paths::Paths;
use crate::shared::shared_kind;

/// Per-account state copied from the shared dir on first use, so a new
/// account starts with the host's migrations and onboarding state.
const SEED_FILES: [&str; 2] = ["jetski_state.pbtxt", "jetbox_summaries_proto.pb"];

fn mkdir_private(p: &Path) -> Result<()> {
    fs::create_dir_all(p).with_context(|| format!("create {}", p.display()))?;
    fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn prepare(paths: &Paths, n: u32) -> Result<()> {
    let ap = paths.account(n);
    mkdir_private(&paths.root)?;
    mkdir_private(&ap.dir)?;
    mkdir_private(&ap.store)?;
    mkdir_private(&ap.cfg)?;
    fs::create_dir_all(&ap.mnt)?;
    fs::create_dir_all(&paths.real)?;
    fs::create_dir_all(&paths.real_cfg)?;

    migrate_legacy(paths, n)?;

    for f in SEED_FILES {
        let dst = ap.store.join(f);
        let src = paths.real.join(f);
        if !dst.exists() && src.is_file() {
            fs::copy(&src, &dst).with_context(|| format!("seed {f}"))?;
        }
    }
    Ok(())
}

fn migrate_legacy(paths: &Paths, n: u32) -> Result<()> {
    let ap = paths.account(n);
    let old = ap.dir.join("antigravity-cli");
    if old.is_dir() {
        for e in fs::read_dir(&old)?.flatten() {
            let name = e.file_name();
            let p = e.path();
            let t = e.file_type()?;
            if t.is_symlink() {
                fs::remove_file(&p)?;
            } else if t.is_dir() {
                if fs::remove_dir(&p).is_err() {
                    let target = paths.real.join(&name);
                    if !target.exists() {
                        fs::rename(&p, &target)?;
                        log!(
                            "account {n}: moved legacy dir {} to shared",
                            name.to_string_lossy()
                        );
                    }
                }
            } else if name.to_str().and_then(shared_kind).is_some() {
                let dst = ap.store.join(format!("{}.legacy", name.to_string_lossy()));
                fs::rename(&p, &dst)?;
                log!(
                    "account {n}: kept legacy {} as {}",
                    name.to_string_lossy(),
                    dst.display()
                );
            } else {
                let dst = ap.store.join(&name);
                if !dst.exists() {
                    fs::rename(&p, &dst)?;
                }
            }
        }
        match fs::remove_dir(&old) {
            Ok(()) => log!("account {n}: migrated legacy layout"),
            Err(e) => log!("account {n}: legacy dir {} not empty: {e}", old.display()),
        }
    }
    let base = ap.dir.join("base");
    if base.is_dir() {
        fs::remove_dir_all(&base)?;
    }
    let view = paths.root.join("shared");
    if view.is_dir() {
        match fs::remove_dir(&view) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
