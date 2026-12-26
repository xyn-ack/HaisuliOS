// SPDX-License-Identifier: MIT

//! `fs_test`: a test program for files.
//!
//! Exercises what the shell cannot reach of files, directories and file descriptors, for the tests
//! (`test/test_fs.py`).
//!
//! `fs_test CASE` runs one case. It prints a line for every check, `ok` or `FAIL`, and then
//! `CASE: passed` or `CASE: failed`; it exits with status 0 only if every check passed. The cases
//! say what programs may rely on, not who implements it. They are:
//!
//! - `modes`: the flags of `open`, and what a descriptor allows according to them.
//! - `offsets`: descriptors made by `dup` and `fork` share an offset, those of two `open`s do not.
//! - `buffers`: large and unaligned buffers, and bad ones, which fail with `EFAULT` and leave the
//!   offset alone.
//! - `limits`: the largest file, the longest path and the most descriptors.
//! - `release`: a process that ends, however it does, closes its files: a leak would run out.
//! - `list`: a directory read an entry at a time is the same as read at once.
//! - `programs`: `execve` runs a file that was just written, and refuses files that are not whole
//!   programs.
//! - `storage`: writes of every size, at the end and past it, and to files that grow in turns.
//! - `paths`: a path at the end of its page, and opens that fail, which leave nothing open.
//! - `killed`: processes that are killed in the middle of using files leave none open.
//! - `server`: the file system server refuses calls and messages that are not the kernel's.
//! - `append N`: `N` processes append to a file at the same time: no record is lost or torn.

#![no_std]
#![no_main]
// The only unsafe code passes bad pointers to the kernel (see `raw_call`).
#![deny(unsafe_code)]

use core::fmt;
use haisuli_rt::abi::errno::{
    EACCES, EBADF, EEXIST, EFAULT, EFBIG, EINVAL, EISDIR, EMFILE, ENAMETOOLONG, ENFILE, ENOENT,
    ENOEXEC, ENOTDIR, EPERM,
};
use haisuli_rt::abi::fcntl::{
    AT_FDCWD, DIRENT_HEADER, DT_DIR, DT_REG, OPEN_MAX, O_ACCMODE, O_APPEND, O_CREAT, O_DIRECTORY,
    O_EXCL, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, PATH_MAX,
};
use haisuli_rt::abi::mman::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use haisuli_rt::abi::signal::SIGKILL;
use haisuli_rt::abi::{nr, svc, vfs, Termination, KMSG_FILES_CLOSED};
use haisuli_rt::println;
use haisuli_rt::sys::{self, Errno, WaitStatus};

haisuli_rt::entry!(main);

/// A file that every ramdisk has.
const MOTD: &str = "/etc/motd";

/// The checks of a case, and whether one failed.
struct Checks {
    failed: bool,
}

impl Checks {
    /// Reports one check.
    fn check(&mut self, ok: bool, what: fmt::Arguments<'_>) {
        println!("  {} {}", if ok { "ok  " } else { "FAIL" }, what);
        self.failed |= !ok;
    }

    /// Checks that a call returned `expected`.
    fn same<T: PartialEq + fmt::Debug>(&mut self, what: &str, got: T, expected: T) {
        self.check(
            got == expected,
            format_args!("{}: {:?}, expected {:?}", what, got, expected),
        );
    }

    /// The value of a call that must succeed (otherwise that is a failed check, and there is
    /// nothing to go on with).
    fn need<T>(&mut self, what: &str, result: sys::Result<T>) -> Option<T> {
        if let Err(e) = &result {
            self.check(false, format_args!("{}: errno {}", what, e.0));
        }
        result.ok()
    }
}

fn main(info: haisuli_rt::StartInfo) -> i32 {
    let mut args = info.args().skip(1);
    let Some(case) = args.next() else {
        println!("usage: fs_test CASE [N] (see the source)");
        return 2;
    };
    let n = args.next().and_then(|s| s.parse::<usize>().ok());
    let mut c = Checks { failed: false };
    // A case ends early (`None`) only after a failed check.
    let _ = match (case, n) {
        ("modes", None) => modes(&mut c),
        ("offsets", None) => offsets(&mut c),
        ("buffers", None) => buffers(&mut c),
        ("limits", None) => limits(&mut c),
        ("release", None) => release(&mut c),
        ("list", None) => list(&mut c),
        ("programs", None) => programs(&mut c),
        ("server", None) => server(&mut c),
        ("storage", None) => storage(&mut c),
        ("paths", None) => paths(&mut c),
        ("killed", None) => killed(&mut c),
        ("append", Some(n)) if (1..=WRITERS_MAX).contains(&n) => append(&mut c, n),
        _ => {
            println!("fs_test: bad case or N: {}", case);
            return 2;
        }
    };
    println!("{}: {}", case, if c.failed { "failed" } else { "passed" });
    i32::from(c.failed)
}

