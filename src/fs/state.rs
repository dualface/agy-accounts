//! Inode table and open handles of one account's FUSE view.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};

use fuser::{Errno, INodeNo};

use crate::shared::{Kind, Owner};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Node {
    Root,
    Shared(&'static str, Kind),
    Path(PathBuf),
}

/// An open shared file: a private buffer, merged into the shared copy on
/// flush, fsync or release.
pub(crate) struct SharedHandle {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) buf: Vec<u8>,
    pub(crate) dirty: bool,
    pub(crate) append: bool,
    pub(crate) owner: Owner,
}

pub(crate) enum Handle {
    File(File),
    Shared(SharedHandle),
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) by_ino: HashMap<u64, Node>,
    pub(crate) by_node: HashMap<Node, u64>,
    pub(crate) next_ino: u64,
    pub(crate) handles: HashMap<u64, Handle>,
    pub(crate) next_fh: u64,
    /// Inode of each open plain file, so a file unlinked while open can
    /// still be stat'ed through its handle.
    pub(crate) file_ino: HashMap<u64, u64>,
}

fn moved(p: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = p.strip_prefix(from).ok()?;
    Some(if rest.as_os_str().is_empty() {
        to.to_path_buf()
    } else {
        to.join(rest)
    })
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

    pub(crate) fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        self.by_ino.get(&ino.0).cloned().ok_or(Errno::ENOENT)
    }

    pub(crate) fn add_handle(&mut self, h: Handle) -> u64 {
        self.next_fh += 1;
        self.handles.insert(self.next_fh, h);
        self.next_fh
    }

    pub(crate) fn add_file(&mut self, ino: u64, f: File) -> u64 {
        let fh = self.add_handle(Handle::File(f));
        self.file_ino.insert(fh, ino);
        fh
    }

    pub(crate) fn remove_handle(&mut self, fh: u64) -> Option<Handle> {
        self.file_ino.remove(&fh);
        self.handles.remove(&fh)
    }

    /// An open plain file behind `ino`, if any.
    pub(crate) fn open_file(&self, ino: u64) -> Option<&File> {
        self.file_ino
            .iter()
            .find(|(_, i)| **i == ino)
            .and_then(|(fh, _)| match self.handles.get(fh) {
                Some(Handle::File(f)) => Some(f),
                _ => None,
            })
    }

    /// After a rename the kernel keeps the source inode under the new name;
    /// point that inode at the destination node so cached dentries resolve.
    /// A replaced plain file loses its inode; several inodes may keep naming
    /// a shared file, since readers of the old one are still served.
    pub(crate) fn retarget(&mut self, from: &Node, to: Node) {
        if let Node::Path(p) = &to {
            self.detach(p);
        }
        if let Some(i) = self.by_node.remove(from) {
            self.by_ino.insert(i, to.clone());
            self.by_node.insert(to, i);
        }
    }

    /// Forget every inode at or below `path`; used when a rename replaces it.
    fn detach(&mut self, path: &Path) {
        let gone: Vec<u64> = self
            .by_ino
            .iter()
            .filter(|(_, n)| matches!(n, Node::Path(p) if p.starts_with(path)))
            .map(|(i, _)| *i)
            .collect();
        for i in gone {
            if let Some(n) = self.by_ino.remove(&i) {
                self.by_node.remove(&n);
            }
        }
    }

    fn move_tree(&mut self, from: &Path, to: &Path) {
        let moves: Vec<(u64, PathBuf)> = self
            .by_ino
            .iter()
            .filter_map(|(i, n)| match n {
                Node::Path(p) => moved(p, from, to).map(|q| (*i, q)),
                _ => None,
            })
            .collect();
        for (i, _) in &moves {
            if let Some(old) = self.by_ino.get(i) {
                let old = old.clone();
                self.by_node.remove(&old);
            }
        }
        for (i, p) in moves {
            self.by_ino.insert(i, Node::Path(p.clone()));
            self.by_node.insert(Node::Path(p), i);
        }
    }

    /// Mirror a successful `rename(from, to)` in the inode table. A plain
    /// rename replaces whatever was at `to`; an exchange swaps both trees.
    pub(crate) fn rekey(&mut self, from: &Path, to: &Path, exchange: bool) {
        if exchange {
            let parked = PathBuf::from("\0agy-accounts-exchange");
            self.move_tree(from, &parked);
            self.move_tree(to, from);
            self.move_tree(&parked, to);
        } else {
            self.detach(to);
            self.move_tree(from, to);
        }
    }
}
