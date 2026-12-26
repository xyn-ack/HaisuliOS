// SPDX-License-Identifier: MIT

//! The RAM file system.
//!
//! A table of nodes, files and directories named by their full normalised paths, whose contents
//! live in pages of a pool. A path is also a directory when some node lies below it, as in a tar
//! archive, so a directory needs no node of its own until it is opened. A file can be created in
//! any directory; there is no way to remove one yet.
//!
//! The pool is memory that the server touches when it starts ([`RamFs::init`]): then no write to a
//! file needs memory from the machine later, and a full file system is an error (`ENOSPC`), not
//! the end of the server.

use crate::path::Path;
use crate::{Entry, FileSystem, Kind, Node};
use haisuli_rt::abi::errno::{EFBIG, ENOSPC};

/// Most nodes (files and directories, including the root) the file system holds.
const MAX_NODES: usize = 64;
/// Most pages of one file.
const FILE_PAGES: usize = 32;
const PAGE: usize = 4096;
/// Pages for the contents of files: enough for every node to be a file of the largest size.
const POOL_PAGES: usize = MAX_NODES * FILE_PAGES;

/// What a page of a file that has no memory reads as.
static ZEROS: [u8; PAGE] = [0; PAGE];

/// A file or directory.
#[derive(Clone, Copy)]
struct Inode {
    used: bool,
    kind: Kind,
    path: Path,
    /// Bytes in the file.
    size: usize,
    /// The pages of the pool that hold the file, each plus 1; 0 for none yet (reads as zeros).
    ///
    /// In a page that is there, the bytes past the end of the file are 0.
    pages: [u16; FILE_PAGES],
}

impl Inode {
    /// All zeros, like the rest of [`RamFs::EMPTY`]: so that is no part of the program's file.
    const FREE: Inode = Inode {
        used: false,
        kind: Kind::File,
        path: Path::ROOT,
        size: 0,
        pages: [0; FILE_PAGES],
    };
}

/// The memory for the contents of files.
struct Pool {
    bytes: [[u8; PAGE]; POOL_PAGES],
    used: [bool; POOL_PAGES],
}

impl Pool {
    /// A zeroed page, if one is free: page `wanted`, if that is.
    fn take(&mut self, wanted: usize) -> Option<usize> {
        let page = match self.used.get(wanted) {
            Some(false) => wanted,
            _ => self.used.iter().position(|&used| !used)?,
        };
        self.used[page] = true;
        self.bytes[page].fill(0);
        Some(page)
    }
}

/// The file system.
pub(crate) struct RamFs {
    nodes: [Inode; MAX_NODES],
    pool: Pool,
}

impl RamFs {
    pub(crate) const EMPTY: RamFs = RamFs {
        nodes: [Inode::FREE; MAX_NODES],
        pool: Pool {
            bytes: [[0; PAGE]; POOL_PAGES],
            used: [false; POOL_PAGES],
        },
    };

    /// Makes the root directory, and takes the memory of the pool (see the module documentation).
    pub(crate) fn init(&mut self) {
        for page in &mut self.pool.bytes {
            // Zero already, which the compiler must not know: writing is the point.
            core::hint::black_box(&mut *page).fill(0);
        }
        let _ = self.add(&Path::ROOT, Kind::Dir);
    }

    /// The node with path `path`, if it has one.
    fn find(&self, path: &Path) -> Option<Node> {
        self.nodes
            .iter()
            .position(|n| n.used && n.path.as_bytes() == path.as_bytes())
    }

    /// Makes a new node.
    fn add(&mut self, path: &Path, kind: Kind) -> Result<Node, i64> {
        let free = self.nodes.iter().position(|n| !n.used);
        let i = free.ok_or(-ENOSPC)?;
        self.nodes[i] = Inode {
            used: true,
            kind,
            path: *path,
            ..Inode::FREE
        };
        Ok(i)
    }

    /// The page of the pool that holds page `page` of `node`, if it has memory.
    fn page_of(&self, node: Node, page: usize) -> Option<usize> {
        let page = *self.nodes[node].pages.get(page)?;
        (page as usize).checked_sub(1)
    }

