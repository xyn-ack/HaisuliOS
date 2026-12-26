// SPDX-License-Identifier: MIT

//! The HaisuliOS virtual file system server.
//!
//! Serves files and directories in user space: it finds paths, and keeps the open files with their
//! offsets and access modes. What is stored where is the business of a file system behind the
//! [`FileSystem`] trait: so far there is one, in RAM ([`ramfs`]), which the server fills from the
//! boot ramdisk ([`ramdisk`]) when it starts.
//!
//! Its client is the kernel, which keeps the file descriptors and forwards the system calls for
//! files as calls that the threads make (see [`haisuli_rt::abi::vfs`]): it names an open file by a
//! *handle*, and says when nothing refers to it any more. The call's buffer is exactly the
//! program's, and the server copies straight between it and the pages of the file; a path or a
//! write that is short comes with the message.
//!
//! The server is a boot module, because it cannot be loaded from itself. It is no POSIX process
//! (the process server does not list it), so no signal reaches it: like the memory server, it is
//! there for good, and the kernel panics if it ends, for the files are gone with it. The only
//! server it needs is the memory server, for its own memory: the process server calls this one, so
//! this one must never call the process server.

#![no_std]
#![no_main]
// The only unsafe code hands out the server's state, once (see `table`).
#![deny(unsafe_code)]

use core::fmt::Write;
use haisuli_rt::abi::errno::{
    EBADF, EEXIST, EFAULT, EINVAL, EISDIR, ENAMETOOLONG, ENOENT, ENOSYS, ENOTDIR, EPERM,
};
use haisuli_rt::abi::fcntl::{
    DIRENT_HEADER, DT_DIR, DT_REG, O_ACCMODE, O_APPEND, O_CREAT, O_DIRECTORY, O_EXCL, O_RDONLY,
    O_RDWR, O_TRUNC, O_WRONLY, PATH_MAX,
};
use haisuli_rt::abi::message::FORWARDED;
use haisuli_rt::abi::vfs::{Request, MAX_OPEN, NO_HANDLE, OP_GETDENTS, OP_OPEN, OP_READ, OP_WRITE};
use haisuli_rt::abi::{svc, KMSG_FILES_CLOSED, PID_KERNEL};
use haisuli_rt::io::{BufWriter, Sink};
use haisuli_rt::sys::{self, Message};
use path::Path;
use ramfs::RamFs;

mod path;
mod ramdisk;
mod ramfs;

haisuli_rt::entry!(main);

/// Bytes of directory entries that one call returns at most.
const LISTING: usize = 2048;

/// What a path names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
}

/// A file or directory, as its file system numbers it.
pub(crate) type Node = usize;

/// An entry of a directory.
pub(crate) struct Entry<'a> {
    pub(crate) name: &'a [u8],
    pub(crate) kind: Kind,
    /// Where to look for the next one.
    pub(crate) next: usize,
}

/// What stores files. Errors are negative errno values.
pub(crate) trait FileSystem {
    /// What `path` names, if anything.
    fn kind(&self, path: &Path) -> Option<Kind>;
    /// The node of `path`, which is of kind `kind`; it is made if there is none.
    fn open(&mut self, path: &Path, kind: Kind) -> Result<Node, i64>;
    /// The path of `node`, if it is a directory.
    fn directory(&self, node: Node) -> Option<&Path>;
    /// Bytes in the file `node`.
    fn size(&self, node: Node) -> usize;
    /// Empties the file `node`.
    fn truncate(&mut self, node: Node);
    /// The bytes of the file `node` from `offset` on: as many as are at hand, none only at its end.
    fn read(&self, node: Node, offset: usize) -> &[u8];
    /// Writes up to `len` bytes to the file `node` at `offset`: gives `fill` the space for them, or
    /// for the first ones, to put them there and return how many. Returns that number.
    ///
    /// Bytes between the end of the file and `offset` become zeros. `-EFBIG` or `-ENOSPC` if there
    /// is no space at all.
    fn write(
        &mut self,
        node: Node,
        offset: usize,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Result<usize, i64>,
    ) -> Result<usize, i64>;
    /// The first entry of the directory `dir` at or after position `from`.
    fn entry(&self, dir: Node, from: usize) -> Option<Entry<'_>>;
}

/// An open file: a node, an offset and an access mode (a POSIX *open file description*).
#[derive(Clone, Copy)]
struct Open {
    /// Whether the handle is open.
    used: bool,
    node: Node,
    /// The next byte to read or write; for a directory, the position of the next entry.
    offset: usize,
    read: bool,
    write: bool,
    append: bool,
}

impl Open {
    const FREE: Open = Open {
        used: false,
        node: 0,
        offset: 0,
        read: false,
        write: false,
        append: false,
    };
}

/// The server's state.
pub(crate) struct Server {
    fs: RamFs,
    /// The open files, by handle.
    open: [Open; MAX_OPEN],
}

