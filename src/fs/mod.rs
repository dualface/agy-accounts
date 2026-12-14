//! FUSE view of one account's `~/.gemini/antigravity-cli`.
//!
//! Top-level names are routed:
//!   - shared files (settings.json, ...) are served by [`Shared`] and merged on write;
//!   - directories live in the real shared dir (most are bind-mounted over by agy-mount);
//!   - every other file (token, caches, temp files) lives in the account's store.
//!
//! Anything below a directory is plain passthrough to its backing path.

mod attr;
mod state;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use rustix::fs::{Mode, OFlags};

use self::attr::{Access, attr_from_meta, timespec};
pub(crate) use self::state::{Handle, Node, SharedHandle, State};
use crate::log;
use crate::shared::{Kind, Shared, shared_kind};
use crate::usage::UNIFIED_SESSION_FILE;

const TTL: Duration = Duration::from_secs(1);
const NO_TTL: Duration = Duration::ZERO;
const GEN: Generation = Generation(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsMode {
    /// View of `~/.gemini/antigravity-cli`: shared files merged via `Shared`,
    /// subdirectories in `real`, all other top-level files in `store`.
    Cli,
    /// View of `~/.gemini`: everything passes through to `real`, except
    /// `antigravity-unified-session` (and temp files named after it), which
    /// live in `store`.
    Gemini,
}

fn is_isolated_gemini_entry(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| {
        s == UNIFIED_SESSION_FILE
            || s.starts_with("antigravity-unified-session.")
            || s.starts_with(".antigravity-unified-session")
    })
}

pub struct AgyFs {
    account: u32,
    mode: FsMode,
    real: PathBuf,
    store: PathBuf,
    shared: Arc<Shared>,
    state: Arc<Mutex<State>>,
    gate: Arc<RwLock<()>>,
}

fn errno(e: io::Error) -> Errno {
    Errno::from(e)
}

fn rx(e: rustix::io::Errno) -> Errno {
    Errno::from_i32(e.raw_os_error())
}

impl AgyFs {
    pub fn new(
        account: u32,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
    ) -> Self {
        Self::new_with_mode(account, FsMode::Cli, real, store, shared, gate)
    }

    pub fn new_gemini(
        account: u32,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
    ) -> Self {
        Self::new_with_mode(account, FsMode::Gemini, real, store, shared, gate)
    }

    fn new_with_mode(
        account: u32,
        mode: FsMode,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
    ) -> Self {
        let mut state = State::default();
        let root = state.ino(Node::Root);
        debug_assert_eq!(root, INodeNo::ROOT.0);
        Self::with_mode_state(account, mode, real, store, shared, gate, state)
    }

    pub(crate) fn with_state(
        account: u32,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
        state: State,
    ) -> Self {
        Self::with_mode_state(account, FsMode::Cli, real, store, shared, gate, state)
    }

    pub(crate) fn with_gemini_state(
        account: u32,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
        state: State,
    ) -> Self {
        Self::with_mode_state(account, FsMode::Gemini, real, store, shared, gate, state)
    }

    fn with_mode_state(
        account: u32,
        mode: FsMode,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
        state: State,
    ) -> Self {
        Self {
            account,
            mode,
            real,
            store,
            shared,
            state: Arc::new(Mutex::new(state)),
            gate,
        }
    }