/// Reads `fd` until `buf` is full or the file ends; returns how many bytes.
fn read_all(fd: u64, buf: &mut [u8]) -> sys::Result<usize> {
    let mut len = 0;
    while len < buf.len() {
        match sys::read(fd, &mut buf[len..])? {
            0 => break,
            n => len += n,
        }
    }
    Ok(len)
}

/// Writes all of `bytes` to `fd`.
fn write_all(fd: u64, mut bytes: &[u8]) -> sys::Result<()> {
    while !bytes.is_empty() {
        let n = sys::write(fd, bytes)?;
        bytes = &bytes[n..];
    }
    Ok(())
}

/// Creates file `path` with contents `text`.
fn create(path: &str, text: &[u8]) -> sys::Result<()> {
    let fd = sys::open(path, O_WRONLY | O_CREAT | O_TRUNC)?;
    let written = write_all(fd, text);
    sys::close(fd)?;
    written
}

/// Whether file `path` holds exactly `text` (which is short).
fn holds(path: &str, text: &[u8]) -> bool {
    let mut buf = [0u8; 256];
    let Ok(fd) = sys::open(path, O_RDONLY) else {
        return false;
    };
    let len = read_all(fd, &mut buf);
    let _ = sys::close(fd);
    len == Ok(text.len()) && buf[..text.len()] == *text
}

/// Runs `child` in a new process, which exits with its result, and waits for it.
fn in_child(child: impl FnOnce() -> i32) -> sys::Result<WaitStatus> {
    match sys::fork()? {
        0 => sys::exit(child()),
        pid => sys::waitpid(pid as i64, 0).map(|(_, status)| status),
    }
}

/// The wait status of a process that exited with status 0.
fn success() -> WaitStatus {
    WaitStatus(Termination::exit(0).wait_status())
}

// ---- modes --------------------------------------------------------------------------------------

/// `modes`: what `open`'s flags mean, and what they let a descriptor do.
fn modes(c: &mut Checks) -> Option<()> {
    const FILE: &str = "/fs_test.modes";
    const TEXT: &[u8] = b"some text";
    let mut byte = [0u8];

    c.same(
        "open a missing file",
        sys::open(FILE, O_RDONLY),
        Err(Errno(ENOENT)),
    );
    let created = sys::open(FILE, O_WRONLY | O_CREAT | O_EXCL);
    let fd = c.need("O_CREAT | O_EXCL creates it", created)?;
    c.same("write to it", sys::write(fd, TEXT), Ok(TEXT.len()));
    c.same(
        "read what is open for writing",
        sys::read(fd, &mut byte),
        Err(Errno(EBADF)),
    );
    c.same("close", sys::close(fd), Ok(()));
    c.same("close it again", sys::close(fd), Err(Errno(EBADF)));
    c.same(
        "O_CREAT | O_EXCL of a file that exists",
        sys::open(FILE, O_WRONLY | O_CREAT | O_EXCL),
        Err(Errno(EEXIST)),
    );

    let fd = c.need("open for reading", sys::open(FILE, O_RDONLY | O_CREAT))?;
    c.same(
        "write to what is open for reading",
        sys::write(fd, TEXT),
        Err(Errno(EBADF)),
    );
    sys::close(fd).ok()?;
    c.check(
        holds(FILE, TEXT),
        format_args!("O_CREAT leaves a file alone"),
    );

    let fd = c.need("open for both", sys::open(FILE, O_RDWR))?;
    c.same("write 4 bytes", sys::write(fd, b"SOME"), Ok(4));
    c.same("read on from there", sys::read(fd, &mut byte), Ok(1));
    c.same("the byte", byte[0], b' ');
    sys::close(fd).ok()?;
    c.check(
        holds(FILE, b"SOME text"),
        format_args!("a write replaces only what it covers"),
    );

    let fd = c.need("truncate", sys::open(FILE, O_WRONLY | O_TRUNC))?;
    sys::close(fd).ok()?;
    c.check(holds(FILE, b""), format_args!("O_TRUNC empties the file"));

    for (what, path, flags, errno) in [
        ("a directory for writing", "/etc", O_WRONLY, EISDIR),
        ("a directory with O_CREAT", "/etc", O_CREAT, EISDIR),
        ("a file with O_DIRECTORY", MOTD, O_DIRECTORY, ENOTDIR),
        ("no access mode", MOTD, O_ACCMODE, EINVAL),
        ("below a file", "/etc/motd/x", O_WRONLY | O_CREAT, ENOTDIR),
        ("below nothing", "/none/x", O_WRONLY | O_CREAT, ENOENT),
    ] {
        c.same(what, sys::open(path, flags), Err(Errno(errno)));
    }

    let dir = c.need("open a directory", sys::open("/etc", O_RDONLY))?;
    c.same("read it", sys::read(dir, &mut byte), Err(Errno(EISDIR)));
    sys::close(dir).ok()?;
    let file = c.need("open a file", sys::open(MOTD, O_RDONLY))?;
    let mut entries = [0u8; 256];
    c.same(
        "getdents64 of a file",
        sys::getdents(file, &mut entries),
        Err(Errno(ENOTDIR)),
    );
    sys::close(file).ok()
}

