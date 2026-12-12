//! FUSE view of one account's `~/.gemini/antigravity-cli`.
//!
//! Top-level names are routed:
//!   - shared files (settings.json, ...) are served by [`Shared`] and merged on write;
//!   - directories live in the real shared dir (most are bind-mounted over by bwrap);
//!   - every other file (token, caches, temp files) lives in the account's store.
//!
//! Anything below a directory is plain passthrough to its backing path.

use std::collections::HashMap;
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

use crate::log;
use crate::shared::{Kind, Shared, shared_kind};

const TTL: Duration = Duration::from_secs(1);
const NO_TTL: Duration = Duration::ZERO;
const GEN: Generation = Generation(0);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Node {
    Root,
    Shared(&'static str, Kind),
    Path(PathBuf),
}

pub(crate) enum Handle {
    File(File),
    Shared {
        name: &'static str,
        kind: Kind,
        buf: Vec<u8>,
        dirty: bool,
        pid: u32,
    },
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) by_ino: HashMap<u64, Node>,
    pub(crate) by_node: HashMap<Node, u64>,
    pub(crate) next_ino: u64,
    pub(crate) handles: HashMap<u64, Handle>,
    pub(crate) next_fh: u64,
}

impl State {
    pub(crate) fn ino(&mut self, node: Node) -> u64 {
        if let Some(i) = self.by_node.get(&node) {
            return *i;
        }
        self.next_ino += 1;
        let i = self.next_ino;
        self.by_ino.insert(i, node.clone());
        self.by_node.insert(node, i);
        i
    }

    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        self.by_ino.get(&ino.0).cloned().ok_or(Errno::ENOENT)
    }

    pub(crate) fn add_handle(&mut self, h: Handle) -> u64 {
        self.next_fh += 1;
        self.handles.insert(self.next_fh, h);
        self.next_fh
    }

    /// After a rename the kernel keeps the source inode under the new name;
    /// point that inode at the destination node so cached dentries resolve.
    fn retarget(&mut self, from: &Node, to: Node) {
        if let Some(i) = self.by_node.remove(from) {
            self.by_ino.insert(i, to.clone());
            self.by_node.insert(to, i);
        }
    }

    fn rekey(&mut self, from: &Path, to: &Path) {
        let moved: Vec<(u64, PathBuf)> = self
            .by_ino
            .iter()
            .filter_map(|(i, n)| match n {
                Node::Path(p) if p.starts_with(from) => {
                    let rest = p.strip_prefix(from).unwrap();
                    let moved = if rest.as_os_str().is_empty() {
                        to.to_path_buf()
                    } else {
                        to.join(rest)
                    };
                    Some((*i, moved))
                }
                _ => None,
            })
            .collect();
        for (i, p) in moved {
            if let Some(old) = self.by_ino.insert(i, Node::Path(p.clone())) {
                self.by_node.remove(&old);
            }
            self.by_node.insert(Node::Path(p), i);
        }
    }
}

pub struct AgyFs {
    account: u32,
    real: PathBuf,
    store: PathBuf,
    shared: Arc<Shared>,
    state: Arc<Mutex<State>>,
    gate: Arc<RwLock<()>>,
}

fn errno(e: io::Error) -> Errno {
    Errno::from(e)
}

fn system_time(secs: i64, nsecs: i64) -> SystemTime {
    if secs >= 0 {
        SystemTime::UNIX_EPOCH + Duration::new(secs as u64, nsecs as u32)
    } else {
        SystemTime::UNIX_EPOCH
    }
}

fn attr_from_meta(ino: u64, m: &fs::Metadata) -> FileAttr {
    use std::os::unix::fs::MetadataExt;
    let kind = match m.file_type() {
        t if t.is_dir() => FileType::Directory,
        t if t.is_symlink() => FileType::Symlink,
        _ => FileType::RegularFile,
    };
    FileAttr {
        ino: INodeNo(ino),
        size: m.size(),
        blocks: m.blocks(),
        atime: system_time(m.atime(), m.atime_nsec()),
        mtime: system_time(m.mtime(), m.mtime_nsec()),
        ctime: system_time(m.ctime(), m.ctime_nsec()),
        crtime: system_time(m.ctime(), m.ctime_nsec()),
        kind,
        perm: (m.mode() & 0o7777) as u16,
        nlink: m.nlink() as u32,
        uid: m.uid(),
        gid: m.gid(),
        rdev: m.rdev() as u32,
        blksize: m.blksize() as u32,
        flags: 0,
    }
}

