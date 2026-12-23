// SPDX-License-Identifier: MIT

//! The HaisuliOS memory server.
//!
//! Manages memory in user space: the kernel keeps the mechanisms (page tables, and the record of
//! every frame that keeps memory isolated), and this server makes every decision.
//!
//! - The machine's memory: the kernel starts this server first, as its *memory manager*, and
//!   hands it every free frame of RAM. The frame allocator is the server's own ([`frames`]):
//!   which frame backs which page, and when a frame is free again, is decided here.
//! - Address spaces: every task but this one runs in an address space that the server built,
//!   and the server decides its layout ([`space::layout`]): where the program's image, its
//!   heap, its stack and its mappings go. The kernel maps frames into it on the server's behalf
//!   (`vm_map`), and gives it back once no task uses it any more (`KMSG_SPACE_FREE`), for the
//!   server to take apart.
//! - Programs: the server loads every program ([`program`]), from the file system for the
//!   process server (`execve`, and the system servers it starts) and, at boot, from the boot
//!   modules: init and the process server. It copies a process's memory for `fork`.
//! - The memory calls: the kernel forwards `mmap`, `munmap`, `mprotect` and `brk` to the server,
//!   and the mapping of a device's registers when a driver is granted one.
//! - Page faults: the kernel forwards them too, and the server gives the page memory, or the
//!   process dies of `SIGSEGV`.
//!
//! The server is no POSIX process (the process server does not list it): it serves processes.
//! It never calls another server (the process server calls it), and it makes no memory calls
//! itself: its own memory, which the kernel mapped when it started it, never faults.

#![no_std]
#![no_main]
// The only unsafe code hands out the server's state, once (see `table`).
#![deny(unsafe_code)]

use core::fmt::{self, Write};
use frames::{Frames, PAGE};
use haisuli_rt::abi::errno::EPERM;
use haisuli_rt::abi::errno::{EACCES, EFAULT, EINVAL, EISDIR, ENODEV, ENOMEM, ENOSYS};
use haisuli_rt::abi::exec::{self, ARG_MAX};
use haisuli_rt::abi::fcntl::O_RDONLY;
use haisuli_rt::abi::mm::*;
use haisuli_rt::abi::mman::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE, VM_DEVICE,
    VM_EXEC, VM_FLAGS, VM_SPARES, VM_USER, VM_WRITE, VM_ZERO,
};
use haisuli_rt::abi::{ipc_args, svc, ProgramImage, IMAGE_LEN, PROC_NAME_LEN};
use haisuli_rt::abi::{KMSG_SPACE_FREE, PID_KERNEL};
use haisuli_rt::io::{BufWriter, Sink};
use haisuli_rt::sys::{self, Message};
use program::{Args, Elf, ARGS_SPACE};
use space::{layout, Area, Kind, Space};

mod frames;
mod program;
mod space;

haisuli_rt::entry!(main);

/// The most address spaces the server keeps track of: every task's, and the ones being built or
/// taken apart.
const MAX_SPACES: usize = 40;
/// The largest program: the file system's largest file.
const FILE_MAX: usize = 128 * 1024;
/// Pages handled in one go (mapping, unmapping, copying).
const BATCH: usize = 64;
/// Every protection bit that `mmap` and `mprotect` know.
const PROT_ALL: u64 = PROT_READ | PROT_WRITE | PROT_EXEC;
/// Pages that a page fault gives memory to at once: the aligned window of them around the page
/// that faulted, within its area (*fault-around*). Memory is mostly touched in order, so the
/// neighbours are likely next; each fault costs a round trip through the kernel and the server.
const FAULT_AROUND: u64 = 8;

/// Writes a line to the kernel debug log.
fn log(args: fmt::Arguments<'_>) {
    let mut w = BufWriter::new(Sink::DebugLog);
    let _ = w.write_fmt(args);
    let _ = w.write_str("\n");
    w.flush();
}

/// A NUL-padded name as text.
fn name_str(name: &[u8]) -> &str {
    let n = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    core::str::from_utf8(&name[..n]).unwrap_or("?")
}