// ---- offsets ------------------------------------------------------------------------------------

/// `offsets`: an open file description has one offset, whoever refers to it.
fn offsets(c: &mut Checks) -> Option<()> {
    const FILE: &str = "/fs_test.offsets";
    c.need("create a file", create(FILE, b"abcdefghij"))?;
    let mut two = [0u8; 2];

    let fd = c.need("open", sys::open(FILE, O_RDWR))?;
    let copy = c.need("dup", sys::dup(fd))?;
    let other = c.need("open again", sys::open(FILE, O_RDWR))?;
    c.same("read 2", sys::read(fd, &mut two), Ok(2));
    c.same("read 2 of the dup", sys::read(copy, &mut two), Ok(2));
    c.check(&two == b"cd", format_args!("dup shares the offset"));
    c.same("read 2 of the other", sys::read(other, &mut two), Ok(2));
    c.check(&two == b"ab", format_args!("another open has its own"));

    let child = in_child(|| {
        let mut two = [0u8; 2];
        let good = sys::read(fd, &mut two) == Ok(2) && &two == b"ef";
        i32::from(!good)
    });
    c.same("a child reads on", child, Ok(success()));
    c.same("read 2 more", sys::read(fd, &mut two), Ok(2));
    c.check(&two == b"gh", format_args!("fork shares the offset"));

    c.same("close the first", sys::close(fd), Ok(()));
    c.same("the dup stays open", sys::write(copy, b"I"), Ok(1));
    c.check(
        holds(FILE, b"abcdefghIj"),
        format_args!("reads and writes share the offset"),
    );
    c.same("read the last byte", sys::read(copy, &mut two), Ok(1));
    c.same("read at the end", sys::read(copy, &mut two), Ok(0));

    // O_APPEND: at the end as it is at the time of the write.
    let end = c.need("open with O_APPEND", sys::open(FILE, O_WRONLY | O_APPEND))?;
    c.same("write at the end", sys::write(copy, b"k"), Ok(1));
    c.same("append", sys::write(end, b"l"), Ok(1));
    c.check(
        holds(FILE, b"abcdefghIjkl"),
        format_args!("O_APPEND finds the new end"),
    );

    // A file that shrinks below an offset.
    let cut = c.need("truncate", sys::open(FILE, O_WRONLY | O_TRUNC))?;
    c.same("read past the end", sys::read(copy, &mut two), Ok(0));
    for fd in [copy, other, end, cut] {
        c.same("close", sys::close(fd), Ok(()));
    }
    Some(())
}

// ---- buffers ------------------------------------------------------------------------------------

/// The byte at `i` of the files with large contents: no two pages hold the same.
fn pattern(i: usize) -> u8 {
    (i ^ (i >> 8) ^ (i >> 16)) as u8
}

/// Makes a system call by number, with pointers that Rust could not make.
#[expect(unsafe_code)]
fn raw_call(n: u64, args: [u64; 3]) -> i64 {
    // SAFETY: Only used with calls that read or write a buffer, at addresses where nothing is
    // mapped, which the kernel must refuse, or in a mapping that no Rust object lives in.
    unsafe { sys::syscall(n, args[0], args[1], args[2], 0, 0, 0) }
}

/// `buffers`: buffers of any size, at any address.
fn buffers(c: &mut Checks) -> Option<()> {
    const FILE: &str = "/fs_test.buffers";
    /// Many pages, and not a whole number of them.
    const LEN: usize = 70_001;
    /// An address below user space, where nothing is ever mapped.
    const NOWHERE: u64 = 0x1000;
    let mut data = [0u8; LEN + 1];
    for (i, b) in data[1..].iter_mut().enumerate() {
        *b = pattern(i);
    }
    let fd = c.need("open", sys::open(FILE, O_RDWR | O_CREAT))?;
    c.same("write 70001 bytes", sys::write(fd, &data[1..]), Ok(LEN));
    let again = c.need("open again", sys::open(FILE, O_RDWR))?;
    data.fill(0);
    c.same("read them", read_all(again, &mut data[..LEN]), Ok(LEN));
    c.check(
        data[..LEN]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(i)),
        format_args!("they are the same"),
    );
    sys::close(again).ok()?;

    // In pieces that cross pages of the file.
    let again = c.need("open again", sys::open(FILE, O_RDWR))?;
    let mut piece = [0u8; 999];
    let (mut at, mut good) = (0, true);
    loop {
        let n = c.need("read a piece", sys::read(again, &mut piece))?;
        good &= piece[..n]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(at + i));
        at += n;
        if n == 0 {
            break;
        }
    }
    c.check(
        good && at == LEN,
        format_args!("the same in pieces of 999 bytes"),
    );
    sys::close(again).ok()?;

    let fault = -EFAULT;
    let again = c.need("open again", sys::open(FILE, O_RDWR))?;
    c.same(
        "read to nowhere",
        raw_call(nr::READ, [again, NOWHERE, 8]),
        fault,
    );
    c.same(
        "write from nowhere",
        raw_call(nr::WRITE, [again, NOWHERE, 8]),
        fault,
    );
    c.same(
        "a path that is nowhere",
        raw_call(nr::OPENAT, [AT_FDCWD, NOWHERE, O_RDONLY]),
        fault,
    );
    let mut first = [0xFFu8; 4];
    c.same("read", sys::read(again, &mut first), Ok(4));
    c.check(
        (0..4).all(|i| first[i] == pattern(i)),
        format_args!("the offset and the file stayed as they were"),
    );
    c.same("read 0 bytes", sys::read(again, &mut []), Ok(0));
    c.same("write 0 bytes", sys::write(again, &[]), Ok(0));
    sys::close(again).ok()?;
    sys::close(fd).ok()
}

