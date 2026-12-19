//! macOS has no Linux mount namespace. Give agy its own Gemini directory,
//! keeping HOME and all other tools' configuration paths unchanged.
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::merge::{merge_json, merge_lines};
use crate::paths::{Paths, check_file};
use crate::shared::{Kind, SHARED_FILES, write_atomic};
use crate::usage::{OAUTH_TOKEN_FILES, UNIFIED_SESSION_FILE};

const CLI_DIRS: &[&str] = &[
    "conversations",
    "conversations_precompact",
    "brain",
    "media_cas",
    "cache",
];

fn directory(path: &Path, private: bool) -> Result<File> {
    // Parents are prepared in order, never create through an unchecked link.
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
    }
    let f = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open directory {}", path.display()))?;
    let meta = f.metadata()?;
    ensure!(
        meta.uid() == rustix::process::getuid().as_raw(),
        "unexpected directory owner: {}",
        path.display()
    );
    if private && meta.mode() & 0o777 != 0o700 {
        f.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(f)
}

pub fn private_root(paths: &Paths) -> Result<File> {
    directory(&paths.root, true)
}

pub fn runtime(paths: &Paths) -> Result<()> {
    private_root(paths)?;
    directory(&paths.runtime, true)?;
    Ok(())
}

pub fn preflight(paths: &Paths, n: u32) -> Result<()> {
    let ap = paths.account(n);
    private_root(paths)?;
    for p in [&ap.dir, &ap.gemini, &ap.store] {
        directory(p, true)?;
    }
    check_file(&ap.gemini.join(UNIFIED_SESSION_FILE))?;
    for name in OAUTH_TOKEN_FILES
        .into_iter()
        .chain(["antigravity-oauth-token-unified-session"])
    {
        check_file(&ap.store.join(name))?;
    }
    directory(&ap.store.join("daemon"), true)?;
    Ok(())
}

fn link_shared(real: &Path, link: &Path) -> Result<()> {
    match symlink(real, link) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::read_link(link).as_deref().ok() == Some(real),
                "refusing to replace unexpected profile entry {}",
                link.display()
            );
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("link {}", link.display())),
    }
}