/// The pages of a mapping that [`sys::vm_walk`] reports, as `mmap` protection bits.
fn prot_of(mapping: u64) -> u64 {
    let mut prot = 0;
    if mapping & VM_USER != 0 {
        prot |= PROT_READ;
    }
    if mapping & VM_WRITE != 0 {
        prot |= PROT_WRITE;
    }
    if mapping & VM_EXEC != 0 {
        prot |= PROT_EXEC;
    }
    prot
}

#[expect(unsafe_code)]
mod table {
    //! The server's state, in `.bss`: too big for the stack.
    use super::{Buffers, Server};
    use core::sync::atomic::{AtomicBool, Ordering};

    static TAKEN: AtomicBool = AtomicBool::new(false);
    static mut SERVER: Server = Server::NEW;
    static mut BUFFERS: Buffers = Buffers::NEW;

    /// The server state and its buffers.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub(crate) fn take() -> (&'static mut Server, &'static mut Buffers) {
        assert!(!TAKEN.swap(true, Ordering::Relaxed), "table taken twice");
        // SAFETY: `TAKEN` makes these the only references to `SERVER` and `BUFFERS` there ever
        // are, and the server is single-threaded.
        unsafe {
            (
                &mut *core::ptr::addr_of_mut!(SERVER),
                &mut *core::ptr::addr_of_mut!(BUFFERS),
            )
        }
    }
}

/// Buffers for loading programs.
pub(crate) struct Buffers {
    /// The program's file (or boot module).
    file: [u8; FILE_MAX],
    /// The argument block.
    block: [u8; ARG_MAX],
    /// The top of the initial stack.
    stack: [u8; ARGS_SPACE as usize],
    /// One page being built.
    page: [u8; PAGE as usize],
}

impl Buffers {
    const NEW: Buffers = Buffers {
        file: [0; FILE_MAX],
        block: [0; ARG_MAX],
        stack: [0; ARGS_SPACE as usize],
        page: [0; PAGE as usize],
    };
}

/// The state of the memory server.
pub(crate) struct Server {
    /// The machine's memory.
    frames: Frames,
    /// The address spaces it built.
    spaces: [Space; MAX_SPACES],
    /// Free frames that the kernel may take for page tables (see `sys::vm_map`).
    spares: [u64; VM_SPARES],
    /// The process server's task, once known (0 until then).
    proc_task: u64,
}

impl Server {
    const NEW: Server = Server {
        frames: Frames::NEW,
        spaces: [Space::FREE; MAX_SPACES],
        spares: [0; VM_SPARES],
        proc_task: 0,
    };

    // ---- Address spaces and frames -------------------------------------------------------------

    /// The record of address space `root`.
    fn space(&self, root: u64) -> Option<usize> {
        (root != 0)
            .then(|| self.spaces.iter().position(|s| s.root == root))
            .flatten()
    }

    /// Makes a new, empty address space; returns its record.
    fn new_space(&mut self, privileged: bool) -> Result<usize, i64> {
        let i = self
            .spaces
            .iter()
            .position(|s| s.root == 0)
            .ok_or(-ENOMEM)?;
        let root = self.frames.take(true).ok_or(-ENOMEM)?;
        if let Err(e) = sys::vm_space_new(root) {
            self.frames.give(root);
            return Err(-e.0);
        }
        self.spaces[i] = Space::new(root, privileged);
        Ok(i)
    }

    /// Takes address space `root` apart (its task is gone, or it never had one), and takes its
    /// frames back.
    fn destroy(&mut self, root: u64) {
        let mut freed = [0u64; BATCH * 2];
        loop {
            match sys::vm_space_destroy(root, &mut freed) {
                Ok(n) => {
                    for &f in &freed[..n] {
                        self.frames.give(f);
                    }
                    if freed[..n].contains(&root) || n == 0 {
                        break;
                    }
                }
                Err(e) => {
                    log(format_args!(
                        "[mm] cannot take address space {:#x} apart: errno {}",
                        root, e.0
                    ));
                    break;
                }
            }
        }
        if let Some(i) = self.space(root) {
            self.spaces[i] = Space::FREE;
        }
    }

    /// Fills the spare frames that the kernel may take for page tables.
    fn refill_spares(&mut self) {
        for slot in self.spares.iter_mut().filter(|f| **f == 0) {
            match self.frames.take(true) {
                Some(f) => *slot = f,
                None => break,
            }
        }
    }