// ---- limits -------------------------------------------------------------------------------------

/// `limits`: what is too much fails, and what fits still works.
fn limits(c: &mut Checks) -> Option<()> {
    const FILE: &str = "/fs_test.limits";
    /// No file may be larger, or this never ends.
    const FAR: usize = 64 << 20;
    /// Not a divisor of a page, so that the last write is short.
    const PIECE: usize = 3000;
    let mut piece = [0u8; PIECE];
    let fd = c.need("open", sys::open(FILE, O_WRONLY | O_CREAT))?;
    let mut size = 0;
    let end = loop {
        for (i, b) in piece.iter_mut().enumerate() {
            *b = pattern(size + i);
        }
        match sys::write(fd, &piece) {
            Ok(n) if size < FAR => size += n,
            end => break end,
        }
    };
    c.same("write until the file is full", end, Err(Errno(EFBIG)));
    c.check(
        !size.is_multiple_of(PIECE),
        format_args!("the last write was short ({} bytes)", size),
    );
    sys::close(fd).ok()?;
    let fd = c.need("open again", sys::open(FILE, O_RDONLY))?;
    let (mut at, mut good) = (0, true);
    loop {
        let n = c.need("read", sys::read(fd, &mut piece))?;
        good &= piece[..n]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(at + i));
        at += n;
        if n == 0 {
            break;
        }
    }
    c.check(good && at == size, format_args!("all of it is there"));
    sys::close(fd).ok()?;

    // The longest path (without its leading slash), and one more byte.
    let mut long = [b'x'; PATH_MAX + 2];
    long[0] = b'/';
    let path = |len: usize| core::str::from_utf8(&long[..len]).unwrap_or("");
    c.need("the longest path", create(path(PATH_MAX + 1), b"long"))?;
    c.check(
        holds(path(PATH_MAX + 1), b"long"),
        format_args!("a file with the longest path"),
    );
    c.same(
        "a longer path",
        sys::open(path(PATH_MAX + 2), O_WRONLY | O_CREAT),
        Err(Errno(ENAMETOOLONG)),
    );

    // Descriptors: 0 to 2 are the terminal.
    let mut open = 3;
    let end = loop {
        match sys::open(MOTD, O_RDONLY) {
            Ok(fd) if fd == open => open += 1,
            end => break end,
        }
    };
    c.same("open too many", end, Err(Errno(EMFILE)));
    c.same("descriptors", open, OPEN_MAX);
    c.same("dup too many", sys::dup(3), Err(Errno(EMFILE)));
    // Failures must not use anything up.
    let tries = (0..200).filter(|_| sys::open(MOTD, O_RDONLY) == Err(Errno(EMFILE)));
    c.same("and 200 times more", tries.count(), 200);
    c.same("close 7", sys::close(7), Ok(()));
    c.same("open takes its place", sys::open(MOTD, O_RDONLY), Ok(7));
    Some(())
}

// ---- release ------------------------------------------------------------------------------------