#[expect(unsafe_code)]
mod table {
    //! The server's state, in `.bss`: too big for the stack.
    use super::Server;
    use core::sync::atomic::{AtomicBool, Ordering};

    static TAKEN: AtomicBool = AtomicBool::new(false);
    static mut SERVER: Server = Server::NEW;

    /// The server state.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub(crate) fn take() -> &'static mut Server {
        assert!(!TAKEN.swap(true, Ordering::Relaxed), "table taken twice");
        // SAFETY: `TAKEN` makes this the only reference to `SERVER` there ever is, and the server
        // is single-threaded.
        unsafe { &mut *core::ptr::addr_of_mut!(SERVER) }
    }
}

impl Server {
    const NEW: Server = Server {
        fs: RamFs::EMPTY,
        open: [Open::FREE; MAX_OPEN],
    };

    /// Handles a request; returns the reply's status.
    fn serve(&mut self, m: &Message) -> i64 {
        if m.flags & FORWARDED == 0 {
            return -EPERM; // Handles are the kernel's.
        }
        let request = Request::parse(m.a);
        let result = match request.op {
            OP_OPEN => self.open(m, &request).map(|()| 0),
            OP_READ => self.file(request.handle).and_then(|i| self.read(m, i)),
            OP_WRITE => self.file(request.handle).and_then(|i| self.write(m, i)),
            OP_GETDENTS => self.file(request.handle).and_then(|i| self.getdents(m, i)),
            _ => Err(-ENOSYS),
        };
        result.map_or_else(|e| e, |n| n as i64)
    }

    /// Closes the open files among `handles` (a bit each).
    fn close(&mut self, handles: u64) {
        for (i, open) in self.open.iter_mut().enumerate() {
            if handles & 1 << i != 0 {
                *open = Open::FREE;
            }
        }
    }

    /// The open file that `handle` names.
    fn file(&self, handle: u64) -> Result<usize, i64> {
        self.open
            .get(handle as usize)
            .filter(|open| open.used)
            .map(|_| handle as usize)
            .ok_or(-EBADF)
    }