    /// Maps `frames` at the pages from `addr` on in `root` with `prot` (and `VM_ZERO`); on
    /// failure, how many it mapped.
    fn map_frames(&mut self, root: u64, addr: u64, frames: &[u64], prot: u64) -> Result<(), usize> {
        let mut done = 0;
        while done < frames.len() {
            self.refill_spares();
            let at = addr + done as u64 * PAGE;
            match sys::vm_map(root, at, &frames[done..], prot, &mut self.spares) {
                Ok(n) if n > 0 => done += n,
                _ => return Err(done),
            }
        }
        Ok(())
    }

    /// Maps a fresh frame holding `content` at page `addr` of space `i`, with `prot`.
    fn map_page(&mut self, i: usize, addr: u64, content: &[u8], prot: u64) -> Result<(), i64> {
        let (root, privileged) = (self.spaces[i].root, self.spaces[i].privileged);
        let frame = self.frames.take(privileged).ok_or(-ENOMEM)?;
        if sys::frame_write(frame, 0, content).is_err()
            || self.map_frames(root, addr, &[frame], prot).is_err()
        {
            self.frames.give(frame);
            return Err(-ENOMEM);
        }
        Ok(())
    }

    /// Unmaps the pages of `[start, end)` in address space `root` that have memory, and takes
    /// their frames back.
    fn unmap_pages(&mut self, root: u64, start: u64, end: u64) {
        let mut at = start;
        while at < end {
            let mut found = [[0u64; 2]; BATCH];
            let n = sys::vm_walk(root, at, end, &mut found).unwrap_or(0);
            if n == 0 {
                break;
            }
            let mut runs = [(0u64, 0usize); BATCH];
            let r = runs_of(&found[..n], &mut runs);
            for &(first, pages) in &runs[..r] {
                let mut freed = [0u64; BATCH];
                let got = sys::vm_unmap(root, first, &mut freed[..pages]).unwrap_or(0);
                for &f in &freed[..got] {
                    self.frames.give(f);
                }
            }
            at = found[n - 1][0] + PAGE;
        }
    }

    /// Removes `[start, end)` from space `i`: its areas, and the memory of its pages.
    fn unmap(&mut self, i: usize, start: u64, end: u64) -> Result<(), i64> {
        self.spaces[i].remove(start, end)?;
        let root = self.spaces[i].root;
        self.unmap_pages(root, start, end);
        Ok(())
    }

    // ---- Programs --------------------------------------------------------------------------

    /// Builds the address space of the program in ELF file `file`, run with `args`; returns its
    /// image (for `task_spawn` or `task_exec`).
    fn build(
        &mut self,
        file: &[u8],
        args: &Args<'_>,
        privileged: bool,
        bufs_page: &mut [u8; PAGE as usize],
        bufs_stack: &mut [u8; ARGS_SPACE as usize],
    ) -> Result<ProgramImage, i64> {
        let elf = Elf::parse(file)?;
        let sp = program::initial_stack(args, bufs_stack)?;
        let i = self.new_space(privileged)?;
        let root = self.spaces[i].root;
        let built = (|| {
            // The image: the pages with bytes from the file get them now; the rest (the bss)
            // gets zeros when it is first touched.
            for s in elf.segments() {
                let (start, end) = s.pages();
                self.spaces[i].insert(Area {
                    start,
                    end,
                    prot: s.prot,
                    kind: Kind::Image,
                })?;
                let data_end = s.vaddr + s.filesz;
                let mut page = start;
                while page < end {
                    let lo = page.max(s.vaddr);
                    let hi = (page + PAGE).min(data_end);
                    if lo < hi {
                        bufs_page.fill(0);
                        let from = (s.offset + (lo - s.vaddr)) as usize;
                        let len = (hi - lo) as usize;
                        bufs_page[(lo - page) as usize..(lo - page) as usize + len]
                            .copy_from_slice(&file[from..from + len]);
                        self.map_page(i, page, &bufs_page[..], s.prot)?;
                    }
                    page += PAGE;
                }
            }
            // The heap starts empty, right above the image.
            let brk = elf.end();
            self.spaces[i].brk_start = brk;
            self.spaces[i].brk = brk;
            // The stack: the arguments at its top; the rest gets memory as it grows.
            let rw = PROT_READ | PROT_WRITE;
            self.spaces[i].insert(Area {
                start: layout::STACK_BOTTOM,
                end: layout::STACK_TOP,
                prot: rw,
                kind: Kind::Stack,
            })?;
            let args_base = layout::STACK_TOP - ARGS_SPACE;
            for k in 0..ARGS_SPACE / PAGE {
                let page = args_base + k * PAGE;
                let at = (k * PAGE) as usize;
                if page + PAGE > (sp & !(PAGE - 1)) {
                    self.map_page(i, page, &bufs_stack[at..at + PAGE as usize], rw)?;
                }
            }
            Ok::<(), i64>(())
        })();
        if let Err(e) = built {
            self.destroy(root);
            return Err(e);
        }
        let mut name = [0u8; PROC_NAME_LEN];
        let n = args.name().len().min(PROC_NAME_LEN - 1);
        name[..n].copy_from_slice(&args.name()[..n]);
        Ok(ProgramImage {
            space: root,
            entry: elf.entry,
            sp,
            name,
        })
    }