// Standalone agy migrates the host directory without changing old profile
// links. Retarget only a known link, never move or merge user directories.
fn migrate_config_link(local: &Path, legacy: &Path, shared: &Path, target: &Path) -> Result<()> {
    match fs::symlink_metadata(legacy) {
        Ok(meta) if meta.is_symlink() => ensure!(
            fs::read_link(legacy)? == shared,
            "unexpected legacy config link: {}",
            legacy.display()
        ),
        Ok(_) => {
            directory(legacy, false)?;
            ensure!(
                fs::read_dir(legacy)?.next().transpose()?.is_none(),
                "conflicting config directories: {} and {}. Resolve their contents before retrying",
                legacy.display(),
                shared.display()
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    // Stage in the same private directory so a failure leaves the old link
    // intact. The daemon serializes profile preparation under setup_lock.
    let staged = local.with_extension(format!("agy-migrate-{}", std::process::id()));
    symlink(target, &staged)?;
    let replace = || -> Result<()> {
        ensure!(
            fs::read_link(local)? == legacy,
            "profile link changed during migration: {}",
            local.display()
        );
        fs::rename(&staged, local)?;
        Ok(())
    };
    if let Err(e) = replace() {
        fs::remove_file(&staged)?;
        return Err(e);
    }
    Ok(())
}

// agy 1.6.1 moves these entries to gemini/config and replaces the old
// paths with links. Use that layout from the start on a fresh installation.
// Older installations may still have content at the original CLI path.
fn link_config_dir(paths: &Paths, ap: &crate::paths::AccountPaths, name: &str) -> Result<()> {
    let legacy = paths.real.join(name);
    let shared = paths.real_gemini.join("config").join(name);
    let local = ap.store.join(name);
    let target = ap.gemini.join("config").join(name);
    let old_link = fs::read_link(&local).as_deref().ok() == Some(&legacy);
    if shared.is_symlink() {
        // If agy moved our old link into config, only accept its exact target.
        ensure!(
            fs::read_link(&shared)? == legacy,
            "unexpected shared config link: {}",
            shared.display()
        );
        directory(&legacy, false)?;
        if old_link {
            return Ok(());
        }
    } else if !shared.try_exists()? && legacy.is_dir() && !legacy.is_symlink() {
        directory(&legacy, false)?;
        return link_shared(&legacy, &local);
    } else {
        directory(&shared, false)?;
        if old_link {
            return migrate_config_link(&local, &legacy, &shared, &target);
        }
    }
    link_shared(&target, &local)
}

pub fn prepare(paths: &Paths, n: u32, idle: bool) -> Result<()> {
    preflight(paths, n)?;
    let ap = paths.account(n);
    directory(&paths.real_gemini, false)?;
    directory(&paths.real, false)?;
    directory(&ap.dir.join("base"), true)?;
    let config = paths.real_gemini.join("config");
    directory(&config, false)?;
    link_shared(&config, &ap.gemini.join("config"))?;
    for name in ["AGENTS.md", "GEMINI.md"] {
        let file = paths.real_gemini.join(name);
        if file.is_file() {
            link_shared(&file, &ap.gemini.join(name))?;
        }
    }
    for name in ["plugins", "agents", "skills", "workflows"] {
        link_config_dir(paths, &ap, name)?;
    }
    for name in CLI_DIRS {
        let real = paths.real.join(name);
        directory(&real, false)?;
        link_shared(&real, &ap.store.join(name))?;
    }
    // Recover edits left by an interrupted daemon before refreshing idle copies.
    flush(paths, n)?;
    if idle {
        for (name, kind) in SHARED_FILES {
            let src = paths.real.join(name);
            let local = ap.store.join(name);
            let snapshot = ap.dir.join("base").join(name);
            if check_file(&src)? {
                let content = fs::read(src)?;
                if kind == Kind::Json {
                    merge_json(&content, None, &content)
                        .with_context(|| format!("invalid shared {name}"))?;
                }
                if !check_file(&local)? || fs::read(&local)? != content {
                    write_atomic(&local, &content)?;
                }
                if !check_file(&snapshot)? || fs::read(&snapshot)? != content {
                    write_atomic(&snapshot, &content)?;
                }
            } else if check_file(&snapshot)? {
                if check_file(&local)? {
                    fs::remove_file(local)?;
                }
                fs::remove_file(snapshot)?;
            }
        }
    }
    Ok(())
}

// Only the daemon writes these snapshots, under setup_lock. Never rewrite an
// active profile from a host copy: the client may still be writing to it.
pub fn flush(paths: &Paths, n: u32) -> Result<()> {
    let ap = paths.account(n);
    let mut errors = Vec::new();
    for (name, kind) in SHARED_FILES {
        if let Err(e) = flush_file(&ap, &paths.real, name, kind) {
            errors.push(format!("{name}: {e:#}"));
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join(", "));
    Ok(())
}

fn flush_file(ap: &crate::paths::AccountPaths, real: &Path, name: &str, kind: Kind) -> Result<()> {
    let local = ap.store.join(name);
    if !check_file(&local)? {
        return Ok(());
    }
    let snapshot = ap.dir.join("base").join(name);
    let new = fs::read(&local)?;
    let base = if check_file(&snapshot)? {
        fs::read(&snapshot)?
    } else {
        Vec::new()
    };
    if new == base {
        return Ok(());
    }
    let dst = real.join(name);
    let current = if check_file(&dst)? {
        fs::read(&dst)?
    } else {
        Vec::new()
    };
    let merged = match kind {
        Kind::Json => {
            ensure!(
                !new.iter().all(u8::is_ascii_whitespace),
                "incomplete profile {name}"
            );
            merge_json(&current, Some(&base), &new)
                .with_context(|| format!("cannot merge {name}"))?
        }
        Kind::Lines => merge_lines(&current, Some(&base), &new),
    };
    if let Some(bytes) = merged {
        write_atomic(&dst, &bytes)?;
    }
    write_atomic(&snapshot, &new)?;
    Ok(())
}

pub fn command(agy: &Path, gemini: &Path) -> Command {
    let mut cmd = Command::new(agy);
    cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .arg("--gemini_dir")
        .arg(gemini);
    cmd
}

// These flags aren't public CLI contracts. An empty profile must report signed
// out, even when a user has signed in via the system keychain.
pub fn check_cli(paths: &Paths, agy: &Path, args: &[OsString]) -> Result<()> {
    for arg in args {
        let key = arg
            .as_encoded_bytes()
            .split(|c| *c == b'=')
            .next()
            .unwrap_or_default();
        if matches!(
            key,
            b"-gemini_dir" | b"--gemini_dir" | b"-app_data_dir" | b"--app_data_dir"
        ) {
            bail!("agy-accounts manages --gemini_dir and --app_data_dir");
        }
    }
    private_root(paths)?;
    let probe = paths.root.join(format!(".probe-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&probe)?;
    let outcome = probe_login(agy, &probe);
    fs::remove_dir_all(&probe).context("remove empty profile probe")?;
    outcome
}

fn probe_login(agy: &Path, profile: &Path) -> Result<()> {
    let mut child = command(agy, profile)
        .args(["login", "--status"])
        .current_dir(profile)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("probe agy profile support")?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let mut msg = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .take(4096)
                .read_to_string(&mut msg)?;
            ensure!(
                status.code() == Some(1) && msg.contains("not signed in"),
                "agy did not report an empty login profile; check --gemini_dir and file token support"
            );
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            child.wait()?;
            bail!("agy login profile check timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