    pub(crate) fn state_handle(&self) -> Arc<Mutex<State>> {
        Arc::clone(&self.state)
    }

    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        self.state.lock().unwrap().node(ino)
    }

    fn child(&self, parent: &Node, name: &OsStr) -> Result<Node, Errno> {
        match parent {
            Node::Root => match self.mode {
                FsMode::Cli => {
                    if let Some((n, k)) = name.to_str().and_then(shared_kind) {
                        return Ok(Node::Shared(n, k));
                    }
                    let real = self.real.join(name);
                    if fs::symlink_metadata(&real).is_ok_and(|m| m.is_dir()) {
                        Ok(Node::Path(real))
                    } else {
                        Ok(Node::Path(self.store.join(name)))
                    }
                }
                FsMode::Gemini => {
                    if is_isolated_gemini_entry(name) {
                        Ok(Node::Path(self.store.join(name)))
                    } else {
                        Ok(Node::Path(self.real.join(name)))
                    }
                }
            },
            Node::Path(p) => Ok(Node::Path(p.join(name))),
            Node::Shared(..) => Err(Errno::ENOTDIR),
        }
    }

    fn attr(&self, ino: u64, node: &Node) -> Result<(FileAttr, Duration), Errno> {
        match node {
            Node::Root => {
                let root_dir = match self.mode {
                    FsMode::Cli => &self.store,
                    FsMode::Gemini => &self.real,
                };
                let m = fs::metadata(root_dir).map_err(errno)?;
                let mut a = attr_from_meta(ino, &m);
                a.kind = FileType::Directory;
                Ok((a, TTL))
            }
            Node::Shared(name, _) => {
                let m = fs::metadata(self.shared.path(name)).map_err(errno)?;
                let mut a = attr_from_meta(ino, &m);
                a.kind = FileType::RegularFile;
                Ok((a, NO_TTL))
            }
            Node::Path(p) => {
                let m = fs::symlink_metadata(p).map_err(errno)?;
                Ok((attr_from_meta(ino, &m), TTL))
            }
        }
    }

    /// Attributes through an open handle when there is one, so unlinked but
    /// open files keep working.
    fn attr_via(
        &self,
        ino: u64,
        node: &Node,
        fh: Option<FileHandle>,
    ) -> Result<(FileAttr, Duration), Errno> {
        if let Some(fh) = fh {
            let st = self.state.lock().unwrap();
            match st.handles.get(&fh.0) {
                Some(Handle::File(f)) => {
                    let m = f.metadata().map_err(errno)?;
                    return Ok((attr_from_meta(ino, &m), TTL));
                }
                Some(Handle::Shared(h)) => {
                    let len = h.buf.len() as u64;
                    drop(st);
                    let (mut a, ttl) = self.attr(ino, node)?;
                    a.size = len;
                    return Ok((a, ttl));
                }
                None => {}
            }
        }
        self.attr(ino, node)
    }

    /// Reply with an entry, allocating an inode only for names that exist.
    fn entry(&self, node: Node, reply: ReplyEntry) {
        match self.attr(0, &node) {
            Ok((mut a, ttl)) => {
                a.ino = INodeNo(self.state.lock().unwrap().ino(node));
                reply.entry(&ttl, &a, GEN)
            }
            Err(e) => reply.error(e),
        }
    }

    fn open_shared(
        &self,
        pid: u32,
        name: &'static str,
        kind: Kind,
        access: Access,
    ) -> Result<u64, Errno> {
        let owner = self.shared.owner(self.account, pid);
        let buf = if access.trunc {
            Vec::new()
        } else if access.readable {
            self.shared.read_for(owner, name).map_err(errno)?
        } else {
            self.shared
                .current(name)
                .map_err(errno)?
                .unwrap_or_default()
        };
        Ok(self
            .state
            .lock()
            .unwrap()
            .add_handle(Handle::Shared(SharedHandle {
                name,
                kind,
                buf,
                dirty: access.trunc,
                append: access.append,
                owner,
            })))
    }

    fn commit_shared(&self, h: &SharedHandle, content: &[u8]) -> Result<(), Errno> {
        self.shared
            .commit(h.owner, h.name, h.kind, content, &self.store)
            .map_err(|e| {
                log!("account {}: commit {} failed: {e}", self.account, h.name);
                errno(e)
            })
    }

    /// Merge a dirty shared handle now (flush/fsync); the handle stays open.
    fn flush_shared(&self, fh: FileHandle) -> Result<(), Errno> {
        let pending = {
            let mut st = self.state.lock().unwrap();
            match st.handles.get_mut(&fh.0) {
                Some(Handle::Shared(h)) if h.dirty => {
                    h.dirty = false;
                    Some((
                        SharedHandle {
                            name: h.name,
                            kind: h.kind,
                            buf: Vec::new(),
                            dirty: false,
                            append: h.append,
                            owner: h.owner,
                        },
                        h.buf.clone(),
                    ))
                }
                _ => None,
            }
        };
        let Some((h, content)) = pending else {
            return Ok(());
        };
        self.commit_shared(&h, &content).inspect_err(|_| {
            if let Some(Handle::Shared(live)) = self.state.lock().unwrap().handles.get_mut(&fh.0) {
                live.dirty = true;
            }
        })
    }

    fn open_path(path: &Path, flags: i32, mode: u32) -> Result<File, Errno> {
        let flags = OFlags::from_bits_retain(flags as u32) | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let fd = rustix::fs::open(path, flags, Mode::from_raw_mode(mode)).map_err(rx)?;
        Ok(File::from(fd))
    }

    fn setattr_path(
        &self,
        p: &Path,
        file: Option<&File>,
        mode: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
    ) -> Result<(), Errno> {
        if let Some(m) = mode {
            let perm = fs::Permissions::from_mode(m & 0o7777);
            match file {
                Some(f) => f.set_permissions(perm),
                None => fs::set_permissions(p, perm),
            }
            .map_err(errno)?;
        }
        if let Some(sz) = size {
            match file {
                Some(f) => f.set_len(sz),
                None => fs::OpenOptions::new()
                    .write(true)
                    .open(p)
                    .and_then(|f| f.set_len(sz)),
            }
            .map_err(errno)?;
        }
        if atime.is_some() || mtime.is_some() {
            let times = rustix::fs::Timestamps {
                last_access: timespec(atime),
                last_modification: timespec(mtime),
            };
            match file {
                Some(f) => rustix::fs::futimens(f.as_fd(), &times),
                None => rustix::fs::utimensat(
                    rustix::fs::CWD,
                    p,
                    &times,
                    rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                ),
            }
            .map_err(rx)?;
        }
        Ok(())
    }
}