    /// Starts the boot modules that are programs, but the first (the server itself): init and
    /// the process server, privileged, as the kernel used to.
    fn start_boot_modules(&mut self, bufs: &mut Buffers) {
        let mut seen_self = false;
        let mut index = 0;
        while let Ok((size, name)) = sys::module_info(index) {
            let this = index;
            index += 1;
            let mut magic = [0u8; 4];
            if sys::module_read(this, 0, &mut magic).is_err() || !program::is_elf(&magic) {
                continue; // The ramdisk: the kernel's file system has it.
            }
            if !seen_self {
                seen_self = true;
                continue;
            }
            let name = name_str(&name);
            let size = size as usize;
            if size > FILE_MAX || sys::module_read(this, 0, &mut bufs.file[..size]).is_err() {
                log(format_args!(
                    "[mm] cannot start boot module \"{}\": too large",
                    name
                ));
                continue;
            }
            let started = exec::build(name, &[name], &[], &mut bufs.block)
                .and_then(|len| Args::parse(&bufs.block[..len]))
                .and_then(|args| {
                    self.build(
                        &bufs.file[..size],
                        &args,
                        true,
                        &mut bufs.page,
                        &mut bufs.stack,
                    )
                })
                .and_then(|image| {
                    sys::task_spawn(&image, exec::PRIVILEGED).map_err(|e| {
                        self.destroy(image.space);
                        -e.0
                    })
                });
            match started {
                Ok(tid) => log(format_args!(
                    "[mm] started task {} ({}): {} KiB image",
                    tid,
                    name,
                    size.div_ceil(1024)
                )),
                Err(e) => log(format_args!(
                    "[mm] cannot start boot module \"{}\": errno {}",
                    name, -e
                )),
            }
        }
    }

    /// Reads the program at `path` into `buf`; returns its size.
    fn read_program(path: &[u8], buf: &mut [u8; FILE_MAX]) -> Result<usize, i64> {
        let path = core::str::from_utf8(path).map_err(|_| -EINVAL)?;
        let fd = sys::open(path, O_RDONLY).map_err(|e| -e.0)?;
        let mut len = 0;
        let read = loop {
            match sys::read(fd, &mut buf[len..]) {
                Ok(0) => break Ok(len),
                Ok(n) => len += n,
                // `execve` of a directory is `EACCES`.
                Err(e) if e.0 == EISDIR => break Err(-EACCES),
                Err(e) => break Err(-e.0),
            }
            if len == buf.len() {
                break Err(-haisuli_rt::abi::errno::ENOEXEC);
            }
        };
        let _ = sys::close(fd);
        read
    }

    // ---- Requests ------------------------------------------------------------------------------