    /// The same, giving it memory if it has none: right after the page before, if possible, so
    /// that a file can be read and written in large pieces.
    fn make_page(&mut self, node: Node, page: usize) -> Result<usize, i64> {
        if let Some(there) = self.page_of(node, page) {
            return Ok(there);
        }
        let before = page.checked_sub(1).and_then(|p| self.page_of(node, p));
        let new = self.pool.take(before.map_or(0, |p| p + 1)).ok_or(-ENOSPC)?;
        self.nodes[node].pages[page] = new as u16 + 1;
        Ok(new)
    }

    /// Where the bytes from `offset` on are in the pool, as far as they lie in one piece there,
    /// but at most `len`: page `first` of the pool holds `offset`.
    fn piece(&self, node: Node, offset: usize, len: usize, first: usize) -> (usize, usize) {
        let mut end = PAGE - offset % PAGE;
        let mut next = 1;
        while end < len && self.page_of(node, offset / PAGE + next) == Some(first + next) {
            end += PAGE;
            next += 1;
        }
        (first * PAGE + offset % PAGE, end.min(len))
    }

    /// Whether directory `dir` has an entry `name` because of a node before `pos` (so that it lists
    /// each entry once).
    fn listed_before(&self, dir: &Path, name: &[u8], pos: usize) -> bool {
        self.nodes[..pos]
            .iter()
            .filter(|n| n.used)
            .any(|n| n.path.child_of(dir).is_some_and(|(c, _)| c == name))
    }
}

impl FileSystem for RamFs {
    fn kind(&self, path: &Path) -> Option<Kind> {
        if path.is_root() {
            return Some(Kind::Dir);
        }
        if let Some(i) = self.find(path) {
            return Some(self.nodes[i].kind);
        }
        self.nodes
            .iter()
            .any(|n| n.used && n.path.child_of(path).is_some())
            .then_some(Kind::Dir)
    }

    fn open(&mut self, path: &Path, kind: Kind) -> Result<Node, i64> {
        match self.find(path) {
            Some(node) => Ok(node),
            None => self.add(path, kind),
        }
    }

    fn directory(&self, node: Node) -> Option<&Path> {
        let n = &self.nodes[node];
        (n.kind == Kind::Dir).then_some(&n.path)
    }

    fn size(&self, node: Node) -> usize {
        self.nodes[node].size
    }

    fn truncate(&mut self, node: Node) {
        let n = &mut self.nodes[node];
        for page in n.pages.iter_mut().filter(|p| **p != 0) {
            self.pool.used[*page as usize - 1] = false;
            *page = 0;
        }
        n.size = 0;
    }

    fn read(&self, node: Node, offset: usize) -> &[u8] {
        let left = self.size(node).saturating_sub(offset);
        if left == 0 {
            return &[];
        }
        match self.page_of(node, offset / PAGE) {
            None => &ZEROS[..(PAGE - offset % PAGE).min(left)],
            Some(first) => {
                let (start, len) = self.piece(node, offset, left, first);
                &self.pool.bytes.as_flattened()[start..start + len]
            }
        }
    }

    fn write(
        &mut self,
        node: Node,
        offset: usize,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Result<usize, i64>,
    ) -> Result<usize, i64> {
        let len = len.min((FILE_PAGES * PAGE).saturating_sub(offset));
        if len == 0 {
            return Err(-EFBIG);
        }
        let first = self.make_page(node, offset / PAGE)?;
        for page in offset / PAGE + 1..(offset + len).div_ceil(PAGE) {
            if self.make_page(node, page).is_err() {
                break; // What there is; the next write fails.
            }
        }
        let (start, len) = self.piece(node, offset, len, first);
        let space = &mut self.pool.bytes.as_flattened_mut()[start..start + len];
        let result = fill(space);
        let done = result.unwrap_or(0).min(len);
        let size = &mut self.nodes[node].size;
        if done > 0 {
            *size = (*size).max(offset + done);
        }
        // What it left behind past the end must not show if the file grows.
        let past = size.saturating_sub(offset).max(done);
        if let Some(rest) = space.get_mut(past..) {
            rest.fill(0);
        }
        result.map(|_| done)
    }

    fn entry(&self, dir: Node, from: usize) -> Option<Entry<'_>> {
        let dir = &self.nodes[dir].path;
        (from..MAX_NODES).find_map(|pos| {
            let n = &self.nodes[pos];
            let (name, deeper) = n.used.then(|| n.path.child_of(dir))??;
            if self.listed_before(dir, name, pos) {
                return None;
            }
            Some(Entry {
                name,
                kind: if deeper { Kind::Dir } else { n.kind },
                next: pos + 1,
            })
        })
    }
}