/// `release`: the files of a process that ends are closed.
fn release(c: &mut Checks) -> Option<()> {
    /// Rounds, each with [`FILES`] files that nobody closes: far more than can be open at once.
    const ROUNDS: usize = 60;
    const FILES: usize = 10;
    let open_all = || (0..FILES).all(|_| sys::open(MOTD, O_RDONLY).is_ok());
    type End = fn() -> i32;
    let ends: [(&str, End, WaitStatus); 3] = [
        ("exit", || 0, success()),
        (
            "are killed",
            || {
                let _ = sys::kill(sys::getpid() as i64, SIGKILL);
                1
            },
            WaitStatus(Termination::Signalled(SIGKILL).wait_status()),
        ),
        (
            "run another program",
            || {
                sys::execve("/bin/true", &["true"], &[]);
                1
            },
            success(),
        ),
    ];
    for (what, end, expected) in ends {
        let good = (0..ROUNDS)
            .filter(|_| in_child(|| if open_all() { end() } else { 2 }) == Ok(expected))
            .count();
        c.check(
            good == ROUNDS,
            format_args!(
                "{} of {} processes that {} could open {} files",
                good, ROUNDS, what, FILES
            ),
        );
    }
    // One description with several descriptors, in several processes: free only after the last.
    let fd = c.need("open", sys::open(MOTD, O_RDONLY))?;
    let good = (0..ROUNDS)
        .filter(|_| in_child(|| i32::from(sys::dup(fd).is_err())) == Ok(success()))
        .count();
    c.same("children that dup a file", good, ROUNDS);
    let mut byte = [0u8];
    c.same("which stays open here", sys::read(fd, &mut byte), Ok(1));
    sys::close(fd).ok()
}

// ---- list ---------------------------------------------------------------------------------------

/// The names in a directory, sorted by when they were read.
struct Names {
    text: [u8; 1024],
    len: usize,
    count: usize,
}

impl Names {
    /// Reads all of directory `path`, with `buf` for `getdents64`.
    fn read(c: &mut Checks, path: &str, buf: &mut [u8]) -> Option<Names> {
        let mut names = Names {
            text: [0; 1024],
            len: 0,
            count: 0,
        };
        let fd = c.need("open a directory", sys::open(path, O_RDONLY | O_DIRECTORY))?;
        loop {
            let used = c.need("getdents64", sys::getdents(fd, buf))?;
            if used == 0 {
                break;
            }
            let mut records = &buf[..used];
            while let Some(&[low, high]) = records.get(16..18) {
                let len = u16::from_ne_bytes([low, high]) as usize;
                let Some((record, rest)) = records.split_at_checked(len) else {
                    c.check(false, format_args!("a record of {} bytes", len));
                    return None;
                };
                let name = record[DIRENT_HEADER..].split(|&b| b == 0).next()?;
                names.push(record[DIRENT_HEADER - 1], name);
                records = rest;
            }
        }
        sys::close(fd).ok()?;
        Some(names)
    }

    /// Adds an entry: its type, its name and a NUL.
    fn push(&mut self, kind: u8, name: &[u8]) {
        let end = self.len + name.len() + 2;
        if let Some(to) = self.text.get_mut(self.len..end) {
            to[0] = kind;
            to[1..=name.len()].copy_from_slice(name);
            self.len = end;
        }
        self.count += 1;
    }

    /// How many entries there are with this type and name.
    fn count(&self, kind: u8, name: &str) -> usize {
        self.text[..self.len]
            .split(|&b| b == 0)
            .filter(|e| e.first() == Some(&kind) && e[1..] == *name.as_bytes())
            .count()
    }
}

/// `list`: reading directories.
fn list(c: &mut Checks) -> Option<()> {
    c.need("create a file", create("/etc/fs_test.list", b""))?;
    let mut large = [0u8; 4096];
    // Enough for one entry of `/`, but not for two.
    let mut small = [0u8; 48];
    for dir in ["/", "/etc", "/bin"] {
        let whole = Names::read(c, dir, &mut large)?;
        let pieces = Names::read(c, dir, &mut small)?;
        c.check(
            whole.count > 0 && whole.count == pieces.count && whole.text == pieces.text,
            format_args!(
                "{}: {} entries at once, {} in pieces",
                dir, whole.count, pieces.count
            ),
        );
    }
    let etc = Names::read(c, "/etc", &mut large)?;
    c.same("the new file", etc.count(DT_REG, "fs_test.list"), 1);
    c.same("motd", etc.count(DT_REG, "motd"), 1);
    let root = Names::read(c, "/", &mut large)?;
    c.same("etc, a directory", root.count(DT_DIR, "etc"), 1);

    let fd = c.need("open /etc", sys::open("/etc", O_RDONLY))?;
    c.same(
        "a buffer too small for an entry",
        sys::getdents(fd, &mut small[..DIRENT_HEADER]),
        Err(Errno(EINVAL)),
    );
    let used = sys::getdents(fd, &mut large).unwrap_or(0);
    let mut all = 0;
    let mut records = &large[..used];
    while let Some(&[low, high]) = records.get(16..18) {
        records = records.get(u16::from_ne_bytes([low, high]) as usize..)?;
        all += 1;
    }
    c.same("which skips nothing", all, etc.count);
    sys::close(fd).ok()
}

// ---- programs ------------------------------------------------------------------------------------