    /// `OP_OPEN`: opens the path in the call buffer with `O_*` flags, under the request's handle.
    ///
    /// A relative path starts at the request's directory (`-ENOTDIR` if it is none), or at the
    /// root for [`NO_HANDLE`].
    ///
    /// As in POSIX: `O_CREAT` creates a missing file in an existing directory, `O_EXCL` fails if it
    /// exists, `O_TRUNC` empties it, `O_APPEND` makes every write go to its end and `O_DIRECTORY`
    /// insists on a directory. A directory can only be opened for reading (with `getdents64`).
    fn open(&mut self, m: &Message, request: &Request) -> Result<(), i64> {
        let flags = request.flags;
        let (read, write) = match flags & O_ACCMODE {
            O_RDONLY => (true, false),
            O_WRONLY => (false, true),
            O_RDWR => (true, true),
            _ => return Err(-EINVAL),
        };
        let mut buf = [0u8; 2 * PATH_MAX];
        let raw = buf.get_mut(..m.b as usize).ok_or(-ENAMETOOLONG)?;
        copy_in(m, 0, raw)?;
        if raw.contains(&0) {
            return Err(-EINVAL);
        }
        let base = match request.dir {
            NO_HANDLE => &Path::ROOT,
            _ if raw.starts_with(b"/") => &Path::ROOT,
            dir => {
                let node = self.open[self.file(dir)?].node;
                self.fs.directory(node).ok_or(-ENOTDIR)?
            }
        };
        let path = Path::parse(base, raw)?;
        let handle = request.handle as usize;
        if handle >= MAX_OPEN {
            return Err(-EBADF);
        }
        let node = match self.fs.kind(&path) {
            Some(Kind::Dir) => {
                if write || flags & O_CREAT != 0 {
                    return Err(-EISDIR);
                }
                self.fs.open(&path, Kind::Dir)?
            }
            Some(Kind::File) => {
                if flags & O_DIRECTORY != 0 {
                    return Err(-ENOTDIR);
                }
                if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
                    return Err(-EEXIST);
                }
                let node = self.fs.open(&path, Kind::File)?;
                if write && flags & O_TRUNC != 0 {
                    self.fs.truncate(node);
                }
                node
            }
            None if flags & O_CREAT == 0 => return Err(-ENOENT),
            None => match self.fs.kind(&path.parent()) {
                Some(Kind::Dir) => self.fs.open(&path, Kind::File)?,
                Some(Kind::File) => return Err(-ENOTDIR),
                None => return Err(-ENOENT),
            },
        };
        self.open[handle] = Open {
            used: true,
            node,
            offset: 0,
            read,
            write,
            append: flags & O_APPEND != 0,
        };
        Ok(())
    }

    /// `OP_READ`: fills the call buffer from open file `i`; returns how many bytes.
    fn read(&mut self, m: &Message, i: usize) -> Result<usize, i64> {
        let open = &mut self.open[i];
        if !open.read {
            return Err(-EBADF);
        }
        if self.fs.directory(open.node).is_some() {
            return Err(-EISDIR);
        }
        let len = m.b as usize;
        let mut done = 0;
        while done < len {
            let bytes = self.fs.read(open.node, open.offset);
            let bytes = &bytes[..bytes.len().min(len - done)];
            if bytes.is_empty() {
                break;
            }
            match sys::ipc_write(m.sender, done, bytes) {
                Ok(n) if n > 0 => {
                    done += n;
                    open.offset += n;
                }
                _ if done > 0 => break,
                _ => return Err(-EFAULT),
            }
        }
        Ok(done)
    }

    /// `OP_WRITE`: writes the call buffer to open file `i`; returns how many bytes.
    ///
    /// A full file system or file ends the write early, and fails it if nothing could be written.
    fn write(&mut self, m: &Message, i: usize) -> Result<usize, i64> {
        let open = &mut self.open[i];
        if !open.write {
            return Err(-EBADF);
        }
        if open.append {
            open.offset = self.fs.size(open.node);
        }
        let len = m.b as usize;
        let mut done = 0;
        while done < len {
            let written = self
                .fs
                .write(open.node, open.offset, len - done, &mut |space| {
                    copy_in(m, done, space).map(|()| space.len())
                });
            match written {
                Ok(n) if n > 0 => {
                    done += n;
                    open.offset += n;
                }
                _ if done > 0 => break,
                Ok(_) => return Err(-EFAULT),
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    /// `OP_GETDENTS`: fills the call buffer with entries of directory `i`, as Linux
    /// `struct linux_dirent64` records; returns the bytes used (0 at the end).
    fn getdents(&mut self, m: &Message, i: usize) -> Result<usize, i64> {
        let open = &mut self.open[i];
        if self.fs.directory(open.node).is_none() {
            return Err(-ENOTDIR);
        }
        let mut buf = [0u8; LISTING];
        let room = LISTING.min(m.b as usize);
        let mut used = 0;
        let mut offset = open.offset;
        while let Some(entry) = self.fs.entry(open.node, offset) {
            let len = (DIRENT_HEADER + entry.name.len() + 1).next_multiple_of(8);
            if used + len > room {
                if used == 0 {
                    return Err(-EINVAL); // Not even one entry fits.
                }
                break;
            }
            let record = &mut buf[used..used + len];
            let next = (entry.next as u64).to_ne_bytes();
            record[0..8].copy_from_slice(&next); // d_ino: not 0, and its own.
            record[8..16].copy_from_slice(&next); // d_off
            record[16..18].copy_from_slice(&(len as u16).to_ne_bytes()); // d_reclen
            record[DIRENT_HEADER - 1] = match entry.kind {
                Kind::Dir => DT_DIR,
                Kind::File => DT_REG,
            };
            record[DIRENT_HEADER..DIRENT_HEADER + entry.name.len()].copy_from_slice(entry.name);
            used += len;
            offset = entry.next;
        }
        if used > 0 && sys::ipc_write(m.sender, 0, &buf[..used]) != Ok(used) {
            return Err(-EFAULT);
        }
        open.offset = offset;
        Ok(used)
    }
}

/// Copies the call buffer of `m` from `offset` on into `to`, all of which it must fill: from the
/// message, if it is short enough to have come with it.
fn copy_in(m: &Message, offset: usize, to: &mut [u8]) -> Result<(), i64> {
    let bytes = m.bytes();
    if let Some(bytes) = bytes.get(..m.b as usize) {
        to.copy_from_slice(bytes.get(offset..offset + to.len()).ok_or(-EFAULT)?);
        return Ok(());
    }
    match sys::ipc_read(m.sender, offset, to) {
        Ok(n) if n == to.len() => Ok(()),
        _ => Err(-EFAULT),
    }
}

/// Writes a line to the kernel debug log.
fn log(args: core::fmt::Arguments<'_>) {
    let mut w = BufWriter::new(Sink::DebugLog);
    let _ = w.write_fmt(args);
    let _ = w.write_str("\n");
    w.flush();
}

fn main(_: haisuli_rt::StartInfo) -> i32 {
    let server = table::take();
    server.fs.init();
    let files = ramdisk::unpack(&mut server.fs);
    log(format_args!(
        "[vfs] serving {} files from the ramdisk",
        files
    ));
    // Whoever waits for the service finds the files there.
    if let Err(e) = sys::svc_register(svc::VFS) {
        log(format_args!("[vfs] svc_register failed: errno {}", e.0));
        return 1;
    }
    let mut reply = None;
    loop {
        reply = match sys::ipc_next(reply.take()) {
            Ok(m) if m.sender == PID_KERNEL => {
                if m.a == KMSG_FILES_CLOSED {
                    server.close(m.b);
                }
                None
            }
            Ok(m) => Some((m.sender, server.serve(&m))),
            Err(e) => {
                log(format_args!("[vfs] ipc_recv failed: errno {}", e.0));
                return 1;
            }
        };
    }
}
