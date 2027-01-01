//! Windows has no Linux mount namespace. Give agy its own Gemini directory,
//! keeping USERPROFILE and all other tools' configuration paths unchanged.
//! Shared directories use NTFS Junctions (no elevation or Developer Mode needed),
//! shared single files use NTFS hard links, and shared config/history files are
//! merged by the daemon.

#![cfg(windows)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

use agy_accounts::paths::{AccountPaths, Paths, check_file};
use agy_accounts::win_sec::{
    OwnedSecurityAttributes, file_identity, is_trusted_home_owner, is_trusted_private_owner,
    to_wide_null,
};
use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT};

use crate::merge::{merge_json, merge_lines};
use crate::shared::{Kind, SHARED_FILES, write_atomic};
use crate::usage::{OAUTH_TOKEN_FILES, UNIFIED_SESSION_FILE};

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const MAX_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

const CLI_DIRS: &[&str] = &[
    "conversations",
    "conversations_precompact",
    "brain",
    "media_cas",
    "cache",
];

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn apply_private_dir_dacl(path: &Path) -> Result<()> {
    let sa = OwnedSecurityAttributes::current_user_only(
        FILE_ALL_ACCESS,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    )?;
    let mut wide = to_wide_null(path.as_os_str());
    let rc = unsafe {
        SetNamedSecurityInfoW(
            wide.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            sa.acl_ptr(),
            ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32))
            .with_context(|| format!("set private ACL on {}", path.display()));
    }
    Ok(())
}

fn directory(path: &Path, private: bool) -> Result<()> {
    // Parents are prepared in order; never create through an unchecked link.
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
    }
    let id = file_identity(path)?
        .with_context(|| format!("directory vanished after create: {}", path.display()))?;
    ensure!(
        !id.is_reparse_point && id.is_dir,
        "expected a non-reparse directory: {}",
        path.display()
    );
    let trusted = if private {
        is_trusted_private_owner(&id.owner_sid)?
    } else {
        is_trusted_home_owner(&id.owner_sid)?
    };
    ensure!(trusted, "unexpected directory owner: {}", path.display());
    if private {
        apply_private_dir_dacl(path)?;
    }
    Ok(())
}

pub fn private_root(paths: &Paths) -> Result<()> {
    directory(&paths.root, true)
}

pub fn runtime(paths: &Paths) -> Result<()> {
    private_root(paths)?;
    directory(&paths.runtime, true)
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

fn strip_verbatim_prefix(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    let stripped = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix(r"\??\"))
        .unwrap_or(&s);
    stripped.trim_end_matches('\\').to_string()
}

fn paths_equal_win(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let abs = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        strip_verbatim_prefix(&abs).to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

/// Create an NTFS Junction at `link` pointing to directory `target`.
/// Does not require administrator privileges or Developer Mode.
pub(crate) fn create_junction(target: &Path, link: &Path) -> Result<()> {
    let clean_target = strip_verbatim_prefix(
        &fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf()),
    );
    let substitute = format!(r"\??\{clean_target}");
    let sub_utf16: Vec<u16> = OsStr::new(&substitute).encode_wide().collect();
    let print_utf16: Vec<u16> = OsStr::new(&clean_target).encode_wide().collect();
    let sub_bytes = (sub_utf16.len() * 2) as u16;
    let print_bytes = (print_utf16.len() * 2) as u16;
    let data_len: u16 = 8 + sub_bytes + 2 + print_bytes + 2;

    let mut buf = Vec::with_capacity(8 + usize::from(data_len));
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&sub_bytes.to_le_bytes()); // SubstituteNameLength
    buf.extend_from_slice(&(sub_bytes + 2).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&print_bytes.to_le_bytes()); // PrintNameLength
    for w in &sub_utf16 {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for w in &print_utf16 {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());

    fs::create_dir(link).with_context(|| format!("create junction dir {}", link.display()))?;
    let set_res = (|| -> Result<()> {
        let wide = to_wide_null(link.as_os_str());
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("open junction {}", link.display()));
        }
        let _guard = HandleGuard(handle);
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_REPARSE_POINT,
                buf.as_ptr().cast(),
                buf.len() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("FSCTL_SET_REPARSE_POINT {}", link.display()));
        }
        Ok(())
    })();
    if set_res.is_err() {
        let _ = fs::remove_dir(link);
    }
    set_res
}

