//! Single-threaded mount helper. Only this binary receives CAP_SYS_ADMIN.
//! Never accept bind pairs from the caller or resolve paths through symlinks.
#[path = "home.rs"]
mod home;
use std::env;
use std::ffi::{CStr, OsStr};
use std::os::fd::OwnedFd;
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, Mode, OFlags, ResolveFlags};
use rustix::mount::{
    self, MountPropagationFlags as Prop, MoveMountFlags as Move, OpenTreeFlags as Tree,
};
use rustix::process;
use rustix::thread::{self, CapabilitySet, CapabilitySets, UnshareFlags};

fn directory(parent: &OwnedFd, name: &Path) -> Result<OwnedFd> {
    let fd = fs::openat2(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .with_context(|| format!("open {}", name.display()))?;
    ensure!(
        fs::fstat(&fd)?.st_uid == process::getuid().as_raw(),
        "unexpected directory owner: {}",
        name.display()
    );
    Ok(fd)
}

fn bind(source: &OwnedFd, target: &OwnedFd) -> Result<()> {
    let tree = mount::open_tree(
        source,
        "",
        Tree::OPEN_TREE_CLONE | Tree::OPEN_TREE_CLOEXEC | Tree::AT_EMPTY_PATH | Tree::AT_RECURSIVE,
    )?;
    mount::move_mount(
        &tree,
        "",
        target,
        "",
        Move::MOVE_MOUNT_F_EMPTY_PATH | Move::MOVE_MOUNT_T_EMPTY_PATH,
    )?;
    Ok(())
}

// A shared file may have been atomically renamed since readdir.
fn is_shared_dir(real: &OwnedFd, name: &CStr) -> Result<bool> {
    match fs::statat(real, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::Directory),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn bind_shared_subdirs(real: &OwnedFd, view: &OwnedFd, skip: Option<&CStr>) -> Result<()> {
    for entry in fs::Dir::new(fs::openat(
        real,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." || skip == Some(name) {
            continue;
        }
        if !is_shared_dir(real, name)? {
            continue;
        }
        let path = Path::new(OsStr::from_bytes(name.to_bytes()));
        bind(&directory(real, path)?, &directory(view, path)?)
            .with_context(|| format!("bind shared directory {path:?}"))?;
    }
    Ok(())
}

fn mount_account(home: &OwnedFd, account: u32) -> Result<()> {
    let base = directory(home, Path::new(&format!(".agy-accounts/{account}")))?;
    let view = directory(&base, Path::new("mnt"))?;
    ensure!(
        fs::fstatfs(&view)?.f_type == libc::FUSE_SUPER_MAGIC as _,
        "account FUSE mount missing"
    );
    let gemini_view = directory(&base, Path::new("gemini-mnt"))?;
    ensure!(
        fs::fstatfs(&gemini_view)?.f_type == libc::FUSE_SUPER_MAGIC as _,
        "account gemini FUSE mount missing"
    );
    let cfg = directory(&base, Path::new("config-antigravity"))?;
    let real_gemini = directory(home, Path::new(".gemini"))?;
    let real_cli = directory(&real_gemini, Path::new("antigravity-cli"))?;
    let config = directory(home, Path::new(".config/antigravity"))?;

    // Attach shared directories to the private FUSE mounts before cloning
    // the entire tree. Both ends stay pinned even if a name is replaced.
    bind_shared_subdirs(&real_cli, &view, None)?;
    bind_shared_subdirs(&real_gemini, &gemini_view, Some(c"antigravity-cli"))?;
    bind(
        &view,
        &directory(&gemini_view, Path::new("antigravity-cli"))?,
    )
    .context("bind account CLI FUSE view")?;

    bind(&cfg, &config).context("bind account config")?;
    bind(&gemini_view, &real_gemini).context("bind account gemini FUSE view")
}

pub fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let account = args
        .next()
        .context("missing account")?
        .to_string_lossy()
        .parse::<u32>()?;
    let parent = args
        .next()
        .context("missing parent")?
        .to_string_lossy()
        .parse::<u32>()?;
    let program = args.next().context("missing program")?;
    let uid = process::getuid();
    ensure!(
        account != 0 && !uid.is_root() && uid == process::geteuid(),
        "invalid account or uid"
    );
    thread::set_no_new_privs(true)?;
    process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))?;
    ensure!(
        process::getppid().map(|p| p.as_raw_nonzero().get()) == Some(parent as i32),
        "launcher exited"
    );

    let home = env::var_os("HOME").context("missing HOME")?;
    home::validate(Path::new(&home))?;
    // Single-threaded. Open all mount descriptors inside the new namespace.
    unsafe { thread::unshare_unsafe(UnshareFlags::NEWNS) }
        .context("create mount namespace (check make install)")?;
    mount::mount_change("/", Prop::PRIVATE | Prop::REC)?;
    let root = fs::open(
        "/",
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let home = directory(&root, Path::new(&home).strip_prefix("/")?)?;
    mount_account(&home, account)?;

    let none = CapabilitySet::empty();
    thread::set_capabilities(
        None,
        CapabilitySets {
            effective: none,
            permitted: none,
            inheritable: none,
        },
    )?;
    let cwd = env::current_dir()?;
    Err(Command::new(program).args(args).current_dir(cwd).exec()).context("exec agy")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn rejects_symlinks_and_paths_outside_root() {
        let dir = env::temp_dir().join(format!("agy-mount-test-{}", process::getpid()));
        std::fs::create_dir(&dir).unwrap();
        let root = fs::open(&dir, OFlags::PATH | OFlags::DIRECTORY, Mode::empty()).unwrap();
        symlink(".", dir.join("link")).unwrap();
        assert!(!is_shared_dir(&root, c"link").unwrap());
        assert!(is_shared_dir(&root, c".").unwrap());
        assert!(directory(&root, Path::new(".")).is_ok());
        for name in ["..", "/", "link", "link/."] {
            assert!(directory(&root, Path::new(name)).is_err());
        }
        std::fs::remove_file(dir.join("link")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn tolerates_only_disappearing_entries() {
        let dir = env::temp_dir().join(format!("agy-rename-test-{}", process::getpid()));
        std::fs::create_dir(&dir).unwrap();
        let root = fs::open(&dir, OFlags::PATH | OFlags::DIRECTORY, Mode::empty()).unwrap();
        let tmp = dir.join("settings.tmp");
        std::fs::write(&tmp, b"{}").unwrap();
        let entry = std::fs::read_dir(&dir)
            .unwrap()
            .find(|e| e.as_ref().unwrap().path() == tmp)
            .unwrap()
            .unwrap();
        std::fs::rename(&tmp, dir.join("settings.json")).unwrap();
        let name = std::ffi::CString::new(entry.file_name().as_bytes()).unwrap();
        assert!(!is_shared_dir(&root, &name).unwrap());
        assert!(is_shared_dir(&root, c"settings.json/child").is_err());
        std::fs::remove_file(dir.join("settings.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