    /// Handles one message: a request, or the kernel's report of a free address space.
    fn serve(&mut self, bufs: &mut Buffers, m: Message) {
        if m.sender == PID_KERNEL {
            if m.a == KMSG_SPACE_FREE {
                self.destroy(m.b);
            }
            return;
        }
        let client = m.sender;
        let status = match m.a {
            OP_FAULT | OP_MMAP | OP_MUNMAP | OP_MPROTECT | OP_BRK | OP_MAP_DEVICE => {
                self.forwarded(client, m.a)
            }
            OP_LOAD | OP_FORK | OP_DROP if !self.is_process_server(m.task) => -EPERM,
            OP_LOAD => self.load(bufs, client, m.b),
            OP_FORK => self.fork(client),
            OP_DROP => match read_word(client, 0) {
                Ok(root) if self.space(root).is_some() => {
                    self.destroy(root);
                    0
                }
                Ok(_) => -EINVAL,
                Err(e) => e,
            },
            _ => -ENOSYS,
        };
        let _ = sys::ipc_reply(client, status);
    }

    /// Whether `task` is the process server, which alone asks for programs and copies.
    fn is_process_server(&mut self, task: u64) -> bool {
        if self.proc_task == 0 {
            self.proc_task = sys::svc_lookup(svc::PROC).unwrap_or(0);
        }
        task != 0 && task == self.proc_task
    }

    /// A call that the kernel made on a thread's behalf: a memory system call, a device's
    /// registers, a page fault.
    fn forwarded(&mut self, client: u64, op: u64) -> i64 {
        let Ok(args) = sys::ipc_args(client) else {
            return -EINVAL;
        };
        if args[0] & ipc_args::FORWARDED == 0 {
            return -EPERM; // Only the kernel makes these calls.
        }
        let Some(i) = self.space(args[1]) else {
            return -EFAULT; // Not an address space the server built.
        };
        let a = [args[2], args[3], args[4], args[5], args[6], args[7]];
        match op {
            OP_FAULT => self.fault(i, a[0], a[1]),
            OP_MMAP => self.mmap(i, a[0], a[1], a[2], a[3]),
            OP_MUNMAP => self.munmap(i, a[0], a[1]),
            OP_MPROTECT => self.mprotect(i, a[0], a[1], a[2]),
            OP_BRK => self.brk(i, a[0]) as i64,
            _ => self.map_device(i, a[0], a[2]),
        }
    }

    /// `OP_LOAD`: builds the address space of the program that the argument block in the call
    /// buffer names.
    fn load(&mut self, bufs: &mut Buffers, client: u64, len: u64) -> i64 {
        let len = len as usize;
        if len < LOAD_BLOCK || len - LOAD_BLOCK > ARG_MAX {
            return -EINVAL;
        }
        let Ok(flags) = read_word(client, LOAD_FLAGS) else {
            return -EINVAL;
        };
        let block = &mut bufs.block[..len - LOAD_BLOCK];
        match sys::ipc_read(client, LOAD_BLOCK, block) {
            Ok(n) if n == block.len() => {}
            _ => return -EINVAL,
        }
        let args = match Args::parse(block) {
            Ok(args) => args,
            Err(e) => return e,
        };
        let size = match Self::read_program(args.path(), &mut bufs.file) {
            Ok(size) => size,
            Err(e) => return e,
        };
        let privileged = flags & exec::PRIVILEGED != 0;
        let image = match self.build(
            &bufs.file[..size],
            &args,
            privileged,
            &mut bufs.page,
            &mut bufs.stack,
        ) {
            Ok(image) => image,
            Err(e) => return e,
        };
        let bytes: [u8; IMAGE_LEN] = image.to_bytes();
        if sys::ipc_write(client, LOAD_IMAGE, &bytes).is_err() {
            self.destroy(image.space);
            return -EFAULT;
        }
        0
    }

    /// `OP_FORK`: copies the memory of the task in the call buffer into a new address space.
    fn fork(&mut self, client: u64) -> i64 {
        let Ok(task) = read_word(client, 0) else {
            return -EINVAL;
        };
        let Some(parent) = sys::task_space(task).ok().and_then(|root| self.space(root)) else {
            return -EINVAL;
        };
        let child = match self.new_space(false) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let child_root = self.spaces[child].root;
        if let Err(e) = self.copy_memory(parent, child) {
            self.destroy(child_root);
            return e;
        }
        if sys::ipc_write(client, 8, &child_root.to_ne_bytes()).is_err() {
            self.destroy(child_root);
            return -EFAULT;
        }
        0
    }