impl Filesystem for AgyFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _gate = self.gate.read().unwrap();
        match self.node(parent).and_then(|p| self.child(&p, name)) {
            Ok(node) => self.entry(node, reply),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let _gate = self.gate.read().unwrap();
        if let Some(m) = fh.and_then(|h| match self.state.lock().unwrap().handles.get(&h.0) {
            Some(Handle::File(f)) => Some(f.metadata()),
            _ => None,
        }) {
            return match m {
                Ok(m) => reply.attr(&TTL, &attr_from_meta(ino.0, &m)),
                Err(e) => reply.error(errno(e)),
            };
        }
        let result = self.node(ino).and_then(|n| self.attr_via(ino.0, &n, fh));
        if let Err(e) = &result
            && *e == Errno::ENOENT
            && let Some(m) = self
                .state
                .lock()
                .unwrap()
                .open_file(ino.0)
                .map(File::metadata)
        {
            return match m {
                Ok(m) => reply.attr(&TTL, &attr_from_meta(ino.0, &m)),
                Err(e) => reply.error(errno(e)),
            };
        }
        match result {
            Ok((a, ttl)) => reply.attr(&ttl, &a),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let _gate = self.gate.read().unwrap();
        let node = match self.node(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let result = match &node {
            Node::Path(p) => {
                let st = self.state.lock().unwrap();
                let file = match fh.and_then(|h| st.handles.get(&h.0)) {
                    Some(Handle::File(f)) => Some(f),
                    _ => None,
                };
                self.setattr_path(p, file, mode, size, atime, mtime)
            }
            Node::Shared(..) => {
                if let Some(sz) = size {
                    let mut st = self.state.lock().unwrap();
                    if let Some(Handle::Shared(h)) = fh.and_then(|h| st.handles.get_mut(&h.0)) {
                        h.buf.resize(sz as usize, 0);
                        h.dirty = true;
                    }
                }
                Ok(())
            }
            Node::Root => Ok(()),
        };
        match result.and_then(|()| self.attr_via(ino.0, &node, fh)) {
            Ok((a, ttl)) => reply.attr(&ttl, &a),
            Err(e) => reply.error(e),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let _gate = self.gate.read().unwrap();
        match self.node(ino) {
            Ok(Node::Path(p)) => match fs::read_link(&p) {
                Ok(t) => reply.data(t.as_os_str().as_bytes()),
                Err(e) => reply.error(errno(e)),
            },
            Ok(_) => reply.error(Errno::EINVAL),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let _gate = self.gate.read().unwrap();
        let parent = match self.node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let path = match &parent {
            Node::Root => match self.mode {
                FsMode::Cli if name.to_str().and_then(shared_kind).is_none() => {
                    self.real.join(name)
                }
                FsMode::Gemini if !is_isolated_gemini_entry(name) => self.real.join(name),
                _ => return reply.error(Errno::EACCES),
            },
            Node::Path(p) => p.join(name),
            _ => return reply.error(Errno::EACCES),
        };
        if let Err(e) = rustix::fs::mkdir(&path, Mode::from_raw_mode(mode & !umask)) {
            return reply.error(rx(e));
        }
        self.entry(Node::Path(path), reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _gate = self.gate.read().unwrap();
        match self.node(parent).and_then(|p| self.child(&p, name)) {
            Ok(Node::Path(p)) => match fs::remove_file(&p) {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(errno(e)),
            },
            Ok(Node::Shared(n, _)) => {
                log!("account {}: ignored unlink of shared {n}", self.account);
                reply.ok()
            }
            Ok(Node::Root) => reply.error(Errno::EPERM),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _gate = self.gate.read().unwrap();
        match self.node(parent).and_then(|p| self.child(&p, name)) {
            Ok(Node::Path(p)) => match fs::remove_dir(&p) {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(errno(e)),
            },
            Ok(_) => reply.error(Errno::ENOTDIR),
            Err(e) => reply.error(e),
        }
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let _gate = self.gate.read().unwrap();
        match self.node(parent).and_then(|p| self.child(&p, link_name)) {
            Ok(Node::Path(p)) => match std::os::unix::fs::symlink(target, &p) {
                Ok(()) => self.entry(Node::Path(p), reply),
                Err(e) => reply.error(errno(e)),
            },
            Ok(_) => reply.error(Errno::EPERM),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        let resolved = (|| {
            let (p, np) = (self.node(parent)?, self.node(newparent)?);
            let src = self.child(&p, name)?;
            let mut dst = self.child(&np, newname)?;
            // A directory renamed at the top level stays in the shared dir.
            if self.mode == FsMode::Cli
                && let (Node::Root, Node::Path(from), Node::Path(_)) = (&np, &src, &dst)
                && fs::symlink_metadata(from).is_ok_and(|m| m.is_dir())
            {
                dst = Node::Path(self.real.join(newname));
            }
            Ok::<_, Errno>((src, dst))
        })();
        let (src, dst) = match resolved {
            Ok(v) => v,
            Err(e) => return reply.error(e),
        };
        match (src, dst) {
            (Node::Path(from), Node::Shared(n, k)) => {
                let content = match fs::read(&from) {
                    Ok(c) => c,
                    Err(e) => return reply.error(errno(e)),
                };
                let h = SharedHandle {
                    name: n,
                    kind: k,
                    buf: Vec::new(),
                    dirty: false,
                    append: false,
                    owner: self.shared.owner(self.account, req.pid()),
                };
                if let Err(e) = self.commit_shared(&h, &content) {
                    return reply.error(e);
                }
                let _ = fs::remove_file(&from);
                self.state
                    .lock()
                    .unwrap()
                    .retarget(&Node::Path(from), Node::Shared(n, k));
                reply.ok()
            }
            (Node::Shared(n, k), Node::Path(to)) => {
                let written = self
                    .shared
                    .current(n)
                    .map(|c| c.unwrap_or_default())
                    .and_then(|c| fs::write(&to, c));
                match written {
                    Ok(()) => {
                        self.state
                            .lock()
                            .unwrap()
                            .retarget(&Node::Shared(n, k), Node::Path(to));
                        reply.ok()
                    }
                    Err(e) => reply.error(errno(e)),
                }
            }
            (Node::Path(from), Node::Path(to)) => {
                let rflags = rustix::fs::RenameFlags::from_bits_retain(flags.bits());
                match rustix::fs::renameat_with(
                    rustix::fs::CWD,
                    &from,
                    rustix::fs::CWD,
                    &to,
                    rflags,
                ) {
                    Ok(()) => {
                        let exchange = rflags.contains(rustix::fs::RenameFlags::EXCHANGE);
                        self.state.lock().unwrap().rekey(&from, &to, exchange);
                        reply.ok()
                    }
                    Err(e) => reply.error(rx(e)),
                }
            }
            (Node::Shared(..), Node::Shared(..)) => reply.ok(),
            _ => reply.error(Errno::EPERM),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let _gate = self.gate.read().unwrap();
        match self.node(ino) {
            Ok(Node::Shared(n, k)) => {
                match self.open_shared(req.pid(), n, k, Access::of(flags.0)) {
                    Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
                    Err(e) => reply.error(e),
                }
            }
            Ok(Node::Path(p)) => {
                let raw = flags.0 & !(libc::O_CREAT | libc::O_EXCL | libc::O_NOCTTY);
                match Self::open_path(&p, raw, 0) {
                    Ok(f) => {
                        let fh = self.state.lock().unwrap().add_file(ino.0, f);
                        reply.opened(FileHandle(fh), FopenFlags::empty())
                    }
                    Err(e) => reply.error(e),
                }
            }
            Ok(Node::Root) => reply.error(Errno::EISDIR),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let _gate = self.gate.read().unwrap();
        let st = self.state.lock().unwrap();
        match st.handles.get(&fh.0) {
            Some(Handle::File(f)) => {
                let mut buf = vec![0u8; size as usize];
                let mut done = 0;
                while done < buf.len() {
                    match f.read_at(&mut buf[done..], offset + done as u64) {
                        Ok(0) => break,
                        Ok(n) => done += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return reply.error(errno(e)),
                    }
                }
                reply.data(&buf[..done])
            }
            Some(Handle::Shared(h)) => {
                let start = (offset as usize).min(h.buf.len());
                let end = (start + size as usize).min(h.buf.len());
                reply.data(&h.buf[start..end])
            }
            None => reply.error(Errno::EBADF),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _wflags: WriteFlags,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let _gate = self.gate.read().unwrap();
        let mut st = self.state.lock().unwrap();
        match st.handles.get_mut(&fh.0) {
            Some(Handle::File(f)) => match f.write_all_at(data, offset) {
                Ok(()) => reply.written(data.len() as u32),
                Err(e) => reply.error(errno(e)),
            },
            Some(Handle::Shared(h)) => {
                if h.append {
                    h.buf.extend_from_slice(data);
                } else {
                    let off = offset as usize;
                    if h.buf.len() < off + data.len() {
                        h.buf.resize(off + data.len(), 0);
                    }
                    h.buf[off..off + data.len()].copy_from_slice(data);
                }
                h.dirty = true;
                reply.written(data.len() as u32)
            }
            None => reply.error(Errno::EBADF),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        match self.flush_shared(fh) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        let handle = self.state.lock().unwrap().remove_handle(fh.0);
        if let Some(Handle::Shared(h)) = handle
            && h.dirty
        {
            let _ = self.commit_shared(&h, &h.buf);
        }
        reply.ok()
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        let file_sync = {
            let st = self.state.lock().unwrap();
            match st.handles.get(&fh.0) {
                Some(Handle::File(f)) if datasync => Some(f.sync_data().map_err(errno)),
                Some(Handle::File(f)) => Some(f.sync_all().map_err(errno)),
                _ => None,
            }
        };
        match file_sync.unwrap_or_else(|| self.flush_shared(fh)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let _gate = self.gate.read().unwrap();
        reply.opened(FileHandle(0), FopenFlags::empty())
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let _gate = self.gate.read().unwrap();
        let node = match self.node(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let mut entries: Vec<(OsString, Node, FileType)> = Vec::new();
        match &node {
            Node::Root => match self.mode {
                FsMode::Cli => {
                    for (n, k) in crate::shared::SHARED_FILES {
                        if self.shared.exists(n) {
                            entries.push((n.into(), Node::Shared(n, k), FileType::RegularFile));
                        }
                    }
                    let mut seen: HashSet<OsString> =
                        entries.iter().map(|e| e.0.clone()).collect();
                    if let Ok(rd) = fs::read_dir(&self.real) {
                        for e in rd.flatten() {
                            if e.file_type().is_ok_and(|t| t.is_dir())
                                && seen.insert(e.file_name())
                            {
                                entries.push((
                                    e.file_name(),
                                    Node::Path(e.path()),
                                    FileType::Directory,
                                ));
                            }
                        }
                    }
                    if let Ok(rd) = fs::read_dir(&self.store) {
                        for e in rd.flatten() {
                            if seen.insert(e.file_name()) {
                                let t = dirent_type(&e);
                                entries.push((e.file_name(), Node::Path(e.path()), t));
                            }
                        }
                    }
                }
                FsMode::Gemini => {
                    let mut seen: HashSet<OsString> = HashSet::new();
                    if let Ok(rd) = fs::read_dir(&self.real) {
                        for e in rd.flatten() {
                            let name = e.file_name();
                            if !is_isolated_gemini_entry(&name) && seen.insert(name.clone()) {
                                let t = dirent_type(&e);
                                entries.push((name, Node::Path(e.path()), t));
                            }
                        }
                    }
                    if let Ok(rd) = fs::read_dir(&self.store) {
                        for e in rd.flatten() {
                            let name = e.file_name();
                            if is_isolated_gemini_entry(&name) && seen.insert(name.clone()) {
                                let t = dirent_type(&e);
                                entries.push((name, Node::Path(e.path()), t));
                            }
                        }
                    }
                }
            },
            Node::Path(p) => match fs::read_dir(p) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        let t = dirent_type(&e);
                        entries.push((e.file_name(), Node::Path(e.path()), t));
                    }
                }
                Err(e) => return reply.error(errno(e)),
            },
            Node::Shared(..) => return reply.error(Errno::ENOTDIR),
        }
        let mut st = self.state.lock().unwrap();
        let mut all = vec![
            (OsString::from("."), ino.0, FileType::Directory),
            (OsString::from(".."), ino.0, FileType::Directory),
        ];
        for (name, n, t) in entries {
            let i = st.ino(n);
            all.push((name, i, t));
        }
        for (idx, (name, i, t)) in all.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(i), (idx + 1) as u64, t, &name) {
                break;
            }
        }
        reply.ok()
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        reply.ok()
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let _gate = self.gate.read().unwrap();
        match rustix::fs::statvfs(&self.store) {
            Ok(s) => reply.statfs(
                s.f_blocks,
                s.f_bfree,
                s.f_bavail,
                s.f_files,
                s.f_ffree,
                s.f_bsize as u32,
                s.f_namemax as u32,
                s.f_frsize as u32,
            ),
            Err(e) => reply.error(rx(e)),
        }
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        let _gate = self.gate.read().unwrap();
        reply.ok()
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let _gate = self.gate.read().unwrap();
        let node = match self.node(parent).and_then(|p| self.child(&p, name)) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match node {
            Node::Shared(n, k) => {
                let existed = match self.shared.ensure_exists(n) {
                    Ok(x) => x,
                    Err(e) => return reply.error(errno(e)),
                };
                if existed && flags & libc::O_EXCL != 0 {
                    return reply.error(Errno::EEXIST);
                }
                let node = Node::Shared(n, k);
                let (mut a, _) = match self.attr(0, &node) {
                    Ok(v) => v,
                    Err(e) => return reply.error(e),
                };
                let mut access = Access::of(flags);
                access.trunc |= !existed;
                let fh = match self.open_shared(req.pid(), n, k, access) {
                    Ok(fh) => fh,
                    Err(e) => return reply.error(e),
                };
                let mut st = self.state.lock().unwrap();
                a.ino = INodeNo(st.ino(node));
                if let Some(Handle::Shared(h)) = st.handles.get(&fh) {
                    a.size = h.buf.len() as u64;
                }
                drop(st);
                reply.created(
                    &NO_TTL,
                    &a,
                    GEN,
                    FileHandle(fh),
                    FopenFlags::FOPEN_DIRECT_IO,
                )
            }
            Node::Path(p) => {
                let created = Self::open_path(&p, flags | libc::O_CREAT, mode & !umask)
                    .and_then(|f| f.metadata().map(|m| (f, m)).map_err(errno));
                match created {
                    Ok((f, m)) => {
                        let mut st = self.state.lock().unwrap();
                        let ino = st.ino(Node::Path(p));
                        let fh = st.add_file(ino, f);
                        drop(st);
                        reply.created(
                            &TTL,
                            &attr_from_meta(ino, &m),
                            GEN,
                            FileHandle(fh),
                            FopenFlags::empty(),
                        )
                    }
                    Err(e) => reply.error(e),
                }
            }
            Node::Root => reply.error(Errno::EEXIST),
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        let st = self.state.lock().unwrap();
        match st.handles.get(&fh.0) {
            Some(Handle::File(f)) => {
                let flags = rustix::fs::FallocateFlags::from_bits_retain(mode as u32);
                match rustix::fs::fallocate(f.as_fd(), flags, offset, length) {
                    Ok(()) => reply.ok(),
                    Err(e) => reply.error(rx(e)),
                }
            }
            Some(Handle::Shared(_)) => reply.ok(),
            None => reply.error(Errno::EBADF),
        }
    }
}

fn dirent_type(e: &fs::DirEntry) -> FileType {
    match e.file_type() {
        Ok(t) if t.is_dir() => FileType::Directory,
        Ok(t) if t.is_symlink() => FileType::Symlink,
        _ => FileType::RegularFile,
    }
}

#[cfg(test)]
mod tests;