/// `programs`: what `execve` makes of the contents of files.
fn programs(c: &mut Checks) -> Option<()> {
    const PROGRAM: &str = "/bin/echo";
    const COPY: &str = "/fs_test.program";
    /// Larger than the program, and no larger than a file can be.
    const MAX: usize = 128 * 1024;
    /// What the child exits with if `execve` fails: this and the errno.
    const FAILED: i32 = 64;
    let mut file = [0u8; MAX];
    let fd = c.need("open a program", sys::open(PROGRAM, O_RDONLY))?;
    let size = c.need("read it", read_all(fd, &mut file))?;
    sys::close(fd).ok()?;
    let run = |path: &str| {
        in_child(|| FAILED + sys::execve(path, &["echo", "  ran"], &[]).0 as i32)
            .map(|status| status.0 >> 8)
    };

    c.need("write a copy", create(COPY, &file[..size]))?;
    c.same("the copy", run(COPY), Ok(0));
    c.same("from a relative path", run(&COPY[1..]), Ok(0));
    c.same("through ..", run("/etc/../fs_test.program"), Ok(0));
    for (what, len) in [
        ("an empty file", 0),
        ("a header only", 64),
        ("half a program", size / 2),
    ] {
        c.need("write", create(COPY, &file[..len]))?;
        c.same(what, run(COPY), Ok(FAILED + ENOEXEC as i32));
    }
    // As large as a file can be, and it still starts like a program.
    c.need("write", create(COPY, &file))?;
    c.same("a file of 128 KiB", run(COPY), Ok(FAILED + ENOEXEC as i32));
    file.fill(b'x');
    c.need("write", create(COPY, &file[..5000]))?;
    c.same("a text", run(COPY), Ok(FAILED + ENOEXEC as i32));
    for (what, path, errno) in [
        ("a directory", "/bin", EACCES),
        ("a missing file", "/bin/none", ENOENT),
        ("no path", "", ENOENT),
    ] {
        c.same(what, run(path), Ok(FAILED + errno as i32));
    }
    c.same("the program itself", run(PROGRAM), Ok(0));
    Some(())
}

// ---- storage ------------------------------------------------------------------------------------

/// `storage`: files keep what is written to them, however it is, and give their memory back.
fn storage(c: &mut Checks) -> Option<()> {
    const FILE: &str = "/fs_test.storage";
    const OTHER: &str = "/fs_test.other";
    /// The largest file.
    const MAX: usize = 128 * 1024;
    let mut mine = [0u8; MAX];
    let mut its = [0u8; MAX];

    // Writes of every kind of size: in the message, a bit more, and many pages; all of it is there.
    let fd = c.need("create", sys::open(FILE, O_RDWR | O_CREAT | O_EXCL))?;
    let mut size = 0;
    for len in [1, 63, 64, 65, 4096, 9999, 70_001] {
        for (i, b) in mine[1..=len].iter_mut().enumerate() {
            *b = pattern(size + i);
        }
        c.same("write", sys::write(fd, &mine[1..=len]), Ok(len));
        size += len;
    }
    let again = c.need("open it again", sys::open(FILE, O_RDONLY))?;
    c.same("read it", read_all(again, &mut its), Ok(size));
    c.check(
        its[..size]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(i)),
        format_args!("its {} bytes are the same", size),
    );
    sys::close(again).ok()?;

    // Emptied under an open file, which then writes at its old offset: zeros before.
    let cut = c.need("truncate", sys::open(FILE, O_WRONLY | O_TRUNC))?;
    c.same("read past the end", sys::read(fd, &mut its), Ok(0));
    c.same("write there", sys::write(fd, &[7]), Ok(1));
    let again = c.need("open it again", sys::open(FILE, O_RDONLY))?;
    its.fill(1);
    c.same("read it", read_all(again, &mut its), Ok(size + 1));
    c.check(
        its[..size].iter().all(|&b| b == 0) && its[size] == 7,
        format_args!("zeros, and then the byte"),
    );
    for fd in [fd, cut, again] {
        sys::close(fd).ok()?;
    }

    // The largest file.
    let flags = O_WRONLY | O_TRUNC | O_APPEND;
    let fd = c.need("truncate", sys::open(FILE, flags))?;
    c.same("write 5", sys::write(fd, &mine[..5]), Ok(5));
    c.same("write too much", sys::write(fd, &mine), Ok(MAX - 5));
    c.same("write more", sys::write(fd, &mine[..1]), Err(Errno(EFBIG)));
    sys::close(fd).ok()?;

    // Emptying a file gives its memory back: more often than there is room for.
    let times = 100;
    let rewritten = (0..times).take_while(|_| {
        let Ok(fd) = sys::open(FILE, O_WRONLY | O_TRUNC) else {
            return false;
        };
        sys::write(fd, &mine) == Ok(MAX) && sys::close(fd) == Ok(())
    });
    c.same("write it all again", rewritten.count(), times);

    // Two files that grow in turns, each through two descriptors that append.
    const TURNS: usize = 20;
    const PIECE: usize = 3000;
    let flags = O_RDWR | O_CREAT | O_TRUNC | O_APPEND;
    let mut open = |path| c.need("open to append", sys::open(path, flags));
    let files = [[open(FILE)?, open(FILE)?], [open(OTHER)?, open(OTHER)?]];
    for turn in 0..TURNS {
        for (i, fds) in files.iter().enumerate() {
            let written = sys::write(fds[turn % 2], &[(2 * turn + i) as u8; PIECE]);
            if written != Ok(PIECE) {
                c.same("append", written, Ok(PIECE));
            }
        }
    }
    for (i, path) in [FILE, OTHER].into_iter().enumerate() {
        let fd = c.need("open it again", sys::open(path, O_RDONLY))?;
        let len = read_all(fd, &mut its);
        c.same("read it", len, Ok(TURNS * PIECE));
        let mut turns = its[..TURNS * PIECE].chunks(PIECE).enumerate();
        c.check(
            turns.all(|(turn, piece)| piece.iter().all(|&b| b as usize == 2 * turn + i)),
            format_args!("{} has every piece, in order", path),
        );
        sys::close(fd).ok()?;
    }
    for fd in files.into_iter().flatten() {
        sys::close(fd).ok()?;
    }
    Some(())
}