/// Read the target of an NTFS Junction (Mount Point) at `link`.
/// Returns `Ok(None)` if `link` is not a mount-point reparse point.
pub(crate) fn read_junction(link: &Path) -> Result<Option<PathBuf>> {
    let Some(id) = file_identity(link)? else {
        return Ok(None);
    };
    if !id.is_reparse_point || !id.is_dir {
        return Ok(None);
    }
    let wide = to_wide_null(link.as_os_str());
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("open reparse point {}", link.display()));
    }
    let _guard = HandleGuard(handle);
    let mut buf = vec![0u8; MAX_REPARSE_DATA_BUFFER_SIZE];
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_REPARSE_POINT,
            ptr::null(),
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("FSCTL_GET_REPARSE_POINT {}", link.display()));
    }
    let returned = returned as usize;
    if returned < 16 {
        return Ok(None);
    }
    let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    if tag != IO_REPARSE_TAG_MOUNT_POINT {
        return Ok(None);
    }
    let sub_offset = usize::from(u16::from_le_bytes(buf[8..10].try_into().unwrap()));
    let sub_len = usize::from(u16::from_le_bytes(buf[10..12].try_into().unwrap()));
    let path_start = 16 + sub_offset;
    let path_end = path_start.saturating_add(sub_len);
    if path_end > returned || !sub_len.is_multiple_of(2) {
        bail!("malformed mount-point reparse data at {}", link.display());
    }
    let utf16: Vec<u16> = buf[path_start..path_end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let raw = String::from_utf16_lossy(&utf16);
    let cleaned = raw
        .strip_prefix(r"\??\")
        .or_else(|| raw.strip_prefix(r"\\?\"))
        .unwrap_or(&raw);
    Ok(Some(PathBuf::from(cleaned)))
}

fn link_shared_dir(real: &Path, link: &Path) -> Result<()> {
    match file_identity(link)? {
        None => create_junction(real, link),
        Some(_) => {
            let target = read_junction(link)?;
            ensure!(
                target.as_deref().is_some_and(|t| paths_equal_win(t, real)),
                "refusing to replace unexpected profile entry {}",
                link.display()
            );
            Ok(())
        }
    }
}

fn link_shared_file(real: &Path, link: &Path) -> Result<()> {
    match fs::hard_link(real, link) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let real_id = file_identity(real)?
                .with_context(|| format!("missing shared file {}", real.display()))?;
            let link_id = file_identity(link)?
                .with_context(|| format!("missing profile entry {}", link.display()))?;
            ensure!(
                !link_id.is_dir
                    && !link_id.is_reparse_point
                    && link_id.volume_serial == real_id.volume_serial
                    && link_id.file_index == real_id.file_index,
                "refusing to replace unexpected profile entry {}",
                link.display()
            );
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("hard link {}", link.display())),
    }
}

// Standalone agy migrates the host directory without changing old profile
// junctions. Retarget only a known junction, never move or merge user dirs.
// Caller holds setup_lock, serializing profile preparation.
fn migrate_config_link(local: &Path, legacy: &Path, shared: &Path, target: &Path) -> Result<()> {
    match file_identity(legacy)? {
        Some(id) if id.is_reparse_point => {
            let legacy_target = read_junction(legacy)?;
            ensure!(
                legacy_target
                    .as_deref()
                    .is_some_and(|t| paths_equal_win(t, shared)),
                "unexpected legacy config link: {}",
                legacy.display()
            );
        }
        Some(_) => {
            directory(legacy, false)?;
            ensure!(
                fs::read_dir(legacy)?.next().transpose()?.is_none(),
                "conflicting config directories: {} and {}. Resolve their contents before retrying",
                legacy.display(),
                shared.display()
            );
        }
        None => (),
    }
    let current = read_junction(local)?;
    ensure!(
        current
            .as_deref()
            .is_some_and(|t| paths_equal_win(t, legacy)),
        "profile link changed during migration: {}",
        local.display()
    );
    // RemoveDirectoryW removes the junction itself without touching its target.
    fs::remove_dir(local).with_context(|| format!("remove old junction {}", local.display()))?;
    create_junction(target, local)
}

fn link_config_dir(paths: &Paths, ap: &AccountPaths, name: &str) -> Result<()> {
    let legacy = paths.real.join(name);
    let shared = paths.real_gemini.join("config").join(name);
    let local = ap.store.join(name);
    let target = ap.gemini.join("config").join(name);
    let old_link = read_junction(&local)?
        .as_deref()
        .is_some_and(|t| paths_equal_win(t, &legacy));

    let shared_id = file_identity(&shared)?;
    if let Some(sid) = &shared_id
        && sid.is_reparse_point
    {
        let shared_target = read_junction(&shared)?;
        ensure!(
            shared_target
                .as_deref()
                .is_some_and(|t| paths_equal_win(t, &legacy)),
            "unexpected shared config link: {}",
            shared.display()
        );
        directory(&legacy, false)?;
        if old_link {
            return Ok(());
        }
    } else if shared_id.is_none()
        && file_identity(&legacy)?.is_some_and(|lid| lid.is_dir && !lid.is_reparse_point)
    {
        directory(&legacy, false)?;
        return link_shared_dir(&legacy, &local);
    } else {
        directory(&shared, false)?;
        if old_link {
            return migrate_config_link(&local, &legacy, &shared, &target);
        }
    }
    link_shared_dir(&target, &local)
}

pub fn prepare(paths: &Paths, n: u32, idle: bool) -> Result<()> {
    preflight(paths, n)?;
    let ap = paths.account(n);
    directory(&paths.real_gemini, false)?;
    directory(&paths.real, false)?;
    directory(&ap.dir.join("base"), true)?;
    let config = paths.real_gemini.join("config");
    directory(&config, false)?;
    link_shared_dir(&config, &ap.gemini.join("config"))?;
    for name in ["AGENTS.md", "GEMINI.md"] {
        let file = paths.real_gemini.join(name);
        let local = ap.gemini.join(name);
        if file_identity(&file)?.is_some_and(|id| !id.is_dir && !id.is_reparse_point) {
            link_shared_file(&file, &local)?;
        } else if let Some(id) = file_identity(&local)? {
            ensure!(
                !id.is_dir && !id.is_reparse_point,
                "refusing to replace unexpected profile entry {}",
                local.display()
            );
        }
    }
    for name in ["plugins", "agents", "skills", "workflows"] {
        link_config_dir(paths, &ap, name)?;
    }
    for name in CLI_DIRS {
        let real = paths.real.join(name);
        directory(&real, false)?;
        link_shared_dir(&real, &ap.store.join(name))?;
    }
    // Recover edits left by an interrupted daemon before refreshing idle copies.
    flush(paths, n)?;
    if idle {
        for (name, kind) in SHARED_FILES {
            let src = paths.real.join(name);
            let local = ap.store.join(name);
            let snapshot = ap.dir.join("base").join(name);
            if check_file(&src)? {
                let content = fs::read(&src)?;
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
                    fs::remove_file(&local)?;
                }
                fs::remove_file(&snapshot)?;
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

fn flush_file(ap: &AccountPaths, real: &Path, name: &str, kind: Kind) -> Result<()> {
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
// out, even when a user has signed in via Windows Credential Manager.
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
    directory(&probe, true)?;
    let outcome = probe_login(agy, &probe);
    let remove = fs::remove_dir_all(&probe).context("remove empty profile probe");
    outcome?;
    remove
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
            let _ = child.wait();
            bail!("agy login profile check timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Spawn the Windows daemon via `CreateProcessW` with `bInheritHandles = FALSE`
/// so the detached daemon never inherits parent shell stdout/stderr pipes or
/// startup lock handles.
pub(crate) fn spawn_detached_daemon(
    exe: &Path,
    cwd: &Path,
    resolved_agy: Option<&Path>,
) -> Result<()> {
    use std::collections::BTreeMap;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let app = to_wide_null(exe.as_os_str());
    let mut cmdline = OsString::from("\"");
    cmdline.push(exe.as_os_str());
    cmdline.push("\" daemon");
    let mut cmdline_w = to_wide_null(&cmdline);
    let cwd_w = to_wide_null(cwd.as_os_str());

    let mut vars: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if matches!(upper.as_str(), "SSH_CLIENT" | "SSH_CONNECTION" | "SSH_TTY") {
            continue;
        }
        vars.insert(upper, (k, v));
    }
    vars.insert(
        crate::launcher::INTERNAL_CLI_ENV.to_string(),
        (
            OsString::from(crate::launcher::INTERNAL_CLI_ENV),
            OsString::from("1"),
        ),
    );
    vars.insert(
        crate::launcher::DAEMON_LOG_ENV.to_string(),
        (
            OsString::from(crate::launcher::DAEMON_LOG_ENV),
            OsString::from("1"),
        ),
    );
    if let Some(agy) = resolved_agy {
        vars.insert(
            "AGY_BIN".to_string(),
            (OsString::from("AGY_BIN"), agy.as_os_str().to_os_string()),
        );
    }
    let mut env_block: Vec<u16> = Vec::new();
    for (k, v) in vars.into_values() {
        env_block.extend(k.encode_wide());
        env_block.push(u16::from(b'='));
        env_block.extend(v.encode_wide());
        env_block.push(0);
    }
    env_block.push(0);

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            cmdline_w.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NEW_PROCESS_GROUP
                | DETACHED_PROCESS
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr().cast(),
            cwd_w.as_ptr(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("start daemon");
    }
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}

fn same_file_contents(a: &Path, b: &Path) -> Result<bool> {
    let ma = fs::metadata(a)?;
    let mb = fs::metadata(b)?;
    if ma.len() != mb.len() {
        return Ok(false);
    }
    let mut fa = fs::File::open(a)?;
    let mut fb = fs::File::open(b)?;
    let mut ba = [0u8; 65536];
    let mut bb = [0u8; 65536];
    loop {
        let na = fa.read(&mut ba)?;
        let nb = fb.read(&mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn is_reusable_win_link(
    dest: &Path,
    dest_id: &agy_accounts::win_sec::FileIdentity,
    exe: &Path,
    exe_id: &agy_accounts::win_sec::FileIdentity,
) -> Result<bool> {
    if dest_id.is_dir || dest_id.is_reparse_point {
        return Ok(false);
    }
    if dest_id.volume_serial == exe_id.volume_serial && dest_id.file_index == exe_id.file_index {
        return Ok(true);
    }
    same_file_contents(dest, exe)
}

fn copy_file_no_overwrite(src: &Path, dest: &Path) -> Result<()> {
    let mut reader = fs::File::open(src)?;
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    if let Err(e) = io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(dest);
        return Err(e.into());
    }
    Ok(())
}

/// Create `agy-1.exe..agy-<count>.exe` and `agyc.exe` in `dir`, reusing entries
/// that already match the running executable and refusing to replace foreign ones.
pub(crate) fn link_commands(count: u32, dir: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let exe_id = file_identity(&exe)?.with_context(|| format!("inspect {}", exe.display()))?;
    fs::create_dir_all(dir)?;
    let links: Vec<PathBuf> = (1..=count)
        .map(|n| dir.join(format!("agy-{n}.exe")))
        .chain(std::iter::once(dir.join("agyc.exe")))
        .collect();
    let mut missing = Vec::new();
    for dest in &links {
        match file_identity(dest)? {
            None => missing.push(dest),
            Some(id) if is_reusable_win_link(dest, &id, &exe, &exe_id)? => {}
            Some(_) => bail!("refusing to replace existing command {}", dest.display()),
        }
    }
    for dest in missing {
        match fs::hard_link(&exe, dest) {
            Ok(()) => {}
            Err(e)
                if e.kind() == io::ErrorKind::CrossesDevices || e.raw_os_error() == Some(17) =>
            {
                copy_file_no_overwrite(&exe, dest)
                    .with_context(|| format!("copy {}", dest.display()))?;
            }
            Err(e) => return Err(e).with_context(|| format!("link {}", dest.display())),
        }
    }
    Ok((exe, links))
}

/// Remove an account directory tree safely in tests, detaching junctions first.
#[cfg(test)]
pub(crate) fn remove_tree_with_junctions(root: &Path) {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(Some(id)) = file_identity(&p) {
                if id.is_reparse_point && id.is_dir {
                    let _ = fs::remove_dir(&p);
                } else if id.is_dir {
                    remove_tree_with_junctions(&p);
                }
            }
        }
    }
    let _ = fs::remove_dir_all(root);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_home(tag: &str) -> Paths {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!(
            "agy-win-setup-{tag}-{}-{n}",
            std::process::id()
        ));
        remove_tree_with_junctions(&home);
        fs::create_dir_all(&home).unwrap();
        Paths::from_home(home).unwrap()
    }

    #[test]
    fn prepare_creates_junctions_hardlinks_and_flushes_edits() {
        let paths = temp_home("prepare");
        fs::create_dir_all(&paths.real).unwrap();
        fs::write(paths.real_gemini.join("GEMINI.md"), b"global guide\n").unwrap();
        fs::write(
            paths.real.join("settings.json"),
            b"{\"theme\":\"dark\",\"a\":1}\n",
        )
        .unwrap();

        prepare(&paths, 1, true).unwrap();
        let ap = paths.account(1);

        // Junctions point to host shared dirs and traverse transparently.
        let conv_target = read_junction(&ap.store.join("conversations"))
            .unwrap()
            .expect("conversations must be a junction");
        assert!(paths_equal_win(&conv_target, &paths.real.join("conversations")));
        fs::write(ap.store.join("conversations").join("c1.txt"), b"hello").unwrap();
        assert_eq!(
            fs::read(paths.real.join("conversations").join("c1.txt")).unwrap(),
            b"hello"
        );

        // GEMINI.md is hard-linked to host copy.
        assert_eq!(
            fs::read(ap.gemini.join("GEMINI.md")).unwrap(),
            b"global guide\n"
        );

        // Interrupted local edit is recovered on next prepare before idle refresh.
        fs::write(
            ap.store.join("settings.json"),
            b"{\"theme\":\"dark\",\"a\":2}\n",
        )
        .unwrap();
        fs::write(
            paths.real.join("settings.json"),
            b"{\"theme\":\"light\",\"a\":1}\n",
        )
        .unwrap();

        prepare(&paths, 1, true).unwrap();
        let merged: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.real.join("settings.json")).unwrap()).unwrap();
        assert_eq!(merged["theme"], "light");
        assert_eq!(merged["a"], 2);

        remove_tree_with_junctions(&paths.home);
    }

    #[test]
    fn prepare_refuses_unexpected_directory_at_shared_entry() {
        let paths = temp_home("conflict");
        let ap = paths.account(1);
        fs::create_dir_all(ap.store.join("conversations")).unwrap();

        let err = prepare(&paths, 1, true).unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing to replace unexpected profile entry"),
            "unexpected error: {err:#}"
        );

        remove_tree_with_junctions(&paths.home);
    }

    #[test]
    fn prepare_refuses_unexpected_shared_file_entries_even_when_host_file_missing() {
        // Case 1: host AGENTS.md is missing, account AGENTS.md is a plain directory.
        let paths1 = temp_home("agents-dir");
        let ap1 = paths1.account(1);
        fs::create_dir_all(ap1.gemini.join("AGENTS.md")).unwrap();
        let err1 = prepare(&paths1, 1, true).unwrap_err();
        assert!(
            format!("{err1:#}").contains("refusing to replace unexpected profile entry"),
            "unexpected error: {err1:#}"
        );
        assert!(file_identity(&ap1.gemini.join("AGENTS.md")).unwrap().unwrap().is_dir);
        remove_tree_with_junctions(&paths1.home);

        // Case 2: host GEMINI.md is missing, account GEMINI.md is a foreign junction.
        let paths2 = temp_home("gemini-junc");
        let ap2 = paths2.account(1);
        let foreign = paths2.home.join("foreign-dir");
        fs::create_dir_all(&foreign).unwrap();
        fs::create_dir_all(&ap2.gemini).unwrap();
        create_junction(&foreign, &ap2.gemini.join("GEMINI.md")).unwrap();
        let err2 = prepare(&paths2, 1, true).unwrap_err();
        assert!(
            format!("{err2:#}").contains("refusing to replace unexpected profile entry"),
            "unexpected error: {err2:#}"
        );
        assert!(
            file_identity(&ap2.gemini.join("GEMINI.md"))
                .unwrap()
                .unwrap()
                .is_reparse_point
        );
        remove_tree_with_junctions(&paths2.home);
    }

    #[test]
    fn check_cli_rejects_gemini_dir_and_probes_fake_agy() {
        let paths = temp_home("probe");
        let fake_agy = paths.home.join("fake-agy.cmd");
        fs::write(
            &fake_agy,
            "@echo off\r\necho Error: not signed in 1>&2\r\nexit /b 1\r\n",
        )
        .unwrap();

        // Reject user-supplied --gemini_dir and --app_data_dir.
        assert!(
            check_cli(&paths, &fake_agy, &[OsString::from("--gemini_dir=C:\\x")]).is_err()
        );
        assert!(
            check_cli(&paths, &fake_agy, &[OsString::from("--app_data_dir")]).is_err()
        );

        // Empty profile probe passes against fake agy returning exit 1 + "not signed in".
        check_cli(&paths, &fake_agy, &[OsString::from("-c")]).unwrap();

        // Fake agy claiming signed in (exit 0) must fail check_cli.
        let bad_agy = paths.home.join("bad-agy.cmd");
        fs::write(&bad_agy, "@echo off\r\nexit /b 0\r\n").unwrap();
        assert!(check_cli(&paths, &bad_agy, &[]).is_err());

        remove_tree_with_junctions(&paths.home);
    }

    #[test]
    fn link_reuse_checks_volume_serial_and_no_overwrite_copy() {
        let paths = temp_home("link-reuse");
        let exe = paths.home.join("src.exe");
        let foreign = paths.home.join("agy-1.exe");
        fs::write(&exe, b"our-binary-bytes").unwrap();
        fs::write(&foreign, b"foreign-cmd-bytes").unwrap();

        let exe_id = file_identity(&exe).unwrap().unwrap();
        let mut fake_cross_vol = file_identity(&foreign).unwrap().unwrap();
        // Simulate same file_index on a different volume with different bytes.
        fake_cross_vol.file_index = exe_id.file_index;
        fake_cross_vol.volume_serial = exe_id.volume_serial.wrapping_add(1);
        assert!(!is_reusable_win_link(&foreign, &fake_cross_vol, &exe, &exe_id).unwrap());
        assert_eq!(fs::read(&foreign).unwrap(), b"foreign-cmd-bytes");

        // Exclusive copy must refuse to overwrite an existing destination.
        assert!(copy_file_no_overwrite(&exe, &foreign).is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"foreign-cmd-bytes");

        // Exclusive copy succeeds when destination is absent and matches on reuse.
        let copied = paths.home.join("copied.exe");
        copy_file_no_overwrite(&exe, &copied).unwrap();
        let mut copied_id = file_identity(&copied).unwrap().unwrap();
        copied_id.volume_serial = exe_id.volume_serial.wrapping_add(1);
        assert!(is_reusable_win_link(&copied, &copied_id, &exe, &exe_id).unwrap());

        remove_tree_with_junctions(&paths.home);
    }
}