    /// Copies the areas of space `from` into space `to`, and the memory of their pages.
    fn copy_memory(&mut self, from: usize, to: usize) -> Result<(), i64> {
        let (from_root, to_root) = (self.spaces[from].root, self.spaces[to].root);
        let privileged = self.spaces[to].privileged;
        self.spaces[to].brk_start = self.spaces[from].brk_start;
        self.spaces[to].brk = self.spaces[from].brk;
        let areas = self.spaces[from];
        for area in areas.areas().iter().filter(|a| a.kind != Kind::Device) {
            self.spaces[to].insert(*area)?;
            let mut at = area.start;
            while at < area.end {
                let mut found = [[0u64; 2]; BATCH];
                let n = sys::vm_walk(from_root, at, area.end, &mut found).map_err(|e| -e.0)?;
                if n == 0 {
                    break;
                }
                for &[addr, mapping] in &found[..n] {
                    if mapping & VM_DEVICE != 0 {
                        continue;
                    }
                    let frame = self.frames.take(privileged).ok_or(-ENOMEM)?;
                    let copied = sys::frame_copy(frame, mapping & !VM_FLAGS).is_ok()
                        && self
                            .map_frames(to_root, addr, &[frame], prot_of(mapping))
                            .is_ok();
                    if !copied {
                        self.frames.give(frame);
                        return Err(-ENOMEM);
                    }
                }
                at = found[n - 1][0] + PAGE;
            }
        }
        Ok(())
    }

    // ---- The memory calls ------------------------------------------------------------------

    /// A page fault at `addr` in space `i` (`access`: `FAULT_*`): gives the page memory if its
    /// area allows the access, and the pages around it that have none yet (see
    /// [`FAULT_AROUND`]); otherwise (or without memory) the process dies.
    fn fault(&mut self, i: usize, addr: u64, access: u64) -> i64 {
        let Some(area) = self.spaces[i].find(addr) else {
            return -EFAULT;
        };
        let needed = if access & FAULT_EXEC != 0 {
            PROT_EXEC
        } else if access & FAULT_WRITE != 0 {
            PROT_WRITE
        } else {
            PROT_ALL
        };
        if area.prot & needed == 0 || area.kind == Kind::Device {
            return -EFAULT;
        }
        let page = addr & !(PAGE - 1);
        let window = FAULT_AROUND * PAGE;
        let start = (page & !(window - 1)).max(area.start);
        let end = ((page & !(window - 1)) + window).min(area.end);
        let (root, privileged) = (self.spaces[i].root, self.spaces[i].privileged);
        // Which pages of the window have memory already.
        let mut found = [[0u64; 2]; FAULT_AROUND as usize];
        let n = sys::vm_walk(root, start, end, &mut found).unwrap_or(0);
        if let Some(&[_, mapping]) = found[..n].iter().find(|p| p[0] == page) {
            // Another thread got there first (or the CPU had an old translation): done, unless
            // the page does not allow the access.
            return if prot_of(mapping) & needed != 0 {
                0
            } else {
                -EFAULT
            };
        }
        // The page that faulted first; its neighbours only while memory is plentiful.
        let mut pages = [0u64; FAULT_AROUND as usize];
        let mut count = 0;
        pages[count] = page;
        count += 1;
        let mut at = start;
        while at < end {
            if at != page && !found[..n].iter().any(|p| p[0] == at) {
                pages[count] = at;
                count += 1;
            }
            at += PAGE;
        }
        let mut frames = [0u64; FAULT_AROUND as usize];
        let mut got = 0;
        for slot in frames.iter_mut().take(count) {
            if got > 0 && self.frames.free_count() <= frames::RESERVE + FAULT_AROUND as usize {
                break;
            }
            match self.frames.take(privileged) {
                Some(f) => {
                    *slot = f;
                    got += 1;
                }
                None => break,
            }
        }
        if got == 0 {
            log(format_args!(
                "[mm] out of memory: no page for {:#x} ({} frames free)",
                addr,
                self.frames.free_count()
            ));
            return -ENOMEM;
        }
        for k in 0..got {
            if self
                .map_frames(root, pages[k], &frames[k..=k], area.prot | VM_ZERO)
                .is_err()
            {
                for &f in &frames[k..got] {
                    self.frames.give(f);
                }
                if k == 0 {
                    log(format_args!(
                        "[mm] out of memory: no page table for {:#x} ({} frames free)",
                        addr,
                        self.frames.free_count()
                    ));
                    return -ENOMEM;
                }
                break;
            }
        }
        0
    }