// ---- killed -------------------------------------------------------------------------------------

/// How many more files can be open in the system at once.
///
/// Opens files until there is no descriptor left, and has a child, which starts with the same ones,
/// close them and go on: they stay open here meanwhile.
fn room() -> sys::Result<usize> {
    let mut open = [0u64; OPEN_MAX as usize];
    let mut count = 0;
    let end = loop {
        match sys::open(MOTD, O_RDONLY) {
            Ok(fd) => {
                open[count] = fd;
                count += 1;
            }
            Err(e) => break e,
        }
    };
    let more = match end {
        Errno(EMFILE) => {
            let status = in_child(|| {
                for &fd in &open[..count] {
                    let _ = sys::close(fd);
                }
                room().map_or(255, |n| n as i32)
            })?;
            // An exit status is in the second byte.
            Ok(status.0 as usize >> 8)
        }
        Errno(ENFILE) => Ok(0),
        e => Err(e),
    };
    for &fd in &open[..count] {
        sys::close(fd)?;
    }
    more.map(|n| n + count)
}

/// `paths`: paths wherever they lie in memory, and opens that fail, which leave nothing open.
fn paths(c: &mut Checks) -> Option<()> {
    const PAGE: u64 = 4096;
    const FILE: &str = "/fs_test.paths";
    const PATH: &[u8] = b"/etc/motd\0";
    let before = c.need("open all there is", room())?;

    // A path that ends with its page: nothing is mapped after a mapping.
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS);
    let page = c.need("map a page", sys::mmap(0, PAGE, prot, flags))?;
    c.need("create", create(FILE, PATH))?;
    for cut in 0..=1 {
        // Whole, and then without its NUL: then it goes on where nothing is.
        let len = (PATH.len() - cut) as u64;
        let at = page + PAGE - len;
        let fd = c.need("open", sys::open(FILE, O_RDONLY))?;
        c.same("copy it", raw_call(nr::READ, [fd, at, len]), len as i64);
        sys::close(fd).ok()?;
        let opened = raw_call(nr::OPENAT, [AT_FDCWD, at, O_RDONLY]);
        if cut == 0 {
            c.check(opened >= 0, format_args!("open what it says: {}", opened));
            sys::close(opened as u64).ok()?;
        } else {
            c.same("open it without its end", opened, -EFAULT);
        }
    }

    let name = c"x".as_ptr().addr() as u64;
    let below = raw_call(nr::OPENAT, [0, name, O_RDONLY]);
    c.same("open a file in the terminal", below, -ENOTDIR);
    let failed = (0..2 * vfs::MAX_OPEN)
        .filter(|_| sys::open("/no/such/file", O_RDONLY) == Err(Errno(ENOENT)))
        .count();
    c.same("opens that fail", failed, 2 * vfs::MAX_OPEN);
    c.same("files that can be open now", room(), Ok(before));
    Some(())
}