impl AgyFs {
    pub fn new(
        account: u32,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
    ) -> Self {
        let mut state = State::default();
        let root = state.ino(Node::Root);
        debug_assert_eq!(root, INodeNo::ROOT.0);
        Self::with_state(account, real, store, shared, gate, state)
    }

    pub(crate) fn with_state(
        account: u32,
        real: PathBuf,
        store: PathBuf,
        shared: Arc<Shared>,
        gate: Arc<RwLock<()>>,
        state: State,
    ) -> Self {
        Self {
            account,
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

    fn child(&self, parent: &Node, name: &OsStr) -> Result<Node, Errno> {
        match parent {
            Node::Root => {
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
            Node::Path(p) => Ok(Node::Path(p.join(name))),
            Node::Shared(..) => Err(Errno::ENOTDIR),
        }
    }

    fn attr(&self, ino: u64, node: &Node) -> Result<(FileAttr, Duration), Errno> {
        match node {
            Node::Root => {
                let m = fs::metadata(&self.store).map_err(errno)?;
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

    fn entry(&self, node: Node, reply: ReplyEntry) {
        let ino = self.state.lock().unwrap().ino(node.clone());
        match self.attr(ino, &node) {
            Ok((a, ttl)) => reply.entry(&ttl, &a, GEN),
            Err(e) => reply.error(e),
        }
    }

    fn open_shared(
        &self,
        pid: u32,
        name: &'static str,
        kind: Kind,
        trunc: bool,
    ) -> Result<u64, Errno> {
        let buf = if trunc {
            self.shared
                .read_for(self.account, pid, name)
                .map_err(errno)?;
            Vec::new()
        } else {
            self.shared
                .read_for(self.account, pid, name)
                .map_err(errno)?
        };
        Ok(self.state.lock().unwrap().add_handle(Handle::Shared {
            name,
            kind,
            buf,
            dirty: trunc,
            pid,
        }))
    }

    fn commit(
        &self,
        pid: u32,
        name: &'static str,
        kind: Kind,
        content: &[u8],
    ) -> Result<(), Errno> {
        self.shared
            .commit(self.account, pid, name, kind, content, &self.store)
            .map_err(|e| {
                log!("account {}: commit {name} failed: {e}", self.account);
                errno(e)
            })
    }

    fn open_path(path: &Path, flags: i32, mode: u32) -> Result<File, Errno> {
        let flags = OFlags::from_bits_retain(flags as u32) | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let fd = rustix::fs::open(path, flags, Mode::from_raw_mode(mode))
            .map_err(|e| Errno::from_i32(e.raw_os_error()))?;
        Ok(File::from(fd))
    }
}

impl Filesystem for AgyFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _gate = self.gate.read().unwrap();
        let parent = match self.state.lock().unwrap().node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.child(&parent, name) {
            Ok(node) => self.entry(node, reply),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let _gate = self.gate.read().unwrap();
        let node = match self.state.lock().unwrap().node(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.attr(ino.0, &node) {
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
        let node = match self.state.lock().unwrap().node(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let result: Result<(), Errno> = (|| {
            match &node {
                Node::Path(p) => {
                    if let Some(m) = mode {
                        fs::set_permissions(p, fs::Permissions::from_mode(m & 0o7777))
                            .map_err(errno)?;
                    }
                    if let Some(sz) = size {
                        let st = self.state.lock().unwrap();
                        match fh.and_then(|h| st.handles.get(&h.0)) {
                            Some(Handle::File(f)) => f.set_len(sz).map_err(errno)?,
                            _ => {
                                drop(st);
                                fs::OpenOptions::new()
                                    .write(true)
                                    .open(p)
                                    .and_then(|f| f.set_len(sz))
                                    .map_err(errno)?
                            }
                        }
                    }
                    if atime.is_some() || mtime.is_some() {
                        let conv = |t: Option<TimeOrNow>| match t {
                            None => rustix::fs::Timespec {
                                tv_sec: 0,
                                tv_nsec: rustix::fs::UTIME_OMIT,
                            },
                            Some(TimeOrNow::Now) => rustix::fs::Timespec {
                                tv_sec: 0,
                                tv_nsec: rustix::fs::UTIME_NOW,
                            },
                            Some(TimeOrNow::SpecificTime(st)) => {
                                let d = st
                                    .duration_since(SystemTime::UNIX_EPOCH)
                                    .unwrap_or_default();
                                rustix::fs::Timespec {
                                    tv_sec: d.as_secs() as i64,
                                    tv_nsec: d.subsec_nanos() as _,
                                }
                            }
                        };
                        let times = rustix::fs::Timestamps {
                            last_access: conv(atime),
                            last_modification: conv(mtime),
                        };
                        rustix::fs::utimensat(
                            rustix::fs::CWD,
                            p,
                            &times,
                            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                        )
                        .map_err(|e| Errno::from_i32(e.raw_os_error()))?;
                    }
                }
                Node::Shared(..) => {
                    if let Some(sz) = size {
                        let mut st = self.state.lock().unwrap();
                        if let Some(Handle::Shared { buf, dirty, .. }) =
                            fh.and_then(|h| st.handles.get_mut(&h.0))
                        {
                            buf.resize(sz as usize, 0);
                            *dirty = true;
                        }
                    }
                }
                Node::Root => {}
            }
            Ok(())
        })();
        if let Err(e) = result {
            return reply.error(e);
        }
        if let Node::Shared(..) = node {
            let st = self.state.lock().unwrap();
            if let Some(Handle::Shared { buf, .. }) = fh.and_then(|h| st.handles.get(&h.0))
                && let Ok((mut a, _)) = self.attr(ino.0, &node)
            {
                a.size = buf.len() as u64;
                return reply.attr(&NO_TTL, &a);
            }
        }
        match self.attr(ino.0, &node) {
            Ok((a, ttl)) => reply.attr(&ttl, &a),
            Err(e) => reply.error(e),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let _gate = self.gate.read().unwrap();
        match self.state.lock().unwrap().node(ino) {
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
        let parent = match self.state.lock().unwrap().node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let path = match &parent {
            Node::Root if name.to_str().and_then(shared_kind).is_none() => self.real.join(name),
            Node::Path(p) => p.join(name),
            _ => return reply.error(Errno::EACCES),
        };
        if let Err(e) = rustix::fs::mkdir(&path, Mode::from_raw_mode(mode & !umask)) {
            return reply.error(Errno::from_i32(e.raw_os_error()));
        }
        self.entry(Node::Path(path), reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _gate = self.gate.read().unwrap();
        let parent = match self.state.lock().unwrap().node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.child(&parent, name) {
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
        let parent = match self.state.lock().unwrap().node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.child(&parent, name) {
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
        let parent = match self.state.lock().unwrap().node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.child(&parent, link_name) {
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
        let (src, dst) = {
            let st = self.state.lock().unwrap();
            match (st.node(parent), st.node(newparent)) {
                (Ok(a), Ok(b)) => (self.child(&a, name), self.child(&b, newname)),
                (Err(e), _) | (_, Err(e)) => return reply.error(e),
            }
        };
        let (src, dst) = match (src, dst) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => return reply.error(e),
        };
        match (src, dst) {
            (Node::Path(from), Node::Shared(n, k)) => {
                let content = match fs::read(&from) {
                    Ok(c) => c,
                    Err(e) => return reply.error(errno(e)),
                };
                if let Err(e) = self.commit(req.pid(), n, k, &content) {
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
                match self
                    .shared
                    .current(n)
                    .map(|c| c.unwrap_or_default())
                    .and_then(|c| fs::write(&to, c))
                {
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
                let flags = rustix::fs::RenameFlags::from_bits_retain(flags.bits());
                match rustix::fs::renameat_with(rustix::fs::CWD, &from, rustix::fs::CWD, &to, flags)
                {
                    Ok(()) => {
                        self.state.lock().unwrap().rekey(&from, &to);
                        reply.ok()
                    }
                    Err(e) => reply.error(Errno::from_i32(e.raw_os_error())),
                }
            }
            (Node::Shared(..), Node::Shared(..)) => reply.ok(),
            _ => reply.error(Errno::EPERM),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let _gate = self.gate.read().unwrap();
        let node = match self.state.lock().unwrap().node(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match node {
            Node::Shared(n, k) => {
                match self.open_shared(req.pid(), n, k, flags.0 & libc::O_TRUNC != 0) {
                    Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
                    Err(e) => reply.error(e),
                }
            }
            Node::Path(p) => {
                let raw = flags.0 & !(libc::O_CREAT | libc::O_EXCL | libc::O_NOCTTY);
                match Self::open_path(&p, raw, 0) {
                    Ok(f) => {
                        let fh = self.state.lock().unwrap().add_handle(Handle::File(f));
                        reply.opened(FileHandle(fh), FopenFlags::empty())
                    }
                    Err(e) => reply.error(e),
                }
            }
            Node::Root => reply.error(Errno::EISDIR),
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
            Some(Handle::Shared { buf, .. }) => {
                let start = (offset as usize).min(buf.len());
                let end = (start + size as usize).min(buf.len());
                reply.data(&buf[start..end])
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
            Some(Handle::Shared { buf, dirty, .. }) => {
                let off = offset as usize;
                if buf.len() < off + data.len() {
                    buf.resize(off + data.len(), 0);
                }
                buf[off..off + data.len()].copy_from_slice(data);
                *dirty = true;
                reply.written(data.len() as u32)
            }
            None => reply.error(Errno::EBADF),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        let _gate = self.gate.read().unwrap();
        reply.ok()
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
        let handle = self.state.lock().unwrap().handles.remove(&fh.0);
        if let Some(Handle::Shared {
            name,
            kind,
            buf,
            dirty: true,
            pid,
        }) = handle
            && let Err(e) = self.commit(pid, name, kind, &buf)
        {
            return reply.error(e);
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
        let st = self.state.lock().unwrap();
        let r = match st.handles.get(&fh.0) {
            Some(Handle::File(f)) if datasync => f.sync_data(),
            Some(Handle::File(f)) => f.sync_all(),
            _ => Ok(()),
        };
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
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
        let node = match self.state.lock().unwrap().node(ino) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let mut entries: Vec<(OsString, Node, FileType)> = Vec::new();
        match &node {
            Node::Root => {
                for (n, k) in crate::shared::SHARED_FILES {
                    if self.shared.exists(n) {
                        entries.push((n.into(), Node::Shared(n, k), FileType::RegularFile));
                    }
                }
                let mut seen: std::collections::HashSet<OsString> =
                    entries.iter().map(|e| e.0.clone()).collect();
                if let Ok(rd) = fs::read_dir(&self.real) {
                    for e in rd.flatten() {
                        if e.file_type().is_ok_and(|t| t.is_dir()) && seen.insert(e.file_name()) {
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
            Err(e) => reply.error(Errno::from_i32(e.raw_os_error())),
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
        let parent = match self.state.lock().unwrap().node(parent) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let node = match self.child(&parent, name) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match node {
            Node::Shared(n, k) => {
                if !self.shared.exists(n)
                    && let Err(e) = crate::shared::write_atomic(&self.shared.path(n), b"")
                {
                    return reply.error(errno(e));
                }
                let fh = match self.open_shared(req.pid(), n, k, true) {
                    Ok(fh) => fh,
                    Err(e) => return reply.error(e),
                };
                let ino = self.state.lock().unwrap().ino(Node::Shared(n, k));
                match self.attr(ino, &Node::Shared(n, k)) {
                    Ok((mut a, _)) => {
                        a.size = 0;
                        reply.created(
                            &NO_TTL,
                            &a,
                            GEN,
                            FileHandle(fh),
                            FopenFlags::FOPEN_DIRECT_IO,
                        )
                    }
                    Err(e) => reply.error(e),
                }
            }
            Node::Path(p) => match Self::open_path(&p, flags | libc::O_CREAT, mode & !umask) {
                Ok(f) => {
                    let mut st = self.state.lock().unwrap();
                    let ino = st.ino(Node::Path(p.clone()));
                    let fh = st.add_handle(Handle::File(f));
                    drop(st);
                    match fs::symlink_metadata(&p) {
                        Ok(m) => reply.created(
                            &TTL,
                            &attr_from_meta(ino, &m),
                            GEN,
                            FileHandle(fh),
                            FopenFlags::empty(),
                        ),
                        Err(e) => reply.error(errno(e)),
                    }
                }
                Err(e) => reply.error(e),
            },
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
                    Err(e) => reply.error(Errno::from_i32(e.raw_os_error())),
                }
            }
            Some(Handle::Shared { .. }) => reply.ok(),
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
mod tests {
    use super::*;

    #[test]
    fn rekey_exact_path_has_no_trailing_slash() {
        let mut st = State::default();
        let from = PathBuf::from("/s/state.pbtxt.tmp");
        let to = PathBuf::from("/s/state.pbtxt");
        let i = st.ino(Node::Path(from.clone()));
        let child = st.ino(Node::Path(PathBuf::from("/s/dir/x")));
        st.rekey(&from, &to);
        assert_eq!(st.by_ino[&i], Node::Path(to.clone()));
        assert_eq!(st.by_node[&Node::Path(to)], i);
        st.rekey(Path::new("/s/dir"), Path::new("/s/moved"));
        assert_eq!(st.by_ino[&child], Node::Path(PathBuf::from("/s/moved/x")));
    }

    #[test]
    fn retarget_points_inode_at_shared_node() {
        let mut st = State::default();
        let tmp = Node::Path(PathBuf::from("/s/settings.json.tmp"));
        let i = st.ino(tmp.clone());
        st.retarget(&tmp, Node::Shared("settings.json", Kind::Json));
        assert_eq!(st.by_ino[&i], Node::Shared("settings.json", Kind::Json));
        assert!(!st.by_node.contains_key(&tmp));
    }
}