    /// `mmap(addr, len, prot, flags)` of space `i`: private anonymous memory only.
    fn mmap(&mut self, i: usize, addr: u64, len: u64, prot: u64, flags: u64) -> i64 {
        if len == 0 || prot & !PROT_ALL != 0 {
            return -EINVAL;
        }
        if flags & MAP_ANONYMOUS == 0 {
            return -ENODEV; // No file can be mapped (yet).
        }
        if flags & (MAP_SHARED | MAP_PRIVATE) != MAP_PRIVATE {
            return -EINVAL; // Shared memory is not supported (yet).
        }
        if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
            return -EACCES; // W^X.
        }
        let Some(len) = len.checked_next_multiple_of(PAGE) else {
            return -ENOMEM;
        };
        let start = if flags & MAP_FIXED != 0 {
            let end = match addr.checked_add(len) {
                Some(end)
                    if addr.is_multiple_of(PAGE)
                        && addr >= layout::BASE
                        && end <= layout::LIMIT =>
                {
                    end
                }
                _ => return -EINVAL,
            };
            // What was there goes.
            if let Err(e) = self.unmap(i, addr, end) {
                return e;
            }
            addr
        } else {
            let hint_fits = addr.is_multiple_of(PAGE)
                && addr >= layout::MMAP_BASE
                && addr.checked_add(len).is_some_and(|end| {
                    end <= layout::MMAP_END && self.spaces[i].is_free(addr, end)
                });
            if hint_fits {
                addr
            } else {
                match self.spaces[i].find_gap(len) {
                    Some(start) => start,
                    None => return -ENOMEM,
                }
            }
        };
        let area = Area {
            start,
            end: start + len,
            prot,
            kind: Kind::Anon,
        };
        // Its pages get memory when they are first touched.
        if let Err(e) = self.spaces[i].insert(area) {
            return e;
        }
        start as i64
    }

    /// `munmap(addr, len)` of space `i`.
    fn munmap(&mut self, i: usize, addr: u64, len: u64) -> i64 {
        let end = match addr
            .checked_add(len)
            .and_then(|e| e.checked_next_multiple_of(PAGE))
        {
            Some(end) if len > 0 && addr.is_multiple_of(PAGE) && addr >= layout::BASE => end,
            _ => return -EINVAL,
        };
        if end > layout::LIMIT {
            return -EINVAL;
        }
        match self.unmap(i, addr, end) {
            Ok(()) => 0,
            Err(e) => e,
        }
    }

    /// `mprotect(addr, len, prot)` of space `i`.
    fn mprotect(&mut self, i: usize, addr: u64, len: u64, prot: u64) -> i64 {
        if !addr.is_multiple_of(PAGE) || prot & !PROT_ALL != 0 {
            return -EINVAL;
        }
        if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
            return -EACCES; // W^X.
        }
        let Some(end) = addr
            .checked_add(len)
            .and_then(|e| e.checked_next_multiple_of(PAGE))
        else {
            return -ENOMEM;
        };
        if len == 0 {
            return 0;
        }
        if !self.spaces[i].covers(addr, end) {
            return -ENOMEM;
        }
        if let Err(e) = self.spaces[i].protect(addr, end, prot) {
            return e;
        }
        // The pages that have memory; the others get it with their area's new protection.
        let root = self.spaces[i].root;
        let mut at = addr;
        while at < end {
            let mut found = [[0u64; 2]; BATCH];
            let n = sys::vm_walk(root, at, end, &mut found).unwrap_or(0);
            if n == 0 {
                break;
            }
            let mut runs = [(0u64, 0usize); BATCH];
            let r = runs_of(&found[..n], &mut runs);
            for &(first, pages) in &runs[..r] {
                if let Err(e) = sys::vm_protect(root, first, pages as u64, prot) {
                    return -e.0;
                }
            }
            at = found[n - 1][0] + PAGE;
        }
        0
    }

    /// `brk(addr)` of space `i`: moves the break to `addr` if it can, and returns the break.
    fn brk(&mut self, i: usize, addr: u64) -> u64 {
        let s = self.spaces[i];
        let limit = (s.brk_start + layout::HEAP_MAX).min(layout::IMAGE_END);
        if addr < s.brk_start || addr > limit {
            return s.brk; // Also `brk(0)`, which asks where the break is.
        }
        let old_top = s.brk.next_multiple_of(PAGE);
        let new_top = addr.next_multiple_of(PAGE);
        let rw = PROT_READ | PROT_WRITE;
        if new_top > old_top {
            if !s.is_free(old_top, new_top) {
                return s.brk;
            }
            let grown = if old_top == s.brk_start {
                self.spaces[i].insert(Area {
                    start: s.brk_start,
                    end: new_top,
                    prot: rw,
                    kind: Kind::Heap,
                })
            } else {
                self.spaces[i].resize(old_top, new_top);
                Ok(())
            };
            // Its pages get memory when they are first touched.
            if grown.is_err() {
                return s.brk;
            }
        } else if new_top < old_top && self.unmap(i, new_top, old_top).is_err() {
            return s.brk;
        }
        self.spaces[i].brk = addr;
        addr
    }

    /// Maps the registers of device `device`, `len` bytes, into space `i`, where there is room
    /// among the mappings; returns their address.
    fn map_device(&mut self, i: usize, device: u64, len: u64) -> i64 {
        let size = len.next_multiple_of(PAGE);
        let Some(addr) = self.spaces[i].find_gap(size) else {
            return -ENOMEM;
        };
        self.refill_spares();
        let root = self.spaces[i].root;
        if let Err(e) = sys::vm_map_device(root, addr, device, &mut self.spares) {
            return -e.0;
        }
        let area = Area {
            start: addr,
            end: addr + size,
            prot: PROT_READ | PROT_WRITE,
            kind: Kind::Device,
        };
        if let Err(e) = self.spaces[i].insert(area) {
            self.unmap_pages(root, addr, addr + size);
            return e;
        }
        addr as i64
    }
}