/// `killed`: processes that are killed while they use files, at any moment, leave none open.
fn killed(c: &mut Checks) -> Option<()> {
    const FILE: &str = "/fs_test.killed";
    const ROUNDS: u64 = 200;
    /// How much longer each process lives than the one before, in nanoseconds; and how often it
    /// starts again from the shortest.
    const STEP: u64 = 37_000;
    const STEPS: u64 = 50;
    let before = c.need("open all there is", room())?;
    c.check(before > 40, format_args!("{} files can be open", before));
    let mut good = 0;
    for round in 0..ROUNDS {
        let pid = c.need("fork", sys::fork())?;
        if pid == 0 {
            let mut buf = [0u8; 20_000];
            loop {
                let Ok(fd) = sys::open(FILE, O_RDWR | O_CREAT | O_TRUNC) else {
                    sys::exit(1);
                };
                let _ = sys::write(fd, &buf);
                let _ = sys::read(fd, &mut buf);
                let _ = sys::close(fd);
            }
        }
        let end = sys::monotonic_ns().ok()? + round % STEPS * STEP;
        while sys::monotonic_ns().ok()? < end {
            sys::sched_yield();
        }
        sys::kill(pid as i64, SIGKILL).ok()?;
        let status = sys::waitpid(pid as i64, 0).ok()?.1;
        good += u64::from(status == WaitStatus(Termination::Signalled(SIGKILL).wait_status()));
    }
    c.same("processes killed", good, ROUNDS);
    c.same("files that can be open now", room(), Ok(before));
    Some(())
}

// ---- server -------------------------------------------------------------------------------------

/// `server`: only the kernel may ask the file system server for anything.
fn server(c: &mut Checks) -> Option<()> {
    let task = c.need("find the server", sys::svc_lookup(svc::VFS))?;
    let fd = c.need("open", sys::open(MOTD, O_RDONLY))?;
    let mut buf = *MOTD.as_bytes().first_chunk::<8>()?;
    let mut refused = 0;
    let ops = [
        vfs::OP_OPEN,
        vfs::OP_READ,
        vfs::OP_WRITE,
        vfs::OP_GETDENTS,
        99,
    ];
    for op in ops {
        for handle in 0..vfs::MAX_OPEN as u64 {
            let word = vfs::Request::new(op, handle).word();
            let call = sys::ipc_call(task, word, &mut buf);
            refused += usize::from(call == Err(Errno(EPERM)));
        }
    }
    c.same("calls refused", refused, ops.len() * vfs::MAX_OPEN);
    // Nor does a message that looks like the kernel's close anything.
    let sent = sys::ipc_send(task, KMSG_FILES_CLOSED, u64::MAX);
    c.same("tell it that all files are closed", sent, Ok(()));
    c.same("read on", sys::read(fd, &mut [0u8]), Ok(1));
    sys::close(fd).ok()?;

    // The boot modules, which the server reads, are not for everybody.
    let module = sys::module_read(0, 0, &mut buf);
    c.same("read a boot module", module, Err(Errno(EPERM)));
    let module = sys::module_info(0).map(|(size, _)| size);
    c.same("ask about one", module, Err(Errno(EPERM)));
    let register = sys::svc_register(svc::VFS);
    c.same("take the server's place", register, Err(Errno(EPERM)));
    Some(())
}

// ---- append -------------------------------------------------------------------------------------

/// The most processes for `append`.
const WRITERS_MAX: usize = 8;

/// `append N`: writes with `O_APPEND` are whole, and one after another.
fn append(c: &mut Checks, writers: usize) -> Option<()> {
    const FILE: &str = "/fs_test.append";
    const RECORDS: usize = 100;
    /// Bytes per record: more than fit in a message.
    const LEN: usize = 128;
    c.need("create a file", create(FILE, b""))?;
    let mut pids = [None; WRITERS_MAX];
    for (w, pid) in pids[..writers].iter_mut().enumerate() {
        match c.need("fork", sys::fork())? {
            0 => sys::exit(append_records(FILE, w as u8, RECORDS, LEN)),
            child => *pid = Some(child),
        }
    }
    for pid in pids.into_iter().flatten() {
        let status = sys::waitpid(pid as i64, 0).map(|(_, status)| status);
        c.same("a writer", status, Ok(success()));
    }
    let fd = c.need("open", sys::open(FILE, O_RDONLY))?;
    let mut next = [0u8; WRITERS_MAX];
    let mut record = [0u8; LEN];
    let mut torn = 0;
    while c.need("read", read_all(fd, &mut record))? == LEN {
        let (w, i) = (record[0] as usize, record[1]);
        // Each writer's records, in the order in which it wrote them.
        let good = w < writers && i == next[w] && record[2..].iter().all(|&b| b == i);
        if good {
            next[w] += 1;
        } else {
            torn += 1;
        }
    }
    c.same("torn records", torn, 0);
    c.check(
        next[..writers].iter().all(|&n| n as usize == RECORDS),
        format_args!("records of each writer: {:?}", &next[..writers]),
    );
    sys::close(fd).ok()
}

/// What each process of `append` does: writes `records` records of `len` bytes, each with one
/// `write`. Returns its exit status.
fn append_records(file: &str, writer: u8, records: usize, len: usize) -> i32 {
    let mut record = [0u8; 128];
    let Ok(fd) = sys::open(file, O_WRONLY | O_APPEND) else {
        return 1;
    };
    for i in 0..records {
        record.fill(i as u8);
        record[0] = writer;
        if sys::write(fd, &record[..len]) != Ok(len) {
            return 1;
        }
    }
    0
}