/// Splits the `[address, mapping]` pairs that [`sys::vm_walk`] found into runs of consecutive
/// pages, `(first page, pages)`; returns how many.
fn runs_of(found: &[[u64; 2]], runs: &mut [(u64, usize)]) -> usize {
    let mut r: usize = 0;
    for &[addr, _] in found {
        match r.checked_sub(1).map(|last| &mut runs[last]) {
            Some((first, pages)) if *first + *pages as u64 * PAGE == addr => *pages += 1,
            _ => {
                runs[r] = (addr, 1);
                r += 1;
            }
        }
    }
    r
}

/// The word at `offset` of `client`'s call buffer.
fn read_word(client: u64, offset: usize) -> Result<u64, i64> {
    let mut b = [0u8; 8];
    match sys::ipc_read(client, offset, &mut b) {
        Ok(8) => Ok(u64::from_ne_bytes(b)),
        Ok(_) => Err(-EINVAL),
        Err(e) => Err(-e.0),
    }
}

fn main(_: haisuli_rt::StartInfo) -> i32 {
    let (server, bufs) = table::take();
    // The memory the kernel handed over.
    let mut ranges = [[0u64; 2]; 128];
    let n = match sys::mem_ranges(&mut ranges) {
        Ok(n) => n,
        Err(e) => {
            log(format_args!("[mm] mem_ranges failed: errno {}", e.0));
            return 1;
        }
    };
    for &[start, end] in &ranges[..n] {
        server.frames.add(start, end);
    }
    let free = server.frames.free_count();
    log(format_args!(
        "[mm] serving memory: {} frames ({} MiB) free, {} allocator",
        free,
        free as u64 * PAGE / (1 << 20),
        server.frames.policy()
    ));
    server.start_boot_modules(bufs);
    loop {
        match sys::ipc_recv() {
            Ok(m) => server.serve(bufs, m),
            Err(e) => {
                log(format_args!("[mm] ipc_recv failed: errno {}", e.0));
                return 1;
            }
        }
    }
}
